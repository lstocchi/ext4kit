# Tracked folders and snapshots

`ext4kit create --track` ties the directories imported with `--add` to the
git repositories they came from. A **baseline commit** records exactly what
was imported, and `ext4kit snapshot` appends the image's current state as a
new commit on the label's chain. The agent's work inside the VM can then be
reviewed and applied with ordinary git commands, without mounting the image.

Tracking is local to the clone: every ref lives under
`refs/ext4kit/<label>/`, so git neither fetches nor pushes it. A wrapper
embedding the library can choose another namespace at create time
(`TrackingOptions::ref_namespace`, recorded in the sidecar); the CLI
always uses the default. A chosen namespace is
`refs/` plus one or more ref-safe components, lower-cased, and must not
equal or nest under `refs/heads`, `refs/tags`, `refs/remotes`,
`refs/notes`, `refs/stash` or `refs/ext4kit` (`refs/heads-x` is fine);
anything else is refused before the image is written. The sidecar must
record the namespace, and a snapshot refuses one that lacks it. ext4kit
writes no git object itself; it drives `git` (`fast-import`,
`hash-object`, `cat-file`, `update-ref`, ...) and inherits the repository's
object format and configuration.

## The loop

```powershell
# Once, on the host: import the application and record its baseline.
ext4kit create --track --add C:\work\repo:/opt out.img

# The agent works inside the VM; the host checkout does not change.

# Freeze the guest filesystem, snapshot, unfreeze.
#   in the guest:  sudo fsfreeze --freeze /mnt
ext4kit snapshot out.img
#   in the guest:  sudo fsfreeze --unfreeze /mnt
```

A snapshot prints what each repository did and the commands that review and
apply it:

```text
published 3f1c9a2... in C:/work/repo
  added src/app.rs
  modified Cargo.toml
  git -C "C:/work/repo" show --stat 3f1c9a2...
  git -C "C:/work/repo" diff refs/ext4kit/out/base refs/ext4kit/out/head
  git -C "C:/work/repo" cherry-pick 3f1c9a2...
  git -C "C:/work/repo" diff --binary 3f1c9a2...~1 3f1c9a2... | git -C "C:/work/repo" apply -3
Cleanup: the per-run scratch refs under refs/ext4kit/out/pending/ are already removed; refs/ext4kit/ is local to this clone, so git neither fetches nor pushes it.
```

- `git show` and `git diff ... base head` review the work. `head` is the
  whole chain, so `base..head` is the cumulative diff; each snapshot commit
  diffs against the previous `head`.
- `git cherry-pick <sha>` records one snapshot as a normal commit on the
  checkout's `HEAD`. It applies cleanly when `HEAD` still matches the
  baseline; commit or stash local changes first, because cherry-pick
  refuses to overwrite them.
- The piped `diff --binary ... | git apply -3` applies the same change to
  the working tree without committing. It is the route for a repository
  that had no commit at create. For files that were untracked at create
  and are still uncommitted, a repository create recorded as dirty adds a
  plain `git apply` (no `-3`) command to the footer. The diff is
  restricted to the mapped subtrees (a repository-root mapping leaves it
  unrestricted), so applying a snapshot never rewrites paths outside what
  `--add` imported.
- `git archive <sha> | tar -x -C <dir>` extracts a snapshot's tree as
  files, for inspection without touching the checkout.

Only the paths recorded in the sidecar (`<image>.ext4kit-tracked`) are
tracked. Changes elsewhere in the image belong to no repository and are
never captured; a re-create destroys them with the old image.

## The freeze window

The image is read while the VM may be running, so the guest filesystem must
be frozen for the whole run:

```sh
sudo fsfreeze --freeze /mnt
# run ext4kit snapshot on the host
sudo fsfreeze --unfreeze /mnt
```

`fsfreeze` flushes the journal and clears `needs_recovery`; until it
returns, the kernel may still be writing. Unfreeze **always**, including
when the snapshot failed: a forgotten unfreeze leaves the guest with every
writer blocked. A wrapper should hold the freeze around the snapshot call
and release it in cleanup code.

If the guest is not frozen, the run refuses rather than publishing a torn
read. A journal-less image (smaller than 8 MiB) has no journal to prove
ordering, so the walk re-reads every inode it visited and refuses when
`ctime`, `mtime`, `size` or the link count moved.

## When a snapshot may publish

The image-state checks run before the walk. Immediately before the
compare-and-swap that moves `head`, the state is re-read, the wrapper's
callback runs, and the journal-less stability pass runs:

| Image state | Gate | Result |
|---|---|---|
| journaled, `needs_recovery` clear, journal empty | none | publish |
| journaled, `needs_recovery` set (running, or the freeze was lost) | `FreezeLost` | refuse; `--allow-unstable` publishes and records the gate |
| journal holds unreplayed transactions | `JournalNotEmpty` | refuse; `--allow-unstable` publishes and records the gate |
| journal-less, a walked inode changed while it was read | `Unstable` | refuse; `--allow-unstable` publishes and records the gate, with the changed paths |
| the wrapper's `before_publish` hook returned false | `BeforePublish` | refuse; `--allow-unstable` publishes and records the gate |
| `EXT2_ERROR_FS` set (the kernel found an error) | warning only | publish, with the e2fsck remedy in the notes and JSON report |
| free counters disagree with the bitmaps | none | publish; e2fsck fixes the counters, the snapshot reads inodes only |
| `head` moved, or `base` moved (a rebase), between the build and the publish transaction | `Concurrent` | nothing published; the run exits non-zero |

`BeforePublish` is not a CLI flag: it is the library's
`SnapshotOptions::before_publish` callback, which a wrapper uses to
re-check its own freeze lease at the last moment.

`create` treats a non-empty journal as unconditionally unpublishable and
refuses to re-create until the guest has booted once or the user discards
the work; `--replace-mounted` covers a crash with an empty journal only.
The snapshot verb's `--allow-unstable` is the "evaluate, record, proceed"
override; what fired is printed and recorded in the report, and an up-front
gate is also appended to the commit message.

Publication is per repository: a repository that fails does not undo one
that already published. The run reports every outcome, writes the JSON
report, and exits non-zero if any repository failed or lost the race.
`--dry-run` builds the same plan, prints it, and writes no ref, object or
report.

## What a snapshot contains

A snapshot commit holds the tracked trees as the image currently shows
them:

- Files, directories, symlinks, and gitlinks at their mapped repository
  paths. Paths outside the mappings are carried forward from the previous
  commit unchanged, so a snapshot never deletes what it did not examine.
- Content converted with git's clean-conversion rules for the reference
  tree at create time: eol attributes, `core.autocrlf`, and
  `filter=`/`ident` routes through `git hash-object`. Ignore rules follow
  the repository's own policy; `--include-ignored` at create turns them off
  for this label.
- Nested repositories and submodule pointers are boundaries, as in git: a
  nested clone's files never enter the outer commit, and a gitlink is
  re-emitted unchanged.
- A file over the per-blob limit (100 MiB by default, `--max-blob-size`)
  is reported and carried forward from the previous commit where it had a
  version, so it is never deleted from the tree; a path with no previous
  version stays out. The total a run streams defaults to the image size
  (`--max-total-size`).
- Git cannot represent devices, FIFOs or sockets, or metadata such as
  xattrs, uid/gid, ACLs and timestamps. Such entries are reported, never
  silently renamed, and git stores only the mode, content and symlink
  target it can.

Commit messages name the run: `base of <label> (<targets>)` for the
baseline and `snapshot <n> of <image> (<targets>)` for each snapshot.
Commits are authored as `ext4kit <ext4kit@localhost>` with the run's Unix
time.

### Refs

| Ref | Holds |
|---|---|
| `refs/ext4kit/<label>/base` | the baseline tree, parented on `HEAD` at create (no parent when the repository was unborn) |
| `refs/ext4kit/<label>/head` | the newest published snapshot |
| `refs/ext4kit/<label>/pending/<pid>-<hex>` | a run's scratch ref, removed on every path and swept by the next run |
| `refs/ext4kit/<label>/previous/<unix-ts>/{base,head}` | the old chain after a re-create |

## The JSON report

Every real run writes `<image>.ext4kit-snapshot.json` beside the image: the
per-repository outcome (`published` with its commit, `no_changes`,
`concurrent` or `failed` with the reason), the base and head refs, notes,
fired gates with stable slugs, changed paths, change counts, phase timings
and structured detail for every note category. It is written after the run,
so a write failure is a warning, never a failed snapshot; a dry run writes
none. See the field names in `src/tracked/snapshot/report.rs`.

## Re-creating over a tracked image

`ext4kit create` over an existing tracked image takes a **final snapshot**
of it before truncating it, so the agent's last work is appended to the
chain instead of being refused. The old refs then move to
`refs/ext4kit/<label>/previous/<unix-ts>/{base,head}` and the sidecar is
removed. The re-create refuses when that snapshot cannot publish — the
image is still mounted, its journal is not empty, a path changed while it
was read, or a repository is unavailable — unless
`--discard-unsnapshotted` discards the work. `--replace-mounted` covers a
crash that left the journal empty; a crash whose transactions were never
replayed still needs a boot or `--discard-unsnapshotted`. Neither flag
skips a final snapshot that can publish; they only override a refusal.

The old image bytes are destroyed at that point. Everything under the
tracked paths survives in the refs, including the final snapshot's commit;
changes to unmapped paths do not. The move prints every ref with its SHA:

```text
previous snapshots of out kept at refs/ext4kit/out/previous/1735689600/head (3f1c9a2...)
```

Inspect or reuse it with ordinary git:

```sh
git -C C:/work/repo show refs/ext4kit/out/previous/1735689600/head:src/app.rs
git -C C:/work/repo archive refs/ext4kit/out/previous/1735689600/head | tar -x -C recovered/
git -C C:/work/repo cherry-pick 3f1c9a2...
```

The label now belongs to the new image, so `refs/ext4kit/out/base` is the
new baseline. Do not move only `head` back: that would pair the old chain
with the new baseline. To deliberately restore the old chain under the
label, move **both** refs with the SHAs the create printed:

```sh
git -C C:/work/repo update-ref refs/ext4kit/out/base <previous-base-sha>
git -C C:/work/repo update-ref refs/ext4kit/out/head <previous-head-sha>
```

A sidecar whose recorded image UUID does not match the image is foreign (a
copied sidecar or a wrapper mix-up): create reports it, removes only the
sidecar, and never moves refs that belong to another image. A label the
foreign refs happen to use still collides, so the image is not silently
given another image's history.

## Working-tree capture and rebase (library API)

A wrapper that applies an agent's work on the host and then wants to
restart the review chain from that state uses two entry points in
`ext4kit::api`:

```rust
let wip = capture_working_tree(&repo, &CaptureOptions::default())?;
// create the image, then:
rebase(&image, &RebaseOptions {
    label: tracking.label,
    targets: vec![RebaseTarget {
        root: wip.root,
        new_base: wip.commit,
        dirty: wip.dirty,
        expected_base: tracking.repos[0].base_commit,
    }],
    ..Default::default()
})?;
```

**`capture_working_tree(repo, &CaptureOptions) -> Wip`** turns a
repository root into one commit whose tree is the host working tree:
staged changes, unstaged changes, deletions and untracked non-ignored
files. It never touches the caller's index, refs or files: every git
command runs against a throwaway copy of the real index (resolved through
`git rev-parse --git-path index`, so linked worktrees use their own
index), which is removed on every path. Ignored files never go in, and a
moved submodule checkout is never recorded — `HEAD`'s gitlink entries are
kept unchanged. The commit is authored and committed as
`ext4kit <ext4kit@localhost> <unix_time> +0000`, the same identity a base
or a snapshot uses, so no host `user.email` is needed. A clean tree still
produces a commit, whose tree equals `HEAD`'s.

The limits match `create`: a file over `max_blob_bytes` (100 MiB by
default) is reported in `left_out`, a tracked one keeps `HEAD`'s blob, and
a total over `max_total_bytes` fails with `Error::BudgetExceeded` before
any commit is written.

**`rebase(image, &RebaseOptions) -> RebaseReport`** makes each target's
`new_base` the label's `base`, moves the old `base` (and `head`, when it
exists) to `refs/ext4kit/<label>/previous/<unix-ts>/`, deletes `head`, and
rewrites the sidecar once with the new `base_commit` and
`dirty_at_create`. The resolved commit id is stored, so a short
`new_base` prefix never reaches a ref or the sidecar. It never opens the
image — only the sidecar and the repositories are read — so it works
while the VM holds the image. Each repository is updated in one
`update-ref --stdin` transaction: `update base <new> <expected_base>`
both verifies the caller's view and moves the ref, and a base that moved
fails that repository with `RebaseFailure::BaseMoved` without touching
it. A checkout that is gone or is no longer a repository is
`RebaseFailure::RepositoryMissing` for that repository. After the rebase
the label looks exactly like a fresh `create`: `base` only, and the
first snapshot creates `head` again. `pending/` is left alone, and a
snapshot's publish transaction verifies `base` as well as
compare-and-swapping `head`, so a snapshot racing the rebase — including
a first snapshot with no `head` — reports `concurrent` rather than
publishing on top of the new base.

Run-level refusals happen before any ref moves: a sidecar label
mismatch, a root the sidecar does not track, an `include_ignored` baseline
(a capture can never contain ignored files), and a `new_base` that is not
a commit with at most one parent. Per-repository failures are reported
and do not undo repositories that already rebased, as with a snapshot.
The stale `<image>.ext4kit-snapshot.json` report is removed once something
rebased; a removal failure is a warning.

The capture and the baseline must normalize identically, or every
mismatch later shows up as fake agent work in a diff. The invariant is:

> a guest tree whose content equals `wip`'s tree must snapshot to no
> changes against a base of `wip`.

Capture goes through `git add`, while `create` and `snapshot` use
ext4kit's own mirror of git's conversion rules. To keep the eol reference
the same, the temporary index is first reset to `HEAD`'s blobs, so git's
`text=auto` decision reads the same tree `create` and `snapshot` read,
not whatever the user happened to stage. The end-to-end tests run the
invariant with `core.autocrlf` unset and with `core.autocrlf=true`, plus
`eol=` attributes, a file whose `HEAD` blob has CRLF, binary content,
deletions and ignored files.

## Labels

The label names the ref namespace and defaults to the image file stem
(the name without its extension, so `out.img` tracks as `out`),
lower-cased and repaired into a legal ref component. Pass `--label` when
several images share a basename. An explicit `--label` may contain
letters, digits, `.`, `_` and `-`; reserved Windows device names (`con`,
`aux`, ...), leading dots or dashes, `..` and shell metacharacters are
rejected, because the label is quoted into the copy-pasteable footer
commands and must be one safe path component. The
label is fixed at create (with `--include-ignored`), so a snapshot always
tracks exactly what the baseline did.

## Threat model

Treat the image as untrusted: an agent controls every name and byte in it.

- **Names.** Every path component read from the image is validated before
  it becomes a git path. `.`, `..`, separators and control bytes cannot
  escape the mapped tree; names that are invalid on this host or that git
  cannot re-create are reported and carried forward from `HEAD` instead of
  being deleted. ext4kit never follows a symlink inside the image.
- **Framing.** File content is streamed into a `data <len>` block through
  a length-bounded writer, and each inode is read once for streaming. A
  file that changes length while it is read is reported, never silently
  truncated or allowed to desynchronize the fast-import stream.
- **Conversion rules.** Attribute and eol selection is resolved against the
  fixed reference tree `HEAD` at create time, not against the image, so
  editing `.gitattributes` inside the image cannot change how the current
  run converts its own files. Clean filters themselves are commands from
  the host repository's git config: the checkout is trusted code. A clean
  filter that fails (a missing git-lfs, a crashing driver) carries its
  paths forward from `HEAD` with one grouped note. When the same failure
  breaks create's `git status`, the repository is recorded as dirty with
  a warning, and the create keeps its tracking.
- **Availability.** Per-blob and per-run byte limits, bounded note lists
  with exact counts, and a read-only walk that is refused before it starts
  on a live image. The reader validates every on-disk index and caps walk
  depth, so a crafted image cannot make a run unbounded or recursive.
- **Ownership.** The sidecar records the image UUID; a mismatch is refused
  unless `--ignore-uuid` says the user accepts the responsibility, and the
  override is recorded in the report and every commit message.
- **Git delegation.** Every command runs with the inherited
  `GIT_DIR`/`GIT_WORK_TREE`/`GIT_INDEX_FILE`/`GIT_OBJECT_DIRECTORY`
  removed, `GIT_OPTIONAL_LOCKS=0` (no `index.lock` from read-only queries)
  and `LC_ALL=C`. ext4kit does not write git's object database or refs
  directly, so a `reference-transaction` hook the repository configures
  still runs; it never runs the `git` commands the footer prints — the
  user does.
- **Ownership of the checkout.** Git refuses a repository whose owner
  differs from the calling user (`dubious ownership`). Run `create` and
  `snapshot` as the checkout's owner, or add the path as that user:
  `git config --global --add safe.directory <path>`.

## Limitations

- Only the sidecar's mapped paths are captured. Everything else in the
  image is outside the snapshot and is destroyed by a re-create.
- Git trees hold no empty directories, no device nodes, FIFOs or sockets,
  and no xattrs, uid/gid, ACLs or timestamps. Those parts of the image
  are not recoverable from a commit.
- A file over the per-blob limit is left out of the commit and reported;
  the run is bounded by the image size.
- ext4kit reads raw ext4kit-format images only. qcow2/VHDX containers and
  foreign ext4 features are rejected, and the journal is never replayed.
- Concurrent runs are safe for `head` (one compare-and-swap wins; the loser
  reports `concurrent`), but they may both scan the image. A killed run
  leaves its scratch ref under `pending/`, which the next run sweeps.
- `--allow-unstable` can publish a read that raced a writer. The report
  records the gates that fired; an up-front gate is also in the commit
  message, a late one (the build already finished) only in the report.
- Commits are authored as `ext4kit` with the run's clock, not as the
  calling user. The same image state produces the same tree across runs;
  commit ids differ because each snapshot has a different parent and time.
