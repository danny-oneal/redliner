# Plugins, and a K3s environment plugin: Design

**Date:** 2026-12-30
**Status:** Implemented
**Topic:** Build an app, launch it in K3s, load test it and remove it with one
command, without putting any of that into redliner.

## Intent

Today the service under test has to be running before redliner starts. The
owner wants to do it all in one place: build and launch an environment, test
it, clean it up. They also want users to write their own plugins, or use
someone else's, for specialized tasks. Redliner itself must not gain the
infrastructure code.

So there are two deliverables: a small calling convention in redliner, and
`redliner-plugin-k3s`, a separate program that uses it. **K3s is the priority**,
which makes `redliner kube` a first-class path and not an afterthought.

```bash
redliner kube --config bench.yaml   # build, deploy, test in-cluster, remove
```

## Goals

- One command takes a source checkout to an SLO exit code on K3s.
- A plugin can be written in any language; a trivial one is a short shell script.
- The environment is removed after success, failure, Ctrl-C and SIGTERM.
- A run without plugins behaves exactly as it does now.

## Non-goals

- A plugin registry or a `plugin install` command.
- Sandboxing. A plugin runs with the user's permissions, like a Makefile.
- Plugins called per request. They would add the generator's own delay to the
  measurement and could break seeded reproducibility.
- Plugins that change the load, checks or SLOs, or that can fail a run.
- Copying reports out of the pod (already a non-goal of `redliner kube`).
- A Compose plugin. It can come later on the same protocol.

## Anti-goals

- Redliner containing the words Docker, image or manifest because of this
  feature. `plugin.rs` knows how to call a program and nothing more.
- A run that leaves an environment behind without saying so.
- A plugin that alters or deletes anything it did not create.

## Approaches

1. **External programs, JSON over stdin/stdout (chosen by the owner).** Any
   language, can run Docker and `kubectl`, and redliner already drives
   `kubectl` this way. Too slow to call per request; no isolation.
2. **WebAssembly modules.** Sandboxed and fast enough for per-request hooks,
   but a sandbox can't build or deploy, which is the main use.
3. **Rust crates compiled into a custom binary.** Full speed, but every user
   needs a Rust toolchain and redliner's internals become a public API.

## Part 1: plugins in redliner

### Config

```yaml
plugins:
  - use: k3s                    # runs redliner-plugin-k3s from PATH
    timeout: 10m                # for setup; default 10m
    with: { ... }               # passed through, not interpreted
  - use: ./plugins/notify.sh    # contains a slash: a path from the config file
```

- `plugins` is a list of structs with `deny_unknown_fields`, like the rest of
  the config. `with` is a free-form map.
- `use` without a slash must match `[a-z0-9-]+`.
- `target.url` may be missing when at least one plugin is listed.
- The config, including `with`, is recorded in `run_manifest.json`. Secrets go
  in `with` as env var *names*; plugins inherit redliner's environment.
- An empty `plugins` list is not serialized, so an older `--image` still
  accepts the config that `redliner kube` sends.

New run flags, on both `redliner` and `redliner kube`:

| flag | meaning |
| --- | --- |
| `--no-plugins` | ignore the `plugins` block; a target URL is then required |
| `--keep-env` | never call `teardown` |

Together they give a fast loop: run once with `--keep-env`, then repeat with
`--no-plugins --url <the printed URL>`.

### Protocol, version 1

Redliner starts the program once per event. The first argument is the event
name, stdin is one JSON object, and stdout is one JSON object or empty. Stderr
is shown live, each line prefixed with `[<name>] `. Exit code 0 means success.
The working directory is the config file's directory.

Fields in every request:

| field | meaning |
| --- | --- |
| `protocol` | `1` |
| `id` | unique per run and per `plugins` entry, the same for all its events, lowercase and DNS-safe, e.g. `20261230101500-042-0` |
| `with` | the plugin's block from the config |
| `runner` | `"local"` or `"kube"`: where the load will come from |
| `kube` | `{ "context", "namespace" }` from the flags, each possibly null; only when `runner` is `kube` |
| `target` | `{ "url" }`, null until known |
| `state` | what this plugin's `setup` returned, or null |

| event | when | extra request fields | reply |
| --- | --- | --- | --- |
| `setup` | before harvest and load | none | `{ "target": { "url", "headers" }, "state" }`, all optional |
| `report` | after the reports are written | `exit_code`, `passed`, `report_dir`, `started_at`, `finished_at` | ignored |
| `teardown` | last, always | none | ignored |

- A plugin ignores an event by exiting 0 with no output.
- An unknown field in a `setup` reply is an error, so a typo is not silent.
- `state` is never logged or written to a report.
- `teardown` must work without `state`, because a failed or killed `setup`
  returns none. `id` exists so that a plugin can name what it creates after it
  and find it again. It differs per entry, so listing a plugin twice is safe.
- `report_dir` is absolute, or null under `redliner kube`, where the reports
  stay in the pod. The event is still sent, so a notifier works in both places.

### Precedence

Config file, then plugin, then command line. `--url` and `-H` therefore beat a
plugin. Two plugins returning a URL is an error. Returned headers are merged
into `target.headers` and go through the same validation and redaction.

### Run order

1. Load and validate the config, all but a missing `target.url`. Find every
   plugin and check that it is executable. Build the replay schedule, encoder
   and pools. All of this fails before anything is built or deployed. The
   encoder copies the URL and headers, so it is built again after `setup`.
2. `setup`, in listed order. Each plugin sees the URL known so far, so a later
   one can seed data into what an earlier one launched.
3. Validate the resulting target. Still no URL is an error. `redliner kube`
   applies its loopback check here.
4. Local: harvest, load, reports. Kube: create the Job and follow it.
5. `report`, in listed order, if the load ran to a verdict or was interrupted.
6. `teardown`, in reverse order, for every plugin whose `setup` was started.

`--validate` does step 1 and never runs a plugin. `kube --dry-run` never runs
one either, so without a URL in the config it asks for `--url`.

For `redliner kube`, plugins run on the user's machine and are stripped from
the config that goes to the pod.

### Failures and interrupts

| what happens | result |
| --- | --- |
| `setup` fails, times out or replies with bad JSON | skip the load, tear down, exit 2 |
| the load errors | tear down, exit 2 |
| `report` fails | warning; exit code unchanged |
| `teardown` fails | warning naming the plugin and its `id`; exit code unchanged |
| first Ctrl-C, or SIGTERM | stop the current step, tear down, exit 130 |
| the same, during `report` or `teardown` | skip the remaining `report` calls, let teardown finish, exit 130 even though the verdict is already printed |
| second Ctrl-C | stop waiting for in-flight requests and reports, tear down, exit 130 |
| third Ctrl-C | exit at once, saying that the environment may still be running |

- The interrupt handler is armed before the first `setup`. Without plugins it
  is armed where it is today, and a second Ctrl-C still exits at once.
- Under `redliner kube`, an interrupt always deletes the Job before `teardown`.
- Each plugin runs in its own process group, so a terminal's Ctrl-C does not
  reach it directly. To stop one, redliner sends the group SIGTERM, then
  SIGKILL if anything is left after 10 seconds.
- `report` and `teardown` each time out after 5 minutes.
- `kill -9` of redliner leaves the environment running. The K3s plugin labels
  what it creates so that one command finds it.

### Code

- `crates/redliner/src/plugin.rs` (new): lookup, one call with its timeout, and
  the set of started plugins with its teardown.
- `config`: the `plugins` block, and a target that may be completed later.
- `run.rs` / `kube.rs`: the order above, for both paths, sharing one interrupt
  signal instead of each arming its own.
- `volley` does not change.

## Part 2: `redliner-plugin-k3s`

```yaml
plugins:
  - use: k3s
    with:
      images:
        - name: api:bench          # exactly as the manifests name it
          build: .                 # Docker build context
          dockerfile: Dockerfile   # optional
          via: import              # import (default) or push
      manifests: [deploy/api.yaml, deploy/postgres.yaml]
      service: api
      port: 8080
      path: /query                 # optional; a GraphQL endpoint's path
      ready_timeout: 5m            # optional
      context: null                # optional; for local runs, see below
```

### Setup

1. Check `with`, the tools it needs and access to the cluster, before the build.
2. `docker build` each image.
3. Load each one. `import` is `docker save | sudo -n k3s ctr images import -`,
   for a K3s node on this machine. `push` is `docker push`, for a remote or
   multi-node cluster, with `name` including the registry.
4. Create the namespace `redliner-env-<id>`, labelled
   `app.kubernetes.io/managed-by=redliner-plugin-k3s`.
5. `kubectl apply` the manifests into it.
6. Wait until every Deployment, StatefulSet and DaemonSet is rolled out and
   every Job, such as a migration, has completed. On failure, print the pods' status, recent events and last log lines.
7. Print the namespace, URL and removal command, and reply with the URL.

`images` may be empty, to deploy images that already exist.

### Teardown

Delete the run's namespace and wait for it to go, so that a run started right
after does not share the CPU with pods that are still stopping. The images stay
on the node, which keeps the next build and import fast.

### Decisions

- **A fresh namespace per run.** Nothing existing is touched, removal is one
  delete, and new pods always start from the image just imported.
- **Cluster-scoped objects are refused**, because deleting the namespace would
  not remove them. So is a manifest that names another namespace.
- **The manifests must be self-contained.** Secrets, databases and config the
  app needs are part of them, since the namespace starts empty.
- **`sudo -n`, never a prompt.** A plugin runs in a background process group
  and can't read a password from the terminal. If sudo would ask, setup fails
  before the build and says to run `sudo -v` first or use `via: push`.
- **An imported image needs a tag other than `latest`.** Kubernetes always
  pulls `latest` by default, which fails for an image that is only on the node.
- **`kubectl`, or `k3s kubectl`**, found as `redliner kube` finds it. For a kube
  run the plugin uses the same `--context`, and setting a different
  `with.context` is an error. A local run uses `with.context`, or the current one.
- **The URL depends on `runner`.** For `kube` it is
  `http://<service>.<namespace>:<port><path>`. For `local` it is the Service's cluster
  IP, which is reachable from the K3s node itself. If a connection to it fails,
  setup fails and suggests `redliner kube`. No port-forward: it would become the
  bottleneck being measured.
- **`path` is for GraphQL**, where `target.url` is the full endpoint. A REST
  scenario carries its own path, so there it is a prefix, if used at all.
- **Readiness comes from the app's own probe.** Without a `readinessProbe`,
  Kubernetes calls a pod ready before the app listens, and the first requests
  fail. Setup warns when a pod behind `service` has none.
- **The load Job stays in the user's namespace** (`-n`), so its logs outlive the
  environment.

### Packaging

A fourth workspace crate and binary, `crates/redliner-plugin-k3s`, versioned and
released with the others. It depends on neither `redliner` nor `volley` at
runtime, as `redliner-import` does not. It is published to crates.io and as its
own release asset. `install.sh` and the container image don't include it: a
user who doesn't want it never gets it.

## Known limits

- On a single-node K3s the app, its database and the load generator share one
  machine, so they compete for CPU. `redliner kube` has this today; the guide
  should say it.
- Reports stay in the pod, so `redliner compare` can't be used on kube runs.

## Testing

- Redliner: end-to-end tests with fake shell plugins, in the style of the fake
  `kubectl` in `tests/kube.rs`. They cover call order, every row of the failure
  table, both flags, precedence, and the config the pod receives.
- K3s plugin: fake `docker`, `sudo`, `k3s` and `kubectl` that record their
  calls. They cover both `via` modes, each refusal, and teardown without state.
- By hand before release: one real run on K3s from source to exit code, one
  Ctrl-C during the build and one during the load, each leaving no namespace.

## Documentation

`docs/plugins.md` (the protocol, with a complete shell example), a row per key
in `docs/configuration.md`, a K3s section in `deploy/k3s/README.md`, and the
README, CHANGELOG and agent guidance.

## Order of work

1. The plugin host for local runs.
2. The same for `redliner kube`.
3. `redliner-plugin-k3s`, its packaging and the guide.

Each step is usable and reviewable on its own.

## Left to the builder

Type and module layout, error wording, how cluster-scoped objects are detected,
the CI and release workflow changes, and how `id` is derived.
