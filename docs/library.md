# Using ext4kit as a library

The `ext4kit` crate is an embeddable library first: the `ext4kit` binary
is a thin CLI over it, and a wrapper embeds it to create and snapshot
images in-process, without shelling out, parsing output or reading the
image, the sidecar or the git ref layout itself. This document is the
wrapper-facing guide; the layer-by-layer design lives in
[architecture.md](architecture.md), and the tracked-folder concepts in
[tracked-folders.md](tracked-folders.md).

```toml
[dependencies]
ext4kit = { git = "https://github.com/redhat-developer/ext4kit", tag = "v0.1.0" }
```

Two features are on by default and can be turned off:

- `tracked` — the git tracking layer: `snapshot`, `plan_snapshot`,
  `capture_working_tree`, `rebase`, `tracking_info`, `TrackedRefs` and the
  tracking options and reports of `create`. Without it none of these
  exist, so a wrapper that cannot use them fails to compile rather than
  at run time.
- `oci` — `BaseImage` and `CreateOptions::base`, the registry and
  local-engine imports.

A runnable round trip lives in
[`crates/ext4kit/examples/wrapper_flow.rs`](../crates/ext4kit/examples/wrapper_flow.rs):
`cargo run -p ext4kit --example wrapper_flow`.

## Ground rules of the API

- **Plain data in, typed reports out.** Every entry point takes option
  structs with public fields and a derived `Default`; the safe choice is
  always `false`/`None`, so `..Default::default()` opts into nothing
  risky. A flag that weakens a guarantee is named for the weakening
  (`allow_unstable`, `ignore_uuid`, `crash_recovery_ok`,
  `discard_unsnapshotted`, …) — a caller opts into risk, never into
  safety. One documented exception: `SnapshotOptions::before_publish`
  (see [Snapshotting](#snapshotting)).
- **Branch on values, not text.** Errors, gates, refusals, warnings and
  ref names are typed (`Error`, `Gate`, `RepoFailure`, `Warning`,
  `TrackedRefs`); `Display` text is for people and never names a CLI
  flag. Enums are exhaustive on purpose: a wrapper's `match` fails to
  compile when the library grows a case.
- **Synchronous and thread-agnostic.** No function needs a tokio runtime
  or a particular thread; anything a wrapper passes in (`Events`,
  `PublishGate`) must be `Send + Sync`. The OCI pull runs on a scoped
  thread that owns its own runtime, so `create` is safe to call from
  inside another runtime's async context (though it blocks).
- **The wrapper never reads the image, the sidecar or the refs.** The API
  returns everything — the UUID, the ref names, the reports — so there is
  nothing to parse or re-derive.

## Creating an image

```rust
use ext4kit::api::{self, CreateOptions, HostPath, TrackingOptions};

let options = CreateOptions {
    // `HostPath::at` places the source at the exact image path;
    // `HostPath::new` and `HostPath::parse` keep the source's basename,
    // like the CLI's `--add`.
    host_paths: vec![HostPath::at("C:/work/repo", "/work/repo")],
    size_mib: Some(64),                       // None measures the sources
    tracking: Some(TrackingOptions {
        label: Some("agent-work".to_owned()),
        // ref_namespace: Some("refs/sluice".to_owned()),  // default refs/ext4kit
        ..Default::default()
    }),
    ..Default::default()
};
let report = api::create("C:/vm/work.img".as_ref(), &options)?;
```

`CreateReport` carries the built size, the filesystem UUID
(`report.fs_uuid_hex()` is the compact form a guest compares against),
warnings, and — when tracking succeeded — the label, the sidecar path and
one `RepoBase` per repository: its root, its `TrackedRefs` (the full
`base`/`head`/chain ref names, so a wrapper never formats one) and the
base commit. Tracking failures after the image was written are
`Error::TrackingFailed` (the image is removed) unless
`TrackingOptions::allow_untracked` keeps it, which yields
`Warning::TrackingUnavailable` and `report.tracking == None`.

Re-creating over an existing tracked image retires the old tracking
first: a final snapshot, and its refs move under
`<chain>previous/<timestamp>/`. `CreateReport::retired` records what
happened, and `ReplacePolicy` decides how far the create may go over a
mounted or unsnapshotted old image.

## Snapshotting

```rust
use ext4kit::api::{self, Error, PublishGate, RepoOutcome, SnapshotOptions};
use std::sync::Arc;

struct FreezeLease { /* tied to the wrapper's freeze of the guest */ }
impl PublishGate for FreezeLease {
    fn allow(&self) -> bool { /* false once the freeze is gone */ true }
}

let options = SnapshotOptions {
    // The one Option a wrapper with a guest must always fill in.
    before_publish: Some(Arc::new(FreezeLease { /* … */ })),
    ..Default::default()
};
match api::snapshot("C:/vm/work.img".as_ref(), &options) {
    Ok(report) => { /* per-repository outcomes below */ }
    Err(error) => { /* nothing was published, in any repository */ }
}
```

The **result rule**:

- `Err(Error)` means nothing was published anywhere: a run-level refusal
  before the repository loop (missing sidecar, UUID mismatch,
  `Error::Refused` — exactly one of `FreezeLost`/`JournalNotEmpty`), an
  unreadable image, and so on.
- `Ok(SnapshotReport)` carries one `RepoReport` per repository:
  `Published(sha)`, `NoChanges`, `Concurrent` (another run moved `head`),
  or `Failed(RepoFailure)` — the late gates (`RepoFailure::Refused`,
  including the wrapper's `before_publish` check), the byte budget
  (`RepoFailure::BudgetExceeded`, with `largest()` as data) and the
  build/git failures. Publication is per repository: some may have
  published while others failed.

A wrapper's retry policy is `error.is_retryable() ||
report.is_retryable()`; `report.is_complete()` is false when any
repository did not publish. The report also carries the review commands
(`report.review`, ready to render or print) and, with
`report_path`/`api::report_path(image)`, writes the same JSON report the
CLI writes.

`api::plan_snapshot` is the dry run: the same checks, every repository
planned, nothing written, no `before_publish` effect.

`before_publish` is the one `Option` whose `None` weakens a guarantee: it
publishes without re-checking the freeze between the last image read and
the compare-and-swap. Only a caller with no guest to freeze (the CLI)
should leave it unset; a wrapper that freezes a VM must pass a gate tied
to its freeze lease.

## Inspecting an image

```rust
use ext4kit::api;

let state = api::image_state("C:/vm/work.img".as_ref())?;
// state.mounted, state.has_journal, state.journal_empty,
// state.errors_flagged, state.warnings

let tracking = api::tracking_info("C:/vm/work.img".as_ref())?; // Option<TrackingInfo>
```

`image_state` reads only the superblock (and the journal's first block):
it answers what a supervisor needs before starting a VM.
`tracking_info` returns the sidecar's facts — label, `include_ignored`,
ref namespace, image UUID, mappings and per-repository baselines with
their `TrackedRefs` — or `Ok(None)` when the image was never tracked.
`Ok(None)` means no sidecar at all; a malformed sidecar is still an
error, because silently treating it as untracked would discard real
state.

## Working-tree capture and rebase

The flow for "the host repository moved on; restart the agent's image
from the new state": capture the working tree, rebase the tracking chain
onto it, then create a fresh image — or keep snapshotting the old one,
whose chain is now the rebased one.

```rust
use ext4kit::api::{self, CaptureOptions, RebaseOptions, RebaseOutcome, RebaseTarget, TrackingInfo};

// A host checkout, including uncommitted changes, becomes one commit
// without touching the host's index, refs or files. The capture covers
// the whole checkout; a subdirectory is refused rather than half-captured.
let capture = api::capture_working_tree("C:/work/repo".as_ref(), &CaptureOptions::default())?;
// capture.commit: the capture commit (its parent is HEAD)
// capture.dirty:  the working tree differed from HEAD

// The state the caller saw before syncing, from `api::tracking_info`.
let info: TrackingInfo = api::tracking_info("C:/vm/work.img".as_ref())?.expect("tracked");
let repo = &info.repos[0];

// The capture commit becomes the label's new base: the old chain retires
// under previous/, the sidecar is updated, the image is never opened.
let report = api::rebase(
    "C:/vm/work.img".as_ref(),
    &RebaseOptions {
        label: info.label.clone(),
        targets: vec![RebaseTarget {
            root: repo.root.clone(),
            new_base: capture.commit.clone(),
            dirty: capture.dirty,
            expected_base: repo.base_commit.clone(),
        }],
        ..Default::default()
    },
)?;
for repo in &report.repos {
    match &repo.outcome {
        RebaseOutcome::Rebased { previous } => {
            println!("{}: rebased; {} old refs moved under previous/",
                     repo.root, previous.len());
        }
        RebaseOutcome::Failed(failure) => println!("{}: {failure}", repo.root),
    }
}
```

A rebase is refused up front, for every repository at once
(`Error::RebaseRefused`: a sidecar label mismatch, an untracked root, an
`include_ignored` baseline a capture can never reproduce, or a `new_base`
that is not a usable commit). What can only be discovered per repository
is a result instead: a `base` ref that no longer holds `expected_base`
is `RebaseOutcome::Failed(RebaseFailure::BaseMoved)` for that repository,
with nothing moved — re-read `tracking_info` and start over, since
someone rebased in between. Publication is not atomic across
repositories, so read the whole report before deciding.

## Progress and warnings

```rust
use ext4kit::api::{Events, Phase, Warning};
use std::sync::Arc;

#[derive(Default)]
struct Log;
impl Events for Log {
    fn warning(&self, warning: &Warning) { /* log it */ }
    fn phase(&self, phase: Phase) { /* Scanning, Pulling, Importing { done, total },
                                       Streaming, Publishing */ }
}
```

`Events` callbacks run inline with the work, on whatever thread called
the operation, and must return quickly; calls for one operation never
overlap. Every warning is also collected in the report
(`CreateReport::warnings`), so a wrapper that only inspects reports sees
the same list one with an `Events` implementation observed. The library
itself never writes to the terminal.

## Errors

`Error` is the typed vocabulary of every refusal and failure; display
text never repeats a `source()`, so `error.chain()` prints each cause
once. The variants a wrapper branches on most:

| Variant | Meaning | Retryable |
|---|---|---|
| `Refused(Gate)` | Run-level snapshot gate: the freeze was lost, or the journal is not empty | `Gate::FreezeLost` only (`is_retryable`) |
| `UuidMismatch` | The sidecar belongs to a different image | Pass `ignore_uuid` to publish anyway, recorded in the report |
| `TrackingRefused` | Create-time preflight: label in use, unsnapshotted work | After user action |
| `TrackingFailed { leftover_refs, image_removed }` | Tracking failed after the image was written | The refs in `leftover_refs` must be deleted by SHA |
| `GitUnavailable` | Git is not on `PATH` | No |
| `Oci`, `Io`, `Internal` | Wrapped failures with the cause chain | Rarely |

Per-repository snapshot failures are `RepoFailure` inside the report,
not `Error`, because publication is not atomic across repositories.

## Threat model in one paragraph

Everything read from the image is hostile input: the agent inside the VM
is root and can write raw blocks. The reader bounds-checks every on-disk
index, the budget caps how much a snapshot streams, the journal is never
replayed, and names from the image are validated before they become git
paths. The sidecar lives beside the image precisely because an in-image
baseline would be agent-writable; its UUID check guards against wrapper
mix-ups, not against the agent. A snapshot publishes only when the image
proves the guest was frozen — or, with `allow_unstable`, records what
fired instead of refusing.
