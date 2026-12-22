//! Import of a flattened root filesystem from a local Podman or Docker engine.

use crate::{
    ext4::Ext4ImageBuilder,
    ext4::format::EXT4_ROOT_INO,
    oci::{LayerCompression, apply_compressed_layer, verify_platform},
};
use anyhow::{Context, Result, bail};
use bollard::{
    API_DEFAULT_VERSION, Docker, models::ContainerCreateBody,
    query_parameters::RemoveContainerOptionsBuilder,
};
use futures_util::TryStreamExt;
use std::{fmt, io};
use tokio::runtime::Handle;
use tokio_util::io::{StreamReader, SyncIoBridge};

/// A local container engine.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Engine {
    Podman,
    Docker,
}

impl fmt::Display for Engine {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Podman => "Podman",
            Self::Docker => "Docker",
        })
    }
}

/// An image found in a local engine, inspected once.
///
/// The client that inspected it is kept so import talks to the same daemon
/// at the same endpoint; reconnecting could pick a different one (for
/// example after `DOCKER_HOST` comes back up) or a different image behind
/// the same tag. Both steps share one runtime, so the client never leaves
/// the runtime it was built for.
pub struct LocalImage {
    docker: Docker,
    engine: Engine,
    name: String,
    size: u64,
}

impl LocalImage {
    /// Looks for `name` in `engines`, in order, without pulling anything.
    ///
    /// With `strict` unset (an unqualified reference), an unreachable engine,
    /// a missing image or a non-linux/amd64 image yields `Ok(None)` so the
    /// caller can fall back to the registry.  With `strict` set (an explicit
    /// `docker-daemon:` or `containers-storage:` transport), each of those is
    /// reported as an error.
    pub async fn find(name: &str, engines: &[Engine], strict: bool) -> Result<Option<Self>> {
        let mut failures = Vec::new();
        let mut reached = false;
        for &engine in engines {
            let docker = match connect(engine).await {
                Ok(docker) => docker,
                Err(error) => {
                    failures.push(format!("{error:#}"));
                    continue;
                }
            };
            reached = true;
            let inspect = match docker.inspect_image(name).await {
                Ok(inspect) => inspect,
                Err(bollard::errors::Error::DockerResponseServerError {
                    status_code: 404, ..
                }) => continue,
                Err(error) => {
                    return Err(error)
                        .with_context(|| format!("cannot inspect local {engine} image {name:?}"));
                }
            };
            if let Err(error) =
                verify_platform(inspect.os.as_deref(), inspect.architecture.as_deref(), name)
            {
                if strict {
                    return Err(error);
                }
                continue;
            }
            let size = inspect
                .size
                .and_then(|size| u64::try_from(size).ok())
                .ok_or_else(|| anyhow::anyhow!("local image {name:?} does not report its size"))?;
            return Ok(Some(Self {
                docker,
                engine,
                name: name.to_owned(),
                size,
            }));
        }
        if !strict {
            Ok(None)
        } else if reached {
            bail!("local container image {name:?} was not found")
        } else {
            bail!(
                "cannot connect to a local container engine: {}",
                failures.join("; ")
            )
        }
    }

    /// The engine's uncompressed image size in bytes.
    pub fn size(&self) -> u64 {
        self.size
    }

    /// The engine that holds the image.
    pub fn engine(&self) -> Engine {
        self.engine
    }

    /// Exports the image's root filesystem through a temporary, never-started
    /// container and applies it.  The container is removed afterwards, also
    /// when extraction fails or panics.  Blocks on `runtime`, so it must not
    /// be called from an async context.
    pub fn import(&self, builder: &mut Ext4ImageBuilder, runtime: &Handle) -> Result<()> {
        let container = runtime
            .block_on(self.docker.create_container(
                None::<bollard::query_parameters::CreateContainerOptions>,
                ContainerCreateBody {
                    image: Some(self.name.clone()),
                    // Engines refuse to create a container without a command;
                    // data-only images have none.  It is never started.
                    cmd: Some(vec!["/".to_owned()]),
                    ..Default::default()
                },
            ))
            .with_context(|| format!("cannot create temporary container for {:?}", self.name))?;
        let id = container.id;

        // A panic in the builder or the tar reader unwinds through this
        // function and becomes an error at the OCI worker, so the process
        // survives; the container must not survive with it. The removal is
        // best effort and must neither wait on a silent engine nor raise a
        // second panic while the first is unwinding.
        let mut cleanup = CleanupOnDrop::new(|| {
            let removal = self.docker.remove_container(
                &id,
                Some(RemoveContainerOptionsBuilder::new().force(true).build()),
            );
            let _ = block_on_within(runtime, CLEANUP_TIMEOUT, removal);
        });
        let extraction = self.export_and_apply(builder, runtime, &id);
        let removal = runtime
            .block_on(self.docker.remove_container(
                &id,
                Some(RemoveContainerOptionsBuilder::new().force(true).build()),
            ))
            .with_context(|| format!("cannot remove temporary {} container {id}", self.engine));
        cleanup.disarm();

        match (extraction, removal) {
            (Ok(()), removal) => removal,
            (Err(extraction), Ok(())) => Err(extraction),
            (Err(extraction), Err(removal)) => Err(extraction.context(format!(
                "temporary container cleanup also failed: {removal:#}"
            ))),
        }
    }

    fn export_and_apply(
        &self,
        builder: &mut Ext4ImageBuilder,
        runtime: &Handle,
        id: &str,
    ) -> Result<()> {
        let export = self.docker.export_container(id).map_err(io::Error::other);
        let reader = SyncIoBridge::new_with_handle(StreamReader::new(export), runtime.clone());
        apply_compressed_layer(builder, reader, LayerCompression::Raw)
            .context("cannot extract exported container rootfs")?;
        // Docker's init layer adds this marker to every container rootfs.
        if self.engine == Engine::Docker {
            builder.remove_dir_entry(EXT4_ROOT_INO, ".dockerenv")?;
        }
        Ok(())
    }
}

/// Connects to the first responsive endpoint of `engine`.
async fn connect(engine: Engine) -> Result<Docker> {
    let mut failures = Vec::new();
    for endpoint in endpoints(engine) {
        match connect_endpoint(&endpoint) {
            Ok(docker) => match docker.version().await {
                Ok(_) => return Ok(docker),
                Err(error) => failures.push(format!("{engine} at {endpoint}: {error}")),
            },
            Err(error) => failures.push(format!("{engine} at {endpoint}: {error}")),
        }
    }
    bail!("{}", failures.join("; "))
}

/// Candidate endpoints, honouring CONTAINER_HOST (Podman) and DOCKER_HOST.
fn endpoints(engine: Engine) -> Vec<String> {
    let variable = match engine {
        Engine::Podman => "CONTAINER_HOST",
        Engine::Docker => "DOCKER_HOST",
    };
    let mut endpoints: Vec<String> = std::env::var(variable).into_iter().collect();
    endpoints.extend(default_endpoints(engine));
    endpoints
}

#[cfg(unix)]
fn default_endpoints(engine: Engine) -> Vec<String> {
    let runtime_dir = std::env::var("XDG_RUNTIME_DIR").ok();
    let mut endpoints = Vec::new();
    match engine {
        Engine::Podman => {
            endpoints.extend(runtime_dir.map(|dir| format!("{dir}/podman/podman.sock")));
            endpoints.push("/run/podman/podman.sock".into());
            #[cfg(target_os = "macos")]
            endpoints.extend(podman_machine_sockets_from_env());
        }
        Engine::Docker => {
            endpoints.push("/var/run/docker.sock".into());
            endpoints.extend(runtime_dir.map(|dir| format!("{dir}/docker.sock")));
            endpoints.extend(
                std::env::var("HOME")
                    .ok()
                    .map(|home| format!("{home}/.docker/run/docker.sock")),
            );
        }
    }
    endpoints
}

/// The Podman machine API sockets of this macOS user, read from the
/// environment and Podman's connection config; see [`podman_machine_sockets`].
///
/// macOS has no `XDG_RUNTIME_DIR`: `podman machine` forwards each Linux VM's
/// API to `<machine>-api.sock` under the per-user temporary directory,
/// which Podman resolves like Go's `os.TempDir` (`$TMPDIR`, else `/tmp`),
/// the same rule as `std::env::temp_dir`.
#[cfg(target_os = "macos")]
fn podman_machine_sockets_from_env() -> Vec<String> {
    let config_dir = std::env::var_os("XDG_CONFIG_HOME")
        .map(std::path::PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME").map(|home| std::path::Path::new(&home).join(".config"))
        });
    let connections = config_dir.and_then(|dir| {
        std::fs::read_to_string(dir.join("containers").join("podman-connections.json")).ok()
    });
    podman_machine_sockets(&std::env::temp_dir().join("podman"), connections.as_deref())
}

/// Returns the machine API sockets in `socket_dir` to try, in order: the
/// machine behind Podman's default connection (from the
/// `podman-connections.json` text in `connections`), then every other
/// `*-api.sock` by name. With none on disk it returns the default machine's
/// path, so the connection error names where Podman would put it.
///
/// Every machine ever started leaves its socket file behind, so a stale
/// one is expected here; `connect` skips any endpoint that does not answer.
#[cfg(any(target_os = "macos", test))]
fn podman_machine_sockets(socket_dir: &std::path::Path, connections: Option<&str>) -> Vec<String> {
    const SUFFIX: &str = "-api.sock";
    let path_text = |name: &str| {
        socket_dir
            .join(format!("{name}{SUFFIX}"))
            .into_os_string()
            .into_string()
            .ok()
    };
    let mut machines: Vec<String> = std::fs::read_dir(socket_dir)
        .into_iter()
        .flatten()
        .filter_map(|entry| entry.ok()?.file_name().into_string().ok())
        .filter_map(|file| Some(file.strip_suffix(SUFFIX)?.to_owned()))
        .filter(|machine| !machine.is_empty())
        .collect();
    machines.sort();

    // A rootful connection is named `<machine>-root` but shares the
    // machine's socket, which forwards to whichever mode the machine runs.
    let default = connections
        .and_then(|text| serde_json::from_str::<serde_json::Value>(text).ok())
        .and_then(|config| config["Connection"]["Default"].as_str().map(str::to_owned));
    let position = default.and_then(|default| {
        let rootless = default.strip_suffix("-root");
        [Some(default.as_str()), rootless]
            .into_iter()
            .flatten()
            .find_map(|name| machines.iter().position(|machine| machine == name))
    });
    if let Some(position) = position {
        let machine = machines.remove(position);
        machines.insert(0, machine);
    }
    if machines.is_empty() {
        machines.push("podman-machine-default".into());
    }
    machines
        .iter()
        .filter_map(|machine| path_text(machine))
        .collect()
}

#[cfg(windows)]
fn default_endpoints(engine: Engine) -> Vec<String> {
    vec![match engine {
        Engine::Podman => "//./pipe/podman-machine-default".into(),
        Engine::Docker => "//./pipe/docker_engine".into(),
    }]
}

#[cfg(unix)]
fn connect_endpoint(endpoint: &str) -> Result<Docker> {
    let path = endpoint.strip_prefix("unix://").unwrap_or(endpoint);
    if path.contains("://") {
        bail!("unsupported endpoint scheme");
    }
    Docker::connect_with_unix(path, 120, API_DEFAULT_VERSION).map_err(Into::into)
}

#[cfg(windows)]
fn connect_endpoint(endpoint: &str) -> Result<Docker> {
    let path = endpoint.strip_prefix("npipe://").unwrap_or(endpoint);
    if path.contains("://") {
        bail!("unsupported endpoint scheme");
    }
    Docker::connect_with_named_pipe(path, 120, API_DEFAULT_VERSION).map_err(Into::into)
}

/// How long the panic-time container removal may take before it is
/// abandoned. A live engine answers in milliseconds; a silent one must not
/// hold a create that is already failing.
const CLEANUP_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// Blocks on `future` on `runtime` for at most `limit`, returning `None`
/// when it did not finish in time.
///
/// The timer is created inside `block_on`: `tokio::time::timeout` registers
/// it with the current runtime as soon as it is called, and the thread that
/// runs this cleanup has no runtime context outside `block_on`, so calling
/// it as an argument would panic instead of removing the container.
fn block_on_within<F: std::future::Future>(
    runtime: &Handle,
    limit: std::time::Duration,
    future: F,
) -> Option<F::Output> {
    runtime
        .block_on(async move { tokio::time::timeout(limit, future).await })
        .ok()
}

/// Runs `cleanup` when dropped unless it was disarmed first.
///
/// The local import unwinds through a job that turns panics into errors, so
/// a temporary container created before the panic would otherwise outlive
/// the failed run. A panic from the cleanup itself is contained: raising it
/// while the import's own panic unwinds would abort the process.
struct CleanupOnDrop<F: FnMut()> {
    cleanup: Option<F>,
}

impl<F: FnMut()> CleanupOnDrop<F> {
    fn new(cleanup: F) -> Self {
        Self {
            cleanup: Some(cleanup),
        }
    }

    /// Keeps the cleanup from running: the normal path already did it.
    fn disarm(&mut self) {
        self.cleanup = None;
    }
}

impl<F: FnMut()> Drop for CleanupOnDrop<F> {
    fn drop(&mut self) {
        if let Some(cleanup) = &mut self.cleanup {
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(cleanup));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{CleanupOnDrop, block_on_within};
    use std::cell::Cell;
    use std::time::Duration;

    /// The machine names `podman_machine_sockets` returns for a socket
    /// directory holding `files` and the given connection config.
    fn machine_order(files: &[&str], connections: Option<&str>) -> Vec<String> {
        let dir = tempfile::tempdir().unwrap();
        for file in files {
            std::fs::write(dir.path().join(file), b"").unwrap();
        }
        super::podman_machine_sockets(dir.path(), connections)
            .iter()
            .map(|socket| {
                let name = std::path::Path::new(socket).file_name().unwrap();
                name.to_str()
                    .unwrap()
                    .trim_end_matches("-api.sock")
                    .to_owned()
            })
            .collect()
    }

    fn default_connection(name: &str) -> String {
        format!(r#"{{"Connection":{{"Default":"{name}","Connections":{{}}}},"Farm":{{}}}}"#)
    }

    #[test]
    fn the_default_connections_machine_socket_comes_first() {
        let files = [
            "podman-machine-default-api.sock",
            "podman-machine-default-gvproxy.sock",
            "v4-api.sock",
            "v4.log",
        ];
        assert_eq!(
            machine_order(&files, Some(&default_connection("v4"))),
            ["v4", "podman-machine-default"]
        );
        // A rootful default connection shares its machine's socket.
        assert_eq!(
            machine_order(&files, Some(&default_connection("v4-root"))),
            ["v4", "podman-machine-default"]
        );
    }

    #[test]
    fn without_a_usable_default_every_machine_socket_is_tried_by_name() {
        let files = ["v4-api.sock", "podman-machine-default-api.sock"];
        let sorted = ["podman-machine-default", "v4"];
        assert_eq!(machine_order(&files, None), sorted);
        assert_eq!(machine_order(&files, Some("not json")), sorted);
        // A default that is not a local machine (a remote ssh connection).
        assert_eq!(
            machine_order(&files, Some(&default_connection("remote"))),
            sorted
        );
    }

    #[test]
    fn with_no_machine_socket_the_default_machine_path_is_named() {
        assert_eq!(machine_order(&[], None), ["podman-machine-default"]);
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("podman");
        let expected = missing.join("podman-machine-default-api.sock");
        assert_eq!(
            super::podman_machine_sockets(&missing, None),
            [expected.to_str().unwrap()]
        );
    }

    #[test]
    fn a_time_limited_wait_works_from_a_thread_without_a_runtime_context() {
        // The import's cleanup runs on the OCI worker thread, which holds a
        // runtime but is not inside it; a timer built outside `block_on`
        // panics there, and the guard would silently skip the removal.
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();
        let handle = runtime.handle();
        assert_eq!(
            block_on_within(handle, Duration::from_secs(10), async { 7 }),
            Some(7)
        );
        assert_eq!(
            block_on_within(
                handle,
                Duration::from_millis(10),
                std::future::pending::<()>()
            ),
            None,
            "a future that never finishes is abandoned at the limit"
        );
    }

    #[test]
    fn cleanup_runs_on_unwind_and_not_after_disarm() {
        let calls = Cell::new(0);
        let unwound = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _cleanup = CleanupOnDrop::new(|| calls.set(calls.get() + 1));
            panic!("import failed");
        }));
        assert!(unwound.is_err());
        assert_eq!(calls.get(), 1);

        let mut cleanup = CleanupOnDrop::new(|| calls.set(calls.get() + 1));
        cleanup.disarm();
        drop(cleanup);
        assert_eq!(calls.get(), 1, "a disarmed cleanup must not run");
    }

    #[test]
    fn a_panicking_cleanup_is_contained() {
        // Inside the import this runs while the import's panic unwinds, and
        // a second panic there would abort the process.
        let after = Cell::new(false);
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let cleanup = CleanupOnDrop::new(|| panic!("cleanup failed"));
            drop(cleanup);
            after.set(true);
        }));
        assert!(result.is_ok(), "the guard must contain a panicking cleanup");
        assert!(after.get(), "dropping the guard must return");
    }
}
