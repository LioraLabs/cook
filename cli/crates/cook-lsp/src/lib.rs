pub mod index;
pub mod rpc;
pub mod server;
pub mod workspace;

use cook_contracts::registration::RecipeKind;
use serde_json::{json, Value};
use std::io::{self, BufRead, Write};
use std::path::{Path, PathBuf};
use std::sync::{mpsc, Arc};

/// One name the register phase produced, as `cook menu` lists it.
#[derive(Debug, Clone, PartialEq)]
pub struct Callable {
    pub name: String,
    pub kind: RecipeKind,
    pub description: Option<String>,
    /// The module function that minted it (`cook_pnpm.task`), if it said.
    pub origin: Option<String>,
}

/// Registers the workspace a Cookfile belongs to and lists its names, as that
/// Cookfile would write them. Supplied by the caller: registration runs Lua
/// and modules, and how to do that safely is the CLI's business, not this
/// crate's.
pub type Registry = Arc<dyn Fn(&Path) -> Result<Vec<Callable>, String> + Send + Sync>;

enum Event {
    Message(Value),
    Registered(PathBuf, u64, Result<Vec<Callable>, String>),
    Closed,
}

/// Serve the language server protocol until the client says `exit` or closes
/// the input.
pub fn serve(input: impl BufRead + Send + 'static, mut output: impl Write, registry: Registry) -> io::Result<()> {
    let (tx, rx) = mpsc::channel();
    let reader = tx.clone();
    std::thread::spawn(move || {
        let mut input = input;
        while let Ok(Some(message)) = rpc::read(&mut input) {
            if reader.send(Event::Message(message)).is_err() {
                return;
            }
        }
        let _ = reader.send(Event::Closed);
    });

    let mut state = server::State::default();
    let mut generation: std::collections::HashMap<PathBuf, u64> = Default::default();

    let publish = |output: &mut dyn Write, state: &server::State, path: &Path| {
        let diagnostics = server::diagnostics(state, path);
        let note = json!({
            "jsonrpc": "2.0",
            "method": "textDocument/publishDiagnostics",
            "params": { "uri": server::path_to_uri(path), "diagnostics": diagnostics }
        });
        rpc::write(&mut *output, &note)
    };

    for event in rx {
        let message = match event {
            Event::Closed => return Ok(()),
            Event::Registered(path, gen, result) => {
                if generation.get(&path) == Some(&gen) && state.docs.contains_key(&path) {
                    state.registered.insert(path.clone(), result);
                    publish(&mut output, &state, &path)?;
                }
                continue;
            }
            Event::Message(m) => m,
        };
        let method = message["method"].as_str().unwrap_or_default();
        let params = &message["params"];
        let doc_path = || params["textDocument"]["uri"].as_str().and_then(server::uri_to_path);

        // Notifications.
        match method {
            "exit" => return Ok(()),
            "textDocument/didOpen" | "textDocument/didChange" | "textDocument/didSave" | "textDocument/didClose" => {
                let Some(path) = doc_path() else { continue };
                match method {
                    "textDocument/didOpen" => {
                        let text = params["textDocument"]["text"].as_str().unwrap_or_default();
                        state.docs.insert(path.clone(), text.to_string());
                    }
                    "textDocument/didChange" => {
                        // Full sync: the last change is the whole document.
                        if let Some(text) = params["contentChanges"].as_array().and_then(|c| c.last()) {
                            state.docs.insert(path.clone(), text["text"].as_str().unwrap_or_default().to_string());
                        }
                    }
                    "textDocument/didClose" => {
                        state.docs.remove(&path);
                        state.registered.remove(&path);
                        rpc::write(
                            &mut output,
                            &json!({ "jsonrpc": "2.0", "method": "textDocument/publishDiagnostics",
                                     "params": { "uri": server::path_to_uri(&path), "diagnostics": [] } }),
                        )?;
                        continue;
                    }
                    _ => {}
                }
                // Registration reads the disk, so it reruns when the disk changes.
                if method != "textDocument/didChange" {
                    let gen = generation.entry(path.clone()).or_default();
                    *gen += 1;
                    let (gen, path2, tx, registry) = (*gen, path.clone(), tx.clone(), registry.clone());
                    std::thread::spawn(move || {
                        let result = registry(&path2);
                        let _ = tx.send(Event::Registered(path2, gen, result));
                    });
                }
                publish(&mut output, &state, &path)?;
                continue;
            }
            _ => {}
        }

        // Requests.
        let Some(id) = message.get("id").cloned() else { continue };
        let result = match method {
            "initialize" => Ok(json!({
                "capabilities": server::capabilities(),
                "serverInfo": { "name": "cook-lsp" }
            })),
            "shutdown" => Ok(Value::Null),
            "textDocument/definition" => Ok(server::definition(&state, params)),
            "textDocument/references" => Ok(server::references(&state, params)),
            "textDocument/hover" => Ok(server::hover(&state, params)),
            "textDocument/documentSymbol" => Ok(server::document_symbols(&state, params)),
            "textDocument/completion" => Ok(server::completion(&state, params)),
            "textDocument/semanticTokens/full" => Ok(server::semantic_tokens(&state, params)),
            _ => Err(json!({ "code": -32601, "message": format!("unhandled method {method}") })),
        };
        let reply = match result {
            Ok(result) => json!({ "jsonrpc": "2.0", "id": id, "result": result }),
            Err(error) => json!({ "jsonrpc": "2.0", "id": id, "error": error }),
        };
        rpc::write(&mut output, &reply)?;
    }
    Ok(())
}
