//! Region video: which part of the screen goes out as H.264, for one viewer.
//!
//! Sending the whole screen as video whenever something larger than a caret moves blurs text
//! that never changed: the picture is scaled to what the bitrate can fill. Here only a box
//! around the motion is video, at the screen's own pixels; everything outside it stays (or
//! becomes again) lossless. When the motion is too large or too scattered for a box, the whole
//! screen is video as before.
//!
//! This module only decides; server.rs encodes and sends. Its one invariant: a tile that isn't
//! `lossy` looks to the viewer exactly as the last sent frame.

use std::time::{Duration, Instant};

pub const TILE: usize = 64;
/// Box edges lie on this grid, so that small movements don't make a new stream (a key frame).
const GRID: usize = 128;
/// A box that must grow does so on a coarser one, to make the next growth less likely.
const GROW_GRID: usize = 256;
const MIN_SIDE: usize = 256;
/// More growths than this within GROW_WINDOW: the motion isn't one box's, send the whole screen.
const MAX_GROWS: usize = 3;
const GROW_WINDOW: Duration = Duration::from_secs(1);
/// A box whose own content stood still this long isn't grown to reach motion elsewhere.
const IDLE: Duration = Duration::from_millis(200);
/// Motion must have used at most half the box for this long before the box shrinks.
const SHRINK_AFTER: Duration = Duration::from_secs(2);
/// Motion must have fitted a box for this long before whole-screen video ends for one.
const SETTLE: Duration = Duration::from_secs(1);
/// After a box gave way to whole-screen video, no new one until the large motion paused this
/// long. Each change of kind is a key frame and, for a box, a lossless repaint of the rest: on a
/// page scrolled every few seconds that costs more than it gives. Twice as long each time it
/// happens again within PAUSE_MEMORY, up to PAUSE_MOST.
const PAUSE: Duration = Duration::from_secs(4);
const PAUSE_MOST: Duration = Duration::from_secs(32);
const PAUSE_MEMORY: Duration = Duration::from_secs(30);

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Rect {
    pub x: usize,
    pub y: usize,
    pub w: usize,
    pub h: usize,
}

impl Rect {
    pub fn area(&self) -> usize {
        self.w * self.h
    }

    fn contains(&self, o: &Rect) -> bool {
        self.x <= o.x && self.y <= o.y && self.x + self.w >= o.x + o.w && self.y + self.h >= o.y + o.h
    }

    fn union(&self, o: &Rect) -> Rect {
        let (x, y) = (self.x.min(o.x), self.y.min(o.y));
        Rect { x, y, w: (self.x + self.w).max(o.x + o.w) - x, h: (self.y + self.h).max(o.y + o.h) - y }
    }
}

/// How the changed tiles of one frame go out.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Plan {
    /// All of them losslessly.
    Exact,
    /// This box as video, those outside it losslessly.
    Box(Rect),
    /// The whole screen as video.
    Whole,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Mode {
    None,
    Box(Rect),
    Whole,
}

pub struct Region {
    w: usize,
    h: usize,
    cols: usize,
    rows: usize,
    /// The most tiles a lossless change may touch.
    small: usize,
    /// How long a tile stands still before its lossy picture is repainted.
    refine: Duration,
    lossy: Vec<bool>,
    /// When each tile last changed.
    last: Vec<Option<Instant>>,
    mode: Mode,
    /// When the current box was chosen.
    since: Option<Instant>,
    grows: Vec<Instant>,
    /// While the whole screen is video: since when its motion would fit a box.
    fits_since: Option<Instant>,
    /// The last box: used again where it suits, since its stream can simply go on.
    last_box: Option<Rect>,
    /// See PAUSE: how long the last pause was, and until when there is no new box.
    pause: Duration,
    paused_until: Option<Instant>,
}

impl Region {
    pub fn new(refine: Duration) -> Region {
        Region { w: 0, h: 0, cols: 0, rows: 0, small: 0, refine, lossy: Vec::new(), last: Vec::new(), mode: Mode::None, since: None, grows: Vec::new(), fits_since: None, last_box: None, pause: Duration::ZERO, paused_until: None }
    }

    /// The screen is w×h, `small` tiles at most go out losslessly. A new size starts over.
    pub fn screen(&mut self, w: usize, h: usize, small: usize) {
        self.small = small;
        if (w, h) == (self.w, self.h) {
            return;
        }
        let (cols, rows) = (w.div_ceil(TILE), h.div_ceil(TILE));
        *self = Region { w, h, cols, rows, small, lossy: vec![true; cols * rows], last: vec![None; cols * rows], ..Region::new(self.refine) };
    }

    /// The tiles in which `frame` differs from `prev`.
    pub fn changed(&self, frame: &[u32], prev: &[u32]) -> Vec<usize> {
        (0..self.cols * self.rows)
            .filter(|&t| {
                let r = self.tile(t);
                (r.y..r.y + r.h).any(|y| frame[y * self.w + r.x..][..r.w] != prev[y * self.w + r.x..][..r.w])
            })
            .collect()
    }

    /// Tile `t`'s pixels.
    pub fn tile(&self, t: usize) -> Rect {
        let (x, y) = (t % self.cols * TILE, t / self.cols * TILE);
        Rect { x, y, w: TILE.min(self.w - x), h: TILE.min(self.h - y) }
    }

    fn inside(&self, t: usize, b: &Rect) -> bool {
        let r = self.tile(t);
        r.x < b.x + b.w && b.x < r.x + r.w && r.y < b.y + b.h && b.y < r.y + r.h
    }

    /// Decide for a frame in which the tiles `changed` differ from the last sent one. A box may
    /// be at most `max_area` pixels; `cheap` tells whether tiles are small when sent losslessly.
    /// Without `roomy` (a link that fills) there are no boxes: whole-screen video adapts to it.
    pub fn plan(&mut self, changed: &[usize], max_area: usize, roomy: bool, mut cheap: impl FnMut(&[usize]) -> bool, now: Instant) -> Plan {
        for &t in changed {
            self.last[t] = Some(now);
        }
        // Only a caret or a spinner moved lately: no video, so that the picture gets sharp.
        if self.mode != Mode::None && self.active(self.refine, now).len() <= self.small {
            self.set(Mode::None, now);
        }
        let max_area = if roomy { max_area } else { 0 };
        let paused = self.paused_until.is_some_and(|t| now < t);
        if paused && self.mode == Mode::Whole && self.grid(self.bounds(changed), GRID).area() > max_area {
            self.paused_until = Some(now + self.pause);
        }
        let mut few = |tiles: &[usize], small: usize| tiles.is_empty() || (tiles.len() <= small && cheap(tiles));
        // (A box that is too large now, for a slower link or a smaller window, is none.)
        let too_large = matches!(self.mode, Mode::Box(b) if b.area() > max_area);
        match if too_large { Mode::None } else { self.mode } {
            Mode::None => {
                if few(changed, self.small) {
                    return Plan::Exact;
                }
                let next = self.pick(changed, max_area, &mut few).filter(|_| !paused).map_or(Mode::Whole, Mode::Box);
                self.set(next, now);
            }
            Mode::Box(b) => {
                let (within, outside): (Vec<usize>, Vec<usize>) = changed.iter().partition(|&&t| self.inside(t, &b));
                if few(&outside, self.small) {
                    if within.is_empty() {
                        return Plan::Exact;
                    }
                    if self.since.is_some_and(|t| now.duration_since(t) >= SHRINK_AFTER) {
                        let used: Vec<usize> = self.active(SHRINK_AFTER, now).into_iter().filter(|&t| self.inside(t, &b)).collect();
                        let small = self.grid(self.bounds(&used), GRID);
                        if small.area() * 2 <= b.area() {
                            self.set(Mode::Box(small), now);
                        }
                    }
                } else {
                    let idle = within.is_empty() && !self.active(IDLE, now).iter().any(|&t| self.inside(t, &b));
                    self.grows.retain(|&t| now.duration_since(t) < GROW_WINDOW);
                    self.grows.push(now);
                    let next = if self.grows.len() > MAX_GROWS {
                        None
                    } else if idle {
                        self.pick(&outside, max_area, &mut few)
                    } else {
                        let all = b.union(&self.bounds(&outside));
                        [GROW_GRID, GRID].into_iter().map(|g| self.grid(all, g)).find(|r| r.area() <= max_area)
                    };
                    if next.is_none() {
                        self.pause(now);
                    }
                    self.set(next.map_or(Mode::Whole, Mode::Box), now);
                }
            }
            Mode::Whole => {
                let moving = self.active(SETTLE, now);
                let fits = !paused && !moving.is_empty() && self.grid(self.bounds(&moving), GRID).area() <= max_area;
                self.fits_since = if fits { self.fits_since.or(Some(now)) } else { None };
                if self.fits_since.is_some_and(|t| now.duration_since(t) >= SETTLE) {
                    let b = self.grid(self.bounds(&moving), GRID);
                    self.set(Mode::Box(b), now);
                }
            }
        }
        match self.mode {
            Mode::Box(b) => Plan::Box(b),
            _ => Plan::Whole,
        }
    }

    /// A box ends in whole-screen video: see PAUSE.
    fn pause(&mut self, now: Instant) {
        let again = self.paused_until.is_some_and(|t| now.saturating_duration_since(t) < PAUSE_MEMORY);
        self.pause = if again { (self.pause * 2).min(PAUSE_MOST) } else { PAUSE };
        self.paused_until = Some(now + self.pause);
    }

    fn set(&mut self, mode: Mode, now: Instant) {
        if let Mode::Box(b) = mode {
            self.last_box = Some(b);
        }
        if self.mode != mode {
            (self.mode, self.since, self.fits_since) = (mode, Some(now), None);
        }
    }

    /// A box for `changed`: around their largest cluster if the others are few, else around all.
    fn pick(&self, changed: &[usize], max_area: usize, few: &mut impl FnMut(&[usize], usize) -> bool) -> Option<Rect> {
        let seed = self.grid(self.bounds(&self.cluster(changed)), GRID);
        let rest: Vec<usize> = changed.iter().copied().filter(|&t| !self.inside(t, &seed)).collect();
        let want = if few(&rest, self.small) { seed } else { self.grid(self.bounds(changed), GRID) };
        if want.area() > max_area {
            return None;
        }
        Some(self.last_box.filter(|l| l.contains(&want) && l.area() <= max_area && l.area() <= want.area() * 4).unwrap_or(want))
    }

    /// The largest group of `changed` tiles with gaps of at most one tile.
    fn cluster(&self, changed: &[usize]) -> Vec<usize> {
        let mut left = vec![false; self.cols * self.rows];
        changed.iter().for_each(|&t| left[t] = true);
        let mut best = Vec::new();
        for &start in changed {
            if !std::mem::take(&mut left[start]) {
                continue;
            }
            let (mut group, mut i) = (vec![start], 0);
            while i < group.len() {
                let (c, r) = (group[i] % self.cols, group[i] / self.cols);
                for y in r.saturating_sub(2)..(r + 3).min(self.rows) {
                    for x in c.saturating_sub(2)..(c + 3).min(self.cols) {
                        if std::mem::take(&mut left[y * self.cols + x]) {
                            group.push(y * self.cols + x);
                        }
                    }
                }
                i += 1;
            }
            if group.len() > best.len() {
                best = group;
            }
        }
        best
    }

    /// The smallest rectangle around `tiles` (not empty).
    fn bounds(&self, tiles: &[usize]) -> Rect {
        tiles.iter().map(|&t| self.tile(t)).reduce(|a, b| a.union(&b)).unwrap_or(Rect { x: 0, y: 0, w: 0, h: 0 })
    }

    /// `r` widened to a grid of `g` pixels and at least MIN_SIDE, within the even screen.
    fn grid(&self, r: Rect, g: usize) -> Rect {
        let side = |at: usize, len: usize, max: usize| {
            let mut a = at / g * g;
            let b = (at + len).next_multiple_of(g).max(a + MIN_SIDE).min(max);
            if b - a.min(b) < MIN_SIDE {
                a = (b.saturating_sub(MIN_SIDE) / g * g).min(a);
            }
            (a, b - a)
        };
        let ((x, w), (y, h)) = (side(r.x, r.w, self.w & !1), side(r.y, r.h, self.h & !1));
        Rect { x, y, w, h }
    }

    /// The tiles that changed within the last `d`.
    fn active(&self, d: Duration, now: Instant) -> Vec<usize> {
        (0..self.last.len()).filter(|&t| self.last[t].is_some_and(|l| now.duration_since(l) < d)).collect()
    }

    /// Lossy tiles outside `video` that stood still long enough to be repainted losslessly, and
    /// whether to do so at once (no video running) or a few at a time (next to a moving box).
    pub fn repairs(&self, video: Option<Rect>, now: Instant) -> (Vec<usize>, bool) {
        let video = video.or(if let Mode::Box(b) = self.mode { Some(b) } else { None });
        let due = |t: usize| self.lossy[t] && self.last[t].is_none_or(|l| now.duration_since(l) >= self.refine) && !video.is_some_and(|b| self.inside(t, &b));
        ((0..self.lossy.len()).filter(|&t| due(t)).collect(), self.mode == Mode::None)
    }

    /// Tile `t` lies in `b`.
    pub fn covers(&self, b: &Rect, t: usize) -> bool {
        self.inside(t, b)
    }

    /// `b` went out as video.
    pub fn sent_video(&mut self, b: &Rect) {
        for t in 0..self.lossy.len() {
            if self.inside(t, b) {
                self.lossy[t] = true;
            }
        }
    }

    /// Tile `t` went out losslessly.
    pub fn sent_exact(&mut self, t: usize) {
        self.lossy[t] = false;
    }

    /// The whole screen went out, as video or losslessly.
    pub fn sent_all(&mut self, lossless: bool) {
        self.lossy.fill(!lossless);
    }

    /// The viewer's picture is the last sent frame, exactly.
    pub fn exact(&self) -> bool {
        !self.lossy.contains(&true)
    }
}

/// How many bytes of lossless repairs may go next to a moving box. A tile's size is only known
/// once it is encoded, and one can be larger than a whole update's part of the bitrate: what it
/// takes too much is paid back by the updates that follow.
#[derive(Default)]
pub struct Repair(i64);

impl Repair {
    /// An update of `sent` bytes so far, whose part of the bitrate is `share`: it adds what it
    /// leaves of that, at least an eighth (they must come at all). Unused, no more than three
    /// updates' part is kept.
    pub fn update(&mut self, share: usize, sent: usize) {
        self.0 = (self.0 + share.saturating_sub(sent).max(share / 8) as i64).min(3 * share as i64);
    }

    /// Another tile may go.
    pub fn ready(&self) -> bool {
        self.0 > 0
    }

    pub fn sent(&mut self, bytes: usize) {
        self.0 -= bytes as i64;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const REFINE: Duration = Duration::from_millis(500);

    #[test]
    fn repairs_next_to_video_stay_within_their_part() {
        let share = 8000;
        for (video, tile, part) in [(share, 12_000, share / 8), (share, 500, share / 8), (2 * share, 12_000, share / 8), (share / 2, 12_000, share / 2)] {
            let (mut r, mut sent) = (Repair::default(), 0);
            for _ in 0..600 {
                r.update(share, video);
                while r.ready() {
                    r.sent(tile);
                    sent += tile;
                }
            }
            assert!(sent >= 600 * part && sent < 600 * part + tile, "{video} {tile}: {sent}");
        }
        // Long unused, it doesn't all go at once.
        let mut r = Repair::default();
        (0..600).for_each(|_| r.update(share, 0));
        r.sent(3 * share);
        assert!(!r.ready());
    }
    const HALF: usize = 1920 * 1080 / 2;

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    fn hd() -> Region {
        let mut r = Region::new(REFINE);
        r.screen(1920, 1080, 10);
        r.sent_all(true);
        r
    }

    /// The tiles of columns c0..c1 and rows r0..r1 (30 columns at 1080p).
    fn tiles(c0: usize, c1: usize, r0: usize, r1: usize) -> Vec<usize> {
        (r0..r1).flat_map(|r| (c0..c1).map(move |c| r * 30 + c)).collect()
    }

    /// Plan one frame and send it as server.rs does.
    fn frame(r: &mut Region, changed: &[usize], cheap: bool, now: Instant) -> Plan {
        let plan = r.plan(changed, HALF, true, |_| cheap, now);
        let video = match plan {
            Plan::Whole => {
                r.sent_all(false);
                return plan;
            }
            Plan::Box(b) => Some(b),
            Plan::Exact => None,
        };
        if let Some(b) = video {
            r.sent_video(&b);
        }
        for &t in changed {
            if !video.is_some_and(|b| r.covers(&b, t)) {
                r.sent_exact(t);
            }
        }
        for t in r.repairs(video, now).0 {
            r.sent_exact(t);
        }
        plan
    }

    #[test]
    fn a_few_cheap_tiles_stay_lossless() {
        let (mut r, t) = (hd(), Instant::now());
        assert_eq!(frame(&mut r, &[31], true, t), Plan::Exact);
        assert!(r.exact());
        // As few, but as detailed as a photo: video, in the smallest box.
        assert_eq!(frame(&mut r, &[31], false, t), Plan::Box(Rect { x: 0, y: 0, w: 256, h: 256 }));
        assert!(!r.exact());
    }

    #[test]
    fn a_moving_window_is_one_steady_box_and_ends_exact() {
        let (mut r, t0) = (hd(), Instant::now());
        let window = tiles(4, 10, 4, 8);
        let b = Rect { x: 256, y: 256, w: 384, h: 256 };
        for i in 0..300 {
            assert_eq!(frame(&mut r, &window, false, t0 + ms(i * 16)), Plan::Box(b), "frame {i}");
        }
        assert!(!r.lossy[0] && r.lossy[window[0]], "only the box is lossy");
        let end = t0 + ms(299 * 16);
        assert!(r.repairs(None, end + ms(499)).0.is_empty());
        assert_eq!(frame(&mut r, &[], true, end + ms(500)), Plan::Exact);
        assert!(r.exact(), "repainted once still");
    }

    #[test]
    fn a_caret_next_to_the_box_is_lossless_and_cannot_keep_video_going() {
        let (mut r, t0) = (hd(), Instant::now());
        let mut both = tiles(4, 10, 4, 8);
        both.push(16 * 30 + 25);
        let b = Plan::Box(Rect { x: 256, y: 256, w: 384, h: 256 });
        assert_eq!(frame(&mut r, &both, true, t0), b);
        assert!(!r.lossy[16 * 30 + 25]);
        // Only the caret, every 200 ms.
        for i in 1..=2 {
            assert_eq!(frame(&mut r, &[16 * 30 + 25], true, t0 + ms(i * 200)), Plan::Exact);
            assert!(!r.exact(), "the box waits for REFINE");
        }
        assert_eq!(frame(&mut r, &[16 * 30 + 25], true, t0 + ms(600)), Plan::Exact);
        assert!(r.exact());
    }

    #[test]
    fn large_or_scattered_motion_is_whole_screen_video() {
        let (mut r, t) = (hd(), Instant::now());
        assert_eq!(frame(&mut r, &tiles(0, 30, 0, 17), false, t), Plan::Whole);
        let (mut r, mut corners) = (hd(), tiles(0, 4, 0, 4));
        corners.extend(tiles(26, 30, 13, 17));
        assert_eq!(frame(&mut r, &corners, false, t), Plan::Whole);
    }

    #[test]
    fn whole_screen_video_settles_into_a_box_and_the_rest_is_repainted() {
        let (mut r, t0) = (hd(), Instant::now());
        frame(&mut r, &tiles(0, 30, 0, 17), false, t0);
        let window = tiles(4, 10, 4, 8);
        let mut boxed = None;
        for i in 1..300 {
            let now = t0 + ms(i * 16);
            match frame(&mut r, &window, false, now) {
                Plan::Box(b) => {
                    assert_eq!(b, Rect { x: 256, y: 256, w: 384, h: 256 });
                    boxed.get_or_insert(now);
                }
                p => assert!(p == Plan::Whole && boxed.is_none(), "{p:?} at frame {i}"),
            }
        }
        let after = boxed.expect("never became a box").duration_since(t0);
        assert!(after >= ms(1900) && after < ms(2200), "{after:?}");
        assert!(!r.lossy[0] && r.lossy[window[0]]);
    }

    #[test]
    fn a_box_grows_a_few_times_then_gives_up_and_shrinks_only_later() {
        let (mut r, t) = (hd(), Instant::now());
        assert_eq!(frame(&mut r, &tiles(0, 4, 0, 4), false, t), Plan::Box(Rect { x: 0, y: 0, w: 256, h: 256 }));
        let grown = frame(&mut r, &tiles(0, 6, 0, 4), false, t + ms(16));
        assert_eq!(grown, Plan::Box(Rect { x: 0, y: 0, w: 512, h: 256 }));
        // Back to the first size: kept (no new stream) until it was too large for 2 s.
        for i in 2..126 {
            assert_eq!(frame(&mut r, &tiles(0, 4, 0, 4), false, t + ms(i * 16)), grown, "frame {i}");
        }
        assert_eq!(frame(&mut r, &tiles(0, 4, 0, 4), false, t + ms(2100)), Plan::Box(Rect { x: 0, y: 0, w: 256, h: 256 }));
        for (i, n) in [6, 10, 14].into_iter().enumerate() {
            assert!(matches!(frame(&mut r, &tiles(0, n, 0, 4), false, t + ms(2200 + i as u64 * 16)), Plan::Box(_)));
        }
        assert_eq!(frame(&mut r, &tiles(0, 18, 0, 4), false, t + ms(2300)), Plan::Whole);
    }

    #[test]
    fn a_box_that_got_too_large_is_only_replaced_by_real_motion() {
        let (mut r, t) = (hd(), Instant::now());
        let window = tiles(4, 12, 4, 10);
        let Plan::Box(b) = frame(&mut r, &window, false, t) else { panic!("no box") };
        // The link got slower: nothing changed, then only a caret did, far from the box.
        assert_eq!(r.plan(&[], b.area() - 1, true, |_| true, t + ms(16)), Plan::Exact);
        assert_eq!(r.plan(&[16 * 30 + 25], b.area() - 1, true, |_| true, t + ms(32)), Plan::Exact);
        assert_eq!(r.plan(&window, b.area() - 1, true, |_| false, t + ms(48)), Plan::Whole);
    }

    #[test]
    fn a_link_that_fills_gets_no_box_and_loses_the_one_it_has() {
        let (mut r, t) = (hd(), Instant::now());
        let window = tiles(4, 10, 4, 8);
        assert_eq!(r.plan(&window, HALF, false, |_| false, t), Plan::Whole);
        // Few and cheap tiles stay lossless on any link.
        let mut r = hd();
        assert_eq!(r.plan(&[31], HALF, false, |_| true, t), Plan::Exact);
        assert!(matches!(r.plan(&window, HALF, true, |_| false, t + ms(16)), Plan::Box(_)));
        for i in 2..200 {
            assert_eq!(r.plan(&window, HALF, false, |_| false, t + ms(i * 16)), Plan::Whole, "frame {i}");
        }
        // Room again: a box once the motion fitted one for SETTLE.
        let boxed = (200..400).find(|i| matches!(r.plan(&window, HALF, true, |_| false, t + ms(i * 16)), Plan::Box(_)));
        assert!(boxed.is_some_and(|i| (262..265).contains(&i)), "{boxed:?}");
    }

    /// A window that moves all the time on a page scrolled for 0.7 s every 4 s: after the first
    /// scroll the screen stays one kind of video, and gets its box back when scrolling ends.
    #[test]
    fn a_page_scrolled_again_and_again_does_not_keep_switching() {
        let (mut r, t0) = (hd(), Instant::now());
        let window = tiles(4, 10, 4, 8);
        let mut kinds = Vec::new();
        for i in 0..2400u64 {
            let at = i * 16;
            let scrolls = at < 24_000 && (3_000..3_700).contains(&(at % 4_000));
            let plan = frame(&mut r, &if scrolls { tiles(0, 30, 0, 17) } else { window.clone() }, false, t0 + ms(at));
            let boxed = matches!(plan, Plan::Box(_));
            if kinds.last().is_none_or(|&(b, _)| b != boxed) {
                kinds.push((boxed, at));
            }
        }
        let [(true, 0), (false, 3_000..=3_020), (true, back)] = kinds[..] else { panic!("{kinds:?}") };
        assert!((28_600..28_900).contains(&back), "{back}");
        // Again soon after: the pause is twice as long.
        let t = t0 + ms(2400 * 16);
        frame(&mut r, &tiles(0, 30, 0, 17), false, t);
        let boxed = (1..1000).find(|i| matches!(frame(&mut r, &window, false, t + ms(i * 16)), Plan::Box(_))).unwrap() * 16;
        assert!((8_900..9_200).contains(&boxed), "{boxed}");
    }

    #[test]
    fn motion_elsewhere_moves_an_idle_box_instead_of_growing_it() {
        let (mut r, t) = (hd(), Instant::now());
        frame(&mut r, &tiles(0, 4, 0, 4), false, t);
        let there = tiles(24, 28, 8, 12);
        assert_eq!(frame(&mut r, &there, false, t + ms(300)), Plan::Box(Rect { x: 1536, y: 512, w: 256, h: 256 }));
        assert!(r.lossy[0], "the old box is lossy until it is repainted");
        frame(&mut r, &there, false, t + ms(520));
        assert!(!r.lossy[0]);
    }

    #[test]
    fn the_same_window_starting_again_reuses_its_box() {
        let (mut r, t) = (hd(), Instant::now());
        let first = frame(&mut r, &tiles(2, 14, 2, 10), false, t);
        frame(&mut r, &[], true, t + ms(1000));
        assert_eq!(frame(&mut r, &tiles(4, 12, 2, 9), false, t + ms(1100)), first);
        // Much smaller motion gets a box of its own.
        frame(&mut r, &[], true, t + ms(2000));
        assert_ne!(frame(&mut r, &tiles(4, 7, 4, 7), false, t + ms(2100)), first);
    }

    #[test]
    fn boxes_lie_on_the_grid_inside_an_even_screen() {
        for (w, h) in [(1920, 1080), (1367, 769), (3840, 2160), (300, 300)] {
            let mut r = Region::new(REFINE);
            r.screen(w, h, 8);
            for t in 0..r.cols * r.rows {
                for g in [GRID, GROW_GRID] {
                    let b = r.grid(r.tile(t), g);
                    assert!(b.x + b.w <= w & !1 && b.y + b.h <= h & !1, "{b:?} in {w}x{h}");
                    assert!(b.x % g == 0 && b.y % g == 0 && b.w % 2 == 0 && b.h % 2 == 0, "{b:?}");
                    assert!(b.w >= MIN_SIDE && b.h >= MIN_SIDE, "{b:?} in {w}x{h}");
                    let p = r.tile(t);
                    assert!(b.x <= p.x && b.y <= p.y && b.x + b.w + 1 >= p.x + p.w && b.y + b.h + 1 >= p.y + p.h, "{b:?} misses {p:?}");
                }
            }
        }
    }

    #[test]
    fn changed_tiles_are_found_also_at_the_edges() {
        let mut r = Region::new(REFINE);
        r.screen(130, 70, 8);
        let prev = vec![0; 130 * 70];
        let mut f = prev.clone();
        (f[63], f[69 * 130 + 129]) = (1, 1);
        assert_eq!(r.changed(&f, &prev), [0, 5]);
    }

    /// Random changes over simulated time: a tile that isn't lossy is always exactly what the
    /// viewer shows, and everything is exact once the screen stood still.
    #[test]
    fn the_viewer_never_has_a_wrong_tile_that_is_not_marked() {
        let mut s = 7u32;
        let mut rnd = |n: usize| {
            s = s.wrapping_mul(1664525).wrapping_add(1013904223);
            (s >> 8) as usize % n
        };
        let t0 = Instant::now();
        let mut at = 0;
        let mut r = hd();
        // Per tile: the screen's version, and the version the viewer has losslessly (None: lossy).
        let (mut screen, mut viewer) = (vec![0u32; 510], vec![Some(0u32); 510]);
        let mut plans = [0; 3];
        for round in 0..4000 {
            at += [16, 16, 16, 33, 250, 700][rnd(6)] as u64;
            let (c, l, cw, lh) = (rnd(30), rnd(17), 1 + rnd(12), 1 + rnd(9));
            let changed = match rnd(4) { 0 => vec![], 1 => vec![rnd(510)], _ => tiles(c, (c + cw).min(30), l, (l + lh).min(17)) };
            changed.iter().for_each(|&t| screen[t] += 1);
            let (cheap, now) = (rnd(2) == 0, t0 + ms(at));
            // (Motion this wild would hardly ever get past the pauses to a box.)
            if rnd(3) == 0 {
                r.paused_until = None;
            }
            let plan = r.plan(&changed, HALF, rnd(50) > 0, |_| cheap, now);
            let video = match plan { Plan::Box(b) => Some(b), _ => None };
            if plan == Plan::Whole {
                plans[0] += 1;
                viewer.fill(None);
                r.sent_all(false);
            } else {
                plans[if video.is_some() { 1 } else { 2 }] += 1;
                if let Some(b) = video {
                    assert!(b.area() <= HALF);
                    r.sent_video(&b);
                    (0..510).filter(|&t| r.covers(&b, t)).for_each(|t| viewer[t] = None);
                }
                let fix = r.repairs(video, now).0;
                let sent: Vec<usize> = changed.iter().copied().filter(|&t| !video.is_some_and(|b| r.covers(&b, t))).chain(fix).collect();
                for t in sent {
                    viewer[t] = Some(screen[t]);
                    r.sent_exact(t);
                }
            }
            for t in 0..510 {
                assert_eq!(r.lossy[t], viewer[t] != Some(screen[t]), "tile {t} in round {round}, {plan:?}");
            }
        }
        assert!(plans.iter().all(|&n| n > 100), "all three kinds of plan: {plans:?}");
        frame(&mut r, &[], true, t0 + ms(at + 500));
        assert!(r.exact());
    }
}
