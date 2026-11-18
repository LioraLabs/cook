use std::collections::BTreeMap;
use std::path::Path;

use cook_contracts::cache::cas::artifact_kind;
use cook_contracts::cache::record::{determinant_drift, DeterminantDrift, Determinants};

use cook_contracts::cache::step::{FileRecord, StepEntry, CACHE_VERSION};
use cook_contracts::hash_str;

/// COOK-360: the judge half of observe / judge / repair reports which
/// determinant moved; this crate's callers speak in rebuild reasons.
fn drift_reason(drift: DeterminantDrift) -> RebuildReason {
    match drift {
        DeterminantDrift::CommandHash => RebuildReason::CommandHashChanged,
        DeterminantDrift::Env => RebuildReason::EnvChanged,
        DeterminantDrift::Seal => RebuildReason::SealChanged,
    }
}

/// Hash of an empty file. Empty files are treated as signals (marker files)
/// where mtime changes always trigger rebuilds, even if content is unchanged.
fn empty_hash() -> u64 {
    xxhash_rust::xxh3::xxh3_64(b"")
}

/// Get mtime as epoch milliseconds. Returns None if file doesn't exist.
/// Uses millisecond resolution to catch rapid modifications.
pub fn stat_mtime(path: &Path) -> Option<u64> {
    crate::statmemo::observe_file(path).map(|o| o.mtime)
}

/// Hash file contents with xxh3_64. Returns None if file can't be read.
///
/// COOK-414: this is one of cook-cache's two file hashes, and the crate's
/// most-used verb. It answers LOCAL CONTENT IDENTITY: what a `FileRecord`
/// carries, what the local cache key folds, what `cook why` compares. The other
/// is [`crate::probe::hash_file_sha256`], the SHA-256 identity that leaves the
/// machine in a probe's observed value or a cloud key. Both are pinned to
/// golden vectors; changing what either computes is a cache-invalidating
/// decision, not a refactor.
///
/// Streams through [`hash_reader`]: an output can be larger than RAM, and this
/// is what `cook why` and `cook cache verify` call on every one of them.
pub fn hash_file(path: &Path) -> Option<u64> {
    hash_reader(&mut std::fs::File::open(path).ok()?)
}

/// Streaming twin of [`hash_file`]: same algorithm over bytes arriving from a
/// reader rather than a path. Returns None if the stream errors mid-read.
///
/// CS-0173: `cook why` predicts a not-yet-restored output's content hash by
/// hashing the shared store's artifact stream as it drains it. That prediction
/// is only sound while this function and `hash_file` agree byte-for-byte on
/// the same content, which is why they live together: a change to one that
/// missed the other would not fail to compile, it would silently mispredict
/// every downstream key.
pub fn hash_reader(r: &mut dyn std::io::Read) -> Option<u64> {
    let mut hasher = xxhash_rust::xxh3::Xxh3::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        match r.read(&mut buf) {
            Ok(0) => return Some(hasher.digest()),
            Ok(n) => hasher.update(&buf[..n]),
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(_) => return None,
        }
    }
}

/// Hash a sorted env var map into a single u64.
pub fn hash_env(env: &BTreeMap<String, String>) -> u64 {
    let combined: String = env
        .iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join("\n");
    hash_str(&combined)
}

#[derive(Debug, PartialEq)]
pub enum RebuildResult {
    Skip,
    Rebuild(RebuildReason),
}

#[derive(Debug, PartialEq)]
pub enum RebuildReason {
    NoCacheEntry,
    CommandHashChanged,
    EnvChanged,
    SealChanged,
    OutputMissing,
    OutputChanged,
    /// COOK-276: the full recorded-vs-current input diff, computed at miss
    /// time (both sides are already in hand — no extra hashing on hits).
    /// All three lists empty means the sets are equal but ordered
    /// differently (a reorder still misses the key).
    InputsChanged {
        /// Paths present in both sets whose content differs (or that can no
        /// longer be read).
        changed: Vec<String>,
        /// Paths in the current set but not the recorded one.
        added: Vec<String>,
        /// Paths in the recorded set but not the current one.
        removed: Vec<String>,
    },
    /// CS-0204: a module the unit's Lua body loaded has changed content or is
    /// gone. Kept apart from `InputsChanged` because it answers a different
    /// question for the author — nothing they declared moved; the CODE their
    /// body ran did — and because `cook why` had no way at all to say so.
    ModulesChanged {
        /// Recorded module paths whose content differs, or that can no longer
        /// be read.
        changed: Vec<String>,
    },
}

impl RebuildReason {
    /// One-line human cause fragment for build-output attribution (COOK-276):
    /// `input changed: <path> (+N more)`, `env changed`, … Returns `None` for
    /// `NoCacheEntry` — a cold unit is not a *re*-run and gets no attribution.
    pub fn cause_summary(&self) -> Option<String> {
        fn capped(kind: &str, paths: &[String], extra: usize) -> String {
            let more = paths.len() + extra - 1;
            if more > 0 {
                format!("input {kind}: {} (+{more} more)", paths[0])
            } else {
                format!("input {kind}: {}", paths[0])
            }
        }
        match self {
            RebuildReason::NoCacheEntry => None,
            RebuildReason::CommandHashChanged => Some("command changed".into()),
            RebuildReason::EnvChanged => Some("env changed".into()),
            RebuildReason::SealChanged => Some("seal changed".into()),
            RebuildReason::OutputMissing => Some("output missing (not restorable)".into()),
            RebuildReason::OutputChanged => Some("output drifted (not restorable)".into()),
            RebuildReason::InputsChanged { changed, added, removed } => {
                let rest = |skip: &[String]| {
                    changed.len() + added.len() + removed.len() - skip.len()
                };
                if !changed.is_empty() {
                    Some(capped("changed", changed, rest(changed)))
                } else if !added.is_empty() {
                    Some(capped("added", added, rest(added)))
                } else if !removed.is_empty() {
                    Some(capped("removed", removed, rest(removed)))
                } else {
                    Some("input set reordered".into())
                }
            }
            RebuildReason::ModulesChanged { changed } => {
                let more = changed.len() - 1;
                if more > 0 {
                    Some(format!("module changed: {} (+{more} more)", changed[0]))
                } else {
                    Some(format!("module changed: {}", changed[0]))
                }
            }
        }
    }
}

/// Validate content using local metadata evidence, refreshing that evidence on
/// a same-byte touch. An absent identity never authorizes a hash shortcut.
/// Empty input markers retain their mtime-sensitive semantics.
pub fn refresh_file_record(
    record: &FileRecord,
    working_dir: &Path,
    empty_marker: bool,
) -> Option<FileRecord> {
    let observation = crate::statmemo::observe_file_memo(working_dir, &record.path)?;
    if empty_marker && record.hash == empty_hash() && observation.mtime != record.mtime {
        return None;
    }
    if !observation.matches(record)
        && hash_file(&working_dir.join(&*record.path)) != Some(record.hash)
    {
        return None;
    }
    let mut updated = record.clone();
    updated.mtime = observation.mtime;
    updated.identity = observation.identity;
    Some(updated)
}

/// Judge a unit's recorded module set against the tree as it stands
/// (§17.4.4, CS-0204).
///
/// Absorb-and-forget, exactly as COOK-313 made the depfile walk: the record IS
/// the set, so nothing re-derives which modules the body would load — that is
/// unknowable without running it. Each recorded path is stat'd through the
/// same per-run memo the declared-input walk uses, and hashed only when its
/// strong metadata moved, so a settled build pays one stat per module.
///
/// A recorded path that no longer exists counts as changed. That is the right
/// answer whether the module was deleted or the loaded SET moved on: either
/// way the last recorded run cannot be replayed as-is.
fn check_module_inputs(
    recorded: &[FileRecord],
    working_dir: &Path,
) -> Result<Vec<FileRecord>, RebuildReason> {
    let mut updated = recorded.to_vec();
    let mut changed: Vec<String> = Vec::new();
    for (i, rec) in recorded.iter().enumerate() {
        match refresh_file_record(rec, working_dir, false) {
            Some(record) => updated[i] = record,
            None => changed.push(rec.path.to_string()),
        }
    }
    if changed.is_empty() {
        Ok(updated)
    } else {
        Err(RebuildReason::ModulesChanged { changed })
    }
}

/// Shared input-checking logic for cook and plate layers.
///
/// On a mismatch, returns the FULL diff (every changed path, every
/// added/removed path) rather than short-circuiting at the first — the walk
/// only hashes files whose strong metadata moved, and a miss is followed by a rebuild
/// that dwarfs the cost, so completeness here is effectively free (COOK-276).
fn check_inputs(
    cached_inputs: &[FileRecord],
    current_input_paths: &[&str],
    working_dir: &Path,
) -> Result<Vec<FileRecord>, RebuildReason> {
    let cached_paths: Vec<&str> = cached_inputs.iter().map(|f| &*f.path).collect();
    if cached_paths != current_input_paths {
        let cached_set: std::collections::BTreeSet<&str> = cached_paths.iter().copied().collect();
        let current_set: std::collections::BTreeSet<&str> =
            current_input_paths.iter().copied().collect();
        let added = current_set.difference(&cached_set).map(|s| s.to_string()).collect();
        let removed = cached_set.difference(&current_set).map(|s| s.to_string()).collect();
        return Err(RebuildReason::InputsChanged { changed: Vec::new(), added, removed });
    }

    let mut updated = cached_inputs.to_vec();
    let mut changed: Vec<String> = Vec::new();
    for (i, cached) in cached_inputs.iter().enumerate() {
        match refresh_file_record(cached, working_dir, true) {
            Some(record) => updated[i] = record,
            None => changed.push(cached.path.to_string()),
        }
    }
    if !changed.is_empty() {
        return Err(RebuildReason::InputsChanged {
            changed,
            added: Vec::new(),
            removed: Vec::new(),
        });
    }
    Ok(updated)
}

/// Context for restore-on-hit attempts (2026-05-02 addendum spec §5.2).
///
/// When `Some(&RestoreCtx)` is passed to `needs_rebuild_cook`, a cache entry
/// whose command/context/env hashes match but whose on-disk output content
/// has drifted (or whose outputs are missing) will first attempt to fetch
/// each output's bytes from the backend and write them to disk. Only if the
/// restore fails does the function fall back to the rebuild path.
///
/// `recipe_namespace` is the same string formed at upload time:
/// `format!("{project_id}/{cookfile_path}::{recipe_name}")`. Both sides MUST
/// agree on this format or the recomposed `cloud_key` will differ.
pub struct RestoreCtx<'a> {
    pub backend: &'a dyn crate::cas_backend::CacheBackend,
    pub recipe_namespace: &'a str,
    /// The unit's outputs as declared (patterns, not last run's names): every
    /// restore stays inside them. A stored manifest naming a path they do not
    /// cover is read as absent, and a symlink restores only pointing at a path
    /// they cover ([`crate::declared_output_covers`]).
    pub declared_outputs: &'a [&'a str],
    /// Runs the first pass of a restore's per-output fetches; `None` fetches
    /// them one after another.
    pub spread: Option<&'a dyn Spread>,
}

/// Runs a restore's independent per-output jobs, possibly at once. The
/// caller owns the request bound: each helper thread an implementation starts
/// holds a permit of it, while the calling thread's own jobs count against
/// whatever permit the caller already holds (possibly none).
pub trait Spread: Sync {
    /// Calls `job(i)` once for every `i` in `0..n`; returns once all have.
    fn spread(&self, n: usize, job: &(dyn Fn(usize) + Sync));
}

/// Two-pass restore (symlink-last) of `n` outputs, `one(i)` restoring index
/// `i`. Pass 1 attempts every index (at once under `ctx.spread`); once it is
/// done, pass 2 retries its misses in order, so a symlink whose target pass 1
/// materialised now resolves.
fn restore_two_pass(ctx: &RestoreCtx, n: usize, one: impl Fn(usize) -> bool + Sync) -> bool {
    use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
    let missed: Vec<AtomicBool> = (0..n).map(|_| AtomicBool::new(false)).collect();
    let pass1 = |i: usize| {
        if !one(i) {
            missed[i].store(true, Relaxed);
        }
    };
    match ctx.spread {
        Some(s) => s.spread(n, &pass1),
        None => (0..n).for_each(pass1),
    }
    (0..n).filter(|&i| missed[i].load(Relaxed)).all(one)
}

/// Check if a cook layer (with output) needs to rebuild.
/// INVARIANT: cook.layer() calls must NOT be nested.
///
/// When `restore_ctx` is `Some`, an entry whose command/context/env hashes
/// match but whose on-disk outputs have drifted (or are missing) will attempt
/// to restore each output's bytes from the backend before falling back to
/// `OutputChanged`/`OutputMissing` rebuild. See spec §5.2.
///
/// When `record` is `true` (the `record` disposition — an intrinsically
/// non-reproducible artifact such as LLM/image generation), byte-equivalence is
/// waived (§17.1.3): a present-but-content-drifted output is treated as
/// authoritative and is NOT scheduled for restore/rebuild. A genuinely missing
/// output still falls through to restore/rebuild as normal — `record` cannot
/// conjure bytes without a backend.
pub fn needs_rebuild_cook(
    entry: Option<&StepEntry>,
    current_inputs: &[&str],
    current_outputs: &[&str],
    command_hash: u64,
    env_contribution: u64,
    seal_contribution: u64,
    working_dir: &Path,
    restore_ctx: Option<&RestoreCtx>,
    discovered_inputs: Option<&cook_contracts::DiscoveredInputs>,
    record: bool,
) -> (RebuildResult, Option<StepEntry>) {
    let entry = match entry {
        None => return (RebuildResult::Rebuild(RebuildReason::NoCacheEntry), None),
        Some(e) => e,
    };

    // ---- JUDGE (COOK-360) -------------------------------------------------
    // A pure comparison of recorded determinants against current ones. No
    // filesystem access, no backend, no repair — and therefore shared with
    // every other store rather than hand-rolled per store. Everything below
    // this point OBSERVES the world (stat, hash) and then REPAIRS it
    // (restore), which is why those halves stay in this crate and this rule
    // does not.
    if let Some(drift) = determinant_drift(
        &Determinants::new(entry.command_hash, entry.env_contribution, entry.seal_contribution),
        &Determinants::new(command_hash, env_contribution, seal_contribution),
    ) {
        return (RebuildResult::Rebuild(drift_reason(drift)), None);
    }

    // ---- OBSERVE ----------------------------------------------------------
    // Discovered inputs: absorb-and-forget (COOK-313).
    //
    // A unit with `discovered_inputs` records a FAT entry — declared inputs
    // plus the paths its depfile named — at execution time. The check does
    // NOT re-read the depfile: the stored entry already IS the discovered
    // set, so re-parsing the `.d` recovers information we are holding.
    //
    // Until COOK-313 this re-parsed every unit's depfile on every check,
    // including a fully settled no-op that executed nothing. On DuckDB that
    // was 1,705 files and 17.15 MB of text yielding 330,415 tokens against
    // 5,128 distinct paths, each token costing a String allocation and a
    // HashSet probe, every run.
    //
    // Soundness is unchanged, because the two candidate sources say the same
    // thing. Both the `.d` on disk and `entry.inputs` describe the LAST
    // execution; neither predicts the next one. Each recorded input is still
    // stat'd, and hashed whenever its mtime moves, so:
    //
    //   - a changed header is caught by the content walk below;
    //   - a DELETED header is caught by the same walk (`stat_mtime_memo`
    //     returns None → `changed`), where it previously surfaced as the path
    //     vanishing from the re-parsed depfile — same rebuild, different
    //     reason string;
    //   - a header set that changes because the SOURCE changed is caught
    //     earlier still: the source is a declared input.
    //
    // The depfile remains an implicit OUTPUT (appended by record_completion,
    // uploaded and restored by the engine). A missing `.d` is therefore
    // caught by the output walk below as `OutputMissing` and self-heals via
    // restore or rebuild — which is the right place for it, the `.d` being an
    // output rather than an input.
    let entry_inputs_refs: Vec<&str>;
    let current_inputs_for_check: &[&str] = if discovered_inputs.is_some() {
        entry_inputs_refs = entry.inputs.iter().map(|f| &*f.path).collect();
        &entry_inputs_refs
    } else {
        current_inputs
    };

    // Inputs first (spec §5.3): we need the input content hashes to recompose
    // cloud_key for the restore attempt below. InputChanged/InputSetChanged
    // still short-circuits to rebuild before any restore work happens.
    let updated_inputs = match check_inputs(&entry.inputs, current_inputs_for_check, working_dir) {
        Err(reason) => return (RebuildResult::Rebuild(reason), None),
        Ok(u) => u,
    };

    // CS-0204: module source is a determinant of any unit whose body loaded
    // one. Judged here, after the declared inputs and before any restore is
    // attempted, because restoring outputs for an entry whose code has moved
    // is work spent producing the wrong answer.
    let updated_modules = match check_module_inputs(&entry.module_inputs, working_dir) {
        Err(reason) => return (RebuildResult::Rebuild(reason), None),
        Ok(u) => u,
    };

    // Output augmentation: when discovered_inputs is set, record_completion
    // appends the depfile as an implicit output. Augment current_outputs to
    // include the depfile path so the output count and content checks below
    // work correctly against the stored fat entry.
    let augmented_outputs_storage: Vec<String>;
    let augmented_outputs_refs: Vec<&str>;
    let current_outputs_for_check: &[&str] = if let Some(di) = discovered_inputs {
        if entry.outputs.len() == current_outputs.len() + 1 {
            // Entry has one extra output — assume it's the implicit depfile.
            augmented_outputs_storage = current_outputs
                .iter()
                .map(|s| (*s).to_string())
                .chain(std::iter::once(di.from.clone()))
                .collect();
            augmented_outputs_refs = augmented_outputs_storage.iter().map(String::as_str).collect();
            &augmented_outputs_refs
        } else {
            current_outputs
        }
    } else {
        current_outputs
    };

    // Output count must match.
    if entry.outputs.len() != current_outputs_for_check.len() {
        return (RebuildResult::Rebuild(RebuildReason::OutputMissing), None);
    }

    // Walk outputs; collect indices that need restore.
    let mut needs_restore: Vec<usize> = Vec::new();
    let mut output_missing_seen = false;
    let mut updated_outputs = entry.outputs.clone();
    for (i, (cached_out, rel_path)) in entry
        .outputs
        .iter()
        .zip(current_outputs_for_check.iter())
        .enumerate()
    {
        let abs = working_dir.join(rel_path);
        if !abs.exists() {
            needs_restore.push(i);
            output_missing_seen = true;
            continue;
        }
        // §17.1.3 record disposition: a present-but-drifted output is
        // authoritative for a record unit — byte-equivalence is waived, so the
        // drift check is suppressed. (The missing-output push above stays
        // unguarded: record cannot conjure bytes without a backend.)
        if !record && !abs.is_dir() {
            // Validate the declared output path, even if a supplied record names
            // another path. Its old local identity cannot authorize that lookup.
            if &*cached_out.path != *rel_path {
                updated_outputs[i].path = (*rel_path).into();
                updated_outputs[i].identity = None;
            }
            match refresh_file_record(&updated_outputs[i], working_dir, false) {
                Some(refreshed) => updated_outputs[i] = refreshed,
                None => needs_restore.push(i),
            }
        }
    }

    // ---- REPAIR -----------------------------------------------------------
    // Observation found outputs missing or drifted. This half does not decide
    // anything: it tries to make the world match the record, and reports
    // failure as a rebuild.
    if !needs_restore.is_empty() {
        let restored = match restore_ctx {
            Some(ctx) => try_restore(
                ctx,
                entry,
                current_outputs_for_check,
                &needs_restore,
                &updated_inputs,
                working_dir,
            ),
            None => false,
        };
        if !restored {
            let reason = if output_missing_seen {
                RebuildReason::OutputMissing
            } else {
                RebuildReason::OutputChanged
            };
            return (RebuildResult::Rebuild(reason), None);
        }
    }

    let updated = StepEntry {
        inputs: updated_inputs,
        outputs: updated_outputs,
        command_hash: entry.command_hash,
        env_contribution: entry.env_contribution,
        seal_contribution: entry.seal_contribution,
        module_inputs: updated_modules,
        observed: entry.observed.clone(),
    };
    (RebuildResult::Skip, Some(updated))
}

/// Apply a Unix file `mode` to `abs`. On non-Unix this is a no-op that
/// reports success (Windows mode parity — the rest of the codebase treats
/// mode as advisory there). Returns false only on a real set-permissions
/// failure.
#[cfg(unix)]
fn set_mode(abs: &Path, mode: u32) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(abs, std::fs::Permissions::from_mode(mode)).is_ok()
}

#[cfg(not(unix))]
fn set_mode(abs: &Path, mode: u32) -> bool {
    let _ = (abs, mode);
    true
}

/// Where `target`, read from the real directory `from`, points as the kernel
/// would follow it now. Each `..` pops from the real path of what precedes it,
/// so `y/..` through a symlink `y` goes where `y` goes, not back to `from` as a
/// lexical fold says. `None` when a component before a `..` does not exist yet
/// (a later restore could make it a link) or the target is absolute.
fn resolve_target(from: &Path, target: &Path) -> Option<std::path::PathBuf> {
    use std::path::Component;
    let mut cur = from.to_path_buf();
    for c in target.components() {
        match c {
            Component::Normal(n) => cur.push(n),
            Component::CurDir => {}
            Component::ParentDir => {
                cur = cur.canonicalize().ok()?;
                cur.pop();
            }
            Component::RootDir | Component::Prefix(_) => return None,
        }
    }
    Some(cur)
}

/// Whether every existing directory on the way from `working_dir` down to
/// `rel_dir` is a real directory, not a symlink. A restore writes only into
/// directories it would have made itself: a link on the way — a user's own, or
/// one this restore just made — could carry the write anywhere, inside the
/// workspace or out. Symlink outputs are leaves, so no honest restore needs one.
/// Removal holds to the same rule: removing through a link removes what it
/// points to.
pub fn no_link_on_the_way(working_dir: &Path, rel_dir: &Path) -> bool {
    let mut cur = working_dir.to_path_buf();
    for c in rel_dir.components() {
        cur.push(c);
        match std::fs::symlink_metadata(&cur) {
            Ok(m) if m.file_type().is_symlink() => return false,
            Ok(_) => {}
            Err(_) => return true, // the rest is made by create_dir_all
        }
    }
    true
}

/// Walk up `p`'s ancestors and return the longest one that exists on disk.
fn longest_existing_prefix(p: &Path) -> Option<std::path::PathBuf> {
    let mut cur = Some(p);
    while let Some(c) = cur {
        if c.exists() { return Some(c.to_path_buf()); }
        cur = c.parent();
    }
    None
}

/// Create a symlink at `link` pointing to `target`, only if `target` lands on
/// a path the unit's `declared` outputs cover — not merely somewhere in
/// `working_dir`: a link inside an output directory pointing at `..` or
/// `../src` would hand the rest of the workspace to whatever walks, records or
/// sweeps that directory next. Checks, after Turborepo's restore_symlink:
///   (1) reject absolute targets;
///   (2) resolve `target` against the link's real parent, following what
///       exists before each `..` ([`resolve_target`]);
///   (3) realpath the longest existing prefix of that, append the rest, and
///       require the result, relative to the real `working_dir`, to be
///       [`restorable`] and covered by `declared` — so a link already on the
///       way to the target cannot carry it elsewhere;
///   (4) only then create the link.
/// Whether it reaches a file is judged once the whole restore is down
/// ([`restored_links_reach_files`]): its target may be restored after it.
/// Returns false on any rejection or OS error.
#[cfg(unix)]
fn restore_symlink_checked(working_dir: &Path, declared: &[&str], link: &Path, target: &str) -> bool {
    let landed = (|| {
        let t = Path::new(target);
        if t.is_absolute() {
            return None;
        }
        let resolved = resolve_target(&link.parent()?.canonicalize().ok()?, t)?;
        let existing = longest_existing_prefix(&resolved)?;
        let real = existing.canonicalize().ok()?.join(resolved.strip_prefix(&existing).ok()?);
        let rel = real.strip_prefix(working_dir.canonicalize().ok()?).ok()?.to_str()?.to_string();
        Some(restorable(&rel) && crate::declared_output_covers(declared, &rel))
    })();
    if landed != Some(true) {
        tracing::warn!(
            "cache restore: symlink target {target:?} does not land on one of the unit's declared outputs; treating as miss"
        );
        return false;
    }
    std::os::unix::fs::symlink(target, link).is_ok()
}

#[cfg(not(unix))]
fn restore_symlink_checked(working_dir: &Path, declared: &[&str], link: &Path, target: &str) -> bool {
    let _ = (working_dir, declared, link, target);
    false
}

/// Whether a restore may write `rel` under the working directory, by its
/// names alone: plain names, at least one, after at most one leading `./`. No
/// absolute path or prefix, no `..`, no `.` or empty segment, and no `.git`
/// anywhere: a recorded output never carries one, and one that stays inside by
/// its names still lets a pattern cover more than it says — `out/**` covers
/// `out/../Cookfile` and `out/./x`, `src/*` covers `src/.` (the directory
/// itself, which a dir artifact would chmod), a root `**` covers
/// `.git/hooks/pre-commit`. The one rule for every restore and for accepting a
/// stored manifest's output list (§17.2: the store is untrusted). Symlinks on
/// the way are not visible in names; `restore_one` refuses those against the
/// real directories.
pub fn restorable(rel: &str) -> bool {
    use std::path::Component;
    let rel = cook_contracts::pathlaw::strip_dot_slash(rel);
    Path::new(rel).components().all(|c| matches!(c, Component::Normal(_)))
        && rel.split('/').all(|seg| !matches!(seg, "" | "." | "..") && !seg.eq_ignore_ascii_case(".git"))
}

/// Materialise one cached artifact at `rel` under `working_dir`, faithful to
/// its recorded kind + mode. A `rel` that is not [`restorable`] is a miss,
/// whatever its source (local record, manifest or declaration), and so is one
/// with a symlink among its directories ([`no_link_on_the_way`]), or a
/// directory artifact landing on a symlink.
/// `working_dir` is also the restore boundary for symlink hardening (enforced
/// by `restore_symlink_checked`). `expected_content_hash`, when `Some`, pins the restored *file*
/// bytes to the locally-trusted `StepEntry` content hash (xxh3) BEFORE they
/// touch the workspace — this is the warm-path defence against a shared backend
/// that rewrites BOTH the artifact bytes and its sidecar (the both-rewritten
/// case the sidecar `VerifyingReader` deliberately leaves out of scope, see
/// `ArtifactMeta::content_hash` / CS-0054 §2; cf. spec §8.6 cache integrity).
/// The shared-store paths ([`restore_all`]) pin to the hash the unit's
/// manifest records instead, and pass `None` only where it records none.
/// Returns false on any miss/error (caller falls back to rebuild).
///
/// COOK-233 CONSTRAINT — file restore MUST stay a byte copy (stream to tmp ->
/// rename), never a hardlink or reflink of the CAS blob. The
/// restored workspace file must be a *different inode* from the blob, because
/// `LocalBackend::get_with_meta` restamps the blob's mtime on every cache hit
/// as the last-access signal for LRU eviction (`cook cache gc`). Share the
/// inode and that per-hit touch would land on the workspace file too,
/// corrupting input-freshness detection. If you want hardlink/reflink restore
/// for the disk savings, the mtime touch in `cook_cache::backend` has to go
/// first.
fn restore_one(
    backend: &dyn crate::cas_backend::CacheBackend,
    artifact_k: &crate::cas_backend::CloudKey,
    rel: &str,
    working_dir: &Path,
    declared: &[&str],
    expected_content_hash: Option<u64>,
) -> bool {
    if !restorable(rel) {
        tracing::warn!(
            "cache restore: output path {rel:?} does not stay inside the working directory; treating as miss"
        );
        return false;
    }
    // Without a leading `./`, so the checks below see a link at its end.
    let rel_path = cook_contracts::pathlaw::normalize(Path::new(rel));
    let abs = &working_dir.join(&rel_path);
    let unlinked = || no_link_on_the_way(working_dir, rel_path.parent().unwrap_or(Path::new("")));
    if !unlinked() {
        tracing::warn!("cache restore: output path {rel:?} leads through a symlink; treating as miss");
        return false;
    }
    // `get_with_meta` returns a `VerifyingReader`: draining it surfaces any
    // bytes-vs-sidecar tampering as an `io::Error` at EOF (treated as a miss).
    let (mut reader, meta) = match backend.get_with_meta(artifact_k) {
        Ok(Some(t)) => t,
        _ => return false,
    };
    if let Some(parent) = abs.parent() {
        if std::fs::create_dir_all(parent).is_err() || !unlinked() {
            return false;
        }
    }
    match meta.kind.as_deref() {
        // A dir onto an existing link would chmod wherever the link points.
        Some(artifact_kind::DIR)
            if std::fs::symlink_metadata(abs).is_ok_and(|m| m.file_type().is_symlink()) =>
        {
            false
        }
        Some(artifact_kind::DIR) => {
            if std::fs::create_dir_all(abs).is_err() {
                return false;
            }
            set_mode(abs, meta.mode)
        }
        Some(artifact_kind::SYMLINK) => {
            let target = match meta.target.as_deref() {
                Some(t) => t,
                None => return false,
            };
            restore_symlink_checked(working_dir, declared, abs, target)
        }
        _ => {
            // Stream blob -> tmp, hashing as the bytes flow: an artifact can be
            // larger than RAM. Both integrity checks (the reader's SHA-256 at
            // EOF, the warm-path xxh3 anchor below) land BEFORE the rename, so
            // tampered bytes only ever exist under the tmp name, never at the
            // output path.
            // The whole name plus a suffix: same-stem outputs (game.sfc, game.sym)
            // restore at once and must not share a temp file.
            let mut tmp = abs.clone().into_os_string();
            tmp.push(".cook.tmp");
            let tmp = std::path::PathBuf::from(tmp);
            let copied = (|| {
                // A fresh file, never one a planted link at the temp name points to.
                let _ = std::fs::remove_file(&tmp);
                let mut out = std::fs::OpenOptions::new().write(true).create_new(true).open(&tmp).ok()?;
                let mut hasher = xxhash_rust::xxh3::Xxh3::new();
                let mut buf = [0u8; 64 * 1024];
                loop {
                    match std::io::Read::read(&mut reader, &mut buf) {
                        Ok(0) => return Some(hasher.digest()),
                        Ok(n) => {
                            hasher.update(&buf[..n]);
                            std::io::Write::write_all(&mut out, &buf[..n]).ok()?;
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                        Err(_) => return None,
                    }
                }
            })();
            let ok = match (copied, expected_content_hash) {
                (None, _) => false,
                (Some(h), Some(expected)) if h != expected => {
                    tracing::warn!(
                        "cache restore: artifact {} does not match its recorded content hash; treating as miss",
                        hex::encode(artifact_k)
                    );
                    false
                }
                (Some(_), _) => true,
            };
            if !ok || std::fs::rename(&tmp, abs).is_err() {
                let _ = std::fs::remove_file(&tmp);
                return false;
            }
            set_mode(abs, meta.mode)
        }
    }
}

/// Attempt to restore output bytes from the backend. Returns true if every
/// index in `needs_restore` was fetched and written to disk; any miss aborts
/// the attempt and the caller falls back to rebuild.
fn try_restore(
    ctx: &RestoreCtx,
    entry: &StepEntry,
    current_outputs: &[&str],
    needs_restore: &[usize],
    updated_inputs: &[FileRecord],
    working_dir: &Path,
) -> bool {
    // COOK-306: a restore writes artifacts into the working tree, so no
    // memoised mtime can be trusted afterwards. Disarmed before the attempt,
    // not after: a partial restore writes files too.
    crate::statmemo::disarm();
    let mut sorted: Vec<u64> = updated_inputs.iter().map(|r| r.hash).collect();
    sorted.sort();
    let key_inputs = crate::cas_backend::CloudKeyInputs {
        schema_version: CACHE_VERSION,
        recipe_namespace: ctx.recipe_namespace,
        command_hash: entry.command_hash,
        env_contribution: entry.env_contribution,
        seal_contribution: entry.seal_contribution,
        declared_outputs: ctx.declared_outputs,
        sorted_input_content_hashes: &sorted,
    };
    let cloud_k = crate::cas_backend::cloud_key(&key_inputs);

    // Two-pass restore (symlink-last). Pass 1 attempts every needed index;
    // misses are retried in pass 2 so a symlink whose target was materialised
    // earlier in pass 1 now resolves. Integrity for each restored file is
    // pinned to the locally-trusted `StepEntry` hash via `restore_one`'s
    // `expected_content_hash` (spec §8.6); the shared-store paths pin to the
    // manifest's recorded hash instead (`restore_all`).
    let restored = restore_two_pass(ctx, needs_restore.len(), |i| {
        let idx = needs_restore[i];
        let path = current_outputs[idx];
        let artifact_k = crate::cas_backend::artifact_key(&cloud_k, idx as u32, path);
        restore_one(
            ctx.backend,
            &artifact_k,
            path,
            working_dir,
            ctx.declared_outputs,
            Some(entry.outputs[idx].hash),
        )
    });
    let paths: Vec<&str> = needs_restore.iter().map(|&i| current_outputs[i]).collect();
    let hashes: Vec<Option<u64>> = needs_restore.iter().map(|&i| Some(entry.outputs[i].hash)).collect();
    // Both checks always run, in this order: each removes what it rejects, even
    // after a miss, and the link check then catches what those removals strand.
    let recorded_ok = matches_recorded(&cloud_k, &paths, &hashes, working_dir);
    let links_ok = restored_links_reach_files(working_dir, &paths);
    restored && links_ok && recorded_ok
}

/// Every link among the just-restored `paths` must reach a regular file; one
/// that reaches a directory, dangles or loops is removed and the restore is a
/// miss. An honest record never holds one — recording such an output fails —
/// and links to directories (`out/a/x -> ../b` beside `out/b/y -> ../a`) are
/// how a store makes every walk that follows links over the output loop.
/// Judged after the whole restore, as the kernel follows them then: a link's
/// target can itself be restored, as a link or a directory, after it. Runs
/// last, after [`matches_recorded`], and rescans until a pass removes nothing:
/// removing a link only makes lookups through it fail, never redirects one, so
/// at the fixed point every link left reaches a file, and the same bytes it
/// reached when it was judged against its recorded hash (`y -> x/f` with
/// `x -> d` passes until `x`, a link to a directory, is removed).
fn restored_links_reach_files(working_dir: &Path, paths: &[impl AsRef<str>]) -> bool {
    let mut ok = true;
    loop {
        let mut removed = false;
        for rel in paths.iter().map(AsRef::as_ref).filter(|rel| restorable(rel)) {
            let abs = working_dir.join(cook_contracts::pathlaw::normalize(Path::new(rel)));
            let is_link = std::fs::symlink_metadata(&abs).is_ok_and(|m| m.file_type().is_symlink());
            if is_link && !std::fs::metadata(&abs).is_ok_and(|m| m.is_file()) {
                tracing::warn!("cache restore: symlink {rel:?} does not reach a file; treating as miss");
                // Rescan only after a removal that happened: a failed one cannot loop.
                removed |= std::fs::remove_file(&abs).is_ok();
                ok = false;
            }
        }
        if !removed {
            return ok;
        }
    }
}

/// COOK-278: the result of a successful [`fetch_by_key`] restore. The caller
/// needs both lists to leave the working tree and the local index in the same
/// state a fresh execution would have: `restored_outputs` seeds the recorded
/// `StepEntry.outputs` and the stray-output sweep; `discovered_paths` fattens
/// the recorded input set so the NEXT check is a plain local skip instead of
/// a perpetual `InputSetChanged` → refetch round-trip.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FetchOutcome {
    /// Index-ordered restored paths: resolved file outputs, then the implicit
    /// depfile (discovered-inputs units only), then recorded empty dirs.
    pub restored_outputs: Vec<String>,
    /// The discovered-input path set whose content hashes composed the winning
    /// full key. Empty for units without `discovered_inputs`.
    pub discovered_paths: Vec<String>,
    /// CS-0204: the module path set whose content hashes composed the winning
    /// full key. Recorded into `StepEntry::module_inputs` by the caller —
    /// deliberately NOT merged into `discovered_paths`, because the two lists
    /// are judged by different rules on the next check.
    pub module_paths: Vec<String>,
    /// Scalar observation metadata carried by the determinant manifest.
    /// Older cache entries do not have it.
    pub observation: Option<cook_contracts::cache::observation::Observation>,
}

/// Read the candidate MODULE path sets recorded under a unit's
/// DECLARED-inputs-only key, newest first (CS-0204).
///
/// Its own artifact rather than a widening of the discovered-input sets: the
/// two lists land in different fields of the record on the way back and are
/// judged by different rules, so one list carrying both would have to be
/// re-split by guessing. Returns `[]` when absent or corrupt, which the caller
/// reads as "this unit loaded no module" and probes the declared key — exactly
/// the pre-CS-0204 behaviour, and a safe miss for a unit that did load one.
pub fn read_module_input_sets(
    backend: &dyn crate::cas_backend::CacheBackend,
    declared_key: &crate::cas_backend::CloudKey,
) -> Vec<Vec<String>> {
    let k = crate::cas_backend::artifact_key(
        declared_key,
        crate::cas_backend::MODULE_INPUT_SETS_INDEX,
        crate::cas_backend::MODULE_INPUT_SETS_PATH,
    );
    let Ok(Some(mut reader)) = backend.get(&k) else {
        return Vec::new();
    };
    let mut buf = Vec::new();
    // Drain fully so the VerifyingReader hashes on read (CS-0054).
    if std::io::Read::read_to_end(&mut reader, &mut buf).is_err() {
        return Vec::new();
    }
    cook_contracts::cache::cas::decode_path_sets(&buf)
}

/// Read the candidate discovered-input path sets recorded under a unit's
/// DECLARED-inputs-only key, newest first. Prefers the COOK-278 multi-set
/// manifest; falls back to the single-set COOK-177 manifest written by older
/// binaries. Returns `[]` when neither exists (or either is corrupt — a
/// corrupt manifest degrades to a safe cold miss, never a wrong hit).
pub fn read_discovered_input_sets(
    backend: &dyn crate::cas_backend::CacheBackend,
    declared_key: &crate::cas_backend::CloudKey,
) -> Vec<Vec<String>> {
    let read_json = |index: u32, path: &str| -> Option<Vec<u8>> {
        let k = crate::cas_backend::artifact_key(declared_key, index, path);
        let mut reader = backend.get(&k).ok().flatten()?;
        let mut buf = Vec::new();
        // Drain fully so the VerifyingReader hashes on read (CS-0054).
        std::io::Read::read_to_end(&mut reader, &mut buf).ok()?;
        Some(buf)
    };
    if let Some(sets) = read_json(
        crate::cas_backend::DISCOVERED_INPUT_SETS_INDEX,
        crate::cas_backend::DISCOVERED_INPUT_SETS_PATH,
    )
    .and_then(|buf| serde_json::from_slice::<Vec<Vec<String>>>(&buf).ok())
    {
        return sets;
    }
    if let Some(set) = read_json(
        crate::cas_backend::DISCOVERED_INPUTS_MANIFEST_INDEX,
        crate::cas_backend::DISCOVERED_INPUTS_MANIFEST_PATH,
    )
    .and_then(|buf| serde_json::from_slice::<Vec<String>>(&buf).ok())
    {
        return vec![set];
    }
    Vec::new()
}

/// Would the shared tier serve this OBSERVING unit, and with what?
///
/// An observing unit declares no outputs, so its shared hit is a *replay* of a
/// recorded observation rather than a restore of artifacts. A manifest alone
/// is not enough: the scalar half lives on the manifest and the stream half is
/// a separate artifact, and both must be present and decodable before the unit
/// can be served without running it.
///
/// # Why this is a function (COOK-401)
///
/// This question had two implementations that disagreed. `cook-engine`'s
/// executor asked it and served hits from the answer; `cook why` did not ask
/// it at all, returning "the question does not apply" for every observing unit
/// on the stated ground that such a unit "publishes nothing to the store".
///
/// That was true when CS-0186 wrote it and stopped being true at CS-0189,
/// which taught the executor to serve observing units from the shared tier and
/// updated neither the reasoning in `why.rs` nor the comment above
/// `check_observing_node` that still says "No backend is consulted". So `cook
/// why` went silent about a tier that would in fact serve the unit, on exactly
/// the unit kind CS-0189 had just taught to use it.
///
/// One function now. The executor takes the returned `Observation` and records
/// a step entry from it; `cook why` reports its presence. Neither re-derives
/// the condition, so a third CS cannot move one without the other.
///
/// Note the deliberate asymmetry with [`fetch_by_key`]: that path refuses an
/// empty output list at its own door, which is why an observing unit could
/// never be served through it and why this one exists separately.
pub fn shared_observation(
    backend: &dyn crate::cas_backend::CacheBackend,
    key: &crate::cas_backend::CloudKey,
) -> Option<cook_contracts::cache::observation::Observation> {
    let manifest = backend.get_manifest(key).ok().flatten()?;
    // A manifest carrying outputs belongs to a producing unit; serving it here
    // would replay an observation while leaving its artifacts unrestored.
    if !manifest.output_paths.is_empty() {
        return None;
    }
    let observation = manifest.observation?;
    // The scalar half without the stream half is not a hit.
    fetch_observation(backend, key)?;
    Some(observation)
}

/// Fetch and verify the stream half of a recorded observation.
///
/// This is deliberately separate from [`fetch_by_key`]: an observing unit has
/// no output paths to restore, and its hit is a replay rather than a restore.
pub fn fetch_observation(
    backend: &dyn crate::cas_backend::CacheBackend,
    key: &crate::cas_backend::CloudKey,
) -> Option<cook_contracts::cache::observation::OutputLog> {
    let artifact_k = crate::cas_backend::artifact_key(
        key,
        crate::cas_backend::OBSERVATION_INDEX,
        crate::cas_backend::OBSERVATION_PATH,
    );
    let (mut reader, meta) = backend.get_with_meta(&artifact_k).ok().flatten()?;
    if meta.kind.as_deref() != Some(artifact_kind::OBSERVATION) {
        return None;
    }
    let mut bytes = Vec::new();
    std::io::Read::read_to_end(&mut reader, &mut bytes).ok()?;
    cook_contracts::cache::observation::OutputLog::decode(&bytes).ok()
}

/// Fetch-by-key (COOK-162 §3 sharing): serve a unit's outputs straight from
/// the shared backend by recomputing its one key from on-disk input content.
/// Returns `Some(FetchOutcome)` iff every output of some candidate key was
/// fetched, verified, and written; `None` is a safe miss.
/// `sorted_input_content_hashes` MUST already be sorted and MUST cover the
/// DECLARED inputs only.
///
/// An empty `output_paths` slice returns `None` (no artifacts to serve is not
/// a hit).
///
/// **`discovered_inputs` (depfile) units** are handled via a two-level fetch
/// (COOK-177, extended by COOK-278). The publish path folds the
/// depfile-discovered inputs into the artifact key, but the consumer's
/// depfile (if any) describes the LAST build, not the one being looked up. So
/// the candidate discovered-path sets recorded under the DECLARED-only key
/// are tried newest-first: re-hash each set's paths from the consumer's own
/// `working_dir` at their CURRENT content, fold them into the hash set, and
/// probe the resulting FULL key. A set whose files hash differently composes
/// a different key and naturally misses — that is the manifest validation the
/// ccache pattern requires (a different input content can imply a different
/// input set, so a candidate hit validates against the store, never assumes
/// set stability). Any recovery failure (no manifest, a listed input absent
/// locally, a corrupt manifest) skips to the next candidate or returns a safe
/// miss.
///
/// **Concrete output recovery (COOK-278):** the caller's `output_paths` may
/// be stale for glob-output units — on a warm revert they are the LAST run's
/// concrete names, and content-dependent filenames (Next.js chunk hashes)
/// make those wrong for the candidate key being probed. When the candidate
/// key's determinant manifest is present, its recorded `output_paths` (plus
/// the implicit depfile and any recorded empty dirs) are restored instead.
/// This also lifts the old "glob outputs cannot cold-fetch" limitation: raw
/// patterns in `output_paths` simply never match an artifact, but the
/// manifest-driven list does. A manifest listing anything
/// `ctx.declared_outputs` does not cover is read as absent.
///
/// The caller's list is the fallback when the manifest is absent: a manifest
/// put that failed (a 413 on an oversized manifest included), a server
/// without the manifest route (a 404 reads as no manifest), or eviction. It
/// is taken only for a unit whose declared outputs are all literal paths and
/// which has no depfile, because only then does the declaration fix the output
/// set; any other unit's candidate is a miss ([`restore_list`]).
#[allow(clippy::too_many_arguments)]
pub fn fetch_by_key(
    ctx: &RestoreCtx,
    command_hash: u64,
    env_contribution: u64,
    seal_contribution: u64,
    sorted_input_content_hashes: &[u64],
    output_paths: &[&str],
    working_dir: &std::path::Path,
    discovered_inputs: Option<&cook_contracts::DiscoveredInputs>,
    may_load_modules: bool,
) -> Option<FetchOutcome> {
    if output_paths.is_empty() {
        return None;
    }
    let declared_key = unit_cloud_key(ctx, command_hash, env_contribution, seal_contribution, sorted_input_content_hashes); // declared-only, exactly as passed
    // Candidate discovered-input sets. A unit without discovered_inputs has
    // exactly one candidate: the empty set (full key == declared key).
    let candidates: Vec<Vec<String>> = match discovered_inputs {
        Some(_) => {
            let sets = read_discovered_input_sets(ctx.backend, &declared_key);
            if sets.is_empty() {
                return None; // no manifest => cannot reconstruct => safe cold miss
            }
            sets
        }
        None => vec![Vec::new()],
    };
    // CS-0204: the same reconstruction for the modules the body loaded.
    // Consulted only for a payload that can load one, so a shell unit pays no
    // extra backend round-trip. An absent manifest yields the single empty
    // candidate, which composes the declared key and is exactly the
    // pre-CS-0204 probe.
    let module_candidates: Vec<Vec<String>> = if may_load_modules {
        cook_contracts::cache::cas::path_set_candidates(read_module_input_sets(
            ctx.backend,
            &declared_key,
        ))
    } else {
        vec![Vec::new()]
    };
    // Both lists are capped and, in practice, one of them is always the single
    // empty candidate: a depfile unit is a spawned compile, a module-loading
    // unit is a Lua body. The product is therefore linear in the real world
    // and bounded in the pathological one.
    let pairs = candidates
        .into_iter()
        .flat_map(|d| module_candidates.iter().cloned().map(move |m| (d.clone(), m)));
    for (set, module_set) in pairs {
        let mut full_hashes: Vec<u64> = sorted_input_content_hashes.to_vec();
        if !set.is_empty() || !module_set.is_empty() {
            let refs: Vec<&str> = set.iter().chain(module_set.iter()).map(|s| s.as_str()).collect();
            match hash_input_paths(&refs, working_dir) {
                Some(mut h) => full_hashes.append(&mut h),
                // A listed discovered input or module is absent locally, so
                // this candidate cannot describe this tree => try the next.
                None => continue,
            }
            full_hashes.sort();
        }
        let cloud_k = unit_cloud_key(ctx, command_hash, env_contribution, seal_contribution, &full_hashes);
        let depfile = discovered_inputs.map(|di| di.from.as_str());
        let Some((restore_list, hashes, observation)) =
            restore_list(ctx.backend, &cloud_k, ctx.declared_outputs, output_paths, depfile)
        else {
            continue;
        };
        if restore_all(ctx, &cloud_k, &restore_list, &hashes, working_dir) {
            return Some(FetchOutcome {
                restored_outputs: restore_list,
                discovered_paths: set,
                module_paths: module_set,
                observation,
            });
        }
    }
    None
}

/// The cloud key `fetch_by_key` and [`cold_probe`] compose; one place so they cannot drift.
fn unit_cloud_key(
    ctx: &RestoreCtx,
    command_hash: u64,
    env_contribution: u64,
    seal_contribution: u64,
    sorted_input_content_hashes: &[u64],
) -> crate::cas_backend::CloudKey {
    crate::cas_backend::cloud_key(&crate::cas_backend::CloudKeyInputs {
        schema_version: CACHE_VERSION,
        recipe_namespace: ctx.recipe_namespace,
        command_hash,
        env_contribution,
        seal_contribution,
        declared_outputs: ctx.declared_outputs,
        sorted_input_content_hashes,
    })
}

/// What a cold [`fetch_by_key`] would read for a unit it probes by exactly one key.
pub struct ColdProbe {
    /// The key whose manifest `fetch_by_key` reads.
    pub cloud_key: crate::cas_backend::CloudKey,
    /// The artifact keys of the caller-list restore, in index order.
    pub artifact_keys: Vec<crate::cas_backend::CloudKey>,
}

/// The keys a cold `fetch_by_key` with these arguments would read, so a caller
/// can learn from one presence query that it will miss. `Some` only when
/// `fetch_by_key` probes exactly one candidate key with the caller's fixed
/// list: outputs given, no discovered inputs, no module loading, and every
/// declared output a literal ([`caller_list_is_fixed`]); `None` otherwise.
///
/// The index-0 rule: literal outputs resolve verbatim in declared order at
/// publish, so any honest manifest's restore list starts with
/// `(0, output_paths[0])`, the same artifact `artifact_keys[0]` names. When
/// that artifact is absent every candidate restore (manifest list or caller
/// list) fails on its first read, so `fetch_by_key` returns `None` whether or
/// not the manifest exists, and the manifest read may be skipped.
#[allow(clippy::too_many_arguments)]
pub fn cold_probe(
    ctx: &RestoreCtx,
    command_hash: u64,
    env_contribution: u64,
    seal_contribution: u64,
    sorted_input_content_hashes: &[u64],
    output_paths: &[&str],
    discovered_inputs: Option<&cook_contracts::DiscoveredInputs>,
    may_load_modules: bool,
) -> Option<ColdProbe> {
    if !probed_by_one_key(ctx, output_paths, discovered_inputs, may_load_modules) {
        return None;
    }
    let cloud_key = unit_cloud_key(ctx, command_hash, env_contribution, seal_contribution, sorted_input_content_hashes);
    let artifact_keys = output_paths
        .iter()
        .enumerate()
        .map(|(i, p)| crate::cas_backend::artifact_key(&cloud_key, i as u32, p))
        .collect();
    Some(ColdProbe { cloud_key, artifact_keys })
}

/// Whether `fetch_by_key` probes this unit by exactly one candidate key: outputs
/// given, no discovered inputs, no module loading, every declared output a literal.
fn probed_by_one_key(
    ctx: &RestoreCtx,
    output_paths: &[&str],
    discovered_inputs: Option<&cook_contracts::DiscoveredInputs>,
    may_load_modules: bool,
) -> bool {
    !output_paths.is_empty()
        && discovered_inputs.is_none()
        && !may_load_modules
        && caller_list_is_fixed(ctx.declared_outputs, None)
}

/// A shared manifest hit that carries output hashes: enough for a dependent to
/// compose its own key without the artifacts being downloaded.
pub struct ManifestHit {
    pub cloud_key: crate::cas_backend::CloudKey,
    pub restore_list: Vec<String>,
    /// xxh3 content hash of each restore-list path, aligned with `restore_list`.
    pub output_hashes: Vec<u64>,
    pub observation: Option<cook_contracts::cache::observation::Observation>,
}

/// Why [`manifest_hit`] has no hit.
#[derive(Debug, PartialEq, Eq)]
pub enum ManifestMiss {
    /// The store answered that no manifest exists under this key, so a normal
    /// `fetch_by_key` would read the same absence again.
    Absent(crate::cas_backend::CloudKey),
    /// Anything else: not a one-key unit, a backend error, a forged manifest,
    /// or one lacking a hash. Nothing is learned about the store.
    Unusable,
}

/// One `get_manifest`, no artifact reads. A hit only for a unit probed by one
/// key ([`cold_probe`]'s eligibility) whose manifest is present, passes the
/// forgery check ([`manifest_outputs`]) and records a hash for every path it
/// would restore. Every miss is safe: the caller takes the ordinary
/// [`fetch_by_key`]. [`ManifestMiss::Absent`] only for a definite `Ok(None)`;
/// a backend error is [`ManifestMiss::Unusable`], as are a unit with no
/// outputs, discovered inputs, module loading or a pattern output (several
/// candidate keys, or an unfixed list), a forged manifest, and a manifest from
/// before hashes were recorded (or one listing an empty dir) that lacks a hash
/// for a restore path. Extra `output_hashes` entries are ignored.
#[allow(clippy::too_many_arguments)]
pub fn manifest_hit(
    ctx: &RestoreCtx,
    command_hash: u64,
    env_contribution: u64,
    seal_contribution: u64,
    sorted_input_content_hashes: &[u64],
    output_paths: &[&str],
    discovered_inputs: Option<&cook_contracts::DiscoveredInputs>,
    may_load_modules: bool,
) -> Result<ManifestHit, ManifestMiss> {
    if !probed_by_one_key(ctx, output_paths, discovered_inputs, may_load_modules) {
        return Err(ManifestMiss::Unusable);
    }
    let cloud_key = unit_cloud_key(ctx, command_hash, env_contribution, seal_contribution, sorted_input_content_hashes);
    let m = match ctx.backend.get_manifest(&cloud_key) {
        Ok(Some(m)) => m,
        Ok(None) => return Err(ManifestMiss::Absent(cloud_key)),
        Err(_) => return Err(ManifestMiss::Unusable),
    };
    let unusable = || ManifestMiss::Unusable;
    let restore_list = manifest_outputs(&cloud_key, &m, None, ctx.declared_outputs).ok_or_else(unusable)?;
    let output_hashes = recorded_hashes(&m, &restore_list).into_iter().collect::<Option<Vec<u64>>>().ok_or_else(unusable)?;
    Ok(ManifestHit { cloud_key, restore_list, output_hashes, observation: m.observation })
}

/// Restore a [`ManifestHit`]'s outputs, each checked against its recorded
/// hash by [`restore_all`]. `false` on any failure, leaving whatever was
/// already written: the caller falls back to a normal fetch or rebuild, which
/// overwrites it.
pub fn restore_manifest_hit(ctx: &RestoreCtx, hit: &ManifestHit, working_dir: &Path) -> bool {
    let hashes: Vec<Option<u64>> = hit.output_hashes.iter().copied().map(Some).collect();
    restore_all(ctx, &hit.cloud_key, &hit.restore_list, &hashes, working_dir)
}

/// The content hash `m` records for each path of `list`, aligned with it;
/// `None` for a path it records none for (a manifest from before CS-0279).
/// The one lookup both the manifest walk and the fetch
/// verify restored bytes against.
fn recorded_hashes(m: &crate::cas_backend::DeterminantManifest, list: &[String]) -> Vec<Option<u64>> {
    list.iter().map(|p| m.output_hashes.get(p).copied()).collect()
}

/// Whether the caller's own output list is the whole restore list when no
/// manifest supplies one: no depfile adds outputs and no declared output is a
/// pattern or directory that resolves to more.
pub fn caller_list_is_fixed(declared_outputs: &[&str], depfile: Option<&str>) -> bool {
    depfile.is_none() && !declared_outputs.iter().any(|s| cook_contracts::pathlaw::is_terminal_output(s))
}

/// The list of outputs to restore for one candidate key, the content hash its
/// manifest records for each (aligned; `None` where it records none, and for
/// every path of the caller's list), and the observation its manifest carries.
/// The one place this is decided, for the fetch and for `cook why` alike:
/// 1. a usable manifest's list ([`manifest_outputs`]);
/// 2. otherwise (manifest absent, or rejected as forged) the caller's list,
///    but only when every DECLARED output is a literal path and the unit has
///    no depfile — only then does the declaration fix the output set;
/// 3. otherwise `None`: the candidate is a miss. The caller's list is the last
///    run's names, and the implicit depfile and empty dirs are not in it.
pub fn restore_list(
    backend: &dyn crate::cas_backend::CacheBackend,
    key: &crate::cas_backend::CloudKey,
    declared_outputs: &[&str],
    caller_outputs: &[&str],
    depfile: Option<&str>,
) -> Option<(Vec<String>, Vec<Option<u64>>, Option<cook_contracts::cache::observation::Observation>)> {
    if let Some(m) = backend.get_manifest(key).ok().flatten()
        && let Some(list) = manifest_outputs(key, &m, depfile, declared_outputs)
    {
        let hashes = recorded_hashes(&m, &list);
        return Some((list, hashes, m.observation));
    }
    caller_list_is_fixed(declared_outputs, depfile)
        .then(|| (caller_outputs.iter().map(|s| (*s).to_string()).collect(), vec![None; caller_outputs.len()], None))
}

/// The outputs a key's determinant manifest says to restore, in publish index
/// order: files, the implicit depfile (`depfile`, from the local
/// declaration), recorded empty dirs. `None` — the manifest is treated as
/// absent — when any recorded path is not [`restorable`] or is not one the
/// unit's own `declared_outputs` name ([`crate::declared_output_covers`]): a
/// stored manifest is untrusted, and one naming a path outside the working
/// directory, or inside it but outside what the unit declares (a git hook, the
/// Cookfile), is forged. The warning names the key only, never the stored path.
pub fn manifest_outputs(
    key: &crate::cas_backend::CloudKey,
    m: &crate::cas_backend::DeterminantManifest,
    depfile: Option<&str>,
    declared_outputs: &[&str],
) -> Option<Vec<String>> {
    let ours = |p: &String| restorable(p) && crate::declared_output_covers(declared_outputs, p);
    if !m.output_paths.iter().chain(&m.empty_dir_outputs).all(ours) {
        tracing::warn!(
            "cache manifest for key {}: an output path is not one this unit declares; treating the manifest as absent",
            hex::encode(key)
        );
        return None;
    }
    let mut list = m.output_paths.clone();
    list.extend(depfile.map(str::to_string));
    list.extend(m.empty_dir_outputs.iter().cloned());
    Some(list)
}

/// Two-pass restore (symlink-last), mirroring `try_restore`, for every
/// restore from the shared store. `hashes` (aligned with `paths`) is what the
/// unit's manifest records: the store controls an artifact's bytes and its
/// sidecar alike, so the sidecar's `VerifyingReader` (CS-0054) only catches
/// damage, and the recorded hash is what catches a rewrite. A file is pinned
/// in-stream by `restore_one`, before it reaches the output path; what that
/// cannot see is checked once everything is restored ([`matches_recorded`]).
/// `None` (no manifest, or one recording no hash) leaves only the sidecar.
fn restore_all(
    ctx: &RestoreCtx,
    cloud_k: &crate::cas_backend::CloudKey,
    paths: &[String],
    hashes: &[Option<u64>],
    working_dir: &std::path::Path,
) -> bool {
    let restored = restore_two_pass(ctx, paths.len(), |idx| {
        let path = &paths[idx];
        let artifact_k = crate::cas_backend::artifact_key(cloud_k, idx as u32, path);
        restore_one(ctx.backend, &artifact_k, path, working_dir, ctx.declared_outputs, hashes[idx])
    });
    // Both checks always run, in this order (see `try_restore`).
    let recorded_ok = matches_recorded(cloud_k, paths, hashes, working_dir);
    let links_ok = restored_links_reach_files(working_dir, paths);
    restored && links_ok && recorded_ok
}

/// What [`restore_one`]'s in-stream pin cannot judge: a path restored as a
/// link must reach bytes hashing to its recorded hash (the hash of a link
/// output is its target's content), and one restored as a directory must
/// record the hash-0 directory convention, so a store cannot turn a file into
/// a link to another output or into an empty directory. Regular files were
/// pinned already and are not read again. A link or directory that fails is
/// removed, as [`restored_links_reach_files`] does, so the rebuild that
/// follows never writes through it. The warning names the key only. Every
/// restore runs it, whatever else failed: [`try_restore`] against the local
/// entry's hashes, [`restore_all`] against the manifest's.
fn matches_recorded(
    cloud_k: &crate::cas_backend::CloudKey,
    paths: &[impl AsRef<str>],
    hashes: &[Option<u64>],
    working_dir: &Path,
) -> bool {
    let mut ok = true;
    for (p, h) in paths.iter().zip(hashes) {
        let Some(h) = *h else { continue };
        let rel = cook_contracts::pathlaw::normalize(Path::new(p.as_ref()));
        // A path `restore_one` refuses was never restored and is not ours to remove.
        if !restorable(p.as_ref()) || !no_link_on_the_way(working_dir, rel.parent().unwrap_or(Path::new(""))) {
            ok = false;
            continue;
        }
        let abs = working_dir.join(rel);
        let good = match std::fs::symlink_metadata(&abs) {
            Ok(m) if m.file_type().is_file() => true,
            Ok(m) if m.is_dir() => {
                let good = h == 0;
                if !good {
                    let _ = std::fs::remove_dir(&abs);
                }
                good
            }
            Ok(_) => {
                let good = hash_file(&abs) == Some(h);
                if !good {
                    let _ = std::fs::remove_file(&abs);
                }
                good
            }
            Err(_) => false,
        };
        ok &= good;
    }
    if !ok {
        tracing::warn!(
            "cache restore for key {}: an output does not match its recorded content hash; treating as miss",
            hex::encode(cloud_k)
        );
    }
    ok
}

/// Hash each declared input path's on-disk content, sorted ascending. Returns
/// None if any declared input is missing (the unit cannot be a clean hit).
pub fn hash_input_paths(input_paths: &[&str], working_dir: &std::path::Path) -> Option<Vec<u64>> {
    hash_input_paths_with(input_paths, working_dir, |_| None)
}

/// [`hash_input_paths`] where `predicted` may supply a path's hash (an upstream
/// output not on disk yet); the disk is read only for paths it declines.
pub fn hash_input_paths_with(
    input_paths: &[&str],
    working_dir: &std::path::Path,
    predicted: impl Fn(&str) -> Option<u64>,
) -> Option<Vec<u64>> {
    let mut hashes = input_paths
        .iter()
        .map(|p| predicted(p).or_else(|| hash_file(&working_dir.join(p))))
        .collect::<Option<Vec<u64>>>()?;
    hashes.sort();
    Some(hashes)
}

// COOK-360: `needs_rebuild_plate` lived here — the output-less rebuild check.
// It was `needs_rebuild_cook` with the output half deleted: the same three
// early-return predicates in the same order, the same `check_inputs` call,
// then a `StepEntry` with `outputs: vec![]`. It had no production caller,
// because at the time test units were cached in a separate store and nothing
// else declared no outputs. CS-0186 folded that store in here, and an
// observing unit is judged by `needs_rebuild_cook` with an empty output slice
// — exactly the path the copy hard-coded: the discovered-inputs block is
// skipped, output augmentation is skipped, the output-count check passes
// `0 == 0`, and the output walk is empty. The copy is deleted rather than
// rewired, and the one function judges both kinds.

#[cfg(test)]
#[path = "tests/check_tests.rs"]
mod tests;
