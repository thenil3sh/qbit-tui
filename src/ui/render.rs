use qbit::engine::{PeerSnapshot, TorrentSnapshot, TorrentStatus};
use ratatui::{
    buffer::Buffer,
    layout::{Alignment, Constraint, Direction, Layout, Rect},
    style::{Color, Modifier, Style, Stylize},
    text::{Line, Span},
    widgets::{
        Block, Borders, Cell, Clear, Paragraph, Row, StatefulWidget, Table,
        Tabs, Widget, Wrap,
    },
};
use tracing::Level;

use crate::ui::{
    app::{AddTorrentModal, App, DetailTab},
    format::{
        centered_rect, format_bytes, format_eta, format_rate, render_piece_map,
    },
};

impl App {
    fn render_header(&self, area: Rect, buf: &mut Buffer) {
        let mut spans = vec![
            Span::styled(
                " qbit ",
                Style::new().fg(Color::Black).bg(Color::Cyan).bold(),
            ),
            Span::raw(format!(
                "  port: {}  |  torrents: {}  |  ↓ {}  ↑ {}",
                self.snapshot.listen_port,
                self.snapshot.torrents.len(),
                format_rate(self.snapshot.total_down_bps),
                format_rate(self.snapshot.total_up_bps),
            )),
        ];
        if let Some(online) = self.daemon_online {
            spans.push(Span::raw("  |  "));
            if online {
                spans.push(Span::styled(
                    "[daemon: online]",
                    Style::new().fg(Color::Green).bold(),
                ));
            } else {
                spans.push(Span::styled(
                    "[daemon: offline]",
                    Style::new().fg(Color::Red).bold(),
                ));
            }
        }
        let header = Line::from(spans);
        Paragraph::new(header)
            .block(Block::default().borders(Borders::BOTTOM))
            .render(area, buf);
    }

    fn render_torrents(&mut self, area: Rect, buf: &mut Buffer) {
        let block = Block::bordered()
            .title(" Torrents ")
            .border_style(Style::new().fg(Color::Cyan));
        let inner = block.inner(area);
        block.render(area, buf);

        if self.snapshot.torrents.is_empty() {
            Paragraph::new("No torrents loaded. Press <a> to add a .torrent file or pass one via CLI.")
                .style(Style::new().fg(Color::DarkGray))
                .alignment(Alignment::Center)
                .render(inner, buf);
            return;
        }

        let header = Row::new([
            "Name", "Status", "Progress", "Size", "Down", "Up", "ETA", "Peers",
        ])
        .style(Style::new().bold().fg(Color::Yellow));

        let rows = self.snapshot.torrents.iter().map(torrent_row);

        let table = Table::new(
            rows,
            [
                Constraint::Fill(3),
                Constraint::Length(12),
                Constraint::Length(9),
                Constraint::Length(11),
                Constraint::Length(12),
                Constraint::Length(12),
                Constraint::Length(9),
                Constraint::Length(6),
            ],
        )
        .header(header)
        .row_highlight_style(
            Style::new()
                .bg(Color::DarkGray)
                .add_modifier(Modifier::BOLD),
        );

        StatefulWidget::render(table, inner, buf, &mut self.table_state);
    }

    fn render_details(&self, area: Rect, buf: &mut Buffer) {
        let [tabs_area, content_area] = Layout::default()
            .direction(Direction::Vertical)
            .constraints([Constraint::Length(2), Constraint::Fill(1)])
            .areas(area);

        let tabs =
            Tabs::new(vec!["[1] Overview & Pieces", "[2] Peers", "[3] Logs"])
                .select(self.active_tab.index())
                .highlight_style(Style::new().fg(Color::Cyan).bold())
                .divider(" | ");
        tabs.render(tabs_area, buf);

        match self.active_tab {
            DetailTab::Overview => self.render_overview_tab(content_area, buf),
            DetailTab::Peers => self.render_peers_tab(content_area, buf),
            DetailTab::Logs => self.render_logs_tab(content_area, buf),
        }
    }

    fn render_overview_tab(&self, area: Rect, buf: &mut Buffer) {
        let block = Block::bordered().title(" Overview & Piece Map ");
        let inner = block.inner(area);
        block.render(area, buf);

        let Some(t) = self.selected_torrent_snapshot() else {
            Paragraph::new("Select a torrent to inspect piece map and files.")
                .style(Style::new().fg(Color::DarkGray))
                .render(inner, buf);
            return;
        };

        let mut lines: Vec<Line<'_>> = Vec::new();
        lines.push(Line::from(vec![
            "InfoHash: ".bold(),
            t.info_hash.to_string().into(),
            "   Pieces: ".bold(),
            format!("{}/{}", t.completed_pieces, t.num_pieces).into(),
            "   Rx: ".bold(),
            format_bytes(t.downloaded_bytes).into(),
            "   Tx: ".bold(),
            format_bytes(t.uploaded_bytes).into(),
        ]));

        // Piece map scaled cleanly to terminal width
        let map_width = usize::from(inner.width.saturating_sub(2)).max(16);
        let spans = render_piece_map(&t.piece_states, map_width);
        lines.push(Line::from(vec![
            "Map: ".bold(),
            Span::styled("█", Style::new().fg(Color::Green)),
            " done ".into(),
            Span::styled("▓", Style::new().fg(Color::Yellow)),
            " active ".into(),
            Span::styled("░", Style::new().fg(Color::DarkGray)),
            " missing".into(),
        ]));
        lines.push(Line::from(spans));
        lines.push(Line::from("Files:".bold()));

        for f in t.files.iter().skip(self.detail_scroll) {
            lines.push(Line::from(format!(
                "  • {} ({})",
                f.path.display(),
                format_bytes(f.length)
            )));
        }

        Paragraph::new(lines)
            .wrap(Wrap { trim: false })
            .render(inner, buf);
    }

    fn render_peers_tab(&self, area: Rect, buf: &mut Buffer) {
        let block = Block::bordered().title(" Connected Peers ");
        let inner = block.inner(area);
        block.render(area, buf);

        let Some(t) = self.selected_torrent_snapshot() else {
            Paragraph::new("No torrent selected.")
                .style(Style::new().fg(Color::DarkGray))
                .render(inner, buf);
            return;
        };

        if t.peers.is_empty() {
            Paragraph::new("No active peers connected.")
                .style(Style::new().fg(Color::DarkGray))
                .render(inner, buf);
            return;
        }

        let header =
            Row::new(["Address", "Client", "Flags", "Down", "Up", "Rx", "Tx"])
                .style(Style::new().bold().fg(Color::Yellow));

        let rows = t.peers.iter().skip(self.detail_scroll).map(peer_row);

        let table = Table::new(
            rows,
            [
                Constraint::Length(22),
                Constraint::Length(12),
                Constraint::Length(7),
                Constraint::Length(12),
                Constraint::Length(12),
                Constraint::Length(11),
                Constraint::Length(11),
            ],
        )
        .header(header);

        Widget::render(table, inner, buf);
    }

    fn render_logs_tab(&self, area: Rect, buf: &mut Buffer) {
        let block = Block::bordered().title(" Engine Logs ");
        let inner = block.inner(area);
        block.render(area, buf);

        let entries = self.logs.snapshot();
        if entries.is_empty() {
            Paragraph::new("No engine log events yet.")
                .style(Style::new().fg(Color::DarkGray))
                .render(inner, buf);
            return;
        }

        let height = usize::from(inner.height).max(1);
        let start = entries
            .len()
            .saturating_sub(height)
            .saturating_sub(self.detail_scroll);
        let end = (start + height).min(entries.len());

        let lines: Vec<Line<'_>> = entries
            .get(start..end)
            .unwrap_or_default()
            .iter()
            .map(|e| {
                let level_style = match e.level {
                    Level::ERROR => Style::new().fg(Color::Red).bold(),
                    Level::WARN => Style::new().fg(Color::Yellow),
                    Level::INFO => Style::new().fg(Color::Green),
                    Level::DEBUG | Level::TRACE => {
                        Style::new().fg(Color::DarkGray)
                    }
                };
                Line::from(vec![
                    Span::styled(format!("[{:5}] ", e.level), level_style),
                    Span::styled(
                        format!("{}: ", e.target),
                        Style::new().fg(Color::DarkGray),
                    ),
                    Span::raw(e.message.clone()),
                ])
            })
            .collect();

        Paragraph::new(lines)
            .wrap(Wrap { trim: false })
            .render(inner, buf);
    }

    fn render_footer(&self, area: Rect, buf: &mut Buffer) {
        let line = if self.add_modal.is_some() {
            Line::from(vec![
                " <Enter> ".bold().cyan(),
                "Add torrent  ".into(),
                "<Esc> ".bold().cyan(),
                "Cancel".into(),
            ])
        } else {
            Line::from(vec![
                " <Space> ".bold().cyan(),
                "Pause/Resume  ".into(),
                "<a> ".bold().cyan(),
                "Add  ".into(),
                "<r> ".bold().cyan(),
                "Recheck  ".into(),
                "<Tab> ".bold().cyan(),
                "Switch Tab  ".into(),
                "<h> ".bold().cyan(),
                "Help  ".into(),
                "<q> ".bold().cyan(),
                "Quit".into(),
            ])
        };

        Paragraph::new(line)
            .alignment(Alignment::Center)
            .render(area, buf);
    }

    fn render_help_overlay(area: Rect, buf: &mut Buffer) {
        let popup = centered_rect(area, 56, 12);
        Clear.render(popup, buf);

        let lines = vec![
            Line::from("qbit Keybindings".bold().cyan()),
            Line::from(""),
            Line::from("  j / k or Up / Down   Select torrent"),
            Line::from("  Tab or 1 / 2 / 3     Switch detail tab"),
            Line::from("  J / K or PgUp / PgDn Scroll detail pane"),
            Line::from("  Space                Pause / Resume torrent"),
            Line::from("  r                    Recheck files on disk"),
            Line::from("  a                    Add .torrent file"),
            Line::from("  q                    Graceful quit"),
        ];

        Paragraph::new(lines)
            .block(
                Block::bordered()
                    .title(" Help ")
                    .border_style(Style::new().fg(Color::Cyan)),
            )
            .render(popup, buf);
    }

    fn render_add_modal(modal: &AddTorrentModal, area: Rect, buf: &mut Buffer) {
        let popup = centered_rect(area, 64, 7);
        Clear.render(popup, buf);

        let mut lines = vec![
            Line::from("Enter path to .torrent file:".bold()),
            Line::from(format!("> {}_", modal.input)),
        ];
        if let Some(err) = modal.error.as_deref() {
            lines.push(Line::from(Span::styled(
                err,
                Style::new().fg(Color::Red),
            )));
        }

        Paragraph::new(lines)
            .block(
                Block::bordered()
                    .title(" Add Torrent ")
                    .border_style(Style::new().fg(Color::Yellow)),
            )
            .render(popup, buf);
    }
}

impl Widget for &mut App {
    fn render(self, area: Rect, buf: &mut Buffer) {
        let [header_area, torrents_area, details_area, footer_area] =
            Layout::default()
                .direction(Direction::Vertical)
                .constraints([
                    Constraint::Length(2),
                    Constraint::Percentage(42),
                    Constraint::Fill(1),
                    Constraint::Length(1),
                ])
                .areas(area);

        self.render_header(header_area, buf);
        self.render_torrents(torrents_area, buf);
        self.render_details(details_area, buf);
        self.render_footer(footer_area, buf);

        if self.show_help {
            App::render_help_overlay(area, buf);
        }
        if let Some(modal) = self.add_modal.as_ref() {
            App::render_add_modal(modal, area, buf);
        }
    }
}

fn torrent_row(t: &TorrentSnapshot) -> Row<'_> {
    let status_color = match t.status {
        TorrentStatus::Downloading => Color::Cyan,
        TorrentStatus::Seeding => Color::Green,
        TorrentStatus::Checking => Color::Yellow,
        TorrentStatus::Paused => Color::DarkGray,
        TorrentStatus::Completed => Color::Blue,
        TorrentStatus::Error(_) => Color::Red,
    };
    let pct = format!("{:5.1}%", t.progress_ratio() * 100.0);
    let eta = t.eta_seconds().map_or_else(|| "-".to_string(), format_eta);

    Row::new(vec![
        Cell::from(t.name.clone()),
        Cell::from(Span::styled(
            t.status.label(),
            Style::new().fg(status_color).bold(),
        )),
        Cell::from(pct),
        Cell::from(format_bytes(t.total_length)),
        Cell::from(format_rate(t.down_rate_bps)),
        Cell::from(format_rate(t.up_rate_bps)),
        Cell::from(eta),
        Cell::from(t.peers.len().to_string()),
    ])
}

fn peer_row(p: &PeerSnapshot) -> Row<'_> {
    let flags = format!(
        "{}{}{}{}",
        if p.flags.am_choking() { 'C' } else { 'U' },
        if p.flags.am_interested() { 'I' } else { '-' },
        if p.flags.is_choking() { 'c' } else { 'u' },
        if p.flags.is_interested() { 'i' } else { '-' },
    );
    Row::new(vec![
        Cell::from(p.addr.to_string()),
        Cell::from(p.client.clone()),
        Cell::from(flags),
        Cell::from(format_rate(p.down_rate_bps)),
        Cell::from(format_rate(p.up_rate_bps)),
        Cell::from(format_bytes(p.downloaded_bytes)),
        Cell::from(format_bytes(p.uploaded_bytes)),
    ])
}
