use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::io;
#[cfg(unix)]
use std::os::unix::ffi::OsStrExt;
#[cfg(unix)]
use std::os::unix::process::CommandExt;
#[cfg(unix)]
use std::process::Command;

use sisyphus_schema::config::{ResolvedRepo, ScalarValue, SyncType, parse_human_size};
use sisyphus_schema::systemd::{NamingError, decode_instance};
use thiserror::Error;

/// Explicit identity selector for resolving a repository from a config.
///
/// Identity modes are intentionally separate with no fallback between them:
/// - [`RepoSelector::Literal`] matches exact `repo.name` only.
/// - [`RepoSelector::Instance`] decodes a systemd `%i` instance string and
///   matches exact `repo.name` against the decoded value only.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RepoSelector<'a> {
    Literal(&'a str),
    Instance(&'a str),
}

#[derive(Debug, Error)]
pub enum ExecError {
    #[error("invalid encoded systemd instance: {0}")]
    InvalidInstance(#[from] NamingError),

    #[error("repository not found: {selector}")]
    RepoNotFound { selector: String },

    #[error("repository {name:?} is disabled (pass --allow-disabled to override)")]
    RepoDisabled { name: String },

    #[error("repository {name:?} has sync.type = \"external\" and cannot be executed")]
    ExternalRepo { name: String },

    #[error("repository {name:?} is missing sync.script")]
    MissingScript { name: String },

    #[error("invalid sync.script for repository {name:?}: {reason}")]
    InvalidScript { name: String, reason: String },

    #[error("invalid rlimit_mem for repository {name:?}: {reason}")]
    InvalidRlimit { name: String, reason: String },

    #[error("failed to {action} RLIMIT_AS: {source}")]
    RlimitFailed {
        action: &'static str,
        #[source]
        source: io::Error,
    },

    #[error("failed to exec {program:?}: {source}")]
    ExecFailed {
        program: String,
        #[source]
        source: io::Error,
    },

    #[error("in-place exec is only supported on Unix platforms")]
    UnsupportedPlatform,
}

/// Fully prepared command invocation ready for in-place `exec`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreparedCommand {
    pub program: String,
    pub args: Vec<String>,
    pub env: BTreeMap<OsString, OsString>,
    pub rlimit_mem_bytes: Option<u64>,
}

/// Resolves a repository strictly according to the chosen [`RepoSelector`] mode.
///
/// Rejects `sync.type = "external"` always, and rejects `disabled = true` unless
/// `allow_disabled` is `true`.
pub fn resolve_repo<'a>(
    repos: &'a [ResolvedRepo],
    selector: RepoSelector<'_>,
    allow_disabled: bool,
) -> Result<&'a ResolvedRepo, ExecError> {
    let (target_name, selector_desc) = match selector {
        RepoSelector::Literal(name) => (name.to_owned(), format!("literal repo {name:?}")),
        RepoSelector::Instance(encoded) => {
            let decoded = decode_instance(encoded)?;
            (
                decoded.clone(),
                format!("instance {encoded:?} (decoded as {decoded:?})"),
            )
        }
    };

    let repo =
        repos
            .iter()
            .find(|repo| repo.name == target_name)
            .ok_or(ExecError::RepoNotFound {
                selector: selector_desc,
            })?;

    if repo.disabled && !allow_disabled {
        return Err(ExecError::RepoDisabled {
            name: repo.name.clone(),
        });
    }

    if repo.sync.sync_type == SyncType::External {
        return Err(ExecError::ExternalRepo {
            name: repo.name.clone(),
        });
    }

    Ok(repo)
}

fn scalar_to_json(value: &ScalarValue) -> serde_json::Value {
    match value {
        ScalarValue::Bool(b) => serde_json::Value::Bool(*b),
        ScalarValue::Int(n) => serde_json::Value::from(*n),
        ScalarValue::Float(f) => serde_json::Number::from_f64(*f)
            .map(serde_json::Value::Number)
            .unwrap_or(serde_json::Value::Null),
        ScalarValue::Str(s) => serde_json::Value::String(s.clone()),
    }
}

const SYNC_ENV_PREFIXES: &[&str] = &["SISYPHUS_", "LUG_"];

/// Builds the strictly bounded `SISYPHUS_*` (and backwards-compatible `LUG_*`)
/// environment variables for a repository.
///
/// For each prefix in `SISYPHUS_` and `LUG_`, exports only:
/// - `<PREFIX>name`
/// - `<PREFIX>source` (if set)
/// - `<PREFIX>path` (if set)
/// - `<PREFIX><key>` for each entry in `sync.env` (`bool true` -> `"1"`, `bool false` -> omitted)
/// - `<PREFIX>config_json` (flat JSON object containing only `name`, optional `source`,
///   optional `path`, and `sync.env` keys with their typed values)
///
/// Never exports `serve.*` or `mirrorz.*` fields.
pub fn build_sync_env_vars(repo: &ResolvedRepo) -> BTreeMap<String, String> {
    let mut env = BTreeMap::new();
    let mut config_json = BTreeMap::new();

    let mut insert_prefixed = |suffix: &str, value: &str| {
        for prefix in SYNC_ENV_PREFIXES {
            env.insert(format!("{prefix}{suffix}"), value.to_owned());
        }
    };

    insert_prefixed("name", &repo.name);
    config_json.insert(
        "name".to_owned(),
        serde_json::Value::String(repo.name.clone()),
    );

    if let Some(source) = &repo.sync.source {
        insert_prefixed("source", source);
        config_json.insert(
            "source".to_owned(),
            serde_json::Value::String(source.clone()),
        );
    }

    if let Some(path) = &repo.sync.path {
        insert_prefixed("path", path);
        config_json.insert("path".to_owned(), serde_json::Value::String(path.clone()));
    }

    for (key, value) in &repo.sync.env {
        if let Some(rendered) = value.to_env_value() {
            insert_prefixed(key, &rendered);
        }
        config_json.insert(key.clone(), scalar_to_json(value));
    }

    let serialized = serde_json::to_string(&config_json)
        .expect("flat sync config JSON serialization is infallible");
    insert_prefixed("config_json", &serialized);

    env
}

fn is_env_name_start(ch: char) -> bool {
    ch.is_ascii_alphabetic() || ch == '_'
}

fn is_env_name_cont(ch: char) -> bool {
    ch.is_ascii_alphanumeric() || ch == '_'
}

fn is_sync_env_key(key: &OsStr) -> bool {
    #[cfg(unix)]
    {
        let bytes = key.as_bytes();
        SYNC_ENV_PREFIXES
            .iter()
            .any(|prefix| bytes.starts_with(prefix.as_bytes()))
    }
    #[cfg(not(unix))]
    {
        key.to_str()
            .is_some_and(|s| SYNC_ENV_PREFIXES.iter().any(|prefix| s.starts_with(prefix)))
    }
}

fn lookup_env_utf8(env: &BTreeMap<OsString, OsString>, name: &str) -> Result<String, String> {
    match env.get(OsStr::new(name)) {
        None => Ok(String::new()),
        Some(raw) => raw
            .to_str()
            .map(ToOwned::to_owned)
            .ok_or_else(|| format!("environment variable {name:?} contains non-UTF-8 bytes")),
    }
}

fn expand_dollar(
    chars: &mut std::iter::Peekable<std::str::Chars<'_>>,
    env: &BTreeMap<OsString, OsString>,
) -> Result<String, String> {
    match chars.peek().copied() {
        Some('(') => Err("command substitution $(...) is not supported".to_owned()),
        Some('{') => {
            chars.next();
            let mut name = String::new();
            let mut closed = false;
            for ch in chars.by_ref() {
                if ch == '}' {
                    closed = true;
                    break;
                }
                name.push(ch);
            }
            if !closed {
                return Err("unterminated ${...} variable expansion".to_owned());
            }
            let mut name_chars = name.chars();
            let valid = name_chars
                .next()
                .is_some_and(|first| is_env_name_start(first) && name_chars.all(is_env_name_cont));
            if !valid {
                return Err(format!("invalid variable name in ${{{name}}}"));
            }
            lookup_env_utf8(env, &name)
        }
        Some(ch) if is_env_name_start(ch) => {
            let mut name = String::new();
            while let Some(&c) = chars.peek() {
                if is_env_name_cont(c) {
                    name.push(c);
                    chars.next();
                } else {
                    break;
                }
            }
            lookup_env_utf8(env, &name)
        }
        _ => Ok("$".to_owned()),
    }
}

/// Splits a command string using POSIX-style quoting and expands `$VAR` / `${VAR}`
/// against `env` without invoking a shell or evaluating shell operators.
pub fn split_and_expand_script(
    script: &str,
    env: &BTreeMap<OsString, OsString>,
) -> Result<Vec<String>, String> {
    if script.contains('\0') {
        return Err("script must not contain NUL bytes".to_owned());
    }

    let mut args = Vec::new();
    let mut current = String::new();
    let mut word_started = false;
    let mut chars = script.chars().peekable();

    while let Some(ch) = chars.next() {
        match ch {
            ' ' | '\t' | '\n' | '\r' => {
                if word_started {
                    args.push(std::mem::take(&mut current));
                    word_started = false;
                }
            }
            '\'' => {
                word_started = true;
                let mut closed = false;
                for c in chars.by_ref() {
                    if c == '\'' {
                        closed = true;
                        break;
                    }
                    current.push(c);
                }
                if !closed {
                    return Err("unterminated single quote".to_owned());
                }
            }
            '"' => {
                word_started = true;
                let mut closed = false;
                while let Some(c) = chars.next() {
                    match c {
                        '"' => {
                            closed = true;
                            break;
                        }
                        '\\' => match chars.next() {
                            Some(escaped @ ('"' | '\\' | '$' | '`')) => current.push(escaped),
                            Some('\n') => {}
                            Some('\r') if chars.peek() == Some(&'\n') => {
                                chars.next();
                            }
                            Some(other) => {
                                current.push('\\');
                                current.push(other);
                            }
                            None => return Err("unterminated double quote".to_owned()),
                        },
                        '`' => {
                            return Err(
                                "command substitution using backticks is not supported".to_owned()
                            );
                        }
                        '$' => {
                            let expanded = expand_dollar(&mut chars, env)?;
                            if expanded.contains('\0') {
                                return Err("expanded variable contains NUL byte".to_owned());
                            }
                            current.push_str(&expanded);
                        }
                        other => current.push(other),
                    }
                }
                if !closed {
                    return Err("unterminated double quote".to_owned());
                }
            }
            '\\' => match chars.next() {
                Some('\n') => {}
                Some('\r') if chars.peek() == Some(&'\n') => {
                    chars.next();
                }
                Some(escaped) => {
                    word_started = true;
                    current.push(escaped);
                }
                None => return Err("trailing backslash".to_owned()),
            },
            '$' => {
                let expanded = expand_dollar(&mut chars, env)?;
                if expanded.contains('\0') {
                    return Err("expanded variable contains NUL byte".to_owned());
                }
                if !expanded.is_empty() {
                    word_started = true;
                    current.push_str(&expanded);
                }
            }
            '|' | '&' | ';' | '<' | '>' | '(' | ')' | '`' => {
                return Err(format!(
                    "shell operator {ch:?} is not supported; quote or escape it if meant literally"
                ));
            }
            other => {
                word_started = true;
                current.push(other);
            }
        }
    }

    if word_started {
        args.push(current);
    }

    if args.is_empty() {
        return Err("command is empty".to_owned());
    }

    Ok(args)
}

/// Prepares the executable, argv, sanitized + bounded environment, and optional
/// `RLIMIT_AS` limit for a resolved repository.
///
/// Inherited `SISYPHUS_*` and `LUG_*` environment variables are stripped before `$VAR`
/// expansion and before injecting this repository's bounded sync variables.
pub fn prepare_command<I, K, V>(
    repo: &ResolvedRepo,
    base_env: I,
) -> Result<PreparedCommand, ExecError>
where
    I: IntoIterator<Item = (K, V)>,
    K: Into<OsString>,
    V: Into<OsString>,
{
    if repo.sync.sync_type == SyncType::External {
        return Err(ExecError::ExternalRepo {
            name: repo.name.clone(),
        });
    }

    let script = repo
        .sync
        .script
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| ExecError::MissingScript {
            name: repo.name.clone(),
        })?;

    let mut env: BTreeMap<OsString, OsString> = base_env
        .into_iter()
        .map(|(k, v)| (k.into(), v.into()))
        .filter(|(k, _)| !is_sync_env_key(k))
        .collect();

    let mut words =
        split_and_expand_script(script, &env).map_err(|reason| ExecError::InvalidScript {
            name: repo.name.clone(),
            reason,
        })?;

    let program = words.remove(0);
    if program.is_empty() {
        return Err(ExecError::InvalidScript {
            name: repo.name.clone(),
            reason: "executable path must not be empty".to_owned(),
        });
    }

    env.extend(
        build_sync_env_vars(repo)
            .into_iter()
            .map(|(k, v)| (OsString::from(k), OsString::from(v))),
    );

    let rlimit_mem_bytes = match (repo.sync.rlimit_mem_bytes, repo.sync.rlimit_mem.as_deref()) {
        (Some(bytes), _) => Some(bytes),
        (None, Some(raw)) => {
            Some(
                parse_human_size(raw).map_err(|err| ExecError::InvalidRlimit {
                    name: repo.name.clone(),
                    reason: err.to_string(),
                })?,
            )
        }
        (None, None) => None,
    };

    Ok(PreparedCommand {
        program,
        args: words,
        env,
        rlimit_mem_bytes,
    })
}

/// Applies `RLIMIT_AS` soft limit to the current process without raising the
/// existing hard limit.
#[cfg(unix)]
pub fn apply_rlimit_as(limit_bytes: u64) -> Result<(), ExecError> {
    let mut current = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: `current` is a valid, properly aligned `libc::rlimit` pointer.
    let get_rc = unsafe { libc::getrlimit(libc::RLIMIT_AS, &mut current) };
    if get_rc != 0 {
        return Err(ExecError::RlimitFailed {
            action: "get",
            source: io::Error::last_os_error(),
        });
    }

    let mut requested =
        libc::rlim_t::try_from(limit_bytes).map_err(|_| ExecError::InvalidRlimit {
            name: "<process>".to_owned(),
            reason: format!("rlimit_mem {limit_bytes} exceeds platform rlim_t range"),
        })?;

    if current.rlim_max != libc::RLIM_INFINITY && requested > current.rlim_max {
        requested = current.rlim_max;
    }

    let updated = libc::rlimit {
        rlim_cur: requested,
        rlim_max: current.rlim_max,
    };
    // SAFETY: `updated` is a valid `libc::rlimit` with `rlim_cur <= rlim_max`
    // and unchanged `rlim_max`.
    let set_rc = unsafe { libc::setrlimit(libc::RLIMIT_AS, &updated) };
    if set_rc != 0 {
        return Err(ExecError::RlimitFailed {
            action: "set",
            source: io::Error::last_os_error(),
        });
    }

    Ok(())
}

#[cfg(not(unix))]
pub fn apply_rlimit_as(_limit_bytes: u64) -> Result<(), ExecError> {
    Err(ExecError::UnsupportedPlatform)
}

/// Executes a [`PreparedCommand`] in place, replacing the current process image.
///
/// Only returns if applying `RLIMIT_AS` or `exec` itself fails.
#[cfg(unix)]
pub fn exec_prepared(prepared: &PreparedCommand) -> ExecError {
    if let Some(limit_bytes) = prepared.rlimit_mem_bytes
        && let Err(err) = apply_rlimit_as(limit_bytes)
    {
        return err;
    }

    let mut cmd = Command::new(&prepared.program);
    cmd.args(&prepared.args);
    cmd.env_clear();
    cmd.envs(&prepared.env);

    let source = cmd.exec();
    ExecError::ExecFailed {
        program: prepared.program.clone(),
        source,
    }
}

#[cfg(not(unix))]
pub fn exec_prepared(_prepared: &PreparedCommand) -> ExecError {
    ExecError::UnsupportedPlatform
}

/// Prepares and executes `repo` in place using the current process environment.
///
/// Only returns on failure.
pub fn exec_repo(repo: &ResolvedRepo) -> ExecError {
    match prepare_command(repo, std::env::vars_os()) {
        Ok(prepared) => exec_prepared(&prepared),
        Err(err) => err,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sisyphus_schema::config::Config;

    fn sample_config() -> Config {
        Config::from_toml_str(
            r#"
[defaults.sync]
type = "shell_script"
interval = 60
retry = 3
retry_interval = 10

[defaults.sync.env]
inherited_true = true
overridden_false = true

[[repos]]
name = "a/b"
[repos.sync]
script = '''/worker-script/sync.sh --flag "$CUSTOM_DIR/sub" '$CUSTOM_DIR/literal' --arg=${SIMPLE_VAR}'''
source = "rsync://upstream.example/ab/"
path = "/srv/mirrors/a/b"
rlimit_mem = "256MiB"
[repos.sync.env]
overridden_false = false
count = 42
ratio = 1.5
target = "git@mirror.example:a/b.git"
[repos.serve]
mode = "redir"
target = "https://redirect.example/a/b"
s3_bucket = "bucket-secret"
no_redir_http = true
extra_directives = ["header X-Test 1"]
[repos.mirrorz]
url = "https://mirrorz.example/a/b"
link_to = "other"

[[repos]]
name = "a_sb"
[repos.sync]
script = "/worker-script/literal-a-sb.sh"

[[repos]]
name = "a/_b"
[repos.sync]
script = "/worker-script/slash-underscore.sh"

[[repos]]
name = "a_/b"
[repos.sync]
script = "/worker-script/underscore-slash.sh"

[[repos]]
name = "disabled-repo"
disabled = true
[repos.sync]
script = "/worker-script/disabled.sh"

[[repos]]
name = "external-repo"
[repos.sync]
type = "external"
"#,
        )
        .expect("sample config should parse")
    }

    #[test]
    fn resolve_repo_distinguishes_encoded_instance_from_literal_collision() {
        let cfg = sample_config();

        // Both "a/b" (encoded: "a_sb") and literal "a_sb" (encoded: "a__sb") exist.
        assert_eq!(
            resolve_repo(&cfg.repos, RepoSelector::Instance("a_sb"), false)
                .unwrap()
                .name,
            "a/b"
        );
        assert_eq!(
            resolve_repo(&cfg.repos, RepoSelector::Literal("a_sb"), false)
                .unwrap()
                .name,
            "a_sb"
        );
        assert_eq!(
            resolve_repo(&cfg.repos, RepoSelector::Instance("a__sb"), false)
                .unwrap()
                .name,
            "a_sb"
        );
        assert_eq!(
            resolve_repo(&cfg.repos, RepoSelector::Literal("a/b"), false)
                .unwrap()
                .name,
            "a/b"
        );

        // Reversible tricky names: "a/_b" -> "a_s__b" vs "a_/b" -> "a___sb".
        assert_eq!(
            resolve_repo(&cfg.repos, RepoSelector::Instance("a_s__b"), false)
                .unwrap()
                .name,
            "a/_b"
        );
        assert_eq!(
            resolve_repo(&cfg.repos, RepoSelector::Instance("a___sb"), false)
                .unwrap()
                .name,
            "a_/b"
        );
    }

    #[test]
    fn resolve_repo_never_falls_back_between_literal_and_instance() {
        let only_slash = Config::from_toml_str(
            r#"
[[repos]]
name = "a/b"
[repos.sync]
type = "shell_script"
interval = 60
script = "/bin/true"
"#,
        )
        .unwrap();

        // Literal "a_sb" must NOT fall back to decoding into "a/b".
        assert!(matches!(
            resolve_repo(&only_slash.repos, RepoSelector::Literal("a_sb"), false),
            Err(ExecError::RepoNotFound { .. })
        ));
        assert_eq!(
            resolve_repo(&only_slash.repos, RepoSelector::Instance("a_sb"), false)
                .unwrap()
                .name,
            "a/b"
        );

        let only_literal = Config::from_toml_str(
            r#"
[[repos]]
name = "a_sb"
[repos.sync]
type = "shell_script"
interval = 60
script = "/bin/true"
"#,
        )
        .unwrap();

        // Instance "a_sb" decodes to "a/b" and must NOT fall back to literal "a_sb".
        assert!(matches!(
            resolve_repo(&only_literal.repos, RepoSelector::Instance("a_sb"), false),
            Err(ExecError::RepoNotFound { .. })
        ));
        assert_eq!(
            resolve_repo(&only_literal.repos, RepoSelector::Instance("a__sb"), false)
                .unwrap()
                .name,
            "a_sb"
        );
    }

    #[test]
    fn resolve_repo_rejects_disabled_and_external() {
        let cfg = sample_config();

        assert!(matches!(
            resolve_repo(&cfg.repos, RepoSelector::Literal("disabled-repo"), false),
            Err(ExecError::RepoDisabled { .. })
        ));
        assert_eq!(
            resolve_repo(&cfg.repos, RepoSelector::Literal("disabled-repo"), true)
                .unwrap()
                .name,
            "disabled-repo"
        );
        assert!(matches!(
            resolve_repo(&cfg.repos, RepoSelector::Literal("external-repo"), false),
            Err(ExecError::ExternalRepo { .. })
        ));
        assert!(matches!(
            resolve_repo(&cfg.repos, RepoSelector::Literal("external-repo"), true),
            Err(ExecError::ExternalRepo { .. })
        ));
    }

    #[test]
    fn bounded_env_omits_false_and_never_leaks_serve_or_mirrorz() {
        let cfg = sample_config();
        let repo = resolve_repo(&cfg.repos, RepoSelector::Literal("a/b"), false).unwrap();

        let env = build_sync_env_vars(repo);
        for prefix in ["SISYPHUS_", "LUG_"] {
            assert_eq!(
                env.get(&format!("{prefix}name")).map(String::as_str),
                Some("a/b")
            );
            assert_eq!(
                env.get(&format!("{prefix}source")).map(String::as_str),
                Some("rsync://upstream.example/ab/")
            );
            assert_eq!(
                env.get(&format!("{prefix}path")).map(String::as_str),
                Some("/srv/mirrors/a/b")
            );
            assert_eq!(
                env.get(&format!("{prefix}inherited_true"))
                    .map(String::as_str),
                Some("1")
            );
            assert!(!env.contains_key(&format!("{prefix}overridden_false")));
            assert_eq!(
                env.get(&format!("{prefix}count")).map(String::as_str),
                Some("42")
            );
            assert_eq!(
                env.get(&format!("{prefix}ratio")).map(String::as_str),
                Some("1.5")
            );
            assert_eq!(
                env.get(&format!("{prefix}target")).map(String::as_str),
                Some("git@mirror.example:a/b.git")
            );

            // No serve.* or mirrorz.* leakage under either prefix.
            for suffix in [
                "mode",
                "serve_mode",
                "s3_bucket",
                "no_redir_http",
                "extra_directives",
                "url",
                "link_to",
            ] {
                let forbidden = format!("{prefix}{suffix}");
                assert!(!env.contains_key(&forbidden), "unexpected key {forbidden}");
            }

            // config_json is flat and sync-scoped, retaining bool false.
            let json: serde_json::Value =
                serde_json::from_str(env.get(&format!("{prefix}config_json")).unwrap()).unwrap();
            assert_eq!(
                json,
                serde_json::json!({
                    "name": "a/b",
                    "source": "rsync://upstream.example/ab/",
                    "path": "/srv/mirrors/a/b",
                    "inherited_true": true,
                    "overridden_false": false,
                    "count": 42,
                    "ratio": 1.5,
                    "target": "git@mirror.example:a/b.git",
                })
            );
        }
    }

    #[test]
    fn prepare_command_strips_inherited_sync_vars_and_expands_script() {
        let cfg = sample_config();
        let repo = resolve_repo(&cfg.repos, RepoSelector::Literal("a/b"), false).unwrap();

        let base_env = [
            ("PATH", "/usr/bin:/bin"),
            ("CUSTOM_DIR", "/var/cache/my dir"),
            ("SIMPLE_VAR", "val123"),
            ("SISYPHUS_stale", "should-be-stripped"),
            ("SISYPHUS_overridden_false", "1"),
            ("SISYPHUS_serve_mode", "redir"),
            ("LUG_stale", "should-be-stripped"),
            ("LUG_overridden_false", "1"),
            ("LUG_serve_mode", "redir"),
        ];

        let prepared = prepare_command(repo, base_env).unwrap();
        assert_eq!(prepared.program, "/worker-script/sync.sh");
        assert_eq!(
            prepared.args,
            vec![
                "--flag",
                "/var/cache/my dir/sub",
                "$CUSTOM_DIR/literal",
                "--arg=val123",
            ]
        );
        assert_eq!(prepared.rlimit_mem_bytes, Some(256 * 1024 * 1024));

        // Normal env preserved.
        assert_eq!(
            prepared
                .env
                .get(OsStr::new("PATH"))
                .and_then(|v| v.to_str()),
            Some("/usr/bin:/bin")
        );
        assert_eq!(
            prepared
                .env
                .get(OsStr::new("CUSTOM_DIR"))
                .and_then(|v| v.to_str()),
            Some("/var/cache/my dir")
        );
        // Inherited SISYPHUS_* and LUG_* stripped, including keys whose sync.env value is false.
        for key in [
            "SISYPHUS_stale",
            "SISYPHUS_overridden_false",
            "SISYPHUS_serve_mode",
            "LUG_stale",
            "LUG_overridden_false",
            "LUG_serve_mode",
        ] {
            assert!(!prepared.env.contains_key(OsStr::new(key)), "leaked {key}");
        }
        // Bounded SISYPHUS_* and LUG_* present.
        assert_eq!(
            prepared
                .env
                .get(OsStr::new("SISYPHUS_name"))
                .and_then(|v| v.to_str()),
            Some("a/b")
        );
        assert_eq!(
            prepared
                .env
                .get(OsStr::new("LUG_name"))
                .and_then(|v| v.to_str()),
            Some("a/b")
        );
    }

    #[cfg(unix)]
    #[test]
    fn prepare_command_preserves_unrelated_non_utf8_env_and_errors_on_non_utf8_expansion() {
        use std::os::unix::ffi::OsStringExt;

        let cfg = Config::from_toml_str(
            r#"
[defaults.sync]
type = "shell_script"
interval = 60

[[repos]]
name = "ok"
[repos.sync]
script = "/bin/echo $GOOD"

[[repos]]
name = "bad-expand"
[repos.sync]
script = "/bin/echo $RAW_BYTES"
"#,
        )
        .unwrap();

        let raw_val = OsString::from_vec(b"raw\xffbytes".to_vec());
        let sisyphus_raw_key = OsString::from_vec(b"SISYPHUS_raw\xffkey".to_vec());
        let lug_raw_key = OsString::from_vec(b"LUG_raw\xffkey".to_vec());
        let base_env = vec![
            (OsString::from("GOOD"), OsString::from("hello")),
            (OsString::from("RAW_BYTES"), raw_val.clone()),
            (sisyphus_raw_key.clone(), OsString::from("strip-me")),
            (lug_raw_key.clone(), OsString::from("strip-me")),
        ];

        let ok_repo = resolve_repo(&cfg.repos, RepoSelector::Literal("ok"), false).unwrap();
        let prepared = prepare_command(ok_repo, base_env.clone()).unwrap();
        assert_eq!(prepared.args, vec!["hello"]);
        assert_eq!(prepared.env.get(OsStr::new("RAW_BYTES")), Some(&raw_val));
        assert!(!prepared.env.contains_key(&sisyphus_raw_key));
        assert!(!prepared.env.contains_key(&lug_raw_key));

        let bad_repo =
            resolve_repo(&cfg.repos, RepoSelector::Literal("bad-expand"), false).unwrap();
        assert!(matches!(
            prepare_command(bad_repo, base_env),
            Err(ExecError::InvalidScript { .. })
        ));
    }

    #[test]
    fn split_and_expand_handles_multiline_quotes_and_rejects_shell_operators() {
        let env = BTreeMap::from([(OsString::from("FOO"), OsString::from("bar"))]);

        let words = split_and_expand_script(
            "/worker-script/mirror-clone-v2.sh\n  --rewrite-url-prefix https://a.example/=/a/\n  \"\" '' \\$FOO $FOO ${FOO} ';' \\|",
            &env,
        )
        .unwrap();
        assert_eq!(
            words,
            vec![
                "/worker-script/mirror-clone-v2.sh",
                "--rewrite-url-prefix",
                "https://a.example/=/a/",
                "",
                "",
                "$FOO",
                "bar",
                "bar",
                ";",
                "|",
            ]
        );

        for bad in [
            "echo a | cat",
            "echo a && echo b",
            "echo a; echo b",
            "echo a > /tmp/x",
            "echo a < /tmp/x",
            "echo $(id)",
            "echo \"$(id)\"",
            "echo `id`",
            "echo \"`id`\"",
            "echo 'unclosed",
            "echo \"unclosed",
            "echo ${UNCLOSED",
            "echo ${}",
            "echo ${1BAD}",
            "echo trailing\\",
            "   \t\n  ",
        ] {
            assert!(
                split_and_expand_script(bad, &env).is_err(),
                "expected script {bad:?} to be rejected"
            );
        }
    }
}
