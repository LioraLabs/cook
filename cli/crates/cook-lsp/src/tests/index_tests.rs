use super::*;

const SRC: &str = r#"import web ./web
use cook_pnpm

# Builds the app.
# Second line.
recipe app: web.site "cc:zlib"
    cook "out.txt" { echo $<web.site> > $<out> }

chore deploy target env="prod": app
    echo $<target>
"#;

fn names(i: &FileIndex, kind: DeclKind) -> Vec<&str> {
    i.decls.iter().filter(|d| d.kind == kind).map(|d| d.name.as_str()).collect()
}

#[test]
fn declarations_come_from_the_lexer_and_are_located_on_their_line() {
    let i = index(SRC);
    assert_eq!(names(&i, DeclKind::Recipe), ["app"]);
    assert_eq!(names(&i, DeclKind::Chore), ["deploy"]);
    assert_eq!(names(&i, DeclKind::Param), ["target", "env"]);
    assert_eq!(names(&i, DeclKind::Import), ["web"]);
    assert_eq!(names(&i, DeclKind::Use), ["cook_pnpm"]);
    let app = i.decls.iter().find(|d| d.name == "app").unwrap();
    assert_eq!(app.span, Span { line: 5, start: 7, end: 10 });
    assert_eq!(app.description.as_deref(), Some("Builds the app.\nSecond line."));
}

#[test]
fn deps_and_sigils_are_references_with_their_owner() {
    let i = index(SRC);
    let refs: Vec<(&str, RefKind, usize, usize)> =
        i.refs.iter().map(|r| (r.text.as_str(), r.kind, r.span.line, r.span.start)).collect();
    assert_eq!(
        refs,
        [
            ("web.site", RefKind::Dep, 5, 12),
            ("cc:zlib", RefKind::Dep, 5, 21), // quoted: the span covers the quotes
            ("web.site", RefKind::Sigil, 6, 26),
            ("out", RefKind::Sigil, 6, 40),
            ("app", RefKind::Dep, 8, 32),
            ("target", RefKind::Sigil, 9, 9),
        ]
    );
    let target = i.refs.last().unwrap();
    assert_eq!(i.decls[target.owner.unwrap()].name, "deploy");
    assert_eq!(i.params_of(target.owner).map(|d| d.name.as_str()).collect::<Vec<_>>(), ["target", "env"]);
}

#[test]
fn a_line_the_lexer_rejects_does_not_take_the_rest_of_the_file_with_it() {
    let src = "recipe ok\n    cook \"a\" { true }\n\nrecipe \"unterminated\n\nchore later: ok\n";
    assert!(cook_lang::lexer::tokenize(src).is_err());
    let i = index(src);
    assert_eq!(names(&i, DeclKind::Recipe), ["ok"]);
    assert_eq!(names(&i, DeclKind::Chore), ["later"]);
    assert_eq!(i.decls[1].span.line, 5);
}

#[test]
fn locate_respects_name_boundaries() {
    assert_eq!(locate("recipe app: app2 app", "app", 11), Some((17, 20)));
    assert_eq!(locate("recipe x: cc:zlib", "cc", 9), None, "cc is a prefix of the name cc:zlib");
    assert_eq!(locate("recipe app: x", "app", 6), Some((7, 10)), "a dep-list colon ends a name");
    assert_eq!(locate(r#"recipe "a b": c"#, "a b", 6), Some((7, 12)));
}

#[test]
fn paths_of_imports_and_path_uses_are_spans() {
    let i = index("import web ./web\nuse helpers ./h.lua\nuse ./x.lua\nuse cook_cc\n");
    let paths: Vec<(usize, usize)> = i.paths.iter().map(|s| (s.line, s.start)).collect();
    assert_eq!(paths, [(0, 11), (1, 12), (2, 4)]);
}

#[test]
fn sigil_candidates_go_longest_first() {
    assert_eq!(sigil_candidates("web.site.out"), ["web.site.out", "web.site", "web"]);
    assert_eq!(sigil_candidates("lib[1]"), ["lib"]);
}

#[test]
fn line_of_reads_parser_and_lua_spellings() {
    assert_eq!(line_of("cook: parse error: line 4: expected quoted name"), Some(4));
    assert_eq!(line_of("register failed: [string \"Cookfile:12: boom\"]"), Some(12));
    assert_eq!(line_of("nothing here"), None);
}
