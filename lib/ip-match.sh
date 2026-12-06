#!/usr/bin/env bash
# =============================================================================
# lib/ip-match.sh
# Funciones puras para decidir si una IP bloqueada por hayahora.futbol afecta
# a un dominio. Sin efectos secundarios: las usan toggle-proxy.sh y
# tests/test-ip-match.sh. Compatible con bash 3 (sin arrays asociativos).
# =============================================================================

# Rangos publicados en https://www.cloudflare.com/ips/ (ips-v4 e ips-v6).
# Lista unica: is_cloudflare_ip y los tests la recorren.
CF_IPV4_RANGES="173.245.48.0/20 103.21.244.0/22 103.22.200.0/22 103.31.4.0/22
141.101.64.0/18 108.162.192.0/18 190.93.240.0/20 188.114.96.0/20 197.234.240.0/22
198.41.128.0/17 162.158.0.0/15 104.16.0.0/13 104.24.0.0/14 172.64.0.0/13 131.0.72.0/22"
CF_IPV6_RANGES="2400:cb00::/32 2606:4700::/32 2803:f800::/32 2405:b500::/32
2405:8100::/32 2a06:98c0::/29 2c0f:f248::/32"

# Validar una IPv4 a.b.c.d y dejar su valor entero en _IP4_INT.
# Rechaza octetos > 255 y con ceros a la izquierda. Sin subshells: se llama
# por cada entrada del feed.
ipv4_parse() {
    local o1 o2 o3 o4 o
    [[ "$1" =~ ^([0-9]{1,3})\.([0-9]{1,3})\.([0-9]{1,3})\.([0-9]{1,3})$ ]] || return 1
    o1="${BASH_REMATCH[1]}"
    o2="${BASH_REMATCH[2]}"
    o3="${BASH_REMATCH[3]}"
    o4="${BASH_REMATCH[4]}"
    for o in "$o1" "$o2" "$o3" "$o4"; do
        [[ "$o" == 0 || "$o" != 0* ]] || return 1
        [[ "$o" -le 255 ]] || return 1
    done
    _IP4_INT=$(( (o1 << 24) | (o2 << 16) | (o3 << 8) | o4 ))
}

# Validar una IPv6 y dejar sus 8 grupos (decimal) en el array _IP6.
# Admite "::" una vez, mayusculas y zona (%eth0). Sin IPv4 embebida.
ipv6_parse() {
    local ip="${1%%%*}" head tail n i g
    local h=() t=()
    [[ "$ip" =~ ^[0-9a-fA-F:]+$ ]] || return 1
    if [[ "$ip" == *::* ]]; then
        head="${ip%%::*}"
        tail="${ip#*::}"
        [[ "$tail" != *::* ]] || return 1
    else
        head="$ip"
        tail=""
    fi
    [[ "$head" != :* && "$head" != *: && "$tail" != :* && "$tail" != *: ]] || return 1
    if [[ -n "$head" ]]; then IFS=':' read -ra h <<< "$head"; fi
    if [[ -n "$tail" ]]; then IFS=':' read -ra t <<< "$tail"; fi
    if [[ "$ip" == *::* ]]; then
        n=$(( 8 - ${#h[@]} - ${#t[@]} ))
        [[ "$n" -ge 1 ]] || return 1
    else
        [[ ${#h[@]} -eq 8 ]] || return 1
        n=0
    fi
    _IP6=()
    for g in ${h[@]+"${h[@]}"}; do
        [[ "$g" =~ ^[0-9a-fA-F]{1,4}$ ]] || return 1
        _IP6+=( $((16#$g)) )
    done
    for (( i = 0; i < n; i++ )); do _IP6+=(0); done
    for g in ${t[@]+"${t[@]}"}; do
        [[ "$g" =~ ^[0-9a-fA-F]{1,4}$ ]] || return 1
        _IP6+=( $((16#$g)) )
    done
}

# Comprobar si una IP (v4 o v6) pertenece a los rangos de Cloudflare con
# pertenencia numerica exacta al prefijo. Un nombre (CNAME de dig) no lo es.
is_cloudflare_ip() {
    local ip="$1" range len shift_bits x i bits same
    if [[ "$ip" == *:* ]]; then
        ipv6_parse "$ip" || return 1
        local ipg=("${_IP6[@]}")
        for range in $CF_IPV6_RANGES; do
            len="${range#*/}"
            ipv6_parse "${range%/*}" || continue
            same=1
            for (( i = 0; i < 8; i++ )); do
                bits=$(( len - 16 * i ))
                if [[ "$bits" -le 0 ]]; then break; fi
                if [[ "$bits" -gt 16 ]]; then bits=16; fi
                shift_bits=$(( 16 - bits ))
                if [[ $(( ipg[i] >> shift_bits )) -ne $(( _IP6[i] >> shift_bits )) ]]; then
                    same=0
                    break
                fi
            done
            if [[ "$same" -eq 1 ]]; then return 0; fi
        done
        return 1
    fi

    ipv4_parse "$ip" || return 1
    x="$_IP4_INT"
    for range in $CF_IPV4_RANGES; do
        len="${range#*/}"
        ipv4_parse "${range%/*}" || continue
        shift_bits=$(( 32 - len ))
        if [[ $(( x >> shift_bits )) -eq $(( _IP4_INT >> shift_bits )) ]]; then return 0; fi
    done
    return 1
}

# Prefijo /48 normalizado de una IPv6 (los 3 primeros grupos, sin ceros a la
# izquierda, en minusculas). Expande "::". Ej: 2606:4700:0010::1 -> 2606:4700:10
ipv6_prefix48() {
    ipv6_parse "$1" || return 1
    printf '%x:%x:%x\n' "${_IP6[0]}" "${_IP6[1]}" "${_IP6[2]}"
}

# Clave de bloque vecino en _BLOCK_KEY: /24 para IPv4 (a.b.c), /48 para IPv6.
# Sin subshells: find_blocks la llama por cada entrada del feed.
_set_block_key() {
    if [[ "$1" == *:* ]]; then
        ipv6_parse "$1" || return 1
        printf -v _BLOCK_KEY '%x:%x:%x' "${_IP6[0]}" "${_IP6[1]}" "${_IP6[2]}"
    else
        _BLOCK_KEY="${1%.*}"
    fi
}

# Clave de bloque vecino: /24 para IPv4 (a.b.c), /48 para IPv6
ip_block_key() {
    _set_block_key "$1" || return 1
    printf '%s\n' "$_BLOCK_KEY"
}

# Nombre de la regla de vecindad segun la familia
ip_block_rule() {
    if [[ "$1" == *:* ]]; then echo "same48"; else echo "same24"; fi
}

# Hex en minusculas en _LOWER, sin tr (bash 3 no tiene ${var,,})
_lower_hex() {
    local s="$1"
    s="${s//A/a}"; s="${s//B/b}"; s="${s//C/c}"
    s="${s//D/d}"; s="${s//E/e}"; s="${s//F/f}"
    _LOWER="$s"
}

# Preparar las candidatas una vez por dominio: forma en minusculas y clave de
# bloque (vacia si la candidata no es de Cloudflare y no admite vecindad).
_prepare_candidates() {
    local cand
    _CAND=()
    _CAND_NORM=()
    _CAND_KEY=()
    for cand in "$@"; do
        _CAND+=("$cand")
        _lower_hex "$cand"
        _CAND_NORM+=("$_LOWER")
        if is_cloudflare_ip "$cand" && _set_block_key "$cand"; then
            _CAND_KEY+=("$_BLOCK_KEY")
        else
            _CAND_KEY+=("")
        fi
    done
}

# Nucleo de match_blocked_ip sobre las candidatas ya preparadas. Deja la regla
# en _MATCH_RULE y la candidata en _MATCH_CAND. Sin subshells.
_match_prepared() {
    local blocked="$1" i
    [[ -n "$blocked" ]] || return 1

    _lower_hex "$blocked"
    for (( i = 0; i < ${#_CAND[@]}; i++ )); do
        if [[ "${_CAND_NORM[i]}" == "$_LOWER" ]]; then
            _MATCH_RULE="exact"
            _MATCH_CAND="${_CAND[i]}"
            return 0
        fi
    done

    # Vecindad: solo si la IP bloqueada es de Cloudflare (IP compartida anycast).
    # Primero la clave de bloque (barata) y el rango solo si coincide: casi
    # ninguna entrada del feed comparte bloque con nuestras candidatas.
    _set_block_key "$blocked" || return 1
    for (( i = 0; i < ${#_CAND[@]}; i++ )); do
        # No mezclar familias
        if [[ "${_CAND[i]}" == *:* && "$blocked" != *:* ]] || [[ "${_CAND[i]}" != *:* && "$blocked" == *:* ]]; then
            continue
        fi
        if [[ -n "${_CAND_KEY[i]}" && "${_CAND_KEY[i]}" == "$_BLOCK_KEY" ]]; then
            is_cloudflare_ip "$blocked" || return 1
            if [[ "$blocked" == *:* ]]; then _MATCH_RULE="same48"; else _MATCH_RULE="same24"; fi
            _MATCH_CAND="${_CAND[i]}"
            return 0
        fi
    done
    return 1
}

# Comparar una IP bloqueada contra el conjunto de IPs candidatas de un dominio.
#   match_blocked_ip <ip_bloqueada> <candidata>...
# Imprime "<regla> <candidata>" y devuelve 0 si hay coincidencia:
#   exact   -> la IP bloqueada esta en el conjunto
#   same24  -> misma /24 IPv4 que una candidata y dentro de Cloudflare
#   same48  -> misma /48 IPv6 que una candidata y dentro de Cloudflare
# Devuelve 1 si no hay coincidencia. Exact tiene prioridad sobre vecindad.
match_blocked_ip() {
    local blocked="$1"
    shift
    _prepare_candidates "$@"
    _match_prepared "$blocked" || return 1
    echo "$_MATCH_RULE $_MATCH_CAND"
}

# Escapar texto para mensajes de Telegram con parse_mode=HTML.
# Todo valor externo (feed de hayahora, nombres de dominio y registros) pasa
# por aqui antes de componer el mensaje. & primero para no re-escapar.
# sed y no ${var//&/...}: en bash >= 5.2 "&" en el reemplazo es el match.
html_escape() {
    printf '%s' "$1" | sed -e 's/&/\&amp;/g' -e 's/</\&lt;/g' -e 's/>/\&gt;/g'
}

# Cuerpo JSON para sendMessage de Telegram. jq codifica el texto, asi que
# "&", "=" o saltos de linea no pueden inyectar campos. El HTML del texto
# debe venir ya escapado con html_escape.
telegram_payload() {
    jq -nc --arg chat_id "$1" --arg text "$2" \
        '{chat_id: $chat_id, text: $text, parse_mode: "HTML"}'
}

# Recortar texto a un maximo de caracteres (no bytes) para Telegram.
#   truncate_text <texto> <max_caracteres>
# Si no cabe, corta y anade "\n… (truncado)" sin pasarse del maximo.
# jq cuenta y corta por caracteres Unicode, asi que no parte emojis ni
# flechas aunque el locale del contenedor sea C. Recortar el texto en crudo,
# antes de html_escape: asi nunca se corta una entidad (&amp;) por la mitad.
truncate_text() {
    jq -nj --arg s "$1" --argjson max "$2" --arg suffix $'\n… (truncado)' '
        if ($s | length) <= $max then $s
        elif ($suffix | length) >= $max then $s[0:$max]
        else $s[0:($max - ($suffix | length))] + $suffix
        end'
}

# Resumir las coincidencias de un dominio para el motivo de la alerta.
#   summarize_matches <max> < lineas "isp<TAB>ip<TAB>regla<TAB>candidata"
# Imprime "N coincidencias: ISP ip (regla), ... +M mas" con como mucho <max>
# coincidencias detalladas. Sin coincidencias no imprime nada.
summarize_matches() {
    local max="$1" total=0 shown="" isp ip rule _cand
    while IFS=$'\t' read -r isp ip rule _cand; do
        [[ -n "$ip" ]] || continue
        total=$((total + 1))
        if [[ "$total" -le "$max" ]]; then
            [[ -n "$shown" ]] && shown="${shown}, "
            shown="${shown}${isp} ${ip} (${rule})"
        fi
    done
    [[ "$total" -gt 0 ]] || return 0

    local out="${total} coincidencias:"
    [[ "$total" -eq 1 ]] && out="1 coincidencia:"
    [[ -n "$shown" ]] && out="${out} ${shown}"
    [[ "$total" -gt "$max" ]] && out="${out} +$((total - max)) mas"
    printf '%s\n' "$out"
}

# Histeresis: decidir si ya toca rehabilitar un dominio que esta libre.
#   restore_due <libre_desde_epoch_o_vacio> <ahora_epoch> <min_segundos>
# Devuelve 0 si lleva libre al menos <min_segundos> (o si min es 0).
# Sin marca valida devuelve 1: el dominio acaba de quedar libre.
restore_due() {
    local clear_since="$1" now="$2" min_seconds="$3"
    [[ "$min_seconds" -le 0 ]] && return 0
    [[ "$clear_since" =~ ^[0-9]+$ ]] || return 1
    [[ $((now - clear_since)) -ge "$min_seconds" ]]
}

# Entero sin signo en base 10 con limites (env y epochs guardados).
#   parse_uint <valor> <min> <max>
# Imprime el valor normalizado (sin ceros a la izquierda) o devuelve 1.
# "08" es 8: bash lo trataria como octal invalido en $(( )).
parse_uint() {
    local v="$1" min="$2" max="$3"
    [[ "$v" =~ ^[0-9]+$ ]] || return 1
    v="${v#"${v%%[!0]*}"}"
    [[ -n "$v" ]] || v=0
    [[ ${#v} -le 15 ]] || return 1
    [[ "$v" -ge "$min" && "$v" -le "$max" ]] || return 1
    printf '%s\n' "$v"
}

# Fecha ISO 8601 a epoch, sin depender de date (GNU, BusyBox y BSD difieren).
#   iso_to_epoch 2026-11-07T12:00:00Z  -> 1794052800
# Admite fraccion de segundo y zona Z, +HH:MM o +HHMM; sin zona se toma UTC.
iso_to_epoch() {
    local re='^([0-9]{4})-([0-9]{2})-([0-9]{2})[T ]([0-9]{2}):([0-9]{2}):([0-9]{2})(\.[0-9]+)?(Z|[+-][0-9]{2}:?[0-9]{2})?$'
    [[ "$1" =~ $re ]] || return 1
    local y=$((10#${BASH_REMATCH[1]})) m=$((10#${BASH_REMATCH[2]})) d=$((10#${BASH_REMATCH[3]}))
    local hh=$((10#${BASH_REMATCH[4]})) mi=$((10#${BASH_REMATCH[5]})) ss=$((10#${BASH_REMATCH[6]}))
    local zone="${BASH_REMATCH[8]}" offset=0 sign oh om
    [[ "$m" -ge 1 && "$m" -le 12 && "$d" -ge 1 && "$d" -le 31 ]] || return 1
    [[ "$hh" -le 23 && "$mi" -le 59 && "$ss" -le 60 ]] || return 1
    if [[ -n "$zone" && "$zone" != Z ]]; then
        sign="${zone:0:1}"
        zone="${zone:1}"
        zone="${zone/:/}"
        oh=$((10#${zone:0:2}))
        om=$((10#${zone:2:2}))
        offset=$(( oh * 3600 + om * 60 ))
        [[ "$sign" == "-" ]] && offset=$(( -offset ))
    fi
    # Dias desde 1970-01-01 (algoritmo days_from_civil de H. Hinnant)
    local yy=$y era yoe doy doe mp
    [[ "$m" -le 2 ]] && yy=$((y - 1))
    era=$(( yy / 400 ))
    yoe=$(( yy - era * 400 ))
    if [[ "$m" -gt 2 ]]; then mp=$((m - 3)); else mp=$((m + 9)); fi
    doy=$(( (153 * mp + 2) / 5 + d - 1 ))
    doe=$(( yoe * 365 + yoe / 4 - yoe / 100 + doy ))
    printf '%s\n' $(( (era * 146097 + doe - 719468) * 86400 + hh * 3600 + mi * 60 + ss - offset ))
}

# Epoch de un disabled_at guardado: numerico (actual) o ISO 8601 (legacy).
# Devuelve 1 si no se puede interpretar.
epoch_of() {
    if [[ "$1" =~ ^[0-9]+$ ]]; then
        parse_uint "$1" 0 9999999999
    else
        iso_to_epoch "$1"
    fi
}

# Nombre DNS canonico para comparar: minusculas, sin espacios ni punto final.
canon_name() {
    local n
    n="$(printf '%s' "$1" | tr 'A-Z' 'a-z')"
    n="${n#"${n%%[![:space:]]*}"}"
    n="${n%"${n##*[![:space:]]}"}"
    while [[ "$n" == *. ]]; do n="${n%.}"; done
    printf '%s\n' "$n"
}

# Lo mismo en jq, para anteponer a los filtros que comparan nombres
# shellcheck disable=SC2034  # la usa toggle-proxy.sh
CANON_JQ='def canon: ascii_downcase | gsub("^\\s+|\\s+$"; "") | sub("\\.+$"; "");'

# Filtro jq: entradas de hayahora con bloqueo activo, como "ip<TAB>isp"
# shellcheck disable=SC2034  # la usan toggle-proxy.sh y los tests
HAYAHORA_ACTIVE_JQ='.data[]
    | select((.stateChanges | length) > 0)
    | select(.stateChanges[-1].state == true)
    | "\(.ip)\t\(.isp)"'

# Validar la forma del feed de hayahora (lee stdin). Devuelve 0 solo si es
# exactamente un objeto JSON con .data array de objetos con ip/isp string,
# description string o null y stateChanges array de objetos. Cualquier otra
# cosa (cuerpo vacio, {"error":..}, data null...) es "feed no disponible".
feed_is_valid() {
    jq -se '
        length == 1
        and (.[0] | type == "object"
            and (.data | type) == "array"
            and all(.data[];
                type == "object"
                and (.ip | type) == "string"
                and (.isp | type) == "string"
                and ((.description | type) as $t | $t == "string" or $t == "null")
                and (.stateChanges | type) == "array"
                and all(.stateChanges[]; type == "object")))
    ' >/dev/null 2>&1
}

# Buscar bloqueos activos que afectan a un conjunto de candidatas.
#   find_blocks <candidatas_separadas_por_salto_de_linea>
# Lee de stdin lineas "ip<TAB>isp" (salida de HAYAHORA_ACTIVE_JQ) e imprime
# una linea "isp<TAB>ip_bloqueada<TAB>regla<TAB>candidata" por coincidencia.
find_blocks() {
    local candidates_str="$1"
    local cands=() c
    while IFS= read -r c; do
        [[ -n "$c" ]] && cands+=("$c")
    done <<< "$candidates_str"
    [[ ${#cands[@]} -gt 0 ]] || return 0

    # Candidatas preparadas una vez y sin subshells por entrada: en un partido
    # el feed trae miles de bloqueos activos
    _prepare_candidates "${cands[@]}"
    local ip isp
    while IFS=$'\t' read -r ip isp; do
        [[ -n "$ip" ]] || continue
        if _match_prepared "$ip"; then
            printf '%s\t%s\t%s\t%s\n' "$isp" "$ip" "$_MATCH_RULE" "$_MATCH_CAND"
        fi
    done
    return 0
}
