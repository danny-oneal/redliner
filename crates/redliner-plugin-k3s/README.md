# redliner-plugin-k3s

A [Redliner](https://github.com/danny-oneal/redliner) plugin that builds your
app, runs it in K3s for one load test and removes it:

```bash
cargo install redliner redliner-plugin-k3s --locked
redliner kube --config bench.yaml
```

```yaml
# bench.yaml
target: { protocol: rest }        # the plugin sets the URL
load: { profile: constant, rate: 200, duration: 30s }
scenarios:
  - { name: list, weight: 1, request: { path: /items } }
slos: { p95: 250ms, success_rate: 0.99 }
plugins:
  - use: k3s
    with:
      images:
        - { name: "api:bench", build: . }
      manifests: [deploy/api.yaml, deploy/postgres.yaml]
      service: api
      port: 8080
```

It builds the images, loads them into K3s, applies the manifests to a new
namespace, waits until everything is ready and gives Redliner the address.
Afterwards it deletes the namespace, also when the run fails or you press
Ctrl-C.

## Settings

Paths are relative to the config file.

| key | default | meaning |
| --- | --- | --- |
| `images[].name` | *required* | the image, exactly as the manifests name it |
| `images[].build` | *required* | Docker's build context |
| `images[].dockerfile` | Docker's | the Dockerfile |
| `images[].via` | `import` | `import` into the K3s on this machine, or `push` to the registry in `name` |
| `manifests` | *required* | files or directories for `kubectl apply -f` |
| `service`, `port` | *required* | the Service to test, and its port |
| `path` | none | added to the URL; for GraphQL, the endpoint's path, such as `/query` |
| `ready_timeout` | `5m` | how long the app may take to come up once deployed |
| `context` | the current one | the kubectl context of a local `redliner` run; with `redliner kube`, use its `--context` |

Leave out `images` to deploy images that already exist. If the build and
`ready_timeout` together take more than 10 minutes, raise the plugin's
[`timeout`](https://github.com/danny-oneal/redliner/blob/main/docs/plugins.md).

## What your manifests need

- **Everything the app uses.** The namespace starts empty, so databases,
  Secrets and ConfigMaps have to be in the manifests.
- **No namespace of their own, and nothing cluster-wide,** such as a
  ClusterRole. Deleting the namespace would not remove it, so it is refused.
- **An image tag other than `latest`,** unless you use `via: push`. Kubernetes
  would try to pull `latest` instead of using the imported image.
- **A `readinessProbe`.** Without one the load may start before the app
  listens. The plugin warns about it.

The load starts once every Job, such as a migration, has completed and every
Deployment, StatefulSet, DaemonSet and Pod is ready. For anything else behind
the Service, the plugin warns that it doesn't wait.

## Import needs sudo

K3s's image store belongs to root, and a plugin can't ask for a password. Run
`sudo -v` just before, or allow `k3s ctr` without a password in sudoers. With
`via: push` it isn't needed. Use `push` for a remote cluster or one with
several nodes too, because `import` only reaches the node it runs on, and from
macOS, where K3s doesn't run.

## Good to know

- On a single node, the app, its database and the load share the CPU. Compare
  runs with each other rather than with production.
- A plain `redliner` run works on the K3s node itself, where the Service's IP is
  reachable. From another machine, or for a headless Service, use
  `redliner kube`.
- Images stay on the node, which keeps the next run fast.
- If Redliner is killed or its terminal closes, find what is left with
  `kubectl get namespaces -l app.kubernetes.io/managed-by=redliner-plugin-k3s`.
