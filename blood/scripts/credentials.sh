#!/usr/bin/env bash
# Writes the publisher values of the environment into a header that is not in git:
# TELEGRAM_API_ID and TELEGRAM_API_HASH, and SLACK_CLIENT_ID, SLACK_CLIENT_SECRET, and SLACK_APP_TOKEN.
# A value that is not set stays out, and then the keychain is the only place for it.
set -euo pipefail
cd "$(dirname "$0")/.."

readonly OUT=host/c/credentials.h

# add NAME PATTERN: one line of the header. The pattern keeps quotes and line ends out of the C text.
add() {
    local value=${!1:-}
    [[ -n $value ]] || return 0
    if [[ ! $value =~ ^$2$ ]]; then
        echo "$1 does not have the form $2" >&2
        exit 1
    fi
    printf '#define %s "%s"\n' "$1" "$value" >>"$tmp"
}

umask 077
tmp=$(mktemp)
trap 'rm -f "$tmp"' EXIT
add TELEGRAM_API_ID '[0-9]{1,12}'
add TELEGRAM_API_HASH '[0-9a-f]{32}'
add SLACK_CLIENT_ID '[0-9A-Za-z._-]+'
add SLACK_CLIENT_SECRET '[0-9A-Za-z._-]+'
add SLACK_APP_TOKEN '[0-9A-Za-z._-]+'
if [[ -s $tmp ]]; then
    cat "$tmp" >"$OUT"
    echo "wrote $OUT"
else
    rm -f "$OUT"
    echo "no publisher values in the environment"
fi
