//! Digital zoom in displayed video coordinates, independent of tile size.
#[derive(Default, Debug, Clone, Copy, PartialEq)]
pub struct Zoom {
    steps: f64,
    // Distance from the enlarged image's origin to the viewport, in viewport units.
    left: f64,
    top: f64,
}

impl Zoom {
    pub fn scale(&self) -> f64 {
        (self.steps / 4.0).exp2()
    }

    pub fn scroll(&mut self, steps: f64, (x, y): (f64, f64)) -> bool {
        if !steps.is_finite() || !x.is_finite() || !y.is_finite() {
            return false;
        }
        let next = (self.steps + steps).clamp(0.0, 12.0);
        if next == self.steps {
            return false;
        }
        let old = self.scale();
        self.steps = next;
        let scale = self.scale();
        // Keep the same source point under the cursor until we hit an edge.
        let shift = |offset: f64, anchor: f64| {
            ((offset + anchor) * scale / old - anchor).clamp(0.0, scale - 1.0)
        };
        self.left = shift(self.left, x);
        self.top = shift(self.top, y);
        true
    }

    // gltransformation scales around the center, then moves the picture.
    pub fn translation(&self) -> (f32, f32) {
        let center = (self.scale() - 1.0) / 2.0;
        ((center - self.left) as f32, (center - self.top) as f32)
    }

    pub fn crop(&self, width: i32, height: i32) -> [i32; 4] {
        let edges = |size: i32, offset: f64| {
            let span = (size as f64 / self.scale()).round().max(1.0) as i32;
            let start = (offset * size as f64 / self.scale()).round() as i32;
            let start = start.min(size - span);
            (start, size - span - start)
        };
        let (left, right) = edges(width, self.left);
        let (top, bottom) = edges(height, self.top);
        [left, right, top, bottom]
    }
}

/// Map a point in the tile to a point in its fitted video. A wheel event
/// in a black bar targets the nearest edge of the picture.
pub fn anchor((x, y): (f64, f64), (w, h): (i32, i32), aspect: f64) -> (f64, f64) {
    let (w, h) = (w as f64, h as f64);
    let width = w.min(h * aspect);
    let height = h.min(w / aspect);
    (
        ((x - w / 2.0) / width + 0.5).clamp(0.0, 1.0),
        ((y - h / 2.0) / height + 0.5).clamp(0.0, 1.0),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn anchors_follow_the_picture_including_letterbox_and_pillarbox() {
        assert_eq!(anchor((200., 175.), (800, 600), 2.), (0.25, 0.1875));
        assert_eq!(anchor((200., 10.), (800, 600), 2.), (0.25, 0.));
        assert_eq!(anchor((700., 300.), (800, 400), 1.), (1., 0.75));
        assert_eq!(anchor((300., 300.), (800, 400), 1.), (0.25, 0.75));
    }

    #[test]
    fn both_renderers_hold_the_cursor_point_across_wheel_steps() {
        let mut z = Zoom::default();
        for _ in 0..8 {
            z.scroll(0.5, (0.25, 0.75));
        }
        assert_eq!(z.scale(), 2.0);
        assert_eq!(z.translation(), (0.25, -0.25));
        assert_eq!(z.crop(1920, 1080), [240, 720, 405, 135]);
        z.scroll(4., (0.5, 0.5));
        assert_eq!(z.crop(1920, 1080), [480, 960, 540, 270]);
        z.scroll(-4., (0.5, 0.5));
        assert_eq!(z.crop(1920, 1080), [240, 720, 405, 135]);
    }

    #[test]
    fn clamps_at_edges_and_resets_to_the_entire_frame() {
        let mut z = Zoom::default();
        assert!(!z.scroll(-1., (1., 0.)));
        z.scroll(100., (1., 0.));
        assert_eq!(z.scale(), 8.);
        assert!(!z.scroll(1., (0., 0.)));
        assert_eq!(z.crop(9, 7), [8, 0, 0, 6]);
        z.scroll(-8., (0., 1.));
        assert_eq!(z.translation(), (-0.5, 0.5));
        z.scroll(-100., (0.7, 0.5));
        assert_eq!(z.scale(), 1.);
        assert_eq!(z.crop(641, 361), [0; 4]);
        assert_eq!(z.translation(), (0., 0.));
    }
}
