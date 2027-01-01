//! `redliner-plugin-pprof`: takes Go pprof profiles of the service under test
//! while `redliner` loads it, and stores them with the report. Redliner calls
//! it; see the README.

mod forward;
mod http;
mod with;

use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Duration;

use serde::Deserialize;
use serde_json::Value;

use forward::{Forward, Kubectl};
use with::{Place, With};

const USAGE: &str = "redliner-plugin-pprof is called by redliner: list `use: pprof` under `plugins` in the config";
/// The version of redliner's plugin protocol this speaks.
const PROTOCOL: u64 = 1;
/// How long anything but the CPU profile's own duration may take.
const PATIENCE: Duration = Duration::from_secs(30);
/// For a `setup` that came before any plugin returned a target URL.
const TOO_EARLY: &str =
    "there is no target URL yet: if another plugin starts the app, list `pprof` after it under `plugins`";
const NOT_THERE: &str =
    "check `target` and `namespace`, and if another plugin deploys the app, list `pprof` after it under `plugins`";

#[derive(Debug, thiserror::Error)]
pub enum PprofError {
    #[error("read the request")]
    Request(#[source] io::Error),
    #[error("the request is not what redliner sends")]
    Shape(#[source] serde_json::Error),
    #[error("redliner speaks plugin protocol {0}, this plugin {PROTOCOL}; install matching versions")]
    Protocol(u64),
    #[error("invalid `with`: {0}")]
    With(String),
    #[error("neither kubectl nor k3s is on PATH")]
    NoKubectl,
    #[error("run kubectl")]
    Spawn(#[source] io::Error),
    #[error("kubectl {command}: {why}")]
    Kubectl { command: String, why: String },
    #[error("no port-forward to {target}{}", in_namespace(.namespace))]
    Forward { target: String, namespace: Option<String> },
    #[error("{}; {hint}", chain(.cause))]
    Setup { cause: Box<PprofError>, hint: &'static str },
    #[error("get {url}")]
    Get {
        url: String,
        #[source]
        source: io::Error,
    },
    #[error("{url} answered {status}: {body}")]
    Status { url: String, status: String, body: String },
    #[error("{0} is not a profile")]
    NotAProfile(String),
    #[error("{}", path.display())]
    File {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
}

fn in_namespace(namespace: &Option<String>) -> String {
    namespace.as_ref().map(|n| format!(" in namespace {n}")).unwrap_or_default()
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
    #[serde(default)]
    target: Target,
    #[serde(default)]
    report_dir: Option<PathBuf>,
}

#[derive(Deserialize)]
struct KubeScope {
    context: Option<String>,
    namespace: Option<String>,
}

#[derive(Default, Deserialize)]
struct Target {
    url: Option<String>,
}

impl Request {
    fn read() -> Result<Self, PprofError> {
        let mut raw = Vec::new();
        io::stdin().read_to_end(&mut raw).map_err(PprofError::Request)?;
        let request: Self = serde_json::from_slice(&raw).map_err(PprofError::Shape)?;
        if request.protocol != PROTOCOL {
            return Err(PprofError::Protocol(request.protocol));
        }
        Ok(request)
    }

    /// Where profiles wait for the report directory, which is known only
    /// after the load. Named after the run, so every call finds it.
    fn spool(&self) -> PathBuf {
        std::env::temp_dir().join(format!("redliner-pprof-{}", self.id))
    }

    /// Opens the way to the service's pprof port. It lasts as long as the
    /// returned value.
    fn connect(&self, with: &With) -> Result<(String, Option<Forward>), PprofError> {
        let (target, port) = match &with.place {
            Place::Url(url) => return Ok((url.clone(), None)),
            Place::Kube { target, port } => (target, *port),
        };
        let context = match &self.kube {
            Some(kube) => kube.context.as_deref(),
            None => with.context.as_deref(),
        };
        let kubectl = Kubectl::find(context)?;
        let namespace = match &with.namespace {
            Some(n) => Some(n.clone()),
            None => self.namespace(&kubectl)?,
        };
        let forward = kubectl.forward(target, port, namespace)?;
        Ok((format!("http://127.0.0.1:{}", forward.port), Some(forward)))
    }

    /// The namespace of the service that the load goes to, which another
    /// plugin may have made for this run.
    fn namespace(&self, kubectl: &Kubectl) -> Result<Option<String>, PprofError> {
        let host = self.target.url.as_deref().and_then(host).unwrap_or_default();
        if self.runner != "kube" {
            return kubectl.namespace_of_ip(host);
        }
        let named = namespace_of_host(host);
        Ok(named.or(self.kube.as_ref().and_then(|k| k.namespace.as_deref())).map(String::from))
    }
}

fn main() -> ExitCode {
    let result = match std::env::args().nth(1).as_deref() {
        Some("setup") => Request::read().and_then(|r| setup(&r)),
        Some("load") => Request::read().and_then(|r| load(&r)),
        Some("report") => Request::read().and_then(|r| report(&r)),
        Some("teardown") => Request::read().and_then(|r| remove(&r.spool())),
        Some("--version") => {
            println!("{} {}", env!("CARGO_PKG_NAME"), env!("CARGO_PKG_VERSION"));
            Ok(())
        }
        None | Some("--help" | "-h") => {
            println!("{USAGE}");
            Ok(())
        }
        // Whatever a later redliner adds.
        Some(_) => Ok(()),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("error: {}", chain(&e));
            ExitCode::FAILURE
        }
    }
}

/// An error with everything that caused it.
fn chain(e: &PprofError) -> String {
    let mut text = e.to_string();
    let mut cause = std::error::Error::source(e);
    while let Some(c) = cause {
        text.push_str(&format!(": {c}"));
        cause = c.source();
    }
    text
}

/// Checks that pprof answers, so that a wrong port costs no load.
fn setup(request: &Request) -> Result<(), PprofError> {
    let with = With::parse(&request.with)?;
    let check = || {
        let (base, _forward) = request.connect(&with)?;
        http::get(&format!("{base}/debug/pprof/"), PATIENCE).map(drop)
    };
    check().map_err(|e| {
        let hint = match &e {
            PprofError::Forward { .. } | PprofError::Get { .. } if request.target.url.is_none() => TOO_EARLY,
            PprofError::Forward { .. } => NOT_THERE,
            _ => return e,
        };
        PprofError::Setup { cause: Box::new(e), hint }
    })
}

/// Takes the profiles: CPU while the load is on, then the heap.
fn load(request: &Request) -> Result<(), PprofError> {
    let with = With::parse(&request.with)?;
    let spool = request.spool();
    create_private(&spool).map_err(|source| PprofError::File { path: spool.clone(), source })?;
    let (base, _forward) = request.connect(&with)?;
    eprintln!("profiling the CPU for {}s", with.seconds);
    let cpu = profile(
        &format!("{base}/debug/pprof/profile?seconds={}", with.seconds),
        Duration::from_secs(with.seconds) + PATIENCE,
        &spool.join("cpu.pb.gz"),
    );
    let heap = profile(&format!("{base}/debug/pprof/heap"), PATIENCE, &spool.join("heap.pb.gz"));
    match (cpu, heap) {
        (Err(cpu), Err(heap)) => {
            eprintln!("error: {}", chain(&heap));
            Err(cpu)
        }
        (cpu, heap) => cpu.and(heap),
    }
}

fn profile(url: &str, limit: Duration, to: &Path) -> Result<(), PprofError> {
    let body = http::get(url, limit)?;
    // pprof always answers with gzip.
    if !body.starts_with(&[0x1f, 0x8b]) {
        return Err(PprofError::NotAProfile(url.to_string()));
    }
    fs::write(to, body).map_err(|source| PprofError::File { path: to.to_path_buf(), source })
}

/// Moves the profiles to the report, or next to the config if the report is
/// not on this machine.
fn report(request: &Request) -> Result<(), PprofError> {
    let spool = request.spool();
    let taken: Vec<&str> = ["cpu.pb.gz", "heap.pb.gz"].into_iter().filter(|f| spool.join(f).exists()).collect();
    if taken.is_empty() {
        if !spool.exists() {
            eprintln!("no profiles: redliner did not say that the load started; that needs redliner 0.11 or later");
        } else {
            eprintln!("no profiles were taken");
        }
        return Ok(());
    }
    let dir = match &request.report_dir {
        Some(dir) => dir.join("pprof"),
        None => {
            eprintln!("the report stays in the pod; pass --out to keep it and the profiles together");
            let here = std::env::current_dir().map_err(|source| PprofError::File { path: ".".into(), source })?;
            here.join(format!("pprof-{}", request.id))
        }
    };
    fs::create_dir_all(&dir).map_err(|source| PprofError::File { path: dir.clone(), source })?;
    for file in taken {
        // Not a rename: the two are often on different file systems.
        let to = dir.join(file);
        fs::copy(spool.join(file), &to).map_err(|source| PprofError::File { path: to, source })?;
    }
    eprintln!("profiles in {}", dir.display());
    remove(&spool)
}

fn remove(spool: &Path) -> Result<(), PprofError> {
    match fs::remove_dir_all(spool) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => {
            Err(PprofError::File { path: spool.to_path_buf(), source: e })
        }
        _ => Ok(()),
    }
}

/// Fails if it exists: the temporary directory may be shared.
fn create_private(dir: &Path) -> io::Result<()> {
    let mut builder = fs::DirBuilder::new();
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(dir)
}

/// The host in a URL, without its port; an IPv6 address without its brackets.
fn host(url: &str) -> Option<&str> {
    let rest = url.split_once("://")?.1;
    let authority = rest.split(['/', '?', '#']).next()?;
    let address = authority.rsplit('@').next()?;
    match address.strip_prefix('[') {
        Some(v6) => v6.split(']').next(),
        None => address.split(':').next(),
    }
}

/// `app` in `api.app` and `api.app.svc.cluster.local`, as a pod names it.
fn namespace_of_host(host: &str) -> Option<&str> {
    let mut labels = host.split('.');
    let (_, namespace, kind) = (labels.next()?, labels.next()?, labels.next());
    let is_ip = host.parse::<std::net::IpAddr>().is_ok();
    (!is_ip && !namespace.is_empty() && matches!(kind, None | Some("svc"))).then_some(namespace)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hosts_and_their_namespaces() {
        for (url, want_host, want_namespace) in [
            ("http://api.redliner-env-7-0:8080/x", "api.redliner-env-7-0", Some("redliner-env-7-0")),
            ("http://api.app.svc.cluster.local", "api.app.svc.cluster.local", Some("app")),
            ("http://u:p@api:80/?a=b.c", "api", None),
            ("https://api.example.com/", "api.example.com", None),
            ("http://10.43.0.7:8080", "10.43.0.7", None),
            ("http://[fd00::7]:8080", "fd00::7", None),
        ] {
            assert_eq!(host(url), Some(want_host), "{url}");
            assert_eq!(namespace_of_host(want_host), want_namespace, "{url}");
        }
    }
}
