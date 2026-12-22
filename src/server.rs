use std::env;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use dashmap::DashMap;
use ropey::Rope;
use serde_json::Value;
use tokio::sync::Semaphore;
use tower_lsp::jsonrpc::Result;
use tower_lsp::lsp_types::*;
use tower_lsp::{Client, LanguageServer};

use crate::error::Error;
use crate::ini;
use crate::styles;
use crate::utils;
use crate::vale;
use crate::yml;

/// How many documents Vale lints at a time: an editor can open a whole
/// project at once.
const MAX_LINTS: usize = 4;

/// What a document is to us.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Kind {
    Config,
    Rule,
    Prose,
}

/// The newest lint asked for of each open document, so that an older one can
/// tell it has been superseded.
#[derive(Debug)]
struct Lints {
    next: AtomicU64,
    latest: DashMap<String, u64>,
    slots: Semaphore,
}

impl Lints {
    fn start(&self, uri: &Url) -> u64 {
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        self.latest.insert(uri.to_string(), id);
        id
    }

    fn is_latest(&self, uri: &Url, id: u64) -> bool {
        self.latest.get(uri.as_str()).is_some_and(|v| *v == id)
    }

    fn forget(&self, uri: &Url) {
        self.latest.remove(uri.as_str());
    }
}

/// What a lint reads.
enum Source {
    /// The file on disk.
    File,
    /// The text we hold, once the delay passes without another edit.
    Buffer(Option<i32>, Duration),
}

#[derive(Debug)]
pub struct Backend {
    client: Client,
    /// The text of each open document. A guard from this map must not be held
    /// across an `await`: an edit arriving meanwhile would wait on it, and
    /// block the task that has to run for it to be released.
    document_map: DashMap<String, Rope>,
    param_map: DashMap<String, Value>,
    cli: vale::ValeManager,
    lints: Arc<Lints>,
    /// The files we've placed a Vale error on -- a `.vale.ini` or a rule --
    /// so the next clean lint can clear it.
    config_errors: Arc<DashMap<String, ()>>,
}

/// `blocking` runs `f` off the async runtime. Vale is a process to wait on,
/// and downloads go through a client that panics on the runtime.
async fn blocking<T, F>(f: F) -> std::result::Result<T, Error>
where
    T: Send + 'static,
    F: FnOnce() -> std::result::Result<T, Error> + Send + 'static,
{
    match tokio::task::spawn_blocking(f).await {
        Ok(result) => result,
        Err(e) => Err(Error::from(e.to_string())),
    }
}

#[tower_lsp::async_trait]
impl LanguageServer for Backend {
    async fn initialize(&self, params: InitializeParams) -> Result<InitializeResult> {
        self.set_roots(Backend::workspace_roots(&params));
        self.parse_params(params.initialization_options);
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
        // Not during `initialize`, which the editor waits on.
        let (install, sync) = (self.should_install(), self.should_sync());
        if install {
            self.install().await;
        }
        if sync {
            self.do_sync().await;
        }
        if install || sync {
            // Documents opened meanwhile had no Vale, or not all its styles.
            for uri in self.open_documents() {
                self.start_lint(uri, Source::File);
            }
        }
        self.client
            .log_message(MessageType::INFO, "initialized!")
            .await;
    }

    async fn shutdown(&self) -> Result<()> {
        Ok(())
    }

    async fn did_open(&self, params: DidOpenTextDocumentParams) {
        self.update(&params.text_document.uri, &params.text_document.text);
        self.start_lint(params.text_document.uri, Source::File);
    }

    async fn did_change(&self, params: DidChangeTextDocumentParams) {
        // Each change holds the full text, so only the last one matters.
        let Some(change) = params.content_changes.into_iter().last() else {
            return;
        };
        let uri = params.text_document.uri;
        self.update(&uri, &change.text);

        // Waiting for a save means diagnostics lag behind the buffer, which
        // breaks editor workflows that gate on a clean document.
        if self.should_lint_on_change() {
            let source = Source::Buffer(Some(params.text_document.version), self.debounce());
            self.start_lint(uri, source);
        }
    }

    async fn did_save(&self, params: DidSaveTextDocumentParams) {
        // The text is what we have if the client didn't send it.
        if let Some(text) = params.text {
            self.update(&params.text_document.uri, &text);
        }
        self.start_lint(params.text_document.uri, Source::File);
    }

    async fn did_close(&self, params: DidCloseTextDocumentParams) {
        let uri = params.text_document.uri;
        self.document_map.remove(uri.as_str());
        self.lints.forget(&uri);

        // An error in the configuration stays: it holds up other documents.
        if !self.config_errors.contains_key(uri.as_str()) {
            self.client.publish_diagnostics(uri, vec![], None).await;
        }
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
        let Some(rope) = self.open_text(&uri) else {
            return Ok(None);
        };
        if self.kind_of(&uri).await != Kind::Rule {
            return Ok(None);
        }

        // A rule needn't have a link.
        let link = yml::Rule::new(&rope.to_string()).source();
        let Ok(target) = Url::parse(&link) else {
            return Ok(None);
        };

        // Its message may have the same address, so `link` comes first.
        let on_line = |i| utils::find_in_line(&link, i, &rope);
        let is_link = |i: &usize| rope.line(*i).to_string().starts_with("link:");
        let range = (0..rope.len_lines())
            .filter(is_link)
            .find_map(on_line)
            .or_else(|| (0..rope.len_lines()).find_map(on_line));

        Ok(range.map(|range| {
            vec![DocumentLink {
                range,
                target: Some(target),
                tooltip: None,
                data: None,
            }]
        }))
    }

    async fn hover(&self, params: HoverParams) -> Result<Option<Hover>> {
        let uri = params.text_document_position_params.text_document.uri;
        let Some(rope) = self.open_text(&uri) else {
            return Ok(None);
        };

        let pos = params.text_document_position_params.position;
        let Some((range, token)) = utils::token_at(pos, &rope) else {
            return Ok(None);
        };

        let info = match self.kind_of(&uri).await {
            // `Key=value` is one token.
            Kind::Config => ini::key_to_info(token.split('=').next().unwrap_or(&token))
                .map(|info| info.to_string()),
            Kind::Rule => yml::Rule::new(&rope.to_string())
                .token_info(&token)
                .map(|info| info.to_string()),
            Kind::Prose => None,
        };

        Ok(info.map(|value| Hover {
            contents: HoverContents::Markup(MarkupContent {
                kind: MarkupKind::Markdown,
                value,
            }),
            range: Some(range),
        }))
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
        let position = params.text_document_position.position;
        let Some(rope) = self.open_text(&uri) else {
            return Ok(None);
        };
        let Some(line) = rope.get_line(position.line as usize) else {
            return Ok(None);
        };
        let line = line.to_string();

        let computed = match self.kind_of(&uri).await {
            Kind::Config => {
                // Not every key needs these, and a config being written
                // doesn't always load.
                let styles = match self.config_for(&uri).await {
                    Ok(config) => config.styles_paths(),
                    Err(_) => vec![],
                };
                ini::complete(&line, styles).await
            }
            Kind::Rule => Ok(yml::Rule::new(&rope.to_string()).complete(&line)),
            Kind::Prose => return Ok(None),
        };

        match computed {
            Ok(computed) => Ok(Some(CompletionResponse::Array(computed))),
            Err(err) => {
                self.client
                    .log_message(MessageType::ERROR, format!("Error: {}", err))
                    .await;
                Ok(None)
            }
        }
    }

    async fn code_lens(&self, params: CodeLensParams) -> Result<Option<Vec<CodeLens>>> {
        if !self.should_show_metrics() {
            return Ok(None);
        }

        let uri = params.text_document.uri;

        // Config and rule files aren't prose; counting their words is noise.
        if self.kind_of(&uri).await != Kind::Prose {
            return Ok(None);
        }

        let fp = match uri.to_file_path() {
            Ok(fp) => fp,
            Err(_) => return Ok(None),
        };

        // Vale exits non-zero for formats it can't parse, which just means
        // there's nothing to report here.
        let Ok(metrics) = self.metrics(fp).await else {
            return Ok(None);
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
        let mut vocabs = None;
        for diagnostic in params.context.diagnostics.iter() {
            actions.append(&mut self.actions_for(&params, diagnostic, &mut vocabs).await);
        }

        if actions.is_empty() {
            return Ok(None);
        }

        Ok(Some(actions))
    }
}

impl Backend {
    pub fn new(client: Client, cli: vale::ValeManager) -> Backend {
        Backend {
            client,
            document_map: DashMap::new(),
            param_map: DashMap::new(),
            cli,
            lints: Arc::new(Lints {
                next: AtomicU64::new(0),
                latest: DashMap::new(),
                slots: Semaphore::new(MAX_LINTS),
            }),
            config_errors: Arc::new(DashMap::new()),
        }
    }

    /// `start_lint` has Vale lint `uri` in the background and publishes what
    /// it reports, unless a newer lint is asked for or the document is closed
    /// first.
    ///
    /// Vale reads a `Source::File` from disk; the text we hold is only for
    /// placing what it reports.
    fn start_lint(&self, uri: Url, source: Source) {
        let id = self.lints.start(&uri);
        let rope = self.text_of(&uri).unwrap_or_default();

        let lints = self.lints.clone();
        let config_errors = self.config_errors.clone();
        let client = self.client.clone();
        let cli = self.vale();
        let config_path = self.config_path();
        let filter = self.config_filter();

        tokio::spawn(async move {
            let Ok(fp) = uri.to_file_path() else {
                client
                    .log_message(MessageType::INFO, "No file path found. Is the file saved?")
                    .await;
                return;
            };

            let (buffer, version) = match source {
                Source::File => (None, None),
                Source::Buffer(version, delay) => {
                    tokio::time::sleep(delay).await;
                    (Some(rope.to_string()), version)
                }
            };
            let typing = buffer.is_some();

            let Ok(_slot) = lints.slots.acquire().await else {
                return;
            };
            if !lints.is_latest(&uri, id) {
                return;
            }

            if !cli.is_installed() {
                // Say which binary is missing: a configured path that doesn't
                // exist is a typo to fix, not a missing install.
                let message = match cli.custom_exe {
                    Some(exe) => format!("Configured Vale binary not found: {}", exe.display()),
                    None => "Vale CLI not installed!".to_string(),
                };
                client.log_message(MessageType::WARNING, message).await;
                return;
            }

            let result = blocking(move || match buffer {
                Some(text) => cli.run_buffer(text, fp, config_path, filter),
                None => cli.run(fp, config_path, filter),
            })
            .await;

            match result {
                Ok(result) => {
                    let diagnostics = result
                        .values()
                        .flatten()
                        .map(|alert| utils::alert_to_diagnostic(alert, &rope))
                        .collect();

                    Self::clear_errors(&client, &config_errors).await;

                    // Still wanted? The lint itself takes time, too.
                    if lints.is_latest(&uri, id) {
                        client.publish_diagnostics(uri, diagnostics, version).await;
                    }
                }
                Err(err) => {
                    client
                        .log_message(MessageType::ERROR, format!("Parsing error: {:?}", err))
                        .await;

                    let parsed = vale::ValeError::parse(&err.to_string());
                    if let Some(parsed) = &parsed {
                        Self::place_error(&client, &config_errors, parsed).await;
                    }
                    // No popup while typing: the error waits where it was
                    // placed, and a save still announces it.
                    if !typing {
                        let message = parsed.map_or(err.to_string(), |p| p.to_string());
                        client.show_message(MessageType::ERROR, message).await;
                    }
                }
            }
        });
    }

    async fn install(&self) {
        let cli = self.vale();
        match blocking(move || cli.install_or_update()).await {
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

    async fn config_for(&self, uri: &Url) -> std::result::Result<vale::ValeConfig, Error> {
        let (cli, config_path, root) = (self.vale(), self.config_path(), self.root_for(uri));
        blocking(move || cli.config(config_path, root)).await
    }

    async fn metrics(
        &self,
        fp: PathBuf,
    ) -> std::result::Result<serde_json::Map<String, Value>, Error> {
        let (cli, config_path) = (self.vale(), self.config_path());
        blocking(move || cli.metrics(fp, config_path)).await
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
        match self.get_setting(key) {
            Some(Value::String(value)) => value,
            _ => String::new(),
        }
    }

    fn get_setting(&self, key: &str) -> Option<Value> {
        self.param_map.get(key).map(|value| value.clone())
    }

    fn update(&self, uri: &Url, text: &str) {
        self.document_map
            .insert(uri.to_string(), Rope::from_str(text));
    }

    fn open_text(&self, uri: &Url) -> Option<Rope> {
        self.document_map.get(uri.as_str()).map(|rope| rope.clone())
    }

    fn open_documents(&self) -> Vec<Url> {
        self.document_map
            .iter()
            .filter_map(|doc| Url::parse(doc.key()).ok())
            .collect()
    }

    /// `text_of` returns a document's text: what the client last sent, or
    /// what is on disk for one it hasn't opened.
    fn text_of(&self, uri: &Url) -> Option<Rope> {
        if let Some(rope) = self.open_text(uri) {
            return Some(rope);
        }
        let text = std::fs::read_to_string(uri.to_file_path().ok()?).ok()?;
        Some(Rope::from_str(&text))
    }

    async fn kind_of(&self, uri: &Url) -> Kind {
        if ini::is_config(uri.path()) {
            return Kind::Config;
        }

        // Any YAML file could be a rule; only the config says where those are.
        let Ok(path) = uri.to_file_path() else {
            return Kind::Prose;
        };
        if !styles::is_rule(&path) {
            return Kind::Prose;
        }

        match self.config_for(uri).await {
            Ok(config) if styles::StylesPath::new(config.styles_paths()).has(&path) => Kind::Rule,
            _ => Kind::Prose,
        }
    }

    /// `actions_for` returns what we can offer for a single alert. `vocabs`
    /// holds the active vocabularies once an alert has needed them.
    async fn actions_for(
        &self,
        params: &CodeActionParams,
        diagnostic: &Diagnostic,
        vocabs: &mut Option<Vec<String>>,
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
        let uri = &params.text_document.uri;
        let mut actions = vec![];
        if alert.is_misspelling() && !alert.matched.is_empty() {
            if vocabs.is_none() {
                let config = self.config_for(uri).await;
                *vocabs = Some(config.map(|c| c.vocabs()).unwrap_or_default());
            }
            for name in vocabs.iter().flatten() {
                actions.push(Self::vocab_action(uri, name, &alert, diagnostic));
            }
        }

        // Most alerts carry no action -- a rule that only flags a word has
        // nothing to put in its place -- and asking Vale to fix one of those
        // costs a process to be told so.
        let action = alert.action.name.clone().unwrap_or_default();
        if action.is_empty() {
            return actions;
        }

        // As with `fix --apply`, a fix is only for the text it was made for.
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

        let mut fixes = alert.suggestions();
        if fixes.is_empty() {
            let (cli, config_path, root) = (self.vale(), self.config_path(), self.root_for(uri));
            fixes = match blocking(move || cli.fix(&raw, config_path, root)).await {
                Ok(fixed) => fixed.suggestions,
                Err(e) => {
                    self.client
                        .log_message(MessageType::ERROR, format!("Error: {}", e))
                        .await;
                    return actions;
                }
            };
        }

        for fix in fixes {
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

    /// `vocab_action` offers to add a flagged term to a vocabulary.
    ///
    /// A project can have more than one active vocabulary, so we offer each of
    /// them rather than guessing which one the user meant.
    fn vocab_action(
        uri: &Url,
        name: &str,
        alert: &vale::ValeAlert,
        diagnostic: &Diagnostic,
    ) -> CodeActionOrCommand {
        CodeActionOrCommand::CodeAction(CodeAction {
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

        let config = match self.config_for(&uri).await {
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

        // Re-lint so the change we just made is reflected without an edit. The
        // buffer may be ahead of the file.
        if self.open_text(&uri).is_some() {
            let source = if self.should_lint_on_change() {
                Source::Buffer(None, Duration::ZERO)
            } else {
                Source::File
            };
            self.start_lint(uri, source);
        }
    }

    async fn do_install(&self) {
        let cli = self.vale();
        match blocking(move || cli.install_or_update()).await {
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

        match self.metrics(fp).await {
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
            let (cli, config_path, cwd) = (self.vale(), self.config_path(), root.clone());
            if let Err(e) = blocking(move || cli.sync(config_path, cwd)).await {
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
        let path = arguments
            .first()
            .and_then(Value::as_str)
            .and_then(|uri| Url::parse(uri).ok())
            .and_then(|uri| uri.to_file_path().ok());

        let Some(path) = path else {
            self.client
                .show_message(
                    MessageType::ERROR,
                    "Expected the URI of a rule. Please try again.",
                )
                .await;
            return;
        };

        if !styles::is_rule(&path) {
            self.client
                .show_message(
                    MessageType::ERROR,
                    "Only YAML files are supported; skipping compilation.",
                )
                .await;
            return;
        }

        let (cli, config_path) = (self.vale(), self.config_path());
        let root = self.root_for_path(&path);
        let rule = path.to_string_lossy().to_string();
        let resp = blocking(move || cli.upload_rule(config_path, root, rule)).await;

        match resp {
            Ok(r) => {
                let session = format!("https://regex101.com/r/{}", r.permalink_fragment);
                match blocking(move || Ok(open::that_detached(session)?)).await {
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
