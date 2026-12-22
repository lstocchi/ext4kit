//! The tracked-ref layout, formatted in one place.
//!
//! Every ref ext4kit writes lives under a *namespace* — [`DEFAULT_NAMESPACE`]
//! unless a wrapper such as sluice chose its own at create time — one
//! *chain* per label:
//!
//! ```text
//! <namespace>/<label>/base
//! <namespace>/<label>/head
//! <namespace>/<label>/pending/<pid>-<random>      (scratch, one run)
//! <namespace>/<label>/previous/<unix-ts>/base|head (retired chain)
//! ```
//!
//! No other module builds these names by hand: [`TrackedRefs`] hands the
//! full names to a wrapper, and the helpers here are what the tracked
//! layer uses internally. Keeping the layout in one module is what lets
//! the namespace be a parameter without hunting for string literals.

use crate::error::Error;
use crate::host::git::Repo;
use crate::tracked::sidecar;
use anyhow::Result;

/// The ref prefix a create uses when its caller chose none: the namespace
/// of the `ext4kit` CLI and of every image it creates.
pub const DEFAULT_NAMESPACE: &str = "refs/ext4kit";

/// The two ref names a chain carries and retirement moves.
const CHAIN_NAMES: [&str; 2] = ["base", "head"];

/// The full ref names of one repository's snapshot chain.
///
/// Every report that names a repository carries one, so a wrapper never
/// formats a ref name. The *namespace* is the prefix shared by every
/// label of one image (`refs/ext4kit`, or what a wrapper chose at
/// create); a *chain* is one label's refs under it
/// (`<namespace>/<label>/`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TrackedRefs {
    /// The namespace every chain of the image lives under, as recorded in
    /// its sidecar: the default `refs/ext4kit`, or what a wrapper chose at
    /// create.
    pub namespace: String,
    /// The base commit create wrote: `<namespace>/<label>/base`.
    pub base: String,
    /// The tip of the snapshot chain: `<namespace>/<label>/head`.
    pub head: String,
    /// The whole chain, with its trailing slash, for listing or deleting
    /// `previous/` and `pending/` with it: `<namespace>/<label>/`.
    pub chain: String,
}

impl TrackedRefs {
    /// The ref names of `label` under the default namespace.
    pub fn for_label(label: &str) -> Self {
        Self::in_namespace(DEFAULT_NAMESPACE, label)
    }

    /// The ref names of `label` under `namespace`, as recorded in the
    /// sidecar of the image being snapshot, rebased or inspected.
    pub fn in_namespace(namespace: &str, label: &str) -> Self {
        Self {
            namespace: namespace.to_owned(),
            base: base_ref(namespace, label),
            head: head_ref(namespace, label),
            chain: chain_ref(namespace, label),
        }
    }

    /// The namespace of the per-run scratch refs, a full prefix ending in
    /// `/`: `<namespace>/<label>/pending/`.
    pub fn pending_prefix(&self) -> String {
        // `chain` already ends in `/`, so appending cannot double it.
        format!("{}pending/", self.chain)
    }

    /// One retired generation's ref prefix, a full prefix ending in `/`.
    pub fn previous_prefix(&self, timestamp: u64) -> String {
        format!("{}previous/{timestamp}/", self.chain)
    }
}

/// The namespace as a full ref prefix ending in `/`, for listing every
/// chain of every label.
pub(crate) fn namespace_prefix(namespace: &str) -> String {
    format!("{namespace}/")
}

/// The base ref of `label` under `namespace`.
pub(crate) fn base_ref(namespace: &str, label: &str) -> String {
    format!("{namespace}/{label}/base")
}

/// The head ref of `label` under `namespace`.
pub(crate) fn head_ref(namespace: &str, label: &str) -> String {
    format!("{namespace}/{label}/head")
}

/// The chain prefix of `label` under `namespace`, ending in `/`.
pub(crate) fn chain_ref(namespace: &str, label: &str) -> String {
    format!("{namespace}/{label}/")
}

/// Namespaces a chosen one may neither equal nor nest under: git's own ref
/// families, where a chain would become branches, tags or notes that git
/// lists, fetches or pushes, and the default namespace, so a custom chain
/// never shows up in a listing of the default one.
const RESERVED_NAMESPACES: [&str; 6] = [
    "refs/heads",
    "refs/tags",
    "refs/remotes",
    "refs/notes",
    "refs/stash",
    DEFAULT_NAMESPACE,
];

/// Sanitizes a namespace a wrapper chose: `refs/` followed by one or more
/// ref-safe components, with no trailing `/`, lower-cased like a label
/// (the loose-ref backend folds case on NTFS and APFS). A namespace that
/// could not become a ref prefix, or that equals or nests under one of
/// git's ref families or the default namespace, is
/// [`Error::InvalidInput`], refused at create time before any image is
/// written. Reserved prefixes compare by whole components, so
/// `refs/heads-x` is allowed.
pub fn sanitize_namespace(namespace: &str) -> Result<String, Error> {
    const PREFIX: &str = "refs/";
    let invalid = |why: String| Error::InvalidInput(format!("ref namespace {namespace:?} {why}"));
    let Some(rest) = namespace.strip_prefix(PREFIX) else {
        return Err(invalid(format!("must start with {PREFIX:?}")));
    };
    if rest.is_empty() {
        return Err(invalid(format!("needs a component after {PREFIX:?}")));
    }
    if rest.ends_with('/') {
        return Err(invalid("must not end in \"/\"".to_owned()));
    }
    for component in rest.split('/') {
        // `sanitize_label` checks exactly the shapes a ref component
        // cannot have; a namespace is only a chain of them. `refs/`
        // itself is never checked, so its fixed spelling stands. The
        // error is rebuilt so it names the namespace, not a label.
        sidecar::sanitize_label(component).map_err(|_| {
            invalid(format!(
                "has the component {component:?}, which is not usable in a git ref: use \
                 letters, digits, dots, dashes and underscores, and avoid reserved device \
                 names like con or aux"
            ))
        })?;
    }
    let lowered = namespace.to_lowercase();
    if let Some(reserved) = RESERVED_NAMESPACES.iter().find(|reserved| {
        lowered
            .strip_prefix(**reserved)
            .is_some_and(|tail| tail.is_empty() || tail.starts_with('/'))
    }) {
        return Err(invalid(format!(
            "overlaps {reserved}, which git or ext4kit already uses; choose a namespace \
             outside it, such as refs/<tool>"
        )));
    }
    Ok(lowered)
}

/// Checks a namespace read back from a sidecar: the default, or one
/// [`sanitize_namespace`] accepts unchanged. A hand-edited sidecar must not
/// steer snapshots into `refs/heads` or another reserved family.
pub(crate) fn validate_recorded_namespace(namespace: &str) -> Result<(), Error> {
    if namespace == DEFAULT_NAMESPACE || sanitize_namespace(namespace)? == namespace {
        return Ok(());
    }
    Err(Error::InvalidInput(format!(
        "ref namespace {namespace:?} is not in the form create records (lower-case)"
    )))
}

/// Whether any `base` or `head` ref of `label` exists under `namespace`,
/// compared case-insensitively: the loose-ref backend inherits NTFS and
/// APFS case insensitivity, so `Out` and `out` collide even though labels
/// are lower-cased when written.
pub(crate) fn label_in_use(repo: &Repo, namespace: &str, label: &str) -> Result<bool> {
    let wanted = [base_ref(namespace, label), head_ref(namespace, label)];
    Ok(repo
        .refs_with_prefix(&namespace_prefix(namespace))?
        .iter()
        .any(|name| {
            wanted
                .iter()
                .any(|wanted| name.eq_ignore_ascii_case(wanted))
        }))
}

/// The first `previous/<timestamp>/` generation at or after `timestamp`
/// whose `base` and `head` refs are both absent. Two retirements within
/// one second therefore land in distinct generations instead of
/// overwriting one, and the refs are `create`d so a race that slips
/// through fails loudly.
pub(crate) fn next_previous_generation(
    repo: &Repo,
    refs: &TrackedRefs,
    timestamp: u64,
) -> Result<u64> {
    let mut timestamp = timestamp;
    while CHAIN_NAMES.iter().any(|name| {
        repo.rev_parse_optional(&format!("{}{name}", refs.previous_prefix(timestamp)))
            .is_ok_and(|sha| sha.is_some())
    }) {
        timestamp += 1;
    }
    Ok(timestamp)
}

/// The `create previous/<timestamp>/<name> <sha>` commands that retire the
/// chain refs in `values` (`("base", sha)` and, when present,
/// `("head", sha)`), plus the `(ref, sha)` pairs they create. The naming
/// lives here so `move_to_previous` and the rebase transaction can never
/// disagree about it.
pub(crate) fn previous_creation(
    refs: &TrackedRefs,
    timestamp: u64,
    values: &[(&str, &str)],
) -> (String, Vec<(String, String)>) {
    let mut commands = String::new();
    let mut created = Vec::new();
    for name in CHAIN_NAMES {
        let Some((_, sha)) = values.iter().find(|(value, _)| *value == name) else {
            continue;
        };
        let to = format!("{}{name}", refs.previous_prefix(timestamp));
        commands.push_str(&format!("create {to} {sha}\n"));
        created.push((to, (*sha).to_owned()));
    }
    (commands, created)
}

/// Moves `label`'s `base` and `head` refs to
/// `<namespace>/<label>/previous/<timestamp>/` in one transaction and
/// returns the moved `(ref, sha)` pairs. These refs have no reflog
/// (nothing outside heads, remotes and notes does), so the move is the
/// only recovery path for unapplied agent work; see
/// [`next_previous_generation`] for why the generation search matters and
/// [`previous_creation`] for the shared naming.
pub(crate) fn move_to_previous(
    repo: &Repo,
    namespace: &str,
    label: &str,
    timestamp: u64,
) -> Result<Vec<(String, String)>> {
    let refs = TrackedRefs::in_namespace(namespace, label);
    let timestamp = next_previous_generation(repo, &refs, timestamp)?;
    let mut existing: Vec<(&str, String)> = Vec::new();
    for name in CHAIN_NAMES {
        let from = format!("{}{name}", refs.chain);
        let Some(sha) = repo.rev_parse_optional(&from)? else {
            continue;
        };
        existing.push((name, sha));
    }
    let values: Vec<(&str, &str)> = existing
        .iter()
        .map(|(name, sha)| (*name, sha.as_str()))
        .collect();
    let (mut commands, moved) = previous_creation(&refs, timestamp, &values);
    if commands.is_empty() {
        return Ok(moved);
    }
    for (name, _) in &existing {
        commands.push_str(&format!("delete {}{name}\n", refs.chain));
    }
    repo.update_ref_stdin(&commands)?;
    Ok(moved)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::host::git::FastImport;
    use crate::host::git::test_support::repo_fixture;

    fn commit(repo: &Repo, reference: &str, parent: &str, name: &str) {
        let mut fast_import = FastImport::spawn(&repo.root).unwrap();
        fast_import
            .begin_commit(reference, Some(parent), name, 1)
            .unwrap();
        fast_import.finish().unwrap();
    }

    #[test]
    fn a_chain_names_base_head_and_its_prefixes() {
        let refs = TrackedRefs::for_label("out");
        assert_eq!(refs.base, "refs/ext4kit/out/base");
        assert_eq!(refs.head, "refs/ext4kit/out/head");
        assert_eq!(refs.chain, "refs/ext4kit/out/");
        assert_eq!(refs.pending_prefix(), "refs/ext4kit/out/pending/");
        assert_eq!(
            refs.previous_prefix(1_700_000_000),
            "refs/ext4kit/out/previous/1700000000/"
        );
    }

    #[test]
    fn a_chain_honours_a_custom_namespace() {
        let refs = TrackedRefs::in_namespace("refs/sluice", "out");
        assert_eq!(refs.namespace, "refs/sluice");
        assert_eq!(refs.base, "refs/sluice/out/base");
        assert_eq!(refs.head, "refs/sluice/out/head");
        assert_eq!(refs.chain, "refs/sluice/out/");
        assert_eq!(refs.pending_prefix(), "refs/sluice/out/pending/");
    }

    #[test]
    fn namespaces_are_validated_like_labels() {
        assert_eq!(sanitize_namespace("refs/sluice").unwrap(), "refs/sluice");
        assert_eq!(
            sanitize_namespace("refs/Sluice/Sub").unwrap(),
            "refs/sluice/sub"
        );
        // Reserved prefixes compare by whole components.
        for near_miss in ["refs/heads-x", "refs/ext4kit-x", "refs/tagsx"] {
            assert_eq!(sanitize_namespace(near_miss).unwrap(), near_miss);
        }
        for bad in [
            "",
            "refs",
            "refs/",
            "heads/x",
            "sluice",
            "refs/x/",
            "refs/a//b",
            "refs/..",
            "refs/-dash",
            "refs/.hidden",
            "refs/ends.",
            "refs/x.lock",
            "refs/a.lock",
            "refs/a..b",
            "refs/a b",
            "refs/con",
            "refs/a/b.lock",
            "refs/heads",
            "refs/heads/x",
            "refs/Heads/x",
            "refs/tags/x",
            "refs/remotes/o/x",
            "refs/notes/x",
            "refs/stash",
            "refs/ext4kit",
            "refs/ext4kit/x",
        ] {
            let error = sanitize_namespace(bad).expect_err(bad);
            assert!(
                matches!(error, Error::InvalidInput(_)),
                "{bad:?}: {error:?}"
            );
            assert!(
                !error.to_string().contains("label"),
                "the error names the namespace: {error}"
            );
        }
    }

    #[test]
    fn a_recorded_namespace_is_the_default_or_a_sanitized_one() {
        assert!(validate_recorded_namespace(DEFAULT_NAMESPACE).is_ok());
        assert!(validate_recorded_namespace("refs/sluice").is_ok());
        for bad in ["refs/heads", "refs/Sluice", "", "refs/ext4kit/x"] {
            assert!(validate_recorded_namespace(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn labels_are_checked_case_insensitively_and_refs_move_to_previous() {
        let Some((_directory, repo)) = repo_fixture(&[("a.txt", "a\n")]) else {
            return;
        };
        let parent = repo.head_commit().unwrap().unwrap();
        commit(&repo, "refs/ext4kit/out/base", &parent, "base");
        assert!(label_in_use(&repo, DEFAULT_NAMESPACE, "out").unwrap());
        assert!(label_in_use(&repo, DEFAULT_NAMESPACE, "OUT").unwrap());
        assert!(!label_in_use(&repo, DEFAULT_NAMESPACE, "other").unwrap());

        let moved = move_to_previous(&repo, DEFAULT_NAMESPACE, "out", 1_700_000_000).unwrap();
        assert_eq!(moved.len(), 1);
        assert_eq!(moved[0].0, "refs/ext4kit/out/previous/1700000000/base");
        assert!(!label_in_use(&repo, DEFAULT_NAMESPACE, "out").unwrap());
        assert_eq!(
            repo.rev_parse_optional("refs/ext4kit/out/previous/1700000000/base")
                .unwrap()
                .as_deref(),
            Some(moved[0].1.as_str())
        );

        // A second generation inside the same second must not overwrite
        // the first: it lands in the next timestamp instead.
        commit(&repo, "refs/ext4kit/out/base", &parent, "again");
        let again = move_to_previous(&repo, DEFAULT_NAMESPACE, "out", 1_700_000_000).unwrap();
        assert_eq!(again.len(), 1);
        assert_eq!(again[0].0, "refs/ext4kit/out/previous/1700000001/base");
        assert!(
            repo.rev_parse_optional("refs/ext4kit/out/previous/1700000000/base")
                .unwrap()
                .is_some(),
            "the first generation survives"
        );
    }
}
