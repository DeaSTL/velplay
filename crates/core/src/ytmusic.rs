//! YouTube Music InnerTube + yt-dlp audio backend.

use crate::backend::{
    AudioSource, AuthKind, BackendCapabilities, BoxFuture, MusicBackend, ProviderDescriptor,
};
use crate::login::BrowserOption;
use crate::model::{Album, AlbumList, Artist, ArtistInfo, Found, Playlist, Song, StarKind};
use anyhow::{Context, Result, anyhow, bail};
use bytes::Bytes;
use reqwest::header::{
    AUTHORIZATION, CONTENT_TYPE, COOKIE, HeaderMap, HeaderName, HeaderValue, ORIGIN, RANGE,
    REFERER, USER_AGENT,
};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use std::collections::{HashMap, HashSet, VecDeque};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tempfile::NamedTempFile;

const DEFAULT_API_BASE: &str = "https://music.youtube.com";
const DEFAULT_ORIGIN: &str = "https://music.youtube.com";
const INNERTUBE_CLIENT_NAME_HEADER: &str = "67";
const INNERTUBE_CLIENT_NAME: &str = "WEB_REMIX";
const INNERTUBE_CLIENT_VERSION: &str = "1.20260301.01.00";
const ANDROID_MUSIC_CLIENT_NAME: &str = "ANDROID_MUSIC";
const ANDROID_MUSIC_CLIENT_VERSION: &str = "7.29.52";
const IOS_CLIENT_NAME: &str = "IOS";
const IOS_CLIENT_VERSION: &str = "20.10.4";
const BROWSER_USER_AGENT: &str = "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/133.0.0.0 Safari/537.36";

const YT_DLP_AUDIO_FORMAT: &str = "bestaudio[protocol=https][ext=m4a]/bestaudio[protocol=https][acodec^=mp4a]/bestaudio[ext=m4a]/bestaudio[acodec^=mp4a]/140/bestaudio";

const SEARCH_PARAMS_ARTISTS: &str = "EgWKAQIgAWoMEAMQBBAJEAoQBRAV";
const SEARCH_PARAMS_ALBUMS: &str = "EgWKAQIYAWoMEAMQBBAJEAoQBRAV";
const SEARCH_PARAMS_SONGS: &str = "EgWKAQIIAWoMEAMQBBAJEAoQBRAV";

const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const STREAM_CONNECT_TIMEOUT: Duration = Duration::from_secs(20);
const DEFAULT_GOOGLEVIDEO_CHUNK_SIZE: u64 = 10_485_760;
const MAX_COVER_ART_BYTES: usize = 10 * 1024 * 1024;
const MAX_JSON_DEPTH: usize = 64;
const URL_CACHE_CAP: usize = 32;
const URL_CACHE_MAX_TTL: Duration = Duration::from_secs(4 * 60 * 60);
const URL_EXPIRE_SAFETY_MARGIN_SECS: u64 = 5 * 60;

/// Capabilities advertised by the YouTube Music backend.
///
/// Guest mode (`authenticated == false`) hides personal-library tabs
/// (`browse_artists`, `playlists`, `starred`) while keeping Home, Albums,
/// Search, Artist/Album detail views, Endless Mix, and playback enabled.
pub const fn capabilities(authenticated: bool) -> BackendCapabilities {
    BackendCapabilities {
        browse_home: true,
        browse_artists: authenticated,
        browse_albums: true,
        playlists: authenticated,
        starred: authenticated,
        radio: false,
        search: true,
        similar_mix: true,
        scrobble: false,
        warm_prefetch: true,
    }
}

/// Static descriptor for the YouTube Music provider.
pub fn descriptor() -> ProviderDescriptor {
    ProviderDescriptor {
        id: "ytmusic".to_owned(),
        name: "YouTube Music".to_owned(),
        auth: AuthKind::Token,
        capabilities: capabilities(true),
    }
}

/// Expand a leading `~` or `~/` using the current user's home directory.
pub fn expand_path(raw: &str) -> PathBuf {
    let trimmed = raw.trim();
    if trimmed == "~"
        && let Some(home) = dirs::home_dir()
    {
        return home;
    }
    if let Some(rest) = trimmed.strip_prefix("~/")
        && let Some(home) = dirs::home_dir()
    {
        return home.join(rest);
    }
    PathBuf::from(trimmed)
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

fn resolve_yt_dlp_binary_in(configured: Option<&str>, local_bin: Option<&Path>) -> String {
    if let Some(raw) = configured.map(str::trim).filter(|s| !s.is_empty()) {
        return expand_path(raw).to_string_lossy().into_owned();
    }
    if let Some(dir) = local_bin {
        let candidate = dir.join("yt-dlp");
        if is_executable_file(&candidate) {
            return candidate.to_string_lossy().into_owned();
        }
    }
    "yt-dlp".to_owned()
}

/// Resolve the `yt-dlp` binary path, expanding leading `~` for configured paths
/// and preferring an executable `~/.local/bin/yt-dlp` when unset.
pub fn resolve_yt_dlp_binary(configured: Option<&str>) -> String {
    let local_bin = dirs::home_dir().map(|h| h.join(".local/bin"));
    resolve_yt_dlp_binary_in(configured, local_bin.as_deref())
}

fn find_executable_in_dirs(name: &str, dirs: &[PathBuf]) -> bool {
    dirs.iter().any(|dir| is_executable_file(&dir.join(name)))
}

fn detect_js_runtime_arg_in(dirs: &[PathBuf]) -> Option<&'static str> {
    if find_executable_in_dirs("deno", dirs) {
        None
    } else if find_executable_in_dirs("node", dirs) {
        Some("node")
    } else {
        None
    }
}

/// Detect whether `yt-dlp` should be passed `--js-runtimes node` by inspecting
/// `PATH` via pure filesystem checks (zero subprocesses).
fn detect_js_runtime_arg() -> Option<&'static str> {
    let path_var = std::env::var_os("PATH")?;
    let dirs: Vec<PathBuf> = std::env::split_paths(&path_var).collect();
    detect_js_runtime_arg_in(&dirs)
}

fn looks_like_unknown_js_runtimes_flag(stderr: &str) -> bool {
    let lower = stderr.to_ascii_lowercase();
    (lower.contains("--js-runtimes") || lower.contains("--remote-components"))
        && (lower.contains("no such option")
            || lower.contains("unrecognized")
            || lower.contains("unknown option"))
}

fn is_403_message(msg: &str) -> bool {
    let lower = msg.to_ascii_lowercase();
    lower.contains("403 forbidden")
        || lower.contains("http error 403")
        || lower.contains("http 403")
        || lower.contains("status 403")
}

fn is_410_message(msg: &str) -> bool {
    let lower = msg.to_ascii_lowercase();
    lower.contains("410 gone")
        || lower.contains("http error 410")
        || lower.contains("http 410")
        || lower.contains("status 410")
}

fn extract_url_expire_unix(url: &str) -> Option<u64> {
    let query = url.split_once('?')?.1.split('#').next()?;
    for pair in query.split('&') {
        let Some((k, v)) = pair.split_once('=') else {
            continue;
        };
        if k == "expire" {
            return v.trim().parse::<u64>().ok();
        }
    }
    None
}

fn compute_stream_ttl(url: &str, now_unix: u64) -> Duration {
    match extract_url_expire_unix(url) {
        Some(expire) => {
            let remaining = expire
                .saturating_sub(now_unix)
                .saturating_sub(URL_EXPIRE_SAFETY_MARGIN_SECS);
            Duration::from_secs(remaining).min(URL_CACHE_MAX_TTL)
        }
        None => URL_CACHE_MAX_TTL,
    }
}

/// Compute a FIPS 180-4 SHA-1 digest and return it as 40 lowercase hex chars.
pub fn sha1_hex(data: &[u8]) -> String {
    let mut h0: u32 = 0x6745_2301;
    let mut h1: u32 = 0xEFCD_AB89;
    let mut h2: u32 = 0x98BA_DCFE;
    let mut h3: u32 = 0x1032_5476;
    let mut h4: u32 = 0xC3D2_E1F0;

    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut msg = Vec::with_capacity(data.len() + 72);
    msg.extend_from_slice(data);
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());

    let mut w = [0u32; 80];
    for chunk in msg.as_chunks::<64>().0 {
        for (i, word) in chunk.as_chunks::<4>().0.iter().enumerate() {
            w[i] = u32::from_be_bytes(*word);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }

        let (mut a, mut b, mut c, mut d, mut e) = (h0, h1, h2, h3, h4);
        for (i, &wi) in w.iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | ((!b) & d), 0x5A82_7999u32),
                20..=39 => (b ^ c ^ d, 0x6ED9_EBA1u32),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1B_BCDC),
                _ => (b ^ c ^ d, 0xCA62_C1D6),
            };
            let temp = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(wi);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = temp;
        }

        h0 = h0.wrapping_add(a);
        h1 = h1.wrapping_add(b);
        h2 = h2.wrapping_add(c);
        h3 = h3.wrapping_add(d);
        h4 = h4.wrapping_add(e);
    }

    format!("{h0:08x}{h1:08x}{h2:08x}{h3:08x}{h4:08x}")
}

/// Extract `SAPISID` (falling back to `__Secure-3PAPISID`) from a `Cookie` header.
pub fn extract_sapisid(cookie_header: &str) -> Option<String> {
    let mut fallback = None;
    for part in cookie_header.split(';') {
        let Some((name, value)) = part.trim().split_once('=') else {
            continue;
        };
        let name = name.trim();
        let value = value.trim();
        if value.is_empty() {
            continue;
        }
        if name == "SAPISID" {
            return Some(value.to_owned());
        }
        if name == "__Secure-3PAPISID" && fallback.is_none() {
            fallback = Some(value.to_owned());
        }
    }
    fallback
}

/// Build the Google `Authorization: SAPISIDHASH <ts>_<sha1>` header value.
pub fn sapisidhash_header(sapisid: &str, origin: &str, unix_secs: u64) -> String {
    let input = format!("{unix_secs} {sapisid} {origin}");
    format!("SAPISIDHASH {unix_secs}_{}", sha1_hex(input.as_bytes()))
}

const ALLOWED_BROWSER_IDS: &[&str] = &[
    "firefox", "zen", "chrome", "brave", "chromium", "vivaldi", "edge", "opera", "whale",
];

enum ProfileRoot {
    Home(&'static str),
    Config(&'static str),
}

struct BrowserProfileLocation {
    root: ProfileRoot,
    /// True when `yt-dlp` does not auto-discover this directory and requires
    /// an explicit `<base_browser>:<dir>` spec.
    explicit_dir_spec: bool,
}

struct BrowserSpecDef {
    id: &'static str,
    name: &'static str,
    yt_dlp_base: &'static str,
    locations: &'static [BrowserProfileLocation],
}

const DETECTABLE_BROWSERS: &[BrowserSpecDef] = &[
    BrowserSpecDef {
        id: "firefox",
        name: "Firefox",
        yt_dlp_base: "firefox",
        locations: &[
            BrowserProfileLocation {
                root: ProfileRoot::Home(".mozilla/firefox"),
                explicit_dir_spec: false,
            },
            BrowserProfileLocation {
                root: ProfileRoot::Config("mozilla/firefox"),
                explicit_dir_spec: true,
            },
            BrowserProfileLocation {
                root: ProfileRoot::Home(".var/app/org.mozilla.firefox/.mozilla/firefox"),
                explicit_dir_spec: true,
            },
            BrowserProfileLocation {
                root: ProfileRoot::Home(".var/app/org.mozilla.firefox/config/mozilla/firefox"),
                explicit_dir_spec: true,
            },
            BrowserProfileLocation {
                root: ProfileRoot::Home("snap/firefox/common/.mozilla/firefox"),
                explicit_dir_spec: true,
            },
        ],
    },
    BrowserSpecDef {
        id: "zen",
        name: "Zen",
        yt_dlp_base: "firefox",
        locations: &[
            BrowserProfileLocation {
                root: ProfileRoot::Home(".zen"),
                explicit_dir_spec: true,
            },
            BrowserProfileLocation {
                root: ProfileRoot::Config("zen"),
                explicit_dir_spec: true,
            },
            BrowserProfileLocation {
                root: ProfileRoot::Home(".var/app/app.zen_browser.zen/.zen"),
                explicit_dir_spec: true,
            },
        ],
    },
    BrowserSpecDef {
        id: "chrome",
        name: "Chrome",
        yt_dlp_base: "chrome",
        locations: &[
            BrowserProfileLocation {
                root: ProfileRoot::Config("google-chrome"),
                explicit_dir_spec: false,
            },
            BrowserProfileLocation {
                root: ProfileRoot::Home(".var/app/com.google.Chrome/.config/google-chrome"),
                explicit_dir_spec: true,
            },
        ],
    },
    BrowserSpecDef {
        id: "brave",
        name: "Brave",
        yt_dlp_base: "brave",
        locations: &[
            BrowserProfileLocation {
                root: ProfileRoot::Config("BraveSoftware/Brave-Browser"),
                explicit_dir_spec: false,
            },
            BrowserProfileLocation {
                root: ProfileRoot::Home(
                    ".var/app/com.brave.Browser/.config/BraveSoftware/Brave-Browser",
                ),
                explicit_dir_spec: true,
            },
        ],
    },
    BrowserSpecDef {
        id: "chromium",
        name: "Chromium",
        yt_dlp_base: "chromium",
        locations: &[
            BrowserProfileLocation {
                root: ProfileRoot::Config("chromium"),
                explicit_dir_spec: false,
            },
            BrowserProfileLocation {
                root: ProfileRoot::Home(".var/app/org.chromium.Chromium/.config/chromium"),
                explicit_dir_spec: true,
            },
        ],
    },
    BrowserSpecDef {
        id: "vivaldi",
        name: "Vivaldi",
        yt_dlp_base: "vivaldi",
        locations: &[BrowserProfileLocation {
            root: ProfileRoot::Config("vivaldi"),
            explicit_dir_spec: false,
        }],
    },
    BrowserSpecDef {
        id: "edge",
        name: "Edge",
        yt_dlp_base: "edge",
        locations: &[BrowserProfileLocation {
            root: ProfileRoot::Config("microsoft-edge"),
            explicit_dir_spec: false,
        }],
    },
    BrowserSpecDef {
        id: "opera",
        name: "Opera",
        yt_dlp_base: "opera",
        locations: &[BrowserProfileLocation {
            root: ProfileRoot::Config("opera"),
            explicit_dir_spec: false,
        }],
    },
];

fn location_path(loc: &BrowserProfileLocation, home: &Path, config_dir: &Path) -> PathBuf {
    match loc.root {
        ProfileRoot::Home(rel) => home.join(rel),
        ProfileRoot::Config(rel) => config_dir.join(rel),
    }
}

/// Detect installed Linux browsers via pure `Path::is_dir()` checks without
/// ever reading any browser profile or cookie database.
pub fn detect_browsers() -> Vec<BrowserOption> {
    let Some(home) = dirs::home_dir() else {
        return Vec::new();
    };
    let config_dir = dirs::config_dir().unwrap_or_else(|| home.join(".config"));
    detect_browsers_in(&home, &config_dir)
}

/// Testable browser detector inspecting standard and Flatpak/Snap profile
/// directories under `home` and `config_dir` via pure `Path::is_dir()` checks.
pub fn detect_browsers_in(home: &Path, config_dir: &Path) -> Vec<BrowserOption> {
    let mut found = Vec::new();
    let mut seen = HashSet::new();
    for def in DETECTABLE_BROWSERS {
        let present = def
            .locations
            .iter()
            .any(|loc| location_path(loc, home, config_dir).is_dir());
        if present && seen.insert(def.id) {
            found.push(BrowserOption {
                id: def.id.to_owned(),
                name: def.name.to_owned(),
            });
        }
    }
    found
}

fn canonical_browser_id(browser_id: &str) -> Result<&'static str> {
    let trimmed = browser_id.trim();
    if trimmed.is_empty() || trimmed.starts_with('-') {
        bail!("invalid browser identifier {browser_id:?}");
    }
    ALLOWED_BROWSER_IDS
        .iter()
        .copied()
        .find(|allowed| allowed.eq_ignore_ascii_case(trimmed))
        .ok_or_else(|| {
            anyhow!(
                "unsupported browser {browser_id:?}; supported browsers: {}",
                ALLOWED_BROWSER_IDS.join(", ")
            )
        })
}

/// Validate `browser_id` against the strict allowlist and resolve
/// `(display_name, yt_dlp_spec)` for `--cookies-from-browser`.
pub fn resolve_browser_spec(browser_id: &str) -> Result<(String, String)> {
    let home = dirs::home_dir();
    let config_dir = dirs::config_dir().or_else(|| home.as_ref().map(|h| h.join(".config")));
    resolve_browser_spec_in(browser_id, home.as_deref(), config_dir.as_deref())
}

fn resolve_browser_spec_in(
    browser_id: &str,
    home: Option<&Path>,
    config_dir: Option<&Path>,
) -> Result<(String, String)> {
    let id = canonical_browser_id(browser_id)?;
    if id == "whale" {
        return Ok(("Whale".to_owned(), "whale".to_owned()));
    }
    let def = DETECTABLE_BROWSERS
        .iter()
        .find(|d| d.id == id)
        .ok_or_else(|| anyhow!("unsupported browser {browser_id:?}"))?;

    if let (Some(home), Some(config_dir)) = (home, config_dir) {
        for loc in def.locations {
            let dir = location_path(loc, home, config_dir);
            if dir.is_dir() {
                let spec = if loc.explicit_dir_spec {
                    format!("{}:{}", def.yt_dlp_base, dir.display())
                } else {
                    def.yt_dlp_base.to_owned()
                };
                return Ok((def.name.to_owned(), spec));
            }
        }
        if id == "zen" {
            return Ok((
                def.name.to_owned(),
                format!("{}:{}", def.yt_dlp_base, home.join(".zen").display()),
            ));
        }
    } else if id == "zen" {
        bail!("Zen browser profile directory could not be located");
    }

    Ok((def.name.to_owned(), def.yt_dlp_base.to_owned()))
}

fn is_allowed_ytmusic_cookie_domain(raw_domain: &str) -> bool {
    let lower = raw_domain.trim().to_ascii_lowercase();
    let domain = lower.strip_prefix('.').unwrap_or(&lower);
    if domain.is_empty() || domain.starts_with('.') || domain.contains("..") {
        return false;
    }
    domain == "youtube.com"
        || domain.ends_with(".youtube.com")
        || domain == "google.com"
        || domain.ends_with(".google.com")
}

/// Filter a Netscape `cookies.txt` dump so ONLY YouTube and Google cookie
/// domains survive, stripping every other domain while preserving `#HttpOnly_`
/// prefixes on surviving entries.
pub fn filter_netscape_cookies(raw: &str) -> String {
    let mut out = String::from("# Netscape HTTP Cookie File\n");
    for raw_line in raw.lines() {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let body = if let Some(rest) = trimmed.strip_prefix("#HttpOnly_") {
            rest
        } else if trimmed.starts_with('#') {
            continue;
        } else {
            trimmed
        };

        let fields: Vec<&str> = body.splitn(7, '\t').collect();
        if fields.len() < 7 {
            continue;
        }
        if !is_allowed_ytmusic_cookie_domain(fields[0]) {
            continue;
        }
        if fields[5].trim().is_empty() {
            continue;
        }
        out.push_str(trimmed);
        out.push('\n');
    }
    out
}

/// Filtered YouTube Music cookies extracted from a local browser via `yt-dlp`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImportedBrowserCookies {
    pub browser_id: String,
    pub display_name: String,
    pub filtered_netscape: String,
    pub cookie_header: String,
}

fn with_yt_dlp_keyring(spec: &str, keyring: &str) -> String {
    match spec.split_once(':') {
        Some((browser, rest)) => format!("{browser}+{keyring}:{rest}"),
        None => format!("{spec}+{keyring}"),
    }
}

fn looks_like_unknown_impersonate_flag(stderr: &str) -> bool {
    let lower = stderr.to_ascii_lowercase();
    lower.contains("--list-impersonate-targets")
        && (lower.contains("no such option")
            || lower.contains("unrecognized")
            || lower.contains("unknown option"))
}

fn looks_like_keyring_decryption_error(stderr: &str) -> bool {
    let lower = stderr.to_ascii_lowercase();
    lower.contains("v11")
        || lower.contains("could not be decrypted")
        || lower.contains("failed to decrypt")
        || lower.contains("secretstorage")
}

fn summarize_stderr(stderr: &str) -> String {
    let line = stderr
        .lines()
        .map(str::trim)
        .rfind(|l| !l.is_empty())
        .unwrap_or("yt-dlp exited with an error");
    line.chars().take(240).collect()
}

fn run_yt_dlp_cookie_dump(
    yt_dlp: &str,
    spec: &str,
    tmp_path: &Path,
) -> Result<std::process::Output> {
    let run = |extra_args: &[&str]| -> Result<std::process::Output> {
        Command::new(yt_dlp)
            .args([
                "--no-config",
                "--no-warnings",
                "--cookies-from-browser",
                spec,
                "--cookies",
            ])
            .arg(tmp_path)
            .args(extra_args)
            .output()
            .map_err(|err| {
                if err.kind() == std::io::ErrorKind::NotFound {
                    anyhow!(
                        "yt-dlp not found ({yt_dlp}); install yt-dlp to import cookies from a browser"
                    )
                } else {
                    anyhow!(err).context("failed to execute yt-dlp for browser cookie import")
                }
            })
    };

    let output = run(&["--list-impersonate-targets"])?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        if looks_like_unknown_impersonate_flag(&stderr) {
            return run(&[
                "--skip-download",
                "--playlist-items",
                "0",
                "--",
                "https://music.youtube.com/",
            ]);
        }
    }
    Ok(output)
}

fn extract_filtered_cookies_once(
    yt_dlp: &str,
    spec: &str,
) -> Result<(String, String, String, bool)> {
    let mut tmp =
        NamedTempFile::new().context("creating temporary file for YouTube Music cookie import")?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(tmp.path(), std::fs::Permissions::from_mode(0o600))
            .context("setting 0600 permissions on temporary browser cookie file")?;
    }
    tmp.as_file_mut()
        .write_all(b"# Netscape HTTP Cookie File\n")
        .context("writing Netscape cookie header to temporary browser cookie file")?;
    tmp.as_file_mut()
        .flush()
        .context("flushing temporary browser cookie file")?;

    let output = run_yt_dlp_cookie_dump(yt_dlp, spec, tmp.path())?;
    let raw = std::fs::read_to_string(tmp.path()).unwrap_or_default();
    // Immediately unlink the unfiltered dump before filtering or returning.
    drop(tmp);

    let filtered = filter_netscape_cookies(&raw);
    let cookie_header = parse_netscape_cookies(&filtered);
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    Ok((filtered, cookie_header, stderr, output.status.success()))
}

/// Extract YouTube/Google session cookies from an allowlisted local browser via
/// `yt-dlp`, immediately deleting the unfiltered temporary jar and stripping all
/// non-YouTube/Google domains.
pub async fn import_cookies_from_browser(
    browser_id: &str,
    yt_dlp_bin: Option<&str>,
) -> Result<ImportedBrowserCookies> {
    let canonical_id = canonical_browser_id(browser_id)?.to_owned();
    let (display_name, spec) = resolve_browser_spec(&canonical_id)?;
    let yt_dlp = resolve_yt_dlp_binary(yt_dlp_bin);

    tokio::task::spawn_blocking(move || -> Result<ImportedBrowserCookies> {
        let (mut filtered, mut cookie_header, mut last_stderr, succeeded) =
            extract_filtered_cookies_once(&yt_dlp, &spec)?;

        let mut has_sapisid = extract_sapisid(&cookie_header).is_some();

        if !has_sapisid
            && !spec.contains('+')
            && looks_like_keyring_decryption_error(&last_stderr)
        {
            for keyring in ["gnomekeyring", "kwallet6"] {
                let retry_spec = with_yt_dlp_keyring(&spec, keyring);
                if let Ok((f, ch, err, _ok)) = extract_filtered_cookies_once(&yt_dlp, &retry_spec) {
                    if extract_sapisid(&ch).is_some() {
                        filtered = f;
                        cookie_header = ch;
                        has_sapisid = true;
                        break;
                    }
                    if !err.trim().is_empty() {
                        last_stderr = err;
                    }
                }
            }
            if !has_sapisid {
                let detail = summarize_stderr(&last_stderr);
                bail!(
                    "Could not decrypt {display_name} cookies (desktop keyring unavailable or locked). \
                     Unlock your desktop keyring or export cookies manually. ({detail})"
                );
            }
        }

        if !has_sapisid {
            if looks_like_keyring_decryption_error(&last_stderr) {
                let detail = summarize_stderr(&last_stderr);
                bail!(
                    "Could not decrypt {display_name} cookies (desktop keyring unavailable or locked). \
                     Unlock your desktop keyring or export cookies manually. ({detail})"
                );
            }
            if !succeeded && !last_stderr.trim().is_empty() {
                let detail = summarize_stderr(&last_stderr);
                bail!("Failed to read cookies from {display_name}: {detail}");
            }
            bail!(
                "No YouTube Music session found in {display_name}. \
                 Sign in at music.youtube.com in {display_name} first, then try again."
            );
        }

        Ok(ImportedBrowserCookies {
            browser_id: canonical_id,
            display_name,
            filtered_netscape: filtered,
            cookie_header,
        })
    })
    .await
    .context("browser cookie import task panicked")?
}

/// Atomically persist a filtered Netscape cookie file for `browser_id` inside
/// `state_dir` with strict `0600` permissions on Unix.
pub fn save_managed_browser_cookies(
    state_dir: &Path,
    browser_id: &str,
    filtered_netscape: &str,
) -> Result<PathBuf> {
    let canonical_id = canonical_browser_id(browser_id)?;
    std::fs::create_dir_all(state_dir)
        .with_context(|| format!("creating state directory {}", state_dir.display()))?;
    let dest = state_dir.join(format!("ytmusic-browser-{canonical_id}.cookies.txt"));

    let mut tmp = NamedTempFile::new_in(state_dir)
        .with_context(|| format!("creating temporary cookie file in {}", state_dir.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(tmp.path(), std::fs::Permissions::from_mode(0o600))
            .context("setting 0600 permissions on managed YouTube Music cookie file")?;
    }
    tmp.write_all(filtered_netscape.as_bytes())
        .with_context(|| format!("writing managed cookie file for {}", dest.display()))?;
    tmp.flush()
        .with_context(|| format!("flushing managed cookie file for {}", dest.display()))?;
    tmp.persist(&dest)
        .map_err(|e| e.error)
        .with_context(|| format!("persisting managed cookie file to {}", dest.display()))?;
    Ok(dest)
}

/// Parse a Netscape `cookies.txt` file into an HTTP `Cookie` header string,
/// preserving `#HttpOnly_` entries and keeping only YouTube / Google domains.
pub fn parse_netscape_cookies(content: &str) -> String {
    let mut order: Vec<String> = Vec::new();
    let mut entries: HashMap<String, (u8, String)> = HashMap::new();

    for raw_line in content.lines() {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let line = if let Some(rest) = trimmed.strip_prefix("#HttpOnly_") {
            rest
        } else if trimmed.starts_with('#') {
            continue;
        } else {
            trimmed
        };

        let fields: Vec<&str> = line.splitn(7, '\t').collect();
        if fields.len() < 7 {
            continue;
        }

        let domain = fields[0].trim().trim_start_matches('.').to_ascii_lowercase();
        let rank = if domain == "music.youtube.com" {
            3
        } else if domain == "youtube.com" || domain.ends_with(".youtube.com") {
            2
        } else if domain == "google.com" || domain.ends_with(".google.com") {
            1
        } else {
            continue;
        };

        let name = fields[5].trim();
        let value = fields[6].trim();
        if name.is_empty() {
            continue;
        }

        match entries.get_mut(name) {
            Some((existing_rank, existing_val)) => {
                if rank >= *existing_rank {
                    *existing_rank = rank;
                    *existing_val = value.to_owned();
                }
            }
            None => {
                order.push(name.to_owned());
                entries.insert(name.to_owned(), (rank, value.to_owned()));
            }
        }
    }

    order
        .into_iter()
        .filter_map(|name| entries.get(&name).map(|(_, val)| format!("{name}={val}")))
        .collect::<Vec<_>>()
        .join("; ")
}

fn write_temp_netscape_cookies(cookie_header: &str) -> Result<NamedTempFile> {
    let mut tmp = NamedTempFile::new().context("creating temporary YouTube Music cookie file")?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(tmp.path(), std::fs::Permissions::from_mode(0o600))
            .context("setting permissions on temporary cookie file")?;
    }

    writeln!(tmp, "# Netscape HTTP Cookie File")?;
    for part in cookie_header.split(';') {
        let Some((name, value)) = part.trim().split_once('=') else {
            continue;
        };
        let name = name.trim();
        let value = value.trim();
        if name.is_empty() || name.contains(['\t', '\r', '\n']) || value.contains(['\t', '\r', '\n'])
        {
            continue;
        }
        writeln!(
            tmp,
            ".youtube.com\tTRUE\t/\tTRUE\t2147483647\t{name}\t{value}"
        )?;
    }
    tmp.flush()?;
    Ok(tmp)
}

fn clean_cookie_header(raw: &str) -> Result<String> {
    let trimmed = raw.trim();
    let stripped = if trimmed.len() >= 7 && trimmed[..7].eq_ignore_ascii_case("cookie:") {
        trimmed[7..].trim()
    } else {
        trimmed
    };
    if stripped.contains(['\r', '\n']) {
        bail!("YouTube Music cookie header must not contain newline characters");
    }
    Ok(stripped.to_owned())
}

struct AuthState {
    cookie_header: String,
    sapisid: String,
    cookies_path: Option<PathBuf>,
    temp_cookies_file: Option<NamedTempFile>,
}

impl AuthState {
    fn yt_dlp_cookies_path(&self) -> Option<&Path> {
        self.cookies_path
            .as_deref()
            .or_else(|| self.temp_cookies_file.as_ref().map(NamedTempFile::path))
    }
}

#[derive(Clone)]
struct CachedStream {
    stream: ResolvedStream,
    expires_at: Instant,
}

type InFlightResult = std::result::Result<ResolvedStream, String>;
type InFlightRx = tokio::sync::watch::Receiver<Option<InFlightResult>>;
type InFlightMap = HashMap<String, InFlightRx>;

enum FlightRole {
    Hit(ResolvedStream),
    Follow(InFlightRx),
    Lead(tokio::sync::watch::Sender<Option<InFlightResult>>),
}

struct InFlightGuard<'a> {
    in_flight: &'a Mutex<InFlightMap>,
    key: String,
    active: bool,
}

impl Drop for InFlightGuard<'_> {
    fn drop(&mut self) {
        if self.active {
            let mut map = self.in_flight.lock().unwrap_or_else(|e| e.into_inner());
            map.remove(&self.key);
        }
    }
}

struct YtMusicInner {
    http: reqwest::Client,
    stream_http: reqwest::Client,
    api_base: String,
    yt_dlp_bin: String,
    auth: Option<AuthState>,
    url_cache: Mutex<VecDeque<(String, CachedStream)>>,
    in_flight: Mutex<InFlightMap>,
}

/// YouTube Music InnerTube catalog and `yt-dlp` / InnerTube streaming backend.
#[derive(Clone)]
pub struct YtMusicClient(Arc<YtMusicInner>);

impl YtMusicClient {
    /// Connect to YouTube Music (`https://music.youtube.com`) in cookie-authenticated
    /// or guest mode.
    pub async fn connect(
        cookies_path: Option<&str>,
        cookie_header: Option<&str>,
        yt_dlp_bin: Option<&str>,
    ) -> Result<Self> {
        Self::connect_with_base(DEFAULT_API_BASE, cookies_path, cookie_header, yt_dlp_bin).await
    }

    /// Connect to YouTube Music using a custom InnerTube API base URL (useful for tests).
    pub async fn connect_with_base(
        api_base: &str,
        cookies_path: Option<&str>,
        cookie_header: Option<&str>,
        yt_dlp_bin: Option<&str>,
    ) -> Result<Self> {
        let api_base = api_base.trim().trim_end_matches('/').to_owned();
        if api_base.is_empty() {
            bail!("YouTube Music API base URL must not be empty");
        }

        let cookies_path = cookies_path.map(str::trim).filter(|s| !s.is_empty());
        let cookie_header = cookie_header.map(str::trim).filter(|s| !s.is_empty());
        let yt_dlp_bin = resolve_yt_dlp_binary(yt_dlp_bin);

        let auth = if let Some(path_str) = cookies_path {
            let expanded = expand_path(path_str);
            let content = tokio::fs::read_to_string(&expanded).await.with_context(|| {
                format!(
                    "failed to read YouTube Music cookies file at {}",
                    expanded.display()
                )
            })?;
            let parsed = parse_netscape_cookies(&content);
            let sapisid = extract_sapisid(&parsed).ok_or_else(|| {
                anyhow!(
                    "cookies file {} does not contain a SAPISID or __Secure-3PAPISID cookie; \
                     export cookies while signed into https://music.youtube.com in Netscape cookies.txt format",
                    expanded.display()
                )
            })?;
            Some(AuthState {
                cookie_header: parsed,
                sapisid,
                cookies_path: Some(expanded),
                temp_cookies_file: None,
            })
        } else if let Some(raw_header) = cookie_header {
            let cleaned = clean_cookie_header(raw_header)?;
            let sapisid = extract_sapisid(&cleaned).ok_or_else(|| {
                anyhow!(
                    "YouTube Music cookie header does not contain SAPISID or __Secure-3PAPISID; \
                     copy the full Cookie header from an authenticated https://music.youtube.com request"
                )
            })?;
            let temp_cookies_file = write_temp_netscape_cookies(&cleaned).ok();
            Some(AuthState {
                cookie_header: cleaned,
                sapisid,
                cookies_path: None,
                temp_cookies_file,
            })
        } else {
            None
        };

        let http = reqwest::Client::builder()
            .timeout(REQUEST_TIMEOUT)
            .build()
            .context("building YouTube Music HTTP client")?;
        let stream_http = reqwest::Client::builder()
            .connect_timeout(STREAM_CONNECT_TIMEOUT)
            .build()
            .context("building YouTube Music streaming HTTP client")?;

        let client = Self(Arc::new(YtMusicInner {
            http,
            stream_http,
            api_base,
            yt_dlp_bin,
            auth,
            url_cache: Mutex::new(VecDeque::new()),
            in_flight: Mutex::new(HashMap::new()),
        }));

        // Validate InnerTube reachability with a lightweight browse request.
        client
            .innertube_post(
                "/youtubei/v1/browse",
                json!({ "browseId": "FEmusic_home" }),
            )
            .await
            .context("verifying YouTube Music InnerTube reachability")?;

        Ok(client)
    }

    /// Whether this client has valid YouTube Music session cookies configured.
    pub fn is_authenticated(&self) -> bool {
        self.0.auth.is_some()
    }

    /// Configured Netscape `cookies.txt` path, if authenticated via file.
    pub fn cookies_path(&self) -> Option<&Path> {
        self.0
            .auth
            .as_ref()
            .and_then(|a| a.cookies_path.as_deref())
    }

    fn build_innertube_headers(&self) -> Result<HeaderMap> {
        let mut headers = HeaderMap::new();
        headers.insert(ORIGIN, HeaderValue::from_static(DEFAULT_ORIGIN));
        headers.insert(
            REFERER,
            HeaderValue::from_static("https://music.youtube.com/"),
        );
        headers.insert(
            HeaderName::from_static("x-origin"),
            HeaderValue::from_static(DEFAULT_ORIGIN),
        );
        headers.insert(
            HeaderName::from_static("x-youtube-client-name"),
            HeaderValue::from_static(INNERTUBE_CLIENT_NAME_HEADER),
        );
        headers.insert(
            HeaderName::from_static("x-youtube-client-version"),
            HeaderValue::from_static(INNERTUBE_CLIENT_VERSION),
        );
        headers.insert(USER_AGENT, HeaderValue::from_static(BROWSER_USER_AGENT));

        if let Some(auth) = &self.0.auth {
            let now = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs();
            let auth_val = sapisidhash_header(&auth.sapisid, DEFAULT_ORIGIN, now);
            headers.insert(
                COOKIE,
                HeaderValue::from_str(&auth.cookie_header)
                    .context("encoding YouTube Music Cookie header")?,
            );
            headers.insert(
                AUTHORIZATION,
                HeaderValue::from_str(&auth_val)
                    .context("encoding YouTube Music Authorization header")?,
            );
            headers.insert(
                HeaderName::from_static("x-goog-authuser"),
                HeaderValue::from_static("0"),
            );
        }

        Ok(headers)
    }

    async fn innertube_post(&self, endpoint: &str, payload: Value) -> Result<Value> {
        let url = format!("{}{endpoint}", self.0.api_base);
        let headers = self.build_innertube_headers()?;

        let mut body = match payload {
            Value::Object(map) => map,
            _ => Map::new(),
        };
        body.insert(
            "context".to_owned(),
            json!({
                "client": {
                    "clientName": INNERTUBE_CLIENT_NAME,
                    "clientVersion": INNERTUBE_CLIENT_VERSION,
                    "hl": "en",
                    "gl": "US"
                }
            }),
        );

        let resp = self
            .0
            .http
            .post(&url)
            .headers(headers)
            .json(&Value::Object(body))
            .send()
            .await
            .with_context(|| format!("InnerTube request failed: {endpoint}"))?;

        let status = resp.status();
        if !status.is_success() {
            let text = resp.text().await.unwrap_or_default();
            let snippet: String = text.chars().take(200).collect();
            bail!("YouTube Music InnerTube {endpoint} returned HTTP {status}: {snippet}");
        }

        resp.json::<Value>()
            .await
            .with_context(|| format!("decoding YouTube Music InnerTube JSON from {endpoint}"))
    }

    async fn browse(&self, browse_id: &str) -> Result<Value> {
        self.innertube_post("/youtubei/v1/browse", json!({ "browseId": browse_id }))
            .await
    }

    async fn search_raw(&self, query: &str, params: Option<&str>) -> Result<Value> {
        let mut payload = Map::new();
        payload.insert("query".to_owned(), Value::String(query.to_owned()));
        if let Some(p) = params {
            payload.insert("params".to_owned(), Value::String(p.to_owned()));
        }
        self.innertube_post("/youtubei/v1/search", Value::Object(payload))
            .await
    }

    async fn album_list_impl(
        &self,
        list: AlbumList,
        size: usize,
        offset: usize,
    ) -> Result<Vec<Album>> {
        let (primary_id, fallback_id) = if self.is_authenticated() {
            match list {
                AlbumList::Newest | AlbumList::Random => {
                    ("FEmusic_new_releases_albums", "FEmusic_home")
                }
                AlbumList::Recent | AlbumList::Frequent | AlbumList::Alphabetical => {
                    ("FEmusic_liked_albums", "FEmusic_home")
                }
            }
        } else {
            match list {
                AlbumList::Newest | AlbumList::Alphabetical => {
                    ("FEmusic_new_releases_albums", "FEmusic_home")
                }
                AlbumList::Recent | AlbumList::Frequent | AlbumList::Random => {
                    ("FEmusic_home", "FEmusic_new_releases_albums")
                }
            }
        };

        let mut albums = match self.browse(primary_id).await {
            Ok(root) => collect_albums(&root),
            Err(primary_err) => match self.browse(fallback_id).await {
                Ok(root) => collect_albums(&root),
                Err(_) => return Err(primary_err),
            },
        };

        if albums.is_empty()
            && let Ok(root) = self.browse(fallback_id).await
        {
            albums = collect_albums(&root);
        }

        if list == AlbumList::Alphabetical {
            albums.sort_by_key(|a| a.name.to_lowercase());
        }

        Ok(albums.into_iter().skip(offset).take(size).collect())
    }

    async fn artists_impl(&self) -> Result<Vec<Artist>> {
        let primary = "FEmusic_library_corpus_track_artists";
        let fallback = "FEmusic_library_corpus_artists";

        let mut artists = match self.browse(primary).await {
            Ok(root) => collect_artists(&root),
            Err(primary_err) => match self.browse(fallback).await {
                Ok(root) => collect_artists(&root),
                Err(_) => return Err(primary_err),
            },
        };

        if artists.is_empty()
            && let Ok(root) = self.browse(fallback).await
        {
            artists = collect_artists(&root);
        }

        Ok(artists)
    }

    async fn artist_impl(&self, artist_id: &str) -> Result<(Artist, Vec<Album>)> {
        let root = self.browse(artist_id).await?;
        let header = extract_header_meta(&root);

        let name = header
            .as_ref()
            .map(|h| h.title.clone())
            .filter(|t| !t.is_empty())
            .unwrap_or_else(|| artist_id.to_owned());
        let cover_art = header.as_ref().and_then(|h| h.thumbnail.clone());

        let mut albums = collect_albums(&root);
        for album in &mut albums {
            if album.artist.is_empty() {
                album.artist = name.clone();
            }
            if album.artist_id.is_none() {
                album.artist_id = Some(artist_id.to_owned());
            }
        }

        let artist = Artist {
            id: artist_id.to_owned(),
            name,
            album_count: albums.len() as u32,
            starred: false,
            cover_art,
            source: None,
        };

        Ok((artist, albums))
    }

    async fn artist_info_impl(&self, artist_id: &str) -> Result<ArtistInfo> {
        let root = self.browse(artist_id).await?;
        let biography = extract_header_meta(&root)
            .and_then(|h| h.description)
            .or_else(|| extract_description_shelf(&root));
        let similar_artist = collect_artists(&root)
            .into_iter()
            .filter(|a| a.id != artist_id)
            .collect();

        Ok(ArtistInfo {
            biography,
            similar_artist,
        })
    }

    async fn album_impl(&self, album_id: &str) -> Result<(Album, Vec<Song>)> {
        let root = self.browse(album_id).await?;
        let header = extract_header_meta(&root);

        let name = header
            .as_ref()
            .map(|h| h.title.clone())
            .filter(|t| !t.is_empty())
            .unwrap_or_else(|| album_id.to_owned());
        let mut artist = header
            .as_ref()
            .and_then(|h| h.artist.clone())
            .unwrap_or_default();
        let artist_id = header.as_ref().and_then(|h| h.artist_id.clone());
        let year = header.as_ref().and_then(|h| h.year);
        let cover_art = header.as_ref().and_then(|h| h.thumbnail.clone());

        let mut songs = collect_songs(&root);
        if artist.is_empty()
            && let Some(found) = songs.iter().find(|s| !s.artist.is_empty())
        {
            artist = found.artist.clone();
        }

        for (idx, song) in songs.iter_mut().enumerate() {
            if song.album.is_empty() {
                song.album = name.clone();
            }
            if song.album_id.is_none() {
                song.album_id = Some(album_id.to_owned());
            }
            if song.artist.is_empty() {
                song.artist = artist.clone();
            }
            if song.artist_id.is_none() {
                song.artist_id = artist_id.clone();
            }
            if song.cover_art.is_none() {
                song.cover_art = cover_art.clone();
            }
            if song.track.is_none() {
                song.track = Some((idx + 1) as u32);
            }
        }

        let total_duration: u64 = songs.iter().map(|s| s.duration).sum();
        let album = Album {
            id: album_id.to_owned(),
            name,
            artist,
            artist_id,
            year,
            song_count: songs.len() as u32,
            duration: total_duration,
            starred: false,
            cover_art,
            source: None,
        };

        Ok((album, songs))
    }

    async fn playlists_impl(&self) -> Result<Vec<Playlist>> {
        let root = self.browse("FEmusic_liked_playlists").await?;
        Ok(collect_playlists(&root))
    }

    async fn playlist_songs_impl(&self, playlist_id: &str) -> Result<Vec<Song>> {
        let browse_id = if playlist_id.starts_with("VL") {
            playlist_id.to_owned()
        } else {
            format!("VL{playlist_id}")
        };
        let root = self.browse(&browse_id).await?;
        Ok(collect_songs(&root))
    }

    async fn starred_impl(&self) -> Result<Found> {
        if !self.is_authenticated() {
            return Ok(Found::default());
        }
        let root = self.browse("VLLM").await?;
        let mut songs = collect_songs(&root);
        for song in &mut songs {
            song.starred = true;
        }
        Ok(Found {
            artists: Vec::new(),
            albums: Vec::new(),
            songs,
        })
    }

    #[allow(clippy::too_many_arguments)]
    async fn search_page_impl(
        &self,
        query: &str,
        artist_offset: usize,
        artist_count: usize,
        album_offset: usize,
        album_count: usize,
        song_offset: usize,
        song_count: usize,
    ) -> Result<Found> {
        let query = query.trim();
        if query.is_empty() {
            return Ok(Found::default());
        }

        let artists_fut = async {
            if artist_count == 0 {
                return Ok::<_, anyhow::Error>((Vec::new(), None));
            }
            match self.search_raw(query, Some(SEARCH_PARAMS_ARTISTS)).await {
                Ok(root) => Ok((collect_artists(&root), None)),
                Err(err) => Ok((Vec::new(), Some(err))),
            }
        };

        let albums_fut = async {
            if album_count == 0 {
                return Ok::<_, anyhow::Error>((Vec::new(), None));
            }
            match self.search_raw(query, Some(SEARCH_PARAMS_ALBUMS)).await {
                Ok(root) => Ok((collect_albums(&root), None)),
                Err(err) => Ok((Vec::new(), Some(err))),
            }
        };

        let songs_fut = async {
            if song_count == 0 {
                return Ok::<_, anyhow::Error>((Vec::new(), None));
            }
            match self.search_raw(query, Some(SEARCH_PARAMS_SONGS)).await {
                Ok(root) => Ok((collect_songs(&root), None)),
                Err(err) => Ok((Vec::new(), Some(err))),
            }
        };

        let ((mut artists, artist_err), (mut albums, album_err), (mut songs, song_err)) =
            futures::future::try_join3(artists_fut, albums_fut, songs_fut).await?;

        let requested_count = usize::from(artist_count > 0)
            + usize::from(album_count > 0)
            + usize::from(song_count > 0);
        let error_count = usize::from(artist_err.is_some())
            + usize::from(album_err.is_some())
            + usize::from(song_err.is_some());
        let needs_fallback = (artist_count > 0 && artists.is_empty() && artist_err.is_some())
            || (album_count > 0 && albums.is_empty() && album_err.is_some())
            || (song_count > 0 && songs.is_empty() && song_err.is_some())
            || (requested_count > 0
                && artists.is_empty()
                && albums.is_empty()
                && songs.is_empty());

        if needs_fallback {
            match self.search_raw(query, None).await {
                Ok(root) => {
                    if artist_count > 0 && artists.is_empty() {
                        artists = collect_artists(&root);
                    }
                    if album_count > 0 && albums.is_empty() {
                        albums = collect_albums(&root);
                    }
                    if song_count > 0 && songs.is_empty() {
                        songs = collect_songs(&root);
                    }
                }
                Err(fallback_err) => {
                    if requested_count > 0 && error_count == requested_count {
                        return Err(artist_err
                            .or(album_err)
                            .or(song_err)
                            .unwrap_or(fallback_err));
                    }
                }
            }
        }

        Ok(Found {
            artists: artists
                .into_iter()
                .skip(artist_offset)
                .take(artist_count)
                .collect(),
            albums: albums
                .into_iter()
                .skip(album_offset)
                .take(album_count)
                .collect(),
            songs: songs
                .into_iter()
                .skip(song_offset)
                .take(song_count)
                .collect(),
        })
    }

    async fn similar_songs_impl(&self, video_id: &str, count: usize) -> Result<Vec<Song>> {
        let root = self
            .innertube_post(
                "/youtubei/v1/next",
                json!({
                    "videoId": video_id,
                    "playlistId": format!("RDAMVM{video_id}"),
                    "isAudioOnly": true
                }),
            )
            .await?;

        let songs: Vec<Song> = extract_watch_playlist_songs(&root)
            .into_iter()
            .filter(|s| s.id != video_id)
            .take(count)
            .collect();
        Ok(songs)
    }

    async fn set_starred_impl(&self, kind: StarKind, id: &str, on: bool) -> Result<()> {
        if !self.is_authenticated() {
            bail!(
                "YouTube Music guest mode cannot star items — configure cookies to like songs or albums"
            );
        }

        let endpoint = if on {
            "/youtubei/v1/like/like"
        } else {
            "/youtubei/v1/like/removelike"
        };

        let payload = match kind {
            StarKind::Song => json!({ "target": { "videoId": id } }),
            StarKind::Album => json!({ "target": { "playlistId": id } }),
            StarKind::Artist => {
                bail!("YouTube Music does not support starring artists via the like endpoint")
            }
        };

        self.innertube_post(endpoint, payload).await?;
        Ok(())
    }

    async fn cover_art_impl(&self, id: &str, size: u32) -> Result<Bytes> {
        if !(id.starts_with("http://") || id.starts_with("https://")) {
            bail!("invalid YouTube Music cover art URL: {id}");
        }
        let url = rewrite_cover_url(id, size);
        let mut resp = self
            .0
            .http
            .get(&url)
            .header(USER_AGENT, BROWSER_USER_AGENT)
            .send()
            .await
            .with_context(|| format!("fetching YouTube Music cover art {url}"))?
            .error_for_status()
            .with_context(|| format!("YouTube Music cover art HTTP error for {url}"))?;

        if let Some(len) = resp.content_length()
            && len as usize > MAX_COVER_ART_BYTES
        {
            bail!("YouTube Music cover art exceeds {MAX_COVER_ART_BYTES} bytes ({len} bytes)");
        }

        let mut buf = Vec::new();
        while let Some(chunk) = resp.chunk().await? {
            if buf.len() + chunk.len() > MAX_COVER_ART_BYTES {
                bail!("YouTube Music cover art exceeds {MAX_COVER_ART_BYTES} bytes");
            }
            buf.extend_from_slice(&chunk);
        }

        Ok(Bytes::from(buf))
    }

    async fn resolve_yt_dlp_stream(&self, video_id: &str) -> Result<ResolvedStream> {
        let yt_dlp_bin = self.0.yt_dlp_bin.clone();
        let cookies_path = self
            .0
            .auth
            .as_ref()
            .and_then(AuthState::yt_dlp_cookies_path)
            .map(Path::to_path_buf);
        let watch_url = format!("https://music.youtube.com/watch?v={video_id}");
        let video_id_owned = video_id.to_owned();

        tokio::task::spawn_blocking(move || -> Result<ResolvedStream> {
            let js_runtime = detect_js_runtime_arg();
            let run_once = |runtime: Option<&str>| -> Result<std::process::Output> {
                let mut cmd = Command::new(&yt_dlp_bin);
                cmd.arg("--no-playlist")
                    .arg("--no-warnings")
                    .arg("-f")
                    .arg(YT_DLP_AUDIO_FORMAT)
                    .arg("--dump-single-json");
                if let Some(rt) = runtime {
                    cmd.args(["--js-runtimes", rt, "--remote-components", "ejs:github"]);
                }
                if let Some(ref cpath) = cookies_path {
                    cmd.arg("--cookies").arg(cpath);
                }
                cmd.arg("--").arg(&watch_url);
                cmd.output().map_err(|err| {
                    if err.kind() == std::io::ErrorKind::NotFound {
                        anyhow!("yt-dlp not found ({yt_dlp_bin})")
                    } else {
                        anyhow!(err).context("failed to execute yt-dlp")
                    }
                })
            };

            let mut output = run_once(js_runtime)?;
            if !output.status.success() && js_runtime.is_some() {
                let stderr = String::from_utf8_lossy(&output.stderr);
                if looks_like_unknown_js_runtimes_flag(&stderr) {
                    output = run_once(None)?;
                }
            }

            if !output.status.success() {
                let stderr = String::from_utf8_lossy(&output.stderr);
                let msg = stderr.trim();
                bail!(
                    "yt-dlp failed to resolve YouTube Music stream for {video_id_owned}: {}",
                    if msg.is_empty() {
                        format!("exit status {}", output.status)
                    } else {
                        msg.to_owned()
                    }
                );
            }

            parse_yt_dlp_json(&output.stdout)
        })
        .await
        .context("joining yt-dlp extraction task")?
    }

    async fn open_yt_dlp_stream(&self, parsed: ResolvedStream) -> Result<AudioSource> {
        let now_f64 = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs_f64())
            .unwrap_or(0.0);
        if let Some(delay) = available_at_wait(parsed.available_at, now_f64) {
            tokio::time::sleep(delay).await;
        }

        let range_header = googlevideo_range_header(
            &parsed.url,
            parsed.filesize,
            parsed.http_chunk_size,
        );
        let build_request = || {
            let mut req = self.0.stream_http.get(&parsed.url);
            let mut has_cookie_header = false;
            let mut has_range_header = false;
            for (k, v) in &parsed.http_headers {
                if k.eq_ignore_ascii_case("host") || k.eq_ignore_ascii_case("accept-encoding") {
                    continue;
                }
                if let (Ok(name), Ok(val)) = (
                    HeaderName::from_bytes(k.as_bytes()),
                    HeaderValue::from_str(v),
                ) {
                    if k.eq_ignore_ascii_case("cookie") && !v.trim().is_empty() {
                        has_cookie_header = true;
                    }
                    if k.eq_ignore_ascii_case("range") && !v.trim().is_empty() {
                        has_range_header = true;
                    }
                    req = req.header(name, val);
                }
            }
            if !has_cookie_header
                && let Some(auth) = &self.0.auth
                && let Ok(val) = HeaderValue::from_str(&auth.cookie_header)
            {
                req = req.header(COOKIE, val);
            }
            if !has_range_header
                && let Some(ref range) = range_header
                && let Ok(val) = HeaderValue::from_str(range)
            {
                req = req.header(RANGE, val);
            }
            req
        };

        let mut response = build_request()
            .send()
            .await
            .context("opening yt-dlp resolved audio stream")?;

        if response.status() == reqwest::StatusCode::FORBIDDEN && parsed.available_at.is_some() {
            tokio::time::sleep(Duration::from_secs(1)).await;
            response = build_request()
                .send()
                .await
                .context("retrying yt-dlp resolved audio stream after available_at")?;
        }

        let status = response.status();
        if !status.is_success() {
            if status == reqwest::StatusCode::FORBIDDEN {
                bail!("yt-dlp resolved audio stream returned HTTP 403 Forbidden");
            }
            bail!("yt-dlp resolved audio stream returned HTTP {status}");
        }

        let suffix = parsed.ext.or_else(|| Some("m4a".to_owned()));
        let mime = suffix
            .as_deref()
            .and_then(mime_for_suffix)
            .map(str::to_owned)
            .or_else(|| {
                response
                    .headers()
                    .get(CONTENT_TYPE)
                    .and_then(|v| v.to_str().ok())
                    .map(str::to_owned)
            });

        Ok(AudioSource::Http {
            response,
            suffix,
            mime,
            live: false,
        })
    }

    fn get_cached_stream(&self, video_id: &str) -> Option<ResolvedStream> {
        let mut cache = self.0.url_cache.lock().unwrap_or_else(|e| e.into_inner());
        let pos = cache.iter().position(|(id, _)| id == video_id)?;
        let (key, entry) = cache.remove(pos)?;
        if entry.expires_at > Instant::now() {
            let stream = entry.stream.clone();
            cache.push_back((key, entry));
            Some(stream)
        } else {
            None
        }
    }

    fn put_cached_stream(&self, video_id: &str, stream: ResolvedStream) {
        let now_unix = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let ttl = compute_stream_ttl(&stream.url, now_unix);
        if ttl.is_zero() {
            return;
        }
        let expires_at = Instant::now() + ttl;
        let mut cache = self.0.url_cache.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(pos) = cache.iter().position(|(id, _)| id == video_id) {
            cache.remove(pos);
        }
        while cache.len() >= URL_CACHE_CAP {
            cache.pop_front();
        }
        cache.push_back((video_id.to_owned(), CachedStream { stream, expires_at }));
    }

    fn evict_cached_stream(&self, video_id: &str) {
        let mut cache = self.0.url_cache.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(pos) = cache.iter().position(|(id, _)| id == video_id) {
            cache.remove(pos);
        }
    }

    async fn resolve_cached_stream(&self, video_id: &str) -> Result<ResolvedStream> {
        self.resolve_cached_stream_with_origin(video_id)
            .await
            .map(|(stream, _)| stream)
    }

    async fn resolve_cached_stream_with_origin(
        &self,
        video_id: &str,
    ) -> Result<(ResolvedStream, bool)> {
        loop {
            if let Some(stream) = self.get_cached_stream(video_id) {
                return Ok((stream, true));
            }

            let role = {
                let mut map = self.0.in_flight.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(stream) = self.get_cached_stream(video_id) {
                    FlightRole::Hit(stream)
                } else if let Some(rx) = map.get(video_id) {
                    FlightRole::Follow(rx.clone())
                } else {
                    let (tx, rx) = tokio::sync::watch::channel(None);
                    map.insert(video_id.to_owned(), rx);
                    FlightRole::Lead(tx)
                }
            };

            match role {
                FlightRole::Hit(stream) => return Ok((stream, true)),
                FlightRole::Follow(mut rx) => loop {
                    if let Some(res) = rx.borrow_and_update().clone() {
                        return match res {
                            Ok(stream) => Ok((stream, false)),
                            Err(msg) => Err(anyhow!("{msg}")),
                        };
                    }
                    if rx.changed().await.is_err() {
                        // Leader was cancelled or panicked; retry loop to claim or hit cache.
                        break;
                    }
                },
                FlightRole::Lead(tx) => {
                    let mut guard = InFlightGuard {
                        in_flight: &self.0.in_flight,
                        key: video_id.to_owned(),
                        active: true,
                    };
                    let res = self.resolve_yt_dlp_stream(video_id).await;
                    match res {
                        Ok(stream) => {
                            self.put_cached_stream(video_id, stream.clone());
                            {
                                let mut map =
                                    self.0.in_flight.lock().unwrap_or_else(|e| e.into_inner());
                                map.remove(video_id);
                                guard.active = false;
                            }
                            let _ = tx.send_replace(Some(Ok(stream.clone())));
                            return Ok((stream, false));
                        }
                        Err(err) => {
                            let msg = format!("{err:#}");
                            {
                                let mut map =
                                    self.0.in_flight.lock().unwrap_or_else(|e| e.into_inner());
                                map.remove(video_id);
                                guard.active = false;
                            }
                            let _ = tx.send_replace(Some(Err(msg)));
                            return Err(err);
                        }
                    }
                }
            }
        }
    }

    async fn warm_song_impl(&self, song: &Song) -> Result<()> {
        let video_id = song.id.trim();
        if video_id.is_empty() {
            bail!("YouTube Music song has an empty video ID");
        }
        let _ = self.resolve_cached_stream(video_id).await?;
        Ok(())
    }

    async fn open_song_impl(&self, song: &Song) -> Result<AudioSource> {
        let video_id = song.id.trim();
        if video_id.is_empty() {
            bail!("YouTube Music song has an empty video ID");
        }

        let primary_err = match self.resolve_cached_stream_with_origin(video_id).await {
            Ok((parsed, from_cache)) => match self.open_yt_dlp_stream(parsed).await {
                Ok(source) => return Ok(source),
                Err(err) => {
                    let msg = format!("{err:#}");
                    if is_403_message(&msg) || is_410_message(&msg) {
                        self.evict_cached_stream(video_id);
                        if from_cache {
                            match self.resolve_cached_stream_with_origin(video_id).await {
                                Ok((fresh, _)) => match self.open_yt_dlp_stream(fresh).await {
                                    Ok(source) => return Ok(source),
                                    Err(retry_err) => {
                                        let retry_msg = format!("{retry_err:#}");
                                        if is_403_message(&retry_msg) || is_410_message(&retry_msg)
                                        {
                                            self.evict_cached_stream(video_id);
                                        }
                                        retry_err
                                    }
                                },
                                Err(retry_err) => retry_err,
                            }
                        } else {
                            err
                        }
                    } else {
                        err
                    }
                }
            },
            Err(err) => err,
        };

        match self.open_song_innertube_player(video_id).await {
            Ok(source) => Ok(source),
            Err(fallback_err) => {
                let primary_msg = format!("{primary_err:#}");
                let fallback_msg = format!("{fallback_err:#}");
                if is_403_message(&primary_msg) || is_403_message(&fallback_msg) {
                    bail!(
                        "YouTube returned 403 Forbidden for stream \
                         (your yt-dlp may be outdated — update yt-dlp to ~/.local/bin/yt-dlp \
                         or refresh browser cookies)"
                    );
                }
                Err(primary_err.context(format!(
                    "YouTube Music stream fallback also failed ({fallback_msg})"
                )))
            }
        }
    }

    async fn open_song_innertube_client(
        &self,
        video_id: &str,
        client_context: Value,
    ) -> Result<AudioSource> {
        let url = format!("{}/youtubei/v1/player", self.0.api_base);
        let headers = self.build_innertube_headers()?;

        let body = json!({
            "context": {
                "client": client_context
            },
            "videoId": video_id,
            "contentCheckOk": true,
            "racyCheckOk": true
        });

        let resp = self
            .0
            .http
            .post(&url)
            .headers(headers)
            .json(&body)
            .send()
            .await
            .context("InnerTube player fallback request failed")?
            .error_for_status()
            .context("InnerTube player fallback returned HTTP error")?;

        let root: Value = resp
            .json()
            .await
            .context("decoding InnerTube player response JSON")?;

        let (stream_url, content_length) =
            select_best_player_audio_stream(&root).ok_or_else(|| {
                anyhow!(
                    "YouTube Music player fallback did not return a playable M4A/AAC stream URL \
                     for {video_id} (install yt-dlp for full stream extraction)"
                )
            })?;

        let mut req = self
            .0
            .stream_http
            .get(&stream_url)
            .header(USER_AGENT, BROWSER_USER_AGENT);
        if let Some(auth) = &self.0.auth
            && let Ok(val) = HeaderValue::from_str(&auth.cookie_header)
        {
            req = req.header(COOKIE, val);
        }
        if let Some(range) = googlevideo_range_header(&stream_url, content_length, None)
            && let Ok(val) = HeaderValue::from_str(&range)
        {
            req = req.header(RANGE, val);
        }

        let response = req
            .send()
            .await
            .context("opening InnerTube player audio stream")?;

        let status = response.status();
        if !status.is_success() {
            if status == reqwest::StatusCode::FORBIDDEN {
                bail!("InnerTube player audio stream returned HTTP 403 Forbidden");
            }
            bail!("InnerTube player audio stream returned HTTP {status}");
        }

        Ok(AudioSource::Http {
            response,
            suffix: Some("m4a".to_owned()),
            mime: Some("audio/mp4".to_owned()),
            live: false,
        })
    }

    async fn open_song_innertube_player(&self, video_id: &str) -> Result<AudioSource> {
        let android_ctx = json!({
            "clientName": ANDROID_MUSIC_CLIENT_NAME,
            "clientVersion": ANDROID_MUSIC_CLIENT_VERSION,
            "androidSdkVersion": 34,
            "hl": "en",
            "gl": "US"
        });
        match self.open_song_innertube_client(video_id, android_ctx).await {
            Ok(source) => Ok(source),
            Err(android_err) => {
                let ios_ctx = json!({
                    "clientName": IOS_CLIENT_NAME,
                    "clientVersion": IOS_CLIENT_VERSION,
                    "hl": "en",
                    "gl": "US"
                });
                self.open_song_innertube_client(video_id, ios_ctx)
                    .await
                    .map_err(|ios_err| {
                        anyhow!(
                            "InnerTube ANDROID_MUSIC fallback failed ({android_err:#}); \
                             IOS fallback also failed ({ios_err:#})"
                        )
                    })
            }
        }
    }
}

impl MusicBackend for YtMusicClient {
    fn id(&self) -> &'static str {
        "ytmusic"
    }

    fn display_name(&self) -> &'static str {
        "YouTube Music"
    }

    fn cache_key(&self) -> String {
        match &self.0.auth {
            Some(auth) => format!("ytmusic-{:x}", md5::compute(auth.sapisid.as_bytes())),
            None => "ytmusic-guest".to_owned(),
        }
    }

    fn capabilities(&self) -> BackendCapabilities {
        capabilities(self.is_authenticated())
    }

    fn open_song<'a>(&'a self, song: &'a Song) -> BoxFuture<'a, Result<AudioSource>> {
        Box::pin(self.open_song_impl(song))
    }

    fn warm_song<'a>(&'a self, song: &'a Song) -> BoxFuture<'a, Result<()>> {
        Box::pin(self.warm_song_impl(song))
    }

    fn cover_art<'a>(&'a self, id: &'a str, size: u32) -> BoxFuture<'a, Result<Bytes>> {
        Box::pin(self.cover_art_impl(id, size))
    }

    fn artists<'a>(&'a self) -> BoxFuture<'a, Result<Vec<Artist>>> {
        Box::pin(self.artists_impl())
    }

    fn artist<'a>(&'a self, artist_id: &'a str) -> BoxFuture<'a, Result<(Artist, Vec<Album>)>> {
        Box::pin(self.artist_impl(artist_id))
    }

    fn artist_info<'a>(&'a self, artist_id: &'a str) -> BoxFuture<'a, Result<ArtistInfo>> {
        Box::pin(self.artist_info_impl(artist_id))
    }

    fn top_songs<'a>(&'a self, artist_name: &'a str, count: usize) -> BoxFuture<'a, Result<Vec<Song>>> {
        Box::pin(async move {
            let found = self
                .search_page_impl(artist_name, 0, 0, 0, 0, 0, count)
                .await?;
            Ok(found.songs)
        })
    }

    fn album<'a>(&'a self, album_id: &'a str) -> BoxFuture<'a, Result<(Album, Vec<Song>)>> {
        Box::pin(self.album_impl(album_id))
    }

    fn album_list<'a>(
        &'a self,
        list: AlbumList,
        size: usize,
        offset: usize,
    ) -> BoxFuture<'a, Result<Vec<Album>>> {
        Box::pin(self.album_list_impl(list, size, offset))
    }

    fn playlists<'a>(&'a self) -> BoxFuture<'a, Result<Vec<Playlist>>> {
        Box::pin(self.playlists_impl())
    }

    fn playlist_songs<'a>(&'a self, playlist_id: &'a str) -> BoxFuture<'a, Result<Vec<Song>>> {
        Box::pin(self.playlist_songs_impl(playlist_id))
    }

    fn starred<'a>(&'a self) -> BoxFuture<'a, Result<Found>> {
        Box::pin(self.starred_impl())
    }

    fn search_page<'a>(
        &'a self,
        query: &'a str,
        artist_offset: usize,
        artist_count: usize,
        album_offset: usize,
        album_count: usize,
        song_offset: usize,
        song_count: usize,
    ) -> BoxFuture<'a, Result<Found>> {
        Box::pin(self.search_page_impl(
            query,
            artist_offset,
            artist_count,
            album_offset,
            album_count,
            song_offset,
            song_count,
        ))
    }

    fn similar_songs<'a>(&'a self, id: &'a str, count: usize) -> BoxFuture<'a, Result<Vec<Song>>> {
        Box::pin(self.similar_songs_impl(id, count))
    }

    fn set_starred<'a>(&'a self, kind: StarKind, id: &'a str, on: bool) -> BoxFuture<'a, Result<()>> {
        Box::pin(self.set_starred_impl(kind, id, on))
    }
}

// ---------------------------------------------------------------------------
// yt-dlp & InnerTube player helpers
// ---------------------------------------------------------------------------

#[derive(Debug, Default, Deserialize)]
struct YtDlpDownloaderOptions {
    http_chunk_size: Option<u64>,
}

#[derive(Debug, Deserialize)]
struct YtDlpFormatEntry {
    url: Option<String>,
    ext: Option<String>,
    protocol: Option<String>,
    available_at: Option<Value>,
    filesize: Option<Value>,
    filesize_approx: Option<Value>,
    downloader_options: Option<YtDlpDownloaderOptions>,
    #[serde(default)]
    http_headers: HashMap<String, String>,
}

#[derive(Debug, Deserialize)]
struct YtDlpJson {
    url: Option<String>,
    ext: Option<String>,
    protocol: Option<String>,
    available_at: Option<Value>,
    filesize: Option<Value>,
    filesize_approx: Option<Value>,
    downloader_options: Option<YtDlpDownloaderOptions>,
    #[serde(default)]
    http_headers: HashMap<String, String>,
    #[serde(default)]
    requested_formats: Vec<YtDlpFormatEntry>,
}

#[derive(Clone)]
struct ResolvedStream {
    url: String,
    ext: Option<String>,
    http_headers: HashMap<String, String>,
    available_at: Option<u64>,
    filesize: Option<u64>,
    http_chunk_size: Option<u64>,
}

fn parse_u64_value(value: Option<&Value>) -> Option<u64> {
    let v = value?;
    if let Some(u) = v.as_u64() {
        return Some(u);
    }
    if let Some(f) = v.as_f64().filter(|f| f.is_finite() && *f >= 0.0) {
        return Some(f.ceil() as u64);
    }
    v.as_str().and_then(|s| s.trim().parse::<u64>().ok())
}

fn googlevideo_range_header(
    url: &str,
    filesize: Option<u64>,
    chunk_size: Option<u64>,
) -> Option<String> {
    if !url.to_ascii_lowercase().contains("googlevideo.com") {
        return None;
    }
    let end = match filesize {
        Some(sz) if sz > 0 => sz - 1,
        _ => chunk_size
            .filter(|&c| c > 0)
            .unwrap_or(DEFAULT_GOOGLEVIDEO_CHUNK_SIZE)
            .saturating_sub(1),
    };
    Some(format!("bytes=0-{end}"))
}

fn parse_available_at(value: Option<&Value>) -> Option<u64> {
    let v = value?;
    if let Some(u) = v.as_u64() {
        return Some(u);
    }
    v.as_f64()
        .filter(|f| f.is_finite() && *f >= 0.0)
        .map(|f| f.ceil() as u64)
}

fn available_at_wait(available_at: Option<u64>, now_secs: f64) -> Option<Duration> {
    let av = available_at? as f64;
    if av > now_secs {
        let wait_secs = (av - now_secs + 0.25).min(10.0);
        Some(Duration::from_secs_f64(wait_secs))
    } else {
        None
    }
}

fn is_unsupported_manifest_protocol(protocol: &str) -> bool {
    matches!(
        protocol.trim().to_ascii_lowercase().as_str(),
        "m3u8_native" | "m3u8" | "http_dash_segments"
    )
}

fn parse_yt_dlp_json(stdout: &[u8]) -> Result<ResolvedStream> {
    let parsed: YtDlpJson =
        serde_json::from_slice(stdout).context("parsing yt-dlp --dump-single-json output")?;
    if let Some(url) = parsed.url.filter(|u| !u.trim().is_empty()) {
        if let Some(proto) = parsed.protocol.as_deref()
            && is_unsupported_manifest_protocol(proto)
        {
            bail!(
                "yt-dlp resolved a non-direct HLS/DASH manifest stream (protocol={proto}) \
                 that cannot be decoded directly"
            );
        }
        let first_fmt = parsed.requested_formats.first();
        let available_at = parse_available_at(parsed.available_at.as_ref())
            .or_else(|| first_fmt.and_then(|f| parse_available_at(f.available_at.as_ref())));
        let filesize = parse_u64_value(parsed.filesize.as_ref())
            .filter(|&sz| sz > 0)
            .or_else(|| parse_u64_value(parsed.filesize_approx.as_ref()).filter(|&sz| sz > 0))
            .or_else(|| {
                first_fmt.and_then(|f| {
                    parse_u64_value(f.filesize.as_ref())
                        .filter(|&sz| sz > 0)
                        .or_else(|| {
                            parse_u64_value(f.filesize_approx.as_ref()).filter(|&sz| sz > 0)
                        })
                })
            });
        let http_chunk_size = parsed
            .downloader_options
            .as_ref()
            .and_then(|d| d.http_chunk_size)
            .filter(|&c| c > 0)
            .or_else(|| {
                first_fmt
                    .and_then(|f| f.downloader_options.as_ref())
                    .and_then(|d| d.http_chunk_size)
                    .filter(|&c| c > 0)
            });
        return Ok(ResolvedStream {
            url,
            ext: parsed.ext.filter(|e| !e.trim().is_empty()),
            http_headers: parsed.http_headers,
            available_at,
            filesize,
            http_chunk_size,
        });
    }
    let mut rejected_protocol: Option<String> = None;
    for fmt in parsed.requested_formats {
        let Some(url) = fmt.url.filter(|u| !u.trim().is_empty()) else {
            continue;
        };
        let protocol = fmt.protocol.as_deref().or(parsed.protocol.as_deref());
        if let Some(proto) = protocol
            && is_unsupported_manifest_protocol(proto)
        {
            if rejected_protocol.is_none() {
                rejected_protocol = Some(proto.to_owned());
            }
            continue;
        }
        let available_at = parse_available_at(fmt.available_at.as_ref())
            .or_else(|| parse_available_at(parsed.available_at.as_ref()));
        let filesize = parse_u64_value(fmt.filesize.as_ref())
            .filter(|&sz| sz > 0)
            .or_else(|| parse_u64_value(fmt.filesize_approx.as_ref()).filter(|&sz| sz > 0))
            .or_else(|| parse_u64_value(parsed.filesize.as_ref()).filter(|&sz| sz > 0))
            .or_else(|| parse_u64_value(parsed.filesize_approx.as_ref()).filter(|&sz| sz > 0));
        let http_chunk_size = fmt
            .downloader_options
            .as_ref()
            .and_then(|d| d.http_chunk_size)
            .filter(|&c| c > 0)
            .or_else(|| {
                parsed
                    .downloader_options
                    .as_ref()
                    .and_then(|d| d.http_chunk_size)
                    .filter(|&c| c > 0)
            });
        return Ok(ResolvedStream {
            url,
            ext: fmt.ext.or(parsed.ext).filter(|e| !e.trim().is_empty()),
            http_headers: if fmt.http_headers.is_empty() {
                parsed.http_headers
            } else {
                fmt.http_headers
            },
            available_at,
            filesize,
            http_chunk_size,
        });
    }
    if let Some(proto) = rejected_protocol {
        bail!(
            "yt-dlp resolved a non-direct HLS/DASH manifest stream (protocol={proto}) \
             that cannot be decoded directly"
        );
    }
    bail!("yt-dlp JSON output did not contain a stream URL")
}

fn mime_for_suffix(ext: &str) -> Option<&'static str> {
    match ext.to_ascii_lowercase().as_str() {
        "m4a" | "mp4" | "aac" => Some("audio/mp4"),
        "mp3" => Some("audio/mpeg"),
        "ogg" | "oga" => Some("audio/ogg"),
        "flac" => Some("audio/flac"),
        "wav" => Some("audio/wav"),
        _ => None,
    }
}

fn select_best_player_audio_stream(root: &Value) -> Option<(String, Option<u64>)> {
    let streaming = root.get("streamingData")?;
    let mut best_mp4: Option<(u64, String, Option<u64>)> = None;
    let mut best_other_supported: Option<(u64, String, Option<u64>)> = None;

    for key in ["adaptiveFormats", "formats"] {
        let Some(arr) = streaming.get(key).and_then(Value::as_array) else {
            continue;
        };
        for fmt in arr {
            let Some(url) = fmt
                .get("url")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|u| !u.is_empty())
            else {
                continue;
            };
            let mime = fmt
                .get("mimeType")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_ascii_lowercase();
            let itag = fmt.get("itag").and_then(Value::as_u64).unwrap_or(0);
            let bitrate = fmt
                .get("bitrate")
                .and_then(Value::as_u64)
                .or_else(|| fmt.get("averageBitrate").and_then(Value::as_u64))
                .unwrap_or(0);
            let content_length = parse_u64_value(fmt.get("contentLength")).filter(|&sz| sz > 0);

            let is_mp4_audio =
                mime.starts_with("audio/mp4") || matches!(itag, 139..=141);
            let is_other_supported = mime.starts_with("audio/mpeg")
                || mime.starts_with("audio/ogg")
                || mime.starts_with("audio/flac")
                || mime.starts_with("audio/wav");
            if is_mp4_audio {
                if best_mp4.as_ref().is_none_or(|(b, _, _)| bitrate > *b) {
                    best_mp4 = Some((bitrate, url.to_owned(), content_length));
                }
            } else if is_other_supported
                && best_other_supported
                    .as_ref()
                    .is_none_or(|(b, _, _)| bitrate > *b)
            {
                best_other_supported = Some((bitrate, url.to_owned(), content_length));
            }
        }
    }

    best_mp4
        .or(best_other_supported)
        .map(|(_, url, len)| (url, len))
}

// ---------------------------------------------------------------------------
// Tolerant recursive InnerTube JSON parsers
// ---------------------------------------------------------------------------

#[derive(Debug)]
enum ParsedItem {
    Song(Song),
    Album(Album),
    Artist(Artist),
    Playlist(Playlist),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BrowseKind {
    Album,
    Artist,
    Playlist,
}

#[derive(Debug, Default)]
struct HeaderMeta {
    title: String,
    artist: Option<String>,
    artist_id: Option<String>,
    year: Option<u32>,
    description: Option<String>,
    thumbnail: Option<String>,
}

fn parse_duration_secs(text: &str) -> u64 {
    let trimmed = text.trim();
    let parts: Vec<&str> = trimmed.split(':').collect();
    match parts.as_slice() {
        [m, s] => {
            if let (Ok(m), Ok(s)) = (m.parse::<u64>(), s.parse::<u64>()) {
                m.saturating_mul(60).saturating_add(s)
            } else {
                0
            }
        }
        [h, m, s] => {
            if let (Ok(h), Ok(m), Ok(s)) = (h.parse::<u64>(), m.parse::<u64>(), s.parse::<u64>()) {
                h.saturating_mul(3600)
                    .saturating_add(m.saturating_mul(60))
                    .saturating_add(s)
            } else {
                0
            }
        }
        _ => 0,
    }
}

fn is_duration_text(text: &str) -> bool {
    let trimmed = text.trim();
    let parts: Vec<&str> = trimmed.split(':').collect();
    matches!(parts.len(), 2 | 3)
        && parts
            .iter()
            .all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()))
}

fn rewrite_cover_url(url: &str, size: u32) -> String {
    if !url.contains('?')
        && let Some(eq_idx) = url.rfind('=')
    {
        let suffix = &url[eq_idx + 1..];
        if is_google_wh_suffix(suffix) || is_google_s_suffix(url, suffix) {
            return format!("{}=w{size}-h{size}-l90-rj", &url[..eq_idx]);
        }
    }
    url.to_owned()
}

fn is_google_wh_suffix(suffix: &str) -> bool {
    let Some(rest) = suffix.strip_prefix('w') else {
        return false;
    };
    let w_digits = rest.bytes().take_while(u8::is_ascii_digit).count();
    if w_digits == 0 {
        return false;
    }
    let Some(after_w) = rest[w_digits..].strip_prefix("-h") else {
        return false;
    };
    after_w.bytes().take_while(u8::is_ascii_digit).count() > 0
}

fn is_google_s_suffix(url: &str, suffix: &str) -> bool {
    if !(url.contains("googleusercontent.com") || url.contains("ggpht.com")) {
        return false;
    }
    let Some(rest) = suffix.strip_prefix('s') else {
        return false;
    };
    rest.bytes().take_while(u8::is_ascii_digit).count() > 0
}

fn extract_best_thumbnail(val: Option<&Value>) -> Option<String> {
    let val = val?;
    let mut best: Option<(u64, String)> = None;
    find_thumbnails_recursive(val, 0, &mut best);
    best.map(|(_, url)| {
        if url.starts_with("//") {
            format!("https:{url}")
        } else {
            url
        }
    })
}

fn find_thumbnails_recursive(val: &Value, depth: usize, best: &mut Option<(u64, String)>) {
    if depth > MAX_JSON_DEPTH {
        return;
    }
    match val {
        Value::Object(map) => {
            if let Some(arr) = map.get("thumbnails").and_then(Value::as_array) {
                for (idx, thumb) in arr.iter().enumerate() {
                    let Some(url) = thumb
                        .get("url")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|u| !u.is_empty())
                    else {
                        continue;
                    };
                    let width = thumb.get("width").and_then(Value::as_u64).unwrap_or(0);
                    let height = thumb.get("height").and_then(Value::as_u64).unwrap_or(0);
                    let score = if width > 0 && height > 0 {
                        width.saturating_mul(height)
                    } else if width > 0 {
                        width.saturating_mul(width)
                    } else {
                        (idx as u64) + 1
                    };
                    if best.as_ref().is_none_or(|(s, _)| score >= *s) {
                        *best = Some((score, url.to_owned()));
                    }
                }
                return;
            }
            for child in map.values() {
                find_thumbnails_recursive(child, depth + 1, best);
            }
        }
        Value::Array(arr) => {
            for child in arr {
                find_thumbnails_recursive(child, depth + 1, best);
            }
        }
        _ => {}
    }
}

fn extract_text(val: Option<&Value>) -> Option<String> {
    let val = val?;
    if let Some(s) = val.as_str() {
        let t = s.trim();
        return (!t.is_empty()).then(|| t.to_owned());
    }
    if let Some(s) = val.get("simpleText").and_then(Value::as_str) {
        let t = s.trim();
        return (!t.is_empty()).then(|| t.to_owned());
    }
    if let Some(runs) = val.get("runs").and_then(Value::as_array) {
        let mut out = String::new();
        for run in runs {
            if let Some(t) = run.get("text").and_then(Value::as_str) {
                out.push_str(t);
            }
        }
        let t = out.trim();
        return (!t.is_empty()).then(|| t.to_owned());
    }
    None
}

fn extract_runs(val: Option<&Value>) -> &[Value] {
    val.and_then(|v| v.get("runs"))
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[])
}

fn extract_browse_endpoint(val: Option<&Value>) -> Option<(String, Option<String>)> {
    let val = val?;
    let endpoint = val
        .get("browseEndpoint")
        .or_else(|| val.pointer("/navigationEndpoint/browseEndpoint"))?;
    let browse_id = endpoint
        .get("browseId")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())?
        .to_owned();
    let page_type = endpoint
        .pointer("/browseEndpointContextSupportedConfigs/browseEndpointContextMusicConfig/pageType")
        .and_then(Value::as_str)
        .map(str::to_owned);
    Some((browse_id, page_type))
}

fn classify_browse(browse_id: &str, page_type: Option<&str>) -> Option<BrowseKind> {
    if let Some(pt) = page_type {
        match pt {
            "MUSIC_PAGE_TYPE_ALBUM" => return Some(BrowseKind::Album),
            "MUSIC_PAGE_TYPE_ARTIST" | "MUSIC_PAGE_TYPE_USER_CHANNEL" => {
                return Some(BrowseKind::Artist);
            }
            "MUSIC_PAGE_TYPE_PLAYLIST" => return Some(BrowseKind::Playlist),
            _ => {}
        }
    }
    if browse_id.starts_with("MPREb_")
        || browse_id.starts_with("OLAK5uy_")
        || browse_id.starts_with("FEmusic_library_privately_owned_release_detaila_")
    {
        Some(BrowseKind::Album)
    } else if browse_id.starts_with("UC")
        || browse_id.starts_with("FEmusic_library_privately_owned_artist_detaila_")
    {
        Some(BrowseKind::Artist)
    } else if browse_id.starts_with("VL")
        || browse_id.starts_with("PL")
        || browse_id.starts_with("RDCLAK")
        || browse_id == "LM"
    {
        Some(BrowseKind::Playlist)
    } else {
        None
    }
}

fn normalize_playlist_id(browse_id: &str) -> String {
    browse_id
        .strip_prefix("VL")
        .filter(|rest| !rest.is_empty())
        .unwrap_or(browse_id)
        .to_owned()
}

fn extract_watch_video_id(val: &Value) -> Option<String> {
    let candidates = [
        val.pointer("/playlistItemData/videoId"),
        val.pointer(
            "/overlay/musicItemThumbnailOverlayRenderer/content/musicPlayButtonRenderer/playNavigationEndpoint/watchEndpoint/videoId",
        ),
        val.pointer("/navigationEndpoint/watchEndpoint/videoId"),
        val.pointer("/playNavigationEndpoint/watchEndpoint/videoId"),
        val.pointer("/watchEndpoint/videoId"),
    ];
    for candidate in candidates {
        if let Some(id) = candidate
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return Some(id.to_owned());
        }
    }
    if let Some(cols) = val.get("flexColumns").and_then(Value::as_array) {
        for col in cols {
            let runs = extract_runs(col.pointer("/musicResponsiveListItemFlexColumnRenderer/text"));
            for run in runs {
                if let Some(id) = run
                    .pointer("/navigationEndpoint/watchEndpoint/videoId")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    return Some(id.to_owned());
                }
            }
        }
    }
    None
}

fn is_liked_in_value(val: &Value, depth: usize) -> bool {
    if depth > 16 {
        return false;
    }
    match val {
        Value::Object(map) => {
            if map
                .get("likeStatus")
                .and_then(Value::as_str)
                .is_some_and(|s| s == "LIKE")
            {
                return true;
            }
            map.values().any(|v| is_liked_in_value(v, depth + 1))
        }
        Value::Array(arr) => arr.iter().any(|v| is_liked_in_value(v, depth + 1)),
        _ => false,
    }
}

fn is_separator_text(text: &str) -> bool {
    let t = text.trim();
    t.is_empty()
        || matches!(
            t,
            "•" | "·" | "|" | "," | "&" | "-" | "—" | "–" | "/" | "and"
        )
}

fn is_type_label(text: &str) -> bool {
    matches!(
        text.trim().to_ascii_lowercase().as_str(),
        "song"
            | "video"
            | "album"
            | "ep"
            | "single"
            | "artist"
            | "playlist"
            | "podcast"
            | "episode"
            | "station"
            | "profile"
    )
}

fn is_stats_text(text: &str) -> bool {
    let lower = text.trim().to_ascii_lowercase();
    lower.ends_with(" plays")
        || lower.ends_with(" play")
        || lower.ends_with(" views")
        || lower.ends_with(" view")
        || lower.ends_with(" subscribers")
        || lower.ends_with(" subscriber")
        || lower.ends_with(" songs")
        || lower.ends_with(" song")
        || lower.ends_with(" tracks")
        || lower.ends_with(" track")
        || lower.ends_with(" albums")
        || lower.ends_with(" album")
        || lower.contains("monthly audience")
        || lower.contains("monthly listeners")
}

fn parse_year(text: &str) -> Option<u32> {
    let t = text.trim();
    if t.len() == 4
        && t.bytes().all(|b| b.is_ascii_digit())
        && let Ok(y) = t.parse::<u32>()
        && (1900..=2100).contains(&y)
    {
        return Some(y);
    }
    None
}

fn parse_count_with_unit(text: &str, units: &[&str]) -> Option<u32> {
    let lower = text.trim().to_ascii_lowercase();
    for unit in units {
        if let Some(prefix) = lower.strip_suffix(unit) {
            let digits: String = prefix
                .trim()
                .chars()
                .filter(char::is_ascii_digit)
                .collect();
            if let Ok(n) = digits.parse::<u32>() {
                return Some(n);
            }
        }
    }
    None
}

fn parse_two_row_item(item: &Value) -> Option<ParsedItem> {
    let title = extract_text(item.get("title"))?;
    let (browse_id, page_type) = extract_browse_endpoint(item.get("navigationEndpoint"))?;
    let kind = classify_browse(&browse_id, page_type.as_deref())?;
    let cover_art =
        extract_best_thumbnail(item.get("thumbnailRenderer").or_else(|| item.get("thumbnail")));

    let subtitle_runs = extract_runs(item.get("subtitle"));
    let mut artist_names: Vec<String> = Vec::new();
    let mut artist_id: Option<String> = None;
    let mut fallback_artist: Option<String> = None;
    let mut year: Option<u32> = None;
    let mut song_count: u32 = 0;
    let mut album_count: u32 = 0;

    for run in subtitle_runs {
        let Some(text) = run
            .get("text")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !is_separator_text(s))
        else {
            continue;
        };

        if let Some((run_bid, run_pt)) = extract_browse_endpoint(run.get("navigationEndpoint"))
            && classify_browse(&run_bid, run_pt.as_deref()) == Some(BrowseKind::Artist)
        {
            artist_names.push(text.to_owned());
            if artist_id.is_none() {
                artist_id = Some(run_bid);
            }
            continue;
        }

        if let Some(y) = parse_year(text) {
            year = Some(y);
            continue;
        }
        if let Some(n) = parse_count_with_unit(text, &[" songs", " song", " tracks", " track"]) {
            song_count = n;
            continue;
        }
        if let Some(n) = parse_count_with_unit(text, &[" albums", " album"]) {
            album_count = n;
            continue;
        }
        if is_type_label(text) || is_stats_text(text) {
            continue;
        }
        if fallback_artist.is_none() {
            fallback_artist = Some(text.to_owned());
        }
    }

    let artist = if !artist_names.is_empty() {
        artist_names.join(", ")
    } else {
        fallback_artist.unwrap_or_default()
    };

    match kind {
        BrowseKind::Album => Some(ParsedItem::Album(Album {
            id: browse_id,
            name: title,
            artist,
            artist_id,
            year,
            song_count,
            duration: 0,
            starred: false,
            cover_art,
            source: None,
        })),
        BrowseKind::Artist => Some(ParsedItem::Artist(Artist {
            id: browse_id,
            name: title,
            album_count,
            starred: false,
            cover_art,
            source: None,
        })),
        BrowseKind::Playlist => Some(ParsedItem::Playlist(Playlist {
            id: normalize_playlist_id(&browse_id),
            name: title,
            song_count,
            source: None,
        })),
    }
}

fn extract_two_row_items(root: &Value) -> Vec<ParsedItem> {
    let mut out = Vec::new();
    walk_two_row(root, 0, &mut out);
    out
}

fn walk_two_row(val: &Value, depth: usize, out: &mut Vec<ParsedItem>) {
    if depth > MAX_JSON_DEPTH {
        return;
    }
    match val {
        Value::Object(map) => {
            if let Some(item) = map.get("musicTwoRowItemRenderer") {
                if let Some(parsed) = parse_two_row_item(item) {
                    out.push(parsed);
                }
                return;
            }
            for child in map.values() {
                walk_two_row(child, depth + 1, out);
            }
        }
        Value::Array(arr) => {
            for child in arr {
                walk_two_row(child, depth + 1, out);
            }
        }
        _ => {}
    }
}

fn parse_list_item(item: &Value) -> Option<ParsedItem> {
    let flex_cols = item
        .get("flexColumns")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);

    let title = flex_cols
        .first()
        .and_then(|c| extract_text(c.pointer("/musicResponsiveListItemFlexColumnRenderer/text")))?;

    let cover_art = extract_best_thumbnail(item.get("thumbnail"));
    let starred = item
        .get("menu")
        .is_some_and(|m| is_liked_in_value(m, 0))
        || item
            .get("likeStatus")
            .and_then(Value::as_str)
            .is_some_and(|s| s == "LIKE");

    // Gather all metadata runs from flexColumns[1..] and fixedColumns.
    let mut meta_runs: Vec<&Value> = Vec::new();
    for col in flex_cols.iter().skip(1) {
        meta_runs.extend(extract_runs(
            col.pointer("/musicResponsiveListItemFlexColumnRenderer/text"),
        ));
    }
    let mut duration: u64 = 0;
    if let Some(fixed_cols) = item.get("fixedColumns").and_then(Value::as_array) {
        for col in fixed_cols {
            let text_val = col.pointer("/musicResponsiveListItemFixedColumnRenderer/text");
            if let Some(t) = extract_text(text_val)
                && is_duration_text(&t)
            {
                duration = parse_duration_secs(&t);
            }
            meta_runs.extend(extract_runs(text_val));
        }
    }

    let nav_browse = extract_browse_endpoint(item.get("navigationEndpoint"))
        .and_then(|(bid, pt)| classify_browse(&bid, pt.as_deref()).map(|k| (bid, k)));
    let video_id = extract_watch_video_id(item);

    // If it has a videoId and isn't explicitly a top-level Album/Artist/Playlist item, parse as Song.
    if let Some(vid) = video_id
        && nav_browse.is_none()
    {
        let track = extract_text(item.get("index")).and_then(|s| s.parse::<u32>().ok());
        let mut artist_names: Vec<String> = Vec::new();
        let mut artist_id: Option<String> = None;
        let mut album = String::new();
        let mut album_id: Option<String> = None;
        let mut unlinked: Vec<String> = Vec::new();

        for run in meta_runs {
            let Some(text) = run
                .get("text")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !is_separator_text(s))
            else {
                continue;
            };

            if is_duration_text(text) {
                if duration == 0 {
                    duration = parse_duration_secs(text);
                }
                continue;
            }
            if let Some((bid, pt)) = extract_browse_endpoint(run.get("navigationEndpoint")) {
                match classify_browse(&bid, pt.as_deref()) {
                    Some(BrowseKind::Artist) => {
                        artist_names.push(text.to_owned());
                        if artist_id.is_none() {
                            artist_id = Some(bid);
                        }
                        continue;
                    }
                    Some(BrowseKind::Album) => {
                        if album.is_empty() {
                            album = text.to_owned();
                            album_id = Some(bid);
                        }
                        continue;
                    }
                    _ => {}
                }
            }
            if is_type_label(text) || is_stats_text(text) || parse_year(text).is_some() {
                continue;
            }
            unlinked.push(text.to_owned());
        }

        let mut unlinked_iter = unlinked.into_iter();
        let artist = if !artist_names.is_empty() {
            artist_names.join(", ")
        } else {
            unlinked_iter.next().unwrap_or_default()
        };
        if album.is_empty()
            && let Some(cand) = unlinked_iter.next()
        {
            album = cand;
        }

        return Some(ParsedItem::Song(Song {
            id: vid,
            title,
            artist,
            album,
            track,
            disc_number: None,
            duration,
            suffix: Some("m4a".to_owned()),
            content_type: Some("audio/mp4".to_owned()),
            bit_rate: None,
            sampling_rate: None,
            bit_depth: None,
            album_id,
            artist_id,
            starred,
            cover_art,
            source: None,
        }));
    }

    // Otherwise classify via top-level navigationEndpoint (or flexColumn[0] browseEndpoint).
    let (browse_id, kind) = nav_browse.or_else(|| {
        flex_cols
            .first()
            .and_then(|c| {
                extract_runs(c.pointer("/musicResponsiveListItemFlexColumnRenderer/text"))
                    .iter()
                    .find_map(|r| extract_browse_endpoint(r.get("navigationEndpoint")))
            })
            .and_then(|(bid, pt)| classify_browse(&bid, pt.as_deref()).map(|k| (bid, k)))
    })?;

    let mut artist_names: Vec<String> = Vec::new();
    let mut artist_id: Option<String> = None;
    let mut fallback_artist: Option<String> = None;
    let mut year: Option<u32> = None;
    let mut song_count: u32 = 0;
    let mut album_count: u32 = 0;

    for run in meta_runs {
        let Some(text) = run
            .get("text")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !is_separator_text(s))
        else {
            continue;
        };

        if let Some((bid, pt)) = extract_browse_endpoint(run.get("navigationEndpoint"))
            && classify_browse(&bid, pt.as_deref()) == Some(BrowseKind::Artist)
        {
            artist_names.push(text.to_owned());
            if artist_id.is_none() {
                artist_id = Some(bid);
            }
            continue;
        }
        if let Some(y) = parse_year(text) {
            year = Some(y);
            continue;
        }
        if let Some(n) = parse_count_with_unit(text, &[" songs", " song", " tracks", " track"]) {
            song_count = n;
            continue;
        }
        if let Some(n) = parse_count_with_unit(text, &[" albums", " album"]) {
            album_count = n;
            continue;
        }
        if is_type_label(text) || is_stats_text(text) || is_duration_text(text) {
            continue;
        }
        if fallback_artist.is_none() {
            fallback_artist = Some(text.to_owned());
        }
    }

    let artist = if !artist_names.is_empty() {
        artist_names.join(", ")
    } else {
        fallback_artist.unwrap_or_default()
    };

    match kind {
        BrowseKind::Album => Some(ParsedItem::Album(Album {
            id: browse_id,
            name: title,
            artist,
            artist_id,
            year,
            song_count,
            duration: 0,
            starred,
            cover_art,
            source: None,
        })),
        BrowseKind::Artist => Some(ParsedItem::Artist(Artist {
            id: browse_id,
            name: title,
            album_count,
            starred,
            cover_art,
            source: None,
        })),
        BrowseKind::Playlist => Some(ParsedItem::Playlist(Playlist {
            id: normalize_playlist_id(&browse_id),
            name: title,
            song_count,
            source: None,
        })),
    }
}

fn extract_list_items(root: &Value) -> Vec<ParsedItem> {
    let mut out = Vec::new();
    walk_list_items(root, 0, &mut out);
    out
}

fn walk_list_items(val: &Value, depth: usize, out: &mut Vec<ParsedItem>) {
    if depth > MAX_JSON_DEPTH {
        return;
    }
    match val {
        Value::Object(map) => {
            if let Some(item) = map.get("musicResponsiveListItemRenderer") {
                if let Some(parsed) = parse_list_item(item) {
                    out.push(parsed);
                }
                return;
            }
            for child in map.values() {
                walk_list_items(child, depth + 1, out);
            }
        }
        Value::Array(arr) => {
            for child in arr {
                walk_list_items(child, depth + 1, out);
            }
        }
        _ => {}
    }
}

fn extract_watch_playlist_songs(root: &Value) -> Vec<Song> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    walk_watch_playlist(root, 0, &mut seen, &mut out);
    out
}

fn walk_watch_playlist(
    val: &Value,
    depth: usize,
    seen: &mut HashSet<String>,
    out: &mut Vec<Song>,
) {
    if depth > MAX_JSON_DEPTH {
        return;
    }
    match val {
        Value::Object(map) => {
            if let Some(item) = map.get("playlistPanelVideoRenderer") {
                if let Some(song) = parse_watch_playlist_item(item)
                    && seen.insert(song.id.clone())
                {
                    out.push(song);
                }
                return;
            }
            for child in map.values() {
                walk_watch_playlist(child, depth + 1, seen, out);
            }
        }
        Value::Array(arr) => {
            for child in arr {
                walk_watch_playlist(child, depth + 1, seen, out);
            }
        }
        _ => {}
    }
}

fn parse_watch_playlist_item(item: &Value) -> Option<Song> {
    let video_id = item
        .get("videoId")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())?
        .to_owned();
    let title = extract_text(item.get("title"))?;
    let duration = extract_text(item.get("lengthText"))
        .map(|s| parse_duration_secs(&s))
        .unwrap_or(0);
    let cover_art = extract_best_thumbnail(item.get("thumbnail"));
    let starred = item
        .get("menu")
        .is_some_and(|m| is_liked_in_value(m, 0));

    let byline_runs = {
        let long = extract_runs(item.get("longBylineText"));
        if !long.is_empty() {
            long
        } else {
            extract_runs(item.get("shortBylineText"))
        }
    };

    let mut artist_names: Vec<String> = Vec::new();
    let mut artist_id: Option<String> = None;
    let mut album = String::new();
    let mut album_id: Option<String> = None;
    let mut unlinked: Vec<String> = Vec::new();

    for run in byline_runs {
        let Some(text) = run
            .get("text")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !is_separator_text(s))
        else {
            continue;
        };

        if let Some((bid, pt)) = extract_browse_endpoint(run.get("navigationEndpoint")) {
            match classify_browse(&bid, pt.as_deref()) {
                Some(BrowseKind::Artist) => {
                    artist_names.push(text.to_owned());
                    if artist_id.is_none() {
                        artist_id = Some(bid);
                    }
                    continue;
                }
                Some(BrowseKind::Album) => {
                    if album.is_empty() {
                        album = text.to_owned();
                        album_id = Some(bid);
                    }
                    continue;
                }
                _ => {}
            }
        }
        if is_type_label(text) || is_stats_text(text) || parse_year(text).is_some() {
            continue;
        }
        unlinked.push(text.to_owned());
    }

    let mut unlinked_iter = unlinked.into_iter();
    let artist = if !artist_names.is_empty() {
        artist_names.join(", ")
    } else {
        unlinked_iter.next().unwrap_or_default()
    };
    if album.is_empty()
        && let Some(cand) = unlinked_iter.next()
    {
        album = cand;
    }

    Some(Song {
        id: video_id,
        title,
        artist,
        album,
        track: None,
        disc_number: None,
        duration,
        suffix: Some("m4a".to_owned()),
        content_type: Some("audio/mp4".to_owned()),
        bit_rate: None,
        sampling_rate: None,
        bit_depth: None,
        album_id,
        artist_id,
        starred,
        cover_art,
        source: None,
    })
}

fn extract_header_meta(root: &Value) -> Option<HeaderMeta> {
    walk_header_meta(root, 0)
}

fn walk_header_meta(val: &Value, depth: usize) -> Option<HeaderMeta> {
    if depth > MAX_JSON_DEPTH {
        return None;
    }
    match val {
        Value::Object(map) => {
            for key in [
                "musicDetailHeaderRenderer",
                "musicResponsiveHeaderRenderer",
                "musicImmersiveHeaderRenderer",
                "musicVisualHeaderRenderer",
            ] {
                if let Some(header) = map.get(key) {
                    return Some(parse_header_object(header));
                }
            }
            for child in map.values() {
                if let Some(meta) = walk_header_meta(child, depth + 1) {
                    return Some(meta);
                }
            }
            None
        }
        Value::Array(arr) => {
            for child in arr {
                if let Some(meta) = walk_header_meta(child, depth + 1) {
                    return Some(meta);
                }
            }
            None
        }
        _ => None,
    }
}

fn parse_header_object(header: &Value) -> HeaderMeta {
    let title = extract_text(header.get("title")).unwrap_or_default();
    let description = extract_text(header.get("description")).or_else(|| {
        extract_text(header.pointer("/description/musicDescriptionShelfRenderer/description"))
    });
    let thumbnail = extract_best_thumbnail(header.get("thumbnail"));

    let mut artist_names: Vec<String> = Vec::new();
    let mut artist_id: Option<String> = None;
    let mut fallback_artist: Option<String> = None;
    let mut year: Option<u32> = None;

    for run in extract_runs(header.get("straplineTextOne"))
        .iter()
        .chain(extract_runs(header.get("subtitle")).iter())
    {
        let Some(text) = run
            .get("text")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !is_separator_text(s))
        else {
            continue;
        };

        if let Some((bid, pt)) = extract_browse_endpoint(run.get("navigationEndpoint"))
            && classify_browse(&bid, pt.as_deref()) == Some(BrowseKind::Artist)
        {
            if !artist_names.iter().any(|n| n == text) {
                artist_names.push(text.to_owned());
            }
            if artist_id.is_none() {
                artist_id = Some(bid);
            }
            continue;
        }
        if let Some(y) = parse_year(text) {
            year = Some(y);
            continue;
        }
        if is_type_label(text) || is_stats_text(text) {
            continue;
        }
        if fallback_artist.is_none() {
            fallback_artist = Some(text.to_owned());
        }
    }

    let artist = if !artist_names.is_empty() {
        Some(artist_names.join(", "))
    } else {
        fallback_artist
    };

    HeaderMeta {
        title,
        artist,
        artist_id,
        year,
        description,
        thumbnail,
    }
}

fn extract_description_shelf(root: &Value) -> Option<String> {
    walk_description_shelf(root, 0)
}

fn walk_description_shelf(val: &Value, depth: usize) -> Option<String> {
    if depth > MAX_JSON_DEPTH {
        return None;
    }
    match val {
        Value::Object(map) => {
            if let Some(shelf) = map.get("musicDescriptionShelfRenderer")
                && let Some(desc) = extract_text(shelf.get("description"))
            {
                return Some(desc);
            }
            for child in map.values() {
                if let Some(desc) = walk_description_shelf(child, depth + 1) {
                    return Some(desc);
                }
            }
            None
        }
        Value::Array(arr) => {
            for child in arr {
                if let Some(desc) = walk_description_shelf(child, depth + 1) {
                    return Some(desc);
                }
            }
            None
        }
        _ => None,
    }
}

fn collect_albums(root: &Value) -> Vec<Album> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for item in extract_two_row_items(root)
        .into_iter()
        .chain(extract_list_items(root))
    {
        if let ParsedItem::Album(album) = item
            && seen.insert(album.id.clone())
        {
            out.push(album);
        }
    }
    out
}

fn collect_artists(root: &Value) -> Vec<Artist> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for item in extract_list_items(root)
        .into_iter()
        .chain(extract_two_row_items(root))
    {
        if let ParsedItem::Artist(artist) = item
            && seen.insert(artist.id.clone())
        {
            out.push(artist);
        }
    }
    out
}

fn collect_playlists(root: &Value) -> Vec<Playlist> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for item in extract_two_row_items(root)
        .into_iter()
        .chain(extract_list_items(root))
    {
        if let ParsedItem::Playlist(pl) = item
            && seen.insert(pl.id.clone())
        {
            out.push(pl);
        }
    }
    out
}

fn collect_songs(root: &Value) -> Vec<Song> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for item in extract_list_items(root) {
        if let ParsedItem::Song(song) = item
            && seen.insert(song.id.clone())
        {
            out.push(song);
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Unit & mock-server integration tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    #[test]
    fn sha1_matches_nist_fips_180_4_vectors() {
        assert_eq!(sha1_hex(b""), "da39a3ee5e6b4b0d3255bfef95601890afd80709");
        assert_eq!(sha1_hex(b"abc"), "a9993e364706816aba3e25717850c26c9cd0d89d");
        assert_eq!(
            sha1_hex(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"),
            "84983e441c3bd26ebaae4aa1f95129e5e54670f1"
        );
    }

    #[test]
    fn sapisidhash_header_computes_exact_format() {
        let header = sapisidhash_header("TEST_SAPISID", "https://music.youtube.com", 1_700_000_000);
        let expected_digest = sha1_hex(b"1700000000 TEST_SAPISID https://music.youtube.com");
        assert_eq!(header, format!("SAPISIDHASH 1700000000_{expected_digest}"));
        assert_eq!(
            header,
            "SAPISIDHASH 1700000000_71310cf19f96316399a5d529250337b88ddb02c4"
        );
    }

    #[test]
    fn descriptor_expand_path_and_yt_dlp_json_parsing() {
        let desc = descriptor();
        assert_eq!(desc.id, "ytmusic");
        assert_eq!(desc.name, "YouTube Music");
        assert_eq!(desc.auth, AuthKind::Token);
        assert_eq!(desc.capabilities, capabilities(true));

        assert_eq!(expand_path("/tmp/cookies.txt"), PathBuf::from("/tmp/cookies.txt"));
        if let Some(home) = dirs::home_dir() {
            assert_eq!(expand_path("~"), home);
            assert_eq!(expand_path("~/cookies.txt"), home.join("cookies.txt"));
        }

        let raw = br#"{
            "url": "https://rr1.googlevideo.com/videoplayback?itag=140",
            "ext": "m4a",
            "http_headers": { "User-Agent": "test-ua" }
        }"#;
        let resolved = parse_yt_dlp_json(raw).unwrap();
        assert_eq!(
            resolved.url,
            "https://rr1.googlevideo.com/videoplayback?itag=140"
        );
        assert_eq!(resolved.ext.as_deref(), Some("m4a"));
        assert_eq!(
            resolved.http_headers.get("User-Agent").map(String::as_str),
            Some("test-ua")
        );
    }

    #[test]
    fn parse_netscape_cookies_handles_httponly_and_domain_filtering() {
        let raw = "\
# Netscape HTTP Cookie File
# This is a comment

.example.com\tTRUE\t/\tTRUE\t2147483647\tIGNORE_ME\tnope
notyoutube.com\tTRUE\t/\tTRUE\t2147483647\tSPOOF\tbad
.google.com\tTRUE\t/\tTRUE\t2147483647\tNID\tabc123
.google.com\tTRUE\t/\tTRUE\t2147483647\tSAPISID\tgoogle_sapisid
#HttpOnly_.youtube.com\tTRUE\t/\tTRUE\t2147483647\tHSID\thsid_val
.youtube.com\tTRUE\t/\tTRUE\t2147483647\tSAPISID\tyt_sapisid
music.youtube.com\tFALSE\t/\tTRUE\t0\tYSC\tysc_val
";
        let header = parse_netscape_cookies(raw);
        assert!(header.contains("NID=abc123"));
        assert!(header.contains("HSID=hsid_val"));
        assert!(header.contains("SAPISID=yt_sapisid"));
        assert!(header.contains("YSC=ysc_val"));
        assert!(!header.contains("IGNORE_ME"));
        assert!(!header.contains("SPOOF"));
        assert!(!header.contains("google_sapisid"));
        assert_eq!(extract_sapisid(&header).as_deref(), Some("yt_sapisid"));
    }

    #[test]
    fn extract_sapisid_prefers_sapisid_and_falls_back_to_3papisid() {
        assert_eq!(
            extract_sapisid("A=1; __Secure-3PAPISID=sec_val; SAPISID=main_val").as_deref(),
            Some("main_val")
        );
        assert_eq!(
            extract_sapisid("A=1; __Secure-3PAPISID=sec_val; B=2").as_deref(),
            Some("sec_val")
        );
        assert_eq!(extract_sapisid("A=1; B=2"), None);
    }

    #[test]
    fn duration_and_cover_url_helpers_work() {
        assert_eq!(parse_duration_secs("3:42"), 222);
        assert_eq!(parse_duration_secs("1:02:03"), 3723);
        assert_eq!(parse_duration_secs("0:05"), 5);
        assert_eq!(parse_duration_secs("not-a-duration"), 0);

        assert_eq!(
            rewrite_cover_url(
                "https://lh3.googleusercontent.com/abc123=w120-h120-l90-rj",
                544
            ),
            "https://lh3.googleusercontent.com/abc123=w544-h544-l90-rj"
        );
        assert_eq!(
            rewrite_cover_url(
                "https://lh3.googleusercontent.com/abc123=w60-h60-p-l90-rj",
                600
            ),
            "https://lh3.googleusercontent.com/abc123=w600-h600-l90-rj"
        );
        let ytimg = "https://i.ytimg.com/vi/dQw4w9WgXcQ/hqdefault.jpg?sqp=-oaymwE&rs=AOn4";
        assert_eq!(rewrite_cover_url(ytimg, 544), ytimg);
    }

    #[test]
    fn parses_real_innertube_renderers() {
        let two_row_json = json!({
            "contents": {
                "sectionListRenderer": {
                    "contents": [
                        {
                            "musicCarouselShelfRenderer": {
                                "contents": [
                                    {
                                        "musicTwoRowItemRenderer": {
                                            "title": { "runs": [{ "text": "Random Access Memories" }] },
                                            "subtitle": {
                                                "runs": [
                                                    { "text": "Album" },
                                                    { "text": " • " },
                                                    {
                                                        "text": "Daft Punk",
                                                        "navigationEndpoint": {
                                                            "browseEndpoint": {
                                                                "browseId": "UC_daftpunk",
                                                                "browseEndpointContextSupportedConfigs": {
                                                                    "browseEndpointContextMusicConfig": {
                                                                        "pageType": "MUSIC_PAGE_TYPE_ARTIST"
                                                                    }
                                                                }
                                                            }
                                                        }
                                                    },
                                                    { "text": " • " },
                                                    { "text": "2013" }
                                                ]
                                            },
                                            "navigationEndpoint": {
                                                "browseEndpoint": {
                                                    "browseId": "MPREb_ram2013",
                                                    "browseEndpointContextSupportedConfigs": {
                                                        "browseEndpointContextMusicConfig": {
                                                            "pageType": "MUSIC_PAGE_TYPE_ALBUM"
                                                        }
                                                    }
                                                }
                                            },
                                            "thumbnailRenderer": {
                                                "musicThumbnailRenderer": {
                                                    "thumbnail": {
                                                        "thumbnails": [
                                                            { "url": "https://lh3.googleusercontent.com/ram=w120-h120-l90-rj", "width": 120, "height": 120 },
                                                            { "url": "https://lh3.googleusercontent.com/ram=w544-h544-l90-rj", "width": 544, "height": 544 }
                                                        ]
                                                    }
                                                }
                                            }
                                        }
                                    },
                                    {
                                        "musicTwoRowItemRenderer": {
                                            "title": { "runs": [{ "text": "Daft Punk" }] },
                                            "subtitle": { "runs": [{ "text": "Artist" }] },
                                            "navigationEndpoint": {
                                                "browseEndpoint": { "browseId": "UC_daftpunk" }
                                            }
                                        }
                                    },
                                    {
                                        "musicTwoRowItemRenderer": {
                                            "title": { "runs": [{ "text": "Late Night Synth" }] },
                                            "subtitle": { "runs": [{ "text": "Playlist" }, { "text": " • " }, { "text": "42 songs" }] },
                                            "navigationEndpoint": {
                                                "browseEndpoint": { "browseId": "VLPL_synth" }
                                            }
                                        }
                                    }
                                ]
                            }
                        }
                    ]
                }
            }
        });

        let albums = collect_albums(&two_row_json);
        assert_eq!(albums.len(), 1);
        assert_eq!(albums[0].id, "MPREb_ram2013");
        assert_eq!(albums[0].name, "Random Access Memories");
        assert_eq!(albums[0].artist, "Daft Punk");
        assert_eq!(albums[0].artist_id.as_deref(), Some("UC_daftpunk"));
        assert_eq!(albums[0].year, Some(2013));
        assert_eq!(
            albums[0].cover_art.as_deref(),
            Some("https://lh3.googleusercontent.com/ram=w544-h544-l90-rj")
        );

        let artists = collect_artists(&two_row_json);
        assert_eq!(artists.len(), 1);
        assert_eq!(artists[0].id, "UC_daftpunk");
        assert_eq!(artists[0].name, "Daft Punk");

        let playlists = collect_playlists(&two_row_json);
        assert_eq!(playlists.len(), 1);
        assert_eq!(playlists[0].id, "PL_synth");
        assert_eq!(playlists[0].name, "Late Night Synth");
        assert_eq!(playlists[0].song_count, 42);

        let list_json = json!({
            "musicShelfRenderer": {
                "contents": [
                    {
                        "musicResponsiveListItemRenderer": {
                            "playlistItemData": { "videoId": "vid_instant" },
                            "thumbnail": {
                                "musicThumbnailRenderer": {
                                    "thumbnail": {
                                        "thumbnails": [
                                            { "url": "https://lh3.googleusercontent.com/ic=w226-h226-l90-rj", "width": 226, "height": 226 }
                                        ]
                                    }
                                }
                            },
                            "flexColumns": [
                                {
                                    "musicResponsiveListItemFlexColumnRenderer": {
                                        "text": { "runs": [{ "text": "Instant Crush" }] }
                                    }
                                },
                                {
                                    "musicResponsiveListItemFlexColumnRenderer": {
                                        "text": {
                                            "runs": [
                                                {
                                                    "text": "Daft Punk",
                                                    "navigationEndpoint": { "browseEndpoint": { "browseId": "UC_daftpunk" } }
                                                },
                                                { "text": " • " },
                                                {
                                                    "text": "Random Access Memories",
                                                    "navigationEndpoint": { "browseEndpoint": { "browseId": "MPREb_ram2013" } }
                                                },
                                                { "text": " • " },
                                                { "text": "5:37" }
                                            ]
                                        }
                                    }
                                }
                            ],
                            "menu": {
                                "menuRenderer": {
                                    "topLevelButtons": [
                                        { "likeButtonRenderer": { "likeStatus": "LIKE" } }
                                    ]
                                }
                            }
                        }
                    }
                ]
            }
        });

        let songs = collect_songs(&list_json);
        assert_eq!(songs.len(), 1);
        assert_eq!(songs[0].id, "vid_instant");
        assert_eq!(songs[0].title, "Instant Crush");
        assert_eq!(songs[0].artist, "Daft Punk");
        assert_eq!(songs[0].artist_id.as_deref(), Some("UC_daftpunk"));
        assert_eq!(songs[0].album, "Random Access Memories");
        assert_eq!(songs[0].album_id.as_deref(), Some("MPREb_ram2013"));
        assert_eq!(songs[0].duration, 337);
        assert!(songs[0].starred);

        let watch_json = json!({
            "contents": {
                "playlistPanelRenderer": {
                    "contents": [
                        {
                            "playlistPanelVideoRenderer": {
                                "videoId": "vid_mix_1",
                                "title": { "runs": [{ "text": "Touch" }] },
                                "lengthText": { "runs": [{ "text": "8:18" }] },
                                "longBylineText": {
                                    "runs": [
                                        {
                                            "text": "Daft Punk",
                                            "navigationEndpoint": { "browseEndpoint": { "browseId": "UC_daftpunk" } }
                                        },
                                        { "text": " • " },
                                        {
                                            "text": "Random Access Memories",
                                            "navigationEndpoint": { "browseEndpoint": { "browseId": "MPREb_ram2013" } }
                                        }
                                    ]
                                }
                            }
                        }
                    ]
                }
            }
        });

        let watch_songs = extract_watch_playlist_songs(&watch_json);
        assert_eq!(watch_songs.len(), 1);
        assert_eq!(watch_songs[0].id, "vid_mix_1");
        assert_eq!(watch_songs[0].title, "Touch");
        assert_eq!(watch_songs[0].duration, 498);
        assert_eq!(watch_songs[0].artist, "Daft Punk");
        assert_eq!(watch_songs[0].album, "Random Access Memories");

        let header_json = json!({
            "header": {
                "musicDetailHeaderRenderer": {
                    "title": { "runs": [{ "text": "Discovery" }] },
                    "subtitle": {
                        "runs": [
                            { "text": "Album" },
                            { "text": " • " },
                            {
                                "text": "Daft Punk",
                                "navigationEndpoint": { "browseEndpoint": { "browseId": "UC_daftpunk" } }
                            },
                            { "text": " • " },
                            { "text": "2001" }
                        ]
                    },
                    "description": { "runs": [{ "text": "Second studio album." }] },
                    "thumbnail": {
                        "croppedSquareThumbnailRenderer": {
                            "thumbnail": {
                                "thumbnails": [
                                    { "url": "https://lh3.googleusercontent.com/disc=w544-h544-l90-rj", "width": 544, "height": 544 }
                                ]
                            }
                        }
                    }
                }
            }
        });
        let meta = extract_header_meta(&header_json).expect("header meta");
        assert_eq!(meta.title, "Discovery");
        assert_eq!(meta.artist.as_deref(), Some("Daft Punk"));
        assert_eq!(meta.artist_id.as_deref(), Some("UC_daftpunk"));
        assert_eq!(meta.year, Some(2001));
        assert_eq!(meta.description.as_deref(), Some("Second studio album."));
    }

    #[derive(Debug, Clone)]
    struct RecordedRequest {
        method: String,
        path: String,
        headers: HashMap<String, String>,
        body: String,
    }

    async fn spawn_mock_innertube() -> (String, Arc<Mutex<Vec<RecordedRequest>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let base = format!("http://{addr}");
        let base_for_server = base.clone();
        let recorded = Arc::new(Mutex::new(Vec::<RecordedRequest>::new()));
        let recorded_for_server = Arc::clone(&recorded);

        tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let base_url = base_for_server.clone();
                let log = Arc::clone(&recorded_for_server);
                tokio::spawn(async move {
                    let mut buf = Vec::new();
                    let mut tmp = [0u8; 4096];
                    let header_end;
                    loop {
                        let Ok(n) = stream.read(&mut tmp).await else {
                            return;
                        };
                        if n == 0 {
                            return;
                        }
                        buf.extend_from_slice(&tmp[..n]);
                        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                            header_end = pos + 4;
                            break;
                        }
                    }

                    let header_str = String::from_utf8_lossy(&buf[..header_end - 4]);
                    let mut lines = header_str.lines();
                    let req_line = lines.next().unwrap_or_default();
                    let mut parts = req_line.split_whitespace();
                    let method = parts.next().unwrap_or_default().to_owned();
                    let path = parts.next().unwrap_or_default().to_owned();

                    let mut headers = HashMap::new();
                    let mut content_length: usize = 0;
                    for line in lines {
                        if let Some((k, v)) = line.split_once(':') {
                            let kl = k.trim().to_ascii_lowercase();
                            let vt = v.trim().to_owned();
                            if kl == "content-length" {
                                content_length = vt.parse().unwrap_or(0);
                            }
                            headers.insert(kl, vt);
                        }
                    }

                    while buf.len() < header_end + content_length {
                        let Ok(n) = stream.read(&mut tmp).await else {
                            return;
                        };
                        if n == 0 {
                            break;
                        }
                        buf.extend_from_slice(&tmp[..n]);
                    }

                    let body_bytes = &buf[header_end..(header_end + content_length).min(buf.len())];
                    let body = String::from_utf8_lossy(body_bytes).into_owned();

                    log.lock().unwrap().push(RecordedRequest {
                        method: method.clone(),
                        path: path.clone(),
                        headers,
                        body: body.clone(),
                    });

                    let (status_line, content_type, resp_bytes): (&str, &str, Vec<u8>) =
                        if path.starts_with("/cover") {
                            (
                                "200 OK",
                                "image/png",
                                b"\x89PNG\r\n\x1a\nmock-cover-data".to_vec(),
                            )
                        } else if path == "/audio/forbidden" {
                            ("403 Forbidden", "text/plain", b"Forbidden".to_vec())
                        } else if path == "/audio/m4a_ios" {
                            (
                                "200 OK",
                                "audio/mp4",
                                b"MOCK-IOS-M4A-STREAM-BYTES".to_vec(),
                            )
                        } else if path.starts_with("/audio/") {
                            (
                                "200 OK",
                                "audio/mp4",
                                b"MOCK-M4A-AUDIO-STREAM-BYTES".to_vec(),
                            )
                        } else {
                            let req_json: Value =
                                serde_json::from_str(&body).unwrap_or(Value::Null);
                            let payload = mock_innertube_response(&base_url, &path, &req_json);
                            (
                                "200 OK",
                                "application/json",
                                serde_json::to_vec(&payload).unwrap(),
                            )
                        };

                    let header_out = format!(
                        "HTTP/1.1 {status_line}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        resp_bytes.len()
                    );
                    let _ = stream.write_all(header_out.as_bytes()).await;
                    let _ = stream.write_all(&resp_bytes).await;
                    let _ = stream.shutdown().await;
                });
            }
        });

        (base, recorded)
    }

    fn mock_innertube_response(base_url: &str, path: &str, req: &Value) -> Value {
        let cover_url = format!("{base_url}/cover=w120-h120-l90-rj");
        match path {
            "/youtubei/v1/browse" => {
                let bid = req
                    .get("browseId")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                match bid {
                    "FEmusic_home" | "FEmusic_new_releases_albums" | "FEmusic_liked_albums" => {
                        json!({
                            "contents": {
                                "sectionListRenderer": {
                                    "contents": [{
                                        "musicCarouselShelfRenderer": {
                                            "contents": [
                                                {
                                                    "musicTwoRowItemRenderer": {
                                                        "title": { "runs": [{ "text": "Discovery" }] },
                                                        "subtitle": {
                                                            "runs": [
                                                                { "text": "Album" },
                                                                { "text": " • " },
                                                                {
                                                                    "text": "Daft Punk",
                                                                    "navigationEndpoint": { "browseEndpoint": { "browseId": "UC_dp" } }
                                                                },
                                                                { "text": " • " },
                                                                { "text": "2001" }
                                                            ]
                                                        },
                                                        "navigationEndpoint": { "browseEndpoint": { "browseId": "MPREb_disc" } },
                                                        "thumbnailRenderer": {
                                                            "musicThumbnailRenderer": {
                                                                "thumbnail": { "thumbnails": [{ "url": cover_url, "width": 120, "height": 120 }] }
                                                            }
                                                        }
                                                    }
                                                }
                                            ]
                                        }
                                    }]
                                }
                            }
                        })
                    }
                    "FEmusic_library_corpus_track_artists" => json!({
                        "contents": {
                            "musicShelfRenderer": {
                                "contents": [{
                                    "musicResponsiveListItemRenderer": {
                                        "navigationEndpoint": { "browseEndpoint": { "browseId": "UC_dp" } },
                                        "flexColumns": [{
                                            "musicResponsiveListItemFlexColumnRenderer": {
                                                "text": { "runs": [{ "text": "Daft Punk" }] }
                                            }
                                        }]
                                    }
                                }]
                            }
                        }
                    }),
                    "UC_dp" => json!({
                        "header": {
                            "musicImmersiveHeaderRenderer": {
                                "title": { "runs": [{ "text": "Daft Punk" }] },
                                "description": { "runs": [{ "text": "French electronic duo." }] }
                            }
                        },
                        "contents": {
                            "musicCarouselShelfRenderer": {
                                "contents": [{
                                    "musicTwoRowItemRenderer": {
                                        "title": { "runs": [{ "text": "Discovery" }] },
                                        "subtitle": { "runs": [{ "text": "Album" }, { "text": " • " }, { "text": "2001" }] },
                                        "navigationEndpoint": { "browseEndpoint": { "browseId": "MPREb_disc" } }
                                    }
                                }]
                            }
                        }
                    }),
                    "MPREb_disc" => json!({
                        "header": {
                            "musicResponsiveHeaderRenderer": {
                                "title": { "runs": [{ "text": "Discovery" }] },
                                "straplineTextOne": {
                                    "runs": [{
                                        "text": "Daft Punk",
                                        "navigationEndpoint": { "browseEndpoint": { "browseId": "UC_dp" } }
                                    }]
                                },
                                "subtitle": { "runs": [{ "text": "Album" }, { "text": " • " }, { "text": "2001" }] },
                                "thumbnail": {
                                    "musicThumbnailRenderer": {
                                        "thumbnail": { "thumbnails": [{ "url": cover_url, "width": 120, "height": 120 }] }
                                    }
                                }
                            }
                        },
                        "contents": {
                            "musicShelfRenderer": {
                                "contents": [
                                    {
                                        "musicResponsiveListItemRenderer": {
                                            "playlistItemData": { "videoId": "vid_omt" },
                                            "flexColumns": [{
                                                "musicResponsiveListItemFlexColumnRenderer": {
                                                    "text": { "runs": [{ "text": "One More Time" }] }
                                                }
                                            }],
                                            "fixedColumns": [{
                                                "musicResponsiveListItemFixedColumnRenderer": {
                                                    "text": { "runs": [{ "text": "5:20" }] }
                                                }
                                            }]
                                        }
                                    },
                                    {
                                        "musicResponsiveListItemRenderer": {
                                            "playlistItemData": { "videoId": "vid_aero" },
                                            "flexColumns": [{
                                                "musicResponsiveListItemFlexColumnRenderer": {
                                                    "text": { "runs": [{ "text": "Aerodynamic" }] }
                                                }
                                            }],
                                            "fixedColumns": [{
                                                "musicResponsiveListItemFixedColumnRenderer": {
                                                    "text": { "runs": [{ "text": "3:27" }] }
                                                }
                                            }]
                                        }
                                    }
                                ]
                            }
                        }
                    }),
                    "FEmusic_liked_playlists" => json!({
                        "contents": {
                            "gridRenderer": {
                                "items": [{
                                    "musicTwoRowItemRenderer": {
                                        "title": { "runs": [{ "text": "Electro Favorites" }] },
                                        "subtitle": { "runs": [{ "text": "Playlist" }, { "text": " • " }, { "text": "12 songs" }] },
                                        "navigationEndpoint": { "browseEndpoint": { "browseId": "VLPL_elec" } }
                                    }
                                }]
                            }
                        }
                    }),
                    "VLPL_elec" | "VLLM" => json!({
                        "contents": {
                            "musicPlaylistShelfRenderer": {
                                "contents": [{
                                    "musicResponsiveListItemRenderer": {
                                        "playlistItemData": { "videoId": "vid_omt" },
                                        "flexColumns": [
                                            {
                                                "musicResponsiveListItemFlexColumnRenderer": {
                                                    "text": { "runs": [{ "text": "One More Time" }] }
                                                }
                                            },
                                            {
                                                "musicResponsiveListItemFlexColumnRenderer": {
                                                    "text": {
                                                        "runs": [
                                                            { "text": "Daft Punk", "navigationEndpoint": { "browseEndpoint": { "browseId": "UC_dp" } } },
                                                            { "text": " • " },
                                                            { "text": "5:20" }
                                                        ]
                                                    }
                                                }
                                            }
                                        ]
                                    }
                                }]
                            }
                        }
                    }),
                    _ => json!({}),
                }
            }
            "/youtubei/v1/search" => {
                let params = req.get("params").and_then(Value::as_str).unwrap_or_default();
                if params == SEARCH_PARAMS_ARTISTS {
                    json!({
                        "contents": {
                            "musicShelfRenderer": {
                                "contents": [{
                                    "musicResponsiveListItemRenderer": {
                                        "navigationEndpoint": { "browseEndpoint": { "browseId": "UC_dp" } },
                                        "flexColumns": [{
                                            "musicResponsiveListItemFlexColumnRenderer": {
                                                "text": { "runs": [{ "text": "Daft Punk" }] }
                                            }
                                        }]
                                    }
                                }]
                            }
                        }
                    })
                } else if params == SEARCH_PARAMS_ALBUMS {
                    json!({
                        "contents": {
                            "musicShelfRenderer": {
                                "contents": [{
                                    "musicResponsiveListItemRenderer": {
                                        "navigationEndpoint": { "browseEndpoint": { "browseId": "MPREb_disc" } },
                                        "flexColumns": [
                                            {
                                                "musicResponsiveListItemFlexColumnRenderer": {
                                                    "text": { "runs": [{ "text": "Discovery" }] }
                                                }
                                            },
                                            {
                                                "musicResponsiveListItemFlexColumnRenderer": {
                                                    "text": { "runs": [{ "text": "Album" }, { "text": " • " }, { "text": "Daft Punk" }, { "text": " • " }, { "text": "2001" }] }
                                                }
                                            }
                                        ]
                                    }
                                }]
                            }
                        }
                    })
                } else {
                    json!({
                        "contents": {
                            "musicShelfRenderer": {
                                "contents": [{
                                    "musicResponsiveListItemRenderer": {
                                        "playlistItemData": { "videoId": "vid_omt" },
                                        "flexColumns": [
                                            {
                                                "musicResponsiveListItemFlexColumnRenderer": {
                                                    "text": { "runs": [{ "text": "One More Time" }] }
                                                }
                                            },
                                            {
                                                "musicResponsiveListItemFlexColumnRenderer": {
                                                    "text": { "runs": [{ "text": "Daft Punk" }, { "text": " • " }, { "text": "5:20" }] }
                                                }
                                            }
                                        ]
                                    }
                                }]
                            }
                        }
                    })
                }
            }
            "/youtubei/v1/next" => json!({
                "contents": {
                    "playlistPanelRenderer": {
                        "contents": [
                            {
                                "playlistPanelVideoRenderer": {
                                    "videoId": "vid_omt",
                                    "title": { "runs": [{ "text": "One More Time" }] },
                                    "lengthText": { "runs": [{ "text": "5:20" }] }
                                }
                            },
                            {
                                "playlistPanelVideoRenderer": {
                                    "videoId": "vid_dl",
                                    "title": { "runs": [{ "text": "Digital Love" }] },
                                    "lengthText": { "runs": [{ "text": "4:58" }] },
                                    "longBylineText": { "runs": [{ "text": "Daft Punk" }] }
                                }
                            }
                        ]
                    }
                }
            }),
            "/youtubei/v1/like/like" | "/youtubei/v1/like/removelike" => json!({ "status": "OK" }),
            "/youtubei/v1/player" => {
                let vid = req.get("videoId").and_then(Value::as_str).unwrap_or_default();
                let client_name = req
                    .pointer("/context/client/clientName")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                if vid == "vid_all_fail" {
                    return json!({});
                }
                if vid == "vid_ios_only" {
                    if client_name == IOS_CLIENT_NAME {
                        return json!({
                            "streamingData": {
                                "adaptiveFormats": [{
                                    "itag": 140,
                                    "mimeType": "audio/mp4; codecs=\"mp4a.40.2\"",
                                    "bitrate": 128000,
                                    "url": format!("{base_url}/audio/m4a_ios")
                                }]
                            }
                        });
                    }
                    return json!({});
                }
                json!({
                    "streamingData": {
                        "adaptiveFormats": [
                            {
                                "itag": 251,
                                "mimeType": "audio/webm; codecs=\"opus\"",
                                "bitrate": 160000,
                                "url": format!("{base_url}/audio/opus")
                            },
                            {
                                "itag": 140,
                                "mimeType": "audio/mp4; codecs=\"mp4a.40.2\"",
                                "bitrate": 128000,
                                "url": format!("{base_url}/audio/m4a_128")
                            },
                            {
                                "itag": 141,
                                "mimeType": "audio/mp4; codecs=\"mp4a.40.2\"",
                                "bitrate": 256000,
                                "url": format!("{base_url}/audio/m4a_256")
                            }
                        ]
                    }
                })
            }
            _ => json!({}),
        }
    }

    #[tokio::test]
    async fn guest_mode_capabilities_browse_search_mix_and_player_fallback() {
        let (base, recorded) = spawn_mock_innertube().await;

        let client = YtMusicClient::connect_with_base(
            &base,
            None,
            None,
            Some("__nonexistent_yt_dlp_for_test__"),
        )
        .await
        .expect("guest connect");

        assert!(!client.is_authenticated());
        assert_eq!(client.cookies_path(), None);
        assert_eq!(client.cache_key(), "ytmusic-guest");

        let caps = client.capabilities();
        assert!(caps.browse_home);
        assert!(caps.browse_albums);
        assert!(caps.search);
        assert!(caps.similar_mix);
        assert!(!caps.browse_artists);
        assert!(!caps.playlists);
        assert!(!caps.starred);
        assert!(!caps.radio);
        assert!(!caps.scrobble);

        // Guest mode must not send Authorization or Cookie headers.
        {
            let reqs = recorded.lock().unwrap();
            assert!(!reqs.is_empty());
            assert!(!reqs[0].headers.contains_key("authorization"));
            assert!(!reqs[0].headers.contains_key("cookie"));
        }

        // Album list
        let albums = client.album_list(AlbumList::Newest, 10, 0).await.unwrap();
        assert_eq!(albums.len(), 1);
        assert_eq!(albums[0].id, "MPREb_disc");

        // Album detail propagates album/artist/cover/track
        let (album, songs) = client.album("MPREb_disc").await.unwrap();
        assert_eq!(album.name, "Discovery");
        assert_eq!(album.artist, "Daft Punk");
        assert_eq!(album.song_count, 2);
        assert_eq!(album.duration, 320 + 207);
        assert_eq!(songs.len(), 2);
        assert_eq!(songs[0].track, Some(1));
        assert_eq!(songs[0].album, "Discovery");
        assert_eq!(songs[0].artist, "Daft Punk");
        assert_eq!(songs[1].track, Some(2));

        // Artist detail & info
        let (artist, artist_albums) = client.artist("UC_dp").await.unwrap();
        assert_eq!(artist.name, "Daft Punk");
        assert_eq!(artist_albums.len(), 1);
        assert_eq!(artist_albums[0].artist, "Daft Punk");
        let info = client.artist_info("UC_dp").await.unwrap();
        assert_eq!(info.about(), Some("French electronic duo."));

        // Search
        let found = client.search_page("daft", 0, 5, 0, 5, 0, 5).await.unwrap();
        assert_eq!(found.artists.len(), 1);
        assert_eq!(found.albums.len(), 1);
        assert_eq!(found.songs.len(), 1);

        // Endless Mix filters out seed video ID
        let mix = client.similar_songs("vid_omt", 10).await.unwrap();
        assert_eq!(mix.len(), 1);
        assert_eq!(mix[0].id, "vid_dl");
        assert_eq!(mix[0].title, "Digital Love");

        // Starred in guest mode is empty; set_starred rejects
        assert!(client.starred().await.unwrap().songs.is_empty());
        assert!(client.set_starred(StarKind::Song, "vid_omt", true).await.is_err());

        // Cover art rewrites Google =w120-h120 suffix and fetches bytes
        let cover = client
            .cover_art(&format!("{base}/cover=w120-h120-l90-rj"), 544)
            .await
            .unwrap();
        assert!(cover.starts_with(b"\x89PNG"));
        assert!(
            recorded
                .lock()
                .unwrap()
                .iter()
                .any(|r| r.path == "/cover=w544-h544-l90-rj")
        );

        // open_song falls back to InnerTube ANDROID_MUSIC player and prefers highest-bitrate audio/mp4 (itag 141 over opus 251)
        let source = client.open_song(&songs[0]).await.unwrap();
        let AudioSource::Http {
            response,
            suffix,
            mime,
            live,
        } = source
        else {
            panic!("expected AudioSource::Http");
        };
        assert_eq!(suffix.as_deref(), Some("m4a"));
        assert_eq!(mime.as_deref(), Some("audio/mp4"));
        assert!(!live);
        let bytes = response.bytes().await.unwrap();
        assert_eq!(bytes.as_ref(), b"MOCK-M4A-AUDIO-STREAM-BYTES");
        assert!(
            recorded
                .lock()
                .unwrap()
                .iter()
                .any(|r| r.path == "/audio/m4a_256")
        );
    }

    #[tokio::test]
    async fn authenticated_mode_sends_sapisidhash_and_unlocks_personal_library() {
        let (base, recorded) = spawn_mock_innertube().await;

        let mut cookie_file = NamedTempFile::new().unwrap();
        writeln!(
            cookie_file,
            "# Netscape HTTP Cookie File\n\
             #HttpOnly_.youtube.com\tTRUE\t/\tTRUE\t2147483647\tHSID\thsid123\n\
             .youtube.com\tTRUE\t/\tTRUE\t2147483647\tSAPISID\tmy_secret_sapisid"
        )
        .unwrap();
        cookie_file.flush().unwrap();

        let client = YtMusicClient::connect_with_base(
            &base,
            Some(cookie_file.path().to_str().unwrap()),
            None,
            Some("__nonexistent_yt_dlp_for_test__"),
        )
        .await
        .expect("auth connect");

        assert!(client.is_authenticated());
        assert_eq!(client.cookies_path(), Some(cookie_file.path()));
        assert!(client.cache_key().starts_with("ytmusic-"));
        assert_ne!(client.cache_key(), "ytmusic-guest");

        let caps = client.capabilities();
        assert!(caps.browse_home);
        assert!(caps.browse_artists);
        assert!(caps.browse_albums);
        assert!(caps.playlists);
        assert!(caps.starred);
        assert!(caps.search);
        assert!(caps.similar_mix);
        assert!(!caps.radio);
        assert!(!caps.scrobble);

        // Verify Authorization: SAPISIDHASH and Cookie headers were sent
        {
            let reqs = recorded.lock().unwrap();
            let first = &reqs[0];
            let auth = first
                .headers
                .get("authorization")
                .expect("Authorization header");
            assert!(auth.starts_with("SAPISIDHASH "));
            let cookie = first.headers.get("cookie").expect("Cookie header");
            assert!(cookie.contains("SAPISID=my_secret_sapisid"));
            assert!(cookie.contains("HSID=hsid123"));
            assert_eq!(
                first.headers.get("x-goog-authuser").map(String::as_str),
                Some("0")
            );
        }

        // Artists, Playlists, Playlist Songs, Starred, Set Starred
        let artists = client.artists().await.unwrap();
        assert_eq!(artists.len(), 1);
        assert_eq!(artists[0].id, "UC_dp");

        let playlists = client.playlists().await.unwrap();
        assert_eq!(playlists.len(), 1);
        assert_eq!(playlists[0].id, "PL_elec");
        assert_eq!(playlists[0].name, "Electro Favorites");

        let pl_songs = client.playlist_songs("PL_elec").await.unwrap();
        assert_eq!(pl_songs.len(), 1);
        assert_eq!(pl_songs[0].id, "vid_omt");

        let starred = client.starred().await.unwrap();
        assert_eq!(starred.songs.len(), 1);
        assert!(starred.songs[0].starred);

        client
            .set_starred(StarKind::Song, "vid_omt", true)
            .await
            .unwrap();
        client
            .set_starred(StarKind::Song, "vid_omt", false)
            .await
            .unwrap();

        let reqs = recorded.lock().unwrap();
        assert!(reqs.iter().any(|r| {
            r.method == "POST"
                && r.path == "/youtubei/v1/like/like"
                && r.body.contains("\"videoId\":\"vid_omt\"")
        }));
        assert!(reqs.iter().any(|r| {
            r.method == "POST"
                && r.path == "/youtubei/v1/like/removelike"
                && r.body.contains("\"videoId\":\"vid_omt\"")
        }));
    }

    #[tokio::test]
    async fn cookie_header_auth_accepts_cookie_prefix_and_rejects_missing_sapisid() {
        let (base, _) = spawn_mock_innertube().await;

        let ok = YtMusicClient::connect_with_base(
            &base,
            None,
            Some("Cookie: FOO=bar; __Secure-3PAPISID=abc999"),
            Some("__nonexistent_yt_dlp_for_test__"),
        )
        .await;
        assert!(ok.is_ok());
        assert!(ok.unwrap().is_authenticated());

        let err = YtMusicClient::connect_with_base(
            &base,
            None,
            Some("FOO=bar; BAZ=qux"),
            Some("__nonexistent_yt_dlp_for_test__"),
        )
        .await;
        assert!(err.is_err());
    }

    #[test]
    fn filter_netscape_cookies_keeps_only_youtube_and_google_domains() {
        let raw = "\
# Netscape HTTP Cookie File
# Comment line
.github.com\tTRUE\t/\tTRUE\t2147483647\tuser_session\tgh_secret
mybank.com\tFALSE\t/\tTRUE\t2147483647\tAUTH\tbank_secret
evilyoutube.com\tFALSE\t/\tTRUE\t2147483647\tSAPISID\tevil_sap
evilgoogle.com\tFALSE\t/\tTRUE\t2147483647\tSID\tevil_google
..youtube.com\tTRUE\t/\tTRUE\t2147483647\tBAD\tbad_dot
.youtube.com\tTRUE\t/\tTRUE\t2147483647\tSAPISID\tgood_sap
#HttpOnly_.youtube.com\tTRUE\t/\tTRUE\t2147483647\tHSID\tgood_hsid
music.youtube.com\tFALSE\t/\tTRUE\t2147483647\tYSC\tgood_ysc
.google.com\tTRUE\t/\tTRUE\t2147483647\tSID\tgood_sid
";

        let filtered = filter_netscape_cookies(raw);
        assert!(filtered.starts_with("# Netscape HTTP Cookie File\n"));
        assert!(!filtered.contains("github.com"));
        assert!(!filtered.contains("mybank.com"));
        assert!(!filtered.contains("bank_secret"));
        assert!(!filtered.contains("evilyoutube.com"));
        assert!(!filtered.contains("evilgoogle.com"));
        assert!(!filtered.contains("..youtube.com"));

        assert!(filtered.contains(".youtube.com\tTRUE\t/\tTRUE\t2147483647\tSAPISID\tgood_sap\n"));
        assert!(
            filtered.contains("#HttpOnly_.youtube.com\tTRUE\t/\tTRUE\t2147483647\tHSID\tgood_hsid\n")
        );
        assert!(
            filtered.contains("music.youtube.com\tFALSE\t/\tTRUE\t2147483647\tYSC\tgood_ysc\n")
        );
        assert!(filtered.contains(".google.com\tTRUE\t/\tTRUE\t2147483647\tSID\tgood_sid\n"));

        assert_eq!(filtered.lines().count(), 5);
    }

    #[test]
    fn detect_browsers_in_finds_standard_and_flatpak_dirs() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        let cfg = home.join(".config");
        std::fs::create_dir_all(home.join(".mozilla/firefox")).unwrap();
        std::fs::create_dir_all(home.join(".zen")).unwrap();
        std::fs::create_dir_all(cfg.join("google-chrome")).unwrap();
        std::fs::create_dir_all(
            home.join(".var/app/com.brave.Browser/.config/BraveSoftware/Brave-Browser"),
        )
        .unwrap();
        // Also create a second firefox dir to verify deduplication.
        std::fs::create_dir_all(home.join("snap/firefox/common/.mozilla/firefox")).unwrap();

        let detected = detect_browsers_in(&home, &cfg);
        assert_eq!(
            detected,
            vec![
                BrowserOption {
                    id: "firefox".to_owned(),
                    name: "Firefox".to_owned(),
                },
                BrowserOption {
                    id: "zen".to_owned(),
                    name: "Zen".to_owned(),
                },
                BrowserOption {
                    id: "chrome".to_owned(),
                    name: "Chrome".to_owned(),
                },
                BrowserOption {
                    id: "brave".to_owned(),
                    name: "Brave".to_owned(),
                },
            ]
        );

        // Flatpak Brave and Zen resolve to explicit `<base>:<dir>` yt-dlp specs.
        let (brave_name, brave_spec) =
            resolve_browser_spec_in("brave", Some(&home), Some(&cfg)).unwrap();
        assert_eq!(brave_name, "Brave");
        assert!(brave_spec.starts_with("brave:"));
        assert!(brave_spec.contains(".var/app/com.brave.Browser"));

        let (zen_name, zen_spec) =
            resolve_browser_spec_in("zen", Some(&home), Some(&cfg)).unwrap();
        assert_eq!(zen_name, "Zen");
        assert_eq!(zen_spec, format!("firefox:{}", home.join(".zen").display()));

        // Native Chrome resolves cleanly without an explicit directory suffix.
        let (chrome_name, chrome_spec) =
            resolve_browser_spec_in("chrome", Some(&home), Some(&cfg)).unwrap();
        assert_eq!(chrome_name, "Chrome");
        assert_eq!(chrome_spec, "chrome");
    }

    #[test]
    fn resolve_browser_spec_rejects_unknown_and_flag_injection() {
        for bad in [
            "",
            "   ",
            "--exec=id",
            "-v",
            "../foo",
            "chrome;id",
            "firefox:custom",
            "chrome+gnomekeyring",
            "unknown",
        ] {
            assert!(
                resolve_browser_spec(bad).is_err(),
                "expected error for browser id {bad:?}"
            );
        }

        // All allowlisted browsers succeed (with a fake home so Zen has a path).
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        let cfg = home.join(".config");
        for good in [
            "firefox", "zen", "chrome", "brave", "chromium", "vivaldi", "edge", "opera", "whale",
        ] {
            let (name, spec) = resolve_browser_spec_in(good, Some(home), Some(&cfg)).unwrap();
            assert!(!name.is_empty());
            assert!(!spec.starts_with('-'));
        }

        assert_eq!(
            with_yt_dlp_keyring("chrome", "gnomekeyring"),
            "chrome+gnomekeyring"
        );
        assert_eq!(
            with_yt_dlp_keyring("brave:/home/u/.var/app/brave", "kwallet6"),
            "brave+kwallet6:/home/u/.var/app/brave"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn import_cookies_from_browser_with_fake_yt_dlp_script() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = tempfile::tempdir().unwrap();
        let dump_log = tmp.path().join("dump_path.txt");
        let script = tmp.path().join("fake-yt-dlp.sh");
        let body = format!(
            "#!/bin/sh\n\
             cookies_file=\"\"\n\
             while [ $# -gt 0 ]; do\n\
               if [ \"$1\" = \"--cookies\" ]; then\n\
                 shift\n\
                 cookies_file=\"$1\"\n\
               fi\n\
               shift\n\
             done\n\
             first_line=\"\"\n\
             if [ ! -s \"$cookies_file\" ] || ! IFS= read -r first_line < \"$cookies_file\" || [ \"$first_line\" != \"# Netscape HTTP Cookie File\" ]; then\n\
               printf \"ERROR: '%s' does not look like a Netscape format cookies file\\n\" \"$cookies_file\" >&2\n\
               exit 1\n\
             fi\n\
             printf '%s' \"$cookies_file\" > {:?}\n\
             cat <<'EOF' > \"$cookies_file\"\n\
             # Netscape HTTP Cookie File\n\
             bank.example\tFALSE\t/\tTRUE\t2147483647\tBANK_TOKEN\tsuper_secret_bank\n\
             #HttpOnly_.youtube.com\tTRUE\t/\tTRUE\t2147483647\tHSID\thsid_ok\n\
             music.youtube.com\tFALSE\t/\tTRUE\t2147483647\tSAPISID\timported_sapisid_42\n\
             EOF\n",
            dump_log
        );
        std::fs::write(&script, body).unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();

        let imported = import_cookies_from_browser("chrome", Some(script.to_str().unwrap()))
            .await
            .unwrap();
        assert_eq!(imported.browser_id, "chrome");
        assert_eq!(imported.display_name, "Chrome");
        assert!(!imported.filtered_netscape.contains("bank.example"));
        assert!(!imported.filtered_netscape.contains("super_secret_bank"));
        assert!(imported.filtered_netscape.contains("#HttpOnly_.youtube.com"));
        assert!(imported.filtered_netscape.contains("imported_sapisid_42"));
        assert_eq!(
            extract_sapisid(&imported.cookie_header).as_deref(),
            Some("imported_sapisid_42")
        );

        // Verify the temporary unfiltered dump file was immediately unlinked.
        let dumped_path = std::fs::read_to_string(&dump_log).unwrap();
        assert!(!dumped_path.is_empty());
        assert!(
            !Path::new(&dumped_path).exists(),
            "temporary unfiltered cookie dump leaked at {dumped_path}"
        );

        // Verify missing-SAPISID returns the clear actionable error.
        let empty_script = tmp.path().join("fake-yt-dlp-empty.sh");
        let empty_body = "#!/bin/sh\n\
             cookies_file=\"\"\n\
             while [ $# -gt 0 ]; do\n\
               if [ \"$1\" = \"--cookies\" ]; then\n\
                 shift\n\
                 cookies_file=\"$1\"\n\
               fi\n\
               shift\n\
             done\n\
             printf '# Netscape HTTP Cookie File\\nbank.example\\tFALSE\\t/\\tTRUE\\t2147483647\\tFOO\\tbar\\n' > \"$cookies_file\"\n";
        std::fs::write(&empty_script, empty_body).unwrap();
        std::fs::set_permissions(&empty_script, std::fs::Permissions::from_mode(0o755)).unwrap();

        let err = import_cookies_from_browser("chrome", Some(empty_script.to_str().unwrap()))
            .await
            .unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("No YouTube Music session found in Chrome"));
    }

    #[cfg(unix)]
    #[test]
    fn save_managed_browser_cookies_writes_0600_file() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = tempfile::tempdir().unwrap();
        let content = "# Netscape HTTP Cookie File\n.youtube.com\tTRUE\t/\tTRUE\t2147483647\tSAPISID\tsap1\n";
        let path = save_managed_browser_cookies(tmp.path(), "chrome", content).unwrap();
        assert_eq!(
            path.file_name().and_then(|n| n.to_str()),
            Some("ytmusic-browser-chrome.cookies.txt")
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), content);
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);

        // Path traversal / invalid browser ID is rejected.
        assert!(save_managed_browser_cookies(tmp.path(), "../evil", content).is_err());
    }

    #[test]
    fn resolve_yt_dlp_binary_expands_tilde_and_prefers_local_bin() {
        let tmp = tempfile::tempdir().unwrap();
        let local_bin = tmp.path().join("local_bin");
        std::fs::create_dir_all(&local_bin).unwrap();

        // Configured path expands leading `~`.
        if let Some(home) = dirs::home_dir() {
            assert_eq!(
                resolve_yt_dlp_binary_in(Some("~/tools/yt-dlp"), Some(&local_bin)),
                home.join("tools/yt-dlp").to_string_lossy()
            );
            assert_eq!(
                resolve_yt_dlp_binary(Some("~/tools/yt-dlp")),
                home.join("tools/yt-dlp").to_string_lossy()
            );
        }

        // Without local executable, falls back to `"yt-dlp"`.
        assert_eq!(resolve_yt_dlp_binary_in(None, Some(&local_bin)), "yt-dlp");
        assert_eq!(
            resolve_yt_dlp_binary_in(Some("   "), Some(&local_bin)),
            "yt-dlp"
        );

        let local_yt_dlp = local_bin.join("yt-dlp");
        std::fs::write(&local_yt_dlp, "#!/bin/sh\n").unwrap();

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            // Non-executable file in local_bin is ignored.
            std::fs::set_permissions(&local_yt_dlp, std::fs::Permissions::from_mode(0o644))
                .unwrap();
            assert_eq!(resolve_yt_dlp_binary_in(None, Some(&local_bin)), "yt-dlp");

            // Executable file in local_bin is preferred over plain `"yt-dlp"`.
            std::fs::set_permissions(&local_yt_dlp, std::fs::Permissions::from_mode(0o755))
                .unwrap();
            assert_eq!(
                resolve_yt_dlp_binary_in(None, Some(&local_bin)),
                local_yt_dlp.to_string_lossy()
            );

            // JS runtime detection prefers node only when deno is absent.
            let dir_empty = tmp.path().join("bin_empty");
            let dir_node = tmp.path().join("bin_node");
            let dir_deno = tmp.path().join("bin_deno");
            std::fs::create_dir_all(&dir_empty).unwrap();
            std::fs::create_dir_all(&dir_node).unwrap();
            std::fs::create_dir_all(&dir_deno).unwrap();

            let fake_node = dir_node.join("node");
            std::fs::write(&fake_node, "#!/bin/sh\n").unwrap();
            std::fs::set_permissions(&fake_node, std::fs::Permissions::from_mode(0o755)).unwrap();

            let fake_deno = dir_deno.join("deno");
            std::fs::write(&fake_deno, "#!/bin/sh\n").unwrap();
            std::fs::set_permissions(&fake_deno, std::fs::Permissions::from_mode(0o755)).unwrap();

            assert_eq!(detect_js_runtime_arg_in(std::slice::from_ref(&dir_empty)), None);
            assert_eq!(
                detect_js_runtime_arg_in(&[dir_empty, dir_node.clone()]),
                Some("node")
            );
            assert_eq!(
                detect_js_runtime_arg_in(&[dir_node, dir_deno]),
                None
            );
        }
    }

    #[test]
    fn parse_yt_dlp_json_rejects_hls_and_dash_manifests() {
        for proto in ["m3u8_native", "m3u8", "http_dash_segments"] {
            let raw = serde_json::to_vec(&json!({
                "url": "https://manifest.googlevideo.com/api/manifest/hls_playlist/foo.m3u8",
                "ext": "m4a",
                "protocol": proto
            }))
            .unwrap();
            let err = parse_yt_dlp_json(&raw).err().expect("manifest should fail");
            let msg = format!("{err:#}");
            assert!(
                msg.contains("HLS/DASH") && msg.contains(proto),
                "unexpected error for {proto}: {msg}"
            );
        }

        // Direct HTTPS stream is accepted.
        let direct = serde_json::to_vec(&json!({
            "url": "https://rr1.googlevideo.com/videoplayback?itag=140",
            "ext": "m4a",
            "protocol": "https"
        }))
        .unwrap();
        let resolved = parse_yt_dlp_json(&direct).unwrap();
        assert_eq!(
            resolved.url,
            "https://rr1.googlevideo.com/videoplayback?itag=140"
        );
        assert_eq!(resolved.ext.as_deref(), Some("m4a"));

        // `requested_formats` with only m3u8_native is rejected cleanly.
        let req_fmt_m3u8 = serde_json::to_vec(&json!({
            "requested_formats": [{
                "url": "https://manifest.googlevideo.com/foo.m3u8",
                "ext": "m4a",
                "protocol": "m3u8_native"
            }]
        }))
        .unwrap();
        let err = parse_yt_dlp_json(&req_fmt_m3u8)
            .err()
            .expect("requested_formats m3u8 should fail");
        assert!(format!("{err:#}").contains("m3u8_native"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn yt_dlp_403_falls_back_to_innertube_player_and_plays() {
        use std::os::unix::fs::PermissionsExt;

        let (base, recorded) = spawn_mock_innertube().await;

        let tmp = tempfile::tempdir().unwrap();
        let fake_yt_dlp = tmp.path().join("fake-yt-dlp-403.sh");
        let payload = json!({
            "url": format!("{base}/audio/forbidden"),
            "ext": "m4a",
            "protocol": "https",
            "http_headers": { "User-Agent": "fake-yt-dlp-ua" }
        });
        let script_body = format!("#!/bin/sh\nprintf '%s\\n' '{}'\n", payload);
        std::fs::write(&fake_yt_dlp, script_body).unwrap();
        std::fs::set_permissions(&fake_yt_dlp, std::fs::Permissions::from_mode(0o755)).unwrap();

        // Connect authenticated via cookie header so we can also verify Cookie forwarding.
        let client = YtMusicClient::connect_with_base(
            &base,
            None,
            Some("SAPISID=test_sap_403; HSID=test_hsid_403"),
            Some(fake_yt_dlp.to_str().unwrap()),
        )
        .await
        .expect("connect");

        let make_song = |id: &str| -> Song {
            serde_json::from_value(json!({
                "id": id,
                "title": "Test Track",
                "artist": "Test Artist",
                "duration": 180
            }))
            .unwrap()
        };

        // 1. yt-dlp URL returns 403 -> falls back to ANDROID_MUSIC InnerTube player and plays!
        let source = client.open_song(&make_song("vid_omt")).await.unwrap();
        let AudioSource::Http { response, .. } = source else {
            panic!("expected AudioSource::Http");
        };
        let bytes = response.bytes().await.unwrap();
        assert_eq!(bytes.as_ref(), b"MOCK-M4A-AUDIO-STREAM-BYTES");

        // Verify the initial yt-dlp stream GET hit /audio/forbidden with our Cookie header forwarded.
        {
            let reqs = recorded.lock().unwrap();
            let forbidden_req = reqs
                .iter()
                .find(|r| r.path == "/audio/forbidden")
                .expect("expected GET /audio/forbidden");
            assert!(
                forbidden_req
                    .headers
                    .get("cookie")
                    .is_some_and(|c| c.contains("SAPISID=test_sap_403")),
                "expected Cookie header forwarded to yt-dlp stream URL"
            );
            assert!(reqs.iter().any(|r| r.path == "/audio/m4a_256"));
        }

        // 2. ANDROID_MUSIC returns no URL -> second fallback to IOS client succeeds!
        let ios_source = client.open_song(&make_song("vid_ios_only")).await.unwrap();
        let AudioSource::Http { response, .. } = ios_source else {
            panic!("expected AudioSource::Http");
        };
        let ios_bytes = response.bytes().await.unwrap();
        assert_eq!(ios_bytes.as_ref(), b"MOCK-IOS-M4A-STREAM-BYTES");

        // 3. yt-dlp URL returns 403 AND all InnerTube fallbacks fail -> crystal-clear 403 message.
        let err = client
            .open_song(&make_song("vid_all_fail"))
            .await
            .err()
            .expect("expected error when both yt-dlp 403 and fallbacks fail");
        let msg = format!("{err:#}");
        assert!(
            msg.contains("403 Forbidden") && msg.contains("~/.local/bin/yt-dlp"),
            "expected actionable 403 error message, got: {msg}"
        );
    }

    #[test]
    fn available_at_parsing_and_wait_behavior() {
        // 1. Top-level integer available_at.
        let top_int = serde_json::to_vec(&json!({
            "url": "https://rr1.googlevideo.com/videoplayback?itag=140",
            "ext": "m4a",
            "protocol": "https",
            "available_at": 1_765_548_166u64
        }))
        .unwrap();
        let resolved = parse_yt_dlp_json(&top_int).unwrap();
        assert_eq!(resolved.available_at, Some(1_765_548_166));

        // 2. Top-level float available_at rounds up via ceil().
        let top_float = serde_json::to_vec(&json!({
            "url": "https://rr1.googlevideo.com/videoplayback?itag=140",
            "ext": "m4a",
            "protocol": "https",
            "available_at": 1_765_548_166.2
        }))
        .unwrap();
        let resolved = parse_yt_dlp_json(&top_float).unwrap();
        assert_eq!(resolved.available_at, Some(1_765_548_167));

        // 3. Fallback to requested_formats[0]["available_at"] when top-level is absent.
        let req_fmt = serde_json::to_vec(&json!({
            "requested_formats": [{
                "url": "https://rr1.googlevideo.com/videoplayback?itag=140",
                "ext": "m4a",
                "protocol": "https",
                "available_at": 1_765_548_200u64
            }]
        }))
        .unwrap();
        let resolved = parse_yt_dlp_json(&req_fmt).unwrap();
        assert_eq!(resolved.available_at, Some(1_765_548_200));

        // 4. Top-level url with available_at only in requested_formats[0].
        let top_url_req_av = serde_json::to_vec(&json!({
            "url": "https://rr1.googlevideo.com/videoplayback?itag=140",
            "ext": "m4a",
            "protocol": "https",
            "requested_formats": [{
                "available_at": 1_765_548_300.5
            }]
        }))
        .unwrap();
        let resolved = parse_yt_dlp_json(&top_url_req_av).unwrap();
        assert_eq!(resolved.available_at, Some(1_765_548_301));

        // 5. Absent / null available_at yields None.
        let absent = serde_json::to_vec(&json!({
            "url": "https://rr1.googlevideo.com/videoplayback?itag=140",
            "ext": "m4a",
            "protocol": "https"
        }))
        .unwrap();
        assert_eq!(parse_yt_dlp_json(&absent).unwrap().available_at, None);

        // 6. available_at_wait: None / past / exact boundary -> None.
        assert_eq!(available_at_wait(None, 1000.0), None);
        assert_eq!(available_at_wait(Some(995), 1000.0), None);
        assert_eq!(available_at_wait(Some(1000), 1000.0), None);

        // 7. available_at_wait: future -> delta + 250ms buffer.
        assert_eq!(
            available_at_wait(Some(1002), 1000.0),
            Some(Duration::from_secs_f64(2.25))
        );

        // 8. available_at_wait: far future -> capped at 10s.
        assert_eq!(
            available_at_wait(Some(1050), 1000.0),
            Some(Duration::from_secs(10))
        );

        // 9. Unknown flag detector matches both --js-runtimes and --remote-components.
        assert!(looks_like_unknown_js_runtimes_flag(
            "yt-dlp: error: no such option: --js-runtimes"
        ));
        assert!(looks_like_unknown_js_runtimes_flag(
            "yt-dlp: error: no such option: --remote-components"
        ));
        assert!(!looks_like_unknown_js_runtimes_flag(
            "ERROR: Video unavailable"
        ));
    }

    #[test]
    fn googlevideo_range_header_and_yt_dlp_size_parsing() {
        let gv_url = "https://rr1---sn-abc.googlevideo.com/videoplayback?itag=140";

        // 1. googlevideo.com with known filesize uses exact byte range 0..filesize-1.
        assert_eq!(
            googlevideo_range_header(gv_url, Some(2_641_234), None),
            Some("bytes=0-2641233".to_owned())
        );

        // 2. Long tracks (> chunk_size) still request the full filesize so they aren't truncated.
        assert_eq!(
            googlevideo_range_header(gv_url, Some(25_000_000), Some(10_485_760)),
            Some("bytes=0-24999999".to_owned())
        );

        // 3. Unknown filesize falls back to chunk_size or 10_485_760 default.
        assert_eq!(
            googlevideo_range_header(gv_url, None, None),
            Some("bytes=0-10485759".to_owned())
        );
        assert_eq!(
            googlevideo_range_header(gv_url, None, Some(4_194_304)),
            Some("bytes=0-4194303".to_owned())
        );
        assert_eq!(
            googlevideo_range_header(gv_url, Some(0), None),
            Some("bytes=0-10485759".to_owned())
        );

        // 4. Non-googlevideo URLs return None.
        assert_eq!(
            googlevideo_range_header("http://127.0.0.1:8080/audio/m4a", Some(12345), None),
            None
        );
        assert_eq!(
            googlevideo_range_header("https://example.com/track.m4a", None, Some(10_485_760)),
            None
        );

        // 5. parse_yt_dlp_json extracts filesize, filesize_approx fallback, and http_chunk_size.
        let with_filesize = serde_json::to_vec(&json!({
            "url": gv_url,
            "ext": "m4a",
            "protocol": "https",
            "filesize": 2_641_234u64,
            "filesize_approx": 2_700_000u64,
            "downloader_options": { "http_chunk_size": 10_485_760u64 }
        }))
        .unwrap();
        let resolved = parse_yt_dlp_json(&with_filesize).unwrap();
        assert_eq!(resolved.filesize, Some(2_641_234));
        assert_eq!(resolved.http_chunk_size, Some(10_485_760));

        let with_approx = serde_json::to_vec(&json!({
            "requested_formats": [{
                "url": gv_url,
                "ext": "m4a",
                "protocol": "https",
                "filesize_approx": 3_145_728u64,
                "downloader_options": { "http_chunk_size": 8_388_608u64 }
            }]
        }))
        .unwrap();
        let resolved = parse_yt_dlp_json(&with_approx).unwrap();
        assert_eq!(resolved.filesize, Some(3_145_728));
        assert_eq!(resolved.http_chunk_size, Some(8_388_608));
    }

    #[test]
    fn stream_ttl_and_warm_prefetch_capability() {
        assert!(capabilities(true).warm_prefetch);
        assert!(capabilities(false).warm_prefetch);

        // No expire param -> capped at 4h.
        assert_eq!(
            compute_stream_ttl("https://rr1.googlevideo.com/videoplayback?itag=140", 1_000),
            URL_CACHE_MAX_TTL
        );
        // expire 6h ahead -> capped at 4h.
        assert_eq!(
            compute_stream_ttl(
                "https://rr1.googlevideo.com/videoplayback?itag=140&expire=22600",
                1_000
            ),
            URL_CACHE_MAX_TTL
        );
        // expire 30m ahead -> 25m (5m safety margin).
        assert_eq!(
            compute_stream_ttl(
                "https://rr1.googlevideo.com/videoplayback?expire=2800&itag=140",
                1_000
            ),
            Duration::from_secs(25 * 60)
        );
        // expire within 5m safety margin -> 0s (not cached).
        assert_eq!(
            compute_stream_ttl(
                "https://rr1.googlevideo.com/videoplayback?expire=1200",
                1_000
            ),
            Duration::ZERO
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn single_flight_deduplicates_yt_dlp_and_warm_song_caches_open_song() {
        use std::os::unix::fs::PermissionsExt;

        let (base, _recorded) = spawn_mock_innertube().await;

        let tmp = tempfile::tempdir().unwrap();
        let count_file = tmp.path().join("yt-dlp-count.log");
        let fake_yt_dlp = tmp.path().join("fake-yt-dlp-sf.sh");
        let payload = json!({
            "url": format!("{base}/audio/m4a_256"),
            "ext": "m4a",
            "protocol": "https",
            "http_headers": { "User-Agent": "fake-sf-ua" }
        });
        let script_body = format!(
            "#!/bin/sh\nprintf '1\\n' >> '{}'\nsleep 0.15\nprintf '%s\\n' '{}'\n",
            count_file.display(),
            payload
        );
        std::fs::write(&fake_yt_dlp, script_body).unwrap();
        std::fs::set_permissions(&fake_yt_dlp, std::fs::Permissions::from_mode(0o755)).unwrap();

        let client = YtMusicClient::connect_with_base(
            &base,
            None,
            None,
            Some(fake_yt_dlp.to_str().unwrap()),
        )
        .await
        .expect("connect");

        let count_invocations = || -> usize {
            std::fs::read_to_string(&count_file)
                .map(|s| s.lines().count())
                .unwrap_or(0)
        };

        // 1. Single-flight: 2 concurrent resolve_cached_stream calls invoke yt-dlp EXACTLY ONCE.
        let (r1, r2) = tokio::join!(
            client.resolve_cached_stream("vid_sf"),
            client.resolve_cached_stream("vid_sf"),
        );
        let s1 = r1.expect("first concurrent resolve");
        let s2 = r2.expect("second concurrent resolve");
        assert_eq!(s1.url, format!("{base}/audio/m4a_256"));
        assert_eq!(s2.url, s1.url);
        assert_eq!(count_invocations(), 1, "single-flight must run yt-dlp once");

        // 2. Subsequent call hits LRU cache (0 extra yt-dlp invocations).
        let s3 = client.resolve_cached_stream("vid_sf").await.unwrap();
        assert_eq!(s3.url, s1.url);
        assert_eq!(count_invocations(), 1, "cache hit must not invoke yt-dlp");

        // 3. warm_song populates cache so subsequent open_song invokes yt-dlp 0 extra times.
        let warm_target: Song = serde_json::from_value(json!({
            "id": "vid_warm",
            "title": "Warm Track",
            "artist": "Artist",
            "duration": 180
        }))
        .unwrap();
        client.warm_song(&warm_target).await.unwrap();
        assert_eq!(count_invocations(), 2);

        let AudioSource::Http { response, .. } = client.open_song(&warm_target).await.unwrap()
        else {
            panic!("expected AudioSource::Http");
        };
        let bytes = response.bytes().await.unwrap();
        assert_eq!(bytes.as_ref(), b"MOCK-M4A-AUDIO-STREAM-BYTES");
        assert_eq!(
            count_invocations(),
            2,
            "open_song after warm_song must reuse cached URL without invoking yt-dlp"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn stale_cached_403_evicts_and_refreshes_once_before_fallback() {
        use std::os::unix::fs::PermissionsExt;

        let (base, _recorded) = spawn_mock_innertube().await;
        let tmp = tempfile::tempdir().unwrap();
        let count_file = tmp.path().join("yt-dlp-stale-count.log");
        let fake_yt_dlp = tmp.path().join("fake-yt-dlp-stale.sh");

        let stale_payload = json!({
            "url": format!("{base}/audio/forbidden"),
            "ext": "m4a",
            "protocol": "https"
        });
        let fresh_payload = json!({
            "url": format!("{base}/audio/m4a_256"),
            "ext": "m4a",
            "protocol": "https"
        });
        // First call returns /audio/forbidden; second call returns /audio/m4a_256.
        let script_body = format!(
            "#!/bin/sh\n\
             printf '1\\n' >> '{cnt}'\n\
             n=$(wc -l < '{cnt}' | tr -d ' ')\n\
             if [ \"$n\" = \"1\" ]; then\n\
               printf '%s\\n' '{stale}'\n\
             else\n\
               printf '%s\\n' '{fresh}'\n\
             fi\n",
            cnt = count_file.display(),
            stale = stale_payload,
            fresh = fresh_payload,
        );
        std::fs::write(&fake_yt_dlp, script_body).unwrap();
        std::fs::set_permissions(&fake_yt_dlp, std::fs::Permissions::from_mode(0o755)).unwrap();

        let client = YtMusicClient::connect_with_base(
            &base,
            None,
            None,
            Some(fake_yt_dlp.to_str().unwrap()),
        )
        .await
        .expect("connect");

        let track: Song = serde_json::from_value(json!({
            "id": "vid_stale_cache",
            "title": "Stale Track",
            "artist": "Artist",
            "duration": 180
        }))
        .unwrap();

        // Warm caches the stale 403 URL (invocation #1).
        client.warm_song(&track).await.unwrap();
        assert_eq!(std::fs::read_to_string(&count_file).unwrap().lines().count(), 1);

        // open_song hits 403 on cached URL -> evicts, refreshes (invocation #2), and plays fresh URL!
        let AudioSource::Http { response, .. } = client.open_song(&track).await.unwrap() else {
            panic!("expected AudioSource::Http");
        };
        assert_eq!(
            response.bytes().await.unwrap().as_ref(),
            b"MOCK-M4A-AUDIO-STREAM-BYTES"
        );
        assert_eq!(std::fs::read_to_string(&count_file).unwrap().lines().count(), 2);
    }
}
