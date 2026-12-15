//! Host-path normalization shared by create, tracking and sync.
//!
//! A host path reaches the library from a CLI argument, a wrapper's
//! configuration or a sidecar, so the same directory can be spelled in
//! several ways. These helpers give one spelling for bookkeeping and one
//! comparison for deciding whether two spellings name the same checkout.

use std::path::Path;

/// Normalizes a host path for the sidecar and ref bookkeeping, so the
/// same directory always serializes to one string: on Windows, `/`
/// separators, an upper-case drive letter and no `\\?\` prefix; on every
/// platform, no trailing separator. Elsewhere `\` is a legal filename
/// byte, so none of the Windows rewriting may run there.
pub fn normalize_host_path(path: &Path) -> String {
    let mut text = path.to_string_lossy().into_owned();
    #[cfg(windows)]
    {
        text = text.replace('\\', "/");
        if let Some(rest) = text
            .strip_prefix("//?/")
            .filter(|rest| rest.len() >= 2 && rest.as_bytes()[1] == b':')
        {
            text = rest.to_owned();
        }
        // Upper-case the drive letter, like the sidecar examples in the
        // plan.
        if text.len() >= 2 && text.as_bytes()[1] == b':' && text.as_bytes()[0].is_ascii_alphabetic()
        {
            let drive = text[..1].to_uppercase();
            text = format!("{drive}{}", &text[1..]);
        }
    }
    while text.len() > 3 && text.ends_with('/') {
        text.pop();
    }
    text
}

/// `path` with symlinks and Windows 8.3/drive aliases resolved where the
/// filesystem allows, normalized for comparison; the plain normalized
/// spelling when canonicalization fails.
pub(crate) fn canonical_normalized(path: &Path) -> String {
    std::fs::canonicalize(path)
        .map(|path| normalize_host_path(&path))
        .unwrap_or_else(|_| normalize_host_path(path))
}

/// Whether two spellings name the same checkout. Git reports canonical
/// paths while a mapping or sidecar written elsewhere may hold an 8.3 or
/// aliased one, so compare the canonicalized, normalized forms.
#[cfg(feature = "tracked")]
pub(crate) fn same_repository(left: &str, right: &str) -> bool {
    canonical_normalized(Path::new(left)) == canonical_normalized(Path::new(right))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(windows)]
    use std::path::PathBuf;

    #[test]
    fn host_paths_normalize_to_forward_slashes() {
        // The Windows rewrites are Windows-only.
        #[cfg(windows)]
        {
            assert_eq!(
                normalize_host_path(&PathBuf::from(r"C:\work\src")),
                "C:/work/src"
            );
            assert_eq!(
                normalize_host_path(&PathBuf::from(r"\\?\C:\work\src")),
                "C:/work/src"
            );
            // A drive root keeps its separator.
            assert_eq!(normalize_host_path(Path::new("C:/")), "C:/");
        }
        assert_eq!(normalize_host_path(Path::new("/tmp/x/")), "/tmp/x");
        // A backslash is a legal filename byte everywhere else.
        #[cfg(unix)]
        assert_eq!(normalize_host_path(Path::new("a\\b")), "a\\b");
    }
}
