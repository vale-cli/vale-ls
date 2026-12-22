//! Fixes as an editor gets them: a document is opened over LSP, and the edits
//! the server offers are applied to its text. Vale is a stand-in that prints
//! a canned alert, and for `fix`, a canned answer.
#![cfg(unix)]

use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

use serde_json::{json, Value};

struct Server {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    next: u64,
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Server {
    fn start(vale: &Path, root: &Path) -> Self {
        let mut child = Command::new(env!("CARGO_BIN_EXE_vale-ls"))
            .arg("--vale-binary")
            .arg(vale)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let mut server = Server {
            stdin: child.stdin.take().unwrap(),
            stdout: BufReader::new(child.stdout.take().unwrap()),
            child,
            next: 0,
        };
        server.ask(
            "initialize",
            json!({"capabilities": {}, "processId": null, "rootUri": uri(root)}),
        );
        server.tell("initialized", json!({}));
        server
    }

    fn write(&mut self, msg: Value) {
        let body = msg.to_string();
        write!(self.stdin, "Content-Length: {}\r\n\r\n{}", body.len(), body).unwrap();
        self.stdin.flush().unwrap();
    }

    fn tell(&mut self, method: &str, params: Value) {
        self.write(json!({"jsonrpc": "2.0", "method": method, "params": params}));
    }

    fn ask(&mut self, method: &str, params: Value) -> Value {
        self.next += 1;
        let id = self.next;
        self.write(json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}));
        self.until(|msg| msg["id"] == id && msg.get("method").is_none())["result"].clone()
    }

    fn until(&mut self, done: impl Fn(&Value) -> bool) -> Value {
        loop {
            let mut len = 0;
            loop {
                let mut line = String::new();
                let read = self.stdout.read_line(&mut line).unwrap();
                assert!(read > 0, "the server stopped");
                if line == "\r\n" {
                    break;
                }
                if let Some(n) = line.to_lowercase().strip_prefix("content-length:") {
                    len = n.trim().parse().unwrap();
                }
            }
            let mut body = vec![0; len];
            self.stdout.read_exact(&mut body).unwrap();
            let msg: Value = serde_json::from_slice(&body).unwrap();
            if done(&msg) {
                return msg;
            }
        }
    }
}

fn uri(path: &Path) -> String {
    format!("file://{}", path.display())
}

fn fake_vale(dir: &Path, script: &str) -> std::path::PathBuf {
    let exe = dir.join("vale");
    std::fs::write(&exe, format!("#!/bin/sh\n{script}\n")).unwrap();
    std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).unwrap();
    exe
}

/// Applies an edit as an editor does: columns are UTF-16 units.
fn apply(text: &str, edit: &Value) -> String {
    let offset = |p: &Value| {
        let (line, column) = (
            p["line"].as_u64().unwrap(),
            p["character"].as_u64().unwrap(),
        );
        let before: usize = text
            .split_inclusive('\n')
            .take(line as usize)
            .map(|l| l.encode_utf16().count())
            .sum();
        before + column as usize
    };
    let units: Vec<u16> = text.encode_utf16().collect();
    let mut out = units[..offset(&edit["range"]["start"])].to_vec();
    out.extend(edit["newText"].as_str().unwrap().encode_utf16());
    out.extend(&units[offset(&edit["range"]["end"])..]);
    String::from_utf16(&out).unwrap()
}

/// What `text` becomes once the server's fix for `alert` is applied, or
/// `None` when it offers none. `vale fix` answers only when what it is given
/// still holds `needs`.
fn fixed(text: &str, alert: Value, fix: &str, needs: &str) -> Option<String> {
    let dir = tempfile::tempdir().unwrap();
    let doc = dir.path().join("a.md");
    std::fs::write(&doc, text).unwrap();
    let alerts = json!({ doc.to_str().unwrap(): [alert] }).to_string();
    std::fs::write(dir.path().join("alerts"), alerts).unwrap();
    let answer = json!({"suggestions": [fix], "error": ""}).to_string();
    std::fs::write(dir.path().join("answer"), answer).unwrap();

    let here = dir.path().display();
    let vale = fake_vale(
        dir.path(),
        &format!(
            "for last; do :; done\ncase \"$*\" in\n*' fix '*|'fix '*) \
             grep -q '{needs}' \"$last\" && cat '{here}/answer' ;;\n\
             *) cat '{here}/alerts' ;;\nesac"
        ),
    );

    let mut server = Server::start(&vale, dir.path());
    server.tell(
        "textDocument/didOpen",
        json!({"textDocument": {"uri": uri(&doc), "languageId": "markdown", "version": 1, "text": text}}),
    );
    let published = server.until(|m| m["method"] == "textDocument/publishDiagnostics");
    let diagnostics = &published["params"]["diagnostics"];
    let actions = server.ask(
        "textDocument/codeAction",
        json!({"textDocument": {"uri": uri(&doc)}, "range": diagnostics[0]["range"],
               "context": {"diagnostics": diagnostics}}),
    );
    let edits = &actions.get(0)?["edit"]["changes"][uri(&doc)];
    Some(apply(text, &edits[0]))
}

fn alert(action: Value, span: [u64; 2], matched: &str) -> Value {
    json!({"Action": action, "Span": span, "Check": "T.R", "Description": "", "Link": "",
           "Message": "m", "Severity": "error", "Match": matched, "Line": 1, "Groups": ["foo", "bar"]})
}

#[test]
fn edits_land_where_they_should() {
    let remove = json!({"Name": "remove", "Params": null});
    let exact = json!({"Name": "remove", "Params": null, "Exact": true});
    let replace = json!({"Name": "replace", "Params": ["$2 $1"]});

    for (text, alert, fix, want) in [
        (
            "a very good one\n",
            alert(remove.clone(), [3, 6], "very"),
            "",
            Some("a good one\n"),
        ),
        (
            "Wait... what\n",
            alert(remove.clone(), [5, 7], "..."),
            "",
            Some("Wait what\n"),
        ),
        (
            "a very good one\n",
            alert(exact, [3, 6], "very"),
            "",
            Some("a  good one\n"),
        ),
        (
            "use foo bar here\n",
            alert(replace.clone(), [5, 11], "foo bar"),
            "bar foo",
            Some("use bar foo here\n"),
        ),
        (
            "🎉🎉 use in order to win\n",
            alert(replace.clone(), [8, 18], "in order to"),
            "to",
            Some("🎉🎉 use to win\n"),
        ),
        (
            "do it in order\nto win\n",
            alert(replace.clone(), [7, 17], "in order\nto"),
            "to",
            Some("do it to win\n"),
        ),
        (
            "do it in order\r\nto win\r\n",
            alert(replace.clone(), [7, 17], "in order\nto"),
            "to",
            Some("do it to win\r\n"),
        ),
        // The text isn't the match: there is nothing safe to replace.
        (
            "> in order\n> to win\n",
            alert(replace, [3, 13], "in order\nto"),
            "to",
            None,
        ),
    ] {
        assert_eq!(
            fixed(text, alert, fix, "\"Groups\"").as_deref(),
            want,
            "{text:?}"
        );
    }
}

#[test]
fn a_cursor_past_the_text_does_not_stop_the_server() {
    let dir = tempfile::tempdir().unwrap();
    let vale = fake_vale(dir.path(), "echo '{}'");
    let ini = dir.path().join(".vale.ini");
    let text = "MinAlertLevel = error\n";
    std::fs::write(&ini, text).unwrap();

    let mut server = Server::start(&vale, dir.path());
    server.tell(
        "textDocument/didOpen",
        json!({"textDocument": {"uri": uri(&ini), "languageId": "ini", "version": 1, "text": text}}),
    );
    server.until(|m| m["method"] == "textDocument/publishDiagnostics");
    let at = |line: u64| json!({"textDocument": {"uri": uri(&ini)}, "position": {"line": line, "character": 0}});
    for method in ["textDocument/hover", "textDocument/completion"] {
        for line in [1, 99] {
            server.ask(method, at(line));
        }
    }
    assert!(server.ask("textDocument/hover", at(0)).is_object());
}

#[test]
fn a_failed_sync_says_so() {
    for (script, want) in [
        ("exit 0", "Successfully synced"),
        ("echo '{\"Line\":0,\"Path\":\"\",\"Text\":\"no route\",\"Code\":\"E103\",\"Span\":0}' >&2; exit 2", "no route"),
        ("echo 'plain words' >&2; exit 2", "plain words"),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let mut server = Server::start(&fake_vale(dir.path(), script), dir.path());
        server.tell("$/noop", json!({}));
        server.write(json!({"jsonrpc": "2.0", "id": 90, "method": "workspace/executeCommand",
            "params": {"command": "cli.sync", "arguments": []}}));
        let shown = server.until(|m| m["method"] == "window/showMessage");
        let message = shown["params"]["message"].as_str().unwrap();
        assert!(message.contains(want), "{message:?} lacks {want:?}");
    }
}
