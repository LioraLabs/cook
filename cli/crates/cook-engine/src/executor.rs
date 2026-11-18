//! DAG execution loop.
//!
//! Executes all nodes in a `Dag<WorkNode>` respecting dependency order.
//! Pre-satisfied (cached) nodes are completed immediately. Real work nodes
//! are dispatched to the `cook_execute::WorkerPool`. Interactive nodes are
//! queued and run on the main thread after the pool drains.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use cook_cache::backend::DeterminantManifest;
use cook_cache::{
    artifact_key, cloud_key, needs_rebuild_cook, recipe_namespace, ArtifactMeta, CloudKeyInputs,
    RebuildResult, RestoreCtx, CACHE_VERSION,
};
use cook_cache::{CacheContext, ThreadSafeCacheManager};
use cook_contracts::cache::cas::artifact_kind;
use cook_contracts::{CommandFailure, WorkPayload};
use cook_dag::Dag;
use cook_execute::{WorkItem, WorkerPool};

use crate::run::flush_caches;
use crate::{EngineError, EngineEvent, NodeKind, RecipeKind, WorkNode};

// ---------------------------------------------------------------------------
// RecipeTracker
// ---------------------------------------------------------------------------
//
// Per-recipe accumulator driving unit-driven `RecipeStarted` / `RecipeCompleted`
// / `RecipeFailed` events. The executor seeds one tracker per recipe with at
// least one unit in the DAG (zero-unit meta-targets are handled by synthetic
// emission in `run.rs`). `ensure_recipe_started` fires `RecipeStarted` on the
// first unit's transition out of Waiting and stamps `start` then;
// `finish_recipe_node` fires `RecipeCompleted` / `RecipeFailed` on the last
// unit's completion using `start.elapsed()`. There is no wave-aligned firing.

struct RecipeTracker {
    /// Stamped by `ensure_recipe_started` when the first unit transitions
    /// out of Waiting. `RecipeCompleted.elapsed` is `start.elapsed()` at
    /// the last unit's completion.
    start: Instant,
    total_nodes: usize,
    completed_nodes: usize,
    cached_nodes: usize,
    skipped_nodes: usize,
    has_failure: bool,
    /// True once `RecipeStarted` has been emitted for this recipe.
    started: bool,
    /// CS-0051: marked true when any chore-window step is observed for
    /// this recipe so `RecipeCompleted` can carry `kind: RecipeKind::Chore`.
    is_chore: bool,
}

// ---------------------------------------------------------------------------
// emit helper
// ---------------------------------------------------------------------------

/// COOK-395: `process_ready` threads two `&mut Vec<TestResult>` through ten
/// call sites, and the two were the SAME TYPE — swapping them at any one
/// site compiled clean and silently filed cache-hit rows as blocked (or
/// vice versa). Distinct newtypes make the transposition uncompilable.
///
/// Rows synthesized for test cache hits (a hit IS a pass, §17.4 rule 2).
struct CachedTestResults(Vec<crate::TestResult>);

/// Rows for tests that never ran — cancelled downstream of a failure.
struct BlockedTestResults(Vec<crate::TestResult>);

fn emit(tx: &Option<mpsc::Sender<EngineEvent>>, event: EngineEvent) {
    if let Some(tx) = tx {
        let _ = tx.send(event);
    }
}

// ---------------------------------------------------------------------------
// node_kind_for_payload — classify a captured work payload for the renderer
// ---------------------------------------------------------------------------
//
// Today only test-step bodies get a non-default kind (`NodeKind::Test` →
// rendered as green "Tested"). All other shell/cook/lua payloads fall
// through to `Cooked`. The Lua stdlib (`cpp.lib`, `cpp.bin`,
// `cpp.compile_commands`) will widen this in a follow-up plan to emit
// Compile/Link/Generate/etc. for individual sub-units, at which point the
// classifier may need access to richer metadata than `WorkPayload` carries.

/// CS-0191: takes the NODE, not the payload. Test-ness is no longer something
/// a payload can say — a test runs a command or a Lua body like anything else —
/// so the classifier asks the unit whether it is reported as one.
fn node_kind_for_node(node: &WorkNode) -> NodeKind {
    if node.is_test() {
        return NodeKind::Test;
    }
    let Some(payload) = &node.payload else {
        return NodeKind::Cooked;
    };
    match payload {
        WorkPayload::Shell { .. }
        | WorkPayload::Interactive { .. }
        | WorkPayload::LuaChunk { .. } => NodeKind::Cooked,
        // CS-0049: `WorkPayload` is `#[non_exhaustive]`. Future variants
        // default to `Cooked` until they get a dedicated mapping.
        _ => NodeKind::Cooked,
    }
}

/// CS-0171: the recipe-local cache key to stamp on this node's progress
/// records, or `None` for a node with no cache metadata (a bare shell step, a
/// chore body). This is the identity `cook why` joins recorded observations on;
/// see `EngineEvent::NodeStarted::cache_key` for why neither the per-run unit
/// index nor the display name can serve.
fn node_cache_key(node: &WorkNode) -> Option<String> {
    node.cache_meta.as_ref().map(|m| m.cache_key.clone())
}

/// Expand a unit's captured output into the per-line events the progress stream
/// carries.
///
/// CS-0188 records output as byte chunks, one per stream per spawn, because
/// that is what the mechanism can honestly supply: two pipes buffered
/// separately do not interleave. The event stream is line-oriented, so the
/// split happens here — and so does the lossy UTF-8 decode, which belongs at
/// the render, where the loss is local and visible, rather than at the capture,
/// where it would be permanent.
/// A unit's captured output on one stream, as text.
///
/// CS-0191: the test reporter wants `stdout` and `stderr` separately, which
/// `TestOutput` used to carry as two pre-decoded strings alongside the same
/// bytes in `output_lines`. One representation now, decoded here at the render.
fn chunk_stream_text(
    chunks: &[cook_contracts::OutputChunk],
    want: cook_contracts::OutputStream,
) -> String {
    let mut out = String::new();
    for c in chunks.iter().filter(|c| c.stream() == want) {
        out.push_str(&c.lossy());
    }
    out
}

fn output_event_lines(
    chunks: &[cook_contracts::OutputChunk],
) -> impl Iterator<Item = (cook_contracts::OutputStream, String)> + '_ {
    chunks.iter().flat_map(|c| {
        let stream = c.stream();
        c.lossy()
            .lines()
            .map(|l| (stream, l.to_string()))
            .collect::<Vec<_>>()
    })
}

// ---------------------------------------------------------------------------
// is_chore_window_member — admit a node into the chore-window drain
// ---------------------------------------------------------------------------
//
// A chore body's imperative region may mix shell steps (interactive shell
// drain) and Lua-bundle steps (execute-phase Lua coalesced through
// `emit_chore_body_unit`). Both must share the single drain window so the
// CS-0051 "one drain per chore body" property holds when the body is
// shell-only, Lua-only, or any mix. The dispatch site in `process_ready`
// pushes both onto the interactive_queue when `is_chore = true`; the
// chore-window code below uses this helper to identify members during the
// pre-walk, head detection, and execution loop.
fn is_chore_window_member(payload: &Option<WorkPayload>) -> bool {
    matches!(
        payload,
        Some(WorkPayload::Interactive { is_chore: true, .. })
            | Some(WorkPayload::LuaChunk { is_chore: true, .. })
    )
}

// ---------------------------------------------------------------------------
// recipe_node_counts — count how many nodes belong to each recipe
// ---------------------------------------------------------------------------

fn recipe_node_counts(dag: &Dag<WorkNode>) -> BTreeMap<String, usize> {
    let mut counts = BTreeMap::new();
    for i in 0..dag.len() {
        let name = &dag.node(i).payload().recipe_name;
        *counts.entry(name.clone()).or_insert(0) += 1;
    }
    counts
}

// ---------------------------------------------------------------------------
// ensure_output_parent_dirs — CS-0050
//
// Before a `cook` step's shell text runs, the engine creates the parent
// directory of every declared output path so authors no longer need
// `mkdir -p` boilerplate in their recipes. The Standard pins this in
// §{exec.output-materialisation}; the gate is a non-empty
// `cache_meta.output_paths`, which is set only for cook steps (plate /
// test set `cache_meta = None`).
//
// Output paths are recorded relative to the unit's working directory and
// resolved against it the same way the cache fingerprint does. The call
// is idempotent (`create_dir_all` returns `Ok(())` if the directory
// already exists) and concurrency-safe under POSIX (multiple step groups
// sharing a parent dir all succeed). When the parent already exists as a
// non-directory the helper returns an error with a CS-0050-tagged
// diagnostic naming the output path and the offending parent.
// ---------------------------------------------------------------------------

fn ensure_output_parent_dirs(work_node: &WorkNode) -> Result<(), String> {
    let meta = match &work_node.cache_meta {
        Some(m) => m,
        None => return Ok(()),
    };
    if meta.output_paths.is_empty() {
        return Ok(());
    }
    for output_path in &meta.output_paths {
        let abs = work_node.working_dir.join(output_path);
        let parent = match abs.parent() {
            // No parent component — the path is a root or empty; nothing to
            // create. (`create_dir_all("")` is a no-op on POSIX but we
            // short-circuit explicitly so the diagnostic only ever names
            // real parent paths.)
            Some(p) if !p.as_os_str().is_empty() => p,
            _ => continue,
        };
        if parent.exists() && !parent.is_dir() {
            return Err(format!(
                "CS-0050: cannot create parent directory of declared output \
                 `{}`: a non-directory already exists at `{}`",
                output_path,
                parent.display()
            ));
        }
        if let Err(e) = std::fs::create_dir_all(parent) {
            return Err(format!(
                "CS-0050: failed to create parent directory `{}` of declared \
                 output `{}`: {}",
                parent.display(),
                output_path,
                e
            ));
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// normalize_glob_pattern — CS-0085 trailing-** normalisation
//
// The reference glob crate (`glob = "0.3"`) treats a trailing `**` segment
// as matching DIRECTORIES ONLY, not files. So `build/**` resolves to
// `{build/sub/}` (a subdirectory), and the CS-0064 directory-filter then
// drops it — net result is an empty set. The canonical user-facing pattern
// (`.next/**`, Turborepo/bash-globstar convention) would silently match
// nothing without this normalisation.
//
// Rule (§22.1.2): a pattern whose last path segment is exactly `**` is
// rewritten to append `/*`, producing `<prefix>/**/*`. The bare pattern
// `**` becomes `**/*`. Patterns whose `**` is not the final segment
// (`**/lib/*.so`) are left unchanged.
//
// Returns `Cow::Borrowed` when no rewrite is needed (common case) to avoid
// allocating for patterns like `*.c` or `src/**/*.c`.
// ---------------------------------------------------------------------------

// ---------------------------------------------------------------------------
// resolve_output_paths — CS-0085 §17.6 glob expansion
//
// Expands glob patterns in `declared` output paths against `working_dir`.
// Literal entries (no `*`, `?`, `[`) pass through unchanged. The returned
// Vec preserves first-occurrence order; a path that matches multiple glob
// entries or appears as both a literal and a glob match is included exactly
// once (§17.6 item 1 deduplication rule).
//
// Glob patterns are normalised via `normalize_glob_pattern` before
// resolution; see that function's documentation for the trailing-`**` rule.
// ---------------------------------------------------------------------------

pub(crate) fn resolve_output_paths(
    declared: &[String],
    working_dir: &std::path::Path,
) -> Vec<String> {
    resolve_output_paths_with_unmatched(declared, working_dir).paths
}

pub(crate) struct ResolvedOutputPaths {
    pub(crate) paths: Vec<String>,
    pub(crate) unmatched_patterns: Vec<String>,
}

pub(crate) fn resolve_output_paths_with_unmatched(
    declared: &[String],
    working_dir: &std::path::Path,
) -> ResolvedOutputPaths {
    let mut seen = std::collections::BTreeSet::new();
    let mut out = Vec::with_capacity(declared.len());
    let mut unmatched_patterns = Vec::new();
    for entry in declared {
        if cook_cache::is_terminal_output(entry) {
            let normalized = cook_cache::normalize_glob_pattern(entry);
            // Never through a directory link: what it reaches is not this
            // unit's to record, upload or sweep.
            let resolved_paths = cook_cache::resolve_output_glob(working_dir, normalized.as_ref());
            if resolved_paths.is_empty() && cook_cache::has_glob_meta(entry) {
                unmatched_patterns.push(entry.clone());
            }
            for resolved in resolved_paths {
                if seen.insert(resolved.clone()) {
                    out.push(resolved);
                }
            }
        } else if seen.insert(entry.clone()) {
            out.push(entry.clone());
        }
    }
    ResolvedOutputPaths {
        paths: out,
        unmatched_patterns,
    }
}

// ---------------------------------------------------------------------------
// run_interactive_on_main
// ---------------------------------------------------------------------------

fn run_interactive_on_main(
    cmd: &str,
    line: usize,
    working_dir: &std::path::Path,
    env_vars: &BTreeMap<String, String>,
    probe_store: &cook_probe::store::ProbeValueStore,
    recipe_name: &str,
) -> Result<(), String> {
    run_interactive_in_process_group(
        cmd,
        line,
        working_dir,
        env_vars,
        probe_store,
        recipe_name,
        None,
    )
}

fn run_interactive_in_process_group(
    cmd: &str,
    line: usize,
    working_dir: &std::path::Path,
    env_vars: &BTreeMap<String, String>,
    probe_store: &cook_probe::store::ProbeValueStore,
    recipe_name: &str,
    process_group: Option<&cook_shell::ProcessGroup>,
) -> Result<(), String> {
    // CS-0193: substitute `$<key:field>` probe references before the spawn,
    // through the same CS-0192 renderer the worker pool uses — a probe ref
    // means the same thing in a chore step as in a cook body, including the
    // composite-value diagnostics. The register-phase scan (unit_api) gave
    // the unit its probe edges, so the values are materialised by now.
    let cmd = &cook_probe::sigil::resolve_probe_sigils(&probe_store.for_recipe(recipe_name), cmd)?;
    // COOK-306: an executed command may write anywhere in the tree.
    cook_cache::statmemo::disarm();
    // `Inherited`, and only here: an interactive command owns the controlling
    // terminal, so its output must reach the user's tty as it happens rather
    // than arriving as a buffer afterwards. Nothing is captured, which is why
    // the failure this builds carries two empty streams — the bytes went to the
    // terminal and were never ours to hold. That was true before CS-0188 too;
    // what changes is that it now falls out of the stdio mode instead of being
    // hand-written as a pair of `from_bytes(&[])` calls that read like an
    // oversight.
    let spawn = cook_shell::Spawn {
        command: cmd,
        working_dir,
        stdio: cook_shell::Stdio::Inherited,
    };
    let outcome = cook_shell::run_with_group(&spawn, env_vars, process_group)
        .map_err(|e| e.message().to_string())?;

    match outcome.failure(line, cmd) {
        Some(failure) => Err(failure.to_wire()),
        None => Ok(()),
    }
}

fn progress_error(error: &str) -> String {
    CommandFailure::from_wire(error).map_or_else(
        || error.to_owned(),
        // CS-0215: `displayed_command`, not `command`. The progress line used
        // to print the raw field, so every failing block opened with
        // `compose`'s `set -e` while the final diagnostic one row below
        // showed the author's body — two renderers, one question, two answers,
        // exactly as with `located` before CS-0211.
        |failure| match failure.located() {
            // CS-0211: an unlocatable failure is reported without a
            // location, not with `line 0`.
            Some(line) => format!(
                "command at line {} exited with code {}: {}",
                line,
                failure.exit_code(),
                failure.displayed_command()
            ),
            None => format!(
                "command exited with code {}: {}",
                failure.exit_code(),
                failure.displayed_command()
            ),
        },
    )
}

/// Match a test identity string (`<recipe>:<name>`) against a list of
/// `--rerun PATTERN` globs. Returns `true` if any pattern matches; `false`
/// otherwise (including the empty-list case — no rerun patterns means no
/// force-rerun).
fn rerun_matches(test_id: &str, patterns: &[String]) -> bool {
    if patterns.is_empty() {
        return false;
    }
    patterns.iter().any(|pat| match globset::Glob::new(pat) {
            Ok(g) => g.compile_matcher().is_match(test_id),
            Err(_) => false,
    })
}

// ---------------------------------------------------------------------------
// execute_dag
// ---------------------------------------------------------------------------

/// Execute all nodes in `dag` respecting dependency order.
///
/// Pre-satisfied (cached) nodes are completed immediately without submitting
/// work. Real work nodes are dispatched to a thread pool of `num_workers`
/// workers. Interactive nodes are queued and run on the main thread after the
/// pool drains. If any node fails, all transitive dependents are cancelled.
///
/// Returns `Ok(test_results)` with all test results from this DAG if every node
/// completed successfully (or was pre-satisfied), or `Err(EngineError)` listing
/// each failed node.
///
/// A test unit is cached like every other unit (CS-0186): its verdict comes
/// from the step index, checked through the same `ResultOnly` arm and written
/// by the same publish path. Its inputs are DECLARED, like every other unit's,
/// and any pattern among them is expanded when the unit is ready — the point
/// where a consumed dependency's outputs are materialised on disk (§17.1.1.2).
/// A unit left with nothing to key on has no key and always runs (§17.4).
///
/// `probe_units_by_node` — maps dag node id → (`ProbeUnit` metadata (declared
/// inputs for fingerprinting), the declaring member's working directory,
/// whether the register pre-pass already resolved this key this
/// invocation). Only nodes whose `WorkPayload` is `WorkPayload::Probe` need
/// entries. When the map is empty or has no entry for a given probe node,
/// probe caching is skipped for that node (the probe always executes).
/// Populated by the call site in `run.rs` from `RecipeUnits.probes`
/// cross-referenced by key.
///
/// COOK-510: the directory is the probe's OWN declaring Cookfile's working
/// directory, not the consuming `WorkNode`'s. A `files` declaration's paths
/// are Cookfile-relative (§{cat.probes.inputs}), and hashing them against
/// whichever recipe happens to consume the probe silently reads past the
/// declaring member's tree for any cross-member consumer — every path joins
/// to nothing, every hash folds to the all-zero sentinel, and the value
/// freezes at `"<missing>"` forever. `run.rs` resolves this once, from the
/// same `working_dir_by_prefix` map the register pre-pass already keys off,
/// so both phases hash a `files` declaration against one base.
///
/// COOK-526: the bool is `run.rs`'s `resolved_probe_keys.contains(matched_key)`
/// — true when THIS invocation's register pre-pass already ran this probe's
/// `produce` before `execute_dag` ever started. When true and no synthesised
/// value applies, `cook_probe::eval::lookup` itself reads
/// `.cook/probes/<key>.json` via `cook_probe::store::read_value` instead of
/// this node dispatching a worker — the register phase already wrote that
/// file unconditionally, in `record`, regardless of `publish_enabled`.
/// Deliberately independent of the CAS (CS-0243 removed probe-value caching
/// entirely): single-flighting a probe within one invocation is the register
/// pre-pass / execute-phase channel above, not a cache tier.
///
/// `dep_outputs` — read-only terminal-outputs snapshot threaded into each
/// worker VM so execute-phase `cook.dep_output` / `dep_output_list` resolve
/// (§24.7).
///
/// `probe_values` — the run's probe-value store, owned by the caller (like
/// `published`) so it outlives this call: the pool is spawned with a clone, and
/// the caller reads the populated store back afterwards (`RunResult::probe_values`).
///
/// `published` — counter the caller owns and reads back once this returns.
/// Every CAS publish site below bumps it by one. It exists purely as a zero /
/// non-zero gate for the caller's end-of-run store-budget check: a run that
/// published no outputs skips walking the shared store entirely. Deliberately
/// coarse — it counts publish *operations*, not objects or bytes — because
/// nothing consumes the magnitude.
///
/// It counts what *this* function publishes. The register-phase probe
/// pre-pass runs before `execute_dag`, but CS-0243 removed probe-value
/// publishing entirely: the pre-pass's own write, `record`'s unconditional
/// `.cook/probes/<key>.json`, is a local record outside the shared store, not
/// a CAS object, so it no longer bypasses `publish_enabled` or this counter
/// the way it did before probe-value caching was removed (COOK-339). See
/// `RunResult::published_count`.
pub fn execute_dag(
    dag: Dag<WorkNode>,
    num_workers: usize,
    cache_managers: BTreeMap<String, Arc<ThreadSafeCacheManager>>,
    event_tx: Option<mpsc::Sender<EngineEvent>>,
    cache_ctx: Arc<CacheContext>,
    rerun_patterns: &[String],
    probe_units_by_node: &BTreeMap<usize, (cook_contracts::ProbeUnit, std::path::PathBuf, bool)>,
    dep_outputs: cook_execute::WorkerDepOutputs,
    published: &Published,
    probe_values: &cook_probe::store::ProbeValueStore,
) -> Result<Vec<crate::TestResult>, EngineError> {
    // Empty DAG — nothing to do.
    if dag.is_empty() {
        return Ok(Vec::new());
    }

    // COOK-400: the defensive cycle check that used to sit here is gone with
    // `Dag::validate`. Its own comment conceded the work-DAG builder cannot
    // introduce a cycle by construction, and `Dag::add_node` enforces exactly
    // that (it rejects any dep id >= the new node's), so the check could never
    // fire. `EngineError::CycleDetected` is still raised by `run.rs` for
    // recipe-level cycles, which are a real possibility on a different graph.

    // COOK-306: arm the per-run mtime memo. Registration (and every probe
    // capture it ran) is complete by now, so nothing has written to the tree
    // since the last stat; the first write from here on disarms it. See
    // `cook_cache::statmemo`.
    cook_cache::statmemo::arm();

    let total = dag.len();
    let (pool, rx) = WorkerPool::spawn_with_dep_outputs(num_workers, dep_outputs, probe_values.clone());

    // CS-0243: the canonical `.cook/probes/<key>.json` file is a RECORD of
    // what a past invocation observed, not a source for this one — a reached
    // probe always observes afresh, so serving a `cook.probes.get` for an
    // undemanded probe out of that file would be exactly the staleness this
    // law forbids (§22.5.8 requires the not-materialised error instead). The
    // per-run store is therefore seeded only by THIS run's own probe
    // completions and is never attached to the on-disk directory here; `cook
    // why` (why.rs) is the one reader that still attaches it, because it is
    // deliberately reading the forensic record rather than answering a probe.
    let mut cancelled = vec![false; total];
    let mut pending: usize = 0; // how many work results we're waiting for
    let mut failures: Vec<(usize, String, String)> = Vec::new();
    let mut test_results: Vec<crate::TestResult> = Vec::new();

    // Collects TestResult entries synthesized from test-cache hits in process_ready.
    let mut cached_test_results = CachedTestResults(Vec::new());
    // Collects Blocked TestResult rows synthesized by cancel_subtree when a
    // cook step fails and its downstream test nodes are cancelled. These are
    // included in TaskFailures.partial_test_results so run_for_test_inner can
    // return Ok with Blocked rows instead of propagating the error.
    let mut blocked_results = BlockedTestResults(Vec::new());

    // ----- Recipe tracking -----
    let mut recipe_trackers: BTreeMap<String, RecipeTracker> = BTreeMap::new();
    for (name, count) in recipe_node_counts(&dag) {
        recipe_trackers.insert(
            name,
            RecipeTracker {
                start: Instant::now(),
                total_nodes: count,
                completed_nodes: 0,
                cached_nodes: 0,
                skipped_nodes: 0,
                has_failure: false,
                started: false,
                is_chore: false,
            },
        );
    }

    // Helper: ensure a recipe is marked as started, emitting RecipeStarted if needed.
    fn ensure_recipe_started(
        trackers: &mut BTreeMap<String, RecipeTracker>,
        recipe_name: &str,
        event_tx: &Option<mpsc::Sender<EngineEvent>>,
    ) {
        if let Some(tracker) = trackers.get_mut(recipe_name) {
            if !tracker.started {
                tracker.started = true;
                tracker.start = Instant::now();
                emit(
                    event_tx,
                    EngineEvent::RecipeStarted {
                        name: recipe_name.to_string(),
                        total_nodes: tracker.total_nodes,
                    },
                );
            }
        }
    }

    // Helper: mark a recipe node as completed and emit recipe-level events if done.
    fn finish_recipe_node(
        trackers: &mut BTreeMap<String, RecipeTracker>,
        recipe_name: &str,
        is_cached: bool,
        is_failure: bool,
        event_tx: &Option<mpsc::Sender<EngineEvent>>,
    ) {
        finish_recipe_node_inner(
            trackers,
            recipe_name,
            is_cached,
            is_failure,
            false,
            event_tx,
        );
    }

    fn finish_recipe_node_inner(
        trackers: &mut BTreeMap<String, RecipeTracker>,
        recipe_name: &str,
        is_cached: bool,
        is_failure: bool,
        is_skipped: bool,
        event_tx: &Option<mpsc::Sender<EngineEvent>>,
    ) {
        if let Some(tracker) = trackers.get_mut(recipe_name) {
            tracker.completed_nodes += 1;
            if is_cached {
                tracker.cached_nodes += 1;
            }
            if is_skipped {
                tracker.skipped_nodes += 1;
            }
            if is_failure {
                tracker.has_failure = true;
            }

            if tracker.completed_nodes == tracker.total_nodes {
                let elapsed = tracker.start.elapsed();
                if tracker.has_failure {
                    emit(
                        event_tx,
                        EngineEvent::RecipeFailed {
                            name: recipe_name.to_string(),
                            elapsed,
                            completed_nodes: tracker.completed_nodes - 1,
                            total_nodes: tracker.total_nodes,
                        },
                    );
                } else if tracker.skipped_nodes > 0 {
                    emit(
                        event_tx,
                        EngineEvent::RecipeSkipped {
                            name: recipe_name.to_string(),
                            elapsed,
                            skipped_nodes: tracker.skipped_nodes,
                            completed_nodes: tracker.completed_nodes - tracker.skipped_nodes,
                            total_nodes: tracker.total_nodes,
                        },
                    );
                } else {
                    let kind = if tracker.is_chore {
                        RecipeKind::Chore
                    } else {
                        RecipeKind::Recipe
                    };
                    emit(
                        event_tx,
                        EngineEvent::RecipeCompleted {
                            name: recipe_name.to_string(),
                            elapsed,
                            cached_nodes: tracker.cached_nodes,
                            total_nodes: tracker.total_nodes,
                            kind,
                        },
                    );
                }
            }
        }
    }

    // ----- helper: cancel a node and all its transitive dependents -----
    //
    // `upstream_name` is the name of the failing node that triggered this
    // cancellation — used to populate TestBlocked.upstream for test-step nodes.
    //
    // `blocked_results` accumulates a TestResult { outcome: Blocked } for every
    // cancelled test node so that run_for_test_inner can report them even when
    // execute_dag returns Err(TaskFailures) due to cook-step failures.
    fn cancel_subtree(
        dag: &Dag<WorkNode>,
        node_id: usize,
        cancelled: &mut Vec<bool>,
        event_tx: &Option<mpsc::Sender<EngineEvent>>,
        trackers: &mut BTreeMap<String, RecipeTracker>,
        upstream_name: &str,
        blocked_results: &mut BlockedTestResults,
    ) {
        if cancelled[node_id] {
            return;
        }
        cancelled[node_id] = true;
        let node = dag.node(node_id);
        let work_node = node.payload();
        let node_name = work_node
            .payload
            .as_ref()
            .map(|p| p.display_name())
            .unwrap_or_else(|| work_node.recipe_name.clone());
        emit(
            event_tx,
            EngineEvent::NodeSkipped {
                recipe: work_node.recipe_name.clone(),
                node_name: node_name.clone(),
            },
        );
        // Emit TestBlocked and synthesize a Blocked TestResult for test-step nodes.
        if let Some(test_name) = &work_node.test_name {
            let line = work_node.payload.as_ref().map(|p| p.line()).unwrap_or(0);
            let iteration_item = &work_node.member;
            let id_str = match iteration_item {
                Some(item) if !item.is_empty() => {
                    format!("{}:{}[{}]", work_node.recipe_name, test_name, item)
                }
                _ => format!("{}:{}", work_node.recipe_name, test_name),
            };
            let test_id = crate::id::parse_test_id(&id_str);
            emit(
                event_tx,
                EngineEvent::TestBlocked {
                    id: test_id.clone(),
                    upstream: upstream_name.to_string(),
                    line: line as u32,
                },
            );
            let namespace = crate::id::id_namespace(&test_id);
            let recipe = crate::id::id_recipe(&test_id);
            blocked_results.0.push(crate::TestResult {
                id: test_id,
                namespace,
                recipe,
                name: test_name.clone(),
                iteration_item: iteration_item.clone(),
                outcome: crate::TestOutcome::Blocked,
                duration: std::time::Duration::ZERO,
                from_cache: false,
                stdout: String::new(),
                stderr: String::new(),
                fingerprint: None,
                blocked_by: Some(upstream_name.to_string()),
                should_fail: false,
                timed_out: false,
                line: line as u32,
                exit_code: None,
            });
        }
        finish_recipe_node_inner(
            trackers,
            &work_node.recipe_name,
            false,
            false,
            true,
            event_tx,
        );
        for &dep_id in dag.node(node_id).dependents() {
            cancel_subtree(
                dag,
                dep_id,
                cancelled,
                event_tx,
                trackers,
                &node_name,
                blocked_results,
            );
        }
    }

    /// Outcome of the per-node cache check (COOK-162).
    enum CacheDecision {
        /// Served from cache (local hit, drift-restore, cold fetch-by-key, or a
        /// verified warm-walk hit). Skip execution.
        /// `shared`: the store served it with its observation, so it holds the entry
        /// and the backfill need not ask.
        Hit { shared: bool },
        /// Not in cache; dispatch the unit normally. Carries the warm re-run
        /// attribution (COOK-276): which determinant changed since the unit's
        /// previous record, rendered as a one-line cause fragment — `None` for
        /// a genuinely cold unit (no history to diff against).
        Miss(Option<String>),
        /// `pinned` unit absent from both the local index and the shared store. MUST
        /// NOT be rebuilt — the caller raises a hard failure.
        PinnedColdMiss,
    }

    // ----- helper: check cache for a unit that declares no outputs -----
    //
    // The whole of CS-0186's serving path. It runs the same judge a producing
    // unit runs — `needs_rebuild_cook`, unmodified — with an empty output
    // list, which is what makes this a fold rather than a second
    // implementation: the output-count check is `0 == 0`, the output walk is
    // empty, and no restore is attempted, so what remains is exactly the
    // determinant comparison and the input walk. Those two are the question
    // for an observing unit and they were always the question for a producing
    // one.
    //
    // The backend IS consulted, for the observation replay CS-0189 added:
    // `fetch_by_key` refuses an empty output list at its own door, so an
    // observing unit cannot be served through the artifact path, and
    // `shared_observation` is the separate query that serves it from a
    // recorded observation instead.
    //
    // COOK-401: this comment used to say "No backend is consulted... withdrawn
    // as never-delivered, not quietly reimplemented here". That was written by
    // CS-0186 and was true then; CS-0189 added the block below sixty lines
    // down and did not update it. `cook why` had the same claim in its own
    // words and went silent about a tier that would serve the unit. The
    // question lives in `cook_cache::shared_observation` now, and both
    // sides ask it there.
    fn check_observing_node(
        work_node: &WorkNode,
        cache_managers: &BTreeMap<String, Arc<ThreadSafeCacheManager>>,
        cache_ctx: &CacheContext,
        probe_store: &cook_probe::store::ProbeValueStore,
    ) -> CacheDecision {
        let meta = match &work_node.cache_meta {
            Some(m) => m,
            // Unreachable: `ResultOnly` implies a declaration.
            None => return CacheDecision::Miss(None),
        };
        let cm = match cache_managers.get(&work_node.recipe_name) {
            Some(cm) => cm,
            None => return CacheDecision::Miss(None),
        };
        // Ready time: every predecessor has completed, so a declared input
        // naming a consumed output resolves to the files that output now holds
        // (§17.4 rule 1). The same call serves a producing unit; nothing here
        // asks what kind of step this came from.
        let current_inputs = cook_cache::resolve_declared_inputs(
            &meta.inputs,
            &meta.consumes,
            &work_node.working_dir,
        );
        // §17.4 rule 1, asked here for the second time — and this is the asking
        // that binds. Registration asked it of the DECLARED list; this asks it
        // of the RESOLVED one, and the two disagree in exactly one direction:
        // a declaration that is non-empty and resolves to nothing. A
        // `cook "dist/**"` whose command creates only a subdirectory leaves the
        // test after it holding one declared input, no resolved input, and
        // therefore a key over nothing at all — its first verdict replayed for
        // the life of the store.
        //
        // Not a rule about resolution failing: an empty expansion is a fact
        // about the tree, and the unit read nothing. What is refused is SERVING
        // a hit for a unit with nothing whose movement could invalidate it.
        //
        // The member arm is why the predicate is not just an input check. A
        // fan-out unit over `gather <probe>` may declare no file by design
        // and is keyed on its member, which reaches the key through `command_hash`.
        if !cook_contracts::cache::record::has_something_to_key_on(
            meta.output_paths.len(),
            current_inputs.len(),
            meta.member_keyed,
            !meta.seal_keys.is_empty(),
        ) {
            return CacheDecision::Miss(None);
        }
        let input_refs: Vec<&str> = current_inputs.iter().map(String::as_str).collect();
        let seal_contrib = crate::seal::seal_contribution(&meta.seal_keys, probe_store);
        // The env-moved probe wants the identity without its env suffix, the
        // same way a producing unit passes its first output path rather than
        // its whole key. Without it the dominant warm re-run — an env value
        // flipped — presents as a cold build with no attribution.
        let identity = meta.cache_key.split('@').next().unwrap_or(&meta.cache_key);
        let lookup = cm.lookup_step(&meta.recipe_name, &meta.cache_key, identity);
        let (result, updated) = needs_rebuild_cook(
            lookup.entry.as_ref(),
            &input_refs,
            &[],
            meta.command_hash,
            meta.env_contribution,
            seal_contrib,
            &work_node.working_dir,
            // No RestoreCtx: nothing to restore, and passing one would send a
            // unit with no artifacts to the backend on every check.
            None,
            meta.discovered_inputs.as_ref(),
            meta.record,
        );
        if matches!(result, RebuildResult::Skip) {
            // Refreshed mtimes for inputs whose content was re-verified, the
            // same bookkeeping a producing hit does.
            if let Some(updated_entry) = updated {
                cm.update_step(&meta.recipe_name, &meta.cache_key, updated_entry);
            }
            return CacheDecision::Hit { shared: false };
        }
        let cause = match &result {
            RebuildResult::Rebuild(reason) => reason
                .cause_summary()
                .or_else(|| lookup.env_moved_key.then(|| "env changed".to_string())),
            RebuildResult::Skip => None,
        };
        if meta.sharing.is_local() {
            return CacheDecision::Miss(cause);
        }
        let mut input_hashes =
            match cook_cache::hash_input_paths(&input_refs, &work_node.working_dir) {
                Some(hashes) => hashes,
                None => return CacheDecision::Miss(cause),
            };
        input_hashes.sort();
        let declared_key = meta_cloud_key(meta, seal_contrib, &input_hashes);
        // CS-0204: an observing unit's body can load a module too, and
        // `publish_completion` stores its observation under the module-folded
        // key. So the same candidate reconstruction `fetch_by_key` does has to
        // happen here, or a module-loading `test` body would publish to a key
        // this side never asks for and lose shared reuse permanently — on a
        // cold machine the local check always misses, so this is the only
        // branch ever consulted.
        let candidates: Vec<Vec<String>> =
            if work_node.payload.as_ref().is_some_and(WorkPayload::evaluates_lua) {
                cook_cache::path_set_candidates(cook_cache::read_module_input_sets(
                    cache_ctx.backend.as_ref(),
                    &declared_key,
                ))
            } else {
                vec![Vec::new()]
            };
        // COOK-401: the "would the shared tier serve this?" half is
        // `shared_observation`, shared with `cook why`. What stays here is
        // what only the executor does: record the step entry so the next local
        // run hits without a round trip, and report the hit.
        for module_set in candidates {
            let key = if module_set.is_empty() {
                declared_key
            } else {
                let refs: Vec<&str> = module_set.iter().map(String::as_str).collect();
                // A listed module absent locally means this candidate cannot
                // describe this tree; try the next.
                let Some(mut module_hashes) =
                    cook_cache::hash_input_paths(&refs, &work_node.working_dir)
                else {
                    continue;
                };
                let mut full = input_hashes.clone();
                full.append(&mut module_hashes);
                full.sort();
                meta_cloud_key(meta, seal_contrib, &full)
            };
            let Some(observation) =
                cook_cache::shared_observation(cache_ctx.backend.as_ref(), &key)
            else {
                continue;
            };
            let record_of = |path: &str| {
                cook_cache::record_file(path, &work_node.working_dir)
            };
            let inputs: Option<Vec<_>> =
                current_inputs.iter().map(|p| record_of(p)).collect();
            // CS-0204: record the module set whose content composed the key
            // that hit, so the next local check judges it as module source and
            // the entry is what a fresh execution would have written.
            let modules: Option<Vec<_>> =
                module_set.iter().map(|p| record_of(p)).collect();
            if let (Some(inputs), Some(module_inputs)) = (inputs, modules) {
                cm.update_step(
                    &meta.recipe_name,
                    &meta.cache_key,
                    cook_cache::StepEntry {
                        inputs,
                        outputs: Vec::new(),
                        command_hash: meta.command_hash,
                        env_contribution: meta.env_contribution,
                        seal_contribution: seal_contrib,
                        module_inputs,
                        observed: Some(observation),
                    },
                );
                return CacheDecision::Hit { shared: true };
            }
        }
        if meta.sharing.is_pinned() {
            CacheDecision::PinnedColdMiss
        } else {
        CacheDecision::Miss(cause)
    }
    }

    /// The local index's answer for a unit: the one lookup the cache check, the
    /// cold-probe prefilter and the warm walk all ask the same way.
    fn local_step(cm: &ThreadSafeCacheManager, meta: &cook_contracts::CacheMeta) -> cook_cache::manager::StepLookup {
        let identity = cook_contracts::cache::local_key::producing_identity(&meta.output_paths)
            .unwrap_or_default();
        cm.lookup_step(&meta.recipe_name, &meta.cache_key, &identity)
    }

    /// The StepEntry a fresh execution would have written, for a unit whose
    /// outputs were just restored from the shared store, hashed from the bytes
    /// on disk. The entry is complete (declared and discovered inputs, the
    /// RESTORED output list), so the next unchanged run is a plain local skip
    /// instead of a perpetual refetch. Complete-or-nothing: a path that cannot
    /// be recorded yields `None` rather than a partial list whose artifact
    /// indices would misalign. Records the RESOLVED declaration, the same list
    /// the unit was judged against.
    fn restored_step_entry(
        work_node: &WorkNode,
        resolved_inputs: &[String],
        discovered_paths: &[String],
        module_paths: &[String],
        restored_outputs: &[String],
        observed: Option<cook_contracts::cache::observation::Observation>,
        seal_contribution: u64,
    ) -> Option<cook_cache::StepEntry> {
        let meta = work_node.cache_meta.as_ref()?;
        let file_record = |p: &str| cook_cache::record_file(p, &work_node.working_dir);
        // A cold fetch restores the outputs; recording the entry gives the
        // prior-output snapshot (§17.7) something to sweep orphans from after
        // a fresh clone or a lost `.cook`. Restored outputs can include
        // empty-dir records; record those with the same hash-0 convention
        // publish uses.
        let output_record = |p: &str| {
            let abs = work_node.working_dir.join(p);
            if abs.is_dir() {
                Some(cook_cache::FileRecord {
                    identity: None,
                    path: p.into(),
                    mtime: cook_cache::stat_mtime(&abs).unwrap_or(0),
                    hash: 0,
                })
            } else {
                file_record(p)
            }
        };
        // The RESOLVED declaration (§17.1.1.2), the list the unit was judged
        // against: a pattern entry names no file, so recording the declared
        // strings would fail the whole record.
        let inputs: Vec<_> = resolved_inputs
            .iter()
            .chain(discovered_paths)
            .map(|p| file_record(p))
            .collect::<Option<_>>()?;
        // CS-0204: the module set whose content composed the key that hit, kept
        // in its own field so the next local check judges it as module source.
        let module_inputs = module_paths.iter().map(|p| file_record(p)).collect::<Option<_>>()?;
        let outputs = restored_outputs.iter().map(|p| output_record(p)).collect::<Option<_>>()?;
        Some(cook_cache::StepEntry {
            inputs,
            outputs,
            command_hash: meta.command_hash,
            env_contribution: meta.env_contribution,
            seal_contribution,
            module_inputs,
            observed,
        })
    }

    // ----- helper: check cache for a work node -----
    // Returns true if the node can be skipped (cache hit). When `cache_ctx`
    // exposes a backend, a hit-but-drifted entry is restored from the
    // artifact store rather than rebuilt (2026-05-02 addendum spec §5.2).
    //
    // COOK-162 §3/§17 sharing: the disposition (`local`/`pinned`) on the unit's
    // CacheMeta selects which stores are consulted —
    //   - unannotated: local StepEntry, drift-restore from backend, AND a cold
    //     fetch-by-key from the backend; a cold final miss falls through to
    //     rebuild.
    //   - `local`: local StepEntry ONLY. The backend is never consulted (not for
    //     drift restore, not for cold fetch). A cold miss falls through to
    //     rebuild.
    //   - `pinned`: fetch-only. Served from the local index OR a backend
    //     fetch-by-key. A cold miss in BOTH stores is a hard error — the unit
    //     MUST NOT be rebuilt; the caller raises a failure.
    fn check_node_cache(
        work_node: &WorkNode,
        cache_managers: &BTreeMap<String, Arc<ThreadSafeCacheManager>>,
        cache_ctx: &CacheContext,
        probe_store: &cook_probe::store::ProbeValueStore,
        gate: &RequestGate,
    ) -> CacheDecision {
        let probe_store = &probe_store.for_recipe(&work_node.recipe_name);
        use cook_contracts::cache::record::{cacheability, Cacheability};
        match cacheability(work_node.cache_meta.as_ref()) {
            // A chore body or interactive unit is never cached (§7.4); there
            // is no key to look up and never will be.
            Cacheability::Uncacheable => return CacheDecision::Miss(None),
            // A unit declaring no outputs is cacheable: its hit replays a
            // verdict rather than restoring bytes (§17.1.1.1). CS-0186 folded
            // the separate result store in here, at this arm and nowhere else.
            Cacheability::ResultOnly => {
                return check_observing_node(work_node, cache_managers, cache_ctx, probe_store);
            }
            Cacheability::Artifacts => {}
        }
        let meta = match &work_node.cache_meta {
            Some(m) => m,
            // Unreachable: `Artifacts` implies a declaration.
            None => return CacheDecision::Miss(None),
        };
        let cm = match cache_managers.get(&work_node.recipe_name) {
            Some(cm) => cm,
            None => return CacheDecision::Miss(None),
        };
        // COOK-306: copy the one keyed entry, never the whole recipe index.
        // At DuckDB scale (1,687 nodes behind a single 648k-record index) the
        // difference is 95% of the process's allocation traffic.
        //
        // `env_moved_key` is computed inside the same lookup: the local step
        // key embeds the env contribution (`<first-output>@<env:x>`), so an
        // env change moves the key and the keyed lookup comes up empty —
        // which would present the dominant "env value flipped" warm re-run as
        // an unattributable cold build. A sibling entry under the same output
        // identity is proof of history: attribute the miss to env (COOK-276).
        let lookup = local_step(cm, meta);
        let entry = lookup.entry.as_ref();
        let env_moved_key = lookup.env_moved_key;
        // CS-0085 §17.6: when any declared output is a glob pattern AND a prior
        // StepEntry exists, derive current_outputs from the recorded concrete
        // paths rather than the raw pattern strings.  Pattern strings don't
        // exist on disk, so passing them directly to needs_rebuild_cook would
        // trigger OutputMissing and force an unnecessary rebuild on every run.
        let any_glob = meta.output_paths.iter().any(|s| cook_cache::is_terminal_output(s));
        let current_outputs_storage: Vec<String> = if any_glob && entry.is_some() {
            entry
                .unwrap()
                .outputs
                .iter()
                .map(|f| f.path.to_string())
                .collect()
        } else {
            meta.output_paths.clone()
        };
        // The same resolution an observing unit gets. A producing unit's
        // inputs are literal paths today, so this returns them unchanged; it is
        // called anyway because "how a unit's inputs are computed" must have
        // exactly one answer (CS-0186).
        let resolved_inputs = cook_cache::resolve_declared_inputs(
            &meta.inputs,
            &meta.consumes,
            &work_node.working_dir,
        );
        let input_refs: Vec<&str> = resolved_inputs.iter().map(|s| s.as_str()).collect();
        let current_outputs: Vec<&str> = current_outputs_storage.iter().map(|s| s.as_str()).collect();
        with_restore_ctx(meta, cache_ctx, Some(gate), |restore_ctx, _| {
            // COOK-161: fold the effective seal set's probe values (materialised
            // by now — the unit depends on its sealed probes) into the key.
            let seal_contrib = crate::seal::seal_contribution(&meta.seal_keys, probe_store);
            // COOK-162 §3: a `local` unit MUST NOT consult the shared backend at all
            // — not even on drift restore. Withholding the RestoreCtx confines it to
            // the local StepEntry index.
            let restore_arg = if meta.sharing.is_local() { None } else { Some(restore_ctx) };
            let (result, updated) = needs_rebuild_cook(
                entry,
                &input_refs,
                &current_outputs,
                meta.command_hash,
                meta.env_contribution,
                seal_contrib,
                &work_node.working_dir,
                restore_arg,
                meta.discovered_inputs.as_ref(),
                meta.record,
            );
            if matches!(result, RebuildResult::Skip) {
                // CS-0119: on a cache hit, reconcile directory outputs to exactly
                // the recorded set so a hit is byte-identical to a fresh build
                // (strays dropped into the dir between runs are swept out).
                if let Some(ref e) = updated {
                    let kept: std::collections::BTreeSet<String> =
                        e.outputs.iter().map(|r| r.path.to_string()).collect();
                    for entry in &meta.output_paths {
                        if let Some(root) = entry.strip_suffix('/') {
                            cook_cache::reconcile_dir_output(&work_node.working_dir, root, &kept);
                        }
                    }
                }
                if let Some(updated_entry) = updated {
                    cm.update_step(&meta.recipe_name, &meta.cache_key, updated_entry);
                }
                return CacheDecision::Hit { shared: false };
            }
            // RebuildResult::Rebuild — a local miss (includes a cold entry == None).
            // COOK-276: name the changed determinant. NoCacheEntry normally means
            // cold (no attribution), unless the env-in-key probe above found the
            // unit's history parked under a different env suffix.
            let cause = match &result {
                RebuildResult::Rebuild(reason) => reason
                    .cause_summary()
                    .or_else(|| env_moved_key.then(|| "env changed".to_string())),
                RebuildResult::Skip => None,
            };
            // COOK-162 §3: `local` units never reach the backend, so a local miss is
            // a plain Miss → rebuild.
            if meta.sharing.is_local() {
                return CacheDecision::Miss(cause);
            }
            // Shared unit: attempt a cold fetch-by-key from the backend by
            // recomputing the one key from the declared inputs. A declared input
            // that is missing on disk means the unit cannot be a clean hit; treat it
            // as a backend miss.
            let input_hashes = match cook_cache::hash_input_paths(&input_refs, &work_node.working_dir) {
                Some(h) => h,
                None => {
                    return if meta.sharing.is_pinned() {
                        CacheDecision::PinnedColdMiss
                    } else {
                        CacheDecision::Miss(cause)
                    };
                }
            };
            if let Some(outcome) = cook_cache::fetch_by_key(
                restore_ctx,
                meta.command_hash,
                meta.env_contribution,
                seal_contrib,
                &input_hashes,
                &current_outputs,
                &work_node.working_dir,
                meta.discovered_inputs.as_ref(),
                work_node.payload.as_ref().is_some_and(WorkPayload::evaluates_lua),
            ) {
                // Without a manifest observation the store may lack the observation
                // artifact, so the backfill still asks.
                let shared = outcome.observation.is_some();
                let restored: std::collections::BTreeSet<&str> =
                    outcome.restored_outputs.iter().map(|s| s.as_str()).collect();
                // COOK-278: a fetch hit must be byte-identical to a fresh build.
                // On a warm revert the PREVIOUS build's concrete outputs are still
                // on disk (content-dependent filenames — stale Next.js chunks);
                // sweep every previously-recorded output the restore didn't
                // rewrite, then reconcile `dir/` subtrees to exactly the restored
                // set (CS-0119 parity with the plain-hit path).
                if let Some(prior) = entry {
                    cook_cache::remove_stale_outputs(
                        &work_node.working_dir,
                        prior.outputs.iter().map(|rec| &*rec.path),
                        &restored,
                    );
                }
                let kept: std::collections::BTreeSet<String> =
                    outcome.restored_outputs.iter().cloned().collect();
                for out in &meta.output_paths {
                    if let Some(root) = out.strip_suffix('/') {
                        cook_cache::reconcile_dir_output(&work_node.working_dir, root, &kept);
                    }
                }
                if let Some(entry) = restored_step_entry(
                    work_node,
                    &resolved_inputs,
                    &outcome.discovered_paths,
                    &outcome.module_paths,
                    &outcome.restored_outputs,
                    outcome.observation,
                    seal_contrib,
                ) {
                    cm.update_step(&meta.recipe_name, &meta.cache_key, entry);
                }
                CacheDecision::Hit { shared }
            } else if meta.sharing.is_pinned() {
                // Fetch-only unit absent from BOTH the local index and the shared
                // store: a hard error. The caller MUST NOT dispatch it.
                CacheDecision::PinnedColdMiss
            } else {
                CacheDecision::Miss(cause)
            }
        })
    }

    // ----- helper: the dispatch tail — NodeStarted, parent-dir guard, submit -----
    // The shared tail of the test and generic dispatch arms (COOK-395): 61 of
    // ~82 lines were byte-identical twins, so a change to dispatch bookkeeping
    // was N=2. The two arms' genuine divergences dissolve here rather than
    // being flagged: TestStarted is emitted exactly when the node carries a
    // test name (a generic-arm node never does — the `_ if is_test()` guard
    // claimed it), and the CS-0119 directory pre-clean is a no-op for a test
    // node (no directory outputs in its cache_meta).
    //
    // Returns how many work items were submitted (1, or 0 on the parent-dir
    // failure path, which does its own bookkeeping and subtree cancel).
    #[allow(clippy::too_many_arguments)]
    fn dispatch_to_pool(
        dag: &Dag<WorkNode>,
        id: usize,
        work_node: &WorkNode,
        payload: &WorkPayload,
        miss_cause: Option<String>,
        pool: &WorkerPool,
        cancelled: &mut Vec<bool>,
        finished: &mut usize,
        event_tx: &Option<mpsc::Sender<EngineEvent>>,
        trackers: &mut BTreeMap<String, RecipeTracker>,
        cache_ctx: &CacheContext,
        failures: &mut Vec<(usize, String, String)>,
        blocked_results: &mut BlockedTestResults,
    ) -> usize {
        ensure_recipe_started(trackers, &work_node.recipe_name, event_tx);
        emit(
            event_tx,
            EngineEvent::NodeStarted {
                recipe: work_node.recipe_name.clone(),
                unit: id,
                node_name: work_node.display_name(),
                artifact: work_node.cache_meta.as_ref()
                    .and_then(|m| m.output_paths.first().map(std::path::PathBuf::from)),
                fallback_label: work_node.display_name(),
                kind: node_kind_for_node(work_node),
                cause: miss_cause,
                cache_key: node_cache_key(work_node),
            },
        );
        // Emit TestStarted for a test-named node so reporters can track
        // in-flight tests.
        if let Some(test_name) = &work_node.test_name {
            let line = work_node.payload.as_ref().map(|p| p.line()).unwrap_or(0);
            let iteration_item = &work_node.member;
            let test_id_str = match iteration_item {
                Some(item) if !item.is_empty() => {
                    format!("{}:{}[{}]", work_node.recipe_name, test_name, item)
                }
                _ => format!("{}:{}", work_node.recipe_name, test_name),
            };
            emit(
                event_tx,
                EngineEvent::TestStarted {
                    id: crate::id::parse_test_id(&test_id_str),
                    recipe: work_node.recipe_name.clone(),
                    name: test_name.clone(),
                    line: line as u32,
                    iteration_item: iteration_item.clone(),
                },
            );
        }

        // CS-0050: ensure parent directories of declared cook-step outputs
        // exist before the shell text runs. No-op for non-cook units
        // (cache_meta == None) and for outputs whose parent already exists.
        // A non-directory at the parent path is reported as a node failure
        // rather than a panic; the surrounding bookkeeping mirrors a
        // worker-pool failure.
        if let Err(err_msg) = ensure_output_parent_dirs(work_node) {
            emit(
                event_tx,
                EngineEvent::NodeFailed {
                    recipe: work_node.recipe_name.clone(),
                    unit: id,
                    node_name: work_node.display_name(),
                    elapsed: Duration::ZERO,
                    error: err_msg.clone(),
                },
            );
            failures.push((id, work_node.recipe_name.clone(), err_msg));
            finish_recipe_node(trackers, &work_node.recipe_name, false, true, event_tx);
            *finished += 1;
            let dependents: Vec<usize> = dag.node(id).dependents().to_vec();
            for dep_id in dependents {
                cancel_subtree(
                    dag,
                    dep_id,
                    cancelled,
                    event_tx,
                    trackers,
                    &payload.display_name(),
                    blocked_results,
                );
            }
            return 0;
        }

        // CS-0119: build-owned pre-clean — before the command runs, empty any
        // declared directory outputs so the post-execution
        // resolve_output_paths sees only what THIS invocation produced.
        // Without this, files from a previous build that the new command no
        // longer writes would survive as orphans.
        if let Some(meta) = &work_node.cache_meta {
            for entry in &meta.output_paths {
                if let Some(root) = entry.strip_suffix('/') {
                    let dir = work_node.working_dir.join(root);
                    if dir.is_dir() {
                        let empty: std::collections::BTreeSet<String> =
                            std::collections::BTreeSet::new();
                        cook_cache::reconcile_dir_output(&work_node.working_dir, root, &empty);
                    }
                }
            }
        }

        let env_vars_hashmap: std::collections::HashMap<String, String> =
            work_node.env_vars.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
        pool.submit(WorkItem {
            id,
            payload: payload.clone(),
            recipe_name: work_node.recipe_name.clone(),
            working_dir: work_node.working_dir.clone(),
            env_vars: env_vars_hashmap,
            process_env_vars: work_node
                .process_env_vars
                .iter()
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect(),
            // CS-0045: project_root drives the worker's sandbox policy.
            // CacheContext is the canonical source — it survives the
            // cross-Cookfile-import case where work_node.working_dir is an
            // imported subdir but the project root stays at the workspace
            // root.
            project_root: cache_ctx.project_root.clone(),
        });
        1
    }


    /// The cache keys one `batch_query` reported absent, answered `None` without
    /// a request; everything else is forwarded.
    struct KnownAbsent {
        inner: Arc<dyn cook_cache::CacheBackend>,
        artifacts: std::collections::BTreeSet<cook_cache::CloudKey>,
        manifests: std::collections::BTreeSet<cook_cache::CloudKey>,
    }

    impl cook_cache::CacheBackend for KnownAbsent {
        fn batch_query(&self, keys: &[cook_cache::CloudKey]) -> cook_cache::BackendResult<std::collections::BTreeSet<cook_cache::CloudKey>> {
            self.inner.batch_query(keys)
        }
        fn get(&self, key: &cook_cache::CloudKey) -> cook_cache::BackendResult<Option<Box<dyn std::io::Read + Send>>> {
            if self.artifacts.contains(key) { return Ok(None); }
            self.inner.get(key)
        }
        fn get_with_meta(
            &self,
            key: &cook_cache::CloudKey,
        ) -> cook_cache::BackendResult<Option<(Box<dyn std::io::Read + Send>, ArtifactMeta)>> {
            if self.artifacts.contains(key) { return Ok(None); }
            self.inner.get_with_meta(key)
        }
        fn put(
            &self,
            key: &cook_cache::CloudKey,
            reader: &mut dyn std::io::Read,
            meta: &mut ArtifactMeta,
        ) -> cook_cache::BackendResult<()> {
            self.inner.put(key, reader, meta)
        }
        fn delete(&self, key: &cook_cache::CloudKey) -> cook_cache::BackendResult<()> {
            self.inner.delete(key)
        }
        fn health(&self) -> cook_cache::BackendResult<()> {
            self.inner.health()
        }
        fn put_manifest(&self, key: &cook_cache::CloudKey, manifest: &DeterminantManifest) -> cook_cache::BackendResult<()> {
            self.inner.put_manifest(key, manifest)
        }
        fn get_manifest(&self, key: &cook_cache::CloudKey) -> cook_cache::BackendResult<Option<DeterminantManifest>> {
            if self.manifests.contains(key) { return Ok(None); }
            self.inner.get_manifest(key)
        }
    }

    /// One `batch_query` over the artifact keys of every eligible unit whose
    /// cold fetch is a plain fixed-output lookup ([`cook_cache::cold_probe`]
    /// decides which and which keys), so a miss costs one request for the
    /// whole level instead of a manifest and an artifact probe each. `None`
    /// (use `cache_ctx` as is) when fewer than two units qualify or the query
    /// fails; a unit the probe does not recognise is simply absent from it and
    /// takes the ordinary path. A manifest is skipped when artifact 0 is
    /// absent: see `cold_probe` for why that is exact.
    fn known_absent_context(
        dag: &Dag<WorkNode>,
        eligible: &[usize],
        cache_managers: &BTreeMap<String, Arc<ThreadSafeCacheManager>>,
        cache_ctx: &CacheContext,
        probe_store: &cook_probe::store::ProbeValueStore,
    ) -> Option<CacheContext> {
        let mut units: Vec<cook_cache::ColdProbe> = Vec::new();
        for &id in eligible {
            let wn = dag.node(id).payload();
            let (Some(meta), Some(cm)) = (wn.cache_meta.as_ref(), cache_managers.get(&wn.recipe_name)) else {
                continue;
            };
            if meta.sharing.is_local()
                || cook_contracts::cache::record::cacheability(Some(meta)) != cook_contracts::cache::record::Cacheability::Artifacts
            {
                continue;
            }
            // A unit with a local entry is likely a local hit: its inputs are
            // not hashed here.
            if local_step(cm, meta).entry.is_some() {
                continue;
            }
            // shortcut: a locally-cold unit's inputs are hashed here and again
            // in `check_node_cache` (a walkable unit the walk does not serve,
            // a third time in the walk); upgrade by carrying the hashes to the
            // check if hashing shows in profiles.
            let Some(inputs) = unit_inputs(wn, meta, probe_store, |_| None) else { continue };
            let probe = with_restore_ctx(meta, cache_ctx, None, |ctx, declared| {
                cook_cache::cold_probe(
                    ctx,
                    meta.command_hash,
                    meta.env_contribution,
                    inputs.seal,
                    &inputs.hashes,
                    declared,
                    meta.discovered_inputs.as_ref(),
                    wn.payload.as_ref().is_some_and(WorkPayload::evaluates_lua),
                )
            });
            units.extend(probe);
        }
        if units.len() < 2 {
            return None;
        }
        let asked: Vec<[u8; 32]> = units.iter().flat_map(|u| u.artifact_keys.iter().copied()).collect();
        let present = match cache_ctx.backend.batch_query(&asked) {
            Ok(found) => found,
            Err(e) => {
                tracing::warn!("shared cache presence query failed, checking units one by one: {e}");
                return None;
            }
        };
        let artifacts: std::collections::BTreeSet<_> = asked.iter().filter(|k| !present.contains(*k)).copied().collect();
        let manifests = units
            .iter()
            .filter(|u| artifacts.contains(&u.artifact_keys[0]))
            .map(|u| u.cloud_key)
            .collect();
        Some(with_known_absent(cache_ctx, artifacts, manifests))
    }

    /// `cache_ctx` with these keys answered absent without a request.
    fn with_known_absent(
        cache_ctx: &CacheContext,
        artifacts: std::collections::BTreeSet<cook_cache::CloudKey>,
        manifests: std::collections::BTreeSet<cook_cache::CloudKey>,
    ) -> CacheContext {
        CacheContext {
            backend: Arc::new(KnownAbsent { inner: cache_ctx.backend.clone(), artifacts, manifests }),
            ..cache_ctx.clone()
        }
    }

    /// What a lookup of a unit by its shared key starts from: the resolved
    /// declared inputs, their sorted content hashes and the seal contribution.
    struct UnitInputs {
        resolved: Vec<String>,
        hashes: Vec<u64>,
        seal: u64,
    }

    /// The unit's [`UnitInputs`]; `predicted` may supply a path's hash (an
    /// upstream output not on disk yet). `None` when a declared input is
    /// missing on disk and unpredicted.
    fn unit_inputs(
        wn: &WorkNode,
        meta: &cook_contracts::CacheMeta,
        probe_store: &cook_probe::store::ProbeValueStore,
        predicted: impl Fn(&str) -> Option<u64>,
    ) -> Option<UnitInputs> {
        let resolved = cook_cache::resolve_declared_inputs(&meta.inputs, &meta.consumes, &wn.working_dir);
        let refs: Vec<&str> = resolved.iter().map(String::as_str).collect();
        let hashes = cook_cache::hash_input_paths_with(&refs, &wn.working_dir, predicted)?;
        let seal = crate::seal::seal_contribution(&meta.seal_keys, &probe_store.for_recipe(&wn.recipe_name));
        Some(UnitInputs { resolved, hashes, seal })
    }

    /// Whether `process_ready` sends this node to the generic cache check
    /// (the `Some(payload)` arm) rather than an arm of its own. `decide_ready`
    /// decides exactly these nodes; the drift tripwire at the end of
    /// `execute_dag` catches this and that match disagreeing.
    fn reaches_generic_cache_check(work_node: &WorkNode) -> bool {
        !work_node.is_test()
            && !matches!(
                work_node.payload,
                None | Some(WorkPayload::Interactive { .. })
                    | Some(WorkPayload::LuaChunk { is_chore: true, .. })
                    | Some(WorkPayload::Probe { .. })
            )
    }

    /// The nodes of `ids` that `process_ready` would send to the generic cache
    /// check: [`reaches_generic_cache_check`], minus cancelled nodes.
    fn decidable(dag: &Dag<WorkNode>, ids: &[usize], cancelled: &[bool]) -> Vec<usize> {
        ids.iter()
            .copied()
            .filter(|&id| !cancelled[id] && reaches_generic_cache_check(dag.node(id).payload()))
            .collect()
    }

    /// Runs `f` over `items` on up to `MAX_IN_FLIGHT` scoped threads, each
    /// holding one request-gate permit per item (lookups, the warm walk's
    /// manifest reads and its restore burst share the publish's request bound
    /// and its idle connections). Results are in item order.
    fn par_gated<T: Sync, R: Send>(items: &[T], published: &Published, f: impl Fn(&T) -> R + Sync) -> Vec<R> {
        let next = std::sync::atomic::AtomicUsize::new(0);
        let out = std::sync::Mutex::new((0..items.len()).map(|_| None).collect::<Vec<Option<R>>>());
        std::thread::scope(|s| {
            for _ in 0..cook_cache::cloud_backend::MAX_IN_FLIGHT.min(items.len()) {
                s.spawn(|| loop {
                    let i = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    let Some(item) = items.get(i) else { break };
                    let _permit = published.gate.enter();
                    let r = f(item);
                    out.lock().unwrap()[i] = Some(r);
                });
            }
        });
        out.into_inner().unwrap().into_iter().flatten().collect()
    }

    /// Decide the cache check of every eligible node in `ids` concurrently,
    /// except those already in `decided`. Eligible is [`decidable`]; the rest
    /// is decided serially by `process_ready` as before. The warm walk runs
    /// first over the batch (and whatever it admits downstream); one
    /// known-absent context for the batch serves the walk's first level and
    /// the ordinary decision of the rest, which also skips the manifests the
    /// walk found absent.
    #[allow(clippy::too_many_arguments)]
    fn decide_ready(
        dag: &Dag<WorkNode>,
        ids: &[usize],
        cancelled: &[bool],
        decided: &BTreeMap<usize, CacheDecision>,
        cache_managers: &BTreeMap<String, Arc<ThreadSafeCacheManager>>,
        cache_ctx: &CacheContext,
        probe_store: &cook_probe::store::ProbeValueStore,
        published: &Published,
    ) -> BTreeMap<usize, CacheDecision> {
        let eligible: Vec<usize> = decidable(dag, ids, cancelled)
            .into_iter()
            .filter(|id| !decided.contains_key(id))
            .collect();
        if eligible.is_empty() {
            return BTreeMap::new();
        }
        let level0 = (eligible.len() >= 2)
            .then(|| known_absent_context(dag, &eligible, cache_managers, cache_ctx, probe_store))
            .flatten();
        let level0_ctx = level0.as_ref().unwrap_or(cache_ctx);
        let (mut out, absent_manifests) =
            warm_walk(dag, &eligible, cancelled, decided, cache_managers, cache_ctx, level0_ctx, probe_store, published);
        let own;
        let ctx = if absent_manifests.is_empty() {
            level0_ctx
        } else {
            own = with_known_absent(level0_ctx, Default::default(), absent_manifests);
            &own
        };
        let rest: Vec<usize> = eligible.into_iter().filter(|id| !out.contains_key(id)).collect();
        out.extend(par_gated(&rest, published, |&id| {
            (id, check_node_cache(dag.node(id).payload(), cache_managers, ctx, probe_store, &published.gate))
        }));
        out
    }

    /// A unit a manifest hit found without its inputs' artifacts.
    struct WalkedHit {
        id: usize,
        hit: cook_cache::ManifestHit,
        /// The resolved declared inputs, their sorted content hashes and the
        /// seal: the ones that composed `hit`'s key.
        inputs: UnitInputs,
    }

    /// Whether the warm walk may look `id` up by manifest alone: it reaches the
    /// generic cache check, is a shared producing unit whose key is fully known
    /// once its dependencies are done or walked (no input patterns), and has no
    /// local entry. Whether a manifest probe is one key (no discovered inputs, no
    /// Lua evaluation) is [`cook_cache::manifest_hit`]'s to say, not repeated here.
    /// The last rule keeps a locally-warm build out of the walk, which only exists
    /// to avoid downloading upstream artifacts a fresh checkout lacks.
    ///
    /// A sealing unit depends on its sealed probes, so a caller that walks it
    /// only once every dependency is completed or walked finds each sealed
    /// value in the probe store; one absent from it (the wiring broke) refuses
    /// the unit rather than folding an empty value into a key.
    fn walkable(
        dag: &Dag<WorkNode>,
        id: usize,
        cancelled: &[bool],
        cache_managers: &BTreeMap<String, Arc<ThreadSafeCacheManager>>,
        probe_store: &cook_probe::store::ProbeValueStore,
    ) -> bool {
        let wn = dag.node(id).payload();
        if cancelled[id] || !reaches_generic_cache_check(wn) {
            return false;
        }
        let (Some(meta), Some(cm)) = (wn.cache_meta.as_ref(), cache_managers.get(&wn.recipe_name)) else {
            return false;
        };
        let probes = probe_store.for_recipe(&wn.recipe_name);
        cook_contracts::cache::record::cacheability(Some(meta)) == cook_contracts::cache::record::Cacheability::Artifacts
            && !meta.sharing.is_local()
            && meta.seal_keys.iter().all(|k| probes.get(k).is_some())
            && !meta.inputs.iter().any(|i| i.is_pattern())
            && local_step(cm, meta).entry.is_none()
    }

    /// Calls `f` with the shared-store view of one unit: its namespace and
    /// declared outputs, the arguments every lookup of it is keyed by. With a
    /// gate, a restore fetches the unit's outputs at once under it.
    fn with_restore_ctx<R>(
        meta: &cook_contracts::CacheMeta,
        cache_ctx: &CacheContext,
        gate: Option<&RequestGate>,
        f: impl FnOnce(&RestoreCtx, &[&str]) -> R,
    ) -> R {
        let namespace = recipe_namespace(&meta.project_id, &meta.cookfile_path, &meta.recipe_name);
        let declared: Vec<&str> = meta.output_paths.iter().map(String::as_str).collect();
        let ctx = RestoreCtx {
            backend: cache_ctx.backend.as_ref(),
            recipe_namespace: &namespace,
            declared_outputs: &declared,
            spread: gate.map(|g| g as &dyn cook_cache::Spread),
        };
        f(&ctx, &declared)
    }

    /// One manifest wave: every unit of `ids` looked up concurrently, keyed by
    /// source on disk plus `predicted` (the recorded output hashes of earlier
    /// levels' hits, which are not on disk yet). Returns the hits and the
    /// manifest keys the store definitely does not hold.
    fn walk_level(
        dag: &Dag<WorkNode>,
        ids: &[usize],
        ctx: &CacheContext,
        predicted: &std::collections::HashMap<std::path::PathBuf, u64>,
        probe_store: &cook_probe::store::ProbeValueStore,
        published: &Published,
    ) -> (Vec<WalkedHit>, std::collections::BTreeSet<cook_cache::CloudKey>) {
        let looked = par_gated(ids, published, |&id| {
            let wn = dag.node(id).payload();
            let meta = wn.cache_meta.as_ref()?;
            let inputs = unit_inputs(wn, meta, probe_store, |p| predicted.get(&wn.working_dir.join(p)).copied())?;
            let found = with_restore_ctx(meta, ctx, None, |rc, declared| {
                cook_cache::manifest_hit(
                    rc,
                    meta.command_hash,
                    meta.env_contribution,
                    inputs.seal,
                    &inputs.hashes,
                    declared,
                    meta.discovered_inputs.as_ref(),
                    wn.payload.as_ref().is_some_and(WorkPayload::evaluates_lua),
                )
            });
            Some((id, inputs, found))
        });
        let (mut hits, mut absent) = (Vec::new(), std::collections::BTreeSet::new());
        for (id, inputs, found) in looked.into_iter().flatten() {
            match found {
                Ok(hit) => hits.push(WalkedHit { id, hit, inputs }),
                Err(cook_cache::ManifestMiss::Absent(key)) => {
                    absent.insert(key);
                }
                Err(cook_cache::ManifestMiss::Unusable) => {}
            }
        }
        (hits, absent)
    }

    /// Decides as cache hits, from shared manifests alone, the units whose key
    /// can be computed without downloading anything.
    ///
    /// A dependent's shared key folds the content hashes of its inputs, and a
    /// manifest records its unit's output hashes, so a unit whose manifest hit
    /// lets its dependents compute their keys before any artifact exists
    /// locally. `first` is a ready batch (already filtered of `decided`); one
    /// manifest wave per DAG level from it (concurrent within a level), each
    /// level admitting the dependents whose dependencies are all hits of this
    /// walk or already completed. Then every hit's artifacts download
    /// concurrently and are verified against the recorded hashes (with
    /// `skip_intermediates`, except the skipped hits below). Early cutoff holds:
    /// keys still come from output content hashes.
    ///
    /// Nothing is trusted until verified. In walk order (topological) a hit is
    /// accepted only if its restore verified, every dependency was accepted or
    /// completed and the inputs now on disk hash to what composed its key;
    /// accepting records its local entry. Anything else is left undecided with
    /// its walked dependents, and the normal pass decides it as if the walk never
    /// ran (files the burst wrote are overwritten; no store is touched).
    ///
    /// With `skip_intermediates` (COOK-651) a hit all of whose dependents are
    /// hits of this walk is skipped: not downloaded, decided Hit, no local entry.
    /// A hit with a skipped dependency is accepted on that dependency's recorded
    /// output hashes, also without an entry. Any rejection drops every decision
    /// no local record backs, and those after it that depend on one.
    /// `level0` is the first level's known-absent context. Also returns the
    /// manifest keys of the first level's units the store definitely lacks, so
    /// the ordinary decision of those units need not read them again.
    #[allow(clippy::too_many_arguments)]
    fn warm_walk(
        dag: &Dag<WorkNode>,
        first: &[usize],
        cancelled: &[bool],
        decided: &BTreeMap<usize, CacheDecision>,
        cache_managers: &BTreeMap<String, Arc<ThreadSafeCacheManager>>,
        cache_ctx: &CacheContext,
        level0: &CacheContext,
        probe_store: &cook_probe::store::ProbeValueStore,
        published: &Published,
    ) -> (BTreeMap<usize, CacheDecision>, std::collections::BTreeSet<cook_cache::CloudKey>) {
        let mut predicted = std::collections::HashMap::new();
        let mut seen = std::collections::BTreeSet::new();
        let mut hit_ids = std::collections::BTreeSet::new();
        let mut hits: Vec<WalkedHit> = Vec::new();
        let mut level: Vec<usize> = first
            .iter()
            .copied()
            .filter(|&id| walkable(dag, id, cancelled, cache_managers, probe_store))
            .collect();
        let mut ctx = level0;
        let mut first_absent = None;
        while !level.is_empty() {
            seen.extend(level.iter().copied());
            let (found, absent) = walk_level(dag, &level, ctx, &predicted, probe_store, published);
            first_absent.get_or_insert(absent);
            ctx = cache_ctx;
            let mut next = std::collections::BTreeSet::new();
            for w in &found {
                let wd = &dag.node(w.id).payload().working_dir;
                predicted.extend(w.hit.restore_list.iter().zip(&w.hit.output_hashes).map(|(p, h)| (wd.join(p), *h)));
                hit_ids.insert(w.id);
            }
            for w in &found {
                next.extend(dag.node(w.id).dependents().iter().copied().filter(|d| {
                    !seen.contains(d)
                        && !decided.contains_key(d)
                        && dag.deps(*d).iter().all(|dep| hit_ids.contains(dep) || dag.is_completed(*dep))
                        && walkable(dag, *d, cancelled, cache_managers, probe_store)
                }));
            }
            hits.extend(found);
            level = next.into_iter().collect();
        }

        // COOK-651: with the opt-in, a hit every dependent of which is also a hit
        // of this walk is an intermediate nothing reads from disk: its recorded
        // output hashes stand in for its bytes.
        let skipped: std::collections::BTreeSet<usize> = hits
            .iter()
            .map(|w| w.id)
            .filter(|&id| {
                let users = dag.node(id).dependents();
                cache_ctx.skip_intermediates && !users.is_empty() && users.iter().all(|u| hit_ids.contains(u))
            })
            .collect();

        let restored = par_gated(&hits, published, |w| {
            let wn = dag.node(w.id).payload();
            skipped.contains(&w.id)
                || wn.cache_meta.as_ref().is_some_and(|meta| {
                    with_restore_ctx(meta, cache_ctx, Some(&published.gate), |rc, _| {
                        cook_cache::restore_manifest_hit(rc, &w.hit, &wn.working_dir)
                    })
                })
        });

        let mut accepted = std::collections::BTreeSet::new();
        // Accepted without a local entry (a skipped unit, or one whose inputs
        // were not all on disk): backed only by the walk's own predictions.
        let mut unbacked = std::collections::BTreeSet::new();
        let mut order = Vec::new();
        let mut rejected = false;
        let mut decided = BTreeMap::new();
        for (w, restored) in hits.iter().zip(restored) {
            let wn = dag.node(w.id).payload();
            let (Some(meta), Some(cm)) = (wn.cache_meta.as_ref(), cache_managers.get(&wn.recipe_name)) else {
                rejected = true;
                continue;
            };
            if !restored || !dag.deps(w.id).iter().all(|d| accepted.contains(d) || dag.is_completed(*d)) {
                rejected = true;
                continue;
            }
            let shared = w.hit.observation.is_some();
            if skipped.contains(&w.id) {
                // Its record came from the store: never a backfill candidate.
                accepted.insert(w.id);
                unbacked.insert(w.id);
                order.push(w.id);
                decided.insert(w.id, CacheDecision::Hit { shared: true });
                continue;
            }
            if dag.deps(w.id).iter().any(|d| skipped.contains(d)) {
                // The skipped dependencies' outputs are not on disk: their recorded
                // hashes win (`predicted`; an accepted dependency's bytes were
                // verified against the same hash), the rest must hash on disk.
                let refs: Vec<&str> = w.inputs.resolved.iter().map(String::as_str).collect();
                let now = cook_cache::hash_input_paths_with(&refs, &wn.working_dir, |p| {
                    predicted.get(&wn.working_dir.join(p)).copied()
                });
                if now.as_ref() != Some(&w.inputs.hashes) {
                    rejected = true;
                    continue;
                }
                accepted.insert(w.id);
                unbacked.insert(w.id);
                order.push(w.id);
                decided.insert(w.id, CacheDecision::Hit { shared });
                continue;
            }
            let Some(entry) =
                restored_step_entry(wn, &w.inputs.resolved, &[], &[], &w.hit.restore_list, w.hit.observation.clone(), w.inputs.seal)
            else {
                rejected = true;
                continue;
            };
            // The disk and the prediction must agree on what composed the key.
            let mut on_disk: Vec<u64> = entry.inputs.iter().map(|r| r.hash).collect();
            on_disk.sort();
            if on_disk != w.inputs.hashes {
                rejected = true;
                continue;
            }
            cm.update_step(&meta.recipe_name, &meta.cache_key, entry);
            accepted.insert(w.id);
            order.push(w.id);
            decided.insert(w.id, CacheDecision::Hit { shared });
        }
        if rejected && !unbacked.is_empty() {
            // Decisions with no local record do not stand, nor do later ones that
            // depend on them (their own entries stay); the normal pass restores
            // or rebuilds those.
            let mut dropped = unbacked;
            for id in order {
                if dag.deps(id).iter().any(|d| dropped.contains(d)) {
                    dropped.insert(id);
                }
            }
            decided.retain(|id, _| !dropped.contains(id));
        }
        (decided, first_absent.unwrap_or_default())
    }

    // ----- helper: process a newly-ready node -----
    // Returns how many work items were submitted to the pool.
    #[allow(clippy::too_many_arguments)]
    fn process_ready(
        dag: &Dag<WorkNode>,
        id: usize,
        pool: &WorkerPool,
        cancelled: &mut Vec<bool>,
        finished: &mut usize,
        interactive_queue: &mut Vec<usize>,
        event_tx: &Option<mpsc::Sender<EngineEvent>>,
        trackers: &mut BTreeMap<String, RecipeTracker>,
        cache_managers: &BTreeMap<String, Arc<ThreadSafeCacheManager>>,
        cache_ctx: &CacheContext,
        failures: &mut Vec<(usize, String, String)>,
        cached_test_results: &mut CachedTestResults,
        rerun_patterns: &[String],
        blocked_results: &mut BlockedTestResults,
        // The declared probes reachable from this DAG, by node id: what a
        // probe dispatch needs to resolve a value before reaching a worker.
        probe_units_by_node: &BTreeMap<usize, (cook_contracts::ProbeUnit, std::path::PathBuf, bool)>,
        published: &Published,
        // Nodes that hit the cache this run and may need publishing.
        backfill: &mut Vec<usize>,
        // Cache decisions already taken for this batch by `decide_ready`.
        decided: &mut BTreeMap<usize, CacheDecision>,
    ) -> usize {
        if cancelled[id] {
            // A walked decision outlives the batch that took it.
            decided.remove(&id);
            *finished += 1;
            return 0;
        }

        let node = dag.node(id);
        let work_node = node.payload();

        match &work_node.payload {
            None => {
                // Pre-satisfied (cached): complete immediately and cascade.
                ensure_recipe_started(trackers, &work_node.recipe_name, event_tx);
                emit(
                    event_tx,
                    EngineEvent::NodeCacheHit {
                        recipe: work_node.recipe_name.clone(),
                        unit: id,
                        node_name: work_node.recipe_name.clone(),
                        artifact: work_node.cache_meta.as_ref()
                            .and_then(|m| m.output_paths.first().map(std::path::PathBuf::from)),
                        // Pre-satisfied node: no payload to derive a kind from.
                        kind: NodeKind::Cooked,
                    },
                );
                finish_recipe_node(trackers, &work_node.recipe_name, true, false, event_tx);

                *finished += 1;
                let newly_ready = dag.complete(id);
                let mut submitted = 0;
                let more = decide_ready(
                    dag, &newly_ready, cancelled, decided, cache_managers, cache_ctx, &pool.probe_value_store(), published,
                );
                decided.extend(more);
                for nid in newly_ready {
                    submitted += process_ready(
                        dag,
                        nid,
                        pool,
                        cancelled,
                        finished,
                        interactive_queue,
                        event_tx,
                        trackers,
                        cache_managers,
                        cache_ctx,
                        failures,
                        cached_test_results,
                        rerun_patterns,
                        blocked_results,
                        probe_units_by_node,
                        published,
                        backfill,
                        decided,
                    );
                }
                submitted
            }
            Some(WorkPayload::Interactive { .. }) => {
                // Queue for main-thread execution after pool drains.
                interactive_queue.push(id);
                0
            }
            Some(WorkPayload::LuaChunk { is_chore: true, .. }) => {
                // CS-0051: chore-body Lua bundles share the drain with the
                // body's shell steps. The chore-window loop submits each
                // such chunk to the worker pool individually and waits for
                // its single result, preserving the one-drain semantic
                // (no other recipe's work runs while the chore body owns
                // the controlling terminal).
                interactive_queue.push(id);
                0
            }
            // CS-0191: a guard on the NODE, not a payload arm. A test runs a
            // command or a Lua body like any other unit, so there is no
            // payload shape left to match on — what makes this arm apply is
            // that the unit is reported as a test. Placed after the
            // interactive and chore arms, which a test is never either of, and
            // before the generic dispatch it falls through to on a miss.
            _ if work_node.is_test() => {
                let test_name = work_node.test_name.clone().unwrap_or_default();
                let test_name = &test_name;
                let line = work_node.payload.as_ref().map(|p| p.line()).unwrap_or(0);
                let iteration_item = &work_node.member;
                // CS-0186: a test unit's verdict comes from the step index, by
                // the same check every other unit gets. A hit IS a pass —
                // §17.4 rule 2 admits only a passed outcome to the cache, so
                // the existence of a record is the verdict and nothing need be
                // stored to replay it.
                //
                // The decision is taken ONCE, here, and its miss cause is
                // carried down to the dispatch below. The generic path further
                // on must not re-ask: it would repeat the ready-time input
                // resolution and the index lookup, and on a `--rerun` it would
                // answer Hit to a question this arm has already answered No —
                // completing the node through the artifact path, which emits
                // no test events at all and would drop the test from the
                // report it was explicitly asked to re-run.
                let test_miss_cause = {
                    let test_id_str = match iteration_item {
                        Some(item) if !item.is_empty() => {
                            format!("{}:{}[{}]", work_node.recipe_name, test_name, item)
                        }
                        _ => format!("{}:{}", work_node.recipe_name, test_name),
                    };
                    // Force-rerun skips the lookup only. The record is still
                    // written after the test runs, so a forced re-run
                    // refreshes it rather than orphaning it.
                    let force_rerun = rerun_matches(&test_id_str, rerun_patterns);
                    let decision = if force_rerun {
                        CacheDecision::Miss(Some("forced by --rerun".to_string()))
                    } else {
                        check_node_cache(
                            work_node,
                            cache_managers,
                            cache_ctx,
                            &pool.probe_value_store(),
                            &published.gate,
                        )
                    };
                    let (served, cause) = match decision {
                        CacheDecision::Hit { shared } => {
                        if !shared {
                            note_backfill(backfill, id, work_node, cache_ctx);
                        }
                        (true, None)
                    }
                        // An observing unit is never served from the shared
                        // store, so `check_observing_node` never returns this.
                        CacheDecision::PinnedColdMiss => (false, None),
                        CacheDecision::Miss(cause) => (false, cause),
                    };
                    {
                        if served {
                            let restored_observation =
                                work_node.cache_meta.as_ref().and_then(|meta| {
                                    cache_managers
                                        .get(&work_node.recipe_name)
                                        .and_then(|cm| {
                                            cm.lookup_step(
                                                &meta.recipe_name,
                                                &meta.cache_key,
                                                meta.cache_key
                                                    .split('@')
                                                    .next()
                                                    .unwrap_or(&meta.cache_key),
                                            )
                                            .entry
                                        })
                                        .and_then(|entry| {
                                            // §{exec.cache.observation}: replay
                                            // is opt-in and MUST NOT be the
                                            // default for a hit. The duration is
                                            // a scalar this index lookup already
                                            // has in hand; the STREAMS cost a
                                            // content-addressed fetch per hit,
                                            // which is exactly the cost the
                                            // opt-in rule exists to keep off a
                                            // warm build. So the scalar is free
                                            // and the log is asked for.
                                            let log = if cache_ctx.replay_logs {
                                                let seal = crate::seal::seal_contribution(
                                                    &meta.seal_keys,
                                                    &pool.probe_value_store().for_recipe(&work_node.recipe_name),
                                                );
                                                replayed_log(meta, &entry, seal, cache_ctx)
                                            } else {
                                                cook_contracts::cache::observation::OutputLog::default()
                                            };
                                            Some((entry.observed?, log))
                                        })
                                });
                            let duration = restored_observation
                                .as_ref()
                                .map(|(o, _)| Duration::from_millis(o.duration_ms()))
                                .unwrap_or_default();
                            let mut stdout = Vec::new();
                            let mut stderr = Vec::new();
                            if let Some((_, log)) = &restored_observation {
                                for chunk in log.chunks() {
                                    match chunk.stream() {
                                        cook_contracts::OutputStream::Stdout => {
                                            stdout.extend_from_slice(chunk.bytes())
                                        }
                                        cook_contracts::OutputStream::Stderr => {
                                            stderr.extend_from_slice(chunk.bytes())
                                        }
                                        _ => {}
                                    }
                                }
                                if let Some(notice) = log.elision_notice() {
                                    if !stderr.is_empty() && !stderr.ends_with(b"\n") {
                                        stderr.push(b'\n');
                                    }
                                    stderr.extend_from_slice(notice.as_bytes());
                                    stderr.push(b'\n');
                                }
                            }
                            let stdout = String::from_utf8_lossy(&stdout).into_owned();
                            let stderr = String::from_utf8_lossy(&stderr).into_owned();
                            // Cache hit — synthesize events and skip execution.
                            ensure_recipe_started(trackers, &work_node.recipe_name, event_tx);
                            let test_id = crate::id::parse_test_id(&test_id_str);
                            // CS-0189 restores the replayed duration CS-0186
                            // withdrew, under §{exec.cache.effect-kind}'s
                            // constraint: it MUST NOT be reported as though it
                            // were measured. What carries that here is
                            // `from_cache` on the result below, which every
                            // renderer of the duration pairs it with (the JSON
                            // sidecar's `from_cache`, JUnit's `cook.cached`).
                            emit(
                                event_tx,
                                EngineEvent::TestStarted {
                                    id: test_id.clone(),
                                    recipe: work_node.recipe_name.clone(),
                                    name: test_name.clone(),
                                    line: line as u32,
                                    iteration_item: iteration_item.clone(),
                                },
                            );
                            emit(
                                event_tx,
                                EngineEvent::TestPassed {
                                    id: test_id.clone(),
                                    duration,
                                    cached: true,
                                    should_fail: false,
                                    stdout: stdout.clone(),
                                    stderr: stderr.clone(),
                                    line: line as u32,
                                },
                            );
                            // Register the node under its derived name (CS-0160)
                            // before completing it. `NodeCompleted` only updates a
                            // node that already exists and is Running, so without
                            // this a cache-hit test node was never created by any
                            // event carrying a name: renderers fell through to the
                            // command-token fallback and printed `?`, and the JSON
                            // stream emitted a bare `node#N`. Every other cached
                            // node kind already emits `NodeCacheHit`; this brings
                            // the test path in line. The progress model marks the
                            // node Completed on this event, so the `NodeCompleted`
                            // below finds it non-Running and does not double-count.
                            emit(
                                event_tx,
                                EngineEvent::NodeCacheHit {
                                    recipe: work_node.recipe_name.clone(),
                                    unit: id,
                                    node_name: test_name.clone(),
                                    artifact: None,
                                    kind: NodeKind::Test,
                                },
                            );
                            // Emit NodeCompleted so the recipe tracker counts this node.
                            emit(
                                event_tx,
                                EngineEvent::NodeCompleted {
                                    recipe: work_node.recipe_name.clone(),
                                    unit: id,
                                    node_name: test_name.clone(),
                                    elapsed: duration,
                                    kind: NodeKind::Test,
                                    cache_key: node_cache_key(work_node),
                                },
                            );
                            finish_recipe_node(
                                trackers,
                                &work_node.recipe_name,
                                true,
                                false,
                                event_tx,
                            );

                            let namespace = crate::id::id_namespace(&test_id);
                            let recipe = crate::id::id_recipe(&test_id);
                            cached_test_results.0.push(crate::TestResult {
                                id: test_id,
                                namespace,
                                recipe,
                                name: test_name.clone(),
                                iteration_item: iteration_item.clone(),
                                outcome: crate::TestOutcome::Passed,
                                duration,
                                from_cache: true,
                                // CS-0189: the recorded streams, and empty
                                // unless `--replay-logs` asked for them —
                                // §{exec.cache.observation} makes replay
                                // opt-in, so the fetch above is gated and this
                                // is what a default warm hit carries. Little
                                // reads them for a PASS in any case: the JUnit
                                // writer and the failure detail block render
                                // streams only for a failed outcome, and §17.4
                                // rule 2 forbids caching one.
                                stdout,
                                stderr,
                                fingerprint: Some(node_cache_key(work_node).unwrap_or_default()),
                                blocked_by: None,
                                should_fail: false,
                                timed_out: false,
                                line: line as u32,
                                exit_code: None,
                            });

                            *finished += 1;
                            let newly_ready = dag.complete(id);
                            let mut submitted = 0;
                            for nid in newly_ready {
                                submitted += process_ready(
                                    dag,
                                    nid,
                                    pool,
                                    cancelled,
                                    finished,
                                    interactive_queue,
                                    event_tx,
                                    trackers,
                                    cache_managers,
                                    cache_ctx,
                                    failures,
                                    cached_test_results,
                                    rerun_patterns,
                                    blocked_results,
                                    probe_units_by_node,
                                    published,
                                    backfill,
                                    decided,
                                );
                            }
                            return submitted;
                        }
                    }
                    cause
                };
                // Cache miss (or no key at all) — dispatch normally, carrying
                // the cause this arm already established.
                let payload = match &work_node.payload {
                    Some(p) => p,
                    None => unreachable!(),
                };
                let miss_cause = test_miss_cause;

                dispatch_to_pool(
                    dag, id, work_node, payload, miss_cause, pool, cancelled,
                    finished, event_tx, trackers, cache_ctx, failures,
                    blocked_results,
                )
            }
            Some(WorkPayload::Probe { key, .. }) => {
                // G4 (CS-0074, CS-0243): resolve-before-dispatch, not a cache
                // lookup — there is no probe-value cache to consult.
                //
                // If the probe has a `ProbeUnit` entry in `probe_units_by_node`
                // (populated by the call site from `RecipeUnits.probes`), we
                // check whether a value is already resolved without a VM: a
                // synthesised top-level `files`/`tools` declaration, or
                // (COOK-526) a key THIS invocation's own register pre-pass
                // already produced. Either way we insert the bytes directly
                // into the ProbeValueStore and complete the node without
                // dispatching to a worker, unblocking downstream consumers.
                // Otherwise (or when probe metadata is absent), we fall through
                // to normal worker dispatch, which always runs `produce`.
                let probe_key = key.clone();
                let node_name = format!("probe:{}", probe_key);

                if let Some((probe_unit, declared_dir, prepass_resolved)) =
                    probe_units_by_node.get(&id)
                {
                    // Everything decided before a probe value exists — the
                    // declared `tools`/`files` resolution, tool locations, and
                    // the producer kinds that need no VM — belongs to
                    // `cook_probe::eval` and is shared with the register
                    // pre-pass (COOK-359). What stays here is what is genuinely
                    // the scheduler's: dispatch, events, and node completion.
                    let eval_ctx = cook_probe::eval::EvalCtx {
                        working_dir: declared_dir, // COOK-510: the probe's OWN
                        // declaring member, not `work_node.working_dir` (the
                        // consuming recipe's) — see the doc comment on
                        // `probe_units_by_node`.
                        project_root: Some(cache_ctx.project_root.as_path()),
                        declaring_prefix: cook_contracts::naming::import_prefix(&work_node.recipe_name),
                    };
                    match cook_probe::eval::lookup(
                        probe_unit,
                        &eval_ctx,
                        // COOK-526: did THIS invocation's register pre-pass
                        // already resolve this key (a `gather <probe>`
                        // fan-out, or a register-phase `cook.probes.get`)?
                        // `lookup` serves the value it recorded rather than
                        // running `produce` a second time.
                        *prepass_resolved,
                    ) {
                        Ok(found) => {
                            // CS-0157: where each declared tool resolves RIGHT
                            // NOW, as a per-run read view. Set before the
                            // resolved-vs-must-produce fork so both paths
                            // carry it — a value already in hand must not be
                            // the source of a location.
                            if !found.tool_paths.is_empty() {
                                pool.probe_value_store().for_recipe(&work_node.recipe_name)
                                    .set_tool_paths(&probe_key, found.tool_paths.clone());
                            }

                            // A value already in hand, by either of `lookup`'s
                            // two routes (CS-0243: there is no cache, so no
                            // hit route): the producer kind is synthesised
                            // (CS-0148 top-level `files`/`tools`
                            // declarations), or this invocation's own
                            // register pre-pass already produced it
                            // (COOK-526). In both no worker is involved, so
                            // the node completes here.
                            if let Some((bytes, source)) = found.resolved.as_ref() {
                                let started = std::time::Instant::now();
                                let recorded =
                                    cook_probe::eval::record(&probe_key, &eval_ctx, bytes);
                                for w in &recorded.warnings {
                                    tracing::warn!("{w}");
                                }
                                pool.probe_value_store().for_recipe(&work_node.recipe_name).insert(&probe_key, bytes.clone());
                                ensure_recipe_started(trackers, &work_node.recipe_name, event_tx);
                                if matches!(source, cook_probe::eval::ValueSource::Prepass) {
                                    tracing::debug!(
                                        "probe '{probe_key}': served from this invocation's register pre-pass",
                                    );
                                }
                                // Both sources observed this invocation: a
                                // synthesised value was computed here, while a
                                // pre-pass value was computed earlier in this
                                // same run. Neither is a cache hit.
                                emit(
                                    event_tx,
                                    EngineEvent::NodeStarted {
                                        recipe: work_node.recipe_name.clone(),
                                        unit: id,
                                        node_name: node_name.clone(),
                                        artifact: None,
                                        fallback_label: node_name.clone(),
                                        kind: NodeKind::Cooked,
                                        cause: None,
                                        cache_key: node_cache_key(work_node),
                                    },
                                );
                                emit(
                                    event_tx,
                                    EngineEvent::NodeCompleted {
                                        recipe: work_node.recipe_name.clone(),
                                        unit: id,
                                        node_name: node_name.clone(),
                                        elapsed: started.elapsed(),
                                        kind: NodeKind::Cooked,
                                        cache_key: node_cache_key(work_node),
                                    },
                                );
                                finish_recipe_node(
                                    trackers,
                                    &work_node.recipe_name,
                                    false,
                                    false,
                                    event_tx,
                                );
                                *finished += 1;
                                let newly_ready = dag.complete(id);
                                let mut submitted = 0;
                                for nid in newly_ready {
                                    submitted += process_ready(
                                        dag,
                                        nid,
                                        pool,
                                        cancelled,
                                        finished,
                                        interactive_queue,
                                        event_tx,
                                        trackers,
                                        cache_managers,
                                        cache_ctx,
                                        failures,
                                        cached_test_results,
                                        rerun_patterns,
                                        blocked_results,
                                        probe_units_by_node,
                                        published,
                                        backfill,
                                        decided,
                                    );
                                }
                                return submitted;
                            }

                            tracing::debug!(
                                "probe '{}': no value in hand, dispatching to worker",
                                probe_key,
                            );
                        }
                        Err(e) => {
                            // A hard error: the probe cannot safely proceed. The
                            // cause is `ProbeError`'s to name and `ProbeError`'s
                            // to render — `Display` already writes
                            // `probe '<key>': <message>`. This site used to
                            // rebuild that prefix by hand and insert
                            // "fingerprint resolution failed" into the middle of
                            // it, which was true of the one error `lookup` could
                            // return when it was written and false of the
                            // CS-0214 one it can return now (a top-level `tools` name
                            // that does not resolve on PATH is a statement about
                            // the host, not about a fingerprint).
                            let err_msg = e.to_string();
                            ensure_recipe_started(trackers, &work_node.recipe_name, event_tx);
                            emit(
                                event_tx,
                                EngineEvent::NodeFailed {
                                    recipe: work_node.recipe_name.clone(),
                                    unit: id,
                                    node_name: node_name.clone(),
                                    elapsed: Duration::ZERO,
                                    error: err_msg.clone(),
                                },
                            );
                            failures.push((id, work_node.recipe_name.clone(), err_msg.clone()));
                            finish_recipe_node(
                                trackers,
                                &work_node.recipe_name,
                                false,
                                true,
                                event_tx,
                            );
                            *finished += 1;
                            let dependents: Vec<usize> = dag.node(id).dependents().to_vec();
                            for dep_id in dependents {
                                cancel_subtree(
                                    dag,
                                    dep_id,
                                    cancelled,
                                    event_tx,
                                    trackers,
                                    &node_name,
                                    blocked_results,
                                );
                            }
                            return 0;
                        }
                    }
                }

                // No value in hand — dispatch to worker.
                ensure_recipe_started(trackers, &work_node.recipe_name, event_tx);
                emit(
                    event_tx,
                    EngineEvent::NodeStarted {
                        recipe: work_node.recipe_name.clone(),
                        unit: id,
                        node_name: node_name.clone(),
                        artifact: None,
                        fallback_label: node_name.clone(),
                        kind: NodeKind::Cooked,
                        cause: None,
                        cache_key: node_cache_key(work_node),
                    },
                );

                let env_vars_hashmap: std::collections::HashMap<String, String> =
                    work_node.env_vars.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
                let payload = work_node.payload.as_ref().expect("checked: Probe arm");
                pool.submit(WorkItem {
                    id,
                    payload: payload.clone(),
                    recipe_name: work_node.recipe_name.clone(),
                    working_dir: work_node.working_dir.clone(),
                    env_vars: env_vars_hashmap,
                    process_env_vars: work_node
                        .process_env_vars
                        .iter()
                        .map(|(k, v)| (k.clone(), v.clone()))
                        .collect(),
                    project_root: cache_ctx.project_root.clone(),
                });
                1
            }
            Some(payload) => {
                // Check cache before executing.
                // COOK-162: `pinned` cold-miss aborts the node like a failed step.
                let miss_cause = match decided.remove(&id).unwrap_or_else(|| {
                    check_node_cache(work_node, cache_managers, cache_ctx, &pool.probe_value_store(), &published.gate)
                }) {
                    CacheDecision::Hit { shared } => {
                        if !shared {
                            note_backfill(backfill, id, work_node, cache_ctx);
                        }
                        ensure_recipe_started(trackers, &work_node.recipe_name, event_tx);
                        if cache_ctx.replay_logs {
                            if let (Some(meta), Some(cm)) = (
                                work_node.cache_meta.as_ref(),
                                cache_managers.get(&work_node.recipe_name),
                            ) {
                                if let Some(entry) = cm
                                    .lookup_step(
                                        &meta.recipe_name,
                                        &meta.cache_key,
                                        meta.output_paths
                                            .first()
                                            .map(String::as_str)
                                            .unwrap_or_else(|| {
                                                meta.cache_key
                                                    .split('@')
                                                    .next()
                                                    .unwrap_or(&meta.cache_key)
                                            }),
                                    )
                                    .entry
                                {
                                    let seal = crate::seal::seal_contribution(
                                        &meta.seal_keys,
                                        &pool.probe_value_store().for_recipe(&work_node.recipe_name),
                                    );
                                    let log = replayed_log(meta, &entry, seal, cache_ctx);
                                    let notice = log
                                        .elision_notice()
                                        .map(|n| (cook_contracts::OutputStream::Stderr, n));
                                    for (stream, line) in
                                        output_event_lines(log.chunks()).chain(notice)
                                    {
                                        emit(
                                            event_tx,
                                            EngineEvent::OutputLine {
                                                recipe: work_node.recipe_name.clone(),
                                                unit: id,
                                                node_name: work_node.display_name(),
                                                line: format!("[replayed] {line}"),
                                                stream: stream.into(),
                                            },
                                        );
                                    }
                                }
                            }
                        }
                        emit(
                            event_tx,
                            EngineEvent::NodeCacheHit {
                                recipe: work_node.recipe_name.clone(),
                                unit: id,
                                node_name: work_node.display_name(),
                                artifact: work_node.cache_meta.as_ref().and_then(|m| {
                                    m.output_paths.first().map(std::path::PathBuf::from)
                                }),
                                kind: node_kind_for_node(work_node),
                            },
                        );
                        finish_recipe_node(trackers, &work_node.recipe_name, true, false, event_tx);

                        *finished += 1;
                        let newly_ready = dag.complete(id);
                        let mut submitted = 0;
                        let more = decide_ready(
                            dag, &newly_ready, cancelled, decided, cache_managers, cache_ctx, &pool.probe_value_store(), published,
                        );
                        decided.extend(more);
                        for nid in newly_ready {
                            submitted += process_ready(
                                dag,
                                nid,
                                pool,
                                cancelled,
                                finished,
                                interactive_queue,
                                event_tx,
                                trackers,
                                cache_managers,
                                cache_ctx,
                                failures,
                                cached_test_results,
                                rerun_patterns,
                                blocked_results,
                                probe_units_by_node,
                                published,
                                backfill,
                                decided,
                            );
                        }
                        return submitted;
                    }
                    CacheDecision::PinnedColdMiss => {
                        ensure_recipe_started(trackers, &work_node.recipe_name, event_tx);
                        let msg = format!(
                            "pinned unit '{}' has no cached artifact for its key; pinned units are fetch-only and are never rebuilt",
                            payload.display_name()
                        );
                        emit(
                            event_tx,
                            EngineEvent::NodeFailed {
                                recipe: work_node.recipe_name.clone(),
                                unit: id,
                                node_name: work_node.display_name(),
                                elapsed: Duration::ZERO,
                                error: msg.clone(),
                            },
                        );
                        failures.push((id, work_node.recipe_name.clone(), msg));
                        finish_recipe_node(trackers, &work_node.recipe_name, false, true, event_tx);
                        *finished += 1;
                        let dependents: Vec<usize> = dag.node(id).dependents().to_vec();
                        for dep_id in dependents {
                            cancel_subtree(
                                dag,
                                dep_id,
                                cancelled,
                                event_tx,
                                trackers,
                                &payload.display_name(),
                                blocked_results,
                            );
                        }
                        return 0;
                    }
                    CacheDecision::Miss(cause) => cause,
                };

                dispatch_to_pool(
                    dag, id, work_node, payload, miss_cause, pool, cancelled,
                    finished, event_tx, trackers, cache_ctx, failures,
                    blocked_results,
                )
            }
        }
    }

    let mut interactive_queue: Vec<usize> = Vec::new();
    let mut backfill_ids: Vec<usize> = Vec::new();
    let mut finished: usize = 0;
    // Results already drained from `rx` and published, not yet handled.
    let mut drained: std::collections::VecDeque<cook_execute::WorkResult> = Default::default();

    // ----- Seed: initial ready nodes -----
    let initial = dag.initial_ready();
    let mut decided = decide_ready(
        &dag, &initial, &cancelled, &BTreeMap::new(), &cache_managers, &cache_ctx, &pool.probe_value_store(), published,
    );
    for id in initial {
        pending += process_ready(
            &dag,
            id,
            &pool,
            &mut cancelled,
            &mut finished,
            &mut interactive_queue,
            &event_tx,
            &mut recipe_trackers,
            &cache_managers,
            &cache_ctx,
            &mut failures,
            &mut cached_test_results,
            rerun_patterns,
            &mut blocked_results,
            probe_units_by_node,
            published,
            &mut backfill_ids,
            &mut decided,
        );
    }

    // ----- Main loop: receive results until every node is accounted for -----
    loop {
        // If pool is drained and we have interactive nodes queued, run them.
        //
        // CS-0051: a chore body MUST execute as a single drain. We branch
        // on the head's `is_chore` flag. Chore steps for the same recipe
        // are drained as one window with one InteractiveStart/End pair;
        // legacy non-chore interactives keep their per-node pair.
        while pending == 0 && !interactive_queue.is_empty() {
            let head_id = interactive_queue[0];
            if cancelled[head_id] {
                interactive_queue.remove(0);
                finished += 1;
                continue;
            }

            // Peek at head's payload to decide chore vs legacy path.
            // A chore-window head may be either an interactive shell step
            // or a Lua-bundle step, both flagged via `is_chore = true`.
            let head_is_chore = is_chore_window_member(&dag.node(head_id).payload().payload);

            if head_is_chore {
                // -------- CHORE-WINDOW PATH (CS-0051) --------
                //
                // A chore body is emitted as a linear chain of `Interactive`
                // units bracketed by `_enter_chore`/`_exit_chore` (step1 →
                // step2 → … stepN). The dag_units emitter chains them with
                // dependency edges, so only the head is initially in the
                // interactive queue — later steps surface as we complete
                // each predecessor.
                //
                // To emit one InteractiveStart up front (so the renderer can
                // hide the progress bars BEFORE any chore output appears),
                // we statically discover the full window by walking
                // `dependents()` from the head while same-recipe / chore /
                // single-successor invariants hold. After the walk we have
                // the full step count, run the steps, then close with one
                // InteractiveEnd.
                let chore_recipe = dag.node(head_id).payload().recipe_name.clone();

                ensure_recipe_started(&mut recipe_trackers, &chore_recipe, &event_tx);
                if let Some(t) = recipe_trackers.get_mut(&chore_recipe) {
                    t.is_chore = true;
                }

                // Pop the head off the queue; gather any other chore-body
                // steps that are also already queued (rare — the chain is
                // usually linear so only the head is ready — but harmless).
                let mut window: Vec<usize> = vec![interactive_queue.remove(0)];
                while let Some(&peek_id) = interactive_queue.first() {
                    let same_recipe =
                        dag.node(peek_id).payload().recipe_name == chore_recipe;
                    let same_kind =
                        is_chore_window_member(&dag.node(peek_id).payload().payload);
                    if same_recipe && same_kind {
                        window.push(interactive_queue.remove(0));
                    } else {
                        break;
                    }
                }

                // Walk the linear chain of chore-body successors from the
                // tail of `window`. The chain ends at the first node that
                // (a) is not a chore body for the same recipe, or
                // (b) has multiple dependents/dependents-of-dependents
                //     beyond the simple chain.
                let mut tail = *window.last().unwrap();
                loop {
                    let dependents = dag.node(tail).dependents();
                    if dependents.len() != 1 {
                        break;
                    }
                    let next = dependents[0];
                    let same_recipe =
                        dag.node(next).payload().recipe_name == chore_recipe;
                    let same_kind =
                        is_chore_window_member(&dag.node(next).payload().payload);
                    if !(same_recipe && same_kind) {
                        break;
                    }
                    // The next node must not have other unmet predecessors —
                    // i.e. it's truly waiting only on `tail`. We're walking
                    // before any window step has run, so `remaining_deps`
                    // counts every predecessor still pending. A value of 1
                    // means `tail` is the sole gate; anything else means
                    // `next` has a fan-in beyond the chore chain.
                    if dag.node(next).remaining_deps() != 1 {
                        break;
                    }
                    window.push(next);
                    tail = next;
                }

                let n = window.len();
                let head_node_name = dag
                    .node(window[0])
                    .payload()
                    .payload
                    .as_ref()
                    .map(|p| p.display_name())
                    .unwrap_or_else(|| chore_recipe.clone());

                // Emit the bracketing InteractiveStart BEFORE any step runs
                // so the renderer freezes / hides progress before chore
                // output is interleaved.
                emit(
                    &event_tx,
                    EngineEvent::InteractiveStart {
                        recipe: chore_recipe.clone(),
                        node_name: head_node_name.clone(),
                        chore_step_count: n,
                    },
                );

                let chore_start = Instant::now();
                let mut failed_idx: Option<usize> = None; // 1-indexed step number
                let mut last_err: Option<String> = None;
                let process_group = match cook_shell::ProcessGroup::new() {
                    Ok(process_group) => Some(process_group),
                    Err(e) => {
                        failed_idx = Some(1);
                        last_err = Some(e.message().to_string());
                        None
                    }
                };

                for (idx0, &id) in window.iter().enumerate() {
                    if failed_idx.is_some() {
                        break;
                    }
                    if cancelled[id] {
                        // Pre-cancelled; treat as a skipped attempt below.
                        continue;
                    }
                    let work_node = dag.node(id).payload();

                    // CS-0051: a chore-window member is either a shell-step
                    // interactive unit or a Lua-bundle unit. The shell case
                    // runs on this thread via `run_interactive_on_main`; the
                    // Lua case is submitted to the worker pool and we block
                    // on the single result. Because chore windows enter only
                    // when `pending == 0`, the submitted Lua chunk is the
                    // only in-flight item, so the next `rx.recv()` returns
                    // it — no lock-step protocol needed.
                    let result: Result<(), String> = match &work_node.payload {
                        Some(WorkPayload::Interactive {
                            cmd,
                            line,
                            is_chore: _,
                        }) => {
                            // CS-0050: parent-dir creation is a no-op for
                            // chore bodies (no cache_meta) but kept for
                            // uniformity.
                            match ensure_output_parent_dirs(work_node) {
                                // R1 (CS-0164): a chore/interactive step spawns
                                // with the process-env subset (its bound chore
                                // params), not config `var.*` values.
                                Ok(()) => run_interactive_in_process_group(
                                    cmd,
                                    *line,
                                    &work_node.working_dir,
                                    &work_node.process_env_vars,
                                    &pool.probe_value_store(),
                                    &work_node.recipe_name,
                                    process_group.as_ref(),
                                ),
                                Err(e) => Err(e),
                            }
                        }
                        Some(WorkPayload::LuaChunk { .. }) => {
                            match ensure_output_parent_dirs(work_node) {
                                Ok(()) => {
                                    let process_group = process_group
                                        .as_ref()
                                        .expect("chore process group established");
                                    pool.set_process_group(Some(process_group.clone()));
                                    let env_vars_hashmap: std::collections::HashMap<
                                        String,
                                        String,
                                    > = work_node
                                        .env_vars
                                        .iter()
                                        .map(|(k, v)| (k.clone(), v.clone()))
                                        .collect();
                                    pool.submit(WorkItem {
                                        id,
                                        payload: work_node
                                            .payload
                                            .clone()
                                            .expect("chore-window LuaChunk node missing payload"),
                                        recipe_name: work_node.recipe_name.clone(),
                                        working_dir: work_node.working_dir.clone(),
                                        env_vars: env_vars_hashmap,
                                        process_env_vars: work_node
                                            .process_env_vars
                                            .iter()
                                            .map(|(k, v)| (k.clone(), v.clone()))
                                            .collect(),
                                        project_root: cache_ctx.project_root.clone(),
                                    });
                                    let result = match rx.recv() {
                                        Ok(work_result) => {
                                            // CS-0194: nothing to forward. The
                                            // drain-designated worker writes
                                            // the body's output — print,
                                            // io.write, and cook.sh streams
                                            // alike — straight to the
                                            // controlling terminal in call
                                            // order, so the sink arrives empty
                                            // and no OutputLine detour through
                                            // the progress channel races the
                                            // tty.
                                            if work_result.success {
                                                Ok(())
                                            } else {
                                                Err(work_result
                                                    .error
                                                    .unwrap_or_else(|| "lua chunk failed".into()))
                                            }
                                        }
                                        Err(e) => {
                                            Err(format!("chore-body lua: pool channel closed: {e}"))
                                        }
                                    };
                                    pool.set_process_group(None);
                                    result
                                }
                                Err(e) => Err(e),
                            }
                        }
                        // The pre-walk only admits Interactive and LuaChunk
                        // members; anything else here is a structural bug.
                        // Be defensive and surface a clear diagnostic
                        // rather than silently advancing the DAG.
                        other => Err(format!(
                            "BUG: unexpected payload in chore window at step {}: {:?}",
                            idx0 + 1,
                            other
                        )),
                    };

                    if let Err(e) = result {
                        failed_idx = Some(idx0 + 1);
                        last_err = Some(e);
                        break;
                    }

                    // Advance the DAG. Window steps form a linear chain, so
                    // each `dag.complete` releases at most the next window
                    // step (which we'll process on the next iteration). Any
                    // out-of-chain dependents (rare for chore bodies, but
                    // possible if someone declares deps on a chore step)
                    // route through `process_ready` as usual.
                    let newly_ready = dag.complete(id);
                    for nid in newly_ready {
                        let already_in_window = window.contains(&nid);
                        if already_in_window {
                            continue;
                        }
                        pending += process_ready(
                            &dag,
                            nid,
                            &pool,
                            &mut cancelled,
                            &mut finished,
                            &mut interactive_queue,
                            &event_tx,
                            &mut recipe_trackers,
                            &cache_managers,
                            &cache_ctx,
                            &mut failures,
                            &mut cached_test_results,
                            rerun_patterns,
                            &mut blocked_results,
                            probe_units_by_node,
                            published,
                            &mut backfill_ids,
                            &mut decided,
                        );
                    }
                }

                if let Some(process_group) = process_group {
                    if let Err(e) = process_group.drain() {
                        if failed_idx.is_none() {
                            failed_idx = Some(n);
                            last_err = Some(e.message().to_string());
                        }
                    }
                }

                let chore_elapsed = chore_start.elapsed();
                let attempted = failed_idx.unwrap_or(n);
                finished += attempted;

                // Compute terminality before mutating cancellation state.
                // Terminal = no more queued/in-flight work and every
                // window-node dependent is either cancelled or part of
                // the window itself (already run by this same drain).
                let window_set: std::collections::BTreeSet<usize> =
                    window.iter().copied().collect();
                let is_terminal = interactive_queue.is_empty()
                    && pending == 0
                    && window.iter().all(|&id| {
                        dag.node(id)
                            .dependents()
                            .iter()
                            .all(|&d| cancelled[d] || window_set.contains(&d))
                    });

                // InteractiveEnd MUST precede the recipe-tracker ticks so
                // a terminal-chore renderer can set its suppression flag
                // before RecipeCompleted (and the global Finished) arrive.
                // The cargo-run shape is: chore body output, then nothing.
                emit(
                    &event_tx,
                    EngineEvent::InteractiveEnd {
                        recipe: chore_recipe.clone(),
                        node_name: head_node_name.clone(),
                        elapsed: chore_elapsed,
                        success: failed_idx.is_none(),
                        is_terminal,
                        failed_step: failed_idx,
                    },
                );

                // Account for steps in the recipe tracker: successful steps
                // tick `completed_nodes` without failure; the failing step
                // (if any) ticks with failure=true; the untouched tail is
                // marked cancelled below.
                let success_count = match failed_idx {
                    Some(k) => k - 1,
                    None => n,
                };
                for _ in 0..success_count {
                    finish_recipe_node(
                        &mut recipe_trackers,
                        &chore_recipe,
                        false,
                        false,
                        &event_tx,
                    );
                }
                if failed_idx.is_some() {
                    finish_recipe_node(&mut recipe_trackers, &chore_recipe, false, true, &event_tx);
                }

                if let Some(k) = failed_idx {
                    // Cancel the untouched tail of the window.
                    for &skipped_id in &window[k..] {
                        if !cancelled[skipped_id] {
                            cancelled[skipped_id] = true;
                            finished += 1;
                        }
                    }

                    let err_msg = last_err.unwrap_or_else(|| "unknown".into());
                    let summary = format!("step {}/{}: {}", k, n, progress_error(&err_msg));
                    emit(
                        &event_tx,
                        EngineEvent::NodeFailed {
                            recipe: chore_recipe.clone(),
                            unit: window[k - 1],
                            node_name: chore_recipe.clone(),
                            elapsed: chore_elapsed,
                            error: summary.clone(),
                        },
                    );
                    failures.push((
                        window[k - 1],
                        chore_recipe.clone(),
                        format!("step {}/{}: {}", k, n, err_msg),
                    ));

                    // Cascade cancellation through any dependents of the
                    // failing step and the skipped tail.
                    for &id in &window[(k - 1)..] {
                        let dependents: Vec<usize> = dag.node(id).dependents().to_vec();
                        for dep_id in dependents {
                            cancel_subtree(
                                &dag,
                                dep_id,
                                &mut cancelled,
                                &event_tx,
                                &mut recipe_trackers,
                                &chore_recipe,
                                &mut blocked_results,
                            );
                        }
                    }
                }
            } else {
                // -------- LEGACY PATH: per-node interactive (unchanged) --------
                let id = interactive_queue.remove(0);
                if cancelled[id] {
                    finished += 1;
                    continue;
                }
                let node = dag.node(id);
                let work_node = node.payload();
                if let Some(payload @ WorkPayload::Interactive { cmd, line, .. }) =
                    &work_node.payload
                {
                    let recipe_name = work_node.recipe_name.clone();
                    let node_name = payload.display_name();
                    ensure_recipe_started(&mut recipe_trackers, &recipe_name, &event_tx);

                    // InteractiveStart is emitted BEFORE NodeStarted so the renderer can
                    // freeze/clear the progress bars before any repaint triggered by the
                    // node's arrival into the build state.
                    emit(
                        &event_tx,
                        EngineEvent::InteractiveStart {
                            recipe: recipe_name.clone(),
                            node_name: node_name.clone(),
                            chore_step_count: 0, // 0 = legacy non-chore single-line path
                        },
                    );
                    emit(
                        &event_tx,
                        EngineEvent::NodeStarted {
                            recipe: recipe_name.clone(),
                            unit: id,
                            node_name: node_name.clone(),
                            artifact: work_node.cache_meta.as_ref()
                                .and_then(|m| m.output_paths.first().map(std::path::PathBuf::from)),
                            fallback_label: node_name.clone(),
                            // Interactive payloads (@-shell) are never test steps,
                            // so default to Cooked.
                            kind: NodeKind::Cooked,
                            cause: None,
                            cache_key: node_cache_key(work_node),
                        },
                    );
                    let interactive_start = Instant::now();

                    // CS-0050: ensure parent dirs of declared cook-step outputs
                    // exist before the shell text runs. Interactive units today
                    // have `cache_meta == None` (the `interactive = true` flag is
                    // only set by `@`-prefixed shell steps which never declare
                    // outputs), but the call is uniform across dispatch paths so
                    // any future cook-style interactive variant inherits the
                    // contract.
                    // CS-0164 (COOK-387): spawn with the process-env subset,
                    // never the full config lookup map — a declared `var.*`
                    // value must not reach a child's environment. The chore
                    // window and the pool's execute_shell already obey this;
                    // this arm passed `env_vars` and leaked every declared
                    // variable into interactive children.
                    let result = match ensure_output_parent_dirs(work_node) {
                        Ok(()) => run_interactive_on_main(
                            cmd,
                            *line,
                            &work_node.working_dir,
                            &work_node.process_env_vars,
                            &pool.probe_value_store(),
                            &work_node.recipe_name,
                        ),
                        Err(e) => Err(e),
                    };
                    let interactive_elapsed = interactive_start.elapsed();
                    finished += 1;

                    // Terminal = no more queued interactives and this node has no
                    // (live) dependents, so after it completes the build will end.
                    let is_terminal = interactive_queue.is_empty()
                        && dag.node(id).dependents().iter().all(|&d| cancelled[d]);

                    let success = result.is_ok();
                    emit(
                        &event_tx,
                        EngineEvent::InteractiveEnd {
                            recipe: recipe_name.clone(),
                            node_name: node_name.clone(),
                            elapsed: interactive_elapsed,
                            success,
                            is_terminal,
                            failed_step: None,
                        },
                    );

                    if success {
                        emit(
                            &event_tx,
                            EngineEvent::NodeCompleted {
                                recipe: recipe_name.clone(),
                                unit: id,
                                node_name: node_name.clone(),
                                elapsed: interactive_elapsed,
                                // Interactive nodes are never test steps.
                                kind: NodeKind::Cooked,
                                cache_key: node_cache_key(work_node),
                            },
                        );

                        // Update cache if needed (C1: single-source publish path).
                        if let Some(meta) = &dag.node(id).payload().cache_meta {
                            if let Some(cm) = cache_managers.get(&dag.node(id).payload().recipe_name) {
                                let working_dir = dag.node(id).payload().working_dir.clone();
                                publish_completion(
                                    work_node,
                                    cm,
                                    meta,
                                    &working_dir,
                                    interactive_elapsed,
                                    &[],
                                    &pool.probe_value_store().for_recipe(&work_node.recipe_name),
                                    &cache_ctx,
                                    published,
                                    &[],
                                );
                            }
                        }

                        finish_recipe_node(
                            &mut recipe_trackers,
                            &recipe_name,
                            false,
                            false,
                            &event_tx,
                        );

                        let newly_ready = dag.complete(id);
                        for nid in newly_ready {
                            pending += process_ready(
                                &dag,
                                nid,
                                &pool,
                                &mut cancelled,
                                &mut finished,
                                &mut interactive_queue,
                                &event_tx,
                                &mut recipe_trackers,
                                &cache_managers,
                                &cache_ctx,
                                &mut failures,
                                &mut cached_test_results,
                                rerun_patterns,
                                &mut blocked_results,
                                probe_units_by_node,
                                published,
                                &mut backfill_ids,
                                &mut decided,
                            );
                        }
                    } else {
                        let err_msg = result.unwrap_err();
                        emit(
                            &event_tx,
                            EngineEvent::NodeFailed {
                                recipe: recipe_name.clone(),
                                unit: id,
                                node_name: node_name.clone(),
                                elapsed: interactive_elapsed,
                                error: progress_error(&err_msg),
                            },
                        );
                        failures.push((id, recipe_name.clone(), err_msg));
                        finish_recipe_node(
                            &mut recipe_trackers,
                            &recipe_name,
                            false,
                            true,
                            &event_tx,
                        );
                        for &dep_id in dag.node(id).dependents() {
                            cancel_subtree(
                                &dag,
                                dep_id,
                                &mut cancelled,
                                &event_tx,
                                &mut recipe_trackers,
                                &node_name,
                                &mut blocked_results,
                            );
                        }
                    }
                }
            }
        }

        // If nothing left, break.
        if pending == 0 && interactive_queue.is_empty() {
            break;
        }

        // Wait for pool results.
        if drained.is_empty() {
            drained.push_back(rx.recv().expect("worker channel closed unexpectedly"));
            while let Ok(r) = rx.try_recv() {
                drained.push_back(r);
            }
            // Publish the whole batch concurrently before any result is handled:
            // no unit's upload is in flight once its dependents are released.
            let batch: Vec<&cook_execute::WorkResult> = drained
                .iter()
                .filter(|r| {
                    let n = dag.node(r.id).payload();
                    r.success && n.cache_meta.is_some() && cache_managers.contains_key(&n.recipe_name)
                })
                .collect();
            for_each_bounded(&batch, |result| {
                let work_node = dag.node(result.id).payload();
                let (Some(meta), Some(cm)) = (&work_node.cache_meta, cache_managers.get(&work_node.recipe_name)) else {
                    return;
                };
                publish_completion(
                    work_node,
                    cm,
                    meta,
                    &work_node.working_dir,
                    result.duration,
                    &result.output_lines,
                    &pool.probe_value_store().for_recipe(&work_node.recipe_name),
                    &cache_ctx,
                    published,
                    &result.module_inputs,
                );
            });
        }
        let result = drained.pop_front().expect("drained is non-empty");
        pending -= 1;
        finished += 1;

        // G3/G5 (CS-0074, CS-0243): a result carrying probe output completes
        // the probe. Materialising the canonical local copy is
        // `cook_probe::eval::record` — the same call the no-worker paths at
        // dispatch make, so a probe's value reaches `.cook/probes/` by one
        // route however it was produced (COOK-359). What stays here is the
        // scheduler's share: populating the per-run store.
        if let Some(ref probe_out) = result.probe_output {
            if result.success {
                let working_dir = dag.node(result.id).payload().working_dir.clone();
                let recipe_name = &dag.node(result.id).payload().recipe_name;
                let qualified_key = cook_contracts::probe_key::qualify_for_recipe(recipe_name, &probe_out.key);
                let recorded = cook_probe::eval::record(
                    &probe_out.key,
                    &cook_probe::eval::EvalCtx {
                        working_dir: &working_dir,
                        project_root: Some(cache_ctx.project_root.as_path()),
                        declaring_prefix: qualified_key.import_prefix(),
                    },
                    &probe_out.bytes,
                );
                for w in &recorded.warnings {
                    tracing::warn!("{w}");
                }
            }
            // The per-run store is populated whether or not the unit succeeded,
            // matching the pre-existing G3 ordering.
            pool.probe_value_store()
                .for_recipe(&dag.node(result.id).payload().recipe_name)
                .insert(&probe_out.key, probe_out.bytes.clone());
        }

        let node = dag.node(result.id);
        let work_node = node.payload();
        let recipe_name = work_node.recipe_name.clone();

        if result.success {
            // Emit output lines.  Each captured line carries its fd-of-origin
            // (CS-0035) so the OutputLine event reflects stdout vs stderr
            // honestly instead of hardcoding stdout.
            for (stream, line) in output_event_lines(&result.output_lines) {
                emit(
                    &event_tx,
                    EngineEvent::OutputLine {
                        recipe: recipe_name.clone(),
                        unit: result.id,
                        node_name: result.node_name.clone(),
                        line,
                        stream,
                    },
                );
            }

            emit(
                &event_tx,
                EngineEvent::NodeCompleted {
                    recipe: recipe_name.clone(),
                    unit: result.id,
                    node_name: result.node_name.clone(),
                    // Real per-unit wall time measured by the worker around
                    // execution (queue wait excluded) — see
                    // `WorkResult::duration` in cook-execute/src/pool.rs.
                    elapsed: result.duration,
                    kind: node_kind_for_node(work_node),
                    cache_key: node_cache_key(work_node),
                },
            );

            finish_recipe_node(&mut recipe_trackers, &recipe_name, false, false, &event_tx);

            // CS-0191: a passing test's result is derived from the same
            // `WorkResult` every unit produces, plus the node's own reporting
            // identity. `TestOutput` used to carry a second copy of the run —
            // its streams, its duration, its exit status — built by executors
            // that existed only for tests.
            if let Some(test_name) = dag.node(result.id).payload().test_name.clone() {
                let node = dag.node(result.id).payload();
                let line_no = node.payload.as_ref().map(|p| p.line()).unwrap_or(0) as u32;
                let iteration_item_opt = node.member.clone();
                let stdout =
                    chunk_stream_text(&result.output_lines, cook_contracts::OutputStream::Stdout);
                let stderr =
                    chunk_stream_text(&result.output_lines, cook_contracts::OutputStream::Stderr);
                // Build the TestId in `<recipe>:<test_name>[<item>]` format so the
                // reporter can extract the recipe portion.
                let id_str = match &iteration_item_opt {
                    Some(item) if !item.is_empty() => {
                        format!("{}:{}[{}]", recipe_name, test_name, item)
                    }
                    _ => format!("{}:{}", recipe_name, test_name),
                };
                let id = crate::id::parse_test_id(&id_str);
                let namespace = crate::id::id_namespace(&id);
                let recipe = crate::id::id_recipe(&id);
                let duration = result.duration;
                emit(
                    &event_tx,
                    EngineEvent::TestPassed {
                        id: id.clone(),
                        duration,
                        cached: false,
                        // CS-0135 removed the modifier that set this; inversion
                        // is written into the body instead.
                        should_fail: false,
                        stdout: stdout.clone(),
                        stderr: stderr.clone(),
                        line: line_no,
                    },
                );
                test_results.push(crate::TestResult {
                    id,
                    namespace,
                    recipe,
                    name: test_name,
                    iteration_item: iteration_item_opt,
                    outcome: crate::TestOutcome::Passed,
                    duration,
                    from_cache: false,
                    stdout,
                    stderr,
                    // The unit's identity in the step index (§17.1.1.1). It was
                    // the ready-time content digest of a store that no longer
                    // exists; a reader asking "which record is this" now gets
                    // the same answer `cook why` prints.
                    fingerprint: node_cache_key(dag.node(result.id).payload()),
                    blocked_by: None,
                    should_fail: false,
                    timed_out: false,
                    line: line_no,
                    exit_code: result.exit_code,
                });
            }

            let newly_ready = dag.complete(result.id);
            let more = decide_ready(
                &dag, &newly_ready, &cancelled, &decided, &cache_managers, &cache_ctx, &pool.probe_value_store(), published,
            );
            decided.extend(more);
            for id in newly_ready {
                pending += process_ready(
                    &dag,
                    id,
                    &pool,
                    &mut cancelled,
                    &mut finished,
                    &mut interactive_queue,
                    &event_tx,
                    &mut recipe_trackers,
                    &cache_managers,
                    &cache_ctx,
                    &mut failures,
                    &mut cached_test_results,
                    rerun_patterns,
                    &mut blocked_results,
                    probe_units_by_node,
                    published,
                    &mut backfill_ids,
                    &mut decided,
                );
            }
        } else {
            // Emit output lines even on failure (CS-0035 — stream tagged).
            for (stream, line) in output_event_lines(&result.output_lines) {
                emit(
                    &event_tx,
                    EngineEvent::OutputLine {
                        recipe: recipe_name.clone(),
                        unit: result.id,
                        node_name: result.node_name.clone(),
                        line,
                        stream,
                    },
                );
            }

            // CS-0191: same derivation as the passing path, from the one
            // `WorkResult` and the node's reporting identity.
            //
            // `timed_out` no longer has a branch: CS-0135 removed the `timeout`
            // modifier, so the field arrived hardcoded at `u64::MAX` and the
            // kill loop that set this could not fire. `TestOutcome::TimedOut`
            // and `EngineEvent::TestTimedOut` survive as unreachable-by-
            // construction rather than being deleted here, because reinstating
            // a time bound is a language decision and not this ticket's.
            if let Some(test_name) = dag.node(result.id).payload().test_name.clone() {
                let node = dag.node(result.id).payload();
                let line_no = node.payload.as_ref().map(|p| p.line()).unwrap_or(0) as u32;
                let iteration_item_opt = node.member.clone();
                let stdout =
                    chunk_stream_text(&result.output_lines, cook_contracts::OutputStream::Stdout);
                let stderr =
                    chunk_stream_text(&result.output_lines, cook_contracts::OutputStream::Stderr);
                let id_str = match &iteration_item_opt {
                    Some(item) if !item.is_empty() => {
                        format!("{}:{}[{}]", recipe_name, test_name, item)
                    }
                    _ => format!("{}:{}", recipe_name, test_name),
                };
                let id = crate::id::parse_test_id(&id_str);
                let namespace = crate::id::id_namespace(&id);
                let recipe = crate::id::id_recipe(&id);
                let duration = result.duration;
                emit(
                    &event_tx,
                    EngineEvent::TestFailed {
                        id: id.clone(),
                        duration,
                        stdout: stdout.clone(),
                        stderr: stderr.clone(),
                        reason: crate::TestFailureReason::ExitStatusMismatch {
                            expected_success: true,
                            observed_success: false,
                            exit_code: result.exit_code,
                        },
                        line: line_no,
                    },
                );
                test_results.push(crate::TestResult {
                    id,
                    namespace,
                    recipe,
                    name: test_name,
                    iteration_item: iteration_item_opt,
                    outcome: crate::TestOutcome::Failed,
                    duration,
                    from_cache: false,
                    stdout,
                    stderr,
                    // Same identity a pass carries (see the field's rule on
                    // `TestResult`): the unit RAN, so it has a step-index
                    // key a JSON consumer can join to `cook why`. This was
                    // `None` on failure alone, undocumented (COOK-396).
                    fingerprint: node_cache_key(dag.node(result.id).payload()),
                    blocked_by: None,
                    should_fail: false,
                    timed_out: false,
                    line: line_no,
                    exit_code: result.exit_code,
                });
            }

            let err_msg = result
                .error
                .unwrap_or_else(|| "unknown error".to_string());

            // Test semantic failures (result.test_output.is_some()) stay "soft" in
            // the one sense that matters for exit accounting: the outcome is already
            // recorded in test_results as TestOutcome::Failed or TestOutcome::TimedOut
            // and drives the exit code through the test reporter, so it does NOT join
            // the hard `failures` list, which is for infrastructure errors (spawn
            // failures and the like).
            //
            // COOK-341: it is NOT soft for scheduling. A failed test cancels its
            // dependents exactly as a failed cook step does. Every other step kind
            // already worked this way — a failed `cook` emits `skipped
            // (upstream-failed)` for everything downstream — and the test kind's
            // exemption meant a dependent ran its body over a tree its own gate had
            // just rejected. `chore ship: checks` printed SHIPPED with `checks` red
            // and only then exited 1, which for a release chore means the tag is
            // already pushed by the time the failure is reported.
            //
            // Siblings are untouched, because a sibling is not a dependent: `cook
            // test` still runs and reports the whole suite rather than stopping at
            // the first red. Cancelled test units are reported as TestOutcome::Blocked
            // with `blocked_by` naming the cause — the outcome §17.4 rule 2 already
            // defines and forbids caching, previously reachable only when a *build*
            // dependency failed.
            //
            // Hard failures (test_output is None for a Test payload, or any non-Test
            // payload failure) go into `failures` as before and cancel dependents.
            let is_test_semantic_failure = dag.node(result.id).payload().is_test();
            if is_test_semantic_failure {
                // Soft failure: emit NodeFailed for observability but don't escalate.
                emit(
                    &event_tx,
                    EngineEvent::NodeFailed {
                        recipe: recipe_name.clone(),
                        unit: result.id,
                        node_name: result.node_name.clone(),
                        // Real per-unit wall time measured by the worker
                        // around execution (queue wait excluded) — see
                        // `WorkResult::duration` in cook-execute/src/pool.rs.
                        elapsed: result.duration,
                        error: progress_error(&err_msg),
                    },
                );
                finish_recipe_node(&mut recipe_trackers, &recipe_name, false, false, &event_tx);
                // COOK-341: cancel the dependent subtree before completing the node.
                // `cancel_subtree` marks each dependent in `cancelled`, which
                // `process_ready` consults, so the ordering matters: complete first
                // and a dependent could be dispatched in the same drain below.
                for &dep_id in dag.node(result.id).dependents() {
                    cancel_subtree(
                        &dag,
                        dep_id,
                        &mut cancelled,
                        &event_tx,
                        &mut recipe_trackers,
                        &result.node_name,
                        &mut blocked_results,
                    );
                }
                // Complete the node in the DAG so the drain proceeds; dependents
                // just cancelled are skipped by `process_ready`.
                let newly_ready = dag.complete(result.id);
                for id in newly_ready {
                    pending += process_ready(
                        &dag,
                        id,
                        &pool,
                        &mut cancelled,
                        &mut finished,
                        &mut interactive_queue,
                        &event_tx,
                        &mut recipe_trackers,
                        &cache_managers,
                        &cache_ctx,
                        &mut failures,
                        &mut cached_test_results,
                        rerun_patterns,
                        &mut blocked_results,
                        probe_units_by_node,
                        published,
                        &mut backfill_ids,
                        &mut decided,
                    );
                }
            } else {
                // Hard failure: infrastructure error.
                emit(
                    &event_tx,
                    EngineEvent::NodeFailed {
                        recipe: recipe_name.clone(),
                        unit: result.id,
                        node_name: result.node_name.clone(),
                        // Real per-unit wall time measured by the worker
                        // around execution (queue wait excluded) — see
                        // `WorkResult::duration` in cook-execute/src/pool.rs.
                        elapsed: result.duration,
                        error: progress_error(&err_msg),
                    },
                );

                failures.push((result.id, recipe_name.clone(), err_msg));
                finish_recipe_node(&mut recipe_trackers, &recipe_name, false, true, &event_tx);

                for &dep_id in dag.node(result.id).dependents() {
                    cancel_subtree(
                        &dag,
                        dep_id,
                        &mut cancelled,
                        &event_tx,
                        &mut recipe_trackers,
                        &result.node_name,
                        &mut blocked_results,
                    );
                }
            }
        }
    }

    // A decision no node consumed means `reaches_generic_cache_check` and
    // `process_ready`'s match disagree, and a check ran for a node it should not have.
    debug_assert!(decided.is_empty(), "cache decisions never consumed, for nodes {:?}", decided.keys().collect::<Vec<_>>());
    let probe_store = pool.probe_value_store();
    pool.shutdown();
    // Flush cache updates to disk
    flush_caches(cache_managers.values(), &published.flush_warned);

    // Backfill never writes the local index, so persisting first loses nothing
    // and a slow or interrupted remote cannot cost the run's records.
    let candidates: Vec<&WorkNode> = backfill_ids.iter().map(|&i| dag.node(i).payload()).collect();
    backfill_shared(&candidates, &cache_managers, &probe_store, &cache_ctx, published);

    if failures.is_empty() {
        // Merge cached_test_results (from test cache hits synthesized during
        // process_ready) with test_results (from actual executions).
        let mut all = cached_test_results.0;
        all.extend(test_results);
        // COOK-341: Blocked rows now also arise on this path. A failed test
        // cancels its dependents without joining the hard `failures` list, so
        // the run still returns Ok and these rows would otherwise be dropped —
        // the suite would report a dependent as neither run nor blocked, just
        // absent. Before COOK-341 `cancel_subtree` fired only for hard
        // failures, which always take the Err arm, so this was vacuously empty.
        all.extend(blocked_results.0);
        Ok(all)
    } else {
        // Build partial_test_results: everything accumulated so far (including
        // Blocked rows from cancel_subtree) so that run_for_test_inner can
        // return Ok with these rows instead of propagating the error.
        let mut partial = cached_test_results.0;
        partial.extend(test_results);
        partial.extend(blocked_results.0);
        Err(EngineError::TaskFailures {
            count: failures.len(),
            failures,
            partial_test_results: partial,
        })
    }
}

/// One run's counters, owned by the caller of `execute_dag` and read back once
/// the run is over; what a run says once is remembered here, not in a global.
#[derive(Default)]
pub struct Published {
    /// Units that began publishing (the CAS budget gate; see `RunResult::published_count`).
    pub count: AtomicU64,
    /// The invocation's failed-put record, shared with every other writer; told by its owner.
    pub failed: std::sync::Arc<cook_cache::cache_ctx::FailedPuts>,
    /// Whether the run has already said a recipe cache would not save.
    pub flush_warned: std::sync::atomic::AtomicBool,
    /// Caps the shared-store requests of the whole run: publish (batch, in-unit and backfill) and
    /// the cache lookups (the warm walk's manifest reads and restore burst, the parallel checks).
    pub(crate) gate: RequestGate,
}

/// Counts requests in flight; `enter` blocks while `MAX_IN_FLIGHT` are running. Leaf jobs only,
/// so a thread never holds a permit while waiting for another: a nested fan-out (one unit's
/// restore, [`cook_cache::Spread`]) adds threads only for permits `try_enter` finds free.
#[derive(Default)]
pub(crate) struct RequestGate {
    running: std::sync::Mutex<usize>,
    freed: std::sync::Condvar,
}

struct Permit<'a>(&'a RequestGate);

impl RequestGate {
    fn enter(&self) -> Permit<'_> {
        let mut n = self.running.lock().unwrap_or_else(|e| e.into_inner());
        while *n >= cook_cache::cloud_backend::MAX_IN_FLIGHT {
            n = self.freed.wait(n).unwrap_or_else(|e| e.into_inner());
        }
        *n += 1;
        Permit(self)
    }

    fn try_enter(&self) -> Option<Permit<'_>> {
        let mut n = self.running.lock().unwrap_or_else(|e| e.into_inner());
        (*n < cook_cache::cloud_backend::MAX_IN_FLIGHT).then(|| {
            *n += 1;
            Permit(self)
        })
    }
}

/// The calling thread works under whatever permit it already holds (none on the serial
/// path, as before); each helper runs under a permit taken without waiting.
impl cook_cache::Spread for RequestGate {
    fn spread(&self, n: usize, job: &(dyn Fn(usize) + Sync)) {
        let next = std::sync::atomic::AtomicUsize::new(0);
        let work = &|| loop {
            let i = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            if i >= n {
                break;
            }
            job(i);
        };
        std::thread::scope(|s| {
            for _ in 1..n {
                let Some(permit) = self.try_enter() else { break };
                s.spawn(move || {
                    let _permit = permit;
                    work();
                });
            }
            work();
        });
    }
}

impl Drop for Permit<'_> {
    fn drop(&mut self) {
        *self.0.running.lock().unwrap_or_else(|e| e.into_inner()) -= 1;
        self.0.freed.notify_one();
    }
}

/// Single-source completion, shared by both completion sites (the restored /
/// interactive path and the freshly-executed worker path). The two call sites
/// differ only in which node id sources `working_dir`. This records the unit
/// locally (the `StepEntry`, discovered inputs, empty-dir outputs) and then
/// hands the finished entry to `upload_completion`, the single writer to the
/// shared backend (artifact/depfile uploads, determinant manifest).
///
/// `working_dir` is the unit's resolved working directory; `meta` is the unit's
/// `CacheMeta`; `cm` is its recipe's cache manager; `probe_store` is the pool's
/// `ProbeValueStore`. Behaviour-preserving extraction of the two ~210-line
/// blocks (COOK-91 review C1).
fn publish_completion(
    unit: &WorkNode,
    cm: &ThreadSafeCacheManager,
    meta: &cook_contracts::CacheMeta,
    // CS-0186: the input set actually judged, when it is not the declared one.
    working_dir: &std::path::Path,
    duration: Duration,
    output_chunks: &[cook_contracts::OutputChunk],
    probe_store: &cook_probe::store::ProbeValueStore,
    cache_ctx: &CacheContext,
    published: &Published,
    // CS-0204: the module files this unit's Lua body loaded, as reported by
    // the VM that ran it. Empty for a unit that ran no Lua, and for the
    // interactive path (a spawned terminal session loads no module).
    module_paths: &[String],
) {
    // CS-0085 §17.6: expand any glob patterns in output_paths against the
    // unit's working directory before recording.
    let resolved_output_paths = resolve_output_paths(&meta.output_paths, working_dir);
    // CS-0119: directory-output orphans are handled by the build-owned pre-clean
    // that empties each declared `dir/` subtree immediately before the command
    // runs (see `execute_dag`), so by this point `resolved_output_paths` already
    // describes exactly what this invocation produced — no post-execute sweep is
    // needed here. Cache-hit reconciliation lives on the `RebuildResult::Skip`
    // path, which never reaches this publish function.
    // §17.1.1.2: the record holds the input set the unit was JUDGED against, so
    // this side resolves the declaration by the same call the check side used.
    // Resolved here rather than carried from the check because the check may
    // not have run at all — `--rerun` skips it — and because two resolutions of
    // one declaration that could disagree would report an input-set change on
    // every subsequent run.
    let judged_inputs =
        cook_cache::resolve_declared_inputs(&meta.inputs, &meta.consumes, working_dir);
    let mut meta_for_record = meta.clone();
    meta_for_record.output_paths = resolved_output_paths.clone();
    meta_for_record.inputs = judged_inputs
        .iter()
        .map(cook_contracts::cache::DeclaredInput::path)
        .collect();
    // COOK-161: fold the effective seal set's probe values into the persisted
    // key (the sealed probes have run by now — the unit depends on them).
    let seal_contrib = crate::seal::seal_contribution(&meta.seal_keys, probe_store);
    let identity = cook_contracts::cache::local_key::producing_identity(&meta.output_paths)
        .unwrap_or_else(|| meta.cache_key.split('@').next().unwrap_or(&meta.cache_key).to_string());
    let prior = cm.lookup_step(&meta.recipe_name, &meta.cache_key, &identity);
    let judged_refs: Vec<&str> = judged_inputs.iter().map(String::as_str).collect();
    let output_refs: Vec<&str> = resolved_output_paths.iter().map(String::as_str).collect();
    let (prior_result, _) = needs_rebuild_cook(
        prior.entry.as_ref(),
        &judged_refs,
        &output_refs,
        meta.command_hash,
        meta.env_contribution,
        seal_contrib,
        working_dir,
        None,
        meta.discovered_inputs.as_ref(),
        meta.record,
    );
    let observation_cause = match prior_result {
        RebuildResult::Rebuild(reason) => reason
            .cause_summary()
            .or_else(|| prior.env_moved_key.then(|| "env changed".to_string())),
        RebuildResult::Skip => None,
    };
    let mut step_entry = match cm.record_completion(
        &meta.recipe_name,
        &meta.cache_key,
        &meta_for_record,
        working_dir,
        seal_contrib,
        module_paths,
    ) {
        Ok(step_entry) => step_entry,
        Err(e) => {
            tracing::warn!(
                "cache: skipping record for {}::{}: {e}",
                meta.recipe_name,
                meta.cache_key
            );
            return;
        }
    };

    let output_log = cook_contracts::cache::observation::OutputLog::new(output_chunks.to_vec(), 0)
        .truncate_to(cache_ctx.cloud_config.observation_max_bytes());
    let observation_bytes = output_log.encode();
    step_entry.observed = Some(cook_contracts::cache::observation::Observation::new(
        duration.as_millis().min(u128::from(u64::MAX)) as u64,
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs(),
        observation_cause,
        if output_chunks.is_empty() {
            0
        } else {
            observation_bytes.len() as u64
        },
    ));
    cm.update_step(&meta.recipe_name, &meta.cache_key, step_entry.clone());

    // Post-execution augmentation: parse the just-written depfile and append
    // discovered FileRecords to step_entry.inputs, then persist the augmented
    // entry.
    if let Some(di) = &meta.discovered_inputs {
        let abs_depfile = working_dir.join(&di.from);
        let source_for_skip = judged_inputs.first().map(String::as_str).unwrap_or("");
        match cook_cache::parse_make_depfile(&abs_depfile, source_for_skip, working_dir) {
            Ok(discovered_paths) => {
                match cook_cache::collect_records(&discovered_paths, working_dir) {
                    Ok(records) => {
                        for rec in records {
                            step_entry.inputs.push(rec);
                        }
                        // clone: update_step takes ownership; step_entry is extended further and handed to upload_completion.
                        cm.update_step(&meta.recipe_name, &meta.cache_key, step_entry.clone());
                    }
                    Err(p) => {
                        tracing::warn!(
                            "discovered-inputs: failed to hash discovered path '{}'",
                            p
                        );
                    }
                }
            }
            Err(e) => {
                tracing::warn!(
                    "discovered-inputs: depfile parse failed for '{}': {e}",
                    di.from
                );
            }
        }
    }

    // COOK-180: record empty directories declared by `dir/` outputs so a cache
    // hit is byte-identical to a miss. resolve_output_paths only yields FILES
    // (glob expansion drops dirs), so genuinely-empty subdirectories under a
    // directory output would otherwise be lost.
    //
    // INDEX BOOKKEEPING: these dir records CANNOT go through record_completion —
    // its collect_records hashes file bytes and errors (UnreadableFile) on a
    // directory, which would abort the whole unit's record/publish. So we append
    // the dir FileRecords to step_entry.outputs directly (AFTER the file outputs
    // and the implicit depfile output that record_completion already appended)
    // and publish their artifacts at the matching trailing indices. The depfile
    // index is therefore unchanged. Restore alignment holds because a `dir/`
    // output makes the unit a terminal-output unit, and the cache-hit path
    // derives current_outputs straight from the persisted StepEntry.outputs — so
    // these appended (index, path) pairs are exactly what try_restore fetches.
    let empty_dir_paths = empty_dir_outputs(meta, working_dir);
    if !empty_dir_paths.is_empty() {
        for ed in &empty_dir_paths {
            let abs_ed = working_dir.join(ed);
            // Persist the dir as an implicit output so the cache-hit path (which
            // derives current_outputs from StepEntry.outputs for terminal-output
            // units) fetches it at this exact index. The hash is irrelevant for a
            // dir: restore_one's "dir" branch ignores the body/hash, and the
            // cloud_key keys on INPUT hashes only.
            step_entry.outputs.push(cook_cache::FileRecord {
                identity: None,
                path: ed.as_str().into(),
                mtime: cook_cache::stat_mtime(&abs_ed).unwrap_or(0),
                hash: 0,
            });
        }
        // Persist the augmented outputs so the restore path knows to fetch the
        // empty dirs at these indices.
        cm.update_step(&meta.recipe_name, &meta.cache_key, step_entry.clone());
    }

    upload_completion(
        unit,
        meta,
        &step_entry,
        &output_log,
        working_dir,
        seal_contrib,
        &judged_inputs,
        &resolved_output_paths,
        &empty_dir_paths,
        probe_store,
        cache_ctx,
        published,
    );
}

/// A cache hit of a shareable unit is a candidate for `backfill_shared`.
fn note_backfill(ids: &mut Vec<usize>, id: usize, node: &WorkNode, cache_ctx: &CacheContext) {
    if cache_ctx.publish_enabled && node.cache_meta.as_ref().is_some_and(|m| !m.sharing.is_local()) {
        ids.push(id);
    }
}

/// Publishes the recorded entry of every unit that hit the cache this run,
/// when the shared store lacks it: a local hit otherwise leaves a result
/// invisible to other checkouts. One presence query for the whole run. The
/// local tier keeps no output stream, so the log goes up empty with the
/// whole stream counted as truncated. The local entry is never rewritten.
fn backfill_shared(
    candidates: &[&WorkNode],
    cache_managers: &BTreeMap<String, Arc<ThreadSafeCacheManager>>,
    probe_store: &cook_probe::store::ProbeValueStore,
    cache_ctx: &CacheContext,
    published: &Published,
) {
    let mut found = Vec::new();
    for node in candidates {
        let (Some(meta), Some(cm)) =
            (node.cache_meta.as_ref(), cache_managers.get(&node.recipe_name))
        else {
            continue;
        };
        // Identity only feeds env-moved attribution, which the backfill does not use.
        let Some(entry) = cm.lookup_step(&meta.recipe_name, &meta.cache_key, &meta.cache_key).entry else {
            continue;
        };
        if entry.observed.is_none() {
            continue;
        }
        // Probe values are scoped per recipe, as at every other seal site.
        let probes = probe_store.for_recipe(&node.recipe_name);
        let seal = crate::seal::seal_contribution(&meta.seal_keys, &probes);
        let key = artifact_key(
            &entry_cloud_key(meta, &entry, seal),
            cook_cache::OBSERVATION_INDEX,
            cook_cache::OBSERVATION_PATH,
        );
        found.push((*node, meta, entry, seal, key, probes));
    }
    if found.is_empty() {
        return;
    }
    let keys: Vec<_> = found.iter().map(|f| f.4).collect();
    let present = match cache_ctx.backend.batch_query(&keys) {
        Ok(p) => p,
        Err(e) => {
            tracing::warn!("cache backfill: presence query failed: {e}");
            return;
        }
    };
    let mut ready = Vec::new();
    for (node, meta, entry, seal, key, probes) in found {
        if present.contains(&key) {
            continue;
        }
        let wd = &node.working_dir;
        let outputs = resolve_output_paths(&meta.output_paths, wd);
        let judged = cook_cache::resolve_declared_inputs(&meta.inputs, &meta.consumes, wd);
        let empty_dirs = empty_dir_outputs(meta, wd);
        let mut derived: Vec<&str> = outputs.iter().map(String::as_str).collect();
        if let Some(di) = &meta.discovered_inputs {
            derived.push(&di.from);
        }
        derived.extend(empty_dirs.iter().map(String::as_str));
        let recorded: Vec<&str> = entry.outputs.iter().map(|r| &*r.path).collect();
        if derived != recorded {
            tracing::warn!("cache backfill: {} skipped: declared outputs differ from the recorded entry", node.display_name());
            continue;
        }
        // Publication must not trust mtime (as needs_rebuild_cook does): these bytes go to
        // other machines under this key, so every recorded file is re-hashed. A later unit
        // may have rewritten one since the entry was recorded.
        let stale = entry
            .inputs
            .iter()
            .chain(&entry.module_inputs)
            .chain(entry.outputs.iter().filter(|r| r.hash != 0))
            .find(|r| cook_cache::record_file(&r.path, wd).is_none_or(|now| now.hash != r.hash));
        if let Some(r) = stale {
            tracing::warn!("cache backfill: {} skipped: {} changed since it was recorded", node.display_name(), r.path);
            continue;
        }
        let observed = entry.observed.as_ref().expect("filtered above");
        let log = cook_contracts::cache::observation::OutputLog::new(vec![], observed.log_bytes());
        ready.push((node, meta, entry, log, seal, judged, outputs, empty_dirs, probes));
    }
    for_each_bounded(&ready, |(node, meta, entry, log, seal, judged, outputs, empty_dirs, probes)| {
        upload_completion(node, meta, entry, log, &node.working_dir, *seal, judged, outputs, empty_dirs, probes, cache_ctx, published);
    });
}

/// Runs `f` over `items` on at most `MAX_IN_FLIGHT` threads and returns when all are done.
/// Nested uses multiply threads, not requests: those are capped by `Published::gate`.
fn for_each_bounded<T: Sync>(items: &[T], f: impl Fn(&T) + Sync) {
    if items.len() <= 1 {
        items.iter().for_each(f);
        return;
    }
    let next = std::sync::atomic::AtomicUsize::new(0);
    std::thread::scope(|s| {
        for _ in 0..items.len().min(cook_cache::cloud_backend::MAX_IN_FLIGHT) {
            s.spawn(|| {
                while let Some(item) = items.get(next.fetch_add(1, Ordering::Relaxed)) {
                    f(item);
                }
            });
        }
    });
}

/// The empty directories under a unit's `dir/` outputs, sorted and deduped.
/// Single-source for the fresh-run record and for any caller holding only a
/// recorded entry.
fn empty_dir_outputs(
    meta: &cook_contracts::CacheMeta,
    working_dir: &std::path::Path,
) -> Vec<String> {
    let mut empty_dir_paths: Vec<String> = Vec::new();
    for entry in &meta.output_paths {
        if let Some(root) = entry.strip_suffix('/') {
            for ed in cook_cache::empty_dirs_under(working_dir, root) {
                empty_dir_paths.push(ed);
            }
        }
    }
    empty_dir_paths.sort();
    empty_dir_paths.dedup();
    empty_dir_paths
}

/// The cloud key (spec §5.3) `meta`'s unit composes over `sorted_hashes`: the
/// one place a `CacheMeta` becomes `CloudKeyInputs`, so every key folds the
/// same declaration — the output paths as `CacheMeta` records them (unit-relative, CS-0278).
pub(crate) fn meta_cloud_key(
    meta: &cook_contracts::CacheMeta,
    seal_contribution: u64,
    sorted_hashes: &[u64],
) -> [u8; 32] {
    let namespace = recipe_namespace(&meta.project_id, &meta.cookfile_path, &meta.recipe_name);
    let declared: Vec<&str> = meta.output_paths.iter().map(String::as_str).collect();
    cloud_key(&CloudKeyInputs {
        schema_version: CACHE_VERSION,
        recipe_namespace: &namespace,
        command_hash: meta.command_hash,
        env_contribution: meta.env_contribution,
        seal_contribution,
        declared_outputs: &declared,
        sorted_input_content_hashes: sorted_hashes,
    })
}

/// The cloud key (spec §5.3) a unit's finished `StepEntry` is published under.
/// Single-source for the fresh-run upload and for any caller holding only a
/// recorded entry.
fn entry_cloud_key(
    meta: &cook_contracts::CacheMeta,
    entry: &cook_cache::StepEntry,
    seal_contribution: u64,
) -> [u8; 32] {
    // Compute cloud_key for this unit (spec §5.3).
    //
    // CS-0204: the module records join the declared and depfile-discovered
    // ones. This is the half that stops a poisoned entry escaping the machine
    // that made it — the local index would catch a module edit on its own, but
    // the shared store is addressed by this key alone, so two machines whose
    // modules differ must not compose the same one.
    let mut sorted_hashes: Vec<u64> = entry
        .inputs
        .iter()
        .chain(entry.module_inputs.iter())
        .map(|fr| fr.hash)
        .collect();
    sorted_hashes.sort();
    meta_cloud_key(meta, seal_contribution, &sorted_hashes)
}

/// The output log a replay of a hit presents: the one published under the
/// entry's key, or, when the store holds none (a publish-off or `local`
/// record, an evicted log), an empty log eliding every byte the observation
/// recorded. Absence is never replayed as "printed nothing" unless the
/// observation says nothing was printed (§{exec.cache.observation}).
fn replayed_log(
    meta: &cook_contracts::CacheMeta,
    entry: &cook_cache::StepEntry,
    seal_contribution: u64,
    cache_ctx: &CacheContext,
) -> cook_contracts::cache::observation::OutputLog {
    let key = entry_cloud_key(meta, entry, seal_contribution);
    cook_cache::fetch_observation(cache_ctx.backend.as_ref(), &key).unwrap_or_else(|| {
        cook_contracts::cache::observation::OutputLog::new(
            vec![],
            entry.observed.as_ref().map_or(0, |o| o.log_bytes()),
        )
    })
}

/// Everything that writes a unit's artifacts and manifests to the shared
/// store, from a finished `StepEntry` (inputs incl. depfile-discovered, module
/// inputs, outputs incl. the implicit depfile output and trailing empty-dir
/// records, observation). Gated by the unit's sharing and the run's publish
/// mode; a no-op when either forbids it.
///
/// A unit's artifact puts all run; if any fails, nothing is published past them:
/// not the observation (the backfill's presence key) nor the manifest. The first
/// failed unit of a run is named in full; the rest are counted for the summary
/// `execute_dag` prints at the end.
#[allow(clippy::too_many_arguments)]
fn upload_completion(
    unit: &WorkNode,
    meta: &cook_contracts::CacheMeta,
    entry: &cook_cache::StepEntry,
    output_log: &cook_contracts::cache::observation::OutputLog,
    working_dir: &std::path::Path,
    seal_contrib: u64,
    judged_inputs: &[String],
    resolved_output_paths: &[String],
    empty_dir_paths: &[String],
    probe_store: &cook_probe::store::ProbeValueStore,
    cache_ctx: &CacheContext,
    published: &Published,
) {
    let outcome = (|| -> Result<(), String> {
        // COOK-162 §3: `local` units never publish to the shared store.
        // COOK-168: publish-off / read-only client mode suppresses ALL uploads
        // globally; fetch-by-key is unaffected.
        if meta.sharing.is_local() || !cache_ctx.publish_enabled {
            return Ok(());
        }
        let cloud_k = entry_cloud_key(meta, entry, seal_contrib);
        let recipe_namespace =
            recipe_namespace(&meta.project_id, &meta.cookfile_path, &meta.recipe_name);
        let recipe_namespace = &recipe_namespace;
        let observation_bytes = output_log.encode();
        // Coarse zero / non-zero gate for the end-of-run CAS budget check: this
        // unit is about to write at least a determinant manifest to the store.
        published.count.fetch_add(1, Ordering::Relaxed);

        // The data artifacts go up concurrently (bounded); the observation and the
        // manifest follow only once every one of them has landed. Each job returns
        // its own error text; the first by position wins.
        let mut jobs: Vec<Box<dyn Fn() -> Result<(), String> + Send + Sync + '_>> = Vec::new();

        // Upload one artifact per declared output (2026-05-02 addendum spec §5.1).
        // Each artifact is keyed by artifact_key(cloud_key, idx, path) so a future
        // cache hit can restore them all independently.
        // CS-0085: iterate the resolved (glob-expanded) list.
        for (out_idx, output_path) in resolved_output_paths.iter().enumerate() {
            jobs.push(Box::new(move || {
            let abs_output = working_dir.join(output_path);
            // COOK-180: classify each output via symlink_metadata (does NOT follow
            // links) so per-file fidelity round-trips: a regular file stores its real
            // bytes + mode; a symlink stores no content, just kind+target; a dir
            // stores an empty marker. The restore side (restore_one) dispatches on
            // `kind`, so the empty body for symlink/dir kinds is intentional.
            let lstat = match std::fs::symlink_metadata(&abs_output) {
                Ok(m) => m,
                Err(_) => return Ok(()),
            };
            let ft = lstat.file_type();
            #[cfg(unix)]
            let mode = std::os::unix::fs::PermissionsExt::mode(&lstat.permissions());
            #[cfg(not(unix))]
            let mode = 0o644u32;
            // The body is a reader, not a buffer: an output can be larger than RAM,
            // and `put` streams.
            let (mut body, kind, target): (Box<dyn std::io::Read>, Option<String>, Option<String>) = if ft.is_symlink() {
                let t = std::fs::read_link(&abs_output)
                    .ok()
                    .and_then(|p| p.to_str().map(String::from));
                // A symlink whose target isn't valid UTF-8 can't be recorded — skip it.
                match t {
                    Some(t) => (
                        Box::new(std::io::empty()),
                        Some(artifact_kind::SYMLINK.to_string()),
                        Some(t),
                    ),
                    None => return Ok(()),
                }
            } else if ft.is_dir() {
                (Box::new(std::io::empty()), Some(artifact_kind::DIR.to_string()), None)
            } else {
                match std::fs::File::open(&abs_output) {
                    Ok(f) => (Box::new(f), None, None),
                    Err(_) => return Ok(()),
                }
            };
            let artifact_k = artifact_key(&cloud_k, out_idx as u32, output_path);
            let mut artifact_meta = ArtifactMeta {
                recipe_namespace: recipe_namespace.clone(),
                command_hash: meta.command_hash,
                env_contribution: meta.env_contribution,
                seal_contribution: seal_contrib,
                schema_version: CACHE_VERSION,
                size_bytes: if ft.is_file() { lstat.len() } else { 0 },
                tags: std::collections::BTreeSet::new(),
                consulted_env_keys: meta.consulted_env.keys().cloned().collect(),
                output_index: out_idx as u32,
                output_path: output_path.clone(),
                // CS-0054: stamped by the backend on put.
                content_hash: ArtifactMeta::zero_content_hash(),
                kind,
                mode,
                target,
            };
            if let Err(e) = cache_ctx.backend.put(&artifact_k, &mut *body, &mut artifact_meta) {
                return Err(format!("output {output_path}: {e}"));
            }
            Ok(())
            }));
        }

        // Upload the depfile as an implicit artifact at index outputs.len() so a
        // future restore can pull it back.
        // CS-0085: depfile_idx uses the resolved count to match the index
        // record_completion appended it at.
        if let Some(di) = &meta.discovered_inputs {
            let depfile_idx = resolved_output_paths.len() as u32;
            let abs_depfile = working_dir.join(&di.from);
            jobs.push(Box::new(move || {
            match std::fs::read(&abs_depfile) {
                Ok(bytes) => {
                    let artifact_k = artifact_key(&cloud_k, depfile_idx, &di.from);
                    let mut artifact_meta = ArtifactMeta {
                        recipe_namespace: recipe_namespace.clone(),
                        command_hash: meta.command_hash,
                        env_contribution: meta.env_contribution,
                        seal_contribution: seal_contrib,
                        schema_version: CACHE_VERSION,
                        size_bytes: bytes.len() as u64,
                        tags: std::collections::BTreeSet::new(),
                        consulted_env_keys: meta.consulted_env.keys().cloned().collect(),
                        output_index: depfile_idx,
                        output_path: di.from.clone(),
                        // CS-0054: stamped by the backend on put.
                        content_hash: ArtifactMeta::zero_content_hash(),
                        kind: None,
                        mode: ArtifactMeta::default_mode(),
                        target: None,
                    };
                    if let Err(e) = cook_cache::backend::put_bytes(
                        cache_ctx.backend.as_ref(),
                        &artifact_k,
                        &bytes,
                        &mut artifact_meta,
                    ) {
                        return Err(format!("depfile {}: {e}", di.from));
                    }
                }
                Err(e) => {
                    tracing::warn!(
                        "discovered-inputs: depfile '{}' not found after execution: {e}",
                        di.from
                    );
                }
            }
            Ok(())
            }));

            // COOK-177: publish the discovered-input PATH LIST under a DECLARED-inputs-only
            // key so a cold consumer can recover the full key without having a depfile.
            // SOUND: every listed path's content is folded into the full key, so a stale
            // manifest can only cause a safe miss, never a wrong hit. This artifact is NOT
            // recorded in entry.outputs — it is fetched out-of-band on the cold path.
            let declared_refs: Vec<&str> =
                judged_inputs.iter().map(|s| s.as_str()).collect();
            if let Some(declared_hashes) =
                cook_cache::hash_input_paths(&declared_refs, working_dir)
            {
                let declared_key = meta_cloud_key(meta, seal_contrib, &declared_hashes);
                // Parse the discovered relative paths the SAME way the warm path does.
                let source_for_skip =
                    judged_inputs.first().map(String::as_str).unwrap_or("");
                let discovered_paths: Vec<String> = cook_cache::parse_make_depfile(
                    &working_dir.join(&di.from),
                    source_for_skip,
                    working_dir,
                )
                .unwrap_or_default();
                let json = serde_json::to_vec(&discovered_paths).unwrap_or_default();
                jobs.push(Box::new(move || {
                let manifest_k = artifact_key(
                    &declared_key,
                    cook_cache::DISCOVERED_INPUTS_MANIFEST_INDEX,
                    cook_cache::DISCOVERED_INPUTS_MANIFEST_PATH,
                );
                let mut manifest_meta = ArtifactMeta {
                    recipe_namespace: recipe_namespace.clone(),
                    command_hash: meta.command_hash,
                    env_contribution: meta.env_contribution,
                    seal_contribution: seal_contrib,
                    schema_version: CACHE_VERSION,
                    size_bytes: json.len() as u64,
                    tags: std::collections::BTreeSet::new(),
                    consulted_env_keys: meta.consulted_env.keys().cloned().collect(),
                    output_index: cook_cache::DISCOVERED_INPUTS_MANIFEST_INDEX,
                    output_path: cook_cache::DISCOVERED_INPUTS_MANIFEST_PATH
                        .to_string(),
                    // CS-0054: stamped by the backend on put.
                    content_hash: ArtifactMeta::zero_content_hash(),
                    kind: Some(artifact_kind::DISCOVERED_INPUTS.to_string()),
                    mode: 0o644,
                    target: None,
                };
                if let Err(e) = cook_cache::backend::put_bytes(
                    cache_ctx.backend.as_ref(),
                    &manifest_k,
                    &json,
                    &mut manifest_meta,
                ) {
                    return Err(format!("discovered-inputs manifest: {e}"));
                }
                Ok(())
                }));

                // COOK-278: additionally maintain the multi-set manifest under
                // its own reserved key. The single-set artifact above is
                // last-writer-wins, so an edit that changes the discovered SET
                // erases the older set and breaks revert-restore; this one
                // accumulates every distinct set seen for the declared key
                // (newest first, capped). The v1 artifact keeps being written
                // so pre-COOK-278 binaries sharing the store lose nothing.
                let discovered_paths = discovered_paths.clone();
                jobs.push(Box::new(move || {
                let mut sets = cook_cache::read_discovered_input_sets(
                    cache_ctx.backend.as_ref(),
                    &declared_key,
                );
                sets.retain(|s| *s != discovered_paths);
                sets.insert(0, discovered_paths.clone());
                sets.truncate(cook_cache::DISCOVERED_INPUT_SETS_CAP);
                let sets_json = serde_json::to_vec(&sets).unwrap_or_default();
                let sets_k = artifact_key(
                    &declared_key,
                    cook_cache::DISCOVERED_INPUT_SETS_INDEX,
                    cook_cache::DISCOVERED_INPUT_SETS_PATH,
                );
                let mut sets_meta = ArtifactMeta {
                    recipe_namespace: recipe_namespace.clone(),
                    command_hash: meta.command_hash,
                    env_contribution: meta.env_contribution,
                    seal_contribution: seal_contrib,
                    schema_version: CACHE_VERSION,
                    size_bytes: sets_json.len() as u64,
                    tags: std::collections::BTreeSet::new(),
                    consulted_env_keys: meta.consulted_env.keys().cloned().collect(),
                    output_index: cook_cache::DISCOVERED_INPUT_SETS_INDEX,
                    output_path: cook_cache::DISCOVERED_INPUT_SETS_PATH.to_string(),
                    // CS-0054: stamped by the backend on put.
                    content_hash: ArtifactMeta::zero_content_hash(),
                    kind: Some(artifact_kind::DISCOVERED_INPUT_SETS.to_string()),
                    mode: 0o644,
                    target: None,
                };
                if let Err(e) = cook_cache::backend::put_bytes(
                    cache_ctx.backend.as_ref(),
                    &sets_k,
                    &sets_json,
                    &mut sets_meta,
                ) {
                    return Err(format!("discovered-input sets manifest: {e}"));
                }
                Ok(())
                }));
            }
        }

        // CS-0204: the module path list, under the DECLARED-inputs-only key, so a
        // cold consumer on another machine can reconstruct the full key this unit
        // just published under. Same two-level shape and same soundness argument
        // as COOK-177/278 above: every listed path's CONTENT is folded into the
        // key it composes, so a manifest that no longer describes the reader's
        // tree can only cause a safe MISS.
        //
        // Written only when the unit loaded something, so a store full of shell
        // units gains no artifacts and a cold fetch for one consults nothing.
        if !entry.module_inputs.is_empty() {
            let declared_refs: Vec<&str> = judged_inputs.iter().map(|s| s.as_str()).collect();
            if let Some(declared_hashes) =
                cook_cache::hash_input_paths(&declared_refs, working_dir)
            {
                let declared_key = meta_cloud_key(meta, seal_contrib, &declared_hashes);
                jobs.push(Box::new(move || {
                let observed: Vec<String> = entry
                    .module_inputs
                    .iter()
                    .map(|r| r.path.to_string())
                    .collect();
                let existing =
                    cook_cache::read_module_input_sets(cache_ctx.backend.as_ref(), &declared_key);
                // Merge and wire form are both the shared law, so the probe store
                // and this one cannot drift on what "newest first, deduplicated,
                // capped" means or on how it is written down.
                let sets = cook_cache::merge_path_set(&existing, &observed);
                let sets_json = cook_cache::encode_path_sets(&sets);
                let sets_k = artifact_key(
                    &declared_key,
                    cook_cache::MODULE_INPUT_SETS_INDEX,
                    cook_cache::MODULE_INPUT_SETS_PATH,
                );
                let mut sets_meta = ArtifactMeta {
                    recipe_namespace: recipe_namespace.clone(),
                    command_hash: meta.command_hash,
                    env_contribution: meta.env_contribution,
                    seal_contribution: seal_contrib,
                    schema_version: CACHE_VERSION,
                    size_bytes: sets_json.len() as u64,
                    tags: std::collections::BTreeSet::new(),
                    consulted_env_keys: meta.consulted_env.keys().cloned().collect(),
                    output_index: cook_cache::MODULE_INPUT_SETS_INDEX,
                    output_path: cook_cache::MODULE_INPUT_SETS_PATH.to_string(),
                    // CS-0054: stamped by the backend on put.
                    content_hash: ArtifactMeta::zero_content_hash(),
                    kind: Some(artifact_kind::MODULE_INPUT_SETS.to_string()),
                    mode: 0o644,
                    target: None,
                };
                if let Err(e) = cook_cache::backend::put_bytes(
                    cache_ctx.backend.as_ref(),
                    &sets_k,
                    &sets_json,
                    &mut sets_meta,
                ) {
                    return Err(format!("module-inputs manifest: {e}"));
                }
                Ok(())
                }));
            }
        }

        // The empty directories `dir/` outputs declared were appended to
        // `entry.outputs` after the file outputs and the implicit depfile output, so
        // their artifacts sit at the trailing indices.
        let first_idx = entry.outputs.len() - empty_dir_paths.len();
        for (i, ed) in empty_dir_paths.iter().enumerate() {
            let next_idx = (first_idx + i) as u32;
            jobs.push(Box::new(move || {
            let abs_ed = working_dir.join(ed);
            #[cfg(unix)]
            let mode = std::fs::symlink_metadata(&abs_ed)
                .ok()
                .map(|m| std::os::unix::fs::PermissionsExt::mode(&m.permissions()))
                .unwrap_or(0o755);
            #[cfg(not(unix))]
            let mode = 0o755u32;
            let artifact_k = artifact_key(&cloud_k, next_idx, ed);
            let mut artifact_meta = ArtifactMeta {
                recipe_namespace: recipe_namespace.clone(),
                command_hash: meta.command_hash,
                env_contribution: meta.env_contribution,
                seal_contribution: seal_contrib,
                schema_version: CACHE_VERSION,
                size_bytes: 0,
                tags: std::collections::BTreeSet::new(),
                consulted_env_keys: meta.consulted_env.keys().cloned().collect(),
                output_index: next_idx,
                output_path: ed.clone(),
                // CS-0054: stamped by the backend on put.
                content_hash: ArtifactMeta::zero_content_hash(),
                kind: Some(artifact_kind::DIR.to_string()),
                mode,
                target: None,
            };
            if let Err(e) = cook_cache::backend::put_bytes(
                cache_ctx.backend.as_ref(),
                &artifact_k,
                b"",
                &mut artifact_meta,
            ) {
                return Err(format!("empty dir {ed}: {e}"));
            }
            Ok(())
            }));
        }

        let errors = std::sync::Mutex::new(Vec::new());
        for_each_bounded(&jobs.iter().enumerate().collect::<Vec<_>>(), |(i, job)| {
            let _permit = published.gate.enter();
            if let Err(e) = job() {
                errors.lock().unwrap().push((*i, e));
            }
        });
        if let Some((_, e)) = errors.into_inner().unwrap().into_iter().min_by_key(|(i, _)| *i) {
            return Err(e);
        }

        // Last of the artifacts: the backfill uses this one as its presence key, so it
        // must imply the rest of the upload landed.
        let observation_k = artifact_key(
            &cloud_k,
            cook_cache::OBSERVATION_INDEX,
            cook_cache::OBSERVATION_PATH,
        );
        let mut observation_meta = ArtifactMeta {
            recipe_namespace: recipe_namespace.clone(),
            command_hash: meta.command_hash,
            env_contribution: meta.env_contribution,
            seal_contribution: seal_contrib,
            schema_version: CACHE_VERSION,
            size_bytes: observation_bytes.len() as u64,
            tags: std::collections::BTreeSet::new(),
            consulted_env_keys: meta.consulted_env.keys().cloned().collect(),
            output_index: cook_cache::OBSERVATION_INDEX,
            output_path: cook_cache::OBSERVATION_PATH.to_string(),
            content_hash: ArtifactMeta::zero_content_hash(),
            kind: Some(artifact_kind::OBSERVATION.to_string()),
            mode: ArtifactMeta::default_mode(),
            target: None,
        };
        let permit = published.gate.enter();
        if let Err(e) = cook_cache::backend::put_bytes(
            cache_ctx.backend.as_ref(),
            &observation_k,
            &observation_bytes,
            &mut observation_meta,
        ) {
            // A refused stream must not be paired with this run's scalars: keep both from one run.
            return Err(format!("observation: {e}"));
        }
        drop(permit);

        // COOK-166: persist the producer determinant manifest alongside the shared
        // artifacts, keyed by the unit's cloud_key K. `local` units skip this
        // (the early return above).
        let mut manifest = build_determinant_manifest(
            CACHE_VERSION,
            recipe_namespace,
            &cloud_k,
            meta.command_hash,
            meta.env_contribution,
            seal_contrib,
            &entry.inputs,
            &entry.outputs,
            resolved_output_paths,
            empty_dir_paths,
            &meta.consulted_env,
            &meta.seal_keys,
            probe_store,
        );
        manifest.observation = entry.observed.clone();
        let _permit = published.gate.enter();
        if let Err(e) = cache_ctx.backend.as_ref().put_manifest(&cloud_k, &manifest) {
            return Err(format!("determinant manifest: {e}"));
        }
        Ok(())
    })();
    if let Err(e) = outcome {
        published.failed.record("unit(s)", &unit.display_name(), &e);
    }
}
/// COOK-166: build the producer determinant manifest from the resolved values
/// the publish site already holds. `key` is the unit's `cloud_key` (K). The
/// `inputs` slice is `entry.inputs` (post depfile-discovery augmentation);
/// `sealed` probe values are read from the `ProbeValueStore` for each key in
/// the effective seal set, decoded as UTF-8 canonical JSON (lossy decode guards
/// the theoretically-impossible non-UTF-8 case — probe values are canonical JSON).
#[allow(clippy::too_many_arguments)]
fn build_determinant_manifest(
    schema_version: u32,
    recipe_namespace: &str,
    key: &[u8; 32],
    command_hash: u64,
    env_contribution: u64,
    seal_contribution: u64,
    inputs: &[cook_cache::FileRecord],
    outputs: &[cook_cache::FileRecord],
    output_paths: &[String],
    empty_dir_outputs: &[String],
    consulted_env: &std::collections::BTreeMap<String, String>,
    seal_keys: &std::collections::BTreeSet<cook_contracts::probe_key::LocalProbeKey>,
    probe_store: &cook_probe::store::ProbeValueStore,
) -> DeterminantManifest {
    let inputs_map: std::collections::BTreeMap<String, u64> =
        inputs.iter().map(|fr| (fr.path.to_string(), fr.hash)).collect();
    // C2: single-source the sealed-probe resolution (absent → empty string)
    // so producer and `cook why` consumer cannot drift.
    let sealed_probes = crate::seal::resolve_sealed_probes(seal_keys, probe_store);
    DeterminantManifest {
        schema_version,
        recipe_namespace: recipe_namespace.to_string(),
        key: hex::encode(key),
        command_hash,
        env_contribution,
        seal_contribution,
        inputs: inputs_map,
        output_hashes: outputs.iter().map(|fr| (fr.path.to_string(), fr.hash)).collect(),
        output_paths: output_paths.to_vec(),
        empty_dir_outputs: empty_dir_outputs.to_vec(),
        consulted_env: consulted_env.clone(),
        sealed_probes,
        observation: None,
    }
}

#[cfg(test)]
#[path = "tests/executor_tests.rs"]
mod tests;
