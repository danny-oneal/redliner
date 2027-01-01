# redliner-plugin-pprof

A [Redliner](https://github.com/danny-oneal/redliner) plugin that takes Go
pprof profiles of your service while it is under load, and stores them with the
report:

```bash
cargo install redliner redliner-plugin-pprof --locked
redliner kube --config bench.yaml --out reports
go tool pprof -http : reports/latest/pprof/cpu.pb.gz
```

```yaml
# bench.yaml
plugins:
  - use: pprof
    with: { target: deploy/api, port: 6060 }
```

It needs Redliner 0.11 or later, and a service that serves
[`net/http/pprof`](https://pkg.go.dev/net/http/pprof). The CPU profile starts
with the measured load, after the warmup; a heap profile follows. They are
`pprof/cpu.pb.gz` and `pprof/heap.pb.gz` in the report directory.

## With an app that is deployed for the run

List it after [`k3s`](https://github.com/danny-oneal/redliner/blob/main/crates/redliner-plugin-k3s/README.md).
The order matters: plugins are set up from top to bottom, and this one checks
that the app is there. One command then builds, deploys, loads, profiles and
cleans up:

```yaml
plugins:
  - use: k3s
    with:
      images: [{ name: "api:bench", build: . }]
      manifests: [deploy/api.yaml]
      service: api
      port: 8080
  - use: pprof
    with: { target: deploy/api, port: 6060 }
```

## Settings

| key | default | meaning |
| --- | --- | --- |
| `target`, `port` | *required*, or `url` | what `kubectl port-forward` takes, such as `deploy/api`, and the pprof port in the pod |
| `url` | none | instead of `target` and `port`: pprof on this machine, such as `http://127.0.0.1:6060` |
| `seconds` | `30` | how long to profile the CPU; make it shorter than the measured load |
| `namespace` | that of the service under load | where `target` is |
| `context` | the current one | the kubectl context of a local `redliner` run; with `redliner kube`, use its `--context` |

## Good to know

- **A wrong port costs no load:** the plugin checks that pprof answers before
  the load starts. A profile that fails later is only a warning.
- The pprof port may listen on `localhost` only, and needs no Service. You need
  permission to port-forward. To find the namespace on a local run, the plugin
  lists the cluster's Services; set `namespace` if you may not.
- Ctrl-C during the CPU profile discards it.
- It profiles one pod, not every replica.
- CPU profiling slows the service a little, so compare profiled runs with
  profiled runs. Go runs one CPU profile at a time in a process.
- `redliner kube` without `--out` leaves the report in the pod. The profiles are
  then in `pprof-<id>/` next to the config file.
