//! Span-preserving resilient KDL v2.0.0 workspace analysis for editor tooling
//! (`sisyphus-lsp`).
//!
//! Reuses the canonical [`crate::config`] parser and resolver per top-level
//! node so one invalid template or repository never prevents inlay hints,
//! hover, completions, or go-to-definition on the rest of the file.

use std::collections::{BTreeMap, HashMap, HashSet};

use indexmap::IndexMap;
use kdl::{KdlDocument, KdlNode, KdlValue};

use crate::config::raw::{FileSeenFlags, RawConfig, RawTemplateConfig, parse_top_level_node};
use crate::config::template::{
    ResolvedTemplateChain, resolve_template_chains, substitute_template_str,
};
use crate::config::{
    CliOverrides, ResolvedRepo, reject_nul, resolve_repo, resolve_runtime, runtime_errors,
    validate_raw_mirrorz_layer, validate_raw_serve_layer, validate_raw_sync_layer,
};

/// UTF-8 byte offset span `[start, end)` within a specific source file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ByteSpan {
    pub start: usize,
    pub end: usize,
}

impl ByteSpan {
    pub fn from_offset_len(offset: usize, len: usize, text_len: usize) -> Self {
        let start = offset.min(text_len);
        let end = start.saturating_add(len).min(text_len);
        Self { start, end }
    }

    pub fn contains(&self, offset: usize) -> bool {
        if self.start == self.end {
            offset == self.start
        } else {
            offset >= self.start && offset <= self.end
        }
    }
}

/// One in-memory KDL source document supplied to [`analyze_sources`].
#[derive(Debug, Clone, Copy)]
pub struct SourceInput<'a> {
    pub id: usize,
    pub name: &'a str,
    pub text: &'a str,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiagnosticSeverity {
    Error,
    Warning,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SchemaDiagnostic {
    pub source_id: usize,
    pub span: ByteSpan,
    pub severity: DiagnosticSeverity,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParamInfo {
    pub name: String,
    pub default: Option<String>,
    pub source_id: usize,
    pub span: ByteSpan,
    pub name_span: ByteSpan,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TemplateInfo {
    pub name: String,
    pub source_id: usize,
    pub node_span: ByteSpan,
    pub name_span: ByteSpan,
    pub extends: Option<(String, ByteSpan)>,
    pub sync_script: Option<(String, ByteSpan)>,
    pub own_params: Vec<ParamInfo>,
    /// Inherited + own parameters in declaration order (root -> leaf).
    pub effective_params: IndexMap<String, Option<String>>,
    /// Resolution chain from root parent to this template.
    pub extends_chain: Vec<String>,
    /// Verbatim KDL snippet of this template node for hover display.
    pub raw_snippet: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct RepoInfo {
    pub name: String,
    pub source_id: usize,
    pub node_span: ByteSpan,
    pub name_span: ByteSpan,
    /// Byte offset immediately after the last header entry (before `{` or EOL),
    /// used to place inline inlay hints cleanly on the repo header line.
    pub header_end_offset: usize,
    pub template_ref: Option<(String, ByteSpan)>,
    pub bound_params: IndexMap<String, (String, ByteSpan)>,
    /// Template parameters omitted on the repo header that resolved from defaults
    /// (with `{name}` already expanded).
    pub defaulted_params: Vec<(String, String)>,
    pub sync_script: Option<(String, ByteSpan)>,
    pub has_explicit_sync_timeout: bool,
    pub has_explicit_sync_path: bool,
    pub has_explicit_serve_mode: bool,
    pub has_explicit_serve_path: bool,
    pub has_explicit_serve_target: bool,
    pub mirrorz_link_to: Option<(String, ByteSpan)>,
    pub resolved: Option<ResolvedRepo>,
}

#[derive(Debug, Clone, Default)]
pub struct WorkspaceAnalysis {
    pub templates: IndexMap<String, TemplateInfo>,
    pub repos: IndexMap<String, RepoInfo>,
    pub diagnostics: Vec<SchemaDiagnostic>,
}

/// Converts a 1-based `(line, col)` location (Unicode scalar columns, matching
/// `ParseCtx::loc`) into a UTF-8 byte offset within `text`.
pub fn offset_for_line_col(text: &str, line1: usize, col1: usize) -> usize {
    let target_line = line1.max(1);
    let target_col = col1.max(1);
    let mut cur_line = 1usize;
    let mut cur_col = 1usize;
    for (idx, ch) in text.char_indices() {
        if cur_line == target_line && cur_col == target_col {
            return idx;
        }
        if ch == '\n' {
            if cur_line == target_line {
                return idx;
            }
            cur_line += 1;
            cur_col = 1;
        } else {
            cur_col += 1;
        }
    }
    text.len()
}

/// Computes a concise non-empty highlight span around `offset` (to end of token
/// or line) when only a point offset is known.
fn token_span_at(text: &str, offset: usize) -> ByteSpan {
    let start = offset.min(text.len());
    let mut end = start;
    for (rel, ch) in text[start..].char_indices() {
        if ch == '\n' || ch == '\r' {
            break;
        }
        end = start + rel + ch.len_utf8();
        if rel > 0 && ch.is_whitespace() {
            end = start + rel;
            break;
        }
    }
    if end == start
        && start < text.len()
        && let Some(ch) = text[start..].chars().next()
    {
        end = start + ch.len_utf8();
    }
    ByteSpan { start, end }
}

fn entry_scalar_string(val: &KdlValue) -> Option<String> {
    match val {
        KdlValue::String(s) => Some(s.clone()),
        KdlValue::Integer(i) => Some(i.to_string()),
        _ => None,
    }
}

fn header_end_offset_for_node(node: &KdlNode, text: &str) -> usize {
    let mut end = ByteSpan::from_offset_len(
        node.name().span().offset(),
        node.name().span().len(),
        text.len(),
    )
    .end;
    for entry in node.entries() {
        let es = ByteSpan::from_offset_len(entry.span().offset(), entry.span().len(), text.len());
        if es.end > end {
            end = es.end;
        }
    }
    // Trim trailing whitespace that kdl-rs sometimes attaches to entry spans.
    while end > 0 {
        let slice = &text[..end];
        let Some(last) = slice.chars().next_back() else {
            break;
        };
        if last == ' ' || last == '\t' || last == '\r' || last == '\n' {
            end -= last.len_utf8();
        } else {
            break;
        }
    }
    end
}

fn extract_template_ast(source: &SourceInput<'_>, node: &KdlNode) -> Option<TemplateInfo> {
    let text = source.text;
    let first_arg = node.entries().iter().find(|e| e.name().is_none())?;
    let name = first_arg.value().as_string()?.to_owned();
    let name_span = ByteSpan::from_offset_len(
        first_arg.span().offset(),
        first_arg.span().len(),
        text.len(),
    );
    let node_span = ByteSpan::from_offset_len(node.span().offset(), node.span().len(), text.len());

    let mut extends = None;
    for entry in node.entries() {
        if entry.name().map(|n| n.value()) == Some("extends")
            && let Some(parent) = entry.value().as_string()
        {
            extends = Some((
                parent.to_owned(),
                ByteSpan::from_offset_len(entry.span().offset(), entry.span().len(), text.len()),
            ));
        }
    }

    let mut own_params = Vec::new();
    if let Some(children) = node.children() {
        for child in children.nodes() {
            if child.name().value() == "param"
                && let Some(parg) = child.entries().iter().find(|e| e.name().is_none())
                && let Some(pname) = parg.value().as_string()
            {
                let default = child
                    .entries()
                    .iter()
                    .find(|e| e.name().map(|n| n.value()) == Some("default"))
                    .and_then(|e| entry_scalar_string(e.value()));
                own_params.push(ParamInfo {
                    name: pname.to_owned(),
                    default,
                    source_id: source.id,
                    span: ByteSpan::from_offset_len(
                        child.span().offset(),
                        child.span().len(),
                        text.len(),
                    ),
                    name_span: ByteSpan::from_offset_len(
                        parg.span().offset(),
                        parg.span().len(),
                        text.len(),
                    ),
                });
            }
        }
    }

    let raw_snippet = text
        .get(node_span.start..node_span.end)
        .unwrap_or("")
        .trim()
        .to_owned();

    Some(TemplateInfo {
        name,
        source_id: source.id,
        node_span,
        name_span,
        extends,
        sync_script: extract_sync_script(node, text.len()),
        own_params,
        effective_params: IndexMap::new(),
        extends_chain: Vec::new(),
        raw_snippet,
    })
}

fn extract_sync_script(node: &KdlNode, text_len: usize) -> Option<(String, ByteSpan)> {
    let entry = node.children()?.get("sync")?.entry("script")?;
    let span = entry.span();
    Some((
        entry.value().as_string()?.to_owned(),
        ByteSpan::from_offset_len(span.offset(), span.len(), text_len),
    ))
}

fn extract_repo_ast(source: &SourceInput<'_>, node: &KdlNode) -> Option<RepoInfo> {
    let text = source.text;
    let first_arg = node.entries().iter().find(|e| e.name().is_none())?;
    let name = first_arg.value().as_string()?.to_owned();
    let name_span = ByteSpan::from_offset_len(
        first_arg.span().offset(),
        first_arg.span().len(),
        text.len(),
    );
    let node_span = ByteSpan::from_offset_len(node.span().offset(), node.span().len(), text.len());
    let header_end_offset = header_end_offset_for_node(node, text);

    let template_ref = node.ty().map(|ty| {
        let mut span = ByteSpan::from_offset_len(ty.span().offset(), ty.span().len(), text.len());
        // Include surrounding `(` and `)` when directly adjacent so hover/gd covers `(tpl)`.
        if span.start > 0 && text.as_bytes()[span.start - 1] == b'(' {
            span.start -= 1;
        }
        if span.end < text.len() && text.as_bytes()[span.end] == b')' {
            span.end += 1;
        }
        (ty.value().to_owned(), span)
    });

    let mut bound_params = IndexMap::new();
    for entry in node.entries() {
        if let Some(key_ident) = entry.name() {
            let key = key_ident.value();
            if key != "hidden"
                && let Some(val) = entry_scalar_string(entry.value())
            {
                bound_params.insert(
                    key.to_owned(),
                    (
                        val,
                        ByteSpan::from_offset_len(
                            entry.span().offset(),
                            entry.span().len(),
                            text.len(),
                        ),
                    ),
                );
            }
        }
    }

    let sync_script = extract_sync_script(node, text.len());
    let mut has_explicit_sync_timeout = false;
    let mut has_explicit_sync_path = false;
    let mut has_explicit_serve_mode = false;
    let mut has_explicit_serve_path = false;
    let mut has_explicit_serve_target = false;
    let mut mirrorz_link_to = None;

    if let Some(children) = node.children() {
        for child in children.nodes() {
            match child.name().value() {
                "sync" => {
                    for entry in child.entries() {
                        match entry.name().map(|n| n.value()) {
                            Some("timeout") => has_explicit_sync_timeout = true,
                            Some("path") => has_explicit_sync_path = true,
                            _ => {}
                        }
                    }
                }
                "serve" => {
                    for entry in child.entries() {
                        match entry.name().map(|n| n.value()) {
                            None => has_explicit_serve_mode = true,
                            Some("path") => has_explicit_serve_path = true,
                            Some("target") => has_explicit_serve_target = true,
                            _ => {}
                        }
                    }
                }
                "mirrorz" => {
                    for entry in child.entries() {
                        if entry.name().map(|n| n.value()) == Some("link-to")
                            && let Some(target) = entry.value().as_string()
                        {
                            mirrorz_link_to = Some((
                                target.to_owned(),
                                ByteSpan::from_offset_len(
                                    entry.span().offset(),
                                    entry.span().len(),
                                    text.len(),
                                ),
                            ));
                        }
                    }
                }
                _ => {}
            }
        }
    }

    Some(RepoInfo {
        name,
        source_id: source.id,
        node_span,
        name_span,
        header_end_offset,
        template_ref,
        bound_params,
        defaulted_params: Vec::new(),
        sync_script,
        has_explicit_sync_timeout,
        has_explicit_sync_path,
        has_explicit_serve_mode,
        has_explicit_serve_path,
        has_explicit_serve_target,
        mirrorz_link_to,
        resolved: None,
    })
}

/// Track the last declaration of each runtime field across layered files.
fn record_runtime_spans(
    source: &SourceInput<'_>,
    node: &KdlNode,
    field: &str,
    spans: &mut HashMap<String, (usize, ByteSpan)>,
) {
    let location = |offset, len| {
        (
            source.id,
            ByteSpan::from_offset_len(offset, len, source.text.len()),
        )
    };
    spans.insert(
        field.to_owned(),
        location(node.span().offset(), node.span().len()),
    );
    for entry in node.entries() {
        if let Some(name) = entry.name() {
            spans.insert(
                format!("{field}.{}", name.value()),
                location(entry.span().offset(), entry.span().len()),
            );
        }
    }
    if let Some(children) = node.children() {
        for child in children.nodes() {
            let key = format!("{field}.{}", child.name().value());
            record_runtime_spans(source, child, &key, spans);
        }
    }
}

/// Analyzes one or more layered KDL sources (e.g. `[templates.kdl, config.kdl]`),
/// collecting syntax/schema diagnostics, template chains, AST spans, and per-repo
/// resolved configs in a single resilient pass.
pub fn analyze_sources(sources: &[SourceInput<'_>]) -> WorkspaceAnalysis {
    let mut analysis = WorkspaceAnalysis::default();
    let mut raw = RawConfig::default();
    let mut runtime_spans = HashMap::new();

    // 1. Parse each source document node-by-node, capturing syntax & schema errors
    //    without aborting remaining valid nodes.
    for source in sources {
        let doc = match KdlDocument::parse(source.text) {
            Ok(doc) => doc,
            Err(err) => {
                if err.diagnostics.is_empty() {
                    analysis.diagnostics.push(SchemaDiagnostic {
                        source_id: source.id,
                        span: ByteSpan { start: 0, end: 0 },
                        severity: DiagnosticSeverity::Error,
                        message: err.to_string(),
                    });
                } else {
                    for diag in &err.diagnostics {
                        let msg = diag
                            .message
                            .as_deref()
                            .or(diag.label.as_deref())
                            .unwrap_or("KDL syntax error");
                        analysis.diagnostics.push(SchemaDiagnostic {
                            source_id: source.id,
                            span: ByteSpan::from_offset_len(
                                diag.span.offset(),
                                diag.span.len(),
                                source.text.len(),
                            ),
                            severity: DiagnosticSeverity::Error,
                            message: msg.to_owned(),
                        });
                    }
                }
                continue;
            }
        };

        let mut seen = FileSeenFlags::default();
        for node in doc.nodes() {
            // Capture AST span info even if semantic parse fails partway.
            let mut extracted_tpl = None;
            let mut extracted_repo = None;
            match node.name().value() {
                "template" => extracted_tpl = extract_template_ast(source, node),
                "repo" => extracted_repo = extract_repo_ast(source, node),
                _ => {}
            }

            if let Err(err) =
                parse_top_level_node(source.name, source.text, node, &mut seen, &mut raw)
            {
                analysis.diagnostics.push(SchemaDiagnostic {
                    source_id: source.id,
                    span: token_span_at(source.text, err.offset),
                    severity: DiagnosticSeverity::Error,
                    message: err.error.to_string(),
                });
            } else if matches!(
                node.name().value(),
                "scheduler" | "executor" | "metrics" | "api"
            ) {
                record_runtime_spans(source, node, node.name().value(), &mut runtime_spans);
            }

            if let Some(tpl_info) = extracted_tpl
                && !analysis.templates.contains_key(&tpl_info.name)
            {
                analysis.templates.insert(tpl_info.name.clone(), tpl_info);
            }
            if let Some(repo_info) = extracted_repo
                && !analysis.repos.contains_key(&repo_info.name)
            {
                analysis.repos.insert(repo_info.name.clone(), repo_info);
            }
        }
    }

    // 2. Validate the merged runtime and defaults without blocking catalog resolution.
    let runtime = resolve_runtime(raw.runtime, &CliOverrides::default());
    for (field, err) in runtime_errors(&runtime) {
        let (source_id, span) = runtime_spans
            .get(field)
            // A missing checkpoint is required by the systemd executor declaration.
            .or_else(|| runtime_spans.get("executor"))
            .copied()
            .unwrap_or_else(|| (sources.last().map_or(0, |s| s.id), ByteSpan::default()));
        analysis.diagnostics.push(SchemaDiagnostic {
            source_id,
            span,
            severity: DiagnosticSeverity::Error,
            message: err.to_string(),
        });
    }
    for res in [
        validate_raw_sync_layer("defaults.sync", &raw.defaults.sync, false),
        validate_raw_serve_layer("defaults.serve", &raw.defaults.serve),
        validate_raw_mirrorz_layer("defaults.mirrorz", &raw.defaults.mirrorz),
    ] {
        if let Err(err) = res {
            let sid = sources.last().map(|s| s.id).unwrap_or(0);
            analysis.diagnostics.push(SchemaDiagnostic {
                source_id: sid,
                span: ByteSpan::default(),
                severity: DiagnosticSeverity::Error,
                message: err.to_string(),
            });
        }
    }

    // 3. Resolve templates resiliently (if the full batch fails, resolve each
    //    template individually so one bad template doesn't hide others).
    let template_chains: IndexMap<String, ResolvedTemplateChain> =
        match resolve_template_chains(&raw.templates) {
            Ok(chains) => chains,
            Err(_) => resolve_templates_individually(
                &raw.templates,
                &analysis.templates,
                &mut analysis.diagnostics,
            ),
        };

    // Validate each template's own sync/serve/mirrorz layers & populate effective params.
    for (tpl_name, tpl_raw) in &raw.templates {
        let fallback = analysis.templates.get(tpl_name);
        let (sid, span) = fallback
            .map(|t| (t.source_id, t.node_span))
            .unwrap_or((0, ByteSpan::default()));

        for res in [
            reject_nul("template name", tpl_name),
            validate_raw_sync_layer(&format!("template {tpl_name:?}.sync"), &tpl_raw.sync, true),
            validate_raw_serve_layer(&format!("template {tpl_name:?}.serve"), &tpl_raw.serve),
            validate_raw_mirrorz_layer(&format!("template {tpl_name:?}.mirrorz"), &tpl_raw.mirrorz),
        ] {
            if let Err(err) = res {
                analysis.diagnostics.push(SchemaDiagnostic {
                    source_id: sid,
                    span,
                    severity: DiagnosticSeverity::Error,
                    message: err.to_string(),
                });
            }
        }

        if let (Some(info), Some(chain)) = (
            analysis.templates.get_mut(tpl_name),
            template_chains.get(tpl_name),
        ) {
            info.effective_params = chain.params.clone();
            info.extends_chain = chain.chain.clone();
        }
    }

    // 4. Resolve each repo independently so one invalid repo leaves all others resolved.
    let mut declared_storage_paths = Vec::new();

    for (repo_name, repo_raw) in raw.repos {
        // Record defaulted template params before consuming `repo_raw`.
        let mut defaulted_params = Vec::new();
        if let Some(tpl_name) = &repo_raw.template
            && let Some(chain) = template_chains.get(tpl_name)
        {
            let mut name_only = BTreeMap::new();
            name_only.insert("name".to_owned(), repo_name.clone());
            for (pkey, pdef) in &chain.params {
                if !repo_raw.template_params.contains_key(pkey)
                    && let Some(def_raw) = pdef
                {
                    let expanded =
                        substitute_template_str("param default", def_raw, &name_only, false, false)
                            .unwrap_or_else(|_| def_raw.clone());
                    defaulted_params.push((pkey.clone(), expanded));
                }
            }
        }

        let repo_meta = analysis.repos.get(&repo_name);
        let (sid, default_span, tpl_span) = repo_meta
            .map(|r| {
                (
                    r.source_id,
                    r.node_span,
                    r.template_ref.as_ref().map(|(_, s)| *s),
                )
            })
            .unwrap_or((0, ByteSpan::default(), None));

        match resolve_repo(
            repo_name.clone(),
            repo_raw,
            &raw.defaults.sync,
            &raw.defaults.serve,
            &raw.defaults.mirrorz,
            &raw.templates,
            &template_chains,
            runtime.executor.backend,
            &runtime.executor.systemd.unit_template,
            &mut declared_storage_paths,
        ) {
            Ok(resolved) => {
                if let Some(info) = analysis.repos.get_mut(&repo_name) {
                    info.defaulted_params = defaulted_params;
                    info.resolved = Some(resolved);
                }
            }
            Err(err) => {
                let msg = err.to_string();
                let span = if msg.contains("unknown template") {
                    tpl_span.unwrap_or(default_span)
                } else {
                    default_span
                };
                analysis.diagnostics.push(SchemaDiagnostic {
                    source_id: sid,
                    span,
                    severity: DiagnosticSeverity::Error,
                    message: msg,
                });
            }
        }
    }

    // 5. Validate `mirrorz.link_to` references and cycles with exact link-to spans.
    let links: HashMap<String, Option<String>> = analysis
        .repos
        .iter()
        .filter_map(|(name, info)| {
            info.resolved
                .as_ref()
                .map(|r| (name.clone(), r.mirrorz.link_to.clone()))
        })
        .collect();

    for (repo_name, info) in &analysis.repos {
        let Some(resolved) = &info.resolved else {
            continue;
        };
        let Some(target) = &resolved.mirrorz.link_to else {
            continue;
        };
        let span = info
            .mirrorz_link_to
            .as_ref()
            .map(|(_, s)| *s)
            .unwrap_or(info.node_span);
        if target == repo_name {
            analysis.diagnostics.push(SchemaDiagnostic {
                source_id: info.source_id,
                span,
                severity: DiagnosticSeverity::Error,
                message: format!("repo {repo_name:?}.mirrorz.link-to cannot reference itself"),
            });
            continue;
        }
        if !links.contains_key(target) {
            analysis.diagnostics.push(SchemaDiagnostic {
                source_id: info.source_id,
                span,
                severity: DiagnosticSeverity::Error,
                message: format!(
                    "repo {repo_name:?}.mirrorz.link-to references unknown repo {target:?}"
                ),
            });
            continue;
        }
        let mut visited = HashSet::new();
        visited.insert(repo_name.as_str());
        let mut cur = target.as_str();
        while let Some(Some(next)) = links.get(cur) {
            if !visited.insert(cur) {
                analysis.diagnostics.push(SchemaDiagnostic {
                    source_id: info.source_id,
                    span,
                    severity: DiagnosticSeverity::Error,
                    message: format!("mirrorz.link-to cycle detected involving repo {repo_name:?}"),
                });
                break;
            }
            cur = next.as_str();
        }
    }

    analysis
}

fn resolve_templates_individually(
    raw_templates: &IndexMap<String, RawTemplateConfig>,
    template_infos: &IndexMap<String, TemplateInfo>,
    diagnostics: &mut Vec<SchemaDiagnostic>,
) -> IndexMap<String, ResolvedTemplateChain> {
    let mut resolved = IndexMap::new();
    for (name, _) in raw_templates {
        // Build minimal transitive closure for this single template.
        let mut subset = IndexMap::new();
        let mut cur = Some(name.as_str());
        let mut seen = HashSet::new();
        while let Some(n) = cur {
            if !seen.insert(n) {
                break;
            }
            if let Some(tpl) = raw_templates.get(n) {
                subset.insert(n.to_owned(), tpl.clone());
                cur = tpl.extends.as_deref();
            } else {
                break;
            }
        }
        match resolve_template_chains(&subset) {
            Ok(mut chains) => {
                if let Some(chain) = chains.shift_remove(name) {
                    resolved.insert(name.clone(), chain);
                }
            }
            Err(err) => {
                let info = template_infos.get(name);
                let sid = info.map(|i| i.source_id).unwrap_or(0);
                let span = info
                    .and_then(|i| i.extends.as_ref().map(|(_, s)| *s).or(Some(i.node_span)))
                    .unwrap_or_default();
                diagnostics.push(SchemaDiagnostic {
                    source_id: sid,
                    span,
                    severity: DiagnosticSeverity::Error,
                    message: err.to_string(),
                });
            }
        }
    }
    resolved
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn runtime_diagnostics_match_cli_and_leave_repos_resolved() {
        for (text, field) in [
            ("scheduler concurrent-limit=0", "concurrent-limit=0"),
            (r#"scheduler poll-interval="0s""#, r#"poll-interval="0s""#),
            (r#"metrics listen="""#, r#"listen="""#),
            (r#"api { admin unix-socket="" }"#, r#"unix-socket="""#),
            (r#"executor slice="bad""#, r#"slice="bad""#),
            (
                r#"executor systemd runs-dir="/runs""#,
                r#"executor systemd runs-dir="/runs""#,
            ),
        ] {
            let err = crate::Config::from_kdl_str(text).unwrap_err();
            let analysis = analyze_sources(&[
                SourceInput {
                    id: 42,
                    name: "runtime.kdl",
                    text,
                },
                SourceInput {
                    id: 5,
                    name: "config.kdl",
                    text: r#"repo "demo" { sync external }"#,
                },
            ]);
            assert!(analysis.repos["demo"].resolved.is_some());
            assert_eq!(analysis.diagnostics.len(), 1, "{text}");
            let diag = &analysis.diagnostics[0];
            assert_eq!(diag.source_id, 42);
            assert_eq!(diag.message, err.to_string());
            assert_eq!(&text[diag.span.start..diag.span.end], field);
        }
    }

    #[test]
    fn runtime_validation_uses_effective_layered_values() {
        let analysis = analyze_sources(&[
            SourceInput {
                id: 0,
                name: "runtime.kdl",
                text: "scheduler concurrent-limit=0\nexecutor systemd",
            },
            SourceInput {
                id: 1,
                name: "config.kdl",
                text: r#"scheduler concurrent-limit=2 checkpoint="/checkpoint""#,
            },
        ]);
        assert!(
            analysis.diagnostics.is_empty(),
            "{:?}",
            analysis.diagnostics
        );
    }

    #[test]
    fn schema_error_uses_original_source_and_byte_offset_even_with_duplicate_names() {
        let text = "// 中文\nscheduler invalid=1";
        let analysis = analyze_sources(&[
            SourceInput {
                id: 1,
                name: "file:///a:b",
                text: "",
            },
            SourceInput {
                id: 2,
                name: "file:///a:b",
                text,
            },
        ]);
        let diag = &analysis.diagnostics[0];
        assert_eq!(diag.source_id, 2);
        assert_eq!(&text[diag.span.start..diag.span.end], "invalid=1");
        assert!(diag.message.contains("file:///a:b:2:11"));
    }

    #[test]
    fn analyzes_layered_templates_and_captures_defaulted_params_and_spans() {
        let templates = r#"
defaults {
    sync max-attempts=5 retry-interval="1min"
}

template "github-release" {
    param "upstream"
    param "interval" default="1d"
    param "retain" default=5
    sync script="/opt/mirror-workers/bin/github-release" \
         interval="{interval}" source="https://github.com/{upstream}" timeout="4h" {
        args "--retain" "{retain}"
    }
    serve redir-force target="/github-release/{upstream}/releases/download/?mirror_intel_list"
}
"#;
        let catalog = r#"
(github-release)repo "github/FreeCAD" upstream="FreeCAD/FreeCAD"
(unknown-tpl)repo "broken"
"#;

        let analysis = analyze_sources(&[
            SourceInput {
                id: 0,
                name: "templates.kdl",
                text: templates,
            },
            SourceInput {
                id: 1,
                name: "config.kdl",
                text: catalog,
            },
        ]);

        // Valid repo resolves despite sibling error
        let freecad = analysis.repos.get("github/FreeCAD").expect("freecad");
        assert_eq!(freecad.source_id, 1);
        assert_eq!(
            freecad.defaulted_params,
            vec![
                ("interval".to_owned(), "1d".to_owned()),
                ("retain".to_owned(), "5".to_owned()),
            ]
        );
        let resolved = freecad.resolved.as_ref().expect("resolved");
        assert_eq!(
            resolved.serve.target.as_deref(),
            Some("/github-release/FreeCAD/FreeCAD/releases/download/?mirror_intel_list")
        );
        let (tpl_name, tpl_span) = freecad.template_ref.as_ref().expect("tpl ref");
        assert_eq!(tpl_name, "github-release");
        assert_eq!(&catalog[tpl_span.start..tpl_span.end], "(github-release)");

        // Broken repo produces a pinpointed diagnostic on `(unknown-tpl)`
        assert_eq!(analysis.diagnostics.len(), 1);
        let diag = &analysis.diagnostics[0];
        assert_eq!(diag.source_id, 1);
        assert!(diag.message.contains("unknown template"));
        assert_eq!(&catalog[diag.span.start..diag.span.end], "(unknown-tpl)");
    }
}
