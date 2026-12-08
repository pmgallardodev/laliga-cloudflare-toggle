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

# Cambios intencionados (odd/tasks/rust-rewrite.md): el caso debe existir en
# las dos y diferir; cualquier otro caso debe ser identico
# lock-dead: un lock.d reciente con un PID que aqui no existe se respeta (puede
# ser de otro contenedor); lock-dead-old: se rompe igual, pero por la edad y no
# por el PID, asi que cambia el motivo del log
# dns-query-rounds: DNS_QUERY_ROUNDS solo existe en Rust (WARN con un valor invalido)
KNOWN_DIFFS=" lock-dead lock-dead-old dns-query-rounds "

status=0
for impl in bash rust; do
    IMPL="$impl" KEEP_RUNS="${OUT_DIR}/${impl}" bash "${ROOT_DIR}/tests/test-integration.sh" "$@" \
        > "${OUT_DIR}/${impl}.out" 2>&1
    rc=$?
    tail -1 "${OUT_DIR}/${impl}.out"
    if [[ "$rc" -ne 0 ]]; then
        echo "FALLA  test-integration.sh con IMPL=${impl} (exit ${rc})"
        grep '^FAIL' "${OUT_DIR}/${impl}.out" | head -20
        status=1
    fi
done

# Mismo inventario de casos en las dos implementaciones
list() { (cd "${OUT_DIR}/$1" 2>/dev/null && ls -1 -- *.log 2>/dev/null) | sort; }
if ! diff <(list bash) <(list rust) > "${OUT_DIR}/inventory.diff"; then
    echo "FALLA  los casos no coinciden (< solo bash, > solo rust):"
    sed 's/^/      /' "${OUT_DIR}/inventory.diff"
    status=1
fi
if [[ "$(list bash | wc -l)" -eq 0 ]]; then
    echo "FALLA  ningun caso registrado"
    status=1
fi

cases=0
differ=0
for f in "${OUT_DIR}"/bash/*.log; do
    [[ -e "$f" ]] || continue
    c="$(basename "$f" .log)"
    [[ -f "${OUT_DIR}/rust/${c}.log" ]] || continue
    cases=$((cases + 1))
    if diff -u "$f" "${OUT_DIR}/rust/${c}.log" > "${OUT_DIR}/${c}.diff"; then
        if [[ "$KNOWN_DIFFS" == *" $c "* ]]; then
            echo "FALLA  ${c}: se esperaba una diferencia intencionada y son identicos"
            status=1
        fi
    elif [[ "$KNOWN_DIFFS" == *" $c "* ]]; then
        echo "DIFF esperada  ${c}"
    else
        differ=$((differ + 1))
        status=1
        echo "DIFF  ${c}"
        head -40 "${OUT_DIR}/${c}.diff" | sed 's/^/      /'
    fi
done
echo
echo "Paridad: $((cases - differ)) de ${cases} casos identicos o con diferencia intencionada"
exit "$status"
