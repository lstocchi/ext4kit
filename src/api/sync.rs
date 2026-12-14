//! Working-tree capture and tracking rebase for a wrapper.
//!
//! [`capture_working_tree`] turns a host checkout, including uncommitted
//! changes, into one commit without touching the host's index, refs or
//! files. [`rebase`] makes that commit the label's new base, retires the
//! old chain under `previous/` and updates the sidecar, without opening
//! the image.
//!
//! The implementation lives in [`crate::tracked::sync`]; the re-exports
//! here are the public path a wrapper uses.

pub use crate::tracked::sync::{
    CaptureOptions, ChangeKind, ChangedPath, RebaseFailure, RebaseOptions, RebaseOutcome,
    RebaseReport, RebaseTarget, RepoRebase, Wip, capture_working_tree, rebase,
};
