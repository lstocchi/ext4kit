# ext4kit

`ext4kit` is a Rust toolkit for creating real ext4 filesystem images without requiring Linux or `mke2fs` at image-creation time.

It is intended to make application files available to Linux VMs through ext4 disk images rather than shared folders.

New to ext4kit? Try the hands-on guide, with labs for Windows, Linux and macOS:
<https://redhat-developer.github.io/ext4kit/> (source: [docs/mastering-ext4kit.md](docs/mastering-ext4kit.md)).

The `ext4kit` crate is a library first — the binary is a thin CLI over its
`api` module, which wrappers embed to create and snapshot images
in-process. See [Using ext4kit as a library](docs/library.md).

## Status

The formatter supports files, directories, symlinks, special nodes, extents, POSIX metadata, xattrs, POSIX ACLs, host-directory traversal, streaming OCI image import, and tracked folders: a git baseline per repository plus snapshots of the image's state that can be reviewed with `git diff` and applied with `git cherry-pick`.

## Installation

Download the archive for your platform from the
[GitHub releases](https://github.com/redhat-developer/ext4kit/releases) and
put `ext4kit` (`ext4kit.exe` on Windows) on your `PATH`. Builds are published
for Windows x86_64, Linux x86_64 and aarch64 (glibc 2.35 or newer, with
OpenSSL 3), and macOS on Apple Silicon. Each release has a `SHA256SUMS` file
for checking the downloads. The binaries are not code-signed yet, so Windows
SmartScreen and macOS Gatekeeper warn on first run. On macOS, run
`xattr -d com.apple.quarantine ext4kit` to clear the warning.

Or build it from crates.io with the Rust toolchain:

```sh
cargo install ext4kit-cli    # installs the `ext4kit` binary
```

To embed the library instead, add the `ext4kit` crate; see
[Using ext4kit as a library](docs/library.md).

## Quick start

The examples below run from a checkout with `cargo run -p ext4kit-cli --`;
with an installed binary, use `ext4kit` in its place.

```powershell
cargo run -p ext4kit-cli -- create --add C:\path\to\source:/etc output.img
```

By default, ext4kit scans the additions first and calculates an image size. To
choose the image size yourself and import in a single streaming traversal, pass
the size in MiB:

```powershell
cargo run -p ext4kit-cli -- create --size 3200 --add C:\path\to\source:/etc output.img
```

Both commands create `/etc/source` and import the contents of
`C:\path\to\source` there. Add `:/destination` to place a source directory below
an absolute path in the image. Omit it to create `/source` in the filesystem
root. Without `--size`, the image size is calculated automatically
from the source tree, including ext4 metadata and free space. Directory
discovery is streamed and file payloads are copied directly
into an ext4 file-backed image.

`--add` imports a directory as it is found on the host, and the output image
is created before the import walks the source, so an output path inside an
`--add` source is refused: the import would otherwise copy the sparse image
into itself.

Repeat `--add` to compose an image from several sources:

```powershell
cargo run -p ext4kit-cli -- create --add C:\work\hosts:/etc --add C:\work\app:/opt output.img
```

Use an image as the base filesystem with `--from`. An unqualified reference is
first looked up in a local Podman or Docker engine, then falls back to its OCI
registry when absent (only linux/amd64 images and anonymous registry access are
supported). Prefix a remote reference with `docker://` to skip the local
lookup. Layers are downloaded, digest-verified and extracted without touching
the host filesystem; later `--add` arguments can replace or augment paths from
the base image, merging into existing directories. The filesystem is sized
automatically from the image manifest (or the local engine's uncompressed image
size); an explicit `--size` overrides that estimate:

```powershell
cargo run -p ext4kit-cli -- create --from docker.io/library/alpine:latest `
  --add C:\work\app:/opt output.img
```

To require a local Docker or Podman image, use the `docker-daemon:` or
`containers-storage:` transport respectively. Local resolution honours
`DOCKER_HOST` / `CONTAINER_HOST` and otherwise tries the default Unix sockets
(on macOS also the Podman machine sockets under `$TMPDIR`, the default
connection's machine first) or Windows named pipes:

```powershell
cargo run -p ext4kit-cli -- create --from docker-daemon:alpine:latest output.img
```

Files added from Windows have no POSIX owner and are created as `root:root`
(on Unix hosts the host UID/GID is kept). Use `--chown` to give everything
imported with `--add` to the guest user, like a Dockerfile `COPY --chown`, so
it can be edited and built without `sudo chown` inside the VM. Destination
directories that ext4kit creates for an addition get the same owner, while
directories that already exist, from `--from` or an earlier `--add`, keep
theirs. `--from` image entries are never re-owned, since a base system relies
on its own ownership (`/etc/shadow`, setuid binaries, service accounts).

`--root-owner` sets the owner of the filesystem root directory, like
`mke2fs -E root_owner`, so the user can also write at the top of the mounted
disk. It works with or without `--add` and `--from`:

```powershell
cargo run -p ext4kit-cli -- create --chown 1000:1000 --root-owner 1000:1000 `
  --add C:\work\app:/home/test output.img
```

Here `/home`, `/home/test` and everything under `/home/test/app` belong to
`1000:1000`. With `--from`, an existing `/home` would stay `root:root`. Both
flags take numeric IDs only, because the user that matters is the one in the
VM the disk is attached to, not one in an image's `/etc/passwd`. A missing GID
defaults to the UID.

### Tracked folders

Tracking is opt-in: pass `--track` and, when every `--add` source lies inside
a git repository and no two additions overlap, `create` records the mapping
beside the image (in `<image>.ext4kit-tracked`) and writes a **baseline
commit** `refs/ext4kit/<label>/base` into each repository, holding exactly
what was imported, normalized and ignore-filtered like every later snapshot
will be. A plain `create` only writes the image. A mapping root that cannot
be read (replaced by a symlink, or unlistable) is skipped rather than
deleted, so a read failure never drops the repository's content from the
baseline; HEAD paths whose names cannot exist on the host are kept from HEAD
instead of being deleted. A single file larger than 100 MiB stays out of the
baseline (HEAD's version is kept where present) and is reported as a note, so
a sparse or crafted image cannot turn the baseline into an unbounded copy.
The label defaults to the image file stem; pass `--label` when several images
share a basename, and `--verbose` to print how long the baseline took to
write.

```powershell
cargo run -p ext4kit-cli -- create --track --add C:\work\repo:/opt output.img
# tracking baseline: refs/ext4kit/output/base -> <sha> in C:/work/repo
# ... the agent works inside the VM ...
cargo run -p ext4kit-cli -- snapshot output.img
```

`ext4kit snapshot` appends the image's current state to the label's chain on
`refs/ext4kit/<label>/head`, so the agent's work can be reviewed with
`git diff refs/ext4kit/<label>/base refs/ext4kit/<label>/head` and applied
with `git cherry-pick` or a piped `git apply -3`. Freeze the guest
filesystem for the duration of the run: the snapshot refuses a live image,
a non-empty journal, or a path that changed while it was read. `--dry-run`
prints the planned changes and writes nothing, and a JSON report beside the
image records what each repository did.

`--include-ignored` puts gitignored paths into the baseline and every
snapshot of the label. Re-creating over a tracked image takes a final
snapshot of it first and moves the old refs to
`refs/ext4kit/<label>/previous/<timestamp>/`; when that snapshot cannot
publish, the re-create refuses unless `--discard-unsnapshotted` discards
the work (`--replace-mounted` covers a crash with an empty journal). Only
the paths recorded in the sidecar are captured, and a re-create destroys
the rest of the old image. See
[Tracked folders and snapshots](docs/tracked-folders.md) for the full
rules, the publication gates and recovery.

The refs live under a *namespace*, `refs/ext4kit` by default. A wrapper
embedding the library can choose its own with
[`TrackingOptions::ref_namespace`](crates/ext4kit/src/api/create.rs), and
the choice is recorded in the sidecar, so every later snapshot, rebase and
`tracking_info` follows it. The CLI always uses the default. A chosen
namespace must be `refs/` plus ref-safe components — it is lower-cased —
and must not equal or nest under git's own ref families or `refs/ext4kit`;
anything else is refused before the image is written.

### Editing an image

`ext4kit edit` changes an image that `create` wrote, one coreutils-style
action per call, so fix-ups that would otherwise need a Linux VM run as a
plain script:

```powershell
cargo run -p ext4kit-cli -- edit output.img rm -f /opt/app/.initialized
cargo run -p ext4kit-cli -- edit output.img mkdir -p /sandbox
cargo run -p ext4kit-cli -- edit output.img chown -R 1000:1000 /sandbox
cargo run -p ext4kit-cli -- edit output.img cat /etc/passwd > passwd
cargo run -p ext4kit-cli -- edit output.img write passwd /etc/passwd
cargo run -p ext4kit-cli -- edit output.img test -x /bin/sh
```

The actions are `rm`, `mkdir`, `chmod`, `chown`, `add`, `write`, `cat`,
`test` and `ln`. They work on entries from `--from` as well as `--add`, and
only on images that ext4kit created. See [Editing images](docs/editing.md)
for their exact behaviour, failure handling and an OpenShell rootfs recipe.

In library code, initialize the root directory and then call
`builder.import_host_root(source)`, or use `import_host_directory(parent, source)`
to create an appropriately named child directory beneath an existing ext4
directory. Both methods return the imported directory inode. Regular files,
directories, and symbolic links are imported without following links.
Call `builder.set_host_owner(Some((uid, gid)))` before importing to get the
`--chown` behaviour (use `ensure_host_destination(path)` to create destination
directories with that owner), and `set_inode_owner(EXT4_ROOT_INO, uid, gid)`
for `--root-owner`.

Use `Ext4ImageBuilder::new_file(size_mib, output)` for file-backed construction.
`Ext4ImageBuilder::new(size_mib)` remains available when an in-memory image is
useful, such as small tests. The output file is created sparse (automatically on
Unix via `set_len`, and explicitly via `FSCTL_SET_SPARSE` on Windows), so it only
occupies the disk blocks that actually hold data and avoids zero-filling the
entire image.


`debugfs` should list `hello.txt` and display its `user.creator` xattr. Images
containing symlinks should show them with type `120777` in `debugfs -R 'ls -l
…'` output. Special files should appear as their corresponding Linux types,
such as `20660` for a character device and `10644` for a FIFO. For fragmented
files, run `debugfs -R 'stat /path/to/file' output.img` to inspect the extent
tree. Run `debugfs -R 'stat /path/to/directory' output.img` to confirm a grown
directory's size, block count, and directory extents.

## Testing

```sh
cargo test                                       # unit tests plus end-to-end image tests
cargo test -p ext4kit-cli --test oci -- --ignored  # --from tests (Docker Hub and a Docker engine)
```

The end-to-end tests in `crates/ext4kit-cli/tests/` run the CLI and check
every image with `e2fsck` and `debugfs`. They find e2fsprogs on Linux and
macOS (Homebrew's, with its `sbin` on `PATH`), or through WSL on Windows, and
skip those checks with a note when it is missing. CI
(`.github/workflows/ci.yml`) runs the tests on Linux, Windows and macOS, and
runs the `--from` tests on Linux.

## Documentation

- [Using ext4kit as a library](docs/library.md)
- [Architecture](docs/architecture.md)
- [Supported features](docs/supported-features.md)
- [Editing images](docs/editing.md)
- [Tracked folders and snapshots](docs/tracked-folders.md)
- [Roadmap and intended workflows](docs/roadmap.md)
- [Changelog](CHANGELOG.md)

## License

ext4kit is licensed under the [Apache License, Version 2.0](LICENSE).
