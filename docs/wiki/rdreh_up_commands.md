# rdreh-up Commands

`rdreh-up` is the planned public name for the Laya toolkit, the companion to `rdr`.
These fish functions are the new command names. Each one calls its Laya command, so
the old names keep working and behaviour is unchanged.

| New | Calls |
| :--- | :--- |
| `rdreh-up [all\|proxy\|mcp]` | `laya-up` |
| `rdreh-down [all\|proxy\|mcp]` | `laya-down` |
| `rdreh-rules` | `laya-rules` |
| `rdreh-redact` | `laya-redact` |
| `rdreh-on`, `rdreh-off` | `laya-on`, `laya-off` |
| `rdreh-stats` | `laya-stats` |
| `rdreh-limits` | `laya-limits` |
| `rdreh-mcp` | `laya-mcp-server` |

The files are in `config/fish/functions/`, and `install.sh` links them. Help text and
log output still say Laya.

## Not renamed yet

Crates and binaries, systemd units, `LAYA_*` variables, `laya_*` MCP tools, config
paths and the repo itself. A public release needs those renamed too, and the commands
need replacing with a Rust binary, because most users will not have fish or these
systemd units.
