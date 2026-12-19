//! Splice a tmux window's panes into one screen-shaped snapshot.
//!
//! `capture-pane` is per-pane and tmux has no command that returns a window
//! with its panes composited, so the preview historically showed only the
//! pinned `^.0` pane and a user split was invisible (see
//! [`crate::tmux::Session::capture_window_composited_with_cursor`] for the capture side).
//! This module is the pure half: given each pane's geometry and its captured
//! rows, lay them back out on the window grid and draw tmux-style borders in
//! the gaps between them.
//!
//! Compositing is read-only and changes nothing about input routing, which
//! stays pinned to `^.0` (#435, #488).
//!
//! Known residual: a window row covered by no pane (a `pane-border-status
//! top` status line, which tmux draws itself and no capture sees) is filled
//! with a full-width border rule. Cursor translation does not remove that row;
//! dropping it would render fewer than `window_height` rows and rebase every
//! consumer, so the rule stays.

/// One pane's rectangle within its window, from
/// `#{pane_left} #{pane_top} #{pane_width} #{pane_height}`. Public because
/// [`crate::tmux::PaneCursor::composite_pane0`] exposes it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PaneGeom {
    pub left: u16,
    pub top: u16,
    pub width: u16,
    pub height: u16,
}

impl PaneGeom {
    /// Parse the four space-separated fields tmux emits for a pane's
    /// rectangle. Returns `None` for a malformed line so a single unparseable
    /// pane degrades that pane to border fill rather than failing the frame.
    pub(crate) fn parse(line: &str) -> Option<Self> {
        let mut f = line.split_whitespace();
        let left = f.next()?.parse().ok()?;
        let top = f.next()?.parse().ok()?;
        let width = f.next()?.parse().ok()?;
        let height = f.next()?.parse().ok()?;
        Some(Self {
            left,
            top,
            width,
            height,
        })
    }

    fn covers_row(&self, row: u16) -> bool {
        row >= self.top && row < self.top.saturating_add(self.height)
    }

    /// Whether two pane rectangles share any cell.
    ///
    /// Zoomed panes (`C-b z`) overlap their neighbours, but [`composite_window`]
    /// requires a tiling. [`crate::tmux::Session::capture_window_layout_with_deadline`]
    /// drops overlapping panes to avoid a scrambled frame.
    pub(crate) fn overlaps(&self, other: &Self) -> bool {
        let x_overlap = self.left < other.left.saturating_add(other.width)
            && other.left < self.left.saturating_add(self.width);
        let y_overlap = self.top < other.top.saturating_add(other.height)
            && other.top < self.top.saturating_add(self.height);
        x_overlap && y_overlap
    }

    fn covers(&self, row: u16, col: u16) -> bool {
        self.covers_row(row) && col >= self.left && col < self.left.saturating_add(self.width)
    }
}

/// A pane's rectangle plus its rows, each already padded to `geom.width`
/// display columns by [`crate::tmux::vt::capture_rows_padded`].
pub(crate) struct CapturedPane {
    pub id: String,
    pub geom: PaneGeom,
    pub rows: Vec<String>,
}

/// A window's dimensions and every pane's rectangle plus captured rows.
///
/// Held as a unit so the live preview can cache one across frames: the panes
/// the user is only *watching* refresh on a lazy cadence, while pane 0 (the
/// one receiving input, whose latency is the only one that can be felt) is
/// re-rendered every frame from its VT grid.
pub(crate) struct WindowLayout {
    pub window_width: u16,
    pub window_height: u16,
    pub panes: Vec<CapturedPane>,
}

impl WindowLayout {
    pub(crate) fn composite(&self) -> String {
        composite_window(self.window_width, self.window_height, &self.panes)
    }

    /// The first pane's rectangle. Pane indices follow layout order, but the
    /// top-left pane can still have a non-zero origin when window chrome
    /// reserves rows or columns. Keep that origin as geometry, not an assumed
    /// `(0, 0)`.
    pub(crate) fn first_pane(&self) -> Option<PaneGeom> {
        self.panes.first().map(|p| p.geom)
    }

    pub(crate) fn first_pane_id(&self) -> Option<&str> {
        self.panes.first().map(|pane| pane.id.as_str())
    }

    /// Composite with the first pane's rows swapped for `rows`, for the live
    /// path's fresh VT-grid frame over a cached layout.
    pub(crate) fn composite_with_first_pane_rows(&self, pane_id: &str, rows: &[String]) -> String {
        let Some(first) = self.panes.first().filter(|first| first.id == pane_id) else {
            return self.composite();
        };
        let mut panes: Vec<CapturedPane> = Vec::with_capacity(self.panes.len());
        panes.push(CapturedPane {
            id: first.id.clone(),
            geom: first.geom,
            rows: rows.to_vec(),
        });
        for pane in &self.panes[1..] {
            panes.push(CapturedPane {
                id: pane.id.clone(),
                geom: pane.geom,
                rows: pane.rows.clone(),
            });
        }
        composite_window(self.window_width, self.window_height, &panes)
    }
}

/// Drop a composed row's trailing padding, which buys nothing and only risks
/// the renderer wrapping a row that is exactly the viewport width.
///
/// Trailing spaces are only padding when nothing is colouring them. The
/// rightmost pane's last row may legitimately end in a background fill running
/// to the window edge (a status bar, a selection), which arrives here as an SGR
/// followed by spaces; blanket-trimming those would strip the cells while
/// leaving the escape, silently shortening the fill.
/// [`crate::tmux::vt::capture_rows_padded`] treats a styled blank as content
/// for the same reason, so this keeps the two halves of the pipeline agreeing.
///
/// Padding this module and `capture_rows_padded` append is always introduced by
/// an explicit reset, so a reset immediately before the spaces is the signal
/// that they are safe to drop (along with the now-pointless reset). A row of
/// bare spaces carrying no escapes at all is a blank row and trims to nothing.
fn trim_padding(line: &str) -> &str {
    let trimmed = line.trim_end_matches(' ');
    if trimmed.len() == line.len() {
        return line;
    }
    if let Some(rest) = trimmed.strip_suffix(SGR_RESET) {
        return rest;
    }
    // Unstyled blanks: no escape anywhere, so there is nothing to preserve.
    if !trimmed.contains('\x1b') {
        return trimmed;
    }
    // Spaces under a live SGR: a coloured fill, not padding.
    line
}

/// The reset [`crate::tmux::vt::capture_rows_padded`] emits before padding a row
/// out to its pane's width.
const SGR_RESET: &str = "\x1b[0m";

/// Border glyphs. tmux draws proper tee/cross junctions; a preview only needs
/// the two edges, so a full-width gap row is drawn as an unbroken rule rather
/// than tracking which columns carry a vertical border through it.
const BORDER_VERTICAL: char = '│';
const BORDER_HORIZONTAL: char = '─';
/// Where a horizontal and a vertical rule cross. Reached only when no pane
/// touches the cell orthogonally but one touches it diagonally.
const BORDER_CROSS: char = '┼';

/// Lay `panes` back onto a `window_width` x `window_height` grid and return the
/// rows, each terminated by `\n`, ready to be handed to the preview cache like a
/// single-pane `capture-pane` result.
///
/// Every row is TERMINATED rather than joined, matching `capture-pane`, so the
/// result always counts `window_height` lines. Joining instead lost the last row
/// whenever it was blank (a stacked split with an idle shell underneath), because
/// `str::lines` and the renderer's ANSI parser both drop a trailing empty segment.
/// The cursor is rebased onto `window_height`, so a short count painted it a row
/// above the text, and only for some splits, since a side-by-side border glyph
/// makes the last row non-empty.
///
/// Walks each window row left to right, emitting a pane's row whole whenever
/// the cursor reaches that pane's left edge and a border glyph otherwise. Rows
/// are emitted whole, never sliced at a column, which is what keeps the
/// ANSI-laden content correct: slicing a styled row at a display column would
/// mean parsing SGR state mid-string.
///
/// A column the walk cannot attribute to any pane advances by one and is
/// filled, so a layout this function does not understand degrades to border
/// fill instead of panicking or dropping the frame.
pub(crate) fn composite_window(
    window_width: u16,
    window_height: u16,
    panes: &[CapturedPane],
) -> String {
    let mut out = String::new();
    for row in 0..window_height {
        // A gap is a horizontal rule next to a pane above/below, vertical next to one
        // left/right, a cross where only a diagonal touches, and blank otherwise.
        let covered = |r: u16, c: u16| panes.iter().any(|p| p.geom.covers(r, c));
        let gap_fill = |col: u16| -> char {
            let up = row.checked_sub(1);
            let left = col.checked_sub(1);
            let down = row.saturating_add(1);
            let right = col.saturating_add(1);
            if up.is_some_and(|r| covered(r, col)) || covered(down, col) {
                BORDER_HORIZONTAL
            } else if left.is_some_and(|c| covered(row, c)) || covered(row, right) {
                BORDER_VERTICAL
            } else if up.zip(left).is_some_and(|(r, c)| covered(r, c))
                || up.is_some_and(|r| covered(r, right))
                || left.is_some_and(|c| covered(down, c))
                || covered(down, right)
            {
                BORDER_CROSS
            } else {
                ' '
            }
        };

        let mut line = String::new();
        let mut col = 0u16;
        // Pane content may leave its SGR live; reset before drawing a border.
        let mut sgr_live = false;
        while col < window_width {
            let hit = panes
                .iter()
                .find(|p| p.geom.left == col && p.geom.covers_row(row));
            match hit {
                Some(pane) if pane.geom.width > 0 => {
                    if let Some(text) = pane.rows.get((row - pane.geom.top) as usize) {
                        line.push_str(text);
                        // A row that already ends in the padding reset needs no
                        // second one; only a fill running to the pane's own right
                        // edge leaves the colour set.
                        sgr_live = text.contains('\x1b') && !text.ends_with(SGR_RESET);
                    } else {
                        // Short capture (pane resized mid-frame): pad rather
                        // than shift every pane to its right.
                        line.extend(std::iter::repeat_n(' ', pane.geom.width as usize));
                    }
                    col = col.saturating_add(pane.geom.width);
                }
                _ => {
                    if sgr_live {
                        line.push_str(SGR_RESET);
                        sgr_live = false;
                    }
                    line.push(gap_fill(col));
                    col = col.saturating_add(1);
                }
            }
        }
        out.push_str(trim_padding(&line));
        out.push('\n');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pane(left: u16, top: u16, width: u16, height: u16, rows: &[&str]) -> CapturedPane {
        CapturedPane {
            id: format!("%{left}_{top}"),
            geom: PaneGeom {
                left,
                top,
                width,
                height,
            },
            rows: rows.iter().map(|r| r.to_string()).collect(),
        }
    }

    fn layout(w: u16, h: u16, panes: Vec<CapturedPane>) -> WindowLayout {
        WindowLayout {
            window_width: w,
            window_height: h,
            panes,
        }
    }

    #[test]
    fn first_pane_rows_swap_leaves_the_others_alone() {
        let l = layout(
            9,
            2,
            vec![
                pane(0, 0, 4, 2, &["old1", "old2"]),
                pane(5, 0, 4, 2, &["keep", "same"]),
            ],
        );
        let first = l.first_pane().expect("a first pane");
        assert_eq!((first.left, first.top), (0, 0));
        let fresh = vec!["new1".to_string(), "new2".to_string()];
        assert_eq!(
            l.composite_with_first_pane_rows("%0_0", &fresh),
            "new1│keep\nnew2│same\n"
        );
        // The cached layout is not consumed: the next frame swaps again.
        assert_eq!(l.composite(), "old1│keep\nold2│same\n");
        assert_eq!(
            l.composite_with_first_pane_rows("%5_0", &fresh),
            l.composite(),
            "a secondary pane's grid must not replace the agent rectangle"
        );
        assert_eq!(
            layout(3, 1, vec![]).composite_with_first_pane_rows("%0_0", &["x".to_string()]),
            "\n"
        );
    }
}
