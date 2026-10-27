//! Diagnostics: what this process is, what it can reach, and what it refuses.
//!
//! The distinction this module keeps: a *configured* value is not a *reachable*
//! one. The server never calls the provider to answer `/api/diagnostics`, so it
//! reports the route it was started with and says plainly that reachability is
//! unverified. A green "provider healthy" badge produced without a request would
//! be a lie, and an honest "unverified" is more useful than a comfortable one.

use std::time::Instant;

use serde::Serialize;

/// Build identity, resolved at compile time.
pub const BUILD_VERSION: &str = env!("CARGO_PKG_VERSION");

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct BuildIdentity {
    pub service: &'static str,
    pub version: &'static str,
    pub profile: String,
    /// The target triple this binary was compiled for.
    pub target: String,
    pub debug_assertions: bool,
    /// The commit the binary was built from, when the build set it.
    pub commit: Option<String>,
}

pub fn build_identity(profile: &str) -> BuildIdentity {
    BuildIdentity {
        service: "zion-server",
        version: BUILD_VERSION,
        profile: if profile.trim().is_empty() {
            "default".to_string()
        } else {
            profile.to_string()
        },
        target: target_triple(),
        debug_assertions: cfg!(debug_assertions),
        commit: std::env::var("ZION_BUILD_COMMIT")
            .ok()
            .filter(|value| !value.trim().is_empty()),
    }
}

/// The compile target, from the build environment.
///
/// `std::env::consts::TARGET` does not exist; `ARCH` and `OS` do, and the build
/// script's `TARGET` is the full triple when it is exported. Falling back to
/// `ARCH-OS` keeps the field truthful rather than empty.
fn target_triple() -> String {
    match option_env!("TARGET") {
        Some(target) if !target.trim().is_empty() => target.to_string(),
        _ => format!("{}-{}", std::env::consts::ARCH, std::env::consts::OS),
    }
}

/// Whether a feature is on, off, or on but unusable.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct FeatureFlag {
    pub name: &'static str,
    pub state: &'static str,
    pub detail: String,
}

impl FeatureFlag {
    pub fn on(name: &'static str, detail: impl Into<String>) -> Self {
        Self {
            name,
            state: "on",
            detail: detail.into(),
        }
    }
    pub fn off(name: &'static str, detail: impl Into<String>) -> Self {
        Self {
            name,
            state: "off",
            detail: detail.into(),
        }
    }
    pub fn degraded(name: &'static str, detail: impl Into<String>) -> Self {
        Self {
            name,
            state: "degraded",
            detail: detail.into(),
        }
    }
}

/// A resource ceiling the process enforces.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct Limit {
    pub name: &'static str,
    pub value: u64,
    pub unit: &'static str,
    pub detail: &'static str,
}

/// A recent event, from the in-process ring.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct Event {
    pub seq: u64,
    pub at_s: u64,
    pub kind: String,
    pub detail: String,
}

/// Process uptime and request counters.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct Runtime {
    pub uptime_s: u64,
    pub requests_served: u64,
    pub turns_completed: u64,
    pub turns_failed: u64,
    pub pid: u32,
}

/// Counters the process keeps.
///
/// Deliberately not atomic-per-field with a lock: a diagnostics read must never
/// block a turn, so the counters are a plain mutex held for the length of a
/// `fetch_add`.
#[derive(Debug)]
pub struct Counters {
    started: Instant,
    requests: std::sync::atomic::AtomicU64,
    turns_ok: std::sync::atomic::AtomicU64,
    turns_failed: std::sync::atomic::AtomicU64,
}

impl Default for Counters {
    fn default() -> Self {
        Self::new()
    }
}

impl Counters {
    pub fn new() -> Self {
        Self {
            started: Instant::now(),
            requests: std::sync::atomic::AtomicU64::new(0),
            turns_ok: std::sync::atomic::AtomicU64::new(0),
            turns_failed: std::sync::atomic::AtomicU64::new(0),
        }
    }

    pub fn request(&self) {
        self.requests
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }

    pub fn turn(&self, ok: bool) {
        let counter = if ok {
            &self.turns_ok
        } else {
            &self.turns_failed
        };
        counter.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }

    pub fn snapshot(&self) -> Runtime {
        Runtime {
            uptime_s: self.started.elapsed().as_secs(),
            requests_served: self.requests.load(std::sync::atomic::Ordering::Relaxed),
            turns_completed: self.turns_ok.load(std::sync::atomic::Ordering::Relaxed),
            turns_failed: self.turns_failed.load(std::sync::atomic::Ordering::Relaxed),
            pid: std::process::id(),
        }
    }
}

/// A bounded ring of recent events for the diagnostics pane.
#[derive(Debug)]
pub struct EventLog {
    inner: std::sync::Mutex<EventLogInner>,
}

#[derive(Debug)]
struct EventLogInner {
    next_seq: u64,
    events: std::collections::VecDeque<Event>,
}

/// Events retained.
pub const MAX_EVENTS: usize = 200;

impl Default for EventLog {
    fn default() -> Self {
        Self::new()
    }
}

impl EventLog {
    pub fn new() -> Self {
        Self {
            inner: std::sync::Mutex::new(EventLogInner {
                next_seq: 1,
                events: std::collections::VecDeque::new(),
            }),
        }
    }

    pub fn push(&self, kind: impl Into<String>, detail: impl Into<String>) {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let seq = inner.next_seq;
        inner.next_seq = inner.next_seq.saturating_add(1);
        if inner.events.len() >= MAX_EVENTS {
            inner.events.pop_front();
        }
        inner.events.push_back(Event {
            seq,
            at_s: crate::sessions::now_s(),
            kind: kind.into(),
            detail: crate::redact::preview(&detail.into(), 300),
        });
    }

    pub fn recent(&self, limit: usize) -> Vec<Event> {
        let inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let start = inner.events.len().saturating_sub(limit);
        inner.events.iter().skip(start).cloned().collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn build_identity_reports_a_target_and_version() {
        let identity = build_identity("venix");
        assert_eq!(identity.service, "zion-server");
        assert_eq!(identity.profile, "venix");
        assert!(!identity.version.trim().is_empty());
        assert!(identity.target.contains('-'), "{}", identity.target);
        assert_eq!(build_identity("  ").profile, "default");
    }

    #[test]
    fn counters_count() {
        let counters = Counters::new();
        counters.request();
        counters.request();
        counters.turn(true);
        counters.turn(false);
        let snapshot = counters.snapshot();
        assert_eq!(snapshot.requests_served, 2);
        assert_eq!(snapshot.turns_completed, 1);
        assert_eq!(snapshot.turns_failed, 1);
        assert_eq!(snapshot.pid, std::process::id());
    }

    #[test]
    fn the_event_log_is_bounded_and_ordered() {
        let log = EventLog::new();
        for index in 0..(MAX_EVENTS + 10) {
            log.push("test", format!("event {index}"));
        }
        let recent = log.recent(5);
        assert_eq!(recent.len(), 5);
        assert_eq!(recent.last().unwrap().detail, "event 209");
        assert!(recent.windows(2).all(|pair| pair[0].seq < pair[1].seq));
        assert_eq!(log.recent(MAX_EVENTS + 100).len(), MAX_EVENTS);
    }

    #[test]
    fn event_details_are_redacted_and_clipped() {
        let log = EventLog::new();
        log.push("auth", "presented Bearer abcdef123456");
        let events = log.recent(1);
        assert!(
            !events[0].detail.contains("abcdef123456"),
            "{:?}",
            events[0]
        );
    }
}
