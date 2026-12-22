use std::env;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use dashmap::DashMap;
use ropey::Rope;
use serde_json::Value;
use tower_lsp::jsonrpc::Result;
use tower_lsp::lsp_types::*;
use tower_lsp::{Client, LanguageServer};

use crate::ini;
use crate::styles;
use crate::utils;
use crate::vale;
use crate::yml;

#[derive(Debug, Clone)]
struct TextDocumentItem {
    uri: Url,
    text: String,
}

#[derive(Debug)]
pub struct Backend {
    pub client: Client,
    pub document_map: DashMap<String, Rope>,
    pub param_map: DashMap<String, Value>,
    pub cli: vale::ValeManager,
    /// The newest version we've seen of each open document, so that a
    /// debounced lint can tell whether it's already been superseded.
    pub versions: Arc<DashMap<String, i32>>,
    /// The files we've placed a Vale error on -- a `.vale.ini` or a rule --
    /// so the next clean lint can clear it.
    pub config_errors: Arc<DashMap<String, ()>>,
}

#[tower_lsp::async_trait]
impl LanguageServer for Backend {
    async fn initialize(&self, params: InitializeParams) -> Result<InitializeResult> {
        self.set_roots(Backend::workspace_roots(&params));
        self.init(params.initialization_options).await;
        Ok(InitializeResult {
            server_info: None,
            offset_encoding: None,
            capabilities: ServerCapabilities {
                text_document_sync: Some(TextDocumentSyncCapability::Options(
                    TextDocumentSyncOptions {
                        open_close: Some(true),
                        change: Some(TextDocumentSyncKind::FULL),
                        save: Some(TextDocumentSyncSaveOptions::SaveOptions(SaveOptions {
                            include_text: Some(true),
                        })),
                        will_save: None,
                        will_save_wait_until: None,
                    },
                )),
                document_link_provider: Some(DocumentLinkOptions {
                    resolve_provider: Some(false),
                    work_done_progress_options: Default::default(),
                }),
                hover_provider: Some(HoverProviderCapability::Simple(true)),
                execute_command_provider: Some(ExecuteCommandOptions {
                    commands: vec![
                        "cli.sync".to_string(),
                        "cli.compile".to_string(),
                        "cli.install".to_string(),
                        "vocab.add".to_string(),
                        "vocab.reject".to_string(),
                        "doc.metrics".to_string(),
                    ],
                    work_done_progress_options: Default::default(),
                }),
                completion_provider: Some(CompletionOptions {
                    resolve_provider: Some(false),
                    trigger_characters: None,
                    work_done_progress_options: Default::default(),
                    all_commit_characters: None,
                    completion_item: None,
                }),
                code_action_provider: Some(CodeActionProviderCapability::Options(
                    CodeActionOptions {
                        code_action_kinds: Some(vec![CodeActionKind::QUICKFIX]),
                        work_done_progress_options: WorkDoneProgressOptions {
                            work_done_progress: None,
                        },
                        resolve_provider: None,
                    },
                )),
                code_lens_provider: Some(CodeLensOptions {
                    // Our lenses always carry their command, so there's
                    // nothing for `codeLens/resolve` to fill in.
                    resolve_provider: Some(false),
                }),
                workspace: Some(WorkspaceServerCapabilities {
                    workspace_folders: Some(WorkspaceFoldersServerCapabilities {
                        supported: Some(true),
                        change_notifications: Some(OneOf::Left(true)),
                    }),
                    file_operations: None,
                }),
                ..ServerCapabilities::default()
            },
        })
    }

    async fn initialized(&self, _: InitializedParams) {
        if self.should_sync() {
            self.do_sync().await;
        }
        self.client
            .log_message(MessageType::INFO, "initialized!")
            .await;
    }

    async fn shutdown(&self) -> Result<()> {
        Ok(())
    }

    async fn did_open(&self, params: DidOpenTextDocumentParams) {
        self.on_change(TextDocumentItem {
            uri: params.text_document.uri,
            text: params.text_document.text,
        })
        .await
    }

    async fn did_change(&self, mut params: DidChangeTextDocumentParams) {
        let uri = params.text_document.uri;
        let text = std::mem::take(&mut params.content_changes[0].text);

        self.update(TextDocumentItem {
            uri: uri.clone(),
            text: text.clone(),
        });

        self.schedule_lint(uri, text, params.text_document.version);
    }

    async fn did_save(&self, params: DidSaveTextDocumentParams) {
        if params.text.is_some() {
            self.on_change(TextDocumentItem {
                uri: params.text_document.uri,
                text: params.text.unwrap(),
            })
            .await
        }
    }

    async fn did_close(&self, params: DidCloseTextDocumentParams) {
        self.document_map.remove(params.text_document.uri.as_str());
    }

    async fn execute_command(&self, params: ExecuteCommandParams) -> Result<Option<Value>> {
        match params.command.as_str() {
            "cli.sync" => self.do_sync().await,
            "cli.compile" => self.do_compile(params.arguments).await,
            "cli.install" => self.do_install().await,
            "vocab.add" => self.do_add_to_vocab(params.arguments, true).await,
            "vocab.reject" => self.do_add_to_vocab(params.arguments, false).await,
            "doc.metrics" => self.do_metrics(params.arguments).await,
            _ => {}
        };
        Ok(None)
    }

    async fn document_link(&self, params: DocumentLinkParams) -> Result<Option<Vec<DocumentLink>>> {
        let uri = params.text_document.uri;
        let ext = self.get_ext(uri.clone());

        let text = self.document_map.get(uri.as_str());

        if ext == "yml" && text.is_some() {
            let rule = yml::Rule::new(uri.to_file_path().unwrap().to_str().unwrap());
            if rule.is_ok() {
                let link = rule.unwrap().source();
                let text = text.unwrap();

                let target = Url::parse(link.as_str());
                if target.is_err() {
                    self.client
                        .show_message(MessageType::ERROR, "link has Invalid URL")
                        .await;
                    return Ok(None);
                }

                let mut links = Vec::new();
                for (i, line) in text.lines().enumerate() {
                    let candidate = line.as_str();
                    if candidate.is_none() {
                        continue;
                    }
                    let lt = candidate.unwrap();
                    let sp = lt.find(link.as_str());
                    if sp.is_some() {
                        let start = Position::new(i as u32, sp.unwrap() as u32);
                        let end = Position::new(i as u32, link.len() as u32 + sp.unwrap() as u32);
                        links.push(DocumentLink {
                            range: Range::new(start, end),
                            target: Some(target.unwrap()),
                            tooltip: None,
                            data: None,
                        });

                        break;
                    }
                }

                return Ok(Some(links));
            }
        }

        Ok(None)
    }

    async fn hover(&self, params: HoverParams) -> Result<Option<Hover>> {
        let uri = params.text_document_position_params.text_document.uri;

        let ext = self.get_ext(uri.clone());
        if ext.is_empty() || self.document_map.get(uri.as_str()).is_none() {
            return Ok(None);
        }
        let pos = params.text_document_position_params.position;

        let rope = self.document_map.get(uri.as_str()).unwrap();
        let span = utils::position_to_range(pos, &rope);

        if span.is_none() {
            return Ok(None);
        }
        let range = span.unwrap();

        let token = utils::range_to_token(range, &rope);
        if ext == "ini" && ini::key_to_info(&token).is_some() {
            return Ok(Some(Hover {
                contents: HoverContents::Markup(MarkupContent {
                    kind: MarkupKind::Markdown,
                    value: ini::key_to_info(&token).unwrap().to_string(),
                }),
                range: Some(range),
            }));
        } else if ext == "yml" && uri.to_file_path().is_ok() {
            let rule = yml::Rule::new(uri.to_file_path().unwrap().to_str().unwrap());
            if rule.is_ok() {
                let info = rule.unwrap();
                let desc = info.token_info(&token);
                if desc.is_some() {
                    return Ok(Some(Hover {
                        contents: HoverContents::Markup(MarkupContent {
                            kind: MarkupKind::Markdown,
                            value: desc.unwrap().to_string(),
                        }),
                        range: Some(range),
                    }));
                }
            }
        }

        Ok(None)
    }

    async fn did_change_configuration(&self, params: DidChangeConfigurationParams) {
        self.parse_params(Backend::settings_object(params.settings));
        self.client
            .log_message(MessageType::INFO, "configuration changed!")
            .await;
    }

    async fn did_change_workspace_folders(&self, params: DidChangeWorkspaceFoldersParams) {
        let mut roots = self.roots();

        for folder in params.event.removed {
            if let Ok(path) = folder.uri.to_file_path() {
                roots.retain(|root| Path::new(root) != path);
            }
        }

        for folder in params.event.added {
            if let Ok(path) = folder.uri.to_file_path() {
                let path = path.to_string_lossy().to_string();
                if !roots.contains(&path) {
                    roots.push(path);
                }
            }
        }

        self.set_roots(roots);
        self.client
            .log_message(MessageType::INFO, "workspace folders changed!")
            .await;
    }

    async fn completion(&self, params: CompletionParams) -> Result<Option<CompletionResponse>> {
        let uri = params.text_document_position.text_document.uri;

        let ext = self.get_ext(uri.clone());
        if ext.is_empty() || self.document_map.get(uri.as_str()).is_none() {
            return Ok(None);
        }

        let position = params.text_document_position.position;
        let rope = self.document_map.get(uri.as_str()).unwrap();

        let Some(context) = rope.get_line(position.line as usize) else {
            return Ok(None);
        };
        let line = context.as_str().to_owned().unwrap_or("");

        let config = self.vale().config(self.config_path(), self.root_for(&uri));
        if config.is_err() {
            return Ok(None);
        }

        let styles = config.unwrap().styles_paths();
        match ext.as_str() {
            "ini" => match ini::complete(line, styles).await {
                Ok(computed) => {
                    return Ok(Some(CompletionResponse::Array(computed)));
                }
                Err(err) => {
                    self.client
                        .log_message(MessageType::ERROR, format!("Error: {}", err))
                        .await;
                }
            },
            "yml" => {
                let rule = yml::Rule::new(uri.to_file_path().unwrap().to_str().unwrap());
                if rule.is_ok() {
                    match rule.unwrap().complete(line) {
                        Ok(computed) => {
                            return Ok(Some(CompletionResponse::Array(computed)));
                        }
                        Err(err) => {
                            self.client
                                .log_message(MessageType::ERROR, format!("Error: {}", err))
                                .await;
                        }
                    }
                }
            }
            _ => {}
        }

        Ok(None)
    }

    async fn code_lens(&self, params: CodeLensParams) -> Result<Option<Vec<CodeLens>>> {
        if !self.should_show_metrics() {
            return Ok(None);
        }

        let uri = params.text_document.uri;

        // Config and rule files aren't prose; counting their words is noise.
        let ext = self.get_ext(uri.clone());
        if ext == "ini" || ext == "yml" {
            return Ok(None);
        }

        let fp = match uri.to_file_path() {
            Ok(fp) => fp,
            Err(_) => return Ok(None),
        };

        // Vale exits non-zero for formats it can't parse, which just means
        // there's nothing to report here.
        let metrics = match self.vale().metrics(fp, self.config_path()) {
            Ok(metrics) => metrics,
            Err(_) => return Ok(None),
        };

        let title = utils::metrics_summary(&metrics);
        if title.is_empty() {
            return Ok(None);
        }

        Ok(Some(vec![CodeLens {
            range: Range::new(Position::new(0, 0), Position::new(0, 0)),
            command: Some(Command {
                title,
                command: "doc.metrics".to_string(),
                arguments: Some(vec![serde_json::json!({ "uri": uri.to_string() })]),
            }),
            data: None,
        }]))
    }

    async fn code_action(&self, params: CodeActionParams) -> Result<Option<CodeActionResponse>> {
        let mut actions = vec![];

        // A position usually carries more than one alert, and only some of
        // them are fixable -- so looking at the first one alone hid whatever
        // the others had to offer.
        for diagnostic in params.context.diagnostics.iter() {
            actions.append(&mut self.actions_for(&params, diagnostic).await);
        }

        if actions.is_empty() {
            return Ok(None);
        }

        Ok(Some(actions))
    }
}

impl Backend {
    async fn on_change(&self, params: TextDocumentItem) {
        let uri = params.uri.clone();
        self.update(params);
        self.lint(&uri).await;
    }

    /// `schedule_lint` lints an edited buffer once the typing settles.
    ///
    /// Waiting for a save means diagnostics lag behind the buffer, which
    /// breaks editor workflows that gate on a clean document. Linting every
    /// keystroke would spawn a Vale process per character, so a later edit
    /// cancels the one in flight.
    fn schedule_lint(&self, uri: Url, text: String, version: i32) {
        if !self.should_lint_on_change() {
            return;
        }

        let fp = match uri.to_file_path() {
            Ok(fp) => fp,
            Err(_) => return,
        };

        self.versions.insert(uri.to_string(), version);

        let versions = self.versions.clone();
        let config_errors = self.config_errors.clone();
        let client = self.client.clone();
        let cli = self.vale();
        let config_path = self.config_path();
        let filter = self.config_filter();
        let delay = self.debounce();

        tokio::spawn(async move {
            tokio::time::sleep(delay).await;
            let rope = Rope::from_str(&text);

            // A newer edit arrived while we waited; it owns the next lint.
            if versions.get(uri.as_str()).map(|v| *v) != Some(version) {
                return;
            }

            let linted =
                tokio::task::spawn_blocking(move || cli.run_buffer(text, fp, config_path, filter))
                    .await;

            let result = match linted {
                Ok(result) => result,
                Err(_) => return,
            };

            match result {
                Ok(result) => {
                    let diagnostics = result
                        .values()
                        .flatten()
                        .map(|alert| utils::alert_to_diagnostic(alert, &rope))
                        .collect();

                    Self::clear_errors(&client, &config_errors).await;

                    // Still current? The lint itself takes time, too.
                    if versions.get(uri.as_str()).map(|v| *v) == Some(version) {
                        client
                            .publish_diagnostics(uri, diagnostics, Some(version))
                            .await;
                    }
                }
                Err(e) => {
                    client
                        .log_message(MessageType::ERROR, format!("Parsing error: {:?}", e))
                        .await;
                    // No popup while typing: the error waits where it was
                    // placed, and a save still announces it.
                    if let Some(parsed) = vale::ValeError::parse(&e.to_string()) {
                        Self::place_error(&client, &config_errors, &parsed).await;
                    }
                }
            }
        });
    }

    /// `lint` runs Vale over `uri` and publishes what it reports.
    ///
    /// Vale reads the file from disk; the text we hold is only for placing
    /// what it reports.
    async fn lint(&self, uri: &Url) {
        let fp = uri.to_file_path();

        let vale = self.vale();
        let has_cli = vale.is_installed();
        let rope = self.text_of(uri).unwrap_or_default();

        if has_cli && fp.is_ok() {
            match vale.run(fp.unwrap(), self.config_path(), self.config_filter()) {
                Ok(result) => {
                    let mut diagnostics = Vec::new();
                    for (_, v) in result.iter() {
                        for alert in v {
                            diagnostics.push(utils::alert_to_diagnostic(alert, &rope));
                        }
                    }
                    Self::clear_errors(&self.client, &self.config_errors).await;
                    self.client
                        .publish_diagnostics(uri.clone(), diagnostics, None)
                        .await;
                }
                Err(err) => {
                    self.client
                        .log_message(MessageType::ERROR, format!("Parsing error: {:?}", err))
                        .await;
                    match vale::ValeError::parse(&err.to_string()) {
                        Some(parsed) => {
                            Self::place_error(&self.client, &self.config_errors, &parsed).await;
                            self.client.show_message(MessageType::ERROR, parsed).await;
                        }
                        None => {
                            self.client.show_message(MessageType::ERROR, err).await;
                        }
                    };
                }
            }
        } else if !has_cli {
            // Say which binary is missing: a configured path that doesn't
            // exist is a typo to fix, not a missing install.
            let message = match vale.custom_exe {
                Some(exe) => format!("Configured Vale binary not found: {}", exe.display()),
                None => "Vale CLI not installed!".to_string(),
            };
            self.client.log_message(MessageType::WARNING, message).await;
        } else {
            self.client
                .log_message(MessageType::INFO, "No file path found. Is the file saved?")
                .await;
        }
    }

    /// `install_or_update` downloads Vale off the async runtime.
    ///
    /// It reaches the network through a blocking client, which builds and
    /// drops a runtime of its own -- doing that inside an async context
    /// panics and takes the whole server down with it.
    async fn install_or_update(&self) -> std::result::Result<String, crate::error::Error> {
        let cli = self.vale();
        match tokio::task::spawn_blocking(move || cli.install_or_update()).await {
            Ok(result) => result,
            Err(e) => Err(crate::error::Error::from(e.to_string())),
        }
    }

    async fn init(&self, params: Option<Value>) {
        self.parse_params(params);
        if self.should_install() {
            match self.install_or_update().await {
                Ok(status) => {
                    self.client.log_message(MessageType::INFO, status).await;
                }
                Err(err) => {
                    self.client
                        .show_message(MessageType::INFO, err.to_string())
                        .await;
                    self.client
                        .log_message(MessageType::ERROR, err.to_string())
                        .await;
                }
            }
        }
    }

    /// `place_error` publishes an error Vale placed in a file as a
    /// diagnostic there, and remembers the file so a clean lint can clear it.
    async fn place_error(client: &Client, placed: &DashMap<String, ()>, err: &vale::ValeError) {
        if let Some((uri, diagnostic)) = utils::error_to_diagnostic(err) {
            placed.insert(uri.to_string(), ());
            client
                .publish_diagnostics(uri, vec![diagnostic], None)
                .await;
        }
    }

    /// `clear_errors` removes what `place_error` published: the
    /// configuration loaded, so whatever was wrong with it is fixed.
    async fn clear_errors(client: &Client, placed: &DashMap<String, ()>) {
        let uris: Vec<String> = placed.iter().map(|e| e.key().clone()).collect();
        for key in uris {
            placed.remove(&key);
            if let Ok(uri) = Url::parse(&key) {
                client.publish_diagnostics(uri, vec![], None).await;
            }
        }
    }

    fn should_install(&self) -> bool {
        self.get_setting("installVale") == Some(Value::Bool(true))
    }

    /// `vale` returns the CLI to run, honoring a client-configured binary.
    ///
    /// The client can send `valeBinaryPath` at any point -- in
    /// `initializationOptions` or later, via `didChangeConfiguration` -- so we
    /// resolve it per call rather than at startup.
    fn vale(&self) -> vale::ValeManager {
        let configured = self.get_string("valeBinaryPath");
        let mut cli = if configured.is_empty() {
            self.cli.clone()
        } else {
            self.cli.pinned_to(Some(PathBuf::from(configured)))
        };
        // Every call takes `--no-global` alike, `ls-config` included, since
        // its `StylesPath` list is where we resolve styles.
        cli.no_global = self.get_setting("noGlobal") == Some(Value::Bool(true));
        cli
    }

    fn config_path(&self) -> String {
        self.get_string("configPath")
    }

    fn config_filter(&self) -> String {
        self.get_string("filter")
    }

    fn should_sync(&self) -> bool {
        self.get_setting("syncOnStartup") == Some(Value::Bool(true))
    }

    /// Unlike our other settings, this one is on unless it's turned off: the
    /// lens is the only thing our advertised `codeLensProvider` offers.
    fn should_show_metrics(&self) -> bool {
        self.get_setting("showMetrics") != Some(Value::Bool(false))
    }

    fn should_lint_on_change(&self) -> bool {
        self.get_setting("lintOnChange") != Some(Value::Bool(false))
    }

    /// How long typing has to settle before we lint, in milliseconds.
    fn debounce(&self) -> Duration {
        let ms = self
            .get_setting("debounceMs")
            .and_then(|v| v.as_u64())
            .unwrap_or(300);

        Duration::from_millis(ms)
    }

    /// `root_path` returns the directory we run Vale from when we have no
    /// document to resolve against (e.g., a sync on startup).
    fn root_path(&self) -> String {
        let explicit = self.get_string("root");
        if !explicit.is_empty() {
            return explicit;
        }
        self.roots().first().cloned().unwrap_or_default()
    }

    /// `root_for` returns the directory we run Vale from for a given document.
    ///
    /// A multi-root workspace may hold projects with different `.vale.ini`
    /// files, so we resolve against the folder the document lives in -- the
    /// innermost one, if they're nested.
    fn root_for(&self, uri: &Url) -> String {
        match uri.to_file_path() {
            Ok(path) => self.root_for_path(&path),
            Err(_) => self.root_path(),
        }
    }

    fn root_for_path(&self, path: &Path) -> String {
        let explicit = self.get_string("root");
        if !explicit.is_empty() {
            return explicit;
        }

        Backend::best_root(&self.roots(), path).unwrap_or_else(|| self.root_path())
    }

    /// `best_root` returns the innermost of `roots` that contains `path`.
    fn best_root(roots: &[String], path: &Path) -> Option<String> {
        roots
            .iter()
            .filter(|root| path.starts_with(root))
            .max_by_key(|root| root.len())
            .cloned()
    }

    fn roots(&self) -> Vec<String> {
        match self.get_setting("roots") {
            Some(Value::Array(items)) => items
                .iter()
                .filter_map(|v| v.as_str().map(|s| s.to_string()))
                .collect(),
            _ => Vec::new(),
        }
    }

    fn set_roots(&self, roots: Vec<String>) {
        self.param_map.insert(
            "roots".to_string(),
            Value::Array(roots.into_iter().map(Value::String).collect()),
        );
    }

    /// `workspace_roots` returns the directories the client opened.
    ///
    /// `rootUri` is deprecated and not every client sends it, so we prefer
    /// `workspaceFolders` and fall back to our own working directory --
    /// leaving this empty makes every Vale invocation fail to spawn.
    fn workspace_roots(params: &InitializeParams) -> Vec<String> {
        let from_folders: Vec<PathBuf> = params
            .workspace_folders
            .iter()
            .flatten()
            .filter_map(|f| f.uri.to_file_path().ok())
            .collect();

        if !from_folders.is_empty() {
            return from_folders
                .iter()
                .map(|path| path.to_string_lossy().to_string())
                .collect();
        }

        params
            .root_uri
            .as_ref()
            .and_then(|uri| uri.to_file_path().ok())
            .or_else(|| env::current_dir().ok())
            .map(|path| vec![path.to_string_lossy().to_string()])
            .unwrap_or_default()
    }

    /// `settings_object` unwraps the settings a client pushed to us.
    ///
    /// Some clients send our settings verbatim; others scope them under a
    /// section name.
    fn settings_object(settings: Value) -> Option<Value> {
        let map = match settings {
            Value::Object(map) => map,
            _ => return None,
        };

        if let Some(scoped @ Value::Object(_)) = map.get("vale") {
            return Some(scoped.clone());
        }

        Some(Value::Object(map))
    }

    fn parse_params(&self, params: Option<Value>) {
        if let Some(Value::Object(map)) = params {
            for (k, v) in map {
                self.param_map.insert(k.to_string(), v.clone());
            }
        }
    }

    fn get_string(&self, key: &str) -> String {
        if self.get_setting(key).is_some() {
            let value = self.get_setting(key).unwrap();
            if value.is_string() {
                return value.as_str().unwrap().to_string();
            }
        }
        "".to_string()
    }

    fn get_setting(&self, key: &str) -> Option<Value> {
        if self.param_map.contains_key(key) {
            let value = self.param_map.get(key).unwrap();
            return Some(value.clone());
        }
        None
    }

    fn update(&self, params: TextDocumentItem) {
        self.document_map
            .insert(params.uri.to_string(), Rope::from_str(&params.text));
    }

    /// `text_of` returns a document's text: what the client last sent, or
    /// what is on disk for one it hasn't opened.
    fn text_of(&self, uri: &Url) -> Option<Rope> {
        if let Some(rope) = self.document_map.get(uri.as_str()) {
            return Some(rope.clone());
        }
        let text = std::fs::read_to_string(uri.to_file_path().ok()?).ok()?;
        Some(Rope::from_str(&text))
    }

    fn get_ext(&self, uri: Url) -> String {
        let ext = uri.path().split('.').last().unwrap_or("");
        if ini::is_config(uri.path()) {
            return "ini".to_string();
        } else if ext == "yml" {
            let config = self.vale().config(self.config_path(), self.root_for(&uri));
            if config.is_ok() {
                let styles = config.unwrap().styles_paths();
                let p = styles::StylesPath::new(styles);
                if p.has(uri.path()).unwrap_or(false) {
                    return "yml".to_string();
                }
            }
        }
        "".to_string()
    }

    /// `actions_for` returns what we can offer for a single alert.
    async fn actions_for(
        &self,
        params: &CodeActionParams,
        diagnostic: &Diagnostic,
    ) -> Vec<CodeActionOrCommand> {
        let data = match &diagnostic.data {
            Some(data) => data,
            // Not every client sends our data back.
            //
            // See https://github.com/ChrisChinchilla/vale-vscode/issues/48
            None => return vec![],
        };

        let alert = serde_json::to_string(data).ok().and_then(|s| {
            serde_json::from_str::<vale::ValeAlert>(&s)
                .ok()
                .map(|a| (s, a))
        });

        let (raw, alert) = match alert {
            Some(alert) => alert,
            None => return vec![],
        };

        // Offered even when Vale has no replacement to suggest.
        let mut actions: Vec<CodeActionOrCommand> = self
            .vocab_actions(params, &alert, diagnostic)
            .into_iter()
            .map(CodeActionOrCommand::CodeAction)
            .collect();

        // Most alerts carry no action -- a rule that only flags a word has
        // nothing to put in its place -- and asking Vale to fix one of those
        // costs a process to be told so.
        let action = alert.action.name.clone().unwrap_or_default();
        if action.is_empty() {
            return actions;
        }

        // As with `fix --apply`, a fix is only for the text it was made for.
        let uri = &params.text_document.uri;
        let Some(rope) = self.text_of(uri) else {
            return actions;
        };
        let Some(mut found) = utils::locate(&alert, &rope) else {
            return actions;
        };
        if action == "remove" && !alert.action.exact {
            found = utils::widen_removal(found, &rope);
        }
        let range = utils::chars_to_range(found, &rope);

        let fixed = match self
            .vale()
            .fix(&raw, self.config_path(), self.root_for(uri))
        {
            Ok(fixed) => fixed,
            Err(e) => {
                self.client
                    .log_message(MessageType::ERROR, format!("Error: {}", e))
                    .await;
                return actions;
            }
        };

        for fix in fixed.suggestions {
            actions.push(CodeActionOrCommand::CodeAction(CodeAction {
                title: utils::make_title(action.clone(), alert.matched.clone(), fix.clone()),
                kind: Some(CodeActionKind::QUICKFIX),
                // The alert this resolves, rather than everything the client
                // happened to send.
                diagnostics: Some(vec![diagnostic.clone()]),
                edit: Some(WorkspaceEdit {
                    changes: Some(
                        [(
                            uri.clone(),
                            vec![TextEdit {
                                range,
                                new_text: fix,
                            }],
                        )]
                        .iter()
                        .cloned()
                        .collect(),
                    ),
                    ..WorkspaceEdit::default()
                }),
                ..CodeAction::default()
            }));
        }

        actions
    }

    /// `vocab_actions` offers to add a flagged term to a vocabulary.
    ///
    /// A project can have more than one active vocabulary, so we offer each of
    /// them rather than guessing which one the user meant.
    fn vocab_actions(
        &self,
        params: &CodeActionParams,
        alert: &vale::ValeAlert,
        diagnostic: &Diagnostic,
    ) -> Vec<CodeAction> {
        let spelling = alert
            .action
            .params
            .as_ref()
            .is_some_and(|params| params.iter().any(|p| p == "spellings"));

        if !spelling || alert.matched.is_empty() {
            return vec![];
        }

        let uri = &params.text_document.uri;
        let config = match self.vale().config(self.config_path(), self.root_for(uri)) {
            Ok(config) => config,
            Err(_) => return vec![],
        };

        config
            .vocabs()
            .into_iter()
            .map(|name| CodeAction {
                title: format!("Add '{}' to the '{}' vocabulary", alert.matched, name),
                kind: Some(CodeActionKind::QUICKFIX),
                diagnostics: Some(vec![diagnostic.clone()]),
                command: Some(Command {
                    title: "Add to vocabulary".to_string(),
                    command: "vocab.add".to_string(),
                    arguments: Some(vec![serde_json::json!({
                        "uri": uri.to_string(),
                        "vocab": name,
                        "term": alert.matched,
                    })]),
                }),
                ..CodeAction::default()
            })
            .collect()
    }

    /// `do_add_to_vocab` adds a term to a vocabulary's `accept.txt` (or, when
    /// `accept` is false, its `reject.txt`).
    async fn do_add_to_vocab(&self, arguments: Vec<Value>, accept: bool) {
        let list = if accept { "accept" } else { "reject" };
        let arg = arguments.first().cloned().unwrap_or(Value::Null);
        let fields = (
            arg.get("uri").and_then(Value::as_str),
            arg.get("vocab").and_then(Value::as_str),
            arg.get("term").and_then(Value::as_str),
        );

        let (uri, vocab, term) = match fields {
            (Some(uri), Some(vocab), Some(term)) => (uri, vocab, term),
            _ => {
                self.client
                    .show_message(
                        MessageType::ERROR,
                        "Expected a 'uri', 'vocab', and 'term' argument.",
                    )
                    .await;
                return;
            }
        };

        let uri = match Url::parse(uri) {
            Ok(uri) => uri,
            Err(e) => {
                self.client
                    .show_message(MessageType::ERROR, format!("Invalid URI: {}", e))
                    .await;
                return;
            }
        };

        let config = match self.vale().config(self.config_path(), self.root_for(&uri)) {
            Ok(config) => config,
            Err(e) => {
                self.client
                    .show_message(MessageType::ERROR, format!("Failed to read config: {}", e))
                    .await;
                return;
            }
        };

        let path = styles::StylesPath::new(config.styles_paths());
        let added = if accept {
            path.add_to_accept(vocab, term)
        } else {
            path.add_to_reject(vocab, term)
        };

        if let Err(e) = added {
            self.client
                .show_message(
                    MessageType::ERROR,
                    format!("Failed to update the '{}' vocabulary: {}", vocab, e),
                )
                .await;
            return;
        }

        self.client
            .show_message(
                MessageType::INFO,
                format!(
                    "Added '{}' to '{}' in the '{}' vocabulary.",
                    term, list, vocab
                ),
            )
            .await;

        // Re-lint so the change we just made is reflected without an edit.
        self.lint(&uri).await;
    }

    async fn do_install(&self) {
        match self.install_or_update().await {
            Ok(status) => {
                self.client.show_message(MessageType::INFO, status).await;
            }
            Err(e) => {
                self.client
                    .show_message(MessageType::ERROR, format!("Failed to install Vale: {}", e))
                    .await;
            }
        }
    }

    async fn do_metrics(&self, arguments: Vec<Value>) {
        let arg = arguments.first().cloned().unwrap_or(Value::Null);
        let uri = arg
            .get("uri")
            .and_then(Value::as_str)
            .and_then(|uri| Url::parse(uri).ok())
            .and_then(|uri| uri.to_file_path().ok());

        let fp = match uri {
            Some(fp) => fp,
            None => {
                self.client
                    .show_message(MessageType::ERROR, "Expected a 'uri' argument.")
                    .await;
                return;
            }
        };

        match self.vale().metrics(fp, self.config_path()) {
            Ok(metrics) => {
                let report = metrics
                    .iter()
                    .map(|(k, v)| format!("{}: {}", k.replace('_', " "), v))
                    .collect::<Vec<_>>()
                    .join("\n");

                self.client.show_message(MessageType::INFO, report).await;
            }
            Err(e) => {
                self.client
                    .show_message(MessageType::ERROR, format!("Failed to read metrics: {}", e))
                    .await;
            }
        }
    }

    /// `sync_targets` returns the directories a sync runs from: the explicit
    /// `root` when one is configured, and every workspace root otherwise --
    /// in a multi-root workspace each folder may carry its own config and
    /// `StylesPath`, so syncing only the first left the rest stale.
    fn sync_targets(explicit: String, roots: Vec<String>) -> Vec<String> {
        if !explicit.is_empty() {
            return vec![explicit];
        }
        if roots.is_empty() {
            // No roots at all: run from our own working directory, as before.
            return vec![String::new()];
        }
        roots
    }

    async fn do_sync(&self) {
        let targets = Backend::sync_targets(self.get_string("root"), self.roots());

        let mut failures = Vec::new();
        for root in targets {
            if let Err(e) = self.vale().sync(self.config_path(), root.clone()) {
                failures.push(if root.is_empty() {
                    e.to_string()
                } else {
                    format!("{}: {}", root, e)
                });
            }
        }

        if failures.is_empty() {
            self.client
                .show_message(MessageType::INFO, "Successfully synced Vale config.")
                .await;
        } else {
            self.client
                .show_message(
                    MessageType::ERROR,
                    format!("Failed to sync CLI: {}", failures.join("; ")),
                )
                .await;
        }
    }

    async fn do_compile(&self, arguments: Vec<Value>) {
        if arguments.len() == 0 {
            self.client
                .show_message(MessageType::ERROR, "No URI provided. Please try again.")
                .await;
            return;
        }

        let arg = arguments[0].as_str().unwrap().to_string();
        let uri = Url::parse(&arg).unwrap().to_file_path().unwrap();

        let ext = uri.extension().unwrap().to_str().unwrap();
        if ext != "yml" {
            self.client
                .show_message(
                    MessageType::ERROR,
                    "Only YAML files are supported; skipping compilation.",
                )
                .await;
            return;
        }

        // Uploading to Regex101 goes through a blocking client, which can't
        // be dropped on the async runtime -- see `install_or_update`.
        let cli = self.vale();
        let config_path = self.config_path();
        let root = self.root_for_path(&uri);
        let rule = uri.to_str().unwrap().to_string();

        let resp =
            match tokio::task::spawn_blocking(move || cli.upload_rule(config_path, root, rule))
                .await
            {
                Ok(resp) => resp,
                Err(e) => {
                    self.client
                        .show_message(MessageType::ERROR, format!("Failed to compile rule: {}", e))
                        .await;
                    return;
                }
            };

        match resp {
            Ok(r) => {
                let session = format!("https://regex101.com/r/{}", r.permalink_fragment);
                match open::that(session) {
                    Ok(_) => {
                        self.client
                            .show_message(
                                MessageType::INFO,
                                "Successfully compiled rule. Opening Regex101.",
                            )
                            .await;
                    }
                    Err(e) => {
                        self.client
                            .show_message(
                                MessageType::ERROR,
                                format!("Failed to open Regex101: {}", e),
                            )
                            .await;
                    }
                }
            }
            Err(e) => {
                self.client
                    .show_message(MessageType::ERROR, format!("Failed to compile rule: {}", e))
                    .await;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use serde_json::json;

    fn folder(path: &str) -> WorkspaceFolder {
        WorkspaceFolder {
            uri: Url::from_directory_path(path).unwrap(),
            name: path.to_string(),
        }
    }

    /// Directory URLs round-trip with a trailing separator, which `Path`
    /// ignores but `String` doesn't.
    fn as_paths(params: &InitializeParams) -> Vec<PathBuf> {
        Backend::workspace_roots(params)
            .iter()
            .map(PathBuf::from)
            .collect()
    }

    #[test]
    fn roots_prefer_workspace_folders() {
        let params = InitializeParams {
            root_uri: Some(Url::from_directory_path("/one").unwrap()),
            workspace_folders: Some(vec![folder("/two"), folder("/three")]),
            ..InitializeParams::default()
        };

        assert_eq!(
            as_paths(&params),
            vec![Path::new("/two"), Path::new("/three")]
        );
    }

    #[test]
    fn roots_fall_back_to_root_uri() {
        let params = InitializeParams {
            root_uri: Some(Url::from_directory_path("/one").unwrap()),
            workspace_folders: Some(vec![]),
            ..InitializeParams::default()
        };

        assert_eq!(as_paths(&params), vec![Path::new("/one")]);
    }

    #[test]
    fn roots_fall_back_to_our_cwd() {
        let roots = Backend::workspace_roots(&InitializeParams::default());
        let cwd = env::current_dir().unwrap().to_string_lossy().to_string();

        // A client that sends neither still has to leave us somewhere to run.
        assert_eq!(roots, vec![cwd]);
    }

    #[test]
    fn innermost_root_wins() {
        let roots = vec!["/work".to_string(), "/work/docs".to_string()];

        assert_eq!(
            Backend::best_root(&roots, Path::new("/work/docs/guide.md")),
            Some("/work/docs".to_string())
        );
        assert_eq!(
            Backend::best_root(&roots, Path::new("/work/README.md")),
            Some("/work".to_string())
        );
        assert_eq!(
            Backend::best_root(&roots, Path::new("/elsewhere/a.md")),
            None
        );
        // `/workshop` isn't inside `/work`.
        assert_eq!(
            Backend::best_root(&roots, Path::new("/workshop/a.md")),
            None
        );
    }

    #[test]
    fn sync_covers_every_root() {
        // An explicit root wins outright.
        assert_eq!(
            Backend::sync_targets("/explicit".to_string(), vec!["/a".to_string()]),
            vec!["/explicit".to_string()]
        );

        // Otherwise every workspace root gets its own sync.
        assert_eq!(
            Backend::sync_targets(String::new(), vec!["/a".to_string(), "/b".to_string()]),
            vec!["/a".to_string(), "/b".to_string()]
        );

        // No roots still leaves the CLI somewhere to run.
        assert_eq!(
            Backend::sync_targets(String::new(), vec![]),
            vec![String::new()]
        );
    }

    #[test]
    fn settings_may_be_scoped() {
        let scoped = json!({"vale": {"configPath": "/a/.vale.ini"}});
        assert_eq!(
            Backend::settings_object(scoped),
            Some(json!({"configPath": "/a/.vale.ini"}))
        );

        let flat = json!({"configPath": "/a/.vale.ini"});
        assert_eq!(Backend::settings_object(flat.clone()), Some(flat));

        assert_eq!(Backend::settings_object(json!("nonsense")), None);
    }
}
