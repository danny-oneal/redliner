//! `redliner kube` against a fake `kubectl` that records what it is sent.
#![cfg(unix)]

use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

use serde_json::Value;

/// Logs each call, saves what `create` reads, and answers `get pods` with
/// `pod.json`. `logs -f` runs until the Job is deleted if `hang` exists, and
/// breaks off if `broken` does; with `stuck` it never ends. `get pods` fails once `logs` has run if
/// `apidown-after-logs` exists. `cp` copies one run directory, or an empty
/// report directory if `noreport` exists; it fails if `nocopy` does. After an
/// interrupt the pod is gone or, if `helper` exists, still called running: the
/// kubelet reports no container's exit while another keeps the pod up.
/// `create` fails if `nocreate` exists. The log tells of the load's start if
/// `attack` exists.
const FAKE_KUBECTL: &str = r#"#!/bin/sh
echo "$*" >> "$FAKE/calls"
case "$*" in
    "cp "*|*" cp "*)
        [ -e "$FAKE/nocopy" ] && { echo "no such container" >&2; exit 1; }
        [ -e "$FAKE/noreport" ] && exit 0
        for dest; do :; done
        mkdir "$dest/20260102T030405Z"
        echo '{}' > "$dest/20260102T030405Z/metrics.json" ;;
    *"jsonpath={.items"*) printf pod-1 ;;
    *create*)
        [ -e "$FAKE/nocreate" ] && { echo "forbidden" >&2; exit 1; }
        n=$(grep -c create "$FAKE/calls")
        cat > "$FAKE/created-$n.json"
        printf uid-1 ;;
    *delete*) touch "$FAKE/deleted"; if [ -e "$FAKE/undeletable" ]; then echo "delete refused" >&2; exit 1; fi ;;
    *"get pods"*)
        [ -e "$FAKE/apidown" ] && exit 1
        cat "$FAKE/pod.json" ;;
    *logs*)
        [ -e "$FAKE/apidown-after-logs" ] && touch "$FAKE/apidown"
        if [ -e "$FAKE/broken" ]; then
            rm "$FAKE/broken"
            exit 1
        fi
        [ -e "$FAKE/attack" ] && echo "attack: constant for 1s (nominal 5 rps)"
        echo "pod output"
        if [ -e "$FAKE/hang" ]; then
            touch "$FAKE/following"
            while [ ! -e "$FAKE/deleted" ] || [ -e "$FAKE/stuck" ]; do sleep 0.05; done
            echo "partial summary"
            [ -e "$FAKE/helper" ] || echo '{"items":[]}' > "$FAKE/pod.json"
        fi ;;
esac
"#;

fn pod(state: &str) -> String {
    format!(r#"{{"items":[{{"status":{{"phase":"X","containerStatuses":[{{"name":"redliner","state":{state}}}]}}}}]}}"#)
}

struct Fake {
    dir: PathBuf,
}

impl Fake {
    /// `program` is the name the fake goes by on PATH.
    fn new(test: &str, program: &str, container_state: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("redliner-fake-{test}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("bin")).unwrap();
        let bin = dir.join("bin").join(program);
        std::fs::write(&bin, FAKE_KUBECTL).unwrap();
        std::fs::set_permissions(&bin, PermissionsExt::from_mode(0o755)).unwrap();
        // The only other programs the fake needs.
        for tool in ["cat", "grep", "mkdir", "rm", "touch", "sleep"] {
            let real = ["/bin", "/usr/bin"].iter().map(|d| Path::new(d).join(tool)).find(|p| p.exists());
            std::os::unix::fs::symlink(real.unwrap(), dir.join("bin").join(tool)).unwrap();
        }
        std::fs::write(dir.join("pod.json"), pod(container_state)).unwrap();
        Fake { dir }
    }

    /// The names in the `out` directory.
    fn out(&self) -> Vec<String> {
        let entries = std::fs::read_dir(self.dir.join("out")).unwrap();
        let mut names: Vec<_> = entries.map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
        names.sort();
        names
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut c = Command::new(env!("CARGO_BIN_EXE_redliner"));
        c.args(["kube", "--url", "http://svc/x"]).args(args);
        c.current_dir(&self.dir).env("PATH", self.dir.join("bin")).env("FAKE", &self.dir);
        // A group of its own, so a test can press Ctrl-C the way a terminal does.
        c.process_group(0);
        c.stdout(Stdio::piped()).stderr(Stdio::piped());
        c
    }

    fn calls(&self) -> Vec<String> {
        let calls = std::fs::read_to_string(self.dir.join("calls")).unwrap_or_default();
        calls.lines().map(String::from).collect()
    }

    fn created(&self, n: u32) -> Value {
        serde_json::from_slice(&std::fs::read(self.dir.join(format!("created-{n}.json"))).unwrap()).unwrap()
    }
}

fn text(out: &Output) -> (String, String) {
    let s = |b: &[u8]| String::from_utf8_lossy(b).into_owned();
    (s(&out.stdout), s(&out.stderr))
}

#[test]
fn streams_the_pod_and_returns_its_exit_code() {
    for (code, state) in [(0, r#"{"terminated":{"exitCode":0}}"#), (1, r#"{"terminated":{"exitCode":1}}"#)] {
        let fake = Fake::new(&format!("exit{code}"), "kubectl", state);
        let out = fake.command(&["-n", "load", "--context", "pi", "--image", "img:1"]).output().unwrap();
        let (stdout, stderr) = text(&out);
        assert_eq!(out.status.code(), Some(code), "{stderr}");
        assert_eq!(stdout, "pod output\n");

        let (job, secret) = (fake.created(1), fake.created(2));
        assert_eq!((job["kind"].as_str(), secret["kind"].as_str()), (Some("Job"), Some("Secret")));
        assert_eq!(job["spec"]["template"]["spec"]["containers"][0]["image"], "img:1");
        assert_eq!(job["metadata"]["name"], secret["metadata"]["name"]);
        assert_eq!(secret["metadata"]["ownerReferences"][0]["uid"], "uid-1");
        let calls = fake.calls();
        assert!(calls.iter().all(|c| c.starts_with("--context=pi --namespace=load ")), "{calls:?}");
        assert!(!calls.iter().any(|c| c.contains("delete")), "{calls:?}");
    }
}

#[test]
fn a_pod_that_cannot_start_is_an_error_and_is_cleaned_up() {
    let fake = Fake::new("pull", "kubectl", r#"{"waiting":{"reason":"ImagePullBackOff","message":"no such image"}}"#);
    let out = fake.command(&[]).output().unwrap();
    let (_, stderr) = text(&out);
    assert_eq!(out.status.code(), Some(2));
    assert!(stderr.contains("the pod did not start: ImagePullBackOff: no such image"), "{stderr}");
    assert!(fake.dir.join("deleted").exists());
}

/// Runs until `ready`, then signals redliner's whole process group.
fn interrupt(fake: &Fake, signal: &str, ready: impl Fn() -> bool) -> Output {
    interrupt_with(fake, &[], signal, ready)
}

fn interrupt_with(fake: &Fake, args: &[&str], signal: &str, ready: impl Fn() -> bool) -> Output {
    let child = fake.command(args).spawn().unwrap();
    let deadline = Instant::now() + Duration::from_secs(20);
    while !ready() {
        assert!(Instant::now() < deadline, "never got ready: {:?}", fake.calls());
        std::thread::sleep(Duration::from_millis(20));
    }
    let group = format!("-{}", child.id());
    assert!(Command::new("kill").args([signal, "--", &group]).status().unwrap().success());
    child.wait_with_output().unwrap()
}

#[test]
fn an_interrupt_deletes_the_job_and_shows_the_partial_summary() {
    for signal in ["-INT", "-TERM"] {
        let fake = Fake::new(&format!("stop{signal}"), "kubectl", r#"{"running":{}}"#);
        std::fs::write(fake.dir.join("hang"), "").unwrap();
        let out = interrupt(&fake, signal, || fake.dir.join("following").exists());
        let (stdout, stderr) = text(&out);
        assert_eq!(out.status.code(), Some(130), "{signal}: {stderr}");
        assert_eq!(stdout, "pod output\npartial summary\n", "{signal}");
    }
}

#[test]
fn an_interrupt_before_the_pod_starts_deletes_the_job() {
    let fake = Fake::new("early", "kubectl", r#"{"waiting":{"reason":"ContainerCreating"}}"#);
    let out = interrupt(&fake, "-INT", || fake.calls().iter().any(|c| c.contains("get pods")));
    assert_eq!(out.status.code(), Some(130), "{:?}", text(&out));
    assert!(fake.dir.join("deleted").exists());
}

#[test]
fn a_broken_log_stream_is_picked_up_again() {
    // Finished by the time the stream broke: the output is fetched again.
    let fake = Fake::new("tail", "kubectl", r#"{"terminated":{"exitCode":1}}"#);
    std::fs::write(fake.dir.join("broken"), "").unwrap();
    let out = fake.command(&[]).output().unwrap();
    assert_eq!((out.status.code(), text(&out).0.as_str()), (Some(1), "pod output\n"));

    // Still running: redliner follows it again.
    let fake = Fake::new("reattach", "kubectl", r#"{"running":{}}"#);
    for flag in ["broken", "hang"] {
        std::fs::write(fake.dir.join(flag), "").unwrap();
    }
    let out = interrupt(&fake, "-INT", || fake.dir.join("following").exists());
    assert_eq!(text(&out).0, "pod output\npartial summary\n");
}

#[test]
fn losing_track_of_a_running_pod_deletes_the_job() {
    // The API stops answering once the pod is running: redliner can no
    // longer tell how the run ends, so it must not leave the load running.
    let fake = Fake::new("apidown", "kubectl", r#"{"running":{}}"#);
    std::fs::write(fake.dir.join("apidown-after-logs"), "").unwrap();
    let out = fake.command(&[]).output().unwrap();
    assert_eq!(out.status.code(), Some(2), "{:?}", text(&out));
    assert!(fake.dir.join("deleted").exists(), "{:?}", fake.calls());
}

#[test]
fn validate_refuses_what_the_pod_cannot_do() {
    let fake = Fake::new("validate", "kubectl", "{}");
    let refused = [vec!["--dry-run", "--out", "x"], vec!["--validate", "--out", "a:b"]];
    let allowed = [vec!["--validate"], vec!["--validate", "--out", "x"]];
    for (args, code) in refused.map(|a| (a, 2)).into_iter().chain(allowed.map(|a| (a, 0))) {
        let out = fake.command(&args).output().unwrap();
        assert_eq!(out.status.code(), Some(code), "{args:?}: {:?}", text(&out));
    }
    assert!(fake.calls().is_empty(), "{:?}", fake.calls());
}

#[test]
fn falls_back_to_the_kubectl_inside_k3s() {
    let fake = Fake::new("k3s", "k3s", r#"{"terminated":{"exitCode":0}}"#);
    let out = fake.command(&[]).output().unwrap();
    assert_eq!(out.status.code(), Some(0), "{:?}", text(&out));
    assert!(fake.calls().iter().all(|c| c.starts_with("kubectl ")), "{:?}", fake.calls());
}

#[test]
fn dry_run_prints_the_manifest_without_a_cluster() {
    let fake = Fake::new("dry", "kubectl", "{}");
    let out = fake.command(&["--dry-run"]).output().unwrap();
    let (stdout, stderr) = text(&out);
    assert_eq!(out.status.code(), Some(0), "{stderr}");
    let list: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(list["items"][0]["kind"], "Secret");
    assert_eq!(list["items"][1]["kind"], "Job");
    assert!(fake.calls().is_empty(), "{:?}", fake.calls());
}

const DONE: &str = r#"{"terminated":{"exitCode":0}}"#;

#[test]
fn out_brings_the_reports_back() {
    let fake = Fake::new("out", "kubectl", r#"{"terminated":{"exitCode":1}}"#);
    let out = fake.command(&["-n", "load", "--out", "out"]).output().unwrap();
    let (_, stderr) = text(&out);
    // The copy doesn't change the verdict.
    assert_eq!(out.status.code(), Some(1), "{stderr}");
    assert_eq!(fake.out(), ["20260102T030405Z", "latest"]);
    assert!(fake.dir.join("out/latest/metrics.json").exists());
    assert!(stderr.contains("reports in out/20260102T030405Z"), "{stderr}");

    let calls = fake.calls();
    let at = |what: &str| calls.iter().position(|c| c.contains(what)).unwrap_or_else(|| panic!("no {what}: {calls:?}"));
    assert!(calls[at(" cp ")].starts_with("--namespace=load cp -c reports "), "{calls:?}");
    assert!(calls[at(" cp ")].contains(" pod-1:/tmp/reports "), "{calls:?}");
    // Only then may the helper go.
    assert!(at(" cp ") < at("exec pod-1 -c reports -- touch /tmp/.redliner-copied"), "{calls:?}");
}

#[test]
fn a_failed_copy_is_an_error_with_a_retry_command() {
    let fake = Fake::new("nocopy", "kubectl", DONE);
    std::fs::write(fake.dir.join("nocopy"), "").unwrap();
    let out = fake.command(&["-n", "load", "--out", "out"]).output().unwrap();
    let (stdout, stderr) = text(&out);
    assert_eq!(out.status.code(), Some(2), "{stderr}");
    assert_eq!(stdout, "pod output\n");
    assert!(stderr.contains("no such container"), "{stderr}");
    assert!(stderr.contains("kubectl --namespace=load cp -c reports pod-1:/tmp/reports out"), "{stderr}");
    // The helper has to stay up for the retry.
    assert!(!fake.calls().iter().any(|c| c.contains("touch") || c.contains("delete")), "{:?}", fake.calls());
    assert!(fake.out().is_empty(), "{:?}", fake.out());
}

#[test]
fn an_interrupt_still_copies_the_reports() {
    let fake = Fake::new("stop-out", "kubectl", r#"{"running":{}}"#);
    std::fs::write(fake.dir.join("hang"), "").unwrap();
    std::fs::write(fake.dir.join("helper"), "").unwrap();
    let out = interrupt_with(&fake, &["--out", "out"], "-INT", || fake.dir.join("following").exists());
    let (stdout, stderr) = text(&out);
    assert_eq!(out.status.code(), Some(130), "{stderr}");
    assert_eq!(stdout, "pod output\npartial summary\n");
    assert_eq!(fake.out(), ["20260102T030405Z", "latest"]);
    // The load is told to stop before anything waits for it.
    let calls = fake.calls();
    let at = |what: &str| calls.iter().position(|c| c.contains(what)).unwrap_or_else(|| panic!("no {what}: {calls:?}"));
    assert!(at("delete job") < at("pidof redliner") && at("pidof redliner") < at("cp -c"), "{calls:?}");
}

#[test]
fn losing_track_of_a_running_pod_stops_it_before_copying() {
    let fake = Fake::new("lost-out", "kubectl", r#"{"running":{}}"#);
    std::fs::write(fake.dir.join("apidown-after-logs"), "").unwrap();
    let out = fake.command(&["--out", "out"]).output().unwrap();
    assert_eq!(out.status.code(), Some(2), "{:?}", text(&out));
    let calls = fake.calls();
    let at = |what: &str| calls.iter().position(|c| c.contains(what)).unwrap_or_else(|| panic!("no {what}: {calls:?}"));
    assert!(at("delete job") < at("cp -c"), "{calls:?}");
}

#[test]
fn a_job_that_cannot_be_created_leaves_nothing_in_out() {
    let fake = Fake::new("nocreate", "kubectl", DONE);
    std::fs::write(fake.dir.join("nocreate"), "").unwrap();
    let out = fake.command(&["--out", "out"]).output().unwrap();
    assert_eq!(out.status.code(), Some(2), "{:?}", text(&out));
    assert!(fake.out().is_empty(), "{:?}", fake.out());
}

#[test]
fn a_crashed_pod_still_copies_its_reports() {
    let fake = Fake::new("oom", "kubectl", r#"{"terminated":{"exitCode":137,"reason":"OOMKilled"}}"#);
    let out = fake.command(&["--out", "out"]).output().unwrap();
    let (_, stderr) = text(&out);
    assert_eq!(out.status.code(), Some(2));
    assert!(stderr.contains("the pod died: OOMKilled"), "{stderr}");
    assert_eq!(fake.out(), ["20260102T030405Z", "latest"]);
}

#[test]
fn a_run_without_a_report_keeps_its_exit_code() {
    // E.g. a failed harvest: redliner stops before it makes a report.
    let fake = Fake::new("noreport", "kubectl", r#"{"terminated":{"exitCode":2}}"#);
    std::fs::write(fake.dir.join("noreport"), "").unwrap();
    let out = fake.command(&["--out", "out"]).output().unwrap();
    let (_, stderr) = text(&out);
    assert_eq!(out.status.code(), Some(2));
    assert!(stderr.contains("the run left no report"), "{stderr}");
    assert!(fake.out().is_empty(), "{:?}", fake.out());
}

#[test]
fn an_unusable_out_dir_fails_before_the_job() {
    let fake = Fake::new("badout", "kubectl", DONE);
    std::fs::write(fake.dir.join("file"), "").unwrap();
    let out = fake.command(&["--out", "file"]).output().unwrap();
    let (_, stderr) = text(&out);
    assert_eq!(out.status.code(), Some(2), "{stderr}");
    assert!(stderr.contains("report directory: file/"), "{stderr}");
    assert!(!fake.calls().iter().any(|c| c.contains("create")), "{:?}", fake.calls());
}

/// Adds a config whose plugin `env` returns `url`, and logs its calls among
/// `kubectl`'s.
fn with_plugin(fake: &Fake, url: &str) {
    let plugin = fake.dir.join("bin/redliner-plugin-env");
    let body = format!(
        "#!/bin/sh\necho \"plugin $1\" >> \"$FAKE/calls\"\ncat > \"$FAKE/plugin-$1.json\"\n\
         [ \"$1\" = setup ] && echo '{{\"target\":{{\"url\":\"{url}\"}}}}'\nexit 0\n"
    );
    std::fs::write(&plugin, body).unwrap();
    std::fs::set_permissions(&plugin, PermissionsExt::from_mode(0o755)).unwrap();
    std::fs::write(
        fake.dir.join("c.yaml"),
        "target: {protocol: rest}\nscenarios: [{name: a, weight: 1, request: {path: /x}}]\nplugins: [{use: env, with: {a: 1}}]\n",
    )
    .unwrap();
}

/// `redliner kube` with the config of [`with_plugin`].
fn plugin_command(fake: &Fake, args: &[&str]) -> Command {
    let mut c = Command::new(env!("CARGO_BIN_EXE_redliner"));
    c.args(["kube", "--config", "c.yaml"]).args(args);
    c.current_dir(&fake.dir).env("PATH", fake.dir.join("bin")).env("FAKE", &fake.dir);
    c.process_group(0).stdout(Stdio::piped()).stderr(Stdio::piped());
    c
}

fn sent(fake: &Fake, event: &str) -> Value {
    serde_json::from_slice(&std::fs::read(fake.dir.join(format!("plugin-{event}.json"))).unwrap()).unwrap()
}

#[test]
fn plugins_run_here_and_the_pod_gets_only_the_url() {
    let fake = Fake::new("plugin", "kubectl", r#"{"terminated":{"exitCode":1}}"#);
    with_plugin(&fake, "http://api.env-1:8080");
    let out = plugin_command(&fake, &["-n", "load", "--context", "pi"]).output().unwrap();
    let (_, stderr) = text(&out);
    assert_eq!(out.status.code(), Some(1), "{stderr}");

    let setup = sent(&fake, "setup");
    assert_eq!(setup["runner"], "kube");
    assert_eq!(setup["kube"], serde_json::json!({ "context": "pi", "namespace": "load" }));
    let calls = fake.calls();
    assert_eq!(calls.first().unwrap(), "plugin setup");
    assert_eq!(calls[calls.len() - 2..], ["plugin report", "plugin teardown"]);

    let encoded = fake.created(2)["data"]["redliner.yaml"].as_str().unwrap().to_string();
    use base64::Engine as _;
    let pod: Value =
        serde_json::from_slice(&base64::engine::general_purpose::STANDARD.decode(encoded).unwrap()).unwrap();
    assert_eq!(pod["target"]["url"], "http://api.env-1:8080");
    assert!(pod.get("plugins").is_none(), "{pod}");

    let report = sent(&fake, "report");
    assert_eq!((&report["exit_code"], &report["passed"]), (&1.into(), &false.into()));
    assert_eq!(report["report_dir"], Value::Null);
    assert!(report["started_at"].is_string() && report["finished_at"].is_string(), "{report}");
}

#[test]
fn a_plugin_target_the_pod_cannot_reach_is_refused_and_torn_down() {
    let fake = Fake::new("plugin-loopback", "kubectl", "{}");
    with_plugin(&fake, "http://127.0.0.1:8080");
    let out = plugin_command(&fake, &[]).output().unwrap();
    assert_eq!(out.status.code(), Some(2));
    assert!(text(&out).1.contains("is the pod itself"), "{:?}", text(&out));
    assert_eq!(fake.calls(), ["plugin setup", "plugin teardown"]);
}

#[test]
fn a_dry_run_does_not_run_plugins() {
    let fake = Fake::new("plugin-dry", "kubectl", "{}");
    with_plugin(&fake, "http://api.env-1:8080");
    let out = plugin_command(&fake, &["--dry-run"]).output().unwrap();
    assert_eq!(out.status.code(), Some(2));
    assert!(text(&out).1.contains("--dry-run does not run plugins"), "{:?}", text(&out));
    let out = plugin_command(&fake, &["--dry-run", "--url", "http://svc"]).output().unwrap();
    assert_eq!(out.status.code(), Some(0), "{:?}", text(&out));
    assert!(fake.calls().is_empty(), "{:?}", fake.calls());
}

#[test]
fn an_interrupted_run_that_also_fails_is_still_interrupted() {
    let fake = Fake::new("plugin-undeletable", "kubectl", r#"{"running":{}}"#);
    with_plugin(&fake, "http://api.env-1:8080");
    std::fs::write(fake.dir.join("hang"), "").unwrap();
    std::fs::write(fake.dir.join("undeletable"), "").unwrap();
    let child = plugin_command(&fake, &[]).spawn().unwrap();
    let deadline = Instant::now() + Duration::from_secs(20);
    while !fake.dir.join("following").exists() {
        assert!(Instant::now() < deadline, "never followed: {:?}", fake.calls());
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(Command::new("kill").args(["-INT", "--", &format!("-{}", child.id())]).status().unwrap().success());
    let out = child.wait_with_output().unwrap();
    let (_, stderr) = text(&out);
    assert_eq!(out.status.code(), Some(130), "{stderr}");
    assert!(stderr.contains("delete refused"), "{stderr}");
    assert_eq!(fake.calls().last().unwrap(), "plugin teardown");
}

#[test]
fn an_interrupt_deletes_the_job_before_the_teardown() {
    // Once, and twice while the pod won't go away.
    for (signal, times) in [("-INT", 1), ("-TERM", 1), ("-INT", 2)] {
        let fake = Fake::new(&format!("plugin-stop{signal}{times}"), "kubectl", r#"{"running":{}}"#);
        with_plugin(&fake, "http://api.env-1:8080");
        std::fs::write(fake.dir.join("hang"), "").unwrap();
        if times == 2 {
            std::fs::write(fake.dir.join("stuck"), "").unwrap();
        }
        let child = plugin_command(&fake, &[]).spawn().unwrap();
        let group = format!("-{}", child.id());
        for flag in ["following", "deleted"].iter().take(times) {
            let deadline = Instant::now() + Duration::from_secs(20);
            while !fake.dir.join(flag).exists() {
                assert!(Instant::now() < deadline, "never saw {flag}: {:?}", fake.calls());
                std::thread::sleep(Duration::from_millis(20));
            }
            assert!(Command::new("kill").args([signal, "--", &group]).status().unwrap().success());
        }
        let status = child.wait_with_output().unwrap();
        // Ends the fake's stuck log stream.
        let _ = std::fs::remove_file(fake.dir.join("stuck"));
        assert_eq!(status.status.code(), Some(130), "{signal} x{times}: {:?}", text(&status));
        let calls = fake.calls();
        let at = |what: &str| calls.iter().position(|c| c.contains(what));
        assert!(at("delete job").unwrap() < at("plugin teardown").unwrap(), "{calls:?}");
        assert_eq!(at("plugin report").is_some(), times == 1, "{calls:?}");
    }
}

#[test]
fn a_report_plugin_gets_the_copied_reports() {
    let fake = Fake::new("plugin-out", "kubectl", DONE);
    with_plugin(&fake, "http://api.env-1:8080");
    let out = plugin_command(&fake, &["--out", "out"]).output().unwrap();
    assert_eq!(out.status.code(), Some(0), "{:?}", text(&out));
    let dir = PathBuf::from(sent(&fake, "report")["report_dir"].as_str().unwrap());
    assert!(dir.is_absolute() && dir.ends_with("out/20260102T030405Z"), "{dir:?}");
}

#[test]
fn a_second_interrupt_skips_the_copy_but_not_the_teardown() {
    let fake = Fake::new("plugin-hurry", "kubectl", r#"{"running":{}}"#);
    with_plugin(&fake, "http://api.env-1:8080");
    for flag in ["hang", "helper", "stuck"] {
        std::fs::write(fake.dir.join(flag), "").unwrap();
    }
    let child = plugin_command(&fake, &["--out", "out"]).spawn().unwrap();
    let group = format!("-{}", child.id());
    for flag in ["following", "deleted"] {
        let deadline = Instant::now() + Duration::from_secs(20);
        while !fake.dir.join(flag).exists() {
            assert!(Instant::now() < deadline, "never saw {flag}: {:?}", fake.calls());
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(Command::new("kill").args(["-INT", "--", &group]).status().unwrap().success());
    }
    let out = child.wait_with_output().unwrap();
    let _ = std::fs::remove_file(fake.dir.join("stuck"));
    assert_eq!(out.status.code(), Some(130), "{:?}", text(&out));
    assert!(!fake.calls().iter().any(|c| c.contains(" cp ") || c.starts_with("cp ")), "{:?}", fake.calls());
    assert_eq!(fake.calls().last().unwrap(), "plugin teardown");
    assert!(fake.out().is_empty(), "{:?}", fake.out());
}

#[test]
fn plugins_learn_from_the_pods_log_that_the_load_has_started() {
    let fake = Fake::new("plugin-load", "kubectl", DONE);
    with_plugin(&fake, "http://api.env-1:8080");
    std::fs::write(fake.dir.join("attack"), "").unwrap();
    let out = plugin_command(&fake, &[]).output().unwrap();
    assert_eq!(out.status.code(), Some(0), "{:?}", text(&out));
    assert_eq!(text(&out).0, "attack: constant for 1s (nominal 5 rps)\npod output\n");
    let plugin: Vec<_> = fake.calls().into_iter().filter(|c| c.starts_with("plugin")).collect();
    assert_eq!(plugin, ["plugin setup", "plugin load", "plugin report", "plugin teardown"]);
}
