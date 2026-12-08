use super::model::{Tunnel, TunnelId};
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, DirBuilder, Permissions},
    io::{self, Write},
    os::unix::fs::{DirBuilderExt, PermissionsExt},
    path::{Path, PathBuf},
};
use tempfile::NamedTempFile;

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

fn private_config_dir(dir: &Path) -> io::Result<()> {
    DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
    // Older releases created this application-owned directory with the user's umask.
    fs::set_permissions(dir, Permissions::from_mode(0o700))
}

fn replace_private(path: &Path, dir: &Path, contents: &[u8]) -> Result<()> {
    // NamedTempFile creates a new file at 0600 (or narrower), before any data is written.
    let mut tmp = NamedTempFile::new_in(dir)?;
    tmp.as_file().set_permissions(Permissions::from_mode(0o600))?;
    tmp.write_all(contents)?;
    tmp.persist(path)?;
    Ok(())
}

impl Config {
    pub fn default_path() -> Result<PathBuf> {
        let dirs = directories::ProjectDirs::from("", "", "borer")
            .context("cannot determine config directory")?;
        private_config_dir(dirs.config_dir())?;
        Ok(dirs.config_dir().join("tunnels.toml"))
    }

    pub fn load(path: &Path) -> Result<Self> {
        match std::fs::read_to_string(path) {
            Ok(s) => {
                let config: Self = toml::from_str(&s).with_context(|| format!("parsing {}", path.display()))?;
                for t in &config.tunnels {
                    if let Err(reason) = t.check_ssh_options() {
                        anyhow::bail!("{}: tunnel {}: {reason}", path.display(), t.id);
                    }
                }
                Ok(config)
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
        }
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        let contents = toml::to_string_pretty(self)?;
        let dir = path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
        // An existing BORER_CONFIG parent may be shared: never chmod it.
        DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
        match fs::read(path) {
            Ok(previous) => replace_private(&path.with_extension("toml.bak"), dir, &previous)?,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
        replace_private(path, dir, contents.as_bytes())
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
        let dir = std::env::temp_dir().join(format!("borer-test-{}", std::process::id()));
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
        let dir = std::env::temp_dir().join(format!("borer-bak-{}", std::process::id()));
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
    fn save_replaces_legacy_files_without_chmodding_custom_parent() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("shared");
        fs::create_dir(&dir).unwrap();
        fs::set_permissions(&dir, Permissions::from_mode(0o755)).unwrap();
        let path = dir.join("custom.toml");
        let backup = path.with_extension("toml.bak");
        let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
        Config::default().save(&path).unwrap();
        assert_eq!(mode(&path), 0o600);
        fs::set_permissions(&path, Permissions::from_mode(0o644)).unwrap();
        fs::write(&backup, "old backup").unwrap();
        fs::set_permissions(&backup, Permissions::from_mode(0o644)).unwrap();
        Config::default().save(&path).unwrap();
        assert_eq!(mode(&dir), 0o755);
        assert_eq!(mode(&path), 0o600);
        assert_eq!(mode(&backup), 0o600);
    }

    #[test]
    fn default_directory_is_private_on_creation_and_upgrade() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("borer");
        private_config_dir(&dir).unwrap();
        assert_eq!(fs::metadata(&dir).unwrap().permissions().mode() & 0o777, 0o700);
        fs::set_permissions(&dir, Permissions::from_mode(0o755)).unwrap();
        private_config_dir(&dir).unwrap();
        assert_eq!(fs::metadata(&dir).unwrap().permissions().mode() & 0o777, 0o700);
    }

    #[test]
    fn rejects_option_like_ssh_fields_in_imported_config() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("tunnels.toml");
        for (user, host, field) in [("demo", "-v", "SSH host"), (" -q", "host", "SSH user")] {
            let mut t = Tunnel::blank(7);
            t.ssh_user = user.into();
            t.ssh_host = host.into();
            let cfg = Config { tunnels: vec![t], ..Config::default() };
            fs::write(&path, toml::to_string(&cfg).unwrap()).unwrap();
            let err = Config::load(&path).unwrap_err().to_string();
            assert!(err.contains(&format!("tunnel 7: {field}")), "{err}");
        }
    }

    #[test]
    fn missing_file_is_empty() {
        let cfg = Config::load(Path::new("/nonexistent/borer/x.toml")).unwrap();
        assert!(cfg.tunnels.is_empty());
    }
}
