//! Scenario-file model: a port of the Go `config.go`.
//!
//! Every struct is `deny_unknown_fields` (parity with Go's
//! `KnownFields(true)`): a typo'd key is a config bug, not silence.

pub mod duration;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

pub use duration::ConfigDuration;

/// Why a URL with `user:password@` is refused: it would land in reports.
pub(crate) const URL_CREDENTIALS: &str =
    "credentials in the URL are not supported; use --header or a config with target.auth";

/// `raw` as an http(s) URL without credentials. The error follows `label`
/// and never echoes a URL that may hold credentials.
pub(crate) fn parse_target_url(label: &str, raw: &str) -> Result<reqwest::Url, String> {
    let shown = if raw.contains('@') { String::new() } else { format!(" {raw:?}") };
    let url = reqwest::Url::parse(raw).map_err(|e| format!("{label}{shown}: {e}"))?;
    if !url.username().is_empty() || url.password().is_some() {
        return Err(format!("{label}: {URL_CREDENTIALS}"));
    }
    if !matches!(url.scheme(), "http" | "https") {
        return Err(format!("{label}{shown}: only http and https are supported"));
    }
    Ok(url)
}

/// Request encoder selector. Defaults to GraphQL when omitted.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Protocol {
    #[default]
    Graphql,
    Rest,
}

/// The whole scenario file.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Config {
    pub version: i64,
    pub target: TargetConfig,
    pub load: LoadConfig,
    pub data: DataConfig,
    pub scenarios: Vec<Scenario>,
    /// Production-log replay; `Some` switches the run into replay mode.
    pub replay: Option<ReplayConfig>,
    pub checks: ChecksConfig,
    pub slos: SloConfig,
    pub report: ReportConfig,
    /// Left out when empty, so an older image still loads what `redliner
    /// kube` sends it.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub plugins: Vec<PluginConfig>,
}

/// The service under test and transport settings shared by every phase.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct TargetConfig {
    pub url: String,
    pub protocol: Protocol,
    pub timeout: ConfigDuration,
    pub headers: BTreeMap<String, String>,
    pub auth: AuthConfig,
    /// Tri-state: `None` means "use default (true)".
    pub keep_alive: Option<bool>,
    pub max_idle_conns: i64,
    pub read_buffer_bytes: i64,
    pub write_buffer_bytes: i64,
    pub http2: bool,
    /// Skip TLS certificate verification, for staging or in-cluster services
    /// with self-signed certs. The run warns loudly when it's on.
    pub insecure_tls: bool,
}

/// Credentials come from the environment, never from the file.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct AuthConfig {
    /// none | bearer | basic | header
    #[serde(rename = "type")]
    pub auth_type: String,
    pub token_env: String,
    pub header: String,
    pub username_env: String,
    pub password_env: String,
}

impl AuthConfig {
    /// The environment variables this auth type reads.
    pub fn env_vars(&self) -> Vec<&str> {
        match self.auth_type.as_str() {
            "bearer" | "header" => vec![&self.token_env],
            "basic" => vec![&self.username_env, &self.password_env],
            _ => Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct LoadConfig {
    /// constant | poisson | ramp | steps
    pub profile: String,
    pub rate: f64,
    pub duration: ConfigDuration,
    pub warmup: ConfigDuration,
    pub ramp: RampConfig,
    pub steps: Vec<Step>,
    pub workers: u64,
    pub max_workers: u64,
    /// 0 = derived from wall clock.
    pub seed: i64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct RampConfig {
    pub from: f64,
    pub to: f64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Step {
    pub rate: f64,
    pub duration: ConfigDuration,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct DataConfig {
    pub pools: BTreeMap<String, PoolConfig>,
    pub harvest: Vec<HarvestConfig>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct PoolConfig {
    /// list | file | range | uuid | sequence | timestamp
    #[serde(rename = "type")]
    pub pool_type: String,
    pub values: Vec<serde_json::Value>,
    pub path: String,
    pub min: i64,
    pub max: i64,
    /// For sequence pools: the first value (default 1).
    pub start: Option<i64>,
    /// For file pools: string (default) | int. For timestamp pools:
    /// rfc3339 (default) | unix | unix_ms.
    #[serde(rename = "as")]
    pub as_type: String,
}

/// One bootstrap request whose JSON response seeds pools.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct HarvestConfig {
    pub request: RequestConfig,
    /// Pool name -> JSON path.
    pub extract: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Scenario {
    pub name: String,
    /// Unset means 1, so a one-scenario config needs no weight.
    #[serde(default = "default_weight")]
    pub weight: f64,
    pub request: RequestConfig,
    /// Replay-mode rule selecting which logged requests this scenario
    /// serves. Ignored in profile mode.
    #[serde(rename = "match")]
    pub matcher: Option<MatchConfig>,
}

fn default_weight() -> f64 {
    1.0
}

/// Which logged entries a scenario replays. GraphQL scenarios match on
/// `operation`; REST scenarios on `method` (optional) and `path`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct MatchConfig {
    pub operation: String,
    pub method: String,
    pub path: String,
}

/// Replay a production request log at its recorded pace.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct ReplayConfig {
    /// Log file; a relative path resolves against the config directory.
    pub source: String,
    /// json | har (inferred from the extension when empty).
    pub format: String,
    /// Half-open `[start, end)` slice of the log.
    pub window: Option<WindowConfig>,
    /// Time compression: 2.0 replays twice as fast.
    pub speed: f64,
    /// Concurrent copies of the log.
    pub copies: u64,
    /// What to do with entries no scenario matches: skip | fail.
    pub on_unmatched: String,
    pub fields: ReplayFields,
}

// `speed` and `copies` default to 1 here rather than in `apply_defaults`, so
// an explicit `0` (YAML or `--speed`/`--copies`) reaches validation.
impl Default for ReplayConfig {
    fn default() -> Self {
        ReplayConfig {
            source: String::new(),
            format: String::new(),
            window: None,
            speed: 1.0,
            copies: 1,
            on_unmatched: String::new(),
            fields: ReplayFields::default(),
        }
    }
}

/// RFC3339 timestamps bounding the replayed slice of the log.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct WindowConfig {
    pub start: String,
    pub end: String,
}

/// Dot paths into each JSONL object (same syntax as `data::extract_path`).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct ReplayFields {
    pub ts: String,
    pub method: String,
    pub path: String,
    pub operation: String,
}

/// Tagged union across the two protocols; validation enforces the fields
/// required by the active one.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct RequestConfig {
    // GraphQL
    pub query: String,
    pub query_file: String,
    pub variables: BTreeMap<String, serde_json::Value>,
    // REST
    pub method: String,
    pub path: String,
    pub body: String,
    pub headers: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct ChecksConfig {
    /// Acceptable HTTP status codes; empty means 2xx/3xx.
    #[serde(rename = "status")]
    pub statuses: Vec<i64>,
    /// Tri-state: `None` defaults to on for graphql, off for rest.
    pub graphql_errors: Option<bool>,
}

/// CI gate. Zero values mean "not enforced".
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct SloConfig {
    pub success_rate: f64,
    pub p50: ConfigDuration,
    pub p95: ConfigDuration,
    pub p99: ConfigDuration,
    pub p999: ConfigDuration,
    pub throughput_min: f64,
}

impl SloConfig {
    pub fn enforced(&self) -> bool {
        self.success_rate > 0.0
            || !self.p50.as_std().is_zero()
            || !self.p95.as_std().is_zero()
            || !self.p99.as_std().is_zero()
            || !self.p999.as_std().is_zero()
            || self.throughput_min > 0.0
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct ReportConfig {
    pub dir: String,
    pub junit: bool,
    /// Tri-state; default true.
    pub keep_raw: Option<bool>,
    /// Tri-state; default true.
    pub per_operation: Option<bool>,
    /// How often to print a progress line on stderr; `0s` turns it off.
    /// Tri-state; default 10s.
    pub live_stats: Option<ConfigDuration>,
}

impl TargetConfig {
    /// Sets a header. Names are case-insensitive, the map's keys are not:
    /// `X-Tok` has to replace an `x-tok`, not sit beside it.
    pub fn set_header(&mut self, name: &str, value: &str) {
        self.headers.retain(|k, _| !k.eq_ignore_ascii_case(name));
        self.headers.insert(name.into(), value.into());
    }

    /// What is wrong with the URL, if there is one yet, and the headers.
    pub(crate) fn check_address(&self) -> Vec<String> {
        let mut errs = Vec::new();
        if !self.url.is_empty() {
            match parse_target_url("target.url", &self.url) {
                // REST appends each request.path to it. Not echoed: a query
                // string may hold a key.
                Ok(url)
                    if self.protocol == Protocol::Rest
                        && (url.query().is_some() || url.fragment().is_some()) =>
                {
                    errs.push("target.url: a query string or fragment is not supported for \
                               protocol rest; put query parameters in the scenario request.path"
                        .into());
                }
                Ok(_) => {}
                Err(e) => errs.push(e),
            }
        }
        check_headers("target.headers", &self.headers, &mut errs);
        errs
    }
}

/// A program redliner calls around the run (see `plugin.rs`).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct PluginConfig {
    /// `k3s` is `redliner-plugin-k3s` on PATH; with a slash, a path.
    #[serde(rename = "use")]
    pub name: String,
    /// The plugin's own settings, passed on as they are.
    pub with: BTreeMap<String, serde_json::Value>,
    /// How long `setup` may take; default 10m.
    pub timeout: ConfigDuration,
}

impl PluginConfig {
    pub fn is_path(&self) -> bool {
        self.name.contains('/')
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("read {}", path.display())]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("parse {}", path.display())]
    Parse {
        path: PathBuf,
        // Boxed: the parser's error is large enough to bloat every Result.
        #[source]
        source: Box<serde_saphyr::Error>,
    },
    /// All validation problems, aggregated.
    #[error("{}: invalid config:\n  - {}", path.display(), errors.join("\n  - "))]
    Invalid { path: PathBuf, errors: Vec<String> },
    /// `context` is e.g. `scenario "x"` or `data.harvest[0]`.
    #[error("{}: {context}: {message}", path.display())]
    QueryFile {
        path: PathBuf,
        context: String,
        message: String,
    },
}

/// Read, decode, default, resolve files, and validate a scenario file.
/// Fail-fast: every problem is reported before a request is fired.
pub fn load_config_file(path: &Path) -> Result<Config, ConfigError> {
    load_config_file_with(path, |_| {})
}

/// Like [`load_config_file`], but runs `overrides` (e.g. CLI flags) after
/// parsing and before defaults and validation, so overrides are validated
/// and can switch the config into replay mode.
pub fn load_config_file_with(
    path: &Path,
    overrides: impl FnOnce(&mut Config),
) -> Result<Config, ConfigError> {
    let raw = std::fs::read_to_string(path).map_err(|source| ConfigError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    // One line with the position: the default snippet repeats the message
    // and labels the file `<input>`.
    let options = serde_saphyr::options! { with_snippet: false };
    let cfg: Config = serde_saphyr::from_str_with_options(&raw, options).map_err(|source| ConfigError::Parse {
        path: path.to_path_buf(),
        source: Box::new(source),
    })?;
    load_config_with(path, cfg, overrides)
}

/// The rest of [`load_config_file_with`] for an already-decoded config,
/// e.g. one built from CLI flags. `path` names it in errors and anchors
/// relative file paths.
pub fn load_config_with(
    path: &Path,
    mut cfg: Config,
    overrides: impl FnOnce(&mut Config),
) -> Result<Config, ConfigError> {
    overrides(&mut cfg);
    cfg.apply_defaults();
    let base = path.parent().unwrap_or_else(|| Path::new(""));
    cfg.resolve_files(base, path)?;
    let errors = cfg.validate();
    if !errors.is_empty() {
        return Err(ConfigError::Invalid {
            path: path.to_path_buf(),
            errors,
        });
    }
    Ok(cfg)
}

impl Config {
    /// Load external file references before validation. Paths resolve
    /// relative to the config file's directory, not the process CWD.
    fn resolve_files(&mut self, base_dir: &Path, cfg_path: &Path) -> Result<(), ConfigError> {
        let wrap = |context: String, message: String| ConfigError::QueryFile {
            path: cfg_path.to_path_buf(),
            context,
            message,
        };
        for s in &mut self.scenarios {
            resolve_query_file(&mut s.request, base_dir)
                .map_err(|m| wrap(format!("scenario {:?}", s.name), m))?;
        }
        for (i, h) in self.data.harvest.iter_mut().enumerate() {
            resolve_query_file(&mut h.request, base_dir)
                .map_err(|m| wrap(format!("data.harvest[{i}]"), m))?;
        }
        for p in self.data.pools.values_mut() {
            if p.pool_type == "file" && !p.path.is_empty() && !Path::new(&p.path).is_absolute() {
                p.path = base_dir.join(&p.path).to_string_lossy().into_owned();
            }
        }
        if let Some(r) = &mut self.replay {
            if !r.source.is_empty() && !Path::new(&r.source).is_absolute() {
                r.source = base_dir.join(&r.source).to_string_lossy().into_owned();
            }
        }
        for p in &mut self.plugins {
            if p.is_path() && !Path::new(&p.name).is_absolute() {
                p.name = base_dir.join(&p.name).to_string_lossy().into_owned();
            }
        }
        Ok(())
    }

    fn apply_defaults(&mut self) {
        let t = &mut self.target;
        if t.timeout.as_std().is_zero() {
            t.timeout = ConfigDuration(Duration::from_secs(10));
        }
        t.keep_alive.get_or_insert(true);
        if t.max_idle_conns == 0 {
            t.max_idle_conns = 10000;
        }
        if t.read_buffer_bytes == 0 {
            t.read_buffer_bytes = 4096;
        }
        if t.write_buffer_bytes == 0 {
            t.write_buffer_bytes = 4096;
        }
        let protocol = t.protocol;

        let l = &mut self.load;
        // Replay paces from the log, so the load-profile defaults would
        // only trip the "cannot be combined with replay" validation.
        if self.replay.is_none() {
            if l.profile.is_empty() {
                l.profile = "poisson".into();
            }
            // Not for a profile that ignores them, so validation can tell a
            // value the user set from a default.
            let reads_rate = matches!(l.profile.as_str(), "constant" | "poisson");
            if l.rate == 0.0 && l.ramp.to == 0.0 && reads_rate {
                l.rate = 200.0;
            }
            if l.duration.as_std().is_zero() && l.profile != "steps" {
                l.duration = ConfigDuration(Duration::from_secs(30));
            }
        }
        if l.workers == 0 {
            l.workers = 10;
        }
        if l.max_workers == 0 {
            l.max_workers = 100_000;
        }
        if l.seed == 0 {
            l.seed = wall_clock_seed();
        }

        if let Some(r) = &mut self.replay {
            if r.format.is_empty() {
                r.format = if r.source.to_ascii_lowercase().ends_with(".har") {
                    "har"
                } else {
                    "json"
                }
                .into();
            }
            if r.on_unmatched.is_empty() {
                r.on_unmatched = "skip".into();
            }
            let f = &mut r.fields;
            for (field, default) in [
                (&mut f.ts, "ts"),
                (&mut f.method, "method"),
                (&mut f.path, "path"),
                (&mut f.operation, "operation"),
            ] {
                if field.is_empty() {
                    *field = default.into();
                }
            }
        }

        self.checks
            .graphql_errors
            .get_or_insert(protocol == Protocol::Graphql);

        let r = &mut self.report;
        if r.dir.is_empty() {
            r.dir = "reports".into();
        }
        r.keep_raw.get_or_insert(true);
        r.per_operation.get_or_insert(true);
        r.live_stats
            .get_or_insert(ConfigDuration(Duration::from_secs(10)));

        for s in &mut self.scenarios {
            if s.request.method.is_empty() {
                s.request.method = "GET".into();
            }
        }
        for p in &mut self.plugins {
            if p.timeout.as_std().is_zero() {
                p.timeout = ConfigDuration(Duration::from_secs(600));
            }
        }
    }

    /// Returns every validation problem (empty means valid).
    fn validate(&self) -> Vec<String> {
        let mut errs: Vec<String> = Vec::new();
        let t = &self.target;

        // A plugin may still set it; `plugin::Plugins::setup` checks that.
        if t.url.is_empty() && self.plugins.is_empty() {
            errs.push("target.url is required".into());
        }
        errs.extend(t.check_address());
        if t.max_idle_conns < 0 {
            errs.push(format!(
                "target.max_idle_conns must be >= 0, got {}",
                t.max_idle_conns
            ));
        }
        // Go also checks target.protocol here; in Rust an unknown protocol
        // is rejected at parse time by the `Protocol` enum.
        let a = &t.auth;
        match a.auth_type.as_str() {
            "" | "none" => {}
            "bearer" | "header" => {
                if a.token_env.is_empty() {
                    errs.push(format!(
                        "target.auth.token_env is required for auth type {:?}",
                        a.auth_type
                    ));
                }
                if a.auth_type == "header" && a.header.is_empty() {
                    errs.push("target.auth.header is required for auth type header".into());
                } else if a.auth_type == "header" {
                    if let Err(e) = http::HeaderName::from_bytes(a.header.as_bytes()) {
                        errs.push(format!("target.auth.header {:?}: {e}", a.header));
                    }
                }
            }
            "basic" => {
                if a.username_env.is_empty() || a.password_env.is_empty() {
                    errs.push(
                        "target.auth.username_env and password_env are required for basic auth"
                            .into(),
                    );
                }
            }
            other => errs.push(format!(
                "target.auth.type {other:?} not supported (none|bearer|basic|header)"
            )),
        }

        let l = &self.load;
        if let Some(r) = &self.replay {
            validate_load_for_replay(l, &mut errs);
            validate_replay(r, &self.scenarios, t.protocol, &mut errs);
        } else {
            match l.profile.as_str() {
                "constant" | "poisson" => {
                    let dur = l.duration.as_std();
                    if !positive_finite(l.rate) {
                        errs.push(format!(
                            "load.rate must be > 0 and finite for profile {:?}",
                            l.profile
                        ));
                    } else if l.profile == "constant"
                        && fires_nothing(l.rate * dur.as_secs_f64())
                    {
                        errs.push(format!(
                            "load.rate × load.duration fires no requests for profile {:?} \
                             ({} rps for {dur:?}); raise either",
                            l.profile, l.rate
                        ));
                    }
                }
                "ramp" => {
                    let (from, to) = (l.ramp.from, l.ramp.to);
                    if !(from.is_finite() && from >= 0.0 && positive_finite(to)) {
                        errs.push("load.ramp.from/to must be set for profile ramp \
                                   (finite, from >= 0, to > 0)".into());
                    }
                    if l.rate != 0.0 {
                        errs.push("load.rate (--rate) is not used by profile ramp; \
                                   set load.ramp.from/to".into());
                    }
                }
                "steps" => {
                    if l.steps.is_empty() {
                        errs.push("load.steps must be non-empty for profile steps".into());
                    }
                    if l.rate != 0.0 {
                        errs.push("load.rate (--rate) is not used by profile steps; \
                                   each step sets its rate".into());
                    }
                    if !l.duration.as_std().is_zero() {
                        errs.push("load.duration (--duration) is not used by profile steps; \
                                   each step sets its duration".into());
                    }
                    for (i, s) in l.steps.iter().enumerate() {
                        let dur = s.duration.as_std();
                        if !positive_finite(s.rate) || dur.is_zero() {
                            errs.push(format!(
                                "load.steps[{i}]: rate and duration must be > 0 and finite"
                            ));
                        } else if fires_nothing(s.rate * dur.as_secs_f64()) {
                            errs.push(format!(
                                "load.steps[{i}]: {} rps for {dur:?} fires no requests",
                                s.rate
                            ));
                        }
                    }
                }
                other => errs.push(format!(
                    "load.profile {other:?} not supported (constant|poisson|ramp|steps)"
                )),
            }
            if !l.steps.is_empty() && matches!(l.profile.as_str(), "constant" | "poisson" | "ramp") {
                errs.push(format!(
                    "load.steps is not used by profile {}; \
                     set load.profile to steps or remove load.steps",
                    l.profile
                ));
            }
        }

        if self.scenarios.is_empty() {
            errs.push("at least one scenario is required".into());
        }
        if self.replay.is_some() && self.scenarios.iter().all(|s| s.matcher.is_none()) {
            errs.push("at least one scenario needs a match rule for replay".into());
        }
        // What a `{{placeholder}}` can name: a pool, or a harvest extract key.
        let pools: std::collections::HashSet<&str> = self
            .data
            .pools
            .keys()
            .chain(self.data.harvest.iter().flat_map(|h| h.extract.keys()))
            .map(String::as_str)
            .collect();
        let mut seen = std::collections::HashSet::new();
        for (i, s) in self.scenarios.iter().enumerate() {
            if s.name.is_empty() {
                errs.push(format!("scenarios[{i}]: name is required"));
                continue;
            }
            if !seen.insert(s.name.as_str()) {
                errs.push(format!("scenarios[{i}]: duplicate name {:?}", s.name));
            }
            if self.replay.is_none() && !positive_finite(s.weight) {
                errs.push(format!("scenario {:?}: weight must be > 0 and finite", s.name));
            }
            if self.replay.is_some() {
                if let Some(m) = &s.matcher {
                    validate_match(&s.name, m, t.protocol, &mut errs);
                }
            }
            let ctx = format!("scenario {:?}", s.name);
            check_headers(&format!("{ctx}: request.headers"), &s.request.headers, &mut errs);
            for (k, v) in &s.request.headers {
                check_refs(&format!("{ctx}: request.headers {k:?}"), v, &pools, &mut errs);
            }
            match t.protocol {
                Protocol::Graphql => {
                    if s.request.query.is_empty() {
                        errs.push(format!(
                            "scenario {:?}: request.query or request.query_file is required for graphql",
                            s.name
                        ));
                    }
                    if !s.request.path.is_empty() {
                        errs.push(format!(
                            "scenario {:?}: request.path is a REST field; protocol is graphql",
                            s.name
                        ));
                    }
                    let vars = format!("{ctx}: request.variables");
                    for v in s.request.variables.values() {
                        check_value_refs(&vars, v, &pools, &mut errs);
                    }
                }
                Protocol::Rest => {
                    if s.request.path.is_empty() {
                        errs.push(format!(
                            "scenario {:?}: request.path is required for rest",
                            s.name
                        ));
                    }
                    check_rest_request(&ctx, &s.request, &mut errs);
                    check_refs(&format!("{ctx}: request.path"), &s.request.path, &pools, &mut errs);
                    check_refs(&format!("{ctx}: request.body"), &s.request.body, &pools, &mut errs);
                    if !s.request.query.is_empty() || !s.request.query_file.is_empty() {
                        errs.push(format!(
                            "scenario {:?}: request.query/query_file are GraphQL fields; protocol is rest",
                            s.name
                        ));
                    }
                }
            }
        }

        // Finite weights can still overflow the mix's cumulative total.
        let total: f64 = self.scenarios.iter().map(|s| s.weight).sum();
        if self.replay.is_none()
            && self.scenarios.iter().all(|s| positive_finite(s.weight))
            && !total.is_finite()
        {
            errs.push("scenarios: the total weight overflows; use smaller weights".into());
        }

        for (name, p) in &self.data.pools {
            match p.pool_type.as_str() {
                "list" => {
                    if p.values.is_empty() {
                        errs.push(format!("pool {name:?}: list pool needs values"));
                    }
                }
                "file" => {
                    if p.path.is_empty() {
                        errs.push(format!("pool {name:?}: file pool needs path"));
                    }
                    if !matches!(p.as_type.as_str(), "" | "string" | "int") {
                        errs.push(format!(
                            "pool {name:?}: file as {:?} not supported (string|int)",
                            p.as_type
                        ));
                    }
                }
                "range" => {
                    if p.min == 0 && p.max == 0 {
                        errs.push(format!("pool {name:?}: range pool needs min and max"));
                    } else if p.max < p.min {
                        errs.push(format!("pool {name:?}: range max < min"));
                    }
                }
                "uuid" | "sequence" => {}
                "timestamp" => {
                    if !matches!(p.as_type.as_str(), "" | "rfc3339" | "unix" | "unix_ms") {
                        errs.push(format!(
                            "pool {name:?}: timestamp as {:?} not supported (rfc3339|unix|unix_ms)",
                            p.as_type
                        ));
                    }
                }
                other => errs.push(format!(
                    "pool {name:?}: type {other:?} not supported \
                     (list|file|range|uuid|sequence|timestamp)"
                )),
            }
            // A field another pool type reads is silently ignored otherwise.
            let used: &[&str] = match p.pool_type.as_str() {
                "list" => &["values"],
                "file" => &["path", "as"],
                "range" => &["min", "max"],
                "sequence" => &["start"],
                "timestamp" => &["as"],
                "uuid" => &[],
                _ => continue,
            };
            let stray: Vec<&str> = [
                ("values", !p.values.is_empty()),
                ("path", !p.path.is_empty()),
                ("min", p.min != 0),
                ("max", p.max != 0),
                ("start", p.start.is_some()),
                ("as", !p.as_type.is_empty()),
            ]
            .into_iter()
            .filter(|(field, set)| *set && !used.contains(field))
            .map(|(field, _)| field)
            .collect();
            if !stray.is_empty() {
                let verb = if stray.len() == 1 { "is" } else { "are" };
                errs.push(format!(
                    "pool {name:?}: {} {verb} not used by type {:?}",
                    stray.join(", "),
                    p.pool_type
                ));
            }
        }
        for (i, h) in self.data.harvest.iter().enumerate() {
            if h.extract.is_empty() {
                errs.push(format!("data.harvest[{i}]: extract map is required"));
            }
            if t.protocol == Protocol::Graphql && h.request.query.is_empty() {
                errs.push(format!(
                    "data.harvest[{i}]: request.query or request.query_file is required for graphql"
                ));
            }
            if t.protocol == Protocol::Rest && h.request.path.is_empty() {
                errs.push(format!(
                    "data.harvest[{i}]: request.path is required for rest"
                ));
            }
            let ctx = format!("data.harvest[{i}]");
            if t.protocol == Protocol::Rest {
                check_rest_request(&ctx, &h.request, &mut errs);
            }
            check_headers(&format!("{ctx}: request.headers"), &h.request.headers, &mut errs);
        }
        let bad: Vec<String> = self
            .checks
            .statuses
            .iter()
            .filter(|s| !(100..=599).contains(*s))
            .map(i64::to_string)
            .collect();
        if !bad.is_empty() {
            errs.push(format!(
                "checks.status must hold HTTP status codes (100-599), got {}",
                bad.join(", ")
            ));
        }
        let s = &self.slos;
        if !(0.0..=1.0).contains(&s.success_rate) {
            errs.push(format!(
                "slos.success_rate must be a fraction from 0 to 1 (e.g. 0.995), got {}",
                s.success_rate
            ));
        }
        if !(s.throughput_min >= 0.0 && s.throughput_min.is_finite()) {
            errs.push(format!(
                "slos.throughput_min must be >= 0, got {}",
                s.throughput_min
            ));
        }
        for (i, p) in self.plugins.iter().enumerate() {
            let name_char = |c: char| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-';
            if !p.is_path() && (p.name.is_empty() || !p.name.chars().all(name_char)) {
                errs.push(format!(
                    "plugins[{i}]: use {:?} must be a plugin name (a-z, 0-9, -) or a path with a slash",
                    p.name
                ));
            }
        }
        if let Some(every) = self.report.live_stats.map(|d| d.as_std()) {
            if !every.is_zero() && every < Duration::from_millis(100) {
                errs.push(format!(
                    "report.live_stats must be 0s (off) or at least 100ms, got {every:?}"
                ));
            }
        }
        errs
    }
}

/// Header names and values as the encoders will parse them; values are not
/// echoed, since they may be credentials.
fn check_headers(ctx: &str, headers: &BTreeMap<String, String>, errs: &mut Vec<String>) {
    for (k, v) in headers {
        if let Err(e) = http::HeaderName::from_bytes(k.as_bytes()) {
            errs.push(format!("{ctx} {k:?}: {e}"));
        } else if let Err(e) = http::HeaderValue::from_str(v) {
            errs.push(format!("{ctx} {k:?}: {e}"));
        }
    }
}

/// A REST path is appended to `target.url` as is, and the method is sent
/// upper-cased (an empty one, in a harvest request, means GET).
fn check_rest_request(ctx: &str, rc: &RequestConfig, errs: &mut Vec<String>) {
    if !rc.path.is_empty() && !rc.path.starts_with('/') {
        errs.push(format!("{ctx}: request.path must start with /"));
    }
    let method = rc.method.to_ascii_uppercase();
    if !method.is_empty() && http::Method::from_bytes(method.as_bytes()).is_err() {
        errs.push(format!(
            "{ctx}: request.method {:?} is not a valid HTTP method",
            rc.method
        ));
    }
}

/// Every `{{name}}` in `s` names a known pool, scanned as
/// `data::render_string` renders it.
fn check_refs(ctx: &str, s: &str, pools: &std::collections::HashSet<&str>, errs: &mut Vec<String>) {
    let mut rest = s;
    while let Some(start) = rest.find("{{") {
        let Some(end) = rest[start..].find("}}") else {
            errs.push(format!("{ctx}: unterminated {{{{"));
            return;
        };
        let name = rest[start + 2..start + end].trim();
        if !pools.contains(name) {
            errs.push(format!("{ctx}: unknown pool {name:?}"));
        }
        rest = &rest[start + end + 2..];
    }
}

/// [`check_refs`] for every string inside GraphQL variables.
fn check_value_refs(
    ctx: &str,
    v: &serde_json::Value,
    pools: &std::collections::HashSet<&str>,
    errs: &mut Vec<String>,
) {
    match v {
        serde_json::Value::String(s) => check_refs(ctx, s, pools, errs),
        serde_json::Value::Array(a) => {
            a.iter().for_each(|v| check_value_refs(ctx, v, pools, errs))
        }
        serde_json::Value::Object(m) => {
            m.values().for_each(|v| check_value_refs(ctx, v, pools, errs))
        }
        _ => {}
    }
}

fn positive_finite(x: f64) -> bool {
    x.is_finite() && x > 0.0
}

/// Whether constant pacing expected to send `expected` requests sends none:
/// it puts the first hit at `1/rate` and never fires one due exactly at the
/// deadline. (Poisson and ramp pacers fire their first hit at once.)
fn fires_nothing(expected: f64) -> bool {
    expected <= 1.0
}

/// Parse an RFC3339 timestamp (any offset) into UTC. Err is the message only.
pub(crate) fn parse_rfc3339(s: &str) -> Result<chrono::DateTime<chrono::Utc>, String> {
    chrono::DateTime::parse_from_rfc3339(s)
        .map(|d| d.with_timezone(&chrono::Utc))
        .map_err(|e| format!("{s:?} is not an RFC3339 timestamp: {e}"))
}

/// Replay paces from the log; any explicit load pacing is a conflict.
fn validate_load_for_replay(l: &LoadConfig, errs: &mut Vec<String>) {
    let conflicts = [
        ("profile", !l.profile.is_empty()),
        ("rate", l.rate != 0.0),
        ("duration", !l.duration.as_std().is_zero()),
        ("warmup", !l.warmup.as_std().is_zero()),
        ("ramp", l.ramp.from != 0.0 || l.ramp.to != 0.0),
        ("steps", !l.steps.is_empty()),
    ];
    for (field, set) in conflicts {
        if set {
            errs.push(format!(
                "load.{field} cannot be combined with replay (replay paces from the log)"
            ));
        }
    }
}

fn validate_replay(
    r: &ReplayConfig,
    scenarios: &[Scenario],
    protocol: Protocol,
    errs: &mut Vec<String>,
) {
    if r.source.is_empty() {
        errs.push("replay.source is required".into());
    }
    if !matches!(r.format.as_str(), "json" | "har") {
        errs.push(format!(
            "replay.format {:?} not supported (json|har)",
            r.format
        ));
    }
    if !(r.speed.is_finite() && r.speed > 0.0) {
        errs.push("replay.speed must be > 0".into());
    }
    if r.copies == 0 {
        errs.push("replay.copies must be > 0".into());
    }
    if !matches!(r.on_unmatched.as_str(), "skip" | "fail") {
        errs.push(format!(
            "replay.on_unmatched {:?} not supported (skip|fail)",
            r.on_unmatched
        ));
    }
    if let Some(w) = &r.window {
        match (parse_rfc3339(&w.start), parse_rfc3339(&w.end)) {
            (Ok(start), Ok(end)) => {
                if start >= end {
                    errs.push("replay.window.start must be before end".into());
                }
            }
            _ => errs.push("replay.window.start/end must both be RFC3339 timestamps".into()),
        }
    }
    // Identical rules always collide; rules that merely overlap (globs, an
    // omitted method) are caught against the log as ReplayError::Ambiguous.
    let mut rules: BTreeMap<(String, String), &str> = BTreeMap::new();
    for s in scenarios {
        let rule = match (&s.matcher, protocol) {
            (Some(m), Protocol::Graphql) if !m.operation.is_empty() => {
                (m.operation.clone(), String::new())
            }
            (Some(m), Protocol::Rest) if !m.path.is_empty() => {
                (m.method.to_ascii_uppercase(), m.path.clone())
            }
            _ => continue,
        };
        match rules.get(&rule) {
            Some(first) => errs.push(format!(
                "scenario {:?}: same match rule as scenario {first:?}; make the match rules disjoint",
                s.name
            )),
            None => {
                rules.insert(rule, &s.name);
            }
        }
    }
}

fn validate_match(name: &str, m: &MatchConfig, protocol: Protocol, errs: &mut Vec<String>) {
    match protocol {
        Protocol::Graphql => {
            if m.operation.is_empty() {
                errs.push(format!(
                    "scenario {name:?}: match.operation is required for graphql"
                ));
            }
            if !m.method.is_empty() || !m.path.is_empty() {
                errs.push(format!(
                    "scenario {name:?}: match.method/path are REST fields; protocol is graphql"
                ));
            }
        }
        Protocol::Rest => {
            if !m.path.starts_with('/') {
                errs.push(format!(
                    "scenario {name:?}: match.path is required for rest and must start with /"
                ));
            }
            if !m.operation.is_empty() {
                errs.push(format!(
                    "scenario {name:?}: match.operation is a GraphQL field; protocol is rest"
                ));
            }
        }
    }
}

fn wall_clock_seed() -> i64 {
    let n = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(1);
    // Never 0 (0 means "derive").
    i64::try_from(n).unwrap_or(i64::MAX).max(1)
}

/// Inline `query_file` contents into `query`. Err is the message only.
fn resolve_query_file(rc: &mut RequestConfig, base_dir: &Path) -> Result<(), String> {
    if rc.query_file.is_empty() {
        return Ok(());
    }
    if !rc.query.is_empty() {
        return Err("query and query_file are mutually exclusive".into());
    }
    let p = Path::new(&rc.query_file);
    let full = if p.is_absolute() {
        p.to_path_buf()
    } else {
        base_dir.join(p)
    };
    let raw = std::fs::read_to_string(&full).map_err(|e| format!("query_file: {e}"))?;
    let q = raw.trim();
    if q.is_empty() {
        return Err(format!("query_file {} is empty", rc.query_file));
    }
    rc.query = q.to_string();
    Ok(())
}

#[cfg(test)]
mod tests;
