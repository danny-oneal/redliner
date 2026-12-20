//! Request target and per-request result records.

use std::time::{Duration, SystemTime};

/// A single HTTP request to issue (Go `vegeta.Target`).
#[derive(Debug, Clone, Default)]
pub struct Target {
    pub method: http::Method,
    pub url: String,
    pub body: Vec<u8>,
    pub header: http::HeaderMap,
}

/// The outcome of one request (Go `vegeta.Result`).
#[derive(Debug, Clone)]
pub struct AttackResult {
    pub attack: String,
    pub seq: u64,
    pub code: u16,
    pub timestamp: SystemTime,
    pub latency: Duration,
    pub bytes_in: u64,
    pub bytes_out: u64,
    pub error: Option<String>,
    pub method: String,
    pub url: String,
    /// Raw response body; empty on a transport/target failure.
    pub body: Vec<u8>,
}

impl AttackResult {
    /// Whether the request went out. A hit whose request could not be built,
    /// or whose worker panicked, never did: it has no response (`code` 0) and
    /// no measured latency (zero). It is a failed request, but not a latency
    /// sample. A sent hit that failed (timeout, refused connection) has a
    /// measured latency, which is never zero.
    pub fn was_sent(&self) -> bool {
        self.code != 0 || !self.latency.is_zero()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn was_sent_needs_a_response_or_a_measured_latency() {
        let unsent = AttackResult {
            attack: "t".into(),
            seq: 0,
            code: 0,
            timestamp: SystemTime::UNIX_EPOCH,
            latency: Duration::ZERO,
            bytes_in: 0,
            bytes_out: 0,
            error: Some("build error".into()),
            method: String::new(),
            url: String::new(),
            body: Vec::new(),
        };
        assert!(!unsent.was_sent());
        // A timeout: no response, but time on the wire.
        assert!(AttackResult { latency: Duration::from_nanos(1), ..unsent.clone() }.was_sent());
        assert!(AttackResult { code: 200, ..unsent }.was_sent());
    }

    #[test]
    fn target_default_is_get() {
        let t = Target::default();
        assert_eq!(t.method, http::Method::GET);
        assert!(t.body.is_empty());
    }
}
