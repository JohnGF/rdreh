# Incident fixtures

Real failures from the proxy journal, replayed by `tests/test_incidents.rs`
(`cargo test -p rdr-gateway --test test_incidents`). Each file is one case;
add one whenever an incident teaches the router something.

- `kind: "backend_error"` — `status` + raw `body` from a
  `Backend [..] error NNN ..:` log line; `expect` is the `CooldownClass::name()`
  the classifier must return (`disabled-key`, `upstream-auth`,
  `retryable-rate-limit`, `terminal-billing`, `misconfigured-model`,
  `transient`, `none`).
- `kind: "stream"` — SSE `chunks` an upstream sent; with `hold_open` the
  upstream never closes afterwards. `expect` is `completed` (the turn reaches
  the response cache when the client hangs up) or `aborted` (it must not).

Finding bodies: `journalctl --user -u rdr-proxy --since -3h --output=cat | grep -A40 '] error 4'`
(Google bodies span several lines). Strip account identifiers such as
OpenRouter's `user_id` before committing.
