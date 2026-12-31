use std::{collections::VecDeque, path::PathBuf};

use crossterm::event::{Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use qbit::{
    engine::{
        ClientSnapshot, PieceVisualState, TorrentSnapshot, TorrentStatus,
    },
    torrent::InfoHash,
};
use ratatui::{
    buffer::Buffer,
    layout::{Alignment, Constraint, Direction, Layout, Rect},
    style::{Color, Modifier, Style, Stylize},
    text::{Line, Span},
    widgets::{
        Block, Borders, Cell, Clear, Paragraph, Row, Table, Tabs, Widget, Wrap,
    },
};
use tracing::Level;

use crate::ui::log_layer::LogBuffer;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DetailTab {
    #[default]
    Overview,
    Peers,
    Logs,
}

impl DetailTab {
    const fn next(self) -> Self {
        match self {
            Self::Overview => Self::Peers,
            Self::Peers => Self::Logs,
            Self::Logs => Self::Overview,
        }
    }

    const fn index(self) -> usize {
        match self {
            Self::Overview => 0,
            Self::Peers => 1,
            Self::Logs => 2,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UiAction {
    TogglePause {
        info_hash: InfoHash,
        is_paused: bool,
    },
    Recheck(InfoHash),
    AddTorrent(PathBuf),
}

#[derive(Debug, Clone, Default)]
pub struct AddTorrentModal {
    pub input: String,
    pub error: Option<String>,
}

pub struct App {
    pub snapshot: ClientSnapshot,
    pub selected_torrent: usize,
    pub active_tab: DetailTab,
    pub detail_scroll: usize,
    pub show_help: bool,
    pub add_modal: Option<AddTorrentModal>,
    pub should_quit: bool,
    pub logs: LogBuffer,
    actions: VecDeque<UiAction>,
}

impl Default for App {
    fn default() -> Self {
        Self::new(LogBuffer::new())
    }
}

impl App {
    #[must_use]
    pub fn new(logs: LogBuffer) -> Self {
        Self {
            snapshot: ClientSnapshot::default(),
            selected_torrent: 0,
            active_tab: DetailTab::Overview,
            detail_scroll: 0,
            show_help: false,
            add_modal: None,
            should_quit: false,
            logs,
            actions: VecDeque::new(),
        }
    }

    pub fn update_snapshot(&mut self, snapshot: ClientSnapshot) {
        self.snapshot = snapshot;
        if self.snapshot.torrents.is_empty() {
            self.selected_torrent = 0;
        } else if self.selected_torrent >= self.snapshot.torrents.len() {
            self.selected_torrent = self.snapshot.torrents.len() - 1;
        }
    }

    pub fn take_actions(&mut self) -> Vec<UiAction> {
        self.actions.drain(..).collect()
    }

    pub fn set_add_error(&mut self, message: String) {
        if let Some(modal) = self.add_modal.as_mut() {
            modal.error = Some(message);
        } else {
            self.add_modal = Some(AddTorrentModal {
                input: String::new(),
                error: Some(message),
            });
        }
    }

    pub fn close_add_modal(&mut self) {
        self.add_modal = None;
    }

    pub fn handle_event(&mut self, event: &Event) {
        if let Event::Key(key) = event {
            self.handle_key(key);
        }
    }

    pub fn handle_key(&mut self, key: &KeyEvent) {
        if !matches!(key.kind, KeyEventKind::Press | KeyEventKind::Repeat) {
            return;
        }

        if key.modifiers.contains(KeyModifiers::CONTROL)
            && matches!(key.code, KeyCode::Char('c' | 'C'))
        {
            self.should_quit = true;
            return;
        }

        if self.handle_add_modal_key(key) || self.handle_help_modal_key(key) {
            return;
        }

        match key.code {
            KeyCode::Char('q' | 'Q') => {
                self.should_quit = true;
            }
            KeyCode::Char('h' | 'H' | '?') => {
                self.show_help = true;
            }
            KeyCode::Char('a' | 'A') => {
                self.add_modal = Some(AddTorrentModal::default());
            }
            KeyCode::Tab => {
                self.active_tab = self.active_tab.next();
                self.detail_scroll = 0;
            }
            KeyCode::Char('1') => {
                self.active_tab = DetailTab::Overview;
                self.detail_scroll = 0;
            }
            KeyCode::Char('2') => {
                self.active_tab = DetailTab::Peers;
                self.detail_scroll = 0;
            }
            KeyCode::Char('3') => {
                self.active_tab = DetailTab::Logs;
                self.detail_scroll = 0;
            }
            KeyCode::Down | KeyCode::Char('j') => {
                if !self.snapshot.torrents.is_empty()
                    && self.selected_torrent + 1 < self.snapshot.torrents.len()
                {
                    self.selected_torrent += 1;
                    self.detail_scroll = 0;
                }
            }
            KeyCode::Up | KeyCode::Char('k') => {
                if self.selected_torrent > 0 {
                    self.selected_torrent -= 1;
                    self.detail_scroll = 0;
                }
            }
            KeyCode::PageDown | KeyCode::Char('J') => {
                self.detail_scroll = self.detail_scroll.saturating_add(3);
            }
            KeyCode::PageUp | KeyCode::Char('K') => {
                self.detail_scroll = self.detail_scroll.saturating_sub(3);
            }
            KeyCode::Char(' ') => {
                if let Some(torrent) = self.selected_torrent_snapshot() {
                    let is_paused = torrent.status == TorrentStatus::Paused;
                    self.actions.push_back(UiAction::TogglePause {
                        info_hash: torrent.info_hash,
                        is_paused,
                    });
                }
            }
            KeyCode::Char('r' | 'R') => {
                if let Some(torrent) = self.selected_torrent_snapshot() {
                    self.actions
                        .push_back(UiAction::Recheck(torrent.info_hash));
                }
            }
            _ => {}
        }
    }

    fn handle_add_modal_key(&mut self, key: &KeyEvent) -> bool {
        let Some(modal) = self.add_modal.as_mut() else {
            return false;
        };
        match key.code {
            KeyCode::Esc => {
                self.add_modal = None;
            }
            KeyCode::Enter => {
                let trimmed = modal.input.trim();
                if trimmed.is_empty() {
                    modal.error =
                        Some("Enter a .torrent file path".to_string());
                } else {
                    let path = PathBuf::from(trimmed);
                    modal.error = None;
                    self.actions.push_back(UiAction::AddTorrent(path));
                }
            }
            KeyCode::Backspace => {
                modal.input.pop();
                modal.error = None;
            }
            KeyCode::Char(c) => {
                modal.input.push(c);
                modal.error = None;
            }
            _ => {}
        }
        true
    }

    const fn handle_help_modal_key(&mut self, key: &KeyEvent) -> bool {
        if !self.show_help {
            return false;
        }
        match key.code {
            KeyCode::Esc | KeyCode::Char('h' | 'H' | '?') => {
                self.show_help = false;
            }
            KeyCode::Char('q' | 'Q') => {
                self.should_quit = true;
            }
            _ => {}
        }
        true
    }

    #[must_use]
    pub fn selected_torrent_snapshot(&self) -> Option<&TorrentSnapshot> {
        self.snapshot.torrents.get(self.selected_torrent)
    }

    fn render_header(&self, area: Rect, buf: &mut Buffer) {
        let header = Line::from(vec![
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
        ]);
        Paragraph::new(header)
            .block(Block::default().borders(Borders::BOTTOM))
            .render(area, buf);
    }

    fn render_torrents(&self, area: Rect, buf: &mut Buffer) {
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

        let rows = self.snapshot.torrents.iter().enumerate().map(|(idx, t)| {
            let selected = idx == self.selected_torrent;
            let status_color = match t.status {
                TorrentStatus::Downloading => Color::Cyan,
                TorrentStatus::Seeding => Color::Green,
                TorrentStatus::Checking => Color::Yellow,
                TorrentStatus::Paused => Color::DarkGray,
                TorrentStatus::Completed => Color::Blue,
                TorrentStatus::Error(_) => Color::Red,
            };
            let pct = format!("{:5.1}%", t.progress_ratio() * 100.0);
            let eta =
                t.eta_seconds().map_or_else(|| "-".to_string(), format_eta);

            let row_style = if selected {
                Style::new()
                    .bg(Color::DarkGray)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::new()
            };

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
            .style(row_style)
        });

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
        .header(header);

        table.render(inner, buf);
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

        let rows = t.peers.iter().skip(self.detail_scroll).map(|p| {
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
        });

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

        table.render(inner, buf);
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

fn render_piece_map(
    pieces: &[PieceVisualState],
    width: usize,
) -> Vec<Span<'static>> {
    if pieces.is_empty() || width == 0 {
        return vec![Span::styled("-", Style::new().fg(Color::DarkGray))];
    }

    let cells = width.min(pieces.len());
    let mut spans = Vec::with_capacity(cells);
    for cell in 0..cells {
        let start = cell * pieces.len() / cells;
        let end = ((cell + 1) * pieces.len() / cells).max(start + 1);
        let slice = pieces.get(start..end).unwrap_or_default();

        let all_complete = !slice.is_empty()
            && slice.iter().all(|s| *s == PieceVisualState::Complete);
        let any_active = slice.contains(&PieceVisualState::InFlight);
        let any_complete = slice.contains(&PieceVisualState::Complete);

        if all_complete {
            spans.push(Span::styled("█", Style::new().fg(Color::Green)));
        } else if any_active || any_complete {
            spans.push(Span::styled("▓", Style::new().fg(Color::Yellow)));
        } else {
            spans.push(Span::styled("░", Style::new().fg(Color::DarkGray)));
        }
    }
    spans
}

fn centered_rect(area: Rect, width: u16, height: u16) -> Rect {
    let w = width.min(area.width);
    let h = height.min(area.height);
    Rect {
        x: area.x + area.width.saturating_sub(w) / 2,
        y: area.y + area.height.saturating_sub(h) / 2,
        width: w,
        height: h,
    }
}

#[must_use]
pub fn format_bytes(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = KIB * 1024.0;
    const GIB: f64 = MIB * 1024.0;
    let hi = u32::try_from(bytes >> 32).unwrap_or(0);
    let lo = u32::try_from(bytes & u64::from(u32::MAX)).unwrap_or(0);
    let b = f64::from(hi).mul_add(4_294_967_296.0, f64::from(lo));
    if b >= GIB {
        format!("{:.2} GiB", b / GIB)
    } else if b >= MIB {
        format!("{:.1} MiB", b / MIB)
    } else if b >= KIB {
        format!("{:.1} KiB", b / KIB)
    } else {
        format!("{bytes} B")
    }
}

#[must_use]
pub fn format_rate(bps: u64) -> String {
    format!("{}/s", format_bytes(bps))
}

#[must_use]
pub fn format_eta(secs: u64) -> String {
    let h = secs / 3600;
    let m = (secs % 3600) / 60;
    let s = secs % 60;
    if h > 0 {
        format!("{h}h{m:02}m")
    } else if m > 0 {
        format!("{m}m{s:02}s")
    } else {
        format!("{s}s")
    }
}

#[cfg(test)]
mod tests {
    use crossterm::event::{KeyEventKind, KeyModifiers};
    use qbit::engine::FileSnapshot;

    use super::*;
    use crate::ui::log_layer::LogEntry;

    fn press(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::empty())
    }

    fn buffer_text(buf: &Buffer) -> String {
        let mut out = String::new();
        for y in 0..buf.area.height {
            for x in 0..buf.area.width {
                if let Some(cell) = buf.cell((x, y)) {
                    out.push_str(cell.symbol());
                }
            }
            out.push('\n');
        }
        out
    }

    #[test]
    fn input_routing_respects_modals_tabs_and_release_events() {
        let mut app = App::default();

        // Key release must be ignored
        app.handle_key(&KeyEvent::new_with_kind(
            KeyCode::Char('q'),
            KeyModifiers::empty(),
            KeyEventKind::Release,
        ));
        assert!(!app.should_quit);

        // Open add modal and type 'q' -> must NOT quit
        app.handle_key(&press(KeyCode::Char('a')));
        assert!(app.add_modal.is_some());
        app.handle_key(&press(KeyCode::Char('q')));
        assert!(!app.should_quit);
        assert_eq!(app.add_modal.as_ref().unwrap().input, "q");

        app.handle_key(&press(KeyCode::Esc));
        assert!(app.add_modal.is_none());

        // Help modal toggle
        app.handle_key(&press(KeyCode::Char('h')));
        assert!(app.show_help);
        app.handle_key(&press(KeyCode::Esc));
        assert!(!app.show_help);

        // Tab cycling
        assert_eq!(app.active_tab, DetailTab::Overview);
        app.handle_key(&press(KeyCode::Tab));
        assert_eq!(app.active_tab, DetailTab::Peers);
        app.handle_key(&press(KeyCode::Tab));
        assert_eq!(app.active_tab, DetailTab::Logs);

        // Quit when no modal is focused
        app.handle_key(&press(KeyCode::Char('q')));
        assert!(app.should_quit);

        // Ctrl+C quits even if a modal is open
        let mut app2 = App::default();
        app2.handle_key(&press(KeyCode::Char('a')));
        app2.handle_key(&press(KeyCode::Char('x')));
        app2.handle_key(&press(KeyCode::Enter));
        // Input must remain intact until close_add_modal()
        assert_eq!(app2.add_modal.as_ref().unwrap().input, "x");
        app2.set_add_error("not found".to_string());
        assert_eq!(app2.add_modal.as_ref().unwrap().input, "x");
        assert_eq!(
            app2.add_modal.as_ref().unwrap().error.as_deref(),
            Some("not found")
        );
        app2.close_add_modal();
        assert!(app2.add_modal.is_none());

        app2.handle_key(&KeyEvent::new(
            KeyCode::Char('c'),
            KeyModifiers::CONTROL,
        ));
        assert!(app2.should_quit);
    }

    #[test]
    fn renders_torrents_overview_peers_and_logs_to_buffer() {
        let logs = LogBuffer::new();
        logs.push(LogEntry {
            level: Level::INFO,
            target: "qbit::engine".to_string(),
            message: "listening on 6881".to_string(),
        });
        let mut app = App::new(logs);
        app.update_snapshot(ClientSnapshot {
            listen_port: 6881,
            total_down_bps: 2 * 1024 * 1024,
            total_up_bps: 512 * 1024,
            torrents: vec![TorrentSnapshot {
                info_hash: InfoHash::from([0xAB; 20]),
                name: "debian-13.iso".to_string(),
                total_length: 100 * 1024 * 1024,
                num_pieces: 4,
                completed_pieces: 2,
                downloaded_bytes: 50 * 1024 * 1024,
                uploaded_bytes: 10 * 1024 * 1024,
                down_rate_bps: 2 * 1024 * 1024,
                up_rate_bps: 512 * 1024,
                status: TorrentStatus::Downloading,
                piece_states: vec![
                    PieceVisualState::Complete,
                    PieceVisualState::Complete,
                    PieceVisualState::InFlight,
                    PieceVisualState::Missing,
                ],
                files: vec![FileSnapshot {
                    path: PathBuf::from("/dl/debian-13.iso"),
                    length: 100 * 1024 * 1024,
                }],
                peers: Vec::new(),
            }],
        });

        let mut buf = Buffer::empty(Rect::new(0, 0, 100, 26));
        app.render(buf.area, &mut buf);
        let text = buffer_text(&buf);
        assert!(text.contains("qbit"));
        assert!(text.contains("debian-13.iso"));
        assert!(text.contains("Downloading"));
        assert!(text.contains("50.0%"));
        assert!(text.contains("2/4"));

        // Switch to Logs tab and render
        app.active_tab = DetailTab::Logs;
        let mut log_buf = Buffer::empty(Rect::new(0, 0, 100, 26));
        app.render(log_buf.area, &mut log_buf);
        let log_text = buffer_text(&log_buf);
        assert!(log_text.contains("listening on 6881"));
    }
}
