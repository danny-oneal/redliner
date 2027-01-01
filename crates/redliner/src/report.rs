//! Per-run report directory (Go `report.go` + `slo.go` `writeJUnit`).
//!
//! A run leaves `reports/<UTC timestamp>/` (plus a `latest` symlink) with a
//! text summary, latency histogram, overall `metrics.json`, per-operation and
//! per-phase summaries, a `run_manifest.json` audit record, `junit.xml` (when
//! enabled), and a raw `results.jsonl` stream (when `keep_raw`).

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::Serialize;
use volley::{AttackResult, Metrics};

use crate::config::Config;
use crate::replay::ReplaySummary;
use crate::slo::{fmt_dur, SloResult};

/// Latency histogram with log-spaced buckets spanning sub-ms lookups to
/// multi-second responses under distress (Go `newHistogram`).
pub struct LatencyHistogram {
    edges: Vec<Duration>,
    counts: Vec<u64>,
}

impl Default for LatencyHistogram {
    fn default() -> Self {
        Self::new()
    }
}

impl LatencyHistogram {
    pub fn new() -> Self {
        let edges = vec![
            Duration::ZERO,
            Duration::from_micros(500),
            Duration::from_millis(1),
            Duration::from_millis(2),
            Duration::from_millis(5),
            Duration::from_millis(10),
            Duration::from_millis(25),
            Duration::from_millis(50),
            Duration::from_millis(100),
            Duration::from_millis(250),
            Duration::from_millis(500),
            Duration::from_secs(1),
            Duration::from_secs(2),
            Duration::from_secs(5),
        ];
        let counts = vec![0u64; edges.len()];
        Self { edges, counts }
    }

    /// Records a latency into the highest bucket whose edge is `<=` it.
    pub fn add(&mut self, latency: Duration) {
        let mut idx = 0;
        for (i, edge) in self.edges.iter().enumerate() {
            if latency >= *edge {
                idx = i;
            } else {
                break;
            }
        }
        self.counts[idx] += 1;
    }

    pub fn report(&self) -> String {
        let total: u64 = self.counts.iter().sum();
        let mut s = String::new();
        for (i, edge) in self.edges.iter().enumerate() {
            let range = match self.edges.get(i + 1) {
                Some(next) => format!("[{}, {})", fmt_dur(*edge), fmt_dur(*next)),
                None => format!("[{}, +Inf)", fmt_dur(*edge)),
            };
            let c = self.counts[i];
            let pct = if total > 0 {
                c as f64 / total as f64 * 100.0
            } else {
                0.0
            };
            s.push_str(&format!("{range:<24} {c:>8}  {pct:5.1}%\n"));
        }
        s
    }
}

/// Accumulates results across phases: overall metrics, per-operation metrics,
/// per-phase metrics, the latency histogram, and the replayable raw stream
/// (Go `collector`).
pub struct Collector {
    overall: Metrics,
    per_op: BTreeMap<String, Metrics>,
    per_phase: BTreeMap<String, Metrics>,
    hist: LatencyHistogram,
    raw: Option<BufWriter<File>>,
    /// The first failed write to the raw stream, which ends it.
    raw_error: Option<std::io::Error>,
}

impl Collector {
    /// Opens a collector; when `raw_path` is set, every recorded result is
    /// also appended as one JSON line to that file.
    pub fn new(raw_path: Option<&Path>) -> std::io::Result<Self> {
        let raw = match raw_path {
            Some(p) => Some(BufWriter::new(File::create(p).map_err(at(p))?)),
            None => None,
        };
        Ok(Self {
            overall: Metrics::new(),
            per_op: BTreeMap::new(),
            per_phase: BTreeMap::new(),
            hist: LatencyHistogram::new(),
            raw,
            raw_error: None,
        })
    }

    /// Records one result into overall, the histogram, the named operation
    /// (when attributable), the phase, and the raw stream (Go `Add`). `ok` is
    /// the checker's verdict ([`crate::checks::Checker::accepts`]) and decides
    /// what counts as a success in every one of those views.
    pub fn add(&mut self, r: &AttackResult, ok: bool, phase: &str, op: Option<&str>) {
        if let Some(w) = self.raw.as_mut() {
            if let Ok(line) = serde_json::to_string(&RawRecord::from(r, phase)) {
                if let Err(e) = writeln!(w, "{line}") {
                    self.raw = None;
                    self.raw_error = Some(e);
                }
            }
        }
        self.overall.add_with_success(r, ok);
        // A hit that was never sent has no latency to record.
        if r.was_sent() {
            self.hist.add(r.latency);
        }
        if let Some(op) = op {
            if !op.is_empty() {
                self.per_op.entry(op.to_string()).or_default().add_with_success(r, ok);
            }
        }
        self.per_phase.entry(phase.to_string()).or_default().add_with_success(r, ok);
    }

    /// Finishes the metrics and flushes the raw stream.
    ///
    /// # Errors
    ///
    /// The first error writing the raw stream, which is incomplete from that
    /// record on. The metrics are complete either way.
    pub fn close(&mut self) -> std::io::Result<()> {
        self.overall.close();
        for m in self.per_op.values_mut() {
            m.close();
        }
        for m in self.per_phase.values_mut() {
            m.close();
        }
        if let Some(mut w) = self.raw.take() {
            if let Err(e) = w.flush() {
                self.raw_error.get_or_insert(e);
            }
        }
        self.raw_error.take().map_or(Ok(()), Err)
    }

    pub fn overall(&self) -> &Metrics {
        &self.overall
    }

    pub fn per_op(&self) -> &BTreeMap<String, Metrics> {
        &self.per_op
    }
}

/// Creates `base/<UTC timestamp>/` and best-effort refreshes `base/latest`
/// to point at it (Go `makeReportDir`). A symlink failure is swallowed.
/// When another run already took that name, `-1`, `-2`, … is appended.
pub fn make_report_dir(base: &str, start: SystemTime) -> std::io::Result<PathBuf> {
    let secs = start.duration_since(UNIX_EPOCH).unwrap_or_default().as_secs() as i64;
    let (y, mo, d, h, mi, s) = ymd_hms(secs);
    let stamp = format!("{y:04}{mo:02}{d:02}T{h:02}{mi:02}{s:02}Z");
    fs::create_dir_all(base).map_err(at(Path::new(base)))?;
    let mut name = stamp.clone();
    let mut dir = Path::new(base).join(&name);
    let mut n = 0;
    loop {
        match fs::create_dir(&dir) {
            Ok(()) => break,
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                n += 1;
                name = format!("{stamp}-{n}");
                dir = Path::new(base).join(&name);
            }
            Err(e) => return Err(at(&dir)(e)),
        }
    }

    link_latest(Path::new(base), &name);
    Ok(dir)
}

/// Moves the run directory inside `staged`, copied from elsewhere, to `base`
/// and points `latest` at it. A name already taken gets `-1`, `-2`, … as in
/// [`make_report_dir`]. `None` if `staged` holds no run. `staged` is removed,
/// but kept on an error: it may hold the only copy.
pub fn adopt_report_dir(base: &Path, staged: &Path) -> std::io::Result<Option<PathBuf>> {
    let mut run = None;
    for entry in fs::read_dir(staged).map_err(at(staged))? {
        let entry = entry.map_err(at(staged))?;
        if entry.file_type().map_err(at(staged))?.is_dir() {
            run = Some(entry);
        }
    }
    let mut adopted = None;
    if let Some(run) = run {
        let stamp = run.file_name().to_string_lossy().into_owned();
        let mut name = stamp.clone();
        let mut n = 0;
        while base.join(&name).exists() {
            n += 1;
            name = format!("{stamp}-{n}");
        }
        let dir = base.join(&name);
        fs::rename(run.path(), &dir).map_err(at(&dir))?;
        link_latest(base, &name);
        adopted = Some(dir);
    }
    fs::remove_dir_all(staged).map_err(at(staged))?;
    Ok(adopted)
}

/// Points `base/latest` at `name`, best effort.
fn link_latest(base: &Path, name: &str) {
    let link = base.join("latest");
    let _ = fs::remove_file(&link);
    #[cfg(unix)]
    {
        let _ = std::os::unix::fs::symlink(name, &link);
    }
}

/// Writes the text/histogram/metrics/per-op/per-phase/manifest files
/// (Go `writeReports`). `per_phase.json` only when more than one phase ran.
pub fn write_reports(dir: &Path, c: &Collector, manifest: &RunManifest) -> std::io::Result<()> {
    let text = dir.join("text.txt");
    fs::write(&text, text_summary(&c.overall)).map_err(at(&text))?;
    let hist = dir.join("histogram.txt");
    fs::write(&hist, c.hist.report()).map_err(at(&hist))?;
    write_json(&dir.join("metrics.json"), &MetricsJson::from(&c.overall))?;
    if !c.per_op.is_empty() {
        write_json(&dir.join("per_operation.json"), &summarize(&c.per_op))?;
    }
    if c.per_phase.len() > 1 {
        write_json(&dir.join("per_phase.json"), &summarize(&c.per_phase))?;
    }
    write_json(&dir.join("run_manifest.json"), manifest)
}

/// Writes just the manifest — used before the attack so an aborted run still
/// leaves an audit trail; `write_reports` overwrites it with the finalized one.
pub fn write_manifest(dir: &Path, manifest: &RunManifest) -> std::io::Result<()> {
    write_json(&dir.join("run_manifest.json"), manifest)
}

/// Writes SLO verdicts as a JUnit `<testsuite>` for CI ingestion
/// (Go `writeJUnit`).
pub fn write_junit(path: &Path, slos: &[SloResult], elapsed: Duration) -> std::io::Result<()> {
    let cases: Vec<JunitCase> = slos
        .iter()
        .map(|r| JunitCase {
            name: r.name.clone(),
            failure: (!r.passed)
                .then(|| format!("{}: target {}, observed {}", r.name, r.target, r.observed)),
        })
        .collect();
    write_junit_suite(path, "redliner.slos", &cases, elapsed).map_err(at(path))
}

/// One JUnit `<testcase>`; `failure` is the message of a failed one.
#[derive(Debug, Clone, PartialEq)]
pub struct JunitCase {
    pub name: String,
    pub failure: Option<String>,
}

/// Writes `cases` as one JUnit `<testsuite>` named `suite`.
pub fn write_junit_suite(
    path: &Path,
    suite: &str,
    cases: &[JunitCase],
    elapsed: Duration,
) -> std::io::Result<()> {
    let failures = cases.iter().filter(|c| c.failure.is_some()).count();
    let mut xml = String::from("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n");
    xml.push_str(&format!(
        "<testsuite name=\"{}\" tests=\"{}\" failures=\"{}\" time=\"{:.3}\">\n",
        esc(suite),
        cases.len(),
        failures,
        elapsed.as_secs_f64()
    ));
    for c in cases {
        match &c.failure {
            None => xml.push_str(&format!(
                "  <testcase name=\"{}\" classname=\"redliner\"></testcase>\n",
                esc(&c.name)
            )),
            Some(msg) => xml.push_str(&format!(
                "  <testcase name=\"{}\" classname=\"redliner\">\n    <failure message=\"{}\"></failure>\n  </testcase>\n",
                esc(&c.name),
                esc(msg)
            )),
        }
    }
    xml.push_str("</testsuite>\n");
    fs::write(path, xml)
}

/// Compact per-operation / per-phase row teams actually read (Go `opSummary`).
#[derive(Debug, Serialize)]
pub struct OpSummary {
    pub name: String,
    pub requests: u64,
    pub success: f64,
    pub p50: String,
    pub p95: String,
    pub p99: String,
    pub max: String,
}

/// Summarizes a per-op or per-phase metric map, sorted by name.
pub fn summarize(ms: &BTreeMap<String, Metrics>) -> Vec<OpSummary> {
    ms.iter()
        .map(|(name, m)| OpSummary {
            name: name.clone(),
            requests: m.requests,
            success: m.success,
            p50: fmt_dur(m.latencies.p50),
            p95: fmt_dur(m.latencies.p95),
            p99: fmt_dur(m.latencies.p99),
            max: fmt_dur(m.latencies.max),
        })
        .collect()
}

/// Everything needed to reproduce or audit a run (Go `runManifest`). Written
/// before the attack (so aborted runs leave a trail) and finalized after.
#[derive(Serialize)]
pub struct RunManifest {
    pub started_at: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub finished_at: Option<String>,
    pub config_file: String,
    pub config: RedactedConfig,
    pub seed: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub requests: Option<u64>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub slo_results: Vec<SloResult>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub passed: Option<bool>,
    /// What a replay run fired; absent in profile mode.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub replay: Option<ReplaySummary>,
    /// The run was interrupted (Ctrl-C) and its results are partial.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub aborted: bool,
}

/// What a redacted header value is written as.
pub const REDACTED: &str = "<redacted>";

/// A header whose lowercased name contains one of these carries a credential.
const SENSITIVE_HEADER_PARTS: [&str; 12] = [
    "auth", "cookie", "key", "token", "secret", "passw", "session", "credential", "signature",
    "jwt", "dpop", "bearer",
];

fn is_sensitive_header(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    SENSITIVE_HEADER_PARTS.iter().any(|p| name.contains(p))
}

fn redact_headers(headers: &mut BTreeMap<String, String>) {
    for (name, value) in headers.iter_mut() {
        if is_sensitive_header(name) {
            *value = REDACTED.into();
        }
    }
}

/// The config as the manifest records it: the value of every credential
/// header (`target.headers`, `-H`, scenario and harvest headers) is replaced
/// by [`REDACTED`]. URLs, bodies and GraphQL variables are written as-is.
#[derive(Serialize)]
#[serde(transparent)]
pub struct RedactedConfig(Config);

impl From<&Config> for RedactedConfig {
    fn from(cfg: &Config) -> Self {
        let mut cfg = cfg.clone();
        redact_headers(&mut cfg.target.headers);
        for s in &mut cfg.scenarios {
            redact_headers(&mut s.request.headers);
        }
        for h in &mut cfg.data.harvest {
            redact_headers(&mut h.request.headers);
        }
        Self(cfg)
    }
}

/// Status codes grouped by class, e.g. `2xx 480, 4xx 12, no response 3`;
/// classes with no requests are left out. Code `0` is a request that got no
/// HTTP response (timeout, refused, TLS failure).
pub fn status_classes(codes: &BTreeMap<u16, u64>) -> String {
    let mut classes: BTreeMap<u16, u64> = BTreeMap::new();
    for (&code, &n) in codes {
        let class = match code {
            0 => 0,
            100..=599 => code / 100,
            _ => 9,
        };
        *classes.entry(class).or_insert(0) += n;
    }
    // Responses by class first, then the ones that never got a response.
    let mut parts: Vec<String> = classes
        .iter()
        .filter(|(c, _)| (1..=5).contains(*c))
        .map(|(c, n)| format!("{c}xx {n}"))
        .collect();
    if let Some(n) = classes.get(&9) {
        parts.push(format!("other {n}"));
    }
    if let Some(n) = classes.get(&0) {
        parts.push(format!("no response {n}"));
    }
    if parts.is_empty() {
        "none".into()
    } else {
        parts.join(", ")
    }
}

/// An RFC3339-ish UTC timestamp (`YYYY-MM-DDTHH:MM:SSZ`) for manifests.
pub fn utc_rfc3339(t: SystemTime) -> String {
    let secs = t.duration_since(UNIX_EPOCH).unwrap_or_default().as_secs() as i64;
    let (y, mo, d, h, mi, s) = ymd_hms(secs);
    format!("{y:04}-{mo:02}-{d:02}T{h:02}:{mi:02}:{s:02}Z")
}

/// The moment `t` as digits and a dash, e.g. `20261230101500-042`: unique per
/// millisecond, and fit for a Kubernetes name.
pub(crate) fn run_stamp(t: SystemTime) -> String {
    let digits: String = utc_rfc3339(t).chars().filter(char::is_ascii_digit).collect();
    let millis = t.duration_since(UNIX_EPOCH).unwrap_or_default().subsec_millis();
    format!("{digits}-{millis:03}")
}

// ---- internals ---------------------------------------------------------------

#[derive(Serialize)]
struct RawRecord {
    phase: String,
    seq: u64,
    /// When the request was sent, in nanoseconds since the Unix epoch.
    timestamp_ns: u64,
    code: u16,
    latency_ns: u64,
    bytes_in: u64,
    bytes_out: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
    method: String,
    url: String,
}

impl RawRecord {
    fn from(r: &AttackResult, phase: &str) -> Self {
        let since_epoch = r.timestamp.duration_since(UNIX_EPOCH).unwrap_or_default();
        Self {
            phase: phase.to_string(),
            seq: r.seq,
            timestamp_ns: u64::try_from(since_epoch.as_nanos()).unwrap_or(u64::MAX),
            code: r.code,
            latency_ns: u64::try_from(r.latency.as_nanos()).unwrap_or(u64::MAX),
            bytes_in: r.bytes_in,
            bytes_out: r.bytes_out,
            error: r.error.clone(),
            method: r.method.clone(),
            url: r.url.clone(),
        }
    }
}

#[derive(Serialize)]
struct LatenciesJson {
    mean: String,
    p50: String,
    p90: String,
    p95: String,
    p99: String,
    p999: String,
    max: String,
    min: String,
}

#[derive(Serialize)]
struct MetricsJson {
    requests: u64,
    rate: f64,
    throughput: f64,
    success: f64,
    status_codes: BTreeMap<u16, u64>,
    errors: Vec<String>,
    bytes_in: u64,
    bytes_out: u64,
    latencies: LatenciesJson,
}

impl MetricsJson {
    fn from(m: &Metrics) -> Self {
        Self {
            requests: m.requests,
            rate: m.rate,
            throughput: m.throughput,
            success: m.success,
            status_codes: m.status_codes.clone(),
            errors: m.errors.clone(),
            bytes_in: m.bytes_in,
            bytes_out: m.bytes_out,
            latencies: LatenciesJson {
                mean: fmt_dur(m.latencies.mean),
                p50: fmt_dur(m.latencies.p50),
                p90: fmt_dur(m.latencies.p90),
                p95: fmt_dur(m.latencies.p95),
                p99: fmt_dur(m.latencies.p99),
                p999: fmt_dur(m.latencies.p999),
                max: fmt_dur(m.latencies.max),
                min: fmt_dur(m.latencies.min),
            },
        }
    }
}

fn text_summary(m: &Metrics) -> String {
    let mut s = String::new();
    s.push_str(&format!("requests   : {}\n", m.requests));
    s.push_str(&format!("rate       : {:.1} rps\n", m.rate));
    s.push_str(&format!("throughput : {:.1} rps\n", m.throughput));
    s.push_str(&format!("success    : {:.3}%\n", m.success * 100.0));
    s.push_str(&format!("p50        : {}\n", fmt_dur(m.latencies.p50)));
    s.push_str(&format!("p95        : {}\n", fmt_dur(m.latencies.p95)));
    s.push_str(&format!("p99        : {}\n", fmt_dur(m.latencies.p99)));
    s.push_str(&format!("p99.9      : {}\n", fmt_dur(m.latencies.p999)));
    s.push_str(&format!("max        : {}\n", fmt_dur(m.latencies.max)));
    s.push_str(&format!("status     : {}\n", status_classes(&m.status_codes)));
    s.push_str("status codes:\n");
    for (code, n) in &m.status_codes {
        s.push_str(&format!("  {code} : {n}\n"));
    }
    if !m.errors.is_empty() {
        s.push_str("errors:\n");
        for e in &m.errors {
            s.push_str(&format!("  - {e}\n"));
        }
    }
    s
}

fn write_json<T: Serialize>(path: &Path, v: &T) -> std::io::Result<()> {
    let mut data = serde_json::to_vec_pretty(v).map_err(std::io::Error::other)?;
    data.push(b'\n');
    fs::write(path, data).map_err(at(path))
}

/// Names `path` in an I/O error, which on its own reads only e.g.
/// `Not a directory`.
pub(crate) fn at(path: &Path) -> impl FnOnce(std::io::Error) -> std::io::Error + '_ {
    move |e| std::io::Error::new(e.kind(), format!("{}: {e}", path.display()))
}

fn esc(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

/// Civil (year, month, day, hour, minute, second) in UTC from Unix seconds.
/// Howard Hinnant's days-from-civil inverse; no calendar dependency.
fn ymd_hms(secs: i64) -> (i64, u32, u32, u32, u32, u32) {
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    let (hh, mm, ss) = (rem / 3600, (rem % 3600) / 60, rem % 60);

    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097; // [0, 146096]
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365; // [0, 399]
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100); // [0, 365]
    let mp = (5 * doy + 2) / 153; // [0, 11]
    let d = doy - (153 * mp + 2) / 5 + 1; // [1, 31]
    let m = if mp < 10 { mp + 3 } else { mp - 9 }; // [1, 12]
    let y = if m <= 2 { y + 1 } else { y };
    (y, m as u32, d as u32, hh as u32, mm as u32, ss as u32)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, SystemTime};

    fn tmp(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!(
            "redliner-report-{}-{tag}-{:?}",
            std::process::id(),
            SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos()
        ));
        fs::create_dir_all(&d).unwrap();
        d
    }

    fn res(code: u16, latency_ms: u64, url: &str) -> AttackResult {
        AttackResult {
            attack: "p".into(),
            seq: 0,
            code,
            timestamp: SystemTime::now(),
            latency: Duration::from_millis(latency_ms),
            bytes_in: 3,
            bytes_out: 1,
            error: None,
            method: "GET".into(),
            url: url.into(),
            body: vec![],
        }
    }

    #[test]
    fn redacts_sensitive_headers_case_insensitively() {
        let mut cfg = Config::default();
        for (k, v) in [
            ("AUTHORIZATION", "Bearer s1"),
            ("Proxy-Authorization", "s2"),
            ("Cookie", "s3"),
            ("X-Api-Key", "s4"),
            ("x-amz-security-token", "s5"),
            ("X-Client-Secret", "s6"),
            ("X-Session-Id", "s7"),
            ("X-JWT-Assertion", "s8"),
            ("DPoP", "s9"),
            ("X-Bearer", "s10"),
            ("Accept", "application/json"),
            ("Content-Type", "text/plain"),
        ] {
            cfg.target.headers.insert(k.into(), v.into());
        }
        let v = serde_json::to_value(RedactedConfig::from(&cfg)).unwrap();
        let h = &v["target"]["headers"];
        for k in [
            "AUTHORIZATION",
            "Proxy-Authorization",
            "Cookie",
            "X-Api-Key",
            "x-amz-security-token",
            "X-Client-Secret",
            "X-Session-Id",
            "X-JWT-Assertion",
            "DPoP",
            "X-Bearer",
        ] {
            assert_eq!(h[k], REDACTED, "{k}");
        }
        assert_eq!(h["Accept"], "application/json");
        assert_eq!(h["Content-Type"], "text/plain");
        // The source config still carries the real value: requests use it.
        assert_eq!(cfg.target.headers["AUTHORIZATION"], "Bearer s1");
    }

    #[test]
    fn redacts_scenario_and_harvest_headers() {
        use crate::config::{HarvestConfig, Scenario};
        let mut cfg = Config::default();
        let mut s = Scenario { name: "s".into(), ..Default::default() };
        s.request.headers.insert("Authorization".into(), "hv-cred-1".into());
        s.request.headers.insert("Accept".into(), "a".into());
        cfg.scenarios.push(s);
        let mut h = HarvestConfig::default();
        h.request.headers.insert("Authorization".into(), "hv-cred-1".into());
        h.request.headers.insert("Accept".into(), "a".into());
        cfg.data.harvest.push(h);

        let v = serde_json::to_value(RedactedConfig::from(&cfg)).unwrap();
        for headers in [
            &v["scenarios"][0]["request"]["headers"],
            &v["data"]["harvest"][0]["request"]["headers"],
        ] {
            assert_eq!(headers["Authorization"], REDACTED);
            assert_eq!(headers["Accept"], "a");
        }
        assert!(!v.to_string().contains("hv-cred-1"), "{v}");
    }

    #[test]
    fn collector_counts_the_callers_verdict_in_every_view() {
        let mut c = Collector::new(None).unwrap();
        c.add(&res(404, 1, "http://h/a"), true, "p1", Some("A")); // accepted non-2xx
        c.add(&res(404, 1, "http://h/a"), true, "p1", Some("A"));
        c.add(&res(200, 1, "http://h/b"), false, "p2", Some("B")); // rejected 200
        c.close().unwrap();

        assert_eq!(c.overall().success, 2.0 / 3.0);
        assert_eq!(c.per_op()["A"].success, 1.0);
        assert_eq!(c.per_op()["B"].success, 0.0);
        assert_eq!(c.per_phase["p1"].success, 1.0);
        assert_eq!(c.per_phase["p2"].success, 0.0);
    }

    #[test]
    fn collector_keeps_unsent_hits_out_of_every_latency_view() {
        use crate::config::{ConfigDuration, SloConfig};
        // Three responses at 200ms and seven hits whose request could not be
        // built: counted as sent, the zeros would put p50 at 0.
        let unsent = AttackResult { error: Some("build error".into()), ..res(0, 0, "") };
        let mut c = Collector::new(None).unwrap();
        for _ in 0..3 {
            c.add(&res(200, 200, "http://h/a"), true, "p1", Some("A"));
        }
        for _ in 0..7 {
            c.add(&unsent, false, "p1", Some("A"));
        }
        c.close().unwrap();

        assert_eq!(c.hist.counts.iter().sum::<u64>(), 3, "{}", c.hist.report());
        assert_eq!(c.hist.counts[0], 0, "{}", c.hist.report());
        for m in [c.overall(), &c.per_op()["A"], &c.per_phase["p1"]] {
            assert_eq!(m.latencies.p50, Duration::from_millis(200));
            assert_eq!(m.latencies.min, Duration::from_millis(200));
            // Still requests, failures and "no response" statuses.
            assert_eq!((m.requests, m.success), (10, 0.3));
            assert_eq!(status_classes(&m.status_codes), "2xx 3, no response 7");
        }

        // A latency SLO is judged on the hits that were sent.
        let slos = SloConfig { p50: ConfigDuration(Duration::from_millis(100)), ..Default::default() };
        let verdicts = crate::slo::evaluate(&slos, c.overall());
        assert_eq!(verdicts[0].observed, "200ms");
        assert!(!verdicts[0].passed, "{verdicts:?}");
    }

    #[test]
    fn collector_with_nothing_sent_reports_zero_latencies() {
        let unsent = AttackResult { error: Some("build error".into()), ..res(0, 0, "") };
        let mut c = Collector::new(None).unwrap();
        c.add(&unsent, false, "p1", Some("A"));
        c.close().unwrap();

        assert!(!c.hist.report().contains("NaN"), "{}", c.hist.report());
        let text = text_summary(c.overall());
        assert!(text.contains("p50        : 0ns\n"), "{text}");
        assert!(text.contains("status     : no response 1\n"), "{text}");
    }

    #[test]
    fn collector_splits_overall_op_phase() {
        let mut c = Collector::new(None).unwrap();
        c.add(&res(200, 1, "http://h/a"), true, "phase1", Some("A"));
        c.add(&res(200, 1, "http://h/b"), true, "phase1", Some("B"));
        c.add(&res(200, 1, "http://h/a"), true, "phase2", Some("A"));
        c.add(&res(200, 1, "http://h/x"), true, "phase2", None); // matches no op
        c.close().unwrap();

        assert_eq!(c.overall().requests, 4);
        let ops = c.per_op();
        assert_eq!(ops.len(), 2, "only named ops; no empty key: {:?}", ops.keys());
        assert!(ops.contains_key("A") && ops.contains_key("B"));
        assert!(!ops.contains_key(""));
        assert_eq!(ops["A"].requests, 2);
    }

    #[test]
    fn writes_core_files() {
        let base = tmp("core");
        let dir = make_report_dir(base.to_str().unwrap(), SystemTime::now()).unwrap();
        assert!(dir.is_dir());
        let link = base.join("latest");
        assert_eq!(fs::read_link(&link).unwrap(), Path::new(dir.file_name().unwrap()));

        let mut c = Collector::new(None).unwrap();
        c.add(&res(200, 2, "http://h/a"), true, "phase1", Some("A"));
        c.close().unwrap();
        let manifest = RunManifest {
            started_at: utc_rfc3339(SystemTime::now()),
            finished_at: None,
            config_file: "cfg.yaml".into(),
            config: RedactedConfig::from(&Config::default()),
            seed: 7,
            requests: Some(c.overall().requests),
            slo_results: vec![],
            passed: None,
            replay: None,
            aborted: false,
        };
        write_reports(&dir, &c, &manifest).unwrap();

        for f in ["text.txt", "histogram.txt", "metrics.json", "per_operation.json", "run_manifest.json"] {
            assert!(dir.join(f).is_file(), "{f} missing");
        }
        let m: serde_json::Value =
            serde_json::from_slice(&fs::read(dir.join("metrics.json")).unwrap()).unwrap();
        assert_eq!(m["requests"], 1);
        assert_eq!(m["latencies"]["p999"], "2ms");
        let text = fs::read_to_string(dir.join("text.txt")).unwrap();
        assert!(text.contains("p99.9      : 2ms\n"), "{text}");
        assert!(text.contains("status     : 2xx 1\n"), "{text}");
    }

    #[test]
    fn runs_started_in_the_same_second_get_their_own_dirs() {
        let base = tmp("same-second");
        let start = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        let dirs: Vec<PathBuf> = (0..3)
            .map(|_| make_report_dir(base.to_str().unwrap(), start).unwrap())
            .collect();
        let names: Vec<&str> = dirs.iter().map(|d| d.file_name().unwrap().to_str().unwrap()).collect();
        assert_eq!(names, ["20231114T221320Z", "20231114T221320Z-1", "20231114T221320Z-2"]);
        assert_eq!(fs::read_link(base.join("latest")).unwrap(), Path::new(names[2]));
    }

    #[test]
    fn adopting_a_copied_report_never_overwrites_one() {
        let base = tmp("adopt");
        for want in ["20260102T030405Z", "20260102T030405Z-1"] {
            let staged = base.join(".staged");
            fs::create_dir_all(staged.join("20260102T030405Z")).unwrap();
            fs::write(staged.join("20260102T030405Z/f"), want).unwrap();
            assert_eq!(adopt_report_dir(&base, &staged).unwrap(), Some(base.join(want)));
            assert_eq!(fs::read_to_string(base.join("latest/f")).unwrap(), want);
            assert!(!staged.exists());
        }
        let staged = base.join(".staged");
        fs::create_dir(&staged).unwrap();
        assert_eq!(adopt_report_dir(&base, &staged).unwrap(), None);
        assert!(!staged.exists());
        assert_eq!(fs::read_link(base.join("latest")).unwrap(), Path::new("20260102T030405Z-1"));
    }

    #[test]
    fn io_errors_name_the_path() {
        let base = tmp("io-errors");
        let file = base.join("a-file");
        fs::write(&file, "").unwrap();
        let e = make_report_dir(file.to_str().unwrap(), SystemTime::now()).unwrap_err();
        assert!(e.to_string().contains(file.to_str().unwrap()), "{e}");

        let raw = base.join("missing").join("results.jsonl");
        let e = Collector::new(Some(&raw)).err().unwrap();
        assert!(e.to_string().contains(raw.to_str().unwrap()), "{e}");

        // A directory where a report file belongs makes that write fail.
        let dir = make_report_dir(base.to_str().unwrap(), SystemTime::now()).unwrap();
        fs::create_dir(dir.join("metrics.json")).unwrap();
        fs::create_dir(dir.join("junit.xml")).unwrap();
        let mut c = Collector::new(None).unwrap();
        c.close().unwrap();
        let manifest = RunManifest {
            started_at: utc_rfc3339(SystemTime::now()),
            finished_at: None,
            config_file: "c".into(),
            config: RedactedConfig::from(&Config::default()),
            seed: 0,
            requests: None,
            slo_results: vec![],
            passed: None,
            replay: None,
            aborted: false,
        };
        let e = write_reports(&dir, &c, &manifest).unwrap_err();
        assert!(e.to_string().contains(dir.join("metrics.json").to_str().unwrap()), "{e}");
        let e = write_junit(&dir.join("junit.xml"), &[], Duration::ZERO).unwrap_err();
        assert!(e.to_string().contains(dir.join("junit.xml").to_str().unwrap()), "{e}");
    }

    #[test]
    fn status_classes_group_codes_by_hundred() {
        let codes = BTreeMap::from([(200, 5), (201, 1), (302, 2), (404, 2), (429, 1), (503, 1), (0, 3)]);
        assert_eq!(status_classes(&codes), "2xx 6, 3xx 2, 4xx 3, 5xx 1, no response 3");
        assert_eq!(status_classes(&BTreeMap::from([(200, 4)])), "2xx 4");
        assert_eq!(status_classes(&BTreeMap::from([(0, 2)])), "no response 2");
        assert_eq!(status_classes(&BTreeMap::from([(799, 1), (101, 1)])), "1xx 1, other 1");
        assert_eq!(status_classes(&BTreeMap::new()), "none");
    }

    #[test]
    fn per_phase_only_when_multiphase() {
        let one_dir = tmp("one");
        let mut one = Collector::new(None).unwrap();
        one.add(&res(200, 1, "http://h/a"), true, "only", Some("A"));
        one.close().unwrap();
        let mf = RunManifest {
            started_at: utc_rfc3339(SystemTime::now()),
            finished_at: None,
            config_file: "c".into(),
            config: RedactedConfig::from(&Config::default()),
            seed: 0,
            requests: None,
            slo_results: vec![],
            passed: None,
            replay: None,
            aborted: false,
        };
        write_reports(&one_dir, &one, &mf).unwrap();
        assert!(!one_dir.join("per_phase.json").exists());

        let two_dir = tmp("two");
        let mut two = Collector::new(None).unwrap();
        two.add(&res(200, 1, "http://h/a"), true, "p1", Some("A"));
        two.add(&res(200, 1, "http://h/a"), true, "p2", Some("A"));
        two.close().unwrap();
        write_reports(&two_dir, &two, &mf).unwrap();
        let v: serde_json::Value =
            serde_json::from_slice(&fs::read(two_dir.join("per_phase.json")).unwrap()).unwrap();
        assert_eq!(v.as_array().unwrap().len(), 2);
    }

    #[test]
    fn keep_raw_writes_jsonl() {
        let dir = tmp("raw");
        let path = dir.join("results.jsonl");
        let mut c = Collector::new(Some(&path)).unwrap();
        for i in 0..3 {
            let mut r = res(200, 1, "http://h/a");
            r.seq = i;
            c.add(&r, true, "p1", Some("A"));
        }
        c.close().unwrap();
        let text = fs::read_to_string(&path).unwrap();
        let lines: Vec<&str> = text.lines().filter(|l| !l.is_empty()).collect();
        assert_eq!(lines.len(), 3);
        let last: serde_json::Value = serde_json::from_str(lines[2]).unwrap();
        assert_eq!(last["seq"], 2);
        assert_eq!(last["code"], 200);

        // Each record names its phase and when it was sent, so the stream
        // can be plotted over time (seq restarts every phase).
        let mut r = res(200, 1, "http://h/a");
        r.timestamp = UNIX_EPOCH + Duration::from_nanos(1_700_000_000_123_456_789);
        let mut c = Collector::new(Some(&path)).unwrap();
        c.add(&r, true, "ramp", Some("A"));
        c.close().unwrap();
        let rec: serde_json::Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(rec["phase"], "ramp");
        assert_eq!(rec["timestamp_ns"], 1_700_000_000_123_456_789u64);

        let none_dir = tmp("noraw");
        let _ = Collector::new(None).unwrap();
        assert!(!none_dir.join("results.jsonl").exists());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn raw_stream_write_errors_are_reported() {
        // Every write to /dev/full fails with "no space left on device".
        let mut c = Collector::new(Some(Path::new("/dev/full"))).unwrap();
        for _ in 0..200 {
            c.add(&res(200, 1, "http://h/a"), true, "p1", Some("A"));
        }
        let e = c.close().expect_err("a full disk went unreported");
        assert_eq!(e.raw_os_error(), Some(28), "{e}");
        // The metrics are kept in memory and still complete.
        assert_eq!(c.overall().requests, 200);
    }

    #[test]
    fn junit_marks_failures() {
        let dir = tmp("junit");
        let path = dir.join("junit.xml");
        let slos = vec![
            SloResult {
                name: "success_rate".into(),
                target: ">= 0.9900".into(),
                observed: "1.0000".into(),
                passed: true,
            },
            SloResult {
                name: "latency_p95".into(),
                target: "<= 50ms".into(),
                observed: "200ms".into(),
                passed: false,
            },
        ];
        write_junit(&path, &slos, Duration::from_secs(1)).unwrap();
        let xml = fs::read_to_string(&path).unwrap();
        assert!(xml.contains("tests=\"2\""), "{xml}");
        assert!(xml.contains("failures=\"1\""), "{xml}");
        assert_eq!(xml.matches("<failure").count(), 1);
        assert!(xml.contains("latency_p95"));
    }

    #[test]
    fn junit_output_is_stable() {
        let dir = tmp("junit-exact");
        let path = dir.join("junit.xml");
        let slos = vec![
            SloResult { name: "ok".into(), target: "<= 1s".into(), observed: "1ms".into(), passed: true },
            SloResult { name: "p<95>".into(), target: "<= 50ms".into(), observed: "\"200ms\"".into(), passed: false },
        ];
        write_junit(&path, &slos, Duration::from_millis(1500)).unwrap();
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
             <testsuite name=\"redliner.slos\" tests=\"2\" failures=\"1\" time=\"1.500\">\n\
             \x20 <testcase name=\"ok\" classname=\"redliner\"></testcase>\n\
             \x20 <testcase name=\"p&lt;95&gt;\" classname=\"redliner\">\n\
             \x20   <failure message=\"p&lt;95&gt;: target &lt;= 50ms, observed &quot;200ms&quot;\"></failure>\n\
             \x20 </testcase>\n\
             </testsuite>\n"
        );
    }

    #[test]
    fn histogram_buckets_monotonic() {
        let mut h = LatencyHistogram::new();
        for ms in [0u64, 1, 3, 30, 1_500] {
            h.add(Duration::from_millis(ms));
        }
        let rep = h.report();
        // 14 bucket lines, counts summing to the 5 recorded samples.
        assert_eq!(rep.lines().count(), 14);
        let counts: u64 = rep
            .lines()
            .filter_map(|l| l.split_whitespace().rev().nth(1))
            .filter_map(|n| n.parse::<u64>().ok())
            .sum();
        assert_eq!(counts, 5, "{rep}");
    }
}
