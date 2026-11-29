//! Admission and accounting for PIN verification. Callers hold one mutex for the
//! whole decision, including the PIN comparison.
use std::collections::{HashMap, VecDeque};
use std::net::{IpAddr, Ipv6Addr};
use std::time::{Duration, Instant};

const FAILS_BEFORE_BACKOFF: u32 = 5;
const BACKOFF: Duration = Duration::from_secs(60);
const MAX_BACKOFF: Duration = Duration::from_secs(15 * 60);
const FORGET_SOURCE: Duration = Duration::from_secs(30 * 60);
const DEVICE_WINDOW: Duration = Duration::from_secs(24 * 3600);
const DEVICE_FAILURE_CAP: usize = 20;

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub(super) enum Source {
    Address(IpAddr),
    Tailnet(String),
    Device(super::known::Id),
}

impl From<IpAddr> for Source {
    fn from(ip: IpAddr) -> Self {
        Self::Address(match ip.to_canonical() {
            IpAddr::V6(ip) => IpAddr::V6(Ipv6Addr::from(ip.to_bits() & (u128::MAX << 64))),
            ip => ip,
        })
    }
}

pub(super) struct Limiter {
    sources: HashMap<Source, Failures>,
    device_failures: HashMap<super::known::Id, VecDeque<Instant>>,
    shared: Budget,
    fresh: Budget,
}

struct Failures {
    count: u32,
    last: Instant,
    delay: Duration,
}

struct Budget {
    capacity: Duration,
    interval: Duration,
    credit: Duration,
    updated: Instant,
}

impl Budget {
    fn new(burst: u32, interval: Duration, now: Instant) -> Self {
        let capacity = interval * burst;
        Self {
            capacity,
            interval,
            credit: capacity,
            updated: now,
        }
    }

    fn refill(&mut self, now: Instant) {
        self.credit = (self.credit + now.duration_since(self.updated)).min(self.capacity);
        self.updated = now;
    }

    fn wait(&self) -> Duration {
        self.interval.saturating_sub(self.credit)
    }

    fn spend(&mut self) {
        self.credit -= self.interval;
    }
}

pub(super) enum Decision {
    Accepted,
    Wrong {
        source_delay: Duration,
        budget_exhausted: bool,
    },
    RetryAfter(Duration),
}

impl Limiter {
    pub(super) fn new(now: Instant) -> Self {
        Self {
            sources: HashMap::new(),
            device_failures: HashMap::new(),
            // In any 24 hours, at most 12 + 720 shared and 4 + 240 fresh-source failures.
            shared: Budget::new(12, Duration::from_secs(120), now),
            fresh: Budget::new(4, Duration::from_secs(360), now),
        }
    }

    /// A recognized browser: its own limits until it reaches the daily cap, then the same
    /// path as an unrecognized one from its address (per-source backoff and the shared
    /// budgets). A cookie, even a stolen one, never makes that browser wait longer than an
    /// unrecognized browser would.
    pub(super) fn check_known(
        &mut self,
        now: Instant,
        id: super::known::Id,
        address: Source,
        verify: impl FnOnce() -> bool,
    ) -> Decision {
        let source = if self.device_capped(now, id) { address } else { Source::Device(id) };
        self.check(now, source, verify)
    }

    /// Forget failures older than the window; is this browser at its daily cap?
    fn device_capped(&mut self, now: Instant, id: super::known::Id) -> bool {
        self.device_failures.retain(|_, failures| {
            failures.back().is_some_and(|last| now.duration_since(*last) < DEVICE_WINDOW)
        });
        let Some(failures) = self.device_failures.get_mut(&id) else { return false };
        while failures.front().is_some_and(|first| now.duration_since(*first) >= DEVICE_WINDOW) {
            failures.pop_front();
        }
        failures.len() >= DEVICE_FAILURE_CAP
    }

    pub(super) fn check(
        &mut self,
        now: Instant,
        source: Source,
        verify: impl FnOnce() -> bool,
    ) -> Decision {
        // Unknown sources only create entries after spending budget. Known devices
        // can create them only with a cookie issued after a successful PIN login.
        self.sources
            .retain(|_, f| now.duration_since(f.last) < FORGET_SOURCE);
        let device = match &source {
            Source::Device(id) => Some(*id),
            _ => None,
        };
        // The daily history is independent of success and the shorter source backoff. Callers
        // with an address use `check_known`, which falls back before this point; checked
        // directly, a capped browser waits for its oldest failure to leave the window.
        let mut device_wait = Duration::ZERO;
        if let Some(id) = device {
            if self.device_capped(now, id) {
                device_wait = DEVICE_WINDOW - now.duration_since(self.device_failures[&id][0]);
            }
        }
        let prior = self.sources.get(&source);
        let source_wait = prior.map_or(Duration::ZERO, |f| {
            f.delay.saturating_sub(now.duration_since(f.last))
        });
        let budget = if device.is_some() {
            None
        } else {
            self.shared.refill(now);
            self.fresh.refill(now);
            // Prefer shared credit. Reserve credit can help after a few typos, until
            // the source reaches the backoff threshold.
            if self.shared.wait().is_zero()
                || prior.is_some_and(|f| f.count >= FAILS_BEFORE_BACKOFF)
            {
                Some(&mut self.shared)
            } else if self.fresh.wait() < self.shared.wait() {
                Some(&mut self.fresh)
            } else {
                Some(&mut self.shared)
            }
        };
        let wait = budget
            .as_ref()
            .map_or(source_wait, |budget| source_wait.max(budget.wait()));
        let wait = wait.max(device_wait);
        if !wait.is_zero() {
            return Decision::RetryAfter(wait);
        }
        if verify() {
            self.sources.remove(&source);
            return Decision::Accepted;
        }
        let budget_exhausted = if let Some(id) = device {
            let failures = self.device_failures.entry(id).or_default();
            failures.push_back(now);
            failures.len() >= DEVICE_FAILURE_CAP
        } else {
            budget.is_some_and(|budget| {
                budget.spend();
                !budget.wait().is_zero()
            })
        };
        let f = self.sources.entry(source).or_insert(Failures {
            count: 0,
            last: now,
            delay: Duration::ZERO,
        });
        f.count += 1;
        f.last = now;
        if f.count >= FAILS_BEFORE_BACKOFF {
            f.delay = (f.delay * 2).max(BACKOFF).min(MAX_BACKOFF);
        }
        Decision::Wrong {
            source_delay: f.delay,
            budget_exhausted,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;
    use std::sync::{Barrier, Mutex};

    fn ip(n: u32) -> Source {
        Source::from(IpAddr::from(Ipv4Addr::from(n)))
    }

    #[test]
    fn distributed_failures_stay_within_the_daily_budget() {
        let start = Instant::now();
        let mut limiter = Limiter::new(start);
        let mut verified = 0;
        for second in (0..=86_400).step_by(120) {
            for source in 0..16 {
                limiter.check(
                    start + Duration::from_secs(second),
                    ip(second as u32 * 16 + source),
                    || {
                        verified += 1;
                        false
                    },
                );
            }
        }
        assert_eq!(verified, 976);
    }

    #[test]
    fn scattered_typos_expire_and_success_clears_the_source() {
        let start = Instant::now();
        let mut limiter = Limiter::new(start);
        for hour in 0..(24 * 10) {
            let now = start + Duration::from_secs(hour * 3600);
            for _ in 0..4 {
                assert!(
                    matches!(limiter.check(now, ip(1), || false), Decision::Wrong { source_delay, .. } if source_delay.is_zero())
                );
            }
            if hour % 2 == 0 {
                assert!(matches!(
                    limiter.check(now, ip(1), || true),
                    Decision::Accepted
                ));
                assert!(!limiter.sources.contains_key(&ip(1)));
            }
        }
    }

    #[test]
    fn source_backoff_doubles_and_is_capped() {
        let mut now = Instant::now();
        let mut limiter = Limiter::new(now);
        for secs in [0, 0, 0, 0, 60, 120, 240, 480, 900, 900] {
            let expected = Duration::from_secs(secs);
            assert!(
                matches!(limiter.check(now, ip(1), || false), Decision::Wrong { source_delay, .. } if source_delay == expected)
            );
            if secs > 0 {
                assert!(
                    matches!(limiter.check(now, ip(1), || panic!("verified during backoff")), Decision::RetryAfter(d) if d == expected)
                );
            }
            now += expected;
        }
    }

    #[test]
    fn sources_with_few_typos_can_use_reserve_when_shared_budget_is_empty() {
        let now = Instant::now();
        let mut limiter = Limiter::new(now);
        for source in 1..=12 {
            assert!(matches!(
                limiter.check(now, ip(source), || false),
                Decision::Wrong { .. }
            ));
        }
        for _ in 0..4 {
            assert!(matches!(
                limiter.check(now, ip(1), || true),
                Decision::Accepted
            ));
        }
        for _ in 0..8 {
            assert!(matches!(
                limiter.check(now, ip(50), || true),
                Decision::Accepted
            ));
        }
        assert_eq!(limiter.fresh.credit, limiter.fresh.capacity);
    }

    #[test]
    fn reserve_is_unavailable_at_the_source_backoff_threshold() {
        let t = Instant::now();
        let mut limiter = Limiter::new(t);
        for _ in 0..5 {
            assert!(matches!(
                limiter.check(t, ip(1), || false),
                Decision::Wrong { .. }
            ));
        }
        for source in 2..=8 {
            assert!(matches!(
                limiter.check(t, ip(source), || false),
                Decision::Wrong { .. }
            ));
        }
        assert!(matches!(
            limiter.check(t + BACKOFF, ip(1), || panic!(
                "source used reserve after five failures"
            )),
            Decision::RetryAfter(_)
        ));
        assert!(matches!(
            limiter.check(t + BACKOFF, ip(2), || true),
            Decision::Accepted
        ));
    }

    #[test]
    fn recognized_browser_can_sign_in_during_sustained_unknown_source_rotation() {
        let t = Instant::now();
        let mut limiter = Limiter::new(t);
        for source in 0..16 {
            assert!(matches!(
                limiter.check(t, ip(source), || false),
                Decision::Wrong { .. }
            ));
        }
        let known = Source::Device([1; 16]);
        let mut denied = 0;
        for n in 1..=960 {
            let now = t + Duration::from_secs(n * 90);
            limiter.check(now, ip(16 + n as u32), || false);
            if matches!(
                limiter.check(now, ip(u32::MAX), || true),
                Decision::RetryAfter(_)
            ) {
                denied += 1;
            }
            assert!(matches!(
                limiter.check(now, known.clone(), || true),
                Decision::Accepted
            ));
        }
        assert!(
            denied > 0,
            "the simulated rotation never exhausted unknown-source admission"
        );
    }

    #[test]
    fn recognized_browser_still_backs_off_without_affecting_other_browsers() {
        let now = Instant::now();
        let mut limiter = Limiter::new(now);
        for _ in 0..5 {
            assert!(matches!(
                limiter.check(now, Source::Device([1; 16]), || false),
                Decision::Wrong { .. }
            ));
        }
        assert!(
            matches!(limiter.check(now, Source::Device([1; 16]), || panic!("known device skipped backoff")), Decision::RetryAfter(d) if d == BACKOFF)
        );
        assert!(matches!(
            limiter.check(now, Source::Device([2; 16]), || true),
            Decision::Accepted
        ));
        assert_eq!(limiter.shared.credit, limiter.shared.capacity);
        assert_eq!(limiter.fresh.credit, limiter.fresh.capacity);
    }

    #[test]
    fn recognized_browser_daily_cap_survives_success_and_backoff_expiry() {
        let start = Instant::now();
        let mut limiter = Limiter::new(start);
        let device = Source::Device([1; 16]);
        for attempt in 0..DEVICE_FAILURE_CAP {
            let now = start + FORGET_SOURCE * attempt as u32;
            assert!(matches!(
                limiter.check(now, device.clone(), || false),
                Decision::Wrong { .. }
            ));
            if attempt == 9 {
                assert!(matches!(
                    limiter.check(now, device.clone(), || true),
                    Decision::Accepted
                ));
            }
        }
        let next = start + FORGET_SOURCE * DEVICE_FAILURE_CAP as u32;
        assert!(matches!(
            limiter.check(next, device.clone(), || panic!("checked a PIN above the daily cap")),
            Decision::RetryAfter(wait) if wait == DEVICE_WINDOW - next.duration_since(start)
        ));
        assert!(matches!(
            limiter.check(next, Source::Device([2; 16]), || true),
            Decision::Accepted
        ));
        assert!(matches!(
            limiter.check(start + DEVICE_WINDOW, device.clone(), || false),
            Decision::Wrong { .. }
        ));
        assert!(matches!(
            limiter.check(start + DEVICE_WINDOW, device, || panic!("more than one daily slot reopened")),
            Decision::RetryAfter(wait) if wait == FORGET_SOURCE
        ));
    }

    /// Spend a recognized browser's daily cap without tripping its short backoff.
    fn cap(limiter: &mut Limiter, start: Instant, id: [u8; 16], from: Source) -> Instant {
        for attempt in 0..DEVICE_FAILURE_CAP {
            let now = start + FORGET_SOURCE * attempt as u32;
            assert!(matches!(limiter.check_known(now, id, from.clone(), || false), Decision::Wrong { .. }));
        }
        assert!(limiter.device_capped(start + FORGET_SOURCE * DEVICE_FAILURE_CAP as u32, id));
        start + FORGET_SOURCE * DEVICE_FAILURE_CAP as u32
    }

    #[test]
    fn a_capped_recognized_browser_falls_back_to_its_address_and_the_shared_budgets() {
        let start = Instant::now();
        let mut limiter = Limiter::new(start);
        let id = [3; 16];
        let next = cap(&mut limiter, start, id, ip(9));
        // Not a day's wait: the correct PIN is checked on the address path at once.
        let mut checked = false;
        assert!(matches!(limiter.check_known(next, id, ip(9), || { checked = true; true }), Decision::Accepted));
        assert!(checked);
        // Its failures now spend the shared budgets like any unrecognized browser's, so the
        // 976-per-day total holds: 12 + 4 at once from fresh addresses, then a refill wait.
        let mut verified = 0;
        for n in 0..32 {
            limiter.check_known(next, id, ip(100 + n), || { verified += 1; false });
        }
        assert_eq!(verified, 16);
        assert!(matches!(
            limiter.check_known(next, id, ip(200), || panic!("checked beyond the shared budgets")),
            Decision::RetryAfter(_)
        ));
        // A day later the browser's own limit applies again.
        let later = start + DEVICE_WINDOW + FORGET_SOURCE * DEVICE_FAILURE_CAP as u32;
        assert!(!limiter.device_capped(later, id));
    }

    #[test]
    fn a_stolen_cookie_cannot_hold_the_victim_browser_beyond_source_backoff() {
        let start = Instant::now();
        let mut limiter = Limiter::new(start);
        let id = [4; 16];
        let (attacker, victim) = (ip(66), ip(7));
        // While the browser's own backoff runs, the wait is at most the usual 15 minutes.
        for _ in 0..12 {
            limiter.check_known(start, id, attacker.clone(), || false);
        }
        assert!(matches!(
            limiter.check_known(start, id, victim.clone(), || panic!("verified during backoff")),
            Decision::RetryAfter(wait) if wait <= MAX_BACKOFF
        ));
        // The attacker uses up the daily cap, then keeps guessing from its own address.
        let mut limiter = Limiter::new(start);
        let next = cap(&mut limiter, start, id, attacker.clone());
        for _ in 0..12 {
            limiter.check_known(next, id, attacker.clone(), || false);
        }
        // The victim, on another address, signs in right away with the same cookie.
        assert!(matches!(limiter.check_known(next, id, victim, || true), Decision::Accepted));
    }

    #[test]
    fn ipv6_rotation_inside_one_prefix_shares_backoff() {
        let t = Instant::now();
        let mut limiter = Limiter::new(t);
        let mut verified = 0;
        for n in 1..=10 {
            let source = Source::from(format!("2001:db8:1:2::{n}").parse::<IpAddr>().unwrap());
            limiter.check(t, source, || {
                verified += 1;
                false
            });
        }
        assert_eq!(verified, 5);
        let other = Source::from("2001:db8:1:3::1".parse::<IpAddr>().unwrap());
        assert!(matches!(
            limiter.check(t, other, || true),
            Decision::Accepted
        ));
        let mapped = Source::from("::ffff:192.0.2.1".parse::<IpAddr>().unwrap());
        assert_eq!(mapped, Source::from("192.0.2.1".parse::<IpAddr>().unwrap()));
    }

    #[test]
    fn one_source_cannot_deny_an_unrelated_login() {
        let start = Instant::now();
        let mut limiter = Limiter::new(start);
        for second in (0..=86_400).step_by(60) {
            let now = start + Duration::from_secs(second);
            // Try a burst on every tick, including before any backoff has started.
            for _ in 0..5 {
                limiter.check(now, ip(1), || false);
            }
            assert!(matches!(
                limiter.check(now, ip(2), || true),
                Decision::Accepted
            ));
        }
    }

    #[test]
    fn budget_reopens_at_the_next_refill() {
        let now = Instant::now();
        let mut limiter = Limiter::new(now);
        for source in 1..=16 {
            assert!(matches!(
                limiter.check(now, ip(source), || false),
                Decision::Wrong { .. }
            ));
        }
        assert!(matches!(
            limiter.check(now, ip(50), || panic!("verified without budget")),
            Decision::RetryAfter(d) if d == Duration::from_secs(120)
        ));
        assert!(matches!(
            limiter.check(now + Duration::from_secs(120), ip(50), || true),
            Decision::Accepted
        ));
    }

    #[test]
    fn concurrent_requests_cannot_overshoot_either_budget() {
        let now = Instant::now();
        let limiter = Mutex::new(Limiter::new(now));
        let barrier = Barrier::new(32);
        std::thread::scope(|scope| {
            let handles: Vec<_> = (0..32)
                .map(|source| {
                    let limiter = &limiter;
                    let barrier = &barrier;
                    scope.spawn(move || {
                        barrier.wait();
                        matches!(
                            limiter.lock().unwrap().check(now, ip(source), || false),
                            Decision::Wrong { .. }
                        )
                    })
                })
                .collect();
            let failures = handles
                .into_iter()
                .map(|h| h.join().unwrap())
                .filter(|wrong| *wrong)
                .count();
            assert_eq!(failures, 16);
        });
    }
}
