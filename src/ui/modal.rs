use ratatui::layout::{Alignment, Constraint, Direction, Layout};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span, Text};
use ratatui::widgets::{Block, BorderType, Borders, Clear, Padding, Paragraph, Wrap};
use ratatui::Frame;
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use crate::app::{filter_blocks, filter_symbols, App, Modal, PaletteOrigin};
use crate::ui::{centered_rect, truncate};

pub fn draw(f: &mut Frame, app: &App) {
    let accent = app.theme.accent;
    match &app.modal {
        Modal::None => {}
        Modal::Help => draw_help(f, app),
        Modal::ConfirmDelete => draw_box(
            f,
            " Delete note ",
            "Delete this note?\nThis cannot be undone.\n\n[y] yes     [n] no",
            Color::Red,
        ),
        Modal::ConfirmDeleteFolder(id) => {
            let (title, count) = app
                .folders
                .iter()
                .find(|fd| &fd.id == id)
                .map(|fd| (fd.title.clone(), app.folder_notes(id).len()))
                .unwrap_or_else(|| ("this folder".to_string(), 0));
            let notes = if count == 1 { "note" } else { "notes" };
            let body = format!(
                "Delete folder “{title}”?\nIts {count} {notes} will move to the top level.\n\n[y] yes     [n] no"
            );
            draw_box(f, " Delete folder ", &body, Color::Red);
        }
        Modal::Error(msg) => draw_box(f, " Error ", msg, Color::Red),
        Modal::Info(msg) => draw_box(f, " Exported ", msg, app.theme.status),
        Modal::SetupNeeded(msg) => draw_setup_needed(f, app, msg),
        Modal::TitleEdit { buf, cursor } => draw_title_edit(f, app, buf, *cursor),
        Modal::Export(buf) => draw_input(
            f,
            " Export path — Enter to save, Esc to cancel ",
            buf,
            accent,
        ),
        Modal::ConfirmOverwriteExport(path) => draw_box(
            f,
            " Overwrite file? ",
            &format!("This file already exists:\n{path}\n\n[y] overwrite     [n] cancel"),
            Color::Red,
        ),
        Modal::NewFolder(buf) => draw_input(
            f,
            " New folder — Enter to create, Esc to cancel ",
            buf,
            accent,
        ),
        Modal::MoveNote { sel, .. } => draw_move(f, app, *sel, accent),
        Modal::CustomPrompt(buf) => draw_custom_prompt(f, app, buf),
        Modal::SymbolPicker { query, sel } => draw_symbol_picker(f, app, query, *sel),
        Modal::CommandPalette { query, sel, origin } => {
            draw_command_palette(f, app, query, *sel, *origin)
        }
        Modal::ConfirmQuit => draw_box(
            f,
            " Quit memo? ",
            "Your notes are saved.\n\n[y] quit     [n] stay",
            Color::Red,
        ),
    }
}

/// A selectable list of move destinations: "top level" plus every folder.
fn draw_move(f: &mut Frame, app: &App, sel: usize, accent: Color) {
    let area = centered_rect(60, 50, f.area());
    f.render_widget(Clear, area);

    let mut rows: Vec<Line> = Vec::with_capacity(app.folders.len() + 1);
    let mut push_row = |idx: usize, label: String| {
        let selected = idx == sel;
        let marker = if selected { "› " } else { "  " };
        let style = if selected {
            Style::default().fg(accent).add_modifier(Modifier::BOLD)
        } else {
            Style::default()
        };
        rows.push(Line::from(Span::styled(format!("{marker}{label}"), style)));
    };
    push_row(0, "Top level (no folder)".to_string());
    for (i, folder) in app.folders.iter().enumerate() {
        push_row(i + 1, folder.title.clone());
    }

    let para = Paragraph::new(Text::from(rows))
        .block(
            Block::default()
                .borders(Borders::ALL)
                .title(" Move to folder — ↑↓ choose · Enter confirm · Esc cancel ")
                .border_style(Style::default().fg(accent)),
        )
        .wrap(Wrap { trim: false });
    f.render_widget(para, area);
}

fn draw_custom_prompt(f: &mut Frame, app: &App, buf: &str) {
    let area = centered_rect(62, 38, f.area());
    f.render_widget(Clear, area);

    let theme = &app.theme;
    let border_type = if theme.rounded_tiles {
        BorderType::Rounded
    } else {
        BorderType::Plain
    };

    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(border_type)
        .border_style(Style::default().fg(theme.accent));
    let inner = block.inner(area);
    f.render_widget(block, area);

    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(1), // ✦ header
            Constraint::Length(1), // divider
            Constraint::Min(0),    // prompt text
            Constraint::Length(1), // footer hint
        ])
        .split(inner);

    // Header
    f.render_widget(
        Paragraph::new(Line::from(vec![
            Span::styled(
                " ✦ ",
                Style::default().fg(Color::Rgb(127, 0, 255)).add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                "custom refine prompt",
                Style::default()
                    .fg(theme.accent)
                    .add_modifier(Modifier::BOLD),
            ),
        ])),
        chunks[0],
    );

    // Thin divider
    let divider = "─".repeat(inner.width as usize);
    f.render_widget(
        Paragraph::new(Span::styled(divider, Style::default().fg(theme.divider))),
        chunks[1],
    );

    // Prompt body with cursor
    let mut text = buf.to_string();
    text.push('▏');
    f.render_widget(
        Paragraph::new(text)
            .style(Style::default().fg(Color::Gray))
            .wrap(Wrap { trim: false })
            .block(Block::default().padding(Padding::new(1, 1, 1, 0))),
        chunks[2],
    );

    // Footer
    f.render_widget(
        Paragraph::new(Line::from(Span::styled(
            " Enter refine · Esc cancel",
            Style::default().fg(theme.border),
        ))),
        chunks[3],
    );
}

fn draw_title_edit(f: &mut Frame, app: &App, buf: &str, cursor: usize) {
    let area = centered_rect(62, 30, f.area());
    f.render_widget(Clear, area);

    let theme = &app.theme;
    let border_type = if theme.rounded_tiles {
        BorderType::Rounded
    } else {
        BorderType::Plain
    };

    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(border_type)
        .border_style(Style::default().fg(theme.accent));
    let inner = block.inner(area);
    f.render_widget(block, area);

    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(1), // ✦ header
            Constraint::Length(1), // divider
            Constraint::Min(0),    // input
            Constraint::Length(1), // footer hint
        ])
        .split(inner);

    // Header
    f.render_widget(
        Paragraph::new(Line::from(vec![
            Span::styled(
                " ✦ ",
                Style::default().fg(Color::Rgb(127, 0, 255)).add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                "edit title",
                Style::default()
                    .fg(theme.accent)
                    .add_modifier(Modifier::BOLD),
            ),
        ])),
        chunks[0],
    );

    // Divider
    let divider = "─".repeat(inner.width as usize);
    f.render_widget(
        Paragraph::new(Span::styled(divider, Style::default().fg(theme.divider))),
        chunks[1],
    );

    // Input — render plain text and place the terminal block cursor.
    f.render_widget(
        Paragraph::new(Line::from(Span::styled(
            buf.to_string(),
            Style::default().fg(Color::Gray),
        )))
        .block(Block::default().padding(Padding::new(1, 1, 1, 0))),
        chunks[2],
    );
    let text_x = chunks[2].x + 1; // left padding = 1
    let text_y = chunks[2].y + 1; // top padding = 1
    let max_x = chunks[2].x + chunks[2].width.saturating_sub(2);
    // `cursor` is a char index; convert to display columns so a wide character
    // (CJK, emoji) before the cursor advances the terminal cursor by its actual
    // cell width, not by 1.
    let cursor_width: u16 = buf
        .chars()
        .take(cursor)
        .map(|c| c.width().unwrap_or(0) as u16)
        .sum();
    f.set_cursor_position(((text_x + cursor_width).min(max_x), text_y));

    // Footer
    f.render_widget(
        Paragraph::new(Line::from(Span::styled(
            " Enter save · Esc cancel",
            Style::default().fg(theme.border),
        ))),
        chunks[3],
    );
}

/// Left-aligned, roomier variant of `draw_box` for the "set up AI refinement"
/// guidance: its indented install/pull commands would be mangled by the centered
/// alignment `draw_box` uses. Border uses the accent color (not scary red) since
/// this is actionable guidance, not a failure.
fn draw_setup_needed(f: &mut Frame, app: &App, body: &str) {
    let area = centered_rect(70, 55, f.area());
    f.render_widget(Clear, area);
    let para = Paragraph::new(body)
        .block(
            Block::default()
                .borders(Borders::ALL)
                .title(" Set up AI refinement — press any key to dismiss ")
                .border_style(Style::default().fg(app.theme.accent))
                .padding(Padding::new(1, 1, 0, 0)),
        )
        .alignment(Alignment::Left)
        .wrap(Wrap { trim: false });
    f.render_widget(para, area);
}

/// Approximate how many terminal rows `body` occupies once wrapped to `width`
/// columns: explicit newlines plus width-based wrapping. Exact for the short,
/// non-wrapping dialog bodies we vertically center; a long body that overflows
/// the box just pins to the top (the top pad clamps to zero).
fn wrapped_line_count(body: &str, width: u16) -> u16 {
    let width = width.max(1) as usize;
    let mut rows: u16 = 0;
    for line in body.split('\n') {
        let disp: usize = line
            .chars()
            .map(|c| UnicodeWidthChar::width(c).unwrap_or(0))
            .sum();
        let n = if disp == 0 { 1 } else { (disp + width - 1) / width };
        rows = rows.saturating_add(n as u16);
    }
    rows.max(1)
}

fn draw_box(f: &mut Frame, title: &str, body: &str, color: Color) {
    let area = centered_rect(60, 30, f.area());
    f.render_widget(Clear, area);
    // Center the body vertically: pad the top by half the leftover height so the
    // text sits in the middle of the box, not pinned under the top border.
    let inner_h = area.height.saturating_sub(2);
    let content_h = wrapped_line_count(body, area.width.saturating_sub(2));
    let top_pad = inner_h.saturating_sub(content_h) / 2;
    let para = Paragraph::new(body)
        .block(
            Block::default()
                .borders(Borders::ALL)
                .title(title)
                .border_style(Style::default().fg(color))
                .padding(Padding::top(top_pad)),
        )
        .alignment(Alignment::Center)
        .wrap(Wrap { trim: false });
    f.render_widget(para, area);
}

fn draw_input(f: &mut Frame, title: &str, buf: &str, accent: Color) {
    let area = centered_rect(70, 20, f.area());
    f.render_widget(Clear, area);
    let mut text = buf.to_string();
    text.push('▏');
    let para = Paragraph::new(text)
        .block(
            Block::default()
                .borders(Borders::ALL)
                .title(title)
                .border_style(Style::default().fg(accent)),
        )
        .wrap(Wrap { trim: false });
    f.render_widget(para, area);
}

fn draw_symbol_picker(f: &mut Frame, app: &App, query: &str, sel: usize) {
    let area = centered_rect(54, 72, f.area());
    f.render_widget(Clear, area);

    let theme = &app.theme;
    let border_type = if theme.rounded_tiles {
        BorderType::Rounded
    } else {
        BorderType::Plain
    };

    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(border_type)
        .border_style(Style::default().fg(theme.accent));
    let inner = block.inner(area);
    f.render_widget(block, area);

    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(1), // header
            Constraint::Length(1), // divider
            Constraint::Length(1), // search input
            Constraint::Length(1), // divider
            Constraint::Min(0),    // symbol list
            Constraint::Length(1), // footer
        ])
        .split(inner);

    // Header
    f.render_widget(
        Paragraph::new(Line::from(vec![
            Span::styled(
                " ∑ ",
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                "symbol picker",
                Style::default()
                    .fg(theme.accent)
                    .add_modifier(Modifier::BOLD),
            ),
        ])),
        chunks[0],
    );

    let divider = "─".repeat(inner.width as usize);
    f.render_widget(
        Paragraph::new(Span::styled(divider.clone(), Style::default().fg(theme.divider))),
        chunks[1],
    );

    // Search input
    let input_display = format!(" > {}▏", query);
    f.render_widget(
        Paragraph::new(Line::from(Span::styled(
            input_display,
            Style::default().fg(Color::Gray),
        ))),
        chunks[2],
    );

    f.render_widget(
        Paragraph::new(Span::styled(divider, Style::default().fg(theme.divider))),
        chunks[3],
    );

    // Symbol list
    let filtered = filter_symbols(query);
    let list_height = chunks[4].height as usize;
    let scroll = (sel + 1).saturating_sub(list_height);

    let rows: Vec<Line> = filtered
        .iter()
        .enumerate()
        .skip(scroll)
        .take(list_height)
        .map(|(i, &(ch, name))| {
            let selected = i == sel;
            let marker = if selected { "▸ " } else { "  " };
            let style = if selected {
                Style::default()
                    .fg(theme.accent)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default()
            };
            let ch_style = if selected {
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(Color::Cyan)
            };
            Line::from(vec![
                Span::styled(marker.to_string(), style),
                Span::styled(format!("{ch}  "), ch_style),
                Span::styled(name.to_string(), style),
            ])
        })
        .collect();

    let empty_msg = if filtered.is_empty() {
        vec![Line::from(Span::styled(
            "  no matches",
            Style::default().fg(theme.border),
        ))]
    } else {
        vec![]
    };

    f.render_widget(
        Paragraph::new(if rows.is_empty() { empty_msg } else { rows }),
        chunks[4],
    );

    // Footer
    f.render_widget(
        Paragraph::new(Line::from(Span::styled(
            " Enter insert · Esc cancel · ↑↓ navigate",
            Style::default().fg(theme.border),
        ))),
        chunks[5],
    );
}

/// The `/` command palette (insertable blocks plus a few action commands),
/// opened with `/` at the start of a line or the configured palette key.
/// Visually a clone of [`draw_symbol_picker`] so it matches the rest of the app.
/// Cap on visible rows in the list before it scrolls — keeps the drawer from
/// growing past this even if more entries are added later.
const MAX_VISIBLE_BLOCKS: usize = 8;

fn draw_command_palette(f: &mut Frame, app: &App, query: &str, sel: usize, origin: PaletteOrigin) {
    // Filtered first so the drawer's height can hug its content: it shrinks
    // as the query narrows the list, down to a single row for "no matches".
    let filtered = filter_blocks(query);
    // On a very short terminal, `bottom_rect` caps the outer rect but this
    // function's own `Layout::Length` constraints still ask for the full
    // `content_height`, so the list silently degrades (squished rows) rather
    // than panicking — a pre-existing shape shared with `draw_help`, left as
    // a known limitation rather than a real bug.
    let list_rows = filtered.len().clamp(1, MAX_VISIBLE_BLOCKS) as u16;
    let content_height = list_rows + 4; // header + 2 dividers + input

    // Full-width drawer anchored to the bottom, just above the divider that
    // caps the editor body (itself one row above the footer bar). Only the
    // top edge gets its own border — the bottom and sides are already drawn
    // by the existing divider and the terminal's own edges, so this doesn't
    // redraw them.
    let area = crate::ui::bottom_rect(100, content_height + 1, f.area(), 2);
    f.render_widget(Clear, area);

    let theme = &app.theme;
    let block = Block::default()
        .borders(Borders::TOP)
        .border_style(Style::default().fg(theme.accent));
    let inner = block.inner(area);
    f.render_widget(block, area);

    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(1),         // header
            Constraint::Length(1),         // divider
            Constraint::Length(list_rows), // block list
            Constraint::Length(1),         // divider
            Constraint::Length(1),         // search input
        ])
        .split(inner);

    // Header — reuse the app's own brand mark rather than a new icon.
    f.render_widget(
        Paragraph::new(Line::from(vec![
            Span::styled(
                " ✦ ",
                Style::default()
                    .fg(Color::Rgb(127, 0, 255))
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                "Commands",
                Style::default()
                    .fg(theme.accent)
                    .add_modifier(Modifier::BOLD),
            ),
        ])),
        chunks[0],
    );

    let divider = "─".repeat(inner.width as usize);
    f.render_widget(
        Paragraph::new(Span::styled(divider.clone(), Style::default().fg(theme.divider))),
        chunks[1],
    );

    // Block list
    let list_height = list_rows as usize;
    let scroll = (sel + 1).saturating_sub(list_height);

    let rows: Vec<Line> = filtered
        .iter()
        .enumerate()
        .skip(scroll)
        .take(list_height)
        .map(|(i, b)| {
            let selected = i == sel;
            let marker = if selected { "▸ " } else { "  " };
            let style = if selected {
                Style::default()
                    .fg(theme.accent)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default()
            };
            // Gap = marker + label, in display columns (not bytes, so a
            // non-ASCII label can't overflow the row), plus 2 for the
            // trailing spaces the label span below appends after `b.label`.
            let keywords_width = (inner.width as usize)
                .saturating_sub(marker.width() + b.label.width() + 2);
            Line::from(vec![
                Span::styled(marker.to_string(), style),
                Span::styled(format!("{}  ", b.label), style),
                Span::styled(
                    truncate(b.keywords, keywords_width),
                    Style::default().fg(theme.border),
                ),
            ])
        })
        .collect();

    let empty_msg = if filtered.is_empty() {
        vec![Line::from(Span::styled(
            "  no matches",
            Style::default().fg(theme.border),
        ))]
    } else {
        vec![]
    };

    f.render_widget(
        Paragraph::new(if rows.is_empty() { empty_msg } else { rows }),
        chunks[2],
    );

    f.render_widget(
        Paragraph::new(Span::styled(divider, Style::default().fg(theme.divider))),
        chunks[3],
    );

    // Search input, at the bottom. When the palette was opened by typing "/",
    // show it so the user can see the character they typed is still
    // accounted for.
    let prefix = if origin == PaletteOrigin::Slash { "/" } else { "" };
    let input_display = format!(" > {prefix}{query}▏");
    f.render_widget(
        Paragraph::new(Line::from(Span::styled(
            input_display,
            Style::default().fg(Color::Gray),
        ))),
        chunks[4],
    );
}

fn draw_help(f: &mut Frame, app: &App) {
    let area = centered_rect(66, 84, f.area());
    f.render_widget(Clear, area);

    let theme = &app.theme;
    let border_type = if theme.rounded_tiles {
        BorderType::Rounded
    } else {
        BorderType::Plain
    };

    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(border_type)
        .border_style(Style::default().fg(theme.accent));
    let inner = block.inner(area);
    f.render_widget(block, area);

    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(1),
            Constraint::Length(1),
            Constraint::Min(0),
            Constraint::Length(1),
        ])
        .split(inner);

    // Header
    let version_str = format!("v{} ", env!("CARGO_PKG_VERSION"));
    let left_visual_len = 7u16; // " ✦ help"
    let padding = inner
        .width
        .saturating_sub(left_visual_len + version_str.len() as u16);
    f.render_widget(
        Paragraph::new(Line::from(vec![
            Span::styled(
                " ✦ ",
                Style::default().fg(Color::Rgb(127, 0, 255)).add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                "help",
                Style::default()
                    .fg(theme.accent)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::raw(" ".repeat(padding as usize)),
            Span::styled(version_str, Style::default().fg(theme.border)),
        ])),
        chunks[0],
    );

    // Divider
    let divider = "─".repeat(inner.width as usize);
    f.render_widget(
        Paragraph::new(Span::styled(divider, Style::default().fg(theme.divider))),
        chunks[1],
    );

    // Content
    let head = |s: &str| {
        Line::from(Span::styled(
            format!("  {s}"),
            Style::default()
                .fg(theme.accent)
                .add_modifier(Modifier::BOLD),
        ))
    };
    let bind = |k: &str, desc: &str| {
        Line::from(vec![
            Span::raw("    "),
            Span::styled(
                format!("{:<16}", k),
                Style::default()
                    .fg(Color::Gray)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(desc.to_string(), Style::default().fg(theme.border)),
        ])
    };

    let lines = Text::from(vec![
        Line::raw(""),
        head("Global"),
        bind("Ctrl+C / Ctrl+Q", "quit immediately, no prompt"),
        Line::raw(""),
        head("List view"),
        bind("n", "new note"),
        bind("Ctrl+F", "new folder"),
        bind("Enter / o", "open note or enter folder"),
        bind("m", "move note to a folder"),
        bind("/", "search"),
        bind("↑ ↓ ← →", "move selection"),
        bind("x", "delete note or folder"),
        bind("Ctrl+E", "export to .md"),
        bind("d", "toggle drawer"),
        bind("Ctrl+H", "help"),
        bind("q / Esc", "quit (Esc backs out of search/folder first)"),
        Line::raw(""),
        head("Editor"),
        bind("Ctrl+R", "refine with AI"),
        bind("Ctrl+P", "refine with custom prompt"),
        bind("Ctrl+M", "insert math symbol (∑ picker)"),
        bind("/", "commands (at start of a line)"),
        bind(&app.cfg.palette_key, "commands (anywhere)"),
        bind(&app.cfg.checkbox_key, "toggle to-do [ ] / [x]"),
        bind("Tab", "toggle original / refined"),
        bind("Ctrl+T", "edit title"),
        bind("Ctrl+S", "save"),
        bind("Ctrl+E", "export to .md"),
        bind(
            &app.cfg.dictation_key,
            "dictation (hold = push-to-talk, double-press = live)",
        ),
        bind("Ctrl+H", "help"),
        bind("Esc", "save & return to list"),
        Line::raw(""),
        head("Drawer"),
        bind("↑ ↓", "navigate"),
        bind("→ ←", "expand / collapse folder"),
        bind("Enter", "open note or toggle folder"),
        bind("Tab", "back to tiles"),
        bind("d / Esc", "close drawer"),
    ]);

    f.render_widget(Paragraph::new(lines), chunks[2]);

    // Footer
    f.render_widget(
        Paragraph::new(Line::from(Span::styled(
            " any key to close",
            Style::default().fg(theme.border),
        ))),
        chunks[3],
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use crate::storage::Store;
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;

    fn test_app() -> App {
        let dir = crate::testutil::TempDir::new("ant-modal");
        let store = Store::new(dir.to_path_buf()).unwrap();
        let mut app = App::new(Config::default(), store);
        app.test_temp_guard = Some(dir);
        app
    }

    #[test]
    fn title_edit_cursor_advances_by_display_width_for_wide_characters() {
        // "你" is 1 char / 2 columns, "a" is 1 char / 1 column. Moving the
        // cursor from char index 0 to char index 2 (past both) must advance the
        // terminal cursor by 3 display columns, not by 2 (the char count).
        let mut app = test_app();
        let mut terminal = Terminal::new(TestBackend::new(40, 10)).unwrap();

        app.modal = Modal::TitleEdit {
            buf: "你a".to_string(),
            cursor: 0,
        };
        terminal.draw(|f| draw(f, &app)).unwrap();
        let x0 = terminal.get_cursor_position().unwrap().x;

        app.modal = Modal::TitleEdit {
            buf: "你a".to_string(),
            cursor: 2,
        };
        terminal.draw(|f| draw(f, &app)).unwrap();
        let x2 = terminal.get_cursor_position().unwrap().x;

        assert_eq!(
            x2 - x0,
            3,
            "cursor must advance by 3 display columns (你=2, a=1), not by the char count 2"
        );
    }

    #[test]
    fn confirm_quit_body_is_vertically_centered() {
        let mut app = test_app();
        app.modal = Modal::ConfirmQuit;
        let mut terminal = Terminal::new(TestBackend::new(60, 40)).unwrap();
        terminal.draw(|f| draw(f, &app)).unwrap();

        let buf = terminal.backend().buffer().clone();
        let (w, h) = (buf.area.width, buf.area.height);
        let row = |y: u16| -> String {
            (0..w).map(|x| buf.cell((x, y)).unwrap().symbol()).collect()
        };

        // The box spans from its first non-blank row (top border, carrying the
        // title) to its last non-blank row (bottom border); interior padding rows
        // still contain the side borders, so they count as non-blank too.
        let top_y = (0..h).find(|&y| !row(y).trim().is_empty()).expect("box renders");
        let bottom_y = (0..h).rev().find(|&y| !row(y).trim().is_empty()).unwrap();

        let body_y = (0..h)
            .find(|&y| row(y).contains("Your notes are saved."))
            .expect("reassurance line renders");
        let action_y = (0..h)
            .find(|&y| row(y).contains("[y] quit"))
            .expect("action line renders");

        // Vertically centered => blank interior rows both above the body and below
        // the actions, not pinned under the top border.
        assert!(
            body_y > top_y + 1,
            "body should have padding above it (top border {top_y}, body {body_y})"
        );
        assert!(
            action_y < bottom_y - 1,
            "actions should have padding below them (actions {action_y}, bottom border {bottom_y})"
        );
    }

    #[test]
    fn the_command_palette_renders_its_blocks() {
        let mut app = test_app();
        app.modal = Modal::CommandPalette {
            query: String::new(),
            sel: 0,
            origin: PaletteOrigin::Slash,
        };
        let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
        terminal.draw(|f| draw(f, &app)).unwrap();

        let buf = terminal.backend().buffer().clone();
        let (w, h) = (buf.area.width, buf.area.height);
        let row = |y: u16| -> String {
            (0..w).map(|x| buf.cell((x, y)).unwrap().symbol()).collect()
        };
        let all: String = (0..h).map(row).collect::<Vec<_>>().join("\n");

        assert!(all.contains("Commands"));
        assert!(all.contains("Change title"));
        assert!(all.contains("To-do list"));
        assert!(all.contains(" > /"));
    }

    #[test]
    fn the_command_palette_shows_no_matches_for_an_unknown_query() {
        let mut app = test_app();
        app.modal = Modal::CommandPalette {
            query: "zzzznotablock".to_string(),
            sel: 0,
            origin: PaletteOrigin::Key,
        };
        let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
        terminal.draw(|f| draw(f, &app)).unwrap();

        let buf = terminal.backend().buffer().clone();
        let (w, h) = (buf.area.width, buf.area.height);
        let row = |y: u16| -> String {
            (0..w).map(|x| buf.cell((x, y)).unwrap().symbol()).collect()
        };
        let all: String = (0..h).map(row).collect::<Vec<_>>().join("\n");

        assert!(all.contains("no matches"));
    }
}
