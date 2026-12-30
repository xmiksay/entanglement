//! A script run's wall clock (#1019): the `timeout` budget counts only while
//! the run is not parked on a human. An approval card a nested call parks
//! pauses it ([`RunClock::paused`]); network, host tools and `time::sleep`
//! keep counting. Tokio's clock, so a paused-time test drives it.

use std::sync::Mutex;
use std::time::Duration;

use tokio::time::Instant;

/// The run's budget and how much of it is spent.
#[derive(Debug)]
pub(crate) struct RunClock {
    budget: Duration,
    state: Mutex<State>,
}

#[derive(Debug)]
struct State {
    /// Time spent before the current running stretch.
    spent: Duration,
    /// When the current running stretch began — `None` while parked.
    since: Option<Instant>,
    /// Nested pauses (a park inside a park never resumes early).
    parks: u32,
}

impl RunClock {
    /// A clock running from now.
    pub(crate) fn start(budget: Duration) -> Self {
        Self {
            budget,
            state: Mutex::new(State {
                spent: Duration::ZERO,
                since: Some(Instant::now()),
                parks: 0,
            }),
        }
    }

    pub(crate) fn budget(&self) -> Duration {
        self.budget
    }

    fn spent(state: &State) -> Duration {
        state.spent + state.since.map_or(Duration::ZERO, |s| s.elapsed())
    }

    /// What is left of the budget (zero once spent).
    pub(crate) fn remaining(&self) -> Duration {
        let state = self.lock();
        self.budget.saturating_sub(Self::spent(&state))
    }

    /// When the budget runs out if nothing parks first — `None` while
    /// parked.
    pub(crate) fn deadline(&self) -> Option<Instant> {
        let state = self.lock();
        let left = self.budget.saturating_sub(Self::spent(&state));
        state.since.map(|_| Instant::now() + left)
    }

    pub(crate) fn expired(&self) -> bool {
        self.remaining().is_zero()
    }

    /// Stop the clock until the returned guard drops.
    pub(crate) fn paused(&self) -> Paused<'_> {
        let mut state = self.lock();
        if state.parks == 0 {
            if let Some(since) = state.since.take() {
                state.spent += since.elapsed();
            }
        }
        state.parks += 1;
        Paused(self)
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        // A poisoned clock only ever held plain durations: keep using them.
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// A pause of [`RunClock`]; the clock runs again when the last one drops.
pub(crate) struct Paused<'a>(&'a RunClock);

impl Drop for Paused<'_> {
    fn drop(&mut self) {
        let mut state = self.0.lock();
        state.parks = state.parks.saturating_sub(1);
        if state.parks == 0 && state.since.is_none() {
            state.since = Some(Instant::now());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn a_park_stops_the_clock_and_nesting_resumes_once() {
        let clock = RunClock::start(Duration::from_secs(5));
        tokio::time::advance(Duration::from_secs(2)).await;
        assert_eq!(clock.remaining(), Duration::from_secs(3));
        {
            let _outer = clock.paused();
            let inner = clock.paused();
            assert!(clock.deadline().is_none());
            tokio::time::advance(Duration::from_secs(60)).await;
            drop(inner);
            assert!(clock.deadline().is_none(), "the outer park still holds");
            assert_eq!(clock.remaining(), Duration::from_secs(3));
        }
        tokio::time::advance(Duration::from_secs(1)).await;
        assert_eq!(clock.remaining(), Duration::from_secs(2));
        assert!(!clock.expired());
        tokio::time::advance(Duration::from_secs(3)).await;
        assert!(clock.expired());
        assert_eq!(clock.remaining(), Duration::ZERO);
    }
}
