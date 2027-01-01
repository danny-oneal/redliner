# Reports out of `redliner kube`, and pprof beside them — Design

**Date:** 2026-12-22
**Status:** Implemented. Reverses one non-goal of
[2026-12-19-redliner-kube-design.md](2026-12-19-redliner-kube-design.md)
("Copying reports out of the pod"). The script for pprof was
later replaced by `redliner-plugin-pprof` and the plugins' `load` event.

## Intent

Keep Go pprof profiles of the service under test with the report of the run
that loaded it, as the old Go harness did, without Redliner knowing about
pprof. Most runs are `redliner kube` runs, whose reports are discarded with
the pod, so the reports have to come back first.

## Goals

- `redliner kube --out DIR` leaves the same report directory a local run would.
- An example script stores a CPU and a heap profile in that directory.

## Non-goals

- A plugin system, hooks, or anything pprof-specific in the binaries.
- Uploading to object storage; unattended runs that outlive the client.
- Profiling every replica. The script profiles one pod.

## Approaches

- **A. `--out` plus a local script (chosen).** No image to maintain; a
  port-forward pins one pod and reaches a pprof port bound to localhost. Needs
  permission to port-forward.
- **B. `--out` plus a custom image** that fetches pprof from inside the pod.
  Works without port-forwarding, but there is an image to publish, and a
  Service may answer from any replica. Still possible later.
- **C. Upload from the pod.** Suits unattended runs; needs a bucket and a way
  to pass its credentials in.

## Part 1: `redliner kube --out DIR`

Without `--out`, nothing changes: same Job, reports discarded.

With it:

- **A helper container, `reports`,** joins the pod: a pinned `busybox` with the
  `/tmp` volume, the same security context, and an explicit non-root user. The
  main image has no `tar`, and nothing can `exec` into a container that has
  exited.
- **An init container with the same image** runs first, so a `busybox` that
  can't be pulled fails the run before any load, not after it.
- **Copying.** When the `redliner` container exits, the client runs
  `kubectl cp` from the helper into `DIR`, refreshes `DIR/latest`, prints the
  local path, and touches a marker file. The helper sees it and exits, so the
  Job finishes and is kept for an hour as today.
- **No orphans.** The helper also exits by itself once no `redliner` process
  has existed for 10 minutes (the pod already shares its process namespace),
  in case the client is gone. A copy still under way then gets up to 2 hours.
- **Ctrl-C** still deletes the Job, which stops the load at once. The helper
  ignores SIGTERM until the marker appears, and the grace period grows by 10
  minutes, so partial reports are copied too. The client asks the helper when
  `redliner` has exited, not the pod's status: while a pod is being deleted, the
  kubelet reports no container's exit until all have exited, so waiting for the
  status would wait for the helper, which waits for the client.
- **A crashed run** (e.g. OOM-killed) gets the same copy, best effort. Its
  original error is still the one reported.
- **A failed copy** exits `2`, like a local run that can't write its reports.
  The summary has been shown by then, and the message includes the
  `kubectl cp` command to retry while the helper is alive.
- **`report.keep_raw` and `report.junit` are honored,** as in a local run.
- **`--out` with `--dry-run` is an error:** nobody would collect the reports.
- Only the flag turns this on. `report.dir` in a config is still ignored, so
  existing configs behave as before.

It needs permission to `exec` into pods, which plain `redliner kube` does not.

## Part 2: `deploy/k3s/pprof.sh`

```bash
deploy/k3s/pprof.sh --target deploy/my-svc --port 6060 --seconds 30 -- \
  --config my.yaml --out reports
```

1. Port-forwards to the target and checks that `/debug/pprof/` answers, so a
   wrong port fails before any load.
2. Runs `redliner kube` with everything after `--`, passing its output through.
3. At the first `attack:` line, which follows the warmup, fetches the CPU
   profile, then a heap profile.
4. After the run, moves them to `DIR/latest/pprof/cpu.pb.gz` and `heap.pb.gz`.
   If the reports didn't arrive, `latest` is an older run, so they go to
   `DIR/pprof-<time>/` instead.
5. Exits with Redliner's code. A failed capture only warns: it doesn't change
   the verdict on the service.

`--target-namespace` covers a service outside the load's namespace. The
profile should be shorter than the measured load, and CPU profiling adds some
overhead, so compare profiled runs with profiled runs.

One change in Redliner supports this: replay runs print an `attack: replay ...`
line too, so every run has the same start signal.

## Testing

- Unit: the Job with and without `--out` (unchanged without), the grace period,
  `keep_raw`/`junit`, and the refused `--dry-run`.
- Integration: the real binary against a fake `kubectl` on `PATH`, covering a
  normal copy, a failed copy, a crashed pod and Ctrl-C.
- Script: shellcheck, and a run against fake `kubectl`, `curl` and `redliner`,
  added to CI beside the other script tests.
- By hand on a real K3s before merging: the helper's lifetime and copying from
  a terminating pod depend on kubelet behavior that a fake can't show.

## Left to the builder

The `busybox` version, helper resource limits, and message wording. Docs to
update: `deploy/k3s/README.md` (its Limits section says `--out` is refused),
`README.md`, and `CHANGELOG.md`.
