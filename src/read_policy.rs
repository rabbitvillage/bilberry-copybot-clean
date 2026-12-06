//! Pacing applies only to unauthenticated reads, never to order submissions.
use polymarket_client_sdk_v2::types::DateTime;
use serde::Serialize;
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

pub fn unix_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock before epoch")
        .as_secs() as i64
}

#[derive(Clone, Debug, Serialize)]
pub struct ReadError {
    pub endpoint: &'static str,
    pub kind: &'static str,
    pub received_at: i64,
    pub request_ms: u64,
    pub http_status: Option<u16>,
    pub retry_after_ms: Option<u64>,
    pub consecutive_failures: u32,
    pub detail: Value,
}
impl std::fmt::Display for ReadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{}",
            serde_json::to_string(self).expect("read error serializable")
        )
    }
}
impl std::error::Error for ReadError {}
impl ReadError {
    pub fn with_timing(mut self, received_at: i64, request_ms: u64) -> Self {
        self.received_at = received_at;
        self.request_ms = request_ms;
        self
    }
    pub fn new(endpoint: &'static str, kind: &'static str, detail: Value) -> Self {
        Self {
            endpoint,
            kind,
            received_at: unix_now(),
            request_ms: 0,
            http_status: None,
            retry_after_ms: None,
            consecutive_failures: 0,
            detail,
        }
    }
}

/// Support both standard forms. A server delay is a minimum, not capped by our backoff.
pub fn retry_after(value: Option<&str>, received_at: i64) -> Option<Duration> {
    let value = value?.trim();
    if let Ok(seconds) = value.parse::<u64>() {
        return Some(Duration::from_secs(seconds));
    }
    let date = DateTime::parse_from_rfc2822(value).ok()?.timestamp();
    Some(Duration::from_secs(
        date.saturating_sub(received_at).max(0) as u64
    ))
}
pub fn fallback_delay(failures: u32, jitter: u64) -> Duration {
    let base = (3000_u64.saturating_mul(1_u64 << failures.saturating_sub(1).min(5))).min(60_000);
    Duration::from_millis((base + jitter % (base / 4 + 1)).min(60_000))
}
#[derive(Default)]
pub struct ReadPacing {
    failures: BTreeMap<&'static str, u32>,
    hosts: BTreeMap<&'static str, Option<Instant>>,
}
impl ReadPacing {
    pub fn remaining(&self, host: &'static str, now: Instant) -> Option<Duration> {
        match self.hosts.get(host) {
            Some(Some(deadline)) => deadline
                .checked_duration_since(now)
                .filter(|d| !d.is_zero()),
            Some(None) => Some(Duration::MAX),
            None => None,
        }
    }
    pub fn failed(
        &mut self,
        endpoint: &'static str,
        host: &'static str,
        now: Instant,
        server_delay: Option<Duration>,
        jitter: u64,
    ) -> (u32, Duration) {
        let count = self.failures.entry(endpoint).or_default();
        *count = count.saturating_add(1);
        let delay = server_delay.unwrap_or_else(|| fallback_delay(*count, jitter));
        // An unrepresentable date must never wrap into an immediate retry.
        let deadline = now.checked_add(delay);
        self.hosts
            .entry(host)
            .and_modify(|old| {
                *old = match (*old, deadline) {
                    (Some(a), Some(b)) => Some(a.max(b)),
                    _ => None,
                }
            })
            .or_insert(deadline);
        (*count, delay)
    }
    pub fn succeeded(&mut self, endpoint: &'static str) -> u32 {
        self.failures.remove(endpoint).unwrap_or(0)
    }
}

pub fn log_error(event: &str, error: &anyhow::Error, context: Value) {
    // Request URLs, wallet query strings, response bodies and credentials are never logged.
    if error
        .downcast_ref::<ReadError>()
        .is_some_and(|e| e.kind == "cooldown")
    {
        return;
    }
    eprintln!(
        "{}",
        json!({"event":event,"at":unix_now(),"error":error.downcast_ref::<ReadError>()
        .map(|e|json!(e)).unwrap_or_else(||json!({"kind":"validation"})),"reason":format!("{error:#}"),"context":context})
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn server_delay_and_http_date_are_honored_without_sixty_second_cap() {
        assert_eq!(retry_after(Some("180"), 1), Some(Duration::from_secs(180)));
        assert_eq!(
            retry_after(Some("Wed, 21 Oct 2015 07:28:00 GMT"), 1445412470),
            Some(Duration::from_secs(10))
        );
        assert_eq!(
            retry_after(Some("Wed, 21 Oct 2015 07:28:00 GMT"), 1445412500),
            Some(Duration::ZERO)
        );
        assert_eq!(retry_after(Some("nonsense"), 1), None);
        assert_eq!(retry_after(Some("-4"), 1), None);
    }
    #[test]
    fn repeated_failures_back_off_and_success_resets_only_that_endpoint() {
        let mut p = ReadPacing::default();
        let now = Instant::now();
        assert_eq!(
            p.failed("activity", "data", now, None, 0).1,
            Duration::from_secs(3)
        );
        p.succeeded("status");
        assert_eq!(
            p.failed("activity", "data", now, None, 0).1,
            Duration::from_secs(6)
        );
        assert_eq!(p.succeeded("activity"), 2);
        assert_eq!(
            p.failed("activity", "data", now, None, 0).1,
            Duration::from_secs(3)
        );
        assert_eq!(fallback_delay(100, 99), Duration::from_secs(60));
        assert!(fallback_delay(2, 2000) >= Duration::from_secs(6));
    }
    #[test]
    fn cooldown_blocks_the_shared_host_but_leaves_other_hosts_available() {
        let mut p = ReadPacing::default();
        let now = Instant::now();
        p.failed("activity", "data", now, Some(Duration::from_secs(180)), 0);
        assert_eq!(
            p.remaining("data", now + Duration::from_secs(5)),
            Some(Duration::from_secs(175))
        );
        assert_eq!(p.remaining("clob", now), None);
        assert_eq!(p.remaining("data", now + Duration::from_secs(180)), None);
        // Concurrent shorter errors cannot shorten the existing server instruction.
        p.failed("status", "data", now, Some(Duration::from_secs(2)), 0);
        assert_eq!(p.remaining("data", now), Some(Duration::from_secs(180)));
        p.failed("activity", "data", now, Some(Duration::MAX), 0);
        assert_eq!(p.remaining("data", now), Some(Duration::MAX));
    }
}
