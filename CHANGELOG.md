# Changelog

All notable changes to ext4kit are recorded here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and the project
uses [Semantic Versioning](https://semver.org/). The release workflow
publishes the section for each version as its GitHub release notes, so a
release tag fails without one.

## [Unreleased]

## [0.1.0] - 2026-12-23

The first release: the `ext4kit` library and the `ext4kit` command-line tool
(crate `ext4kit-cli`), on Windows, Linux and macOS (Apple Silicon).

### Added

- `ext4kit create` writes ext4 images from scratch without Linux, `mke2fs`
  or a loop mount: 4 KiB blocks, 256-byte inodes, extents, sparse
  superblocks, hashed directory indexes and a jbd2 journal, checked with
  `e2fsck` in CI.
- Content from host directories (`--add`) and from OCI images in a registry
  or a local Podman/Docker engine (`--from`, linux/amd64), with layer
  whiteouts, hard links, xattrs and POSIX ACLs.
- Automatic image sizing, or a fixed `--size` for a single streaming pass.
- `ext4kit edit` changes an existing image in place with coreutils-style
  actions: `rm`, `mkdir`, `chmod`, `chown`, `add`, `write`, `cat`, `test`
  and `ln`.
- Tracked folders: `create --track` records a git baseline per repository,
  and `ext4kit snapshot` turns the image's state into commits that can be
  reviewed with `git diff` and applied with `git cherry-pick`.
- `ext4kit --version` prints the release the binary was built from.
- The library's `api` module, which wrappers embed to create and snapshot
  images in-process. The `oci` and `tracked` features can be turned off.

[Unreleased]: https://github.com/redhat-developer/ext4kit/compare/v0.1.0...HEAD
[0.1.0]: https://github.com/redhat-developer/ext4kit/releases/tag/v0.1.0
