use super::app::{App, BUTTONS, Dialog, Focus, HostKeyHelp, SecretDialog};
use crate::core::classify::FailKind;
use crate::core::manager::TunnelState;
use super::form::Form;
use ratatui::{
    Frame,
    crossterm::event::{MouseButton, MouseEvent, MouseEventKind},
    layout::{Alignment, Constraint, Layout, Rect},
    style::{Color, Modifier, Style, Stylize},
    text::{Line, Span},
    widgets::{Block, BorderType, Cell, Clear, Paragraph, Row, Table, TableState, Wrap},
};

const ACCENT: Color = Color::Cyan;
const ON: Color = Color::Green;
const DIM: Color = Color::DarkGray;

const MIN_W: u16 = 60;
const MIN_H: u16 = 12;

fn sections(area: Rect, show_log: bool) -> [Rect; 5] {
    Layout::vertical([
        Constraint::Length(2),
        Constraint::Min(5),
        Constraint::Length(if show_log { 8 } else { 0 }),
        Constraint::Length(3),
        Constraint::Length(1),
    ]).areas(area)
}

pub fn draw(f: &mut Frame, app: &App) {
    let area = f.area();
    if area.width < MIN_W || area.height < MIN_H {
        f.render_widget(
            Paragraph::new(format!("Terminal too small\n(need {MIN_W}x{MIN_H}, have {}x{})", area.width, area.height))
                .alignment(Alignment::Center),
            area,
        );
        return;
    }
    let [title, body, log, buttons, status] = sections(area, app.show_log);

    f.render_widget(
        Paragraph::new("Welcome to bore - SSH port forwarding tool")
            .alignment(Alignment::Center)
            .bold(),
        title,
    );
    draw_table(f, app, body);
    draw_buttons(f, app, buttons);
    if app.show_log {
        draw_log(f, app, log);
    }
    let failed = app.current().and_then(|t| match app.state(t.id) {
        TunnelState::Failed { kind, msg } => Some(format!("{}: {} - {msg}", t.name, kind.label())),
        TunnelState::Reconnecting { attempt, retry_at, kind } => {
            reconnect_msg(&t.name, attempt, retry_at, kind)
        }
        TunnelState::NeedsDecision { kind, msg } => {
            Some(format!("{}: {} - {msg}  (Enter: decide)", t.name, kind.label()))
        }
        _ => None,
    });
    let (text, style) = match failed {
        Some(m) => (m, Style::new().fg(Color::Red)),
        None => (app.status.clone(), Style::new().fg(DIM)),
    };
    f.render_widget(Paragraph::new(text).style(style), status);

    match &app.dialog {
        Dialog::None => {}
        Dialog::Secret(d) => draw_secret(f, d),
        Dialog::Edit(form) => draw_form(f, form),
        Dialog::ConfirmDelete(id) => {
            let name = app
                .config
                .tunnels
                .iter()
                .find(|t| t.id == *id)
                .map_or("?", |t| t.name.as_str());
            popup(f, "Delete tunnel", &format!("Delete '{name}'?\n\n[y] Yes   [n] No"), 44, 7);
        }
        Dialog::Help => {
            let text = help_text(&app.config.settings);
            popup(f, "Help", &text, 64, text.lines().count() as u16 + 2)
        }
        Dialog::Decision(id) => draw_decision(f, app, *id),
        Dialog::HostKey(h) => draw_host_key(f, h),
        Dialog::ConfirmRestart(id) => popup(
            f,
            "Restart tunnel",
            &format!("'{}' is running with its old settings.\n\nRestart it now? [y] Yes   [n] No", app.tunnel_name(*id)),
            56,
            7,
        ),
        Dialog::Alert(msg) => popup(f, "Error", &format!("{msg}\n\nPress any key"), 60, 8),
    }
}

fn help_text(s: &crate::core::config::Settings) -> String {
    format!(
        "{HELP}\n\n Keep-alive: probe every {}s, drop after {} misses (~{}s)\n Connect timeout {}s, retry backoff {}s..{}s\n (edit [settings] in tunnels.toml)",
        s.keepalive_interval,
        s.keepalive_count,
        s.keepalive_interval * s.keepalive_count,
        s.connect_timeout,
        s.backoff_base_secs,
        s.backoff_cap_secs
    )
}

fn draw_decision(f: &mut Frame, app: &App, id: crate::core::model::TunnelId) {
    let (kind, msg) = match app.state(id) {
        TunnelState::NeedsDecision { kind, msg } => (kind.label(), msg),
        _ => ("?", String::new()),
    };
    let tail: Vec<String> = app
        .logs
        .get(&id)
        .map(|b| b.iter().rev().take(8).rev().map(|l| format!("  {l}")).collect())
        .unwrap_or_default();
    let text = format!(
        "bore can't tell what went wrong, so it is not retrying on its own.\n\n{kind}: {msg}\n\nLast ssh output:\n{}\n\n[r] retry now   [s] stop   [l] show log   Esc: decide later",
        tail.join("\n")
    );
    popup(f, &format!("Tunnel problem - {}", app.tunnel_name(id)), &text, 90, tail.len() as u16 + 11);
}

fn draw_host_key(f: &mut Frame, h: &HostKeyHelp) {
    let text = format!("{}\n\n[c] copy command   Enter: close", h.body);
    popup(f, &h.title, &text, 78, text.lines().count() as u16 + 2);
}

const HELP: &str = "\
 ↑/↓ j/k   select tunnel
 K/J       move entry up/down (auto-starts run 3s apart)
 Enter/e   edit tunnel
 n         new tunnel
 D / d     duplicate / delete selected tunnel
 s/Space   start / stop
 l         toggle ssh output pane
 a         toggle auto-start
 r         toggle auto-reconnect
 Tab       switch table / buttons
 ?         this help
 q         quit

 In the edit form: Tab/↑/↓ move, ←/→/Space change
 choices, Enter save, Esc cancel.";

fn draw_table(f: &mut Frame, app: &App, area: Rect) {
    let focused = app.focus == Focus::Table;
    // Narrow terminals drop Destination (<100 cols) and Type (<80 cols).
    let w = area.width;
    let keep = |i: usize| !(i == 4 && w < 100 || i == 1 && w < 80);
    let rows = app.config.tunnels.iter().map(|t| {
        let yellow = Style::new().fg(Color::Yellow).bold();
        let (play, stop, stop_glyph) = match app.state(t.id) {
            TunnelState::Stopped => (Style::new().fg(ON).bold(), Style::new().fg(DIM), "■".to_string()),
            TunnelState::Starting => (Style::new().fg(DIM), yellow, "…".to_string()),
            TunnelState::Running => (Style::new().fg(DIM), Style::new().fg(ON).bold(), "■".to_string()),
            TunnelState::Reconnecting { retry_at, .. } => {
                (Style::new().fg(DIM), yellow, format!("↻{}s", secs_until(retry_at)))
            }
            TunnelState::NeedsDecision { .. } => (Style::new().fg(DIM), yellow, "?".to_string()),
            TunnelState::Failed { .. } => (Style::new().fg(Color::Red).bold(), Style::new().fg(DIM), "■".to_string()),
        };
        let flag = |on: bool, s: &'static str| {
            Span::styled(s, if on { Style::new().fg(Color::Yellow).bold() } else { Style::new().fg(DIM) })
        };
        let name = match t.via.and_then(|v| app.config.tunnels.iter().find(|x| x.id == v)) {
            Some(v) => format!("{}  ⇢ {}", t.name, v.name),
            None => t.name.clone(),
        };
        let cells = vec![
            Cell::from(name),
            Cell::from(t.kind.label()),
            Cell::from(Line::from(vec![Span::styled("▶", play), Span::raw("  "), Span::styled(stop_glyph, stop)])),
            Cell::from(t.listen_port.to_string()),
            Cell::from(t.destination()),
            Cell::from(t.ssh_server()),
            Cell::from(Line::from(vec![flag(t.auto_start, "[A]"), Span::raw(" "), flag(t.auto_reconnect, "[R]")])),
        ];
        Row::new(cells.into_iter().enumerate().filter(|(i, _)| keep(*i)).map(|(_, c)| c))
    });
    let header = Row::new(
        ["Name", "Type", "Start/Stop", "Fwd port", "Destination", "SSH server", "Settings"]
            .into_iter()
            .enumerate()
            .filter(|(i, _)| keep(*i))
            .map(|(_, h)| Cell::from(h).style(Style::new().bold().fg(ACCENT))),
    );
    let widths: Vec<Constraint> = [
        Constraint::Percentage(22),
        Constraint::Length(8),
        Constraint::Length(10),
        Constraint::Length(9),
        Constraint::Percentage(22),
        Constraint::Percentage(30),
        Constraint::Length(9),
    ]
    .into_iter()
    .enumerate()
    .filter(|(i, _)| keep(*i))
    .map(|(_, c)| c)
    .collect();
    let border = if focused { ACCENT } else { DIM };
    let block = Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(Style::new().fg(border))
        .title(" Tunnels ");
    if app.config.tunnels.is_empty() {
        f.render_widget(
            Paragraph::new("\n  No tunnels yet - press 'n' to create one.")
                .style(Style::new().fg(DIM))
                .block(block),
            area,
        );
        return;
    }
    let table = Table::new(rows, widths)
        .header(header)
        .column_spacing(1)
        .row_highlight_style(if focused {
            Style::new().add_modifier(Modifier::REVERSED)
        } else {
            Style::new().bg(Color::Rgb(40, 40, 40))
        })
        .block(block);
    let mut state = TableState::default().with_offset(app.table_offset.get()).with_selected(app.selected);
    f.render_stateful_widget(table, area, &mut state);
    app.table_offset.set(state.offset());
}

fn secs_until(at: std::time::Instant) -> u64 {
    at.saturating_duration_since(std::time::Instant::now()).as_secs() + 1
}

fn reconnect_msg(name: &str, attempt: u32, at: std::time::Instant, kind: FailKind) -> Option<String> {
    Some(format!("{name}: {} - reconnecting in {}s (attempt {attempt})", kind.label(), secs_until(at)))
}

fn draw_secret(f: &mut Frame, d: &SecretDialog) {
    let r = centered(f.area(), 64, 7);
    f.render_widget(Clear, r);
    let block = Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(Style::new().fg(Color::Yellow))
        .title(format!(" Authentication - {} ", d.tunnel));
    let inner = block.inner(r);
    f.render_widget(block, r);
    f.render_widget(Paragraph::new(d.req.prompt.as_str()).wrap(Wrap { trim: true }), Rect { height: 2, ..inner });
    let mask = "•".repeat(d.input.value().chars().count());
    let field = Rect::new(inner.x, inner.y + 3, inner.width, 1);
    f.render_widget(Paragraph::new(mask).style(Style::new().add_modifier(Modifier::REVERSED)), field);
    f.set_cursor_position((field.x + (d.input.visual_cursor() as u16).min(field.width - 1), field.y));
    let note = if d.req.cacheable { "Kept in memory for this session. Enter: ok  Esc: cancel" } else { "Enter: ok  Esc: cancel" };
    f.render_widget(Paragraph::new(note).style(Style::new().fg(DIM)), Rect::new(inner.x, inner.y + 4, inner.width, 1));
}

fn draw_log(f: &mut Frame, app: &App, area: Rect) {
    let (title, lines): (String, Vec<Line>) = match app.current() {
        Some(t) => {
            let buf = app.logs.get(&t.id);
            let h = area.height.saturating_sub(2) as usize;
            let skip = buf.map_or(0, |b| b.len().saturating_sub(h));
            let lines = buf
                .into_iter()
                .flat_map(|b| b.iter().skip(skip))
                .map(|l| Line::raw(l.as_str()))
                .collect();
            (format!(" ssh output: {} ", t.name), lines)
        }
        None => (" ssh output ".into(), vec![]),
    };
    f.render_widget(
        Paragraph::new(lines).block(
            Block::bordered().border_type(BorderType::Rounded).border_style(Style::new().fg(DIM)).title(title),
        ),
        area,
    );
}

fn button_rects(area: Rect) -> [Rect; BUTTONS.len()] {
    Layout::horizontal(BUTTONS.map(|b| Constraint::Length(b.len() as u16 + 6)))
        .flex(ratatui::layout::Flex::SpaceAround)
        .areas(area)
}

pub fn on_mouse(app: &mut App, area: Rect, mouse: MouseEvent) {
    if mouse.kind != MouseEventKind::Down(MouseButton::Left) || !matches!(app.dialog, Dialog::None)
        || area.width < MIN_W || area.height < MIN_H {
        return;
    }
    let [_, body, _, buttons, _] = sections(area, app.show_log);
    let point = (mouse.column, mouse.row).into();
    let inner = Block::bordered().inner(body);
    if inner.contains(point) && mouse.row > inner.y {
        // The header occupies one line; every session occupies one more.
        let index = app.table_offset.get() + usize::from(mouse.row - inner.y - 1);
        if index < app.config.tunnels.len() {
            app.selected = index;
            app.focus = Focus::Table;
        }
    } else if let Some(i) = button_rects(buttons).iter().position(|r| r.contains(point)) {
        app.focus = Focus::Buttons;
        app.button = i;
        app.activate_button();
    }
}

fn draw_buttons(f: &mut Frame, app: &App, area: Rect) {
    let cols = button_rects(area);
    for (i, label) in BUTTONS.iter().enumerate() {
        let sel = app.focus == Focus::Buttons && app.button == i;
        let style = if sel { Style::new().fg(Color::Black).bg(ACCENT).bold() } else { Style::new() };
        f.render_widget(
            Paragraph::new(*label)
                .alignment(Alignment::Center)
                .style(style)
                .block(Block::bordered().border_type(BorderType::Rounded)),
            cols[i],
        );
    }
}

fn centered(area: Rect, w: u16, h: u16) -> Rect {
    let w = w.min(area.width);
    let h = h.min(area.height);
    Rect::new(area.x + (area.width - w) / 2, area.y + (area.height - h) / 2, w, h)
}

fn popup(f: &mut Frame, title: &str, text: &str, w: u16, h: u16) {
    let r = centered(f.area(), w, h);
    f.render_widget(Clear, r);
    f.render_widget(
        Paragraph::new(text.to_string()).wrap(Wrap { trim: false }).block(
            Block::bordered()
                .border_type(BorderType::Rounded)
                .border_style(Style::new().fg(ACCENT))
                .title(format!(" {title} ")),
        ),
        r,
    );
}

fn draw_form(f: &mut Frame, form: &Form) {
    let vis = form.visible();
    let r = centered(f.area(), 62, vis.len() as u16 + 5);
    f.render_widget(Clear, r);
    let title = if form.is_new { " New SSH tunnel " } else { " Edit SSH tunnel " };
    let block = Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(Style::new().fg(ACCENT))
        .title(title);
    let inner = block.inner(r);
    f.render_widget(block, r);

    const LABEL_W: u16 = 18;
    for (i, field) in vis.iter().enumerate() {
        let y = inner.y + i as u16;
        let sel = *field == form.field();
        let label_style = if sel { Style::new().fg(ACCENT).bold() } else { Style::new() };
        f.render_widget(
            Paragraph::new(format!("{}:", field.label())).style(label_style),
            Rect::new(inner.x + 1, y, LABEL_W, 1),
        );
        let val_area = Rect::new(inner.x + 1 + LABEL_W, y, inner.width.saturating_sub(LABEL_W + 2), 1);
        let mut val = form.display_value(*field);
        let choice = matches!(field, super::form::Field::Kind | super::form::Field::Via);
        if choice && sel {
            val = format!("◂ {val} ▸");
        }
        let style = if sel { Style::new().add_modifier(Modifier::REVERSED) } else { Style::new() };
        f.render_widget(Paragraph::new(val).style(style), val_area);
        if sel && !choice && !matches!(field, super::form::Field::AutoStart | super::form::Field::AutoReconnect) {
            let cur = form.input(*field).visual_cursor() as u16;
            f.set_cursor_position((val_area.x + cur.min(val_area.width.saturating_sub(1)), y));
        }
    }
    let msg = form.error.as_deref().unwrap_or("Enter: save   Esc: cancel   Tab: next field");
    let style = if form.error.is_some() { Style::new().fg(Color::Red) } else { Style::new().fg(DIM) };
    f.render_widget(
        Paragraph::new(msg).style(style),
        Rect::new(inner.x + 1, inner.y + vis.len() as u16 + 1, inner.width.saturating_sub(2), 1),
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::{config::Config, model::Tunnel};
    use ratatui::{Terminal, backend::TestBackend};

    fn render(app: &App, w: u16, h: u16) -> String {
        let mut term = Terminal::new(TestBackend::new(w, h)).unwrap();
        term.draw(|f| draw(f, app)).unwrap();
        term.backend().buffer().content().iter().map(|c| c.symbol()).collect()
    }

    fn app_with_tunnel() -> (App, tokio::runtime::Runtime) {
        let mut cfg = Config::default();
        let mut t = Tunnel::blank(1);
        t.name = "demo-host".into();
        t.ssh_host = "192.0.2.10".into();
        t.kind = crate::core::model::Kind::Local;
        t.dest_host = "db.example".into();
        cfg.tunnels.push(t);
        let rt = tokio::runtime::Runtime::new().unwrap();
        let (m, rx) = crate::core::manager::Manager::new(rt.handle().clone(), "true");
        (App::new(cfg, "/tmp/x".into(), m, rx), rt)
    }

    #[test]
    fn tiny_terminal_gets_a_message_not_garbage() {
        let (app, _rt) = app_with_tunnel();
        assert!(render(&app, 40, 8).contains("Terminal too small"));
    }

    #[test]
    fn only_left_presses_on_visible_buttons_activate_them() {
        let (mut app, _rt) = app_with_tunnel();
        app.show_log = true;
        let area = Rect::new(0, 0, 110, 24);
        let text = render(&app, area.width, area.height);
        let offset = text.chars().collect::<Vec<_>>().windows(4)
            .position(|w| w == ['E', 'x', 'i', 't']).unwrap();
        let click = MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: (offset % 110) as u16,
            row: (offset / 110) as u16,
            modifiers: ratatui::crossterm::event::KeyModifiers::NONE,
        };
        on_mouse(&mut app, area, MouseEvent { row: 0, ..click });
        on_mouse(&mut app, area, MouseEvent { kind: MouseEventKind::Up(MouseButton::Left), ..click });
        app.dialog = Dialog::Help;
        on_mouse(&mut app, area, click);
        assert!(!app.quit && app.focus == Focus::Table);
        app.dialog = Dialog::None;
        on_mouse(&mut app, area, click);
        assert!(app.quit && app.focus == Focus::Buttons);
        assert_eq!(BUTTONS[app.button], "Exit");
    }

    #[test]
    fn clicking_a_scrolled_session_selects_without_starting_it() {
        let (mut app, _rt) = app_with_tunnel();
        for id in 2..=20 {
            let mut t = Tunnel::blank(id);
            t.name = format!("session-{id:02}");
            app.config.tunnels.push(t);
        }
        app.focus = Focus::Buttons;
        app.selected = 19;
        let text = render(&app, 80, 16);
        let cells: Vec<_> = text.chars().collect();
        let target: Vec<_> = "session-18".chars().collect();
        let offset = cells.windows(target.len()).position(|w| w == target).unwrap();
        on_mouse(&mut app, Rect::new(0, 0, 80, 16), MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left), column: (offset % 80) as u16,
            row: (offset / 80) as u16, modifiers: ratatui::crossterm::event::KeyModifiers::NONE,
        });
        assert!(app.focus == Focus::Table);
        assert_eq!(app.current().unwrap().id, 18);
        assert_eq!(app.state(18), TunnelState::Stopped);
    }

    #[test]
    fn narrow_terminal_drops_destination_then_type() {
        let (app, _rt) = app_with_tunnel();
        let wide = render(&app, 110, 20);
        assert!(wide.contains("Destination") && wide.contains("db.example:0") && wide.contains("Type"));
        let mid = render(&app, 90, 20);
        assert!(!mid.contains("Destination") && mid.contains("Type") && mid.contains("demo-host"));
        let narrow = render(&app, 70, 20);
        assert!(!narrow.contains("Type") && narrow.contains("SSH server") && narrow.contains("demo-host"));
    }

    #[test]
    fn help_shows_keepalive_settings() {
        let (mut app, _rt) = app_with_tunnel();
        app.dialog = Dialog::Help;
        let text = render(&app, 110, 40);
        assert!(text.contains("probe every 10s") && text.contains("~20s"));
    }

    #[test]
    fn table_renders_rows() {
        let mut cfg = Config::default();
        let mut t = Tunnel::blank(1);
        t.name = "demo-host".into();
        t.ssh_user = "demo".into();
        t.ssh_host = "192.0.2.10".into();
        cfg.tunnels.push(t);
        let rt = tokio::runtime::Runtime::new().unwrap();
        let (m, rx) = crate::core::manager::Manager::new(rt.handle().clone(), "true");
        let app = App::new(cfg, "/tmp/x".into(), m, rx);
        let mut term = Terminal::new(TestBackend::new(110, 16)).unwrap();
        term.draw(|f| draw(f, &app)).unwrap();
        let text: String = term.backend().buffer().content().iter().map(|c| c.symbol()).collect();
        for needle in ["demo-host", "Dynamic", "demo@192.0.2.10:22", "-:0", "Start auto tunnels", "Exit"] {
            assert!(text.contains(needle), "missing {needle}");
        }
    }
}
