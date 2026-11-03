use super::model::{Tunnel, TunnelId};
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// Global knobs, all optional in `tunnels.toml` (`[settings]`).
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(default)]
pub struct Settings {
    /// `ServerAliveInterval`: seconds between keep-alive probes.
    pub keepalive_interval: u32,
    /// `ServerAliveCountMax`: unanswered probes before ssh gives up
    /// (dead link noticed after roughly interval x count seconds).
    pub keepalive_count: u32,
    /// `ConnectTimeout` in seconds.
    pub connect_timeout: u32,
    pub backoff_base_secs: u64,
    pub backoff_cap_secs: u64,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            keepalive_interval: 10,
            keepalive_count: 2,
            connect_timeout: 10,
            backoff_base_secs: 1,
            backoff_cap_secs: 60,
        }
    }
}

#[derive(Serialize, Deserialize, Default, Debug, PartialEq)]
pub struct Config {
    #[serde(default)]
    pub settings: Settings,
    #[serde(default, rename = "tunnel")]
    pub tunnels: Vec<Tunnel>,
}

impl Config {
    pub fn default_path() -> Result<PathBuf> {
        let dirs = directories::ProjectDirs::from("", "", "bore")
            .context("cannot determine config directory")?;
        Ok(dirs.config_dir().join("tunnels.toml"))
    }

    pub fn load(path: &Path) -> Result<Self> {
        match std::fs::read_to_string(path) {
            Ok(s) => toml::from_str(&s).with_context(|| format!("parsing {}", path.display())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
        }
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        if path.exists() {
            // One-deep backup so a bad save never costs the user their tunnel list.
            let _ = std::fs::copy(path, path.with_extension("toml.bak"));
        }
        let tmp = path.with_extension("toml.tmp");
        std::fs::write(&tmp, toml::to_string_pretty(self)?)?;
        std::fs::rename(&tmp, path)?;
        Ok(())
    }

    pub fn next_id(&self) -> TunnelId {
        self.tunnels.iter().map(|t| t.id).max().map_or(1, |m| m + 1)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::model::Kind;

    #[test]
    fn round_trip() {
        let mut a = Tunnel::blank(1);
        a.name = "web".into();
        a.kind = Kind::Local;
        a.dest_host = "192.0.2.10".into();
        a.dest_port = 80;
        a.via = Some(2);
        a.auto_start = true;
        let cfg = Config { settings: Settings::default(), tunnels: vec![a, Tunnel::blank(2)] };
        let dir = std::env::temp_dir().join(format!("bore-test-{}", std::process::id()));
        let path = dir.join("tunnels.toml");
        cfg.save(&path).unwrap();
        assert_eq!(Config::load(&path).unwrap(), cfg);
        assert_eq!(cfg.next_id(), 3);
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn settings_default_when_absent_and_partial_override() {
        let cfg: Config = toml::from_str("").unwrap();
        assert_eq!(cfg.settings, Settings::default());
        let cfg: Config = toml::from_str("[settings]\nkeepalive_count = 5\n").unwrap();
        assert_eq!(cfg.settings.keepalive_count, 5);
        assert_eq!(cfg.settings.keepalive_interval, 10);
    }

    #[test]
    fn save_keeps_backup_and_parse_error_is_reported() {
        let dir = std::env::temp_dir().join(format!("bore-bak-{}", std::process::id()));
        let path = dir.join("tunnels.toml");
        let mut cfg = Config::default();
        cfg.save(&path).unwrap();
        cfg.tunnels.push(Tunnel::blank(1));
        cfg.save(&path).unwrap();
        let bak = Config::load(&path.with_extension("toml.bak")).unwrap();
        assert!(bak.tunnels.is_empty(), "backup holds the previous version");
        std::fs::write(&path, "this is [not toml").unwrap();
        let err = format!("{:#}", Config::load(&path).unwrap_err());
        assert!(err.contains("tunnels.toml"), "{err}");
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn missing_file_is_empty() {
        let cfg = Config::load(Path::new("/nonexistent/bore/x.toml")).unwrap();
        assert!(cfg.tunnels.is_empty());
    }
}
