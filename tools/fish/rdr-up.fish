function rdr-up --description 'Start rdr gateway, mcp, and optionally decision server'
    if contains -- -h $argv; or contains -- --help $argv; or contains -- help $argv
        echo "Usage: rdr-up [MODE] [--serve]"
        echo ""
        echo "Modes:"
        echo "  all           Start rdreh-proxy + rdreh-mcp (default)"
        echo "  proxy         Start only rdr-proxy on :4000"
        echo "  mcp           Start only rdreh-mcp on :4100"
        echo ""
        echo "Options:"
        echo "  -h, --help    Show this help message and exit"
        echo "  --serve       Also start rdreh-serve on :8791 (guard/predict)"
        echo "  --no-voice    Skip rdreh-voice on :8765 (started by default)"
        echo ""
        echo "Description:"
        echo "  Starts rdr-proxy on http://127.0.0.1:4000 (rules mode, 0 VRAM)"
        echo "  and/or rdreh-mcp on http://127.0.0.1:4100/mcp according to MODE."
        echo "  The decision server rdreh-serve is started if --serve is given."
        return 0
    end

    set -l start_serve 0
    if contains -- --serve $argv
        set start_serve 1
    end

    # Determine mode (all, proxy, mcp), default to all
    set -l mode all
    for arg in $argv
        if test "$arg" = all -o "$arg" = proxy -o "$arg" = mcp
            set mode $arg
            break
        end
    end

    set -l start_proxy 0
    set -l start_mcp 0
    set -l start_voice 1
    if contains -- --no-voice $argv
        set start_voice 0
    end
    switch $mode
        case all
            set start_proxy 1
            set start_mcp 1
        case proxy
            set start_proxy 1
        case mcp
            set start_mcp 1
        case '*'
            echo "  [!] Unknown mode: $mode (expected: all, proxy, mcp)" >&2
            return 1
    end

    set -l ready 0

    if test $start_proxy -eq 1
        echo "Starting rdr gateway (rdreh-proxy)..."

        # rdreh-proxy's ExecCondition skips the unit while KeePassXC is locked,
        # so unlock it from this terminal (works over SSH) before starting.
        if not secrets-available
            echo "  [?] KeePassXC is locked"
            if not keepassxc-unlock
                echo "  [!] KeePassXC still locked; rdreh-proxy needs its provider keys" >&2
                return 1
            end
        end

        if not systemctl --user is-active --quiet rdreh-proxy
            echo "  [+] Starting rdr-proxy on :4000..."
            systemctl --user start rdreh-proxy
        end

        for i in (seq 1 40)
            if curl -fsS --max-time 1 http://127.0.0.1:4000/health >/dev/null 2>&1
                set ready 1
                break
            end
            sleep 0.25
        end
        if test $ready -eq 0
            echo "  [!] rdreh-proxy did not become healthy on :4000" >&2
            return 1
        end
        set -l tier_info (curl -fsS --max-time 1 http://127.0.0.1:4000/health 2>/dev/null | jq -r '.tier_info // empty' 2>/dev/null)
        if test -n "$tier_info"
            echo "  [ok] Gateway live on :4000 ($tier_info)"
        else
            echo "  [ok] Gateway live on :4000"
        end
    end

    if test $start_mcp -eq 1
        if not systemctl --user is-active --quiet rdreh-mcp
            echo "  [+] Starting rdreh-mcp on :4100..."
            systemctl --user start rdreh-mcp
        end
        set ready 0
        for i in (seq 1 20)
            if curl -fsS --max-time 1 http://127.0.0.1:4100/health >/dev/null 2>&1
                set ready 1
                break
            end
            sleep 0.25
        end
        if test $ready -eq 0
            echo "  [!] rdreh-mcp did not become healthy on :4100" >&2
            return 1
        end
        echo "  [ok] MCP tools live on :4100/mcp"
    end

    if test $start_voice -eq 1
        if not systemctl --user is-active --quiet rdreh-voice
            echo "  [+] Starting rdreh-voice on :8765..."
            systemctl --user start rdreh-voice
        end
        set ready 0
        for i in (seq 1 20)
            if curl -s --max-time 1 -o /dev/null http://127.0.0.1:8765/ 2>/dev/null
                set ready 1
                break
            end
            sleep 0.25
        end
        if test $ready -eq 0
            echo "  [!] rdreh-voice did not come up on :8765" >&2
        else
            echo "  [ok] Voice live on :8765"
        end
    end

    if test $start_serve -eq 1
        if not systemctl --user is-active --quiet rdreh-serve
            echo "  [+] Starting rdreh-serve on :8791 (guard/predict)..."
            systemctl --user start rdreh-serve
        end
        set ready 0
        for i in (seq 1 80)
            if curl -fsS --max-time 1 http://127.0.0.1:8791/health >/dev/null 2>&1
                set ready 1
                break
            end
            sleep 0.25
        end
        if test $ready -eq 0
            echo "  [!] rdreh-serve did not become healthy on :8791" >&2
            return 1
        end
        echo "  [ok] Decision server live on :8791"
    end

    echo "rdr is ready."
end
