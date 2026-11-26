use std::collections::BTreeMap;
use std::fmt;
use std::path::PathBuf;

use indexmap::IndexMap;
use serde::de::{self, SeqAccess, Visitor};
use serde::{Deserialize, Deserializer};

use super::{
    Backend, LogLevel, MirrorzConfig, ScalarValue, ServeMode, ShowHidden, SyncInterval, SyncType,
    TimeSpan, UnifiedMode,
};

/// Deserializes a `listen` address field accepting either a single string
/// (`listen = ":8081"`) or a list of strings (`listen = ["127.0.0.1:8081", ":8081"]`).
#[derive(Debug, Clone, Default)]
pub(crate) struct ListenAddrs(pub Vec<String>);

impl<'de> Deserialize<'de> for ListenAddrs {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct ListenAddrsVisitor;

        impl<'de> Visitor<'de> for ListenAddrsVisitor {
            type Value = ListenAddrs;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a listen address string or a list of listen address strings")
            }

            fn visit_str<E>(self, v: &str) -> Result<Self::Value, E>
            where
                E: de::Error,
            {
                Ok(ListenAddrs(vec![v.to_owned()]))
            }

            fn visit_string<E>(self, v: String) -> Result<Self::Value, E>
            where
                E: de::Error,
            {
                Ok(ListenAddrs(vec![v]))
            }

            fn visit_seq<A>(self, mut seq: A) -> Result<Self::Value, A::Error>
            where
                A: SeqAccess<'de>,
            {
                let mut addrs = Vec::new();
                while let Some(item) = seq.next_element::<String>()? {
                    addrs.push(item);
                }
                Ok(ListenAddrs(addrs))
            }
        }

        deserializer.deserialize_any(ListenAddrsVisitor)
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RawConfig {
    pub log_level: Option<LogLevel>,
    #[serde(default)]
    pub scheduler: RawSchedulerConfig,
    #[serde(default)]
    pub metrics: RawMetricsConfig,
    #[serde(default)]
    pub api: RawApiConfig,
    #[serde(default)]
    pub executor: RawExecutorConfig,
    #[serde(default)]
    pub defaults: RawDefaultsConfig,
    #[serde(default)]
    pub presets: RawPresetsConfig,
    #[serde(default)]
    pub repos: IndexMap<String, RawRepoConfig>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RawSchedulerConfig {
    pub poll_interval: Option<TimeSpan>,
    pub concurrent_limit: Option<usize>,
    pub checkpoint: Option<PathBuf>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RawMetricsConfig {
    pub listen: Option<ListenAddrs>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RawApiConfig {
    #[serde(default)]
    pub public: RawPublicApiConfig,
    #[serde(default)]
    pub admin: RawAdminApiConfig,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RawPublicApiConfig {
    pub listen: Option<ListenAddrs>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RawAdminApiConfig {
    pub listen: Option<ListenAddrs>,
    pub unix_socket: Option<PathBuf>,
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
    pub record_missing_grace: Option<TimeSpan>,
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
    pub interval: Option<SyncInterval>,
    pub retry: Option<u32>,
    pub retry_interval: Option<TimeSpan>,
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
    pub interval: Option<SyncInterval>,
    pub retry: Option<u32>,
    pub retry_interval: Option<TimeSpan>,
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

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RawRepoConfig {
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
        if let Some(v) = &other.interval {
            self.interval = Some(v.clone());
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
        if let Some(v) = &other.interval {
            self.interval = Some(v.clone());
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
