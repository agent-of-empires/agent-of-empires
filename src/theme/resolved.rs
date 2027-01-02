//! Server-side theme projections.
//!
//! `ResolvedTheme` is the payload the web dashboard consumes from
//! `GET /api/themes/:name` and `GET /api/theme/current`. It is derived
//! from the canonical [`Theme`] (loaded from a builtin TOML or a custom
//! TOML in `~/.agent-of-empires/themes/*.toml`) by:
//!
//! - emitting the named TUI color fields as CSS variables the web's
//!   Tailwind tokens consume (`--color-surface-900`, `--color-text-primary`,
//!   etc.),
//! - deriving lifted/recessed shades from the background luminance,
//! - deriving an ANSI 16 palette from the semantic color fields so the
//!   embedded terminal repaints under user themes without an extra schema
//!   field per theme,
//! - resolving the `[syntax].shiki_theme` selection (with appearance-based
//!   fallback when none is declared).
//!
//! `ResolvedTheme` is never persisted. It's a serialization of the
//! projection logic the web needs at runtime.

use std::collections::BTreeMap;

use ratatui::style::Color;
use serde::Serialize;
use tracing::debug;

use super::{contrast::contrast_ratio as wcag_contrast_ratio, load_theme, Theme, ThemeAppearance};

/// Source classification for a resolved theme. Frontends use this to
/// label the picker entry (e.g. "(custom)" vs the builtin name) and to
/// decide whether unknown-theme fallback paths fired.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ResolvedThemeSource {
    Builtin,
    Custom,
    /// Contributed by an active plugin's manifest.
    Plugin,
    /// The requested theme name didn't match any builtin, custom, or plugin
    /// theme; the resolver returned the `default` builtin as a safety net.
    Fallback,
}

/// CSS-variable map for one surface (web chrome or embedded terminal).
/// Wrapped so the JSON shape is `{ "cssVars": { ... } }` instead of a
/// bare map, which gives room to add per-surface metadata (e.g. a
/// `colorScheme` hint) later without breaking the wire format.
#[derive(Debug, Clone, Serialize)]
pub struct CssVarProjection {
    #[serde(rename = "cssVars")]
    pub css_vars: BTreeMap<String, String>,
}

/// Syntax-highlighter projection. Web loads the named shiki theme on
/// theme switch.
#[derive(Debug, Clone, Serialize)]
pub struct SyntaxProjection {
    #[serde(rename = "shikiTheme")]
    pub shiki_theme: String,
}

/// Full resolved theme payload for the web. JSON shape (subset):
///
/// ```json
/// {
///   "name": "empire",
///   "source": "builtin",
///   "appearance": "dark",
///   "web": { "cssVars": { "--color-surface-900": "#0f172a", ... } },
///   "terminal": { "cssVars": { "--term-bg": "#0f172a", ... } },
///   "syntax": { "shikiTheme": "github-dark" }
/// }
/// ```
#[derive(Debug, Clone, Serialize)]
pub struct ResolvedTheme {
    pub name: String,
    pub source: ResolvedThemeSource,
    pub appearance: ThemeAppearance,
    pub web: CssVarProjection,
    pub terminal: CssVarProjection,
    pub syntax: SyntaxProjection,
}

/// Resolve a theme name into the full projection. Always succeeds:
/// unknown names fall back to the `default` builtin (matching
/// `load_theme`'s behaviour) and the returned `source` reports
/// `Fallback` so the frontend can surface that.
pub fn resolve_theme(name: &str) -> ResolvedTheme {
    debug!("resolve_theme enter name={}", name);
    let theme = load_theme(name);
    debug!("resolve_theme: load_theme returned");
    let source = classify_source(name);
    debug!("resolve_theme: classify_source -> {:?}", source);
    let resolved_name = if matches!(source, ResolvedThemeSource::Fallback) {
        "zinc".to_string()
    } else {
        name.to_string()
    };
    let appearance = resolved_appearance(&theme);
    debug!("resolve_theme: appearance -> {:?}", appearance);
    let syntax = syntax_projection(&theme, appearance);
    debug!(
        "resolved theme projection name={} source={:?} appearance={:?} shiki_theme={}",
        resolved_name, source, appearance, syntax.shiki_theme
    );
    let web = web_projection(&theme, appearance);
    debug!(
        "resolve_theme: web projection done ({} vars)",
        web.css_vars.len()
    );
    let terminal = terminal_projection(&theme, appearance);
    debug!(
        "resolve_theme: terminal projection done ({} vars)",
        terminal.css_vars.len()
    );
    ResolvedTheme {
        name: resolved_name,
        source,
        appearance,
        web,
        terminal,
        syntax,
    }
}

fn classify_source(name: &str) -> ResolvedThemeSource {
    if super::is_builtin_theme(name) {
        return ResolvedThemeSource::Builtin;
    }
    if super::discover_custom_themes()
        .iter()
        .any(|(n, _)| n == name)
    {
        return ResolvedThemeSource::Custom;
    }
    if super::discover_plugin_themes()
        .iter()
        .any(|(n, _)| n == name)
    {
        return ResolvedThemeSource::Plugin;
    }
    ResolvedThemeSource::Fallback
}

fn resolved_appearance(theme: &Theme) -> ThemeAppearance {
    if let Some(a) = theme.appearance {
        return a;
    }
    if relative_luminance(theme.background) >= 0.5 {
        ThemeAppearance::Light
    } else {
        ThemeAppearance::Dark
    }
}

fn web_projection(theme: &Theme, appearance: ThemeAppearance) -> CssVarProjection {
    let mut css = BTreeMap::new();
    let bg = theme.background;

    // Named surfaces derived from background luminance. Dark themes
    // get a deeper/lighter ramp by mixing toward black/white; light
    // themes invert (recess toward grey, elevate toward white). See
    // mix() and DESIGN.md for the rationale.
    let (deeper, elevated_1, elevated_2) = match appearance {
        ThemeAppearance::Dark => (
            mix(bg, BLACK, 0.45),
            mix(bg, WHITE, 0.05),
            mix(bg, WHITE, 0.08),
        ),
        ThemeAppearance::Light => (
            mix(bg, BLACK, 0.05),
            mix(bg, WHITE, 0.35),
            mix(bg, BLACK, 0.03),
        ),
    };
    let (surface_600, surface_500) = match appearance {
        ThemeAppearance::Dark => (mix(theme.border, WHITE, 0.1), mix(theme.border, WHITE, 0.2)),
        ThemeAppearance::Light => (
            mix(theme.border, BLACK, 0.08),
            mix(theme.border, BLACK, 0.16),
        ),
    };
    css.insert("--color-surface-950".into(), hex(deeper));
    css.insert("--color-surface-900".into(), hex(bg));
    css.insert("--color-surface-850".into(), hex(elevated_1));
    css.insert("--color-surface-800".into(), hex(elevated_2));
    css.insert("--color-surface-700".into(), hex(theme.border));
    css.insert("--color-surface-600".into(), hex(surface_600));
    css.insert("--color-surface-500".into(), hex(surface_500));

    // Brand ramp anchored on theme.accent. Dark themes use Tailwind's
    // usual light-to-dark progression so brand-100 reads on brand-900
    // button bodies. Light themes invert the ramp for the same utility
    // pair; translucent brand-900 bodies composite over light surfaces,
    // so their foreground needs to come from the dark end.
    let accent = theme.accent;
    let brand_ramp = match appearance {
        ThemeAppearance::Dark => [
            mix(accent, WHITE, 0.8),
            mix(accent, WHITE, 0.65),
            mix(accent, WHITE, 0.45),
            mix(accent, WHITE, 0.2),
            accent,
            mix(accent, BLACK, 0.15),
            mix(accent, BLACK, 0.3),
            mix(accent, BLACK, 0.45),
            mix(accent, BLACK, 0.55),
        ],
        ThemeAppearance::Light => [
            mix(accent, BLACK, 0.85),
            mix(accent, BLACK, 0.7),
            mix(accent, BLACK, 0.55),
            mix(accent, BLACK, 0.35),
            accent,
            mix(accent, WHITE, 0.2),
            mix(accent, WHITE, 0.4),
            mix(accent, WHITE, 0.6),
            mix(accent, WHITE, 0.8),
        ],
    };
    for (step, color) in [100, 200, 300, 400, 500, 600, 700, 800, 900]
        .into_iter()
        .zip(brand_ramp)
    {
        css.insert(format!("--color-brand-{step}"), hex(color));
    }
    let on_brand = readable_on(brand_ramp[5]);
    css.insert("--color-text-on-brand".into(), hex(on_brand));
    // A primary button hovers to brand-500, unless its text-on-brand label would read under AA
    // there (a mid-tone accent); then to whichever of brand-500 and brand-700 reads better.
    let hover = if contrast_ratio(on_brand, brand_ramp[4]) >= TEXT_CONTRAST_RATIO {
        brand_ramp[4]
    } else {
        [brand_ramp[4], brand_ramp[6]]
            .into_iter()
            .max_by(|a, b| contrast_ratio(on_brand, *a).total_cmp(&contrast_ratio(on_brand, *b)))
            .unwrap()
    };
    css.insert("--color-brand-hover".into(), hex(hover));

    // Frame around the open session's sidebar row. It is a hairline over
    // the row fill, so it has to clear the WCAG 1.4.11 non-text floor
    // against that fill and the surrounding background. Most accents
    // already do; the rest lift toward the background's readable pole
    // until they clear it.
    css.insert(
        "--color-session-active".into(),
        hex(active_frame(accent, bg, elevated_2)),
    );

    // Accent ramp anchored on theme.terminal_border (the existing
    // teal-style anchor used by the TUI's accent surface), so secondary
    // affordances like branch chips still read as the theme's secondary
    // hue.
    let secondary = theme.terminal_border;
    css.insert("--color-accent-500".into(), hex(secondary));
    css.insert(
        "--color-accent-600".into(),
        hex(mix(secondary, BLACK, 0.15)),
    );
    css.insert("--color-accent-700".into(), hex(mix(secondary, BLACK, 0.3)));

    // Body text sits on surface-900, -850, the modal surface-800, the code-block
    // surface-950, the startup error banner's tint and the open sidebar row's fill.
    let row_open = composite(theme.border, deeper, 0.7);
    let text_surfaces = [
        bg,
        elevated_1,
        elevated_2,
        deeper,
        composite(theme.error, bg, 0.1),
        row_open,
    ];
    // Secondary stops short of the best primary the background allows, so a mid-tone
    // background cannot push both roles to the same pole colour.
    let primary_reach = worst_contrast(readable_on(bg), &text_surfaces);
    let hint = lift_until(
        theme.hint,
        bg,
        &text_surfaces,
        READING_TEXT_CONTRAST_RATIO.min(primary_reach - PRIMARY_TEXT_LEAD),
    );
    // Primary is lifted past wherever secondary landed.
    let primary_floor =
        READING_TEXT_CONTRAST_RATIO.max(contrast_ratio(hint, bg) + PRIMARY_TEXT_LEAD);
    css.insert(
        "--color-text-primary".into(),
        hex(lift_until(theme.text, bg, &text_surfaces, primary_floor)),
    );
    let lifted_hint = hex(hint);
    css.insert("--color-text-secondary".into(), lifted_hint.clone());
    css.insert("--color-text-muted".into(), lifted_hint);
    let lifted_dimmed = hex(lift_until(
        theme.dimmed,
        bg,
        &text_surfaces,
        TEXT_CONTRAST_RATIO,
    ));
    css.insert("--color-text-dim".into(), lifted_dimmed.clone());
    css.insert("--color-text-subtle".into(), lifted_dimmed);
    css.insert("--color-text-bright".into(), hex(theme.title));

    // Status colors map directly onto the TUI's semantic fields.
    // starting + stopped don't have TUI equivalents; derive from
    // waiting + dimmed so they still pulse against the picked theme.
    css.insert("--color-status-running".into(), hex(theme.running));
    let waiting = separate_from(theme.waiting, theme.accent, bg, WAITING_ACCENT_GAP);
    css.insert("--color-status-waiting".into(), hex(waiting));
    css.insert("--color-status-warning".into(), hex(theme.waiting));
    css.insert("--color-status-fresh-idle".into(), hex(theme.fresh_idle));
    css.insert("--color-status-idle".into(), hex(theme.idle));
    css.insert("--color-status-unread".into(), hex(theme.unread));
    css.insert("--color-status-error".into(), hex(theme.error));
    css.insert(
        "--color-text-on-status-error".into(),
        hex(readable_on(theme.error)),
    );
    let starting = mix(theme.waiting, BLACK, 0.1);
    let stopped = mix(theme.dimmed, BLACK, 0.1);
    css.insert("--color-status-starting".into(), hex(starting));
    css.insert("--color-status-stopped".into(), hex(stopped));
    let backdrops = group_header_backdrops(deeper, elevated_2);
    let [row_wait_hover, _] = session_row_surfaces(waiting, deeper, theme.border);
    for (role, hue, row_fills, count_tint) in [
        ("error", theme.error, &[row_open][..], Some(10)),
        ("warning", theme.waiting, &[][..], None),
        ("unread", theme.unread, &[row_wait_hover][..], Some(10)),
        (
            "waiting",
            waiting,
            &[row_wait_hover, row_open][..],
            Some(15),
        ),
        ("running", theme.running, &[row_open][..], None),
        ("starting", starting, &[row_open][..], None),
        ("stopped", stopped, &[row_open][..], None),
    ] {
        let mut surfaces = status_text_surfaces(hue, bg, elevated_1, deeper).to_vec();
        surfaces.extend_from_slice(row_fills);
        if role == "error" {
            surfaces.extend(top_bar_surfaces(bg, deeper, theme.border, elevated_2));
        }
        // A plugin page's row, hovered (`NAV_ROW_IDLE`) or in the top bar's "+N" menu.
        if role == "waiting" {
            surfaces.push(elevated_2);
        }
        let text = lift_until(hue, bg, &surfaces, TEXT_CONTRAST_RATIO);
        css.insert(format!("--color-status-{role}-text"), hex(text));
        if let Some(percent) = count_tint {
            let (fill, count_text) = count_pill(hue, text, percent, backdrops);
            css.insert(format!("--color-status-{role}-count"), fill);
            css.insert(format!("--color-status-{role}-count-text"), hex(count_text));
        }
        // The top bar's toggles count on the page colour alone (`TopBar.tsx`).
        if matches!(role, "unread" | "waiting") {
            let readable =
                |fill: Color| first_readable(text, &[fill]).unwrap_or_else(|| readable_on(fill));
            css.insert(
                format!("--color-status-{role}-badge-text"),
                hex(readable(bg)),
            );
            // A phone's ☰ itself, on its own surface-800 (`float-control`).
            if role == "waiting" {
                css.insert(
                    "--color-status-waiting-control-text".into(),
                    hex(readable(elevated_2)),
                );
            }
        }
    }
    // Dormant (idle-reaped, resumable structured worker): a dim amber derived
    // from the theme's fresh-idle + dimmed, distinct from the neutral Stopped
    // grey and the brighter fresh-idle attention color. See #2250.
    css.insert("--color-status-dormant".into(), hex(theme.dormant()));

    // Diff + extras. Diff tokens are exposed even though the current
    // diff cards use ad-hoc Tailwind classes; web can migrate to them
    // incrementally without server changes.
    css.insert("--color-diff-add".into(), hex(theme.diff_add));
    css.insert("--color-diff-delete".into(), hex(theme.diff_delete));
    css.insert("--color-diff-modified".into(), hex(theme.diff_modified));
    css.insert("--color-diff-header".into(), hex(theme.diff_header));
    css.insert("--color-selection".into(), hex(theme.selection));
    css.insert(
        "--color-session-selection".into(),
        hex(theme.session_selection),
    );
    css.insert("--color-terminal-active".into(), hex(theme.terminal_active));
    css.insert("--color-branch".into(), hex(theme.branch));
    css.insert("--color-sandbox".into(), hex(theme.sandbox));

    CssVarProjection { css_vars: css }
}

fn terminal_projection(theme: &Theme, appearance: ThemeAppearance) -> CssVarProjection {
    let mut css = BTreeMap::new();
    css.insert("--term-bg".into(), hex(theme.background));
    css.insert("--term-fg".into(), hex(theme.text));
    css.insert("--term-cursor".into(), hex(theme.accent));
    css.insert("--term-selection-bg".into(), rgba(theme.hint, 0.35));

    // Derived ANSI 16 palette. Maps semantic fields to the standard
    // ANSI slots (red=error, green=running, etc.) and lifts each by
    // ~20% mixed toward white (dark themes) or black (light themes)
    // for the bright variants. Not aesthetically perfect for every
    // user theme, but it ensures the terminal honours the picked
    // palette without forcing users to declare 16 hexes per theme.
    let lift = match appearance {
        ThemeAppearance::Dark => WHITE,
        ThemeAppearance::Light => BLACK,
    };
    let lift_amt = 0.2;

    // A light background flips black and white: programs written for dark terminals print their text in white, so
    // white and bright white become mid greys and black the text colour, as light terminal palettes do.
    let (black, white, bright_white) = match appearance {
        ThemeAppearance::Dark => (theme.background, theme.text, theme.title),
        ThemeAppearance::Light => (
            theme.text,
            mix(theme.text, theme.background, 0.2),
            mix(theme.text, theme.background, 0.3),
        ),
    };
    let base = [
        ("--term-color-0", black),
        ("--term-color-1", theme.error),
        ("--term-color-2", theme.running),
        ("--term-color-3", theme.waiting),
        ("--term-color-4", theme.branch),
        ("--term-color-5", theme.accent),
        ("--term-color-6", theme.terminal_active),
        ("--term-color-7", white),
    ];
    for (name, color) in base {
        css.insert(name.into(), hex(color));
    }
    css.insert("--term-color-8".into(), hex(theme.dimmed));
    let bright = [
        ("--term-color-9", theme.error),
        ("--term-color-10", theme.running),
        ("--term-color-11", theme.waiting),
        ("--term-color-12", theme.branch),
        ("--term-color-13", theme.accent),
        ("--term-color-14", theme.terminal_active),
    ];
    for (name, color) in bright {
        css.insert(name.into(), hex(mix(color, lift, lift_amt)));
    }
    css.insert("--term-color-15".into(), hex(bright_white));

    CssVarProjection { css_vars: css }
}

fn syntax_projection(theme: &Theme, appearance: ThemeAppearance) -> SyntaxProjection {
    let shiki_theme = theme
        .syntax
        .shiki_theme
        .clone()
        .unwrap_or_else(|| match appearance {
            ThemeAppearance::Dark => "github-dark".to_string(),
            ThemeAppearance::Light => "github-light".to_string(),
        });
    SyntaxProjection { shiki_theme }
}

// --- color math ---

const BLACK: Color = Color::Rgb(0, 0, 0);
const WHITE: Color = Color::Rgb(255, 255, 255);

fn rgb_components(c: Color) -> (u8, u8, u8) {
    match c {
        Color::Rgb(r, g, b) => (r, g, b),
        // Non-RGB colors should never reach the projection (the API
        // loads themes in truecolor mode, never palette). Treat as
        // black for safety.
        _ => (0, 0, 0),
    }
}

fn hex(c: Color) -> String {
    let (r, g, b) = rgb_components(c);
    format!("#{:02x}{:02x}{:02x}", r, g, b)
}

/// Linear-channel mix of two RGB colors. `t = 0` returns `a`, `t = 1`
/// returns `b`. Not gamma-correct; that's fine for chrome derivation
/// where the goal is visible separation, not perceptual uniformity.
fn mix(a: Color, b: Color, t: f32) -> Color {
    let t = t.clamp(0.0, 1.0);
    let (ar, ag, ab) = rgb_components(a);
    let (br, bg, bb) = rgb_components(b);
    let lerp = |x: u8, y: u8| -> u8 {
        let result = (x as f32) * (1.0 - t) + (y as f32) * t;
        result.round().clamp(0.0, 255.0) as u8
    };
    Color::Rgb(lerp(ar, br), lerp(ag, bg), lerp(ab, bb))
}

fn rgba(c: Color, alpha: f32) -> String {
    let (r, g, b) = rgb_components(c);
    format!("rgba({r}, {g}, {b}, {:.2})", alpha.clamp(0.0, 1.0))
}

/// WCAG 1.4.11 floor for non-text UI indicators.
const NON_TEXT_CONTRAST_RATIO: f32 = 3.0;
const TEXT_CONTRAST_RATIO: f32 = 4.5;
/// WCAG AAA floor for text people read (primary and secondary); decorative dim text keeps the AA floor.
const READING_TEXT_CONTRAST_RATIO: f32 = 7.0;
/// How far primary text's contrast stays above secondary's on the background.
const PRIMARY_TEXT_LEAD: f32 = 1.0;

/// Alpha of the multi-selection tint the sidebar lays under a row that is
/// open and selected at once (`bg-brand-500/15` in
/// `web/src/lib/sessionRowChrome.ts`). The tint is the accent itself, so it
/// pulls the fill toward the frame and has to be part of the floor check.
const SELECTION_TINT_ALPHA: f32 = 0.15;

/// The accent, lifted toward `bg`'s readable pole only as far as it takes
/// to clear [`NON_TEXT_CONTRAST_RATIO`] against every surface the frame can
/// sit on: `bg`, `fill`, and `fill` under the selection tint. The pole is
/// measured rather than taken from the declared appearance, so a theme whose
/// `appearance` disagrees with its background still lifts the right way.
fn active_frame(accent: Color, bg: Color, fill: Color) -> Color {
    let surfaces = [bg, fill, composite(accent, fill, SELECTION_TINT_ALPHA)];
    lift_until(accent, bg, &surfaces, NON_TEXT_CONTRAST_RATIO)
}

/// Alphas of a status hue's tint under its own text: `/10` notices and `/15` count pills.
const STATUS_TINT_ALPHAS: [f32; 2] = [0.1, 0.15];

/// Where status text is drawn: the page, cards, the sidebar, and its own hue's tints over the page and the sidebar.
fn status_text_surfaces(hue: Color, bg: Color, elevated_1: Color, deeper: Color) -> [Color; 7] {
    let [a, b] = STATUS_TINT_ALPHAS;
    [
        bg,
        elevated_1,
        deeper,
        composite(hue, bg, a),
        composite(hue, bg, b),
        composite(hue, deeper, a),
        composite(hue, deeper, b),
    ]
}

/// What a group header's count pill sits on (`SidebarGroupHeader.tsx`): the sidebar, at rest and under the header's
/// hover fill.
fn group_header_backdrops(deeper: Color, elevated_2: Color) -> [Color; 2] {
    [deeper, composite(elevated_2, deeper, 0.5)]
}

/// What the top bar's error count sits on (`ErrorBar.tsx`): the canvas on a wide screen, each also under the
/// count's hover fill, and on a phone its own surface-800 (`float-control`), which a tap replaces or keeps.
fn top_bar_surfaces(bg: Color, deeper: Color, border: Color, elevated_2: Color) -> [Color; 5] {
    [
        deeper,
        bg,
        composite(border, deeper, 0.5),
        composite(border, bg, 0.5),
        elevated_2,
    ]
}

/// The fills under a sidebar row's text (`web/src/lib/sessionRowChrome.ts`): the hovered waiting tint, under an
/// unread or waiting title while any Session in its workspace waits, and the open row's fill, under a waiting title
/// and under the status words the open row shows on a phone.
fn session_row_surfaces(waiting: Color, deeper: Color, border: Color) -> [Color; 2] {
    [
        composite(waiting, deeper, 0.2),
        composite(border, deeper, 0.7),
    ]
}

/// How far waiting is moved off an accent it sits on in OKLab, with a margin over the four roles' floor (`ROLE_GAP`
/// in the tests).
const WAITING_ACCENT_GAP: f32 = 0.07;

/// `color` mixed toward `bg`'s readable pole in 2% steps until it is `gap` from `other` in OKLab; a colour already
/// that far stays as it is.
fn separate_from(color: Color, other: Color, bg: Color, gap: f32) -> Color {
    let pole = readable_on(bg);
    // When the readable pole is the accent itself, the gap lies the other way.
    let away = if pole == WHITE { BLACK } else { WHITE };
    [pole, away]
        .into_iter()
        .flat_map(|p| (0..=50).map(move |step| mix(color, p, step as f32 / 50.0)))
        .find(|c| oklab_distance(*c, other) >= gap)
        .unwrap_or(pole)
}

/// Euclidean distance in OKLab, where equal distances look about equally different.
fn oklab_distance(a: Color, b: Color) -> f32 {
    let (a, b) = (oklab(a), oklab(b));
    ((a[0] - b[0]).powi(2) + (a[1] - b[1]).powi(2) + (a[2] - b[2]).powi(2)).sqrt()
}

fn oklab(c: Color) -> [f32; 3] {
    let (r, g, b) = rgb_components(c);
    let lin = |v: u8| {
        let v = v as f32 / 255.0;
        if v <= 0.04045 {
            v / 12.92
        } else {
            ((v + 0.055) / 1.055).powf(2.4)
        }
    };
    let (r, g, b) = (lin(r), lin(g), lin(b));
    let l = (0.412_221_5 * r + 0.536_332_5 * g + 0.051_446 * b).cbrt();
    let m = (0.211_903_5 * r + 0.680_699_5 * g + 0.107_397 * b).cbrt();
    let s = (0.088_302_5 * r + 0.281_718_8 * g + 0.629_978_7 * b).cbrt();
    [
        0.210_454_3 * l + 0.793_617_8 * m - 0.004_072_05 * s,
        1.977_998_5 * l - 2.428_592_2 * m + 0.450_593_7 * s,
        0.025_904 * l + 0.782_771_8 * m - 0.808_675_8 * s,
    ]
}

/// `color` mixed toward `bg`'s readable pole in 2% steps until it clears
/// `floor` against every surface. When no step does (surfaces on both sides of
/// mid-grey), it returns the step whose worst surface reads best.
fn lift_until(color: Color, bg: Color, surfaces: &[Color], floor: f32) -> Color {
    let worst = |c: Color| worst_contrast(c, surfaces);
    let steps = toward(color, readable_on(bg));
    steps
        .into_iter()
        .find(|c| worst(*c) >= floor)
        .unwrap_or_else(|| {
            steps
                .into_iter()
                .max_by(|a, b| worst(*a).total_cmp(&worst(*b)))
                .expect("fifty-one steps")
        })
}

/// `color` mixed toward `pole` in fifty steps, `color` first.
fn toward(color: Color, pole: Color) -> [Color; 51] {
    std::array::from_fn(|step| mix(color, pole, step as f32 / 50.0))
}

/// A group header's count (`SidebarGroupHeader.tsx`): its fill, `hue` at `percent` over the header's backdrops, and
/// its text, from `first_readable`, since a mid-grey theme's sidebar can want the pole its page does not. Where no step
/// reads, the count is the hue opaque.
fn count_pill(hue: Color, text: Color, percent: u8, backdrops: [Color; 2]) -> (String, Color) {
    // The fill's alpha as a byte, so the model composites what the browser paints.
    let byte = (f32::from(percent) * 2.55).round() as u8;
    let pills = backdrops.map(|b| composite(hue, b, f32::from(byte) / 255.0));
    first_readable(text, &pills)
        .map(|c| (format!("{}{byte:02x}", hex(hue)), c))
        .unwrap_or_else(|| (hex(hue), readable_on(hue)))
}

/// `text` stepped toward black and white in turn, the first step that reads at 4.5:1 on every one of `surfaces`.
fn first_readable(text: Color, surfaces: &[Color]) -> Option<Color> {
    let [dark, light] = [BLACK, WHITE].map(|pole| toward(text, pole));
    dark.into_iter()
        .zip(light)
        .flat_map(|(d, l)| [d, l])
        .find(|c| worst_contrast(*c, surfaces) >= TEXT_CONTRAST_RATIO)
}

/// `c`'s lowest contrast against any of `surfaces`.
fn worst_contrast(c: Color, surfaces: &[Color]) -> f32 {
    surfaces
        .iter()
        .map(|s| contrast_ratio(c, *s))
        .fold(f32::INFINITY, f32::min)
}

/// `fg` at `alpha` over an opaque `bg`, matching how the browser composites
/// a Tailwind `/NN` opacity modifier.
fn composite(fg: Color, bg: Color, alpha: f32) -> Color {
    let (fr, fg_g, fb) = rgb_components(fg);
    let (br, bg_g, bb) = rgb_components(bg);
    let channel = |f: u8, b: u8| ((f as f32 * alpha) + (b as f32 * (1.0 - alpha))).round() as u8;
    Color::Rgb(channel(fr, br), channel(fg_g, bg_g), channel(fb, bb))
}

fn readable_on(bg: Color) -> Color {
    if contrast_ratio(BLACK, bg) >= contrast_ratio(WHITE, bg) {
        BLACK
    } else {
        WHITE
    }
}

fn contrast_ratio(a: Color, b: Color) -> f32 {
    wcag_contrast_ratio(a, b).unwrap_or(0.0)
}

/// Rec. 601 relative luminance (0.0 to 1.0). Coarser than WCAG's
/// gamma-corrected formula but adequate for the dark/light split: only
/// custom themes with mid-tone backgrounds (around 0.5) sit near the
/// cutoff, and those are the ones that should declare `appearance`
/// explicitly anyway.
fn relative_luminance(c: Color) -> f32 {
    let (r, g, b) = rgb_components(c);
    (0.299 * r as f32 + 0.587 * g as f32 + 0.114 * b as f32) / 255.0
}

#[cfg(test)]
mod tests {
    use std::{collections::BTreeSet, fs, path::Path};

    use super::*;
    use crate::theme::builtin_theme_names;

    #[test]
    fn resolve_builtins_and_fallback() {
        for name in builtin_theme_names() {
            let r = resolve_theme(name);
            assert_eq!(r.name, name);
            assert_eq!(r.source, ResolvedThemeSource::Builtin);
            assert!(r.web.css_vars.contains_key("--color-surface-900"), "{name}");
            assert!(r.terminal.css_vars.contains_key("--term-bg"), "{name}");
            assert!(!r.syntax.shiki_theme.is_empty(), "{name}");
            for (key, value) in r.web.css_vars.iter().chain(r.terminal.css_vars.iter()) {
                if key == "--term-selection-bg" {
                    assert!(
                        value.starts_with("rgba(") && value.ends_with(')'),
                        "{name}: var {key} = {value} not rgba(...)"
                    );
                    continue;
                }
                // A group header count's fill carries its tint as an alpha byte, unless the count is opaque.
                let lens: &[usize] = if key.ends_with("-count") {
                    &[7, 9]
                } else {
                    &[7]
                };
                assert!(
                    lens.contains(&value.len())
                        && value.starts_with('#')
                        && value
                            .chars()
                            .skip(1)
                            .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()),
                    "{name}: var {key} = {value} not lowercase #rrggbb"
                );
            }
        }
        let latte = resolve_theme("catppuccin-latte");
        assert_eq!(latte.appearance, ThemeAppearance::Light);
        assert_eq!(latte.syntax.shiki_theme, "catppuccin-latte");
        let dracula = resolve_theme("dracula");
        assert_eq!(dracula.appearance, ThemeAppearance::Dark);
        assert_eq!(dracula.syntax.shiki_theme, "dracula");

        let r = resolve_theme("does-not-exist");
        assert_eq!(r.source, ResolvedThemeSource::Fallback);
        assert_eq!(r.name, "zinc");
    }

    #[test]
    fn web_semantic_color_utilities_have_resolved_vars() {
        let vars = web_semantic_color_vars_used_by_dashboard();
        assert!(
            vars.contains("--color-brand-100")
                && vars.contains("--color-brand-200")
                && vars.contains("--color-brand-300")
                && vars.contains("--color-brand-900")
                && vars.contains("--color-surface-500")
                && vars.contains("--color-surface-600"),
            "test fixture did not observe the known web token gaps: {vars:?}"
        );

        for name in builtin_theme_names() {
            let r = resolve_theme(name);
            for var in &vars {
                assert!(
                    r.web.css_vars.contains_key(var),
                    "{name}: web source uses {var}, but ResolvedTheme does not project it"
                );
            }
        }
    }

    #[test]
    fn light_theme_inverts_surface_ramp_direction() {
        // For a dark theme, surface-950 should be DARKER than surface-900
        // (background); for a light theme, surface-950 should be SLIGHTLY
        // DARKER than surface-900 as a recessed edge, while surface-850
        // / surface-800 lift toward white. Sanity-check the ordering by
        // luminance on Catppuccin Latte vs Empire.
        let light = resolve_theme("catppuccin-latte");
        let bg_light = light.web.css_vars.get("--color-surface-900").unwrap();
        let elevated_light = light.web.css_vars.get("--color-surface-850").unwrap();
        assert!(
            luminance_of_hex(elevated_light) >= luminance_of_hex(bg_light),
            "light theme: surface-850 ({elevated_light}) should be >= surface-900 ({bg_light})"
        );

        let dark = resolve_theme("empire");
        let bg_dark = dark.web.css_vars.get("--color-surface-900").unwrap();
        let deeper_dark = dark.web.css_vars.get("--color-surface-950").unwrap();
        assert!(
            luminance_of_hex(deeper_dark) <= luminance_of_hex(bg_dark),
            "dark theme: surface-950 ({deeper_dark}) should be <= surface-900 ({bg_dark})"
        );
    }

    #[test]
    fn a_lift_that_cannot_clear_every_surface_keeps_the_best_worst_case() {
        // A mid-grey background puts surface-950 on the far side from the pole.
        let bg = Color::Rgb(128, 128, 128);
        let surfaces = [bg, mix(bg, BLACK, 0.45)];
        let worst = |c: Color| {
            surfaces
                .iter()
                .map(|s| contrast_ratio(c, *s))
                .fold(f32::INFINITY, f32::min)
        };
        let lifted = lift_until(WHITE, bg, &surfaces, TEXT_CONTRAST_RATIO);
        assert!(
            worst(WHITE) < TEXT_CONTRAST_RATIO,
            "raw white must miss the floor for the fallback to run"
        );
        assert!(
            worst(BLACK) < worst(WHITE),
            "the pole must read worse than raw white on the worst surface"
        );
        assert_eq!(lifted, WHITE, "raw white reads best on the worst surface");
    }

    #[test]
    fn builtins_clear_contrast_floors() {
        let latte = resolve_theme("catppuccin-latte");
        let fg = color_from_hex(latte.web.css_vars.get("--color-brand-100").unwrap());
        let bg = color_from_hex(latte.web.css_vars.get("--color-brand-900").unwrap());
        let surface = color_from_hex(latte.web.css_vars.get("--color-surface-900").unwrap());
        assert!(
            contrast_ratio(fg, composite(bg, surface, 0.4)) >= 4.5,
            "catppuccin-latte: text-brand-100 must remain readable on bg-brand-900/40"
        );
        // A warning or unread hue too pale to read is lifted; one that reads stays, as in index.css's zinc.
        for (name, lifted) in [("catppuccin-latte", true), ("zinc", false)] {
            let vars = resolve_theme(name).web.css_vars;
            for role in ["warning", "unread", "waiting"] {
                assert_eq!(
                    vars[&format!("--color-status-{role}-text")]
                        != vars[&format!("--color-status-{role}")],
                    lifted,
                    "{name}: status-{role}-text {} lifted off status-{role}",
                    if lifted { "was not" } else { "was" }
                );
            }
        }

        for name in builtin_theme_names() {
            let theme = resolve_theme(name);
            let var = |k: &str| color_from_hex(theme.web.css_vars.get(k).unwrap());
            assert!(
                contrast_ratio(var("--color-text-on-brand"), var("--color-brand-600")) >= 4.5,
                "{name}: color-text-on-brand must remain readable on brand-600"
            );
            // Primary buttons hover to brand-hover and keep their text-on-brand label. No builtin
            // needs the brand-700 fallback.
            let hover = contrast_ratio(var("--color-text-on-brand"), var("--color-brand-hover"));
            assert!(
                hover >= TEXT_CONTRAST_RATIO,
                "{name}: color-text-on-brand on brand-hover (a primary button's hover) is {hover:.2}, below AA"
            );
            assert_eq!(
                var("--color-brand-hover"),
                var("--color-brand-500"),
                "{name}: brand-hover left brand-500"
            );
            // The startup error surfaces' primary button: label on a solid error fill,
            // the same at rest and on hover.
            assert!(
                contrast_ratio(
                    var("--color-text-on-status-error"),
                    var("--color-status-error")
                ) >= TEXT_CONTRAST_RATIO,
                "{name}: color-text-on-status-error must remain readable on status-error"
            );
            // The wizard's inactive View segments: labels on the group's surface-950. The selected
            // one is text-on-brand on brand-600, asserted above.
            let segment = contrast_ratio(var("--color-text-primary"), var("--color-surface-950"));
            assert!(
                segment >= TEXT_CONTRAST_RATIO,
                "{name}: --color-text-primary on --color-surface-950 is {segment:.2}, below body-text AA"
            );
            // Status text on the page, cards and sidebar, and on its own hue's /10 and /15 tints over the page
            // and the sidebar (notices and other tinted labels); unread and waiting titles also on a row's
            // hovered waiting tint, and error and waiting titles plus the phone status words on the open row's
            // fill. Group header counts have their own pair.
            let (page, sidebar) = (var("--color-surface-900"), var("--color-surface-950"));
            for role in [
                "error", "warning", "unread", "waiting", "running", "starting", "stopped",
            ] {
                let (hue, text) = (
                    var(&format!("--color-status-{role}")),
                    var(&format!("--color-status-{role}-text")),
                );
                for (surface, label) in [
                    (page, "surface-900"),
                    (var("--color-surface-850"), "surface-850"),
                    (sidebar, "surface-950"),
                    (composite(hue, page, 0.1), "/10 over surface-900"),
                    (composite(hue, page, 0.15), "/15 over surface-900"),
                    (composite(hue, sidebar, 0.1), "/10 over surface-950"),
                    (composite(hue, sidebar, 0.15), "/15 over surface-950"),
                ]
                .into_iter()
                .chain(
                    [
                        (
                            composite(var("--color-status-waiting"), sidebar, 0.2),
                            "status-waiting/20 over surface-950",
                        ),
                        (
                            composite(var("--color-surface-700"), sidebar, 0.7),
                            "surface-700/70 over surface-950",
                        ),
                    ]
                    .into_iter()
                    .take(match role {
                        "unread" | "waiting" => 1,
                        _ => 0,
                    }),
                )
                .chain(
                    (matches!(
                        role,
                        "error" | "waiting" | "running" | "starting" | "stopped"
                    ))
                    .then(|| {
                        (
                            composite(var("--color-surface-700"), sidebar, 0.7),
                            "surface-700/70 over surface-950",
                        )
                    }),
                ) {
                    let ratio = contrast_ratio(text, surface);
                    assert!(
                        ratio >= TEXT_CONTRAST_RATIO,
                        "{name}: status-{role}-text on {label} is {ratio:.2}, below body-text AA"
                    );
                }
            }
            let top_bar = top_bar_error_contrast(&theme.web.css_vars);
            assert!(
                top_bar >= TEXT_CONTRAST_RATIO,
                "{name}: status-error-text on the top bar is {top_bar:.2}, below body-text AA"
            );
            assert_counts_readable(name, &theme.web.css_vars, |_| Some(true));
            // The notices strip's body text.
            for fg in ["--color-text-primary", "--color-text-subtle"] {
                for surface in ["--color-surface-900", "--color-surface-850"] {
                    let ratio = contrast_ratio(var(fg), var(surface));
                    assert!(
                        ratio >= TEXT_CONTRAST_RATIO,
                        "{name}: {fg} on {surface} is {ratio:.2}, below body-text AA"
                    );
                }
            }
            // The startup error banner's text, on its tint and on its code and log blocks.
            let tint = composite(var("--color-status-error"), var("--color-surface-900"), 0.1);
            for (fg, surface, label) in [
                ("--color-text-primary", tint, "bg-status-error/10"),
                ("--color-text-subtle", tint, "bg-status-error/10"),
                (
                    "--color-text-primary",
                    var("--color-surface-950"),
                    "surface-950",
                ),
                (
                    "--color-text-subtle",
                    var("--color-surface-950"),
                    "surface-950",
                ),
            ] {
                let ratio = contrast_ratio(var(fg), surface);
                assert!(
                    ratio >= TEXT_CONTRAST_RATIO,
                    "{name}: {fg} on {label} is {ratio:.2}, below body-text AA"
                );
            }
            let open_row = composite(var("--color-surface-700"), var("--color-surface-950"), 0.7);
            for (fg, floor) in [
                ("--color-text-primary", READING_TEXT_CONTRAST_RATIO),
                ("--color-text-secondary", READING_TEXT_CONTRAST_RATIO),
                ("--color-text-muted", READING_TEXT_CONTRAST_RATIO),
                ("--color-text-dim", TEXT_CONTRAST_RATIO),
            ] {
                for (surface, label) in [
                    (var("--color-surface-900"), "surface-900"),
                    (var("--color-surface-850"), "surface-850"),
                    (var("--color-surface-800"), "surface-800"),
                    (var("--color-surface-950"), "surface-950"),
                    (tint, "bg-status-error/10"),
                    (open_row, "surface-700/70 over surface-950"),
                ] {
                    let ratio = contrast_ratio(var(fg), surface);
                    assert!(
                        ratio >= floor,
                        "{name}: {fg} on {label} is {ratio:.2}, below {floor}"
                    );
                }
            }
            // A row's activity line is secondary prose under the open row's fill (`sessionRowChrome.ts`).
            let activity = contrast_ratio(var("--color-text-secondary"), open_row);
            assert!(
                activity >= READING_TEXT_CONTRAST_RATIO,
                "{name}: --color-text-secondary on surface-700/70 over surface-950 is {activity:.2}, below secondary prose AAA"
            );
            let canvas = var("--color-surface-900");
            let (primary, secondary) = (
                contrast_ratio(var("--color-text-primary"), canvas),
                contrast_ratio(var("--color-text-secondary"), canvas),
            );
            assert!(
                primary >= secondary + PRIMARY_TEXT_LEAD,
                "{name}: text-primary ({primary:.2}) does not lead text-secondary ({secondary:.2})"
            );
            // Dialog hints, such as the onboarding footer and the tour's Skip button, sit on the
            // modal surface.
            let subtle_on_modal =
                contrast_ratio(var("--color-text-subtle"), var("--color-surface-800"));
            assert!(
                subtle_on_modal >= TEXT_CONTRAST_RATIO,
                "{name}: --color-text-subtle on --color-surface-800 is {subtle_on_modal:.2}, below body-text AA"
            );
            // The sidebar context menu's session picker is body text on surface-800.
            let picker = contrast_ratio(var("--color-text-primary"), var("--color-surface-800"));
            assert!(
                picker >= TEXT_CONTRAST_RATIO,
                "{name}: text-primary on surface-800 is {picker:.2}, below body-text AA"
            );
            // Selected list and menu items: `bg-brand-600/20 text-text-primary`.
            for surface in [
                "--color-surface-900",
                "--color-surface-850",
                "--color-surface-800",
            ] {
                let selected = composite(var("--color-brand-600"), var(surface), 0.2);
                let ratio = contrast_ratio(var("--color-text-primary"), selected);
                assert!(
                    ratio >= TEXT_CONTRAST_RATIO,
                    "{name}: text-primary on selected fill over {surface} is {ratio:.2}, below body-text AA"
                );
            }
            let frame = var("--color-session-active");
            let fill = var("--color-surface-800");
            // The third surface is the fill an open row takes while it is also
            // multi-selected: `bg-brand-500/15` over the sidebar's surface-800.
            let surfaces = [
                ("surface-900", var("--color-surface-900")),
                ("surface-800", fill),
                (
                    "surface-800 + selection tint",
                    composite(var("--color-brand-500"), fill, SELECTION_TINT_ALPHA),
                ),
            ];
            for (label, bg) in surfaces {
                let ratio = contrast_ratio(frame, bg);
                assert!(
                    ratio >= NON_TEXT_CONTRAST_RATIO,
                    "{name}: session-active frame vs {label} is {ratio:.2}, below the non-text floor"
                );
            }
        }
    }

    /// OKLab distance kept between the four role colours: the accent, waiting, unread and running.
    const ROLE_GAP: f32 = 0.05;

    /// The toggles' counts on the page, a waiting ☰ on its own fill, and each group header count's text on its fill
    /// over every header backdrop, the fill's alpha as the browser reads it, and, where `tinted` names it, whether a
    /// count kept its tint.
    fn assert_counts_readable(
        name: &str,
        vars: &BTreeMap<String, String>,
        tinted: impl Fn(&str) -> Option<bool>,
    ) {
        let var = |k: &str| color_from_hex(&vars[k]);
        let [page, sidebar, hover] =
            ["900", "950", "800"].map(|s| var(&format!("--color-surface-{s}")));
        for role in ["unread", "waiting"] {
            let badge = contrast_ratio(var(&format!("--color-status-{role}-badge-text")), page);
            assert!(
                badge >= TEXT_CONTRAST_RATIO,
                "{name}: the {role} toggle count on surface-900 is {badge:.2}"
            );
        }
        let menu = contrast_ratio(var("--color-status-waiting-control-text"), hover);
        assert!(
            menu >= TEXT_CONTRAST_RATIO,
            "{name}: a waiting ☰ on surface-800 is {menu:.2}"
        );
        for role in ["error", "unread", "waiting"] {
            let fill = &vars[&format!("--color-status-{role}-count")];
            let alpha = fill.get(7..9).map_or(1.0, |a| {
                f32::from(u8::from_str_radix(a, 16).unwrap()) / 255.0
            });
            if let Some(tinted) = tinted(role) {
                assert_eq!(
                    fill.len() == 9,
                    tinted,
                    "{name}: the {role} count's fill is {fill}"
                );
            }
            let text = var(&format!("--color-status-{role}-count-text"));
            for backdrop in group_header_backdrops(sidebar, hover) {
                let ratio = contrast_ratio(text, composite(color_from_hex(fill), backdrop, alpha));
                assert!(
                    ratio >= TEXT_CONTRAST_RATIO,
                    "{name}: the {role} count on {} is {ratio:.2}",
                    hex(backdrop)
                );
            }
        }
    }

    #[test]
    fn user_themes_group_counts_stay_readable() {
        // Dark user themes whose counts fell short: the error count at 2:1 at rest on mid grey, where the sidebar wants
        // the pole the page does not; on a lighter grey with a white error, where no text reads on the tint and the
        // count turns opaque; the toggle's white unread count at 4.17:1 on a grey page with a darker sidebar; and a
        // waiting ☰ at 4.23:1 on its own fill.
        for (palette, tinted) in [
            ("#808080/#000000/", Some(true)),
            ("#8a8a8a/#ffffff/", Some(false)),
            ("#7c7c7c/#000000/#ffffff", None),
            ("#707070/#000000/", None),
        ] {
            let mut parts = palette.split('/');
            let [background, error, unread] = [(); 3].map(|_| parts.next().unwrap());
            let mut theme = Theme {
                background: color_from_hex(background),
                error: color_from_hex(error),
                ..Theme::default()
            };
            if !unread.is_empty() {
                theme.unread = color_from_hex(unread);
            }
            let vars = web_projection(&theme, ThemeAppearance::Dark).css_vars;
            assert_counts_readable(palette, &vars, |role| tinted.filter(|_| role == "error"));
        }
        // A hovered plugin page row's waiting title read 4.22:1 here.
        let theme = Theme {
            background: Color::Rgb(0x40, 0x40, 0x40),
            waiting: Color::Rgb(0x80, 0x80, 0x80),
            ..Theme::default()
        };
        let vars = web_projection(&theme, ThemeAppearance::Dark).css_vars;
        let [title, hover] = ["--color-status-waiting-text", "--color-surface-800"]
            .map(|k| color_from_hex(&vars[k]));
        assert!(contrast_ratio(title, hover) >= TEXT_CONTRAST_RATIO);
        // The top bar's error count on dark user themes: the first read 4.39:1 hovered, the second 4.27:1 on a phone.
        for (background, error, border) in [
            (
                Color::Rgb(0x10, 0x10, 0x10),
                Color::Rgb(0xc3, 0x41, 0x41),
                Color::Rgb(0x30, 0x30, 0x30),
            ),
            (
                Color::Rgb(0x16, 0x16, 0x16),
                Color::Rgb(0xc3, 0x5f, 0x5f),
                Color::Rgb(0x20, 0x20, 0x20),
            ),
        ] {
            let theme = Theme {
                background,
                error,
                border,
                ..Theme::default()
            };
            let vars = web_projection(&theme, ThemeAppearance::Dark).css_vars;
            let ratio = top_bar_error_contrast(&vars);
            assert!(
                ratio >= TEXT_CONTRAST_RATIO,
                "the top bar's error count is {ratio:.2} with {}",
                vars["--color-surface-900"]
            );
        }
    }

    /// The shared error text's lowest contrast on the top bar, at rest, hovered, and on a phone's surface-800,
    /// which is read here, not through `top_bar_surfaces`.
    fn top_bar_error_contrast(vars: &BTreeMap<String, String>) -> f32 {
        let var = |k: &str| color_from_hex(&vars[k]);
        let [page, sidebar, border, phone] =
            ["900", "950", "700", "800"].map(|s| var(&format!("--color-surface-{s}")));
        let text = var("--color-status-error-text");
        worst_contrast(text, &top_bar_surfaces(page, sidebar, border, phone))
            .min(contrast_ratio(text, phone))
    }

    #[test]
    fn role_colors_stay_apart() {
        let roles = [
            "--color-brand-500",
            "--color-status-waiting",
            "--color-status-unread",
            "--color-status-running",
        ];
        for name in builtin_theme_names() {
            let vars = resolve_theme(name).web.css_vars;
            for (i, a) in roles.iter().enumerate() {
                for b in &roles[i + 1..] {
                    let gap = oklab_distance(color_from_hex(&vars[*a]), color_from_hex(&vars[*b]));
                    assert!(
                        gap >= ROLE_GAP,
                        "{name}: {a} and {b} are {gap:.3} apart, under {ROLE_GAP}"
                    );
                }
            }
        }
        // A user theme whose waiting is its accent gets a waiting of its own, also when both are the readable
        // pole; warnings keep the theme's colour.
        for shared in [Color::Rgb(0xfe, 0x64, 0x0b), WHITE] {
            let theme = Theme {
                waiting: shared,
                accent: shared,
                ..Theme::default()
            };
            let vars = web_projection(&theme, ThemeAppearance::Dark).css_vars;
            let gap = oklab_distance(color_from_hex(&vars["--color-status-waiting"]), shared);
            assert!(
                gap >= ROLE_GAP,
                "user theme: waiting is {gap:.3} from its accent {}",
                hex(shared)
            );
            assert_eq!(vars["--color-status-warning"], hex(shared));
        }
    }

    #[test]
    fn primary_text_stays_ahead_of_secondary_on_a_mid_tone_background() {
        // Black on #aaaaaa reaches only about 9:1, so secondary must not take the pole as well.
        let theme = Theme {
            background: Color::Rgb(0xaa, 0xaa, 0xaa),
            hint: Color::Rgb(0xee, 0xee, 0xee),
            text: Color::Rgb(0, 0, 0),
            ..Theme::default()
        };
        let projection = web_projection(&theme, ThemeAppearance::Light);
        let var = |k: &str| color_from_hex(projection.css_vars.get(k).unwrap());
        let bg = var("--color-surface-900");
        let primary = contrast_ratio(var("--color-text-primary"), bg);
        let secondary = contrast_ratio(var("--color-text-secondary"), bg);
        assert!(
            primary > secondary,
            "primary {primary:.2} does not lead secondary {secondary:.2}"
        );
    }

    #[test]
    fn session_active_frame_lifts_away_from_the_real_background() {
        // A theme whose declared appearance disagrees with its background:
        // the frame must still separate from the surfaces it paints on
        // rather than lifting toward the pole the metadata names.
        let theme = Theme {
            background: Color::Rgb(0xff, 0xff, 0xff),
            accent: Color::Rgb(0xff, 0xff, 0xff),
            ..Theme::default()
        };

        let projection = web_projection(&theme, ThemeAppearance::Dark);
        let frame = color_from_hex(projection.css_vars.get("--color-session-active").unwrap());
        for surface in ["--color-surface-900", "--color-surface-800"] {
            let bg = color_from_hex(projection.css_vars.get(surface).unwrap());
            assert!(
                contrast_ratio(frame, bg) >= NON_TEXT_CONTRAST_RATIO,
                "white-background theme: session-active frame vs {surface} is below the non-text floor"
            );
        }
    }

    #[test]
    fn session_active_frame_keeps_the_accent_when_it_already_separates() {
        // Only accents that cannot clear the floor on their own move, so a
        // theme's active row stays recognisably its own accent color.
        let empire = resolve_theme("empire");
        assert_eq!(
            empire.web.css_vars.get("--color-session-active").unwrap(),
            empire.web.css_vars.get("--color-brand-500").unwrap()
        );

        // Latte's orange accent lands at 2.64:1 on its near-white
        // background, so the light projection has to darken it.
        let latte = resolve_theme("catppuccin-latte");
        assert_ne!(
            latte.web.css_vars.get("--color-session-active").unwrap(),
            latte.web.css_vars.get("--color-brand-500").unwrap()
        );
    }

    #[test]
    fn on_brand_token_uses_wcag_contrast_for_custom_mid_amber() {
        let theme = Theme {
            accent: Color::Rgb(0xb6, 0x76, 0x08),
            ..Theme::default()
        };

        let projection = web_projection(&theme, ThemeAppearance::Dark);
        let fg = color_from_hex(projection.css_vars.get("--color-text-on-brand").unwrap());
        let bg = color_from_hex(projection.css_vars.get("--color-brand-600").unwrap());

        assert_eq!(fg, WHITE);
        assert!(
            contrast_ratio(BLACK, bg) < 4.5,
            "regression fixture should keep black below AA contrast"
        );
        assert!(
            contrast_ratio(fg, bg) >= 4.5,
            "custom amber text-on-brand must use the WCAG-readable foreground"
        );
        // White reads 3.76:1 on this accent's brand-500, so the hover falls back to brand-700.
        let hover = color_from_hex(projection.css_vars.get("--color-brand-hover").unwrap());
        let ratio = contrast_ratio(fg, hover);
        assert!(
            ratio >= TEXT_CONTRAST_RATIO,
            "custom amber text-on-brand on brand-hover is {ratio:.2}, below AA"
        );
    }

    fn luminance_of_hex(hex: &str) -> f32 {
        let s = hex.trim_start_matches('#');
        let r = u8::from_str_radix(&s[0..2], 16).unwrap();
        let g = u8::from_str_radix(&s[2..4], 16).unwrap();
        let b = u8::from_str_radix(&s[4..6], 16).unwrap();
        relative_luminance(Color::Rgb(r, g, b))
    }

    #[test]
    fn a_light_terminal_keeps_text_written_for_dark_terminals_readable() {
        for name in builtin_theme_names() {
            let r = resolve_theme(name);
            let term = |k: &str| color_from_hex(&r.terminal.css_vars[k]);
            let (bg, fg) = (term("--term-bg"), term("--term-fg"));
            match r.appearance {
                ThemeAppearance::Dark => {
                    assert_eq!(
                        term("--term-color-0"),
                        bg,
                        "{name}: black is the background"
                    );
                    assert_eq!(term("--term-color-7"), fg, "{name}: white is the text");
                }
                ThemeAppearance::Light => {
                    // Black is the text, and the whites programs print text in stay legible on the page.
                    assert_eq!(term("--term-color-0"), fg, "{name}: black is the text");
                    for white in ["--term-color-7", "--term-color-15"] {
                        let ratio = contrast_ratio(term(white), bg);
                        assert!(
                            ratio >= 3.0,
                            "{name}: {white} on the background is {ratio:.2}"
                        );
                    }
                }
            }
        }
    }

    fn color_from_hex(hex: &str) -> Color {
        let s = hex.trim_start_matches('#');
        let r = u8::from_str_radix(&s[0..2], 16).unwrap();
        let g = u8::from_str_radix(&s[2..4], 16).unwrap();
        let b = u8::from_str_radix(&s[4..6], 16).unwrap();
        Color::Rgb(r, g, b)
    }

    fn web_semantic_color_vars_used_by_dashboard() -> BTreeSet<String> {
        let mut vars = BTreeSet::new();
        let web_src = Path::new(env!("CARGO_MANIFEST_DIR")).join("../web/src");
        collect_web_semantic_color_vars(&web_src, &mut vars);
        vars
    }

    fn collect_web_semantic_color_vars(path: &Path, vars: &mut BTreeSet<String>) {
        if path.is_dir() {
            for entry in fs::read_dir(path).unwrap() {
                collect_web_semantic_color_vars(&entry.unwrap().path(), vars);
            }
            return;
        }

        let Some(ext) = path.extension().and_then(|ext| ext.to_str()) else {
            return;
        };
        if !matches!(ext, "css" | "ts" | "tsx") {
            return;
        }

        let content = fs::read_to_string(path).unwrap();
        collect_css_var_references(&content, vars);
        collect_tailwind_color_utilities(&content, vars);
    }

    fn collect_css_var_references(content: &str, vars: &mut BTreeSet<String>) {
        let mut offset = 0;
        while let Some(pos) = content[offset..].find("--color-") {
            let start = offset + pos;
            let end = content[start..]
                .find(|c: char| !(c.is_ascii_alphanumeric() || c == '-'))
                .map_or(content.len(), |rel| start + rel);
            let name = &content[start..end];
            if semantic_color_name(name.trim_start_matches("--color-")) {
                vars.insert(name.to_string());
            }
            offset = end;
        }
    }

    fn collect_tailwind_color_utilities(content: &str, vars: &mut BTreeSet<String>) {
        for raw in content.split(|c: char| {
            !(c.is_ascii_alphanumeric() || matches!(c, '-' | ':' | '/' | '_' | '[' | ']' | '.'))
        }) {
            let utility = raw
                .rsplit(':')
                .next()
                .unwrap_or(raw)
                .trim_start_matches('!');
            for prefix in [
                "bg-",
                "text-",
                "border-",
                "ring-",
                "outline-",
                "divide-",
                "from-",
                "via-",
                "to-",
                "fill-",
                "stroke-",
                "caret-",
                "decoration-",
                "shadow-",
            ] {
                if let Some(color) = utility.strip_prefix(prefix) {
                    let color = color.split('/').next().unwrap_or(color);
                    // A trailing dash is a class built by interpolation
                    // (`bg-status-${suffix}`), not a token to look up.
                    if !color.ends_with('-') && semantic_color_name(color) {
                        vars.insert(format!("--color-{color}"));
                    }
                }
            }
        }
    }

    fn semantic_color_name(name: &str) -> bool {
        name.starts_with("brand-")
            || name.starts_with("accent-")
            || name.starts_with("surface-")
            || name.starts_with("text-")
            || name.starts_with("status-")
            || name.starts_with("diff-")
            || matches!(
                name,
                "text-on-brand"
                    | "selection"
                    | "session-selection"
                    | "session-active"
                    | "terminal-active"
                    | "branch"
                    | "sandbox"
            )
    }
}
