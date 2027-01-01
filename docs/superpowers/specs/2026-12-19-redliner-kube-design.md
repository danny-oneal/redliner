# One-command cluster runs (`redliner kube`) — Design

**Date:** 2026-12-19
**Status:** Implemented. Replaces the manifests and image-import runbook of
[2026-10-20-dockerize-k3s-design.md](2026-10-20-dockerize-k3s-design.md).
**Topic:** Run a load test in K3s with one command and no file to edit.

## Intent

Running in K3s is the most common use of Redliner, and it took six commands, a
hand-edited ConfigMap, Docker, sudo and a full compile. A local run takes one
command. `redliner kube` makes the cluster run the same command.

## Non-goals

- Copying reports out of the pod. The output is the result, as before.
  (Added later: [2026-12-22-kube-out-pprof-design.md](2026-12-22-kube-out-pprof-design.md).)
- Scheduled or distributed runs, Helm, an operator.

## Decisions

- **The flags are the run flags.** `RunArgs` is flattened into both the top
  level and `kube`, so a new run flag works in both without extra code.
- **The resolved config is what's sent**, not the file. Loading has already
  applied the flags and defaults and inlined the query files, so a config file
  and a bare `--url` take the same path, and the pod needs no arguments but
  `--config`. A side effect is that a time-based seed is fixed on the client.
- **One Secret, no ConfigMap.** A config can hold credentials in its headers
  (`-H 'Authorization: …'`), and a replay log can too. Credential variables
  are set with `secretKeyRef` and are not mounted as files.
- **The Job is created first, then the Secret with the Job as its owner.** The
  pod can't start without the Secret, so a client that dies in between fires
  no traffic. Deleting the Job, by hand or by its TTL, deletes the Secret.
- **`kubectl` as a subprocess**, or `k3s kubectl`. Whatever access the user has
  works (contexts, exec plugins, proxies), with no Kubernetes client crate.
  `kubectl` runs in its own process group, so Ctrl-C doesn't kill the log
  stream before the partial summary.
- **Ctrl-C and SIGTERM delete the Job.** The image's `STOPSIGNAL` is `SIGINT`,
  so a deleted pod stops as a local run does. The pod shares its process
  namespace so that redliner is not PID 1: the kernel drops signals that PID 1
  has no handler for, and redliner installs its handler only when traffic
  starts. The grace period is `target.timeout` plus 10s, so in-flight requests
  can finish.
- **Only the `redliner` container is read**, because a service mesh may inject
  a sidecar that keeps running.
- **The exit code comes from the pod's status**, not from the log stream, which
  can drop. If it drops, redliner reattaches.
- **A pod that can't start fails the run** on `ImagePullBackOff` and similar, or
  after 5 minutes, and the Job is deleted.
- **No CPU limit.** Throttling would show up as target latency.
- **`keep_raw` is off in the pod.** The raw stream would fill the node's disk
  and then be discarded.
- **`--out` and loopback targets are errors.** Neither can do what was asked.
- **The image is published by the release workflow** from the binaries it has
  already built, for amd64 and arm64, before the GitHub release is created.
