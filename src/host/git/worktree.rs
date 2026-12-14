//! The git plumbing behind a working-tree capture: a throwaway index, the
//! `add -A` / `write-tree` / `commit-tree` sequence, and the diffs that
//! turn the result into a report.
//!
//! Every command here that writes an index is given an explicit
//! `GIT_INDEX_FILE` **after** [`super::git_command`] scrubbed the inherited
//! environment, so the caller's own index is never touched and never takes
//! `index.lock`. The identity of a captured commit is pinned to the same
//! `ext4kit <ext4kit@localhost>` author and committer that fast-import
//! writes for a base or a snapshot.

use super::{Repo, git_command, run};
use anyhow::{Result, anyhow, bail};
use std::{
    path::{Path, PathBuf},
    process::Stdio,
};

/// One `git status --porcelain -z` record.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StatusEntry {
    /// The index-versus-`HEAD` status byte (`' '`, `A`, `M`, `D`, `R`,
    /// `C`, or `?` for an untracked path).
    pub index: u8,
    /// The working-tree-versus-index status byte.
    pub worktree: u8,
    /// The raw, `/`-separated repository path.
    pub path: Vec<u8>,
}

/// One `git ls-files -s` record: an index entry.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IndexEntry {
    /// The entry's mode, e.g. `100644` or `160000`.
    pub mode: String,
    /// The blob or gitlink object name.
    pub sha: String,
    /// The raw, `/`-separated repository path.
    pub path: Vec<u8>,
}

/// One `git diff-tree --raw` record.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RawChange {
    /// The status (`A`, `M`, `D`, `T`, ...); renames are disabled, so a
    /// rename is always an `A` plus a `D`.
    pub status: char,
    /// The new object name, all zeros for a deletion.
    pub new_sha: String,
    /// The raw, `/`-separated repository path.
    pub path: Vec<u8>,
}

impl Repo {
    /// The repository's real index path, as `git rev-parse --git-path
    /// index` resolves it. This covers linked worktrees, whose index lives
    /// outside the main `.git` directory.
    pub fn index_path(&self) -> Result<PathBuf> {
        let output = run(&self.root, &["rev-parse", "--git-path", "index"])?;
        expect_success(&output, "git rev-parse --git-path index", &self.root)?;
        let path =
            PathBuf::from(String::from_utf8_lossy(&output.stdout).trim_end_matches(['\r', '\n']));
        // A non-worktree repository prints `.git/index`, relative to the
        // `-C` root; a linked worktree prints an absolute path.
        Ok(if path.is_absolute() {
            path
        } else {
            self.root.join(path)
        })
    }

    /// The work-tree root git resolves from this directory, or `None` when
    /// it is not inside a work tree. A directory whose `.git` was removed
    /// (and that is not itself inside another repository) answers `None`.
    pub fn toplevel(&self) -> Result<Option<PathBuf>> {
        let output = run(&self.root, &["rev-parse", "--show-toplevel"])?;
        if !output.status.success() {
            return Ok(None);
        }
        Ok(Some(PathBuf::from(
            String::from_utf8_lossy(&output.stdout).trim_end_matches(['\r', '\n']),
        )))
    }

    /// `git status --porcelain -z -uall --no-renames`, read against
    /// `index`, the working tree's pending changes without writing
    /// anything. Untracked directories are expanded to their files so the
    /// caller can size each one.
    pub fn status_entries(&self, index: &Path) -> Result<Vec<StatusEntry>> {
        let output = git_command(
            &self.root,
            &["status", "--porcelain", "-z", "-uall", "--no-renames"],
        )
        .env("GIT_INDEX_FILE", index)
        .output()
        .map_err(|error| anyhow!("cannot run git status: {error}"))?;
        let output = expect_success(&output, "git status", &self.root)?;
        let mut entries = Vec::new();
        for record in output.stdout.split(|&byte| byte == 0) {
            // `XY <path>`; -z terminates every record with a NUL, and
            // `--no-renames` guarantees no extra original-path record.
            if record.len() < 4 {
                continue;
            }
            entries.push(StatusEntry {
                index: record[0],
                worktree: record[1],
                path: record[3..].to_vec(),
            });
        }
        Ok(entries)
    }

    /// `git ls-files -s -z`, read against `index`.
    pub fn index_entries(&self, index: &Path) -> Result<Vec<IndexEntry>> {
        let output = git_command(&self.root, &["ls-files", "-s", "-z"])
            .env("GIT_INDEX_FILE", index)
            .output()
            .map_err(|error| anyhow!("cannot run git ls-files: {error}"))?;
        let output = expect_success(&output, "git ls-files", &self.root)?;
        let mut entries = Vec::new();
        for record in output.stdout.split(|&byte| byte == 0) {
            if record.is_empty() {
                continue;
            }
            // `<mode> <sha> <stage>\t<path>`
            let Some(tab) = record.iter().position(|&byte| byte == b'\t') else {
                continue;
            };
            let header = String::from_utf8_lossy(&record[..tab]);
            let mut fields = header.split_whitespace();
            let (Some(mode), Some(sha)) = (fields.next(), fields.next()) else {
                continue;
            };
            entries.push(IndexEntry {
                mode: mode.to_owned(),
                sha: sha.to_owned(),
                path: record[tab + 1..].to_vec(),
            });
        }
        Ok(entries)
    }

    /// Adds or replaces index entries through
    /// `git update-index -z --index-info`, so raw paths that are not valid
    /// UTF-8 survive byte for byte.
    pub fn update_index_entries(&self, index: &Path, entries: &[IndexEntry]) -> Result<()> {
        if entries.is_empty() {
            return Ok(());
        }
        let mut records = Vec::new();
        for entry in entries {
            records.extend_from_slice(format!("{} {}\t", entry.mode, entry.sha).as_bytes());
            records.extend_from_slice(&entry.path);
            records.push(0);
        }
        self.run_index_stdin(
            &["update-index", "-z", "--index-info"],
            index,
            &records,
            "git update-index",
        )
    }

    /// Removes index entries through `git update-index -z --force-remove
    /// --stdin`, by raw path.
    pub fn remove_index_entries(&self, index: &Path, paths: &[Vec<u8>]) -> Result<()> {
        if paths.is_empty() {
            return Ok(());
        }
        let mut records = Vec::new();
        for path in paths {
            records.extend_from_slice(path);
            records.push(0);
        }
        self.run_index_stdin(
            &["update-index", "-z", "--force-remove", "--stdin"],
            index,
            &records,
            "git update-index --force-remove",
        )
    }

    fn run_index_stdin(&self, args: &[&str], index: &Path, stdin: &[u8], what: &str) -> Result<()> {
        let mut child = git_command(&self.root, args)
            .env("GIT_INDEX_FILE", index)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|error| anyhow!("cannot run {what}: {error}"))?;
        {
            use std::io::Write;
            let mut input = child.stdin.take().expect("stdin was piped");
            input.write_all(stdin)?;
            input.flush()?;
        }
        let output = child.wait_with_output()?;
        expect_success(&output, what, &self.root)?;
        Ok(())
    }

    /// `git add -A` against `index`: staged changes, unstaged changes,
    /// deletions and untracked non-ignored files, with the host's clean
    /// filters and eol conversion applied. `excludes` are raw repository
    /// paths git must not touch, so an oversized blob never reaches the
    /// object store.
    pub fn add_all(&self, index: &Path, excludes: &[Vec<u8>]) -> Result<()> {
        if excludes.is_empty() {
            let output = git_command(&self.root, &["add", "-A"])
                .env("GIT_INDEX_FILE", index)
                .output()
                .map_err(|error| anyhow!("cannot run git add: {error}"))?;
            expect_success(&output, "git add -A", &self.root)?;
            return Ok(());
        }
        // The exclusions travel through stdin: a large tree can exceed the
        // Windows command-line limit, and a raw path need not be UTF-8.
        let mut pathspecs = Vec::new();
        pathspecs.extend_from_slice(b".\0");
        for path in excludes {
            pathspecs.extend_from_slice(b":(exclude,literal)");
            pathspecs.extend_from_slice(path);
            pathspecs.push(0);
        }
        self.run_index_stdin(
            &["add", "-A", "--pathspec-from-file=-", "--pathspec-file-nul"],
            index,
            &pathspecs,
            "git add -A",
        )
    }

    /// `git write-tree` against `index`.
    pub fn write_tree(&self, index: &Path) -> Result<String> {
        let output = git_command(&self.root, &["write-tree"])
            .env("GIT_INDEX_FILE", index)
            .output()
            .map_err(|error| anyhow!("cannot run git write-tree: {error}"))?;
        let output = expect_success(&output, "git write-tree", &self.root)?;
        Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
    }

    /// `git commit-tree` with the same identity fast-import writes for a
    /// base or a snapshot: `ext4kit <ext4kit@localhost> <unix_time>
    /// +0000`. The environment pins it, so a host with no `user.email`
    /// still captures.
    pub fn commit_tree(
        &self,
        tree: &str,
        parent: Option<&str>,
        message: &str,
        unix_time: u64,
    ) -> Result<String> {
        let mut args = vec!["commit-tree".to_owned(), tree.to_owned()];
        if let Some(parent) = parent {
            args.push("-p".to_owned());
            args.push(parent.to_owned());
        }
        args.push("-m".to_owned());
        args.push(message.to_owned());
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        let date = format!("{unix_time} +0000");
        let output = git_command(&self.root, &args)
            .env("GIT_AUTHOR_NAME", "ext4kit")
            .env("GIT_AUTHOR_EMAIL", "ext4kit@localhost")
            .env("GIT_AUTHOR_DATE", &date)
            .env("GIT_COMMITTER_NAME", "ext4kit")
            .env("GIT_COMMITTER_EMAIL", "ext4kit@localhost")
            .env("GIT_COMMITTER_DATE", &date)
            .output()
            .map_err(|error| anyhow!("cannot run git commit-tree: {error}"))?;
        let output = expect_success(&output, "git commit-tree", &self.root)?;
        Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
    }

    /// The parent commits of `commit`, in order.
    pub fn parents(&self, commit: &str) -> Result<Vec<String>> {
        let output = run(&self.root, &["rev-list", "--parents", "-n", "1", commit])?;
        let output = expect_success(&output, "git rev-list --parents", &self.root)?;
        let text = String::from_utf8_lossy(&output.stdout);
        let mut fields = text.split_whitespace();
        // The first field is the commit itself.
        fields.next();
        Ok(fields.map(str::to_owned).collect())
    }

    /// The changes that turn `from` into `to`, one record each, as raw
    /// paths. `None` compares `to` against the empty tree (`--root`), for
    /// an unborn `HEAD`.
    pub fn raw_changes(&self, from: Option<&str>, to: &str) -> Result<Vec<RawChange>> {
        let mut args = vec![
            "diff-tree".to_owned(),
            "-r".to_owned(),
            "--no-commit-id".to_owned(),
            "--no-renames".to_owned(),
            "--raw".to_owned(),
            "-z".to_owned(),
        ];
        match from {
            Some(from) => {
                args.push(from.to_owned());
            }
            None => {
                args.push("--root".to_owned());
            }
        }
        args.push(to.to_owned());
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        let output = run(&self.root, &args)?;
        let output = expect_success(&output, "git diff-tree", &self.root)?;
        let mut changes = Vec::new();
        let mut fields = output.stdout.split(|&byte| byte == 0);
        while let Some(header) = fields.next() {
            if header.is_empty() {
                continue;
            }
            let Some(path) = fields.next() else {
                break;
            };
            // `:<oldmode> <newmode> <oldsha> <newsha> <status>`
            let header = String::from_utf8_lossy(header);
            let mut parts = header.trim_start_matches(':').split_whitespace();
            let _old_mode = parts.next();
            let _new_mode = parts.next();
            let _old_sha = parts.next();
            let new_sha = parts.next().unwrap_or_default().to_owned();
            let status = parts
                .next()
                .and_then(|status| status.chars().next())
                .unwrap_or('M');
            changes.push(RawChange {
                status,
                new_sha,
                path: path.to_vec(),
            });
        }
        Ok(changes)
    }
}

/// The working-tree path for a raw, `/`-separated git path.
pub fn worktree_path(root: &Path, raw: &[u8]) -> PathBuf {
    #[cfg(unix)]
    {
        use std::{ffi::OsStr, os::unix::ffi::OsStrExt};
        root.join(OsStr::from_bytes(raw))
    }
    #[cfg(not(unix))]
    {
        root.join(String::from_utf8_lossy(raw).as_ref())
    }
}

fn expect_success<'a>(
    output: &'a std::process::Output,
    what: &str,
    repo: &Path,
) -> Result<&'a std::process::Output> {
    if !output.status.success() {
        bail!(
            "{what} in {}: {}",
            repo.display(),
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(output)
}
