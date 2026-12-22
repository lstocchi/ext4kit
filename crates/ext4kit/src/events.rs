//! The callbacks and warnings the library emits instead of printing.
//!
//! The types live here rather than in [`crate::api`] so the core, OCI and
//! tracked layers, which discover most of these conditions, can name them;
//! the API re-exports them, and that is the path a wrapper uses. Nothing
//! in this module or its callers writes to the terminal: [`Events`] is the
//! only channel out, and [`Warning`] is the data that flows through it.

// Re-exported by `crate::api`, so every item and field must be documented.
#![warn(missing_docs)]

use std::{fmt, path::PathBuf, sync::Arc};

/// Where a create or snapshot run is, for a caller that shows progress.
///
/// The phases of one operation are emitted in order and never overlap.
/// `Importing` is not necessarily every entry: it counts the units the
/// run knows about before it starts (create counts its host additions).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Phase {
    /// Walking a host tree to measure it.
    Scanning,
    /// Fetching and applying a base image (engine or registry).
    Pulling,
    /// Importing host content; `done` of `total` units are complete.
    Importing {
        /// The units already imported.
        done: u64,
        /// The units the run counted before it started.
        total: u64,
    },
    /// Streaming image content into a snapshot commit.
    Streaming,
    /// Writing refs and the sidecar.
    Publishing,
}

/// Callbacks a caller may observe a run with.
///
/// The defaults do nothing, so an implementer only overrides what it
/// needs. Callbacks run inline with the work, on whatever thread called
/// the operation; they must return quickly and must not assume a
/// thread-local or an active runtime. Calls never overlap.
pub trait Events: Send + Sync {
    /// Something went wrong without failing the operation.
    fn warning(&self, _warning: &Warning) {}

    /// The run entered a phase.
    fn phase(&self, _phase: Phase) {}
}

/// Every warning the library used to print, as data.
///
/// Wrappers branch on the variant; the display text is for people. No
/// variant carries a CLI flag, and a variant is added rather than reusing
/// a catch-all, so a wrapper's exhaustive match is checked by the
/// compiler when the library grows a case.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Warning {
    // --- create: tracking ---
    /// Tracking failed after the image was written, and the caller asked
    /// for the create to continue untracked
    /// (`TrackingOptions::allow_untracked`). The image exists;
    /// `CreateReport::tracking` is `None`.
    TrackingUnavailable {
        /// The image that was written without tracking.
        image: PathBuf,
        /// Why the tracking step failed.
        reason: String,
    },
    /// A stale snapshot report could not be removed while retiring the old
    /// tracking state. The report is derived data, so this never fails the
    /// create.
    StaleReportNotRemoved {
        /// The report file that could not be removed.
        path: PathBuf,
        /// Why the removal failed.
        reason: String,
    },
    /// An explicit size is below the base image's own estimate. The image
    /// is still built at the requested size.
    SizeBelowEstimate {
        /// The size the caller asked for.
        requested_mib: u64,
        /// The size the base image needs by its own estimate.
        estimate_mib: u64,
    },
    /// A base ref this run created could not be removed after tracking
    /// failed, so a retry has to delete it.
    PartialRefCleanup {
        /// The repository holding the ref.
        repo: String,
        /// Why the removal failed.
        reason: String,
    },
    /// The create failed after it began writing the image (while importing,
    /// writing or tracking) and the image could not be removed, so it was
    /// left on disk.
    ImageNotRemoved {
        /// The partial image left at the output path.
        image: PathBuf,
        /// Why it could not be removed.
        reason: String,
    },
    /// The output's sidecar records a different image's UUID, so its refs
    /// are not this image's and are left alone.
    ForeignSidecar {
        /// The image whose sidecar is foreign.
        image: PathBuf,
        /// The UUID the sidecar records.
        recorded: String,
        /// The UUID the image holds.
        found: String,
    },
    /// Git is not on `PATH`, so this image is not tracked.
    GitNotOnPath {
        /// The image created without tracking.
        image: PathBuf,
    },
    /// Two `--add` targets overlap in the image, so this image is not
    /// tracked.
    OverlappingTargets {
        /// The image created without tracking.
        image: PathBuf,
    },
    /// Two tracked host sources overlap inside one repository, so this
    /// image is not tracked.
    OverlappingHostPaths {
        /// The image created without tracking.
        image: PathBuf,
    },
    /// A host source is not inside any git repository, so its mapping is
    /// not tracked.
    MappingNotInRepository {
        /// The host source that is outside every repository.
        source: PathBuf,
    },
    /// A host source could not be placed under the repository git found
    /// (a drive alias spells the paths differently), so its mapping is not
    /// tracked.
    MappingOutsideRepository {
        /// The host source that could not be placed.
        source: PathBuf,
        /// The repository root git reported.
        repository: PathBuf,
    },
    /// The repository had uncommitted changes at create; they are part of
    /// the baseline and block `cherry-pick` until committed or stashed.
    DirtyAtCreate {
        /// The repository that was dirty.
        repo: String,
    },
    /// `git status` failed (for example, a required clean filter such as
    /// git-lfs is missing), so whether the repository had uncommitted
    /// changes is unknown; the baseline is recorded as dirty.
    DirtyCheckFailed {
        /// The repository whose dirty check failed.
        repo: String,
        /// Why the dirty check failed.
        reason: String,
    },
    /// A well-known build artifact directory is neither ignored nor
    /// tracked, so it will appear in every snapshot diff.
    ArtifactDirectoryNotIgnored {
        /// The repository holding the directory.
        repo: String,
        /// The directory's name, e.g. `target`.
        directory: String,
    },
    /// The final snapshot published a crash-recovered image without a
    /// freeze guarantee.
    FinalSnapshotWithoutFreeze {
        /// The old image whose final snapshot published unrecovered.
        image: PathBuf,
    },
    /// The final snapshot could not publish in every repository; the
    /// re-create continued only because unsnapshotted changes were
    /// discarded.
    FinalSnapshotFailed {
        /// The old image whose final snapshot partially failed.
        image: PathBuf,
        /// What the failing repositories reported.
        reason: String,
    },
    /// No final snapshot could be taken at all; the re-create continued
    /// only because unsnapshotted changes were discarded.
    FinalSnapshotNotTaken {
        /// The old image that could not be snapshotted.
        image: PathBuf,
        /// Why the snapshot did not run.
        reason: String,
    },
    /// Unsnapshotted changes in the old image are being discarded.
    DiscardingUnsnapshotted {
        /// The old image whose changes are discarded.
        image: PathBuf,
    },
    /// A repository recorded in the sidecar no longer exists, so its
    /// previous refs cannot be moved.
    RepositoryMissing {
        /// The repository's recorded root.
        root: String,
        /// The label whose chain cannot be retired.
        label: String,
    },
    /// Git is not on `PATH`, so the old label's refs were left in place
    /// instead of moved under `previous/`. `chain` is the full chain
    /// prefix, e.g. `refs/ext4kit/out/`.
    RefsLeftInPlace {
        /// The old image whose refs were left in place.
        image: PathBuf,
        /// The full chain prefix, e.g. `refs/ext4kit/out/`.
        chain: String,
    },
    // --- core ---
    /// The output file could not be marked sparse, so it was written
    /// dense: correct, but slower and larger on disk.
    SparseFallback {
        /// The file written dense.
        path: PathBuf,
        /// Why it could not be marked sparse.
        reason: String,
    },
    /// A file's extended attribute was skipped because its name or value
    /// cannot be represented in the image.
    UnsupportedXattr {
        /// The xattr's name.
        name: String,
    },
}

/// Renders a warning for a person.
///
/// The text states the fact and names no CLI flag: a caller with its own
/// flags adds the advice next to them. `Display` is the only place the
/// text lives, so a wrapper that shows warnings needs nothing else.
impl fmt::Display for Warning {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TrackingUnavailable { image, reason } => write!(
                formatter,
                "warning: folder tracking is unavailable for {}: {reason}",
                image.display()
            ),
            Self::StaleReportNotRemoved { path, reason } => write!(
                formatter,
                "warning: cannot remove the stale snapshot report {}: {reason}",
                path.display()
            ),
            Self::SizeBelowEstimate {
                requested_mib,
                estimate_mib,
            } => write!(
                formatter,
                "warning: the requested size {requested_mib} MiB is below the base image \
                 estimate of {estimate_mib} MiB"
            ),
            Self::PartialRefCleanup { repo, reason } => write!(
                formatter,
                "warning: cannot remove the base refs in {repo}: {reason}"
            ),
            Self::ImageNotRemoved { image, reason } => write!(
                formatter,
                "warning: the create failed and {} could not be removed: {reason}",
                image.display()
            ),
            Self::ForeignSidecar {
                image,
                recorded,
                found,
            } => write!(
                formatter,
                "warning: the sidecar of {} records image {recorded} but the image is \
                 {found}; its refs are left alone",
                image.display()
            ),
            Self::GitNotOnPath { image } => write!(
                formatter,
                "warning: git is not on PATH; folder tracking is disabled for {}",
                image.display()
            ),
            Self::OverlappingTargets { image } => write!(
                formatter,
                "warning: overlapping add targets: folder tracking disabled for {}",
                image.display()
            ),
            Self::OverlappingHostPaths { image } => write!(
                formatter,
                "warning: overlapping add host paths in one repository: folder tracking \
                 disabled for {}",
                image.display()
            ),
            Self::MappingNotInRepository { source } => write!(
                formatter,
                "note: {} is not inside a git repository; this mapping is not tracked",
                source.display()
            ),
            Self::MappingOutsideRepository { source, repository } => write!(
                formatter,
                "note: cannot place {} under its repository {}; this mapping is not tracked",
                source.display(),
                repository.display()
            ),
            Self::DirtyAtCreate { repo } => write!(
                formatter,
                "warning: uncommitted changes in {repo} are part of the baseline. \
                 Commit or stash them before applying a snapshot: cherry-pick \
                 refuses to overwrite local changes, and agent edits to files that \
                 are untracked now need `git apply`. Commit first for the smoothest \
                 review."
            ),
            Self::DirtyCheckFailed { repo, reason } => write!(
                formatter,
                "warning: cannot tell whether {repo} has uncommitted changes, so the \
                 baseline is recorded as dirty. Commit or stash any changes before \
                 applying a snapshot. git status failed: {reason}"
            ),
            Self::ArtifactDirectoryNotIgnored { directory, .. } => write!(
                formatter,
                "note: {directory}/ is neither ignored nor tracked; it will appear \
                 in every snapshot diff — consider adding it to .gitignore"
            ),
            Self::FinalSnapshotWithoutFreeze { image } => write!(
                formatter,
                "warning: the final snapshot of {} ran without a freeze guarantee; \
                 use it only for a VM that crashed, was killed, or will never resume",
                image.display()
            ),
            Self::FinalSnapshotFailed { image, reason } => write!(
                formatter,
                "warning: the final snapshot of {} did not publish in every repository: \
                 {reason}",
                image.display()
            ),
            Self::FinalSnapshotNotTaken { image, reason } => write!(
                formatter,
                "warning: could not take a final snapshot of {}: {reason}",
                image.display()
            ),
            Self::DiscardingUnsnapshotted { image } => write!(
                formatter,
                "note: unsnapshotted changes in {} are being discarded",
                image.display()
            ),
            Self::RepositoryMissing { root, label } => write!(
                formatter,
                "note: the repository {root} of {label} no longer exists; its previous \
                 refs cannot be moved"
            ),
            Self::RefsLeftInPlace { image, chain } => write!(
                formatter,
                "warning: git is not on PATH; the previous tracking refs of {} were \
                 left in place under {}",
                image.display(),
                chain
            ),
            Self::SparseFallback { path, reason } => write!(
                formatter,
                "warning: could not mark {} sparse ({reason}); creating it dense is slower",
                path.display()
            ),
            Self::UnsupportedXattr { name } => {
                write!(formatter, "warning: skipping unsupported xattr {name:?}")
            }
        }
    }
}

/// Collects warnings for the report and forwards them to the caller's
/// [`Events`] as they happen.
///
/// The report keeps every warning even when no callback is installed, so
/// a caller that only inspects `CreateReport::warnings` sees the same
/// list a caller with an `Events` implementation observed.
#[derive(Default)]
pub(crate) struct Reporter {
    events: Option<Arc<dyn Events>>,
    warnings: Vec<Warning>,
}

impl Reporter {
    pub(crate) fn new(events: Option<Arc<dyn Events>>) -> Self {
        Self {
            events,
            warnings: Vec::new(),
        }
    }

    /// Records `warning` and hands it to the callback, if any.
    pub(crate) fn warn(&mut self, warning: Warning) {
        if let Some(events) = &self.events {
            events.warning(&warning);
        }
        self.warnings.push(warning);
    }

    /// Reports progress.
    pub(crate) fn phase(&self, phase: Phase) {
        if let Some(events) = &self.events {
            events.phase(phase);
        }
    }

    /// The warnings recorded so far.
    pub(crate) fn into_warnings(self) -> Vec<Warning> {
        self.warnings
    }
}
