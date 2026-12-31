//! The plugin against fake `docker`, `sudo`, `k3s` and `kubectl` that record
//! how they are called.
#![cfg(unix)]

use std::io::Write;
use std::net::TcpListener;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use serde_json::{json, Value};

const FAKE_DOCKER: &str = r#"#!/bin/sh
echo "docker $*" >> "$FAKE/calls"
[ -e "$FAKE/docker-$1-fails" ] && { echo "docker says no" >&2; exit 1; }
[ "$1" = save ] && printf image-bytes
echo "noise on stdout" >&2
[ "$1" = build ] && echo "noise on stdout"
exit 0
"#;

const FAKE_SUDO: &str = r#"#!/bin/sh
echo "sudo $*" >> "$FAKE/calls"
[ -e "$FAKE/sudo-asks" ] && { echo "sudo: a password is required" >&2; exit 1; }
[ "$1" = -n ] && shift
exec "$@"
"#;

const FAKE_K3S: &str = r#"#!/bin/sh
case "$1" in
    ctr) [ "$2" = images ] && cat > "$FAKE/imported"; exit 0 ;;
    kubectl) shift; exec "$FAKE/kubectl" "$@" ;;
esac
"#;

const FAKE_KUBECTL: &str = r#"#!/bin/sh
echo "kubectl $*" >> "$FAKE/calls"
case "$*" in
    *"can-i"*) [ -e "$FAKE/no-access" ] && { echo "connection refused" >&2; exit 1; }
        [ -e "$FAKE/denied" ] && { echo "Warning: resource 'namespaces' is not namespace scoped" >&2; echo no; exit 1; }
        echo yes ;;
    *"--dry-run=client"*) cat "$FAKE/objects.json" ;;
    *"create -f -"*) cat > "$FAKE/created.json" ;;
    *"apply"*) echo "deployment.apps/api created" ;;
    *"rollout status"*) [ -e "$FAKE/rollout-fails" ] && { echo "timed out" >&2; exit 1; }; echo "rolled out" ;;
    *" wait "*) [ -e "$FAKE/wait-fails" ] && { echo "timed out" >&2; exit 1; }; echo "condition met" ;;
    *"get job"*) cat "$FAKE/job.json" ;;
    *"get service"*) cat "$FAKE/cluster-ip" ;;
    *"get pods -o name"*) echo pod/api-1 ;;
    *"logs"*) echo "panic: no database" ;;
esac
exit 0
"#;

struct Fake {
    dir: PathBuf,
}

/// What one call of the plugin did.
struct Ran {
    code: Option<i32>,
    stdout: String,
    stderr: String,
}

impl Fake {
    fn new(test: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("redliner-k3s-{test}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("bin")).unwrap();
        let fake = Fake { dir };
        for (name, body) in [("docker", FAKE_DOCKER), ("sudo", FAKE_SUDO), ("k3s", FAKE_K3S), ("kubectl", FAKE_KUBECTL)] {
            fake.program(&format!("bin/{name}"), body);
        }
        std::os::unix::fs::symlink(["/bin/cat", "/usr/bin/cat"].iter().find(|p| Path::new(p).exists()).unwrap(), fake.dir.join("bin/cat")).unwrap();
        fake.objects(&[deployment(), service()]);
        fake
    }

    fn program(&self, name: &str, body: &str) {
        let path = self.dir.join(name);
        std::fs::write(&path, body).unwrap();
        std::fs::set_permissions(&path, PermissionsExt::from_mode(0o755)).unwrap();
    }

    fn flag(&self, name: &str) {
        std::fs::write(self.dir.join(name), "").unwrap();
    }

    /// What the manifests hold, as `kubectl apply --dry-run -o json` prints it.
    fn objects(&self, items: &[Value]) {
        let list = json!({ "apiVersion": "v1", "kind": "List", "items": items });
        std::fs::write(self.dir.join("objects.json"), list.to_string()).unwrap();
    }

    fn run(&self, event: &str, request: &Value) -> Ran {
        let mut child = Command::new(env!("CARGO_BIN_EXE_redliner-plugin-k3s"))
            .arg(event)
            .env_clear()
            .env("PATH", self.dir.join("bin"))
            .env("FAKE", &self.dir)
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

    fn calls(&self) -> Vec<String> {
        let calls = std::fs::read_to_string(self.dir.join("calls")).unwrap_or_default();
        calls.lines().map(String::from).collect()
    }
}

fn deployment() -> Value {
    json!({
        "kind": "Deployment",
        "metadata": { "name": "api", "namespace": "redliner-env-7-042-0" },
        "spec": { "template": {
            "metadata": { "labels": { "app": "api", "v": "1" } },
            "spec": { "containers": [{ "name": "api", "image": "api:bench", "readinessProbe": {} }] },
        } },
    })
}

fn service() -> Value {
    json!({
        "kind": "Service",
        "metadata": { "name": "api", "namespace": "redliner-env-7-042-0" },
        "spec": { "selector": { "app": "api" }, "ports": [{ "port": 8080 }] },
    })
}

fn with() -> Value {
    json!({
        "images": [{ "name": "api:bench", "build": "." }],
        "manifests": ["deploy/api.yaml", "deploy/db.yaml"],
        "service": "api",
        "port": 8080,
    })
}

fn request(with: Value) -> Value {
    json!({
        "protocol": 1,
        "id": "7-042-0",
        "with": with,
        "runner": "kube",
        "kube": { "context": "pi", "namespace": "load" },
        "target": { "url": null },
        "state": null,
    })
}

const NS: &str = "redliner-env-7-042-0";

#[test]
fn setup_builds_imports_deploys_and_returns_the_url() {
    let fake = Fake::new("setup");
    let ran = fake.run("setup", &request(with()));
    assert_eq!(ran.code, Some(0), "{}", ran.stderr);
    // Nothing the tools print may end up in the reply.
    let reply: Value = serde_json::from_str(&ran.stdout).unwrap();
    assert_eq!(reply, json!({ "target": { "url": format!("http://api.{NS}:8080") } }));

    let mut calls = fake.calls();
    // The two ends of one pipe start in either order.
    calls[6..8].sort();
    let files = "-f deploy/api.yaml -f deploy/db.yaml";
    assert_eq!(
        calls,
        [
            "kubectl version --client".to_string(),
            "kubectl --context=pi auth can-i create namespaces".into(),
            format!("kubectl --context=pi apply --dry-run=client -o json -n {NS} {files}"),
            "docker version".into(),
            "sudo -n k3s ctr version".into(),
            "docker build -t api:bench .".into(),
            "docker save api:bench".into(),
            "sudo -n k3s ctr images import -".into(),
            "kubectl --context=pi create -f -".into(),
            format!("kubectl --context=pi apply -n {NS} {files}"),
            format!("kubectl --context=pi rollout status deployment/api -n {NS} --timeout=300s"),
        ]
    );
    assert_eq!(std::fs::read_to_string(fake.dir.join("imported")).unwrap(), "image-bytes");
    let ns: Value = serde_json::from_slice(&std::fs::read(fake.dir.join("created.json")).unwrap()).unwrap();
    assert_eq!((&ns["kind"], &ns["metadata"]["name"]), (&json!("Namespace"), &json!(NS)));
    assert_eq!(ns["metadata"]["labels"]["app.kubernetes.io/managed-by"], "redliner-plugin-k3s");
    assert!(ran.stderr.contains(&format!("kubectl --context=pi delete namespace {NS}")), "{}", ran.stderr);
    assert!(!ran.stderr.contains("warning"), "{}", ran.stderr);
}

#[test]
fn push_and_no_images_need_no_sudo() {
    let fake = Fake::new("push");
    let mut w = with();
    w["images"] = json!([{ "name": "reg:5000/api:bench", "build": "app", "dockerfile": "app/Dockerfile.bench", "via": "push" }]);
    w["path"] = json!("/query");
    let ran = fake.run("setup", &request(w));
    assert_eq!(ran.code, Some(0), "{}", ran.stderr);
    assert!(ran.stdout.contains(":8080/query\""), "{}", ran.stdout);
    let calls = fake.calls();
    let build = calls.iter().position(|c| c == "docker build -t reg:5000/api:bench -f app/Dockerfile.bench app").unwrap();
    assert_eq!(calls[build + 1], "docker push reg:5000/api:bench");
    assert!(!calls.iter().any(|c| c.starts_with("sudo")), "{calls:?}");
    // No manifest runs that image, which is worth a word.
    assert!(ran.stderr.contains("warning: no manifest uses the image reg:5000/api:bench"), "{}", ran.stderr);

    let fake = Fake::new("no-images");
    let mut w = with();
    w["images"] = json!([]);
    assert_eq!(fake.run("setup", &request(w)).code, Some(0));
    assert!(!fake.calls().iter().any(|c| c.starts_with("docker") || c.starts_with("sudo")), "{:?}", fake.calls());
}

/// Everything that can be refused is refused before the build.
#[test]
fn mistakes_are_refused_before_anything_is_built() {
    let set = |key: &str, value: Value| {
        let mut r = request(with());
        r["with"][key] = value;
        r
    };
    let image = |name: &str| json!([{ "name": name, "build": "." }]);
    let mut other_protocol = request(with());
    other_protocol["protocol"] = json!(2);
    let mut no_context = set("context", json!("pi"));
    no_context["kube"]["context"] = Value::Null;
    for (test, request, expected) in [
        ("typo", set("servise", json!("x")), "servise"),
        ("manifests", set("manifests", json!([])), "manifests"),
        ("path", set("path", json!("query")), "path must start with /"),
        ("timeout", set("ready_timeout", json!("5 minutes")), "ready_timeout"),
        ("untagged", set("images", image("api")), "needs a tag other than latest"),
        ("latest", set("images", image("reg:5000/api:latest")), "needs a tag other than latest"),
        ("service", set("service", json!("web")), "no Service named web"),
        ("port", set("port", json!(81)), "has no port 81"),
        ("context", set("context", json!("prod")), "--context prod"),
        ("no-context", no_context, "--context pi"),
        ("protocol", other_protocol, "protocol 2"),
    ] {
        let fake = Fake::new(&format!("refused-{test}"));
        let ran = fake.run("setup", &request);
        assert_eq!((ran.code, ran.stdout.as_str()), (Some(1), ""), "{test}: {}", ran.stderr);
        assert!(ran.stderr.contains(expected), "{test}: {}", ran.stderr);
        assert!(!fake.calls().iter().any(|c| c.contains("build") || c.contains("create -f")), "{test}: {:?}", fake.calls());
    }
}

#[test]
fn an_unusable_machine_or_manifest_is_refused_before_anything_is_built() {
    let role = json!({ "kind": "ClusterRole", "metadata": { "name": "reader" } });
    let mut always = deployment();
    always["spec"]["template"]["spec"]["containers"][0]["imagePullPolicy"] = json!("Always");
    for (test, flag, objects, expected) in [
        ("sudo", "sudo-asks", vec![deployment(), service()], "run `sudo -v` first or use `via: push`"),
        ("docker", "docker-version-fails", vec![deployment(), service()], "docker says no"),
        ("cluster", "no-access", vec![deployment(), service()], "connection refused"),
        ("denied", "denied", vec![deployment(), service()], "not allowed to create namespaces"),
        ("scope", "x", vec![deployment(), service(), role], "ClusterRole reader is cluster-wide"),
        ("always", "x", vec![always, service()], "imagePullPolicy: Always"),
    ] {
        let fake = Fake::new(&format!("unusable-{test}"));
        fake.flag(flag);
        fake.objects(&objects);
        let ran = fake.run("setup", &request(with()));
        assert_eq!(ran.code, Some(1), "{test}: {}", ran.stderr);
        assert!(ran.stderr.contains(expected), "{test}: {}", ran.stderr);
        assert!(!fake.calls().iter().any(|c| c.contains("build") || c.contains("create -f")), "{test}: {:?}", fake.calls());
    }
}

#[test]
fn a_failed_build_or_import_deploys_nothing() {
    for step in ["build", "save"] {
        let fake = Fake::new(&format!("fails-{step}"));
        fake.flag(&format!("docker-{step}-fails"));
        let ran = fake.run("setup", &request(with()));
        assert_eq!(ran.code, Some(1), "{step}: {}", ran.stderr);
        assert!(ran.stderr.contains(&format!("docker {step}")), "{step}: {}", ran.stderr);
        assert!(!fake.calls().iter().any(|c| c.contains("create -f")), "{step}: {:?}", fake.calls());
    }
}

#[test]
fn an_app_that_does_not_come_up_is_explained() {
    let fake = Fake::new("rollout");
    fake.flag("rollout-fails");
    let ran = fake.run("setup", &request(with()));
    assert_eq!((ran.code, ran.stdout.as_str()), (Some(1), ""));
    assert!(ran.stderr.contains("deployment/api is not ready"), "{}", ran.stderr);
    assert!(ran.stderr.contains("panic: no database"), "{}", ran.stderr);
    let calls = fake.calls();
    for what in ["get pods -o wide", "get events", "logs pod/api-1"] {
        assert!(calls.iter().any(|c| c.contains(what)), "{what}: {calls:?}");
    }
}

#[test]
fn a_job_has_to_complete() {
    let job = json!({ "kind": "Job", "metadata": { "name": "migrate", "namespace": NS }, "spec": {} });
    for (state, code) in [("Complete", 0), ("Failed", 1)] {
        let fake = Fake::new(&format!("job-{state}"));
        fake.objects(&[deployment(), service(), job.clone()]);
        let status = json!({ "status": { "conditions": [{ "type": state, "status": "True", "message": "backoff limit" }] } });
        std::fs::write(fake.dir.join("job.json"), status.to_string()).unwrap();
        let ran = fake.run("setup", &request(with()));
        assert_eq!(ran.code, Some(code), "{state}: {}", ran.stderr);
        assert_eq!(ran.stderr.contains("job/migrate failed: backoff limit"), code == 1, "{}", ran.stderr);
    }
}

#[test]
fn a_missing_readiness_probe_is_a_warning() {
    let fake = Fake::new("probe");
    let mut bare = deployment();
    bare["spec"]["template"]["spec"]["containers"][0].as_object_mut().unwrap().remove("readinessProbe");
    fake.objects(&[bare, service()]);
    let ran = fake.run("setup", &request(with()));
    assert_eq!(ran.code, Some(0), "{}", ran.stderr);
    assert!(ran.stderr.contains("warning: Deployment api has no readinessProbe"), "{}", ran.stderr);
}

#[test]
fn a_local_run_gets_the_cluster_ip_if_it_answers() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let local = |fake: &Fake| {
        let mut svc = service();
        svc["spec"]["ports"][0]["port"] = json!(port);
        fake.objects(&[deployment(), svc]);
        std::fs::write(fake.dir.join("cluster-ip"), "127.0.0.1").unwrap();
        let mut w = with();
        w["port"] = json!(port);
        w["context"] = json!("home");
        let mut r = request(w);
        r["runner"] = json!("local");
        r.as_object_mut().unwrap().remove("kube");
        r
    };
    let fake = Fake::new("local");
    let ran = fake.run("setup", &local(&fake));
    assert_eq!(ran.code, Some(0), "{}", ran.stderr);
    assert!(ran.stdout.contains(&format!("http://127.0.0.1:{port}\"")), "{}", ran.stdout);
    assert!(fake.calls().iter().skip(1).filter(|c| c.starts_with("kubectl")).all(|c| c.contains("--context=home")));

    drop(listener);
    let fake = Fake::new("local-unreachable");
    let ran = fake.run("setup", &local(&fake));
    assert_eq!(ran.code, Some(1));
    assert!(ran.stderr.contains("redliner kube"), "{}", ran.stderr);

    // The node's routing can lag behind the rollout.
    let fake = Fake::new("local-late");
    let request = local(&fake);
    let late = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(1500));
        TcpListener::bind(("127.0.0.1", port)).unwrap()
    });
    let ran = fake.run("setup", &request);
    drop(late.join().unwrap());
    assert_eq!(ran.code, Some(0), "{}", ran.stderr);

    let fake = Fake::new("local-headless");
    let request = local(&fake);
    let mut headless = service();
    headless["spec"]["clusterIP"] = json!("None");
    headless["spec"]["ports"][0]["port"] = json!(port);
    fake.objects(&[deployment(), headless]);
    let ran = fake.run("setup", &request);
    assert_eq!(ran.code, Some(1));
    assert!(ran.stderr.contains("Service api is headless"), "{}", ran.stderr);
    assert!(!fake.calls().iter().any(|c| c.contains("build")), "{:?}", fake.calls());
}

/// `rollout status` knows no Pods, so they are waited for in another way.
#[test]
fn a_bare_pod_has_to_be_ready_and_other_kinds_are_a_warning() {
    let bare = |kind: &str, spec: Value| {
        json!({ "kind": kind, "metadata": { "name": "api", "namespace": NS, "labels": { "app": "api" } }, "spec": spec })
    };
    let containers = json!([{ "name": "api", "image": "api:bench", "readinessProbe": {} }]);
    let wait = format!("kubectl --context=pi wait --for=condition=Ready pod/api -n {NS} --timeout=300s");
    let fake = Fake::new("bare-pod");
    fake.objects(&[bare("Pod", json!({ "containers": containers })), service()]);
    let ran = fake.run("setup", &request(with()));
    assert_eq!(ran.code, Some(0), "{}", ran.stderr);
    assert!(fake.calls().contains(&wait), "{:?}", fake.calls());
    assert!(!ran.stderr.contains("warning"), "{}", ran.stderr);

    fake.flag("wait-fails");
    let ran = fake.run("setup", &request(with()));
    assert_eq!(ran.code, Some(1));
    assert!(ran.stderr.contains("pod/api is not ready"), "{}", ran.stderr);

    // A one-shot Pod is never Ready for good.
    let fake = Fake::new("one-shot-pod");
    fake.objects(&[deployment(), service(), bare("Pod", json!({ "containers": containers, "restartPolicy": "Never" }))]);
    assert_eq!(fake.run("setup", &request(with())).code, Some(0));
    assert!(!fake.calls().iter().any(|c| c.contains(" wait ")), "{:?}", fake.calls());

    let fake = Fake::new("replica-set");
    let template = json!({ "metadata": { "labels": { "app": "api" } }, "spec": { "containers": containers } });
    fake.objects(&[bare("ReplicaSet", json!({ "template": template })), service()]);
    let ran = fake.run("setup", &request(with()));
    assert_eq!(ran.code, Some(0), "{}", ran.stderr);
    assert!(ran.stderr.contains("warning: ReplicaSet api is not waited for"), "{}", ran.stderr);
}

#[test]
fn teardown_deletes_only_the_namespace_it_labelled() {
    let delete = format!(
        "kubectl --context=pi delete namespace -l app.kubernetes.io/managed-by=redliner-plugin-k3s \
         --field-selector metadata.name={NS} --wait=true --timeout=240s"
    );
    // Setup may have failed before it returned anything, or on `with` itself.
    for (test, with) in [("good", with()), ("bad", json!({ "nonsense": true }))] {
        let fake = Fake::new(&format!("teardown-{test}"));
        let ran = fake.run("teardown", &request(with));
        assert_eq!(ran.code, Some(0), "{test}: {}", ran.stderr);
        assert_eq!(fake.calls(), ["kubectl version --client", &delete], "{test}");
    }
}

#[test]
fn without_kubectl_there_is_nothing_to_tear_down() {
    let fake = Fake::new("no-kubectl");
    std::fs::remove_file(fake.dir.join("bin/kubectl")).unwrap();
    std::fs::remove_file(fake.dir.join("bin/k3s")).unwrap();
    assert_eq!(fake.run("teardown", &request(with())).code, Some(0));
    let ran = fake.run("setup", &request(with()));
    assert_eq!(ran.code, Some(1));
    assert!(ran.stderr.contains("neither kubectl nor k3s is on PATH"), "{}", ran.stderr);
}

#[test]
fn falls_back_to_the_kubectl_inside_k3s() {
    let fake = Fake::new("k3s-kubectl");
    std::fs::rename(fake.dir.join("bin/kubectl"), fake.dir.join("kubectl")).unwrap();
    let ran = fake.run("setup", &request(with()));
    assert_eq!(ran.code, Some(0), "{}", ran.stderr);
    assert!(ran.stderr.contains("k3s kubectl --context=pi delete namespace"), "{}", ran.stderr);
}

#[test]
fn other_events_are_ignored() {
    let fake = Fake::new("report");
    let ran = fake.run("report", &json!({}));
    assert_eq!((ran.code, ran.stdout.as_str()), (Some(0), ""), "{}", ran.stderr);
    assert!(fake.calls().is_empty());

    let version = Command::new(env!("CARGO_BIN_EXE_redliner-plugin-k3s")).arg("--version").output().unwrap();
    assert_eq!(String::from_utf8_lossy(&version.stdout), format!("redliner-plugin-k3s {}\n", env!("CARGO_PKG_VERSION")));
}
