#!/bin/sh
# Tests deploy/k3s/pprof.sh against a fake redliner, kubectl and curl.
# Run: make test-pprof
set -eu

script=$(cd "$(dirname "$0")/.." && pwd)/deploy/k3s/pprof.sh
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
trap 'exit 1' INT TERM

fail() {
    echo "FAIL: $*" >&2
    sed 's/^/  | /' "$work/log" >&2 || true
    exit 1
}

mkdir "$work/bin"
# Leaves a report like `redliner kube --out out` does, unless the copy "fails".
cat > "$work/bin/redliner" <<'FAKE'
#!/bin/sh
echo "redliner $*" >> calls
trap 'echo "partial summary"; exit 130' TERM
echo "target=http://svc profile=constant seed=1"
[ -e hang ] && { touch hanging; while :; do sleep 0.1; done; }
echo "attack: warm for 1s (nominal 5 rps)"
echo "attack: steady for 1s (nominal 5 rps)"
sleep 0.3
if [ ! -e nocopy ]; then
    mkdir -p out/new
    ln -sfn new out/latest
fi
exit "$(cat code)"
FAKE
cat > "$work/bin/kubectl" <<'FAKE'
#!/bin/sh
echo "kubectl $*" >> calls
echo "Forwarding from 127.0.0.1:45678 -> 6060"
echo $$ > forward.pid
exec sleep 30
FAKE
cat > "$work/bin/curl" <<'FAKE'
#!/bin/sh
echo "curl $*" >> calls
for url; do :; done
case "$url" in
    */debug/pprof/) [ ! -e unreachable ] ;;
    *) [ ! -e nocapture ] || exit 22
       while [ $# -gt 0 ]; do [ "$1" = -o ] && echo profile > "$2"; shift; done ;;
esac
FAKE
chmod +x "$work"/bin/*

# A clean directory with the given flag files; redliner will exit with $1.
setup() {
    rm -rf "${work:?}/run"
    mkdir "$work/run"
    cd "$work/run"
    echo "$1" > code
    shift
    for f in "$@"; do touch "$f"; done
    : > calls
}

run() {
    rc=0
    PATH="$work/bin:$PATH" sh "$script" "$@" > "$work/log" 2>&1 || rc=$?
}

expect() { [ "$rc" = "$1" ] || fail "$2: exit $rc, want $1"; }

# --- profiles land in the report, and the exit code is redliner's
for code in 0 1; do
    setup "$code"
    run --target deploy/svc --port 6060 --seconds 1 --context pi -- -n load --config my.yaml --out out
    expect "$code" "good run"
    for f in cpu heap; do [ -s "out/latest/pprof/$f.pb.gz" ] || fail "no $f profile"; done
    grep -q '^redliner kube --context pi -n load --config my.yaml --out out$' calls || fail "redliner call: $(cat calls)"
    grep -q '^kubectl --context pi -n load port-forward deploy/svc :6060$' calls || fail "kubectl call: $(cat calls)"
    [ "$(grep -c 'profile?seconds=1$' calls)" = 1 ] || fail "one CPU profile, not one per phase"
    grep -q '^attack: steady' "$work/log" || fail "redliner's output is not passed on"
    if kill -0 "$(cat forward.pid)" 2>/dev/null; then fail "the port-forward is still running"; fi
done

# --- the target's namespace can differ from the load's
setup 0
run --target deploy/svc --port 6060 --target-namespace app -- --namespace=load --out=out
expect 0 "target namespace"
grep -q '^kubectl -n app port-forward' calls || fail "kubectl call: $(cat calls)"

setup 0
run --target deploy/svc --port 6060 -- -nload --out out
grep -q '^kubectl -n load port-forward' calls || fail "kubectl call: $(cat calls)"

# --- pprof can't be reached: no load
setup 0 unreachable
run --target deploy/svc --port 6060 -- --out out
expect 2 "unreachable pprof"
if grep -q '^redliner' calls; then fail "it fired load without pprof"; fi

# --- a failed capture is a warning
setup 1 nocapture
run --target deploy/svc --port 6060 -- --out out
expect 1 "failed capture"
grep -q 'warning: .*cpu' "$work/log" || fail "no warning"

# --- the copy failed: `latest` is an older run, which must stay as it is
setup 2 nocopy
mkdir -p out/old && ln -s old out/latest
run --target deploy/svc --port 6060 -- --out out
expect 2 "failed copy"
[ ! -e out/old/pprof ] || fail "the profiles went to an older run"
[ -s "$(echo out/pprof-*)/cpu.pb.gz" ] || fail "the profiles are lost"

# --- SIGTERM reaches redliner, whose load must not outlive the script
setup 0 hang
PATH="$work/bin:$PATH" sh "$script" --target deploy/svc --port 6060 -- --out out > "$work/log" 2>&1 &
pid=$!
i=0
until [ -e hanging ]; do
    i=$((i + 1))
    [ $i -lt 100 ] || fail "redliner never started"
    sleep 0.1
done
kill -TERM $pid
rc=0
wait $pid || rc=$?
expect 130 "SIGTERM"
grep -q 'partial summary' "$work/log" || fail "no partial summary"

# --- usage errors, before anything runs
for args in \
    "--port 6060 -- --out out" \
    "--target deploy/svc -- --out out" \
    "--target deploy/svc --port 6060 -- --config my.yaml" \
    "--target deploy/svc --port 6060 --seconds x -- --out out" \
    "--target deploy/svc --port 6060 -- --context pi --out out"; do
    setup 0
    # shellcheck disable=SC2086
    run $args
    expect 2 "usage: $args"
    [ ! -s calls ] || fail "$args: ran $(cat calls)"
done

echo "pprof.sh: all tests passed"
