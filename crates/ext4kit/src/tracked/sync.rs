//! Working-tree capture and tracking rebase, the ext4kit side of a
//! wrapper's `sync`.
//!
//! [`capture_working_tree`] turns a host checkout into one commit without
//! touching the caller's index, refs or files: every git command runs
//! against a throwaway copy of the real index, which is removed on every
//! path. [`rebase`] then makes that commit the new
//! `refs/ext4kit/<label>/base`, retires the old chain under `previous/`
//! and updates the sidecar, without opening the image.
//!
//! The invariant the two share with `create` and `snapshot` is tested
//! end to end: a tree whose content equals a capture's tree must snapshot
//! to no changes against a base of that capture. Capture therefore uses
//! git's own `add -A` conversion rules, while create and snapshot use
//! ext4kit's mirror of them, and only the end-to-end test keeps the two
//! implementations in line.

use super::{
    commit::Budget,
    names::{self, NameClass},
    normalize_host_path,
    refs::{self, TrackedRefs},
    same_repository,
    sidecar::Sidecar,
    unix_now,
};
use crate::events::{Events, Phase, Reporter, Warning};
use crate::{
    budget::BudgetExceeded,
    error::{Error, RebaseRefusal},
    host::git::{
        IndexEntry, RawChange, Repo, StatusEntry, TreeEntry, git_available, worktree_path,
    },
};
use anyhow::Result as AnyResult;
use std::{
    collections::{HashMap, HashSet},
    fmt, fs, io,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};

/// The commit message every capture writes.
const CAPTURE_MESSAGE: &str = "ext4kit: captured working tree";

/// The switches of one working-tree capture.
///
/// Every `None` is the safe default: the same per-blob limit `create`
/// uses, no total limit, the current time and no callbacks.
#[derive(Clone, Default)]
pub struct CaptureOptions {
    /// Per-blob limit. `None` means
    /// [`DEFAULT_MAX_BLOB_BYTES`](super::snapshot::DEFAULT_MAX_BLOB_BYTES),
    /// what `create` uses.
    pub max_blob_bytes: Option<u64>,
    /// Total bytes the captured blobs may add up to. `None` means
    /// unlimited; a wrapper with an image budget passes the image size,
    /// like `create`.
    pub max_total_bytes: Option<u64>,
    /// Stamp the capture commit with this time. `None` means now.
    pub unix_time: Option<u64>,
    /// Progress callbacks; a capture emits [`Phase::Scanning`].
    pub events: Option<Arc<dyn Events>>,
}

/// What kind of change one path is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChangeKind {
    /// The path did not exist at `HEAD`.
    Added,
    /// The path exists at `HEAD` with different content.
    Modified,
    /// The path no longer exists in the working tree.
    Deleted,
}

/// One path the capture changed relative to `HEAD`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChangedPath {
    /// The repository-relative path, lossily decoded for display.
    pub path: String,
    /// What kind of change the path is.
    pub kind: ChangeKind,
    /// The blob the path holds after the capture; `None` for a deletion.
    pub blob: Option<String>,
}

/// The result of a working-tree capture.
#[derive(Clone, Debug)]
pub struct Wip {
    /// The repository root, normalized like the sidecar's mapping paths.
    pub root: String,
    /// `HEAD`'s commit, or `None` in an unborn repository.
    pub head: Option<String>,
    /// The capture commit: `tree` is the working tree, parented on `head`.
    pub commit: String,
    /// The captured tree.
    pub tree: String,
    /// Whether `tree` differs from `HEAD`'s tree.
    pub dirty: bool,
    /// Every path that changed relative to `HEAD`.
    pub changed: Vec<ChangedPath>,
    /// Oversized files whose current content was not captured, with their
    /// working-tree size. A tracked path keeps `HEAD`'s blob.
    pub left_out: Vec<(String, u64)>,
    /// Everything the run recorded without failing it.
    pub warnings: Vec<Warning>,
}

/// Captures `repo`'s working tree into a commit, leaving the host state
/// untouched.
///
/// The real index, every ref and the working tree are byte-identical
/// afterwards. The commit holds staged changes, unstaged changes,
/// deletions and untracked non-ignored files, converted by git's own
/// clean filters and `core.autocrlf`; `HEAD`'s gitlink entries are kept
/// unchanged, so a moved submodule checkout is never recorded. A clean
/// tree still produces a commit (whose tree equals `HEAD`'s), so a caller
/// has one code path.
///
/// A working tree whose changed blobs exceed `options.max_total_bytes`
/// fails with [`Error::BudgetExceeded`] and writes no commit.
///
/// **Blocking.** The call is synchronous and runs git on the calling
/// thread.
pub fn capture_working_tree(repo: &Path, options: &CaptureOptions) -> Result<Wip, Error> {
    if !git_available() {
        return Err(Error::GitUnavailable);
    }
    let reporter = Reporter::new(options.events.clone());
    reporter.phase(Phase::Scanning);
    // A capture covers the whole checkout, and every path it reports is
    // repository-relative. Refuse a subdirectory instead of silently
    // capturing only its contents.
    let given = Repo::at(repo);
    let Some(toplevel) = given.toplevel().map_err(capture_error)? else {
        return Err(Error::InvalidInput(format!(
            "{} is not inside a git working tree",
            given.root.display()
        )));
    };
    if !same_repository(&given.root.to_string_lossy(), &toplevel.to_string_lossy()) {
        return Err(Error::InvalidInput(format!(
            "a working-tree capture needs the repository root {}, but was given {}",
            toplevel.display(),
            given.root.display()
        )));
    }
    let repo = Repo::at(toplevel);
    let root = normalize_host_path(&repo.root);
    let index = repo.index_path().map_err(capture_error)?;
    let temp = TempIndex::new(&index).map_err(|source| Error::Io {
        context: "cannot copy the repository index for the capture".to_owned(),
        source,
    })?;
    let head = repo.head_commit().map_err(capture_error)?;
    let head_entries = match &head {
        Some(head) => repo.ls_tree(head).map_err(capture_error)?,
        None => Vec::new(),
    };
    let head_non_trees: HashMap<Vec<u8>, &TreeEntry> = head_entries
        .iter()
        .filter(|entry| !entry.is_tree())
        .map(|entry| (entry.raw_path.clone(), entry))
        .collect();
    let max_blob_bytes = options
        .max_blob_bytes
        .unwrap_or(super::snapshot::DEFAULT_MAX_BLOB_BYTES);

    // Size the changes before `add`, so the per-run budget can abort
    // before any blob reaches the object store, and so an oversized path
    // can be excluded from the add in the first place.
    let status = repo.status_entries(temp.path()).map_err(capture_error)?;
    let mut budget = options.max_total_bytes.map(Budget::new);
    let mut excluded: Vec<Vec<u8>> = Vec::new();
    let mut restore_oversized: Vec<Vec<u8>> = Vec::new();
    let mut drop_oversized: Vec<Vec<u8>> = Vec::new();
    let mut left_out = Vec::new();
    for entry in &status {
        if !captures_content(entry) {
            continue;
        }
        let path = worktree_path(&repo.root, &entry.path);
        let Ok(metadata) = fs::symlink_metadata(&path) else {
            continue;
        };
        // A submodule is a directory; a symlink's blob is its target, not
        // the file length, and neither counts against the limits.
        if metadata.is_dir() || metadata.file_type().is_symlink() {
            continue;
        }
        let size = metadata.len();
        if size > max_blob_bytes {
            excluded.push(entry.path.clone());
            if head_non_trees.contains_key(&entry.path) {
                restore_oversized.push(entry.path.clone());
            } else {
                drop_oversized.push(entry.path.clone());
            }
            left_out.push((String::from_utf8_lossy(&entry.path).into_owned(), size));
            continue;
        }
        if let Some(budget) = budget.as_mut() {
            let display = String::from_utf8_lossy(&entry.path);
            if let Err(error) = budget.reserve(&display, size) {
                return Err(budget_failure(error));
            }
        }
    }

    // `git add` reads the CRLF state of the index entry to decide whether
    // `text=auto`/`autocrlf` converts a file, while `create` and `snapshot`
    // read the fixed `HEAD`/`base^` tree. Reset the temporary index to
    // HEAD's blobs first, so both implementations see the same reference;
    // `add -A` then re-stages the working-tree content. Unchanged entries
    // keep their stat cache.
    reset_index_to_head(&repo, temp.path(), &head_non_trees).map_err(capture_error)?;
    repo.add_all(temp.path(), &excluded)
        .map_err(capture_error)?;
    repo.remove_index_entries(temp.path(), &drop_oversized)
        .map_err(capture_error)?;
    // A tracked path over the limit keeps HEAD's version, exactly like
    // `create`'s baseline.
    let restore: Vec<IndexEntry> = restore_oversized
        .iter()
        .filter_map(|path| head_non_trees.get(path))
        .map(|entry| IndexEntry {
            mode: entry.mode.clone(),
            sha: entry.sha.clone(),
            path: entry.raw_path.clone(),
        })
        .collect();
    repo.update_index_entries(temp.path(), &restore)
        .map_err(capture_error)?;

    keep_head_gitlinks(&repo, temp.path(), &head_entries).map_err(capture_error)?;

    // Names ext4kit never lets into a tree (`.git` aliases and names the
    // kernel cannot produce) must not end up in the capture either.
    let index_entries = repo.index_entries(temp.path()).map_err(capture_error)?;
    let forbidden: Vec<Vec<u8>> = index_entries
        .iter()
        .filter(|entry| {
            matches!(
                class_of(&entry.path, entry.mode == "120000"),
                NameClass::Corrupted | NameClass::NeverInTree
            )
        })
        .map(|entry| entry.path.clone())
        .collect();
    repo.remove_index_entries(temp.path(), &forbidden)
        .map_err(capture_error)?;

    // A HEAD path that cannot exist on this host is absent from the add
    // only because the host cannot write it. Keep it where git itself
    // still accepts it, mirroring `create`'s carry-forward rule; the rest
    // is reported as deleted by the snapshot, as create reports it.
    restore_incompatible(&repo, temp.path(), &head_entries, &index_entries)
        .map_err(capture_error)?;

    let tree = repo.write_tree(temp.path()).map_err(capture_error)?;
    let unix_time = options.unix_time.unwrap_or_else(unix_now);
    let commit = repo
        .commit_tree(&tree, head.as_deref(), CAPTURE_MESSAGE, unix_time)
        .map_err(capture_error)?;
    let changed = changed_paths(&repo, head.as_deref(), &commit).map_err(capture_error)?;
    let dirty = !changed.is_empty();
    Ok(Wip {
        root,
        head,
        commit,
        tree,
        dirty,
        changed,
        left_out,
        warnings: reporter.into_warnings(),
    })
}

/// The switches of one tracking rebase.
#[derive(Clone, Default)]
pub struct RebaseOptions {
    /// The label whose chain is rebased; the sidecar must record it.
    pub label: String,
    /// The repositories to rebase, one transaction each.
    pub targets: Vec<RebaseTarget>,
    /// The `previous/<timestamp>/` generation. `None` means now; the
    /// first free generation at or after it is used.
    pub unix_time: Option<u64>,
    /// Progress callbacks; a rebase emits [`Phase::Publishing`].
    pub events: Option<Arc<dyn Events>>,
}

/// One repository's new baseline.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RebaseTarget {
    /// The repository root, as the sidecar records it.
    pub root: String,
    /// The captured commit to make the new base.
    pub new_base: String,
    /// Whether the capture was dirty, recorded in the sidecar.
    pub dirty: bool,
    /// The base the caller saw before syncing; the transaction fails when
    /// the ref no longer holds it.
    pub expected_base: String,
}

/// What a rebase did, across every requested repository.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RebaseReport {
    /// One entry per target, in request order.
    pub repos: Vec<RepoRebase>,
    /// Everything the run recorded without failing it.
    pub warnings: Vec<Warning>,
}

/// One repository's rebase result.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RepoRebase {
    /// The repository root, normalized like the mapping host paths.
    pub root: String,
    /// The full ref names of this image's chain in that repository.
    pub refs: TrackedRefs,
    /// What the rebase did in this repository.
    pub outcome: RebaseOutcome,
}

/// What happened to one repository.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RebaseOutcome {
    /// The base moved; the old chain is recoverable under `previous/` at
    /// the listed `(ref, sha)` pairs.
    Rebased {
        /// The retired `(ref, sha)` pairs moved under `previous/`.
        previous: Vec<(String, String)>,
    },
    /// The rebase did not happen in this repository; nothing moved.
    Failed(RebaseFailure),
}

/// Why one repository did not rebase.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RebaseFailure {
    /// `base` no longer held `expected`, so the transaction moved nothing.
    BaseMoved {
        /// The base commit the caller saw when it captured.
        expected: String,
        /// The value read back after the failure; `None` when the ref is
        /// gone.
        found: Option<String>,
    },
    /// The checkout the sidecar records is missing.
    RepositoryMissing,
    /// A git command failed.
    Git(String),
}

impl fmt::Display for RebaseFailure {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::BaseMoved { expected, found } => match found {
                Some(found) => write!(
                    formatter,
                    "the base ref moved: expected {expected}, found {found}"
                ),
                None => write!(formatter, "the base ref is gone; expected {expected}"),
            },
            Self::RepositoryMissing => write!(formatter, "the repository checkout is missing"),
            Self::Git(reason) => write!(formatter, "git failed: {reason}"),
        }
    }
}

impl std::error::Error for RebaseFailure {}

/// Makes every target's `new_base` the label's base, retires the old
/// `base`/`head` under `previous/` and updates the sidecar.
///
/// The image is never opened: only its sidecar and the repositories are
/// read, so the call works while the VM holds the image. Every refusal
/// that would apply to the whole run is raised before any ref moves:
/// a sidecar label mismatch, an untracked root, an
/// `include_ignored` baseline, or a `new_base` that is not a commit with
/// at most one parent. Per-repository failures are reported and do not
/// undo the repositories that rebased; publication is not atomic across
/// repositories, exactly as for a snapshot.
///
/// A snapshot running at the same time publishes in one transaction that
/// verifies `base` and compare-and-swaps `head`; the rebase moves the base
/// and deletes `head` with its verified old value, so either check fails
/// and the snapshot reports `Concurrent` instead of publishing a chain on
/// top of the new base. That covers a first snapshot too, where there is
/// no `head` to lose the race. `pending/` is left alone.
///
/// **Blocking.** The call is synchronous and runs git on the calling
/// thread.
pub fn rebase(image: &Path, options: &RebaseOptions) -> Result<RebaseReport, Error> {
    let mut reporter = Reporter::new(options.events.clone());
    let mut sidecar = Sidecar::load(image)?;
    if sidecar.label != options.label {
        return Err(Error::RebaseRefused(RebaseRefusal::LabelMismatch {
            sidecar: sidecar.label.clone(),
            requested: options.label.clone(),
        }));
    }
    if sidecar.include_ignored {
        return Err(Error::RebaseRefused(RebaseRefusal::IncludeIgnored));
    }
    for target in &options.targets {
        if !sidecar
            .repos
            .iter()
            .any(|record| record.root == target.root)
        {
            return Err(Error::RebaseRefused(RebaseRefusal::UnknownRoot(
                target.root.clone(),
            )));
        }
    }
    if !git_available() {
        return Err(Error::GitUnavailable);
    }
    // Validate every new base before the first transaction: a bad capture
    // must not leave half the repositories rebased. A checkout that exists
    // as a directory but is no longer a repository is a per-repository
    // failure, not a validation error.
    let mut resolved_bases: Vec<Option<String>> = Vec::with_capacity(options.targets.len());
    for target in &options.targets {
        if !checkout_exists(&target.root) {
            resolved_bases.push(None);
            continue;
        }
        resolved_bases.push(Some(validate_new_base(&Repo::at(&target.root), target)?));
    }

    reporter.phase(Phase::Publishing);
    let refs = TrackedRefs::in_namespace(&sidecar.ref_namespace, &options.label);
    let timestamp = options.unix_time.unwrap_or_else(unix_now);
    let mut repos = Vec::with_capacity(options.targets.len());
    let mut any_rebased = false;
    for (target, new_base) in options.targets.iter().zip(&resolved_bases) {
        let outcome = match new_base {
            Some(new_base) if checkout_exists(&target.root) => {
                match rebase_one(&Repo::at(&target.root), &refs, target, new_base, timestamp) {
                    Ok(previous) => {
                        if let Some(record) = sidecar
                            .repos
                            .iter_mut()
                            .find(|record| record.root == target.root)
                        {
                            record.base_commit = new_base.clone();
                            record.dirty_at_create = target.dirty;
                        }
                        any_rebased = true;
                        RebaseOutcome::Rebased { previous }
                    }
                    Err(failure) => RebaseOutcome::Failed(failure),
                }
            }
            _ => RebaseOutcome::Failed(RebaseFailure::RepositoryMissing),
        };
        repos.push(RepoRebase {
            root: target.root.clone(),
            refs: refs.clone(),
            outcome,
        });
    }
    if any_rebased {
        sidecar.write(image).map_err(|source| {
            Error::Internal(source.context(format!(
                "cannot write the tracking sidecar {}",
                Sidecar::path_for(image).display()
            )))
        })?;
        // The report names the retired head SHAs, so it is stale now. It
        // is derived data: a removal failure is a warning, not an error.
        remove_snapshot_report(image, &mut reporter);
    }
    Ok(RebaseReport {
        repos,
        warnings: reporter.into_warnings(),
    })
}

/// Validates one target's base and returns the full commit id it resolves
/// to: a commit object with at most one parent. The caller stores the
/// resolved id, so a short prefix never reaches a ref or the sidecar.
fn validate_new_base(repo: &Repo, target: &RebaseTarget) -> Result<String, Error> {
    if target.new_base.is_empty()
        || target.new_base.len() > 64
        || !target.new_base.chars().all(|c| c.is_ascii_hexdigit())
    {
        return Err(bad_base(target, "it is not a commit id"));
    }
    let commit = match repo.rev_parse_optional(&format!("{}^{{commit}}", target.new_base)) {
        Ok(Some(commit)) => commit,
        Ok(None) => return Err(bad_base(target, "no such commit exists in the repository")),
        Err(error) => {
            return Err(Error::Internal(
                error.context("cannot validate the new base"),
            ));
        }
    };
    let parents = repo.parents(&commit).map_err(|error| {
        Error::Internal(error.context(format!("cannot read the parents of {commit}")))
    })?;
    if parents.len() > 1 {
        return Err(bad_base(
            target,
            &format!(
                "it has {} parents; a captured working tree has at most one",
                parents.len()
            ),
        ));
    }
    Ok(commit)
}

/// Whether `root` is the work-tree root of an existing repository. A
/// directory that is gone, or whose `.git` is gone and that no longer
/// belongs to a work tree, is a missing checkout rather than a run-level
/// failure. A subdirectory of another repository is not the recorded root
/// and is treated the same way.
fn checkout_exists(root: &str) -> bool {
    if !Path::new(root).is_dir() {
        return false;
    }
    match Repo::at(root).toplevel() {
        Ok(Some(toplevel)) => same_repository(root, &toplevel.to_string_lossy()),
        _ => false,
    }
}

fn bad_base(target: &RebaseTarget, reason: &str) -> Error {
    Error::RebaseRefused(RebaseRefusal::BadBase {
        root: target.root.clone(),
        commit: target.new_base.clone(),
        reason: reason.to_owned(),
    })
}

/// Rebases one repository in a single `update-ref --stdin` transaction
/// and returns the retired `(ref, sha)` pairs.
fn rebase_one(
    repo: &Repo,
    refs: &TrackedRefs,
    target: &RebaseTarget,
    new_base: &str,
    timestamp: u64,
) -> Result<Vec<(String, String)>, RebaseFailure> {
    let head = repo.rev_parse_optional(&refs.head).map_err(git_failure)?;
    let generation = refs::next_previous_generation(repo, refs, timestamp).map_err(git_failure)?;
    let mut values: Vec<(&str, &str)> = vec![("base", target.expected_base.as_str())];
    if let Some(head) = &head {
        values.push(("head", head.as_str()));
    }
    let (retire, previous) = refs::previous_creation(refs, generation, &values);
    // `update` both verifies the old value and moves the ref; a `create`
    // of an occupied generation fails the whole transaction.
    let mut transaction = format!(
        "update {} {} {}\n",
        refs.base, new_base, target.expected_base
    );
    transaction.push_str(&retire);
    if let Some(head) = &head {
        transaction.push_str(&format!("delete {} {head}\n", refs.head));
    }
    if let Err(error) = repo.update_ref_stdin(&transaction) {
        let found = repo.rev_parse_optional(&refs.base).ok().flatten();
        if found.as_deref() != Some(target.expected_base.as_str()) {
            return Err(RebaseFailure::BaseMoved {
                expected: target.expected_base.clone(),
                found,
            });
        }
        return Err(RebaseFailure::Git(format!("{error:#}")));
    }
    Ok(previous)
}

fn git_failure(error: anyhow::Error) -> RebaseFailure {
    RebaseFailure::Git(format!("{error:#}"))
}

fn remove_snapshot_report(image: &Path, reporter: &mut Reporter) {
    let path = super::snapshot::report_path(image);
    match fs::remove_file(&path) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => reporter.warn(Warning::StaleReportNotRemoved {
            path,
            reason: error.to_string(),
        }),
    }
}

/// Whether a status record's final content will differ from `HEAD`, so its
/// working-tree size matters to the capture.
fn captures_content(entry: &StatusEntry) -> bool {
    // `??` is untracked; `!!` is never asked for.
    if entry.index == b'?' {
        return true;
    }
    // A deletion (staged or not) captures no content.
    if entry.index == b'D' || entry.worktree == b'D' {
        return false;
    }
    // Either side showing a change means the final tree differs from
    // HEAD: a staged addition or modification has an unchanged working
    // tree, but `add -A` still keeps the staged blob.
    entry.index != b' ' || entry.worktree != b' '
}

/// Makes the temporary index's tracked entries equal HEAD's blobs, keeping
/// the stat cache for entries that already match. This pins git's eol
/// reference to `HEAD`, the tree `create` and `snapshot` normalize against,
/// instead of whatever the user happened to stage. `add -A` then stages the
/// working-tree content again, so no change is lost.
fn reset_index_to_head(
    repo: &Repo,
    index: &Path,
    head_non_trees: &HashMap<Vec<u8>, &TreeEntry>,
) -> AnyResult<()> {
    let current = repo.index_entries(index)?;
    let mut present: HashSet<Vec<u8>> = HashSet::new();
    let mut updates = Vec::new();
    let mut removes = Vec::new();
    for entry in &current {
        present.insert(entry.path.clone());
        match head_non_trees.get(&entry.path) {
            Some(head) if head.mode == entry.mode && head.sha == entry.sha => {}
            Some(head) => updates.push(IndexEntry {
                mode: head.mode.clone(),
                sha: head.sha.clone(),
                path: entry.path.clone(),
            }),
            None => removes.push(entry.path.clone()),
        }
    }
    // A HEAD path the user staged away still has to supply the eol
    // reference when `add -A` brings the working-tree file back. Entries
    // the host cannot put in an index are left for the post-add probe.
    for (path, head) in head_non_trees {
        if present.contains(path) {
            continue;
        }
        if matches!(
            class_of(path, head.mode == "120000"),
            NameClass::IncompatibleHost | NameClass::Corrupted | NameClass::NeverInTree
        ) {
            continue;
        }
        updates.push(IndexEntry {
            mode: head.mode.clone(),
            sha: head.sha.clone(),
            path: path.clone(),
        });
    }
    repo.remove_index_entries(index, &removes)?;
    repo.update_index_entries(index, &updates)
}

/// Forces the index's gitlink entries to HEAD's: a submodule checkout that
/// moved is never recorded, and a nested repository that is not a gitlink
/// in HEAD never enters the tree.
fn keep_head_gitlinks(repo: &Repo, index: &Path, head_entries: &[TreeEntry]) -> AnyResult<()> {
    let head_gitlinks: Vec<&TreeEntry> = head_entries
        .iter()
        .filter(|entry| entry.is_gitlink())
        .collect();
    let head_paths: HashSet<&[u8]> = head_gitlinks
        .iter()
        .map(|entry| entry.raw_path.as_slice())
        .collect();
    let current = repo.index_entries(index)?;
    let new_gitlinks: Vec<Vec<u8>> = current
        .iter()
        .filter(|entry| entry.mode == "160000" && !head_paths.contains(entry.path.as_slice()))
        .map(|entry| entry.path.clone())
        .collect();
    repo.remove_index_entries(index, &new_gitlinks)?;

    // A gitlink whose name the host cannot represent still has to be probed
    // through `update-index`, exactly like `create`'s carry-forward.
    let (incompatible, restorable): (Vec<&TreeEntry>, Vec<&TreeEntry>) = head_gitlinks
        .into_iter()
        .partition(|entry| class_of(&entry.raw_path, false) == NameClass::IncompatibleHost);
    let restore: Vec<IndexEntry> = restorable
        .into_iter()
        .map(|entry| IndexEntry {
            mode: "160000".to_owned(),
            sha: entry.sha.clone(),
            path: entry.raw_path.clone(),
        })
        .collect();
    repo.update_index_entries(index, &restore)?;
    let probe: Vec<(String, String, Vec<u8>)> = incompatible
        .into_iter()
        .map(|entry| {
            (
                "160000".to_owned(),
                entry.sha.clone(),
                entry.raw_path.clone(),
            )
        })
        .collect();
    if probe.is_empty() {
        return Ok(());
    }
    let accepted = repo.accepted_tree_paths(&probe)?;
    let restore: Vec<IndexEntry> = probe
        .into_iter()
        .filter(|(_, _, path)| accepted.contains(path))
        .map(|(mode, sha, path)| IndexEntry { mode, sha, path })
        .collect();
    repo.update_index_entries(index, &restore)
}

/// Re-adds the HEAD entries the host cannot represent and whose absence is
/// therefore not a deletion, where git itself still accepts the path.
fn restore_incompatible(
    repo: &Repo,
    index: &Path,
    head_entries: &[TreeEntry],
    index_entries: &[IndexEntry],
) -> AnyResult<()> {
    let present: HashSet<&[u8]> = index_entries
        .iter()
        .map(|entry| entry.path.as_slice())
        .collect();
    let probe: Vec<(String, String, Vec<u8>)> = head_entries
        .iter()
        .filter(|entry| !entry.is_tree() && !entry.is_gitlink())
        .filter(|entry| !present.contains(entry.raw_path.as_slice()))
        .filter(|entry| {
            class_of(&entry.raw_path, entry.mode == "120000") == NameClass::IncompatibleHost
        })
        .map(|entry| {
            (
                entry.mode.clone(),
                entry.sha.clone(),
                entry.raw_path.clone(),
            )
        })
        .collect();
    if probe.is_empty() {
        return Ok(());
    }
    let accepted = repo.accepted_tree_paths(&probe)?;
    let restore: Vec<IndexEntry> = probe
        .into_iter()
        .filter(|(_, _, path)| accepted.contains(path))
        .map(|(mode, sha, path)| IndexEntry { mode, sha, path })
        .collect();
    repo.update_index_entries(index, &restore)
}

/// The most restrictive class of any component of `path`, mirroring the
/// walk's per-component rules: a path with one portability warning and one
/// host-incompatible component is host-incompatible.
fn class_of(path: &[u8], is_symlink: bool) -> NameClass {
    fn rank(class: NameClass) -> u8 {
        match class {
            NameClass::Keep => 0,
            NameClass::PortabilityWarning => 1,
            NameClass::IncompatibleHost => 2,
            NameClass::NeverInTree => 3,
            NameClass::Corrupted => 4,
        }
    }
    let mut class = NameClass::Keep;
    let mut components = path.split(|&byte| byte == b'/').peekable();
    while let Some(component) = components.next() {
        let last = components.peek().is_none();
        let verdict = names::validate_component(component, is_symlink && last);
        if rank(verdict.class) > rank(class) {
            class = verdict.class;
        }
    }
    class
}

/// The paths that differ between `head` and `commit`, with their new blob.
fn changed_paths(repo: &Repo, head: Option<&str>, commit: &str) -> AnyResult<Vec<ChangedPath>> {
    Ok(repo
        .raw_changes(head, commit)?
        .into_iter()
        .map(|change: RawChange| {
            let deleted = change.status == 'D' || change.new_sha.chars().all(|digit| digit == '0');
            ChangedPath {
                path: String::from_utf8_lossy(&change.path).into_owned(),
                kind: if deleted {
                    ChangeKind::Deleted
                } else if change.status == 'A' {
                    ChangeKind::Added
                } else {
                    ChangeKind::Modified
                },
                blob: (!deleted).then_some(change.new_sha),
            }
        })
        .collect())
}

fn capture_error(error: anyhow::Error) -> Error {
    Error::Internal(error.context("cannot capture the working tree"))
}

fn budget_failure(error: anyhow::Error) -> Error {
    match error.downcast::<BudgetExceeded>() {
        Ok(exceeded) => Error::BudgetExceeded(exceeded),
        Err(other) => Error::Internal(other),
    }
}

/// A throwaway copy of the repository index, removed on every path,
/// including a panic.
struct TempIndex {
    path: PathBuf,
}

impl TempIndex {
    fn new(source: &Path) -> io::Result<Self> {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "ext4kit-capture-{}-{}.idx",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        match fs::copy(source, &path) {
            Ok(_) => {
                // fs::copy does not carry the modification time on Unix,
                // and git's racy check trusts it: a newer copy would let a
                // same-size edit made in the last index's second slip past
                // `add`. Keep the original time.
                let modified = fs::metadata(source)?.modified()?;
                fs::OpenOptions::new()
                    .write(true)
                    .open(&path)?
                    .set_modified(modified)?;
            }
            // A repository with nothing staged yet has no index file;
            // git treats a missing `GIT_INDEX_FILE` as an empty index.
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        Ok(Self { path })
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempIndex {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
        // A killed `git add` may leave its lock behind; it belongs to the
        // copy, never the real index.
        let mut lock = self.path.clone().into_os_string();
        lock.push(".lock");
        let _ = fs::remove_file(PathBuf::from(lock));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::host::git::test_support::repo_fixture;
    use std::process::Command;

    fn succeeds(repo: &Path, args: &[&str]) {
        let output = Command::new("git")
            .arg("-C")
            .arg(repo)
            .args(args)
            .output()
            .expect("git runs");
        assert!(
            output.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[test]
    fn capture_keeps_the_host_index_and_refs_untouched() {
        let Some((_directory, repo)) = repo_fixture(&[("a.txt", "a\n")]) else {
            return;
        };
        let index = repo.root.join(".git/index");
        let index_before = fs::read(&index).unwrap();
        let refs_before = repo.refs_with_prefix("refs/").unwrap();
        fs::write(repo.root.join("a.txt"), "changed\n").unwrap();
        fs::write(repo.root.join("untracked.txt"), "new\n").unwrap();

        let wip = capture_working_tree(&repo.root, &CaptureOptions::default()).unwrap();

        assert_eq!(
            fs::read(&index).unwrap(),
            index_before,
            "the index is untouched"
        );
        assert!(!repo.root.join(".git/index.lock").exists());
        assert_eq!(repo.refs_with_prefix("refs/").unwrap(), refs_before);
        assert!(wip.dirty, "{wip:?}");
        assert_eq!(wip.head.as_deref(), repo.head_commit().unwrap().as_deref());
    }

    fn git_bytes(repo: &Path, args: &[&str]) -> Vec<u8> {
        let output = Command::new("git")
            .arg("-C")
            .arg(repo)
            .args(args)
            .output()
            .expect("git runs");
        assert!(
            output.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        output.stdout
    }

    #[test]
    fn capture_uses_heads_crlf_state_as_the_conversion_reference() {
        let Some((_directory, repo)) = repo_fixture(&[("a.txt", "a\r\nb\r\n")]) else {
            return;
        };
        // `repo_fixture` commits with autocrlf=false, so HEAD stores CRLF.
        succeeds(&repo.root, &["config", "core.autocrlf", "true"]);
        // Stage an LF blob: the index's CRLF state now disagrees with
        // HEAD, which is where git's `add` and ext4kit would diverge.
        let lf = {
            let mut child = Command::new("git")
                .arg("-C")
                .arg(&repo.root)
                .args(["hash-object", "-w", "--stdin"])
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::piped())
                .spawn()
                .unwrap();
            use std::io::Write;
            child.stdin.take().unwrap().write_all(b"a\nb\n").unwrap();
            String::from_utf8_lossy(&child.wait_with_output().unwrap().stdout)
                .trim()
                .to_owned()
        };
        succeeds(
            &repo.root,
            &["update-index", "--cacheinfo", &format!("100644,{lf},a.txt")],
        );
        fs::write(repo.root.join("a.txt"), "x\r\ny\r\n").unwrap();

        let wip = capture_working_tree(&repo.root, &CaptureOptions::default()).unwrap();

        assert_eq!(
            git_bytes(
                &repo.root,
                &["cat-file", "-p", &format!("{}:a.txt", wip.commit)]
            ),
            b"x\r\ny\r\n",
            "HEAD's CRLF state decides the conversion, not the staged blob"
        );
    }

    #[test]
    fn capture_refuses_a_subdirectory_and_a_non_repository() {
        let Some((_directory, repo)) = repo_fixture(&[("sub/a.txt", "a\n")]) else {
            return;
        };
        let error =
            capture_working_tree(&repo.root.join("sub"), &CaptureOptions::default()).unwrap_err();
        assert!(matches!(error, Error::InvalidInput(_)), "{error:?}");
        let outside = tempfile::tempdir().unwrap();
        let error = capture_working_tree(outside.path(), &CaptureOptions::default()).unwrap_err();
        assert!(matches!(error, Error::InvalidInput(_)), "{error:?}");
    }

    #[test]
    fn a_clean_tree_captures_an_unchanged_commit() {
        let Some((_directory, repo)) = repo_fixture(&[("a.txt", "a\n")]) else {
            return;
        };
        let head = repo.head_commit().unwrap().unwrap();
        let wip = capture_working_tree(&repo.root, &CaptureOptions::default()).unwrap();
        assert!(!wip.dirty);
        assert!(wip.changed.is_empty());
        assert_eq!(wip.tree, repo.tree_oid(&head).unwrap());
        assert_eq!(
            repo.parents(&wip.commit).unwrap(),
            vec![head],
            "the capture is parented on HEAD"
        );
    }

    #[test]
    fn an_unborn_repository_captures_without_a_parent() {
        let Some((directory, _)) = repo_fixture(&[("a.txt", "a\n")]) else {
            return;
        };
        // A fresh repository with no commit: `repo_fixture` always makes
        // one, so start a second one without it.
        let root = directory.path().join("unborn");
        fs::create_dir_all(&root).unwrap();
        succeeds(&root, &["init", "--quiet"]);
        fs::write(root.join("a.txt"), "a\n").unwrap();
        let wip = capture_working_tree(&root, &CaptureOptions::default()).unwrap();
        assert!(wip.head.is_none());
        assert!(wip.dirty);
        assert!(repo_parents_empty(&root, &wip.commit));
    }

    fn repo_parents_empty(root: &Path, commit: &str) -> bool {
        Repo::at(root).parents(commit).unwrap().is_empty()
    }

    #[test]
    fn a_capture_honors_the_total_budget_without_committing() {
        let Some((_directory, repo)) = repo_fixture(&[("a.txt", "a\n")]) else {
            return;
        };
        fs::write(repo.root.join("big.bin"), vec![b'x'; 4096]).unwrap();
        let objects_before = count_objects(&repo.root);
        let options = CaptureOptions {
            max_total_bytes: Some(16),
            unix_time: Some(1_700_000_000),
            ..Default::default()
        };
        let error = capture_working_tree(&repo.root, &options).unwrap_err();
        let Error::BudgetExceeded(exceeded) = error else {
            panic!("expected a budget failure, got {error}");
        };
        assert!(!exceeded.largest().is_empty());
        assert_eq!(count_objects(&repo.root), objects_before);
    }

    fn count_objects(root: &Path) -> usize {
        let output = Command::new("git")
            .arg("-C")
            .arg(root)
            .args(["count-objects", "-v"])
            .output()
            .unwrap();
        String::from_utf8_lossy(&output.stdout)
            .lines()
            .find_map(|line| line.strip_prefix("count: "))
            .and_then(|value| value.parse().ok())
            .unwrap_or(0)
    }

    #[test]
    fn an_oversized_untracked_file_is_left_out() {
        let Some((_directory, repo)) = repo_fixture(&[("a.txt", "a\n")]) else {
            return;
        };
        fs::write(repo.root.join("big.bin"), vec![b'x'; 4096]).unwrap();
        let options = CaptureOptions {
            max_blob_bytes: Some(1024),
            ..Default::default()
        };
        let objects_before = count_objects(&repo.root);
        let wip = capture_working_tree(&repo.root, &options).unwrap();
        assert_eq!(wip.left_out.len(), 1);
        assert_eq!(wip.left_out[0].0, "big.bin");
        assert!(wip.changed.iter().all(|change| change.path != "big.bin"));
        assert_eq!(
            count_objects(&repo.root),
            objects_before + 1,
            "only the capture commit is new; the oversized blob never reached the object store"
        );
    }

    #[test]
    fn an_oversized_tracked_file_keeps_heads_blob() {
        let Some((_directory, repo)) = repo_fixture(&[("a.bin", "old\n")]) else {
            return;
        };
        fs::write(repo.root.join("a.bin"), vec![b'x'; 4096]).unwrap();
        let options = CaptureOptions {
            max_blob_bytes: Some(1024),
            ..Default::default()
        };
        let wip = capture_working_tree(&repo.root, &options).unwrap();
        let head_blob = repo.rev_parse("HEAD:a.bin").unwrap();
        assert_eq!(wip.left_out.len(), 1);
        assert_eq!(wip.left_out[0].0, "a.bin");
        assert!(
            wip.changed.is_empty() && !wip.dirty,
            "keeping HEAD's blob leaves the tree unchanged"
        );
        let output = Command::new("git")
            .arg("-C")
            .arg(&repo.root)
            .args(["rev-parse", &format!("{}:a.bin", wip.commit)])
            .output()
            .unwrap();
        assert_eq!(
            String::from_utf8_lossy(&output.stdout).trim(),
            head_blob,
            "HEAD's blob survives the capture"
        );
    }

    #[test]
    fn rebase_writes_the_new_base_and_retires_the_old_chain() {
        let Some((directory, repo)) = repo_fixture(&[("a.txt", "a\n")]) else {
            return;
        };
        let head = repo.head_commit().unwrap().unwrap();
        let image = directory.path().join("out.img");
        write_sidecar(&image, &repo.root, &head);
        create_base_ref(&repo, &head);
        fs::write(repo.root.join("b.txt"), "b\n").unwrap();
        let wip = capture_working_tree(&repo.root, &CaptureOptions::default()).unwrap();
        let report = rebase(
            &image,
            &RebaseOptions {
                label: "out".to_owned(),
                targets: vec![RebaseTarget {
                    root: normalize_host_path(&repo.root),
                    // A short prefix is enough for the caller; the ref and
                    // the sidecar must hold the resolved id.
                    new_base: wip.commit[..12].to_owned(),
                    dirty: wip.dirty,
                    expected_base: head.clone(),
                }],
                unix_time: Some(1_700_000_000),
                events: None,
            },
        )
        .unwrap();
        assert_eq!(report.repos.len(), 1);
        let RebaseOutcome::Rebased { previous } = &report.repos[0].outcome else {
            panic!("expected a rebase, got {:?}", report.repos[0].outcome);
        };
        assert_eq!(
            previous,
            &vec![(
                "refs/ext4kit/out/previous/1700000000/base".to_owned(),
                head.clone()
            )]
        );
        assert_eq!(
            repo.rev_parse_optional("refs/ext4kit/out/base").unwrap(),
            Some(wip.commit.clone())
        );
        assert_eq!(
            repo.rev_parse_optional("refs/ext4kit/out/head").unwrap(),
            None
        );
        let sidecar = Sidecar::load(&image).unwrap();
        assert_eq!(sidecar.repos[0].base_commit, wip.commit);
    }

    #[test]
    fn a_moved_base_fails_without_touching_the_refs() {
        let Some((directory, repo)) = repo_fixture(&[("a.txt", "a\n")]) else {
            return;
        };
        let head = repo.head_commit().unwrap().unwrap();
        let image = directory.path().join("out.img");
        write_sidecar(&image, &repo.root, &head);
        create_base_ref(&repo, &head);
        fs::write(repo.root.join("b.txt"), "b\n").unwrap();
        let wip = capture_working_tree(&repo.root, &CaptureOptions::default()).unwrap();
        let report = rebase(
            &image,
            &RebaseOptions {
                label: "out".to_owned(),
                targets: vec![RebaseTarget {
                    root: normalize_host_path(&repo.root),
                    new_base: wip.commit.clone(),
                    dirty: false,
                    expected_base: "f".repeat(40),
                }],
                unix_time: Some(1_700_000_000),
                events: None,
            },
        )
        .unwrap();
        let RebaseOutcome::Failed(RebaseFailure::BaseMoved { found, .. }) =
            &report.repos[0].outcome
        else {
            panic!("expected BaseMoved, got {:?}", report.repos[0].outcome);
        };
        assert_eq!(found.as_deref(), Some(head.as_str()));
        assert_eq!(
            repo.rev_parse_optional("refs/ext4kit/out/base").unwrap(),
            Some(head.clone()),
            "the base is untouched"
        );
        assert_eq!(
            Sidecar::load(&image).unwrap().repos[0].base_commit,
            head,
            "the sidecar record is untouched"
        );
    }

    #[test]
    fn a_checkout_without_git_is_a_per_repository_failure() {
        let Some((directory, repo)) = repo_fixture(&[("a.txt", "a\n")]) else {
            return;
        };
        let head = repo.head_commit().unwrap().unwrap();
        let image = directory.path().join("out.img");
        write_sidecar(&image, &repo.root, &head);
        create_base_ref(&repo, &head);
        fs::remove_dir_all(repo.root.join(".git")).unwrap();

        let report = rebase(
            &image,
            &RebaseOptions {
                label: "out".to_owned(),
                targets: vec![RebaseTarget {
                    root: normalize_host_path(&repo.root),
                    new_base: head.clone(),
                    dirty: false,
                    expected_base: head,
                }],
                unix_time: Some(1_700_000_000),
                events: None,
            },
        )
        .expect("a missing checkout does not fail the whole run");
        assert!(matches!(
            report.repos[0].outcome,
            RebaseOutcome::Failed(RebaseFailure::RepositoryMissing)
        ));
    }

    #[test]
    fn refusals_fire_before_any_ref_moves() {
        let Some((directory, repo)) = repo_fixture(&[("a.txt", "a\n")]) else {
            return;
        };
        let head = repo.head_commit().unwrap().unwrap();
        let image = directory.path().join("out.img");
        write_sidecar(&image, &repo.root, &head);
        create_base_ref(&repo, &head);

        let target = |root: &str| RebaseTarget {
            root: root.to_owned(),
            new_base: head.clone(),
            dirty: false,
            expected_base: head.clone(),
        };
        let options = |label: &str, targets: Vec<RebaseTarget>| RebaseOptions {
            label: label.to_owned(),
            targets,
            unix_time: Some(1_700_000_000),
            events: None,
        };
        let root = normalize_host_path(&repo.root);

        let error = rebase(&image, &options("other", vec![target(&root)])).unwrap_err();
        assert!(matches!(
            error,
            Error::RebaseRefused(RebaseRefusal::LabelMismatch { .. })
        ));
        let error = rebase(&image, &options("out", vec![target("C:/nope")])).unwrap_err();
        assert!(matches!(
            error,
            Error::RebaseRefused(RebaseRefusal::UnknownRoot(_))
        ));
        // `head` is a root commit: give it two parents by copying its line
        // with a second `parent` header.
        let two_parent = two_parent_commit(&repo, &head);
        let error = rebase(
            &image,
            &options(
                "out",
                vec![RebaseTarget {
                    new_base: two_parent,
                    ..target(&root)
                }],
            ),
        )
        .unwrap_err();
        assert!(matches!(
            error,
            Error::RebaseRefused(RebaseRefusal::BadBase { .. })
        ));
        assert_eq!(
            repo.rev_parse_optional("refs/ext4kit/out/base").unwrap(),
            Some(head)
        );
    }

    fn two_parent_commit(repo: &Repo, head: &str) -> String {
        let raw = format!("{head}^{{commit}}");
        let output = Command::new("git")
            .arg("-C")
            .arg(&repo.root)
            .args(["cat-file", "commit", &raw])
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&output.stdout).into_owned();
        let mut body = String::new();
        for line in text.lines() {
            body.push_str(line);
            body.push('\n');
            if line.starts_with("tree ") {
                body.push_str(&format!("parent {head}\nparent {head}\n"));
            }
        }
        let mut child = Command::new("git")
            .arg("-C")
            .arg(&repo.root)
            .args(["hash-object", "-t", "commit", "-w", "--stdin"])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        use std::io::Write;
        child
            .stdin
            .take()
            .unwrap()
            .write_all(body.as_bytes())
            .unwrap();
        let output = child.wait_with_output().unwrap();
        assert!(output.status.success());
        String::from_utf8_lossy(&output.stdout).trim().to_owned()
    }

    fn create_base_ref(repo: &Repo, head: &str) {
        repo.update_ref_stdin(&format!("create refs/ext4kit/out/base {head}\n"))
            .unwrap();
    }

    fn write_sidecar(image: &Path, root: &Path, base: &str) {
        Sidecar {
            tool: "ext4kit test".to_owned(),
            created_unix: 0,
            image_uuid: "0".repeat(32),
            label: "out".to_owned(),
            ref_namespace: crate::tracked::refs::DEFAULT_NAMESPACE.to_owned(),
            include_ignored: false,
            mappings: Vec::new(),
            repos: vec![super::super::sidecar::RepoRecord {
                root: normalize_host_path(root),
                base_commit: base.to_owned(),
                dirty_at_create: false,
            }],
        }
        .write(image)
        .unwrap();
    }
}
