use ratatui::layout::{Alignment, Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use ratatui::Frame;
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use crate::app::{App, Screen};
use crate::theme::ResolvedTheme;

mod drawer;
mod editor;
mod list;
mod modal;

/// Draw the whole UI for the current frame.
pub fn draw(f: &mut Frame, app: &mut App) {
    // When open, the drawer takes a fixed-width column on the left and the active
    // screen renders in what remains. It's list-only: opening a note (from the
    // list or from the drawer itself) switches to the editor without closing the
    // drawer, so gate on screen here rather than relying on that state.
    let main = if app.drawer_open && app.screen == Screen::List {
        let cols = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([Constraint::Length(drawer::DRAWER_W), Constraint::Min(0)])
            .split(f.area());
        drawer::draw(f, app, cols[0]);
        cols[1]
    } else {
        f.area()
    };

    match app.screen {
        Screen::List => list::draw(f, app, main),
        Screen::Editor => editor::draw(f, app, main),
    }
    modal::draw(f, app);
}

/// Render the single-row bottom bar: an optional shortcuts hint (or, taking
/// priority, a transient status message) on the left, and an optional
/// right-aligned indicator (e.g. refinement status) on the right.
pub fn draw_bottom_bar(
    f: &mut Frame,
    area: Rect,
    theme: &ResolvedTheme,
    hint: Option<&str>,
    status_msg: &str,
    right: Option<(&str, Color)>,
) {
    let right_w = right
        .map(|(t, _)| t.chars().count() as u16 + 2)
        .unwrap_or(0);
    let cols = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Min(0), Constraint::Length(right_w)])
        .split(area);

    if !status_msg.is_empty() {
        let p = Paragraph::new(Line::from(Span::styled(
            format!(" {status_msg} "),
            Style::default().fg(theme.status),
        )));
        f.render_widget(p, cols[0]);
    } else if let Some(h) = hint {
        let p = Paragraph::new(Line::from(Span::styled(
            h,
            Style::default().fg(theme.footer_fg).bg(theme.footer_bg),
        )));
        f.render_widget(p, cols[0]);
    }

    if let Some((text, color)) = right {
        let p = Paragraph::new(Line::from(Span::styled(
            format!("{text} "),
            Style::default().fg(color).add_modifier(Modifier::BOLD),
        )))
        .alignment(Alignment::Right);
        f.render_widget(p, cols[1]);
    }
}

/// Centered rectangle occupying `px`% width and `py`% height of `area`.
pub fn centered_rect(px: u16, py: u16, area: Rect) -> Rect {
    let vertical = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Percentage((100 - py) / 2),
            Constraint::Percentage(py),
            Constraint::Percentage((100 - py) / 2),
        ])
        .split(area);
    Layout::default()
        .direction(Direction::Horizontal)
        .constraints([
            Constraint::Percentage((100 - px) / 2),
            Constraint::Percentage(px),
            Constraint::Percentage((100 - px) / 2),
        ])
        .split(vertical[1])[1]
}

/// A `width_pct`%-wide (centered horizontally), `height`-row-tall rectangle
/// anchored to the bottom of `area`, leaving `margin` blank rows below it —
/// e.g. `margin: 1` sits it directly above a one-row footer bar, card-style,
/// rather than floating in the middle of the screen. `height` is capped to
/// whatever room is actually available above the margin.
pub fn bottom_rect(width_pct: u16, height: u16, area: Rect, margin: u16) -> Rect {
    let height = height.min(area.height.saturating_sub(margin));
    let width = (area.width as u32 * width_pct as u32 / 100) as u16;
    let x = area.x + (area.width.saturating_sub(width)) / 2;
    let y = area.y + area.height.saturating_sub(margin + height);
    Rect { x, y, width, height }
}

/// Truncate to `max` display columns, appending an ellipsis when shortened.
/// Measured in terminal cell width (not char count), so a wide character
/// (CJK, emoji — 2 cells) can't make the result overflow its tile.
pub fn truncate(s: &str, max: usize) -> String {
    if max == 0 {
        return String::new();
    }
    if s.width() <= max {
        return s.to_string();
    }
    let budget = max.saturating_sub(1); // leave room for the ellipsis
    let mut kept = String::new();
    let mut w = 0usize;
    for c in s.chars() {
        let cw = c.width().unwrap_or(0);
        if w + cw > budget {
            break;
        }
        kept.push(c);
        w += cw;
    }
    format!("{kept}…")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn truncate_leaves_short_strings_untouched() {
        assert_eq!(truncate("hello", 10), "hello");
        assert_eq!(truncate("hello", 5), "hello");
    }

    #[test]
    fn truncate_counts_display_columns_not_chars_for_wide_characters() {
        // 4 CJK chars = 8 columns. A char-count truncate to "max=5" would keep
        // all 4 chars (4 <= 5) and overflow to 8 columns; a width-aware one
        // must keep only 2 (4 columns) plus the ellipsis, fitting in 5.
        let out = truncate("你好世界", 5);
        assert_eq!(out, "你好…");
        assert!(out.width() <= 5);
    }

    #[test]
    fn bottom_rect_does_not_overflow_on_wide_terminals() {
        let area = Rect { x: 0, y: 0, width: 1000, height: 40 };
        let rect = bottom_rect(100, 5, area, 2);
        assert_eq!(rect.width, 1000);
        assert_eq!(rect.height, 5);
        assert_eq!(rect.x, 0);
        assert_eq!(rect.y, 33);
    }
}
