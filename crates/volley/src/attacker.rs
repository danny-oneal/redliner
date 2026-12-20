//! The async paced attack loop — the engine core (Go `vegeta.Attacker.Attack`).

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use tokio::sync::{mpsc, watch};
use tokio::sync::Semaphore;
use tokio::task::{self, JoinError, JoinSet};

use crate::pacer::{Pacer, Targeter};
use crate::target::{AttackResult, Target};
use crate::Error;

/// Tuning for an [`Attacker`]'s HTTP client and worker pool.
#[derive(Debug, Clone)]
pub struct AttackerConfig {
    /// Per-request timeout.
    pub timeout: Duration,
    /// Nominal/initial concurrency (informational; `max_workers` is the hard cap).
    pub workers: usize,
    /// Hard cap on in-flight requests, across every attack on the attacker.
    pub max_workers: usize,
    /// Max idle pooled connections per host.
    pub max_idle_conns: usize,
    /// Keep connections alive and pooled between hits.
    pub keep_alive: bool,
    /// `true`: HTTP/2 only, with prior knowledge (h2c on cleartext, ALPN `h2`
    /// on TLS). `false`: HTTP/1.1 only.
    pub http2: bool,
    /// Skip TLS certificate and hostname verification (self-signed test
    /// environments). Anyone on the path can then answer for the target.
    pub danger_accept_invalid_certs: bool,
}

impl Default for AttackerConfig {
    fn default() -> Self {
        Self {
            timeout: Duration::from_secs(30),
            workers: 10,
            max_workers: 50,
            max_idle_conns: 100,
            keep_alive: true,
            http2: false,
            danger_accept_invalid_certs: false,
        }
    }
}

/// Fires HTTP requests at a paced rate and streams one [`AttackResult`] per hit.
pub struct Attacker {
    client: reqwest::Client,
    /// The in-flight cap, within what tokio can count.
    max_workers: usize,
    /// One permit per in-flight hit, shared by every attack on this attacker,
    /// so attacks that overlap stay under `max_workers` together.
    sem: Arc<Semaphore>,
}

impl Attacker {
    /// Builds an attacker, constructing the underlying reqwest client from `cfg`.
    pub fn new(cfg: AttackerConfig) -> Result<Self, Error> {
        let mut builder = reqwest::Client::builder()
            .timeout(cfg.timeout)
            .pool_max_idle_per_host(if cfg.keep_alive { cfg.max_idle_conns } else { 0 });

        if !cfg.keep_alive {
            // Do not retain idle connections between hits.
            builder = builder.pool_idle_timeout(Some(Duration::ZERO));
        }
        // Without this reqwest offers both over TLS and a server picks h2.
        builder = if cfg.http2 {
            builder.http2_prior_knowledge()
        } else {
            builder.http1_only()
        };
        if cfg.danger_accept_invalid_certs {
            builder = builder.danger_accept_invalid_certs(true);
        }

        let client = builder.build().map_err(|e| Error::Build(e.to_string()))?;
        // tokio panics on a semaphore, or a channel, with more permits.
        let max_workers = cfg.max_workers.clamp(1, Semaphore::MAX_PERMITS);
        Ok(Self { client, max_workers, sem: Arc::new(Semaphore::new(max_workers)) })
    }

    /// Spawns the scheduler and returns a receiver that yields one result per hit,
    /// then closes once the duration elapses (or the pacer stops) and all
    /// outstanding workers have flushed their results.
    pub fn attack<P, T>(
        &self,
        targeter: Arc<T>,
        pacer: Arc<P>,
        duration: Duration,
        name: String,
    ) -> mpsc::Receiver<AttackResult>
    where
        P: Pacer + 'static,
        T: Targeter + 'static,
    {
        // A dropped sender never flips the flag, so this never stops early.
        let (_, never) = watch::channel(false);
        self.attack_until(targeter, pacer, duration, name, never)
    }

    /// Like [`attack`](Self::attack), but also stops firing as soon as `stop`
    /// turns `true` — even mid-wait. Hits already in flight still complete and
    /// are delivered before the receiver closes.
    ///
    /// Firing ends the first time the pacer says stop, is asked at or past
    /// `duration`, or asks for a wait that reaches it. An attack started then
    /// on the same attacker takes over without a gap, while this one's
    /// in-flight hits still count against `max_workers`.
    pub fn attack_until<P, T>(
        &self,
        targeter: Arc<T>,
        pacer: Arc<P>,
        duration: Duration,
        name: String,
        mut stop: watch::Receiver<bool>,
    ) -> mpsc::Receiver<AttackResult>
    where
        P: Pacer + 'static,
        T: Targeter + 'static,
    {
        // At most `max_workers` results can be unsent at once (one per live
        // worker); a buffer >= that keeps sends from blocking under a draining
        // consumer, with headroom for a briefly-stalled one.
        let buffer = self.max_workers.saturating_mul(2).clamp(256, Semaphore::MAX_PERMITS);
        let (tx, rx) = mpsc::channel::<AttackResult>(buffer);

        let client = self.client.clone();
        let sem = self.sem.clone();

        tokio::spawn(async move {
            let start = Instant::now();
            let mut hits: u64 = 0;
            let mut workers: JoinSet<()> = JoinSet::new();
            // The hit each live worker fires, to report one that panics.
            let mut in_flight: HashMap<task::Id, u64> = HashMap::new();

            loop {
                if *stop.borrow() {
                    break;
                }
                let elapsed = start.elapsed();
                let (wait, done) = pacer.pace(elapsed, hits);
                if done || elapsed >= duration {
                    break;
                }
                if !wait.is_zero() {
                    // Cap: never sleep past the deadline.
                    let remaining = duration.saturating_sub(elapsed);
                    if wait >= remaining {
                        break;
                    }
                    tokio::select! {
                        _ = sleep_until(start + elapsed + wait) => continue,
                        _ = stopped(&mut stop) => break,
                    }
                }

                // Bound in-flight requests. `acquire_owned` only errors on a
                // closed semaphore, which never happens here. A hit still
                // waiting for a worker at the deadline is not fired: the loop
                // asks the pacer again, which ends the attack.
                let deadline = start + duration;
                let permit = tokio::select! {
                    p = sem.clone().acquire_owned() => match p {
                        Ok(p) => p,
                        Err(_) => break,
                    },
                    _ = stopped(&mut stop) => break,
                    _ = tokio::time::sleep_until(deadline.into()) => continue,
                };
                if Instant::now() >= deadline {
                    continue;
                }

                // A JoinSet keeps every finished task until it is joined.
                while let Some(done) = workers.try_join_next_with_id() {
                    reap(done, &mut in_flight, &tx, &name).await;
                }

                let seq = hits;
                hits += 1;

                let tx = tx.clone();
                let client = client.clone();
                let targeter = targeter.clone();
                let name = name.clone();

                let id = workers
                    .spawn(async move {
                        let result = run_hit(&client, targeter.as_ref(), name, seq).await;
                        let _ = tx.send(result).await;
                        drop(permit);
                    })
                    .id();
                in_flight.insert(id, seq);
            }

            while let Some(done) = workers.join_next_with_id().await {
                reap(done, &mut in_flight, &tx, &name).await;
            }
            // Drop the scheduler's own sender, the last one, to close the channel.
            drop(tx);
        });

        rx
    }
}

/// How long before a hit is due the scheduler stops sleeping and spins.
const SPIN: Duration = Duration::from_millis(1);

/// Waits until `due`. tokio's timer ticks in milliseconds, so sleeping the
/// whole wait would round it up to the next tick and fire hits less than a
/// millisecond apart as 1ms bursts. The timer sleeps to within [`SPIN`] of
/// `due` and the rest is spun, yielding to other tasks; above ~1000 rps that
/// keeps up to one core busy.
async fn sleep_until(due: Instant) {
    if due.saturating_duration_since(Instant::now()) > SPIN {
        tokio::time::sleep_until((due - SPIN).into()).await;
    }
    while Instant::now() < due {
        tokio::task::yield_now().await;
    }
}

/// Resolves once `stop` turns `true`; never, if its sender is dropped first.
async fn stopped(stop: &mut watch::Receiver<bool>) {
    if stop.wait_for(|s| *s).await.is_err() {
        std::future::pending::<()>().await;
    }
}

/// Forgets a finished worker. One that panicked never sent its result, so
/// its hit is reported here as a failure instead of vanishing from the counts.
async fn reap(
    done: Result<(task::Id, ()), JoinError>,
    in_flight: &mut HashMap<task::Id, u64>,
    tx: &mpsc::Sender<AttackResult>,
    name: &str,
) {
    let e = match done {
        Ok((id, ())) => {
            in_flight.remove(&id);
            return;
        }
        Err(e) => e,
    };
    let Some(seq) = in_flight.remove(&e.id()) else { return };
    let Ok(panic) = e.try_into_panic() else { return };
    let msg = panic
        .downcast_ref::<&str>()
        .copied()
        .or_else(|| panic.downcast_ref::<String>().map(String::as_str))
        .unwrap_or("");
    let _ = tx
        .send(AttackResult {
            attack: name.to_string(),
            seq,
            code: 0,
            timestamp: SystemTime::now(),
            latency: Duration::ZERO,
            bytes_in: 0,
            bytes_out: 0,
            error: Some(format!("worker panicked: {msg}")),
            method: String::new(),
            url: String::new(),
            body: Vec::new(),
        })
        .await;
}

/// Builds and issues one request, mapping the outcome into an [`AttackResult`].
async fn run_hit<T: Targeter + ?Sized>(
    client: &reqwest::Client,
    targeter: &T,
    name: String,
    seq: u64,
) -> AttackResult {
    let timestamp = SystemTime::now();
    let mut target = Target::default();

    if let Err(e) = targeter.target(seq, &mut target) {
        return AttackResult {
            attack: name,
            seq,
            code: 0,
            timestamp,
            latency: Duration::ZERO,
            bytes_in: 0,
            bytes_out: 0,
            error: Some(e.to_string()),
            method: target.method.to_string(),
            url: target.url,
            body: Vec::new(),
        };
    }

    let method = target.method.clone();
    let url = target.url.clone();
    let bytes_out = target.body.len() as u64;

    let req = client
        .request(method.clone(), &url)
        .headers(target.header.clone())
        .body(target.body);

    let start = Instant::now();
    let send_ts = SystemTime::now();

    match req.send().await {
        Ok(resp) => {
            let code = resp.status().as_u16();
            match resp.bytes().await {
                Ok(body) => AttackResult {
                    attack: name,
                    seq,
                    code,
                    timestamp: send_ts,
                    latency: measured(start),
                    bytes_in: body.len() as u64,
                    bytes_out,
                    error: None,
                    method: method.to_string(),
                    url,
                    body: body.to_vec(),
                },
                Err(e) => AttackResult {
                    attack: name,
                    seq,
                    code,
                    timestamp: send_ts,
                    latency: measured(start),
                    bytes_in: 0,
                    bytes_out,
                    error: Some(describe(e)),
                    method: method.to_string(),
                    url,
                    body: Vec::new(),
                },
            }
        }
        Err(e) => AttackResult {
            attack: name,
            seq,
            code: 0,
            timestamp: send_ts,
            latency: measured(start),
            bytes_in: 0,
            bytes_out,
            error: Some(describe(e)),
            method: method.to_string(),
            url,
            body: Vec::new(),
        },
    }
}

/// The latency of a hit sent at `start`. Never zero: a zero latency marks a
/// hit that was never sent ([`AttackResult::was_sent`]).
fn measured(start: Instant) -> Duration {
    start.elapsed().max(Duration::from_nanos(1))
}

/// A transport error as `kind: message: cause: ...`, without the URL (each
/// result carries its own), so the same failure reads the same on every hit.
fn describe(e: reqwest::Error) -> String {
    let kind = if e.is_timeout() {
        "timeout"
    } else if e.is_connect() {
        "connect"
    } else if e.is_body() {
        "body"
    } else if e.is_decode() {
        "decode"
    } else {
        "request"
    };
    let e = e.without_url();
    let mut msg = format!("{kind}: {e}");
    let mut source = std::error::Error::source(&e);
    while let Some(cause) = source {
        msg.push_str(&format!(": {cause}"));
        source = cause.source();
    }
    msg
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pacer::ConstantPacer;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    use tokio::sync::watch;

    /// A targeter that points every hit at a fixed URL with a GET.
    struct UrlTargeter {
        url: String,
    }

    impl Targeter for UrlTargeter {
        fn target(&self, _seq: u64, t: &mut Target) -> Result<(), Error> {
            t.method = http::Method::GET;
            t.url = self.url.clone();
            Ok(())
        }
    }

    /// Spawns a minimal HTTP/1.1 server that answers every request with 200 OK
    /// and closes the connection. Returns the bound base URL.
    async fn spawn_ok_server() -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            loop {
                let (mut socket, _) = match listener.accept().await {
                    Ok(pair) => pair,
                    Err(_) => break,
                };
                tokio::spawn(async move {
                    let mut buf = [0u8; 2048];
                    let _ = socket.read(&mut buf).await;
                    let resp = b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                    let _ = socket.write_all(resp).await;
                    let _ = socket.flush().await;
                });
            }
        });
        format!("http://{addr}/")
    }

    /// Spawns a server that answers every request with 200 OK and a fixed
    /// JSON body, then closes the connection. Returns the bound base URL.
    async fn spawn_body_server(body: &'static str) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            loop {
                let (mut socket, _) = match listener.accept().await {
                    Ok(pair) => pair,
                    Err(_) => break,
                };
                tokio::spawn(async move {
                    let mut buf = [0u8; 2048];
                    let _ = socket.read(&mut buf).await;
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = socket.write_all(resp.as_bytes()).await;
                    let _ = socket.flush().await;
                });
            }
        });
        format!("http://{addr}/")
    }

    fn cfg(timeout: Duration) -> AttackerConfig {
        AttackerConfig {
            timeout,
            workers: 10,
            max_workers: 50,
            max_idle_conns: 100,
            keep_alive: true,
            http2: false,
            danger_accept_invalid_certs: false,
        }
    }

    #[tokio::test]
    async fn attack_fires_at_rate() {
        let url = spawn_ok_server().await;
        let attacker = Attacker::new(cfg(Duration::from_secs(5))).unwrap();
        let pacer = Arc::new(ConstantPacer { freq: 50, per: Duration::from_secs(1) });
        let targeter = Arc::new(UrlTargeter { url });

        let mut rx =
            attacker.attack(targeter, pacer, Duration::from_secs(2), "rate".to_string());

        let mut results = Vec::new();
        while let Some(r) = rx.recv().await {
            results.push(r);
        }

        assert!(
            (90..=110).contains(&results.len()),
            "expected ~100 results, got {}",
            results.len()
        );
        for r in &results {
            assert_eq!(r.code, 200, "unexpected code, err = {:?}", r.error);
            assert!(r.error.is_none(), "unexpected error: {:?}", r.error);
        }
    }

    #[tokio::test]
    async fn attack_captures_body() {
        let body = "{\"data\":{\"ping\":true}}";
        let url = spawn_body_server(body).await;
        let attacker = Attacker::new(cfg(Duration::from_secs(5))).unwrap();
        let pacer = Arc::new(ConstantPacer { freq: 50, per: Duration::from_secs(1) });
        let targeter = Arc::new(UrlTargeter { url });

        let mut rx =
            attacker.attack(targeter, pacer, Duration::from_millis(300), "body".to_string());

        let mut results = Vec::new();
        while let Some(r) = rx.recv().await {
            results.push(r);
        }

        assert!(!results.is_empty(), "expected some results");
        for r in &results {
            assert!(r.error.is_none(), "unexpected error: {:?}", r.error);
            assert_eq!(r.code, 200);
            assert_eq!(r.body, body.as_bytes(), "body not captured");
            assert_eq!(r.bytes_in, body.len() as u64);
        }
    }

    #[tokio::test]
    async fn attack_records_transport_error() {
        // Nothing listens on port 1 → connection refused.
        let attacker = Attacker::new(cfg(Duration::from_secs(1))).unwrap();
        let pacer = Arc::new(ConstantPacer { freq: 20, per: Duration::from_secs(1) });
        let targeter = Arc::new(UrlTargeter { url: "http://127.0.0.1:1/".to_string() });

        let mut rx =
            attacker.attack(targeter, pacer, Duration::from_millis(500), "err".to_string());

        let mut results = Vec::new();
        while let Some(r) = rx.recv().await {
            results.push(r);
        }

        assert!(!results.is_empty(), "expected at least one result");
        for r in &results {
            assert!(r.error.is_some(), "expected a transport error");
            assert_eq!(r.code, 0, "transport failure should carry code 0");
            assert!(r.was_sent(), "a refused connection was still attempted");
        }
    }

    /// Points hit `seq` at `{base}{seq}`, so every request has its own URL.
    struct PathTargeter {
        base: String,
    }

    impl Targeter for PathTargeter {
        fn target(&self, seq: u64, t: &mut Target) -> Result<(), Error> {
            t.method = http::Method::GET;
            t.url = format!("{}{seq}", self.base);
            Ok(())
        }
    }

    /// Collects the distinct errors of a 10-hit attack.
    async fn distinct_errors(base: String, timeout: Duration) -> Vec<String> {
        let attacker = Attacker::new(cfg(timeout)).unwrap();
        let pacer = Arc::new(ConstantPacer { freq: 50, per: Duration::from_secs(1) });
        let mut rx = attacker.attack(
            Arc::new(PathTargeter { base }),
            pacer,
            Duration::from_millis(210),
            "errs".to_string(),
        );
        let mut errors = std::collections::BTreeSet::new();
        let mut n = 0;
        while let Some(r) = rx.recv().await {
            n += 1;
            errors.insert(r.error.expect("a transport error"));
        }
        assert!(n >= 5, "fired only {n}");
        errors.into_iter().collect()
    }

    #[tokio::test]
    async fn transport_error_names_its_kind_and_cause_not_the_url() {
        // Nothing listens on port 1 → connection refused.
        let errors = distinct_errors("http://127.0.0.1:1/p".into(), Duration::from_secs(1)).await;
        assert_eq!(errors.len(), 1, "one error per URL: {errors:?}");
        assert!(errors[0].starts_with("connect: "), "{errors:?}");
        assert!(errors[0].to_lowercase().contains("refused"), "no cause: {errors:?}");
        assert!(!errors[0].contains("127.0.0.1"), "url in the error: {errors:?}");
    }

    #[tokio::test]
    async fn transport_error_tells_a_timeout_from_a_refusal() {
        // Accepts and never answers.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let mut held = Vec::new();
            while let Ok((socket, _)) = listener.accept().await {
                held.push(socket);
            }
        });
        let errors = distinct_errors(format!("http://{addr}/p"), Duration::from_millis(50)).await;
        assert_eq!(errors.len(), 1, "one error per URL: {errors:?}");
        assert!(errors[0].starts_with("timeout: "), "{errors:?}");
        assert!(!errors[0].contains("127.0.0.1"), "url in the error: {errors:?}");
    }

    #[tokio::test]
    async fn attack_stops_at_deadline() {
        let url = spawn_ok_server().await;
        let attacker = Attacker::new(cfg(Duration::from_secs(5))).unwrap();
        let pacer = Arc::new(ConstantPacer { freq: 50, per: Duration::from_secs(1) });
        let duration = Duration::from_millis(500);
        let targeter = Arc::new(UrlTargeter { url });

        let start = Instant::now();
        let mut rx = attacker.attack(targeter, pacer, duration, "deadline".to_string());

        let mut results = Vec::new();
        while let Some(r) = rx.recv().await {
            results.push(r);
        }
        let total = start.elapsed();

        // The channel closes cleanly shortly after the deadline (drain grace).
        assert!(
            total < duration + Duration::from_secs(2),
            "attack ran {total:?}, past deadline + grace"
        );
        assert!(!results.is_empty(), "expected some results");
        // ~25 hits for 500ms @ 50rps; a hard upper bound proves it stopped.
        assert!(
            results.len() <= 45,
            "fired too many ({}) — did not stop at the deadline",
            results.len()
        );
    }

    /// Flips `stop` to true after `after`, returning the receiver half.
    fn stop_after(after: Duration) -> watch::Receiver<bool> {
        let (tx, rx) = watch::channel(false);
        tokio::spawn(async move {
            tokio::time::sleep(after).await;
            let _ = tx.send(true);
        });
        rx
    }

    #[tokio::test]
    async fn attack_until_stops_when_signalled() {
        let url = spawn_ok_server().await;
        let attacker = Attacker::new(cfg(Duration::from_secs(5))).unwrap();
        let pacer = Arc::new(ConstantPacer { freq: 50, per: Duration::from_secs(1) });
        let targeter = Arc::new(UrlTargeter { url });

        let start = Instant::now();
        let mut rx = attacker.attack_until(
            targeter,
            pacer,
            Duration::from_secs(30),
            "stop".to_string(),
            stop_after(Duration::from_millis(300)),
        );
        let mut results = Vec::new();
        while let Some(r) = rx.recv().await {
            results.push(r);
        }

        assert!(start.elapsed() < Duration::from_secs(3), "ran {:?}", start.elapsed());
        assert!(!results.is_empty(), "expected hits before the stop");
        // ~15 hits for 300ms @ 50rps; far below the 1500 a full run fires.
        assert!(results.len() <= 40, "fired {} — did not stop", results.len());
    }

    #[tokio::test]
    async fn attack_until_stop_cuts_a_long_pacer_wait() {
        let url = spawn_ok_server().await;
        let attacker = Attacker::new(cfg(Duration::from_secs(5))).unwrap();
        // The first hit is scheduled an hour in.
        let pacer = Arc::new(ConstantPacer { freq: 1, per: Duration::from_secs(3600) });
        let targeter = Arc::new(UrlTargeter { url });

        let start = Instant::now();
        let mut rx = attacker.attack_until(
            targeter,
            pacer,
            Duration::from_secs(7200),
            "wait".to_string(),
            stop_after(Duration::from_millis(200)),
        );
        let mut n = 0;
        while rx.recv().await.is_some() {
            n += 1;
        }

        assert_eq!(n, 0);
        assert!(start.elapsed() < Duration::from_secs(3), "ran {:?}", start.elapsed());
    }

    #[tokio::test]
    async fn attack_until_dropped_sender_never_stops() {
        let url = spawn_ok_server().await;
        let attacker = Attacker::new(cfg(Duration::from_secs(5))).unwrap();
        let pacer = Arc::new(ConstantPacer { freq: 50, per: Duration::from_secs(1) });
        let targeter = Arc::new(UrlTargeter { url });
        let (_, stop) = watch::channel(false);

        let mut rx = attacker.attack_until(
            targeter,
            pacer,
            Duration::from_millis(500),
            "nostop".to_string(),
            stop,
        );
        let mut n = 0;
        while rx.recv().await.is_some() {
            n += 1;
        }

        // Runs to its deadline (~25 hits), not cut short at the first hit.
        assert!(n >= 15, "fired only {n}");
    }

    /// A targeter that records the hit index it was called with.
    struct SeqTargeter {
        url: String,
        seen: std::sync::Mutex<Vec<u64>>,
    }

    impl Targeter for SeqTargeter {
        fn target(&self, seq: u64, t: &mut Target) -> Result<(), Error> {
            self.seen.lock().unwrap().push(seq);
            t.method = http::Method::GET;
            t.url = self.url.clone();
            Ok(())
        }
    }

    /// Panics on hit 1; every other hit fails without any I/O.
    struct PanicTargeter;

    impl Targeter for PanicTargeter {
        fn target(&self, seq: u64, _t: &mut Target) -> Result<(), Error> {
            if seq == 1 {
                panic!("boom");
            }
            Err(Error::Build("no target".into()))
        }
    }

    /// Fails every hit before any I/O.
    struct NoTarget;

    impl Targeter for NoTarget {
        fn target(&self, _seq: u64, _t: &mut Target) -> Result<(), Error> {
            Err(Error::Build("no target".into()))
        }
    }

    /// Wraps a pacer, recording when each hit was released (a zero wait).
    struct Recording<P> {
        inner: P,
        fired: std::sync::Mutex<Vec<Duration>>,
    }

    impl<P: Pacer> Pacer for Recording<P> {
        fn pace(&self, elapsed: Duration, hits: u64) -> (Duration, bool) {
            let (wait, stop) = self.inner.pace(elapsed, hits);
            if wait.is_zero() && !stop {
                self.fired.lock().unwrap().push(elapsed);
            }
            (wait, stop)
        }

        fn rate(&self, elapsed: Duration) -> f64 {
            self.inner.rate(elapsed)
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn attack_spaces_hits_finer_than_the_timer_tick() {
        // 5000 rps: a hit every 200µs, five per tokio timer tick (1ms).
        let pacer = Arc::new(Recording {
            inner: ConstantPacer { freq: 5000, per: Duration::from_secs(1) },
            fired: std::sync::Mutex::new(Vec::new()),
        });
        let attacker = Attacker::new(cfg(Duration::from_secs(5))).unwrap();
        let mut rx = attacker.attack(
            Arc::new(NoTarget),
            pacer.clone(),
            Duration::from_millis(500),
            "spin".to_string(),
        );
        while rx.recv().await.is_some() {}

        let fired = pacer.fired.lock().unwrap().clone();
        let gaps: Vec<Duration> = fired.windows(2).map(|w| w[1] - w[0]).collect();
        let bursts = gaps.iter().filter(|&&g| g < Duration::from_micros(50)).count();
        let share = bursts as f64 / gaps.len() as f64;
        // Sleeping to the tick fires them as 1ms bursts: ~80% of the gaps are
        // within a burst. A preempted scheduler still catches up in a burst.
        assert!(share < 0.25, "{:.0}% of {} gaps within a burst", share * 100.0, gaps.len());
    }

    /// Fires three hits at once, then stops.
    struct ThreeHits;

    impl Pacer for ThreeHits {
        fn pace(&self, _elapsed: Duration, hits: u64) -> (Duration, bool) {
            (Duration::ZERO, hits >= 3)
        }

        fn rate(&self, _elapsed: Duration) -> f64 {
            0.0
        }
    }

    #[tokio::test]
    async fn attack_reports_a_panicked_worker_as_a_failed_hit() {
        let attacker = Attacker::new(cfg(Duration::from_secs(5))).unwrap();
        let mut rx = attacker.attack(
            Arc::new(PanicTargeter),
            Arc::new(ThreeHits),
            Duration::from_secs(30),
            "panic".to_string(),
        );
        let mut results = Vec::new();
        while let Some(r) = rx.recv().await {
            results.push(r);
        }

        results.sort_by_key(|r| r.seq);
        assert_eq!(results.iter().map(|r| r.seq).collect::<Vec<_>>(), [0, 1, 2]);
        let r = &results[1];
        assert_eq!(r.error.as_deref(), Some("worker panicked: boom"));
        assert_eq!((r.code, r.attack.as_str()), (0, "panic"));
        // Neither the panicked hit nor the two that failed to build went out.
        assert!(results.iter().all(|r| !r.was_sent()), "{results:?}");
    }

    #[test]
    fn measured_latency_is_never_zero() {
        // A start in the future reads as zero elapsed, like a clock too
        // coarse to see the request.
        let start = Instant::now() + Duration::from_secs(60);
        assert_eq!(measured(start), Duration::from_nanos(1));
    }

    #[tokio::test]
    async fn attack_survives_a_worker_cap_beyond_tokios_permit_limit() {
        // tokio panics on a semaphore, or a channel, sized past MAX_PERMITS.
        // At MAX_PERMITS itself only the result buffer (twice the cap) is over.
        for max_workers in [usize::MAX, Semaphore::MAX_PERMITS] {
            let attacker =
                Attacker::new(AttackerConfig { max_workers, ..cfg(Duration::from_secs(5)) }).unwrap();
            let mut rx = attacker.attack(
                Arc::new(NoTarget),
                Arc::new(ThreeHits),
                Duration::from_secs(30),
                "cap".to_string(),
            );
            let mut n = 0;
            while rx.recv().await.is_some() {
                n += 1;
            }
            assert_eq!(n, 3, "max_workers {max_workers}");
        }
    }

    /// A server that holds each request for `hold` before answering, and
    /// records the most requests it ever held at once.
    async fn spawn_gauge_server(hold: Duration) -> (String, Arc<std::sync::atomic::AtomicUsize>) {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (open, peak) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
        let seen = peak.clone();
        tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else { break };
                let (open, peak) = (open.clone(), peak.clone());
                tokio::spawn(async move {
                    let mut buf = [0u8; 2048];
                    let _ = socket.read(&mut buf).await;
                    peak.fetch_max(open.fetch_add(1, Ordering::SeqCst) + 1, Ordering::SeqCst);
                    tokio::time::sleep(hold).await;
                    open.fetch_sub(1, Ordering::SeqCst);
                    let resp = b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                    let _ = socket.write_all(resp).await;
                });
            }
        });
        (format!("http://{addr}/"), seen)
    }

    /// A constant pacer that records the first time it is asked at or past
    /// `duration`: when the attack sees its deadline.
    struct DeadlineProbe {
        inner: ConstantPacer,
        duration: Duration,
        start: Instant,
        saw_deadline: std::sync::Mutex<Option<Duration>>,
    }

    impl Pacer for DeadlineProbe {
        fn pace(&self, elapsed: Duration, hits: u64) -> (Duration, bool) {
            if elapsed >= self.duration {
                let mut saw = self.saw_deadline.lock().unwrap();
                saw.get_or_insert_with(|| self.start.elapsed());
            }
            self.inner.pace(elapsed, hits)
        }
        fn rate(&self, elapsed: Duration) -> f64 {
            self.inner.rate(elapsed)
        }
    }

    #[tokio::test]
    async fn a_hit_waiting_for_a_worker_never_fires_past_the_deadline() {
        let (url, _) = spawn_gauge_server(Duration::from_millis(300)).await;
        let attacker =
            Attacker::new(AttackerConfig { max_workers: 1, ..cfg(Duration::from_secs(5)) }).unwrap();
        let duration = Duration::from_millis(100);
        // Hit 0 fires at 10ms and holds the only worker for 300ms; hit 1,
        // due at 20ms, is still waiting for it when the deadline passes.
        let pacer = Arc::new(DeadlineProbe {
            inner: ConstantPacer { freq: 100, per: Duration::from_secs(1) },
            duration,
            start: Instant::now(),
            saw_deadline: std::sync::Mutex::new(None),
        });
        let mut rx = attacker.attack(Arc::new(UrlTargeter { url }), pacer.clone(), duration, "cap".into());
        let mut n = 0;
        while rx.recv().await.is_some() {
            n += 1;
        }
        assert_eq!(n, 1, "a hit fired after the deadline");
        // The attack ends at the deadline, not when the worker frees up.
        let saw = pacer.saw_deadline.lock().unwrap().expect("pacer never asked at the deadline");
        assert!(saw < Duration::from_millis(250), "deadline seen at {saw:?}");
    }

    #[tokio::test]
    async fn max_workers_caps_in_flight_hits_across_overlapping_attacks() {
        let (url, peak) = spawn_gauge_server(Duration::from_millis(100)).await;
        let attacker =
            Attacker::new(AttackerConfig { max_workers: 2, ..cfg(Duration::from_secs(5)) }).unwrap();
        // Two attacks of three hits at once each: six hits want out together.
        let mut rxs = Vec::new();
        for name in ["one", "two"] {
            rxs.push(attacker.attack(
                Arc::new(UrlTargeter { url: url.clone() }),
                Arc::new(ThreeHits),
                Duration::from_secs(30),
                name.to_string(),
            ));
        }
        let mut n = 0;
        for rx in &mut rxs {
            while let Some(r) = rx.recv().await {
                assert_eq!(r.code, 200, "{:?}", r.error);
                n += 1;
            }
        }
        assert_eq!(n, 6);
        assert_eq!(peak.load(std::sync::atomic::Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn attack_passes_hit_index_to_targeter() {
        let url = spawn_ok_server().await;
        let attacker = Attacker::new(cfg(Duration::from_secs(5))).unwrap();
        let pacer = Arc::new(ConstantPacer { freq: 50, per: Duration::from_secs(1) });
        let targeter = Arc::new(SeqTargeter { url, seen: std::sync::Mutex::new(Vec::new()) });

        let mut rx = attacker.attack(
            targeter.clone(),
            pacer,
            Duration::from_millis(300),
            "seq".to_string(),
        );

        let mut results = Vec::new();
        while let Some(r) = rx.recv().await {
            results.push(r);
        }

        let mut seen = targeter.seen.lock().unwrap().clone();
        seen.sort_unstable();
        assert_eq!(seen, (0..results.len() as u64).collect::<Vec<_>>());
        assert!(results.iter().all(|r| seen.contains(&r.seq)));
    }
}
