//! `redliner kube`: the same load test, run as a Kubernetes Job.
//!
//! The resolved config, the files it names and the credentials it reads from
//! the environment go into one Secret; a Job mounts it and runs the published
//! image. The cluster is driven through `kubectl`, so it works with whatever
//! access `kubectl` has. With `--out`, a helper container keeps the pod up
//! until the reports are copied out of it. The Job owns the Secret, so deleting the Job (or its
//! TTL running out) removes everything.

use std::collections::BTreeMap;
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime};

use base64::Engine as _;
use serde::Deserialize;
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;
use tokio::sync::watch;

use crate::cli::KubeArgs;
use crate::config::{parse_target_url, Config};
use crate::interrupt::Stop;
use crate::report::{adopt_report_dir, at, run_stamp};
use crate::run::Exit;

/// Where the bundled files are mounted in the pod.
const CONFIG_DIR: &str = "/etc/redliner";
const CONFIG_FILE: &str = "redliner.yaml";
/// The API server's limit on one Secret's data.
const MAX_SECRET_BYTES: usize = 1024 * 1024;
/// A finished Job stays this long, for `kubectl logs`.
const JOB_TTL_SECONDS: u32 = 3600;
/// What a stopped pod gets on top of `target.timeout` to print its summary.
const GRACE_SECONDS: u64 = 10;
/// The container's name; a service mesh may add others to the pod.
const CONTAINER: &str = "redliner";
/// Holds the pod open after redliner exits, so its reports can be copied: the
/// main image has no `tar`, and nothing can `exec` into an exited container.
const HELPER: &str = "reports";
const HELPER_IMAGE: &str = "busybox:1.37";
/// The main image's `nonroot` user; busybox would run as root.
const HELPER_USER: u32 = 65532;
/// Where the pod writes its reports.
const REPORT_DIR: &str = "/tmp/reports";
/// Tells the helper that the reports are safe and it can exit.
const COPIED_MARKER: &str = "/tmp/.redliner-copied";
/// What a stopped pod gets on top of its grace period to be copied from.
const COPY_GRACE_SECONDS: u64 = 600;
/// Waits for the marker. Should the client be gone, it gives up once there has
/// been no redliner process for 10 minutes, so the Job always finishes. A copy
/// under way (`tar`) gets up to 2 hours.
const HELPER_SCRIPT: &str = "trap '' TERM; n=0; \
    while [ ! -e \"$0\" ] && { [ $n -lt 600 ] || { [ $n -lt 7200 ] && pidof tar >/dev/null; }; }; do \
    if pidof redliner >/dev/null; then n=0; else n=$((n+1)); fi; sleep 1; done";
/// Returns once redliner has exited. `pidof` doesn't match the shell itself.
const DRAIN_SCRIPT: &str = "while pidof redliner >/dev/null; do sleep 0.2; done";
/// How `run.rs` starts the line that announces a phase or a replay. The first
/// one follows the warmup.
const ATTACK_PREFIX: &[u8] = b"attack: ";
/// How long the pod may take to start, image pull included.
const START_TIMEOUT: Duration = Duration::from_secs(300);
/// Tries at copying the reports; the helper may start after redliner is done.
const COPY_ATTEMPTS: u32 = 3;
const POLL_INTERVAL: Duration = Duration::from_secs(1);
/// How long a pod's exit may trail the end of its log stream.
const SETTLE_TIMEOUT: Duration = Duration::from_secs(5);
/// Tries at reading the pod before the cluster counts as unreachable.
const POLL_ATTEMPTS: u32 = 5;
/// Waiting reasons that retrying doesn't fix.
const FATAL_WAITS: [&str; 5] = [
    "ImagePullBackOff",
    "InvalidImageName",
    "ErrImageNeverPull",
    "CreateContainerConfigError",
    "CreateContainerError",
];

#[derive(Debug, thiserror::Error)]
pub enum KubeError {
    #[error("--out does not apply to --dry-run: nothing would copy the reports out of the pod")]
    OutDryRun,
    #[error("--out {0:?}: `kubectl cp` takes a path with a colon for a pod's name; use another, or a relative one")]
    OutColon(String),
    #[error("report directory")]
    ReportDir(#[source] io::Error),
    #[error("the reports are still in the pod: {cause}\nwithin 10 minutes of the run's end, retry with: {retry}")]
    Copy { cause: Box<KubeError>, retry: String },
    #[error("target {0} is the pod itself when run in the cluster; use the Service's name, e.g. http://my-svc.my-namespace")]
    Loopback(String),
    #[error("read {}", path.display())]
    File {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error("environment variable {name}")]
    Env {
        name: String,
        #[source]
        source: std::env::VarError,
    },
    #[error("the config and its files are {0} bytes; Kubernetes allows {MAX_SECRET_BYTES} in one Secret, so use a smaller log or pool file")]
    TooLarge(usize),
    #[error("encode json")]
    Json(#[from] serde_json::Error),
    #[error("neither kubectl nor k3s is on PATH")]
    NoKubectl,
    #[error("run kubectl")]
    Spawn(#[source] io::Error),
    #[error("kubectl {command}: {stderr}")]
    Kubectl { command: String, stderr: String },
    #[error("the pod did not start: {0}")]
    NotStarted(String),
    #[error("the pod is gone; was job {0} deleted?")]
    PodGone(String),
    #[error("the pod died: {0}")]
    PodDied(String),
}

/// Everything a run reads from this machine: nothing in it refers to a local
/// path or variable any more.
#[derive(Debug, PartialEq)]
struct Bundle {
    /// File name under [`CONFIG_DIR`] -> contents.
    files: BTreeMap<String, Vec<u8>>,
    /// Credential variables the config names.
    env: BTreeMap<String, String>,
    /// How long a stopped run may take to finish its in-flight requests.
    grace_seconds: u64,
    /// The client copies the reports out, so the pod needs a helper.
    keep_reports: bool,
}

impl Bundle {
    fn new(mut cfg: Config, keep_reports: bool) -> Result<Self, KubeError> {
        let mut files = BTreeMap::new();
        let mut take = |name: String, path: &mut String| {
            // Validation has read it once already, which empties a pipe.
            let contents = std::fs::metadata(&*path)
                .and_then(|m| if m.is_file() { Ok(()) } else { Err(io::Error::other("not a regular file")) })
                .and_then(|()| std::fs::read(&*path))
                .map_err(|source| KubeError::File { path: PathBuf::from(&*path), source })?;
            *path = name.clone();
            files.insert(name, contents);
            Ok::<_, KubeError>(())
        };
        for (i, p) in cfg.data.pools.values_mut().filter(|p| p.pool_type == "file").enumerate() {
            take(format!("pool-{i}"), &mut p.path)?;
        }
        if let Some(r) = &mut cfg.replay {
            take("replay".into(), &mut r.source)?;
        }
        // They run on this machine, around the Job.
        cfg.plugins.clear();
        // Loading the config already copied these into `query`.
        for s in &mut cfg.scenarios {
            s.request.query_file.clear();
        }
        for h in &mut cfg.data.harvest {
            h.request.query_file.clear();
        }
        if cfg.report.junit && !keep_reports {
            eprintln!("warning: report.junit is ignored by `redliner kube`: the reports are discarded with the pod (use --out to keep them)");
            cfg.report.junit = false;
        }
        cfg.report.dir = REPORT_DIR.into();
        if !keep_reports {
            // Discarded too, so don't fill the node's disk with the raw stream.
            cfg.report.keep_raw = Some(false);
        }

        let mut env = BTreeMap::new();
        for name in cfg.target.auth.env_vars() {
            let value = std::env::var(name)
                .map_err(|source| KubeError::Env { name: name.into(), source })?;
            env.insert(name.to_string(), value);
        }
        // JSON is YAML, so this loads like any other config file.
        files.insert(CONFIG_FILE.into(), serde_json::to_vec(&cfg)?);

        let size = files.values().map(Vec::len).sum::<usize>() + env.values().map(String::len).sum::<usize>();
        if size > MAX_SECRET_BYTES {
            return Err(KubeError::TooLarge(size));
        }
        let copying = if keep_reports { COPY_GRACE_SECONDS } else { 0 };
        let grace_seconds = cfg.target.timeout.as_std().as_secs() + GRACE_SECONDS + copying;
        Ok(Self { files, env, grace_seconds, keep_reports })
    }

    /// `owner` is the uid of the Job called `name`, once it exists.
    fn secret(&self, name: &str, owner: Option<&str>) -> Value {
        let encode = |v: &[u8]| base64::engine::general_purpose::STANDARD.encode(v);
        let data: BTreeMap<String, String> = self
            .files
            .iter()
            .map(|(k, v)| (k.clone(), encode(v)))
            .chain(self.env.iter().map(|(k, v)| (env_key(k), encode(v.as_bytes()))))
            .collect();
        let mut secret = json!({
            "apiVersion": "v1",
            "kind": "Secret",
            "metadata": { "name": name, "labels": { "app": "redliner" } },
            "data": data,
        });
        if let Some(uid) = owner {
            secret["metadata"]["ownerReferences"] =
                json!([{ "apiVersion": "batch/v1", "kind": "Job", "name": name, "uid": uid }]);
        }
        secret
    }

    fn job(&self, name: &str, image: &str) -> Value {
        let env: Vec<Value> = self
            .env
            .keys()
            .map(|k| json!({ "name": k, "valueFrom": { "secretKeyRef": { "name": name, "key": env_key(k) } } }))
            .collect();
        // Listed one by one so the credentials aren't also mounted as files.
        let items: Vec<Value> = self.files.keys().map(|k| json!({ "key": k, "path": k })).collect();
        let mut job = json!({
            "apiVersion": "batch/v1",
            "kind": "Job",
            "metadata": { "name": name, "labels": { "app": "redliner" } },
            "spec": {
                // A load test runs once: a failed SLO is a result, not a crash.
                "backoffLimit": 0,
                "ttlSecondsAfterFinished": JOB_TTL_SECONDS,
                "template": {
                    "metadata": { "labels": { "app": "redliner" } },
                    "spec": {
                        "restartPolicy": "Never",
                        "terminationGracePeriodSeconds": self.grace_seconds,
                        // Keeps redliner from being PID 1, which ignores the
                        // stop signal until redliner handles it (at the first
                        // request) and would then start the load regardless.
                        "shareProcessNamespace": true,
                        "automountServiceAccountToken": false,
                        "containers": [{
                            "name": CONTAINER,
                            "image": image,
                            "args": ["--config", format!("{CONFIG_DIR}/{CONFIG_FILE}")],
                            "env": env,
                            "securityContext": {
                                "runAsNonRoot": true,
                                "readOnlyRootFilesystem": true,
                                "allowPrivilegeEscalation": false,
                                "capabilities": { "drop": ["ALL"] },
                                "seccompProfile": { "type": "RuntimeDefault" },
                            },
                            // No CPU limit: throttling the load generator
                            // would show up as target latency.
                            "resources": {
                                "requests": { "cpu": "100m", "memory": "64Mi" },
                                "limits": { "memory": "1Gi" },
                            },
                            "volumeMounts": [
                                { "name": "config", "mountPath": CONFIG_DIR, "readOnly": true },
                                { "name": "tmp", "mountPath": "/tmp" },
                            ],
                        }],
                        "volumes": [
                            { "name": "config", "secret": { "secretName": name, "items": items } },
                            { "name": "tmp", "emptyDir": {} },
                        ],
                    },
                },
            },
        });
        if self.keep_reports {
            let pod = &mut job["spec"]["template"]["spec"];
            // Runs first, so an image that can't be pulled stops the run
            // before it fires anything. The mode lets any --image's user in.
            pod["initContainers"] = json!([helper("reports-init", &["mkdir", "-m", "777", REPORT_DIR])]);
            if let Some(containers) = pod["containers"].as_array_mut() {
                containers.push(helper(HELPER, &["sh", "-c", HELPER_SCRIPT, COPIED_MARKER]));
            }
        }
        job
    }
}

fn helper(name: &str, command: &[&str]) -> Value {
    json!({
        "name": name,
        "image": HELPER_IMAGE,
        "command": command,
        "securityContext": {
            "runAsNonRoot": true,
            "runAsUser": HELPER_USER,
            "readOnlyRootFilesystem": true,
            "allowPrivilegeEscalation": false,
            "capabilities": { "drop": ["ALL"] },
            "seccompProfile": { "type": "RuntimeDefault" },
        },
        "resources": {
            "requests": { "cpu": "10m", "memory": "16Mi" },
            "limits": { "memory": "128Mi" },
        },
        "volumeMounts": [{ "name": "tmp", "mountPath": "/tmp" }],
    })
}

/// The Secret key of a credential variable; the dot keeps it apart from the
/// file names.
fn env_key(name: &str) -> String {
    format!("env.{name}")
}

/// Unique per run, so a re-run never collides with the last one.
fn job_name(now: SystemTime) -> String {
    format!("redliner-{}", run_stamp(now))
}

/// Refuses what can't work in a pod, whatever the cluster.
pub fn check(args: &KubeArgs, cfg: &Config) -> Result<(), KubeError> {
    if let Some(out) = &args.run.out {
        if args.dry_run {
            return Err(KubeError::OutDryRun);
        }
        if out.contains(':') {
            return Err(KubeError::OutColon(out.clone()));
        }
    }
    check_target(&cfg.target.url)
}

fn check_target(url: &str) -> Result<(), KubeError> {
    // Validation already parsed it.
    let Ok(parsed) = parse_target_url("target.url", url) else { return Ok(()) };
    let host = parsed.host_str().unwrap_or_default();
    let ip = host.trim_matches(['[', ']']).parse::<std::net::IpAddr>();
    if host == "localhost" || ip.is_ok_and(|ip| ip.is_loopback() || ip.is_unspecified()) {
        return Err(KubeError::Loopback(url.to_string()));
    }
    Ok(())
}

/// Runs `cfg` in the cluster: streams the pod's output and returns its exit
/// code as this process's own, and where `--out` put the reports. On an
/// interrupt the Job is deleted, which makes the pod stop firing and print its
/// partial summary. `arm` is called just before there is something in the
/// cluster to delete, and `loading` learns when the measured load starts.
pub async fn run(
    args: &KubeArgs,
    cfg: Config,
    arm: impl FnOnce() -> Stop,
    loading: Option<&watch::Sender<bool>>,
) -> Result<(Exit, Option<PathBuf>), KubeError> {
    let bundle = Bundle::new(cfg, args.run.out.is_some())?;
    let name = job_name(SystemTime::now());
    let job = bundle.job(&name, &args.image);
    if args.dry_run {
        let list = json!({ "apiVersion": "v1", "kind": "List", "items": [bundle.secret(&name, None), job] });
        println!("{}", serde_json::to_string_pretty(&list)?);
        return Ok((Exit::Ok, None));
    }

    let kubectl = Kubectl::find(args).await?;
    // Before the Job: a directory that can't be written must not cost a run.
    let copy = args.run.out.as_deref().map(|out| ReportCopy::new(out, &name)).transpose()?;
    let stop = arm();

    // The Job first: its uid makes it the Secret's owner from the start. The
    // pod can't start before the Secret exists.
    eprintln!("kube: creating job {name}");
    let uid = kubectl.create(&job).await?;
    let started = async {
        kubectl.create(&bundle.secret(&name, Some(&uid))).await?;
        kubectl.wait_started(&name).await
    };
    let started = tokio::select! {
        r = started => r.map(|()| true),
        () = stop.stopped() => Ok(false),
    };
    if !matches!(started, Ok(true)) {
        // There is no result to keep, so leave nothing behind.
        if let Err(e) = kubectl.delete(&name).await {
            eprintln!("kube: job {name} may still exist: {e}");
        }
        started?;
        return Ok((Exit::Interrupted, None));
    }

    let deleted = AtomicBool::new(false);
    let drain_limit = Duration::from_secs(bundle.grace_seconds.saturating_sub(COPY_GRACE_SECONDS));
    let follow = kubectl.follow(&name, &deleted, drain_limit, loading);
    tokio::pin!(follow);
    let ended = tokio::select! {
        r = &mut follow => Some(r),
        () = stop.stopped() => None,
    };
    if ended.is_none() {
        kubectl.delete(&name).await?;
        // Without a helper, the pod vanishing is how following ends.
        deleted.store(copy.is_some(), Ordering::Relaxed);
    }
    if let Some(Err(_)) = ended {
        // Without a way to follow the pod, nothing would stop its load.
        if let Err(e) = kubectl.delete(&name).await {
            eprintln!("kube: job {name} may still exist: {e}");
        }
    }
    let finish = async {
        match ended {
            // Shows the partial summary.
            None => drop(follow.await),
            Some(Err(_)) if copy.is_some() => kubectl.drained(&name, drain_limit).await,
            Some(_) => {}
        }
        match &copy {
            Some(c) => c.collect(&kubectl, &name).await,
            None => Ok(None),
        }
    };
    let copied = tokio::select! {
        r = finish => r,
        () = stop.hurried() => {
            if let Some(c) = &copy {
                c.discard();
            }
            Ok(None)
        }
    };
    match ended {
        None => copied.map(|dir| (Exit::Interrupted, dir)),
        Some(Ok(exit)) => copied.map(|dir| (exit, dir)),
        Some(Err(e)) => {
            // Why the run died matters more than its reports.
            if let Err(e) = copied {
                eprintln!("kube: {e}");
            }
            Err(e)
        }
    }
}

/// Brings the pod's report directory to `--out`.
struct ReportCopy {
    out: String,
    /// Inside `out`, so a finished copy moves into place in one step.
    staging: String,
}

impl Drop for ReportCopy {
    /// Leaves no empty staging directory behind; one with files stays.
    fn drop(&mut self) {
        let _ = std::fs::remove_dir(&self.staging);
    }
}

impl ReportCopy {
    fn new(out: &str, job: &str) -> Result<Self, KubeError> {
        let staging = format!("{out}/.{job}");
        std::fs::create_dir_all(&staging)
            .map_err(at(Path::new(&staging)))
            .map_err(KubeError::ReportDir)?;
        Ok(Self { out: out.into(), staging })
    }

    /// Removes what was copied so far, best effort.
    fn discard(&self) {
        let _ = std::fs::remove_dir_all(&self.staging);
    }

    /// Returns the new report directory, if the run got as far as making one.
    async fn collect(&self, kubectl: &Kubectl, job: &str) -> Result<Option<PathBuf>, KubeError> {
        let pod = match kubectl.pod_name(job).await {
            Ok(pod) => pod,
            Err(e) => {
                self.discard();
                return Err(e);
            }
        };
        if let Err(e) = kubectl.copy_reports(&pod, &self.staging).await {
            self.discard();
            let mut retry = vec![kubectl.program];
            retry.extend(kubectl.prefix.iter().map(String::as_str));
            let source = format!("{pod}:{REPORT_DIR}");
            retry.extend(["cp", "-c", HELPER, &source, &self.out]);
            return Err(KubeError::Copy { cause: Box::new(e), retry: retry.join(" ") });
        }
        // Lets the pod finish. If this fails, the helper times out by itself.
        let _ = kubectl.output(&["exec", &pod, "-c", HELPER, "--", "touch", COPIED_MARKER], None).await;
        let dir = adopt_report_dir(Path::new(&self.out), Path::new(&self.staging)).map_err(KubeError::ReportDir)?;
        match &dir {
            Some(dir) => eprintln!("kube: reports in {}", dir.display()),
            None => eprintln!("kube: the run left no report"),
        }
        Ok(dir)
    }
}

/// The `kubectl` to run, with the flags every call needs.
struct Kubectl {
    program: &'static str,
    prefix: Vec<String>,
}

impl Kubectl {
    /// `kubectl`, or the one inside the `k3s` binary.
    async fn find(args: &KubeArgs) -> Result<Self, KubeError> {
        let mut scope = Vec::new();
        for (flag, value) in [("--context", &args.context), ("--namespace", &args.namespace)] {
            if let Some(v) = value {
                scope.push(format!("{flag}={v}"));
            }
        }
        for (program, mut prefix) in [("kubectl", vec![]), ("k3s", vec!["kubectl".to_string()])] {
            prefix.extend(scope.iter().cloned());
            let found = Self { program, prefix };
            match found.output(&["version", "--client"], None).await {
                Err(KubeError::Spawn(e)) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(e),
                Ok(_) => return Ok(found),
            }
        }
        Err(KubeError::NoKubectl)
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut cmd = Command::new(self.program);
        cmd.args(&self.prefix).args(args).stdin(Stdio::null());
        // Ctrl-C is for redliner to handle; kubectl must live on to stream
        // the partial summary.
        #[cfg(unix)]
        cmd.process_group(0);
        cmd
    }

    async fn output(&self, args: &[&str], stdin: Option<&Value>) -> Result<Vec<u8>, KubeError> {
        let mut cmd = self.command(args);
        if stdin.is_some() {
            cmd.stdin(Stdio::piped());
        }
        let mut child = cmd
            // A second Ctrl-C can cut a copy short.
            .kill_on_drop(true)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(KubeError::Spawn)?;
        if let (Some(mut pipe), Some(v)) = (child.stdin.take(), stdin) {
            // A kubectl that exits without reading says why on stderr.
            let _ = pipe.write_all(&serde_json::to_vec(v)?).await;
        }
        let out = child.wait_with_output().await.map_err(KubeError::Spawn)?;
        if !out.status.success() {
            return Err(KubeError::Kubectl {
                command: args.join(" "),
                stderr: String::from_utf8_lossy(&out.stderr).trim().to_string(),
            });
        }
        Ok(out.stdout)
    }

    /// Creates the object and returns its uid.
    async fn create(&self, object: &Value) -> Result<String, KubeError> {
        let uid = self.output(&["create", "-f", "-", "-o", "jsonpath={.metadata.uid}"], Some(object)).await?;
        Ok(String::from_utf8_lossy(&uid).trim().to_string())
    }

    async fn delete(&self, job: &str) -> Result<(), KubeError> {
        self.output(&["delete", "job", job, "--wait=false", "--ignore-not-found"], None).await?;
        Ok(())
    }

    /// The state of the Job's pod, riding out a brief loss of the API server.
    async fn pod(&self, job: &str) -> Result<PodState, KubeError> {
        let selector = format!("job-name={job}");
        let mut attempt = 1;
        loop {
            match self.output(&["get", "pods", "-l", &selector, "-o", "json"], None).await {
                Ok(json) => return Ok(PodState::from(serde_json::from_slice::<PodList>(&json)?)),
                Err(e) if attempt == POLL_ATTEMPTS => return Err(e),
                Err(_) => attempt += 1,
            }
            tokio::time::sleep(POLL_INTERVAL).await;
        }
    }

    async fn pod_name(&self, job: &str) -> Result<String, KubeError> {
        let selector = format!("job-name={job}");
        let name = self
            .output(&["get", "pods", "-l", &selector, "-o", "jsonpath={.items[0].metadata.name}"], None)
            .await?;
        Ok(String::from_utf8_lossy(&name).trim().to_string())
    }

    async fn copy_reports(&self, pod: &str, dest: &str) -> Result<(), KubeError> {
        let source = format!("{pod}:{REPORT_DIR}");
        let mut attempt = 1;
        loop {
            match self.output(&["cp", "-c", HELPER, "--retries=3", &source, dest], None).await {
                Ok(_) => return Ok(()),
                Err(e) if attempt == COPY_ATTEMPTS => return Err(e),
                Err(_) => attempt += 1,
            }
            tokio::time::sleep(POLL_INTERVAL).await;
        }
    }

    async fn wait_started(&self, job: &str) -> Result<(), KubeError> {
        let deadline = Instant::now() + START_TIMEOUT;
        let mut shown = String::new();
        loop {
            let why = match self.pod(job).await? {
                PodState::Running | PodState::Exited { .. } => return Ok(()),
                PodState::Failed(why) => return Err(KubeError::NotStarted(why)),
                PodState::Missing => "no pod yet".to_string(),
                PodState::Waiting(why) => why,
            };
            if Instant::now() >= deadline {
                return Err(KubeError::NotStarted(format!("{why} after {START_TIMEOUT:?}")));
            }
            if why != shown {
                eprintln!("kube: waiting for the pod: {why}");
                shown = why;
            }
            tokio::time::sleep(POLL_INTERVAL).await;
        }
    }

    /// Waits, for at most `limit`, until redliner has exited, by asking the
    /// helper: the pod's status can't tell. While a pod is being deleted, the
    /// kubelet reports no container's exit until all of them have exited, and
    /// the helper waits for its reports to be copied first.
    async fn drained(&self, job: &str, limit: Duration) {
        let Ok(pod) = self.pod_name(job).await else { return };
        let mut cmd = self.command(&["exec", &pod, "-c", HELPER, "--", "sh", "-c", DRAIN_SCRIPT]);
        cmd.stdout(Stdio::null()).stderr(Stdio::null()).kill_on_drop(true);
        // If it fails, the copy that follows says why.
        let _ = tokio::time::timeout(limit, cmd.status()).await;
    }

    /// Streams the pod's output until it exits, and returns its exit code.
    /// Once `deleted` is set (only for a pod with a helper), the exit code
    /// can't be read any more, and it returns when redliner is gone.
    async fn follow(
        &self,
        job: &str,
        deleted: &AtomicBool,
        drain_limit: Duration,
        started: Option<&watch::Sender<bool>>,
    ) -> Result<Exit, KubeError> {
        // By label, which still finds the pod while its Job is being deleted.
        let selector = format!("job-name={job}");
        let mut complete = self.logs(&selector, &["-f", "--tail=-1"], started).await?;
        loop {
            let settled = Instant::now() + SETTLE_TIMEOUT;
            loop {
                if deleted.load(Ordering::Relaxed) {
                    self.drained(job, drain_limit).await;
                    if !complete {
                        self.logs(&selector, &["--tail=40"], None).await?;
                    }
                    return Ok(Exit::Interrupted);
                }
                match self.pod(job).await? {
                    PodState::Exited { code, reason } => {
                        if !complete {
                            // The stream broke, maybe before the summary.
                            self.logs(&selector, &["--tail=40"], None).await?;
                        }
                        return exit_of(code, &reason);
                    }
                    PodState::Failed(why) => return Err(KubeError::PodDied(why)),
                    PodState::Missing => return Err(KubeError::PodGone(job.to_string())),
                    PodState::Running | PodState::Waiting(_) => {}
                }
                if Instant::now() >= settled {
                    break;
                }
                tokio::time::sleep(POLL_INTERVAL).await;
            }
            eprintln!("kube: the log stream ended early; reattaching");
            complete = self.logs(&selector, &["-f", "--tail=5"], started).await?;
        }
    }

    /// Passes the logs through; false when kubectl failed. `started` learns of
    /// the line that redliner prints when the measured load starts.
    async fn logs(
        &self,
        selector: &str,
        flags: &[&str],
        started: Option<&watch::Sender<bool>>,
    ) -> Result<bool, KubeError> {
        let mut cmd = self.command(&["logs", "-l", selector, "-c", CONTAINER]);
        // Not followed any more: it must not go on printing to the terminal.
        cmd.kill_on_drop(true);
        cmd.args(flags);
        let Some(started) = started else {
            return Ok(cmd.status().await.map_err(KubeError::Spawn)?.success());
        };
        let mut child = cmd.stdout(Stdio::piped()).spawn().map_err(KubeError::Spawn)?;
        if let Some(out) = child.stdout.take() {
            let mut lines = BufReader::new(out);
            let mut line = Vec::new();
            while matches!(lines.read_until(b'\n', &mut line).await, Ok(n) if n > 0) {
                // A reader that went away (`| head`) must not end the run.
                let mut stdout = io::stdout().lock();
                let _ = stdout.write_all(&line).and_then(|()| stdout.flush());
                if line.starts_with(ATTACK_PREFIX) {
                    started.send_replace(true);
                }
                line.clear();
            }
        }
        Ok(child.wait().await.map_err(KubeError::Spawn)?.success())
    }
}

/// The pod's exit code as redliner's own; any other code isn't redliner's.
fn exit_of(code: i32, reason: &str) -> Result<Exit, KubeError> {
    [Exit::Ok, Exit::SloFailed, Exit::Error, Exit::Interrupted]
        .into_iter()
        .find(|e| e.code() == code)
        .ok_or_else(|| KubeError::PodDied(format!("{reason} (exit code {code})")))
}

#[derive(Debug, PartialEq)]
enum PodState {
    Missing,
    Waiting(String),
    Running,
    Exited { code: i32, reason: String },
    /// It never ran, or was killed from outside (e.g. evicted).
    Failed(String),
}

impl From<PodList> for PodState {
    fn from(list: PodList) -> Self {
        let Some(Pod { status }) = list.items.into_iter().next() else { return Self::Missing };
        // While an init container waits, redliner only says PodInitializing.
        let blocked = status
            .init_container_statuses
            .iter()
            .filter_map(|c| c.state.waiting.as_ref())
            .find(|w| FATAL_WAITS.contains(&w.reason.as_str()));
        if let Some(w) = blocked {
            return Self::Failed(describe(&w.reason, &w.message));
        }
        let state = status
            .container_statuses
            .into_iter()
            .find(|c| c.name == CONTAINER)
            .unwrap_or_default()
            .state;
        if let Some(t) = state.terminated {
            return Self::Exited { code: t.exit_code, reason: t.reason };
        }
        if status.phase == "Failed" {
            return Self::Failed(describe(&status.reason, &status.message));
        }
        if state.running.is_some() {
            return Self::Running;
        }
        if let Some(w) = state.waiting {
            let why = describe(&w.reason, &w.message);
            return if FATAL_WAITS.contains(&w.reason.as_str()) { Self::Failed(why) } else { Self::Waiting(why) };
        }
        // Not on a node yet: the scheduler says why.
        let unscheduled = status.conditions.iter().find(|c| c.kind == "PodScheduled" && c.status == "False");
        Self::Waiting(unscheduled.map_or(status.phase, |c| describe(&c.reason, &c.message)))
    }
}

fn describe(reason: &str, message: &str) -> String {
    if message.is_empty() { reason.to_string() } else { format!("{reason}: {message}") }
}

/// The parts of `kubectl get pods -o json` that [`PodState`] reads.
#[derive(Deserialize)]
struct PodList {
    items: Vec<Pod>,
}

#[derive(Deserialize)]
struct Pod {
    #[serde(default)]
    status: PodStatus,
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct PodStatus {
    phase: String,
    reason: String,
    message: String,
    conditions: Vec<Condition>,
    init_container_statuses: Vec<ContainerStatus>,
    container_statuses: Vec<ContainerStatus>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct Condition {
    #[serde(rename = "type")]
    kind: String,
    status: String,
    reason: String,
    message: String,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct ContainerStatus {
    name: String,
    state: ContainerState,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct ContainerState {
    waiting: Option<Waiting>,
    running: Option<Value>,
    terminated: Option<Terminated>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct Waiting {
    reason: String,
    message: String,
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct Terminated {
    exit_code: i32,
    reason: String,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::load_config_file;

    fn tempdir(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("redliner-kube-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn load(dir: &std::path::Path, yaml: &str) -> Config {
        let p = dir.join("local.yaml");
        std::fs::write(&p, yaml).unwrap();
        load_config_file(&p).unwrap()
    }

    fn state(status: Value) -> PodState {
        let list = json!({ "items": [{ "status": status }] });
        serde_json::from_value::<PodList>(list).unwrap().into()
    }

    /// Unpacks the bundle somewhere else and loads it as the pod would.
    fn reload(b: &Bundle, dir: &std::path::Path) -> Config {
        for (name, contents) in &b.files {
            std::fs::write(dir.join(name), contents).unwrap();
        }
        load_config_file(&dir.join(CONFIG_FILE)).unwrap()
    }

    #[test]
    fn bundle_carries_every_file_the_config_names() {
        let (local, pod) = (tempdir("local"), tempdir("pod"));
        std::fs::create_dir(local.join("queries")).unwrap();
        std::fs::write(local.join("queries/q.graphql"), "query Q { a }").unwrap();
        std::fs::write(local.join("ids.txt"), "1\n2\n").unwrap();
        std::fs::write(local.join("log.har"), "{}").unwrap();
        let cfg = load(
            &local,
            "target: { url: 'http://svc/graphql' }\n\
             data: { pools: { ids: { type: file, path: ids.txt }, n: { type: range, min: 1, max: 2 } } }\n\
             replay: { source: log.har }\n\
             scenarios:\n  - name: Q\n    match: { operation: Q }\n    request: { query_file: queries/q.graphql, variables: { id: '{{ids}}' } }\n",
        );
        let b = Bundle::new(cfg, false).unwrap();
        std::fs::remove_dir_all(&local).unwrap();

        let cfg = reload(&b, &pod);
        assert_eq!(cfg.scenarios[0].request.query, "query Q { a }");
        assert_eq!(std::fs::read_to_string(&cfg.data.pools["ids"].path).unwrap(), "1\n2\n");
        let replay = cfg.replay.unwrap();
        assert_eq!(std::fs::read_to_string(&replay.source).unwrap(), "{}");
        // The bundled name has no extension to infer it from.
        assert_eq!(replay.format, "har");
    }

    /// Every example config must mean the same thing in the pod.
    #[test]
    fn example_configs_survive_the_round_trip() {
        let configs = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../configs");
        for name in ["graphql-catalog", "replay-example", "rest-example"] {
            let mut want = load_config_file(&configs.join(name).join("redliner.yaml")).unwrap();
            let pod = tempdir(name);
            let mut got = reload(&Bundle::new(want.clone(), false).unwrap(), &pod);
            for c in [&mut want, &mut got] {
                c.report = Default::default();
                c.data.pools.values_mut().for_each(|p| p.path.clear());
                c.scenarios.iter_mut().for_each(|s| s.request.query_file.clear());
                if let Some(r) = &mut c.replay {
                    r.source.clear();
                }
            }
            assert_eq!(serde_json::to_value(&got).unwrap(), serde_json::to_value(&want).unwrap(), "{name}");
        }
    }

    #[test]
    fn credentials_reach_the_pod_only_through_the_secret() {
        std::env::set_var("RL_KUBE_TEST_TOKEN", "s3cret");
        let cfg = load(
            &tempdir("auth"),
            "target: { url: 'http://svc', protocol: rest, auth: { type: bearer, token_env: RL_KUBE_TEST_TOKEN }, headers: { X-Api-Key: k123 } }\n\
             scenarios: [{ name: a, request: { method: GET, path: / } }]\n",
        );
        let b = Bundle::new(cfg, false).unwrap();
        let secret = b.secret("j", Some("u1"));
        assert_eq!(secret["data"]["env.RL_KUBE_TEST_TOKEN"], "czNjcmV0");
        assert_eq!(
            secret["metadata"]["ownerReferences"],
            json!([{ "apiVersion": "batch/v1", "kind": "Job", "name": "j", "uid": "u1" }])
        );

        let job = b.job("j", "img:1");
        let pod = &job["spec"]["template"]["spec"];
        assert_eq!(
            pod["containers"][0]["env"],
            json!([{ "name": "RL_KUBE_TEST_TOKEN", "valueFrom": { "secretKeyRef": { "name": "j", "key": "env.RL_KUBE_TEST_TOKEN" } } }])
        );
        assert_eq!(
            pod["volumes"][0]["secret"]["items"],
            json!([{ "key": "redliner.yaml", "path": "redliner.yaml" }])
        );
        let text = job.to_string();
        assert!(!text.contains("s3cret") && !text.contains("k123"), "{text}");
    }

    const REPORT_YAML: &str = "target: { url: 'http://svc', protocol: rest }\n\
         report: { junit: true, keep_raw: true }\n\
         scenarios: [{ name: a, request: { method: GET, path: / } }]\n";

    #[test]
    fn without_out_the_job_has_no_helper() {
        let dir = tempdir("no-helper");
        let b = Bundle::new(load(&dir, REPORT_YAML), false).unwrap();
        let pod = &b.job("j", "img:1")["spec"]["template"]["spec"];
        assert_eq!(pod["containers"].as_array().unwrap().len(), 1);
        assert_eq!(pod.get("initContainers"), None);
        let cfg = reload(&b, &dir);
        assert_eq!((cfg.report.junit, cfg.report.keep_raw), (false, Some(false)));
    }

    #[test]
    fn keeping_reports_adds_a_helper() {
        let dir = tempdir("helper");
        let grace = |b: &Bundle| b.job("j", "img:1")["spec"]["template"]["spec"]["terminationGracePeriodSeconds"].as_u64().unwrap();
        let plain = Bundle::new(load(&dir, REPORT_YAML), false).unwrap();
        let b = Bundle::new(load(&dir, REPORT_YAML), true).unwrap();
        assert_eq!(grace(&b), grace(&plain) + 600);

        let job = b.job("j", "img:1");
        let pod = &job["spec"]["template"]["spec"];
        let names: Vec<_> = pod["containers"].as_array().unwrap().iter().map(|c| c["name"].as_str().unwrap()).collect();
        assert_eq!(names, ["redliner", "reports"]);
        // Pulls the helper's image before any load can start.
        assert_eq!(pod["initContainers"][0]["image"], pod["containers"][1]["image"]);
        for c in [&pod["initContainers"][0], &pod["containers"][1]] {
            // busybox runs as root by default, which runAsNonRoot refuses.
            assert_eq!(c["securityContext"]["runAsUser"], 65532);
            assert_eq!(c["securityContext"]["runAsNonRoot"], true);
            assert_eq!(c["volumeMounts"], json!([{ "name": "tmp", "mountPath": "/tmp" }]));
        }
        let cfg = reload(&b, &dir);
        assert_eq!((cfg.report.junit, cfg.report.keep_raw), (true, Some(true)));
        assert_eq!(cfg.report.dir, "/tmp/reports");
    }

    #[test]
    fn an_oversized_bundle_is_refused() {
        let dir = tempdir("big");
        std::fs::write(dir.join("ids.txt"), "x\n".repeat(MAX_SECRET_BYTES / 2)).unwrap();
        let cfg = load(
            &dir,
            "target: { url: 'http://svc', protocol: rest }\n\
             data: { pools: { ids: { type: file, path: ids.txt } } }\n\
             scenarios: [{ name: a, request: { method: GET, path: '/{{ids}}' } }]\n",
        );
        assert!(matches!(Bundle::new(cfg, false), Err(KubeError::TooLarge(n)) if n > MAX_SECRET_BYTES));
    }

    #[test]
    fn loopback_targets_are_refused() {
        for url in ["http://localhost:8080", "http://127.0.0.1/x", "https://[::1]:8443", "http://0.0.0.0"] {
            assert!(matches!(check_target(url), Err(KubeError::Loopback(_))), "{url}");
        }
        for url in ["http://my-svc", "http://10.0.0.1", "https://localhost.example.com"] {
            assert!(check_target(url).is_ok(), "{url}");
        }
    }

    #[test]
    fn job_names_are_unique_per_millisecond() {
        let t = SystemTime::UNIX_EPOCH + Duration::from_millis(1_700_000_000_042);
        assert_eq!(job_name(t), "redliner-20231114221320-042");
    }

    #[test]
    fn pod_states() {
        let none = serde_json::from_value::<PodList>(json!({ "items": [] })).unwrap();
        assert_eq!(PodState::from(none), PodState::Missing);

        let waiting = |reason: &str| {
            state(json!({ "phase": "Pending", "containerStatuses": [{ "name": "redliner", "state": { "waiting": { "reason": reason } } }] }))
        };
        assert_eq!(waiting("ContainerCreating"), PodState::Waiting("ContainerCreating".into()));
        // Kubernetes would retry for ever, ever more slowly.
        assert_eq!(waiting("ErrImagePull"), PodState::Waiting("ErrImagePull".into()));
        assert_eq!(waiting("ImagePullBackOff"), PodState::Failed("ImagePullBackOff".into()));

        // An init container's image: redliner itself only says PodInitializing.
        assert_eq!(
            state(json!({ "phase": "Pending",
                "initContainerStatuses": [{ "name": "init", "state": { "waiting": { "reason": "ImagePullBackOff", "message": "no busybox" } } }],
                "containerStatuses": [{ "name": "redliner", "state": { "waiting": { "reason": "PodInitializing" } } }] })),
            PodState::Failed("ImagePullBackOff: no busybox".into())
        );

        assert_eq!(
            state(json!({ "phase": "Pending", "conditions": [
                { "type": "PodScheduled", "status": "False", "reason": "Unschedulable", "message": "0/1 nodes" }] })),
            PodState::Waiting("Unschedulable: 0/1 nodes".into())
        );
        assert_eq!(
            state(json!({ "phase": "Running", "containerStatuses": [{ "name": "redliner", "state": { "running": { "startedAt": "x" } } }] })),
            PodState::Running
        );
        assert_eq!(
            state(json!({ "phase": "Failed", "containerStatuses": [
                // A mesh's sidecar outlives redliner.
                { "name": "istio-proxy", "state": { "running": {} } },
                { "name": "redliner", "state": { "terminated": { "exitCode": 1, "reason": "Error" } } }] })),
            PodState::Exited { code: 1, reason: "Error".into() }
        );
        assert_eq!(
            state(json!({ "phase": "Failed", "reason": "Evicted", "message": "low on memory" })),
            PodState::Failed("Evicted: low on memory".into())
        );
    }

    #[test]
    fn only_redliner_exit_codes_pass_through() {
        for e in [Exit::Ok, Exit::SloFailed, Exit::Error, Exit::Interrupted] {
            assert_eq!(exit_of(e.code(), "").unwrap(), e);
        }
        let e = exit_of(137, "OOMKilled").unwrap_err();
        assert_eq!(e.to_string(), "the pod died: OOMKilled (exit code 137)");
    }
}
