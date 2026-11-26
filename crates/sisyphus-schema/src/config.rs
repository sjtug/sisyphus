mod raw;
pub mod size;
pub mod time;

use std::collections::BTreeMap;
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};

use serde::de::{self, Visitor};
use serde::{Deserialize, Deserializer, Serialize};
use thiserror::Error;

use crate::systemd::{NamingError, unit_name, validate_template};

use self::raw::{RawConfig, RawRepoConfig, ServePreset, SyncPreset};
pub use self::size::{SizeParseError, parse_human_size};
pub use self::time::{
    CalendarSpec, CalendarTimezone, SyncInterval, TimeParseError, TimeSpan, format_time_span,
    parse_calendar_spec, parse_sync_interval, parse_time_span,
};

pub const DEFAULT_POLL_INTERVAL: TimeSpan = TimeSpan::from_secs(10);
pub const DEFAULT_CONCURRENT_LIMIT: usize = 5;
pub const DEFAULT_METRICS_LISTEN: &str = ":8080";
pub const DEFAULT_PUBLIC_API_LISTEN: &str = ":7001";
pub const DEFAULT_SYSTEMD_UNIT_TEMPLATE: &str = "sisyphus-sync@.service";
pub const DEFAULT_SYSTEMD_SLICE: &str = "sisyphus-sync.slice";
pub const DEFAULT_RECORD_MISSING_GRACE: TimeSpan = TimeSpan::from_secs(30);
pub const DEFAULT_RETRY: u32 = 3;
pub const DEFAULT_RETRY_INTERVAL: TimeSpan = TimeSpan::from_secs(3);

pub const RESERVED_ENV_KEYS: &[&str] = &["name", "path", "source", "config_json"];
pub const STORAGE_ENV_KEYS: &[&str] = &["mirror_path", "apt_mirror_path", "tmp_path"];

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DeclaredStoragePath {
    pub field: String,
    pub path: String,
}

#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("failed to read config file {path:?}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },

    #[error("TOML syntax error: {0}")]
    TomlSyntax(#[from] toml::de::Error),

    #[error("config schema error at `{path}`: {message}")]
    Schema { path: String, message: String },

    #[error("config validation error: {0}")]
    Validation(String),

    #[error("invalid systemd naming configuration: {0}")]
    SystemdNaming(#[from] NamingError),

    #[error("invalid rlimit_mem for {context}: {source}")]
    InvalidSize {
        context: String,
        #[source]
        source: SizeParseError,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum LogLevel {
    Error,
    Warn,
    #[default]
    Info,
    Debug,
    Trace,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Backend {
    #[default]
    Local,
    Systemd,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SyncType {
    ShellScript,
    External,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ServeMode {
    #[default]
    Default,
    RsyncGateway,
    MirrorIntel,
    Git,
    Redir,
    RedirForce,
    Proxy,
    Ignore,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize, Serialize)]
pub enum UnifiedMode {
    #[default]
    #[serde(rename = "")]
    Default,
    #[serde(rename = "disable")]
    Disable,
    #[serde(rename = "proxy")]
    Proxy,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(untagged)]
pub enum ShowHidden {
    Bool(bool),
    Path(String),
}

impl Default for ShowHidden {
    fn default() -> Self {
        Self::Bool(false)
    }
}

impl<'de> Deserialize<'de> for ShowHidden {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct ShowHiddenVisitor;

        impl Visitor<'_> for ShowHiddenVisitor {
            type Value = ShowHidden;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a boolean or a string")
            }

            fn visit_bool<E>(self, v: bool) -> Result<Self::Value, E>
            where
                E: de::Error,
            {
                Ok(ShowHidden::Bool(v))
            }

            fn visit_str<E>(self, v: &str) -> Result<Self::Value, E>
            where
                E: de::Error,
            {
                if v.contains('\0') {
                    return Err(E::custom("show_hidden must not contain NUL bytes"));
                }
                Ok(ShowHidden::Path(v.to_owned()))
            }

            fn visit_string<E>(self, v: String) -> Result<Self::Value, E>
            where
                E: de::Error,
            {
                if v.contains('\0') {
                    return Err(E::custom("show_hidden must not contain NUL bytes"));
                }
                Ok(ShowHidden::Path(v))
            }
        }

        deserializer.deserialize_any(ShowHiddenVisitor)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(untagged)]
pub enum ScalarValue {
    Bool(bool),
    Int(i64),
    Float(f64),
    Str(String),
}

impl ScalarValue {
    /// Converts a scalar value to its `SISYPHUS_*` / `LUG_*` environment variable string.
    ///
    /// Returns `None` for `Bool(false)` so the variable is omitted (matching shell truthiness).
    pub fn to_env_value(&self) -> Option<String> {
        match self {
            Self::Bool(true) => Some("1".to_owned()),
            Self::Bool(false) => None,
            Self::Int(n) => Some(n.to_string()),
            Self::Float(f) => Some(f.to_string()),
            Self::Str(s) => Some(s.clone()),
        }
    }
}

impl<'de> Deserialize<'de> for ScalarValue {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct ScalarVisitor;

        impl Visitor<'_> for ScalarVisitor {
            type Value = ScalarValue;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a scalar value (bool, integer, finite float, or string)")
            }

            fn visit_bool<E>(self, v: bool) -> Result<Self::Value, E>
            where
                E: de::Error,
            {
                Ok(ScalarValue::Bool(v))
            }

            fn visit_i64<E>(self, v: i64) -> Result<Self::Value, E>
            where
                E: de::Error,
            {
                Ok(ScalarValue::Int(v))
            }

            fn visit_u64<E>(self, v: u64) -> Result<Self::Value, E>
            where
                E: de::Error,
            {
                i64::try_from(v)
                    .map(ScalarValue::Int)
                    .map_err(|_| E::custom(format!("integer {v} out of signed 64-bit range")))
            }

            fn visit_f64<E>(self, v: f64) -> Result<Self::Value, E>
            where
                E: de::Error,
            {
                if !v.is_finite() {
                    return Err(E::custom("non-finite float is not allowed in sync.env"));
                }
                Ok(ScalarValue::Float(v))
            }

            fn visit_str<E>(self, v: &str) -> Result<Self::Value, E>
            where
                E: de::Error,
            {
                if v.contains('\0') {
                    return Err(E::custom("NUL byte is not allowed in sync.env value"));
                }
                Ok(ScalarValue::Str(v.to_owned()))
            }

            fn visit_string<E>(self, v: String) -> Result<Self::Value, E>
            where
                E: de::Error,
            {
                if v.contains('\0') {
                    return Err(E::custom("NUL byte is not allowed in sync.env value"));
                }
                Ok(ScalarValue::Str(v))
            }
        }

        deserializer.deserialize_any(ScalarVisitor)
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct MirrorzConfig {
    pub url: Option<String>,
    pub link_to: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SchedulerConfig {
    pub poll_interval: TimeSpan,
    pub concurrent_limit: usize,
    pub checkpoint: Option<PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct MetricsConfig {
    pub listen: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PublicApiConfig {
    pub listen: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AdminApiConfig {
    pub listen: Vec<String>,
    pub unix_socket: Option<PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ApiConfig {
    pub public: PublicApiConfig,
    pub admin: AdminApiConfig,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SystemdExecutorConfig {
    pub unit_template: String,
    pub slice: String,
    pub runs_dir: Option<PathBuf>,
    pub stop_on_exit: bool,
    pub record_missing_grace: TimeSpan,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ExecutorConfig {
    pub backend: Backend,
    pub systemd: SystemdExecutorConfig,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ResolvedSyncConfig {
    #[serde(rename = "type")]
    pub sync_type: SyncType,
    pub script: Option<String>,
    pub interval: Option<SyncInterval>,
    pub retry: Option<u32>,
    pub retry_interval: Option<TimeSpan>,
    pub rlimit_mem: Option<String>,
    #[serde(skip_serializing)]
    pub rlimit_mem_bytes: Option<u64>,
    pub source: Option<String>,
    pub path: Option<String>,
    pub env: BTreeMap<String, ScalarValue>,
}

impl ResolvedSyncConfig {
    pub fn effective_retry(&self) -> u32 {
        self.retry.unwrap_or(DEFAULT_RETRY)
    }

    pub fn effective_retry_interval(&self) -> TimeSpan {
        self.retry_interval.unwrap_or(DEFAULT_RETRY_INTERVAL)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ResolvedServeConfig {
    pub mode: ServeMode,
    pub path: Option<String>,
    pub s3_bucket: Option<String>,
    pub target: Option<String>,
    pub proxy_to: Option<String>,
    pub strip_prefix: bool,
    pub show_hidden: ShowHidden,
    pub no_redir_http: bool,
    pub no_direct_serve: bool,
    pub subdomain: Option<String>,
    pub unified: UnifiedMode,
    pub extra_directives: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ResolvedRepo {
    pub name: String,
    pub disabled: bool,
    pub hidden: bool,
    pub sync: ResolvedSyncConfig,
    pub serve: ResolvedServeConfig,
    pub mirrorz: MirrorzConfig,
}

/// Serializable resolved repositories view for cross-language parity checks.
#[derive(Debug, Serialize)]
pub struct ResolvedReposView<'a> {
    pub repos: &'a [ResolvedRepo],
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct CliOverrides {
    pub log_level: Option<LogLevel>,
    pub checkpoint: Option<PathBuf>,
    pub backend: Option<Backend>,
    pub systemd_template: Option<String>,
    pub systemd_slice: Option<String>,
    pub runs_dir: Option<PathBuf>,
    pub metrics_listen: Option<Vec<String>>,
    pub public_api_listen: Option<Vec<String>>,
    pub admin_api_listen: Option<Vec<String>>,
    pub admin_unix_socket: Option<PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Config {
    pub log_level: LogLevel,
    pub scheduler: SchedulerConfig,
    pub metrics: MetricsConfig,
    pub api: ApiConfig,
    pub executor: ExecutorConfig,
    pub repos: Vec<ResolvedRepo>,
    pub declared_storage_paths: Vec<DeclaredStoragePath>,
}

impl Config {
    pub fn from_toml_str(input: &str) -> Result<Self, ConfigError> {
        Self::from_toml_str_with_overrides(input, &CliOverrides::default())
    }

    pub fn from_toml_str_with_overrides(
        input: &str,
        overrides: &CliOverrides,
    ) -> Result<Self, ConfigError> {
        let deserializer = toml::Deserializer::parse(input)?;
        let raw: RawConfig =
            serde_path_to_error::deserialize(deserializer).map_err(|err| ConfigError::Schema {
                path: err.path().to_string(),
                message: err.into_inner().message().to_owned(),
            })?;
        resolve_and_validate(raw, overrides)
    }

    pub fn load_file(
        path: impl AsRef<Path>,
        overrides: &CliOverrides,
    ) -> Result<Self, ConfigError> {
        let path = path.as_ref();
        let content = fs::read_to_string(path).map_err(|source| ConfigError::Io {
            path: path.to_path_buf(),
            source,
        })?;
        Self::from_toml_str_with_overrides(&content, overrides)
    }

    pub fn resolved_repos(&self) -> &[ResolvedRepo] {
        &self.repos
    }

    pub fn resolved_repos_view(&self) -> ResolvedReposView<'_> {
        ResolvedReposView { repos: &self.repos }
    }

    pub fn find_repo(&self, name: &str) -> Option<&ResolvedRepo> {
        self.repos.iter().find(|repo| repo.name == name)
    }
}

fn resolve_and_validate(raw: RawConfig, overrides: &CliOverrides) -> Result<Config, ConfigError> {
    let log_level = overrides
        .log_level
        .or(raw.log_level)
        .unwrap_or(LogLevel::Info);

    let poll_interval = raw.scheduler.poll_interval.unwrap_or(DEFAULT_POLL_INTERVAL);
    if poll_interval.is_zero() {
        return Err(ConfigError::Validation(
            "`scheduler.poll_interval` must be > 0".to_owned(),
        ));
    }

    let concurrent_limit = raw
        .scheduler
        .concurrent_limit
        .unwrap_or(DEFAULT_CONCURRENT_LIMIT);
    if concurrent_limit == 0 {
        return Err(ConfigError::Validation(
            "`scheduler.concurrent_limit` must be > 0".to_owned(),
        ));
    }

    let checkpoint = overrides.checkpoint.clone().or(raw.scheduler.checkpoint);
    if let Some(cp) = &checkpoint {
        validate_path("scheduler.checkpoint", cp)?;
    }

    let metrics_listen = overrides
        .metrics_listen
        .clone()
        .or_else(|| raw.metrics.listen.map(|l| l.0))
        .unwrap_or_else(|| vec![DEFAULT_METRICS_LISTEN.to_owned()]);
    validate_listen_addrs("metrics.listen", &metrics_listen)?;

    let admin_listen = overrides
        .admin_api_listen
        .clone()
        .or_else(|| raw.api.admin.listen.map(|l| l.0))
        .unwrap_or_default();
    validate_listen_addrs("api.admin.listen", &admin_listen)?;

    let admin_unix_socket = overrides
        .admin_unix_socket
        .clone()
        .or(raw.api.admin.unix_socket);
    if let Some(sock) = &admin_unix_socket {
        validate_path("api.admin.unix_socket", sock)?;
    }

    let public_listen = if let Some(addrs) = &overrides.public_api_listen {
        addrs.clone()
    } else if let Some(addrs) = raw.api.public.listen {
        addrs.0
    } else if !admin_listen.is_empty() || admin_unix_socket.is_some() {
        Vec::new()
    } else {
        vec![DEFAULT_PUBLIC_API_LISTEN.to_owned()]
    };
    validate_listen_addrs("api.public.listen", &public_listen)?;

    let backend = overrides
        .backend
        .or(raw.executor.backend)
        .unwrap_or(Backend::Local);

    let unit_template = overrides
        .systemd_template
        .clone()
        .or(raw.executor.systemd.unit_template)
        .unwrap_or_else(|| DEFAULT_SYSTEMD_UNIT_TEMPLATE.to_owned());
    reject_nul("executor.systemd.unit_template", &unit_template)?;
    validate_template(&unit_template)?;

    let slice = overrides
        .systemd_slice
        .clone()
        .or(raw.executor.systemd.slice)
        .unwrap_or_else(|| DEFAULT_SYSTEMD_SLICE.to_owned());
    validate_slice(&slice)?;

    let runs_dir = overrides
        .runs_dir
        .clone()
        .or(raw.executor.systemd.runs_dir)
        .or_else(|| checkpoint.as_deref().map(derive_runs_dir));
    if let Some(dir) = &runs_dir {
        validate_path("executor.systemd.runs_dir", dir)?;
    }
    if backend == Backend::Systemd && runs_dir.is_none() {
        return Err(ConfigError::Validation(
            "`executor.systemd.runs_dir` must be set (or derivable from `scheduler.checkpoint`) when `executor.backend = \"systemd\"`"
                .to_owned(),
        ));
    }

    let stop_on_exit = raw.executor.systemd.stop_on_exit.unwrap_or(false);

    let record_missing_grace = raw
        .executor
        .systemd
        .record_missing_grace
        .unwrap_or(DEFAULT_RECORD_MISSING_GRACE);
    if record_missing_grace.is_zero() {
        return Err(ConfigError::Validation(
            "`executor.systemd.record_missing_grace` must be > 0".to_owned(),
        ));
    }

    // Validate defaults and all defined presets upfront so broken presets are caught
    // even if no repo currently references them.
    validate_sync_layer("defaults.sync", &raw.defaults.sync)?;
    validate_serve_layer("defaults.serve", &raw.defaults.serve)?;

    let mut declared_storage_paths = Vec::new();
    collect_sync_storage_paths(
        "defaults.sync",
        raw.defaults.sync.path.as_deref(),
        &raw.defaults.sync.env,
        &mut declared_storage_paths,
    )?;
    collect_serve_storage_paths(
        "defaults.serve",
        raw.defaults.serve.path.as_deref(),
        &mut declared_storage_paths,
    );

    for (name, preset) in &raw.presets.sync {
        reject_nul("presets.sync key", name)?;
        let ctx = format!("presets.sync.{name}");
        validate_sync_layer(&ctx, preset)?;
        collect_sync_storage_paths(
            &ctx,
            preset.path.as_deref(),
            &preset.env,
            &mut declared_storage_paths,
        )?;
    }
    for (name, preset) in &raw.presets.serve {
        reject_nul("presets.serve key", name)?;
        let ctx = format!("presets.serve.{name}");
        validate_serve_layer(&ctx, preset)?;
        collect_serve_storage_paths(&ctx, preset.path.as_deref(), &mut declared_storage_paths);
    }

    let mut resolved_repos = Vec::with_capacity(raw.repos.len());
    for (name, repo) in raw.repos {
        let resolved = resolve_repo(
            name,
            repo,
            &raw.defaults.sync,
            &raw.defaults.serve,
            &raw.presets.sync,
            &raw.presets.serve,
            backend,
            &unit_template,
            &mut declared_storage_paths,
        )?;
        resolved_repos.push(resolved);
    }

    Ok(Config {
        log_level,
        scheduler: SchedulerConfig {
            poll_interval,
            concurrent_limit,
            checkpoint,
        },
        metrics: MetricsConfig {
            listen: metrics_listen,
        },
        api: ApiConfig {
            public: PublicApiConfig {
                listen: public_listen,
            },
            admin: AdminApiConfig {
                listen: admin_listen,
                unix_socket: admin_unix_socket,
            },
        },
        executor: ExecutorConfig {
            backend,
            systemd: SystemdExecutorConfig {
                unit_template,
                slice,
                runs_dir,
                stop_on_exit,
                record_missing_grace,
            },
        },
        repos: resolved_repos,
        declared_storage_paths,
    })
}

#[allow(clippy::too_many_arguments)]
fn resolve_repo(
    name: String,
    repo: RawRepoConfig,
    default_sync: &SyncPreset,
    default_serve: &ServePreset,
    sync_presets: &BTreeMap<String, SyncPreset>,
    serve_presets: &BTreeMap<String, ServePreset>,
    backend: Backend,
    unit_template: &str,
    declared_storage_paths: &mut Vec<DeclaredStoragePath>,
) -> Result<ResolvedRepo, ConfigError> {
    reject_nul("repos key", &name)?;
    if name.trim().is_empty() {
        return Err(ConfigError::Validation(
            "repository name in `[repos.<name>]` must not be empty".to_owned(),
        ));
    }

    if backend == Backend::Systemd {
        unit_name(unit_template, &name)?;
    }

    let sync_ctx = format!("repos.{name}.sync");
    let serve_ctx = format!("repos.{name}.serve");
    collect_sync_storage_paths(
        &sync_ctx,
        repo.sync.path.as_deref(),
        &repo.sync.env,
        declared_storage_paths,
    )?;
    collect_serve_storage_paths(
        &serve_ctx,
        repo.serve.path.as_deref(),
        declared_storage_paths,
    );

    // 3-layer resolution for sync: defaults.sync -> presets.sync[p] -> repo.sync
    let mut merged_sync = default_sync.clone();
    for preset_name in &repo.sync.presets {
        reject_nul(&format!("repos.{name}.sync.presets"), preset_name)?;
        let preset = sync_presets.get(preset_name).ok_or_else(|| {
            ConfigError::Validation(format!(
                "repo {name:?} references unknown sync preset {preset_name:?}"
            ))
        })?;
        merged_sync.apply_preset(preset);
    }
    merged_sync.apply_repo(&repo.sync);

    validate_sync_layer(&sync_ctx, &merged_sync)?;

    let sync_type = merged_sync.sync_type.ok_or_else(|| {
        ConfigError::Validation(format!(
            "repo {name:?} is missing required field `sync.type`"
        ))
    })?;

    if let Some(SyncInterval::TimeSpan(span)) = &merged_sync.interval
        && span.is_zero()
    {
        return Err(ConfigError::Validation(format!(
            "repo {name:?} `sync.interval` must be > 0"
        )));
    }

    match sync_type {
        SyncType::ShellScript => {
            match merged_sync.script.as_deref() {
                Some(s) if !s.trim().is_empty() => {}
                _ => {
                    return Err(ConfigError::Validation(format!(
                        "repo {name:?} with sync.type = \"shell_script\" requires non-empty `sync.script`"
                    )));
                }
            }
            if merged_sync.interval.is_none() {
                return Err(ConfigError::Validation(format!(
                    "repo {name:?} with sync.type = \"shell_script\" requires `sync.interval`"
                )));
            }
        }
        SyncType::External => {}
    }

    let rlimit_mem_bytes = match merged_sync.rlimit_mem.as_deref() {
        Some(raw_size) => {
            Some(
                parse_human_size(raw_size).map_err(|source| ConfigError::InvalidSize {
                    context: format!("repo {name:?}"),
                    source,
                })?,
            )
        }
        None => None,
    };

    let resolved_sync = ResolvedSyncConfig {
        sync_type,
        script: merged_sync.script,
        interval: merged_sync.interval,
        retry: merged_sync.retry,
        retry_interval: merged_sync.retry_interval,
        rlimit_mem: merged_sync.rlimit_mem,
        rlimit_mem_bytes,
        source: merged_sync.source,
        path: merged_sync.path,
        env: merged_sync.env,
    };

    // 3-layer resolution for serve: defaults.serve -> presets.serve[p] -> repo.serve
    let mut merged_serve = default_serve.clone();
    for preset_name in &repo.serve.presets {
        reject_nul(&format!("repos.{name}.serve.presets"), preset_name)?;
        let preset = serve_presets.get(preset_name).ok_or_else(|| {
            ConfigError::Validation(format!(
                "repo {name:?} references unknown serve preset {preset_name:?}"
            ))
        })?;
        merged_serve.apply_preset(preset);
    }
    merged_serve.apply_repo(&repo.serve);

    validate_serve_layer(&serve_ctx, &merged_serve)?;

    let effective_serve_path = merged_serve.path.or_else(|| resolved_sync.path.clone());

    let resolved_serve = ResolvedServeConfig {
        mode: merged_serve.mode.unwrap_or_default(),
        path: effective_serve_path,
        s3_bucket: merged_serve.s3_bucket,
        target: merged_serve.target,
        proxy_to: merged_serve.proxy_to,
        strip_prefix: merged_serve.strip_prefix.unwrap_or(false),
        show_hidden: merged_serve.show_hidden.unwrap_or_default(),
        no_redir_http: merged_serve.no_redir_http.unwrap_or(false),
        no_direct_serve: merged_serve.no_direct_serve.unwrap_or(false),
        subdomain: merged_serve.subdomain,
        unified: merged_serve.unified.unwrap_or_default(),
        extra_directives: merged_serve.extra_directives.unwrap_or_default(),
    };

    if let Some(url) = &repo.mirrorz.url {
        reject_nul(&format!("repos.{name}.mirrorz.url"), url)?;
    }
    if let Some(link_to) = &repo.mirrorz.link_to {
        reject_nul(&format!("repos.{name}.mirrorz.link_to"), link_to)?;
    }

    Ok(ResolvedRepo {
        name,
        disabled: repo.disabled,
        hidden: repo.hidden,
        sync: resolved_sync,
        serve: resolved_serve,
        mirrorz: repo.mirrorz,
    })
}

fn validate_sync_layer(ctx: &str, layer: &SyncPreset) -> Result<(), ConfigError> {
    if let Some(SyncInterval::TimeSpan(span)) = &layer.interval
        && span.is_zero()
    {
        return Err(ConfigError::Validation(format!(
            "{ctx}.interval must be > 0"
        )));
    }
    if let Some(s) = &layer.script {
        reject_nul(&format!("{ctx}.script"), s)?;
    }
    if let Some(s) = &layer.rlimit_mem {
        reject_nul(&format!("{ctx}.rlimit_mem"), s)?;
        parse_human_size(s).map_err(|source| ConfigError::InvalidSize {
            context: ctx.to_owned(),
            source,
        })?;
    }
    if let Some(s) = &layer.source {
        reject_nul(&format!("{ctx}.source"), s)?;
    }
    if let Some(s) = &layer.path {
        reject_nul(&format!("{ctx}.path"), s)?;
    }
    for (key, value) in &layer.env {
        validate_env_key(ctx, key)?;
        if STORAGE_ENV_KEYS.contains(&key.as_str()) {
            match value {
                ScalarValue::Str(s) => reject_nul(&format!("{ctx}.env.{key}"), s)?,
                _ => {
                    return Err(ConfigError::Validation(format!(
                        "{ctx}.env.{key} must be a string path"
                    )));
                }
            }
        } else {
            if let ScalarValue::Str(s) = value {
                reject_nul(&format!("{ctx}.env.{key}"), s)?;
            }
            if let ScalarValue::Float(f) = value
                && !f.is_finite()
            {
                return Err(ConfigError::Validation(format!(
                    "{ctx}.env.{key} must be a finite float"
                )));
            }
        }
    }
    Ok(())
}

fn collect_sync_storage_paths(
    ctx: &str,
    path: Option<&str>,
    env: &BTreeMap<String, ScalarValue>,
    out: &mut Vec<DeclaredStoragePath>,
) -> Result<(), ConfigError> {
    if let Some(p) = path {
        out.push(DeclaredStoragePath {
            field: format!("{ctx}.path"),
            path: p.to_owned(),
        });
    }
    for &key in STORAGE_ENV_KEYS {
        if let Some(val) = env.get(key) {
            match val {
                ScalarValue::Str(s) => out.push(DeclaredStoragePath {
                    field: format!("{ctx}.env.{key}"),
                    path: s.clone(),
                }),
                _ => {
                    return Err(ConfigError::Validation(format!(
                        "{ctx}.env.{key} must be a string path"
                    )));
                }
            }
        }
    }
    Ok(())
}

fn collect_serve_storage_paths(ctx: &str, path: Option<&str>, out: &mut Vec<DeclaredStoragePath>) {
    if let Some(p) = path {
        out.push(DeclaredStoragePath {
            field: format!("{ctx}.path"),
            path: p.to_owned(),
        });
    }
}

fn validate_serve_layer(ctx: &str, layer: &ServePreset) -> Result<(), ConfigError> {
    if let Some(s) = &layer.path {
        reject_nul(&format!("{ctx}.path"), s)?;
    }
    if let Some(s) = &layer.s3_bucket {
        reject_nul(&format!("{ctx}.s3_bucket"), s)?;
    }
    if let Some(s) = &layer.target {
        reject_nul(&format!("{ctx}.target"), s)?;
    }
    if let Some(s) = &layer.proxy_to {
        reject_nul(&format!("{ctx}.proxy_to"), s)?;
    }
    if let Some(ShowHidden::Path(s)) = &layer.show_hidden {
        reject_nul(&format!("{ctx}.show_hidden"), s)?;
    }
    if let Some(s) = &layer.subdomain {
        reject_nul(&format!("{ctx}.subdomain"), s)?;
    }
    if let Some(directives) = &layer.extra_directives {
        for (idx, d) in directives.iter().enumerate() {
            reject_nul(&format!("{ctx}.extra_directives[{idx}]"), d)?;
        }
    }
    Ok(())
}

fn validate_listen_addrs(field: &str, addrs: &[String]) -> Result<(), ConfigError> {
    for (idx, addr) in addrs.iter().enumerate() {
        let entry_field = format!("{field}[{idx}]");
        reject_nul(&entry_field, addr)?;
        if addr.trim().is_empty() {
            return Err(ConfigError::Validation(format!(
                "`{entry_field}` must not be empty"
            )));
        }
    }
    Ok(())
}

fn validate_env_key(ctx: &str, key: &str) -> Result<(), ConfigError> {
    reject_nul(&format!("{ctx}.env key"), key)?;
    if RESERVED_ENV_KEYS.contains(&key) {
        return Err(ConfigError::Validation(format!(
            "{ctx}.env contains reserved key {key:?} (reserved keys: {})",
            RESERVED_ENV_KEYS.join(", ")
        )));
    }
    if !is_valid_env_key(key) {
        return Err(ConfigError::Validation(format!(
            "{ctx}.env contains invalid environment key {key:?} (must match ^[A-Za-z_][A-Za-z0-9_]*$)"
        )));
    }
    Ok(())
}

fn is_valid_env_key(key: &str) -> bool {
    let mut bytes = key.bytes();
    let Some(first) = bytes.next() else {
        return false;
    };
    if !(first.is_ascii_alphabetic() || first == b'_') {
        return false;
    }
    bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

fn validate_slice(slice: &str) -> Result<(), ConfigError> {
    reject_nul("executor.systemd.slice", slice)?;
    if slice.is_empty() || !slice.ends_with(".slice") || slice == ".slice" {
        return Err(ConfigError::Validation(format!(
            "invalid `executor.systemd.slice` {slice:?}: must be a non-empty name ending with `.slice`"
        )));
    }
    if slice.contains('%') {
        return Err(ConfigError::Validation(format!(
            "invalid `executor.systemd.slice` {slice:?}: must not contain `%`"
        )));
    }
    Ok(())
}

fn validate_path(field: &str, path: &Path) -> Result<(), ConfigError> {
    let s = path.to_string_lossy();
    if s.is_empty() {
        return Err(ConfigError::Validation(format!(
            "`{field}` must not be empty"
        )));
    }
    reject_nul(field, &s)
}

fn reject_nul(field: &str, value: &str) -> Result<(), ConfigError> {
    if value.contains('\0') {
        return Err(ConfigError::Validation(format!(
            "`{field}` must not contain NUL bytes"
        )));
    }
    Ok(())
}

fn derive_runs_dir(checkpoint: &Path) -> PathBuf {
    match checkpoint.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.join("runs"),
        _ => PathBuf::from("runs"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use tempfile::NamedTempFile;

    #[test]
    fn parses_defaults_and_minimal_config() {
        let cfg = Config::from_toml_str("").unwrap();
        assert_eq!(cfg.log_level, LogLevel::Info);
        assert_eq!(cfg.scheduler.poll_interval, DEFAULT_POLL_INTERVAL);
        assert_eq!(cfg.scheduler.concurrent_limit, DEFAULT_CONCURRENT_LIMIT);
        assert_eq!(cfg.scheduler.checkpoint, None);
        assert_eq!(cfg.metrics.listen, vec![DEFAULT_METRICS_LISTEN]);
        assert_eq!(cfg.api.public.listen, vec![DEFAULT_PUBLIC_API_LISTEN]);
        assert!(cfg.api.admin.listen.is_empty());
        assert_eq!(cfg.api.admin.unix_socket, None);
        assert_eq!(cfg.executor.backend, Backend::Local);
        assert_eq!(
            cfg.executor.systemd.unit_template,
            DEFAULT_SYSTEMD_UNIT_TEMPLATE
        );
        assert_eq!(cfg.executor.systemd.slice, DEFAULT_SYSTEMD_SLICE);
        assert_eq!(cfg.executor.systemd.runs_dir, None);
        assert!(!cfg.executor.systemd.stop_on_exit);
        assert_eq!(
            cfg.executor.systemd.record_missing_grace,
            DEFAULT_RECORD_MISSING_GRACE
        );
        assert!(cfg.repos.is_empty());
    }

    #[test]
    fn parses_string_log_levels_and_rejects_legacy_integers() {
        for (raw, expected) in [
            ("error", LogLevel::Error),
            ("warn", LogLevel::Warn),
            ("info", LogLevel::Info),
            ("debug", LogLevel::Debug),
            ("trace", LogLevel::Trace),
        ] {
            let cfg = Config::from_toml_str(&format!(r#"log_level = "{raw}""#)).unwrap();
            assert_eq!(cfg.log_level, expected);
        }
        assert!(Config::from_toml_str("log_level = 4").is_err());
        assert!(Config::from_toml_str("log_level = 0").is_err());
        assert!(Config::from_toml_str(r#"log_level = "verbose""#).is_err());
    }

    #[test]
    fn parses_listen_string_or_list_and_api_defaults() {
        // Admin-only config suppresses implicit default `:7001` on `api.public.listen`.
        let admin_only = Config::from_toml_str(
            r#"
[metrics]
listen = []

[api.admin]
listen = ":7001"
"#,
        )
        .unwrap();
        assert!(admin_only.metrics.listen.is_empty());
        assert!(admin_only.api.public.listen.is_empty());
        assert_eq!(admin_only.api.admin.listen, vec![":7001"]);

        // List form works for all listen fields.
        let lists = Config::from_toml_str(
            r#"
[metrics]
listen = ["127.0.0.1:8081", "172.31.0.1:8081"]

[api.public]
listen = ["172.31.0.1:7001"]

[api.admin]
unix_socket = "/run/sisyphus/sisyphus.sock"
listen = ["127.0.0.1:7002"]
"#,
        )
        .unwrap();
        assert_eq!(
            lists.metrics.listen,
            vec!["127.0.0.1:8081", "172.31.0.1:8081"]
        );
        assert_eq!(lists.api.public.listen, vec!["172.31.0.1:7001"]);
        assert_eq!(lists.api.admin.listen, vec!["127.0.0.1:7002"]);
        assert_eq!(
            lists.api.admin.unix_socket,
            Some(PathBuf::from("/run/sisyphus/sisyphus.sock"))
        );

        // Reject empty strings inside listen.
        assert!(Config::from_toml_str("[metrics]\nlisten = \"\"").is_err());
        assert!(Config::from_toml_str("[api.public]\nlisten = [\"  \"]").is_err());
    }

    #[test]
    fn resolves_three_layer_overlay_and_preserves_repo_order() {
        let toml = r#"
log_level = "debug"

[scheduler]
poll_interval = "15s"
concurrent_limit = 8
checkpoint = "/var/lib/mirror/sisyphus/checkpoint.json"

[defaults.sync]
type = "shell_script"
retry = 5
retry_interval = "1min"
env = { base = "from-default", shared = "default", keep = 2, flag = true }

[defaults.serve]
mode = "default"
no_redir_http = true
strip_prefix = true
show_hidden = true
extra_directives = ["default_a", "default_b"]

[presets.sync.p1]
script = "/worker-script/rsync.sh"
retry = 4
env = { shared = "p1", p1_only = 10, flag = true }

[presets.sync.p2]
retry = 3
env = { shared = "p2", p2_only = 1.5, flag = false }

[presets.serve.s1]
mode = "rsync_gateway"
s3_bucket = "bucket-1"
no_redir_http = false
extra_directives = ["s1_dir"]

[presets.serve.s2]
show_hidden = "/.well-known/*"

[repos."z/demo".sync]
presets = ["p1", "p2"]
interval = "1h"
path = "/srv/mirror/z/demo"
source = "rsync://example.com/demo"
rlimit_mem = "512MiB"
env = { keep = 4, repo_only = "ok" }

[repos."z/demo".serve]
presets = ["s1", "s2"]
strip_prefix = false
extra_directives = []

[repos."z/demo".mirrorz]
url = "/demo-custom"

[repos."a.second".sync]
type = "external"
"#;

        let cfg = Config::from_toml_str(toml).unwrap();
        assert_eq!(cfg.scheduler.poll_interval, TimeSpan::from_secs(15));
        assert_eq!(cfg.repos.len(), 2);
        // Declaration order is preserved (z/demo before a.second, not alphabetical).
        assert_eq!(cfg.repos[0].name, "z/demo");
        assert_eq!(cfg.repos[1].name, "a.second");

        let repo = &cfg.repos[0];
        assert!(!repo.disabled);
        assert!(!repo.hidden);

        // Sync overlay: defaults -> p1 -> p2 -> repo
        assert_eq!(repo.sync.sync_type, SyncType::ShellScript);
        assert_eq!(repo.sync.script.as_deref(), Some("/worker-script/rsync.sh"));
        assert_eq!(repo.sync.interval, Some(SyncInterval::from_secs(3600)));
        assert_eq!(repo.sync.retry, Some(3));
        assert_eq!(repo.sync.retry_interval, Some(TimeSpan::from_secs(60)));
        assert_eq!(repo.sync.rlimit_mem.as_deref(), Some("512MiB"));
        assert_eq!(repo.sync.rlimit_mem_bytes, Some(512 * 1024 * 1024));
        assert_eq!(repo.sync.path.as_deref(), Some("/srv/mirror/z/demo"));
        assert_eq!(
            repo.sync.env.get("base"),
            Some(&ScalarValue::Str("from-default".to_owned()))
        );
        assert_eq!(
            repo.sync.env.get("shared"),
            Some(&ScalarValue::Str("p2".to_owned()))
        );
        assert_eq!(repo.sync.env.get("keep"), Some(&ScalarValue::Int(4)));
        assert_eq!(repo.sync.env.get("p1_only"), Some(&ScalarValue::Int(10)));
        assert_eq!(repo.sync.env.get("p2_only"), Some(&ScalarValue::Float(1.5)));
        assert_eq!(repo.sync.env.get("flag"), Some(&ScalarValue::Bool(false)));
        assert_eq!(repo.sync.env.get("flag").unwrap().to_env_value(), None);
        assert_eq!(
            repo.sync.env.get("repo_only"),
            Some(&ScalarValue::Str("ok".to_owned()))
        );

        // Serve overlay: defaults -> s1 -> s2 -> repo
        assert_eq!(repo.serve.mode, ServeMode::RsyncGateway);
        assert_eq!(repo.serve.path.as_deref(), Some("/srv/mirror/z/demo"));
        assert_eq!(repo.serve.s3_bucket.as_deref(), Some("bucket-1"));
        assert!(!repo.serve.no_redir_http);
        assert!(!repo.serve.strip_prefix);
        assert_eq!(
            repo.serve.show_hidden,
            ShowHidden::Path("/.well-known/*".to_owned())
        );
        assert!(repo.serve.extra_directives.is_empty());
        assert_eq!(repo.mirrorz.url.as_deref(), Some("/demo-custom"));
        assert_eq!(repo.mirrorz.link_to, None);

        // Derived runs_dir from scheduler.checkpoint
        assert_eq!(
            cfg.executor.systemd.runs_dir,
            Some(PathBuf::from("/var/lib/mirror/sisyphus/runs"))
        );

        // JSON parity export works and contains expected fields
        let json = serde_json::to_value(cfg.resolved_repos_view()).unwrap();
        assert_eq!(json["repos"][0]["name"], "z/demo");
        assert_eq!(json["repos"][0]["sync"]["type"], "shell_script");
        assert_eq!(json["repos"][0]["serve"]["path"], "/srv/mirror/z/demo");
        assert_eq!(json["repos"][0]["serve"]["mode"], "rsync_gateway");
        assert_eq!(json["repos"][0]["mirrorz"]["url"], "/demo-custom");
        assert_eq!(json["repos"][0]["hidden"], false);
        assert_eq!(json["repos"][0]["disabled"], false);
    }

    #[test]
    fn serve_path_explicit_overrides_sync_path() {
        let toml = r#"
[repos.custom-serve-path.sync]
type = "shell_script"
script = "/worker-script/test.sh"
interval = "1min"
path = "/srv/mirror/sync-dir"

[repos.custom-serve-path.serve]
path = "/srv/mirror/serve-dir"
"#;
        let cfg = Config::from_toml_str(toml).unwrap();
        assert_eq!(
            cfg.repos[0].sync.path.as_deref(),
            Some("/srv/mirror/sync-dir")
        );
        assert_eq!(
            cfg.repos[0].serve.path.as_deref(),
            Some("/srv/mirror/serve-dir")
        );
    }

    #[test]
    fn shell_script_requires_script_and_interval_external_needs_neither() {
        let external_ok = r#"
[repos.ext]
disabled = true

[repos.ext.sync]
type = "external"
path = "/srv/mirror/ext"
"#;
        let cfg = Config::from_toml_str(external_ok).unwrap();
        assert_eq!(cfg.repos[0].sync.sync_type, SyncType::External);
        assert_eq!(cfg.repos[0].sync.script, None);
        assert_eq!(cfg.repos[0].sync.interval, None);
        assert_eq!(cfg.repos[0].serve.path.as_deref(), Some("/srv/mirror/ext"));

        let missing_script = r#"
[repos.bad1.sync]
type = "shell_script"
interval = "1min"
"#;
        assert!(Config::from_toml_str(missing_script).is_err());

        let missing_interval = r#"
[repos.bad2.sync]
type = "shell_script"
script = "/worker-script/a.sh"
"#;
        assert!(Config::from_toml_str(missing_interval).is_err());

        let zero_interval = r#"
[repos.bad3.sync]
type = "shell_script"
script = "/worker-script/a.sh"
interval = "0s"
"#;
        assert!(Config::from_toml_str(zero_interval).is_err());
    }

    #[test]
    fn parses_systemd_time_spans_calendar_events_and_rejects_legacy_integers() {
        let toml = r#"
[scheduler]
poll_interval = "10s"

[executor.systemd]
record_missing_grace = "1min 30s"

[defaults.sync]
type = "shell_script"
retry_interval = "45s"

[repos.timespan-repo.sync]
script = "/worker-script/a.sh"
interval = "6h"

[repos.calendar-repo.sync]
script = "/worker-script/b.sh"
interval = "daily UTC"
retry_interval = "0s"

[repos.unitless-str-repo.sync]
script = "/worker-script/c.sh"
interval = "3600"
retry_interval = "60"
"#;
        let cfg = Config::from_toml_str(toml).unwrap();
        assert_eq!(cfg.scheduler.poll_interval, TimeSpan::from_secs(10));
        assert_eq!(
            cfg.executor.systemd.record_missing_grace,
            TimeSpan::from_secs(90)
        );
        assert_eq!(
            cfg.repos[0].sync.interval,
            Some(SyncInterval::from_secs(21_600))
        );
        assert_eq!(
            cfg.repos[0].sync.retry_interval,
            Some(TimeSpan::from_secs(45))
        );
        assert_eq!(
            cfg.repos[1].sync.interval.as_ref().map(ToString::to_string),
            Some("*-*-* 00:00:00 UTC".to_owned())
        );
        assert_eq!(cfg.repos[1].sync.retry_interval, Some(TimeSpan::ZERO));
        assert_eq!(
            cfg.repos[2].sync.interval,
            Some(SyncInterval::from_secs(3600))
        );
        assert_eq!(
            cfg.repos[2].sync.retry_interval,
            Some(TimeSpan::from_secs(60))
        );

        // Legacy TOML integers, calendar expressions in non-sync fields, and zero values are rejected.
        for bad in [
            r#"[scheduler]
poll_interval = 10"#,
            r#"[scheduler]
poll_interval = "daily""#,
            r#"[scheduler]
poll_interval = "0s""#,
            r#"[executor.systemd]
record_missing_grace = 30"#,
            r#"[executor.systemd]
record_missing_grace = "daily""#,
            r#"[executor.systemd]
record_missing_grace = "0s""#,
            r#"[defaults.sync]
retry_interval = 60"#,
            r#"[defaults.sync]
retry_interval = "daily""#,
            r#"[presets.sync.unused]
interval = "0s""#,
            r#"[repos.legacy-int.sync]
type = "shell_script"
script = "/bin/true"
interval = 3600"#,
            r#"[repos.bad-cal.sync]
type = "shell_script"
script = "/bin/true"
interval = "*/6:00""#,
        ] {
            assert!(
                Config::from_toml_str(bad).is_err(),
                "expected error for {bad:?}"
            );
        }
    }

    #[test]
    fn rejects_unknown_and_legacy_fields_with_path() {
        for legacy in [
            "unknown_top = 1",
            r#"interval = "10s""#,
            "concurrent_limit = 5",
            r#"checkpoint = "/data/checkpoint.json""#,
            r#"exporter_address = ":8081""#,
            r#"[json_api]
address = ":7001""#,
            r#"[executor.systemd]
metrics_poll_interval = "15s""#,
            r#"[[repos]]
name = "a"
[repos.sync]
type = "external""#,
            r#"[repos.a]
name = "a"
[repos.a.sync]
type = "external""#,
        ] {
            let err = Config::from_toml_str(legacy).unwrap_err();
            assert!(
                matches!(err, ConfigError::Schema { .. }),
                "expected Schema error for {legacy:?}, got {err:?}"
            );
        }

        let bad_repo_field = r#"
[repos.a]
typo_field = true
[repos.a.sync]
type = "external"
"#;
        let err = Config::from_toml_str(bad_repo_field).unwrap_err();
        match err {
            ConfigError::Schema { path, .. } => assert!(path.contains("repos"), "path={path}"),
            other => panic!("expected Schema error, got {other:?}"),
        }

        let bad_preset_field = r#"
[presets.sync.p1]
presets = ["nested_disallowed"]
"#;
        assert!(matches!(
            Config::from_toml_str(bad_preset_field).unwrap_err(),
            ConfigError::Schema { .. }
        ));
    }

    #[test]
    fn rejects_unknown_preset_and_duplicate_or_blank_repo_name() {
        let unknown_sync_preset = r#"
[repos.a.sync]
type = "external"
presets = ["does_not_exist"]
"#;
        assert!(matches!(
            Config::from_toml_str(unknown_sync_preset).unwrap_err(),
            ConfigError::Validation(_)
        ));

        let unknown_serve_preset = r#"
[repos.a.sync]
type = "external"
[repos.a.serve]
presets = ["missing_serve"]
"#;
        assert!(matches!(
            Config::from_toml_str(unknown_serve_preset).unwrap_err(),
            ConfigError::Validation(_)
        ));

        let duplicate = r#"
[repos.dup.sync]
type = "external"
[repos.dup.sync]
type = "external"
"#;
        assert!(Config::from_toml_str(duplicate).is_err());

        let blank_name = r#"
[repos."   ".sync]
type = "external"
"#;
        assert!(matches!(
            Config::from_toml_str(blank_name).unwrap_err(),
            ConfigError::Validation(_)
        ));
    }

    #[test]
    fn rejects_reserved_and_invalid_env_keys_and_non_scalar_values() {
        for reserved in RESERVED_ENV_KEYS {
            let toml = format!(
                r#"
[repos.a.sync]
type = "external"
env = {{ {reserved} = "x" }}
"#
            );
            assert!(
                matches!(
                    Config::from_toml_str(&toml).unwrap_err(),
                    ConfigError::Validation(_)
                ),
                "expected reserved key {reserved:?} to fail"
            );
        }

        for bad_key in ["\"\"", "\"1abc\"", "\"foo-bar\"", "\"a b\"", "\"a=b\""] {
            let toml = format!(
                r#"
[repos.a.sync]
type = "external"
[repos.a.sync.env]
{bad_key} = "x"
"#
            );
            assert!(
                Config::from_toml_str(&toml).is_err(),
                "expected invalid key {bad_key} to fail"
            );
        }

        for bad_val in [
            "{ nested = 1 }",
            "[1, 2]",
            "2025-01-01",
            "nan",
            "inf",
            "-inf",
            r#""abc\u0000def""#,
        ] {
            let toml = format!(
                r#"
[repos.a.sync]
type = "external"
[repos.a.sync.env]
foo = {bad_val}
"#
            );
            assert!(
                Config::from_toml_str(&toml).is_err(),
                "expected invalid env value {bad_val} to fail"
            );
        }
    }

    #[test]
    fn rejects_nul_in_strings_and_invalid_systemd_config() {
        let nul_name = r#"
[repos."a\u0000b".sync]
type = "external"
"#;
        assert!(Config::from_toml_str(nul_name).is_err());

        let bad_template = r#"
[executor]
backend = "systemd"
[executor.systemd]
unit_template = "sisyphus-%n@.service"
runs_dir = "/tmp/runs"
"#;
        assert!(matches!(
            Config::from_toml_str(bad_template).unwrap_err(),
            ConfigError::SystemdNaming(_)
        ));

        let missing_runs_dir = r#"
[executor]
backend = "systemd"
"#;
        assert!(matches!(
            Config::from_toml_str(missing_runs_dir).unwrap_err(),
            ConfigError::Validation(_)
        ));
    }

    #[test]
    fn load_file_applies_cli_overrides() {
        let mut file = NamedTempFile::new().unwrap();
        writeln!(
            file,
            r#"
[scheduler]
poll_interval = "10s"

[executor]
backend = "local"

[repos.test.sync]
type = "shell_script"
script = "/worker-script/test.sh"
interval = "1h"
"#
        )
        .unwrap();

        let overrides = CliOverrides {
            log_level: Some(LogLevel::Warn),
            checkpoint: Some(PathBuf::from("/var/lib/mirror/sisyphus/checkpoint.json")),
            backend: Some(Backend::Systemd),
            systemd_template: Some("sisyphus-sync-test@.service".to_owned()),
            systemd_slice: Some("sisyphus-sync-test.slice".to_owned()),
            runs_dir: None, // should derive from overridden checkpoint
            metrics_listen: Some(vec!["127.0.0.1:8081".to_owned()]),
            public_api_listen: Some(vec!["127.0.0.1:7001".to_owned()]),
            admin_api_listen: None,
            admin_unix_socket: Some(PathBuf::from("/run/sisyphus/admin.sock")),
        };

        let cfg = Config::load_file(file.path(), &overrides).unwrap();
        assert_eq!(cfg.log_level, LogLevel::Warn);
        assert_eq!(cfg.executor.backend, Backend::Systemd);
        assert_eq!(
            cfg.executor.systemd.unit_template,
            "sisyphus-sync-test@.service"
        );
        assert_eq!(cfg.executor.systemd.slice, "sisyphus-sync-test.slice");
        assert_eq!(
            cfg.executor.systemd.runs_dir,
            Some(PathBuf::from("/var/lib/mirror/sisyphus/runs"))
        );
        assert_eq!(cfg.api.public.listen, vec!["127.0.0.1:7001"]);
        assert!(cfg.api.admin.listen.is_empty());
        assert_eq!(
            cfg.api.admin.unix_socket,
            Some(PathBuf::from("/run/sisyphus/admin.sock"))
        );
        assert_eq!(cfg.metrics.listen, vec!["127.0.0.1:8081"]);
    }

    #[test]
    fn collects_declared_storage_paths_including_defaults_and_unused_presets() {
        let toml = r#"
[defaults.sync]
path = "/srv/default-sync"
env = { mirror_path = "/srv/default-mirror", tmp_path = "/srv/default-tmp" }

[defaults.serve]
path = "/srv/default-serve"

[presets.sync.unused_sync]
path = "/srv/unused-sync"
env = { apt_mirror_path = "/srv/unused-apt" }

[presets.serve.unused_serve]
path = "/srv/unused-serve"

[repos.alpha.sync]
type = "shell_script"
script = "/worker-script/test.sh"
interval = "1min"
path = "/srv/alpha-sync"
env = { mirror_path = "/srv/alpha-mirror", apt_mirror_path = "/srv/alpha-apt", tmp_path = "/srv/alpha-tmp", other = "ignored" }

[repos.alpha.serve]
path = "/srv/alpha-serve"
"#;

        let cfg = Config::from_toml_str(toml).unwrap();
        let expected = vec![
            DeclaredStoragePath {
                field: "defaults.sync.path".to_owned(),
                path: "/srv/default-sync".to_owned(),
            },
            DeclaredStoragePath {
                field: "defaults.sync.env.mirror_path".to_owned(),
                path: "/srv/default-mirror".to_owned(),
            },
            DeclaredStoragePath {
                field: "defaults.sync.env.tmp_path".to_owned(),
                path: "/srv/default-tmp".to_owned(),
            },
            DeclaredStoragePath {
                field: "defaults.serve.path".to_owned(),
                path: "/srv/default-serve".to_owned(),
            },
            DeclaredStoragePath {
                field: "presets.sync.unused_sync.path".to_owned(),
                path: "/srv/unused-sync".to_owned(),
            },
            DeclaredStoragePath {
                field: "presets.sync.unused_sync.env.apt_mirror_path".to_owned(),
                path: "/srv/unused-apt".to_owned(),
            },
            DeclaredStoragePath {
                field: "presets.serve.unused_serve.path".to_owned(),
                path: "/srv/unused-serve".to_owned(),
            },
            DeclaredStoragePath {
                field: "repos.alpha.sync.path".to_owned(),
                path: "/srv/alpha-sync".to_owned(),
            },
            DeclaredStoragePath {
                field: "repos.alpha.sync.env.mirror_path".to_owned(),
                path: "/srv/alpha-mirror".to_owned(),
            },
            DeclaredStoragePath {
                field: "repos.alpha.sync.env.apt_mirror_path".to_owned(),
                path: "/srv/alpha-apt".to_owned(),
            },
            DeclaredStoragePath {
                field: "repos.alpha.sync.env.tmp_path".to_owned(),
                path: "/srv/alpha-tmp".to_owned(),
            },
            DeclaredStoragePath {
                field: "repos.alpha.serve.path".to_owned(),
                path: "/srv/alpha-serve".to_owned(),
            },
        ];
        assert_eq!(cfg.declared_storage_paths, expected);

        let serialized = serde_json::to_value(&cfg).unwrap();
        assert_eq!(
            serialized["declared_storage_paths"]
                .as_array()
                .unwrap()
                .len(),
            expected.len()
        );
        assert_eq!(
            serialized["declared_storage_paths"][4]["field"],
            "presets.sync.unused_sync.path"
        );
        assert_eq!(
            serialized["declared_storage_paths"][4]["path"],
            "/srv/unused-sync"
        );
    }

    #[test]
    fn rejects_non_string_storage_env_values() {
        for case in [
            r#"[defaults.sync.env]
mirror_path = true
"#,
            r#"[presets.sync.unused.env]
apt_mirror_path = 123
"#,
            r#"[repos.a.sync]
type = "external"
env = { tmp_path = false }
"#,
            r#"[repos.b.sync]
type = "external"
env = { mirror_path = 1.5 }
"#,
        ] {
            let err = Config::from_toml_str(case).unwrap_err();
            assert!(
                matches!(err, ConfigError::Validation(_)),
                "expected Validation error for {case:?}, got {err:?}"
            );
        }
    }
}
