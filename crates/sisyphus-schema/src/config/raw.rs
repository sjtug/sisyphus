use std::collections::{BTreeMap, HashSet};
use std::path::PathBuf;

use indexmap::IndexMap;
use kdl::{KdlDocument, KdlEntry, KdlNode, KdlValue};

use super::time::{parse_time_span, TimeSpan};
use super::{Backend, ConfigError, LogLevel, ScalarValue, ServeMode, ShowHidden, UnifiedMode};

/// Explicit layer patch for nullable optional fields (`#null` clears an
/// inherited value from defaults or a parent template).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Patch<T> {
    Set(T),
    Clear,
}

impl<T> Patch<T> {
    pub(crate) fn apply_to(self, target: &mut Option<T>) {
        match self {
            Patch::Set(v) => *target = Some(v),
            Patch::Clear => *target = None,
        }
    }
}

#[derive(Debug, Default)]
pub(crate) struct RawConfig {
    pub log_level: Option<LogLevel>,
    pub scheduler: RawSchedulerConfig,
    pub metrics: RawMetricsConfig,
    pub api: RawApiConfig,
    pub executor: RawExecutorConfig,
    pub defaults: RawDefaultsConfig,
    pub templates: IndexMap<String, RawTemplateConfig>,
    pub repos: IndexMap<String, RawRepoConfig>,
}

#[derive(Debug, Default)]
pub(crate) struct RawSchedulerConfig {
    pub poll_interval: Option<TimeSpan>,
    pub concurrent_limit: Option<usize>,
    pub checkpoint: Option<Patch<PathBuf>>,
}

#[derive(Debug, Default)]
pub(crate) struct RawMetricsConfig {
    pub listen: Option<Vec<String>>,
}

#[derive(Debug, Default)]
pub(crate) struct RawApiConfig {
    pub public: RawPublicApiConfig,
    pub admin: RawAdminApiConfig,
}

#[derive(Debug, Default)]
pub(crate) struct RawPublicApiConfig {
    pub listen: Option<Vec<String>>,
}

#[derive(Debug, Default)]
pub(crate) struct RawAdminApiConfig {
    pub listen: Option<Vec<String>>,
    pub unix_socket: Option<Patch<PathBuf>>,
}

#[derive(Debug, Default)]
pub(crate) struct RawExecutorConfig {
    pub backend: Option<Backend>,
    pub systemd: RawSystemdExecutorConfig,
}

#[derive(Debug, Default)]
pub(crate) struct RawSystemdExecutorConfig {
    pub unit_template: Option<String>,
    pub slice: Option<String>,
    pub runs_dir: Option<Patch<PathBuf>>,
    pub stop_on_exit: Option<bool>,
    pub record_missing_grace: Option<TimeSpan>,
}

#[derive(Debug, Default, Clone)]
pub(crate) struct RawDefaultsConfig {
    pub sync: SyncLayer,
    pub serve: ServeLayer,
    pub mirrorz: MirrorzLayer,
}

#[derive(Debug, Default, Clone)]
pub(crate) struct RawTemplateConfig {
    pub extends: Option<String>,
    pub params: IndexMap<String, Option<String>>,
    pub sync: SyncLayer,
    pub serve: ServeLayer,
    pub mirrorz: MirrorzLayer,
}

#[derive(Debug, Default, Clone)]
pub(crate) struct RawRepoConfig {
    pub template: Option<String>,
    pub template_params: BTreeMap<String, String>,
    pub hidden: bool,
    pub sync: SyncLayer,
    pub serve: ServeLayer,
    pub mirrorz: MirrorzLayer,
}

#[derive(Debug, Default, Clone)]
pub(crate) struct SyncLayer {
    pub external: bool,
    pub enabled: Option<bool>,
    pub script: Option<String>,
    pub interval: Option<String>,
    pub timeout: Option<Patch<String>>,
    pub max_attempts: Option<u32>,
    pub retry_interval: Option<String>,
    pub rlimit_mem: Option<Patch<String>>,
    pub source: Option<Patch<String>>,
    pub path: Option<Patch<String>>,
    pub args: Option<Vec<String>>,
    pub append_args: Vec<String>,
    pub env: BTreeMap<String, Patch<ScalarValue>>,
}

impl SyncLayer {
    pub(crate) fn has_command_fields(&self) -> bool {
        self.enabled.is_some()
            || self.script.is_some()
            || self.interval.is_some()
            || self.timeout.is_some()
            || self.max_attempts.is_some()
            || self.retry_interval.is_some()
            || self.rlimit_mem.is_some()
            || self.source.is_some()
            || self.path.is_some()
            || self.args.is_some()
            || !self.append_args.is_empty()
            || !self.env.is_empty()
    }

    pub(crate) fn merge_from(&mut self, other: SyncLayer) {
        if other.external {
            self.external = true;
        }
        if other.enabled.is_some() {
            self.enabled = other.enabled;
        }
        if other.script.is_some() {
            self.script = other.script;
        }
        if other.interval.is_some() {
            self.interval = other.interval;
        }
        if other.timeout.is_some() {
            self.timeout = other.timeout;
        }
        if other.max_attempts.is_some() {
            self.max_attempts = other.max_attempts;
        }
        if other.retry_interval.is_some() {
            self.retry_interval = other.retry_interval;
        }
        if other.rlimit_mem.is_some() {
            self.rlimit_mem = other.rlimit_mem;
        }
        if other.source.is_some() {
            self.source = other.source;
        }
        if other.path.is_some() {
            self.path = other.path;
        }
        if let Some(new_args) = other.args {
            self.args = Some(new_args);
            self.append_args.clear();
        }
        if !other.append_args.is_empty() {
            if let Some(args) = &mut self.args {
                args.extend(other.append_args);
            } else {
                self.append_args.extend(other.append_args);
            }
        }
        for (k, v) in other.env {
            self.env.insert(k, v);
        }
    }
}

#[derive(Debug, Default, Clone)]
pub(crate) struct ServeLayer {
    pub mode: Option<ServeMode>,
    pub path: Option<Patch<String>>,
    pub target: Option<Patch<String>>,
    pub proxy_to: Option<Patch<String>>,
    pub s3_bucket: Option<Patch<String>>,
    pub strip_prefix: Option<bool>,
    pub show_hidden: Option<ShowHidden>,
    pub no_redir_http: Option<bool>,
    pub no_direct_serve: Option<bool>,
    pub subdomain: Option<Patch<String>>,
    pub unified: Option<UnifiedMode>,
    pub extra_directives: Option<Vec<String>>,
}

impl ServeLayer {
    pub(crate) fn merge_from(&mut self, other: ServeLayer) {
        if other.mode.is_some() {
            self.mode = other.mode;
        }
        if other.path.is_some() {
            self.path = other.path;
        }
        if other.target.is_some() {
            self.target = other.target;
        }
        if other.proxy_to.is_some() {
            self.proxy_to = other.proxy_to;
        }
        if other.s3_bucket.is_some() {
            self.s3_bucket = other.s3_bucket;
        }
        if other.strip_prefix.is_some() {
            self.strip_prefix = other.strip_prefix;
        }
        if other.show_hidden.is_some() {
            self.show_hidden = other.show_hidden;
        }
        if other.no_redir_http.is_some() {
            self.no_redir_http = other.no_redir_http;
        }
        if other.no_direct_serve.is_some() {
            self.no_direct_serve = other.no_direct_serve;
        }
        if other.subdomain.is_some() {
            self.subdomain = other.subdomain;
        }
        if other.unified.is_some() {
            self.unified = other.unified;
        }
        if other.extra_directives.is_some() {
            self.extra_directives = other.extra_directives;
        }
    }
}

#[derive(Debug, Default, Clone)]
pub(crate) struct MirrorzLayer {
    pub publish: Option<bool>,
    pub upstream: Option<Patch<String>>,
    pub link_to: Option<Patch<String>>,
    pub url: Option<Patch<String>>,
}

impl MirrorzLayer {
    pub(crate) fn merge_from(&mut self, other: MirrorzLayer) {
        if other.publish.is_some() {
            self.publish = other.publish;
        }
        if other.upstream.is_some() {
            self.upstream = other.upstream;
        }
        if other.link_to.is_some() {
            self.link_to = other.link_to;
        }
        if other.url.is_some() {
            self.url = other.url;
        }
    }
}

struct ParseCtx<'a> {
    source_name: &'a str,
    input: &'a str,
}

impl<'a> ParseCtx<'a> {
    fn loc(&self, offset: usize) -> String {
        let clamped = offset.min(self.input.len());
        let mut line = 1usize;
        let mut col = 1usize;
        for (idx, ch) in self.input.char_indices() {
            if idx >= clamped {
                break;
            }
            if ch == '\n' {
                line += 1;
                col = 1;
            } else {
                col += 1;
            }
        }
        format!("{}:{line}:{col}", self.source_name)
    }

    fn err(&self, offset: usize, message: impl Into<String>) -> ConfigError {
        ConfigError::Schema {
            path: self.loc(offset),
            message: message.into(),
        }
    }

    fn reject_node_ty(&self, node: &KdlNode) -> Result<(), ConfigError> {
        if let Some(ty) = node.ty() {
            return Err(self.err(
                node.span().offset(),
                format!(
                    "unexpected type annotation `({})` on `{}` (type annotations are only allowed on `repo`)",
                    ty.value(),
                    node.name().value()
                ),
            ));
        }
        Ok(())
    }

    fn reject_entry_ty(&self, entry: &KdlEntry) -> Result<(), ConfigError> {
        if let Some(ty) = entry.ty() {
            return Err(self.err(
                entry.span().offset(),
                format!(
                    "unexpected value type annotation `({})`",
                    ty.value()
                ),
            ));
        }
        Ok(())
    }

    fn reject_children(&self, node: &KdlNode) -> Result<(), ConfigError> {
        if node.children().is_some() {
            return Err(self.err(
                node.span().offset(),
                format!("`{}` does not accept a child block", node.name().value()),
            ));
        }
        Ok(())
    }

    fn split_entries<'n>(
        &self,
        node: &'n KdlNode,
    ) -> Result<(Vec<&'n KdlEntry>, Vec<(&'n str, &'n KdlEntry)>), ConfigError> {
        let mut args = Vec::new();
        let mut props = Vec::new();
        let mut seen_props = HashSet::new();
        for entry in node.entries() {
            self.reject_entry_ty(entry)?;
            match entry.name() {
                None => args.push(entry),
                Some(ident) => {
                    let key = ident.value();
                    if !seen_props.insert(key) {
                        return Err(self.err(
                            entry.span().offset(),
                            format!(
                                "duplicate property `{key}` on `{}`",
                                node.name().value()
                            ),
                        ));
                    }
                    props.push((key, entry));
                }
            }
        }
        Ok((args, props))
    }

    fn as_str<'e>(&self, entry: &'e KdlEntry, what: &str) -> Result<&'e str, ConfigError> {
        match entry.value() {
            KdlValue::String(s) => Ok(s.as_str()),
            _ => Err(self.err(entry.span().offset(), format!("{what} must be a string"))),
        }
    }

    fn as_nullable_string(
        &self,
        entry: &KdlEntry,
        what: &str,
    ) -> Result<Patch<String>, ConfigError> {
        match entry.value() {
            KdlValue::String(s) => Ok(Patch::Set(s.clone())),
            KdlValue::Null => Ok(Patch::Clear),
            _ => Err(self.err(
                entry.span().offset(),
                format!("{what} must be a string or `#null`"),
            )),
        }
    }

    fn as_string_or_int(&self, entry: &KdlEntry, what: &str) -> Result<String, ConfigError> {
        match entry.value() {
            KdlValue::String(s) => Ok(s.clone()),
            KdlValue::Integer(n) => Ok(n.to_string()),
            _ => Err(self.err(
                entry.span().offset(),
                format!("{what} must be a string or integer"),
            )),
        }
    }

    fn as_bool(&self, entry: &KdlEntry, what: &str) -> Result<bool, ConfigError> {
        match entry.value() {
            KdlValue::Bool(b) => Ok(*b),
            _ => Err(self.err(
                entry.span().offset(),
                format!("{what} must be a boolean (`#true` or `#false`)"),
            )),
        }
    }

    fn as_u32(&self, entry: &KdlEntry, what: &str) -> Result<u32, ConfigError> {
        match entry.value() {
            KdlValue::Integer(n) => u32::try_from(*n).map_err(|_| {
                self.err(
                    entry.span().offset(),
                    format!("{what} must be an unsigned 32-bit integer (got {n})"),
                )
            }),
            _ => Err(self.err(entry.span().offset(), format!("{what} must be an integer"))),
        }
    }

    fn as_usize(&self, entry: &KdlEntry, what: &str) -> Result<usize, ConfigError> {
        match entry.value() {
            KdlValue::Integer(n) => usize::try_from(*n).map_err(|_| {
                self.err(
                    entry.span().offset(),
                    format!("{what} must be a non-negative integer (got {n})"),
                )
            }),
            _ => Err(self.err(entry.span().offset(), format!("{what} must be an integer"))),
        }
    }

    fn as_time_span(&self, entry: &KdlEntry, what: &str) -> Result<TimeSpan, ConfigError> {
        let raw = self.as_str(entry, what)?;
        parse_time_span(raw).map_err(|err| self.err(entry.span().offset(), format!("{what}: {err}")))
    }

    fn as_scalar_or_null(
        &self,
        entry: &KdlEntry,
        what: &str,
    ) -> Result<Patch<ScalarValue>, ConfigError> {
        match entry.value() {
            KdlValue::Null => Ok(Patch::Clear),
            KdlValue::Bool(b) => Ok(Patch::Set(ScalarValue::Bool(*b))),
            KdlValue::Integer(n) => {
                let v = i64::try_from(*n).map_err(|_| {
                    self.err(
                        entry.span().offset(),
                        format!("{what}: integer {n} out of signed 64-bit range"),
                    )
                })?;
                Ok(Patch::Set(ScalarValue::Int(v)))
            }
            KdlValue::Float(f) => {
                if !f.is_finite() {
                    return Err(self.err(
                        entry.span().offset(),
                        format!("{what}: non-finite float is not allowed"),
                    ));
                }
                Ok(Patch::Set(ScalarValue::Float(*f)))
            }
            KdlValue::String(s) => Ok(Patch::Set(ScalarValue::Str(s.clone()))),
        }
    }

    fn parse_string_list(&self, node: &KdlNode, what: &str) -> Result<Vec<String>, ConfigError> {
        self.reject_node_ty(node)?;
        let (args, props) = self.split_entries(node)?;
        if let Some((k, entry)) = props.first() {
            return Err(self.err(
                entry.span().offset(),
                format!("unexpected property `{k}` on `{what}`"),
            ));
        }
        if !args.is_empty() && node.children().is_some() {
            return Err(self.err(
                node.span().offset(),
                format!("`{what}` cannot mix inline positional arguments and a child block"),
            ));
        }
        if !args.is_empty() {
            let mut out = Vec::with_capacity(args.len());
            for (idx, entry) in args.iter().enumerate() {
                out.push(self.as_str(entry, &format!("{what}[{idx}]"))?.to_owned());
            }
            return Ok(out);
        }
        if let Some(children) = node.children() {
            let mut out = Vec::new();
            for child in children.nodes() {
                self.reject_node_ty(child)?;
                self.reject_children(child)?;
                if child.name().value() != "-" {
                    return Err(self.err(
                        child.span().offset(),
                        format!(
                            "unexpected child node `{}` inside `{what}` (use `- \"...\"` dash items)",
                            child.name().value()
                        ),
                    ));
                }
                let (item_args, item_props) = self.split_entries(child)?;
                if let Some((k, entry)) = item_props.first() {
                    return Err(self.err(
                        entry.span().offset(),
                        format!("unexpected property `{k}` on `-` item inside `{what}`"),
                    ));
                }
                if item_args.is_empty() {
                    return Err(self.err(
                        child.span().offset(),
                        format!("`-` item inside `{what}` must have at least one string argument"),
                    ));
                }
                for entry in item_args {
                    out.push(self.as_str(entry, &format!("{what} item"))?.to_owned());
                }
            }
            return Ok(out);
        }
        Ok(Vec::new())
    }
}

fn parse_log_level(ctx: &ParseCtx<'_>, entry: &KdlEntry) -> Result<LogLevel, ConfigError> {
    let raw = ctx.as_str(entry, "log-level")?;
    match raw {
        "error" => Ok(LogLevel::Error),
        "warn" => Ok(LogLevel::Warn),
        "info" => Ok(LogLevel::Info),
        "debug" => Ok(LogLevel::Debug),
        "trace" => Ok(LogLevel::Trace),
        _ => Err(ctx.err(
            entry.span().offset(),
            format!("invalid log-level {raw:?} (expected error, warn, info, debug, or trace)"),
        )),
    }
}

fn parse_backend(ctx: &ParseCtx<'_>, entry: &KdlEntry) -> Result<Backend, ConfigError> {
    let raw = ctx.as_str(entry, "executor backend")?;
    match raw {
        "local" => Ok(Backend::Local),
        "systemd" => Ok(Backend::Systemd),
        _ => Err(ctx.err(
            entry.span().offset(),
            format!("invalid executor backend {raw:?} (expected local or systemd)"),
        )),
    }
}

fn parse_serve_mode(ctx: &ParseCtx<'_>, entry: &KdlEntry) -> Result<ServeMode, ConfigError> {
    let raw = ctx.as_str(entry, "serve mode")?;
    match raw {
        "default" => Ok(ServeMode::Default),
        "rsync-gateway" => Ok(ServeMode::RsyncGateway),
        "mirror-intel" => Ok(ServeMode::MirrorIntel),
        "git" => Ok(ServeMode::Git),
        "redir" => Ok(ServeMode::Redir),
        "redir-force" => Ok(ServeMode::RedirForce),
        "proxy" => Ok(ServeMode::Proxy),
        "ignore" => Ok(ServeMode::Ignore),
        _ => Err(ctx.err(
            entry.span().offset(),
            format!(
                "invalid serve mode {raw:?} (expected default, rsync-gateway, mirror-intel, git, redir, redir-force, proxy, or ignore)"
            ),
        )),
    }
}

fn parse_unified_mode(ctx: &ParseCtx<'_>, entry: &KdlEntry) -> Result<UnifiedMode, ConfigError> {
    let raw = ctx.as_str(entry, "serve.unified")?;
    match raw {
        "" | "default" => Ok(UnifiedMode::Default),
        "disable" => Ok(UnifiedMode::Disable),
        "proxy" => Ok(UnifiedMode::Proxy),
        _ => Err(ctx.err(
            entry.span().offset(),
            format!("invalid serve.unified {raw:?} (expected default, disable, or proxy)"),
        )),
    }
}

fn parse_listen_container(
    ctx: &ParseCtx<'_>,
    node: &KdlNode,
    section: &str,
    allow_unix_socket: bool,
) -> Result<(Option<Vec<String>>, Option<Patch<PathBuf>>), ConfigError> {
    ctx.reject_node_ty(node)?;
    let (args, props) = ctx.split_entries(node)?;
    if let Some(arg) = args.first() {
        return Err(ctx.err(
            arg.span().offset(),
            format!("unexpected positional argument on `{section}`"),
        ));
    }

    let mut prop_listen: Option<Vec<String>> = None;
    let mut unix_socket: Option<Patch<PathBuf>> = None;
    for (k, entry) in props {
        match k {
            "listen" => {
                let s = ctx.as_str(entry, &format!("{section}.listen"))?;
                prop_listen = Some(vec![s.to_owned()]);
            }
            "unix-socket" if allow_unix_socket => {
                unix_socket = Some(match ctx.as_nullable_string(entry, "api.admin.unix-socket")? {
                    Patch::Set(s) => Patch::Set(PathBuf::from(s)),
                    Patch::Clear => Patch::Clear,
                });
            }
            other => {
                return Err(ctx.err(
                    entry.span().offset(),
                    format!("unknown property `{other}` on `{section}`"),
                ));
            }
        }
    }

    let mut child_listen: Option<Vec<String>> = None;
    if let Some(children) = node.children() {
        for child in children.nodes() {
            if child.name().value() != "listen" {
                return Err(ctx.err(
                    child.span().offset(),
                    format!(
                        "unknown child node `{}` in `{section}` (only `listen` is allowed)",
                        child.name().value()
                    ),
                ));
            }
            if prop_listen.is_some() || child_listen.is_some() {
                return Err(ctx.err(
                    child.span().offset(),
                    format!(
                        "duplicate `listen` specification in `{section}` (specify either `listen=\"...\"` property or one child `listen` node)"
                    ),
                ));
            }
            child_listen = Some(ctx.parse_string_list(child, &format!("{section}.listen"))?);
        }
    }

    Ok((prop_listen.or(child_listen), unix_socket))
}

fn parse_sync_layer(ctx: &ParseCtx<'_>, node: &KdlNode) -> Result<SyncLayer, ConfigError> {
    ctx.reject_node_ty(node)?;
    let (args, props) = ctx.split_entries(node)?;

    if !args.is_empty() {
        if args.len() == 1 && ctx.as_str(args[0], "sync mode")? == "external" {
            if let Some((k, entry)) = props.first() {
                return Err(ctx.err(
                    entry.span().offset(),
                    format!("`sync external` does not accept property `{k}`"),
                ));
            }
            ctx.reject_children(node)?;
            return Ok(SyncLayer {
                external: true,
                ..SyncLayer::default()
            });
        }
        return Err(ctx.err(
            args[0].span().offset(),
            "unexpected positional argument on `sync` (only `sync external` is allowed)",
        ));
    }

    let mut layer = SyncLayer::default();
    for (k, entry) in props {
        match k {
            "enabled" => layer.enabled = Some(ctx.as_bool(entry, "sync.enabled")?),
            "script" => layer.script = Some(ctx.as_str(entry, "sync.script")?.to_owned()),
            "interval" => layer.interval = Some(ctx.as_str(entry, "sync.interval")?.to_owned()),
            "timeout" => layer.timeout = Some(ctx.as_nullable_string(entry, "sync.timeout")?),
            "max-attempts" => layer.max_attempts = Some(ctx.as_u32(entry, "sync.max-attempts")?),
            "retry-interval" => {
                layer.retry_interval = Some(ctx.as_str(entry, "sync.retry-interval")?.to_owned())
            }
            "rlimit-mem" => {
                layer.rlimit_mem = Some(ctx.as_nullable_string(entry, "sync.rlimit-mem")?)
            }
            "source" => layer.source = Some(ctx.as_nullable_string(entry, "sync.source")?),
            "path" => layer.path = Some(ctx.as_nullable_string(entry, "sync.path")?),
            other => {
                return Err(ctx.err(
                    entry.span().offset(),
                    format!("unknown property `{other}` on `sync`"),
                ));
            }
        }
    }

    if let Some(children) = node.children() {
        let mut seen_args = false;
        let mut seen_append_args = false;
        let mut seen_env = false;
        for child in children.nodes() {
            match child.name().value() {
                "args" => {
                    if seen_args {
                        return Err(ctx.err(
                            child.span().offset(),
                            "duplicate `args` node in `sync`",
                        ));
                    }
                    seen_args = true;
                    layer.args = Some(ctx.parse_string_list(child, "sync.args")?);
                }
                "append-args" => {
                    if seen_append_args {
                        return Err(ctx.err(
                            child.span().offset(),
                            "duplicate `append-args` node in `sync`",
                        ));
                    }
                    seen_append_args = true;
                    layer.append_args = ctx.parse_string_list(child, "sync.append-args")?;
                }
                "env" => {
                    if seen_env {
                        return Err(ctx.err(
                            child.span().offset(),
                            "duplicate `env` node in `sync`",
                        ));
                    }
                    seen_env = true;
                    ctx.reject_node_ty(child)?;
                    ctx.reject_children(child)?;
                    let (env_args, env_props) = ctx.split_entries(child)?;
                    if let Some(arg) = env_args.first() {
                        return Err(ctx.err(
                            arg.span().offset(),
                            "`env` takes `key=value` properties, not positional arguments",
                        ));
                    }
                    for (ek, eentry) in env_props {
                        let val = ctx.as_scalar_or_null(eentry, &format!("sync.env.{ek}"))?;
                        layer.env.insert(ek.to_owned(), val);
                    }
                }
                other => {
                    return Err(ctx.err(
                        child.span().offset(),
                        format!(
                            "unknown child node `{other}` in `sync` (expected `args`, `append-args`, or `env`)"
                        ),
                    ));
                }
            }
        }
    }

    Ok(layer)
}

fn parse_serve_layer(ctx: &ParseCtx<'_>, node: &KdlNode) -> Result<ServeLayer, ConfigError> {
    ctx.reject_node_ty(node)?;
    let (args, props) = ctx.split_entries(node)?;
    let mut layer = ServeLayer::default();

    if args.len() > 1 {
        return Err(ctx.err(
            args[1].span().offset(),
            "`serve` accepts at most one positional mode argument (use inline properties like `target=\"...\"` or `proxy-to=\"...\"`)",
        ));
    }
    if let Some(mode_arg) = args.first() {
        layer.mode = Some(parse_serve_mode(ctx, mode_arg)?);
    }

    for (k, entry) in props {
        match k {
            "path" => layer.path = Some(ctx.as_nullable_string(entry, "serve.path")?),
            "target" => layer.target = Some(ctx.as_nullable_string(entry, "serve.target")?),
            "proxy-to" => layer.proxy_to = Some(ctx.as_nullable_string(entry, "serve.proxy-to")?),
            "s3-bucket" => {
                layer.s3_bucket = Some(ctx.as_nullable_string(entry, "serve.s3-bucket")?)
            }
            "strip-prefix" => {
                layer.strip_prefix = Some(ctx.as_bool(entry, "serve.strip-prefix")?)
            }
            "show-hidden" => {
                layer.show_hidden = Some(match entry.value() {
                    KdlValue::Bool(b) => ShowHidden::Bool(*b),
                    KdlValue::String(s) => ShowHidden::Path(s.clone()),
                    _ => {
                        return Err(ctx.err(
                            entry.span().offset(),
                            "serve.show-hidden must be a boolean or string",
                        ));
                    }
                });
            }
            "no-redir-http" => {
                layer.no_redir_http = Some(ctx.as_bool(entry, "serve.no-redir-http")?)
            }
            "no-direct-serve" => {
                layer.no_direct_serve = Some(ctx.as_bool(entry, "serve.no-direct-serve")?)
            }
            "subdomain" => {
                layer.subdomain = Some(ctx.as_nullable_string(entry, "serve.subdomain")?)
            }
            "unified" => layer.unified = Some(parse_unified_mode(ctx, entry)?),
            other => {
                return Err(ctx.err(
                    entry.span().offset(),
                    format!("unknown property `{other}` on `serve`"),
                ));
            }
        }
    }

    if let Some(children) = node.children() {
        let mut seen_extra = false;
        for child in children.nodes() {
            match child.name().value() {
                "extra-directives" => {
                    if seen_extra {
                        return Err(ctx.err(
                            child.span().offset(),
                            "duplicate `extra-directives` node in `serve`",
                        ));
                    }
                    seen_extra = true;
                    layer.extra_directives =
                        Some(ctx.parse_string_list(child, "serve.extra-directives")?);
                }
                other => {
                    return Err(ctx.err(
                        child.span().offset(),
                        format!(
                            "unknown child node `{other}` in `serve` (only `extra-directives` is allowed)"
                        ),
                    ));
                }
            }
        }
    }

    Ok(layer)
}

fn parse_mirrorz_layer(ctx: &ParseCtx<'_>, node: &KdlNode) -> Result<MirrorzLayer, ConfigError> {
    ctx.reject_node_ty(node)?;
    ctx.reject_children(node)?;
    let (args, props) = ctx.split_entries(node)?;
    if let Some(arg) = args.first() {
        return Err(ctx.err(
            arg.span().offset(),
            "`mirrorz` takes inline properties, not positional arguments",
        ));
    }

    let mut layer = MirrorzLayer::default();
    for (k, entry) in props {
        match k {
            "publish" => layer.publish = Some(ctx.as_bool(entry, "mirrorz.publish")?),
            "upstream" => {
                layer.upstream = Some(ctx.as_nullable_string(entry, "mirrorz.upstream")?)
            }
            "link-to" => layer.link_to = Some(ctx.as_nullable_string(entry, "mirrorz.link-to")?),
            "url" => layer.url = Some(ctx.as_nullable_string(entry, "mirrorz.url")?),
            other => {
                return Err(ctx.err(
                    entry.span().offset(),
                    format!("unknown property `{other}` on `mirrorz`"),
                ));
            }
        }
    }
    Ok(layer)
}

fn is_valid_param_name(name: &str) -> bool {
    let mut bytes = name.bytes();
    let Some(first) = bytes.next() else {
        return false;
    };
    if !(first.is_ascii_alphabetic() || first == b'_') {
        return false;
    }
    bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// Parses a single KDL v2.0.0 configuration document and merges it into `acc`
/// following Sisyphus v0.1.0 typed multi-file layering rules.
pub(crate) fn parse_kdl_into(
    source_name: &str,
    input: &str,
    acc: &mut RawConfig,
) -> Result<(), ConfigError> {
    let doc = KdlDocument::parse(input).map_err(|err| ConfigError::KdlSyntax {
        source_name: source_name.to_owned(),
        message: err.to_string(),
    })?;
    let ctx = ParseCtx { source_name, input };

    let mut seen_log_level = false;
    let mut seen_scheduler = false;
    let mut seen_metrics = false;
    let mut seen_api = false;
    let mut seen_executor = false;
    let mut seen_defaults = false;

    for node in doc.nodes() {
        match node.name().value() {
            "log-level" => {
                if seen_log_level {
                    return Err(ctx.err(
                        node.span().offset(),
                        "duplicate `log-level` node in the same file",
                    ));
                }
                seen_log_level = true;
                ctx.reject_node_ty(node)?;
                ctx.reject_children(node)?;
                let (args, props) = ctx.split_entries(node)?;
                if let Some((k, entry)) = props.first() {
                    return Err(ctx.err(
                        entry.span().offset(),
                        format!("unexpected property `{k}` on `log-level`"),
                    ));
                }
                if args.len() != 1 {
                    return Err(ctx.err(
                        node.span().offset(),
                        "`log-level` requires exactly one positional level argument",
                    ));
                }
                acc.log_level = Some(parse_log_level(&ctx, args[0])?);
            }
            "scheduler" => {
                if seen_scheduler {
                    return Err(ctx.err(
                        node.span().offset(),
                        "duplicate `scheduler` node in the same file",
                    ));
                }
                seen_scheduler = true;
                ctx.reject_node_ty(node)?;
                ctx.reject_children(node)?;
                let (args, props) = ctx.split_entries(node)?;
                if let Some(arg) = args.first() {
                    return Err(ctx.err(
                        arg.span().offset(),
                        "unexpected positional argument on `scheduler`",
                    ));
                }
                for (k, entry) in props {
                    match k {
                        "poll-interval" => {
                            acc.scheduler.poll_interval =
                                Some(ctx.as_time_span(entry, "scheduler.poll-interval")?);
                        }
                        "concurrent-limit" => {
                            acc.scheduler.concurrent_limit =
                                Some(ctx.as_usize(entry, "scheduler.concurrent-limit")?);
                        }
                        "checkpoint" => {
                            acc.scheduler.checkpoint = Some(
                                match ctx.as_nullable_string(entry, "scheduler.checkpoint")? {
                                    Patch::Set(s) => Patch::Set(PathBuf::from(s)),
                                    Patch::Clear => Patch::Clear,
                                },
                            );
                        }
                        other => {
                            return Err(ctx.err(
                                entry.span().offset(),
                                format!("unknown property `{other}` on `scheduler`"),
                            ));
                        }
                    }
                }
            }
            "metrics" => {
                if seen_metrics {
                    return Err(ctx.err(
                        node.span().offset(),
                        "duplicate `metrics` node in the same file",
                    ));
                }
                seen_metrics = true;
                let (listen, _) = parse_listen_container(&ctx, node, "metrics", false)?;
                if listen.is_some() {
                    acc.metrics.listen = listen;
                }
            }
            "api" => {
                if seen_api {
                    return Err(ctx.err(
                        node.span().offset(),
                        "duplicate `api` node in the same file",
                    ));
                }
                seen_api = true;
                ctx.reject_node_ty(node)?;
                let (args, props) = ctx.split_entries(node)?;
                if let Some(arg) = args.first() {
                    return Err(ctx.err(
                        arg.span().offset(),
                        "unexpected positional argument on `api`",
                    ));
                }
                if let Some((k, entry)) = props.first() {
                    return Err(ctx.err(
                        entry.span().offset(),
                        format!("unexpected property `{k}` on `api`"),
                    ));
                }
                if let Some(children) = node.children() {
                    let mut seen_public = false;
                    let mut seen_admin = false;
                    for child in children.nodes() {
                        match child.name().value() {
                            "public" => {
                                if seen_public {
                                    return Err(ctx.err(
                                        child.span().offset(),
                                        "duplicate `public` node inside `api`",
                                    ));
                                }
                                seen_public = true;
                                let (listen, _) =
                                    parse_listen_container(&ctx, child, "api.public", false)?;
                                if listen.is_some() {
                                    acc.api.public.listen = listen;
                                }
                            }
                            "admin" => {
                                if seen_admin {
                                    return Err(ctx.err(
                                        child.span().offset(),
                                        "duplicate `admin` node inside `api`",
                                    ));
                                }
                                seen_admin = true;
                                let (listen, unix_socket) =
                                    parse_listen_container(&ctx, child, "api.admin", true)?;
                                if listen.is_some() {
                                    acc.api.admin.listen = listen;
                                }
                                if unix_socket.is_some() {
                                    acc.api.admin.unix_socket = unix_socket;
                                }
                            }
                            other => {
                                return Err(ctx.err(
                                    child.span().offset(),
                                    format!(
                                        "unknown child node `{other}` in `api` (expected `public` or `admin`)"
                                    ),
                                ));
                            }
                        }
                    }
                }
            }
            "executor" => {
                if seen_executor {
                    return Err(ctx.err(
                        node.span().offset(),
                        "duplicate `executor` node in the same file",
                    ));
                }
                seen_executor = true;
                ctx.reject_node_ty(node)?;
                ctx.reject_children(node)?;
                let (args, props) = ctx.split_entries(node)?;
                if args.len() > 1 {
                    return Err(ctx.err(
                        args[1].span().offset(),
                        "`executor` accepts at most one positional backend argument (`local` or `systemd`)",
                    ));
                }
                if let Some(arg) = args.first() {
                    acc.executor.backend = Some(parse_backend(&ctx, arg)?);
                }
                for (k, entry) in props {
                    match k {
                        "unit-template" => {
                            acc.executor.systemd.unit_template =
                                Some(ctx.as_str(entry, "executor.unit-template")?.to_owned());
                        }
                        "slice" => {
                            acc.executor.systemd.slice =
                                Some(ctx.as_str(entry, "executor.slice")?.to_owned());
                        }
                        "runs-dir" => {
                            acc.executor.systemd.runs_dir = Some(
                                match ctx.as_nullable_string(entry, "executor.runs-dir")? {
                                    Patch::Set(s) => Patch::Set(PathBuf::from(s)),
                                    Patch::Clear => Patch::Clear,
                                },
                            );
                        }
                        "stop-on-exit" => {
                            acc.executor.systemd.stop_on_exit =
                                Some(ctx.as_bool(entry, "executor.stop-on-exit")?);
                        }
                        "record-missing-grace" => {
                            acc.executor.systemd.record_missing_grace =
                                Some(ctx.as_time_span(entry, "executor.record-missing-grace")?);
                        }
                        other => {
                            return Err(ctx.err(
                                entry.span().offset(),
                                format!("unknown property `{other}` on `executor`"),
                            ));
                        }
                    }
                }
            }
            "defaults" => {
                if seen_defaults {
                    return Err(ctx.err(
                        node.span().offset(),
                        "duplicate `defaults` node in the same file",
                    ));
                }
                seen_defaults = true;
                ctx.reject_node_ty(node)?;
                let (args, props) = ctx.split_entries(node)?;
                if let Some(arg) = args.first() {
                    return Err(ctx.err(
                        arg.span().offset(),
                        "unexpected positional argument on `defaults`",
                    ));
                }
                if let Some((k, entry)) = props.first() {
                    return Err(ctx.err(
                        entry.span().offset(),
                        format!("unexpected property `{k}` on `defaults`"),
                    ));
                }
                if let Some(children) = node.children() {
                    let mut seen_sync = false;
                    let mut seen_serve = false;
                    let mut seen_mirrorz = false;
                    for child in children.nodes() {
                        match child.name().value() {
                            "sync" => {
                                if seen_sync {
                                    return Err(ctx.err(
                                        child.span().offset(),
                                        "duplicate `sync` node in `defaults`",
                                    ));
                                }
                                seen_sync = true;
                                let layer = parse_sync_layer(&ctx, child)?;
                                if layer.external {
                                    return Err(ctx.err(
                                        child.span().offset(),
                                        "`sync external` is not allowed in `defaults`",
                                    ));
                                }
                                acc.defaults.sync.merge_from(layer);
                            }
                            "serve" => {
                                if seen_serve {
                                    return Err(ctx.err(
                                        child.span().offset(),
                                        "duplicate `serve` node in `defaults`",
                                    ));
                                }
                                seen_serve = true;
                                acc.defaults
                                    .serve
                                    .merge_from(parse_serve_layer(&ctx, child)?);
                            }
                            "mirrorz" => {
                                if seen_mirrorz {
                                    return Err(ctx.err(
                                        child.span().offset(),
                                        "duplicate `mirrorz` node in `defaults`",
                                    ));
                                }
                                seen_mirrorz = true;
                                acc.defaults
                                    .mirrorz
                                    .merge_from(parse_mirrorz_layer(&ctx, child)?);
                            }
                            other => {
                                return Err(ctx.err(
                                    child.span().offset(),
                                    format!(
                                        "unknown child node `{other}` in `defaults` (expected `sync`, `serve`, or `mirrorz`)"
                                    ),
                                ));
                            }
                        }
                    }
                }
            }
            "template" => {
                ctx.reject_node_ty(node)?;
                let (args, props) = ctx.split_entries(node)?;
                if args.len() != 1 {
                    return Err(ctx.err(
                        node.span().offset(),
                        "`template` requires exactly one positional template name argument",
                    ));
                }
                let tpl_name = ctx.as_str(args[0], "template name")?.to_owned();
                if tpl_name.trim().is_empty() {
                    return Err(ctx.err(
                        args[0].span().offset(),
                        "template name must not be empty",
                    ));
                }
                if acc.templates.contains_key(&tpl_name) {
                    return Err(ctx.err(
                        node.span().offset(),
                        format!("duplicate template definition {tpl_name:?}"),
                    ));
                }

                let mut tpl = RawTemplateConfig::default();
                for (k, entry) in props {
                    match k {
                        "extends" => {
                            tpl.extends = Some(ctx.as_str(entry, "template.extends")?.to_owned());
                        }
                        other => {
                            return Err(ctx.err(
                                entry.span().offset(),
                                format!("unknown property `{other}` on `template`"),
                            ));
                        }
                    }
                }

                if let Some(children) = node.children() {
                    let mut seen_sync = false;
                    let mut seen_serve = false;
                    let mut seen_mirrorz = false;
                    for child in children.nodes() {
                        match child.name().value() {
                            "param" => {
                                ctx.reject_node_ty(child)?;
                                ctx.reject_children(child)?;
                                let (pargs, pprops) = ctx.split_entries(child)?;
                                if pargs.len() != 1 {
                                    return Err(ctx.err(
                                        child.span().offset(),
                                        "`param` requires exactly one positional parameter name",
                                    ));
                                }
                                let pname = ctx.as_str(pargs[0], "param name")?.to_owned();
                                if pname == "name" || pname == "hidden" {
                                    return Err(ctx.err(
                                        pargs[0].span().offset(),
                                        format!(
                                            "param name {pname:?} is reserved and cannot be declared on template {tpl_name:?}"
                                        ),
                                    ));
                                }
                                if !is_valid_param_name(&pname) {
                                    return Err(ctx.err(
                                        pargs[0].span().offset(),
                                        format!(
                                            "invalid param name {pname:?} on template {tpl_name:?} (must match ^[A-Za-z_][A-Za-z0-9_-]*$)"
                                        ),
                                    ));
                                }
                                if tpl.params.contains_key(&pname) {
                                    return Err(ctx.err(
                                        child.span().offset(),
                                        format!(
                                            "duplicate param {pname:?} on template {tpl_name:?}"
                                        ),
                                    ));
                                }
                                let mut default_val = None;
                                for (pk, pentry) in pprops {
                                    match pk {
                                        "default" => {
                                            default_val = Some(ctx.as_string_or_int(
                                                pentry,
                                                &format!("template {tpl_name:?} param {pname:?} default"),
                                            )?);
                                        }
                                        other => {
                                            return Err(ctx.err(
                                                pentry.span().offset(),
                                                format!("unknown property `{other}` on `param`"),
                                            ));
                                        }
                                    }
                                }
                                tpl.params.insert(pname, default_val);
                            }
                            "sync" => {
                                if seen_sync {
                                    return Err(ctx.err(
                                        child.span().offset(),
                                        format!("duplicate `sync` node in template {tpl_name:?}"),
                                    ));
                                }
                                seen_sync = true;
                                tpl.sync = parse_sync_layer(&ctx, child)?;
                            }
                            "serve" => {
                                if seen_serve {
                                    return Err(ctx.err(
                                        child.span().offset(),
                                        format!("duplicate `serve` node in template {tpl_name:?}"),
                                    ));
                                }
                                seen_serve = true;
                                tpl.serve = parse_serve_layer(&ctx, child)?;
                            }
                            "mirrorz" => {
                                if seen_mirrorz {
                                    return Err(ctx.err(
                                        child.span().offset(),
                                        format!("duplicate `mirrorz` node in template {tpl_name:?}"),
                                    ));
                                }
                                seen_mirrorz = true;
                                tpl.mirrorz = parse_mirrorz_layer(&ctx, child)?;
                            }
                            other => {
                                return Err(ctx.err(
                                    child.span().offset(),
                                    format!(
                                        "unknown child node `{other}` in template {tpl_name:?} (expected `param`, `sync`, `serve`, or `mirrorz`)"
                                    ),
                                ));
                            }
                        }
                    }
                }

                acc.templates.insert(tpl_name, tpl);
            }
            "repo" => {
                let template = node.ty().map(|t| t.value().to_owned());
                let (args, props) = ctx.split_entries(node)?;
                if args.len() != 1 {
                    return Err(ctx.err(
                        node.span().offset(),
                        "`repo` requires exactly one positional repository name argument",
                    ));
                }
                let repo_name = ctx.as_str(args[0], "repo name")?.to_owned();
                if acc.repos.contains_key(&repo_name) {
                    return Err(ctx.err(
                        node.span().offset(),
                        format!("duplicate repo definition {repo_name:?}"),
                    ));
                }

                let mut repo = RawRepoConfig {
                    template: template.clone(),
                    ..RawRepoConfig::default()
                };

                for (k, entry) in props {
                    if k == "hidden" {
                        repo.hidden = ctx.as_bool(entry, &format!("repo {repo_name:?}.hidden"))?;
                    } else if template.is_some() {
                        let val = ctx.as_string_or_int(
                            entry,
                            &format!("repo {repo_name:?} template parameter `{k}`"),
                        )?;
                        repo.template_params.insert(k.to_owned(), val);
                    } else {
                        return Err(ctx.err(
                            entry.span().offset(),
                            format!(
                                "unknown property `{k}` on untemplated repo {repo_name:?} (only `hidden` is allowed without a `(<template>)` type annotation)"
                            ),
                        ));
                    }
                }

                if let Some(children) = node.children() {
                    let mut seen_sync = false;
                    let mut seen_serve = false;
                    let mut seen_mirrorz = false;
                    for child in children.nodes() {
                        match child.name().value() {
                            "sync" => {
                                if seen_sync {
                                    return Err(ctx.err(
                                        child.span().offset(),
                                        format!("duplicate `sync` node in repo {repo_name:?}"),
                                    ));
                                }
                                seen_sync = true;
                                repo.sync = parse_sync_layer(&ctx, child)?;
                            }
                            "serve" => {
                                if seen_serve {
                                    return Err(ctx.err(
                                        child.span().offset(),
                                        format!("duplicate `serve` node in repo {repo_name:?}"),
                                    ));
                                }
                                seen_serve = true;
                                repo.serve = parse_serve_layer(&ctx, child)?;
                            }
                            "mirrorz" => {
                                if seen_mirrorz {
                                    return Err(ctx.err(
                                        child.span().offset(),
                                        format!("duplicate `mirrorz` node in repo {repo_name:?}"),
                                    ));
                                }
                                seen_mirrorz = true;
                                repo.mirrorz = parse_mirrorz_layer(&ctx, child)?;
                            }
                            other => {
                                return Err(ctx.err(
                                    child.span().offset(),
                                    format!(
                                        "unknown child node `{other}` in repo {repo_name:?} (expected `sync`, `serve`, or `mirrorz`)"
                                    ),
                                ));
                            }
                        }
                    }
                }

                acc.repos.insert(repo_name, repo);
            }
            other => {
                return Err(ctx.err(
                    node.span().offset(),
                    format!(
                        "unknown top-level node `{other}` (expected `log-level`, `scheduler`, `metrics`, `api`, `executor`, `defaults`, `template`, or `repo`)"
                    ),
                ));
            }
        }
    }

    Ok(())
}
