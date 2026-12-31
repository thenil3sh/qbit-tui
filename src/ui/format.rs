use qbit::engine::PieceVisualState;
use ratatui::{
    layout::Rect,
    style::{Color, Style},
    text::Span,
};

#[must_use]
pub fn format_bytes(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = KIB * 1024.0;
    const GIB: f64 = MIB * 1024.0;
    let b = qbit::u64_to_f64(bytes);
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

pub fn render_piece_map(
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

pub fn centered_rect(area: Rect, width: u16, height: u16) -> Rect {
    let w = width.min(area.width);
    let h = height.min(area.height);
    Rect {
        x: area.x + area.width.saturating_sub(w) / 2,
        y: area.y + area.height.saturating_sub(h) / 2,
        width: w,
        height: h,
    }
}
