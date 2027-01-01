//! `redliner-plugin-k3s`: builds an app, runs it in a K3s namespace of its own
//! for one `redliner` run, and removes it. Redliner calls it; see the README.

mod kubectl;
mod manifest;
mod setup;
mod with;

use std::io::Read;
use std::process::ExitCode;

use serde::Deserialize;
use serde_json::Value;

use kubectl::Kubectl;

const USAGE: &str = "redliner-plugin-k3s is called by redliner: list `use: k3s` under `plugins` in the config";
/// The version of redliner's plugin protocol this speaks.
const PROTOCOL: u64 = 1;
/// Marks what this plugin created, and so may delete.
const LABEL: (&str, &str) = ("app.kubernetes.io/managed-by", env!("CARGO_PKG_NAME"));
/// How long the namespace may take to go; redliner allows 5 minutes in all.
const DELETE_SECONDS: u32 = 240;

#[derive(Debug, thiserror::Error)]
pub enum K3sError {
    #[error("read the request")]
    Request(#[source] std::io::Error),
    #[error("the request is not what redliner sends")]
    Shape(#[source] serde_json::Error),
    #[error("redliner speaks plugin protocol {0}, this plugin {PROTOCOL}; install matching versions")]
    Protocol(u64),
    #[error("invalid `with`: {0}")]
    With(String),
    #[error("neither kubectl nor k3s is on PATH")]
    NoKubectl,
    #[error("run {program}")]
    Spawn {
        program: String,
        #[source]
        source: std::io::Error,
    },
    #[error("not allowed to {0} in this cluster")]
    Denied(String),
    #[error("{command}: {why}")]
    Tool { command: String, why: String },
    #[error("sudo cannot import images without a password ({0}); run `sudo -v` first or use `via: push`")]
    Sudo(String),
    #[error("the manifests can't be used:\n  - {}", .0.join("\n  - "))]
    Manifests(Vec<String>),
    #[error("{0}")]
    NotReady(String),
    #[error("{address} does not answer from this machine: {why}; on another machine than the K3s node, use `redliner kube`")]
    Unreachable { address: String, why: String },
}

/// The parts of redliner's request that this plugin reads.
#[derive(Deserialize)]
struct Request {
    protocol: u64,
    id: String,
    #[serde(default)]
    with: Value,
    #[serde(default)]
    runner: String,
    #[serde(default)]
    kube: Option<KubeScope>,
}

#[derive(Deserialize)]
struct KubeScope {
    context: Option<String>,
}

impl Request {
    fn read() -> Result<Self, K3sError> {
        let mut raw = Vec::new();
        std::io::stdin().read_to_end(&mut raw).map_err(K3sError::Request)?;
        let request: Self = serde_json::from_slice(&raw).map_err(K3sError::Shape)?;
        if request.protocol != PROTOCOL {
            return Err(K3sError::Protocol(request.protocol));
        }
        Ok(request)
    }

    /// Named after the run, so that teardown needs nothing setup returned.
    fn namespace(&self) -> String {
        format!("redliner-env-{}", self.id)
    }

    /// The load's own context for `redliner kube`, else the one in `with`.
    fn context(&self) -> Option<&str> {
        match &self.kube {
            Some(kube) => kube.context.as_deref(),
            None => self.with.get("context").and_then(Value::as_str),
        }
    }
}

fn main() -> ExitCode {
    let result = match std::env::args().nth(1).as_deref() {
        Some("setup") => Request::read().and_then(|r| setup::setup(&r)).map(|reply| println!("{reply}")),
        Some("teardown") => Request::read().and_then(|r| teardown(&r)),
        Some("--version") => {
            println!("{} {}", env!("CARGO_PKG_NAME"), env!("CARGO_PKG_VERSION"));
            Ok(())
        }
        None | Some("--help" | "-h") => {
            println!("{USAGE}");
            Ok(())
        }
        // `report`, and whatever a later redliner adds.
        Some(_) => Ok(()),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprint!("error: {e}");
            let mut cause = std::error::Error::source(&e);
            while let Some(c) = cause {
                eprint!(": {c}");
                cause = c.source();
            }
            eprintln!();
            ExitCode::FAILURE
        }
    }
}

/// Deletes the run's namespace and waits for it, so that a run right after
/// this one doesn't share the CPU with pods that are still stopping. By label
/// as well as name: a namespace this plugin did not create stays.
fn teardown(request: &Request) -> Result<(), K3sError> {
    let kubectl = match Kubectl::find(request.context()) {
        Ok(k) => k,
        // Then setup created nothing either.
        Err(K3sError::NoKubectl) => return Ok(()),
        Err(e) => return Err(e),
    };
    kubectl.show(&[
        "delete",
        "namespace",
        "-l",
        &format!("{}={}", LABEL.0, LABEL.1),
        "--field-selector",
        &format!("metadata.name={}", request.namespace()),
        "--wait=true",
        &format!("--timeout={DELETE_SECONDS}s"),
    ])
}
