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

> Successor to SJTUG's legacy Go [`lug`](https://github.com/sjtug/lug), written in Rust with a KDL v2.0.0 schema, composable repository templates, durable systemd/Quadlet execution, and cgroup observability.

## Architecture

- **`sisyphus serve -c <file.kdl> ...`**: Scheduling daemon, split public/admin HTTP API, durable checkpointing, attempt deadline enforcement, and Prometheus exporter.
  - Repeatable `-c` / `--config` layers multiple KDL files cleanly (e.g. Nix-generated `runtime.kdl` + shared `templates.kdl` + host `config.kdl`).
  - `executor systemd` launches independent template units such as `sisyphus-sync@<instance>.service` over D-Bus. Set `scheduler checkpoint="/var/lib/sisyphus/checkpoint.json"` so running jobs survive daemon restarts and deployments. The checkpoint is optional for `executor local`.
  - Public TCP listeners (`api { public listen=... }`) mount **only** `GET /sisyphus/v1/manager/summary` (and the read-only alias `GET /lug/v1/manager/summary`); all `/sisyphus/v1/admin/*` endpoints live on `api { admin ... }` (typically the `0600` Unix socket `/run/sisyphus/sisyphus.sock`).
- **`sisyphus exec -c <file.kdl> ... (--instance <encoded> | <repo>) [--dry-run]`**: Thin in-place launcher (`execve`) executing literal `script` + `args` (no shell word-splitting or `$VAR` expansion), exporting strictly bounded `SISYPHUS_*` env vars from `sync` + `sync.env` (never leaking `serve.*` or `mirrorz.*`), and applying optional `RLIMIT_AS`.
- **`sisyphus record --runs-dir <dir> --unit %n %i`**: Host-side `ExecStopPost=` hook writing durable completion records (`fsync` file + `rename` + `fsync` directory) so completions are recovered even across scheduler restarts.
- **`sisyphus config check | show -c <file.kdl> ...`**: Offline schema validator and resolved-JSON inspector.
- **`sisyphus ctl`**: Operator CLI talking to `/run/sisyphus/sisyphus.sock` (`status`, `start`, `stop`, `restart`, `reload`, `pause`, `resume`, `unit`, with `--timeout` defaulting to `15s`).
- **`sisyphus completions <shell>`**: Generates shell completion scripts (`bash`, `zsh`, `fish`, etc.).
- **`crates/sisyphus-schema` & `crates/sisyphus-schema-python`**: Canonical KDL v2.0.0 schema loader (`defaults` → `template` `extends` chains → `repo` overrides) with `systemd.time(7)` durations and `OnCalendar` expressions, shared between Rust `sisyphus` and Python consumers via PyO3 (`import sisyphus_schema`).
- **`sisyphus-lsp` (`crates/sisyphus-lsp`)**: Lightweight Language Server Protocol server for Sisyphus KDL v2.0.0 catalogs providing live schema diagnostics, inlay hints (defaulted params, inherited timeouts, resolved serve paths/targets, template `extends` inheritance), hover resolved-config previews, cross-file go-to-definition (`(template)` → `templates.kdl`, `extends`, `mirrorz link-to`, `/opt/mirror-workers/...` scripts), context-aware completions, and document symbols.

## Editor Support (`sisyphus-lsp`)

`sisyphus-lsp` auto-discovers `sisyphus/templates.kdl` or sibling `templates.kdl` relative to the open file / workspace root (or explicit `// @templates <path>` header comments, `--templates <path>`, or LSP `initializationOptions.templates`), and reads unsaved `templates.kdl` buffers live.

- **Neovim** (`nvim >= 0.11`):
  ```lua
  vim.lsp.config("sisyphus_lsp", {
    cmd = { "sisyphus-lsp" },
    filetypes = { "kdl" },
    root_markers = { "sisyphus/templates.kdl", "templates.kdl", ".git" },
  })
  vim.lsp.enable("sisyphus_lsp")
  ```
- **Helix** (`~/.config/helix/languages.toml`):
  ```toml
  [language-server.sisyphus-lsp]
  command = "sisyphus-lsp"

  [[language]]
  name = "kdl"
  language-servers = ["sisyphus-lsp"]
  ```
- **Zed / VS Code**: point a generic LSP client extension at `sisyphus-lsp` for `*.kdl` files (with `tree-sitter-kdl` v2 for syntax highlighting).

## KDL v2.0.0 Schema & Composable Templates

Reusable `(sync, serve, mirrorz)` compositions are declared with `template` (supporting single-parent `extends` and declared `param`s with optional defaults) and instantiated with KDL v2's native node type annotation `(<template>)repo "<name>"`:

```kdl
defaults {
    sync max-attempts=5 retry-interval="1min"
}

template "rsync" {
    param "interval"
    param "source"
    sync script="/opt/mirror-workers/bin/rsync" \
         interval="{interval}" source="{source}" path="/srv/mirror/{name}" timeout="6h"
}

template "ftp-rsync" extends="rsync" {
    param "subdir"
    sync path="/srv/mirror/pub/{subdir}" {
        append-args "--delay-updates" "--delete-excluded"
    }
    serve path="/srv/mirror/{name}" no-redir-http=#true
}

(rsync)repo "alpine" interval="4h" source="rsync://rsync.alpinelinux.org/alpine/" {
    sync {
        args "--delete-excluded"
        env ignore_vanish=#true
    }
}
```

Merge & placeholder rules:
- **Order**: `defaults` → root template → child template(s) → `repo` child overrides.
- **Placeholders**: `{name}` is built-in in template strings and `param` defaults (`{{`/`}}` escape literal braces once); `{<param>}` substitutes non-recursively. In `sync.args` and `sync.append-args`, `{source}` and `{path}` always use the final merged sync fields, even when template parameters have the same names.
- **Lists & maps**: `args` replaces inherited `args`; `append-args` appends per layer; `env` merges by key (`key=#null` deletes an inherited key).
- **Retries**: `max-attempts` includes the initial scheduled attempt. Set `retry-interval="0s"` for no backoff. Manual starts and restarts do not retry.
- **Disabling / pausing / hiding**: slashdash `/-` comments out a repo entirely; `sync enabled=#false` pauses scheduling while keeping Caddy serving; `hidden=#true` hides an entry from public summary and MirrorZ.

See [`crates/sisyphus-schema/config.example.kdl`](crates/sisyphus-schema/config.example.kdl) for a complete example and [`BREAKING_CHANGE.md`](BREAKING_CHANGE.md) for the `v0.1.0` migration guide.

## Optional I/O pressure admission control

For hosts where sync jobs compete with serving traffic, set
`SISYPHUS_IO_PRESSURE=/proc/pressure/io` in the daemon environment (not a
worker's `env`). A cgroup v2 `io.pressure` file also works. Use a local PSI
file: the scheduler reads it once per admission pass with pending work and
available slots.

When Linux reports `full avg60` of at least 20%, scheduled jobs and retries
wait if four or more jobs are active. At 40% the threshold drops to two.
The configured concurrency limit still applies. Already running jobs are not
stopped, queued attempts keep their order, and manual triggers and restarts
retain their existing limits and force semantics. Without the variable or a
readable, valid sample, scheduling uses the configured limit alone.

## Runtime Compatibility

- **Public summary endpoint**: `GET /lug/v1/manager/summary` remains mounted as a read-only alias for `GET /sisyphus/v1/manager/summary`.
- **Checkpoints & metrics**: Existing `checkpoint.json` files load directly, and Prometheus continues emitting `success_sync` / `fail_sync` alongside `sisyphus_*` metrics.
- **Worker env sanitization**: Inherited `SISYPHUS_*` and `LUG_*` variables are both stripped before spawning workers; only `SISYPHUS_*` variables are exported (`#true` → `"1"`, `#false` → `"0"`).

## Development

```sh
cargo fmt --all -- --check
cargo clippy --workspace --exclude sisyphus-schema-python --all-targets -- -D warnings
cargo test --workspace --exclude sisyphus-schema-python
nix build .#sisyphus-schema-python
```
