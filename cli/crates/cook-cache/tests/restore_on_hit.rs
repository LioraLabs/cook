//! Integration tests for 2026-05-02 addendum spec §5.2:
//! `needs_rebuild_cook` restores drifted on-disk output bytes from the
//! backend rather than rebuilding, when the cache entry's hashes still
//! match the current step.

use std::collections::BTreeSet;
use std::sync::Arc;

use cook_cache::backend::{
    artifact_key, cloud_key, put_bytes, ArtifactMeta, CacheBackend, CloudKeyInputs, LocalBackend,
};
use cook_cache::store::{FileRecord, StepEntry, CACHE_VERSION};
use cook_cache::{
    check::{needs_rebuild_cook, RebuildResult, RestoreCtx},
    RebuildReason,
};
use filetime::{set_file_mtime, FileTime};

fn write(p: &std::path::Path, bytes: &[u8]) {
    std::fs::write(p, bytes).expect("write");
}

// Force a deterministic mtime so the cache's mtime fast-path can't match
// across two writes that land in the same filesystem mtime tick.
fn stamp(p: &std::path::Path, secs: i64) {
    set_file_mtime(p, FileTime::from_unix_time(secs, 0)).expect("stamp mtime");
}

#[test]
fn restore_on_hit_writes_bytes_back_to_disk_and_returns_skip() {
    let workspace = tempfile::tempdir().expect("workspace tempdir");
    let store_dir = tempfile::tempdir().expect("store tempdir");
    let backend: Arc<dyn CacheBackend> =
        Arc::new(LocalBackend::new(store_dir.path().to_path_buf()));

    let wd = workspace.path();
    write(&wd.join("in.c"), b"int main(){}");
    write(&wd.join("out.o"), b"correct-bytes");
    stamp(&wd.join("out.o"), 1_000_000_000);

    let in_hash = xxhash_rust::xxh3::xxh3_64(b"int main(){}");
    let in_record = FileRecord {
        identity: None, path: "in.c".into(),
        mtime: cook_cache::stat_mtime(&wd.join("in.c")).unwrap(),
        hash: in_hash,
    };
    let out_record = FileRecord {
        identity: None, path: "out.o".into(),
        mtime: cook_cache::stat_mtime(&wd.join("out.o")).unwrap(),
        hash: xxhash_rust::xxh3::xxh3_64(b"correct-bytes"),
    };

    let recipe_namespace = "proj/Cookfile::build";
    let mut sorted = vec![in_hash];
    sorted.sort();
    let cloud_k = cloud_key(&CloudKeyInputs {
        schema_version: CACHE_VERSION,
        recipe_namespace,
        command_hash: 0xbeef,
        env_contribution: 0,
        seal_contribution: 0,
        declared_outputs: &["**"],
        sorted_input_content_hashes: &sorted,
    });
    let artifact_k = artifact_key(&cloud_k, 0, "out.o");

    // Seed the artifact store with the correct bytes.
    let mut meta = ArtifactMeta {
        recipe_namespace: recipe_namespace.into(),
        command_hash: 0xbeef,
        env_contribution: 0,
        seal_contribution: 0,
        schema_version: CACHE_VERSION,
        size_bytes: 13,
        tags: BTreeSet::new(),
        consulted_env_keys: BTreeSet::new(),
        output_index: 0,
        output_path: "out.o".into(),
        content_hash: ArtifactMeta::zero_content_hash(),
        kind: None,
        mode: ArtifactMeta::default_mode(),
        target: None,
    };
    put_bytes(backend.as_ref(), &artifact_k, b"correct-bytes", &mut meta)
        .expect("seed put");

    // Simulate variant-toggle drift: overwrite with stale bytes, and force a
    // distinct mtime so the cache's mtime fast-path doesn't short-circuit
    // (the two writes can otherwise land in the same fs mtime tick).
    write(&wd.join("out.o"), b"stale-variant");
    stamp(&wd.join("out.o"), 2_000_000_000);

    let entry = StepEntry {
        inputs: vec![in_record],
        outputs: vec![out_record],
        command_hash: 0xbeef,
        env_contribution: 0,
        seal_contribution: 0,
        module_inputs: Vec::new(),
        observed: None,
    };

    let ctx = RestoreCtx {
        backend: backend.as_ref(),
        recipe_namespace,
        declared_outputs: &["**"],
        spread: None,
    };
    let (result, _) = needs_rebuild_cook(
        Some(&entry),
        &["in.c"],
        &["out.o"],
        0xbeef,
        0,
        0,
        wd,
        Some(&ctx),
        None,
        false,
    );

    assert_eq!(result, RebuildResult::Skip);
    let on_disk = std::fs::read(wd.join("out.o")).expect("read out.o");
    assert_eq!(
        on_disk, b"correct-bytes",
        "bytes must be restored from artifact store"
    );
}

#[test]
fn restore_miss_falls_through_to_output_changed() {
    let workspace = tempfile::tempdir().expect("workspace");
    let store_dir = tempfile::tempdir().expect("store");
    let backend: Arc<dyn CacheBackend> =
        Arc::new(LocalBackend::new(store_dir.path().to_path_buf()));

    let wd = workspace.path();
    write(&wd.join("in.c"), b"int main(){}");
    write(&wd.join("out.o"), b"stale");

    let in_hash = xxhash_rust::xxh3::xxh3_64(b"int main(){}");
    let in_record = FileRecord {
        identity: None, path: "in.c".into(),
        mtime: cook_cache::stat_mtime(&wd.join("in.c")).unwrap(),
        hash: in_hash,
    };
    let out_record = FileRecord {
        identity: None, path: "out.o".into(),
        mtime: 0,
        hash: xxhash_rust::xxh3::xxh3_64(b"different"),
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

    let ctx = RestoreCtx {
        backend: backend.as_ref(),
        recipe_namespace: "proj/Cookfile::build",
        declared_outputs: &["**"],
        spread: None,
    };
    let (result, _) = needs_rebuild_cook(
        Some(&entry),
        &["in.c"],
        &["out.o"],
        0xbeef,
        0,
        0,
        wd,
        Some(&ctx),
        None,
        false,
    );

    assert!(matches!(
        result,
        RebuildResult::Rebuild(RebuildReason::OutputChanged)
    ));
}

#[test]
fn restore_rejects_tampered_backend_bytes() {
    // Regression: pre-fix, `try_restore` wrote whatever the backend
    // returned to disk without verifying its hash. A remote/shared
    // backend that returned attacker-controlled bytes for a hit key
    // would silently install them. Post-fix, the byte hash MUST be
    // compared against `entry.outputs[idx].hash` and a mismatch MUST
    // fall through to the rebuild path. See spec §8.6 cache integrity.
    let workspace = tempfile::tempdir().expect("workspace");
    let store_dir = tempfile::tempdir().expect("store");
    let backend: Arc<dyn CacheBackend> =
        Arc::new(LocalBackend::new(store_dir.path().to_path_buf()));

    let wd = workspace.path();
    write(&wd.join("in.c"), b"int main(){}");
    // out.o: real prior content; our cached FileRecord pins this hash.
    write(&wd.join("out.o"), b"correct-bytes");
    stamp(&wd.join("out.o"), 1_000_000_000);

    let in_hash = xxhash_rust::xxh3::xxh3_64(b"int main(){}");
    let in_record = FileRecord {
        identity: None, path: "in.c".into(),
        mtime: cook_cache::stat_mtime(&wd.join("in.c")).unwrap(),
        hash: in_hash,
    };
    let real_out_hash = xxhash_rust::xxh3::xxh3_64(b"correct-bytes");
    let out_record = FileRecord {
        identity: None, path: "out.o".into(),
        mtime: cook_cache::stat_mtime(&wd.join("out.o")).unwrap(),
        hash: real_out_hash,
    };

    let recipe_namespace = "proj/Cookfile::build";
    let mut sorted = vec![in_hash];
    sorted.sort();
    let cloud_k = cloud_key(&CloudKeyInputs {
        schema_version: CACHE_VERSION,
        recipe_namespace,
        command_hash: 0xbeef,
        env_contribution: 0,
        seal_contribution: 0,
        declared_outputs: &["**"],
        sorted_input_content_hashes: &sorted,
    });
    let artifact_k = artifact_key(&cloud_k, 0, "out.o");

    // Seed the backend with TAMPERED bytes whose hash does NOT match
    // `out_record.hash`. This simulates a malicious or corrupted remote
    // backend response under the artifact key for which the engine has
    // a legitimate cache hit signal.
    let tampered = b"TAMPERED-BY-AUDIT";
    let mut meta = ArtifactMeta {
        recipe_namespace: recipe_namespace.into(),
        command_hash: 0xbeef,
        env_contribution: 0,
        seal_contribution: 0,
        schema_version: CACHE_VERSION,
        size_bytes: tampered.len() as u64,
        tags: BTreeSet::new(),
        consulted_env_keys: BTreeSet::new(),
        output_index: 0,
        output_path: "out.o".into(),
        content_hash: ArtifactMeta::zero_content_hash(),
        kind: None,
        mode: ArtifactMeta::default_mode(),
        target: None,
    };
    put_bytes(backend.as_ref(), &artifact_k, tampered, &mut meta)
        .expect("seed put with tampered bytes");

    // Force the restore-on-hit path: drift the on-disk output so its
    // hash no longer matches `out_record.hash`. Stamp a distinct mtime
    // so the cache's mtime fast-path doesn't short-circuit.
    write(&wd.join("out.o"), b"stale-variant");
    stamp(&wd.join("out.o"), 2_000_000_000);

    let entry = StepEntry {
        inputs: vec![in_record],
        outputs: vec![out_record],
        command_hash: 0xbeef,
        env_contribution: 0,
        seal_contribution: 0,
        module_inputs: Vec::new(),
        observed: None,
    };

    let ctx = RestoreCtx {
        backend: backend.as_ref(),
        recipe_namespace,
        declared_outputs: &["**"],
        spread: None,
    };
    let (result, updated) = needs_rebuild_cook(
        Some(&entry),
        &["in.c"],
        &["out.o"],
        0xbeef,
        0,
        0,
        wd,
        Some(&ctx),
        None,
        false,
    );

    // The hash mismatch MUST be treated as a restore miss, which falls
    // through to OutputChanged (since the on-disk file existed but had
    // drifted bytes).
    assert!(
        matches!(result, RebuildResult::Rebuild(RebuildReason::OutputChanged)),
        "tampered backend bytes must be rejected: got {result:?}"
    );
    assert!(updated.is_none(), "rebuild path must not return an updated entry");

    // The on-disk file MUST NOT be overwritten with the tampered bytes.
    let on_disk = std::fs::read(wd.join("out.o")).expect("read out.o");
    assert_ne!(
        on_disk, tampered,
        "on-disk bytes must not have been replaced with tampered bytes"
    );
}

#[test]
fn restore_with_no_ctx_returns_output_changed() {
    // Without a RestoreCtx, drift behavior MUST match the pre-amendment code.
    let workspace = tempfile::tempdir().expect("workspace");
    let wd = workspace.path();
    write(&wd.join("in.c"), b"int main(){}");
    write(&wd.join("out.o"), b"stale");

    let in_hash = xxhash_rust::xxh3::xxh3_64(b"int main(){}");
    let in_record = FileRecord {
        identity: None, path: "in.c".into(),
        mtime: cook_cache::stat_mtime(&wd.join("in.c")).unwrap(),
        hash: in_hash,
    };
    let out_record = FileRecord {
        identity: None, path: "out.o".into(),
        mtime: 0,
        hash: xxhash_rust::xxh3::xxh3_64(b"different"),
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

    let (result, _) = needs_rebuild_cook(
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

    assert!(matches!(
        result,
        RebuildResult::Rebuild(RebuildReason::OutputChanged)
    ));
}

#[test]
fn a_local_restore_refuses_a_link_where_the_entry_records_other_bytes() {
    // The local store serves b.o as a link to a.o, which does reach a file, but
    // not b.o's recorded bytes: a hit would let the rebuild-free run keep a.o's
    // bytes under b.o, and a later rebuild write b.o through the link into a.o.
    let workspace = tempfile::tempdir().expect("workspace");
    let store_dir = tempfile::tempdir().expect("store");
    let backend = LocalBackend::new(store_dir.path().to_path_buf());
    let wd = workspace.path();
    write(&wd.join("in.c"), b"int main(){}");
    let in_hash = xxhash_rust::xxh3::xxh3_64(b"int main(){}");
    let rec = |path: &str, hash: u64| FileRecord { identity: None, path: path.into(), mtime: 1, hash };
    let ns = "proj/Cookfile::build";
    let cloud_k = cloud_key(&CloudKeyInputs {
        schema_version: CACHE_VERSION,
        recipe_namespace: ns,
        command_hash: 0xbeef,
        env_contribution: 0,
        seal_contribution: 0,
        declared_outputs: &["**"],
        sorted_input_content_hashes: &[in_hash],
    });
    let put = |idx: u32, path: &str, bytes: &[u8], kind: Option<&str>, target: Option<&str>| {
        let mut meta = ArtifactMeta {
            recipe_namespace: ns.into(),
            command_hash: 0xbeef,
            env_contribution: 0,
            seal_contribution: 0,
            schema_version: CACHE_VERSION,
            size_bytes: bytes.len() as u64,
            tags: BTreeSet::new(),
            consulted_env_keys: BTreeSet::new(),
            output_index: idx,
            output_path: path.into(),
            content_hash: ArtifactMeta::zero_content_hash(),
            kind: kind.map(String::from),
            mode: ArtifactMeta::default_mode(),
            target: target.map(String::from),
        };
        put_bytes(&backend, &artifact_key(&cloud_k, idx, path), bytes, &mut meta).expect("seed");
    };
    put(0, "a.o", b"AAA", None, None);
    put(1, "b.o", b"", Some("symlink"), Some("a.o"));
    let entry = StepEntry {
        inputs: vec![FileRecord { identity: None, path: "in.c".into(), mtime: cook_cache::stat_mtime(&wd.join("in.c")).unwrap(), hash: in_hash }],
        outputs: vec![rec("a.o", xxhash_rust::xxh3::xxh3_64(b"AAA")), rec("b.o", xxhash_rust::xxh3::xxh3_64(b"BB"))],
        command_hash: 0xbeef,
        env_contribution: 0,
        seal_contribution: 0,
        module_inputs: Vec::new(),
        observed: None,
    };
    let ctx = RestoreCtx { backend: &backend, recipe_namespace: ns, declared_outputs: &["**"], spread: None };
    let (result, _) = needs_rebuild_cook(Some(&entry), &["in.c"], &["a.o", "b.o"], 0xbeef, 0, 0, wd, Some(&ctx), None, false);
    assert!(matches!(result, RebuildResult::Rebuild(RebuildReason::OutputMissing)), "got {result:?}");
    assert!(std::fs::symlink_metadata(wd.join("b.o")).is_err(), "the swapped link is left at b.o");
}

#[test]
#[cfg(unix)]
fn a_local_restore_removes_nothing_it_would_not_restore() {
    // `x` outside the workspace, named absolutely or through a linked parent,
    // drifted: its restore is refused, so the after-restore check must not
    // then judge it, and remove it.
    for through_link in [false, true] {
        let outer = tempfile::tempdir().expect("outer");
        let store_dir = tempfile::tempdir().expect("store");
        let backend = LocalBackend::new(store_dir.path().to_path_buf());
        let wd = &outer.path().join("ws");
        std::fs::create_dir(wd).unwrap();
        write(&wd.join("in.c"), b"int main(){}");
        write(&outer.path().join("real"), b"drifted");
        std::os::unix::fs::symlink("real", outer.path().join("x")).unwrap();
        std::os::unix::fs::symlink("..", wd.join("l")).unwrap();
        let out = if through_link { "l/x".to_string() } else { outer.path().join("x").display().to_string() };
        let in_hash = xxhash_rust::xxh3::xxh3_64(b"int main(){}");
        let entry = StepEntry {
            inputs: vec![FileRecord { identity: None, path: "in.c".into(), mtime: cook_cache::stat_mtime(&wd.join("in.c")).unwrap(), hash: in_hash }],
            outputs: vec![FileRecord { identity: None, path: out.as_str().into(), mtime: 1, hash: xxhash_rust::xxh3::xxh3_64(b"recorded") }],
            command_hash: 0xbeef,
            env_contribution: 0,
            seal_contribution: 0,
            module_inputs: Vec::new(),
            observed: None,
        };
        let ctx = RestoreCtx { backend: &backend, recipe_namespace: "ns", declared_outputs: &[out.as_str()], spread: None };
        let (result, _) = needs_rebuild_cook(Some(&entry), &["in.c"], &[out.as_str()], 0xbeef, 0, 0, wd, Some(&ctx), None, false);
        assert!(matches!(result, RebuildResult::Rebuild(RebuildReason::OutputChanged)), "{out}: got {result:?}");
        assert!(std::fs::symlink_metadata(outer.path().join("x")).is_ok(), "{out}: a link outside the workspace was removed");
    }
}

#[test]
fn a_local_restore_removes_a_link_left_dangling_by_a_removed_link() {
    // b.o -> c.o -> a.o; the entry records a.o's bytes for b.o and other bytes
    // for c.o. Removing c.o must not leave b.o dangling for a rebuild to write through.
    let workspace = tempfile::tempdir().expect("workspace");
    let store_dir = tempfile::tempdir().expect("store");
    let backend = LocalBackend::new(store_dir.path().to_path_buf());
    let wd = workspace.path();
    write(&wd.join("in.c"), b"int main(){}");
    let in_hash = xxhash_rust::xxh3::xxh3_64(b"int main(){}");
    let rec = |path: &str, bytes: &[u8]| FileRecord { identity: None, path: path.into(), mtime: 1, hash: xxhash_rust::xxh3::xxh3_64(bytes) };
    let ns = "proj/Cookfile::build";
    let cloud_k = cloud_key(&CloudKeyInputs {
        schema_version: CACHE_VERSION,
        recipe_namespace: ns,
        command_hash: 0xbeef,
        env_contribution: 0,
        seal_contribution: 0,
        declared_outputs: &["**"],
        sorted_input_content_hashes: &[in_hash],
    });
    let put = |idx: u32, path: &str, bytes: &[u8], kind: Option<&str>, target: Option<&str>| {
        let mut meta = ArtifactMeta {
            recipe_namespace: ns.into(),
            command_hash: 0xbeef,
            env_contribution: 0,
            seal_contribution: 0,
            schema_version: CACHE_VERSION,
            size_bytes: bytes.len() as u64,
            tags: BTreeSet::new(),
            consulted_env_keys: BTreeSet::new(),
            output_index: idx,
            output_path: path.into(),
            content_hash: ArtifactMeta::zero_content_hash(),
            kind: kind.map(String::from),
            mode: ArtifactMeta::default_mode(),
            target: target.map(String::from),
        };
        put_bytes(&backend, &artifact_key(&cloud_k, idx, path), bytes, &mut meta).expect("seed");
    };
    put(0, "a.o", b"AAA", None, None);
    put(1, "b.o", b"", Some("symlink"), Some("c.o"));
    put(2, "c.o", b"", Some("symlink"), Some("a.o"));
    let entry = StepEntry {
        inputs: vec![FileRecord { identity: None, path: "in.c".into(), mtime: cook_cache::stat_mtime(&wd.join("in.c")).unwrap(), hash: in_hash }],
        outputs: vec![rec("a.o", b"AAA"), rec("b.o", b"AAA"), rec("c.o", b"CC")],
        command_hash: 0xbeef,
        env_contribution: 0,
        seal_contribution: 0,
        module_inputs: Vec::new(),
        observed: None,
    };
    let ctx = RestoreCtx { backend: &backend, recipe_namespace: ns, declared_outputs: &["**"], spread: None };
    let (result, _) = needs_rebuild_cook(Some(&entry), &["in.c"], &["a.o", "b.o", "c.o"], 0xbeef, 0, 0, wd, Some(&ctx), None, false);
    assert!(matches!(result, RebuildResult::Rebuild(RebuildReason::OutputMissing)), "got {result:?}");
    for p in ["b.o", "c.o"] {
        assert!(std::fs::symlink_metadata(wd.join(p)).is_err(), "{p} left at the output path");
    }
}
