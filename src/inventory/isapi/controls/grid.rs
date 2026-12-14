//! Camera motion uses a hex bitmap. Each row starts at a byte boundary,
//! most significant bit first. Never turn padding into editable cells.
use super::{at, number, scalar};
use roxmltree::Node;
use std::fmt::Write;

pub(super) const MASK: &str = "MotionDetectionLayout/layout/gridMap";

#[derive(Clone, Eq)]
pub struct Grid {
    cols: usize,
    rows: usize,
    bytes: Vec<u8>,
}

// Firmware may rewrite unused low bits at the end of each row. These
// never represent watched cells, even when comparing two drafts.
impl PartialEq for Grid {
    fn eq(&self, other: &Self) -> bool {
        self.size() == other.size()
            && (self.bytes == other.bytes
                || (0..self.rows)
                    .all(|y| (0..self.cols).all(|x| self.watched(x, y) == other.watched(x, y))))
    }
}

impl Grid {
    pub(super) fn parse(root: Node<'_, '_>) -> Option<Self> {
        if scalar(root, "regionType")? != "grid" {
            return None;
        }
        let dimensions = at(root, "Grid")?;
        let cols = usize::from(number(dimensions, "columnGranularity").ok()?);
        let rows = usize::from(number(dimensions, "rowGranularity").ok()?);
        Self::from_hex(cols, rows, scalar(root, MASK)?)
    }

    /// Decode the camera's byte-aligned rows, including firmware padding.
    pub fn from_hex(cols: usize, rows: usize, data: &str) -> Option<Self> {
        if !(1..=128).contains(&cols)
            || !(1..=128).contains(&rows)
            || data.len() != rows * cols.div_ceil(8) * 2
            || !data.bytes().all(|b| b.is_ascii_hexdigit())
        {
            return None;
        }
        let bytes = (0..data.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&data[i..i + 2], 16).ok())
            .collect::<Option<Vec<_>>>()?;
        Some(Self { cols, rows, bytes })
    }

    pub fn size(&self) -> (usize, usize) {
        (self.cols, self.rows)
    }

    fn bit(&self, col: usize, row: usize) -> Option<(usize, u8)> {
        (col < self.cols && row < self.rows)
            .then(|| (row * self.cols.div_ceil(8) + col / 8, 0x80 >> (col % 8)))
    }

    pub fn watched(&self, col: usize, row: usize) -> bool {
        self.bit(col, row)
            .is_some_and(|(idx, mask)| self.bytes[idx] & mask != 0)
    }

    pub fn set(&mut self, col: usize, row: usize, watch: bool) {
        if let Some((idx, mask)) = self.bit(col, row) {
            if watch {
                self.bytes[idx] |= mask;
            } else {
                self.bytes[idx] &= !mask;
            }
        }
    }

    pub fn count(&self) -> usize {
        (0..self.rows)
            .map(|y| (0..self.cols).filter(|&x| self.watched(x, y)).count())
            .sum()
    }

    // Derive the outgoing mask from this camera's padding even when a caller
    // supplies a grid from a different draft.
    pub(super) fn encode(&self, edited: &Self) -> Option<String> {
        if self.size() != edited.size() {
            return None;
        }
        let mut copy = self.clone();
        for y in 0..self.rows {
            for x in 0..self.cols {
                copy.set(x, y, edited.watched(x, y));
            }
        }
        let mut result = String::new();
        for byte in copy.bytes {
            write!(result, "{byte:02X}").ok()?;
        }
        Some(result)
    }
}
