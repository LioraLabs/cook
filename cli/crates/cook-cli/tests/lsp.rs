//! `cook lsp` driven over stdio the way an editor drives it.

use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::Path;
use std::process::{ChildStdout, Command, Stdio};

fn send(stdin: &mut impl Write, message: Value) {
    let body = message.to_string();
    write!(stdin, "Content-Length: {}\r\n\r\n{body}", body.len()).unwrap();
    stdin.flush().unwrap();
}

fn recv(out: &mut BufReader<ChildStdout>) -> Value {
    let mut length = 0;
    loop {
        let mut line = String::new();
        assert!(out.read_line(&mut line).unwrap() > 0, "server closed its output");
        let line = line.trim();
        if line.is_empty() {
            break;
        }
        if let Some(v) = line.strip_prefix("Content-Length:") {
            length = v.trim().parse().unwrap();
        }
    }
    let mut body = vec![0; length];
    out.read_exact(&mut body).unwrap();
    serde_json::from_slice(&body).unwrap()
}

/// Read until the reply to `id`, collecting diagnostics published on the way.
fn reply(out: &mut BufReader<ChildStdout>, id: u64, diagnostics: &mut Vec<Value>) -> Value {
    loop {
        let m = recv(out);
        if m["id"] == id {
            return m["result"].clone();
        }
        if m["method"] == "textDocument/publishDiagnostics" {
            diagnostics.push(m["params"]["diagnostics"].clone());
        }
    }
}

fn uri(p: &Path) -> String {
    format!("file://{}", p.display())
}

#[test]
fn an_editor_session_gets_diagnostics_definitions_and_module_recipes() {
    let tmp = tempfile::TempDir::new().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    std::fs::create_dir(root.join("web")).unwrap();
    std::fs::write(root.join("web/Cookfile"), "recipe site\n    cook \"s.txt\" { echo s > $<out> }\n").unwrap();
    let text = "import web ./web\n\nregister\n    cook.recipe(\"minted\", {}, function() end)\n\n\
                recipe app: web.site minted nope\n    cook \"a.txt\" { cat $<web.site> > $<out> }\n";
    std::fs::write(root.join("Cookfile"), text).unwrap();

    let mut child = Command::new(env!("CARGO_BIN_EXE_cook"))
        .arg("lsp")
        .current_dir("/")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let mut out = BufReader::new(child.stdout.take().unwrap());
    let mut diagnostics = Vec::new();
    let file = uri(&root.join("Cookfile"));

    send(&mut stdin, json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": { "capabilities": {} } }));
    let init = reply(&mut out, 1, &mut diagnostics);
    assert_eq!(init["capabilities"]["definitionProvider"], true);
    send(&mut stdin, json!({ "jsonrpc": "2.0", "method": "textDocument/didOpen",
        "params": { "textDocument": { "uri": file, "languageId": "cook", "version": 1, "text": text } } }));

    // Registration answers asynchronously; only then is `nope` known to be unknown
    // while `minted` (a register-block recipe) is not.
    let unknown = loop {
        let m = recv(&mut out);
        let d = &m["params"]["diagnostics"];
        if d.as_array().is_some_and(|d| !d.is_empty()) {
            break d.clone();
        }
    };
    assert_eq!(unknown.as_array().unwrap().len(), 1, "{unknown}");
    assert!(unknown[0]["message"].as_str().unwrap().contains("'nope'"), "{unknown}");
    assert_eq!(unknown[0]["range"]["start"], json!({ "line": 5, "character": 28 }));

    let at = |id: u64, method: &str, line: u64, character: u64| {
        json!({ "jsonrpc": "2.0", "id": id, "method": method,
            "params": { "textDocument": { "uri": file }, "position": { "line": line, "character": character } } })
    };
    send(&mut stdin, at(2, "textDocument/definition", 5, 15));
    let def = reply(&mut out, 2, &mut diagnostics);
    assert_eq!(def["uri"], uri(&root.join("web/Cookfile")));
    assert_eq!(def["range"]["start"], json!({ "line": 0, "character": 7 }));

    send(&mut stdin, at(3, "textDocument/definition", 6, 26));
    assert_eq!(reply(&mut out, 3, &mut diagnostics)["uri"], uri(&root.join("web/Cookfile")), "a sigil resolves too");

    send(&mut stdin, json!({ "jsonrpc": "2.0", "id": 4, "method": "shutdown" }));
    reply(&mut out, 4, &mut diagnostics);
    send(&mut stdin, json!({ "jsonrpc": "2.0", "method": "exit" }));
    assert!(child.wait().unwrap().success());
}
