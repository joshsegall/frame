use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, Paragraph, Wrap};

use crate::tui::app::App;

/// The dialog shown when the notes layout changed underneath the session.
///
/// It has one action. Saving has already stopped, and what the session had
/// not written is in the recovery log; the dialog says which, and where.
pub fn render_layout_change(frame: &mut Frame, app: &App, area: Rect) {
    let Some(lc) = &app.layout_change else {
        return;
    };

    let bg = app.theme.background;
    let header_style = Style::default()
        .fg(app.theme.highlight)
        .bg(bg)
        .add_modifier(Modifier::BOLD);
    let text_style = Style::default().fg(app.theme.text).bg(bg);
    let bright_style = Style::default()
        .fg(app.theme.text_bright)
        .bg(bg)
        .add_modifier(Modifier::BOLD);
    let warn_style = Style::default()
        .fg(app.theme.state_color(crate::model::TaskState::Blocked))
        .bg(bg);
    let dim_style = Style::default().fg(app.theme.dim).bg(bg);

    let mut lines: Vec<Line> = vec![
        Line::from(Span::styled(" Notes layout changed", header_style)),
        Line::from(""),
        Line::from(vec![
            Span::styled("  ", text_style),
            Span::styled(lc.from.clone(), bright_style),
            Span::styled(" \u{2192} ", text_style),
            Span::styled(lc.to.clone(), bright_style),
        ]),
        Line::from(""),
        Line::from(Span::styled(
            "  Another process changed where this project keeps notes. Frame must reload \
             the project, and has saved nothing since.",
            text_style,
        )),
    ];
    if !lc.logged.is_empty() {
        lines.push(Line::from(""));
        lines.push(Line::from(Span::styled(
            format!(
                "  Not yet saved, now in the recovery log (`fr recovery`): {}",
                lc.logged.join(", ")
            ),
            warn_style,
        )));
    }
    if let Some(cmd) = &lc.pending {
        lines.push(Line::from(""));
        lines.push(Line::from(Span::styled(
            format!(
                "  `{cmd}` was interrupted. Run any fr write command (or `fr check`) in a \
                 shell to finish it, then reload."
            ),
            warn_style,
        )));
    }
    lines.push(Line::from(""));
    let mut hints = vec![Span::styled("  ", text_style)];
    if lc.pending.is_none() {
        hints.push(Span::styled("Enter", dim_style));
        hints.push(Span::styled(" reload  ", text_style));
    } else {
        hints.push(Span::styled("Enter", dim_style));
        hints.push(Span::styled(" check again  ", text_style));
    }
    hints.push(Span::styled("Ctrl+Q", dim_style));
    hints.push(Span::styled(" quit", text_style));
    lines.push(Line::from(hints));

    let popup_w: u16 = 64.min(area.width.saturating_sub(2));
    let inner_w = popup_w.saturating_sub(2).max(1) as usize;
    // Wrapped height, so a long list of logged files is not cut off.
    let rows: usize = lines
        .iter()
        .map(|l| (l.width().max(1)).div_ceil(inner_w))
        .sum();
    let popup_h = ((rows as u16) + 2).min(area.height.saturating_sub(2));
    let x = area.x + area.width.saturating_sub(popup_w) / 2;
    let y = area.y + area.height.saturating_sub(popup_h) / 2;
    let rect = Rect::new(x, y, popup_w, popup_h);
    frame.render_widget(Clear, rect);
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(warn_style)
        .style(Style::default().bg(bg));
    frame.render_widget(
        Paragraph::new(lines)
            .block(block)
            .wrap(Wrap { trim: false })
            .style(Style::default().bg(bg)),
        rect,
    );
}
