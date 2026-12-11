use super::*;

fn tree() -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().to_path_buf();
    std::fs::create_dir_all(root.join("web/theme")).unwrap();
    std::fs::write(root.join("Cookfile"), "import web web\n\nrecipe app: web.site\n    cook \"o\" { cat $<web.site> > $<out> }\n").unwrap();
    std::fs::write(root.join("web/Cookfile"), "import theme ./theme\n\nrecipe site: theme.css\n    cook \"s\" { true }\n").unwrap();
    std::fs::write(root.join("web/theme/Cookfile"), "recipe css\n    cook \"c\" { true }\n").unwrap();
    (dir, root)
}

#[test]
fn a_member_cookfile_loads_the_whole_workspace_with_prefixes() {
    let (_dir, root) = tree();
    let ws = Workspace::load(&root.join("web/Cookfile"), &HashMap::new());
    let prefixes: Vec<&str> = ws.files.iter().map(|f| f.prefix.as_str()).collect();
    assert_eq!(prefixes, ["", "web.", "web.theme."]);
    assert_eq!(root_of(&root.join("web/theme/Cookfile")), root);
}

#[test]
fn refs_resolve_through_import_aliases_relative_to_their_own_file() {
    let (_dir, root) = tree();
    let ws = Workspace::load(&root.join("Cookfile"), &HashMap::new());
    let web = ws.file(&root.join("web/Cookfile")).unwrap();
    let theme = ws.file(&root.join("web/theme/Cookfile")).unwrap();
    // `theme.css` written in web/Cookfile lands in web/theme/Cookfile.
    let dep = &ws.files[web].index.refs[0];
    assert_eq!(ws.resolve(web, dep), Some(Target::Decl { file: theme, decl: 0 }));
    // Root's `web.site` dep and `$<web.site>` sigil both land on site.
    let site = Target::Decl { file: web, decl: 1 };
    assert_eq!(ws.references(site).len(), 2);
    assert!(ws.visible_names(web).iter().any(|(n, _)| n == "theme.css"));
    assert!(ws.visible_names(web).iter().all(|(n, _)| n != "app"), "a member cannot see its parent's names");
}

#[test]
fn a_dot_slash_import_is_the_same_file_as_its_buffer() {
    let (_dir, root) = tree();
    std::fs::write(root.join("Cookfile"), "import web ./web\nrecipe app: web.site\n    cook \"o\" { true }\n").unwrap();
    let ws = Workspace::load(&root.join("web/Cookfile"), &HashMap::new());
    assert_eq!(ws.files[1].path, root.join("web/Cookfile"));
    assert_eq!(ws.files.len(), 3);
}

#[test]
fn an_unsaved_buffer_wins_over_the_disk() {
    let (_dir, root) = tree();
    let open = HashMap::from([(root.join("web/Cookfile"), "recipe renamed\n    cook \"s\" { true }\n".to_string())]);
    let ws = Workspace::load(&root.join("Cookfile"), &open);
    let dep = &ws.files[0].index.refs[0];
    assert_eq!(ws.resolve(0, dep), None);
}
