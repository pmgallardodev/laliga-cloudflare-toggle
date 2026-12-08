#!/usr/bin/env bash
# Paridad Bash vs Rust: ejecuta todos los escenarios de test-integration.sh con
# las dos implementaciones y compara, caso a caso y ejecucion a ejecucion, la
# salida y el log (sin la hora), las llamadas a Cloudflare/feed/Telegram, los
# textos de Telegram, los ficheros de state y los registros DNS resultantes.
# La version Bash se saca del historial (BASH_REF, por defecto 3044833, el
# ultimo commit de main con toggle-proxy.sh) si no esta en el arbol.
# Uso: cargo build --release && bash tests/parity.sh [patron]
set -uo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
OUT_DIR="$(mktemp -d "${TMPDIR:-/tmp}/toggle-parity.XXXXXX")"
trap 'rm -rf "$OUT_DIR"' EXIT

BASH_SRC="${BASH_SRC:-$ROOT_DIR}"
if [[ ! -f "${BASH_SRC}/toggle-proxy.sh" ]]; then
    BASH_SRC="${OUT_DIR}/bash-src"
    mkdir -p "$BASH_SRC"
    git -C "$ROOT_DIR" archive "${BASH_REF:-3044833}" toggle-proxy.sh entrypoint.sh lib \
        | tar -x -C "$BASH_SRC" || { echo "No se pudo extraer la version Bash"; exit 1; }
fi
export BASH_SRC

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
