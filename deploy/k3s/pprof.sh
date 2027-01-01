#!/bin/sh
# Runs `redliner kube` and stores Go pprof profiles of the service under test
# next to the run's reports, in <out>/latest/pprof/{cpu,heap}.pb.gz.
#
#   deploy/k3s/pprof.sh --target deploy/my-svc --port 6060 -- \
#     --config my.yaml --out reports
#
# Everything after `--` goes to `redliner kube`; --out is required. The exit
# code is redliner's. An example: copy it and change what it captures. It needs
# redliner, kubectl and curl, and permission to port-forward.
set -eu

usage() {
    cat >&2 <<'USAGE'
usage: pprof.sh --target <pod/NAME|deploy/NAME|svc/NAME> --port <pprof port>
                [--seconds <CPU profile length, default 30>]
                [--target-namespace <default: redliner's --namespace>]
                [--context <kubectl context>] -- <redliner kube flags> --out <dir>
USAGE
}

die() {
    echo "pprof: $*" >&2
    exit 2
}

target='' port='' seconds=30 target_ns='' context=''
while [ $# -gt 0 ]; do
    case "$1" in
        --) break ;;
        -h | --help) usage; exit 0 ;;
        --target | --port | --seconds | --target-namespace | --context)
            [ $# -ge 2 ] || die "$1 needs a value"
            case "$1" in
                --target) target=$2 ;;
                --port) port=$2 ;;
                --seconds) seconds=$2 ;;
                --target-namespace) target_ns=$2 ;;
                --context) context=$2 ;;
            esac
            shift 2 ;;
        *) usage; die "unknown option $1 (redliner's own go after --)" ;;
    esac
done
[ $# -gt 0 ] || { usage; die "no -- before redliner's flags"; }
shift

# What this script has to know of redliner's flags.
out='' run_ns='' prev=''
for arg in "$@"; do
    case "$prev" in
        --out) out=$arg ;;
        -n | --namespace) run_ns=$arg ;;
    esac
    case "$arg" in
        --out=*) out=${arg#*=} ;;
        --namespace=*) run_ns=${arg#*=} ;;
        -n?*) run_ns=${arg#-n} ;;
        --context | --context=*) die "put --context before --, so the port-forward uses it too" ;;
    esac
    prev=$arg
done
[ -n "$target" ] || { usage; die "--target is required"; }
[ -n "$port" ] || { usage; die "--port is required"; }
[ -n "$out" ] || { usage; die "--out is required after --"; }
case "$seconds" in '' | *[!0-9]*) die "--seconds takes a whole number" ;; esac
target_ns=${target_ns:-$run_ns}

work=$(mktemp -d)
forward=''
# shellcheck disable=SC2329 # called by the trap
cleanup() {
    if [ -n "$forward" ]; then kill "$forward" 2>/dev/null || true; fi
    rm -rf "$work"
}
trap cleanup EXIT
trap 'exit 130' INT TERM

# Before the load: a wrong port should cost nothing. kubectl picks a free
# local port and says which.
kubectl ${context:+--context "$context"} ${target_ns:+-n "$target_ns"} \
    port-forward "$target" ":$port" > "$work/forward" 2>&1 &
forward=$!
local_port=''
i=0
while [ -z "$local_port" ]; do
    local_port=$(sed -n 's/^Forwarding from 127\.0\.0\.1:\([0-9]*\) .*/\1/p' "$work/forward")
    [ -n "$local_port" ] && break
    i=$((i + 1))
    if [ $i -gt 150 ] || ! kill -0 "$forward" 2>/dev/null; then
        die "no port-forward to $target: $(cat "$work/forward")"
    fi
    sleep 0.1
done
pprof="http://127.0.0.1:$local_port/debug/pprof"
curl -fsS --max-time 10 -o /dev/null "$pprof/" || die "$target does not serve /debug/pprof/ on port $port"

# fetch <name> <path> <most seconds it may take>
fetch() {
    if curl -fsS --max-time "$3" -o "$work/$1.part" "$pprof/$2"; then
        mv "$work/$1.part" "$work/$1.pb.gz"
    else
        echo "pprof: warning: no $1 profile" >&2
    fi
}

capture() {
    echo "pprof: profiling $target for ${seconds}s" >&2
    fetch cpu "profile?seconds=$seconds" $((seconds + 30))
    fetch heap heap 30
}

# Passes redliner's output on. Its first `attack:` line comes after the warmup.
relay() {
    capturing=''
    while IFS= read -r line; do
        printf '%s\n' "$line"
        case "$capturing$line" in
            attack:*)
                capturing=yes
                capture & ;;
        esac
    done
    wait
}

latest() { readlink "$out/latest" 2>/dev/null || true; }
before=$(latest)

mkfifo "$work/output"
relay < "$work/output" &
relay=$!
redliner kube ${context:+--context "$context"} "$@" > "$work/output" &
run=$!
# A terminal's Ctrl-C reaches redliner too, but it ignores that one until it has
# started up: it is a background job. SIGTERM always works, and after a Ctrl-C it
# changes nothing, where a second Ctrl-C would make it quit without its reports.
interrupted=''
trap 'interrupted=yes; kill -TERM "$run" 2>/dev/null || true' INT TERM
while :; do
    interrupted=''
    rc=0
    wait "$run" || rc=$?
    # A signal ends `wait` early, with redliner still running.
    [ -n "$interrupted" ] || break
done
if [ "$rc" = 130 ]; then
    # The load is over: the rest of the profile would show an idle service.
    # Without its connection, a capture under way ends at once.
    kill "$forward" 2>/dev/null || true
fi
wait "$relay" || true

set -- "$work"/*.pb.gz
if [ -e "$1" ]; then
    # An unchanged `latest` is another run: this one's reports didn't arrive.
    if [ -n "$(latest)" ] && [ "$(latest)" != "$before" ]; then
        dest="$out/latest/pprof"
    else
        dest="$out/pprof-$(date -u +%Y%m%dT%H%M%SZ)"
    fi
    mkdir -p "$dest"
    mv "$@" "$dest/"
    echo "pprof: profiles in $dest" >&2
else
    echo "pprof: warning: no profile was captured" >&2
fi
exit "$rc"
