//! A wrapper's round trip with the library API: create a tracked image,
//! play the guest by writing to the image, snapshot it behind a freeze
//! gate, and classify every failure as data instead of text.
//!
//! The wrapper here is a plain program — no async runtime, none of the
//! terminal conventions of the `ext4kit` binary — which is the embedding
//! the library exists for. Run it with:
//!
//! ```sh
//! cargo run -p ext4kit --example wrapper_flow
//! ```
//!
//! It needs `git` on `PATH` and writes everything (a repository, the
//! image, its sidecar) under a fresh temporary directory that it removes
//! on exit, so it is safe to run repeatedly. The full API is documented in
//! `docs/library.md`.

use ext4kit::api::{
    self, CreateOptions, Error, Events, HostPath, Phase, PublishGate, RepoFailure, RepoOutcome,
    SnapshotOptions, TrackingOptions,
};
use ext4kit::ext4::Ext4ImageBuilder;
use ext4kit::vfs::edit::EntryAttributes;
use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};
use tempfile::TempDir;

/// Stands in for a wrapper's freeze lease: in a real wrapper `allow`
/// would ask the hypervisor whether the guest filesystem is still frozen.
/// Tying the gate to the freeze is the one `SnapshotOptions` default a
/// wrapper with a guest must not rely on. This image is offline, so its
/// stand-in lease holds for the whole run.
struct FreezeLease(AtomicBool);

impl Default for FreezeLease {
    fn default() -> Self {
        Self(AtomicBool::new(true))
    }
}

impl PublishGate for FreezeLease {
    fn allow(&self) -> bool {
        self.0.load(Ordering::Relaxed)
    }
}

/// Prints progress as the run reports it. Callbacks run inline with the
/// work, on whatever thread called the operation, and must return
/// quickly; this one is cheap enough for a real wrapper's log hook.
#[derive(Default)]
struct Progress;

impl Events for Progress {
    fn phase(&self, phase: Phase) {
        println!("  phase: {phase:?}");
    }
}

fn main() -> std::process::ExitCode {
    let lab = match TempDir::new() {
        Ok(lab) => lab,
        Err(error) => {
            println!("cannot create a temp directory: {error}");
            return std::process::ExitCode::FAILURE;
        }
    };
    match run(lab.path()) {
        Some((published, total)) => {
            println!("\nthe round trip published in {published} of {total} repositories");
            std::process::ExitCode::SUCCESS
        }
        None => {
            println!("\nthe round trip stopped early");
            std::process::ExitCode::FAILURE
        }
    }
}

/// The three steps, returning how many repositories published out of how
/// many the image tracks. `None` means the round trip failed: the run
/// stopped before the snapshot, or the snapshot did not publish
/// everywhere.
fn run(lab: &Path) -> Option<(usize, usize)> {
    let repo = make_repository(&lab.join("repo"))?;

    // 1. Create a tracked image. Everything a wrapper passes is data:
    // host paths, sizes, owners. `..Default::default()` keeps every
    // switch at its safe choice, which here means a journaled image at
    // the given size, tracking failures fatal, no ignored files.
    let image = lab.join("work.img");
    let options = CreateOptions {
        host_paths: vec![HostPath::at(&repo, "/work/repo")],
        size_mib: Some(16),
        tracking: Some(TrackingOptions {
            label: Some("wrapper-demo".to_owned()),
            ..Default::default()
        }),
        events: Some(Arc::new(Progress)),
        ..Default::default()
    };
    println!("creating {}", image.display());
    let report = match api::create(&image, &options) {
        Ok(report) => report,
        Err(error) => return classify(&error),
    };
    let tracking = report.tracking.as_ref().expect("the create was tracked");
    println!(
        "created {} MiB, uuid {}, label {}",
        report.size_mib,
        report.fs_uuid_hex(),
        tracking.label,
    );
    for repo in &tracking.repos {
        println!("  {} -> {}", repo.refs.base, repo.base_commit);
    }
    for warning in &report.warnings {
        println!("  {warning}");
    }

    // 2. Play the guest. A real wrapper hands the image to a VM here and
    // freezes it before snapshotting; the library's own editor stands in
    // for the agent's write, and the image is offline, so no freeze is
    // needed.
    let mut builder = match Ext4ImageBuilder::open(&image) {
        Ok(builder) => builder,
        Err(error) => return classify(&error),
    };
    let work = b"the agent finished its task\n";
    if let Err(error) = builder.write_path(
        "/work/repo/agent.txt",
        &work[..],
        work.len() as u64,
        EntryAttributes::default(),
    ) {
        return fail("cannot simulate the guest's write", &format!("{error:#}"));
    }
    let image_path = image.to_str().expect("a UTF-8 temp path");
    if let Err(error) = builder.write_to_file(image_path) {
        return fail("cannot save the image", &error.to_string());
    }

    // 3. Snapshot behind the freeze gate. `before_publish` is the one
    // `Option` a wrapper with a guest must fill in; every other default
    // is the safe choice.
    println!("snapshotting");
    let options = SnapshotOptions {
        before_publish: Some(Arc::new(FreezeLease::default())),
        events: Some(Arc::new(Progress)),
        ..Default::default()
    };
    let report = match api::snapshot(&image, &options) {
        Ok(report) => report,
        Err(error) => return classify(&error),
    };
    for repo in &report.repos {
        match &repo.outcome {
            RepoOutcome::Published(sha) => {
                println!("{}: {} moved to {sha}", repo.root, repo.refs.head);
            }
            RepoOutcome::NoChanges => println!("{}: nothing changed", repo.root),
            RepoOutcome::Concurrent => println!("{}: another run moved head", repo.root),
            RepoOutcome::Failed(failure) => print_failure(repo.root.as_str(), failure),
        }
    }
    for command in &report.review {
        print!("{command}");
    }
    // The example wrote a file, so a complete run publishes it: anything
    // less is a failure, exactly as a wrapper would treat it.
    let published = report
        .repos
        .iter()
        .filter(|repo| matches!(repo.outcome, RepoOutcome::Published(_)))
        .count();
    if !report.is_complete() || published == 0 {
        println!("the snapshot did not publish in every repository");
        return None;
    }
    Some((published, report.repos.len()))
}

/// Makes a git repository with one committed file, the create baseline.
fn make_repository(root: &Path) -> Option<PathBuf> {
    let src = root.join("src");
    if let Err(error) = fs::create_dir_all(&src) {
        return fail("cannot create the repository", &error.to_string());
    }
    if let Err(error) = fs::write(src.join("main.py"), "print('hello')\n") {
        return fail("cannot write the baseline file", &error.to_string());
    }
    // The library shells out to git itself; this fixture only needs the
    // same git to init and commit. Output is captured so the example
    // prints only its own lines.
    for args in [
        &["init", "--quiet"][..],
        &["add", "."][..],
        &["commit", "--quiet", "-m", "baseline"][..],
    ] {
        let output = Command::new("git")
            .arg("-C")
            .arg(root)
            // The fixture commits as this example, not as the person
            // running it: no signing prompt, whatever their global git
            // configuration asks for.
            .arg("-c")
            .arg("commit.gpgsign=false")
            .args(args)
            .env("GIT_AUTHOR_NAME", "wrapper")
            .env("GIT_AUTHOR_EMAIL", "wrapper@example.com")
            .env("GIT_COMMITTER_NAME", "wrapper")
            .env("GIT_COMMITTER_EMAIL", "wrapper@example.com")
            .output();
        match output {
            Ok(output) if output.status.success() => {}
            Ok(output) => {
                return fail(
                    "git failed in the fixture repository",
                    &String::from_utf8_lossy(&output.stderr),
                );
            }
            Err(_) => return fail("git is not on PATH", "the example needs it"),
        }
    }
    Some(root.to_path_buf())
}

/// The match a wrapper writes once, as data: what is worth retrying and
/// what each failure needs. `Err` means nothing was published, so
/// retrying is the only recovery.
fn classify(error: &Error) -> Option<(usize, usize)> {
    if error.is_retryable() {
        println!("retryable, a fresh freeze and run may succeed: {error}");
        return None;
    }
    match error {
        Error::Refused(gate) => println!("refused: {gate}; {}", gate.remedy()),
        Error::UuidMismatch(mismatch) => println!("{mismatch}"),
        Error::GitUnavailable => println!("{error}"),
        Error::TrackingFailed { leftover_refs, .. } if !leftover_refs.is_empty() => {
            println!("tracking failed; these base refs must be deleted by hand:");
            for leftover in leftover_refs {
                println!(
                    "  {} in {} at {}",
                    leftover.name,
                    leftover.repo.display(),
                    leftover.sha
                );
            }
        }
        error => println!("{error}"),
    }
    None
}

/// Prints one repository's failure from the typed data rather than the
/// display text.
fn print_failure(root: &str, failure: &RepoFailure) {
    match failure {
        RepoFailure::Refused { gates, .. } => {
            println!("{root}: refused");
            for gate in gates {
                println!("  {gate}; {}", gate.remedy());
            }
        }
        RepoFailure::BudgetExceeded(exceeded) => {
            println!("{root}: over the snapshot budget; the largest paths were:");
            for (path, bytes) in exceeded.largest() {
                println!("    {path}: {bytes} bytes");
            }
        }
        RepoFailure::Repository(reason) | RepoFailure::Build(reason) | RepoFailure::Git(reason) => {
            println!("{root}: failed: {reason}");
        }
    }
    if failure.is_retryable() {
        println!("  a fresh freeze and run may succeed");
    }
}

fn fail<T>(what: &str, why: &str) -> Option<T> {
    println!("{what}: {why}");
    None
}
