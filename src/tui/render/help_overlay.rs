use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, Paragraph};

use crate::tui::app::{App, View};

/// A single entry in a help column
enum HelpEntry {
    Header(String),
    Binding(String, String),
    Blank,
}

/// Render the help overlay (toggled with ?)
pub fn render_help_overlay(frame: &mut Frame, app: &mut App, area: Rect) {
    let bg = app.theme.background;
    let text_color = app.theme.text;
    let bright = app.theme.text_bright;
    let highlight = app.theme.highlight;
    let dim = app.theme.dim;

    let key_style = Style::default()
        .fg(highlight)
        .bg(bg)
        .add_modifier(Modifier::BOLD);
    let desc_style = Style::default().fg(text_color).bg(bg);
    let header_style = Style::default()
        .fg(bright)
        .bg(bg)
        .add_modifier(Modifier::BOLD);
    let blank_style = Style::default().bg(bg);

    let mut lines: Vec<Line> = Vec::new();

    lines.push(Line::from(Span::styled(" Key Bindings", header_style)));
    lines.push(Line::from(""));

    // Build left and right column entries based on view
    let (left, right) = build_columns(&app.view);

    // Merge columns into lines
    let max_rows = left.len().max(right.len());
    let key_w = 12usize;
    let desc_w = 22usize;
    let col_w = key_w + desc_w; // total width per column
    let gap = 3usize;

    for row in 0..max_rows {
        let mut spans: Vec<Span> = Vec::new();

        // Left column
        if row < left.len() {
            render_entry(
                &left[row],
                &mut spans,
                key_w,
                col_w,
                key_style,
                desc_style,
                header_style,
                blank_style,
            );
        } else {
            spans.push(Span::styled(" ".repeat(col_w), blank_style));
        }

        // Gap
        spans.push(Span::styled(" ".repeat(gap), blank_style));

        // Right column
        if row < right.len() {
            render_entry(
                &right[row],
                &mut spans,
                key_w,
                col_w,
                key_style,
                desc_style,
                header_style,
                blank_style,
            );
        }

        lines.push(Line::from(spans));
    }

    // Fixed width from content: 2 columns + gap + borders
    let popup_w = ((col_w * 2 + gap) as u16 + 2).min(area.width.saturating_sub(2));
    let inner_w = (popup_w.saturating_sub(2)) as usize;

    // Footer: blank spacer + version/URL row. Pinned below the body, so it
    // stays on screen no matter how far the bindings have scrolled.
    let version_left = format!("[>] frame v{}", env!("CARGO_PKG_VERSION"));
    let url_right = "github.com/joshsegall/frame";
    let usable_w = inner_w.saturating_sub(2); // 1 space padding on each side
    let padding = usable_w.saturating_sub(version_left.len() + url_right.len());
    let footer_text = format!(
        " {}{}{}{}",
        version_left,
        " ".repeat(padding),
        url_right,
        " ",
    );
    let spacer = Line::from(Span::styled(" ".repeat(inner_w), blank_style));
    let footer_row = Line::from(Span::styled(footer_text, desc_style));

    // Dynamic height from content + footer + borders
    let popup_h = ((lines.len() + FOOTER_H as usize) as u16 + 2).min(area.height.saturating_sub(2));
    let (body_h, footer_h) = split_inner(popup_h.saturating_sub(2), FOOTER_H);
    let max_scroll = lines.len().saturating_sub(body_h as usize);
    app.help_scroll = app.help_scroll.min(max_scroll);

    let overlay_area = centered_rect_fixed(popup_w, popup_h, area);

    frame.render_widget(Clear, overlay_area);

    // Build border with scroll indicators
    let can_scroll_up = app.help_scroll > 0;
    let can_scroll_down = app.help_scroll < max_scroll;
    let border_style = Style::default().fg(dim).bg(bg);

    let mut block = Block::default()
        .borders(Borders::ALL)
        .border_style(border_style)
        .style(Style::default().bg(bg));

    if can_scroll_up && can_scroll_down {
        block = block
            .title_top(Span::styled(" \u{25B2} ", Style::default().fg(dim).bg(bg)))
            .title_bottom(Span::styled(" \u{25BC} ", Style::default().fg(dim).bg(bg)));
    } else if can_scroll_up {
        block = block.title_top(Span::styled(" \u{25B2} ", Style::default().fg(dim).bg(bg)));
    } else if can_scroll_down {
        block = block.title_bottom(Span::styled(" \u{25BC} ", Style::default().fg(dim).bg(bg)));
    }

    let inner = block.inner(overlay_area);
    frame.render_widget(block, overlay_area);

    // Body scrolls; footer does not.
    let body_area = Rect::new(inner.x, inner.y, inner.width, body_h);
    frame.render_widget(
        Paragraph::new(lines)
            .scroll((app.help_scroll as u16, 0))
            .style(Style::default().bg(bg)),
        body_area,
    );

    if footer_h > 0 {
        // Squeezed to one row, the spacer is what goes — the text is the point.
        let footer_lines = if footer_h >= FOOTER_H {
            vec![spacer, footer_row]
        } else {
            vec![footer_row]
        };
        let footer_area = Rect::new(inner.x, inner.y + body_h, inner.width, footer_h);
        frame.render_widget(
            Paragraph::new(footer_lines).style(Style::default().bg(bg)),
            footer_area,
        );
    }
}

/// Rows the pinned footer wants: blank spacer + version/URL row.
const FOOTER_H: u16 = 2;

/// Split a block's inner height into (body, footer) rows.
///
/// The footer is pinned, so it keeps its rows until the body is down to a
/// single line; below that there is nothing left worth pinning it against.
fn split_inner(inner_h: u16, footer_h: u16) -> (u16, u16) {
    if inner_h > footer_h {
        (inner_h - footer_h, footer_h)
    } else if inner_h >= 2 {
        (inner_h - 1, 1)
    } else {
        (inner_h, 0)
    }
}

#[allow(clippy::too_many_arguments)]
fn render_entry(
    entry: &HelpEntry,
    spans: &mut Vec<Span<'_>>,
    key_w: usize,
    col_w: usize,
    key_style: Style,
    desc_style: Style,
    header_style: Style,
    blank_style: Style,
) {
    match entry {
        HelpEntry::Header(text) => {
            let padded = format!(" {:<width$}", text, width = col_w - 1);
            spans.push(Span::styled(padded, header_style));
        }
        HelpEntry::Binding(key, desc) => {
            let padded_key = format!(" {:<width$}", key, width = key_w - 1);
            let padded_desc = format!("{:<width$}", desc, width = col_w - key_w);
            spans.push(Span::styled(padded_key, key_style));
            spans.push(Span::styled(padded_desc, desc_style));
        }
        HelpEntry::Blank => {
            spans.push(Span::styled(" ".repeat(col_w), blank_style));
        }
    }
}

fn build_columns(view: &View) -> (Vec<HelpEntry>, Vec<HelpEntry>) {
    match view {
        View::Track(_) => build_track_columns(),
        View::Detail { .. } => build_detail_columns(),
        View::Tracks => build_tracks_columns(),
        View::Inbox => build_inbox_columns(),
        View::Recent => build_recent_columns(),
        View::Board => build_board_columns(),
        View::Search => build_search_columns(),
        View::ArchivedDetail => build_archived_detail_columns(),
    }
}

fn build_archived_detail_columns() -> (Vec<HelpEntry>, Vec<HelpEntry>) {
    let mut left = vec![
        HelpEntry::Header("Archived task (read-only)".into()),
        HelpEntry::Binding("\u{25B2}\u{25BC}/jk".into(), "Move region".into()),
        HelpEntry::Binding("g/G".into(), "Top / bottom".into()),
        HelpEntry::Binding("Esc".into(), "Back".into()),
        HelpEntry::Binding("J".into(), "Jump to task".into()),
        HelpEntry::Binding("S".into(), "Project search".into()),
        HelpEntry::Blank,
    ];
    left.extend(views_entries(true));
    (left, Vec::new())
}

/// Standard "Views" section entries, identical across overlays.
/// `include_tab` is false for Detail view (Tab/S-Tab repurposed for region nav).
fn views_entries(include_tab: bool) -> Vec<HelpEntry> {
    let mut entries = vec![
        HelpEntry::Header("Views".into()),
        HelpEntry::Binding("1-9".into(), "Track N".into()),
    ];
    if include_tab {
        entries.push(HelpEntry::Binding(
            "Tab/S-Tab".into(),
            "Prev / next view".into(),
        ));
    }
    entries.push(HelpEntry::Binding("0/`".into(), "Tracks overview".into()));
    entries.push(HelpEntry::Binding("i".into(), "Inbox".into()));
    entries.push(HelpEntry::Binding("r".into(), "Recent".into()));
    entries.push(HelpEntry::Binding("K".into(), "Board".into()));
    entries.push(HelpEntry::Binding("S".into(), "Project search".into()));
    entries
}

/// Standard "Other" section entries, identical core across overlays.
/// Per-view extras (D, C, .) are inserted between J and T.
fn other_entries(include_deps: bool, include_cc: bool, include_repeat: bool) -> Vec<HelpEntry> {
    let mut entries = vec![
        HelpEntry::Header("Other".into()),
        HelpEntry::Binding("/".into(), "Search".into()),
        HelpEntry::Binding(">".into(), "Command palette".into()),
        HelpEntry::Binding("J".into(), "Jump to task".into()),
    ];
    if include_deps {
        entries.push(HelpEntry::Binding("D".into(), "Show deps".into()));
    }
    if include_cc {
        entries.push(HelpEntry::Binding("C".into(), "Set cc-focus".into()));
    }
    if include_repeat {
        entries.push(HelpEntry::Binding(".".into(), "Repeat last action".into()));
    }
    entries.push(HelpEntry::Binding("T".into(), "Tag colors".into()));
    entries.push(HelpEntry::Binding("P".into(), "Projects".into()));
    entries.push(HelpEntry::Binding("z/u".into(), "Undo".into()));
    entries.push(HelpEntry::Binding("Z".into(), "Redo".into()));
    entries.push(HelpEntry::Binding("?".into(), "Help".into()));
    entries.push(HelpEntry::Binding("QQ".into(), "Quit".into()));
    entries
}

fn build_track_columns() -> (Vec<HelpEntry>, Vec<HelpEntry>) {
    let mut left = vec![
        HelpEntry::Header("Navigation".into()),
        HelpEntry::Binding("\u{25B2}\u{25BC}/jk".into(), "Move up/down".into()),
        HelpEntry::Binding("\u{25C0}/h".into(), "Collapse / parent".into()),
        HelpEntry::Binding("\u{25B6}/l".into(), "Expand / child".into()),
        HelpEntry::Binding("g/G".into(), "Top / bottom".into()),
        HelpEntry::Binding("Enter".into(), "Open detail".into()),
        HelpEntry::Binding("Esc".into(), "Back / close".into()),
        HelpEntry::Blank,
        HelpEntry::Header("Task State".into()),
        HelpEntry::Binding("Space".into(), "Cycle state".into()),
        HelpEntry::Binding("o".into(), "Set todo".into()),
        HelpEntry::Binding("x".into(), "Mark done".into()),
        HelpEntry::Binding("b".into(), "Set blocked".into()),
        HelpEntry::Binding("~".into(), "Set parked".into()),
        HelpEntry::Binding("c".into(), "Toggle cc tag".into()),
        HelpEntry::Blank,
        HelpEntry::Header("Filter (f+key)".into()),
        HelpEntry::Binding("fa".into(), "Active only".into()),
        HelpEntry::Binding("fo".into(), "Todo only".into()),
        HelpEntry::Binding("fb".into(), "Blocked only".into()),
        HelpEntry::Binding("fp".into(), "Parked only".into()),
        HelpEntry::Binding("fr".into(), "Ready (deps met)".into()),
        HelpEntry::Binding("ft".into(), "Filter by tag".into()),
        HelpEntry::Binding("f Space".into(), "Clear state filter".into()),
        HelpEntry::Binding("ff".into(), "Clear all filters".into()),
        HelpEntry::Blank,
    ];
    left.extend(views_entries(true));

    let mut right = vec![
        HelpEntry::Header("Edit".into()),
        HelpEntry::Binding("e".into(), "Edit title".into()),
        HelpEntry::Binding("t".into(), "Edit tags".into()),
        HelpEntry::Binding("E".into(), "Edit in $EDITOR".into()),
        HelpEntry::Binding("a".into(), "Add task (bottom)".into()),
        HelpEntry::Binding("=".into(), "Append to group".into()),
        HelpEntry::Binding("-".into(), "Insert after cursor".into()),
        HelpEntry::Binding("p".into(), "Push to top".into()),
        HelpEntry::Binding("A".into(), "Add subtask".into()),
        HelpEntry::Binding("m".into(), "Move mode".into()),
        HelpEntry::Binding("M".into(), "Move to track".into()),
        HelpEntry::Blank,
        HelpEntry::Header("Select (v)".into()),
        HelpEntry::Binding("v".into(), "Toggle select".into()),
        HelpEntry::Binding("V".into(), "Range select".into()),
        HelpEntry::Binding("Ctrl+A".into(), "Select all".into()),
        HelpEntry::Binding("N".into(), "Select none".into()),
        HelpEntry::Binding("x/b/o/~".into(), "Bulk state".into()),
        HelpEntry::Binding("t/d/m/M".into(), "Bulk tag/dep/move".into()),
        HelpEntry::Blank,
    ];
    right.extend(other_entries(true, true, true));

    (left, right)
}

fn build_detail_columns() -> (Vec<HelpEntry>, Vec<HelpEntry>) {
    let mut left = vec![
        HelpEntry::Header("Navigation".into()),
        HelpEntry::Binding("\u{25B2}\u{25BC}/jk".into(), "Move between regions".into()),
        HelpEntry::Binding("Tab/S-Tab".into(), "Next / prev region".into()),
        HelpEntry::Binding("g/G".into(), "Top / bottom".into()),
        HelpEntry::Binding("Esc".into(), "Back / close".into()),
        HelpEntry::Blank,
        HelpEntry::Header("Task State".into()),
        HelpEntry::Binding("Space".into(), "Cycle state".into()),
        HelpEntry::Binding("x".into(), "Mark done".into()),
        HelpEntry::Binding("o".into(), "Set todo".into()),
        HelpEntry::Binding("b".into(), "Set blocked".into()),
        HelpEntry::Binding("~".into(), "Set parked".into()),
        HelpEntry::Binding("c".into(), "Toggle cc tag".into()),
        HelpEntry::Binding("M".into(), "Move to track".into()),
    ];
    left.push(HelpEntry::Blank);
    left.extend(views_entries(false));

    let mut right = vec![
        HelpEntry::Header("Edit".into()),
        HelpEntry::Binding("e/Enter".into(), "Edit region / open sub".into()),
        HelpEntry::Binding("t".into(), "Edit tags".into()),
        HelpEntry::Binding("@".into(), "Edit refs".into()),
        HelpEntry::Binding("d".into(), "Edit deps".into()),
        HelpEntry::Binding("E".into(), "Edit in $EDITOR".into()),
        HelpEntry::Binding("n/N".into(), "Edit note".into()),
        HelpEntry::Binding("w/Alt+w".into(), "Toggle note wrap".into()),
        HelpEntry::Binding("y".into(), "Copy task md".into()),
        HelpEntry::Blank,
    ];
    right.extend(other_entries(true, false, true));

    (left, right)
}

fn build_tracks_columns() -> (Vec<HelpEntry>, Vec<HelpEntry>) {
    let left = vec![
        HelpEntry::Header("Navigation".into()),
        HelpEntry::Binding("\u{25B2}\u{25BC}/jk".into(), "Move cursor".into()),
        HelpEntry::Binding("g/G".into(), "Top / bottom".into()),
        HelpEntry::Binding("Enter".into(), "Open track".into()),
        HelpEntry::Binding("Esc".into(), "Back / close".into()),
        HelpEntry::Blank,
        HelpEntry::Header("Track Actions".into()),
        HelpEntry::Binding("a/=".into(), "Add track (bottom)".into()),
        HelpEntry::Binding("-".into(), "Insert after cursor".into()),
        HelpEntry::Binding("p".into(), "Push to top".into()),
        HelpEntry::Binding("e".into(), "Edit track name".into()),
        HelpEntry::Binding("s".into(), "Shelve / activate".into()),
        HelpEntry::Binding("m".into(), "Move mode".into()),
        HelpEntry::Binding("C".into(), "Set cc-focus".into()),
        HelpEntry::Blank,
        HelpEntry::Binding(">".into(), "More actions...".into()),
    ];

    let mut right = views_entries(true);
    right.push(HelpEntry::Blank);
    right.extend(other_entries(false, false, false));

    (left, right)
}

fn build_inbox_columns() -> (Vec<HelpEntry>, Vec<HelpEntry>) {
    let mut left = vec![
        HelpEntry::Header("Navigation".into()),
        HelpEntry::Binding("\u{25B2}\u{25BC}/jk".into(), "Move cursor".into()),
        HelpEntry::Binding("g/G".into(), "Top / bottom".into()),
        HelpEntry::Binding("Esc".into(), "Back / close".into()),
        HelpEntry::Blank,
        HelpEntry::Header("Triage".into()),
        HelpEntry::Binding("Enter".into(), "Triage to track".into()),
        HelpEntry::Blank,
    ];
    left.extend(views_entries(true));

    let mut right = vec![
        HelpEntry::Header("Edit".into()),
        HelpEntry::Binding("a/=".into(), "Add item (bottom)".into()),
        HelpEntry::Binding("-".into(), "Insert after cursor".into()),
        HelpEntry::Binding("p".into(), "Push to top".into()),
        HelpEntry::Binding("e".into(), "Edit title".into()),
        HelpEntry::Binding("t".into(), "Edit tags".into()),
        HelpEntry::Binding("n/N".into(), "Edit note".into()),
        HelpEntry::Binding("w/Alt+w".into(), "Toggle note wrap".into()),
        HelpEntry::Binding("x".into(), "Delete item".into()),
        HelpEntry::Binding("m".into(), "Move mode".into()),
        HelpEntry::Blank,
    ];
    right.extend(other_entries(false, false, false));

    (left, right)
}

fn build_recent_columns() -> (Vec<HelpEntry>, Vec<HelpEntry>) {
    let mut left = vec![
        HelpEntry::Header("Navigation".into()),
        HelpEntry::Binding("\u{25B2}\u{25BC}/jk".into(), "Move cursor".into()),
        HelpEntry::Binding("\u{25B6}/l".into(), "Expand subtasks".into()),
        HelpEntry::Binding("\u{25C0}/h".into(), "Collapse subtasks".into()),
        HelpEntry::Binding("Enter".into(), "Open detail".into()),
        HelpEntry::Binding("g/G".into(), "Top / bottom".into()),
        HelpEntry::Binding("Esc".into(), "Back / close".into()),
        HelpEntry::Blank,
    ];
    left.extend(views_entries(true));

    let mut right = vec![
        HelpEntry::Header("Actions".into()),
        HelpEntry::Binding("Space".into(), "Reopen as todo".into()),
        HelpEntry::Blank,
    ];
    right.extend(other_entries(false, false, false));

    (left, right)
}

fn build_search_columns() -> (Vec<HelpEntry>, Vec<HelpEntry>) {
    let mut left = vec![
        HelpEntry::Header("Navigation".into()),
        HelpEntry::Binding("\u{25B2}\u{25BC}/jk".into(), "Move cursor".into()),
        HelpEntry::Binding("Alt+\u{25B2}\u{25BC}".into(), "Jump section".into()),
        HelpEntry::Binding("g/G".into(), "Top / bottom".into()),
        HelpEntry::Binding("Enter".into(), "Jump to task".into()),
        HelpEntry::Binding("Esc".into(), "Close search".into()),
        HelpEntry::Binding("S".into(), "New search".into()),
        HelpEntry::Blank,
    ];
    left.extend(views_entries(true));

    let right = vec![
        HelpEntry::Header("Search".into()),
        HelpEntry::Binding("n/N".into(), "Next / prev result".into()),
    ];

    (left, right)
}

fn build_board_columns() -> (Vec<HelpEntry>, Vec<HelpEntry>) {
    let mut left = vec![
        HelpEntry::Header("Navigation".into()),
        HelpEntry::Binding("h/l".into(), "Prev / next column".into()),
        HelpEntry::Binding("\u{25B2}\u{25BC}/jk".into(), "Move up/down".into()),
        HelpEntry::Binding("g/G".into(), "Top / bottom".into()),
        HelpEntry::Binding("Enter".into(), "Open detail".into()),
        HelpEntry::Binding("Esc".into(), "Back / close".into()),
        HelpEntry::Blank,
        HelpEntry::Header("Task State".into()),
        HelpEntry::Binding("Space".into(), "Cycle state".into()),
        HelpEntry::Binding("o".into(), "Set todo".into()),
        HelpEntry::Binding("x".into(), "Mark done".into()),
        HelpEntry::Binding("b".into(), "Set blocked".into()),
        HelpEntry::Binding("~".into(), "Set parked".into()),
        HelpEntry::Blank,
    ];
    left.extend(views_entries(true));

    let mut right = vec![
        HelpEntry::Header("Board".into()),
        HelpEntry::Binding("c".into(), "Toggle CC/All mode".into()),
        HelpEntry::Binding("e".into(), "Edit title".into()),
        HelpEntry::Binding("t".into(), "Edit tags".into()),
        HelpEntry::Binding("E".into(), "Edit in $EDITOR".into()),
        HelpEntry::Binding("M".into(), "Cross-track move".into()),
        HelpEntry::Binding("D".into(), "Show deps".into()),
        HelpEntry::Binding("ft".into(), "Filter by tag".into()),
        HelpEntry::Binding("ff".into(), "Clear filter".into()),
        HelpEntry::Blank,
    ];
    right.extend(other_entries(false, false, true));

    (left, right)
}

fn centered_rect_fixed(width: u16, height: u16, area: Rect) -> Rect {
    let x = area.x + area.width.saturating_sub(width) / 2;
    let y = area.y + area.height.saturating_sub(height) / 2;
    Rect::new(x, y, width, height)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::render::test_helpers::*;
    use insta::assert_snapshot;

    #[test]
    fn help_track_view() {
        let mut app = app_with_track(SIMPLE_TRACK_MD);
        app.show_help = true;
        let output = render_to_string(TERM_W, TERM_H, |frame, area| {
            render_help_overlay(frame, &mut app, area);
        });
        assert_snapshot!(output);
    }

    #[test]
    fn help_detail_view() {
        let mut app = app_in_detail_view(SIMPLE_TRACK_MD, "T-1");
        app.show_help = true;
        let output = render_to_string(TERM_W, TERM_H, |frame, area| {
            render_help_overlay(frame, &mut app, area);
        });
        assert_snapshot!(output);
    }

    #[test]
    fn help_inbox_view() {
        let mut app = app_with_inbox(INBOX_MD);
        app.view = View::Inbox;
        app.show_help = true;
        let output = render_to_string(TERM_W, TERM_H, |frame, area| {
            render_help_overlay(frame, &mut app, area);
        });
        assert_snapshot!(output);
    }

    fn help_at(h: u16, scroll: usize) -> (String, usize) {
        let mut app = app_with_track(SIMPLE_TRACK_MD);
        app.show_help = true;
        app.help_scroll = scroll;
        let output = render_to_string(TERM_W, h, |frame, area| {
            render_help_overlay(frame, &mut app, area);
        });
        (output, app.help_scroll)
    }

    /// The invariant the pinned footer exists for. Unlike a snapshot, this
    /// does not decay when someone edits a binding list.
    #[test]
    fn footer_stays_visible_at_every_height_and_scroll() {
        let version = format!("frame v{}", env!("CARGO_PKG_VERSION"));
        for h in [24u16, 16, 12, 8] {
            for scroll in [0usize, 5, usize::MAX] {
                let (output, _) = help_at(h, scroll);
                let rows: Vec<&str> = output.lines().collect();
                // Last row is the bottom border; the footer sits just above it.
                let footer = rows[rows.len() - 2];
                assert!(
                    footer.contains(&version) && footer.contains("github.com/joshsegall/frame"),
                    "h={h} scroll={scroll}: footer row was {footer:?}"
                );
            }
        }
    }

    #[test]
    fn tall_terminal_leaves_nothing_to_scroll() {
        let (output, help_scroll) = help_at(60, usize::MAX);
        assert_eq!(help_scroll, 0, "G should be a no-op when everything fits");
        let rows: Vec<&str> = output.lines().filter(|l| !l.is_empty()).collect();
        assert!(!rows[0].contains('\u{25B2}'), "top: {:?}", rows[0]);
        let last = rows[rows.len() - 1];
        assert!(!last.contains('\u{25BC}'), "bottom: {last:?}");
    }

    #[test]
    fn degenerate_heights_do_not_panic() {
        for h in 0u16..=6 {
            let _ = help_at(h, usize::MAX);
        }
    }

    #[test]
    fn split_inner_keeps_the_footer_until_the_body_is_gone() {
        for inner_h in 0u16..=40 {
            let (body_h, footer_h) = split_inner(inner_h, FOOTER_H);
            assert_eq!(body_h + footer_h, inner_h, "inner_h={inner_h}");
            if inner_h >= 3 {
                assert_eq!(footer_h, FOOTER_H, "inner_h={inner_h}");
                assert!(body_h > 0, "inner_h={inner_h}");
            } else if inner_h == 2 {
                assert_eq!((body_h, footer_h), (1, 1));
            } else {
                assert_eq!(footer_h, 0, "inner_h={inner_h}");
            }
        }
    }

    #[test]
    fn help_footer_pinned_when_scrolled() {
        let (output, _) = help_at(TERM_H, 5);
        assert_snapshot!(output);
    }

    #[test]
    fn help_footer_pinned_at_bottom() {
        let (output, _) = help_at(TERM_H, usize::MAX);
        assert_snapshot!(output);
    }

    #[test]
    fn help_fits_without_scroll() {
        let (output, _) = help_at(60, 0);
        assert_snapshot!(output);
    }

    #[test]
    fn help_short_terminal() {
        let (output, _) = help_at(8, 0);
        assert_snapshot!(output);
    }
}
