//! LSP feature implementations (diagnostics, inlay hints, hover, go-to-definition,
//! completion, document symbols) backed by `sisyphus_schema::inspect`.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use lsp_types::{
    CompletionItem, CompletionItemKind, DocumentSymbol, GotoDefinitionResponse, Hover,
    HoverContents, InlayHint, InlayHintKind, InlayHintLabel, InlayHintTooltip, InsertTextFormat,
    Location, MarkupContent, MarkupKind, Position, Range, SymbolKind, Uri,
};
use sisyphus_schema::inspect::{
    ByteSpan, DiagnosticSeverity, RepoInfo, TemplateInfo, WorkspaceAnalysis,
};
use sisyphus_schema::{ResolvedRepo, ScalarValue, ServeMode, ShowHidden, SyncType, UnifiedMode};

use crate::text::{LineIndex, path_to_uri};

/// Loaded source file paired with its LSP URI and line index.
#[derive(Debug, Clone)]
pub struct AnalyzedSource {
    pub id: usize,
    pub uri: Uri,
    pub path: Option<PathBuf>,
    pub text: String,
    pub line_index: LineIndex,
}

/// Converts `WorkspaceAnalysis::diagnostics` for `active_id` into LSP diagnostics.
pub fn compute_diagnostics(
    analysis: &WorkspaceAnalysis,
    active: &AnalyzedSource,
) -> Vec<lsp_types::Diagnostic> {
    analysis
        .diagnostics
        .iter()
        .filter(|d| d.source_id == active.id)
        .map(|d| lsp_types::Diagnostic {
            range: active.line_index.range(&active.text, d.span),
            severity: Some(match d.severity {
                DiagnosticSeverity::Error => lsp_types::DiagnosticSeverity::ERROR,
                DiagnosticSeverity::Warning => lsp_types::DiagnosticSeverity::WARNING,
            }),
            code: None,
            code_description: None,
            source: Some("sisyphus".to_owned()),
            message: d.message.clone(),
            related_information: None,
            tags: None,
            data: None,
        })
        .collect()
}

/// Computes inline hints for resolved templated repos and `extends` templates
/// within `requested_range`.
pub fn compute_inlay_hints(
    analysis: &WorkspaceAnalysis,
    active: &AnalyzedSource,
    requested_range: Range,
) -> Vec<InlayHint> {
    let mut hints = Vec::new();
    let req_start = active
        .line_index
        .offset(&active.text, requested_range.start);
    let req_end = active.line_index.offset(&active.text, requested_range.end);

    // 1. Hints on `template "<child>" extends="<parent>"` showing inherited params.
    for tpl in analysis.templates.values() {
        if tpl.source_id != active.id {
            continue;
        }
        let Some((_, ext_span)) = &tpl.extends else {
            continue;
        };
        if ext_span.end < req_start || ext_span.start > req_end {
            continue;
        }
        let own_names: Vec<&str> = tpl.own_params.iter().map(|p| p.name.as_str()).collect();
        let inherited: Vec<String> = tpl
            .effective_params
            .iter()
            .filter(|(k, _)| !own_names.contains(&k.as_str()))
            .map(|(k, def)| match def {
                Some(v) => format!("{k}={v:?}"),
                None => k.clone(),
            })
            .collect();
        if inherited.is_empty() {
            continue;
        }
        let pos = active.line_index.position(&active.text, ext_span.end);
        hints.push(InlayHint {
            position: pos,
            label: InlayHintLabel::String(format!("inherits: {}", inherited.join(", "))),
            kind: Some(InlayHintKind::PARAMETER),
            text_edits: None,
            tooltip: Some(InlayHintTooltip::String(format!(
                "Template chain: {}",
                tpl.extends_chain.join(" → ")
            ))),
            padding_left: Some(true),
            padding_right: Some(false),
            data: None,
        });
    }

    // 2. Hints on `repo` headers showing defaulted params, inherited timeout,
    //    and effective serve target/mode/path.
    for repo in analysis.repos.values() {
        if repo.source_id != active.id {
            continue;
        }
        if repo.header_end_offset < req_start || repo.node_span.start > req_end {
            continue;
        }
        let Some(resolved) = &repo.resolved else {
            continue;
        };
        let label = format_repo_inlay_label(repo, resolved);
        if label.is_empty() {
            continue;
        }
        let pos = active
            .line_index
            .position(&active.text, repo.header_end_offset);
        let tooltip = build_repo_inlay_tooltip(analysis, repo, resolved);
        hints.push(InlayHint {
            position: pos,
            label: InlayHintLabel::String(label),
            kind: Some(InlayHintKind::TYPE),
            text_edits: None,
            tooltip: Some(InlayHintTooltip::MarkupContent(MarkupContent {
                kind: MarkupKind::Markdown,
                value: tooltip,
            })),
            padding_left: Some(true),
            padding_right: Some(false),
            data: None,
        });
    }

    hints
}

fn format_repo_inlay_label(repo: &RepoInfo, resolved: &ResolvedRepo) -> String {
    let mut parts = Vec::new();

    if resolved.sync.sync_type == SyncType::Command && !resolved.sync.enabled {
        parts.push("[paused]".to_owned());
    }

    // Defaulted template parameters (e.g. `interval="1d" retain=5`, `prefix="rust-static"`)
    if !repo.defaulted_params.is_empty() {
        let params_str = repo
            .defaulted_params
            .iter()
            .map(|(k, v)| {
                if v.parse::<i64>().is_ok() {
                    format!("{k}={v}")
                } else {
                    format!("{k}={v:?}")
                }
            })
            .collect::<Vec<_>>()
            .join(" ");
        parts.push(params_str);
    }

    // Inherited timeout (only when not explicitly set on this repo)
    if resolved.sync.sync_type == SyncType::Command
        && !repo.has_explicit_sync_timeout
        && let Some(timeout) = resolved.sync.timeout
    {
        parts.push(timeout.to_string());
    }

    // Effective serve outcome (skip redundant info already written verbatim on the repo)
    match resolved.serve.mode {
        ServeMode::Redir | ServeMode::RedirForce => {
            if !repo.has_explicit_serve_target
                && let Some(target) = &resolved.serve.target
            {
                parts.push(format!("→ {target}"));
            }
        }
        ServeMode::RsyncGateway => {
            if !repo.has_explicit_serve_mode {
                parts.push("rsync-gateway".to_owned());
            }
        }
        ServeMode::MirrorIntel => {
            if !repo.has_explicit_serve_mode {
                if let Some(p) = &resolved.serve.path {
                    parts.push(format!("mirror-intel · {p}"));
                } else {
                    parts.push("mirror-intel".to_owned());
                }
            }
        }
        ServeMode::Git => {
            let mut seg = Vec::new();
            if !repo.has_explicit_serve_mode {
                seg.push("git".to_owned());
            }
            if !repo.has_explicit_serve_path
                && !repo.has_explicit_sync_path
                && let Some(p) = &resolved.serve.path
            {
                seg.push(p.clone());
            }
            if !seg.is_empty() {
                parts.push(seg.join(" · "));
            }
        }
        ServeMode::Default => {
            if !repo.has_explicit_serve_path
                && !repo.has_explicit_sync_path
                && let Some(p) = &resolved.serve.path
            {
                parts.push(p.clone());
            }
        }
        ServeMode::Proxy => {
            if !repo.has_explicit_serve_mode
                && let Some(proxy_to) = &resolved.serve.proxy_to
            {
                parts.push(format!("proxy → {proxy_to}"));
            }
        }
        ServeMode::Ignore => {
            if !repo.has_explicit_serve_mode {
                parts.push("ignore".to_owned());
            }
        }
    }

    if !resolved.mirrorz.publish {
        parts.push("mirrorz:off".to_owned());
    }

    parts.join(" · ")
}

fn build_repo_inlay_tooltip(
    analysis: &WorkspaceAnalysis,
    repo: &RepoInfo,
    resolved: &ResolvedRepo,
) -> String {
    let mut out = String::new();
    if let Some((tpl_name, _)) = &repo.template_ref {
        if let Some(tpl) = analysis.templates.get(tpl_name)
            && !tpl.extends_chain.is_empty()
        {
            let _ = writeln!(out, "Template chain: `{}`", tpl.extends_chain.join(" → "));
        } else {
            let _ = writeln!(out, "Template: `({tpl_name})`");
        }
    }
    if let Some(script) = &resolved.sync.script {
        let _ = writeln!(out, "Worker: `{script}`");
    }
    if let Some(interval) = &resolved.sync.interval {
        let _ = writeln!(out, "Interval: `{interval}`");
    }
    let _ = write!(out, "Serve: `{}`", serve_mode_kdl(resolved.serve.mode));
    out
}

/// Computes Markdown hover information for templates, `extends`, `link-to`, and repos.
pub fn compute_hover(
    analysis: &WorkspaceAnalysis,
    active: &AnalyzedSource,
    pos: Position,
) -> Option<Hover> {
    let offset = active.line_index.offset(&active.text, pos);

    // 1. Check repos in active file
    for repo in analysis.repos.values() {
        if repo.source_id != active.id || !repo.node_span.contains(offset) {
            continue;
        }
        if let Some((tpl_name, tpl_span)) = &repo.template_ref
            && tpl_span.contains(offset)
            && let Some(tpl) = analysis.templates.get(tpl_name)
        {
            return Some(markdown_hover(
                format_template_hover(tpl),
                active.line_index.range(&active.text, *tpl_span),
            ));
        }
        if let Some((target_name, link_span)) = &repo.mirrorz_link_to
            && link_span.contains(offset)
            && let Some(target_repo) = analysis.repos.get(target_name)
            && let Some(resolved) = &target_repo.resolved
        {
            return Some(markdown_hover(
                format_repo_hover(analysis, target_repo, resolved),
                active.line_index.range(&active.text, *link_span),
            ));
        }
        // Hovering repo header (name or params) shows full resolved repo config.
        let header_span = ByteSpan {
            start: repo.node_span.start,
            end: repo.header_end_offset,
        };
        if header_span.contains(offset)
            && let Some(resolved) = &repo.resolved
        {
            return Some(markdown_hover(
                format_repo_hover(analysis, repo, resolved),
                active.line_index.range(&active.text, repo.name_span),
            ));
        }
    }

    // 2. Check templates in active file
    for tpl in analysis.templates.values() {
        if tpl.source_id != active.id || !tpl.node_span.contains(offset) {
            continue;
        }
        if let Some((parent_name, ext_span)) = &tpl.extends
            && ext_span.contains(offset)
            && let Some(parent) = analysis.templates.get(parent_name)
        {
            return Some(markdown_hover(
                format_template_hover(parent),
                active.line_index.range(&active.text, *ext_span),
            ));
        }
        if tpl.name_span.contains(offset) {
            return Some(markdown_hover(
                format_template_hover(tpl),
                active.line_index.range(&active.text, tpl.name_span),
            ));
        }
    }

    None
}

fn markdown_hover(value: String, range: Range) -> Hover {
    Hover {
        contents: HoverContents::Markup(MarkupContent {
            kind: MarkupKind::Markdown,
            value,
        }),
        range: Some(range),
    }
}

fn format_template_hover(tpl: &TemplateInfo) -> String {
    let mut out = format!("### Template `({})`\n", tpl.name);
    if tpl.extends_chain.len() > 1 {
        let _ = writeln!(
            out,
            "\n**Extends chain**: `{}`",
            tpl.extends_chain.join(" → ")
        );
    } else if let Some((parent, _)) = &tpl.extends {
        let _ = writeln!(out, "\n**Extends**: `{parent}`");
    }
    if !tpl.effective_params.is_empty() {
        out.push_str("\n**Parameters**:\n");
        for (k, def) in &tpl.effective_params {
            match def {
                Some(v) => {
                    let _ = writeln!(out, "- `{k}` (default: `{v:?}`)");
                }
                None => {
                    let _ = writeln!(out, "- `{k}` *(required)*");
                }
            }
        }
    }
    if !tpl.raw_snippet.is_empty() {
        let _ = write!(out, "\n```kdl\n{}\n```", tpl.raw_snippet);
    }
    out
}

fn format_repo_hover(
    analysis: &WorkspaceAnalysis,
    repo: &RepoInfo,
    resolved: &ResolvedRepo,
) -> String {
    let mut out = format!("### Repo `{}`", resolved.name);
    if let Some((tpl_name, _)) = &repo.template_ref {
        if let Some(tpl) = analysis.templates.get(tpl_name)
            && tpl.extends_chain.len() > 1
        {
            let _ = write!(out, " · `{}`", tpl.extends_chain.join(" → "));
        } else {
            let _ = write!(out, " · `({tpl_name})`");
        }
    }
    if resolved.hidden {
        out.push_str(" *(hidden)*");
    }
    if resolved.sync.sync_type == SyncType::Command && !resolved.sync.enabled {
        out.push_str(" *(paused)*");
    }
    out.push_str("\n\n```kdl\n");
    // Sync section
    match resolved.sync.sync_type {
        SyncType::External => out.push_str("sync external\n"),
        SyncType::Command => {
            out.push_str("sync");
            if !resolved.sync.enabled {
                out.push_str(" enabled=#false");
            }
            if let Some(script) = &resolved.sync.script {
                let _ = write!(out, " script={script:?}");
            }
            if let Some(interval) = &resolved.sync.interval {
                let _ = write!(out, " interval=\"{interval}\"");
            }
            if let Some(timeout) = &resolved.sync.timeout {
                let _ = write!(out, " timeout=\"{timeout}\"");
            }
            if let Some(attempts) = resolved.sync.max_attempts {
                let _ = write!(out, " max-attempts={attempts}");
            }
            if let Some(retry) = &resolved.sync.retry_interval {
                let _ = write!(out, " retry-interval=\"{retry}\"");
            }
            if let Some(source) = &resolved.sync.source {
                let _ = write!(out, " source={source:?}");
            }
            if let Some(path) = &resolved.sync.path {
                let _ = write!(out, " path={path:?}");
            }
            if resolved.sync.args.is_empty() && resolved.sync.env.is_empty() {
                out.push('\n');
            } else {
                out.push_str(" {\n");
                if !resolved.sync.args.is_empty() {
                    out.push_str("    args");
                    for a in &resolved.sync.args {
                        let _ = write!(out, " {a:?}");
                    }
                    out.push('\n');
                }
                if !resolved.sync.env.is_empty() {
                    out.push_str("    env");
                    for (k, v) in &resolved.sync.env {
                        match v {
                            ScalarValue::Bool(b) => {
                                let _ = write!(out, " {k}={}", if *b { "#true" } else { "#false" });
                            }
                            ScalarValue::Int(i) => {
                                let _ = write!(out, " {k}={i}");
                            }
                            ScalarValue::Float(f) => {
                                let _ = write!(out, " {k}={f}");
                            }
                            ScalarValue::Str(s) => {
                                let _ = write!(out, " {k}={s:?}");
                            }
                        }
                    }
                    out.push('\n');
                }
                out.push_str("}\n");
            }
        }
    }

    // Serve section
    let _ = write!(out, "serve {}", serve_mode_kdl(resolved.serve.mode));
    if let Some(p) = &resolved.serve.path {
        let _ = write!(out, " path={p:?}");
    }
    if let Some(t) = &resolved.serve.target {
        let _ = write!(out, " target={t:?}");
    }
    if let Some(p) = &resolved.serve.proxy_to {
        let _ = write!(out, " proxy-to={p:?}");
    }
    if let Some(b) = &resolved.serve.s3_bucket {
        let _ = write!(out, " s3-bucket={b:?}");
    }
    if resolved.serve.strip_prefix {
        out.push_str(" strip-prefix=#true");
    }
    match &resolved.serve.show_hidden {
        ShowHidden::Bool(true) => out.push_str(" show-hidden=#true"),
        ShowHidden::Path(p) => {
            let _ = write!(out, " show-hidden={p:?}");
        }
        ShowHidden::Bool(false) => {}
    }
    if resolved.serve.no_redir_http {
        out.push_str(" no-redir-http=#true");
    }
    if resolved.serve.no_direct_serve {
        out.push_str(" no-direct-serve=#true");
    }
    if let Some(sub) = &resolved.serve.subdomain {
        let _ = write!(out, " subdomain={sub:?}");
    }
    match resolved.serve.unified {
        UnifiedMode::Default => {}
        UnifiedMode::Disable => out.push_str(" unified=\"disable\""),
        UnifiedMode::Proxy => out.push_str(" unified=\"proxy\""),
    }
    out.push('\n');

    // MirrorZ section (only when non-default)
    if !resolved.mirrorz.publish
        || resolved.mirrorz.upstream.is_some()
        || resolved.mirrorz.link_to.is_some()
        || resolved.mirrorz.url.is_some()
    {
        out.push_str("mirrorz");
        if !resolved.mirrorz.publish {
            out.push_str(" publish=#false");
        }
        if let Some(u) = &resolved.mirrorz.upstream {
            let _ = write!(out, " upstream={u:?}");
        }
        if let Some(l) = &resolved.mirrorz.link_to {
            let _ = write!(out, " link-to={l:?}");
        }
        if let Some(u) = &resolved.mirrorz.url {
            let _ = write!(out, " url={u:?}");
        }
        out.push('\n');
    }

    out.push_str("```");
    out
}

fn serve_mode_kdl(mode: ServeMode) -> &'static str {
    match mode {
        ServeMode::Default => "default",
        ServeMode::RsyncGateway => "rsync-gateway",
        ServeMode::MirrorIntel => "mirror-intel",
        ServeMode::Git => "git",
        ServeMode::Redir => "redir",
        ServeMode::RedirForce => "redir-force",
        ServeMode::Proxy => "proxy",
        ServeMode::Ignore => "ignore",
    }
}

/// Computes go-to-definition for `(template)`, `extends`, `mirrorz link-to`,
/// and `/opt/mirror-workers/...` script paths.
pub fn compute_definition(
    analysis: &WorkspaceAnalysis,
    sources: &[AnalyzedSource],
    active: &AnalyzedSource,
    pos: Position,
    workspace_roots: &[PathBuf],
) -> Option<GotoDefinitionResponse> {
    let offset = active.line_index.offset(&active.text, pos);

    for repo in analysis.repos.values() {
        if repo.source_id != active.id || !repo.node_span.contains(offset) {
            continue;
        }
        if let Some((tpl_name, tpl_span)) = &repo.template_ref
            && tpl_span.contains(offset)
            && let Some(tpl) = analysis.templates.get(tpl_name)
        {
            return location_for(sources, tpl.source_id, tpl.name_span)
                .map(GotoDefinitionResponse::Scalar);
        }
        if let Some((target_name, link_span)) = &repo.mirrorz_link_to
            && link_span.contains(offset)
            && let Some(target_repo) = analysis.repos.get(target_name)
        {
            return location_for(sources, target_repo.source_id, target_repo.name_span)
                .map(GotoDefinitionResponse::Scalar);
        }
        if let Some((path, span)) = &repo.sync_script
            && span.contains(offset)
        {
            return worker_definition(path, active, workspace_roots);
        }
    }

    for tpl in analysis.templates.values() {
        if tpl.source_id != active.id || !tpl.node_span.contains(offset) {
            continue;
        }
        if let Some((parent_name, ext_span)) = &tpl.extends
            && ext_span.contains(offset)
            && let Some(parent) = analysis.templates.get(parent_name)
        {
            return location_for(sources, parent.source_id, parent.name_span)
                .map(GotoDefinitionResponse::Scalar);
        }
        if let Some((path, span)) = &tpl.sync_script
            && span.contains(offset)
        {
            return worker_definition(path, active, workspace_roots);
        }
    }

    None
}

fn worker_definition(
    path: &str,
    active: &AnalyzedSource,
    workspace_roots: &[PathBuf],
) -> Option<GotoDefinitionResponse> {
    let rel = path.strip_prefix("/opt/mirror-workers/")?;
    let local = resolve_worker_script(rel, active.path.as_deref(), workspace_roots)?;
    Some(GotoDefinitionResponse::Scalar(Location {
        uri: path_to_uri(&local)?,
        range: Range::default(),
    }))
}

fn location_for(sources: &[AnalyzedSource], source_id: usize, span: ByteSpan) -> Option<Location> {
    let src = sources.iter().find(|s| s.id == source_id)?;
    Some(Location {
        uri: src.uri.clone(),
        range: src.line_index.range(&src.text, span),
    })
}

fn resolve_worker_script(
    rel: &str,
    active_path: Option<&Path>,
    workspace_roots: &[PathBuf],
) -> Option<PathBuf> {
    for root in workspace_roots {
        let cand = root.join("sisyphus").join("workers").join(rel);
        if cand.is_file() {
            return Some(cand);
        }
    }
    if let Some(mut dir) = active_path.and_then(|p| p.parent()) {
        for _ in 0..6 {
            let cand = dir.join("sisyphus").join("workers").join(rel);
            if cand.is_file() {
                return Some(cand);
            }
            let Some(parent) = dir.parent() else {
                break;
            };
            dir = parent;
        }
    }
    None
}

/// Computes document outline symbols for templates and repos in the active file.
#[allow(deprecated)]
pub fn compute_document_symbols(
    analysis: &WorkspaceAnalysis,
    active: &AnalyzedSource,
) -> Vec<DocumentSymbol> {
    let mut symbols = Vec::new();

    for tpl in analysis.templates.values() {
        if tpl.source_id != active.id {
            continue;
        }
        let detail = tpl.extends.as_ref().map(|(p, _)| format!("extends {p}"));
        symbols.push(DocumentSymbol {
            name: format!("template {}", tpl.name),
            detail,
            kind: SymbolKind::INTERFACE,
            tags: None,
            deprecated: None,
            range: active.line_index.range(&active.text, tpl.node_span),
            selection_range: active.line_index.range(&active.text, tpl.name_span),
            children: None,
        });
    }

    for repo in analysis.repos.values() {
        if repo.source_id != active.id {
            continue;
        }
        let mut detail_parts = Vec::new();
        if let Some((tpl, _)) = &repo.template_ref {
            detail_parts.push(format!("({tpl})"));
        }
        if let Some(resolved) = &repo.resolved {
            detail_parts.push(serve_mode_kdl(resolved.serve.mode).to_owned());
        }
        symbols.push(DocumentSymbol {
            name: repo.name.clone(),
            detail: (!detail_parts.is_empty()).then(|| detail_parts.join(" · ")),
            kind: SymbolKind::OBJECT,
            tags: None,
            deprecated: None,
            range: active.line_index.range(&active.text, repo.node_span),
            selection_range: active.line_index.range(&active.text, repo.name_span),
            children: None,
        });
    }

    symbols.sort_by_key(|s| (s.range.start.line, s.range.start.character));
    symbols
}

/// Computes context-aware completions for templates, params, node keywords, and
/// enum values.
pub fn compute_completions(
    analysis: &WorkspaceAnalysis,
    active: &AnalyzedSource,
    pos: Position,
) -> Vec<CompletionItem> {
    let offset = active.line_index.offset(&active.text, pos);
    let before = &active.text[..offset];
    let line_start = before.rfind('\n').map(|i| i + 1).unwrap_or(0);
    let line_prefix = &active.text[line_start..offset];
    let trimmed_line = line_prefix.trim_start();
    let rest_of_line = active.text[offset..].split('\n').next().unwrap_or_default();

    // 1. Inside `(<tpl>` annotation at start of a line
    if let Some(after_paren) = trimmed_line.strip_prefix('(')
        && !after_paren.contains(')')
    {
        let already_closed = rest_of_line.starts_with(')');
        return analysis
            .templates
            .values()
            .map(|tpl| {
                let sig = template_param_signature(tpl);
                let (insert, format) = if already_closed {
                    (tpl.name.clone(), InsertTextFormat::PLAIN_TEXT)
                } else {
                    (
                        build_template_repo_snippet(&tpl.name, tpl),
                        InsertTextFormat::SNIPPET,
                    )
                };
                CompletionItem {
                    label: tpl.name.clone(),
                    kind: Some(CompletionItemKind::INTERFACE),
                    detail: Some(sig),
                    insert_text: Some(insert),
                    insert_text_format: Some(format),
                    ..CompletionItem::default()
                }
            })
            .collect();
    }

    // 2. Inside `extends="..."`
    if is_inside_quoted_prop(line_prefix, "extends") {
        return analysis
            .templates
            .values()
            .map(|tpl| CompletionItem {
                label: tpl.name.clone(),
                kind: Some(CompletionItemKind::INTERFACE),
                detail: Some(template_param_signature(tpl)),
                ..CompletionItem::default()
            })
            .collect();
    }

    // 3. Inside `link-to="..."`
    if is_inside_quoted_prop(line_prefix, "link-to") {
        return analysis
            .repos
            .keys()
            .map(|name| CompletionItem {
                label: name.clone(),
                kind: Some(CompletionItemKind::REFERENCE),
                ..CompletionItem::default()
            })
            .collect();
    }

    // 4. Inside `unified="..."`
    if is_inside_quoted_prop(line_prefix, "unified") {
        return ["default", "disable", "proxy"]
            .into_iter()
            .map(|v| kw_item(v, CompletionItemKind::ENUM_MEMBER, "Unified routing mode"))
            .collect();
    }

    // 5. On a `(<tpl>)repo "..."` header line (after the repo name) -> offer unbound template params
    if let Some(after_paren) = trimmed_line.strip_prefix('(')
        && let Some((tpl_name, rest)) = after_paren.split_once(')')
        && rest.trim_start().starts_with("repo ")
        && !rest.contains('{')
    {
        let mut items = Vec::new();
        if let Some(tpl) = analysis.templates.get(tpl_name.trim()) {
            for (pkey, pdef) in &tpl.effective_params {
                if rest.contains(&format!("{pkey}=")) {
                    continue;
                }
                let detail = match pdef {
                    Some(d) => format!("template param (default: {d:?})"),
                    None => "required template param".to_owned(),
                };
                items.push(snippet_item(
                    pkey,
                    &format!("{pkey}=\"$1\""),
                    CompletionItemKind::PROPERTY,
                    &detail,
                ));
            }
        }
        if !rest.contains("hidden=") {
            items.push(snippet_item(
                "hidden",
                "hidden=#true",
                CompletionItemKind::PROPERTY,
                "Hide repo from public summary and MirrorZ",
            ));
        }
        return items;
    }

    // 6. Line-level keyword/property completions based on line prefix & block context
    if trimmed_line.starts_with("sync ") {
        return sync_property_completions();
    }
    if trimmed_line.starts_with("serve ") {
        return serve_property_completions();
    }
    if trimmed_line.starts_with("mirrorz ") {
        return mirrorz_property_completions();
    }

    match enclosing_block(before) {
        BlockContext::TopLevel => top_level_completions(analysis),
        BlockContext::Template => vec![
            snippet_item(
                "param",
                "param \"$1\"",
                CompletionItemKind::KEYWORD,
                "Declare template parameter",
            ),
            snippet_item("sync", "sync $0", CompletionItemKind::KEYWORD, "Sync layer"),
            snippet_item(
                "serve",
                "serve $0",
                CompletionItemKind::KEYWORD,
                "Serve layer",
            ),
            snippet_item(
                "mirrorz",
                "mirrorz $0",
                CompletionItemKind::KEYWORD,
                "MirrorZ metadata",
            ),
        ],
        BlockContext::Repo | BlockContext::Defaults => vec![
            snippet_item("sync", "sync $0", CompletionItemKind::KEYWORD, "Sync layer"),
            snippet_item(
                "serve",
                "serve $0",
                CompletionItemKind::KEYWORD,
                "Serve layer",
            ),
            snippet_item(
                "mirrorz",
                "mirrorz $0",
                CompletionItemKind::KEYWORD,
                "MirrorZ metadata",
            ),
        ],
        BlockContext::Sync => vec![
            snippet_item(
                "args",
                "args \"$1\"",
                CompletionItemKind::KEYWORD,
                "Replace inherited worker argv",
            ),
            snippet_item(
                "append-args",
                "append-args \"$1\"",
                CompletionItemKind::KEYWORD,
                "Append to inherited worker argv",
            ),
            snippet_item(
                "env",
                "env $1=$2",
                CompletionItemKind::KEYWORD,
                "Export SISYPHUS_<key> worker env vars",
            ),
        ],
        BlockContext::Serve => vec![snippet_item(
            "extra-directives",
            "extra-directives #\"$1\"#",
            CompletionItemKind::KEYWORD,
            "Raw Caddy directives",
        )],
    }
}

fn template_param_signature(tpl: &TemplateInfo) -> String {
    let params = tpl
        .effective_params
        .iter()
        .map(|(k, d)| match d {
            Some(v) => format!("[{k}={v:?}]"),
            None => format!("{k}=..."),
        })
        .collect::<Vec<_>>()
        .join(" ");
    if tpl.extends_chain.len() > 1 {
        format!("({}) {}", tpl.extends_chain.join(" → "), params)
            .trim()
            .to_owned()
    } else if params.is_empty() {
        "template (no params)".to_owned()
    } else {
        params
    }
}

fn build_template_repo_snippet(name: &str, tpl: &TemplateInfo) -> String {
    let mut s = format!("{name})repo \"$1\"");
    let mut idx = 2usize;
    for (k, def) in &tpl.effective_params {
        if def.is_none() {
            let _ = write!(s, " {k}=\"${idx}\"");
            idx += 1;
        }
    }
    s
}

fn top_level_completions(analysis: &WorkspaceAnalysis) -> Vec<CompletionItem> {
    let mut items = vec![
        snippet_item(
            "repo",
            "repo \"$1\" {\n    sync $2\n}",
            CompletionItemKind::SNIPPET,
            "Plain repository entry",
        ),
        snippet_item(
            "template",
            "template \"$1\" {\n    param \"$2\"\n    sync $3\n}",
            CompletionItemKind::SNIPPET,
            "Reusable repository template",
        ),
        snippet_item(
            "defaults",
            "defaults {\n    sync max-attempts=5 retry-interval=\"1min\"\n}",
            CompletionItemKind::KEYWORD,
            "Catalog-wide defaults",
        ),
        kw_item("log-level", CompletionItemKind::KEYWORD, "Daemon log level"),
        kw_item("scheduler", CompletionItemKind::KEYWORD, "Scheduler config"),
        kw_item(
            "metrics",
            CompletionItemKind::KEYWORD,
            "Prometheus exporter",
        ),
        kw_item("api", CompletionItemKind::KEYWORD, "Public and admin APIs"),
        kw_item("executor", CompletionItemKind::KEYWORD, "Execution backend"),
    ];
    for tpl in analysis.templates.values() {
        let mut snippet = format!("({})repo \"$1\"", tpl.name);
        let mut idx = 2usize;
        for (k, def) in &tpl.effective_params {
            if def.is_none() {
                let _ = write!(snippet, " {k}=\"${idx}\"");
                idx += 1;
            }
        }
        items.push(snippet_item(
            &format!("({})repo", tpl.name),
            &snippet,
            CompletionItemKind::INTERFACE,
            &template_param_signature(tpl),
        ));
    }
    items
}

fn sync_property_completions() -> Vec<CompletionItem> {
    vec![
        kw_item(
            "external",
            CompletionItemKind::KEYWORD,
            "Serve-only external repo (no worker)",
        ),
        snippet_item(
            "enabled",
            "enabled=#false",
            CompletionItemKind::PROPERTY,
            "Pause scheduling while keeping serving",
        ),
        snippet_item(
            "script",
            "script=\"/opt/mirror-workers/bin/$1\"",
            CompletionItemKind::PROPERTY,
            "Literal worker executable path",
        ),
        snippet_item(
            "interval",
            "interval=\"$1\"",
            CompletionItemKind::PROPERTY,
            "systemd.time(7) span or OnCalendar",
        ),
        snippet_item(
            "timeout",
            "timeout=\"$1\"",
            CompletionItemKind::PROPERTY,
            "Manager-enforced attempt deadline",
        ),
        snippet_item(
            "max-attempts",
            "max-attempts=$1",
            CompletionItemKind::PROPERTY,
            "Total attempts per sync cycle (>= 1)",
        ),
        snippet_item(
            "retry-interval",
            "retry-interval=\"$1\"",
            CompletionItemKind::PROPERTY,
            "Delay between failed attempts",
        ),
        snippet_item(
            "rlimit-mem",
            "rlimit-mem=\"$1\"",
            CompletionItemKind::PROPERTY,
            "Optional RLIMIT_AS memory limit",
        ),
        snippet_item(
            "source",
            "source=\"$1\"",
            CompletionItemKind::PROPERTY,
            "Worker upstream (SISYPHUS_source)",
        ),
        snippet_item(
            "path",
            "path=\"/srv/mirror/$1\"",
            CompletionItemKind::PROPERTY,
            "Worker destination (SISYPHUS_path)",
        ),
    ]
}

fn serve_property_completions() -> Vec<CompletionItem> {
    vec![
        kw_item(
            "default",
            CompletionItemKind::ENUM_MEMBER,
            "Direct file_server + yadex",
        ),
        kw_item(
            "rsync-gateway",
            CompletionItemKind::ENUM_MEMBER,
            "Reverse proxy to rsync-gateway",
        ),
        kw_item(
            "mirror-intel",
            CompletionItemKind::ENUM_MEMBER,
            "Reverse proxy to mirror-intel",
        ),
        kw_item(
            "git",
            CompletionItemKind::ENUM_MEMBER,
            "Git Smart/Dumb HTTP backend",
        ),
        kw_item("redir", CompletionItemKind::ENUM_MEMBER, "HTTP redirect"),
        kw_item(
            "redir-force",
            CompletionItemKind::ENUM_MEMBER,
            "Forced redirect (ignoring path suffix)",
        ),
        kw_item("proxy", CompletionItemKind::ENUM_MEMBER, "Reverse proxy"),
        kw_item("ignore", CompletionItemKind::ENUM_MEMBER, "Not served"),
        snippet_item(
            "path",
            "path=\"/srv/mirror/$1\"",
            CompletionItemKind::PROPERTY,
            "Served local path",
        ),
        snippet_item(
            "target",
            "target=\"$1\"",
            CompletionItemKind::PROPERTY,
            "Redirect target URL",
        ),
        snippet_item(
            "proxy-to",
            "proxy-to=\"$1\"",
            CompletionItemKind::PROPERTY,
            "Reverse proxy upstream URL",
        ),
        snippet_item(
            "s3-bucket",
            "s3-bucket=\"$1\"",
            CompletionItemKind::PROPERTY,
            "Override host default S3 bucket",
        ),
        snippet_item(
            "strip-prefix",
            "strip-prefix=#true",
            CompletionItemKind::PROPERTY,
            "Strip repo prefix before proxying",
        ),
        snippet_item(
            "show-hidden",
            "show-hidden=#true",
            CompletionItemKind::PROPERTY,
            "Expose dotfiles or space-separated allowlist",
        ),
        snippet_item(
            "no-redir-http",
            "no-redir-http=#true",
            CompletionItemKind::PROPERTY,
            "Serve plain HTTP without HTTPS redirect",
        ),
        snippet_item(
            "no-direct-serve",
            "no-direct-serve=#true",
            CompletionItemKind::PROPERTY,
            "Disable direct file serving",
        ),
        snippet_item(
            "subdomain",
            "subdomain=\"$1\"",
            CompletionItemKind::PROPERTY,
            "Dedicated vhost subdomain",
        ),
        snippet_item(
            "unified",
            "unified=\"$1\"",
            CompletionItemKind::PROPERTY,
            "Unified routing mode (default|disable|proxy)",
        ),
    ]
}

fn mirrorz_property_completions() -> Vec<CompletionItem> {
    vec![
        snippet_item(
            "publish",
            "publish=#false",
            CompletionItemKind::PROPERTY,
            "Exclude from mirrorz.json while keeping sync/status",
        ),
        snippet_item(
            "upstream",
            "upstream=\"$1\"",
            CompletionItemKind::PROPERTY,
            "Explicit public upstream URL for MirrorZ",
        ),
        snippet_item(
            "link-to",
            "link-to=\"$1\"",
            CompletionItemKind::PROPERTY,
            "Inherit status/size/upstream from another repo",
        ),
        snippet_item(
            "url",
            "url=\"$1\"",
            CompletionItemKind::PROPERTY,
            "Override public URL in mirrorz.json",
        ),
    ]
}

fn kw_item(label: &str, kind: CompletionItemKind, detail: &str) -> CompletionItem {
    CompletionItem {
        label: label.to_owned(),
        kind: Some(kind),
        detail: Some(detail.to_owned()),
        ..CompletionItem::default()
    }
}

fn snippet_item(
    label: &str,
    snippet: &str,
    kind: CompletionItemKind,
    detail: &str,
) -> CompletionItem {
    CompletionItem {
        label: label.to_owned(),
        kind: Some(kind),
        detail: Some(detail.to_owned()),
        insert_text: Some(snippet.to_owned()),
        insert_text_format: Some(InsertTextFormat::SNIPPET),
        ..CompletionItem::default()
    }
}

fn is_inside_quoted_prop(line_prefix: &str, prop_name: &str) -> bool {
    let needle = format!("{prop_name}=\"");
    if let Some(pos) = line_prefix.rfind(&needle) {
        let after = &line_prefix[pos + needle.len()..];
        !after.contains('"')
    } else {
        false
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BlockContext {
    TopLevel,
    Template,
    Repo,
    Defaults,
    Sync,
    Serve,
}

fn enclosing_block(before_cursor: &str) -> BlockContext {
    let mut stack: Vec<BlockContext> = Vec::new();
    for line in before_cursor.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("//") || trimmed.starts_with("/-") {
            continue;
        }
        // Simple brace tracker ignoring string literals.
        let mut in_str = false;
        let mut escaped = false;
        let mut opens = 0usize;
        let mut closes = 0usize;
        for ch in trimmed.chars() {
            if in_str {
                if escaped {
                    escaped = false;
                } else if ch == '\\' {
                    escaped = true;
                } else if ch == '"' {
                    in_str = false;
                }
                continue;
            }
            match ch {
                '"' => in_str = true,
                '{' => opens += 1,
                '}' => closes += 1,
                _ => {}
            }
        }
        if opens > closes {
            let kind = if trimmed.starts_with("template ") || trimmed == "template{" {
                BlockContext::Template
            } else if trimmed.starts_with("defaults") {
                BlockContext::Defaults
            } else if trimmed.starts_with("sync") {
                BlockContext::Sync
            } else if trimmed.starts_with("serve") {
                BlockContext::Serve
            } else if trimmed.starts_with("repo ")
                || (trimmed.starts_with('(') && trimmed.contains(")repo"))
            {
                BlockContext::Repo
            } else {
                stack.last().copied().unwrap_or(BlockContext::TopLevel)
            };
            for _ in 0..(opens - closes) {
                stack.push(kind);
            }
        } else if closes > opens {
            for _ in 0..(closes - opens) {
                stack.pop();
            }
        }
    }
    stack.last().copied().unwrap_or(BlockContext::TopLevel)
}
