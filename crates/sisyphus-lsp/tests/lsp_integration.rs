use std::fs;
use std::thread;

use lsp_server::{Connection, Message, Notification, Request, RequestId};
use lsp_types::notification::{
    DidChangeTextDocument, DidCloseTextDocument, DidOpenTextDocument, Exit, Notification as _,
    PublishDiagnostics,
};
use lsp_types::request::{
    Completion, DocumentSymbolRequest, GotoDefinition, HoverRequest, InlayHintRequest, Shutdown,
};
use lsp_types::{
    CompletionParams, CompletionResponse, DidChangeTextDocumentParams, DidCloseTextDocumentParams,
    DidOpenTextDocumentParams, DocumentSymbolParams, DocumentSymbolResponse, GotoDefinitionParams,
    GotoDefinitionResponse, Hover, HoverContents, HoverParams, InitializeParams, InlayHint,
    InlayHintLabel, InlayHintParams, MarkupContent, Position, PublishDiagnosticsParams, Range,
    TextDocumentContentChangeEvent, TextDocumentIdentifier, TextDocumentItem,
    TextDocumentPositionParams, Uri, VersionedTextDocumentIdentifier, WorkspaceFolder,
};
use sisyphus_lsp::text::{LineIndex, path_to_uri};
use tempfile::TempDir;

const SAMPLE_TEMPLATES: &str = r#"defaults {
    sync max-attempts=5 retry-interval="1min"
}

template "rsync" {
    param "interval"
    param "source"
    sync script="/opt/mirror-workers/bin/rsync" \
         interval="{interval}" source="{source}" path="/srv/mirror/{name}" timeout="6h"
}

template "git" {
    param "interval"
    param "source"
    sync script="/opt/mirror-workers/bin/git-mirror" \
         interval="{interval}" source="{source}" path="/srv/mirror/{name}" timeout="2h"
    serve git
}

template "lean-git" extends="git" {
    sync path="/srv/mirror/{name}.git"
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

template "redir" {
    param "target"
    sync external
    serve redir target="{target}"
}

template "ftp-redir" extends="redir" {
    param "target" default="{{scheme}}://ftp.sjtu.edu.cn/{name}"
}

template "mirror-intel" {
    sync external
    serve mirror-intel
}
"#;

const SAMPLE_CATALOG: &str = r#"(rsync)repo "alpine" interval="4h" source="rsync://rsync.alpinelinux.org/alpine/"
(lean-git)repo "git/lean4-packages/aesop" interval="3h" source="https://github.com/JLimperg/aesop.git"
(github-release)repo "github/FreeCAD" upstream="FreeCAD/FreeCAD"
(ftp-redir)repo "fedora/linux"
(mirror-intel)repo "flutter_infra" {
    mirrorz publish=#false
}
(mirror-intel)repo "flutter" hidden=#true {
    mirrorz link-to="flutter_infra"
}
repo "custom-rsync" {
    sync script="/opt/mirror-workers/bin/rsync" interval="6h" source="rsync://example.org/x/" path="/srv/mirror/custom-rsync"
}
"#;

struct Harness {
    _tmp: TempDir,
    client: Connection,
    server_thread: Option<thread::JoinHandle<()>>,
    next_id: i32,
    templates_uri: Uri,
    catalog_uri: Uri,
    worker_rsync_uri: Uri,
}

impl Harness {
    fn new() -> Self {
        let tmp = TempDir::new().expect("tempdir");
        let root = tmp.path();
        fs::create_dir_all(root.join("sisyphus/workers/bin")).unwrap();
        fs::create_dir_all(root.join("hosts/mirror-test")).unwrap();

        let templates_path = root.join("sisyphus/templates.kdl");
        let catalog_path = root.join("hosts/mirror-test/config.kdl");
        let worker_rsync_path = root.join("sisyphus/workers/bin/rsync");
        fs::write(&templates_path, SAMPLE_TEMPLATES).unwrap();
        fs::write(&catalog_path, SAMPLE_CATALOG).unwrap();
        fs::write(&worker_rsync_path, "#!/usr/bin/env bash\n").unwrap();

        let (client, server) = Connection::memory();
        let root_uri = path_to_uri(root).unwrap();
        let init_params = InitializeParams {
            workspace_folders: Some(vec![WorkspaceFolder {
                uri: root_uri,
                name: "test-workspace".to_owned(),
            }]),
            ..InitializeParams::default()
        };

        let server_thread = thread::spawn(move || {
            sisyphus_lsp::run_server(&server, init_params, Vec::new()).unwrap();
        });

        Self {
            _tmp: tmp,
            client,
            server_thread: Some(server_thread),
            next_id: 1,
            templates_uri: path_to_uri(&templates_path).unwrap(),
            catalog_uri: path_to_uri(&catalog_path).unwrap(),
            worker_rsync_uri: path_to_uri(&worker_rsync_path).unwrap(),
        }
    }

    fn send_notif<N: lsp_types::notification::Notification>(&self, params: N::Params) {
        let notif = Notification::new(N::METHOD.to_owned(), params);
        self.client
            .sender
            .send(Message::Notification(notif))
            .unwrap();
    }

    fn send_req<R: lsp_types::request::Request>(&mut self, params: R::Params) -> R::Result {
        let id = RequestId::from(self.next_id);
        self.next_id += 1;
        let req = Request::new(id.clone(), R::METHOD.to_owned(), params);
        self.client.sender.send(Message::Request(req)).unwrap();

        loop {
            match self.client.receiver.recv().unwrap() {
                Message::Response(resp) if resp.id == id => {
                    let val = resp.response_result.expect("unexpected LSP error");
                    return serde_json::from_value(val).unwrap();
                }
                Message::Notification(_) => continue,
                other => panic!("unexpected LSP message: {other:?}"),
            }
        }
    }

    fn open(&self, uri: &Uri, text: &str) -> PublishDiagnosticsParams {
        self.send_notif::<DidOpenTextDocument>(DidOpenTextDocumentParams {
            text_document: TextDocumentItem {
                uri: uri.clone(),
                language_id: "kdl".to_owned(),
                version: 1,
                text: text.to_owned(),
            },
        });
        self.recv_diagnostics(uri)
    }

    fn close(&self, uri: &Uri) {
        self.send_notif::<DidCloseTextDocument>(DidCloseTextDocumentParams {
            text_document: TextDocumentIdentifier { uri: uri.clone() },
        });
        assert!(self.recv_diagnostics(uri).diagnostics.is_empty());
    }

    fn recv_diagnostics(&self, target_uri: &Uri) -> PublishDiagnosticsParams {
        loop {
            match self
                .client
                .receiver
                .recv_timeout(std::time::Duration::from_secs(5))
                .unwrap()
            {
                Message::Notification(n) if n.method == PublishDiagnostics::METHOD => {
                    let params: PublishDiagnosticsParams =
                        serde_json::from_value(n.params).unwrap();
                    if &params.uri == target_uri {
                        return params;
                    }
                }
                other => panic!("expected PublishDiagnostics, got {other:?}"),
            }
        }
    }

    fn shutdown(mut self) {
        let _: () = self.send_req::<Shutdown>(());
        self.send_notif::<Exit>(());
        if let Some(handle) = self.server_thread.take() {
            handle.join().unwrap();
        }
    }
}

fn pos_of(text: &str, needle: &str) -> Position {
    let idx = LineIndex::new(text);
    let off = text.find(needle).expect("needle not found");
    idx.position(text, off + 1)
}

#[test]
fn opening_and_closing_unsaved_templates_refreshes_catalog_and_clears_diagnostics() {
    let h = Harness::new();
    fs::remove_file(h._tmp.path().join("sisyphus/templates.kdl")).unwrap();
    let catalog = r#"(new-template)repo "demo""#;
    let before = h.open(&h.catalog_uri, catalog);
    assert!(before.diagnostics[0].message.contains("unknown template"));

    let templates = "scheduler concurrent-limit=0\ntemplate new-template { sync external }";
    let opened = h.open(&h.templates_uri, templates);
    assert_eq!(opened.diagnostics.len(), 1);
    assert!(opened.diagnostics[0].message.contains("concurrent-limit"));
    assert!(h.recv_diagnostics(&h.catalog_uri).diagnostics.is_empty());

    h.close(&h.templates_uri);
    let after = h.recv_diagnostics(&h.catalog_uri);
    assert_eq!(after.diagnostics, before.diagnostics);
    h.shutdown();
}

#[test]
fn worker_script_definition_in_shared_and_inline_templates() {
    let mut h = Harness::new();
    for (uri, text) in [
        (h.templates_uri.clone(), SAMPLE_TEMPLATES),
        (
            h.catalog_uri.clone(),
            r#"template "inline" { sync script="/opt/mirror-workers/bin/rsync" interval="1h" }"#,
        ),
    ] {
        assert!(h.open(&uri, text).diagnostics.is_empty());
        let def = h.send_req::<GotoDefinition>(GotoDefinitionParams {
            text_document_position_params: TextDocumentPositionParams {
                text_document: TextDocumentIdentifier { uri },
                position: pos_of(text, "bin/rsync"),
            },
            work_done_progress_params: Default::default(),
            partial_result_params: Default::default(),
        });
        let Some(GotoDefinitionResponse::Scalar(loc)) = def else {
            panic!("expected worker script definition");
        };
        assert_eq!(loc.uri, h.worker_rsync_uri);
    }
    h.shutdown();
}

#[test]
fn end_to_end_inlay_hints_hover_definition_completion_symbols_and_diagnostics() {
    let mut h = Harness::new();

    // 1. Open catalog -> auto-discovers `sisyphus/templates.kdl`, 0 diagnostics
    h.send_notif::<DidOpenTextDocument>(DidOpenTextDocumentParams {
        text_document: TextDocumentItem {
            uri: h.catalog_uri.clone(),
            language_id: "kdl".to_owned(),
            version: 1,
            text: SAMPLE_CATALOG.to_owned(),
        },
    });
    let diags = h.recv_diagnostics(&h.catalog_uri);
    assert!(
        diags.diagnostics.is_empty(),
        "expected clean catalog, got: {:?}",
        diags.diagnostics
    );

    // 2. Inlay hints on catalog
    let hints: Vec<InlayHint> = h
        .send_req::<InlayHintRequest>(InlayHintParams {
            work_done_progress_params: Default::default(),
            text_document: TextDocumentIdentifier {
                uri: h.catalog_uri.clone(),
            },
            range: Range::new(Position::new(0, 0), Position::new(50, 0)),
        })
        .unwrap_or_default();
    let labels: Vec<String> = hints
        .iter()
        .map(|hint| match &hint.label {
            InlayHintLabel::String(s) => s.clone(),
            InlayHintLabel::LabelParts(p) => p.iter().map(|x| x.value.as_str()).collect(),
        })
        .collect();
    assert!(
        labels
            .iter()
            .any(|l| l.contains("6h") && l.contains("/srv/mirror/alpine")),
        "missing alpine inlay hint in {labels:?}"
    );
    assert!(
        labels
            .iter()
            .any(|l| l.contains("git") && l.contains("/srv/mirror/git/lean4-packages/aesop.git")),
        "missing lean-git inlay hint in {labels:?}"
    );
    assert!(
        labels.iter().any(|l| l.contains("interval=\"1d\"")
            && l.contains("retain=5")
            && l.contains("/github-release/FreeCAD/FreeCAD/releases/download/?mirror_intel_list")),
        "missing github-release defaulted params + target hint in {labels:?}"
    );
    assert!(
        labels
            .iter()
            .any(|l| l.contains("→ {scheme}://ftp.sjtu.edu.cn/fedora/linux")),
        "missing ftp-redir target hint in {labels:?}"
    );
    assert!(
        labels.iter().any(|l| l.contains("mirrorz:off")),
        "missing mirrorz:off hint in {labels:?}"
    );

    // 3. Hover on `(lean-git)` shows template extends chain; hover on `"alpine"` shows resolved config
    let tpl_hover: Hover = h
        .send_req::<HoverRequest>(HoverParams {
            text_document_position_params: TextDocumentPositionParams {
                text_document: TextDocumentIdentifier {
                    uri: h.catalog_uri.clone(),
                },
                position: pos_of(SAMPLE_CATALOG, "(lean-git)"),
            },
            work_done_progress_params: Default::default(),
        })
        .expect("template hover");
    let HoverContents::Markup(MarkupContent { value: tpl_md, .. }) = tpl_hover.contents else {
        panic!("expected markdown hover");
    };
    assert!(tpl_md.contains("git → lean-git"), "got:\n{tpl_md}");

    let repo_hover: Hover = h
        .send_req::<HoverRequest>(HoverParams {
            text_document_position_params: TextDocumentPositionParams {
                text_document: TextDocumentIdentifier {
                    uri: h.catalog_uri.clone(),
                },
                position: pos_of(SAMPLE_CATALOG, "\"alpine\""),
            },
            work_done_progress_params: Default::default(),
        })
        .expect("repo hover");
    let HoverContents::Markup(MarkupContent { value: repo_md, .. }) = repo_hover.contents else {
        panic!("expected markdown hover");
    };
    assert!(
        repo_md.contains("/opt/mirror-workers/bin/rsync")
            && repo_md.contains("path=\"/srv/mirror/alpine\""),
        "got:\n{repo_md}"
    );

    // 4. Go-to-definition: `(lean-git)` -> `templates.kdl`; `link-to` -> `flutter_infra`; `script` -> worker file
    let def_tpl = h
        .send_req::<GotoDefinition>(GotoDefinitionParams {
            text_document_position_params: TextDocumentPositionParams {
                text_document: TextDocumentIdentifier {
                    uri: h.catalog_uri.clone(),
                },
                position: pos_of(SAMPLE_CATALOG, "(lean-git)"),
            },
            work_done_progress_params: Default::default(),
            partial_result_params: Default::default(),
        })
        .expect("template definition");
    let GotoDefinitionResponse::Scalar(loc) = def_tpl else {
        panic!("expected scalar location");
    };
    assert_eq!(loc.uri, h.templates_uri);

    let def_link = h
        .send_req::<GotoDefinition>(GotoDefinitionParams {
            text_document_position_params: TextDocumentPositionParams {
                text_document: TextDocumentIdentifier {
                    uri: h.catalog_uri.clone(),
                },
                position: pos_of(SAMPLE_CATALOG, "link-to=\"flutter_infra\""),
            },
            work_done_progress_params: Default::default(),
            partial_result_params: Default::default(),
        })
        .expect("link-to definition");
    let GotoDefinitionResponse::Scalar(link_loc) = def_link else {
        panic!("expected scalar location");
    };
    assert_eq!(link_loc.uri, h.catalog_uri);
    assert_eq!(link_loc.range.start.line, 4);

    let def_script = h
        .send_req::<GotoDefinition>(GotoDefinitionParams {
            text_document_position_params: TextDocumentPositionParams {
                text_document: TextDocumentIdentifier {
                    uri: h.catalog_uri.clone(),
                },
                position: pos_of(SAMPLE_CATALOG, "script=\"/opt/mirror-workers/bin/rsync\""),
            },
            work_done_progress_params: Default::default(),
            partial_result_params: Default::default(),
        })
        .expect("worker script definition");
    let GotoDefinitionResponse::Scalar(script_loc) = def_script else {
        panic!("expected scalar location");
    };
    assert_eq!(script_loc.uri, h.worker_rsync_uri);

    // 5. Document symbols
    let syms = h
        .send_req::<DocumentSymbolRequest>(DocumentSymbolParams {
            text_document: TextDocumentIdentifier {
                uri: h.catalog_uri.clone(),
            },
            work_done_progress_params: Default::default(),
            partial_result_params: Default::default(),
        })
        .expect("document symbols");
    let DocumentSymbolResponse::Nested(sym_list) = syms else {
        panic!("expected nested symbols");
    };
    assert_eq!(sym_list.len(), 7);

    // 6. Completions for template annotation `(` and live diagnostic update
    let edited = format!("{SAMPLE_CATALOG}\n(rs");
    h.send_notif::<DidChangeTextDocument>(DidChangeTextDocumentParams {
        text_document: VersionedTextDocumentIdentifier {
            uri: h.catalog_uri.clone(),
            version: 2,
        },
        content_changes: vec![TextDocumentContentChangeEvent {
            range: None,
            range_length: None,
            text: edited.clone(),
        }],
    });
    let err_diags = h.recv_diagnostics(&h.catalog_uri);
    assert!(
        !err_diags.diagnostics.is_empty(),
        "expected syntax error diagnostic for unclosed `(rs`"
    );

    let last_line = (edited.lines().count() - 1) as u32;
    let comp = h
        .send_req::<Completion>(CompletionParams {
            text_document_position: TextDocumentPositionParams {
                text_document: TextDocumentIdentifier {
                    uri: h.catalog_uri.clone(),
                },
                position: Position::new(last_line, 3),
            },
            work_done_progress_params: Default::default(),
            partial_result_params: Default::default(),
            context: None,
        })
        .expect("completions");
    let CompletionResponse::Array(items) = comp else {
        panic!("expected completion array");
    };
    assert!(
        items.iter().any(|i| i.label == "rsync"),
        "expected `rsync` completion from cached templates even during syntax error, got: {:?}",
        items.iter().map(|i| &i.label).collect::<Vec<_>>()
    );

    // 7. Inlay hints on `templates.kdl` itself (`extends="git"` -> `inherits: interval, source`)
    h.send_notif::<DidOpenTextDocument>(DidOpenTextDocumentParams {
        text_document: TextDocumentItem {
            uri: h.templates_uri.clone(),
            language_id: "kdl".to_owned(),
            version: 1,
            text: SAMPLE_TEMPLATES.to_owned(),
        },
    });
    let tpl_diags = h.recv_diagnostics(&h.templates_uri);
    assert!(tpl_diags.diagnostics.is_empty());

    let tpl_hints: Vec<InlayHint> = h
        .send_req::<InlayHintRequest>(InlayHintParams {
            work_done_progress_params: Default::default(),
            text_document: TextDocumentIdentifier {
                uri: h.templates_uri.clone(),
            },
            range: Range::new(Position::new(0, 0), Position::new(50, 0)),
        })
        .unwrap_or_default();
    assert!(
        tpl_hints.iter().any(|hint| matches!(
            &hint.label,
            InlayHintLabel::String(s) if s.contains("inherits: interval, source")
        )),
        "expected inherits hint on lean-git template, got: {tpl_hints:?}"
    );

    // 8. Go-to-definition on `extends="git"` jumps to `template "git"`
    let def_ext = h
        .send_req::<GotoDefinition>(GotoDefinitionParams {
            text_document_position_params: TextDocumentPositionParams {
                text_document: TextDocumentIdentifier {
                    uri: h.templates_uri.clone(),
                },
                position: pos_of(SAMPLE_TEMPLATES, "extends=\"git\""),
            },
            work_done_progress_params: Default::default(),
            partial_result_params: Default::default(),
        })
        .expect("extends definition");
    let GotoDefinitionResponse::Scalar(ext_loc) = def_ext else {
        panic!("expected scalar location");
    };
    assert_eq!(ext_loc.uri, h.templates_uri);
    assert_eq!(ext_loc.range.start.line, 11);

    // 9. Live-editing open `templates.kdl` (removing `ftp-redir`) refreshes open `config.kdl` diagnostics
    // First restore clean catalog text
    h.send_notif::<DidChangeTextDocument>(DidChangeTextDocumentParams {
        text_document: VersionedTextDocumentIdentifier {
            uri: h.catalog_uri.clone(),
            version: 3,
        },
        content_changes: vec![TextDocumentContentChangeEvent {
            range: None,
            range_length: None,
            text: SAMPLE_CATALOG.to_owned(),
        }],
    });
    assert!(h.recv_diagnostics(&h.catalog_uri).diagnostics.is_empty());

    let trimmed_templates =
        SAMPLE_TEMPLATES.replace("template \"ftp-redir\"", "template \"other-redir\"");
    h.send_notif::<DidChangeTextDocument>(DidChangeTextDocumentParams {
        text_document: VersionedTextDocumentIdentifier {
            uri: h.templates_uri.clone(),
            version: 2,
        },
        content_changes: vec![TextDocumentContentChangeEvent {
            range: None,
            range_length: None,
            text: trimmed_templates,
        }],
    });
    let refreshed_diags = h.recv_diagnostics(&h.catalog_uri);
    assert!(
        refreshed_diags
            .diagnostics
            .iter()
            .any(|d| d.message.contains("unknown template") && d.message.contains("ftp-redir")),
        "expected catalog diagnostic after renaming ftp-redir in open templates.kdl, got: {:?}",
        refreshed_diags.diagnostics
    );

    // Discarding the edit must immediately restore the on-disk template.
    h.close(&h.templates_uri);
    assert!(h.recv_diagnostics(&h.catalog_uri).diagnostics.is_empty());

    h.shutdown();
}
