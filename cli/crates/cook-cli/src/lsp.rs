//! `cook lsp`: the language server, plus the registration it cannot do alone.
//!
//! Names a module mints at register time (`cook_pnpm.task` → `pnpm:ui:build`)
//! exist only after register-phase Lua runs. The server asks for them through
//! this registry, which runs `cook menu --output json` as a child process
//! rather than registering in-process: register-phase Lua may print, and
//! stdout here is the protocol stream; a child also takes the Cookfile's
//! directory as its cwd without touching this process's.

use crate::error::CookError;
use crate::pipeline::MenuEntry;
use cook_lsp::Callable;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::Arc;

pub fn cmd_lsp() -> Result<(), CookError> {
    let exe = std::env::current_exe().map_err(|e| CookError::Other(e.to_string()))?;
    let registry: cook_lsp::Registry = Arc::new(move |cookfile: &Path| register(&exe, cookfile));
    let stdin = std::io::BufReader::new(std::io::stdin());
    cook_lsp::serve(stdin, std::io::stdout().lock(), registry).map_err(|e| CookError::Other(e.to_string()))
}

fn register(exe: &Path, cookfile: &Path) -> Result<Vec<Callable>, String> {
    let dir = cookfile.parent().unwrap_or(Path::new("/"));
    let out = Command::new(exe)
        .arg("-f")
        .arg(cookfile)
        .args(["menu", "--output", "json", "--color", "never"])
        .current_dir(dir)
        .stdin(Stdio::null())
        .output()
        .map_err(|e| e.to_string())?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        return Err(err.trim().trim_start_matches("cook: ").to_string());
    }
    parse_menu_json(&out.stdout)
}

/// Read what `cmd_menu` writes under `--output json`.
pub(crate) fn parse_menu_json(stdout: &[u8]) -> Result<Vec<Callable>, String> {
    let entries: Vec<MenuEntry> = serde_json::from_slice(stdout).map_err(|e| e.to_string())?;
    Ok(entries
        .into_iter()
        .map(|e| Callable { name: e.name, kind: e.kind, description: e.description, origin: e.origin })
        .collect())
}
