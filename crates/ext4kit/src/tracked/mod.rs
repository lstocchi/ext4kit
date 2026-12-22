//! The tracked-folder layer: turning the state of an ext4 image into git
//! commits, so an agent's work inside a VM can be reviewed and applied
//! with ordinary git commands.
//!
//! The layer is read-only on the image: everything flows through
//! [`crate::ext4::reader::ImageReader`], never the builder. Names read
//! from the image are agent-controlled bytes and pass through
//! `names::validate_component` before they become git paths; see the
//! snapshot plan's threat model.
//!
//! [`crate::api`] is the path a wrapper takes. The types that flow
//! through it — `Mapping` below, `refs::TrackedRefs`, the snapshot and
//! sync reports — stay fully documented, so the lint below is on for the
//! whole layer: a report field a wrapper can read is never added
//! undocumented. What the layer keeps to itself (the scan, the commit
//! planner, the create driver) is `pub(crate)` and exempt.

#![warn(missing_docs)]

pub mod commit;
pub(crate) mod create;
pub mod names;
pub mod refs;
pub(crate) mod scan;
pub mod sidecar;
pub mod snapshot;
pub mod sync;

use std::time::{SystemTime, UNIX_EPOCH};

/// The current Unix time in seconds, the clock every commit, sidecar and
/// `previous/` generation is stamped with. A clock before the epoch yields
/// 0 rather than an error: a timestamp is informative here, never a gate.
pub fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

/// Whether a mapping's host source is a file or a directory.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MappingKind {
    /// The mapping's source is a directory.
    Dir,
    /// The mapping's source is a single file.
    File,
}

/// One `--add` mapping whose imported content is tracked: the host source
/// and the image-side target it was imported to, plus where the source
/// sits inside its git repository.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Mapping {
    /// The host source, normalized by [`normalize_host_path`].
    pub host: String,
    /// The image-side target, e.g. `/opt/src` (the `Addition::target()` of
    /// the create call).
    pub image: String,
    /// Whether the source is a file or a directory, which decides how the
    /// snapshot walk enters it.
    pub kind: MappingKind,
    /// The root of the repository containing the host source, normalized,
    /// or `None` when the source is not inside a repository (untracked).
    pub repo: Option<String>,
    /// The host source's path relative to its repository root,
    /// `/`-separated with no leading or trailing separator; empty when the
    /// source is the repository root.
    pub repo_relative: String,
}

impl Mapping {
    /// The repo-relative git path of the entry scanned at `rel_path` (a
    /// path relative to the mapping's image target).
    pub fn repo_path(&self, rel_path: &str) -> String {
        if self.repo_relative.is_empty() {
            rel_path.to_owned()
        } else if rel_path.is_empty() {
            self.repo_relative.clone()
        } else {
            format!("{}/{}", self.repo_relative, rel_path)
        }
    }
}

pub use crate::host::path::normalize_host_path;
pub(crate) use crate::host::{canonical_normalized, same_repository};

/// `path` relative to `prefix`, without a leading separator; `None` when
/// `path` is outside. Slash-separated paths only, whatever they mean to
/// the caller: repo-relative git paths (`commit`), image targets and
/// mapping roots (`create`).
fn relative_to<'a>(path: &'a str, prefix: &str) -> Option<&'a str> {
    if prefix.is_empty() {
        return Some(path);
    }
    let rest = path.strip_prefix(prefix)?;
    if rest.is_empty() {
        return Some("");
    }
    rest.strip_prefix('/')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn relative_to_compares_whole_path_components() {
        assert_eq!(relative_to("/opt", ""), Some("/opt"));
        assert_eq!(relative_to("/opt", "/opt"), Some(""));
        assert_eq!(relative_to("/opt/sub", "/opt"), Some("sub"));
        assert_eq!(relative_to("/optx", "/opt"), None);
        assert_eq!(relative_to("/opt", "/opt/sub"), None);
    }

    #[test]
    fn repo_paths_prepend_the_mapping_prefix() {
        let root = Mapping {
            host: "C:/src".to_owned(),
            image: "/opt/src".to_owned(),
            kind: MappingKind::Dir,
            repo: Some("C:/src".to_owned()),
            repo_relative: String::new(),
        };
        assert_eq!(root.repo_path("lib/a.rs"), "lib/a.rs");
        let nested = Mapping {
            host: "C:/work/repo".to_owned(),
            image: "/opt/repo".to_owned(),
            kind: MappingKind::Dir,
            repo: Some("C:/work".to_owned()),
            repo_relative: "repo".to_owned(),
        };
        assert_eq!(nested.repo_path("lib/a.rs"), "repo/lib/a.rs");
        assert_eq!(nested.repo_path(""), "repo");
    }
}
