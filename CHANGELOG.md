# Changelog

All notable changes to Redliner are documented here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/) and the project
adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.11.0] - 2027-01-01

### Added
- `redliner-plugin-pprof`, a separate binary: profiles a Go service with pprof
  during the load and stores the profiles with the report. It works with an app
  that the K3s plugin deploys for the run. Get it with
  `cargo install redliner-plugin-pprof` or from the release's own archive.
- Plugins get a `load` event when the measured load starts. It runs along with
  the load. A plugin that doesn't know it should exit `0`, as for any other.

### Changed
- The `redliner` library: `kube::run` takes a channel that learns when the
  measured load starts. The command line is unaffected.

### Removed
- `deploy/k3s/pprof.sh`: use the pprof plugin.

## [0.10.0] - 2027-01-01

### Added
- `redliner kube --out DIR` copies the report directory out of the pod, after a
  Ctrl-C too. It used to be an error. With it, the pod gets a small `busybox`
  helper container, and you need permission to `exec` into pods. Without it,
  nothing changes.
- `deploy/k3s/pprof.sh`, an example that runs `redliner kube` and stores CPU
  and heap pprof profiles of the service under test with the reports.

### Changed
- A replay prints an `attack: replay for …` line when its load starts, as a
  profile run does for each phase.
- A plugin's `report` step gets `report_dir` with `redliner kube --out` too.
- The `redliner` library: `kube::run` also returns where `--out` put the
  reports. The command line is unaffected.
- `redliner kube` fails at once when an init container's image can't be pulled
  (a service mesh's, for example), instead of after 5 minutes.

## [0.9.0] - 2026-12-30

### Added
- Plugins: programs in any language that redliner calls before the load, after
  the reports and at the end, listed under `plugins` in the config. A plugin
  can launch what is tested and return its URL, so `target.url` is optional
  when one is listed. It is torn down after a failure, Ctrl-C and SIGTERM too.
  Works with `redliner kube`. See `docs/plugins.md`.
- `--no-plugins` ignores the config's plugins and `--keep-env` leaves what they
  set up running.
- `redliner-plugin-k3s`, a separate binary: builds an app, deploys it to a new
  K3s namespace for one run and deletes it. Not installed by `install.sh`: use
  `cargo install redliner-plugin-k3s` or the release's own archive for it.

### Changed
- The `redliner` library: `kube::run` takes a function that starts listening
  for interrupts instead of a future. The command line is unaffected.

## [0.8.1] - 2026-12-25

### Changed
- crates.io packaging: `redliner-volley` and `redliner-import` have their own
  READMEs, every crate ships the MIT `LICENSE`, and the README's links work
  outside GitHub.
- The test TLS certificate is generated at test time; the committed
  certificate and private key are gone.

## [0.8.0] - 2026-12-20

### Changed
- `target.http2: false` (the default) now means HTTP/1.1 only, for the attack
  and the harvest probe. Over HTTPS the client used to offer both protocols,
  so a target that supports HTTP/2 got the whole load multiplexed over HTTP/2
  and `keep_alive` and `max_idle_conns` did nothing. Upgrade impact: an HTTPS
  target that negotiated HTTP/2 is now hit over HTTP/1.1, one request per
  connection at a time, so its connection count and latencies can differ from
  earlier runs. Set `target.http2: true` to keep HTTP/2; a target that
  accepts only HTTP/2 needs it. `http://` targets and `http2: true` are
  unchanged.
- `load.steps` under a `constant`, `poisson` or `ramp` profile is now a config
  error (exit 2), even when `load.duration` is set. Such a config used to run
  with the steps ignored. Remove `load.steps` or set `load.profile: steps`.
- `redliner-import` no longer follows a redirect to another origin, an
  `http://` to `https://` redirect on the same host included. The error names
  the destination; pass that URL instead.
- `redliner-volley`: `AttackerConfig::max_workers` now caps the in-flight
  requests of every attack on one `Attacker` together, not each attack
  separately; `http2: false` builds an HTTP/1.1-only client; and `Metrics`
  latency figures cover only the hits that were sent.
- `redliner-import`: `fetch::Fetcher::get_text` returns the final URL with the
  body, `(String, Url)`.

### Fixed
- A `ramp` fires one hit per slot of its schedule. Its hits went out in pairs,
  two at once, so a ramp hit the target in bursts and fired about as many
  hits as its rate called for only by firing each pair early. A ramp's
  `load fell behind` count was also one too high.
- A hit still waiting for a free worker (`load.max_workers`) when its phase
  ends is dropped and counted in the `load fell behind` warning. It used to be
  sent once a worker came free, after the phase had ended, and the next
  `steps` phase started only then.
- The `load fell behind` warning no longer fires for a hit due in a phase's
  last 10ms, which a busy machine can wake too late to send: a healthy
  `poisson` run on a loaded CI runner printed `fired 284 of 285 scheduled
  hits (1 dropped)`.
- A failed write to `results.jsonl` (a full disk, say) prints
  `warning: results.jsonl is incomplete: ...`. The file used to stop short
  without a word. The metrics, reports and exit code are unaffected.
- `--replay <log>` infers the log's format from its extension. A `format: har`
  in the config's `replay` block was kept, so `--replay b.jsonl` parsed the
  JSONL log as HAR and exited 2.
- A malformed replay `path` such as `https://user:pw@host` no longer prints
  the `user:pw@` in its error, in `malformed_examples` or in
  `run_manifest.json`.
- `redliner kube` deletes the Job when it loses track of the pod (`kubectl get
  pods` keeps failing, or the pod dies) instead of leaving the load running in
  the cluster.
- `redliner-import` error messages no longer print the `user:password@` of a
  URL typed without a scheme (`alice:hunter2@host/graphql`), or its query
  string.
- Documentation: the README's `--rate`/`--duration` override example used a
  `steps` config and exited 2; `compare` gates throughput only overall;
  a harvest replaces a non-`list` pool of the same name rather than adding to
  it; a `ramp` warmup runs at 10% of `ramp.to`; `load.seed` does not cover
  `sequence`, `timestamp` or harvested values; and a `scratch` image needs CA
  certificates for HTTPS targets.
- `-H` replaces a `target.headers` entry whose name differs only in case, and
  a later `-H` replaces an earlier one the same way. With `x-tok: old` in the
  config, `-H 'X-Tok: new'` used to keep both and send `old`.
- `--validate` catches three more configs that used to pass and then fail at
  run time:
  - a `{{placeholder}}` in a GraphQL scenario's `headers` that names no pool
    or harvest key, which failed every request with `unknown pool`. REST
    scenarios were already checked.
  - `load.steps` under a `constant`, `poisson` or `ramp` profile. The steps
    were ignored, and without a `load.duration` the run lasted 0s: it fired
    nothing and exited 1, or with `ramp` exited 2 once the harvest probe had
    hit the service. The error says to set `load.profile` to `steps` or remove
    `load.steps`.
  - a REST `target.url` with a query string or fragment. Scenario paths are
    appended to it, so `http://h/api?v=2` with the path `/items` requested
    `/api?v=2/items`. Put query parameters in the scenario `path`. GraphQL
    URLs and `--url` without a config file are unchanged.
- Requests that were never sent no longer count as 0ns latencies. A hit
  whose request could not be built (an invalid header value, say) or whose
  worker panicked went into every percentile, the mean, the min and
  `histogram.txt` as 0ns: with 70% of the hits failing to build and every
  response taking 200ms, the summary showed `latency p50: 0ns` and a
  `p50: 100ms` SLO passed. Latency figures and latency SLOs now cover the
  requests that were sent, timeouts and refused connections included. Unsent
  hits still count as requests, failures and `no response`, with their errors
  listed. `volley::AttackResult::was_sent` tells the two apart.
- A `steps` phase no longer waits for the previous phase's responses before
  it starts. The next step began only when every in-flight request of the
  step before had been answered, so the load dropped to zero between steps
  for as long as the slowest response took, up to `target.timeout`: two 1s
  steps at 50 rps against a target answering in 1.5s left 1.5s without a
  request between them. A step now starts firing when the one before it stops
  firing. The earlier step's responses are still collected, and counted under
  their own phase and scenario. `load.max_workers` now caps the in-flight
  requests of the whole run, overlapping phases included.
- A profile run that falls behind its schedule says so. When the
  `load.max_workers` cap, or a starved load generator, left hits unfired at
  the end of a phase, the run reported the hits it did fire and nothing else:
  `max_workers: 1` at 5000 rps for 2s fired 3,466 of 9,999 hits and exited 0
  with a p99 of 1.2ms. It now prints `warning: load fell behind: fired 3466
  of 9999 scheduled hits (6533 dropped); raise load.max_workers if the load
  generator, not the target, is the bottleneck` on stderr. The exit code and
  the SLO results are unchanged. Latency is measured from when a request is
  sent, so the wait for a free worker is not in the latency figures; see
  *Falling behind* in `docs/configuration.md`.
- A `load.max_workers` beyond what the async runtime can count (2^60, say)
  panicked with exit code 101 after the report directory was created. The cap
  is now limited to the runtime's maximum.
- `redliner-import`:
  - A `-H` header and the `--bearer-env` token are never sent to an origin
    other than the one you named. `openapi` followed a redirect to another
    scheme, host or port and sent the `-H` headers there. Such a redirect is
    now an error that names the destination, so you can pass that URL instead;
    redirects within the origin are followed as before.
  - A relative `servers` URL resolves against the URL that served the
    document after a redirect, not the one on the command line.
  - Error messages no longer print an `http(s)` URL's `user:password@` or
    query string.
    A 404 for `http://alice:hunter2@h/spec?access_token=...` printed all of
    it.
  - A drafted REST `target.url` never has a query string or fragment, which
    `--validate` now rejects. One in the spec's server URL or `--base-url` is
    dropped, with a note in the draft to add the query parameters to each
    scenario `path`.

## [0.7.0] - 2026-12-20

### Added
- `redliner kube` runs a load test as a Kubernetes Job with one command. It
  takes the flags of a local run, sends the config with the files and
  credentials it names, streams the output and exits with the run's code.
  Ctrl-C stops the pod and still prints the partial summary. See
  `deploy/k3s/README.md`.
- Releases publish a container image, `ghcr.io/danny-oneal/redliner:X.Y.Z`, for
  amd64 and arm64.
- Releases ship a Linux ARM64 binary, and `scripts/install.sh` installs it.

### Removed
- The manifests in `deploy/k3s/` and the `docker-build`, `image-save`,
  `k3s-import`, `k3s-deploy` and `k3s-logs` make targets, which `redliner kube`
  replaces. `make k3s-dev-image` loads an unreleased build into a local K3s.

### Changed
- Each example config now has its own directory under `configs/`, with the
  files it names beside it: `configs/rest-example/redliner.yaml`, and so on.
  Update paths in scripts that pass `--config configs/<name>.yaml`.
- The container image stops on `SIGINT`, so `docker stop` ends a run like
  Ctrl-C does, with a partial summary, instead of after a 10s timeout without one.
- Library API: the run flags moved from `Args` to `Args::run` (`RunArgs`).
- Configs (and `redliner-import`'s YAML specs) are parsed with
  `serde-saphyr`, a pure-Rust YAML parser, instead of `serde_yaml_ng`, whose
  `unsafe-libyaml` dependency is unmaintained (RUSTSEC-2024-0449). A parse
  error now reads `<message> at line L, column C`.
- The minimum supported Rust version is 1.89 (was 1.88), which the new YAML
  parser requires. Only building from source is affected.

## [0.6.0] - 2026-11-13

### Changed
- `scenarios[].weight` defaults to `1`, so a one-scenario config (the README's
  "minimal config") no longer needs it. An explicit `0` or negative weight is
  still an error.
- Upgrading from 0.5.x, five changes can alter a run (details under Fixed):
  - A fixed `load.seed` no longer reproduces 0.5.x runs. The `poisson`
    profile now fires a real Poisson process (burstier, so expect higher tail
    latency at the same `rate`), and each hit samples its values from its own
    seeded stream, so the same seed is now reproducible run to run.
  - Pool values spliced into a REST `path` are percent-encoded: a value
    `a/b` is sent as `a%2Fb`, `a&b=c` as one query value.
  - Validation is stricter, so a config that loaded before can now be
    rejected: credentials or a non-http(s) scheme in `target.url`, a REST
    `path` without a leading `/`, an unknown `{{placeholder}}`, an invalid
    method or header, a missing pool file, `checks.status` outside 100-599,
    `--rate`/`--duration` with a profile that ignores them, and replay
    `speed`/`copies` of `0`.
  - Firing faster than about 1000 rps keeps up to one CPU core busy, the
    price of evenly spaced hits instead of 1 ms bursts.
  - `results.jsonl` records gain `phase` and `timestamp_ns`, and
    `run_manifest.json` writes durations as text (`"10s"`).

### Removed
- Release archives for Windows, Intel macOS, ARM Linux and glibc Linux.
  Releases ship two targets: static x86_64 Linux (musl) and Apple Silicon
  macOS. `install.sh` now stops with a build-from-source hint on ARM Linux
  and Intel macOS; elsewhere, build from source (`cargo install --git
  https://github.com/danny-oneal/redliner redliner redliner-import --locked`).
- `redliner-volley` (breaking): the never-constructed `Error::Http` and
  `Error::Timeout` variants, and the unused `futures` dependency. A failed
  request was always reported in `AttackResult::error`, never as these.

### Added
- `volley::Metrics::add_with_success`, for callers whose idea of success is
  not "no error and a 2xx/3xx code". `Metrics::add` keeps that default.

### Fixed
- A status listed in `checks.status` (a 404 you expect, say) now counts as a
  success everywhere: the success rate, throughput, per-operation and
  per-phase tables, live lines, `metrics.json`, and the `success_rate` and
  `throughput_min` SLOs. Only the exit code and the built-in
  `successful_requests` check honoured it before, so such a run understated
  its success rate and throughput (0% when every response was an allowed
  status) and could fail its SLOs. A report written before this fix and one
  written after it are not comparable for such a config.
- A `user:password@` in a config file's `target.url` is a validation error, as
  it already was for `--url`. It used to be written to `run_manifest.json`,
  every `results.jsonl` line and the stderr banner. Use `target.auth` or a
  header instead. A `target.url` that isn't an `http://` or `https://` URL is
  rejected too, instead of failing every request.
- `--validate` catches configs that would fail every request or stop the run
  before traffic, and so does every run, before it creates a report dir: a
  REST `path` without a leading `/`, an invalid HTTP method, an invalid header
  name or value, a `{{placeholder}}` that names no pool or harvest `extract`
  key, and (`--validate` now builds the pools) a missing or unreadable file
  pool. An unset `token_env`-style variable, which fails a run, is a warning
  under `--validate`, so configs can be checked without the secret.
- Harvest can extract from a response that is a top-level JSON array
  (`extract: { skus: "[].sku" }`), as the docs said `[]` would. A path that
  doesn't fit the response now names its pool in the error.
- Pool validation: a file pool's `as` must be `string` or `int` (`as: Int`
  used to mean string), a `range` pool needs `min`/`max` (it used to yield
  only `0`), and a field the pool's type doesn't use (`as` on a `list`, `min`
  on a `sequence`) is an error instead of being ignored. A negative
  `target.max_idle_conns` is rejected; it used to turn connection pooling off.
- A `weight` of `.nan` or `.inf`, or weights whose total overflows, is
  rejected instead of leaving a scenario that never fires.
- A `checks.status` entry outside 100–599 is rejected; it used to wrap
  around (`65736` meant `200`).
- `--rate` (or `load.rate`) with a `ramp` or `steps` profile, and
  `--duration` (or `load.duration`) with `steps`, are errors instead of being
  silently ignored.
- Two runs started in the same second into the same report directory
  (parallel CI jobs, say) no longer share one run folder and overwrite each
  other's files: the later one gets `<timestamp>-1`, `-2`, …, and `latest`
  points at the folder each run actually used.
- Every `results.jsonl` record now carries its `phase` and its send time
  (`timestamp_ns`, Unix nanoseconds), so the stream can be plotted over time;
  `seq` restarts every phase, so it alone could not order or place a hit.
- `run_manifest.json` writes config durations as text the config accepts
  back (`"timeout": "10s"`, `"5400s"`, `"1.5ms"`) instead of raw
  nanoseconds (`"10000000000ns"`).
- Error messages print each cause once: a YAML parse error no longer repeats
  the parser's message, and a missing pool file reads `pool "ids": read
  ids.txt: No such file or directory` instead of naming no path and repeating
  the OS error three times.
- A run whose stdout is closed before the summary is printed
  (`redliner ... | head -1`) no longer panics with exit code 101; it exits
  with its verdict (0, 1 or 130).
- An interrupted run's summary labels its first line `run           :
  INTERRUPTED (partial results)`; it shared the `status        :` label with
  the status-class line, so a script matching that label read the wrong one.
- A report file that can't be written no longer hides the run's result: the
  summary (with the SLO verdict) is printed first, then the error, which now
  names the file (`write reports: reports/…/metrics.json: Is a directory`
  instead of `Is a directory`). The exit code is still 2.
- Docs: the README's minimal config and two `docs/configuration.md` examples
  (the `data.pools` block and the REST harvest form) now parse. A harvest
  path containing `[]` must be quoted inside `{ ... }`.
- `scripts/install.sh` accepts `REDLINER_VERSION` without the leading `v`
  (`0.5.0` as well as `v0.5.0`) instead of failing with a 404.
- Replay: when no events are left to replay, the error now shows the first
  three malformed-line reasons (`line 1: missing field "ts"`), not only the
  counts, so a wrong `replay.fields` mapping says what is wrong.
- Replay: the summary lists every scenario with a `match` rule, so one that
  matched nothing (a typo'd `match.operation`) shows `0` instead of being
  left out.
- Replay: a JSONL epoch timestamp logged as a quoted string
  (`"ts":"1760968800"`, as nginx `$msec` writes it) is read as the number
  instead of making the line malformed.
- Replay: `speed: 0`, `copies: 0`, `--speed 0` and `--copies 0` are
  validation errors (exit `2`) instead of silently meaning `1`.
- Replay: two scenarios with an identical `match` rule are a validation
  error, even when the log has no entry they would both match.
- Replay: a UTF-8 byte-order mark at the start of a JSONL log no longer makes
  the first line malformed (dropping its event).
- Docs: `replay.copies` multiplies the peak rate by up to N, not only the
  average; `docs/configuration.md` said the peak was not multiplied.
- Replay reads a JSONL log line by line instead of loading the whole file
  first, so peak memory no longer includes a copy of the raw log (a 132 MB
  log: about 300 MB to 220 MB).
- `redliner-import`:
  - A spec URL's query string (a presigned token, say) is no longer written
    into `target.url` when the spec's server URL is `""`, `"#"` or query-only.
  - A GraphQL endpoint's query string (`?api_key=…`) is no longer written to
    the draft's header comment or `target.url`; a note says to put
    credentials in `target.headers` or `target.auth`.
  - A spec value carrying DEL, a C1 control character (a mis-decoded
    Windows-1252 apostrophe, U+0092, say) or U+FFFE/U+FFFF no longer produces
    a draft that fails to load; such characters are written escaped.
  - A parameter whose example is an array or object gets a TODO naming its
    serialization style, and an array sends its first element, instead of
    silently sending the example as JSON text (`?tags=["red","blue"]`).
  - A spec file that starts with a UTF-8 byte-order mark (PowerShell 5's
    `Out-File`, older Notepad) loads instead of failing with "more than one
    document".
  - An operation or path item with its own `servers` gets a note naming the
    server, instead of silently firing at `target.url`.
  - OpenAPI edge cases: a Swagger 2.0 `basePath` without a leading `/` no
    longer runs into the host (`https://api.example.comapi`); an `example:
    null` body falls through to the schema's example instead of sending
    `null`; an OpenAPI 3.1 nullable type (`type: [integer, "null"]`) gets a
    typed placeholder; a path parameter declared in another case (`PetId`
    for `{petId}`) keeps its example instead of a TODO; a `+json` body
    (`application/vnd.api+json`) gets that `Content-Type` instead of
    `application/json`; a body example written as a JSON string is sent as
    that JSON, not as a string literal; a skipped operation's note names a
    parameter with no `in` instead of printing `None`.
  - A failed request prints its cause (`Connection refused`, say), not only
    "error sending request"; a GraphQL URL without `http://` or `https://`
    says to add one. `--bearer-env ""` is rejected, `-o <directory>` says it
    is a directory (with or without `--force`), and a spec URL written
    `HTTP://…` is fetched instead of read as a file path.
  - A spec whose operations share one `operationId` (5000 of them, say)
    drafts in under a second instead of minutes.
  - GraphQL: a type wrapped in 8 lists and non-nulls (`[[[[Int]!]!]!]!`)
    is read (7 before), and a deeper one's error names its field
    (`Query.matrix: LIST type without ofType …`) instead of naming nothing.
  - GraphQL: a non-null argument with a default value is optional, as the
    spec says: a root field's defaulted argument no longer gets a pool and a
    variable, and a field with one is no longer left out of selections.
  - An OpenAPI header parameter whose name is not a valid HTTP header name
    (`X Trace`, say) is skipped with a note, instead of producing a draft
    that `redliner --validate` rejects.
- The `poisson` profile (the default) now fires a Poisson process. It used
  to track the mean rate within about one hit, a near-constant load with
  little of the burstiness that drives queueing and tail latency (per-second
  counts had an index of dispersion of ~0.015 instead of ~1). Expect higher
  tail latencies than before at the same `rate`, and a different sequence of
  send times for a given `load.seed`.
- `redliner-volley`: `PoissonPacer` stops on a NaN or infinite rate instead
  of panicking in the scheduler task.
- Memory no longer grows with every request fired (~1.5 KB a hit, so a
  1000 rps hour-long soak needed ~5.5 GB): finished worker tasks are
  released as the attack goes instead of at its end.
- A hit whose worker task panics is reported as a failed request
  (`worker panicked: …`) instead of vanishing from the counts.
- Transport errors name their kind and cause and leave out the URL, e.g.
  `connect: error sending request: client error (Connect): tcp connect
  error: Connection refused (os error 111)` or `timeout: error sending
  request: operation timed out`. They used to read `error sending request
  for url (…)` whatever the cause, so a timeout looked like a refused
  connection, and every distinct URL added one more "distinct" error to
  the summary and `metrics.json` (millions on a long run against a target
  that went down). The list of distinct errors is also capped at 1000.
- Above ~1000 rps, hits are spaced evenly instead of fired in 1 ms bursts
  (at 5000 rps ~80% of hits went out within 50 µs of the previous one).
  The scheduler sleeps to within a millisecond of each hit and spins the
  rest, so such rates keep up to one core busy.
- The warmup and every phase share one HTTP client, so the measured run
  starts on the warmup's open connections and each `steps` phase on the
  last one's. A fresh client per phase put cold TCP/TLS handshakes into the
  first latencies of every phase.
- The summary's `elapsed` and the JUnit `time` cover the measured run only;
  they included the unmeasured warmup.
- A latency SLO is judged at the microsecond precision the summary shows.
  It compared the histogram's bucket edge, a few hundred nanoseconds above
  the real value, so a p50 of exactly 1ms failed `p50: 1ms` and printed as
  `target <= 1ms observed 1ms`.
- The warmup runs at 10% of the first phase's rate without rounding it down
  to whole requests per second (rate 15 warmed at 1 rps, not 1.5; rate 2.5 at
  1 rps, not 0.25).
- GraphQL scenario `headers` and every harvest request's `headers` are now
  sent. They were silently dropped, though `run_manifest.json` listed them.
  GraphQL scenario headers take `{{pool}}` placeholders, as REST ones do.
- A GraphQL scenario's `name` is sent as `operationName` only when its query
  defines an operation by that name. It was always sent, so spec-compliant
  servers rejected every anonymous query (the README's own example) with
  `Unknown operation named ...`.
- A fixed `load.seed` now reproduces which scenario and pool values each hit
  sends in a profile run. All workers shared one random stream, so the draw
  order followed task scheduling; each hit now draws from its own stream, as
  replay hits already did. A seeded run sends different values than the same
  seed did before.
- Per-operation reports count every REST hit. Hits were matched back to their
  scenario from the URL, which lost any hit whose sampled value held `/`, `&`
  or `?`; they are now attributed by the scenario that built them.
- REST pool values are percent-encoded where a `path` splices them in, so
  `sku={{skus}}` with the value `a&b=c` sends one `sku` parameter, not two,
  and a value holding `/` or `?` no longer changes the route. Only the
  template text of `path` is sent as written; bodies and headers are
  unchanged.
- A GraphQL `target.url` with a query string (`/graphql?tenant=t1`) keeps
  it intact: the `op` tag is joined with `&`. It was appended after a second
  `?`, so the server read `tenant` as `t1?op=<scenario>`.
- A GraphQL variable like `"{{ids}}}"` interpolates as the string `5}`
  instead of failing every request with `unknown pool ids}`, and an empty
  `{{}}` is reported as such instead of as `unknown pool` with no name.
- Harvest probes accept any 2xx response (a `201`, say), not only `200`, and
  connect as the attack does: over HTTP/2 when `target.http2` is set, and
  without reusing connections when `target.keep_alive` is `false`.

## [0.5.1] - 2026-10-31

### Changed
- Release archives, `scripts/install.sh` and the Docker image now include
  `redliner-import` next to `redliner`. The install script still installs
  releases from before it shipped (`REDLINER_VERSION=v0.5.0`).

### Fixed
- `redliner-import`:
  - A path parameter the spec doesn't declare (or declares in another case)
    gets a TODO pool instead of being sent as a literal `{name}`.
  - A base URL that isn't `http://` or `https://` (a server written
    `localhost:8080/api`, or `--base-url api.example.com`) is an error instead
    of a draft whose every request fails.
  - Numeric server-variable defaults (`default: 8080`) are substituted.
  - A spec whose path items are all external `$ref`s says how many were
    skipped and suggests bundling it, instead of only "no usable operations".
  - `Accept` and `Content-Type` header parameters are ignored, as OpenAPI
    requires, instead of becoming scenario headers.
  - A GraphQL endpoint that redirects is reported with the URL it redirects
    to, instead of as "introspection is disabled".
  - Request body examples under `schema.examples` (FastAPI, pydantic v2) are
    used.

## [0.5.0] - 2026-10-31

### Added
- `redliner-import`, a separate tool that scaffolds a Redliner config from a
  live GraphQL endpoint (introspection) or an OpenAPI 3.x / Swagger 2.0
  document. State-changing operations are commented out unless
  `--include-unsafe`. Credentials used to fetch the schema (`-H` values, the
  `--bearer-env` token, a `user:password@` in a URL, a spec URL's query) are
  never written to the draft, and text from the spec or server can't break out
  of the draft's comments. Install from source: `cargo install --path crates/redliner-import`.

## [0.4.1] - 2026-10-27

### Security
- `run_manifest.json` no longer stores credential header values
  (`Authorization`, `Cookie`, `*key*`, `*token*`, `*secret*`, …) from
  `target.headers`, `-H`, or scenario and harvest headers; they are written as
  `<redacted>`.

### Changed
- A run in which no request succeeded now exits `1` (built-in
  `successful_requests` check) even with no SLOs configured; previously a
  down target passed.

### Fixed
- `constant`, `steps` and `ramp` no longer truncate rates to whole numbers:
  `rate: 0.5` fired nothing and `rate: 2.7` ran at 2 rps.
- Validation rejects non-finite rates (`.nan`, `.inf`), and `constant` or
  `steps` loads too small to fire a request (`rate × duration ≤ 1`).

## [0.4.0] - 2026-10-27

### Added
- **Placeholders in REST scenario headers:** `headers` values in a REST
  scenario take `{{pool}}` placeholders, rendered per request. For example,
  `Idempotency-Key: "{{order_refs}}"` with a `uuid` pool sends a fresh key on
  every request. They render after the path and body, so adding one to a
  seeded config doesn't change the paths and bodies it sends. `target.headers`
  and `-H` are still sent as written.
- **p99.9 latency** in the run summary, `text.txt` and `metrics.json`
  (`latencies.p999`), with an SLO for it: `slos.p999` / `--slo-p999`.
- **Status classes** in the run summary and `text.txt`: one line such as
  `status : 2xx 480, 4xx 12, 5xx 3, no response 5`, so 4xx/5xx responses and
  requests that never got a response stand out without reading the full
  status-code list.
- **`target.insecure_tls` / `--insecure` (`-k`)** skips TLS certificate
  verification, so runs can reach staging or in-cluster services with
  self-signed certs. It covers the harvest probe as well as attack traffic,
  and every run (and `--validate`) that has it on prints a warning naming
  the target. Off by default.

### Changed
- `volley::Latencies` has a new `p999` field. This breaks external code that
  builds the struct without `..Default::default()`.
- `volley::AttackerConfig` has a new `danger_accept_invalid_certs` field
  (default `false`). This breaks external code that builds the struct
  without `..Default::default()`.

### Fixed
- A latency percentile can no longer read higher than `max`. The histogram
  reports a bucket's upper edge, so p99 could show e.g. `784µs` against a
  `max` of `783µs`; percentiles are now capped at the slowest request.

## [0.3.0] - 2026-10-27

### Added
- **`redliner compare <baseline> <candidate>`** prints the change between two
  runs' reports: p50/p95/p99, throughput and success rate, overall, per load
  phase (for `steps` runs) and per operation. With `--max-regression 10%`,
  it exits `1` when a latency percentile rises, or throughput falls, by more
  than 10% of the baseline, so CI can fail a build that got slower than the
  last one. `--junit <file>` also writes each gated metric as a JUnit test
  case, so CI test reports name the ones that regressed. It exits `2` when a
  report can't be read or the JUnit file can't be written, and warns when
  the runs fired at different rates.

## [0.2.0] - 2026-10-27

### Added
- **Production-log replay** — replay a structured production log (JSON lines
  or HAR) instead of a synthetic profile. Entries are matched to scenarios by
  per-scenario `match` rules (GraphQL `operation`; REST `method` + a `*` / `**`
  path glob) and fired in the log's order and at its inter-arrival pace through
  the existing attacker, checks, SLOs, and reports. Switch on with a `replay`
  block or `--replay <log>`; `replay.speed` / `--speed` compress time,
  `replay.copies` / `--copies` multiply volume over the same duration,
  `replay.window` slices the log, and `replay.on_unmatched: fail` / `--strict`
  aborts on unmatched entries. Request values still come from data pools.
  Malformed log lines are skipped and counted, a replay summary is printed and
  stored in `run_manifest.json`, and every parse/match failure is exit `2`
  before any request is fired. Epoch timestamp units (s/ms/µs/ns) are inferred
  by magnitude; the post-`speed` span is capped at 24h and the schedule at
  10,000,000 hits (both exit `2`); and a replay that falls behind records
  `fired`/`dropped`, fails a `replay_delivery` check (also in `junit.xml`),
  warns, and exits `1`. See `configs/replay-example.yaml`.
- **Live stats** — a progress line on stderr every 10s during the attack: the
  running request total plus the rate, success, p95 and failures of the last
  window. Set the interval with `report.live_stats` or `--live-stats` (`0s`
  turns it off; anything else must be at least `100ms`).
- **Zero-config runs** — `redliner --url https://host/path?q=1` benchmarks one
  endpoint with no config file: the path and query become a single REST
  scenario and everything else takes its default. `--method`, `--body` and
  `-H`/`--header` describe the request, and the usual flags (`--rate`,
  `--duration`, ...) still apply. A `redliner.yaml` in the current directory
  still takes precedence, `--header` also adds to a config file's
  `target.headers`, and running with neither a config nor `--url` now says so
  in one line instead of failing to read `redliner.yaml`.
- **Generator pools** — `uuid` (seeded v4 UUIDs), `sequence` (counts up from
  `start`, default 1) and `timestamp` (`rfc3339`, `unix` or `unix_ms`) pool
  types produce unique values such as idempotency keys, emails and
  correlation IDs with no data file. UUIDs come from `load.seed`, so a seeded
  run repeats them exactly.
- **SLO flags** — `--slo-success-rate`, `--slo-p50`, `--slo-p95`, `--slo-p99`
  and `--slo-throughput-min` override the `slos` block, so a zero-config run
  can gate CI in one line (`redliner --url ... --slo-p95 200ms`). `0`/`0s`
  turns a file's SLO off.
- **Graceful Ctrl-C** — the first Ctrl-C stops firing, lets in-flight requests
  finish, and writes the full report directory from the partial results
  (`"aborted": true` in `run_manifest.json`, an `INTERRUPTED` line in the
  summary), then exits `130`. A second Ctrl-C quits immediately without
  reports. Library users get `redliner::run_with_interrupt` and
  `volley::Attacker::attack_until`, which stops on a `watch` flag even mid-wait.

- **Static Linux binaries and an install script** — releases now include
  static musl builds for x86_64 and arm64 Linux, and every release asset has a
  `.sha256` checksum. `scripts/install.sh` picks the right asset, verifies the
  checksum (and refuses a release without one), and installs to
  `~/.local/bin`.

### Changed
- `slos.success_rate` must be a fraction from 0 to 1 and `slos.throughput_min`
  must be >= 0 (exit `2`). A percentage such as `99.5` used to be accepted and
  then failed every run.
- The engine crate is now the `redliner-volley` package (`volley` on
  crates.io is an unrelated crate), so both crates can be published. Code
  still imports it as `volley`; a git or path dependency on it needs
  `volley = { package = "redliner-volley", ... }`.
- Release builds use fat LTO, one codegen unit and stripped symbols, and the
  binary uses mimalloc. At 5000 rps against a local server the load
  generator's own CPU per request is ~28% lower, and the Linux binary shrinks
  from 10.9 MB to ~6 MB.
- `volley::Targeter::target` now takes the hit index `seq: u64` (breaking for
  external `Targeter` implementations).
- CLI overrides are now applied before defaults and validation, so overridden
  values are validated, `--seed 0` derives a wall-clock seed, and `--rate 0` /
  `--duration 0s` fall back to defaults.

### Fixed
- `redliner --version` reports the release's version. Releases 0.1.1–0.1.5
  were tagged without bumping the crates and all reported `0.1.0`. Releases
  are now cut from the crate version: CI tags `v<version>` when a version bump
  merges, refuses a tag that doesn't match it, and fails a binary that
  reports anything else.
- Templating no longer re-parses sampled values: a pool value containing `{{`
  (e.g. harvested or file-pool data) is inserted verbatim instead of failing
  the request as an unknown pool or bad template, and a value that references
  its own pool no longer hangs the run.

## [0.1.0] - 2026-10-20

Initial release — a from-scratch Rust port of an internal Go/Vegeta harness.

### Added
- **`volley` engine** — protocol-agnostic async load generation: `Target` /
  `AttackResult` / `Metrics`, the `Pacer` and `Targeter` traits, constant /
  Poisson (seeded, self-correcting) / linear pacers, and a tokio `Attacker`
  that fires at a paced rate over reqwest.
- **Declarative YAML config** with defaults, fail-fast validation (unknown keys
  rejected), Go-style durations, and config-relative file resolution.
- **GraphQL and REST** encoders behind one seam, selected by `target.protocol`,
  with env-sourced auth (`none` / `bearer` / `basic` / `header`) and a weighted
  operation mix.
- **Load profiles** `constant`, `poisson`, `ramp`, and `steps`, with an
  unmeasured warmup phase.
- **Data pools and templating** — `{{pool}}` placeholders in paths, bodies, and
  GraphQL variables, drawn from `list` / `range` / `file` pools, preserving
  native scalar types.
- **Harvest** — a pre-attack probe that seeds pools from the live service by
  JSON-path extraction, so every request resolves to real data.
- **App-layer checks** — reclassify a `200`-with-GraphQL-`errors` or an
  out-of-set status as a failure so the success rate and SLO gate tell the
  truth; transport errors are never masked.
- **SLO gate** on success rate, p50/p95/p99, and throughput, driving the exit
  code (`0` pass, `1` SLO violated, `2` config/runtime error).
- **Per-run report directory** — `reports/<timestamp>/` (plus a `latest`
  symlink) with a text summary, latency histogram, `metrics.json`, per-operation
  and per-phase breakdowns, `run_manifest.json`, `junit.xml`, and a raw
  `results.jsonl` stream.
- **Redline banner** — a tachometer bar printed in the run summary when a run
  violates one or more SLOs.
- **Reproducibility** — a fixed `load.seed` reproduces pacing and sampling.

[Unreleased]: https://github.com/danny-oneal/redliner/compare/v0.11.0...HEAD
[0.11.0]: https://github.com/danny-oneal/redliner/compare/v0.10.0...v0.11.0
[0.10.0]: https://github.com/danny-oneal/redliner/compare/v0.9.0...v0.10.0
[0.9.0]: https://github.com/danny-oneal/redliner/compare/v0.8.1...v0.9.0
[0.8.1]: https://github.com/danny-oneal/redliner/compare/v0.8.0...v0.8.1
[0.8.0]: https://github.com/danny-oneal/redliner/compare/v0.7.0...v0.8.0
[0.7.0]: https://github.com/danny-oneal/redliner/compare/v0.6.0...v0.7.0
[0.6.0]: https://github.com/danny-oneal/redliner/compare/v0.5.1...v0.6.0
[0.5.1]: https://github.com/danny-oneal/redliner/compare/v0.5.0...v0.5.1
[0.5.0]: https://github.com/danny-oneal/redliner/compare/v0.4.1...v0.5.0
[0.4.1]: https://github.com/danny-oneal/redliner/compare/v0.4.0...v0.4.1
[0.4.0]: https://github.com/danny-oneal/redliner/compare/v0.3.0...v0.4.0
[0.3.0]: https://github.com/danny-oneal/redliner/compare/v0.2.0...v0.3.0
[0.2.0]: https://github.com/danny-oneal/redliner/compare/v0.1.0...v0.2.0
[0.1.0]: https://github.com/danny-oneal/redliner/releases/tag/v0.1.0
