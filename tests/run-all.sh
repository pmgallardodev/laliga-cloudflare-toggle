#!/usr/bin/env bash
# Ejecuta todos los tests: formato, clippy y unitarios de Rust, los escenarios
# de integracion y del bucle contra el binario, y la paridad con la version
# Bash anterior (sacada del historial de git). Uso: bash tests/run-all.sh
set -uo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT_DIR" || exit 1
LOG="$(mktemp "${TMPDIR:-/tmp}/run-all.XXXXXX")"
trap 'rm -f "$LOG"' EXIT

failed=()
step() { # step <nombre> <orden...>
    local name="$1"
    shift
    echo "=== ${name} ==="
    if "$@" > "$LOG" 2>&1; then
        tail -1 "$LOG"
    else
        grep -E '^(FAIL|DIFF|error|  )' "$LOG" | head -40
        tail -3 "$LOG"
        failed+=("$name")
    fi
}

step "cargo fmt --check" cargo fmt --check
step "cargo clippy" cargo clippy --all-targets -- -D warnings
step "cargo test" cargo test
step "cargo build --release" cargo build --release
step "test-integration.sh" bash tests/test-integration.sh
step "test-entrypoint.sh" bash tests/test-entrypoint.sh
step "parity.sh" bash tests/parity.sh

echo
if [[ ${#failed[@]} -gt 0 ]]; then
    echo "FALLAN: ${failed[*]}"
    exit 1
fi
echo "Todos los tests pasan"
