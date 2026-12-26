//! Place labels after all outlines so the next zone cannot paint over text.
use super::{cairo, Corner, Frame, Zone};

const WIDTH: f64 = 61.;
const HEIGHT: f64 = 22.;
// Bound collision checks even on a large imported draft. Every zone keeps
// its outline, and the selection always has first choice of label position.
const LIMIT: usize = 64;

pub(super) fn color(z: &Zone) -> (f64, f64, f64) {
    if z.exclude {
        (1., 0.47, 0.33)
    } else {
        (0.29, 0.96, 0.72)
    }
}

#[derive(Clone, Copy, Debug)]
struct Tag {
    zone: usize,
    x: f64,
    y: f64,
}

impl Tag {
    fn overlaps(self, other: &Tag) -> bool {
        (self.x - other.x).abs() < WIDTH + 2. && (self.y - other.y).abs() < HEIGHT + 2.
    }

    fn covers(self, (x, y, half): (f64, f64, f64)) -> bool {
        let margin = half + 2.;
        (self.x - margin..=self.x + WIDTH + margin).contains(&x)
            && (self.y - margin..=self.y + HEIGHT + margin).contains(&y)
    }
}

fn layout(f: Frame, zones: &[Zone], selected: Option<usize>) -> Vec<Tag> {
    let mut placed = Vec::new();
    let handles = selected.map(|i| Corner::ALL.map(|corner| corner.handle(&zones[i], f)));
    let newest = (0..zones.len()).rev().filter(|i| Some(*i) != selected);
    for i in selected.into_iter().chain(newest) {
        let z = &zones[i];
        let (w, h) = (z.w * f.w, z.h * f.h);
        if w <= WIDTH + 3. || h <= HEIGHT + 4. {
            continue;
        }
        // A resize grip may cover the corner of several stacked rectangles.
        // Inset their tags without moving a grip or changing its hit area.
        let mut positions = [(0., 0.), (12., 0.), (0., 12.)]
            .into_iter()
            .take(if handles.is_some() { 3 } else { 1 })
            .filter(|(dx, dy)| w >= WIDTH + 2. * dx && h >= HEIGHT + 2. * dy)
            .flat_map(|(dx, dy)| {
                let left = z.x * f.w + dx;
                let right = z.x * f.w + w - WIDTH - dx;
                let top = z.y * f.h + dy;
                let bottom = z.y * f.h + h - HEIGHT - dy;
                [(left, top), (right, top), (left, bottom), (right, bottom)].map(|(x, y)| Tag {
                    zone: i,
                    x,
                    y,
                })
            });
        if let Some(tag) = positions.find(|t| {
            !placed.iter().any(|p| t.overlaps(p))
                && !handles.is_some_and(|grips| grips.into_iter().any(|g| t.covers(g)))
        }) {
            placed.push(tag);
            if placed.len() == LIMIT {
                break;
            }
        }
    }
    placed
}

pub(super) fn draw(cr: &cairo::Context, f: Frame, zones: &[Zone], selected: Option<usize>) {
    cr.select_font_face("Sans", cairo::FontSlant::Normal, cairo::FontWeight::Bold);
    cr.set_font_size(12.);
    for Tag { zone, x, y } in layout(f, zones, selected) {
        let z = &zones[zone];
        let (r, g, b) = color(z);
        cr.set_source_rgb(r, g, b);
        cr.rectangle(x, y, WIDTH, HEIGHT);
        let _ = cr.fill();
        cr.set_source_rgb(0.04, 0.09, 0.09);
        cr.move_to(x + 6., y + 15.);
        if let Some(amount) = z.sensitivity {
            let _ = cr.show_text(&format!("W · {amount}"));
        } else {
            let _ = cr.show_text(if z.exclude { "Ignore" } else { "Watch" });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::zone_editor::rect;

    #[test]
    fn overlapping_zones_leave_both_tags_and_selected_grips_visible() {
        let frame = Frame::fit((800, 600), 16. / 9.).unwrap();
        let zones = [
            rect((0.24, 0.47), (0.88, 0.83), false),
            rect((0.22, 0.49), (0.46, 0.76), true),
        ];
        for selected in [None, Some(0), Some(1)] {
            let tags = layout(frame, &zones, selected);
            assert_eq!(tags.len(), 2);
            assert!(!tags[0].overlaps(&tags[1]));
            if let Some(i) = selected {
                assert_eq!(tags[0].zone, i);
                for c in Corner::ALL {
                    assert!(tags.iter().all(|t| !t.covers(c.handle(&zones[i], frame))));
                }
            }
        }
    }

    #[test]
    fn identical_zones_share_four_corners_and_small_zones_keep_only_the_outline() {
        let frame = Frame::fit((800, 600), 16. / 9.).unwrap();
        let mut zones = vec![rect((0., 0.), (1., 1.), true); 300];
        zones.push(rect((0.4, 0.4), (0.41, 0.41), false));
        let tags = layout(frame, &zones, None);
        assert_eq!(tags.len(), 4);
        for (i, tag) in tags.iter().enumerate() {
            assert_eq!(tag.zone, 299 - i);
            assert!(!tags[..i].iter().any(|other| tag.overlaps(other)));
        }
        let tags = layout(frame, &zones, Some(0));
        assert_eq!(tags.len(), 4);
        assert_eq!(tags[0].zone, 0);
    }
}
