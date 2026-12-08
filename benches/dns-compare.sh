#!/usr/bin/env bash
# Candidate IPs per domain, Bash way (the exact dig union of resolve_candidates
# in 3044833:toggle-proxy.sh, sequential dig processes) vs `laliga-toggle
# resolve`, RUNS times each, interleaved. Prints per-run counts and whether
# the Rust set is equal, a superset or missing IPs, then every IP that ever
# differed. Needs bash, dig and git (for the old lib/ip-match.sh).
# Usage: bash benches/dns-compare.sh <runs> <domain>...
set -uo pipefail
ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
RUST_BIN="${RUST_BIN:-${ROOT_DIR}/target/release/laliga-toggle}"
RUNS="${1:-10}"
shift
WORK="$(mktemp -d "${TMPDIR:-/tmp}/dns-compare.XXXXXX")"
trap 'rm -rf "$WORK"' EXIT
if [[ -n "${BASH_LIB:-}" ]]; then cp "$BASH_LIB" "${WORK}/ip-match.sh"
else git -C "$ROOT_DIR" show "${BASH_REF:-3044833}:lib/ip-match.sh" > "${WORK}/ip-match.sh" || exit 1; fi
# shellcheck source=/dev/null
source "${WORK}/ip-match.sh"
DNS_RESOLVERS="1.1.1.1 8.8.8.8 9.9.9.9"; ECS_RESOLVER="8.8.8.8"
ES_ECS_SUBNETS="80.58.0.0/16 62.37.0.0/16 90.160.0.0/16 79.116.0.0/16 37.29.0.0/16"
dig_short() { dig +short +time=2 +tries=1 "$@" 2>/dev/null || true; }
bash_way() {
    local domain type r sub ip
    for domain in "$@"; do
        printf '%s' "$domain"
        { for type in A AAAA; do
              dig_short "$domain" "$type"
              for r in $DNS_RESOLVERS; do dig_short "@${r}" "$domain" "$type"; done
              for sub in $ES_ECS_SUBNETS; do dig_short "@${ECS_RESOLVER}" "+subnet=${sub}" "$domain" "$type"; done
          done; } | while IFS= read -r ip; do
              if [[ -n "$ip" ]] && is_cloudflare_ip "$ip"; then echo "$ip"; fi
          done | sort -u | tr '\n' ' ' | sed 's/^/ /; s/ $//'
        echo
    done
}
for i in $(seq 1 "$RUNS"); do
    bash_way "$@" > "${WORK}/b.$i"
    "$RUST_BIN" resolve "$@" | awk '{d=$1; $1=""; $2=""; sub(/^ +/, ""); print d (length($0) ? " " $0 : "")}' > "${WORK}/r.$i"
    line="run $i:"
    while read -r d rest; do
        b=" $rest "; r=" $(awk -v d="$d" '$1 == d {$1 = ""; print}' "${WORK}/r.$i") "
        nb=$(awk '{print NF}' <<< "$b"); nr=$(awk '{print NF}' <<< "$r"); verdict="="
        for ip in $b; do [[ "$r" == *" $ip "* ]] || { verdict="MISSING"; echo "$d $ip" >> "${WORK}/missing"; }; done
        for ip in $r; do [[ "$b" == *" $ip "* ]] || { [[ "$verdict" == "=" ]] && verdict="+"; echo "$d $ip" >> "${WORK}/extra"; }; done
        line="$line $d bash=$nb rust=$nr $verdict;"
    done < "${WORK}/b.$i"
    echo "$line"
done
echo "IPs only in Bash: $(sort "${WORK}/missing" 2>/dev/null | uniq -c | tr '\n' ';')"
echo "IPs only in Rust: $(sort "${WORK}/extra" 2>/dev/null | uniq -c | tr '\n' ';')"
