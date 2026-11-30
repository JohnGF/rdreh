# laya-on: point Anthropic-compatible agent CLIs at the local laya gateway
# for THIS shell only. Claude Code (`claude`) is deliberately left alone so it
# can use its subscription OAuth token against api.anthropic.com directly.
function rdr-on --description "Route agent CLIs through rdreh-proxy (this shell)"
    set -gx ANTHROPIC_BASE_URL http://127.0.0.1:4000
    set -gx ANTHROPIC_API_KEY dummy
    # Claude Code ignores ANTHROPIC_BASE_URL when CLAUDE_CODE_OAUTH_TOKEN is set,
    # but exporting our own token here would shadow its stored credentials.
    set -l health (curl -s -m 2 http://127.0.0.1:4000/health 2>/dev/null)
    if string match -q '*"status":"online"*' -- $health
        echo "laya gateway: online (this shell)"
    else
        echo "laya gateway: NOT responding on 127.0.0.1:4000"
        echo "  start it with: systemctl --user restart rdreh-proxy"
    end
end
