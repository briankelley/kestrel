//! Motion feedback uses two consecutive change maps, never camera frames.
//! Each bit represents one pixel in row-major order, low bit first.
use crate::zones::{Settings, HEIGHT, WIDTH};

pub const BYTES: usize = WIDTH * HEIGHT / 8;
const _: () = assert!(WIDTH * HEIGHT == BYTES * 8);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Sample {
    pub previous: [u8; BYTES],
    pub current: [u8; BYTES],
}

impl Default for Sample {
    fn default() -> Self {
        Self {
            previous: [0; BYTES],
            current: [0; BYTES],
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Score {
    /// Changes in the latest comparison, inside and outside the watched area.
    pub changed: usize,
    pub ignored: usize,
    pub threshold: usize,
    /// Both comparisons must meet the threshold under the same settings.
    pub triggered: bool,
}

impl Sample {
    pub fn changed_at(&self, x: usize, y: usize) -> bool {
        if x >= WIDTH || y >= HEIGHT {
            return false;
        }
        let i = y * WIDTH + x;
        self.current[i / 8] & (1 << (i % 8)) != 0
    }

    /// Re-evaluate the same observations against a draft, without saving it.
    pub fn score(&self, settings: &Settings) -> Score {
        CompiledMask::new(settings).score(self)
    }
}

/// The recorder builds this once per settings change and reuses it on each frame.
pub struct CompiledMask {
    watched: [u8; BYTES],
    threshold: usize,
}

impl CompiledMask {
    pub fn new(settings: &Settings) -> Self {
        let mut watched = [0; BYTES];
        let mut active = 0usize;
        for (i, enabled) in settings.mask().into_iter().enumerate() {
            if enabled {
                watched[i / 8] |= 1 << (i % 8);
                active += 1;
            }
        }
        // Even a tiny watch zone can trigger. Round a quarter of its area up.
        let threshold = settings.threshold().min(active.div_ceil(4).max(1));
        Self { watched, threshold }
    }

    pub fn score(&self, sample: &Sample) -> Score {
        let mut previous = 0;
        let mut changed = 0;
        let mut ignored = 0;
        for i in 0..BYTES {
            let mask = self.watched[i];
            previous += (sample.previous[i] & mask).count_ones() as usize;
            changed += (sample.current[i] & mask).count_ones() as usize;
            ignored += (sample.current[i] & !mask).count_ones() as usize;
        }
        Score {
            changed,
            ignored,
            threshold: self.threshold,
            triggered: previous >= self.threshold && changed >= self.threshold,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::zones::Zone;

    #[test]
    fn bits_are_row_major_low_bit_first_and_only_show_current_changes() {
        assert_eq!(BYTES, 1800);
        let mut sample = Sample {
            previous: [255; BYTES],
            ..Default::default()
        };
        sample.current[0] = 0x81;
        sample.current[1] = 0x02;
        sample.current[WIDTH / 8] = 1;
        sample.current[BYTES - 1] = 0x80;
        for y in 0..HEIGHT {
            for x in 0..WIDTH {
                assert_eq!(
                    sample.changed_at(x, y),
                    [(0, 0), (7, 0), (9, 0), (0, 1), (WIDTH - 1, HEIGHT - 1)].contains(&(x, y))
                );
            }
        }
        assert!(!sample.changed_at(WIDTH, 0));
        assert!(!sample.changed_at(0, HEIGHT));
        assert!(!sample.changed_at(usize::MAX, usize::MAX));
        assert_eq!(
            sample.score(&Settings::default()),
            Score {
                changed: 5,
                ignored: 0,
                threshold: 35,
                triggered: false,
            }
        );
    }

    #[test]
    fn a_tiny_zone_uses_the_ceiling_of_one_quarter_and_exclusions_win() {
        let strip = |pixels: usize, exclude| Zone {
            x: 0.,
            y: 0.,
            w: pixels as f64 / WIDTH as f64,
            h: 1. / HEIGHT as f64,
            exclude,
        };
        let mut settings = Settings {
            zones: vec![strip(3, true), strip(8, false)],
            ..Settings::default()
        };
        let mut sample = Sample::default();
        sample.current[0] = 0b0111_0001;
        sample.current[1] = 0xff;
        sample.previous[0] = 0b0000_1111;
        assert_eq!(
            sample.score(&settings),
            Score {
                changed: 3,
                ignored: 9,
                threshold: 2,
                triggered: false,
            }
        );
        sample.previous[0] |= 0b0001_0000;
        assert!(sample.score(&settings).triggered);
        settings.sensitivity = 100;
        assert_eq!(sample.score(&settings).threshold, 1);
        settings.zones = vec![strip(1, false)];
        settings.sensitivity = 1;
        assert_eq!(
            sample.score(&settings),
            Score {
                changed: 1,
                ignored: 11,
                threshold: 1,
                triggered: true,
            }
        );
        settings.zones.push(strip(1, true));
        assert!(!sample.score(&settings).triggered);
    }
}
