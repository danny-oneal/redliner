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
/// `apidown-after-logs` exists.
const FAKE_KUBECTL: &str = r#"#!/bin/sh
echo "$*" >> "$FAKE/calls"
case "$*" in
    *create*)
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
        echo "pod output"
        if [ -e "$FAKE/hang" ]; then
            touch "$FAKE/following"
            while [ ! -e "$FAKE/deleted" ] || [ -e "$FAKE/stuck" ]; do sleep 0.05; done
            echo "partial summary"
            echo '{"items":[]}' > "$FAKE/pod.json"
        fi ;;
esac
"#;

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
        for tool in ["cat", "grep", "rm", "touch", "sleep"] {
            let real = ["/bin", "/usr/bin"].iter().map(|d| Path::new(d).join(tool)).find(|p| p.exists());
            std::os::unix::fs::symlink(real.unwrap(), dir.join("bin").join(tool)).unwrap();
        }
        let pod = format!(r#"{{"items":[{{"status":{{"phase":"X","containerStatuses":[{{"name":"redliner","state":{container_state}}}]}}}}]}}"#);
        std::fs::write(dir.join("pod.json"), pod).unwrap();
        Fake { dir }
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
    let child = fake.command(&[]).spawn().unwrap();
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
    for (args, code) in [(vec!["--validate"], 0), (vec!["--validate", "--out", "x"], 2)] {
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
