//! Adaptive video bitrate for one viewer of the share server.
//!
//! The H.264 encoders start at a bitrate chosen from the screen size, which a LAN carries
//! easily but a slow tunnel or a phone on cellular may not. Then each update waits longer
//! for its acknowledgement, the in-flight window (demand.rs) fills, and frames are skipped:
//! the picture stays sharp but turns into a slideshow. Lowering the bitrate instead keeps
//! the frame rate and lets the lossless repaint (server.rs) sharpen the picture once it
//! stands still.
//!
//! Congestion signs: acknowledgements taking well longer than the link's quiet round trip
//! (queues growing somewhere), or the pump holding a frame because the window or the send
//! queue was full. Back off multiplicatively, at most once per BACKOFF_GAP so the last
//! change can take effect; with no sign for PROBE_AFTER, step back up towards the start.
//!
//! On a longer way the window (demand.rs) fills before the acknowledgements get that slow, and
//! it fills on a wide link too: there because of the distance, or of a delay that varies. Those
//! look the same from here, so try it: with less bitrate pictures arrive sooner (so more of them)
//! if the link was what held them up, and as late as before if it wasn't. The other way round, a step up while the
//! window is full is taken back when it only made fewer pictures arrive, or later.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

/// How often the controller decides.
const TICK: Duration = Duration::from_millis(250);
/// Least time between two decreases: what's already queued must drain first.
const BACKOFF_GAP: Duration = Duration::from_millis(600);
/// Quiet time before stepping up, and between steps up.
const PROBE_AFTER: Duration = Duration::from_millis(1500);
/// The quiet round trip is the least ack delay seen recently; it's re-learned this often
/// so a route change (Wi-Fi to cellular, a new Tailscale path) isn't judged by an old one.
const BASE_WINDOW: Duration = Duration::from_secs(10);
/// An ack this much slower than the quiet round trip (plus the frame's own transfer) means
/// a queue is building.
const SLACK: Duration = Duration::from_millis(40);
const DOWN: f32 = 0.7;
/// The bitrate to try when the window keeps filling (`Trial`), as a share of the current one.
const TRY: f32 = 0.6;
/// Ticks over which arriving pictures are counted, before a trial and at its end. Only ticks in
/// which the screen keeps moving: people scroll for a second and stop, so they may be apart.
const COUNTED: usize = 4;
/// Ticks a trial lasts: what was queued drains, then COUNTED of them count.
const TRIAL: u32 = 6;
/// With the screen at rest for this long, what was counted before is void.
const REST: Duration = Duration::from_secs(4);
/// After a trial that changed nothing, none for this long: twice as long each time, up to
/// TRY_AGAIN_MOST.
const TRY_AGAIN: Duration = Duration::from_secs(30);
const TRY_AGAIN_MOST: Duration = Duration::from_secs(60);
/// After a trial that the screen came to rest in, none for this long.
const TRY_VOID: Duration = Duration::from_secs(10);
/// With this much less arriving than when that trial failed, the link is another one: try now.
const CHANGED: f32 = 0.75;
/// A step up with a full window is taken back when less than this still arrives, or it takes
/// SLACK / 4 longer.
const LOSS: f32 = 0.93;
const UP: f32 = 1.15;
/// How long the link must stay quiet at the full bitrate before larger pictures (`spare`) are
/// tried again: twice as long each time they fill it, up to SPARE_AFTER_MOST.
const SPARE_AFTER: Duration = Duration::from_secs(5);
const SPARE_AFTER_MOST: Duration = Duration::from_secs(80);
/// Lowest bitrate, as a share of the starting one, and in absolute terms.
const FLOOR_SHARE: u32 = 10;
const FLOOR: u32 = 600_000;

/// Pictures acknowledged in some ticks, and how long they took together.
#[derive(Clone, Copy, Default)]
struct Acks {
    n: u32,
    took: Duration,
}

impl Acks {
    fn add(self, o: Acks) -> Acks {
        Acks { n: self.n + o.n, took: self.took + o.took }
    }
    fn each(self) -> Duration {
        self.took / self.n.max(1)
    }
}

/// Another bitrate being tried: what it was, what arrived in COUNTED ticks then, and the ticks
/// since.
struct Trial {
    from: u32,
    before: Acks,
    ticks: u32,
    /// In the ticks that count: what arrived, and whether the window was full.
    after: Acks,
    full: bool,
}

impl Trial {
    /// Count a tick in which the screen kept moving. True: that was the last one.
    fn count(&mut self, acks: Acks, full: bool) -> bool {
        self.ticks += 1;
        if self.ticks > TRIAL - COUNTED as u32 {
            self.after = self.after.add(acks);
            self.full |= full;
        }
        self.ticks == TRIAL
    }
}

pub struct Rate {
    max: u32,
    min: u32,
    cur: u32,
    /// The most the encoder in use takes (`limit`).
    limit: u32,
    /// Smoothed ack delay (None: no acks since a tick that had none).
    srtt: Option<Duration>,
    /// An ack came since the last tick.
    acked: bool,
    /// Least ack delay in the current and the previous BASE_WINDOW.
    base: Option<Duration>,
    window_min: Option<Duration>,
    window_start: Instant,
    /// `base`, but not learned again while the window stays full: on a link that is what fills
    /// it, every ack is late, and the delay of its queue would soon pass for the quiet one.
    /// (Not for `slow`: after a change to a longer way it would call that congestion for good.)
    unqueued: Option<Duration>,
    /// The window was full at some time in the current BASE_WINDOW.
    filled: bool,
    /// Frames held back since the last tick.
    held: u32,
    /// A changed picture waited for the window since the last tick.
    full: bool,
    /// Acks since the last tick, and in each of the last ticks with a full window at this
    /// bitrate (at most COUNTED).
    acks: Acks,
    recent: VecDeque<Acks>,
    /// The screen was moving in the last tick, and the last one it was.
    moving: bool,
    moved: Instant,
    trial: Option<Trial>,
    no_trial_until: Instant,
    try_again: Duration,
    /// Pictures that arrived in COUNTED ticks when the last trial failed.
    failed: u32,
    /// The last step up, if the window was full then.
    raised: Option<Trial>,
    last_tick: Instant,
    last_down: Option<Instant>,
    last_change: Instant,
    /// See `spare`; the acknowledged time without congestion at the full bitrate since it went
    /// away (or since it came back), and how much of it brings it back.
    spare: bool,
    quiet: Duration,
    spare_after: Duration,
}

impl Rate {
    /// Starting (and highest) bitrate.
    pub fn new(max: u32, now: Instant) -> Rate {
        let min = (max / FLOOR_SHARE).max(FLOOR).min(max);
        Rate { max, min, cur: max, limit: u32::MAX, srtt: None, acked: false, base: None, window_min: None, window_start: now, unqueued: None, filled: false, held: 0, full: false, acks: Acks::default(), recent: VecDeque::new(), moving: false, moved: now, trial: None, no_trial_until: now, try_again: TRY_AGAIN, failed: 0, raised: None, last_tick: now, last_down: None, last_change: now, spare: false, quiet: Duration::ZERO, spare_after: SPARE_AFTER }
    }

    pub fn bitrate(&self) -> u32 {
        self.cur
    }

    /// The encoder now in use takes at most `most` whatever `bitrate` says (a small picture, or
    /// only a part of the screen): trying a lower one starts from there.
    pub fn limit(&mut self, most: u32) {
        self.limit = most;
    }

    /// Whether the link has shown room for a picture larger than its even part of the bitrate,
    /// for an encoder that would otherwise leave most of it unused when pictures are few. Never
    /// on a link that fills: such pictures come in one burst, and each waits for the whole one.
    pub fn spare(&self) -> bool {
        self.spare
    }

    /// Whether the link carries what it is given: it never filled, or not for a while (`spare`).
    pub fn roomy(&self) -> bool {
        self.last_down.is_none() || self.spare
    }

    /// A new encoder whose own starting bitrate is `max` (the screen size changed): keep how
    /// much the link has shown it can take. (A new encoder for the same screen, e.g. at another
    /// picture size (vscale.rs), starts at the same `max`: nothing changes.)
    pub fn rebase(&mut self, max: u32) {
        if max == self.max {
            return;
        }
        self.raised = None;
        let cur = self.trial.take().map_or(self.cur, |t| t.from);
        let share = cur as f64 / self.max as f64;
        self.max = max;
        self.min = (max / FLOOR_SHARE).max(FLOOR).min(max);
        self.cur = ((max as f64 * share) as u32).clamp(self.min, self.max);
    }

    /// An update was acknowledged `delay` after it was queued.
    pub fn ack(&mut self, delay: Duration) {
        self.acked = true;
        self.acks = self.acks.add(Acks { n: 1, took: delay });
        self.srtt = Some(match self.srtt {
            Some(s) => (s * 7 + delay) / 8,
            None => delay,
        });
        self.window_min = Some(self.window_min.map_or(delay, |m| m.min(delay)));
        self.base = Some(self.base.map_or(delay, |b| b.min(delay)));
        self.unqueued = Some(self.unqueued.map_or(delay, |b| b.min(delay)));
    }

    /// A changed picture couldn't go out: the send queue was full.
    pub fn held(&mut self) {
        self.held += 1;
    }

    /// A changed picture couldn't go out: too many updates are unacknowledged.
    pub fn full(&mut self) {
        self.full = true;
    }

    /// Acks take longer than on a quiet link: what they answer may have waited in a queue.
    fn queued(&self) -> bool {
        matches!((self.srtt, self.unqueued), (Some(s), Some(b)) if s > b + SLACK / 4)
    }

    /// Whether to try a lower bitrate, or keep or undo the one being tried. `counts`: the screen
    /// kept moving. True: a filling link.
    fn try_lower(&mut self, now: Instant, congested: bool, acks: Acks, full: bool, counts: bool) -> bool {
        if congested {
            // Plain to see. `tick` lowers it from here: not from what was only tried, which may
            // be far less than the encoder's own limit called for.
            if let Some(t) = self.trial.take() {
                self.cur = self.cur.max((t.from as f32 * TRY) as u32);
            }
            self.raised = None;
            return false;
        }
        if now.duration_since(self.moved) >= REST {
            self.recent.clear();
            self.raised = None;
            if let Some(t) = self.trial.take() {
                self.cur = t.from;
                self.last_change = now;
                self.no_trial_until = now + TRY_VOID;
            }
            return false;
        }
        if !counts {
            return false;
        }
        if self.raised.as_mut().is_some_and(|t| t.count(acks, full)) {
            let t = self.raised.take().unwrap();
            if t.full && (t.after.each() > t.before.each() + SLACK / 4 || (t.after.n as f32) < t.before.n as f32 * LOSS) {
                self.cur = t.from;
                (self.last_change, self.last_down) = (now, Some(now));
                return true;
            }
        }
        let queued = self.queued();
        let Some(t) = &mut self.trial else {
            if !full {
                return false;
            }
            if self.recent.len() == COUNTED {
                self.recent.pop_front();
            }
            self.recent.push_back(acks);
            let Some(before) = self.arrived() else { return false };
            if (before.n as f32) < self.failed as f32 * CHANGED {
                (self.no_trial_until, self.try_again, self.failed) = (now, TRY_AGAIN, 0);
            }
            // Without any queue it can't be the link.
            let used = self.cur.min(self.limit);
            let lower = ((used as f32 * TRY) as u32).max(self.min);
            if queued && now >= self.no_trial_until && lower < used {
                self.trial = Some(Trial { from: self.cur, before, ticks: 0, after: Acks::default(), full: false });
                self.raised = None;
                self.cur = lower;
                self.last_change = now;
            }
            return false;
        };
        if !t.count(acks, full) {
            return false;
        }
        let t = self.trial.take().unwrap();
        self.last_change = now;
        // (Not by how many arrived while it is full: they come a window at a time, a fifth more or
        // less in COUNTED ticks for no reason.)
        if (!t.full && t.after.n >= t.before.n) || (t.after.n > 0 && t.after.each() + SLACK / 4 < t.before.each()) {
            self.last_down = Some(now);
            self.try_again = TRY_AGAIN;
            self.failed = 0;
            return true;
        }
        self.cur = t.from;
        self.no_trial_until = now + self.try_again;
        self.try_again = (self.try_again * 2).min(TRY_AGAIN_MOST);
        self.failed = t.before.n;
        false
    }

    /// Pictures that arrived in COUNTED ticks with a full window at this bitrate.
    fn arrived(&self) -> Option<Acks> {
        (self.recent.len() == COUNTED).then(|| self.recent.iter().fold(Acks::default(), |a, &b| a.add(b)))
    }

    /// Decide; Some(new bitrate) when it changed.
    pub fn tick(&mut self, now: Instant) -> Option<u32> {
        if now.duration_since(self.last_tick) < TICK {
            return None;
        }
        self.last_tick = now;
        if now.duration_since(self.window_start) >= BASE_WINDOW {
            // Forget older minima: the base is now this window's least delay.
            self.base = self.window_min.or(self.base);
            if !std::mem::take(&mut self.filled) {
                self.unqueued = self.base;
            }
            self.window_min = None;
            self.window_start = now;
        }
        // A still screen sends nothing, so nothing is acknowledged: the last delays say nothing
        // about the link now. (They are often slow ones, too: the last update before a rest is the
        // large lossless repaint.) Kept, they'd cut the bitrate to the floor while nothing moves.
        let acked = std::mem::take(&mut self.acked);
        if !acked {
            self.srtt = None;
        }
        let slow = matches!((self.srtt, self.base), (Some(s), Some(b)) if s > b + b / 2 + SLACK);
        let congested = slow || self.held > 0;
        self.held = 0;
        let before = self.cur;
        let (acks, full) = (std::mem::take(&mut self.acks), std::mem::take(&mut self.full));
        self.filled |= full;
        // With a window that no longer fills, by what arrives: a caret still blinks at rest.
        let expected = self.trial.as_ref().or(self.raised.as_ref()).map_or(u32::MAX, |t| t.before.n);
        let moving = full || acks.n.saturating_mul(2 * COUNTED as u32) >= expected.max(1);
        // (Not the tick it starts in: those pictures are still on their way.)
        let counts = moving && std::mem::replace(&mut self.moving, moving);
        if moving {
            self.moved = now;
        }
        // Pictures arrive and the window has room: what came before was a hiccup of the link, not
        // the state it is in. (At rest nothing arrives, and it is kept for the next movement.)
        if !full && acks.n > 0 && self.trial.is_none() && self.raised.is_none() {
            self.recent.clear();
        }
        let filling = self.try_lower(now, congested, acks, full, counts);
        if congested || filling {
            if self.spare {
                // (Room for a long while: this is a new state of the link, not the same one again.)
                self.spare_after = if self.quiet > SPARE_AFTER_MOST { SPARE_AFTER } else { (self.spare_after * 2).min(SPARE_AFTER_MOST) };
                self.spare = false;
            }
            self.quiet = Duration::ZERO;
        } else if acked && self.cur >= self.max.min(self.limit) && self.trial.is_none() && (!full || !self.queued() || self.failed > 0) {
            // (A full window shows no room, unless it is the distance that fills it: there is no
            // queue, or less bitrate changed nothing.)
            self.quiet += TICK;
            if !self.spare && self.quiet >= self.spare_after {
                self.spare = true;
                self.quiet = Duration::ZERO;
            }
        }
        if congested {
            if self.last_down.is_none_or(|t| now.duration_since(t) >= BACKOFF_GAP) {
                self.cur = ((self.cur as f32 * DOWN) as u32).max(self.min);
                self.last_down = Some(now);
                self.last_change = now;
            }
        } else if self.cur < self.max && self.trial.is_none() && self.raised.is_none() && !filling && (self.recent.is_empty() || self.arrived().is_some()) && now.duration_since(self.last_change) >= PROBE_AFTER && self.last_down.is_none_or(|t| now.duration_since(t) >= PROBE_AFTER) {
            self.raised = self.arrived().filter(|_| self.cur < self.limit).map(|before| Trial { from: self.cur, before, ticks: 0, after: Acks::default(), full: false });
            self.cur = ((self.cur as f32 * UP) as u32).min(self.max);
            self.last_change = now;
        }
        if self.cur != before {
            self.recent.clear();
        }
        (self.cur != before).then_some(self.cur)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: Duration = Duration::from_millis(1);

    /// Run `secs` seconds of 60 acks a second at `delay`, ticking as the pump would.
    fn run(r: &mut Rate, t: &mut Instant, secs: u32, delay: Duration, held: bool) -> Vec<u32> {
        let mut changes = Vec::new();
        for _ in 0..secs * 60 {
            *t += Duration::from_micros(16_667);
            r.ack(delay);
            if held {
                r.held();
            }
            changes.extend(r.tick(*t));
        }
        changes
    }

    #[test]
    fn steady_link_keeps_the_starting_bitrate() {
        let mut t = Instant::now();
        let mut r = Rate::new(20_000_000, t);
        assert!(run(&mut r, &mut t, 10, 30 * MS, false).is_empty());
        assert_eq!(r.bitrate(), 20_000_000);
    }

    #[test]
    fn a_link_is_roomy_until_it_fills_and_again_after_a_quiet_while() {
        let mut t = Instant::now();
        let mut r = Rate::new(4_000_000, t);
        assert!(r.roomy());
        run(&mut r, &mut t, 2, 30 * MS, false);
        assert!(r.roomy());
        run(&mut r, &mut t, 1, 30 * MS, true);
        assert!(!r.roomy());
        let back = (1..60).find(|_| { run(&mut r, &mut t, 1, 30 * MS, false); r.roomy() });
        assert!(back.is_some_and(|s| s >= SPARE_AFTER.as_secs() as i32), "{back:?}");
    }

    #[test]
    fn growing_delay_backs_off_then_recovers() {
        let mut t = Instant::now();
        let mut r = Rate::new(20_000_000, t);
        run(&mut r, &mut t, 2, 30 * MS, false);
        let down = run(&mut r, &mut t, 3, 200 * MS, false);
        assert!(down.len() >= 3, "{down:?}");
        assert!(down.windows(2).all(|w| w[1] < w[0]));
        let low = r.bitrate();
        assert!(low < 8_000_000, "{low}");
        // Backs off at most once per BACKOFF_GAP.
        assert!(down.len() as u32 <= 3000 / BACKOFF_GAP.as_millis() as u32 + 1);
        // Queues drain: delay back to normal, so it steps back up, never past the start.
        let up = run(&mut r, &mut t, 30, 30 * MS, false);
        assert!(up.windows(2).all(|w| w[1] > w[0]), "{up:?}");
        assert_eq!(r.bitrate(), 20_000_000);
    }

    #[test]
    fn held_frames_count_as_congestion_and_the_floor_holds() {
        let mut t = Instant::now();
        let mut r = Rate::new(20_000_000, t);
        run(&mut r, &mut t, 20, 30 * MS, true);
        assert_eq!(r.bitrate(), 2_000_000, "a tenth of the start");
        let mut t2 = Instant::now();
        let mut small = Rate::new(4_000_000, t2);
        run(&mut small, &mut t2, 20, 30 * MS, true);
        assert_eq!(small.bitrate(), FLOOR);
    }

    #[test]
    fn a_new_route_is_judged_by_its_own_round_trip() {
        let mut t = Instant::now();
        let mut r = Rate::new(20_000_000, t);
        run(&mut r, &mut t, 3, 5 * MS, false);
        // Now 80 ms away but not congested: it may back off at first, but once the base is
        // re-learned it climbs back to the start.
        run(&mut r, &mut t, 60, 80 * MS, false);
        assert_eq!(r.bitrate(), 20_000_000);
    }

    #[test]
    fn a_still_screen_does_not_lower_the_bitrate() {
        let mut t = Instant::now();
        let mut r = Rate::new(20_000_000, t);
        run(&mut r, &mut t, 3, 20 * MS, false);
        // The screen stops: one large lossless repaint, slowly acknowledged, then nothing. The
        // pump goes on ticking.
        r.ack(1000 * MS);
        let mut changes = Vec::new();
        for _ in 0..20 * 60 {
            t += Duration::from_micros(16_667);
            changes.extend(r.tick(t));
        }
        let low = changes.iter().copied().min().unwrap_or(r.bitrate());
        assert!(low >= 14_000_000, "at most the one step for the repaint: {changes:?}");
        assert_eq!(r.bitrate(), 20_000_000, "back at the start by the time it moves again");
        assert!(run(&mut r, &mut t, 5, 20 * MS, false).is_empty(), "the old delay is forgotten");
    }

    #[test]
    fn larger_pictures_only_on_a_link_with_room() {
        let mut t = Instant::now();
        let mut r = Rate::new(20_000_000, t);
        run(&mut r, &mut t, 3, 30 * MS, false);
        assert!(!r.spare(), "not before the link has shown it");
        run(&mut r, &mut t, 7, 30 * MS, false);
        assert!(r.spare(), "on a link that carries them");
        // Seconds until they're tried again after the link filled.
        let mut again = || {
            run(&mut r, &mut t, 2, 200 * MS, false);
            assert!(!r.spare(), "not once it fills");
            (1..200).find(|_| { run(&mut r, &mut t, 1, 30 * MS, false); r.spare() }).unwrap()
        };
        let waits = [again(), again(), again(), again(), again()];
        assert!(waits[0] >= 10 && waits[1] >= waits[0] + 9 && waits[2] >= waits[1] + 19, "{waits:?}");
        assert!(waits[4] <= 100, "never given up for good: {waits:?}");
    }

    #[test]
    fn a_still_screen_does_not_show_room() {
        let mut t = Instant::now();
        let mut r = Rate::new(20_000_000, t);
        run(&mut r, &mut t, 2, 30 * MS, false);
        run(&mut r, &mut t, 2, 200 * MS, false);
        for _ in 0..60 * 60 {
            t += Duration::from_micros(16_667);
            r.tick(t);
        }
        assert!(!r.spare());
    }

    #[test]
    fn rebase_keeps_the_learned_share() {
        let mut t = Instant::now();
        let mut r = Rate::new(20_000_000, t);
        run(&mut r, &mut t, 2, 30 * MS, true);
        let share = r.bitrate() as f64 / 20_000_000.0;
        let before = r.bitrate();
        r.rebase(20_000_000);
        assert_eq!(r.bitrate(), before, "the same screen at another picture size: unchanged");
        r.rebase(10_000_000);
        assert!(((r.bitrate() as f64 / 10_000_000.0) - share).abs() < 0.01);
    }

    /// A link that delivers `fps` pictures a second at `bitrate`, its window full whenever that
    /// is less than 60 (each ack then takes as long as the `window` pictures in it, but at least
    /// `quiet`). Returns the bitrate each second.
    fn full_window(r: &mut Rate, t: &mut Instant, secs: u32, quiet: Duration, window: f32, fps: impl Fn(u32) -> f32) -> Vec<u32> {
        let mut due = 0.0;
        (0..secs)
            .map(|_| {
                for _ in 0..60 {
                    *t += Duration::from_micros(16_667);
                    let fps = fps(r.bitrate()).min(60.0);
                    due += fps / 60.0;
                    if due >= 1.0 {
                        due -= 1.0;
                        r.ack(if fps < 60.0 { quiet.max(Duration::from_secs_f32(window / fps)) } else { quiet });
                    }
                    if fps < 60.0 {
                        r.full();
                    }
                    r.tick(*t);
                }
                r.bitrate()
            })
            .collect()
    }

    #[test]
    fn a_full_window_on_a_slow_link_lowers_the_bitrate() {
        let mut t = Instant::now();
        let mut r = Rate::new(4_000_000, t);
        r.ack(80 * MS); // the quiet round trip
        // Too little delay for the other sign; the link carries 60 pictures at 1.6 Mbit/s, and
        // the window 36, so there is nothing to gain below 2.7 Mbit/s.
        let rates = full_window(&mut r, &mut t, 30, 80 * MS, 2.9, |b| 36.0f32.min(60.0 * 1_600_000.0 / b as f32));
        assert!(rates[8..].iter().all(|&b| b <= 3_400_000), "{rates:?}");
        assert!(rates[8..].iter().sum::<u32>() / 22 <= 2_800_000, "{rates:?}");
    }

    #[test]
    fn a_full_window_on_a_long_link_keeps_the_bitrate() {
        let mut t = Instant::now();
        let mut r = Rate::new(4_000_000, t);
        r.ack(200 * MS);
        // The distance holds it at 25 pictures whatever the bitrate.
        let rates = full_window(&mut r, &mut t, 600, 200 * MS, 6.0, |_| 25.0);
        let low = rates.iter().filter(|&&b| b < 4_000_000).count();
        assert!((1..=25).contains(&low), "a short try a minute: {low}");
        assert_eq!(r.bitrate(), 4_000_000);
        // With no queue at all, not even tried.
        let mut r = Rate::new(4_000_000, t);
        assert!(full_window(&mut r, &mut t, 60, 200 * MS, 5.0, |_| 25.0).iter().all(|&b| b == 4_000_000));
    }

    #[test]
    fn rebase_during_a_try_keeps_what_was_learned_before_it() {
        let mut t = Instant::now();
        let mut r = Rate::new(4_000_000, t);
        r.ack(200 * MS);
        while r.trial.is_none() {
            full_window(&mut r, &mut t, 1, 200 * MS, 6.0, |_| 25.0);
        }
        assert!(r.bitrate() < 4_000_000);
        r.rebase(8_000_000);
        assert_eq!(r.bitrate(), 8_000_000);
    }

    /// Seconds of full window at 25 pictures whatever the bitrate, until one is being tried.
    fn until_tried(r: &mut Rate, t: &mut Instant) {
        assert!((0..200).any(|_| { full_window(r, t, 1, 200 * MS, 6.0, |_| 25.0); r.trial.is_some() }));
    }

    #[test]
    fn a_try_starts_from_what_the_encoder_takes() {
        // A box of a 4K screen: its encoder never uses more than 3 of the 16 Mbit/s.
        let mut t = Instant::now();
        let mut r = Rate::new(16_000_000, t);
        r.limit(3_000_000);
        r.ack(80 * MS);
        let rates = full_window(&mut r, &mut t, 30, 80 * MS, 2.9, |b| 60.0 * 1_600_000.0 / b.min(3_000_000) as f32);
        assert!(rates[8..].iter().all(|&b| b <= 2_300_000), "{rates:?}");
        assert!(!r.roomy());
    }

    #[test]
    fn a_screen_that_stops_during_a_try_decides_nothing() {
        let mut t = Instant::now();
        let mut r = Rate::new(4_000_000, t);
        r.ack(200 * MS);
        until_tried(&mut r, &mut t);
        for _ in 0..5 * 60 {
            t += Duration::from_micros(16_667);
            r.tick(t);
        }
        assert_eq!(r.bitrate(), 4_000_000);
        assert!(r.roomy());
    }

    #[test]
    fn a_link_that_got_slower_is_tried_at_once() {
        let mut t = Instant::now();
        let mut r = Rate::new(4_000_000, t);
        r.ack(200 * MS);
        // Tried in vain, so not again for a while.
        full_window(&mut r, &mut t, 200, 200 * MS, 6.0, |_| 25.0);
        while r.trial.is_some() {
            full_window(&mut r, &mut t, 1, 200 * MS, 6.0, |_| 25.0);
        }
        // Now it carries 25 pictures only at 1.6 Mbit/s.
        r.ack(200 * MS);
        let rates = full_window(&mut r, &mut t, 10, 200 * MS, 6.0, |b| 25.0 * 1_600_000.0 / b as f32);
        assert!(rates[4..].iter().all(|&b| b <= 3_000_000), "{rates:?}");
    }

    #[test]
    fn a_step_up_that_costs_pictures_is_taken_back() {
        let mut t = Instant::now();
        let mut r = Rate::new(4_000_000, t);
        r.ack(150 * MS);
        run(&mut r, &mut t, 3, 150 * MS, true);
        assert!(r.bitrate() < 1_600_000);
        // The distance allows 36 pictures, the link carries those at 1.6 Mbit/s: the window is
        // always full, so nothing else shows that it is the link.
        let rates = full_window(&mut r, &mut t, 60, 150 * MS, 6.1, |b| 36.0f32.min(36.0 * 1_600_000.0 / b as f32));
        assert!(rates.iter().all(|&b| b <= 2_200_000), "{rates:?}");
        assert!(!r.roomy(), "a full window shows no room");
        // It can still climb once the link carries more.
        let rates = full_window(&mut r, &mut t, 30, 150 * MS, 6.1, |_| 36.0);
        assert_eq!(*rates.last().unwrap(), 4_000_000, "{rates:?}");
    }

    /// A link and its viewer: the screen moves for `moves` ms, then stops for `stops`; `size`
    /// bits a second fit through, the way takes `way`, 6 pictures may be under way. Returns the
    /// pictures a second while it moves, and the mean bitrate, in the last half of `secs`.
    fn scrolling(r: &mut Rate, t: &mut Instant, secs: u64, (moves, stops): (u64, u64), size: f64, way: f64) -> (f64, f64) {
        let (mut busy, mut under_way) = (0f64, std::collections::VecDeque::<(f64, f64)>::new());
        let (mut sent, mut due, mut sum) = (0, 0, 0f64);
        let start = *t;
        for i in 0..secs * 60 {
            let ms = i as f64 * 1000.0 / 60.0;
            *t = start + Duration::from_secs_f64(ms / 1000.0);
            while under_way.front().is_some_and(|p| p.1 <= ms) {
                let (from, to) = under_way.pop_front().unwrap();
                r.ack(Duration::from_secs_f64((to - from) / 1000.0));
            }
            if ms as u64 % (moves + stops) < moves {
                let half = i >= secs * 30;
                due += half as u32;
                if under_way.len() < 6 {
                    busy = busy.max(ms) + r.bitrate() as f64 / 60.0 / size * 1000.0;
                    under_way.push_back((ms, busy + way));
                    sent += half as u32;
                } else {
                    r.full();
                }
            }
            r.tick(*t);
            sum += r.bitrate() as f64;
        }
        (60.0 * sent as f64 / due as f64, sum / (secs * 60) as f64)
    }

    #[test]
    fn short_scrolls_tell_a_slow_link_from_a_long_one() {
        // A second and a bit at a time: too short for one try, so it goes on in the next.
        let run = |size, way| {
            let mut t = Instant::now();
            let mut r = Rate::new(4_000_000, t);
            let got = scrolling(&mut r, &mut t, 240, (1300, 1500), size, way);
            (got.0, got.1, r.roomy())
        };
        // 100 ms and 1.6 Mbit/s: 24 pictures at 4 Mbit/s, all at the right one.
        let (fps, _, roomy) = run(1.6e6, 80.0);
        assert!(fps > 45.0 && !roomy, "{fps} {roomy}");
        // The distance: less bitrate gains nothing, so it stays.
        let (_, mean, roomy) = run(12e6, 200.0);
        assert!(mean > 3_400_000.0 && roomy, "{mean} {roomy}");
    }

    #[test]
    fn congestion_during_a_try_does_not_start_from_what_was_tried() {
        let mut t = Instant::now();
        let mut r = Rate::new(16_000_000, t);
        r.limit(3_000_000);
        r.ack(200 * MS);
        until_tried(&mut r, &mut t);
        assert_eq!(r.bitrate(), 1_800_000);
        r.held();
        t += TICK;
        assert_eq!(r.tick(t), Some(6_720_000), "0.6 and 0.7 of 16");
    }

    #[test]
    fn a_long_link_still_shows_room() {
        let mut t = Instant::now();
        let mut r = Rate::new(4_000_000, t);
        r.ack(200 * MS);
        full_window(&mut r, &mut t, 1, 200 * MS, 6.0, |_| 25.0);
        // Congestion once, then only the distance fills the window.
        run(&mut r, &mut t, 1, 200 * MS, true);
        assert!(!r.roomy());
        full_window(&mut r, &mut t, 60, 200 * MS, 6.0, |_| 25.0);
        assert!(r.roomy() && r.spare());
    }

    #[test]
    fn a_queue_that_stays_is_not_taken_for_the_way() {
        // Tried in vain first (the link is wide), then slow with the window full throughout:
        // long after BASE_WINDOW the queue is still seen, and another try finds out.
        let mut t = Instant::now();
        let mut r = Rate::new(4_000_000, t);
        r.ack(200 * MS);
        full_window(&mut r, &mut t, 12, 200 * MS, 5.6, |_| 25.0);
        assert!(r.failed > 0);
        let rates = full_window(&mut r, &mut t, 100, 200 * MS, 5.6, |b| 25.0f32.min(22.0 * 4_000_000.0 / b as f32));
        assert!(rates.iter().any(|&b| b < 4_000_000), "{rates:?}");
        assert!(r.unqueued == Some(200 * MS) && r.base > r.unqueued, "{:?}", r.base);
    }

    #[test]
    fn a_link_that_hiccups_keeps_its_bitrate() {
        // Every few seconds the link delays a few pictures, whatever their size: a full window
        // then says nothing about the time between.
        let mut t = Instant::now();
        let mut r = Rate::new(4_000_000, t);
        r.ack(100 * MS);
        let mut sum = 0;
        for i in 0..120 {
            run(&mut r, &mut t, 2, 100 * MS, false);
            for _ in 0..18 {
                t += Duration::from_micros(16_667);
                r.ack(140 * MS);
                r.full();
                r.tick(t);
            }
            sum += if i >= 60 { r.bitrate() / 1000 } else { 0 };
        }
        assert!(sum / 60 > 3_600, "{} kbit/s", sum / 60);
    }

    #[test]
    fn a_try_in_which_nothing_arrives_is_not_kept() {
        let mut t = Instant::now();
        let mut r = Rate::new(4_000_000, t);
        r.ack(200 * MS);
        while r.trial.is_none() {
            t += TICK;
            r.ack(240 * MS);
            r.full();
            r.tick(t);
        }
        while r.trial.is_some() {
            t += TICK;
            r.full();
            r.tick(t);
        }
        assert_eq!(r.bitrate(), 4_000_000);
    }
}
