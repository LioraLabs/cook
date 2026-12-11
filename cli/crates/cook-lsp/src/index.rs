//! One Cookfile's names and where they sit: the pure half of the server.
//!
//! Structure comes from `cook_lang::lexer::tokenize`, so a name is a recipe
//! because the reference lexer says so. The lexer reports lines, not columns,
//! so each name it returns is then *located* on its line's text. Locating
//! never decides what a token is; it only finds where the lexer's answer is.

use cook_lang::lexer::{tokenize, Located, Token};

/// A byte range on one 0-based line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Span {
    pub line: usize,
    pub start: usize,
    pub end: usize,
}

impl Span {
    pub fn contains(&self, line: usize, byte: usize) -> bool {
        self.line == line && self.start <= byte && byte <= self.end
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeclKind {
    Recipe,
    Chore,
    Probe,
    Files,
    Tools,
    Config,
    Import,
    Use,
    Param,
}

impl DeclKind {
    pub fn keyword(self) -> &'static str {
        match self {
            DeclKind::Recipe => "recipe",
            DeclKind::Chore => "chore",
            DeclKind::Probe => "probe",
            DeclKind::Files => "files",
            DeclKind::Tools => "tools",
            DeclKind::Config => "config",
            DeclKind::Import => "import",
            DeclKind::Use => "use",
            DeclKind::Param => "parameter",
        }
    }

    /// Names other Cookfiles can reach as `alias.name`, and deps can name.
    pub fn is_callable(self) -> bool {
        matches!(
            self,
            DeclKind::Recipe | DeclKind::Chore | DeclKind::Probe | DeclKind::Files | DeclKind::Tools
        )
    }
}

#[derive(Debug, Clone)]
pub struct Decl {
    pub name: String,
    pub kind: DeclKind,
    pub span: Span,
    /// The header line as written, trimmed.
    pub header: String,
    pub description: Option<String>,
    /// For an import: the path as written. For a param: the chore it belongs to.
    pub detail: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RefKind {
    /// A name in a `recipe`/`chore`/`probe` header's dependency list.
    Dep,
    /// A `$<...>` placeholder; `span` covers the whole `$<...>`.
    Sigil,
}

#[derive(Debug, Clone)]
pub struct Ref {
    /// For a dep, the name. For a sigil, the IDENT between `$<` and `>`.
    pub text: String,
    pub kind: RefKind,
    pub span: Span,
    /// Index into `decls` of the header this line sits under.
    pub owner: Option<usize>,
}

#[derive(Debug, Clone, Default)]
pub struct FileIndex {
    pub decls: Vec<Decl>,
    pub refs: Vec<Ref>,
    /// Header keywords (`recipe`, `chore`, ...) at the start of their lines.
    pub keywords: Vec<Span>,
    pub comments: Vec<Span>,
    /// `import` and `use` paths as written.
    pub paths: Vec<Span>,
}

impl FileIndex {
    pub fn decl_at(&self, line: usize, byte: usize) -> Option<&Decl> {
        self.decls.iter().find(|d| d.span.contains(line, byte))
    }

    pub fn ref_at(&self, line: usize, byte: usize) -> Option<&Ref> {
        self.refs.iter().find(|r| r.span.contains(line, byte))
    }

    /// The chore params visible from a line owned by `owner`.
    pub fn params_of(&self, owner: Option<usize>) -> impl Iterator<Item = &Decl> {
        let chore = owner.map(|o| self.decls[o].name.clone());
        self.decls.iter().filter(move |d| {
            d.kind == DeclKind::Param && chore.is_some() && d.detail == chore
        })
    }
}

/// Tokens for `source`. The lexer stops at its first error, but it is
/// stateless across lines, so a broken file is re-lexed line by line and the
/// broken lines dropped: an editor needs the rest of the file to stay navigable
/// while one line is half-typed.
fn tokens(source: &str) -> Vec<Located<Token>> {
    if let Ok(tokens) = tokenize(source) {
        return tokens;
    }
    source
        .lines()
        .enumerate()
        .filter_map(|(i, line)| {
            let mut one = tokenize(line).ok()?;
            let mut token = one.pop()?;
            token.line = i + 1;
            Some(token)
        })
        .collect()
}

fn is_name_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.' | ':')
}

/// Where `name` appears on `line` at or after `from`, as written: bare, or
/// inside quotes (the span then covers the quotes too).
pub fn locate(line: &str, name: &str, from: usize) -> Option<(usize, usize)> {
    if name.is_empty() {
        return None;
    }
    let mut at = from;
    while let Some(off) = line.get(at..)?.find(name) {
        let start = at + off;
        let end = start + name.len();
        let before = line[..start].chars().next_back();
        let after = line[end..].chars().next();
        if before == Some('"') && after == Some('"') {
            return Some((start - 1, end + 1));
        }
        // `app:` ends the name `app` when the colon starts a dep list, but
        // `cc:zlib` is one name: a colon only ends a name before space or EOL.
        let ends = match after {
            None => true,
            Some(':') => line[end + 1..].chars().next().is_none_or(char::is_whitespace),
            Some(c) => !is_name_char(c),
        };
        if before.is_none_or(|c| !is_name_char(c)) && ends {
            return Some((start, end));
        }
        at = start + 1;
    }
    None
}

pub fn index(source: &str) -> FileIndex {
    let lines: Vec<&str> = source.lines().collect();
    let tokens = tokens(source);
    let mut out = FileIndex::default();
    let mut owner: Option<usize> = None;
    // Descriptions are the parser's: the AST carries a recipe's and a chore's
    // doc comment, so the rule for what counts as one lives in cook-lang
    // alone. A file that does not parse has none until it does.
    let mut described: std::collections::HashMap<(bool, String), Option<String>> = Default::default();
    if let Ok(ast) = cook_lang::parse(source) {
        described.extend(ast.recipes.into_iter().map(|r| ((false, r.name), r.description)));
        described.extend(ast.chores.into_iter().map(|c| ((true, c.name), c.description)));
    }

    for token in &tokens {
        let line = token.line - 1;
        let text = lines.get(line).copied().unwrap_or_default();
        let decl = |name: &str, kind: DeclKind, from: usize, detail: Option<String>| {
            locate(text, name, from).map(|(start, end)| Decl {
                name: name.to_string(),
                kind,
                span: Span { line, start, end },
                header: text.trim().to_string(),
                description: match kind {
                    DeclKind::Recipe | DeclKind::Chore => {
                        described.get(&(kind == DeclKind::Chore, name.to_string())).cloned().flatten()
                    }
                    _ => None,
                },
                detail,
            })
        };
        let keyword_end = text.find(char::is_whitespace).unwrap_or(text.len());
        let (name, kind, deps, params): (&str, DeclKind, &[String], Vec<&str>) = match &token.value {
            Token::Comment(_) => {
                let start = text.find('#').unwrap_or(0);
                out.comments.push(Span { line, start, end: text.len() });
                continue;
            }
            Token::RecipeHeader { name, deps } => (name, DeclKind::Recipe, deps, vec![]),
            Token::ChoreHeader { name, params, deps } => {
                (name, DeclKind::Chore, deps, params.iter().map(|p| p.name()).collect())
            }
            Token::ProbeHeader { name, deps } => (name, DeclKind::Probe, deps, vec![]),
            Token::FilesHeader { name } => (name, DeclKind::Files, &[], vec![]),
            Token::ToolsHeader { name } => (name, DeclKind::Tools, &[], vec![]),
            Token::ConfigHeader { name: Some(name) } => (name, DeclKind::Config, &[], vec![]),
            Token::ImportDecl { name, path } | Token::UseDecl { alias: name, target: path } => {
                let kind = if matches!(token.value, Token::ImportDecl { .. }) {
                    DeclKind::Import
                } else {
                    DeclKind::Use
                };
                out.keywords.push(Span { line, start: 0, end: keyword_end });
                // `import web ./web` and `use x ./x.lua` write alias then path;
                // `use cook_pnpm` writes only the alias, `use ./x.lua` only the path.
                let words: Vec<&str> = text.split_whitespace().skip(1).collect();
                let d = decl(name, kind, keyword_end, Some(path.clone()));
                let path_word = match (words.as_slice(), &d) {
                    ([_, .., last], _) => Some(*last),
                    ([only], None) => Some(*only),
                    _ => None,
                };
                let from = d.as_ref().map_or(keyword_end, |d| d.span.end);
                if let Some((start, end)) = path_word.and_then(|p| locate(text, p.trim_matches('"'), from)) {
                    out.paths.push(Span { line, start, end });
                }
                out.decls.extend(d);
                continue;
            }
            Token::ConfigHeader { name: None } | Token::RegisterHeader => {
                out.keywords.push(Span { line, start: 0, end: keyword_end });
                owner = None;
                continue;
            }
            Token::Content(_) | Token::LuaLine(_) | Token::InlineLuaLine(_) => {
                for span in cook_contracts::sigil::scan(text) {
                    out.refs.push(Ref {
                        text: span.ident,
                        kind: RefKind::Sigil,
                        span: Span { line, start: span.range.start, end: span.range.end },
                        owner,
                    });
                }
                continue;
            }
            _ => continue,
        };

        out.keywords.push(Span { line, start: 0, end: keyword_end });
        let Some(d) = decl(name, kind, keyword_end, None) else {
            continue;
        };
        let mut cursor = d.span.end;
        owner = Some(out.decls.len());
        out.decls.push(d);
        for param in params {
            if let Some(p) = decl(param, DeclKind::Param, cursor, Some(name.to_string())) {
                cursor = p.span.end;
                out.decls.push(p);
            }
        }
        for dep in deps {
            if let Some((start, end)) = locate(text, dep, cursor) {
                cursor = end;
                out.refs.push(Ref {
                    text: dep.clone(),
                    kind: RefKind::Dep,
                    span: Span { line, start, end },
                    owner,
                });
            }
        }
    }
    out
}

/// The names a sigil IDENT could be keyed on, longest first: `web.site.out`
/// tries `web.site.out`, `web.site`, `web`. Which one is real is the
/// workspace's call, not this function's.
pub fn sigil_candidates(ident: &str) -> Vec<&str> {
    let base = ident.split('[').next().unwrap_or(ident);
    let mut out = vec![base];
    let mut rest = base;
    while let Some(dot) = rest.rfind('.') {
        rest = &rest[..dot];
        out.push(rest);
    }
    out
}

/// The 1-based line a cook diagnostic names, written `line 4: ...` by the
/// parser or `Cookfile:4:` by a Lua error, if any.
pub fn line_of(message: &str) -> Option<usize> {
    ["line ", "Cookfile:"].iter().find_map(|marker| {
        message.split(marker).skip(1).find_map(|after| {
            let digits: String = after.chars().take_while(char::is_ascii_digit).collect();
            digits.parse().ok()
        })
    })
}

#[cfg(test)]
#[path = "tests/index_tests.rs"]
mod tests;
