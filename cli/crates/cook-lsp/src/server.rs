//! The request handlers: positions in, LSP JSON out.

use crate::index::{line_of, DeclKind, RefKind, Span};
use crate::workspace::{Target, Workspace};
use crate::Callable;
use cook_contracts::registration::RecipeKind;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};

pub const TOKEN_TYPES: [&str; 10] =
    ["namespace", "type", "function", "method", "parameter", "variable", "keyword", "comment", "string", "macro"];
pub const TOKEN_MODIFIERS: [&str; 2] = ["declaration", "defaultLibrary"];

pub fn capabilities() -> Value {
    json!({
        "textDocumentSync": { "openClose": true, "change": 1, "save": { "includeText": false } },
        "definitionProvider": true,
        "referencesProvider": true,
        "hoverProvider": true,
        "documentSymbolProvider": true,
        "completionProvider": { "triggerCharacters": ["<", ":", "."] },
        "semanticTokensProvider": {
            "legend": { "tokenTypes": TOKEN_TYPES, "tokenModifiers": TOKEN_MODIFIERS },
            "full": true
        }
    })
}

/// Editor buffers plus what `cook menu` last said about each Cookfile.
#[derive(Default)]
pub struct State {
    pub docs: HashMap<PathBuf, String>,
    pub registered: HashMap<PathBuf, Result<Vec<Callable>, String>>,
}

// ---------------------------------------------------------------------------
// URIs and positions
// ---------------------------------------------------------------------------

pub fn uri_to_path(uri: &str) -> Option<PathBuf> {
    let raw = uri.strip_prefix("file://")?;
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if let Some(b) = raw.get(i + 1..i + 3).and_then(|h| u8::from_str_radix(h, 16).ok()) {
                out.push(b);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8(out).ok().map(PathBuf::from)
}

pub fn path_to_uri(path: &Path) -> String {
    let mut out = String::from("file://");
    for b in path.to_string_lossy().bytes() {
        if b.is_ascii_alphanumeric() || b"/-_.~".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn line_text(text: &str, line: usize) -> &str {
    text.lines().nth(line).unwrap_or_default()
}

/// LSP columns count UTF-16 code units.
fn utf16_col(line: &str, byte: usize) -> usize {
    line[..byte.min(line.len())].encode_utf16().count()
}

fn byte_col(line: &str, character: usize) -> usize {
    let mut units = 0;
    for (i, c) in line.char_indices() {
        if units >= character {
            return i;
        }
        units += c.len_utf16();
    }
    line.len()
}

fn range(text: &str, span: Span) -> Value {
    let l = line_text(text, span.line);
    json!({
        "start": { "line": span.line, "character": utf16_col(l, span.start) },
        "end": { "line": span.line, "character": utf16_col(l, span.end) }
    })
}

fn position(params: &Value) -> Option<(PathBuf, usize, usize)> {
    let path = uri_to_path(params["textDocument"]["uri"].as_str()?)?;
    let line = params["position"]["line"].as_u64()? as usize;
    let character = params["position"]["character"].as_u64()? as usize;
    Some((path, line, character))
}

// ---------------------------------------------------------------------------
// Diagnostics
// ---------------------------------------------------------------------------

fn diagnostic(text: &str, line: usize, severity: u8, source: &str, message: &str) -> Value {
    let l = line_text(text, line);
    let start = l.len() - l.trim_start().len();
    json!({
        "range": {
            "start": { "line": line, "character": utf16_col(l, start) },
            "end": { "line": line, "character": utf16_col(l, l.len()) }
        },
        "severity": severity,
        "source": source,
        "message": message
    })
}

pub fn diagnostics(state: &State, path: &Path) -> Value {
    let Some(text) = state.docs.get(path) else { return json!([]) };
    if let Err(e) = cook_lang::parse(text) {
        let message = e.to_string();
        let line = line_of(&message).unwrap_or(1).saturating_sub(1);
        return json!([diagnostic(text, line, 1, "cook", &message)]);
    }
    let registered = match state.registered.get(path) {
        None => return json!([]),
        Some(Err(message)) => {
            let line = line_of(message).unwrap_or(1).saturating_sub(1);
            return json!([diagnostic(text, line, 1, "cook register", message)]);
        }
        Some(Ok(registered)) => registered,
    };
    let ws = Workspace::load(path, &state.docs);
    let Some(fi) = ws.file(path) else { return json!([]) };
    let index = &ws.files[fi].index;
    let unknown: Vec<Value> = index
        .refs
        .iter()
        .filter(|r| r.kind == RefKind::Dep)
        // A probe's deps name probes, and module probes (`cc:zlib`) are not
        // in `cook menu`; only recipe and chore deps can be checked.
        .filter(|r| r.owner.is_some_and(|o| index.decls[o].kind != DeclKind::Probe))
        .filter(|r| ws.resolve(fi, r).is_none() && !registered.iter().any(|c| c.name == r.text))
        .map(|r| {
            json!({
                "range": range(text, r.span),
                "severity": 1,
                "source": "cook",
                "message": format!("no recipe or chore named '{}': running this fails with \"recipe not found\"", r.text)
            })
        })
        .collect();
    json!(unknown)
}

// ---------------------------------------------------------------------------
// Navigation
// ---------------------------------------------------------------------------

/// What sits under the cursor.
enum Hit {
    Target(Target),
    /// A name only `cook menu` knows: minted by a module at register time.
    Registered(Callable),
}

fn hit(state: &State, ws: &Workspace, path: &Path, line: usize, character: usize) -> Option<Hit> {
    let fi = ws.file(path)?;
    let f = &ws.files[fi];
    let byte = byte_col(line_text(&f.text, line), character);
    if let Some(r) = f.index.ref_at(line, byte) {
        if let Some(t) = ws.resolve(fi, r) {
            return Some(Hit::Target(t));
        }
        let registered = state.registered.get(path)?.as_ref().ok()?;
        return registered.iter().find(|c| c.name == r.text).cloned().map(Hit::Registered);
    }
    if let Some(span) = f.index.paths.iter().find(|s| s.contains(line, byte)) {
        let import = f.index.decls.iter().position(|d| d.kind == DeclKind::Import && d.span.line == span.line)?;
        return Some(Hit::Target(member_or_decl(ws, fi, import)));
    }
    let decl = f.index.decls.iter().position(|d| d.span.contains(line, byte))?;
    Some(Hit::Target(Target::Decl { file: fi, decl }))
}

fn member_or_decl(ws: &Workspace, file: usize, decl: usize) -> Target {
    let d = ws.decl(file, decl);
    let prefix = format!("{}{}.", ws.files[file].prefix, d.name);
    match ws.files.iter().position(|m| m.prefix == prefix) {
        Some(member) => Target::Member { file: member },
        None => Target::Decl { file, decl },
    }
}

fn location(ws: &Workspace, target: Target) -> Value {
    match target {
        Target::Decl { file, decl } => {
            let f = &ws.files[file];
            json!({ "uri": path_to_uri(&f.path), "range": range(&f.text, f.index.decls[decl].span) })
        }
        Target::Member { file } => json!({
            "uri": path_to_uri(&ws.files[file].path),
            "range": { "start": { "line": 0, "character": 0 }, "end": { "line": 0, "character": 0 } }
        }),
    }
}

/// The register-block line that mints a module recipe: a call to its origin
/// (`cook_pnpm.task(`), preferring the one that names the recipe's last
/// segment (`"build"` for `pnpm:ui:build`).
fn origin_line(text: &str, c: &Callable) -> Option<usize> {
    let origin = c.origin.as_deref()?;
    let call = format!("{origin}(");
    let tail = format!("\"{}\"", c.name.rsplit([':', '.']).next().unwrap_or(&c.name));
    let calls: Vec<(usize, &str)> = text.lines().enumerate().filter(|(_, l)| l.contains(&call)).collect();
    calls.iter().find(|(_, l)| l.contains(&tail)).or(calls.first()).map(|(i, _)| *i)
}

pub fn definition(state: &State, params: &Value) -> Value {
    let Some((path, line, character)) = position(params) else { return Value::Null };
    let ws = Workspace::load(&path, &state.docs);
    match hit(state, &ws, &path, line, character) {
        Some(Hit::Target(t)) => location(&ws, t),
        Some(Hit::Registered(c)) => {
            let text = state.docs.get(&path).map(String::as_str).unwrap_or_default();
            match origin_line(text, &c) {
                Some(l) => json!({
                    "uri": path_to_uri(&path),
                    "range": { "start": { "line": l, "character": 0 }, "end": { "line": l, "character": 0 } }
                }),
                None => Value::Null,
            }
        }
        None => Value::Null,
    }
}

pub fn references(state: &State, params: &Value) -> Value {
    let Some((path, line, character)) = position(params) else { return Value::Null };
    let ws = Workspace::load(&path, &state.docs);
    let Some(Hit::Target(target)) = hit(state, &ws, &path, line, character) else { return json!([]) };
    let mut out: Vec<Value> = ws
        .references(target)
        .into_iter()
        .map(|(fi, r)| json!({ "uri": path_to_uri(&ws.files[fi].path), "range": range(&ws.files[fi].text, r.span) }))
        .collect();
    if params["context"]["includeDeclaration"].as_bool().unwrap_or(false) {
        out.insert(0, location(&ws, target));
    }
    json!(out)
}

fn relative(ws: &Workspace, path: &Path) -> String {
    let root = ws.files[0].path.parent().unwrap_or(Path::new("/"));
    path.strip_prefix(root).unwrap_or(path).display().to_string()
}

pub fn hover(state: &State, params: &Value) -> Value {
    let Some((path, line, character)) = position(params) else { return Value::Null };
    let ws = Workspace::load(&path, &state.docs);
    let markdown = match hit(state, &ws, &path, line, character) {
        Some(Hit::Target(Target::Decl { file, decl })) => {
            let d = ws.decl(file, decl);
            let mut md = match d.kind {
                DeclKind::Param => format!("parameter `{}` of chore `{}`", d.name, d.detail.as_deref().unwrap_or("?")),
                _ => format!("```cook\n{}\n```", d.header),
            };
            if let Some(desc) = &d.description {
                md.push_str(&format!("\n\n{desc}"));
            }
            let f = &ws.files[file];
            md.push_str(&format!("\n\n*{}:{}*", relative(&ws, &f.path), d.span.line + 1));
            md
        }
        Some(Hit::Target(Target::Member { file })) => {
            let f = &ws.files[file];
            let names: Vec<&str> =
                f.index.decls.iter().filter(|d| d.kind.is_callable()).map(|d| d.name.as_str()).collect();
            format!("workspace member `{}`\n\n{}", relative(&ws, &f.path), names.join(" · "))
        }
        Some(Hit::Registered(c)) => {
            let kind = if c.kind == RecipeKind::Chore { "chore" } else { "recipe" };
            let mut md = format!("{kind} `{}`", c.name);
            if let Some(origin) = &c.origin {
                md.push_str(&format!(", minted by `{origin}`"));
            }
            if let Some(desc) = &c.description {
                md.push_str(&format!("\n\n{desc}"));
            }
            md
        }
        None => return Value::Null,
    };
    json!({ "contents": { "kind": "markdown", "value": markdown } })
}

fn symbol_kind(kind: DeclKind) -> u8 {
    match kind {
        DeclKind::Recipe => 12, // Function
        DeclKind::Chore => 6,   // Method
        DeclKind::Probe | DeclKind::Files | DeclKind::Tools => 13, // Variable
        DeclKind::Config => 23, // Struct
        DeclKind::Import | DeclKind::Use => 3, // Namespace
        DeclKind::Param => 26,  // TypeParameter
    }
}

pub fn document_symbols(state: &State, params: &Value) -> Value {
    let Some(path) = params["textDocument"]["uri"].as_str().and_then(uri_to_path) else { return Value::Null };
    let Some(text) = state.docs.get(&path) else { return Value::Null };
    let index = crate::index::index(text);
    let last = text.lines().count().saturating_sub(1);
    let tops: Vec<&crate::index::Decl> = index.decls.iter().filter(|d| d.kind != DeclKind::Param).collect();
    let symbols: Vec<Value> = tops
        .iter()
        .enumerate()
        .map(|(i, d)| {
            // A block runs to the line before the next declaration.
            let end_line = tops.get(i + 1).map_or(last, |n| n.span.line.saturating_sub(1)).max(d.span.line);
            let end_char = utf16_col(line_text(text, end_line), line_text(text, end_line).len());
            let children: Vec<Value> = index
                .decls
                .iter()
                .filter(|p| p.kind == DeclKind::Param && p.detail.as_deref() == Some(&d.name) && d.kind == DeclKind::Chore)
                .map(|p| json!({ "name": p.name, "kind": 26, "range": range(text, p.span), "selectionRange": range(text, p.span) }))
                .collect();
            json!({
                "name": d.name,
                "detail": d.kind.keyword(),
                "kind": symbol_kind(d.kind),
                "range": { "start": { "line": d.span.line, "character": 0 }, "end": { "line": end_line, "character": end_char } },
                "selectionRange": range(text, d.span),
                "children": children
            })
        })
        .collect();
    json!(symbols)
}

pub fn completion(state: &State, params: &Value) -> Value {
    let Some((path, line, character)) = position(params) else { return Value::Null };
    let ws = Workspace::load(&path, &state.docs);
    let Some(fi) = ws.file(&path) else { return json!([]) };
    let f = &ws.files[fi];
    let l = line_text(&f.text, line);
    let before = &l[..byte_col(l, character)];

    let in_sigil = before.rfind("$<").is_some_and(|at| !before[at..].contains('>'));
    let in_deps = !l.starts_with(char::is_whitespace)
        && ["recipe ", "chore ", "probe "].iter().any(|k| l.starts_with(k))
        && before.contains(": ");
    if !in_sigil && !in_deps {
        return json!([]);
    }

    let mut items: Vec<Value> = Vec::new();
    let mut seen = std::collections::BTreeSet::new();
    let mut push = |label: &str, kind: u8, detail: &str, doc: Option<&str>| {
        if seen.insert(label.to_string()) {
            items.push(json!({ "label": label, "kind": kind, "detail": detail, "documentation": doc }));
        }
    };
    for (name, target) in ws.visible_names(fi) {
        let (kind, detail, doc) = match target {
            Target::Decl { file, decl } => {
                let d = ws.decl(file, decl);
                (if d.kind == DeclKind::Chore { 2 } else { 3 }, d.header.clone(), d.description.clone())
            }
            Target::Member { .. } => (9, "workspace member".to_string(), None),
        };
        push(&name, kind, &detail, doc.as_deref());
    }
    if let Some(Ok(registered)) = state.registered.get(&path) {
        for c in registered {
            push(&c.name, 3, c.origin.as_deref().unwrap_or("registered"), c.description.as_deref());
        }
    }
    if in_sigil {
        let owner = f.index.decls.iter().rposition(|d| {
            d.span.line <= line && matches!(d.kind, DeclKind::Recipe | DeclKind::Chore | DeclKind::Probe)
        });
        for p in f.index.params_of(owner) {
            push(&p.name, 6, "chore parameter", None);
        }
        push("in", 14, "the unit's input", None);
        push("out", 14, "the unit's output", None);
    }
    json!(items)
}

// ---------------------------------------------------------------------------
// Semantic tokens
// ---------------------------------------------------------------------------

fn token_type(kind: DeclKind) -> usize {
    let name = match kind {
        DeclKind::Recipe => "function",
        DeclKind::Chore => "method",
        DeclKind::Probe | DeclKind::Files | DeclKind::Tools => "variable",
        DeclKind::Config => "type",
        DeclKind::Import | DeclKind::Use => "namespace",
        DeclKind::Param => "parameter",
    };
    TOKEN_TYPES.iter().position(|t| *t == name).unwrap_or(0)
}

fn type_id(name: &str) -> usize {
    TOKEN_TYPES.iter().position(|t| *t == name).unwrap_or(0)
}

pub fn semantic_tokens(state: &State, params: &Value) -> Value {
    let Some(path) = params["textDocument"]["uri"].as_str().and_then(uri_to_path) else { return Value::Null };
    if !state.docs.contains_key(&path) {
        return Value::Null;
    }
    let ws = Workspace::load(&path, &state.docs);
    let Some(fi) = ws.file(&path) else { return Value::Null };
    let f = &ws.files[fi];
    let registered: &[Callable] = match state.registered.get(&path) {
        Some(Ok(r)) => r,
        _ => &[],
    };

    // (span, type, modifiers bitset)
    let mut tokens: Vec<(Span, usize, u32)> = Vec::new();
    tokens.extend(f.index.keywords.iter().map(|s| (*s, type_id("keyword"), 0)));
    tokens.extend(f.index.comments.iter().map(|s| (*s, type_id("comment"), 0)));
    tokens.extend(f.index.paths.iter().map(|s| (*s, type_id("string"), 0)));
    tokens.extend(f.index.decls.iter().map(|d| (d.span, token_type(d.kind), 1)));
    for r in &f.index.refs {
        let typed = match ws.resolve(fi, r) {
            Some(Target::Decl { file, decl }) => Some((token_type(ws.decl(file, decl).kind), 0)),
            Some(Target::Member { .. }) => Some((type_id("namespace"), 0)),
            None if registered.iter().any(|c| c.name == r.text) => Some((type_id("function"), 2)),
            None if r.kind == RefKind::Sigil => Some((type_id("macro"), 0)),
            None => None,
        };
        if let Some((t, m)) = typed {
            tokens.push((r.span, t, m));
        }
    }
    tokens.sort_by_key(|(s, _, _)| (s.line, s.start));

    let mut data: Vec<usize> = Vec::new();
    let (mut prev_line, mut prev_start, mut prev_end) = (0usize, 0usize, None::<(usize, usize)>);
    for (span, t, m) in tokens {
        if prev_end.is_some_and(|(l, e)| l == span.line && span.start < e) {
            continue; // overlapping tokens are invalid in the protocol
        }
        let l = line_text(&f.text, span.line);
        let start = utf16_col(l, span.start);
        let length = utf16_col(l, span.end) - start;
        let delta_start = if span.line == prev_line { start - prev_start } else { start };
        data.extend([span.line - prev_line, delta_start, length, t, m as usize]);
        prev_line = span.line;
        prev_start = start;
        prev_end = Some((span.line, span.end));
    }
    json!({ "data": data })
}

#[cfg(test)]
#[path = "tests/server_tests.rs"]
mod tests;
