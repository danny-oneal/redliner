//! The plugin against a fake `kubectl` whose port-forward leads to a fake
//! pprof server in this process.
#![cfg(unix)]

use std::io::{Read, Write};
use std::net::TcpListener;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};

use serde_json::{json, Value};

const FAKE_KUBECTL: &str = r#"#!/bin/sh
echo "$*" >> "$FAKE/calls"
case "$*" in
    *"get services"*) echo '{"items":[{"metadata":{"namespace":"other"},"spec":{"clusterIP":"10.43.0.1"}},{"metadata":{"namespace":"redliner-env-7-0"},"spec":{"clusterIP":"10.43.0.7"}},{"metadata":{"namespace":"x"},"spec":{"type":"ExternalName"}}]}' ;;
    *port-forward*)
        [ -e "$FAKE/noforward" ] && { echo "error: deployment not found" >&2; exit 1; }
        echo "Forwarding from 127.0.0.1:$PPROF_PORT -> 6060"
        echo $$ > "$FAKE/forward.pid"
        exec sleep 30 ;;
esac
"#;

struct Fake {
    dir: PathBuf,
    port: u16,
    paths: Arc<Mutex<Vec<String>>>,
}

struct Ran {
    code: Option<i32>,
    stdout: String,
    stderr: String,
}

impl Fake {
    /// `busy`: another CPU profile is running.
    fn new(test: &str, busy: bool) -> Self {
        let dir = std::env::temp_dir().join(format!("redliner-pprof-test-{test}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        for d in ["bin", "tmp", "cwd"] {
            std::fs::create_dir_all(dir.join(d)).unwrap();
        }
        let kubectl = dir.join("bin/kubectl");
        std::fs::write(&kubectl, FAKE_KUBECTL).unwrap();
        std::fs::set_permissions(&kubectl, PermissionsExt::from_mode(0o755)).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let paths: Arc<Mutex<Vec<String>>> = Arc::default();
        let seen = paths.clone();
        std::thread::spawn(move || {
            for mut sock in listener.incoming().flatten() {
                let (mut data, mut buf) = (Vec::new(), [0u8; 1024]);
                while !data.ends_with(b"\r\n\r\n") {
                    match sock.read(&mut buf) {
                        Ok(n) if n > 0 => data.extend_from_slice(&buf[..n]),
                        _ => break,
                    }
                }
                let path = String::from_utf8_lossy(&data).split(' ').nth(1).unwrap_or_default().to_string();
                seen.lock().unwrap().push(path.clone());
                let (status, body): (_, &[u8]) = match path.as_str() {
                    "/debug/pprof/" => ("200 OK", b"index"),
                    p if p.contains("seconds") && busy => ("500 Internal Server Error", b"cpu profiling already in use\n"),
                    p if p.contains("seconds") => ("200 OK", b"\x1f\x8bcpu"),
                    _ => ("200 OK", b"\x1f\x8bheap"),
                };
                let _ = write!(sock, "HTTP/1.0 {status}\r\n\r\n");
                let _ = sock.write_all(body);
            }
        });
        Fake { dir, port, paths }
    }

    fn run(&self, event: &str, request: &Value) -> Ran {
        let path = format!("{}:/usr/bin:/bin", self.dir.join("bin").display());
        let mut child = Command::new(env!("CARGO_BIN_EXE_redliner-plugin-pprof"))
            .arg(event)
            .current_dir(self.dir.join("cwd"))
            .env("PATH", path)
            .env("TMPDIR", self.dir.join("tmp"))
            .env("FAKE", &self.dir)
            .env("PPROF_PORT", self.port.to_string())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let _ = child.stdin.take().unwrap().write_all(request.to_string().as_bytes());
        let out = child.wait_with_output().unwrap();
        let text = |b: &[u8]| String::from_utf8_lossy(b).into_owned();
        Ran { code: out.status.code(), stdout: text(&out.stdout), stderr: text(&out.stderr) }
    }

    fn forwards(&self) -> Vec<String> {
        let calls = std::fs::read_to_string(self.dir.join("calls")).unwrap_or_default();
        calls.lines().filter(|c| c.contains("port-forward")).map(String::from).collect()
    }

    fn leftovers(&self) -> usize {
        std::fs::read_dir(self.dir.join("tmp")).unwrap().count()
    }
}

/// As `redliner kube` sends it after the K3s plugin has deployed the app.
fn request() -> Value {
    json!({
        "protocol": 1,
        "id": "7-1",
        "with": { "target": "deploy/api", "port": 6060, "seconds": 2 },
        "runner": "kube",
        "kube": { "context": "pi", "namespace": "load" },
        "target": { "url": "http://api.redliner-env-7-0:8080" },
        "state": null,
    })
}

fn with(mut request: Value, key: &str, value: Value) -> Value {
    request[key] = value;
    request
}

#[test]
fn a_run_stores_both_profiles_with_the_report() {
    let fake = Fake::new("run", false);
    let report = fake.dir.join("report");
    std::fs::create_dir(&report).unwrap();
    for event in ["setup", "load", "report", "teardown"] {
        let ran = fake.run(event, &with(request(), "report_dir", json!(report)));
        assert_eq!((ran.code, ran.stdout.as_str()), (Some(0), ""), "{event}: {}", ran.stderr);
        if event == "load" {
            let pid = std::fs::read_to_string(fake.dir.join("forward.pid")).unwrap();
            let alive = Command::new("kill").args(["-0", pid.trim()]).stderr(Stdio::null()).status().unwrap();
            assert!(!alive.success(), "the port-forward outlived the call");
        }
    }
    assert_eq!(std::fs::read(report.join("pprof/cpu.pb.gz")).unwrap(), b"\x1f\x8bcpu");
    assert_eq!(std::fs::read(report.join("pprof/heap.pb.gz")).unwrap(), b"\x1f\x8bheap");
    assert_eq!(*fake.paths.lock().unwrap(), ["/debug/pprof/", "/debug/pprof/profile?seconds=2", "/debug/pprof/heap"]);
    // In the namespace that the K3s plugin made, not the load's.
    let want = "--context=pi port-forward --address=127.0.0.1 --namespace=redliner-env-7-0 deploy/api :6060";
    assert_eq!(fake.forwards(), [want, want]);
    assert_eq!(fake.leftovers(), 0);
}

#[test]
fn the_namespace_is_that_of_the_service_under_load() {
    let local = |url: &str| {
        let r = with(with(request(), "runner", json!("local")), "kube", Value::Null);
        with(r, "target", json!({ "url": url }))
    };
    let set = json!({ "target": "deploy/api", "port": 6060, "namespace": "mine" });
    for (i, (request, want)) in [
        // A local run gets the Service's IP from the K3s plugin.
        (local("http://10.43.0.7:8080"), Some("redliner-env-7-0")),
        (local("http://127.0.0.1:8080"), None),
        (with(request(), "target", json!({ "url": "http://api" })), Some("load")),
        (with(request(), "with", set), Some("mine")),
    ]
    .into_iter()
    .enumerate()
    {
        let fake = Fake::new(&format!("ns{i}"), false);
        let ran = fake.run("setup", &request);
        assert_eq!(ran.code, Some(0), "{}", ran.stderr);
        let call = fake.forwards().remove(0);
        let got = call.split(' ').find_map(|a| a.strip_prefix("--namespace="));
        assert_eq!(got, want, "{call}");
    }
}

#[test]
fn setup_fails_when_pprof_cannot_be_reached() {
    let fake = Fake::new("noforward", false);
    std::fs::write(fake.dir.join("noforward"), "").unwrap();
    let ran = fake.run("setup", &request());
    assert_eq!(ran.code, Some(1));
    assert!(ran.stderr.contains("deployment not found"), "{}", ran.stderr);
    assert!(ran.stderr.contains("no port-forward to deploy/api in namespace redliner-env-7-0"), "{}", ran.stderr);

    let closed = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap();
    let ran = fake.run("setup", &with(request(), "with", json!({ "url": format!("http://{closed}") })));
    assert_eq!(ran.code, Some(1));
    assert!(ran.stderr.contains(&format!("error: get http://{closed}/debug/pprof/")), "{}", ran.stderr);
}

#[test]
fn a_busy_cpu_profiler_still_leaves_the_heap() {
    let fake = Fake::new("busy", true);
    let report = fake.dir.join("report");
    let request = with(request(), "report_dir", json!(report));
    let ran = fake.run("load", &request);
    assert_eq!(ran.code, Some(1));
    assert!(ran.stderr.contains("500 Internal Server Error: cpu profiling already in use"), "{}", ran.stderr);
    assert_eq!(fake.run("report", &request).code, Some(0));
    assert!(report.join("pprof/heap.pb.gz").exists() && !report.join("pprof/cpu.pb.gz").exists());
}

#[test]
fn without_a_report_here_the_profiles_land_next_to_the_config() {
    let fake = Fake::new("no-out", false);
    let request = with(request(), "report_dir", Value::Null);
    assert_eq!(fake.run("load", &request).code, Some(0));
    let ran = fake.run("report", &request);
    assert!(ran.stderr.contains("pass --out"), "{}", ran.stderr);
    assert!(fake.dir.join("cwd/pprof-7-1/cpu.pb.gz").exists());
}

#[test]
fn a_report_without_a_load_says_why_there_is_no_profile() {
    let fake = Fake::new("old", false);
    let ran = fake.run("report", &with(request(), "report_dir", json!(fake.dir)));
    assert_eq!(ran.code, Some(0));
    assert!(ran.stderr.contains("needs redliner 0.11 or later"), "{}", ran.stderr);
    // Interrupted before the first profile was done.
    std::fs::create_dir(fake.dir.join("tmp/redliner-pprof-7-1")).unwrap();
    let ran = fake.run("report", &with(request(), "report_dir", json!(fake.dir)));
    assert!(ran.stderr.contains("no profiles were taken"), "{}", ran.stderr);
    assert_eq!(fake.run("teardown", &request()).code, Some(0));
    assert_eq!(fake.leftovers(), 0);
    // And nothing to clean up is fine too; so is an event it doesn't know.
    assert_eq!(fake.run("teardown", &request()).code, Some(0));
    assert_eq!(fake.run("later", &request()).code, Some(0));
}

#[test]
fn listed_before_the_plugin_that_deploys_it_says_so() {
    let fake = Fake::new("order", false);
    std::fs::write(fake.dir.join("noforward"), "").unwrap();
    // No plugin has returned a target URL yet.
    let early = with(request(), "target", json!({ "url": null }));
    let closed = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap();
    let local = with(early.clone(), "with", json!({ "url": format!("http://{closed}") }));
    for request in [early, local] {
        let ran = fake.run("setup", &request);
        assert_eq!(ran.code, Some(1));
        let want = "there is no target URL yet: if another plugin starts the app, list `pprof` after it under `plugins`";
        assert!(ran.stderr.contains(want), "{}", ran.stderr);
        assert!(!ran.stderr.contains("`namespace`"), "{}", ran.stderr);
    }
    // With a URL, the namespace may be wrong, but so may the order.
    let ran = fake.run("setup", &request());
    assert!(ran.stderr.contains("check `target` and `namespace`"), "{}", ran.stderr);
    assert!(ran.stderr.contains("list `pprof` after it"), "{}", ran.stderr);
}
