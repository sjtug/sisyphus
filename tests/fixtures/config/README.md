# Shared `sisyphus` Config Conformance Fixtures

Standalone TOML 1.0.0 fixtures shared by both the Rust (`sisyphus`) and Python (`tomllib`) config resolvers to verify identical resolution and validation behavior.

## Files

- `valid-overlay.toml` + `valid-overlay.expected.json`: valid multi-layer resolution test covering:
  - 3-layer precedence: `[defaults.<section>]` -> `[presets.<section>.<name>]` (left-to-right, 2 presets) -> `[repos.<name>.<section>]`
  - `sync.env` key-by-key shallow merging across layers, with explicit `false` overriding inherited `true` (retained as boolean `false` in resolved `sync.env`; omission happens only at `SISYPHUS_*` / `LUG_*` export time)
  - List replacement (not concatenation) for `serve.extra_directives`
  - `serve.path` explicit override vs. fallback to `sync.path`
  - `sync.type = "external"` without `script` or `interval`
- `invalid-*.toml`: each file is syntactically valid TOML 1.0.0 (except `invalid-duplicate-name.toml`, which tests duplicate `[repos.<name>]` rejection) and MUST be rejected by every conforming resolver for a single schema/validation error:
  - `invalid-unknown-preset.toml`: references an undefined preset name in `sync.presets`
  - `invalid-nested-env.toml`: contains a nested table inside `sync.env` (only scalars `bool | int | float | string` are allowed)
  - `invalid-date-env.toml`: contains an unquoted TOML date value inside `sync.env`
  - `invalid-reserved-env.toml`: defines a reserved `sync.env` key (`name`, `source`, `path`, or `config_json`) that collides with scheduler-supplied `SISYPHUS_*` / `LUG_*` variables
  - `invalid-typo.toml`: contains an unknown field (`retri` in `[repos.<name>.sync]`)
  - `invalid-duplicate-name.toml`: defines two `[repos.<name>]` entries with the same name
  - `invalid-missing-type.toml`: omits `sync.type` (neither specified directly nor inherited from defaults/presets)
  - `invalid-interval.toml`: defines an invalid `systemd.time` `sync.interval` specification (`"*/6:00"`)

## Expectation Matching Contract (`valid-overlay.expected.json`)

Harnesses compare the resolved config against `valid-overlay.expected.json` recursively:

- **Objects**: subset match — every key present in `expected` MUST exist in `actual` and match recursively; extra keys in `actual` (e.g. unasserted default fields) are allowed.
- **Arrays**: exact length and exact element order, comparing elements recursively.
- **Primitives**: exact value and type match — in particular, booleans MUST NOT match integers (e.g. `false != 0`, `true != 1`).
