//! Load-profile to pacer phases (Go `buildPhases`).

use std::sync::Arc;
use std::time::Duration;

use volley::{ConstantPacer, LinearPacer, Pacer, PoissonPacer};

use crate::config::LoadConfig;

/// One measured segment of the run.
pub struct Phase {
    pub name: String,
    pub pacer: Arc<dyn Pacer>,
    pub duration: Duration,
    /// Nominal rate (rps), used for logging and warmup sizing.
    pub rate: f64,
}

/// Config validation rules these out; they guard direct callers.
#[derive(Debug, thiserror::Error)]
pub enum PhaseError {
    #[error("ramp profile needs load.duration > 0")]
    RampDuration,
    #[error("unsupported load profile {0:?}")]
    UnknownProfile(String),
}

pub fn build_phases(load: &LoadConfig) -> Result<Vec<Phase>, PhaseError> {
    let dur = load.duration.as_std();
    match load.profile.as_str() {
        "constant" => Ok(vec![Phase {
            name: "constant".into(),
            pacer: Arc::new(ConstantPacer::from_rate(load.rate)),
            duration: dur,
            rate: load.rate,
        }]),
        "poisson" => Ok(vec![Phase {
            name: "poisson".into(),
            pacer: Arc::new(PoissonPacer::new(load.rate, load.seed as u64)),
            duration: dur,
            rate: load.rate,
        }]),
        "ramp" => {
            let secs = dur.as_secs_f64();
            if secs <= 0.0 {
                return Err(PhaseError::RampDuration);
            }
            Ok(vec![Phase {
                name: "ramp".into(),
                pacer: Arc::new(LinearPacer {
                    start_freq: load.ramp.from,
                    slope_per_sec: (load.ramp.to - load.ramp.from) / secs,
                }),
                duration: dur,
                rate: load.ramp.to,
            }])
        }
        "steps" => Ok(load
            .steps
            .iter()
            .enumerate()
            .map(|(i, s)| Phase {
                name: format!("step-{}({} rps)", i + 1, s.rate),
                pacer: Arc::new(ConstantPacer::from_rate(s.rate)),
                duration: s.duration.as_std(),
                rate: s.rate,
            })
            .collect()),
        other => Err(PhaseError::UnknownProfile(other.to_string())),
    }
}

/// How close to its deadline a phase may leave a hit unfired and still have
/// kept up. The scheduler wakes for a hit a moment after it is due, and for a
/// hit due just before the deadline that moment can fall past it. On a busy
/// machine the moment runs to a few milliseconds, so one hit due in the last
/// one or two used to be reported as the load falling behind.
const DEADLINE_SLACK: Duration = Duration::from_millis(10);

/// The hits a phase that ran into its deadline after `fired` hits left
/// unfired: the ones its pacer had due before `duration` was up (a hit due
/// exactly then never fires). Zero if the next hit was only due within
/// [`DEADLINE_SLACK`] of the deadline.
///
/// `pacer` must be the instance the phase ran on: asked about hits past the
/// last one it fired, a stateful pacer answers from the schedule it drew.
pub fn unfired(pacer: &dyn Pacer, duration: Duration, fired: u64) -> u64 {
    let due = |at: Duration, hit: u64| pacer.pace(at, hit) == (Duration::ZERO, false);
    if !due(duration.saturating_sub(DEADLINE_SLACK), fired) {
        return 0;
    }
    let end = duration.saturating_sub(Duration::from_nanos(1));
    let mut n = 1;
    while due(end, fired + n) {
        n += 1;
    }
    n
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{ConfigDuration, RampConfig, Step};

    #[test]
    fn unfired_counts_the_hits_due_before_the_deadline() {
        // 5000 rps for 2s schedules 9,999 hits: the 10,000th is due at 2s.
        let p = ConstantPacer::from_rate(5000.0);
        assert_eq!(unfired(&p, Duration::from_secs(2), 3466), 6533);
        assert_eq!(unfired(&p, Duration::from_secs(2), 0), 9999);
        assert_eq!(unfired(&p, Duration::from_secs(2), 9999), 0);
        // A phase can fire nothing in no time.
        assert_eq!(unfired(&p, Duration::ZERO, 0), 0);
    }

    #[test]
    fn unfired_forgives_hits_due_in_the_last_ten_milliseconds() {
        // Hit 9,950 (0-based) is due at 1.9902s, hit 9,949 at 1.99s.
        let p = ConstantPacer::from_rate(5000.0);
        assert_eq!(unfired(&p, Duration::from_secs(2), 9950), 0);
        assert_eq!(unfired(&p, Duration::from_secs(2), 9949), 50);
        // A scheduler a few milliseconds late for the last hit has kept up:
        // at 300 rps for 1s, hit 298 is due 3.3ms before the end.
        let p = ConstantPacer::from_rate(300.0);
        assert_eq!(unfired(&p, Duration::from_secs(1), 298), 0);
    }

    #[test]
    fn unfired_counts_a_ramp_exactly() {
        // 1 to 21 rps over 10s schedules 109 hits; the 110th is due at 10s.
        let p = volley::LinearPacer { start_freq: 1.0, slope_per_sec: 2.0 };
        assert_eq!(unfired(&p, Duration::from_secs(10), 100), 9);
        assert_eq!(unfired(&p, Duration::from_secs(10), 109), 0);
    }

    #[test]
    fn unfired_reads_a_stateful_pacer_from_where_the_phase_left_it() {
        let dur = Duration::from_secs(1);
        // What the attack loop fires off a fresh pacer when it keeps up.
        let scheduled = {
            let p = PoissonPacer::new(200.0, 7);
            let (mut elapsed, mut hits) = (Duration::ZERO, 0u64);
            loop {
                let (wait, _) = p.pace(elapsed, hits);
                if wait >= dur - elapsed {
                    break hits;
                }
                if wait.is_zero() {
                    hits += 1;
                }
                elapsed += wait;
            }
        };
        assert!((150..250).contains(&scheduled), "{scheduled}");
        // A phase that fired 50 and then stalled until the deadline.
        let p = PoissonPacer::new(200.0, 7);
        for hit in 0..=50 {
            p.pace(Duration::from_millis(10), hit);
        }
        assert_eq!(unfired(&p, dur, 50), scheduled - 50);
        // The pacers that are done have nothing due.
        assert_eq!(unfired(&ConstantPacer::from_rate(0.0), dur, 0), 0);
    }

    fn step(rate: f64, secs: u64) -> Step {
        Step { rate, duration: ConfigDuration(Duration::from_secs(secs)) }
    }

    #[test]
    fn build_phases_keeps_fractional_rates() {
        let at_start = |load: LoadConfig| build_phases(&load).unwrap()[0].pacer.rate(Duration::ZERO);
        let constant = LoadConfig {
            profile: "constant".into(),
            rate: 2.5,
            duration: ConfigDuration(Duration::from_secs(2)),
            ..Default::default()
        };
        assert!((at_start(constant) - 2.5).abs() < 1e-9);
        let steps = LoadConfig {
            profile: "steps".into(),
            steps: vec![Step { rate: 0.5, duration: ConfigDuration(Duration::from_secs(4)) }],
            ..Default::default()
        };
        assert!((at_start(steps) - 0.5).abs() < 1e-9);
        let ramp = LoadConfig {
            profile: "ramp".into(),
            ramp: RampConfig { from: 0.5, to: 2.5 },
            duration: ConfigDuration(Duration::from_secs(10)),
            ..Default::default()
        };
        assert!((at_start(ramp) - 0.5).abs() < 1e-9);
    }

    #[test]
    fn build_phases_steps_expands() {
        let load = LoadConfig {
            profile: "steps".into(),
            steps: vec![step(10.0, 1), step(20.0, 2), step(30.0, 3)],
            ..Default::default()
        };
        let p = build_phases(&load).unwrap();
        assert_eq!(p.len(), 3);
        for (i, (r, d)) in [(10.0, 1), (20.0, 2), (30.0, 3)].iter().enumerate() {
            assert_eq!(p[i].rate, *r);
            assert_eq!(p[i].duration, Duration::from_secs(*d));
        }
        assert_eq!(p[0].name, "step-1(10 rps)");

        let poisson = LoadConfig {
            profile: "poisson".into(),
            rate: 5.0,
            duration: ConfigDuration(Duration::from_secs(1)),
            ..Default::default()
        };
        assert_eq!(build_phases(&poisson).unwrap().len(), 1);

        let ramp = LoadConfig {
            profile: "ramp".into(),
            ramp: RampConfig { from: 1.0, to: 11.0 },
            duration: ConfigDuration(Duration::from_secs(10)),
            ..Default::default()
        };
        let p = build_phases(&ramp).unwrap();
        assert_eq!(p.len(), 1);
        assert_eq!(p[0].rate, 11.0);

        let bad = LoadConfig { profile: "ramp".into(), ..Default::default() };
        assert!(matches!(build_phases(&bad), Err(PhaseError::RampDuration)));
        let bad = LoadConfig { profile: "wat".into(), ..Default::default() };
        assert!(matches!(build_phases(&bad), Err(PhaseError::UnknownProfile(p)) if p == "wat"));
    }
}
