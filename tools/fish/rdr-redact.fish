function rdr-redact --description 'Pause, resume or inspect Laya outbound secret redaction'
    set -l base http://127.0.0.1:4000/v1/laya/redact
    switch "$argv[1]"
        case off pause
            set -l body '{}'
            if contains -- --until-on $argv
                set body '{"until_resumed":true}'
            else if string match -qr '^[0-9]+$' -- "$argv[2]"
                set body "{\"minutes\":$argv[2]}"
            end
            curl -fsS -X POST -H 'Content-Type: application/json' -d $body $base/pause; or return 1
            echo
            echo "Redaction paused. Secrets in prompts now reach the provider. Resume: laya-redact on"
        case on resume
            curl -fsS -X POST $base/resume; or return 1
            echo
        case status ''
            curl -fsS $base; or return 1
            echo
        case '*'
            echo "Usage: laya-redact [status]"
            echo "       laya-redact off [MINUTES]     pause outbound redaction (default 15 min)"
            echo "       laya-redact off --until-on    pause until 'laya-redact on'"
            echo "       laya-redact on                resume now"
            echo ""
            echo "The pause is in memory: restarting rdreh-proxy always re-enables redaction."
            echo "Logs and the tier shadow log are scrubbed even while paused."
            return 1
    end
end
