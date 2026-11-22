use std::collections::BTreeMap;
use std::path::PathBuf;

use serde::Deserialize;

use super::{
    Backend, LogLevel, MirrorzConfig, ScalarValue, ServeMode, ShowHidden, SyncType, UnifiedMode,
};

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RawConfig {
    pub interval: Option<u64>,
    pub log_level: Option<LogLevel>,
    pub concurrent_limit: Option<usize>,
    pub checkpoint: Option<PathBuf>,
    pub exporter_address: Option<String>,
    #[serde(default)]
    pub exporter_addresses: Vec<String>,
    #[serde(default)]
    pub json_api: RawJsonApiConfig,
    #[serde(default)]
    pub executor: RawExecutorConfig,
    #[serde(default)]
    pub defaults: RawDefaultsConfig,
    #[serde(default)]
    pub presets: RawPresetsConfig,
    #[serde(default)]
    pub repos: Vec<RawRepoConfig>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RawJsonApiConfig {
    pub address: Option<String>,
    #[serde(default)]
    pub addresses: Vec<String>,
    pub unix_socket: Option<PathBuf>,
    pub admin_address: Option<String>,
    pub public_only_tcp: Option<bool>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RawExecutorConfig {
    pub backend: Option<Backend>,
    #[serde(default)]
    pub systemd: RawSystemdExecutorConfig,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RawSystemdExecutorConfig {
    pub unit_template: Option<String>,
    pub slice: Option<String>,
    pub runs_dir: Option<PathBuf>,
    pub stop_on_exit: Option<bool>,
    pub metrics_poll_interval: Option<u64>,
    pub record_missing_grace: Option<u64>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RawDefaultsConfig {
    #[serde(default)]
    pub sync: SyncPreset,
    #[serde(default)]
    pub serve: ServePreset,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RawPresetsConfig {
    #[serde(default)]
    pub sync: BTreeMap<String, SyncPreset>,
    #[serde(default)]
    pub serve: BTreeMap<String, ServePreset>,
}

#[derive(Debug, Default, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SyncPreset {
    #[serde(rename = "type")]
    pub sync_type: Option<SyncType>,
    pub script: Option<String>,
    pub interval: Option<u64>,
    pub retry: Option<u32>,
    pub retry_interval: Option<u64>,
    pub rlimit_mem: Option<String>,
    pub source: Option<String>,
    pub path: Option<String>,
    #[serde(default)]
    pub env: BTreeMap<String, ScalarValue>,
}

#[derive(Debug, Default, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RawSyncConfig {
    #[serde(default)]
    pub presets: Vec<String>,
    #[serde(rename = "type")]
    pub sync_type: Option<SyncType>,
    pub script: Option<String>,
    pub interval: Option<u64>,
    pub retry: Option<u32>,
    pub retry_interval: Option<u64>,
    pub rlimit_mem: Option<String>,
    pub source: Option<String>,
    pub path: Option<String>,
    #[serde(default)]
    pub env: BTreeMap<String, ScalarValue>,
}

#[derive(Debug, Default, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ServePreset {
    pub mode: Option<ServeMode>,
    pub path: Option<String>,
    pub s3_bucket: Option<String>,
    pub target: Option<String>,
    pub proxy_to: Option<String>,
    pub strip_prefix: Option<bool>,
    pub show_hidden: Option<ShowHidden>,
    pub no_redir_http: Option<bool>,
    pub no_direct_serve: Option<bool>,
    pub subdomain: Option<String>,
    pub unified: Option<UnifiedMode>,
    pub extra_directives: Option<Vec<String>>,
}

#[derive(Debug, Default, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RawServeConfig {
    #[serde(default)]
    pub presets: Vec<String>,
    pub mode: Option<ServeMode>,
    pub path: Option<String>,
    pub s3_bucket: Option<String>,
    pub target: Option<String>,
    pub proxy_to: Option<String>,
    pub strip_prefix: Option<bool>,
    pub show_hidden: Option<ShowHidden>,
    pub no_redir_http: Option<bool>,
    pub no_direct_serve: Option<bool>,
    pub subdomain: Option<String>,
    pub unified: Option<UnifiedMode>,
    pub extra_directives: Option<Vec<String>>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RawRepoConfig {
    pub name: String,
    #[serde(default)]
    pub disabled: bool,
    #[serde(default)]
    pub hidden: bool,
    #[serde(default)]
    pub sync: RawSyncConfig,
    #[serde(default)]
    pub serve: RawServeConfig,
    #[serde(default)]
    pub mirrorz: MirrorzConfig,
}

impl SyncPreset {
    pub(crate) fn apply_preset(&mut self, other: &SyncPreset) {
        if let Some(v) = other.sync_type {
            self.sync_type = Some(v);
        }
        if let Some(v) = &other.script {
            self.script = Some(v.clone());
        }
        if let Some(v) = other.interval {
            self.interval = Some(v);
        }
        if let Some(v) = other.retry {
            self.retry = Some(v);
        }
        if let Some(v) = other.retry_interval {
            self.retry_interval = Some(v);
        }
        if let Some(v) = &other.rlimit_mem {
            self.rlimit_mem = Some(v.clone());
        }
        if let Some(v) = &other.source {
            self.source = Some(v.clone());
        }
        if let Some(v) = &other.path {
            self.path = Some(v.clone());
        }
        for (k, v) in &other.env {
            self.env.insert(k.clone(), v.clone());
        }
    }

    pub(crate) fn apply_repo(&mut self, other: &RawSyncConfig) {
        if let Some(v) = other.sync_type {
            self.sync_type = Some(v);
        }
        if let Some(v) = &other.script {
            self.script = Some(v.clone());
        }
        if let Some(v) = other.interval {
            self.interval = Some(v);
        }
        if let Some(v) = other.retry {
            self.retry = Some(v);
        }
        if let Some(v) = other.retry_interval {
            self.retry_interval = Some(v);
        }
        if let Some(v) = &other.rlimit_mem {
            self.rlimit_mem = Some(v.clone());
        }
        if let Some(v) = &other.source {
            self.source = Some(v.clone());
        }
        if let Some(v) = &other.path {
            self.path = Some(v.clone());
        }
        for (k, v) in &other.env {
            self.env.insert(k.clone(), v.clone());
        }
    }
}

impl ServePreset {
    pub(crate) fn apply_preset(&mut self, other: &ServePreset) {
        if let Some(v) = other.mode {
            self.mode = Some(v);
        }
        if let Some(v) = &other.path {
            self.path = Some(v.clone());
        }
        if let Some(v) = &other.s3_bucket {
            self.s3_bucket = Some(v.clone());
        }
        if let Some(v) = &other.target {
            self.target = Some(v.clone());
        }
        if let Some(v) = &other.proxy_to {
            self.proxy_to = Some(v.clone());
        }
        if let Some(v) = other.strip_prefix {
            self.strip_prefix = Some(v);
        }
        if let Some(v) = &other.show_hidden {
            self.show_hidden = Some(v.clone());
        }
        if let Some(v) = other.no_redir_http {
            self.no_redir_http = Some(v);
        }
        if let Some(v) = other.no_direct_serve {
            self.no_direct_serve = Some(v);
        }
        if let Some(v) = &other.subdomain {
            self.subdomain = Some(v.clone());
        }
        if let Some(v) = other.unified {
            self.unified = Some(v);
        }
        if let Some(v) = &other.extra_directives {
            self.extra_directives = Some(v.clone());
        }
    }

    pub(crate) fn apply_repo(&mut self, other: &RawServeConfig) {
        if let Some(v) = other.mode {
            self.mode = Some(v);
        }
        if let Some(v) = &other.path {
            self.path = Some(v.clone());
        }
        if let Some(v) = &other.s3_bucket {
            self.s3_bucket = Some(v.clone());
        }
        if let Some(v) = &other.target {
            self.target = Some(v.clone());
        }
        if let Some(v) = &other.proxy_to {
            self.proxy_to = Some(v.clone());
        }
        if let Some(v) = other.strip_prefix {
            self.strip_prefix = Some(v);
        }
        if let Some(v) = &other.show_hidden {
            self.show_hidden = Some(v.clone());
        }
        if let Some(v) = other.no_redir_http {
            self.no_redir_http = Some(v);
        }
        if let Some(v) = other.no_direct_serve {
            self.no_direct_serve = Some(v);
        }
        if let Some(v) = &other.subdomain {
            self.subdomain = Some(v.clone());
        }
        if let Some(v) = other.unified {
            self.unified = Some(v);
        }
        if let Some(v) = &other.extra_directives {
            self.extra_directives = Some(v.clone());
        }
    }
}
