# Container Sandbox

A sandboxed session runs its agent in a private container with the project mounted at `/workspace`. Agent credentials are seeded into a private per-session store; containers do not share writable agent history. Claude Code shares only its credential file; see [Shared credentials](#shared-credentials).

Docker is the default. Podman and Apple Container are alternatives.

## Creating one

```bash
aoe add --sandbox .
aoe add --sandbox-image myregistry/custom:v1 .
aoe add --sandbox -l .
aoe add --no-sandbox .  # host session even with enabled_by_default on
aoe remove <session>
aoe remove <session> --keep-container
```

In the TUI, or the web wizard under **More options**, enable the sandbox toggle when creating a session. The TUI shows it when a container runtime is available; `Ctrl+P` on it sets a per-session image.

## Deleting a stopped sandbox

AoE does not start a stopped managed container to remove its worktree. A
host-writable worktree can be removed without starting the container. If
root-owned files block removal, purge reports the container and worktree path
and retains both for retry.

Verify that exact worktree and repair the blocking ownership or permissions
with elevated host permissions, then retry the same purge. Do not start the
managed entrypoint merely to clean up files. Do not remove ownership journals
or unrelated agent stores to bypass the refusal.

## Configuration

```toml
[sandbox]
enabled_by_default = false
# default_image unset: the aoe-sandbox image tagged with your AoE version
auto_cleanup = true
cpu_limit = "4"
memory_limit = "8g"
environment = ["ANTHROPIC_API_KEY"]
```

| Option | Default | Description |
|--------|---------|-------------|
| `enabled_by_default` | `false` | Auto-enable the sandbox for new sessions (except `aoe add --fork-from` and a Structured view fork of a sandboxed session, which inherit the source session's sandbox, the TUI's Terminal view fork of a sandboxed Claude session, which opens with the sandbox on, and the TUI's Structured view fork of a host session, which asks to run on the host instead). Overridable per project. `aoe add --no-sandbox` skips it for one non-fork session. If the sandbox is on this way but no container runtime is available, `aoe add` and the MCP `create_session` tool create a host session without a warning, unless `required` is on. |
| `required` | `false` | Refuse to create or start a session outside a sandbox (see [Requiring a sandbox](#requiring-a-sandbox)). Global only, and the dashboard can't change it |
| `default_image` | (unset) | Image to run. Unset runs the [`aoe-sandbox` image](#available-images) tagged with your AoE version |
| `allow_image_pull` | `true` | Let the web dashboard and the TUI pull a newer sandbox image on the host through the Daemon, as the daemon user. Off, they show the pull command to run instead. Global only, and the dashboard can't turn it on; pulling is always blocked in read-only and CityHall mode |
| `container_runtime` | `docker` | `docker`, `podman`, or `apple_container`. Global only; a profile or repo override is ignored |
| `auto_cleanup` | `true` | Remove the container when the session is deleted |
| `cpu_limit` / `memory_limit` | (none) | Per-container limits, e.g. `"4"` and `"8g"` |
| `environment` | `[]` | Env vars for the container (`KEY` or `KEY=VALUE`, see below) |
| `volume_ignores` | `[]` | Paths excluded from the project mount (see [Volume ignores](#volume-ignores)) |
| `volume_ignores_strategy` | `"anonymous"` | `"anonymous"` or `"named"` (see [Volume ignores](#volume-ignores)) |
| `extra_volumes` | `[]` | Additional volume mounts |
| `port_mappings` | `[]` | Published ports, e.g. `"3000:3000"` |
| `mount_ssh` | `false` | Mount `~/.ssh/` read-only |
| `selinux_relabel` | `false` | Append `:z` to every bind mount (Docker and Podman only) |
| `default_terminal_mode` | `"host"` | Where the paired terminal runs: `"host"` or `"container"` |
| `privileged` | `false` | Run privileged (`--privileged`) |
| `cap_add` / `cap_drop` | `[]` | Capabilities added or dropped |
| `security_opt` | `[]` | Security options, e.g. `seccomp=unconfined` |
| `extra_run_args` | `[]` | Extra arguments passed to container run, before the image |
| `shared_credential` | `"host_seed"` | `"host_seed"` or `"separate_login"`: where the credential an agent shares across its sandboxes comes from (see [Shared credentials](#shared-credentials)); applies to every agent with a sandbox login, today Claude. `"separate_login"` is not supported with Apple Container. Global only |

Docker and Podman honor every run-policy option. Apple Container honors `cap_add` / `cap_drop` and ignores `privileged` and `security_opt` with a warning; `extra_run_args` is passed through everywhere. Apple Container also ignores read-only mounts, including the `.git` overlays described in [Git config and hooks](#git-config-and-hooks), so an agent provider's credential files, such as the Vertex application default credentials, are mounted writable there.

A plugin Agent uses its declared configuration mounts and providers. A different
stored command does not grant another Agent's configuration or credentials.
Explicit custom Agent definitions and command overrides still take precedence.

When the session's agent declares [model providers](../plugin-api.md#provider-routing-api-76), AoE compares the provider variables and files a container holds with what a new one would get, `extra_run_args` included, and replaces the container when they differ (Apple Container: [refused](#when-aoe-replaces-a-container)). The launch fails and the container stays when AoE cannot tell, and the error says what to change:

- an `--env-file` that is missing, is not a regular file, or has a line the runtime refuses: fix the file or remove the argument;
- a Podman `--secret` or `--env-merge` that sets a provider variable: pass that variable with `-e` or `environment` instead;
- a mount of a provider's credential path that AoE also mounts, or one the runtime does not report in a form AoE can compare, such as a Podman overlay (`:O`) or a `--mount` of type `image`: remove it;
- a directory bind over that path that gains or loses `bind-nonrecursive`: undo that, or recreate the container;
- a bind over a parent of that path that is added, changed or removed while AoE cannot see the files the runtime binds, as with a remote engine, a Docker socket AoE does not recognize, a source that exists only in the VM of Docker Desktop, OrbStack, Rancher Desktop, Colima or a Podman machine, a source outside the home directory on Colima, or Docker Desktop or Rancher Desktop used from a WSL distribution: undo that, or recreate the container;
- a provider variable nothing sets while the session's image is not present locally, so the image may set it: pull the image;
- a proxy variable a provider declares that Docker's `config.json` sets for some daemons only, or that a remote Podman may forward: set it with `-e`;
- a provider variable the container holds that no source AoE reads set when it was created, such as `[containers] env` or `env_host` in Podman's `containers.conf`: set it with `environment` or `-e`, or take it out of that file and recreate the container, which still holds it;
- a mount over a provider's credential path with no such source, such as `volumes` or `mounts` in `containers.conf`: mount the file with `extra_volumes` instead, or take it out of that file and recreate the container;
- on Podman, a volume the image declares over a provider's credential path inside another mount, because `image_volume_mode` in `containers.conf` decides whether a new container gets it: state the mode in `extra_run_args`: `--image-volume=ignore` leaves your mount visible, `--image-volume=bind` (or `anonymous`) puts an empty volume over it, and any other value is refused;
- a provider variable or mount that the container's own image may have brought, when that image can no longer be read: recreate the container.

### When AoE replaces a container

A launch replaces the session's container when it was built for another agent, for other provider variables or files, or before a change to how AoE stores agent data. What the old container holds outside its mounts goes with it, so AoE removes it only once the new one runs:

- **Docker and Podman:** AoE gets the new image, runs the `before_start` hooks, stops the old container and renames it, then creates the new one. The old one becomes `old-<name>`; `tool-<id>-<name>` after a tool switch when nothing on it says which tool it was built for, so only that tool gets it back; or `moved-<name>` when it must not run again. If the new container does not start, or a Terminal launch fails before the agent's terminal opens, the old one is kept; the next start tries again. After a tool switch that fails before the new tool runs, the session stays on its current tool. A switch to another Structured agent or [provider](../structured-view.md#switching-provider) keeps the old container until the agent has opened its conversation and the switch is saved, and one that fails, or that a crash of the Daemon cuts off, takes it back, at the next start at the latest. A renamed container you see in between is removed once a later start sees the new one running, or with the session. If the new one does not stay up, AoE keeps both and names them. After a tool switch that failed, a switch back uses the old container again.
- **Apple Container:** it cannot rename a container, so AoE keeps the old one and refuses the launch. Recreate the container to go on. AoE also refuses a switch to another tool, or to a [provider](../structured-view.md#switching-provider) or structured view agent that needs other variables or files, and the session stays on what it has. Recreate container does not help there: to switch, stop the session, remove the container with `container delete <name>`, then switch again. A switch that fails then, or that a crash of the Daemon cuts off, leaves no container behind: AoE removes the one it created, at the next start at the latest.

Renaming a session's worktree and attaching a project change the folders the container mounts, so it cannot run again afterwards. Files the session wrote outside its mounted folders are lost with it. AoE therefore asks first, whatever the runtime: the web dashboard and the TUI show a question, and the CLI refuses until you run the command again with `--remove-container`. If you keep the container, nothing changes.

If the runtime the container was built on does not answer, for example another `DOCKER_HOST` that is down, a rename, a worktree name or an attach that moves the folder asks a different question: whether to leave the container behind. AoE cannot stop it. If you go on (`--leave-container` in the CLI), AoE forgets it and tells you its name, so you can remove it yourself, and the session gets a new container when it next starts. The old one stays there with the files the session wrote outside its mounted folders, and if it still runs, programs in it can keep changing the session's folder. To avoid that, start the runtime and try again. Agreeing to leave a container never removes one: if the runtime answers again first, AoE asks whether to remove it. A runtime that answers still refuses a container that runs. A restore removes no container, so it does not ask: it goes on and tells you where the container was left.

When the change goes on:

- **Docker and Podman:** AoE renames the stopped container to `moved-<name>` and removes it once a later start sees a new one running. If the rename or attach fails and the folder is still where it was, AoE gives the container its name back. An engine in a VM on this machine, such as Docker Desktop, can keep hold of a stopped container's folder. There, AoE removes the container before the change.
- **Apple Container:** AoE removes the container before the change.

Moving a session to the trash stops its container and keeps it, and the worktree stays where it is until you restore or permanently delete the session. A restore gets both back. If AoE recovers a checkout that was already moved to the trash, it keeps the recorded container endpoint unless that endpoint confirmed that the container is absent. Restore and permanent deletion can still report or act on it.

A rename is refused while the container of a terminal session runs, and an attach during a turn; moving a session to the trash stops it whatever it is doing. Recreating the container does not help, because the new one blocks too.

To recreate a container, choose **More > Recreate container** in the session's context menu in the web dashboard. The TUI and the CLI have no such action: there, remove the container with the runtime's own command and start the session again. Removing a container loses what was written outside its mounts. A container left on a previous runtime address is protected until a start actually reuses it; Recreate alone does not authorize deleting it.

A Podman container created before AoE recorded these sources is also kept when it holds a provider variable or mount that a new one would not get: recreate it once. On Docker AoE replaces it, and on Apple Container it refuses the launch.

AoE recognizes an unchanged bind by digests of its source and of the file that source leads to, which it records at creation, because an engine can report another path than the one it was given, and a symbolic link can lead to another file since. Where AoE sees the files the runtime binds, a container whose bind went through such a link is replaced; when the link was bound over a parent of the credential path and no longer brings the file, the launch is refused. A container without that record keeps a bind when Docker Desktop or Rancher Desktop reports a path of its own making for it, as they do in a WSL distribution: recreate the container if you changed that source.

If `containers.conf` also supplies a value or mount that you withdraw from AoE, or that an updated image drops, AoE replaces the container once and then refuses the next launch, because the new container holds it with no source AoE reads.

AoE creates containers with `--init`, so PID 1 is a small init that cleans up orphaned processes and passes on the stop signal. An image whose `ENTRYPOINT` must itself be PID 1, such as s6-overlay or systemd, needs `extra_run_args = ["--init=false"]`. AoE also leaves `--init` out when `extra_run_args` sets `--pid` or `--systemd`. Podman takes its init program from the host, usually the `catatonit` package. If Podman finds no init program or shares the PID namespace through `containers.conf` or a pod, or if Apple Container is older than 0.10.0, AoE logs a warning and creates the container without an init.

### When the runtime address changes

A Session start uses the configured runtime and address. When that changed since the Session's container was built, for example because of `CONTAINER_HOST`, `DOCKER_HOST`, the default connection or `container_runtime`, the Session starts in another container there. The dashboard, the TUI and the CLI then warn and name the old container and its address, or every address when more than one was left.

- **The old container** may still be running on the Session's folder, and holds any files saved outside the mounted folders. Deleting the Session with its container removes the old one too, or says where it may remain.
- **To go back to it,** set AoE to use its address again, then restart the Session. **Recreate container** also keeps it until a start actually reuses it. If changed agent, provider or mount settings require a replacement, Docker and Podman keep the returned container next to the new one. A failed start or another Recreate does not remove that protection. If both containers already exist, AoE keeps both, warns about it, and refuses Recreate container until you remove one.
- **If the runtime route or container changes during Recreate**, AoE keeps the containers and asks you to check the runtime and retry. It does not remove a different container that takes the same name. With local Podman, the same address can refer to different stores. Restore a route where AoE can verify the store before retrying. Do not remove a container by name alone.
- **If a returned container still mounts the old folder of a renamed Structured Session**, AoE keeps it and refuses to use it. It does not move the folder or change the container's mounts. Verify the exact container ID and the engine or store named in the refusal. Back up any files saved outside its mounted folders to a safe location before stopping and explicitly removing just that container with the runtime's own commands. Then start the Session on that engine. Removing the container deletes its outside-mount files; retrying Recreate is not permission to remove it.
- **Apple Container cannot rename the returned container.** If it needs replacing, follow the same backup and manual removal steps, using the exact name from the refusal on the same Apple Container route (`container stop <name>`, then `container delete <name>`). Repeating Recreate does not delete it or resolve the refusal.

The TUI shows each new warning once; dismissing it in a browser hides that occurrence in every browser. These acknowledgements are independent and are saved by the selected Daemon, including for a remote TUI. A later start that leaves a container behind produces a new occurrence even when the warning text is unchanged. CLI prompt commands print notices supplied with their direct result or failure, without extra notice-only runtime or snapshot reads before submitting a prompt that may only be queued. If the reply is lost, the notice can be lost too; the Session's warning remains available in the dashboard and TUI.

The usual container name is `aoe-sandbox-` followed by the first eight characters of the Session ID; `docker -H <address> ps -a` or `podman --url <address> ps -a` lists it. The warning identifies a container left on another address by its ID. A local Podman that now uses another storage folder counts as another address, and the warning names the folder of the old one. A container kept next to the current one is named exactly when AoE can verify its name. Otherwise, check the engine before removing anything.

## Requiring a sandbox

```toml
[sandbox]
required = true
```

With `required` on in the global `config.toml`, the Daemon refuses to create or start a session outside a sandbox, whether the request comes from the CLI, the TUI, the web dashboard, MCP or a plugin. No profile, project or repository can turn it off. A new session that names no choice is sandboxed, and without a working container runtime it fails instead of falling back to the host. `POST /api/sessions` still has to ask for one with `"sandbox": true`, except for a Structured view fork of a sandboxed session. `aoe add --fork-from`, and Structured view Fork in the dashboard and the TUI, follow their source session, so forking a host session is refused. A Terminal view fork of a host Claude session is refused too, while one of a sandboxed Claude session works. A plugin's `sessions.create` and a suggestion's Start are always sandboxed, including from a preset saved with the sandbox off.

Only `required` itself is read for this, so a mistake elsewhere in `config.toml` does not block host sessions. A `config.toml` that cannot be parsed, or a `required` that is not `true` or `false`, refuses them, since it may hold the requirement.

An existing host session can still be read and deleted, but not started or restarted, and edits that restart it are refused: attaching a project that moves it, or a rename or profile move of one in Structured view. Turning `required` on ends nothing by itself, but a host session that is already running may end the next time something stops it, and can't start again. Besides stopping it yourself, that includes:

- an idle timeout: `acp.auto_stop_idle_secs` in Structured view, an hour by default, or [`session.auto_stop_idle_secs`](configuration.md) in Terminal view, off by default
- a Terminal view restart that was already under way when the setting turned on
- a Daemon restart after which the Daemon can't reconnect to its Structured view worker, for example because an AoE update changed how they connect

AoE checks the setting before some stops, such as a Structured view restart you ask for, and refuses them instead, but that is best effort. To keep a host session's work, finish it before you turn `required` on.

A message for a host session in Structured view is accepted only while its worker is running or can be reconnected. Otherwise prompts, queued messages and scheduled messages are refused and not kept. Messages saved earlier stay saved, and scheduled ones can still be cancelled.

CityHall mode only creates host sessions, so it cannot create any while `required` is on.

This covers sessions started through AoE. It does not restrict someone who can edit the config or run an agent directly, and host hooks and host terminals still run on the host.

## Volume mounts

### Automatic mounts

| Host path | Container path | Mode |
|-----------|----------------|------|
| Project directory | `/workspace` | RW |
| `<repo>/.git/config`, `config.worktree`, `hooks` (bare repo: the same names in the bare dir); for a linked worktree also its `.git` file and the admin dir's `commondir`, `gitdir` and `config.worktree` | the same path under the repo's mount | RO (none on Apple Container) |
| `~/.gitconfig` | `/root/.gitconfig` | RO |
| `~/.ssh/` (with `mount_ssh`) | `/root/.ssh/` | RO |
| The session's artifact dir | `/aoe/artifacts` | RW |
| `<agent config>/sandbox-v2/<instance-id>/` | the agent's config path, e.g. `/root/.claude/` | RW |
| `~/.claude/sandbox-v2/.credentials.json` | `/root/.claude/.credentials.json` | RW |

### Git config and hooks

Git runs a repo's hooks and config-defined commands (`core.sshCommand`, `credential.helper`, `core.fsmonitor`) on whichever machine invokes it. AoE and your own terminal run git on the host against the same repo the sandbox mounts, so a writable `.git/config` or `.git/hooks` would let code in the container execute on the host. AoE therefore mounts both read-only, over the writable repo mount, for the session's repo, including the main repo of a worktree. Apple Container cannot mount read-only, so it gets no overlays: the repo's `.git` stays writable from the container, and AoE never runs repo hooks on the host on any runtime, `git worktree add` included. Your own terminal still runs hooks the sandbox wrote, so on Apple Container treat the repo's `.git` as untrusted after a session.

Inside the container, commands that write `.git/config` fail, for example `git remote add`, `git push -u` (the push succeeds, recording the upstream fails) and `git branch --set-upstream-to`, `git sparse-checkout` and `git worktree repair`. Run them on the host. Each overlay is a single-file bind mount and git writes files by rename, so after such a host-side change the container can keep showing the old config until the session restarts. Commits and refs are unaffected, and so are checkouts of existing local branches. Creating a branch with upstream tracking, for example `git checkout -b feature origin/main` or `git switch -c feature origin/feature`, can fail because git records the tracking setup in `.git/config`. Installing hooks from inside the container is not possible; install them on the host. Protection covers the session's repository, a worktree's main repo and each workspace repo. A repository nested inside the project directory (a submodule, a vendored clone, or one the sandbox creates) is not protected: running git inside it on the host can execute what the sandbox wrote. Hooks in a writable checkout path (`core.hooksPath=.githooks`) are not protected, so do not point `core.hooksPath` into the checkout of a sandboxed repo.

Containers created by an older AoE keep a writable `.git` until you recreate the session. AoE's own host git calls also ignore repo-local `core.fsmonitor`, `core.sshCommand`, `credential.helper`, the `ext::` transport and, except for `git worktree add`, hooks. Set `core.sshCommand` and `credential.helper` in your global git config; repo-local values are not used by AoE.

### Volume ignores

`volume_ignores` accepts literal paths relative to each workspace root, or glob patterns (`*`, `?`, `[` or `]`) expanded when the session is created. Literal mounts shadow paths even if they do not exist yet.

```toml
[sandbox]
volume_ignores = ["node_modules", "target", "**/bin", "**/obj"]
```

A glob is a point-in-time snapshot: directories created later inside the container are not shadowed. List known paths literally or recreate the session for new matches. The TUI and web dashboard confirm this once before sandbox creation.

### Volume ignores strategy

The default `"anonymous"` strategy can expose ignored host directories under
macOS Docker Desktop's VirtioFS. Use `volume_ignores_strategy = "named"` for
deterministic Docker/Podman volumes stored inside the VM. Apple Container falls
back to anonymous volumes with a warning.

Named volumes follow their mount paths. Moving a worktree starts fresh caches;
the next session start removes the volumes left at its old paths. Other
orphaned volumes remain untouched. Inspect `docker volume ls -q --filter name=aoe-vi-`
for Docker or `podman volume ls -q --filter name=aoe-vi-` for Podman.
Remove only volumes you recognize.

Session deletion reclaims named volumes only after their container is removed
or confirmed absent. A failed container removal retains them for retry.

## Environment Variables

Each `environment` entry is a bare `KEY` (pass the host value through) or `KEY=VALUE`. A value starting with `$` reads a host variable (`$$` escapes a literal `$`), so secrets can live in your shell profile rather than in `config.toml`; an unset variable is skipped. Keys must match `[A-Za-z_][A-Za-z0-9_]*`; anything else is dropped with a warning. A `KEY=VALUE` literal reaches only the container, through an env-file, so it cannot contain a newline.

```toml
[sandbox]
environment = [
    "ANTHROPIC_API_KEY",              # pass through from the host
    "GH_TOKEN=$AOE_GH_TOKEN",         # read AOE_GH_TOKEN, inject as GH_TOKEN
    "CUSTOM_API_KEY=sk-sandbox-key",  # literal value
]
```

To mint a short-lived value on the host at launch instead, use [`host_hooks.before_start`](configuration.md#host-hooks). Host (non-sandboxed) sessions read the top-level [`environment`](configuration.md#host-environment) list instead; the two are disjoint.

## Folder trust

Claude Code, Codex and Gemini need a trusted directory before launch. AoE pre-trusts the staged container config for Claude Code in every sandbox, and for Codex and Gemini only in YOLO mode.

Trust activates the repo's `.claude/settings.json`, including hooks and permission rules; `.mcp.json` still asks per server. For host sessions, see `session.pre_trust_agent_folders` in [Configuration](configuration.md#session).

Custom wrappers must keep the managed container config path and AoE's config-dir variables. `session.agent_config_dir` names the host root; each sandbox gets a private child. Do not shadow its managed mount with `sandbox.extra_volumes`; AoE warns about overlapping source paths during preparation. Host-only account selection stays outside the sandbox.

## Available images

Two official images are available:

| Image | Contents |
|---|---|
| `ghcr.io/agent-of-empires/aoe-sandbox` | Supported agent CLIs, git, ripgrep and fzf |
| `ghcr.io/agent-of-empires/aoe-dev-sandbox` | Base image plus Rust, uv, Node.js LTS and GitHub CLI |

Each release publishes both as `:<version>` (e.g. `:1.19.0`), `:<major>.<minor>` and `:latest`. With `default_image` unset, AoE runs `aoe-sandbox:<version>` for the version you are running (`aoe --version`), so upgrading AoE also moves new sandboxes to the matching image. AoE pulls an image only when it is missing locally, so a pinned `:latest` keeps whatever copy was pulled first. Upgrading unpins a stored `default_image` that is exactly the old `ghcr.io/agent-of-empires/aoe-sandbox:latest` default; a profile keeps it as `""`, which also means automatic. Existing sessions keep the image they were created with.

A profile inherits the global `default_image`. To use the automatic image in a profile while the global one is custom, set `default_image = ""` under `[sandbox]` in that profile's `config.toml`; clearing the field in the TUI's profile scope removes the override and inherits instead.

If the matching tag cannot be pulled (right after a release, before the image is published, or offline), AoE uses the `:<major>.<minor>` tag instead, local or pulled. The session keeps that image, and AoE never pulls it again, so it does not pick up later updates to that tag. This also applies to a session created with `--sandbox-image` or the API's `sandbox_image` naming the exact tag of your version while no `default_image` is set. A nightly build uses `aoe-sandbox:nightly` and has no fallback. A pull that times out counts as failed, so the worst case waits for two pulls. If neither tag is available, session start fails naming both: retry later, or set `default_image` to an image you have locally.

Use the dev image per session with `aoe add --sandbox-image ghcr.io/agent-of-empires/aoe-dev-sandbox:latest .`, or set `[sandbox] default_image`.

When a newer version of the image a Sandbox uses is published, the web dashboard shows a **Sandbox image update available** banner at the top (while update checks are on, `[updates] update_check_mode`). **Update now** pulls it on the host with your `container_runtime`, as the daemon user. While it downloads, the banner shows its progress as layers done of layers known, and **Cancel** stops the pull; if the Daemon refuses the Cancel or can't be reached, the banner says it couldn't cancel, with the reason under **Details**. Hiding the banner with × leaves an **Image** chip in the top bar that shows the progress and brings the banner back. The chip also shows the progress while a more urgent banner covers this one. When the pull ends, the banner returns with its outcome: the image updated (new Sessions use it), the update cancelled (Sessions keep the current image, with **Update now** to start again), or the pull failed, with its output under **Details**. When the dashboard can't pull (`allow_image_pull = false`, read-only or CityHall mode), the banner shows the pull command to run instead. The check is cached, so the banner can take up to an hour to appear after a release.

While a sandbox is in use (`enabled_by_default` is on, or a session is sandboxed), the TUI shows the Daemon's offer on its update bar, as the dashboard shows its banner. It pulls under the same rules as the dashboard (`allow_image_pull`, read-only and CityHall mode). Press `u` (`Ctrl+U` with strict hotkeys) and confirm to pull it, and the bar follows the pull's progress. `Ctrl+X` hides a running pull, whose progress stays on the shortcut bar, or clears its outcome; to cancel it, press `Ctrl+E`, then `y` within 3 seconds. A Daemon from an earlier aoe doesn't name its pulls, so the TUI shows its pull but can't cancel it. The TUI and the dashboard see the same offer and the same pull. The TUI shows a dashboard pull of the Daemon's default sandbox image while it runs and a sandbox is in use, and an outcome only for a pull it started or saw running. While the TUI still shows an earlier outcome, a dashboard pull waits until you clear that outcome: any key clears a finished update, and `Ctrl+X` clears a failed or cancelled one. Dismissing the update in either clears it in both, since the Daemon keeps the dismissal: a TUI on a remote Daemon dismisses it on that Daemon, and that Daemon's dashboard shares it. If the Daemon can't save it, the TUI hides it for that session only and says so.

A create can also pull the latest image first, under the same rules: the New Session dialog offers **Pull latest image first** for a Structured view Sandbox with an update available, and the API takes `pull_latest_image` (see [POST /api/sessions](../api.md#post-apisessions)). While the image is already downloading, the dialog offers **Wait for the update** (the Session starts on the new image when the download finishes) or **Start now on the current image** instead.

A session keeps the container it was created with, so pulling a newer image only affects new sessions. To move an existing sandboxed session onto the current local image, open its context menu in the web dashboard and choose **More > Recreate container**, or use **Recreate container** on the structured view's [adapter error screen](../structured-view/troubleshooting.md#an-adapter-is-missing-or-too-old). When AoE removes the current container, anything outside the working directory and the mounted folders is lost, including tools installed inside the container, and a running turn stops. Recreate container is also the recovery when a structured-view launch is refused because the project directory is no longer the one the current container was created against (it was replaced, or its device number changed); a workspace identity mismatch itself leaves the container intact. For a returned container that still mounts an old folder, follow the [manual recovery steps](#when-the-runtime-address-changes) instead. If `extra_volumes` overrides the workspace mount, the launch fails naming the override: correct it first, since recreating with the same configuration fails the same way.

Restarting a sandboxed session stops the old Agent in the container and every process its launch started there, backgrounded ones (dev servers, watchers) included, before the new Agent starts. A process that clears its environment (`env -i`, some daemonizers) isn't found and keeps running, as does anything an earlier launch left behind. If the stop fails, the restart goes ahead and the daemon log names the container; stop what is left with `<runtime> stop <container>`.

## Custom Docker Images

Extend either image for project dependencies:

```dockerfile
FROM ghcr.io/agent-of-empires/aoe-sandbox:<version>
RUN apt-get update && apt-get install -y python3 python3-pip \
    && rm -rf /var/lib/apt/lists/*
```

Build and select it:

```bash
docker build -t my-sandbox:latest .
aoe add --sandbox-image my-sandbox:latest .
```

Alternatively set `[sandbox] default_image = "my-sandbox:latest"`; push it to a registry if another host needs it. A custom image used with structured view must include the agent's ACP adapter or the handshake fails.

For a custom agent whose wrapper points the CLI at another directory, name that host root in `session.agent_config_dir` and declare its native CLI with `session.agent_execution_as`; `agent_detect_as` selects status and ACP adapter behavior, not native-store ownership. A foreign declared root without a provable native identity is opaque during sandbox seeding. See [Custom agents](configuration.md#custom-agents). AoE stages a per-session child of that root and mounts it at the agent's canonical container path. Do not add an `extra_volumes` entry for that path, which would shadow the managed mount (AoE warns when one does), and leave the config-dir variables AoE sets in place inside the container.

## Per-session agent stores

Each sandboxed session gets its own agent store on the host, under
`sandbox-v2/<instance-id>` inside the agent's config directory (for example
`~/.claude/sandbox-v2/<id>`). AoE builds that store from the configuration it
declares for the agent: its config files, credentials and authored resources.
The host's native history is never imported, so a session's transcripts,
caches and logs start empty and belong to it alone. A host file AoE does not
declare for that agent, such as one you wrote yourself, stays on the host
instead of being copied. Claude's plugin `.in_use` markers, which only track
host processes, are skipped too. The container mounts the
store at the agent's usual config path, so credentials, hooks and conversation
history belong to one session and `aoe` can resume the right conversation.
Publication is certified only after that declared projection has been staged,
synced and atomically installed. The resulting physical-root certificate binds
the store to its instance; an unproven store is never treated as disposable.

A session keeps the store it was given for as long as AoE can still prove it
wrote that store. When it cannot, each of its content roots is moved intact
under `.aoe-sandbox-recovery/<transaction>/<index>/original` beside the agent's
config directory and a fresh store is seeded in its place, with the session's
original left alone. AoE carries Claude `projects/`, Codex `sessions/` and
`archived_sessions/`, and OpenCode `opencode.db` with its WAL and SHM
from a retired store. It also carries only a uniquely attributable Gemini
`tmp/<project>/chats` session file, Kimi session directory plus its live
index entry, or Prime session file with a matching root header in the managed
`sessions/` directory. Carried conversations keep their native IDs. Claude,
Codex and OpenCode can also continue a structured session backed by that store;
Gemini, Kimi and Prime start a fresh ACP session because carrying the native
conversation does not prove that `session/load` can recover the ACP ID. Missing,
deleted or ambiguous matches remain in recovery and have their IDs reset. Pi,
OMP, Hermes and other unverified conversation histories remain in recovery
instead of being copied.
Host native history is never imported. The next start names retained originals;
isolated history is not replayed automatically.

Sessions created under the older shared-store layout move to a private store the next time they start. Once every session that used the shared store has moved, AoE preserves that store intact under `.aoe-sandbox-recovery/v027-<transaction>/original` instead of deleting it. A session that already had a private store receives only the shared store's top-level configuration and credentials, not its directories of caches, logs, plugins, or unrelated conversation history. If a live sandbox can see the recovery directory, preservation is deferred until that mount is gone.

The first start can therefore be slower. The Daemon prepares the store within
the existing ensure, start or restart operation; the TUI displays its progress
and attaches only after the canonical result. An unavailable Daemon never
triggers a local copy or launch. Cancelling an attachment does not roll back a
copy already in flight, and reconnecting does not repeat the operation.
Other sessions remain controllable while preparation runs.
`aoe migrate` moves every eligible session at once. Trashed and archived
sessions keep the shared store until they are started again.

A sandbox still running during an upgrade remains pending: transcript capture
pauses until it is stopped, isolated and launched again. If native configuration
changes throughout isolation, that session also remains pending.
`aoe migrate` continues with other sessions, names the sandboxes whose native
history isolation was deferred, and exits with a nonzero status. Address the reported
blockers, such as stopping a sandbox container and its structured runner, then
run `aoe migrate` again. A running sandbox whose mounts
AoE cannot prove clear of `.aoe-sandbox-recovery` holds back moving any original
there, and `aoe migrate` names it; launches that retire no original proceed.
In the Daemon's environment, `AOE_DEFER_SANDBOX_MIGRATION=1` skips the move for
that launch. A running sandbox carries on on the shared store; a stopped one
cannot start until its store has moved. Relaunch the Daemon without this variable,
or stop it and run `aoe migrate` before launching the session.

### Shared credentials

Claude Code rotates refresh tokens and invalidates the old token, so per-session credential copies would log each other out. All Claude sandboxes mount `sandbox-v2/.credentials.json`; login or refresh in one reaches all. Conversation stores remain private.

When the shared file holds no credential, the next start or refresh seeds it from the freshest macOS Keychain entry, host `.credentials.json`, or earlier session-store copy (in `host_seed` mode). Once populated, the host never replaces it automatically; the sandboxes have their own refresh chain. Fresher sandbox credentials from an earlier layout are folded in at that session's next start.

Claude Code empties both tokens after failed authentication, making the shared file eligible for seeding again (in `host_seed` mode). Simultaneous refreshes can still conflict: the losing container may empty the shared file and lose the winner's new token.

To seed from a new host login, stop every Claude sandbox, delete only `sandbox-v2/.credentials.json`, and start one. Older containers are replaced when stopped (on Apple Container, recreate them); a running one must be stopped before relaunch. `/logout` in any sandbox revokes all sandboxes' tokens but cannot remove the mounted file; log in again to replace the revoked credential.


#### Separate sandbox login

By default the shared file starts from the host's own token, so the first side to refresh logs the other out once. With `shared_credential = "separate_login"` under `[sandbox]` the sandboxes hold a login of their own. A host refresh or logout never touches it, and a sandbox refresh or logout never touches the host. AoE never reads the host file or the Keychain for it, and only creates the shared file empty when it is absent. The setting applies to every agent that declares a sandbox login; today that is Claude.

Log in once with [`aoe sandbox login`](../cli/reference.md#aoe-sandbox-login), by pressing Log in on the dashboard (Settings, Sandbox, or the banner of a session that waits for it), or by running "Log the sandboxes in" from the TUI command palette (Ctrl+K). It prints a sign-in link and reads the code shown after you sign in. The login lands in the shared file every sandbox of that agent mounts.

- The file belongs to a profile and tool. A session of profile `work` running tool `T` waits for `aoe sandbox login -p work --tool T`; a session with its own command for the tool waits for `aoe sandbox login --tool T --command <command>`. The "sandbox login required" message prints the exact command.
- Without `--tool`, the login is for the profile's default tool when it has a sandbox login, else the only agent that has one. `--check` reports whether a login is needed, and `--force` logs in again.
- A launch that needs the login stops with "sandbox login required". A Structured view session then starts by itself after the login, and prompts and messages sent to it meanwhile are kept. A terminal session does not: nothing is queued, so start it again or resend the message after the login.
- A launch that does not use the shared credential is not held: an API key in the sandbox environment or in the request that spawns the session, a Bedrock or Vertex provider, or a key a `host_hooks.before_start` hook produces. Such a hook runs ahead of the container start only when the launch would otherwise be refused, or when a launch is about to replace a running container for its agent's provider settings; that run is the one the container comes up with, and its result is checked as the launch's was, so a launch it would hold replaces nothing. It is cut off after 120 seconds, and must not call back into the daemon about its own session (the call would wait for the hook it came from). If it fails, the launch reports that error instead.
- A credential that fails to authenticate is emptied for all sandboxes and is not seeded again; log in again. `/logout` in a sandbox ends the sandbox login for all of them.
- The shared file is writable from every sandbox of that agent, so any sandbox can replace the login for all of them. Share one file only between sandboxes that trust each other.
- Apple Container cannot run the login helper, so `separate_login` is refused there at once, and `aoe sandbox login` says so.

AoE leaves an existing file as it is, so an install that was seeded from the host keeps the host's token after the switch. To switch, stop the sandboxes, delete `sandbox-v2/.credentials.json`, set the option and run `aoe sandbox login`. The option is global only: a profile cannot override it, because every profile that uses the same agent config directory shares the one file. Profiles with their own directory via `session.agent_config_dir` have separate shared files, but still follow the one global value.

MCP servers hold credentials of their own. A plugin can rewrite what a sandboxed session receives with the [`mcp.rewrite` hook](../plugin-api.md#hooks). AoE does not copy host MCP definitions into a Claude sandbox's agent store (`.mcp.json` files inside the copied Claude `plugins/` directory are copied as they are), but other agents' MCP-bearing config files are still copied verbatim, so for those agents the hook alone does not keep host MCP secrets out of the sandbox.

### Reclaiming stores

Permanently deleting a sandboxed session removes its store along with its
container only after AoE can prove it owns the native content. An unproven
original is preserved rather than deleted, so a failed delete cannot destroy
content nothing could restore. Reclaim identifies orphan stores by checking live
sessions and retained purge owners across every profile and existing app
namespace; stores stranded before certification, by a delete that kept its
container, or by a delete that failed part-way are found by their instance id
resolving in no profile:

```bash
aoe sandbox reclaim            # report what would go, and how much it frees
aoe sandbox reclaim --delete   # remove it
```

The report is the default because a store holds a copy of the agent's
credentials. A store is removed only when no container for it exists under any
installed runtime: a stopped container can be started again, and nothing a
reclaim can hold would stop it. A store is also kept when a runtime cannot be
asked, and when it was written to in the last fifteen minutes, since a store is
seeded before the session that owns it is recorded. The pass refuses to run
while a store move is in flight or an existing namespace has a missing,
unreadable or unsupported purge-ownership journal. Failed irreversible purges
retain their stores even when the session row no longer exists.

A session still on the legacy shared store has no private store to reclaim; deleting it leaves the shared store for migration. The shared Claude credential file `sandbox-v2/.credentials.json` belongs to no session and is not reclaimed; remove it manually only after the last Claude sandbox is gone.

## Host loopback services

On Docker Desktop, OrbStack and Podman machine, a sandbox container reaches services bound to the host's `127.0.0.1` through `host.docker.internal` or `host.containers.internal`, and the host sees a loopback peer. Treat every host loopback listener as reachable by sandboxed code. For this reason `aoe serve --auth none` requires `--behind-proxy` or `--tailnet`; the default token auth and `--auth passphrase` stay safe against containers.

## Worktrees

Git worktrees need the bare repo pattern so the container can reach the repo's git directory. See [Worktrees](worktrees.md#bare-repos).

## Troubleshooting

### Container killed (OOM)

For Docker, without `--rm`, an OOM-killed container stops but remains available to inspect. Before deleting the session, run `docker inspect <container>` and check `State.OOMKilled`. `sandbox.extra_run_args` can add `--rm`, which removes the container on exit. Docker Desktop runs containers in a Linux VM with a configurable memory ceiling. The VM's kernel can kill containers when memory runs out.

Check Docker Desktop's configured VM memory under **Settings > Resources > Advanced** before choosing `[sandbox] memory_limit`. Raise the VM allocation if needed, and give each container an explicit limit no larger than the VM's available memory. `docker stats --no-stream` shows the limit a running container got. With Docker Engine running directly on Linux, there is no Desktop VM ceiling; a container limit can stop one container from taking all the host's RAM.

### Sandboxed OpenCode fails to start after a container-image upgrade

**Symptoms:** After bumping the sandbox container image, launching or resuming a sandboxed OpenCode session fails on boot with a drizzle or SQLite migration error (e.g. `no such column`, `CREATE TABLE ... already exists`, `Failed to run the query`). Non-sandboxed OpenCode sessions on the same host are unaffected.

**Cause:** On the current private-store layout, each session's OpenCode database normally lives at `~/.local/share/opencode/sandbox-v2/<full-AoE-instance-id>/opencode.db`, with its `-wal` and `-shm` companions. Use the full AoE instance ID, not OpenCode's native `ses_*` ID. The database survives restarts of that session, but is not shared with other sessions. An upgraded sandbox image can ship OpenCode migrations incompatible with that existing database.

**Fix:** Stop the affected session and its container before touching the database. Confirm the host directory actually bind-mounted to OpenCode's data path; `agent_config_dir` overrides or a custom `OPENCODE_DB` path may differ from the default above. Back up `opencode.db`, `opencode.db-wal` and `opencode.db-shm` together, including any companions present, outside the active store. Only then move or remove those three files from the confirmed private store and start a fresh conversation.

This abandons that session's native OpenCode history, not other sessions' conversations or the host's native state. Do not assume the old `ses_*` conversation can resume after its database is removed. To preserve the history, return to the previous image or use an OpenCode migration compatible with the database instead.

Do not delete a shared legacy `sandbox/` database or any `.aoe-sandbox-recovery` original as part of this procedure. Other sessions or deferred migrations may still depend on them. See [Per-session agent stores](#per-session-agent-stores).

**Note:** This is a rare event tied to breaking schema changes in OpenCode releases; most upgrades migrate cleanly. If you hit it repeatedly on the same image bump, please file an issue upstream at [anomalyco/opencode](https://github.com/anomalyco/opencode) with the migration error output.
