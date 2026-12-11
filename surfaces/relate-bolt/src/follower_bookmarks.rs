//! Admission of same-store bookmarks before a native follower read.

use std::time::{Duration, Instant};

use relate::{CancelToken, Database};

const MAX_WAIT_MS: u64 = 30_000;
const POLL: Duration = Duration::from_millis(10);
pub(super) const TIMEOUT_CODE: &str = "Neo.TransientError.Transaction.BookmarkTimeout";
pub(super) const INVALID_CODE: &str = "Neo.ClientError.Transaction.InvalidBookmark";

/// Opt-in follower bookmark admission for a Bolt listener. Clones share
/// shutdown cancellation, and no wait can reserve a connection indefinitely.
#[derive(Clone)]
pub struct FollowerBookmarks {
    timeout: Duration,
    shutdown: CancelToken,
}

impl FollowerBookmarks {
    /// `0` disables admission; `1..=30000` sets the wait in milliseconds.
    pub fn from_millis(ms: u64) -> Result<Option<Self>, String> {
        match ms {
            0 => Ok(None),
            1..=MAX_WAIT_MS => Ok(Some(Self {
                timeout: Duration::from_millis(ms),
                shutdown: CancelToken::new(),
            })),
            _ => Err(format!(
                "expected a timeout from 0 through {MAX_WAIT_MS} ms"
            )),
        }
    }

    /// Cancel pending bookmark waits and refuse new ones for this listener.
    pub fn shutdown(&self) {
        self.shutdown.cancel();
    }

    pub(super) fn wait<'a>(
        &self,
        db: &'a Database,
        sequence: u64,
        statement: Option<relate::StatementLimit>,
        keep_alive: Duration,
    ) -> Result<(impl Sized + 'a, Option<relate::StatementLimit>), WaitError> {
        let started = Instant::now();
        // Leave time for the statement's own heartbeat without writing to
        // the socket (which may block) from the bookmark wait.
        let mut budget = self.timeout.min(keep_alive);
        if let Some(limit) = statement {
            budget = budget.min(limit.budget);
        }
        loop {
            if self.shutdown.is_cancelled() {
                return Err(WaitError::Shutdown);
            }
            let elapsed = started.elapsed();
            if elapsed >= budget {
                return Err(WaitError::Timeout(budget));
            }
            if let Some(pin) = db
                .try_pin_follow_commit(sequence)
                .map_err(WaitError::Engine)?
            {
                if self.shutdown.is_cancelled() {
                    return Err(WaitError::Shutdown);
                }
                let elapsed = started.elapsed();
                if elapsed >= budget {
                    return Err(WaitError::Timeout(budget));
                }
                let remaining = statement.map(|limit| relate::StatementLimit {
                    budget: limit.budget - elapsed,
                    ..limit
                });
                return Ok((pin, remaining));
            }
            std::thread::sleep(POLL.min(budget.saturating_sub(started.elapsed())));
        }
    }
}

pub(super) enum WaitError {
    Timeout(Duration),
    Shutdown,
    Engine(relate::Error),
}
