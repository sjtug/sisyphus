pub(crate) mod raw;
pub mod size;
pub(crate) mod template;
pub mod time;

use std::collections::{BTreeMap, HashSet};
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};

use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::systemd::{NamingError, unit_name, validate_template};

use self::raw::{
    MirrorzLayer, Patch, RawConfig, RawRepoConfig, RawRuntimeConfig, RawTemplateConfig, ServeLayer,
    SyncLayer, parse_kdl_into,
};
pub use self::size::{SizeParseError, parse_human_size};
use self::template::{
    ResolvedTemplateChain, instantiate_mirrorz_layer, instantiate_serve_layer,
    instantiate_sync_layer, interpolate_scoped_str, resolve_template_chains,
    substitute_template_str,
};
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
pub const DEFAULT_MAX_ATTEMPTS: u32 = 3;
pub const DEFAULT_RETRY_INTERVAL: TimeSpan = TimeSpan::from_secs(3);

pub const RESERVED_ENV_KEYS: &[&str] = &["name", "path", "source", "config_json"];
pub const STORAGE_ENV_KEYS: &[&str] = &["apt_mirror_path", "tmp_path", "state_dir"];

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

    #[error("KDL syntax error in {source_name}: {message}")]
    KdlSyntax {
        source_name: String,
        message: String,
    },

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
    Command,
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

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(untagged)]
pub enum ScalarValue {
    Bool(bool),
    Int(i64),
    Float(f64),
    Str(String),
}

impl ScalarValue {
    /// Renders a scalar value for `SISYPHUS_<key>` environment export:
    /// - `true` -> `"1"`
    /// - `false` -> `"0"`
    /// - integers / finite floats -> decimal string
    /// - strings -> verbatim
    pub fn to_env_value(&self) -> String {
        match self {
            ScalarValue::Bool(true) => "1".to_owned(),
            ScalarValue::Bool(false) => "0".to_owned(),
            ScalarValue::Int(v) => v.to_string(),
            ScalarValue::Float(v) => v.to_string(),
            ScalarValue::Str(s) => s.clone(),
        }
    }
}

impl fmt::Display for ScalarValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ScalarValue::Bool(b) => write!(f, "{b}"),
            ScalarValue::Int(i) => write!(f, "{i}"),
            ScalarValue::Float(fl) => write!(f, "{fl}"),
            ScalarValue::Str(s) => write!(f, "{s}"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct MirrorzConfig {
    pub publish: bool,
    pub upstream: Option<String>,
    pub url: Option<String>,
    pub link_to: Option<String>,
}

impl Default for MirrorzConfig {
    fn default() -> Self {
        Self {
            publish: true,
            upstream: None,
            url: None,
            link_to: None,
        }
    }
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
    pub enabled: bool,
    pub script: Option<String>,
    pub args: Vec<String>,
    pub interval: Option<SyncInterval>,
    pub timeout: Option<TimeSpan>,
    pub max_attempts: Option<u32>,
    pub retry_interval: Option<TimeSpan>,
    pub rlimit_mem: Option<String>,
    #[serde(skip_serializing)]
    pub rlimit_mem_bytes: Option<u64>,
    pub source: Option<String>,
    pub path: Option<String>,
    pub env: BTreeMap<String, ScalarValue>,
}

impl ResolvedSyncConfig {
    pub fn effective_max_attempts(&self) -> u32 {
        self.max_attempts.unwrap_or(DEFAULT_MAX_ATTEMPTS).max(1)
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
    pub fn from_kdl_str(input: &str) -> Result<Self, ConfigError> {
        Self::from_kdl_str_with_overrides(input, &CliOverrides::default())
    }

    pub fn from_kdl_str_with_overrides(
        input: &str,
        overrides: &CliOverrides,
    ) -> Result<Self, ConfigError> {
        let mut raw = RawConfig::default();
        parse_kdl_into("<inline>", input, &mut raw)?;
        resolve_and_validate(raw, overrides)
    }

    pub fn load_file(
        path: impl AsRef<Path>,
        overrides: &CliOverrides,
    ) -> Result<Self, ConfigError> {
        Self::load_files(&[path.as_ref()], overrides)
    }

    pub fn load_files<P: AsRef<Path>>(
        paths: &[P],
        overrides: &CliOverrides,
    ) -> Result<Self, ConfigError> {
        if paths.is_empty() {
            return Err(ConfigError::Validation(
                "at least one configuration file path is required".to_owned(),
            ));
        }
        let mut raw = RawConfig::default();
        for path in paths {
            let p = path.as_ref();
            let content = fs::read_to_string(p).map_err(|source| ConfigError::Io {
                path: p.to_path_buf(),
                source,
            })?;
            let label = p.display().to_string();
            parse_kdl_into(&label, &content, &mut raw)?;
        }
        resolve_and_validate(raw, overrides)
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

/// Resolve runtime settings before catalog resolution, including CLI overrides.
pub(crate) fn resolve_runtime(raw: RawRuntimeConfig, overrides: &CliOverrides) -> Config {
    let log_level = overrides
        .log_level
        .or(raw.log_level)
        .unwrap_or(LogLevel::Info);

    let poll_interval = raw.scheduler.poll_interval.unwrap_or(DEFAULT_POLL_INTERVAL);
    let concurrent_limit = raw
        .scheduler
        .concurrent_limit
        .unwrap_or(DEFAULT_CONCURRENT_LIMIT);
    let mut checkpoint = None;
    if let Some(patch) = raw.scheduler.checkpoint {
        patch.apply_to(&mut checkpoint);
    }
    if let Some(cp) = &overrides.checkpoint {
        checkpoint = Some(cp.clone());
    }

    let metrics_listen = overrides
        .metrics_listen
        .clone()
        .or(raw.metrics.listen)
        .unwrap_or_else(|| vec![DEFAULT_METRICS_LISTEN.to_owned()]);

    let admin_listen = overrides
        .admin_api_listen
        .clone()
        .or(raw.api.admin.listen)
        .unwrap_or_default();

    let mut admin_unix_socket = None;
    if let Some(patch) = raw.api.admin.unix_socket {
        patch.apply_to(&mut admin_unix_socket);
    }
    if let Some(sock) = &overrides.admin_unix_socket {
        admin_unix_socket = Some(sock.clone());
    }

    let public_listen = if let Some(addrs) = &overrides.public_api_listen {
        addrs.clone()
    } else if let Some(addrs) = raw.api.public.listen {
        addrs
    } else if !admin_listen.is_empty() || admin_unix_socket.is_some() {
        Vec::new()
    } else {
        vec![DEFAULT_PUBLIC_API_LISTEN.to_owned()]
    };

    let backend = overrides
        .backend
        .or(raw.executor.backend)
        .unwrap_or(Backend::Local);

    let unit_template = overrides
        .systemd_template
        .clone()
        .or(raw.executor.systemd.unit_template)
        .unwrap_or_else(|| DEFAULT_SYSTEMD_UNIT_TEMPLATE.to_owned());

    let slice = overrides
        .systemd_slice
        .clone()
        .or(raw.executor.systemd.slice)
        .unwrap_or_else(|| DEFAULT_SYSTEMD_SLICE.to_owned());

    let mut runs_dir = None;
    if let Some(patch) = raw.executor.systemd.runs_dir {
        patch.apply_to(&mut runs_dir);
    }
    if let Some(dir) = &overrides.runs_dir {
        runs_dir = Some(dir.clone());
    }
    if runs_dir.is_none() {
        runs_dir = checkpoint.as_deref().map(derive_runs_dir);
    }

    let stop_on_exit = raw.executor.systemd.stop_on_exit.unwrap_or(false);

    let record_missing_grace = raw
        .executor
        .systemd
        .record_missing_grace
        .unwrap_or(DEFAULT_RECORD_MISSING_GRACE);

    Config {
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
        repos: Vec::new(),
        declared_storage_paths: Vec::new(),
    }
}

/// The CLI returns the first error; editors can report all invalid runtime fields.
pub(crate) fn runtime_errors(config: &Config) -> impl Iterator<Item = (&'static str, ConfigError)> {
    fn check(
        field: &'static str,
        validate: impl FnOnce(&str) -> Result<(), ConfigError>,
    ) -> Option<(&'static str, ConfigError)> {
        validate(field).err().map(|err| (field, err))
    }

    fn positive(field: &str, zero: bool) -> Result<(), ConfigError> {
        if zero {
            return Err(ConfigError::Validation(format!("`{field}` must be > 0")));
        }
        Ok(())
    }

    let scheduler = &config.scheduler;
    let systemd = &config.executor.systemd;
    let admin = &config.api.admin;
    [
        check("scheduler.poll-interval", |field| {
            positive(field, scheduler.poll_interval.is_zero())
        }),
        check("scheduler.concurrent-limit", |field| {
            positive(field, scheduler.concurrent_limit == 0)
        }),
        check("scheduler.checkpoint", |field| {
            match &scheduler.checkpoint {
                Some(cp) => validate_path(field, cp),
                None if config.executor.backend == Backend::Systemd => {
                    Err(ConfigError::Validation(
                        "`scheduler.checkpoint` must be set when `executor` backend is `systemd`"
                            .to_owned(),
                    ))
                }
                None => Ok(()),
            }
        }),
        check("metrics.listen", |field| {
            validate_listen_addrs(field, &config.metrics.listen)
        }),
        check("api.admin.listen", |field| {
            validate_listen_addrs(field, &admin.listen)
        }),
        check("api.admin.unix-socket", |field| {
            admin
                .unix_socket
                .as_deref()
                .map_or(Ok(()), |p| validate_path(field, p))
        }),
        check("api.public.listen", |field| {
            validate_listen_addrs(field, &config.api.public.listen)
        }),
        check("executor.unit-template", |field| {
            reject_nul(field, &systemd.unit_template)?;
            validate_template(&systemd.unit_template)?;
            Ok(())
        }),
        check("executor.slice", |_| validate_slice(&systemd.slice)),
        check("executor.runs-dir", |field| {
            systemd
                .runs_dir
                .as_deref()
                .map_or(Ok(()), |p| validate_path(field, p))
        }),
        check("executor.record-missing-grace", |field| {
            positive(field, systemd.record_missing_grace.is_zero())
        }),
    ]
    .into_iter()
    .flatten()
}

fn resolve_and_validate(raw: RawConfig, overrides: &CliOverrides) -> Result<Config, ConfigError> {
    let runtime = resolve_runtime(raw.runtime, overrides);
    if let Some((_, err)) = runtime_errors(&runtime).next() {
        return Err(err);
    }

    // Validate defaults upfront.
    validate_raw_sync_layer("defaults.sync", &raw.defaults.sync, false)?;
    validate_raw_serve_layer("defaults.serve", &raw.defaults.serve)?;
    validate_raw_mirrorz_layer("defaults.mirrorz", &raw.defaults.mirrorz)?;

    // Validate all declared templates upfront (even unused ones).
    let template_chains = resolve_template_chains(&raw.templates)?;
    for (tpl_name, tpl) in &raw.templates {
        reject_nul("template name", tpl_name)?;
        validate_raw_sync_layer(&format!("template {tpl_name:?}.sync"), &tpl.sync, true)?;
        validate_raw_serve_layer(&format!("template {tpl_name:?}.serve"), &tpl.serve)?;
        validate_raw_mirrorz_layer(&format!("template {tpl_name:?}.mirrorz"), &tpl.mirrorz)?;
    }

    let mut declared_storage_paths = Vec::new();
    collect_raw_storage_paths(
        "defaults",
        &raw.defaults.sync,
        &raw.defaults.serve,
        &mut declared_storage_paths,
    );
    for (tpl_name, tpl) in &raw.templates {
        collect_raw_storage_paths(
            &format!("templates.{tpl_name}"),
            &tpl.sync,
            &tpl.serve,
            &mut declared_storage_paths,
        );
    }

    let mut resolved_repos = Vec::with_capacity(raw.repos.len());
    for (name, repo) in raw.repos {
        let resolved = resolve_repo(
            name,
            repo,
            &raw.defaults.sync,
            &raw.defaults.serve,
            &raw.defaults.mirrorz,
            &raw.templates,
            &template_chains,
            runtime.executor.backend,
            &runtime.executor.systemd.unit_template,
            &mut declared_storage_paths,
        )?;
        resolved_repos.push(resolved);
    }

    validate_mirrorz_links(&resolved_repos)?;

    Ok(Config {
        repos: resolved_repos,
        declared_storage_paths,
        ..runtime
    })
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn resolve_repo(
    name: String,
    repo: RawRepoConfig,
    default_sync: &SyncLayer,
    default_serve: &ServeLayer,
    default_mirrorz: &MirrorzLayer,
    templates: &IndexMap<String, RawTemplateConfig>,
    template_chains: &IndexMap<String, ResolvedTemplateChain>,
    backend: Backend,
    unit_template: &str,
    declared_storage_paths: &mut Vec<DeclaredStoragePath>,
) -> Result<ResolvedRepo, ConfigError> {
    validate_repo_name(&name)?;
    if backend == Backend::Systemd {
        unit_name(unit_template, &name)?;
    }

    let repo_ctx = format!("repo {name:?}");
    let sync_ctx = format!("{repo_ctx}.sync");
    let serve_ctx = format!("{repo_ctx}.serve");
    let mirrorz_ctx = format!("{repo_ctx}.mirrorz");

    // Instantiate template chain if this repo carries a `(<template>)` type annotation.
    let mut instantiated_sync = SyncLayer::default();
    let mut instantiated_serve = ServeLayer::default();
    let mut instantiated_mirrorz = MirrorzLayer::default();

    if let Some(tpl_name) = &repo.template {
        let chain_info = template_chains.get(tpl_name).ok_or_else(|| {
            ConfigError::Validation(format!(
                "{repo_ctx} references unknown template {tpl_name:?}"
            ))
        })?;

        // Reject unknown parameters passed on the repo node.
        for key in repo.template_params.keys() {
            if !chain_info.params.contains_key(key) {
                return Err(ConfigError::Validation(format!(
                    "{repo_ctx} passes undeclared parameter {key:?} for template {tpl_name:?}"
                )));
            }
        }

        // Bind `name` + all declared parameters (evaluating `{name}` in defaults).
        let mut vars = BTreeMap::new();
        vars.insert("name".to_owned(), name.clone());
        let name_only = BTreeMap::from([("name".to_owned(), name.clone())]);

        for (pname, default_val) in &chain_info.params {
            let bound = if let Some(provided) = repo.template_params.get(pname) {
                reject_nul(&format!("{repo_ctx} param {pname:?}"), provided)?;
                provided.clone()
            } else if let Some(def) = default_val {
                substitute_template_str(
                    &format!("{repo_ctx} template {tpl_name:?} param {pname:?} default"),
                    def,
                    &name_only,
                    false,
                    false,
                )?
            } else {
                return Err(ConfigError::Validation(format!(
                    "{repo_ctx} using template {tpl_name:?} is missing required parameter {pname:?}"
                )));
            };
            vars.insert(pname.clone(), bound);
        }

        for ancestor in &chain_info.chain {
            let tpl = &templates[ancestor];
            let tctx = format!("{repo_ctx} (template {ancestor:?})");
            instantiated_sync.merge_from(instantiate_sync_layer(
                &format!("{tctx}.sync"),
                &tpl.sync,
                &vars,
            )?);
            instantiated_serve.merge_from(instantiate_serve_layer(
                &format!("{tctx}.serve"),
                &tpl.serve,
                &vars,
            )?);
            instantiated_mirrorz.merge_from(instantiate_mirrorz_layer(
                &format!("{tctx}.mirrorz"),
                &tpl.mirrorz,
                &vars,
            )?);
        }
    }

    // Determine whether this repo is `sync external` BEFORE attaching command-only defaults.
    let is_external = instantiated_sync.external || repo.sync.external;
    let resolved_sync = if is_external {
        let mut ext_check = instantiated_sync;
        ext_check.merge_from(repo.sync);
        if ext_check.has_command_fields() {
            return Err(ConfigError::Validation(format!(
                "{sync_ctx}: `sync external` cannot be combined with command sync fields"
            )));
        }
        ResolvedSyncConfig {
            sync_type: SyncType::External,
            enabled: true,
            script: None,
            args: Vec::new(),
            interval: None,
            timeout: None,
            max_attempts: None,
            retry_interval: None,
            rlimit_mem: None,
            rlimit_mem_bytes: None,
            source: None,
            path: None,
            env: BTreeMap::new(),
        }
    } else {
        let mut merged_sync = default_sync.clone();
        merged_sync.merge_from(instantiated_sync);
        merged_sync.merge_from(repo.sync);

        validate_raw_sync_layer(&sync_ctx, &merged_sync, false)?;

        let script = match merged_sync.script {
            Some(s) if !s.trim().is_empty() => s,
            _ => {
                return Err(ConfigError::Validation(format!(
                    "{sync_ctx}: requires a non-empty `script` (or `sync external`)"
                )));
            }
        };

        let interval_raw = merged_sync.interval.ok_or_else(|| {
            ConfigError::Validation(format!(
                "{sync_ctx}: command repository requires `interval`"
            ))
        })?;
        let interval = parse_sync_interval(&interval_raw)
            .map_err(|err| ConfigError::Validation(format!("{sync_ctx}.interval: {err}")))?;
        if let SyncInterval::TimeSpan(span) = &interval
            && span.is_zero()
        {
            return Err(ConfigError::Validation(format!(
                "{sync_ctx}.interval must be > 0"
            )));
        }

        let mut timeout_raw = None;
        if let Some(patch) = merged_sync.timeout {
            patch.apply_to(&mut timeout_raw);
        }
        let timeout = match timeout_raw {
            Some(raw_span) => {
                let span = parse_time_span(&raw_span)
                    .map_err(|err| ConfigError::Validation(format!("{sync_ctx}.timeout: {err}")))?;
                if span.is_zero() {
                    return Err(ConfigError::Validation(format!(
                        "{sync_ctx}.timeout must be > 0"
                    )));
                }
                Some(span)
            }
            None => None,
        };

        if let Some(0) = merged_sync.max_attempts {
            return Err(ConfigError::Validation(format!(
                "{sync_ctx}.max-attempts must be >= 1"
            )));
        }

        // A zero retry delay requests an immediate retry.
        let retry_interval = merged_sync
            .retry_interval
            .as_deref()
            .map(parse_time_span)
            .transpose()
            .map_err(|err| ConfigError::Validation(format!("{sync_ctx}.retry-interval: {err}")))?;

        let mut rlimit_mem = None;
        if let Some(patch) = merged_sync.rlimit_mem {
            patch.apply_to(&mut rlimit_mem);
        }
        let rlimit_mem_bytes = match rlimit_mem.as_deref() {
            Some(raw_size) => {
                Some(
                    parse_human_size(raw_size).map_err(|source| ConfigError::InvalidSize {
                        context: repo_ctx.clone(),
                        source,
                    })?,
                )
            }
            None => None,
        };

        let mut source = None;
        if let Some(patch) = merged_sync.source {
            patch.apply_to(&mut source);
        }

        let mut raw_sync_path = None;
        if let Some(patch) = merged_sync.path {
            patch.apply_to(&mut raw_sync_path);
        }
        let path = raw_sync_path
            .map(|p| {
                interpolate_scoped_str(&format!("{sync_ctx}.path"), &p, false, &name, None, None)
            })
            .transpose()?;

        // Resolve combined args + append_args, then apply Phase C interpolation.
        let mut combined_args = merged_sync.args.unwrap_or_default();
        combined_args.extend(merged_sync.append_args);
        let mut resolved_args = Vec::with_capacity(combined_args.len());
        for (idx, arg) in combined_args.into_iter().enumerate() {
            let expanded = interpolate_scoped_str(
                &format!("{sync_ctx}.args[{idx}]"),
                &arg,
                true,
                &name,
                source.as_deref(),
                path.as_deref(),
            )?;
            reject_nul(&format!("{sync_ctx}.args[{idx}]"), &expanded)?;
            resolved_args.push(expanded);
        }

        let mut env = BTreeMap::new();
        for (k, patch) in merged_sync.env {
            match patch {
                Patch::Set(v) => {
                    env.insert(k, v);
                }
                Patch::Clear => {
                    env.remove(&k);
                }
            }
        }

        collect_sync_storage_paths(
            &format!("repos.{name}.sync"),
            path.as_deref(),
            &env,
            declared_storage_paths,
        )?;

        ResolvedSyncConfig {
            sync_type: SyncType::Command,
            enabled: merged_sync.enabled.unwrap_or(true),
            script: Some(script),
            args: resolved_args,
            interval: Some(interval),
            timeout,
            max_attempts: merged_sync.max_attempts,
            retry_interval,
            rlimit_mem,
            rlimit_mem_bytes,
            source,
            path,
            env,
        }
    };

    // Merge serve: defaults.serve -> template.serve -> repo.serve
    let mut merged_serve = default_serve.clone();
    merged_serve.merge_from(instantiated_serve);
    merged_serve.merge_from(repo.serve);
    validate_raw_serve_layer(&serve_ctx, &merged_serve)?;

    let mut raw_serve_path = None;
    if let Some(patch) = merged_serve.path {
        patch.apply_to(&mut raw_serve_path);
    }
    let explicit_serve_path = raw_serve_path
        .map(|p| interpolate_scoped_str(&format!("{serve_ctx}.path"), &p, false, &name, None, None))
        .transpose()?;
    if let Some(p) = &explicit_serve_path {
        reject_nul(&format!("{serve_ctx}.path"), p)?;
    }

    let mut target = None;
    if let Some(patch) = merged_serve.target {
        patch.apply_to(&mut target);
    }
    let mut proxy_to = None;
    if let Some(patch) = merged_serve.proxy_to {
        patch.apply_to(&mut proxy_to);
    }
    let mut s3_bucket = None;
    if let Some(patch) = merged_serve.s3_bucket {
        patch.apply_to(&mut s3_bucket);
    }
    let mut subdomain = None;
    if let Some(patch) = merged_serve.subdomain {
        patch.apply_to(&mut subdomain);
    }

    let mode = merged_serve.mode.unwrap_or_default();
    validate_serve_mode_invariants(&serve_ctx, mode, target.as_deref(), proxy_to.as_deref())?;

    let effective_serve_path = explicit_serve_path
        .clone()
        .or_else(|| resolved_sync.path.clone());
    if let Some(p) = &explicit_serve_path {
        declared_storage_paths.push(DeclaredStoragePath {
            field: format!("repos.{name}.serve.path"),
            path: p.clone(),
        });
    }

    let resolved_serve = ResolvedServeConfig {
        mode,
        path: effective_serve_path,
        s3_bucket,
        target,
        proxy_to,
        strip_prefix: merged_serve.strip_prefix.unwrap_or(false),
        show_hidden: merged_serve.show_hidden.unwrap_or_default(),
        no_redir_http: merged_serve.no_redir_http.unwrap_or(false),
        no_direct_serve: merged_serve.no_direct_serve.unwrap_or(false),
        subdomain,
        unified: merged_serve.unified.unwrap_or_default(),
        extra_directives: merged_serve.extra_directives.unwrap_or_default(),
    };

    // Merge mirrorz: defaults.mirrorz -> template.mirrorz -> repo.mirrorz
    let mut merged_mirrorz = default_mirrorz.clone();
    merged_mirrorz.merge_from(instantiated_mirrorz);
    merged_mirrorz.merge_from(repo.mirrorz);
    validate_raw_mirrorz_layer(&mirrorz_ctx, &merged_mirrorz)?;

    let mut upstream = None;
    if let Some(patch) = merged_mirrorz.upstream {
        patch.apply_to(&mut upstream);
    }
    let mut link_to = None;
    if let Some(patch) = merged_mirrorz.link_to {
        patch.apply_to(&mut link_to);
    }
    let mut url = None;
    if let Some(patch) = merged_mirrorz.url {
        patch.apply_to(&mut url);
    }

    Ok(ResolvedRepo {
        name,
        hidden: repo.hidden,
        sync: resolved_sync,
        serve: resolved_serve,
        mirrorz: MirrorzConfig {
            publish: merged_mirrorz.publish.unwrap_or(true),
            upstream,
            url,
            link_to,
        },
    })
}

fn validate_repo_name(name: &str) -> Result<(), ConfigError> {
    reject_nul("repo name", name)?;
    if name.trim().is_empty() {
        return Err(ConfigError::Validation(
            "repository name must not be empty".to_owned(),
        ));
    }
    if name.starts_with('/') || name.ends_with('/') {
        return Err(ConfigError::Validation(format!(
            "invalid repository name {name:?}: must not start or end with `/`"
        )));
    }
    for segment in name.split('/') {
        if segment.is_empty() {
            return Err(ConfigError::Validation(format!(
                "invalid repository name {name:?}: contains empty path segment (`//`)"
            )));
        }
        if segment == "." || segment == ".." {
            return Err(ConfigError::Validation(format!(
                "invalid repository name {name:?}: contains path traversal segment {segment:?}"
            )));
        }
    }
    Ok(())
}

pub(crate) fn validate_raw_sync_layer(
    ctx: &str,
    layer: &SyncLayer,
    allow_placeholders: bool,
) -> Result<(), ConfigError> {
    if let Some(0) = layer.max_attempts {
        return Err(ConfigError::Validation(format!(
            "{ctx}.max-attempts must be >= 1"
        )));
    }
    if let Some(s) = &layer.script {
        reject_nul(&format!("{ctx}.script"), s)?;
        if !allow_placeholders && s.trim().is_empty() {
            return Err(ConfigError::Validation(format!(
                "{ctx}.script must not be empty"
            )));
        }
    }
    if let Some(raw_interval) = &layer.interval {
        reject_nul(&format!("{ctx}.interval"), raw_interval)?;
        if !allow_placeholders || !raw_interval.contains('{') {
            let parsed = parse_sync_interval(raw_interval)
                .map_err(|err| ConfigError::Validation(format!("{ctx}.interval: {err}")))?;
            if let SyncInterval::TimeSpan(span) = parsed
                && span.is_zero()
            {
                return Err(ConfigError::Validation(format!(
                    "{ctx}.interval must be > 0"
                )));
            }
        }
    }
    if let Some(Patch::Set(raw_timeout)) = &layer.timeout {
        reject_nul(&format!("{ctx}.timeout"), raw_timeout)?;
        if !allow_placeholders || !raw_timeout.contains('{') {
            let parsed = parse_time_span(raw_timeout)
                .map_err(|err| ConfigError::Validation(format!("{ctx}.timeout: {err}")))?;
            if parsed.is_zero() {
                return Err(ConfigError::Validation(format!(
                    "{ctx}.timeout must be > 0"
                )));
            }
        }
    }
    if let Some(raw_retry) = &layer.retry_interval {
        reject_nul(&format!("{ctx}.retry-interval"), raw_retry)?;
        if !allow_placeholders || !raw_retry.contains('{') {
            parse_time_span(raw_retry)
                .map_err(|err| ConfigError::Validation(format!("{ctx}.retry-interval: {err}")))?;
        }
    }
    if let Some(Patch::Set(raw_mem)) = &layer.rlimit_mem {
        reject_nul(&format!("{ctx}.rlimit-mem"), raw_mem)?;
        if !allow_placeholders || !raw_mem.contains('{') {
            parse_human_size(raw_mem).map_err(|source| ConfigError::InvalidSize {
                context: ctx.to_owned(),
                source,
            })?;
        }
    }
    if let Some(Patch::Set(s)) = &layer.source {
        reject_nul(&format!("{ctx}.source"), s)?;
    }
    if let Some(Patch::Set(s)) = &layer.path {
        reject_nul(&format!("{ctx}.path"), s)?;
    }
    if let Some(args) = &layer.args {
        for (i, a) in args.iter().enumerate() {
            reject_nul(&format!("{ctx}.args[{i}]"), a)?;
        }
    }
    for (i, a) in layer.append_args.iter().enumerate() {
        reject_nul(&format!("{ctx}.append-args[{i}]"), a)?;
    }
    for (key, patch) in &layer.env {
        validate_env_key(ctx, key)?;
        if let Patch::Set(value) = patch {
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
    }
    Ok(())
}

pub(crate) fn validate_raw_serve_layer(ctx: &str, layer: &ServeLayer) -> Result<(), ConfigError> {
    if let Some(Patch::Set(s)) = &layer.path {
        reject_nul(&format!("{ctx}.path"), s)?;
    }
    if let Some(Patch::Set(s)) = &layer.s3_bucket {
        reject_nul(&format!("{ctx}.s3-bucket"), s)?;
    }
    if let Some(Patch::Set(s)) = &layer.target {
        reject_nul(&format!("{ctx}.target"), s)?;
    }
    if let Some(Patch::Set(s)) = &layer.proxy_to {
        reject_nul(&format!("{ctx}.proxy-to"), s)?;
    }
    if let Some(ShowHidden::Path(s)) = &layer.show_hidden {
        reject_nul(&format!("{ctx}.show-hidden"), s)?;
    }
    if let Some(Patch::Set(s)) = &layer.subdomain {
        reject_nul(&format!("{ctx}.subdomain"), s)?;
    }
    if let Some(directives) = &layer.extra_directives {
        for (idx, d) in directives.iter().enumerate() {
            reject_nul(&format!("{ctx}.extra-directives[{idx}]"), d)?;
        }
    }
    Ok(())
}

fn validate_serve_mode_invariants(
    ctx: &str,
    mode: ServeMode,
    target: Option<&str>,
    proxy_to: Option<&str>,
) -> Result<(), ConfigError> {
    match mode {
        ServeMode::Redir | ServeMode::RedirForce => {
            if !target.is_some_and(|t| !t.trim().is_empty()) {
                return Err(ConfigError::Validation(format!(
                    "{ctx}: serve mode `{mode:?}` requires a non-empty `target`"
                )));
            }
            if proxy_to.is_some() {
                return Err(ConfigError::Validation(format!(
                    "{ctx}: serve mode `{mode:?}` does not accept `proxy-to`"
                )));
            }
        }
        ServeMode::Proxy => {
            if !proxy_to.is_some_and(|p| !p.trim().is_empty()) {
                return Err(ConfigError::Validation(format!(
                    "{ctx}: serve mode `proxy` requires a non-empty `proxy-to`"
                )));
            }
            if target.is_some() {
                return Err(ConfigError::Validation(format!(
                    "{ctx}: serve mode `proxy` does not accept `target`"
                )));
            }
        }
        _ => {
            if target.is_some() {
                return Err(ConfigError::Validation(format!(
                    "{ctx}: `target` is only valid for `redir` or `redir-force` serve modes"
                )));
            }
            if proxy_to.is_some() {
                return Err(ConfigError::Validation(format!(
                    "{ctx}: `proxy-to` is only valid for `proxy` serve mode"
                )));
            }
        }
    }
    Ok(())
}

pub(crate) fn validate_raw_mirrorz_layer(
    ctx: &str,
    layer: &MirrorzLayer,
) -> Result<(), ConfigError> {
    if let Some(Patch::Set(s)) = &layer.upstream {
        reject_nul(&format!("{ctx}.upstream"), s)?;
    }
    if let Some(Patch::Set(s)) = &layer.link_to {
        reject_nul(&format!("{ctx}.link-to"), s)?;
    }
    if let Some(Patch::Set(s)) = &layer.url {
        reject_nul(&format!("{ctx}.url"), s)?;
    }
    Ok(())
}

fn collect_raw_storage_paths(
    prefix: &str,
    sync: &SyncLayer,
    serve: &ServeLayer,
    out: &mut Vec<DeclaredStoragePath>,
) {
    if let Some(Patch::Set(path)) = &sync.path
        && !path.contains('{')
    {
        out.push(DeclaredStoragePath {
            field: format!("{prefix}.sync.path"),
            path: path.clone(),
        });
    }
    for (key, patch) in &sync.env {
        if STORAGE_ENV_KEYS.contains(&key.as_str())
            && let Patch::Set(ScalarValue::Str(path)) = patch
            && !path.contains('{')
        {
            out.push(DeclaredStoragePath {
                field: format!("{prefix}.sync.env.{key}"),
                path: path.clone(),
            });
        }
    }
    if let Some(Patch::Set(path)) = &serve.path
        && !path.contains('{')
    {
        out.push(DeclaredStoragePath {
            field: format!("{prefix}.serve.path"),
            path: path.clone(),
        });
    }
}

fn validate_mirrorz_links(repos: &[ResolvedRepo]) -> Result<(), ConfigError> {
    let links: BTreeMap<&str, Option<&str>> = repos
        .iter()
        .map(|r| (r.name.as_str(), r.mirrorz.link_to.as_deref()))
        .collect();

    for repo in repos {
        let Some(target) = repo.mirrorz.link_to.as_deref() else {
            continue;
        };
        if !links.contains_key(target) {
            return Err(ConfigError::Validation(format!(
                "repo {:?} mirrorz.link-to references unknown repository {:?}",
                repo.name, target
            )));
        }
        let mut seen = HashSet::new();
        seen.insert(repo.name.as_str());
        let mut cur = target;
        while let Some(next_opt) = links.get(cur) {
            if !seen.insert(cur) {
                return Err(ConfigError::Validation(format!(
                    "mirrorz.link-to cycle detected starting at repo {:?}",
                    repo.name
                )));
            }
            match next_opt {
                Some(next) => cur = next,
                None => break,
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
            "{ctx}.env contains invalid environment key {key:?} (must match ^[A-Za-z_][A-Za-z0-9_]*$; use snake_case because keys export verbatim as SISYPHUS_<key>)"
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
    reject_nul("executor.slice", slice)?;
    if slice.is_empty() || !slice.ends_with(".slice") || slice == ".slice" {
        return Err(ConfigError::Validation(format!(
            "invalid `executor.slice` {slice:?}: must be a non-empty name ending with `.slice`"
        )));
    }
    if slice.contains('%') {
        return Err(ConfigError::Validation(format!(
            "invalid `executor.slice` {slice:?}: must not contain `%`"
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

pub(crate) fn reject_nul(field: &str, value: &str) -> Result<(), ConfigError> {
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
    fn parses_inline_properties_and_node_type_templates() {
        let kdl = r##"
log-level debug
scheduler poll-interval="15s" concurrent-limit=8 checkpoint="/var/lib/sisyphus/cp.json"
metrics listen="127.0.0.1:8081"
api {
    public listen="127.0.0.1:7001"
    admin unix-socket="/run/sisyphus/sisyphus.sock"
}
executor systemd unit-template="sisyphus-sync@.service" slice="sisyphus-sync.slice" stop-on-exit=#true record-missing-grace="45s"

defaults {
    sync max-attempts=5 retry-interval="1min"
}

template "rsync" {
    param "interval"
    param "source"
    sync script="/opt/mirror-workers/bin/rsync" interval="{interval}" source="{source}" path="/srv/mirror/{name}" timeout="6h"
}

template "ftp-rsync" extends="rsync" {
    param "path"
    sync path="{path}"
    serve path="/srv/mirror/{name}" no-redir-http=#true
}

template "clone-s3" {
    param "interval"
    param "prefix" default="{name}"
    sync script="/opt/mirror-workers/bin/mirror-clone" interval="{interval}" timeout="4h" {
        args "--workers" "4" "--s3-prefix" "{prefix}"
    }
    serve mirror-intel
}

template "redir" {
    param "target"
    sync external
    serve redir target="{target}"
}

template "ftp-redir" extends="redir" {
    param "target" default="{{scheme}}://ftp.sjtu.edu.cn/{name}"
}

(rsync)repo "almalinux" interval="3h" source="rsync://example.org/almalinux/"
(ftp-rsync)repo "archlinux" interval="4h" source="rsync://example.org/arch/" path="/srv/mirror/pub/arch" {
    sync {
        args "-6" "--exclude" "deltachat*"
        env ignore_vanish=#true use_proxy=#false
    }
}
(clone-s3)repo "wireshark" interval="1d" {
    sync source="https://2.na.dl.wireshark.org" {
        append-args "rsync" "--http-base" "{source}"
    }
}
(clone-s3)repo "homebrew-bottles" interval="6h" prefix="homebrew-bottles/bottles" {
    sync timeout="12h" {
        append-args {
            - "--concurrent-transfer" "4"
            - "homebrew"
        }
    }
}
(ftp-redir)repo "fedora/linux"
(redir)repo "custom" target="{scheme}://other.example/{name}"
repo "crates.io-index" {
    sync script="/opt/mirror-workers/bin/crates-io-index" interval="1h" path="/srv/mirror/{name}" {
        env state_dir="/srv/mirror/.state/crates" dl_url="https://m.example/{crate}/{version}.crate"
    }
    serve {
        extra-directives {
            - #"header Cache-Control "public, max-age=60""#
        }
    }
}
"##;
        let cfg = Config::from_kdl_str(kdl).expect("valid KDL config");
        assert_eq!(cfg.log_level, LogLevel::Debug);
        assert_eq!(cfg.scheduler.concurrent_limit, 8);
        assert_eq!(cfg.executor.backend, Backend::Systemd);
        assert!(cfg.executor.systemd.stop_on_exit);
        assert_eq!(
            cfg.executor.systemd.runs_dir.as_deref(),
            Some(Path::new("/var/lib/sisyphus/runs"))
        );

        let alma = cfg.find_repo("almalinux").unwrap();
        assert_eq!(alma.sync.sync_type, SyncType::Command);
        assert_eq!(alma.sync.path.as_deref(), Some("/srv/mirror/almalinux"));
        assert_eq!(alma.serve.path.as_deref(), Some("/srv/mirror/almalinux"));
        assert_eq!(alma.sync.effective_max_attempts(), 5);
        assert_eq!(alma.sync.timeout, Some(TimeSpan::from_secs(6 * 3600)));

        let arch = cfg.find_repo("archlinux").unwrap();
        assert_eq!(arch.sync.path.as_deref(), Some("/srv/mirror/pub/arch"));
        assert_eq!(arch.serve.path.as_deref(), Some("/srv/mirror/archlinux"));
        assert!(arch.serve.no_redir_http);
        assert_eq!(arch.sync.args, vec!["-6", "--exclude", "deltachat*"]);
        assert_eq!(
            arch.sync
                .env
                .get("use_proxy")
                .map(ScalarValue::to_env_value),
            Some("0".to_owned())
        );

        let ws = cfg.find_repo("wireshark").unwrap();
        assert_eq!(
            ws.sync.args,
            vec![
                "--workers",
                "4",
                "--s3-prefix",
                "wireshark",
                "rsync",
                "--http-base",
                "https://2.na.dl.wireshark.org"
            ]
        );

        let hb = cfg.find_repo("homebrew-bottles").unwrap();
        assert_eq!(
            hb.sync.args,
            vec![
                "--workers",
                "4",
                "--s3-prefix",
                "homebrew-bottles/bottles",
                "--concurrent-transfer",
                "4",
                "homebrew"
            ]
        );
        assert_eq!(hb.sync.timeout, Some(TimeSpan::from_secs(12 * 3600)));

        let fed = cfg.find_repo("fedora/linux").unwrap();
        assert_eq!(fed.sync.sync_type, SyncType::External);
        assert!(fed.sync.max_attempts.is_none());
        assert_eq!(
            fed.serve.target.as_deref(),
            Some("{scheme}://ftp.sjtu.edu.cn/fedora/linux")
        );

        // Single-pass: caller-supplied `{scheme}` and `{name}` in `target` are NOT re-expanded!
        let custom = cfg.find_repo("custom").unwrap();
        assert_eq!(
            custom.serve.target.as_deref(),
            Some("{scheme}://other.example/{name}")
        );

        let crates = cfg.find_repo("crates.io-index").unwrap();
        assert_eq!(
            crates.sync.env.get("dl_url"),
            Some(&ScalarValue::Str(
                "https://m.example/{crate}/{version}.crate".to_owned()
            ))
        );
        assert_eq!(
            crates.serve.extra_directives,
            vec![r#"header Cache-Control "public, max-age=60""#]
        );
        assert!(
            cfg.declared_storage_paths
                .iter()
                .any(|p| p.field == "repos.crates.io-index.sync.env.state_dir"
                    && p.path == "/srv/mirror/.state/crates")
        );
    }

    #[test]
    fn loads_multiple_layered_kdl_files_and_rejects_cross_file_duplicates() {
        let mut f_runtime = NamedTempFile::new().unwrap();
        writeln!(
            f_runtime,
            r#"
log-level warn
scheduler poll-interval="5s" concurrent-limit=12
"#
        )
        .unwrap();

        let mut f_templates = NamedTempFile::new().unwrap();
        writeln!(
            f_templates,
            r#"
defaults {{
    sync max-attempts=4 retry-interval="30s"
}}
template "rsync" {{
    param "source"
    param "interval" default="6h"
    sync script="/bin/rsync" source="{{source}}" interval="{{interval}}" path="/srv/mirror/{{name}}"
}}
"#
        )
        .unwrap();

        let mut f_site = NamedTempFile::new().unwrap();
        writeln!(
            f_site,
            r#"
(rsync)repo "debian" source="rsync://deb.example/debian/"
"#
        )
        .unwrap();

        let cfg = Config::load_files(
            &[f_runtime.path(), f_templates.path(), f_site.path()],
            &CliOverrides::default(),
        )
        .expect("layered KDL files should load");
        assert_eq!(cfg.log_level, LogLevel::Warn);
        assert_eq!(cfg.scheduler.concurrent_limit, 12);
        let deb = cfg.find_repo("debian").unwrap();
        assert_eq!(deb.sync.effective_max_attempts(), 4);
        assert_eq!(deb.sync.path.as_deref(), Some("/srv/mirror/debian"));

        // Duplicate repo across files must fail.
        let err = Config::load_files(
            &[f_templates.path(), f_site.path(), f_site.path()],
            &CliOverrides::default(),
        )
        .unwrap_err();
        assert!(err.to_string().contains("duplicate repo"), "got: {err}");
    }

    #[test]
    fn null_clears_inherited_optional_fields_and_env_keys() {
        let kdl = r#"
template "base" {
    sync script="/bin/true" interval="1h" timeout="4h" {
        env keep=1 proxy=#true
    }
}
(base)repo "demo" {
    sync timeout=#null {
        env proxy=#null
    }
}
"#;
        let cfg = Config::from_kdl_str(kdl).unwrap();
        let demo = cfg.find_repo("demo").unwrap();
        assert!(demo.sync.timeout.is_none());
        assert_eq!(demo.sync.env.get("keep"), Some(&ScalarValue::Int(1)));
        assert!(!demo.sync.env.contains_key("proxy"));
    }

    #[test]
    fn systemd_requires_checkpoint_after_overrides_even_with_runs_dir() {
        let kdl = r#"executor systemd runs-dir="/runs""#;
        for input in [kdl, "executor systemd"] {
            let err = Config::from_kdl_str(input).unwrap_err();
            assert!(err.to_string().contains("scheduler.checkpoint"), "{err}");
        }

        let mut overrides = CliOverrides {
            backend: Some(Backend::Local),
            ..Default::default()
        };
        let local = Config::from_kdl_str_with_overrides(kdl, &overrides).unwrap();
        assert!(local.scheduler.checkpoint.is_none());
        let catalog = r#"repo "demo" { sync external }"#;
        assert!(
            Config::from_kdl_str(catalog)
                .unwrap()
                .scheduler
                .checkpoint
                .is_none()
        );

        overrides.backend = Some(Backend::Systemd);
        overrides.runs_dir = Some("/runs".into());
        let err = Config::from_kdl_str_with_overrides(catalog, &overrides).unwrap_err();
        assert!(err.to_string().contains("scheduler.checkpoint"), "{err}");
        overrides.checkpoint = Some("/state/checkpoint.json".into());
        let cfg =
            Config::from_kdl_str_with_overrides("scheduler checkpoint=#null", &overrides).unwrap();
        assert_eq!(cfg.scheduler.checkpoint, overrides.checkpoint);
        assert_eq!(cfg.executor.systemd.runs_dir, overrides.runs_dir);
    }

    #[test]
    fn zero_retry_interval_is_an_immediate_retry() {
        let kdl = r#"
defaults { sync retry-interval="0s" }
template "command" { sync script="/bin/true" interval="1h" }
(command)repo "inherited"
(command)repo "explicit" { sync retry-interval="0s" }
"#;
        let cfg = Config::from_kdl_str(kdl).unwrap();
        for name in ["inherited", "explicit"] {
            let sync = &cfg.find_repo(name).unwrap().sync;
            assert_eq!(sync.effective_retry_interval(), TimeSpan::ZERO);
        }
        assert!(Config::from_kdl_str(&kdl.replace("0s", "invalid")).is_err());
        assert!(Config::from_kdl_str(&kdl.replace("1h", "0s")).is_err());
    }

    #[test]
    fn rejects_invalid_semantics_and_cycles() {
        // Unknown template
        assert!(Config::from_kdl_str(r#"(nope)repo "a""#).is_err());
        // Missing required param
        assert!(
            Config::from_kdl_str(
                r#"
template "t" { param "x"; sync script="/bin/true" interval="1h" source="{x}" }
(t)repo "a"
"#
            )
            .is_err()
        );
        // Template extends cycle
        assert!(
            Config::from_kdl_str(
                r#"
template "a" extends="b"
template "b" extends="a"
"#
            )
            .is_err()
        );
        // External combined with script
        assert!(
            Config::from_kdl_str(
                r#"
template "ext" { sync external }
(ext)repo "a" { sync script="/bin/true" interval="1h" }
"#
            )
            .is_err()
        );
        // Redir missing target
        assert!(Config::from_kdl_str(r#"repo "a" { sync external; serve redir }"#).is_err());
        // Broken mirrorz link-to & cycle
        assert!(
            Config::from_kdl_str(r#"repo "a" { sync external; mirrorz link-to="missing" }"#)
                .is_err()
        );
        assert!(
            Config::from_kdl_str(
                r#"
repo "a" { sync external; mirrorz link-to="b" }
repo "b" { sync external; mirrorz link-to="a" }
"#
            )
            .is_err()
        );
        // Path traversal repo name
        assert!(Config::from_kdl_str(r#"repo "../evil" { sync external }"#).is_err());
        // Kebab-case env key rejected
        assert!(
            Config::from_kdl_str(
                r#"repo "a" { sync script="/bin/true" interval="1h" { env use-proxy=#true } }"#
            )
            .is_err()
        );
        // Unset `{source}` referenced in args
        assert!(
            Config::from_kdl_str(
                r#"repo "a" { sync script="/bin/true" interval="1h" { args "{source}" } }"#
            )
            .is_err()
        );
    }
}
