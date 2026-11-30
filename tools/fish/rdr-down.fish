function rdr-down --description 'Stop Laya services and release their memory'
    if contains -- -h $argv; or contains -- --help $argv; or contains -- help $argv
        echo "Usage: rdr-down [MODE] [--all]"
        echo ""
        echo "Modes:"
        echo "  all           Stop rdr-proxy + rdr-mcp + rdr-serve + rdr-serve-python (default)"
        echo "  proxy         Stop only rdr-proxy"
        echo "  mcp           Stop only rdr-mcp"
        echo ""
        echo "Options:"
        echo "  -h, --help    Show this help message and exit"
        echo "  --all         Also stop rdr-mcp while an agent-swarm session is up"
        echo ""
        echo "Description:"
        echo "  Stops Laya services selectively according to MODE."
        echo "  rdr-mcp is kept running while an agent-swarm tmux session exists,"
        echo "  since the swarm's agents depend on it; pass --all to stop it anyway."
        echo "  Run this from a normal shell: stopping rdr-proxy ends the current"
        echo "  OpenCode session's LLM routing until rdr-up runs again, and stopping"
        echo "  rdr-mcp drops the laya tools of harnesses connected over HTTP."
        return 0
    end

    # Determine mode (all, proxy, mcp), default to all
    set -l mode all
    for arg in $argv
        if test "$arg" = all -o "$arg" = proxy -o "$arg" = mcp
            set mode $arg
            break
        end
    end

    set -l units
    switch $mode
        case all
            set units rdr-proxy rdr-mcp rdr-serve rdr-serve-python
        case proxy
            set units rdr-proxy
        case mcp
            set units rdr-mcp
        case '*'
            echo "  [!] Unknown mode: $mode (expected: all, proxy, mcp)" >&2
            return 1
    end

    set -l swarm_session agent-swarm
    set -q AGENT_SWARM_SESSION; and set swarm_session $AGENT_SWARM_SESSION

    echo "Stopping Laya services (mode: $mode)..."
    if not contains -- --all $argv; and contains -- rdr-mcp $units; and tmux has-session -t $swarm_session 2>/dev/null
        set units (string match -v rdr-mcp $units)
        echo "  [==] rdr-mcp kept: agent-swarm session '$swarm_session' is up (--all to stop)"
    end
    for unit in $units
        if systemctl --user is-active --quiet $unit
            systemctl --user stop $unit
            echo "  [ok] $unit stopped"
        else
            echo "  [--] $unit already inactive"
        end
    end

    if command -v nvidia-smi >/dev/null 2>&1
        set -l used (nvidia-smi --query-gpu=memory.used --format=csv,noheader 2>/dev/null)
        if test -n "$used"
            echo "  GPU used: $used"
        end
    end

    echo "Laya services stopped."
end
