#!/usr/bin/env fish
function rdr-rules --description "Toggle or inspect agent rules bias and telemetry (add --restart to restart opencode serve)"
    set -l rules_file "$HOME/dotfiles/config/agents/specialist-team/rules/AGENTS.md"
    set -l disabled_file "$HOME/dotfiles/config/agents/specialist-team/rules/AGENTS.md.disabled"
    set -l telemetry_file "$HOME/dotfiles/config/agents/specialist-team/rules/telemetry.jsonl"

    set -l restart 0
    if contains -- --restart $argv
        set restart 1
        set argv (string match -v -- --restart $argv)
    end

    switch "$argv[1]"
        case off disable hide
            if test -f "$rules_file"
                mv "$rules_file" "$disabled_file"
                echo "Agent rules hidden (moved AGENTS.md -> AGENTS.md.disabled)"
                echo '{"timestamp":"'(date -Iseconds)'","action":"disable"}' >> "$telemetry_file"
            else
                echo "Agent rules are already hidden."
            end
        case on enable show
            if test -f "$disabled_file"
                mv "$disabled_file" "$rules_file"
                echo "Agent rules enabled (restored AGENTS.md)"
                echo '{"timestamp":"'(date -Iseconds)'","action":"enable"}' >> "$telemetry_file"
            else
                echo "Agent rules are already active."
            end
        case status check
            if test -f "$rules_file"
                echo "Agent rules status: ACTIVE"
            else if test -f "$disabled_file"
                echo "Agent rules status: HIDDEN (disabled)"
            else
                echo "Agent rules status: NOT FOUND"
            end
            if test -f "$telemetry_file"
                echo ""
                echo "Recent telemetry log entries:"
                tail -n 5 "$telemetry_file"
            end
        case telemetry stats
            if test -f "$telemetry_file"
                echo "=== Laya Rules Telemetry ==="
                cat "$telemetry_file"
            else
                echo "No telemetry data recorded yet."
            end
        case '*'
            echo "Usage: laya-rules [on|off|status|telemetry] [--restart]"
    end

    if test $restart -eq 1; and contains -- $argv[1] on enable show off disable hide
        echo "Restarting opencode serve (open sessions will be dropped)..."
        pkill -TERM -f 'opencode serve --service'
        sleep 1
        setsid nohup $HOME/.opencode/bin/opencode serve --service >/dev/null 2>&1 &
        disown
        echo "opencode serve restarted"
    end
end
