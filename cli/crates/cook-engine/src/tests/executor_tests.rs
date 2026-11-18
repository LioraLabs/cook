use super::*;
use cook_contracts::probe_key::LocalProbeKey;
use crate::Stream;
use std::path::PathBuf;
use tempfile::TempDir;

fn shell(cmd: &str) -> WorkPayload {
    WorkPayload::Shell {
        cmd: cmd.to_string(),
        line: 0,
    }
}

#[test]
fn build_determinant_manifest_captures_resolved_determinants() {
    use cook_cache::FileRecord;
    use std::collections::{BTreeMap, BTreeSet};
    let inputs = vec![
        FileRecord {
            identity: None, path: "src/b.c".into(),
            mtime: 0,
            hash: 0x2222,
        },
        FileRecord {
            identity: None, path: "src/a.c".into(),
            mtime: 0,
            hash: 0x1111,
        },
    ];
    let mut consulted = BTreeMap::new();
    consulted.insert("CC".to_string(), "clang".to_string());
    let mut seal_keys = BTreeSet::new();
    seal_keys.insert(LocalProbeKey::new("host"));
    let store = cook_probe::store::ProbeValueStore::new();
    store.insert(&LocalProbeKey::new("host"), b"\"x86_64-linux\"".to_vec());

    let m = build_determinant_manifest(
        CACHE_VERSION,
        "cook/Cookfile::build",
        &[0xABu8; 32],
        0x1234,
        0x5678,
        0x9abc,
        &inputs,
        &[FileRecord { identity: None, path: "build/a.o".into(), mtime: 0, hash: 0xAB }],
        &["build/a.o".to_string()],
        &[],
        &consulted,
        &seal_keys,
        &store,
    );
    assert_eq!(m.recipe_namespace, "cook/Cookfile::build");
    assert_eq!(m.key, "ab".repeat(32));
    assert_eq!(m.inputs["src/a.c"], 0x1111);
    assert_eq!(m.inputs["src/b.c"], 0x2222);
    assert_eq!(m.output_paths, vec!["build/a.o".to_string()]);
    assert_eq!(m.output_hashes["build/a.o"], 0xAB);
    assert_eq!(m.consulted_env["CC"], "clang");
    assert_eq!(m.sealed_probes["host"], "\"x86_64-linux\"");
}

fn tmp_dir() -> (PathBuf, TempDir) {
    let d = TempDir::new().unwrap();
    (d.path().to_path_buf(), d)
}

fn default_env() -> BTreeMap<String, String> {
    BTreeMap::new()
}

/// CS-0191: a test node is an ordinary node carrying a reporting name. These
/// tests used to build a `WorkPayload::Test` with `timeout: 30` — a value the
/// register surface could not produce, since CS-0135 removed the modifier and
/// every real construction hardcoded `u64::MAX`. Building test fixtures by hand
/// is exactly how a payload keeps fields nothing can set.
fn test_node(cmd: &str, name: &str, recipe: &str, wd: PathBuf) -> WorkNode {
    test_node_at(cmd, name, 1, None, recipe, wd)
}

/// As [`test_node`], with the source line and the fan-out member spelled out.
/// `member` is what the payload used to carry as `iteration_item`.
fn test_node_at(
    cmd: &str,
    name: &str,
    line: usize,
    member: Option<&str>,
    recipe: &str,
    wd: PathBuf,
) -> WorkNode {
    let mut node = work_node(
        WorkPayload::Shell {
            cmd: cmd.to_string(),
            line,
        },
        recipe,
        wd,
    );
    node.test_name = Some(name.to_string());
    node.member = member.map(|m| m.to_string());
    node
}

fn work_node(payload: WorkPayload, recipe: &str, wd: PathBuf) -> WorkNode {
    WorkNode {
        process_env_vars: std::collections::BTreeMap::new(),
        payload: Some(payload),
        recipe_name: recipe.to_string(),
        cache_meta: None,
        working_dir: wd,
        env_vars: default_env(),
        test_name: None,
        member: None,
    }
}

fn presatisfied_node(recipe: &str, wd: PathBuf) -> WorkNode {
    WorkNode {
        process_env_vars: std::collections::BTreeMap::new(),
        payload: None,
        recipe_name: recipe.to_string(),
        cache_meta: None,
        working_dir: wd,
        env_vars: default_env(),
        test_name: None,
        member: None,
    }
}

/// Build a minimal CacheContext backed by a temp-dir LocalBackend.
/// Suitable for executor tests that don't exercise the cache path.
fn make_cache_ctx(tmp: &TempDir) -> Arc<CacheContext> {
    use cook_cache::EnvDenylist;
    use cook_cache::{backend::LocalBackend, cache_ctx::CacheContext, cloud_config::CloudConfig};
    Arc::new(CacheContext {
        denylist: Arc::new(EnvDenylist::baseline()),
        backend: Arc::new(LocalBackend::new(tmp.path().join("cloud"))),
        cloud_config: Arc::new(CloudConfig::default()),
        project_root: tmp.path().to_path_buf(),
        project_id: "test".to_string(),
        publish_enabled: true,
        replay_logs: false,
        skip_intermediates: false,
    })
}

// 1. Single node succeeds
#[test]
fn test_executor_runs_single_node() {
    let (wd, _tmp) = tmp_dir();
    let cache_ctx = make_cache_ctx(&_tmp);
    let mut dag = Dag::new();
    dag.add_node(work_node(shell("true"), "single", wd), &[]).unwrap();

    let result = execute_dag(
        dag,
        2,
        BTreeMap::new(),
        None,
        cache_ctx,
        &[],
        &BTreeMap::new(),
        std::sync::Arc::new(BTreeMap::new()),
        &Default::default(),
        &Default::default(),
    );
    assert!(result.is_ok(), "expected Ok, got: {result:?}");
}

// 2. Dependencies respected: A writes file, B reads it
#[test]
fn test_executor_respects_dependencies() {
    let (wd, _tmp) = tmp_dir();
    let cache_ctx = make_cache_ctx(&_tmp);

    let mut dag = Dag::new();
    let a = dag.add_node(
        work_node(shell("echo hello > output.txt"), "writer", wd.clone()),
            &[],
        )
        .unwrap();
    dag.add_node(work_node(shell("cat output.txt"), "reader", wd), &[a])
        .unwrap();

    let result = execute_dag(
        dag,
        2,
        BTreeMap::new(),
        None,
        cache_ctx,
        &[],
        &BTreeMap::new(),
        std::sync::Arc::new(BTreeMap::new()),
        &Default::default(),
        &Default::default(),
    );
    assert!(result.is_ok(), "expected Ok, got: {result:?}");
}

// 3. Failure cancels downstream
#[test]
fn test_executor_failure_cancels_downstream() {
    let (wd, _tmp) = tmp_dir();
    let cache_ctx = make_cache_ctx(&_tmp);

    let mut dag = Dag::new();
    let a = dag.add_node(work_node(shell("false"), "fail_a", wd.clone()), &[]).unwrap();
    // B depends on A — should never run.
    dag.add_node(
        work_node(
            shell("echo should_not_run > /tmp/cook_test_should_not_exist"),
            "downstream_b",
            wd,
        ),
        &[a],
    ).unwrap();

    let result = execute_dag(
        dag,
        2,
        BTreeMap::new(),
        None,
        cache_ctx,
        &[],
        &BTreeMap::new(),
        std::sync::Arc::new(BTreeMap::new()),
        &Default::default(),
        &Default::default(),
    );
    assert!(result.is_err());
    match result.unwrap_err() {
        EngineError::TaskFailures { failures, .. } => {
            assert_eq!(failures.len(), 1);
            assert_eq!(failures[0].1, "fail_a");
        }
        other => panic!("expected TaskFailures, got: {other:?}"),
    }
}

// 4. Parallel independent nodes (timing)
#[test]
fn test_executor_parallel_independent_nodes() {
    let (wd, _tmp) = tmp_dir();
    let cache_ctx = make_cache_ctx(&_tmp);

    let mut dag = Dag::new();
    for i in 0..4 {
        dag.add_node(
            work_node(shell("sleep 0.2"), &format!("sleep_{i}"), wd.clone()),
            &[],
        ).unwrap();
    }

    let start = std::time::Instant::now();
    let result = execute_dag(
        dag,
        4,
        BTreeMap::new(),
        None,
        cache_ctx,
        &[],
        &BTreeMap::new(),
        std::sync::Arc::new(BTreeMap::new()),
        &Default::default(),
        &Default::default(),
    );
    let elapsed = start.elapsed();

    assert!(result.is_ok(), "expected Ok, got: {result:?}");
    // With 4 workers, 4 x sleep 0.2 should take ~0.2s, not ~0.8s.
    assert!(
        elapsed.as_secs_f64() < 0.6,
        "took too long ({:.2}s), likely not parallel",
        elapsed.as_secs_f64()
    );
}

// 5. Empty DAG
#[test]
fn test_executor_empty_dag() {
    let (_wd, _tmp) = tmp_dir();
    let cache_ctx = make_cache_ctx(&_tmp);
    let dag: Dag<WorkNode> = Dag::new();
    let result = execute_dag(
        dag,
        2,
        BTreeMap::new(),
        None,
        cache_ctx,
        &[],
        &BTreeMap::new(),
        std::sync::Arc::new(BTreeMap::new()),
        &Default::default(),
        &Default::default(),
    );
    assert!(result.is_ok());
}

// 6. Presatisfied chain: presatisfied A -> presatisfied B -> work C
#[test]
fn test_executor_presatisfied_chain() {
    let (wd, _tmp) = tmp_dir();
    let cache_ctx = make_cache_ctx(&_tmp);

    let mut dag = Dag::new();
    let a = dag.add_node(presatisfied_node("cached_a", wd.clone()), &[]).unwrap();
    let b = dag.add_node(presatisfied_node("cached_b", wd.clone()), &[a]).unwrap();
    dag.add_node(work_node(shell("true"), "real_work", wd), &[b]).unwrap();

    let result = execute_dag(
        dag,
        2,
        BTreeMap::new(),
        None,
        cache_ctx,
        &[],
        &BTreeMap::new(),
        std::sync::Arc::new(BTreeMap::new()),
        &Default::default(),
        &Default::default(),
    );
    assert!(result.is_ok(), "expected Ok, got: {result:?}");
}

// 7. Failure does not cancel independent nodes
#[test]
fn test_executor_failure_does_not_cancel_independent() {
    let (wd, _tmp) = tmp_dir();
    let cache_ctx = make_cache_ctx(&_tmp);

    let mut dag = Dag::new();
    // A will fail
    dag.add_node(work_node(shell("false"), "fail_a", wd.clone()), &[]).unwrap();
    // B is independent, should succeed
    dag.add_node(work_node(shell("true"), "ok_b", wd), &[]).unwrap();

    let result = execute_dag(
        dag,
        2,
        BTreeMap::new(),
        None,
        cache_ctx,
        &[],
        &BTreeMap::new(),
        std::sync::Arc::new(BTreeMap::new()),
        &Default::default(),
        &Default::default(),
    );
    assert!(result.is_err());
    match result.unwrap_err() {
        EngineError::TaskFailures { failures, .. } => {
            // Only A should be in failures
            assert_eq!(failures.len(), 1);
            assert_eq!(failures[0].1, "fail_a");
        }
        other => panic!("expected TaskFailures, got: {other:?}"),
    }
}

#[test]
fn command_failure_event_summarizes_without_transport_payload() {
    use std::sync::mpsc;

    let (wd, _tmp) = tmp_dir();
    let cache_ctx = make_cache_ctx(&_tmp);
    let command = "printf raw-output; exit 7";
    let mut dag = Dag::new();
    dag.add_node(
        work_node(
            WorkPayload::Shell {
                cmd: command.into(),
                line: 23,
            },
            "failure",
            wd,
        ),
        &[],
    )
    .unwrap();

    let (tx, rx) = mpsc::channel();
    let _ = execute_dag(
        dag,
        1,
        BTreeMap::new(),
        Some(tx),
        cache_ctx,
        &[],
        &BTreeMap::new(),
        Arc::new(BTreeMap::new()),
        &Default::default(),
        &Default::default(),
    );
    let error = rx
        .try_iter()
        .find_map(|event| match event {
            EngineEvent::NodeFailed { error, .. } => Some(error),
            _ => None,
        })
        .expect("command failure should emit NodeFailed");

    assert!(!error.contains("COOK_CMD_FAILED:"), "{error}");
    assert!(!error.contains("\"exit_code\":"), "{error}");
    assert!(error.contains("line 23"), "{error}");
    assert!(error.contains("exit 7"), "{error}");
    assert!(error.contains(command), "{error}");
}

// 8. Interactive node runs after pool drains
#[test]
fn test_executor_interactive_node() {
    let (wd, _tmp) = tmp_dir();
    let cache_ctx = make_cache_ctx(&_tmp);

    let mut dag = Dag::new();
    let a = dag.add_node(work_node(shell("echo setup"), "setup", wd.clone()), &[]).unwrap();
    dag.add_node(
        work_node(
            WorkPayload::Interactive {
                cmd: "echo interactive".to_string(),
                line: 5,
                is_chore: false,
            },
            "run",
            wd,
        ),
        &[a],
    ).unwrap();

    let result = execute_dag(
        dag,
        2,
        BTreeMap::new(),
        None,
        cache_ctx,
        &[],
        &BTreeMap::new(),
        std::sync::Arc::new(BTreeMap::new()),
        &Default::default(),
        &Default::default(),
    );
    assert!(result.is_ok(), "expected Ok, got: {result:?}");
}

#[test]
fn interactive_command_failure_uses_shared_json_contract() {
    let (wd, _tmp) = tmp_dir();
    let command = "printf 'key:value\\n\"quoted\"'\nexit 7";
    let wire = run_interactive_on_main(
        command,
        23,
        &wd,
        &BTreeMap::new(),
        &cook_probe::store::ProbeValueStore::new(),
        "",
    )
    .expect_err("interactive command should fail");
    let failure =
        cook_contracts::CommandFailure::from_wire(&wire).expect("canonical command failure JSON");

    assert_eq!(failure.line(), 23);
    assert_eq!(failure.exit_code(), 7);
    assert_eq!(failure.command(), command);
    assert_eq!(failure.stdout().as_str(), "");
    assert_eq!(failure.stderr().as_str(), "");
}

// 9. CS-0035: OutputLine events carry true fd-of-origin in the `stream`
//    field instead of attributing every captured byte to stdout.  Pre-fix,
//    both the success branch and the failure branch in execute_dag
//    hardcoded `is_stderr: false`, so any `Stream::Stderr` value rendered
//    in events.jsonl was unreachable end-to-end.
#[test]
fn test_executor_output_line_stream_reflects_fd_of_origin() {
    use std::sync::mpsc;

    let (wd, _tmp) = tmp_dir();
    let cache_ctx = make_cache_ctx(&_tmp);

    // A shell command that emits one line to stdout and one to stderr.
    // The captured bytes' fds must round-trip through OutputLine events.
    let mut dag = Dag::new();
    dag.add_node(
        work_node(shell("echo to-stdout; echo to-stderr 1>&2"), "mixed", wd),
        &[],
    )
    .unwrap();

    let (tx, rx) = mpsc::channel::<EngineEvent>();
    let result = execute_dag(
        dag,
        1,
        BTreeMap::new(),
        Some(tx),
        cache_ctx,
        &[],
        &BTreeMap::new(),
        std::sync::Arc::new(BTreeMap::new()),
        &Default::default(),
        &Default::default(),
    );
    assert!(result.is_ok(), "expected Ok, got: {result:?}");

    let mut got_stdout = false;
    let mut got_stderr = false;
    while let Ok(event) = rx.try_recv() {
        if let EngineEvent::OutputLine { line, stream, .. } = event {
            match stream {
                Stream::Stdout => {
                    assert_eq!(line, "to-stdout", "stdout line content");
                    got_stdout = true;
                }
                Stream::Stderr => {
                    assert_eq!(line, "to-stderr", "stderr line content");
                    got_stderr = true;
                }
                _ => panic!("unexpected non-exhaustive Stream variant"),
            }
        }
    }
    assert!(got_stdout, "expected an OutputLine with stream=Stdout");
    assert!(got_stderr, "expected an OutputLine with stream=Stderr");
    }

    // ---------------------------------------------------------------------
    // CS-0050: engine MUST mkdir -p the parent of every declared cook-step
    // output before the step runs.
    // ---------------------------------------------------------------------

    fn cook_meta(output_paths: Vec<&str>) -> cook_contracts::CacheMeta {
        cook_contracts::CacheMeta {
            recipe_name: "r".into(),
        project_id: "test".into(),
        cookfile_path: "Cookfile".into(),
        cache_key: "k".into(),
        inputs: vec![],
        consumes: Vec::new(),
        member_keyed: false,
        output_paths: output_paths.into_iter().map(String::from).collect(),
        command_hash: 0,
        env_contribution: 0,
        consulted_env: BTreeMap::new(),
        discovered_inputs: None,
        seal_keys: Default::default(),
        sharing: Default::default(),
        record: false,
    }
}

fn cook_node(payload: WorkPayload, recipe: &str, wd: PathBuf, outputs: Vec<&str>) -> WorkNode {
    WorkNode {
        process_env_vars: std::collections::BTreeMap::new(),
        payload: Some(payload),
        recipe_name: recipe.to_string(),
        cache_meta: Some(cook_meta(outputs)),
        working_dir: wd,
        env_vars: default_env(),
        test_name: None,
        member: None,
    }
}

/// Build a cook node carrying a COOK-162 disposition (`local`/`pinned`) on
/// its CacheMeta. The CacheMeta's `recipe_name` is set to match the node's
/// recipe so `check_node_cache`'s cache-manager lookup resolves.
fn cook_node_disposition(
    payload: WorkPayload,
    recipe: &str,
    wd: PathBuf,
    outputs: Vec<&str>,
    sharing: cook_contracts::Sharing,
) -> WorkNode {
    let mut meta = cook_meta(outputs);
    meta.recipe_name = recipe.to_string();
    meta.cache_key = format!("k_{recipe}");
    meta.sharing = sharing;
    WorkNode {
        process_env_vars: std::collections::BTreeMap::new(),
        payload: Some(payload),
        recipe_name: recipe.to_string(),
        cache_meta: Some(meta),
        working_dir: wd,
        env_vars: default_env(),
        test_name: None,
        member: None,
    }
}

/// A `cache_managers` map carrying one fresh, empty manager for `recipe`,
/// backed by a temp cache dir. Required so `check_node_cache` does not
/// short-circuit to Miss on a missing manager.
fn empty_cache_managers(
    recipe: &str,
    dir: &std::path::Path,
) -> BTreeMap<String, Arc<ThreadSafeCacheManager>> {
    let mut m = BTreeMap::new();
    m.insert(
        recipe.to_string(),
        Arc::new(ThreadSafeCacheManager::new(dir.to_path_buf())),
    );
    m
}

// COOK-162 §3 sharing — `local` unit with no local StepEntry and an EMPTY
// shared backend must NOT consult the backend and must fall through to a
// normal rebuild (Miss). The node runs, produces its output, and succeeds.
#[test]
fn test_executor_cook162_local_cold_miss_rebuilds() {
    let (wd, _tmp) = tmp_dir();
    let cache_ctx = make_cache_ctx(&_tmp);
    let managers = empty_cache_managers("loc", _tmp.path());

    let mut dag = Dag::new();
    dag.add_node(
        cook_node_disposition(
            shell("echo hi > out.txt"),
            "loc",
            wd.clone(),
            vec!["out.txt"],
            cook_contracts::Sharing::Local,
        ),
        &[],
    )
    .unwrap();

    let result = execute_dag(
        dag,
        1,
        managers,
        None,
        cache_ctx,
        &[],
        &BTreeMap::new(),
        std::sync::Arc::new(BTreeMap::new()),
        &Default::default(),
        &Default::default(),
    );
    assert!(
        result.is_ok(),
        "local cold-miss should rebuild, got: {result:?}"
    );
    assert!(wd.join("out.txt").exists(), "local unit should have run");
}

// COOK-162 §3 sharing — `pinned` (fetch-only) unit absent from BOTH the
// local index and the EMPTY shared backend is a HARD ERROR. The unit MUST
// NOT be dispatched/rebuilt; execute_dag returns TaskFailures and the
// declared output is never produced.
#[test]
fn test_executor_cook162_pinned_cold_miss_is_fatal() {
    let (wd, _tmp) = tmp_dir();
    let cache_ctx = make_cache_ctx(&_tmp);
    let managers = empty_cache_managers("pin", _tmp.path());

    let mut dag = Dag::new();
    dag.add_node(
        cook_node_disposition(
            // If this ran, it would create out.txt — it MUST NOT.
            shell("echo hi > out.txt"),
            "pin",
            wd.clone(),
            vec!["out.txt"],
            cook_contracts::Sharing::Pinned,
        ),
        &[],
    )
    .unwrap();

    let result = execute_dag(
        dag,
        1,
        managers,
        None,
        cache_ctx,
        &[],
        &BTreeMap::new(),
        std::sync::Arc::new(BTreeMap::new()),
        &Default::default(),
        &Default::default(),
    );
    let err = result.expect_err("pinned cold-miss must be fatal");
    match err {
        EngineError::TaskFailures { failures, .. } => {
            assert_eq!(failures.len(), 1, "exactly one failure expected");
            assert_eq!(failures[0].1, "pin");
            assert!(
                failures[0].2.contains("pinned") && failures[0].2.contains("fetch-only"),
                "diagnostic should explain the fetch-only contract; got: {}",
                failures[0].2
            );
        }
        other => panic!("expected TaskFailures, got: {other:?}"),
    }
    assert!(
        !wd.join("out.txt").exists(),
        "pinned cold-miss MUST NOT dispatch the unit"
    );
}

// 10. CS-0050: a cook step's missing output parent dir is created
//     before the shell text runs, so authors can drop `mkdir -p`.
#[test]
fn test_executor_cs_0050_creates_missing_output_parent() {
    let (wd, _tmp) = tmp_dir();
    let cache_ctx = make_cache_ctx(&_tmp);

    // Output sits in `build/out/foo.txt` — neither `build` nor
    // `build/out` exists when the step starts. The shell text has NO
    // `mkdir -p` boilerplate.
    let mut dag = Dag::new();
    dag.add_node(
        cook_node(
            shell("echo hi > build/out/foo.txt"),
            "build",
            wd.clone(),
            vec!["build/out/foo.txt"],
        ),
        &[],
    )
    .unwrap();

    let result = execute_dag(
        dag,
        1,
        BTreeMap::new(),
        None,
        cache_ctx,
        &[],
        &BTreeMap::new(),
        std::sync::Arc::new(BTreeMap::new()),
        &Default::default(),
        &Default::default(),
    );
    assert!(result.is_ok(), "expected Ok, got: {result:?}");

    let out = wd.join("build/out/foo.txt");
    assert!(out.exists(), "output {} not created", out.display());
    let body = std::fs::read_to_string(&out).unwrap();
    assert_eq!(body.trim_end(), "hi");
}

// 11. CS-0050: when the parent path resolves to a non-directory (a
//     regular file), the engine MUST surface a clear diagnostic
//     naming the output and the offending parent, NOT execute the
//     shell text, and NOT attempt to overwrite the file.
#[test]
fn test_executor_cs_0050_parent_is_file_diagnostic() {
    let (wd, _tmp) = tmp_dir();
    let cache_ctx = make_cache_ctx(&_tmp);

    // Make `build` a regular file; then declare an output whose
    // parent is `build/`.
    std::fs::write(wd.join("build"), b"not a dir").unwrap();

        let mut dag = Dag::new();
        dag.add_node(
            cook_node(
                shell("echo hi > build/foo.txt"),
            "build",
            wd.clone(),
            vec!["build/foo.txt"],
        ),
        &[],
    )
    .unwrap();

    let result = execute_dag(
        dag,
        1,
        BTreeMap::new(),
        None,
        cache_ctx,
        &[],
        &BTreeMap::new(),
        std::sync::Arc::new(BTreeMap::new()),
        &Default::default(),
        &Default::default(),
    );
    let err = result.expect_err("expected failure when parent is a regular file");
    match err {
        EngineError::TaskFailures { failures, .. } => {
            assert_eq!(failures.len(), 1);
            let msg = &failures[0].2;
            assert!(
                msg.contains("CS-0050"),
                "diagnostic should be tagged CS-0050; got: {msg}"
            );
            assert!(
                msg.contains("build/foo.txt"),
                "diagnostic should name the declared output; got: {msg}"
            );
            assert!(
                msg.contains("non-directory") || msg.contains("non-directory"),
                "diagnostic should explain why mkdir failed; got: {msg}"
            );
        }
        other => panic!("expected TaskFailures, got: {other:?}"),
    }

    // The `build` regular file MUST NOT have been overwritten.
    let body = std::fs::read_to_string(wd.join("build")).unwrap();
    assert_eq!(body, "not a dir");
        // And the declared output MUST NOT exist.
        assert!(!wd.join("build/foo.txt").exists());
}

// 12. CS-0050: the call is a no-op when cache_meta is absent (plate /
//     test units, presatisfied units) — those paths must not regress.
//     Exercised by the existing `test_executor_runs_single_node`
//     baseline; this test pins idempotence on a cook step whose
//     parent already exists as a directory.
#[test]
fn test_executor_cs_0050_idempotent_when_parent_exists() {
    let (wd, _tmp) = tmp_dir();
    let cache_ctx = make_cache_ctx(&_tmp);

    std::fs::create_dir_all(wd.join("build")).unwrap();

    let mut dag = Dag::new();
    dag.add_node(
        cook_node(
            shell("echo hi > build/foo.txt"),
            "build",
            wd.clone(),
            vec!["build/foo.txt"],
        ),
        &[],
    )
    .unwrap();

    let result = execute_dag(
        dag,
        1,
        BTreeMap::new(),
        None,
        cache_ctx,
        &[],
        &BTreeMap::new(),
        std::sync::Arc::new(BTreeMap::new()),
        &Default::default(),
        &Default::default(),
    );
    assert!(result.is_ok(), "expected Ok, got: {result:?}");
    assert!(wd.join("build/foo.txt").exists());
}

// 13. CS-0050 unit-level helper: an output with no parent component
//     (root-level path) is a no-op.
#[test]
fn test_ensure_output_parent_dirs_no_parent_is_noop() {
    let (wd, _tmp) = tmp_dir();
    let node = cook_node(shell("true"), "r", wd.clone(), vec!["out.txt"]);
    // wd.join("out.txt").parent() == Some(wd) which exists.
    ensure_output_parent_dirs(&node).expect("no parent component should be a no-op");
}

// -----------------------------------------------------------------
// CS-0051: chore-window grouping. A chore body MUST execute as a
// single drain — one InteractiveStart/InteractiveEnd pair covers all
// body steps, and the recipe completion event carries `kind: Chore`.
// -----------------------------------------------------------------

#[test]
fn chore_window_groups_consecutive_chore_steps_into_one_pair() {
    use std::sync::mpsc;
    let (wd, _tmp) = tmp_dir();
    let cache_ctx = make_cache_ctx(&_tmp);

    let mut dag = Dag::new();
    // Three chore steps (is_chore=true) for one recipe — they must group.
    let a = dag
        .add_node(
            work_node(
                WorkPayload::Interactive {
                    cmd: "true".into(),
                    line: 1,
                    is_chore: true,
                },
                "chore",
                wd.clone(),
            ),
            &[],
        )
        .unwrap();
    let b = dag
        .add_node(
            work_node(
                WorkPayload::Interactive {
                    cmd: "true".into(),
                    line: 2,
                    is_chore: true,
                },
                "chore",
                wd.clone(),
            ),
            &[a],
        )
        .unwrap();
    dag.add_node(
        work_node(
            WorkPayload::Interactive {
                cmd: "true".into(),
                line: 3,
                is_chore: true,
            },
            "chore",
            wd.clone(),
        ),
        &[b],
    )
    .unwrap();

    let (tx, rx) = mpsc::channel();
    let result = execute_dag(
        dag,
        2,
        BTreeMap::new(),
        Some(tx),
        cache_ctx,
        &[],
        &BTreeMap::new(),
        std::sync::Arc::new(BTreeMap::new()),
        &Default::default(),
        &Default::default(),
    );
    assert!(result.is_ok(), "got: {result:?}");

    let events: Vec<_> = rx.try_iter().collect();
    let starts = events.iter().filter(|e| matches!(e, EngineEvent::InteractiveStart { .. })).count();
    let ends = events.iter().filter(|e| matches!(e, EngineEvent::InteractiveEnd { .. })).count();
    assert_eq!(starts, 1, "exactly one InteractiveStart per chore window; got events:\n{events:#?}");
    assert_eq!(ends, 1, "exactly one InteractiveEnd per chore window; got events:\n{events:#?}");

    match events.iter().find(|e| matches!(e, EngineEvent::InteractiveStart { .. })).unwrap() {
        EngineEvent::InteractiveStart { chore_step_count, .. } => {
            assert_eq!(*chore_step_count, 3);
        }
        _ => unreachable!(),
    }

    // RecipeCompleted MUST carry kind: Chore for chore recipes.
    let recipe_completed = events
        .iter()
        .find(|e| matches!(e, EngineEvent::RecipeCompleted { .. }))
        .expect("expected RecipeCompleted event");
    match recipe_completed {
        EngineEvent::RecipeCompleted { kind, .. } => {
            assert_eq!(*kind, RecipeKind::Chore);
        }
        _ => unreachable!(),
    }
}

#[test]
fn chore_window_failure_mid_run_emits_one_node_failed_with_step_index() {
    use std::sync::mpsc;
    let (wd, _tmp) = tmp_dir();
    let cache_ctx = make_cache_ctx(&_tmp);

    let mut dag = Dag::new();
    let a = dag
        .add_node(
            work_node(
                WorkPayload::Interactive {
                    cmd: "true".into(),
                    line: 1,
                    is_chore: true,
                },
                "chore",
                wd.clone(),
            ),
            &[],
        )
        .unwrap();
    let b = dag
        .add_node(
            work_node(
                WorkPayload::Interactive {
                    cmd: "false".into(),
                    line: 2,
                    is_chore: true,
                },
                "chore",
                wd.clone(),
            ),
            &[a],
        )
        .unwrap();
    dag.add_node(
        work_node(
            WorkPayload::Interactive {
                cmd: "true".into(),
                line: 3,
                is_chore: true,
            },
            "chore",
            wd,
        ),
        &[b],
    )
    .unwrap();

    let (tx, rx) = mpsc::channel();
    let _result = execute_dag(
        dag,
        2,
        BTreeMap::new(),
        Some(tx),
        cache_ctx,
        &[],
        &BTreeMap::new(),
        std::sync::Arc::new(BTreeMap::new()),
        &Default::default(),
        &Default::default(),
    );

    let events: Vec<_> = rx.try_iter().collect();
    let node_failed: Vec<_> = events.iter().filter(|e| matches!(e, EngineEvent::NodeFailed { .. })).collect();
    assert_eq!(node_failed.len(), 1, "exactly one NodeFailed per chore failure; got: {events:#?}");
    match node_failed[0] {
        EngineEvent::NodeFailed { error, .. } => {
            assert!(error.contains("step 2/3"), "expected 'step 2/3' in error, got: {error}");
        }
        _ => unreachable!(),
    }

    let end = events.iter().find(|e| matches!(e, EngineEvent::InteractiveEnd { .. })).unwrap();
    match end {
        EngineEvent::InteractiveEnd { failed_step, success, .. } => {
            assert_eq!(*failed_step, Some(2));
            assert!(!*success);
        }
        _ => unreachable!(),
    }
}

#[test]
fn non_chore_interactive_still_emits_per_node_pair() {
    use std::sync::mpsc;
    let (wd, _tmp) = tmp_dir();
    let cache_ctx = make_cache_ctx(&_tmp);

    let mut dag = Dag::new();
    dag.add_node(
        work_node(
            WorkPayload::Interactive {
                cmd: "echo legacy".into(),
                line: 1,
                is_chore: false,
            },
            "step",
            wd,
        ),
        &[],
    )
    .unwrap();

    let (tx, rx) = mpsc::channel();
    let _result = execute_dag(
        dag,
        2,
        BTreeMap::new(),
        Some(tx),
        cache_ctx,
        &[],
        &BTreeMap::new(),
        std::sync::Arc::new(BTreeMap::new()),
        &Default::default(),
        &Default::default(),
    );

    let events: Vec<_> = rx.try_iter().collect();
    let starts = events.iter().filter(|e| matches!(e, EngineEvent::InteractiveStart { .. })).count();
    let ends = events.iter().filter(|e| matches!(e, EngineEvent::InteractiveEnd { .. })).count();
    assert_eq!(starts, 1);
    assert_eq!(ends, 1);
    // chore_step_count must be 0 to flag the legacy path.
    match events.iter().find(|e| matches!(e, EngineEvent::InteractiveStart { .. })).unwrap() {
        EngineEvent::InteractiveStart { chore_step_count, .. } => assert_eq!(*chore_step_count, 0),
        _ => unreachable!(),
    }
}

// -----------------------------------------------------------------
// CS-0051 Lua-bundle integration: the chore-window drain admits Lua-
// bundle steps alongside shell steps. A mixed shell+Lua chore body
// produces a single InteractiveStart/End pair; a pure-Lua chore body
// does likewise; non-chore LuaChunks still route through the worker
// pool (regression guard).
// -----------------------------------------------------------------

#[test]
fn chore_window_groups_shell_and_lua_into_one_pair() {
    use std::sync::mpsc;
    let (wd, _tmp) = tmp_dir();
    let cache_ctx = make_cache_ctx(&_tmp);

    let mut dag = Dag::new();
    let a = dag
        .add_node(
            work_node(
                WorkPayload::Interactive {
                    cmd: "true".into(),
                    line: 1,
                    is_chore: true,
                },
                "shell1",
                wd.clone(),
            ),
            &[],
        )
        .unwrap();
    let b = dag
        .add_node(
            work_node(
                WorkPayload::LuaChunk {
                    code: "-- noop".into(),
                    inputs: vec![],
                    outputs: vec![],
                    gather_groups: vec![],
                    step_kind: cook_contracts::StepKind::Chore,
                    is_chore: true,
                    line: 0,
                },
                "shell1",
                wd.clone(),
            ),
            &[a],
        )
        .unwrap();
    dag.add_node(
        work_node(
            WorkPayload::Interactive {
                cmd: "true".into(),
                line: 3,
                is_chore: true,
            },
            "shell1",
            wd,
        ),
        &[b],
    )
    .unwrap();

    let (tx, rx) = mpsc::channel();
    let result = execute_dag(
        dag,
        2,
        BTreeMap::new(),
        Some(tx),
        cache_ctx,
        &[],
        &BTreeMap::new(),
        std::sync::Arc::new(BTreeMap::new()),
        &Default::default(),
        &Default::default(),
    );
    assert!(result.is_ok(), "got: {result:?}");

    let events: Vec<_> = rx.try_iter().collect();
    let starts = events.iter().filter(|e| matches!(e, EngineEvent::InteractiveStart { .. })).count();
    let ends = events.iter().filter(|e| matches!(e, EngineEvent::InteractiveEnd { .. })).count();
    assert_eq!(
        starts, 1,
        "mixed shell+lua chore body must produce ONE InteractiveStart; got events:\n{events:#?}"
    );
    assert_eq!(
        ends, 1,
        "mixed shell+lua chore body must produce ONE InteractiveEnd; got events:\n{events:#?}"
    );
    match events.iter().find(|e| matches!(e, EngineEvent::InteractiveStart { .. })).unwrap() {
        EngineEvent::InteractiveStart { chore_step_count, .. } => {
            assert_eq!(*chore_step_count, 3, "chore_step_count covers all three body steps");
        }
        _ => unreachable!(),
    }
}

#[test]
fn pure_lua_chore_body_produces_one_drain_window() {
    use std::sync::mpsc;
    let (wd, _tmp) = tmp_dir();
    let cache_ctx = make_cache_ctx(&_tmp);

    let mut dag = Dag::new();
    let a = dag
        .add_node(
            work_node(
                WorkPayload::LuaChunk {
                    code: "-- noop".into(),
                    inputs: vec![],
                    outputs: vec![],
                    gather_groups: vec![],
                    step_kind: cook_contracts::StepKind::Chore,
                    is_chore: true,
                    line: 0,
                },
                "lua_chore",
                wd.clone(),
            ),
            &[],
        )
        .unwrap();
    dag.add_node(
        work_node(
            WorkPayload::LuaChunk {
                code: "-- noop".into(),
                inputs: vec![],
                outputs: vec![],
                gather_groups: vec![],
                step_kind: cook_contracts::StepKind::Chore,
                is_chore: true,
                line: 0,
            },
            "lua_chore",
            wd,
        ),
        &[a],
    )
    .unwrap();

    let (tx, rx) = mpsc::channel();
    let result = execute_dag(
        dag,
        2,
        BTreeMap::new(),
        Some(tx),
        cache_ctx,
        &[],
        &BTreeMap::new(),
        std::sync::Arc::new(BTreeMap::new()),
        &Default::default(),
        &Default::default(),
    );
    assert!(result.is_ok(), "got: {result:?}");

    let events: Vec<_> = rx.try_iter().collect();
    let starts = events.iter().filter(|e| matches!(e, EngineEvent::InteractiveStart { .. })).count();
    let ends = events.iter().filter(|e| matches!(e, EngineEvent::InteractiveEnd { .. })).count();
    assert_eq!(starts, 1, "pure-lua chore body must produce ONE InteractiveStart; got: {events:#?}");
    assert_eq!(ends, 1, "pure-lua chore body must produce ONE InteractiveEnd; got: {events:#?}");
    match events.iter().find(|e| matches!(e, EngineEvent::InteractiveStart { .. })).unwrap() {
        EngineEvent::InteractiveStart { chore_step_count, .. } => {
            assert_eq!(*chore_step_count, 2);
        }
        _ => unreachable!(),
    }
}

#[test]
fn non_chore_lua_chunk_still_dispatches_to_worker_pool() {
    // Regression: a LuaChunk with `is_chore = false` MUST continue to
    // route through the worker pool (its is_chore = false means it is
    // a regular cook/test/plate body, not a chore-window member).
    // We pin this by exercising a one-node DAG; the engine must
    // complete without queuing the unit on the interactive_queue.
    let (wd, _tmp) = tmp_dir();
    let cache_ctx = make_cache_ctx(&_tmp);

    let mut dag = Dag::new();
    dag.add_node(
        work_node(
            WorkPayload::LuaChunk {
                code: "-- noop".into(),
                inputs: vec![],
                outputs: vec![],
                gather_groups: vec![],
                step_kind: cook_contracts::StepKind::Cook,
                is_chore: false,
                line: 0,
            },
            "regular_lua",
            wd,
        ),
        &[],
    )
    .unwrap();

    let result = execute_dag(
        dag,
        2,
        BTreeMap::new(),
        None,
        cache_ctx,
        &[],
        &BTreeMap::new(),
        std::sync::Arc::new(BTreeMap::new()),
        &Default::default(),
        &Default::default(),
    );
    assert!(result.is_ok(), "got: {result:?}");
}

// SHI-173: a failing cook step must produce Blocked TestResult rows for
// downstream test nodes, not short-circuit to EngineError::TaskFailures
// with no test results.
//
// In cook-mode callers (run()) this error still propagates unchanged.
// In test-mode (run_for_test_inner()) the Blocked rows are extracted and
// the error is swallowed. This test verifies the executor side: that
// TaskFailures.partial_test_results contains the Blocked row.
#[test]
fn cook_failure_produces_blocked_test_result() {
    let (wd, _tmp) = tmp_dir();
    let cache_ctx = make_cache_ctx(&_tmp);

    let mut dag = Dag::new();
    // Cook node that will always fail.
    let cook = dag.add_node(
        work_node(shell("false"), "blocked_by_build", wd.clone()),
        &[],
    ).unwrap();
    // Test node downstream of the failing cook node.
    dag.add_node(
        test_node("true", "my_test", "blocked_by_build", wd.clone()),
        &[cook],
    ).unwrap();

    let result = execute_dag(
        dag, 2, BTreeMap::new(), None, cache_ctx, &[], &BTreeMap::new(),
        std::sync::Arc::new(BTreeMap::new()),
        &Default::default(),
        &Default::default(),
    );

    // The cook node failed → EngineError::TaskFailures
    let err = result.expect_err("expected TaskFailures due to failing cook node");
    match err {
        EngineError::TaskFailures { failures, partial_test_results, .. } => {
            // One cook failure.
            assert_eq!(failures.len(), 1, "expected 1 cook failure");
            assert_eq!(failures[0].1, "blocked_by_build");
            // Exactly one Blocked TestResult for the downstream test node.
            assert_eq!(
                partial_test_results.len(), 1,
                "expected 1 Blocked TestResult in partial_test_results"
            );
            let blocked = &partial_test_results[0];
            assert_eq!(blocked.outcome, crate::TestOutcome::Blocked);
            assert_eq!(blocked.name, "my_test");
            assert!(
                blocked.blocked_by.is_some(),
                "blocked_by should be populated"
            );
        }
        other => panic!("expected TaskFailures, got: {other:?}"),
    }
}

// SHI-line, amended CS-0191: the unit's source line must propagate into
// TestStarted and TestResult.line rather than remaining 0. The line now comes
// from the payload every unit has rather than from a test-only variant.
#[test]
fn test_line_number_propagates_from_payload_to_events() {
    use std::sync::mpsc;
    let (wd, _tmp) = tmp_dir();
    let cache_ctx = make_cache_ctx(&_tmp);

    let mut dag = Dag::new();
    dag.add_node(
        test_node_at("true", "my_test", 17, None, "my_recipe", wd),
        &[],
    ).unwrap();

    let (tx, rx) = mpsc::channel();
    let result = execute_dag(
        dag,
        2,
        BTreeMap::new(),
        Some(tx),
        cache_ctx,
        &[],
        &BTreeMap::new(),
        std::sync::Arc::new(BTreeMap::new()),
        &Default::default(),
        &Default::default(),
    );
    let test_results = result.expect("test node should pass");

    // TestResult.line must carry 17.
    assert_eq!(test_results.len(), 1, "expected exactly one TestResult");
    assert_eq!(
        test_results[0].line, 17,
        "TestResult.line should be 17 (from the payload's line)"
    );

    // The TestStarted event must also carry line 17.
    let events: Vec<_> = rx.try_iter().collect();
    let started = events.iter().find(|e| matches!(e, EngineEvent::TestStarted { .. }))
        .expect("expected a TestStarted event");
    match started {
        EngineEvent::TestStarted { line, .. } => {
            assert_eq!(*line, 17, "TestStarted.line should be 17");
        }
        _ => unreachable!(),
    }

    // The TestPassed event must also carry line 17.
    let passed = events.iter().find(|e| matches!(e, EngineEvent::TestPassed { .. }))
        .expect("expected a TestPassed event");
    match passed {
        EngineEvent::TestPassed { line, .. } => {
            assert_eq!(*line, 17, "TestPassed.line should be 17");
        }
        _ => unreachable!(),
    }
}

#[test]
fn test_iteration_item_propagates() {
    use std::sync::mpsc;
    let (wd, _tmp) = tmp_dir();
    let cache_ctx = make_cache_ctx(&_tmp);

    let mut dag = Dag::new();
    dag.add_node(
        // CS-0191: the fan-out member, which the payload used to carry a
        // second copy of as `iteration_item`.
        test_node_at("true", "my_test", 17, Some("a.cpp"), "my_recipe", wd),
        &[],
    ).unwrap();

    let (tx, rx) = mpsc::channel();
    let result = execute_dag(
        dag,
        2,
        BTreeMap::new(),
        Some(tx),
        cache_ctx,
        &[],
        &BTreeMap::new(),
        std::sync::Arc::new(BTreeMap::new()),
        &Default::default(),
        &Default::default(),
    );
    let test_results = result.expect("test node should pass");

    // TestResult.iteration_item must carry "a.cpp".
    assert_eq!(test_results.len(), 1, "expected exactly one TestResult");
    assert_eq!(
        test_results[0].iteration_item,
        Some("a.cpp".into()),
        "TestResult.iteration_item should be Some(\"a.cpp\")"
    );
    // TestResult.id must end with "[a.cpp]".
    assert!(
        test_results[0].id.0.ends_with("[a.cpp]"),
        "TestResult.id should end with [a.cpp], got: {}",
        test_results[0].id.0
    );

    // The TestStarted event must carry iteration_item = Some("a.cpp").
    let events: Vec<_> = rx.try_iter().collect();
    let started = events.iter().find(|e| matches!(e, EngineEvent::TestStarted { .. }))
        .expect("expected a TestStarted event");
    match started {
        EngineEvent::TestStarted { iteration_item, .. } => {
            assert_eq!(
                *iteration_item,
                Some("a.cpp".into()),
                "TestStarted.iteration_item should be Some(\"a.cpp\")"
            );
        }
        _ => unreachable!(),
    }
}

// -----------------------------------------------------------------
// CS-0074/CS-0243 G4/G5: a reached probe always observes.
//
// Before CS-0243 this block exercised the G4 (cache lookup before dispatch)
// and G5 (persist probe output to backend after worker returns) paths in
// execute_dag. Both are gone: there is no probe-value cache, so a probe
// dispatch either resolves without a VM (a synthesised producer kind, or
// COOK-526's cross-phase single-flight — see cook-probe's own tests) or runs
// `produce` on the worker, full stop.
// -----------------------------------------------------------------

fn probe_unit(key: &str, produce: &str) -> cook_contracts::ProbeUnit {
    cook_contracts::ProbeUnit {
        covers: Vec::new(),
        key: LocalProbeKey::new(key),
        produce_source: produce.to_string(),
        produce_line: 1,
        inputs: cook_contracts::ProbeInputs::default(),
    }
}

fn probe_work_node(key: &str, produce: &str, wd: PathBuf) -> WorkNode {
    WorkNode {
        process_env_vars: std::collections::BTreeMap::new(),
        payload: Some(WorkPayload::Probe {
            key: LocalProbeKey::new(key),
            produce: produce.to_string(),
            line: 1,
        }),
        recipe_name: format!("probe:{}", key),
        cache_meta: None,
        working_dir: wd,
        env_vars: BTreeMap::new(),
        test_name: None,
        member: None,
    }
}

// ---------------------------------------------------------------------------
// normalize_glob_pattern tests — CS-0085 trailing-** normalisation
// ---------------------------------------------------------------------------

#[test]
fn normalize_glob_pattern_appends_star_after_trailing_star_star() {
    assert_eq!(cook_cache::normalize_glob_pattern("build/**").as_ref(), "build/**/*");
    assert_eq!(cook_cache::normalize_glob_pattern(".next/**").as_ref(), ".next/**/*");
    assert_eq!(cook_cache::normalize_glob_pattern("apps/web/.next/**").as_ref(), "apps/web/.next/**/*");
}

#[test]
fn normalize_glob_pattern_handles_bare_double_star() {
    assert_eq!(cook_cache::normalize_glob_pattern("**").as_ref(), "**/*");
}

#[test]
fn normalize_glob_pattern_passes_through_non_trailing_double_star() {
    assert_eq!(cook_cache::normalize_glob_pattern("**/lib/*.so").as_ref(), "**/lib/*.so");
    assert_eq!(cook_cache::normalize_glob_pattern("src/**/*.c").as_ref(), "src/**/*.c");
}

#[test]
fn normalize_glob_pattern_passes_through_non_glob_patterns() {
    assert_eq!(cook_cache::normalize_glob_pattern("*.c").as_ref(), "*.c");
    assert_eq!(cook_cache::normalize_glob_pattern("file?.txt").as_ref(), "file?.txt");
    assert_eq!(cook_cache::normalize_glob_pattern("build/main.o").as_ref(), "build/main.o");
}

#[test]
fn resolve_output_paths_handles_trailing_double_star() {
    let tmp = tempfile::tempdir().expect("tempdir");
        let wd = tmp.path();
        std::fs::create_dir_all(wd.join("build/sub")).unwrap();
    std::fs::write(wd.join("build/a.o"), b"a").unwrap();
    std::fs::write(wd.join("build/sub/b.o"), b"b").unwrap();

    let resolved = super::resolve_output_paths(&["build/**".to_string()], wd);
    let mut paths = resolved.clone();
    paths.sort();
    assert_eq!(paths, vec!["build/a.o".to_string(), "build/sub/b.o".to_string()],
        "trailing-** normalization should match files at any depth");
}

#[test]
fn resolve_output_paths_reports_raw_empty_glob_after_shared_normalization() {
    let tmp = tempfile::tempdir().expect("tempdir");
        let resolved =
            super::resolve_output_paths_with_unmatched(&["build/**".to_string()], tmp.path());
    assert!(resolved.paths.is_empty());
    assert_eq!(resolved.unmatched_patterns, vec!["build/**"]);
}

#[test]
fn resolve_output_paths_does_not_report_literal_or_empty_directory_output() {
    let tmp = tempfile::tempdir().expect("tempdir");
        std::fs::create_dir(tmp.path().join("empty-dir")).unwrap();
    let resolved = super::resolve_output_paths_with_unmatched(
        &["literal.txt".to_string(), "empty-dir/".to_string()],
        tmp.path(),
    );
    assert_eq!(resolved.paths, vec!["literal.txt"]);
    assert!(resolved.unmatched_patterns.is_empty());
}

#[test]
fn resolve_output_paths_deduplicates_overlap() {
    let tmp = tempfile::tempdir().expect("tempdir");
        let wd = tmp.path();
        std::fs::create_dir_all(wd.join("build")).unwrap();
    std::fs::write(wd.join("build/a.o"), b"a").unwrap();
    std::fs::write(wd.join("build/b.o"), b"b").unwrap();

    let resolved =
        super::resolve_output_paths(&["build/**".to_string(), "build/a.o".to_string()], wd);
    let mut paths = resolved.clone();
    paths.sort();
    assert_eq!(paths.len(), 2, "overlapping literal+glob should dedupe");
    assert_eq!(paths, vec!["build/a.o".to_string(), "build/b.o".to_string()]);
}

#[test]
fn resolve_output_paths_empty_glob_match_is_not_an_error() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let wd = tmp.path();
    let resolved = super::resolve_output_paths(&["build/**".to_string()], wd);
    assert!(
        resolved.is_empty(),
        "glob matching nothing returns empty Vec; §17.6 item 3 says this MUST NOT be an error"
    );
}

    #[test]
    fn resolve_output_paths_deduplicates_duplicate_literals() {
        let tmp = tempfile::tempdir().expect("tempdir");
    let wd = tmp.path();
    std::fs::write(wd.join("main.o"), b"obj").unwrap();
    let resolved = super::resolve_output_paths(&["main.o".to_string(), "main.o".to_string()], wd);
    assert_eq!(
        resolved,
        vec!["main.o".to_string()],
        "duplicate literal entries must dedupe to a single entry per §17.6 item 1"
    );
}

#[test]
fn resolve_output_paths_expands_directory_output() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    std::fs::create_dir_all(root.join("pkg/sub")).unwrap();
    std::fs::write(root.join("pkg/a.js"), b"a").unwrap();
    std::fs::write(root.join("pkg/sub/b.wasm"), b"b").unwrap();

    let resolved = super::resolve_output_paths(&["pkg/".to_string()], root);
    let set: std::collections::BTreeSet<&str> = resolved.iter().map(|s| s.as_str()).collect();
    assert!(set.contains("pkg/a.js"));
    assert!(set.contains("pkg/sub/b.wasm"));
    assert_eq!(set.len(), 2); // files only (CS-0064), directory entries dropped
}

// ---------------------------------------------------------------------------
// CS-0243 — a reached probe always observes; there is no probe-value cache
// ---------------------------------------------------------------------------

/// CS-0243/CS-0244: a probe dispatch consults no store. The `produce` body
/// raises, so any route that could have answered this node without running it
/// would make the run succeed; it must fail.
///
/// Before CS-0244 this test additionally planted a value in the cache backend
/// at the exact fingerprint the probe would have addressed, and asserted it
/// came back untouched. There is no fingerprint left to address anything by,
/// so the seeding half is gone with the key it needed.
#[test]
fn a_probe_dispatch_always_runs_produce() {
    use std::sync::mpsc;

    let (_wd, _tmp) = tmp_dir();
    let wd = _wd.clone();
    let cache_ctx = make_cache_ctx(&_tmp);

    let pu = probe_unit("test:always", "error('produce ran')");

    let mut dag = Dag::new();
    let node_id = dag
        .add_node(
            probe_work_node("test:always", "error('produce ran')", wd),
            &[],
        )
        .unwrap();
    let mut probe_units_by_node: BTreeMap<usize, (cook_contracts::ProbeUnit, std::path::PathBuf, bool)> =
        BTreeMap::new();
    probe_units_by_node.insert(node_id, (pu, _wd.clone(), false));

    let (tx, _rx) = mpsc::channel();
    let result = execute_dag(
        dag,
        2,
        BTreeMap::new(),
        Some(tx),
        cache_ctx.clone(),
        &[],
        &probe_units_by_node,
        std::sync::Arc::new(BTreeMap::new()),
        &Default::default(),
        &Default::default(),
    );

    assert!(
        result.is_err(),
        "a reached probe MUST always run produce; something answered the node \
         without running it, so the raising produce body never ran"
    );
}

/// COOK-527 review (finding G): deleting `probe_cache_miss_persists_output`
/// alongside the cache it pinned also dropped its non-cache assertion — that
/// the EXECUTOR's produce path, not just `cook_probe::eval` in isolation,
/// writes `.cook/probes/<key>.json` with the exact canonical bytes.
/// `record`'s own doc calls that write load-bearing and unconditional, and
/// COOK-526's cross-phase single-flight depends on it, so it needs coverage
/// here rather than only at eval level and indirectly through surface
/// fixtures.
#[test]
fn executor_produce_path_materialises_the_canonical_probes_file() {
    let (_wd, _tmp) = tmp_dir();
    let wd = _wd.clone();
    let cache_ctx = make_cache_ctx(&_tmp);

    let produce = "return 42";
    let pu = probe_unit("test:materialise", produce);

    let mut dag = Dag::new();
    let node_id = dag
        .add_node(probe_work_node("test:materialise", produce, wd), &[])
        .unwrap();
    let mut probe_units_by_node: BTreeMap<usize, (cook_contracts::ProbeUnit, std::path::PathBuf, bool)> =
        BTreeMap::new();
    probe_units_by_node.insert(node_id, (pu, _wd.clone(), false));

    let result = execute_dag(
        dag,
        2,
        BTreeMap::new(),
        None,
        cache_ctx.clone(),
        &[],
        &probe_units_by_node,
        std::sync::Arc::new(BTreeMap::new()),
        &Default::default(),
        &Default::default(),
    );
    assert!(result.is_ok(), "expected Ok, got: {result:?}");

    let probe_file = _tmp.path().join(".cook").join("probes").join("test:materialise.json");
    assert!(
        probe_file.exists(),
        "the executor's produce path must write {}",
        probe_file.display()
    );
    let expected = cook_contracts::probe_value::encode_canonical_json(&serde_json::json!(42));
    assert_eq!(
        std::fs::read(&probe_file).unwrap(),
        expected,
        ".cook/probes file must hold the exact canonical bytes the executor's produce path wrote"
    );
}

// ---------------------------------------------------------------------------
// CS-0189: every cacheable unit publishes an observation
// ---------------------------------------------------------------------------

fn publish_ctx(wd: &std::path::Path) -> cook_cache::cache_ctx::CacheContext {
    use cook_cache::{backend::LocalBackend, cloud_config::CloudConfig};
    cook_cache::cache_ctx::CacheContext {
        denylist: std::sync::Arc::new(cook_cache::EnvDenylist::baseline()),
        backend: std::sync::Arc::new(LocalBackend::new(wd.join("cloud"))),
        cloud_config: std::sync::Arc::new(CloudConfig::default()),
        project_root: wd.to_path_buf(),
        project_id: "p".to_string(),
        publish_enabled: true,
        replay_logs: false,
        skip_intermediates: false,
    }
}

fn meta_for(cache_key: &str, inputs: &[&str], outputs: &[&str]) -> cook_contracts::CacheMeta {
    cook_contracts::CacheMeta {
        recipe_name: "r".into(),
        project_id: "p".into(),
        cookfile_path: "Cookfile".into(),
        cache_key: cache_key.into(),
        inputs: inputs.iter().map(|s| (*s).into()).collect(),
        consumes: Vec::new(),
        member_keyed: false,
        output_paths: outputs.iter().map(|s| s.to_string()).collect(),
        command_hash: 0xbeef,
        env_contribution: 0,
        consulted_env: Default::default(),
        discovered_inputs: None,
        seal_keys: Default::default(),
        sharing: Default::default(),
        record: false,
    }
}

/// An observing unit has no file outputs, but its verdict, duration, cause,
/// and output stream are still a shareable observation.
#[test]
fn an_observing_unit_publishes_its_observation_to_the_shared_store() {
    let dir = TempDir::new().unwrap();
    let wd = dir.path();
    std::fs::write(wd.join("in.txt"), "x").unwrap();

    let cm = std::sync::Arc::new(cook_cache::ThreadSafeCacheManager::new(wd.join("idx")));
    let ctx = publish_ctx(wd);
    let published = crate::executor::Published::default();
    let meta = meta_for(":0123456789abcdef", &["in.txt"], &[]);

    publish_completion(
        &test_node("true", "unit", "r", wd.to_path_buf()),
        &cm,
        &meta,
        wd,
        Duration::from_millis(12),
        &[],
        &cook_probe::store::ProbeValueStore::new(),
        &ctx,
        &published,
        &[],
    );

    assert_eq!(
        published.count.load(std::sync::atomic::Ordering::Relaxed),
        1,
        "an observing unit's observation counts as a publish"
    );
    assert!(
        std::fs::read_dir(wd.join("cloud")).unwrap().next().is_some(),
        "the observation must reach the shared store"
    );
    // It DOES record locally — that is the whole point of the fold.
    let idx = cm.get_or_load("r");
    assert!(
        idx.steps.contains_key(":0123456789abcdef"),
        "the local record is what serves the verdict"
    );
}

/// The store keeps the first stream put at a key, so a later run whose log
/// differs has its stream refused; its scalars must not replace the manifest.
#[test]
fn a_refused_observation_stream_leaves_the_stored_manifest_alone() {
    let dir = TempDir::new().unwrap();
    let wd = dir.path();
    std::fs::write(wd.join("in.txt"), "x").unwrap();

    let cm = std::sync::Arc::new(cook_cache::ThreadSafeCacheManager::new(wd.join("idx")));
    let ctx = publish_ctx(wd);
    let published = crate::executor::Published::default();
    let meta = meta_for(":0123456789abcdef", &["in.txt"], &[]);
    let publish = |text: &str| {
        let chunk = cook_contracts::OutputChunk::new(cook_contracts::OutputStream::Stdout, text)
            .unwrap();
        publish_completion(
            &test_node("true", "unit", "r", wd.to_path_buf()),
            &cm,
            &meta,
            wd,
            Duration::from_millis(12),
            &[chunk],
            &cook_probe::store::ProbeValueStore::new(),
            &ctx,
            &published,
            &[],
        );
    };

    publish("first run\n");
    let entry = cm.get_or_load("r").steps[":0123456789abcdef"].clone();
    let key = entry_cloud_key(&meta, &entry, 0);
    let first = ctx.backend.get_manifest(&key).unwrap().expect("first run stores a manifest");

    publish("a different, longer second run\n");
    let after = ctx.backend.get_manifest(&key).unwrap().unwrap();
    assert_eq!(
        format!("{:?}", after.observation),
        format!("{:?}", first.observation),
        "a manifest whose stream put was refused must not replace the stored one"
    );
}

/// The control: producing units continue to publish their file artifacts too.
#[test]
fn a_producing_unit_still_publishes() {
    let dir = TempDir::new().unwrap();
    let wd = dir.path();
    std::fs::write(wd.join("in.txt"), "x").unwrap();
    std::fs::write(wd.join("out.txt"), "y").unwrap();

    let cm = std::sync::Arc::new(cook_cache::ThreadSafeCacheManager::new(wd.join("idx")));
    let ctx = publish_ctx(wd);
    let published = crate::executor::Published::default();
    let meta = meta_for("out.txt", &["in.txt"], &["out.txt"]);

    publish_completion(
        &test_node("true", "unit", "r", wd.to_path_buf()),
        &cm,
        &meta,
        wd,
        Duration::from_millis(12),
        &[],
        &cook_probe::store::ProbeValueStore::new(),
        &ctx,
        &published,
        &[],
    );

    assert_eq!(published.count.load(std::sync::atomic::Ordering::Relaxed), 1);
    assert!(
        std::fs::read_dir(wd.join("cloud")).unwrap().next().is_some(),
        "a producing unit's artifact and manifest reach the store"
    );
}

/// CS-0279: a dependent folds each upstream output's content hash into its key,
/// so the manifest must carry the very hash the local record holds for it.
#[test]
fn a_published_manifest_records_each_output_content_hash() {
    let dir = TempDir::new().unwrap();
    let wd = dir.path();
    std::fs::write(wd.join("in.txt"), "x").unwrap();
    std::fs::write(wd.join("out.txt"), "y").unwrap();
    std::fs::write(wd.join("out2.txt"), "zz").unwrap();

    let cm = std::sync::Arc::new(cook_cache::ThreadSafeCacheManager::new(wd.join("idx")));
    let ctx = publish_ctx(wd);
    let published = crate::executor::Published::default();
    let meta = meta_for("out.txt", &["in.txt"], &["out.txt", "out2.txt"]);
    publish_completion(
        &test_node("true", "unit", "r", wd.to_path_buf()),
        &cm,
        &meta,
        wd,
        Duration::from_millis(12),
        &[],
        &cook_probe::store::ProbeValueStore::new(),
        &ctx,
        &published,
        &[],
    );

    let entry = cm.get_or_load("r").steps["out.txt"].clone();
    let key = entry_cloud_key(&meta, &entry, 0);
    let manifest = ctx.backend.get_manifest(&key).unwrap().expect("publish stores a manifest");
    assert_eq!(manifest.output_hashes.len(), 2);
    for path in ["out.txt", "out2.txt"] {
        assert_eq!(
            manifest.output_hashes[path],
            cook_cache::hash_file(&wd.join(path)).unwrap(),
            "{path}"
        );
    }
}

/// A backend that counts and records `batch_query` calls, delegating to a
/// `LocalBackend`.
struct CountingBackend {
    inner: cook_cache::backend::LocalBackend,
    queries: std::sync::Mutex<Vec<Vec<cook_cache::CloudKey>>>,
    /// Milliseconds every read call sleeps, standing in for network latency.
    delay_ms: std::sync::atomic::AtomicU64,
    /// Reads served, by method.
    gets: std::sync::atomic::AtomicU64,
    get_with_metas: std::sync::atomic::AtomicU64,
    get_manifests: std::sync::atomic::AtomicU64,
    /// Makes `batch_query` fail, as an unreachable store would.
    fail_queries: std::sync::atomic::AtomicBool,
    /// Lagged calls inside `lag` now, and the most there have been at once.
    in_flight: std::sync::atomic::AtomicUsize,
    peak_in_flight: std::sync::atomic::AtomicUsize,
    /// Every read in arrival order: 'M' for a manifest, 'A' for an artifact.
    read_order: std::sync::Mutex<String>,
    /// An output path whose artifact is served with other bytes than were stored.
    tampered_path: std::sync::Mutex<Option<String>>,
}

impl CountingBackend {
    fn new(dir: std::path::PathBuf) -> Self {
        Self {
            inner: cook_cache::backend::LocalBackend::new(dir),
            queries: Default::default(),
            delay_ms: Default::default(),
            gets: Default::default(),
            get_with_metas: Default::default(),
            get_manifests: Default::default(),
            fail_queries: Default::default(),
            in_flight: Default::default(),
            peak_in_flight: Default::default(),
            read_order: Default::default(),
            tampered_path: Default::default(),
        }
    }
    fn count(c: &std::sync::atomic::AtomicU64) {
        c.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }
    fn reads(&self) -> [u64; 3] {
        [&self.gets, &self.get_with_metas, &self.get_manifests].map(|c| c.load(std::sync::atomic::Ordering::Relaxed))
    }

    fn lag(&self) {
        use std::sync::atomic::Ordering::SeqCst;
        let now = self.in_flight.fetch_add(1, SeqCst) + 1;
        self.peak_in_flight.fetch_max(now, SeqCst);
        std::thread::sleep(std::time::Duration::from_millis(self.delay_ms.load(SeqCst)));
        self.in_flight.fetch_sub(1, SeqCst);
    }
}

impl cook_cache::CacheBackend for CountingBackend {
    fn batch_query(
        &self,
        keys: &[cook_cache::CloudKey],
    ) -> cook_cache::BackendResult<std::collections::BTreeSet<cook_cache::CloudKey>> {
        self.queries.lock().unwrap().push(keys.to_vec());
        self.lag();
        if self.fail_queries.load(std::sync::atomic::Ordering::Relaxed) {
            return Err(cook_cache::BackendError::Transient("store unreachable".into()));
        }
        self.inner.batch_query(keys)
    }
    fn get(
        &self,
        key: &cook_cache::CloudKey,
    ) -> cook_cache::BackendResult<Option<Box<dyn std::io::Read + Send>>> {
        Self::count(&self.gets);
        self.read_order.lock().unwrap().push('A');
        self.lag();
        self.inner.get(key)
    }
    fn get_with_meta(
        &self,
        key: &cook_cache::CloudKey,
    ) -> cook_cache::BackendResult<Option<(Box<dyn std::io::Read + Send>, cook_cache::ArtifactMeta)>> {
        Self::count(&self.get_with_metas);
        self.read_order.lock().unwrap().push('A');
        self.lag();
        let got = self.inner.get_with_meta(key)?;
        let tampered = self.tampered_path.lock().unwrap().clone();
        Ok(got.map(|(reader, meta)| match &tampered {
            Some(p) if *p == meta.output_path => {
                (Box::new(std::io::Cursor::new(b"tampered".to_vec())) as Box<dyn std::io::Read + Send>, meta)
            }
            _ => (reader, meta),
        }))
    }
    fn put(
        &self,
        key: &cook_cache::CloudKey,
        reader: &mut dyn std::io::Read,
        meta: &mut cook_cache::ArtifactMeta,
    ) -> cook_cache::BackendResult<()> {
        self.inner.put(key, reader, meta)
    }
    fn delete(&self, key: &cook_cache::CloudKey) -> cook_cache::BackendResult<()> {
        self.inner.delete(key)
    }
    fn health(&self) -> cook_cache::BackendResult<()> {
        self.inner.health()
    }
    fn put_manifest(
        &self,
        key: &cook_cache::CloudKey,
        manifest: &cook_cache::backend::DeterminantManifest,
    ) -> cook_cache::BackendResult<()> {
        self.inner.put_manifest(key, manifest)
    }
    fn get_manifest(
        &self,
        key: &cook_cache::CloudKey,
    ) -> cook_cache::BackendResult<Option<cook_cache::backend::DeterminantManifest>> {
        Self::count(&self.get_manifests);
        self.read_order.lock().unwrap().push('M');
        self.lag();
        self.inner.get_manifest(key)
    }
}

/// Run two cached units twice against one set of cache managers: the first
/// run (publish off) records them, the second hits both. Returns the
/// `batch_query` calls the second run made.
fn queries_of_a_run_of_two_hits(publish_second: bool) -> Vec<Vec<cook_cache::CloudKey>> {
    let (wd, tmp) = tmp_dir();
    std::fs::write(wd.join("in.txt"), "x").unwrap();
    let managers = {
        let mut m = empty_cache_managers("one", tmp.path());
        m.extend(empty_cache_managers("two", tmp.path()));
        m
    };
    let backend = Arc::new(CountingBackend::new(tmp.path().join("cloud")));
    let ctx = |publish_enabled| {
        Arc::new(CacheContext {
            denylist: Arc::new(cook_cache::EnvDenylist::baseline()),
            backend: backend.clone(),
            cloud_config: Arc::new(cook_cache::cloud_config::CloudConfig::default()),
            project_root: tmp.path().to_path_buf(),
            project_id: "test".to_string(),
            publish_enabled,
            replay_logs: false,
            skip_intermediates: false,
        })
    };
    for (run, publish) in [false, publish_second].into_iter().enumerate() {
        if run == 1 {
            // The cold first run's own presence query is not under test.
            backend.queries.lock().unwrap().clear();
        }
        let mut dag = Dag::new();
        for (recipe, out) in [("one", "o1.txt"), ("two", "o2.txt")] {
            let mut node = cook_node_disposition(
                shell(&format!("echo {recipe} > {out}")),
                recipe,
                wd.clone(),
                vec![out],
                Default::default(),
            );
            node.cache_meta.as_mut().unwrap().inputs = vec!["in.txt".into()];
            dag.add_node(node, &[]).unwrap();
        }
        execute_dag(
            dag,
            1,
            managers.clone(),
            None,
            ctx(publish),
            &[],
            &BTreeMap::new(),
            std::sync::Arc::new(BTreeMap::new()),
            &Default::default(),
            &Default::default(),
        )
        .unwrap();
    }
    let q = backend.queries.lock().unwrap().clone();
    q
}

#[test]
fn local_hits_are_backfilled_with_one_presence_query() {
    let q = queries_of_a_run_of_two_hits(true);
    assert_eq!(q.len(), 1, "one batch_query for the run, got {q:?}");
    assert_eq!(q[0].len(), 2, "carrying both units' keys");
}

#[test]
fn local_hits_make_no_presence_query_when_publish_is_off() {
    assert!(queries_of_a_run_of_two_hits(false).is_empty());
}

/// A counting backend over a local store, and the context that uses it.
fn counting_rig(tmp: &std::path::Path) -> (Arc<CountingBackend>, Arc<CacheContext>) {
    let backend = Arc::new(CountingBackend::new(tmp.join("cloud")));
    let ctx = Arc::new(CacheContext {
        denylist: Arc::new(cook_cache::EnvDenylist::baseline()),
        backend: backend.clone(),
        cloud_config: Arc::new(cook_cache::cloud_config::CloudConfig::default()),
        project_root: tmp.to_path_buf(),
        project_id: "test".to_string(),
        publish_enabled: true,
        replay_logs: false,
        skip_intermediates: false,
    });
    (backend, ctx)
}

/// Run ten independent producing units (`o{n}.txt`, each appending to
/// `ran.log` when it runs) with a fresh local index named `index`.
fn run_ten_units(wd: &std::path::Path, tmp: &std::path::Path, ctx: &Arc<CacheContext>, index: &str) {
    let mut managers = BTreeMap::new();
    let mut dag = Dag::new();
    for n in 0..10 {
        let recipe = format!("r{n}");
        managers.extend(empty_cache_managers(&recipe, &tmp.join(index)));
        let out = format!("o{n}.txt");
        let mut node = cook_node_disposition(
            shell(&format!("echo {n} > {out}; echo ran >> ran.log")),
            &recipe,
            wd.to_path_buf(),
            vec![out.as_str()],
            Default::default(),
        );
        node.cache_meta.as_mut().unwrap().inputs = vec!["in.txt".into()];
        dag.add_node(node, &[]).unwrap();
    }
    execute_dag(
        dag,
        1,
        managers,
        None,
        ctx.clone(),
        &[],
        &BTreeMap::new(),
        std::sync::Arc::new(BTreeMap::new()),
        &Default::default(),
        &Default::default(),
    )
    .unwrap();
}

fn ran_count(wd: &std::path::Path) -> usize {
    std::fs::read_to_string(wd.join("ran.log")).map_or(0, |s| s.lines().count())
}

fn remove_ten_outputs(wd: &std::path::Path) {
    for n in 0..10 {
        std::fs::remove_file(wd.join(format!("o{n}.txt"))).unwrap();
    }
}

/// Ten independent units restored from a cold local index over a slow shared
/// store: the lookups overlap (at most the pool's 8 at once).
#[test]
fn a_ready_batch_probes_the_shared_store_concurrently() {
    let (wd, tmp) = tmp_dir();
    std::fs::write(wd.join("in.txt"), "x").unwrap();
    let (backend, ctx) = counting_rig(tmp.path());
    run_ten_units(&wd, tmp.path(), &ctx, "cold-1");
    assert_eq!(ran_count(&wd), 10);
    remove_ten_outputs(&wd);

    backend.delay_ms.store(25, std::sync::atomic::Ordering::Relaxed);
    run_ten_units(&wd, tmp.path(), &ctx, "cold-2");

    for n in 0..10 {
        assert_eq!(std::fs::read_to_string(wd.join(format!("o{n}.txt"))).unwrap().trim(), n.to_string());
    }
    assert_eq!(ran_count(&wd), 10, "no unit ran again");
    let peak = backend.peak_in_flight.load(std::sync::atomic::Ordering::SeqCst);
    assert!((2..=8).contains(&peak), "lookups overlap, bounded by the pool of 8; peak in flight was {peak}");
}

/// Ten misses against an empty store cost one presence query and no reads.
#[test]
fn a_levels_misses_cost_one_presence_query() {
    let (wd, tmp) = tmp_dir();
    std::fs::write(wd.join("in.txt"), "x").unwrap();
    let (backend, ctx) = counting_rig(tmp.path());
    run_ten_units(&wd, tmp.path(), &ctx, "cold");

    let q = backend.queries.lock().unwrap().clone();
    assert_eq!(q.len(), 1, "one batch_query for the level, got {}", q.len());
    assert_eq!(q[0].len(), 10);
    assert_eq!(backend.reads(), [0, 0, 0], "no get, get_with_meta or get_manifest");
    assert_eq!(ran_count(&wd), 10, "every unit ran");
    for n in 0..10 {
        assert!(wd.join(format!("o{n}.txt")).exists());
    }
}

/// Warm store, cold index: the presence query finds every unit, so each is
/// still restored (nothing re-runs), with or without the query working.
fn warm_restore_hits_all(fail_queries: bool) -> Vec<Vec<cook_cache::CloudKey>> {
    let (wd, tmp) = tmp_dir();
    std::fs::write(wd.join("in.txt"), "x").unwrap();
    let (backend, ctx) = counting_rig(tmp.path());
    run_ten_units(&wd, tmp.path(), &ctx, "cold-1");
    remove_ten_outputs(&wd);
    backend.queries.lock().unwrap().clear();
    backend.fail_queries.store(fail_queries, std::sync::atomic::Ordering::Relaxed);

    run_ten_units(&wd, tmp.path(), &ctx, "cold-2");
    for n in 0..10 {
        assert_eq!(std::fs::read_to_string(wd.join(format!("o{n}.txt"))).unwrap().trim(), n.to_string());
    }
    assert_eq!(ran_count(&wd), 10, "no unit ran again");
    let q = backend.queries.lock().unwrap().clone();
    q
}

#[test]
fn a_warm_level_still_hits_after_the_presence_query() {
    let q = warm_restore_hits_all(false);
    // The lookup's query only: a hit the store served is not backfilled.
    assert_eq!(q.len(), 1, "got {} queries", q.len());
    assert_eq!(q[0].len(), 10, "the lookup query carries every unit's artifact key");
}

#[test]
fn a_failed_presence_query_falls_back_to_per_unit_checks() {
    let q = warm_restore_hits_all(true);
    // The failed lookup query only: it is not retried, and store-served hits are not backfilled.
    assert_eq!(q.len(), 1, "the lookup query is not retried, got {}", q.len());
}

// ---------------------------------------------------------------------------
// Concurrent publishing: independent units and one unit's artifacts go up
// together, bounded; a unit's observation and manifest still follow its artifacts.
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
enum PutOp {
    Artifact([u8; 32]),
    Manifest([u8; 32]),
}

#[derive(Default)]
struct PutLog {
    /// (is_start, op), in the order the events happened.
    events: Vec<(bool, PutOp)>,
    started_puts: usize,
    in_flight: usize,
    max_in_flight: usize,
}

/// Records every `put` / `put_manifest` start and end, delegating to a `LocalBackend`.
/// Puts whose start index is in `rendezvous` wait (up to 2 s) until a second put is in
/// flight, so code that publishes serially times out; the put at `slow` index sleeps 0.6 s.
struct RecordingBackend {
    inner: cook_cache::backend::LocalBackend,
    log: std::sync::Mutex<PutLog>,
    cv: std::sync::Condvar,
    rendezvous: std::ops::Range<usize>,
    slow: Option<usize>,
    /// Every put and manifest put sleeps this long, so concurrent ones overlap.
    pause: Duration,
}

impl RecordingBackend {
    fn new(dir: &std::path::Path, rendezvous: std::ops::Range<usize>, slow: Option<usize>) -> Arc<Self> {
        Arc::new(Self {
            inner: cook_cache::backend::LocalBackend::new(dir.to_path_buf()),
            log: Default::default(),
            cv: Default::default(),
            rendezvous,
            slow,
            pause: Duration::ZERO,
        })
    }
    fn pausing(dir: &std::path::Path, pause: Duration) -> Arc<Self> {
        Arc::new(Self {
            inner: cook_cache::backend::LocalBackend::new(dir.to_path_buf()),
            log: Default::default(),
            cv: Default::default(),
            rendezvous: 0..0,
            slow: None,
            pause,
        })
    }
    fn begin(&self, op: PutOp, is_put: bool) {
        let mut log = self.log.lock().unwrap();
        let idx = log.started_puts;
        if is_put {
            log.started_puts += 1;
        }
        log.events.push((true, op));
        log.in_flight += 1;
        log.max_in_flight = log.max_in_flight.max(log.in_flight);
        self.cv.notify_all();
        let log = if is_put && self.rendezvous.contains(&idx) {
            self.cv.wait_timeout_while(log, Duration::from_secs(2), |l| l.in_flight < 2).unwrap().0
        } else {
            log
        };
        drop(log);
        if is_put && self.slow == Some(idx) {
            std::thread::sleep(Duration::from_millis(600));
        }
        std::thread::sleep(self.pause);
    }
    fn end(&self, op: PutOp) {
        let mut log = self.log.lock().unwrap();
        log.events.push((false, op));
        log.in_flight -= 1;
        self.cv.notify_all();
    }
}

impl cook_cache::CacheBackend for RecordingBackend {
    fn batch_query(
        &self,
        keys: &[cook_cache::CloudKey],
    ) -> cook_cache::BackendResult<std::collections::BTreeSet<cook_cache::CloudKey>> {
        self.inner.batch_query(keys)
    }
    fn get(
        &self,
        key: &cook_cache::CloudKey,
    ) -> cook_cache::BackendResult<Option<Box<dyn std::io::Read + Send>>> {
        self.inner.get(key)
    }
    fn get_with_meta(
        &self,
        key: &cook_cache::CloudKey,
    ) -> cook_cache::BackendResult<Option<(Box<dyn std::io::Read + Send>, cook_cache::ArtifactMeta)>> {
        self.inner.get_with_meta(key)
    }
    fn put(
        &self,
        key: &cook_cache::CloudKey,
        reader: &mut dyn std::io::Read,
        meta: &mut cook_cache::ArtifactMeta,
    ) -> cook_cache::BackendResult<()> {
        self.begin(PutOp::Artifact(*key), true);
        let r = self.inner.put(key, reader, meta);
        self.end(PutOp::Artifact(*key));
        r
    }
    fn delete(&self, key: &cook_cache::CloudKey) -> cook_cache::BackendResult<()> {
        self.inner.delete(key)
    }
    fn health(&self) -> cook_cache::BackendResult<()> {
        self.inner.health()
    }
    fn put_manifest(
        &self,
        key: &cook_cache::CloudKey,
        manifest: &cook_cache::backend::DeterminantManifest,
    ) -> cook_cache::BackendResult<()> {
        self.begin(PutOp::Manifest(*key), false);
        let r = self.inner.put_manifest(key, manifest);
        self.end(PutOp::Manifest(*key));
        r
    }
    fn get_manifest(
        &self,
        key: &cook_cache::CloudKey,
    ) -> cook_cache::BackendResult<Option<cook_cache::backend::DeterminantManifest>> {
        self.inner.get_manifest(key)
    }
}

/// Runs one cold build of `units` (recipe, shell command, outputs) with every
/// unit independent, publishing to `backend`.
fn run_publishing(backend: Arc<RecordingBackend>, units: &[(&str, &str, &[&str])]) {
    let (wd, tmp) = tmp_dir();
    let mut managers = BTreeMap::new();
    let mut dag = Dag::new();
    for (recipe, cmd, outs) in units {
        managers.extend(empty_cache_managers(recipe, tmp.path()));
        dag.add_node(
            cook_node_disposition(shell(cmd), recipe, wd.clone(), outs.to_vec(), Default::default()),
            &[],
        )
        .unwrap();
    }
    let ctx = Arc::new(CacheContext {
        denylist: Arc::new(cook_cache::EnvDenylist::baseline()),
        backend,
        cloud_config: Arc::new(cook_cache::cloud_config::CloudConfig::default()),
        project_root: tmp.path().to_path_buf(),
        project_id: "test".to_string(),
        publish_enabled: true,
        replay_logs: false,
        skip_intermediates: false,
    });
    execute_dag(
        dag,
        4,
        managers,
        None,
        ctx,
        &[],
        &BTreeMap::new(),
        Arc::new(BTreeMap::new()),
        &Default::default(),
        &Default::default(),
    )
    .unwrap();
}

const THREE_OUTPUTS: &[&str] = &["o1.txt", "o2.txt", "o3.txt"];
const MAKE_THREE: &str = "echo 1 > o1.txt; echo 2 > o2.txt; echo 3 > o3.txt";

#[test]
fn one_units_artifacts_are_published_concurrently() {
    let store = TempDir::new().unwrap();
    let backend = RecordingBackend::new(store.path(), 0..3, None);
    run_publishing(backend.clone(), &[("solo", MAKE_THREE, THREE_OUTPUTS)]);
    let max = backend.log.lock().unwrap().max_in_flight;
    assert!(max >= 2, "a unit's three outputs went up one at a time (max in flight {max})");
}

#[test]
fn independent_units_that_finish_together_publish_concurrently() {
    // Unit z finishes at once and its first put is slow, so a and b (0.2 s each)
    // are both queued when the loop next looks; their puts are the 3rd and 4th.
    let store = TempDir::new().unwrap();
    let backend = RecordingBackend::new(store.path(), 2..4, Some(0));
    run_publishing(
        backend.clone(),
        &[
            ("z", "echo z > oz.txt", &["oz.txt"]),
            ("a", "sleep 0.2; echo a > oa.txt", &["oa.txt"]),
            ("b", "sleep 0.2; echo b > ob.txt", &["ob.txt"]),
        ],
    );
    let max = backend.log.lock().unwrap().max_in_flight;
    assert!(max >= 2, "two queued units were published one after the other (max in flight {max})");
}

#[test]
fn requests_in_flight_stay_within_the_publish_bound_across_units() {
    // Eight units of nine outputs each: nested per-unit fan-out alone would put far more
    // than MAX_IN_FLIGHT requests on the wire.
    let store = TempDir::new().unwrap();
    let backend = RecordingBackend::pausing(store.path(), Duration::from_millis(60));
    let outs: Vec<String> = (0..9).map(|i| format!("o{i}.txt")).collect();
    let outs_ref: Vec<&str> = outs.iter().map(String::as_str).collect();
    let cmd = "for i in 0 1 2 3 4 5 6 7 8; do echo $i > o$i.txt; done";
    let names: Vec<String> = (0..8).map(|i| format!("u{i}")).collect();
    let units: Vec<(&str, &str, &[&str])> = names.iter().map(|n| (n.as_str(), cmd, outs_ref.as_slice())).collect();
    run_publishing(backend.clone(), &units);
    let max = backend.log.lock().unwrap().max_in_flight;
    let bound = cook_cache::cloud_backend::MAX_IN_FLIGHT;
    assert!(max >= 2, "nothing overlapped (max in flight {max})");
    assert!(max <= bound, "{max} requests in flight; the bound is {bound}");
}

#[test]
fn a_manifest_is_put_after_its_artifacts_and_the_observation_after_the_rest() {
    let store = TempDir::new().unwrap();
    let backend = RecordingBackend::new(store.path(), 0..4, None);
    run_publishing(
        backend.clone(),
        &[("p", MAKE_THREE, THREE_OUTPUTS), ("q", MAKE_THREE, THREE_OUTPUTS)],
    );
    let log = backend.log.lock().unwrap();
    assert!(log.max_in_flight >= 2, "nothing overlapped, so ordering proves nothing");
    let pos = |start: bool, op: &PutOp| log.events.iter().position(|(s, o)| *s == start && o == op);
    let manifests: Vec<[u8; 32]> = log
        .events
        .iter()
        .filter_map(|(s, o)| match o {
            PutOp::Manifest(k) if *s => Some(*k),
            _ => None,
        })
        .collect();
    assert_eq!(manifests.len(), 2, "both units publish a manifest");
    for k in manifests {
        let manifest_start = pos(true, &PutOp::Manifest(k)).unwrap();
        let obs = PutOp::Artifact(cook_cache::artifact_key(
            &k,
            cook_cache::OBSERVATION_INDEX,
            cook_cache::OBSERVATION_PATH,
        ));
        let obs_start = pos(true, &obs).expect("observation put");
        assert!(pos(false, &obs).unwrap() < manifest_start, "observation ended before the manifest started");
        for (i, path) in THREE_OUTPUTS.iter().enumerate() {
            let a = PutOp::Artifact(cook_cache::artifact_key(&k, i as u32, path));
            let end = pos(false, &a).expect("output put");
            assert!(end < obs_start, "{path} ended before the observation started");
            assert!(end < manifest_start, "{path} ended before the manifest started");
        }
    }
}

// ---------------------------------------------------------------------------
// The warm walk: a fresh checkout looks the graph up by manifests alone.
// ---------------------------------------------------------------------------

/// Executes `dag`; returns (recipes that ran, recipes reported as cache hits).
fn run_dag(
    dag: Dag<WorkNode>,
    managers: BTreeMap<String, Arc<ThreadSafeCacheManager>>,
    ctx: &Arc<CacheContext>,
) -> (Vec<String>, Vec<String>) {
    run_dag_probed(dag, managers, ctx, &BTreeMap::new())
}

/// [`run_dag`] with the probe units its `Probe` nodes resolve against.
fn run_dag_probed(
    dag: Dag<WorkNode>,
    managers: BTreeMap<String, Arc<ThreadSafeCacheManager>>,
    ctx: &Arc<CacheContext>,
    probes: &BTreeMap<usize, (cook_contracts::ProbeUnit, PathBuf, bool)>,
) -> (Vec<String>, Vec<String>) {
    let (tx, rx) = mpsc::channel();
    execute_dag(
        dag,
        2,
        managers,
        Some(tx),
        ctx.clone(),
        &[],
        probes,
        Arc::new(BTreeMap::new()),
        &Default::default(),
        &Default::default(),
    )
    .unwrap();
    let (mut ran, mut hit) = (Vec::new(), Vec::new());
    for ev in rx.try_iter() {
        match ev {
            EngineEvent::NodeStarted { recipe, .. } => ran.push(recipe),
            EngineEvent::NodeCacheHit { recipe, .. } => hit.push(recipe),
            _ => {}
        }
    }
    (ran, hit)
}

/// The probe a sealed graph starts with, and the key its units seal.
#[derive(Clone, Copy)]
struct Seal<'a> {
    produced: &'a str,
    sealed: &'a str,
}

/// A checkout of three sources, `cp`ed by three seed units, and a link unit
/// that concatenates their outputs.
struct LinkWorkspace {
    wd: PathBuf,
    managers: BTreeMap<String, Arc<ThreadSafeCacheManager>>,
}

impl LinkWorkspace {
    fn new(root: &std::path::Path, name: &str) -> Self {
        let wd = root.join(name);
        std::fs::create_dir_all(wd.join("src")).unwrap();
        let mut managers = BTreeMap::new();
        for i in 0..3 {
            std::fs::write(wd.join(format!("src/{i}.s")), format!("seed {i}\n")).unwrap();
            managers.extend(empty_cache_managers(&format!("s{i}"), &root.join(format!("idx-{name}"))));
        }
        managers.extend(empty_cache_managers("link", &root.join(format!("idx-{name}"))));
        Self { wd, managers }
    }

    /// Builds the graph; returns (recipes that ran, recipes reported as cache hits).
    fn build(&self, ctx: &Arc<CacheContext>) -> (Vec<String>, Vec<String>) {
        self.build_sealed(ctx, None)
    }

    /// [`Self::build`], with every unit sealing `seal.sealed` and the seeds depending on a probe
    /// that produces `seal.produced`. The probe's own run is left out of `ran`.
    fn build_sealed(&self, ctx: &Arc<CacheContext>, seal: Option<Seal>) -> (Vec<String>, Vec<String>) {
        let mut dag = Dag::new();
        let mut probes = BTreeMap::new();
        let probe_deps: Vec<usize> = seal
            .map(|Seal { produced, .. }| {
                let id = dag.add_node(probe_work_node(produced, "return 42", self.wd.clone()), &[]).unwrap();
                probes.insert(id, (probe_unit(produced, "return 42"), self.wd.clone(), false));
                id
            })
            .into_iter()
            .collect();
        let seal_keys: std::collections::BTreeSet<LocalProbeKey> =
            seal.map(|Seal { sealed, .. }| LocalProbeKey::new(sealed)).into_iter().collect();
        let mut seeds = Vec::new();
        for i in 0..3 {
            let mut node = cook_node_disposition(
                shell(&format!("cp src/{i}.s out/{i}.o")),
                &format!("s{i}"),
                self.wd.clone(),
                vec![format!("out/{i}.o").as_str()],
                Default::default(),
            );
            node.cache_meta.as_mut().unwrap().inputs = vec![format!("src/{i}.s").into()];
            node.cache_meta.as_mut().unwrap().seal_keys = seal_keys.clone();
            seeds.push(dag.add_node(node, &probe_deps).unwrap());
        }
        let mut link = cook_node_disposition(
            shell("cat out/0.o out/1.o out/2.o > out/game.bin"),
            "link",
            self.wd.clone(),
            vec!["out/game.bin"],
            Default::default(),
        );
        link.cache_meta.as_mut().unwrap().inputs = (0..3).map(|i| format!("out/{i}.o").into()).collect();
        link.cache_meta.as_mut().unwrap().seal_keys = seal_keys;
        dag.add_node(link, &seeds).unwrap();
        let (mut ran, hit) = run_dag_probed(dag, self.managers.clone(), ctx, &probes);
        ran.retain(|r| !r.starts_with("probe:"));
        (ran, hit)
    }

    fn game(&self) -> String {
        std::fs::read_to_string(self.wd.join("out/game.bin")).unwrap()
    }
}

/// A cold build in workspace `a` that publishes into the returned rig.
fn published_link_graph() -> (TempDir, Arc<CountingBackend>, Arc<CacheContext>, LinkWorkspace) {
    let tmp = TempDir::new().unwrap();
    let (backend, ctx) = counting_rig(tmp.path());
    let a = LinkWorkspace::new(tmp.path(), "a");
    let (ran, hit) = a.build(&ctx);
    assert_eq!(ran.len(), 4);
    assert!(hit.is_empty());
    (tmp, backend, ctx, a)
}

#[test]
fn a_cold_build_costs_one_presence_query_and_no_seed_manifest_reads() {
    let tmp = TempDir::new().unwrap();
    let (backend, ctx) = counting_rig(tmp.path());
    LinkWorkspace::new(tmp.path(), "a").build(&ctx);
    assert_eq!(backend.queries.lock().unwrap().len(), 1, "one presence query for the seed level");
    // Only the link, whose key needs the seeds' outputs, reads a manifest; the absent seeds cost none.
    assert_eq!(backend.read_order.lock().unwrap().matches('M').count(), 1);
}

#[test]
fn a_warm_walk_reads_every_manifest_before_any_artifact() {
    let (tmp, backend, ctx, a) = published_link_graph();
    backend.queries.lock().unwrap().clear();
    backend.read_order.lock().unwrap().clear();

    let b = LinkWorkspace::new(tmp.path(), "b");
    let (ran, hit) = b.build(&ctx);

    assert!(ran.is_empty(), "nothing rebuilt: {ran:?}");
    assert_eq!(hit.len(), 4, "every unit is a cache hit: {hit:?}");
    assert_eq!(b.game(), a.game());
    for i in 0..3 {
        assert_eq!(
            std::fs::read(b.wd.join(format!("out/{i}.o"))).unwrap(),
            std::fs::read(a.wd.join(format!("out/{i}.o"))).unwrap()
        );
    }
    let order = backend.read_order.lock().unwrap().clone();
    assert_eq!(&order[..4], "MMMM", "the seeds' and the link's manifests come first: {order}");
    assert_eq!(order.matches('M').count(), 4, "one manifest read per unit: {order}");
    assert!(order[4..].chars().all(|c| c == 'A') && order.len() > 4, "then the artifacts: {order}");
    assert_eq!(backend.queries.lock().unwrap().len(), 1, "the seed level's presence query, and no backfill: store-served hits");
}

#[test]
fn a_warm_walk_runs_past_the_probe_a_sealed_graph_starts_with() {
    // probe -> three sealed seeds -> a sealed link: the seeds are ready only after the probe
    // completes, so the walk starts from that completion, not from the DAG's seed.
    let tmp = TempDir::new().unwrap();
    let (backend, ctx) = counting_rig(tmp.path());
    let a = LinkWorkspace::new(tmp.path(), "a");
    let seal = Some(Seal { produced: "test:seal", sealed: "test:seal" });
    let (ran, _) = a.build_sealed(&ctx, seal);
    assert_eq!(ran.len(), 4);
    backend.read_order.lock().unwrap().clear();

    let b = LinkWorkspace::new(tmp.path(), "b");
    let (ran, hit) = b.build_sealed(&ctx, seal);

    assert!(ran.is_empty(), "nothing rebuilt: {ran:?}");
    assert_eq!(hit.len(), 4, "every unit is a cache hit: {hit:?}");
    assert_eq!(b.game(), a.game());
    let order = backend.read_order.lock().unwrap().clone();
    assert_eq!(&order[..4], "MMMM", "the seeds' and the link's manifests come first: {order}");
    assert_eq!(order.matches('M').count(), 4, "one manifest read per unit: {order}");
}

#[test]
fn a_sealed_unit_whose_probe_has_not_produced_its_key_is_never_walked() {
    // The units seal a key no probe produces, so its value is not in the store: the walk must
    // refuse them, so manifests are not all read before the first artifact.
    let tmp = TempDir::new().unwrap();
    let (backend, ctx) = counting_rig(tmp.path());
    let a = LinkWorkspace::new(tmp.path(), "a");
    let seal = Some(Seal { produced: "test:other", sealed: "test:ghost" });
    a.build_sealed(&ctx, seal);
    backend.read_order.lock().unwrap().clear();

    let b = LinkWorkspace::new(tmp.path(), "b");
    let (ran, hit) = b.build_sealed(&ctx, seal);

    assert!(ran.is_empty(), "the ordinary path still hits: {ran:?}");
    assert_eq!(hit.len(), 4);
    let order = backend.read_order.lock().unwrap().clone();
    assert_ne!(&order[..4], "MMMM", "no walk: {order}");
}

#[test]
fn a_walked_hit_whose_artifact_does_not_match_its_manifest_is_rolled_back_with_its_dependents() {
    let (tmp, backend, ctx, a) = published_link_graph();
    *backend.tampered_path.lock().unwrap() = Some("out/1.o".to_string());
    backend.read_order.lock().unwrap().clear();

    let b = LinkWorkspace::new(tmp.path(), "b");
    let (ran, hit) = b.build(&ctx);

    // The tampered seed is not pre-decided, and its ordinary fetch checks the same recorded
    // hash, so it rebuilds; the link is then decided on the rebuilt seed by the ordinary pass.
    assert_eq!(ran, vec!["s1".to_string()], "only the tampered seed rebuilds");
    assert_eq!(hit.len(), 3);
    // Four walked manifests, then the tampered seed's and the link's own lookups in the ordinary pass.
    assert_eq!(backend.read_order.lock().unwrap().matches('M').count(), 6);
    assert_eq!(std::fs::read_to_string(b.wd.join("out/1.o")).unwrap(), std::fs::read_to_string(a.wd.join("out/1.o")).unwrap());
    assert_eq!(b.game(), a.game());
}

#[test]
fn a_locally_warm_build_never_starts_the_walk() {
    let (tmp, backend, ctx, _a) = published_link_graph();
    let b = LinkWorkspace::new(tmp.path(), "b");
    b.build(&ctx);
    backend.read_order.lock().unwrap().clear();

    let (ran, hit) = b.build(&ctx);

    assert!(ran.is_empty());
    assert_eq!(hit.len(), 4);
    assert_eq!(*backend.read_order.lock().unwrap(), "", "local entries answer: no manifest or artifact read");
}

#[test]
fn a_walked_hit_is_not_accepted_when_a_dependency_was_rejected_even_if_its_own_checks_pass() {
    // seed -> mid -> top, each a `cp` after a seed that stamps the time, so a rebuilt seed differs
    // from the published one. The seed's served artifact is tampered: the seed fails its restore
    // (walk and ordinary fetch alike) and rebuilds, mid fails its input-hash check, but top's
    // restore and input hashes verify, since out/2.o came from the store.
    let tmp = TempDir::new().unwrap();
    let (backend, ctx) = counting_rig(tmp.path());
    let build = |name: &str| {
        let wd = tmp.path().join(name);
        std::fs::create_dir_all(wd.join("src")).unwrap();
        std::fs::write(wd.join("src/1.s"), "seed 1\n").unwrap();
        let mut managers = BTreeMap::new();
        let mut dag = Dag::new();
        let mut prev: Option<usize> = None;
        for (i, (from, to)) in [("src/1.s", "out/1.o"), ("out/1.o", "out/2.o"), ("out/2.o", "out/3.o")].into_iter().enumerate() {
            let recipe = format!("c{i}");
            managers.extend(empty_cache_managers(&recipe, &tmp.path().join(format!("idx-{name}"))));
            let stamp = if i == 0 { " && date +%s%N >> out/1.o" } else { "" };
            let mut node = cook_node_disposition(
                shell(&format!("mkdir -p out && cp {from} {to}{stamp}")),
                &recipe,
                wd.clone(),
                vec![to],
                Default::default(),
            );
            node.cache_meta.as_mut().unwrap().inputs = vec![from.into()];
            let deps: Vec<usize> = prev.into_iter().collect();
            prev = Some(dag.add_node(node, &deps).unwrap());
        }
        let (_, hits) = run_dag(dag, managers, &ctx);
        (wd, hits.len())
    };
    build("a");
    *backend.tampered_path.lock().unwrap() = Some("out/1.o".to_string());

    let (wd, hits) = build("b");

    let seed = std::fs::read(wd.join("out/1.o")).unwrap();
    assert_eq!(std::fs::read(wd.join("out/2.o")).unwrap(), seed, "mid is built from the rebuilt seed");
    assert_eq!(std::fs::read(wd.join("out/3.o")).unwrap(), seed, "top is built from the mid that is on disk");
    assert_eq!(hits, 0, "nothing is a hit; mid and top were not walked in");
}

#[test]
fn a_lone_cold_walkable_seed_reads_its_manifest_once() {
    // One seed is below the two the presence prefilter needs, so the walk's manifest read is the
    // only evidence the store lacks the unit; its ordinary decision must not ask again.
    let tmp = TempDir::new().unwrap();
    let (backend, ctx) = counting_rig(tmp.path());
    let wd = tmp.path().join("a");
    std::fs::create_dir_all(wd.join("src")).unwrap();
    std::fs::write(wd.join("src/0.s"), "seed 0\n").unwrap();
    let managers = empty_cache_managers("s0", &tmp.path().join("idx"));
    let mut dag = Dag::new();
    let mut node = cook_node_disposition(shell("cp src/0.s out/0.o"), "s0", wd.clone(), vec!["out/0.o"], Default::default());
    node.cache_meta.as_mut().unwrap().inputs = vec!["src/0.s".into()];
    dag.add_node(node, &[]).unwrap();

    let (ran, _) = run_dag(dag, managers, &ctx);

    assert_eq!(ran, vec!["s0".to_string()]);
    assert_eq!(backend.read_order.lock().unwrap().matches('M').count(), 1, "one manifest read in all");
    // A known-absent manifest must not suppress the artifact read a key-only fetch makes.
    assert!(backend.read_order.lock().unwrap().contains('A'), "the caller-list artifact read still happens");
}

/// `ctx` with the opt-in on.
fn skipping(ctx: &Arc<CacheContext>) -> Arc<CacheContext> {
    Arc::new(CacheContext { skip_intermediates: true, ..(**ctx).clone() })
}

fn has_local_entry(w: &LinkWorkspace, recipe: &str) -> bool {
    w.managers[recipe].lookup_step(recipe, &format!("k_{recipe}"), "").entry.is_some()
}

#[test]
fn skipping_intermediates_downloads_only_the_final_units_outputs() {
    let (tmp, backend, ctx, a) = published_link_graph();
    backend.read_order.lock().unwrap().clear();

    let b = LinkWorkspace::new(tmp.path(), "b");
    let (ran, hit) = b.build(&skipping(&ctx));

    assert!(ran.is_empty(), "nothing rebuilt: {ran:?}");
    assert_eq!(hit.len(), 4, "every unit is a cache hit: {hit:?}");
    assert_eq!(b.game(), a.game());
    for i in 0..3 {
        assert!(!b.wd.join(format!("out/{i}.o")).exists(), "seed {i} was not downloaded");
    }
    assert_eq!(*backend.read_order.lock().unwrap(), "MMMMA", "four manifests, then the link's one artifact");
    for recipe in ["s0", "s1", "s2", "link"] {
        assert!(!has_local_entry(&b, recipe), "{recipe} has no local record: its inputs are not on disk");
    }
}

#[test]
fn a_run_after_a_skipping_one_fetches_what_it_left_out() {
    let (tmp, _backend, ctx, a) = published_link_graph();
    let b = LinkWorkspace::new(tmp.path(), "b");
    b.build(&skipping(&ctx));

    let (ran, hit) = b.build(&ctx);

    assert!(ran.is_empty(), "nothing rebuilt: {ran:?}");
    assert_eq!(hit.len(), 4);
    assert_eq!(b.game(), a.game());
    for i in 0..3 {
        assert_eq!(
            std::fs::read(b.wd.join(format!("out/{i}.o"))).unwrap(),
            std::fs::read(a.wd.join(format!("out/{i}.o"))).unwrap(),
            "seed {i} re-fetched"
        );
    }
    assert!(has_local_entry(&b, "link"));
}

#[test]
fn a_skipping_run_whose_final_artifact_is_bad_restores_what_it_needs_and_rebuilds() {
    let (tmp, _backend, ctx, a) = published_link_graph();
    // The link's manifest stays; its artifact (blob and sidecar) leaves the store.
    for shard in std::fs::read_dir(tmp.path().join("cloud")).unwrap().flatten().filter(|e| e.path().is_dir()) {
        for f in std::fs::read_dir(shard.path()).unwrap().flatten() {
            let path = f.path();
            if path.to_string_lossy().ends_with("meta.json")
                && std::fs::read_to_string(&path).unwrap().contains("out/game.bin")
            {
                std::fs::remove_file(path.with_extension("").with_extension("")).ok();
                std::fs::remove_file(&path).unwrap();
            }
        }
    }

    let b = LinkWorkspace::new(tmp.path(), "b");
    let (ran, hit) = b.build(&skipping(&ctx));

    assert_eq!(ran, vec!["link".to_string()], "only the link rebuilds, from seeds restored by the ordinary pass");
    assert_eq!(hit.len(), 3);
    assert_eq!(b.game(), a.game());
    for i in 0..3 {
        assert!(b.wd.join(format!("out/{i}.o")).exists(), "seed {i} restored");
        assert!(has_local_entry(&b, &format!("s{i}")));
    }
}

#[test]
fn a_candidate_past_the_first_level_with_one_walked_and_one_completed_dependency_is_walked() {
    // b0 and p are locally warm (they complete without the walk); a (after p) is a walk hit, and
    // c (after a and b0) has one dependency walked this batch and one completed in an earlier one.
    let tmp = TempDir::new().unwrap();
    let (backend, ctx) = counting_rig(tmp.path());
    let unit = |name: &str, cmd: &str, inputs: &[&str], out: &str, wd: &PathBuf| {
        let mut node = cook_node_disposition(shell(cmd), name, wd.clone(), vec![out], Default::default());
        node.cache_meta.as_mut().unwrap().inputs = inputs.iter().map(|i| (*i).into()).collect();
        node
    };
    let managers = |name: &str| {
        let mut m = BTreeMap::new();
        for r in ["b0", "p", "a", "c"] {
            m.extend(empty_cache_managers(r, &tmp.path().join(format!("idx-{name}"))));
        }
        m
    };
    let build = |name: &str, whole: bool| {
        let wd = tmp.path().join(name);
        std::fs::create_dir_all(wd.join("src")).unwrap();
        std::fs::write(wd.join("src/b.s"), "b\n").unwrap();
        std::fs::write(wd.join("src/p.s"), "p\n").unwrap();
        let mut dag = Dag::new();
        let b0 = dag.add_node(unit("b0", "cp src/b.s out/b.o", &["src/b.s"], "out/b.o", &wd), &[]).unwrap();
        let p = dag.add_node(unit("p", "cp src/p.s out/p.o", &["src/p.s"], "out/p.o", &wd), &[]).unwrap();
        if whole {
            let a = dag.add_node(unit("a", "cp out/p.o out/a.o", &["out/p.o"], "out/a.o", &wd), &[p]).unwrap();
            dag.add_node(unit("c", "cat out/a.o out/b.o > out/c.o", &["out/a.o", "out/b.o"], "out/c.o", &wd), &[a, b0]).unwrap();
        }
        (wd, dag)
    };
    let (wa, da) = build("a", true);
    run_dag(da, managers("a"), &ctx);
    // b: warm only b0 and p locally, by running a dag of just those two.
    let mb = managers("b");
    let (wb, warm) = build("b", false);
    run_dag(warm, mb.clone(), &ctx);
    let (_, full) = build("b", true);
    backend.read_order.lock().unwrap().clear();

    let (ran, _) = run_dag(full, mb, &ctx);

    assert!(ran.is_empty(), "nothing rebuilt: {ran:?}");
    let order = backend.read_order.lock().unwrap().clone();
    assert_eq!(&order[..2], "MM", "a's and c's manifests are read before any artifact: {order}");
    assert_eq!(std::fs::read(wb.join("out/c.o")).unwrap(), std::fs::read(wa.join("out/c.o")).unwrap());
}

// ---------------------------------------------------------------------------
// One unit's outputs restore at once, under the run's request bound.
// ---------------------------------------------------------------------------

/// How the second build of [`peak_restoring`] finds the first one's outputs.
#[derive(Clone, Copy)]
enum Second {
    /// A fresh checkout: the warm walk serves the units from their manifests.
    Walked,
    /// A fresh checkout whose units the walk does not take (a depfile names
    /// more inputs): the ordinary fetch by key serves them.
    Fetched,
    /// The same checkout with its outputs deleted: the local record's restore.
    Deleted,
}

/// Builds `units` independent units of `outputs` same-stem outputs each, then
/// a second time as `second` says against a store that lags every read.
/// Asserts the second build ran nothing and restored every output byte for
/// byte; returns its peak of reads in flight.
fn peak_restoring(units: usize, outputs: usize, second: Second) -> usize {
    let tmp = TempDir::new().unwrap();
    let (backend, ctx) = counting_rig(tmp.path());
    let build = |name: &str, index: &str| {
        let wd = tmp.path().join(name);
        std::fs::create_dir_all(wd.join("src")).unwrap();
        let mut managers = BTreeMap::new();
        let mut dag = Dag::new();
        for u in 0..units {
            let recipe = format!("u{u}");
            std::fs::write(wd.join(format!("src/{u}.s")), format!("unit {u}\n")).unwrap();
            managers.extend(empty_cache_managers(&recipe, &tmp.path().join(index)));
            let outs: Vec<String> = (0..outputs).map(|o| format!("out/{u}/game.e{o}")).collect();
            let cmd = format!(
                "mkdir -p out/{u}; for o in $(seq 0 {}); do cat src/{u}.s > out/{u}/game.e$o; echo $o >> out/{u}/game.e$o; done; \
                 echo 'out/{u}/game.e0: src/{u}.s' > out/{u}/game.d",
                outputs - 1
            );
            let mut node = cook_node_disposition(
                shell(&cmd),
                &recipe,
                wd.clone(),
                outs.iter().map(String::as_str).collect(),
                Default::default(),
            );
            let meta = node.cache_meta.as_mut().unwrap();
            meta.inputs = vec![format!("src/{u}.s").into()];
            if matches!(second, Second::Fetched) {
                meta.discovered_inputs = Some(cook_contracts::DiscoveredInputs {
                    from: format!("out/{u}/game.d"),
                    format: "make".to_string(),
                });
            }
            dag.add_node(node, &[]).unwrap();
        }
        let (ran, _) = run_dag(dag, managers, &ctx);
        (wd, ran)
    };
    let (a, ran) = build("a", "idx-a");
    assert_eq!(ran.len(), units);
    let (wd, index) = match second {
        Second::Deleted => {
            std::fs::remove_dir_all(a.join("out")).unwrap();
            ("a", "idx-a")
        }
        _ => ("b", "idx-b"),
    };
    backend.delay_ms.store(40, std::sync::atomic::Ordering::SeqCst);
    backend.peak_in_flight.store(0, std::sync::atomic::Ordering::SeqCst);
    let (b, ran) = build(wd, index);
    assert!(ran.is_empty(), "nothing rebuilt: {ran:?}");
    let expected = |u: usize, o: usize| format!("unit {u}\n{o}\n");
    for u in 0..units {
        for o in 0..outputs {
            let got = std::fs::read_to_string(b.join(format!("out/{u}/game.e{o}"))).unwrap();
            assert_eq!(got, expected(u, o), "unit {u} output {o}");
        }
    }
    backend.peak_in_flight.load(std::sync::atomic::Ordering::SeqCst)
}

#[test]
fn a_walked_units_outputs_download_at_once() {
    let peak = peak_restoring(1, 4, Second::Walked);
    assert!(peak >= 2, "one unit's four outputs came down one after another (peak {peak})");
}

#[test]
fn a_fetched_units_outputs_download_at_once() {
    let peak = peak_restoring(1, 4, Second::Fetched);
    assert!(peak >= 2, "one unit's four outputs came down one after another (peak {peak})");
}

#[test]
fn a_deleted_units_outputs_restore_at_once() {
    let peak = peak_restoring(1, 4, Second::Deleted);
    assert!(peak >= 2, "one unit's four outputs came down one after another (peak {peak})");
}

#[test]
fn restoring_many_units_of_many_outputs_stays_within_the_request_bound() {
    let bound = cook_cache::cloud_backend::MAX_IN_FLIGHT;
    for second in [Second::Walked, Second::Fetched, Second::Deleted] {
        let peak = peak_restoring(8, 9, second);
        assert!((2..=bound).contains(&peak), "peak in flight {peak}; the bound is {bound}");
    }
}
