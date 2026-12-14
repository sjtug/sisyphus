use std::collections::{BTreeMap, HashSet};

use indexmap::IndexMap;

use super::ConfigError;
use super::raw::{MirrorzLayer, Patch, RawTemplateConfig, ServeLayer, SyncLayer};
use super::{ScalarValue, ShowHidden};

enum Pass {
    Validate,
    Substitute { preserve_escapes: bool },
    Interpolate,
}

/// Scan only the original input. Each pass decides how to resolve a placeholder;
/// text written by the callback is never scanned again within this pass.
fn scan_placeholders(
    ctx: &str,
    input: &str,
    pass: Pass,
    mut placeholder: impl FnMut(&str, &mut String) -> Result<(), ConfigError>,
) -> Result<String, ConfigError> {
    let validating = matches!(pass, Pass::Validate);
    let mut out = String::with_capacity(if validating { 0 } else { input.len() });
    let mut chars = input.char_indices().peekable();
    while let Some((i, ch)) = chars.next() {
        match ch {
            '{' | '}' if chars.next_if(|&(_, next)| next == ch).is_some() => match pass {
                Pass::Validate => {}
                Pass::Substitute {
                    preserve_escapes: true,
                } => out.extend([ch, ch]),
                _ => out.push(ch),
            },
            '{' => {
                let Some((end, brace)) = chars.find(|&(_, c)| matches!(c, '{' | '}')) else {
                    let hint = if matches!(pass, Pass::Substitute { .. }) {
                        ""
                    } else {
                        " (escape literal braces as '{{')"
                    };
                    return Err(ConfigError::Validation(format!(
                        "{ctx}: unterminated '{{' placeholder{hint}"
                    )));
                };
                if brace == '{' {
                    return Err(ConfigError::Validation(format!(
                        "{ctx}: nested '{{' inside placeholder"
                    )));
                }
                placeholder(&input[i + 1..end], &mut out)?;
            }
            '}' => {
                return Err(ConfigError::Validation(format!(
                    "{ctx}: unmatched '}}' (escape literal braces as '}}}}')"
                )));
            }
            _ if !validating => out.push(ch),
            _ => {}
        }
    }
    Ok(out)
}

/// Validates that every placeholder in a template string is known before any
/// repo instantiates the template.
pub(crate) fn validate_template_placeholders(
    ctx: &str,
    input: &str,
    declared_params: &IndexMap<String, Option<String>>,
    allow_phase_c_builtins: bool,
) -> Result<(), ConfigError> {
    scan_placeholders(ctx, input, Pass::Validate, |key, _| {
        if key.is_empty() {
            return Err(ConfigError::Validation(format!(
                "{ctx}: empty placeholder '{{}}' is not allowed"
            )));
        }
        let is_known = key == "name"
            || declared_params.contains_key(key)
            || (allow_phase_c_builtins && matches!(key, "source" | "path"));
        if !is_known {
            return Err(ConfigError::Validation(format!(
                "{ctx}: unknown placeholder '{{{key}}}'"
            )));
        }
        Ok(())
    })?;
    Ok(())
}

/// Single-pass template substitution (Phase A).
/// Paths and arguments preserve escapes and quote inserted braces for Phase C.
/// Only arguments reserve `{source}` and `{path}` for the post-merge fields,
/// even when the template declares parameters with those names.
pub(crate) fn substitute_template_str(
    ctx: &str,
    input: &str,
    vars: &BTreeMap<String, String>,
    for_phase_c_field: bool,
    allow_phase_c_builtins: bool,
) -> Result<String, ConfigError> {
    let pass = Pass::Substitute {
        preserve_escapes: for_phase_c_field,
    };
    scan_placeholders(ctx, input, pass, |key, out| {
        if for_phase_c_field && allow_phase_c_builtins && matches!(key, "source" | "path") {
            out.push('{');
            out.push_str(key);
            out.push('}');
            return Ok(());
        }
        let val = vars.get(key).ok_or_else(|| {
            ConfigError::Validation(format!("{ctx}: unknown placeholder '{{{key}}}'"))
        })?;
        if for_phase_c_field {
            for ch in val.chars() {
                if matches!(ch, '{' | '}') {
                    out.push(ch);
                }
                out.push(ch);
            }
        } else {
            out.push_str(val);
        }
        Ok(())
    })
}

/// Post-merge scoped interpolation (Phase C) for `sync.path`, `serve.path`,
/// and combined `sync.args` / `sync.append-args`.
pub(crate) fn interpolate_scoped_str(
    ctx: &str,
    input: &str,
    allow_source_and_path: bool,
    name: &str,
    source: Option<&str>,
    path: Option<&str>,
) -> Result<String, ConfigError> {
    scan_placeholders(ctx, input, Pass::Interpolate, |key, out| {
        let value = match key {
            "name" => Some(name),
            "source" if allow_source_and_path => source,
            "path" if allow_source_and_path => path,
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
        };
        let value = value.ok_or_else(|| {
            ConfigError::Validation(format!(
                "{ctx}: references '{{{key}}}' but `sync.{key}` is not set"
            ))
        })?;
        out.push_str(value);
        Ok(())
    })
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
