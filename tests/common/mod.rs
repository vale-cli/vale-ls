//! A client for the server, and a stand-in for Vale.
#![allow(dead_code)]

use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::mpsc::{channel, Receiver};
use std::time::Duration;

use serde_json::{json, Value};

pub struct Server {
    pub child: Child,
    stdin: ChildStdin,
    messages: Receiver<Value>,
    next: u64,
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Server {
    pub fn start(vale: &Path, root: &Path) -> Self {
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
            messages: read(BufReader::new(child.stdout.take().unwrap())),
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

    pub fn write(&mut self, msg: Value) {
        let body = msg.to_string();
        write!(self.stdin, "Content-Length: {}\r\n\r\n{}", body.len(), body).unwrap();
        self.stdin.flush().unwrap();
    }

    pub fn tell(&mut self, method: &str, params: Value) {
        self.write(json!({"jsonrpc": "2.0", "method": method, "params": params}));
    }

    pub fn ask(&mut self, method: &str, params: Value) -> Value {
        self.next += 1;
        let id = self.next;
        self.write(json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}));
        self.until(|msg| msg["id"] == id && msg.get("method").is_none())["result"].clone()
    }

    /// Reads messages until one is `done`, which it has to be before long.
    pub fn until(&mut self, done: impl Fn(&Value) -> bool) -> Value {
        loop {
            let msg = self.messages.recv_timeout(Duration::from_secs(20));
            let msg = msg.expect("the server stopped, or has nothing to say");
            if done(&msg) {
                return msg;
            }
        }
    }
}

/// Reads messages as they arrive, until the server closes its output.
fn read(mut stdout: BufReader<ChildStdout>) -> Receiver<Value> {
    let (send, receive) = channel();
    std::thread::spawn(move || loop {
        let mut len = 0;
        loop {
            let mut line = String::new();
            if stdout.read_line(&mut line).unwrap_or(0) == 0 {
                return;
            }
            if line == "\r\n" {
                break;
            }
            if let Some(n) = line.to_lowercase().strip_prefix("content-length:") {
                len = n.trim().parse().unwrap();
            }
        }
        let mut body = vec![0; len];
        if stdout.read_exact(&mut body).is_err()
            || send.send(serde_json::from_slice(&body).unwrap()).is_err()
        {
            return;
        }
    });
    receive
}

pub fn uri(path: &Path) -> String {
    format!("file://{}", path.display())
}

pub fn fake_vale(dir: &Path, script: &str) -> std::path::PathBuf {
    let exe = dir.join("vale");
    std::fs::write(&exe, format!("#!/bin/sh\n{script}\n")).unwrap();
    std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).unwrap();
    exe
}
