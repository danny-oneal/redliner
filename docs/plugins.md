# Plugins

A plugin is a program that `redliner` calls around a run: to launch what is
being tested, to do something with the result, to clean up. It can be written
in any language. Redliner knows nothing about what a plugin does.

To use one, list it in the config:

```yaml
plugins:
  - use: k3s                  # redliner-plugin-k3s, found on PATH
    timeout: 10m              # for its setup; this is the default
    with: { service: api }    # the plugin's own settings
  - use: ./plugins/notify.sh  # has a slash: a path from the config file
```

Two plugins come with Redliner:

- [`k3s`](../crates/redliner-plugin-k3s/README.md) builds an app and runs it in
  K3s for one test.
- [`pprof`](../crates/redliner-plugin-pprof/README.md) stores Go pprof profiles
  of the service under load with the report.

**A plugin runs with your permissions.** Read a config from someone else, and
the plugins it names, as you would read their Makefile. `--validate` checks
that the plugins exist and runs none of them.

## What happens in a run

1. Redliner checks the config, replay log, credentials, pools and plugins.
2. It calls `setup` on each plugin, in order.
3. It harvests and fires the load. When the measured load starts, after the
   warmup, it calls `load` on all plugins at once, and goes on with the load.
4. It writes the reports and waits for the `load` calls to end. Then it calls
   `report` on each plugin, in order.
5. It calls `teardown` on each plugin whose `setup` was called, last one first.

`teardown` also runs after a failure, Ctrl-C and SIGTERM.

| what happens | result |
| --- | --- |
| `setup` fails, times out or gives a bad reply | no load; teardown; exit `2` |
| the load can't run | teardown; exit `2` |
| `load` or `report` fails | a warning |
| `teardown` fails | a warning with the plugin's `id` |
| Ctrl-C or SIGTERM | the current step stops; teardown; exit `130` |
| Ctrl-C again | in-flight requests and reports are skipped; teardown; exit `130` |
| Ctrl-C a third time | redliner quits without teardown |
| redliner is killed, or its terminal closes | no teardown; use `nohup` or `tmux` for a long run |

`report` and `teardown` may take 5 minutes each. `load` may take as long as the
load and 5 minutes more; an interrupt stops it.

| flag | meaning |
| --- | --- |
| `--keep-env` | skip `teardown` and leave everything running |
| `--no-plugins` | ignore the `plugins` block |

To repeat a test without building again, run once with `--keep-env`, then
with `--no-plugins --url <the URL the plugin printed>`.

With `redliner kube`, the plugins run on your machine and only the load runs in
the cluster. `--dry-run` runs no plugins.

## Write a plugin

Redliner starts the program once per event, in the config file's directory:

- **The first argument** is the event: `setup`, `load`, `report` or `teardown`. Exit
  `0` for one you don't know or need.
- **stdin** is one JSON object, described below.
- **stdout** is for the reply to `setup`. Print nothing else there.
- **stderr** is shown to the user as it comes, each line after `[name]`.
- **Exit code** `0` is success.

This plugin builds and starts a local server. It uses `jq` and `curl`:

```sh
#!/bin/sh
set -eu
request=$(cat)
case $1 in
setup)
    cargo build --release >&2
    ./target/release/server > server.log 2>&1 &
    pid=$!
    until curl -fs http://127.0.0.1:8080/ > /dev/null; do
        kill -0 "$pid" # fails, and so does setup, if the server has died
        sleep 1
    done
    printf '{"target":{"url":"http://127.0.0.1:8080"},"state":{"pid":%s}}' "$pid" ;;
teardown)
    pid=$(printf %s "$request" | jq -r '.state.pid // empty')
    [ -z "$pid" ] || kill "$pid" ;;
esac
```

### The request

| field | events | meaning |
| --- | --- | --- |
| `protocol` | all | `1` |
| `id` | all | unique to this run and this entry of `plugins`; digits and dashes |
| `with` | all | the plugin's settings from the config |
| `runner` | all | `local` or `kube`: where the load comes from |
| `kube` | all, with `redliner kube` | `context` and `namespace` as given by the flags, or `null` |
| `target.url` | all | the target as known so far, or `null` |
| `state` | all | what this plugin's `setup` returned, or `null` |
| `exit_code` | `report` | what redliner will exit with, unless it is interrupted later |
| `passed` | `report` | `true` if `exit_code` is `0` |
| `report_dir` | `report` | the absolute report directory; `null` with `redliner kube`, where it stays in the pod, unless `--out` copies it |
| `started_at`, `finished_at` | `report` | when the load ran, in UTC; for example to query a profiler |

Ignore fields you don't know; later versions may add some.

### The reply to `setup`

```json
{
  "target": { "url": "http://127.0.0.1:8080", "headers": { "x-tenant": "bench" } },
  "state": { "pid": 4711 }
}
```

Everything is optional, and an empty reply is fine. An unknown field is an
error. Only one plugin may return a URL. The URL and headers replace those in
the config, and `--url` and `-H` replace the plugin's.

### Cleaning up

`teardown` gets no `state` if `setup` failed or was stopped, because it never
replied. So name what you create after `id`, and `teardown` can always find it.

A plugin that is stopped gets SIGTERM, with everything it started, and SIGKILL
if anything is left 10 seconds later. The same happens to what a failed `setup`
left running.

A process that has to outlive `setup`, like the server above, is left alone once
`setup` has succeeded. Redirect its stdout and stderr, as the example does: they
lead to redliner, which with `--keep-env` ends first.

### Secrets

Plugins inherit redliner's environment. Put the *name* of a variable in `with`,
not its value: `with` is written to `run_manifest.json`. `state` is not written
anywhere. Header values are redacted there only if the
[header's name](configuration.md#target) says that it holds a credential.
