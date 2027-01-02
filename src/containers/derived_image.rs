//! The sandbox image with an agent plugin's layers on top, built on this host.

use std::collections::HashMap;
use std::io::{Read, Seek, Write};
use std::sync::{LazyLock, Mutex, PoisonError};
use std::time::Duration;

use aoe_daemon_client::SandboxImageError;
use aoe_plugin_api::agent_integration::AgentSandboxLayer;
use tokio_util::sync::CancellationToken;

use super::error::{sanitize_stderr, DockerError, Result};
use super::image_pull;
use super::runtime::{ContainerRuntime, RuntimeKind};
use super::runtime_base::RuntimeBase;

/// The repository of [`pin_base`]'s tags.
const PINNED_BASE: &str = "localhost/aoe-sandbox-base";
const BUILD_TIMEOUT: Duration = Duration::from_secs(600);
/// The default sandbox image, 11 GB, takes about 2 minutes to save on a cloud disk.
const SAVE_TIMEOUT: Duration = Duration::from_secs(600);
/// How long the last buffered bytes of a finished save may take to arrive.
const SAVE_READ_GRACE: Duration = Duration::from_secs(10);
/// Bounds the JSON kept in memory from one saved image.
const MAX_CONFIG_BYTES: u64 = 8 * 1024 * 1024;
/// How much build output reaches the log.
const LOGGED_OUTPUT_CHARS: usize = 4000;

/// The image a container is created from.
#[derive(Debug, PartialEq, Eq)]
pub struct LayeredImage {
    pub image: String,
    /// Why `image` is the inspected base image although layers are declared.
    pub error: Option<SandboxImageError>,
}

/// What the next sandbox start does about an image with layers.
#[derive(Debug, PartialEq, Eq)]
pub enum LayeredImageStatus {
    /// The tag it uses.
    Built(String),
    /// The tag it builds.
    Missing(String),
    /// Why it uses the base image without a build.
    Refused(String),
}

/// Where images are found and built; the container runtime in production.
trait ImageBuilder {
    fn image_id(&self, image: &str) -> Result<String>;
    /// `Err` when the runtime gave no clear answer, which is not absence.
    fn exists_locally(&self, image: &str) -> Result<bool>;
    /// The base image stands in for a `LayerBuildFailed`; any other error ends the start.
    fn build(&self, tag: &str, base_id: &str, layers: &[AgentSandboxLayer]) -> Result<()>;
}

fn ensure_layered(
    builder: &impl ImageBuilder,
    base: &str,
    layers: &[AgentSandboxLayer],
    on_build: &dyn Fn(bool),
) -> Result<LayeredImage> {
    let base_id = builder.image_id(base)?;
    let tag = layered_tag(&base_id, layers);
    let error = if builder.exists_locally(&tag)? {
        None
    } else {
        on_build(true);
        let built = builder.build(&tag, &base_id, layers);
        on_build(false);
        match built {
            Ok(()) => None,
            Err(DockerError::LayerBuildFailed(error)) => Some(error),
            Err(error) => return Err(error),
        }
    };
    if error.is_some() {
        // Every fallback needs a usable runtime and the exact inspected image, including
        // refusals whose ONBUILD inspection or save could not read that image.
        builder.image_id(&base_id)?;
    }
    Ok(LayeredImage {
        // The reference inspected above can move or disappear while the build runs. A
        // fallback must create from that same inspected image, not resolve the name again.
        image: if error.is_some() { base_id } else { tag },
        error,
    })
}

/// Keyed on the base image's ID, so a newer base under the same name builds again.
fn layered_tag(base_id: &str, layers: &[AgentSandboxLayer]) -> String {
    let short = |digest: &str| -> String {
        let hex = digest.trim();
        hex.strip_prefix("sha256:")
            .unwrap_or(hex)
            .chars()
            .take(12)
            .collect()
    };
    let hash = aoe_plugin_api::PluginManifest::hash_bytes(instructions(layers).as_bytes());
    format!("aoe-sandbox:{}-{}", short(base_id), short(&hash))
}

fn dockerfile(base: &str, layers: &[AgentSandboxLayer]) -> String {
    format!("FROM {base}\n{}", instructions(layers))
}

/// Safe to join because the manifest refuses control characters everywhere, and quotes and
/// backslashes in `env`.
fn instructions(layers: &[AgentSandboxLayer]) -> String {
    let mut out = String::new();
    for layer in layers {
        if !layer.env.is_empty() {
            out.push_str("ENV");
            for (key, value) in &layer.env {
                out.push_str(&format!(" {key}=\"{value}\""));
            }
            out.push('\n');
        }
        for argv in &layer.run {
            out.push_str(&format!("RUN {}\n", serde_json::json!(argv)));
        }
    }
    out
}

struct RuntimeBuilder<'a> {
    runtime: &'a ContainerRuntime,
    cancel: &'a CancellationToken,
}

#[derive(PartialEq, Eq)]
enum ImageRuntime {
    Docker,
    PodmanService,
    PodmanClient,
}

impl ImageBuilder for RuntimeBuilder<'_> {
    fn image_id(&self, image: &str) -> Result<String> {
        inspect_image(
            &self.runtime.base,
            &["--format", "{{.Id}}"],
            image,
            self.cancel,
        )
    }

    fn exists_locally(&self, image: &str) -> Result<bool> {
        image_exists(&self.runtime.base, image, self.cancel)
    }

    /// Joins this process's running build of `tag`, or starts one.
    fn build(&self, tag: &str, base_id: &str, layers: &[AgentSandboxLayer]) -> Result<()> {
        let runtime = ContainerRuntime {
            base: self.runtime.base.clone(),
            kind: self.runtime.kind,
        };
        let (built, base_id) = (tag.to_owned(), base_id.to_owned());
        let layers = layers.to_vec();
        image_pull::join_with(self.runtime.build_key(tag), move |flight| {
            let builder = RuntimeBuilder {
                runtime: &runtime,
                cancel: flight.kill,
            };
            // Another build may have ended between the caller's check and this one's start.
            if builder.exists_locally(&built)? {
                return Ok(());
            }
            builder.run_build(&built, &base_id, &layers)
        })
        .wait(self.cancel)
    }
}

impl RuntimeBuilder<'_> {
    /// Docker's builder that sees this host's images, named after the current context. Another
    /// one the user selected may keep its own image store, without the pinned base.
    fn context_builder(&self) -> Option<String> {
        if self.runtime.kind != RuntimeKind::Docker {
            return None;
        }
        let base = &self.runtime.base;
        let mut cmd = base.command();
        cmd.args(["context", "show"]);
        let output = base
            .probe_output_until_cancelled(&mut cmd, self.cancel)
            .ok()
            .filter(|output| output.status.success())?;
        let name = String::from_utf8_lossy(&output.stdout).trim().to_owned();
        (!name.is_empty()).then_some(name)
    }

    /// Remote Podman clients do not accept `--cgroup-manager`.
    fn use_cgroupfs(&self) -> bool {
        let (format, expected): (&str, &[u8]) = if self.runtime.kind == RuntimeKind::Podman {
            ("{{.Host.ServiceIsRemote}}", b"false")
        } else {
            (
                "{{.Host.ServiceIsRemote}} {{.Host.Security.Rootless}}",
                b"false true",
            )
        };
        let base = &self.runtime.base;
        let mut cmd = base.command();
        cmd.args(["info", "--format", format]);
        base.probe_output_until_cancelled(&mut cmd, self.cancel)
            .is_ok_and(|output| output.status.success() && output.stdout.trim_ascii() == expected)
    }

    /// Why no layers are built on this base image. `Err` only when the start has to end.
    fn refusal(
        &self,
        base_id: &str,
        runtime: Result<ImageRuntime>,
    ) -> Result<Option<(SandboxImageError, String)>> {
        let has_onbuild = runtime.and_then(|runtime| {
            if runtime != ImageRuntime::Docker {
                return self.saved_onbuild(base_id);
            }
            let inspect = inspect_image(&self.runtime.base, &[], base_id, self.cancel)?;
            serde_json::from_str(&inspect)
                .ok()
                .and_then(|images: serde_json::Value| has_onbuild(images.get(0)?.get("Config")?))
                .ok_or_else(|| other_error("unreadable image data"))
        });
        Ok(match has_onbuild {
            Ok(false) => None,
            Ok(true) => Some((
                SandboxImageError::BaseImageOnbuild,
                "the base image declares ONBUILD steps".to_owned(),
            )),
            Err(error @ DockerError::Cancelled(_)) => return Err(error),
            Err(error) => Some((
                SandboxImageError::BuildFailed,
                format!("could not tell whether the base image declares ONBUILD steps: {error}"),
            )),
        })
    }

    fn image_runtime(&self) -> Result<ImageRuntime> {
        if self.runtime.kind == RuntimeKind::Podman {
            return Ok(ImageRuntime::PodmanClient);
        }
        let base = &self.runtime.base;
        let mut cmd = base.command();
        cmd.arg("version");
        let output = base.probe_output_until_cancelled(&mut cmd, self.cancel)?;
        if !output.status.success() {
            let stderr = tail(&output.stderr);
            return Err(other_error(format!("docker version failed: {stderr}")));
        }
        let stdout = String::from_utf8_lossy(&output.stdout);
        let mut client_lines = stdout
            .lines()
            .map(str::trim)
            .take_while(|line| !line.starts_with("Server:"));
        let podman_client = match client_lines
            .clone()
            .find_map(|line| line.strip_prefix("Client:"))
        {
            Some(name) => name.trim() == "Podman Engine",
            // Local Podman 3 has no Client header and spells it `API Version:`.
            None => client_lines.any(|line| line.starts_with("API Version:")),
        };
        Ok(if podman_client {
            ImageRuntime::PodmanClient
        } else if stdout.contains("Podman") || stdout.contains("API Version:") {
            ImageRuntime::PodmanService
        } else {
            ImageRuntime::Docker
        })
    }

    /// Podman reports ONBUILD steps nowhere but in the config of a saved image. An image ID
    /// names one config, so this process saves each base image once; concurrent builds share it.
    fn saved_onbuild(&self, base_id: &str) -> Result<bool> {
        static KNOWN: LazyLock<Mutex<HashMap<String, bool>>> = LazyLock::new(Default::default);
        let known = || KNOWN.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(answer) = known().get(base_id) {
            return Ok(*answer);
        }
        let runtime = ContainerRuntime {
            base: self.runtime.base.clone(),
            kind: self.runtime.kind,
        };
        let key = image_pull::PullKey {
            operation: image_pull::Operation::Save,
            ..runtime.build_key(base_id)
        };
        let id = base_id.to_owned();
        image_pull::join_with(key, move |flight| {
            let builder = RuntimeBuilder {
                runtime: &runtime,
                cancel: flight.kill,
            };
            let answer = builder.save_and_read_onbuild(&id)?;
            known().insert(id, answer);
            Ok(())
        })
        .wait(self.cancel)?;
        let answer = known().get(base_id).copied();
        answer.ok_or_else(|| other_error("no answer from the image save"))
    }

    /// The image can be many GB, so its archive is read from a pipe. Podman still
    /// buffers one layer at a time on disk.
    fn save_and_read_onbuild(&self, base_id: &str) -> Result<bool> {
        let (archive, writer) = std::io::pipe()?;
        // A file, so a chatty save can't block on it.
        let mut stderr = tempfile::tempfile()?;
        let base = &self.runtime.base;
        let mut cmd = base.command();
        cmd.arg("save");
        // The default, but Docker's CLI refuses the flag. An OCI archive would lose the steps.
        if self.runtime.kind == RuntimeKind::Podman {
            cmd.args(["--format", "docker-archive"]);
        }
        cmd.arg(base_id)
            .stdin(std::process::Stdio::null())
            .stdout(writer)
            .stderr(stderr.try_clone()?);
        // On its own thread, so a timeout or cancel ends the save while a read blocks.
        let (sender, config) = std::sync::mpsc::channel();
        std::thread::spawn(move || sender.send(archived_config(archive)));
        tracing::info!(target: "containers.image", runtime = %base.name, base = %base_id, "saving the base image to read its ONBUILD steps");
        let status = crate::process::run_status_with_timeout_process_group(
            &mut cmd,
            SAVE_TIMEOUT,
            Some(self.cancel),
        )?;
        // It holds the pipe's other write end.
        drop(cmd);
        if self.cancel.is_cancelled() {
            return Err(DockerError::Cancelled(format!("save of {base_id}")));
        }
        let failed = |reason: String| other_error(format!("image save {reason}"));
        let status = status.ok_or_else(|| failed("timed out".into()))?;
        if !status.success() {
            let mut output = Vec::new();
            stderr.rewind()?;
            stderr.read_to_end(&mut output)?;
            return Err(failed(format!("failed: {}", tail(&output))));
        }
        config
            .recv_timeout(SAVE_READ_GRACE)
            .ok()
            .flatten()
            .and_then(|config| has_onbuild(config.get("config")?))
            .ok_or_else(|| failed("wrote no readable image config".into()))
    }

    fn run_build(&self, tag: &str, base_id: &str, layers: &[AgentSandboxLayer]) -> Result<()> {
        let runtime = self.image_runtime();
        let podman_client = matches!(&runtime, Ok(ImageRuntime::PodmanClient));
        if let Some((error, reason)) = self.refusal(base_id, runtime)? {
            tracing::warn!(target: "containers.image", runtime = %self.runtime.base.name, %tag, base = %base_id, "sandbox image layers not built: {reason}");
            return Err(DockerError::LayerBuildFailed(error));
        }
        let pinned = pin_base(&self.runtime.base, base_id, self.cancel)?;
        let base = &self.runtime.base;
        // This host's I/O trouble, such as a full disk, says nothing about the runtime.
        let host_failure = |error: std::io::Error| {
            tracing::warn!(target: "containers.image", runtime = %base.name, %tag, %error, "could not run the sandbox image build");
            DockerError::LayerBuildFailed(SandboxImageError::BuildFailed)
        };
        let stdin = match dockerfile_stdin(&dockerfile(&pinned, layers)) {
            Ok(stdin) => stdin,
            Err(error) => return Err(host_failure(error)),
        };
        let mut cmd = base.command();
        // A rootless host without a systemd user session fails under Podman's default manager.
        if podman_client && self.use_cgroupfs() {
            cmd.arg("--cgroup-manager=cgroupfs");
        }
        cmd.args(["build", "-t", tag, "-"]).stdin(stdin);
        if let Some(builder) = self.context_builder() {
            cmd.env("BUILDX_BUILDER", builder);
        }
        tracing::info!(target: "containers.image", runtime = %base.name, %tag, "building sandbox image layers");
        let output = match crate::process::run_until_cancelled_process_group_keeping_tail(
            &mut cmd,
            BUILD_TIMEOUT,
            self.cancel,
            None,
        ) {
            Ok(output) => output,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Err(DockerError::NotInstalled);
            }
            Err(error) => return Err(host_failure(error)),
        };
        if self.cancel.is_cancelled() {
            return Err(DockerError::Cancelled(format!("build of {tag}")));
        }
        let Some(output) = output else {
            tracing::warn!(target: "containers.image", runtime = %base.name, %tag, timeout_s = BUILD_TIMEOUT.as_secs(), "sandbox image build timed out; killed");
            return Err(DockerError::LayerBuildFailed(
                SandboxImageError::BuildTimedOut,
            ));
        };
        // A build can succeed without loading its image, with a non-default buildx builder.
        if output.status.success() && self.exists_locally(tag)? {
            return Ok(());
        }
        // The build's stderr carries the RUN steps' output, so only a probe can blame the runtime.
        let mut probe = base.command();
        probe.args(base.daemon_check_args);
        let probe_failure = match base.probe_output_until_cancelled(&mut probe, self.cancel) {
            Ok(probe) if probe.status.success() => None,
            Ok(probe) => Some(String::from_utf8_lossy(&probe.stderr).into_owned()),
            Err(error @ DockerError::Cancelled(_)) => return Err(error),
            Err(_) => Some(String::new()),
        };
        if let Some(probe) = probe_failure {
            return Err(build_abort(base, &probe));
        }
        tracing::warn!(
            target: "containers.image",
            runtime = %base.name,
            %tag,
            status = %output.status,
            stdout = %tail(&output.stdout),
            stderr = %tail(&output.stderr),
            "sandbox image build failed"
        );
        Err(DockerError::LayerBuildFailed(
            SandboxImageError::BuildFailed,
        ))
    }
}

/// Tags the inspected base image by its ID, so a build uses that image even if the name it was
/// found by moves on meanwhile. BuildKit takes no image ID in `FROM`. The tag stays: Docker
/// deletes an image with its last tag, and a pull can take the user's tag at any moment.
fn pin_base(base: &RuntimeBase, id: &str, cancel: &CancellationToken) -> Result<String> {
    let hex = id.strip_prefix("sha256:").unwrap_or(id);
    // `localhost/` keeps both runtimes from looking for the name in a public registry.
    let name = format!("{PINNED_BASE}:{hex}");
    let mut cmd = base.command();
    cmd.args(["tag", id, &name]);
    let failure = match base.probe_output_until_cancelled(&mut cmd, cancel) {
        Ok(output) if output.status.success() => return Ok(name),
        Ok(output) => tail(&output.stderr),
        Err(error @ (DockerError::Cancelled(_) | DockerError::NotInstalled)) => {
            return Err(error);
        }
        Err(error) => error.to_string(),
    };
    // The common fallback guard checks runtime and exact image availability.
    tracing::warn!(target: "containers.image", runtime = %base.name, base = %id, error = %failure, "could not pin the sandbox base image; layers cannot be built");
    Err(DockerError::LayerBuildFailed(
        SandboxImageError::BuildFailed,
    ))
}

fn other_error(reason: impl Into<String>) -> DockerError {
    DockerError::IoError(std::io::Error::other(reason.into()))
}

/// A file, because the child must not wait on a pipe this thread fills.
fn dockerfile_stdin(dockerfile: &str) -> std::io::Result<std::fs::File> {
    let mut stdin = tempfile::tempfile()?;
    stdin.write_all(dockerfile.as_bytes())?;
    stdin.rewind()?;
    Ok(stdin)
}

/// `image inspect` with `args`; its stdout, or the reason there is none.
fn inspect_image(
    base: &RuntimeBase,
    args: &[&str],
    image: &str,
    cancel: &CancellationToken,
) -> Result<String> {
    let mut cmd = base.command();
    cmd.args(["image", "inspect"]).args(args).arg(image);
    let output = base.probe_output_until_cancelled(&mut cmd, cancel)?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(image_probe_error(base, image, &stderr));
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

/// Whether a build on the image with this container config would run ONBUILD steps of its own.
/// `None` when that can't tell.
fn has_onbuild(config: &serde_json::Value) -> Option<bool> {
    use serde_json::Value;
    // An empty list may be omitted or null.
    match config.as_object()?.get("OnBuild") {
        None | Some(Value::Null) => Some(false),
        Some(Value::Array(steps)) => Some(!steps.is_empty()),
        Some(_) => None,
    }
}

/// The image config in a `docker-archive`. Its `manifest.json` names it, and comes last, so every
/// JSON file at the top level is kept until then.
fn archived_config(mut archive: impl Read) -> Option<serde_json::Value> {
    let mut files = HashMap::new();
    let mut left = MAX_CONFIG_BYTES;
    let mut tar = tar::Archive::new(&mut archive);
    for entry in tar.entries().ok()? {
        let mut entry = entry.ok()?;
        let name = String::from_utf8_lossy(&entry.path_bytes()).into_owned();
        if name.contains('/') || !name.ends_with(".json") {
            continue;
        }
        left = left.checked_sub(entry.size())?;
        let mut json = Vec::new();
        entry.read_to_end(&mut json).ok()?;
        files.insert(name, json);
    }
    // The writer fails if its last padding finds no reader.
    std::io::copy(&mut archive, &mut std::io::sink()).ok()?;
    let json =
        |name: &str| -> Option<serde_json::Value> { serde_json::from_slice(files.get(name)?).ok() };
    json(json("manifest.json")?.get(0)?.get("Config")?.as_str()?)
}

/// `Ok(false)` only when the runtime says it has no such image.
fn image_exists(base: &RuntimeBase, image: &str, cancel: &CancellationToken) -> Result<bool> {
    match inspect_image(base, &[], image, cancel) {
        Ok(_) => Ok(true),
        Err(DockerError::ImageNotFound(_)) => Ok(false),
        Err(error) => Err(error),
    }
}

fn image_probe_error(base: &RuntimeBase, image: &str, stderr: &str) -> DockerError {
    let lower = stderr.to_lowercase();
    // Docker's wording, then Podman's.
    let absent = ["no such image", "image not known"]
        .iter()
        .any(|marker| lower.contains(marker));
    match base.classify_probe_failure(stderr) {
        Err(DockerError::InspectFailed(_)) if absent => {
            DockerError::ImageNotFound(image.to_owned())
        }
        Err(error) => error,
        Ok(_) => DockerError::ImageNotFound(image.to_owned()),
    }
}

/// The error of a build whose runtime no longer answers, from the failed daemon check.
fn build_abort(base: &RuntimeBase, probe_stderr: &str) -> DockerError {
    base.socket_markers(probe_stderr)
        .error()
        .unwrap_or(DockerError::DaemonNotRunning)
}

fn tail(output: &[u8]) -> String {
    let text = sanitize_stderr(&String::from_utf8_lossy(output));
    let skip = text.chars().count().saturating_sub(LOGGED_OUTPUT_CHARS);
    text.chars().skip(skip).collect()
}

impl ContainerRuntime {
    /// `base` with `layers` on top, built when this host has no such image yet. A failed
    /// build gives the inspected base image ID and the reason; a cancel or an unusable
    /// runtime is an error.
    /// `on_build` hears when a build starts, or is joined, and when it ends.
    pub fn ensure_layered_image(
        &self,
        base: &str,
        layers: &[AgentSandboxLayer],
        cancel: &CancellationToken,
        on_build: &dyn Fn(bool),
    ) -> Result<LayeredImage> {
        let on_base = |error| LayeredImage {
            image: base.to_owned(),
            error,
        };
        if layers.is_empty() {
            return Ok(on_base(None));
        }
        if self.kind == RuntimeKind::AppleContainer {
            tracing::warn!(target: "containers.image", image = %base, "Apple Container cannot build sandbox image layers; using the base image");
            return Ok(on_base(Some(SandboxImageError::UnsupportedRuntime)));
        }
        ensure_layered(
            &RuntimeBuilder {
                runtime: self,
                cancel,
            },
            base,
            layers,
            on_build,
        )
    }

    /// The image [`Self::ensure_image`] would use from this host alone. Pulls nothing.
    pub fn local_image(
        &self,
        image: &str,
        automatic: bool,
        cancel: &CancellationToken,
    ) -> Result<String> {
        super::sandbox_image::local_sandbox_image(image, automatic, |image| {
            image_exists(&self.base, image, cancel)
        })
    }

    /// What [`Self::ensure_layered_image`] would do with `base` and `layers`. Builds and tags
    /// nothing.
    pub fn layered_image_status(
        &self,
        base: &str,
        layers: &[AgentSandboxLayer],
        cancel: &CancellationToken,
    ) -> Result<LayeredImageStatus> {
        if self.kind == RuntimeKind::AppleContainer {
            return Ok(LayeredImageStatus::Refused(
                "Apple Container can't build image layers".to_owned(),
            ));
        }
        let builder = RuntimeBuilder {
            runtime: self,
            cancel,
        };
        let base_id = builder.image_id(base)?;
        let tag = layered_tag(&base_id, layers);
        Ok(if builder.exists_locally(&tag)? {
            LayeredImageStatus::Built(tag)
        } else if let Some((_, reason)) = builder.refusal(&base_id, builder.image_runtime())? {
            LayeredImageStatus::Refused(reason)
        } else {
            LayeredImageStatus::Missing(tag)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    struct Fake {
        outcome: fn() -> Result<()>,
        built: RefCell<Vec<String>>,
    }

    impl ImageBuilder for Fake {
        fn image_id(&self, _: &str) -> Result<String> {
            Ok("sha256:0123456789abcdef".into())
        }
        fn exists_locally(&self, image: &str) -> Result<bool> {
            Ok(self.built.borrow().iter().any(|tag| tag == image))
        }
        fn build(&self, tag: &str, _: &str, _: &[AgentSandboxLayer]) -> Result<()> {
            assert!(!self.exists_locally(tag)?, "built twice");
            (self.outcome)()?;
            self.built.borrow_mut().push(tag.to_owned());
            Ok(())
        }
    }

    fn fake(outcome: fn() -> Result<()>) -> Fake {
        Fake {
            outcome,
            built: RefCell::default(),
        }
    }

    fn layers() -> Vec<AgentSandboxLayer> {
        vec![AgentSandboxLayer {
            run: vec![vec!["sh".into(), "-c".into(), "echo \"a\" \\ $B".into()]],
            env: [("PATH".into(), "/opt/bin:${PATH}".into())].into(),
        }]
    }

    #[test]
    fn a_built_image_is_reused_without_reporting_a_build() {
        let builder = fake(|| Ok(()));
        let reported = RefCell::new(Vec::new());
        let ensure = || {
            ensure_layered(&builder, "base", &layers(), &|building| {
                reported.borrow_mut().push(building)
            })
            .unwrap()
        };
        let first = ensure();
        assert!(first.image.starts_with("aoe-sandbox:0123456789ab-"));
        assert_eq!(ensure(), first);
        assert_eq!(*reported.borrow(), [true, false]);
    }

    #[test]
    fn only_a_failed_build_falls_back_to_the_base_image() {
        let failed = fake(|| {
            Err(DockerError::LayerBuildFailed(
                SandboxImageError::BuildFailed,
            ))
        });
        assert_eq!(
            ensure_layered(&failed, "base", &layers(), &|_| {}).unwrap(),
            LayeredImage {
                image: "sha256:0123456789abcdef".into(),
                error: Some(SandboxImageError::BuildFailed),
            }
        );
        let cancelled = fake(|| Err(DockerError::Cancelled("build".into())));
        assert!(ensure_layered(&cancelled, "base", &layers(), &|_| {}).is_err());
        let docker = RuntimeBase::DOCKER;
        assert!(matches!(
            build_abort(&docker, ""),
            DockerError::DaemonNotRunning
        ));
        let denied = "permission denied while trying to connect to the Docker daemon socket";
        assert!(matches!(
            build_abort(&docker, denied),
            DockerError::PermissionDenied
        ));
    }

    /// A `docker` in `root` that logs its calls. Builds wait for a token when the fixture
    /// installs `build-release`, and fail if `fail` exists. The base image has an ONBUILD
    /// step if `onbuild` exists.
    #[cfg(unix)]
    fn fake_docker(root: &std::path::Path) -> crate::session::test_support::EnvGuard {
        use std::os::unix::fs::PermissionsExt;
        let docker = root.join("docker");
        let script = r#"#!/bin/sh
cd "${0%/*}"
echo "$*" >> log
built=built
[ ! -e routed ] || built="built-$DOCKER_HOST-$DOCKER_TLS_VERIFY-$DOCKER_CERT_PATH"
case "$*" in
    "image inspect aoe-sandbox:"*) [ -e "$built" ] || { echo "Error: No such image" >&2; exit 1; } ;;
    "image inspect --format"*)
        if [ -e tag-failed ] && [ -e probe-error ]; then cat probe-error >&2; exit 1; fi
        case "$5" in
            base)
                [ ! -e ref-deleted ] || { echo "Error: No such image" >&2; exit 1; }
                [ ! -e ref-moved ] || { echo sha256:fedcba9876543210; exit 0; } ;;
        esac
        [ ! -e base-gone ] || { echo "Error: No such image" >&2; exit 1; }
        if [ -e base-id ]; then cat base-id; else echo sha256:0123456789abcdef; fi ;;
    "image inspect"*)
        if [ "$3" = sha256:0123456789abcdef ] && [ -e delete-base-on-onbuild ]; then
            : > base-gone
            echo "Error: No such image" >&2
            exit 1
        fi
        [ -e onbuild ] && steps='"RUN x"'; echo "[{\"Config\":{\"OnBuild\":[$steps]}}]" ;;
    version)
        [ ! -e version-output ] || cat version-output
        [ ! -e shim ] || echo "API Version: 3.4.4"
        [ ! -e down ] ;;
    save*)
        if [ -e archive ]; then cat archive; else echo junk; fi
        [ ! -e fail ] || { echo "no space" >&2; exit 1; } ;;
    tag*)
        if [ -e tag-block ]; then
            : > tag-ready
            while [ -e tag-block ]; do sleep 0.01; done
        fi
        [ ! -e delete-base-on-tag ] || : > base-gone
        [ ! -e move-ref-on-tag ] || : > ref-moved
        [ ! -e delete-ref-on-tag ] || : > ref-deleted
        [ ! -e tag-error ] || { : > tag-failed; cat tag-error >&2; exit 1; } ;;
    info) [ ! -e probe-error ] || { cat probe-error >&2; exit 1; } ;;
    "info --format {{.Host.ServiceIsRemote}} {{.Host.Security.Rootless}}") echo 'false true' ;;
    build*|"--cgroup-manager=cgroupfs build "*) cat >> log; if [ -p build-release ]; then IFS= read -r release < build-release || exit 1; fi; [ ! -e fail ] && touch "$built" ;;
esac
"#;
        std::fs::write(&docker, script).unwrap();
        std::fs::set_permissions(&docker, std::fs::Permissions::from_mode(0o755)).unwrap();
        crate::session::test_support::path_prepended(root)
    }

    #[cfg(unix)]
    #[test]
    #[serial_test::serial]
    fn a_failed_build_removes_no_image_or_tag() {
        let root = tempfile::tempdir().unwrap();
        let _path = fake_docker(root.path());
        std::fs::write(root.path().join("fail"), "").unwrap();
        let started = ContainerRuntime::docker()
            .ensure_layered_image("base", &layers(), &CancellationToken::new(), &|_| {})
            .unwrap();
        assert_eq!(started.error, Some(SandboxImageError::BuildFailed));
        let log = std::fs::read_to_string(root.path().join("log")).unwrap();
        assert!(log.contains("build -t"), "{log}");
        for removal in ["rmi", "untag", " rm ", "prune"] {
            assert!(!log.contains(removal), "{removal}: {log}");
        }
    }

    #[cfg(unix)]
    #[test]
    #[serial_test::serial]
    fn a_failed_pin_falls_back_only_while_the_runtime_is_usable() {
        let root = tempfile::tempdir().unwrap();
        let _path = fake_docker(root.path());
        std::fs::write(
            root.path().join("tag-error"),
            "image metadata store is full",
        )
        .unwrap();
        let docker = ContainerRuntime::docker();
        let reported = RefCell::new(Vec::new());
        let started = docker
            .ensure_layered_image("base", &layers(), &CancellationToken::new(), &|building| {
                reported.borrow_mut().push(building);
            })
            .unwrap();
        assert_eq!(
            started,
            LayeredImage {
                image: "sha256:0123456789abcdef".into(),
                error: Some(SandboxImageError::BuildFailed),
            }
        );
        assert_eq!(*reported.borrow(), [true, false]);
        for (stderr, denied) in [
            ("Cannot connect to the Docker daemon", false),
            (
                "permission denied while trying to connect to the Docker daemon socket",
                true,
            ),
        ] {
            std::fs::remove_file(root.path().join("tag-failed")).unwrap();
            std::fs::write(root.path().join("probe-error"), stderr).unwrap();
            let error = docker
                .ensure_layered_image("base", &layers(), &CancellationToken::new(), &|_| {})
                .unwrap_err();
            assert!(
                if denied {
                    matches!(error, DockerError::PermissionDenied)
                } else {
                    matches!(error, DockerError::DaemonNotRunning)
                },
                "{error:?}"
            );
        }
        std::fs::remove_file(root.path().join("probe-error")).unwrap();
        std::fs::write(root.path().join("delete-base-on-tag"), "").unwrap();
        let error = docker
            .ensure_layered_image("base", &layers(), &CancellationToken::new(), &|_| {})
            .unwrap_err();
        assert!(matches!(error, DockerError::ImageNotFound(_)), "{error:?}");
        for file in ["delete-base-on-tag", "base-gone"] {
            std::fs::remove_file(root.path().join(file)).unwrap();
        }
        std::fs::write(root.path().join("tag-block"), "").unwrap();
        let cancel = CancellationToken::new();
        let waiting = cancel.clone();
        let start = std::thread::spawn(move || {
            ContainerRuntime::docker().ensure_layered_image("base", &layers(), &waiting, &|_| {})
        });
        let ready = root.path().join("tag-ready");
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while !ready.exists() && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        cancel.cancel();
        let error = start.join().unwrap().unwrap_err();
        assert!(ready.exists(), "the tag write was not reached: {error:?}");
        assert!(matches!(error, DockerError::Cancelled(_)), "{error:?}");
        let log = std::fs::read_to_string(root.path().join("log")).unwrap();
        assert!(log.contains("tag sha256:0123456789abcdef"), "{log}");
        assert!(!log.lines().any(|line| line.starts_with("build")), "{log}");
    }

    #[cfg(unix)]
    #[test]
    #[serial_test::serial]
    fn a_failed_pin_falls_back_to_the_inspected_id_when_its_reference_changes() {
        let root = tempfile::tempdir().unwrap();
        let _path = fake_docker(root.path());
        std::fs::write(
            root.path().join("tag-error"),
            "image metadata store is full",
        )
        .unwrap();
        let docker = ContainerRuntime::docker();
        let cancel = CancellationToken::new();
        let builder = RuntimeBuilder {
            runtime: &docker,
            cancel: &cancel,
        };
        for (mutation, state) in [
            ("move-ref-on-tag", "ref-moved"),
            ("delete-ref-on-tag", "ref-deleted"),
        ] {
            std::fs::write(root.path().join(mutation), "").unwrap();
            let started = docker
                .ensure_layered_image("base", &layers(), &cancel, &|_| {})
                .unwrap();
            assert_eq!(started.error, Some(SandboxImageError::BuildFailed));
            assert_eq!(started.image, "sha256:0123456789abcdef");
            assert_eq!(
                builder.image_id(&started.image).unwrap(),
                "sha256:0123456789abcdef"
            );
            if mutation == "move-ref-on-tag" {
                assert_eq!(builder.image_id("base").unwrap(), "sha256:fedcba9876543210");
            } else {
                assert!(matches!(
                    builder.image_id("base"),
                    Err(DockerError::ImageNotFound(_))
                ));
            }
            for file in [mutation, state] {
                std::fs::remove_file(root.path().join(file)).unwrap();
            }
        }
    }

    #[cfg(unix)]
    #[test]
    #[serial_test::serial]
    fn a_base_deleted_during_onbuild_inspection_is_not_a_fallback() {
        let root = tempfile::tempdir().unwrap();
        let _path = fake_docker(root.path());
        std::fs::write(root.path().join("delete-base-on-onbuild"), "").unwrap();
        let error = ContainerRuntime::docker()
            .ensure_layered_image("base", &layers(), &CancellationToken::new(), &|_| {})
            .unwrap_err();
        assert!(
            matches!(&error, DockerError::ImageNotFound(id) if id == "sha256:0123456789abcdef"),
            "{error:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    #[serial_test::serial]
    fn the_status_and_the_start_refuse_the_same_base_image() {
        let root = tempfile::tempdir().unwrap();
        let _path = fake_docker(root.path());
        let docker = ContainerRuntime::docker();
        let status = || {
            docker
                .layered_image_status("base", &layers(), &CancellationToken::new())
                .unwrap()
        };
        assert!(matches!(status(), LayeredImageStatus::Missing(_)));
        std::fs::write(root.path().join("onbuild"), "").unwrap();
        assert!(matches!(status(), LayeredImageStatus::Refused(_)));
        let started = docker
            .ensure_layered_image("base", &layers(), &CancellationToken::new(), &|_| {})
            .unwrap();
        assert_eq!(started.error, Some(SandboxImageError::BaseImageOnbuild));
        let log = std::fs::read_to_string(root.path().join("log")).unwrap();
        assert!(!log.contains("tag ") && !log.contains("build"), "{log}");
    }

    /// Keep both FIFO ends open until every caller has returned, including builders that
    /// open their reader after release. Drop releases both possible flights on unwind.
    #[cfg(unix)]
    struct BuildRelease {
        gate: std::fs::File,
        released: bool,
        cancel: CancellationToken,
        results: std::sync::mpsc::Receiver<Result<LayeredImage>>,
        remaining: usize,
    }

    #[cfg(unix)]
    impl BuildRelease {
        fn new(
            root: &std::path::Path,
            results: std::sync::mpsc::Receiver<Result<LayeredImage>>,
        ) -> Self {
            let path = root.join("build-release");
            nix::unistd::mkfifo(
                &path,
                nix::sys::stat::Mode::S_IRUSR | nix::sys::stat::Mode::S_IWUSR,
            )
            .unwrap();
            Self {
                gate: std::fs::OpenOptions::new()
                    .read(true)
                    .write(true)
                    .open(path)
                    .unwrap(),
                released: false,
                cancel: CancellationToken::new(),
                results,
                remaining: 2,
            }
        }

        fn result(
            &mut self,
            deadline: std::time::Instant,
        ) -> std::result::Result<Result<LayeredImage>, std::sync::mpsc::RecvTimeoutError> {
            let result = self
                .results
                .recv_timeout(deadline.saturating_duration_since(std::time::Instant::now()));
            if result.is_ok() {
                self.remaining -= 1;
            } else {
                self.cancel.cancel();
            }
            result
        }

        fn release(&mut self) -> std::io::Result<()> {
            use std::io::Write;
            if !self.released {
                self.gate.write_all(b"go\ngo\n")?;
                self.released = true;
            }
            Ok(())
        }
    }

    #[cfg(unix)]
    impl Drop for BuildRelease {
        fn drop(&mut self) {
            _ = self.release();
            self.cancel.cancel();
            let deadline = std::time::Instant::now() + Duration::from_secs(10);
            while self.remaining > 0 {
                if self.result(deadline).is_err() {
                    break;
                }
            }
        }
    }

    #[cfg(unix)]
    #[test]
    #[serial_test::serial]
    fn concurrent_starts_share_one_build_on_the_inspected_image() {
        use crate::containers::container_interface::EnvEntry;

        let _env = crate::session::test_support::EnvGuard::unset(&[
            "DOCKER_HOST",
            "DOCKER_TLS_VERIFY",
            "DOCKER_CERT_PATH",
        ]);
        let inherit = |key: &str, value: &str| EnvEntry::Inherit {
            key: key.into(),
            value: value.into(),
        };
        let entries = [
            inherit("DOCKER_HOST", "engine-a"),
            inherit("DOCKER_TLS_VERIFY", "verify-a"),
            inherit("DOCKER_CERT_PATH", "cert-a"),
        ];
        for (changed, duplicate, other_store) in [
            (None, false, "built-engine-a-verify-a-cert-a"),
            (None, true, "built-engine-a-verify-a-cert-a"),
            (
                Some((0, "engine-b")),
                false,
                "built-engine-b-verify-a-cert-a",
            ),
            (
                Some((1, "verify-b")),
                false,
                "built-engine-a-verify-b-cert-a",
            ),
            (Some((2, "cert-b")), false, "built-engine-a-verify-a-cert-b"),
        ] {
            let root = tempfile::tempdir().unwrap();
            let _path = fake_docker(root.path());
            // Each fake endpoint has its own image store, just like the real engines.
            std::fs::write(root.path().join("routed"), "").unwrap();
            let mut other = entries.to_vec();
            if let Some((index, value)) = changed {
                other[index] = inherit(entries[index].key(), value);
            }
            other.reverse();
            if duplicate {
                other.push(inherit("DOCKER_HOST", "ignored-engine"));
                other.push(EnvEntry::Literal {
                    key: "DOCKER_TLS_VERIFY".into(),
                    value: "ignored-verify".into(),
                });
            }
            let first = ContainerRuntime::docker().for_create(&entries);
            let second = ContainerRuntime::docker().for_create(&other);
            let tag = layered_tag("sha256:0123456789abcdef", &layers());
            let keys = [first.build_key(&tag), second.build_key(&tag)];
            let (done, results) = std::sync::mpsc::channel();
            let mut release = BuildRelease::new(root.path(), results);
            for runtime in [first, second] {
                let done = done.clone();
                let cancel = release.cancel.clone();
                std::thread::spawn(move || {
                    let result =
                        runtime.ensure_layered_image("base:latest", &layers(), &cancel, &|_| {});
                    _ = done.send(result);
                });
            }
            drop(done);
            let expected_waiters = if changed.is_some() { 1 } else { 2 };
            let clock = tokio::runtime::Builder::new_current_thread()
                .enable_time()
                .build()
                .unwrap();
            let joined = clock.block_on(async {
                tokio::time::timeout(Duration::from_secs(10), async {
                    for key in &keys {
                        image_pull::wait_for_waiters_for_test(key, expected_waiters).await;
                    }
                })
                .await
                .is_ok()
            });
            // Release every possible flight even when routing prevented the expected join.
            // Result delivery has its own bound; never join a potentially stuck caller.
            release.release().unwrap();
            let deadline = std::time::Instant::now() + Duration::from_secs(10);
            let outcomes = [release.result(deadline), release.result(deadline)];
            for outcome in outcomes {
                let result =
                    outcome.expect("layered-image caller did not finish after releasing the build");
                assert_eq!(result.unwrap().error, None);
            }
            let log = std::fs::read_to_string(root.path().join("log")).unwrap();
            assert!(joined, "changed={changed:?}, duplicate={duplicate}: {log}");
            assert_eq!(keys[0] == keys[1], changed.is_none(), "{log}");
            let pinned = "localhost/aoe-sandbox-base:0123456789abcdef";
            assert!(
                log.contains(&format!("tag sha256:0123456789abcdef {pinned}\n")),
                "{log}"
            );
            let expected_builds = if changed.is_some() { 2 } else { 1 };
            assert_eq!(log.matches("build -t").count(), expected_builds, "{log}");
            assert!(log.contains(&format!("FROM {pinned}\n")), "{log}");
            assert!(
                root.path().join("built-engine-a-verify-a-cert-a").exists(),
                "{log}"
            );
            assert!(root.path().join(other_store).exists(), "{log}");
        }
    }

    #[test]
    fn a_missing_image_is_told_apart_from_a_failed_inspect() {
        for (base, stderr) in [
            (RuntimeBase::DOCKER, "Error: No such image: base"),
            (RuntimeBase::PODMAN, "Error: base: image not known"),
        ] {
            assert!(
                matches!(
                    image_probe_error(&base, "base", stderr),
                    DockerError::ImageNotFound(_)
                ),
                "{stderr}"
            );
        }
        assert!(matches!(
            image_probe_error(&RuntimeBase::DOCKER, "base", "Error: i/o timeout"),
            DockerError::InspectFailed(_)
        ));
    }

    #[test]
    fn a_cut_off_archive_has_no_config() {
        let mut tar = tar::Builder::new(Vec::new());
        let layer = [b'x'; 2000];
        for (name, data) in [
            ("layer.tar", &layer[..]),
            ("abc.json", br#"{"config":{"OnBuild":["RUN x"]}}"#),
            ("manifest.json", br#"[{"Config":"abc.json"}]"#),
        ] {
            let mut header = tar::Header::new_gnu();
            header.set_size(data.len() as u64);
            tar.append_data(&mut header, name, data).unwrap();
        }
        let archive = tar.into_inner().unwrap();
        let config = archived_config(&archive[..]).unwrap();
        assert_eq!(has_onbuild(&config["config"]), Some(true));
        // Inside the layer, then before and inside `manifest.json`.
        for cut in [1000, 3584, 4100] {
            assert_eq!(archived_config(&archive[..cut]), None, "{cut}");
        }
    }

    #[cfg(unix)]
    #[test]
    #[serial_test::serial]
    fn docker_inspect_is_not_trusted_when_podman_or_nothing_answers() {
        let root = tempfile::tempdir().unwrap();
        let _path = fake_docker(root.path());
        let cancel = CancellationToken::new();
        for (file, reason) in [("shim", "image save"), ("down", "docker version failed")] {
            std::fs::write(root.path().join(file), "").unwrap();
            let status = ContainerRuntime::docker()
                .layered_image_status("base", &layers(), &cancel)
                .unwrap();
            assert!(
                matches!(&status, LayeredImageStatus::Refused(why) if why.contains(reason)),
                "{status:?}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    #[serial_test::serial]
    fn only_the_local_rootless_podman_shim_gets_cgroupfs_in_docker_mode() {
        for (base_id, version, prefix) in [
            (
                "sha256:9c5ae2e0d001",
                "Client: Podman Engine\nVersion: 5.4.2\nAPI Version: 5.4.2\n",
                "--cgroup-manager=cgroupfs ",
            ),
            (
                "sha256:9c5ae2e0d002",
                "Client: Docker Engine\nAPI Version: 1.41\n\nServer: Podman Engine\n",
                "",
            ),
        ] {
            let root = tempfile::tempdir().unwrap();
            let _path = fake_docker(root.path());
            std::fs::write(root.path().join("version-output"), version).unwrap();
            std::fs::write(root.path().join("base-id"), base_id).unwrap();
            let mut archive = tar::Builder::new(Vec::new());
            for (name, data) in [
                ("config.json", &br#"{"config":{}}"#[..]),
                ("manifest.json", &br#"[{"Config":"config.json"}]"#[..]),
            ] {
                let mut header = tar::Header::new_gnu();
                header.set_size(data.len() as u64);
                archive.append_data(&mut header, name, data).unwrap();
            }
            std::fs::write(root.path().join("archive"), archive.into_inner().unwrap()).unwrap();

            let started = ContainerRuntime::docker()
                .ensure_layered_image("base", &layers(), &CancellationToken::new(), &|_| {})
                .unwrap();
            assert_eq!(started.error, None);
            let log = std::fs::read_to_string(root.path().join("log")).unwrap();
            let expected = format!("{prefix}build -t {} -", started.image);
            assert!(log.lines().any(|line| line == expected), "{log}");
            assert!(log.lines().any(|line| line.starts_with("save ")), "{log}");
        }
    }

    #[cfg(unix)]
    #[test]
    #[serial_test::serial]
    fn a_podman_base_image_that_cannot_be_read_gets_no_layers() {
        let root = tempfile::tempdir().unwrap();
        let _path = fake_docker(root.path());
        std::fs::rename(root.path().join("docker"), root.path().join("podman")).unwrap();
        let podman = ContainerRuntime::podman();
        // The fake's `save` writes no archive, and fails once `fail` exists.
        for reason in ["no readable image config", "save failed: no space"] {
            let status = podman
                .layered_image_status("base", &layers(), &CancellationToken::new())
                .unwrap();
            assert!(
                matches!(&status, LayeredImageStatus::Refused(why) if why.contains(reason)),
                "{status:?}"
            );
            let started = podman
                .ensure_layered_image("base", &layers(), &CancellationToken::new(), &|_| {})
                .unwrap();
            assert_eq!(started.error, Some(SandboxImageError::BuildFailed));
            std::fs::write(root.path().join("fail"), "").unwrap();
        }
        let log = std::fs::read_to_string(root.path().join("log")).unwrap();
        assert!(!log.contains("tag ") && !log.contains("build"), "{log}");
    }

    #[test]
    fn arguments_stay_inside_one_exec_form_instruction() {
        assert_eq!(
            dockerfile("base", &layers()),
            "FROM base\nENV PATH=\"/opt/bin:${PATH}\"\nRUN [\"sh\",\"-c\",\"echo \\\"a\\\" \\\\ $B\"]\n"
        );
    }
}
