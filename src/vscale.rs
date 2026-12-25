//! Dynamic video resolution for one viewer of the share server.
//!
//! Decoding a 4K picture costs a viewer a lot of memory and CPU, and at the bitrates rate
//! control (rate.rs) settles on most of those pixels carry little detail anyway. Viewers that
//! announce ENC_ITDA_SCALED_VIDEO scale a smaller H.264 picture up to the rectangle, so while
//! the screen moves it is encoded at a size the link's bitrate can fill; the lossless repaint
//! sharpens it at full resolution once it stands still.
//!
//! The size is a step of the screen's: the largest whose pixels fit the budget of about a
//! quarter of the bitrate (bits/s) in pixels, never under 720p's worth. A new size means a
//! new encoder and an IDR, so a change must hold for HOLD, comes at most once every GAP, and
//! a step up needs UP_MARGIN of headroom (unless the bitrate is at its ceiling, where it can
//! only stay or fall: without that, a 4K screen that once dipped would never get its 2/3 back).
//!
//! A viewer may also say how large it shows the screen (ENC_ITDA_VIEW_SCALE): a 4K screen in a
//! 1280-pixel-wide window needs no more than 1/3 of it, whatever the bitrate allows.
//!
//! A screen wider or taller than an encoder takes (MOST) goes out at a step that isn't.

use std::time::{Duration, Instant};

/// Scale steps (numerator, denominator), largest first.
pub const STEPS: [(usize, usize); 5] = [(1, 1), (3, 4), (2, 3), (1, 2), (1, 3)];
/// Largest picture sent as video (hardware encoders and the viewers' decoders handle this).
pub const MOST: usize = 4096;
/// Bits a second per pixel of the budget, as a fraction (3.5): a 4K screen at its 16 Mbit/s
/// goes out at 2/3 (2560x1440), 1080p at its 4.1 Mbit/s at 3/4 (1440x810).
const BITS_PER_PIXEL: (u64, u64) = (7, 2);
/// The budget never drops below this many pixels.
const MIN_BUDGET: u64 = 1280 * 720;
/// How long a new choice must hold before it's taken.
const HOLD: Duration = Duration::from_secs(2);
/// Least time between two changes.
const GAP: Duration = Duration::from_secs(5);
/// Going up needs the budget to exceed the larger size's pixels by this much.
const UP_MARGIN: f64 = 1.2;

/// Pixels a picture of bitrate `bps` can use.
pub fn budget(bps: u32) -> u64 {
    (bps as u64 * BITS_PER_PIXEL.1 / BITS_PER_PIXEL.0).max(MIN_BUDGET)
}

/// The w×h screen at step `i`: rounded, even, at least 16×16.
pub fn scaled(w: usize, h: usize, i: usize) -> (usize, usize) {
    let (n, d) = STEPS[i];
    let f = |v: usize| (((v * n + d / 2) / d) & !1).max(16).min(v & !1);
    (f(w), f(h))
}

fn pixels(w: usize, h: usize, i: usize) -> u64 {
    let (sw, sh) = scaled(w, h, i);
    sw as u64 * sh as u64
}

/// The largest step whose pixels (times `margin`) fit `budget` (the smallest when none does).
fn fit(w: usize, h: usize, budget: u64, margin: f64) -> usize {
    (0..STEPS.len()).find(|&i| pixels(w, h, i) as f64 * margin <= budget as f64).unwrap_or(STEPS.len() - 1)
}

/// The largest step within MOST (the smallest when none is: no video then).
fn within(w: usize, h: usize) -> usize {
    (0..STEPS.len()).find(|&i| {
        let (sw, sh) = scaled(w, h, i);
        sw <= MOST && sh <= MOST
    }).unwrap_or(STEPS.len() - 1)
}

/// The step for a w×h screen at `bps`, without hysteresis.
pub fn choose(w: usize, h: usize, bps: u32) -> usize {
    fit(w, h, budget(bps), 1.0).max(within(w, h))
}

/// The smallest step a viewer showing the screen at `view` (thousandths of its size) still
/// gets every shown pixel from (3 % short of it is close enough: the viewer rounds up).
pub fn view_step(view: u32) -> usize {
    (0..STEPS.len()).rev().find(|&i| STEPS[i].0 as u64 * 1030 >= view as u64 * STEPS[i].1 as u64).unwrap_or(0)
}

/// Picks the video size for one viewer over time.
pub struct Scaler {
    src: (usize, usize),
    step: usize,
    /// The smallest step the viewer's view allows (0: any, the screen's size).
    view: usize,
    /// The view, not the bitrate, made the picture this small (`view_limited`).
    by_view: bool,
    /// A change waiting to hold: towards a smaller picture (true) or a larger one, and since.
    pending: Option<(bool, Instant)>,
    changed: Instant,
}

impl Scaler {
    pub fn new(now: Instant) -> Scaler {
        Scaler { src: (0, 0), step: 0, view: 0, by_view: false, pending: None, changed: now }
    }

    /// How large the viewer shows the screen, in thousandths (1000 or more: full size). Taken
    /// at the next `size`, with the same hysteresis as a bitrate change.
    pub fn set_view(&mut self, view: u32) {
        self.view = if view >= 1000 { 0 } else { view_step(view) };
    }

    /// The size to encode a w×h screen at, the bitrate being `bps` now (of at most `max`). A
    /// new screen size is chosen for at once; otherwise a change waits for the hysteresis.
    pub fn size(&mut self, w: usize, h: usize, bps: u32, max: u32, now: Instant) -> (usize, usize) {
        if self.src != (w, h) {
            let fits = choose(w, h, bps);
            *self = Scaler { src: (w, h), step: fits.max(self.view), view: self.view, by_view: self.view > fits, pending: None, changed: now };
            return scaled(w, h, self.step);
        }
        let b = budget(bps);
        let result = self.step_for(w, h, b, bps, max, now);
        self.by_view = self.view > 0 && self.step >= self.view && fit(w, h, b, 1.0).max(within(w, h)) < self.step;
        result
    }

    /// The picture is smaller than the bitrate allows because the viewer shows it that small:
    /// a bitrate for the picture's own size is then enough.
    pub fn view_limited(&self) -> bool {
        self.by_view
    }

    fn step_for(&mut self, w: usize, h: usize, b: u64, bps: u32, max: u32, now: Instant) -> (usize, usize) {
        let least = self.view.max(within(w, h));
        let down = fit(w, h, b, 1.0).max(least);
        let target = if down > self.step {
            down
        } else if down < self.step {
            fit(w, h, b, if bps >= max { 1.0 } else { UP_MARGIN }).max(least).min(self.step)
        } else {
            self.step
        };
        if target == self.step {
            self.pending = None;
        } else {
            let smaller = target > self.step;
            let since = match self.pending {
                Some((s, t)) if s == smaller => t,
                _ => now,
            };
            self.pending = Some((smaller, since));
            if now.duration_since(since) >= HOLD && now.duration_since(self.changed) >= GAP {
                self.step = target;
                self.pending = None;
                self.changed = now;
            }
        }
        scaled(w, h, self.step)
    }
}

/// Area-average (box) downscale of a sw×sh picture (rows of `stride` 0x00RRGGBB pixels) into
/// `dst`, dw×dh rows of `dst_stride`. Each output pixel averages the source pixels its area
/// covers, an edge pixel by the part of it that is covered: at 3/4 and 2/3, counting those
/// whole mixed two pixels where 1.33 or 1.5 belong and blurred text. Large pictures are split
/// into bands over a few threads.
#[allow(clippy::too_many_arguments)]
pub fn downscale(src: &[u32], stride: usize, sw: usize, sh: usize, dst: &mut [u32], dst_stride: usize, dw: usize, dh: usize) {
    assert!(dw <= sw && dh <= sh && dw > 0 && dh > 0 && dst.len() >= (dh - 1) * dst_stride + dw);
    let xs = Cover::new(sw, dw);
    let ys = Cover::new(sh, dh);
    let threads = if dw * dh >= 1 << 18 { std::thread::available_parallelism().map_or(1, |n| n.get()).min(4) } else { 1 };
    let band = dh.div_ceil(threads);
    if threads == 1 {
        return rows(src, stride, sw, &xs, &ys, dst, dst_stride, 0..dh);
    }
    std::thread::scope(|s| {
        for (i, part) in dst.chunks_mut(band * dst_stride).enumerate() {
            let (xs, ys) = (&xs, &ys);
            s.spawn(move || rows(src, stride, sw, xs, ys, part, dst_stride, i * band..((i + 1) * band).min(dh)));
        }
    });
}

/// The weights of an output pixel's source pixels along one axis add up to this: the most
/// that keeps a column's sum (255 * WEIGHT) in 16 bits.
const WEIGHT: usize = 256;

/// Along one axis, the source pixels each output pixel covers and how much of each.
struct Cover {
    /// Per output pixel: its first source pixel and where its weights are in `weights`.
    spans: Vec<(usize, std::ops::Range<usize>)>,
    weights: Vec<u16>,
}

impl Cover {
    /// `d` output pixels over `s` source pixels (d <= s).
    fn new(s: usize, d: usize) -> Cover {
        let mut c = Cover { spans: Vec::with_capacity(d), weights: Vec::new() };
        for i in 0..d {
            // In units of 1/d source pixel: the output covers [from, to), source pixel k [k*d, (k+1)*d).
            let (from, to) = (i * s, (i + 1) * s);
            let (first, end, at) = (from / d, to.div_ceil(d), c.weights.len());
            let mut done = 0;
            for k in first..end {
                // Rounded as a running total, so they always add up to WEIGHT.
                let upto = ((((k + 1) * d).min(to) - from) * WEIGHT + s / 2) / s;
                c.weights.push((upto - done) as u16);
                done = upto;
            }
            c.spans.push((first, at..c.weights.len()));
        }
        c
    }

    /// Output pixel `i`'s source pixels and their weights.
    fn of(&self, i: usize) -> impl Iterator<Item = (usize, u16)> + '_ {
        let (first, at) = &self.spans[i];
        (*first..).zip(self.weights[at.clone()].iter().copied())
    }
}

/// Output rows `range` of a downscale into `out` (which starts at row range.start).
#[allow(clippy::too_many_arguments)]
fn rows(src: &[u32], stride: usize, sw: usize, xs: &Cover, ys: &Cover, out: &mut [u32], dst_stride: usize, range: std::ops::Range<usize>) {
    // Weighted column sums, B, G, R and the unused byte in turn: at most 255 * WEIGHT each.
    let mut col = vec![0u16; sw * 4];
    let start = range.start;
    for y in range {
        // The rows' column sums first (contiguous, vectorizes), then each output's columns.
        for (i, (sy, n)) in ys.of(y).enumerate() {
            let row = &src[sy * stride..sy * stride + sw];
            // SAFETY: any u32 is four valid bytes, and bytes need no alignment. (B first: the
            // hosts that scale are little-endian.)
            let row = unsafe { std::slice::from_raw_parts(row.as_ptr() as *const u8, sw * 4) };
            if i == 0 {
                col.iter_mut().zip(row).for_each(|(c, &v)| *c = v as u16 * n);
            } else {
                col.iter_mut().zip(row).for_each(|(c, &v)| *c += v as u16 * n);
            }
        }
        let at = (y - start) * dst_stride;
        for (o, (first, at)) in out[at..at + xs.spans.len()].iter_mut().zip(&xs.spans) {
            let weights = &xs.weights[at.clone()];
            // Two channels to a u64, 32 bits apart: a sum is at most 255 * WEIGHT * WEIGHT.
            const HALF: u64 = (WEIGHT * WEIGHT / 2) as u64;
            const SHIFT: u32 = (WEIGHT * WEIGHT).trailing_zeros();
            let (mut br, mut g) = (HALF | HALF << 32, HALF);
            for (c, &n) in col[first * 4..(first + weights.len()) * 4].chunks_exact(4).zip(weights) {
                br += (c[0] as u64 | (c[2] as u64) << 32) * n as u64;
                g += c[1] as u64 * n as u64;
            }
            *o = ((br >> (32 + SHIFT)) << 16 | (g >> SHIFT) << 8 | (br & 0xffff_ffff) >> SHIFT) as u32;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn steps_are_even_and_keep_the_aspect() {
        assert_eq!(scaled(3840, 2160, 2), (2560, 1440));
        assert_eq!(scaled(3840, 2160, 4), (1280, 720));
        assert_eq!(scaled(1920, 1080, 1), (1440, 810));
        assert_eq!(scaled(1512, 982, 1), (1134, 736));
        assert_eq!(scaled(1921, 1081, 0), (1920, 1080));
        for (w, h) in [(3840, 2160), (1512, 982), (2560, 1600), (3024, 1964), (1366, 768)] {
            for i in 0..STEPS.len() {
                let (sw, sh) = scaled(w, h, i);
                assert!(sw % 2 == 0 && sh % 2 == 0 && sw <= w && sh <= h);
                let aspect = |a: usize, b: usize| a as f64 / b as f64;
                assert!((aspect(sw, sh) - aspect(w, h)).abs() < 0.01, "{w}x{h} step {i}: {sw}x{sh}");
            }
        }
    }

    #[test]
    fn size_follows_the_bitrate() {
        let pick = |w, h, bps| scaled(w, h, choose(w, h, bps));
        let bitrate = crate::server::video_bitrate;
        assert_eq!(pick(3840, 2160, bitrate(3840, 2160)), (2560, 1440), "4K at 16 Mbit/s: 2/3");
        assert_eq!(pick(3840, 2160, 3_000_000), (1280, 720), "4K pushed to 3 Mbit/s: 1/3");
        assert_eq!(pick(3840, 2160, 1_000_000), (1280, 720), "never under the smallest step");
        assert_eq!(pick(3840, 2160, 40_000_000), (3840, 2160));
        // 1080p at its 4.1 Mbit/s: a budget of 1.18 Mpx, which 3/4 (1.17 Mpx) fits.
        assert_eq!(pick(1920, 1080, bitrate(1920, 1080)), (1440, 810));
        assert_eq!(pick(1920, 1080, 4_700_000), (1440, 810));
        // A screen within the 720p floor is never scaled.
        assert_eq!(pick(1280, 720, 600_000), (1280, 720));
        assert_eq!(pick(1024, 768, bitrate(1024, 768)), (1024, 768));
    }

    #[test]
    fn changes_hold_and_are_spaced() {
        let s = |secs: f64| Duration::from_secs_f64(secs);
        const MAX: u32 = 16_000_000;
        let t0 = Instant::now();
        let mut sc = Scaler::new(t0);
        assert_eq!(sc.size(3840, 2160, MAX, MAX, t0), (2560, 1440), "a new screen: at once");
        // The rate falls: the smaller size only after it held 2 s, and not within 5 s of the start.
        assert_eq!(sc.size(3840, 2160, 3_000_000, MAX, t0 + s(1.0)), (2560, 1440));
        assert_eq!(sc.size(3840, 2160, 3_000_000, MAX, t0 + s(3.5)), (2560, 1440), "held, but 5 s not up");
        assert_eq!(sc.size(3840, 2160, 3_000_000, MAX, t0 + s(5.0)), (1280, 720));
        // A short recovery isn't followed; back at the ceiling, 2/3 again (no margin needed there).
        let t1 = t0 + s(11.0);
        assert_eq!(sc.size(3840, 2160, MAX, MAX, t1), (1280, 720));
        assert_eq!(sc.size(3840, 2160, 3_000_000, MAX, t1 + s(1.0)), (1280, 720));
        assert_eq!(sc.size(3840, 2160, MAX, MAX, t1 + s(2.5)), (1280, 720), "the 2 s start again");
        assert_eq!(sc.size(3840, 2160, MAX, MAX, t1 + s(4.6)), (2560, 1440));
        // Below the ceiling, up needs 20 % headroom: 4K at 3/4 is 4.67 Mpx; 19 Mbit/s (a
        // 5.43 Mpx budget) isn't enough, 23 Mbit/s (6.57 Mpx) is.
        let t2 = t1 + s(20.0);
        assert_eq!(sc.size(3840, 2160, 19_000_000, 40_000_000, t2), (2560, 1440));
        assert_eq!(sc.size(3840, 2160, 19_000_000, 40_000_000, t2 + s(3.0)), (2560, 1440));
        assert_eq!(sc.size(3840, 2160, 23_000_000, 40_000_000, t2 + s(5.0)), (2560, 1440));
        assert_eq!(sc.size(3840, 2160, 23_000_000, 40_000_000, t2 + s(7.0)), (2880, 1620));
        // Below the ceiling and without the headroom: 15 of 20 Mbit/s from 1/3 goes to 1/2 only.
        let mut low = Scaler::new(t0);
        low.size(3840, 2160, 3_000_000, 20_000_000, t0);
        low.size(3840, 2160, 15_000_000, 20_000_000, t0 + s(6.0));
        assert_eq!(low.size(3840, 2160, 15_000_000, 20_000_000, t0 + s(8.0)), (1920, 1080));
        // Falling through several steps is one change of direction: it keeps its 2 s.
        let t3 = t2 + s(20.0);
        assert_eq!(sc.size(3840, 2160, 12_000_000, MAX, t3), (2880, 1620));
        assert_eq!(sc.size(3840, 2160, 3_000_000, MAX, t3 + s(1.0)), (2880, 1620));
        assert_eq!(sc.size(3840, 2160, 3_000_000, MAX, t3 + s(2.0)), (1280, 720));
        // Another screen size starts over at once.
        assert_eq!(sc.size(1920, 1080, MAX, MAX, t3 + s(2.5)), (1920, 1080));
    }

    /// However much the bitrate allows, never a picture larger than an encoder takes.
    #[test]
    fn a_very_wide_screen_stays_within_the_encoder() {
        let s = |secs: f64| Duration::from_secs_f64(secs);
        const PLENTY: u32 = 100_000_000;
        let t0 = Instant::now();
        for (w, h, picture) in [
            (5120, 1440, (3840, 1080)),
            (5120, 800, (3840, 600)),
            (6016, 3384, (4010, 2256)),
            (7680, 2160, (3840, 1080)),
            (1440, 5120, (1080, 3840)),
            (4096, 2160, (4096, 2160)),
        ] {
            let mut sc = Scaler::new(t0);
            assert_eq!(sc.size(w, h, PLENTY, PLENTY, t0), picture);
            assert!(!sc.view_limited());
            // Down with the bitrate, and back up no further than that.
            sc.size(w, h, 1_000_000, PLENTY, t0 + s(6.0));
            let low = sc.size(w, h, 1_000_000, PLENTY, t0 + s(9.0));
            assert!(low.0 < picture.0, "{w}x{h}: {low:?}");
            sc.size(w, h, PLENTY, PLENTY, t0 + s(20.0));
            assert_eq!(sc.size(w, h, PLENTY, PLENTY, t0 + s(23.0)), picture);
        }
        // Past three times that, no step is small enough.
        assert!(Scaler::new(t0).size(15360, 2160, PLENTY, PLENTY, t0).0 > MOST);
    }

    #[test]
    fn the_view_caps_the_size() {
        let s = |secs: f64| Duration::from_secs_f64(secs);
        const MAX: u32 = 16_000_000;
        // A 4K screen in a 1280-wide window (the viewer rounds 1/3 up to 334): 1/3; in a
        // 1920-wide one 1/2; shown at 0.7 still 3/4; at full size or larger, what the bitrate allows.
        assert_eq!(view_step(334), 4);
        assert_eq!(view_step(500), 3);
        assert_eq!(view_step(700), 1);
        assert_eq!(view_step(1000), 0);
        let t0 = Instant::now();
        let mut sc = Scaler::new(t0);
        sc.set_view(334);
        assert_eq!(sc.size(3840, 2160, MAX, MAX, t0), (1280, 720), "a new screen: at once");
        assert!(sc.view_limited());
        // The window grows: up after the hold, never past what the bitrate allows.
        sc.set_view(1000);
        assert_eq!(sc.size(3840, 2160, MAX, MAX, t0 + s(4.0)), (1280, 720));
        assert_eq!(sc.size(3840, 2160, MAX, MAX, t0 + s(6.5)), (2560, 1440));
        assert!(!sc.view_limited(), "the bitrate's size");
        // It shrinks again, and the bitrate falls too: the smaller of the two wins.
        sc.set_view(500);
        assert_eq!(sc.size(3840, 2160, MAX, MAX, t0 + s(12.0)), (2560, 1440));
        assert_eq!(sc.size(3840, 2160, MAX, MAX, t0 + s(14.0)), (1920, 1080));
        assert_eq!(sc.size(3840, 2160, 3_000_000, MAX, t0 + s(20.0)), (1920, 1080));
        assert_eq!(sc.size(3840, 2160, 3_000_000, MAX, t0 + s(22.0)), (1280, 720));
        assert!(!sc.view_limited(), "the bitrate would have it this small anyway");
    }

    #[test]
    fn downscale_averages_areas() {
        // 6x4 → 3x2 (½): each output is a 2x2 average.
        let (sw, sh, stride) = (6, 4, 8);
        let mut src = vec![0xdead_beefu32; stride * sh];
        for y in 0..sh {
            for x in 0..sw {
                src[y * stride + x] = ((x * 40) as u32) << 16 | ((y * 60) as u32) << 8 | (x * 10 + y) as u32;
            }
        }
        let mut dst = vec![0u32; 4 * 2];
        downscale(&src, stride, sw, sh, &mut dst, 4, 3, 2);
        for y in 0..2 {
            for x in 0..3 {
                let avg = |f: &dyn Fn(usize, usize) -> u32| {
                    let s: u32 = [(0, 0), (1, 0), (0, 1), (1, 1)].iter().map(|(dx, dy)| f(2 * x + dx, 2 * y + dy)).sum();
                    (s + 2) / 4
                };
                let want = avg(&|x, _| (x * 40) as u32) << 16 | avg(&|_, y| (y * 60) as u32) << 8 | avg(&|x, y| (x * 10 + y) as u32);
                assert_eq!(dst[y * 4 + x], want, "({x},{y})");
            }
            assert_eq!(dst[y * 4 + 3], 0, "past the row untouched");
        }
        // Solid stays solid at any ratio; 2/3 of a 1-px checkerboard is near mid grey.
        let solid = vec![0x12_3456u32; 9 * 6];
        let mut out = vec![0u32; 6 * 4];
        downscale(&solid, 9, 9, 6, &mut out, 6, 6, 4);
        assert!(out.iter().all(|&p| p == 0x12_3456));
        let check: Vec<u32> = (0..9 * 6).map(|i| if (i % 9 + i / 9) % 2 == 0 { 0xff_ffff } else { 0 }).collect();
        downscale(&check, 9, 9, 6, &mut out, 6, 6, 4);
        for &p in &out {
            for c in [p >> 16, (p >> 8) & 255, p & 255] {
                assert!((0x50..=0xb0).contains(&c), "{p:06x}");
            }
        }
    }

    /// A source pixel two outputs share counts in each only by the part each covers.
    #[test]
    fn downscale_weighs_partly_covered_pixels() {
        let scale = |src: &[u32], dw: usize| {
            let mut dst = vec![0u32; dw];
            downscale(src, src.len(), src.len(), 1, &mut dst, dw, dw, 1);
            dst
        };
        // 2/3: output 0 is all of pixel 0 and half of pixel 1, output 1 the rest.
        let near = |got: u32, want: f64| (got as f64 - want).abs() <= 255.0 / WEIGHT as f64;
        let got = scale(&[0xff, 0xff00, 0xff_0000], 2);
        for (p, [b, g, r]) in got.iter().zip([[170.0, 85.0, 0.0], [0.0, 85.0, 170.0]]) {
            assert!(near(p & 255, b) && near(p >> 8 & 255, g) && near(p >> 16, r), "{got:06x?}");
        }
        // 3/4: a one-pixel line keeps 3/4 of its contrast where it falls into one output, and
        // the ones that don't touch it stay clean.
        let got = scale(&[0xff, 0, 0, 0], 3);
        assert!(near(got[0], 191.25) && got[1..] == [0, 0], "{got:06x?}");
        // Whatever the ratio, the weights add up, stay inside the picture and cover all of it.
        for (s, d) in [(3840, 2560), (3840, 2880), (982, 736), (1081, 720), (1366, 456), (4096, 1366), (7, 7), (5, 1)] {
            let c = Cover::new(s, d);
            let mut seen = vec![false; s];
            for i in 0..d {
                assert_eq!(c.of(i).map(|(_, n)| n).sum::<u16>(), WEIGHT as u16, "{s}->{d} at {i}");
                c.of(i).for_each(|(k, n)| seen[k] |= n > 0);
            }
            assert!(seen.iter().all(|&x| x), "{s}->{d}");
        }
        // The largest sums don't spill into the next channel.
        assert!(scale(&[0xff_ffff; 9], 4).iter().all(|&p| p == 0xff_ffff));
    }

    /// Both axes against the exact area average, at every step's ratio and odd ones, with
    /// rows wider than the picture.
    #[test]
    fn downscale_matches_the_exact_area_average() {
        for (sw, sh, dw, dh) in [(48, 36, 36, 27), (48, 36, 32, 24), (48, 36, 24, 18), (48, 36, 16, 12), (37, 29, 28, 20), (29, 41, 29, 30)] {
            let stride = sw + 3;
            let mut seed = 7u32;
            let src: Vec<u32> = (0..stride * sh).map(|_| { seed = seed.wrapping_mul(1664525).wrapping_add(1013904223); seed >> 8 }).collect();
            let mut dst = vec![0u32; dw * dh];
            downscale(&src, stride, sw, sh, &mut dst, dw, dw, dh);
            // How much of source pixel k output i covers, in source pixels.
            let part = |i: usize, k: usize, s: usize, d: usize| {
                let (from, to) = ((i * s) as f64 / d as f64, ((i + 1) * s) as f64 / d as f64);
                (to.min(k as f64 + 1.0) - from.max(k as f64)).max(0.0)
            };
            for (i, &got) in dst.iter().enumerate() {
                for shift in [0, 8, 16] {
                    let mut want = 0.0;
                    for y in 0..sh {
                        for x in 0..sw {
                            want += (src[y * stride + x] >> shift & 255) as f64 * part(i % dw, x, sw, dw) * part(i / dw, y, sh, dh);
                        }
                    }
                    want /= (sw * sh) as f64 / (dw * dh) as f64;
                    let got = (got >> shift & 255) as f64;
                    assert!((got - want).abs() <= 2.0, "{sw}x{sh} -> {dw}x{dh} at {i}: {got} vs {want}");
                }
            }
        }
    }

    #[test]
    fn banded_downscale_matches_one_band() {
        let (w, h) = (1500, 1000);
        let src: Vec<u32> = (0..w * h).map(|i| (i as u32).wrapping_mul(2654435761) & 0xff_ffff).collect();
        let (dw, dh) = (1000, 666);
        assert!(dw * dh >= 1 << 18);
        let mut banded = vec![0u32; dw * dh];
        downscale(&src, w, w, h, &mut banded, dw, dw, dh);
        let mut one = vec![0u32; dw * dh];
        rows(&src, w, w, &Cover::new(w, dw), &Cover::new(h, dh), &mut one, dw, 0..dh);
        assert!(banded == one);
    }

    /// `cargo test --release downscale_time -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn downscale_time() {
        let (w, h) = (3840, 2160);
        let src: Vec<u32> = (0..w * h).map(|i| (i as u32).wrapping_mul(2654435761) & 0xff_ffff).collect();
        for i in 1..STEPS.len() {
            let (dw, dh) = scaled(w, h, i);
            let mut dst = vec![0u32; dw * dh];
            let t = Instant::now();
            for _ in 0..10 {
                downscale(&src, w, w, h, &mut dst, dw, dw, dh);
            }
            println!("{w}x{h} -> {dw}x{dh}: {:.2} ms", t.elapsed().as_secs_f64() * 100.0);
        }
    }
}
