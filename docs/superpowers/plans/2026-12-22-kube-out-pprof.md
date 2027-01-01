# `redliner kube --out` and the pprof example — Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Bring a cluster run's report directory back to the client, and store pprof profiles in it with a script outside Redliner.

**Architecture:** With `--out`, the Job gains a `busybox` init container (gates the load on the image being there) and a `reports` helper that outlives `redliner`; the client copies through it with `kubectl cp` into a staging directory, then moves the run into `DIR`. `deploy/k3s/pprof.sh` wraps `redliner kube --out` and starts at the first `attack:` line.

**Tech Stack:** Rust 1.89 / edition 2021, `kubectl` subprocess, POSIX sh, curl.

**Spec:** `docs/superpowers/specs/2026-12-22-kube-out-pprof-design.md`

## Global Constraints

- No `cargo fmt`, no new crates, no `unwrap()` outside tests, lowercase `thiserror` messages with `#[source]`.
- Without `--out`, the Job is unchanged and no call beyond today's is made.
- Nothing pprof-specific in the binaries.
- `make lint` and `make test` pass after every task.

## Review Focus

1. The helper image can't be pulled: the load must never start, and the error must name the reason. → Task 1 `pod_states`.
2. The local directory can't be written: fail before a Job exists. → Task 2 `an_unusable_out_dir_fails_before_the_job`.
3. The run fails before it writes a report (e.g. harvest): its own error and exit code stand. → Task 2 `a_run_without_a_report_keeps_its_exit_code`.
4. The copy failed, so `latest` is an older run: profiles must not land in it. → Task 4 case "stale latest".
5. The run is on another `--context` than the port-forward. → Task 4 case "context after --".

### Task 1: The Job with a helper

**Files:** Modify `crates/redliner/src/kube.rs` (code and unit tests).

**Interfaces — Produces:** `Bundle::new(cfg: Config, keep_reports: bool)`; `Bundle.keep_reports: bool`; constants `HELPER = "reports"`, `HELPER_IMAGE = "busybox:1.37"`, `REPORT_DIR = "/tmp/reports"`, `COPIED_MARKER = "/tmp/.redliner-copied"`, `COPY_GRACE_SECONDS = 600`.

- [x] Failing tests: `keeping_reports_adds_a_helper` (two containers, `redliner` first; one init container; `runAsUser` 65532; grace is 600 more than without; `keep_raw`/`junit` keep the config's values) and `without_out_the_job_has_no_helper`; `pod_states` gains an init container in `ImagePullBackOff` → `Failed`.
- [x] Implement. Helper loop: ignore TERM; exit on the marker, or after 600 consecutive one-second checks without a `redliner` process. The init container creates `REPORT_DIR` with mode 777.
- [x] `cargo test -p redliner --lib kube` passes; commit.

### Task 2: Copying

**Files:** Modify `kube.rs`, `report.rs`, `crates/redliner/tests/kube.rs`.

**Interfaces — Produces:** `report::adopt_report_dir(base: &Path, staged: &Path) -> io::Result<Option<PathBuf>>`: moves the one run directory inside `staged` to `base` (`-1`, `-2` on a clash), refreshes `latest`, removes `staged`; `None` if there is none.

- [x] Failing unit test for `adopt_report_dir` (clash, `latest`, empty). Failing integration tests: `out_brings_the_reports_back`, `a_failed_copy_is_an_error_with_a_retry_command`, `an_interrupt_still_copies_the_reports`, `a_crashed_pod_still_copies_its_reports`, plus the two in Review Focus. `validate_refuses_what_the_pod_cannot_do` now accepts `--out` and refuses `--out --dry-run`.
- [x] Implement: staging directory `DIR/.<job>` made before the Job; `kubectl cp -c reports --retries=3 POD:/tmp/reports STAGING`, three attempts; then `exec … touch` the marker. A `:` in `DIR` is refused up front, because `kubectl cp` reads it as a pod name.
- [x] Tests pass; commit.

### Task 3: Start signal for replay

**Files:** Modify `run.rs`; test in `crates/redliner/tests/smoke.rs`.

- [x] Failing test: a replay run's stderr has a line starting `attack: replay`.
- [x] Print `attack: replay for {span:?}` before the attack. Commit.

### Task 4: `deploy/k3s/pprof.sh`

**Files:** Create `deploy/k3s/pprof.sh`, `scripts/test-pprof.sh`; modify `Makefile` (`test-pprof`), `.github/workflows/ci.yml`, `CLAUDE.md`.

- [x] Failing test script against fake `kubectl`, `curl`, `redliner`: profiles in `latest/pprof/`; Redliner's exit code passed on; pprof unreachable → no load; failed capture → warning, same code; stale latest → `DIR/pprof-<time>/`; `--context` after `--` refused; `-n` after `--` is the target's default namespace.
- [x] Implement; the port-forward uses a free local port. Tests and shellcheck pass; commit.

### Task 5: Docs and the live check

- [x] `deploy/k3s/README.md`, `README.md`, `docs/configuration.md` if it mentions kube, `CHANGELOG.md`, the old design's non-goal.
- [x] `make lint`, `make test`, `make test-pprof`.
- [x] On a real K3s: normal run, Ctrl-C, client killed with `kill -9`, and the script. Needs a running cluster.
