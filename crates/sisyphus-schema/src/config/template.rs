use std::collections::{BTreeMap, HashSet};

use indexmap::IndexMap;

use super::ConfigError;
use super::raw::{MirrorzLayer, Patch, RawTemplateConfig, ServeLayer, SyncLayer};
use super::{ScalarValue, ShowHidden};

/// Escapes `{` and `}` as `{{` and `}}` so a caller-supplied literal value
/// interpolated into a Phase-C field (`path`, `args`, `append-args`) is never
/// re-interpreted as a placeholder during Phase C.
fn escape_braces(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '{' => out.push_str("{{"),
            '}' => out.push_str("}}"),
            other => out.push(other),
        }
    }
    out
}

/// Validates that every placeholder in a template string is known before any
/// repo instantiates the template.
pub(crate) fn validate_template_placeholders(
    ctx: &str,
    input: &str,
    declared_params: &IndexMap<String, Option<String>>,
    allow_phase_c_builtins: bool,
) -> Result<(), ConfigError> {
    let mut chars = input.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '{' => {
                if chars.peek() == Some(&'{') {
                    chars.next();
                    continue;
                }
                let mut key = String::new();
                let mut closed = false;
                for c in chars.by_ref() {
                    if c == '}' {
                        closed = true;
                        break;
                    }
                    if c == '{' {
                        return Err(ConfigError::Validation(format!(
                            "{ctx}: nested '{{' inside placeholder"
                        )));
                    }
                    key.push(c);
                }
                if !closed {
                    return Err(ConfigError::Validation(format!(
                        "{ctx}: unterminated '{{' placeholder (escape literal braces as '{{{{')"
                    )));
                }
                if key.is_empty() {
                    return Err(ConfigError::Validation(format!(
                        "{ctx}: empty placeholder '{{}}' is not allowed"
                    )));
                }
                let is_known = key == "name"
                    || declared_params.contains_key(&key)
                    || (allow_phase_c_builtins && matches!(key.as_str(), "source" | "path"));
                if !is_known {
                    return Err(ConfigError::Validation(format!(
                        "{ctx}: unknown placeholder '{{{key}}}'"
                    )));
                }
            }
            '}' => {
                if chars.peek() == Some(&'}') {
                    chars.next();
                    continue;
                }
                return Err(ConfigError::Validation(format!(
                    "{ctx}: unmatched '}}' (escape literal braces as '}}}}')"
                )));
            }
            _ => {}
        }
    }
    Ok(())
}

/// Single-pass template substitution (Phase A).
///
/// - When `for_phase_c_field` is `true` (`sync.path`, `serve.path`, `sync.args`,
///   `sync.append-args`):
///   - `{{` / `}}` are preserved for Phase C to unescape once.
///   - `{name}` and declared `{param}` values are inserted with braces escaped so
///     Phase C never re-expands caller-supplied text.
///   - Unbound `{source}` / `{path}` placeholders are preserved for Phase C when
///     `allow_phase_c_builtins` is `true`.
/// - When `for_phase_c_field` is `false` (all other template fields, e.g.
///   `serve.target`, `sync.source`, `sync.interval`, `sync.env`, `mirrorz.*`):
///   - `{{` -> `{`, `}}` -> `}` (single-pass unescape).
///   - `{name}` and declared `{param}` values are inserted verbatim (non-recursive).
pub(crate) fn substitute_template_str(
    ctx: &str,
    input: &str,
    vars: &BTreeMap<String, String>,
    for_phase_c_field: bool,
    allow_phase_c_builtins: bool,
) -> Result<String, ConfigError> {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '{' => {
                if chars.peek() == Some(&'{') {
                    chars.next();
                    if for_phase_c_field {
                        out.push_str("{{");
                    } else {
                        out.push('{');
                    }
                    continue;
                }
                let mut key = String::new();
                let mut closed = false;
                for c in chars.by_ref() {
                    if c == '}' {
                        closed = true;
                        break;
                    }
                    if c == '{' {
                        return Err(ConfigError::Validation(format!(
                            "{ctx}: nested '{{' inside placeholder"
                        )));
                    }
                    key.push(c);
                }
                if !closed {
                    return Err(ConfigError::Validation(format!(
                        "{ctx}: unterminated '{{' placeholder"
                    )));
                }
                if let Some(val) = vars.get(&key) {
                    if for_phase_c_field {
                        out.push_str(&escape_braces(val));
                    } else {
                        out.push_str(val);
                    }
                } else if for_phase_c_field
                    && allow_phase_c_builtins
                    && matches!(key.as_str(), "source" | "path")
                {
                    out.push('{');
                    out.push_str(&key);
                    out.push('}');
                } else {
                    return Err(ConfigError::Validation(format!(
                        "{ctx}: unknown placeholder '{{{key}}}'"
                    )));
                }
            }
            '}' => {
                if chars.peek() == Some(&'}') {
                    chars.next();
                    if for_phase_c_field {
                        out.push_str("}}");
                    } else {
                        out.push('}');
                    }
                    continue;
                }
                return Err(ConfigError::Validation(format!(
                    "{ctx}: unmatched '}}' (escape literal braces as '}}}}')"
                )));
            }
            other => out.push(other),
        }
    }
    Ok(out)
}

/// Post-merge scoped interpolation (Phase C) for `sync.path`, `serve.path`,
/// and `sync.args`.
pub(crate) fn interpolate_scoped_str(
    ctx: &str,
    input: &str,
    allow_source_and_path: bool,
    name: &str,
    source: Option<&str>,
    path: Option<&str>,
) -> Result<String, ConfigError> {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '{' => {
                if chars.peek() == Some(&'{') {
                    chars.next();
                    out.push('{');
                    continue;
                }
                let mut key = String::new();
                let mut closed = false;
                for c in chars.by_ref() {
                    if c == '}' {
                        closed = true;
                        break;
                    }
                    if c == '{' {
                        return Err(ConfigError::Validation(format!(
                            "{ctx}: nested '{{' inside placeholder"
                        )));
                    }
                    key.push(c);
                }
                if !closed {
                    return Err(ConfigError::Validation(format!(
                        "{ctx}: unterminated '{{' placeholder (escape literal braces as '{{{{')"
                    )));
                }
                match key.as_str() {
                    "name" => out.push_str(name),
                    "source" if allow_source_and_path => {
                        let Some(src) = source else {
                            return Err(ConfigError::Validation(format!(
                                "{ctx}: references '{{source}}' but `sync.source` is not set"
                            )));
                        };
                        out.push_str(src);
                    }
                    "path" if allow_source_and_path => {
                        let Some(p) = path else {
                            return Err(ConfigError::Validation(format!(
                                "{ctx}: references '{{path}}' but `sync.path` is not set"
                            )));
                        };
                        out.push_str(p);
                    }
                    _ => {
                        let allowed = if allow_source_and_path {
                            "{name}, {source}, {path}"
                        } else {
                            "{name}"
                        };
                        return Err(ConfigError::Validation(format!(
                            "{ctx}: unknown placeholder '{{{key}}}' (allowed: {allowed})"
                        )));
                    }
                }
            }
            '}' => {
                if chars.peek() == Some(&'}') {
                    chars.next();
                    out.push('}');
                    continue;
                }
                return Err(ConfigError::Validation(format!(
                    "{ctx}: unmatched '}}' (escape literal braces as '}}}}')"
                )));
            }
            other => out.push(other),
        }
    }
    Ok(out)
}

#[derive(Debug, Clone)]
pub(crate) struct ResolvedTemplateChain {
    /// Ordered from root ancestor to leaf template.
    pub chain: Vec<String>,
    /// Merged parameter declarations (`param_name -> optional default string`).
    pub params: IndexMap<String, Option<String>>,
}

/// Validates all template `extends` chains (missing parents, cycles) and computes
/// each template's flattened inheritance chain and merged parameter definitions.
pub(crate) fn resolve_template_chains(
    templates: &IndexMap<String, RawTemplateConfig>,
) -> Result<IndexMap<String, ResolvedTemplateChain>, ConfigError> {
    let mut resolved = IndexMap::with_capacity(templates.len());

    for name in templates.keys() {
        let mut chain = Vec::new();
        let mut visiting = HashSet::new();
        let mut cur = name.as_str();
        loop {
            if !visiting.insert(cur) {
                return Err(ConfigError::Validation(format!(
                    "template inheritance cycle detected involving {cur:?}"
                )));
            }
            chain.push(cur.to_owned());
            let tpl = templates.get(cur).ok_or_else(|| {
                ConfigError::Validation(format!("unknown parent template {cur:?}"))
            })?;
            match tpl.extends.as_deref() {
                Some(parent) => {
                    if !templates.contains_key(parent) {
                        return Err(ConfigError::Validation(format!(
                            "template {cur:?} extends unknown template {parent:?}"
                        )));
                    }
                    cur = parent;
                }
                None => break,
            }
        }
        chain.reverse();

        let mut params: IndexMap<String, Option<String>> = IndexMap::new();
        for tpl_name in &chain {
            let tpl = &templates[tpl_name];
            for (k, default_val) in &tpl.params {
                match params.get_mut(k) {
                    Some(existing_default) => {
                        if default_val.is_some() {
                            *existing_default = default_val.clone();
                        }
                    }
                    None => {
                        params.insert(k.clone(), default_val.clone());
                    }
                }
            }
        }

        // Validate param defaults only reference `{name}`.
        for (param_name, default_val) in &params {
            if let Some(def) = default_val {
                validate_template_placeholders(
                    &format!("template {name:?} param {param_name:?} default"),
                    def,
                    &IndexMap::new(),
                    false,
                )?;
            }
        }

        // Validate placeholders across the leaf template's own layers against all
        // params visible in its chain.
        let leaf = &templates[name];
        validate_template_layer_placeholders(name, leaf, &params)?;

        resolved.insert(name.clone(), ResolvedTemplateChain { chain, params });
    }

    Ok(resolved)
}

fn validate_template_layer_placeholders(
    tpl_name: &str,
    tpl: &RawTemplateConfig,
    params: &IndexMap<String, Option<String>>,
) -> Result<(), ConfigError> {
    let ctx = format!("template {tpl_name:?}");
    let s = &tpl.sync;
    if let Some(v) = &s.script {
        validate_template_placeholders(&format!("{ctx}.sync.script"), v, params, false)?;
    }
    if let Some(v) = &s.interval {
        validate_template_placeholders(&format!("{ctx}.sync.interval"), v, params, false)?;
    }
    if let Some(Patch::Set(v)) = &s.timeout {
        validate_template_placeholders(&format!("{ctx}.sync.timeout"), v, params, false)?;
    }
    if let Some(v) = &s.retry_interval {
        validate_template_placeholders(&format!("{ctx}.sync.retry_interval"), v, params, false)?;
    }
    if let Some(Patch::Set(v)) = &s.rlimit_mem {
        validate_template_placeholders(&format!("{ctx}.sync.rlimit_mem"), v, params, false)?;
    }
    if let Some(Patch::Set(v)) = &s.source {
        validate_template_placeholders(&format!("{ctx}.sync.source"), v, params, false)?;
    }
    if let Some(Patch::Set(v)) = &s.path {
        validate_template_placeholders(&format!("{ctx}.sync.path"), v, params, false)?;
    }
    if let Some(args) = &s.args {
        for (i, a) in args.iter().enumerate() {
            validate_template_placeholders(&format!("{ctx}.sync.args[{i}]"), a, params, true)?;
        }
    }
    for (i, a) in s.append_args.iter().enumerate() {
        validate_template_placeholders(&format!("{ctx}.sync.append_args[{i}]"), a, params, true)?;
    }
    for (k, patch) in &s.env {
        if let Patch::Set(ScalarValue::Str(v)) = patch {
            validate_template_placeholders(&format!("{ctx}.sync.env.{k}"), v, params, false)?;
        }
    }

    let sv = &tpl.serve;
    if let Some(Patch::Set(v)) = &sv.path {
        validate_template_placeholders(&format!("{ctx}.serve.path"), v, params, false)?;
    }
    if let Some(Patch::Set(v)) = &sv.target {
        validate_template_placeholders(&format!("{ctx}.serve.target"), v, params, false)?;
    }
    if let Some(Patch::Set(v)) = &sv.proxy_to {
        validate_template_placeholders(&format!("{ctx}.serve.proxy_to"), v, params, false)?;
    }
    if let Some(Patch::Set(v)) = &sv.s3_bucket {
        validate_template_placeholders(&format!("{ctx}.serve.s3_bucket"), v, params, false)?;
    }
    if let Some(ShowHidden::Path(v)) = &sv.show_hidden {
        validate_template_placeholders(&format!("{ctx}.serve.show_hidden"), v, params, false)?;
    }
    if let Some(Patch::Set(v)) = &sv.subdomain {
        validate_template_placeholders(&format!("{ctx}.serve.subdomain"), v, params, false)?;
    }
    if let Some(dirs) = &sv.extra_directives {
        for (i, d) in dirs.iter().enumerate() {
            validate_template_placeholders(
                &format!("{ctx}.serve.extra_directives[{i}]"),
                d,
                params,
                false,
            )?;
        }
    }

    let mz = &tpl.mirrorz;
    if let Some(Patch::Set(v)) = &mz.upstream {
        validate_template_placeholders(&format!("{ctx}.mirrorz.upstream"), v, params, false)?;
    }
    if let Some(Patch::Set(v)) = &mz.link_to {
        validate_template_placeholders(&format!("{ctx}.mirrorz.link_to"), v, params, false)?;
    }
    if let Some(Patch::Set(v)) = &mz.url {
        validate_template_placeholders(&format!("{ctx}.mirrorz.url"), v, params, false)?;
    }

    Ok(())
}

pub(crate) fn instantiate_sync_layer(
    ctx: &str,
    layer: &SyncLayer,
    vars: &BTreeMap<String, String>,
) -> Result<SyncLayer, ConfigError> {
    let sub = |field: &str, v: &str| {
        substitute_template_str(&format!("{ctx}.{field}"), v, vars, false, false)
    };
    let sub_path = |field: &str, v: &str| {
        substitute_template_str(&format!("{ctx}.{field}"), v, vars, true, false)
    };
    let sub_arg = |field: &str, v: &str| {
        substitute_template_str(&format!("{ctx}.{field}"), v, vars, true, true)
    };

    let mut env = BTreeMap::new();
    for (k, patch) in &layer.env {
        let next = match patch {
            Patch::Clear => Patch::Clear,
            Patch::Set(ScalarValue::Str(s)) => {
                Patch::Set(ScalarValue::Str(sub(&format!("env.{k}"), s)?))
            }
            Patch::Set(other) => Patch::Set(other.clone()),
        };
        env.insert(k.clone(), next);
    }

    Ok(SyncLayer {
        external: layer.external,
        enabled: layer.enabled,
        script: layer
            .script
            .as_deref()
            .map(|v| sub("script", v))
            .transpose()?,
        interval: layer
            .interval
            .as_deref()
            .map(|v| sub("interval", v))
            .transpose()?,
        timeout: match &layer.timeout {
            None => None,
            Some(Patch::Clear) => Some(Patch::Clear),
            Some(Patch::Set(v)) => Some(Patch::Set(sub("timeout", v)?)),
        },
        max_attempts: layer.max_attempts,
        retry_interval: layer
            .retry_interval
            .as_deref()
            .map(|v| sub("retry_interval", v))
            .transpose()?,
        rlimit_mem: match &layer.rlimit_mem {
            None => None,
            Some(Patch::Clear) => Some(Patch::Clear),
            Some(Patch::Set(v)) => Some(Patch::Set(sub("rlimit_mem", v)?)),
        },
        source: match &layer.source {
            None => None,
            Some(Patch::Clear) => Some(Patch::Clear),
            Some(Patch::Set(v)) => Some(Patch::Set(sub("source", v)?)),
        },
        path: match &layer.path {
            None => None,
            Some(Patch::Clear) => Some(Patch::Clear),
            Some(Patch::Set(v)) => Some(Patch::Set(sub_path("path", v)?)),
        },
        args: layer
            .args
            .as_ref()
            .map(|list| {
                list.iter()
                    .enumerate()
                    .map(|(i, a)| sub_arg(&format!("args[{i}]"), a))
                    .collect::<Result<Vec<_>, _>>()
            })
            .transpose()?,
        append_args: layer
            .append_args
            .iter()
            .enumerate()
            .map(|(i, a)| sub_arg(&format!("append_args[{i}]"), a))
            .collect::<Result<Vec<_>, _>>()?,
        env,
    })
}

pub(crate) fn instantiate_serve_layer(
    ctx: &str,
    layer: &ServeLayer,
    vars: &BTreeMap<String, String>,
) -> Result<ServeLayer, ConfigError> {
    let sub = |field: &str, v: &str| {
        substitute_template_str(&format!("{ctx}.{field}"), v, vars, false, false)
    };
    let sub_path = |field: &str, v: &str| {
        substitute_template_str(&format!("{ctx}.{field}"), v, vars, true, false)
    };

    Ok(ServeLayer {
        mode: layer.mode,
        path: match &layer.path {
            None => None,
            Some(Patch::Clear) => Some(Patch::Clear),
            Some(Patch::Set(v)) => Some(Patch::Set(sub_path("path", v)?)),
        },
        target: match &layer.target {
            None => None,
            Some(Patch::Clear) => Some(Patch::Clear),
            Some(Patch::Set(v)) => Some(Patch::Set(sub("target", v)?)),
        },
        proxy_to: match &layer.proxy_to {
            None => None,
            Some(Patch::Clear) => Some(Patch::Clear),
            Some(Patch::Set(v)) => Some(Patch::Set(sub("proxy_to", v)?)),
        },
        s3_bucket: match &layer.s3_bucket {
            None => None,
            Some(Patch::Clear) => Some(Patch::Clear),
            Some(Patch::Set(v)) => Some(Patch::Set(sub("s3_bucket", v)?)),
        },
        strip_prefix: layer.strip_prefix,
        show_hidden: match &layer.show_hidden {
            None => None,
            Some(ShowHidden::Bool(b)) => Some(ShowHidden::Bool(*b)),
            Some(ShowHidden::Path(s)) => Some(ShowHidden::Path(sub("show_hidden", s)?)),
        },
        no_redir_http: layer.no_redir_http,
        no_direct_serve: layer.no_direct_serve,
        subdomain: match &layer.subdomain {
            None => None,
            Some(Patch::Clear) => Some(Patch::Clear),
            Some(Patch::Set(v)) => Some(Patch::Set(sub("subdomain", v)?)),
        },
        unified: layer.unified,
        extra_directives: layer
            .extra_directives
            .as_ref()
            .map(|list| {
                list.iter()
                    .enumerate()
                    .map(|(i, d)| sub(&format!("extra_directives[{i}]"), d))
                    .collect::<Result<Vec<_>, _>>()
            })
            .transpose()?,
    })
}

pub(crate) fn instantiate_mirrorz_layer(
    ctx: &str,
    layer: &MirrorzLayer,
    vars: &BTreeMap<String, String>,
) -> Result<MirrorzLayer, ConfigError> {
    let sub = |field: &str, v: &str| {
        substitute_template_str(&format!("{ctx}.{field}"), v, vars, false, false)
    };
    Ok(MirrorzLayer {
        publish: layer.publish,
        upstream: match &layer.upstream {
            None => None,
            Some(Patch::Clear) => Some(Patch::Clear),
            Some(Patch::Set(v)) => Some(Patch::Set(sub("upstream", v)?)),
        },
        link_to: match &layer.link_to {
            None => None,
            Some(Patch::Clear) => Some(Patch::Clear),
            Some(Patch::Set(v)) => Some(Patch::Set(sub("link_to", v)?)),
        },
        url: match &layer.url {
            None => None,
            Some(Patch::Clear) => Some(Patch::Clear),
            Some(Patch::Set(v)) => Some(Patch::Set(sub("url", v)?)),
        },
    })
}
