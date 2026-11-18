use super::*;
use cook_contracts::cache::step::FileRecord;

// -------------------------------------------------------------------------
// Task 4: hashing / mtime utilities
// -------------------------------------------------------------------------

#[test]
fn test_hash_file_deterministic() {
    let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("file.txt");
    std::fs::write(&path, b"hello world").expect("write");

    let h1 = hash_file(&path).expect("hash");
    let h2 = hash_file(&path).expect("hash");
    assert_eq!(h1, h2);
}

#[test]
fn test_hash_file_differs_on_content() {
    let dir = tempfile::tempdir().expect("tempdir");
        let p1 = dir.path().join("a.txt");
    let p2 = dir.path().join("b.txt");
    std::fs::write(&p1, b"hello").expect("write");
    std::fs::write(&p2, b"world").expect("write");

    let h1 = hash_file(&p1).expect("hash");
    let h2 = hash_file(&p2).expect("hash");
    assert_ne!(h1, h2);
}

#[test]
fn test_hash_file_missing_returns_none() {
    let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("nonexistent.txt");
    assert!(hash_file(&path).is_none());
}

#[test]
fn test_stat_mtime_returns_positive() {
    let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("file.txt");
    std::fs::write(&path, b"data").expect("write");

    let mtime = stat_mtime(&path).expect("mtime");
    assert!(mtime > 0);
}

#[test]
fn test_stat_mtime_missing_returns_none() {
    let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("nonexistent.txt");
    assert!(stat_mtime(&path).is_none());
}

#[test]
fn test_hash_str_deterministic() {
    let h1 = hash_str("gcc -O2 -c $in -o $out");
    let h2 = hash_str("gcc -O2 -c $in -o $out");
    assert_eq!(h1, h2);
}

#[test]
fn test_hash_str_differs() {
    let h1 = hash_str("gcc -O2 -c $in -o $out");
    let h2 = hash_str("clang -O2 -c $in -o $out");
    assert_ne!(h1, h2);
}

// -------------------------------------------------------------------------
// COOK-276: warm re-run attribution — full diff + cause summaries
// -------------------------------------------------------------------------

#[test]
fn check_inputs_collects_every_changed_path_not_just_first() {
    let dir = tempfile::tempdir().expect("tempdir");
        let wd = dir.path();
        for f in ["a.txt", "b.txt", "c.txt"] {
        std::fs::write(wd.join(f), format!("old {f}")).expect("write");
    }
    let cached: Vec<FileRecord> = ["a.txt", "b.txt", "c.txt"]
        .iter()
        .map(|f| FileRecord {
            identity: None, path: (*f).into(),
            mtime: 0, // force the hash comparison
            hash: hash_file(&wd.join(f)).expect("hash"),
        })
        .collect();
    // Change two of the three.
    std::fs::write(wd.join("a.txt"), b"new a").expect("write");
    std::fs::write(wd.join("c.txt"), b"new c").expect("write");

    let err = check_inputs(&cached, &["a.txt", "b.txt", "c.txt"], wd).unwrap_err();
    assert_eq!(
        err,
        RebuildReason::InputsChanged {
            changed: vec!["a.txt".into(), "c.txt".into()],
            added: vec![],
            removed: vec![],
        }
    );
}

#[test]
fn check_inputs_names_added_and_removed_paths() {
    let dir = tempfile::tempdir().expect("tempdir");
        let wd = dir.path();
        std::fs::write(wd.join("keep.txt"), b"x").expect("write");
    let cached = vec![
        make_file_record("keep.txt", wd),
        FileRecord { identity: None, path: "gone.txt".into(), mtime: 0, hash: 1 },
    ];
    let err = check_inputs(&cached, &["keep.txt", "new.txt"], wd).unwrap_err();
    assert_eq!(
        err,
        RebuildReason::InputsChanged {
            changed: vec![],
            added: vec!["new.txt".into()],
            removed: vec!["gone.txt".into()],
        }
    );
}

#[test]
fn cause_summary_formats_and_caps() {
    let r = RebuildReason::InputsChanged {
        changed: vec!["apps/web/manifest.json".into(), "b".into(), "c".into()],
        added: vec![],
        removed: vec![],
    };
    assert_eq!(
        r.cause_summary().unwrap(),
        "input changed: apps/web/manifest.json (+2 more)"
    );

    let single = RebuildReason::InputsChanged {
        changed: vec![],
        added: vec!["new.txt".into()],
        removed: vec![],
    };
    assert_eq!(single.cause_summary().unwrap(), "input added: new.txt");

    let mixed = RebuildReason::InputsChanged {
        changed: vec!["m.json".into()],
        added: vec!["a".into()],
        removed: vec!["r".into()],
        };
        assert_eq!(mixed.cause_summary().unwrap(), "input changed: m.json (+2 more)");

    assert_eq!(RebuildReason::EnvChanged.cause_summary().unwrap(), "env changed");
    assert_eq!(RebuildReason::CommandHashChanged.cause_summary().unwrap(), "command changed");
    assert_eq!(RebuildReason::NoCacheEntry.cause_summary(), None, "cold is not attributed");

    let reorder = RebuildReason::InputsChanged { changed: vec![], added: vec![], removed: vec![] };
    assert_eq!(reorder.cause_summary().unwrap(), "input set reordered");
}

// -------------------------------------------------------------------------
// Task 5: rebuild-check algorithm
// -------------------------------------------------------------------------

fn make_file_record(rel_path: &str, working_dir: &Path) -> FileRecord {
    let abs = working_dir.join(rel_path);
    FileRecord {
        identity: None, path: rel_path.into(),
        mtime: stat_mtime(&abs).expect("mtime"),
        hash: hash_file(&abs).expect("hash"),
    }
}

#[test]
fn test_no_cache_entry_rebuilds() {
    let dir = tempfile::tempdir().expect("tempdir");
        let (result, updated) =
            needs_rebuild_cook(None, &["in.c"], &["out.o"], 0xdead, 0, 0, dir.path(), None, None, false);
    assert_eq!(result, RebuildResult::Rebuild(RebuildReason::NoCacheEntry));
    assert!(updated.is_none());
}

#[test]
fn test_command_hash_changed_rebuilds() {
    let dir = tempfile::tempdir().expect("tempdir");
        let wd = dir.path();
        std::fs::write(wd.join("in.c"), b"int main(){}").expect("write");
    std::fs::write(wd.join("out.o"), b"binary").expect("write");

    let in_record = make_file_record("in.c", wd);
    let out_record = make_file_record("out.o", wd);

    let entry = StepEntry {
        inputs: vec![in_record],
        outputs: vec![out_record],
        command_hash: 0x1111,
        env_contribution: 0,
        seal_contribution: 0,
        module_inputs: Vec::new(),
        observed: None,
    };

    let (result, updated) =
        needs_rebuild_cook(Some(&entry), &["in.c"], &["out.o"], 0x2222, 0, 0, wd, None, None, false);
    assert_eq!(
        result,
        RebuildResult::Rebuild(RebuildReason::CommandHashChanged)
    );
    assert!(updated.is_none());
}

#[test]
fn test_output_missing_rebuilds() {
    let dir = tempfile::tempdir().expect("tempdir");
        let wd = dir.path();
        std::fs::write(wd.join("in.c"), b"int main(){}").expect("write");
    // out.o is intentionally NOT created

    let in_record = make_file_record("in.c", wd);

    let entry = StepEntry {
        inputs: vec![in_record],
        outputs: vec![],
        command_hash: 0xbeef,
        env_contribution: 0,
        seal_contribution: 0,
        module_inputs: Vec::new(),
        observed: None,
    };

    let (result, updated) =
        needs_rebuild_cook(Some(&entry), &["in.c"], &["out.o"], 0xbeef, 0, 0, wd, None, None, false);
    assert_eq!(result, RebuildResult::Rebuild(RebuildReason::OutputMissing));
    assert!(updated.is_none());
}

#[test]
fn test_nothing_changed_skips() {
    let dir = tempfile::tempdir().expect("tempdir");
        let wd = dir.path();
        std::fs::write(wd.join("in.c"), b"int main(){}").expect("write");
    std::fs::write(wd.join("out.o"), b"binary").expect("write");

    let in_record = make_file_record("in.c", wd);
    let out_record = make_file_record("out.o", wd);

    let entry = StepEntry {
        inputs: vec![in_record],
        outputs: vec![out_record],
        command_hash: 0xbeef,
        env_contribution: 0,
        seal_contribution: 0,
        module_inputs: Vec::new(),
        observed: None,
    };

    let (result, updated) =
        needs_rebuild_cook(Some(&entry), &["in.c"], &["out.o"], 0xbeef, 0, 0, wd, None, None, false);
    assert_eq!(result, RebuildResult::Skip);
    assert!(updated.is_some());
}

#[test]
fn test_input_content_changed_rebuilds() {
    let dir = tempfile::tempdir().expect("tempdir");
        let wd = dir.path();
        std::fs::write(wd.join("in.c"), b"int main(){}").expect("write");
    std::fs::write(wd.join("out.o"), b"binary").expect("write");

    let out_record = make_file_record("out.o", wd);

    // Build a cache entry whose input mtime is stale (0) and whose hash
    // matches the OLD content.  The disk file already has different content
    // ("void foo(){}"), so when the mtime fast-path fires (0 != real mtime)
    // the hash comparison will also differ, triggering InputChanged.
    let old_hash = xxhash_rust::xxh3::xxh3_64(b"int main(){}");
    let in_record = FileRecord {
        identity: None, path: "in.c".into(),
        mtime: 0, // guaranteed to differ from any real mtime
        hash: old_hash,
    };

    // Overwrite the input with different content.
    std::fs::write(wd.join("in.c"), b"void foo(){}").expect("write");

    let entry = StepEntry {
        inputs: vec![in_record],
        outputs: vec![out_record],
        command_hash: 0xbeef,
        env_contribution: 0,
        seal_contribution: 0,
        module_inputs: Vec::new(),
        observed: None,
    };

    let (result, updated) =
        needs_rebuild_cook(Some(&entry), &["in.c"], &["out.o"], 0xbeef, 0, 0, wd, None, None, false);
    assert_eq!(
        result,
        RebuildResult::Rebuild(RebuildReason::InputsChanged {
            changed: vec!["in.c".to_string()],
            added: vec![],
            removed: vec![],
        })
    );
    assert!(updated.is_none());
}

// -------------------------------------------------------------------------
// COOK-163: record disposition waives output-drift rebuild
// -------------------------------------------------------------------------

#[test]
fn record_unit_with_drifted_present_output_skips() {
    let dir = tempfile::tempdir().expect("tempdir");
        let wd = dir.path();
        std::fs::write(wd.join("in.c"), b"int main(){}").expect("write");
    std::fs::write(wd.join("out.o"), b"binary").expect("write");

    let in_record = make_file_record("in.c", wd);

    // Recorded output hash deliberately does NOT match the on-disk content,
    // and the mtime is stale (0) so the drift fast-path fires.
    let out_record = FileRecord {
        identity: None, path: "out.o".into(),
        mtime: 0, // guaranteed to differ from any real mtime
        hash: xxhash_rust::xxh3::xxh3_64(b"different recorded bytes"),
    };

    let entry = StepEntry {
        inputs: vec![in_record],
        outputs: vec![out_record],
        command_hash: 0xbeef,
        env_contribution: 0,
        seal_contribution: 0,
        module_inputs: Vec::new(),
        observed: None,
    };

    // Control: a non-record unit with a drifted present output and no
    // restore_ctx falls through to OutputChanged rebuild.
    let (control, _) = needs_rebuild_cook(
        Some(&entry),
        &["in.c"],
        &["out.o"],
        0xbeef,
        0,
        0,
        wd,
        None,
        None,
        false,
    );
    assert!(matches!(control, RebuildResult::Rebuild(_)));

    // Waiver: a record unit treats the present-but-drifted output as
    // authoritative — Skip, with an updated entry.
    let (result, updated) = needs_rebuild_cook(
        Some(&entry),
        &["in.c"],
        &["out.o"],
        0xbeef,
        0,
        0,
        wd,
        None,
        None,
        true,
    );
    assert_eq!(result, RebuildResult::Skip);
    assert!(updated.is_some());
}

#[test]
fn record_unit_with_missing_output_still_rebuilds_without_restore() {
    let dir = tempfile::tempdir().expect("tempdir");
        let wd = dir.path();
        std::fs::write(wd.join("in.c"), b"int main(){}").expect("write");
    // out.o is intentionally NOT created — genuinely missing.

    let in_record = make_file_record("in.c", wd);
    let out_record = FileRecord {
        identity: None, path: "out.o".into(),
        mtime: 0,
        hash: xxhash_rust::xxh3::xxh3_64(b"recorded bytes"),
    };

    let entry = StepEntry {
        inputs: vec![in_record],
        outputs: vec![out_record],
        command_hash: 0xbeef,
        env_contribution: 0,
        seal_contribution: 0,
        module_inputs: Vec::new(),
        observed: None,
    };

    // record cannot conjure bytes without a backend: a genuinely missing
    // output still restores/rebuilds.
    let (result, updated) = needs_rebuild_cook(
        Some(&entry),
        &["in.c"],
        &["out.o"],
        0xbeef,
        0,
        0,
        wd,
        None,
        None,
        true,
    );
    assert_eq!(result, RebuildResult::Rebuild(RebuildReason::OutputMissing));
    assert!(updated.is_none());
}

// -------------------------------------------------------------------------
// COOK-360: a unit with no declared outputs is not a separate kind of unit.
//
// These two cases were written against `needs_rebuild_plate`, a copy of
// `needs_rebuild_cook` with the output half deleted. The copy is gone; the
// cases now run against `needs_rebuild_cook` with an empty output slice,
// which is what an output-less unit always was. They are the agreement
// tests for that claim: the general check, given nothing to produce,
// answers exactly what the output-less copy used to.
// -------------------------------------------------------------------------

#[test]
fn no_outputs_no_cache_entry_runs() {
    let dir = tempfile::tempdir().expect("tempdir");
    let (result, updated) =
        needs_rebuild_cook(None, &["in.c"], &[], 0xdead, 0, 0, dir.path(), None, None, false);
    assert_eq!(result, RebuildResult::Rebuild(RebuildReason::NoCacheEntry));
    assert!(updated.is_none());
}

#[test]
fn no_outputs_nothing_changed_skips() {
    let dir = tempfile::tempdir().expect("tempdir");
    let wd = dir.path();
    std::fs::write(wd.join("in.c"), b"int main(){}").expect("write");

    let in_record = make_file_record("in.c", wd);

    let entry = StepEntry {
        inputs: vec![in_record],
        outputs: vec![],
        command_hash: 0xbeef,
        env_contribution: 0,
        seal_contribution: 0,
        module_inputs: Vec::new(),
        observed: None,
    };

    let (result, updated) =
        needs_rebuild_cook(Some(&entry), &["in.c"], &[], 0xbeef, 0, 0, wd, None, None, false);
    assert_eq!(result, RebuildResult::Skip);
    let updated = updated.expect("should have updated entry");
    assert!(updated.outputs.is_empty());
}

// -------------------------------------------------------------------------
// Task 8: hash_env
// -------------------------------------------------------------------------

#[test]
fn test_hash_env_deterministic() {
    let mut env = BTreeMap::new();
    env.insert("FOO".to_string(), "bar".to_string());
        env.insert("BAZ".to_string(), "qux".to_string());

    let h1 = hash_env(&env);
    let h2 = hash_env(&env);
    assert_eq!(h1, h2);
}

#[test]
fn test_hash_env_order_independent() {
    let mut env1 = BTreeMap::new();
    env1.insert("A".to_string(), "1".to_string());
    env1.insert("B".to_string(), "2".to_string());

    let mut env2 = BTreeMap::new();
    env2.insert("B".to_string(), "2".to_string());
    env2.insert("A".to_string(), "1".to_string());

    assert_eq!(hash_env(&env1), hash_env(&env2));
}

#[test]
fn test_hash_env_differs_on_value_change() {
    let mut env1 = BTreeMap::new();
    env1.insert("KEY".to_string(), "value1".to_string());

    let mut env2 = BTreeMap::new();
    env2.insert("KEY".to_string(), "value2".to_string());

    assert_ne!(hash_env(&env1), hash_env(&env2));
}

// -------------------------------------------------------------------------
// New tests for env rebuild reason
// -------------------------------------------------------------------------

#[test]
fn env_contribution_changed_rebuilds() {
    let dir = tempfile::tempdir().expect("tempdir");
        let wd = dir.path();
        std::fs::write(wd.join("in.c"), b"int main(){}").expect("write");
    std::fs::write(wd.join("out.o"), b"binary").expect("write");

    let in_record = make_file_record("in.c", wd);
    let out_record = make_file_record("out.o", wd);

    let entry = StepEntry {
        inputs: vec![in_record],
        outputs: vec![out_record],
        command_hash: 0xbeef,
        env_contribution: 0x1111,
        seal_contribution: 0,
        module_inputs: Vec::new(),
        observed: None,
    };

    let (result, updated) = needs_rebuild_cook(Some(&entry), &["in.c"], &["out.o"], 0xbeef, 0x9999, 0, wd, None, None, false);
    assert_eq!(result, RebuildResult::Rebuild(RebuildReason::EnvChanged));
    assert!(updated.is_none());
}

#[test]
fn seal_contribution_changed_rebuilds() {
    let dir = tempfile::tempdir().expect("tempdir");
        let wd = dir.path();
        std::fs::write(wd.join("in.c"), b"int main(){}").expect("write");
    std::fs::write(wd.join("out.o"), b"binary").expect("write");

    let in_record = make_file_record("in.c", wd);
    let out_record = make_file_record("out.o", wd);

    let entry = StepEntry {
        inputs: vec![in_record],
        outputs: vec![out_record],
        command_hash: 0xbeef,
        env_contribution: 0,
        seal_contribution: 0x1111,
        module_inputs: Vec::new(),
        observed: None,
    };

    // Same command/env/inputs/outputs, different seal value -> SealChanged.
    let (result, updated) = needs_rebuild_cook(
        Some(&entry), &["in.c"], &["out.o"], 0xbeef, 0, 0x9999, wd, None, None, false,
    );
    assert_eq!(result, RebuildResult::Rebuild(RebuildReason::SealChanged));
    assert!(updated.is_none());
}

#[test]
fn augments_current_inputs_from_depfile_and_skips() {
    use cook_contracts::DiscoveredInputs;

    let dir = tempfile::tempdir().expect("tempdir");
        let wd = dir.path();
        // Lay out source, header, and a depfile that references both.
        std::fs::write(wd.join("src.c"), b"src").expect("src");
    std::fs::write(wd.join("hdr.h"), b"hdr").expect("hdr");
        std::fs::create_dir_all(wd.join(".cook/deps")).expect("mkdir");
    std::fs::write(
        wd.join(".cook/deps/src.d"),
        b"build/src.o: src.c hdr.h\n",
    ).expect("d");
    std::fs::write(wd.join("out.o"), b"obj").expect("out");

    // Build a stored entry that already has the fat input set.
    let src_hash = hash_file(&wd.join("src.c")).unwrap();
    let hdr_hash = hash_file(&wd.join("hdr.h")).unwrap();
    let out_hash = hash_file(&wd.join("out.o")).unwrap();

    let entry = StepEntry {
        inputs: vec![
            FileRecord { identity: None, path: "src.c".into(), mtime: 0, hash: src_hash },
            FileRecord { identity: None, path: "hdr.h".into(), mtime: 0, hash: hdr_hash },
        ],
        outputs: vec![FileRecord {
            identity: None, path: "out.o".into(),
            mtime: stat_mtime(&wd.join("out.o")).unwrap_or(0),
            hash: out_hash,
        }],
        command_hash: 0xc0de,
        env_contribution: 0,
        seal_contribution: 0,
        module_inputs: Vec::new(),
        observed: None,
    };

    let di = DiscoveredInputs {
        from: ".cook/deps/src.d".into(),
        format: "make".into(),
    };


    // Caller passes only the declared input.
    let (result, _updated) = needs_rebuild_cook(
        Some(&entry),
        &["src.c"],
        &["out.o"],
        0xc0de,
        0,
        0,
        wd,
        None,
        Some(&di),
        false,
    );

    assert!(matches!(result, RebuildResult::Skip),
        "augmented current_inputs (declared + discovered) should match the fat entry");
}

#[test]
fn missing_depfile_does_not_force_a_rebuild() {
    // COOK-313 (absorb-and-forget), replacing the pre-COOK-313 contract that
    // this same fixture used to assert: a missing `.d` used to no-op the
    // augmentation, leaving current=[src.c] against a fat entry=[src.c,hdr.h]
    // and producing InputsChanged{removed:[hdr.h]}.
    //
    // The check no longer consults the depfile at all, so the recorded set IS
    // the current set. Every recorded input is still verified by content, and
    // here both are unchanged on disk, so this is a legitimate skip. Nothing
    // is lost: the depfile is an implicit OUTPUT, so when a real unit records
    // it as one, a missing `.d` is caught by the output walk instead — see
    // `missing_depfile_recorded_as_output_still_self_heals`.
    use cook_contracts::DiscoveredInputs;

    let dir = tempfile::tempdir().expect("tempdir");
    let wd = dir.path();
    std::fs::write(wd.join("src.c"), b"src").expect("src");
    std::fs::write(wd.join("hdr.h"), b"hdr").expect("hdr");
    std::fs::write(wd.join("out.o"), b"obj").expect("out");

    let entry = fat_entry(wd);
    let di = DiscoveredInputs {
        from: ".cook/deps/src.d".into(), // does not exist
        format: "make".into(),
    };

    let (result, _) = needs_rebuild_cook(
        Some(&entry), &["src.c"], &["out.o"], 0xc0de, 0, 0, wd, None, Some(&di), false,
    );

    assert!(matches!(result, RebuildResult::Skip), "got: {result:?}");
}

#[test]
fn settled_check_never_reads_the_depfile() {
    // The load-bearing test for COOK-313. A settled unit must skip even with
    // its depfile deleted, which is only possible if the check does not read
    // it. Before the change this same setup produced an InputsChanged
    // rebuild; the depfile's absence is now simply not consulted.
    use cook_contracts::DiscoveredInputs;

    let dir = tempfile::tempdir().expect("tempdir");
    let wd = dir.path();
    std::fs::write(wd.join("src.c"), b"src").expect("src");
    std::fs::write(wd.join("hdr.h"), b"hdr").expect("hdr");
    std::fs::write(wd.join("out.o"), b"obj").expect("out");
    std::fs::create_dir_all(wd.join(".cook/deps")).expect("mkdir");
    std::fs::write(wd.join(".cook/deps/src.d"), b"build/src.o: src.c hdr.h\n").expect("d");

    let entry = fat_entry(wd);
    let di = DiscoveredInputs { from: ".cook/deps/src.d".into(), format: "make".into() };

    // With the depfile present: skip.
    let (before, _) = needs_rebuild_cook(
        Some(&entry), &["src.c"], &["out.o"], 0xc0de, 0, 0, wd, None, Some(&di), false,
    );
    assert!(matches!(before, RebuildResult::Skip), "got: {before:?}");

    // Delete it and re-check. Identical decision — the file is not an input.
    std::fs::remove_file(wd.join(".cook/deps/src.d")).expect("rm");
    let (after, _) = needs_rebuild_cook(
        Some(&entry), &["src.c"], &["out.o"], 0xc0de, 0, 0, wd, None, Some(&di), false,
    );
    assert_eq!(before, after, "the depfile's presence must not change the decision");
}

#[test]
fn deleted_discovered_header_rebuilds() {
    // The case whose code path MOVED. It used to surface as the header
    // vanishing from the re-parsed depfile (an input-set diff); it now
    // surfaces from the content walk, because stat of a deleted file fails.
    // Same rebuild, and the reason must still name the header.
    use cook_contracts::DiscoveredInputs;

    let dir = tempfile::tempdir().expect("tempdir");
    let wd = dir.path();
    std::fs::write(wd.join("src.c"), b"src").expect("src");
    std::fs::write(wd.join("hdr.h"), b"hdr").expect("hdr");
    std::fs::write(wd.join("out.o"), b"obj").expect("out");

    let entry = fat_entry(wd);
    let di = DiscoveredInputs { from: ".cook/deps/src.d".into(), format: "make".into() };

    std::fs::remove_file(wd.join("hdr.h")).expect("rm header");

    let (result, _) = needs_rebuild_cook(
        Some(&entry), &["src.c"], &["out.o"], 0xc0de, 0, 0, wd, None, Some(&di), false,
    );

    assert!(matches!(
        &result,
        RebuildResult::Rebuild(RebuildReason::InputsChanged { changed, .. })
            if changed == &vec!["hdr.h".to_string()]
    ), "a deleted discovered header must rebuild and be named; got: {result:?}");
}

#[test]
fn changed_discovered_header_rebuilds() {
    // The ordinary incremental case: edit a header, the object rebuilds.
    use cook_contracts::DiscoveredInputs;

    let dir = tempfile::tempdir().expect("tempdir");
    let wd = dir.path();
    std::fs::write(wd.join("src.c"), b"src").expect("src");
    std::fs::write(wd.join("hdr.h"), b"hdr").expect("hdr");
    std::fs::write(wd.join("out.o"), b"obj").expect("out");

    let entry = fat_entry(wd);
    let di = DiscoveredInputs { from: ".cook/deps/src.d".into(), format: "make".into() };

    // The recorded mtime is 0, so any real on-disk mtime already forces the
    // content hash — no mtime manipulation needed to exercise the walk.
    std::fs::write(wd.join("hdr.h"), b"hdr-EDITED").expect("edit header");

    let (result, _) = needs_rebuild_cook(
        Some(&entry), &["src.c"], &["out.o"], 0xc0de, 0, 0, wd, None, Some(&di), false,
    );

    assert!(matches!(
        &result,
        RebuildResult::Rebuild(RebuildReason::InputsChanged { changed, .. })
            if changed == &vec!["hdr.h".to_string()]
    ), "got: {result:?}");
}

#[test]
fn missing_depfile_recorded_as_output_still_self_heals() {
    // The safety net for absorb-and-forget. In the real pipeline
    // record_completion appends the `.d` as an implicit OUTPUT, so a wiped
    // depfile is caught by the output walk rather than the input walk. This
    // is where the missing-depfile recovery the old input-side fallback
    // provided actually lives now.
    use cook_contracts::DiscoveredInputs;

    let dir = tempfile::tempdir().expect("tempdir");
    let wd = dir.path();
    std::fs::write(wd.join("src.c"), b"src").expect("src");
    std::fs::write(wd.join("hdr.h"), b"hdr").expect("hdr");
    std::fs::write(wd.join("out.o"), b"obj").expect("out");
    std::fs::create_dir_all(wd.join(".cook/deps")).expect("mkdir");
    std::fs::write(wd.join(".cook/deps/src.d"), b"build/src.o: src.c hdr.h\n").expect("d");

    let mut entry = fat_entry(wd);
    // Record the depfile as the implicit extra output, as the engine does.
    let d_rel = ".cook/deps/src.d";
    entry.outputs.push(FileRecord {
        identity: None, path: d_rel.into(),
        mtime: stat_mtime(&wd.join(d_rel)).unwrap_or(0),
        hash: hash_file(&wd.join(d_rel)).unwrap(),
    });

    let di = DiscoveredInputs { from: d_rel.into(), format: "make".into() };

    // Settled: skip.
    let (before, _) = needs_rebuild_cook(
        Some(&entry), &["src.c"], &["out.o"], 0xc0de, 0, 0, wd, None, Some(&di), false,
    );
    assert!(matches!(before, RebuildResult::Skip), "got: {before:?}");

    // Wipe just the depfile. Without a restore_ctx there is nothing to fetch,
    // so the output walk must force a rebuild rather than silently skipping.
    std::fs::remove_file(wd.join(d_rel)).expect("rm depfile");
    let (after, _) = needs_rebuild_cook(
        Some(&entry), &["src.c"], &["out.o"], 0xc0de, 0, 0, wd, None, Some(&di), false,
    );
    assert!(
        matches!(after, RebuildResult::Rebuild(_)),
        "a wiped depfile recorded as an output must self-heal; got: {after:?}"
    );
}

/// The fat entry a `discovered_inputs` unit records: declared input plus the
/// header its depfile named, against `out.o`.
fn fat_entry(wd: &std::path::Path) -> StepEntry {
    StepEntry {
        inputs: vec![
            FileRecord { identity: None, path: "src.c".into(), mtime: 0, hash: hash_file(&wd.join("src.c")).unwrap() },
            FileRecord { identity: None, path: "hdr.h".into(), mtime: 0, hash: hash_file(&wd.join("hdr.h")).unwrap() },
        ],
        outputs: vec![FileRecord {
            identity: None, path: "out.o".into(),
            mtime: stat_mtime(&wd.join("out.o")).unwrap_or(0),
            hash: hash_file(&wd.join("out.o")).unwrap(),
        }],
        command_hash: 0xc0de,
        env_contribution: 0,
        seal_contribution: 0,
        module_inputs: Vec::new(),
        observed: None,
    }
}

// -------------------------------------------------------------------------
// COOK-180: restore_one kind-dispatch + symlink-last ordering
// -------------------------------------------------------------------------

/// In-crate fake `CacheBackend` for unit-testing `restore_one`. The real
/// `LocalBackend` lives in `cook-cache`, which depends on this crate, so
/// reaching for it here would mean depending back on cook-cache — the
/// dependency edge COOK-313 removed when the depfile-parser hook went away.
/// This minimal in-memory fake speaks the in-crate trait instead. Integrity
/// (VerifyingReader) is exercised end-to-end by cook-cache's integration
/// restore tests; here we only need faithful kind/mode/target dispatch.
#[derive(Default)]
struct FakeBackend {
    store: std::sync::Mutex<
        std::collections::HashMap<crate::backend::CloudKey, (Vec<u8>, crate::backend::ArtifactMeta)>,
    >,
    manifests: std::sync::Mutex<
        std::collections::HashMap<crate::backend::CloudKey, crate::backend::DeterminantManifest>,
    >,
}

impl FakeBackend {
    fn insert(&self, key: crate::backend::CloudKey, bytes: Vec<u8>, meta: crate::backend::ArtifactMeta) {
        self.store.lock().unwrap().insert(key, (bytes, meta));
    }
    fn insert_manifest(
        &self,
        key: crate::backend::CloudKey,
        manifest: crate::backend::DeterminantManifest,
    ) {
        self.manifests.lock().unwrap().insert(key, manifest);
    }
}

impl crate::backend::CacheBackend for FakeBackend {
    fn batch_query(
        &self,
        keys: &[crate::backend::CloudKey],
    ) -> crate::backend::BackendResult<std::collections::BTreeSet<crate::backend::CloudKey>> {
        let store = self.store.lock().unwrap();
        Ok(keys.iter().filter(|k| store.contains_key(*k)).copied().collect())
    }
    fn get(
        &self,
        key: &crate::backend::CloudKey,
    ) -> crate::backend::BackendResult<Option<Box<dyn std::io::Read + Send>>> {
        Ok(self.get_with_meta(key)?.map(|(r, _)| r))
    }
    fn get_with_meta(
        &self,
        key: &crate::backend::CloudKey,
    ) -> crate::backend::BackendResult<Option<(Box<dyn std::io::Read + Send>, crate::backend::ArtifactMeta)>>
    {
        Ok(self
            .store
            .lock()
            .unwrap()
            .get(key)
            .map(|(b, m)| {
                let r: Box<dyn std::io::Read + Send> = Box::new(std::io::Cursor::new(b.clone()));
                (r, m.clone())
            }))
    }
    fn put(
        &self,
        _key: &crate::backend::CloudKey,
        _reader: &mut dyn std::io::Read,
        _meta: &mut crate::backend::ArtifactMeta,
    ) -> crate::backend::BackendResult<()> {
        Ok(())
    }
    fn delete(&self, _key: &crate::backend::CloudKey) -> crate::backend::BackendResult<()> {
        Ok(())
    }
    fn health(&self) -> crate::backend::BackendResult<()> {
        Ok(())
    }
    fn put_manifest(
        &self,
        _key: &crate::backend::CloudKey,
        _manifest: &crate::backend::DeterminantManifest,
    ) -> crate::backend::BackendResult<()> {
        Ok(())
    }
    fn get_manifest(
        &self,
        key: &crate::backend::CloudKey,
    ) -> crate::backend::BackendResult<Option<crate::backend::DeterminantManifest>> {
        Ok(self.manifests.lock().unwrap().get(key).cloned())
    }
}

fn fake_meta(
    kind: Option<String>,
    mode: u32,
    target: Option<String>,
    bytes: &[u8],
) -> crate::backend::ArtifactMeta {
    use crate::backend::ArtifactMeta;
    use std::collections::BTreeSet;
    let content_hash = {
        use sha2::{Digest, Sha256};
        let mut h = Sha256::new();
        h.update(bytes);
        h.finalize().into()
    };
    ArtifactMeta {
        recipe_namespace: "t".into(),
        command_hash: 0,
        env_contribution: 0,
        seal_contribution: 0,
        schema_version: CACHE_VERSION,
        size_bytes: bytes.len() as u64,
        tags: BTreeSet::new(),
        consulted_env_keys: BTreeSet::new(),
        output_index: 0,
        output_path: String::new(),
        content_hash,
        kind,
        mode,
        target,
    }
}

#[test]
fn restore_one_materialises_file_and_symlink() {
    use crate::backend::ArtifactMeta;

    let backend = FakeBackend::default();

    let file_key: crate::backend::CloudKey = [1u8; 32];
    let symlink_key: crate::backend::CloudKey = [2u8; 32];

    let body = b"#!/bin/sh\n";
    backend.insert(file_key, body.to_vec(), fake_meta(None, 0o755, None, body));
    backend.insert(
        symlink_key,
        Vec::new(),
        fake_meta(Some("symlink".into()), ArtifactMeta::default_mode(), Some("run".into()), b""),
    );

    let tmp = tempfile::tempdir().unwrap();
    let wd = tmp.path().join("wd");
    std::fs::create_dir_all(&wd).unwrap();

    assert!(restore_one(&backend, &file_key, "bin/run", &wd, &["bin/"], None));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let m = std::fs::metadata(wd.join("bin/run")).unwrap();
        assert_eq!(m.permissions().mode() & 0o777, 0o755);
    }

    #[cfg(unix)]
    {
        assert!(restore_one(&backend, &symlink_key, "bin/run-link", &wd, &["bin/"], None));
        assert!(std::fs::symlink_metadata(wd.join("bin/run-link"))
            .unwrap()
            .file_type()
            .is_symlink());
    }
}

// -------------------------------------------------------------------------
// Task 5 (COOK-180): symlink restore-time path hardening
// -------------------------------------------------------------------------

#[test]
#[cfg(unix)]
fn symlink_hardening_rejects_escapes() {
    let tmp = tempfile::tempdir().unwrap();
    let anchor = tmp.path();
    let link = anchor.join("sub/link");
    std::fs::create_dir_all(link.parent().unwrap()).unwrap();
    // absolute target rejected
    assert!(!restore_symlink_checked(anchor, &["**"], &link, "/etc/passwd"));
    assert!(!link.exists());
    // parent-escape rejected
    assert!(!restore_symlink_checked(anchor, &["**"], &link, "../../etc/passwd"));
    assert!(!std::fs::symlink_metadata(&link).map(|m| m.file_type().is_symlink()).unwrap_or(false));
    // sibling within anchor accepted
    assert!(restore_symlink_checked(anchor, &["**"], &link, "sib"));
    assert!(std::fs::symlink_metadata(&link).unwrap().file_type().is_symlink());
}

#[test]
#[cfg(unix)]
fn symlink_hardening_allows_reentrant_within_anchor() {
    let tmp = tempfile::tempdir().unwrap();
    let anchor = tmp.path();
    let link = anchor.join("sub/link");
    std::fs::create_dir_all(link.parent().unwrap()).unwrap();
    std::fs::create_dir_all(anchor.join("sub2")).unwrap();
    // target `../sub2/x` from link-parent `sub/` resolves to `sub2/x` under anchor
    assert!(restore_symlink_checked(anchor, &["**"], &link, "../sub2/x"));
    assert!(std::fs::symlink_metadata(&link).unwrap().file_type().is_symlink());
}

/// COOK-414: a golden vector for the crate's LOCAL content hash, computed
/// outside this codebase (Python's `xxhash`) rather than read off a passing
/// run. The preimage, so it stays checkable without cook:
///
/// ```text
/// xxh3_64(b"cook COOK-414 golden vector\n")   // 28 bytes
///   == 1284380870946286766
/// ```
///
/// The determinism and difference tests above pass under ANY hash function, so
/// nothing in this suite would notice `hash_file` changing algorithm. It is the
/// content identity every `FileRecord` carries and every local cache key folds,
/// and the store is content-addressed across machines: a change to what it
/// computes orphans every cache in existence, or worse, collides with one. That
/// is a decision, not a refactor, and this test is what makes someone declare it.
#[test]
fn the_xxh3_file_hash_is_this_exact_number() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("golden");
    std::fs::write(&path, b"cook COOK-414 golden vector\n").unwrap();
    assert_eq!(hash_file(&path), Some(1284380870946286766));
}

/// CS-0173: `cook why` predicts a downstream unit's key by hashing a shared
/// artifact's stream with `hash_reader` and feeding the result where a
/// `hash_file` of the restored file would go. The prediction is sound only
/// while the two agree, and nothing else in the build would notice if they
/// stopped: a drift would silently mispredict every downstream key rather than
/// fail. This is that guard.
#[test]
fn hash_reader_agrees_with_hash_file_on_the_same_bytes() {
    let dir = tempfile::tempdir().unwrap();
    for body in [
        b"".to_vec(),
        b"short".to_vec(),
        b"\x00\xff\x00binary\n".to_vec(),
        // Larger than the reader's 64 KiB buffer, so it exercises the
        // multi-chunk update path rather than a single read.
        vec![b'x'; 200 * 1024],
    ] {
        let p = dir.path().join("f");
        std::fs::write(&p, &body).unwrap();
        let from_file = super::hash_file(&p).unwrap();
        let from_reader = super::hash_reader(&mut std::io::Cursor::new(&body)).unwrap();
        assert_eq!(
            from_file, from_reader,
            "hash_file and hash_reader disagree on {} bytes",
            body.len()
        );
    }
}

// ── shared_observation: the query cook why and the executor share (COOK-401) ──

mod shared_observation_tests {
    use super::FakeBackend;
    use crate::cas_backend::{
        artifact_key, CloudKey, DeterminantManifest, OBSERVATION_INDEX, OBSERVATION_PATH,
    };
    use cook_contracts::cache::observation::{Observation, OutputLog};

    fn key() -> CloudKey {
        CloudKey::from([7u8; 32])
    }

    fn manifest(output_paths: Vec<String>, observation: Option<Observation>) -> DeterminantManifest {
        DeterminantManifest {
            schema_version: crate::CACHE_VERSION,
            recipe_namespace: "ns".into(),
            key: "deadbeef".into(),
            command_hash: 1,
            env_contribution: 2,
            seal_contribution: 3,
            inputs: Default::default(),
            output_hashes: Default::default(),
            output_paths,
            empty_dir_outputs: Vec::new(),
            consulted_env: Default::default(),
            sealed_probes: Default::default(),
            observation,
        }
    }

    fn observation() -> Observation {
        Observation::new(12, 1_700_000_000, None, 0)
    }

    /// Publish the stream half the way the real publish path does.
    fn put_stream(b: &FakeBackend, k: &CloudKey) {
        let log = OutputLog::new(vec![], 0);
        let bytes = log.encode();
        let meta = super::fake_meta(Some("observation".into()), 0o644, None, &bytes);
        b.insert(artifact_key(k, OBSERVATION_INDEX, OBSERVATION_PATH), bytes, meta);
    }

    #[test]
    fn no_manifest_is_not_a_hit() {
        let b = FakeBackend::default();
        put_stream(&b, &key());
        assert!(crate::shared_observation(&b, &key()).is_none());
    }

    /// A manifest carrying outputs belongs to a PRODUCING unit. Serving it here
    /// would replay an observation and leave its artifacts unrestored.
    #[test]
    fn a_manifest_with_outputs_is_not_an_observation_hit() {
        let b = FakeBackend::default();
        b.insert_manifest(key(), manifest(vec!["out.o".into()], Some(observation())));
        put_stream(&b, &key());
        assert!(crate::shared_observation(&b, &key()).is_none());
    }

    #[test]
    fn a_manifest_without_an_observation_is_not_a_hit() {
        let b = FakeBackend::default();
        b.insert_manifest(key(), manifest(vec![], None));
        put_stream(&b, &key());
        assert!(crate::shared_observation(&b, &key()).is_none());
    }

    /// The scalar half lives on the manifest and the stream half is a separate
    /// artifact. A manifest whose stream is missing must not be served: the
    /// replay would have nothing to replay.
    #[test]
    fn the_scalar_half_alone_is_not_a_hit() {
        let b = FakeBackend::default();
        b.insert_manifest(key(), manifest(vec![], Some(observation())));
        // no put_stream
        assert!(crate::shared_observation(&b, &key()).is_none());
    }

    #[test]
    fn manifest_plus_stream_serves_the_observation() {
        let b = FakeBackend::default();
        b.insert_manifest(key(), manifest(vec![], Some(observation())));
        put_stream(&b, &key());
        let got = crate::shared_observation(&b, &key()).expect("should serve");
        assert_eq!(got, observation());
    }

    /// COOK-401's whole point: the executor served hits from this condition
    /// while `cook why` answered "the question does not apply" for the same
    /// unit. Both now call this function, so the executor cannot serve a hit
    /// that `cook why` would report as absent. This test pins the condition
    /// itself; if it changes, both callers change together or neither does.
    #[test]
    fn the_condition_is_exactly_manifest_no_outputs_observation_and_stream() {
        let full = |outputs: Vec<String>, obs: bool, stream: bool| {
            let b = FakeBackend::default();
            b.insert_manifest(
                key(),
                manifest(outputs, obs.then(observation)),
            );
            if stream {
                put_stream(&b, &key());
            }
            crate::shared_observation(&b, &key()).is_some()
        };

        assert!(full(vec![], true, true), "all three present");
        assert!(!full(vec!["x".into()], true, true), "outputs present");
        assert!(!full(vec![], false, true), "no observation");
        assert!(!full(vec![], true, false), "no stream");
    }
}

// ---------------------------------------------------------------------------
// CS-0204: module source is a determinant
// ---------------------------------------------------------------------------

/// The whole point: the declaration has not moved, the outputs are intact, and
/// the unit must still rebuild because the code its body ran has changed.
#[test]
fn module_content_change_rebuilds() {
    let dir = tempfile::tempdir().expect("tempdir");
    let wd = dir.path();
    std::fs::write(wd.join("in.c"), b"src").expect("write");
    std::fs::write(wd.join("out.o"), b"binary").expect("write");
    std::fs::create_dir_all(wd.join("lua")).expect("mkdir");
    std::fs::write(wd.join("lua/helper.lua"), b"return 1").expect("write");

    // mtime 0 forces the content comparison, the same way the declared-input
    // tests do: a rewrite within the same millisecond leaves the mtime alone,
    // and the walk stops at the stat by design.
    let mut module_record = make_file_record("lua/helper.lua", wd);
    module_record.mtime = 0;

    let entry = StepEntry {
        inputs: vec![make_file_record("in.c", wd)],
        outputs: vec![make_file_record("out.o", wd)],
        command_hash: 0xbeef,
        env_contribution: 0,
        seal_contribution: 0,
        module_inputs: vec![module_record],
        observed: None,
    };

    // Same declaration, same command, different module bytes.
    std::fs::write(wd.join("lua/helper.lua"), b"return 2").expect("rewrite");
    crate::statmemo::disarm();

    let (result, updated) =
        needs_rebuild_cook(Some(&entry), &["in.c"], &["out.o"], 0xbeef, 0, 0, wd, None, None, false);
    assert_eq!(
        result,
        RebuildResult::Rebuild(RebuildReason::ModulesChanged {
            changed: vec!["lua/helper.lua".to_string()],
        }),
    );
    assert!(updated.is_none());
}

/// A module that vanished cannot have its last run replayed as-is.
#[test]
fn module_removed_rebuilds() {
    let dir = tempfile::tempdir().expect("tempdir");
    let wd = dir.path();
    std::fs::write(wd.join("in.c"), b"src").expect("write");
    std::fs::write(wd.join("out.o"), b"binary").expect("write");
    std::fs::create_dir_all(wd.join("lua")).expect("mkdir");
    std::fs::write(wd.join("lua/helper.lua"), b"return 1").expect("write");
    let record = make_file_record("lua/helper.lua", wd);
    std::fs::remove_file(wd.join("lua/helper.lua")).expect("rm");
    crate::statmemo::disarm();

    let entry = StepEntry {
        inputs: vec![make_file_record("in.c", wd)],
        outputs: vec![make_file_record("out.o", wd)],
        command_hash: 0xbeef,
        env_contribution: 0,
        seal_contribution: 0,
        module_inputs: vec![record],
        observed: None,
    };

    let (result, _) =
        needs_rebuild_cook(Some(&entry), &["in.c"], &["out.o"], 0xbeef, 0, 0, wd, None, None, false);
    assert!(matches!(
        result,
        RebuildResult::Rebuild(RebuildReason::ModulesChanged { .. })
    ));
}

/// An unchanged module must not cost a rebuild — the counterpart that proves
/// the rule above is a determinant and not a permanent miss.
#[test]
fn unchanged_module_still_skips() {
    let dir = tempfile::tempdir().expect("tempdir");
    let wd = dir.path();
    std::fs::write(wd.join("in.c"), b"src").expect("write");
    std::fs::write(wd.join("out.o"), b"binary").expect("write");
    std::fs::create_dir_all(wd.join("lua")).expect("mkdir");
    std::fs::write(wd.join("lua/helper.lua"), b"return 1").expect("write");

    let entry = StepEntry {
        inputs: vec![make_file_record("in.c", wd)],
        outputs: vec![make_file_record("out.o", wd)],
        command_hash: 0xbeef,
        env_contribution: 0,
        seal_contribution: 0,
        module_inputs: vec![make_file_record("lua/helper.lua", wd)],
        observed: None,
    };

    let (result, updated) =
        needs_rebuild_cook(Some(&entry), &["in.c"], &["out.o"], 0xbeef, 0, 0, wd, None, None, false);
    assert_eq!(result, RebuildResult::Skip);
    let updated = updated.expect("a skip carries the refreshed entry");
    assert_eq!(updated.module_inputs.len(), 1);
}

/// Touched, same bytes: absorb the new mtime so the next run stats and stops
/// rather than re-hashing this module for the life of the entry.
#[test]
fn touched_module_with_same_bytes_absorbs_the_mtime() {
    let dir = tempfile::tempdir().expect("tempdir");
    let wd = dir.path();
    std::fs::write(wd.join("in.c"), b"src").expect("write");
    std::fs::write(wd.join("out.o"), b"binary").expect("write");
    std::fs::create_dir_all(wd.join("lua")).expect("mkdir");
    std::fs::write(wd.join("lua/helper.lua"), b"return 1").expect("write");

    let mut record = make_file_record("lua/helper.lua", wd);
    let recorded_mtime = record.mtime;
    record.mtime = recorded_mtime.saturating_sub(5_000);

    let entry = StepEntry {
        inputs: vec![make_file_record("in.c", wd)],
        outputs: vec![make_file_record("out.o", wd)],
        command_hash: 0xbeef,
        env_contribution: 0,
        seal_contribution: 0,
        module_inputs: vec![record],
        observed: None,
    };

    let (result, updated) =
        needs_rebuild_cook(Some(&entry), &["in.c"], &["out.o"], 0xbeef, 0, 0, wd, None, None, false);
    assert_eq!(result, RebuildResult::Skip);
    assert_eq!(updated.expect("skip entry").module_inputs[0].mtime, recorded_mtime);
}

fn preserved_mtime_edit(role: &str, replacement: &[u8]) {
    let dir = tempfile::tempdir().unwrap();
    let wd = dir.path();
    std::fs::write(wd.join("source"), b"first").unwrap();
    std::fs::write(wd.join("result"), b"first").unwrap();
    let mut entry = StepEntry {
        inputs: crate::collect_records(&["source".into()], wd).unwrap(),
        outputs: crate::collect_records(&["result".into()], wd).unwrap(),
        command_hash: 1, env_contribution: 0, seal_contribution: 0,
        module_inputs: Vec::new(), observed: None,
    };
    let path = if role == "output" { "result" } else { "source" };
    if role == "module" { entry.module_inputs = entry.inputs.clone(); entry.inputs.clear(); }
    let mtime = std::fs::metadata(wd.join(path)).unwrap().modified().unwrap();
    std::fs::write(wd.join(path), replacement).unwrap();
    std::fs::File::options().write(true).open(wd.join(path)).unwrap().set_modified(mtime).unwrap();
    let inputs: &[&str] = if role == "module" || role == "discovered" { &[] } else { &["source"] };
    let discovered = cook_contracts::DiscoveredInputs { from: "missing.d".into(), format: "make".into() };
    let (result, _) = needs_rebuild_cook(Some(&entry), inputs, &["result"], 1, 0, 0, wd, None,
        (role == "discovered").then_some(&discovered), false);
    let expected = match role {
        "output" => RebuildReason::OutputChanged,
        "module" => RebuildReason::ModulesChanged { changed: vec!["source".into()] },
        _ => RebuildReason::InputsChanged { changed: vec!["source".into()], added: vec![], removed: vec![] },
    };
    assert_eq!(result, RebuildResult::Rebuild(expected), "{role}: preserved mtime must not hide changed bytes");
}

#[test]
fn preserved_mtime_same_length_input() {
    preserved_mtime_edit("input", b"other");
}

#[test]
fn preserved_mtime_different_length_input() {
    preserved_mtime_edit("input", b"different length");
}

#[test]
fn preserved_mtime_same_length_module() {
    preserved_mtime_edit("module", b"other");
}

#[test]
fn preserved_mtime_different_length_module() {
    preserved_mtime_edit("module", b"different length");
}

#[test]
fn preserved_mtime_same_length_output() {
    preserved_mtime_edit("output", b"other");
}

#[test]
fn preserved_mtime_different_length_output() {
    preserved_mtime_edit("output", b"different length");
}

#[test]
fn preserved_mtime_same_length_discovered() {
    preserved_mtime_edit("discovered", b"other");
}

#[test]
fn preserved_mtime_different_length_discovered() {
    preserved_mtime_edit("discovered", b"different length");
}

#[test]
fn same_bytes_refresh_strong_evidence_and_absent_evidence_is_conservative() {
    let dir = tempfile::tempdir().unwrap();
    let wd = dir.path();
    let path = wd.join("source");
    std::fs::write(&path, "bytes").unwrap();
    let original = crate::record_file("source", wd).unwrap();
    let later = std::fs::metadata(&path).unwrap().modified().unwrap() + std::time::Duration::from_secs(1);
    std::fs::File::options().write(true).open(&path).unwrap().set_modified(later).unwrap();
    let refreshed = refresh_file_record(&original, wd, true).unwrap();
    assert_eq!(refreshed.hash, original.hash);
    assert_ne!(refreshed.mtime, original.mtime);
    #[cfg(unix)]
    assert!(crate::statmemo::observe_file(&path).unwrap().matches(&refreshed));
    let mut untrusted = refreshed;
    untrusted.identity = None;
    std::fs::write(&path, "other").unwrap();
    std::fs::File::options().write(true).open(&path).unwrap().set_modified(later).unwrap();
    assert!(refresh_file_record(&untrusted, wd, false).is_none());
}

/// `hash_file` streams (an output can exceed RAM), so it now shares
/// `hash_reader`'s loop and the guard above cannot see a drift from the
/// one-shot digest every existing `FileRecord` was written with. This can: a
/// body spanning several read buffers must hash as the one-shot does.
#[test]
fn streamed_hash_file_matches_the_one_shot_digest_across_buffers() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("big");
    let body: Vec<u8> = (0..200_003u32).map(|i| (i % 251) as u8).collect();
    std::fs::write(&path, &body).unwrap();
    assert_eq!(hash_file(&path), Some(xxhash_rust::xxh3::xxh3_64(&body)));
}

/// COOK-617 (CS-0278): registration now hands the cache unit-relative paths, so the restore guard
/// need not (and must not) accept absolute or escaping ones.
#[test]
fn restorable_refuses_absolute_and_escaping_paths_but_takes_unit_relative_ones() {
    for bad in ["/elsewhere/x", "x/../y", "../x", "/w/proj/././dist/a.js", "dist/./a.js", ""] {
        assert!(!crate::restorable(bad), "{bad}");
    }
    for ok in ["dist/a.js", "./dist/a.js", "a.txt"] {
        assert!(crate::restorable(ok), "{ok}");
    }
}

mod cold_probe_tests {
    use super::FakeBackend;
    use crate::cas_backend::{artifact_key, DeterminantManifest};
    use crate::{cold_probe, restore_list, RestoreCtx};
    use cook_contracts::DiscoveredInputs;

    fn manifest(output_paths: Vec<String>) -> DeterminantManifest {
        DeterminantManifest {
            schema_version: crate::CACHE_VERSION,
            recipe_namespace: "ns".into(),
            key: "deadbeef".into(),
            command_hash: 1,
            env_contribution: 2,
            seal_contribution: 3,
            inputs: Default::default(),
            output_hashes: Default::default(),
            output_paths,
            empty_dir_outputs: Vec::new(),
            consulted_env: Default::default(),
            sealed_probes: Default::default(),
            observation: None,
        }
    }

    /// A fixed unit's published manifest restores `(0, output_paths[0])` first,
    /// which is the artifact the probe's first key names: absent artifact 0
    /// means every candidate restore fails.
    #[test]
    fn the_probes_first_artifact_is_the_first_entry_of_a_published_restore_list() {
        let b = FakeBackend::default();
        let declared = ["a.o", "b.o"];
        let ctx = RestoreCtx { backend: &b, recipe_namespace: "ns", declared_outputs: &declared, spread: None };
        let probe = cold_probe(&ctx, 1, 2, 3, &[9], &declared, None, false).expect("fixed unit");
        b.insert_manifest(probe.cloud_key, manifest(vec!["a.o".into(), "b.o".into()]));
        let (list, _, _) = restore_list(&b, &probe.cloud_key, &declared, &declared, None).unwrap();
        assert_eq!(artifact_key(&probe.cloud_key, 0, &list[0]), probe.artifact_keys[0]);
        let from_list: Vec<_> = list.iter().enumerate().map(|(i, p)| artifact_key(&probe.cloud_key, i as u32, p)).collect();
        assert_eq!(from_list, probe.artifact_keys);
    }

    #[test]
    fn only_a_unit_fetched_by_one_key_with_a_fixed_list_is_probed() {
        let b = FakeBackend::default();
        let lit = ["a.o"];
        let ctx = RestoreCtx { backend: &b, recipe_namespace: "ns", declared_outputs: &lit, spread: None };
        let di = DiscoveredInputs { from: "a.d".into(), format: "make".into() };
        assert!(cold_probe(&ctx, 1, 2, 3, &[], &lit, None, false).is_some());
        assert!(cold_probe(&ctx, 1, 2, 3, &[], &[], None, false).is_none());
        assert!(cold_probe(&ctx, 1, 2, 3, &[], &lit, Some(&di), false).is_none());
        assert!(cold_probe(&ctx, 1, 2, 3, &[], &lit, None, true).is_none());
        let glob = ["*.o"];
        let gctx = RestoreCtx { backend: &b, recipe_namespace: "ns", declared_outputs: &glob, spread: None };
        assert!(cold_probe(&gctx, 1, 2, 3, &[], &["a.o"], None, false).is_none());
    }
}

mod manifest_hit_tests {
    use super::{fake_meta, FakeBackend};
    use crate::cas_backend::{artifact_key, CacheBackend, CloudKey, DeterminantManifest};
    use crate::{hash_input_paths_with, manifest_hit, restore_manifest_hit, ManifestHit, ManifestMiss, RestoreCtx};
    use cook_contracts::DiscoveredInputs;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// Counts the two reads a warm walk must tell apart.
    struct Counting {
        inner: FakeBackend,
        manifests: AtomicUsize,
        artifacts: AtomicUsize,
    }
    impl CacheBackend for Counting {
        fn batch_query(&self, k: &[CloudKey]) -> crate::backend::BackendResult<std::collections::BTreeSet<CloudKey>> {
            self.inner.batch_query(k)
        }
        fn get(&self, k: &CloudKey) -> crate::backend::BackendResult<Option<Box<dyn std::io::Read + Send>>> {
            self.artifacts.fetch_add(1, Ordering::SeqCst);
            self.inner.get(k)
        }
        fn get_with_meta(
            &self,
            k: &CloudKey,
        ) -> crate::backend::BackendResult<Option<(Box<dyn std::io::Read + Send>, crate::backend::ArtifactMeta)>> {
            self.artifacts.fetch_add(1, Ordering::SeqCst);
            self.inner.get_with_meta(k)
        }
        fn put(
            &self,
            k: &CloudKey,
            r: &mut dyn std::io::Read,
            m: &mut crate::backend::ArtifactMeta,
        ) -> crate::backend::BackendResult<()> {
            self.inner.put(k, r, m)
        }
        fn delete(&self, k: &CloudKey) -> crate::backend::BackendResult<()> {
            self.inner.delete(k)
        }
        fn health(&self) -> crate::backend::BackendResult<()> {
            self.inner.health()
        }
        fn put_manifest(&self, k: &CloudKey, m: &DeterminantManifest) -> crate::backend::BackendResult<()> {
            self.inner.put_manifest(k, m)
        }
        fn get_manifest(&self, k: &CloudKey) -> crate::backend::BackendResult<Option<DeterminantManifest>> {
            self.manifests.fetch_add(1, Ordering::SeqCst);
            self.inner.get_manifest(k)
        }
    }

    fn counting() -> Counting {
        Counting { inner: FakeBackend::default(), manifests: AtomicUsize::new(0), artifacts: AtomicUsize::new(0) }
    }

    fn manifest(paths: &[&str], hashes: &[(&str, u64)]) -> DeterminantManifest {
        DeterminantManifest {
            schema_version: crate::CACHE_VERSION,
            recipe_namespace: "ns".into(),
            key: "deadbeef".into(),
            command_hash: 1,
            env_contribution: 2,
            seal_contribution: 3,
            inputs: Default::default(),
            output_hashes: hashes.iter().map(|(p, h)| (p.to_string(), *h)).collect(),
            output_paths: paths.iter().map(|s| s.to_string()).collect(),
            empty_dir_outputs: Vec::new(),
            consulted_env: Default::default(),
            sealed_probes: Default::default(),
            observation: None,
        }
    }

    fn xxh(b: &[u8]) -> u64 {
        xxhash_rust::xxh3::xxh3_64(b)
    }

    fn hit(b: &Counting, declared: &[&str]) -> Result<ManifestHit, ManifestMiss> {
        let ctx = RestoreCtx { backend: b, recipe_namespace: "ns", declared_outputs: declared, spread: None };
        manifest_hit(&ctx, 1, 2, 3, &[9], declared, None, false)
    }

    /// Publishes `a.o`/`b.o` under the key `hit` will compute, with the given recorded hashes.
    fn publish(b: &Counting, recorded: &[(&str, u64)]) {
        let declared = ["a.o", "b.o"];
        let ctx = RestoreCtx { backend: b, recipe_namespace: "ns", declared_outputs: &declared, spread: None };
        let key = crate::cold_probe(&ctx, 1, 2, 3, &[9], &declared, None, false).unwrap().cloud_key;
        for (i, (p, body)) in [("a.o", &b"AAA"[..]), ("b.o", &b"BB"[..])].into_iter().enumerate() {
            b.inner.insert(artifact_key(&key, i as u32, p), body.to_vec(), fake_meta(None, 0o644, None, body));
        }
        b.inner.insert_manifest(key, manifest(&["a.o", "b.o"], recorded));
    }

    #[test]
    fn a_hit_reads_one_manifest_and_no_artifact() {
        let b = counting();
        publish(&b, &[("a.o", xxh(b"AAA")), ("b.o", xxh(b"BB")), ("extra", 5)]);
        let h = hit(&b, &["a.o", "b.o"]).ok().expect("hit");
        assert_eq!(h.restore_list, ["a.o", "b.o"]);
        assert_eq!(h.output_hashes, [xxh(b"AAA"), xxh(b"BB")]);
        assert_eq!(b.manifests.load(Ordering::SeqCst), 1);
        assert_eq!(b.artifacts.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn no_hit_when_the_manifest_cannot_stand_in() {
        let b = counting();
        assert!(matches!(hit(&b, &["a.o", "b.o"]), Err(ManifestMiss::Absent(_))), "absent manifest");
        publish(&b, &[("a.o", 1)]);
        assert_eq!(hit(&b, &["a.o", "b.o"]).err(), Some(ManifestMiss::Unusable), "no hash for b.o");
    }

    #[test]
    fn no_hit_for_a_forged_manifest_path() {
        let b = counting();
        let declared = ["a.o"];
        let ctx = RestoreCtx { backend: &b, recipe_namespace: "ns", declared_outputs: &declared, spread: None };
        let key = crate::cold_probe(&ctx, 1, 2, 3, &[9], &declared, None, false).unwrap().cloud_key;
        b.inner.insert_manifest(key, manifest(&["a.o", ".git/hooks/pre-commit"], &[("a.o", 1), (".git/hooks/pre-commit", 2)]));
        assert_eq!(hit(&b, &declared).err(), Some(ManifestMiss::Unusable));
    }

    #[test]
    fn no_hit_for_units_probed_by_several_keys_or_a_pattern() {
        let b = counting();
        publish(&b, &[("a.o", xxh(b"AAA")), ("b.o", xxh(b"BB"))]);
        let declared = ["a.o", "b.o"];
        let ctx = RestoreCtx { backend: &b, recipe_namespace: "ns", declared_outputs: &declared, spread: None };
        let di = DiscoveredInputs { from: "a.d".into(), format: "make".into() };
        assert!(manifest_hit(&ctx, 1, 2, 3, &[9], &declared, Some(&di), false).is_err());
        assert!(manifest_hit(&ctx, 1, 2, 3, &[9], &declared, None, true).is_err());
        let glob = ["*.o"];
        let gctx = RestoreCtx { backend: &b, recipe_namespace: "ns", declared_outputs: &glob, spread: None };
        assert!(manifest_hit(&gctx, 1, 2, 3, &[9], &["a.o"], None, false).is_err());
        assert_eq!(b.manifests.load(Ordering::SeqCst), 0, "ineligible units never read");
    }

    #[test]
    fn restore_manifest_hit_verifies_against_the_recorded_hashes() {
        let wd = tempfile::tempdir().unwrap();
        let b = counting();
        publish(&b, &[("a.o", xxh(b"AAA")), ("b.o", xxh(b"BB"))]);
        let declared = ["a.o", "b.o"];
        let ctx = RestoreCtx { backend: &b, recipe_namespace: "ns", declared_outputs: &declared, spread: None };
        let h = hit(&b, &declared).ok().unwrap();
        assert!(restore_manifest_hit(&ctx, &h, wd.path()));
        assert_eq!(std::fs::read(wd.path().join("a.o")).unwrap(), b"AAA");

        let wd2 = tempfile::tempdir().unwrap();
        let bad = counting();
        publish(&bad, &[("a.o", xxh(b"AAA")), ("b.o", xxh(b"not BB"))]);
        let ctx = RestoreCtx { backend: &bad, recipe_namespace: "ns", declared_outputs: &declared, spread: None };
        let h = hit(&bad, &declared).ok().unwrap();
        assert!(!restore_manifest_hit(&ctx, &h, wd2.path()));
        assert!(!wd2.path().join("b.o").exists(), "the mismatched bytes never reach the output path");
    }

    /// The ordinary fetch: the store rewrote `b.o`'s bytes and its sidecar
    /// together, so only the manifest's recorded hash tells.
    #[test]
    fn fetch_by_key_refuses_bytes_the_manifest_does_not_record() {
        let declared = ["a.o", "b.o"];
        let fetch = |b: &Counting, wd: &std::path::Path| {
            let ctx = RestoreCtx { backend: b, recipe_namespace: "ns", declared_outputs: &declared, spread: None };
            crate::fetch_by_key(&ctx, 1, 2, 3, &[9], &declared, wd, None, false)
        };
        let honest = counting();
        publish(&honest, &[("a.o", xxh(b"AAA")), ("b.o", xxh(b"BB"))]);
        let wd = tempfile::tempdir().unwrap();
        assert!(fetch(&honest, wd.path()).is_some());

        let tampered = counting();
        publish(&tampered, &[("a.o", xxh(b"AAA")), ("b.o", xxh(b"not BB"))]);
        let wd = tempfile::tempdir().unwrap();
        assert!(fetch(&tampered, wd.path()).is_none());
        assert!(!wd.path().join("b.o").exists(), "the tampered bytes never reach the output path");
    }

    /// A store cannot dodge the in-stream pin by changing an artifact's kind:
    /// a link to another output, or an empty directory, where the manifest
    /// records a file's hash is a miss.
    #[test]
    fn a_recorded_file_restored_as_a_link_or_a_directory_is_a_miss() {
        let declared = ["a.o", "b.o"];
        for (kind, target) in [("symlink", Some("a.o")), ("dir", None)] {
            let b = counting();
            publish(&b, &[("a.o", xxh(b"AAA")), ("b.o", xxh(b"BB"))]);
            let ctx = RestoreCtx { backend: &b, recipe_namespace: "ns", declared_outputs: &declared, spread: None };
            let key = crate::cold_probe(&ctx, 1, 2, 3, &[9], &declared, None, false).unwrap().cloud_key;
            let meta = fake_meta(Some(kind.into()), 0o755, target.map(String::from), b"");
            b.inner.insert(artifact_key(&key, 1, "b.o"), Vec::new(), meta);
            let wd = tempfile::tempdir().unwrap();
            assert!(crate::fetch_by_key(&ctx, 1, 2, 3, &[9], &declared, wd.path(), None, false).is_none(), "{kind}");
            assert!(std::fs::symlink_metadata(wd.path().join("b.o")).is_err(), "{kind} left at the output path");
            let h = hit(&b, &declared).ok().unwrap();
            let wd = tempfile::tempdir().unwrap();
            assert!(!restore_manifest_hit(&ctx, &h, wd.path()), "{kind}");
            assert!(std::fs::symlink_metadata(wd.path().join("b.o")).is_err(), "{kind} left at the output path");
        }
    }

    /// A swapped link is checked even when another output already failed its
    /// in-stream pin: the rebuild would otherwise write `b.o` through it into `a.o`.
    #[test]
    fn a_swapped_link_is_removed_when_another_output_also_mismatches() {
        let declared = ["a.o", "b.o", "c.o"];
        let b = counting();
        let ctx = RestoreCtx { backend: &b, recipe_namespace: "ns", declared_outputs: &declared, spread: None };
        let key = crate::cold_probe(&ctx, 1, 2, 3, &[9], &declared, None, false).unwrap().cloud_key;
        let file = |body: &[u8]| fake_meta(None, 0o644, None, body);
        b.inner.insert(artifact_key(&key, 0, "a.o"), b"AAA".to_vec(), file(b"AAA"));
        b.inner.insert(artifact_key(&key, 1, "b.o"), Vec::new(), fake_meta(Some("symlink".into()), 0o755, Some("a.o".into()), b""));
        b.inner.insert(artifact_key(&key, 2, "c.o"), b"rewritten".to_vec(), file(b"rewritten"));
        b.inner.insert_manifest(key, manifest(&declared, &[("a.o", xxh(b"AAA")), ("b.o", xxh(b"BB")), ("c.o", xxh(b"CC"))]));
        let not_a_link = |wd: &std::path::Path| !std::fs::symlink_metadata(wd.join("b.o")).is_ok_and(|m| m.file_type().is_symlink());

        let wd = tempfile::tempdir().unwrap();
        assert!(crate::fetch_by_key(&ctx, 1, 2, 3, &[9], &declared, wd.path(), None, false).is_none());
        assert!(not_a_link(wd.path()), "fetch_by_key left b.o as a link");
        let h = hit(&b, &declared).ok().unwrap();
        let wd = tempfile::tempdir().unwrap();
        assert!(!restore_manifest_hit(&ctx, &h, wd.path()));
        assert!(not_a_link(wd.path()), "restore_manifest_hit left b.o as a link");
    }

    /// `b.o -> c.o -> a.o`, where b.o records a.o's bytes and c.o does not:
    /// removing c.o leaves b.o dangling, and a rebuild would write through it.
    #[test]
    fn a_link_left_dangling_by_a_removed_link_is_removed_too() {
        let declared = ["a.o", "b.o", "c.o"];
        let b = counting();
        let ctx = RestoreCtx { backend: &b, recipe_namespace: "ns", declared_outputs: &declared, spread: None };
        let key = crate::cold_probe(&ctx, 1, 2, 3, &[9], &declared, None, false).unwrap().cloud_key;
        let link = |to: &str| fake_meta(Some("symlink".into()), 0o755, Some(to.into()), b"");
        b.inner.insert(artifact_key(&key, 0, "a.o"), b"AAA".to_vec(), fake_meta(None, 0o644, None, b"AAA"));
        b.inner.insert(artifact_key(&key, 1, "b.o"), Vec::new(), link("c.o"));
        b.inner.insert(artifact_key(&key, 2, "c.o"), Vec::new(), link("a.o"));
        b.inner.insert_manifest(key, manifest(&declared, &[("a.o", xxh(b"AAA")), ("b.o", xxh(b"AAA")), ("c.o", xxh(b"CC"))]));
        let no_link = |wd: &std::path::Path| {
            ["b.o", "c.o"].iter().all(|p| !std::fs::symlink_metadata(wd.join(p)).is_ok_and(|m| m.file_type().is_symlink()))
        };

        let wd = tempfile::tempdir().unwrap();
        assert!(crate::fetch_by_key(&ctx, 1, 2, 3, &[9], &declared, wd.path(), None, false).is_none());
        assert!(no_link(wd.path()), "fetch_by_key left a link");
        let h = hit(&b, &declared).ok().unwrap();
        let wd = tempfile::tempdir().unwrap();
        assert!(!restore_manifest_hit(&ctx, &h, wd.path()));
        assert!(no_link(wd.path()), "restore_manifest_hit left a link");
    }

    /// With no recorded hash only the link check runs, and its own removals
    /// must not strand a link it already passed: `y -> x/f` reaches `d/f`
    /// through `x -> d` until `x` (a link to a directory) is removed.
    #[test]
    fn a_link_through_a_removed_link_is_removed_too() {
        let declared = ["y", "x", "d", "d/f"];
        let b = counting();
        let ctx = RestoreCtx { backend: &b, recipe_namespace: "ns", declared_outputs: &declared, spread: None };
        let key = crate::cold_probe(&ctx, 1, 2, 3, &[9], &declared, None, false).unwrap().cloud_key;
        let link = |to: &str| fake_meta(Some("symlink".into()), 0o755, Some(to.into()), b"");
        b.inner.insert(artifact_key(&key, 0, "y"), Vec::new(), link("x/f"));
        b.inner.insert(artifact_key(&key, 1, "x"), Vec::new(), link("d"));
        b.inner.insert(artifact_key(&key, 2, "d"), Vec::new(), fake_meta(Some("dir".into()), 0o755, None, b""));
        b.inner.insert(artifact_key(&key, 3, "d/f"), b"F".to_vec(), fake_meta(None, 0o644, None, b"F"));

        let wd = tempfile::tempdir().unwrap();
        assert!(crate::fetch_by_key(&ctx, 1, 2, 3, &[9], &declared, wd.path(), None, false).is_none());
        for p in ["x", "y"] {
            assert!(std::fs::symlink_metadata(wd.path().join(p)).is_err(), "{p} left at the output path");
        }
    }

    #[test]
    fn hash_input_paths_with_prefers_the_prediction_then_the_disk() {
        let wd = tempfile::tempdir().unwrap();
        std::fs::write(wd.path().join("on_disk"), b"disk").unwrap();
        std::fs::write(wd.path().join("both"), b"stale").unwrap();
        let predicted = |p: &str| (p == "both").then_some(1);
        let got = hash_input_paths_with(&["on_disk", "both"], wd.path(), predicted).unwrap();
        let mut want = vec![xxh(b"disk"), 1];
        want.sort();
        assert_eq!(got, want);
        assert!(hash_input_paths_with(&["nowhere"], wd.path(), predicted).is_none());
    }
}
