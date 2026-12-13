use anyhow::{Context, Result, bail};
use serde::Deserialize;
use std::collections::HashMap;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;

/// Server credentials and backend selection from the user config file.
/// Everything is optional: whatever isn't set is filled in from remembered
/// credentials or the login screen.
#[derive(Default, Deserialize)]
pub struct Config {
    /// Active music backend identifier (defaults to `"subsonic"`).
    pub provider: Option<String>,
    /// Per-provider configuration tables (`[providers.<id>]`).
    #[serde(default)]
    pub providers: HashMap<String, toml::Value>,
    pub server: Option<String>,
    pub username: Option<String>,
    password: Option<String>,
    /// Shell command whose stdout is the password (e.g. `pass show navidrome`).
    /// Takes precedence over `password`.
    password_command: Option<String>,
}

impl Config {
    pub fn path() -> Result<PathBuf> {
        Ok(dirs::config_dir()
            .context("couldn't determine the config directory")?
            .join("velplay/config.toml"))
    }

    /// Loads the config file, or an empty config if there isn't one.
    pub fn load() -> Result<Self> {
        Self::load_from(&Self::path()?)
    }

    /// Loads a config file from `path`, or an empty config if it doesn't exist.
    pub fn load_from(path: &Path) -> Result<Self> {
        let text = match std::fs::read_to_string(path) {
            Ok(text) => text,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(e) => return Err(e).with_context(|| format!("couldn't read {}", path.display())),
        };
        toml::from_str(&text).with_context(|| format!("invalid config in {}", path.display()))
    }

    /// Active music backend identifier, defaulting to `"subsonic"`.
    pub fn active_provider(&self) -> &str {
        self.provider
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("subsonic")
    }

    /// Raw `[providers.<id>]` table from the config file, if present.
    pub fn provider_config(&self, id: &str) -> Option<&toml::Value> {
        self.providers.get(id)
    }

    pub fn password(&self) -> Result<Option<String>> {
        let Some(cmd) = &self.password_command else {
            return Ok(self.password.clone());
        };
        let out = Command::new("sh")
            .arg("-c")
            .arg(cmd)
            .output()
            .context("couldn't run password_command")?;
        if !out.status.success() {
            bail!("password_command exited with {}", out.status);
        }
        let pw = String::from_utf8(out.stdout).context("password_command output isn't UTF-8")?;
        Ok(Some(pw.trim_end_matches(['\n', '\r']).to_owned()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loads_missing_file_as_default_and_ignores_app_keys() {
        let dir = std::env::temp_dir().join(format!(
            "velplay-config-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let missing = dir.join("missing.toml");
        let cfg = Config::load_from(&missing).unwrap();
        assert!(cfg.server.is_none());
        assert!(cfg.username.is_none());
        assert!(cfg.password().unwrap().is_none());

        // App-owned keys such as `theme` coexist in the same file without error.
        let file = dir.join("config.toml");
        std::fs::write(
            &file,
            "server = \"https://music.example\"\nusername = \"alice\"\npassword = \"pw\"\ntheme = \"espresso\"\n",
        )
        .unwrap();
        let cfg = Config::load_from(&file).unwrap();
        assert_eq!(cfg.server.as_deref(), Some("https://music.example"));
        assert_eq!(cfg.username.as_deref(), Some("alice"));
        assert_eq!(cfg.password().unwrap().as_deref(), Some("pw"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn password_command_overrides_static_password_and_trims_newlines() {
        let cfg: Config = toml::from_str(
            "password = \"fallback\"\npassword_command = \"printf 'from-cmd\\r\\n'\"\n",
        )
        .unwrap();
        assert_eq!(cfg.password().unwrap().as_deref(), Some("from-cmd"));
    }

    #[test]
    fn password_command_failure_surfaces_error() {
        let cfg: Config = toml::from_str("password_command = \"exit 7\"\n").unwrap();
        assert!(cfg.password().is_err());
    }

    #[test]
    fn parses_legacy_subsonic_and_multi_provider_config() {
        let legacy: Config = toml::from_str(
            "server = \"https://music.example\"\nusername = \"alice\"\npassword = \"pw\"\n",
        )
        .unwrap();
        assert_eq!(legacy.active_provider(), "subsonic");
        assert!(legacy.providers.is_empty());
        assert_eq!(legacy.server.as_deref(), Some("https://music.example"));

        let blank: Config = toml::from_str("provider = \"   \"\n").unwrap();
        assert_eq!(blank.active_provider(), "subsonic");

        let multi: Config = toml::from_str(
            r#"
provider = "spotify"

[providers.spotify]
client_id = "abc123"
bitrate = 320

[providers.local]
root = "/music"
"#,
        )
        .unwrap();
        assert_eq!(multi.active_provider(), "spotify");
        assert_eq!(
            multi
                .provider_config("spotify")
                .and_then(|v| v.get("client_id"))
                .and_then(|v| v.as_str()),
            Some("abc123")
        );
        assert_eq!(
            multi
                .provider_config("local")
                .and_then(|v| v.get("root"))
                .and_then(|v| v.as_str()),
            Some("/music")
        );
    }
}
