//! Local sliding-window limiter. Skinport's listings and sales history share 8 requests
//! per 5 minutes. Uses `tokio::time::Instant`, so it follows paused tokio time in tests.

use std::collections::VecDeque;
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use cs2_arb_core::{Error, Result};
use serde::{Deserialize, Serialize};
use tokio::time::Instant;

use crate::clock::Clock;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WindowLimit {
    pub max_requests: u32,
    pub window: Duration,
}

impl WindowLimit {
    /// Skinport `/v1/items` and `/v1/sales/history`: 8 requests per 5 minutes.
    pub const SKINPORT: Self = Self {
        max_requests: 8,
        window: Duration::from_secs(300),
    };
}

/// What to do when the local budget is exhausted.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum LimitPolicy {
    /// Fail fast with `Error::RateLimited { retry_after }`.
    #[default]
    Reject,
    /// Sleep until a slot frees up.
    Wait,
}

#[derive(Debug)]
struct State {
    sent: VecDeque<Instant>,
    blocked_until: Option<Instant>,
}

#[derive(Debug)]
pub struct SlidingWindowLimiter {
    limit: WindowLimit,
    state: Mutex<State>,
}

impl SlidingWindowLimiter {
    pub fn new(limit: WindowLimit) -> Result<Self> {
        if limit.max_requests == 0 || limit.window.is_zero() {
            return Err(Error::InvalidConfig(
                "rate limit needs max_requests > 0 and a nonzero window".into(),
            ));
        }
        Ok(Self {
            limit,
            state: Mutex::new(State {
                sent: VecDeque::new(),
                blocked_until: None,
            }),
        })
    }

    pub fn limit(&self) -> WindowLimit {
        self.limit
    }

    /// Takes a slot now, or returns how long until one is available.
    pub fn try_acquire(&self) -> std::result::Result<(), Duration> {
        let now = Instant::now();
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(until) = state.blocked_until {
            if now < until {
                return Err(until - now);
            }
            state.blocked_until = None;
        }
        while let Some(&oldest) = state.sent.front() {
            if now.duration_since(oldest) >= self.limit.window {
                state.sent.pop_front();
            } else {
                break;
            }
        }
        if state.sent.len() < self.limit.max_requests as usize {
            state.sent.push_back(now);
            return Ok(());
        }
        let oldest = *state.sent.front().expect("non-empty when full");
        Err((oldest + self.limit.window) - now)
    }

    pub async fn acquire(&self, policy: LimitPolicy) -> Result<()> {
        loop {
            match self.try_acquire() {
                Ok(()) => return Ok(()),
                Err(wait) => match policy {
                    LimitPolicy::Reject => return Err(Error::RateLimited { retry_after: wait }),
                    LimitPolicy::Wait => tokio::time::sleep(wait).await,
                },
            }
        }
    }

    /// Blocks all requests for `penalty` (e.g. after a server 429).
    pub fn penalize(&self, penalty: Duration) {
        let until = Instant::now() + penalty;
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.blocked_until = Some(state.blocked_until.map_or(until, |u| u.max(until)));
    }
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct PersistedWindowState {
    #[serde(default)]
    sent_ms: Vec<i64>,
    #[serde(default)]
    blocked_until_ms: Option<i64>,
    #[serde(default)]
    max_window_ms: i64,
}

/// Cross-process sliding-window limiter backed by a lock-protected JSON file.
///
/// Separate OS processes (for example `cs2-arb-mock@cs2` and `cs2-arb-mock@rust`)
/// pointing at the same file share a single quota window and cooldown state.
pub struct SharedWindowLimiter {
    path: PathBuf,
    limit: WindowLimit,
    clock: Arc<dyn Clock>,
}

impl std::fmt::Debug for SharedWindowLimiter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SharedWindowLimiter")
            .field("path", &self.path)
            .field("limit", &self.limit)
            .finish()
    }
}

impl SharedWindowLimiter {
    pub fn new(path: PathBuf, limit: WindowLimit, clock: Arc<dyn Clock>) -> Result<Self> {
        if limit.max_requests == 0 || limit.window.is_zero() {
            return Err(Error::InvalidConfig(
                "rate limit needs max_requests > 0 and a nonzero window".into(),
            ));
        }
        Ok(Self { path, limit, clock })
    }

    pub async fn try_acquire(&self) -> Result<std::result::Result<(), Duration>> {
        let path = self.path.clone();
        let limit = self.limit;
        let now_ms = self.clock.now().timestamp_millis();
        tokio::task::spawn_blocking(move || shared_try_acquire(&path, limit, now_ms))
            .await
            .map_err(|err| Error::Storage(format!("shared limiter task failed: {err}")))?
    }

    pub async fn acquire(&self, policy: LimitPolicy) -> Result<()> {
        loop {
            match self.try_acquire().await? {
                Ok(()) => return Ok(()),
                Err(wait) => match policy {
                    LimitPolicy::Reject => return Err(Error::RateLimited { retry_after: wait }),
                    LimitPolicy::Wait => tokio::time::sleep(wait).await,
                },
            }
        }
    }

    pub async fn penalize(&self, penalty: Duration) {
        let path = self.path.clone();
        let now_ms = self.clock.now().timestamp_millis();
        let penalty_ms = i64::try_from(penalty.as_millis()).unwrap_or(i64::MAX);
        let until_ms = now_ms.saturating_add(penalty_ms);
        if let Err(err) =
            tokio::task::spawn_blocking(move || shared_penalize(&path, until_ms)).await
        {
            tracing::warn!(%err, "shared limiter penalty task failed");
        }
    }
}

fn lock_shared_file(path: &Path) -> Result<File> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent)
            .map_err(|err| Error::Storage(format!("create shared quota dir: {err}")))?;
    }
    let mut lock_path = path.as_os_str().to_os_string();
    lock_path.push(".lock");
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&lock_path)
        .map_err(|err| Error::Storage(format!("open shared quota lock: {err}")))?;
    file.lock()
        .map_err(|err| Error::Storage(format!("lock shared quota file: {err}")))?;
    Ok(file)
}

fn read_shared_state(path: &Path) -> PersistedWindowState {
    match std::fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes).unwrap_or_default(),
        Err(_) => PersistedWindowState::default(),
    }
}

fn write_shared_state(path: &Path, state: &PersistedWindowState) -> Result<()> {
    let bytes = serde_json::to_vec(state)
        .map_err(|err| Error::Storage(format!("serialize shared quota: {err}")))?;
    let mut tmp_path = path.as_os_str().to_os_string();
    tmp_path.push(format!(".tmp.{}", std::process::id()));
    let tmp = PathBuf::from(tmp_path);
    let mut file = OpenOptions::new()
        .create(true)
        .truncate(true)
        .write(true)
        .open(&tmp)
        .map_err(|err| Error::Storage(format!("open shared quota temp file: {err}")))?;
    file.write_all(&bytes)
        .map_err(|err| Error::Storage(format!("write shared quota temp file: {err}")))?;
    file.sync_all()
        .map_err(|err| Error::Storage(format!("sync shared quota temp file: {err}")))?;
    drop(file);
    std::fs::rename(&tmp, path)
        .map_err(|err| Error::Storage(format!("replace shared quota file: {err}")))
}

fn shared_try_acquire(
    path: &Path,
    limit: WindowLimit,
    now_ms: i64,
) -> Result<std::result::Result<(), Duration>> {
    let _lock = lock_shared_file(path)?;
    let mut state = read_shared_state(path);
    let window_ms = i64::try_from(limit.window.as_millis()).unwrap_or(i64::MAX);
    if let Some(until_ms) = state.blocked_until_ms {
        if now_ms < until_ms {
            let wait_ms = u64::try_from(until_ms - now_ms).unwrap_or(1).max(1);
            return Ok(Err(Duration::from_millis(wait_ms)));
        }
        state.blocked_until_ms = None;
    }
    state.max_window_ms = state.max_window_ms.max(window_ms);
    let retention_ms = state.max_window_ms;
    state.sent_ms.retain(|&ts| {
        now_ms.saturating_sub(ts) < retention_ms && ts <= now_ms.saturating_add(60_000)
    });
    state.sent_ms.sort_unstable();
    let active_start = state
        .sent_ms
        .partition_point(|&ts| now_ms.saturating_sub(ts) >= window_ms);
    let active = &state.sent_ms[active_start..];
    if active.len() < limit.max_requests as usize {
        state.sent_ms.push(now_ms);
        write_shared_state(path, &state)?;
        return Ok(Ok(()));
    }
    let oldest = active[0];
    let wait_ms = u64::try_from(oldest.saturating_add(window_ms).saturating_sub(now_ms))
        .unwrap_or(1)
        .max(1);
    Ok(Err(Duration::from_millis(wait_ms)))
}

fn shared_penalize(path: &Path, until_ms: i64) {
    let Ok(_lock) = lock_shared_file(path) else {
        return;
    };
    let mut state = read_shared_state(path);
    state.blocked_until_ms = Some(state.blocked_until_ms.map_or(until_ms, |u| u.max(until_ms)));
    let _ = write_shared_state(path, &state);
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{DateTime, TimeZone, Utc};

    #[derive(Debug)]
    struct TestClock(Mutex<DateTime<Utc>>);

    impl TestClock {
        fn new(at: DateTime<Utc>) -> Self {
            Self(Mutex::new(at))
        }

        fn advance(&self, delta: chrono::Duration) {
            *self.0.lock().unwrap() += delta;
        }
    }

    impl Clock for TestClock {
        fn now(&self) -> DateTime<Utc> {
            *self.0.lock().unwrap()
        }
    }

    #[tokio::test(start_paused = true)]
    async fn enforces_window_and_penalty() {
        let limiter = SlidingWindowLimiter::new(WindowLimit::SKINPORT).unwrap();
        for _ in 0..8 {
            limiter.try_acquire().unwrap();
        }
        assert_eq!(limiter.try_acquire(), Err(Duration::from_secs(300)));
        tokio::time::advance(Duration::from_secs(100)).await;
        assert_eq!(limiter.try_acquire(), Err(Duration::from_secs(200)));
        tokio::time::advance(Duration::from_secs(200)).await;
        limiter.try_acquire().unwrap();

        limiter.penalize(Duration::from_secs(42));
        assert_eq!(limiter.try_acquire(), Err(Duration::from_secs(42)));

        let start = Instant::now();
        limiter.acquire(LimitPolicy::Wait).await.unwrap();
        assert!(start.elapsed() >= Duration::from_secs(42));
        assert!(SlidingWindowLimiter::new(WindowLimit {
            max_requests: 0,
            window: Duration::from_secs(1)
        })
        .is_err());
    }

    #[tokio::test]
    async fn shared_window_limiter_enforces_combined_budget_across_instances() {
        let dir = tempfile::tempdir().unwrap();
        let quota_path = dir.path().join("events.db.skinport-quota.json");
        let clock = Arc::new(TestClock::new(
            Utc.with_ymd_and_hms(2026, 11, 29, 12, 0, 0).unwrap(),
        ));
        let limit = WindowLimit {
            max_requests: 6,
            window: Duration::from_secs(330),
        };
        let cs2 = SharedWindowLimiter::new(quota_path.clone(), limit, clock.clone()).unwrap();
        let rust = SharedWindowLimiter::new(quota_path, limit, clock.clone()).unwrap();

        for _ in 0..3 {
            cs2.try_acquire().await.unwrap().unwrap();
            rust.try_acquire().await.unwrap().unwrap();
        }
        assert_eq!(
            cs2.try_acquire().await.unwrap(),
            Err(Duration::from_secs(330))
        );
        assert_eq!(
            rust.try_acquire().await.unwrap(),
            Err(Duration::from_secs(330))
        );

        clock.advance(chrono::Duration::seconds(330));
        rust.try_acquire().await.unwrap().unwrap();

        cs2.penalize(Duration::from_secs(45)).await;
        assert_eq!(
            rust.try_acquire().await.unwrap(),
            Err(Duration::from_secs(45))
        );
    }

    #[tokio::test]
    async fn shared_window_limiter_preserves_history_for_longer_window_peers() {
        let dir = tempfile::tempdir().unwrap();
        let quota_path = dir.path().join("events.db.skinport-quota.json");
        let clock = Arc::new(TestClock::new(
            Utc.with_ymd_and_hms(2026, 11, 29, 12, 0, 0).unwrap(),
        ));
        let long = SharedWindowLimiter::new(
            quota_path.clone(),
            WindowLimit {
                max_requests: 2,
                window: Duration::from_secs(330),
            },
            clock.clone(),
        )
        .unwrap();
        let short = SharedWindowLimiter::new(
            quota_path,
            WindowLimit {
                max_requests: 2,
                window: Duration::from_secs(60),
            },
            clock.clone(),
        )
        .unwrap();

        long.try_acquire().await.unwrap().unwrap();
        clock.advance(chrono::Duration::seconds(100));
        // Short-window caller sees 0 active entries in its 60s window and acquires,
        // without erasing the 100s-old timestamp the 330s-window caller still needs.
        short.try_acquire().await.unwrap().unwrap();
        assert_eq!(
            long.try_acquire().await.unwrap(),
            Err(Duration::from_secs(230))
        );
    }
}
