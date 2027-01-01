//! `kubectl port-forward`, which reaches a pprof port that listens on
//! localhost only, and always the same pod.

use std::io::{self, BufRead, BufReader};
use std::process::{Child, ChildStdout, Command, Stdio};

use serde::Deserialize;

use crate::PprofError;

/// The `kubectl` to run, with the flags every call needs.
pub struct Kubectl {
    program: &'static str,
    prefix: Vec<String>,
}

/// An open port-forward; closed when dropped.
pub struct Forward {
    /// On 127.0.0.1.
    pub port: u16,
    child: Child,
    /// Kept open: kubectl reports each connection on it, and would die of a
    /// closed pipe.
    _out: BufReader<ChildStdout>,
}

impl Drop for Forward {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[derive(Deserialize)]
struct ServiceList {
    items: Vec<Service>,
}

#[derive(Deserialize)]
struct Service {
    metadata: Metadata,
    #[serde(default)]
    spec: Spec,
}

#[derive(Deserialize)]
struct Metadata {
    namespace: String,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct Spec {
    #[serde(rename = "clusterIP")]
    cluster_ip: String,
}

impl Kubectl {
    /// `kubectl`, or the one inside the `k3s` binary, as `redliner kube` does.
    pub fn find(context: Option<&str>) -> Result<Self, PprofError> {
        for (program, mut prefix) in [("kubectl", vec![]), ("k3s", vec!["kubectl".to_string()])] {
            let probe = Command::new(program)
                .args(&prefix)
                .args(["version", "--client"])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
            match probe {
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                Err(e) => return Err(PprofError::Spawn(e)),
                Ok(_) => {}
            }
            prefix.extend(context.map(|c| format!("--context={c}")));
            return Ok(Self { program, prefix });
        }
        Err(PprofError::NoKubectl)
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut cmd = Command::new(self.program);
        cmd.args(&self.prefix).args(args).stdin(Stdio::null());
        cmd
    }

    /// The namespace of the Service with this cluster IP, if there is one.
    pub fn namespace_of_ip(&self, ip: &str) -> Result<Option<String>, PprofError> {
        if ip.parse::<std::net::IpAddr>().is_ok_and(|ip| !ip.is_loopback()) {
            let args = ["get", "services", "--all-namespaces", "-o", "json"];
            let out = self.command(&args).output().map_err(PprofError::Spawn)?;
            if !out.status.success() {
                let why = String::from_utf8_lossy(&out.stderr).trim().to_string();
                return Err(PprofError::Kubectl { command: args.join(" "), why });
            }
            let services: ServiceList = serde_json::from_slice(&out.stdout).map_err(PprofError::Shape)?;
            return Ok(services.items.into_iter().find(|s| s.spec.cluster_ip == ip).map(|s| s.metadata.namespace));
        }
        Ok(None)
    }

    /// Forwards a free local port to `port` of `target`. kubectl's own errors
    /// go to stderr, which redliner shows.
    pub fn forward(&self, target: &str, port: u16, namespace: Option<String>) -> Result<Forward, PprofError> {
        let mut cmd = self.command(&["port-forward", "--address=127.0.0.1"]);
        cmd.args(namespace.as_ref().map(|n| format!("--namespace={n}")));
        cmd.args([target, &format!(":{port}")]);
        let mut child = cmd.stdout(Stdio::piped()).spawn().map_err(PprofError::Spawn)?;
        let failed = || PprofError::Forward { target: target.to_string(), namespace };
        let Some(out) = child.stdout.take() else { return Err(failed()) };
        let mut forward = Forward { port: 0, child, _out: BufReader::new(out) };
        let mut line = String::new();
        // Nothing but the end of its output if it can't connect.
        let _ = forward._out.read_line(&mut line);
        // "Forwarding from 127.0.0.1:43211 -> 6060"
        let local = line.strip_prefix("Forwarding from 127.0.0.1:").and_then(|l| l.split(' ').next());
        forward.port = local.and_then(|p| p.parse().ok()).ok_or_else(failed)?;
        Ok(forward)
    }
}
