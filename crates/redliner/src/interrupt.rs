//! What ends a run early: Ctrl-C, SIGTERM, or a future the caller passes in.

use std::future::Future;
use std::pin::Pin;

use tokio::sync::watch;

use crate::run::Exit;

/// Where the first interrupt comes from. Nothing is handled until [`arm`]:
/// up to then Ctrl-C kills the process, which is right while there is nothing
/// to finish.
///
/// [`arm`]: Interrupt::arm
pub enum Interrupt {
    /// Ctrl-C, whose repeats mean more urgency.
    Terminal,
    /// The caller's own future; there is no second interrupt.
    Future(Pin<Box<dyn Future<Output = ()> + Send>>),
}

/// What an armed interrupt has to protect.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Guard {
    /// A partial report. SIGTERM still kills the process.
    Report,
    /// A Job in the cluster: SIGTERM must not leave its load running.
    Job,
    /// What plugins set up: it is torn down after SIGTERM and after a second
    /// Ctrl-C too; only a third one gives up on it.
    Plugins,
}

/// Tells the parts of a run that it is being interrupted.
#[derive(Clone)]
pub struct Stop {
    stop: watch::Receiver<bool>,
    hurry: watch::Receiver<bool>,
}

impl Interrupt {
    /// Starts listening.
    pub fn arm(self, guard: Guard) -> Stop {
        let (stop_tx, stop) = watch::channel(false);
        let (hurry_tx, hurry) = watch::channel(false);
        tokio::spawn(async move {
            let terminal = matches!(self, Self::Terminal);
            let first = async {
                match self {
                    Self::Terminal => {
                        ctrl_c().await;
                        eprintln!("\n{}", match guard {
                            Guard::Report | Guard::Job => "interrupted: no new requests; waiting for in-flight ones (Ctrl-C again to quit now)",
                            Guard::Plugins => "interrupted: stopping, then plugin teardown (Ctrl-C again to skip in-flight requests and reports)",
                        });
                    }
                    Self::Future(f) => f.await,
                }
            };
            tokio::select! {
                () = first => {}
                () = terminated(), if guard != Guard::Report => {}
            }
            let _ = stop_tx.send(true);
            if !terminal {
                return;
            }
            if guard == Guard::Plugins {
                ctrl_c().await;
                eprintln!("interrupted again: only teardown is left (Ctrl-C again to quit now)");
                let _ = hurry_tx.send(true);
                ctrl_c().await;
                eprintln!("interrupted again: exiting; what the plugins set up may still be running");
            } else {
                ctrl_c().await;
                eprintln!("interrupted again: exiting without reports");
            }
            std::process::exit(Exit::Interrupted.code());
        });
        Stop { stop, hurry }
    }
}

impl Stop {
    /// The run should end: no new work, but finish what is in flight.
    pub fn is_stopped(&self) -> bool {
        *self.stop.borrow()
    }

    /// Only cleaning up is left to do.
    pub fn is_hurried(&self) -> bool {
        *self.hurry.borrow()
    }

    /// Resolves once [`is_stopped`](Self::is_stopped).
    pub async fn stopped(&self) {
        raised(self.stop.clone()).await;
    }

    /// Resolves once [`is_hurried`](Self::is_hurried).
    pub async fn hurried(&self) {
        raised(self.hurry.clone()).await;
    }

    /// The first interrupt, as `volley` takes it.
    pub fn signal(&self) -> &watch::Receiver<bool> {
        &self.stop
    }
}

async fn raised(mut flag: watch::Receiver<bool>) {
    if flag.wait_for(|on| *on).await.is_err() {
        // It can't come any more.
        std::future::pending::<()>().await;
    }
}

async fn ctrl_c() {
    if tokio::signal::ctrl_c().await.is_err() {
        // No handler could be installed, so there is nothing to wait for.
        std::future::pending::<()>().await;
    }
}

/// Resolves on SIGTERM, e.g. a cancelled CI job.
async fn terminated() {
    #[cfg(unix)]
    if let Ok(mut term) = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
        term.recv().await;
        return;
    }
    std::future::pending().await
}
