//! Prompt attachment validation, and the files an agent cannot take inline.

use std::path::Path;

use axum::http::StatusCode;

use crate::acp::event_store::AttachmentBlob;
use crate::acp::protocol::PromptAttachmentUpload;
use crate::daemon::PromptAttachmentKind;
use crate::server::api::sessions::inspect_sandbox;
use crate::server::AppState;
use crate::session::attached_files::{self, SavedFiles};
use crate::session::{AnchoredDir, Instance};

pub(crate) const MAX_ATTACHMENTS: usize = 8;
const MAX_ATTACHMENT_BYTES: usize = attached_files::MAX_BYTES;
pub(crate) const MAX_TOTAL_ATTACHMENT_BYTES: usize = 20 * 1024 * 1024;

/// MIME types per kind that go inline and a browser may show. SVG is excluded (scriptable XML).
fn mime_allowed(kind: PromptAttachmentKind, mime: &str) -> bool {
    match kind {
        PromptAttachmentKind::Image => {
            matches!(
                mime,
                "image/png" | "image/jpeg" | "image/gif" | "image/webp"
            )
        }
        PromptAttachmentKind::Audio => matches!(
            mime,
            "audio/mpeg" | "audio/wav" | "audio/x-wav" | "audio/webm" | "audio/ogg" | "audio/mp4"
        ),
        PromptAttachmentKind::Resource => matches!(
            mime,
            "text/plain" | "text/markdown" | "application/json" | "application/pdf"
        ),
    }
}

/// Whether an agent with these capabilities gets `att` inline. Otherwise it gets a path.
pub(crate) fn goes_inline(
    att: &AttachmentBlob,
    (image, audio, embedded): (bool, bool, bool),
) -> bool {
    let agent_takes = match att.kind {
        PromptAttachmentKind::Image => image,
        PromptAttachmentKind::Audio => audio,
        PromptAttachmentKind::Resource => embedded,
    };
    agent_takes && mime_allowed(att.kind, &att.mime_type)
}

/// Saves `files` where the Session's agent can read them, also in its Sandbox.
pub(crate) fn save_attachments(
    instance: &Instance,
    files: &[AttachmentBlob],
) -> anyhow::Result<SavedFiles> {
    let project = Path::new(&instance.project_path);
    let worktree = AnchoredDir::open_traversal(&project.canonicalize()?)?;
    if !instance.is_sandboxed() {
        return attached_files::save(worktree, project.into(), &instance.id, files);
    }
    let sandbox = inspect_sandbox(instance, false).map_err(anyhow::Error::msg)?;
    let info = instance.sandbox_info.as_ref();
    if let Some(mounted) = info.and_then(|info| info.workspace_root_identity) {
        // The container keeps the folder it was made with, whatever is at that path now.
        let same = worktree.directory_identity()? == mounted;
        anyhow::ensure!(same, "the Sandbox has another folder than this one");
    }
    let agent_root = instance.container_workdir().into();
    let saved = attached_files::save(worktree, agent_root, &instance.id, files)?;
    for (_, host, agent) in saved.places() {
        let shared = sandbox.host_path(&agent, false);
        let shared = shared.and_then(|path| path.canonicalize().ok());
        let path = agent.display();
        anyhow::ensure!(
            shared == Some(host),
            "the Sandbox has something else at {path}"
        );
    }
    Ok(saved)
}

/// `mime` if a browser may show it under the dashboard's origin. Everything else is a download.
pub(super) fn viewable_mime(mime: &str) -> Option<&str> {
    use PromptAttachmentKind::{Audio, Image, Resource};
    [Image, Audio, Resource]
        .into_iter()
        .any(|kind| mime_allowed(kind, mime))
        .then_some(mime)
}

/// The raster image MIME type the magic bytes identify.
pub(crate) fn sniff_image_mime(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(&[0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A]) {
        Some("image/png")
    } else if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        Some("image/jpeg")
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        Some("image/gif")
    } else if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        Some("image/webp")
    } else {
        None
    }
}

fn attachment_too_large() -> (StatusCode, String) {
    (
        StatusCode::PAYLOAD_TOO_LARGE,
        format!(
            "attachment exceeds {} MiB limit",
            MAX_ATTACHMENT_BYTES / (1024 * 1024)
        ),
    )
}

fn bad_request(message: impl Into<String>) -> (StatusCode, String) {
    (StatusCode::BAD_REQUEST, message.into())
}

/// Decode and validate uploads before the prompt is published, so a rejected
/// prompt never leaves a half-rendered attachment in the transcript.
pub(crate) fn validate_attachments(
    state: &AppState,
    session_id: &str,
    uploads: &[PromptAttachmentUpload],
) -> Result<Vec<AttachmentBlob>, (StatusCode, String)> {
    use base64::Engine as _;
    if uploads.is_empty() {
        return Ok(Vec::new());
    }
    if uploads.len() > MAX_ATTACHMENTS {
        return Err(bad_request(format!(
            "too many attachments (max {MAX_ATTACHMENTS})"
        )));
    }
    let store = &state.acp_event_store;
    if store.latest_prompt_capabilities(session_id).is_none() {
        return Err((
            StatusCode::CONFLICT,
            "agent capabilities not known yet; cannot accept attachments".to_string(),
        ));
    }

    let mut blobs = Vec::with_capacity(uploads.len());
    let mut total = 0usize;
    for up in uploads {
        // An image or audio file that no browser may show is a plain file to every Client.
        let kind = if mime_allowed(up.kind, &up.mime_type) {
            up.kind
        } else {
            PromptAttachmentKind::Resource
        };
        // Bail before decoding so a huge payload cannot force a large
        // allocation; +4 covers base64 padding.
        if up.data.len() > MAX_ATTACHMENT_BYTES / 3 * 4 + 4 {
            return Err(attachment_too_large());
        }
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(up.data.as_bytes())
            .map_err(|_| bad_request("attachment is not valid base64"))?;
        if bytes.is_empty() {
            return Err(bad_request("empty attachment"));
        }
        if bytes.len() > MAX_ATTACHMENT_BYTES {
            return Err(attachment_too_large());
        }
        if kind == PromptAttachmentKind::Image {
            let Some(sniffed_mime) = sniff_image_mime(&bytes) else {
                return Err(bad_request("attachment bytes are not a supported image"));
            };
            if sniffed_mime != up.mime_type {
                return Err(bad_request(
                    "attachment MIME does not match declared content-type",
                ));
            }
        }
        total += bytes.len();
        if total > MAX_TOTAL_ATTACHMENT_BYTES {
            return Err((
                StatusCode::PAYLOAD_TOO_LARGE,
                format!(
                    "attachments exceed {} MiB total limit",
                    MAX_TOTAL_ATTACHMENT_BYTES / (1024 * 1024)
                ),
            ));
        }
        blobs.push(AttachmentBlob {
            id: uuid::Uuid::new_v4().to_string(),
            kind,
            mime_type: up.mime_type.clone(),
            name: up.name.clone(),
            data: bytes,
        });
    }
    Ok(blobs)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(mime_type: &str) -> AttachmentBlob {
        AttachmentBlob {
            id: "id".into(),
            kind: PromptAttachmentKind::Resource,
            mime_type: mime_type.into(),
            name: Some("a.zip".into()),
            data: b"zip".to_vec(),
        }
    }

    #[test]
    fn a_sandboxed_agent_gets_a_path_it_can_read() {
        use crate::containers::container_interface::{InspectedContainer, VolumeMount};
        use crate::server::api::sessions::INSPECT_HOOK;
        let (repo, other) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let mut instance = Instance::new("s", repo.path().to_str().unwrap());
        let sandbox = serde_json::json!({
            "enabled": true, "container_id": "box", "image": "", "container_name": "",
            "container_workdir": "/workspace/repo",
        });
        instance.sandbox_info = serde_json::from_value(sandbox).unwrap();
        let mount = |host: &tempfile::TempDir, container: &str| VolumeMount {
            host_path: host.path().to_string_lossy().into_owned(),
            container_path: container.into(),
            read_only: false,
        };
        let mut container = InspectedContainer {
            id: "box".into(),
            running: true,
            runtime_handler: None,
            bind_mounts: vec![mount(&repo, "/workspace/repo")],
            ordinary_mounts: vec![],
            opaque_mounts: vec![],
        };
        let save = |instance: &Instance, container: &InspectedContainer| {
            let container = container.clone();
            INSPECT_HOOK.set(Some(Box::new(move |_| Some(container.clone()))));
            let saved = save_attachments(instance, &[file("application/zip")]);
            INSPECT_HOOK.take();
            Some(saved.ok()?.places().next()?.2)
        };
        let mut made_with = |folder: &tempfile::TempDir| {
            let folder = AnchoredDir::open(&folder.path().canonicalize().unwrap()).unwrap();
            let info = instance.sandbox_info.as_mut().unwrap();
            info.workspace_root_identity = Some(folder.directory_identity().unwrap());
            instance.clone()
        };
        let (instance, replaced) = (made_with(&repo), made_with(&other));
        let path = "/workspace/repo/.aoe-attachments/1/a.zip";
        assert_eq!(save(&instance, &container), Some(path.into()));
        assert_eq!(save(&replaced, &container), None);
        // A second mount of the checkout is not where the agent works.
        let hiding = mount(&other, "/workspace/repo/.aoe-attachments");
        let mirror = mount(&repo, "/mirror");
        container.bind_mounts.extend([hiding, mirror]);
        assert_eq!(save(&instance, &container), None);
    }

    #[test]
    fn attachment_mime_gates_allow_listed_kinds_and_sniffed_images() {
        for (mime, agent_takes_files, inline) in [
            ("application/pdf", true, true),
            ("application/pdf", false, false),
            ("application/zip", true, false),
        ] {
            let capabilities = (true, true, agent_takes_files);
            assert_eq!(goes_inline(&file(mime), capabilities), inline, "{mime}");
        }
        assert!(mime_allowed(PromptAttachmentKind::Image, "image/png"));
        assert!(mime_allowed(PromptAttachmentKind::Image, "image/webp"));
        assert!(!mime_allowed(PromptAttachmentKind::Image, "image/svg+xml"));
        assert!(!mime_allowed(PromptAttachmentKind::Image, "audio/mpeg"));
        assert!(mime_allowed(PromptAttachmentKind::Audio, "audio/mpeg"));
        assert!(mime_allowed(
            PromptAttachmentKind::Resource,
            "application/pdf"
        ));
        assert!(!mime_allowed(PromptAttachmentKind::Resource, "text/html"));
        let mut webp = b"RIFF".to_vec();
        webp.extend_from_slice(&[0, 0, 0, 0]);
        webp.extend_from_slice(b"WEBP");
        let cases: [(&[u8], Option<&str>); 6] = [
            (
                &[0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A],
                Some("image/png"),
            ),
            (&[0xFF, 0xD8, 0xFF, 0xE0], Some("image/jpeg")),
            (b"GIF89a.....", Some("image/gif")),
            (&webp, Some("image/webp")),
            (b"<svg>not an image</svg>", None),
            (b"", None),
        ];
        for (bytes, expected) in cases {
            assert_eq!(sniff_image_mime(bytes), expected, "{bytes:?}");
        }
    }
}
