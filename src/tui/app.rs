use super::form::Form;
use crate::core::{
    classify::FailKind,
    askpass::SecretRequest,
    ssh,
    config::Config,
    manager::{Event, Manager, TunnelState},
    model::*,
};
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    time::{Duration, Instant},
    path::PathBuf,
};
use ratatui::crossterm::event::Event as CtEvent;
use tokio::sync::mpsc::UnboundedReceiver;
use tui_input::{Input, backend::crossterm::EventHandler};

const LOG_LINES: usize = 200;
const START_INTERVAL: Duration = Duration::from_secs(3);

#[derive(PartialEq, Eq, Clone, Copy)]
pub enum Focus {
    Table,
    Buttons,
}

pub const BUTTONS: [&str; 4] = ["New SSH tunnel", "Start auto tunnels", "Stop all tunnels", "Exit"];

pub struct SecretDialog {
    pub req: SecretRequest,
    pub tunnel: String,
    pub input: Input,
}

/// Text for the "confirm this host by hand first" popup.
pub struct HostKeyHelp {
    pub title: String,
    pub body: String,
    /// What the `c` key copies to the clipboard.
    pub copy: String,
}

impl HostKeyHelp {
    pub fn new(t: &Tunnel, kind: Option<FailKind>) -> Self {
        let check = ssh::manual_check_command(t);
        let (title, body, copy) = match kind {
            Some(FailKind::HostKeyChanged) => {
                let forget = ssh::forget_host_command(t);
                (
                    format!("Host key CHANGED - {}", t.name),
                    format!(
                        "The key for {} is different from the one on record. That can be a\nreinstall - or someone intercepting the connection. Check with the\nserver's admin BEFORE continuing.\n\nIf it is legitimate, remove the old entry:\n\n  {forget}\n\nthen confirm the new key by hand:\n\n  {check}\n\nanswer 'yes' only if the fingerprint matches, then press 's' here.",
                        t.ssh_host
                    ),
                    forget,
                )
            }
            Some(_) => (
                format!("Unknown host - {}", t.name),
                format!(
                    "{} is not in known_hosts yet, and borer never trusts a new host on\nits own. Run this once in a terminal:\n\n  {check}\n\nCheck the fingerprint against what the server's admin gave you,\nanswer 'yes', then press 's' here.",
                    t.ssh_host
                ),
                check,
            ),
            None => (
                format!("Test the connection first - {}", t.name),
                format!(
                    "Before starting this tunnel, confirm the connection by hand so you\ncan verify the host key and make sure login works. Run:\n\n  {check}\n\nAnswer 'yes' if the fingerprint is the one you expect, then press 's'\non the tunnel here."
                ),
                check,
            ),
        };
        HostKeyHelp { title, body, copy }
    }
}

/// Things that want a dialog; shown one at a time and never over another dialog.
pub enum Queued {
    Secret(SecretRequest),
    Decision(TunnelId),
    HostKey(Box<HostKeyHelp>),
}

pub enum Dialog {
    None,
    Decision(TunnelId),
    HostKey(Box<HostKeyHelp>),
    ConfirmRestart(TunnelId),
    Secret(Box<SecretDialog>),
    Edit(Box<Form>),
    ConfirmDelete(TunnelId),
    Help,
    Alert(String),
}

pub struct App {
    pub config: Config,
    pub path: PathBuf,
    pub selected: usize,
    pub table_offset: std::cell::Cell<usize>,
    pub button: usize,
    pub focus: Focus,
    pub dialog: Dialog,
    pub states: HashMap<TunnelId, TunnelState>,
    pub logs: HashMap<TunnelId, VecDeque<String>>,
    pub show_log: bool,
    queue: VecDeque<Queued>,
    pending_starts: HashSet<TunnelId>,
    next_start: Instant,
    manager: Manager,
    events: UnboundedReceiver<Event>,
    pub status: String,
    pub quit: bool,
}

impl App {
    pub fn new(
        config: Config,
        path: PathBuf,
        manager: Manager,
        events: UnboundedReceiver<Event>,
    ) -> Self {
        App {
            config,
            path,
            selected: 0,
            table_offset: Default::default(),
            button: 0,
            focus: Focus::Table,
            dialog: Dialog::None,
            states: HashMap::new(),
            logs: HashMap::new(),
            show_log: false,
            queue: VecDeque::new(),
            pending_starts: HashSet::new(),
            next_start: Instant::now(),
            manager,
            events,
            status: "Press ? for help".into(),
            quit: false,
        }
    }

    pub fn current(&self) -> Option<&Tunnel> {
        self.config.tunnels.get(self.selected)
    }

    fn save(&mut self) {
        if let Err(e) = self.config.save(&self.path) {
            self.dialog = Dialog::Alert(format!("Failed to save config: {e:#}"));
        }
    }

    fn clamp(&mut self) {
        self.selected = self.selected.min(self.config.tunnels.len().saturating_sub(1));
    }

    fn open_new(&mut self) {
        let t = Tunnel::blank(self.config.next_id());
        self.dialog = Dialog::Edit(Box::new(Form::new(&t, true, &self.config.tunnels)));
    }

    fn open_edit(&mut self) {
        if let Some(t) = self.current() {
            let form = Form::new(t, false, &self.config.tunnels);
            self.dialog = Dialog::Edit(Box::new(form));
        }
    }

    pub fn state(&self, id: TunnelId) -> TunnelState {
        self.states.get(&id).cloned().unwrap_or_default()
    }

    fn start(&mut self, t: &Tunnel) {
        self.pending_starts.remove(&t.id);
        self.states.insert(t.id, TunnelState::Starting);
        self.logs.remove(&t.id);
        self.manager.start(t);
    }

    /// Start inactive tunnels flagged for auto-start.
    pub fn autostart(&mut self) {
        for t in &self.config.tunnels {
            if t.auto_start && !self.state(t.id).is_active() {
                self.pending_starts.insert(t.id);
            }
        }
        self.advance_autostart(Instant::now());
    }

    fn advance_autostart(&mut self, now: Instant) {
        if self.pending_starts.is_empty() || now < self.next_start {
            return;
        }
        // Resolve IDs in the current saved order so moves and edits also apply while queued.
        for t in &self.config.tunnels {
            if self.pending_starts.remove(&t.id) && t.auto_start && !self.state(t.id).is_active() {
                let t = t.clone();
                self.start(&t);
                self.next_start = now + START_INTERVAL;
                break;
            }
        }
    }

    fn stop(&mut self, id: TunnelId) {
        self.pending_starts.remove(&id);
        // Cancel prompts belonging to this tunnel; ssh is about to be killed anyway.
        self.queue.retain(|q| match q {
            Queued::Secret(r) if r.id == id => {
                r.answer(None);
                false
            }
            Queued::Decision(d) => *d != id,
            _ => true,
        });
        self.manager.stop(id);
        self.states.insert(id, TunnelState::Stopped);
    }

    fn toggle_run(&mut self) {
        if let Some(t) = self.current().cloned() {
            if self.state(t.id).is_active() {
                self.stop(t.id);
            } else {
                self.start(&t);
            }
        }
    }

    fn stop_all(&mut self) {
        self.pending_starts.clear();
        self.next_start = Instant::now();
        for t in self.config.tunnels.clone() {
            if self.state(t.id).is_active() {
                self.stop(t.id);
            }
        }
    }

    /// Apply pending events from the tunnel manager. Called every tick.
    pub fn poll_events(&mut self) {
        while let Ok(ev) = self.events.try_recv() {
            match ev {
                Event::State { id, state } => {
                    let prev = self.states.insert(id, state.clone());
                    if prev.as_ref() != Some(&state) {
                        match &state {
                            TunnelState::NeedsDecision { .. } => self.queue.push_back(Queued::Decision(id)),
                            TunnelState::Failed { kind: k @ (FailKind::HostKeyUnknown | FailKind::HostKeyChanged), .. } => {
                                if let Some(t) = self.config.tunnels.iter().find(|t| t.id == id) {
                                    self.queue.push_back(Queued::HostKey(Box::new(HostKeyHelp::new(t, Some(*k)))));
                                }
                            }
                            _ => {}
                        }
                    }
                }
                Event::Log { id, line } => {
                    let buf = self.logs.entry(id).or_default();
                    if buf.len() == LOG_LINES {
                        buf.pop_front();
                    }
                    buf.push_back(line);
                }
                Event::Secret(req) => self.queue.push_back(Queued::Secret(req)),
            }
        }
        self.advance_autostart(Instant::now());
        // One dialog at a time, and never on top of another one.
        while matches!(self.dialog, Dialog::None)
            && let Some(q) = self.queue.pop_front()
        {
            self.dialog = match q {
                Queued::Secret(req) => {
                    let tunnel = self.tunnel_name(req.id);
                    Dialog::Secret(Box::new(SecretDialog { req, tunnel, input: Input::default() }))
                }
                Queued::Decision(id) if matches!(self.state(id), TunnelState::NeedsDecision { .. }) => {
                    Dialog::Decision(id)
                }
                Queued::Decision(_) => Dialog::None, // resolved in the meantime
                Queued::HostKey(h) => Dialog::HostKey(h),
            };
        }
    }

    pub fn tunnel_name(&self, id: TunnelId) -> String {
        self.config.tunnels.iter().find(|t| t.id == id).map_or_else(|| "?".into(), |t| t.name.clone())
    }

    /// Stop all tunnels and wait for the ssh processes to exit.
    pub fn shutdown(&mut self) {
        self.manager.shutdown(std::time::Duration::from_secs(3));
    }

    pub(super) fn activate_button(&mut self) {
        match self.button {
            0 => self.open_new(),
            1 => self.autostart(),
            2 => self.stop_all(),
            _ => self.quit = true,
        }
    }

    pub fn on_key(&mut self, key: KeyEvent) {
        if key.kind != KeyEventKind::Press {
            return;
        }
        if key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL) {
            self.quit = true;
            return;
        }
        match std::mem::replace(&mut self.dialog, Dialog::None) {
            Dialog::None => self.on_key_main(key),
            Dialog::Edit(form) => self.on_key_edit(form, key),
            Dialog::ConfirmDelete(id) => match key.code {
                KeyCode::Char('y') | KeyCode::Enter => {
                    self.stop(id);
                    self.states.remove(&id);
                    self.config.tunnels.retain(|t| t.id != id);
                    // Drop dangling "via" references.
                    for t in &mut self.config.tunnels {
                        if t.via == Some(id) {
                            t.via = None;
                        }
                    }
                    self.clamp();
                    self.save();
                }
                KeyCode::Char('n') | KeyCode::Esc => {}
                _ => self.dialog = Dialog::ConfirmDelete(id),
            },
            Dialog::Secret(mut d) => match key.code {
                KeyCode::Enter => d.req.answer(Some(d.input.value().to_string())),
                KeyCode::Esc => d.req.answer(None),
                _ => {
                    d.input.handle_event(&CtEvent::Key(key));
                    self.dialog = Dialog::Secret(d);
                }
            },
            Dialog::Decision(id) => match key.code {
                KeyCode::Char('r') => {
                    self.manager.retry(id);
                    self.states.insert(id, TunnelState::Starting);
                }
                KeyCode::Char('s') => self.stop(id),
                KeyCode::Char('l') => {
                    self.show_log = true;
                    if let Some(i) = self.config.tunnels.iter().position(|t| t.id == id) {
                        self.selected = i;
                    }
                }
                KeyCode::Esc => {} // decide later; the tunnel stays parked
                _ => self.dialog = Dialog::Decision(id),
            },
            Dialog::HostKey(h) => match key.code {
                KeyCode::Char('c') => {
                    self.status = match copy_to_clipboard(&h.copy) {
                        Ok(()) => "Copied command (needs a terminal with OSC 52 support)".into(),
                        Err(e) => format!("Copy failed: {e}"),
                    };
                    self.dialog = Dialog::HostKey(h);
                }
                KeyCode::Enter | KeyCode::Esc => {}
                _ => self.dialog = Dialog::HostKey(h),
            },
            Dialog::ConfirmRestart(id) => match key.code {
                KeyCode::Char('y') | KeyCode::Enter => {
                    if let Some(t) = self.config.tunnels.iter().find(|t| t.id == id).cloned() {
                        self.stop(id);
                        self.start(&t);
                    }
                }
                KeyCode::Char('n') | KeyCode::Esc => self.status = "Restart the tunnel to apply changes".into(),
                _ => self.dialog = Dialog::ConfirmRestart(id),
            },
            Dialog::Help | Dialog::Alert(_) => {} // any key dismisses
        }
    }

    fn on_key_edit(&mut self, mut form: Box<Form>, key: KeyEvent) {
        if key.code == KeyCode::Esc {
            return;
        }
        if form.handle_key(key) {
            match form.build() {
                Ok(t) => {
                    let id = t.id;
                    match self.config.tunnels.iter().position(|x| x.id == t.id) {
                        Some(i) => self.config.tunnels[i] = t,
                        None => {
                            self.config.tunnels.push(t);
                            self.selected = self.config.tunnels.len() - 1;
                        }
                    }
                    self.save();
                    if form.is_new {
                        if let Some(t) = self.config.tunnels.iter().find(|t| t.id == id) {
                            self.queue.push_back(Queued::HostKey(Box::new(HostKeyHelp::new(t, None))));
                        }
                    } else if self.state(id).is_active() {
                        self.dialog = Dialog::ConfirmRestart(id);
                    }
                    return;
                }
                Err(e) => form.error = Some(e),
            }
        } else {
            form.error = None;
        }
        self.dialog = Dialog::Edit(form);
    }

    fn on_key_main(&mut self, key: KeyEvent) {
        let n = self.config.tunnels.len();
        match key.code {
            KeyCode::Char('q') => self.quit = true,
            KeyCode::Char('?') => self.dialog = Dialog::Help,
            KeyCode::Tab | KeyCode::BackTab => {
                self.focus = match self.focus {
                    Focus::Table => Focus::Buttons,
                    Focus::Buttons => Focus::Table,
                }
            }
            KeyCode::Char('n') => self.open_new(),
            KeyCode::Char('l') if self.focus == Focus::Table => self.show_log = !self.show_log,
            _ if self.focus == Focus::Buttons => match key.code {
                KeyCode::Left | KeyCode::Char('h') => self.button = self.button.saturating_sub(1),
                KeyCode::Right | KeyCode::Char('l') => {
                    self.button = (self.button + 1).min(BUTTONS.len() - 1)
                }
                KeyCode::Enter => self.activate_button(),
                KeyCode::Esc | KeyCode::Up => self.focus = Focus::Table,
                _ => {}
            },
            KeyCode::Char('K') | KeyCode::Char('J') if n > 0 => {
                let dest = if key.code == KeyCode::Char('K') {
                    self.selected.saturating_sub(1)
                } else {
                    (self.selected + 1).min(n - 1)
                };
                if dest != self.selected {
                    self.config.tunnels.swap(self.selected, dest);
                    self.selected = dest;
                    self.save();
                }
            }
            KeyCode::Up | KeyCode::Char('k') => self.selected = self.selected.saturating_sub(1),
            KeyCode::Down | KeyCode::Char('j') if n > 0 => {
                self.selected = (self.selected + 1).min(n - 1)
            }
            KeyCode::Enter if self.current().is_some_and(|t| matches!(self.state(t.id), TunnelState::NeedsDecision { .. })) => {
                self.dialog = Dialog::Decision(self.config.tunnels[self.selected].id);
            }
            KeyCode::Enter | KeyCode::Char('e') => self.open_edit(),
            KeyCode::Char('D') => {
                if let Some(mut copy) = self.current().cloned() {
                    copy.id = self.config.next_id();
                    copy.name.push_str(" (copy)");
                    self.dialog = Dialog::Edit(Box::new(Form::new(&copy, true, &self.config.tunnels)));
                }
            }
            KeyCode::Char('d') => {
                if let Some(t) = self.current() {
                    self.dialog = Dialog::ConfirmDelete(t.id);
                }
            }
            KeyCode::Char('s') | KeyCode::Char(' ') => self.toggle_run(),
            KeyCode::Char('a') | KeyCode::Char('r') => {
                let auto_start = key.code == KeyCode::Char('a');
                if let Some(t) = self.config.tunnels.get_mut(self.selected) {
                    if auto_start {
                        t.auto_start = !t.auto_start;
                    } else {
                        t.auto_reconnect = !t.auto_reconnect;
                    }
                    self.save();
                }
            }
            _ => {}
        }
    }
}

/// Copy via the OSC 52 terminal escape (works over ssh/WSL in most modern terminals).
fn copy_to_clipboard(text: &str) -> std::io::Result<()> {
    use base64::Engine;
    use std::io::Write;
    let b64 = base64::engine::general_purpose::STANDARD.encode(text);
    let mut out = std::io::stdout();
    write!(out, "\x1b]52;c;{b64}\x07")?;
    out.flush()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn app() -> (App, tokio::runtime::Runtime) {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let (m, rx) = Manager::new(rt.handle().clone(), "true");
        let mut cfg = Config::default();
        cfg.tunnels.push(Tunnel::blank(1));
        cfg.tunnels.push(Tunnel::blank(2));
        let path = std::env::temp_dir().join(format!("borer-app-{}.toml", std::process::id()));
        (App::new(cfg, path, m, rx), rt)
    }

    fn press(a: &mut App, c: KeyCode) {
        a.on_key(KeyEvent::new(c, KeyModifiers::NONE));
    }

    #[test]
    fn delete_flow_and_via_cleanup() {
        let (mut a, _rt) = app();
        a.config.tunnels[1].via = Some(1);
        press(&mut a, KeyCode::Char('d'));
        assert!(matches!(a.dialog, Dialog::ConfirmDelete(1)));
        press(&mut a, KeyCode::Char('y'));
        assert_eq!(a.config.tunnels.len(), 1);
        assert_eq!(a.config.tunnels[0].via, None);
        std::fs::remove_file(&a.path).ok();
    }

    #[test]
    fn duplicate_is_a_new_entry_only_after_save() {
        let (mut a, _rt) = app();
        a.path.set_file_name(format!("borer-duplicate-{}.toml", std::process::id()));
        a.selected = 1;
        let source = &mut a.config.tunnels[1];
        source.name = "web".into();
        source.ssh_host = "example.org".into();
        source.listen_port = 9123;
        press(&mut a, KeyCode::Char('D'));
        press(&mut a, KeyCode::Esc);
        assert_eq!(a.config.tunnels.len(), 2);
        press(&mut a, KeyCode::Char('D'));
        press(&mut a, KeyCode::Enter);
        let saved = Config::load(&a.path).unwrap();
        assert_eq!(saved.tunnels.len(), 3);
        assert_eq!(saved.tunnels[1].name, "web");
        let copy = &saved.tunnels[a.selected];
        assert_eq!(copy.id, 3);
        assert_eq!(copy.name, "web (copy)");
        assert_eq!(copy.ssh_host, "example.org");
        assert_eq!(copy.listen_port, 9123);
        std::fs::remove_file(&a.path).unwrap();
    }

    #[test]
    fn new_tunnel_queues_manual_check_popup() {
        let (mut a, _rt) = app();
        press(&mut a, KeyCode::Char('n'));
        for c in "web".chars() {
            press(&mut a, KeyCode::Char(c));
        }
        for _ in 0..5 {
            press(&mut a, KeyCode::Tab); // Name -> ... -> SSH host
        }
        for c in "example.org".chars() {
            press(&mut a, KeyCode::Char(c));
        }
        press(&mut a, KeyCode::Enter);
        a.poll_events();
        match &a.dialog {
            Dialog::HostKey(h) => assert!(h.copy.ends_with("example.org exit"), "{}", h.copy),
            _ => panic!("expected the host-key help popup"),
        }
        std::fs::remove_file(&a.path).ok();
    }

    #[test]
    fn decision_dialog_stop_and_retry() {
        let (mut a, _rt) = app();
        let state = TunnelState::NeedsDecision { kind: FailKind::Other, msg: "?".into() };
        a.states.insert(1, state);
        a.queue.push_back(Queued::Decision(1));
        a.poll_events();
        assert!(matches!(a.dialog, Dialog::Decision(1)));
        press(&mut a, KeyCode::Char('x')); // unrelated key keeps it open
        assert!(matches!(a.dialog, Dialog::Decision(1)));
        press(&mut a, KeyCode::Char('s'));
        assert!(matches!(a.dialog, Dialog::None));
        assert_eq!(a.state(1), TunnelState::Stopped);
    }

    #[test]
    fn edit_of_running_tunnel_offers_restart() {
        let (mut a, _rt) = app();
        a.config.tunnels[0].name = "x".into();
        a.config.tunnels[0].ssh_host = "h".into();
        press(&mut a, KeyCode::Char('s')); // now Starting (active)
        press(&mut a, KeyCode::Enter); // edit
        press(&mut a, KeyCode::Enter); // submit unchanged, valid
        assert!(matches!(a.dialog, Dialog::ConfirmRestart(1)));
        press(&mut a, KeyCode::Char('n'));
        assert!(matches!(a.dialog, Dialog::None));
        assert!(a.status.contains("Restart"));
        std::fs::remove_file(&a.path).ok();
        a.shutdown();
    }

    #[test]
    fn bulk_start_uses_saved_order_and_spaces_launches() {
        let (mut a, _rt) = app();
        a.path.set_file_name(format!("borer-order-{}.toml", std::process::id()));
        a.config.tunnels.push(Tunnel::blank(3));
        for t in &mut a.config.tunnels {
            t.auto_start = true;
            t.listen_port = 0;
        }
        press(&mut a, KeyCode::Char('J'));
        assert_eq!(a.current().unwrap().id, 1);
        let saved = Config::load(&a.path).unwrap();
        assert_eq!(saved.tunnels.iter().map(|t| t.id).collect::<Vec<_>>(), [2, 1, 3]);
        std::fs::remove_file(&a.path).unwrap();

        a.autostart();
        assert!(a.state(2).is_active());
        let due = a.next_start;
        a.advance_autostart(due - Duration::from_millis(1));
        assert_eq!(a.state(1), TunnelState::Stopped);
        a.advance_autostart(due);
        assert!(a.state(1).is_active());
        assert_eq!(a.state(3), TunnelState::Stopped);
        a.stop_all();
        a.advance_autostart(due + START_INTERVAL);
        assert_eq!(a.state(3), TunnelState::Stopped);
        a.shutdown();
    }

    #[test]
    fn start_button_respects_auto_start_but_stop_all_includes_manual_tunnels() {
        let (mut a, _rt) = app();
        press(&mut a, KeyCode::Char('s'));
        assert!(a.state(1).is_active());
        press(&mut a, KeyCode::Char('s'));
        assert_eq!(a.state(1), TunnelState::Stopped);
        a.config.tunnels[1].auto_start = true;
        press(&mut a, KeyCode::Tab);
        press(&mut a, KeyCode::Right);
        press(&mut a, KeyCode::Enter);
        assert_eq!(a.state(1), TunnelState::Stopped);
        assert!(a.state(2).is_active());

        press(&mut a, KeyCode::Tab);
        press(&mut a, KeyCode::Char('s')); // manually start tunnel 1
        assert!(a.state(1).is_active());
        press(&mut a, KeyCode::Tab);
        press(&mut a, KeyCode::Right);
        press(&mut a, KeyCode::Enter);
        assert!(!a.state(1).is_active() && !a.state(2).is_active());
        a.shutdown();
    }
}
