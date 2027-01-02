# Agent of Empires design system

This is the visual source of truth for the TUI, web dashboard, and marketing
site. Color is shared by the TUI and dashboard through theme TOML. Typography,
density, and motion differ by surface.

## Direction

AoE is a dense developer tool with an industrial, warm identity. It should feel
terminal-native and deliberately crafted, with amber or copper accents and
restrained decoration.

Avoid generic developer-tool styling: purple gradients, centered page layouts,
uniform icon-card grids, decorative motion, and excessive rounding.

## Marketing site

- Display: Satoshi, weights 600 to 900.
- Body and UI: DM Sans, weights 400 to 600.
- Code and metadata: JetBrains Mono, weights 400 to 500.
- Type scale: 11, 12, 13, 14, 16, 18, 20, 24, 32, 48, 56, 64, 80px.
- Content widths: 1200px for layouts, 720px for prose.
- Spacing uses a 4px base and the 2, 4, 8, 16, 24, 32, 48, 64px scale.
- Use left-aligned editorial layouts and asymmetric feature grids.
- Use 4, 8, and 12px radii; reserve pills for badges.

The brand palette is amber or copper against warm navy, with muted teal as a
secondary accent:

| Role | Main | Supporting |
| --- | --- | --- |
| Brand | `#d97706` | `#fbbf24`, `#b45309`, `#92400e` |
| Accent | `#0d9488` | `#14b8a6`, `#0f766e` |
| Dark surfaces | `#0f172a` | `#020617`, `#1e293b`, `#334155` |
| Light surfaces | `#f8fafc` | `#ffffff`, `#e2e8f0` |
| Success | `#22c55e` | |
| Warning | `#f59e0b` | |
| Error | `#ef4444` | |

Motion is functional: 75ms for micro feedback, 150ms for short transitions,
and 300ms for larger state changes. Use ease-out for entrance and ease-in for
exit. Do not add decorative animation.

The logo is a pair of stacked amber terminal windows. Keep its colors fixed to
the brand even when product surfaces use a different theme.

## Theme system

Themes are flat TOML palettes. Builtins live in `themes/builtin/`; user themes
live in the app directory under `themes/`. The schema and loader are in
`src/theme/themes.rs`. Optional metadata selects dark or light appearance
and a Shiki syntax theme.

The TUI reads `Theme` directly. The server maps it to `ResolvedTheme`, whose CSS
variables drive dashboard surfaces, semantic status colors, syntax highlighting,
and terminal ANSI colors. Derived ramps follow background luminance and invert
for light themes. Do not add separate CSS theme blocks or hardcoded dashboard
chrome colors.

Adding a builtin theme requires its TOML file and one `BUILTIN_THEMES` entry.
Keep optional fields backwards-compatible for user themes. ANSI colors are
derived from semantic fields rather than declared separately.

The marketing site keeps the brand palette above and does not follow the user's
theme.

## TUI

- Preserve dashboard density and the status glyph system.
- Keep runtime status separate from shortcuts; Tips yield to critical hints and compact to their icon when space is tight.
- Show the model in use in the structured view status line beside usage and toggles, read from the session's `Model` config option so it follows a model switch instead of a fixed label.
- Use rounded block borders.
- Keep one character of horizontal padding in the list and preview panels.
- Adjacent list and preview panels share one separator, never a double border.
- Passive split panes only observe: use a reliable captured cursor to choose the viewport without resizing shared panes or discarding captured history.
- Dialogs remain boxed and manage their own internal spacing.
- Prefer geometric text symbols over emoji where column width must be stable.

## Web dashboard

The dashboard is a keyboard-driven utility around terminal and conversation
content. It is denser and quieter than the marketing site.

- Use self-hosted Geist Sans for headings and body copy, and Geist Mono for
  session names, ids, paths, shas, code, status glyphs, shortcuts, and data.
  Sentences are never mono, even inside a mono row.
- Desktop UI text is 14px for body text, rows and menus (`md:text-body`) and
  13px for labels and secondary text (`md:text-meta`). Phones keep their own
  sizes, except secondary prose.
- Secondary prose (descriptions, summaries, a row's second line, "N more"
  links, kind labels, empty states) is 13px on every width (`text-meta`) in
  `text-secondary`. `text-dim` and `text-subtle` are for decoration:
  icons, separators, placeholders, shortcut hints, counts, timestamps,
  status words and uppercase section captions.
- Conversation prose uses `--font-prose`, which is Geist Sans.
- Settings > Theme > Font can replace both faces with one monospace font for
  the whole dashboard.
- Rows are 28 to 32px and buttons 32 to 40px on desktop; on a phone, tap
  targets are at least 44px and inputs use 16px text.
- Draw surfaces from `web/src/lib/surfaces.ts` (cards, captions, inputs,
  menus, sheets, dialogs, buttons) rather than restyling them per component.
  Radii follow it: 8px controls, 12px cards and menus, 16px dialogs and a
  phone's cards, 28px a phone's sheets.
- Use semantic theme tokens such as `bg-surface-900`,
  `text-status-running`, and `border-surface-700`.
- Each status colour means one thing. `waiting` is a Session or a plugin page
  that needs you: its glyph, "Needs you", the needs-you bar and a group's
  count while one waits, which also shows the Waiting glyph, moving as in
  rows, so it differs by more than colour. `unread` is unseen work and the
  needs-you counts otherwise. `running` is work in progress, `warning` a plain
  warning and `error` an error. The accent is the main action, never a state.
  `statusWaitingUses.test.ts` keeps `status-waiting` to its uses. A plugin
  page's name, icon and count take it while its count is above zero, as do the
  rows under it, which then speak for it while they are unfolded; and so
  do a phone's ☰, whose count adds the pages', and the header's "+N" while such
  a page is folded into it.
- Primary and secondary text meet WCAG AAA (7:1) against every surface they
  sit on, with primary always ahead of secondary; dim text meets AA (4.5:1).
  The theme projection in `src/theme/resolved.rs` lifts each role until
  it does.
- The open session's sidebar row must meet WCAG's 3:1 non-text contrast
  against every surface its indicator can sit on. A surface-ramp step alone
  does not reach it, so the row uses the `session-active` token, which the
  projection lifts from the theme accent until it clears that floor.
- Error, warning, unread and waiting text uses that hue's `-text` token, which
  the projection lifts to 4.5:1 on the page, cards and sidebar and on its
  hue's 10% and 15% tints over the page and sidebar, and unread and waiting
  titles also on the session row fills they sit on, and waiting ones on a
  hovered page row's surface-800. It steps toward black or
  white, whichever reads better on the page; in a custom theme where no step
  reaches 4.5:1 on all of them, it takes the step with the best worst case. A
  group header's counts have their own text token, stepped toward black or
  white, whichever first reads at 4.5:1 on the count over the header at rest
  and hovered; where neither does, the count is its hue, opaque. The counts on
  the sidebar toggle and on a phone's ☰, on the page colour, step the same way
  against that fill alone, and so does a waiting ☰ itself against its
  `float-control`. Running has no `-text` token; the raw hues are for fills,
  glyphs and borders.
- Prefer instant state changes or `transition-colors`. Named motion is limited
  to existing fade, slide, and terminal-cursor behavior, and to the dictation
  waveform, which shows the microphone's level.
- Fixed palette colors are allowed only when hue carries meaning, such as
  status, severity, syntax, user content, third-party visualizations, and the
  brand mark.
- Mobile prioritizes monitoring and conversation controls, after Muse and
  Claude's iOS app: the landing page is home, and the session list is a darker
  drawer under the page, which slides aside as one rounded, dimmed
  card, header and all, following the finger. Controls float
  (`float-control`: a solid surface, hairline edge and soft shadow), but a
  Session's header is a solid bar in the card's flow: the Session starts below
  it and nothing scrolls beneath it. Menus are frosted (`glass-menu`); a Session's views switch from
  the header's ⋯ so the agent keeps the screen; sheets replace persistent side
  panels. Bars at the top and bottom edges are fixed or sticky and opaque (over
  a Session, a strip under the clock), so iOS 26 tints its bars from
  them instead of blurring. Elevation comes from the theme's `shadow-*` tokens:
  layered shadows with a hairline edge, on cards, menus and dialogs alike.
- Sessions stay on the left. The right dock is the Session's review panel
  (Diff, Files, Background, plugins), with the terminal tabs stacked below
  them in the same dock, as in Conductor.
  Below 1100px, or where the main area is under 680px wide, the right dock
  overlays the main area as a sheet rather than squeezing a third column.
- On desktop the app is a near-black canvas (`surface-950`) holding cards: the
  agent pane and each dock group are `surface-900` cards with a 12px radius, a
  faint border and 8px gaps, as in Claude Code desktop. The header and sidebar
  sit on the canvas without borders. Tabs are plain text, the active one
  brighter; a count follows its label (`Diff 3`). A plugin page's tabs in the
  header follow this too, and sit in the title's pill on a phone.
- The sidebar reads like Claude Code desktop's: **New session** and **Search**
  rows first, one List options button by the Sessions label, quiet sentence-case
  section labels, inset rounded rows, and the open session as a soft filled
  pill with brighter text. Space separates its sections, not lines. Plugin pages
  sit above its footer; the rows a page lists are indented under its own, with
  the fold arrow at the end, and they scroll by themselves before they crowd out
  the Sessions. The header
  names the open session as `project / title`, and has a search field only on a
  page without the sidebar.
- Errors are never toasts. `reportError` puts one red line in the banners' slot
  under the header for 10 visible seconds, over a dialog if one is open; then
  only a red number is left in the header, which opens the list. The slot holds
  one main bar: connection, error, then server settings and updates. The
  notification, install and usage-count banners may sit below it, but not while
  disconnected or under an error. Toasts are for information only.
- Follow the conventions of Claude Code desktop, VS Code and Conductor rather
  than inventing controls. The header toggles regions, not individual panes:
  a terminal icon, then the review panel's split button (panel icon toggles it,
  chevron opens a menu of its panes). An open toggle is tinted with the brand
  accent, not filled; tooltips name the action and its shortcut.

### Settings pages

Every Settings page follows these rules, enforced by the shared components
where they can be. Boards: https://claude.ai/artifact/3Kep53fo4FFENNU5kS6VER

1. Labels are short and positive, and don't repeat the section heading:
   "Prefer Cloudflare", not "Skip Tailscale".
2. A dropdown never shows raw config values, and option labels are the words
   the description uses.
3. Descriptions say what the setting does for you. No environment variables,
   CLI flags or `config.toml` quoting; the docs keep them.
4. Every block is a titled section: heading, a one-line note, then its rows.
   At 1440px and wider it is two columns, so every card shares one right edge.
5. One card of rows per section, divided by hairlines.
6. Every page has one line under its title saying what it is for. A caveat for
   the whole page goes there once, not on each row.
7. A tag most of a section's open rows share goes on its heading once: "Needs
   restart" when most need a restart, the rest then saying "Applies now", and
   "Same for every Profile" when none can differ per Profile.
8. On/off is a switch, never a checkbox.
9. Three or fewer choices that each need words are radio rows, each with its own
   line.
10. Scope is a tag, not prose. A row that can't differ per Profile says "Same
    for every Profile" on its label line; a page where no row can differ shows
    that chip in place of the Profile picker.
11. Platform and surface tags ("macOS and Linux", "Linux only", "Terminal app
    only", "Web dashboard only") sit on the label line. The description doesn't
    repeat them.
12. Drop a tag the page or section already says: no "Structured view only"
    under a Structured view heading, no "Terminal app only" in the Terminal app
    section, no "Web dashboard only" on an all-dashboard page.
13. Rarely needed rows from every block gather at the page's end in one
    Advanced section, note "Rarely needed.", behind a quiet line: "Show 4 more
    settings", or "Show 1 more setting" and its name. Not a full-width box.
14. Terminal app rows from every block gather after it in one "Terminal app"
    section, note "These don't change this dashboard.", behind a quiet "Show
    terminal app settings" line. A page with only one keeps it open in its
    block, with its tag.
15. A duration with a real off or never state (the `zero` contract in
    `docs/development/adding-settings.md`) is a switch plus a short value with
    its unit (sec, min, hours), stored as before. "0 means never" leaves the
    description. Any other duration is a plain value with its unit. Number
    fields are compact, about 88px, with the unit after.
16. An empty list says so in a sentence and links onward ("Add one", "Browse the
    Marketplace"). A list that only matters when it has entries shows only then,
    as one line.
17. Secondary actions are quiet: no bright button on every row or card. Per-item
    extras (copy a command, view on GitHub, remove) go under the ⋯ menu.
18. Names, not ids. A human name first; a repo, id or path underneath in mono,
    and mono only for code values.
19. Reorder controls show only with two or more items.

If a visual change requires an exception, update this document with the new
rule as part of the change.
