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
//! look the same from here, so try it: with less bitrate more pictures arrive if the link was
//! what held them up, and as few as before if it wasn't.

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
/// Ticks over which arriving pictures are counted, before a trial and at its end.
const COUNTED: usize = 4;
/// Ticks a trial lasts: what was queued drains, then COUNTED of them count.
const TRIAL: u32 = 6;
/// This much more must arrive for the lower bitrate to be kept.
const GAIN: f32 = 1.2;
/// After a trial that changed nothing, none for this long: twice as long each time, up to
/// TRY_AGAIN_MOST.
const TRY_AGAIN: Duration = Duration::from_secs(30);
const TRY_AGAIN_MOST: Duration = Duration::from_secs(480);
const UP: f32 = 1.15;
/// How long the link must stay quiet at the full bitrate before larger pictures (`spare`) are
/// tried again: twice as long each time they fill it, up to SPARE_AFTER_MOST.
const SPARE_AFTER: Duration = Duration::from_secs(5);
const SPARE_AFTER_MOST: Duration = Duration::from_secs(80);
/// Lowest bitrate, as a share of the starting one, and in absolute terms.
const FLOOR_SHARE: u32 = 10;
const FLOOR: u32 = 600_000;

/// A lower bitrate being tried: what it was, how many pictures arrived in COUNTED ticks then,
/// and the ticks since.
struct Trial {
    from: u32,
    arrived: u32,
    ticks: u32,
}

pub struct Rate {
    max: u32,
    min: u32,
    cur: u32,
    /// Smoothed ack delay (None: no acks since a tick that had none).
    srtt: Option<Duration>,
    /// An ack came since the last tick.
    acked: bool,
    /// Least ack delay in the current and the previous BASE_WINDOW.
    base: Option<Duration>,
    window_min: Option<Duration>,
    window_start: Instant,
    /// Frames held back since the last tick.
    held: u32,
    /// A changed picture waited for the window since the last tick.
    full: bool,
    /// Acks since the last tick; per tick of the last COUNTED, the acks and `full`.
    acks: u32,
    recent: [(u32, bool); COUNTED],
    trial: Option<Trial>,
    no_trial_until: Instant,
    try_again: Duration,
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
        Rate { max, min, cur: max, srtt: None, acked: false, base: None, window_min: None, window_start: now, held: 0, full: false, acks: 0, recent: [(0, false); COUNTED], trial: None, no_trial_until: now, try_again: TRY_AGAIN, last_tick: now, last_down: None, last_change: now, spare: false, quiet: Duration::ZERO, spare_after: SPARE_AFTER }
    }

    pub fn bitrate(&self) -> u32 {
        self.cur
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
        let cur = self.trial.take().map_or(self.cur, |t| t.from);
        let share = cur as f64 / self.max as f64;
        self.max = max;
        self.min = (max / FLOOR_SHARE).max(FLOOR).min(max);
        self.cur = ((max as f64 * share) as u32).clamp(self.min, self.max);
    }

    /// An update was acknowledged `delay` after it was queued.
    pub fn ack(&mut self, delay: Duration) {
        self.acked = true;
        self.acks += 1;
        self.srtt = Some(match self.srtt {
            Some(s) => (s * 7 + delay) / 8,
            None => delay,
        });
        self.window_min = Some(self.window_min.map_or(delay, |m| m.min(delay)));
        self.base = Some(self.base.map_or(delay, |b| b.min(delay)));
    }

    /// A changed picture couldn't go out: the send queue was full.
    pub fn held(&mut self) {
        self.held += 1;
    }

    /// A changed picture couldn't go out: too many updates are unacknowledged.
    pub fn full(&mut self) {
        self.full = true;
    }

    /// Whether to try a lower bitrate, or keep or undo the one being tried. True: a filling link.
    fn try_lower(&mut self, now: Instant, congested: bool) -> bool {
        self.recent.rotate_left(1);
        self.recent[COUNTED - 1] = (std::mem::take(&mut self.acks), std::mem::take(&mut self.full));
        let arrived: u32 = self.recent.iter().map(|r| r.0).sum();
        let full = self.recent.iter().filter(|r| r.1).count();
        if congested {
            self.trial = None; // plain to see
            return false;
        }
        let Some(t) = &mut self.trial else {
            // Without any queue it can't be the link.
            let queued = matches!((self.srtt, self.base), (Some(s), Some(b)) if s > b + SLACK / 4);
            if full == COUNTED && queued && now >= self.no_trial_until && self.cur > self.min {
                self.trial = Some(Trial { from: self.cur, arrived, ticks: 0 });
                self.cur = ((self.cur as f32 * TRY) as u32).max(self.min);
                self.last_change = now;
            }
            return false;
        };
        t.ticks += 1;
        if t.ticks < TRIAL {
            return false;
        }
        let (from, before) = (t.from, t.arrived);
        self.trial = None;
        self.last_change = now;
        if full == 0 || arrived as f32 >= before as f32 * GAIN {
            self.last_down = Some(now);
            self.try_again = TRY_AGAIN;
            return true;
        }
        self.cur = from;
        self.no_trial_until = now + self.try_again;
        self.try_again = (self.try_again * 2).min(TRY_AGAIN_MOST);
        false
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
        let filling = self.try_lower(now, congested);
        if congested || filling {
            if self.spare {
                // (Room for a long while: this is a new state of the link, not the same one again.)
                self.spare_after = if self.quiet > SPARE_AFTER_MOST { SPARE_AFTER } else { (self.spare_after * 2).min(SPARE_AFTER_MOST) };
                self.spare = false;
            }
            self.quiet = Duration::ZERO;
        } else if acked && self.cur == self.max && self.trial.is_none() {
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
        } else if self.cur < self.max && self.trial.is_none() && !filling && now.duration_since(self.last_change) >= PROBE_AFTER && self.last_down.is_none_or(|t| now.duration_since(t) >= PROBE_AFTER) {
            self.cur = ((self.cur as f32 * UP) as u32).min(self.max);
            self.last_change = now;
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
    /// is less than 60 (then acks take `full`, else `quiet`). Returns the bitrate each second.
    fn full_window(r: &mut Rate, t: &mut Instant, secs: u32, quiet: Duration, full: Duration, fps: impl Fn(u32) -> f32) -> Vec<u32> {
        let mut due = 0.0;
        (0..secs)
            .map(|_| {
                for _ in 0..60 {
                    *t += Duration::from_micros(16_667);
                    let fps = fps(r.bitrate()).min(60.0);
                    due += fps / 60.0;
                    if due >= 1.0 {
                        due -= 1.0;
                        r.ack(if fps < 60.0 { full } else { quiet });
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
        // Too little delay for the other sign; the link carries 60 pictures at 1.6 Mbit/s.
        let rates = full_window(&mut r, &mut t, 30, 80 * MS, 120 * MS, |b| 60.0 * 1_600_000.0 / b as f32);
        assert!(rates[8..].iter().all(|&b| b <= 2_000_000), "{rates:?}");
    }

    #[test]
    fn a_full_window_on_a_long_link_keeps_the_bitrate() {
        let mut t = Instant::now();
        let mut r = Rate::new(4_000_000, t);
        r.ack(200 * MS);
        // The distance holds it at 25 pictures whatever the bitrate.
        let rates = full_window(&mut r, &mut t, 600, 200 * MS, 240 * MS, |_| 25.0);
        let low = rates.iter().filter(|&&b| b < 4_000_000).count();
        assert!((1..=15).contains(&low), "a few short tries in ten minutes: {low}");
        assert_eq!(r.bitrate(), 4_000_000);
        // With no queue at all, not even tried.
        let mut r = Rate::new(4_000_000, t);
        assert!(full_window(&mut r, &mut t, 60, 200 * MS, 200 * MS, |_| 25.0).iter().all(|&b| b == 4_000_000));
    }

    #[test]
    fn rebase_during_a_try_keeps_what_was_learned_before_it() {
        let mut t = Instant::now();
        let mut r = Rate::new(4_000_000, t);
        r.ack(200 * MS);
        while r.trial.is_none() {
            full_window(&mut r, &mut t, 1, 200 * MS, 240 * MS, |_| 25.0);
        }
        assert!(r.bitrate() < 4_000_000);
        r.rebase(8_000_000);
        assert_eq!(r.bitrate(), 8_000_000);
    }
}
