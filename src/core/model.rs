use serde::{Deserialize, Serialize};

pub type TunnelId = u64;

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    /// `-D` SOCKS proxy
    Dynamic,
    /// `-L` local port forward
    Local,
    /// `-R` remote port forward
    Remote,
}

impl Kind {
    pub const ALL: [Kind; 3] = [Kind::Dynamic, Kind::Local, Kind::Remote];

    pub fn label(self) -> &'static str {
        match self {
            Kind::Dynamic => "Dynamic",
            Kind::Local => "Local",
            Kind::Remote => "Remote",
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct Tunnel {
    pub id: TunnelId,
    pub name: String,
    pub kind: Kind,
    pub listen_addr: String,
    pub listen_port: u16,
    /// Destination host (unused for dynamic tunnels).
    #[serde(default)]
    pub dest_host: String,
    #[serde(default)]
    pub dest_port: u16,
    pub ssh_user: String,
    pub ssh_host: String,
    pub ssh_port: u16,
    #[serde(default)]
    pub identity: Option<String>,
    /// Route this tunnel's SSH connection through another (dynamic) tunnel.
    #[serde(default)]
    pub via: Option<TunnelId>,
    #[serde(default)]
    pub auto_start: bool,
    #[serde(default)]
    pub auto_reconnect: bool,
}

impl Tunnel {
    pub fn blank(id: TunnelId) -> Self {
        Tunnel {
            id,
            name: String::new(),
            kind: Kind::Dynamic,
            listen_addr: "127.0.0.1".into(),
            listen_port: 1080,
            dest_host: String::new(),
            dest_port: 0,
            ssh_user: String::new(),
            ssh_host: String::new(),
            ssh_port: 22,
            identity: None,
            via: None,
            auto_start: false,
            auto_reconnect: false,
        }
    }

    pub fn destination(&self) -> String {
        match self.kind {
            Kind::Dynamic => "-:0".into(),
            _ => format!("{}:{}", self.dest_host, self.dest_port),
        }
    }

    pub fn check_ssh_options(&self) -> Result<(), &'static str> {
        if self.ssh_host.trim_start().starts_with('-') {
            return Err("SSH host must not start with '-'");
        }
        if self.ssh_user.trim_start().starts_with('-') {
            return Err("SSH user must not start with '-'");
        }
        Ok(())
    }

    pub fn ssh_server(&self) -> String {
        if self.ssh_user.is_empty() {
            format!("{}:{}", self.ssh_host, self.ssh_port)
        } else {
            format!("{}@{}:{}", self.ssh_user, self.ssh_host, self.ssh_port)
        }
    }
}
