# Running Redliner on K3s

`redliner kube` runs a load test inside the cluster. It takes the same flags as
a local run, shows the same output, and exits with the same code:

```bash
redliner kube --url http://my-svc/health --rate 50 --duration 30s --slo-p95 250ms
```

You need [`redliner`](../../README.md#install) and a `kubectl` that can reach
the cluster. It works on any Kubernetes cluster, not only K3s.

On the K3s node itself, the default kubeconfig is readable only by root. Give
your user a copy first:

```bash
mkdir -p ~/.kube && sudo k3s kubectl config view --raw > ~/.kube/config
chmod 600 ~/.kube/config
export KUBECONFIG=~/.kube/config
```

## Use a config file

```bash
BENCH_TOKEN=... redliner kube --config my.yaml
```

Query files, pool files and replay logs that the config names are sent along.
So are the environment variables that `target.auth` names. The config is
checked on your machine before anything is created in the cluster.

`target.url` must be reachable from the pod: a Service name such as
`http://my-svc` (same namespace) or `http://my-svc.other-namespace`, or an
external URL. A `localhost` target is refused, because in the cluster that is
the pod itself.

## Build and deploy the app too

With [`redliner-plugin-k3s`](../../crates/redliner-plugin-k3s/README.md), one
command builds your app, deploys it to a namespace of its own, runs the load
and deletes the namespace. The plugin runs on your machine; only the load and
the app run in the cluster.

## Options

These are added to the flags of a local run:

| flag                | meaning |
| ------------------- | ------- |
| `-n`, `--namespace` | namespace to run in (default: the kubectl context's) |
| `--context`         | kubectl context to use (default: the current one) |
| `--image`           | image to run (default: the one published with your `redliner` version) |
| `--dry-run`         | print the manifest instead of running it |

Exit codes are those of a local run: `0` passed, `1` an SLO was violated or no
request succeeded, `2` config, runtime or cluster error, `130` interrupted.

**Ctrl-C** (or `SIGTERM`, such as a cancelled CI job) deletes the Job. The pod stops firing, and its partial summary is
still printed.

## What it creates

Each run creates one Job and one Secret, both named `redliner-<timestamp>`. The
Secret holds the config, its files and the credentials. The Job is kept for an
hour after it finishes, so `kubectl logs job/redliner-<timestamp>` still works.
Then Kubernetes deletes it and its Secret.

The pod sets no CPU limit, because a throttled load generator reports its own
delay as target latency.

## Limits

- The report directory is discarded with the pod, so `--out` is refused and
  `report.junit` is ignored. The summary in the output is the result.
- Progress lines, which a local run writes to stderr, arrive on stdout with the
  summary, because Kubernetes keeps one log per container.
- On a single node, the target and the load generator share the CPU. Compare
  runs with each other rather than with production.
- The config and its files must fit in 1 MiB, the size limit of a Secret. That
  mostly matters for replay logs.

## Without installing redliner

For a single endpoint, `kubectl` alone is enough. Use the newest version from
the [releases page](https://github.com/danny-oneal/redliner/releases):

```bash
kubectl run redliner --rm -i --restart=Never \
  --image=ghcr.io/danny-oneal/redliner:X.Y.Z -- \
  --url http://my-svc/health --rate 50 --duration 30s
```

## Use your own manifests

`--dry-run` prints the Secret and the Job as JSON, which you can save or adapt,
for example into a `CronJob`. The output contains the credentials, so don't
commit it as it is.

```bash
redliner kube --config my.yaml --dry-run | kubectl create -f -
```

A Secret created this way is not deleted with its Job.

## Run an unreleased build

`make k3s-dev-image` builds `redliner:dev` from your checkout and loads it into
the K3s on this machine. It needs Docker and sudo.

```bash
make k3s-dev-image
redliner kube --image redliner:dev --url http://my-svc/health
```
