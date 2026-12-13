//! Signing in: resolving credentials from user config and remembered storage,
//! verifying them against the server, and persisting or forgetting them.

use crate::backend::MusicBackend;
use crate::config::Config;
#[cfg(feature = "backend-jellyfin")]
use crate::credentials::jellyfin_account_key;
#[cfg(feature = "backend-local")]
use crate::credentials::local_account_key;
#[cfg(feature = "backend-plex")]
use crate::credentials::plex_account_key;
#[cfg(any(
    feature = "backend-subsonic",
    feature = "backend-local",
    feature = "backend-jellyfin",
    feature = "backend-plex",
    feature = "backend-radio",
    feature = "backend-ytmusic"
))]
use crate::credentials::profile_id;
#[cfg(feature = "backend-radio")]
use crate::credentials::radio_account_key;
#[cfg(feature = "backend-subsonic")]
use crate::credentials::subsonic_account_key;
#[cfg(feature = "backend-ytmusic")]
use crate::credentials::{ytmusic_account_key, ytmusic_browser_account_key};
use crate::credentials::{
    CredentialStore, Saved, SavedProfile, SystemCredentials, normalize_server,
};
use crate::omni::{OMNI_PROFILE_ID, OmniBackend, OmniChild};
#[cfg(feature = "backend-subsonic")]
use crate::subsonic::Client;
#[cfg(feature = "backend-radio")]
use anyhow::Context;
use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
#[cfg(feature = "backend-subsonic")]
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::Arc;

fn non_empty_trimmed(s: Option<&str>) -> Option<&str> {
    s.map(str::trim).filter(|s| !s.is_empty())
}

fn host_of(url: &str) -> &str {
    let trimmed = url.trim();
    let without_scheme = trimmed
        .split_once("://")
        .map_or(trimmed, |(_, rest)| rest);
    let host = without_scheme.split('/').next().unwrap_or(without_scheme);
    if host.is_empty() { trimmed } else { host }
}

fn shorten_home(path: &str) -> String {
    if let Some(home) = dirs::home_dir()
        && let Some(home_str) = home.to_str()
    {
        let home_trimmed = home_str.trim_end_matches('/');
        if path == home_trimmed {
            return "~".to_owned();
        }
        if let Some(rest) = path.strip_prefix(home_trimmed)
            && rest.starts_with('/')
        {
            return format!("~{rest}");
        }
    }
    path.to_owned()
}

/// A locally installed web browser available for 1-click YouTube Music cookie import.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BrowserOption {
    pub id: String,
    pub name: String,
}

/// Detects installed web browsers whose cookies can be imported for YouTube Music.
pub fn available_browsers() -> Vec<BrowserOption> {
    #[cfg(feature = "backend-ytmusic")]
    {
        crate::ytmusic::detect_browsers()
    }
    #[cfg(not(feature = "backend-ytmusic"))]
    {
        Vec::new()
    }
}

/// Safe, secret-free summary of a saved provider account or library configuration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProfileSummary {
    pub id: String,
    pub provider: String,
    pub label: String,
    #[serde(default)]
    pub detail: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub paths: Vec<String>,
}

impl ProfileSummary {
    fn from_saved(profile: &SavedProfile) -> Self {
        let (default_label, detail, paths) = match profile.provider.as_str() {
            "subsonic" | "jellyfin" => {
                let server = non_empty_trimmed(profile.server.as_deref()).unwrap_or("");
                let user = non_empty_trimmed(profile.username.as_deref()).unwrap_or("");
                let host = host_of(server);
                let label = if !user.is_empty() && !host.is_empty() {
                    format!("{user}@{host}")
                } else if !host.is_empty() {
                    host.to_owned()
                } else {
                    profile.provider.clone()
                };
                (label, server.to_owned(), Vec::new())
            }
            "plex" => {
                let server = non_empty_trimmed(profile.server.as_deref()).unwrap_or("");
                let host = host_of(server);
                let label = if !host.is_empty() {
                    host.to_owned()
                } else {
                    "Plex".to_owned()
                };
                (label, server.to_owned(), Vec::new())
            }
            "local" => {
                let mut paths: Vec<String> = profile
                    .paths
                    .iter()
                    .map(|p| p.trim())
                    .filter(|p| !p.is_empty())
                    .map(str::to_owned)
                    .collect();
                if paths.is_empty()
                    && let Some(single) = non_empty_trimmed(profile.path.as_deref())
                {
                    paths.push(single.to_owned());
                }
                let shortened: Vec<String> = paths.iter().map(|p| shorten_home(p)).collect();
                let label = match shortened.as_slice() {
                    [] => "Local Library".to_owned(),
                    [only] => only.clone(),
                    [first, rest @ ..] => format!("{first} (+{})", rest.len()),
                };
                let detail = shortened.join(", ");
                (label, detail, paths)
            }
            "radio" => {
                let detail = non_empty_trimmed(profile.server.as_deref())
                    .map(str::to_owned)
                    .unwrap_or_else(|| "40,000+ live stations".to_owned());
                ("Radio Browser".to_owned(), detail, Vec::new())
            }
            "ytmusic" => {
                if profile.id == "ytmusic:guest" {
                    (
                        "YouTube Music (Guest)".to_owned(),
                        "Public catalog & radio".to_owned(),
                        Vec::new(),
                    )
                } else if let Some(browser) = profile.id.strip_prefix("ytmusic:browser-") {
                    (
                        format!("YouTube Music ({browser})"),
                        "Imported from browser".to_owned(),
                        Vec::new(),
                    )
                } else if let Some(p) = non_empty_trimmed(profile.path.as_deref()) {
                    (
                        format!("YouTube Music ({})", shorten_home(p)),
                        p.to_owned(),
                        Vec::new(),
                    )
                } else if profile
                    .id
                    .strip_prefix("ytmusic:")
                    .is_some_and(|acct| acct.starts_with("cookie-"))
                {
                    (
                        "YouTube Music (Account)".to_owned(),
                        "Signed in via cookies".to_owned(),
                        Vec::new(),
                    )
                } else {
                    (
                        "YouTube Music (Guest)".to_owned(),
                        "Public catalog & radio".to_owned(),
                        Vec::new(),
                    )
                }
            }
            _ => (
                profile.provider.clone(),
                profile.server.clone().unwrap_or_default(),
                profile.paths.clone(),
            ),
        };

        let label = non_empty_trimmed(profile.label.as_deref())
            .map(str::to_owned)
            .unwrap_or(default_label);

        Self {
            id: profile.id.clone(),
            provider: profile.provider.clone(),
            label,
            detail,
            paths,
        }
    }
}

#[allow(dead_code)]
fn resolve_active_provider<'a>(config: &'a Config, saved: &'a Saved) -> &'a str {
    if let Some(p) = non_empty_trimmed(config.provider.as_deref()) {
        return p;
    }
    if non_empty_trimmed(config.server.as_deref()).is_some() {
        return "subsonic";
    }
    if let Some(active_id) = non_empty_trimmed(saved.active_profile.as_deref())
        && let Some(profile) = saved.profiles.iter().find(|p| p.id == active_id)
        && let Some(p) = non_empty_trimmed(Some(profile.provider.as_str()))
    {
        return p;
    }
    if let Some(p) = non_empty_trimmed(saved.provider.as_deref()) {
        return p;
    }
    "subsonic"
}

#[cfg(any(
    feature = "backend-local",
    feature = "backend-jellyfin",
    feature = "backend-plex",
    feature = "backend-radio",
    feature = "backend-ytmusic"
))]
fn provider_str(table: Option<&toml::Value>, key: &str) -> Option<String> {
    table
        .and_then(|v| v.get(key))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

#[cfg(feature = "backend-local")]
fn provider_str_list(table: Option<&toml::Value>, key: &str) -> Vec<String> {
    table
        .and_then(|v| v.get(key))
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

#[cfg(feature = "backend-plex")]
fn provider_str_or_int(table: Option<&toml::Value>, key: &str) -> Option<String> {
    let val = table.and_then(|v| v.get(key))?;
    if let Some(s) = val.as_str() {
        let trimmed = s.trim();
        return (!trimmed.is_empty()).then(|| trimmed.to_owned());
    }
    val.as_integer().map(|n| n.to_string())
}

/// Credentials already known before asking the user.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Prefill {
    pub server: String,
    pub username: String,
    pub password: String,
    /// Whether to remember the password. Off when it came from the config
    /// file, which already keeps it.
    pub remember: bool,
}

impl Prefill {
    /// True when nothing needs asking, so sign-in can start straight away.
    pub fn is_complete(&self) -> bool {
        [&self.server, &self.username, &self.password]
            .iter()
            .all(|s| !s.trim().is_empty())
    }
}

/// How [`sign_in`] should update remembered credentials after verifying them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Persist {
    /// Save the verified credentials to the keyring and state file.
    Remember,
    /// Remove any previously saved credentials.
    Forget,
    /// Leave the keyring untouched (e.g. auto-login using unchanged keyring credentials).
    Keep,
}

/// A verified, authenticated connection returned after signing in.
#[cfg(feature = "backend-subsonic")]
pub struct Session {
    pub client: Client,
    /// Set when signing in worked but saving (or forgetting) the credentials didn't.
    pub warning: Option<String>,
}

/// A verified, authenticated [`MusicBackend`] returned after connecting to a provider.
pub struct BackendSession {
    pub backend: Arc<dyn MusicBackend>,
    /// Set when signing in worked but saving (or forgetting) the credentials didn't.
    pub warning: Option<String>,
    /// Identifier of the saved profile associated with this session, if known.
    pub profile_id: Option<String>,
}

/// Provider-specific authentication payload accepted by [`connect`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AuthRequest {
    Subsonic {
        server: String,
        username: String,
        password: String,
    },
    Local {
        paths: Vec<PathBuf>,
    },
    Jellyfin {
        server: String,
        username: String,
        password: String,
    },
    Plex {
        server: String,
        token: String,
        section_id: Option<String>,
    },
    Radio {
        api_url: Option<String>,
    },
    YtMusic {
        cookies_path: Option<String>,
        cookie_header: Option<String>,
        browser: Option<String>,
        yt_dlp: Option<String>,
    },
}

#[cfg(all(test, feature = "backend-ytmusic"))]
tokio::task_local! {
    static TEST_YTMUSIC_API_BASE: String;
}

#[cfg(feature = "backend-ytmusic")]
async fn connect_ytmusic_client(
    cookies_path: Option<&str>,
    cookie_header: Option<&str>,
    yt_dlp: Option<&str>,
) -> Result<crate::ytmusic::YtMusicClient> {
    #[cfg(test)]
    if let Ok(base) = TEST_YTMUSIC_API_BASE.try_with(Clone::clone) {
        return crate::ytmusic::YtMusicClient::connect_with_base(
            &base,
            cookies_path,
            cookie_header,
            yt_dlp,
        )
        .await;
    }
    crate::ytmusic::YtMusicClient::connect(cookies_path, cookie_header, yt_dlp).await
}

#[cfg(feature = "backend-ytmusic")]
fn ytmusic_cookie_fingerprint(cookie_header: &str) -> Option<String> {
    let trimmed = cookie_header.trim();
    let stripped = if trimmed.len() >= 7 && trimmed[..7].eq_ignore_ascii_case("cookie:") {
        trimmed[7..].trim()
    } else {
        trimmed
    };
    let sapisid = crate::ytmusic::extract_sapisid(stripped)?;
    let digest = format!("{:x}", md5::compute(sapisid.as_bytes()));
    Some(digest[..8].to_owned())
}

#[cfg(any(
    feature = "backend-subsonic",
    feature = "backend-local",
    feature = "backend-jellyfin",
    feature = "backend-plex",
    feature = "backend-radio",
    feature = "backend-ytmusic"
))]
async fn apply_persist<S: CredentialStore>(
    store: &S,
    persist: Persist,
    profile: SavedProfile,
    secret: Option<(&str, &str, &str)>,
) -> (Option<String>, Option<String>) {
    let id = profile.id.clone();
    match persist {
        Persist::Remember => {
            let res = async {
                if let Some((provider, account, secret_val)) = secret {
                    store.remember_secret(provider, account, secret_val).await?;
                }
                let mut saved = store.load();
                saved.upsert_profile(profile, true);
                store.save_state(&saved).await
            }
            .await;
            let warning = res.err().map(|e| format!("signed in, but {e:#}"));
            let returned_id = if warning.is_none() {
                Some(id)
            } else {
                store.load().find(&id).map(|p| p.id)
            };
            (warning, returned_id)
        }
        Persist::Forget => {
            let res = async {
                let mut saved = store.load();
                let removed = saved.remove_profile(&id).is_some();
                if saved.profiles.is_empty() {
                    store.clear_state().await?;
                } else if removed {
                    store.save_state(&saved).await?;
                }
                if let Some((provider, account, _)) = secret {
                    store.forget_secret(provider, account).await?;
                }
                Ok::<(), anyhow::Error>(())
            }
            .await;
            let warning = res.err().map(|e| format!("signed in, but {e:#}"));
            (warning, None)
        }
        Persist::Keep => {
            let known_id = store.load().find(&id).map(|p| p.id);
            (None, known_id)
        }
    }
}

/// Authenticates against the provider described by `auth` and updates remembered
/// credentials per `persist`.
pub async fn connect(auth: AuthRequest, persist: Persist) -> Result<BackendSession> {
    connect_with(auth, persist, &SystemCredentials).await
}

async fn connect_with<S: CredentialStore>(
    auth: AuthRequest,
    persist: Persist,
    #[allow(unused_variables)] store: &S,
) -> Result<BackendSession> {
    match auth {
        AuthRequest::Subsonic {
            server,
            username,
            password,
        } => {
            #[cfg(feature = "backend-subsonic")]
            {
                let server = normalize_server(&server);
                let username = username.trim().to_owned();
                let client = Client::new(&server, &username, &password)?;
                client.ping().await?;
                let account = subsonic_account_key(&server, &username);
                let id = profile_id("subsonic", &account);
                let profile = SavedProfile {
                    id,
                    provider: "subsonic".to_owned(),
                    server: Some(server),
                    username: Some(username),
                    ..SavedProfile::default()
                };
                let (warning, profile_id) = apply_persist(
                    store,
                    persist,
                    profile,
                    Some(("subsonic", &account, password.as_str())),
                )
                .await;
                Ok(BackendSession {
                    backend: Arc::new(client),
                    warning,
                    profile_id,
                })
            }
            #[cfg(not(feature = "backend-subsonic"))]
            {
                let _ = (server, username, password, persist);
                bail!("the subsonic backend is not enabled in this build")
            }
        }
        AuthRequest::Local { paths } => {
            #[cfg(feature = "backend-local")]
            {
                let expanded: Vec<PathBuf> = paths
                    .into_iter()
                    .filter_map(|p| match p.to_str() {
                        Some(s) => {
                            let trimmed = s.trim();
                            (!trimmed.is_empty()).then(|| crate::local::expand_path(trimmed))
                        }
                        None => (!p.as_os_str().is_empty()).then_some(p),
                    })
                    .collect();
                if expanded.is_empty() {
                    bail!("local library requires at least one directory path");
                }
                let expanded_strs: Vec<String> = expanded
                    .iter()
                    .map(|p| p.to_string_lossy().into_owned())
                    .collect();
                let backend = crate::local::LocalBackend::open_many(expanded).await?;
                let id = profile_id("local", &local_account_key(&expanded_strs));
                let profile = SavedProfile {
                    id,
                    provider: "local".to_owned(),
                    path: expanded_strs.first().cloned(),
                    paths: expanded_strs,
                    ..SavedProfile::default()
                };
                let (warning, profile_id) = apply_persist(store, persist, profile, None).await;
                Ok(BackendSession {
                    backend: Arc::new(backend),
                    warning,
                    profile_id,
                })
            }
            #[cfg(not(feature = "backend-local"))]
            {
                let _ = (paths, persist);
                bail!("the local backend is not enabled in this build")
            }
        }
        AuthRequest::Jellyfin {
            server,
            username,
            password,
        } => {
            #[cfg(feature = "backend-jellyfin")]
            {
                let username = username.trim().to_owned();
                let client =
                    crate::jellyfin::JellyfinClient::connect(&server, &username, &password).await?;
                let normalized_server = client.server().to_owned();
                let account = jellyfin_account_key(&normalized_server, &username);
                let id = profile_id("jellyfin", &account);
                let profile = SavedProfile {
                    id,
                    provider: "jellyfin".to_owned(),
                    server: Some(normalized_server),
                    username: Some(username),
                    user_id: Some(client.user_id().to_owned()),
                    ..SavedProfile::default()
                };
                let (warning, profile_id) = apply_persist(
                    store,
                    persist,
                    profile,
                    Some(("jellyfin", &account, client.access_token())),
                )
                .await;
                Ok(BackendSession {
                    backend: Arc::new(client),
                    warning,
                    profile_id,
                })
            }
            #[cfg(not(feature = "backend-jellyfin"))]
            {
                let _ = (server, username, password, persist);
                bail!("the jellyfin backend is not enabled in this build")
            }
        }
        AuthRequest::Plex {
            server,
            token,
            section_id,
        } => {
            #[cfg(feature = "backend-plex")]
            {
                let section_id = section_id.and_then(|s| {
                    let trimmed = s.trim();
                    (!trimmed.is_empty()).then(|| trimmed.to_owned())
                });
                let client =
                    crate::plex::PlexClient::connect(&server, &token, section_id.as_deref())
                        .await?;
                let normalized_server = client.server().to_owned();
                let account = plex_account_key(&normalized_server);
                let id = profile_id("plex", &account);
                let profile = SavedProfile {
                    id,
                    provider: "plex".to_owned(),
                    server: Some(normalized_server),
                    section_id,
                    ..SavedProfile::default()
                };
                let (warning, profile_id) = apply_persist(
                    store,
                    persist,
                    profile,
                    Some(("plex", &account, token.trim())),
                )
                .await;
                Ok(BackendSession {
                    backend: Arc::new(client),
                    warning,
                    profile_id,
                })
            }
            #[cfg(not(feature = "backend-plex"))]
            {
                let _ = (server, token, section_id, persist);
                bail!("the plex backend is not enabled in this build")
            }
        }
        AuthRequest::Radio { api_url } => {
            #[cfg(feature = "backend-radio")]
            {
                let api_url = api_url.and_then(|s| {
                    let trimmed = s.trim();
                    (!trimmed.is_empty()).then(|| trimmed.to_owned())
                });
                let client =
                    crate::radio::RadioBrowserClient::new(api_url.as_deref(), Vec::new(), None)?;
                let id = profile_id("radio", &radio_account_key(api_url.as_deref()));
                let profile = SavedProfile {
                    id,
                    provider: "radio".to_owned(),
                    server: api_url,
                    ..SavedProfile::default()
                };
                let (warning, profile_id) = apply_persist(store, persist, profile, None).await;
                Ok(BackendSession {
                    backend: Arc::new(client),
                    warning,
                    profile_id,
                })
            }
            #[cfg(not(feature = "backend-radio"))]
            {
                let _ = (api_url, persist);
                bail!("the radio backend is not enabled in this build")
            }
        }
        AuthRequest::YtMusic {
            cookies_path,
            cookie_header,
            browser,
            yt_dlp,
        } => {
            #[cfg(feature = "backend-ytmusic")]
            {
                let browser = browser.and_then(|b| {
                    let trimmed = b.trim();
                    (!trimmed.is_empty()).then(|| trimmed.to_owned())
                });
                let yt_dlp = yt_dlp.and_then(|s| {
                    let trimmed = s.trim();
                    (!trimmed.is_empty()).then(|| trimmed.to_owned())
                });

                if let Some(browser_id) = browser {
                    let imported = crate::ytmusic::import_cookies_from_browser(
                        &browser_id,
                        yt_dlp.as_deref(),
                    )
                    .await?;
                    let account = ytmusic_browser_account_key(&imported.browser_id);
                    let id = profile_id("ytmusic", &account);

                    let (client, managed_path_str, persist_warning) =
                        if persist == Persist::Remember {
                            match store.state_dir().and_then(|dir| {
                                let target = dir.join(format!(
                                    "ytmusic-browser-{}.cookies.txt",
                                    imported.browser_id
                                ));
                                let existed = target.exists();
                                let saved_path = crate::ytmusic::save_managed_browser_cookies(
                                    &dir,
                                    &imported.browser_id,
                                    &imported.filtered_netscape,
                                )?;
                                Ok((saved_path, existed))
                            }) {
                                Ok((saved_path, existed)) => {
                                    let path_str = saved_path.to_string_lossy().into_owned();
                                    match connect_ytmusic_client(
                                        Some(&path_str),
                                        None,
                                        yt_dlp.as_deref(),
                                    )
                                    .await
                                    {
                                        Ok(client) => (client, Some(path_str), None),
                                        Err(err) => {
                                            if !existed {
                                                let _ = std::fs::remove_file(&saved_path);
                                            }
                                            return Err(err);
                                        }
                                    }
                                }
                                Err(save_err) => {
                                    let client = connect_ytmusic_client(
                                        None,
                                        Some(&imported.cookie_header),
                                        yt_dlp.as_deref(),
                                    )
                                    .await?;
                                    (
                                        client,
                                        None,
                                        Some(format!("signed in, but {save_err:#}")),
                                    )
                                }
                            }
                        } else {
                            let client = connect_ytmusic_client(
                                None,
                                Some(&imported.cookie_header),
                                yt_dlp.as_deref(),
                            )
                            .await?;
                            (client, None, None)
                        };

                    let profile = SavedProfile {
                        id: id.clone(),
                        provider: "ytmusic".to_owned(),
                        label: Some(format!("YouTube Music ({})", imported.display_name)),
                        path: managed_path_str,
                        ..SavedProfile::default()
                    };
                    if persist == Persist::Forget
                        && let Ok(state_dir) = store.state_dir()
                        && let Some(prev) = store.load().find(&id)
                    {
                        cleanup_managed_ytmusic_cookie_file(&prev, &state_dir);
                    }
                    let (warning, profile_id) = if let Some(warn) = persist_warning {
                        (Some(warn), store.load().find(&id).map(|p| p.id))
                    } else {
                        apply_persist(store, persist, profile, None).await
                    };
                    return Ok(BackendSession {
                        backend: Arc::new(client),
                        warning,
                        profile_id,
                    });
                }

                let expanded_path_str = cookies_path.and_then(|p| {
                    let trimmed = p.trim();
                    (!trimmed.is_empty()).then(|| {
                        crate::ytmusic::expand_path(trimmed)
                            .to_string_lossy()
                            .into_owned()
                    })
                });
                let cookie_header = cookie_header.and_then(|c| {
                    let trimmed = c.trim();
                    (!trimmed.is_empty()).then(|| trimmed.to_owned())
                });

                let client = connect_ytmusic_client(
                    expanded_path_str.as_deref(),
                    cookie_header.as_deref(),
                    yt_dlp.as_deref(),
                )
                .await?;

                let (account, profile, secret_val) = if let Some(path) = expanded_path_str {
                    let account = ytmusic_account_key(Some(&path), false, None);
                    let id = profile_id("ytmusic", &account);
                    let profile = SavedProfile {
                        id,
                        provider: "ytmusic".to_owned(),
                        path: Some(path),
                        ..SavedProfile::default()
                    };
                    (account, profile, None)
                } else if let Some(header) = cookie_header {
                    let fp = ytmusic_cookie_fingerprint(&header);
                    let account = ytmusic_account_key(None, true, fp.as_deref());
                    let id = profile_id("ytmusic", &account);
                    let profile = SavedProfile {
                        id,
                        provider: "ytmusic".to_owned(),
                        ..SavedProfile::default()
                    };
                    (account, profile, Some(header))
                } else {
                    let account = ytmusic_account_key(None, false, None);
                    let id = profile_id("ytmusic", &account);
                    let profile = SavedProfile {
                        id,
                        provider: "ytmusic".to_owned(),
                        ..SavedProfile::default()
                    };
                    (account, profile, None)
                };

                let secret = secret_val
                    .as_deref()
                    .map(|val| ("ytmusic", account.as_str(), val));
                let (warning, profile_id) =
                    apply_persist(store, persist, profile, secret).await;
                Ok(BackendSession {
                    backend: Arc::new(client),
                    warning,
                    profile_id,
                })
            }
            #[cfg(not(feature = "backend-ytmusic"))]
            {
                let _ = (cookies_path, cookie_header, browser, yt_dlp, persist);
                bail!("youtube music backend is not enabled in this build")
            }
        }
    }
}

/// Lists all saved profiles (without secrets) and the currently active profile ID.
pub fn list_profiles() -> (Vec<ProfileSummary>, Option<String>) {
    list_profiles_with(&SystemCredentials)
}

/// Returns `(omni_mode, omni_excluded)` from remembered profile state.
pub fn omni_state() -> (bool, Vec<String>) {
    omni_state_with(&SystemCredentials)
}

fn omni_state_with<S: CredentialStore>(store: &S) -> (bool, Vec<String>) {
    let saved = store.load().normalized();
    (saved.omni_mode, saved.omni_excluded)
}

/// Persists whether All Providers (`omni`) mode is enabled.
pub fn set_omni_mode(on: bool) -> Result<()> {
    crate::credentials::set_omni_mode(on)
}

/// Enables or excludes a saved profile in All Providers (`omni`) mode and
/// returns the updated exclusion list.
pub fn set_omni_profile_enabled(id: &str, enabled: bool) -> Result<Vec<String>> {
    crate::credentials::set_omni_profile_enabled(id, enabled)
}

/// Connects to all non-excluded saved profiles in parallel and wraps them in an
/// [`OmniBackend`], reusing any already-live child backends in `existing`.
pub async fn connect_omni(
    config: &Config,
    existing: HashMap<String, Arc<dyn MusicBackend>>,
    persist_mode: bool,
) -> Result<BackendSession> {
    connect_omni_with(config, existing, persist_mode, &SystemCredentials).await
}

async fn connect_omni_with<S: CredentialStore>(
    config: &Config,
    existing: HashMap<String, Arc<dyn MusicBackend>>,
    persist_mode: bool,
    store: &S,
) -> Result<BackendSession> {
    let saved = store.load().normalized();
    if saved.profiles.is_empty() {
        bail!("no saved profiles available for All Providers mode");
    }
    let included: Vec<SavedProfile> = saved
        .profiles
        .iter()
        .filter(|p| !saved.omni_excluded.iter().any(|ex| ex == &p.id))
        .cloned()
        .collect();
    if included.is_empty() {
        bail!("all saved profiles are excluded from All Providers mode");
    }

    let results = futures::future::join_all(included.into_iter().map(|prof| {
        let reused = existing.get(&prof.id).cloned();
        let label = ProfileSummary::from_saved(&prof).label;
        async move {
            if let Some(backend) = reused {
                Ok(OmniChild {
                    profile_id: prof.id,
                    provider: prof.provider,
                    label,
                    backend,
                })
            } else {
                match connect_saved_profile_with(&prof, config, store, false).await {
                    Ok(session) => Ok(OmniChild {
                        profile_id: prof.id,
                        provider: prof.provider,
                        label,
                        backend: session.backend,
                    }),
                    Err(err) => Err(format!("{label}: {err:#}")),
                }
            }
        }
    }))
    .await;

    let mut children = Vec::new();
    let mut warnings = Vec::new();
    for res in results {
        match res {
            Ok(child) => children.push(child),
            Err(warn) => warnings.push(warn),
        }
    }
    if children.is_empty() {
        bail!(
            "couldn't connect to any saved provider: {}",
            warnings.join("; ")
        );
    }

    let backend: Arc<dyn MusicBackend> = Arc::new(OmniBackend::new(children));
    if persist_mode {
        let mut updated = store.load();
        updated.set_omni_mode(true);
        if let Err(err) = store.save_state(&updated).await {
            warnings.push(format!("couldn't save All Providers mode: {err:#}"));
        }
    }

    let warning = (!warnings.is_empty()).then(|| warnings.join("; "));
    Ok(BackendSession {
        backend,
        warning,
        profile_id: Some(OMNI_PROFILE_ID.to_owned()),
    })
}

fn list_profiles_with<S: CredentialStore>(store: &S) -> (Vec<ProfileSummary>, Option<String>) {
    let saved = store.load().normalized();
    let active = saved
        .active_profile
        .filter(|id| saved.profiles.iter().any(|p| p.id == *id));
    let profiles = saved
        .profiles
        .iter()
        .map(ProfileSummary::from_saved)
        .collect();
    (profiles, active)
}

/// Connects to a saved profile by `id` and marks it as the active profile.
pub async fn connect_profile(id: &str, config: &Config) -> Result<BackendSession> {
    connect_profile_with(id, config, &SystemCredentials).await
}

async fn connect_profile_with<S: CredentialStore>(
    id: &str,
    config: &Config,
    store: &S,
) -> Result<BackendSession> {
    let saved = store.load();
    let Some(profile) = saved.find(id) else {
        bail!("saved profile {id:?} not found");
    };
    connect_saved_profile_with(&profile, config, store, true).await
}

/// Removes a saved profile by `id` (including its keyring secret if applicable)
/// and returns the updated `(profiles, active_profile)` list.
pub async fn forget_profile(id: &str) -> Result<(Vec<ProfileSummary>, Option<String>)> {
    forget_profile_with(id, &SystemCredentials).await
}

fn cleanup_managed_ytmusic_cookie_file(profile: &SavedProfile, state_dir: &Path) {
    if profile.provider != "ytmusic" || !profile.id.starts_with("ytmusic:browser-") {
        return;
    }
    let Some(raw_path) = non_empty_trimmed(profile.path.as_deref()) else {
        return;
    };
    let path = Path::new(raw_path);
    let Some(file_name) = path.file_name().and_then(|n| n.to_str()) else {
        return;
    };
    if !file_name.starts_with("ytmusic-browser-") || !file_name.ends_with(".cookies.txt") {
        return;
    }
    let Some(parent) = path.parent() else {
        return;
    };
    let same_dir = match (
        std::fs::canonicalize(parent),
        std::fs::canonicalize(state_dir),
    ) {
        (Ok(p), Ok(s)) => p == s,
        _ => parent == state_dir,
    };
    if !same_dir {
        return;
    }
    if std::fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_file()) {
        let _ = std::fs::remove_file(path);
    }
}

async fn forget_profile_with<S: CredentialStore>(
    id: &str,
    store: &S,
) -> Result<(Vec<ProfileSummary>, Option<String>)> {
    let mut saved = store.load();
    if let Some(removed) = saved.remove_profile(id) {
        if saved.profiles.is_empty() {
            store.clear_state().await?;
        } else {
            store.save_state(&saved).await?;
        }
        if let Some((provider, account)) = removed.keyring_account() {
            store.forget_secret(provider, &account).await?;
        }
        if let Ok(state_dir) = store.state_dir() {
            cleanup_managed_ytmusic_cookie_file(&removed, &state_dir);
        }
    }
    Ok(list_profiles_with(store))
}

async fn connect_saved_profile_with<S: CredentialStore>(
    profile: &SavedProfile,
    #[allow(unused_variables)] config: &Config,
    #[allow(unused_variables)] store: &S,
    #[allow(unused_variables)] set_active: bool,
) -> Result<BackendSession> {
    let backend: Arc<dyn MusicBackend> = match profile.provider.as_str() {
        "subsonic" => {
            #[cfg(feature = "backend-subsonic")]
            {
                let Some(server) = non_empty_trimmed(profile.server.as_deref()) else {
                    bail!("incomplete subsonic profile; sign in required");
                };
                let Some(username) = non_empty_trimmed(profile.username.as_deref()) else {
                    bail!("incomplete subsonic profile; sign in required");
                };
                let normalized_server = normalize_server(server);
                let keyring_pw = store
                    .password(&normalized_server, username)
                    .await
                    .ok()
                    .flatten()
                    .filter(|p| !p.trim().is_empty());
                let password = match keyring_pw {
                    Some(pw) => Some(pw),
                    None => {
                        let config_matches = config
                            .server
                            .as_deref()
                            .is_none_or(|s| normalize_server(s) == normalized_server);
                        if config_matches {
                            config.password()?
                        } else {
                            None
                        }
                    }
                };
                let Some(password) = password else {
                    bail!("missing password for saved subsonic profile; sign in required");
                };
                let client = Client::new(&normalized_server, username, &password)?;
                client.ping().await?;
                Arc::new(client)
            }
            #[cfg(not(feature = "backend-subsonic"))]
            {
                bail!("the subsonic backend is not enabled in this build")
            }
        }
        "local" => {
            #[cfg(feature = "backend-local")]
            {
                let mut paths: Vec<PathBuf> = profile
                    .paths
                    .iter()
                    .filter_map(|p| {
                        let trimmed = p.trim();
                        (!trimmed.is_empty()).then(|| crate::local::expand_path(trimmed))
                    })
                    .collect();
                if paths.is_empty()
                    && let Some(single) = non_empty_trimmed(profile.path.as_deref())
                {
                    paths.push(crate::local::expand_path(single));
                }
                if paths.is_empty() {
                    bail!("incomplete local library profile; sign in required");
                }
                Arc::new(crate::local::LocalBackend::open_many(paths).await?)
            }
            #[cfg(not(feature = "backend-local"))]
            {
                bail!("the local backend is not enabled in this build")
            }
        }
        "jellyfin" => {
            #[cfg(feature = "backend-jellyfin")]
            {
                let Some(server) = non_empty_trimmed(profile.server.as_deref()) else {
                    bail!("incomplete jellyfin profile; sign in required");
                };
                let normalized_server = crate::jellyfin::normalize_server(server);
                let username = non_empty_trimmed(profile.username.as_deref());
                let user_id = non_empty_trimmed(profile.user_id.as_deref());
                let table = config.provider_config("jellyfin");
                let config_matches = provider_str(table, "server")
                    .is_none_or(|s| crate::jellyfin::normalize_server(&s) == normalized_server);
                let token = match username {
                    Some(user) => store
                        .secret("jellyfin", &jellyfin_account_key(&normalized_server, user))
                        .await
                        .ok()
                        .flatten()
                        .filter(|t| !t.trim().is_empty()),
                    None => None,
                }
                .or_else(|| config_matches.then(|| provider_str(table, "token")).flatten());
                let password = config_matches
                    .then(|| provider_str(table, "password"))
                    .flatten();

                if let (Some(uid), Some(tok)) = (user_id, token.as_deref()) {
                    match crate::jellyfin::JellyfinClient::from_token(&normalized_server, uid, tok)
                        .await
                    {
                        Ok(client) => Arc::new(client),
                        Err(err) => {
                            if let (Some(user), Some(pw)) = (username, password.as_deref()) {
                                Arc::new(
                                    crate::jellyfin::JellyfinClient::connect(
                                        &normalized_server,
                                        user,
                                        pw,
                                    )
                                    .await?,
                                )
                            } else {
                                return Err(err);
                            }
                        }
                    }
                } else if let (Some(user), Some(pw)) = (username, password.as_deref()) {
                    Arc::new(
                        crate::jellyfin::JellyfinClient::connect(&normalized_server, user, pw)
                            .await?,
                    )
                } else {
                    bail!("incomplete jellyfin credentials; sign in required")
                }
            }
            #[cfg(not(feature = "backend-jellyfin"))]
            {
                bail!("the jellyfin backend is not enabled in this build")
            }
        }
        "plex" => {
            #[cfg(feature = "backend-plex")]
            {
                let Some(server) = non_empty_trimmed(profile.server.as_deref()) else {
                    bail!("incomplete plex profile; sign in required");
                };
                let normalized_server = crate::plex::normalize_server(server);
                let table = config.provider_config("plex");
                let config_matches = provider_str(table, "server")
                    .is_none_or(|s| crate::plex::normalize_server(&s) == normalized_server);
                let section_id = non_empty_trimmed(profile.section_id.as_deref())
                    .map(str::to_owned)
                    .or_else(|| {
                        config_matches
                            .then(|| provider_str_or_int(table, "section_id"))
                            .flatten()
                    });
                let token = store
                    .secret("plex", &plex_account_key(&normalized_server))
                    .await
                    .ok()
                    .flatten()
                    .filter(|t| !t.trim().is_empty())
                    .or_else(|| config_matches.then(|| provider_str(table, "token")).flatten());
                let Some(token) = token else {
                    bail!("incomplete plex credentials; sign in required");
                };
                Arc::new(
                    crate::plex::PlexClient::connect(
                        &normalized_server,
                        &token,
                        section_id.as_deref(),
                    )
                    .await?,
                )
            }
            #[cfg(not(feature = "backend-plex"))]
            {
                bail!("the plex backend is not enabled in this build")
            }
        }
        "radio" => {
            #[cfg(feature = "backend-radio")]
            {
                let table = config.provider_config("radio");
                let api_url = non_empty_trimmed(profile.server.as_deref()).map(str::to_owned);
                let stations: Vec<crate::radio::CustomStation> =
                    match table.and_then(|v| v.get("stations")) {
                        Some(val) => val
                            .clone()
                            .try_into()
                            .context("invalid [providers.radio].stations configuration")?,
                        None => Vec::new(),
                    };
                Arc::new(crate::radio::RadioBrowserClient::new(
                    api_url.as_deref(),
                    stations,
                    None,
                )?)
            }
            #[cfg(not(feature = "backend-radio"))]
            {
                bail!("the radio backend is not enabled in this build")
            }
        }
        "ytmusic" => {
            #[cfg(feature = "backend-ytmusic")]
            {
                let table = config.provider_config("ytmusic");
                let yt_dlp = provider_str(table, "yt_dlp");
                let client = if let Some(path) = non_empty_trimmed(profile.path.as_deref()) {
                    connect_ytmusic_client(Some(path), None, yt_dlp.as_deref()).await?
                } else if let Some(("ytmusic", acct)) = profile.keyring_account() {
                    let cookie_header = store
                        .secret("ytmusic", &acct)
                        .await
                        .ok()
                        .flatten()
                        .filter(|c| !c.trim().is_empty())
                        .or_else(|| {
                            provider_str(table, "cookies")
                                .or_else(|| provider_str(table, "cookie"))
                        });
                    let Some(cookie_header) = cookie_header else {
                        bail!("missing cookies for saved youtube music profile; sign in required");
                    };
                    connect_ytmusic_client(None, Some(&cookie_header), yt_dlp.as_deref()).await?
                } else {
                    connect_ytmusic_client(None, None, yt_dlp.as_deref()).await?
                };
                Arc::new(client)
            }
            #[cfg(not(feature = "backend-ytmusic"))]
            {
                bail!("youtube music backend is not enabled in this build")
            }
        }
        other => bail!("unsupported music provider {other:?}"),
    };

    #[allow(unreachable_code)]
    {
        let warning = if set_active {
            let mut saved = store.load();
            saved.upsert_profile(profile.clone(), true);
            saved.omni_mode = false;
            store
                .save_state(&saved)
                .await
                .err()
                .map(|e| format!("signed in, but {e:#}"))
        } else {
            None
        };
        Ok(BackendSession {
            backend,
            warning,
            profile_id: Some(profile.id.clone()),
        })
    }
}

/// Automatically connects to the active provider configured in `config` (using
/// config values and/or remembered keyring credentials).
pub async fn auto_connect(config: &Config) -> Result<BackendSession> {
    auto_connect_with(config, &SystemCredentials).await
}

async fn auto_connect_with<S: CredentialStore>(
    config: &Config,
    store: &S,
) -> Result<BackendSession> {
    let saved = store.load();
    let explicit_config = non_empty_trimmed(config.provider.as_deref()).is_some()
        || non_empty_trimmed(config.server.as_deref()).is_some();

    if !explicit_config {
        let norm = saved.normalized();
        if norm.omni_mode
            && !norm.profiles.is_empty()
            && let Ok(session) = connect_omni_with(config, HashMap::new(), false, store).await
        {
            return Ok(session);
        }
        if let Some(active) = saved.active() {
            return connect_saved_profile_with(&active, config, store, false).await;
        }
        let p = prefill_with(config, false, store).await?;
        if !p.is_complete() {
            bail!("incomplete subsonic credentials; sign in required");
        }
        return connect_with(
            AuthRequest::Subsonic {
                server: p.server,
                username: p.username,
                password: p.password,
            },
            Persist::Keep,
            store,
        )
        .await;
    }

    match non_empty_trimmed(config.provider.as_deref()).unwrap_or("subsonic") {
        "subsonic" => {
            let p = prefill_with(config, false, store).await?;
            if !p.is_complete() {
                bail!("incomplete subsonic credentials; sign in required");
            }
            connect_with(
                AuthRequest::Subsonic {
                    server: p.server,
                    username: p.username,
                    password: p.password,
                },
                Persist::Keep,
                store,
            )
            .await
        }
        "local" => {
            #[cfg(feature = "backend-local")]
            {
                let table = config.provider_config("local");
                let saved_local = saved.latest_for_provider("local");
                let mut paths = provider_str_list(table, "paths");
                if paths.is_empty()
                    && let Some(single) = provider_str(table, "path")
                {
                    paths.push(single);
                }
                if paths.is_empty()
                    && let Some(saved_local) = saved_local
                {
                    paths = saved_local
                        .paths
                        .iter()
                        .map(|s| s.trim())
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned)
                        .collect();
                    if paths.is_empty()
                        && let Some(single) = non_empty_trimmed(saved_local.path.as_deref())
                    {
                        paths.push(single.to_owned());
                    }
                }
                if paths.is_empty() {
                    bail!("incomplete local library configuration; set path or sign in");
                }
                connect_with(
                    AuthRequest::Local {
                        paths: paths.into_iter().map(PathBuf::from).collect(),
                    },
                    Persist::Keep,
                    store,
                )
                .await
            }
            #[cfg(not(feature = "backend-local"))]
            {
                bail!("the local backend is not enabled in this build")
            }
        }
        "jellyfin" => {
            #[cfg(feature = "backend-jellyfin")]
            {
                let table = config.provider_config("jellyfin");
                let saved_jf = saved.latest_for_provider("jellyfin");
                let server = provider_str(table, "server")
                    .or_else(|| saved_jf.as_ref().and_then(|s| s.server.clone()));
                let username = provider_str(table, "username")
                    .or_else(|| saved_jf.as_ref().and_then(|s| s.username.clone()));
                let user_id = provider_str(table, "user_id")
                    .or_else(|| saved_jf.as_ref().and_then(|s| s.user_id.clone()));
                let password = provider_str(table, "password");

                let Some(server) = server else {
                    bail!("incomplete jellyfin credentials; sign in required");
                };
                let normalized_server = crate::jellyfin::normalize_server(&server);
                let matched_id = username.as_deref().and_then(|user| {
                    let id = profile_id("jellyfin", &jellyfin_account_key(&normalized_server, user));
                    saved.find(&id).map(|p| p.id)
                });
                let token = match provider_str(table, "token") {
                    Some(token) => Some(token),
                    None => match username.as_deref() {
                        Some(user) => store
                            .secret("jellyfin", &jellyfin_account_key(&normalized_server, user))
                            .await
                            .ok()
                            .flatten()
                            .filter(|t| !t.trim().is_empty()),
                        None => None,
                    },
                };

                if let (Some(uid), Some(tok)) = (user_id.as_deref(), token.as_deref()) {
                    match crate::jellyfin::JellyfinClient::from_token(&normalized_server, uid, tok)
                        .await
                    {
                        Ok(client) => {
                            return Ok(BackendSession {
                                backend: Arc::new(client),
                                warning: None,
                                profile_id: matched_id,
                            });
                        }
                        Err(err) => {
                            if let (Some(user), Some(pw)) =
                                (username.as_deref(), password.as_deref())
                            {
                                let client = crate::jellyfin::JellyfinClient::connect(
                                    &normalized_server,
                                    user,
                                    pw,
                                )
                                .await?;
                                return Ok(BackendSession {
                                    backend: Arc::new(client),
                                    warning: None,
                                    profile_id: matched_id,
                                });
                            }
                            return Err(err);
                        }
                    }
                }

                if let (Some(user), Some(pw)) = (username.as_deref(), password.as_deref()) {
                    let client =
                        crate::jellyfin::JellyfinClient::connect(&normalized_server, user, pw)
                            .await?;
                    return Ok(BackendSession {
                        backend: Arc::new(client),
                        warning: None,
                        profile_id: matched_id,
                    });
                }

                bail!("incomplete jellyfin credentials; sign in required")
            }
            #[cfg(not(feature = "backend-jellyfin"))]
            {
                bail!("the jellyfin backend is not enabled in this build")
            }
        }
        "plex" => {
            #[cfg(feature = "backend-plex")]
            {
                let table = config.provider_config("plex");
                let saved_plex = saved.latest_for_provider("plex");
                let server = provider_str(table, "server")
                    .or_else(|| saved_plex.as_ref().and_then(|s| s.server.clone()));
                let section_id = provider_str_or_int(table, "section_id")
                    .or_else(|| saved_plex.as_ref().and_then(|s| s.section_id.clone()));
                let Some(server) = server else {
                    bail!("incomplete plex credentials; sign in required");
                };
                let normalized_server = crate::plex::normalize_server(&server);
                let matched_id = {
                    let id = profile_id("plex", &plex_account_key(&normalized_server));
                    saved.find(&id).map(|p| p.id)
                };
                let token = match provider_str(table, "token") {
                    Some(token) => Some(token),
                    None => store
                        .secret("plex", &plex_account_key(&normalized_server))
                        .await
                        .ok()
                        .flatten()
                        .filter(|t| !t.trim().is_empty()),
                };
                let Some(token) = token else {
                    bail!("incomplete plex credentials; sign in required");
                };
                let client = crate::plex::PlexClient::connect(
                    &normalized_server,
                    &token,
                    section_id.as_deref(),
                )
                .await?;
                Ok(BackendSession {
                    backend: Arc::new(client),
                    warning: None,
                    profile_id: matched_id,
                })
            }
            #[cfg(not(feature = "backend-plex"))]
            {
                bail!("the plex backend is not enabled in this build")
            }
        }
        "radio" => {
            #[cfg(feature = "backend-radio")]
            {
                let table = config.provider_config("radio");
                let saved_radio = saved.latest_for_provider("radio");
                let api_url = provider_str(table, "api_url")
                    .or_else(|| saved_radio.as_ref().and_then(|s| s.server.clone()));
                let matched_id = {
                    let id = profile_id("radio", &radio_account_key(api_url.as_deref()));
                    saved.find(&id).map(|p| p.id)
                };
                let stations: Vec<crate::radio::CustomStation> =
                    match table.and_then(|v| v.get("stations")) {
                        Some(val) => val
                            .clone()
                            .try_into()
                            .context("invalid [providers.radio].stations configuration")?,
                        None => Vec::new(),
                    };
                let client =
                    crate::radio::RadioBrowserClient::new(api_url.as_deref(), stations, None)?;
                Ok(BackendSession {
                    backend: Arc::new(client),
                    warning: None,
                    profile_id: matched_id,
                })
            }
            #[cfg(not(feature = "backend-radio"))]
            {
                bail!("the radio backend is not enabled in this build")
            }
        }
        "ytmusic" => {
            #[cfg(feature = "backend-ytmusic")]
            {
                let table = config.provider_config("ytmusic");
                let saved_ytm = saved.latest_for_provider("ytmusic");
                let yt_dlp = provider_str(table, "yt_dlp");
                let cfg_cookies_path = provider_str(table, "cookies_path");
                let cfg_cookie_header = provider_str(table, "cookies")
                    .or_else(|| provider_str(table, "cookie"));
                let cfg_browser = provider_str(table, "browser");

                let (client, matched_id) = if let Some(path) = cfg_cookies_path {
                    let expanded = crate::ytmusic::expand_path(&path)
                        .to_string_lossy()
                        .into_owned();
                    let id =
                        profile_id("ytmusic", &ytmusic_account_key(Some(&expanded), false, None));
                    let matched = saved.find(&id).map(|p| p.id);
                    let client =
                        connect_ytmusic_client(Some(&expanded), None, yt_dlp.as_deref()).await?;
                    (client, matched)
                } else if let Some(header) = cfg_cookie_header {
                    let fp = ytmusic_cookie_fingerprint(&header);
                    let id =
                        profile_id("ytmusic", &ytmusic_account_key(None, true, fp.as_deref()));
                    let matched = saved.find(&id).map(|p| p.id);
                    let client =
                        connect_ytmusic_client(None, Some(&header), yt_dlp.as_deref()).await?;
                    (client, matched)
                } else if let Some(browser_id) = cfg_browser {
                    let imported = crate::ytmusic::import_cookies_from_browser(
                        &browser_id,
                        yt_dlp.as_deref(),
                    )
                    .await?;
                    let id = profile_id(
                        "ytmusic",
                        &ytmusic_browser_account_key(&imported.browser_id),
                    );
                    let matched = saved.find(&id).map(|p| p.id);
                    let client = connect_ytmusic_client(
                        None,
                        Some(&imported.cookie_header),
                        yt_dlp.as_deref(),
                    )
                    .await?;
                    (client, matched)
                } else if let Some(profile) = saved_ytm {
                    if let Some(path) = non_empty_trimmed(profile.path.as_deref()) {
                        let client =
                            connect_ytmusic_client(Some(path), None, yt_dlp.as_deref()).await?;
                        (client, Some(profile.id))
                    } else if let Some(("ytmusic", acct)) = profile.keyring_account() {
                        let secret = store
                            .secret("ytmusic", &acct)
                            .await
                            .ok()
                            .flatten()
                            .filter(|c| !c.trim().is_empty());
                        if let Some(header) = secret {
                            let client =
                                connect_ytmusic_client(None, Some(&header), yt_dlp.as_deref())
                                    .await?;
                            (client, Some(profile.id))
                        } else {
                            let matched = saved.find("ytmusic:guest").map(|p| p.id);
                            let client =
                                connect_ytmusic_client(None, None, yt_dlp.as_deref()).await?;
                            (client, matched)
                        }
                    } else {
                        let client =
                            connect_ytmusic_client(None, None, yt_dlp.as_deref()).await?;
                        (client, Some(profile.id))
                    }
                } else {
                    let matched = saved.find("ytmusic:guest").map(|p| p.id);
                    let client = connect_ytmusic_client(None, None, yt_dlp.as_deref()).await?;
                    (client, matched)
                };

                Ok(BackendSession {
                    backend: Arc::new(client),
                    warning: None,
                    profile_id: matched_id,
                })
            }
            #[cfg(not(feature = "backend-ytmusic"))]
            {
                bail!("youtube music backend is not enabled in this build")
            }
        }
        other => bail!("unsupported music provider {other:?}"),
    }
}

/// Gathers defaults from the config file, then remembered credentials.
/// `logout` forgets remembered credentials first.
pub async fn prefill(config: &Config, logout: bool) -> Result<Prefill> {
    prefill_with(config, logout, &SystemCredentials).await
}

async fn prefill_with<S: CredentialStore>(
    config: &Config,
    logout: bool,
    store: &S,
) -> Result<Prefill> {
    let saved = store.load();
    let subsonic = saved.latest_for_provider("subsonic");
    if logout
        && let Some(ref profile) = subsonic
        && let (Some(server), Some(user)) = (&profile.server, &profile.username)
    {
        store.forget(server, user).await?;
    }
    let subsonic = if logout { None } else { subsonic };

    let server = config
        .server
        .clone()
        .or_else(|| subsonic.as_ref().and_then(|p| p.server.clone()))
        .unwrap_or_default();
    let username = config
        .username
        .clone()
        .or_else(|| subsonic.as_ref().and_then(|p| p.username.clone()))
        .unwrap_or_default();
    let config_password = config.password()?;
    let remember = config_password.is_none();
    let password = match config_password {
        Some(pw) => pw,
        None if !logout && !server.is_empty() && !username.is_empty() => {
            // A broken keyring just means typing the password again.
            store
                .password(&normalize_server(&server), &username)
                .await
                .ok()
                .flatten()
                .unwrap_or_default()
        }
        None => String::new(),
    };
    Ok(Prefill {
        server,
        username,
        password,
        remember,
    })
}

/// Verifies credentials against the server, then updates remembered storage per `persist`.
#[cfg(feature = "backend-subsonic")]
pub async fn sign_in(
    server: &str,
    username: &str,
    password: String,
    persist: Persist,
) -> Result<Session> {
    sign_in_with(
        server,
        username,
        password,
        persist,
        |server, username, password| async move {
            let client = Client::new(&server, &username, &password)?;
            client.ping().await?;
            Ok(client)
        },
        |server, username, password, persist| async move {
            match persist {
                Persist::Remember => SystemCredentials.remember(&server, &username, &password).await,
                Persist::Forget => SystemCredentials.forget(&server, &username).await,
                Persist::Keep => Ok(()),
            }
        },
    )
    .await
}

#[cfg(feature = "backend-subsonic")]
async fn sign_in_with<V, VFut, P, PFut>(
    server: &str,
    username: &str,
    password: String,
    persist_mode: Persist,
    verify: V,
    persist: P,
) -> Result<Session>
where
    V: FnOnce(String, String, String) -> VFut,
    VFut: Future<Output = Result<Client>>,
    P: FnOnce(String, String, String, Persist) -> PFut,
    PFut: Future<Output = Result<()>>,
{
    let server = normalize_server(server);
    let username = username.trim().to_owned();
    let client = verify(server.clone(), username.clone(), password.clone()).await?;
    let warning = persist(server, username, password, persist_mode)
        .await
        .err()
        .map(|e| format!("signed in, but {e:#}"));
    Ok(Session { client, warning })
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::anyhow;
    use futures::FutureExt;
    use std::collections::HashMap;
    use std::sync::Mutex;

    #[derive(Default)]
    struct FakeStore {
        saved: Mutex<Saved>,
        passwords: Mutex<HashMap<(String, String), String>>,
        state_dir: Option<PathBuf>,
        fail_read: bool,
        fail_write: Option<String>,
        fail_forget: Option<String>,
    }

    impl FakeStore {
        fn with_saved(server: &str, user: &str, pw: &str) -> Self {
            let mut passwords = HashMap::new();
            passwords.insert(
                (
                    "subsonic".to_owned(),
                    crate::credentials::subsonic_account_key(server, user),
                ),
                pw.to_owned(),
            );
            Self {
                saved: Mutex::new(Saved {
                    server: Some(server.to_owned()),
                    username: Some(user.to_owned()),
                    ..Saved::default()
                }),
                passwords: Mutex::new(passwords),
                ..Self::default()
            }
        }
    }

    impl CredentialStore for FakeStore {
        fn load(&self) -> Saved {
            self.saved.lock().unwrap().clone()
        }

        async fn save_state(&self, saved: &Saved) -> Result<()> {
            if let Some(err) = &self.fail_write {
                return Err(anyhow!("{err}"));
            }
            *self.saved.lock().unwrap() = saved.clone();
            Ok(())
        }

        async fn clear_state(&self) -> Result<()> {
            if let Some(err) = &self.fail_forget {
                return Err(anyhow!("{err}"));
            }
            *self.saved.lock().unwrap() = Saved::default();
            Ok(())
        }

        async fn password(&self, server: &str, username: &str) -> Result<Option<String>> {
            self.secret(
                "subsonic",
                &crate::credentials::subsonic_account_key(server, username),
            )
            .await
        }

        async fn remember(&self, server: &str, username: &str, password: &str) -> Result<()> {
            if let Some(err) = &self.fail_write {
                return Err(anyhow!("{err}"));
            }
            let normalized = normalize_server(server);
            let account = crate::credentials::subsonic_account_key(&normalized, username);
            self.remember_secret("subsonic", &account, password).await?;
            let mut saved = self.load();
            saved.upsert_profile(
                SavedProfile {
                    id: crate::credentials::profile_id("subsonic", &account),
                    provider: "subsonic".to_owned(),
                    server: Some(normalized),
                    username: Some(username.trim().to_owned()),
                    ..SavedProfile::default()
                },
                true,
            );
            self.save_state(&saved).await
        }

        async fn forget(&self, server: &str, username: &str) -> Result<()> {
            if let Some(err) = &self.fail_forget {
                return Err(anyhow!("{err}"));
            }
            let account = crate::credentials::subsonic_account_key(server, username);
            let id = crate::credentials::profile_id("subsonic", &account);
            let mut saved = self.load();
            let removed = saved.remove_profile(&id).is_some();
            if saved.profiles.is_empty() {
                self.clear_state().await?;
            } else if removed {
                self.save_state(&saved).await?;
            }
            self.forget_secret("subsonic", &account).await
        }

        async fn secret(&self, provider: &str, account: &str) -> Result<Option<String>> {
            if self.fail_read {
                return Err(anyhow!("keyring locked"));
            }
            Ok(self
                .passwords
                .lock()
                .unwrap()
                .get(&(provider.to_owned(), account.to_owned()))
                .cloned())
        }

        async fn remember_secret(&self, provider: &str, account: &str, secret: &str) -> Result<()> {
            if let Some(err) = &self.fail_write {
                return Err(anyhow!("{err}"));
            }
            self.passwords
                .lock()
                .unwrap()
                .insert((provider.to_owned(), account.to_owned()), secret.to_owned());
            Ok(())
        }

        async fn forget_secret(&self, provider: &str, account: &str) -> Result<()> {
            if let Some(err) = &self.fail_forget {
                return Err(anyhow!("{err}"));
            }
            self.passwords
                .lock()
                .unwrap()
                .remove(&(provider.to_owned(), account.to_owned()));
            Ok(())
        }

        fn state_dir(&self) -> Result<PathBuf> {
            self.state_dir
                .clone()
                .ok_or_else(|| anyhow!("no state directory configured in FakeStore"))
        }
    }

    #[test]
    fn prefill_merges_config_over_saved_credentials_and_sets_remember() {
        let store = FakeStore::with_saved("music.example", "alice", "keyring-pw");

        // No config: takes saved server, username, and keyring password; remember stays true.
        let p = prefill_with(&Config::default(), false, &store)
            .now_or_never()
            .unwrap()
            .unwrap();
        assert_eq!(
            p,
            Prefill {
                server: "music.example".into(),
                username: "alice".into(),
                password: "keyring-pw".into(),
                remember: true,
            }
        );
        assert!(p.is_complete());

        // Config password overrides keyring and turns `remember` off.
        let cfg: Config = toml::from_str("password = \"cfg-pw\"").unwrap();
        let p = prefill_with(&cfg, false, &store)
            .now_or_never()
            .unwrap()
            .unwrap();
        assert_eq!(p.password, "cfg-pw");
        assert!(!p.remember);

        // Config server/username override saved values.
        let cfg: Config = toml::from_str("server = \"other.example\"\nusername = \"bob\"").unwrap();
        let p = prefill_with(&cfg, false, &store)
            .now_or_never()
            .unwrap()
            .unwrap();
        assert_eq!(p.server, "other.example");
        assert_eq!(p.username, "bob");
        assert_eq!(p.password, "");
        assert!(!p.is_complete());
    }

    #[test]
    fn prefill_broken_keyring_falls_back_to_empty_password() {
        let mut store = FakeStore::with_saved("https://music.example", "alice", "secret");
        store.fail_read = true;
        let p = prefill_with(&Config::default(), false, &store)
            .now_or_never()
            .unwrap()
            .unwrap();
        assert_eq!(p.server, "https://music.example");
        assert_eq!(p.username, "alice");
        assert_eq!(p.password, "");
        assert!(p.remember);
    }

    #[test]
    fn prefill_logout_forgets_saved_credentials_first() {
        let store = FakeStore::with_saved("https://music.example", "alice", "secret");
        let p = prefill_with(&Config::default(), true, &store)
            .now_or_never()
            .unwrap()
            .unwrap();
        assert_eq!(p.server, "");
        assert_eq!(p.username, "");
        assert_eq!(p.password, "");
        assert_eq!(store.load(), Saved::default());
        assert_eq!(
            store
                .password("https://music.example", "alice")
                .now_or_never()
                .unwrap()
                .unwrap(),
            None
        );

        // If forgetting fails on logout, prefill surfaces the error.
        let mut failing = FakeStore::with_saved("https://music.example", "alice", "secret");
        failing.fail_forget = Some("keyring unavailable".into());
        assert!(
            prefill_with(&Config::default(), true, &failing)
                .now_or_never()
                .unwrap()
                .is_err()
        );
    }

    #[cfg(feature = "backend-subsonic")]
    #[test]
    fn sign_in_normalizes_trims_and_turns_persistence_errors_into_warnings() {
        let store = FakeStore {
            fail_write: Some("no keyring".into()),
            ..FakeStore::default()
        };
        let session = sign_in_with(
            "  music.example/  ",
            "  alice  ",
            "pw".into(),
            Persist::Remember,
            |server, user, pw| async move {
                assert_eq!(server, "https://music.example");
                assert_eq!(user, "alice");
                assert_eq!(pw, "pw");
                Client::new(&server, &user, &pw)
            },
            |server, user, pw, persist| async move {
                assert_eq!(persist, Persist::Remember);
                store.remember(&server, &user, &pw).await
            },
        )
        .now_or_never()
        .unwrap()
        .unwrap();

        assert_eq!(
            session.warning.as_deref(),
            Some("signed in, but no keyring")
        );

        // Verification error aborts sign-in without touching persistence.
        let err = sign_in_with(
            "music.example",
            "alice",
            "bad".into(),
            Persist::Remember,
            |_, _, _| async { Err(anyhow!("wrong password")) },
            |_, _, _, _| async { panic!("must not persist on failed ping") },
        )
        .now_or_never()
        .unwrap();
        assert!(err.is_err());
    }

    #[test]
    fn resolve_active_provider_precedence() {
        let saved_jf = Saved {
            provider: Some("jellyfin".to_owned()),
            ..Saved::default()
        };

        // 1. Explicit config.provider wins over config.server and saved.provider.
        let cfg: Config =
            toml::from_str("provider = \" plex \"\nserver = \"https://sub.example\"\n").unwrap();
        assert_eq!(resolve_active_provider(&cfg, &saved_jf), "plex");

        // 2. Legacy config.server wins over saved.provider.
        let cfg: Config = toml::from_str("server = \"https://sub.example\"\n").unwrap();
        assert_eq!(resolve_active_provider(&cfg, &saved_jf), "subsonic");

        // Blank config.provider falls through to legacy config.server.
        let cfg: Config =
            toml::from_str("provider = \"   \"\nserver = \"https://sub.example\"\n").unwrap();
        assert_eq!(resolve_active_provider(&cfg, &saved_jf), "subsonic");

        // 3. Saved provider is used when neither config.provider nor config.server is set.
        assert_eq!(
            resolve_active_provider(&Config::default(), &saved_jf),
            "jellyfin"
        );

        // 4. Default is "subsonic".
        assert_eq!(
            resolve_active_provider(&Config::default(), &Saved::default()),
            "subsonic"
        );
    }

    #[cfg(feature = "backend-local")]
    #[tokio::test]
    async fn local_connect_and_auto_connect_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let store = FakeStore::default();

        let session = connect_with(
            AuthRequest::Local {
                paths: vec![dir.path().to_path_buf()],
            },
            Persist::Remember,
            &store,
        )
        .await
        .unwrap();
        assert_eq!(session.backend.id(), "local");
        assert!(session.warning.is_none());

        let saved = store.load();
        assert_eq!(saved.provider.as_deref(), Some("local"));
        assert_eq!(saved.path.as_deref(), dir.path().to_str());
        assert_eq!(saved.paths, vec![dir.path().to_string_lossy().into_owned()]);

        // Auto-connect picks up saved local provider when config is empty.
        let auto = auto_connect_with(&Config::default(), &store).await.unwrap();
        assert_eq!(auto.backend.id(), "local");

        // Config [providers.local] path works even with empty saved state.
        let cfg: Config = toml::from_str(&format!(
            "provider = \"local\"\n[providers.local]\npath = {:?}\n",
            dir.path().to_string_lossy()
        ))
        .unwrap();
        let from_cfg = auto_connect_with(&cfg, &FakeStore::default())
            .await
            .unwrap();
        assert_eq!(from_cfg.backend.id(), "local");

        // Legacy saved state with only `path` (empty `paths`) still auto-connects.
        let legacy_store = FakeStore {
            saved: Mutex::new(Saved {
                provider: Some("local".to_owned()),
                path: Some(dir.path().to_string_lossy().into_owned()),
                ..Saved::default()
            }),
            ..FakeStore::default()
        };
        let from_legacy = auto_connect_with(&Config::default(), &legacy_store)
            .await
            .unwrap();
        assert_eq!(from_legacy.backend.id(), "local");

        // Persist::Forget clears saved state.
        let _ = connect_with(
            AuthRequest::Local {
                paths: vec![dir.path().to_path_buf()],
            },
            Persist::Forget,
            &store,
        )
        .await
        .unwrap();
        assert_eq!(store.load(), Saved::default());
    }

    #[cfg(feature = "backend-local")]
    #[tokio::test]
    async fn local_multi_path_config_and_saved_paths_round_trip() {
        let tmp = tempfile::tempdir().unwrap();
        let dir_a = tmp.path().join("lib_a");
        let dir_b = tmp.path().join("lib_b");
        std::fs::create_dir_all(&dir_a).unwrap();
        std::fs::create_dir_all(&dir_b).unwrap();

        let store = FakeStore::default();
        let session = connect_with(
            AuthRequest::Local {
                paths: vec![dir_a.clone(), PathBuf::from("   "), dir_b.clone()],
            },
            Persist::Remember,
            &store,
        )
        .await
        .unwrap();
        assert_eq!(session.backend.id(), "local");

        let a_str = dir_a.to_string_lossy().into_owned();
        let b_str = dir_b.to_string_lossy().into_owned();
        let saved = store.load();
        assert_eq!(saved.provider.as_deref(), Some("local"));
        assert_eq!(saved.path.as_deref(), Some(a_str.as_str()));
        assert_eq!(saved.paths, vec![a_str.clone(), b_str.clone()]);

        // Auto-connect restores both paths from Saved.paths (matching multi-root cache_key).
        let restored = auto_connect_with(&Config::default(), &store).await.unwrap();
        assert_eq!(restored.backend.id(), "local");
        assert_eq!(restored.backend.cache_key(), session.backend.cache_key());

        // Auto-connect from TOML `[providers.local] paths = [...]` matches the same multi-root cache_key.
        let cfg: Config = toml::from_str(&format!(
            "provider = \"local\"\n[providers.local]\npaths = [{:?}, {:?}]\n",
            a_str, b_str
        ))
        .unwrap();
        let from_cfg = auto_connect_with(&cfg, &FakeStore::default())
            .await
            .unwrap();
        assert_eq!(from_cfg.backend.id(), "local");
        assert_eq!(from_cfg.backend.cache_key(), session.backend.cache_key());

        // Empty local paths list is rejected.
        assert!(
            connect_with(
                AuthRequest::Local {
                    paths: vec![PathBuf::from("  ")],
                },
                Persist::Keep,
                &store,
            )
            .await
            .is_err()
        );
    }

    #[cfg(feature = "backend-radio")]
    #[tokio::test]
    async fn radio_connect_and_auto_connect_round_trip() {
        let store = FakeStore::default();
        let session = connect_with(
            AuthRequest::Radio {
                api_url: Some(" https://de1.api.radio-browser.info ".to_owned()),
            },
            Persist::Remember,
            &store,
        )
        .await
        .unwrap();
        assert_eq!(session.backend.id(), "radio");
        assert!(session.warning.is_none());
        let expected_id = "radio:https://de1.api.radio-browser.info";
        assert_eq!(session.profile_id.as_deref(), Some(expected_id));
        let saved = store.load();
        assert_eq!(saved.provider.as_deref(), Some("radio"));
        assert_eq!(
            saved.server.as_deref(),
            Some("https://de1.api.radio-browser.info")
        );
        assert_eq!(saved.active_profile.as_deref(), Some(expected_id));
        assert_eq!(saved.profiles.len(), 1);
        assert_eq!(saved.profiles[0].id, expected_id);

        let cfg: Config = toml::from_str(
            r#"
provider = "radio"

[providers.radio]
api_url = "https://fi1.api.radio-browser.info"
stations = [
  { name = "SomaFM Groove Salad", url = "https://ice1.somafm.com/groovesalad-128-mp3" }
]
"#,
        )
        .unwrap();
        let auto = auto_connect_with(&cfg, &FakeStore::default())
            .await
            .unwrap();
        assert_eq!(auto.backend.id(), "radio");
    }

    #[cfg(all(feature = "backend-local", feature = "backend-radio"))]
    #[tokio::test]
    async fn multi_profile_list_switch_forget_and_auto_connect() {
        let tmp = tempfile::tempdir().unwrap();
        let dir_a = tmp.path().join("library_a");
        let dir_b = tmp.path().join("library_b");
        std::fs::create_dir_all(&dir_a).unwrap();
        std::fs::create_dir_all(&dir_b).unwrap();

        let store = FakeStore::default();

        // 1. Save Local Profile A.
        let sess_a = connect_with(
            AuthRequest::Local {
                paths: vec![dir_a.clone()],
            },
            Persist::Remember,
            &store,
        )
        .await
        .unwrap();
        let id_a = sess_a.profile_id.clone().expect("profile_id for Local A");

        // 2. Save Radio profile.
        let sess_radio = connect_with(
            AuthRequest::Radio { api_url: None },
            Persist::Remember,
            &store,
        )
        .await
        .unwrap();
        let id_radio = sess_radio.profile_id.clone().expect("profile_id for Radio");
        assert_eq!(id_radio, "radio:default");

        // 3. Save Local Profile B (separate directory set).
        let sess_b = connect_with(
            AuthRequest::Local {
                paths: vec![dir_b.clone(), dir_a.clone()],
            },
            Persist::Remember,
            &store,
        )
        .await
        .unwrap();
        let id_b = sess_b.profile_id.clone().expect("profile_id for Local B");
        assert_ne!(id_a, id_b);

        // `list_profiles_with` returns all 3 profiles and active = Local B.
        let (profiles, active) = list_profiles_with(&store);
        assert_eq!(profiles.len(), 3);
        assert_eq!(active.as_deref(), Some(id_b.as_str()));
        assert_eq!(profiles[0].id, id_a);
        assert_eq!(profiles[0].provider, "local");
        assert_eq!(profiles[0].paths, vec![dir_a.to_string_lossy().into_owned()]);
        assert_eq!(profiles[1].id, id_radio);
        assert_eq!(profiles[1].label, "Radio Browser");
        assert_eq!(profiles[1].detail, "40,000+ live stations");
        assert_eq!(profiles[2].id, id_b);
        assert!(profiles[2].label.ends_with("(+1)"));
        assert_eq!(profiles[2].paths.len(), 2);

        // `connect_profile_with` switches back to Local Profile A and updates `active_profile`.
        let switched = connect_profile_with(&id_a, &Config::default(), &store)
            .await
            .unwrap();
        assert_eq!(switched.backend.id(), "local");
        assert_eq!(switched.profile_id.as_deref(), Some(id_a.as_str()));
        assert_eq!(switched.backend.cache_key(), sess_a.backend.cache_key());
        let (_, active_after_switch) = list_profiles_with(&store);
        assert_eq!(active_after_switch.as_deref(), Some(id_a.as_str()));

        // `auto_connect_with` restores `active_profile` (Local A).
        let restored = auto_connect_with(&Config::default(), &store).await.unwrap();
        assert_eq!(restored.backend.id(), "local");
        assert_eq!(restored.profile_id.as_deref(), Some(id_a.as_str()));
        assert_eq!(restored.backend.cache_key(), sess_a.backend.cache_key());

        // `forget_profile_with` removes Local Profile B while keeping A and Radio intact.
        let (remaining, active_after_forget) = forget_profile_with(&id_b, &store).await.unwrap();
        assert_eq!(remaining.len(), 2);
        assert_eq!(remaining[0].id, id_a);
        assert_eq!(remaining[1].id, id_radio);
        assert_eq!(active_after_forget.as_deref(), Some(id_a.as_str()));

        // Unknown profile id errors on connect_profile_with.
        assert!(
            connect_profile_with("local:doesnotexist", &Config::default(), &store)
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn forget_profile_removes_keyring_secret_and_keeps_other_profiles() {
        let store = FakeStore::default();
        let sub_account =
            crate::credentials::subsonic_account_key("https://nav.example", "alice");
        let sub_id = crate::credentials::profile_id("subsonic", &sub_account);
        let jf_account =
            crate::credentials::jellyfin_account_key("https://jf.example", "bob");
        let jf_id = crate::credentials::profile_id("jellyfin", &jf_account);
        let plex_account = crate::credentials::plex_account_key("https://plex.example:32400");
        let plex_id = crate::credentials::profile_id("plex", &plex_account);

        store
            .remember_secret("subsonic", &sub_account, "sub-pw")
            .await
            .unwrap();
        store
            .remember_secret("jellyfin", &jf_account, "jf-tok")
            .await
            .unwrap();
        store
            .remember_secret("plex", &plex_account, "plex-tok")
            .await
            .unwrap();

        let mut saved = Saved::default();
        saved.upsert_profile(
            SavedProfile {
                id: sub_id.clone(),
                provider: "subsonic".to_owned(),
                server: Some("https://nav.example".to_owned()),
                username: Some("alice".to_owned()),
                ..SavedProfile::default()
            },
            true,
        );
        saved.upsert_profile(
            SavedProfile {
                id: jf_id.clone(),
                provider: "jellyfin".to_owned(),
                server: Some("https://jf.example".to_owned()),
                username: Some("bob".to_owned()),
                user_id: Some("uid-9".to_owned()),
                ..SavedProfile::default()
            },
            true,
        );
        saved.upsert_profile(
            SavedProfile {
                id: plex_id.clone(),
                provider: "plex".to_owned(),
                server: Some("https://plex.example:32400".to_owned()),
                ..SavedProfile::default()
            },
            true,
        );
        store.save_state(&saved).await.unwrap();

        // Summaries format clean labels & details and never leak secrets.
        let (summaries, active) = list_profiles_with(&store);
        assert_eq!(summaries.len(), 3);
        assert_eq!(active.as_deref(), Some(plex_id.as_str()));
        assert_eq!(summaries[0].label, "alice@nav.example");
        assert_eq!(summaries[0].detail, "https://nav.example");
        assert_eq!(summaries[1].label, "bob@jf.example");
        assert_eq!(summaries[2].label, "plex.example:32400");

        // Legacy `prefill_with` still finds Subsonic even while Plex is active!
        let pre = prefill_with(&Config::default(), false, &store)
            .await
            .unwrap();
        assert_eq!(pre.server, "https://nav.example");
        assert_eq!(pre.username, "alice");
        assert_eq!(pre.password, "sub-pw");

        // Forgetting Jellyfin removes only Jellyfin profile + its secret.
        let (after, active_after) = forget_profile_with(&jf_id, &store).await.unwrap();
        assert_eq!(after.len(), 2);
        assert_eq!(active_after.as_deref(), Some(plex_id.as_str()));
        assert_eq!(store.secret("jellyfin", &jf_account).await.unwrap(), None);
        assert_eq!(
            store.secret("subsonic", &sub_account).await.unwrap().as_deref(),
            Some("sub-pw")
        );
        assert_eq!(
            store.secret("plex", &plex_account).await.unwrap().as_deref(),
            Some("plex-tok")
        );

        // Legacy `prefill_with(..., logout=true)` forgets Subsonic without clobbering Plex!
        let logged_out = prefill_with(&Config::default(), true, &store)
            .await
            .unwrap();
        assert_eq!(logged_out.server, "");
        assert_eq!(store.secret("subsonic", &sub_account).await.unwrap(), None);
        let (final_profiles, final_active) = list_profiles_with(&store);
        assert_eq!(final_profiles.len(), 1);
        assert_eq!(final_profiles[0].id, plex_id);
        assert_eq!(final_active.as_deref(), Some(plex_id.as_str()));
    }

    #[test]
    fn ytmusic_profile_summary_formats_guest_file_cookie_and_custom_label() {
        let guest = SavedProfile {
            id: "ytmusic:guest".to_owned(),
            provider: "ytmusic".to_owned(),
            ..SavedProfile::default()
        };
        let guest_sum = ProfileSummary::from_saved(&guest);
        assert_eq!(guest_sum.label, "YouTube Music (Guest)");
        assert_eq!(guest_sum.detail, "Public catalog & radio");

        let file = SavedProfile {
            id: "ytmusic:file-12345678".to_owned(),
            provider: "ytmusic".to_owned(),
            path: Some("/tmp/ytm-cookies.txt".to_owned()),
            ..SavedProfile::default()
        };
        let file_sum = ProfileSummary::from_saved(&file);
        assert_eq!(file_sum.label, "YouTube Music (/tmp/ytm-cookies.txt)");
        assert_eq!(file_sum.detail, "/tmp/ytm-cookies.txt");

        let cookie = SavedProfile {
            id: "ytmusic:cookie-abcdef01".to_owned(),
            provider: "ytmusic".to_owned(),
            ..SavedProfile::default()
        };
        let cookie_sum = ProfileSummary::from_saved(&cookie);
        assert_eq!(cookie_sum.label, "YouTube Music (Account)");
        assert_eq!(cookie_sum.detail, "Signed in via cookies");

        let labeled = SavedProfile {
            label: Some("Work YTM".to_owned()),
            ..cookie
        };
        let labeled_sum = ProfileSummary::from_saved(&labeled);
        assert_eq!(labeled_sum.label, "Work YTM");
        assert_eq!(labeled_sum.detail, "Signed in via cookies");
    }

    #[cfg(feature = "backend-ytmusic")]
    async fn spawn_mock_ytmusic_server() -> (String, tokio::task::JoinHandle<()>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let _ = socket.read(&mut buf).await;
                    let body = r#"{"contents":{}}"#;
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = socket.write_all(resp.as_bytes()).await;
                    let _ = socket.shutdown().await;
                });
            }
        });
        (format!("http://{addr}"), handle)
    }

    #[cfg(feature = "backend-ytmusic")]
    #[tokio::test]
    async fn ytmusic_multi_profile_connect_switch_forget_and_auto_connect() {
        let (base_url, server) = spawn_mock_ytmusic_server().await;
        let tmp = tempfile::tempdir().unwrap();
        let cookies_file = tmp.path().join("cookies.txt");
        std::fs::write(
            &cookies_file,
            "# Netscape HTTP Cookie File\n.youtube.com\tTRUE\t/\tTRUE\t2147483647\tSAPISID\tfile-sap-1\n",
        )
        .unwrap();
        let cookies_path_str = cookies_file.to_string_lossy().into_owned();

        TEST_YTMUSIC_API_BASE
            .scope(base_url, async {
                let store = FakeStore::default();

                // 1. Guest login.
                let guest = connect_with(
                    AuthRequest::YtMusic {
                        cookies_path: None,
                        cookie_header: None,
                        browser: None,
                        yt_dlp: None,
                    },
                    Persist::Remember,
                    &store,
                )
                .await
                .unwrap();
                assert_eq!(guest.backend.id(), "ytmusic");
                assert_eq!(guest.profile_id.as_deref(), Some("ytmusic:guest"));
                assert!(!guest.backend.capabilities().browse_artists);
                assert!(store.passwords.lock().unwrap().is_empty());

                // 2. Cookies file login.
                let file_sess = connect_with(
                    AuthRequest::YtMusic {
                        cookies_path: Some(cookies_path_str.clone()),
                        cookie_header: None,
                        browser: None,
                        yt_dlp: None,
                    },
                    Persist::Remember,
                    &store,
                )
                .await
                .unwrap();
                let file_id = file_sess.profile_id.clone().unwrap();
                assert!(file_id.starts_with("ytmusic:file-"));
                assert!(file_sess.backend.capabilities().browse_artists);
                assert!(store.passwords.lock().unwrap().is_empty());

                // 3. Two distinct cookie-header accounts save as separate profiles with keyring secrets.
                let acc1_header = "Cookie: SAPISID=acct-one-sap; SID=s1";
                let acc1 = connect_with(
                    AuthRequest::YtMusic {
                        cookies_path: None,
                        cookie_header: Some(acc1_header.to_owned()),
                        browser: None,
                        yt_dlp: None,
                    },
                    Persist::Remember,
                    &store,
                )
                .await
                .unwrap();
                let acc1_id = acc1.profile_id.clone().unwrap();
                assert!(acc1_id.starts_with("ytmusic:cookie-"));
                assert!(acc1.backend.capabilities().browse_artists);

                let acc2_header = "SAPISID=acct-two-sap; SID=s2";
                let acc2 = connect_with(
                    AuthRequest::YtMusic {
                        cookies_path: None,
                        cookie_header: Some(acc2_header.to_owned()),
                        browser: None,
                        yt_dlp: None,
                    },
                    Persist::Remember,
                    &store,
                )
                .await
                .unwrap();
                let acc2_id = acc2.profile_id.clone().unwrap();
                assert!(acc2_id.starts_with("ytmusic:cookie-"));
                assert_ne!(acc1_id, acc2_id);

                // Re-pasting the same account's cookies (without "Cookie:" prefix) updates in place.
                let acc1_again = connect_with(
                    AuthRequest::YtMusic {
                        cookies_path: None,
                        cookie_header: Some("SAPISID=acct-one-sap; SID=s1-refreshed".to_owned()),
                        browser: None,
                        yt_dlp: None,
                    },
                    Persist::Remember,
                    &store,
                )
                .await
                .unwrap();
                assert_eq!(acc1_again.profile_id.as_deref(), Some(acc1_id.as_str()));

                let (profiles, active) = list_profiles_with(&store);
                assert_eq!(profiles.len(), 4);
                assert_eq!(active.as_deref(), Some(acc1_id.as_str()));

                // Keyring holds both cookie-header secrets.
                let acc1_acct = acc1_id.strip_prefix("ytmusic:").unwrap();
                let acc2_acct = acc2_id.strip_prefix("ytmusic:").unwrap();
                assert_eq!(
                    store.secret("ytmusic", acc1_acct).await.unwrap().as_deref(),
                    Some("SAPISID=acct-one-sap; SID=s1-refreshed")
                );
                assert_eq!(
                    store.secret("ytmusic", acc2_acct).await.unwrap().as_deref(),
                    Some(acc2_header)
                );

                // Switching saved profiles restores Guest, File, and Cookie-Header accounts.
                let switched_guest = connect_profile_with("ytmusic:guest", &Config::default(), &store)
                    .await
                    .unwrap();
                assert!(!switched_guest.backend.capabilities().browse_artists);

                let switched_file = connect_profile_with(&file_id, &Config::default(), &store)
                    .await
                    .unwrap();
                assert!(switched_file.backend.capabilities().browse_artists);

                let switched_acc2 = connect_profile_with(&acc2_id, &Config::default(), &store)
                    .await
                    .unwrap();
                assert!(switched_acc2.backend.capabilities().browse_artists);

                // Auto-connect with explicit `[providers.ytmusic]` uses saved active profile + keyring.
                let cfg_provider_only: Config = toml::from_str("provider = \"ytmusic\"\n").unwrap();
                let auto_saved = auto_connect_with(&cfg_provider_only, &store).await.unwrap();
                assert_eq!(auto_saved.profile_id.as_deref(), Some(acc2_id.as_str()));
                assert!(auto_saved.backend.capabilities().browse_artists);

                // Auto-connect with `[providers.ytmusic]` and no saved state falls back to Guest.
                let auto_guest = auto_connect_with(&cfg_provider_only, &FakeStore::default())
                    .await
                    .unwrap();
                assert_eq!(auto_guest.backend.id(), "ytmusic");
                assert!(!auto_guest.backend.capabilities().browse_artists);

                // Auto-connect with `[providers.ytmusic]` `cookies_path` and `cookie` config keys.
                let cfg_file: Config = toml::from_str(&format!(
                    "provider = \"ytmusic\"\n[providers.ytmusic]\ncookies_path = {:?}\nyt_dlp = \"/usr/bin/yt-dlp\"\n",
                    cookies_path_str
                ))
                .unwrap();
                let auto_file = auto_connect_with(&cfg_file, &store).await.unwrap();
                assert_eq!(auto_file.profile_id.as_deref(), Some(file_id.as_str()));
                assert!(auto_file.backend.capabilities().browse_artists);

                let cfg_cookie: Config = toml::from_str(
                    "provider = \"ytmusic\"\n[providers.ytmusic]\ncookie = \"SAPISID=acct-two-sap; SID=cfg\"\n",
                )
                .unwrap();
                let auto_cookie = auto_connect_with(&cfg_cookie, &store).await.unwrap();
                assert_eq!(auto_cookie.profile_id.as_deref(), Some(acc2_id.as_str()));
                assert!(auto_cookie.backend.capabilities().browse_artists);

                // Forgetting acc1 removes its keyring secret while keeping acc2, file, and guest.
                let (after, _) = forget_profile_with(&acc1_id, &store).await.unwrap();
                assert_eq!(after.len(), 3);
                assert_eq!(store.secret("ytmusic", acc1_acct).await.unwrap(), None);
                assert_eq!(
                    store.secret("ytmusic", acc2_acct).await.unwrap().as_deref(),
                    Some(acc2_header)
                );
            })
            .await;

        server.abort();
    }

    #[cfg(all(unix, feature = "backend-ytmusic"))]
    #[tokio::test]
    async fn ytmusic_browser_import_saves_managed_file_and_forget_cleans_only_managed_files() {
        use std::os::unix::fs::PermissionsExt;

        let (base_url, server) = spawn_mock_ytmusic_server().await;
        let tmp = tempfile::tempdir().unwrap();
        let state_dir = tmp.path().join("state");
        std::fs::create_dir_all(&state_dir).unwrap();

        let user_cookies = tmp.path().join("cookies.txt");
        std::fs::write(
            &user_cookies,
            "# Netscape HTTP Cookie File\n.youtube.com\tTRUE\t/\tTRUE\t2147483647\tSAPISID\tuser_sap\n",
        )
        .unwrap();

        let fake_yt_dlp = tmp.path().join("fake-yt-dlp.sh");
        std::fs::write(
            &fake_yt_dlp,
            "#!/bin/sh\n\
             cookies_file=\"\"\n\
             while [ $# -gt 0 ]; do\n\
               if [ \"$1\" = \"--cookies\" ]; then\n\
                 shift\n\
                 cookies_file=\"$1\"\n\
               fi\n\
               shift\n\
             done\n\
             cat <<'EOF' > \"$cookies_file\"\n\
             # Netscape HTTP Cookie File\n\
             bank.example\tFALSE\t/\tTRUE\t2147483647\tSECRET\tnever_persist\n\
             .youtube.com\tTRUE\t/\tTRUE\t2147483647\tSAPISID\tbrowser_sap_1\n\
             EOF\n",
        )
        .unwrap();
        std::fs::set_permissions(&fake_yt_dlp, std::fs::Permissions::from_mode(0o755)).unwrap();
        let yt_dlp_str = fake_yt_dlp.to_string_lossy().into_owned();

        TEST_YTMUSIC_API_BASE
            .scope(base_url, async {
                let store = FakeStore {
                    state_dir: Some(state_dir.clone()),
                    ..FakeStore::default()
                };

                // 1. Import from Chrome and Brave; both persist as distinct managed profiles.
                let chrome_sess = connect_with(
                    AuthRequest::YtMusic {
                        cookies_path: None,
                        cookie_header: None,
                        browser: Some("chrome".to_owned()),
                        yt_dlp: Some(yt_dlp_str.clone()),
                    },
                    Persist::Remember,
                    &store,
                )
                .await
                .unwrap();
                assert_eq!(
                    chrome_sess.profile_id.as_deref(),
                    Some("ytmusic:browser-chrome")
                );
                assert!(chrome_sess.warning.is_none());

                let managed_chrome = state_dir.join("ytmusic-browser-chrome.cookies.txt");
                assert!(managed_chrome.is_file());
                let saved_text = std::fs::read_to_string(&managed_chrome).unwrap();
                assert!(saved_text.contains("browser_sap_1"));
                assert!(!saved_text.contains("bank.example"));

                let brave_sess = connect_with(
                    AuthRequest::YtMusic {
                        cookies_path: None,
                        cookie_header: None,
                        browser: Some("brave".to_owned()),
                        yt_dlp: Some(yt_dlp_str.clone()),
                    },
                    Persist::Remember,
                    &store,
                )
                .await
                .unwrap();
                assert_eq!(
                    brave_sess.profile_id.as_deref(),
                    Some("ytmusic:browser-brave")
                );
                let managed_brave = state_dir.join("ytmusic-browser-brave.cookies.txt");
                assert!(managed_brave.is_file());

                // 2. Also save a user-supplied ~/cookies.txt profile.
                let user_sess = connect_with(
                    AuthRequest::YtMusic {
                        cookies_path: Some(user_cookies.to_string_lossy().into_owned()),
                        cookie_header: None,
                        browser: None,
                        yt_dlp: None,
                    },
                    Persist::Remember,
                    &store,
                )
                .await
                .unwrap();
                let user_id = user_sess.profile_id.clone().unwrap();

                let (profiles, _) = list_profiles_with(&store);
                assert_eq!(profiles.len(), 3);
                assert_eq!(profiles[0].id, "ytmusic:browser-chrome");
                assert_eq!(profiles[0].label, "YouTube Music (Chrome)");
                assert_eq!(profiles[0].detail, "Imported from browser");

                // 3. Auto-connect with `[providers.ytmusic] browser = "chrome"` works.
                let cfg: Config = toml::from_str(&format!(
                    "provider = \"ytmusic\"\n[providers.ytmusic]\nbrowser = \"chrome\"\nyt_dlp = {:?}\n",
                    yt_dlp_str
                ))
                .unwrap();
                let auto = auto_connect_with(&cfg, &store).await.unwrap();
                assert_eq!(auto.profile_id.as_deref(), Some("ytmusic:browser-chrome"));
                assert!(auto.backend.capabilities().browse_artists);

                // 4. Forgetting `ytmusic:browser-chrome` deletes ONLY its managed cookie file.
                let (after, _) = forget_profile_with("ytmusic:browser-chrome", &store)
                    .await
                    .unwrap();
                assert_eq!(after.len(), 2);
                assert!(!managed_chrome.exists());
                assert!(managed_brave.exists());
                assert!(user_cookies.exists());

                // 5. Forgetting user-supplied `cookies.txt` profile NEVER deletes user's file!
                let (after_user, _) = forget_profile_with(&user_id, &store).await.unwrap();
                assert_eq!(after_user.len(), 1);
                assert!(user_cookies.exists());

                // 6. Persist::Keep does not create a managed cookie file on disk.
                let firefox_sess = connect_with(
                    AuthRequest::YtMusic {
                        cookies_path: None,
                        cookie_header: None,
                        browser: Some("firefox".to_owned()),
                        yt_dlp: Some(yt_dlp_str.clone()),
                    },
                    Persist::Keep,
                    &store,
                )
                .await
                .unwrap();
                assert!(firefox_sess.backend.capabilities().browse_artists);
                assert!(!state_dir.join("ytmusic-browser-firefox.cookies.txt").exists());
            })
            .await;

        server.abort();
    }

    struct StubOmniChildBackend {
        cache_key: String,
    }

    impl MusicBackend for StubOmniChildBackend {
        fn id(&self) -> &'static str {
            "stub"
        }
        fn display_name(&self) -> &'static str {
            "Stub"
        }
        fn cache_key(&self) -> String {
            self.cache_key.clone()
        }
        fn capabilities(&self) -> crate::backend::BackendCapabilities {
            crate::backend::BackendCapabilities::all()
        }
        fn open_song<'a>(
            &'a self,
            _song: &'a crate::model::Song,
        ) -> crate::backend::BoxFuture<'a, Result<crate::backend::AudioSource>> {
            Box::pin(std::future::ready(Err(anyhow!("stub"))))
        }
    }

    #[tokio::test]
    async fn connect_omni_reuses_existing_tolerates_partial_failure_and_persists_mode() {
        let store = FakeStore::default();
        {
            let mut saved = store.saved.lock().unwrap();
            saved.upsert_profile(
                SavedProfile {
                    id: "subsonic:alice@https://ok.example".to_owned(),
                    provider: "subsonic".to_owned(),
                    label: Some("Home Subsonic".to_owned()),
                    server: Some("https://ok.example".to_owned()),
                    username: Some("alice".to_owned()),
                    ..SavedProfile::default()
                },
                true,
            );
            saved.upsert_profile(
                SavedProfile {
                    id: "subsonic:bob@https://broken.example".to_owned(),
                    provider: "subsonic".to_owned(),
                    label: Some("Broken Server".to_owned()),
                    server: Some("https://broken.example".to_owned()),
                    username: Some("bob".to_owned()),
                    ..SavedProfile::default()
                },
                false,
            );
            saved.upsert_profile(
                SavedProfile {
                    id: "radio:default".to_owned(),
                    provider: "radio".to_owned(),
                    ..SavedProfile::default()
                },
                false,
            );
            // Exclude radio:default so only the two subsonic profiles are included.
            saved.set_omni_profile_enabled("radio:default", false);
        }

        // Pre-populate `existing` with the healthy child; broken child has no password so fails.
        let mut existing: HashMap<String, Arc<dyn MusicBackend>> = HashMap::new();
        existing.insert(
            "subsonic:alice@https://ok.example".to_owned(),
            Arc::new(StubOmniChildBackend {
                cache_key: "reused-a".to_owned(),
            }),
        );

        let session = connect_omni_with(&Config::default(), existing, true, &store)
            .await
            .unwrap();
        assert_eq!(session.profile_id.as_deref(), Some(OMNI_PROFILE_ID));
        assert_eq!(session.backend.id(), OMNI_PROFILE_ID);
        assert_eq!(session.backend.omni_profiles().len(), 1);
        assert_eq!(
            session.backend.omni_profiles()[0].id,
            "subsonic:alice@https://ok.example"
        );
        assert_eq!(session.backend.omni_profiles()[0].label, "Home Subsonic");
        let warning = session
            .warning
            .expect("broken child should produce a warning");
        assert!(warning.contains("Broken Server"));

        // `persist_mode = true` saved omni_mode = true while preserving exclusions.
        let (omni_mode, excluded) = omni_state_with(&store);
        assert!(omni_mode);
        assert_eq!(excluded, vec!["radio:default".to_owned()]);

        // If all profiles are excluded, connect_omni returns an error.
        {
            let mut saved = store.saved.lock().unwrap();
            saved.set_omni_profile_enabled("subsonic:alice@https://ok.example", false);
            saved.set_omni_profile_enabled("subsonic:bob@https://broken.example", false);
        }
        let err = connect_omni_with(&Config::default(), HashMap::new(), false, &store)
            .await
            .err()
            .expect("expected error when all profiles excluded");
        assert!(err.to_string().contains("excluded"));
    }

    #[cfg(all(feature = "backend-local", feature = "backend-radio"))]
    #[tokio::test]
    async fn auto_connect_uses_omni_when_enabled_and_falls_back_on_failure() {
        let dir = tempfile::tempdir().unwrap();
        let path_str = dir.path().to_string_lossy().into_owned();
        let local_id = crate::credentials::profile_id(
            "local",
            &crate::credentials::local_account_key(std::slice::from_ref(&path_str)),
        );
        let radio_id =
            crate::credentials::profile_id("radio", &crate::credentials::radio_account_key(None));

        let store = FakeStore::default();
        {
            let mut saved = store.saved.lock().unwrap();
            saved.upsert_profile(
                SavedProfile {
                    id: local_id.clone(),
                    provider: "local".to_owned(),
                    path: Some(path_str.clone()),
                    paths: vec![path_str],
                    ..SavedProfile::default()
                },
                true,
            );
            saved.upsert_profile(
                SavedProfile {
                    id: radio_id.clone(),
                    provider: "radio".to_owned(),
                    ..SavedProfile::default()
                },
                false,
            );
            saved.set_omni_mode(true);
        }

        // Auto-connect enters Omni mode with both profiles.
        let session = auto_connect_with(&Config::default(), &store).await.unwrap();
        assert_eq!(session.profile_id.as_deref(), Some(OMNI_PROFILE_ID));
        assert_eq!(session.backend.id(), OMNI_PROFILE_ID);
        assert_eq!(session.backend.omni_profiles().len(), 2);

        // If all profiles are excluded (so Omni fails), auto_connect falls back to active profile.
        {
            let mut saved = store.saved.lock().unwrap();
            saved.set_omni_profile_enabled(&local_id, false);
            saved.set_omni_profile_enabled(&radio_id, false);
        }
        let fallback = auto_connect_with(&Config::default(), &store).await.unwrap();
        assert_eq!(fallback.profile_id.as_deref(), Some(local_id.as_str()));
        assert_eq!(fallback.backend.id(), "local");
    }
}
