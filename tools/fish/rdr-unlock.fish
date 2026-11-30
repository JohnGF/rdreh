function rdr-unlock --description "Check the Secret Service vault is serving rdreh credentials and (re)start rdreh-proxy"
    set -l restart_mode 1
    for arg in $argv
        switch $arg
            case --no-restart
                set restart_mode 0
            case -h --help
                echo "Usage: rdr-unlock [--no-restart]"
                echo ""
                echo "Credentials live in KeePassXC (Secret Service), never in RAM or on disk."
                echo "This checks the vault is serving, removes any legacy RAM vault, and"
                echo "restarts rdreh-proxy so it fetches its keys (unless --no-restart)."
                echo "Enroll keys first with: tools/secrets/rdr-secrets-setup"
                return 0
            case '*'
                echo "rdr-unlock: unknown argument: $arg" >&2
                return 2
        end
    end

    set -l here (string replace -r '/[^/]*$' '' (status filename))
    set -l legacy_vault "/run/user/"(id -u)"/credentials/api_keys.env"
    if test -f "$legacy_vault"
        rm -f "$legacy_vault"
        and echo "Removed the old RAM vault $legacy_vault."
    end

    if not "$here/secrets-available"
        echo "Vault is locked or not serving secrets." >&2
        echo "Unlock the KeePassXC database (Secret Service integration enabled), then re-run." >&2
        echo "No keys enrolled yet? Run: tools/secrets/rdr-secrets-setup"
        return 1
    end

    echo "Vault is serving "("$here/secrets-list" --count)" credentials."
    echo "Nothing is exported into this shell. Use 'secrets-run --only NAMES -- <cmd>'."

    if test "$restart_mode" -eq 1
        and type -q systemctl
        for unit rdreh-proxy.service laya-proxy.service
            if systemctl --user is-enabled --quiet $unit
                systemctl --user restart $unit
                and echo "Restarted $unit."
                or echo "$unit restart failed." >&2
                break
            end
        end
    end
end
