#![forbid(unsafe_code)]

//! The circuit breaker guard — a technology of `xmip-core-resilience`
//! (ADR-0048).
//!
//! Consecutive failures up to a threshold open the circuit; while it is open
//! every attempt is refused without being made. Once the open period has
//! passed the circuit is half-open: one trial attempt is let through, and a
//! success closes the circuit while a failure opens it again for another
//! period. A success at any time forgets the failures counted so far. The
//! guard keeps its state behind a lock, so one breaker may stand in front of
//! many callers, and counts the open period on the monotonic reading of the
//! Clock it is handed (`xcore::Clock::monotonic_nanos`; ADR-0068, amendment
//! 2026-11-15), so a test steps its clock past the period.

use std::sync::{Arc, Mutex};
use std::time::Duration;
use xcore::Clock;
use xcore::clock::between;
use xcore::lock::Locked;

use resilience::{Attempt, Decision, Guard};

/// Where the circuit stands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    /// Attempts go; failures are counted.
    Closed,
    /// Attempts are refused until the open period has passed.
    Open,
    /// The open period has passed; one trial attempt decides.
    HalfOpen,
}

#[derive(Debug)]
struct Inner {
    failures: u32,
    /// When the circuit opened, on the clock's monotonic reading.
    opened_at: Option<i128>,
    trial_in_flight: bool,
}

/// The circuit breaker guard.
pub struct CircuitBreaker {
    failure_threshold: u32,
    open_for: Duration,
    clock: Arc<dyn Clock>,
    inner: Mutex<Inner>,
}

/// The threshold, the period and where the circuit stands: the clock has no
/// words of its own.
impl std::fmt::Debug for CircuitBreaker {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CircuitBreaker")
            .field("failure_threshold", &self.failure_threshold)
            .field("open_for", &self.open_for)
            .field("inner", &self.inner)
            .finish_non_exhaustive()
    }
}

impl CircuitBreaker {
    /// Open after `failure_threshold` consecutive failures, for `open_for`
    /// counted on `clock`. A threshold of zero is taken as one.
    #[must_use]
    pub fn new(failure_threshold: u32, open_for: Duration, clock: Arc<dyn Clock>) -> Self {
        Self {
            failure_threshold: failure_threshold.max(1),
            open_for,
            clock,
            inner: Mutex::new(Inner {
                failures: 0,
                opened_at: None,
                trial_in_flight: false,
            }),
        }
    }

    /// Where the circuit stands now.
    #[must_use]
    pub fn state(&self) -> State {
        let inner = self.lock();
        self.state_of(&inner, self.clock.monotonic_nanos())
    }

    /// Consecutive failures counted while closed.
    #[must_use]
    pub fn failures(&self) -> u32 {
        self.lock().failures
    }

    /// How long the circuit has been open at `now`, where it is.
    fn open_since(inner: &Inner, now: i128) -> Option<Duration> {
        inner.opened_at.map(|opened_at| between(opened_at, now))
    }

    fn state_of(&self, inner: &Inner, now: i128) -> State {
        match Self::open_since(inner, now) {
            None => State::Closed,
            Some(open) if open >= self.open_for => State::HalfOpen,
            Some(_) => State::Open,
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.locked()
    }
}

impl Guard for CircuitBreaker {
    fn technology(&self) -> &'static str {
        "circuit-breaker"
    }

    fn before(&self, _: u32) -> Decision {
        let mut inner = self.lock();
        let now = self.clock.monotonic_nanos();
        match self.state_of(&inner, now) {
            State::Closed => Decision::Proceed,
            State::Open => {
                let open = Self::open_since(&inner, now).unwrap_or_default();
                let remaining = self.open_for.saturating_sub(open);
                Decision::Refuse(format!(
                    "the circuit is open for {}ms more",
                    remaining.as_millis()
                ))
            }
            State::HalfOpen if inner.trial_in_flight => {
                Decision::Refuse("the circuit is half-open and a trial is in flight".into())
            }
            State::HalfOpen => {
                inner.trial_in_flight = true;
                Decision::Proceed
            }
        }
    }

    fn after(&self, attempt: &Attempt) -> Decision {
        let mut inner = self.lock();
        let now = self.clock.monotonic_nanos();
        if attempt.succeeded() {
            inner.failures = 0;
            inner.opened_at = None;
            inner.trial_in_flight = false;
        } else if inner.opened_at.is_some() {
            inner.opened_at = Some(now);
            inner.trial_in_flight = false;
        } else {
            inner.failures += 1;
            if inner.failures >= self.failure_threshold {
                inner.failures = 0;
                inner.opened_at = Some(now);
            }
        }
        Decision::Proceed
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use resilience::{Guarded, execute};
    use std::assert_matches;
    use std::cell::Cell;
    use xcore::Failure;
    use xcore::clock::Stepped;

    /// The open period the breakers here are opened for.
    const OPEN_FOR: Duration = Duration::from_secs(60);

    /// The least a stepped clock passes.
    const NANOSECOND: Duration = Duration::from_nanos(1);

    /// A breaker opening after `failure_threshold` failures, for
    /// [`OPEN_FOR`] counted on the clock beside it.
    fn breaker(failure_threshold: u32) -> (CircuitBreaker, Arc<Stepped>) {
        let clock = Arc::new(Stepped::default());
        let counted = Arc::clone(&clock) as Arc<dyn Clock>;
        (
            CircuitBreaker::new(failure_threshold, OPEN_FOR, counted),
            clock,
        )
    }

    fn failed() -> Attempt {
        Attempt {
            number: 1,
            elapsed: Duration::ZERO,
            failure: Some(Failure::retryable("again")),
        }
    }

    fn succeeded() -> Attempt {
        Attempt {
            number: 1,
            elapsed: Duration::ZERO,
            failure: None,
        }
    }

    #[test]
    fn failures_up_to_the_threshold_open_the_circuit_and_attempts_are_refused() {
        let (breaker, _) = breaker(2);
        assert_eq!(breaker.technology(), "circuit-breaker");
        assert_eq!(breaker.state(), State::Closed);
        assert_eq!(breaker.before(1), Decision::Proceed);
        assert_eq!(breaker.after(&failed()), Decision::Proceed);
        assert_eq!(breaker.failures(), 1);
        assert_eq!(breaker.state(), State::Closed);
        assert_eq!(breaker.after(&failed()), Decision::Proceed);
        assert_eq!(breaker.state(), State::Open);
        match breaker.before(3) {
            Decision::Refuse(reason) => assert!(reason.contains("open"), "{reason}"),
            other => panic!("expected a refusal, got {other:?}"),
        }
    }

    #[test]
    fn a_success_forgets_the_failures_counted_so_far() {
        let (breaker, _) = breaker(3);
        breaker.after(&failed());
        breaker.after(&failed());
        assert_eq!(breaker.failures(), 2);
        breaker.after(&succeeded());
        assert_eq!(breaker.failures(), 0);
        breaker.after(&failed());
        breaker.after(&failed());
        assert_eq!(breaker.state(), State::Closed);
    }

    #[test]
    fn after_the_open_period_one_trial_goes_and_its_outcome_decides() {
        let (breaker, clock) = breaker(1);
        breaker.after(&failed());
        assert_eq!(breaker.state(), State::Open);
        clock.pass(OPEN_FOR.saturating_sub(NANOSECOND));
        assert_eq!(breaker.state(), State::Open, "a nanosecond short");
        clock.pass(NANOSECOND);
        assert_eq!(breaker.state(), State::HalfOpen, "its open period passed");
        assert_eq!(breaker.before(1), Decision::Proceed, "the trial goes");
        assert_matches!(breaker.before(1), Decision::Refuse(_), "one at a time");
        breaker.after(&failed());
        assert_eq!(breaker.state(), State::Open, "a failed trial re-opens");
        clock.pass(OPEN_FOR.saturating_sub(NANOSECOND));
        assert_eq!(breaker.state(), State::Open, "for a whole period again");
        clock.pass(NANOSECOND);
        assert_eq!(breaker.before(1), Decision::Proceed);
        breaker.after(&succeeded());
        assert_eq!(breaker.state(), State::Closed, "a successful trial closes");
        assert_eq!(breaker.before(1), Decision::Proceed);
    }

    #[test]
    fn an_open_circuit_says_how_long_it_stays_open() {
        let (breaker, clock) = breaker(1);
        breaker.after(&failed());
        clock.pass(Duration::from_secs(15));
        assert_eq!(
            breaker.before(1),
            Decision::Refuse("the circuit is open for 45000ms more".into())
        );
    }

    #[test]
    fn under_execute_an_open_circuit_refuses_without_running_the_operation() {
        let (breaker, _) = breaker(1);
        let guards: [&dyn Guard; 1] = [&breaker];
        let calls = Cell::new(0);
        let first: Result<Guarded<()>, Failure> = execute(&guards, || {
            calls.set(calls.get() + 1);
            Err(Failure::permanent("broken"))
        });
        assert_eq!(first, Err(Failure::permanent("broken")));
        assert_eq!(calls.get(), 1);
        let second = execute(&guards, || {
            calls.set(calls.get() + 1);
            Ok(())
        });
        assert_matches!(second, Ok(Guarded::Refused(_)), "{second:?}");
        assert_eq!(calls.get(), 1, "refused before any attempt");
    }

    /// Tries again on a retryable failure, as the retry technology does.
    struct Again(u32);

    impl Guard for Again {
        fn technology(&self) -> &'static str {
            "retry"
        }

        fn before(&self, _: u32) -> Decision {
            Decision::Proceed
        }

        fn after(&self, attempt: &Attempt) -> Decision {
            match &attempt.failure {
                Some(failure) if failure.retryable && attempt.number < self.0 => {
                    Decision::Wait(Duration::ZERO)
                }
                _ => Decision::Proceed,
            }
        }
    }

    #[test]
    fn a_breaker_ahead_of_retry_stops_the_retries_once_it_opens() {
        let (breaker, _) = breaker(2);
        let guards: [&dyn Guard; 2] = [&breaker, &Again(5)];
        let calls = Cell::new(0);
        let outcome: Result<Guarded<()>, Failure> = execute(&guards, || {
            calls.set(calls.get() + 1);
            Err(Failure::retryable("again"))
        });
        assert_matches!(outcome, Ok(Guarded::Refused(_)), "{outcome:?}");
        assert_eq!(
            calls.get(),
            2,
            "two failures opened it; the third was refused"
        );
        assert_eq!(breaker.state(), State::Open);
    }
}
