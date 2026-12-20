//! Aggregated attack metrics (Go `vegeta.Metrics`).
//!
//! Latencies are stored in the histogram in nanoseconds.

use crate::target::AttackResult;
use hdrhistogram::Histogram;
use std::collections::{BTreeMap, BTreeSet};
use std::time::{Duration, SystemTime};

/// Distinct error strings kept in [`Metrics::errors`].
const MAX_ERRORS: usize = 1000;

/// Latency summary (Go `vegeta.LatencyMetrics`) of the hits that were sent
/// ([`AttackResult::was_sent`]); all zero when none was.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Latencies {
    pub total: Duration,
    pub mean: Duration,
    pub p50: Duration,
    pub p90: Duration,
    pub p95: Duration,
    pub p99: Duration,
    /// 99.9th percentile: the slowest 1 in 1000.
    pub p999: Duration,
    pub max: Duration,
    pub min: Duration,
}

/// Aggregated results of an attack. Call [`Metrics::add`] per result, then
/// [`Metrics::close`] once to finalize derived fields.
#[derive(Debug, Clone)]
pub struct Metrics {
    pub requests: u64,
    /// Requests per second issued over the attack window.
    pub rate: f64,
    /// Successful requests per second over the window including final latency.
    pub throughput: f64,
    /// Fraction of requests counted as successes: by default those with no
    /// error and a 2xx/3xx code (see [`Metrics::add_with_success`]).
    pub success: f64,
    pub latencies: Latencies,
    pub status_codes: BTreeMap<u16, u64>,
    /// Distinct error strings, sorted: the first 1000 seen.
    pub errors: Vec<String>,
    pub bytes_in: u64,
    pub bytes_out: u64,
    pub earliest: Option<SystemTime>,
    pub latest: Option<SystemTime>,
    pub end: Option<SystemTime>,
    successes: u64,
    latency_total: Duration,
    lat_min: Option<Duration>,
    lat_max: Duration,
    hist: Histogram<u64>,
    error_set: BTreeSet<String>,
}

impl Default for Metrics {
    fn default() -> Self {
        Self::new()
    }
}

impl Metrics {
    pub fn new() -> Self {
        Self {
            requests: 0,
            rate: 0.0,
            throughput: 0.0,
            success: 0.0,
            latencies: Latencies::default(),
            status_codes: BTreeMap::new(),
            errors: Vec::new(),
            bytes_in: 0,
            bytes_out: 0,
            earliest: None,
            latest: None,
            end: None,
            successes: 0,
            latency_total: Duration::ZERO,
            lat_min: None,
            lat_max: Duration::ZERO,
            // From 1ns, 3 significant digits, growing to fit as `record`s
            // arrive. The sum of no histograms is hdrhistogram's one
            // infallible constructor.
            hist: std::iter::empty().sum(),
            error_set: BTreeSet::new(),
        }
    }

    /// Record one result, counting it a success when it has no error and a
    /// 2xx/3xx code.
    pub fn add(&mut self, r: &AttackResult) {
        self.add_with_success(r, r.error.is_none() && (200..400).contains(&r.code));
    }

    /// Record one result with the caller's own verdict on whether it
    /// succeeded, for callers whose notion of success is not 2xx/3xx (an
    /// allowed 404, say). The status code is still recorded as received.
    pub fn add_with_success(&mut self, r: &AttackResult, success: bool) {
        self.requests += 1;
        self.bytes_in += r.bytes_in;
        self.bytes_out += r.bytes_out;
        *self.status_codes.entry(r.code).or_insert(0) += 1;

        // A hit that was never sent is a request, not a latency sample.
        if r.was_sent() {
            let nanos = u64::try_from(r.latency.as_nanos()).unwrap_or(u64::MAX);
            if self.hist.record(nanos.max(1)).is_err() {
                self.hist.saturating_record(nanos.max(1));
            }
            self.latency_total += r.latency;
            if self.lat_min.is_none_or(|m| r.latency < m) {
                self.lat_min = Some(r.latency);
            }
            if r.latency > self.lat_max {
                self.lat_max = r.latency;
            }
        }

        if self.earliest.is_none_or(|e| r.timestamp < e) {
            self.earliest = Some(r.timestamp);
        }
        if self.latest.is_none_or(|l| r.timestamp > l) {
            self.latest = Some(r.timestamp);
        }
        let done = r.timestamp + r.latency;
        if self.end.is_none_or(|e| done > e) {
            self.end = Some(done);
        }

        if success {
            self.successes += 1;
        }
        if let Some(e) = &r.error {
            if !e.is_empty() && self.error_set.len() < MAX_ERRORS {
                self.error_set.insert(e.clone());
            }
        }
    }

    /// Finalize derived fields. Idempotent.
    pub fn close(&mut self) {
        self.errors = self.error_set.iter().cloned().collect();
        if self.requests == 0 {
            return;
        }
        let n = self.requests as f64;
        self.success = self.successes as f64 / n;

        // The histogram answers with a bucket's upper edge, which can sit just
        // above the slowest real request; no percentile exceeds the max.
        let q = |p: f64| Duration::from_nanos(self.hist.value_at_quantile(p)).min(self.lat_max);
        self.latencies = Latencies {
            total: self.latency_total,
            // Over the hits that were sent; zero when none was.
            mean: self
                .latency_total
                .checked_div(u32::try_from(self.hist.len()).unwrap_or(u32::MAX))
                .unwrap_or_default(),
            p50: q(0.50),
            p90: q(0.90),
            p95: q(0.95),
            p99: q(0.99),
            p999: q(0.999),
            max: self.lat_max,
            min: self.lat_min.unwrap_or_default(),
        };

        // Vegeta semantics: rate over [earliest, latest], throughput over [earliest, end].
        // A zero span leaves rate = requests and throughput = successes.
        self.rate = self.requests as f64;
        self.throughput = self.successes as f64;
        let (Some(first), Some(last), Some(end)) = (self.earliest, self.latest, self.end) else {
            return;
        };
        let issue = last.duration_since(first).unwrap_or_default().as_secs_f64();
        let total = end.duration_since(first).unwrap_or_default().as_secs_f64();
        if issue > 0.0 {
            self.rate = self.requests as f64 / issue;
        }
        if total > 0.0 {
            self.throughput = self.successes as f64 / total;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::target::AttackResult;
    use std::time::{Duration, SystemTime};

    #[test]
    fn add_with_success_takes_the_callers_verdict() {
        let ok = results().remove(0); // 200, no error
        let mut m = Metrics::new();
        // Two 404s the caller accepted, a 200 it rejected, and a 404 under
        // the default rule (2xx/3xx only). The default rule alone would count
        // one success of four.
        m.add_with_success(&AttackResult { code: 404, ..ok.clone() }, true);
        m.add_with_success(&AttackResult { code: 404, ..ok.clone() }, true);
        m.add_with_success(&ok, false);
        m.add(&AttackResult { code: 404, ..ok.clone() });
        m.close();

        assert_eq!(m.requests, 4);
        assert_eq!(m.success, 0.5);
        // The codes are recorded as the server sent them.
        assert_eq!(m.status_codes[&404], 3);
        assert_eq!(m.status_codes[&200], 1);
    }

    fn results() -> Vec<AttackResult> {
        let base = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000);
        (0..100u64)
            .map(|i| {
                let ok = i < 90;
                AttackResult {
                    attack: "t".into(),
                    seq: i,
                    code: if ok { 200 } else { 0 },
                    timestamp: base + Duration::from_millis(i * 10),
                    latency: Duration::from_millis(1 + i % 10),
                    bytes_in: 5,
                    bytes_out: 2,
                    error: if ok { None } else { Some("boom".into()) },
                    method: "GET".into(),
                    url: "http://x".into(),
                    body: vec![],
                }
            })
            .collect()
    }

    fn closed() -> Metrics {
        let mut m = Metrics::default();
        for r in results() {
            m.add(&r);
        }
        m.close();
        m
    }

    #[test]
    fn metrics_success_and_percentiles() {
        let m = closed();
        assert_eq!(m.requests, 100);
        assert!((m.success - 0.9).abs() < 1e-9);
        assert!(m.latencies.p50 > Duration::ZERO);
        assert_eq!(m.status_codes[&200], 90);
        assert_eq!(m.errors.len(), 1);
        assert_eq!(m.bytes_in, 500);
        assert_eq!(m.bytes_out, 200);
    }

    #[test]
    fn p999_sits_between_p99_and_max() {
        let base = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000);
        let mut m = Metrics::default();
        // 1..=1000ms: p99 is ~990ms and p99.9 ~999ms.
        for i in 1..=1000u64 {
            m.add(&AttackResult {
                attack: "t".into(),
                seq: i,
                code: 200,
                timestamp: base + Duration::from_millis(i),
                latency: Duration::from_millis(i),
                bytes_in: 0,
                bytes_out: 0,
                error: None,
                method: "GET".into(),
                url: "http://x".into(),
                body: vec![],
            });
        }
        m.close();
        let ms = |d: Duration| d.as_secs_f64() * 1e3;
        assert!((ms(m.latencies.p99) - 990.0).abs() < 1.0, "p99 {:?}", m.latencies.p99);
        assert!((ms(m.latencies.p999) - 999.0).abs() < 1.0, "p99.9 {:?}", m.latencies.p999);
        assert!(m.latencies.p999 <= m.latencies.max);
    }

    #[test]
    fn percentiles_never_exceed_max() {
        // The histogram reports a bucket's upper edge (3 significant digits),
        // so a raw quantile can land just above the slowest real request.
        let mut m = Metrics::default();
        let base = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000);
        for (i, us) in [100u64, 783].into_iter().enumerate() {
            m.add(&AttackResult {
                attack: "t".into(),
                seq: i as u64,
                code: 200,
                timestamp: base,
                latency: Duration::from_micros(us),
                bytes_in: 0,
                bytes_out: 0,
                error: None,
                method: "GET".into(),
                url: "http://x".into(),
                body: vec![],
            });
        }
        m.close();
        let l = m.latencies;
        assert_eq!(l.max, Duration::from_micros(783));
        for (name, p) in [("p90", l.p90), ("p95", l.p95), ("p99", l.p99), ("p99.9", l.p999)] {
            assert!(p <= l.max, "{name} {p:?} > max {:?}", l.max);
        }
    }

    /// A hit that was never sent: no response and no measured latency.
    fn unsent() -> AttackResult {
        AttackResult {
            code: 0,
            latency: Duration::ZERO,
            error: Some("build error: no target".into()),
            ..results().remove(0)
        }
    }

    #[test]
    fn unsent_hits_stay_out_of_the_latency_statistics() {
        // 100 sent hits (ten of them transport failures, which keep their
        // measured latency) and 300 that never left: enough zeros to drag
        // every percentile, the min and the mean to 0 if they were counted.
        let alone = closed();
        let mut mixed = Metrics::new();
        for r in results() {
            mixed.add(&r);
        }
        for _ in 0..300 {
            mixed.add(&unsent());
        }
        mixed.close();

        assert_eq!(mixed.latencies, alone.latencies);
        assert_eq!(mixed.latencies.min, Duration::from_millis(1));
        // Still requests, failures, errors and "no response" statuses.
        assert_eq!(mixed.requests, 400);
        assert_eq!(mixed.status_codes[&0], 310);
        assert!((mixed.success - 90.0 / 400.0).abs() < 1e-9);
        assert_eq!(mixed.errors, ["boom", "build error: no target"]);
    }

    #[test]
    fn a_run_that_sent_nothing_has_zero_latencies() {
        let mut m = Metrics::new();
        for _ in 0..5 {
            m.add(&unsent());
        }
        m.close();
        assert_eq!(m.requests, 5);
        assert_eq!(m.success, 0.0);
        assert_eq!(m.latencies, Latencies::default());
    }

    #[test]
    fn distinct_errors_are_capped() {
        let ok = results().remove(0);
        let mut m = Metrics::new();
        for i in 0..MAX_ERRORS + 10 {
            m.add(&AttackResult { error: Some(format!("e{i:05}")), ..ok.clone() });
        }
        m.close();
        assert_eq!(m.errors.len(), MAX_ERRORS);
        assert_eq!(m.errors[0], "e00000");
        assert_eq!(m.requests, MAX_ERRORS as u64 + 10);
    }

    #[test]
    fn throughput_counts_only_success() {
        let m = closed();
        // latest ts = 990ms, its latency = 10ms => end 1.0s; span 1s; 90 successes.
        assert!((m.throughput - 90.0).abs() < 0.5, "got {}", m.throughput);
        // vegeta: rate = requests / (latest - earliest) = 100 / 0.99s.
        assert!((m.rate - 100.0 / 0.99).abs() < 1e-6, "got {}", m.rate);
    }
}
