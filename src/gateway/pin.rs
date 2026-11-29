//! Admission and accounting for PIN verification. Callers hold one mutex for the
//! whole decision, including the PIN comparison.
use std::collections::HashMap;
use std::net::IpAddr;
use std::time::{Duration, Instant};

const FAILS_BEFORE_BACKOFF: u32 = 5;
const BACKOFF: Duration = Duration::from_secs(60);
const MAX_BACKOFF: Duration = Duration::from_secs(15 * 60);
const FORGET_SOURCE: Duration = Duration::from_secs(30 * 60);

pub(super) struct Limiter {
    sources: HashMap<IpAddr, Failures>,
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
            // In any 24 hours, at most 12 + 720 shared and 4 + 240 fresh-source failures.
            shared: Budget::new(12, Duration::from_secs(120), now),
            fresh: Budget::new(4, Duration::from_secs(360), now),
        }
    }

    pub(super) fn check(
        &mut self,
        now: Instant,
        source: IpAddr,
        verify: impl FnOnce() -> bool,
    ) -> Decision {
        // Only admitted failures create entries. The budgets bound their number even when
        // every failure is from a different address.
        self.sources
            .retain(|_, f| now.duration_since(f.last) < FORGET_SOURCE);
        let prior = self.sources.get(&source);
        let source_wait = prior.map_or(Duration::ZERO, |f| {
            f.delay.saturating_sub(now.duration_since(f.last))
        });
        self.shared.refill(now);
        self.fresh.refill(now);
        let shared_wait = self.shared.wait();
        let budget_wait = if prior.is_none() {
            shared_wait.min(self.fresh.wait())
        } else {
            shared_wait
        };
        let wait = budget_wait.max(source_wait);
        if !wait.is_zero() {
            return Decision::RetryAfter(wait);
        }
        if verify() {
            self.sources.remove(&source);
            return Decision::Accepted;
        }
        let budget = if shared_wait.is_zero() {
            &mut self.shared
        } else {
            &mut self.fresh
        };
        budget.spend();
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
            budget_exhausted: !budget.wait().is_zero(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;
    use std::sync::{Barrier, Mutex};

    fn ip(n: u32) -> IpAddr {
        Ipv4Addr::from(n).into()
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
    fn fresh_source_can_sign_in_when_shared_budget_is_empty() {
        let now = Instant::now();
        let mut limiter = Limiter::new(now);
        for source in 1..=12 {
            assert!(matches!(
                limiter.check(now, ip(source), || false),
                Decision::Wrong { .. }
            ));
        }
        assert!(matches!(
            limiter.check(now, ip(1), || panic!("returning source used the reserve")),
            Decision::RetryAfter(_)
        ));
        for _ in 0..8 {
            assert!(matches!(
                limiter.check(now, ip(50), || true),
                Decision::Accepted
            ));
        }
        assert_eq!(limiter.fresh.credit, limiter.fresh.capacity);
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
