# Breaking Changes

## v0.1.0

This release replaces the legacy TOML schema with a strict **KDL v2.0.0** configuration format (`kdl` v6), introduces composable `(template)repo` templates with single-parent `extends` and repeatable `-c` layered configs, removes shell tokenization from `sisyphus exec`, stops exporting legacy `LUG_*` env vars, and strengthens durable execution semantics.

### 1. KDL v2.0.0 Configuration Schema & Layered `-c` Files

- TOML configuration files are no longer parsed. All runtime, template, and repository configs use strict KDL v2.0.0 (`#true`, `#false`, `#null`, `//` and `/-` comments, `#"..."#` raw strings, `kebab-case` properties except verbatim `snake_case` under `sync { env ... }`).
- `[presets.sync.*]` / `[presets.serve.*]` are replaced by unified `template "<name>" [extends="<parent>"] { param ...; sync ...; serve ...; mirrorz ... }` instantiated via KDL node type annotations: `(<template>)repo "<name>" [param=val ...]`.
- `-c` / `--config` is repeatable (`sisyphus serve -c runtime.kdl -c templates.kdl -c config.kdl`). Duplicate `template` or `repo` names across files fail validation.
- Python bindings (`sisyphus_schema`) now parse KDL v2.0.0 and add `load_configs(paths)` alongside `load_config(path)` and `loads_config(text)`.

### 2. Execution & Env Var Changes

- `sync.type = "shell_script"` is now `command` (implicit whenever `sync` is not `sync external`); `sync.script` is a literal executable path with explicit `args` / `append-args` arrays (no `shlex` splitting or `$VAR` expansion).
- `sync.retry` is renamed to `sync.max-attempts` (`>= 1`); `sync.timeout` is now a first-class manager-enforced attempt deadline (persisted across scheduler restarts).
- `sisyphus exec` and the local runner export **`SISYPHUS_*` only** (inherited `LUG_*` vars are still stripped, but `LUG_*` is no longer exported). Boolean `env` entries serialize `#true` → `"1"` and `#false` → `"0"`.
- Top-level `disabled = true` is removed: use `/-` slashdash to comment out a repo completely, `sync enabled=#false` to pause syncing while keeping serving, or `hidden=#true` to hide an entry from public summary and MirrorZ.
- `mirrorz` gains `publish=#false` and `upstream="..."` alongside `link-to` and `url`.

### 3. CLI & Durable Execution

- Bare `sisyphus` now prints help instead of failing on a missing `-c`; use explicit `sisyphus serve -c ...`.
- Added `sisyphus config check|show`, `sisyphus exec --dry-run`, `sisyphus ctl --timeout` (default `15s`), and `sisyphus completions <shell>`.
- The systemd backend requires `scheduler.checkpoint` (or `serve --checkpoint`), even when `executor.runs-dir` is explicit. Completion records are removed only after a successful checkpoint write.
- Systemd start and stop requests return on job acceptance, not completion. A restart can report `queued` until the old invocation exits. Attempt deadlines and draining jobs survive scheduler restarts, D-Bus subscriptions reconnect, and removed workers' metrics are pruned after draining.

---

## v0.0.3

This release switches all duration/schedule fields to `systemd.time(7)` syntax, reorganizes the TOML configuration layout and daemon CLI flags for clarity, and moves `config.example.toml` into `crates/sisyphus-schema/`.

---

### 1. `systemd.time(7)` Durations & Calendar Schedules

All duration fields now parse [`systemd.time(7)`](https://www.freedesktop.org/software/systemd/man/latest/systemd.time.html) time spans (for example `"10s"`, `"1min 30s"`, `"6h"`, `"1d"`, `"1h 30min"`, or a unitless seconds string such as `"3600"`).

- **Bare TOML integers are rejected.** Values like `interval = 3600`, `retry_interval = 60`, or `record_missing_grace = 30` now fail schema validation.
- Affected fields:
  - `scheduler.poll_interval` (formerly top-level `interval`; default `"10s"`, must be `> 0`)
  - `executor.systemd.record_missing_grace` (default `"30s"`)
  - `sync.retry_interval` (default `"1min"`, `"0s"` disables retry delay)
  - `sync.interval` (default `"1d"`, must be `> 0` for spans)
- **`sync.interval` also accepts `systemd.time(7)` calendar expressions** (`OnCalendar`), such as `"daily"`, `"hourly"`, `"weekly"`, `"*-*-* 04:00:00"`, `"Mon..Fri *-*-* 02:30:00 UTC"`, or expressions with IANA timezones (e.g., `"*-*-* 03:00:00 Asia/Shanghai"`).
- **Resolved schema output (`sisyphus-schema` Rust/JSON/Python):** Duration and interval fields now serialize as canonical normalized strings (e.g., `"10s"`, `"6h"`, `"*-*-* 04:00:00 UTC"`) instead of integer seconds.
- **Metrics:** `sisyphus_worker_interval_seconds` reports `0` for workers scheduled with calendar expressions.

---

### 2. Scheduler Settings Moved Under `[scheduler]`

Top-level scheduler keys were moved into a dedicated `[scheduler]` table and are no longer accepted at the root:

| v0.0.2 | v0.0.3 | Default |
| --- | --- | --- |
| `interval` | `[scheduler].poll_interval` | `"10s"` |
| `concurrent_limit` | `[scheduler].concurrent_limit` | `5` |
| `checkpoint` | `[scheduler].checkpoint` | `"/data/checkpoint.json"` |

---

### 3. Listener Configuration Split into `[metrics]`, `[api.public]`, and `[api.admin]`

Top-level `exporter_address` / `exporter_addresses` and the `[json_api]` table (`address`, `addresses`, `unix_socket`, `admin_address`, `public_only_tcp`) have been removed and replaced by explicit, single-purpose listener tables:

| v0.0.2 | v0.0.3 | Notes |
| --- | --- | --- |
| `exporter_address` / `exporter_addresses` | `[metrics].listen` | String or list of strings; default `[":8080"]`; `[]` disables |
| `[json_api].address` / `[json_api].addresses` (with `public_only_tcp = true`) | `[api.public].listen` | Read-only (`/sisyphus/v1/manager/summary` + `/lug/v1/manager/summary`); string or list of strings |
| `[json_api].unix_socket` | `[api.admin].unix_socket` | Admin `0600` Unix socket (admin + summary routes) |
| `[json_api].admin_address` (or `[json_api].address` with `public_only_tcp = false`) | `[api.admin].listen` | Optional TCP admin listener (admin + summary routes); string or list of strings |
| `[json_api].public_only_tcp` | *(removed)* | Public and admin listeners are always configured explicitly |

**Defaulting rule:** `[api.public].listen` defaults to `[":7001"]` only when none of `api.public.listen`, `api.admin.listen`, or `api.admin.unix_socket` is set (in TOML or via CLI overrides). Setting `listen = []` explicitly disables that TCP listener.

---

### 4. Repositories Changed from `[[repos]]` to `[repos.<name>]`

Repository declarations in TOML are now keyed by repository name under `[repos.<name>]` instead of an array of tables with a `name` field:

- Quote names containing `/` or `.`, e.g., `[repos."fedora/linux".sync]` or `[repos."crates.io".sync]`.
- Specifying `name = "..."` inside `[repos.<name>]` or using `[[repos]]` is rejected.
- Declaration order from the TOML file is preserved (via `IndexMap`).
- **Resolved schema shape:** `Config.repos` (and `sisyphus_schema.load_config(...)["repos"]` in Python) remains an ordered list of resolved repo objects with each item's `"name"` field populated.

---

### 5. Removed Unused `[executor.systemd].metrics_poll_interval`

`[executor.systemd].metrics_poll_interval` was unused and has been removed. Specifying it in TOML is now rejected as an unknown field.

---

### 6. Strict String-Only `log_level`

Legacy numeric `log_level` values (`0..=5`) are no longer accepted. Use a string level name: `"error"`, `"warn"`, `"info"`, `"debug"`, or `"trace"`.

---

### 7. CLI Flag Renames (`sisyphus` / `sisyphus serve`)

| v0.0.2 | v0.0.3 |
| --- | --- |
| `-j`, `--jsonapi <ADDR[,ADDR...]>` | `--public-api-listen <ADDR[,ADDR...]>` |
| `--public-only-tcp <BOOL>` | *(removed)* |
| `--unix-socket <PATH>` | `--admin-unix-socket <PATH>` |
| `--admin-address <ADDR[,ADDR...]>` | `--admin-api-listen <ADDR[,ADDR...]>` |
| `-e`, `--exporter <ADDR[,ADDR...]>` | `--metrics-listen <ADDR[,ADDR...]>` |

All `--*-listen` flags accept comma-separated addresses; passing an empty string (`""`) disables that listener. Zsh completion (`autocompletion/zsh/_sisyphus`) has been updated to match.

---

### 8. Example Config Relocated

`config.example.toml` has been moved from the repository root to [`crates/sisyphus-schema/config.example.toml`](crates/sisyphus-schema/config.example.toml).

---

### Before / After Example

#### v0.0.2

```toml
interval = 10
concurrent_limit = 5
checkpoint = "/var/lib/mirror/sisyphus/checkpoint.json"
exporter_address = ":8081"
log_level = 4

[json_api]
address = "172.31.0.1:7001"
public_only_tcp = true
unix_socket = "/run/sisyphus/sisyphus.sock"

[executor]
backend = "systemd"

[executor.systemd]
metrics_poll_interval = 15
record_missing_grace = 30

[defaults.sync]
retry = 5
retry_interval = 60

[[repos]]
name = "example/rsync"
[repos.sync]
type = "shell_script"
script = "/worker-script/rsync.sh"
interval = 3600
source = "rsync://rsync.example.org/repo/"
path = "/srv/mirror/example/rsync"
```

#### v0.0.3

```toml
log_level = "info"

[scheduler]
poll_interval = "10s"
concurrent_limit = 5
checkpoint = "/var/lib/mirror/sisyphus/checkpoint.json"

[metrics]
listen = ":8081"

[api.public]
listen = "172.31.0.1:7001"

[api.admin]
unix_socket = "/run/sisyphus/sisyphus.sock"

[executor]
backend = "systemd"

[executor.systemd]
record_missing_grace = "30s"

[defaults.sync]
retry = 5
retry_interval = "1min"

[repos."example/rsync".sync]
type = "shell_script"
script = "/worker-script/rsync.sh"
interval = "1h"
source = "rsync://rsync.example.org/repo/"
path = "/srv/mirror/example/rsync"
```
