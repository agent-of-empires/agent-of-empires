# Agent integrations are plugins; core keeps only a pane fallback

Status: proposed. Decides #4571 and sets the boundary #5289's cutover follows. Terms follow `CONTEXT.md`: **Plugin**, **Manifest**, **Agent**, **Status detection**, **Pane lifecycle**.

Agent support grew inside core, one Agent at a time: pause delays, ready markers, hook shapes, pane parsers and, for OMP, a bespoke capture policy. #4571 asked what AoE should own on the agent side now that a **Plugin** can declare an Agent. #5289 answered the direction and ordered the work; this ADR records the boundary that order rests on, so a later change can be judged against it instead of re-argued.

## Decision

- **An Agent is declared, not coded.** Launch command, flags, aliases, ready and blocked markers, hooks, trust files, reply fallback, detection, session-id capture and resume belong to a plugin `Manifest`. Core may not gain another Agent-specific branch: a change that needs one is a gap in the contract, and the fix is a new field every plugin can use, as `detection.pane` did, not a match arm on a tool name.
- **What core keeps.** The generic contracts (the pane-rule schema, the hook installer, the report path), the bundled fallbacks for Agents whose plugin is the only replacement, and the OMP pane adapter while it reads screens that the plugin's reports do not. A fallback is deleted only after the contract expresses the behavior it provided; that is the non-goal #5289 states, and it is why the adapter outlives the declaration.
- **A built-in detector outranks a declared one.** A declaration for a tool name core still compiles a manifest for cannot replace that manifest, so taking over a fallback is an explicit act (the contract grows, then core drops the entry), never a silent override.
- **Pane rules are a fallback, not a substitute for reporting.** `detection.mode = "native_or_pane"` exists so a Session stays readable while its plugin is missing, disabled or has not written its first report. A rule reads a screen shape the plugin already knows; when the integration can report, that is the better signal, and a plugin that only ships pane rules is choosing attribute-level detection deliberately.
- **Trust is install-time, not sandboxed.** Pane rules, hooks and markers are data the host interprets, and they are validated and shown at approval. A plugin's worker and any companion extension AoE installs into an Agent's own config run as the user with no sandbox of their own. Featured plugins are reviewed and reach users through the pinned index; that review, not a runtime boundary, is what keeps them safe. AoE does not claim to contain a malicious plugin.
- **Companion extensions are opt-in and reversible.** AoE writes them into the Agent's config directory, the one the Session already mounts, never into a directory the Agent does not use, and removes them when the plugin is removed or the declaration stops asking for them. An Agent whose config directory AoE does not mount is out of scope until it does (#4740).

## Consequences

- #5289's order stands: contract first, then the OMP declaration, then Pi, then OpenCode. Steps after the first are deletions from core, and each needs its fallback's behavior visible in the contract before it lands.
- Custom Agents stay supported and keep precedence over a plugin declaration of the same name; a plugin cannot shadow a user's own definition.
- Removing a built-in Agent from core becomes a user-visible event: the bundled fallback disappears with it, so the plugin must be installable and the Session must still launch with no network.
- The OMP cutover is blocked on more than a declaration: saved-session identity, resume and the terminal input behavior OMP users rely on must be shown working through the plugin's own reports before the adapter is deleted.
