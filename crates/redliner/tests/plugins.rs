//! Plugins on a local run: the real binary against small shell-script plugins
//! that record how they are called.
#![cfg(unix)]

use std::io::{Read, Write};
use std::net::TcpListener;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::Value;

/// A directory with a config, plugins and a target, all unique to one test.
struct Env {
    dir: PathBuf,
    url: String,
    /// The header block of each request the target got.
    heads: Arc<Mutex<Vec<String>>>,
}

impl Env {
    fn new(test: &str) -> Self {
        Self::slow(test, Duration::ZERO)
    }

    /// The target answers every request after `delay`.
    fn slow(test: &str, delay: Duration) -> Self {
        let dir = std::env::temp_dir().join(format!("redliner-plugins-{test}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("bin")).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let heads: Arc<Mutex<Vec<String>>> = Arc::default();
        let seen = heads.clone();
        std::thread::spawn(move || {
            for mut sock in listener.incoming().flatten() {
                let seen = seen.clone();
                std::thread::spawn(move || {
                    let (mut data, mut buf) = (Vec::new(), [0u8; 4096]);
                    while !data.windows(4).any(|w| w == b"\r\n\r\n") {
                        match sock.read(&mut buf) {
                            Ok(n) if n > 0 => data.extend_from_slice(&buf[..n]),
                            _ => return,
                        }
                    }
                    seen.lock().unwrap().push(String::from_utf8_lossy(&data).into_owned());
                    std::thread::sleep(delay);
                    let _ = sock.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok");
                });
            }
        });
        Env { dir, url, heads }
    }

    /// Writes a plugin that logs each call and its stdin, then runs `body`.
    fn script(&self, file: &str, name: &str, body: &str) {
        let path = self.dir.join(file);
        let log = self.dir.display();
        let text = format!(
            "#!/bin/sh\necho \"{name} $1\" >> '{log}/calls'\ncat > '{log}/{name}-'\"$1\".json\n{body}\n"
        );
        std::fs::write(&path, text).unwrap();
        std::fs::set_permissions(&path, PermissionsExt::from_mode(0o755)).unwrap();
    }

    /// A plugin found on PATH as `use: <name>`.
    fn plugin(&self, name: &str, body: &str) {
        self.script(&format!("bin/redliner-plugin-{name}"), name, body);
    }

    /// The body of a plugin whose setup returns this env's target.
    fn returns_url(&self) -> String {
        format!(r#"[ "$1" = setup ] && echo '{{"target":{{"url":"{}"}}}}'; exit 0"#, self.url)
    }

    /// A 300ms REST run without a target URL, plus `extra` YAML.
    fn config(&self, extra: &str) {
        let target = if extra.contains("target:") { "" } else { "target: {protocol: rest}\n" };
        let yaml = format!(
            "{target}load: {{profile: constant, rate: 50, duration: 300ms}}\nreport: {{dir: '{}/reports'}}\n\
             scenarios:\n  - {{name: a, weight: 1, request: {{path: /x}}}}\n{extra}",
            self.dir.display()
        );
        std::fs::write(self.dir.join("c.yaml"), yaml).unwrap();
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut c = Command::new(env!("CARGO_BIN_EXE_redliner"));
        let path = format!("{}:{}", self.dir.join("bin").display(), std::env::var("PATH").unwrap());
        // From another directory, so paths can only resolve through the config's.
        c.arg("--config").arg(self.dir.join("c.yaml")).args(args).current_dir("/").env("PATH", path);
        c.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
        // A group of its own, so a test can press Ctrl-C the way a terminal does.
        c.process_group(0);
        c
    }

    fn run(&self, args: &[&str]) -> (Option<i32>, String) {
        finish(self.command(args).output().unwrap())
    }

    fn calls(&self) -> Vec<String> {
        let calls = std::fs::read_to_string(self.dir.join("calls")).unwrap_or_default();
        calls.lines().map(String::from).collect()
    }

    /// Without the `load` calls of several plugins, whose order varies.
    fn calls_but_load(&self) -> Vec<String> {
        self.calls().into_iter().filter(|c| !c.ends_with(" load")).collect()
    }

    /// What `name` was sent on stdin for `event`.
    fn sent(&self, name: &str, event: &str) -> Value {
        let path = self.dir.join(format!("{name}-{event}.json"));
        serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap()
    }

    fn hits(&self) -> usize {
        self.heads.lock().unwrap().len()
    }

    fn manifest(&self) -> Value {
        let path = self.dir.join("reports/latest/run_manifest.json");
        serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
    }

    fn wait(&self, what: &str, ready: impl Fn() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(20);
        while !ready() {
            assert!(Instant::now() < deadline, "never saw {what}: {:?}", self.calls());
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn wait_call(&self, call: &str) {
        self.wait(call, || self.calls().iter().any(|c| c == call));
    }
}

fn finish(out: Output) -> (Option<i32>, String) {
    (out.status.code(), String::from_utf8_lossy(&out.stderr).into_owned())
}

/// Signals redliner's whole process group, as a terminal does.
fn signal(child: &Child, signal: &str) {
    let group = format!("-{}", child.id());
    assert!(Command::new("kill").args([signal, "--", &group]).status().unwrap().success());
}

const ONE: &str = "plugins:\n  - use: one\n";
const TWO: &str = "plugins:\n  - use: one\n  - use: two\n";

#[test]
fn plugins_wrap_the_run_in_order() {
    let env = Env::new("order");
    env.plugin("one", &format!(
        r#"pwd > '{dir}/cwd'; echo "hello from $1" >&2
        [ "$1" = setup ] && echo '{{"target":{{"url":"{url}"}},"state":{{"pid":"s3cr3t-state"}}}}'; exit 0"#,
        dir = env.dir.display(), url = env.url,
    ));
    env.script("two.sh", "two", "exit 0");
    env.config("plugins:\n  - use: one\n    with: {file: a.yaml, port: 80}\n  - use: ./two.sh\n");
    let (code, stderr) = env.run(&[]);
    assert_eq!(code, Some(0), "{stderr}");
    assert_eq!(
        env.calls_but_load(),
        ["one setup", "two setup", "one report", "two report", "two teardown", "one teardown"]
    );
    assert!(env.hits() > 5, "{}", env.hits());
    assert!(stderr.contains("[one] hello from setup\n"), "{stderr}");
    let cwd = std::fs::read_to_string(env.dir.join("cwd")).unwrap();
    assert_eq!(Path::new(cwd.trim()).canonicalize().unwrap(), env.dir.canonicalize().unwrap());

    let setup = env.sent("one", "setup");
    assert_eq!(setup["protocol"], 1);
    assert_eq!(setup["runner"], "local");
    assert_eq!(setup["with"], serde_json::json!({ "file": "a.yaml", "port": 80 }));
    assert_eq!((&setup["target"]["url"], &setup["state"]), (&Value::Null, &Value::Null));
    assert!(setup.get("kube").is_none(), "{setup}");
    // The next plugin can work on what the first one launched.
    assert_eq!(env.sent("two", "setup")["target"]["url"], env.url.as_str());

    let teardown = env.sent("one", "teardown");
    assert_eq!(teardown["state"]["pid"], "s3cr3t-state");
    assert_eq!(teardown["id"], setup["id"]);
    assert_ne!(env.sent("two", "setup")["id"], setup["id"]);
    let id = setup["id"].as_str().unwrap();
    assert!(id.chars().all(|c| c.is_ascii_digit() || c == '-') && id.len() < 40, "{id}");

    let report = env.sent("one", "report");
    assert_eq!((&report["exit_code"], &report["passed"]), (&0.into(), &true.into()));
    let dir = Path::new(report["report_dir"].as_str().unwrap());
    assert!(dir.is_absolute() && dir.join("metrics.json").is_file(), "{dir:?}");
    let (from, to) = (report["started_at"].as_str().unwrap(), report["finished_at"].as_str().unwrap());
    assert!(from.ends_with('Z') && from <= to, "{from} {to}");

    let manifest = env.manifest();
    assert_eq!(manifest["config"]["target"]["url"], env.url.as_str());
    assert_eq!(manifest["config"]["plugins"][0]["use"], "one");
    assert!(!manifest.to_string().contains("s3cr3t-state") && !stderr.contains("s3cr3t-state"));
}

#[test]
fn a_failed_setup_tears_down_what_was_started_and_fires_nothing() {
    let env = Env::new("setup-fails");
    env.plugin("one", &env.returns_url());
    env.plugin("two", r#"[ "$1" = setup ] && exit 7; exit 0"#);
    env.plugin("three", "exit 0");
    env.config("plugins:\n  - use: one\n  - use: two\n  - use: three\n");
    let (code, stderr) = env.run(&[]);
    assert_eq!(code, Some(2), "{stderr}");
    assert_eq!(env.calls(), ["one setup", "two setup", "two teardown", "one teardown"]);
    assert!(stderr.contains("plugin two: setup") && stderr.contains("exit status: 7"), "{stderr}");
    assert_eq!(env.sent("two", "teardown")["state"], Value::Null);
    assert_eq!(env.hits(), 0);
}

#[test]
fn a_bad_setup_reply_is_an_error() {
    for (test, reply, expected) in [
        ("json", "not json", "plugin one: setup reply"),
        ("field", r#"{"target":{"ulr":"http://h"}}"#, "unknown field `ulr`"),
        ("url", r#"{"target":{"url":"ftp://h"}}"#, "only http and https are supported"),
        ("header", r#"{"target":{"url":"http://h","headers":{"b d":"x"}}}"#, "b d"),
        ("none", "", "target.url"),
    ] {
        let env = Env::new(&format!("reply-{test}"));
        env.plugin("one", &format!("[ \"$1\" = setup ] && echo '{reply}'; exit 0"));
        env.config(ONE);
        let (code, stderr) = env.run(&[]);
        assert_eq!(code, Some(2), "{test}: {stderr}");
        assert!(stderr.contains(expected), "{test}: {stderr}");
        assert_eq!(env.calls(), ["one setup", "one teardown"], "{test}");
    }
}

#[test]
fn two_plugins_cannot_both_return_a_url() {
    let env = Env::new("two-urls");
    env.plugin("one", &env.returns_url());
    env.plugin("two", &env.returns_url());
    env.config(TWO);
    let (code, stderr) = env.run(&[]);
    assert_eq!(code, Some(2), "{stderr}");
    assert!(stderr.contains("plugin two") && stderr.contains("already"), "{stderr}");
    assert_eq!(env.hits(), 0);
}

#[test]
fn a_setup_that_hangs_times_out() {
    let env = Env::new("timeout");
    // The child must go too, not only the shell that waits for it.
    env.plugin("one", &format!(
        r#"[ "$1" = setup ] || exit 0; sleep 60 & echo $! > '{}/pid'; wait"#, env.dir.display()
    ));
    env.config("plugins:\n  - use: one\n    timeout: 500ms\n");
    let start = Instant::now();
    let (code, stderr) = env.run(&[]);
    assert_eq!(code, Some(2), "{stderr}");
    assert!(stderr.contains("plugin one: setup timed out after 500ms"), "{stderr}");
    assert!(start.elapsed() < Duration::from_secs(8), "{:?}", start.elapsed());
    assert_eq!(env.calls(), ["one setup", "one teardown"]);
    let pid = std::fs::read_to_string(env.dir.join("pid")).unwrap();
    env.wait("the child to die", || {
        !Command::new("kill").args(["-0", pid.trim()]).stderr(Stdio::null()).status().unwrap().success()
    });
}

#[test]
fn a_background_process_of_setup_does_not_hold_up_the_run() {
    let env = Env::new("background");
    env.plugin("one", &format!(
        r#"case $1 in
        setup) sleep 30 & echo '{{"target":{{"url":"{}"}},"state":'$!'}}' ;;
        teardown) kill "$(sed 's/.*"state":\([0-9]*\).*/\1/' '{}/one-teardown.json')" ;;
        esac"#, env.url, env.dir.display()
    ));
    env.config(ONE);
    let start = Instant::now();
    let (code, stderr) = env.run(&[]);
    assert_eq!(code, Some(0), "{stderr}");
    assert!(start.elapsed() < Duration::from_secs(15), "{:?}", start.elapsed());
    assert!(!stderr.contains("warning"), "{stderr}");
}

#[test]
fn the_command_line_beats_a_plugin_and_a_plugin_beats_the_config() {
    let env = Env::new("precedence");
    env.plugin("one", r#"[ "$1" = setup ] && echo '{"target":{"url":"http://127.0.0.1:1",
        "headers":{"X-Cli":"plugin","X-Conf":"plugin","X-Token":"hunter2"}}}'; exit 0"#);
    env.config(&format!("{ONE}target: {{protocol: rest, url: 'http://127.0.0.1:2', headers: {{x-conf: config, x-cli: config}}}}\n"));
    let (code, stderr) = env.run(&["--url", &env.url, "-H", "x-cli: flag"]);
    assert_eq!(code, Some(0), "{stderr}");
    assert_eq!(env.sent("one", "setup")["target"]["url"], env.url.as_str());
    let head = env.heads.lock().unwrap()[0].to_ascii_lowercase();
    for (line, n) in [("x-cli: flag", 1), ("x-cli:", 1), ("x-conf: plugin", 1), ("x-conf:", 1), ("x-token: hunter2", 1)] {
        assert_eq!(head.matches(line).count(), n, "{line}: {head}");
    }
    assert!(!env.manifest().to_string().contains("hunter2"));
}

#[test]
fn report_and_teardown_failures_only_warn() {
    let env = Env::new("late-failures");
    env.plugin("one", &env.returns_url());
    env.plugin("two", r#"[ "$1" = setup ] || exit 3"#);
    env.config(TWO);
    let (code, stderr) = env.run(&[]);
    assert_eq!(code, Some(0), "{stderr}");
    assert!(stderr.contains("warning: plugin two: report"), "{stderr}");
    let id = env.sent("two", "setup")["id"].as_str().unwrap().to_string();
    let warning = stderr.lines().find(|l| l.contains("warning: plugin two: teardown")).unwrap();
    assert!(warning.contains(&id), "{warning}");
    assert_eq!(env.calls().last().unwrap(), "one teardown");
}

#[test]
fn a_failed_slo_reaches_the_report_event() {
    let env = Env::new("slo");
    env.plugin("one", &env.returns_url());
    env.config(&format!("{ONE}slos: {{throughput_min: 100000}}\n"));
    assert_eq!(env.run(&[]).0, Some(1));
    let report = env.sent("one", "report");
    assert_eq!((&report["exit_code"], &report["passed"]), (&1.into(), &false.into()));
}

#[test]
fn a_load_that_errors_is_torn_down_without_a_report() {
    let env = Env::new("load-error");
    env.plugin("one", &env.returns_url());
    // The target's "ok" is not JSON, so the harvest fails.
    env.config(&format!("{ONE}data: {{harvest: [{{request: {{path: /ids}}, extract: {{id: 'items[].id'}}}}]}}\n"));
    let (code, stderr) = env.run(&[]);
    assert_eq!(code, Some(2), "{stderr}");
    assert_eq!(env.calls(), ["one setup", "one teardown"]);
}

#[test]
fn everything_checkable_fails_before_setup() {
    for (test, extra, expected) in [
        ("env", "target: {protocol: rest, auth: {type: bearer, token_env: RL_UNSET_VAR}}\n", "RL_UNSET_VAR"),
        ("pool", "data: {pools: {p: {type: file, path: nope.txt}}}\n", "nope.txt"),
        ("load", "load: {profile: constant, rate: -1}\n", "load.rate"),
    ] {
        let env = Env::new(&format!("early-{test}"));
        env.plugin("one", &env.returns_url());
        env.config("");
        let yaml = std::fs::read_to_string(env.dir.join("c.yaml")).unwrap();
        // The key a case sets replaces the base config's line for it.
        let yaml: String = yaml
            .lines()
            .filter(|l| !l.starts_with(extra.split(':').next().unwrap()))
            .map(|l| format!("{l}\n"))
            .collect();
        std::fs::write(env.dir.join("c.yaml"), format!("{yaml}{ONE}{extra}")).unwrap();
        let (code, stderr) = env.run(&[]);
        assert_eq!(code, Some(2), "{test}: {stderr}");
        assert!(stderr.contains(expected), "{test}: {stderr}");
        assert!(env.calls().is_empty(), "{test}: {:?}", env.calls());
    }
}

#[test]
fn validate_finds_plugins_but_never_runs_them() {
    let env = Env::new("validate");
    env.plugin("one", &env.returns_url());
    env.config(ONE);
    let (code, stderr) = env.run(&["--validate"]);
    assert_eq!(code, Some(0), "{stderr}");

    env.config("plugins:\n  - use: missing\n");
    let (code, stderr) = env.run(&["--validate"]);
    assert_eq!(code, Some(2));
    assert!(stderr.contains("redliner-plugin-missing is not on PATH"), "{stderr}");

    std::fs::write(env.dir.join("plain.sh"), "#!/bin/sh\n").unwrap();
    env.config("plugins:\n  - use: ./plain.sh\n");
    let (code, stderr) = env.run(&["--validate"]);
    assert_eq!(code, Some(2));
    assert!(stderr.contains("plain.sh") && stderr.contains("not an executable file"), "{stderr}");
    assert!(env.calls().is_empty(), "{:?}", env.calls());
}

#[test]
fn no_plugins_and_keep_env_skip_their_calls() {
    let env = Env::new("flags");
    env.plugin("one", &env.returns_url());
    env.config(ONE);
    let (code, stderr) = env.run(&["--keep-env"]);
    assert_eq!(code, Some(0), "{stderr}");
    assert_eq!(env.calls(), ["one setup", "one load", "one report"]);

    let (code, stderr) = env.run(&["--no-plugins", "--url", &env.url]);
    assert_eq!(code, Some(0), "{stderr}");
    let (code, stderr) = env.run(&["--no-plugins"]);
    assert_eq!(code, Some(2));
    assert!(stderr.contains("target.url is required"), "{stderr}");
    assert_eq!(env.calls().len(), 3);
}

#[test]
fn an_interrupt_during_setup_stops_it_and_tears_down() {
    for sig in ["-INT", "-TERM"] {
        let env = Env::new(&format!("stop-setup{sig}"));
        env.plugin("one", "[ \"$1\" = setup ] && sleep 60; exit 0");
        env.config(TWO);
        env.plugin("two", "exit 0");
        let start = Instant::now();
        let child = env.command(&[]).spawn().unwrap();
        env.wait_call("one setup");
        signal(&child, sig);
        let (code, stderr) = finish(child.wait_with_output().unwrap());
        assert_eq!(code, Some(130), "{sig}: {stderr}");
        assert_eq!(env.calls(), ["one setup", "one teardown"], "{sig}");
        assert!(start.elapsed() < Duration::from_secs(8), "{:?}", start.elapsed());
    }
}

/// The shell dies of SIGTERM at once; what it runs may need its time.
#[test]
fn what_a_stopped_setup_started_gets_time_to_clean_up() {
    let env = Env::new("grace");
    env.plugin("one", &format!(
        r#"[ "$1" = setup ] || exit 0
        sh -c 'trap "sleep 0.5; touch {dir}/cleaned; exit 0" TERM; touch {dir}/up; while :; do sleep 0.05; done' &
        wait"#,
        dir = env.dir.display(),
    ));
    env.config(ONE);
    let child = env.command(&[]).spawn().unwrap();
    env.wait("the child", || env.dir.join("up").exists());
    signal(&child, "-TERM");
    let (code, stderr) = finish(child.wait_with_output().unwrap());
    assert_eq!(code, Some(130), "{stderr}");
    assert!(env.dir.join("cleaned").exists(), "{stderr}");
}

#[test]
fn a_failed_setup_leaves_no_process_behind() {
    for (test, end) in [("exit", "exit 1"), ("reply", "echo nonsense; exit 0")] {
        let env = Env::new(&format!("orphan-{test}"));
        env.plugin("one", &format!(
            "[ \"$1\" = setup ] || exit 0\nsleep 60 >/dev/null 2>&1 &\necho $! > '{}/pid'\n{end}",
            env.dir.display()
        ));
        env.config(ONE);
        let (code, stderr) = env.run(&[]);
        assert_eq!(code, Some(2), "{test}: {stderr}");
        let pid = std::fs::read_to_string(env.dir.join("pid")).unwrap();
        let alive = Command::new("kill").args(["-0", pid.trim()]).stderr(Stdio::null()).status().unwrap().success();
        assert!(!alive, "{test}: {stderr}");
    }
}

#[test]
fn an_interrupt_during_harvest_stops_it_and_tears_down() {
    for sig in ["-INT", "-TERM"] {
        let env = Env::slow(&format!("stop-harvest{sig}"), Duration::from_secs(6));
        env.plugin("one", &env.returns_url());
        env.config(&format!(
            "{ONE}data: {{harvest: [{{request: {{method: GET, path: /ids}}, extract: {{ids: \"items[].id\"}}}}]}}\n"
        ));
        let child = env.command(&[]).spawn().unwrap();
        env.wait("the probe", || env.hits() > 0);
        let start = Instant::now();
        signal(&child, sig);
        let (code, stderr) = finish(child.wait_with_output().unwrap());
        assert_eq!(code, Some(130), "{sig}: {stderr}");
        assert_eq!(env.calls(), ["one setup", "one teardown"], "{sig}");
        assert!(start.elapsed() < Duration::from_secs(4), "{:?}", start.elapsed());
    }
}

#[test]
fn an_interrupt_during_the_load_reports_and_tears_down() {
    for sig in ["-INT", "-TERM"] {
        let env = Env::new(&format!("stop-load{sig}"));
        env.plugin("one", &env.returns_url());
        env.config(ONE);
        let child = env.command(&["--duration", "60s"]).spawn().unwrap();
        env.wait("traffic", || env.hits() > 3);
        signal(&child, sig);
        let (code, stderr) = finish(child.wait_with_output().unwrap());
        assert_eq!(code, Some(130), "{sig}: {stderr}");
        assert_eq!(env.calls(), ["one setup", "one load", "one report", "one teardown"], "{sig}");
        let report = env.sent("one", "report");
        assert_eq!((&report["exit_code"], &report["passed"]), (&130.into(), &false.into()));
        assert_eq!(env.manifest()["aborted"], true);
    }
}

#[test]
fn a_second_interrupt_skips_in_flight_requests_and_reports_but_not_teardown() {
    let env = Env::slow("second", Duration::from_secs(30));
    env.plugin("one", &env.returns_url());
    env.config(&format!("{ONE}target: {{protocol: rest, timeout: 40s}}\n"));
    let start = Instant::now();
    let child = env.command(&["--duration", "60s"]).spawn().unwrap();
    env.wait("traffic", || env.hits() > 3);
    signal(&child, "-INT");
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(env.calls(), ["one setup", "one load"], "in-flight requests are waited for first");
    signal(&child, "-INT");
    let (code, stderr) = finish(child.wait_with_output().unwrap());
    assert_eq!(code, Some(130), "{stderr}");
    assert_eq!(env.calls(), ["one setup", "one load", "one teardown"]);
    assert!(start.elapsed() < Duration::from_secs(20), "{:?}", start.elapsed());
}

#[test]
fn an_interrupt_during_report_skips_the_rest_and_tears_down() {
    let env = Env::new("stop-report");
    env.plugin("one", &format!("[ \"$1\" = report ] && sleep 60; {}", env.returns_url()));
    env.plugin("two", "exit 0");
    env.config(TWO);
    let child = env.command(&[]).spawn().unwrap();
    env.wait_call("one report");
    signal(&child, "-INT");
    let (code, stderr) = finish(child.wait_with_output().unwrap());
    assert_eq!(code, Some(130), "{stderr}");
    assert_eq!(
        env.calls_but_load(),
        ["one setup", "two setup", "one report", "two teardown", "one teardown"]
    );
}

#[test]
fn an_interrupt_during_teardown_lets_it_finish() {
    let env = Env::new("stop-teardown");
    let done = env.dir.join("done");
    env.plugin("one", &format!(
        "[ \"$1\" = teardown ] && sleep 1 && touch '{}'; {}", done.display(), env.returns_url()
    ));
    env.config(ONE);
    let child = env.command(&[]).spawn().unwrap();
    env.wait_call("one teardown");
    signal(&child, "-INT");
    let (code, stderr) = finish(child.wait_with_output().unwrap());
    assert_eq!(code, Some(130), "{stderr}");
    assert!(done.exists());
}

#[test]
fn a_third_interrupt_quits_at_once_and_says_what_is_left() {
    let env = Env::new("third");
    env.plugin("one", &format!("[ \"$1\" = teardown ] && sleep 20; {}", env.returns_url()));
    env.config(ONE);
    let start = Instant::now();
    let child = env.command(&[]).spawn().unwrap();
    env.wait_call("one teardown");
    for _ in 0..3 {
        signal(&child, "-INT");
        std::thread::sleep(Duration::from_millis(200));
    }
    let (code, stderr) = finish(child.wait_with_output().unwrap());
    assert_eq!(code, Some(130), "{stderr}");
    assert!(stderr.contains("may still be running"), "{stderr}");
    assert!(start.elapsed() < Duration::from_secs(15), "{:?}", start.elapsed());
}

#[test]
fn load_runs_alongside_the_load_and_ends_before_the_report() {
    let env = Env::new("load");
    // Outlasts the 300ms run.
    let body = format!(
        "[ \"$1\" = load ] && {{ sleep 0.8; echo 'env load done' >> '{}/calls'; }}\n{}",
        env.dir.display(),
        env.returns_url()
    );
    env.plugin("env", &body);
    env.plugin("second", "exit 0");
    env.config("plugins: [{use: env}, {use: second}]\n");
    let (code, stderr) = env.run(&[]);
    assert_eq!(code, Some(0), "{stderr}");
    let calls = env.calls();
    let at = |what: &str| calls.iter().position(|c| c == what).unwrap_or_else(|| panic!("no {what}: {calls:?}"));
    // Both at once: the second doesn't wait for the first.
    assert!(at("second setup") < at("env load") && at("second load") < at("env load done"), "{calls:?}");
    assert!(at("env load done") < at("env report"), "{calls:?}");
    assert_eq!(env.sent("env", "load")["target"]["url"], env.url);
}

#[test]
fn a_failed_load_call_only_warns() {
    let env = Env::new("load-fails");
    env.plugin("env", &format!("[ \"$1\" = load ] && exit 3\n{}", env.returns_url()));
    env.config("plugins: [{use: env}]\n");
    let (code, stderr) = env.run(&[]);
    assert_eq!(code, Some(0), "{stderr}");
    assert!(stderr.contains("warning: plugin env: load failed: exit status: 3"), "{stderr}");
    assert_eq!(env.calls(), ["env setup", "env load", "env report", "env teardown"]);
}

#[test]
fn an_interrupt_ends_the_load_calls() {
    let env = Env::new("load-int");
    env.plugin("env", &format!("[ \"$1\" = load ] && sleep 30\n{}", env.returns_url()));
    env.config("plugins: [{use: env}]\n");
    let child = env.command(&["--duration", "60s"]).spawn().unwrap();
    let start = Instant::now();
    while !env.calls().contains(&"env load".to_string()) {
        assert!(start.elapsed() < Duration::from_secs(20), "{:?}", env.calls());
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(Command::new("kill").args(["-INT", "--", &format!("-{}", child.id())]).status().unwrap().success());
    let (code, stderr) = finish(child.wait_with_output().unwrap());
    assert_eq!(code, Some(130), "{stderr}");
    assert!(start.elapsed() < Duration::from_secs(15), "{:?}", start.elapsed());
    assert_eq!(env.calls(), ["env setup", "env load", "env report", "env teardown"]);
}
