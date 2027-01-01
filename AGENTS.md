# AGENTS.md

Guidance for any AI coding agent (Claude Code, Codex, Cursor, Gemini CLI, Copilot, Aider, or another) working in this repository. It is tool-neutral: nothing here assumes a particular harness, and no agent-specific feature is needed to follow it.

Precedence: an explicit instruction from the person you are working for beats this file; this file beats your defaults. `README.md` and `CONTRIBUTING.md` are written for humans and say the same things at less depth; `docs/configuration.md` is the config schema reference.

Redliner is an SLO-driven HTTP load tester: a Rust port of an internal Go/Vegeta harness. It fires a weighted mix of GraphQL or REST requests at a target on a paced profile (or replays a production log), checks responses at the application layer, gates on SLOs through the process exit code, and leaves a report directory per run.

## Rules that are easy to break

Read these first. Each is explained further down.

1. **Do not run `cargo fmt`** (or any formatter) on this tree. It is hand-formatted and CI does not gate on fmt.
2. **Write the failing test first.** A bug fix starts with a test that reproduces the bug.
3. **Clippy warnings are errors.** `make lint` must be clean before you call work done.
4. **Never add config, CLI or protocol knowledge to `volley`**, and never link `redliner` into `redliner-import` at runtime.
5. **No unseeded randomness.** Everything random flows from `load.seed` through `ChaCha8Rng`.
6. **No `unwrap()` / `expect()` outside tests.**
7. **Never write a credential value** into a config, a draft, a report, a fixture or a log line. Only env var *names* and header *names*.
8. **Never tag a release or edit the version by hand.** Use the release script.
9. **Do not fire load at a host you were not asked to test.** `--validate` fires nothing; a plain run fires real traffic.
10. **Small, surgical diffs.** Do not refactor or reformat code next to your change.
11. **Do not commit, push, tag or open a PR unless asked.**

## Commands

Toolchain: stable Rust via `rust-toolchain.toml`; MSRV is **1.89**, edition **2021**. No services, containers or network are needed to build or test.

```bash
make test        # cargo test --workspace
make lint        # cargo clippy --workspace --all-targets -- -D warnings
make build       # cargo build --workspace --release (fat LTO, slow; not needed for tests)
make validate CONFIG=configs/rest-example/redliner.yaml   # parse + validate, fire nothing
make run CONFIG=configs/rest-example/redliner.yaml        # fires real traffic at the config's target
make install     # redliner and redliner-import into ~/.cargo/bin
```

Narrower test runs:

```bash
cargo test -p redliner-volley                       # the engine crate (package name, not `volley`)
cargo test -p redliner                              # the main crate: unit + integration tests
cargo test -p redliner-import                       # the importer
cargo test -p redliner --lib replay::schedule       # unit tests under a module path
cargo test -p redliner --lib config::tests::defaults_applied -- --exact
cargo test -p redliner --test e2e                   # one integration test file (also: kube, smoke)
cargo test -p redliner --test e2e <name> -- --exact --nocapture
cargo test -p redliner-volley --doc                 # compiles the example in crates/volley/README.md
```

Running the tools from source:

```bash
cargo run -p redliner -- --config <file> --validate
cargo run -p redliner -- compare <baseline-dir> <candidate-dir> --max-regression 10%
cargo run -p redliner -- kube --config <file> --dry-run     # prints the manifest; it contains credentials
cargo run -p redliner-import -- openapi crates/redliner-import/tests/fixtures/petstore3.yaml --base-url http://h:9/api
```

### What CI runs

All of these must pass (`.github/workflows/ci.yml`). Run the first two for every change; the rest when you touch what they cover.

| check | command | when it matters |
| --- | --- | --- |
| lint | `cargo clippy --workspace --all-targets --locked -- -D warnings` | always |
| test | `cargo test --workspace --locked` | always |
| package | `cargo package --workspace --locked` (add `--allow-dirty` while a packaged file has uncommitted changes) | manifests, READMEs, new files a crate must ship, the engine's public API |
| MSRV | `cargo +1.89 check --workspace --all-targets --locked` | new std/library APIs, dependency bumps |
| shell | `shellcheck -s sh scripts/*.sh` | any script |
| install script | `make test-install` | `scripts/install.sh` |
| release scripts | `make test-release` | `scripts/release.sh`, `scripts/changelog-section.sh`, the manifest layout |

`release.yml` also builds every release target on a PR that touches the workflow, the `Dockerfile`, the release or install scripts, or any `Cargo.toml` / `Cargo.lock`. It leaves macOS out, whose runners are often minutes away, unless the PR is a release (a version without a tag) or changes `release.yml`.

`--locked` means a dependency change must come with its `Cargo.lock` update.

## Repository map

```
Cargo.toml                 workspace; the one version lives in [workspace.package]
crates/
  volley/                  engine, published as `redliner-volley`, imported as `volley`
  redliner/                the `redliner` binary (main.rs is a shim; everything is in the lib)
  redliner-import/         the `redliner-import` binary: drafts a config from a schema
  redliner-plugin-k3s/     the `redliner-plugin-k3s` binary: runs an app in K3s for one test
  redliner-plugin-pprof/   the `redliner-plugin-pprof` binary: stores pprof profiles with the report
configs/<name>/            example scenarios: redliner.yaml plus the files it names
docs/configuration.md      config schema reference (one row per key)
docs/plugins.md            the plugin protocol, for users and plugin authors
docs/superpowers/specs/    design specs for the larger features
docs/superpowers/plans/    implementation plans (dated YYYY-MM-DD-<topic>.md)
deploy/k3s/README.md       user guide for `redliner kube`
scripts/                   install.sh, release.sh, changelog-section.sh and their tests (POSIX sh)
Dockerfile                 distroless runtime; default target builds from source, `release` packages prebuilt binaries
codebook.toml              spell-checker word list
reports/                   run output, gitignored
```

## Architecture

### Crates and the dependency rule

`redliner` → `volley` is the only runtime dependency between the crates, and it is one-way. `redliner-import` depends on neither at runtime; `redliner` is its *dev*-dependency, used by contract tests.

- **`volley`** is protocol- and config-agnostic. It takes plain Rust types and knows nothing about YAML, flags, GraphQL or REST. Keep it that way.
- **`redliner`** owns config, CLI, encoders, pools, checks, SLOs, reports, replay, compare and kube.
- **`redliner-import`** talks to `redliner` only through the YAML it writes.
- **`redliner-plugin-k3s`** depends on neither; `redliner` starts it through the plugin protocol. Docker, image and manifest knowledge belongs there and never in `redliner`.
- **`redliner-plugin-pprof`** likewise depends on neither. Everything about pprof belongs there.

The engine crate is named `redliner-volley` on crates.io (`volley` belongs to someone else) and is renamed back to `volley` in `crates/redliner/Cargo.toml`, pinned to exactly the workspace version (`=X.Y.Z`). The five crates release together.

### The engine (`crates/volley`)

Two traits are the seams everything else plugs into (`pacer.rs`):

- `Pacer::pace(elapsed, hits) -> (wait, stop)` decides when hit number `hits` fires. A zero `wait` fires it; a nonzero one is slept and the pacer is asked again. **The answer must be idempotent**: the same `(elapsed, hits)` gets the same answer. `rate(elapsed)` reports the instantaneous rate.
- `Targeter::target(seq, &mut Target) -> Result<(), Error>` fills in the request for the 0-based hit `seq`.

`Attacker::attack(targeter, pacer, duration, name)` returns an `mpsc::Receiver<AttackResult>` that yields one result per hit and closes when firing has ended and every in-flight hit has reported. `attack_until(..., stop)` is the same with a `watch::Receiver<bool>` that stops firing mid-wait; `redliner` always uses it.

Behavior worth knowing before changing `attacker.rs`:

- One semaphore caps in-flight requests at `max_workers` **across every attack on the same `Attacker`**, so overlapping phases share the cap.
- Firing ends when the pacer says stop, is asked at or past `duration`, or asks for a wait that reaches it. A hit still waiting for a worker at that point is dropped, not sent late.
- The scheduler sleeps to within 1 ms of a hit and spins the rest (tokio's timer ticks in milliseconds), so above ~1000 rps it keeps up to one core busy.
- A worker that panics is reported as a failed hit rather than vanishing from the counts.
- A measured latency is never zero. `AttackResult::was_sent()` is false only for a hit that never went out (`code == 0` and zero latency); such hits count as failures but are not latency samples.
- `http2: false` means HTTP/1.1 only; `true` means HTTP/2 with prior knowledge.

Pacers: `ConstantPacer` (`from_rate` supports fractional rates), `LinearPacer` (ramp), `PoissonPacer` (seeded exponential gaps; holds its schedule in a `Mutex` and recovers a poisoned lock instead of panicking). `Metrics` aggregates results with an HDR histogram.

### The run pipeline (`crates/redliner/src/run.rs`)

`run_with_interrupt` dispatches: `compare` and `kube` subcommands, otherwise `run_inner`, which is the best place to start reading. In order:

1. **Load config** (`config::load_config_file_with` / `load_config_with`). See *Config loading* below. With no config file, `--url` alone builds a one-scenario REST config in memory (`RunArgs::url_request`) and goes through the same defaults and validation.
2. **Replay**, if `cfg.replay` is set: `replay::build_replay` parses, matches and schedules the whole log *before anything else*, so a bad log fails before a report dir or a request exists.
3. **`--validate` exits here** after also building the encoder and the pools. It skips only the harvest probe, and an unset credential env var is a warning, not an error.
4. **Encoder** (`encode::new_encoder`): GraphQL or REST behind the `Encoder` trait, chosen by `target.protocol`.
5. **Pools** (`data::build_pools`), then **harvest** (`data::harvest::run_harvest`), which probes the live service and appends extracted values to list pools.
6. **Plan**: `Profile` (`MixTargeter` + `mix::WeightedMix` + pacers from `phases::build_phases`) or `Replay` (`ScheduleTargeter` + `SchedulePacer` from `replay/`).
7. **Report dir and initial `run_manifest.json` are written before traffic**, so an aborted run leaves a trail. The interrupt handler is armed only after this.
8. **Attack.** Profile: an unmeasured warmup at 10% of the first phase's rate, then each phase on *one* attacker, so connections carry over and `max_workers` caps the whole run. A phase starts when the previous one stops firing, while that one's hits are still in flight. Replay: one attack over the schedule.
9. **Each result** goes through `checks::Checker` (`apply` reclassifies, `accepts` decides success), then `live::Live` (progress lines) and `report::Collector` (overall, per-phase and per-operation metrics, plus `results.jsonl`).
10. **Verdict**: `slo::evaluate`, plus two built-in checks that fail a run even with no SLOs set: `replay_delivery` (a replay that dropped hits) and `successful_requests` (nothing succeeded).
11. **Reports, JUnit, summary**, then the exit code.

Exit codes (`run::Exit`):

| code | meaning |
| --- | --- |
| `0` | passed |
| `1` | an SLO was violated, a replay fell behind, or no request succeeded |
| `2` | config or runtime error |
| `130` | interrupted: firing stopped, in-flight hits drained, partial reports written with `"aborted": true` |

A profile run that falls behind only warns (`load fell behind`); it does not change the exit code. An interrupted run skips the built-in checks and exits `130`.

### Config loading (`crates/redliner/src/config/`)

Order matters, and it is the same for a file and for `--url`:

1. Decode YAML (`serde-saphyr`).
2. Apply CLI overrides (`cli.rs::RunArgs::apply_overrides`), *before* defaults and validation, so a flag is validated like a file value and `--replay` can switch the run into replay mode.
3. `apply_defaults`.
4. `resolve_files`: relative paths resolve against the **config file's directory**, not the process CWD. `query_file` contents are inlined into `query`. A `--replay` path from the command line is made absolute against the CWD first.
5. `validate`, which **collects every problem** into one `ConfigError::Invalid` rather than stopping at the first.

Things that follow from this design:

- Every config struct is `#[serde(deny_unknown_fields, default)]`. A typo'd key is an error.
- Defaults are filled in where a field is zero or empty, so a plain field cannot tell "unset" from "set to zero". Use `Option<T>` when that distinction matters (as `keep_alive`, `keep_raw`, `live_stats` do).
- `Config` is serialized back out: into `run_manifest.json` (through `report::RedactedConfig`) and into the Kubernetes bundle as JSON, which is then loaded as a config again. A new field must survive that round trip.
- Several enums are strings validated in `validate` (`load.profile`, `auth.type`, pool `type`, `replay.format`, `replay.on_unmatched`); `target.protocol` is a real enum rejected at parse time.
- Durations are `ConfigDuration`, parsed with Go's `time.ParseDuration` syntax (`250ms`, `1h30m`).
- `target.read_buffer_bytes`, `target.write_buffer_bytes` and `report.per_operation` are accepted for compatibility with the Go harness and do nothing. Leave them.

### Encoding, pools and templating (`encode/`, `data/`)

- `Encoder::encode(&mut Target, &Scenario, &Pools, &mut ChaCha8Rng)` turns a picked scenario into a request. Base headers and auth come from `encode::headers`; credentials are read from the env vars the config names.
- Pools (`data::Pool`): `List`, `Range`, `Uuid`, `Sequence`, `Timestamp`; a `file` pool is read into a `List`. Harvest appends to `List` pools.
- Templating: a value that is **exactly** `{{pool}}` keeps the sampled value's native type (`data::render_value`); an embedded placeholder interpolates as a string (`render_string`). Sampled values are never rescanned for placeholders. Values spliced into a REST URL are percent-encoded (`encode::URL_COMPONENT`).
- Every placeholder is its own draw.

### Reproducibility

All randomness comes from `load.seed` (`0` means derive one from the wall clock and record it). The design is stronger than "one seeded RNG":

- **Each hit has its own RNG stream.** `MixTargeter::rng(seq)` seeds from `load.seed` and sets the stream to `(attack << 48) | seq`, where attack `0` is the warmup and `n` is phase `n`. `ScheduleTargeter` uses stream `seq`. So a seed reproduces every request regardless of worker concurrency or call order, with no lock.
- **Attribution is recomputed, not stored.** `MixTargeter::operation(seq)` re-derives which scenario a hit fired by replaying the first draw of that hit's stream. The scenario pick must therefore stay the *first* draw.
- **Draw order is behavior.** Scenario headers render after the path, body and variables so that adding a header to a seeded config does not change the other values. Adding, removing or reordering RNG draws in an encoder changes what every seeded run sends, and tests assert concrete values from fixed seeds.
- Outside the seed's reach by design: `sequence` and `timestamp` pools, harvested values, and a run that falls behind.

Do not introduce `rand::rng()`, `thread_rng`, OS entropy, or a time-derived value into anything that shapes a request or the schedule.

### Checks, SLOs and reports

- `checks::Checker::accepts` is **the one definition of success**; metrics, the SLO gate and reports all take it from there. `apply` reclassifies a result that passed HTTP but failed the application (a status outside `checks.status`, or a 2xx/3xx with a GraphQL `errors` array) by zeroing its code and recording a `check: ...` error. A real transport error is never masked.
- `slo.rs` evaluates thresholds against the overall metrics; a threshold of `0` is not enforced.
- `report.rs` writes `reports/<UTC timestamp>/` (with `-1`, `-2` on a collision) and a `latest` symlink on Unix: `text.txt`, `histogram.txt`, `metrics.json`, `per_operation.json`, `per_phase.json` (only when more than one phase ran), `run_manifest.json`, `junit.xml` (when enabled), `results.jsonl` (when `keep_raw`).
- Maps that reach a report or other output are `BTreeMap`, so ordering is deterministic.
- `RedactedConfig` replaces the value of any header whose name contains one of `SENSITIVE_HEADER_PARTS` (`auth`, `token`, `key`, `cookie`, ...) in the manifest. URLs, bodies and variables are written as-is, which is why credentials in a URL are rejected at validation.

### Replay (`replay/`)

`parse.rs` (JSONL or HAR → time-ordered events) → `matcher.rs` (each event to the scenario whose `match` rule it satisfies) → `schedule.rs` (timed hits, with `speed` and `copies`) → `targeter.rs` (adapters onto the engine's traits).

- `weight` is ignored in replay mode and `match` in profile mode, so one config serves both.
- An event that matches two scenarios is an error (`ReplayError::Ambiguous`); identical rules are rejected by validation without reading the log.
- The log contributes only *which scenario* and *when*. Request values still come from the pools.
- Limits: 10,000,000 scheduled hits (`MAX_SCHEDULED_HITS`) and a 24h span after `speed`.
- The load-profile fields (`profile`, `rate`, `duration`, `warmup`, `ramp`, `steps`) are rejected when replay is on.
- Read `docs/superpowers/specs/2026-10-21-production-log-replay-design.md` before extending it.

### `compare` and `kube`

- **`compare.rs`** only reads two finished report directories and never fires traffic. It gates latency percentiles and throughput; success rate is shown but not gated.
- **`kube.rs`** runs the same test as a Kubernetes Job by shelling out to `kubectl` (or `k3s kubectl`). `run_kube` first builds everything a local run builds before traffic, so a bad config fails on this machine. `Bundle::new` then makes the config self-contained: file pools and the replay log are copied into the bundle and their paths rewritten, `query_file` is cleared (already inlined), credentials named by `target.auth` are read from the environment, and the result goes into one Secret owned by the Job. The pod is started with only `--config /etc/redliner/redliner.yaml`.
  - Consequence: a run flag that changes the config works under `kube` for free, because the config is resolved locally. Anything a run reads from the *local machine* (a new file path field, a new credential env var) must be added to `Bundle::new`, or it will be missing in the pod.
  - With `--out`, a `busybox` helper container keeps the pod up until the reports are copied out with `kubectl cp`. After the Job is deleted, never wait for the pod's *status* to show that `redliner` exited: the kubelet reports nothing until every container has, and the helper waits for the client. Ask the helper (`Kubectl::drained`). See `docs/superpowers/specs/2026-12-22-kube-out-pprof-design.md`.
  - Read `docs/superpowers/specs/2026-12-19-redliner-kube-design.md` and `docs/superpowers/specs/2026-10-20-dockerize-k3s-design.md` before changing the Job, the image or the stop-signal handling.

### Plugins (`plugin.rs`, `interrupt.rs`, `crates/redliner-plugin-*`)

- `plugin.rs` finds the programs under `plugins`, calls them (one process per event, JSON on stdin and stdout) and tears them down. `run.rs::with_plugins` wraps both the local load and the Kubernetes Job. The protocol is documented in `docs/plugins.md`; third parties rely on it, so only add optional request fields within version `1`.
- `interrupt.rs` turns Ctrl-C and SIGTERM into a `Stop`. It is armed late without plugins (just before there is something to finish) and before the first `setup` with them. `Guard` says what a repeated Ctrl-C means.
- A plugin runs in its own process group, so a terminal's Ctrl-C never reaches a teardown.
- `load` is called when the measured load starts (`Live::begin`) and runs along with it. With `redliner kube` the client learns of that from the first `attack: ` line in the pod's log, so don't reword that line in `run.rs`.
- Plugins are stripped from the config the pod gets (`Bundle::new`).
- The K3s plugin checks everything it can before the build, creates only a namespace named after the request's `id`, and deletes only a namespace carrying its own label.
- Read `docs/superpowers/specs/2026-12-30-plugins-k3s-design.md` before extending either.

### The importer (`crates/redliner-import`)

Two front ends, `graphql/` (live introspection) and `openapi/` (OpenAPI 3.x / Swagger 2.0, walked as `serde_json::Value`), each build a source-agnostic `draft::Draft`. `draft::render` writes it as templated, commented YAML: text templating rather than a serde round trip, so the output can carry guidance comments.

- The contract: every draft must load and render under `redliner`'s own config loader. `testutil::assert_contract` enforces it; use it in any test that produces a draft.
- Never write a credential value into a draft: only header names and `auth.token_env`. URL userinfo and query strings are scrubbed (`lib.rs::scrub`).
- State-changing OpenAPI operations (`POST`/`PUT`/`PATCH`/`DELETE`) are written commented out unless `--include-unsafe`; GraphQL mutations are only noted.
- The fetcher does not follow a redirect to another origin, and never follows one on a POST.
- Errors exit `2`.

## Changing things

### Add or change a config field

1. Add the field to its struct in `config/mod.rs`, with a sensible zero/`Default` (use `Option` if unset must differ from zero).
2. Default it in `apply_defaults` and validate it in `validate` (push a message; do not return early).
3. If it names a local file, resolve it in `resolve_files` **and** bundle it in `kube.rs::Bundle::new`. If it names a credential env var, add it to `AuthConfig::env_vars`.
4. Add tests in `config/tests.rs`.
5. Add a row to `docs/configuration.md`, and update the README's example or CLI table if it is user-facing.
6. If the importer should emit it, update `draft::render` and its tests.
7. Add a `CHANGELOG.md` entry under *Unreleased*.

### Add a CLI flag

A flag of a load test goes in `cli.rs::RunArgs` (shared by a local run and `redliner kube`) and is applied in `apply_overrides`. Add a unit test in `cli.rs`, a row in the README's CLI table, and mention it against the config key in `docs/configuration.md`. Flags only for `kube` go in `KubeArgs` and `deploy/k3s/README.md`.

### Add a pool type, load profile, check or SLO

- Pool type: `data::Pool` + `build_pools`, the type and unused-field checks in `Config::validate`, `docs/configuration.md`.
- Load profile: `Config::apply_defaults` and `validate`, `phases::build_phases`, and a `Pacer` in `volley` only if the existing ones cannot express it.
- Check: `checks.rs`; keep `accepts` the single definition of success.
- SLO: `SloConfig`, `slo::evaluate`, the `--slo-*` flag, JUnit follows automatically.

### Touch the engine

Keep it free of redliner concepts. Its public API is semver-visible on crates.io; a breaking change is a `!` commit and a CHANGELOG note. `crates/volley/README.md` is the crate's rustdoc (`#![doc = include_str!]`), so its example is compiled by `cargo test`.

## Testing

- **Test-driven.** Write the failing test, watch it fail, make it pass. When you change behavior, change or add a test in the same change.
- **Where tests live.** Unit tests sit in `#[cfg(test)]` modules beside the code; `config/` keeps its tests in `config/tests.rs`. Integration tests: `crates/redliner/tests/e2e.rs` (drives `redliner::run(Args)` in-process), `tests/kube.rs` (the real binary against a fake `kubectl` shell script on `PATH`; Unix only), `tests/plugins.rs` (the real binary against shell-script plugins; Unix only), `crates/redliner-plugin-k3s/tests/plugin.rs` (against fake `docker`, `sudo`, `k3s` and `kubectl`), `crates/redliner-plugin-pprof/tests/plugin.rs` (against a fake `kubectl` and pprof server), `tests/smoke.rs`, `crates/redliner-import/tests/cli.rs`, `crates/volley/tests/memory.rs` (Linux only).
- **No external services.** Tests use hand-rolled in-process TCP mock servers on `127.0.0.1:0` (`spawn_mock`, `spawn_mock_seeded`, `spawn_error_mock`, `spawn_slow_mock` in `e2e.rs`; `testutil::spawn_mock*` in the importer). Do not add a mocking or HTTP-server dependency; extend these.
- **Assert concrete values.** Seeded runs are reproducible, so prefer exact values over ranges.
- **Temp files** are made by hand under `std::env::temp_dir()` with the process id and a counter in the name; there is no `tempfile` crate. Tests run in parallel, so every temp path must be unique.
- **No committed keys.** The HTTPS mock's certificate is generated at test time (`rcgen`).
- Fixtures: `crates/redliner/tests/fixtures/` and `crates/redliner-import/tests/fixtures/`.
- The e2e tests print run summaries and warnings to the test output; `connection refused` lines there are expected.

## Rust conventions

- **Errors:** one `thiserror` enum per module (`ConfigError`, `EncodeError`, `DataError`, `ReplayError`, `KubeError`, `PluginError`, `K3sError`, `CompareError`, `PhaseError`, `ImportError`, `volley::Error`). Messages are lowercase with no trailing period; wrapped errors use `#[source]` and name only their own context, so a cause prints once when the chain is walked. `anyhow` is for `run.rs`, where errors are mapped to `Exit`.
- **No `unwrap()` / `expect()` outside tests.** Recover a poisoned lock (`lock().unwrap_or_else(|e| e.into_inner())`) rather than panic.
- **Edition 2021, MSRV 1.89.** No edition-2024 syntax (no `if let` chains) and no std API newer than 1.89. To raise the MSRV, change `rust-version` in all five crate manifests and the CI `msrv` job together.
- **Determinism:** `BTreeMap` for anything that reaches a report or other output.
- Prefer enums over downcasting and borrowing over cloning. Comments say *why*, in full sentences; most functions carry a short doc comment, and many note the Go function they port.
- **Formatting:** match the surrounding code by hand. Lines run long where that reads better. Never reformat a file you are editing.
- **Dependencies:** keep them few. `rand` and `rand_chacha` share `rand_core` and must be bumped together. Features are deliberately minimal (`default-features = false` on `reqwest`, `chrono`, `mimalloc`).
- Release builds use fat LTO and one codegen unit; panics still unwind so a panicking worker cannot take the partial report down.

## Docs, changelog and spelling

- A user-visible change gets an entry in `CHANGELOG.md` under `## [Unreleased]` (Keep a Changelog headings: Added, Changed, Fixed, ...). Entries describe the effect on a user and, for a behavior change, the upgrade impact. Internal-only changes need none.
- Keep `README.md`, `docs/configuration.md`, `deploy/k3s/README.md` and the crate READMEs in step with behavior. `README.md` is also the crates.io page for `redliner`, so its links are **absolute GitHub URLs**; do not make them relative.
- `CONTRIBUTING.md` repeats the commands and CI list; update it when they change.
- Larger features get a design spec in `docs/superpowers/specs/` and a plan in `docs/superpowers/plans/`, named `YYYY-MM-DD-<topic>.md`. They are historical records: read the relevant one before extending a feature, and do not rewrite old ones to match new code.
- Add new project terms to `codebook.toml`.

## Git and releases

- **Conventional Commits** with an optional crate or area scope: `feat(volley): ...`, `fix(config): ...`, `docs: ...`, `ci(release): ...`; `!` marks a breaking change. Each commit should pass `make test && make lint`.
- A PR description says what changed and why, and notes the test coverage.
- **Releases are automated.** The version lives once, in `[workspace.package]` of the root `Cargo.toml`. `make release-patch` / `release-minor` / `release-major` (or `make release VERSION=X.Y.Z`) bumps it, updates the engine pin, dates the changelog section and refreshes `Cargo.lock`; that goes in a `chore(release): X.Y.Z` PR. Merging it makes `release.yml` tag `vX.Y.Z`, build every target, publish the image and the GitHub release with the changelog section as notes. A hand-pushed tag that does not match the version fails the workflow.
- Do not cut a release, publish a crate or push an image unless explicitly asked.

## Security and safety

- Credentials are read from env vars named in the config (`token_env`, `username_env`, `password_env`) and are never stored in a file. `deploy/k3s/secret.yaml` is gitignored for the same reason.
- The output of `redliner kube --dry-run` contains the config and its credentials. Do not paste it into a commit, an issue or a log.
- `user:password@` in a target URL is rejected; keep it that way.
- This is a load generator. The example configs target `localhost:8080` / `localhost:8081`. Running against anything else sends real traffic to someone's service: do it only when asked, against a target the requester controls. Use `--validate` to check a config.
- `-k` / `target.insecure_tls` is for self-signed test environments and prints a warning by design.

## Gotchas

- With no `--config`, `redliner` reads `redliner.yaml` from the current directory if one exists. Tests and scripts should pass `--config` or `--url` explicitly.
- `make build` and `cargo build --release` are slow (fat LTO). Use the dev profile for iteration.
- `cargo package` refuses to package a crate whose files have uncommitted changes unless you pass `--allow-dirty`.
- The `Dockerfile` builder pins its own Rust (`rust:1.99-slim-bookworm`) and `.dockerignore` deliberately excludes `rust-toolchain.toml`.
- `Dockerfile` sets `STOPSIGNAL SIGINT` and the Job sets `shareProcessNamespace` so a stopped pod behaves like Ctrl-C and still prints its summary. Both are load-bearing.
- A phase name includes its rate (`step-3(200 rps)`); `compare` matches phases by name.
- `seq` restarts at 0 in every phase, in results and in `results.jsonl`.
- Dependabot ignores `dtolnay/rust-toolchain` on purpose: its tags are Rust versions, and the MSRV job pins one.

## Before you say it is done

- [ ] A test covers the change, and it failed before the change.
- [ ] `make test` passes.
- [ ] `make lint` is clean.
- [ ] Any other CI check your change touches has been run (see *What CI runs*).
- [ ] No formatter was run; the diff contains only your change.
- [ ] Docs match: `docs/configuration.md`, `README.md`, `CHANGELOG.md` under *Unreleased*, `codebook.toml`.
- [ ] No credential value, and no unseeded randomness, was added.
- [ ] You reported what you ran and what you did not.
