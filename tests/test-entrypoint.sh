#!/usr/bin/env bash
# Tests del bucle (entrypoint.sh o `laliga-toggle run`): senales TERM/INT,
# espera a la comprobacion en curso, sleep interrumpible, CHECK_INTERVAL,
# latido y healthcheck.
#   IMPL=rust (por defecto): el binario contra tests/integration/mock_server.py
#   IMPL=bash: entrypoint.sh de la version anterior (en BASH_SRC); ademas de los
#              escenarios con la app real, unos con un toggle-proxy.sh falso
# Uso: bash tests/test-entrypoint.sh
set -uo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
TEST_BASH="${TEST_BASH:-bash}"
IMPL="${IMPL:-rust}"
BASH_SRC="${BASH_SRC:-$ROOT_DIR}"
RUST_BIN="${RUST_BIN:-${ROOT_DIR}/target/release/laliga-toggle}"
STUB_BIN="${ROOT_DIR}/tests/integration/bin"
TMP_ROOT="$(mktemp -d "${TMPDIR:-/tmp}/toggle-ep.XXXXXX")"
TMP_ROOT="$(cd "$TMP_ROOT" && pwd)"
MOCK_PID=""
trap '[[ -n "$MOCK_PID" ]] && kill "$MOCK_PID" 2>/dev/null; rm -rf "$TMP_ROOT"' EXIT

if [[ "$IMPL" == rust ]]; then
    [[ -x "$RUST_BIN" ]] || { echo "No existe $RUST_BIN (cargo build --release)"; exit 1; }
    : > "${TMP_ROOT}/mock_hdata"
    python3 "${ROOT_DIR}/tests/integration/mock_server.py" --ctl "${TMP_ROOT}/mock_hdata" \
        --ports "${TMP_ROOT}/mock.ports" &
    MOCK_PID=$!
    for _ in $(seq 1 100); do [[ -s "${TMP_ROOT}/mock.ports" ]] && break; sleep 0.05; done
    read -r MOCK_HTTP MOCK_DNS < "${TMP_ROOT}/mock.ports"
fi

# Control de trabajos: sin el, un "&" de un bash no interactivo arranca el
# entrypoint con INT ignorado y no se podria probar INT (en Docker es PID 1)
set -m

pass=0
fail=0
check() {
    if [[ "$2" == "$3" ]]; then
        echo "PASS  $1"
        pass=$((pass + 1))
    else
        echo "FAIL  $1"
        echo "      esperado: '$2'"
        echo "      obtenido: '$3'"
        fail=$((fail + 1))
    fi
}

# wait_for <segundos> <condicion>: espera activa corta
wait_for() {
    local limit=$(( $1 * 10 )) i
    for (( i = 0; i < limit; i++ )); do
        eval "$2" && return 0
        sleep 0.1
    done
    return 1
}

# start_entrypoint <caso> <cuerpo del toggle-proxy falso> [VAR=valor]...
start_entrypoint() {
    D="${TMP_ROOT}/$1"
    local body="$2"
    shift 2
    mkdir -p "${D}/app/lib"
    cp "${BASH_SRC}/entrypoint.sh" "${D}/app/"
    cp "${BASH_SRC}"/lib/*.sh "${D}/app/lib/"
    printf '#!/usr/bin/env bash\nD=%q\n%s\n' "$D" "$body" > "${D}/app/toggle-proxy.sh"
    chmod +x "${D}/app/toggle-proxy.sh"
    env HEARTBEAT_FILE="${D}/heartbeat" CHECK_INTERVAL=30 "$@" \
        "$TEST_BASH" "${D}/app/entrypoint.sh" > "${D}/out.log" 2>&1 &
    EP_PID=$!
}

# stop_entrypoint <senal>: envia la senal y mide cuanto tarda en salir
stop_entrypoint() {
    local start end
    start="$(date +%s)"
    kill -"$1" "$EP_PID"
    wait "$EP_PID"
    EP_RC=$?
    end="$(date +%s)"
    EP_SECS=$(( end - start ))
}

# --- App real (las dos implementaciones) -------------------------------------

# start_app <caso> [VAR=valor]...: el bucle con la app de verdad contra los
# stubs (bash) o el mock (rust). Un registro A con proxy y feed sin bloqueos.
start_app() {
    D="${TMP_ROOT}/$1"
    shift
    local h="${D}/data" app="${D}/app" extra=() cmd=()
    mkdir -p "${app}/lib" "${h}/dns"
    printf '[{"id":"r1","name":"example.test","type":"A","content":"203.0.113.20","ttl":1,"proxiable":true,"proxied":true,"meta":{}}]\n' > "${h}/records.json"
    printf '104.21.13.225\n' > "${h}/dns/example.test.A"
    printf '{"data":[]}' > "${h}/feed.json"
    if [[ "$IMPL" == rust ]]; then
        ln -f "$RUST_BIN" "${app}/laliga-toggle" 2>/dev/null || cp "$RUST_BIN" "${app}/laliga-toggle"
        printf '%s\n' "$h" > "${TMP_ROOT}/mock_hdata"
        extra=("TOGGLE_TEST_CF_API_BASE=http://127.0.0.1:${MOCK_HTTP}/cf/client/v4"
            "TOGGLE_TEST_TELEGRAM_API_BASE=http://127.0.0.1:${MOCK_HTTP}/tg"
            "HAYAHORA_API=http://127.0.0.1:${MOCK_HTTP}/hayahora/estado/data.json"
            "TOGGLE_TEST_DNS_SERVER=127.0.0.1:${MOCK_DNS}")
        cmd=("${app}/laliga-toggle" run)
    else
        cp "${BASH_SRC}/entrypoint.sh" "${BASH_SRC}/toggle-proxy.sh" "${app}/"
        cp "${BASH_SRC}"/lib/*.sh "${app}/lib/"
        cmd=("$TEST_BASH" "${app}/entrypoint.sh")
    fi
    env -i PATH="${STUB_BIN}:${PATH}" HOME="${HOME:-/tmp}" TZ=UTC HDATA="$h" \
        HEARTBEAT_FILE="${D}/heartbeat" CHECK_INTERVAL=30 DOMAINS=Z:example.test \
        CLOUDFLARE_API_TOKEN=FAKE TELEGRAM_BOT_TOKEN=FAKE TELEGRAM_CHAT_ID=1 \
        ${extra[@]+"${extra[@]}"} "$@" "${cmd[@]}" > "${D}/out.log" 2>&1 &
    EP_PID=$!
}
app_log() { cat "${D}/app/logs/toggle-proxy.log" 2>/dev/null; }

# Healthcheck del binario (en bash lo hacia el HEALTHCHECK de Docker con sh)
healthy() { # healthy <fichero> <intervalo>
    if [[ "$IMPL" == rust ]]; then
        env -i HEARTBEAT_FILE="$1" CHECK_INTERVAL="$2" "$RUST_BIN" healthcheck
    else
        sh -c "test \$(( \$(date +%s) - \$(stat -f %m \"$1\" 2>/dev/null || stat -c %Y \"$1\") )) -lt \$(( $2 * 3 ))"
    fi
}

# TERM con una peticion en vuelo (el feed tarda 2 s): termina la peticion,
# la comprobacion sale con "Senal recibida", se libera el lock y exit 0
start_app real-term-during-run
echo 2 > "${D}/data/feed_delay"
wait_for 5 '[[ -f "${D}/heartbeat" ]] && grep -q "Comprobando estado" "${D}/out.log"'
sleep 0.3
stop_entrypoint TERM
check "app: TERM en ejecucion: exit 0" "0" "$EP_RC"
check "app: TERM en ejecucion: la peticion en vuelo termina" "yes" "$([[ -f "${D}/data/feed_done" ]] && echo yes || echo no)"
check "app: TERM en ejecucion: la comprobacion sale por la senal" "yes" "$(app_log | grep -q 'WARN\] Senal recibida: saliendo.' && echo yes || echo no)"
check "app: TERM en ejecucion: avisa y espera" "yes" "$(grep -q 'Senal TERM: esperando a que termine la ejecucion en curso...' "${D}/out.log" && grep -q 'Senal TERM: saliendo.' "${D}/out.log" && echo yes || echo no)"
check "app: TERM en ejecucion: sale enseguida (< 5 s)" "yes" "$([[ "$EP_SECS" -lt 5 ]] && echo yes || echo no)"
check "app: TERM en ejecucion: libera el lock" "yes" "$([[ ! -e "${D}/app/state/toggle-proxy.lock.d" ]] && echo yes || echo no)"
check "app: TERM en ejecucion: no toca Cloudflare" "0" "$(cat "${D}/data/calls.log" 2>/dev/null | grep -c '^PATCH' || true)"

# TERM durante el sleep: una comprobacion completa y salida inmediata
start_app real-term-during-sleep
wait_for 10 'app_log | grep -q Hecho'
sleep 0.3
stop_entrypoint TERM
check "app: TERM en el sleep: exit 0 enseguida" "0 yes" "$EP_RC $([[ "$EP_SECS" -lt 5 ]] && echo yes || echo no)"
check "app: TERM en el sleep: sin aviso de espera" "no" "$(grep -q 'esperando' "${D}/out.log" && echo yes || echo no)"
check "app: latido escrito y healthcheck sano" "yes" "$(healthy "${D}/heartbeat" 30 && echo yes || echo no)"
check "app: banner" "yes" "$(grep -q '^ Domains:   example.test $' "${D}/out.log" && grep -q '^ Telegram:  on$' "${D}/out.log" && echo yes || echo no)"

start_app real-int
wait_for 10 'app_log | grep -q Hecho'
sleep 0.3
stop_entrypoint INT
check "app: INT: exit 0 enseguida" "0 yes" "$EP_RC $([[ "$EP_SECS" -lt 5 ]] && echo yes || echo no)"

start_app real-interval-060 CHECK_INTERVAL=060
wait_for 10 'app_log | grep -q Hecho'
stop_entrypoint TERM
check "app: CHECK_INTERVAL=060 son 60 s" "yes" "$(grep -q 'Interval:  60s' "${D}/out.log" && echo yes || echo no)"
start_app real-interval-bad CHECK_INTERVAL=abc
wait_for 10 'app_log | grep -q Hecho'
stop_entrypoint TERM
check "app: CHECK_INTERVAL invalido avisa y usa 300" "yes" "$(grep -q "WARN: CHECK_INTERVAL='abc' no es un numero de segundos (10-86400). Usando 300." "${D}/out.log" && grep -q 'Interval:  300s' "${D}/out.log" && echo yes || echo no)"

# Healthcheck: latido viejo o ausente
touch -t 202001010000 "${TMP_ROOT}/old-heartbeat"
check "healthcheck: latido de hace mas de 3 intervalos" "no" "$(healthy "${TMP_ROOT}/old-heartbeat" 300 && echo yes || echo no)"
check "healthcheck: sin latido" "no" "$(healthy "${TMP_ROOT}/missing-heartbeat" 300 2>/dev/null && echo yes || echo no)"

if [[ "$IMPL" == rust ]]; then
    echo
    echo "Entrypoint (rust $(basename "$RUST_BIN")): $pass ok, $fail fallos"
    [[ "$fail" -eq 0 ]]
    exit
fi

# --- Solo entrypoint.sh: toggle-proxy.sh falso ----------------------------------

# --- TERM durante una ejecucion: se reenvia y se espera al hijo ---
start_entrypoint during-run '
trap "echo term >> \"\$D/child.log\"; sleep 1; echo done >> \"\$D/child.log\"; exit 143" TERM
echo start >> "$D/child.log"
sleep 20 & wait'
wait_for 5 '[[ -f "${D}/child.log" ]]'
stop_entrypoint TERM
check "TERM en ejecucion: exit 0" "0" "$EP_RC"
check "TERM en ejecucion: el hijo recibe TERM" "yes" "$(grep -q term "${D}/child.log" && echo yes || echo no)"
check "TERM en ejecucion: espera a que el hijo termine" "yes" "$(grep -q "done" "${D}/child.log" && echo yes || echo no)"
check "TERM en ejecucion: sale enseguida (< 5 s)" "yes" "$([[ "$EP_SECS" -lt 5 ]] && echo yes || echo no)"
check "latido escrito" "yes" "$([[ -f "${D}/heartbeat" ]] && echo yes || echo no)"

# --- TERM durante el sleep: interrumpible ---
start_entrypoint during-sleep 'echo ran >> "$D/child.log"'
wait_for 5 '[[ -f "${D}/child.log" ]]'
sleep 0.5
stop_entrypoint TERM
check "TERM en el sleep: exit 0" "0" "$EP_RC"
check "TERM en el sleep: no espera CHECK_INTERVAL (< 5 s)" "yes" "$([[ "$EP_SECS" -lt 5 ]] && echo yes || echo no)"

# --- INT tambien ---
start_entrypoint int 'echo ran >> "$D/child.log"'
wait_for 5 '[[ -f "${D}/child.log" ]]'
sleep 0.5
stop_entrypoint INT
check "INT: exit 0 enseguida" "0 yes" "$EP_RC $([[ "$EP_SECS" -lt 5 ]] && echo yes || echo no)"

# --- CHECK_INTERVAL base 10 con limites ---
start_entrypoint interval-060 'echo ran >> "$D/child.log"' CHECK_INTERVAL=060
wait_for 5 '[[ -f "${D}/child.log" ]]'
stop_entrypoint TERM
check "CHECK_INTERVAL=060 son 60 s" "yes" "$(grep -q 'Interval:  60s' "${D}/out.log" && echo yes || echo no)"
start_entrypoint interval-bad 'echo ran >> "$D/child.log"' CHECK_INTERVAL=abc
wait_for 5 '[[ -f "${D}/child.log" ]]'
stop_entrypoint TERM
check "CHECK_INTERVAL invalido usa 300" "yes" "$(grep -q 'Interval:  300s' "${D}/out.log" && echo yes || echo no)"

echo
echo "Entrypoint ($TEST_BASH): $pass ok, $fail fallos"
[[ "$fail" -eq 0 ]]
