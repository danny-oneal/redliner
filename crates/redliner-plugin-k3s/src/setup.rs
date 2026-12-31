//! `setup`: check everything, then build, load, deploy and wait.

use std::net::{TcpStream, ToSocketAddrs};
use std::process::Command;
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use crate::kubectl::{output, pipe, show, Kubectl};
use crate::manifest::{JobState, Manifests};
use crate::with::{Image, Via, With};
use crate::{K3sError, Request, LABEL};

const POLL_INTERVAL: Duration = Duration::from_secs(1);
/// How long a local run's target may take to accept a connection: the node's
/// routing can lag behind the rollout.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// Brings the app up and returns the reply for redliner.
pub fn setup(request: &Request) -> Result<Value, K3sError> {
    let with = With::parse(&request.with)?;
    check_context(request, &with)?;
    let kubectl = Kubectl::find(request.context())?;
    let ns = request.namespace();

    // Everything that can fail quickly, before a build that takes minutes.
    kubectl.may("create namespaces")?;
    let files: Vec<&str> = with.manifests.iter().flat_map(|m| ["-f", m]).collect();
    let resolved = kubectl.output(&[&["apply", "--dry-run=client", "-o", "json", "-n", &ns], &files[..]].concat())?;
    let manifests = Manifests::parse(&resolved)?;
    for warning in manifests.check(&with, request.runner == "local")? {
        eprintln!("warning: {warning}");
    }
    if !with.images.is_empty() {
        output(Command::new("docker").arg("version"), None)?;
    }
    if with.imports() {
        output(k3s_ctr().arg("version"), None).map_err(|e| match e {
            K3sError::Tool { why, .. } => K3sError::Sudo(why),
            e => e,
        })?;
    }

    for image in &with.images {
        build(image)?;
    }
    for image in &with.images {
        load(image)?;
    }

    eprintln!("deploying to namespace {ns}");
    let namespace = json!({
        "apiVersion": "v1",
        "kind": "Namespace",
        "metadata": { "name": ns, "labels": { LABEL.0: LABEL.1 } },
    });
    // `create`, not `apply`: it fails on a namespace that already exists.
    kubectl.feed(&["create", "-f", "-"], &namespace.to_string())?;
    kubectl.show(&[&["apply", "-n", &ns], &files[..]].concat())?;
    if let Err(e) = wait_ready(&kubectl, &ns, &manifests, with.ready_timeout()) {
        explain(&kubectl, &ns);
        return Err(e);
    }

    let url = if request.runner == "local" { local_url(&kubectl, &ns, &with)? } else { cluster_url(&ns, &with) };
    eprintln!("{url} is ready; to remove it by hand: {}", kubectl.typed(&format!("delete namespace {ns}")));
    Ok(json!({ "target": { "url": url } }))
}

/// The app has to be deployed where `redliner kube` runs the load.
fn check_context(request: &Request, with: &With) -> Result<(), K3sError> {
    let (Some(kube), Some(wanted)) = (&request.kube, &with.context) else { return Ok(()) };
    if kube.context.as_ref() == Some(wanted) {
        return Ok(());
    }
    Err(K3sError::With(format!(
        "context is {wanted}, but the load runs in another one; pass --context {wanted} to redliner kube"
    )))
}

fn build(image: &Image) -> Result<(), K3sError> {
    eprintln!("building {}", image.name);
    let mut cmd = Command::new("docker");
    cmd.args(["build", "-t", &image.name]);
    if let Some(file) = &image.dockerfile {
        cmd.args(["-f", file]);
    }
    show(cmd.arg(&image.build))
}

fn load(image: &Image) -> Result<(), K3sError> {
    match image.via {
        Via::Push => {
            eprintln!("pushing {}", image.name);
            show(Command::new("docker").args(["push", &image.name]))
        }
        Via::Import => {
            eprintln!("importing {} into K3s", image.name);
            pipe(
                Command::new("docker").args(["save", &image.name]),
                k3s_ctr().args(["images", "import", "-"]),
            )
        }
    }
}

/// K3s's image store belongs to root. `-n`: redliner runs plugins in the
/// background, where a password prompt could not be answered.
fn k3s_ctr() -> Command {
    let mut cmd = Command::new("sudo");
    cmd.args(["-n", "k3s", "ctr"]);
    cmd
}

/// Waits for every workload to be up and every Job to complete.
fn wait_ready(kubectl: &Kubectl, ns: &str, manifests: &Manifests, timeout: Duration) -> Result<(), K3sError> {
    let deadline = Instant::now() + timeout;
    for job in manifests.jobs() {
        eprintln!("waiting for {job}");
        loop {
            match JobState::parse(&kubectl.output(&["get", &job, "-n", ns, "-o", "json"])?)? {
                JobState::Complete => break,
                JobState::Failed(why) => return Err(K3sError::NotReady(format!("{job} failed: {why}"))),
                JobState::Running if Instant::now() >= deadline => {
                    return Err(K3sError::NotReady(format!("{job} did not complete within {timeout:?}")));
                }
                JobState::Running => std::thread::sleep(POLL_INTERVAL),
            }
        }
    }
    let left = || {
        // Rounded up, as 0 would mean forever.
        let left = deadline.saturating_duration_since(Instant::now()).as_secs() + 1;
        format!("--timeout={}s", left.min(timeout.as_secs()))
    };
    for workload in manifests.rollouts() {
        kubectl
            .show(&["rollout", "status", &workload, "-n", ns, &left()])
            .map_err(|_| K3sError::NotReady(format!("{workload} is not ready within {timeout:?}")))?;
    }
    for pod in manifests.pods() {
        kubectl
            .show(&["wait", "--for=condition=Ready", &pod, "-n", ns, &left()])
            .map_err(|_| K3sError::NotReady(format!("{pod} is not ready within {timeout:?}")))?;
    }
    Ok(())
}

/// Shows why the app did not come up. Best effort: the error is already known.
fn explain(kubectl: &Kubectl, ns: &str) {
    let _ = kubectl.show(&["get", "pods", "-o", "wide", "-n", ns]);
    let _ = kubectl.show(&["get", "events", "--sort-by=.lastTimestamp", "-n", ns]);
    let pods = kubectl.output(&["get", "pods", "-o", "name", "-n", ns]).unwrap_or_default();
    for pod in String::from_utf8_lossy(&pods).lines() {
        let _ = kubectl.show(&["logs", pod, "--all-containers", "--prefix", "--tail=20", "-n", ns]);
    }
}

/// The Service's name, which resolves in the pod that fires the load.
fn cluster_url(ns: &str, with: &With) -> String {
    format!("http://{}.{ns}:{}{}", with.service, with.port, with.path)
}

/// The Service's cluster IP, which the K3s node itself can reach. Not a
/// port-forward: that would become the bottleneck being measured.
fn local_url(kubectl: &Kubectl, ns: &str, with: &With) -> Result<String, K3sError> {
    let ip = kubectl.output(&["get", "service", &with.service, "-n", ns, "-o", "jsonpath={.spec.clusterIP}"])?;
    let ip = String::from_utf8_lossy(&ip).trim().to_string();
    let host = if ip.contains(':') { format!("[{ip}]") } else { ip };
    let address = format!("{host}:{}", with.port);
    let connect = || {
        let addr = address.to_socket_addrs()?.next().ok_or_else(|| std::io::Error::other("no address"))?;
        TcpStream::connect_timeout(&addr, CONNECT_TIMEOUT)
    };
    let deadline = Instant::now() + CONNECT_TIMEOUT;
    loop {
        match connect() {
            Ok(_) => return Ok(format!("http://{address}{}", with.path)),
            Err(e) if Instant::now() >= deadline => return Err(K3sError::Unreachable { address, why: e.to_string() }),
            Err(_) => std::thread::sleep(POLL_INTERVAL),
        }
    }
}
