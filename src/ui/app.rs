use std::{collections::VecDeque, path::PathBuf};

use crossterm::event::{Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use qbit::{
    engine::{ClientSnapshot, TorrentSnapshot, TorrentStatus},
    torrent::InfoHash,
};
use ratatui::widgets::TableState;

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

    pub const fn index(self) -> usize {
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
    pub table_state: TableState,
    pub active_tab: DetailTab,
    pub detail_scroll: usize,
    pub show_help: bool,
    pub add_modal: Option<AddTorrentModal>,
    pub should_quit: bool,
    pub daemon_online: Option<bool>,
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
            table_state: TableState::default(),
            active_tab: DetailTab::Overview,
            detail_scroll: 0,
            show_help: false,
            add_modal: None,
            should_quit: false,
            daemon_online: None,
            logs,
            actions: VecDeque::new(),
        }
    }

    pub const fn set_daemon_online(&mut self, online: Option<bool>) {
        self.daemon_online = online;
    }

    pub fn clear_live_rates(&mut self) {
        self.snapshot.total_down_bps = 0;
        self.snapshot.total_up_bps = 0;
        for t in &mut self.snapshot.torrents {
            t.down_rate_bps = 0;
            t.up_rate_bps = 0;
        }
    }

    pub fn update_snapshot(&mut self, snapshot: ClientSnapshot) {
        self.snapshot = snapshot;
        if self.snapshot.torrents.is_empty() {
            self.selected_torrent = 0;
            self.table_state.select(None);
        } else {
            let clamped =
                self.selected_torrent.min(self.snapshot.torrents.len() - 1);
            self.selected_torrent = clamped;
            self.table_state.select(Some(clamped));
        }
    }

    fn select_torrent(&mut self, index: usize) {
        self.selected_torrent = index;
        self.table_state.select(Some(index));
        self.detail_scroll = 0;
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

        self.handle_main_key(key);
    }

    fn handle_main_key(&mut self, key: &KeyEvent) {
        match key.code {
            KeyCode::Char('q' | 'Q') => self.should_quit = true,
            KeyCode::Char('h' | 'H' | '?') => self.show_help = true,
            KeyCode::Char('a' | 'A') => {
                self.add_modal = Some(AddTorrentModal::default());
            }
            KeyCode::Tab => {
                self.active_tab = self.active_tab.next();
                self.detail_scroll = 0;
            }
            KeyCode::Char('1') => self.set_tab(DetailTab::Overview),
            KeyCode::Char('2') => self.set_tab(DetailTab::Peers),
            KeyCode::Char('3') => self.set_tab(DetailTab::Logs),
            KeyCode::Down | KeyCode::Char('j') => {
                if self.selected_torrent + 1 < self.snapshot.torrents.len() {
                    self.select_torrent(self.selected_torrent + 1);
                }
            }
            KeyCode::Up | KeyCode::Char('k') => {
                if let Some(prev) = self.selected_torrent.checked_sub(1) {
                    self.select_torrent(prev);
                }
            }
            KeyCode::PageDown | KeyCode::Char('J') => {
                self.detail_scroll = self.detail_scroll.saturating_add(3);
            }
            KeyCode::PageUp | KeyCode::Char('K') => {
                self.detail_scroll = self.detail_scroll.saturating_sub(3);
            }
            KeyCode::Char(' ') => self.queue_toggle_pause(),
            KeyCode::Char('r' | 'R') => self.queue_recheck(),
            _ => {}
        }
    }

    const fn set_tab(&mut self, tab: DetailTab) {
        self.active_tab = tab;
        self.detail_scroll = 0;
    }

    fn queue_toggle_pause(&mut self) {
        if let Some(torrent) = self.selected_torrent_snapshot() {
            let is_paused = torrent.status == TorrentStatus::Paused;
            self.actions.push_back(UiAction::TogglePause {
                info_hash: torrent.info_hash,
                is_paused,
            });
        }
    }

    fn queue_recheck(&mut self) {
        if let Some(torrent) = self.selected_torrent_snapshot() {
            self.actions.push_back(UiAction::Recheck(torrent.info_hash));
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
            KeyCode::Char(c)
                if key.modifiers.is_empty()
                    || key.modifiers == KeyModifiers::SHIFT =>
            {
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
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]
mod tests {
    use crossterm::event::{KeyEventKind, KeyModifiers};
    use qbit::engine::{FileSnapshot, PieceVisualState};
    use ratatui::{buffer::Buffer, layout::Rect, widgets::Widget};
    use tracing::Level;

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

    fn sample_torrent(name: &str, byte: u8) -> TorrentSnapshot {
        TorrentSnapshot {
            info_hash: InfoHash::from([byte; 20]),
            name: name.to_string(),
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
                path: PathBuf::from(format!("/dl/{name}")),
                length: 100 * 1024 * 1024,
            }]
            .into(),
            peers: Vec::new(),
        }
    }

    #[test]
    fn key_release_events_are_ignored() {
        let mut app = App::default();
        app.handle_key(&KeyEvent::new_with_kind(
            KeyCode::Char('q'),
            KeyModifiers::empty(),
            KeyEventKind::Release,
        ));
        assert!(!app.should_quit);
    }

    #[test]
    fn add_modal_captures_typing_without_quitting() {
        let mut app = App::default();
        app.handle_key(&press(KeyCode::Char('a')));
        assert!(app.add_modal.is_some());
        app.handle_key(&press(KeyCode::Char('q')));
        assert!(!app.should_quit);
        assert_eq!(app.add_modal.as_ref().unwrap().input, "q");

        app.handle_key(&press(KeyCode::Esc));
        assert!(app.add_modal.is_none());
    }

    #[test]
    fn add_modal_preserves_input_on_error_and_ctrl_c_still_quits() {
        let mut app = App::default();
        app.handle_key(&press(KeyCode::Char('a')));
        app.handle_key(&press(KeyCode::Char('x')));
        app.handle_key(&press(KeyCode::Enter));
        assert_eq!(app.add_modal.as_ref().unwrap().input, "x");

        app.set_add_error("not found".to_string());
        assert_eq!(
            app.add_modal.as_ref().unwrap().error.as_deref(),
            Some("not found")
        );
        app.close_add_modal();
        assert!(app.add_modal.is_none());

        app.handle_key(&KeyEvent::new(
            KeyCode::Char('c'),
            KeyModifiers::CONTROL,
        ));
        assert!(app.should_quit);
    }

    #[test]
    fn add_modal_ignores_ctrl_and_alt_modified_chars() {
        let mut app = App::default();
        app.handle_key(&press(KeyCode::Char('a')));
        app.handle_key(&KeyEvent::new(KeyCode::Char('q'), KeyModifiers::ALT));
        app.handle_key(&KeyEvent::new(
            KeyCode::Char('u'),
            KeyModifiers::CONTROL,
        ));
        app.handle_key(&KeyEvent::new(KeyCode::Char('A'), KeyModifiers::SHIFT));
        assert_eq!(app.add_modal.as_ref().unwrap().input, "A");
    }

    #[test]
    fn help_modal_toggles_and_tab_cycles_details() {
        let mut app = App::default();
        app.handle_key(&press(KeyCode::Char('h')));
        assert!(app.show_help);
        app.handle_key(&press(KeyCode::Esc));
        assert!(!app.show_help);

        assert_eq!(app.active_tab, DetailTab::Overview);
        app.handle_key(&press(KeyCode::Tab));
        assert_eq!(app.active_tab, DetailTab::Peers);
        app.handle_key(&press(KeyCode::Tab));
        assert_eq!(app.active_tab, DetailTab::Logs);

        app.handle_key(&press(KeyCode::Char('q')));
        assert!(app.should_quit);
    }

    #[test]
    fn table_state_tracks_torrent_selection_and_scrolls_list() {
        let mut app = App::default();
        let torrents = (0..10u8)
            .map(|i| sample_torrent(&format!("torrent-{i}.iso"), i))
            .collect();
        app.update_snapshot(ClientSnapshot {
            listen_port: 6881,
            total_down_bps: 0,
            total_up_bps: 0,
            torrents,
        });
        assert_eq!(app.table_state.selected(), Some(0));

        for _ in 0..8 {
            app.handle_key(&press(KeyCode::Down));
        }
        assert_eq!(app.selected_torrent, 8);
        assert_eq!(app.table_state.selected(), Some(8));

        // Render into a short viewport (height 14 -> ~4 torrent rows) so TableState scrolls offset.
        let mut buf = Buffer::empty(Rect::new(0, 0, 100, 14));
        app.render(buf.area, &mut buf);
        let text = buffer_text(&buf);
        assert!(text.contains("torrent-8.iso"));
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
            torrents: vec![sample_torrent("debian-13.iso", 0xAB)],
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

    #[test]
    fn daemon_status_badge_renders_online_and_offline_and_clears_stale_rates() {
        let mut app = App::default();
        app.update_snapshot(ClientSnapshot {
            listen_port: 6881,
            total_down_bps: 1024 * 1024,
            total_up_bps: 512 * 1024,
            torrents: vec![sample_torrent("ubuntu.iso", 0x12)],
        });
        app.set_daemon_online(Some(true));

        let mut buf = Buffer::empty(Rect::new(0, 0, 100, 14));
        app.render(buf.area, &mut buf);
        assert!(buffer_text(&buf).contains("[daemon: online]"));

        app.set_daemon_online(Some(false));
        app.clear_live_rates();
        assert_eq!(app.snapshot.total_down_bps, 0);
        assert_eq!(app.snapshot.torrents[0].down_rate_bps, 0);

        let mut buf2 = Buffer::empty(Rect::new(0, 0, 100, 14));
        app.render(buf2.area, &mut buf2);
        assert!(buffer_text(&buf2).contains("[daemon: offline]"));
    }
}
