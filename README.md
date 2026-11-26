<p align="center">
  <img src="assets/sisyphus.png" alt="Sisyphus mascot" width="220" />
</p>

<h1 align="center">sisyphus</h1>

<p align="center">
  <em>One must imagine Sisyphus syncing.</em><br />
  Mirror synchronization manager, in-place job launcher, and systemd control CLI for SJTUG.
</p>

<p align="center">
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-Apache--2.0-blue.svg" alt="Apache-2.0 License" /></a>
</p>

> Successor to SJTUG's legacy Go [`lug`](https://github.com/sjtug/lug), rewritten in Rust with canonical TOML configuration, native systemd/Quadlet execution, and cgroup observability.

## Architecture

- **`sisyphus serve` / `sisyphus -c <config.toml>`**: Scheduling daemon, split public/admin HTTP API, checkpointing, and Prometheus exporter.
  - Supports `executor.backend = "systemd"` (launching independent template units such as `sisyphus-sync@<instance>.service` over D-Bus so sync jobs survive daemon restarts and deployments) and `executor.backend = "local"` (legacy standalone/Compose mode).
  - Public TCP listeners (`[api.public].listen`) mount **only** `GET /sisyphus/v1/manager/summary` (plus the legacy read-only alias `GET /lug/v1/manager/summary`); all `/sisyphus/v1/admin/*` endpoints live on `[api.admin]` (typically the `0600` Unix socket `/run/sisyphus/sisyphus.sock`).
- **`sisyphus exec -c <config.toml> (--instance <encoded> | <repo>)`**: Thin in-place launcher (`execve`) exporting strictly bounded `SISYPHUS_*` (and backwards-compatible `LUG_*`) env vars from `sync` + `sync.env` (never leaking `serve.*` or `mirrorz.*`) and optional `RLIMIT_AS`.
- **`sisyphus record --runs-dir <dir> --unit %n %i`**: Host-side `ExecStopPost=` hook writing durable completion records (`fsync` file + `rename` + `fsync` directory) so completions are observed even when the scheduler restarts.
- **`sisyphus ctl`**: Operator CLI talking to `/run/sisyphus/sisyphus.sock` (`status`, `start`, `stop`, `restart`, `reload`, `pause`, `resume`, `unit`).
- **`crates/sisyphus-schema` & `crates/sisyphus-schema-python`**: Canonical TOML schema loader (`[defaults.*]` → `[presets.*]` → `[repos.<name>.*]`) with `systemd.time(7)` durations (and `OnCalendar` expressions for `sync.interval`), shared between Rust `sisyphus` and Python generators via PyO3 (`import sisyphus_schema`).

See [`crates/sisyphus-schema/config.example.toml`](crates/sisyphus-schema/config.example.toml) for a sample configuration.

## Backwards Compatibility with Legacy `lug`

- **Public summary endpoint**: `GET /lug/v1/manager/summary` remains mounted as a read-only alias for `GET /sisyphus/v1/manager/summary` so frontends and external consumers continue to work unchanged.
- **Worker environment variables**: `sisyphus exec` and the local runner export both `SISYPHUS_*` and legacy `LUG_*` variables (and strip both inherited prefixes before expansion).
- **Checkpoints & legacy counters**: Existing `checkpoint.json` files from Go/Rust `lug` load directly, and Prometheus continues emitting `success_sync` / `fail_sync` alongside `sisyphus_*` metrics.

## Development

```sh
cargo fmt --all -- --check
cargo clippy --workspace --exclude sisyphus-schema-python --all-targets -- -D warnings
cargo test --workspace --exclude sisyphus-schema-python
```
