use super::*;
use crate::index::index;

#[test]
fn uris_round_trip_through_percent_encoding() {
    let p = PathBuf::from("/tmp/a dir/ü/Cookfile");
    assert_eq!(uri_to_path(&path_to_uri(&p)).unwrap(), p);
    assert_eq!(uri_to_path("file:///x%20y/Cookfile").unwrap(), PathBuf::from("/x y/Cookfile"));
}

#[test]
fn columns_count_utf16_units() {
    assert_eq!(utf16_col("é𝄞x", "é𝄞".len()), 3);
    assert_eq!(byte_col("é𝄞x", 3), "é𝄞".len());
}

fn state_with(path: &Path, text: &str) -> State {
    let mut s = State::default();
    s.docs.insert(path.to_path_buf(), text.to_string());
    s
}

#[test]
fn parse_errors_are_diagnostics_on_their_line() {
    let path = PathBuf::from("/nonexistent/Cookfile");
    let s = state_with(&path, "recipe a\n    cook \"x\" {\n");
    let d = diagnostics(&s, &path);
    assert_eq!(d[0]["range"]["start"]["line"], 1);
    assert_eq!(d[0]["severity"], 1);
}

#[test]
fn an_unknown_dep_is_flagged_only_once_registration_has_answered() {
    let path = PathBuf::from("/nonexistent/Cookfile");
    let src = "recipe a: nope minted\n    cook \"x\" { true }\nprobe p: q\n    json { echo {} }\n";
    let mut s = state_with(&path, src);
    assert_eq!(diagnostics(&s, &path), json!([]), "no registry yet: no guesses");
    let minted = Callable { name: "minted".into(), kind: RecipeKind::Recipe, description: None, origin: None };
    s.registered.insert(path.clone(), Ok(vec![minted]));
    let d = diagnostics(&s, &path);
    assert_eq!(d.as_array().unwrap().len(), 1, "{d}");
    assert!(d[0]["message"].as_str().unwrap().contains("'nope'"));
    s.registered.insert(path.clone(), Err("boom at Cookfile:3: x".into()));
    assert_eq!(diagnostics(&s, &path)[0]["range"]["start"]["line"], 2);
}

#[test]
fn semantic_tokens_are_sorted_relative_and_typed_by_resolution() {
    let path = PathBuf::from("/nonexistent/Cookfile");
    let src = "# doc\nrecipe a\n    cook \"x\" { true }\nrecipe b: a\n    cook \"y\" { cat $<a> $<out> }\n";
    let s = state_with(&path, src);
    let data: Vec<usize> = serde_json::from_value(semantic_tokens(&s, &json!({ "textDocument": { "uri": path_to_uri(&path) } }))["data"].clone()).unwrap();
    let tokens: Vec<&[usize]> = data.chunks(5).collect();
    let f = type_id("function");
    assert_eq!(
        tokens,
        [
            &[0, 0, 5, type_id("comment"), 0][..],
            &[1, 0, 6, type_id("keyword"), 0],
            &[0, 7, 1, f, 1],
            &[2, 0, 6, type_id("keyword"), 0],
            &[0, 7, 1, f, 1],
            &[0, 3, 1, f, 0],
            &[1, 19, 4, f, 0],
            &[0, 5, 6, type_id("macro"), 0],
        ]
    );
}

#[test]
fn module_recipes_go_to_the_call_that_mints_them() {
    let text = "register\n    cook_pnpm.task(\"build\", {})\n    cook_pnpm.task(\"test\", {})\n";
    let c = |n: &str| Callable { name: n.into(), kind: RecipeKind::Recipe, description: None, origin: Some("cook_pnpm.task".into()) };
    assert_eq!(origin_line(text, &c("pnpm:ui:test")), Some(2));
    assert_eq!(origin_line(text, &c("pnpm:ui:lint")), Some(1));
    let _ = index(text);
}
