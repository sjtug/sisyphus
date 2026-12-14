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

    #[error("repository {name:?} has sync.enabled = false (pass --allow-disabled to override)")]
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
/// Rejects `sync.type = "external"` always, and rejects `sync.enabled = false`
/// unless `allow_disabled` is `true`.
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

    if repo.sync.sync_type == SyncType::External {
        return Err(ExecError::ExternalRepo {
            name: repo.name.clone(),
        });
    }

    if !repo.sync.enabled && !allow_disabled {
        return Err(ExecError::RepoDisabled {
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

/// Inherited environment variable prefixes stripped before injecting fresh
/// repository-scoped `SISYPHUS_*` variables.
const STRIPPED_ENV_PREFIXES: &[&str] = &["SISYPHUS_", "LUG_"];
const EXPORT_ENV_PREFIX: &str = "SISYPHUS_";

/// Builds the strictly bounded `SISYPHUS_*` environment variables for a repository.
///
/// Exports only:
/// - `SISYPHUS_name`
/// - `SISYPHUS_source` (if set)
/// - `SISYPHUS_path` (if set)
/// - `SISYPHUS_<key>` for each entry in `sync.env` (`bool true` -> `"1"`, `bool false` -> `"0"`)
/// - `SISYPHUS_config_json` (flat JSON object containing only `name`, optional `source`,
///   optional `path`, and `sync.env` keys with their typed values)
///
/// Never exports `serve.*`, `mirrorz.*`, or legacy `LUG_*` variables.
pub fn build_sync_env_vars(repo: &ResolvedRepo) -> BTreeMap<String, String> {
    let mut env = BTreeMap::new();
    let mut config_json = BTreeMap::new();

    let mut insert = |suffix: &str, value: &str| {
        env.insert(format!("{EXPORT_ENV_PREFIX}{suffix}"), value.to_owned());
    };

    insert("name", &repo.name);
    config_json.insert(
        "name".to_owned(),
        serde_json::Value::String(repo.name.clone()),
    );

    if let Some(source) = &repo.sync.source {
        insert("source", source);
        config_json.insert(
            "source".to_owned(),
            serde_json::Value::String(source.clone()),
        );
    }

    if let Some(path) = &repo.sync.path {
        insert("path", path);
        config_json.insert("path".to_owned(), serde_json::Value::String(path.clone()));
    }

    for (key, value) in &repo.sync.env {
        insert(key, &value.to_env_value());
        config_json.insert(key.clone(), scalar_to_json(value));
    }

    let serialized = serde_json::to_string(&config_json)
        .expect("flat sync config JSON serialization is infallible");
    insert("config_json", &serialized);

    env
}

fn is_stripped_env_key(key: &OsStr) -> bool {
    #[cfg(unix)]
    {
        let bytes = key.as_bytes();
        STRIPPED_ENV_PREFIXES
            .iter()
            .any(|prefix| bytes.starts_with(prefix.as_bytes()))
    }
    #[cfg(not(unix))]
    {
        key.to_str().is_some_and(|s| {
            STRIPPED_ENV_PREFIXES
                .iter()
                .any(|prefix| s.starts_with(prefix))
        })
    }
}

/// Prepares the literal executable, argv, sanitized + bounded `SISYPHUS_*`
/// environment, and optional `RLIMIT_AS` limit for a resolved repository.
///
/// Inherited `SISYPHUS_*` and `LUG_*` variables are stripped before injecting
/// this repository's `SISYPHUS_*` variables. No shell parsing or environment
/// expansion is performed on `script` or `args`.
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

    let program = repo
        .sync
        .script
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| ExecError::MissingScript {
            name: repo.name.clone(),
        })?
        .to_owned();

    if program.contains('\0') {
        return Err(ExecError::InvalidScript {
            name: repo.name.clone(),
            reason: "executable path must not contain NUL bytes".to_owned(),
        });
    }

    for (idx, arg) in repo.sync.args.iter().enumerate() {
        if arg.contains('\0') {
            return Err(ExecError::InvalidScript {
                name: repo.name.clone(),
                reason: format!("args[{idx}] must not contain NUL bytes"),
            });
        }
    }

    let mut env: BTreeMap<OsString, OsString> = base_env
        .into_iter()
        .map(|(k, v)| (k.into(), v.into()))
        .filter(|(k, _)| !is_stripped_env_key(k))
        .collect();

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
        args: repo.sync.args.clone(),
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
    for (k, v) in &prepared.env {
        cmd.env(k, v);
    }

    let err = cmd.exec();
    ExecError::ExecFailed {
        program: prepared.program.clone(),
        source: err,
    }
}

#[cfg(not(unix))]
pub fn exec_prepared(_prepared: &PreparedCommand) -> ExecError {
    ExecError::UnsupportedPlatform
}

/// Prepares and executes `repo` in place using the current process environment.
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
    use sisyphus_schema::systemd::encode_instance;

    fn sample_config() -> Config {
        Config::from_kdl_str(
            r#"
repo "a/_b" {
    sync script="/opt/mirror-workers/bin/rsync" interval="1h" source="rsync://example.org/a/" path="/srv/mirror/{name}" rlimit-mem="512MiB" {
        args "--exclude" "*/debug/*" "" "$LITERAL_NOT_EXPANDED"
        env use_proxy=#true ignore_vanish=#false keep=2 ratio=0.5 tag="hello"
    }
    serve rsync-gateway s3-bucket="secret-bucket"
}

repo "paused-repo" {
    sync enabled=#false script="/bin/true" interval="1h"
}

repo "external-repo" {
    sync external
    serve mirror-intel
}
"#,
        )
        .expect("sample config should parse")
    }

    #[test]
    fn resolves_literal_and_instance_strictly() {
        let cfg = sample_config();
        let encoded = encode_instance("a/_b").unwrap();

        let by_literal = resolve_repo(&cfg.repos, RepoSelector::Literal("a/_b"), false).unwrap();
        assert_eq!(by_literal.name, "a/_b");

        let by_inst = resolve_repo(&cfg.repos, RepoSelector::Instance(&encoded), false).unwrap();
        assert_eq!(by_inst.name, "a/_b");

        // Never falls back from Literal to Instance decoding.
        assert!(matches!(
            resolve_repo(&cfg.repos, RepoSelector::Literal(&encoded), false),
            Err(ExecError::RepoNotFound { .. })
        ));

        // Paused repo requires --allow-disabled.
        assert!(matches!(
            resolve_repo(&cfg.repos, RepoSelector::Literal("paused-repo"), false),
            Err(ExecError::RepoDisabled { .. })
        ));
        assert!(resolve_repo(&cfg.repos, RepoSelector::Literal("paused-repo"), true).is_ok());

        // External repo is always rejected.
        assert!(matches!(
            resolve_repo(&cfg.repos, RepoSelector::Literal("external-repo"), true),
            Err(ExecError::ExternalRepo { .. })
        ));
    }

    #[test]
    fn prepares_literal_argv_and_sisyphus_only_env() {
        let cfg = sample_config();
        let repo = cfg.find_repo("a/_b").unwrap();
        let prepared = prepare_command(
            repo,
            vec![
                ("PATH", "/usr/bin"),
                ("SISYPHUS_stale", "leak"),
                ("LUG_stale", "leak"),
                ("LUG_name", "old"),
            ],
        )
        .unwrap();

        assert_eq!(prepared.program, "/opt/mirror-workers/bin/rsync");
        assert_eq!(
            prepared.args,
            vec!["--exclude", "*/debug/*", "", "$LITERAL_NOT_EXPANDED"]
        );
        assert_eq!(prepared.rlimit_mem_bytes, Some(512 * 1024 * 1024));

        // Inherited PATH preserved; stale SISYPHUS_* and LUG_* stripped; no LUG_* emitted.
        assert_eq!(
            prepared.env.get(OsStr::new("PATH")),
            Some(&OsString::from("/usr/bin"))
        );
        assert!(!prepared.env.contains_key(OsStr::new("SISYPHUS_stale")));
        assert!(!prepared.env.contains_key(OsStr::new("LUG_stale")));
        assert!(!prepared.env.contains_key(OsStr::new("LUG_name")));
        assert!(!prepared.env.contains_key(OsStr::new("SISYPHUS_s3_bucket")));

        assert_eq!(
            prepared.env.get(OsStr::new("SISYPHUS_name")),
            Some(&OsString::from("a/_b"))
        );
        assert_eq!(
            prepared.env.get(OsStr::new("SISYPHUS_path")),
            Some(&OsString::from("/srv/mirror/a/_b"))
        );
        assert_eq!(
            prepared.env.get(OsStr::new("SISYPHUS_use_proxy")),
            Some(&OsString::from("1"))
        );
        // v0.1.0 explicit boolean false -> "0"
        assert_eq!(
            prepared.env.get(OsStr::new("SISYPHUS_ignore_vanish")),
            Some(&OsString::from("0"))
        );
        assert_eq!(
            prepared.env.get(OsStr::new("SISYPHUS_keep")),
            Some(&OsString::from("2"))
        );

        let json_str = prepared
            .env
            .get(OsStr::new("SISYPHUS_config_json"))
            .unwrap()
            .to_str()
            .unwrap();
        let parsed: serde_json::Value = serde_json::from_str(json_str).unwrap();
        assert_eq!(parsed["ignore_vanish"], serde_json::Value::Bool(false));
        assert_eq!(parsed["use_proxy"], serde_json::Value::Bool(true));
        assert_eq!(parsed["name"], serde_json::Value::String("a/_b".to_owned()));
    }
}
