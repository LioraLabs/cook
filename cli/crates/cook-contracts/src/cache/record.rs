//! The pure rules a cache record is judged by: what a unit's declaration
//! admits, and which of its determinants moved.
//!
//! Everything here is a total function of its arguments. No filesystem, no
//! clock, no backend. That is the whole reason these rules live in this crate
//! rather than beside the code that stats and hashes: the judgment is shared
//! by every store, while observing the world and repairing it are not.
//!
//! Deliberately absent: the record itself. `cook_fingerprint::StepEntry` is
//! the recorded shape and `cook_cache` encodes it, because a record is only
//! meaningful next to the I/O that writes and reads it. This module held a
//! prototype `UnitRecord` and a wire format for it (COOK-360); CS-0186
//! withdrew the observation that was to be their reason for existing, at which
//! point the prototype was `StepEntry` with a key field, and it is deleted
//! rather than left as a second answer to a question already answered.
//!
//! The one invariant that prototype enforced — an observing unit must not have
//! recorded outputs — is not lost with it. It is enforced where a record is
//! read back, by the output-count comparison in
//! `cook_fingerprint::needs_rebuild_cook`: a declaration with no outputs meets
//! a record carrying some, the counts differ, and the unit rebuilds instead of
//! replaying. A named function asserting the same thing would have no caller.

use super::CacheMeta;

/// Whether a unit's cache hit restores bytes or replays a verdict.
///
/// Derived from the declaration (see [`effect_kind`]), never stored on a
/// record. Storing it would let the evidence contradict the declaration, and
/// there would then be no ground on which to prefer either (§17.1.1.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EffectKind {
    /// The unit declares output paths; a hit restores their bytes.
    Produced,
    /// The unit declares no output paths; a hit replays its verdict.
    Observed,
}

/// The declaration decides the effect kind. Pure, total, no I/O.
///
/// This is not a test-vs-cook distinction (CS-0186). A cacheable unit with no
/// declared outputs already exists outside tests — `build_local_cache_key` has
/// carried an empty-output branch since long before this rule was written down
/// — so the rule generalises an existing case rather than special-casing a
/// step kind.
pub fn effect_kind(meta: &CacheMeta) -> EffectKind {
    if meta.output_paths.is_empty() {
        EffectKind::Observed
    } else {
        EffectKind::Produced
    }
}

/// What kind of cache participation a unit's declaration admits.
///
/// Three states that the reference implementation long expressed as two, by
/// letting a missing [`CacheMeta`] stand for both "not cacheable" and "has no
/// outputs". Those are different claims: a chore body may never be cached at
/// all (§7.4), while a unit that declares no outputs is perfectly cacheable —
/// its hit simply replays a recorded verdict instead of restoring bytes.
///
/// Keeping them apart is also what lets a step kind be added later whose units
/// are output-less WITHOUT being tests: it is [`crate::StepKind`], not the
/// output list, that says how a unit is reported (§8.6, CS-0186).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Cacheability {
    /// Never cached. Chore bodies and interactive units.
    Uncacheable,
    /// Cached, with nothing in the artifact store: a hit replays the recorded
    /// verdict. Every unit declaring no outputs.
    ResultOnly,
    /// Cached, with artifacts to publish and restore.
    Artifacts,
}

/// The three-state rule, as a pure function over the declaration.
///
/// Defined in terms of [`effect_kind`] rather than repeating it: absence of a
/// declaration is the only thing this adds.
pub fn cacheability(meta: Option<&CacheMeta>) -> Cacheability {
    match meta {
        None => Cacheability::Uncacheable,
        Some(m) => match effect_kind(m) {
            EffectKind::Observed => Cacheability::ResultOnly,
            EffectKind::Produced => Cacheability::Artifacts,
        },
    }
}

/// Whether a unit has anything whose movement could invalidate a record of it
/// (§17.4 rule 1, CS-0138 generalised by CS-0186).
///
/// **Asked twice, over the same four terms.** Once at registration, over the
/// DECLARED input list, where it decides whether the unit gets a key at all;
/// and again when the unit is ready, over the RESOLVED one, where it decides
/// whether a key may be served. The two can disagree, and only in one
/// direction: a declaration is non-empty and resolves to nothing, which is what
/// a pattern covering a directory its producer left empty does. Asking only at
/// registration admits such a unit and then keys it on nothing at all — its
/// first verdict replayed for the life of the store, which is the false green
/// the rule exists to refuse, reached through a declaration rather than through
/// the absence of one.
///
/// Stated over all four terms rather than over inputs alone because a unit
/// fanned out over a bare `gather` may declare no file by design: its
/// member is an observable input (§17.1 observable 5) and is what it is keyed
/// on. A non-empty seal is likewise an observable input: its materialised
/// probe values move the unit's key (CS-0223).
pub fn has_something_to_key_on(
    output_count: usize,
    input_count: usize,
    member_keyed: bool,
    seal_keyed: bool,
) -> bool {
    output_count > 0 || input_count > 0 || member_keyed || seal_keyed
}

/// The three values whose movement invalidates a record, independent of any
/// file on disk.
///
/// Deliberately does NOT carry the cache key. Whether a store handed back the
/// record that was asked for is a question about the STORE, and it is a
/// different question with a different meaning when it fails. Conflating them
/// was tempting because both are cheap comparisons, but Cook's local index
/// keys on unit IDENTITY (§17.1.1.1) rather than on content, so a key match
/// there implies nothing about determinants and a determinant match implies
/// nothing about the key.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Determinants {
    command_hash: u64,
    env_contribution: u64,
    seal_contribution: u64,
}

impl Determinants {
    pub fn new(command_hash: u64, env_contribution: u64, seal_contribution: u64) -> Self {
        Self {
            command_hash,
            env_contribution,
            seal_contribution,
        }
    }

    pub fn command_hash(&self) -> u64 {
        self.command_hash
    }

    pub fn env_contribution(&self) -> u64 {
        self.env_contribution
    }

    pub fn seal_contribution(&self) -> u64 {
        self.seal_contribution
    }
}

/// Which determinant moved out from under a record.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeterminantDrift {
    CommandHash,
    Env,
    Seal,
}

/// The judgment every store shares, as a pure function.
///
/// Returns the first determinant that moved, or `None` when nothing did. Says
/// nothing whatever about files on disk: that is an OBSERVATION, and
/// observation belongs to the crates that own I/O. This is the judge half of
/// observe / judge / repair.
///
/// Order is command, env, seal — the live implementation's order — so the
/// reported cause stays stable now that this has replaced the hand-rolled
/// chains.
pub fn determinant_drift(
    stored: &Determinants,
    current: &Determinants,
) -> Option<DeterminantDrift> {
    if stored.command_hash != current.command_hash {
        return Some(DeterminantDrift::CommandHash);
    }
    if stored.env_contribution != current.env_contribution {
        return Some(DeterminantDrift::Env);
    }
    if stored.seal_contribution != current.seal_contribution {
        return Some(DeterminantDrift::Seal);
    }
    None
}

/// Bumped whenever the recorded shape or its meaning changes.
///
/// It continues the count `cook_fingerprint::record` used to own rather than
/// starting a fresh one, so the existing invalidate-on-bump path keeps working
/// and a new number cannot collide with an index already on disk. That name is
/// now a re-export of this constant, so 8 follows CS-0166's 7 and there is one
/// counter rather than a second one starting over. Superseded records are
/// DELETED, not migrated (CS-0166); nothing reads an older shape.
///
/// CS-0186 does NOT bump it, and the reason is worth keeping next to the
/// number. Folding observing units into this index changes which units write
/// records and under what identity, and it changes producing units' recorded
/// input sets (patterns expand, duplicates drop, `consumes` can narrow) — but
/// it changes no recorded SHAPE, which is what a version exists to reject. An
/// old binary and a new one sharing a `.cook` each judge the other's record
/// stale and rebuild: correct, and slower, which is what a cache is allowed to
/// be. The bump comes with whatever answers §17.1.1.1's payload question.
///
/// There were two of these. This counter versioned the step index while the
/// removed test-result store carried its own, so two stores holding the same
/// kind of thing were free to disagree about what shape it had, and a change
/// to one could not invalidate the other. One store now, and one version.
///
/// 9 → 10 (CS-0204). A step record gains a module-record slice
/// (`StepEntry::module_inputs`) and the shared key folds the content of the
/// modules a unit loaded. Both halves are exactly what a version exists to
/// reject: an index written by 9 has no module slice to decode, and an entry
/// published by 9 sits at a key composed from fewer terms, so a 10 reading
/// either would be reading a record that means something else. Superseded
/// indexes are swept, not migrated (CS-0166).
///
/// 10 → 11 (CS-0223). A non-empty seal set can mint a cache key even when
/// the unit has no files, outputs, or materialised member. Reject every entry
/// addressed under the old keyability rule.
/// 11 → 12: local file records carry strong metadata observations. Old mtime-only
/// observations cannot authorize a content-hash shortcut.
///
/// 12 → 13 (CS-0279). The determinant manifest records each output's content
/// hash, which consumers fold into dependents' keys. Every shared key moves, so
/// no manifest written without those hashes is ever read. Superseded indexes
/// are swept, not migrated (CS-0166).
pub const RECORD_SCHEMA_VERSION: u32 = 13;

#[cfg(test)]
#[path = "tests/record_tests.rs"]
mod tests;
