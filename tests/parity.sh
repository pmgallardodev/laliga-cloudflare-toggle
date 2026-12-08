#!/usr/bin/env bash
# Paridad Bash vs Rust: ejecuta todos los escenarios de test-integration.sh con
# las dos implementaciones y compara, caso a caso y ejecucion a ejecucion, la
# salida y el log (sin la hora), las llamadas a Cloudflare/feed/Telegram, los
# textos de Telegram, los ficheros de state y los registros DNS resultantes.
# Uso: cargo build --release && bash tests/parity.sh
set -uo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
OUT_DIR="$(mktemp -d "${TMPDIR:-/tmp}/toggle-parity.XXXXXX")"
trap 'rm -rf "$OUT_DIR"' EXIT

IMPL=bash KEEP_RUNS="${OUT_DIR}/bash" bash "${ROOT_DIR}/tests/test-integration.sh" "$@" | tail -1
IMPL=rust KEEP_RUNS="${OUT_DIR}/rust" bash "${ROOT_DIR}/tests/test-integration.sh" "$@" | tail -1

cases=0
differ=0
for f in "${OUT_DIR}"/bash/*.log; do
    c="$(basename "$f" .log)"
    cases=$((cases + 1))
    if ! diff -u "$f" "${OUT_DIR}/rust/${c}.log" > "${OUT_DIR}/${c}.diff"; then
        differ=$((differ + 1))
        echo "DIFF  ${c}"
        head -40 "${OUT_DIR}/${c}.diff" | sed 's/^/      /'
    fi
done
echo
echo "Paridad: $((cases - differ)) de ${cases} casos identicos"
[[ "$differ" -eq 0 ]]
