#!/usr/bin/env bash
# quota.sh — snapshot of subscription quota/balance for the telemetry workspace.
#
# Pane suggestion (config.toml, [workspaces.N] named "telemetry"):
#   { title = "Quota", cmd = "watch -c -n 300 /path/to/rdreh/tools/quota.sh" }
#
# Sources:
#   - OpenRouter: GET /api/v1/credits (total credits minus usage = remaining).
#     The key is read from $OPENROUTER_API_KEY / $OPENROUTER_MANAGEMENT_KEY,
#     else from the laya vault (~/.config/credentials/api_keys.env). It is
#     never printed.
# Add more providers here as their quota endpoints allow.
set -u
export LC_NUMERIC=C

say() { printf '%s\n' "$*"; }

openrouter_key() {
    local v
    for v in OPENROUTER_API_KEY OPENROUTER_MANAGEMENT_KEY; do
        if [ -n "${!v:-}" ]; then
            printf '%s' "${!v}"
            return 0
        fi
    done
    local vault="$HOME/.config/credentials/api_keys.env" key=""
    if [ -r "$vault" ]; then
        key=$(grep -E '^(OPENROUTER_API_KEY|OPENROUTER_MANAGEMENT_KEY)=' "$vault" 2>/dev/null \
            | head -1 | cut -d= -f2- | tr -d '"'"'"' \r')
    fi
    # laya's own credential store: {"openrouter": {"key": "..."}}
    if [ -z "$key" ] && command -v jq >/dev/null 2>&1; then
        local laya="$HOME/.local/share/laya/credentials.json"
        [ -r "$laya" ] && key=$(jq -r '.openrouter.key // empty' "$laya" 2>/dev/null)
    fi
    printf '%s' "$key"
}

quota_openrouter() {
    local key resp credits usage remaining
    key=$(openrouter_key)
    if [ -z "$key" ]; then
        say "openrouter   no key (set OPENROUTER_API_KEY or laya vault)"
        return 0
    fi
    resp=$(curl -s -m 8 -H "Authorization: Bearer $key" \
        https://openrouter.ai/api/v1/credits 2>/dev/null) || {
        say "openrouter   request failed"; return 0; }
    credits=$(printf '%s' "$resp" | jq -r '.data.total_credits // empty' 2>/dev/null)
    usage=$(printf '%s' "$resp" | jq -r '.data.total_usage // empty' 2>/dev/null)
    if [ -z "$credits" ] || [ -z "$usage" ]; then
        say "openrouter   unexpected response: $(printf '%s' "$resp" | head -c 120)"
        return 0
    fi
    remaining=$(jq -n --argjson c "$credits" --argjson u "$usage" '$c - $u')
    say "openrouter   remaining $$(printf '%.2f' "$remaining") of $$(printf '%.2f' "$credits") used $$(printf '%.2f' "$usage")"
}

say "quota $(date '+%Y-%m-%d %H:%M:%S')"
quota_openrouter
