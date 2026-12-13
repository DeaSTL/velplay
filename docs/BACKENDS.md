# Implementing a Music Backend for `velplay`

`velplay` is designed around a single pluggable backend trait — `velplay_core::backend::MusicBackend` — so new music services and local libraries can be added without modifying the desktop UI (`velplayui`), the CLI (`velplay`), MPRIS integration, or the audio playback pipeline.

## Architecture Overview

```text
┌──────────────┐   Unix socket (JSON-lines)   ┌──────────────────────────────────────────┐
│  velplayui  │ ◄──────────────────────────► │                 velplayd                 │
│  velplay │    Status + capabilities     │  Engine + Catalog + Covers + MPRIS       │
└──────────────┘    ui-providers / ui-*       │                     │                    │
                                              │                     ▼                    │
                                              │           Arc<dyn MusicBackend>          │
                                              │                     │                    │
                                              │                     ▼                    │
                                              │          AudioSource (Http|File|Pcm)     │
                                              │                     │                    │
                                              │                     ▼                    │
                                              │  BufferedSource (rtrb) + AudioMeter      │
                                              └──────────────────────────────────────────┘
```

- **`velplayui` / `velplay`** stay 100% provider-agnostic. On connect, `velplayui` queries `{"cmd": "ui-providers"}` and reads `provider` + `capabilities` from every `Response::Status` push.
- **`velplayd`** holds an `Arc<dyn MusicBackend>` in daemon session state and passes it to `Effect::run_backend`, `PendingCommand::resolve_backend`, and `covers::fetch_from` (keeping `Engine` purely sans-IO), serving library views, cover art, queue operations, scrobbling, and audio streams over the Unix socket (`$XDG_RUNTIME_DIR/velplay.sock`).
- **Audio Engine** consumes the `AudioSource` returned by your backend and routes it through `BufferedSource` (`rtrb` SPSC ring buffer) and `AudioMeter`.

---

## Built-In Tier 1 Backends

All six Tier 1 backends are compiled in by default and can be switched live via the sidebar `src:` badge, the login modal provider tabs, or the Command Palette (`:backend` / `:backend <id>`).

| Backend | ID | Feature Flag | `AuthKind` | `AudioSource` | Capabilities |
| --- | --- | --- | --- | --- | --- |
| **Subsonic / Navidrome** | `subsonic` | `backend-subsonic` | `Credentials` | `Http` (tracks & live radio) | Home, Artists, Albums, Playlists, Starred, Radio, Search, Endless Mix, Scrobble |
| **Local Library** | `local` | `backend-local` | `LocalPath` | `File` (Symphonia direct decode) | Home, Artists, Albums, Playlists (`.m3u`/`.m3u8`), Starred (local JSON), Search, Endless Mix |
| **Jellyfin / Emby** | `jellyfin` | `backend-jellyfin` | `Credentials` | `Http` | Home, Artists, Albums, Playlists, Starred, Search, Endless Mix, Scrobble |
| **Plex Media Server** | `plex` | `backend-plex` | `Token` (`X-Plex-Token`) | `Http` | Home, Artists, Albums, Playlists, Starred, Search, Endless Mix, Scrobble |
| **Radio Browser** | `radio` | `backend-radio` | `None` (zero-auth) | `Http` (`live: true` + ICY metadata) | Radio (40,000+ directory + custom stations), Starred, Search |
| **YouTube Music** | `ytmusic` | `backend-ytmusic` | `Token` (1-click browser import, manual cookies, or Guest) | `Http` (via `yt-dlp`) | Home, Artists, Albums, Playlists, Starred, Search, Endless Mix *(requires `yt-dlp` in `PATH` for playback)* |

### Example `~/.config/velplay/config.toml` Configurations

Select the active startup backend with top-level `provider = "<id>"` and place provider-specific settings under `[providers.<id>]` (secrets entered in the login modal are stored in the desktop keyring automatically):

```toml
# 1. Subsonic / Navidrome (default when `provider` is omitted)
provider = "subsonic"
server = "https://music.example.com"
username = "alice"
password_command = "pass show navidrome"

# 2. Local Library (FLAC/MP3/M4A/OGG/WAV/ALAC/AIFF + .m3u/.m3u8)
# provider = "local"
[providers.local]
path = "~/Music"
# Or index multiple directories at once:
# paths = ["~/Music", "/mnt/nas/flac"]

# 3. Jellyfin / Emby
# provider = "jellyfin"
[providers.jellyfin]
server = "https://jellyfin.example.com"
username = "alice"

# 4. Plex Media Server (`section_id` is optional; auto-detects music library)
# provider = "plex"
[providers.plex]
server = "http://127.0.0.1:32400"
token = "your-x-plex-token"
# section_id = "1"

# 5. Radio Browser (zero-auth; `[providers.radio]` is completely optional)
# provider = "radio"
[providers.radio]
# api_url = "https://de1.api.radio-browser.info"
[[providers.radio.stations]]
name = "SomaFM Groove Salad"
url = "https://ice1.somafm.com/groovesalad-128-mp3"

# 6. YouTube Music (Guest mode works with no cookies; requires `yt-dlp` in PATH for playback)
# provider = "ytmusic"
[providers.ytmusic]
# Leave both cookie options unset for Guest mode (public Home, Search, Artists, Albums, Endless Mix, playback),
# use 1-click browser cookie import in `velplayui` (`YT Music` tab or `:import <browser>`),
# or supply a Netscape cookies.txt exported from music.youtube.com for personal playlists & liked songs:
# cookies_path = "~/cookies.txt"
# yt_dlp = "yt-dlp"
```

### YouTube Music 1-Click Browser Cookie Import

Instead of manually exporting a `cookies.txt` file or copying a `Cookie` header from DevTools, `velplayd` auto-detects installed desktop browsers and advertises them in `ui-providers` so you can sign in to your personal YouTube Music library in one click:

- **Auto-detected browser pills (`velplayui`)**: Open the **YT Music** tab in the login modal to see an **IMPORT FROM BROWSER (1-CLICK)** row of detected browsers. Click any browser pill to import cookies and connect immediately, or use the manual `Cookies File` / `Cookie Header` fields (or leave blank for Guest mode) below the `OR MANUAL / GUEST` divider.
- **Command Palette (`Ctrl+K` or `:`)**: Run `:import <browser>` (for example, `:import chrome` or `:import brave`) to trigger 1-click YouTube Music cookie import directly from anywhere in `velplayui`.
- **Scoped & private storage**: Extracted cookies are filtered strictly to YouTube/Google domains and written as a `0o600` (owner read/write only) Netscape cookie file under `$XDG_STATE_HOME/velplay/` (falling back to `~/.local/state/velplay/`).
- **Automatic cleanup**: Forgetting a saved YouTube Music profile (`×` in **SAVED ACCOUNTS** or `ui-forget-profile`) automatically deletes its imported cookie file from `$XDG_STATE_HOME/velplay/`.

### Saved Accounts & Multi-Profile Switching

`velplayd` persists every backend account or local library configuration you sign into as an independent saved profile, allowing instant switching across multiple servers, users, and backend types without re-entering credentials:

- **Non-secret profile state**: Stored in `$XDG_STATE_HOME/velplay/login.toml` (falling back to `~/.local/state/velplay/login.toml`), including the active profile ID, provider type, server URL / local directory list, and display label.
- **Keyring-isolated secrets**: Passwords and access tokens are never written to `login.toml`; each profile stores its secret in the desktop Secret Service keyring scoped to its profile/provider account key so multiple accounts on the same backend (for example, two Subsonic or Jellyfin servers) remain cleanly isolated.
- **1-click switching in `velplayui`**: Open the Backend Switcher modal (sidebar `src:` badge or `:login`) to see **SAVED ACCOUNTS** at the top of the modal. Click any saved account row to switch immediately (`ui-switch-profile`), click `×` to remove a saved profile (`ui-forget-profile`), or use the **ADD OR SWITCH BACKEND** tabs below to add another account (selecting **Local** automatically pre-populates your saved local folders so adding another directory takes one click).
- **Command Palette (`Ctrl+K` or `:`)**: Type `:switch <label>` to jump directly to any saved account without opening the login modal.

### Single-Backend Minimal Builds

Each backend is gated behind a Cargo feature flag so you can compile a minimal `velplayd` binary containing only the backend(s) you use:

```bash
cargo build --release -p velplay-daemon --no-default-features --features backend-local
```

---

## 1. Implementing `MusicBackend`

Define your backend in `crates/core/src/<name>.rs` (or a workspace crate re-exported behind a feature flag) and implement `velplay_core::backend::MusicBackend`:

### Required Methods

| Method | Purpose |
| --- | --- |
| `id(&self) -> &'static str` | Stable lowercase provider ID (e.g. `"subsonic"`, `"jellyfin"`, `"local"`, `"spotify"`). |
| `display_name(&self) -> &'static str` | Human-readable label shown in UI copy and error messages. |
| `cache_key(&self) -> String` | Stable filesystem-safe namespace separating cover caches per backend + account/server. |
| `capabilities(&self) -> BackendCapabilities` | Advertises which UI views and actions this backend supports. |
| `open_song(&self, song: &Song) -> BoxFuture<Result<AudioSource>>` | Opens an audio stream, file, or PCM source for playback. |

### Optional Defaulted Methods

All catalog, metadata, and side-effect methods have safe defaults (returning empty collections or an unsupported error), so you only implement what your backend supports:

- **Browsing**: `artists`, `artist`, `artist_info`, `top_songs`, `album`, `album_list`
- **Playlists**: `playlists`, `playlist_songs`
- **Favorites / Starring**: `starred`, `set_starred`
- **Search**: `search_page` (`search` delegates to `search_page` automatically)
- **Internet Radio**: `stations`, `open_station`
- **Endless Mix**: `similar_songs`
- **Cover Art**: `cover_art(id, size)`
- **Scrobbling**: `scrobble(song_id, submission)`

### `BackendCapabilities`, `ProviderDescriptor`, and `AuthKind`

Set each flag in `BackendCapabilities` to match the methods you implement:

```rust
pub struct BackendCapabilities {
    pub browse_home: bool,    // Listen Now shelves (`album_list`)
    pub browse_artists: bool, // Artists view (`artists`, `artist`)
    pub browse_albums: bool,  // Albums view (`album_list`, `album`)
    pub playlists: bool,      // Playlists view & sidebar list
    pub starred: bool,        // Starred view & star/like buttons
    pub radio: bool,          // Internet Radio view (`stations`, `open_station`)
    pub search: bool,         // Sidebar search box & Search page
    pub similar_mix: bool,    // Endless Mix toggle in Queue, Playbar & Command Palette
    pub scrobble: bool,       // Now-playing / submission scrobbling
}
```

`velplayui` automatically hides disabled sidebar items, star buttons, search controls, and Endless Mix triggers — and falls back to the first supported page (`Home` → `Albums` → `Artists` → `Radio` → `Playlists` → `Starred` → `Search`) if the active view becomes unsupported.

Register compiled-in providers in `velplay_core::backend::builtin_providers()` using `ProviderDescriptor`:

```rust
ProviderDescriptor {
    id: "mybackend".to_owned(),
    name: "My Backend".to_owned(),
    auth: AuthKind::Credentials, // Credentials | OAuthPkce | DeviceCode | LocalPath | Token | None
    capabilities: MyBackend::caps(),
}
```

---

## 2. Choosing an `AudioSource`

`open_song` (and `open_station`) returns one of three `AudioSource` variants:

| Variant | Best For | Details |
| --- | --- | --- |
| `AudioSource::Http { response, suffix, mime, live }` | Subsonic, Jellyfin, Plex, Tidal, Qobuz, YouTube Music, Internet Radio | Streams a `reqwest::Response` progressively with codec hints (`suffix`/`mime`). Set `live: true` for infinite streams (enables ICY metadata parsing for live track titles). |
| `AudioSource::File { path, suffix, mime }` | Local filesystem libraries | Decodes directly from disk via Symphonia with instant seeking and zero HTTP overhead. |
| `AudioSource::Pcm { source, control }` | `librespot` (Spotify), external pipes, custom decoders | Accepts `Box<dyn PcmSource>` (interleaved `f32` samples) + optional `Arc<dyn StreamControl>` (`cancel()` / `live_title()`), without coupling your backend crate to `velplay-core`'s `rodio` version. |

All three variants flow through the exact same `BufferedSource` (`rtrb` lock-free ring buffer) and `AudioMeter` pipeline, so every backend automatically receives:

- **Gapless track transitions** (next track pre-buffered in the background)
- **Jitter-free lock-free ring buffering** (`rtrb`)
- **Real-time stereo VU + 8-band ASCII spectrum metering** (`AudioMeter`)

---

## 3. Cover Art Caching & Credentials

### Cover Art (`crates/core/src/covers.rs`)

Return raw image bytes (JPEG, PNG, WebP, or GIF) from `MusicBackend::cover_art(id, size)`. `velplay-core` handles everything else:

- Files are stored under `$XDG_CACHE_HOME/velplay/covers/<cache_key>/<stem>.<ext>`, namespaced by your backend's `cache_key()`.
- Short cover IDs (`<= 64` bytes) are sanitized directly; long IDs such as full CDN URLs (`> 64` bytes) are automatically hashed to `h-<md5>` to prevent `ENAMETOOLONG`.
- Concurrent requests for the same cover are deduplicated in memory, written atomically via `.part` temp files, and pruned to a 150 MiB soft LRU cap.

### Config & Keyring (`crates/core/src/config.rs`, `crates/core/src/credentials.rs`)

Users select a backend and provide non-secret settings in `~/.config/velplay/config.toml`:

```toml
provider = "jellyfin"

[providers.jellyfin]
server = "https://media.example.com"
username = "alice"
```

Read your backend's table with `config.provider_config("jellyfin")`. For in-tree `velplay-core` backends storing secrets (passwords, API keys, OAuth refresh tokens), use `pub(crate) CredentialStore`'s provider-scoped methods (`secret`, `remember_secret`, `forget_secret`), which store entries in the desktop Secret Service keyring under `"<provider>:<account>"` (keeping legacy `"subsonic"` keys backwards-compatible).

---

## 4. Cargo Feature-Flag Convention

Gate every optional backend behind a Cargo feature named `backend-<name>` in `crates/core/Cargo.toml` and forward it in `crates/daemon/Cargo.toml`:

```toml
# crates/core/Cargo.toml
[features]
default = ["backend-subsonic", "backend-local", "backend-jellyfin", "backend-plex", "backend-radio", "backend-ytmusic"]
backend-subsonic = []
backend-local = ["dep:symphonia"]
backend-jellyfin = []
backend-plex = []
backend-radio = []
backend-ytmusic = []
```

Keeping heavy backend dependencies optional ensures `velplayd` builds fast and carries zero compile-time or runtime overhead for disabled backends.

---

## 5. Minimal Skeleton Example

Below is a ~40-line custom `MusicBackend` playing local audio files with browse-albums + playback only:

```rust
use anyhow::Result;
use std::path::PathBuf;
use velplay_core::backend::{AudioSource, BackendCapabilities, BoxFuture, MusicBackend};
use velplay_core::model::{Album, AlbumList, Song};

pub struct FolderBackend {
    root: PathBuf,
}

impl MusicBackend for FolderBackend {
    fn id(&self) -> &'static str { "folder" }
    fn display_name(&self) -> &'static str { "Local Folder" }
    fn cache_key(&self) -> String { "folder-default".to_owned() }

    fn capabilities(&self) -> BackendCapabilities {
        BackendCapabilities {
            browse_albums: true,
            ..BackendCapabilities::none()
        }
    }

    fn open_song<'a>(&'a self, song: &'a Song) -> BoxFuture<'a, Result<AudioSource>> {
        let path = self.root.join(&song.id);
        let suffix = song.suffix.clone();
        Box::pin(async move {
            Ok(AudioSource::File { path, suffix, mime: None })
        })
    }

    fn album_list<'a>(
        &'a self,
        _list: AlbumList,
        _size: usize,
        _offset: usize,
    ) -> BoxFuture<'a, Result<Vec<Album>>> {
        Box::pin(async move {
            // Scan `self.root` and return `Vec<Album>`.
            Ok(Vec::new())
        })
    }

    fn album<'a>(&'a self, album_id: &'a str) -> BoxFuture<'a, Result<(Album, Vec<Song>)>> {
        let id = album_id.to_owned();
        Box::pin(async move {
            let album = Album {
                id: id.clone(),
                name: id,
                artist: String::new(),
                artist_id: None,
                year: None,
                song_count: 0,
                duration: 0,
                starred: false,
                cover_art: None,
            };
            Ok((album, Vec::new()))
        })
    }
}
```
