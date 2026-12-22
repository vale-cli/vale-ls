use core::fmt;
use std::collections::HashMap;
use std::io::{Cursor, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::Duration;
use std::{env, path};

use flate2::read::GzDecoder;
use semver::Version;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tar::Archive;
use tempfile::NamedTempFile;
use which::which;

use crate::error::Error;
use crate::regex101;
use crate::utils::vale_arch;

const RELEASES: &str = "https://github.com/vale-cli/vale/releases/download";
const LATEST: &str = "https://api.github.com/repos/vale-cli/vale/releases/latest";

#[derive(Deserialize, Debug, Clone)]
#[serde(rename_all = "PascalCase")]
pub(crate) struct ValeConfig {
    /// Every directory Vale searches for styles, ordered from most general
    /// (e.g., the global styles directory) to most specific (the project's
    /// own `StylesPath`).
    #[serde(default)]
    pub paths: Vec<PathBuf>,
    /// The project's `StylesPath`, as reported by older versions of Vale that
    /// predate `Paths`.
    #[serde(default)]
    pub styles_path: Option<PathBuf>,
    /// The vocabularies the project has active, in the order they're listed.
    #[serde(default)]
    pub vocab: Option<Vec<String>>,
}

impl ValeConfig {
    /// The directories to search for styles, vocabularies, and rules.
    pub fn styles_paths(&self) -> Vec<PathBuf> {
        if !self.paths.is_empty() {
            return self.paths.clone();
        }
        self.styles_path.clone().into_iter().collect()
    }

    /// The active vocabularies, which a term can be added to.
    pub fn vocabs(&self) -> Vec<String> {
        self.vocab.clone().unwrap_or_default()
    }
}

#[derive(Deserialize, Debug, Clone)]
#[serde(rename_all = "PascalCase")]
pub(crate) struct CompiledRule {
    pub pattern: String,
}

#[derive(Deserialize, Debug, Clone)]
#[serde(rename_all = "PascalCase")]
pub(crate) struct ValeError {
    pub path: String,
    pub text: String,
    pub line: u32,
    pub span: u32,
    /// E100 for a runtime error, E201 for an invalid value in a file.
    #[serde(default)]
    pub code: String,
}

impl ValeError {
    /// `parse` reads Vale's JSON error out of what it wrote to stderr. Any
    /// warnings Vale printed first, as plain W101 lines, come before it.
    pub fn parse(stderr: &str) -> Option<ValeError> {
        let start = stderr.find('{')?;
        let end = stderr.rfind('}')?;
        serde_json::from_str(stderr.get(start..=end)?).ok()
    }
}

impl fmt::Display for ValeError {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(
            f,
            "{}:{}:{}: {}",
            self.path, self.line, self.span, self.text
        )
    }
}

#[derive(Deserialize, Debug)]
pub(crate) struct Release {
    tag_name: String,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub(crate) struct ValeAction {
    #[serde(rename = "Name")]
    pub name: Option<String>,
    #[serde(rename = "Params")]
    pub params: Option<Vec<String>>,
    /// The fix is to the page as written, so its space is left alone.
    #[serde(rename = "Exact", default, skip_serializing_if = "std::ops::Not::not")]
    pub exact: bool,
}

#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct ValeFix {
    pub suggestions: Vec<String>,
    pub error: String,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub(crate) struct ValeAlert {
    #[serde(rename = "Action")]
    pub action: ValeAction,
    #[serde(rename = "Check")]
    pub check: String,
    #[serde(rename = "Match")]
    pub matched: String,
    #[serde(rename = "Description")]
    pub description: String,
    #[serde(rename = "Link")]
    pub link: String,
    #[serde(rename = "Line")]
    pub line: usize,
    #[serde(rename = "Span")]
    pub span: (usize, usize),
    #[serde(rename = "Severity")]
    pub severity: String,
    #[serde(rename = "Message")]
    pub message: String,
    /// What else Vale said, such as the match's `Groups`: a fix is worked
    /// out from the alert, so `vale fix` gets it back whole.
    #[serde(flatten)]
    pub rest: serde_json::Map<String, serde_json::Value>,
}

impl ValeAlert {
    /// The fixes Vale worked out while linting. A misspelling has none here:
    /// looking those up takes a `vale fix`, as it does in older versions.
    pub fn suggestions(&self) -> Vec<String> {
        self.rest
            .get("Suggestions")
            .and_then(|v| serde_json::from_value(v.clone()).ok())
            .unwrap_or_default()
    }

    /// Whether the alert is for a misspelling. A spelling rule's bare
    /// `suggest` means its dictionaries, and only it may leave them out.
    pub fn is_misspelling(&self) -> bool {
        let params = self.action.params.as_deref().unwrap_or_default();
        params.iter().any(|p| p == "spellings")
            || (self.action.name.as_deref() == Some("suggest") && params.is_empty())
    }
}

#[derive(Debug, Clone)]
pub struct ValeManager {
    pub managed_exe: PathBuf,
    pub managed_bin: PathBuf,

    pub args: Vec<String>,
    pub arch: String,

    /// Leave out the user-level `.vale.ini`, which Vale otherwise merges into
    /// every project's configuration, `--config` or not.
    pub no_global: bool,

    pub fallback_exe: PathBuf,
    pub custom_exe: Option<PathBuf>,
}

// ValeManager manages the installation and execution of Vale.
//
// ValeManager is responsible for downloading and installing Vale, as well as
// running Vale and parsing its output.
impl Default for ValeManager {
    fn default() -> Self {
        Self::new()
    }
}

impl ValeManager {
    // `new` creates a new ValeManager.
    //
    // The ValeManager will attempt to use the managed version of Vale, but
    // will fall back to the system version if it's not available.
    pub fn new() -> ValeManager {
        ValeManager::with_custom_exe(None)
    }

    /// `with_custom_exe` pins the manager to a specific Vale binary.
    ///
    /// A pinned binary is never substituted: a caller that asks for its own
    /// installation needs a missing binary to be an error rather than a
    /// silent fall back to a downloaded or `PATH` copy.
    pub fn with_custom_exe(custom_exe: Option<PathBuf>) -> ValeManager {
        let arch = vale_arch();

        let fallback = which("vale").unwrap_or(PathBuf::from(""));
        let mut bin_dir = match env::current_exe() {
            Ok(exe_path) => exe_path.parent().unwrap_or(&exe_path).to_path_buf(),
            Err(_) => PathBuf::from(""),
        };

        let mut exe = "vale".to_string();
        if arch.to_lowercase().contains("windows") {
            exe += ".exe";
        }

        bin_dir.push(path::Path::new("vale_bin"));
        ValeManager {
            managed_bin: bin_dir.clone(),
            managed_exe: bin_dir.join(path::Path::new(&exe)),
            args: vec!["--output=JSON".to_string()],
            arch,
            no_global: false,
            fallback_exe: fallback,
            custom_exe,
        }
    }

    /// `pinned_to` returns a copy of this manager bound to `custom_exe`.
    ///
    /// The client can change the configured binary at any point, and probing
    /// `PATH` again on every request to rebuild the manager isn't worth it.
    pub fn pinned_to(&self, custom_exe: Option<PathBuf>) -> ValeManager {
        ValeManager {
            custom_exe,
            ..self.clone()
        }
    }

    /// `config_args` returns the flags that choose the configuration:
    /// `--config` when one is set, and `--no-global` when the user-level
    /// file is left out.
    fn config_args(&self, config_path: &str) -> Vec<String> {
        let mut args = vec![];
        if !config_path.is_empty() {
            args.push(format!("--config={}", config_path));
        }
        if self.no_global {
            args.push("--no-global".to_string());
        }
        args
    }

    pub(crate) fn is_installed(&self) -> bool {
        match &self.custom_exe {
            Some(exe) => exe.is_file(),
            None => self.managed_exe.exists() || self.fallback_exe.exists(),
        }
    }

    /// `resolve_cwd` returns the directory to run Vale from, if we have one.
    ///
    /// LSP clients aren't required to send `rootUri`, so our idea of the
    /// workspace root may be empty. Handing that to `current_dir` fails the
    /// spawn with `ENOENT` before Vale ever runs, so we inherit our own
    /// working directory instead.
    fn resolve_cwd(cwd: &str) -> Option<PathBuf> {
        let path = PathBuf::from(cwd);
        if path.is_dir() {
            Some(path)
        } else {
            None
        }
    }

    /// `install_or_update` checks if Vale is installed and, if so, checks if it's
    /// the latest version.
    pub(crate) fn install_or_update(&self) -> Result<String, Error> {
        if let Some(exe) = &self.custom_exe {
            // Managing a binary we've been told not to use would download it
            // for nothing -- and, worse, imply we might run it.
            return Ok(format!("Using {}; skipping install.", exe.display()));
        }

        match self.newer_version()? {
            Some(v) => {
                self.install(RELEASES, &v)?;
                Ok(format!("Vale v{} installed.", v))
            }
            None => Ok("Vale is up to date.".to_string()),
        }
    }

    /// `command` returns a call to Vale from `cwd`, if that's a directory.
    fn command(&self, cwd: &str, args: Vec<String>) -> Result<Command, Error> {
        let mut cmd = Command::new(self.exe_path(false)?);
        if let Some(dir) = Self::resolve_cwd(cwd) {
            cmd.current_dir(dir);
        }
        cmd.args(args);
        Ok(cmd)
    }

    /// `read_json` reads what a subcommand printed or, when it printed
    /// nothing, returns the reason it gave on stderr.
    fn read_json<T: DeserializeOwned>(out: Output) -> Result<T, Error> {
        if out.stdout.is_empty() {
            return Err(Self::failure(&out));
        }
        Ok(serde_json::from_slice(&out.stdout)?)
    }

    fn failure(out: &Output) -> Error {
        let stderr = String::from_utf8_lossy(&out.stderr);
        Error::Msg(match ValeError::parse(&stderr) {
            Some(err) => err.text,
            None if stderr.trim().is_empty() => format!("Vale stopped ({}).", out.status),
            None => stderr.trim().to_string(),
        })
    }

    /// The directory `fp` is in, which is where Vale looks for its config.
    fn dir_of(fp: &Path) -> String {
        fp.parent()
            .map(|p| p.to_string_lossy().to_string())
            .unwrap_or_default()
    }

    /// `run_buffer` lints text that hasn't been written to disk yet.
    ///
    /// Vale reads the buffer from stdin but still resolves configuration and
    /// syntax from `--path`, so the results match what linting the saved file
    /// would produce.
    pub(crate) fn run_buffer(
        &self,
        text: String,
        fp: PathBuf,
        config_path: String,
        filter: String,
    ) -> Result<HashMap<String, Vec<ValeAlert>>, Error> {
        let mut args = self.args.clone();

        args.extend(self.config_args(&config_path));
        if !filter.is_empty() {
            args.push(format!("--filter={}", filter));
        }
        args.push(format!("--path={}", fp.as_path().display()));

        let mut child = self
            .command(&Self::dir_of(&fp), args)?
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;

        // The child is waited on before any error returns: a dropped `Child`
        // is never reaped, so an early return here leaves a zombie for the
        // life of the server. Vale exiting before it reads all of stdin (a
        // config error, for one) fails the write with a broken pipe; its own
        // output then explains why, so that output is what gets parsed.
        let written = child
            .stdin
            .take()
            .map(|mut stdin| stdin.write_all(text.as_bytes()));
        let output = child.wait_with_output()?;

        match written {
            None => Err(Error::from("Failed to open Vale's stdin.")),
            Some(Err(e)) if e.kind() != std::io::ErrorKind::BrokenPipe => Err(e.into()),
            Some(_) => self.parse_output(output),
        }
    }

    /// `run` executes Vale over a file on disk.
    ///
    /// If `filter` is not empty, it will be passed to Vale as `--filter`.
    pub(crate) fn run(
        &self,
        fp: PathBuf,
        config_path: String,
        filter: String,
    ) -> Result<HashMap<String, Vec<ValeAlert>>, Error> {
        let mut args = self.args.clone();

        args.extend(self.config_args(&config_path));
        if !filter.is_empty() {
            args.push(format!("--filter={}", filter));
        }
        args.push(fp.as_path().display().to_string());

        let out = self.command(&Self::dir_of(&fp), args)?.output()?;

        self.parse_output(out)
    }

    pub(crate) fn version(&self, managed: bool) -> Result<String, Error> {
        let exe = self.exe_path(managed)?;
        let out = Command::new(exe.as_os_str()).arg("-v").output()?;
        let buf = String::from_utf8(out.stdout)?;

        // A build from source may have no number, or a `v` before it.
        match buf.trim().strip_prefix("vale version ") {
            Some(v) => Ok(v.trim_start_matches('v').to_string()),
            None => Err(Error::from(format!("Not a Vale version: '{}'", buf.trim()))),
        }
    }

    pub(crate) fn sync(&self, config_path: String, cwd: String) -> Result<(), Error> {
        let mut args = self.args.clone();
        args.extend(self.config_args(&config_path));
        args.push("sync".to_string());

        let out = self.command(&cwd, args)?.output()?;
        if out.status.success() {
            return Ok(());
        }
        Err(Self::failure(&out))
    }

    pub(crate) fn config(&self, config_path: String, cwd: String) -> Result<ValeConfig, Error> {
        let mut args = self.config_args(&config_path);
        args.push("ls-config".to_string());

        Self::read_json(self.command(&cwd, args)?.output()?)
    }

    /// `metrics` reports the given file's internal metrics -- word count,
    /// sentence count, and the counts the readability formulas are built on.
    pub(crate) fn metrics(
        &self,
        fp: PathBuf,
        config_path: String,
    ) -> Result<serde_json::Map<String, serde_json::Value>, Error> {
        let mut args = self.config_args(&config_path);
        args.push("ls-metrics".to_string());
        args.push(fp.as_path().display().to_string());

        Self::read_json(self.command(&Self::dir_of(&fp), args)?.output()?)
    }

    /// `fix` asks Vale how the given alert could be resolved.
    ///
    /// Like every other subcommand, this one loads the project's
    /// configuration -- so it needs `--config` and a working directory, or it
    /// answers from whatever config it happens to find instead.
    pub(crate) fn fix(
        &self,
        alert: &str,
        config_path: String,
        cwd: String,
    ) -> Result<ValeFix, Error> {
        let mut file = NamedTempFile::new()?;
        file.write_all(alert.as_bytes())?;

        let mut args = self.config_args(&config_path);
        args.push("fix".to_string());
        args.push(file.path().display().to_string());

        Self::read_json(self.command(&cwd, args)?.output()?)
    }

    pub(crate) fn upload_rule(
        &self,
        config_path: String,
        cwd: String,
        rule: String,
    ) -> Result<regex101::Regex101Session, Error> {
        let rule = self.compile(config_path, cwd, rule)?;
        let session = regex101::upload(rule.pattern)?;
        Ok(session)
    }

    fn compile(
        &self,
        config_path: String,
        cwd: String,
        rule: String,
    ) -> Result<CompiledRule, Error> {
        let mut args = self.args.clone();
        args.extend(self.config_args(&config_path));
        args.push("compile".to_string());
        args.push(rule);

        let rule: CompiledRule = Self::read_json(self.command(&cwd, args)?.output()?)?;
        if rule.pattern.is_empty() {
            return Err(Error::from("this kind of rule has no pattern."));
        }

        Ok(rule)
    }

    fn exe_path(&self, managed: bool) -> Result<PathBuf, Error> {
        if let Some(exe) = &self.custom_exe {
            if exe.is_file() {
                return Ok(exe.clone());
            }
            return Err(Error::from(format!(
                "Configured Vale binary not found: {}",
                exe.display()
            )));
        }

        if self.managed_exe.exists() {
            return Ok(self.managed_exe.clone());
        } else if self.fallback_exe.exists() && !managed {
            return Ok(self.fallback_exe.clone());
        }
        Err(Error::from("Vale is not installed."))
    }

    fn newer_version(&self) -> Result<Option<String>, Error> {
        let latest = self.fetch_version()?;
        match self.version(true) {
            Ok(current) => {
                let v1 = Version::parse(&current)?;
                let v2 = Version::parse(&latest)?;
                if v2 > v1 {
                    Ok(Some(latest))
                } else {
                    Ok(None)
                }
            }
            Err(_) => Ok(Some(latest)),
        }
    }

    /// `parse_output` takes the output of Vale and returns a `HashMap` of
    /// `ValeAlert`s.
    fn parse_output(&self, output: Output) -> Result<HashMap<String, Vec<ValeAlert>>, Error> {
        let stdout = String::from_utf8(output.stdout)?;
        let stderr = String::from_utf8(output.stderr)?;

        if !stdout.is_empty() {
            let results: HashMap<String, Vec<ValeAlert>> = serde_json::from_str(&stdout)?;
            return Ok(results);
        }

        Err(Error::Msg(stderr))
    }

    /// `fetch_version` returns the latest version of Vale.
    fn fetch_version(&self) -> Result<String, Error> {
        let info: Release = serde_json::from_slice(&Self::download(LATEST)?)?;
        Ok(info.tag_name.trim_start_matches('v').to_string())
    }

    /// `download` returns what is at `url`; an error page isn't it.
    fn download(url: &str) -> Result<Vec<u8>, Error> {
        let client = reqwest::blocking::Client::builder()
            .user_agent("vale-ls")
            .connect_timeout(Duration::from_secs(30))
            .timeout(Duration::from_secs(600))
            .build()?;

        let resp = client.get(url).send()?.error_for_status()?;
        Ok(resp.bytes()?.to_vec())
    }

    /// `install` downloads version `v` of Vale from `releases`, checks it
    /// against the checksums published with it, and puts it in place.
    fn install(&self, releases: &str, v: &str) -> Result<(), Error> {
        let kind = if self.arch.starts_with("Windows") {
            "zip"
        } else {
            "tar.gz"
        };
        let asset = format!("vale_{}_{}.{}", v, self.arch, kind);

        let sums = Self::download(&format!("{releases}/v{v}/vale_{v}_checksums.txt"))?;
        let Some(want) = Self::checksum_of(&String::from_utf8(sums)?, &asset) else {
            return Err(Error::from(format!(
                "Vale v{} has no build for {}.",
                v, self.arch
            )));
        };

        let archive = Self::download(&format!("{releases}/v{v}/{asset}"))?;
        if format!("{:x}", Sha256::digest(&archive)) != want {
            return Err(Error::from(format!(
                "The download of {asset} doesn't match its checksum."
            )));
        }

        let exe = if kind == "zip" {
            Self::unzip(archive, "vale.exe")?
        } else {
            Self::untar(archive, "vale")?
        };
        self.place(&exe)
    }

    /// `checksum_of` finds a file's SHA-256 in a list of `<sum>  <name>`.
    fn checksum_of(sums: &str, name: &str) -> Option<String> {
        sums.lines().find_map(|line| {
            let (sum, file) = line.split_once(char::is_whitespace)?;
            (file.trim().trim_start_matches('*') == name).then(|| sum.to_lowercase())
        })
    }

    /// The binary is all we need from an archive, so nothing else is written.
    fn untar(archive: Vec<u8>, name: &str) -> Result<Vec<u8>, Error> {
        for entry in Archive::new(GzDecoder::new(Cursor::new(archive))).entries()? {
            let mut entry = entry?;
            if entry.header().entry_type().is_file() && entry.path()?.ends_with(name) {
                let mut exe = Vec::new();
                entry.read_to_end(&mut exe)?;
                return Ok(exe);
            }
        }
        Err(Error::from(format!("The download has no '{name}'.")))
    }

    fn unzip(archive: Vec<u8>, name: &str) -> Result<Vec<u8>, Error> {
        let mut zip = zip::ZipArchive::new(Cursor::new(archive))?;
        let mut exe = Vec::new();
        zip.by_name(name)?.read_to_end(&mut exe)?;
        Ok(exe)
    }

    /// `place` swaps the managed binary for `exe` in one step: a lint may be
    /// running the old one.
    fn place(&self, exe: &[u8]) -> Result<(), Error> {
        std::fs::create_dir_all(&self.managed_bin)?;

        let mut file = NamedTempFile::new_in(&self.managed_bin)?;
        file.write_all(exe)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            file.as_file()
                .set_permissions(std::fs::Permissions::from_mode(0o755))?;
        }

        // Windows won't replace a running binary, but will rename it.
        let old = self.managed_exe.with_extension("old");
        if cfg!(windows) && self.managed_exe.exists() {
            let _ = std::fs::remove_file(&old);
            std::fs::rename(&self.managed_exe, &old)?;
        }
        let placed = file.into_temp_path().persist(&self.managed_exe);
        if placed.is_err() && cfg!(windows) {
            let _ = std::fs::rename(&old, &self.managed_exe);
        }
        placed.map_err(|e| Error::Io(e.error))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version() {
        let mgr = ValeManager::new();

        let out = mgr.newer_version().unwrap();
        assert!(out.is_some());

        let v1 = Version::parse(&out.unwrap()).unwrap();
        assert!(v1 >= Version::parse("2.0.0").unwrap());

        let v2 = Version::parse(&mgr.fetch_version().unwrap()).unwrap();
        assert!(v2 >= Version::parse("2.0.0").unwrap());
    }

    #[test]
    fn errors_parse_past_warnings() {
        let stderr = "W101 'BasedOnStyle' isn't a section option; Vale is ignoring it.\n{\n  \"Line\": 4,\n  \"Path\": \"/a/.vale.ini\",\n  \"Text\": \"msg\",\n  \"Code\": \"E201\",\n  \"Span\": 23\n}\n";
        let err = ValeError::parse(stderr).unwrap();
        assert_eq!((err.line, err.span, err.code.as_str()), (4, 23, "E201"));
        assert!(ValeError::parse("not JSON at all").is_none());
    }

    #[test]
    fn config_args() {
        let mut mgr = ValeManager::new();
        assert!(mgr.config_args("").is_empty());
        assert_eq!(mgr.config_args("/a/.vale.ini"), ["--config=/a/.vale.ini"]);

        mgr.no_global = true;
        assert_eq!(mgr.config_args(""), ["--no-global"]);
        assert_eq!(
            mgr.config_args("/a/.vale.ini"),
            ["--config=/a/.vale.ini", "--no-global"]
        );
    }

    #[test]
    fn custom_exe_is_never_substituted() {
        let dir = tempfile::tempdir().unwrap();
        let exe = dir.path().join("vale");
        std::fs::write(&exe, "").unwrap();

        let mgr = ValeManager::new().pinned_to(Some(exe.clone()));
        assert!(mgr.is_installed());
        assert_eq!(mgr.exe_path(false).unwrap(), exe);

        // A pinned binary that isn't there is an error, not a fall back to
        // the managed or `PATH` copy.
        let missing = dir.path().join("nope");
        let mgr = ValeManager::new().pinned_to(Some(missing.clone()));

        assert!(!mgr.is_installed());
        assert!(mgr.exe_path(false).is_err());
        assert!(mgr
            .exe_path(false)
            .unwrap_err()
            .to_string()
            .contains(missing.to_str().unwrap()));

        // ...and we don't download one it was told not to use.
        assert!(mgr
            .install_or_update()
            .unwrap()
            .contains("skipping install"));
    }

    // Vale exiting before it reads stdin breaks the pipe under a buffer larger
    // than the pipe holds. The child must still be reaped, and its own error
    // is what comes back rather than the broken pipe.
    #[cfg(unix)]
    #[test]
    fn child_is_reaped_when_stdin_breaks() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let pid_file = dir.path().join("pid");
        let exe = dir.path().join("vale");
        std::fs::write(
            &exe,
            format!(
                "#!/bin/sh\necho $$ > '{}'\necho '{{\"Line\":1,\"Path\":\"\",\"Text\":\"boom\",\"Code\":\"E100\",\"Span\":0}}' >&2\nexit 2\n",
                pid_file.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).unwrap();

        let mgr = ValeManager::new().pinned_to(Some(exe));
        let text = "x".repeat(1 << 20);
        let err = mgr
            .run_buffer(text, dir.path().join("a.md"), String::new(), String::new())
            .unwrap_err();

        let pid = std::fs::read_to_string(&pid_file).unwrap();
        let state = Command::new("ps")
            .args(["-o", "stat=", "-p", pid.trim()])
            .output()
            .unwrap();
        let state = String::from_utf8_lossy(&state.stdout);
        assert!(
            !state.trim_start().starts_with('Z'),
            "child {} left as a zombie",
            pid.trim()
        );
        assert!(err.to_string().contains("boom"), "got {}", err);
    }

    #[test]
    fn cwd_falls_back_to_ours() {
        let dir = tempfile::tempdir().unwrap();

        assert_eq!(
            ValeManager::resolve_cwd(dir.path().to_str().unwrap()),
            Some(dir.path().to_path_buf())
        );

        // A client that doesn't send `rootUri` leaves us without a root.
        assert_eq!(ValeManager::resolve_cwd(""), None);
        assert_eq!(ValeManager::resolve_cwd("does-not-exist"), None);
    }

    #[test]
    fn config_paths() {
        let cfg: ValeConfig = serde_json::from_str(
            r#"{"RootINI": "/p/.vale.ini", "Paths": ["/global", "/p/styles"]}"#,
        )
        .unwrap();

        assert_eq!(
            cfg.styles_paths(),
            vec![PathBuf::from("/global"), PathBuf::from("/p/styles")]
        );
    }

    #[test]
    fn config_legacy_styles_path() {
        let cfg: ValeConfig = serde_json::from_str(r#"{"StylesPath": "/p/styles"}"#).unwrap();
        assert_eq!(cfg.styles_paths(), vec![PathBuf::from("/p/styles")]);
    }

    #[test]
    fn config_without_styles() {
        let cfg: ValeConfig = serde_json::from_str("{}").unwrap();
        assert!(cfg.styles_paths().is_empty());
    }

    /// Serves `files` over HTTP, and a 404 for the rest.
    fn serve(files: Vec<(String, Vec<u8>)>) -> String {
        use std::io::{BufRead, BufReader};

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let mut stream = stream.unwrap();
                let lines: Vec<String> = BufReader::new(&stream)
                    .lines()
                    .map(|l| l.unwrap())
                    .take_while(|l| !l.is_empty())
                    .collect();
                let path = lines[0].split(' ').nth(1).unwrap();
                let (status, body) = match files.iter().find(|(name, _)| name == path) {
                    Some((_, body)) => ("200 OK", body.as_slice()),
                    None => ("404 Not Found", b"no such page".as_slice()),
                };
                let head = format!(
                    "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                stream.write_all(head.as_bytes()).unwrap();
                stream.write_all(body).unwrap();
            }
        });
        base
    }

    fn tarball(files: &[(&str, &[u8])]) -> Vec<u8> {
        let mut tar = tar::Builder::new(flate2::write::GzEncoder::new(
            Vec::new(),
            flate2::Compression::fast(),
        ));
        for (name, body) in files {
            let mut header = tar::Header::new_gnu();
            header.set_size(body.len() as u64);
            header.set_mode(0o644);
            tar.append_data(&mut header, name, *body).unwrap();
        }
        tar.into_inner().unwrap().finish().unwrap()
    }

    fn zipball(files: &[(&str, &[u8])]) -> Vec<u8> {
        let mut zip = zip::ZipWriter::new(Cursor::new(Vec::new()));
        for (name, body) in files {
            zip.start_file(*name, zip::write::SimpleFileOptions::default())
                .unwrap();
            zip.write_all(body).unwrap();
        }
        zip.finish().unwrap().into_inner()
    }

    #[test]
    fn an_install_is_checked_and_put_in_place() {
        let tar = tarball(&[("README.md", b"docs"), ("vale", b"new vale")]);
        let zip = zipball(&[("README.md", b"docs"), ("vale.exe", b"new vale")]);
        let sum = |body: &[u8]| format!("{:x}", Sha256::digest(body));

        for (arch, asset, archive, listed, want) in [
            (
                "Linux_64-bit",
                "vale_9.0.0_Linux_64-bit.tar.gz",
                &tar,
                sum(&tar),
                Ok(()),
            ),
            (
                "Windows_64-bit",
                "vale_9.0.0_Windows_64-bit.zip",
                &zip,
                sum(&zip),
                Ok(()),
            ),
            (
                "Linux_64-bit",
                "vale_9.0.0_Linux_64-bit.tar.gz",
                &tar,
                sum(b"something else"),
                Err("doesn't match its checksum"),
            ),
            (
                "Linux_386",
                "vale_9.0.0_Linux_64-bit.tar.gz",
                &tar,
                sum(&tar),
                Err("has no build for Linux_386"),
            ),
        ] {
            let base = serve(vec![
                (
                    "/v9.0.0/vale_9.0.0_checksums.txt".to_string(),
                    format!("{}  other.zip\n{listed}  {asset}\n", sum(b"")).into_bytes(),
                ),
                (format!("/v9.0.0/{asset}"), archive.clone()),
            ]);
            let dir = tempfile::tempdir().unwrap();
            let bin = dir.path().join("vale_bin");
            std::fs::create_dir(&bin).unwrap();
            let mut mgr = ValeManager::new();
            mgr.arch = arch.to_string();
            mgr.managed_exe = bin.join("vale");
            mgr.managed_bin = bin.clone();
            std::fs::write(&mgr.managed_exe, "old vale").unwrap();

            let got = mgr.install(&base, "9.0.0");
            let now = std::fs::read_to_string(&mgr.managed_exe).unwrap();
            match want {
                Ok(()) => {
                    got.unwrap();
                    assert_eq!(now, "new vale");
                    #[cfg(unix)]
                    {
                        use std::os::unix::fs::PermissionsExt;
                        let mode = std::fs::metadata(&mgr.managed_exe).unwrap().permissions();
                        assert_eq!(mode.mode() & 0o777, 0o755);
                    }
                }
                Err(message) => {
                    let err = got.unwrap_err().to_string();
                    assert!(err.contains(message), "{err}");
                    // The one we had is still there.
                    assert_eq!(now, "old vale");
                }
            }
            assert!(!bin.join("README.md").exists());
        }
    }

    #[test]
    fn an_error_page_is_not_a_download() {
        let err = ValeManager::download(&format!("{}/nope", serve(vec![]))).unwrap_err();
        assert!(err.to_string().contains("404"), "{err}");
    }

    #[test]
    fn misspellings_are_told_from_other_actions() {
        for (action, want) in [
            (r#"{"Name": "suggest", "Params": ["spellings"]}"#, true),
            (r#"{"Name": "suggest", "Params": null}"#, true),
            (r#"{"Name": "suggest", "Params": ["script.tengo"]}"#, false),
            (r#"{"Name": "remove", "Params": null}"#, false),
            (r#"{"Name": "", "Params": null}"#, false),
        ] {
            let alert: ValeAlert = serde_json::from_str(&format!(
                r#"{{"Action": {action}, "Check": "", "Match": "x", "Description": "",
                    "Link": "", "Line": 1, "Span": [1, 1], "Severity": "", "Message": ""}}"#
            ))
            .unwrap();
            assert_eq!(alert.is_misspelling(), want, "{action}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_failing_vale_gives_its_reason() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let run = |script: &str| {
            let exe = dir.path().join("vale");
            std::fs::write(&exe, format!("#!/bin/sh\n{script}\n")).unwrap();
            std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).unwrap();
            ValeManager::new().pinned_to(Some(exe))
        };
        let none = String::new;

        let err = run("echo 'bad config' >&2; exit 2").config(none(), none());
        assert_eq!(err.unwrap_err().to_string(), "bad config");

        let err = run("echo '{\"Pattern\": \"\"}'").compile(none(), none(), none());
        assert!(err.unwrap_err().to_string().contains("no pattern"));

        // Neither of these is a version, and neither stops the server.
        for script in ["echo usage", "exit 1"] {
            assert!(run(script).version(false).is_err());
        }
        assert_eq!(
            run("echo 'vale version v3.1.0'").version(false).unwrap(),
            "3.1.0"
        );
    }
}
