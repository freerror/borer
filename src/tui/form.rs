use crate::core::model::{Kind, Tunnel, TunnelId};
use ratatui::crossterm::event::{Event, KeyCode, KeyEvent};
use tui_input::{Input, backend::crossterm::EventHandler};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Field {
    Name,
    Kind,
    ListenAddr,
    ListenPort,
    DestHost,
    DestPort,
    SshUser,
    SshHost,
    SshPort,
    Identity,
    Via,
    AutoStart,
    AutoReconnect,
}

impl Field {
    pub const ALL: [Field; 13] = [
        Field::Name,
        Field::Kind,
        Field::ListenAddr,
        Field::ListenPort,
        Field::DestHost,
        Field::DestPort,
        Field::SshUser,
        Field::SshHost,
        Field::SshPort,
        Field::Identity,
        Field::Via,
        Field::AutoStart,
        Field::AutoReconnect,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Field::Name => "Name",
            Field::Kind => "Type",
            Field::ListenAddr => "Listen address",
            Field::ListenPort => "Listen port",
            Field::DestHost => "Destination host",
            Field::DestPort => "Destination port",
            Field::SshUser => "SSH user",
            Field::SshHost => "SSH host",
            Field::SshPort => "SSH port",
            Field::Identity => "Identity file",
            Field::Via => "Via tunnel",
            Field::AutoStart => "Auto-start",
            Field::AutoReconnect => "Auto-reconnect",
        }
    }

    fn is_text(self) -> bool {
        !matches!(
            self,
            Field::Kind | Field::Via | Field::AutoStart | Field::AutoReconnect
        )
    }
}

/// Editable copy of a tunnel, backing the New/Edit dialog.
pub struct Form {
    pub id: TunnelId,
    pub is_new: bool,
    pub selected: usize,
    pub kind: Kind,
    pub auto_start: bool,
    pub auto_reconnect: bool,
    /// Candidate "via" tunnels: (id, name). Only dynamic tunnels qualify.
    pub via_options: Vec<(TunnelId, String)>,
    pub via: Option<TunnelId>,
    pub error: Option<String>,
    inputs: Vec<Input>, // indexed like Field::ALL (non-text slots stay empty)
}

impl Form {
    pub fn new(t: &Tunnel, is_new: bool, others: &[Tunnel]) -> Self {
        let mut inputs = vec![Input::default(); Field::ALL.len()];
        let mut set = |f: Field, v: String| {
            let i = Field::ALL.iter().position(|x| *x == f).unwrap();
            inputs[i] = Input::new(v);
        };
        set(Field::Name, t.name.clone());
        set(Field::ListenAddr, t.listen_addr.clone());
        set(Field::ListenPort, t.listen_port.to_string());
        set(Field::DestHost, t.dest_host.clone());
        set(Field::DestPort, t.dest_port.to_string());
        set(Field::SshUser, t.ssh_user.clone());
        set(Field::SshHost, t.ssh_host.clone());
        set(Field::SshPort, t.ssh_port.to_string());
        set(Field::Identity, t.identity.clone().unwrap_or_default());
        Form {
            id: t.id,
            is_new,
            selected: 0,
            kind: t.kind,
            auto_start: t.auto_start,
            auto_reconnect: t.auto_reconnect,
            via_options: others
                .iter()
                .filter(|o| o.kind == Kind::Dynamic && o.id != t.id)
                .map(|o| (o.id, o.name.clone()))
                .collect(),
            via: t.via,
            error: None,
            inputs,
        }
    }

    pub fn field(&self) -> Field {
        Field::ALL[self.selected]
    }

    pub fn input(&self, f: Field) -> &Input {
        &self.inputs[Field::ALL.iter().position(|x| *x == f).unwrap()]
    }

    /// Fields visible for the current kind (destination only for Local/Remote).
    pub fn visible(&self) -> Vec<Field> {
        Field::ALL
            .iter()
            .copied()
            .filter(|f| {
                self.kind != Kind::Dynamic || !matches!(f, Field::DestHost | Field::DestPort)
            })
            .collect()
    }

    pub fn display_value(&self, f: Field) -> String {
        match f {
            Field::Kind => self.kind.label().into(),
            Field::Via => match self.via {
                None => "(direct)".into(),
                Some(id) => self
                    .via_options
                    .iter()
                    .find(|(i, _)| *i == id)
                    .map_or("(missing)".into(), |(_, n)| n.clone()),
            },
            Field::AutoStart => checkbox(self.auto_start),
            Field::AutoReconnect => checkbox(self.auto_reconnect),
            _ => self.input(f).value().to_string(),
        }
    }

    fn move_selection(&mut self, delta: isize) {
        let vis = self.visible();
        let pos = vis.iter().position(|f| *f == self.field()).unwrap_or(0) as isize;
        let n = vis.len() as isize;
        let next = (pos + delta).rem_euclid(n) as usize;
        self.selected = Field::ALL.iter().position(|f| *f == vis[next]).unwrap();
    }

    fn cycle(&mut self, dir: isize) {
        match self.field() {
            Field::Kind => {
                let i = Kind::ALL.iter().position(|k| *k == self.kind).unwrap() as isize;
                self.kind = Kind::ALL[(i + dir).rem_euclid(3) as usize];
            }
            Field::Via => {
                // options: None, then each candidate
                let n = self.via_options.len() as isize + 1;
                let cur = self
                    .via
                    .and_then(|id| self.via_options.iter().position(|(i, _)| *i == id))
                    .map_or(0, |p| p as isize + 1);
                let next = (cur + dir).rem_euclid(n);
                self.via = (next > 0).then(|| self.via_options[next as usize - 1].0);
            }
            Field::AutoStart => self.auto_start = !self.auto_start,
            Field::AutoReconnect => self.auto_reconnect = !self.auto_reconnect,
            _ => {}
        }
    }

    /// Handle a key. Returns true if the form should be submitted.
    pub fn handle_key(&mut self, key: KeyEvent) -> bool {
        match key.code {
            KeyCode::Enter => return true,
            KeyCode::Tab | KeyCode::Down => self.move_selection(1),
            KeyCode::BackTab | KeyCode::Up => self.move_selection(-1),
            _ if !self.field().is_text() => match key.code {
                KeyCode::Left => self.cycle(-1),
                KeyCode::Right | KeyCode::Char(' ') => self.cycle(1),
                _ => {}
            },
            _ => {
                let i = self.selected;
                self.inputs[i].handle_event(&Event::Key(key));
            }
        }
        false
    }

    pub fn build(&self) -> Result<Tunnel, String> {
        let text = |f: Field| self.input(f).value().trim().to_string();
        let port = |f: Field| -> Result<u16, String> {
            text(f)
                .parse::<u16>()
                .map_err(|_| format!("{} must be a number 0-65535", f.label()))
        };
        let mut t = Tunnel::blank(self.id);
        t.name = text(Field::Name);
        if t.name.is_empty() {
            return Err("Name is required".into());
        }
        t.kind = self.kind;
        t.listen_addr = text(Field::ListenAddr);
        if t.listen_addr.is_empty() {
            return Err("Listen address is required".into());
        }
        t.listen_port = port(Field::ListenPort)?;
        if self.kind != Kind::Dynamic {
            t.dest_host = text(Field::DestHost);
            if t.dest_host.is_empty() {
                return Err("Destination host is required".into());
            }
            t.dest_port = port(Field::DestPort)?;
        }
        t.ssh_user = text(Field::SshUser);
        t.ssh_host = text(Field::SshHost);
        if t.ssh_host.is_empty() {
            return Err("SSH host is required".into());
        }
        t.check_ssh_options()?;
        t.ssh_port = port(Field::SshPort)?;
        let id = text(Field::Identity);
        t.identity = (!id.is_empty()).then_some(id);
        t.via = self.via;
        t.auto_start = self.auto_start;
        t.auto_reconnect = self.auto_reconnect;
        Ok(t)
    }
}

fn checkbox(on: bool) -> String {
    if on { "[x]" } else { "[ ]" }.into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn build_validates() {
        let mut f = Form::new(&Tunnel::blank(1), true, &[]);
        assert!(f.build().is_err()); // name missing
        f.inputs[0] = Input::new("x".into());
        assert!(f.build().is_err()); // ssh host missing
        let host = Field::ALL.iter().position(|x| *x == Field::SshHost).unwrap();
        f.inputs[host] = Input::new("h".into());
        let t = f.build().unwrap();
        assert_eq!((t.name.as_str(), t.ssh_host.as_str()), ("x", "h"));
    }

    #[test]
    fn rejects_option_like_ssh_fields() {
        let mut t = Tunnel::blank(1);
        t.name = "test".into();
        for (user, host, field) in [("", " -v", "SSH host"), ("-q", "host", "SSH user")] {
            t.ssh_user = user.into();
            t.ssh_host = host.into();
            let err = Form::new(&t, true, &[]).build().unwrap_err();
            assert!(err.contains(field), "{err}");
        }
    }

    #[test]
    fn dynamic_hides_destination() {
        let f = Form::new(&Tunnel::blank(1), true, &[]);
        assert!(!f.visible().contains(&Field::DestHost));
    }
}
