//! What the server does as documents are opened, edited, and closed, with a
//! stand-in for Vale.
#![cfg(unix)]

mod common;

use std::path::Path;
use std::time::{Duration, Instant};

use common::{fake_vale, uri, Server};
use serde_json::{json, Value};

fn open(server: &mut Server, path: &Path, text: &str) {
    std::fs::write(path, text).unwrap();
    server.tell(
        "textDocument/didOpen",
        json!({"textDocument": {"uri": uri(path), "languageId": "x", "version": 1, "text": text}}),
    );
}

fn change(server: &mut Server, path: &Path, version: i32, changes: Value) {
    server.tell(
        "textDocument/didChange",
        json!({"textDocument": {"uri": uri(path), "version": version}, "contentChanges": changes}),
    );
}

fn at(path: &Path, line: u32, character: u32) -> Value {
    json!({"textDocument": {"uri": uri(path)}, "position": {"line": line, "character": character}})
}

fn alert(check: &str, action: Value, suggestions: Value) -> Value {
    json!({"Action": action, "Suggestions": suggestions, "Span": [1, 3], "Check": check,
           "Description": "", "Link": "", "Message": check, "Severity": "error", "Match": "teh",
           "Line": 1})
}

fn published(server: &mut Server, path: &Path) -> Value {
    let doc = uri(path);
    server.until(|m| {
        m["method"] == "textDocument/publishDiagnostics" && m["params"]["uri"] == doc.as_str()
    })["params"]["diagnostics"]
        .clone()
}

#[test]
fn closing_a_document_clears_it() {
    let dir = tempfile::tempdir().unwrap();
    let doc = dir.path().join("a.md");
    let alerts = json!({"a.md": [alert("T.R", json!({"Name": "", "Params": null}), json!([]))]});
    let vale = fake_vale(
        dir.path(),
        &format!("[ -e slow ] && sleep 1\necho '{alerts}'"),
    );
    let mut server = Server::start(&vale, dir.path());

    open(&mut server, &doc, "teh\n");
    assert_eq!(published(&mut server, &doc).as_array().unwrap().len(), 1);
    let close = json!({"textDocument": {"uri": uri(&doc)}});
    server.tell("textDocument/didClose", close.clone());
    assert_eq!(published(&mut server, &doc), json!([]));

    // A lint that ends after its document is closed has nowhere to go.
    std::fs::write(dir.path().join("slow"), "").unwrap();
    open(&mut server, &doc, "teh\n");
    std::thread::sleep(Duration::from_millis(300));
    server.tell("textDocument/didClose", close);
    assert_eq!(published(&mut server, &doc), json!([]));
    std::thread::sleep(Duration::from_millis(1200));
    std::fs::remove_file(dir.path().join("slow")).unwrap();

    let other = dir.path().join("b.md");
    open(&mut server, &other, "teh\n");
    let next = server.until(|m| m["method"] == "textDocument/publishDiagnostics");
    assert_eq!(next["params"]["uri"], uri(&other).as_str());
}

#[test]
fn an_older_lint_does_not_replace_a_newer_one() {
    let dir = tempfile::tempdir().unwrap();
    let doc = dir.path().join("a.md");
    let of = |check| json!({"a": [alert(check, json!({"Name": "", "Params": null}), json!([]))]});
    let vale = fake_vale(
        dir.path(),
        &format!(
            "case \"$*\" in *--path=*) cat >/dev/null; echo '{}' ;; *) sleep 2; echo '{}' ;; esac",
            of("Buffer"),
            of("File")
        ),
    );
    let mut server = Server::start(&vale, dir.path());

    open(&mut server, &doc, "teh\n");
    std::thread::sleep(Duration::from_millis(200));
    // The last of several changes is the text there is now.
    change(
        &mut server,
        &doc,
        2,
        json!([{"text": "none"}, {"text": "🎉"}, {"text": "teh cat\n"}]),
    );
    let first = published(&mut server, &doc);
    assert_eq!(first[0]["message"], "Buffer");
    assert_eq!(first[0]["range"]["end"]["character"], 3);

    std::thread::sleep(Duration::from_millis(2200));
    change(&mut server, &doc, 3, json!([{"text": "teh\n"}]));
    assert_eq!(published(&mut server, &doc)[0]["message"], "Buffer");
}

#[test]
fn a_change_of_nothing_is_ignored() {
    let dir = tempfile::tempdir().unwrap();
    let doc = dir.path().join(".vale.ini");
    let mut server = Server::start(&fake_vale(dir.path(), "echo '{}'"), dir.path());

    open(&mut server, &doc, "Vocab = X\n");
    change(&mut server, &doc, 2, json!([]));
    assert!(server.ask("textDocument/hover", at(&doc, 0, 0)).is_object());
}

#[test]
fn a_slow_vale_does_not_hold_up_the_editor() {
    let dir = tempfile::tempdir().unwrap();
    let vale = fake_vale(dir.path(), "sleep 3; echo '{}'");
    let mut server = Server::start(&vale, dir.path());

    // More than the server handles at a time, all still running.
    for i in 0..8 {
        open(&mut server, &dir.path().join(format!("{i}.md")), "teh\n");
    }
    let ini = dir.path().join(".vale.ini");
    open(&mut server, &ini, "Vocab = X\n");

    let start = Instant::now();
    assert!(server.ask("textDocument/hover", at(&ini, 0, 2)).is_object());
    assert!(start.elapsed() < Duration::from_secs(2));
}

#[test]
fn rules_are_supported_under_either_extension() {
    let dir = tempfile::tempdir().unwrap();
    let style = dir.path().join("my styles").join("Mine");
    std::fs::create_dir_all(&style).unwrap();
    let config = json!({"Paths": [dir.path().join("my styles")]});
    let vale = fake_vale(
        dir.path(),
        &format!("case \"$*\" in *ls-config*) echo '{config}' ;; *) echo '{{}}' ;; esac"),
    );
    let mut server = Server::start(&vale, dir.path());
    let encoded = |path: &Path| uri(path).replace(' ', "%20");

    for name in ["A.yml", "B.yaml"] {
        let rule = style.join(name);
        let text = "extends: existence\nmessage: see https://a.b/c\n\
                    link: \"https://a.b/c\" # 🎉\nlevel: \ntokens: [x]\n";
        std::fs::write(&rule, text).unwrap();
        let doc = json!({"uri": encoded(&rule)});
        server.tell(
            "textDocument/didOpen",
            json!({"textDocument": {"uri": encoded(&rule), "languageId": "yaml", "version": 1, "text": text}}),
        );

        let place = |line| json!({"textDocument": doc, "position": {"line": line, "character": 2}});
        let hover = server.ask("textDocument/hover", place(4));
        assert!(hover.is_object(), "{name}");
        let levels = server.ask("textDocument/completion", place(3));
        assert_eq!(levels.as_array().unwrap().len(), 3, "{name}");
        let links = server.ask("textDocument/documentLink", json!({"textDocument": doc}));
        assert_eq!(links[0]["target"], "https://a.b/c", "{name}");
        assert_eq!(
            links[0]["range"],
            json!({"start": {"line": 2, "character": 7}, "end": {"line": 2, "character": 20}})
        );
    }

    // A rule with no link has none, and that's no error to show.
    let rule = style.join("C.yml");
    let text = "extends: existence\n";
    std::fs::write(&rule, text).unwrap();
    server.tell(
        "textDocument/didOpen",
        json!({"textDocument": {"uri": encoded(&rule), "languageId": "yaml", "version": 1, "text": text}}),
    );
    server.write(
        json!({"jsonrpc": "2.0", "id": 90, "method": "textDocument/documentLink",
        "params": {"textDocument": {"uri": encoded(&rule)}}}),
    );
    let next = server.until(|m| m["id"] == 90 || m["method"] == "window/showMessage");
    assert_eq!(next["result"], Value::Null);
    assert!(next.get("method").is_none(), "{next}");
}

#[test]
fn compiling_nothing_says_so() {
    let dir = tempfile::tempdir().unwrap();
    let vale = fake_vale(dir.path(), "echo '{\"Pattern\": \"\"}'");
    let mut server = Server::start(&vale, dir.path());

    for (arguments, want) in [
        (json!([]), "Expected the URI"),
        (json!([1]), "Expected the URI"),
        (json!(["nope"]), "Expected the URI"),
        (json!(["untitled:a"]), "Expected the URI"),
        (json!(["file:///a/README"]), "Only YAML"),
        (json!(["file:///a/Spelling.yaml"]), "no pattern"),
    ] {
        server.write(
            json!({"jsonrpc": "2.0", "id": 90, "method": "workspace/executeCommand",
            "params": {"command": "cli.compile", "arguments": arguments}}),
        );
        let shown = server.until(|m| m["method"] == "window/showMessage");
        let message = shown["params"]["message"].as_str().unwrap();
        assert!(message.contains(want), "{arguments}: {message}");
    }
}

#[test]
fn fixes_come_from_the_alert_when_it_has_them() {
    let dir = tempfile::tempdir().unwrap();
    let doc = dir.path().join("a.md");
    let alerts = json!({"a.md": [
        alert("Known", json!({"Name": "replace", "Params": ["the"]}), json!(["the"])),
        alert("Bare", json!({"Name": "suggest", "Params": null}), json!([])),
    ]});
    let vale = fake_vale(
        dir.path(),
        &format!(
            "here='{}'\ncase \"$1\" in\nfix) echo x >>\"$here/calls\"; \
             echo '{{\"suggestions\": [\"ten\"], \"error\": \"\"}}' ;;\n\
             ls-config) echo '{{\"Vocab\": [\"Mine\"]}}' ;;\n*) echo '{alerts}' ;;\nesac",
            dir.path().display()
        ),
    );
    let mut server = Server::start(&vale, dir.path());

    open(&mut server, &doc, "teh cat\n");
    let diagnostics = published(&mut server, &doc);
    let actions = server.ask(
        "textDocument/codeAction",
        json!({"textDocument": {"uri": uri(&doc)}, "range": diagnostics[0]["range"],
               "context": {"diagnostics": diagnostics}}),
    );
    let titles: Vec<_> = actions
        .as_array()
        .unwrap()
        .iter()
        .map(|a| a["title"].as_str().unwrap())
        .collect();
    assert_eq!(
        titles,
        [
            "Replace with ‘the’",
            "Add 'teh' to the 'Mine' vocabulary",
            "Replace with ‘ten’"
        ]
    );

    // Only the misspelling took another run of Vale.
    let calls = std::fs::read_to_string(dir.path().join("calls")).unwrap();
    assert_eq!(calls.lines().count(), 1);
}
