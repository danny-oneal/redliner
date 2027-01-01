//! Plugins: programs redliner calls before the load (`setup`), when it starts
//! (`load`), after the reports (`report`) and at the end (`teardown`).
//!
//! One call is one process: the event is its argument, a JSON request its
//! stdin, and `setup` may answer with JSON on stdout. What a plugin does is
//! its own business; nothing here knows. The protocol for plugin authors is
//! in `docs/plugins.md`.

use std::collections::BTreeMap;
use std::future::Future;
use std::io;
use std::path::{Path, PathBuf};
use std::process::{ExitStatus, Stdio};
use std::task::Poll;
use std::time::{Duration, SystemTime};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::watch;

use crate::cli::RunArgs;
use crate::config::{Config, PluginConfig};
use crate::interrupt::Stop;
use crate::report::run_stamp;
use crate::run::Exit;

const PROTOCOL: u32 = 1;
/// What `use: <name>` is called on PATH, before the name.
const PREFIX: &str = "redliner-plugin-";
/// How long `report` and `teardown` may each take, and `load` once the load is
/// over; `setup` has its own.
const LATE_TIMEOUT: Duration = Duration::from_secs(300);
/// What a stopped plugin gets between SIGTERM and SIGKILL.
const GRACE: Duration = Duration::from_secs(10);
/// How often to look whether the processes of a stopped plugin are gone.
const POLL: Duration = Duration::from_millis(50);
/// How long output may trail a plugin's exit. A process it left running can
/// hold the pipes open for good.
const DRAIN: Duration = Duration::from_millis(500);

#[derive(Debug, thiserror::Error)]
pub enum PluginError {
    #[error("plugin {name}: {PREFIX}{name} is not on PATH")]
    NotFound { name: String },
    #[error("plugin {}: not an executable file", .0.display())]
    NotExecutable(PathBuf),
    #[error("plugin directory")]
    Dir(#[source] io::Error),
    #[error("plugin {plugin}: run {event}")]
    Spawn {
        plugin: String,
        event: &'static str,
        #[source]
        source: io::Error,
    },
    #[error("encode plugin request")]
    Request(#[source] serde_json::Error),
    #[error("plugin {plugin}: {event} failed: {status}")]
    Failed { plugin: String, event: &'static str, status: ExitStatus },
    #[error("plugin {plugin}: {event} timed out after {timeout:?}")]
    TimedOut { plugin: String, event: &'static str, timeout: Duration },
    #[error("plugin {plugin}: load was stopped {LATE_TIMEOUT:?} after the load ended")]
    Overran { plugin: String },
    #[error("plugin {plugin}: setup reply")]
    Reply {
        plugin: String,
        #[source]
        source: serde_json::Error,
    },
    #[error("plugin {plugin}: setup reply: {}", errors.join("; "))]
    Target { plugin: String, errors: Vec<String> },
    #[error("plugin {plugin} returned a target URL, but plugin {first} already did")]
    TwoUrls { plugin: String, first: String },
    #[error("no plugin returned a target URL; set target.url or pass --url")]
    NoUrl,
}

/// Where the load comes from, which decides what address reaches the target.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Runner {
    Local,
    Kube { context: Option<String>, namespace: Option<String> },
}

/// How a load ended, for the `report` event.
#[derive(Debug, Clone)]
pub struct Outcome {
    pub exit: Exit,
    /// `None` when the reports are not on this machine.
    pub report_dir: Option<PathBuf>,
    pub started_at: String,
    pub finished_at: String,
}

struct Plugin {
    /// How messages name it.
    label: String,
    program: PathBuf,
    timeout: Duration,
    with: BTreeMap<String, Value>,
    /// Unique to this run and this entry, so the plugin can name what it
    /// creates after it and find it again without `state`.
    id: String,
    /// What its `setup` returned, for its later calls. Never logged.
    state: Value,
}

/// The plugins of one run, and how far they got.
pub struct Plugins {
    list: Vec<Plugin>,
    /// The first `started` had their `setup` called, so they get a `teardown`.
    started: usize,
    /// Where they run: the config file's directory.
    dir: PathBuf,
    runner: Runner,
    /// The target as known so far.
    url: String,
}

#[derive(Serialize)]
struct Request<'a> {
    protocol: u32,
    id: &'a str,
    with: &'a BTreeMap<String, Value>,
    runner: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    kube: Option<KubeScope<'a>>,
    target: RequestTarget<'a>,
    state: &'a Value,
    #[serde(flatten)]
    report: Option<ReportFields<'a>>,
}

#[derive(Serialize)]
struct KubeScope<'a> {
    context: Option<&'a str>,
    namespace: Option<&'a str>,
}

#[derive(Serialize)]
struct RequestTarget<'a> {
    url: Option<&'a str>,
}

#[derive(Serialize)]
struct ReportFields<'a> {
    exit_code: i32,
    passed: bool,
    report_dir: Option<PathBuf>,
    started_at: &'a str,
    finished_at: &'a str,
}

/// What `setup` may answer; an unknown key is a typo, not silence.
#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields, default)]
struct Reply {
    target: ReplyTarget,
    state: Value,
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields, default)]
struct ReplyTarget {
    url: Option<String>,
    headers: BTreeMap<String, String>,
}

/// How a call ended, when it was not an error.
enum Ended {
    Done(Reply),
    /// Stopped by an interrupt.
    Stopped,
}

impl Plugins {
    /// Finds every plugin's program, so that a missing one fails before
    /// anything is set up. `dir` is the config file's directory.
    pub fn find(configs: &[PluginConfig], dir: &Path, runner: Runner) -> Result<Self, PluginError> {
        let dir = std::env::current_dir().map_err(PluginError::Dir)?.join(dir);
        let stamp = run_stamp(SystemTime::now());
        let list = configs
            .iter()
            .enumerate()
            .map(|(i, p)| {
                let (label, program) = locate(p)?;
                Ok(Plugin {
                    label,
                    program,
                    timeout: p.timeout.as_std(),
                    with: p.with.clone(),
                    id: format!("{stamp}-{i}"),
                    state: Value::Null,
                })
            })
            .collect::<Result<_, PluginError>>()?;
        Ok(Self { list, started: 0, dir, runner, url: String::new() })
    }

    /// Calls every `setup` and completes `cfg.target` from the replies; the
    /// command line still wins. False if an interrupt stopped it.
    pub async fn setup(&mut self, cfg: &mut Config, args: &RunArgs, stop: &Stop) -> Result<bool, PluginError> {
        self.url.clone_from(&cfg.target.url);
        let mut url_from: Option<String> = None;
        for i in 0..self.list.len() {
            if stop.is_stopped() {
                return Ok(false);
            }
            self.started = i + 1;
            eprintln!("plugin {}: setup", self.list[i].label);
            let timeout = self.list[i].timeout;
            let reply = match self.call(&self.list[i], "setup", None, timeout, stop.stopped(), stop).await? {
                Ended::Done(reply) => reply,
                Ended::Stopped => return Ok(false),
            };
            let plugin = &mut self.list[i];
            plugin.state = reply.state;
            if let Some(url) = reply.target.url {
                if let Some(first) = url_from {
                    return Err(PluginError::TwoUrls { plugin: plugin.label.clone(), first });
                }
                url_from = Some(plugin.label.clone());
                cfg.target.url = url;
            }
            for (k, v) in &reply.target.headers {
                cfg.target.set_header(k, v);
            }
            args.apply_target(&mut cfg.target);
            let errors = cfg.target.check_address();
            if !errors.is_empty() {
                return Err(PluginError::Target { plugin: plugin.label.clone(), errors });
            }
            self.url.clone_from(&cfg.target.url);
        }
        if cfg.target.url.is_empty() {
            return Err(PluginError::NoUrl);
        }
        Ok(!stop.is_stopped())
    }

    /// Once `started` says so, tells every plugin that the measured load is
    /// on. The calls run side by side and along with the load. `ended` says
    /// that it is over, and whether there is an outcome to report: if so, a
    /// call still running gets some more time. A failure only warns.
    pub async fn load(&self, mut started: watch::Receiver<bool>, ended: watch::Receiver<Option<bool>>, stop: &Stop) {
        // An error means that the run ended without ever getting there.
        if started.wait_for(|s| *s).await.is_err() || stop.is_stopped() {
            return;
        }
        let mut calls: Vec<_> = self
            .list
            .iter()
            .map(|plugin| {
                let mut over = ended.clone();
                let over = async move {
                    if matches!(over.wait_for(Option::is_some).await.as_deref(), Ok(Some(true))) {
                        tokio::time::sleep(LATE_TIMEOUT).await;
                    }
                };
                let cut = async {
                    tokio::select! {
                        () = stop.stopped() => {}
                        () = over => {}
                    }
                };
                let ended = ended.clone();
                Box::pin(async move {
                    match self.call(plugin, "load", None, Duration::MAX, cut, stop).await {
                        Ok(Ended::Done(_)) => {}
                        Ok(Ended::Stopped) => {
                            if !stop.is_stopped() && *ended.borrow() == Some(true) {
                                eprintln!("warning: {}", PluginError::Overran { plugin: plugin.label.clone() });
                            }
                        }
                        Err(e) => eprintln!("warning: {}", chain(e)),
                    }
                })
            })
            .collect();
        std::future::poll_fn(|cx| {
            calls.retain_mut(|call| call.as_mut().poll(cx).is_pending());
            if calls.is_empty() { Poll::Ready(()) } else { Poll::Pending }
        })
        .await;
    }

    /// Tells every plugin how the load ended. A failure only warns: the
    /// verdict is already decided.
    pub async fn report(&self, outcome: &Outcome, stop: &Stop) {
        // A run that was interrupted during its load still reports; only a
        // further interrupt cuts that short.
        let interrupted = stop.is_stopped();
        for plugin in &self.list {
            let cut = async {
                if interrupted { stop.hurried().await } else { stop.stopped().await }
            };
            match self.call(plugin, "report", Some(outcome), LATE_TIMEOUT, cut, stop).await {
                Ok(Ended::Done(_)) => {}
                Ok(Ended::Stopped) => return,
                Err(e) => eprintln!("warning: {}", chain(e)),
            }
        }
    }

    /// Calls `teardown` for every plugin whose `setup` was started, the last
    /// one first. Interrupts don't stop it.
    pub async fn teardown(&self, stop: &Stop) {
        for plugin in self.list[..self.started].iter().rev() {
            let ended = self.call(plugin, "teardown", None, LATE_TIMEOUT, std::future::pending(), stop).await;
            if let Err(e) = ended {
                eprintln!("warning: {}; what it set up as {} may still be running", chain(e), plugin.id);
            }
        }
    }

    /// What `--keep-env` leaves behind.
    pub fn print_kept(&self) {
        for plugin in &self.list[..self.started] {
            eprintln!("plugin {}: teardown skipped (--keep-env); set up as {}", plugin.label, plugin.id);
        }
    }

    /// Runs one event to its end, `timeout` or `cut`, whichever is first.
    async fn call(
        &self,
        plugin: &Plugin,
        event: &'static str,
        outcome: Option<&Outcome>,
        timeout: Duration,
        cut: impl Future<Output = ()>,
        stop: &Stop,
    ) -> Result<Ended, PluginError> {
        let (runner, kube) = match &self.runner {
            Runner::Local => ("local", None),
            Runner::Kube { context, namespace } => {
                ("kube", Some(KubeScope { context: context.as_deref(), namespace: namespace.as_deref() }))
            }
        };
        let request = serde_json::to_vec(&Request {
            protocol: PROTOCOL,
            id: &plugin.id,
            with: &plugin.with,
            runner,
            kube,
            target: RequestTarget { url: Some(self.url.as_str()).filter(|u| !u.is_empty()) },
            state: &plugin.state,
            report: outcome.map(|o| ReportFields {
                exit_code: o.exit.code(),
                passed: o.exit == Exit::Ok,
                // The plugin runs in another directory.
                report_dir: o.report_dir.as_deref().map(|d| std::path::absolute(d).unwrap_or_else(|_| d.into())),
                started_at: &o.started_at,
                finished_at: &o.finished_at,
            }),
        })
        .map_err(PluginError::Request)?;

        let mut cmd = Command::new(&plugin.program);
        cmd.arg(event).current_dir(&self.dir);
        cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
        // Ctrl-C is for redliner to handle: it must not hit a teardown.
        #[cfg(unix)]
        cmd.process_group(0);
        let mut child = cmd
            .spawn()
            .map_err(|source| PluginError::Spawn { plugin: plugin.label.clone(), event, source })?;
        let group = child.id();
        if let Some(mut stdin) = child.stdin.take() {
            // On its own, as a plugin may never read it. One that exits
            // without reading is fine too.
            tokio::spawn(async move {
                let _ = stdin.write_all(&request).await;
            });
        }
        let shown = child.stderr.take().map(|err| tokio::spawn(show(plugin.label.clone(), err)));

        let mut out = Vec::new();
        let ended = tokio::select! {
            status = finish(&mut child, &mut out) => Some(status),
            () = cut => None,
            () = tokio::time::sleep(timeout) => {
                end(&mut child, group, stop).await;
                return Err(PluginError::TimedOut { plugin: plugin.label.clone(), event, timeout });
            }
        };
        let Some(status) = ended else {
            end(&mut child, group, stop).await;
            return Ok(Ended::Stopped);
        };
        if let Some(shown) = shown {
            // Past this the task keeps showing what a leftover process prints.
            let _ = tokio::time::timeout(DRAIN, shown).await;
        }
        let status = status.map_err(|source| PluginError::Spawn { plugin: plugin.label.clone(), event, source })?;
        let reply = if !status.success() {
            Err(PluginError::Failed { plugin: plugin.label.clone(), event, status })
        } else if event != "setup" || out.trim_ascii().is_empty() {
            Ok(Reply::default())
        } else {
            serde_json::from_slice(&out).map_err(|source| PluginError::Reply { plugin: plugin.label.clone(), source })
        };
        if reply.is_err() {
            // Without `state`, its teardown could not find what it started.
            end(&mut child, group, stop).await;
        }
        reply.map(Ended::Done)
    }
}

/// The plugin's name in messages, and its program as an absolute path.
fn locate(p: &PluginConfig) -> Result<(String, PathBuf), PluginError> {
    if p.is_path() {
        // `Config::resolve_files` rooted it at the config's directory, which
        // may itself be relative to this process's.
        let program = std::path::absolute(&p.name).map_err(PluginError::Dir)?;
        if !is_executable(&program) {
            return Err(PluginError::NotExecutable(program));
        }
        let label = program.file_name().map_or_else(|| p.name.clone(), |n| n.to_string_lossy().into_owned());
        return Ok((label, program));
    }
    let file = format!("{PREFIX}{}", p.name);
    let path = std::env::var_os("PATH").unwrap_or_default();
    std::env::split_paths(&path)
        // A relative PATH entry means this process's directory, and the
        // plugin is started from another one.
        .filter_map(|d| std::path::absolute(d.join(&file)).ok())
        .find(|f| is_executable(f))
        .map(|f| (p.name.clone(), f))
        .ok_or_else(|| PluginError::NotFound { name: p.name.clone() })
}

fn is_executable(path: &Path) -> bool {
    let Ok(meta) = path.metadata() else { return false };
    #[cfg(unix)]
    let runs = std::os::unix::fs::PermissionsExt::mode(&meta.permissions()) & 0o111 != 0;
    #[cfg(not(unix))]
    let runs = true;
    meta.is_file() && runs
}

/// Reads the plugin's stdout into `out` until it exits.
async fn finish(child: &mut Child, out: &mut Vec<u8>) -> io::Result<ExitStatus> {
    let Some(mut stdout) = child.stdout.take() else { return child.wait().await };
    let read = async {
        while matches!(stdout.read_buf(out).await, Ok(n) if n > 0) {}
    };
    tokio::pin!(read);
    tokio::select! {
        () = &mut read => child.wait().await,
        status = child.wait() => {
            let _ = tokio::time::timeout(DRAIN, read).await;
            status
        }
    }
}

/// Passes a plugin's stderr through, line by line, under its name.
async fn show(label: String, stderr: tokio::process::ChildStderr) {
    let mut lines = BufReader::new(stderr);
    let mut line = Vec::new();
    while matches!(lines.read_until(b'\n', &mut line).await, Ok(n) if n > 0) {
        eprintln!("[{label}] {}", String::from_utf8_lossy(&line).trim_end());
        line.clear();
    }
}

/// Stops a plugin and everything it started: SIGTERM, then SIGKILL.
async fn end(child: &mut Child, group: Option<u32>, stop: &Stop) {
    signal(child, group, false);
    let gone = async {
        let _ = child.wait().await;
        // What it started may still be cleaning up.
        while is_running(group) {
            tokio::time::sleep(POLL).await;
        }
    };
    tokio::select! {
        () = gone => return,
        () = tokio::time::sleep(GRACE) => {}
        () = stop.hurried() => {}
    }
    signal(child, group, true);
    let _ = child.wait().await;
}

#[cfg(unix)]
fn group_id(group: Option<u32>) -> Option<rustix::process::Pid> {
    group.and_then(|g| i32::try_from(g).ok()).and_then(rustix::process::Pid::from_raw)
}

/// Whether any process of the group is left.
#[cfg(unix)]
fn is_running(group: Option<u32>) -> bool {
    group_id(group).is_some_and(|g| rustix::process::test_kill_process_group(g).is_ok())
}

#[cfg(not(unix))]
fn is_running(_: Option<u32>) -> bool {
    false
}

#[cfg(unix)]
fn signal(_: &mut Child, group: Option<u32>, kill: bool) {
    use rustix::process::{kill_process_group, Signal};
    if let Some(group) = group_id(group) {
        // It fails only when the whole group is gone already.
        let _ = kill_process_group(group, if kill { Signal::KILL } else { Signal::TERM });
    }
}

#[cfg(not(unix))]
fn signal(child: &mut Child, _: Option<u32>, _: bool) {
    let _ = child.start_kill();
}

/// An error with its causes on one line.
fn chain(e: PluginError) -> String {
    format!("{:#}", anyhow::Error::from(e))
}
