# RDREH

RDREH is a terminal multiplexer for running and tracking coding agents. Its
command is `rdr`.

- [Core multiplexer](core/README.md)
- [Voice companion](core/voice/README.md)
- [Project website](docs/index.html)

From the repository root, build and test with:

```sh
cargo build --release --manifest-path core/Cargo.toml
cargo test --manifest-path core/Cargo.toml
```

The release binary is at `core/target/release/rdr`.

Laya is an optional companion component for gateway and MCP workflows. The
core multiplexer builds and runs independently of Laya.

On machines using the RDREH dotfiles, the gateway runs as the
`rdreh-proxy.service` user unit. The `laya-proxy.service` alias supports
existing Laya commands. Both names refer to the same service on port 4000.
The service runs the binary built in the Laya checkout.

## Secrets (provider API keys)

The gateway never reads keys from disk. Install
[KeePassXC](https://keepassxc.org/download/), enable its Secret Service
integration, enroll your keys with `tools/secrets/rdr-secrets-setup`, and
start the proxy with `tools/fish/rdr-unlock.fish` (`rdr-unlock`). See
[Secrets flow](docs/wiki/rdreh_secrets_flow.md) for the full lifecycle and
the rules agents must follow.

RDREH is dual-licensed under [MIT](core/LICENSE-MIT) and
[Apache 2.0](core/LICENSE-APACHE).
