//! The Cookfiles one buffer can see, joined by their `import`s, each with the
//! name prefix cook gives its declarations (`web.` for `import web ./web`).

use crate::index::{index, sigil_candidates, Decl, DeclKind, FileIndex, Ref, RefKind};
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::path::{Path, PathBuf};

pub struct File {
    pub path: PathBuf,
    pub prefix: String,
    pub text: String,
    pub index: FileIndex,
}

/// Where a reference lands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Target {
    /// `files[file].index.decls[decl]`
    Decl { file: usize, decl: usize },
    /// An import alias used as a namespace: the imported Cookfile itself.
    Member { file: usize },
}

pub struct Workspace {
    pub files: Vec<File>,
    /// Qualified callable name -> declaration.
    names: BTreeMap<String, Target>,
}

/// The directory cook would treat as the workspace root for `cookfile`: the
/// highest directory in the unbroken run of Cookfile-bearing ancestors.
///
/// shortcut: cook-plan's root resolution also honours `--root`; an editor has
/// no flag to pass, so this is the no-flag answer. Upgrade if a workspace
/// marker other than a parent Cookfile ever exists.
pub fn root_of(cookfile: &Path) -> PathBuf {
    let mut root = cookfile.parent().unwrap_or(Path::new("/")).to_path_buf();
    while let Some(parent) = root.parent() {
        if !parent.join("Cookfile").is_file() {
            break;
        }
        root = parent.to_path_buf();
    }
    root
}

impl Workspace {
    /// Load the workspace `current` belongs to. `open` holds editor buffers,
    /// which win over the disk so unsaved edits resolve.
    pub fn load(current: &Path, open: &HashMap<PathBuf, String>) -> Workspace {
        let root = root_of(current);
        let ws = Self::from_entry(&root.join("Cookfile"), &root, open);
        if ws.files.iter().any(|f| f.path == current) {
            return ws;
        }
        let dir = current.parent().unwrap_or(Path::new("/"));
        Self::from_entry(current, dir, open)
    }

    fn from_entry(entry: &Path, root: &Path, open: &HashMap<PathBuf, String>) -> Workspace {
        let read = |p: &Path| open.get(p).cloned().or_else(|| std::fs::read_to_string(p).ok());
        let mut files: Vec<File> = Vec::new();
        let mut queue = VecDeque::from([(entry.to_path_buf(), String::new())]);
        // Breadth-first, so a Cookfile reached twice keeps its shortest alias
        // chain, as CS-0147 names diamond imports.
        while let Some((path, prefix)) = queue.pop_front() {
            if files.iter().any(|f| f.path == path) {
                continue;
            }
            let Some(text) = read(&path) else { continue };
            let index = index(&text);
            let dir = path.parent().unwrap_or(root).to_path_buf();
            for d in index.decls.iter().filter(|d| d.kind == DeclKind::Import) {
                let raw = d.detail.as_deref().unwrap_or_default();
                let target = match raw.strip_prefix("//") {
                    Some(anchored) => root.join(anchored),
                    None => dir.join(raw),
                };
                // `components()` drops `.` segments; §7.2 already forbids `..`.
                let target: PathBuf = target.join("Cookfile").components().collect();
                queue.push_back((target, format!("{prefix}{}.", d.name)));
            }
            files.push(File { path, prefix, text, index });
        }

        let mut names = BTreeMap::new();
        for (fi, f) in files.iter().enumerate() {
            for (di, d) in f.index.decls.iter().enumerate() {
                if d.kind.is_callable() {
                    names.entry(format!("{}{}", f.prefix, d.name)).or_insert(Target::Decl { file: fi, decl: di });
                }
                if d.kind == DeclKind::Import {
                    let alias = format!("{}{}.", f.prefix, d.name);
                    if let Some(member) = files.iter().position(|m| m.prefix == alias) {
                        names.entry(format!("{}{}", f.prefix, d.name)).or_insert(Target::Member { file: member });
                    }
                }
            }
        }
        Workspace { files, names }
    }

    pub fn file(&self, path: &Path) -> Option<usize> {
        self.files.iter().position(|f| f.path == path)
    }

    pub fn decl(&self, file: usize, decl: usize) -> &Decl {
        &self.files[file].index.decls[decl]
    }

    /// What `r`, written in `file`, refers to. A dep names a callable; a
    /// sigil names a chore param of its own chore, or a callable, or an import
    /// alias; builtins (`in`, `out`) resolve to nothing.
    pub fn resolve(&self, file: usize, r: &Ref) -> Option<Target> {
        let f = &self.files[file];
        let lookup = |name: &str| self.names.get(&format!("{}{}", f.prefix, name)).copied();
        match r.kind {
            RefKind::Dep => lookup(&r.text),
            RefKind::Sigil => sigil_candidates(&r.text).into_iter().find_map(|name| {
                f.index
                    .decls
                    .iter()
                    .position(|d| {
                        d.kind == DeclKind::Param
                            && d.name == name
                            && r.owner.is_some_and(|o| f.index.decls[o].name == *d.detail.as_deref().unwrap_or_default())
                    })
                    .map(|decl| Target::Decl { file, decl })
                    .or_else(|| lookup(name))
            }),
        }
    }

    /// Every reference anywhere in the workspace that lands on `target`.
    pub fn references(&self, target: Target) -> Vec<(usize, &Ref)> {
        self.files
            .iter()
            .enumerate()
            .flat_map(|(fi, f)| f.index.refs.iter().map(move |r| (fi, r)))
            .filter(|(fi, r)| self.resolve(*fi, r) == Some(target))
            .collect()
    }

    /// Names reachable from `file`, as that file would write them.
    pub fn visible_names(&self, file: usize) -> Vec<(String, Target)> {
        let prefix = &self.files[file].prefix;
        self.names
            .iter()
            .filter_map(|(q, t)| q.strip_prefix(prefix.as_str()).map(|n| (n.to_string(), *t)))
            .collect()
    }
}

#[cfg(test)]
#[path = "tests/workspace_tests.rs"]
mod tests;
