# laya-off: restore direct provider access in this shell and session.
function rdr-off --description "Stop routing shells through rdreh-proxy"
    set -e ANTHROPIC_BASE_URL
    set -e ANTHROPIC_API_KEY
    set -e ANTHROPIC_AUTH_TOKEN
    set -Ue ANTHROPIC_BASE_URL 2>/dev/null
    set -Ue ANTHROPIC_API_KEY 2>/dev/null
    set -Ue ANTHROPIC_AUTH_TOKEN 2>/dev/null
    tmux set-environment -g -u ANTHROPIC_BASE_URL 2>/dev/null
    tmux set-environment -g -u ANTHROPIC_API_KEY 2>/dev/null
    tmux set-environment -g -u ANTHROPIC_AUTH_TOKEN 2>/dev/null
    echo "laya gateway: disabled (shell + tmux)"
end
