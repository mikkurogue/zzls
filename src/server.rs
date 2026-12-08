use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use tower_lsp_server::jsonrpc::Result;
use tower_lsp_server::ls_types::*;
use tower_lsp_server::ls_types::request::{GotoDeclarationParams, GotoDeclarationResponse};
use tower_lsp_server::{Client, LanguageServer};

use crate::analysis::{Analyzer, Builtin, ZigEnv};
use crate::bridge::{ZigCompiler, ZigFormatter};
use crate::config::Config;
use crate::document::Document;
use crate::features;
use crate::workspace::Workspace;

#[allow(dead_code)]
pub struct Backend {
    client: Client,
    config: Arc<tokio::sync::RwLock<Config>>,
    workspace: Arc<tokio::sync::RwLock<Option<Workspace>>>,
    documents: Arc<tokio::sync::RwLock<HashMap<Uri, Document>>>,
    compiler: Arc<tokio::sync::RwLock<Option<ZigCompiler>>>,
    formatter: Arc<tokio::sync::RwLock<Option<ZigFormatter>>>,
    zig_env: Arc<tokio::sync::RwLock<ZigEnv>>,
    analyzer: Arc<tokio::sync::RwLock<Arc<Analyzer>>>,
    builtins: Arc<tokio::sync::RwLock<Arc<Vec<Builtin>>>>,
    snippet_support: Arc<AtomicBool>,
    /// Diagnostics last published per document (for fix-all code actions).
    last_diagnostics: Arc<tokio::sync::RwLock<HashMap<Uri, Vec<Diagnostic>>>>,
}

impl Backend {
    pub fn new(client: Client) -> Self {
        Self {
            client,
            config: Arc::new(tokio::sync::RwLock::new(Config::default())),
            workspace: Arc::new(tokio::sync::RwLock::new(None)),
            documents: Arc::new(tokio::sync::RwLock::new(HashMap::new())),
            compiler: Arc::new(tokio::sync::RwLock::new(None)),
            formatter: Arc::new(tokio::sync::RwLock::new(None)),
            zig_env: Arc::new(tokio::sync::RwLock::new(ZigEnv::default())),
            analyzer: Arc::new(tokio::sync::RwLock::new(Arc::new(Analyzer::new(None)))),
            builtins: Arc::new(tokio::sync::RwLock::new(Arc::new(Vec::new()))),
            snippet_support: Arc::new(AtomicBool::new(false)),
            last_diagnostics: Arc::new(tokio::sync::RwLock::new(HashMap::new())),
        }
    }

    fn get_file_path(uri: &Uri) -> Option<PathBuf> {
        uri.to_file_path().map(|p| p.into_owned())
    }

    async fn ensure_compiler(&self) -> Option<ZigCompiler> {
        let compiler = self.compiler.read().await;
        if let Some(c) = compiler.as_ref() {
            return Some(c.clone());
        }
        drop(compiler);

        let zig_path = self.config.read().await.zig_path.clone()
            .or_else(|| which::which("zig").ok());

        if let Some(zig) = zig_path {
            let compiler = ZigCompiler::new(zig);
            *self.compiler.write().await = Some(compiler.clone());
            Some(compiler)
        } else {
            self.client
                .log_message(MessageType::WARNING, "zig not found in PATH")
                .await;
            None
        }
    }
}

impl LanguageServer for Backend {
    async fn initialize(&self, params: InitializeParams) -> Result<InitializeResult> {
        tracing::info!("Initializing ZZLS");

        #[allow(deprecated)]
        let workspace_root = params.root_uri.as_ref()
            .and_then(|uri| Self::get_file_path(uri));

        if let Some(ref root) = workspace_root {
            tracing::info!("Workspace root: {}", root.display());
            *self.workspace.write().await = Some(Workspace::new(root.clone()));
        }

        if let Some(opts) = params.initialization_options.clone() {
            self.apply_settings(opts, false).await;
        }

        self.ensure_compiler().await;

        let snippets = params
            .capabilities
            .text_document
            .as_ref()
            .and_then(|t| t.completion.as_ref())
            .and_then(|c| c.completion_item.as_ref())
            .and_then(|i| i.snippet_support)
            .unwrap_or(false);
        self.snippet_support.store(snippets, Ordering::Relaxed);

        self.detect_zig().await;

        let capabilities = ServerCapabilities {
            text_document_sync: Some(TextDocumentSyncCapability::Options(
                TextDocumentSyncOptions {
                    open_close: Some(true),
                    change: Some(TextDocumentSyncKind::FULL),
                    save: Some(TextDocumentSyncSaveOptions::SaveOptions(SaveOptions {
                        include_text: Some(true),
                    })),
                    ..Default::default()
                },
            )),
            hover_provider: Some(HoverProviderCapability::Simple(true)),
            completion_provider: Some(CompletionOptions {
                trigger_characters: Some(vec![".".to_string(), "@".to_string(), "\"".to_string(), "/".to_string()]),
                ..Default::default()
            }),
            definition_provider: Some(OneOf::Left(true)),
            declaration_provider: Some(DeclarationCapability::Simple(true)),
            document_symbol_provider: Some(OneOf::Left(true)),
            references_provider: Some(OneOf::Left(true)),
            rename_provider: Some(OneOf::Left(true)),
            code_action_provider: Some(CodeActionProviderCapability::Options(CodeActionOptions {
                code_action_kinds: Some(vec![
                    CodeActionKind::QUICKFIX,
                    CodeActionKind::REFACTOR_REWRITE,
                    CodeActionKind::SOURCE_ORGANIZE_IMPORTS,
                    CodeActionKind::SOURCE_FIX_ALL,
                    features::FIX_ALL_KIND,
                ]),
                ..Default::default()
            })),
            execute_command_provider: Some(ExecuteCommandOptions {
                commands: vec![],
                ..Default::default()
            }),
            ..Default::default()
        };

        let server_info = ServerInfo {
            name: "zzls".to_string(),
            version: Some(env!("CARGO_PKG_VERSION").to_string()),
        };

        Ok(InitializeResult {
            capabilities,
            server_info: Some(server_info),
            offset_encoding: None,
        })
    }

    async fn initialized(&self, _: InitializedParams) {
        tracing::info!("ZZLS initialized");

        self.client
            .log_message(MessageType::INFO, "ZZLS initialized successfully")
            .await;

        let env = self.zig_env.read().await.clone();
        if env.zig_exe.is_none() {
            self.client
                .show_message(MessageType::WARNING, "zzls: zig not found in PATH; set `zig_path`")
                .await;
        } else if let Some(warning) = env.version_warning() {
            self.client.show_message(MessageType::WARNING, warning).await;
        }

        self.client
            .register_capability(vec![Registration {
                id: "config-change".to_string(),
                method: "workspace/didChangeConfiguration".to_string(),
                register_options: Some(
                    serde_json::json!({ "section": "zzls" }),
                ),
            }])
            .await
            .ok();

        self.pull_configuration().await;
    }

    async fn did_change_configuration(&self, params: DidChangeConfigurationParams) {
        // Clients either push the settings or send `null` and expect a pull.
        if params.settings.is_null() || params.settings.as_object().is_some_and(|o| o.is_empty()) {
            self.pull_configuration().await;
        } else {
            self.apply_settings(params.settings, true).await;
        }
    }

    async fn shutdown(&self) -> Result<()> {
        tracing::info!("ZZLS shutting down");
        Ok(())
    }

    async fn did_open(&self, params: DidOpenTextDocumentParams) {
        let uri = params.text_document.uri.clone();
        let text = params.text_document.text;

        tracing::debug!("Document opened: {}", uri.as_str());

        let document = Document::new(
            uri.clone(),
            text,
            params.text_document.version,
        );

        self.documents.write().await.insert(uri.clone(), document);
        self.publish_diagnostics(&uri).await;
    }

    async fn did_change(&self, params: DidChangeTextDocumentParams) {
        let uri = params.text_document.uri.clone();

        tracing::debug!("Document changed: {}", uri.as_str());

        let version = params.text_document.version;
        if let Some(doc) = self.documents.write().await.get_mut(&uri) {
            for change in params.content_changes {
                doc.update(&change.text, version);
            }
        }

        let config = self.config.read().await.clone();
        if !config.diagnostics_on_change {
            return;
        }
        // Debounce: only check if no newer edit arrived in the meantime.
        // While typing, only the fast syntax check runs (semantic analysis
        // needs the file on disk and runs on save).
        let documents = self.documents.clone();
        let compiler = self.compiler.read().await.clone();
        let client = self.client.clone();
        let last = self.last_diagnostics.clone();
        let has_backing_int = self.has_backing_int().await;
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(config.diagnostics_debounce_ms)).await;
            let text = match documents.read().await.get(&uri) {
                Some(d) if d.version() == version => d.get_text(),
                _ => return,
            };
            if let (Some(c), Some(path)) = (compiler, Self::get_file_path(&uri)) {
                let diags = c.check_syntax(&text, &path).await.unwrap_or_default();
                // drop results for a document that changed while checking
                if documents.read().await.get(&uri).map(|d| d.version()) != Some(version) {
                    return;
                }
                let mut diags: Vec<Diagnostic> = diags.into_iter().map(crate::diagnostics::zig_to_lsp_diagnostic).collect();
                if let Some(doc) = documents.read().await.get(&uri) {
                    diags.extend(features::deprecation_diagnostics(doc, has_backing_int));
                }
                last.write().await.insert(uri.clone(), diags.clone());
                client.publish_diagnostics(uri, diags, Some(version)).await;
            }
        });
    }

    async fn did_save(&self, params: DidSaveTextDocumentParams) {
        let uri = params.text_document.uri.clone();

        tracing::info!("Document saved: {}", uri.as_str());

        if self.config.read().await.diagnostics_on_save {
            self.publish_diagnostics(&uri).await;
        }

        if self.config.read().await.format_on_save {
            self.format_document(&uri).await.ok();
        }
    }

    async fn did_close(&self, params: DidCloseTextDocumentParams) {
        let uri = params.text_document.uri.clone();

        tracing::debug!("Document closed: {}", uri.as_str());

        self.documents.write().await.remove(&uri);
        self.last_diagnostics.write().await.remove(&uri);

        self.client
            .publish_diagnostics(uri, vec![], None)
            .await;
    }

    async fn formatting(&self, params: DocumentFormattingParams) -> Result<Option<Vec<TextEdit>>> {
        let uri = params.text_document.uri;

        tracing::info!("Formatting requested for: {}", uri.as_str());

        let document = self.documents.read().await;
        let doc = document.get(&uri).ok_or_else(|| {
            tower_lsp_server::jsonrpc::Error::invalid_params("Document not found")
        })?;

        let source = doc.get_text();

        let zig_path = self.config.read().await.zig_path.clone()
            .or_else(|| which::which("zig").ok())
            .ok_or_else(|| tower_lsp_server::jsonrpc::Error::internal_error())?;

        let formatter = ZigFormatter::new(zig_path);

        match formatter.format_source(&source).await {
            Ok(formatted) => {
                if formatted == source {
                    Ok(None)
                } else {
                    let line_count = source.lines().count();
                    let last_line = source.lines().last().map(|l| l.len()).unwrap_or(0);

                    Ok(Some(vec![TextEdit {
                        range: Range {
                            start: Position::new(0, 0),
                            end: Position::new(line_count as u32, last_line as u32),
                        },
                        new_text: formatted,
                    }]))
                }
            }
            Err(e) => {
                tracing::error!("Formatting failed: {}", e);
                Err(tower_lsp_server::jsonrpc::Error::internal_error())
            }
        }
    }

    async fn range_formatting(&self, params: DocumentRangeFormattingParams) -> Result<Option<Vec<TextEdit>>> {
        let uri = params.text_document.uri;

        tracing::info!("Range formatting requested for: {}", uri.as_str());

        let document = self.documents.read().await;
        let doc = document.get(&uri).ok_or_else(|| {
            tower_lsp_server::jsonrpc::Error::invalid_params("Document not found")
        })?;

        let source = doc.get_text();

        let zig_path = self.config.read().await.zig_path.clone()
            .or_else(|| which::which("zig").ok())
            .ok_or_else(|| tower_lsp_server::jsonrpc::Error::internal_error())?;

        let formatter = ZigFormatter::new(zig_path);

        match formatter.format_source(&source).await {
            Ok(formatted) => {
                let line_count = source.lines().count();
                let last_line = source.lines().last().map(|l| l.len()).unwrap_or(0);

                Ok(Some(vec![TextEdit {
                    range: Range {
                        start: Position::new(0, 0),
                        end: Position::new(line_count as u32, last_line as u32),
                    },
                    new_text: formatted,
                }]))
            }
            Err(e) => {
                tracing::error!("Range formatting failed: {}", e);
                Err(tower_lsp_server::jsonrpc::Error::internal_error())
            }
        }
    }

    async fn hover(&self, params: HoverParams) -> Result<Option<Hover>> {
        let uri = &params.text_document_position_params.text_document.uri;
        let position = params.text_document_position_params.position;

        tracing::debug!("Hover requested at {}:{}", uri.as_str(), position.line);

        let analyzer = self.analyzer.read().await.clone();
        let builtins = self.builtins.read().await.clone();
        let document = self.documents.read().await;
        let Some(doc) = document.get(uri) else { return Ok(None) };
        Ok(features::hover(features::NavContext { document: doc, position, analyzer: &analyzer, builtins: &builtins }))
    }

    async fn completion(&self, params: CompletionParams) -> Result<Option<CompletionResponse>> {
        let uri = &params.text_document_position.text_document.uri;
        let position = params.text_document_position.position;

        tracing::debug!("Completion requested at {}:{}", uri.as_str(), position.line);

        let document = self.documents.read().await;
        let doc = match document.get(uri) {
            Some(d) => d,
            None => return Ok(Some(CompletionResponse::Array(vec![]))),
        };

        let workspace_root = self.workspace.read().await.as_ref().map(|w| w.root().to_path_buf());

        let analyzer = self.analyzer.read().await.clone();
        let builtins = self.builtins.read().await.clone();

        let ctx = features::CompletionContext {
            document: doc,
            position,
            workspace_root: workspace_root.as_deref(),
            analyzer: &analyzer,
            builtins: &builtins,
            snippets: self.snippet_support.load(Ordering::Relaxed),
        };

        let items = features::provide_completions(ctx);

        Ok(Some(CompletionResponse::Array(items)))
    }

    async fn goto_definition(&self, params: GotoDefinitionParams) -> Result<Option<GotoDefinitionResponse>> {
        let uri = &params.text_document_position_params.text_document.uri;
        let position = params.text_document_position_params.position;

        tracing::debug!("Goto definition requested at {}:{}", uri.as_str(), position.line);

        let analyzer = self.analyzer.read().await.clone();
        let builtins = self.builtins.read().await.clone();
        let document = self.documents.read().await;
        let Some(doc) = document.get(uri) else { return Ok(None) };
        let loc = features::definition(features::NavContext { document: doc, position, analyzer: &analyzer, builtins: &builtins });
        Ok(loc.map(GotoDefinitionResponse::Scalar))
    }

    async fn goto_declaration(&self, params: GotoDeclarationParams) -> Result<Option<GotoDeclarationResponse>> {
        let uri = &params.text_document_position_params.text_document.uri;
        let position = params.text_document_position_params.position;

        tracing::debug!("Goto declaration requested at {}:{}", uri.as_str(), position.line);

        let analyzer = self.analyzer.read().await.clone();
        let builtins = self.builtins.read().await.clone();
        let document = self.documents.read().await;
        let Some(doc) = document.get(uri) else { return Ok(None) };
        let loc = features::declaration(features::NavContext { document: doc, position, analyzer: &analyzer, builtins: &builtins });
        Ok(loc.map(GotoDeclarationResponse::Scalar))
    }

    async fn document_symbol(&self, params: DocumentSymbolParams) -> Result<Option<DocumentSymbolResponse>> {
        let uri = params.text_document.uri;

        tracing::debug!("Document symbols requested for: {}", uri.as_str());

        let document = self.documents.read().await;
        let doc = document.get(&uri).ok_or_else(|| {
            tower_lsp_server::jsonrpc::Error::invalid_params("Document not found")
        })?;

        let symbols = doc.extract_symbols();
        Ok(Some(DocumentSymbolResponse::Nested(symbols)))
    }

    async fn symbol(&self, params: WorkspaceSymbolParams) -> Result<Option<WorkspaceSymbolResponse>> {
        tracing::debug!("Workspace symbols requested for: {}", params.query);

        Ok(None)
    }

    async fn references(&self, params: ReferenceParams) -> Result<Option<Vec<Location>>> {
        let uri = &params.text_document_position.text_document.uri;
        let position = params.text_document_position.position;

        tracing::debug!("References requested at {}:{}", uri.as_str(), position.line);

        Ok(None)
    }

    async fn rename(&self, params: RenameParams) -> Result<Option<WorkspaceEdit>> {
        let uri = &params.text_document_position.text_document.uri;
        let position = params.text_document_position.position;
        let new_name = &params.new_name;

        tracing::debug!("Rename requested at {}:{} to '{}'", uri.as_str(), position.line, new_name);

        Ok(None)
    }

    async fn code_action(&self, params: CodeActionParams) -> Result<Option<CodeActionResponse>> {
        let uri = &params.text_document.uri;

        tracing::debug!("Code action requested for: {}", uri.as_str());

        let analyzer = self.analyzer.read().await.clone();
        let has_backing_int = self.has_backing_int().await;
        let all = self.last_diagnostics.read().await.get(uri).cloned().unwrap_or_default();
        let document = self.documents.read().await;
        let Some(doc) = document.get(uri) else { return Ok(None) };
        let actions = features::code_actions(features::ActionContext {
            document: doc,
            range: params.range,
            diagnostics: &params.context.diagnostics,
            all_diagnostics: &all,
            only: params.context.only.as_deref(),
            analyzer: &analyzer,
            has_backing_int,
        });
        Ok((!actions.is_empty()).then_some(actions))
    }

    async fn execute_command(&self, params: ExecuteCommandParams) -> Result<Option<LSPAny>> {
        tracing::debug!("Execute command: {}", params.command);

        Ok(None)
    }
}

impl Backend {
    async fn publish_diagnostics(&self, uri: &Uri) {
        // Copy what we need and release the locks: the compiler can take a
        // while and edits must not block on it.
        let (source, version) = match self.documents.read().await.get(uri) {
            Some(d) => (d.get_text(), d.version()),
            None => return,
        };
        let path = match Self::get_file_path(uri) {
            Some(p) => p,
            None => return,
        };

        let compiler = self.compiler.read().await.clone();
        let diagnostics = if let Some(ref c) = compiler {
            match c.check_source(&source, &path).await {
                Ok(d) => d,
                Err(e) => {
                    tracing::error!("Failed to run compiler: {}", e);
                    vec![]
                }
            }
        } else {
            vec![]
        };

        let mut lsp_diagnostics: Vec<Diagnostic> = diagnostics
            .into_iter()
            .map(|d| crate::diagnostics::zig_to_lsp_diagnostic(d))
            .collect();
        let has_backing_int = self.has_backing_int().await;
        if let Some(doc) = self.documents.read().await.get(uri) {
            lsp_diagnostics.extend(features::deprecation_diagnostics(doc, has_backing_int));
        }
        self.last_diagnostics.write().await.insert(uri.clone(), lsp_diagnostics.clone());

        self.client
            .publish_diagnostics(uri.clone(), lsp_diagnostics, Some(version))
            .await;
    }

    async fn has_backing_int(&self) -> bool {
        self.builtins.read().await.iter().any(|b| b.name == "@backingInt")
    }

    /// Detect the Zig installation: std location, version, builtins.
    async fn detect_zig(&self) {
        let zig_path = self.config.read().await.zig_path.clone()
            .or_else(|| which::which("zig").ok());
        let Some(zig) = zig_path else {
            *self.zig_env.write().await = ZigEnv::default();
            return;
        };
        let env = tokio::task::spawn_blocking(move || ZigEnv::detect(&zig))
            .await
            .unwrap_or_default();
        tracing::info!(
            "Zig {} (std: {})",
            env.version.as_deref().unwrap_or("unknown"),
            env.std_dir.as_ref().map(|p| p.display().to_string()).unwrap_or_else(|| "not found".into())
        );
        let (lib_dir, std_dir) = (env.lib_dir.clone(), env.std_dir.clone());
        let builtins = tokio::task::spawn_blocking(move || {
            crate::analysis::builtins::load(lib_dir.as_deref(), std_dir.as_deref())
        })
        .await
        .unwrap_or_default();
        *self.analyzer.write().await = Arc::new(Analyzer::new(env.std_dir.clone()));
        *self.builtins.write().await = Arc::new(builtins);
        *self.zig_env.write().await = env;
    }

    /// Ask the client for the `zzls` settings section (`workspace/configuration`).
    async fn pull_configuration(&self) {
        let items = vec![ConfigurationItem { scope_uri: None, section: Some("zzls".to_string()) }];
        match self.client.configuration(items).await {
            Ok(values) => {
                if let Some(v) = values.into_iter().next().filter(|v| v.is_object()) {
                    self.apply_settings(v, true).await;
                }
            }
            Err(e) => tracing::debug!("workspace/configuration not available: {e}"),
        }
    }

    /// Apply settings from the client. Accepts either `{ "zzls": {...} }` or
    /// the section itself; unspecified keys take their defaults.
    async fn apply_settings(&self, value: serde_json::Value, redetect: bool) {
        let section = value.get("zzls").cloned().unwrap_or(value);
        let new: Config = match serde_json::from_value(section) {
            Ok(c) => c,
            Err(e) => {
                self.client
                    .show_message(MessageType::ERROR, format!("zzls: invalid settings: {e}"))
                    .await;
                return;
            }
        };
        let zig_changed = {
            let mut cfg = self.config.write().await;
            let changed = cfg.zig_path != new.zig_path;
            *cfg = new;
            changed
        };
        tracing::info!("Settings updated: {:?}", *self.config.read().await);
        if zig_changed {
            *self.compiler.write().await = None;
            *self.formatter.write().await = None;
            if redetect {
                self.ensure_compiler().await;
                self.detect_zig().await;
                if let Some(w) = self.zig_env.read().await.version_warning() {
                    self.client.show_message(MessageType::WARNING, w).await;
                }
            }
        }
    }

    async fn format_document(&self, uri: &Uri) -> Result<()> {
        let source = match self.documents.read().await.get(uri) {
            Some(d) => d.get_text(),
            None => return Ok(()),
        };

        let zig_path = self.config.read().await.zig_path.clone()
            .or_else(|| which::which("zig").ok())
            .ok_or_else(|| tower_lsp_server::jsonrpc::Error::internal_error())?;

        let formatter = ZigFormatter::new(zig_path);

        match formatter.format_source(&source).await {
            Ok(formatted) if formatted != source => {
                let line_count = source.lines().count();
                let last_line = source.lines().last().map(|l| l.len()).unwrap_or(0);

                let edits = vec![TextEdit {
                    range: Range {
                        start: Position::new(0, 0),
                        end: Position::new(line_count as u32, last_line as u32),
                    },
                    new_text: formatted,
                }];

                let workspace_edit = WorkspaceEdit {
                    changes: Some(HashMap::from([(uri.clone(), edits)])),
                    ..Default::default()
                };

                self.client
                    .apply_edit(workspace_edit)
                    .await?;
            }
            _ => {}
        }

        Ok(())
    }
}
