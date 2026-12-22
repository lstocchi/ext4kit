//! The embeddable API used by wrappers such as sluice.
//!
//! Each entry point takes plain data and returns a typed report, so a
//! wrapper never shells out to the `ext4kit` binary, parses its output or
//! reads an image, a sidecar or a ref layout itself. The modules here sit
//! above the filesystem and tracked layers and deliberately hold no
//! filesystem format knowledge of their own.
//!
//! [`create()`] writes an image, with its tracking baseline when the
//! `tracked` feature is on; [`snapshot()`] and [`plan_snapshot`] append to
//! the tracking chain or plan it; [`capture_working_tree`] turns a host
//! checkout into a commit and [`rebase`] restarts the chain from it;
//! [`image_state`] and [`tracking_info`] inspect an image without changing
//! it.
//!
//! [`Events`], [`Phase`] and [`Warning`] are defined in
//! [`crate::events`], so every layer that discovers a condition can emit
//! them; they are re-exported here as the public path a wrapper uses. The
//! error vocabulary lives in [`crate::error`] for the same reason: every
//! layer below builds its refusals where they fire.
//!
//! The `tracked` feature gates everything that needs git tracking:
//! [`snapshot()`], [`plan_snapshot`], [`capture_working_tree`], [`rebase`],
//! [`tracking_info`], [`TrackedRefs`] and the tracking options and reports
//! of [`create()`]. The `oci` feature gates [`BaseImage`] and
//! [`CreateOptions::base`].

// This module and the vocabulary it re-exports (`crate::error`,
// `crate::events`, `crate::budget`, `TrackedRefs`, `ImageState`, `Mapping`)
// are the surface a wrapper compiles against, so every item and field of
// it must carry a doc comment; `crate::tracked` sets the same lint for
// the reports a wrapper reads.
#![warn(missing_docs)]

pub mod create;
pub mod inspect;
#[cfg(feature = "tracked")]
pub mod snapshot;
#[cfg(feature = "tracked")]
pub mod sync;

pub use crate::budget::BudgetExceeded;
pub use crate::error::{Error, Gate, LeftoverRef, RebaseRefusal, UuidMismatch};
pub use crate::events::{Events, Phase, Warning};
pub use crate::ext4::reader::ImageState;
#[cfg(feature = "tracked")]
pub use crate::tracked::refs::TrackedRefs;
#[cfg(feature = "oci")]
pub use create::BaseImage;
pub use create::{CreateOptions, CreateReport, HostPath, ReplacePolicy, create};
#[cfg(feature = "tracked")]
pub use create::{RepoBase, RetiredReport, TrackingOptions, TrackingReport};
pub use inspect::image_state;
#[cfg(feature = "tracked")]
pub use inspect::{TrackingInfo, TrackingRepo, tracking_info};
#[cfg(feature = "tracked")]
pub use snapshot::{
    DEFAULT_MAX_BLOB_BYTES, PlannedChanges, PublishGate, RepoChanges, RepoFailure, RepoOutcome,
    RepoPhases, RepoPlan, RepoReport, ReviewCommand, ReviewLine, SnapshotOptions, SnapshotPlan,
    SnapshotReport, plan_snapshot, report_path, snapshot,
};
#[cfg(feature = "tracked")]
pub use sync::{
    CaptureOptions, ChangeKind, ChangedPath, RebaseFailure, RebaseOptions, RebaseOutcome,
    RebaseReport, RebaseTarget, RepoRebase, Wip, capture_working_tree, rebase,
};
