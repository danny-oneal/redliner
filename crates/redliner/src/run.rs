//! Run orchestration (Go `run()` in `main.go`).

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use tokio::sync::{mpsc, watch};

use volley::{AttackResult, Attacker, AttackerConfig, ConstantPacer, Pacer};

use crate::checks::Checker;
use crate::cli::{Args, Command, ConfigSource, KubeArgs, RunArgs, DEFAULT_CONFIG};
use crate::compare;
use crate::config::{load_config_file_with, load_config_with, Config, Protocol};
use crate::data;
use crate::encode::{new_encoder, EncodeError, MixTargeter};
use crate::interrupt::{Guard, Interrupt, Stop};
use crate::kube;
use crate::live::Live;
use crate::mix::WeightedMix;
use crate::phases::{build_phases, unfired, Phase};
use crate::plugin::{Outcome, Plugins, Runner};
use crate::replay::schedule::Schedule;
use crate::replay::targeter::{SchedulePacer, ScheduleTargeter};
use crate::replay::{build_replay, Replay, ReplaySummary};
use crate::report::{self, Collector, RedactedConfig, RunManifest};
use crate::slo::{self, fmt_dur, SloResult};

/// Stands in for the config file name when the run comes from `--url` alone.
const URL_CONFIG: &str = "(command line)";

/// Process exit status.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Exit {
    Ok = 0,
    SloFailed = 1,
    Error = 2,
    /// Stopped by Ctrl-C; reports hold partial results (128 + SIGINT).
    Interrupted = 130,
}

impl Exit {
    pub fn code(self) -> i32 {
        self as i32
    }
}

/// How a phase stopped firing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PhaseEnd {
    /// The hits it fired.
    fired: u64,
    /// It ran into its deadline, rather than stopping ahead of a hit that
    /// was only due at or after it. Only then can hits be left unfired.
    at_deadline: bool,
}

/// A phase's pacer as its attack sees it. `Attacker::attack` wants a sized
/// pacer and phases hold `Arc<dyn Pacer>`; this is also where the run learns
/// that a phase has stopped firing, from the answer that stops it. The
/// attack's receiver says so only once every in-flight hit is back.
struct PhasePacer {
    pacer: Arc<dyn Pacer>,
    duration: Duration,
    end: watch::Sender<Option<PhaseEnd>>,
}

impl Pacer for PhasePacer {
    fn pace(&self, elapsed: Duration, hits: u64) -> (Duration, bool) {
        let (wait, stop) = self.pacer.pace(elapsed, hits);
        // The answers `Attacker::attack_until` stops firing on.
        let left = self.duration.saturating_sub(elapsed);
        if stop || left.is_zero() || (!wait.is_zero() && wait >= left) {
            let at_deadline = !stop && left.is_zero();
            self.end.send_replace(Some(PhaseEnd { fired: hits, at_deadline }));
        }
        (wait, stop)
    }
    fn rate(&self, elapsed: Duration) -> f64 {
        self.pacer.rate(elapsed)
    }
}

/// How the phase behind `end` stopped firing. `None` if its attack went away
/// without saying: an interrupt stops it between two answers.
async fn phase_end(end: &mut watch::Receiver<Option<PhaseEnd>>) -> Option<PhaseEnd> {
    *end.wait_for(Option::is_some).await.ok()?
}

fn new_attacker(cfg: &Config) -> Result<Attacker, volley::Error> {
    Attacker::new(AttackerConfig {
        timeout: cfg.target.timeout.as_std(),
        workers: cfg.load.workers as usize,
        max_workers: cfg.load.max_workers as usize,
        max_idle_conns: cfg.target.max_idle_conns.max(0) as usize,
        keep_alive: cfg.target.keep_alive.unwrap_or(true),
        http2: cfg.target.http2,
        danger_accept_invalid_certs: cfg.target.insecure_tls,
    })
}

pub async fn run(args: Args) -> Exit {
    dispatch(args, Interrupt::Terminal).await
}

/// Like [`run`], but stops the attack when `interrupt` resolves: no new hits
/// are fired, in-flight ones finish, and the partial results are reported
/// with exit [`Exit::Interrupted`].
pub async fn run_with_interrupt<F>(args: Args, interrupt: F) -> Exit
where
    F: std::future::Future<Output = ()> + Send + 'static,
{
    dispatch(args, Interrupt::Future(Box::pin(interrupt))).await
}

async fn dispatch(args: Args, interrupt: Interrupt) -> Exit {
    let result = match args.command {
        Some(Command::Compare(c)) => return compare::run(&c),
        Some(Command::Kube(k)) => run_kube(*k, interrupt).await,
        None => run_inner(args.run, interrupt).await,
    };
    match result {
        Ok(e) => e,
        Err(e) => {
            eprintln!("redliner: {e:#}");
            Exit::Error
        }
    }
}

/// Runs the load test in a Kubernetes Job. Everything a run builds before
/// traffic is built here first, so a bad config, log or credential fails on
/// this machine and not in the pod.
async fn run_kube(args: KubeArgs, interrupt: Interrupt) -> anyhow::Result<Exit> {
    let Loaded { cfg, dir, .. } = load_config(&args.run)?;
    kube::check(&args, &cfg)?;
    if args.run.validate {
        return run_inner(args.run, interrupt).await;
    }
    cfg.replay.is_some().then(|| build_replay(&cfg)).transpose()?;
    new_encoder(&cfg)?;
    data::build_pools(&cfg.data)?;
    let runner = Runner::Kube { context: args.context.clone(), namespace: args.namespace.clone() };
    let plugins = Plugins::find(&cfg.plugins, &dir, runner)?;
    if args.dry_run && cfg.target.url.is_empty() {
        anyhow::bail!("--dry-run does not run plugins, so there is no target URL yet; pass --url");
    }
    if args.dry_run || cfg.plugins.is_empty() {
        return Ok(kube::run(&args, cfg, || interrupt.arm(Guard::Job), None).await?.0);
    }
    let args = &args;
    with_plugins(plugins, cfg, &args.run, interrupt, |cfg, stop, started| async move {
        // Again, now that the target is known.
        kube::check(args, &cfg)?;
        let started_at = report::utc_rfc3339(SystemTime::now());
        let (exit, report_dir) = kube::run(args, cfg, || stop, Some(&started)).await?;
        let finished_at = report::utc_rfc3339(SystemTime::now());
        Ok(Some(Outcome { exit, report_dir, started_at, finished_at }))
    })
    .await
}

/// A resolved, validated config.
struct Loaded {
    cfg: Config,
    /// The name it goes by in reports.
    label: String,
    /// The config file's directory, where its plugins run.
    dir: PathBuf,
}

fn load_config(args: &RunArgs) -> anyhow::Result<Loaded> {
    let source = args
        .config_source(Path::new(DEFAULT_CONFIG).exists())
        .map_err(anyhow::Error::msg)?;
    let (cfg, label, dir) = match source {
        ConfigSource::File(path) => {
            let cfg = load_config_file_with(&path, |c| args.apply_overrides(c))?;
            (cfg, path.display().to_string(), path.parent().unwrap_or(Path::new("")).to_path_buf())
        }
        ConfigSource::Url => {
            let (origin, scenario) = args.url_request().map_err(anyhow::Error::msg)?;
            let label = Path::new(URL_CONFIG);
            let cfg = load_config_with(label, Config::default(), |c| {
                args.apply_overrides(c);
                c.target.url = origin;
                c.target.protocol = Protocol::Rest;
                c.scenarios = vec![scenario];
            })?;
            (cfg, URL_CONFIG.to_string(), PathBuf::new())
        }
    };
    // Replay knobs without a replay target are one clear error, not a cascade.
    args.check_replay_knobs(cfg.replay.is_some())
        .map_err(anyhow::Error::msg)?;
    Ok(Loaded { cfg, label, dir })
}

async fn run_inner(args: RunArgs, interrupt: Interrupt) -> anyhow::Result<Exit> {
    let Loaded { cfg, label, dir } = load_config(&args)?;
    if cfg.target.insecure_tls {
        eprintln!(
            "warning: TLS certificate verification is off (target.insecure_tls / --insecure): \
             any server on the path can answer for {}. Use it only against test environments.",
            cfg.target.url
        );
    }
    // Replay reads and schedules the whole log up front, so a bad log fails
    // before any report dir or request exists.
    let replay = cfg
        .replay
        .is_some()
        .then(|| build_replay(&cfg))
        .transpose()?;

    if args.validate {
        // Build what a run builds before traffic, except the harvest probe,
        // which needs the live service. An unset credential variable belongs
        // to the environment, not the config, so it only warns.
        if let Err(e) = new_encoder(&cfg) {
            match e {
                EncodeError::MissingEnv(var) => eprintln!(
                    "warning: environment variable {var} is not set; a run will fail \
                     until it is (required by target.auth)"
                ),
                e => return Err(e.into()),
            }
        }
        data::build_pools(&cfg.data)?;
        Plugins::find(&cfg.plugins, &dir, Runner::Local)?;
        let proto = serde_json::to_value(cfg.target.protocol)?;
        let mode = match &replay {
            Some(r) => format!("replay {}", r.summary.source),
            None => format!("profile {}", cfg.load.profile),
        };
        println!(
            "{}: valid ({}, {} scenarios, {mode})",
            label,
            proto.as_str().unwrap_or("?"),
            cfg.scenarios.len(),
        );
        if let Some(r) = &replay {
            print!("{}", r.summary.render());
        }
        return Ok(Exit::Ok);
    }

    // Also checked when a plugin has yet to say where the target is: a bad
    // credential or pool must not surface after minutes of setup. The encoder
    // copies the URL and headers, so `run_load` builds its own.
    new_encoder(&cfg)?;
    let pools = data::build_pools(&cfg.data)?;
    if cfg.plugins.is_empty() {
        let (started, _) = watch::channel(false);
        return Ok(run_load(cfg, label, replay, pools, || interrupt.arm(Guard::Report), started).await?.exit);
    }
    let plugins = Plugins::find(&cfg.plugins, &dir, Runner::Local)?;
    with_plugins(plugins, cfg, &args, interrupt, |cfg, stop, started| async move {
        let interrupted = stop.clone();
        // Until the load starts there is nothing to finish.
        let loading = AtomicBool::new(false);
        let cut = async {
            interrupted.stopped().await;
            if loading.load(Ordering::Relaxed) {
                interrupted.hurried().await;
            }
        };
        let arm = || {
            loading.store(true, Ordering::Relaxed);
            stop
        };
        tokio::select! {
            biased;
            outcome = run_load(cfg, label, replay, pools, arm, started) => outcome.map(Some),
            () = cut => Ok(None),
        }
    })
    .await
}

/// Runs `load` between the plugins' calls. Whatever happens in between, what
/// they set up is torn down. `load` returns `None` when it was cut short, and
/// sends `true` when the measured load starts.
async fn with_plugins<L, F>(
    mut plugins: Plugins,
    mut cfg: Config,
    args: &RunArgs,
    interrupt: Interrupt,
    load: L,
) -> anyhow::Result<Exit>
where
    L: FnOnce(Config, Stop, watch::Sender<bool>) -> F,
    F: std::future::Future<Output = anyhow::Result<Option<Outcome>>>,
{
    let stop = interrupt.arm(Guard::Plugins);
    let result = async {
        if !plugins.setup(&mut cfg, args, &stop).await? {
            return Ok(Exit::Interrupted);
        }
        let (started_tx, started) = watch::channel(false);
        let (ended_tx, ended) = watch::channel(None);
        let run = async {
            let outcome = load(cfg, stop.clone(), started_tx).await;
            ended_tx.send_replace(Some(matches!(outcome, Ok(Some(_)))));
            outcome
        };
        let (outcome, ()) = tokio::join!(run, plugins.load(started, ended, &stop));
        let Some(outcome) = outcome? else {
            return Ok(Exit::Interrupted);
        };
        if !stop.is_hurried() {
            plugins.report(&outcome, &stop).await;
        }
        Ok(outcome.exit)
    }
    .await;
    if args.keep_env {
        plugins.print_kept();
    } else {
        plugins.teardown(&stop).await;
    }
    // An interrupt after the verdict still says that the run was cut short.
    if !stop.is_stopped() {
        return result;
    }
    if let Err(e) = result {
        eprintln!("redliner: {e:#}");
    }
    Ok(Exit::Interrupted)
}

/// The run itself, once the target is known: harvest, load, verdict, reports.
async fn run_load(
    cfg: Config,
    label: String,
    mut replay: Option<Replay>,
    mut pools: data::Pools,
    arm: impl FnOnce() -> Stop,
    started: watch::Sender<bool>,
) -> anyhow::Result<Outcome> {
    match &replay {
        Some(r) => {
            let s = &r.summary;
            eprintln!(
                "target={} replay={} hits={} span={} speed={} copies={} seed={}",
                cfg.target.url, s.source, s.hits, s.span, s.speed, s.copies, cfg.load.seed
            );
        }
        None => eprintln!(
            "target={} profile={} seed={}",
            cfg.target.url, cfg.load.profile, cfg.load.seed
        ),
    }

    let enc = new_encoder(&cfg)?;
    data::harvest::run_harvest(&cfg, &mut pools).await?;
    let seed = cfg.load.seed as u64;
    let plan = match &replay {
        Some(r) => {
            let schedule = r.schedule.clone();
            let t =
                ScheduleTargeter::new(enc, cfg.scenarios.clone(), pools, schedule.clone(), seed);
            Plan::Replay(Arc::new(t), schedule)
        }
        None => {
            let mix = WeightedMix::new(cfg.scenarios.clone());
            let t = MixTargeter::new(enc, mix, pools, seed);
            Plan::Profile(Arc::new(t), build_phases(&cfg.load)?)
        }
    };

    // Report scaffolding: create the run dir and write an initial manifest
    // before any traffic, so an aborted run still leaves a trail.
    let wall_start = SystemTime::now();
    let report_dir = report::make_report_dir(&cfg.report.dir, wall_start)
        .map_err(|e| anyhow::anyhow!("report dir: {e}"))?;
    let mut manifest = RunManifest {
        started_at: report::utc_rfc3339(wall_start),
        finished_at: None,
        config_file: label,
        config: RedactedConfig::from(&cfg),
        seed: cfg.load.seed,
        requests: None,
        slo_results: Vec::new(),
        passed: None,
        replay: replay.as_ref().map(|r| r.summary.clone()),
        aborted: false,
    };
    report::write_manifest(&report_dir, &manifest)
        .map_err(|e| anyhow::anyhow!("write manifest: {e}"))?;

    // Armed only now: an interrupt before this point has no trail to finish,
    // so the default (kill the process) is right.
    let stop = arm();

    // A profile run's clock restarts after its warmup, which isn't measured.
    let mut start = Instant::now();

    // Results flow through the checker (which reclassifies app-layer
    // failures) into the collector.
    let checker = Checker::new(&cfg.checks);
    let raw = cfg
        .report
        .keep_raw
        .unwrap_or(true)
        .then(|| report_dir.join("results.jsonl"));
    let mut collector =
        Collector::new(raw.as_deref()).map_err(|e| anyhow::anyhow!("open results.jsonl: {e}"))?;
    let mut live = Live::new(cfg.report.live_stats.unwrap_or_default().as_std()).announce(started);
    let mut shortfall = 0;
    let fired = match plan {
        Plan::Profile(t, phases) => {
            (start, shortfall) =
                attack_profile(&cfg, t, &phases, &checker, &mut collector, stop.signal(), &mut live).await?;
            None
        }
        Plan::Replay(t, schedule) => Some(
            attack_replay(&cfg, t, schedule, &checker, &mut collector, stop.signal(), &mut live).await?,
        ),
    };
    if let Err(e) = collector.close() {
        eprintln!("warning: results.jsonl is incomplete: {e}");
    }
    let elapsed = start.elapsed();
    let interrupted = stop.is_stopped();

    let mut results = slo::evaluate(&cfg.slos, collector.overall());
    let mut passed = slo::passed(&results);

    // A replay that could not keep up silently dropped its tail, which would
    // otherwise let a short-changed run pass the SLO gate. Record the shortfall
    // and fail the run regardless of whether SLOs are enforced. The delivery
    // check joins the SLO results so JUnit and the summary show it too.
    let mut fell_behind = false;
    if let (Some(r), Some(fired)) = (replay.as_mut(), fired) {
        let hits = r.summary.hits;
        let dropped = hits.saturating_sub(fired);
        r.summary.fired = Some(fired);
        r.summary.dropped = Some(dropped);
        // An interrupt cuts the schedule short on purpose; that is not falling behind.
        if !interrupted {
            results.push(SloResult {
                name: "replay_delivery".into(),
                target: format!("{hits} hits"),
                observed: format!("{fired} fired"),
                passed: dropped == 0,
            });
            if dropped > 0 {
                eprintln!(
                    "warning: replay fell behind: fired {fired} of {hits} scheduled hits \
                     ({dropped} dropped); raise load.max_workers if the load generator, \
                     not the target, is the bottleneck"
                );
                fell_behind = true;
                passed = false;
            }
        }
    }

    // A profile that could not keep up dropped the hits still due at each
    // phase's deadline. Nothing is measured on them, so it only warns.
    if shortfall > 0 && !interrupted {
        let fired = collector.overall().requests;
        eprintln!(
            "warning: load fell behind: fired {fired} of {} scheduled hits \
             ({shortfall} dropped); raise load.max_workers if the load generator, \
             not the target, is the bottleneck",
            fired + shortfall
        );
    }

    // A run where nothing succeeded measured nothing (the target is down, or
    // every answer failed a check): fail it even when no SLO is enforced.
    let mut none_succeeded = false;
    if !interrupted {
        if let Some(r) = slo::no_success(collector.overall(), checker.accepted()) {
            eprintln!("{}", slo::no_success_warning(collector.overall()));
            results.push(r);
            none_succeeded = true;
            passed = false;
        }
    }

    let finished_at = report::utc_rfc3339(SystemTime::now());
    manifest.finished_at = Some(finished_at.clone());
    manifest.requests = Some(collector.overall().requests);
    manifest.slo_results = results.clone();
    manifest.passed = Some(passed);
    manifest.replay = replay.as_ref().map(|r| r.summary.clone());
    manifest.aborted = interrupted;
    // A failed write is reported after the summary, so the verdict still shows.
    let mut written = report::write_reports(&report_dir, &collector, &manifest)
        .map_err(|e| anyhow::anyhow!("write reports: {e}"));
    if written.is_ok() && cfg.report.junit {
        written = report::write_junit(&report_dir.join("junit.xml"), &results, elapsed)
            .map_err(|e| anyhow::anyhow!("write junit: {e}"));
    }

    // A reader that went away (`| head`) must not cost the run its verdict.
    if let Err(e) = print_summary(
        &mut std::io::stdout().lock(),
        interrupted,
        &collector,
        replay.as_ref().map(|r| &r.summary),
        &results,
        elapsed,
        &report_dir,
    ) {
        if e.kind() != std::io::ErrorKind::BrokenPipe {
            eprintln!("redliner: print summary: {e}");
        }
    }
    written?;

    let exit = if interrupted {
        Exit::Interrupted
    } else if fell_behind || none_succeeded || (cfg.slos.enforced() && !passed) {
        Exit::SloFailed
    } else {
        Exit::Ok
    };
    Ok(Outcome { exit, report_dir: Some(report_dir), started_at: manifest.started_at, finished_at })
}

/// What the attack section fires: weighted phases, or a replayed log.
enum Plan {
    Profile(Arc<MixTargeter>, Vec<Phase>),
    Replay(Arc<ScheduleTargeter>, Arc<Schedule>),
}

/// Warmup, then each phase, all on one attacker so connections carry over
/// and `load.max_workers` caps the in-flight hits of the whole run. A phase
/// starts firing when the one before it stops, while that one's hits are
/// still in flight; every result goes to the phase and scenario that fired it.
/// Returns when the measured phases began, and how many hits they left
/// unfired by falling behind their pacers (not counted for an interrupted run).
async fn attack_profile(
    cfg: &Config,
    targeter: Arc<MixTargeter>,
    phases: &[Phase],
    checker: &Checker,
    collector: &mut Collector,
    stop: &watch::Receiver<bool>,
    live: &mut Live,
) -> anyhow::Result<(Instant, u64)> {
    let attacker = new_attacker(cfg)?;
    // Warmup: uniform, unmeasured, 10% of the first phase's rate.
    let warmup = cfg.load.warmup.as_std();
    if !warmup.is_zero() {
        let first_rate = phases.first().map_or(0.0, |p| p.rate);
        let pacer = Arc::new(ConstantPacer::from_rate(first_rate / 10.0));
        let warm = Arc::new(targeter.attack(0));
        let mut rx = attacker.attack_until(warm, pacer, warmup, "warmup".into(), stop.clone());
        while rx.recv().await.is_some() {}
    }

    let start = Instant::now();
    live.begin();
    // Every started phase forwards its results here, tagged with its index.
    let (tx, mut rx) = mpsc::channel::<(usize, AttackResult)>(256);
    let mut tx = Some(tx);
    let mut started: Vec<(&Phase, Arc<MixTargeter>)> = Vec::new();
    let mut ends: Vec<Option<PhaseEnd>> = Vec::new();
    // How the phase now firing ends; each phase that starts brings its own.
    let (_, mut end) = watch::channel(None);
    loop {
        let more = started.len() < phases.len() && !*stop.borrow();
        if let (Some(out), true) = (&tx, more && ends.len() == started.len()) {
            let ph = &phases[started.len()];
            eprintln!("attack: {} for {:?} (nominal {} rps)", ph.name, ph.duration, ph.rate);
            let targeter = Arc::new(targeter.attack(started.len() as u64 + 1));
            let (end_tx, end_rx) = watch::channel(None);
            end = end_rx;
            let pacer = PhasePacer { pacer: ph.pacer.clone(), duration: ph.duration, end: end_tx };
            let mut results = attacker.attack_until(
                targeter.clone(),
                Arc::new(pacer),
                ph.duration,
                ph.name.clone(),
                stop.clone(),
            );
            let (i, out) = (started.len(), out.clone());
            tokio::spawn(async move {
                while let Some(r) = results.recv().await {
                    if out.send((i, r)).await.is_err() {
                        break;
                    }
                }
            });
            started.push((ph, targeter));
        }
        if !more {
            // Nothing else will start: `rx` closes with the last result.
            tx = None;
        }
        let firing = ends.len() < started.len();
        let name = started.last().map_or("", |(ph, _)| ph.name.as_str());
        tokio::select! {
            // First, so the next phase starts at once, and so the last
            // phase's end is read before its results run out.
            biased;
            e = phase_end(&mut end), if firing => ends.push(e),
            r = live.recv(&mut rx, name) => {
                let Some((i, mut r)) = r else { break };
                let (ph, targeter) = &started[i];
                checker.apply(&mut r);
                let ok = checker.accepts(&r);
                live.add(&r, ok);
                collector.add(&r, ok, &ph.name, targeter.operation(r.seq));
            }
        }
    }
    let mut dropped = 0;
    if !*stop.borrow() {
        for ((ph, _), end) in started.iter().zip(&ends) {
            if let Some(PhaseEnd { fired, at_deadline: true }) = *end {
                dropped += unfired(ph.pacer.as_ref(), ph.duration, fired);
            }
        }
    }
    Ok((start, dropped))
}

/// One attacker that fires each scheduled hit at its offset, attributing
/// every result to the scenario its log event matched.
/// Returns the number of hits actually fired (results received).
async fn attack_replay(
    cfg: &Config,
    targeter: Arc<ScheduleTargeter>,
    schedule: Arc<Schedule>,
    checker: &Checker,
    collector: &mut Collector,
    stop: &watch::Receiver<bool>,
    live: &mut Live,
) -> anyhow::Result<u64> {
    let attacker = new_attacker(cfg)?;
    // Give a slow-but-responding target room to answer the last hits: one
    // request timeout past the last offset, plus a drain second.
    let duration = schedule.span() + cfg.target.timeout.as_std() + Duration::from_secs(1);
    eprintln!("attack: replay for {:?}", schedule.span());
    let pacer = Arc::new(SchedulePacer::new(schedule));
    let mut rx =
        attacker.attack_until(targeter.clone(), pacer, duration, "replay".into(), stop.clone());
    let mut fired = 0u64;
    live.begin();
    while let Some(mut r) = live.recv(&mut rx, "replay").await {
        checker.apply(&mut r);
        let ok = checker.accepts(&r);
        live.add(&r, ok);
        collector.add(&r, ok, "replay", targeter.operation(r.seq));
        fired += 1;
    }
    Ok(fired)
}

fn print_summary(
    out: &mut impl Write,
    interrupted: bool,
    c: &Collector,
    replay: Option<&ReplaySummary>,
    slos: &[SloResult],
    elapsed: Duration,
    report_dir: &Path,
) -> std::io::Result<()> {
    let (m, per_op) = (c.overall(), c.per_op());
    writeln!(out)?;
    writeln!(out, "==== redliner summary ====")?;
    if interrupted {
        writeln!(out, "run           : INTERRUPTED (partial results)")?;
    }
    writeln!(out, "elapsed       : {}", fmt_dur(elapsed))?;
    writeln!(out, "requests      : {}", m.requests)?;
    writeln!(out, "rate (actual) : {:.1} rps", m.rate)?;
    writeln!(out, "throughput    : {:.1} rps (successful)", m.throughput)?;
    writeln!(out, "success       : {:.3}%", m.success * 100.0)?;
    writeln!(out, "status        : {}", report::status_classes(&m.status_codes))?;
    writeln!(out, "latency p50   : {}", fmt_dur(m.latencies.p50))?;
    writeln!(out, "latency p95   : {}", fmt_dur(m.latencies.p95))?;
    writeln!(out, "latency p99   : {}", fmt_dur(m.latencies.p99))?;
    writeln!(out, "latency p99.9 : {}", fmt_dur(m.latencies.p999))?;
    writeln!(out, "latency max   : {}", fmt_dur(m.latencies.max))?;

    if !per_op.is_empty() {
        writeln!(out, "\nper operation:")?;
        for s in report::summarize(per_op) {
            writeln!(
                out,
                "  {:<24} n={:<8} ok={:6.2}%  p50={:<10} p95={:<10} p99={}",
                s.name, s.requests, s.success * 100.0, s.p50, s.p95, s.p99
            )?;
        }
    }

    if let Some(r) = replay {
        write!(out, "\n{}", r.render())?;
    }

    if !m.errors.is_empty() {
        writeln!(out, "\nerrors        : {} distinct", m.errors.len())?;
        for (i, e) in m.errors.iter().enumerate() {
            if i >= 5 {
                writeln!(out, "  ... +{} more", m.errors.len() - 5)?;
                break;
            }
            writeln!(out, "  - {e}")?;
        }
    }

    if !slos.is_empty() {
        writeln!(out, "\nSLOs:")?;
        for r in slos {
            let mark = if r.passed { "PASS" } else { "FAIL" };
            writeln!(
                out,
                "  [{mark}] {:<14} target {:<12} observed {}",
                r.name, r.target, r.observed
            )?;
        }
    }

    if slos.iter().any(|r| !r.passed) {
        writeln!(out, "{}", redline_banner())?;
    }

    writeln!(out, "\nreports in    : {}", report_dir.display())
}

/// A redline tachometer bar, printed when a run violates its SLOs.
fn redline_banner() -> String {
    let bar = format!("{}{}◉", "█".repeat(38), "▓".repeat(7)); // 46 cells
    format!(
        "\n  {rule}\n  {bar}\n  {foot}\n  ⚠  R E D L I N E  ·  SLO violated",
        rule = "▄".repeat(46),
        foot = "▀".repeat(46),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn interrupted_summary_labels_each_line_once() {
        let mut out = Vec::new();
        let mut c = Collector::new(None).unwrap();
        c.close().unwrap();
        print_summary(&mut out, true, &c, None, &[], Duration::ZERO, Path::new("r")).unwrap();
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("\nrun           : INTERRUPTED (partial results)\n"), "{text}");
        let status: Vec<&str> = text.lines().filter(|l| l.starts_with("status ")).collect();
        assert_eq!(status, ["status        : none"], "{text}");
    }

    #[test]
    fn phase_pacer_reports_the_answer_that_stops_the_firing() {
        let ms = Duration::from_millis;
        let phase = || {
            let (end, seen) = watch::channel(None);
            // 10 rps: hits due at 100ms, 200ms, ...
            let pacer = Arc::new(ConstantPacer::from_rate(10.0));
            (PhasePacer { pacer, duration: ms(300), end }, seen)
        };

        // Waits and hits inside the phase say nothing; the wait that reaches
        // the deadline (hit 2 is due at it) ends the phase on time.
        let (p, seen) = phase();
        assert_eq!(p.pace(ms(0), 0), (ms(100), false));
        assert_eq!(p.pace(ms(100), 0), (Duration::ZERO, false));
        assert_eq!(p.pace(ms(250), 1), (Duration::ZERO, false));
        assert_eq!(*seen.borrow(), None);
        assert_eq!(p.pace(ms(250), 2), (ms(50), false));
        assert_eq!(*seen.borrow(), Some(PhaseEnd { fired: 2, at_deadline: false }));

        // Asked at the deadline with a hit still due: it ran out of time.
        let (p, seen) = phase();
        assert_eq!(p.pace(ms(300), 1), (Duration::ZERO, false));
        assert_eq!(*seen.borrow(), Some(PhaseEnd { fired: 1, at_deadline: true }));

        // A pacer that stops by itself ends the phase wherever it is.
        let (end, seen) = watch::channel(None);
        let done = PhasePacer { pacer: Arc::new(ConstantPacer::from_rate(0.0)), duration: ms(300), end };
        assert!(done.pace(ms(300), 0).1);
        assert_eq!(*seen.borrow(), Some(PhaseEnd { fired: 0, at_deadline: false }));
    }

    #[test]
    fn redline_banner_marks_the_red() {
        let b = redline_banner();
        assert!(b.contains("R E D L I N E"), "{b}");
        assert!(b.contains("SLO violated"));
        assert!(b.contains('◉'), "needle missing");
        // three bar rows line up at the same width (46 cells each).
        for row in [&"▄".repeat(46), &"▀".repeat(46)] {
            assert!(b.contains(row.as_str()));
        }
    }
}
