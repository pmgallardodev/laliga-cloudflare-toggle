#!/usr/bin/env bash
# Benchmark Bash vs Rust on the same real check: DRY_RUN against the live
# hayahora feed and real DNS (system resolver, 1.1.1.1, 8.8.8.8, 9.9.9.9 and
# Google ECS) for 8 public Cloudflare-fronted domains. DRY_RUN never calls
# Cloudflare and needs no token. Reports wall time, CPU (user+sys, children
# included) and max RSS from /usr/bin/time, median of RUNS runs each, plus the
# idle RSS and CPU of the Rust loop between checks.
#
# Needs: bash, curl, jq, dig (Bash version), a release build
# (cargo build --release) and network access.
# Usage: bash benches/compare.sh [runs]
set -uo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
RUNS="${1:-5}"
RUST_BIN="${RUST_BIN:-${ROOT_DIR}/target/release/laliga-toggle}"
DOMAINS="${BENCH_DOMAINS:-Z1:cloudflare.com,Z2:discord.com,Z3:medium.com,Z4:canva.com,Z5:npmjs.com,Z6:udemy.com,Z7:coinbase.com,Z8:crunchyroll.com}"
WORK="$(mktemp -d "${TMPDIR:-/tmp}/toggle-bench.XXXXXX")"
trap 'kill "${LOOP_PID:-0}" 2>/dev/null; rm -rf "$WORK"' EXIT

[[ -x "$RUST_BIN" ]] || { echo "No existe $RUST_BIN (cargo build --release)"; exit 1; }
mkdir -p "${WORK}/bash/lib" "${WORK}/rust"
# The Bash version comes from git history (BASH_REF, default 3044833) when it
# is not in the tree any more
if [[ -f "${ROOT_DIR}/toggle-proxy.sh" ]]; then
    cp "${ROOT_DIR}/toggle-proxy.sh" "${WORK}/bash/" && cp "${ROOT_DIR}"/lib/*.sh "${WORK}/bash/lib/"
else
    git -C "$ROOT_DIR" archive "${BASH_REF:-3044833}" toggle-proxy.sh lib | tar -x -C "${WORK}/bash" \
        || BASH_MISSING=1
fi
cp "$RUST_BIN" "${WORK}/rust/laliga-toggle"

# measure <label> <cmd...>: prints "wall user sys maxrss_kib footprint_kib"
# (macOS /usr/bin/time: max RSS covers the largest process of the tree and
# counts resident shared-library pages; peak footprint is the direct child's
# own dirty memory, so it is only meaningful for the single Rust process)
measure() {
    local out
    shift
    /usr/bin/time -l -o "${WORK}/time.out" env -i PATH="$PATH" HOME="$HOME" TZ=UTC DRY_RUN=true \
        DOMAINS="$DOMAINS" "$@" > /dev/null 2>&1
    out="$(cat "${WORK}/time.out")"
    awk '/ real /{w=$1; u=$3; s=$5} /maximum resident set size/{r=$1} /peak memory footprint/{f=$1}
         END{printf "%s %s %s %d %d\n", w, u, s, r/1024, f/1024}' <<< "$out"
}

median() { sort -n | awk '{a[NR]=$1} END{print a[int((NR+1)/2)]}'; }

report() { # report <label> <file>
    local f="$2"
    printf '| %s | %s | %s | %s | %s |\n' "$1" \
        "$(awk '{print $1}' "$f" | median)" \
        "$(awk '{printf "%.2f\n", $2 + $3}' "$f" | median)" \
        "$(awk '{print $4}' "$f" | median)" \
        "$3"
}

: > "${WORK}/bash.txt"
: > "${WORK}/rust.txt"
for i in $(seq 1 "$RUNS"); do
    if [[ -z "${BASH_MISSING:-}" ]]; then
        measure bash "${WORK}/bash/toggle-proxy.sh" >> "${WORK}/bash.txt"
    fi
    measure rust "${WORK}/rust/laliga-toggle" once >> "${WORK}/rust.txt"
done

echo "Real DRY_RUN check, 8 domains, live feed and DNS, median of ${RUNS}:"
echo
echo "| Implementation | Wall (s) | CPU user+sys (s) | Max RSS (KiB) | Peak footprint (KiB) |"
echo "|---|---|---|---|---|"
[[ -s "${WORK}/bash.txt" ]] && report "Bash (toggle-proxy.sh)" "${WORK}/bash.txt" "n/a (many processes)"
report "Rust (laliga-toggle once)" "${WORK}/rust.txt" "$(awk '{print $5}' "${WORK}/rust.txt" | median)"
echo
grep -h 'entrada(s) con bloqueo activo\|IPs candidatas' "${WORK}"/rust/logs/toggle-proxy.log 2>/dev/null | tail -9 | cut -c1-160

# Idle loop: RSS and CPU while sleeping between checks
env -i PATH="$PATH" HOME="$HOME" TZ=UTC DRY_RUN=true DOMAINS="$DOMAINS" CHECK_INTERVAL=600 \
    HEARTBEAT_FILE="${WORK}/heartbeat" "${WORK}/rust/laliga-toggle" run > "${WORK}/loop.log" 2>&1 &
LOOP_PID=$!
for _ in $(seq 1 100); do grep -q 'Hecho' "${WORK}/loop.log" && break; sleep 0.2; done
sleep 2
cpu_before="$(ps -o time= -p "$LOOP_PID" | xargs)"
rss1="$(ps -o rss= -p "$LOOP_PID" | xargs)"
sleep 10
cpu_after="$(ps -o time= -p "$LOOP_PID" | xargs)"
rss2="$(ps -o rss= -p "$LOOP_PID" | xargs)"
foot="$(vmmap --summary "$LOOP_PID" 2>/dev/null | awk -F: '/^Physical footprint:/{gsub(/ /, "", $2); print $2}')"
echo
echo "Rust loop idle after one check: RSS ${rss1} KiB -> ${rss2} KiB over 10 s (footprint ${foot:-n/a}); CPU time ${cpu_before} -> ${cpu_after}"
echo "Binary: $(wc -c < "$RUST_BIN" | xargs) bytes ($(uname -sm))"
