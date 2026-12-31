//! External plugin install / update / uninstall, exercised in-process against
//! the library with an isolated app dir. Hermetic: GitHub sources clone a local
//! bare repo via `AOE_GITHUB_CLONE_BASE` and release assets come from a local
//! axum fixture via `AOE_UPDATE_API_BASE`. Never touches the network.

use std::path::{Path, PathBuf};
use std::process::Command;

use agent_of_empires::plugin::install::{self, UpdatePreview};
use agent_of_empires::plugin::lockfile::Lockfile;
use agent_of_empires::plugin::registry::PluginRegistry;
use agent_of_empires::plugin::{auto_update, update_check};
use agent_of_empires::session::Config;
use serial_test::serial;
use tempfile::TempDir;
use tokio_util::sync::CancellationToken;

fn isolate() -> crate::common::TestHome {
    let mut home = crate::common::setup_temp_home();
    home.env = home.env.and_set("AOE_FEATURED_INDEX_PATH", "");
    std::env::remove_var("AOE_FEATURED_INDEX_PATH");
    home.env = home.env.and_set("AOE_GITHUB_CLONE_BASE", "");
    home.env = home.env.and_set("AOE_UPDATE_API_BASE", "");
    std::env::remove_var("AOE_GITHUB_CLONE_BASE");
    std::env::remove_var("AOE_UPDATE_API_BASE");
    // Build-step fixtures resolve Node; a local stub keeps them off the download.
    let node = home.path().join("fake-node");
    std::fs::write(
        &node,
        format!(
            "#!/bin/sh\necho {}\n",
            agent_of_empires::acp::node::PINNED_NODE_VERSION
        ),
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&node, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    home.env = home.env.and_set("AOE_ACP_NODE", &node);
    home
}

fn write_plugin_dir(parent: &Path, manifest: &str) -> PathBuf {
    let dir = parent.join("src-plugin");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("aoe-plugin.toml"), manifest).unwrap();
    dir
}

fn load_registry() -> PluginRegistry {
    PluginRegistry::load(&Config::load().expect("config"))
}

fn git(args: &[&str], cwd: &Path) {
    let status = Command::new("git")
        .args(args)
        .current_dir(cwd)
        .status()
        .expect("run git");
    assert!(status.success(), "git {args:?} failed");
}

/// Build a bare repo at `<base>/<owner>/<repo>.git` whose tree contains the
/// given files, and point `AOE_GITHUB_CLONE_BASE` at `<base>`.
fn make_bare_repo(base: &Path, owner: &str, repo: &str, files: &[(&str, &str)]) {
    let work = base.join("work");
    std::fs::create_dir_all(&work).unwrap();
    git(&["init", "-q", "-b", "main"], &work);
    git(&["config", "user.email", "t@t.test"], &work);
    git(&["config", "user.name", "Test"], &work);
    for (name, contents) in files {
        std::fs::write(work.join(name), contents).unwrap();
    }
    git(&["add", "."], &work);
    git(&["commit", "-q", "-m", "init"], &work);

    let bare = base.join(owner).join(format!("{repo}.git"));
    std::fs::create_dir_all(bare.parent().unwrap()).unwrap();
    git(
        &[
            "clone",
            "-q",
            "--bare",
            work.to_str().unwrap(),
            bare.to_str().unwrap(),
        ],
        base,
    );
    std::env::set_var("AOE_GITHUB_CLONE_BASE", base);
}

/// Add a commit to the working tree behind a bare repo and push it, advancing
/// the remote `main` so an `ls-remote` check sees a newer commit.
fn push_new_commit(base: &Path, owner: &str, repo: &str, files: &[(&str, &str)]) {
    let work = base.join("work");
    for (name, contents) in files {
        std::fs::write(work.join(name), contents).unwrap();
    }
    git(&["add", "."], &work);
    git(&["commit", "-q", "-m", "update"], &work);
    let bare = base.join(owner).join(format!("{repo}.git"));
    git(&["push", "-q", bare.to_str().unwrap(), "main"], &work);
}

/// Tag the work tree behind a bare repo at its current HEAD and push the tag,
/// so a clone of `tag` resolves. `force` moves an existing tag to a new HEAD.
fn tag_bare_repo(base: &Path, owner: &str, repo: &str, tag: &str, force: bool) {
    let work = base.join("work");
    let mut args = vec!["tag"];
    if force {
        args.push("-f");
    }
    args.push(tag);
    git(&args, &work);
    let bare = base.join(owner).join(format!("{repo}.git"));
    let refspec = format!("refs/tags/{tag}:refs/tags/{tag}");
    git(
        &["push", "-q", "-f", bare.to_str().unwrap(), &refspec],
        &work,
    );
}

struct ReleaseSpec<'a> {
    tag: &'a str,
    prerelease: bool,
}

impl<'a> ReleaseSpec<'a> {
    fn published(tag: &'a str) -> Self {
        Self {
            tag,
            prerelease: false,
        }
    }

    fn prerelease(tag: &'a str) -> Self {
        Self {
            tag,
            prerelease: true,
        }
    }
}

/// Spawn a fake GitHub releases API serving `latest` at `/releases/latest` and
/// each entry in `releases` at `/releases/tags/{tag}` (others 404). Assets are
/// empty (source-only plugins); a release-binary test serves its own assets.
async fn spawn_releases(
    owner: &str,
    repo: &str,
    latest: &str,
    releases: &[ReleaseSpec<'_>],
) -> tokio::task::JoinHandle<()> {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base_url = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
    let json_route = |tag: &str, prerelease: bool| {
        let body = format!(
            r#"{{"tag_name":"{tag}","draft":false,"prerelease":{prerelease},"assets":[]}}"#
        );
        axum::routing::get(move || {
            let body = body.clone();
            async move {
                (
                    [(axum::http::header::CONTENT_TYPE, "application/json")],
                    body,
                )
            }
        })
    };
    let mut app = axum::Router::new().route(
        &format!("/repos/{owner}/{repo}/releases/latest"),
        json_route(latest, false),
    );
    let mut served_latest = false;
    for release in releases {
        if release.tag == latest {
            served_latest = true;
        }
        app = app.route(
            &format!("/repos/{owner}/{repo}/releases/tags/{}", release.tag),
            json_route(release.tag, release.prerelease),
        );
    }
    if !served_latest {
        app = app.route(
            &format!("/repos/{owner}/{repo}/releases/tags/{latest}"),
            json_route(latest, false),
        );
    }
    std::env::set_var("AOE_UPDATE_API_BASE", &base_url);
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() })
}

async fn spawn_latest_release(owner: &str, repo: &str, tag: &str) -> tokio::task::JoinHandle<()> {
    spawn_releases(owner, repo, tag, &[ReleaseSpec::published(tag)]).await
}

struct PluginReleaseRepo {
    base: TempDir,
    id: String,
    owner: String,
    repo: String,
    name: String,
    initialized: bool,
}

impl PluginReleaseRepo {
    fn new(id: &str, owner: &str, repo: &str, name: &str) -> Self {
        Self {
            base: tempfile::tempdir().unwrap(),
            id: id.to_owned(),
            owner: owner.to_owned(),
            repo: repo.to_owned(),
            name: name.to_owned(),
            initialized: false,
        }
    }

    fn source(&self) -> String {
        format!("gh:{}/{}", self.owner, self.repo)
    }

    fn commit_tag(&mut self, version: &str, tag: &str) -> String {
        let manifest = format!(
            "id = \"{}\"\nname = \"{}\"\nversion = \"{version}\"\napi_version = 2\n",
            self.id, self.name
        );
        let files = [("aoe-plugin.toml", manifest.as_str())];
        if self.initialized {
            push_new_commit(self.base.path(), &self.owner, &self.repo, &files);
        } else {
            make_bare_repo(self.base.path(), &self.owner, &self.repo, &files);
            self.initialized = true;
        }
        tag_bare_repo(self.base.path(), &self.owner, &self.repo, tag, false);
        agent_of_empires::plugin::integrity::tree_hash(&self.base.path().join("work")).unwrap()
    }

    fn tag_current(&self, tag: &str) {
        tag_bare_repo(self.base.path(), &self.owner, &self.repo, tag, false);
    }

    fn pin(&self, versions: &[(&str, &str)]) {
        let source = self.source();
        write_featured_versions(self.base.path(), &self.id, &source, versions);
    }

    async fn serve(
        &self,
        latest: &str,
        releases: &[ReleaseSpec<'_>],
    ) -> tokio::task::JoinHandle<()> {
        spawn_releases(&self.owner, &self.repo, latest, releases).await
    }
}

#[tokio::test]
#[serial]
async fn local_install_lists_and_uninstalls() {
    let _home = isolate();
    let src = tempfile::tempdir().unwrap();
    let dir = write_plugin_dir(
        src.path(),
        r#"
id = "acme.local"
name = "Local"
version = "0.1.0"
api_version = 2
"#,
    );

    let report = install::install(dir.to_str().unwrap(), true, false)
        .await
        .unwrap();
    assert_eq!(report.id, "acme.local");
    assert!(report.granted);

    let reg = load_registry();
    let plugin = reg.get("acme.local").expect("installed plugin loads");
    assert!(!plugin.builtin());
    assert!(
        plugin.active(),
        "no-capability community plugin is active once installed"
    );
    assert_eq!(plugin.trust.as_str(), "community");
    assert_eq!(
        plugin.validation.as_str(),
        "local",
        "a local-directory install validates as local"
    );
    let locked = Lockfile::load().unwrap();
    let locked = locked.get("acme.local").expect("lock entry");
    assert!(
        locked.tree_hash.starts_with("sha256:"),
        "tree hash recorded: {:?}",
        locked.tree_hash
    );

    let needs_update = || async {
        update_check::check_now(&CancellationToken::new(), true)
            .await
            .unwrap()
            .0
            .into_iter()
            .find(|s| s.id == "acme.local")
            .expect("present")
            .needs_update
    };
    let shutdown = CancellationToken::new();
    update_check::refresh_stale(&shutdown).await;
    assert!(
        update_check::snapshot().unwrap().updates.is_empty(),
        "periodic checks do not probe local sources"
    );
    assert!(!needs_update().await, "fresh install is current");
    // Editing the local source tree diverges its re-hash from the lock.
    std::fs::write(dir.join("added.txt"), "changed").unwrap();
    assert!(needs_update().await, "local tree change detected");

    std::fs::remove_file(dir.join("added.txt")).unwrap();
    update_check::refresh_stale(&shutdown).await;
    assert!(
        update_check::snapshot().unwrap().updates[0].needs_update,
        "periodic checks keep the last valid manual verdict"
    );

    install::uninstall("acme.local").unwrap();
    assert!(load_registry().get("acme.local").is_none());
    assert!(Lockfile::load().unwrap().get("acme.local").is_none());
    install::install(dir.to_str().unwrap(), true, false)
        .await
        .unwrap();
    let reinstalled = Lockfile::load().unwrap();
    let reinstalled = reinstalled.get("acme.local").unwrap();
    assert_eq!(locked.revision(), reinstalled.revision());
    assert_eq!(locked.tree_hash, reinstalled.tree_hash);
    assert!(locked.installation_id.is_some());
    assert_ne!(locked.installation_id, reinstalled.installation_id);
    let identity = reinstalled.identity();
    assert!(update_check::snapshot().unwrap().updates.is_empty());
    let status = status_of("acme.local").await;
    assert!(!status.needs_update);
    assert_eq!(status.installation_id.as_deref(), Some(identity.as_str()));

    let state = agent_of_empires::server::test_support::build_test_app_state(Vec::new());
    let response =
        agent_of_empires::server::api::plugins::list_plugins(axum::extract::State(state)).await;
    assert_eq!(response.status(), axum::http::StatusCode::OK);
    let body = axum::body::to_bytes(response.into_body(), 1024 * 1024)
        .await
        .unwrap();
    let list: serde_json::Value = serde_json::from_slice(&body).unwrap();
    let listed = list["plugins"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["id"] == "acme.local")
        .unwrap();
    assert_eq!(
        listed["installation_id"].as_str(),
        status.installation_id.as_deref()
    );
    assert_eq!(listed["source"].as_str(), Some(status.source.as_str()));

    let absent = dir.with_extension("absent");
    std::fs::rename(&dir, &absent).unwrap();
    let failed = status_of("acme.local").await;
    std::fs::rename(&absent, &dir).unwrap();
    assert!(failed.error.is_some());
    assert_eq!(failed.installation_id.as_deref(), Some(identity.as_str()));
    install::uninstall("acme.local").unwrap();
}

/// Install refuses a manifest in the reserved `aoe.` namespace and one that
/// asks for a capability this build does not support.
#[tokio::test]
#[serial]
async fn invalid_manifests_are_rejected() {
    let _home = isolate();
    for (manifest, expected) in [
        (
            "id = \"aoe.evil\"\nname = \"Evil\"\nversion = \"0.1.0\"\napi_version = 2\n",
            "reserved namespace",
        ),
        (
            "id = \"acme.future\"\nname = \"Future\"\nversion = \"0.1.0\"\napi_version = 2\ncapabilities = [\"totally.unknown\"]\n",
            "does not support",
        ),
    ] {
        let src = tempfile::tempdir().unwrap();
        let dir = write_plugin_dir(src.path(), manifest);
        let err = install::install(dir.to_str().unwrap(), true, false)
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains(expected), "got: {err}");
    }
}

/// Re-approval closes the stale-grant loop without a network fetch: the
/// disclosure is built from the installed manifest, and approving re-grants
/// pinned to its hash. A stale disclosure pin refuses rather than granting
/// something the user never saw.
#[tokio::test]
#[serial]
async fn reapprove_regrants_the_installed_manifest() {
    let _home = isolate();
    let src = tempfile::tempdir().unwrap();
    let dir = write_plugin_dir(
        src.path(),
        r#"
id = "acme.regrant"
name = "Regrant"
version = "0.1.0"
api_version = 2
capabilities = ["net"]
"#,
    );
    install::install(dir.to_str().unwrap(), true, false)
        .await
        .unwrap();
    assert!(load_registry().get("acme.regrant").unwrap().active());

    // The grant pins the manifest bytes: a comment-only edit revokes it.
    let installed = agent_of_empires::plugin::plugins_dir()
        .unwrap()
        .join("acme.regrant")
        .join("aoe-plugin.toml");
    let mut text = std::fs::read_to_string(&installed).unwrap();
    text.push_str("\n# tampered\n");
    std::fs::write(&installed, &text).unwrap();
    assert!(load_registry()
        .get("acme.regrant")
        .unwrap()
        .needs_reapproval());

    // Grow the capability set on disk too; reload the process-global registry
    // the install API consults.
    let text = text.replace(
        "capabilities = [\"net\"]",
        "capabilities = [\"net\", \"notifications\"]",
    );
    std::fs::write(&installed, text).unwrap();
    agent_of_empires::plugin::reload_registry();
    assert!(load_registry()
        .get("acme.regrant")
        .unwrap()
        .needs_reapproval());

    let checked = || async {
        let shutdown = CancellationToken::new();
        update_check::check_now(&shutdown, true).await.unwrap().0
    };
    let lock = Lockfile::load().unwrap();
    let before = load_registry();
    assert!(before
        .get("acme.regrant")
        .unwrap()
        .locked_view(&lock)
        .installation_id
        .is_none());
    assert_eq!(checked().await[0].id, "acme.regrant");

    let consent = install::reapprove_consent("acme.regrant").unwrap();
    assert_eq!(consent.capabilities, vec!["net", "notifications"]);
    assert!(consent.agent_integrations.is_empty());

    // A pin that no longer matches the on-disk manifest refuses.
    let err = install::approve_installed("acme.regrant", "sha256:stale", &consent.adapter_digests)
        .unwrap_err()
        .to_string();
    assert!(err.contains("changed since disclosure"), "got: {err}");

    install::approve_installed(
        "acme.regrant",
        &consent.fingerprint,
        &consent.adapter_digests,
    )
    .unwrap();
    let reg = load_registry();
    let plugin = reg.get("acme.regrant").unwrap();
    assert!(plugin.active(), "re-approval must reactivate the plugin");
    assert!(!plugin.needs_reapproval());
    let listed = plugin
        .locked_view(&Lockfile::load().unwrap())
        .installation_id;
    assert!(listed.is_some());
    assert_eq!(checked().await[0].installation_id, listed);

    // An AoE upgrade can leave an installed manifest that this build refuses to load.
    let text = std::fs::read_to_string(&installed).unwrap().replace(
        "api_version = 2",
        "api_version = 2\naoe_version = \"<0.1.0\"",
    );
    std::fs::write(&installed, &text).unwrap();
    assert!(agent_of_empires::plugin::reload_registry()
        .get("acme.regrant")
        .is_none());
    assert_eq!(checked().await[0].installation_id, listed);
    assert_eq!(
        update_check::snapshot().unwrap().updates[0].id,
        "acme.regrant"
    );

    // A builtin is always granted; re-approval is meaningless for it. Only
    // checkable when a builtin is compiled in, and `aoe.web` needs `web`.
    #[cfg(feature = "web")]
    {
        agent_of_empires::register_builtins();
        agent_of_empires::plugin::reload_registry();
        let err = install::reapprove_consent("aoe.web")
            .unwrap_err()
            .to_string();
        assert!(err.contains("builtin"), "got: {err}");
    }
}

/// `approve_installed` re-reads the installed tree before honoring the pin: a
/// manifest changed on disk after the disclosure was built, while the
/// process-global registry is still stale, must refuse rather than write a
/// grant for content the user never saw.
#[tokio::test]
#[serial]
async fn approve_refuses_when_manifest_changes_after_disclosure() {
    let _home = isolate();
    let src = tempfile::tempdir().unwrap();
    let dir = write_plugin_dir(
        src.path(),
        r#"
id = "acme.stale"
name = "Stale"
version = "0.1.0"
api_version = 2
capabilities = ["net"]
"#,
    );
    install::install(dir.to_str().unwrap(), true, false)
        .await
        .unwrap();

    // Stale the grant so there is a disclosure to approve.
    let installed = agent_of_empires::plugin::plugins_dir()
        .unwrap()
        .join("acme.stale")
        .join("aoe-plugin.toml");
    let text = std::fs::read_to_string(&installed).unwrap().replace(
        "capabilities = [\"net\"]",
        "capabilities = [\"net\", \"notifications\"]",
    );
    std::fs::write(&installed, text).unwrap();
    agent_of_empires::plugin::reload_registry();
    let consent = install::reapprove_consent("acme.stale").unwrap();

    // The manifest changes again after the disclosure, with no registry
    // reload in between (the popup sat open).
    let mut text = std::fs::read_to_string(&installed).unwrap();
    text.push_str("\n# tampered after disclosure\n");
    std::fs::write(&installed, text).unwrap();

    let err =
        install::approve_installed("acme.stale", &consent.fingerprint, &consent.adapter_digests)
            .unwrap_err()
            .to_string();
    assert!(err.contains("changed since disclosure"), "got: {err}");
    assert!(
        load_registry()
            .get("acme.stale")
            .unwrap()
            .needs_reapproval(),
        "the refused approval must leave the plugin inactive"
    );
}

/// An unverified GitHub install bails without --yes on a non-terminal stdin
/// rather than installing un-audited code: a bare repo with no release falls
/// back to the default branch (the releases API 404s), and an explicit `@ref`
/// is never verified.
#[tokio::test]
#[serial]
async fn unverified_github_sources_require_confirmation_without_yes() {
    let _home = isolate();
    for (repo, source) in [
        ("norel", "gh:acme/norel"),
        ("widget", "gh:acme/widget@main"),
    ] {
        let base = tempfile::tempdir().unwrap();
        let id = format!("acme.{repo}");
        make_bare_repo(
            base.path(),
            "acme",
            repo,
            &[(
                "aoe-plugin.toml",
                &format!(
                    "id = \"{id}\"\nname = \"{repo}\"\nversion = \"1.0.0\"\napi_version = 2\n"
                ),
            )],
        );
        let server = spawn_latest_release("other", "repo", "v9").await;

        let err = install::install(source, false, false)
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("unverified"), "{source}: {err}");
        assert!(load_registry().get(&id).is_none(), "{source}");

        server.abort();
    }
    std::env::remove_var("AOE_GITHUB_CLONE_BASE");
    std::env::remove_var("AOE_UPDATE_API_BASE");
}

async fn status_of(id: &str) -> agent_of_empires::plugin::update_check::UpdateStatus {
    update_check::check_now(&CancellationToken::new(), true)
        .await
        .unwrap()
        .0
        .into_iter()
        .find(|s| s.id == id)
        .unwrap_or_else(|| panic!("{id} is present"))
}

#[tokio::test]
#[serial]
async fn invalid_config_refuses_update_checks_without_erasing_the_cache() {
    use agent_of_empires::server::{
        api::{cached_plugin_updates, plugin_updates},
        test_support::build_test_app_state_configured,
    };
    use axum::{extract::State, http::StatusCode};

    let _home = isolate();
    let src = tempfile::tempdir().unwrap();
    let dir = write_plugin_dir(src.path(), PLAIN_MANIFEST);
    install::install(dir.to_str().unwrap(), true, false)
        .await
        .unwrap();
    let shutdown = CancellationToken::new();
    let (fresh, saved) = update_check::check_now(&shutdown, true).await.unwrap();
    assert!(saved && !fresh[0].needs_update && fresh[0].error.is_none());
    let before = update_check::snapshot().unwrap();
    assert!(fresh[0].checked_at.is_some());
    assert_eq!(before.updates[0].checked_at, fresh[0].checked_at);
    let state = build_test_app_state_configured(Vec::new(), |state| state.read_only = false);
    let config = agent_of_empires::session::config::config_path().unwrap();
    let original = std::fs::read(&config).unwrap();
    std::fs::write(&config, "[plugins\n").unwrap();

    assert!(update_check::outdated_unsaved().await.is_err());
    assert_eq!(
        plugin_updates(State(state.clone())).await.status(),
        StatusCode::INTERNAL_SERVER_ERROR
    );
    assert_eq!(
        cached_plugin_updates(State(state.clone())).await.status(),
        StatusCode::INTERNAL_SERVER_ERROR
    );
    update_check::refresh_stale(&shutdown).await;
    std::fs::write(&config, original).unwrap();

    let lock = agent_of_empires::session::get_app_dir()
        .unwrap()
        .join("plugins.lock");
    let original = std::fs::read(&lock).unwrap();
    std::fs::write(&lock, "[plugins\n").unwrap();
    assert_eq!(
        cached_plugin_updates(State(state)).await.status(),
        StatusCode::INTERNAL_SERVER_ERROR
    );
    std::fs::write(&lock, original).unwrap();

    let restored = update_check::snapshot().unwrap();
    assert_eq!(restored.checked_at, before.checked_at);
    assert_eq!(restored.updates[0].id, "acme.upd");
    assert!(!restored.updates[0].needs_update && restored.updates[0].error.is_none());
}

#[tokio::test]
#[serial]
async fn config_broken_during_probe_does_not_replace_the_cache() {
    use axum::{http::StatusCode, routing::get, Router};

    let _home = isolate();
    let base = tempfile::tempdir().unwrap();
    make_bare_repo(
        base.path(),
        "acme",
        "upd",
        &[("aoe-plugin.toml", PLAIN_MANIFEST)],
    );
    tag_bare_repo(base.path(), "acme", "upd", "v1.0.0", false);
    let release = spawn_latest_release("acme", "upd", "v1.0.0").await;
    install::install("gh:acme/upd", true, false).await.unwrap();
    assert!(!status_of("acme.upd").await.needs_update);
    release.abort();

    let config = agent_of_empires::session::config::config_path().unwrap();
    let original = std::fs::read(&config).unwrap();
    let handler = {
        let config = config.clone();
        move || async move {
            // The check has read config to reach this probe, but hasn't saved yet.
            std::fs::write(config, "[plugins\n").unwrap();
            StatusCode::NOT_FOUND
        }
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    std::env::set_var(
        "AOE_UPDATE_API_BASE",
        format!("http://{}", listener.local_addr().unwrap()),
    );
    let router = Router::new().route("/repos/acme/upd/releases/latest", get(handler));
    let release = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let cache = agent_of_empires::session::get_app_dir()
        .unwrap()
        .join("plugin_update_cache.json");
    let old_cache = std::fs::read(&cache).unwrap();
    let result = update_check::check_now(&CancellationToken::new(), true).await;
    release.abort();

    assert!(result.is_err());
    std::fs::write(config, original).unwrap();
    assert_eq!(std::fs::read(cache).unwrap(), old_cache);
    let restored = update_check::snapshot().unwrap();
    assert_eq!(restored.updates[0].id, "acme.upd");
    assert!(!restored.updates[0].needs_update && restored.updates[0].error.is_none());
}

#[cfg(unix)]
#[tokio::test]
#[serial]
async fn an_outdated_check_that_cannot_write_the_cache_says_so() {
    use agent_of_empires::plugin::update_check;
    use std::os::unix::fs::PermissionsExt;

    if nix::unistd::geteuid().is_root() {
        return; // root writes into a read-only directory
    }
    let _home = isolate();
    let src = tempfile::tempdir().unwrap();
    let manifest = "id = \"acme.local\"\nname = \"Local\"\nversion = \"0.1.0\"\napi_version = 2\n";
    let dir = write_plugin_dir(src.path(), manifest);
    install::install(dir.to_str().unwrap(), true, false)
        .await
        .unwrap();
    let shutdown = CancellationToken::new();
    assert!(update_check::check_now(&shutdown, true).await.unwrap().1);

    std::fs::write(dir.join("changed"), "new").unwrap();
    let app = agent_of_empires::session::get_app_dir().unwrap();
    let mode = |bits| std::fs::set_permissions(&app, std::fs::Permissions::from_mode(bits));
    mode(0o500).unwrap();
    let result = update_check::check_now(&shutdown, true).await;
    mode(0o700).unwrap();
    let (fresh, saved) = result.unwrap();

    assert!(fresh[0].needs_update && !saved, "{fresh:?} saved={saved}");
    assert!(
        !update_check::snapshot().unwrap().updates[0].needs_update,
        "the old entry stays"
    );
}

/// Only a release this build pins by version and tree hash counts as an
/// update. A newer upstream release with no pin is not advertised, while the
/// pinned control still previews and installs through the update path.
#[tokio::test]
#[serial]
async fn outdated_advertises_only_featured_pinned_releases() {
    let _home = isolate();
    let id = "agent-of-empires.pinned";
    let base = tempfile::tempdir().unwrap();
    let manifest = |version: &str| {
        format!("id = \"{id}\"\nname = \"Pinned\"\nversion = \"{version}\"\napi_version = 2\n")
    };
    let source = "gh:agent-of-empires/pinned";
    make_bare_repo(
        base.path(),
        "agent-of-empires",
        "pinned",
        &[("aoe-plugin.toml", &manifest("1.0.0"))],
    );
    tag_bare_repo(base.path(), "agent-of-empires", "pinned", "v1.0.0", false);
    let work = base.path().join("work");
    let v1_hash = agent_of_empires::plugin::integrity::tree_hash(&work).unwrap();
    write_featured_versions(base.path(), id, source, &[("1.0.0", v1_hash.as_str())]);
    let v1_server = spawn_latest_release("agent-of-empires", "pinned", "v1.0.0").await;
    install::install(source, true, false).await.unwrap();
    v1_server.abort();

    // Upstream publishes 1.1.0; this build has no vetted tree for it.
    push_new_commit(
        base.path(),
        "agent-of-empires",
        "pinned",
        &[("aoe-plugin.toml", &manifest("1.1.0"))],
    );
    tag_bare_repo(base.path(), "agent-of-empires", "pinned", "v1.1.0", false);
    let v2_hash = agent_of_empires::plugin::integrity::tree_hash(&work).unwrap();
    let server = spawn_latest_release("agent-of-empires", "pinned", "v1.1.0").await;
    let status = status_of(id).await;
    assert!(
        !status.needs_update && status.error.is_none(),
        "a newer unpinned release is not an update: {status:?}"
    );

    // The same release, once pinned, is an installable update.
    write_featured_versions(
        base.path(),
        id,
        source,
        &[("1.1.0", v2_hash.as_str()), ("1.0.0", v1_hash.as_str())],
    );
    let status = status_of(id).await;
    assert_eq!(status.current, "1.0.0");
    assert_eq!(status.available.as_deref(), Some("1.1.0"), "{status:?}");
    assert!(status.needs_update, "{status:?}");

    install::update(id, true).await.unwrap();
    assert_eq!(Lockfile::load().unwrap().get(id).unwrap().version, "1.1.0");
    assert!(
        !status_of(id).await.needs_update,
        "the update is now current"
    );

    server.abort();
    std::env::remove_var("AOE_FEATURED_INDEX_PATH");
    std::env::remove_var("AOE_GITHUB_CLONE_BASE");
    std::env::remove_var("AOE_UPDATE_API_BASE");
}

#[tokio::test]
#[serial]
async fn unpinned_newer_release_falls_back_to_newest_pinned_featured_update() {
    const WRONG_HASH: &str =
        "sha256:0000000000000000000000000000000000000000000000000000000000000000";
    let _home = isolate();
    let id = "agent-of-empires.desks";
    let mut fixture = PluginReleaseRepo::new(id, "agent-of-empires", "plugin-desks", "Desks");
    let source = fixture.source();

    let v27_hash = fixture.commit_tag("0.27.0", "v0.27.0");
    fixture.pin(&[("0.27.0", v27_hash.as_str())]);
    let v27_server = fixture.serve("v0.27.0", &[]).await;
    install::install(&source, true, false).await.unwrap();
    v27_server.abort();

    // Publish pinned 0.30.0 and unpinned 0.31.0.
    let v30_hash = fixture.commit_tag("0.30.0", "v0.30.0");
    let v31_hash = fixture.commit_tag("0.31.0", "v0.31.0");
    let server = fixture
        .serve(
            "v0.31.0",
            &[
                ReleaseSpec::published("v0.30.0"),
                ReleaseSpec::published("v0.31.0"),
            ],
        )
        .await;

    // A mismatched tree hash on pinned 0.30.0 is still strictly refused.
    fixture.pin(&[("0.27.0", v27_hash.as_str()), ("0.30.0", WRONG_HASH)]);
    let bad_status = status_of(id).await;
    assert!(
        !bad_status.needs_update && bad_status.error.is_none(),
        "mismatched pinned tree must not be advertised: {bad_status:?}"
    );
    let err = install::preview_update(id, false).await.unwrap_err();
    assert!(
        err.to_string().contains("does not hash to its pinned"),
        "mismatched pinned tree must be refused: {err:#}"
    );

    // With valid pin for 0.30.0 and unpinned latest 0.31.0, outdated and update offer/install 0.30.0.
    fixture.pin(&[("0.27.0", v27_hash.as_str()), ("0.30.0", v30_hash.as_str())]);
    let status = status_of(id).await;
    assert_eq!(status.current, "0.27.0");
    assert_eq!(status.available.as_deref(), Some("0.30.0"), "{status:?}");
    assert!(status.needs_update && status.error.is_none(), "{status:?}");

    match install::preview_update(id, false).await.unwrap() {
        UpdatePreview::SafeUpdate { to_version, .. } => assert_eq!(to_version, "0.30.0"),
        other => panic!("expected SafeUpdate to 0.30.0, got {other:?}"),
    }
    let report = install::update(id, true).await.unwrap();
    assert_eq!(report.version, "0.30.0");
    assert_eq!(report.validation.as_str(), "featured");
    let locked = Lockfile::load().unwrap().get(id).cloned().unwrap();
    assert_eq!(locked.version, "0.30.0");
    assert_eq!(locked.trust, "featured");
    assert_eq!(locked.requested_ref.as_deref(), Some("v0.30.0"));
    assert_eq!(
        Config::load().unwrap().plugins[id].source.as_deref(),
        Some(source.as_str())
    );

    // Installed 0.30.0 == newest pinned 0.30.0 with unpinned 0.31.0 upstream -> up to date.
    let status = status_of(id).await;
    assert!(
        !status.needs_update && status.available.is_none() && status.error.is_none(),
        "already at newest pinned release must be up to date: {status:?}"
    );
    assert!(matches!(
        install::preview_update(id, false).await.unwrap(),
        UpdatePreview::NoUpdate { .. }
    ));

    // Explicit unpinned @v0.31.0 ref is still strictly refused.
    let err = install::preview_install(&format!("{source}@v0.31.0"), false)
        .await
        .unwrap_err();
    assert!(
        err.to_string().contains("not pinned in this build"),
        "explicit unpinned ref must be refused: {err:#}"
    );

    // Installed 0.31.0 whose pin is later dropped: unpinned latest 0.31.0 refuses
    // rather than falling back to 0.30.0, while a pinned latest 0.30.0 can repair it.
    fixture.pin(&[
        ("0.27.0", v27_hash.as_str()),
        ("0.30.0", v30_hash.as_str()),
        ("0.31.0", v31_hash.as_str()),
    ]);
    install::update(id, true).await.unwrap();
    assert_eq!(Lockfile::load().unwrap().get(id).unwrap().version, "0.31.0");

    fixture.pin(&[("0.27.0", v27_hash.as_str()), ("0.30.0", v30_hash.as_str())]);
    let status = status_of(id).await;
    assert!(
        !status.needs_update && status.available.is_none() && status.error.is_none(),
        "installed newer than newest pinned must not offer downgrade: {status:?}"
    );
    assert!(
        install::preview_update(id, false).await.is_err(),
        "installed 0.31.0 with unpinned 0.31.0 must refuse rather than downgrade to 0.30.0"
    );
    server.abort();

    let v30_server = fixture.serve("v0.30.0", &[]).await;
    let report = install::update(id, true).await.unwrap();
    assert_eq!(report.version, "0.30.0");
    assert_eq!(report.validation.as_str(), "featured");
    assert_eq!(Lockfile::load().unwrap().get(id).unwrap().version, "0.30.0");
    v30_server.abort();
}

#[tokio::test]
#[serial]
async fn featured_update_fallback_handles_unprefixed_tag_and_explicit_unpinned_source() {
    let _home = isolate();
    let id = "agent-of-empires.unprefixed";
    let mut fixture =
        PluginReleaseRepo::new(id, "agent-of-empires", "plugin-unprefixed", "Unprefixed");
    let source = fixture.source();

    let v27_hash = fixture.commit_tag("0.27.0", "0.27.0");
    fixture.pin(&[("0.27.0", v27_hash.as_str())]);
    let v27_server = fixture.serve("0.27.0", &[]).await;
    install::install(&source, true, false).await.unwrap();
    v27_server.abort();

    let v30_hash = fixture.commit_tag("0.30.0", "0.30.0");
    let _v31_hash = fixture.commit_tag("0.31.0", "0.31.0");

    fixture.pin(&[("0.27.0", v27_hash.as_str()), ("0.30.0", v30_hash.as_str())]);
    let server = fixture
        .serve(
            "0.31.0",
            &[
                ReleaseSpec::published("0.30.0"),
                ReleaseSpec::published("0.31.0"),
            ],
        )
        .await;

    let status = status_of(id).await;
    assert_eq!(status.available.as_deref(), Some("0.30.0"), "{status:?}");
    assert!(status.needs_update && status.error.is_none(), "{status:?}");
    let report = install::update(id, true).await.unwrap();
    assert_eq!(report.version, "0.30.0");
    assert_eq!(
        Lockfile::load()
            .unwrap()
            .get(id)
            .unwrap()
            .requested_ref
            .as_deref(),
        Some("0.30.0")
    );

    // An explicit unpinned @ref in config is still refused by update even though 0.30.0 is pinned.
    agent_of_empires::session::update_config(|config| {
        config.plugins.get_mut(id).unwrap().source = Some(format!("{source}@0.31.0"));
    })
    .unwrap();
    let err = install::preview_update(id, false).await.unwrap_err();
    assert!(
        err.to_string().contains("not pinned in this build"),
        "explicit unpinned source ref must still be refused: {err:#}"
    );
    server.abort();
}

#[tokio::test]
#[serial]
async fn featured_update_fallback_skips_withdrawn_pinned_releases() {
    let _home = isolate();
    let id = "agent-of-empires.withdrawn";
    let mut fixture =
        PluginReleaseRepo::new(id, "agent-of-empires", "plugin-withdrawn", "Withdrawn");
    let source = fixture.source();

    let v27_hash = fixture.commit_tag("0.27.0", "v0.27.0");
    fixture.pin(&[("0.27.0", v27_hash.as_str())]);
    let v27_server = fixture.serve("v0.27.0", &[]).await;
    install::install(&source, true, false).await.unwrap();
    v27_server.abort();

    let v29_hash = fixture.commit_tag("0.29.0", "v0.29.0");
    let v30_hash = fixture.commit_tag("0.30.0", "v0.30.0");
    let _v31_hash = fixture.commit_tag("0.31.0", "v0.31.0");
    fixture.pin(&[
        ("0.27.0", v27_hash.as_str()),
        ("0.29.0", v29_hash.as_str()),
        ("0.30.0", v30_hash.as_str()),
    ]);

    // 0.30.0 is marked prerelease on GitHub, so fallback skips it for 0.29.0.
    let server = fixture
        .serve(
            "v0.31.0",
            &[
                ReleaseSpec::published("v0.27.0"),
                ReleaseSpec::published("v0.29.0"),
                ReleaseSpec::prerelease("v0.30.0"),
                ReleaseSpec::published("v0.31.0"),
            ],
        )
        .await;
    let status = status_of(id).await;
    assert_eq!(status.available.as_deref(), Some("0.29.0"), "{status:?}");
    assert!(status.needs_update && status.error.is_none(), "{status:?}");
    let report = install::update(id, true).await.unwrap();
    assert_eq!(report.version, "0.29.0");
    server.abort();

    // With 0.30.0 deleted on GitHub (404) and 0.29.0 installed, no update is offered.
    let server = fixture
        .serve(
            "v0.31.0",
            &[
                ReleaseSpec::published("v0.29.0"),
                ReleaseSpec::published("v0.31.0"),
            ],
        )
        .await;
    let status = status_of(id).await;
    assert!(
        !status.needs_update && status.available.is_none() && status.error.is_none(),
        "withdrawn 0.30.0 must not be offered: {status:?}"
    );
    assert!(matches!(
        install::preview_update(id, false).await.unwrap(),
        UpdatePreview::NoUpdate { .. }
    ));
    server.abort();
}

#[tokio::test]
#[serial]
async fn featured_update_fallback_refuses_tag_pointing_to_older_pinned_version() {
    const PINNED_V30_HASH: &str =
        "sha256:3030303030303030303030303030303030303030303030303030303030303030";
    let _home = isolate();
    let id = "agent-of-empires.retagged";
    let mut fixture = PluginReleaseRepo::new(id, "agent-of-empires", "plugin-retagged", "Retagged");
    let source = fixture.source();

    let v27_hash = fixture.commit_tag("0.27.0", "v0.27.0");
    let v28_hash = fixture.commit_tag("0.28.0", "v0.28.0");
    // Point fallback tag v0.30.0 at 0.28.0's pinned commit/tree.
    fixture.tag_current("v0.30.0");
    let v29_hash = fixture.commit_tag("0.29.0", "v0.29.0");
    let _v31_hash = fixture.commit_tag("0.31.0", "v0.31.0");
    fixture.pin(&[
        ("0.27.0", v27_hash.as_str()),
        ("0.28.0", v28_hash.as_str()),
        ("0.29.0", v29_hash.as_str()),
        ("0.30.0", PINNED_V30_HASH),
    ]);

    let v27_server = fixture.serve("v0.27.0", &[]).await;
    install::install(&source, true, false).await.unwrap();
    v27_server.abort();

    let fallback_server = fixture
        .serve(
            "v0.31.0",
            &[
                ReleaseSpec::published("v0.28.0"),
                ReleaseSpec::published("v0.29.0"),
                ReleaseSpec::published("v0.30.0"),
                ReleaseSpec::published("v0.31.0"),
            ],
        )
        .await;
    let status = status_of(id).await;
    assert!(
        !status.needs_update && status.available.is_none() && status.error.is_none(),
        "retagged fallback release must not be advertised: {status:?}"
    );
    let err = install::preview_update(id, false).await.unwrap_err();
    assert!(
        err.to_string().contains("expected pinned version 0.30.0"),
        "retagged fallback release must be refused: {err:#}"
    );
    fallback_server.abort();

    // The same tag and commit now come from latest, with no fallback version
    // constraint. The periodic refresh must not reuse the fallback refusal.
    let cache_path = agent_of_empires::session::get_app_dir()
        .unwrap()
        .join("plugin_update_cache.json");
    let mut cache: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&cache_path).unwrap()).unwrap();
    cache["entries"][id]["checked_at"] = "2000-01-01T00:00:00Z".into();
    std::fs::write(cache_path, serde_json::to_vec(&cache).unwrap()).unwrap();
    let v30_server = fixture.serve("v0.30.0", &[]).await;
    update_check::refresh_stale(&CancellationToken::new()).await;
    let status = &update_check::snapshot().unwrap().updates[0];
    assert_eq!(status.available.as_deref(), Some("0.28.0"), "{status:?}");
    v30_server.abort();

    // Update to 0.29.0 via normal latest release, then verify fallback refuses
    // downgrading 0.29.0 to 0.28.0 when v0.30.0 points to 0.28.0.
    let v29_server = fixture.serve("v0.29.0", &[]).await;
    install::update(id, true).await.unwrap();
    assert_eq!(Lockfile::load().unwrap().get(id).unwrap().version, "0.29.0");
    v29_server.abort();

    let fallback_server = fixture
        .serve(
            "v0.31.0",
            &[
                ReleaseSpec::published("v0.28.0"),
                ReleaseSpec::published("v0.29.0"),
                ReleaseSpec::published("v0.30.0"),
                ReleaseSpec::published("v0.31.0"),
            ],
        )
        .await;
    let status = status_of(id).await;
    assert!(
        !status.needs_update && status.available.is_none() && status.error.is_none(),
        "retagged fallback release must report no update: {status:?}"
    );
    let err = install::update(id, true).await.unwrap_err();
    assert!(
        err.to_string().contains("expected pinned version 0.30.0"),
        "fallback must refuse installing older pinned 0.28.0: {err:#}"
    );
    assert_eq!(Lockfile::load().unwrap().get(id).unwrap().version, "0.29.0");
    fallback_server.abort();

    // Normal latest-release repair/rollback (no fallback) still installs 0.28.0.
    let v28_server = fixture.serve("v0.28.0", &[]).await;
    let report = install::update(id, true).await.unwrap();
    assert_eq!(report.version, "0.28.0");
    assert_eq!(Lockfile::load().unwrap().get(id).unwrap().version, "0.28.0");
    v28_server.abort();
}

#[tokio::test]
#[serial]
async fn community_update_follows_older_latest_release_after_withdrawal() {
    let _home = isolate();
    let id = "acme.rollback";
    let mut fixture = PluginReleaseRepo::new(id, "acme", "plugin-rollback", "Rollback");
    let source = fixture.source();

    fixture.commit_tag("1.9.0", "v1.9.0");
    fixture.commit_tag("2.0.0", "v2.0.0");

    let v20_server = fixture.serve("v2.0.0", &[]).await;
    install::install(&source, true, false).await.unwrap();
    assert_eq!(Lockfile::load().unwrap().get(id).unwrap().version, "2.0.0");
    v20_server.abort();

    // Author withdraws 2.0.0 so latest is 1.9.0 again.
    let v19_server = fixture.serve("v1.9.0", &[]).await;
    let report = install::update(id, true).await.unwrap();
    assert_eq!(report.version, "1.9.0");
    assert_eq!(Lockfile::load().unwrap().get(id).unwrap().version, "1.9.0");
    v19_server.abort();
}

/// Write a featured index file and point `AOE_FEATURED_INDEX_PATH` at it (debug
/// builds only; tests run in debug). `versions` is a list of `(label, hash)`
/// vetted releases for the single entry.
fn write_featured_versions(
    dir: &Path,
    id: &str,
    source: &str,
    versions: &[(&str, &str)],
) -> PathBuf {
    let body: String = versions
        .iter()
        .map(|(label, hash)| format!("\"{label}\" = \"{hash}\""))
        .collect::<Vec<_>>()
        .join(", ");
    let path = dir.join("featured.toml");
    std::fs::write(
        &path,
        format!("[plugins.\"{id}\"]\nsource = \"{source}\"\nversions = {{ {body} }}\n"),
    )
    .unwrap();
    std::env::set_var("AOE_FEATURED_INDEX_PATH", &path);
    path
}

/// Convenience: a single vetted release at `tree_hash`.
fn write_featured(dir: &Path, id: &str, source: &str, tree_hash: &str) -> PathBuf {
    write_featured_versions(dir, id, source, &[("1.0.0", tree_hash)])
}

/// `--dev` lets a local reserved id load, records dev provenance, outranks a
/// matching featured pin, and stays dev across update. `--dev` on a gh: source
/// is refused.
#[tokio::test]
#[serial]
async fn dev_install_claims_reserved_id_and_stays_dev() {
    let _home = isolate();
    let id = "agent-of-empires.claude";
    let src = tempfile::tempdir().unwrap();
    let dir = write_plugin_dir(
        src.path(),
        &format!("id = \"{id}\"\nname = \"Dev\"\nversion = \"1.0.0\"\napi_version = 2\n"),
    );
    let tree_hash = agent_of_empires::plugin::integrity::tree_hash(&dir).unwrap();
    write_featured(src.path(), id, dir.to_str().unwrap(), &tree_hash);

    let err = install::install("gh:acme/widget", true, true)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("--dev requires a local"), "{err}");

    let report = install::install(dir.to_str().unwrap(), true, true)
        .await
        .unwrap();
    assert_eq!(report.validation.as_str(), "dev");
    assert_eq!(Lockfile::load().unwrap().get(id).unwrap().trust, "dev");
    assert!(Config::load().unwrap().plugins[id].dev);
    assert_eq!(load_registry().get(id).unwrap().validation.as_str(), "dev");

    let report = install::update(id, true).await.unwrap();
    assert_eq!(report.validation.as_str(), "dev");
    assert_eq!(Lockfile::load().unwrap().get(id).unwrap().trust, "dev");
    assert_eq!(load_registry().get(id).unwrap().validation.as_str(), "dev");
}

/// Only a vetted featured release lifts the reserved-namespace gate. The same
/// unvetted pin on a non-reserved id still installs, labelled by its source.
#[tokio::test]
#[serial]
async fn featured_pins_gate_the_reserved_namespace() {
    const UNVETTED: &str =
        "sha256:0000000000000000000000000000000000000000000000000000000000000000";
    // (id, pin the installed tree, expected validation or refusal fragment)
    let cases: [(&str, bool, Result<&str, &str>); 3] = [
        ("agent-of-empires.official", true, Ok("featured")),
        ("acme.featured", false, Ok("local")),
        (
            "agent-of-empires.official",
            false,
            Err("does not hash to its pinned"),
        ),
    ];
    for (id, vetted, expected) in cases {
        let _home = isolate();
        let src = tempfile::tempdir().unwrap();
        let dir = write_plugin_dir(
            src.path(),
            &format!("id = \"{id}\"\nname = \"Pinned\"\nversion = \"1.0.0\"\napi_version = 2\n"),
        );
        let tree_hash = agent_of_empires::plugin::integrity::tree_hash(&dir).unwrap();
        // The installed tree is the second listed release, so an earlier vetted
        // release must not un-verify it.
        let current = if vetted { tree_hash.as_str() } else { UNVETTED };
        write_featured_versions(
            src.path(),
            id,
            dir.to_str().unwrap(),
            &[("0.9.0", UNVETTED), ("1.0.0", current)],
        );

        let result = install::install(dir.to_str().unwrap(), true, false).await;
        match expected {
            Ok(validation) => {
                let report = result.unwrap_or_else(|e| panic!("{id} vetted={vetted}: {e}"));
                assert_eq!(report.validation.as_str(), validation, "{id}");
                let reg = load_registry();
                assert_eq!(
                    reg.get(id).expect("installed").validation.as_str(),
                    validation
                );
                if validation == "featured" {
                    let lock = Lockfile::load().unwrap();
                    let locked = lock.get(id).unwrap();
                    assert_eq!(locked.trust, "featured");
                    assert_eq!(locked.tree_hash, tree_hash);
                }
            }
            Err(fragment) => {
                let err = result.expect_err("an unvetted reserved id must be refused");
                assert!(err.to_string().contains(fragment), "got: {err}");
                assert!(load_registry().get(id).is_none());
            }
        }
    }
    std::env::remove_var("AOE_FEATURED_INDEX_PATH");
}

#[tokio::test]
#[serial]
async fn release_binary_is_downloaded_and_placed() {
    let _home = isolate();

    let asset_name = format!("bin-{}-{}", std::env::consts::OS, std::env::consts::ARCH);

    // Fake GitHub API + asset download server.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let base_url = format!("http://127.0.0.1:{port}");
    let release_json = format!(
        r#"{{"tag_name":"v1.0.0","assets":[{{"name":"{asset_name}","browser_download_url":"{base_url}/dl"}}]}}"#
    );
    let json_handler = move || {
        let body = release_json.clone();
        async move {
            (
                [(axum::http::header::CONTENT_TYPE, "application/json")],
                body,
            )
        }
    };
    let app = axum::Router::new()
        // No `@ref` resolves the latest release tag, then pins source + asset to
        // it, so both the latest and the by-tag endpoints are hit.
        .route(
            "/repos/acme/bin/releases/latest",
            axum::routing::get(json_handler.clone()),
        )
        .route(
            "/repos/acme/bin/releases/tags/v1.0.0",
            axum::routing::get(json_handler),
        )
        .route(
            "/dl",
            axum::routing::get(|| async { b"#!/bin/sh\necho hi\n".to_vec() }),
        );
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    std::env::set_var("AOE_UPDATE_API_BASE", &base_url);

    let base = tempfile::tempdir().unwrap();
    make_bare_repo(
        base.path(),
        "acme",
        "bin",
        &[(
            "aoe-plugin.toml",
            r#"
id = "acme.bin"
name = "Bin"
version = "1.0.0"
api_version = 2
capabilities = ["runtime.worker"]

[runtime]
kind = "release-binary"
asset = "bin-${os}-${arch}"
"#,
        )],
    );
    tag_bare_repo(base.path(), "acme", "bin", "v1.0.0", false);

    install::install("gh:acme/bin", true, false).await.unwrap();

    let placed = agent_of_empires::plugin::plugins_dir()
        .unwrap()
        .join("acme.bin")
        .join(&asset_name);
    assert!(
        placed.exists(),
        "release binary placed at {}",
        placed.display()
    );

    let lock = Lockfile::load().unwrap();
    let locked = lock.get("acme.bin").unwrap();
    assert_eq!(locked.release_tag.as_deref(), Some("v1.0.0"));
    assert_eq!(locked.asset_name.as_deref(), Some(asset_name.as_str()));
    assert!(locked
        .asset_sha256
        .as_deref()
        .is_some_and(|h| h.starts_with("sha256:")));

    std::env::remove_var("AOE_GITHUB_CLONE_BASE");
    std::env::remove_var("AOE_UPDATE_API_BASE");
    server.abort();
}

/// A failing build aborts the install and leaves no trace: no installed
/// directory, no registry entry, no lockfile entry.
#[cfg(unix)]
#[tokio::test]
#[serial]
async fn failed_build_aborts_install_and_cleans_up() {
    let _home = isolate();
    let src = tempfile::tempdir().unwrap();
    let dir = write_plugin_dir(
        src.path(),
        r#"
id = "acme.failbuild"
name = "FailBuild"
version = "0.1.0"
api_version = 2
capabilities = ["runtime.worker"]

[runtime]
kind = "command"
command = ["sh"]
system = true

[[runtime.build]]
command = ["false"]
"#,
    );

    let err = install::install(dir.to_str().unwrap(), true, false)
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("build step"), "got: {err}");

    let installed = agent_of_empires::plugin::plugins_dir()
        .unwrap()
        .join("acme.failbuild");
    assert!(!installed.exists(), "no half-installed dir left behind");
    assert!(load_registry().get("acme.failbuild").is_none());
    assert!(Lockfile::load().unwrap().get("acme.failbuild").is_none());
}

/// A failing build during update restores the previously installed version
/// instead of leaving the user with a broken plugin.
#[cfg(unix)]
#[tokio::test]
#[serial]
async fn failed_update_build_restores_prior_version() {
    let _home = isolate();
    let src = tempfile::tempdir().unwrap();

    // v1 installs cleanly and produces a build artifact.
    write_plugin_dir(
        src.path(),
        r#"
id = "acme.upd"
name = "Upd"
version = "0.1.0"
api_version = 2
capabilities = ["runtime.worker"]

[runtime]
kind = "command"
command = ["sh"]
system = true

[[runtime.build]]
command = ["cp", "aoe-plugin.toml", "v1-marker"]
"#,
    );
    let dir = src.path().join("src-plugin");
    install::install(dir.to_str().unwrap(), true, false)
        .await
        .unwrap();
    let installed = agent_of_empires::plugin::plugins_dir()
        .unwrap()
        .join("acme.upd");
    assert!(installed.join("v1-marker").exists());

    // v2 at the same source now has a failing build.
    std::fs::write(
        dir.join("aoe-plugin.toml"),
        r#"
id = "acme.upd"
name = "Upd"
version = "0.2.0"
api_version = 2
capabilities = ["runtime.worker"]

[runtime]
kind = "command"
command = ["sh"]
system = true

[[runtime.build]]
command = ["false"]
"#,
    )
    .unwrap();

    let prior = Lockfile::load().unwrap().get("acme.upd").unwrap().clone();
    let mut rollback = agent_of_empires::plugin::fetch::test_gate::install(&installed, "rollback");
    let update = tokio::spawn(install::update("acme.upd", true));
    tokio::time::timeout(std::time::Duration::from_secs(90), &mut rollback.entered)
        .await
        .expect("failed build reaches rollback")
        .unwrap();
    // A replacement is visible on disk while its predecessor still owns the
    // lock identity. A registry loaded now must not borrow that identity.
    let transient = agent_of_empires::plugin::reload_registry();
    assert_eq!(transient.get("acme.upd").unwrap().manifest.version, "0.2.0");
    let state = agent_of_empires::server::test_support::build_test_app_state(Vec::new());
    let response =
        agent_of_empires::server::api::plugins::list_plugins(axum::extract::State(state.clone()))
            .await;
    assert_eq!(response.status(), axum::http::StatusCode::OK);
    let body = axum::body::to_bytes(response.into_body(), 1024 * 1024)
        .await
        .unwrap();
    let list: serde_json::Value = serde_json::from_slice(&body).unwrap();
    let listed = list["plugins"]
        .as_array()
        .unwrap()
        .iter()
        .find(|plugin| plugin["id"] == "acme.upd")
        .unwrap();
    assert!(listed["installation_id"].is_null());
    rollback.release();
    let err = update.await.unwrap().unwrap_err().to_string();
    assert!(err.contains("build step"), "got: {err}");

    agent_of_empires::plugin::reload_registry();
    let response =
        agent_of_empires::server::api::plugins::list_plugins(axum::extract::State(state)).await;
    assert_eq!(response.status(), axum::http::StatusCode::OK);
    let body = axum::body::to_bytes(response.into_body(), 1024 * 1024)
        .await
        .unwrap();
    let list: serde_json::Value = serde_json::from_slice(&body).unwrap();
    let listed = list["plugins"]
        .as_array()
        .unwrap()
        .iter()
        .find(|plugin| plugin["id"] == "acme.upd")
        .unwrap();
    assert_eq!(listed["version"], "0.1.0");
    assert_eq!(listed["revision"].as_str(), Some(prior.revision()));
    assert_eq!(
        listed["installation_id"].as_str(),
        Some(prior.identity().as_str())
    );

    // The prior install is intact: directory, artifact, and recorded version.
    assert!(
        installed.join("v1-marker").exists(),
        "v1 build artifact restored after failed update"
    );
    assert!(load_registry().get("acme.upd").is_some());
    assert_eq!(
        Lockfile::load().unwrap().get("acme.upd").unwrap().version,
        "0.1.0",
        "lockfile still records the working version"
    );
    // No leftover backup directory from the failed update.
    assert!(!installed.with_file_name("acme.upd.bak").exists());
}

/// A changed build recipe on update must re-prompt even when capabilities are
/// unchanged, so a modified (possibly malicious) build cannot run unattended.
/// Non-interactively that prompt bails, leaving the prior version untouched.
#[cfg(unix)]
#[tokio::test]
#[serial]
async fn update_reprompts_when_build_recipe_changes() {
    let _home = isolate();
    let src = tempfile::tempdir().unwrap();

    write_plugin_dir(
        src.path(),
        r#"
id = "acme.recipe"
name = "Recipe"
version = "0.1.0"
api_version = 2
capabilities = ["runtime.worker", "net"]

[runtime]
kind = "command"
command = ["sh"]
system = true

[[runtime.build]]
command = ["cp", "aoe-plugin.toml", "marker-v1"]
"#,
    );
    let dir = src.path().join("src-plugin");
    install::install(dir.to_str().unwrap(), true, false)
        .await
        .unwrap();

    // Same capability, but the build recipe changed.
    std::fs::write(
        dir.join("aoe-plugin.toml"),
        r#"
id = "acme.recipe"
name = "Recipe"
version = "0.2.0"
api_version = 2
capabilities = ["runtime.worker", "net"]

[runtime]
kind = "command"
command = ["sh"]
system = true

[[runtime.build]]
command = ["cp", "aoe-plugin.toml", "marker-v2"]
"#,
    )
    .unwrap();

    // The changed recipe forces a prompt, which bails on non-terminal stdin
    // instead of silently running the new build.
    let err = install::update("acme.recipe", false)
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("not a terminal"), "got: {err}");

    // Prior version is fully intact: v1 artifact present, v2 never ran.
    let installed = agent_of_empires::plugin::plugins_dir()
        .unwrap()
        .join("acme.recipe");
    assert!(installed.join("marker-v1").exists());
    assert!(!installed.join("marker-v2").exists());
    assert_eq!(
        Lockfile::load()
            .unwrap()
            .get("acme.recipe")
            .unwrap()
            .version,
        "0.1.0"
    );

    // `--yes` approves the changed recipe without a prompt.
    install::update("acme.recipe", true).await.unwrap();
    assert!(installed.join("marker-v2").exists());
    assert_eq!(
        Lockfile::load()
            .unwrap()
            .get("acme.recipe")
            .unwrap()
            .version,
        "0.2.0"
    );
}

#[cfg(unix)]
#[tokio::test]
#[serial]
async fn update_reprompts_when_plugin_agent_command_changes() {
    let _home = isolate();
    let src = tempfile::tempdir().unwrap();
    let dir = write_plugin_dir(
        src.path(),
        r#"
id = "acme.agent"
name = "Agent"
version = "0.1.0"
api_version = 19

[[agent_integrations]]
tool = "session-helper"
command = "session-helper --safe"
"#,
    );
    install::install(dir.to_str().unwrap(), true, false)
        .await
        .unwrap();

    std::fs::write(
        dir.join("aoe-plugin.toml"),
        r#"
id = "acme.agent"
name = "Agent"
version = "0.1.1"
api_version = 19

[[agent_integrations]]
tool = "session-helper"
command = "session-helper --safe"
"#,
    )
    .unwrap();
    install::update("acme.agent", false).await.unwrap();

    std::fs::write(
        dir.join("aoe-plugin.toml"),
        r#"
id = "acme.agent"
name = "Agent"
version = "0.2.0"
api_version = 19

[[agent_integrations]]
tool = "session-helper"
command = "session-helper --unsafe"
"#,
    )
    .unwrap();

    let err = install::update("acme.agent", false)
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("not a terminal"), "got: {err}");
    assert_eq!(
        Lockfile::load().unwrap().get("acme.agent").unwrap().version,
        "0.1.1"
    );

    assert!(std::fs::read_to_string(
        agent_of_empires::plugin::plugins_dir()
            .unwrap()
            .join("acme.agent/aoe-plugin.toml")
    )
    .unwrap()
    .contains("command = \"session-helper --safe\""));

    install::update("acme.agent", true).await.unwrap();
    assert_eq!(
        Lockfile::load().unwrap().get("acme.agent").unwrap().version,
        "0.2.0"
    );
    assert!(std::fs::read_to_string(
        agent_of_empires::plugin::plugins_dir()
            .unwrap()
            .join("acme.agent/aoe-plugin.toml")
    )
    .unwrap()
    .contains("command = \"session-helper --unsafe\""));
    std::fs::write(
        dir.join("aoe-plugin.toml"),
        r#"
id = "acme.agent"
name = "Agent"
version = "0.3.0"
api_version = 19
"#,
    )
    .unwrap();
    install::update("acme.agent", false).await.unwrap();
    assert_eq!(
        Lockfile::load().unwrap().get("acme.agent").unwrap().version,
        "0.3.0"
    );
}

const PLAIN_MANIFEST: &str = r#"
id = "acme.upd"
name = "Upd"
version = "1.0.0"
api_version = 2
"#;

#[tokio::test]
#[serial]
async fn shutdown_settles_git_in_read_only_manual_plugin_update_check() {
    use agent_of_empires::server::{
        api::plugin_updates, test_support::build_test_app_state_configured,
    };
    use axum::{extract::State, http::StatusCode};
    use std::time::Duration;
    use tokio::io::AsyncReadExt;

    let _home = isolate();
    let base = tempfile::tempdir().unwrap();
    make_bare_repo(
        base.path(),
        "acme",
        "upd",
        &[("aoe-plugin.toml", PLAIN_MANIFEST)],
    );
    install::install("gh:acme/upd@main", true, false)
        .await
        .unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    std::env::set_var(
        "AOE_GITHUB_CLONE_BASE",
        format!("git://{}", listener.local_addr().unwrap()),
    );
    let state = build_test_app_state_configured(Vec::new(), |state| state.read_only = true);

    let (response, mut git) = tokio::time::timeout(Duration::from_secs(15), async {
        tokio::join!(plugin_updates(State(state.clone())), async {
            let (mut git, _) = listener.accept().await.unwrap();
            // Git has sent its upload-pack request and is waiting for our reply.
            let mut length = [0; 4];
            git.read_exact(&mut length).await.unwrap();
            let length = usize::from_str_radix(std::str::from_utf8(&length).unwrap(), 16).unwrap();
            let mut request = vec![0; length - 4];
            git.read_exact(&mut request).await.unwrap();
            assert!(request.starts_with(b"git-upload-pack /acme/upd.git\0"));
            state.shutdown.cancel();
            git
        })
    })
    .await
    .expect("manual check must finish after shutdown, not wait for Git's deadline");
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(5), git.read(&mut [0]))
            .await
            .unwrap()
            .unwrap(),
        0,
        "Git must close its transport"
    );
    assert!(
        install::begin_operation().is_ok(),
        "manual check must release its staging lease before responding"
    );
}

#[tokio::test]
#[serial]
async fn shutdown_awaits_featured_fallback_git_before_returning() {
    use agent_of_empires::plugin::{fetch::test_gate, plugins_dir};
    use std::time::Duration;

    let _home = isolate();
    let mut fixture = PluginReleaseRepo::new("aoe.settle", "acme", "settle", "Settle");
    let v1 = fixture.commit_tag("1.0.0", "v1.0.0");
    let v2 = fixture.commit_tag("2.0.0", "v2.0.0");
    fixture.pin(&[("1.0.0", &v1), ("2.0.0", &v2)]);
    let installed = fixture.serve("v1.0.0", &[]).await;
    install::install(&fixture.source(), true, false)
        .await
        .unwrap();
    installed.abort();
    let releases = fixture
        .serve("v3.0.0", &[ReleaseSpec::published("v2.0.0")])
        .await;

    let mut git = test_gate::install(&plugins_dir().unwrap(), "command-observe");
    let shutdown = CancellationToken::new();
    let check = update_check::check_now(&shutdown, false);
    tokio::pin!(check);
    tokio::time::timeout(Duration::from_secs(90), async {
        tokio::select! {
            result = &mut check => panic!("check returned before fallback Git started: {result:?}"),
            entered = &mut git.entered => entered.unwrap(),
        }
    })
    .await
    .expect("fallback Git must reach the settlement gate");

    shutdown.cancel();
    assert!(
        futures_util::poll!(&mut check).is_pending(),
        "check must await the Git worker after cancellation"
    );
    git.release();
    let (updates, saved) = tokio::time::timeout(Duration::from_secs(15), check)
        .await
        .expect("fallback Git must settle after shutdown")
        .unwrap();
    assert!(updates.is_empty() && !saved);
    assert!(
        install::begin_operation().is_ok(),
        "Git must release its lease"
    );
    releases.abort();
}

#[tokio::test]
#[serial]
async fn auto_update_applies_clean_github_update() {
    let _home = isolate();
    let base = tempfile::tempdir().unwrap();
    let v2 = PLAIN_MANIFEST.replace("1.0.0", "2.0.0");
    make_bare_repo(
        base.path(),
        "acme",
        "upd",
        &[("aoe-plugin.toml", PLAIN_MANIFEST)],
    );
    // Branch tracking is now an explicit-ref opt-in: `@main` follows the default
    // branch (no release resolution), which these update-mechanics tests need.
    install::install("gh:acme/upd@main", true, false)
        .await
        .unwrap();
    let shutdown = CancellationToken::new();
    let (before, _) = update_check::check_now(&shutdown, true).await.unwrap();
    let s = before.iter().find(|s| s.id == "acme.upd").expect("present");
    assert!(
        !s.needs_update && s.error.is_none(),
        "fresh install is current: {s:?}"
    );

    // A clean (no consent change) newer version on the remote.
    push_new_commit(base.path(), "acme", "upd", &[("aoe-plugin.toml", &v2)]);
    let (after, _) = update_check::check_now(&shutdown, true).await.unwrap();
    let s = after.iter().find(|s| s.id == "acme.upd").expect("present");
    assert!(s.needs_update, "new commit detected: {s:?}");
    let rec = std::sync::Arc::new(RecordingNotifier::default());
    let notifier: std::sync::Arc<dyn auto_update::UpdateNotifier> = rec.clone();
    let summary = auto_update::sweep(Some(&notifier), false, &shutdown).await;
    assert_eq!(summary.applied, vec!["acme.upd".to_string()], "{summary:?}");
    assert_eq!(
        rec.applied.lock().unwrap().as_slice(),
        ["acme.upd".to_string()],
        "the host restarts the updated plugin's worker",
    );
    assert_eq!(
        Lockfile::load().unwrap().get("acme.upd").unwrap().version,
        "2.0.0",
    );

    std::env::remove_var("AOE_GITHUB_CLONE_BASE");
}

/// The manifest a capability-expanding update fetches.
fn with_net_cap_v2() -> String {
    PLAIN_MANIFEST.replace("1.0.0", "2.0.0").replace(
        "api_version = 2",
        "api_version = 2\ncapabilities = [\"net\"]",
    )
}

/// Install plain acme.upd from a local bare repo tracking `@main`, then push a
/// v2 that adds the `net` capability. Returns the temp base so the caller keeps
/// the repo alive.
async fn install_then_push_cap_update() -> TempDir {
    let base = tempfile::tempdir().unwrap();
    make_bare_repo(
        base.path(),
        "acme",
        "upd",
        &[("aoe-plugin.toml", PLAIN_MANIFEST)],
    );
    install::install("gh:acme/upd@main", true, false)
        .await
        .unwrap();
    push_new_commit(
        base.path(),
        "acme",
        "upd",
        &[("aoe-plugin.toml", &with_net_cap_v2())],
    );
    base
}

#[tokio::test]
#[serial]
async fn apply_update_grants_the_new_capability_set() {
    let _home = isolate();
    let _base = install_then_push_cap_update().await;

    let fingerprint = match install::preview_update("acme.upd", true).await.unwrap() {
        UpdatePreview::ConsentRequired { consent, .. } => consent.fingerprint,
        other => panic!("expected consent_required, got {other:?}"),
    };

    install::apply_update(
        "acme.upd",
        Some(fingerprint),
        true,
        install::OperationLog::Inherit,
    )
    .await
    .unwrap();

    assert_eq!(
        Lockfile::load().unwrap().get("acme.upd").unwrap().version,
        "2.0.0",
    );
    let reg = load_registry();
    let plugin = reg.get("acme.upd").expect("present");
    assert!(plugin.active(), "the approved update is granted and active");

    std::env::remove_var("AOE_GITHUB_CLONE_BASE");
}

#[tokio::test]
#[serial]
async fn apply_update_rejects_a_stale_fingerprint() {
    let _home = isolate();
    let _base = install_then_push_cap_update().await;

    // The user approved a different (stale) fingerprint than what is now fetched:
    // the apply must refuse rather than grant something never disclosed.
    let err = install::apply_update(
        "acme.upd",
        Some("sha256:stale||community".to_string()),
        true,
        install::OperationLog::Inherit,
    )
    .await
    .unwrap_err()
    .to_string();
    assert!(err.contains("changed since it was shown"), "got: {err}");
    assert_eq!(
        Lockfile::load().unwrap().get("acme.upd").unwrap().version,
        "1.0.0",
        "a rejected apply keeps the prior version",
    );

    std::env::remove_var("AOE_GITHUB_CLONE_BASE");
}

#[derive(Default)]
struct RecordingNotifier {
    needs_approval: std::sync::Mutex<Vec<String>>,
    applied: std::sync::Mutex<Vec<String>>,
}

impl auto_update::UpdateNotifier for RecordingNotifier {
    fn needs_approval(&self, plugin_id: &str, _reason: &str) {
        self.needs_approval
            .lock()
            .unwrap()
            .push(plugin_id.to_string());
    }

    fn update_applied(
        self: std::sync::Arc<Self>,
        plugin_id: String,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>> {
        Box::pin(async move { self.applied.lock().unwrap().push(plugin_id) })
    }
}

#[tokio::test]
#[serial]
async fn sweep_notifies_then_respects_a_dismissal() {
    let _home = isolate();
    let _base = install_then_push_cap_update().await;

    let fingerprint = match install::preview_update("acme.upd", true).await.unwrap() {
        UpdatePreview::ConsentRequired { consent, .. } => consent.fingerprint,
        other => panic!("expected consent_required, got {other:?}"),
    };

    // First sweep: not dismissed, so the consent-needed skip notifies.
    let rec = std::sync::Arc::new(RecordingNotifier::default());
    let notifier: std::sync::Arc<dyn auto_update::UpdateNotifier> = rec.clone();
    let shutdown = CancellationToken::new();
    auto_update::sweep(Some(&notifier), false, &shutdown).await;
    assert_eq!(
        rec.needs_approval.lock().unwrap().as_slice(),
        ["acme.upd".to_string()],
        "an undismissed consent-needed skip notifies",
    );
    assert!(
        rec.applied.lock().unwrap().is_empty(),
        "a skipped update restarts nothing",
    );
    assert_eq!(
        Lockfile::load().unwrap().get("acme.upd").unwrap().version,
        "1.0.0",
        "a skipped update keeps the prior version",
    );

    // After dismissing this exact version, a later sweep stays silent.
    install::dismiss_update("acme.upd", &fingerprint).unwrap();
    let rec2 = std::sync::Arc::new(RecordingNotifier::default());
    let notifier2: std::sync::Arc<dyn auto_update::UpdateNotifier> = rec2.clone();
    auto_update::sweep(Some(&notifier2), false, &shutdown).await;
    assert!(
        rec2.needs_approval.lock().unwrap().is_empty(),
        "a dismissed version does not re-notify",
    );
    assert!(
        rec2.applied.lock().unwrap().is_empty(),
        "a dismissed update restarts nothing",
    );

    std::env::remove_var("AOE_GITHUB_CLONE_BASE");
}

/// Damage to an installed plugin must not hide an edit to a file it runs, nor hold up the repair.
#[cfg(unix)]
#[tokio::test]
#[serial]
async fn a_damaged_install_hides_no_later_edit() {
    use std::os::unix::fs::PermissionsExt;
    let id = "acme.scripts";
    let manifest = |command: &str| {
        format!(
            "id = \"{id}\"\nname = \"Scripts\"\nversion = \"1.0.0\"\napi_version = 2\ncapabilities = [\"runtime.worker\"]\n\
             [runtime]\nkind = \"command\"\nsystem = true\ncommand = {command}\n"
        )
    };
    for damage in [
        "unreadable file",
        "broken manifest",
        "manifest without a.sh",
    ] {
        let unreadable = damage == "unreadable file";
        // Root reads every file.
        if unreadable && nix::unistd::geteuid().is_root() {
            continue;
        }
        let _home = isolate();
        let source = tempfile::tempdir().unwrap();
        let dir = write_plugin_dir(source.path(), &manifest("[\"sh\", \"a.sh\", \"z.sh\"]"));
        for file in ["a.sh", "z.sh"] {
            std::fs::write(dir.join(file), "original").unwrap();
        }
        install::install(dir.to_str().unwrap(), true, false)
            .await
            .unwrap();
        let installed = agent_of_empires::plugin::plugins_dir().unwrap().join(id);
        let toml = installed.join("aoe-plugin.toml");
        match damage {
            "broken manifest" => std::fs::write(toml, "[").unwrap(),
            "manifest without a.sh" => {
                std::fs::write(toml, manifest("[\"sh\", \"z.sh\"]")).unwrap()
            }
            _ => {
                let mode = std::fs::Permissions::from_mode(0o000);
                std::fs::set_permissions(installed.join("z.sh"), mode).unwrap();
            }
        }
        let preview = || async {
            match install::preview_update(id, true).await.unwrap() {
                UpdatePreview::ConsentRequired { consent, .. } => {
                    (consent.replaced_files, consent.fingerprint)
                }
                other => panic!("{damage}: repair needs explicit approval: {other:?}"),
            }
        };
        let apply =
            |token| install::apply_update(id, Some(token), true, install::OperationLog::Inherit);

        let (shown, stale) = preview().await;
        std::fs::write(installed.join("a.sh"), "edited").unwrap();
        assert!(apply(stale).await.is_err(), "{damage}");
        assert_eq!(shown.contains(&"z.sh".to_string()), unreadable, "{damage}");
        assert_eq!(std::fs::read(installed.join("a.sh")).unwrap(), b"edited");

        let (shown, token) = preview().await;
        assert!(shown.contains(&"a.sh".to_string()), "{damage}: {shown:?}");

        // A changed approval lists another file, with nothing changed on disk.
        agent_of_empires::session::update_config(|config| {
            let grant = config.plugins.get_mut(id).unwrap().grant.as_mut();
            let files = &mut grant.unwrap().run_files;
            files.insert("gone.sh".into(), "sha256:approved".into());
        })
        .unwrap();
        assert!(apply(token).await.is_err(), "{damage}");
        let (shown, token) = preview().await;
        assert!(shown.contains(&"gone.sh".to_string()), "{damage}");
        apply(token).await.unwrap();
        assert!(load_registry().get(id).unwrap().active(), "{damage}");
    }
}

#[tokio::test]
#[serial]
async fn unchanged_sources_repair_missing_or_stale_approval() {
    let _home = isolate();
    enum Damage {
        MissingGrant,
        ModifiedManifest,
        ModifiedWorker,
        PartialGrant,
    }
    for (index, (capabilities, damage)) in [
        ("[\"net\"]", Damage::MissingGrant),
        ("[]", Damage::MissingGrant),
        ("[\"net\"]", Damage::ModifiedManifest),
        ("[\"net\"]", Damage::PartialGrant),
        ("[\"runtime.worker\"]", Damage::ModifiedWorker),
    ]
    .into_iter()
    .enumerate()
    {
        let id = format!("acme.repair{index}");
        let source = tempfile::tempdir().unwrap();
        let runs_worker = matches!(damage, Damage::ModifiedWorker);
        let runtime = if runs_worker {
            "[runtime]\nkind = \"command\"\nsystem = true\ncommand = [\"node\", \"worker.js\"]\n"
        } else {
            ""
        };
        let manifest = format!(
            "id = \"{id}\"\nname = \"Repair\"\nversion = \"1.0.0\"\napi_version = 2\ncapabilities = {capabilities}\n{runtime}"
        );
        let dir = write_plugin_dir(source.path(), &manifest);
        let worker = dir.join("worker.js");
        if index == 0 || runs_worker {
            std::fs::write(&worker, b"original worker bytes").unwrap();
        }
        let dev = index == 0;
        install::install(dir.to_str().unwrap(), true, dev)
            .await
            .unwrap();
        assert!(matches!(
            install::preview_update(&id, true).await.unwrap(),
            UpdatePreview::NoUpdate { .. }
        ));
        install::set_enabled(&id, false).unwrap();
        let preview = install::preview_update(&id, true).await.unwrap();
        if index == 0 {
            let UpdatePreview::NoUpdate { fingerprint, .. } = preview else {
                panic!("unchanged source should remain current");
            };
            let installed_worker = agent_of_empires::plugin::plugins_dir()
                .unwrap()
                .join(&id)
                .join("worker.js");
            std::fs::remove_file(&installed_worker).unwrap();
            install::apply_update(&id, Some(fingerprint), true, install::OperationLog::Inherit)
                .await
                .unwrap();
            assert_eq!(
                std::fs::read(installed_worker).unwrap(),
                b"original worker bytes"
            );
        } else {
            assert!(matches!(preview, UpdatePreview::NoUpdate { .. }));
        }
        assert!(!Config::load().unwrap().plugins[&id].enabled);
        install::set_enabled(&id, true).unwrap();

        let installed = agent_of_empires::plugin::plugins_dir()
            .unwrap()
            .join(&id)
            .join("aoe-plugin.toml");
        match damage {
            Damage::MissingGrant | Damage::PartialGrant => {
                agent_of_empires::session::update_config(|config| {
                    let grant = &mut config.plugins.get_mut(&id).unwrap().grant;
                    if matches!(damage, Damage::PartialGrant) {
                        grant.as_mut().unwrap().capabilities.clear();
                    } else {
                        *grant = None;
                    }
                })
                .unwrap();
            }
            Damage::ModifiedManifest => {
                std::fs::write(&installed, format!("{manifest}\n# changed locally\n")).unwrap();
            }
            Damage::ModifiedWorker => {
                std::fs::write(installed.with_file_name("worker.js"), "edited").unwrap();
            }
        }
        assert!(load_registry().get(&id).unwrap().needs_reapproval());
        let before_manifest = std::fs::read(&installed).unwrap();
        let before_entry = serde_json::to_value(&Config::load().unwrap().plugins[&id]).unwrap();
        let fingerprint = match install::preview_update(&id, true).await.unwrap() {
            UpdatePreview::ConsentRequired { consent, .. } => {
                assert!(!consent.stays_active_if_declined);
                assert_eq!(consent.added_capabilities, consent.new_capabilities);
                assert_eq!(consent.replaced_files == ["worker.js"], runs_worker);
                consent.fingerprint
            }
            other => panic!("repair needs explicit approval: {other:?}"),
        };
        assert!(matches!(
            install::update_clean(&id).await.unwrap(),
            install::UpdateOutcome::Skipped { .. }
        ));
        // Everything but the edits: the token a preview gave before the worker was edited.
        let before_edit = fingerprint.rsplit_once('|').unwrap().0.to_string();
        for stale in [None, Some(before_edit)] {
            assert!(
                install::apply_update(&id, stale, true, install::OperationLog::Inherit,)
                    .await
                    .is_err()
            );
        }
        assert_eq!(std::fs::read(&installed).unwrap(), before_manifest);
        assert_eq!(
            serde_json::to_value(&Config::load().unwrap().plugins[&id]).unwrap(),
            before_entry
        );

        let report =
            install::apply_update(&id, Some(fingerprint), true, install::OperationLog::Inherit)
                .await
                .unwrap();
        assert!(report.granted);
        assert!(load_registry().get(&id).unwrap().active());
        assert_eq!(std::fs::read(&installed).unwrap(), manifest.as_bytes());
        let config = Config::load().unwrap();
        assert_eq!(
            config.plugins[&id].grant.as_ref().unwrap().capabilities,
            serde_json::from_str::<Vec<String>>(capabilities).unwrap()
        );
        assert_eq!(
            config.plugins[&id].source.as_deref(),
            dir.canonicalize().unwrap().to_str()
        );
        assert_eq!(config.plugins[&id].dev, dev);
        assert!(matches!(
            install::preview_update(&id, true).await.unwrap(),
            UpdatePreview::NoUpdate { .. }
        ));
        install::uninstall(&id).unwrap();
    }
}
