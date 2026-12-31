use super::*;
use clap::Parser;
use std::path::{Path, PathBuf};
use std::time::Duration;

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(name)
}

/// Write `yaml` to a fresh temp dir and load it.
fn load_str(yaml: &str) -> Result<Config, ConfigError> {
    let dir = tempdir(yaml);
    load_config_file(&dir.join("c.yaml"))
}

fn tempdir(yaml: &str) -> PathBuf {
    use std::sync::atomic::{AtomicUsize, Ordering};
    static N: AtomicUsize = AtomicUsize::new(0);
    let dir = std::env::temp_dir().join(format!(
        "redliner-cfg-{}-{}",
        std::process::id(),
        N.fetch_add(1, Ordering::SeqCst)
    ));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("c.yaml"), yaml).unwrap();
    dir
}

fn err_text(r: Result<Config, ConfigError>) -> String {
    r.expect_err("expected an error").to_string()
}

const GQL_HEAD: &str = "target:\n  url: http://x/graphql\n";
const ONE_GQL: &str = "scenarios:\n  - {name: a, weight: 1, request: {query: q}}\n";

#[test]
fn defaults_applied() {
    let c = load_config_file(&fixture("minimal.yaml")).unwrap();
    assert_eq!(c.target.protocol, Protocol::Graphql);
    assert_eq!(c.target.timeout.as_std(), Duration::from_secs(10));
    assert_eq!(c.target.keep_alive, Some(true));
    assert_eq!(c.target.max_idle_conns, 10000);
    assert_eq!(c.target.read_buffer_bytes, 4096);
    assert_eq!(c.target.write_buffer_bytes, 4096);
    assert_eq!(c.load.profile, "poisson");
    assert_eq!(c.load.rate, 200.0);
    assert_eq!(c.load.duration.as_std(), Duration::from_secs(30));
    assert_eq!(c.load.workers, 10);
    assert_eq!(c.load.max_workers, 100_000);
    assert_ne!(c.load.seed, 0);
    assert_eq!(c.checks.graphql_errors, Some(true));
    assert_eq!(c.report.dir, "reports");
    assert_eq!(c.report.keep_raw, Some(true));
    assert_eq!(c.report.per_operation, Some(true));
    assert_eq!(c.report.live_stats, Some(ConfigDuration(Duration::from_secs(10))));
    assert_eq!(c.scenarios[0].request.method, "GET");
}

#[test]
fn slos_reject_out_of_range_thresholds() {
    // A percentage where a fraction belongs would fail every run.
    let y = format!("{GQL_HEAD}slos:\n  success_rate: 99.5\n  throughput_min: -1\n{ONE_GQL}");
    let e = err_text(load_str(&y));
    assert!(
        e.contains("slos.success_rate must be a fraction from 0 to 1 (e.g. 0.995), got 99.5"),
        "{e}"
    );
    assert!(e.contains("slos.throughput_min must be >= 0, got -1"), "{e}");
}

#[test]
fn slos_accept_the_edges() {
    let y = format!("{GQL_HEAD}slos:\n  success_rate: 1\n  throughput_min: 0\n{ONE_GQL}");
    assert!(load_str(&y).is_ok());
}

#[test]
fn slos_p999_parses() {
    let c = load_str(&format!("{GQL_HEAD}slos:\n  p999: 2s\n{ONE_GQL}")).unwrap();
    assert_eq!(c.slos.p999.as_std(), Duration::from_secs(2));
}

#[test]
fn live_stats_zero_turns_it_off() {
    let c = load_str(&format!("{GQL_HEAD}report:\n  live_stats: 0s\n{ONE_GQL}")).unwrap();
    assert_eq!(c.report.live_stats, Some(ConfigDuration(Duration::ZERO)));
}

#[test]
fn live_stats_below_100ms_rejected() {
    let y = format!("{GQL_HEAD}report:\n  live_stats: 50ms\n{ONE_GQL}");
    assert!(err_text(load_str(&y))
        .contains("report.live_stats must be 0s (off) or at least 100ms, got 50ms"));
}

#[test]
fn rest_disables_graphql_errors_check_by_default() {
    let c = load_str(
        "target:\n  url: http://x\n  protocol: rest\nscenarios:\n  - {name: a, weight: 1, request: {path: /a}}\n",
    )
    .unwrap();
    assert_eq!(c.checks.graphql_errors, Some(false));
}

#[test]
fn explicit_tristate_false_preserved() {
    let y = format!(
        "{GQL_HEAD}  keep_alive: false\nreport: {{keep_raw: false, per_operation: false}}\n{ONE_GQL}"
    );
    let c = load_str(&y).unwrap();
    assert_eq!(c.target.keep_alive, Some(false));
    assert_eq!(c.report.keep_raw, Some(false));
    assert_eq!(c.report.per_operation, Some(false));
}

#[test]
fn unknown_key_rejected() {
    let y = "targett:\n  url: http://x\nscenarios: []\n";
    assert!(matches!(load_str(y), Err(ConfigError::Parse { .. })));
}

#[test]
fn parse_error_cause_is_printed_once() {
    // run.rs prints the whole chain (`{e:#}`); the YAML message must not
    // appear in both the error's Display and its source.
    let e = load_str("targett:\n  url: http://x\n").unwrap_err();
    let chain = format!("{:#}", anyhow::Error::from(e));
    assert_eq!(chain.matches("unknown field `targett`").count(), 1, "{chain}");
    assert!(chain.starts_with("parse "), "{chain}");
}

#[test]
fn unknown_nested_key_rejected() {
    let y = format!("{GQL_HEAD}  timeoutt: 5s\n{ONE_GQL}");
    assert!(matches!(load_str(&y), Err(ConfigError::Parse { .. })));
}

#[test]
fn missing_url_fails() {
    assert!(err_text(load_str(ONE_GQL)).contains("target.url is required"));
}

#[test]
fn rest_scenario_requires_path() {
    let y = "target:\n  url: http://x\n  protocol: rest\nscenarios:\n  - {name: a, weight: 1, request: {method: GET}}\n";
    assert!(err_text(load_str(y)).contains("scenario \"a\": request.path is required for rest"));
}

#[test]
fn graphql_scenario_requires_query() {
    let y = format!("{GQL_HEAD}scenarios:\n  - {{name: a, weight: 1, request: {{}}}}\n");
    assert!(err_text(load_str(&y))
        .contains("scenario \"a\": request.query or request.query_file is required for graphql"));
}

#[test]
fn wrong_protocol_fields_rejected() {
    let y = format!(
        "{GQL_HEAD}scenarios:\n  - {{name: a, weight: 1, request: {{query: q, path: /p}}}}\n"
    );
    assert!(err_text(load_str(&y)).contains("request.path is a REST field; protocol is graphql"));
    let y = "target:\n  url: http://x\n  protocol: rest\nscenarios:\n  - {name: a, weight: 1, request: {path: /p, query: q}}\n";
    assert!(err_text(load_str(y))
        .contains("request.query/query_file are GraphQL fields; protocol is rest"));
}

#[test]
fn query_file_resolves_relative_to_config() {
    let c = load_config_file(&fixture("query_file.yaml")).unwrap();
    assert_eq!(c.scenarios[0].request.query, "query Q { hello }");
}

#[test]
fn query_and_query_file_mutually_exclusive() {
    let y = format!(
        "{GQL_HEAD}scenarios:\n  - {{name: a, weight: 1, request: {{query: q, query_file: q.graphql}}}}\n"
    );
    let e = load_str(&y).unwrap_err();
    assert!(matches!(e, ConfigError::QueryFile { .. }));
    assert!(e
        .to_string()
        .contains("query and query_file are mutually exclusive"));
}

#[test]
fn empty_query_file_fails() {
    let dir = tempdir(&format!(
        "{GQL_HEAD}scenarios:\n  - {{name: a, weight: 1, request: {{query_file: e.graphql}}}}\n"
    ));
    std::fs::write(dir.join("e.graphql"), "  \n").unwrap();
    let e = load_config_file(&dir.join("c.yaml")).unwrap_err();
    assert!(e.to_string().contains("query_file e.graphql is empty"));
}

#[test]
fn missing_query_file_fails() {
    let y = format!(
        "{GQL_HEAD}scenarios:\n  - {{name: a, weight: 1, request: {{query_file: nope.graphql}}}}\n"
    );
    assert!(matches!(load_str(&y), Err(ConfigError::QueryFile { .. })));
}

#[test]
fn file_pool_path_resolves_relative_to_config() {
    let y = format!(
        "{GQL_HEAD}data:\n  pools:\n    ids: {{type: file, path: ids.txt}}\n{ONE_GQL}"
    );
    let dir = tempdir(&y);
    let c = load_config_file(&dir.join("c.yaml")).unwrap();
    assert_eq!(Path::new(&c.data.pools["ids"].path), dir.join("ids.txt"));
}

#[test]
fn validation_errors_are_aggregated() {
    let y = "target:\n  auth: {type: bogus}\nload: {profile: wat}\n";
    let t = err_text(load_str(y));
    assert!(t.contains("invalid config:\n  - target.url is required"));
    assert!(t.contains("target.auth.type \"bogus\" not supported (none|bearer|basic|header)"));
    assert!(t.contains("load.profile \"wat\" not supported (constant|poisson|ramp|steps)"));
    assert!(t.contains("at least one scenario is required"));
}

#[test]
fn auth_branches() {
    let y = format!("target:\n  url: http://x\n  auth: {{type: header}}\n{ONE_GQL}");
    let t = err_text(load_str(&y));
    assert!(t.contains("target.auth.token_env is required for auth type \"header\""));
    assert!(t.contains("target.auth.header is required for auth type header"));
    let y = format!("target:\n  url: http://x\n  auth: {{type: basic}}\n{ONE_GQL}");
    assert!(err_text(load_str(&y))
        .contains("target.auth.username_env and password_env are required for basic auth"));
}

#[test]
fn scenario_name_weight_duplicates() {
    let y = format!(
        "{GQL_HEAD}scenarios:\n  - {{weight: 1, request: {{query: q}}}}\n  - {{name: a, weight: 0, request: {{query: q}}}}\n  - {{name: a, weight: 1, request: {{query: q}}}}\n"
    );
    let t = err_text(load_str(&y));
    assert!(t.contains("scenarios[0]: name is required"));
    assert!(t.contains("scenario \"a\": weight must be > 0"));
    assert!(t.contains("scenarios[2]: duplicate name \"a\""));
}

/// Loads a GraphQL config whose `load:` is the flow mapping `load`.
fn with_load(load: &str) -> Result<Config, ConfigError> {
    load_str(&format!("{GQL_HEAD}load: {{{load}}}\n{ONE_GQL}"))
}

#[test]
fn non_finite_rates_are_rejected() {
    for rate in [".nan", ".inf"] {
        let t = err_text(with_load(&format!("profile: constant, rate: {rate}, duration: 1s")));
        assert!(t.contains("load.rate must be > 0 and finite"), "{rate}: {t}");
    }
    let t = err_text(with_load("profile: steps, steps: [{rate: .nan, duration: 1s}]"));
    assert!(t.contains("load.steps[0]: rate and duration must be > 0 and finite"), "{t}");
    let t = err_text(with_load("profile: ramp, ramp: {from: .nan, to: 10}, duration: 1s"));
    assert!(t.contains("load.ramp"), "{t}");
}

#[test]
fn load_that_fires_nothing_is_rejected() {
    for load in [
        "profile: constant, rate: 0.5, duration: 1s",
        "profile: constant, rate: 1, duration: 1s",
    ] {
        let t = err_text(with_load(load));
        assert!(t.contains("fires no requests"), "{load}: {t}");
    }
    let t = err_text(with_load(
        "profile: steps, steps: [{rate: 10, duration: 1s}, {rate: 0.5, duration: 1s}]",
    ));
    assert!(t.contains("load.steps[1]") && t.contains("fires no requests"), "{t}");
    assert!(!t.contains("load.steps[0]"), "{t}");
}

#[test]
fn poisson_and_ramp_fire_their_first_hit_at_once_so_are_accepted() {
    // Both pacers are behind schedule on the first call and fire immediately.
    for load in [
        "profile: poisson, rate: 0.5, duration: 1s",
        "profile: ramp, ramp: {from: 0, to: 0.5}, duration: 1s",
    ] {
        assert!(with_load(load).is_ok(), "{load}");
    }
}

#[test]
fn fractional_rates_that_fire_are_accepted() {
    for load in [
        "profile: constant, rate: 0.5, duration: 3s",
        "profile: poisson, rate: 0.5, duration: 2s",
        "profile: ramp, ramp: {from: 0.5, to: 2.5}, duration: 10s",
    ] {
        assert!(with_load(load).is_ok(), "{load}");
    }
}

#[test]
fn load_profiles_validated() {
    let t = err_text(load_str(&format!("{GQL_HEAD}load: {{profile: ramp}}\n{ONE_GQL}")));
    assert!(t.contains("load.ramp.from/to must be set for profile ramp"));
    let t = err_text(load_str(&format!("{GQL_HEAD}load: {{profile: steps}}\n{ONE_GQL}")));
    assert!(t.contains("load.steps must be non-empty for profile steps"));
    let t = err_text(load_str(&format!(
        "{GQL_HEAD}load: {{profile: steps, steps: [{{rate: 0, duration: 1s}}]}}\n{ONE_GQL}"
    )));
    assert!(t.contains("load.steps[0]: rate and duration must be > 0"));
    // steps profile does not get default rate/duration
    let c = load_str(&format!(
        "{GQL_HEAD}load: {{profile: steps, steps: [{{rate: 5, duration: 1s}}]}}\n{ONE_GQL}"
    ))
    .unwrap();
    assert_eq!(c.load.rate, 0.0);
    assert_eq!(c.load.duration.as_std(), Duration::ZERO);
}

#[test]
fn pools_and_harvest_validated() {
    let y = format!(
        "{GQL_HEAD}data:\n  pools:\n    a: {{type: list}}\n    b: {{type: file}}\n    c: {{type: range, min: 5, max: 1}}\n    d: {{type: nope}}\n  harvest:\n    - request: {{}}\n{ONE_GQL}"
    );
    let t = err_text(load_str(&y));
    assert!(t.contains("pool \"a\": list pool needs values"));
    assert!(t.contains("pool \"b\": file pool needs path"));
    assert!(t.contains("pool \"c\": range max < min"));
    assert!(t.contains(
        "pool \"d\": type \"nope\" not supported (list|file|range|uuid|sequence|timestamp)"
    ));
    assert!(t.contains("data.harvest[0]: extract map is required"));
    assert!(t
        .contains("data.harvest[0]: request.query or request.query_file is required for graphql"));
}

#[test]
fn generator_pools_need_no_fields() {
    let y = format!(
        "{GQL_HEAD}data:\n  pools:\n    key: {{type: uuid}}\n    n: {{type: sequence, start: 100}}\n    \
         t: {{type: timestamp}}\n    ts: {{type: timestamp, as: unix_ms}}\n{ONE_GQL}"
    );
    let c = load_str(&y).unwrap();
    assert_eq!(c.data.pools["n"].start, Some(100));
    assert_eq!(c.data.pools["ts"].as_type, "unix_ms");
}

#[test]
fn timestamp_pool_format_validated() {
    let y = format!("{GQL_HEAD}data:\n  pools:\n    t: {{type: timestamp, as: iso}}\n{ONE_GQL}");
    let t = err_text(load_str(&y));
    assert!(
        t.contains("pool \"t\": timestamp as \"iso\" not supported (rfc3339|unix|unix_ms)"),
        "{t}"
    );
}

#[test]
fn slo_enforced() {
    assert!(!SloConfig::default().enforced());
    let s = SloConfig {
        p99: ConfigDuration(Duration::from_millis(5)),
        ..Default::default()
    };
    assert!(s.enforced());
    let s = SloConfig {
        success_rate: 0.99,
        ..Default::default()
    };
    assert!(s.enforced());
}

#[test]
fn durations_and_slos_parse() {
    let y = format!(
        "{GQL_HEAD}load: {{warmup: 3s}}\nslos: {{p95: 250ms, success_rate: 0.995}}\n{ONE_GQL}"
    );
    let c = load_str(&y).unwrap();
    assert_eq!(c.load.warmup.as_std(), Duration::from_secs(3));
    assert_eq!(c.slos.p95.as_std(), Duration::from_millis(250));
    assert!(c.slos.enforced());
}

// ---- replay mode ----

const REPLAY_GQL: &str = "replay: {source: log.jsonl}\nscenarios:\n  - {name: a, request: {query: q}, match: {operation: a}}\n";

#[test]
fn replay_defaults_applied() {
    let y = format!("{GQL_HEAD}{REPLAY_GQL}");
    let c = load_str(&y).unwrap();
    let r = c.replay.expect("replay block");
    assert_eq!(r.speed, 1.0);
    assert_eq!(r.copies, 1);
    assert_eq!(r.on_unmatched, "skip");
    assert_eq!(r.format, "json");
    assert_eq!(r.fields.ts, "ts");
    assert_eq!(r.fields.method, "method");
    assert_eq!(r.fields.path, "path");
    assert_eq!(r.fields.operation, "operation");
    assert!(r.window.is_none());
    assert_eq!(c.load.profile, "");
    assert_eq!(c.load.workers, 10);
    assert_eq!(c.load.max_workers, 100_000);
    assert_ne!(c.load.seed, 0);
    assert!(Path::new(&r.source).is_absolute(), "{}", r.source);
    assert!(r.source.ends_with("log.jsonl"), "{}", r.source);
}

#[test]
fn replay_har_format_inferred() {
    let y = format!(
        "{GQL_HEAD}replay: {{source: x.har}}\nscenarios:\n  - {{name: a, request: {{query: q}}, match: {{operation: a}}}}\n"
    );
    let c = load_str(&y).unwrap();
    assert_eq!(c.replay.unwrap().format, "har");
}

#[test]
fn replay_rejects_load_pacing() {
    let y = format!("{GQL_HEAD}load: {{profile: constant, rate: 5}}\n{REPLAY_GQL}");
    let e = err_text(load_str(&y));
    assert!(
        e.contains("load.profile cannot be combined with replay (replay paces from the log)"),
        "{e}"
    );
    assert!(
        e.contains("load.rate cannot be combined with replay (replay paces from the log)"),
        "{e}"
    );
}

#[test]
fn replay_requires_a_match_rule() {
    let y = format!("{GQL_HEAD}replay: {{source: log.jsonl}}\n{ONE_GQL}");
    let e = err_text(load_str(&y));
    assert!(
        e.contains("at least one scenario needs a match rule for replay"),
        "{e}"
    );
}

#[test]
fn replay_graphql_match_needs_operation() {
    let y = format!(
        "{GQL_HEAD}replay: {{source: log.jsonl}}\nscenarios:\n  - {{name: a, request: {{query: q}}, match: {{path: /x}}}}\n"
    );
    let e = err_text(load_str(&y));
    assert!(
        e.contains("scenario \"a\": match.operation is required for graphql"),
        "{e}"
    );
    assert!(
        e.contains("scenario \"a\": match.method/path are REST fields; protocol is graphql"),
        "{e}"
    );
}

#[test]
fn replay_rest_match_needs_path() {
    let head = "target:\n  url: http://x\n  protocol: rest\nreplay: {source: log.jsonl}\n";
    let y = format!(
        "{head}scenarios:\n  - {{name: a, request: {{path: /a}}, match: {{operation: op}}}}\n"
    );
    let e = err_text(load_str(&y));
    assert!(
        e.contains("scenario \"a\": match.path is required for rest and must start with /"),
        "{e}"
    );
    assert!(
        e.contains("scenario \"a\": match.operation is a GraphQL field; protocol is rest"),
        "{e}"
    );
    let y = format!(
        "{head}scenarios:\n  - {{name: a, request: {{path: /a}}, match: {{path: users}}}}\n"
    );
    assert!(
        err_text(load_str(&y)).contains("match.path is required for rest and must start with /")
    );
    let y = format!(
        "{head}scenarios:\n  - {{name: a, request: {{path: /a}}, match: {{method: GET, path: /a}}}}\n"
    );
    load_str(&y).unwrap();
}

#[test]
fn replay_rejects_bad_knobs() {
    let scen = "scenarios:\n  - {name: a, request: {query: q}, match: {operation: a}}\n";
    let bad = |replay: &str| err_text(load_str(&format!("{GQL_HEAD}replay: {replay}\n{scen}")));

    let e = bad("{source: l.jsonl, speed: -1}");
    assert!(e.contains("replay.speed must be > 0"), "{e}");
    let e = bad("{source: l.jsonl, on_unmatched: maybe}");
    assert!(
        e.contains("replay.on_unmatched \"maybe\" not supported (skip|fail)"),
        "{e}"
    );
    let e = bad("{source: l.jsonl, format: xml}");
    assert!(
        e.contains("replay.format \"xml\" not supported (json|har)"),
        "{e}"
    );
    let e = bad("{speed: 2}");
    assert!(e.contains("replay.source is required"), "{e}");
    let e = bad("{source: l.jsonl, window: {start: x, end: y}}");
    assert!(
        e.contains("replay.window.start/end must both be RFC3339 timestamps"),
        "{e}"
    );
    let e = bad("{source: l.jsonl, window: {start: '2026-01-01T00:00:00Z'}}");
    assert!(
        e.contains("replay.window.start/end must both be RFC3339 timestamps"),
        "{e}"
    );
    let e = bad(
        "{source: l.jsonl, window: {start: '2026-01-02T00:00:00Z', end: '2026-01-01T00:00:00Z'}}",
    );
    assert!(e.contains("replay.window.start must be before end"), "{e}");
    load_str(&format!(
        "{GQL_HEAD}replay: {{source: l.jsonl, window: {{start: '2026-01-01T00:00:00Z', end: '2026-01-02T00:00:00+01:00'}}}}\n{scen}"
    ))
    .unwrap();
}

#[test]
fn replay_zero_speed_or_copies_rejected() {
    // `0` must not silently become the default `1`, from YAML or a flag.
    let scen = "scenarios:\n  - {name: a, request: {query: q}, match: {operation: a}}\n";
    let e = err_text(load_str(&format!(
        "{GQL_HEAD}replay: {{source: l.jsonl, speed: 0, copies: 0}}\n{scen}"
    )));
    assert!(e.contains("replay.speed must be > 0"), "{e}");
    assert!(e.contains("replay.copies must be > 0"), "{e}");
    let dir = tempdir(&format!("{GQL_HEAD}{REPLAY_GQL}"));
    let e = load_config_file_with(&dir.join("c.yaml"), |c| {
        let r = c.replay.as_mut().expect("replay block");
        r.speed = 0.0;
        r.copies = 0;
    })
    .unwrap_err()
    .to_string();
    assert!(e.contains("replay.speed must be > 0"), "{e}");
    assert!(e.contains("replay.copies must be > 0"), "{e}");
}

#[test]
fn replay_rejects_duplicate_match_rules() {
    let y = format!(
        "{GQL_HEAD}replay: {{source: l.jsonl}}\nscenarios:\n  - {{name: a, request: {{query: q}}, match: {{operation: Op}}}}\n  - {{name: b, request: {{query: q}}, match: {{operation: Op}}}}\n"
    );
    let e = err_text(load_str(&y));
    assert!(
        e.contains("scenario \"b\": same match rule as scenario \"a\"; make the match rules disjoint"),
        "{e}"
    );
    let head = "target:\n  url: http://x\n  protocol: rest\nreplay: {source: l.jsonl}\nscenarios:\n";
    let rest = |m1: &str, m2: &str| {
        load_str(&format!(
            "{head}  - {{name: a, request: {{path: /a}}, match: {m1}}}\n  - {{name: b, request: {{path: /a}}, match: {m2}}}\n"
        ))
    };
    let e = err_text(rest("{method: GET, path: /x}", "{method: get, path: /x}"));
    assert!(e.contains("scenario \"b\": same match rule as scenario \"a\""), "{e}");
    // Overlapping but not identical rules are only caught against the log.
    rest("{path: /x}", "{method: GET, path: /x}").unwrap();
    rest("{method: GET, path: /x}", "{method: POST, path: /x}").unwrap();
}

#[test]
fn profile_mode_ignores_match_blocks() {
    let y = format!(
        "{GQL_HEAD}load: {{profile: constant, rate: 5, duration: 1s}}\nscenarios:\n  - {{name: a, weight: 1, request: {{query: q}}, match: {{operation: a}}}}\n"
    );
    let c = load_str(&y).unwrap();
    assert!(c.replay.is_none());
    assert_eq!(c.scenarios[0].matcher.as_ref().unwrap().operation, "a");
}

#[test]
fn replay_override_reports_profile_conflict_not_missing_match() {
    // A constant-profile config whose scenario already has a `match` block:
    // injecting a replay source via overrides must fail only for the profile
    // conflict, pinning that the match rule is recognized (Review Focus #5).
    let dir = tempdir(&format!(
        "{GQL_HEAD}load: {{profile: constant, rate: 5, duration: 1s}}\nscenarios:\n  - {{name: a, weight: 1, request: {{query: q}}, match: {{operation: a}}}}\n"
    ));
    let e = load_config_file_with(&dir.join("c.yaml"), |c| {
        c.replay.get_or_insert_with(Default::default).source = "x.jsonl".into();
    })
    .unwrap_err()
    .to_string();
    assert!(
        e.contains("load.profile cannot be combined with replay"),
        "{e}"
    );
    assert!(!e.contains("needs a match rule"), "{e}");
}

#[test]
fn replay_source_absolute_kept() {
    let y = format!(
        "{GQL_HEAD}replay: {{source: /var/log/x.jsonl}}\nscenarios:\n  - {{name: a, request: {{query: q}}, match: {{operation: a}}}}\n"
    );
    assert_eq!(
        load_str(&y).unwrap().replay.unwrap().source,
        "/var/log/x.jsonl"
    );
}

#[test]
fn insecure_tls_is_off_unless_set() {
    let c = load_str(&format!("{GQL_HEAD}{ONE_GQL}")).unwrap();
    assert!(!c.target.insecure_tls);
    let c = load_str(&format!("{GQL_HEAD}  insecure_tls: true\n{ONE_GQL}")).unwrap();
    assert!(c.target.insecure_tls);
}

#[test]
fn target_url_credentials_rejected() {
    // They would land in run_manifest.json, results.jsonl and the banner.
    for url in ["http://alice:pw@127.0.0.1:18080", "http://alice@h/graphql", "ftp://alice:pw@h"] {
        let t = err_text(load_str(&format!("target:\n  url: {url}\n{ONE_GQL}")));
        assert!(
            t.contains(&format!("target.url: {URL_CREDENTIALS}")),
            "{url}: {t}"
        );
        assert!(!t.contains("alice"), "the URL is not echoed: {t}");
    }
    // A URL that fails to parse is not echoed either when it may hold credentials.
    let t = err_text(load_str(&format!("target:\n  url: http://alice:pw@h:99999\n{ONE_GQL}")));
    assert!(t.contains("target.url: invalid port number"), "{t}");
    assert!(!t.contains("alice") && !t.contains("pw@"), "the URL is not echoed: {t}");
}

#[test]
fn target_url_must_be_http_or_https() {
    let t = err_text(load_str(&format!("target:\n  url: localhost:8080\n{ONE_GQL}")));
    assert!(t.contains("target.url \"localhost:8080\": only http and https are supported"), "{t}");
    let t = err_text(load_str(&format!("target:\n  url: /graphql\n{ONE_GQL}")));
    assert!(t.contains("target.url \"/graphql\": relative URL without a base"), "{t}");
    load_str(&format!("target:\n  url: HTTPS://h/graphql?x=1\n{ONE_GQL}")).unwrap();
}

const REST_HEAD: &str = "target:\n  url: http://x\n  protocol: rest\n";

#[test]
fn rest_target_url_with_a_query_or_fragment_rejected() {
    // Scenario paths are appended to target.url: "http://x/api?v=2" with the
    // path /items requested /api?v=2/items.
    for url in ["http://x/api?v=2", "http://x/api?", "http://x/api#top", "http://x?key=s3cret#top"] {
        let y = format!(
            "target:\n  url: '{url}'\n  protocol: rest\nscenarios:\n  - {{name: a, weight: 1, request: {{path: /items}}}}\n"
        );
        let t = err_text(load_str(&y));
        assert!(
            t.contains(
                "target.url: a query string or fragment is not supported for protocol rest; \
                 put query parameters in the scenario request.path"
            ),
            "{url}: {t}"
        );
        assert!(!t.contains("s3cret"), "the URL is not echoed: {t}");
    }
    // The base path alone is fine, and so is the query in the scenario path.
    let y = "target:\n  url: http://x/api/\n  protocol: rest\nscenarios:\n  - {name: a, weight: 1, request: {path: '/items?v=2'}}\n";
    load_str(y).unwrap();
    // GraphQL sends everything to target.url and joins its ?op= tag with &.
    load_str(&format!("target:\n  url: http://x/graphql?tenant=t1\n{ONE_GQL}")).unwrap();
}

#[test]
fn rest_paths_must_start_with_a_slash() {
    // Appended to target.url as is: "products/1" would request http://xproducts/1.
    let y = format!(
        "{REST_HEAD}data:\n  harvest:\n    - {{request: {{path: items}}, extract: {{ids: '[].id'}}}}\n\
         scenarios:\n  - {{name: a, weight: 1, request: {{path: products/1}}}}\n"
    );
    let t = err_text(load_str(&y));
    assert!(t.contains("scenario \"a\": request.path must start with /"), "{t}");
    assert!(t.contains("data.harvest[0]: request.path must start with /"), "{t}");
}

#[test]
fn rest_methods_must_be_valid() {
    let y = format!(
        "{REST_HEAD}data:\n  harvest:\n    - {{request: {{method: 'GE T', path: /i}}, extract: {{ids: '[].id'}}}}\n\
         scenarios:\n  - {{name: a, weight: 1, request: {{method: 'G E T', path: /a}}}}\n  - {{name: b, weight: 1, request: {{method: purge, path: /b}}}}\n"
    );
    let t = err_text(load_str(&y));
    assert!(t.contains("scenario \"a\": request.method \"G E T\" is not a valid HTTP method"), "{t}");
    assert!(t.contains("data.harvest[0]: request.method \"GE T\" is not a valid HTTP method"), "{t}");
    assert!(!t.contains("scenario \"b\""), "an extension method is fine: {t}");
}

#[test]
fn header_names_and_values_validated() {
    let y = "target:\n  url: http://x\n  protocol: rest\n  headers: {'Bad Header': v, X-Ok: \"a\\nb\"}\n  \
             auth: {type: header, token_env: T, header: 'X Key'}\n\
             data:\n  harvest:\n    - {request: {path: /i, headers: {'h(': v}}, extract: {ids: '[].id'}}\n\
             scenarios:\n  - {name: a, weight: 1, request: {path: /a, headers: {'X:Y': v, X-Tpl: \"{{ids}}\\r\"}}}\n";
    let t = err_text(load_str(y));
    for want in [
        "target.headers \"Bad Header\": invalid HTTP header name",
        "target.headers \"X-Ok\": failed to parse header value",
        "target.auth.header \"X Key\": invalid HTTP header name",
        "data.harvest[0]: request.headers \"h(\": invalid HTTP header name",
        "scenario \"a\": request.headers \"X:Y\": invalid HTTP header name",
        "scenario \"a\": request.headers \"X-Tpl\": failed to parse header value",
    ] {
        assert!(t.contains(want), "{want}: {t}");
    }
}

#[test]
fn placeholders_must_name_a_pool() {
    let y = format!(
        "{GQL_HEAD}data:\n  pools:\n    ids: {{type: range, min: 1, max: 9}}\n  harvest:\n    \
         - {{request: {{query: q}}, extract: {{skus: 'data.items[].sku'}}}}\n\
         scenarios:\n  - {{name: a, weight: 1, request: {{query: q, variables: {{id: '{{{{ids}}}}', in: {{s: ['x-{{{{ skus }}}}', '{{{{nope}}}}']}}, b: 'a {{{{ids'}}}}}}\n"
    );
    let t = err_text(load_str(&y));
    assert!(t.contains("scenario \"a\": request.variables: unknown pool \"nope\""), "{t}");
    assert!(t.contains("scenario \"a\": request.variables: unterminated {{"), "{t}");
    assert!(!t.contains("\"ids\"") && !t.contains("\"skus\""), "pools and harvest keys resolve: {t}");

    let y = format!(
        "{REST_HEAD}scenarios:\n  - {{name: a, weight: 1, request: {{path: '/p/{{{{p}}}}', body: '{{{{b}}}}', headers: {{X-H: '{{{{h}}}}'}}}}}}\n"
    );
    let t = err_text(load_str(&y));
    for want in [
        "scenario \"a\": request.path: unknown pool \"p\"",
        "scenario \"a\": request.body: unknown pool \"b\"",
        "scenario \"a\": request.headers \"X-H\": unknown pool \"h\"",
    ] {
        assert!(t.contains(want), "{want}: {t}");
    }
}

#[test]
fn graphql_header_placeholders_must_name_a_pool() {
    // Only REST headers were checked: a typo passed --validate, then every
    // hit failed with "build error: unknown pool typo".
    let y = format!(
        "{GQL_HEAD}data:\n  pools:\n    ids: {{type: range, min: 1, max: 9}}\n\
         scenarios:\n  - {{name: Q, weight: 1, request: {{query: q, headers: {{X-Id: '{{{{typo}}}}', X-Ok: 'id-{{{{ids}}}}'}}}}}}\n"
    );
    let t = err_text(load_str(&y));
    assert!(t.contains("scenario \"Q\": request.headers \"X-Id\": unknown pool \"typo\""), "{t}");
    assert!(!t.contains("\"X-Ok\""), "a known pool resolves: {t}");
}

#[test]
fn file_pool_as_validated() {
    // Anything but `int` used to mean string, so `as: Int` fed strings to Int! variables.
    let y = format!(
        "{GQL_HEAD}data:\n  pools:\n    f: {{type: file, path: f.txt, as: Int}}\n    \
         g: {{type: file, path: g.txt, as: string}}\n    h: {{type: file, path: h.txt, as: int}}\n{ONE_GQL}"
    );
    let t = err_text(load_str(&y));
    assert!(t.contains("pool \"f\": file as \"Int\" not supported (string|int)"), "{t}");
    assert!(!t.contains("pool \"g\"") && !t.contains("pool \"h\""), "{t}");
}

#[test]
fn pool_fields_of_another_type_rejected() {
    let y = format!(
        "{GQL_HEAD}data:\n  pools:\n    l: {{type: list, values: [1], as: int}}\n    \
         s: {{type: sequence, min: 5, values: [1]}}\n    u: {{type: uuid, start: 1}}\n    \
         r: {{type: range, min: 1, max: 2, path: x}}\n    ok: {{type: range, min: -5, max: 0}}\n{ONE_GQL}"
    );
    let t = err_text(load_str(&y));
    for want in [
        "pool \"l\": as is not used by type \"list\"",
        "pool \"s\": values, min are not used by type \"sequence\"",
        "pool \"u\": start is not used by type \"uuid\"",
        "pool \"r\": path is not used by type \"range\"",
    ] {
        assert!(t.contains(want), "{want}: {t}");
    }
    assert!(!t.contains("pool \"ok\""), "{t}");
}

#[test]
fn range_pool_needs_bounds() {
    // Without min and max it validated and always yielded 0.
    let y = format!("{GQL_HEAD}data:\n  pools:\n    r: {{type: range}}\n{ONE_GQL}");
    let t = err_text(load_str(&y));
    assert!(t.contains("pool \"r\": range pool needs min and max"), "{t}");
}

#[test]
fn negative_max_idle_conns_rejected() {
    // -1 became 0 (no pooling) while 0 means the 10000 default.
    let t = err_text(load_str(&format!("{GQL_HEAD}  max_idle_conns: -1\n{ONE_GQL}")));
    assert!(t.contains("target.max_idle_conns must be >= 0, got -1"), "{t}");
}

#[test]
fn weight_defaults_to_one() {
    let c = load_str(&format!("{GQL_HEAD}scenarios:\n  - {{name: a, request: {{query: q}}}}\n")).unwrap();
    assert_eq!(c.scenarios[0].weight, 1.0);
}

#[test]
fn weights_must_be_positive_and_finite() {
    for w in ["0", "-1", ".nan", ".inf"] {
        let y = format!("{GQL_HEAD}scenarios:\n  - {{name: a, weight: {w}, request: {{query: q}}}}\n");
        let t = err_text(load_str(&y));
        assert!(t.contains("scenario \"a\": weight must be > 0 and finite"), "{w}: {t}");
    }
    // Finite weights whose sum is not: the mix would never pick the last one.
    let y = format!(
        "{GQL_HEAD}scenarios:\n  - {{name: a, weight: 1e308, request: {{query: q}}}}\n  \
         - {{name: b, weight: 1e308, request: {{query: q}}}}\n"
    );
    let t = err_text(load_str(&y));
    assert!(t.contains("scenarios: the total weight overflows; use smaller weights"), "{t}");
}

#[test]
fn check_statuses_must_be_http_codes() {
    // They were truncated `as u16`: 65736 meant 200 and -1 meant 65535.
    let y = format!("{GQL_HEAD}checks: {{status: [200, 65736, -1, 99, 600, 599, 100]}}\n{ONE_GQL}");
    let t = err_text(load_str(&y));
    assert!(
        t.contains("checks.status must hold HTTP status codes (100-599), got 65736, -1, 99, 600"),
        "{t}"
    );
}

#[test]
fn rate_and_duration_unused_by_the_profile_rejected() {
    // --rate/--duration with a steps or ramp profile used to be ignored.
    let steps = "profile: steps, steps: [{rate: 5, duration: 1s}]";
    let t = err_text(with_load(&format!("{steps}, rate: 50, duration: 1m")));
    assert!(t.contains("load.rate (--rate) is not used by profile steps; each step sets its rate"), "{t}");
    assert!(
        t.contains("load.duration (--duration) is not used by profile steps; each step sets its duration"),
        "{t}"
    );
    let dir = tempdir(&format!("{GQL_HEAD}load: {{profile: ramp, ramp: {{from: 1, to: 5}}}}\n{ONE_GQL}"));
    let t = load_config_file_with(&dir.join("c.yaml"), |c| {
        crate::cli::Args::parse_from(["redliner", "--rate", "9", "--duration", "5s"]).run.apply_overrides(c)
    })
    .unwrap_err()
    .to_string();
    assert!(t.contains("load.rate (--rate) is not used by profile ramp; set load.ramp.from/to"), "{t}");
    assert!(!t.contains("load.duration"), "ramp runs for load.duration: {t}");
    // Empty steps or ramp still get only their own error, not a defaulted rate's.
    let t = err_text(with_load("profile: steps"));
    assert!(!t.contains("load.rate") && !t.contains("load.duration ("), "{t}");
    let t = err_text(with_load("profile: ramp"));
    assert!(!t.contains("load.rate"), "{t}");
}

#[test]
fn steps_left_under_another_profile_rejected() {
    // They were ignored, and with no load.duration they also kept it from
    // being defaulted: the run then fired nothing.
    for (profile, rest) in [
        ("constant", "rate: 100"),
        ("poisson", "rate: 100"),
        ("ramp", "ramp: {from: 1, to: 50}"),
    ] {
        let steps = "steps: [{rate: 5, duration: 1s}]";
        for load in [
            format!("profile: {profile}, {rest}, {steps}"),
            format!("profile: {profile}, {rest}, duration: 10s, {steps}"),
        ] {
            let t = err_text(with_load(&load));
            assert!(
                t.contains(&format!(
                    "load.steps is not used by profile {profile}; \
                     set load.profile to steps or remove load.steps"
                )),
                "{load}: {t}"
            );
            // The only problem: load.duration is defaulted all the same.
            assert_eq!(t.matches("\n  - ").count(), 1, "{load}: {t}");
        }
        // Without the steps load.duration is defaulted, even from an explicit
        // 0s, so a valid config never paces one of these profiles for 0s.
        for duration in ["", ", duration: 0s"] {
            let c = with_load(&format!("profile: {profile}, {rest}{duration}")).unwrap();
            assert_eq!(c.load.duration.as_std(), Duration::from_secs(30), "{profile}{duration}");
        }
    }
    // No profile means poisson, and the steps keep neither default away: a
    // "load.rate must be > 0" beside this error would point the wrong way.
    match with_load("steps: [{rate: 5, duration: 1s}]") {
        Err(ConfigError::Invalid { errors, .. }) => assert_eq!(
            errors,
            ["load.steps is not used by profile poisson; \
              set load.profile to steps or remove load.steps"]
        ),
        other => panic!("expected one validation error, got {other:?}"),
    }
    // The steps profile is the one that reads them.
    let t = err_text(with_load("profile: steps"));
    assert!(!t.contains("load.steps is not used"), "{t}");
}

/// `configs/` holds one directory per example, each with its `redliner.yaml`
/// and the files that config names beside it.
#[test]
fn example_configs_each_have_their_own_directory() {
    let configs = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../configs");
    let mut loaded = 0;
    for entry in std::fs::read_dir(&configs).unwrap() {
        let path = entry.unwrap().path();
        assert!(path.is_dir(), "{} is outside an example directory", path.display());
        load_config_file(&path.join("redliner.yaml")).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
        loaded += 1;
    }
    assert!(loaded >= 3, "only {loaded} example configs");
}

#[test]
fn plugins_parse_default_and_resolve() {
    let yaml = format!(
        "plugins:\n  - use: k3s\n    with: {{service: api, port: 8080}}\n  - use: ./p/notify.sh\n    timeout: 30s\n{ONE_GQL}"
    );
    let dir = tempdir(&yaml);
    let c = load_config_file(&dir.join("c.yaml")).unwrap();
    assert_eq!(c.plugins[0].name, "k3s");
    assert_eq!(c.plugins[0].with["port"], 8080);
    assert_eq!(c.plugins[0].timeout.as_std(), Duration::from_secs(600));
    assert_eq!(Path::new(&c.plugins[1].name), dir.join("./p/notify.sh"));
    assert_eq!(c.plugins[1].timeout.as_std(), Duration::from_secs(30));
    // A plugin may set it later.
    assert_eq!(c.target.url, "");
}

#[test]
fn a_plugin_name_is_a_name_or_a_path() {
    for name in ["''", "'K3s'", "'a b'", "'..'"] {
        let msg = err_text(load_str(&format!("{GQL_HEAD}{ONE_GQL}plugins: [{{use: {name}}}]\n")));
        assert!(msg.contains("plugins[0]: use"), "{name}: {msg}");
    }
    let e = load_str(&format!("{GQL_HEAD}{ONE_GQL}plugins: [{{use: a, wiht: {{}}}}]\n")).unwrap_err();
    let msg = format!("{:#}", anyhow::Error::from(e));
    assert!(msg.contains("wiht"), "{msg}");
}

#[test]
fn a_config_without_plugins_is_written_without_the_key() {
    // An older image loads what `redliner kube` sends it.
    let c = load_str(&format!("{GQL_HEAD}{ONE_GQL}")).unwrap();
    assert!(serde_json::to_value(&c).unwrap().get("plugins").is_none());
}
