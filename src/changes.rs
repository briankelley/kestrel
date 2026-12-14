//! Motion feedback uses two consecutive change maps, never camera frames.
//! Each bit represents one pixel in row-major order, low bit first.
use crate::zones::{Settings, HEIGHT, WIDTH};

use std::time::Duration;

pub(crate) const FLASH_AREA: usize = WIDTH * HEIGHT * 3 / 4;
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
    /// Changes in the best matching region and outside the entire watched area.
    pub changed: usize,
    pub ignored: usize,
    pub threshold: usize,
    /// Both comparisons must meet the threshold under the same settings.
    pub triggered: bool,
}

impl Sample {
    /// Advance one comparison of two complete, tightly packed grayscale
    /// images. Keep changes outside the watch zones for later edits.
    pub fn advance(&mut self, before: &[u8], after: &[u8]) -> bool {
        if before.len() != WIDTH * HEIGHT || after.len() != WIDTH * HEIGHT {
            return false;
        }
        self.previous = self.current;
        for ((byte, a), b) in self
            .current
            .iter_mut()
            .zip(before.as_chunks::<8>().0)
            .zip(after.as_chunks::<8>().0)
        {
            *byte = 0;
            for bit in 0..8 {
                *byte |= u8::from(a[bit].abs_diff(b[bit]) >= 24) << bit;
            }
        }
        true
    }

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

/// Independent masks never combine one comparison from the gate with a
/// different comparison from the porch. Watches without overrides retain
/// their original combined threshold outside the custom areas.
struct Region {
    bits: [u8; BYTES],
    threshold: usize,
    zone: Option<usize>,
    size_group: usize,
}

impl Region {
    fn new(bits: [u8; BYTES], sensitivity: u8, zone: Option<usize>) -> Self {
        Self {
            threshold: Settings::threshold_for(sensitivity, count(&bits)),
            bits,
            zone,
            size_group: 0,
        }
    }

    fn changed(&self, frame: &[u8; BYTES]) -> usize {
        self.bits
            .iter()
            .zip(frame)
            .map(|(mask, b)| (b & mask).count_ones() as usize)
            .sum()
    }

    fn passes(&self, frame: &[u8; BYTES]) -> bool {
        let mut total = 0;
        for (&byte, &mask) in frame.iter().zip(&self.bits) {
            total += (byte & mask).count_ones() as usize;
            if total >= self.threshold {
                return true;
            }
        }
        false
    }

    /// Work only from changed, watched cells. Never connect separate patches
    /// across the row boundary or through a strip of ignored pixels.
    fn large_enough(&self, frame: &[u8; BYTES], minimum: usize) -> bool {
        if minimum <= 1 {
            return true;
        }
        let mut remaining = std::array::from_fn::<_, BYTES, _>(|i| frame[i] & self.bits[i]);
        let mut pending = Vec::new();
        for byte in 0..BYTES {
            while remaining[byte] != 0 {
                let origin = 8 * byte + remaining[byte].trailing_zeros() as usize;
                remaining[byte] &= remaining[byte] - 1;
                pending.push(origin);
                let mut size = 1;
                while let Some(cell) = pending.pop() {
                    let x = cell % WIDTH;
                    let y = cell / WIDTH;
                    for row in y.saturating_sub(1)..=(y + 1).min(HEIGHT - 1) {
                        for col in x.saturating_sub(1)..=(x + 1).min(WIDTH - 1) {
                            let i = row * WIDTH + col;
                            let bit = 1 << (i % 8);
                            if remaining[i / 8] & bit != 0 {
                                remaining[i / 8] &= !bit;
                                size += 1;
                                if size >= minimum {
                                    return true;
                                }
                                pending.push(i);
                            }
                        }
                    }
                }
            }
        }
        false
    }
}

fn count(bits: &[u8; BYTES]) -> usize {
    bits.iter().map(|b| b.count_ones() as usize).sum()
}

pub struct CompiledMask {
    watched: [u8; BYTES],
    regions: Vec<Region>,
    filters: crate::zones::Filters,
}

/// Why the detector withheld a hit that might otherwise look plausible.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Suppressed {
    Flash,
    Small,
    Brief,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Decision {
    pub score: Score,
    pub suppressed: Option<Suppressed>,
}

/// Keep one duration clock per independent region. Start the clock when
/// both comparisons first pass. A failed check always breaks the sequence.
#[derive(Default)]
pub struct Tracker {
    since: Vec<Option<Duration>>,
    sizes: Vec<Option<bool>>,
    last: Option<Duration>,
}

impl Tracker {
    pub fn reset(&mut self) {
        self.last = None;
        self.since.clear();
    }

    pub fn observe(&mut self, mask: &CompiledMask, sample: &Sample, at: Duration) -> Decision {
        if self.last.is_some_and(|last| at < last) || self.since.len() != mask.regions.len() {
            self.since.clear();
            self.since.resize(mask.regions.len(), None);
        }
        self.last = Some(at);
        let flash = mask.filters.suppress_flashes
            && [&sample.current, &sample.previous]
                .into_iter()
                .any(|bits| count(bits) >= FLASH_AREA);
        let minimum = usize::from(mask.filters.minimum_area);
        let duration = Duration::from_millis(u64::from(mask.filters.minimum_ms));
        if minimum > 1 {
            self.sizes.clear();
            self.sizes.resize(mask.regions.len(), None);
        }
        let mut best_rank = (false, false);
        let mut decision = Decision {
            score: Score {
                changed: 0,
                ignored: 0,
                threshold: 1,
                triggered: false,
            },
            suppressed: None,
        };
        for (i, region) in mask.regions.iter().enumerate() {
            let changed = region.changed(&sample.current);
            let mut reason = None;
            let qualified = changed >= region.threshold && region.passes(&sample.previous);
            let mut pair = qualified;
            if flash {
                reason = Some(Suppressed::Flash);
                pair = false;
            } else if pair
                && minimum > 1
                && !*self.sizes[region.size_group].get_or_insert_with(|| {
                    changed >= minimum
                        && region.large_enough(&sample.current, minimum)
                        && region.large_enough(&sample.previous, minimum)
                })
            {
                reason = Some(Suppressed::Small);
                pair = false;
            }
            let triggered = if pair {
                let since = *self.since[i].get_or_insert(at);
                if at.saturating_sub(since) >= duration {
                    true
                } else {
                    reason = Some(Suppressed::Brief);
                    false
                }
            } else {
                self.since[i] = None;
                false
            };
            // Hits come first, then pairs blocked by a filter, then single
            // comparisons. The threshold ratio only breaks ties in each class.
            let rank = (triggered, qualified);
            let best = decision.score;
            if i == 0
                || rank > best_rank
                || rank == best_rank && changed * best.threshold > best.changed * region.threshold
            {
                best_rank = rank;
                decision.score = Score {
                    changed,
                    ignored: 0,
                    threshold: region.threshold,
                    triggered,
                };
                decision.suppressed = reason;
            }
        }
        decision.score.ignored = sample
            .current
            .iter()
            .zip(&mask.watched)
            .map(|(b, m)| (b & !m).count_ones() as usize)
            .sum();
        decision
    }
}

impl CompiledMask {
    pub fn new(settings: &Settings) -> Self {
        let mut watched = [0; BYTES];
        for (i, enabled) in settings.mask().into_iter().enumerate() {
            if enabled {
                watched[i / 8] |= 1 << (i % 8);
            }
        }
        let mut regions = Vec::new();
        let mut inherited = watched;
        for (index, zone) in settings.zones.iter().enumerate() {
            let Some(sensitivity) = zone.sensitivity.filter(|_| !zone.exclude) else {
                continue;
            };
            let mut bits = [0; BYTES];
            for i in zone.rows().flatten() {
                let bit = watched[i / 8] & (1 << (i % 8));
                bits[i / 8] |= bit;
                inherited[i / 8] &= !bit;
            }
            if bits.iter().any(|&b| b != 0) {
                regions.push(Region::new(bits, sensitivity, Some(index)));
            }
        }
        if regions.is_empty() || inherited.iter().any(|&b| b != 0) {
            regions.push(Region::new(inherited, settings.sensitivity, None));
        }
        // Equal watch bits share one connectivity test per sample. Their
        // thresholds and duration clocks still belong to individual zones.
        if settings.filters.minimum_area > 1 {
            for i in 0..regions.len() {
                regions[i].size_group = regions[..i]
                    .iter()
                    .position(|other| other.bits == regions[i].bits)
                    .unwrap_or(i);
            }
        }
        Self {
            watched,
            regions,
            filters: settings.filters,
        }
    }

    pub fn watched_pixels(&self) -> usize {
        count(&self.watched)
    }

    /// Pass a custom Watch's index, or None for the shared default.
    /// An entirely masked region has no effective threshold.
    pub fn group_threshold(&self, zone: Option<usize>) -> Option<usize> {
        let region = self.regions.iter().find(|r| r.zone == zone)?;
        (count(&region.bits) > 0).then_some(region.threshold)
    }

    pub fn watches(&self, x: usize, y: usize) -> bool {
        if x >= WIDTH || y >= HEIGHT {
            return false;
        }
        let i = y * WIDTH + x;
        self.watched[i / 8] & (1 << (i % 8)) != 0
    }

    /// Score an isolated pair. For sustained-motion tests use a Tracker.
    pub fn would_trigger(&self, sample: &Sample) -> bool {
        if self.filters != crate::zones::Filters::default() {
            return self.score(sample).triggered;
        }
        self.regions
            .iter()
            .any(|r| r.passes(&sample.current) && r.passes(&sample.previous))
    }

    pub fn score(&self, sample: &Sample) -> Score {
        Tracker::default()
            .observe(self, sample, Duration::ZERO)
            .score
    }

    pub(crate) fn fits_minimum(&self) -> bool {
        let minimum = usize::from(self.filters.minimum_area);
        self.regions
            .iter()
            .any(|r| count(&r.bits) >= minimum && r.large_enough(&r.bits, minimum))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::zones::Zone;

    fn patch(indices: &[usize]) -> [u8; BYTES] {
        let mut bits = [0; BYTES];
        for &i in indices {
            bits[i / 8] |= 1 << (i % 8);
        }
        bits
    }

    fn half(x: f64, sensitivity: Option<u8>) -> Zone {
        Zone {
            x,
            y: 0.,
            w: 0.5,
            h: 1.,
            exclude: false,
            sensitivity,
        }
    }

    #[test]
    fn watches_use_independent_thresholds_and_cannot_pool_comparisons() {
        let mut settings = Settings {
            zones: vec![half(0., Some(100)), half(0.5, Some(50))],
            sensitivity: 100,
            ..Default::default()
        };
        let left = patch(&[10]);
        let right = patch(&[130]);
        let mask = CompiledMask::new(&settings);
        assert_eq!(mask.group_threshold(Some(0)), Some(1));
        assert_eq!(mask.group_threshold(Some(1)), Some(35));
        assert_eq!(mask.group_threshold(None), None);
        assert_eq!(mask.watched_pixels(), WIDTH * HEIGHT);
        let enough = patch(&(80..115).collect::<Vec<_>>());
        let hits = |s: &Settings, previous, current| {
            CompiledMask::new(s).would_trigger(&Sample { previous, current })
        };
        assert!(hits(&settings, left, left));
        assert!(!hits(&settings, right, right));
        assert!(hits(&settings, enough, enough));
        assert!(!hits(&settings, left, enough));
        assert!(!hits(&settings, enough, left));
        // The global rule covers only the remaining pixels, even with a
        // full-frame Watch underneath the custom Watch.
        settings.zones[0] = Zone {
            w: 1.,
            ..half(0., None)
        };
        assert!(!hits(&settings, right, right));
        assert!(hits(&settings, left, left));
        settings.zones[1].sensitivity = None;
        assert!(hits(&settings, left, right));
    }

    #[test]
    fn hits_outrank_filtered_pairs_which_outrank_a_single_comparison() {
        let mut settings = Settings {
            zones: vec![half(0., Some(100)), half(0.5, Some(100))],
            ..Default::default()
        };
        let mut sample = Sample {
            previous: patch(&[130]),
            current: patch(&[10, 11, 130]),
        };
        settings.filters.minimum_ms = 650;
        let mask = CompiledMask::new(&settings);
        let mut tracker = Tracker::default();
        let first = tracker.observe(&mask, &sample, Duration::ZERO);
        assert_eq!(first.suppressed, Some(Suppressed::Brief));
        assert_eq!(first.score.changed, 1);

        // The first Watch catches up but its own Hold is still pending.
        sample.previous = sample.current;
        let hit = tracker.observe(&mask, &sample, Duration::from_millis(650));
        assert_eq!(hit.suppressed, None);
        assert!(hit.score.triggered);
        assert_eq!(hit.score.changed, 1);

        settings.filters.minimum_area = 2;
        sample.previous = patch(&[130]);
        let small = tracker.observe(&CompiledMask::new(&settings), &sample, Duration::ZERO);
        assert_eq!(small.suppressed, Some(Suppressed::Small));
        assert_eq!(small.score.changed, 1);
    }

    #[test]
    fn identical_watch_bits_share_size_results_only_within_one_check() {
        let mut settings = Settings {
            zones: vec![half(0., Some(100)); crate::zones::MAX_CUSTOM],
            ..Default::default()
        };
        settings.zones[0].sensitivity = Some(50);
        settings.filters.minimum_area = 2;
        settings.filters.minimum_ms = 500;
        let mask = CompiledMask::new(&settings);
        let mut tracker = Tracker::default();
        let check = |tracker: &mut Tracker, indices: &[usize], ms| {
            let bits = patch(indices);
            let decision = tracker.observe(
                &mask,
                &Sample {
                    previous: bits,
                    current: bits,
                },
                Duration::from_millis(ms),
            );
            assert_eq!(tracker.sizes.iter().flatten().count(), 1);
            decision
        };
        let scattered: Vec<_> = (0..70).step_by(2).collect();
        assert_eq!(
            check(&mut tracker, &scattered, 0).suppressed,
            Some(Suppressed::Small)
        );
        assert_eq!(
            check(&mut tracker, &[0, 1], 500).suppressed,
            Some(Suppressed::Brief)
        );
        assert!(tracker.since[0].is_none());
        assert_eq!(tracker.since[1], Some(Duration::from_millis(500)));
        assert!(check(&mut tracker, &[0, 1], 1000).score.triggered);
        assert_eq!(
            check(&mut tracker, &scattered, 1500).suppressed,
            Some(Suppressed::Small)
        );
    }

    #[test]
    fn size_requires_touching_watched_pixels_in_each_comparison() {
        let mut s = Settings {
            sensitivity: 100,
            ..Default::default()
        };
        s.filters.minimum_area = 3;
        let scattered = patch(&[WIDTH - 1, WIDTH, WIDTH + 1]);
        let connected = patch(&[0, WIDTH + 1, WIDTH + 2]);
        let score = |s: &Settings, previous, current| {
            Tracker::default().observe(
                &CompiledMask::new(s),
                &Sample { previous, current },
                Duration::ZERO,
            )
        };
        assert_eq!(
            score(&s, scattered, connected).suppressed,
            Some(Suppressed::Small)
        );
        assert_eq!(
            score(&s, connected, scattered).suppressed,
            Some(Suppressed::Small)
        );
        assert!(score(&s, connected, connected).score.triggered);
        s.zones.push(Zone {
            x: 1. / WIDTH as f64,
            w: 1. / WIDTH as f64,
            exclude: true,
            ..half(0., None)
        });
        assert_eq!(
            score(&s, connected, connected).suppressed,
            Some(Suppressed::Small)
        );
    }

    #[test]
    fn whole_picture_flash_filter_is_opt_in_and_checks_both_maps() {
        let mut s = Settings {
            sensitivity: 100,
            zones: vec![half(0., None)],
            ..Default::default()
        };
        let mut flash = [0; BYTES];
        flash[..BYTES * 3 / 4].fill(255);
        let mut small = flash;
        small[0] -= 1;
        for sample in [
            Sample {
                previous: flash,
                current: small,
            },
            Sample {
                previous: small,
                current: flash,
            },
        ] {
            assert!(sample.score(&s).triggered);
        }
        s.filters.suppress_flashes = true;
        for sample in [
            Sample {
                previous: flash,
                current: small,
            },
            Sample {
                previous: small,
                current: flash,
            },
        ] {
            assert_eq!(
                Tracker::default()
                    .observe(&CompiledMask::new(&s), &sample, Duration::ZERO)
                    .suppressed,
                Some(Suppressed::Flash)
            );
        }
        assert!(
            Sample {
                previous: small,
                current: small
            }
            .score(&s)
            .triggered
        );
    }

    #[test]
    fn minimum_duration_never_carries_across_distinct_areas_or_lost_motion() {
        let mut settings = Settings {
            zones: vec![half(0., Some(100)), half(0.5, Some(100))],
            ..Default::default()
        };
        settings.filters.minimum_ms = 500;
        let mask = CompiledMask::new(&settings);
        let mut tracker = Tracker::default();
        let mut check = |ms, indices: &[usize]| {
            let bits = patch(indices);
            tracker.observe(
                &mask,
                &Sample {
                    previous: bits,
                    current: bits,
                },
                Duration::from_millis(ms),
            )
        };
        assert_eq!(check(0, &[10]).suppressed, Some(Suppressed::Brief));
        assert!(!check(500, &[100]).score.triggered);
        assert!(!check(999, &[100]).score.triggered);
        assert!(check(1000, &[100]).score.triggered);
        assert!(!check(1010, &[]).score.triggered);
        assert!(!check(1600, &[100]).score.triggered);
        assert!(check(2100, &[100]).score.triggered);
        assert!(!check(1600, &[100]).score.triggered);
    }

    #[test]
    fn successive_change_maps_use_the_same_cutoff_in_both_directions() {
        let base = [120; WIDTH * HEIGHT];
        let mut next = base;
        next[..4].copy_from_slice(&[97, 96, 143, 144]);
        let mut sample = Sample::default();
        assert!(sample.advance(&base, &next));
        assert_eq!(sample.current[0], 0b1010);
        assert!(!sample.advance(&next, &base[1..]));
        assert!(sample.advance(&next, &next));
        assert_eq!(sample.previous[0], 0b1010);
        assert_eq!(sample.current, [0; BYTES]);
    }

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
            sensitivity: None,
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

    #[test]
    fn batch_checks_match_full_scores_near_the_threshold() {
        let mut sample = Sample::default();
        for i in 0..BYTES {
            if i % 37 == 0 {
                sample.current[i] = 0x13;
            }
            if i % 49 == 0 {
                sample.previous[i] = 0x41;
            }
        }
        for sensitivity in 1..=100 {
            for exclude in [false, true] {
                let zone = Zone {
                    sensitivity: None,
                    x: 0.,
                    y: 0.,
                    w: 0.62,
                    h: 0.57,
                    exclude,
                };
                let mask = CompiledMask::new(&Settings {
                    filters: Default::default(),
                    zones: vec![zone],
                    sensitivity,
                });
                assert_eq!(mask.would_trigger(&sample), mask.score(&sample).triggered);
            }
        }
    }
}
