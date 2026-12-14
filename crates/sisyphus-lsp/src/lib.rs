//! Sisyphus KDL v2.0.0 Language Server (`sisyphus-lsp`).

pub mod handlers;
pub mod text;

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

use lsp_server::{Connection, Message, Notification, Request, Response};
use lsp_types::notification::{
    DidChangeTextDocument, DidCloseTextDocument, DidOpenTextDocument, DidSaveTextDocument,
    Notification as _, PublishDiagnostics,
};
use lsp_types::request::{
    Completion, DocumentSymbolRequest, GotoDefinition, HoverRequest, InlayHintRequest, Request as _,
};
use lsp_types::{
    CompletionOptions, CompletionResponse, DocumentSymbolResponse, HoverProviderCapability,
    InitializeParams, OneOf, PublishDiagnosticsParams, ServerCapabilities,
    TextDocumentSyncCapability, TextDocumentSyncKind, Uri,
};
use serde::Deserialize;
use sisyphus_schema::inspect::{SourceInput, WorkspaceAnalysis, analyze_sources};

use crate::handlers::{
    AnalyzedSource, compute_completions, compute_definition, compute_diagnostics,
    compute_document_symbols, compute_hover, compute_inlay_hints,
};
use crate::text::{LineIndex, path_to_uri, uri_to_path};

#[derive(Debug, Default, Deserialize)]
struct InitOptions {
    #[serde(default)]
    templates: Vec<PathBuf>,
}

/// Returns the LSP `ServerCapabilities` advertised by `sisyphus-lsp`.
pub fn server_capabilities() -> ServerCapabilities {
    ServerCapabilities {
        text_document_sync: Some(TextDocumentSyncCapability::Kind(TextDocumentSyncKind::FULL)),
        inlay_hint_provider: Some(OneOf::Left(true)),
        hover_provider: Some(HoverProviderCapability::Simple(true)),
        definition_provider: Some(OneOf::Left(true)),
        document_symbol_provider: Some(OneOf::Left(true)),
        completion_provider: Some(CompletionOptions {
            trigger_characters: Some(vec![
                "(".to_owned(),
                "\"".to_owned(),
                " ".to_owned(),
                "-".to_owned(),
            ]),
            ..CompletionOptions::default()
        }),
        ..ServerCapabilities::default()
    }
}

pub struct ServerState {
    workspace_roots: Vec<PathBuf>,
    configured_templates: Vec<PathBuf>,
    open_docs: HashMap<Uri, String>,
    /// Include candidates not yet on disk so opening a new layer refreshes its consumers.
    template_candidates: HashMap<Uri, Vec<Uri>>,
    /// Cached last syntax-valid analysis per document for resilient completions.
    last_good: HashMap<Uri, WorkspaceAnalysis>,
}

fn template_key(path: &Path) -> PathBuf {
    // Header directives commonly contain `..` even when the file is still unsaved.
    fs::canonicalize(path).unwrap_or_else(|_| {
        match (
            path.parent().and_then(|p| fs::canonicalize(p).ok()),
            path.file_name(),
        ) {
            (Some(parent), Some(name)) => parent.join(name),
            _ => path.to_owned(),
        }
    })
}

impl ServerState {
    pub fn new(init_params: &InitializeParams, cli_templates: Vec<PathBuf>) -> Self {
        let mut workspace_roots = Vec::new();
        if let Some(folders) = &init_params.workspace_folders {
            for f in folders {
                if let Some(p) = uri_to_path(&f.uri) {
                    workspace_roots.push(p);
                }
            }
        }
        #[allow(deprecated)]
        if workspace_roots.is_empty()
            && let Some(root_uri) = &init_params.root_uri
            && let Some(p) = uri_to_path(root_uri)
        {
            workspace_roots.push(p);
        }

        let mut configured_templates = cli_templates;
        if let Some(opts) = &init_params.initialization_options
            && let Ok(parsed) = serde_json::from_value::<InitOptions>(opts.clone())
        {
            configured_templates.extend(parsed.templates);
        }

        Self {
            workspace_roots,
            configured_templates,
            open_docs: HashMap::new(),
            template_candidates: HashMap::new(),
            last_good: HashMap::new(),
        }
    }

    fn doc_text(&self, uri: &Uri) -> Option<String> {
        if let Some(text) = self.open_docs.get(uri) {
            return Some(text.clone());
        }
        let path = uri_to_path(uri)?;
        if !path.is_file() {
            return None;
        }
        fs::read_to_string(path).ok()
    }

    /// Discovers ordered template files to layer ahead of `active_uri`:
    /// 1. `// @templates <path>` or `// @sisyphus-templates <path>` directives
    /// 2. Configured CLI / `initializationOptions.templates`
    /// 3. Auto-discovered `<dir>/templates.kdl` and `<dir>/sisyphus/templates.kdl`
    ///    walking up to workspace/git root (skipped when editing a `templates.kdl` itself).
    fn discover_templates(&self, active_uri: &Uri, active_text: &str) -> Vec<Uri> {
        let active_path = uri_to_path(active_uri);
        let mut seen = HashSet::new();
        if let Some(path) = &active_path {
            seen.insert(template_key(path));
        }

        let mut result = Vec::new();
        let mut push_candidate = |p: PathBuf| {
            let key = template_key(&p);
            if let Some(uri) = path_to_uri(&key)
                && seen.insert(key)
            {
                result.push(uri);
            }
        };

        // 1. Header comment directives (`// @templates ../../sisyphus/templates.kdl`)
        for line in active_text.lines().take(30) {
            let trimmed = line.trim();
            let raw_target = trimmed
                .strip_prefix("// @templates ")
                .or_else(|| trimmed.strip_prefix("// @sisyphus-templates "));
            if let Some(target) = raw_target {
                let target = target.trim();
                if !target.is_empty() {
                    let path = PathBuf::from(target);
                    let resolved = if path.is_absolute() {
                        path
                    } else if let Some(dir) = active_path.as_deref().and_then(Path::parent) {
                        dir.join(path)
                    } else {
                        path
                    };
                    push_candidate(resolved);
                }
            }
        }

        // 2. Explicitly configured templates
        for tpl in &self.configured_templates {
            let resolved = if tpl.is_absolute() {
                tpl.clone()
            } else if let Some(root) = self.workspace_roots.first() {
                root.join(tpl)
            } else {
                tpl.clone()
            };
            push_candidate(resolved);
        }

        // 3. Convention-based discovery unless editing a `templates.kdl` file directly
        let is_templates_file = active_path
            .as_deref()
            .and_then(Path::file_name)
            .and_then(|n| n.to_str())
            .is_some_and(|n| n == "templates.kdl");

        if !is_templates_file {
            if let Some(mut dir) = active_path.as_deref().and_then(Path::parent) {
                for _ in 0..8 {
                    push_candidate(dir.join("templates.kdl"));
                    push_candidate(dir.join("sisyphus").join("templates.kdl"));
                    if dir.join(".git").exists() || self.workspace_roots.iter().any(|r| r == dir) {
                        break;
                    }
                    let Some(parent) = dir.parent() else {
                        break;
                    };
                    dir = parent;
                }
            }
            for root in &self.workspace_roots {
                push_candidate(root.join("sisyphus").join("templates.kdl"));
                push_candidate(root.join("templates.kdl"));
            }
        }

        result
    }

    fn load_and_analyze(&mut self, uri: &Uri) -> Option<(Vec<AnalyzedSource>, WorkspaceAnalysis)> {
        let active_text = self.doc_text(uri)?;
        let active_path = uri_to_path(uri);
        let template_uris = self.discover_templates(uri, &active_text);

        let mut sources = Vec::with_capacity(template_uris.len() + 1);
        for tpl_uri in &template_uris {
            let Some(text) = self.doc_text(tpl_uri) else {
                continue;
            };
            let line_index = LineIndex::new(&text);
            sources.push(AnalyzedSource {
                id: sources.len(),
                uri: tpl_uri.clone(),
                path: uri_to_path(tpl_uri),
                text,
                line_index,
            });
        }
        if self.open_docs.contains_key(uri) {
            self.template_candidates.insert(uri.clone(), template_uris);
        }

        let active_id = sources.len();
        sources.push(AnalyzedSource {
            id: active_id,
            uri: uri.clone(),
            path: active_path,
            line_index: LineIndex::new(&active_text),
            text: active_text,
        });

        let inputs: Vec<SourceInput<'_>> = sources
            .iter()
            .map(|s| SourceInput {
                id: s.id,
                name: s.uri.as_str(),
                text: &s.text,
            })
            .collect();
        let analysis = analyze_sources(&inputs);

        if !analysis.templates.is_empty() || !analysis.repos.is_empty() {
            self.last_good.insert(uri.clone(), analysis.clone());
        }

        Some((sources, analysis))
    }

    fn publish_diagnostics_for(&mut self, connection: &Connection, uri: &Uri) {
        let Some((sources, analysis)) = self.load_and_analyze(uri) else {
            return;
        };
        let Some(active) = sources.last() else {
            return;
        };
        let diagnostics = compute_diagnostics(&analysis, active);
        Self::send_diagnostics(connection, uri, diagnostics);
    }

    fn send_diagnostics(
        connection: &Connection,
        uri: &Uri,
        diagnostics: Vec<lsp_types::Diagnostic>,
    ) {
        let params = PublishDiagnosticsParams {
            uri: uri.clone(),
            diagnostics,
            version: None,
        };
        let notif = Notification::new(PublishDiagnostics::METHOD.to_owned(), params);
        let _ = connection.sender.send(Message::Notification(notif));
    }

    fn refresh_open_dependents(&mut self, connection: &Connection, changed_uri: &Uri) {
        let others: Vec<Uri> = self
            .template_candidates
            .iter()
            .filter(|(_, candidates)| candidates.contains(changed_uri))
            .map(|(uri, _)| uri.clone())
            .collect();
        for other in others {
            self.last_good.remove(&other);
            self.publish_diagnostics_for(connection, &other);
        }
    }
}

/// Runs the main LSP event loop on `connection` until shutdown/exit.
pub fn run_server(
    connection: &Connection,
    init_params: InitializeParams,
    cli_templates: Vec<PathBuf>,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let mut state = ServerState::new(&init_params, cli_templates);

    for msg in &connection.receiver {
        match msg {
            Message::Request(req) => {
                if connection.handle_shutdown(&req)? {
                    return Ok(());
                }
                let resp = handle_request(&mut state, req);
                connection.sender.send(Message::Response(resp))?;
            }
            Message::Notification(notif) => {
                handle_notification(&mut state, connection, notif);
            }
            Message::Response(_) => {}
        }
    }
    Ok(())
}

fn handle_notification(state: &mut ServerState, connection: &Connection, notif: Notification) {
    match notif.method.as_str() {
        DidOpenTextDocument::METHOD => {
            if let Ok(params) =
                serde_json::from_value::<lsp_types::DidOpenTextDocumentParams>(notif.params)
            {
                let uri = params.text_document.uri;
                state
                    .open_docs
                    .insert(uri.clone(), params.text_document.text);
                state.publish_diagnostics_for(connection, &uri);
                state.refresh_open_dependents(connection, &uri);
            }
        }
        DidChangeTextDocument::METHOD => {
            if let Ok(params) =
                serde_json::from_value::<lsp_types::DidChangeTextDocumentParams>(notif.params)
                && let Some(change) = params.content_changes.into_iter().last()
            {
                let uri = params.text_document.uri;
                state.open_docs.insert(uri.clone(), change.text);
                state.publish_diagnostics_for(connection, &uri);
                state.refresh_open_dependents(connection, &uri);
            }
        }
        DidSaveTextDocument::METHOD => {
            if let Ok(params) =
                serde_json::from_value::<lsp_types::DidSaveTextDocumentParams>(notif.params)
            {
                let uri = params.text_document.uri;
                if let Some(text) = params.text {
                    state.open_docs.insert(uri.clone(), text);
                }
                state.publish_diagnostics_for(connection, &uri);
                state.refresh_open_dependents(connection, &uri);
            }
        }
        DidCloseTextDocument::METHOD => {
            if let Ok(params) =
                serde_json::from_value::<lsp_types::DidCloseTextDocumentParams>(notif.params)
            {
                let uri = params.text_document.uri;
                state.open_docs.remove(&uri);
                state.template_candidates.remove(&uri);
                state.last_good.remove(&uri);
                ServerState::send_diagnostics(connection, &uri, Vec::new());
                state.refresh_open_dependents(connection, &uri);
            }
        }
        _ => {}
    }
}

fn handle_request(state: &mut ServerState, req: Request) -> Response {
    match req.method.as_str() {
        InlayHintRequest::METHOD => {
            let Ok(params) = serde_json::from_value::<lsp_types::InlayHintParams>(req.params)
            else {
                return Response::new_err(req.id, -32602, "invalid InlayHintParams".to_owned());
            };
            let hints = state
                .load_and_analyze(&params.text_document.uri)
                .and_then(|(sources, analysis)| {
                    let active = sources.last()?;
                    Some(compute_inlay_hints(&analysis, active, params.range))
                })
                .unwrap_or_default();
            Response::new_ok(req.id, hints)
        }
        HoverRequest::METHOD => {
            let Ok(params) = serde_json::from_value::<lsp_types::HoverParams>(req.params) else {
                return Response::new_err(req.id, -32602, "invalid HoverParams".to_owned());
            };
            let uri = params.text_document_position_params.text_document.uri;
            let pos = params.text_document_position_params.position;
            let hover = state
                .load_and_analyze(&uri)
                .and_then(|(sources, analysis)| {
                    let active = sources.last()?;
                    compute_hover(&analysis, active, pos)
                });
            Response::new_ok(req.id, hover)
        }
        GotoDefinition::METHOD => {
            let Ok(params) = serde_json::from_value::<lsp_types::GotoDefinitionParams>(req.params)
            else {
                return Response::new_err(
                    req.id,
                    -32602,
                    "invalid GotoDefinitionParams".to_owned(),
                );
            };
            let uri = params.text_document_position_params.text_document.uri;
            let pos = params.text_document_position_params.position;
            let roots = state.workspace_roots.clone();
            let def = state
                .load_and_analyze(&uri)
                .and_then(|(sources, analysis)| {
                    let active = sources.last()?;
                    compute_definition(&analysis, &sources, active, pos, &roots)
                });
            Response::new_ok(req.id, def)
        }
        DocumentSymbolRequest::METHOD => {
            let Ok(params) = serde_json::from_value::<lsp_types::DocumentSymbolParams>(req.params)
            else {
                return Response::new_err(
                    req.id,
                    -32602,
                    "invalid DocumentSymbolParams".to_owned(),
                );
            };
            let symbols = state.load_and_analyze(&params.text_document.uri).and_then(
                |(sources, analysis)| {
                    let active = sources.last()?;
                    Some(DocumentSymbolResponse::Nested(compute_document_symbols(
                        &analysis, active,
                    )))
                },
            );
            Response::new_ok(req.id, symbols)
        }
        Completion::METHOD => {
            let Ok(params) = serde_json::from_value::<lsp_types::CompletionParams>(req.params)
            else {
                return Response::new_err(req.id, -32602, "invalid CompletionParams".to_owned());
            };
            let uri = params.text_document_position.text_document.uri;
            let pos = params.text_document_position.position;
            let items = state
                .load_and_analyze(&uri)
                .and_then(|(sources, mut analysis)| {
                    // Fall back to last good template/repo symbols if syntax is mid-edit.
                    if analysis.templates.is_empty()
                        && let Some(prev) = state.last_good.get(&uri)
                    {
                        analysis.templates = prev.templates.clone();
                        if analysis.repos.is_empty() {
                            analysis.repos = prev.repos.clone();
                        }
                    }
                    let active = sources.last()?;
                    Some(compute_completions(&analysis, active, pos))
                })
                .unwrap_or_default();
            Response::new_ok(req.id, CompletionResponse::Array(items))
        }
        _ => Response::new_err(
            req.id,
            -32601,
            format!("method not supported: {}", req.method),
        ),
    }
}
