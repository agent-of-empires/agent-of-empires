//! Scroll calculation for lists with "N more above/below" indicators.

pub struct ScrollLayout {
    pub scroll_offset: usize,
    pub list_visible: usize,
    pub has_more_above: bool,
    pub has_more_below: bool,
}

/// Calculate scroll offset and visible item count for a list that shows
/// "[N more above]" / "[N more below]" indicator lines when items overflow.
///
/// The indicators themselves consume 1 line each, reducing the space available
/// for actual items. This function handles the resulting dependency correctly
/// and suppresses indicators when `visible_height <= 1`.
pub fn calculate_scroll(total: usize, cursor: usize, visible_height: usize) -> ScrollLayout {
    let scroll_offset = if total <= visible_height || visible_height == 0 {
        0
    } else {
        let first_page = visible_height.saturating_sub(1);
        if cursor < first_page {
            0
        } else {
            let mid_page = visible_height.saturating_sub(2).max(1);
            let raw_offset = cursor + 1 - mid_page;
            let last_page = visible_height.saturating_sub(1);
            let max_offset = total.saturating_sub(last_page);
            raw_offset.min(max_offset)
        }
    };

    let has_more_above = scroll_offset > 0;
    let items_from_offset = total.saturating_sub(scroll_offset);

    // When visible_height <= 1, suppress indicators entirely to ensure at
    // least the selected item is shown.
    let (mut list_visible, mut has_more_above, mut has_more_below) = if visible_height <= 1 {
        (items_from_offset.min(visible_height), false, false)
    } else {
        let available = if has_more_above {
            visible_height - 1
        } else {
            visible_height
        };
        if items_from_offset > available {
            (available.saturating_sub(1), has_more_above, true)
        } else {
            (items_from_offset.min(available), has_more_above, false)
        }
    };

    // When visible_height is very small (e.g., 2), both indicators can
    // consume all available space. Drop indicators to guarantee at least
    // 1 item is visible.
    if list_visible == 0 && total > 0 && visible_height > 0 {
        if has_more_below {
            has_more_below = false;
            list_visible = 1;
        }
        if list_visible == 0 && has_more_above {
            has_more_above = false;
            list_visible = 1;
        }
    }

    ScrollLayout {
        scroll_offset,
        list_visible,
        has_more_above,
        has_more_below,
    }
}

/// [`calculate_scroll`] for items that span several lines: `heights[i]` is item `i`'s
/// line count. `list_visible` counts items, and the cursor item always shows in full.
pub fn calculate_weighted_scroll(
    heights: &[usize],
    cursor: usize,
    visible_height: usize,
) -> ScrollLayout {
    let base = calculate_scroll(heights.len(), cursor, visible_height);
    if visible_height <= 1 || heights.iter().all(|&h| h == 1) {
        return base;
    }
    let fit = |offset: usize, budget: usize| {
        let mut used = 0;
        let mut count = 0;
        for &h in &heights[offset..] {
            // An item taller than the budget fills it, its first lines showing.
            let h = h.min(budget);
            if used + h > budget {
                break;
            }
            used += h;
            count += 1;
        }
        count.max(1)
    };
    // Height 2 has no line left for a second indicator; it yields as in `calculate_scroll`.
    let mut offset = base.scroll_offset;
    loop {
        let above = usize::from(offset > 0);
        let mut visible = fit(offset, visible_height - above);
        let mut below = offset + visible < heights.len();
        if below && visible_height - above > 1 {
            visible = fit(offset, visible_height - above - 1);
        } else if below && visible_height - above <= 1 {
            below = false;
        }
        if cursor < offset + visible || offset >= cursor {
            let mut above = offset > 0;
            let mut below = below && offset + visible < heights.len();
            // A lone selected item that does not fit with its indicators
            // takes their lines; one taller than the viewport is clipped.
            if visible == 1 && offset == cursor {
                if heights[offset] + usize::from(above) + usize::from(below) > visible_height {
                    below = false;
                }
                if heights[offset] + usize::from(above) > visible_height {
                    above = false;
                }
            }
            return ScrollLayout {
                scroll_offset: offset,
                list_visible: visible,
                has_more_above: above,
                has_more_below: below,
            };
        }
        offset += 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn weighted_scroll_keeps_the_cursor_item_whole() {
        // (heights, cursor, height) -> (offset, visible, more above, more below).
        let cases = [
            ((vec![1, 1, 1], 2, 3), (0, 3, false, false)),
            ((vec![1, 3, 1, 1], 0, 5), (0, 2, false, true)),
            ((vec![1, 3, 1, 1], 3, 5), (2, 2, true, false)),
            ((vec![1, 3, 1, 1], 1, 5), (0, 2, false, true)),
            // Height 2 stays weighted; a selected item that does not fit with
            // its indicators drops them, and one taller than the view is clipped.
            ((vec![1, 3, 1], 1, 2), (1, 1, false, false)),
            ((vec![1, 9, 1], 1, 4), (1, 1, false, false)),
            ((vec![1, 5, 1], 1, 5), (1, 1, false, false)),
        ];
        for ((heights, cursor, height), want) in cases {
            let s = calculate_weighted_scroll(&heights, cursor, height);
            let got = (
                s.scroll_offset,
                s.list_visible,
                s.has_more_above,
                s.has_more_below,
            );
            assert_eq!(got, want, "{heights:?} cursor {cursor} height {height}");
        }
    }
}
