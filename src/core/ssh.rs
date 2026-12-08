use super::{
    config::Settings,
    model::{Kind, Tunnel},
};

/// Bracket IPv6 literals so they can be embedded in `-L`/`-R`/`-D` specs.
fn host_part(h: &str) -> String {
    if h.contains(':') && !h.starts_with('[') {
        format!("[{h}]")
    } else {
        h.to_string()
    }
}

/// Arguments (excluding the binary) for a forward-only ssh session.
///
/// `-v` is always on: its `debug1:` lines are how the manager learns the forward
/// is really up (see `manager::ready_marker`). With `askpass` the session may
/// prompt (password / passphrase) through SSH_ASKPASS; otherwise `BatchMode`
/// makes any prompt an immediate failure.
pub fn build_args(t: &Tunnel, askpass: bool, s: &Settings) -> Vec<String> {
    let mut a: Vec<String> = ["-N", "-T", "-v"].map(String::from).into();
    // Host keys are never auto-accepted: the user confirms a new host by hand
    // first (see `manual_check_command`).
    let mut opts = vec![
        // Keep the forward in the supervised child, not a daemon or shared master.
        "ForkAfterAuthentication=no".to_string(),
        "ControlMaster=no".to_string(),
        "ControlPath=none".to_string(),
        "ExitOnForwardFailure=yes".to_string(),
        format!("ServerAliveInterval={}", s.keepalive_interval),
        format!("ServerAliveCountMax={}", s.keepalive_count),
        format!("ConnectTimeout={}", s.connect_timeout),
        "StrictHostKeyChecking=yes".to_string(),
    ];
    if askpass {
        // One password try only (lockout / fail2ban safety); keys first.
        opts.push("NumberOfPasswordPrompts=1".into());
        opts.push("PreferredAuthentications=publickey,keyboard-interactive,password".into());
    } else {
        opts.push("BatchMode=yes".into());
    }
    for o in opts {
        a.push("-o".into());
        a.push(o);
    }
    if t.ssh_port != 22 {
        a.push("-p".into());
        a.push(t.ssh_port.to_string());
    }
    if let Some(id) = &t.identity {
        a.push("-i".into());
        a.push(id.clone());
        a.push("-o".into());
        a.push("IdentitiesOnly=yes".into()); // avoid "too many authentication failures" from agents
    }
    let listen = format!("{}:{}", host_part(&t.listen_addr), t.listen_port);
    match t.kind {
        Kind::Dynamic => {
            a.push("-D".into());
            a.push(listen);
        }
        Kind::Local | Kind::Remote => {
            a.push(if t.kind == Kind::Local { "-L" } else { "-R" }.into());
            a.push(format!("{listen}:{}:{}", host_part(&t.dest_host), t.dest_port));
        }
    }
    a.push("--".into());
    a.push(if t.ssh_user.is_empty() {
        t.ssh_host.clone()
    } else {
        format!("{}@{}", t.ssh_user, t.ssh_host)
    });
    a
}

/// Quote for a POSIX shell only when needed.
fn shell_quote(s: &str) -> String {
    if !s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric() || "_-./:@%+=,~".contains(c)) {
        s.to_string()
    } else {
        format!("'{}'", s.replace('\'', r"'\''"))
    }
}

/// The command a user should run once, by hand, to verify the host key and
/// make sure login works before letting borer use the host.
pub fn manual_check_command(t: &Tunnel) -> String {
    let mut c = String::from("ssh");
    if t.ssh_port != 22 {
        c += &format!(" -p {}", t.ssh_port);
    }
    if let Some(id) = &t.identity {
        c += &format!(" -i {}", shell_quote(id));
    }
    let dest = if t.ssh_user.is_empty() { t.ssh_host.clone() } else { format!("{}@{}", t.ssh_user, t.ssh_host) };
    c + " -- " + &shell_quote(&dest) + " exit"
}

/// Command that removes a stale `known_hosts` entry (host key changed).
pub fn forget_host_command(t: &Tunnel) -> String {
    let host = if t.ssh_port == 22 { t.ssh_host.clone() } else { format!("[{}]:{}", t.ssh_host, t.ssh_port) };
    format!("ssh-keygen -R {}", shell_quote(&host))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tun(kind: Kind) -> Tunnel {
        let mut t = Tunnel::blank(1);
        t.kind = kind;
        t.listen_port = 8080;
        t.ssh_user = "demo".into();
        t.ssh_host = "192.0.2.10".into();
        t.dest_host = "198.51.100.20".into();
        t.dest_port = 8000;
        t
    }

    fn has_pair(a: &[String], flag: &str, val: &str) -> bool {
        a.windows(2).any(|w| w[0] == flag && w[1] == val)
    }

    #[test]
    fn dynamic() {
        let a = build_args(&tun(Kind::Dynamic), false, &Settings::default());
        assert!(has_pair(&a, "-D", "127.0.0.1:8080"));
        assert_eq!(&a[a.len() - 2..], ["--", "demo@192.0.2.10"]);
        assert!(a.contains(&"ExitOnForwardFailure=yes".to_string()));
        for option in ["ForkAfterAuthentication=no", "ControlMaster=no", "ControlPath=none"] {
            assert!(has_pair(&a, "-o", option));
        }
        assert!(!a.contains(&"-p".to_string()));
    }

    #[test]
    fn batch_mode_vs_askpass() {
        let batch = build_args(&tun(Kind::Dynamic), false, &Settings::default());
        assert!(batch.contains(&"BatchMode=yes".to_string()));
        let ask = build_args(&tun(Kind::Dynamic), true, &Settings::default());
        assert!(!ask.contains(&"BatchMode=yes".to_string()));
        assert!(ask.contains(&"NumberOfPasswordPrompts=1".to_string()));
    }

    #[test]
    fn local_and_remote() {
        assert!(has_pair(&build_args(&tun(Kind::Local), false, &Settings::default()), "-L", "127.0.0.1:8080:198.51.100.20:8000"));
        assert!(has_pair(&build_args(&tun(Kind::Remote), false, &Settings::default()), "-R", "127.0.0.1:8080:198.51.100.20:8000"));
    }

    #[test]
    fn port_identity_and_ipv6() {
        let mut t = tun(Kind::Local);
        t.ssh_port = 2222;
        t.identity = Some("/k".into());
        t.listen_addr = "::1".into();
        t.dest_host = "fe80::1".into();
        t.ssh_user.clear();
        let a = build_args(&t, false, &Settings::default());
        assert!(has_pair(&a, "-p", "2222"));
        assert!(has_pair(&a, "-i", "/k"));
        assert!(has_pair(&a, "-L", "[::1]:8080:[fe80::1]:8000"));
        assert_eq!(&a[a.len() - 2..], ["--", "192.0.2.10"]);
    }

    #[test]
    fn settings_flow_into_args_and_strict_host_keys() {
        let s = Settings { keepalive_interval: 5, keepalive_count: 1, connect_timeout: 3, ..Settings::default() };
        let a = build_args(&tun(Kind::Dynamic), false, &s);
        for want in ["ServerAliveInterval=5", "ServerAliveCountMax=1", "ConnectTimeout=3", "StrictHostKeyChecking=yes"] {
            assert!(a.contains(&want.to_string()), "{want}");
        }
    }

    #[test]
    fn manual_command() {
        let mut t = tun(Kind::Dynamic);
        assert_eq!(manual_check_command(&t), "ssh -- demo@192.0.2.10 exit");
        t.ssh_port = 2222;
        t.identity = Some("/home/me/my key".into());
        assert_eq!(manual_check_command(&t), "ssh -p 2222 -i '/home/me/my key' -- demo@192.0.2.10 exit");
        assert_eq!(forget_host_command(&t), "ssh-keygen -R '[192.0.2.10]:2222'");
        t.ssh_port = 22;
        assert_eq!(forget_host_command(&t), "ssh-keygen -R 192.0.2.10");
    }
}
