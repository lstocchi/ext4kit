//! The create flow behind [`create`]: parse the host additions, size the
//! image, import an optional OCI or engine base, import the host trees,
//! write the file, and finally record folder tracking.
//!
//! The function returns everything a wrapper needs to keep going — the
//! filesystem UUID, the refs of each tracked repository and any warning —
//! instead of leaving it in the printed report or the sidecar.

use super::{Events, Phase, Warning};
#[cfg(feature = "oci")]
use crate::oci::{
    self, image_size_mib,
    local::{Engine, LocalImage},
    remote::RemoteImage,
};
#[cfg(feature = "tracked")]
use crate::tracked::{
    create::{
        FinishedTracking, TrackedSource, TrackingFlags, TrackingPrepared, finish_tracking,
        prepare_tracking, retire_old_tracking,
    },
    refs::TrackedRefs,
};
use crate::{
    error::Error, events::Reporter, ext4::Ext4ImageBuilder, ext4::format::EXT4_ROOT_INO,
    host::HostTree,
};
use anyhow::{Result, anyhow};
#[cfg(feature = "tracked")]
use std::time::Duration;
use std::{
    collections::HashSet,
    ffi::OsStr,
    fs,
    path::{Component, Path, PathBuf},
    sync::Arc,
};

impl From<crate::ext4::BuilderWarning> for Warning {
    fn from(warning: crate::ext4::BuilderWarning) -> Self {
        match warning {
            crate::ext4::BuilderWarning::SparseFallback { path, reason } => {
                Self::SparseFallback { path, reason }
            }
            crate::ext4::BuilderWarning::UnsupportedXattr { name } => {
                Self::UnsupportedXattr { name }
            }
        }
    }
}

/// A host file or directory copied into the image.
///
/// [`HostPath::new`] takes the destination *directory* its basename lands
/// in (`HostPath::new("C:/src", "/work")` imports to `/work/src`), the
/// CLI's `--add` semantics. [`HostPath::at`] takes the exact final path
/// instead (`HostPath::at("C:/src", "/work/data")` imports to
/// `/work/data`), which is what a wrapper whose own configuration names
/// the final path needs. [`HostPath::parse`] reads the CLI's `--add`
/// syntax; the destination of a bare host path is the image root.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HostPath {
    source: PathBuf,
    target: String,
    /// Whether `target` is the final image path rather than the directory
    /// the source basename lands in.
    exact: bool,
}

impl HostPath {
    /// A host source and the destination directory it is placed in.
    ///
    /// The target is validated and normalized by [`create`]; use
    /// [`HostPath::parse`] to validate at construction time. On Windows,
    /// `/` after a `\\?\` prefix is rewritten to `\`, because a verbatim
    /// path reaches Win32 without separator normalization (the same
    /// rewrite [`HostPath::parse`] applies).
    pub fn new(source: impl Into<PathBuf>, target: impl Into<String>) -> Self {
        Self {
            source: normalize_verbatim_path(source.into()),
            target: target.into(),
            exact: false,
        }
    }

    /// A host source and the exact image path it lands at, with no
    /// basename appended.
    ///
    /// `HostPath::at("C:/src", "/work/data")` imports the contents of
    /// `C:/src` at `/work/data`, and `HostPath::at("C:/a.txt",
    /// "/work/a.txt")` places the file at `/work/a.txt`. The target must
    /// name an entry below the image root: `/` is refused, because the root
    /// is the filesystem itself (it holds `lost+found`), not an entry a
    /// source can become. The target is validated and normalized by
    /// [`create`] like [`HostPath::new`]'s.
    pub fn at(source: impl Into<PathBuf>, target: impl Into<String>) -> Self {
        Self {
            source: normalize_verbatim_path(source.into()),
            target: target.into(),
            exact: true,
        }
    }

    /// Parses `host-path` or `host-path:/absolute/image/path` into one
    /// addition. A bare host path targets the image root; a `C:/` Windows
    /// drive prefix is not treated as a destination separator.
    pub fn parse(spec: &str) -> Result<Self, Error> {
        let destination_separator = spec
            .rfind(":/")
            .filter(|&index| !is_windows_drive_separator(spec, index));
        match destination_separator {
            Some(separator) => {
                let source = &spec[..separator];
                let target = normalize_destination(&spec[separator + 1..])?;
                if source.is_empty() {
                    return Err(Error::InvalidInput("add source cannot be empty".to_owned()));
                }
                let source = PathBuf::from(normalize_verbatim_source(source));
                validate_add_source(&source)?;
                Ok(Self {
                    source,
                    target,
                    exact: false,
                })
            }
            None => {
                let source = PathBuf::from(normalize_verbatim_source(spec));
                validate_add_source(&source)?;
                Ok(Self {
                    source,
                    target: "/".to_owned(),
                    exact: false,
                })
            }
        }
    }

    /// The host file or directory.
    pub fn source(&self) -> &Path {
        &self.source
    }

    /// For [`HostPath::new`] and [`HostPath::parse`], the destination
    /// directory the source's basename lands in; for [`HostPath::at`],
    /// the exact final image path.
    pub fn target(&self) -> &str {
        &self.target
    }

    /// Imports this source into an open image the way `create --add` does:
    /// a directory is merged into an existing image directory, anything
    /// else replaces the entry. `tree` is a pre-scanned [`HostTree`] of the
    /// source; without it the source is walked during the import.
    pub fn import_into(
        &self,
        builder: &mut Ext4ImageBuilder,
        tree: Option<&HostTree>,
    ) -> Result<()> {
        let addition = Addition::from_host_path(self)?;
        import_addition(builder, &addition, tree)
    }
}

/// The base image a create starts from.
///
/// Every payload is the bare image reference or name, without the
/// transport prefix: [`BaseImage::parse`] accepts `docker://`,
/// `docker-daemon:` and `containers-storage:`, and stores what follows.
/// A value built directly is used as given.
#[cfg(feature = "oci")]
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BaseImage {
    /// An image name resolved locally first, then from the registry.
    Auto(String),
    /// A registry reference, without the `docker://` prefix.
    Registry(String),
    /// A Docker engine image name, without the `docker-daemon:` prefix.
    Docker(String),
    /// A Podman engine image name, without the `containers-storage:` prefix.
    Podman(String),
}

#[cfg(feature = "oci")]
impl BaseImage {
    /// Parses the CLI's `--from` syntax into a transport and a bare
    /// reference. An empty name is invalid, whatever the transport.
    pub fn parse(spec: &str) -> Result<Self, Error> {
        Ok(if let Some(name) = spec.strip_prefix("docker-daemon:") {
            Self::Docker(non_empty(name, spec)?.to_owned())
        } else if let Some(name) = spec.strip_prefix("containers-storage:") {
            Self::Podman(non_empty(name, spec)?.to_owned())
        } else if let Some(reference) = spec.strip_prefix("docker://") {
            // `RemoteImage::resolve` takes a bare reference, so a second
            // prefix would otherwise be parsed as part of the reference.
            if reference.is_empty() || reference.starts_with("docker://") {
                return Err(Error::InvalidInput(format!(
                    "invalid image reference {spec:?}"
                )));
            }
            Self::Registry(reference.to_owned())
        } else if spec.starts_with("oci:") {
            // In containers tooling `oci:` names a local OCI layout directory.
            return Err(Error::InvalidInput(
                "OCI layout directories are not supported; use a registry reference".to_owned(),
            ));
        } else {
            Self::Auto(non_empty(spec, spec)?.to_owned())
        })
    }
}

/// Rejects an empty image name before a lookup can fail later, with the
/// spec the user wrote.
#[cfg(feature = "oci")]
fn non_empty<'a>(name: &'a str, spec: &str) -> Result<&'a str, Error> {
    if name.is_empty() {
        return Err(Error::InvalidInput(format!(
            "invalid image reference {spec:?}"
        )));
    }
    Ok(name)
}

/// The create-time switches.
///
/// `false` and `None` are always the safe choice: a derived [`Default`]
/// creates a journaled image at the measured size, without tracking and
/// without replacing a live image.
#[derive(Default)]
pub struct CreateOptions {
    /// Host files and directories to import.
    pub host_paths: Vec<HostPath>,
    /// An OCI image or local engine image to import first.
    #[cfg(feature = "oci")]
    pub base: Option<BaseImage>,
    /// The image size in MiB; `None` measures the host trees and the base
    /// image estimate.
    pub size_mib: Option<u64>,
    /// The numeric owner for everything imported from `host_paths`, as in
    /// a Dockerfile `COPY --chown`.
    pub host_owner: Option<(u32, u32)>,
    /// The numeric owner of the filesystem root directory.
    pub root_owner: Option<(u32, u32)>,
    /// Leave the jbd2 journal out. `false` (the default) writes the same
    /// journal `mke2fs` does.
    pub no_journal: bool,
    /// Record folder tracking for `host_paths`, or `None` for a plain
    /// image.
    #[cfg(feature = "tracked")]
    pub tracking: Option<TrackingOptions>,
    /// How to treat an existing image at the output path.
    pub replace: ReplacePolicy,
    /// Progress and warnings as the run happens, or `None` to only collect
    /// them in [`CreateReport::warnings`].
    pub events: Option<Arc<dyn Events>>,
}

/// Folder tracking at create time.
#[cfg(feature = "tracked")]
#[derive(Clone, Debug, Default)]
pub struct TrackingOptions {
    /// The label of the tracking refs; `None` derives it from the image
    /// file name.
    pub label: Option<String>,
    /// The ref prefix the image's refs live under, such as
    /// `refs/sluice`; `None` uses the default, `refs/ext4kit`. The choice
    /// is recorded in the sidecar, so snapshot, rebase and inspect follow
    /// it without their own option.
    ///
    /// The value is lower-cased and must be `refs/` plus ref-safe
    /// components, outside `refs/heads`, `refs/tags`, `refs/remotes`,
    /// `refs/notes`, `refs/stash` and `refs/ext4kit`; anything else is
    /// [`Error::InvalidInput`] before the image is written.
    pub ref_namespace: Option<String>,
    /// Include gitignored paths in the baseline and every snapshot.
    pub include_ignored: bool,
    /// Keep the image when tracking fails after it was written, instead of
    /// failing the create.
    ///
    /// Off (the default), a failure in the base refs or the sidecar fails
    /// the create with an error: the base refs this run created are deleted
    /// first, then the image just written is removed. On, the create
    /// succeeds with [`Warning::TrackingUnavailable`] and
    /// [`CreateReport::tracking`] is `None`; the refs this run created are
    /// still deleted. The CLI sets it to keep its warn-and-continue
    /// behaviour.
    ///
    /// `Err` does not mean "nothing changed" when `output` held a tracked
    /// image: that image was retired first (a final snapshot, and its refs
    /// moved to `previous/<timestamp>/`) and its file overwritten, so after
    /// a failed tracking step neither image is on disk. Its work is in git
    /// under `previous/`. The same holds when the import fails after the
    /// old image was retired. This affects replacing an existing image; a
    /// wrapper that creates each image fresh under a unique label, as
    /// sluice does, never sees it.
    pub allow_untracked: bool,
}

/// How a create treats the image already at the output path.
#[derive(Clone, Debug, Default)]
pub struct ReplacePolicy {
    /// Re-create over an old tracked image that is mounted or was not
    /// cleanly unmounted. The final snapshot then publishes without a
    /// freeze guarantee.
    pub replace_mounted: bool,
    /// Discard the old image's unsnapshotted changes instead of refusing
    /// to re-create when its final snapshot cannot publish.
    pub discard_unsnapshotted: bool,
}

/// What one create wrote.
#[derive(Debug)]
pub struct CreateReport {
    /// The image size in MiB, as built.
    pub size_mib: u64,
    /// The filesystem UUID (`s_uuid`).
    pub fs_uuid: [u8; 16],
    /// The tracking state, or `None` for an untracked image or a create
    /// that continued after tracking failed.
    #[cfg(feature = "tracked")]
    pub tracking: Option<TrackingReport>,
    /// What retiring the old image's tracking did, when there was any.
    #[cfg(feature = "tracked")]
    pub retired: Option<RetiredReport>,
    /// Everything that went wrong without failing the create.
    pub warnings: Vec<Warning>,
}

impl CreateReport {
    /// The filesystem UUID as 32 lower-case hex digits, the compact form
    /// the guest compares against.
    pub fn fs_uuid_hex(&self) -> String {
        crate::ext4::reader::uuid_hex(&self.fs_uuid)
    }
}

/// The tracking state a tracked create recorded.
#[cfg(feature = "tracked")]
#[derive(Clone, Debug)]
pub struct TrackingReport {
    /// The label every ref of this image lives under.
    pub label: String,
    /// The sidecar beside the image.
    pub sidecar_path: PathBuf,
    /// One entry per tracked repository, in mapping order.
    pub repos: Vec<RepoBase>,
    /// Human-readable notes the baseline recorded: incompatible names,
    /// nested repositories, paths carried forward from HEAD.
    pub notes: Vec<String>,
    /// How long writing the base refs and the sidecar took.
    pub elapsed: Duration,
}

/// One repository's baseline.
#[cfg(feature = "tracked")]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RepoBase {
    /// The repository root, normalized like the mapping host paths.
    pub root: String,
    /// The refs of this image's chain in that repository.
    pub refs: TrackedRefs,
    /// The base commit create wrote.
    pub base_commit: String,
    /// The working tree was dirty at create.
    pub dirty_at_create: bool,
}

/// What retiring an existing tracked image did.
#[cfg(feature = "tracked")]
#[derive(Debug)]
pub struct RetiredReport {
    /// The old image's tracking label.
    pub label: String,
    /// The final snapshot of the old image, when one ran. It may have
    /// failed in some repositories; the caller can inspect its outcomes.
    pub snapshot: Option<crate::tracked::snapshot::SnapshotReport>,
    /// The old refs moved under `previous/<timestamp>/`, as
    /// `(reference, sha)`.
    pub previous: Vec<(String, String)>,
}

/// Creates the ext4 image at `output` from `options`.
///
/// The image is written before tracking runs, so the returned report
/// describes a complete filesystem even when the tracking state is
/// missing. A tracking failure after the write is [`Error::TrackingFailed`]
/// unless `options.tracking.allow_untracked` kept the image.
///
/// A failure after the output file was created (importing the base image
/// or a host path, a panic in either, or writing the metadata) removes the
/// partial image, so an `Err` never leaves a half-built file at `output`;
/// a removal that fails is [`Warning::ImageNotRemoved`]. An old image at
/// `output` is already gone by then, as described on
/// [`TrackingOptions::allow_untracked`].
///
/// What can be checked without walking a source — a target component, a
/// source basename, an output inside a source — is refused before `output`
/// is touched. An explicit `size_mib` skips the host-tree scan, so an
/// entry only the walk can reject (a name the host filesystem allows but
/// ext4 does not, an unreadable file, an unsupported file type) fails
/// after it; such a create then loses an image already at `output`. Sizing
/// from the trees (`size_mib: None`) scans them first, so descendant names
/// are checked before the write.
///
/// **Blocking.** The call is synchronous and does the import on the
/// calling thread, so an async caller should run it on a blocking worker
/// (`spawn_blocking`) to keep its executor free. The base image is pulled
/// and applied on a scoped thread that owns its own runtime, so the call
/// is safe from inside another runtime's async context.
pub fn create(output: &Path, options: &CreateOptions) -> Result<CreateReport, Error> {
    let mut reporter = Reporter::new(options.events.clone());
    // The size check runs before the host paths are touched: a requested
    // size the builder would reject is answered without inspecting a
    // source, as the CLI always did.
    let requested_size = options
        .size_mib
        .map(|mib| {
            usize::try_from(mib).map_err(|_| {
                Error::InvalidInput(format!("image size {mib} MiB does not fit this platform"))
            })
        })
        .transpose()?;
    if requested_size.is_some_and(|size| size < 16) {
        return Err(Error::InvalidInput(
            "an image must be at least 16 MiB".to_owned(),
        ));
    }
    let additions: Vec<Addition> = options
        .host_paths
        .iter()
        .map(Addition::from_host_path)
        .collect::<std::result::Result<_, Error>>()?;
    let destination_directories = destination_directories(&additions);
    reject_target_collisions(&additions, &destination_directories)?;
    reject_output_inside_add_source(output, &additions)?;

    // The tracking checks (overlap, discovery, dirty, label) all run
    // before Ext4ImageBuilder::new_file truncates the output, so a refusal
    // leaves the old image, sidecar and refs exactly as they were.
    #[cfg(feature = "tracked")]
    let tracking_flags = {
        let tracking = options.tracking.as_ref();
        TrackingFlags {
            track: tracking.is_some(),
            label: tracking.and_then(|tracking| tracking.label.clone()),
            ref_namespace: tracking.and_then(|tracking| tracking.ref_namespace.clone()),
            include_ignored: tracking.is_some_and(|tracking| tracking.include_ignored),
            replace_mounted: options.replace.replace_mounted,
            discard_unsnapshotted: options.replace.discard_unsnapshotted,
        }
    };
    #[cfg(feature = "tracked")]
    let (prepared, old_tracking) = {
        let sources: Vec<TrackedSource> = additions
            .iter()
            .map(|addition| TrackedSource {
                source: addition.source.clone(),
                target: addition.target(),
                is_dir: addition.is_dir,
            })
            .collect();
        prepare_tracking(&sources, output, &tracking_flags, &mut reporter)?
    };
    // The OCI thread and its runtime start before anything destructive, so
    // a runtime that cannot start leaves the old image and its tracking
    // untouched. Resolution and import then share that runtime and the
    // clients built on it, so nothing outlives the runtime it was made for.
    #[cfg(feature = "oci")]
    let base_job = match &options.base {
        Some(base) => {
            let worker = oci::OciWorker::start().map_err(oci_worker_failure)?;
            let base = base.clone();
            let resolved = worker
                .run(move |runtime| runtime.block_on(resolve_image(&base)).map_err(Error::Oci))
                .map_err(oci_worker_failure)?;
            Some(BaseJob {
                source: resolved?,
                worker,
            })
        }
        None => None,
    };
    #[cfg(not(feature = "oci"))]
    let base_job: Option<BaseJob> = None;
    #[cfg(feature = "oci")]
    let base_size = base_job
        .as_ref()
        .map(|job| job.source.size_mib())
        .transpose()
        .map_err(Error::Oci)?;
    #[cfg(not(feature = "oci"))]
    let base_size: Option<usize> = None;
    // Retiring the old tracking state runs after the network work — a
    // registry failure must leave the old image tracked, refs and sidecar
    // untouched — but before the host scan: the scan snapshots the tree
    // the import later reads from, and retiring between them would delete
    // refs the import still expects. Retirement takes the old image's
    // final snapshot, then moves its refs to previous/. Everything after
    // this point until `new_file` is local.
    #[cfg(feature = "tracked")]
    let retired = if old_tracking.is_some() {
        Some(retire_old_tracking(
            output,
            old_tracking.as_ref(),
            &tracking_flags,
            &mut reporter,
        )?)
    } else {
        None
    };
    let (image_size_mb, host_trees) = match requested_size {
        Some(size) => {
            if let Some(estimate) = base_size.filter(|&estimate| estimate > size) {
                reporter.warn(Warning::SizeBelowEstimate {
                    requested_mib: size as u64,
                    estimate_mib: estimate as u64,
                });
            }
            (size, None)
        }
        None => {
            reporter.phase(Phase::Scanning);
            let trees: Vec<HostTree> = additions
                .iter()
                .map(|addition| HostTree::scan(&addition.source))
                .collect::<Result<_, _>>()?;
            let host_size = Ext4ImageBuilder::recommended_image_size_mib_for_trees(
                &trees,
                destination_directories.len(),
            )?;
            let size = output_image_size_mib(host_size, base_size, !additions.is_empty())?;
            (size, Some(trees))
        }
    };
    let builder = if options.no_journal {
        Ext4ImageBuilder::new_file_without_journal(image_size_mb, output)
            .map_err(|source| create_file_error(output, source))?
    } else {
        Ext4ImageBuilder::new_file(image_size_mb, output)
            .map_err(|source| create_file_error(output, source))?
    };
    // `new_file` truncated the output, so from here a failure leaves an
    // unusable, half-built image where the old one was. Remove it rather
    // than let an embedder that survives the error, a panicking import
    // included, find a file that looks like an image. The builder has been
    // dropped by then, which releases the file mapping that would keep
    // Windows from deleting it.
    let fs_uuid = match populate_and_write(
        builder,
        output,
        options,
        &additions,
        host_trees,
        base_job,
        &mut reporter,
    ) {
        Ok(fs_uuid) => fs_uuid,
        Err(error) => {
            // The error stays the caller's answer; a file that would not go
            // away is reported through `Warning::ImageNotRemoved`.
            remove_failed_image(output, &mut reporter);
            return Err(error);
        }
    };

    #[cfg(feature = "tracked")]
    let tracking = match prepared {
        Some(prepared) => {
            reporter.phase(Phase::Publishing);
            finish_or_warn(
                output,
                fs_uuid,
                &prepared,
                image_size_mb,
                options.tracking.as_ref(),
                &mut reporter,
            )?
        }
        None => None,
    };
    Ok(CreateReport {
        size_mib: image_size_mb as u64,
        fs_uuid,
        #[cfg(feature = "tracked")]
        tracking,
        #[cfg(feature = "tracked")]
        retired: retired.map(|retired| RetiredReport {
            label: retired.label,
            snapshot: retired.snapshot,
            previous: retired.previous,
        }),
        warnings: reporter.into_warnings(),
    })
}

/// Fills the freshly created image (base image, then host additions, then
/// the root owner) and writes its metadata to `output`, returning the
/// filesystem UUID.
///
/// Takes the builder by value so it is dropped, and its file mapping
/// released, by the time this returns, also on error.
#[allow(clippy::too_many_arguments)] // One call site; the arguments are create's own locals.
fn populate_and_write(
    mut builder: Ext4ImageBuilder,
    output: &Path,
    options: &CreateOptions,
    additions: &[Addition],
    host_trees: Option<Vec<HostTree>>,
    base_job: Option<BaseJob>,
    reporter: &mut Reporter,
) -> Result<[u8; 16], Error> {
    // Creating a file-backed image can fall back to a dense file; report
    // that now, not after the whole import.
    flush_builder_warnings(&mut builder, reporter);

    builder.create_root_dir().map_err(builder_failure)?;
    builder.create_lost_and_found().map_err(builder_failure)?;
    builder.reserve_inodes();
    builder.set_host_owner(options.host_owner);

    #[cfg(feature = "oci")]
    if let Some(BaseJob {
        source,
        worker: oci,
    }) = base_job
    {
        // Report the phase here, on the caller's thread, like every other
        // phase: a callback never moves to the library's OCI thread.
        reporter.phase(Phase::Pulling);
        // The builder travels with the job and comes back: the worker has
        // no access to the caller's stack, and the import result must not
        // hide the builder, because warnings are read from it afterwards.
        let (returned_builder, imported) = oci
            .run(move |runtime| {
                let imported = match source {
                    ImageSource::Local(image) => image.import(&mut builder, runtime.handle()),
                    ImageSource::Remote(image) => image.import(&mut builder, runtime.handle()),
                };
                (builder, imported)
            })
            .map_err(oci_worker_failure)?;
        builder = returned_builder;
        imported.map_err(oci_failure)?;
        // Skipped xattrs surface while the layers are applied.
        flush_builder_warnings(&mut builder, reporter);
    }
    // Without the OCI feature there is no base job to apply.
    #[cfg(not(feature = "oci"))]
    let _ = base_job;

    // Import a directory before anything that needs it as a destination.  This
    // lets `--add b:/a` provide `/a/b` for a later `--add c:/a/b`.
    let mut import_order: Vec<_> = (0..additions.len()).collect();
    import_order.sort_by_key(|&index| additions[index].target().matches('/').count());
    let total = additions.len() as u64;
    for (done, index) in import_order.into_iter().enumerate() {
        reporter.phase(Phase::Importing {
            done: done as u64,
            total,
        });
        let tree = host_trees.as_ref().map(|trees| &trees[index]);
        import_addition(&mut builder, &additions[index], tree).map_err(builder_failure)?;
    }
    if total > 0 {
        reporter.phase(Phase::Importing { done: total, total });
    }

    // Applied last so a root entry in a --from layer cannot override it.
    if let Some((uid, gid)) = options.root_owner {
        builder
            .set_inode_owner(EXT4_ROOT_INO, uid, gid)
            .map_err(builder_failure)?;
    }

    // Covers anything the host import ever reports; taking an empty list is
    // free.
    flush_builder_warnings(&mut builder, reporter);

    let fs_uuid = builder.superblock.s_uuid;
    let output_text = output.to_str().ok_or_else(|| {
        Error::InvalidInput(format!(
            "output path is not valid UTF-8: {}",
            output.display()
        ))
    })?;
    builder
        .write_to_file(output_text)
        .map_err(|source| Error::Io {
            context: format!("cannot write {}", output.display()),
            source,
        })?;
    // Returning drops the builder, and with it the file mapping that would
    // keep Windows from removing the image if tracking fails next.
    Ok(fs_uuid)
}

/// Removes the image a failed create left at `output`, reporting a removal
/// that fails as [`Warning::ImageNotRemoved`] rather than replacing the
/// error that caused it. Returns whether the image is gone.
fn remove_failed_image(output: &Path, reporter: &mut Reporter) -> bool {
    match fs::remove_file(output) {
        Ok(()) => true,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => true,
        Err(error) => {
            reporter.warn(Warning::ImageNotRemoved {
                image: output.to_path_buf(),
                reason: error.to_string(),
            });
            false
        }
    }
}

/// Moves the builder's buffered warnings into the reporter, so a live
/// listener sees them at the stage they happened rather than all at the
/// end.
fn flush_builder_warnings(builder: &mut Ext4ImageBuilder, reporter: &mut Reporter) {
    for warning in builder.take_warnings() {
        reporter.warn(warning.into());
    }
}

/// Classifies the failure to create the output file. A size with no room
/// for one block group is [`Error::NoSpace`] (the builder carries it inside
/// the `io::Error`); a full host volume stays [`Error::Io`] with its
/// `StorageFull` kind and free-space message, because the remedy is freeing
/// host storage, not growing the image.
fn create_file_error(output: &Path, source: std::io::Error) -> Error {
    let typed_no_space = source
        .get_ref()
        .and_then(|inner| inner.downcast_ref::<Error>())
        .is_some_and(|error| matches!(error, Error::NoSpace));
    if typed_no_space {
        return Error::NoSpace;
    }
    Error::Io {
        context: format!("cannot create {}", output.display()),
        source,
    }
}

/// Keeps the typed error a builder operation produced (today
/// [`Error::NoSpace`]) and wraps anything unclassified as
/// [`Error::Internal`].
fn builder_failure(error: anyhow::Error) -> Error {
    match error.downcast::<Error>() {
        Ok(error) => error,
        Err(error) => Error::Internal(error),
    }
}

/// Maps a failure to start the OCI worker or run one of its jobs: a
/// startup failure is a local resource failure ([`Error::Io`]); a worker
/// that stopped or panicked is internal.
#[cfg(feature = "oci")]
fn oci_worker_failure(error: oci::RunError) -> Error {
    match error {
        oci::RunError::Runtime(source) => oci_runtime_failure(source),
        oci::RunError::Work(error) => Error::Internal(error),
    }
}

/// The runtime the OCI work needs could not start: a local resource
/// failure, not an image or network one, so it stays [`Error::Io`].
#[cfg(feature = "oci")]
fn oci_runtime_failure(source: std::io::Error) -> Error {
    Error::Io {
        context: "cannot start the runtime that pulls the base image".to_owned(),
        source,
    }
}

/// Keeps an exhausted image typed as [`Error::NoSpace`] even when the
/// builder error surfaces while applying an OCI layer; every other import
/// failure keeps its whole anyhow context chain as [`Error::Oci`].
#[cfg(feature = "oci")]
fn oci_failure(error: anyhow::Error) -> Error {
    if any_cause_is_no_space(&error) {
        Error::NoSpace
    } else {
        Error::Oci(error)
    }
}

/// Whether `error` or any cause in its chain is [`Error::NoSpace`].
#[cfg(feature = "oci")]
fn any_cause_is_no_space(error: &anyhow::Error) -> bool {
    let mut cause: &(dyn std::error::Error + 'static) = error.as_ref();
    loop {
        if matches!(cause.downcast_ref::<Error>(), Some(Error::NoSpace)) {
            return true;
        }
        match std::error::Error::source(cause) {
            Some(source) => cause = source,
            None => return false,
        }
    }
}

/// Writes the base refs and the sidecar, and decides what a failure means.
///
/// With `allow_untracked` the created image is kept and reported as a
/// warning; without it the image is removed and the failure is
/// [`Error::TrackingFailed`].
#[cfg(feature = "tracked")]
fn finish_or_warn(
    output: &Path,
    fs_uuid: [u8; 16],
    prepared: &TrackingPrepared,
    image_size_mib: usize,
    tracking: Option<&TrackingOptions>,
    reporter: &mut Reporter,
) -> Result<Option<TrackingReport>, Error> {
    match finish_tracking(output, fs_uuid, prepared, image_size_mib, reporter) {
        Ok(finished) => Ok(Some(tracking_report(finished))),
        Err(error) => {
            if tracking.is_some_and(|tracking| tracking.allow_untracked) {
                reporter.warn(Warning::TrackingUnavailable {
                    image: output.to_path_buf(),
                    reason: error.chain(),
                });
                return Ok(None);
            }
            // The base refs were rolled back by finish_tracking; removing
            // the image is the last step, so an `Err` leaves nothing but
            // the refs that cleanup could not delete, which the error's
            // `leftover_refs` names. A removal that fails is a warning of
            // its own rather than a second cause pointing the wrong way.
            let image_removed = remove_failed_image(output, reporter);
            let error = match error {
                Error::TrackingFailed {
                    leftover_refs,
                    source,
                    ..
                } => Error::TrackingFailed {
                    leftover_refs,
                    image_removed,
                    source,
                },
                other => other,
            };
            Err(error)
        }
    }
}

/// Turns the tracking layer's result into the API's.
#[cfg(feature = "tracked")]
fn tracking_report(finished: FinishedTracking) -> TrackingReport {
    let refs = TrackedRefs::in_namespace(&finished.ref_namespace, &finished.label);
    TrackingReport {
        label: finished.label,
        sidecar_path: finished.sidecar_path,
        repos: finished
            .repos
            .into_iter()
            .map(|repo| RepoBase {
                root: repo.root,
                refs: refs.clone(),
                base_commit: repo.base_commit,
                dirty_at_create: repo.dirty_at_create,
            })
            .collect(),
        notes: finished.notes,
        elapsed: finished.elapsed,
    }
}

/// One host addition, validated and resolved.
struct Addition {
    source: PathBuf,
    /// The image entry name: the source basename, or the exact target's
    /// last component.
    name: String,
    /// The destination directory, normalized to an absolute image path.
    destination: String,
    is_dir: bool,
}

impl Addition {
    fn from_host_path(host_path: &HostPath) -> Result<Self, Error> {
        // `HostPath::parse` and `HostPath::new` already rewrite a verbatim
        // source; doing it here too keeps a struct built any other way
        // (and the `PathBuf` a caller stored) usable.
        let source = normalize_verbatim_path(host_path.source.clone());
        validate_add_source(&source)?;
        let target = normalize_destination(&host_path.target)?;
        let is_dir = fs::symlink_metadata(&source)
            .map_err(|error| Error::Io {
                context: format!("cannot inspect add source {}", source.display()),
                source: error,
            })?
            .file_type()
            .is_dir();
        // An exact target names the final path, so its last component is
        // the image entry name and its parent the destination directory.
        // The image root has no name to give: it is the filesystem itself,
        // already holding `lost+found`, so no source can land *as* it.
        let (destination, name) = if host_path.exact {
            let Some((parent, name)) = target.rsplit_once('/').filter(|(_, name)| !name.is_empty())
            else {
                return Err(Error::InvalidInput(format!(
                    "an exact target must name an entry below the image root, not {target}: {}",
                    source.display()
                )));
            };
            (
                if parent.is_empty() {
                    "/".to_owned()
                } else {
                    parent.to_owned()
                },
                name.to_owned(),
            )
        } else {
            let source_name = source
                .file_name()
                .and_then(|name| name.to_str())
                .expect("additions validate their source name while parsing")
                .to_owned();
            (target, source_name)
        };
        // The entry name becomes a directory record. An exact target's
        // components were checked above, but `--add` takes it from the
        // source basename, whose encoding can exceed the ext4 limit on a
        // host that counts UTF-16 units; refuse it before the output file
        // is truncated rather than during the import.
        Ext4ImageBuilder::validate_name(&name).map_err(|error| {
            Error::InvalidInput(format!("cannot create image entry {name:?}: {error}"))
        })?;
        Ok(Self {
            source,
            name,
            destination,
            is_dir,
        })
    }

    /// The absolute image path the addition lands at.
    fn target(&self) -> String {
        if self.destination == "/" {
            format!("/{}", self.name)
        } else {
            format!("{}/{}", self.destination, self.name)
        }
    }
}

/// Imports one addition: a host directory is merged into an existing image
/// directory of the same name, anything else replaces the existing entry.
/// A pre-scanned `tree` is imported without walking the host again.
fn import_addition(
    builder: &mut Ext4ImageBuilder,
    addition: &Addition,
    tree: Option<&HostTree>,
) -> Result<()> {
    let destination_parent = builder.ensure_host_destination(&addition.destination)?;
    match builder.lookup_dir_entry(destination_parent, &addition.name)? {
        Some(inode) if addition.is_dir && builder.is_directory(inode) => {
            builder.overlay_host_directory(inode, &addition.source)?;
        }
        _ => {
            builder.remove_dir_entry(destination_parent, &addition.name)?;
            // `name` is the entry the addition becomes: the source basename,
            // or an exact target's last component, which may differ from it.
            match tree {
                Some(tree) => {
                    builder.import_host_tree_named(destination_parent, &addition.name, tree)?;
                }
                None => {
                    builder.import_host_path_streaming_named(
                        destination_parent,
                        &addition.name,
                        &addition.source,
                    )?;
                }
            };
        }
    }
    Ok(())
}

/// Rewrites `/` to `\` after a `\\?\` prefix. Verbatim paths reach the
/// filesystem without Win32 normalization, where `/` is an ordinary
/// filename byte, so `\\?\C:/dir` cannot be opened even though the same
/// slashes are fine in `C:/dir` and get normalized in `//?/C:/dir`.
fn normalize_verbatim_source(source: &str) -> String {
    match source.strip_prefix(r"\\?\") {
        Some(rest) if rest.contains('/') => format!(r"\\?\{}", rest.replace('/', "\\")),
        _ => source.to_owned(),
    }
}

/// The [`PathBuf`] form of [`normalize_verbatim_source`], for sources a
/// caller built with [`HostPath::new`] instead of parsing.
///
/// The rewrite works on UTF-16 code units, so a verbatim path carrying a
/// name that is not valid Unicode keeps its bytes. On other platforms a
/// leading `\\?\` is an ordinary name and is left alone.
#[cfg(windows)]
fn normalize_verbatim_path(source: PathBuf) -> PathBuf {
    use std::{
        ffi::OsString,
        os::windows::ffi::{OsStrExt, OsStringExt},
    };
    const PREFIX: [u16; 4] = [b'\\' as u16, b'\\' as u16, b'?' as u16, b'\\' as u16];
    let mut wide: Vec<u16> = source.as_os_str().encode_wide().collect();
    if wide.len() <= PREFIX.len()
        || !wide.starts_with(&PREFIX)
        || !wide[PREFIX.len()..].contains(&(b'/' as u16))
    {
        return source;
    }
    for unit in &mut wide[PREFIX.len()..] {
        if *unit == b'/' as u16 {
            *unit = b'\\' as u16;
        }
    }
    PathBuf::from(OsString::from_wide(&wide))
}

#[cfg(not(windows))]
fn normalize_verbatim_path(source: PathBuf) -> PathBuf {
    source
}

/// Rejects a source that cannot supply the entry name: a filesystem root,
/// which has no basename, or a basename that is not valid UTF-8. An exact
/// target names the entry itself, but a filesystem root is still refused
/// for the reason in the match arm below.
fn validate_add_source(source: &Path) -> Result<(), Error> {
    match source.file_name().and_then(|name| name.to_str()) {
        Some(_) => Ok(()),
        // An exact target names the entry itself, but a filesystem root is
        // still refused: `create` makes the output before it walks the
        // source, and its containment check cannot exclude an output from a
        // tree that contains every path. A whole filesystem is not a
        // supported import source.
        None if source.parent().is_none() => Err(Error::InvalidInput(format!(
            "add source is a filesystem root and cannot be imported; map a directory \
             inside it instead: {}",
            source.display()
        ))),
        None => Err(Error::InvalidInput(format!(
            "add source has no valid UTF-8 file name: {}",
            source.display()
        ))),
    }
}

/// Returns whether `index` is the `:/` portion of a Windows `C:/` prefix.
fn is_windows_drive_separator(value: &str, index: usize) -> bool {
    let Some(&drive) = value.as_bytes().get(index.saturating_sub(1)) else {
        return false;
    };
    if !drive.is_ascii_alphabetic() {
        return false;
    }
    let prefix = &value[..index - 1];
    prefix.is_empty() || prefix.ends_with("\\\\?\\") || prefix.ends_with("//?/")
}

/// Canonicalizes a destination to an absolute slash-separated image path.
fn normalize_destination(destination: &str) -> Result<String, Error> {
    if !destination.starts_with('/') {
        return Err(Error::InvalidInput(format!(
            "destination must be an absolute image path: {destination}"
        )));
    }
    let components: Vec<_> = destination
        .split('/')
        .filter(|component| !component.is_empty())
        .collect();
    if components
        .iter()
        .any(|component| *component == "." || *component == "..")
    {
        return Err(Error::InvalidInput(format!(
            "destination cannot contain '.' or '..': {destination}"
        )));
    }
    // Every component becomes a directory record: the intermediate ones
    // `ensure_host_destination` creates and, for an exact target, the
    // entry itself. Checking now keeps an unusable path an input error
    // instead of a builder failure in the middle of the import, after the
    // output file has been truncated.
    for component in &components {
        Ext4ImageBuilder::validate_name(component).map_err(|error| {
            Error::InvalidInput(format!(
                "destination component {component:?} is not usable as an image name: {error}"
            ))
        })?;
    }
    Ok(if components.is_empty() {
        "/".to_owned()
    } else {
        format!("/{}", components.join("/"))
    })
}

/// Returns every distinct directory that must be created for `additions`.
fn destination_directories(additions: &[Addition]) -> HashSet<String> {
    additions
        .iter()
        .flat_map(|addition| {
            let mut path = String::new();
            addition
                .destination
                .split('/')
                .filter(|component| !component.is_empty())
                .map(move |component| {
                    path.push('/');
                    path.push_str(component);
                    path.clone()
                })
        })
        .collect()
}

/// Rejects additions whose basenames would map to the same image path.
fn reject_target_collisions(
    additions: &[Addition],
    destination_directories: &HashSet<String>,
) -> Result<(), Error> {
    let mut targets = HashSet::new();
    for addition in additions {
        let target = addition.target();
        if !targets.insert(target.clone()) {
            return Err(Error::InvalidInput(format!(
                "multiple additions target {target}"
            )));
        }
        if destination_directories.contains(&target) && !addition.is_dir {
            return Err(Error::InvalidInput(format!(
                "addition targets {target}, which is also needed as another addition's \
                 destination directory"
            )));
        }
    }
    Ok(())
}

/// Rejects an output image that lies inside an `--add` source.
///
/// `create` creates the output file (sparse, of its full size) before a
/// streaming import walks the source, and the scanning pass of an
/// auto-sized create would read an image an earlier run left there. Either
/// way the import would treat the image as payload and ask for as many
/// blocks as the whole filesystem has, failing partway through. A source
/// that is a file cannot contain the output, so only an equal path is
/// rejected there.
fn reject_output_inside_add_source(output: &Path, additions: &[Addition]) -> Result<(), Error> {
    // Without a resolvable location the output cannot be inside a source
    // either; `new_file` reports the real error when the directory is
    // missing.
    let Some(resolved) = comparable_location(output) else {
        return Ok(());
    };
    let resolved = crate::host::canonical_normalized(&resolved);
    for addition in additions {
        let source = crate::host::canonical_normalized(&addition.source);
        let inside = resolved == source
            || resolved
                .strip_prefix(&source)
                .is_some_and(|rest| rest.starts_with('/'));
        if inside {
            return Err(Error::InvalidInput(format!(
                "output image {} is inside the add source {}: the image is created before \
                 the source is imported and would be copied into itself; choose an output \
                 path outside the source",
                output.display(),
                addition.source.display()
            )));
        }
    }
    Ok(())
}

/// The output's location with every existing ancestor resolved, so it can
/// be compared with a canonical source before the image file exists;
/// `None` when no ancestor can be resolved.
///
/// The deepest existing ancestor is the one canonicalized, not the direct
/// parent: `src/build/images/out.img` names two directories that may not
/// exist yet, and resolving only `src/build/images` would fail and silently
/// skip the containment check on the whole path.
///
/// The missing names are read as path components, not with
/// [`Path::file_name`]: a path such as `src/missing/../out.img` has a
/// parent ending in `..`, for which `file_name` is `None`. Every `..`
/// below the existing ancestor implies a component that does not exist, so
/// the path cannot be opened anyway; keeping the components is enough to
/// compare it conservatively.
fn comparable_location(output: &Path) -> Option<PathBuf> {
    if let Ok(resolved) = fs::canonicalize(output) {
        return Some(resolved);
    }
    // Names below the deepest existing ancestor, nearest last. They cannot
    // contain symlinks (they do not exist), so appending them to the
    // canonical ancestor keeps the comparison meaningful.
    let mut missing: Vec<&OsStr> = vec![reappendable_component(output)?];
    let mut ancestor = output.parent();
    while let Some(current) = ancestor {
        // The empty parent of a single relative component means the
        // current directory.
        let existing = if current.as_os_str().is_empty() {
            Path::new(".")
        } else {
            current
        };
        if let Ok(mut resolved) = fs::canonicalize(existing) {
            for component in missing.iter().rev() {
                resolved.push(component);
            }
            return Some(resolved);
        }
        missing.push(reappendable_component(current)?);
        ancestor = current.parent();
    }
    None
}

/// The last component of `path`, spelled as it must be pushed back below a
/// canonical ancestor. Unlike [`Path::file_name`], this keeps `.` and `..`
/// instead of returning `None` for a path that ends in them.
fn reappendable_component(path: &Path) -> Option<&OsStr> {
    match path.components().next_back()? {
        Component::Normal(name) => Some(name),
        Component::CurDir => Some(OsStr::new(".")),
        Component::ParentDir => Some(OsStr::new("..")),
        Component::RootDir | Component::Prefix(_) => None,
    }
}

/// A resolved base image and the worker that owns its runtime.
#[cfg(feature = "oci")]
struct BaseJob {
    source: ImageSource,
    worker: oci::OciWorker,
}

/// Without the OCI feature no base image can exist; the type keeps the
/// create signature the same in both builds.
#[cfg(not(feature = "oci"))]
enum BaseJob {}

#[cfg(feature = "oci")]
enum ImageSource {
    Local(LocalImage),
    Remote(Box<RemoteImage>),
}

#[cfg(feature = "oci")]
impl ImageSource {
    fn size_mib(&self) -> Result<usize> {
        match self {
            Self::Local(image) => local_image_size_mib(image.size()),
            Self::Remote(image) => image.size_mib(),
        }
    }
}

/// Resolves explicit transports first; a plain name favors a locally present
/// image and otherwise uses the registry without ever pulling through an engine.
#[cfg(feature = "oci")]
async fn resolve_image(base: &BaseImage) -> Result<ImageSource> {
    match base {
        BaseImage::Docker(name) => {
            let image = LocalImage::find(name, &[Engine::Docker], true)
                .await?
                .expect("strict lookup reports a missing image as an error");
            Ok(ImageSource::Local(image))
        }
        BaseImage::Podman(name) => {
            let image = LocalImage::find(name, &[Engine::Podman], true)
                .await?
                .expect("strict lookup reports a missing image as an error");
            Ok(ImageSource::Local(image))
        }
        BaseImage::Registry(reference) => Ok(ImageSource::Remote(Box::new(
            RemoteImage::resolve(reference).await?,
        ))),
        BaseImage::Auto(name) => {
            match LocalImage::find(name, &[Engine::Podman, Engine::Docker], false).await? {
                Some(local) => Ok(ImageSource::Local(local)),
                None => Ok(ImageSource::Remote(Box::new(
                    RemoteImage::resolve(name).await?,
                ))),
            }
        }
    }
}

#[cfg(feature = "oci")]
fn local_image_size_mib(size: u64) -> Result<usize> {
    // Keep the computation integral: floor(size * 1.2) plus the buffer, then
    // round the resulting filesystem allocation up to a MiB.
    let payload = size
        .checked_mul(6)
        .ok_or_else(|| anyhow!("local image size calculation overflow"))?
        / 5;
    image_size_mib(payload, 1)
}

/// Combines the independent base-image and host-tree sizing estimates.
fn output_image_size_mib(
    host_size: usize,
    image_size: Option<usize>,
    has_host_additions: bool,
) -> Result<usize> {
    match (image_size, has_host_additions) {
        (Some(image_size), true) => host_size
            .checked_add(image_size)
            .ok_or_else(|| anyhow!("combined image size overflows usize")),
        (Some(image_size), false) => Ok(image_size),
        (None, _) => Ok(host_size),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ext4::reader::ImageReader;
    #[cfg(feature = "tracked")]
    use crate::host::git::{Repo, test_support::repo_fixture};
    #[cfg(feature = "tracked")]
    use crate::tracked::sidecar::Sidecar;
    #[cfg(feature = "tracked")]
    use std::{path::PathBuf, sync::Mutex};

    /// Keeps every callback so a test can assert what a wrapper would see.
    #[cfg(feature = "tracked")]
    #[derive(Default)]
    struct RecordingEvents {
        warnings: Mutex<Vec<Warning>>,
        phases: Mutex<Vec<Phase>>,
    }

    #[cfg(feature = "tracked")]
    impl Events for RecordingEvents {
        fn warning(&self, warning: &Warning) {
            self.warnings.lock().unwrap().push(warning.clone());
        }

        fn phase(&self, phase: Phase) {
            self.phases.lock().unwrap().push(phase);
        }
    }

    #[test]
    fn the_public_options_are_send_and_sync() {
        fn assert_send_sync<T: Send + Sync>() {}
        fn assert_send<T: Send>() {}
        // The OCI import closure hands the builder to the scoped thread.
        assert_send::<Ext4ImageBuilder>();
        assert_send_sync::<CreateOptions>();
        #[cfg(feature = "tracked")]
        assert_send_sync::<TrackingOptions>();
        assert_send_sync::<ReplacePolicy>();
        assert_send_sync::<HostPath>();
        #[cfg(feature = "oci")]
        assert_send_sync::<BaseImage>();
        assert_send_sync::<Warning>();
        assert_send_sync::<Phase>();
        assert_send_sync::<Error>();
        #[cfg(feature = "tracked")]
        assert_send_sync::<super::super::RepoFailure>();
        assert_send_sync::<super::super::Gate>();
    }

    #[cfg(feature = "tracked")]
    #[test]
    fn events_see_import_progress_and_warnings() {
        let Some((repository, _repo)) = repo_fixture(&[("a.txt", "a\n")]) else {
            return;
        };
        // An uncommitted file makes the repository dirty at create, which
        // is one of the warnings the run emits.
        std::fs::write(repository.path().join("untracked.txt"), "x\n").unwrap();
        let output_directory = tempfile::tempdir().unwrap();
        let output = output_directory.path().join("out.img");
        let events = Arc::new(RecordingEvents::default());
        let options = CreateOptions {
            host_paths: vec![HostPath::new(repository.path(), "/opt")],
            size_mib: Some(16),
            tracking: Some(TrackingOptions {
                allow_untracked: false,
                ..Default::default()
            }),
            events: Some(events.clone()),
            ..Default::default()
        };

        let report = create(&output, &options).unwrap();
        let phases = events.phases.lock().unwrap().clone();
        assert!(
            phases.contains(&Phase::Importing { done: 0, total: 1 }),
            "{phases:?}"
        );
        assert!(
            phases.contains(&Phase::Importing { done: 1, total: 1 }),
            "{phases:?}"
        );
        assert!(phases.contains(&Phase::Publishing), "{phases:?}");
        let warnings = events.warnings.lock().unwrap().clone();
        assert!(
            warnings
                .iter()
                .any(|warning| matches!(warning, Warning::DirtyAtCreate { .. })),
            "{warnings:?}"
        );
        // The report keeps exactly what the callbacks observed.
        assert_eq!(report.warnings, warnings);
    }

    #[cfg(feature = "oci")]
    #[test]
    fn a_create_with_a_base_image_runs_inside_an_async_context() {
        let directory = tempfile::tempdir().unwrap();
        let output = directory.path().join("out.img");
        let options = CreateOptions {
            base: Some(BaseImage::Registry("Not A Valid Reference!".to_owned())),
            size_mib: Some(16),
            ..Default::default()
        };

        // An embedder with its own runtime calls the library from inside it.
        // Starting another runtime there would panic, so the OCI work has to
        // run on the library's own scoped thread. Resolution still fails
        // offline, before the image is written.
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let error = runtime
            .block_on(async { create(&output, &options) })
            .expect_err("an invalid registry reference cannot resolve");
        assert!(matches!(error, Error::Oci(_)), "{error:?}");
        assert!(!output.exists(), "resolution precedes the image write");
    }

    #[test]
    fn an_import_that_fails_after_the_output_was_created_removes_it() {
        let directory = tempfile::tempdir().unwrap();
        let source = directory.path().join("big.bin");
        // Larger than a 16 MiB image can hold, so the import runs out of
        // space after `new_file` truncated the output.
        std::fs::write(&source, vec![0xa5u8; 32 << 20]).unwrap();
        let output = directory.path().join("out.img");
        std::fs::write(&output, b"the old image").unwrap();
        let options = CreateOptions {
            host_paths: vec![HostPath::new(&source, "/opt")],
            size_mib: Some(16),
            ..Default::default()
        };

        let error = create(&output, &options).expect_err("the file cannot fit");
        assert!(matches!(error, Error::NoSpace), "{error:?}");
        assert!(
            !output.exists(),
            "a half-built image must not be left where the old one was"
        );
    }

    #[cfg(feature = "tracked")]
    fn options_for(source: &Path, target: &str, allow_untracked: bool) -> CreateOptions {
        CreateOptions {
            host_paths: vec![HostPath::new(source, target)],
            size_mib: Some(16),
            tracking: Some(TrackingOptions {
                allow_untracked,
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    #[test]
    fn default_options_write_a_journaled_image() {
        let directory = tempfile::tempdir().unwrap();
        let output = directory.path().join("out.img");
        let report = create(&output, &CreateOptions::default()).unwrap();
        assert_eq!(report.size_mib, 16);
        #[cfg(feature = "tracked")]
        assert!(report.tracking.is_none());
        #[cfg(feature = "tracked")]
        assert!(report.retired.is_none());
        assert!(report.warnings.is_empty());
        let (_, state) = ImageReader::open(&output).unwrap();
        assert!(
            state.has_journal,
            "a derived Default must produce the safe, journaled image"
        );
    }

    #[cfg(feature = "tracked")]
    #[test]
    fn a_tracked_create_reports_the_uuid_and_refs() {
        let Some((repository, repo)) = repo_fixture(&[("a.txt", "a\n")]) else {
            return;
        };
        let output_directory = tempfile::tempdir().unwrap();
        let output = output_directory.path().join("out.img");
        let report = create(&output, &options_for(repository.path(), "/opt", false)).unwrap();

        let fs_uuid_hex = report.fs_uuid_hex();
        let tracking = report.tracking.expect("the create is tracked");
        assert_eq!(tracking.label, "out");
        assert_eq!(tracking.sidecar_path, Sidecar::path_for(&output));
        assert_eq!(tracking.repos.len(), 1);
        let base = &tracking.repos[0];
        assert_eq!(base.refs.base, "refs/ext4kit/out/base");
        assert_eq!(base.refs.head, "refs/ext4kit/out/head");
        assert_eq!(base.refs.chain, "refs/ext4kit/out/");
        assert_eq!(
            repo.rev_parse_optional(&base.refs.base).unwrap(),
            Some(base.base_commit.clone())
        );
        assert_eq!(fs_uuid_hex, Sidecar::load(&output).unwrap().image_uuid);
    }

    /// A wrapper that chooses its own namespace gets its refs there, the
    /// sidecar records the choice, and inspect reports it — without an
    /// option on any later call.
    #[cfg(feature = "tracked")]
    #[test]
    fn a_chosen_ref_namespace_holds_the_refs_and_is_recorded() {
        use crate::api::tracking_info;

        let Some((repository, repo)) = repo_fixture(&[("a.txt", "a\n")]) else {
            return;
        };
        let output_directory = tempfile::tempdir().unwrap();
        let output = output_directory.path().join("out.img");
        let options = CreateOptions {
            host_paths: vec![HostPath::new(repository.path(), "/opt")],
            size_mib: Some(16),
            tracking: Some(TrackingOptions {
                ref_namespace: Some("refs/sluice".to_owned()),
                allow_untracked: false,
                ..Default::default()
            }),
            ..Default::default()
        };

        let report = create(&output, &options).unwrap();
        let tracking = report.tracking.expect("the create is tracked");
        let base = &tracking.repos[0];
        assert_eq!(base.refs.base, "refs/sluice/out/base");
        assert_eq!(base.refs.head, "refs/sluice/out/head");
        assert_eq!(base.refs.chain, "refs/sluice/out/");
        assert_eq!(
            repo.rev_parse_optional(&base.refs.base).unwrap(),
            Some(base.base_commit.clone())
        );
        assert!(
            refs_with_prefix(&repo, "refs/ext4kit/").is_empty(),
            "the default namespace must stay untouched"
        );

        let sidecar = Sidecar::load(&output).unwrap();
        assert_eq!(sidecar.ref_namespace, "refs/sluice");

        let info = tracking_info(&output).unwrap().expect("the sidecar exists");
        assert_eq!(info.ref_namespace, "refs/sluice");
        assert_eq!(info.repos[0].refs.base, "refs/sluice/out/base");
    }

    #[cfg(feature = "tracked")]
    fn refs_with_prefix(repo: &crate::host::git::Repo, prefix: &str) -> Vec<String> {
        repo.refs_with_prefix(prefix).unwrap()
    }

    #[cfg(feature = "tracked")]
    fn options_in_namespace(source: &Path, namespace: &str) -> CreateOptions {
        CreateOptions {
            host_paths: vec![HostPath::new(source, "/opt")],
            size_mib: Some(16),
            tracking: Some(TrackingOptions {
                ref_namespace: Some(namespace.to_owned()),
                allow_untracked: false,
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    /// Rewrites `/opt/<repository>/a.txt` in the image, the way a guest
    /// would, so the next snapshot has something to publish.
    #[cfg(feature = "tracked")]
    fn change_a_txt(output: &Path, repository: &Path) {
        let name = repository.file_name().unwrap().to_str().unwrap();
        let mut builder = Ext4ImageBuilder::open(output).unwrap();
        builder
            .write_path(
                &format!("/opt/{name}/a.txt"),
                &b"changed\n"[..],
                8,
                crate::vfs::edit::EntryAttributes::default(),
            )
            .unwrap();
        builder.write_to_file(output.to_str().unwrap()).unwrap();
    }

    /// Every invalid namespace is refused as input before anything exists:
    /// no image, no sidecar and no new ref.
    #[cfg(feature = "tracked")]
    #[test]
    fn an_invalid_ref_namespace_writes_nothing() {
        let Some((repository, repo)) = repo_fixture(&[("a.txt", "a\n")]) else {
            return;
        };
        let output_directory = tempfile::tempdir().unwrap();
        let output = output_directory.path().join("out.img");
        let refs_before = refs_with_prefix(&repo, "refs/");
        for namespace in [
            "refs",
            "refs/",
            "heads/x",
            "refs/x/",
            "refs/heads",
            "refs/heads/x",
            "refs/tags/x",
            "refs/remotes/o/x",
            "refs/notes/x",
            "refs/stash",
            "refs/ext4kit",
            "refs/ext4kit/x",
            "refs/a..b",
            "refs/a b",
            "refs/a.lock",
        ] {
            let error = create(&output, &options_in_namespace(repository.path(), namespace))
                .expect_err(namespace);
            assert!(
                matches!(error, Error::InvalidInput(_)),
                "{namespace:?}: {error:?}"
            );
            assert!(!output.exists(), "{namespace:?} wrote an image");
            assert!(!Sidecar::path_for(&output).exists(), "{namespace:?}");
            assert_eq!(
                refs_with_prefix(&repo, "refs/"),
                refs_before,
                "{namespace:?}"
            );
        }
        // The near miss shares a prefix with refs/heads but not a component.
        let report = create(
            &output,
            &options_in_namespace(repository.path(), "refs/heads-x"),
        )
        .expect("refs/heads-x is outside refs/heads");
        assert_eq!(
            report.tracking.unwrap().repos[0].refs.base,
            "refs/heads-x/out/base"
        );
    }

    /// The whole chain under a custom namespace: create, a snapshot that
    /// publishes, and a re-create that retires the chain. No ref ever
    /// lands in the default namespace.
    #[cfg(feature = "tracked")]
    #[test]
    fn a_custom_namespace_holds_the_whole_chain() {
        let Some((repository, repo)) = repo_fixture(&[("a.txt", "a\n")]) else {
            return;
        };
        let output_directory = tempfile::tempdir().unwrap();
        let output = output_directory.path().join("out.img");
        let options = options_in_namespace(repository.path(), "refs/sluice");
        create(&output, &options).unwrap();

        change_a_txt(&output, repository.path());
        let report = crate::api::snapshot(&output, &Default::default()).unwrap();
        let repo_report = &report.repos[0];
        assert_eq!(repo_report.refs.head, "refs/sluice/out/head");
        let crate::api::RepoOutcome::Published(head) = &repo_report.outcome else {
            panic!("the change publishes: {:?}", repo_report.outcome);
        };
        assert_eq!(
            repo.rev_parse_optional("refs/sluice/out/head")
                .unwrap()
                .as_ref(),
            Some(head)
        );

        // Re-creating over the tracked image retires its chain within the
        // namespace the old sidecar recorded.
        let recreated = create(&output, &options).unwrap();
        let retired = recreated.retired.expect("the old image was tracked");
        assert!(
            retired
                .previous
                .iter()
                .all(|(name, _)| name.starts_with("refs/sluice/out/previous/")),
            "{:?}",
            retired.previous
        );
        assert!(
            retired
                .previous
                .iter()
                .any(|(name, sha)| name.ends_with("/head") && sha == head),
            "the published head is kept under previous/: {:?}",
            retired.previous
        );
        assert!(
            repo.rev_parse_optional("refs/sluice/out/base")
                .unwrap()
                .is_some()
        );
        assert!(
            refs_with_prefix(&repo, "refs/ext4kit/").is_empty(),
            "{:?}",
            refs_with_prefix(&repo, "refs/ext4kit/")
        );
    }

    /// A re-create under another namespace does not inherit the old
    /// image's exemption: a same-named chain there belongs to someone
    /// else, and the refusal comes before the old image is retired.
    #[cfg(feature = "tracked")]
    #[test]
    fn a_label_taken_in_the_new_namespace_is_refused_before_retiring() {
        let Some((repository, repo)) = repo_fixture(&[("a.txt", "a\n")]) else {
            return;
        };
        let output_directory = tempfile::tempdir().unwrap();
        let output = output_directory.path().join("out.img");
        let old = create(&output, &options_for(repository.path(), "/opt", false)).unwrap();
        let old_base = old.tracking.unwrap().repos[0].base_commit.clone();
        // Another image's chain under the namespace the re-create asks for.
        repo.update_ref_stdin(&format!("create refs/sluice/out/base {old_base}\n"))
            .unwrap();
        let image_before = fs::read(&output).unwrap();

        let error = create(
            &output,
            &options_in_namespace(repository.path(), "refs/sluice"),
        )
        .expect_err("the label is taken in refs/sluice");
        assert!(matches!(error, Error::TrackingRefused(_)), "{error:?}");
        assert_eq!(
            fs::read(&output).unwrap(),
            image_before,
            "the old image survives"
        );
        assert_eq!(
            repo.rev_parse_optional("refs/ext4kit/out/base").unwrap(),
            Some(old_base),
            "the old chain was not retired"
        );
        assert!(
            refs_with_prefix(&repo, "refs/ext4kit/out/previous/").is_empty(),
            "nothing moved to previous/"
        );
    }

    /// Re-creating a default-namespace image under another namespace
    /// retires the old chain where the old sidecar put it, and starts the
    /// new chain in the new namespace: refs never move between namespaces.
    #[cfg(feature = "tracked")]
    #[test]
    fn a_recreate_in_another_namespace_retires_in_the_old_one() {
        let Some((repository, repo)) = repo_fixture(&[("a.txt", "a\n")]) else {
            return;
        };
        let output_directory = tempfile::tempdir().unwrap();
        let output = output_directory.path().join("out.img");
        create(&output, &options_for(repository.path(), "/opt", false)).unwrap();
        change_a_txt(&output, repository.path());
        let report = crate::api::snapshot(&output, &Default::default()).unwrap();
        let crate::api::RepoOutcome::Published(head) = &report.repos[0].outcome else {
            panic!("the change publishes: {:?}", report.repos[0].outcome);
        };
        assert_eq!(report.repos[0].refs.head, "refs/ext4kit/out/head");

        let recreated = create(
            &output,
            &options_in_namespace(repository.path(), "refs/sluice"),
        )
        .unwrap();

        let retired = recreated.retired.expect("the old image was tracked");
        assert!(
            retired
                .previous
                .iter()
                .all(|(name, _)| name.starts_with("refs/ext4kit/out/previous/")),
            "{:?}",
            retired.previous
        );
        assert!(
            retired
                .previous
                .iter()
                .any(|(name, sha)| name.ends_with("/head") && sha == head),
            "the published head is kept under previous/: {:?}",
            retired.previous
        );
        let kept = refs_with_prefix(&repo, "refs/ext4kit/out/previous/");
        assert_eq!(kept.len(), retired.previous.len(), "{kept:?}");
        assert_eq!(
            repo.rev_parse_optional("refs/ext4kit/out/base").unwrap(),
            None
        );
        assert_eq!(
            repo.rev_parse_optional("refs/ext4kit/out/head").unwrap(),
            None
        );

        let new_base = &recreated.tracking.expect("the create is tracked").repos[0];
        assert_eq!(new_base.refs.base, "refs/sluice/out/base");
        assert_eq!(
            repo.rev_parse_optional("refs/sluice/out/base").unwrap(),
            Some(new_base.base_commit.clone())
        );
        assert!(
            refs_with_prefix(&repo, "refs/sluice/out/previous/").is_empty(),
            "nothing was retired into the new namespace"
        );
        assert_eq!(Sidecar::load(&output).unwrap().ref_namespace, "refs/sluice");
    }

    /// An exact target is recorded as the image path it landed at, so a
    /// snapshot walks the tree the import actually wrote. The old
    /// basename-appending behaviour recorded a path that did not exist.
    #[cfg(feature = "tracked")]
    #[test]
    fn a_tracked_exact_target_records_the_image_path_it_landed_at() {
        let Some((repository, repo)) = repo_fixture(&[("a.txt", "a\n")]) else {
            return;
        };
        let output_directory = tempfile::tempdir().unwrap();
        let output = output_directory.path().join("out.img");
        let options = CreateOptions {
            host_paths: vec![HostPath::at(repository.path(), "/work/data")],
            size_mib: Some(16),
            tracking: Some(TrackingOptions {
                allow_untracked: false,
                ..Default::default()
            }),
            ..Default::default()
        };

        let report = create(&output, &options).unwrap();
        let sidecar = Sidecar::load(&output).unwrap();
        assert_eq!(sidecar.mappings[0].image, "/work/data");
        assert_eq!(sidecar.mappings[0].repo_relative, "");
        assert_eq!(
            report.fs_uuid_hex(),
            sidecar.image_uuid,
            "the sidecar names the image the create wrote"
        );

        // The baseline holds the repository content at the tree root, not
        // under the host directory's name.
        let base = report.tracking.expect("the create is tracked").repos[0]
            .base_commit
            .clone();
        let shown = std::process::Command::new("git")
            .arg("-C")
            .arg(&repo.root)
            .args(["show", &format!("{base}:a.txt")])
            .output()
            .unwrap();
        assert!(
            shown.status.success(),
            "{}",
            String::from_utf8_lossy(&shown.stderr)
        );
        assert_eq!(shown.stdout, b"a\n");
    }

    /// Makes the base ref an unwritable path: a non-empty directory where
    /// the loose ref file has to go. Git removes an empty directory but
    /// cannot replace one holding an entry, and `for-each-ref` still
    /// succeeds, so the label pre-check passes and the write itself fails.
    #[cfg(feature = "tracked")]
    fn block_the_base_ref(repo: &Repo) {
        let base = repo.root.join(".git/refs/ext4kit/out/base");
        fs::create_dir_all(&base).unwrap();
        fs::write(base.join("keep"), "").unwrap();
    }

    #[cfg(feature = "tracked")]
    #[test]
    fn a_failed_ref_write_removes_the_image_by_default() {
        let Some((repository, repo)) = repo_fixture(&[("a.txt", "a\n")]) else {
            return;
        };
        block_the_base_ref(&repo);
        let output_directory = tempfile::tempdir().unwrap();
        let output = output_directory.path().join("out.img");

        let result = create(&output, &options_for(repository.path(), "/opt", false));
        let error = result.expect_err("a failed ref write must fail the create");
        let Error::TrackingFailed { leftover_refs, .. } = &error else {
            panic!("expected a tracking failure, got {error}");
        };
        assert!(leftover_refs.is_empty(), "{leftover_refs:?}");
        assert!(!output.exists(), "the image just written is removed");
        assert_eq!(
            repo.rev_parse_optional("refs/ext4kit/out/base").unwrap(),
            None
        );
    }

    #[cfg(feature = "tracked")]
    #[test]
    fn a_failed_ref_write_is_a_warning_when_untracked_is_allowed() {
        let Some((repository, repo)) = repo_fixture(&[("a.txt", "a\n")]) else {
            return;
        };
        block_the_base_ref(&repo);
        let output_directory = tempfile::tempdir().unwrap();
        let output = output_directory.path().join("out.img");

        let report = create(&output, &options_for(repository.path(), "/opt", true))
            .expect("allow_untracked keeps the image");
        assert!(output.exists());
        assert!(report.tracking.is_none());
        assert!(matches!(
            report.warnings.as_slice(),
            [Warning::TrackingUnavailable { image, .. }] if image == &output
        ));
        assert_eq!(
            repo.rev_parse_optional("refs/ext4kit/out/base").unwrap(),
            None
        );
    }

    /// Makes `Sidecar::write` fail after the base refs exist: the atomic
    /// write stages `<sidecar>.tmp` and renames it into place, so a
    /// directory at that staging path fails the write. A directory at the
    /// final sidecar path would fail earlier, in `prepare_tracking`.
    #[cfg(feature = "tracked")]
    fn block_the_sidecar(output: &Path) {
        let mut blocker = output.as_os_str().to_os_string();
        blocker.push(".ext4kit-tracked.tmp");
        fs::create_dir_all(PathBuf::from(blocker)).unwrap();
    }

    #[cfg(feature = "tracked")]
    #[test]
    fn a_failed_sidecar_write_removes_the_image_and_its_refs() {
        let Some((repository, repo)) = repo_fixture(&[("a.txt", "a\n")]) else {
            return;
        };
        let output_directory = tempfile::tempdir().unwrap();
        let output = output_directory.path().join("out.img");
        block_the_sidecar(&output);

        let result = create(&output, &options_for(repository.path(), "/opt", false));
        let error = result.expect_err("a failed sidecar write fails the create");
        let Error::TrackingFailed { leftover_refs, .. } = &error else {
            panic!("expected a tracking failure, got {error}");
        };
        assert!(leftover_refs.is_empty(), "{leftover_refs:?}");
        assert!(!output.exists(), "the image just written is removed");
        assert!(!Sidecar::path_for(&output).exists());
        assert_eq!(
            repo.rev_parse_optional("refs/ext4kit/out/base").unwrap(),
            None,
            "the base ref is removed by SHA"
        );
    }

    #[cfg(feature = "tracked")]
    #[test]
    fn a_failed_sidecar_write_is_a_warning_when_untracked_is_allowed() {
        let Some((repository, repo)) = repo_fixture(&[("a.txt", "a\n")]) else {
            return;
        };
        let output_directory = tempfile::tempdir().unwrap();
        let output = output_directory.path().join("out.img");
        block_the_sidecar(&output);

        let report = create(&output, &options_for(repository.path(), "/opt", true))
            .expect("allow_untracked keeps the image");
        assert!(output.exists());
        assert!(!Sidecar::path_for(&output).exists());
        assert!(report.tracking.is_none());
        assert!(matches!(
            report.warnings.as_slice(),
            [Warning::TrackingUnavailable { image, .. }] if image == &output
        ));
        assert_eq!(
            repo.rev_parse_optional("refs/ext4kit/out/base").unwrap(),
            None
        );
    }

    #[test]
    fn add_destination_preserves_windows_drive_prefix() {
        let host_path = HostPath::parse(r"C:\\work\\hosts:/etc").unwrap();
        assert_eq!(host_path.source(), Path::new(r"C:\\work\\hosts"));
        assert_eq!(host_path.target(), "/etc");
    }

    #[cfg(windows)]
    #[test]
    fn add_without_destination_preserves_forward_slash_drive_path() {
        let host_path = HostPath::parse("C:/work/hosts").unwrap();
        assert_eq!(host_path.source(), Path::new("C:/work/hosts"));
        assert_eq!(host_path.target(), "/");
    }

    #[test]
    fn extended_windows_drive_path_is_not_a_destination_separator() {
        let host_path = HostPath::parse(r"\\?\C:/work/hosts").unwrap();
        assert_eq!(host_path.source(), Path::new(r"\\?\C:\work\hosts"));
        assert_eq!(host_path.target(), "/");
        let host_path = HostPath::parse(r"\\?\C:/work/hosts:/etc").unwrap();
        assert_eq!(host_path.source(), Path::new(r"\\?\C:\work\hosts"));
        assert_eq!(host_path.target(), "/etc");
        let host_path = HostPath::parse(r"\\?\C:\work\hosts").unwrap();
        assert_eq!(host_path.source(), Path::new(r"\\?\C:\work\hosts"));
        assert_eq!(host_path.target(), "/");
    }

    #[cfg(windows)]
    #[test]
    fn new_normalizes_a_verbatim_source_like_parse() {
        // A `Path` built by an embedder bypasses the CLI string parser; it
        // must reach Win32 in the same form, or opening it fails.
        let built = HostPath::new(r"\\?\C:/work/hosts", "/etc");
        let parsed = HostPath::parse(r"\\?\C:/work/hosts:/etc").unwrap();
        assert_eq!(built.source(), Path::new(r"\\?\C:\work\hosts"));
        assert_eq!(built, parsed);
    }

    #[cfg(not(windows))]
    #[test]
    fn new_leaves_a_verbatim_shaped_source_alone_off_windows() {
        // On Unix a leading `\\?\` is an ordinary file name.
        let built = HostPath::new(r"\\?\C:/work/hosts", "/etc");
        assert_eq!(built.source(), Path::new(r"\\?\C:/work/hosts"));
    }

    #[test]
    fn at_targets_the_final_path_verbatim() {
        let directory = tempfile::tempdir().unwrap();
        let source = directory.path().join("src");
        fs::create_dir(&source).unwrap();
        // The exact constructor names the final path; the old one names a
        // destination directory and appends the basename.
        let exact = Addition::from_host_path(&HostPath::at(&source, "/work/data")).unwrap();
        assert_eq!(exact.target(), "/work/data");
        assert_eq!(exact.destination, "/work");
        assert_eq!(exact.name, "data");
        let nested = Addition::from_host_path(&HostPath::new(&source, "/work")).unwrap();
        assert_eq!(nested.target(), "/work/src");
        // The image root is the filesystem, not an entry a source can be.
        let root = Addition::from_host_path(&HostPath::at(&source, "/"));
        assert!(matches!(root, Err(Error::InvalidInput(_))));
    }

    /// A source directory holding a file, a nested directory and a `.git`
    /// directory, the shape a repository-root mapping imports.
    fn repository_tree(directory: &Path) -> PathBuf {
        let source = directory.join("repo");
        fs::create_dir_all(source.join(".git/objects")).unwrap();
        fs::create_dir_all(source.join("src")).unwrap();
        fs::write(source.join("README.md"), "hi\n").unwrap();
        fs::write(source.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
        fs::write(source.join("src/lib.rs"), "pub fn x() {}\n").unwrap();
        source
    }

    /// The names of `path`'s entries in `builder`.
    fn entry_names(builder: &Ext4ImageBuilder, path: &str) -> HashSet<String> {
        let directory = builder
            .resolve_directory(path)
            .unwrap()
            .unwrap_or_else(|| panic!("{path} is a directory"));
        builder
            .directory_entries(directory)
            .unwrap()
            .into_iter()
            .map(|(name, _)| name)
            .collect()
    }

    #[test]
    fn an_exact_target_places_the_contents_at_the_target_path() {
        // A fixed size imports by streaming; an estimated one pre-scans a
        // host tree first. Both must name the entry after the target.
        for size_mib in [Some(16), None] {
            let directory = tempfile::tempdir().unwrap();
            let source = repository_tree(directory.path());
            let output = directory.path().join("out.img");
            let options = CreateOptions {
                host_paths: vec![HostPath::at(&source, "/work/data")],
                size_mib,
                ..Default::default()
            };
            create(&output, &options).unwrap();

            let builder = Ext4ImageBuilder::open(&output).unwrap();
            // The contents are at /work/data; no basename level was added.
            assert_eq!(
                entry_names(&builder, "/work/data"),
                HashSet::from([".git".to_owned(), "README.md".to_owned(), "src".to_owned()]),
                "size {size_mib:?}"
            );
            assert_eq!(
                entry_names(&builder, "/work/data/src"),
                HashSet::from(["lib.rs".to_owned()])
            );
            assert!(builder.resolve_directory("/work/repo").unwrap().is_none());
        }
    }

    #[test]
    fn an_exact_target_renames_a_file_source() {
        for size_mib in [Some(16), None] {
            let directory = tempfile::tempdir().unwrap();
            let source = directory.path().join("a.txt");
            fs::write(&source, "hi\n").unwrap();
            let output = directory.path().join("out.img");
            let options = CreateOptions {
                host_paths: vec![HostPath::at(&source, "/work/renamed.txt")],
                size_mib,
                ..Default::default()
            };
            create(&output, &options).unwrap();

            let builder = Ext4ImageBuilder::open(&output).unwrap();
            assert_eq!(
                entry_names(&builder, "/work"),
                HashSet::from(["renamed.txt".to_owned()]),
                "size {size_mib:?}"
            );
            let work = builder.resolve_directory("/work").unwrap().unwrap();
            let file = builder
                .lookup_dir_entry(work, "renamed.txt")
                .unwrap()
                .unwrap();
            let mut content = Vec::new();
            builder.read_file(file, &mut content).unwrap();
            assert_eq!(content, b"hi\n");
        }
    }

    #[test]
    fn an_exact_target_merges_into_an_existing_directory() {
        use crate::ext4::PosixMetadata;
        use crate::ext4::test_support::fresh_builder;

        // A base image can already hold the target directory: the addition
        // merges into it, keeping its entries, rather than replacing it.
        let directory = tempfile::tempdir().unwrap();
        let source = repository_tree(directory.path());
        let mut builder = fresh_builder().unwrap();
        let meta = PosixMetadata::default();
        let work = builder.mkdir(EXT4_ROOT_INO, "work", None).unwrap();
        let data = builder.mkdir(work, "data", None).unwrap();
        builder
            .add_file(data, "NOTES.md", b"notes\n", &meta)
            .unwrap();
        let src = builder.mkdir(data, "src", None).unwrap();
        builder
            .add_file(src, "main.rs", b"fn main() {}\n", &meta)
            .unwrap();

        HostPath::at(&source, "/work/data")
            .import_into(&mut builder, None)
            .unwrap();

        assert_eq!(
            entry_names(&builder, "/work/data"),
            HashSet::from([
                ".git".to_owned(),
                "README.md".to_owned(),
                "NOTES.md".to_owned(),
                "src".to_owned()
            ])
        );
        assert_eq!(
            entry_names(&builder, "/work/data/src"),
            HashSet::from(["lib.rs".to_owned(), "main.rs".to_owned()])
        );
        assert!(builder.resolve_directory("/work/repo").unwrap().is_none());
    }

    #[test]
    fn an_exact_root_target_is_refused_before_the_image_exists() {
        let directory = tempfile::tempdir().unwrap();
        let file = directory.path().join("a.txt");
        fs::write(&file, "hi\n").unwrap();
        for source in [repository_tree(directory.path()), file] {
            let output = directory.path().join("out.img");
            let options = CreateOptions {
                host_paths: vec![HostPath::at(&source, "/")],
                size_mib: Some(16),
                ..Default::default()
            };
            let error = create(&output, &options).unwrap_err();
            assert!(matches!(error, Error::InvalidInput(_)), "{error:?}");
            assert!(
                error.to_string().contains("below the image root"),
                "{error}"
            );
            assert!(!output.exists());
        }
    }

    #[test]
    fn an_unusable_target_component_is_refused_before_the_output_is_touched() {
        let directory = tempfile::tempdir().unwrap();
        let source = repository_tree(directory.path());
        let output = directory.path().join("out.img");
        // The target string is independent of the host filesystem, so its
        // components can exceed ext4's 255-byte name limit even when no host
        // entry can.
        let long = "a".repeat(256);
        for target in [format!("/work/{long}"), format!("/{long}/data")] {
            // The old image must survive an input that cannot be imported:
            // the refusal belongs before `new_file` truncates the output.
            fs::write(&output, b"the old image").unwrap();
            let options = CreateOptions {
                host_paths: vec![HostPath::at(&source, &target)],
                size_mib: Some(16),
                ..Default::default()
            };
            let error = create(&output, &options).unwrap_err();
            assert!(matches!(error, Error::InvalidInput(_)), "{error:?}");
            assert!(error.to_string().contains("255"), "{error}");
            assert_eq!(
                fs::read(&output).unwrap(),
                b"the old image",
                "the previous image survives the refusal"
            );
        }
    }

    /// Windows name limits count UTF-16 units, ext4 counts bytes: a source
    /// directory whose basename fits on the host can still be an entry the
    /// image cannot hold. The refusal must come before the output is
    /// truncated.
    #[cfg(windows)]
    #[test]
    fn an_over_long_source_name_is_refused_before_the_output_is_touched() {
        let directory = tempfile::tempdir().unwrap();
        let source = directory.path().join("漢".repeat(100));
        fs::create_dir(&source).unwrap();
        let output = directory.path().join("out.img");
        fs::write(&output, b"the old image").unwrap();
        let options = CreateOptions {
            host_paths: vec![HostPath::new(&source, "/work")],
            size_mib: Some(16),
            ..Default::default()
        };

        let error = create(&output, &options).unwrap_err();
        assert!(matches!(error, Error::InvalidInput(_)), "{error:?}");
        assert!(error.to_string().contains("255"), "{error}");
        assert_eq!(fs::read(&output).unwrap(), b"the old image");
    }

    /// Sizing from the host trees scans them before the output is opened,
    /// so a descendant the image cannot hold is found there. The explicit
    /// size path cannot know it without walking, which is why `create`
    /// documents that case as an import failure.
    #[cfg(windows)]
    #[test]
    fn sizing_from_the_trees_checks_descendant_names_before_the_output() {
        let directory = tempfile::tempdir().unwrap();
        let source = directory.path().join("src");
        fs::create_dir(&source).unwrap();
        fs::write(source.join("漢".repeat(100)), b"x").unwrap();
        let output = directory.path().join("out.img");
        fs::write(&output, b"the old image").unwrap();
        let options = CreateOptions {
            host_paths: vec![HostPath::new(&source, "/work")],
            size_mib: None,
            ..Default::default()
        };

        let error = create(&output, &options).unwrap_err();
        assert!(error.to_string().contains("255"), "{error}");
        assert_eq!(fs::read(&output).unwrap(), b"the old image");
    }

    #[test]
    fn a_full_host_volume_is_io_not_no_space() {
        let full = std::io::Error::new(
            std::io::ErrorKind::StorageFull,
            "not enough space for a 16 MiB image at out.img: 4 MiB free",
        );
        let error = create_file_error(Path::new("out.img"), full);
        let Error::Io { source, .. } = error else {
            panic!("expected Io, got {error:?}");
        };
        assert_eq!(source.kind(), std::io::ErrorKind::StorageFull);
        assert!(source.to_string().contains("not enough space"), "{source}");
    }

    #[test]
    fn a_geometry_failure_reaches_the_api_as_no_space() {
        let geometry = std::io::Error::other(Error::NoSpace);
        assert!(matches!(
            create_file_error(Path::new("out.img"), geometry),
            Error::NoSpace
        ));
    }

    #[cfg(feature = "oci")]
    #[test]
    fn an_oci_import_that_exhausts_the_image_is_no_space() {
        assert!(matches!(
            oci_failure(anyhow::Error::new(Error::NoSpace)),
            Error::NoSpace
        ));
        // A layer-application context must not hide the typed cause.
        let contexted = anyhow::Error::new(Error::NoSpace).context("applying an OCI layer");
        assert!(matches!(oci_failure(contexted), Error::NoSpace));
        assert!(matches!(
            oci_failure(anyhow::anyhow!("the registry refused the request")),
            Error::Oci(_)
        ));
    }

    #[test]
    fn a_host_tree_larger_than_the_image_is_no_space() {
        let directory = tempfile::tempdir().unwrap();
        let source = directory.path().join("big.bin");
        std::fs::File::create(&source)
            .unwrap()
            .set_len(32 << 20)
            .unwrap();
        let output = directory.path().join("out.img");
        let options = CreateOptions {
            host_paths: vec![HostPath::new(&source, "/")],
            size_mib: Some(16),
            ..Default::default()
        };
        let error = create(&output, &options).unwrap_err();
        assert!(matches!(error, Error::NoSpace), "{error}");
    }

    #[test]
    fn a_size_below_the_minimum_is_reported_before_the_source_is_inspected() {
        let directory = tempfile::tempdir().unwrap();
        let options = CreateOptions {
            host_paths: vec![HostPath::new(directory.path().join("missing"), "/opt")],
            size_mib: Some(8),
            ..Default::default()
        };
        let output = directory.path().join("out.img");
        let error = create(&output, &options).unwrap_err().to_string();
        assert!(error.contains("at least 16 MiB"), "{error}");
        assert!(!error.contains("cannot inspect"), "{error}");
        assert!(!output.exists());
    }

    #[test]
    fn root_add_source_has_a_specific_error() {
        let error = HostPath::parse("/").unwrap_err();
        assert!(error.to_string().contains("filesystem root"));
    }

    #[test]
    fn directory_target_can_supply_another_destination_path() {
        let base = tempfile::tempdir().unwrap();
        let directory = base.path().join("b");
        fs::create_dir_all(&directory).unwrap();
        let file = base.path().join("c");
        fs::write(&file, "c\n").unwrap();
        let additions = [
            Addition::from_host_path(&HostPath::new(&directory, "/a")).unwrap(),
            Addition::from_host_path(&HostPath::new(&file, "/a/b")).unwrap(),
        ];
        let directories = destination_directories(&additions);
        assert!(directories.contains("/a/b"));
        assert!(reject_target_collisions(&additions, &directories).is_ok());
    }

    #[test]
    fn rejects_an_output_inside_an_add_source() {
        let base = tempfile::tempdir().unwrap();
        let source = base.path().join("src");
        fs::create_dir_all(source.join("nested")).unwrap();
        let additions = [Addition::from_host_path(&HostPath::new(&source, "/opt")).unwrap()];

        let nested = source.join("nested/out.img");
        let error = reject_output_inside_add_source(&nested, &additions).unwrap_err();
        assert!(
            error.to_string().contains("inside the add source"),
            "{error}"
        );

        // An existing image left by an earlier run is caught the same way.
        fs::write(&nested, "").unwrap();
        assert!(reject_output_inside_add_source(&nested, &additions).is_err());

        // Intermediate directories that do not exist yet must not bypass
        // the check: the deepest existing ancestor is still the source.
        let missing = source.join("build/images/out.img");
        assert!(
            reject_output_inside_add_source(&missing, &additions).is_err(),
            "a missing parent chain must not skip the containment check"
        );
        // A `..` below the missing directory also names a component that
        // does not exist; it must not make the location unresolvable and
        // skip the check.
        let dotted = source.join("build/../out.img");
        assert!(
            reject_output_inside_add_source(&dotted, &additions).is_err(),
            "a '..' after a missing component must not skip the containment check"
        );

        // A shared name prefix is not containment.
        let sibling = base.path().join("src2");
        fs::create_dir(&sibling).unwrap();
        assert!(reject_output_inside_add_source(&sibling.join("out.img"), &additions).is_ok());
        assert!(reject_output_inside_add_source(&base.path().join("out.img"), &additions).is_ok());
    }

    #[test]
    fn comparable_location_resolves_missing_parents() {
        let base = tempfile::tempdir().unwrap();
        let existing = fs::canonicalize(base.path()).unwrap();
        let missing = base.path().join("a/b/out.img");
        assert_eq!(
            comparable_location(&missing),
            Some(existing.join("a/b/out.img"))
        );
        // `file_name` is `None` for the parent of this path; the component
        // walk has to keep the missing names and the `..`.
        assert_eq!(
            comparable_location(&base.path().join("a/../out.img")),
            Some(existing.join("a/../out.img"))
        );
        // A relative output with no parent at all resolves against the
        // current directory.
        assert_eq!(
            comparable_location(Path::new("out.img")),
            Some(fs::canonicalize(".").unwrap().join("out.img"))
        );
    }

    #[test]
    fn rejects_an_output_that_is_the_add_source_file() {
        let base = tempfile::tempdir().unwrap();
        let source = base.path().join("disk.img");
        fs::write(&source, "old content\n").unwrap();
        let additions = [Addition::from_host_path(&HostPath::new(&source, "/")).unwrap()];
        assert!(reject_output_inside_add_source(&source, &additions).is_err());
    }

    #[test]
    fn create_refuses_an_output_inside_the_add_source_without_writing() {
        let base = tempfile::tempdir().unwrap();
        let source = base.path().join("src");
        fs::create_dir(&source).unwrap();
        fs::write(source.join("a.txt"), "hi\n").unwrap();
        let output = source.join("out.img");
        let options = CreateOptions {
            host_paths: vec![HostPath::new(&source, "/opt")],
            size_mib: Some(64),
            ..Default::default()
        };
        let error = create(&output, &options).unwrap_err();
        assert!(matches!(error, Error::InvalidInput(_)), "{error:?}");
        assert!(!output.exists(), "a rejected create writes no image");
        assert_eq!(fs::read_to_string(source.join("a.txt")).unwrap(), "hi\n");
    }

    #[cfg(feature = "oci")]
    #[test]
    fn routes_explicit_transports() {
        assert_eq!(
            BaseImage::parse("docker://example/image").unwrap(),
            BaseImage::Registry("example/image".to_owned())
        );
        assert_eq!(
            BaseImage::parse("docker-daemon:alpine:latest").unwrap(),
            BaseImage::Docker("alpine:latest".to_owned())
        );
        assert_eq!(
            BaseImage::parse("containers-storage:alpine").unwrap(),
            BaseImage::Podman("alpine".to_owned())
        );
        assert_eq!(
            BaseImage::parse("alpine:latest").unwrap(),
            BaseImage::Auto("alpine:latest".to_owned())
        );
        assert!(BaseImage::parse("oci:/tmp/layout").is_err());
        // No transport may carry an empty name, and a registry reference
        // must not repeat its prefix: `RemoteImage::resolve` takes the
        // bare reference, so the second one would become part of it.
        for empty in [
            "",
            "docker://",
            "docker-daemon:",
            "containers-storage:",
            "docker://docker://example/image",
        ] {
            assert!(BaseImage::parse(empty).is_err(), "{empty:?}");
        }
    }

    #[cfg(feature = "oci")]
    #[test]
    fn remote_resolution_requires_a_bare_reference() {
        // The enum stores a bare reference; a directly built
        // `BaseImage::Registry` carrying the prefix must fail at the
        // reference parser instead of resolving something else.
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let result = runtime.block_on(RemoteImage::resolve("docker://example/image"));
        assert!(result.is_err());
    }

    #[cfg(feature = "oci")]
    #[test]
    fn local_size_adds_twenty_percent_and_a_512_mib_buffer() {
        assert_eq!(local_image_size_mib(100 * 1024 * 1024).unwrap(), 632);
    }

    #[test]
    fn sizing_combines_from_image_and_host_additions_without_explicit_size() {
        assert_eq!(output_image_size_mib(128, Some(640), true).unwrap(), 768);
    }

    #[test]
    fn sizing_uses_only_the_from_image_when_there_are_no_host_additions() {
        assert_eq!(output_image_size_mib(128, Some(640), false).unwrap(), 640);
    }

    #[test]
    fn sizing_uses_the_host_tree_estimate_without_a_from_image() {
        assert_eq!(output_image_size_mib(128, None, true).unwrap(), 128);
    }
}
