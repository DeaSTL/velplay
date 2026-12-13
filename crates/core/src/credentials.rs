//! Remembered credentials: server and username in a small state file, the
//! password in the desktop keyring (Secret Service: GNOME Keyring, KWallet).
//!
//! Uses async `secret-service` on the caller's Tokio runtime and drops the
//! D-Bus session immediately after each operation, avoiding a permanent
//! background runtime or idle D-Bus connection.
//!
//! Private to `crates/core`; callers go through `crate::login`.

use anyhow::{Context, Result};
use secret_service::{EncryptionType, SecretService};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::future::Future;
use std::io::Write;
use std::path::{Path, PathBuf};

const SERVICE: &str = "velplay";

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct SavedProfile {
    pub id: String,
    pub provider: String,
    #[serde(default)]
    pub label: Option<String>,
    #[serde(default)]
    pub server: Option<String>,
    #[serde(default)]
    pub username: Option<String>,
    #[serde(default)]
    pub path: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub paths: Vec<String>,
    #[serde(default)]
    pub user_id: Option<String>,
    #[serde(default)]
    pub section_id: Option<String>,
}

impl SavedProfile {
    /// Keyring `(provider, account)` lookup tuple for providers that store secrets.
    pub(crate) fn keyring_account(&self) -> Option<(&str, String)> {
        match self.provider.as_str() {
            "subsonic" => {
                let server = non_empty_trimmed(self.server.as_deref())?;
                let user = non_empty_trimmed(self.username.as_deref())?;
                Some(("subsonic", subsonic_account_key(server, user)))
            }
            "jellyfin" => {
                let server = non_empty_trimmed(self.server.as_deref())?;
                let user = non_empty_trimmed(self.username.as_deref())?;
                Some(("jellyfin", jellyfin_account_key(server, user)))
            }
            "plex" => {
                let server = non_empty_trimmed(self.server.as_deref())?;
                Some(("plex", plex_account_key(server)))
            }
            "ytmusic" => {
                let acct = self.id.strip_prefix("ytmusic:")?;
                acct.starts_with("cookie-")
                    .then(|| ("ytmusic", acct.to_owned()))
            }
            _ => None,
        }
    }
}

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Saved {
    #[serde(default)]
    pub provider: Option<String>,
    pub server: Option<String>,
    pub username: Option<String>,
    #[serde(default)]
    pub path: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub paths: Vec<String>,
    #[serde(default)]
    pub user_id: Option<String>,
    #[serde(default)]
    pub section_id: Option<String>,
    #[serde(default)]
    pub active_profile: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub profiles: Vec<SavedProfile>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub omni_mode: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub omni_excluded: Vec<String>,
}

fn non_empty_trimmed(s: Option<&str>) -> Option<&str> {
    s.map(str::trim).filter(|s| !s.is_empty())
}

pub(crate) fn normalize_server(server: &str) -> String {
    let server = server.trim().trim_end_matches('/');
    if server.contains("://") {
        server.to_owned()
    } else {
        format!("https://{server}")
    }
}

pub(crate) fn profile_id(provider: &str, account_key: &str) -> String {
    format!("{provider}:{account_key}")
}

pub(crate) fn subsonic_account_key(server: &str, username: &str) -> String {
    format!("{}@{}", username.trim(), normalize_server(server))
}

pub(crate) fn jellyfin_account_key(server: &str, username: &str) -> String {
    format!("{}@{}", username.trim(), normalize_server(server))
}

pub(crate) fn plex_account_key(server: &str) -> String {
    normalize_server(server)
}

pub(crate) fn local_account_key(paths: &[String]) -> String {
    let mut normalized: Vec<String> = paths
        .iter()
        .filter_map(|p| {
            let trimmed = p.trim();
            if trimmed.is_empty() {
                return None;
            }
            let resolved = std::fs::canonicalize(trimmed)
                .map(|c| c.to_string_lossy().into_owned())
                .unwrap_or_else(|_| {
                    let stripped = trimmed.trim_end_matches('/');
                    if stripped.is_empty() {
                        "/".to_owned()
                    } else {
                        stripped.to_owned()
                    }
                });
            Some(resolved)
        })
        .collect();
    normalized.sort();
    normalized.dedup();
    let digest = format!("{:x}", md5::compute(normalized.join("\n").as_bytes()));
    digest[..8].to_owned()
}

pub(crate) fn radio_account_key(api_url: Option<&str>) -> String {
    match non_empty_trimmed(api_url) {
        Some(url) => normalize_server(url),
        None => "default".to_owned(),
    }
}

#[cfg_attr(not(feature = "backend-ytmusic"), allow(dead_code))]
pub(crate) fn ytmusic_browser_account_key(browser_id: &str) -> String {
    format!("browser-{}", browser_id.trim().to_ascii_lowercase())
}

pub(crate) fn ytmusic_account_key(
    cookies_path: Option<&str>,
    has_cookie_secret: bool,
    secret_fingerprint: Option<&str>,
) -> String {
    if let Some(p) = non_empty_trimmed(cookies_path) {
        let resolved = std::fs::canonicalize(p)
            .map(|c| c.to_string_lossy().into_owned())
            .unwrap_or_else(|_| {
                let stripped = p.trim_end_matches('/');
                if stripped.is_empty() {
                    "/".to_owned()
                } else {
                    stripped.to_owned()
                }
            });
        let digest = format!("{:x}", md5::compute(resolved.as_bytes()));
        format!("file-{}", &digest[..8])
    } else if has_cookie_secret {
        let fp = non_empty_trimmed(secret_fingerprint).unwrap_or("default");
        format!("cookie-{fp}")
    } else {
        "guest".to_owned()
    }
}

impl Saved {
    /// Migrates a legacy single-account flat `Saved` into the `profiles` array
    /// if `profiles` is empty and legacy fields represent an account.
    pub(crate) fn normalized(&self) -> Saved {
        if !self.profiles.is_empty() {
            return self.clone();
        }
        let Some(profile) = self.synthesize_legacy_profile() else {
            return self.clone();
        };
        let mut out = self.clone();
        out.active_profile = Some(profile.id.clone());
        out.profiles = vec![profile];
        out
    }

    fn synthesize_legacy_profile(&self) -> Option<SavedProfile> {
        match non_empty_trimmed(self.provider.as_deref()) {
            None | Some("subsonic") => {
                let server = non_empty_trimmed(self.server.as_deref())?;
                let username = non_empty_trimmed(self.username.as_deref())?;
                let account = subsonic_account_key(server, username);
                Some(SavedProfile {
                    id: profile_id("subsonic", &account),
                    provider: "subsonic".to_owned(),
                    server: Some(server.to_owned()),
                    username: Some(username.to_owned()),
                    ..SavedProfile::default()
                })
            }
            Some("local") => {
                let mut paths: Vec<String> = self
                    .paths
                    .iter()
                    .map(|p| p.trim())
                    .filter(|p| !p.is_empty())
                    .map(str::to_owned)
                    .collect();
                if paths.is_empty()
                    && let Some(single) = non_empty_trimmed(self.path.as_deref())
                {
                    paths.push(single.to_owned());
                }
                if paths.is_empty() {
                    return None;
                }
                let account = local_account_key(&paths);
                Some(SavedProfile {
                    id: profile_id("local", &account),
                    provider: "local".to_owned(),
                    path: paths.first().cloned(),
                    paths,
                    ..SavedProfile::default()
                })
            }
            Some("jellyfin") => {
                let server = non_empty_trimmed(self.server.as_deref())?;
                let username = non_empty_trimmed(self.username.as_deref()).map(str::to_owned);
                let account = jellyfin_account_key(server, username.as_deref().unwrap_or(""));
                Some(SavedProfile {
                    id: profile_id("jellyfin", &account),
                    provider: "jellyfin".to_owned(),
                    server: Some(server.to_owned()),
                    username,
                    user_id: non_empty_trimmed(self.user_id.as_deref()).map(str::to_owned),
                    ..SavedProfile::default()
                })
            }
            Some("plex") => {
                let server = non_empty_trimmed(self.server.as_deref())?;
                let account = plex_account_key(server);
                Some(SavedProfile {
                    id: profile_id("plex", &account),
                    provider: "plex".to_owned(),
                    server: Some(server.to_owned()),
                    section_id: non_empty_trimmed(self.section_id.as_deref()).map(str::to_owned),
                    ..SavedProfile::default()
                })
            }
            Some("radio") => {
                let api_url = non_empty_trimmed(self.server.as_deref()).map(str::to_owned);
                let account = radio_account_key(api_url.as_deref());
                Some(SavedProfile {
                    id: profile_id("radio", &account),
                    provider: "radio".to_owned(),
                    server: api_url,
                    ..SavedProfile::default()
                })
            }
            Some("ytmusic") => {
                let path = non_empty_trimmed(self.path.as_deref()).map(str::to_owned);
                let account = ytmusic_account_key(path.as_deref(), false, None);
                Some(SavedProfile {
                    id: profile_id("ytmusic", &account),
                    provider: "ytmusic".to_owned(),
                    path,
                    ..SavedProfile::default()
                })
            }
            _ => None,
        }
    }

    fn sync_legacy_fields(&mut self) {
        let active = self
            .active_profile
            .as_deref()
            .and_then(|id| self.profiles.iter().find(|p| p.id == id))
            .cloned();
        match active {
            Some(p) => {
                self.provider = Some(p.provider);
                self.server = p.server;
                self.username = p.username;
                self.path = p.path.or_else(|| p.paths.first().cloned());
                self.paths = p.paths;
                self.user_id = p.user_id;
                self.section_id = p.section_id;
            }
            None => {
                self.provider = None;
                self.server = None;
                self.username = None;
                self.path = None;
                self.paths.clear();
                self.user_id = None;
                self.section_id = None;
            }
        }
    }

    /// Migrates any legacy flat profile, inserts or updates `profile` by `id`,
    /// optionally marks it active, and mirrors the active profile into legacy
    /// flat fields for compatibility.
    pub(crate) fn upsert_profile(&mut self, profile: SavedProfile, set_active: bool) {
        *self = self.normalized();
        let id = profile.id.clone();
        if let Some(existing) = self.profiles.iter_mut().find(|p| p.id == id) {
            *existing = profile;
        } else {
            self.profiles.push(profile);
        }
        if set_active {
            self.active_profile = Some(id);
        }
        self.sync_legacy_fields();
    }

    /// Migrates any legacy flat profile and removes the profile matching `id`,
    /// preserving all other saved profiles. Also removes `id` from
    /// `omni_excluded` and turns off `omni_mode` if fewer than 1 non-excluded
    /// profile remains.
    pub(crate) fn remove_profile(&mut self, id: &str) -> Option<SavedProfile> {
        let mut norm = self.normalized();
        let idx = norm.profiles.iter().position(|p| p.id == id)?;
        let removed = norm.profiles.remove(idx);
        if norm.active_profile.as_deref() == Some(id) {
            norm.active_profile = None;
        }
        norm.omni_excluded.retain(|ex| ex != id);
        let remaining_enabled = norm
            .profiles
            .iter()
            .filter(|p| !norm.omni_excluded.iter().any(|ex| ex == &p.id))
            .count();
        if remaining_enabled < 1 {
            norm.omni_mode = false;
        }
        norm.sync_legacy_fields();
        *self = norm;
        Some(removed)
    }

    /// Explicitly activates a single saved profile and exits Omni mode.
    #[allow(dead_code)]
    pub(crate) fn set_active_profile(&mut self, id: &str) -> bool {
        *self = self.normalized();
        if !self.profiles.iter().any(|p| p.id == id) {
            return false;
        }
        self.active_profile = Some(id.to_owned());
        self.omni_mode = false;
        self.sync_legacy_fields();
        true
    }

    /// Toggles All Providers (`omni`) mode without disturbing saved profiles
    /// or `active_profile`.
    pub(crate) fn set_omni_mode(&mut self, on: bool) {
        *self = self.normalized();
        self.omni_mode = on;
    }

    /// Enables or excludes `profile_id` from All Providers (`omni`) mode and
    /// returns the updated exclusion list.
    pub(crate) fn set_omni_profile_enabled(
        &mut self,
        profile_id: &str,
        enabled: bool,
    ) -> Vec<String> {
        *self = self.normalized();
        if enabled {
            self.omni_excluded.retain(|id| id != profile_id);
        } else if !self.omni_excluded.iter().any(|id| id == profile_id) {
            self.omni_excluded.push(profile_id.to_owned());
        }
        self.omni_excluded.clone()
    }

    pub(crate) fn active(&self) -> Option<SavedProfile> {
        let norm = self.normalized();
        let active_id = norm.active_profile.as_deref()?;
        norm.profiles.into_iter().find(|p| p.id == active_id)
    }

    pub(crate) fn find(&self, id: &str) -> Option<SavedProfile> {
        let norm = self.normalized();
        norm.profiles.into_iter().find(|p| p.id == id)
    }

    /// Returns the active profile if it matches `provider`, otherwise the most
    /// recently added profile for `provider`.
    pub(crate) fn latest_for_provider(&self, provider: &str) -> Option<SavedProfile> {
        let norm = self.normalized();
        if let Some(active_id) = norm.active_profile.as_deref()
            && let Some(active) = norm
                .profiles
                .iter()
                .find(|p| p.id == active_id && p.provider == provider)
        {
            return Some(active.clone());
        }
        norm.profiles
            .into_iter()
            .rev()
            .find(|p| p.provider == provider)
    }
}

/// Internal seam over remembered credential storage (production: XDG state file
/// + Secret Service keyring; tests: in-memory store).
#[allow(dead_code)]
pub(crate) trait CredentialStore: Send + Sync {
    fn load(&self) -> Saved;
    fn save_state(&self, saved: &Saved) -> impl Future<Output = Result<()>> + Send;
    fn clear_state(&self) -> impl Future<Output = Result<()>> + Send;
    fn password(
        &self,
        server: &str,
        username: &str,
    ) -> impl Future<Output = Result<Option<String>>> + Send;
    fn remember(
        &self,
        server: &str,
        username: &str,
        password: &str,
    ) -> impl Future<Output = Result<()>> + Send;
    fn forget(
        &self,
        server: &str,
        username: &str,
    ) -> impl Future<Output = Result<()>> + Send;
    fn secret(
        &self,
        provider: &str,
        account: &str,
    ) -> impl Future<Output = Result<Option<String>>> + Send;
    fn remember_secret(
        &self,
        provider: &str,
        account: &str,
        secret: &str,
    ) -> impl Future<Output = Result<()>> + Send;
    fn forget_secret(
        &self,
        provider: &str,
        account: &str,
    ) -> impl Future<Output = Result<()>> + Send;
    fn state_dir(&self) -> Result<PathBuf>;
}

pub(crate) struct SystemCredentials;

pub(crate) fn save_state(saved: &Saved) -> Result<()> {
    let path = path().context("no state directory")?;
    write_state_to(&path, saved)
}

#[allow(dead_code)]
pub(crate) fn is_omni_mode() -> bool {
    SystemCredentials.load().normalized().omni_mode
}

#[allow(dead_code)]
pub(crate) fn omni_excluded() -> Vec<String> {
    SystemCredentials.load().normalized().omni_excluded
}

pub(crate) fn set_omni_mode(on: bool) -> Result<()> {
    let mut saved = SystemCredentials.load();
    saved.set_omni_mode(on);
    save_state(&saved)
}

pub(crate) fn set_omni_profile_enabled(profile_id: &str, enabled: bool) -> Result<Vec<String>> {
    let mut saved = SystemCredentials.load();
    let excluded = saved.set_omni_profile_enabled(profile_id, enabled);
    save_state(&saved)?;
    Ok(excluded)
}

fn write_state_to(path: &Path, saved: &Saved) -> Result<()> {
    let text = toml::to_string(saved)?;
    let parent = path
        .parent()
        .context("state path has no parent directory")?;
    std::fs::create_dir_all(parent)?;
    let mut tmp = tempfile::NamedTempFile::new_in(parent)
        .with_context(|| format!("couldn't create temp file in {}", parent.display()))?;
    tmp.write_all(text.as_bytes())
        .with_context(|| format!("couldn't write temp file for {}", path.display()))?;
    tmp.persist(path)
        .map_err(|e| e.error)
        .with_context(|| format!("couldn't write {}", path.display()))?;
    Ok(())
}

fn keyring_key(provider: &str, account: &str) -> String {
    if provider == "subsonic" {
        account.to_owned()
    } else {
        format!("{provider}:{account}")
    }
}

impl CredentialStore for SystemCredentials {
    fn load(&self) -> Saved {
        path()
            .and_then(|p| std::fs::read_to_string(p).ok())
            .and_then(|text| toml::from_str(&text).ok())
            .unwrap_or_default()
    }

    async fn save_state(&self, saved: &Saved) -> Result<()> {
        save_state(saved)
    }

    async fn clear_state(&self) -> Result<()> {
        if let Some(path) = path() {
            match tokio::fs::remove_file(&path).await {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                    return Err(e).with_context(|| format!("couldn't remove {}", path.display()));
                }
                _ => {}
            }
        }
        Ok(())
    }

    async fn secret(&self, provider: &str, account: &str) -> Result<Option<String>> {
        let ss = connect().await?;
        let user_key = keyring_key(provider, account);
        let attrs = HashMap::from([("service", SERVICE), ("username", user_key.as_str())]);
        let items = ss
            .search_items(attrs)
            .await
            .context("couldn't search the keyring")?;
        let Some(item) = items
            .unlocked
            .into_iter()
            .chain(items.locked)
            .next()
        else {
            return Ok(None);
        };
        item.ensure_unlocked()
            .await
            .context("couldn't unlock keyring entry")?;
        let secret = item
            .get_secret()
            .await
            .context("couldn't read the keyring")?;
        let pw = String::from_utf8(secret).context("keyring entry is not UTF-8")?;
        Ok(Some(pw))
    }

    async fn remember_secret(&self, provider: &str, account: &str, secret: &str) -> Result<()> {
        let ss = connect().await?;
        let collection = ss
            .get_default_collection()
            .await
            .context("couldn't open default keyring collection")?;
        collection
            .ensure_unlocked()
            .await
            .context("couldn't unlock keyring collection")?;
        let user_key = keyring_key(provider, account);
        let label = format!("keyring:{user_key}@{SERVICE}");
        let attrs = HashMap::from([("service", SERVICE), ("username", user_key.as_str())]);
        collection
            .create_item(&label, attrs, secret.as_bytes(), true, "text/plain")
            .await
            .context("couldn't save the secret to the keyring")?;
        Ok(())
    }

    async fn forget_secret(&self, provider: &str, account: &str) -> Result<()> {
        let ss = connect().await?;
        let user_key = keyring_key(provider, account);
        let attrs = HashMap::from([("service", SERVICE), ("username", user_key.as_str())]);
        let items = ss
            .search_items(attrs)
            .await
            .context("couldn't search the keyring")?;
        for item in items.unlocked.into_iter().chain(items.locked) {
            item.delete()
                .await
                .context("couldn't remove the secret from the keyring")?;
        }
        Ok(())
    }

    async fn password(&self, server: &str, username: &str) -> Result<Option<String>> {
        self.secret("subsonic", &subsonic_account_key(server, username))
            .await
    }

    async fn remember(&self, server: &str, username: &str, password: &str) -> Result<()> {
        let server = normalize_server(server);
        let username = username.trim().to_owned();
        let account = subsonic_account_key(&server, &username);
        self.remember_secret("subsonic", &account, password).await?;

        let mut saved = self.load();
        saved.upsert_profile(
            SavedProfile {
                id: profile_id("subsonic", &account),
                provider: "subsonic".to_owned(),
                server: Some(server),
                username: Some(username),
                ..SavedProfile::default()
            },
            true,
        );
        self.save_state(&saved).await
    }

    async fn forget(&self, server: &str, username: &str) -> Result<()> {
        let account = subsonic_account_key(server, username);
        let id = profile_id("subsonic", &account);
        let mut saved = self.load();
        let removed = saved.remove_profile(&id).is_some();
        if saved.profiles.is_empty() {
            self.clear_state().await?;
        } else if removed {
            self.save_state(&saved).await?;
        }
        self.forget_secret("subsonic", &account).await
    }

    fn state_dir(&self) -> Result<PathBuf> {
        state_dir()
    }
}

async fn connect() -> Result<SecretService<'static>> {
    SecretService::connect(EncryptionType::Dh)
        .await
        .context("no keyring available (is a Secret Service like GNOME Keyring running?)")
}

pub(crate) fn state_dir() -> Result<PathBuf> {
    dirs::state_dir()
        .or_else(dirs::data_local_dir)
        .map(|d| d.join("velplay"))
        .context("no state directory")
}

fn path() -> Option<PathBuf> {
    state_dir().ok().map(|d| d.join("login.toml"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keyring_key_preserves_subsonic_and_namespaces_other_providers() {
        assert_eq!(
            keyring_key("subsonic", "alice@https://music.example"),
            "alice@https://music.example"
        );
        assert_eq!(keyring_key("spotify", "alice"), "spotify:alice");
        assert_eq!(keyring_key("tidal", "user-42"), "tidal:user-42");
    }

    #[test]
    fn saved_legacy_and_multi_provider_toml_round_trip() {
        // Legacy login.toml only had server + username.
        let legacy: Saved =
            toml::from_str("server = \"https://music.example\"\nusername = \"alice\"\n").unwrap();
        assert_eq!(
            legacy,
            Saved {
                provider: None,
                server: Some("https://music.example".to_owned()),
                username: Some("alice".to_owned()),
                path: None,
                paths: Vec::new(),
                user_id: None,
                section_id: None,
                active_profile: None,
                profiles: Vec::new(),
                omni_mode: false,
                omni_excluded: Vec::new(),
            }
        );

        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("nested/login.toml");

        let cases = [
            Saved {
                provider: Some("subsonic".to_owned()),
                server: Some("https://navidrome.example".to_owned()),
                username: Some("alice".to_owned()),
                ..Saved::default()
            },
            Saved {
                provider: Some("local".to_owned()),
                path: Some("/home/alice/Music".to_owned()),
                ..Saved::default()
            },
            Saved {
                provider: Some("local".to_owned()),
                path: Some("/home/alice/Music".to_owned()),
                paths: vec![
                    "/home/alice/Music".to_owned(),
                    "/mnt/flac".to_owned(),
                ],
                ..Saved::default()
            },
            Saved {
                provider: Some("jellyfin".to_owned()),
                server: Some("https://jf.example".to_owned()),
                username: Some("alice".to_owned()),
                user_id: Some("uid-42".to_owned()),
                ..Saved::default()
            },
            Saved {
                provider: Some("plex".to_owned()),
                server: Some("https://plex.example:32400".to_owned()),
                section_id: Some("3".to_owned()),
                ..Saved::default()
            },
            Saved {
                provider: Some("radio".to_owned()),
                server: Some("https://de1.api.radio-browser.info".to_owned()),
                ..Saved::default()
            },
        ];

        for expected in cases {
            write_state_to(&file, &expected).unwrap();
            let raw = std::fs::read_to_string(&file).unwrap();
            let decoded: Saved = toml::from_str(&raw).unwrap();
            assert_eq!(decoded, expected);
        }
    }

    #[test]
    fn saved_multi_profile_upsert_remove_and_toml_round_trip() {
        let mut saved = Saved::default();

        let sub_a_id = profile_id("subsonic", &subsonic_account_key("https://a.example", "alice"));
        let sub_b_id = profile_id("subsonic", &subsonic_account_key("https://b.example", "bob"));
        let local_id = profile_id(
            "local",
            &local_account_key(&["/home/alice/Music".to_owned()]),
        );
        let radio_id = profile_id("radio", &radio_account_key(None));

        let sub_a = SavedProfile {
            id: sub_a_id.clone(),
            provider: "subsonic".to_owned(),
            server: Some("https://a.example".to_owned()),
            username: Some("alice".to_owned()),
            ..SavedProfile::default()
        };
        let sub_b = SavedProfile {
            id: sub_b_id.clone(),
            provider: "subsonic".to_owned(),
            server: Some("https://b.example".to_owned()),
            username: Some("bob".to_owned()),
            ..SavedProfile::default()
        };
        let local_p = SavedProfile {
            id: local_id.clone(),
            provider: "local".to_owned(),
            path: Some("/home/alice/Music".to_owned()),
            paths: vec!["/home/alice/Music".to_owned()],
            ..SavedProfile::default()
        };
        let radio_p = SavedProfile {
            id: radio_id.clone(),
            provider: "radio".to_owned(),
            ..SavedProfile::default()
        };

        saved.upsert_profile(sub_a.clone(), true);
        saved.upsert_profile(sub_b.clone(), true);
        saved.upsert_profile(local_p.clone(), true);
        saved.upsert_profile(radio_p, true);

        assert_eq!(saved.profiles.len(), 4);
        assert_eq!(saved.active_profile.as_deref(), Some(radio_id.as_str()));
        assert_eq!(saved.provider.as_deref(), Some("radio"));

        // `latest_for_provider` finds last Subsonic profile even while Radio is active.
        assert_eq!(saved.latest_for_provider("subsonic"), Some(sub_b));

        // Upserting existing profile updates in place without duplicating or reordering.
        let mut sub_a_labeled = sub_a;
        sub_a_labeled.label = Some("Home Navidrome".to_owned());
        saved.upsert_profile(sub_a_labeled.clone(), true);
        assert_eq!(saved.profiles.len(), 4);
        assert_eq!(saved.profiles[0], sub_a_labeled);
        assert_eq!(saved.active_profile.as_deref(), Some(sub_a_id.as_str()));
        // Active Subsonic profile mirrors into legacy flat fields.
        assert_eq!(saved.provider.as_deref(), Some("subsonic"));
        assert_eq!(saved.server.as_deref(), Some("https://a.example"));
        assert_eq!(saved.username.as_deref(), Some("alice"));
        // Active Subsonic profile is preferred by `latest_for_provider`.
        assert_eq!(saved.latest_for_provider("subsonic"), Some(sub_a_labeled.clone()));

        // TOML round-trip preserves all profiles and active_profile.
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("login.toml");
        write_state_to(&file, &saved).unwrap();
        let decoded: Saved = toml::from_str(&std::fs::read_to_string(&file).unwrap()).unwrap();
        assert_eq!(decoded, saved);

        // Removing non-active profile leaves active and other profiles intact.
        let removed = saved.remove_profile(&local_id);
        assert_eq!(removed, Some(local_p));
        assert_eq!(saved.profiles.len(), 3);
        assert_eq!(saved.active_profile.as_deref(), Some(sub_a_id.as_str()));
        assert!(saved.find(&sub_b_id).is_some());
        assert!(saved.find(&radio_id).is_some());

        // Removing active profile clears `active_profile` & legacy fields, keeping others intact.
        let removed = saved.remove_profile(&sub_a_id);
        assert_eq!(removed, Some(sub_a_labeled));
        assert_eq!(saved.profiles.len(), 2);
        assert_eq!(saved.active_profile, None);
        assert_eq!(saved.provider, None);
        assert_eq!(saved.server, None);
        assert!(saved.find(&sub_b_id).is_some());
        assert!(saved.find(&radio_id).is_some());
    }

    #[test]
    fn saved_legacy_flat_auto_migrates_transparently() {
        // Legacy Subsonic (no provider field).
        let legacy_sub: Saved =
            toml::from_str("server = \"https://music.example\"\nusername = \"alice\"\n").unwrap();
        let norm = legacy_sub.normalized();
        assert_eq!(norm.profiles.len(), 1);
        assert_eq!(
            norm.active_profile.as_deref(),
            Some("subsonic:alice@https://music.example")
        );
        assert_eq!(norm.profiles[0].provider, "subsonic");
        assert_eq!(
            norm.profiles[0].keyring_account(),
            Some(("subsonic", "alice@https://music.example".to_owned()))
        );

        // Upserting a new Radio profile onto legacy flat Saved keeps the migrated Subsonic profile!
        let mut migrated = legacy_sub;
        migrated.upsert_profile(
            SavedProfile {
                id: profile_id("radio", &radio_account_key(None)),
                provider: "radio".to_owned(),
                ..SavedProfile::default()
            },
            true,
        );
        assert_eq!(migrated.profiles.len(), 2);
        assert_eq!(migrated.profiles[0].id, "subsonic:alice@https://music.example");
        assert_eq!(migrated.profiles[1].id, "radio:default");
        assert_eq!(migrated.active_profile.as_deref(), Some("radio:default"));

        // Legacy Local (single `path`).
        let legacy_local = Saved {
            provider: Some("local".to_owned()),
            path: Some("/mnt/music".to_owned()),
            ..Saved::default()
        };
        let norm_local = legacy_local.normalized();
        assert_eq!(norm_local.profiles.len(), 1);
        assert_eq!(norm_local.profiles[0].provider, "local");
        assert_eq!(norm_local.profiles[0].paths, vec!["/mnt/music".to_owned()]);
        assert!(norm_local.profiles[0].id.starts_with("local:"));
        assert_eq!(norm_local.profiles[0].id.len(), "local:".len() + 8);
        assert_eq!(norm_local.profiles[0].keyring_account(), None);

        // Order independence for local_account_key.
        assert_eq!(
            local_account_key(&["/mnt/a".to_owned(), "/mnt/b/".to_owned()]),
            local_account_key(&["/mnt/b".to_owned(), "/mnt/a".to_owned()])
        );
        assert_ne!(
            local_account_key(&["/mnt/a".to_owned()]),
            local_account_key(&["/mnt/b".to_owned()])
        );

        // Legacy Jellyfin / Plex / Radio.
        let legacy_jf = Saved {
            provider: Some("jellyfin".to_owned()),
            server: Some("https://jf.example".to_owned()),
            username: Some("alice".to_owned()),
            user_id: Some("uid-1".to_owned()),
            ..Saved::default()
        };
        assert_eq!(
            legacy_jf.active().unwrap().id,
            "jellyfin:alice@https://jf.example"
        );
        assert_eq!(
            legacy_jf.active().unwrap().keyring_account(),
            Some(("jellyfin", "alice@https://jf.example".to_owned()))
        );

        let legacy_plex = Saved {
            provider: Some("plex".to_owned()),
            server: Some("https://plex.example:32400".to_owned()),
            section_id: Some("2".to_owned()),
            ..Saved::default()
        };
        assert_eq!(
            legacy_plex.active().unwrap().id,
            "plex:https://plex.example:32400"
        );
        assert_eq!(
            legacy_plex.active().unwrap().keyring_account(),
            Some(("plex", "https://plex.example:32400".to_owned()))
        );

        let legacy_radio = Saved {
            provider: Some("radio".to_owned()),
            ..Saved::default()
        };
        assert_eq!(legacy_radio.active().unwrap().id, "radio:default");

        let legacy_ytm_guest = Saved {
            provider: Some("ytmusic".to_owned()),
            ..Saved::default()
        };
        let ytm_guest = legacy_ytm_guest.active().unwrap();
        assert_eq!(ytm_guest.id, "ytmusic:guest");
        assert_eq!(ytm_guest.keyring_account(), None);

        let legacy_ytm_file = Saved {
            provider: Some("ytmusic".to_owned()),
            path: Some("/home/alice/ytm-cookies.txt".to_owned()),
            ..Saved::default()
        };
        let ytm_file = legacy_ytm_file.active().unwrap();
        assert!(ytm_file.id.starts_with("ytmusic:file-"));
        assert_eq!(ytm_file.id.len(), "ytmusic:file-".len() + 8);
        assert_eq!(ytm_file.path.as_deref(), Some("/home/alice/ytm-cookies.txt"));
        assert_eq!(ytm_file.keyring_account(), None);

        // Distinct cookie files and cookie-header accounts get distinct keys.
        assert_ne!(
            ytmusic_account_key(Some("/tmp/a.txt"), false, None),
            ytmusic_account_key(Some("/tmp/b.txt"), false, None)
        );
        assert_eq!(ytmusic_account_key(None, false, None), "guest");
        assert_eq!(
            ytmusic_account_key(None, true, Some("deadbeef")),
            "cookie-deadbeef"
        );
        assert_eq!(ytmusic_account_key(None, true, None), "cookie-default");

        let ytm_cookie_profile = SavedProfile {
            id: profile_id("ytmusic", &ytmusic_account_key(None, true, Some("deadbeef"))),
            provider: "ytmusic".to_owned(),
            ..SavedProfile::default()
        };
        assert_eq!(
            ytm_cookie_profile.keyring_account(),
            Some(("ytmusic", "cookie-deadbeef".to_owned()))
        );
    }

    #[test]
    fn saved_omni_mode_exclusions_and_remove_profile_cleanup() {
        let mut saved = Saved::default();
        let sub_a = SavedProfile {
            id: "subsonic:alice@https://a.example".to_owned(),
            provider: "subsonic".to_owned(),
            server: Some("https://a.example".to_owned()),
            username: Some("alice".to_owned()),
            ..SavedProfile::default()
        };
        let local_b = SavedProfile {
            id: "local:12345678".to_owned(),
            provider: "local".to_owned(),
            path: Some("/music".to_owned()),
            paths: vec!["/music".to_owned()],
            ..SavedProfile::default()
        };
        let radio_c = SavedProfile {
            id: "radio:default".to_owned(),
            provider: "radio".to_owned(),
            ..SavedProfile::default()
        };

        saved.upsert_profile(sub_a.clone(), true);
        saved.upsert_profile(local_b.clone(), false);
        saved.set_omni_mode(true);
        assert!(saved.omni_mode);
        assert_eq!(saved.active_profile.as_deref(), Some(sub_a.id.as_str()));

        // Upserting a new profile while in Omni mode preserves `omni_mode = true`.
        saved.upsert_profile(radio_c.clone(), false);
        assert!(saved.omni_mode);
        assert_eq!(saved.profiles.len(), 3);

        // Excluding a profile adds it idempotently; re-enabling removes it.
        assert_eq!(
            saved.set_omni_profile_enabled(&local_b.id, false),
            vec![local_b.id.clone()]
        );
        assert_eq!(
            saved.set_omni_profile_enabled(&local_b.id, false),
            vec![local_b.id.clone()]
        );
        assert_eq!(
            saved.set_omni_profile_enabled(&radio_c.id, false),
            vec![local_b.id.clone(), radio_c.id.clone()]
        );

        // Atomic TOML round-trip preserves omni_mode, omni_excluded, profiles, active_profile.
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("login.toml");
        write_state_to(&file, &saved).unwrap();
        let decoded: Saved = toml::from_str(&std::fs::read_to_string(&file).unwrap()).unwrap();
        assert_eq!(decoded, saved);

        // Removing an excluded profile cleans it out of omni_excluded while keeping omni_mode on
        // because sub_a is still non-excluded.
        saved.remove_profile(&radio_c.id);
        assert_eq!(saved.omni_excluded, vec![local_b.id.clone()]);
        assert!(saved.omni_mode);

        // Removing the last non-excluded profile turns off omni_mode automatically.
        saved.remove_profile(&sub_a.id);
        assert!(!saved.omni_mode);
        assert_eq!(saved.omni_excluded, vec![local_b.id.clone()]);

        // Re-enabling local_b clears omni_excluded; set_active_profile exits omni_mode.
        assert!(saved.set_omni_profile_enabled(&local_b.id, true).is_empty());
        saved.set_omni_mode(true);
        assert!(saved.set_active_profile(&local_b.id));
        assert!(!saved.omni_mode);
        assert_eq!(saved.active_profile.as_deref(), Some(local_b.id.as_str()));

        // Legacy TOML without omni fields still migrates cleanly with omni_mode = false.
        let legacy: Saved =
            toml::from_str("server = \"https://music.example\"\nusername = \"alice\"\n").unwrap();
        let mut legacy_norm = legacy.normalized();
        assert!(!legacy_norm.omni_mode);
        assert!(legacy_norm.omni_excluded.is_empty());
        legacy_norm.set_omni_mode(true);
        assert_eq!(legacy_norm.profiles.len(), 1);
        assert!(legacy_norm.omni_mode);
    }

    /// Touches the real desktop keyring, so it only runs on request:
    /// `cargo test -- --ignored keyring_round_trip`
    #[tokio::test]
    #[ignore]
    async fn keyring_round_trip() {
        let store = SystemCredentials;
        let (server, user) = ("https://velplay-selftest.invalid", "velplay-selftest");
        store.remember(server, user, "s3cret").await.unwrap();
        assert_eq!(
            store.password(server, user).await.unwrap().as_deref(),
            Some("s3cret")
        );
        store.forget(server, user).await.unwrap();
        assert_eq!(store.password(server, user).await.unwrap(), None);
    }
}
