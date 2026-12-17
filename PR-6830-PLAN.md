# PR #6830 review plan — `feat(web): keep one device on cards while another draws the terminal`

**Head:** `a25a5a703` (working tree clean, branch `pr6830`)  
**Reviewer state:** OPEN. Several rounds of CodeRabbit / tessl-reviewer / njbrake / jerome-benoit reviews were already folded into this head.  
**Unresolved threads:** exactly one (per GitHub review-thread API): a P2 at `web/src/hooks/useSessionSurfaces.ts:85`.

---

## 1. Unresolved thread — P2: surface document must match the session row

**Thread:** `web/src/hooks/useSessionSurfaces.ts:85` — the `setState` inside `fetchSessionSurfaces().then(...)`.  
**Body:** *“Keep a terminal row under `auto`, switch that same session to a worker from another client, then let this read return the worker document before the list refreshes. The missing terminal forces `structured`, but `drawnAsCards` is empty under `auto`. `structuredCandidates` excludes the terminal row, so `StructuredSessionStack` returns null. Please discard a response whose runtime disagrees with the row and retry or refresh the row. Cover this ordering with the row held unchanged until after the response, asserting the selected session stays renderable.”*

**Root cause:** The row still says `view: "terminal"` (next poll hasn't landed), but the surface response returns `runtime: "worker"` with a transcript feed. `resolveSurface` then draws `structured`, while `cardSessions`/`drawnAsCards` is empty under `auto`, so `structuredCandidates` drops the row and the structured stack renders nothing.

**Required code change:** In `useSessionSurfaces`, after `fetchSessionSurfaces` resolves with a document, compare `document.runtime` with the runtime implied by the current session row's `view` (`"structured"` → `"worker"`, `"terminal"` → `"pane"`). If they disagree, discard the answer: keep the last ready document (if any) and mark the read as failed so the retry path re-runs when connectivity/identity changes. Also ensure the retry budget is refreshed for a fresh identity/key (already wired by the `identity`/`trigger` reset above the effect).

**Reply for the thread:** *“Will discard responses whose runtime disagrees with the session row so a terminal row under `auto` never inherits a worker's cards mid-switch, and keep the last ready document on failure. A vitest case covers: terminal row under auto → row switched to worker → response returns before poll → panel keeps rendering.”*

---

## 2. Previously addressed threads (for context — no further change needed)

| Finding | Location | Status at this head |
|---|---|---|
| Failed read strands terminal-only pane on cards | `sessionSurface.ts:50` | Fixed: `resolveSurface` with `read: "failed"` + null document draws `defaultSurface(view)` |
| Stale capability documents across agent/plugin changes | `useSessionSurfaces.ts:54` | Fixed: identity includes runtime/tool/agent_profile.v; trigger includes plugin set + generation |
| Pane-backed cards contradict Structured view definitions | `App.tsx:2592` | Docs already say pane can be drawn as cards without a worker |
| Coverage entry claims unestablished panel/worker-chrome coverage | `coverage-matrix.json:21` | Entry now separates established vs unestablished evidence |
| Palette opener focus lost terminal→cards | `useCommandActions.ts:207` | `CommandPalette` focuses `[data-focus-fallback]`; transcript viewport carries it |
| Retry budget not fresh per discovery key | `useSessionSurfaces.ts:37` | Fixed: key change resets attempt |
| Key discovery to capability identity, not session object | `useSessionSurfaces.ts:54` | Fixed: scalar identity fields |
| keyboard-proxy ownership by surface | `App.tsx:2950` / `:1263` | Surface included in transition; agent-only changes preserved |
| cardSessions outlives the choice | `sessionSurface.ts:53` | Card ids dropped when ready document resolves to terminal |
| Device preference gates remembered pane cards | `useDeviceSurface` | `drawnAsCards` empty unless `preference === "structured"` |
| Inert retained transcript focus | `CommandPalette.test.tsx` | Covered |
| Runtime identity for drawn surface | `useSessionSurfaces.ts:121` | `drawn` keyed by sessionId + runtime |

---

## 3. Conventions followed

Per `AGENTS.md`, `CONTRIBUTING.md` and `web/AGENTS.md`:
- Run `cargo clippy --workspace`, `cargo fmt --all`, `cargo nextest run` for Rust
- For web: `npm run format:check`, `npm run lint`, `npx tsc -b`, `npm run typecheck:tests`, `node tests/validate-coverage-matrix.mjs`
- No pushing, no PR reply, no thread resolution — show plan + diff first
- Keep changes minimal; no dead code; comments short and precise

---

## 4. Next steps

1. Apply the code change (below) in `web/src/hooks/useSessionSurfaces.ts`
2. Add/extend a vitest case in `web/src/hooks/__tests__/useDeviceSurface.test.tsx` (or `sessionSurface.test.ts`) for the ordering scenario
3. Run web checks: `npm run lint`, `npx tsc -b`, `npm run typecheck:tests`, unit vitest
4. Run Rust checks: `cargo clippy --workspace`, `cargo fmt --all`, `cargo nextest run` (optional full workspace)
5. Present plan + diff; wait for user to proceed
