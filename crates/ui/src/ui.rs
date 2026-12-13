//! Complete live velplay desktop UI rendered into a single `DrawList` SSBO
//! (1 Vulkan draw call per frame).
//!
//! Layout structure (non-overlapping, HiDPI-scaled):
//! - Left Sidebar (`224px`): brand + live/offline badge, Search input, library
//!   nav tabs (capability-driven), quick playlists, Queue toggle, Theme switcher.
//! - Main Content Viewport: scrollable pages (`Home`, `Artists`, `Artist` detail,
//!   `Albums` with sort pills + pagination, `Album` detail, `Starred`, `Radio`,
//!   `Playlists`, `Playlist` detail, `Search`).
//! - Optional Collapsible Right Queue Drawer (`q`): scrollable Up Next list + Clear.
//! - Docked Bottom Playbar (`84px`): cover art, track info + star, transport
//!   controls (Shuffle/Prev/Play-Pause/Next/Repeat), interactive micro-waveform
//!   scrub bar, interactive volume bar + mute, Queue toggle.

use crate::client::{
    Album, Artist, AuthKind, BackendCapabilities, BrowserOption, Found, Home, ItemSource,
    OmniProfileInfo, PlayState, Playlist, ProfileSummary, ProviderDescriptor, Repeat, Response,
    Song, Station, Status,
};
use crate::covers::CoverAtlas;
use crate::icons::Icon;
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use vellum::cmdbar::{
    CommandBar, CommandBarEvent, CommandBarLayout, Suggestion, fuzzy_match,
};
use vellum::opacity::{
    OpacityAction, OpacityConfig, complete_opacity_args, parse_opacity_args, zone_tint,
};
use vellum::prim::{DrawList, rgba};
use vellum::style::BAR_H;
use vellum::text::{FontFace, TextEngine};
use vellum::theme::{Palette, ThemeKind, complete_theme_args, to_u32, with_alpha};
use vellum::wayland::{
    BTN_LEFT, CursorShape, KEY_1, KEY_6, KEY_BACKSPACE, KEY_DOWN, KEY_ENTER, KEY_EQUAL, KEY_ESC,
    KEY_F, KEY_J, KEY_K, KEY_KPENTER, KEY_KPMINUS, KEY_KPPLUS, KEY_LEFT, KEY_LEFTBRACE, KEY_M,
    KEY_MINUS, KEY_PAGEDOWN, KEY_PAGEUP, KEY_Q, KEY_R, KEY_RIGHT, KEY_RIGHTBRACE, KEY_S,
    KEY_SLASH, KEY_SPACE, KEY_T, KEY_TAB, KEY_U, KEY_UP, KEY_V, KEY_W, KEY_Z, Modifiers,
    WaylandEvent,
};

pub const VELPLAY_OPACITY_ZONES: &[&str] = &[
    "library",
    "sidebar",
    "queue",
    "header",
    "bar",
    "overlays",
    "scrim",
    "unfocused",
];

const SIDEBAR_W: f32 = 224.0;
const PLAYBAR_H: f32 = 84.0;
const ALBUMS_PAGE_SIZE: usize = 48;
const HOME_EXPLORE_PAGE_SIZE: usize = 48;
const SEARCH_ARTIST_PAGE: usize = 30;
const SEARCH_ALBUM_PAGE: usize = 48;
const SEARCH_SONG_PAGE: usize = 100;
const INFINITE_SCROLL_THRESHOLD: f32 = 480.0;
const MAX_COVER_REQS_PER_FRAME: usize = 12;
const DRAG_SEND_INTERVAL: Duration = Duration::from_millis(80);
const HOVER_WARM_DELAY: Duration = Duration::from_millis(350);
const HOVER_WARMED_CAP: usize = 64;
const SHIMMER_PRIM_BUDGET: usize = 6800;
const COVER_DISSOLVE_SECS: f32 = 0.32;
const MAX_COVER_REVEAL_CACHE: usize = 512;
const FRONTIER_GLYPHS: [char; 8] = ['#', '%', '/', '+', '=', ':', '>', '▓'];
const TRAIL_GLYPHS: [char; 3] = ['░', '·', '-'];
const BLOCK_EIGHTHS: [char; 8] = ['▁', '▂', '▃', '▄', '▅', '▆', '▇', '█'];
const ASCII_LEVELS: [char; 8] = ['.', ':', '-', '=', '+', '*', '#', '%'];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum AsciiMeterMode {
    #[default]
    ShadeBlock,
    PureAscii,
}

impl AsciiMeterMode {
    pub const fn toggle(self) -> Self {
        match self {
            Self::ShadeBlock => Self::PureAscii,
            Self::PureAscii => Self::ShadeBlock,
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::ShadeBlock => "Shade + Block",
            Self::PureAscii => "Pure 7-bit",
        }
    }
}

#[derive(Debug, Clone)]
pub struct AudioMeterState {
    pub raw_left: f32,
    pub raw_right: f32,
    pub raw_bands: [f32; 8],
    pub disp_left: f32,
    pub disp_right: f32,
    pub disp_bands: [f32; 8],
    pub peak_left: f32,
    pub peak_right: f32,
    peak_hold_l: Instant,
    peak_hold_r: Instant,
    pub mode: AsciiMeterMode,
}

impl AudioMeterState {
    fn new(now: Instant) -> Self {
        Self {
            raw_left: 0.0,
            raw_right: 0.0,
            raw_bands: [0.0; 8],
            disp_left: 0.0,
            disp_right: 0.0,
            disp_bands: [0.0; 8],
            peak_left: 0.0,
            peak_right: 0.0,
            peak_hold_l: now,
            peak_hold_r: now,
            mode: AsciiMeterMode::default(),
        }
    }

    pub fn apply_sample(&mut self, left: u8, right: u8, bands: [u8; 8], now: Instant) {
        self.raw_left = (left as f32 / 255.0).clamp(0.0, 1.0);
        self.raw_right = (right as f32 / 255.0).clamp(0.0, 1.0);
        for (dst, &src) in self.raw_bands.iter_mut().zip(bands.iter()) {
            *dst = (src as f32 / 255.0).clamp(0.0, 1.0);
        }
        self.step_ballistics(true, now);
    }

    pub fn step_ballistics(&mut self, playing: bool, now: Instant) {
        if !playing {
            self.raw_left = 0.0;
            self.raw_right = 0.0;
            self.raw_bands = [0.0; 8];
            self.disp_left = 0.0;
            self.disp_right = 0.0;
            self.disp_bands = [0.0; 8];
            self.peak_left = 0.0;
            self.peak_right = 0.0;
            self.peak_hold_l = now;
            self.peak_hold_r = now;
            return;
        }

        let step = |cur: f32, target: f32| -> f32 {
            let next = if target > cur {
                cur + (target - cur) * 0.65
            } else {
                (cur * 0.80).max(target)
            };
            if next < 0.002 { 0.0 } else { next.clamp(0.0, 1.0) }
        };

        self.disp_left = step(self.disp_left, self.raw_left);
        self.disp_right = step(self.disp_right, self.raw_right);
        for i in 0..8 {
            self.disp_bands[i] = step(self.disp_bands[i], self.raw_bands[i]);
        }

        if self.disp_left >= self.peak_left {
            self.peak_left = self.disp_left;
            self.peak_hold_l = now;
        } else if now.saturating_duration_since(self.peak_hold_l) >= Duration::from_millis(800) {
            self.peak_left = (self.peak_left - 0.035).max(self.disp_left);
        }

        if self.disp_right >= self.peak_right {
            self.peak_right = self.disp_right;
            self.peak_hold_r = now;
        } else if now.saturating_duration_since(self.peak_hold_r) >= Duration::from_millis(800) {
            self.peak_right = (self.peak_right - 0.035).max(self.disp_right);
        }
    }
}

#[derive(Debug, Clone)]
enum PaletteAction {
    SetTheme(ThemeKind),
    ToggleMix,
    Shuffle,
    Repeat,
    Mute,
    TogglePlay,
    Next,
    Prev,
    ClearQueue,
    ToggleQueue,
    ToggleAsciiMode,
    SwitchNav(usize),
    OpenLogin,
    SwitchProvider(Option<String>),
    SwitchSavedProfile(String),
    SwitchOmni,
    ImportYtMusicBrowser(String, String),
    OpenArtist(String),
    OpenAlbum(String),
    OpenPlaylist { id: String, name: String },
    PlayStation(String),
    SearchServer(String),
}

#[derive(Debug, Clone)]
struct PaletteEntry {
    tag: &'static str,
    label: String,
    detail: String,
    action: PaletteAction,
}

const NAV_LABELS: [&str; 6] = ["Home", "Artists", "Albums", "Starred", "Radio", "Playlists"];
const NAV_ICONS: [Icon; 6] = [
    Icon::Home,
    Icon::Artist,
    Icon::Album,
    Icon::Starred,
    Icon::Radio,
    Icon::Playlist,
];

/// Standard 10-frame terminal braille spinner masks (matching `crates/app/src/throbber.rs`).
const THROBBER_FRAMES: [u8; 10] = [
    0b0000_1011, // ⠋
    0b0001_1001, // ⠙
    0b0011_1000, // ⠹
    0b1011_0000, // ⠸
    0b1110_0000, // ⠼
    0b1100_0100, // ⠴
    0b0100_0110, // ⠦
    0b0100_0111, // ⠧
    0b0000_0111, // ⠇
    0b0000_1111, // ⠏
];

const THROBBER_DOTS: [(f32, f32, u8); 8] = [
    (8.0, 4.5, 0),
    (8.0, 9.5, 1),
    (8.0, 14.5, 2),
    (16.0, 4.5, 3),
    (16.0, 9.5, 4),
    (16.0, 14.5, 5),
    (8.0, 19.5, 6),
    (16.0, 19.5, 7),
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AlbumSort {
    Newest,
    Recent,
    Frequent,
    Random,
    Alphabetical,
}

impl AlbumSort {
    pub const ALL: [Self; 5] = [
        Self::Newest,
        Self::Recent,
        Self::Frequent,
        Self::Random,
        Self::Alphabetical,
    ];

    pub const fn wire_name(self) -> &'static str {
        match self {
            Self::Newest => "newest",
            Self::Recent => "recent",
            Self::Frequent => "frequent",
            Self::Random => "random",
            Self::Alphabetical => "alphabetical",
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::Newest => "Newest",
            Self::Recent => "Recent",
            Self::Frequent => "Frequent",
            Self::Random => "Random",
            Self::Alphabetical => "A-Z",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Page {
    Home,
    Artists,
    Albums,
    Starred,
    Radio,
    Playlists,
    Search,
    AlbumDetail(String),
    ArtistDetail(String),
    PlaylistDetail { id: String, name: String },
}

impl Page {
    fn nav_index(&self) -> Option<usize> {
        match self {
            Self::Home => Some(0),
            Self::Artists | Self::ArtistDetail(_) => Some(1),
            Self::Albums | Self::AlbumDetail(_) => Some(2),
            Self::Starred => Some(3),
            Self::Radio => Some(4),
            Self::Playlists | Self::PlaylistDetail { .. } => Some(5),
            Self::Search => None,
        }
    }

    fn from_nav_index(idx: usize) -> Self {
        match idx {
            0 => Self::Home,
            1 => Self::Artists,
            2 => Self::Albums,
            3 => Self::Starred,
            4 => Self::Radio,
            _ => Self::Playlists,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum UiAction {
    Play,
    Pause,
    Toggle,
    Next,
    Prev,
    Seek(f64),
    Volume(f32),
    VolumeRelative(i32),
    Mute,
    Repeat,
    Shuffle,
    Jump(usize),
    QueueRemove(usize),
    ClearQueue,
    EnqueueSongs {
        songs: Vec<Song>,
        next: bool,
    },
    EnqueueAlbum {
        id: String,
        next: bool,
    },
    EnqueuePlaylist {
        id: String,
        next: bool,
    },
    ToggleMix,
    WarmSongs(Vec<Song>),
    SaveTheme(ThemeKind),
    SaveOpacity(OpacityConfig),
    Login {
        provider: Option<String>,
        url: String,
        paths: Vec<String>,
        username: String,
        password: String,
        browser: Option<String>,
        remember: bool,
    },
    PasteIntoLogin,
    PasteIntoCmdBar,
    FetchProviders,
    SwitchProfile(String),
    ForgetProfile(String),
    SetOmniProfile {
        id: String,
        enabled: bool,
    },
    FetchQueue,
    FetchHome {
        source: Option<String>,
    },
    FetchArtists,
    FetchAlbums {
        list: &'static str,
        offset: usize,
        count: usize,
        source: Option<String>,
    },
    FetchAlbum(String),
    FetchArtist(String),
    FetchPlaylists,
    FetchPlaylist(String),
    FetchStarred,
    FetchStations,
    FetchSearchPage {
        query: String,
        artist_offset: usize,
        album_offset: usize,
        song_offset: usize,
        artist_count: usize,
        album_count: usize,
        song_count: usize,
        source: Option<String>,
    },
    FetchCover(String),
    PlayAlbum {
        id: String,
        start: usize,
        shuffle: bool,
    },
    PlayPlaylist {
        id: String,
        start: usize,
        shuffle: bool,
    },
    PlayStarred {
        start: usize,
        shuffle: bool,
    },
    PlayStation(String),
    PlaySongList {
        songs: Vec<Song>,
        start: usize,
    },
    Star {
        kind: &'static str,
        id: String,
        on: bool,
    },
    Reconnect,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum InputLayer {
    Base = 0,
    CommandBar = 1,
    CommandPalette = 2,
    LoginModal = 3,
    DirPicker = 4,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SourceFilterSeam {
    Home,
    Albums,
    Artists,
    Starred,
    Playlists,
    Radio,
    Search,
}

#[derive(Debug, Clone)]
enum HitTarget {
    Nav(usize),
    SearchInput,
    ToggleQueue,
    CycleTheme,
    OpenAlbum(String),
    OpenArtist(String),
    OpenPlaylist { id: String, name: String },
    SelectAlbumSort(AlbumSort),
    SelectSourceFilter(SourceFilterSeam, Option<String>),
    GoBack,
    PlayAlbum { id: String, start: usize, shuffle: bool },
    PlayPlaylist { id: String, start: usize, shuffle: bool },
    PlayStarred { start: usize, shuffle: bool },
    PlayStation(String),
    PlayArtistTopSong(usize),
    PlaySearchSong(usize),
    EnqueueSong { song: Box<Song>, next: bool },
    EnqueueAlbum(String),
    EnqueuePlaylist(String),
    StarItem { kind: &'static str, id: String, on: bool },
    QueueJump(usize),
    QueueRemove(usize),
    QueueClear,
    ToggleMix,
    MainScrollbar,
    QueueScrollbar,
    PlayToggle,
    PlayPrev,
    PlayNext,
    PlayShuffle,
    PlayRepeat,
    PlayMute,
    PlayStarCurrent,
    ScrubBar,
    VolumeBar,
    RetryConnect,
    DismissError,
    OpenLogin,
    CloseLogin,
    LoginBackdrop,
    LoginCard,
    LoginField(u8),
    SelectProvider(usize),
    SwitchOmni,
    SwitchProfile(usize),
    ToggleOmniProfile(usize),
    ForgetProfile(usize),
    ToggleLoginPass,
    SubmitLogin,
    ImportBrowserCookies(usize),
    OpenDirPicker,
    AddLocalPath,
    RemoveLocalPath(usize),
    DirPickerBackdrop,
    DirPickerCard,
    CloseDirPicker,
    DirPickerUp,
    DirPickerHome,
    DirPickerRoot,
    DirPickerToggleHidden,
    DirPickerEnter(usize),
    DirPickerTogglePath(usize),
    DirPickerAddCurrent,
    PaletteBackdrop,
    PaletteCard,
    PaletteItem(usize),
    ToggleAsciiMode,
}

impl HitTarget {
    const fn cursor_shape(&self) -> CursorShape {
        match self {
            Self::SearchInput | Self::LoginField(_) => CursorShape::Text,
            Self::ScrubBar | Self::VolumeBar => CursorShape::EwResize,
            Self::MainScrollbar | Self::QueueScrollbar => CursorShape::Grab,
            Self::LoginBackdrop
            | Self::LoginCard
            | Self::DirPickerBackdrop
            | Self::DirPickerCard
            | Self::PaletteBackdrop
            | Self::PaletteCard => CursorShape::Default,
            Self::Nav(_)
            | Self::ToggleQueue
            | Self::CycleTheme
            | Self::OpenAlbum(_)
            | Self::OpenArtist(_)
            | Self::OpenPlaylist { .. }
            | Self::SelectAlbumSort(_)
            | Self::SelectSourceFilter(_, _)
            | Self::GoBack
            | Self::PlayAlbum { .. }
            | Self::PlayPlaylist { .. }
            | Self::PlayStarred { .. }
            | Self::PlayStation(_)
            | Self::PlayArtistTopSong(_)
            | Self::PlaySearchSong(_)
            | Self::EnqueueSong { .. }
            | Self::EnqueueAlbum(_)
            | Self::EnqueuePlaylist(_)
            | Self::StarItem { .. }
            | Self::QueueJump(_)
            | Self::QueueRemove(_)
            | Self::QueueClear
            | Self::ToggleMix
            | Self::PlayToggle
            | Self::PlayPrev
            | Self::PlayNext
            | Self::PlayShuffle
            | Self::PlayRepeat
            | Self::PlayMute
            | Self::PlayStarCurrent
            | Self::RetryConnect
            | Self::DismissError
            | Self::OpenLogin
            | Self::CloseLogin
            | Self::SelectProvider(_)
            | Self::SwitchOmni
            | Self::SwitchProfile(_)
            | Self::ToggleOmniProfile(_)
            | Self::ForgetProfile(_)
            | Self::ToggleLoginPass
            | Self::SubmitLogin
            | Self::ImportBrowserCookies(_)
            | Self::OpenDirPicker
            | Self::AddLocalPath
            | Self::RemoveLocalPath(_)
            | Self::CloseDirPicker
            | Self::DirPickerUp
            | Self::DirPickerHome
            | Self::DirPickerRoot
            | Self::DirPickerToggleHidden
            | Self::DirPickerEnter(_)
            | Self::DirPickerTogglePath(_)
            | Self::DirPickerAddCurrent
            | Self::PaletteItem(_)
            | Self::ToggleAsciiMode => CursorShape::Pointer,
        }
    }
}

#[derive(Debug, Clone)]
struct HitRegion {
    layer: InputLayer,
    rect: [f32; 4],
    target: HitTarget,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum SongsTarget {
    Starred,
    Playlist(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AlbumsTarget {
    AlbumsReplace(u64),
    AlbumsAppend(u64),
    HomeExploreAppend(u64),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FoundTarget {
    SearchInitial {
        epoch: u64,
        artist_req: usize,
        album_req: usize,
        song_req: usize,
    },
    SearchAppend {
        epoch: u64,
        artist_req: usize,
        album_req: usize,
        song_req: usize,
    },
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum DragMode {
    None,
    Scrub,
    Volume,
    MainScrollbar { grab_offset: f32 },
    QueueScrollbar { grab_offset: f32 },
}

#[derive(Debug, Clone, Copy)]
struct ScrollbarGeom {
    track_y: f32,
    track_h: f32,
    thumb_y: f32,
    thumb_h: f32,
    hit_rect: [f32; 4],
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LoginFieldSlot {
    Url,
    User,
    Pass,
}

#[derive(Debug, Clone, Copy)]
struct LoginFieldSpec {
    slot: LoginFieldSlot,
    label: &'static str,
    placeholder: &'static str,
    secret: bool,
}

#[derive(Debug, Clone)]
struct DirEntryItem {
    name: String,
    path: PathBuf,
    has_audio: bool,
}

#[derive(Debug, Clone)]
struct AlbumDetailData {
    album: Album,
    songs: Vec<Song>,
}

#[derive(Debug, Clone)]
struct ArtistDetailData {
    artist: Artist,
    albums: Vec<Album>,
    about: Option<String>,
    top_songs: Vec<Song>,
}

pub struct UiState {
    pub theme: ThemeKind,
    pub opacity: OpacityConfig,
    pub focused: bool,
    pub dirty: bool,
    pub quit: bool,
    pub bench_mode: bool,

    pub width: u32,
    pub height: u32,
    pub scale: f32,
    pub frame: u64,

    // Docked Vim Ex-command bar (`:`)
    pub cmdbar: CommandBar,
    pub cmdbar_active: bool,
    pub cmdbar_layout: CommandBarLayout,
    cmdbar_hovered_row: Option<usize>,
    cmdbar_echo: Option<(String, String, bool, Instant)>,

    // Connection / diagnostics
    pub connected: bool,
    pub error_banner: Option<String>,
    last_status_error: Option<String>,
    toast: Option<(String, String, Instant)>,
    pub last_cpu_us: u64,
    pub last_prims: usize,

    // Terminal Command Palette (Ctrl+K or :)
    pub palette_open: bool,
    pub palette_query: String,
    pub palette_selected: usize,
    palette_opened_at: Instant,

    // Pluggable backend / provider state
    pub providers: Vec<ProviderDescriptor>,
    pub active_provider_id: Option<String>,
    pub selected_provider: usize,
    last_provider: Option<String>,
    pub saved_profiles: Vec<ProfileSummary>,
    pub active_profile_id: Option<String>,
    last_profile_id: Option<String>,
    pub omni_mode: bool,
    pub omni_excluded: Vec<String>,
    pub detected_browsers: Vec<BrowserOption>,
    saved_profiles_scroll: f32,
    saved_profiles_max_scroll: f32,
    saved_profiles_rect: [f32; 4],

    // Per-seam Omni source filters (`None` = All active providers)
    pub home_source_filter: Option<String>,
    pub albums_source_filter: Option<String>,
    pub artists_source_filter: Option<String>,
    pub starred_source_filter: Option<String>,
    pub playlists_source_filter: Option<String>,
    pub radio_source_filter: Option<String>,
    pub search_source_filter: Option<String>,

    // In-UI Login modal
    pub login_open: bool,
    login_dismissed: bool,
    login_submitting: bool,
    login_importing_browser: Option<String>,
    login_hydrated_by_status: bool,
    login_error: Option<String>,
    login_url: String,
    pub login_paths: Vec<String>,
    login_paths_scroll: f32,
    login_paths_max_scroll: f32,
    login_user: String,
    login_pass: String,
    login_show_pass: bool,
    login_field: u8,

    // Built-in Directory Picker modal (Local Library)
    pub dir_picker_open: bool,
    dir_picker_cwd: PathBuf,
    dir_picker_entries: Vec<DirEntryItem>,
    dir_picker_scroll: f32,
    dir_picker_max_scroll: f32,
    dir_picker_list_h: f32,
    dir_picker_selected: usize,
    dir_picker_show_hidden: bool,
    dir_picker_error: Option<String>,

    // Navigation & selection
    pub page: Page,
    nav_history: Vec<Page>,
    pub selected_idx: usize,
    pub scroll_y: f32,
    max_scroll_y: f32,

    // Queue panel
    pub queue_open: bool,
    pub queue_songs: Vec<Song>,
    pub queue_index: Option<usize>,
    queue_scroll_y: f32,
    queue_max_scroll_y: f32,

    // Search
    pub search_focused: bool,
    pub search_query: String,
    pub search_submitted: String,
    pub search_results: Found,
    search_loading: bool,
    search_loading_more: bool,
    search_artists_more: bool,
    search_albums_more: bool,
    search_songs_more: bool,
    search_artist_offset: usize,
    search_album_offset: usize,
    search_song_offset: usize,
    search_gen: u64,
    pending_found: VecDeque<FoundTarget>,

    // Playback state
    pub status: Status,
    last_status_time: Instant,
    display_position: f64,
    drag_mode: DragMode,
    drag_last_sent: Instant,
    last_playing_song_id: Option<String>,
    playbar_handshake_at: Option<Instant>,
    seek_buffer_until: Option<Instant>,

    // Real-time ASCII audio deck (stereo VU + peak hold + 8-band spectrum)
    pub meter: AudioMeterState,

    // Animations (Braille throbber @ 95ms, Real-time audio @ 40ms, Terminal ASCII shimmer @ 33ms)
    boot_time: Instant,
    now: Instant,
    anim_tick: u64,
    last_throb_step: Instant,
    visible_throbbers: usize,
    visible_shimmers: usize,
    shimmer_phase: f32,
    has_visible_eq: bool,
    page_switch_at: Instant,
    page_switch_pending: bool,
    toggle_flash: HashMap<&'static str, Instant>,
    seen_items: HashMap<u64, Instant>,
    cover_revealed_at: HashMap<String, Instant>,
    cover_was_loading: HashSet<String>,

    // Library caches
    pub home: Home,
    home_loaded: bool,
    pub home_explore_albums: Vec<Album>,
    home_explore_more: bool,
    home_explore_loading: bool,
    home_explore_offset: usize,
    home_explore_gen: u64,
    pub artists: Vec<Artist>,
    artists_loaded: bool,
    pub albums: Vec<Album>,
    pub album_sort: AlbumSort,
    pub albums_more: bool,
    albums_loaded: bool,
    albums_loading: bool,
    albums_fetch_offset: usize,
    albums_gen: u64,
    pending_albums: VecDeque<AlbumsTarget>,
    pub starred: Vec<Song>,
    starred_loaded: bool,
    pub stations: Vec<Station>,
    stations_loaded: bool,
    pub playlists: Vec<Playlist>,
    playlists_loaded: bool,

    album_detail: Option<AlbumDetailData>,
    artist_detail: Option<ArtistDetailData>,
    playlist_detail_id: Option<String>,
    playlist_detail_songs: Vec<Song>,
    pending_songs_target: VecDeque<SongsTarget>,

    // Pointer & hit-testing geometry (updated each layout pass)
    render_layer: InputLayer,
    mouse_x: f32,
    mouse_y: f32,
    main_rect: [f32; 4],
    queue_rect: [f32; 4],
    main_scrollbar: Option<ScrollbarGeom>,
    queue_scrollbar: Option<ScrollbarGeom>,
    scrub_rect: [f32; 4],
    volume_rect: [f32; 4],
    hit_regions: Vec<HitRegion>,
    pending_actions: Vec<UiAction>,

    // Debounced cursor-hover song warming (gated on warm_prefetch + InputLayer::Base)
    frame_hover_songs: Option<(String, Vec<Song>)>,
    hover_warm_id: Option<String>,
    hover_warm_songs: Vec<Song>,
    hover_warm_since: Option<Instant>,
    hover_warm_sent: bool,
    hover_warmed_ids: VecDeque<String>,
}

impl UiState {
    pub fn new(theme: ThemeKind, width: u32, height: u32, scale: f32) -> Self {
        let now = Instant::now();
        Self {
            theme,
            opacity: OpacityConfig::solid(),
            focused: true,
            dirty: true,
            quit: false,
            bench_mode: false,
            width: width.max(1),
            height: height.max(1),
            scale: scale.max(0.5),
            frame: 0,
            cmdbar: CommandBar::new(':', "CMD", "play | pause | theme | opacity | q"),
            cmdbar_active: false,
            cmdbar_layout: CommandBarLayout::default(),
            cmdbar_hovered_row: None,
            cmdbar_echo: None,
            connected: false,
            error_banner: None,
            last_status_error: None,
            toast: None,
            last_cpu_us: 0,
            last_prims: 0,
            palette_open: false,
            palette_query: String::new(),
            palette_selected: 0,
            palette_opened_at: now,
            providers: Vec::new(),
            active_provider_id: None,
            selected_provider: 0,
            last_provider: None,
            saved_profiles: Vec::new(),
            active_profile_id: None,
            last_profile_id: None,
            omni_mode: false,
            omni_excluded: Vec::new(),
            detected_browsers: Vec::new(),
            saved_profiles_scroll: 0.0,
            saved_profiles_max_scroll: 0.0,
            saved_profiles_rect: [0.0; 4],
            home_source_filter: None,
            albums_source_filter: None,
            artists_source_filter: None,
            starred_source_filter: None,
            playlists_source_filter: None,
            radio_source_filter: None,
            search_source_filter: None,
            login_open: false,
            login_dismissed: false,
            login_submitting: false,
            login_importing_browser: None,
            login_hydrated_by_status: false,
            login_error: None,
            login_url: String::new(),
            login_paths: Vec::new(),
            login_paths_scroll: 0.0,
            login_paths_max_scroll: 0.0,
            login_user: String::new(),
            login_pass: String::new(),
            login_show_pass: false,
            login_field: 0,
            dir_picker_open: false,
            dir_picker_cwd: PathBuf::new(),
            dir_picker_entries: Vec::new(),
            dir_picker_scroll: 0.0,
            dir_picker_max_scroll: 0.0,
            dir_picker_list_h: 0.0,
            dir_picker_selected: 0,
            dir_picker_show_hidden: false,
            dir_picker_error: None,
            page: Page::Home,
            nav_history: Vec::new(),
            selected_idx: 0,
            scroll_y: 0.0,
            max_scroll_y: 0.0,
            queue_open: false,
            queue_songs: Vec::new(),
            queue_index: None,
            queue_scroll_y: 0.0,
            queue_max_scroll_y: 0.0,
            search_focused: false,
            search_query: String::new(),
            search_submitted: String::new(),
            search_results: Found::default(),
            search_loading: false,
            search_loading_more: false,
            search_artists_more: false,
            search_albums_more: false,
            search_songs_more: false,
            search_artist_offset: 0,
            search_album_offset: 0,
            search_song_offset: 0,
            search_gen: 0,
            pending_found: VecDeque::new(),
            status: Status {
                volume: 80,
                ..Status::default()
            },
            last_status_time: now,
            display_position: 0.0,
            drag_mode: DragMode::None,
            drag_last_sent: now,
            last_playing_song_id: None,
            playbar_handshake_at: None,
            seek_buffer_until: None,
            meter: AudioMeterState::new(now),
            boot_time: now,
            now,
            anim_tick: 0,
            last_throb_step: now,
            visible_throbbers: 0,
            visible_shimmers: 0,
            shimmer_phase: 0.0,
            has_visible_eq: false,
            page_switch_at: now,
            page_switch_pending: false,
            toggle_flash: HashMap::with_capacity(8),
            seen_items: HashMap::with_capacity(128),
            cover_revealed_at: HashMap::with_capacity(128),
            cover_was_loading: HashSet::with_capacity(64),
            home: Home::default(),
            home_loaded: false,
            home_explore_albums: Vec::new(),
            home_explore_more: true,
            home_explore_loading: false,
            home_explore_offset: 0,
            home_explore_gen: 0,
            artists: Vec::new(),
            artists_loaded: false,
            albums: Vec::new(),
            album_sort: AlbumSort::Newest,
            albums_more: false,
            albums_loaded: false,
            albums_loading: false,
            albums_fetch_offset: 0,
            albums_gen: 0,
            pending_albums: VecDeque::new(),
            starred: Vec::new(),
            starred_loaded: false,
            stations: Vec::new(),
            stations_loaded: false,
            playlists: Vec::new(),
            playlists_loaded: false,
            album_detail: None,
            artist_detail: None,
            playlist_detail_id: None,
            playlist_detail_songs: Vec::new(),
            pending_songs_target: VecDeque::new(),
            render_layer: InputLayer::Base,
            mouse_x: -1.0,
            mouse_y: -1.0,
            main_rect: [0.0; 4],
            queue_rect: [0.0; 4],
            main_scrollbar: None,
            queue_scrollbar: None,
            scrub_rect: [0.0; 4],
            volume_rect: [0.0; 4],
            hit_regions: Vec::with_capacity(256),
            pending_actions: Vec::with_capacity(32),
            frame_hover_songs: None,
            hover_warm_id: None,
            hover_warm_songs: Vec::new(),
            hover_warm_since: None,
            hover_warm_sent: false,
            hover_warmed_ids: VecDeque::with_capacity(HOVER_WARMED_CAP),
        }
    }

    pub fn palette(&self) -> Palette {
        self.theme.palette()
    }

    /// Capabilities governing sidebar navigation and action controls.
    /// Bench mode and unauthenticated preview keep the full layout visible.
    pub fn active_caps(&self) -> BackendCapabilities {
        if self.status.authenticated && !self.bench_mode {
            self.status.capabilities
        } else {
            BackendCapabilities::default()
        }
    }

    /// Returns `true` when the active session is running in All Providers (`omni`) mode.
    pub fn is_omni_active(&self) -> bool {
        self.status.authenticated
            && (self.status.profile_id.as_deref() == Some("omni")
                || self.status.provider.as_deref() == Some("omni"))
    }

    /// Resolves capabilities for a specific item in Omni mode (falling back to `active_caps`).
    fn item_caps(&self, source: Option<&ItemSource>) -> BackendCapabilities {
        if let Some(src) = source
            && let Some(prof) = self
                .status
                .omni_profiles
                .iter()
                .find(|p| p.id == src.profile_id)
        {
            return prof.capabilities;
        }
        self.active_caps()
    }

    fn clear_source_filters(&mut self) {
        self.home_source_filter = None;
        self.albums_source_filter = None;
        self.artists_source_filter = None;
        self.starred_source_filter = None;
        self.playlists_source_filter = None;
        self.radio_source_filter = None;
        self.search_source_filter = None;
    }

    fn prune_source_filters(&mut self) {
        if !self.is_omni_active() {
            self.clear_source_filters();
            return;
        }
        let valid = |slot: &mut Option<String>, profiles: &[OmniProfileInfo]| {
            if let Some(ref pid) = *slot
                && !profiles.iter().any(|p| p.id == *pid)
            {
                *slot = None;
            }
        };
        let profiles = &self.status.omni_profiles;
        valid(&mut self.home_source_filter, profiles);
        valid(&mut self.albums_source_filter, profiles);
        valid(&mut self.artists_source_filter, profiles);
        valid(&mut self.starred_source_filter, profiles);
        valid(&mut self.playlists_source_filter, profiles);
        valid(&mut self.radio_source_filter, profiles);
        valid(&mut self.search_source_filter, profiles);
    }

    #[inline]
    fn matches_source_filter(source: Option<&ItemSource>, filter: Option<&str>) -> bool {
        match filter {
            None => true,
            Some(pid) => source.is_some_and(|s| s.profile_id == pid),
        }
    }

    fn provider_short_name(provider: &str) -> &str {
        match provider {
            "subsonic" => "Subsonic",
            "local" => "Local",
            "jellyfin" => "Jellyfin",
            "plex" => "Plex",
            "radio" => "Radio",
            "ytmusic" => "YT Music",
            "omni" => "All Providers",
            other => other,
        }
    }

    fn find_provider_index(&self, name_or_id: &str) -> Option<usize> {
        let needle = name_or_id.trim();
        if needle.is_empty() {
            return None;
        }
        if let Some(idx) = self
            .providers
            .iter()
            .position(|p| p.id.eq_ignore_ascii_case(needle))
        {
            return Some(idx);
        }
        if let Some(idx) = self
            .providers
            .iter()
            .position(|p| p.name.eq_ignore_ascii_case(needle))
        {
            return Some(idx);
        }
        let lower = needle.to_ascii_lowercase();
        self.providers
            .iter()
            .position(|p| p.name.to_ascii_lowercase().starts_with(&lower))
    }

    fn canonical_provider_id(&self, name_or_id: &str) -> String {
        self.find_provider_index(name_or_id)
            .map(|idx| self.providers[idx].id.clone())
            .unwrap_or_else(|| name_or_id.to_owned())
    }

    pub fn active_layer(&self) -> InputLayer {
        if self.dir_picker_open {
            InputLayer::DirPicker
        } else if self.login_open {
            InputLayer::LoginModal
        } else if self.palette_open {
            InputLayer::CommandPalette
        } else if self.cmdbar_active {
            InputLayer::CommandBar
        } else {
            InputLayer::Base
        }
    }

    #[inline]
    fn layer_pointer(&self) -> Option<(f32, f32)> {
        (self.render_layer == self.active_layer() && self.mouse_x >= 0.0 && self.mouse_y >= 0.0)
            .then_some((self.mouse_x, self.mouse_y))
    }

    #[inline]
    fn is_hovered(&self, rect: [f32; 4]) -> bool {
        self.layer_pointer().is_some_and(|(x, y)| hit(rect, x, y))
    }

    #[inline]
    fn is_hovered_clipped(&self, rect: [f32; 4], clip: [f32; 4]) -> bool {
        self.layer_pointer()
            .is_some_and(|(x, y)| hit(rect, x, y) && hit(clip, x, y))
    }

    #[inline]
    fn push_hit(&mut self, rect: [f32; 4], target: HitTarget) {
        self.hit_regions.push(HitRegion {
            layer: self.render_layer,
            rect,
            target,
        });
    }

    fn hit_at(&self, x: f32, y: f32) -> Option<&HitTarget> {
        if x < 0.0 || y < 0.0 {
            return None;
        }
        let active = self.active_layer();
        self.hit_regions
            .iter()
            .rev()
            .find(|r| r.layer == active && hit(r.rect, x, y))
            .map(|r| &r.target)
    }

    fn reset_base_interaction(&mut self) {
        self.drag_mode = DragMode::None;
        self.search_focused = false;
    }

    fn open_palette(&mut self, initial_query: &str) {
        self.reset_base_interaction();
        self.palette_open = true;
        self.palette_query = initial_query.to_owned();
        self.palette_selected = 0;
        self.palette_opened_at = self.event_now();
        self.dirty = true;
    }

    fn open_login_modal(&mut self) {
        self.reset_base_interaction();
        self.login_open = true;
        self.login_dismissed = false;
        self.login_error = None;
        self.login_field = 0;
        self.saved_profiles_scroll = 0.0;
        if self.connected || self.providers.is_empty() {
            self.pending_actions.push(UiAction::FetchProviders);
        }
        if self.status.authenticated
            && let Some(active) = self
                .active_provider_id
                .as_deref()
                .or(self.status.provider.as_deref())
            && let Some(idx) = self.find_provider_index(active)
        {
            self.selected_provider = idx;
        }
        self.prepopulate_local_paths_if_empty();
    }

    fn is_profile_active(&self, id: &str) -> bool {
        self.status.authenticated
            && (self.active_profile_id.as_deref() == Some(id)
                || self.status.profile_id.as_deref() == Some(id))
    }

    fn active_profile_label(&self) -> Option<&str> {
        if self.is_omni_active() {
            return Some("All Providers");
        }
        let active_id = self
            .active_profile_id
            .as_deref()
            .or(self.status.profile_id.as_deref())?;
        self.saved_profiles
            .iter()
            .find(|p| p.id == active_id)
            .map(|p| p.label.as_str())
    }

    fn provider_badge_label(provider: &str) -> String {
        match provider {
            "subsonic" => "SUB".to_owned(),
            "local" => "LOCAL".to_owned(),
            "jellyfin" => "JF".to_owned(),
            "plex" => "PLEX".to_owned(),
            "radio" => "RADIO".to_owned(),
            "ytmusic" => "YTM".to_owned(),
            other => other
                .chars()
                .take(5)
                .collect::<String>()
                .to_ascii_uppercase(),
        }
    }

    fn prepopulate_local_paths_if_empty(&mut self) {
        if self.selected_auth_kind() != AuthKind::LocalPath || !self.login_paths.is_empty() {
            return;
        }
        let active_pid = self
            .active_profile_id
            .as_deref()
            .or(self.status.profile_id.as_deref());
        let local_prof = active_pid
            .and_then(|pid| {
                self.saved_profiles
                    .iter()
                    .find(|p| p.id == pid && p.provider == "local" && !p.paths.is_empty())
            })
            .or_else(|| {
                self.saved_profiles
                    .iter()
                    .find(|p| p.provider == "local" && !p.paths.is_empty())
            })
            .cloned();
        if let Some(prof) = local_prof {
            for raw in &prof.paths {
                if let Some(norm) = normalize_local_path(raw) {
                    let key = local_path_key(&norm);
                    if !self.login_paths.iter().any(|p| local_path_key(p) == key) {
                        self.login_paths.push(norm);
                    }
                }
            }
        }
    }

    pub fn active_provider_name(&self) -> Option<&str> {
        if self.is_omni_active() {
            return Some("All Providers");
        }
        let id = self
            .status
            .provider
            .as_deref()
            .or(self.active_provider_id.as_deref())?;
        if let Some(idx) = self.find_provider_index(id) {
            return Some(self.providers[idx].name.as_str());
        }
        Some(id)
    }

    pub fn selected_provider_descriptor(&self) -> Option<&ProviderDescriptor> {
        self.providers
            .get(self.selected_provider)
            .or_else(|| self.providers.first())
    }

    pub fn selected_provider_id(&self) -> Option<&str> {
        self.selected_provider_descriptor().map(|p| p.id.as_str())
    }

    pub fn selected_auth_kind(&self) -> AuthKind {
        self.selected_provider_descriptor()
            .map(|p| p.auth)
            .unwrap_or(AuthKind::Credentials)
    }

    fn selected_login_field_specs(&self) -> &'static [LoginFieldSpec] {
        Self::login_field_specs(self.selected_auth_kind(), self.selected_provider_id())
    }

    fn active_login_field_max_bytes(&self) -> usize {
        const NORMAL_FIELD_MAX: usize = 256;
        const LONG_SECRET_FIELD_MAX: usize = 16 * 1024;
        if self.selected_provider_id() == Some("ytmusic") {
            return LONG_SECRET_FIELD_MAX;
        }
        let specs = self.selected_login_field_specs();
        if specs
            .get(self.login_field as usize)
            .is_some_and(|spec| spec.slot == LoginFieldSlot::Pass)
        {
            LONG_SECRET_FIELD_MAX
        } else {
            NORMAL_FIELD_MAX
        }
    }

    fn login_field_specs(auth: AuthKind, provider_id: Option<&str>) -> &'static [LoginFieldSpec] {
        const CREDENTIALS_FIELDS: [LoginFieldSpec; 3] = [
            LoginFieldSpec {
                slot: LoginFieldSlot::Url,
                label: "Server URL",
                placeholder: "https://music.example.com",
                secret: false,
            },
            LoginFieldSpec {
                slot: LoginFieldSlot::User,
                label: "Username",
                placeholder: "username",
                secret: false,
            },
            LoginFieldSpec {
                slot: LoginFieldSlot::Pass,
                label: "Password",
                placeholder: "password",
                secret: true,
            },
        ];
        const TOKEN_FIELDS: [LoginFieldSpec; 2] = [
            LoginFieldSpec {
                slot: LoginFieldSlot::Url,
                label: "Server URL",
                placeholder: "http://127.0.0.1:32400",
                secret: false,
            },
            LoginFieldSpec {
                slot: LoginFieldSlot::Pass,
                label: "Access Token",
                placeholder: "X-Plex-Token",
                secret: true,
            },
        ];
        const YTMUSIC_FIELDS: [LoginFieldSpec; 2] = [
            LoginFieldSpec {
                slot: LoginFieldSlot::Url,
                label: "Cookies File (optional)",
                placeholder: "~/cookies.txt — blank for guest",
                secret: false,
            },
            LoginFieldSpec {
                slot: LoginFieldSlot::Pass,
                label: "Cookie Header (optional)",
                placeholder: "SAPISID=... (for personal library)",
                secret: true,
            },
        ];
        const LOCAL_PATH_FIELDS: [LoginFieldSpec; 1] = [LoginFieldSpec {
            slot: LoginFieldSlot::Url,
            label: "Add Music Directory",
            placeholder: "~/Music",
            secret: false,
        }];
        match auth {
            AuthKind::Credentials => &CREDENTIALS_FIELDS,
            AuthKind::Token if provider_id == Some("ytmusic") => &YTMUSIC_FIELDS,
            AuthKind::Token => &TOKEN_FIELDS,
            AuthKind::LocalPath => &LOCAL_PATH_FIELDS,
            AuthKind::None | AuthKind::OAuthPkce | AuthKind::DeviceCode | AuthKind::Unknown => &[],
        }
    }

    fn login_submit_labels(auth: AuthKind) -> (&'static str, &'static str) {
        match auth {
            AuthKind::Credentials => ("Sign In", "Signing in..."),
            AuthKind::Token
            | AuthKind::None
            | AuthKind::OAuthPkce
            | AuthKind::DeviceCode
            | AuthKind::Unknown => ("Connect", "Connecting..."),
            AuthKind::LocalPath => ("Open Library", "Scanning..."),
        }
    }

    fn login_submit_button_label(&self) -> String {
        let auth = self.selected_auth_kind();
        let (submit_lbl_default, _) = Self::login_submit_labels(auth);
        if auth == AuthKind::LocalPath {
            let n = self.collected_local_paths().len();
            if n > 1 {
                return format!("Open Library ({n} folders)");
            }
        } else if self.selected_provider_id() == Some("ytmusic")
            && self.login_url.trim().is_empty()
            && self.login_pass.trim().is_empty()
        {
            return "Connect (Guest)".to_owned();
        }
        submit_lbl_default.to_owned()
    }

    fn auth_kind_label(auth: AuthKind) -> &'static str {
        match auth {
            AuthKind::Credentials => "Credentials",
            AuthKind::Token => "Access Token",
            AuthKind::LocalPath => "Local Folder",
            AuthKind::None => "No Auth",
            AuthKind::OAuthPkce => "OAuth",
            AuthKind::DeviceCode => "Device Code",
            AuthKind::Unknown => "Config",
        }
    }

    fn provider_auth_label(desc: &ProviderDescriptor) -> &'static str {
        if desc.id == "ytmusic" {
            "Guest / Cookies"
        } else {
            Self::auth_kind_label(desc.auth)
        }
    }

    fn provider_tab_label(desc: &ProviderDescriptor) -> &str {
        match desc.id.as_str() {
            "subsonic" => "Subsonic",
            "local" => "Local",
            "jellyfin" => "Jellyfin",
            "plex" => "Plex",
            "radio" => "Radio",
            "ytmusic" => "YT Music",
            _ => desc
                .name
                .split_whitespace()
                .next()
                .filter(|w| !w.is_empty())
                .unwrap_or(desc.name.as_str()),
        }
    }

    fn active_login_field_mut(&mut self) -> Option<&mut String> {
        let specs = self.selected_login_field_specs();
        let spec = specs.get(self.login_field as usize)?;
        Some(match spec.slot {
            LoginFieldSlot::Url => &mut self.login_url,
            LoginFieldSlot::User => &mut self.login_user,
            LoginFieldSlot::Pass => &mut self.login_pass,
        })
    }

    fn selected_provider_name(&self) -> &str {
        self.selected_provider_descriptor()
            .map(|p| p.name.as_str())
            .or_else(|| self.active_provider_name())
            .unwrap_or("Music Backend")
    }

    fn unauth_banner_text(&self) -> String {
        if let Some(name) = self
            .selected_provider_descriptor()
            .map(|p| p.name.as_str())
            .or_else(|| self.active_provider_name())
        {
            format!("Not signed in to {name} — sign in to browse and stream")
        } else {
            "Not signed in — sign in to browse and stream".to_owned()
        }
    }

    fn home_subtitle_text(&self) -> String {
        if self.is_omni_active() {
            let n = self.status.omni_profiles.len();
            if n >= 2 {
                return format!(
                    "Recently played, newest additions, and curated picks across {n} connected providers"
                );
            }
            return "Recently played, newest additions, and curated picks across all providers"
                .to_owned();
        }
        if let Some(name) = self.active_provider_name() {
            format!("Recently played, newest additions, and curated picks from your {name} library")
        } else {
            "Recently played, newest additions, and curated picks from your library".to_owned()
        }
    }

    fn home_empty_text(&self) -> String {
        if let Some(name) = self.active_provider_name() {
            format!("No albums found in your {name} library yet. Check your server configuration.")
        } else {
            "No albums found in library yet. Check your server configuration.".to_owned()
        }
    }

    fn radio_empty_text(&self) -> String {
        if let Some(name) = self.active_provider_name() {
            format!("No internet radio stations configured on {name}.")
        } else {
            "No internet radio stations configured on your music backend.".to_owned()
        }
    }

    fn login_modal_title(&self) -> String {
        format!("Connect to {}", self.selected_provider_name())
    }

    fn page_supported(page: &Page, caps: BackendCapabilities) -> bool {
        match page {
            Page::Home => caps.browse_home,
            Page::Artists | Page::ArtistDetail(_) => caps.browse_artists,
            Page::Albums | Page::AlbumDetail(_) => caps.browse_albums,
            Page::Starred => caps.starred,
            Page::Radio => caps.radio,
            Page::Playlists | Page::PlaylistDetail { .. } => caps.playlists,
            Page::Search => caps.search,
        }
    }

    fn nav_supported(idx: usize, caps: BackendCapabilities) -> bool {
        match idx {
            0 => caps.browse_home,
            1 => caps.browse_artists,
            2 => caps.browse_albums,
            3 => caps.starred,
            4 => caps.radio,
            5 => caps.playlists,
            _ => false,
        }
    }

    fn first_supported_page(caps: BackendCapabilities) -> Page {
        if caps.browse_home {
            Page::Home
        } else if caps.browse_albums {
            Page::Albums
        } else if caps.browse_artists {
            Page::Artists
        } else if caps.radio {
            Page::Radio
        } else if caps.playlists {
            Page::Playlists
        } else if caps.starred {
            Page::Starred
        } else if caps.search {
            Page::Search
        } else {
            Page::Home
        }
    }

    fn ensure_supported_page(&mut self) {
        self.ensure_supported_page_inner(true);
    }

    fn ensure_supported_page_inner(&mut self, fetch: bool) {
        let caps = self.active_caps();
        if !Self::page_supported(&self.page, caps) {
            self.page = Self::first_supported_page(caps);
            self.nav_history.retain(|p| Self::page_supported(p, caps));
            self.scroll_y = 0.0;
            self.selected_idx = 0;
            self.reset_page_reveal();
            if fetch && self.connected {
                self.fetch_current_page(false);
            }
            self.dirty = true;
        }
    }

    fn clear_library_caches(&mut self) {
        self.home = Home::default();
        self.home_loaded = false;
        self.home_explore_albums.clear();
        self.home_explore_more = true;
        self.home_explore_loading = false;
        self.home_explore_offset = 0;
        self.home_explore_gen = self.home_explore_gen.wrapping_add(1);
        self.artists.clear();
        self.artists_loaded = false;
        self.albums.clear();
        self.albums_more = false;
        self.albums_loaded = false;
        self.albums_loading = false;
        self.albums_fetch_offset = 0;
        self.albums_gen = self.albums_gen.wrapping_add(1);
        self.pending_albums.clear();
        self.starred.clear();
        self.starred_loaded = false;
        self.stations.clear();
        self.stations_loaded = false;
        self.playlists.clear();
        self.playlists_loaded = false;
        self.album_detail = None;
        self.artist_detail = None;
        self.playlist_detail_id = None;
        self.playlist_detail_songs.clear();
        self.pending_songs_target.clear();
        self.search_results = Found::default();
        self.search_loading = false;
        self.search_loading_more = false;
        self.search_artists_more = false;
        self.search_albums_more = false;
        self.search_songs_more = false;
        self.search_artist_offset = 0;
        self.search_album_offset = 0;
        self.search_song_offset = 0;
        self.search_gen = self.search_gen.wrapping_add(1);
        self.pending_found.clear();
        self.scroll_y = 0.0;
        self.max_scroll_y = 0.0;
        self.selected_idx = 0;
        self.nav_history.clear();
        self.frame_hover_songs = None;
        self.hover_warm_id = None;
        self.hover_warm_songs.clear();
        self.hover_warm_since = None;
        self.hover_warm_sent = false;
        self.hover_warmed_ids.clear();
        self.reset_page_reveal();
    }

    pub fn set_opacity(&mut self, opacity: OpacityConfig) {
        if self.opacity != opacity {
            self.opacity = opacity;
            self.dirty = true;
        }
    }

    pub fn set_focused(&mut self, focused: bool) {
        if self.focused != focused {
            self.focused = focused;
            self.dirty = true;
        }
    }

    pub fn clear_rgba(&self) -> [f32; 4] {
        [0.0, 0.0, 0.0, 0.0]
    }

    pub fn open_cmdbar(&mut self, initial: &str) {
        self.cmdbar
            .open(':', "CMD", "play | pause | theme | opacity | q", initial);
        self.cmdbar_active = true;
        self.cmdbar_hovered_row = None;
        self.palette_open = false;
        self.search_focused = false;
        self.refresh_cmdbar_suggestions();
        self.dirty = true;
    }

    pub fn paste_cmdbar_text(&mut self, text: &str) {
        if self.cmdbar_active && self.cmdbar.paste(text) {
            self.refresh_cmdbar_suggestions();
            self.dirty = true;
        }
    }

    fn show_cmdbar_echo(&mut self, tag: &str, msg: impl Into<String>, is_err: bool) {
        self.cmdbar_echo = Some((tag.to_owned(), msg.into(), is_err, Instant::now()));
        self.dirty = true;
    }

    fn refresh_cmdbar_suggestions(&mut self) {
        let sugs = self.build_cmdbar_suggestions(&self.cmdbar.input);
        self.cmdbar.set_suggestions(sugs);
    }

    pub fn build_cmdbar_suggestions(&self, raw_input: &str) -> Vec<Suggestion> {
        let input = raw_input.strip_prefix(':').unwrap_or(raw_input);
        let trimmed_start = input.trim_start();
        if let Some(ws_idx) = trimmed_start.find(char::is_whitespace) {
            let verb = &trimmed_start[..ws_idx];
            let rest = &trimmed_start[ws_idx + 1..];
            match verb.to_ascii_lowercase().as_str() {
                "theme" => return complete_theme_args(verb, rest),
                "opacity" | "op" | "alpha" => {
                    return complete_opacity_args(verb, rest, VELPLAY_OPACITY_ZONES);
                }
                "backend" | "provider" => {
                    let q = rest.trim();
                    let mut out = Vec::new();
                    for p in &self.providers {
                        let Some((score, indices)) = fuzzy_match(q, &p.id) else {
                            continue;
                        };
                        let cmd = format!("{verb} {}", p.id);
                        let mut sug = Suggestion::new(&p.id, cmd.clone(), &p.name);
                        sug.submit_text = Some(cmd);
                        sug.badge = Some("SRC".to_owned());
                        sug.match_indices = indices;
                        sug.score = score;
                        out.push(sug);
                    }
                    out.sort_by(|a, b| b.score.cmp(&a.score).then_with(|| a.label.cmp(&b.label)));
                    return out;
                }
                _ => return Vec::new(),
            }
        }

        const COMMANDS: &[(&str, &str, &str, bool)] = &[
            ("play", "Resume playback", "", true),
            ("pause", "Pause playback", "", true),
            ("toggle", "Toggle play / pause", "", true),
            ("next", "Skip to next track", "", true),
            ("prev", "Go to previous track", "", true),
            ("theme", "Switch color palette", "<monolith|atelier|espresso|paper>", false),
            ("opacity", "Per-zone surface transparency", "[preset|zone] [0.0..1.0|%]", true),
            ("op", "Alias for :opacity", "[preset|zone] [0.0..1.0|%]", true),
            ("alpha", "Alias for :opacity", "[preset|zone] [0.0..1.0|%]", true),
            ("queue", "Toggle queue drawer", "", true),
            ("shuffle", "Toggle shuffle", "", true),
            ("repeat", "Cycle repeat mode", "", true),
            ("mute", "Toggle mute", "", true),
            ("mix", "Toggle similar-song radio mix", "", true),
            ("ascii", "Toggle ASCII audio meter style", "", true),
            ("login", "Open source & login modal", "", true),
            ("omni", "Manage Omni multi-source profiles", "", true),
            ("backend", "Switch music backend", "<provider>", false),
            ("q", "Quit velplayui", "", true),
            ("quit", "Quit velplayui", "", true),
        ];

        let mut out = Vec::new();
        for (idx, &(verb, desc, hint, direct_submit)) in COMMANDS.iter().enumerate() {
            let Some((score, indices)) = fuzzy_match(trimmed_start, verb) else {
                continue;
            };
            let insert = if hint.is_empty() {
                verb.to_owned()
            } else {
                format!("{verb} ")
            };
            let mut sug = Suggestion::new(verb, insert, desc);
            sug.arg_hint = hint.to_owned();
            if direct_submit {
                sug.submit_text = Some(verb.to_owned());
            }
            sug.badge = Some("CMD".to_owned());
            sug.match_indices = indices;
            sug.score = score + if trimmed_start.is_empty() { 40 - idx as i32 } else { 0 };
            out.push(sug);
        }
        out.sort_by(|a, b| b.score.cmp(&a.score).then_with(|| a.label.cmp(&b.label)));
        out
    }

    pub fn execute_cmdbar_command(&mut self, raw: &str) {
        let trimmed = raw.trim().strip_prefix(':').unwrap_or(raw.trim()).trim();
        if trimmed.is_empty() {
            return;
        }
        self.cmdbar.push_history(trimmed);
        let (verb, rest) = match trimmed.find(char::is_whitespace) {
            Some(idx) => (&trimmed[..idx], trimmed[idx + 1..].trim()),
            None => (trimmed, ""),
        };
        match verb.to_ascii_lowercase().as_str() {
            "play" => {
                self.pending_actions.push(UiAction::Play);
                self.show_cmdbar_echo("PLAY", "Resumed playback", false);
            }
            "pause" => {
                self.pending_actions.push(UiAction::Pause);
                self.show_cmdbar_echo("PAUSE", "Paused playback", false);
            }
            "toggle" => {
                self.pending_actions.push(UiAction::Toggle);
                self.show_cmdbar_echo("PLAY", "Toggled playback", false);
            }
            "next" => {
                self.pending_actions.push(UiAction::Next);
                self.show_cmdbar_echo("NEXT", "Skipped to next track", false);
            }
            "prev" | "previous" => {
                self.pending_actions.push(UiAction::Prev);
                self.show_cmdbar_echo("PREV", "Previous track", false);
            }
            "queue" => {
                self.toggle_queue();
                self.show_cmdbar_echo(
                    "QUEUE",
                    if self.queue_open { "Opened" } else { "Closed" },
                    false,
                );
            }
            "shuffle" => {
                self.trigger_toggle_flash("shuf");
                self.pending_actions.push(UiAction::Shuffle);
                self.show_cmdbar_echo("SHUF", "Toggled shuffle", false);
            }
            "repeat" => {
                self.trigger_toggle_flash("rep");
                self.pending_actions.push(UiAction::Repeat);
                self.show_cmdbar_echo("REP", "Cycled repeat mode", false);
            }
            "mute" => {
                self.trigger_toggle_flash("mute");
                self.pending_actions.push(UiAction::Mute);
                self.show_cmdbar_echo("MUTE", "Toggled mute", false);
            }
            "mix" => {
                self.trigger_toggle_flash("mix");
                self.pending_actions.push(UiAction::ToggleMix);
                self.show_cmdbar_echo("MIX", "Toggled radio mix", false);
            }
            "ascii" => {
                self.meter.mode = self.meter.mode.toggle();
                let label = self.meter.mode.label();
                self.show_toast("ASCII", label);
                self.show_cmdbar_echo("ASCII", label, false);
            }
            "theme" => {
                if rest.is_empty() {
                    let next = self.theme.next();
                    self.theme = next;
                    self.pending_actions.push(UiAction::SaveTheme(next));
                    self.show_toast("THEME", next.name());
                    self.show_cmdbar_echo("THEME", next.name(), false);
                } else if let Some(kind) = ThemeKind::from_name(rest) {
                    self.theme = kind;
                    self.pending_actions.push(UiAction::SaveTheme(kind));
                    self.show_toast("THEME", kind.name());
                    self.show_cmdbar_echo("THEME", kind.name(), false);
                } else {
                    self.show_cmdbar_echo(
                        "THEME",
                        format!("unknown theme '{rest}' (monolith, atelier, espresso, paper)"),
                        true,
                    );
                }
            }
            "opacity" | "op" | "alpha" => match parse_opacity_args(rest) {
                Ok(OpacityAction::Show) => {
                    let msg = self.opacity.summary_for(VELPLAY_OPACITY_ZONES);
                    self.show_cmdbar_echo("OPACITY", msg, false);
                }
                Ok(OpacityAction::ShowZone(z)) => {
                    let val = self.opacity.get_zone(&z).unwrap_or(1.0);
                    self.show_cmdbar_echo("OPACITY", format!("{z}={val:.2}"), false);
                }
                Ok(OpacityAction::Preset(name)) => {
                    if let Some(cfg) = OpacityConfig::preset(&name) {
                        self.opacity = cfg;
                        self.pending_actions.push(UiAction::SaveOpacity(cfg));
                        let summary = self.opacity.summary_for(VELPLAY_OPACITY_ZONES);
                        self.show_toast("OPACITY", &name);
                        self.show_cmdbar_echo("OPACITY", format!("{name} ({summary})"), false);
                    }
                }
                Ok(OpacityAction::Set { zone, value }) => {
                    if self.opacity.set_zone(&zone, value) {
                        self.pending_actions
                            .push(UiAction::SaveOpacity(self.opacity));
                        let msg = format!("{zone}={value:.2}");
                        self.show_toast("OPACITY", &msg);
                        self.show_cmdbar_echo("OPACITY", msg, false);
                    }
                }
                Err(err) => {
                    self.show_cmdbar_echo("OPACITY", err, true);
                }
            },
            "login" | "provider" | "omni" => {
                self.open_login_modal();
            }
            "backend" => {
                if rest.is_empty() {
                    self.open_login_modal();
                } else if let Some(idx) = self.find_provider_index(rest) {
                    self.selected_provider = idx;
                    self.open_login_modal();
                } else {
                    self.show_cmdbar_echo("BACKEND", format!("unknown backend: {rest}"), true);
                }
            }
            "q" | "quit" => {
                self.quit = true;
            }
            other => {
                self.show_cmdbar_echo("CMD", format!("unknown command: :{other}"), true);
            }
        }
        self.dirty = true;
    }

    fn handle_cmdbar_key(&mut self, keycode: u32, modifiers: Modifiers, text: Option<char>) {
        if modifiers.ctrl && keycode == KEY_V {
            self.pending_actions.push(UiAction::PasteIntoCmdBar);
            return;
        }
        match self.cmdbar.handle_key(keycode, modifiers, text) {
            CommandBarEvent::None => {}
            CommandBarEvent::Changed => {
                self.cmdbar_hovered_row = None;
                self.refresh_cmdbar_suggestions();
            }
            CommandBarEvent::SelectionChanged => {
                self.cmdbar_hovered_row = None;
            }
            CommandBarEvent::Submit(cmd) => {
                self.cmdbar_active = false;
                self.cmdbar_hovered_row = None;
                self.execute_cmdbar_command(&cmd);
            }
            CommandBarEvent::Cancel => {
                self.cmdbar_active = false;
                self.cmdbar_hovered_row = None;
            }
        }
        self.dirty = true;
    }

    pub fn is_playing(&self) -> bool {
        self.status.state == PlayState::Playing
    }

    pub fn desired_anim_ms(&self) -> u64 {
        if self.visible_shimmers > 0 {
            33
        } else if self.is_playing() {
            40
        } else if self.visible_throbbers > 0 {
            95
        } else if self.palette_open {
            530
        } else {
            0
        }
    }

    pub fn has_active_animation(&self) -> bool {
        self.desired_anim_ms() > 0
            && (self.visible_shimmers > 0
                || self.visible_throbbers > 0
                || self.is_playing()
                || self.palette_open)
    }

    pub fn hover_warm_remaining_ms(&self, now: Instant) -> Option<u64> {
        if !self.active_caps().warm_prefetch
            || self.active_layer() != InputLayer::Base
            || self.hover_warm_sent
        {
            return None;
        }
        let since = self.hover_warm_since?;
        let elapsed = now.saturating_duration_since(since);
        let rem = HOVER_WARM_DELAY.saturating_sub(elapsed);
        let rem_ms = rem.as_nanos().div_ceil(1_000_000).min(u64::MAX as u128) as u64;
        Some(rem_ms.max(1))
    }

    pub fn poll_hover_warm(&mut self, now: Instant) -> bool {
        if !self.active_caps().warm_prefetch
            || self.active_layer() != InputLayer::Base
            || self.hover_warm_sent
        {
            return false;
        }
        let Some(since) = self.hover_warm_since else {
            return false;
        };
        if now.saturating_duration_since(since) < HOVER_WARM_DELAY {
            return false;
        }
        let mut to_warm = Vec::new();
        for song in &self.hover_warm_songs {
            if !self.hover_warmed_ids.iter().any(|id| id == &song.id) {
                self.hover_warmed_ids.push_back(song.id.clone());
                while self.hover_warmed_ids.len() > HOVER_WARMED_CAP {
                    self.hover_warmed_ids.pop_front();
                }
                to_warm.push(song.clone());
            }
        }
        if !to_warm.is_empty() {
            self.pending_actions.push(UiAction::WarmSongs(to_warm));
        }
        self.hover_warm_sent = true;
        true
    }

    fn record_hovered_song_window(&mut self, songs: &[Song], idx: usize) {
        if !self.active_caps().warm_prefetch || self.render_layer != InputLayer::Base {
            return;
        }
        let Some(cur) = songs.get(idx) else {
            return;
        };
        let mut window = Vec::with_capacity(3);
        window.push(cur.clone());
        if let Some(next) = songs.get(idx + 1)
            && !window.iter().any(|s| s.id == next.id)
        {
            window.push(next.clone());
        }
        if idx > 0
            && let Some(prev) = songs.get(idx - 1)
            && !window.iter().any(|s| s.id == prev.id)
        {
            window.push(prev.clone());
        }
        self.frame_hover_songs = Some((cur.id.clone(), window));
    }

    fn event_now(&self) -> Instant {
        self.now.max(Instant::now())
    }

    pub fn tick_anim(&mut self) {
        let now = self.event_now();
        if self.bench_mode
            || now.saturating_duration_since(self.last_throb_step) >= Duration::from_millis(85)
        {
            self.anim_tick = self.anim_tick.wrapping_add(1);
            self.last_throb_step = now;
        }
        self.meter.step_ballistics(self.is_playing(), now);
        if self.status.state == PlayState::Playing && self.drag_mode != DragMode::Scrub {
            let elapsed = self.last_status_time.elapsed().as_secs_f64();
            let dur = self.effective_duration() as f64;
            let next = self.status.position + elapsed;
            self.display_position = if dur > 0.0 { next.min(dur) } else { next };
        }
        self.dirty = true;
    }

    fn reset_page_reveal(&mut self) {
        self.seen_items.clear();
        self.page_switch_at = self.event_now();
        self.page_switch_pending = true;
        let playbar_cid = self
            .status
            .song
            .as_ref()
            .and_then(|s| s.cover_art.as_deref());
        self.cover_revealed_at
            .retain(|k, _| Some(k.as_str()) == playbar_cid);
    }

    fn trigger_toggle_flash(&mut self, key: &'static str) {
        if !self.bench_mode {
            self.toggle_flash.insert(key, self.event_now());
        }
    }

    fn toggle_flash_alpha(&mut self, key: &'static str) -> f32 {
        if self.bench_mode {
            return 0.0;
        }
        let Some(&started) = self.toggle_flash.get(key) else {
            return 0.0;
        };
        let elapsed = self.now.saturating_duration_since(started).as_secs_f32();
        let alpha = (1.0 - elapsed / 0.14).clamp(0.0, 1.0);
        if alpha > 0.0 {
            self.visible_shimmers += 1;
        } else {
            self.toggle_flash.remove(key);
        }
        alpha
    }

    fn draw_toggle_flash_ring(
        &mut self,
        dl: &mut DrawList,
        pal: &Palette,
        rect: [f32; 4],
        radius: f32,
        key: &'static str,
        s: f32,
    ) {
        let alpha = self.toggle_flash_alpha(key);
        if alpha > 0.0 {
            let pad = (1.0 - alpha) * 3.0 * s;
            dl.rect_bordered(
                rect[0] - pad,
                rect[1] - pad,
                rect[2] + pad * 2.0,
                rect[3] + pad * 2.0,
                radius + pad * 0.5,
                0,
                1.5 * s,
                to_u32(with_alpha(pal.acc, alpha * 0.85)),
            );
        }
    }

    fn toggle_ascii_mode(&mut self) {
        self.meter.mode = self.meter.mode.toggle();
        self.trigger_toggle_flash("ascii");
        self.show_toast("ASCII", self.meter.mode.label());
        self.dirty = true;
    }

    fn item_reveal_progress(&mut self, key: u64, stagger_idx: usize, duration_secs: f32) -> f32 {
        if self.bench_mode {
            return 1.0;
        }
        let start = *self.seen_items.entry(key).or_insert_with(|| {
            let delay_ms = ((stagger_idx as u64) * 20).min(140);
            self.now + Duration::from_millis(delay_ms)
        });
        if self.now < start {
            self.visible_shimmers += 1;
            return 0.0;
        }
        let elapsed = self.now.saturating_duration_since(start).as_secs_f32();
        let p = (elapsed / duration_secs.max(0.01)).clamp(0.0, 1.0);
        if p < 1.0 {
            self.visible_shimmers += 1;
        }
        p
    }

    fn next_item_reveal(
        &mut self,
        key: u64,
        new_stagger: &mut usize,
        duration_secs: f32,
    ) -> f32 {
        let stagger = if !self.seen_items.contains_key(&key) {
            let idx = *new_stagger;
            *new_stagger += 1;
            idx
        } else {
            0
        };
        self.item_reveal_progress(key, stagger, duration_secs)
    }

    pub fn cursor_shape(&self) -> CursorShape {
        if self.active_layer() == InputLayer::Base {
            match self.drag_mode {
                DragMode::Scrub
                | DragMode::Volume
                | DragMode::MainScrollbar { .. }
                | DragMode::QueueScrollbar { .. } => return CursorShape::Grabbing,
                DragMode::None => {}
            }
        }
        self.hit_at(self.mouse_x, self.mouse_y)
            .map_or(CursorShape::Default, HitTarget::cursor_shape)
    }

    /// Triggers seamless infinite-scroll fetches when the viewport nears the
    /// bottom of `Albums`, `Search`, or `Home` (Explore Library).
    pub fn maybe_load_more(&mut self) -> Vec<UiAction> {
        if !self.connected || self.bench_mode {
            return Vec::new();
        }
        let near_bottom = (self.max_scroll_y - self.scroll_y) <= INFINITE_SCROLL_THRESHOLD;
        if !near_bottom {
            return Vec::new();
        }

        let mut actions = Vec::new();
        match self.page {
            Page::Albums if self.albums_loaded && self.albums_more && !self.albums_loading => {
                let offset = self.albums_fetch_offset;
                self.albums_loading = true;
                self.pending_albums
                    .push_back(AlbumsTarget::AlbumsAppend(self.albums_gen));
                actions.push(UiAction::FetchAlbums {
                    list: self.album_sort.wire_name(),
                    offset,
                    count: ALBUMS_PAGE_SIZE,
                    source: self.albums_source_filter.clone(),
                });
                self.dirty = true;
            }
            Page::Search => {
                let query = if !self.search_submitted.is_empty() {
                    self.search_submitted.as_str()
                } else {
                    self.search_query.as_str()
                };
                if !query.is_empty()
                    && !self.search_loading
                    && !self.search_loading_more
                    && (self.search_artists_more
                        || self.search_albums_more
                        || self.search_songs_more)
                {
                    let artist_count = if self.search_artists_more {
                        SEARCH_ARTIST_PAGE
                    } else {
                        0
                    };
                    let album_count = if self.search_albums_more {
                        SEARCH_ALBUM_PAGE
                    } else {
                        0
                    };
                    let song_count = if self.search_songs_more {
                        SEARCH_SONG_PAGE
                    } else {
                        0
                    };
                    self.search_loading_more = true;
                    self.pending_found.push_back(FoundTarget::SearchAppend {
                        epoch: self.search_gen,
                        artist_req: artist_count,
                        album_req: album_count,
                        song_req: song_count,
                    });
                    actions.push(UiAction::FetchSearchPage {
                        query: query.to_owned(),
                        artist_offset: self.search_artist_offset,
                        album_offset: self.search_album_offset,
                        song_offset: self.search_song_offset,
                        artist_count,
                        album_count,
                        song_count,
                        source: self.search_source_filter.clone(),
                    });
                    self.dirty = true;
                }
            }
            Page::Home
                if self.home_loaded && self.home_explore_more && !self.home_explore_loading =>
            {
                self.home_explore_loading = true;
                self.pending_albums
                    .push_back(AlbumsTarget::HomeExploreAppend(self.home_explore_gen));
                actions.push(UiAction::FetchAlbums {
                    list: "newest",
                    offset: self.home_explore_offset,
                    count: HOME_EXPLORE_PAGE_SIZE,
                    source: self.home_source_filter.clone(),
                });
                self.dirty = true;
            }
            _ => {}
        }
        actions
    }

    pub fn window_title(&self) -> String {
        if let Some(song) = &self.status.song {
            if !song.artist.is_empty() {
                return format!("{} — {} · velplay", song.title, song.artist);
            }
            return format!("{} · velplay", song.title);
        }
        if let Some(radio) = &self.status.radio {
            return format!("{} · velplay", radio.station);
        }
        "velplay".to_owned()
    }

    pub fn take_actions(&mut self) -> Vec<UiAction> {
        std::mem::take(&mut self.pending_actions)
    }

    pub fn set_connected(&mut self, connected: bool) {
        if self.connected == connected {
            return;
        }
        self.connected = connected;
        if connected {
            self.error_banner = None;
            self.hydrate_on_connect();
        } else {
            self.albums_loading = false;
            self.search_loading = false;
            self.search_loading_more = false;
            self.home_explore_loading = false;
            self.pending_albums.clear();
            self.pending_found.clear();
            self.pending_songs_target.clear();
        }
        self.dirty = true;
    }

    pub fn hydrate_on_connect(&mut self) {
        let caps = self.active_caps();
        self.pending_actions.push(UiAction::FetchProviders);
        if caps.browse_home {
            self.pending_actions.push(UiAction::FetchHome { source: None });
        }
        self.pending_actions.push(UiAction::FetchQueue);
        if caps.playlists {
            self.pending_actions.push(UiAction::FetchPlaylists);
        }
        self.fetch_current_page(true);
    }

    pub fn tick_playback(&mut self) {
        if self.status.state == PlayState::Playing && self.drag_mode != DragMode::Scrub {
            let elapsed = self.last_status_time.elapsed().as_secs_f64();
            let dur = self.effective_duration() as f64;
            let next = self.status.position + elapsed;
            self.display_position = if dur > 0.0 { next.min(dur) } else { next };
            self.dirty = true;
        }
    }

    fn effective_duration(&self) -> u64 {
        if self.status.duration > 0 {
            self.status.duration
        } else {
            self.status.song.as_ref().map_or(0, |s| s.duration)
        }
    }

    /// Populates realistic synthetic library data for `--bench <N>` mode (no daemon needed).
    pub fn populate_bench_data(&mut self) {
        self.bench_mode = true;
        self.connected = true;
        let artists = [
            "Boards of Canada",
            "Air",
            "Radiohead",
            "Nujabes",
            "Khruangbin",
            "Four Tet",
            "Floating Points",
            "Massive Attack",
            "Portishead",
            "Aphex Twin",
            "Brian Eno",
            "Tycho",
        ];
        let album_names = [
            "Music Has the Right to Children",
            "Moon Safari",
            "In Rainbows",
            "Modal Soul",
            "Con Todo El Mundo",
            "There Is Love in You",
            "Promises",
            "Mezzanine",
            "Dummy",
            "Selected Ambient Works",
            "Ambient 1: Music for Airports",
            "Dive",
        ];

        self.artists = artists
            .iter()
            .enumerate()
            .map(|(i, name)| Artist {
                id: format!("ar-{i}"),
                name: (*name).to_owned(),
                album_count: 4 + (i as u32 % 7),
                starred: i % 3 == 0,
                cover_art: Some(format!("ar-{i}")),
                source: None,
            })
            .collect();
        self.artists_loaded = true;

        let mut all_albums = Vec::with_capacity(64);
        for i in 0..64 {
            let ai = i % artists.len();
            all_albums.push(Album {
                id: format!("al-{i}"),
                name: format!("{} {}", album_names[ai], if i >= 12 { format!("Vol. {}", i / 12 + 1) } else { String::new() }).trim().to_owned(),
                artist: artists[ai].to_owned(),
                artist_id: Some(format!("ar-{ai}")),
                year: Some(1995 + (i as u32 % 29)),
                song_count: 9 + (i as u32 % 6),
                duration: 2400 + (i as u64 % 900),
                starred: i % 5 == 0,
                cover_art: Some(format!("al-{i}")),
                source: None,
            });
        }
        self.home = Home {
            recent: all_albums[0..8].to_vec(),
            newest: all_albums[8..16].to_vec(),
            frequent: all_albums[16..24].to_vec(),
            random: all_albums[24..32].to_vec(),
        };
        self.home_loaded = true;
        self.albums = all_albums;
        self.albums_loaded = true;
        self.albums_more = true;

        self.playlists = (0..6)
            .map(|i| Playlist {
                id: format!("pl-{i}"),
                name: match i {
                    0 => "Late Night Listening",
                    1 => "Focus & Analog",
                    2 => "Sunday Morning Vinyl",
                    3 => "Ambient Study",
                    4 => "Tokyo Rain",
                    _ => "Favorites Mix",
                }
                .to_owned(),
                song_count: 18 + i * 7,
                source: None,
            })
            .collect();
        self.playlists_loaded = true;

        let songs: Vec<Song> = (0..24)
            .map(|i| Song {
                id: format!("s-{i}"),
                title: format!("Track {:02} — Monolith Suite", i + 1),
                artist: artists[i % artists.len()].to_owned(),
                album: album_names[i % album_names.len()].to_owned(),
                track: Some((i + 1) as u32),
                disc_number: Some(1),
                duration: 195 + (i as u64 * 17) % 180,
                suffix: Some("flac".to_owned()),
                bit_rate: Some(980),
                sampling_rate: Some(96_000),
                bit_depth: Some(24),
                content_type: None,
                album_id: Some(format!("al-{}", i % 12)),
                artist_id: Some(format!("ar-{}", i % artists.len())),
                starred: i % 4 == 0,
                cover_art: Some(format!("al-{}", i % 12)),
                source: None,
            })
            .collect();
        self.starred = songs.clone();
        self.starred_loaded = true;
        self.queue_songs = songs.clone();
        self.queue_index = Some(2);
        self.status = Status {
            state: PlayState::Playing,
            song: Some(songs[2].clone()),
            radio: None,
            position: 94.0,
            duration: songs[2].duration,
            volume: 78,
            muted: false,
            repeat: Repeat::All,
            index: Some(2),
            length: songs.len(),
            mix: None,
            mix_loading: false,
            cover: None,
            authenticated: true,
            provider: None,
            profile_id: None,
            capabilities: BackendCapabilities::all(),
            omni_profiles: Vec::new(),
            error: None,
        };
        self.display_position = 94.0;
        self.last_playing_song_id = Some(songs[2].id.clone());
        self.meter.apply_sample(
            188,
            166,
            [118, 174, 214, 196, 154, 126, 94, 68],
            self.now,
        );
        self.page = Page::Albums;
        self.queue_open = true;
        self.dirty = true;
    }

    pub fn handle_response(&mut self, resp: Response, covers: Option<&mut CoverAtlas>) {
        match resp {
            Response::Ok { .. } => {
                if self.login_submitting {
                    self.login_submitting = false;
                    self.login_importing_browser = None;
                    self.login_open = false;
                    self.dir_picker_open = false;
                    self.login_dismissed = false;
                    self.login_error = None;
                    self.login_pass.clear();
                    self.status.authenticated = true;
                    self.error_banner = None;
                    if !self.login_hydrated_by_status {
                        self.clear_library_caches();
                        self.hydrate_on_connect();
                    }
                    self.login_hydrated_by_status = false;
                    self.show_toast("AUTH", "Signed in");
                    self.dirty = true;
                } else if self.login_hydrated_by_status {
                    self.login_hydrated_by_status = false;
                    self.login_pass.clear();
                }
            }
            Response::Error { message } => {
                self.albums_loading = false;
                self.search_loading = false;
                self.search_loading_more = false;
                self.home_explore_loading = false;
                if self.login_submitting {
                    self.login_submitting = false;
                    self.login_importing_browser = None;
                    self.login_hydrated_by_status = false;
                    let err_msg = if message.is_empty() {
                        "Sign in failed.".to_owned()
                    } else {
                        message
                    };
                    if !self.login_open {
                        self.error_banner = Some(err_msg.clone());
                    }
                    self.login_error = Some(err_msg);
                    self.dirty = true;
                } else if !message.is_empty() {
                    self.error_banner = Some(message);
                    self.dirty = true;
                }
            }
            Response::Status(st) => {
                let prev_authenticated = self.status.authenticated;
                let prev_id = self.status.song.as_ref().map(|s| s.id.clone());
                let new_id = st.song.as_ref().map(|s| s.id.clone());
                let queue_stale = st.length != self.queue_songs.len()
                    || st.index != self.queue_index
                    || prev_id != new_id;

                if new_id != self.last_playing_song_id {
                    self.last_playing_song_id = new_id.clone();
                    if new_id.is_some() && !self.bench_mode {
                        self.playbar_handshake_at = Some(self.event_now());
                        if let Some(cid) = st.song.as_ref().and_then(|s| s.cover_art.as_deref()) {
                            self.cover_revealed_at.remove(cid);
                        }
                    }
                }

                if let (Some(atlas), Some(cover_path), Some(song)) =
                    (covers, st.cover.as_ref(), st.song.as_ref())
                    && let Some(cid) = &song.cover_art
                    && atlas.needs_path(cid)
                {
                    atlas.submit_path(cid.clone(), cover_path.clone());
                }

                let canonical_provider = st
                    .provider
                    .as_deref()
                    .map(|raw| self.canonical_provider_id(raw));
                let last_canonical_provider = self
                    .last_provider
                    .as_deref()
                    .map(|raw| self.canonical_provider_id(raw));
                let switched_provider_kind = st.authenticated
                    && canonical_provider.is_some()
                    && canonical_provider != last_canonical_provider
                    && last_canonical_provider.is_some();
                let switched_profile = st.authenticated
                    && st.profile_id.is_some()
                    && st.profile_id != self.last_profile_id
                    && self.last_profile_id.is_some();
                let switched_provider = switched_provider_kind || switched_profile;
                let omni_members_changed = st.authenticated
                    && !switched_provider
                    && st.profile_id.as_deref() == Some("omni")
                    && self.status.profile_id.as_deref() == Some("omni")
                    && st.omni_profiles != self.status.omni_profiles;

                let was_submitting = self.login_submitting;
                if !st.authenticated && !self.login_dismissed && !self.login_open && !self.bench_mode
                {
                    self.reset_base_interaction();
                    self.login_open = true;
                } else if st.authenticated && (!prev_authenticated || switched_provider) {
                    self.login_open = false;
                    self.dir_picker_open = false;
                    self.login_dismissed = false;
                    self.login_submitting = false;
                    self.login_importing_browser = None;
                    self.login_error = None;
                    self.login_pass.clear();
                }

                if st.error != self.last_status_error {
                    if let Some(ref err) = st.error {
                        self.error_banner = Some(err.clone());
                    } else if self.last_status_error.is_some()
                        && self.error_banner == self.last_status_error
                    {
                        self.error_banner = None;
                    }
                    self.last_status_error = st.error.clone();
                }

                self.display_position = st.position;
                self.last_status_time = Instant::now();
                self.queue_index = st.index;
                self.status = *st;
                if let Some(pid) = canonical_provider {
                    self.active_provider_id = Some(pid.clone());
                    if !self.login_open
                        && let Some(idx) = self.find_provider_index(&pid)
                    {
                        self.selected_provider = idx;
                    }
                    if self.status.authenticated {
                        self.last_provider = Some(pid);
                    }
                }
                if let Some(ref prof_id) = self.status.profile_id {
                    self.active_profile_id = Some(prof_id.clone());
                    if self.status.authenticated {
                        self.last_profile_id = Some(prof_id.clone());
                    }
                } else if switched_provider_kind {
                    self.active_profile_id = None;
                    if self.status.authenticated {
                        self.last_profile_id = None;
                    }
                }
                if switched_provider {
                    self.clear_library_caches();
                    self.clear_source_filters();
                    self.page = match &self.page {
                        Page::AlbumDetail(_) => Page::Albums,
                        Page::ArtistDetail(_) => Page::Artists,
                        Page::PlaylistDetail { .. } => Page::Playlists,
                        other => other.clone(),
                    };
                    self.ensure_supported_page_inner(false);
                    if self.connected {
                        self.hydrate_on_connect();
                        if was_submitting {
                            self.login_hydrated_by_status = true;
                        }
                    }
                    let prov_label = self
                        .active_profile_label()
                        .or_else(|| self.active_provider_name())
                        .unwrap_or("backend")
                        .to_owned();
                    self.show_toast("SRC", &prov_label);
                } else if omni_members_changed {
                    self.prune_source_filters();
                    self.clear_library_caches();
                    self.ensure_supported_page_inner(false);
                    if self.connected {
                        self.hydrate_on_connect();
                    }
                } else {
                    self.prune_source_filters();
                    if !prev_authenticated
                        && self.status.authenticated
                        && was_submitting
                        && self.connected
                    {
                        self.hydrate_on_connect();
                        self.login_hydrated_by_status = true;
                    }
                    self.ensure_supported_page();
                }
                if !self.is_playing() {
                    self.meter.step_ballistics(false, self.event_now());
                }
                if queue_stale && self.connected && !switched_provider {
                    self.pending_actions.push(UiAction::FetchQueue);
                }
                self.dirty = true;
            }
            Response::Queue(q) => {
                self.queue_songs = q.songs;
                self.queue_index = q.index;
                self.status.repeat = q.repeat;
                self.status.mix = q.mix;
                self.dirty = true;
            }
            Response::UiQueue {
                songs,
                index,
                repeat,
                mix,
                position,
                state,
                volume,
                muted,
            } => {
                self.queue_songs = songs;
                self.queue_index = index;
                self.status.repeat = repeat;
                self.status.mix = mix;
                self.status.position = position;
                self.display_position = position;
                self.last_status_time = Instant::now();
                self.status.state = state;
                if !self.is_playing() {
                    self.meter.step_ballistics(false, self.event_now());
                }
                self.status.volume = volume;
                self.status.muted = muted;
                self.status.length = self.queue_songs.len();
                if let Some(idx) = index
                    && let Some(song) = self.queue_songs.get(idx)
                    && self.status.song.is_none()
                {
                    self.status.song = Some(song.clone());
                    self.status.duration = song.duration;
                }
                self.dirty = true;
            }
            Response::UiHome(home) => {
                self.home = home;
                self.home_loaded = true;
                self.dirty = true;
            }
            Response::UiArtists { artists } => {
                self.artists = artists;
                self.artists_loaded = true;
                self.dirty = true;
            }
            Response::UiAlbums { albums, more } => {
                match self.pending_albums.pop_front() {
                    Some(AlbumsTarget::AlbumsReplace(epoch)) => {
                        if epoch == self.albums_gen {
                            self.albums = albums;
                            self.albums_fetch_offset = ALBUMS_PAGE_SIZE;
                            self.albums_more = more;
                            self.albums_loaded = true;
                            self.albums_loading = false;
                        }
                    }
                    Some(AlbumsTarget::AlbumsAppend(epoch)) => {
                        if epoch == self.albums_gen {
                            self.albums_fetch_offset += ALBUMS_PAGE_SIZE;
                            let mut existing: HashSet<String> =
                                self.albums.iter().map(|a| a.id.clone()).collect();
                            for al in albums {
                                if existing.insert(al.id.clone()) {
                                    self.albums.push(al);
                                }
                            }
                            self.albums_more = more;
                            self.albums_loaded = true;
                            self.albums_loading = false;
                        }
                    }
                    Some(AlbumsTarget::HomeExploreAppend(epoch)) => {
                        if epoch == self.home_explore_gen {
                            let returned = albums.len();
                            self.home_explore_offset += HOME_EXPLORE_PAGE_SIZE;
                            let mut existing: HashSet<String> = self
                                .home_explore_albums
                                .iter()
                                .map(|a| a.id.clone())
                                .collect();
                            for al in albums {
                                if existing.insert(al.id.clone()) {
                                    self.home_explore_albums.push(al);
                                }
                            }
                            self.home_explore_more = more && returned > 0;
                            self.home_explore_loading = false;
                        }
                    }
                    None => {
                        self.albums_fetch_offset = albums.len();
                        self.albums = albums;
                        self.albums_more = more;
                        self.albums_loaded = true;
                        self.albums_loading = false;
                    }
                }
                self.dirty = true;
            }
            Response::UiAlbum { album, songs } => {
                self.album_detail = Some(AlbumDetailData { album, songs });
                self.dirty = true;
            }
            Response::UiArtist {
                artist,
                albums,
                about,
                top_songs,
            } => {
                self.artist_detail = Some(ArtistDetailData {
                    artist,
                    albums,
                    about,
                    top_songs,
                });
                self.dirty = true;
            }
            Response::UiPlaylists { playlists } | Response::Playlists { playlists } => {
                self.playlists = playlists;
                self.playlists_loaded = true;
                self.dirty = true;
            }
            Response::UiSongs { songs } => {
                match self.pending_songs_target.pop_front() {
                    Some(SongsTarget::Playlist(id)) => {
                        self.playlist_detail_id = Some(id);
                        self.playlist_detail_songs = songs;
                    }
                    Some(SongsTarget::Starred) => {
                        self.starred = songs;
                        self.starred_loaded = true;
                    }
                    None => {
                        if let Page::PlaylistDetail { id, .. } = &self.page {
                            self.playlist_detail_id = Some(id.clone());
                            self.playlist_detail_songs = songs;
                        } else {
                            self.starred = songs;
                            self.starred_loaded = true;
                        }
                    }
                }
                self.dirty = true;
            }
            Response::UiFound(found) | Response::Found(found) => {
                match self.pending_found.pop_front() {
                    Some(FoundTarget::SearchInitial {
                        epoch,
                        artist_req,
                        album_req,
                        song_req,
                    }) => {
                        if epoch == self.search_gen {
                            let n_ar = found.artists.len();
                            let n_al = found.albums.len();
                            let n_so = found.songs.len();
                            self.search_results = found;
                            self.search_artist_offset = n_ar;
                            self.search_album_offset = n_al;
                            self.search_song_offset = n_so;
                            self.search_artists_more = artist_req > 0 && n_ar >= artist_req;
                            self.search_albums_more = album_req > 0 && n_al >= album_req;
                            self.search_songs_more = song_req > 0 && n_so >= song_req;
                            self.search_loading = false;
                            self.search_loading_more = false;
                        }
                    }
                    Some(FoundTarget::SearchAppend {
                        epoch,
                        artist_req,
                        album_req,
                        song_req,
                    }) => {
                        if epoch == self.search_gen {
                            let n_ar = found.artists.len();
                            let n_al = found.albums.len();
                            let n_so = found.songs.len();
                            self.search_artist_offset += n_ar;
                            self.search_album_offset += n_al;
                            self.search_song_offset += n_so;

                            let mut ar_ids: HashSet<String> = self
                                .search_results
                                .artists
                                .iter()
                                .map(|a| a.id.clone())
                                .collect();
                            for ar in found.artists {
                                if ar_ids.insert(ar.id.clone()) {
                                    self.search_results.artists.push(ar);
                                }
                            }

                            let mut al_ids: HashSet<String> = self
                                .search_results
                                .albums
                                .iter()
                                .map(|a| a.id.clone())
                                .collect();
                            for al in found.albums {
                                if al_ids.insert(al.id.clone()) {
                                    self.search_results.albums.push(al);
                                }
                            }

                            let mut so_ids: HashSet<String> = self
                                .search_results
                                .songs
                                .iter()
                                .map(|s| s.id.clone())
                                .collect();
                            for so in found.songs {
                                if so_ids.insert(so.id.clone()) {
                                    self.search_results.songs.push(so);
                                }
                            }

                            if artist_req > 0 {
                                self.search_artists_more = n_ar >= artist_req;
                            }
                            if album_req > 0 {
                                self.search_albums_more = n_al >= album_req;
                            }
                            if song_req > 0 {
                                self.search_songs_more = n_so >= song_req;
                            }
                            self.search_loading_more = false;
                        }
                    }
                    None => {
                        self.search_results = found;
                        self.search_loading = false;
                        self.search_loading_more = false;
                    }
                }
                self.dirty = true;
            }
            Response::UiStations { stations } | Response::Stations { stations } => {
                self.stations = stations;
                self.stations_loaded = true;
                self.dirty = true;
            }
            Response::UiCover { id, path } => {
                if let Some(atlas) = covers {
                    if let Some(p) = path {
                        atlas.submit_path(id, p);
                    } else {
                        atlas.mark_failed(&id);
                    }
                }
            }
            Response::UiMeter { left, right, bands } => {
                let now = self.event_now();
                if self.is_playing() {
                    self.meter.apply_sample(left, right, bands, now);
                } else {
                    self.meter.step_ballistics(false, now);
                }
                self.dirty = true;
            }
            Response::UiProviders {
                providers,
                active,
                profiles,
                active_profile,
                browsers,
                omni_mode,
                omni_excluded,
            } => {
                let had_providers = !self.providers.is_empty();
                self.providers = providers;
                self.saved_profiles = profiles;
                self.active_profile_id = active_profile;
                self.omni_mode = omni_mode;
                self.omni_excluded = omni_excluded;
                self.detected_browsers = browsers;
                if self.status.authenticated
                    && self.last_profile_id.is_none()
                    && self.active_profile_id.is_some()
                {
                    self.last_profile_id = self.active_profile_id.clone();
                }
                if self.saved_profiles.is_empty() {
                    self.saved_profiles_scroll = 0.0;
                    self.saved_profiles_max_scroll = 0.0;
                }
                if let Some(lp) = self.last_provider.clone()
                    && let Some(idx) = self.find_provider_index(&lp)
                {
                    self.last_provider = Some(self.providers[idx].id.clone());
                }
                let resolved_active = active
                    .as_deref()
                    .or(self.status.provider.as_deref())
                    .map(|raw| self.canonical_provider_id(raw));
                self.active_provider_id = resolved_active.or(active);
                if (!self.login_open || !had_providers)
                    && let Some(id) = self
                        .active_provider_id
                        .as_deref()
                        .or(self.status.provider.as_deref())
                    && let Some(idx) = self.find_provider_index(id)
                {
                    self.selected_provider = idx;
                } else if self.selected_provider >= self.providers.len() {
                    self.selected_provider = 0;
                }
                if self.login_open {
                    self.prepopulate_local_paths_if_empty();
                }
                self.dirty = true;
            }
        }
    }

    pub fn handle_event(&mut self, ev: WaylandEvent) {
        match ev {
            WaylandEvent::Resize {
                width,
                height,
                scale,
            } => {
                self.width = width.max(1);
                self.height = height.max(1);
                self.scale = scale.max(0.5);
                self.dirty = true;
            }
            WaylandEvent::Close => {
                self.quit = true;
            }
            WaylandEvent::Frame => {
                self.dirty = true;
            }
            WaylandEvent::PointerMove { x, y } => {
                self.mouse_x = x;
                self.mouse_y = y;
                match self.active_layer() {
                    InputLayer::Base => match self.drag_mode {
                        DragMode::Scrub => self.scrub_at(x, false),
                        DragMode::Volume => self.volume_at(x, false),
                        DragMode::MainScrollbar { grab_offset } => {
                            self.scroll_main_from_thumb(y, grab_offset);
                        }
                        DragMode::QueueScrollbar { grab_offset } => {
                            self.scroll_queue_from_thumb(y, grab_offset);
                        }
                        DragMode::None => {}
                    },
                    InputLayer::CommandBar => {
                        self.drag_mode = DragMode::None;
                        self.cmdbar_hovered_row = self
                            .cmdbar_layout
                            .row_rects
                            .iter()
                            .find(|(rect, _)| hit(*rect, x, y))
                            .map(|(_, idx)| *idx);
                    }
                    _ => {
                        self.drag_mode = DragMode::None;
                    }
                }
                self.dirty = true;
            }
            WaylandEvent::PointerLeave => {
                self.mouse_x = -1.0;
                self.mouse_y = -1.0;
                self.cmdbar_hovered_row = None;
                if self.active_layer() == InputLayer::Base && self.drag_mode == DragMode::Scrub {
                    let sec = self.display_position;
                    self.pending_actions.push(UiAction::Seek(sec));
                    self.mark_seek_buffer(sec);
                }
                self.drag_mode = DragMode::None;
                self.dirty = true;
            }
            WaylandEvent::PointerButton {
                button,
                pressed,
                x,
                y,
            } => {
                if button != BTN_LEFT {
                    return;
                }
                self.mouse_x = x;
                self.mouse_y = y;
                if pressed {
                    self.toast = None;
                    self.handle_left_press(x, y);
                } else {
                    if self.active_layer() == InputLayer::Base {
                        match self.drag_mode {
                            DragMode::Scrub => {
                                self.scrub_at(x, true);
                            }
                            DragMode::Volume => {
                                self.volume_at(x, true);
                            }
                            DragMode::MainScrollbar { .. }
                            | DragMode::QueueScrollbar { .. }
                            | DragMode::None => {}
                        }
                    }
                    self.drag_mode = DragMode::None;
                }
                self.dirty = true;
            }
            WaylandEvent::PointerScroll { dy, .. } => match self.active_layer() {
                InputLayer::Base => {
                    let delta = dy * 4.0;
                    if self.queue_open && hit(self.queue_rect, self.mouse_x, self.mouse_y) {
                        self.queue_scroll_y =
                            (self.queue_scroll_y + delta).clamp(0.0, self.queue_max_scroll_y);
                    } else {
                        self.scroll_y = (self.scroll_y + delta).clamp(0.0, self.max_scroll_y);
                    }
                    self.dirty = true;
                }
                InputLayer::DirPicker => {
                    let delta = dy * 4.0;
                    self.dir_picker_scroll =
                        (self.dir_picker_scroll + delta).clamp(0.0, self.dir_picker_max_scroll);
                    self.dirty = true;
                }
                InputLayer::LoginModal => {
                    let delta = dy * 4.0;
                    let can_scroll_saved = self.saved_profiles_max_scroll > 0.0;
                    let can_scroll_paths = self.selected_auth_kind() == AuthKind::LocalPath
                        && self.login_paths_max_scroll > 0.0;
                    if can_scroll_saved
                        && (!can_scroll_paths
                            || hit(self.saved_profiles_rect, self.mouse_x, self.mouse_y))
                    {
                        self.saved_profiles_scroll = (self.saved_profiles_scroll + delta)
                            .clamp(0.0, self.saved_profiles_max_scroll);
                        self.dirty = true;
                    } else if can_scroll_paths {
                        self.login_paths_scroll = (self.login_paths_scroll + delta)
                            .clamp(0.0, self.login_paths_max_scroll);
                        self.dirty = true;
                    }
                }
                InputLayer::CommandBar => {
                    if let Some(dr) = self.cmdbar_layout.drawer_rect
                        && hit(dr, self.mouse_x, self.mouse_y)
                    {
                        self.cmdbar
                            .scroll_suggestions(if dy > 0.0 { 1 } else { -1 });
                        self.dirty = true;
                    }
                }
                InputLayer::CommandPalette => {}
            },
            WaylandEvent::Key {
                keycode,
                pressed,
                modifiers,
                text,
            } => {
                if !pressed {
                    return;
                }
                self.toast = None;
                self.handle_key(keycode, modifiers, text);
            }
            WaylandEvent::KeyboardLeave => {
                self.set_focused(false);
            }
        }
    }

    fn handle_left_press(&mut self, x: f32, y: f32) {
        if self.active_layer() == InputLayer::CommandBar {
            if let Some((_, idx)) = self
                .cmdbar_layout
                .row_rects
                .iter()
                .find(|(rect, _)| hit(*rect, x, y))
                .copied()
            {
                if let Some(cmd) = self.cmdbar.select_and_submit(idx) {
                    self.cmdbar_active = false;
                    self.cmdbar_hovered_row = None;
                    self.execute_cmdbar_command(&cmd);
                }
                return;
            }
            let in_bar = hit(self.cmdbar_layout.bar_rect, x, y);
            let in_drawer = self
                .cmdbar_layout
                .drawer_rect
                .is_some_and(|r| hit(r, x, y));
            if !in_bar && !in_drawer {
                self.cmdbar_active = false;
                self.cmdbar_hovered_row = None;
            }
            return;
        }
        if self.active_layer() == InputLayer::Base && hit(self.cmdbar_layout.bar_rect, x, y) {
            self.open_cmdbar("");
            return;
        }

        let hit_target = self.hit_at(x, y).cloned();

        if !matches!(hit_target, Some(HitTarget::SearchInput)) {
            self.search_focused = false;
        }

        let Some(target) = hit_target else {
            return;
        };

        match target {
            HitTarget::Nav(idx) => self.switch_nav(idx),
            HitTarget::SearchInput => {
                self.search_focused = true;
            }
            HitTarget::ToggleQueue => self.toggle_queue(),
            HitTarget::CycleTheme => {
                self.theme = self.theme.next();
                self.pending_actions.push(UiAction::SaveTheme(self.theme));
                self.show_toast("THEME", self.theme.name());
            }
            HitTarget::OpenAlbum(id) => self.open_album(id),
            HitTarget::OpenArtist(id) => self.open_artist(id),
            HitTarget::OpenPlaylist { id, name } => self.open_playlist(id, name),
            HitTarget::SelectAlbumSort(sort) => {
                if self.album_sort != sort {
                    self.album_sort = sort;
                    self.albums.clear();
                    self.albums_loaded = false;
                    self.albums_more = false;
                    self.albums_fetch_offset = 0;
                    self.scroll_y = 0.0;
                    self.reset_page_reveal();
                    self.fetch_albums(false);
                }
            }
            HitTarget::SelectSourceFilter(seam, next_source) => {
                match seam {
                    SourceFilterSeam::Home => {
                        if self.home_source_filter != next_source {
                            self.home_source_filter = next_source;
                            self.scroll_y = 0.0;
                            self.selected_idx = 0;
                            self.home_explore_albums.clear();
                            self.home_explore_offset = 0;
                            self.home_explore_more = true;
                            self.home_explore_loading = false;
                            self.home_explore_gen = self.home_explore_gen.wrapping_add(1);
                            self.reset_page_reveal();
                            if self.connected && !self.bench_mode && self.home_loaded {
                                self.home_explore_loading = true;
                                self.pending_albums.push_back(
                                    AlbumsTarget::HomeExploreAppend(self.home_explore_gen),
                                );
                                self.pending_actions.push(UiAction::FetchAlbums {
                                    list: "newest",
                                    offset: 0,
                                    count: HOME_EXPLORE_PAGE_SIZE,
                                    source: self.home_source_filter.clone(),
                                });
                            }
                        }
                    }
                    SourceFilterSeam::Albums => {
                        if self.albums_source_filter != next_source {
                            self.albums_source_filter = next_source;
                            self.albums.clear();
                            self.albums_loaded = false;
                            self.albums_more = false;
                            self.albums_fetch_offset = 0;
                            self.scroll_y = 0.0;
                            self.selected_idx = 0;
                            self.reset_page_reveal();
                            self.fetch_albums(false);
                        }
                    }
                    SourceFilterSeam::Artists => {
                        if self.artists_source_filter != next_source {
                            self.artists_source_filter = next_source;
                            self.scroll_y = 0.0;
                            self.selected_idx = 0;
                            self.reset_page_reveal();
                        }
                    }
                    SourceFilterSeam::Starred => {
                        if self.starred_source_filter != next_source {
                            self.starred_source_filter = next_source;
                            self.scroll_y = 0.0;
                            self.selected_idx = 0;
                            self.reset_page_reveal();
                        }
                    }
                    SourceFilterSeam::Playlists => {
                        if self.playlists_source_filter != next_source {
                            self.playlists_source_filter = next_source;
                            self.scroll_y = 0.0;
                            self.selected_idx = 0;
                            self.reset_page_reveal();
                        }
                    }
                    SourceFilterSeam::Radio => {
                        if self.radio_source_filter != next_source {
                            self.radio_source_filter = next_source;
                            self.scroll_y = 0.0;
                            self.selected_idx = 0;
                            self.reset_page_reveal();
                        }
                    }
                    SourceFilterSeam::Search => {
                        if self.search_source_filter != next_source {
                            self.search_source_filter = next_source;
                            self.scroll_y = 0.0;
                            self.selected_idx = 0;
                            let q = if !self.search_submitted.is_empty() {
                                self.search_submitted.clone()
                            } else {
                                self.search_query.trim().to_owned()
                            };
                            if !q.is_empty() {
                                self.submit_search(q);
                            } else {
                                self.search_gen = self.search_gen.wrapping_add(1);
                                self.reset_page_reveal();
                            }
                        }
                    }
                }
            }
            HitTarget::GoBack => self.go_back(),
            HitTarget::PlayAlbum { id, start, shuffle } => {
                self.pending_actions
                    .push(UiAction::PlayAlbum { id, start, shuffle });
            }
            HitTarget::PlayPlaylist { id, start, shuffle } => {
                self.pending_actions
                    .push(UiAction::PlayPlaylist { id, start, shuffle });
            }
            HitTarget::PlayStarred { start, shuffle } => {
                if let Some(ref filter) = self.starred_source_filter {
                    let mut filtered: Vec<Song> = self
                        .starred
                        .iter()
                        .filter(|s| Self::matches_source_filter(s.source.as_deref(), Some(filter)))
                        .cloned()
                        .collect();
                    if !filtered.is_empty() {
                        let play_start = if shuffle {
                            let mut seed = self
                                .event_now()
                                .saturating_duration_since(self.boot_time)
                                .as_nanos() as u64
                                ^ (filtered.len() as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15);
                            for i in (1..filtered.len()).rev() {
                                seed = mix_u64(seed.wrapping_add(i as u64));
                                let j = (seed as usize) % (i + 1);
                                filtered.swap(i, j);
                            }
                            0
                        } else {
                            start.min(filtered.len() - 1)
                        };
                        self.pending_actions.push(UiAction::PlaySongList {
                            songs: filtered,
                            start: play_start,
                        });
                    }
                } else {
                    self.pending_actions
                        .push(UiAction::PlayStarred { start, shuffle });
                }
            }
            HitTarget::PlayStation(id) => {
                self.pending_actions.push(UiAction::PlayStation(id));
            }
            HitTarget::PlayArtistTopSong(idx) => {
                if let Some(detail) = &self.artist_detail
                    && !detail.top_songs.is_empty()
                {
                    self.pending_actions.push(UiAction::PlaySongList {
                        songs: detail.top_songs.clone(),
                        start: idx,
                    });
                }
            }
            HitTarget::PlaySearchSong(idx) => {
                if !self.search_results.songs.is_empty() {
                    self.pending_actions.push(UiAction::PlaySongList {
                        songs: self.search_results.songs.clone(),
                        start: idx,
                    });
                }
            }
            HitTarget::EnqueueSong { song, next } => {
                let title = song.title.clone();
                self.pending_actions.push(UiAction::EnqueueSongs {
                    songs: vec![*song],
                    next,
                });
                self.show_toast(if next { "+NEXT" } else { "+QUEUE" }, &title);
            }
            HitTarget::EnqueueAlbum(id) => {
                self.pending_actions
                    .push(UiAction::EnqueueAlbum { id, next: false });
                self.show_toast("+QUEUE", "Album added");
            }
            HitTarget::EnqueuePlaylist(id) => {
                self.pending_actions
                    .push(UiAction::EnqueuePlaylist { id, next: false });
                self.show_toast("+QUEUE", "Playlist added");
            }
            HitTarget::StarItem { kind, id, on } => {
                if !self.active_caps().starred {
                    return;
                }
                self.apply_local_star(kind, &id, on);
                self.pending_actions.push(UiAction::Star { kind, id, on });
            }
            HitTarget::QueueJump(idx) => {
                self.pending_actions.push(UiAction::Jump(idx));
            }
            HitTarget::QueueRemove(idx) => {
                self.pending_actions.push(UiAction::QueueRemove(idx));
            }
            HitTarget::QueueClear => {
                self.pending_actions.push(UiAction::ClearQueue);
            }
            HitTarget::ToggleMix => {
                if !self.active_caps().similar_mix {
                    return;
                }
                self.trigger_toggle_flash("mix");
                self.pending_actions.push(UiAction::ToggleMix);
                self.show_toast(
                    "MIX",
                    if self.status.mix.is_some() {
                        "Endless mix off"
                    } else {
                        "Endless mix on"
                    },
                );
            }
            HitTarget::MainScrollbar => {
                if let Some(sb) = self.main_scrollbar {
                    if y >= sb.thumb_y && y <= sb.thumb_y + sb.thumb_h {
                        self.drag_mode = DragMode::MainScrollbar {
                            grab_offset: y - sb.thumb_y,
                        };
                    } else {
                        let grab_offset = sb.thumb_h * 0.5;
                        self.drag_mode = DragMode::MainScrollbar { grab_offset };
                        self.scroll_main_from_thumb(y, grab_offset);
                    }
                }
            }
            HitTarget::QueueScrollbar => {
                if let Some(sb) = self.queue_scrollbar {
                    if y >= sb.thumb_y && y <= sb.thumb_y + sb.thumb_h {
                        self.drag_mode = DragMode::QueueScrollbar {
                            grab_offset: y - sb.thumb_y,
                        };
                    } else {
                        let grab_offset = sb.thumb_h * 0.5;
                        self.drag_mode = DragMode::QueueScrollbar { grab_offset };
                        self.scroll_queue_from_thumb(y, grab_offset);
                    }
                }
            }
            HitTarget::PlayToggle => self.pending_actions.push(UiAction::Toggle),
            HitTarget::PlayPrev => self.pending_actions.push(UiAction::Prev),
            HitTarget::PlayNext => self.pending_actions.push(UiAction::Next),
            HitTarget::PlayShuffle => {
                self.trigger_toggle_flash("shuf");
                self.pending_actions.push(UiAction::Shuffle);
            }
            HitTarget::PlayRepeat => {
                self.trigger_toggle_flash("rep");
                self.pending_actions.push(UiAction::Repeat);
            }
            HitTarget::PlayMute => {
                self.trigger_toggle_flash("mute");
                self.pending_actions.push(UiAction::Mute);
            }
            HitTarget::PlayStarCurrent => self.star_current_song(),
            HitTarget::ScrubBar => {
                self.drag_mode = DragMode::Scrub;
                self.scrub_at(x, true);
            }
            HitTarget::VolumeBar => {
                self.drag_mode = DragMode::Volume;
                self.volume_at(x, true);
            }
            HitTarget::RetryConnect => {
                self.pending_actions.push(UiAction::Reconnect);
            }
            HitTarget::DismissError => {
                self.error_banner = None;
            }
            HitTarget::OpenLogin => {
                self.open_login_modal();
            }
            HitTarget::CloseLogin | HitTarget::LoginBackdrop => {
                self.login_open = false;
                self.dir_picker_open = false;
                self.login_dismissed = true;
                self.login_importing_browser = None;
                self.login_error = None;
            }
            HitTarget::LoginCard | HitTarget::DirPickerCard | HitTarget::PaletteCard => {}
            HitTarget::LoginField(idx) => {
                let n = self.selected_login_field_specs().len();
                if n > 0 {
                    self.login_field = idx.min((n - 1) as u8);
                }
            }
            HitTarget::SelectProvider(idx) => {
                if idx < self.providers.len() {
                    self.selected_provider = idx;
                    self.login_field = 0;
                    self.login_error = None;
                    self.login_importing_browser = None;
                    self.dir_picker_open = false;
                    self.prepopulate_local_paths_if_empty();
                }
            }
            HitTarget::SwitchOmni => {
                if self.is_omni_active() {
                    self.login_open = false;
                    self.dir_picker_open = false;
                    self.login_dismissed = false;
                    self.login_importing_browser = None;
                    self.login_error = None;
                } else if !self.login_submitting {
                    self.login_submitting = true;
                    self.login_importing_browser = None;
                    self.login_error = None;
                    self.login_hydrated_by_status = false;
                    self.pending_actions
                        .push(UiAction::SwitchProfile("omni".to_owned()));
                }
            }
            HitTarget::SwitchProfile(idx) => {
                if let Some(prof) = self.saved_profiles.get(idx).cloned() {
                    if self.is_profile_active(&prof.id) {
                        self.login_open = false;
                        self.dir_picker_open = false;
                        self.login_dismissed = false;
                        self.login_importing_browser = None;
                        self.login_error = None;
                    } else if !self.login_submitting {
                        self.login_submitting = true;
                        self.login_importing_browser = None;
                        self.login_error = None;
                        self.login_hydrated_by_status = false;
                        self.pending_actions.push(UiAction::SwitchProfile(prof.id));
                    }
                }
            }
            HitTarget::ToggleOmniProfile(idx) => {
                if let Some(prof) = self.saved_profiles.get(idx).cloned() {
                    let was_excluded = self.omni_excluded.iter().any(|id| id == &prof.id);
                    let enabled = was_excluded;
                    if enabled {
                        self.omni_excluded.retain(|id| id != &prof.id);
                    } else if !self.omni_excluded.iter().any(|id| id == &prof.id) {
                        self.omni_excluded.push(prof.id.clone());
                    }
                    self.pending_actions.push(UiAction::SetOmniProfile {
                        id: prof.id,
                        enabled,
                    });
                    let msg = if enabled {
                        format!("Included {}", prof.label)
                    } else {
                        format!("Excluded {}", prof.label)
                    };
                    self.show_toast("OMNI", &msg);
                }
            }
            HitTarget::ForgetProfile(idx) => {
                if idx < self.saved_profiles.len() {
                    let prof = self.saved_profiles.remove(idx);
                    if self.active_profile_id.as_deref() == Some(prof.id.as_str()) {
                        self.active_profile_id = None;
                    }
                    self.pending_actions.push(UiAction::ForgetProfile(prof.id));
                    self.show_toast("AUTH", &format!("Removed {}", prof.label));
                }
            }
            HitTarget::ToggleLoginPass => {
                self.login_show_pass = !self.login_show_pass;
            }
            HitTarget::SubmitLogin => {
                self.try_submit_login();
            }
            HitTarget::ImportBrowserCookies(idx) => {
                if !self.login_submitting
                    && let Some(browser) = self.detected_browsers.get(idx).cloned()
                {
                    self.login_submitting = true;
                    self.login_error = None;
                    self.login_hydrated_by_status = false;
                    self.login_importing_browser = Some(browser.name);
                    self.pending_actions.push(UiAction::Login {
                        provider: Some("ytmusic".to_owned()),
                        url: String::new(),
                        paths: Vec::new(),
                        username: String::new(),
                        password: String::new(),
                        browser: Some(browser.id),
                        remember: true,
                    });
                }
            }
            HitTarget::OpenDirPicker => {
                self.open_dir_picker();
            }
            HitTarget::AddLocalPath => {
                let raw = self.login_url.trim().to_owned();
                if raw.is_empty() {
                    self.login_error = Some("Enter a directory path to add.".to_owned());
                    self.login_field = 0;
                } else {
                    self.add_local_paths_from_str(&raw);
                    self.login_url.clear();
                    self.login_error = None;
                }
            }
            HitTarget::RemoveLocalPath(idx) => {
                if idx < self.login_paths.len() {
                    self.login_paths.remove(idx);
                    self.login_error = None;
                }
            }
            HitTarget::DirPickerBackdrop | HitTarget::CloseDirPicker => {
                self.dir_picker_open = false;
            }
            HitTarget::DirPickerUp => {
                if let Some(parent) = self.dir_picker_cwd.parent().map(Path::to_path_buf)
                    && parent != self.dir_picker_cwd
                {
                    self.navigate_dir_picker(parent);
                }
            }
            HitTarget::DirPickerHome => {
                let target = dirs::home_dir().unwrap_or_else(|| PathBuf::from("/"));
                self.navigate_dir_picker(target);
            }
            HitTarget::DirPickerRoot => {
                self.navigate_dir_picker(PathBuf::from("/"));
            }
            HitTarget::DirPickerToggleHidden => {
                self.dir_picker_show_hidden = !self.dir_picker_show_hidden;
                self.refresh_dir_picker_entries();
            }
            HitTarget::DirPickerEnter(idx) => {
                if let Some(entry) = self.dir_picker_entries.get(idx) {
                    let next = entry.path.clone();
                    self.navigate_dir_picker(next);
                }
            }
            HitTarget::DirPickerTogglePath(idx) => {
                if let Some(entry) = self.dir_picker_entries.get(idx) {
                    let path = entry.path.clone();
                    self.dir_picker_selected = idx;
                    self.toggle_local_path(&path);
                }
            }
            HitTarget::DirPickerAddCurrent => {
                let cwd = self.dir_picker_cwd.clone();
                self.toggle_local_path(&cwd);
            }
            HitTarget::PaletteBackdrop => {
                self.palette_open = false;
            }
            HitTarget::PaletteItem(idx) => {
                self.execute_palette_item(idx);
            }
            HitTarget::ToggleAsciiMode => {
                self.toggle_ascii_mode();
            }
        }
    }

    fn handle_key(&mut self, keycode: u32, modifiers: Modifiers, text: Option<char>) {
        let ctrl = modifiers.ctrl;
        // Ctrl+Q / Ctrl+W always exits cleanly.
        if ctrl && (keycode == KEY_Q || keycode == KEY_W) {
            self.quit = true;
            return;
        }
        match self.active_layer() {
            InputLayer::DirPicker => {
                self.handle_dir_picker_key(keycode, modifiers, text);
                self.dirty = true;
                return;
            }
            InputLayer::LoginModal => {
                self.handle_login_key(keycode, modifiers, text);
                self.dirty = true;
                return;
            }
            InputLayer::CommandPalette => {
                self.handle_palette_key(keycode, modifiers, text);
                self.dirty = true;
                return;
            }
            InputLayer::CommandBar => {
                self.handle_cmdbar_key(keycode, modifiers, text);
                return;
            }
            InputLayer::Base => {}
        }
        // Ctrl+K opens Terminal Command Palette from anywhere.
        if ctrl && keycode == KEY_K {
            self.open_palette("");
            return;
        }
        // Ctrl+F focuses sidebar Search from anywhere (when search is supported).
        if ctrl && keycode == KEY_F {
            if self.active_caps().search {
                self.search_focused = true;
                self.dirty = true;
            }
            return;
        }

        if self.search_focused {
            match keycode {
                KEY_ESC => {
                    self.search_focused = false;
                }
                KEY_BACKSPACE => {
                    self.search_query.pop();
                }
                KEY_ENTER | KEY_KPENTER => {
                    let q = self.search_query.trim().to_owned();
                    self.search_focused = false;
                    if !q.is_empty() {
                        self.submit_search(q);
                    }
                }
                _ => {
                    if let Some(ch) = text
                        && self.search_query.len() < 120
                    {
                        self.search_query.push(ch);
                    }
                }
            }
            self.dirty = true;
            return;
        }

        // ':' opens the docked Vim Ex-command bar (`vellum::cmdbar::CommandBar`).
        if !ctrl && !modifiers.alt && text == Some(':') {
            self.open_cmdbar("");
            return;
        }

        match keycode {
            KEY_ESC => {
                self.quit = true;
            }
            KEY_SPACE => {
                self.pending_actions.push(UiAction::Toggle);
            }
            KEY_1..=KEY_6 => {
                self.switch_nav((keycode - KEY_1) as usize);
            }
            KEY_SLASH => {
                if self.active_caps().search {
                    self.search_focused = true;
                }
            }
            KEY_T => {
                self.theme = self.theme.next();
                self.pending_actions.push(UiAction::SaveTheme(self.theme));
                self.show_toast("THEME", self.theme.name());
            }
            KEY_Q => {
                self.toggle_queue();
            }
            KEY_S => {
                self.star_current_song();
            }
            KEY_M => {
                self.trigger_toggle_flash("mute");
                self.pending_actions.push(UiAction::Mute);
            }
            KEY_R => {
                self.trigger_toggle_flash("rep");
                self.pending_actions.push(UiAction::Repeat);
            }
            KEY_Z => {
                self.trigger_toggle_flash("shuf");
                self.pending_actions.push(UiAction::Shuffle);
            }
            KEY_LEFT if ctrl => {
                self.pending_actions.push(UiAction::Prev);
            }
            KEY_RIGHT if ctrl => {
                self.pending_actions.push(UiAction::Next);
            }
            KEY_LEFTBRACE => {
                self.pending_actions.push(UiAction::Prev);
            }
            KEY_RIGHTBRACE => {
                self.pending_actions.push(UiAction::Next);
            }
            KEY_LEFT => {
                let target = (self.display_position - 10.0).max(0.0);
                self.display_position = target;
                self.status.position = target;
                self.last_status_time = Instant::now();
                self.pending_actions.push(UiAction::Seek(target));
                self.mark_seek_buffer(target);
            }
            KEY_RIGHT => {
                let dur = self.effective_duration() as f64;
                let mut target = self.display_position + 10.0;
                if dur > 0.0 {
                    target = target.min(dur);
                }
                self.display_position = target;
                self.status.position = target;
                self.last_status_time = Instant::now();
                self.pending_actions.push(UiAction::Seek(target));
                self.mark_seek_buffer(target);
            }
            KEY_EQUAL | KEY_KPPLUS => {
                self.status.volume = self.status.volume.saturating_add(5).min(100);
                self.pending_actions.push(UiAction::VolumeRelative(5));
            }
            KEY_MINUS | KEY_KPMINUS => {
                self.status.volume = self.status.volume.saturating_sub(5);
                self.pending_actions.push(UiAction::VolumeRelative(-5));
            }
            KEY_DOWN | KEY_J => {
                let count = self.selectable_count();
                if count > 0 {
                    self.selected_idx = (self.selected_idx + 1).min(count - 1);
                }
                self.scroll_y = (self.scroll_y + 48.0).clamp(0.0, self.max_scroll_y);
            }
            KEY_UP | KEY_K => {
                self.selected_idx = self.selected_idx.saturating_sub(1);
                self.scroll_y = (self.scroll_y - 48.0).clamp(0.0, self.max_scroll_y);
            }
            KEY_PAGEDOWN => {
                let step = (self.main_rect[3] / self.scale.max(0.5) * 0.8).max(200.0);
                self.scroll_y = (self.scroll_y + step).clamp(0.0, self.max_scroll_y);
            }
            KEY_PAGEUP => {
                let step = (self.main_rect[3] / self.scale.max(0.5) * 0.8).max(200.0);
                self.scroll_y = (self.scroll_y - step).clamp(0.0, self.max_scroll_y);
            }
            KEY_ENTER | KEY_KPENTER => {
                self.activate_selected();
            }
            KEY_BACKSPACE => {
                self.go_back();
            }
            _ => return,
        }
        self.dirty = true;
    }

    fn selectable_count(&self) -> usize {
        match &self.page {
            Page::Home => {
                let f = self.home_source_filter.as_deref();
                self.home
                    .recent
                    .iter()
                    .chain(self.home.newest.iter())
                    .chain(self.home.frequent.iter())
                    .chain(self.home.random.iter())
                    .chain(self.home_explore_albums.iter())
                    .filter(|a| Self::matches_source_filter(a.source.as_deref(), f))
                    .count()
            }
            Page::Artists => {
                let f = self.artists_source_filter.as_deref();
                self.artists
                    .iter()
                    .filter(|a| Self::matches_source_filter(a.source.as_deref(), f))
                    .count()
            }
            Page::Albums => self.albums.len(),
            Page::Starred => {
                let f = self.starred_source_filter.as_deref();
                self.starred
                    .iter()
                    .filter(|s| Self::matches_source_filter(s.source.as_deref(), f))
                    .count()
            }
            Page::Radio => {
                let f = self.radio_source_filter.as_deref();
                self.stations
                    .iter()
                    .filter(|st| Self::matches_source_filter(st.source.as_deref(), f))
                    .count()
            }
            Page::Playlists => {
                let f = self.playlists_source_filter.as_deref();
                self.playlists
                    .iter()
                    .filter(|p| Self::matches_source_filter(p.source.as_deref(), f))
                    .count()
            }
            Page::AlbumDetail(_) => self.album_detail.as_ref().map_or(0, |d| d.songs.len()),
            Page::ArtistDetail(_) => self
                .artist_detail
                .as_ref()
                .map_or(0, |d| d.top_songs.len() + d.albums.len()),
            Page::PlaylistDetail { .. } => self.playlist_detail_songs.len(),
            Page::Search => {
                self.search_results.artists.len()
                    + self.search_results.albums.len()
                    + self.search_results.songs.len()
            }
        }
    }

    fn activate_selected(&mut self) {
        let idx = self.selected_idx;
        match self.page.clone() {
            Page::Artists => {
                let f = self.artists_source_filter.as_deref();
                if let Some(a) = self
                    .artists
                    .iter()
                    .filter(|a| Self::matches_source_filter(a.source.as_deref(), f))
                    .nth(idx)
                {
                    let id = a.id.clone();
                    self.open_artist(id);
                }
            }
            Page::Albums => {
                if let Some(al) = self.albums.get(idx) {
                    let id = al.id.clone();
                    self.open_album(id);
                }
            }
            Page::Home => {
                let f = self.home_source_filter.as_deref();
                let id = self
                    .home
                    .recent
                    .iter()
                    .chain(self.home.newest.iter())
                    .chain(self.home.frequent.iter())
                    .chain(self.home.random.iter())
                    .chain(self.home_explore_albums.iter())
                    .filter(|a| Self::matches_source_filter(a.source.as_deref(), f))
                    .nth(idx)
                    .map(|a| a.id.clone());
                if let Some(id) = id {
                    self.open_album(id);
                }
            }
            Page::Starred => {
                if let Some(ref f) = self.starred_source_filter {
                    let filtered: Vec<Song> = self
                        .starred
                        .iter()
                        .filter(|s| Self::matches_source_filter(s.source.as_deref(), Some(f)))
                        .cloned()
                        .collect();
                    if idx < filtered.len() {
                        self.pending_actions.push(UiAction::PlaySongList {
                            songs: filtered,
                            start: idx,
                        });
                    }
                } else if idx < self.starred.len() {
                    self.pending_actions.push(UiAction::PlayStarred {
                        start: idx,
                        shuffle: false,
                    });
                }
            }
            Page::Radio => {
                let f = self.radio_source_filter.as_deref();
                if let Some(st) = self
                    .stations
                    .iter()
                    .filter(|st| Self::matches_source_filter(st.source.as_deref(), f))
                    .nth(idx)
                {
                    self.pending_actions
                        .push(UiAction::PlayStation(st.id.clone()));
                }
            }
            Page::Playlists => {
                let f = self.playlists_source_filter.as_deref();
                if let Some(pl) = self
                    .playlists
                    .iter()
                    .filter(|p| Self::matches_source_filter(p.source.as_deref(), f))
                    .nth(idx)
                {
                    let (id, name) = (pl.id.clone(), pl.name.clone());
                    self.open_playlist(id, name);
                }
            }
            Page::AlbumDetail(id) => {
                if let Some(d) = &self.album_detail
                    && idx < d.songs.len()
                {
                    self.pending_actions.push(UiAction::PlayAlbum {
                        id,
                        start: idx,
                        shuffle: false,
                    });
                }
            }
            Page::PlaylistDetail { id, .. } => {
                if idx < self.playlist_detail_songs.len() {
                    self.pending_actions.push(UiAction::PlayPlaylist {
                        id,
                        start: idx,
                        shuffle: false,
                    });
                }
            }
            Page::ArtistDetail(_) => {
                if let Some(d) = &self.artist_detail {
                    if idx < d.top_songs.len() {
                        self.pending_actions.push(UiAction::PlaySongList {
                            songs: d.top_songs.clone(),
                            start: idx,
                        });
                    } else if let Some(al) = d.albums.get(idx - d.top_songs.len()) {
                        let id = al.id.clone();
                        self.open_album(id);
                    }
                }
            }
            Page::Search => {
                let n_ar = self.search_results.artists.len();
                let n_al = self.search_results.albums.len();
                if idx < n_ar {
                    let id = self.search_results.artists[idx].id.clone();
                    self.open_artist(id);
                } else if idx < n_ar + n_al {
                    let id = self.search_results.albums[idx - n_ar].id.clone();
                    self.open_album(id);
                } else if idx < n_ar + n_al + self.search_results.songs.len() {
                    self.pending_actions.push(UiAction::PlaySongList {
                        songs: self.search_results.songs.clone(),
                        start: idx - n_ar - n_al,
                    });
                }
            }
        }
    }

    fn switch_nav(&mut self, idx: usize) {
        if !Self::nav_supported(idx, self.active_caps()) {
            return;
        }
        let next = Page::from_nav_index(idx);
        self.nav_history.clear();
        self.page = next;
        self.scroll_y = 0.0;
        self.selected_idx = 0;
        self.reset_page_reveal();
        self.fetch_current_page(false);
        self.dirty = true;
    }

    fn open_album(&mut self, id: String) {
        self.nav_history.push(self.page.clone());
        self.page = Page::AlbumDetail(id.clone());
        self.scroll_y = 0.0;
        self.selected_idx = 0;
        self.reset_page_reveal();
        if self.album_detail.as_ref().is_none_or(|d| d.album.id != id) {
            self.album_detail = None;
        }
        self.pending_actions.push(UiAction::FetchAlbum(id));
        self.dirty = true;
    }

    fn open_artist(&mut self, id: String) {
        self.nav_history.push(self.page.clone());
        self.page = Page::ArtistDetail(id.clone());
        self.scroll_y = 0.0;
        self.selected_idx = 0;
        self.reset_page_reveal();
        if self.artist_detail.as_ref().is_none_or(|d| d.artist.id != id) {
            self.artist_detail = None;
        }
        self.pending_actions.push(UiAction::FetchArtist(id));
        self.dirty = true;
    }

    fn open_playlist(&mut self, id: String, name: String) {
        self.nav_history.push(self.page.clone());
        self.page = Page::PlaylistDetail {
            id: id.clone(),
            name,
        };
        self.scroll_y = 0.0;
        self.selected_idx = 0;
        self.reset_page_reveal();
        if self.playlist_detail_id.as_deref() != Some(id.as_str()) {
            self.playlist_detail_songs.clear();
        }
        self.pending_songs_target
            .push_back(SongsTarget::Playlist(id.clone()));
        self.pending_actions.push(UiAction::FetchPlaylist(id));
        self.dirty = true;
    }

    fn submit_search(&mut self, query: String) {
        if self.page != Page::Search {
            self.nav_history.push(self.page.clone());
        }
        self.page = Page::Search;
        self.search_gen = self.search_gen.wrapping_add(1);
        self.search_submitted = query.clone();
        self.search_results = Found::default();
        self.search_loading = true;
        self.search_loading_more = false;
        self.search_artists_more = false;
        self.search_albums_more = false;
        self.search_songs_more = false;
        self.search_artist_offset = 0;
        self.search_album_offset = 0;
        self.search_song_offset = 0;
        self.scroll_y = 0.0;
        self.selected_idx = 0;
        self.reset_page_reveal();
        self.pending_found.push_back(FoundTarget::SearchInitial {
            epoch: self.search_gen,
            artist_req: SEARCH_ARTIST_PAGE,
            album_req: SEARCH_ALBUM_PAGE,
            song_req: SEARCH_SONG_PAGE,
        });
        self.pending_actions.push(UiAction::FetchSearchPage {
            query,
            artist_offset: 0,
            album_offset: 0,
            song_offset: 0,
            artist_count: SEARCH_ARTIST_PAGE,
            album_count: SEARCH_ALBUM_PAGE,
            song_count: SEARCH_SONG_PAGE,
            source: self.search_source_filter.clone(),
        });
        self.dirty = true;
    }

    fn go_back(&mut self) {
        if let Some(prev) = self.nav_history.pop() {
            self.page = prev;
            self.scroll_y = 0.0;
            self.selected_idx = 0;
            self.reset_page_reveal();
            self.dirty = true;
        }
    }

    fn toggle_queue(&mut self) {
        self.queue_open = !self.queue_open;
        if self.queue_open && self.connected {
            self.pending_actions.push(UiAction::FetchQueue);
        }
        self.dirty = true;
    }

    fn fetch_albums(&mut self, append: bool) {
        if !append {
            self.albums_gen = self.albums_gen.wrapping_add(1);
            self.albums_fetch_offset = 0;
        }
        let offset = if append { self.albums_fetch_offset } else { 0 };
        self.albums_loading = true;
        let target = if append {
            AlbumsTarget::AlbumsAppend(self.albums_gen)
        } else {
            AlbumsTarget::AlbumsReplace(self.albums_gen)
        };
        self.pending_albums.push_back(target);
        self.pending_actions.push(UiAction::FetchAlbums {
            list: self.album_sort.wire_name(),
            offset,
            count: ALBUMS_PAGE_SIZE,
            source: self.albums_source_filter.clone(),
        });
    }

    fn fetch_current_page(&mut self, force: bool) {
        if self.bench_mode {
            return;
        }
        match self.page.clone() {
            Page::Home => {
                if force || !self.home_loaded {
                    self.pending_actions.push(UiAction::FetchHome { source: None });
                }
            }
            Page::Artists => {
                if force || !self.artists_loaded {
                    self.pending_actions.push(UiAction::FetchArtists);
                }
            }
            Page::Albums => {
                if force || !self.albums_loaded {
                    self.fetch_albums(false);
                }
            }
            Page::Starred => {
                if force || !self.starred_loaded {
                    self.pending_songs_target.push_back(SongsTarget::Starred);
                    self.pending_actions.push(UiAction::FetchStarred);
                }
            }
            Page::Radio => {
                if force || !self.stations_loaded {
                    self.pending_actions.push(UiAction::FetchStations);
                }
            }
            Page::Playlists => {
                if force || !self.playlists_loaded {
                    self.pending_actions.push(UiAction::FetchPlaylists);
                }
            }
            Page::AlbumDetail(id) => {
                self.pending_actions.push(UiAction::FetchAlbum(id));
            }
            Page::ArtistDetail(id) => {
                self.pending_actions.push(UiAction::FetchArtist(id));
            }
            Page::PlaylistDetail { id, .. } => {
                self.pending_songs_target
                    .push_back(SongsTarget::Playlist(id.clone()));
                self.pending_actions.push(UiAction::FetchPlaylist(id));
            }
            Page::Search => {
                if !self.search_submitted.is_empty() {
                    let q = self.search_submitted.clone();
                    self.submit_search(q);
                }
            }
        }
    }

    fn star_current_song(&mut self) {
        if let Some(song) = &self.status.song {
            if !self.item_caps(song.source.as_deref()).starred {
                return;
            }
            let id = song.id.clone();
            let on = !song.starred;
            self.trigger_toggle_flash("star");
            self.apply_local_star("song", &id, on);
            self.pending_actions
                .push(UiAction::Star { kind: "song", id, on });
            self.show_toast("★", if on { "Starred" } else { "Unstarred" });
        }
    }

    fn apply_local_star(&mut self, kind: &str, id: &str, on: bool) {
        match kind {
            "song" => {
                if let Some(s) = &mut self.status.song
                    && s.id == id
                {
                    s.starred = on;
                }
                if let Some(d) = &mut self.album_detail {
                    for s in &mut d.songs {
                        if s.id == id {
                            s.starred = on;
                        }
                    }
                }
                for s in &mut self.starred {
                    if s.id == id {
                        s.starred = on;
                    }
                }
                for s in &mut self.playlist_detail_songs {
                    if s.id == id {
                        s.starred = on;
                    }
                }
            }
            "album" => {
                if let Some(d) = &mut self.album_detail
                    && d.album.id == id
                {
                    d.album.starred = on;
                }
            }
            "artist" => {
                if let Some(d) = &mut self.artist_detail
                    && d.artist.id == id
                {
                    d.artist.starred = on;
                }
            }
            _ => {}
        }
        self.dirty = true;
    }

    fn mark_seek_buffer(&mut self, sec: f64) {
        if !self.bench_mode {
            self.seek_buffer_until = Some(self.event_now() + Duration::from_millis(550));
        }
        self.show_toast("SEEK", &format_clock_padded(sec.max(0.0) as u64));
    }

    fn scrub_at(&mut self, px: f32, force_send: bool) {
        let [wx, _, ww, _] = self.scrub_rect;
        let dur = self.effective_duration() as f64;
        if ww <= 1.0 || dur <= 0.0 {
            return;
        }
        let frac = ((px - wx) / ww).clamp(0.0, 1.0) as f64;
        let sec = frac * dur;
        self.display_position = sec;
        self.status.position = sec;
        self.last_status_time = Instant::now();
        if force_send || self.drag_last_sent.elapsed() >= DRAG_SEND_INTERVAL {
            self.drag_last_sent = Instant::now();
            self.pending_actions.push(UiAction::Seek(sec));
            self.mark_seek_buffer(sec);
        }
    }

    fn show_toast(&mut self, tag: &str, detail: &str) {
        self.toast = Some((tag.to_owned(), detail.to_owned(), self.event_now()));
        self.dirty = true;
    }

    fn handle_palette_key(&mut self, keycode: u32, modifiers: Modifiers, text: Option<char>) {
        match keycode {
            KEY_ESC => {
                self.palette_open = false;
            }
            KEY_K if modifiers.ctrl => {
                self.palette_open = false;
            }
            KEY_UP => {
                let n = self.build_palette_entries().len();
                if n > 0 {
                    self.palette_selected = if self.palette_selected == 0 {
                        n - 1
                    } else {
                        self.palette_selected - 1
                    };
                }
            }
            KEY_DOWN => {
                let n = self.build_palette_entries().len();
                if n > 0 {
                    self.palette_selected = (self.palette_selected + 1) % n;
                }
            }
            KEY_BACKSPACE => {
                self.palette_query.pop();
                self.palette_selected = 0;
            }
            KEY_U if modifiers.ctrl => {
                self.palette_query.clear();
                self.palette_selected = 0;
            }
            KEY_ENTER | KEY_KPENTER => {
                self.execute_palette_item(self.palette_selected);
            }
            _ => {
                if !modifiers.ctrl
                    && !modifiers.alt
                    && let Some(ch) = text
                    && ch.is_ascii()
                    && !ch.is_ascii_control()
                    && self.palette_query.len() < 120
                {
                    self.palette_query.push(ch);
                    self.palette_selected = 0;
                    self.palette_opened_at = self.event_now();
                }
            }
        }
    }

    fn built_in_palette_commands(&self) -> Vec<PaletteEntry> {
        let caps = self.active_caps();
        let ascii_next = self.meter.mode.toggle().label();
        let mut cmds = vec![
            PaletteEntry {
                tag: "[CMD]",
                label: ":theme monolith".to_owned(),
                detail: "Monochrome gallery theme".to_owned(),
                action: PaletteAction::SetTheme(ThemeKind::Monolith),
            },
            PaletteEntry {
                tag: "[CMD]",
                label: ":theme atelier".to_owned(),
                detail: "Anodized charcoal + amber".to_owned(),
                action: PaletteAction::SetTheme(ThemeKind::Atelier),
            },
            PaletteEntry {
                tag: "[CMD]",
                label: ":theme espresso".to_owned(),
                detail: "Listening room + brass".to_owned(),
                action: PaletteAction::SetTheme(ThemeKind::Espresso),
            },
            PaletteEntry {
                tag: "[CMD]",
                label: ":theme paper".to_owned(),
                detail: "Warm light cotton theme".to_owned(),
                action: PaletteAction::SetTheme(ThemeKind::Paper),
            },
        ];
        if caps.similar_mix {
            cmds.push(PaletteEntry {
                tag: "[CMD]",
                label: ":mix".to_owned(),
                detail: "Toggle Endless Mix".to_owned(),
                action: PaletteAction::ToggleMix,
            });
        }
        cmds.extend([
            PaletteEntry {
                tag: "[CMD]",
                label: ":shuffle".to_owned(),
                detail: "Shuffle Queue".to_owned(),
                action: PaletteAction::Shuffle,
            },
            PaletteEntry {
                tag: "[CMD]",
                label: ":repeat".to_owned(),
                detail: "Cycle Repeat".to_owned(),
                action: PaletteAction::Repeat,
            },
            PaletteEntry {
                tag: "[CMD]",
                label: ":mute".to_owned(),
                detail: "Toggle Mute".to_owned(),
                action: PaletteAction::Mute,
            },
            PaletteEntry {
                tag: "[CMD]",
                label: ":play / :pause".to_owned(),
                detail: "Toggle Playback".to_owned(),
                action: PaletteAction::TogglePlay,
            },
            PaletteEntry {
                tag: "[CMD]",
                label: ":next".to_owned(),
                detail: "Next Track".to_owned(),
                action: PaletteAction::Next,
            },
            PaletteEntry {
                tag: "[CMD]",
                label: ":prev".to_owned(),
                detail: "Previous Track".to_owned(),
                action: PaletteAction::Prev,
            },
            PaletteEntry {
                tag: "[CMD]",
                label: ":clear".to_owned(),
                detail: "Clear Queue".to_owned(),
                action: PaletteAction::ClearQueue,
            },
            PaletteEntry {
                tag: "[CMD]",
                label: ":queue".to_owned(),
                detail: "Toggle Queue Drawer".to_owned(),
                action: PaletteAction::ToggleQueue,
            },
            PaletteEntry {
                tag: "[CMD]",
                label: ":ascii".to_owned(),
                detail: format!("Switch ASCII Deck -> {ascii_next}"),
                action: PaletteAction::ToggleAsciiMode,
            },
        ]);
        if caps.browse_home {
            cmds.push(PaletteEntry {
                tag: "[CMD]",
                label: ":home".to_owned(),
                detail: "Go to Listen Now".to_owned(),
                action: PaletteAction::SwitchNav(0),
            });
        }
        if caps.browse_artists {
            cmds.push(PaletteEntry {
                tag: "[CMD]",
                label: ":artists".to_owned(),
                detail: "Go to Artists".to_owned(),
                action: PaletteAction::SwitchNav(1),
            });
        }
        if caps.browse_albums {
            cmds.push(PaletteEntry {
                tag: "[CMD]",
                label: ":albums".to_owned(),
                detail: "Go to Albums".to_owned(),
                action: PaletteAction::SwitchNav(2),
            });
        }
        if caps.starred {
            cmds.push(PaletteEntry {
                tag: "[CMD]",
                label: ":starred".to_owned(),
                detail: "Go to Starred".to_owned(),
                action: PaletteAction::SwitchNav(3),
            });
        }
        if caps.radio {
            cmds.push(PaletteEntry {
                tag: "[CMD]",
                label: ":radio".to_owned(),
                detail: "Go to Internet Radio".to_owned(),
                action: PaletteAction::SwitchNav(4),
            });
        }
        if caps.playlists {
            cmds.push(PaletteEntry {
                tag: "[CMD]",
                label: ":playlists".to_owned(),
                detail: "Go to Playlists".to_owned(),
                action: PaletteAction::SwitchNav(5),
            });
        }
        cmds.push(PaletteEntry {
            tag: "[CMD]",
            label: ":omni".to_owned(),
            detail: if self.is_omni_active() {
                "All Providers · active".to_owned()
            } else {
                "Merge all enabled providers".to_owned()
            },
            action: PaletteAction::SwitchOmni,
        });
        for prof in &self.saved_profiles {
            let prov_name = self
                .find_provider_index(&prof.provider)
                .map(|i| self.providers[i].name.as_str())
                .unwrap_or(prof.provider.as_str());
            let detail = if self.is_profile_active(&prof.id) {
                if prof.detail.is_empty() {
                    format!("{prov_name} · active")
                } else {
                    format!("{prov_name} · {} · active", prof.detail)
                }
            } else if prof.detail.is_empty() {
                prov_name.to_owned()
            } else {
                format!("{prov_name} · {}", prof.detail)
            };
            cmds.push(PaletteEntry {
                tag: "[CMD]",
                label: format!(":switch {}", prof.label),
                detail,
                action: PaletteAction::SwitchSavedProfile(prof.id.clone()),
            });
        }
        cmds.push(PaletteEntry {
            tag: "[CMD]",
            label: ":backend / :provider".to_owned(),
            detail: "Switch music backend".to_owned(),
            action: PaletteAction::SwitchProvider(None),
        });
        for prov in &self.providers {
            cmds.push(PaletteEntry {
                tag: "[CMD]",
                label: format!(":backend {}", prov.id),
                detail: format!("{} · {}", prov.name, Self::provider_auth_label(prov)),
                action: PaletteAction::SwitchProvider(Some(prov.id.clone())),
            });
        }
        if self.providers.iter().any(|p| p.id == "ytmusic") && !self.detected_browsers.is_empty() {
            for browser in &self.detected_browsers {
                cmds.push(PaletteEntry {
                    tag: "[CMD]",
                    label: format!(":import {}", browser.id),
                    detail: format!("Import YouTube Music cookies from {}", browser.name),
                    action: PaletteAction::ImportYtMusicBrowser(
                        browser.id.clone(),
                        browser.name.clone(),
                    ),
                });
            }
        }
        cmds.push(PaletteEntry {
            tag: "[CMD]",
            label: ":login".to_owned(),
            detail: "Open Login Modal".to_owned(),
            action: PaletteAction::OpenLogin,
        });
        cmds
    }

    fn build_palette_entries(&self) -> Vec<PaletteEntry> {
        let raw_q = self.palette_query.trim();
        let q_lower = raw_q.to_ascii_lowercase();
        let commands = self.built_in_palette_commands();

        if raw_q.is_empty() || raw_q == ":" {
            return commands;
        }

        if q_lower.starts_with(':') {
            let needle = q_lower.trim_start_matches(':').trim();
            let tokens: Vec<&str> = needle.split_whitespace().collect();
            let mut prefix_hits = Vec::new();
            let mut other_hits = Vec::new();
            for cmd in commands {
                let lbl = cmd.label.to_ascii_lowercase();
                let det = cmd.detail.to_ascii_lowercase();
                if lbl.starts_with(&q_lower)
                    || (tokens.len() == 1 && lbl.contains(&format!(":{}", tokens[0])))
                {
                    prefix_hits.push(cmd);
                } else if !tokens.is_empty()
                    && tokens.iter().all(|tok| lbl.contains(tok) || det.contains(tok))
                {
                    other_hits.push(cmd);
                }
            }
            prefix_hits.extend(other_hits);
            return prefix_hits;
        }

        // Library quick-jump + fuzzy command match + always-available server search
        let mut entries: Vec<PaletteEntry> = Vec::with_capacity(8);
        let max_items = 7usize;

        let mut seen_artists: HashSet<&str> = HashSet::new();
        for ar in &self.artists {
            if entries.len() >= max_items {
                break;
            }
            if ar.name.to_ascii_lowercase().contains(&q_lower) && seen_artists.insert(ar.id.as_str())
            {
                entries.push(PaletteEntry {
                    tag: "[ARTIST]",
                    label: ar.name.clone(),
                    detail: format!("{} albums", ar.album_count),
                    action: PaletteAction::OpenArtist(ar.id.clone()),
                });
            }
        }

        let mut seen_albums: HashSet<&str> = HashSet::new();
        for al in self
            .albums
            .iter()
            .chain(self.home.newest.iter())
            .chain(self.home.recent.iter())
            .chain(self.home.frequent.iter())
            .chain(self.home.random.iter())
        {
            if entries.len() >= max_items {
                break;
            }
            if (al.name.to_ascii_lowercase().contains(&q_lower)
                || al.artist.to_ascii_lowercase().contains(&q_lower))
                && seen_albums.insert(al.id.as_str())
            {
                entries.push(PaletteEntry {
                    tag: "[ALBUM]",
                    label: al.name.clone(),
                    detail: al.artist.clone(),
                    action: PaletteAction::OpenAlbum(al.id.clone()),
                });
            }
        }

        let mut seen_playlists: HashSet<&str> = HashSet::new();
        for pl in &self.playlists {
            if entries.len() >= max_items {
                break;
            }
            if pl.name.to_ascii_lowercase().contains(&q_lower)
                && seen_playlists.insert(pl.id.as_str())
            {
                entries.push(PaletteEntry {
                    tag: "[PLAYLIST]",
                    label: pl.name.clone(),
                    detail: format!("{} tracks", pl.song_count),
                    action: PaletteAction::OpenPlaylist {
                        id: pl.id.clone(),
                        name: pl.name.clone(),
                    },
                });
            }
        }

        let mut seen_stations: HashSet<&str> = HashSet::new();
        for st in &self.stations {
            if entries.len() >= max_items {
                break;
            }
            if st.name.to_ascii_lowercase().contains(&q_lower)
                && seen_stations.insert(st.id.as_str())
            {
                entries.push(PaletteEntry {
                    tag: "[RADIO]",
                    label: st.name.clone(),
                    detail: st.stream_url.clone(),
                    action: PaletteAction::PlayStation(st.id.clone()),
                });
            }
        }

        for cmd in commands {
            if entries.len() >= max_items {
                break;
            }
            if cmd.label.to_ascii_lowercase().contains(&q_lower)
                || cmd.detail.to_ascii_lowercase().contains(&q_lower)
            {
                entries.push(cmd);
            }
        }

        if self.active_caps().search {
            entries.push(PaletteEntry {
                tag: "[SEARCH]",
                label: format!("Search server for \"{raw_q}\""),
                detail: "Full library search".to_owned(),
                action: PaletteAction::SearchServer(raw_q.to_owned()),
            });
        }
        entries
    }

    fn execute_palette_item(&mut self, idx: usize) {
        let entries = self.build_palette_entries();
        let Some(entry) = entries.get(idx).cloned() else {
            self.palette_open = false;
            return;
        };
        self.palette_open = false;
        self.palette_query.clear();
        self.palette_selected = 0;

        match entry.action {
            PaletteAction::SetTheme(kind) => {
                self.theme = kind;
                self.pending_actions.push(UiAction::SaveTheme(kind));
                self.show_toast("THEME", kind.name());
            }
            PaletteAction::ToggleMix => {
                if self.active_caps().similar_mix {
                    self.trigger_toggle_flash("mix");
                    self.pending_actions.push(UiAction::ToggleMix);
                    self.show_toast(
                        "MIX",
                        if self.status.mix.is_some() {
                            "Endless mix off"
                        } else {
                            "Endless mix on"
                        },
                    );
                }
            }
            PaletteAction::Shuffle => {
                self.trigger_toggle_flash("shuf");
                self.pending_actions.push(UiAction::Shuffle);
                self.show_toast("SHUF", "Queue shuffled");
            }
            PaletteAction::Repeat => {
                self.trigger_toggle_flash("rep");
                self.pending_actions.push(UiAction::Repeat);
                self.show_toast("REP", "Repeat cycled");
            }
            PaletteAction::Mute => {
                self.trigger_toggle_flash("mute");
                self.pending_actions.push(UiAction::Mute);
                self.show_toast("MUTE", if self.status.muted { "Unmuted" } else { "Muted" });
            }
            PaletteAction::TogglePlay => {
                self.pending_actions.push(UiAction::Toggle);
            }
            PaletteAction::Next => {
                self.pending_actions.push(UiAction::Next);
            }
            PaletteAction::Prev => {
                self.pending_actions.push(UiAction::Prev);
            }
            PaletteAction::ClearQueue => {
                self.pending_actions.push(UiAction::ClearQueue);
                self.show_toast("QUEUE", "Cleared");
            }
            PaletteAction::ToggleQueue => {
                self.toggle_queue();
            }
            PaletteAction::ToggleAsciiMode => {
                self.toggle_ascii_mode();
            }
            PaletteAction::SwitchNav(nav_idx) => {
                self.switch_nav(nav_idx);
            }
            PaletteAction::OpenLogin => {
                self.open_login_modal();
            }
            PaletteAction::SwitchProvider(target_id) => {
                if let Some(id) = target_id {
                    self.reset_base_interaction();
                    self.login_error = None;
                    self.login_field = 0;
                    if self.providers.is_empty() {
                        self.pending_actions.push(UiAction::FetchProviders);
                    }
                    let mut instant_connected = false;
                    if let Some(idx) = self.find_provider_index(&id) {
                        self.selected_provider = idx;
                        let auth = self.providers[idx].auth;
                        let name = self.providers[idx].name.clone();
                        let canonical_id = self.providers[idx].id.clone();
                        if auth == AuthKind::None {
                            self.login_open = false;
                            self.dir_picker_open = false;
                            self.login_dismissed = false;
                            self.login_submitting = true;
                            self.login_importing_browser = None;
                            self.login_hydrated_by_status = false;
                            self.pending_actions.push(UiAction::Login {
                                provider: Some(canonical_id),
                                url: String::new(),
                                paths: Vec::new(),
                                username: String::new(),
                                password: String::new(),
                                browser: None,
                                remember: true,
                            });
                            self.show_toast("SRC", &format!("Connecting {name}..."));
                            instant_connected = true;
                        }
                    }
                    if !instant_connected {
                        self.reset_base_interaction();
                        self.login_open = true;
                        self.login_dismissed = false;
                        self.login_importing_browser = None;
                        self.prepopulate_local_paths_if_empty();
                    }
                } else {
                    self.open_login_modal();
                }
            }
            PaletteAction::SwitchSavedProfile(id) => {
                let lbl = self
                    .saved_profiles
                    .iter()
                    .find(|p| p.id == id)
                    .map(|p| p.label.as_str())
                    .unwrap_or(&id)
                    .to_owned();
                if self.is_profile_active(&id) {
                    self.show_toast("SRC", &format!("Already on {lbl}"));
                } else if !self.login_submitting {
                    self.login_open = false;
                    self.dir_picker_open = false;
                    self.login_dismissed = false;
                    self.login_error = None;
                    self.login_submitting = true;
                    self.login_importing_browser = None;
                    self.login_hydrated_by_status = false;
                    self.pending_actions.push(UiAction::SwitchProfile(id));
                    self.show_toast("SRC", &format!("Switching to {lbl}..."));
                }
            }
            PaletteAction::SwitchOmni => {
                if self.is_omni_active() {
                    self.show_toast("SRC", "Already on All Providers");
                } else if !self.login_submitting {
                    self.login_open = false;
                    self.dir_picker_open = false;
                    self.login_dismissed = false;
                    self.login_error = None;
                    self.login_submitting = true;
                    self.login_importing_browser = None;
                    self.login_hydrated_by_status = false;
                    self.pending_actions
                        .push(UiAction::SwitchProfile("omni".to_owned()));
                    self.show_toast("SRC", "Switching to All Providers...");
                }
            }
            PaletteAction::ImportYtMusicBrowser(id, name) => {
                if !self.login_submitting {
                    self.login_error = None;
                    self.login_submitting = true;
                    self.login_hydrated_by_status = false;
                    self.login_importing_browser = Some(name.clone());
                    self.pending_actions.push(UiAction::Login {
                        provider: Some("ytmusic".to_owned()),
                        url: String::new(),
                        paths: Vec::new(),
                        username: String::new(),
                        password: String::new(),
                        browser: Some(id),
                        remember: true,
                    });
                    self.show_toast("AUTH", &format!("Importing from {name}..."));
                }
            }
            PaletteAction::OpenArtist(id) => {
                self.open_artist(id);
            }
            PaletteAction::OpenAlbum(id) => {
                self.open_album(id);
            }
            PaletteAction::OpenPlaylist { id, name } => {
                self.open_playlist(id, name);
            }
            PaletteAction::PlayStation(id) => {
                self.pending_actions.push(UiAction::PlayStation(id));
            }
            PaletteAction::SearchServer(query) => {
                self.search_query = query.clone();
                self.submit_search(query);
            }
        }
        self.dirty = true;
    }

    pub fn paste_login_text(&mut self, pasted: &str) {
        if !self.login_open {
            return;
        }
        let is_local = self.selected_auth_kind() == AuthKind::LocalPath;
        let max_bytes = self.active_login_field_max_bytes();
        let Some(field) = self.active_login_field_mut() else {
            return;
        };
        for ch in pasted.chars() {
            if field.len() + ch.len_utf8() > max_bytes {
                break;
            }
            if is_local && ch == '\n' {
                field.push(';');
            } else if !ch.is_control() {
                field.push(ch);
            }
        }
        self.dirty = true;
    }

    fn add_local_paths_from_str(&mut self, raw: &str) -> usize {
        let mut added = 0usize;
        for part in raw.split([';', '\n']) {
            if let Some(norm) = normalize_local_path(part) {
                let key = local_path_key(&norm);
                if !self.login_paths.iter().any(|p| local_path_key(p) == key) {
                    self.login_paths.push(norm);
                    added += 1;
                }
            }
        }
        added
    }

    fn toggle_local_path(&mut self, path: &Path) -> bool {
        let raw = path.to_string_lossy();
        let Some(norm) = normalize_local_path(&raw) else {
            return false;
        };
        let key = local_path_key(&norm);
        if let Some(idx) = self.login_paths.iter().position(|p| local_path_key(p) == key) {
            self.login_paths.remove(idx);
            self.login_error = None;
            false
        } else {
            self.login_paths.push(norm);
            self.login_error = None;
            true
        }
    }

    fn is_local_path_selected(&self, path: &Path) -> bool {
        let raw = path.to_string_lossy();
        let Some(norm) = normalize_local_path(&raw) else {
            return false;
        };
        let key = local_path_key(&norm);
        self.login_paths.iter().any(|p| local_path_key(p) == key)
    }

    fn collected_local_paths(&self) -> Vec<String> {
        let mut out = Vec::with_capacity(self.login_paths.len() + 1);
        let mut seen = Vec::with_capacity(self.login_paths.len() + 1);
        for raw in &self.login_paths {
            if let Some(norm) = normalize_local_path(raw) {
                let key = local_path_key(&norm);
                if !seen.contains(&key) {
                    seen.push(key);
                    out.push(norm);
                }
            }
        }
        for part in self.login_url.split([';', '\n']) {
            if let Some(norm) = normalize_local_path(part) {
                let key = local_path_key(&norm);
                if !seen.contains(&key) {
                    seen.push(key);
                    out.push(norm);
                }
            }
        }
        out
    }

    fn resolve_initial_picker_dir(&self) -> PathBuf {
        let typed = self.login_url.trim();
        if !typed.is_empty() {
            let candidate = expand_home_path(typed);
            if candidate.is_dir() {
                return candidate;
            }
        }
        if let Some(home) = dirs::home_dir() {
            let music = home.join("Music");
            if music.is_dir() {
                return music;
            }
            if home.is_dir() {
                return home;
            }
        }
        PathBuf::from("/")
    }

    fn open_dir_picker(&mut self) {
        let start = self.resolve_initial_picker_dir();
        self.dir_picker_open = true;
        self.dir_picker_error = None;
        self.navigate_dir_picker(start);
        self.dirty = true;
    }

    fn navigate_dir_picker(&mut self, dir: PathBuf) {
        self.dir_picker_cwd = dir;
        self.dir_picker_scroll = 0.0;
        self.dir_picker_selected = 0;
        self.refresh_dir_picker_entries();
        self.dirty = true;
    }

    fn refresh_dir_picker_entries(&mut self) {
        self.dir_picker_entries.clear();
        match std::fs::read_dir(&self.dir_picker_cwd) {
            Ok(rd) => {
                self.dir_picker_error = None;
                let mut raw_dirs: Vec<(String, PathBuf)> = Vec::new();
                for entry in rd.flatten() {
                    let path = entry.path();
                    if !path.is_dir() {
                        continue;
                    }
                    let name = entry.file_name().to_string_lossy().into_owned();
                    if !self.dir_picker_show_hidden && name.starts_with('.') {
                        continue;
                    }
                    raw_dirs.push((name, path));
                }
                raw_dirs.sort_by(|a, b| {
                    a.0.to_ascii_lowercase()
                        .cmp(&b.0.to_ascii_lowercase())
                        .then_with(|| a.0.cmp(&b.0))
                });
                let peek_audio = raw_dirs.len() <= 64;
                self.dir_picker_entries = raw_dirs
                    .into_iter()
                    .map(|(name, path)| {
                        let has_audio = peek_audio && dir_has_audio_hint(&path);
                        DirEntryItem {
                            name,
                            path,
                            has_audio,
                        }
                    })
                    .collect();
                if self.dir_picker_entries.is_empty() {
                    self.dir_picker_selected = 0;
                    self.dir_picker_scroll = 0.0;
                } else {
                    self.dir_picker_selected =
                        self.dir_picker_selected.min(self.dir_picker_entries.len() - 1);
                }
            }
            Err(e) => {
                self.dir_picker_error = Some(format!("Cannot read directory: {e}"));
                self.dir_picker_selected = 0;
                self.dir_picker_scroll = 0.0;
            }
        }
    }

    fn ensure_dir_picker_selected_visible(&mut self) {
        let s = self.scale.max(0.5);
        let row_h = 32.0 * s;
        let list_h = if self.dir_picker_list_h > 0.0 {
            self.dir_picker_list_h
        } else {
            260.0 * s
        };
        let total_h = self.dir_picker_entries.len() as f32 * row_h;
        let max_scroll = (total_h - list_h).max(0.0);
        let row_top = self.dir_picker_selected as f32 * row_h;
        let row_bot = row_top + row_h;
        if row_top < self.dir_picker_scroll {
            self.dir_picker_scroll = row_top;
        } else if row_bot > self.dir_picker_scroll + list_h {
            self.dir_picker_scroll = (row_bot - list_h).max(0.0);
        }
        self.dir_picker_scroll = self.dir_picker_scroll.clamp(0.0, max_scroll);
    }

    fn handle_dir_picker_key(&mut self, keycode: u32, modifiers: Modifiers, text: Option<char>) {
        match keycode {
            KEY_ESC => {
                self.dir_picker_open = false;
            }
            KEY_UP => {
                if !self.dir_picker_entries.is_empty() {
                    self.dir_picker_selected = self.dir_picker_selected.saturating_sub(1);
                    self.ensure_dir_picker_selected_visible();
                }
            }
            KEY_DOWN => {
                if !self.dir_picker_entries.is_empty() {
                    self.dir_picker_selected =
                        (self.dir_picker_selected + 1).min(self.dir_picker_entries.len() - 1);
                    self.ensure_dir_picker_selected_visible();
                }
            }
            KEY_ENTER | KEY_KPENTER => {
                if let Some(entry) = self.dir_picker_entries.get(self.dir_picker_selected) {
                    let next = entry.path.clone();
                    self.navigate_dir_picker(next);
                }
            }
            KEY_SPACE => {
                if let Some(entry) = self.dir_picker_entries.get(self.dir_picker_selected) {
                    let path = entry.path.clone();
                    self.toggle_local_path(&path);
                }
            }
            KEY_BACKSPACE => {
                if let Some(parent) = self.dir_picker_cwd.parent().map(Path::to_path_buf)
                    && parent != self.dir_picker_cwd
                {
                    self.navigate_dir_picker(parent);
                }
            }
            _ => {
                if !modifiers.ctrl
                    && !modifiers.alt
                    && (matches!(text, Some('.' | 'h' | 'H'))
                        || (text.is_none() && (keycode == 52 || keycode == 35)))
                {
                    self.dir_picker_show_hidden = !self.dir_picker_show_hidden;
                    self.refresh_dir_picker_entries();
                }
            }
        }
    }

    fn handle_login_key(&mut self, keycode: u32, modifiers: Modifiers, text: Option<char>) {
        let field_count = self.selected_login_field_specs().len() as u8;
        match keycode {
            KEY_ESC => {
                self.login_open = false;
                self.dir_picker_open = false;
                self.login_dismissed = true;
                self.login_importing_browser = None;
                self.login_error = None;
            }
            KEY_TAB => {
                if field_count > 1 {
                    self.login_field = if modifiers.shift {
                        (self.login_field + field_count - 1) % field_count
                    } else {
                        (self.login_field + 1) % field_count
                    };
                }
            }
            KEY_ENTER | KEY_KPENTER => {
                let ytmusic_guest_enter = self.selected_provider_id() == Some("ytmusic")
                    && self.login_url.trim().is_empty()
                    && self.login_pass.trim().is_empty();
                if !ytmusic_guest_enter
                    && field_count >= 2
                    && self.login_field + 1 < field_count
                    && self.login_pass.is_empty()
                {
                    self.login_field += 1;
                } else {
                    self.try_submit_login();
                }
            }
            KEY_BACKSPACE => {
                if let Some(field) = self.active_login_field_mut() {
                    field.pop();
                }
            }
            KEY_U if modifiers.ctrl => {
                if let Some(field) = self.active_login_field_mut() {
                    field.clear();
                }
            }
            KEY_V if modifiers.ctrl => {
                if field_count > 0 {
                    self.pending_actions.push(UiAction::PasteIntoLogin);
                }
            }
            _ => {
                let max_bytes = self.active_login_field_max_bytes();
                if !modifiers.ctrl
                    && !modifiers.alt
                    && let Some(ch) = text
                    && !ch.is_control()
                    && let Some(field) = self.active_login_field_mut()
                    && field.len() + ch.len_utf8() <= max_bytes
                {
                    field.push(ch);
                }
            }
        }
    }

    fn try_submit_login(&mut self) {
        if self.login_submitting {
            return;
        }
        let auth = self.selected_auth_kind();
        let provider = self.selected_provider_id().map(str::to_owned);
        let (url, paths, username, password) = match auth {
            AuthKind::Credentials => {
                let url = self.login_url.trim().to_owned();
                let username = self.login_user.trim().to_owned();
                if url.is_empty() {
                    self.login_error = Some("Server URL is required.".to_owned());
                    self.login_field = 0;
                    return;
                }
                if username.is_empty() {
                    self.login_error = Some("Username is required.".to_owned());
                    self.login_field = 1;
                    return;
                }
                (url, Vec::new(), username, self.login_pass.clone())
            }
            AuthKind::Token => {
                let url = self.login_url.trim().to_owned();
                let token = self.login_pass.trim().to_owned();
                if provider.as_deref() == Some("ytmusic") {
                    (url, Vec::new(), String::new(), token)
                } else {
                    if url.is_empty() {
                        self.login_error = Some("Server URL is required.".to_owned());
                        self.login_field = 0;
                        return;
                    }
                    if token.is_empty() {
                        self.login_error = Some("Access token is required.".to_owned());
                        self.login_field = 1;
                        return;
                    }
                    (url, Vec::new(), String::new(), token)
                }
            }
            AuthKind::LocalPath => {
                let paths = self.collected_local_paths();
                if paths.is_empty() {
                    self.login_error = Some("Add at least one music directory.".to_owned());
                    self.login_field = 0;
                    return;
                }
                let first = paths[0].clone();
                (first, paths, String::new(), String::new())
            }
            AuthKind::None => (String::new(), Vec::new(), String::new(), String::new()),
            AuthKind::OAuthPkce | AuthKind::DeviceCode | AuthKind::Unknown => {
                self.login_error = Some("Configure this provider in config.toml.".to_owned());
                return;
            }
        };
        self.login_submitting = true;
        self.login_importing_browser = None;
        self.login_hydrated_by_status = false;
        self.login_error = None;
        self.pending_actions.push(UiAction::Login {
            provider,
            url,
            paths,
            username,
            password,
            browser: None,
            remember: true,
        });
    }

    fn scroll_main_from_thumb(&mut self, mouse_y: f32, grab_offset: f32) {
        let Some(sb) = self.main_scrollbar else {
            return;
        };
        let frac = ((mouse_y - sb.track_y - grab_offset) / (sb.track_h - sb.thumb_h).max(1.0))
            .clamp(0.0, 1.0);
        self.scroll_y = frac * self.max_scroll_y;
    }

    fn scroll_queue_from_thumb(&mut self, mouse_y: f32, grab_offset: f32) {
        let Some(sb) = self.queue_scrollbar else {
            return;
        };
        let frac = ((mouse_y - sb.track_y - grab_offset) / (sb.track_h - sb.thumb_h).max(1.0))
            .clamp(0.0, 1.0);
        self.queue_scroll_y = frac * self.queue_max_scroll_y;
    }

    fn volume_at(&mut self, px: f32, force_send: bool) {
        let [vx, _, vw, _] = self.volume_rect;
        if vw <= 1.0 {
            return;
        }
        let frac = ((px - vx) / vw).clamp(0.0, 1.0);
        self.status.volume = (frac * 100.0).round() as u8;
        self.status.muted = false;
        if force_send || self.drag_last_sent.elapsed() >= DRAG_SEND_INTERVAL {
            self.drag_last_sent = Instant::now();
            self.pending_actions.push(UiAction::Volume(frac));
        }
    }

    // ── Rendering into single DrawList ───────────────────────────────────

    pub fn build_draw_list(
        &mut self,
        text: &mut TextEngine,
        dl: &mut DrawList,
        covers: Option<&mut CoverAtlas>,
    ) {
        self.build_draw_list_at(text, dl, covers, Instant::now());
    }

    pub fn build_draw_list_at(
        &mut self,
        text: &mut TextEngine,
        dl: &mut DrawList,
        mut covers: Option<&mut CoverAtlas>,
        now: Instant,
    ) {
        let w = self.width as f32;
        let h = self.height as f32;
        let s = self.scale.max(0.5);
        let pal = self.palette();

        self.now = now;
        if self.page_switch_pending {
            self.page_switch_at = now;
            self.page_switch_pending = false;
        }
        self.shimmer_phase = now.saturating_duration_since(self.boot_time).as_secs_f32();
        dl.begin(w, h);
        self.hit_regions.clear();
        self.frame_hover_songs = None;
        self.main_scrollbar = None;
        self.queue_scrollbar = None;
        self.visible_throbbers = 0;
        self.visible_shimmers = 0;
        self.has_visible_eq = false;
        if let Some((_, _, created)) = &self.toast
            && self.now.saturating_duration_since(*created) >= Duration::from_millis(2400)
        {
            self.toast = None;
        }
        let mut cover_reqs = 0usize;

        let cmdbar_h = BAR_H * s;
        let playbar_h = PLAYBAR_H * s;
        let body_h = (h - playbar_h - cmdbar_h).max(1.0);
        let playbar_y = body_h;
        let cmdbar_y = (body_h + playbar_h).min(h);
        let sb_w = (SIDEBAR_W * s).min(w * 0.35);
        let queue_w = if self.queue_open {
            (w * 0.27).clamp(230.0 * s, 320.0 * s)
        } else {
            0.0
        };

        let main_x = sb_w + 1.0 * s;
        let main_w = (w - main_x - if self.queue_open { queue_w + 1.0 * s } else { 0.0 }).max(1.0);
        self.main_rect = [main_x, 0.0, main_w, body_h];
        self.queue_rect = if self.queue_open {
            [w - queue_w, 0.0, queue_w, body_h]
        } else {
            [0.0; 4]
        };

        self.render_layer = InputLayer::Base;

        // 1. Main Content Viewport (drawn first so sidebar/queue/playbar stay crisp)
        self.draw_main_content(text, dl, covers.as_deref_mut(), &pal, s, &mut cover_reqs);

        // 2. Left Sidebar
        self.draw_sidebar(text, dl, &pal, sb_w, body_h, s);

        // 3. Optional Right Queue Drawer
        if self.queue_open {
            self.draw_queue_drawer(text, dl, covers.as_deref_mut(), &pal, s, &mut cover_reqs);
        }

        // 4. Docked Bottom Playbar (non-overlapping above the 26px Vim command dock)
        self.draw_playbar(
            text,
            dl,
            covers,
            &pal,
            0.0,
            playbar_y,
            w,
            playbar_h,
            s,
            &mut cover_reqs,
        );

        // 5. Terminal Readout Toast (bottom-right above playbar)
        if !self.login_open
            && !self.dir_picker_open
            && !self.cmdbar_active
            && let Some((tag, detail, created)) = self.toast.clone()
        {
            self.draw_toast(text, dl, &pal, w, body_h, s, &tag, &detail, created);
        }

        // 6. Persistent 26px Bottom Vim Command Bar (`:` Ex-commands + upward completion drawer)
        let bar_a = self.opacity.effective(self.opacity.bar, self.focused);
        let overlays_a = self.opacity.effective(self.opacity.overlays, self.focused);
        let mut bar_pal = pal;
        bar_pal.bg = with_alpha(pal.bg, bar_a);
        bar_pal.sec = with_alpha(pal.sec, overlays_a);
        bar_pal.sel = zone_tint(pal.sel, overlays_a);
        bar_pal.hov = zone_tint(pal.hov, overlays_a);
        if let Some((_, _, _, created)) = &self.cmdbar_echo
            && self.now.saturating_duration_since(*created) >= Duration::from_secs(6)
        {
            self.cmdbar_echo = None;
        }
        let idle_echo = self
            .cmdbar_echo
            .as_ref()
            .map(|(tag, msg, is_err, _)| (tag.as_str(), msg.as_str(), *is_err));
        let cmdbar_draw_active = self.cmdbar_active
            && !self.palette_open
            && !self.login_open
            && !self.dir_picker_open;
        if cmdbar_draw_active {
            self.render_layer = InputLayer::CommandBar;
        }
        self.cmdbar_layout = self.cmdbar.draw_docked(
            text,
            dl,
            &bar_pal,
            [0.0, cmdbar_y, w, cmdbar_h],
            cmdbar_y,
            s,
            cmdbar_draw_active,
            idle_echo,
            "play · pause · next · prev · theme · opacity · q",
            self.cmdbar_hovered_row,
        );
        self.render_layer = InputLayer::Base;

        // 7. Terminal Command Palette (Ctrl+K, drawn before Login modal)
        if self.palette_open && !self.login_open && !self.dir_picker_open {
            self.render_layer = InputLayer::CommandPalette;
            self.draw_command_palette(text, dl, &pal, w, h, s);
        }

        // 8. In-UI Login Modal (rendered before DirPicker, swallows background clicks)
        if self.login_open {
            self.render_layer = InputLayer::LoginModal;
            self.draw_login_modal(text, dl, &pal, w, h, s);
        }

        // 9. Built-in Directory Picker Modal (rendered LAST, above Login modal)
        if self.dir_picker_open {
            self.render_layer = InputLayer::DirPicker;
            self.draw_dir_picker(text, dl, &pal, w, h, s);
        }

        self.render_layer = InputLayer::Base;

        if let Some((id, songs)) = self.frame_hover_songs.take() {
            if self.hover_warm_id.as_deref() != Some(id.as_str()) {
                self.hover_warm_id = Some(id);
                self.hover_warm_songs = songs;
                self.hover_warm_since = Some(now);
                self.hover_warm_sent = false;
            }
            self.poll_hover_warm(now);
        } else {
            self.hover_warm_id = None;
            self.hover_warm_songs.clear();
            self.hover_warm_since = None;
            self.hover_warm_sent = false;
        }
    }

    fn draw_sidebar(
        &mut self,
        text: &mut TextEngine,
        dl: &mut DrawList,
        pal: &Palette,
        sb_w: f32,
        body_h: f32,
        s: f32,
    ) {
        let header_a = self.opacity.effective(self.opacity.header, self.focused);
        let rail_a = self.opacity.effective(self.opacity.rail, self.focused);
        let hdr_sec = to_u32(with_alpha(pal.sec, header_a));
        let sec = to_u32(with_alpha(pal.sec, rail_a));
        let bdr = to_u32(pal.bdr);
        let bg = to_u32(with_alpha(pal.bg, rail_a));
        let sel = to_u32(zone_tint(pal.sel, rail_a));
        let hov = to_u32(zone_tint(pal.hov, rail_a));
        let fg = to_u32(pal.fg);
        let mut_fg = to_u32(pal.mut_fg);
        let ph = to_u32(pal.ph);
        let acc = to_u32(pal.acc);
        let ok = to_u32(pal.ok);
        let err = to_u32(pal.err);

        let hdr_h = (44.0 * s).min(body_h);
        dl.rect(0.0, 0.0, sb_w, hdr_h, 0.0, hdr_sec);
        if body_h > hdr_h {
            dl.rect(0.0, hdr_h, sb_w, body_h - hdr_h, 0.0, sec);
        }
        dl.rect(sb_w, 0.0, 1.0 * s, body_h, 0.0, bdr);

        // Brand header + connection status badge
        draw_icon_centered(text, dl, Icon::BrandMark, 26.0 * s, 24.0 * s, 20.0, s, acc);
        text.draw_line(
            dl,
            FontFace::Mono,
            12.5 * s,
            42.0 * s,
            28.5 * s,
            sb_w - 126.0 * s,
            fg,
            "VELPLAY",
        );
        if !self.connected && !self.bench_mode {
            draw_throbber(dl, sb_w - 86.0 * s, 24.0 * s, 12.0 * s, self.anim_tick, acc);
            self.visible_throbbers += 1;
            text.draw_line(
                dl,
                FontFace::UiRegular,
                10.0 * s,
                sb_w - 76.0 * s,
                28.0 * s,
                68.0 * s,
                mut_fg,
                "Connecting...",
            );
        } else {
            let dot_col = if self.bench_mode { acc } else { ok };
            let status_lbl = if self.bench_mode { "BENCH" } else { "LIVE" };
            dl.rect(sb_w - 58.0 * s, 20.5 * s, 7.0 * s, 7.0 * s, 3.5 * s, dot_col);
            text.draw_line(
                dl,
                FontFace::Mono,
                9.5 * s,
                sb_w - 46.0 * s,
                28.0 * s,
                40.0 * s,
                mut_fg,
                status_lbl,
            );
        }
        let _ = err;

        let caps = self.active_caps();

        // Search input box (capability-gated)
        let mut y = if caps.search {
            let sr = [14.0 * s, 46.0 * s, sb_w - 28.0 * s, 32.0 * s];
            let sr_hov = self.is_hovered(sr);
            dl.rect_bordered(
                sr[0],
                sr[1],
                sr[2],
                sr[3],
                7.0 * s,
                bg,
                1.0 * s,
                if self.search_focused {
                    acc
                } else if sr_hov {
                    mut_fg
                } else {
                    bdr
                },
            );
            draw_icon_centered(
                text,
                dl,
                Icon::Search,
                sr[0] + 16.0 * s,
                sr[1] + sr[3] * 0.5,
                15.0,
                s,
                if self.search_focused { acc } else { mut_fg },
            );
            let search_txt = if self.search_focused {
                format!("{}|", self.search_query)
            } else if !self.search_query.is_empty() {
                self.search_query.clone()
            } else {
                "Search library...".to_owned()
            };
            let search_col = if self.search_focused || !self.search_query.is_empty() {
                fg
            } else {
                ph
            };
            text.draw_line(
                dl,
                FontFace::UiRegular,
                12.0 * s,
                sr[0] + 30.0 * s,
                sr[1] + 20.5 * s,
                sr[2] - 46.0 * s,
                search_col,
                &search_txt,
            );
            if !self.search_focused && self.search_query.is_empty() {
                text.draw_line(
                    dl,
                    FontFace::Mono,
                    10.0 * s,
                    sr[0] + sr[2] - 16.0 * s,
                    sr[1] + 20.5 * s,
                    12.0 * s,
                    ph,
                    "/",
                );
            }
            self.push_hit(sr, HitTarget::SearchInput);
            92.0 * s
        } else {
            48.0 * s
        };

        // Main nav items (1..6, filtered by backend capabilities)
        let active_nav = self.page.nav_index();
        for (i, &label) in NAV_LABELS.iter().enumerate() {
            if !Self::nav_supported(i, caps) {
                continue;
            }
            let nr = [14.0 * s, y, sb_w - 28.0 * s, 32.0 * s];
            let active = active_nav == Some(i);
            let hovered = self.is_hovered(nr);
            if active {
                dl.rect(nr[0], nr[1], nr[2], nr[3], 7.0 * s, sel);
                dl.rect(
                    nr[0],
                    nr[1] + 7.0 * s,
                    3.0 * s,
                    nr[3] - 14.0 * s,
                    1.5 * s,
                    acc,
                );
            } else if hovered {
                dl.rect(nr[0], nr[1], nr[2], nr[3], 7.0 * s, hov);
            }
            draw_icon_centered(
                text,
                dl,
                NAV_ICONS[i],
                nr[0] + 19.0 * s,
                nr[1] + nr[3] * 0.5,
                16.0,
                s,
                if active {
                    acc
                } else if hovered {
                    fg
                } else {
                    mut_fg
                },
            );
            text.draw_line(
                dl,
                if active {
                    FontFace::UiSemiBold
                } else {
                    FontFace::UiRegular
                },
                13.0 * s,
                nr[0] + 35.0 * s,
                nr[1] + 21.0 * s,
                nr[2] - 54.0 * s,
                if active { fg } else { mut_fg },
                label,
            );
            let key_hint = format!("{}", i + 1);
            text.draw_line(
                dl,
                FontFace::Mono,
                10.0 * s,
                nr[0] + nr[2] - 18.0 * s,
                nr[1] + 20.5 * s,
                14.0 * s,
                ph,
                &key_hint,
            );
            self.push_hit(nr, HitTarget::Nav(i));
            y += 36.0 * s;
        }

        // Quick Playlists section (clipped to available middle space)
        let needs_sign_in = !self.status.authenticated && self.connected && !self.bench_mode;
        let show_backend_switcher =
            self.status.authenticated && self.connected && !self.bench_mode;
        let footer_h = if self.bench_mode {
            116.0 * s
        } else if needs_sign_in || show_backend_switcher {
            132.0 * s
        } else {
            94.0 * s
        };
        let pl_top = y + 12.0 * s;
        let pl_bottom = body_h - footer_h;
        if caps.playlists && pl_bottom - pl_top > 56.0 * s && !self.playlists.is_empty() {
            dl.rect(18.0 * s, pl_top, sb_w - 36.0 * s, 1.0 * s, 0.0, bdr);
            text.draw_line(
                dl,
                FontFace::Mono,
                9.5 * s,
                20.0 * s,
                pl_top + 20.0 * s,
                sb_w - 40.0 * s,
                ph,
                "PLAYLISTS",
            );
            let mut py = pl_top + 28.0 * s;
            let playlists_snap = self.playlists.clone();
            for pl in playlists_snap {
                if py + 26.0 * s > pl_bottom {
                    break;
                }
                let pr = [14.0 * s, py, sb_w - 28.0 * s, 26.0 * s];
                let active = matches!(&self.page, Page::PlaylistDetail { id, .. } if *id == pl.id);
                let hov_p = self.is_hovered(pr);
                if active {
                    dl.rect(pr[0], pr[1], pr[2], pr[3], 6.0 * s, sel);
                } else if hov_p {
                    dl.rect(pr[0], pr[1], pr[2], pr[3], 6.0 * s, hov);
                }
                draw_icon_centered(
                    text,
                    dl,
                    Icon::Playlist,
                    pr[0] + 15.0 * s,
                    pr[1] + pr[3] * 0.5,
                    14.0,
                    s,
                    if active { acc } else { mut_fg },
                );
                let dot_reserve = if pl.source.is_some() { 10.0 * s } else { 0.0 };
                text.draw_line(
                    dl,
                    FontFace::UiRegular,
                    12.0 * s,
                    pr[0] + 28.0 * s,
                    pr[1] + 17.5 * s,
                    (pr[2] - 34.0 * s - dot_reserve).max(40.0 * s),
                    if active { acc } else { mut_fg },
                    &pl.name,
                );
                if let Some(src) = pl.source.as_deref() {
                    let dot_sz = 5.0 * s;
                    let dot_col = to_u32(provider_tint(&src.provider, pal.light, pal.acc));
                    dl.rect(
                        pr[0] + pr[2] - 11.0 * s,
                        pr[1] + (pr[3] - dot_sz) * 0.5,
                        dot_sz,
                        dot_sz,
                        dot_sz * 0.5,
                        dot_col,
                    );
                }
                self.push_hit(
                    pr,
                    HitTarget::OpenPlaylist {
                        id: pl.id,
                        name: pl.name,
                    },
                );
                py += 28.0 * s;
            }
        }

        // Sidebar footer buttons: optional Sign In + Queue toggle + Theme switcher (+ bench stats)
        let mut fy = body_h - footer_h + 8.0 * s;
        dl.rect(14.0 * s, fy - 6.0 * s, sb_w - 28.0 * s, 1.0 * s, 0.0, bdr);

        if needs_sign_in {
            let si_r = [14.0 * s, fy, sb_w - 28.0 * s, 32.0 * s];
            let acc_fg = to_u32(pal.acc_fg);
            dl.rect(si_r[0], si_r[1], si_r[2], si_r[3], 7.0 * s, acc);
            draw_icon_centered(
                text,
                dl,
                Icon::BrandMark,
                si_r[0] + 18.0 * s,
                si_r[1] + si_r[3] * 0.5,
                15.0,
                s,
                acc_fg,
            );
            text.draw_line(
                dl,
                FontFace::UiSemiBold,
                12.0 * s,
                si_r[0] + 34.0 * s,
                si_r[1] + 21.0 * s,
                si_r[2] - 44.0 * s,
                acc_fg,
                "Sign In",
            );
            self.push_hit(si_r, HitTarget::OpenLogin);
            fy += 38.0 * s;
        }

        let qr = [14.0 * s, fy, sb_w - 28.0 * s, 32.0 * s];
        let q_hov = self.is_hovered(qr);
        dl.rect_bordered(
            qr[0],
            qr[1],
            qr[2],
            qr[3],
            7.0 * s,
            if self.queue_open {
                sel
            } else if q_hov {
                hov
            } else {
                bg
            },
            1.0 * s,
            if self.queue_open { acc } else { bdr },
        );
        draw_icon_centered(
            text,
            dl,
            Icon::Queue,
            qr[0] + 18.0 * s,
            qr[1] + qr[3] * 0.5,
            16.0,
            s,
            if self.queue_open { acc } else { mut_fg },
        );
        let q_lbl = format!("Queue ({})", self.queue_songs.len());
        text.draw_line(
            dl,
            FontFace::UiSemiBold,
            12.0 * s,
            qr[0] + 34.0 * s,
            qr[1] + 21.0 * s,
            qr[2] - 62.0 * s,
            if self.queue_open { acc } else { fg },
            &q_lbl,
        );
        text.draw_line(
            dl,
            FontFace::Mono,
            10.0 * s,
            qr[0] + qr[2] - 26.0 * s,
            qr[1] + 20.5 * s,
            22.0 * s,
            ph,
            "[Q]",
        );
        self.push_hit(qr, HitTarget::ToggleQueue);

        fy += 38.0 * s;
        let tr = [14.0 * s, fy, sb_w - 28.0 * s, 32.0 * s];
        let t_hov = self.is_hovered(tr);
        dl.rect_bordered(
            tr[0],
            tr[1],
            tr[2],
            tr[3],
            7.0 * s,
            if t_hov { hov } else { bg },
            1.0 * s,
            bdr,
        );
        draw_icon_centered(
            text,
            dl,
            Icon::Theme,
            tr[0] + 18.0 * s,
            tr[1] + tr[3] * 0.5,
            16.0,
            s,
            if t_hov { fg } else { mut_fg },
        );
        // Subtle theme accent swatch dot
        dl.rect(tr[0] + 31.0 * s, tr[1] + 12.0 * s, 8.0 * s, 8.0 * s, 4.0 * s, acc);
        text.draw_line(
            dl,
            FontFace::UiRegular,
            12.0 * s,
            tr[0] + 45.0 * s,
            tr[1] + 21.0 * s,
            tr[2] - 74.0 * s,
            fg,
            self.theme.name(),
        );
        text.draw_line(
            dl,
            FontFace::Mono,
            10.0 * s,
            tr[0] + tr[2] - 26.0 * s,
            tr[1] + 20.5 * s,
            22.0 * s,
            ph,
            "[T]",
        );
        self.push_hit(tr, HitTarget::CycleTheme);

        if self.bench_mode {
            fy += 40.0 * s;
            let stats = format!("{} us | {} prims", self.last_cpu_us, self.last_prims);
            text.draw_line(
                dl,
                FontFace::Mono,
                10.0 * s,
                16.0 * s,
                fy + 10.0 * s,
                sb_w - 32.0 * s,
                mut_fg,
                &stats,
            );
        } else if show_backend_switcher {
            fy += 38.0 * s;
            let sr = [14.0 * s, fy, sb_w - 28.0 * s, 32.0 * s];
            let s_hov = self.is_hovered(sr);
            let omni_on = self.is_omni_active();
            dl.rect_bordered(
                sr[0],
                sr[1],
                sr[2],
                sr[3],
                7.0 * s,
                if self.login_open {
                    sel
                } else if s_hov {
                    hov
                } else if omni_on {
                    to_u32(with_alpha(pal.acc, if pal.light { 0.10 } else { 0.12 }))
                } else {
                    bg
                },
                1.0 * s,
                if self.login_open || s_hov {
                    acc
                } else if omni_on {
                    to_u32(with_alpha(pal.acc, 0.52))
                } else {
                    bdr
                },
            );
            draw_icon_centered(
                text,
                dl,
                Icon::Radio,
                sr[0] + 18.0 * s,
                sr[1] + sr[3] * 0.5,
                15.0,
                s,
                if self.login_open || s_hov || omni_on {
                    acc
                } else {
                    mut_fg
                },
            );
            if omni_on {
                let n_active = self.status.omni_profiles.len();
                let omni_tag = if n_active > 0 {
                    format!("OMNI · {n_active}")
                } else {
                    "OMNI".to_owned()
                };
                let bh = 16.0 * s;
                let bw = measure_source_badge(text, &omni_tag, bh, s);
                let bx = sr[0] + sr[2] - bw - 8.0 * s;
                let by = sr[1] + (sr[3] - bh) * 0.5;
                text.draw_line(
                    dl,
                    FontFace::UiSemiBold,
                    12.0 * s,
                    sr[0] + 34.0 * s,
                    sr[1] + 21.0 * s,
                    (bx - (sr[0] + 34.0 * s) - 6.0 * s).max(40.0 * s),
                    if self.login_open || s_hov { acc } else { fg },
                    "All Providers",
                );
                draw_source_badge(text, dl, &omni_tag, bx, by, bh, "omni", false, pal, s);
            } else {
                let switch_tag = "switch";
                let sw_w = text.measure(FontFace::Mono, 9.5 * s, switch_tag);
                let prov_txt = self
                    .active_provider_name()
                    .unwrap_or("Switch Backend")
                    .to_owned();
                text.draw_line(
                    dl,
                    FontFace::UiSemiBold,
                    12.0 * s,
                    sr[0] + 34.0 * s,
                    sr[1] + 21.0 * s,
                    (sr[2] - 42.0 * s - sw_w - 10.0 * s).max(40.0 * s),
                    if self.login_open { acc } else { fg },
                    &prov_txt,
                );
                text.draw_line(
                    dl,
                    FontFace::Mono,
                    9.5 * s,
                    sr[0] + sr[2] - sw_w - 10.0 * s,
                    sr[1] + 20.5 * s,
                    sw_w + 4.0 * s,
                    if self.login_open || s_hov { acc } else { ph },
                    switch_tag,
                );
            }
            self.push_hit(sr, HitTarget::OpenLogin);
        }
    }

    fn draw_main_content(
        &mut self,
        text: &mut TextEngine,
        dl: &mut DrawList,
        covers: Option<&mut CoverAtlas>,
        pal: &Palette,
        s: f32,
        cover_reqs: &mut usize,
    ) {
        let [mx, my, mw, mh] = self.main_rect;
        let content_a = self.opacity.effective(self.opacity.content, self.focused);
        let mut content_pal = *pal;
        content_pal.bg = with_alpha(pal.bg, content_a);
        content_pal.sec = with_alpha(pal.sec, content_a);
        content_pal.sel = zone_tint(pal.sel, content_a);
        content_pal.hov = zone_tint(pal.hov, content_a);
        let pal = &content_pal;

        let bdr = to_u32(pal.bdr);
        let fg = to_u32(pal.fg);
        let mut_fg = to_u32(pal.mut_fg);
        let acc = to_u32(pal.acc);
        let acc_fg = to_u32(pal.acc_fg);
        let err = to_u32(pal.err);
        let sel = to_u32(pal.sel);

        dl.push_clip(mx, my, mw, mh);
        dl.rect(mx, my, mw, mh, 0.0, to_u32(pal.bg));

        let pad = 28.0 * s;
        let inner_x = mx + pad;
        let inner_w = (mw - pad * 2.0).max(160.0 * s);
        let scroll_px = self.scroll_y * s;
        let mut cursor_y = my + 24.0 * s - scroll_px;
        // Capture start_y BEFORE banners so max_scroll_y includes banner height.
        let start_y = cursor_y;

        // Offline / Reconnecting banner
        if !self.connected && !self.bench_mode {
            let br = [inner_x, cursor_y, inner_w, 44.0 * s];
            dl.rect_bordered(
                br[0],
                br[1],
                br[2],
                br[3],
                8.0 * s,
                to_u32(with_alpha(pal.err, 0.14)),
                1.0 * s,
                to_u32(with_alpha(pal.err, 0.5)),
            );
            text.draw_line(
                dl,
                FontFace::UiSemiBold,
                13.0 * s,
                br[0] + 14.0 * s,
                br[1] + 27.0 * s,
                br[2] - 120.0 * s,
                fg,
                "velplayd offline — waiting for daemon (auto-reconnecting...)",
            );
            let retry_r = [br[0] + br[2] - 96.0 * s, br[1] + 8.0 * s, 84.0 * s, 28.0 * s];
            dl.rect(retry_r[0], retry_r[1], retry_r[2], retry_r[3], 6.0 * s, acc);
            text.draw_line(
                dl,
                FontFace::UiSemiBold,
                12.0 * s,
                retry_r[0] + 16.0 * s,
                retry_r[1] + 19.0 * s,
                retry_r[2] - 16.0 * s,
                acc_fg,
                "Retry",
            );
            self.push_clipped_hit(retry_r, self.main_rect, HitTarget::RetryConnect);
            cursor_y += 56.0 * s;
        }

        // Unauthenticated server notice banner
        if self.connected && !self.status.authenticated && !self.bench_mode {
            let br = [inner_x, cursor_y, inner_w, 44.0 * s];
            dl.rect_bordered(
                br[0],
                br[1],
                br[2],
                br[3],
                8.0 * s,
                to_u32(with_alpha(pal.acc, 0.14)),
                1.0 * s,
                to_u32(with_alpha(pal.acc, 0.5)),
            );
            let unauth_msg = self.unauth_banner_text();
            text.draw_line(
                dl,
                FontFace::UiSemiBold,
                13.0 * s,
                br[0] + 14.0 * s,
                br[1] + 27.0 * s,
                br[2] - 120.0 * s,
                fg,
                &unauth_msg,
            );
            let sign_r = [br[0] + br[2] - 96.0 * s, br[1] + 8.0 * s, 84.0 * s, 28.0 * s];
            dl.rect(sign_r[0], sign_r[1], sign_r[2], sign_r[3], 14.0 * s, acc);
            let sw = text.measure(FontFace::UiSemiBold, 12.0 * s, "Sign In");
            text.draw_line(
                dl,
                FontFace::UiSemiBold,
                12.0 * s,
                sign_r[0] + ((sign_r[2] - sw) * 0.5).max(8.0 * s),
                sign_r[1] + 19.0 * s,
                sign_r[2] - 12.0 * s,
                acc_fg,
                "Sign In",
            );
            self.push_clipped_hit(sign_r, self.main_rect, HitTarget::OpenLogin);
            cursor_y += 56.0 * s;
        }

        // Error / Auth notice banner
        if let Some(err_msg) = self.error_banner.clone() {
            let br = [inner_x, cursor_y, inner_w, 42.0 * s];
            dl.rect_bordered(
                br[0],
                br[1],
                br[2],
                br[3],
                8.0 * s,
                to_u32(with_alpha(pal.err, 0.14)),
                1.0 * s,
                err,
            );
            text.draw_line(
                dl,
                FontFace::UiRegular,
                12.5 * s,
                br[0] + 14.0 * s,
                br[1] + 26.0 * s,
                br[2] - 104.0 * s,
                fg,
                &err_msg,
            );
            let dis_r = [br[0] + br[2] - 84.0 * s, br[1] + 7.0 * s, 72.0 * s, 28.0 * s];
            dl.rect_bordered(dis_r[0], dis_r[1], dis_r[2], dis_r[3], 6.0 * s, sel, 1.0 * s, bdr);
            text.draw_line(
                dl,
                FontFace::UiRegular,
                11.5 * s,
                dis_r[0] + 12.0 * s,
                dis_r[1] + 18.5 * s,
                dis_r[2] - 12.0 * s,
                mut_fg,
                "Dismiss",
            );
            self.push_clipped_hit(dis_r, self.main_rect, HitTarget::DismissError);
            cursor_y += 54.0 * s;
        }

        let page = self.page.clone();
        match page {
            Page::Home => {
                cursor_y = self.draw_page_home(
                    text, dl, covers, pal, inner_x, cursor_y, inner_w, s, cover_reqs,
                );
            }
            Page::Artists => {
                cursor_y = self.draw_page_artists(
                    text, dl, covers, pal, inner_x, cursor_y, inner_w, s, cover_reqs,
                );
            }
            Page::Albums => {
                cursor_y = self.draw_page_albums(
                    text, dl, covers, pal, inner_x, cursor_y, inner_w, s, cover_reqs,
                );
            }
            Page::Starred => {
                cursor_y = self.draw_page_starred(
                    text, dl, covers, pal, inner_x, cursor_y, inner_w, s, cover_reqs,
                );
            }
            Page::Radio => {
                cursor_y = self.draw_page_radio(text, dl, pal, inner_x, cursor_y, inner_w, s);
            }
            Page::Playlists => {
                cursor_y = self.draw_page_playlists(text, dl, pal, inner_x, cursor_y, inner_w, s);
            }
            Page::AlbumDetail(id) => {
                cursor_y = self.draw_page_album_detail(
                    text, dl, covers, pal, &id, inner_x, cursor_y, inner_w, s, cover_reqs,
                );
            }
            Page::ArtistDetail(id) => {
                cursor_y = self.draw_page_artist_detail(
                    text, dl, covers, pal, &id, inner_x, cursor_y, inner_w, s, cover_reqs,
                );
            }
            Page::PlaylistDetail { id, name } => {
                cursor_y = self.draw_page_playlist_detail(
                    text, dl, covers, pal, &id, &name, inner_x, cursor_y, inner_w, s, cover_reqs,
                );
            }
            Page::Search => {
                cursor_y = self.draw_page_search(
                    text, dl, covers, pal, inner_x, cursor_y, inner_w, s, cover_reqs,
                );
            }
        }

        let total_content_px = (cursor_y - start_y) + 64.0 * s;
        self.max_scroll_y = ((total_content_px - mh) / s).max(0.0);
        self.scroll_y = self.scroll_y.clamp(0.0, self.max_scroll_y);

        // Draggable vertical scrollbar (12*s hit strip pushed AFTER rows/cards)
        if self.max_scroll_y > 0.0 {
            let track_y = my + 8.0 * s;
            let track_h = (mh - 16.0 * s).max(20.0 * s);
            let frac = (mh / total_content_px.max(mh)).clamp(0.08, 1.0);
            let thumb_h = (track_h * frac).max(24.0 * s).min(track_h);
            let pos = (self.scroll_y / self.max_scroll_y).clamp(0.0, 1.0);
            let thumb_y = track_y + pos * (track_h - thumb_h);
            let hit_rect = [mx + mw - 12.0 * s, track_y, 12.0 * s, track_h];
            let sb = ScrollbarGeom {
                track_y,
                track_h,
                thumb_y,
                thumb_h,
                hit_rect,
            };
            self.main_scrollbar = Some(sb);
            let is_drag = self.render_layer == self.active_layer()
                && matches!(self.drag_mode, DragMode::MainScrollbar { .. });
            let is_hov = self.is_hovered(sb.hit_rect);
            let thumb_w = if is_drag || is_hov { 6.0 * s } else { 4.0 * s };
            let thumb_x = mx + mw - thumb_w - 3.0 * s;
            let thumb_col = if is_drag {
                acc
            } else if is_hov {
                to_u32(with_alpha(pal.mut_fg, 0.72))
            } else {
                to_u32(with_alpha(pal.mut_fg, 0.35))
            };
            dl.rect(thumb_x, thumb_y, thumb_w, thumb_h, thumb_w * 0.5, thumb_col);
            self.push_hit(sb.hit_rect, HitTarget::MainScrollbar);
        }

        // #5 Header Scanline Sweep on page switch / search (0..180ms)
        if !self.bench_mode {
            let t = self
                .now
                .saturating_duration_since(self.page_switch_at)
                .as_secs_f32()
                / 0.18;
            if t < 1.0 {
                let sweep_w = (mw * t).max(1.0);
                dl.rect(
                    mx,
                    my,
                    sweep_w,
                    1.5 * s,
                    0.0,
                    to_u32(with_alpha(pal.acc, 0.32 * (1.0 - t * 0.6))),
                );
                let tip_w = (56.0 * s).min(sweep_w);
                dl.rect(
                    mx + sweep_w - tip_w,
                    my,
                    tip_w,
                    2.0 * s,
                    0.0,
                    to_u32(with_alpha(pal.acc, 0.92 * (1.0 - t * 0.4))),
                );
                self.visible_shimmers += 1;
            }
        }

        dl.pop_clip();
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_page_home(
        &mut self,
        text: &mut TextEngine,
        dl: &mut DrawList,
        mut covers: Option<&mut CoverAtlas>,
        pal: &Palette,
        x: f32,
        mut y: f32,
        w: f32,
        s: f32,
        cover_reqs: &mut usize,
    ) -> f32 {
        let fg = to_u32(pal.fg);
        let mut_fg = to_u32(pal.mut_fg);
        text.draw_line(dl, FontFace::Display, 28.0 * s, x, y + 28.0 * s, w, fg, "Listen Now");
        y += 42.0 * s;
        let subtitle = self.home_subtitle_text();
        text.draw_line(
            dl,
            FontFace::UiRegular,
            13.0 * s,
            x,
            y + 12.0 * s,
            w,
            mut_fg,
            &subtitle,
        );
        y += 28.0 * s;

        let mut home_counts: HashMap<String, usize> = HashMap::new();
        let mut home_seen: HashSet<&str> = HashSet::new();
        for al in self
            .home
            .recent
            .iter()
            .chain(self.home.newest.iter())
            .chain(self.home.frequent.iter())
            .chain(self.home.random.iter())
            .chain(self.home_explore_albums.iter())
        {
            if home_seen.insert(al.id.as_str())
                && let Some(src) = al.source.as_deref()
            {
                *home_counts.entry(src.profile_id.clone()).or_insert(0) += 1;
            }
        }
        let home_total = home_seen.len();
        let home_filter = self.home_source_filter.clone();
        y = self.draw_source_filter_bar(
            text,
            dl,
            pal,
            SourceFilterSeam::Home,
            home_filter.as_deref(),
            Some((home_total, &home_counts)),
            x,
            y,
            w,
            s,
        );

        let recent: Vec<Album> = self
            .home
            .recent
            .iter()
            .filter(|a| Self::matches_source_filter(a.source.as_deref(), home_filter.as_deref()))
            .cloned()
            .collect();
        let newest: Vec<Album> = self
            .home
            .newest
            .iter()
            .filter(|a| Self::matches_source_filter(a.source.as_deref(), home_filter.as_deref()))
            .cloned()
            .collect();
        let frequent: Vec<Album> = self
            .home
            .frequent
            .iter()
            .filter(|a| Self::matches_source_filter(a.source.as_deref(), home_filter.as_deref()))
            .cloned()
            .collect();
        let random: Vec<Album> = self
            .home
            .random
            .iter()
            .filter(|a| Self::matches_source_filter(a.source.as_deref(), home_filter.as_deref()))
            .cloned()
            .collect();
        let explore: Vec<Album> = self
            .home_explore_albums
            .iter()
            .filter(|a| Self::matches_source_filter(a.source.as_deref(), home_filter.as_deref()))
            .cloned()
            .collect();

        if recent.is_empty()
            && newest.is_empty()
            && frequent.is_empty()
            && random.is_empty()
            && explore.is_empty()
            && !self.home_explore_loading
        {
            if self.connected && !self.bench_mode && !self.home_loaded {
                return self.draw_skeleton_album_grid(
                    text,
                    dl,
                    pal,
                    x,
                    y,
                    w,
                    s,
                    "fetching home shelves...",
                );
            }
            let msg = if !self.connected {
                "Waiting for velplayd connection...".to_owned()
            } else if home_filter.is_some() {
                "No home albums from this provider yet.".to_owned()
            } else {
                self.home_empty_text()
            };
            self.draw_empty_state(text, dl, pal, x, y, w, s, &msg);
            return y + 120.0 * s;
        }

        let shelves = [
            ("Recently Played", &recent),
            ("Newest Additions", &newest),
            ("Most Played", &frequent),
            ("Discover", &random),
        ];
        for (title, albums) in shelves {
            if albums.is_empty() {
                continue;
            }
            text.draw_line(dl, FontFace::UiSemiBold, 16.0 * s, x, y + 18.0 * s, w, fg, title);
            y += 30.0 * s;
            y = self.draw_album_grid(
                text,
                dl,
                covers.as_deref_mut(),
                pal,
                albums,
                x,
                y,
                w,
                s,
                cover_reqs,
                None,
            );
            y += 22.0 * s;
        }

        if !explore.is_empty() || self.home_explore_loading {
            text.draw_line(
                dl,
                FontFace::UiSemiBold,
                16.0 * s,
                x,
                y + 18.0 * s,
                w,
                fg,
                "Explore Library",
            );
            y += 30.0 * s;
            if !explore.is_empty() {
                y = self.draw_album_grid(
                    text,
                    dl,
                    covers,
                    pal,
                    &explore,
                    x,
                    y,
                    w,
                    s,
                    cover_reqs,
                    None,
                );
            }
            if self.home_explore_loading {
                y = self.draw_loading_footer(text, dl, pal, x, y, w, s, "Loading more...");
            }
        }
        y
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_page_artists(
        &mut self,
        text: &mut TextEngine,
        dl: &mut DrawList,
        mut covers: Option<&mut CoverAtlas>,
        pal: &Palette,
        x: f32,
        mut y: f32,
        w: f32,
        s: f32,
        cover_reqs: &mut usize,
    ) -> f32 {
        let fg = to_u32(pal.fg);
        let mut_fg = to_u32(pal.mut_fg);
        let sel = to_u32(pal.sel);
        let hov = to_u32(pal.hov);
        let acc = to_u32(pal.acc);
        let bdr = to_u32(pal.bdr);

        let mut artist_counts: HashMap<String, usize> = HashMap::new();
        for ar in &self.artists {
            if let Some(src) = ar.source.as_deref() {
                *artist_counts.entry(src.profile_id.clone()).or_insert(0) += 1;
            }
        }
        let artist_filter = self.artists_source_filter.clone();
        let artists: Vec<Artist> = self
            .artists
            .iter()
            .filter(|a| Self::matches_source_filter(a.source.as_deref(), artist_filter.as_deref()))
            .cloned()
            .collect();

        let title = format!("Artists ({})", artists.len());
        text.draw_line(dl, FontFace::Display, 28.0 * s, x, y + 28.0 * s, w, fg, &title);
        y += 44.0 * s;
        y = self.draw_source_filter_bar(
            text,
            dl,
            pal,
            SourceFilterSeam::Artists,
            artist_filter.as_deref(),
            Some((self.artists.len(), &artist_counts)),
            x,
            y,
            w,
            s,
        );

        if artists.is_empty() {
            if self.connected && !self.bench_mode && !self.artists_loaded {
                return self.draw_skeleton_list(text, dl, pal, x, y, w, s, "fetching artists...", 8);
            }
            let msg = if artist_filter.is_some() {
                "No artists from this provider."
            } else {
                "No artists in library."
            };
            self.draw_empty_state(text, dl, pal, x, y, w, s, msg);
            return y + 120.0 * s;
        }

        let row_h = 50.0 * s;
        let view_top = self.main_rect[1];
        let view_bot = view_top + self.main_rect[3];
        let phase = self.shimmer_phase;
        let mut new_stagger = 0usize;

        for (i, artist) in artists.iter().enumerate() {
            let ry = y + i as f32 * row_h;
            if ry + row_h >= view_top - 48.0 * s && ry <= view_bot + 48.0 * s {
                let rr = [x, ry + 2.0 * s, w, row_h - 4.0 * s];
                let key = hash_key("artist", &artist.id);
                let p = self.next_item_reveal(key, &mut new_stagger, 0.24);
                let is_sel = i == self.selected_idx;
                let is_hov = self.is_hovered_clipped(rr, self.main_rect);
                if is_sel {
                    dl.rect_bordered(rr[0], rr[1], rr[2], rr[3], 8.0 * s, sel, 1.0 * s, acc);
                } else if p < 1.0 {
                    let pulse_bdr = to_u32(with_alpha(pal.acc, (1.0 - p) * 0.42));
                    dl.rect_bordered(
                        rr[0],
                        rr[1],
                        rr[2],
                        rr[3],
                        8.0 * s,
                        if is_hov { hov } else { 0 },
                        1.0 * s,
                        pulse_bdr,
                    );
                } else if is_hov {
                    dl.rect(rr[0], rr[1], rr[2], rr[3], 8.0 * s, hov);
                }

                let av_sz = 34.0 * s;
                self.draw_cover_tile(
                    text,
                    dl,
                    covers.as_deref_mut(),
                    pal,
                    artist.cover_art.as_deref(),
                    &artist.name,
                    Icon::Artist,
                    rr[0] + 10.0 * s,
                    rr[1] + 6.0 * s,
                    av_sz,
                    8.0 * s,
                    s,
                    cover_reqs,
                );

                let badge_reserve = if let Some(src) = artist.source.as_deref() {
                    let btxt = source_badge_text(src, &self.status.omni_profiles);
                    let bh = 16.0 * s;
                    let bw = measure_source_badge(text, &btxt, bh, s);
                    let bx = rr[0] + w - 118.0 * s - bw - 10.0 * s;
                    let by = rr[1] + (rr[3] - bh) * 0.5;
                    if bx > rr[0] + 120.0 * s {
                        draw_source_badge(text, dl, &btxt, bx, by, bh, &src.provider, false, pal, s);
                        bw + 14.0 * s
                    } else {
                        0.0
                    }
                } else {
                    0.0
                };

                draw_shimmer_line(
                    text,
                    dl,
                    FontFace::UiSemiBold,
                    14.0 * s,
                    rr[0] + 56.0 * s,
                    rr[1] + 28.0 * s,
                    (w - 190.0 * s - badge_reserve).max(60.0 * s),
                    fg,
                    pal,
                    key,
                    phase,
                    p,
                    &artist.name,
                );
                let count_s = if artist.album_count == 1 {
                    "1 album".to_owned()
                } else {
                    format!("{} albums", artist.album_count)
                };
                draw_shimmer_line(
                    text,
                    dl,
                    FontFace::Mono,
                    11.5 * s,
                    rr[0] + w - 118.0 * s,
                    rr[1] + 28.0 * s,
                    90.0 * s,
                    mut_fg,
                    pal,
                    key ^ 0x55AA,
                    phase,
                    p,
                    &count_s,
                );
                if self.item_caps(artist.source.as_deref()).starred && artist.starred {
                    draw_icon_centered(
                        text,
                        dl,
                        Icon::Starred,
                        rr[0] + w - 18.0 * s,
                        rr[1] + rr[3] * 0.5,
                        15.0,
                        s,
                        acc,
                    );
                }
                dl.rect(rr[0] + 56.0 * s, ry + row_h - 1.0 * s, (w - 64.0 * s).max(0.0), 1.0 * s, 0.0, to_u32(with_alpha(pal.bdr, 0.45)));
                let _ = bdr;
                self.push_clipped_hit(rr, self.main_rect, HitTarget::OpenArtist(artist.id.clone()));
            }
        }
        y + artists.len() as f32 * row_h
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_page_albums(
        &mut self,
        text: &mut TextEngine,
        dl: &mut DrawList,
        covers: Option<&mut CoverAtlas>,
        pal: &Palette,
        x: f32,
        mut y: f32,
        w: f32,
        s: f32,
        cover_reqs: &mut usize,
    ) -> f32 {
        let fg = to_u32(pal.fg);
        let mut_fg = to_u32(pal.mut_fg);
        let acc = to_u32(pal.acc);
        let acc_fg = to_u32(pal.acc_fg);
        let sel = to_u32(pal.sel);
        let hov = to_u32(pal.hov);
        let bdr = to_u32(pal.bdr);

        text.draw_line(dl, FontFace::Display, 28.0 * s, x, y + 28.0 * s, w, fg, "Albums");
        y += 42.0 * s;

        // Sort pills
        let mut px = x;
        for sort in AlbumSort::ALL {
            let lbl = sort.label();
            let tw = text.measure(FontFace::UiSemiBold, 12.0 * s, lbl);
            let pr = [px, y, tw + 24.0 * s, 28.0 * s];
            let active = self.album_sort == sort;
            let hovered = self.is_hovered_clipped(pr, self.main_rect);
            if active {
                dl.rect(pr[0], pr[1], pr[2], pr[3], 14.0 * s, acc);
            } else {
                dl.rect_bordered(
                    pr[0],
                    pr[1],
                    pr[2],
                    pr[3],
                    14.0 * s,
                    if hovered { hov } else { sel },
                    1.0 * s,
                    bdr,
                );
            }
            text.draw_line(
                dl,
                FontFace::UiSemiBold,
                12.0 * s,
                pr[0] + 12.0 * s,
                pr[1] + 18.5 * s,
                tw + 4.0 * s,
                if active { acc_fg } else { mut_fg },
                lbl,
            );
            self.push_clipped_hit(pr, self.main_rect, HitTarget::SelectAlbumSort(sort));
            px += pr[2] + 8.0 * s;
        }
        y += 38.0 * s;

        let albums_filter = self.albums_source_filter.clone();
        y = self.draw_source_filter_bar(
            text,
            dl,
            pal,
            SourceFilterSeam::Albums,
            albums_filter.as_deref(),
            None,
            x,
            y,
            w,
            s,
        );
        if !self.is_omni_active() {
            y += 4.0 * s;
        }

        let albums = self.albums.clone();
        if albums.is_empty() {
            if self.connected && !self.bench_mode && (self.albums_loading || !self.albums_loaded) {
                return self.draw_skeleton_album_grid(
                    text,
                    dl,
                    pal,
                    x,
                    y,
                    w,
                    s,
                    "fetching albums...",
                );
            }
            self.draw_empty_state(text, dl, pal, x, y, w, s, "No albums found.");
            return y + 120.0 * s;
        }

        y = self.draw_album_grid(
            text,
            dl,
            covers,
            pal,
            &albums,
            x,
            y,
            w,
            s,
            cover_reqs,
            Some(self.selected_idx),
        );

        if self.albums_loading {
            y = self.draw_loading_footer(text, dl, pal, x, y, w, s, "Loading more...");
        }

        y
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_page_starred(
        &mut self,
        text: &mut TextEngine,
        dl: &mut DrawList,
        covers: Option<&mut CoverAtlas>,
        pal: &Palette,
        x: f32,
        mut y: f32,
        w: f32,
        s: f32,
        cover_reqs: &mut usize,
    ) -> f32 {
        let fg = to_u32(pal.fg);
        let mut starred_counts: HashMap<String, usize> = HashMap::new();
        for song in &self.starred {
            if let Some(src) = song.source.as_deref() {
                *starred_counts.entry(src.profile_id.clone()).or_insert(0) += 1;
            }
        }
        let starred_filter = self.starred_source_filter.clone();
        let songs: Vec<Song> = self
            .starred
            .iter()
            .filter(|song| {
                Self::matches_source_filter(song.source.as_deref(), starred_filter.as_deref())
            })
            .cloned()
            .collect();

        let title = format!("Starred ({})", songs.len());
        text.draw_line(dl, FontFace::Display, 28.0 * s, x, y + 28.0 * s, w, fg, &title);
        y += 44.0 * s;

        let play_r =
            self.draw_pill_button(text, dl, pal, x, y, Some(Icon::Play), "Play All", true, s);
        self.push_clipped_hit(
            play_r,
            self.main_rect,
            HitTarget::PlayStarred {
                start: 0,
                shuffle: false,
            },
        );
        let shuf_r = self.draw_pill_button(
            text,
            dl,
            pal,
            play_r[0] + play_r[2] + 10.0 * s,
            y,
            Some(Icon::Shuffle),
            "Shuffle",
            false,
            s,
        );
        self.push_clipped_hit(
            shuf_r,
            self.main_rect,
            HitTarget::PlayStarred {
                start: 0,
                shuffle: true,
            },
        );
        y += 44.0 * s;
        y = self.draw_source_filter_bar(
            text,
            dl,
            pal,
            SourceFilterSeam::Starred,
            starred_filter.as_deref(),
            Some((self.starred.len(), &starred_counts)),
            x,
            y,
            w,
            s,
        );

        if songs.is_empty() {
            if self.connected && !self.bench_mode && !self.starred_loaded {
                return self.draw_skeleton_list(
                    text,
                    dl,
                    pal,
                    x,
                    y,
                    w,
                    s,
                    "fetching starred tracks...",
                    8,
                );
            }
            let msg = if starred_filter.is_some() {
                "No starred tracks from this provider."
            } else {
                "No starred tracks yet. Press S or click the star on any track."
            };
            self.draw_empty_state(text, dl, pal, x, y, w, s, msg);
            return y + 120.0 * s;
        }

        self.draw_song_table(
            text,
            dl,
            covers,
            pal,
            &songs,
            x,
            y,
            w,
            s,
            cover_reqs,
            true,
            |idx| HitTarget::PlayStarred {
                start: idx,
                shuffle: false,
            },
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_page_radio(
        &mut self,
        text: &mut TextEngine,
        dl: &mut DrawList,
        pal: &Palette,
        x: f32,
        mut y: f32,
        w: f32,
        s: f32,
    ) -> f32 {
        let fg = to_u32(pal.fg);
        let mut_fg = to_u32(pal.mut_fg);
        let sel = to_u32(pal.sel);
        let hov = to_u32(pal.hov);
        let bdr = to_u32(pal.bdr);
        let acc = to_u32(pal.acc);
        let ok = to_u32(pal.ok);

        text.draw_line(dl, FontFace::Display, 28.0 * s, x, y + 28.0 * s, w, fg, "Internet Radio");
        y += 44.0 * s;

        let mut radio_counts: HashMap<String, usize> = HashMap::new();
        for st in &self.stations {
            if let Some(src) = st.source.as_deref() {
                *radio_counts.entry(src.profile_id.clone()).or_insert(0) += 1;
            }
        }
        let radio_filter = self.radio_source_filter.clone();
        y = self.draw_source_filter_bar(
            text,
            dl,
            pal,
            SourceFilterSeam::Radio,
            radio_filter.as_deref(),
            Some((self.stations.len(), &radio_counts)),
            x,
            y,
            w,
            s,
        );

        let stations: Vec<Station> = self
            .stations
            .iter()
            .filter(|st| {
                Self::matches_source_filter(st.source.as_deref(), radio_filter.as_deref())
            })
            .cloned()
            .collect();
        if stations.is_empty() {
            if self.connected && !self.bench_mode && !self.stations_loaded {
                return self.draw_skeleton_list(
                    text,
                    dl,
                    pal,
                    x,
                    y,
                    w,
                    s,
                    "fetching radio stations...",
                    8,
                );
            }
            let radio_empty = if radio_filter.is_some() {
                "No radio stations from this provider.".to_owned()
            } else {
                self.radio_empty_text()
            };
            self.draw_empty_state(text, dl, pal, x, y, w, s, &radio_empty);
            return y + 120.0 * s;
        }

        let live_name = self.status.radio.as_ref().map(|r| r.station.clone());
        let row_h = 66.0 * s;
        let view_top = self.main_rect[1];
        let view_bot = view_top + self.main_rect[3];
        let phase = self.shimmer_phase;
        let mut new_stagger = 0usize;
        for (i, st) in stations.iter().enumerate() {
            let ry = y + i as f32 * row_h;
            if ry + row_h < view_top - 48.0 * s || ry > view_bot + 48.0 * s {
                continue;
            }
            let rr = [x, ry, w, 58.0 * s];
            let key = hash_key("radio", &st.id);
            let p = self.next_item_reveal(key, &mut new_stagger, 0.24);
            let is_live = live_name.as_deref() == Some(st.name.as_str());
            let is_sel = i == self.selected_idx;
            let is_hov = self.is_hovered_clipped(rr, self.main_rect);
            let border_col = if is_live || is_sel {
                acc
            } else if p < 1.0 {
                to_u32(mix_rgba(pal.bdr, pal.acc, (1.0 - p) * 0.45))
            } else {
                bdr
            };
            dl.rect_bordered(
                rr[0],
                rr[1],
                rr[2],
                rr[3],
                9.0 * s,
                if is_live || is_sel {
                    sel
                } else if is_hov {
                    hov
                } else {
                    to_u32(pal.sec)
                },
                1.0 * s,
                border_col,
            );
            dl.rect(
                rr[0] + 12.0 * s,
                rr[1] + 11.0 * s,
                36.0 * s,
                36.0 * s,
                8.0 * s,
                to_u32(with_alpha(pal.acc, 0.18)),
            );
            draw_icon_centered(
                text,
                dl,
                Icon::Radio,
                rr[0] + 30.0 * s,
                rr[1] + 29.0 * s,
                18.0,
                s,
                acc,
            );
            let right_edge = if is_live {
                rr[0] + w - 58.0 * s
            } else {
                rr[0] + w - 14.0 * s
            };
            let text_right = if let Some(src) = st.source.as_deref() {
                let btxt = source_badge_text(src, &self.status.omni_profiles);
                let bh = 16.0 * s;
                let bw = measure_source_badge(text, &btxt, bh, s);
                let bx = if is_live {
                    right_edge - bw - 10.0 * s
                } else {
                    right_edge - bw
                };
                let by = rr[1] + (rr[3] - bh) * 0.5;
                if bx > rr[0] + 130.0 * s {
                    draw_source_badge(text, dl, &btxt, bx, by, bh, &src.provider, false, pal, s);
                    bx - 10.0 * s
                } else {
                    right_edge - 10.0 * s
                }
            } else {
                rr[0] + w - 88.0 * s
            };
            let text_max_w = (text_right - (rr[0] + 62.0 * s)).max(60.0 * s);
            draw_shimmer_line(
                text,
                dl,
                FontFace::UiSemiBold,
                14.5 * s,
                rr[0] + 62.0 * s,
                rr[1] + 26.0 * s,
                text_max_w,
                if is_live { acc } else { fg },
                pal,
                key,
                phase,
                p,
                &st.name,
            );
            let sub_p = ((p - 0.10) / 0.90).clamp(0.0, 1.0);
            draw_shimmer_line(
                text,
                dl,
                FontFace::Mono,
                11.0 * s,
                rr[0] + 62.0 * s,
                rr[1] + 45.0 * s,
                text_max_w,
                mut_fg,
                pal,
                key ^ 0x33CC,
                phase,
                sub_p,
                &st.stream_url,
            );
            if is_live {
                text.draw_line(
                    dl,
                    FontFace::Mono,
                    11.0 * s,
                    rr[0] + w - 58.0 * s,
                    rr[1] + 34.0 * s,
                    48.0 * s,
                    ok,
                    "LIVE",
                );
            }
            self.push_clipped_hit(rr, self.main_rect, HitTarget::PlayStation(st.id.clone()));
        }
        y + stations.len() as f32 * row_h
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_page_playlists(
        &mut self,
        text: &mut TextEngine,
        dl: &mut DrawList,
        pal: &Palette,
        x: f32,
        mut y: f32,
        w: f32,
        s: f32,
    ) -> f32 {
        let fg = to_u32(pal.fg);
        let mut_fg = to_u32(pal.mut_fg);
        let sel = to_u32(pal.sel);
        let hov = to_u32(pal.hov);
        let bdr = to_u32(pal.bdr);
        let acc = to_u32(pal.acc);

        let mut pl_counts: HashMap<String, usize> = HashMap::new();
        for pl in &self.playlists {
            if let Some(src) = pl.source.as_deref() {
                *pl_counts.entry(src.profile_id.clone()).or_insert(0) += 1;
            }
        }
        let pl_filter = self.playlists_source_filter.clone();
        let playlists: Vec<Playlist> = self
            .playlists
            .iter()
            .filter(|pl| Self::matches_source_filter(pl.source.as_deref(), pl_filter.as_deref()))
            .cloned()
            .collect();

        let title = format!("Playlists ({})", playlists.len());
        text.draw_line(dl, FontFace::Display, 28.0 * s, x, y + 28.0 * s, w, fg, &title);
        y += 44.0 * s;
        y = self.draw_source_filter_bar(
            text,
            dl,
            pal,
            SourceFilterSeam::Playlists,
            pl_filter.as_deref(),
            Some((self.playlists.len(), &pl_counts)),
            x,
            y,
            w,
            s,
        );

        if playlists.is_empty() {
            if self.connected && !self.bench_mode && !self.playlists_loaded {
                return self.draw_skeleton_list(
                    text,
                    dl,
                    pal,
                    x,
                    y,
                    w,
                    s,
                    "fetching playlists...",
                    8,
                );
            }
            let msg = if pl_filter.is_some() {
                "No playlists from this provider."
            } else {
                "No playlists found."
            };
            self.draw_empty_state(text, dl, pal, x, y, w, s, msg);
            return y + 120.0 * s;
        }

        let row_h = 60.0 * s;
        let view_top = self.main_rect[1];
        let view_bot = view_top + self.main_rect[3];
        let phase = self.shimmer_phase;
        let mut new_stagger = 0usize;
        for (i, pl) in playlists.iter().enumerate() {
            let ry = y + i as f32 * row_h;
            if ry + row_h < view_top - 48.0 * s || ry > view_bot + 48.0 * s {
                continue;
            }
            let rr = [x, ry, w, 52.0 * s];
            let key = hash_key("playlist", &pl.id);
            let p = self.next_item_reveal(key, &mut new_stagger, 0.24);
            let is_sel = i == self.selected_idx;
            let is_hov = self.is_hovered_clipped(rr, self.main_rect);
            let border_col = if is_sel {
                acc
            } else if p < 1.0 {
                to_u32(mix_rgba(pal.bdr, pal.acc, (1.0 - p) * 0.45))
            } else {
                bdr
            };
            dl.rect_bordered(
                rr[0],
                rr[1],
                rr[2],
                rr[3],
                8.0 * s,
                if is_sel {
                    sel
                } else if is_hov {
                    hov
                } else {
                    to_u32(pal.sec)
                },
                1.0 * s,
                border_col,
            );
            dl.rect(
                rr[0] + 10.0 * s,
                rr[1] + 9.0 * s,
                34.0 * s,
                34.0 * s,
                7.0 * s,
                to_u32(with_alpha(pal.acc, 0.14)),
            );
            draw_icon_centered(
                text,
                dl,
                Icon::Playlist,
                rr[0] + 27.0 * s,
                rr[1] + 26.0 * s,
                16.0,
                s,
                acc,
            );
            let badge_reserve = if let Some(src) = pl.source.as_deref() {
                let btxt = source_badge_text(src, &self.status.omni_profiles);
                let bh = 16.0 * s;
                let bw = measure_source_badge(text, &btxt, bh, s);
                let bx = rr[0] + w - 110.0 * s - bw - 10.0 * s;
                let by = rr[1] + (rr[3] - bh) * 0.5;
                if bx > rr[0] + 120.0 * s {
                    draw_source_badge(text, dl, &btxt, bx, by, bh, &src.provider, false, pal, s);
                    bw + 14.0 * s
                } else {
                    0.0
                }
            } else {
                0.0
            };
            draw_shimmer_line(
                text,
                dl,
                FontFace::UiSemiBold,
                14.5 * s,
                rr[0] + 56.0 * s,
                rr[1] + 31.0 * s,
                (w - 180.0 * s - badge_reserve).max(60.0 * s),
                fg,
                pal,
                key,
                phase,
                p,
                &pl.name,
            );
            let cnt = format!("{} tracks", pl.song_count);
            draw_shimmer_line(
                text,
                dl,
                FontFace::Mono,
                11.5 * s,
                rr[0] + w - 110.0 * s,
                rr[1] + 31.0 * s,
                96.0 * s,
                mut_fg,
                pal,
                key ^ 0x6699,
                phase,
                p,
                &cnt,
            );
            self.push_clipped_hit(
                rr,
                self.main_rect,
                HitTarget::OpenPlaylist {
                    id: pl.id.clone(),
                    name: pl.name.clone(),
                },
            );
        }
        y + playlists.len() as f32 * row_h
    }

    /// Returns the scrolling top Y edge for a detail-page hero header wash.
    fn detail_wash_top(&self, page_y: f32, s: f32) -> f32 {
        let has_banner = (!self.connected && !self.bench_mode)
            || (self.connected && !self.status.authenticated && !self.bench_mode)
            || self.error_banner.is_some();
        if has_banner {
            page_y - 8.0 * s
        } else {
            page_y - 24.0 * s
        }
    }

    /// Emits a subtle scrolling hero header wash (`mix_rgba(bg, acc, ...)` -> `bg`)
    /// across the full main viewport width ending at a 1px `pal.bdr` hairline divider.
    fn draw_detail_hero_wash(
        &self,
        dl: &mut DrawList,
        pal: &Palette,
        top_y: f32,
        divider_y: f32,
        s: f32,
    ) {
        let [mx, _, mw, _] = self.main_rect;
        let h = (divider_y - top_y).max(1.0);
        let top = to_u32(mix_rgba(
            pal.bg,
            pal.acc,
            if pal.light { 0.05 } else { 0.07 },
        ));
        let bot = to_u32(pal.bg);
        dl.gradient(mx, top_y, mw, h, 0.0, top, bot);
        dl.rect(mx, divider_y, mw, 1.0 * s, 0.0, to_u32(pal.bdr));
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_page_album_detail(
        &mut self,
        text: &mut TextEngine,
        dl: &mut DrawList,
        mut covers: Option<&mut CoverAtlas>,
        pal: &Palette,
        album_id: &str,
        x: f32,
        mut y: f32,
        w: f32,
        s: f32,
        cover_reqs: &mut usize,
    ) -> f32 {
        let fg = to_u32(pal.fg);
        let mut_fg = to_u32(pal.mut_fg);
        let acc = to_u32(pal.acc);

        let Some(detail) = self.album_detail.clone().filter(|d| d.album.id == album_id) else {
            let back_r =
                self.draw_pill_button(text, dl, pal, x, y, Some(Icon::Back), "Back", false, s);
            self.push_clipped_hit(back_r, self.main_rect, HitTarget::GoBack);
            y += 42.0 * s;
            return self.draw_skeleton_detail(text, dl, pal, x, y, w, s, "fetching album...", false);
        };

        let art_sz = 164.0 * s;
        let wash_top = self.detail_wash_top(y, s);
        let divider_y = y + 42.0 * s + art_sz + 20.0 * s;
        self.draw_detail_hero_wash(dl, pal, wash_top, divider_y, s);

        let back_r = self.draw_pill_button(text, dl, pal, x, y, Some(Icon::Back), "Back", false, s);
        self.push_clipped_hit(back_r, self.main_rect, HitTarget::GoBack);
        y += 42.0 * s;

        // Hero cover with analytical GPU drop shadow
        dl.shadow(
            x,
            y,
            art_sz,
            art_sz,
            10.0 * s,
            20.0 * s,
            8.0 * s,
            rgba(0, 0, 0, if pal.light { 0x35 } else { 0x75 }),
        );
        self.draw_cover_tile(
            text,
            dl,
            covers.as_deref_mut(),
            pal,
            detail.album.cover_art.as_deref(),
            &detail.album.name,
            Icon::Note,
            x,
            y,
            art_sz,
            10.0 * s,
            s,
            cover_reqs,
        );

        let info_x = x + art_sz + 24.0 * s;
        let info_w = (w - art_sz - 24.0 * s).max(120.0 * s);
        let hero_key = hash_key("album-hero", &detail.album.id);
        let hero_p = self.item_reveal_progress(hero_key, 0, 0.26);
        let hero_sub_p = ((hero_p - 0.12) / 0.88).clamp(0.0, 1.0);
        let phase = self.shimmer_phase;
        let eyebrow_w = text.draw_line(
            dl,
            FontFace::Mono,
            10.5 * s,
            info_x,
            y + 20.0 * s,
            info_w,
            acc,
            "ALBUM",
        );
        if let Some(src) = detail.album.source.as_deref() {
            let btxt = source_hero_badge_text(src, &self.status.omni_profiles);
            let bx = info_x + eyebrow_w + 10.0 * s;
            let avail = info_x + info_w - bx;
            if avail > 36.0 * s {
                draw_source_badge_clamped(
                    text,
                    dl,
                    &btxt,
                    bx,
                    y + 7.0 * s,
                    17.0 * s,
                    avail,
                    &src.provider,
                    false,
                    pal,
                    s,
                );
            }
        }
        draw_shimmer_line(
            text,
            dl,
            FontFace::Display,
            26.0 * s,
            info_x,
            y + 56.0 * s,
            info_w,
            fg,
            pal,
            hero_key,
            phase,
            hero_p,
            &detail.album.name,
        );

        // Clickable artist name
        let artist_w = draw_shimmer_line(
            text,
            dl,
            FontFace::UiSemiBold,
            15.0 * s,
            info_x,
            y + 84.0 * s,
            info_w,
            mut_fg,
            pal,
            hero_key ^ 0x1122,
            phase,
            hero_sub_p,
            &detail.album.artist,
        );
        if let Some(ar_id) = &detail.album.artist_id {
            self.push_clipped_hit(
                [info_x, y + 66.0 * s, artist_w + 8.0 * s, 24.0 * s],
                self.main_rect,
                HitTarget::OpenArtist(ar_id.clone()),
            );
        }

        let year_str = detail
            .album
            .year
            .map(|yr| format!("{yr}  ·  "))
            .unwrap_or_default();
        let total_dur: u64 = detail.songs.iter().map(|s| s.duration).sum();
        let meta = format!(
            "{}{} tracks  ·  {}",
            year_str,
            detail.songs.len(),
            format_clock(total_dur)
        );
        let meta_w = draw_shimmer_line(
            text,
            dl,
            FontFace::Mono,
            11.5 * s,
            info_x,
            y + 108.0 * s,
            info_w,
            mut_fg,
            pal,
            hero_key ^ 0x3344,
            phase,
            hero_sub_p,
            &meta,
        );
        if let Some(badge) = detail.songs.first().and_then(format_song_codec_badge) {
            let bw = text.measure(FontFace::Mono, 10.0 * s, &badge) + 12.0 * s;
            let bx = info_x + meta_w + 10.0 * s;
            if bx + bw <= info_x + info_w {
                let by = y + 95.0 * s;
                let bh = 18.0 * s;
                dl.rect_bordered(
                    bx,
                    by,
                    bw,
                    bh,
                    5.0 * s,
                    to_u32(pal.sel),
                    1.0 * s,
                    to_u32(pal.bdr),
                );
                text.draw_line(
                    dl,
                    FontFace::Mono,
                    10.0 * s,
                    bx + 6.0 * s,
                    by + 12.5 * s,
                    bw - 10.0 * s,
                    mut_fg,
                    &badge,
                );
            }
        }

        // Action pills: Play / Shuffle / Queue / Star
        let btn_y = y + art_sz - 34.0 * s;
        let p_r =
            self.draw_pill_button(text, dl, pal, info_x, btn_y, Some(Icon::Play), "Play", true, s);
        self.push_clipped_hit(
            p_r,
            self.main_rect,
            HitTarget::PlayAlbum {
                id: detail.album.id.clone(),
                start: 0,
                shuffle: false,
            },
        );
        let s_r = self.draw_pill_button(
            text,
            dl,
            pal,
            p_r[0] + p_r[2] + 10.0 * s,
            btn_y,
            Some(Icon::Shuffle),
            "Shuffle",
            false,
            s,
        );
        self.push_clipped_hit(
            s_r,
            self.main_rect,
            HitTarget::PlayAlbum {
                id: detail.album.id.clone(),
                start: 0,
                shuffle: true,
            },
        );
        let q_r = self.draw_pill_button(
            text,
            dl,
            pal,
            s_r[0] + s_r[2] + 10.0 * s,
            btn_y,
            Some(Icon::Plus),
            "Queue",
            false,
            s,
        );
        self.push_clipped_hit(
            q_r,
            self.main_rect,
            HitTarget::EnqueueAlbum(detail.album.id.clone()),
        );
        if self.item_caps(detail.album.source.as_deref()).starred {
            let star_icon = if detail.album.starred {
                Icon::Starred
            } else {
                Icon::Star
            };
            let star_lbl = if detail.album.starred {
                "Starred"
            } else {
                "Star"
            };
            let st_r = self.draw_pill_button(
                text,
                dl,
                pal,
                q_r[0] + q_r[2] + 10.0 * s,
                btn_y,
                Some(star_icon),
                star_lbl,
                detail.album.starred,
                s,
            );
            self.push_clipped_hit(
                st_r,
                self.main_rect,
                HitTarget::StarItem {
                    kind: "album",
                    id: detail.album.id.clone(),
                    on: !detail.album.starred,
                },
            );
        }

        y = divider_y + 18.0 * s;
        let aid = detail.album.id.clone();
        self.draw_song_table(
            text,
            dl,
            covers,
            pal,
            &detail.songs,
            x,
            y,
            w,
            s,
            cover_reqs,
            false,
            move |idx| HitTarget::PlayAlbum {
                id: aid.clone(),
                start: idx,
                shuffle: false,
            },
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_page_artist_detail(
        &mut self,
        text: &mut TextEngine,
        dl: &mut DrawList,
        mut covers: Option<&mut CoverAtlas>,
        pal: &Palette,
        artist_id: &str,
        x: f32,
        mut y: f32,
        w: f32,
        s: f32,
        cover_reqs: &mut usize,
    ) -> f32 {
        let fg = to_u32(pal.fg);
        let mut_fg = to_u32(pal.mut_fg);
        let acc = to_u32(pal.acc);

        let Some(detail) = self.artist_detail.clone().filter(|d| d.artist.id == artist_id) else {
            let back_r =
                self.draw_pill_button(text, dl, pal, x, y, Some(Icon::Back), "Back", false, s);
            self.push_clipped_hit(back_r, self.main_rect, HitTarget::GoBack);
            y += 42.0 * s;
            return self.draw_skeleton_detail(text, dl, pal, x, y, w, s, "fetching artist...", true);
        };

        let av_sz = 112.0 * s;
        let wash_top = self.detail_wash_top(y, s);
        let divider_y = y + 42.0 * s + av_sz + 20.0 * s;
        self.draw_detail_hero_wash(dl, pal, wash_top, divider_y, s);

        let back_r = self.draw_pill_button(text, dl, pal, x, y, Some(Icon::Back), "Back", false, s);
        self.push_clipped_hit(back_r, self.main_rect, HitTarget::GoBack);
        y += 42.0 * s;

        self.draw_cover_tile(
            text,
            dl,
            covers.as_deref_mut(),
            pal,
            detail.artist.cover_art.as_deref(),
            &detail.artist.name,
            Icon::Artist,
            x,
            y,
            av_sz,
            av_sz * 0.5,
            s,
            cover_reqs,
        );

        let info_x = x + av_sz + 22.0 * s;
        let info_w = (w - av_sz - 22.0 * s).max(120.0 * s);
        let hero_key = hash_key("artist-hero", &detail.artist.id);
        let hero_p = self.item_reveal_progress(hero_key, 0, 0.26);
        let hero_sub_p = ((hero_p - 0.12) / 0.88).clamp(0.0, 1.0);
        let phase = self.shimmer_phase;
        let eyebrow_w = text.draw_line(
            dl,
            FontFace::Mono,
            10.5 * s,
            info_x,
            y + 18.0 * s,
            info_w,
            acc,
            "ARTIST",
        );
        if let Some(src) = detail.artist.source.as_deref() {
            let btxt = source_hero_badge_text(src, &self.status.omni_profiles);
            let bx = info_x + eyebrow_w + 10.0 * s;
            let avail = info_x + info_w - bx;
            if avail > 36.0 * s {
                draw_source_badge_clamped(
                    text,
                    dl,
                    &btxt,
                    bx,
                    y + 5.0 * s,
                    17.0 * s,
                    avail,
                    &src.provider,
                    false,
                    pal,
                    s,
                );
            }
        }
        draw_shimmer_line(
            text,
            dl,
            FontFace::Display,
            28.0 * s,
            info_x,
            y + 52.0 * s,
            info_w,
            fg,
            pal,
            hero_key,
            phase,
            hero_p,
            &detail.artist.name,
        );
        if let Some(bio) = &detail.about {
            let clean: String = bio.split_whitespace().collect::<Vec<_>>().join(" ");
            draw_shimmer_line(
                text,
                dl,
                FontFace::UiRegular,
                12.5 * s,
                info_x,
                y + 76.0 * s,
                info_w,
                mut_fg,
                pal,
                hero_key ^ 0x2244,
                phase,
                hero_sub_p,
                &clean,
            );
        }
        if self.item_caps(detail.artist.source.as_deref()).starred {
            let star_icon = if detail.artist.starred {
                Icon::Starred
            } else {
                Icon::Star
            };
            let star_lbl = if detail.artist.starred {
                "Starred"
            } else {
                "Star"
            };
            let st_r = self.draw_pill_button(
                text,
                dl,
                pal,
                info_x,
                y + av_sz - 30.0 * s,
                Some(star_icon),
                star_lbl,
                detail.artist.starred,
                s,
            );
            self.push_clipped_hit(
                st_r,
                self.main_rect,
                HitTarget::StarItem {
                    kind: "artist",
                    id: detail.artist.id.clone(),
                    on: !detail.artist.starred,
                },
            );
        }
        y = divider_y + 20.0 * s;

        if !detail.top_songs.is_empty() {
            text.draw_line(dl, FontFace::UiSemiBold, 16.0 * s, x, y + 16.0 * s, w, fg, "Top Songs");
            y += 28.0 * s;
            y = self.draw_song_table(
                text,
                dl,
                covers.as_deref_mut(),
                pal,
                &detail.top_songs,
                x,
                y,
                w,
                s,
                cover_reqs,
                true,
                HitTarget::PlayArtistTopSong,
            );
            y += 24.0 * s;
        }

        if !detail.albums.is_empty() {
            let al_hdr = format!("Albums ({})", detail.albums.len());
            text.draw_line(dl, FontFace::UiSemiBold, 16.0 * s, x, y + 16.0 * s, w, fg, &al_hdr);
            y += 28.0 * s;
            y = self.draw_album_grid(
                text,
                dl,
                covers,
                pal,
                &detail.albums,
                x,
                y,
                w,
                s,
                cover_reqs,
                None,
            );
        }
        y
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_page_playlist_detail(
        &mut self,
        text: &mut TextEngine,
        dl: &mut DrawList,
        covers: Option<&mut CoverAtlas>,
        pal: &Palette,
        id: &str,
        name: &str,
        x: f32,
        mut y: f32,
        w: f32,
        s: f32,
        cover_reqs: &mut usize,
    ) -> f32 {
        let fg = to_u32(pal.fg);
        let mut_fg = to_u32(pal.mut_fg);
        let acc = to_u32(pal.acc);

        let wash_top = self.detail_wash_top(y, s);
        let divider_y = y + 42.0 * s + 86.0 * s + 32.0 * s + 20.0 * s;
        self.draw_detail_hero_wash(dl, pal, wash_top, divider_y, s);

        let back_r = self.draw_pill_button(text, dl, pal, x, y, Some(Icon::Back), "Back", false, s);
        self.push_clipped_hit(back_r, self.main_rect, HitTarget::GoBack);
        y += 42.0 * s;

        let hero_key = hash_key("playlist-hero", id);
        let hero_p = self.item_reveal_progress(hero_key, 0, 0.26);
        let hero_sub_p = ((hero_p - 0.12) / 0.88).clamp(0.0, 1.0);
        let phase = self.shimmer_phase;
        let pl_source = self
            .playlists
            .iter()
            .find(|p| p.id == id)
            .and_then(|p| p.source.clone())
            .or_else(|| {
                self.playlist_detail_songs
                    .first()
                    .and_then(|s| s.source.clone())
            });
        let eyebrow_w = text.draw_line(
            dl,
            FontFace::Mono,
            10.5 * s,
            x,
            y + 14.0 * s,
            w,
            acc,
            "PLAYLIST",
        );
        if let Some(src) = pl_source.as_deref() {
            let btxt = source_hero_badge_text(src, &self.status.omni_profiles);
            let bx = x + eyebrow_w + 10.0 * s;
            let avail = x + w - bx;
            if avail > 36.0 * s {
                draw_source_badge_clamped(
                    text,
                    dl,
                    &btxt,
                    bx,
                    y + 1.0 * s,
                    17.0 * s,
                    avail,
                    &src.provider,
                    false,
                    pal,
                    s,
                );
            }
        }
        draw_shimmer_line(
            text,
            dl,
            FontFace::Display,
            28.0 * s,
            x,
            y + 48.0 * s,
            w,
            fg,
            pal,
            hero_key,
            phase,
            hero_p,
            name,
        );
        let songs = self.playlist_detail_songs.clone();
        let dur: u64 = songs.iter().map(|s| s.duration).sum();
        let meta = format!("{} tracks  ·  {}", songs.len(), format_clock(dur));
        draw_shimmer_line(
            text,
            dl,
            FontFace::Mono,
            11.5 * s,
            x,
            y + 72.0 * s,
            w,
            mut_fg,
            pal,
            hero_key ^ 0x4488,
            phase,
            hero_sub_p,
            &meta,
        );
        y += 86.0 * s;

        let p_r = self.draw_pill_button(text, dl, pal, x, y, Some(Icon::Play), "Play", true, s);
        self.push_clipped_hit(
            p_r,
            self.main_rect,
            HitTarget::PlayPlaylist {
                id: id.to_owned(),
                start: 0,
                shuffle: false,
            },
        );
        let s_r = self.draw_pill_button(
            text,
            dl,
            pal,
            p_r[0] + p_r[2] + 10.0 * s,
            y,
            Some(Icon::Shuffle),
            "Shuffle",
            false,
            s,
        );
        self.push_clipped_hit(
            s_r,
            self.main_rect,
            HitTarget::PlayPlaylist {
                id: id.to_owned(),
                start: 0,
                shuffle: true,
            },
        );
        let q_r = self.draw_pill_button(
            text,
            dl,
            pal,
            s_r[0] + s_r[2] + 10.0 * s,
            y,
            Some(Icon::Plus),
            "Queue",
            false,
            s,
        );
        self.push_clipped_hit(q_r, self.main_rect, HitTarget::EnqueuePlaylist(id.to_owned()));
        y = divider_y + 18.0 * s;

        if self.playlist_detail_id.as_deref() != Some(id) {
            return self.draw_skeleton_list(
                text,
                dl,
                pal,
                x,
                y,
                w,
                s,
                "fetching playlist tracks...",
                6,
            );
        }
        if songs.is_empty() {
            self.draw_empty_state(text, dl, pal, x, y, w, s, "This playlist is empty.");
            return y + 120.0 * s;
        }

        let pid = id.to_owned();
        self.draw_song_table(
            text,
            dl,
            covers,
            pal,
            &songs,
            x,
            y,
            w,
            s,
            cover_reqs,
            true,
            move |idx| HitTarget::PlayPlaylist {
                id: pid.clone(),
                start: idx,
                shuffle: false,
            },
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_page_search(
        &mut self,
        text: &mut TextEngine,
        dl: &mut DrawList,
        mut covers: Option<&mut CoverAtlas>,
        pal: &Palette,
        x: f32,
        mut y: f32,
        w: f32,
        s: f32,
        cover_reqs: &mut usize,
    ) -> f32 {
        let fg = to_u32(pal.fg);
        let mut_fg = to_u32(pal.mut_fg);
        let sel = to_u32(pal.sel);
        let hov = to_u32(pal.hov);
        let bdr = to_u32(pal.bdr);

        let title = if self.search_submitted.is_empty() {
            "Search".to_owned()
        } else {
            format!("Search: \"{}\"", self.search_submitted)
        };
        text.draw_line(dl, FontFace::Display, 28.0 * s, x, y + 28.0 * s, w, fg, &title);
        y += 44.0 * s;

        let search_filter = self.search_source_filter.clone();
        y = self.draw_source_filter_bar(
            text,
            dl,
            pal,
            SourceFilterSeam::Search,
            search_filter.as_deref(),
            None,
            x,
            y,
            w,
            s,
        );
        if !self.is_omni_active() {
            y += 4.0 * s;
        }

        if self.search_submitted.is_empty() {
            self.draw_empty_state(
                text,
                dl,
                pal,
                x,
                y,
                w,
                s,
                "Press / or click the search box in the sidebar, type a query, and press Enter.",
            );
            return y + 120.0 * s;
        }
        if self.search_loading {
            return self.draw_skeleton_list(
                text,
                dl,
                pal,
                x,
                y,
                w,
                s,
                "searching library...",
                8,
            );
        }

        let found = self.search_results.clone();
        if found.artists.is_empty() && found.albums.is_empty() && found.songs.is_empty() {
            self.draw_empty_state(text, dl, pal, x, y, w, s, "No results found.");
            return y + 120.0 * s;
        }

        let view_top = self.main_rect[1];
        let view_bot = view_top + self.main_rect[3];

        if !found.artists.is_empty() {
            text.draw_line(dl, FontFace::UiSemiBold, 16.0 * s, x, y + 16.0 * s, w, fg, "Artists");
            y += 28.0 * s;
            let mut px = x;
            let phase = self.shimmer_phase;
            let mut new_stagger = 0usize;
            for ar in &found.artists {
                let tw = text.measure(FontFace::UiSemiBold, 12.5 * s, &ar.name);
                let badge_info = ar.source.as_deref().map(|src| {
                    let btxt = source_badge_text(src, &self.status.omni_profiles);
                    let bh = 16.0 * s;
                    let bw = measure_source_badge(text, &btxt, bh, s);
                    (btxt, bw, bh, src.provider.as_str())
                });
                let badge_extra = badge_info.as_ref().map_or(0.0, |(_, bw, _, _)| bw + 8.0 * s);
                let pw = (tw + 42.0 * s + badge_extra).min(w);
                if px + pw > x + w && px > x {
                    px = x;
                    y += 38.0 * s;
                }
                if y + 30.0 * s >= view_top - 48.0 * s && y <= view_bot + 48.0 * s {
                    let pr = [px, y, pw, 30.0 * s];
                    let key = hash_key("search-artist", &ar.id);
                    let p = self.next_item_reveal(key, &mut new_stagger, 0.22);
                    let hovered = self.is_hovered_clipped(pr, self.main_rect);
                    let border_col = if p < 1.0 {
                        to_u32(mix_rgba(pal.bdr, pal.acc, (1.0 - p) * 0.45))
                    } else {
                        bdr
                    };
                    dl.rect_bordered(
                        pr[0],
                        pr[1],
                        pr[2],
                        pr[3],
                        15.0 * s,
                        if hovered { hov } else { sel },
                        1.0 * s,
                        border_col,
                    );
                    draw_icon_centered(
                        text,
                        dl,
                        Icon::Artist,
                        pr[0] + 15.0 * s,
                        pr[1] + pr[3] * 0.5,
                        13.0,
                        s,
                        mut_fg,
                    );
                    draw_shimmer_line(
                        text,
                        dl,
                        FontFace::UiSemiBold,
                        12.5 * s,
                        pr[0] + 28.0 * s,
                        pr[1] + 20.0 * s,
                        (pw - 38.0 * s - badge_extra).max(20.0 * s),
                        fg,
                        pal,
                        key,
                        phase,
                        p,
                        &ar.name,
                    );
                    if let Some((btxt, bw, bh, prov)) = &badge_info {
                        let bx = pr[0] + pr[2] - *bw - 7.0 * s;
                        let by = pr[1] + (pr[3] - *bh) * 0.5;
                        if bx > pr[0] + 44.0 * s {
                            draw_source_badge(text, dl, btxt, bx, by, *bh, prov, false, pal, s);
                        }
                    }
                    self.push_clipped_hit(pr, self.main_rect, HitTarget::OpenArtist(ar.id.clone()));
                }
                px += pw + 8.0 * s;
            }
            y += 48.0 * s;
        }

        if !found.albums.is_empty() {
            text.draw_line(dl, FontFace::UiSemiBold, 16.0 * s, x, y + 16.0 * s, w, fg, "Albums");
            y += 28.0 * s;
            y = self.draw_album_grid(
                text,
                dl,
                covers.as_deref_mut(),
                pal,
                &found.albums,
                x,
                y,
                w,
                s,
                cover_reqs,
                None,
            );
            y += 24.0 * s;
        }

        if !found.songs.is_empty() {
            text.draw_line(dl, FontFace::UiSemiBold, 16.0 * s, x, y + 16.0 * s, w, fg, "Songs");
            y += 28.0 * s;
            y = self.draw_song_table(
                text,
                dl,
                covers,
                pal,
                &found.songs,
                x,
                y,
                w,
                s,
                cover_reqs,
                true,
                HitTarget::PlaySearchSong,
            );
        }

        if self.search_loading_more {
            y = self.draw_loading_footer(text, dl, pal, x, y, w, s, "Loading more...");
        }

        y
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_album_grid(
        &mut self,
        text: &mut TextEngine,
        dl: &mut DrawList,
        mut covers: Option<&mut CoverAtlas>,
        pal: &Palette,
        albums: &[Album],
        x: f32,
        y: f32,
        w: f32,
        s: f32,
        cover_reqs: &mut usize,
        selected: Option<usize>,
    ) -> f32 {
        if albums.is_empty() {
            return y;
        }
        let fg = to_u32(pal.fg);
        let mut_fg = to_u32(pal.mut_fg);
        let hov = to_u32(pal.hov);
        let sel = to_u32(pal.sel);
        let acc = to_u32(pal.acc);

        let gap = 16.0 * s;
        let min_card = 154.0 * s;
        let cols = (((w + gap) / (min_card + gap)).floor() as usize).max(2);
        let card_w = (w - gap * (cols as f32 - 1.0)) / cols as f32;
        let art_sz = card_w - 16.0 * s;
        let card_h = art_sz + 56.0 * s;
        let view_top = self.main_rect[1];
        let view_bot = view_top + self.main_rect[3];
        let phase = self.shimmer_phase;
        let mut new_stagger = 0usize;

        for (i, album) in albums.iter().enumerate() {
            let col = i % cols;
            let row = i / cols;
            let cx = x + col as f32 * (card_w + gap);
            let cy = y + row as f32 * (card_h + gap);

            if cy + card_h < view_top - 48.0 * s || cy > view_bot + 48.0 * s {
                continue;
            }

            let cr = [cx, cy, card_w, card_h];
            let key = hash_key("album", &album.id);
            let p = self.next_item_reveal(key, &mut new_stagger, 0.26);
            let is_sel = selected == Some(i);
            let is_hov = self.is_hovered_clipped(cr, self.main_rect);
            if is_sel {
                dl.rect_bordered(cr[0], cr[1], cr[2], cr[3], 10.0 * s, sel, 1.0 * s, acc);
            } else if p < 1.0 {
                let bdr_tint = to_u32(mix_rgba(pal.bdr, pal.acc, (1.0 - p) * 0.45));
                dl.rect_bordered(
                    cr[0],
                    cr[1],
                    cr[2],
                    cr[3],
                    10.0 * s,
                    if is_hov { hov } else { 0 },
                    1.0 * s,
                    bdr_tint,
                );
            } else if is_hov {
                dl.rect(cr[0], cr[1], cr[2], cr[3], 10.0 * s, hov);
            }

            let art_x = cx + 8.0 * s;
            let art_y = cy + 8.0 * s;
            self.draw_cover_tile(
                text,
                dl,
                covers.as_deref_mut(),
                pal,
                album.cover_art.as_deref(),
                &album.name,
                Icon::Note,
                art_x,
                art_y,
                art_sz,
                8.0 * s,
                s,
                cover_reqs,
            );

            if let Some(src) = album.source.as_deref() {
                let btxt = source_badge_text(src, &self.status.omni_profiles);
                let bh = 16.0 * s;
                let bw = measure_source_badge(text, &btxt, bh, s);
                if bw + 12.0 * s <= art_sz {
                    let bx = art_x + art_sz - bw - 6.0 * s;
                    let by = art_y + 6.0 * s;
                    draw_source_badge(text, dl, &btxt, bx, by, bh, &src.provider, true, pal, s);
                }
            }

            let play_r = [
                art_x + art_sz - 40.0 * s,
                art_y + art_sz - 40.0 * s,
                34.0 * s,
                34.0 * s,
            ];
            if is_hov {
                let play_hov = self.is_hovered_clipped(play_r, self.main_rect);
                dl.shadow(
                    play_r[0],
                    play_r[1],
                    play_r[2],
                    play_r[3],
                    17.0 * s,
                    10.0 * s,
                    3.0 * s,
                    rgba(0, 0, 0, if pal.light { 0x38 } else { 0x80 }),
                );
                if play_hov {
                    let bright_acc = to_u32(mix_rgba(pal.acc, [1.0, 1.0, 1.0, 1.0], 0.14));
                    dl.rect_bordered(
                        play_r[0],
                        play_r[1],
                        play_r[2],
                        play_r[3],
                        17.0 * s,
                        bright_acc,
                        1.0 * s,
                        to_u32(with_alpha(pal.fg, 0.65)),
                    );
                } else {
                    dl.rect(play_r[0], play_r[1], play_r[2], play_r[3], 17.0 * s, acc);
                }
                draw_icon_centered(
                    text,
                    dl,
                    Icon::Play,
                    play_r[0] + play_r[2] * 0.5 + 1.0 * s,
                    play_r[1] + play_r[3] * 0.5,
                    16.0,
                    s,
                    to_u32(pal.acc_fg),
                );
            }

            draw_shimmer_line(
                text,
                dl,
                FontFace::UiSemiBold,
                13.0 * s,
                art_x,
                cy + art_sz + 28.0 * s,
                art_sz,
                fg,
                pal,
                key,
                phase,
                p,
                &album.name,
            );
            let sub = match album.year {
                Some(yr) => format!("{} · {yr}", album.artist),
                None => album.artist.clone(),
            };
            let sub_p = ((p - 0.10) / 0.90).clamp(0.0, 1.0);
            draw_shimmer_line(
                text,
                dl,
                FontFace::UiRegular,
                11.5 * s,
                art_x,
                cy + art_sz + 45.0 * s,
                art_sz,
                mut_fg,
                pal,
                key ^ 0x7788,
                phase,
                sub_p,
                &sub,
            );

            self.push_clipped_hit(cr, self.main_rect, HitTarget::OpenAlbum(album.id.clone()));
            if is_hov {
                self.push_clipped_hit(
                    play_r,
                    self.main_rect,
                    HitTarget::PlayAlbum {
                        id: album.id.clone(),
                        start: 0,
                        shuffle: false,
                    },
                );
            }
        }

        let rows = albums.len().div_ceil(cols);
        y + rows as f32 * (card_h + gap)
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_song_table<F>(
        &mut self,
        text: &mut TextEngine,
        dl: &mut DrawList,
        mut covers: Option<&mut CoverAtlas>,
        pal: &Palette,
        songs: &[Song],
        x: f32,
        mut y: f32,
        w: f32,
        s: f32,
        cover_reqs: &mut usize,
        show_source_badges: bool,
        make_play_target: F,
    ) -> f32
    where
        F: Fn(usize) -> HitTarget,
    {
        let fg = to_u32(pal.fg);
        let mut_fg = to_u32(pal.mut_fg);
        let ph = to_u32(pal.ph);
        let sel = to_u32(pal.sel);
        let hov = to_u32(pal.hov);
        let acc = to_u32(pal.acc);
        let bdr = to_u32(pal.bdr);

        // Column header
        text.draw_line(dl, FontFace::Mono, 10.5 * s, x + 12.0 * s, y + 14.0 * s, 36.0 * s, ph, "#");
        text.draw_line(dl, FontFace::Mono, 10.5 * s, x + 90.0 * s, y + 14.0 * s, 200.0 * s, ph, "TITLE");
        let artist_col_x = x + (w * 0.54).max(260.0 * s);
        if w > 520.0 * s {
            text.draw_line(
                dl,
                FontFace::Mono,
                10.5 * s,
                artist_col_x,
                y + 14.0 * s,
                160.0 * s,
                ph,
                "ARTIST",
            );
        }
        text.draw_line(
            dl,
            FontFace::Mono,
            10.5 * s,
            x + w - 58.0 * s,
            y + 14.0 * s,
            52.0 * s,
            ph,
            "TIME",
        );
        y += 22.0 * s;
        dl.rect(x, y, w, 1.0 * s, 0.0, bdr);
        y += 6.0 * s;

        let row_h = 46.0 * s;
        let view_top = self.main_rect[1];
        let view_bot = view_top + self.main_rect[3];
        let playing_id = self.status.song.as_ref().map(|s| s.id.clone());
        let phase = self.shimmer_phase;
        let mut new_stagger = 0usize;

        for (i, song) in songs.iter().enumerate() {
            let ry = y + i as f32 * row_h;
            if ry + row_h < view_top - 48.0 * s || ry > view_bot + 48.0 * s {
                continue;
            }
            let rr = [x, ry + 2.0 * s, w, row_h - 4.0 * s];
            let key = hash_key("song", &song.id) ^ (i as u64).wrapping_mul(0x9e37_79b9);
            let p = self.next_item_reveal(key, &mut new_stagger, 0.18);
            let is_playing = playing_id.as_deref() == Some(song.id.as_str());
            let is_sel = i == self.selected_idx;
            let is_hov = self.is_hovered_clipped(rr, self.main_rect);
            if is_hov {
                self.record_hovered_song_window(songs, i);
            }

            if is_playing {
                dl.rect_bordered(
                    rr[0],
                    rr[1],
                    rr[2],
                    rr[3],
                    7.0 * s,
                    to_u32(with_alpha(pal.acc, 0.14)),
                    1.0 * s,
                    to_u32(with_alpha(pal.acc, 0.45)),
                );
            } else if is_sel {
                dl.rect_bordered(rr[0], rr[1], rr[2], rr[3], 7.0 * s, sel, 1.0 * s, bdr);
            } else if is_hov {
                dl.rect(rr[0], rr[1], rr[2], rr[3], 7.0 * s, hov);
            }

            let base_y = rr[1] + 26.0 * s;
            if is_playing {
                let active_play = self.is_playing();
                draw_ascii_track_eq(
                    text,
                    dl,
                    pal,
                    &self.meter,
                    rr[0] + 8.0 * s,
                    base_y,
                    10.5 * s,
                    self.anim_tick,
                    active_play,
                );
                if active_play {
                    self.has_visible_eq = true;
                }
            } else {
                let num_s = format!("{:02}", song.track.unwrap_or((i + 1) as u32));
                text.draw_line(
                    dl,
                    FontFace::Mono,
                    11.5 * s,
                    rr[0] + 12.0 * s,
                    base_y,
                    32.0 * s,
                    ph,
                    &num_s,
                );
            }

            self.draw_cover_tile(
                text,
                dl,
                covers.as_deref_mut(),
                pal,
                song.cover_art.as_deref(),
                &song.title,
                Icon::Note,
                rr[0] + 46.0 * s,
                rr[1] + 5.0 * s,
                32.0 * s,
                5.0 * s,
                s,
                cover_reqs,
            );

            let hov_trim = if is_hov { 60.0 * s } else { 0.0 };
            let src_badge = if show_source_badges {
                song.source.as_deref().map(|src| {
                    let btxt = source_badge_text(src, &self.status.omni_profiles);
                    let bh = 16.0 * s;
                    let bw = measure_source_badge(text, &btxt, bh, s);
                    (btxt, bw, bh, src.provider.as_str())
                })
            } else {
                None
            };
            let badge_reserve = src_badge.as_ref().map_or(0.0, |(_, bw, _, _)| bw + 8.0 * s);
            let title_max = if w > 520.0 * s {
                (artist_col_x - (rr[0] + 90.0 * s) - 16.0 * s - badge_reserve).max(60.0 * s)
            } else {
                (w - 196.0 * s - hov_trim - badge_reserve).max(40.0 * s)
            };
            let drawn_title_w = draw_shimmer_line(
                text,
                dl,
                if is_playing {
                    FontFace::UiSemiBold
                } else {
                    FontFace::UiRegular
                },
                13.5 * s,
                rr[0] + 90.0 * s,
                base_y,
                title_max,
                if is_playing { acc } else { fg },
                pal,
                key,
                phase,
                p,
                &song.title,
            );

            if let Some((btxt, bw, bh, prov)) = &src_badge {
                let by = rr[1] + (rr[3] - *bh) * 0.5;
                if w > 520.0 * s {
                    let bx = artist_col_x - 10.0 * s - *bw;
                    if bx > rr[0] + 140.0 * s {
                        draw_source_badge(text, dl, btxt, bx, by, *bh, prov, false, pal, s);
                    }
                } else {
                    let bx = rr[0] + 90.0 * s + drawn_title_w + 6.0 * s;
                    let right_limit = rr[0] + w - 102.0 * s - hov_trim;
                    if bx + *bw <= right_limit {
                        draw_source_badge(text, dl, btxt, bx, by, *bh, prov, false, pal, s);
                    }
                }
            }

            if w > 520.0 * s {
                let sub_p = ((p - 0.10) / 0.90).clamp(0.0, 1.0);
                draw_shimmer_line(
                    text,
                    dl,
                    FontFace::UiRegular,
                    12.5 * s,
                    artist_col_x,
                    base_y,
                    (x + w - 106.0 * s - hov_trim - artist_col_x).max(40.0 * s),
                    mut_fg,
                    pal,
                    key ^ 0x4422,
                    phase,
                    sub_p,
                    &song.artist,
                );
            }

            // Star button cell (per-item capability-gated) + hover PlayNext / Add-to-Queue actions
            let can_star = self.item_caps(song.source.as_deref()).starred;
            let star_r = [rr[0] + w - 92.0 * s, rr[1] + 6.0 * s, 28.0 * s, 30.0 * s];
            let add_r = if can_star {
                [star_r[0] - 30.0 * s, rr[1] + 7.0 * s, 26.0 * s, 28.0 * s]
            } else {
                [rr[0] + w - 90.0 * s, rr[1] + 7.0 * s, 26.0 * s, 28.0 * s]
            };
            let next_r = [add_r[0] - 30.0 * s, rr[1] + 7.0 * s, 26.0 * s, 28.0 * s];

            if is_hov {
                let next_hov = self.is_hovered_clipped(next_r, self.main_rect);
                if next_hov {
                    dl.rect(next_r[0], next_r[1], next_r[2], next_r[3], 6.0 * s, sel);
                }
                draw_icon_centered(
                    text,
                    dl,
                    Icon::PlayNext,
                    next_r[0] + next_r[2] * 0.5,
                    next_r[1] + next_r[3] * 0.5,
                    14.0,
                    s,
                    if next_hov { acc } else { mut_fg },
                );

                let add_hov = self.is_hovered_clipped(add_r, self.main_rect);
                if add_hov {
                    dl.rect(add_r[0], add_r[1], add_r[2], add_r[3], 6.0 * s, sel);
                }
                draw_icon_centered(
                    text,
                    dl,
                    Icon::Plus,
                    add_r[0] + add_r[2] * 0.5,
                    add_r[1] + add_r[3] * 0.5,
                    14.0,
                    s,
                    if add_hov { acc } else { mut_fg },
                );
            }

            if can_star {
                let star_hov = self.is_hovered_clipped(star_r, self.main_rect);
                if star_hov {
                    dl.rect(star_r[0], star_r[1], star_r[2], star_r[3], 6.0 * s, sel);
                }
                draw_icon_centered(
                    text,
                    dl,
                    if song.starred {
                        Icon::Starred
                    } else {
                        Icon::Star
                    },
                    star_r[0] + star_r[2] * 0.5,
                    star_r[1] + star_r[3] * 0.5,
                    15.0,
                    s,
                    if song.starred {
                        acc
                    } else if star_hov {
                        fg
                    } else {
                        mut_fg
                    },
                );
            }

            let dur_s = format_clock(song.duration);
            text.draw_line(
                dl,
                FontFace::Mono,
                11.5 * s,
                rr[0] + w - 58.0 * s,
                base_y,
                52.0 * s,
                mut_fg,
                &dur_s,
            );

            self.push_clipped_hit(rr, self.main_rect, make_play_target(i));
            // Push hover queue actions & star button AFTER row so they win hit-testing!
            if is_hov {
                self.push_clipped_hit(
                    next_r,
                    self.main_rect,
                    HitTarget::EnqueueSong {
                        song: Box::new(song.clone()),
                        next: true,
                    },
                );
                self.push_clipped_hit(
                    add_r,
                    self.main_rect,
                    HitTarget::EnqueueSong {
                        song: Box::new(song.clone()),
                        next: false,
                    },
                );
            }
            if can_star {
                self.push_clipped_hit(
                    star_r,
                    self.main_rect,
                    HitTarget::StarItem {
                        kind: "song",
                        id: song.id.clone(),
                        on: !song.starred,
                    },
                );
            }
        }

        y + songs.len() as f32 * row_h
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_queue_drawer(
        &mut self,
        text: &mut TextEngine,
        dl: &mut DrawList,
        mut covers: Option<&mut CoverAtlas>,
        pal: &Palette,
        s: f32,
        cover_reqs: &mut usize,
    ) {
        let [qx, qy, qw, qh] = self.queue_rect;
        let header_a = self.opacity.effective(self.opacity.header, self.focused);
        let queue_a = self.opacity.effective(self.opacity.secondary, self.focused);
        let hdr_sec = to_u32(with_alpha(pal.sec, header_a));
        let sec = to_u32(with_alpha(pal.sec, queue_a));
        let bdr = to_u32(pal.bdr);
        let fg = to_u32(pal.fg);
        let mut_fg = to_u32(pal.mut_fg);
        let ph = to_u32(pal.ph);
        let sel = to_u32(zone_tint(pal.sel, queue_a));
        let hov = to_u32(zone_tint(pal.hov, queue_a));
        let acc = to_u32(pal.acc);

        let hdr_h = 52.0 * s;
        dl.rect(qx - 1.0 * s, qy, 1.0 * s, qh, 0.0, bdr);
        let clamped_hdr = hdr_h.min(qh);
        dl.rect(qx, qy, qw, clamped_hdr, 0.0, hdr_sec);
        if qh > clamped_hdr {
            dl.rect(qx, qy + clamped_hdr, qw, qh - clamped_hdr, 0.0, sec);
        }
        draw_icon_centered(
            text,
            dl,
            Icon::Queue,
            qx + 22.0 * s,
            qy + 25.0 * s,
            16.0,
            s,
            acc,
        );
        let can_mix = self.active_caps().similar_mix;
        let hdr = format!("Up Next ({})", self.queue_songs.len());
        let mix_active = can_mix && self.status.mix.is_some();
        let hdr_max_w = (qw - if can_mix { 164.0 } else { 132.0 } * s).max(40.0 * s);
        let hdr_w = text.draw_line(
            dl,
            FontFace::UiSemiBold,
            14.5 * s,
            qx + 36.0 * s,
            qy + 30.5 * s,
            hdr_max_w,
            fg,
            &hdr,
        );
        if mix_active {
            let badge_x = qx + 36.0 * s + hdr_w + 6.0 * s;
            let badge_w = 28.0 * s;
            if badge_x + badge_w + 4.0 * s < qx + qw - 122.0 * s {
                dl.rect_bordered(
                    badge_x,
                    qy + 17.0 * s,
                    badge_w,
                    16.0 * s,
                    4.0 * s,
                    to_u32(with_alpha(pal.acc, 0.18)),
                    1.0 * s,
                    to_u32(with_alpha(pal.acc, 0.65)),
                );
                text.draw_line(
                    dl,
                    FontFace::Mono,
                    8.5 * s,
                    badge_x + 5.0 * s,
                    qy + 28.0 * s,
                    badge_w - 6.0 * s,
                    acc,
                    "MIX",
                );
            }
        }

        if can_mix {
            let mix_r = [qx + qw - 122.0 * s, qy + 12.0 * s, 28.0 * s, 26.0 * s];
            let mix_hov = self.is_hovered(mix_r);
            dl.rect_bordered(
                mix_r[0],
                mix_r[1],
                mix_r[2],
                mix_r[3],
                6.0 * s,
                if mix_active {
                    to_u32(with_alpha(pal.acc, 0.18))
                } else if mix_hov {
                    hov
                } else {
                    sel
                },
                1.0 * s,
                if mix_active { acc } else { bdr },
            );
            if self.status.mix_loading {
                draw_throbber(
                    dl,
                    mix_r[0] + mix_r[2] * 0.5,
                    mix_r[1] + mix_r[3] * 0.5,
                    14.0 * s,
                    self.anim_tick,
                    acc,
                );
                self.visible_throbbers += 1;
            } else {
                draw_icon_centered(
                    text,
                    dl,
                    Icon::Mix,
                    mix_r[0] + mix_r[2] * 0.5,
                    mix_r[1] + mix_r[3] * 0.5,
                    15.0,
                    s,
                    if mix_active {
                        acc
                    } else if mix_hov {
                        fg
                    } else {
                        mut_fg
                    },
                );
            }
            self.draw_toggle_flash_ring(dl, pal, mix_r, 6.0 * s, "mix", s);
            self.push_hit(mix_r, HitTarget::ToggleMix);
        }

        let clear_r = [qx + qw - 86.0 * s, qy + 12.0 * s, 46.0 * s, 26.0 * s];
        dl.rect_bordered(
            clear_r[0],
            clear_r[1],
            clear_r[2],
            clear_r[3],
            6.0 * s,
            if self.is_hovered(clear_r) { hov } else { sel },
            1.0 * s,
            bdr,
        );
        text.draw_line(
            dl,
            FontFace::UiRegular,
            11.0 * s,
            clear_r[0] + 9.0 * s,
            clear_r[1] + 17.5 * s,
            34.0 * s,
            mut_fg,
            "Clear",
        );
        self.push_hit(clear_r, HitTarget::QueueClear);

        let close_r = [qx + qw - 34.0 * s, qy + 12.0 * s, 24.0 * s, 26.0 * s];
        let close_hov = self.is_hovered(close_r);
        dl.rect_bordered(
            close_r[0],
            close_r[1],
            close_r[2],
            close_r[3],
            6.0 * s,
            if close_hov { hov } else { sel },
            1.0 * s,
            bdr,
        );
        draw_icon_centered(
            text,
            dl,
            Icon::Remove,
            close_r[0] + close_r[2] * 0.5,
            close_r[1] + close_r[3] * 0.5,
            14.0,
            s,
            if close_hov { fg } else { mut_fg },
        );
        self.push_hit(close_r, HitTarget::ToggleQueue);

        dl.rect(qx, qy + hdr_h, qw, 1.0 * s, 0.0, bdr);

        let deck_h = 68.0 * s;
        let deck_y = qy + qh - deck_h;
        let list_rect = [
            qx,
            qy + hdr_h + 1.0 * s,
            qw,
            (qh - hdr_h - deck_h - 1.0 * s).max(1.0),
        ];
        dl.push_clip(list_rect[0], list_rect[1], list_rect[2], list_rect[3]);

        let songs = self.queue_songs.clone();
        if songs.is_empty() {
            text.draw_line(
                dl,
                FontFace::UiRegular,
                12.5 * s,
                qx + 16.0 * s,
                list_rect[1] + 34.0 * s,
                qw - 32.0 * s,
                mut_fg,
                "Queue is empty.",
            );
            self.queue_max_scroll_y = 0.0;
        } else {
            let row_h = 48.0 * s;
            let scroll_px = self.queue_scroll_y * s;
            let total_h = songs.len() as f32 * row_h + 16.0 * s;
            self.queue_max_scroll_y = ((total_h - list_rect[3]) / s).max(0.0);
            self.queue_scroll_y = self.queue_scroll_y.clamp(0.0, self.queue_max_scroll_y);

            for (i, song) in songs.iter().enumerate() {
                let ry = list_rect[1] + 6.0 * s + i as f32 * row_h - scroll_px;
                if ry + row_h < list_rect[1] - 48.0 * s
                    || ry > list_rect[1] + list_rect[3] + 48.0 * s
                {
                    continue;
                }
                let rr = [qx + 8.0 * s, ry, qw - 18.0 * s, row_h - 4.0 * s];
                let is_cur = self.queue_index == Some(i);
                let is_hov = self.is_hovered_clipped(rr, list_rect);
                if is_hov {
                    self.record_hovered_song_window(&songs, i);
                }
                if is_cur {
                    dl.rect_bordered(
                        rr[0],
                        rr[1],
                        rr[2],
                        rr[3],
                        7.0 * s,
                        to_u32(with_alpha(pal.acc, 0.14)),
                        1.0 * s,
                        to_u32(with_alpha(pal.acc, 0.45)),
                    );
                } else if is_hov {
                    dl.rect(rr[0], rr[1], rr[2], rr[3], 7.0 * s, hov);
                }

                self.draw_cover_tile(
                    text,
                    dl,
                    covers.as_deref_mut(),
                    pal,
                    song.cover_art.as_deref(),
                    &song.title,
                    Icon::Note,
                    rr[0] + 6.0 * s,
                    rr[1] + 6.0 * s,
                    32.0 * s,
                    5.0 * s,
                    s,
                    cover_reqs,
                );

                let tx = rr[0] + 46.0 * s;
                let tw = (rr[2] - 92.0 * s).max(40.0 * s);
                text.draw_line(
                    dl,
                    if is_cur {
                        FontFace::UiSemiBold
                    } else {
                        FontFace::UiRegular
                    },
                    12.5 * s,
                    tx,
                    rr[1] + 19.0 * s,
                    tw,
                    if is_cur { acc } else { fg },
                    &song.title,
                );
                let mut artist_x = tx;
                let mut artist_w = tw;
                if let Some(src) = song.source.as_deref() {
                    let btxt = source_badge_text(src, &self.status.omni_profiles);
                    let bh = 14.0 * s;
                    let bw = measure_source_badge(text, &btxt, bh, s);
                    if bw + 24.0 * s < tw {
                        draw_source_badge(
                            text,
                            dl,
                            &btxt,
                            tx,
                            rr[1] + 24.0 * s,
                            bh,
                            &src.provider,
                            false,
                            pal,
                            s,
                        );
                        artist_x = tx + bw + 5.0 * s;
                        artist_w = (tw - bw - 5.0 * s).max(20.0 * s);
                    }
                }
                text.draw_line(
                    dl,
                    FontFace::UiRegular,
                    11.0 * s,
                    artist_x,
                    rr[1] + 35.0 * s,
                    artist_w,
                    mut_fg,
                    &song.artist,
                );
                let show_remove = is_hov && !is_cur;
                let rem_r = [rr[0] + rr[2] - 32.0 * s, rr[1] + 9.0 * s, 24.0 * s, 26.0 * s];
                if show_remove {
                    let rem_hov = self.is_hovered_clipped(rem_r, list_rect);
                    if rem_hov {
                        dl.rect(rem_r[0], rem_r[1], rem_r[2], rem_r[3], 6.0 * s, sel);
                    }
                    draw_icon_centered(
                        text,
                        dl,
                        Icon::Remove,
                        rem_r[0] + rem_r[2] * 0.5,
                        rem_r[1] + rem_r[3] * 0.5,
                        14.0,
                        s,
                        if rem_hov { to_u32(pal.err) } else { mut_fg },
                    );
                } else if is_cur {
                    let active_play = self.is_playing();
                    draw_ascii_track_eq(
                        text,
                        dl,
                        pal,
                        &self.meter,
                        rr[0] + rr[2] - 36.0 * s,
                        rr[1] + 27.0 * s,
                        10.5 * s,
                        self.anim_tick,
                        active_play,
                    );
                    if active_play {
                        self.has_visible_eq = true;
                    }
                } else {
                    let dur = format_clock(song.duration);
                    text.draw_line(
                        dl,
                        FontFace::Mono,
                        10.5 * s,
                        rr[0] + rr[2] - 42.0 * s,
                        rr[1] + 27.0 * s,
                        38.0 * s,
                        ph,
                        &dur,
                    );
                }
                self.push_clipped_hit(rr, list_rect, HitTarget::QueueJump(i));
                if show_remove {
                    self.push_clipped_hit(rem_r, list_rect, HitTarget::QueueRemove(i));
                }
            }

            // Draggable vertical scrollbar for the Queue list (pushed AFTER rows)
            if self.queue_max_scroll_y > 0.0 {
                let track_y = list_rect[1] + 6.0 * s;
                let track_h = (list_rect[3] - 12.0 * s).max(20.0 * s);
                let frac = (list_rect[3] / total_h.max(list_rect[3])).clamp(0.08, 1.0);
                let thumb_h = (track_h * frac).max(24.0 * s).min(track_h);
                let pos = (self.queue_scroll_y / self.queue_max_scroll_y).clamp(0.0, 1.0);
                let thumb_y = track_y + pos * (track_h - thumb_h);
                let hit_rect = [
                    list_rect[0] + list_rect[2] - 12.0 * s,
                    track_y,
                    12.0 * s,
                    track_h,
                ];
                let sb = ScrollbarGeom {
                    track_y,
                    track_h,
                    thumb_y,
                    thumb_h,
                    hit_rect,
                };
                self.queue_scrollbar = Some(sb);
                let is_drag = self.render_layer == self.active_layer()
                    && matches!(self.drag_mode, DragMode::QueueScrollbar { .. });
                let is_hov = self.is_hovered(sb.hit_rect);
                let thumb_w = if is_drag || is_hov { 6.0 * s } else { 4.0 * s };
                let thumb_x = list_rect[0] + list_rect[2] - thumb_w - 2.0 * s;
                let thumb_col = if is_drag {
                    acc
                } else if is_hov {
                    to_u32(with_alpha(pal.mut_fg, 0.72))
                } else {
                    to_u32(with_alpha(pal.mut_fg, 0.35))
                };
                dl.rect(thumb_x, thumb_y, thumb_w, thumb_h, thumb_w * 0.5, thumb_col);
                self.push_hit(sb.hit_rect, HitTarget::QueueScrollbar);
            }
        }

        dl.pop_clip();

        // Docked 68px Footer Real-Time ASCII Audio Deck (VU + Peak Hold + 8-Band Spectrum)
        dl.rect(qx, deck_y, qw, 1.0 * s, 0.0, bdr);
        let bezel = [qx + 8.0 * s, deck_y + 6.0 * s, (qw - 16.0 * s).max(80.0 * s), deck_h - 12.0 * s];
        let bezel_hov = self.is_hovered(bezel);
        dl.rect_bordered(
            bezel[0],
            bezel[1],
            bezel[2],
            bezel[3],
            7.0 * s,
            to_u32(pal.bg),
            1.0 * s,
            if bezel_hov { acc } else { bdr },
        );
        self.draw_toggle_flash_ring(dl, pal, bezel, 7.0 * s, "ascii", s);

        let playing = self.is_playing();
        let px = 9.5 * s;
        let char_w = text.measure(FontFace::Mono, px, "M").max(5.5 * s);
        let inner_x = bezel[0] + 8.0 * s;
        let inner_w = (bezel[2] - 16.0 * s).max(40.0 * s);
        let max_chars = (inner_w / char_w).floor() as usize;
        // Format: "L [" (3) + cells + "]" (1) + " -04dB" (6) => 10 overhead chars
        let vu_cells = max_chars.saturating_sub(10).clamp(8, 16);

        draw_ascii_vu_row(
            text,
            dl,
            pal,
            self.meter.mode,
            'L',
            self.meter.disp_left,
            self.meter.peak_left,
            vu_cells,
            inner_x,
            bezel[1] + 15.0 * s,
            px,
            true,
            playing,
        );
        draw_ascii_vu_row(
            text,
            dl,
            pal,
            self.meter.mode,
            'R',
            self.meter.disp_right,
            self.meter.peak_right,
            vu_cells,
            inner_x,
            bezel[1] + 30.0 * s,
            px,
            true,
            playing,
        );

        // Row 3: 8-band real-time ASCII spectrum + LIVE / IDLE · 0Hz status
        let spec_y = bezel[1] + 46.5 * s;
        let mut sx = inner_x;
        sx += text.draw_char(dl, FontFace::Mono, px, sx, spec_y, mut_fg, '[');
        let levels = match self.meter.mode {
            AsciiMeterMode::ShadeBlock => BLOCK_EIGHTHS,
            AsciiMeterMode::PureAscii => ASCII_LEVELS,
        };
        let ok_col = to_u32(pal.ok);
        let err_col = to_u32(pal.err);
        let floor_col = to_u32(with_alpha(pal.ph, 0.55));
        for &band in &self.meter.disp_bands {
            let (ch, col) = if !playing || band < 0.015 {
                (
                    match self.meter.mode {
                        AsciiMeterMode::ShadeBlock => '▁',
                        AsciiMeterMode::PureAscii => '.',
                    },
                    floor_col,
                )
            } else {
                let idx = ((band.clamp(0.0, 1.0) * 7.99).floor() as usize).min(7);
                let c = if band >= 0.85 {
                    err_col
                } else if band >= 0.62 {
                    acc
                } else {
                    ok_col
                };
                (levels[idx], c)
            };
            sx += text.draw_char(dl, FontFace::Mono, px, sx, spec_y, col, ch);
        }
        let _ = text.draw_char(dl, FontFace::Mono, px, sx, spec_y, mut_fg, ']');

        let status_txt = if playing { "LIVE" } else { "IDLE · 0Hz" };
        let status_col = if playing { ok_col } else { ph };
        let st_w = text.measure(FontFace::Mono, 9.0 * s, status_txt);
        let st_x = (bezel[0] + bezel[2] - 8.0 * s - st_w).max(sx + 8.0 * s);
        let st_avail = (bezel[0] + bezel[2] - 8.0 * s - st_x).max(0.0);
        if st_avail > 16.0 * s {
            text.draw_line(
                dl,
                FontFace::Mono,
                9.0 * s,
                st_x,
                spec_y,
                st_avail + 2.0 * s,
                status_col,
                status_txt,
            );
        }

        self.push_hit(bezel, HitTarget::ToggleAsciiMode);
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_playbar(
        &mut self,
        text: &mut TextEngine,
        dl: &mut DrawList,
        covers: Option<&mut CoverAtlas>,
        pal: &Palette,
        x: f32,
        y: f32,
        w: f32,
        h: f32,
        s: f32,
        cover_reqs: &mut usize,
    ) {
        let bar_a = self.opacity.effective(self.opacity.bar, self.focused);
        let sec = to_u32(with_alpha(pal.sec, bar_a));
        let bdr = to_u32(pal.bdr);
        let fg = to_u32(pal.fg);
        let mut_fg = to_u32(pal.mut_fg);
        let ph = to_u32(pal.ph);
        let sel = to_u32(zone_tint(pal.sel, bar_a));
        let hov = to_u32(zone_tint(pal.hov, bar_a));
        let acc = to_u32(pal.acc);
        let acc_fg = to_u32(pal.acc_fg);

        dl.rect(x, y, w, h, 0.0, sec);
        dl.rect(x, y, w, 1.0 * s, 0.0, bdr);

        // ── Left Zone: Cover art + Track info + Star ─────────────────────
        let art_sz = 56.0 * s;
        let art_x = x + 16.0 * s;
        let art_y = y + (h - art_sz) * 0.5;
        let cover_id = self
            .status
            .song
            .as_ref()
            .and_then(|song| song.cover_art.clone());
        let song_album_id = self
            .status
            .song
            .as_ref()
            .and_then(|song| song.album_id.clone());
        let song_artist_id = self
            .status
            .song
            .as_ref()
            .and_then(|song| song.artist_id.clone());
        let (title, artist_name, album_name, sub, starred, has_song) =
            if let Some(song) = &self.status.song {
                let sub = if song.album.is_empty() {
                    song.artist.clone()
                } else {
                    format!("{} · {}", song.artist, song.album)
                };
                (
                    song.title.clone(),
                    song.artist.clone(),
                    song.album.clone(),
                    sub,
                    song.starred,
                    true,
                )
            } else if let Some(radio) = &self.status.radio {
                (
                    radio.station.clone(),
                    String::new(),
                    String::new(),
                    radio
                        .title
                        .clone()
                        .unwrap_or_else(|| "Internet Radio".to_owned()),
                    false,
                    false,
                )
            } else {
                (
                    "Nothing Playing".to_owned(),
                    String::new(),
                    String::new(),
                    if self.connected {
                        "Pick an album or press Space".to_owned()
                    } else {
                        "Daemon offline".to_owned()
                    },
                    false,
                    false,
                )
            };

        self.draw_cover_tile(
            text,
            dl,
            covers,
            pal,
            cover_id.as_deref(),
            &title,
            Icon::Note,
            art_x,
            art_y,
            art_sz,
            8.0 * s,
            s,
            cover_reqs,
        );
        if let Some(aid) = &song_album_id {
            self.push_hit([art_x, art_y, art_sz, art_sz], HitTarget::OpenAlbum(aid.clone()));
        }

        let left_zone_w = (w * 0.28).clamp(180.0 * s, 320.0 * s);
        let info_x = art_x + art_sz + 14.0 * s;
        let info_w = (left_zone_w - art_sz - 64.0 * s).max(60.0 * s);

        // #1 Track Handshake timing (0..0.22s text decode, 0..0.32s waveform scan-pulse)
        let hs_elapsed = if !self.bench_mode {
            self.playbar_handshake_at
                .map(|at| self.now.saturating_duration_since(at).as_secs_f32())
        } else {
            None
        };
        if hs_elapsed.is_some_and(|e| e >= 0.32) {
            self.playbar_handshake_at = None;
        }
        let hs_text_p = hs_elapsed.filter(|&e| e < 0.22).map(|e| {
            self.visible_shimmers += 1;
            (e / 0.22).clamp(0.0, 1.0)
        });
        let phase = self.shimmer_phase;

        let title_w = text.measure(FontFace::UiSemiBold, 13.5 * s, &title);
        let title_r = [info_x, y + 20.0 * s, title_w.min(info_w), 20.0 * s];
        let title_hov = song_album_id.is_some()
            && title_r[2] > 0.0
            && self.is_hovered(title_r);
        let title_col = if title_hov {
            acc
        } else if has_song || self.status.radio.is_some() {
            fg
        } else {
            mut_fg
        };
        if let Some(p) = hs_text_p {
            draw_shimmer_line(
                text,
                dl,
                FontFace::UiSemiBold,
                13.5 * s,
                info_x,
                y + 36.0 * s,
                info_w,
                title_col,
                pal,
                hash_key("pb-title", &title),
                phase,
                p,
                &title,
            );
        } else {
            text.draw_line(
                dl,
                FontFace::UiSemiBold,
                13.5 * s,
                info_x,
                y + 36.0 * s,
                info_w,
                title_col,
                &title,
            );
        }
        if let Some(aid) = song_album_id
            && title_r[2] > 0.0
        {
            self.push_hit(title_r, HitTarget::OpenAlbum(aid));
        }

        if has_song && let Some(arid) = song_artist_id {
            let artist_w = text.measure(FontFace::UiRegular, 12.0 * s, &artist_name);
            let artist_r = [info_x, y + 42.0 * s, artist_w.min(info_w), 20.0 * s];
            let artist_hov = artist_r[2] > 0.0 && self.is_hovered(artist_r);
            let drawn_artist_w = if let Some(p) = hs_text_p {
                draw_shimmer_line(
                    text,
                    dl,
                    FontFace::UiRegular,
                    12.0 * s,
                    info_x,
                    y + 56.0 * s,
                    info_w,
                    if artist_hov { fg } else { mut_fg },
                    pal,
                    hash_key("pb-artist", &artist_name),
                    phase,
                    p,
                    &artist_name,
                )
            } else {
                text.draw_line(
                    dl,
                    FontFace::UiRegular,
                    12.0 * s,
                    info_x,
                    y + 56.0 * s,
                    info_w,
                    if artist_hov { fg } else { mut_fg },
                    &artist_name,
                )
            };
            if !album_name.is_empty() && info_w - drawn_artist_w > 12.0 * s {
                let suffix = format!(" · {album_name}");
                if let Some(p) = hs_text_p {
                    draw_shimmer_line(
                        text,
                        dl,
                        FontFace::UiRegular,
                        12.0 * s,
                        info_x + drawn_artist_w,
                        y + 56.0 * s,
                        info_w - drawn_artist_w,
                        mut_fg,
                        pal,
                        hash_key("pb-album", &album_name),
                        phase,
                        p,
                        &suffix,
                    );
                } else {
                    text.draw_line(
                        dl,
                        FontFace::UiRegular,
                        12.0 * s,
                        info_x + drawn_artist_w,
                        y + 56.0 * s,
                        info_w - drawn_artist_w,
                        mut_fg,
                        &suffix,
                    );
                }
            }
            if artist_r[2] > 0.0 {
                self.push_hit(artist_r, HitTarget::OpenArtist(arid));
            }
        } else if let Some(p) = hs_text_p {
            draw_shimmer_line(
                text,
                dl,
                FontFace::UiRegular,
                12.0 * s,
                info_x,
                y + 56.0 * s,
                info_w,
                mut_fg,
                pal,
                hash_key("pb-sub", &sub),
                phase,
                p,
                &sub,
            );
        } else {
            text.draw_line(
                dl,
                FontFace::UiRegular,
                12.0 * s,
                info_x,
                y + 56.0 * s,
                info_w,
                mut_fg,
                &sub,
            );
        }

        let caps = self.active_caps();
        let can_star_current = self
            .item_caps(self.status.song.as_ref().and_then(|song| song.source.as_deref()))
            .starred;
        let _ = ph;
        if has_song && can_star_current {
            let star_r = [info_x + info_w + 6.0 * s, y + 26.0 * s, 30.0 * s, 30.0 * s];
            let star_hov = self.is_hovered(star_r);
            if star_hov {
                dl.rect(star_r[0], star_r[1], star_r[2], star_r[3], 6.0 * s, hov);
            }
            draw_icon_centered(
                text,
                dl,
                if starred { Icon::Starred } else { Icon::Star },
                star_r[0] + star_r[2] * 0.5,
                star_r[1] + star_r[3] * 0.5,
                16.0,
                s,
                if starred {
                    acc
                } else if star_hov {
                    fg
                } else {
                    mut_fg
                },
            );
            self.draw_toggle_flash_ring(dl, pal, star_r, 6.0 * s, "star", s);
            self.push_hit(star_r, HitTarget::PlayStarCurrent);
        }

        // ── Center Zone: Transport Controls + Waveform Scrub Bar ─────────
        let cx = x + w * 0.5;
        let btn_y = y + 10.0 * s;
        let play_sz = 36.0 * s;
        let play_r = [cx - play_sz * 0.5, btn_y, play_sz, play_sz];
        dl.rect(play_r[0], play_r[1], play_r[2], play_r[3], play_sz * 0.5, acc);
        let play_cx = play_r[0] + play_sz * 0.5;
        let play_cy = play_r[1] + play_sz * 0.5;
        match self.status.state {
            PlayState::Loading => {
                draw_throbber(dl, play_cx, play_cy, 18.0 * s, self.anim_tick, acc_fg);
                self.visible_throbbers += 1;
            }
            PlayState::Playing => {
                draw_icon_centered(text, dl, Icon::Pause, play_cx, play_cy, 18.0, s, acc_fg);
            }
            PlayState::Paused | PlayState::Stopped => {
                draw_icon_centered(
                    text,
                    dl,
                    Icon::Play,
                    play_cx + 1.0 * s,
                    play_cy,
                    18.0,
                    s,
                    acc_fg,
                );
            }
        }
        self.push_hit(play_r, HitTarget::PlayToggle);

        let prev_r = [play_r[0] - 40.0 * s, btn_y + 3.0 * s, 32.0 * s, 30.0 * s];
        self.draw_icon_btn(text, dl, pal, prev_r, Icon::Prev, 16.0, false, s);
        self.push_hit(prev_r, HitTarget::PlayPrev);

        let next_r = [play_r[0] + play_sz + 8.0 * s, btn_y + 3.0 * s, 32.0 * s, 30.0 * s];
        self.draw_icon_btn(text, dl, pal, next_r, Icon::Next, 16.0, false, s);
        self.push_hit(next_r, HitTarget::PlayNext);

        let shuf_r = [prev_r[0] - 38.0 * s, btn_y + 3.0 * s, 32.0 * s, 30.0 * s];
        self.draw_icon_btn(text, dl, pal, shuf_r, Icon::Shuffle, 15.0, false, s);
        self.draw_toggle_flash_ring(dl, pal, shuf_r, 6.0 * s, "shuf", s);
        self.push_hit(shuf_r, HitTarget::PlayShuffle);

        let rep_icon = if self.status.repeat == Repeat::One {
            Icon::RepeatOne
        } else {
            Icon::Repeat
        };
        let rep_active = self.status.repeat != Repeat::Off;
        let rep_r = [next_r[0] + 38.0 * s, btn_y + 3.0 * s, 32.0 * s, 30.0 * s];
        self.draw_icon_btn(text, dl, pal, rep_r, rep_icon, 15.0, rep_active, s);
        self.draw_toggle_flash_ring(dl, pal, rep_r, 6.0 * s, "rep", s);
        self.push_hit(rep_r, HitTarget::PlayRepeat);

        // Terminal ASCII Waveform / Progress Scrub Bar
        let wave_w = (w * 0.36).clamp(160.0 * s, 460.0 * s);
        let wave_x = cx - wave_w * 0.5;
        let wave_y = y + 54.0 * s;
        let wave_h = 20.0 * s;
        self.scrub_rect = [wave_x, wave_y, wave_w, wave_h];

        let dur = self.effective_duration();
        let pos = self.display_position.max(0.0);
        let is_scrubbing =
            self.render_layer == self.active_layer() && self.drag_mode == DragMode::Scrub;
        let left_clk = format_clock(pos as u64);
        let right_clk = format_clock(dur);
        text.draw_line(
            dl,
            FontFace::Mono,
            11.0 * s,
            wave_x - 46.0 * s,
            wave_y + 14.0 * s,
            42.0 * s,
            if is_scrubbing { acc } else { mut_fg },
            &left_clk,
        );
        text.draw_line(
            dl,
            FontFace::Mono,
            11.0 * s,
            wave_x + wave_w + 8.0 * s,
            wave_y + 14.0 * s,
            48.0 * s,
            mut_fg,
            &right_clk,
        );

        let progress = if dur > 0 {
            (pos / dur as f64).clamp(0.0, 1.0) as f32
        } else {
            0.0
        };
        let is_hov = self.is_hovered(self.scrub_rect);
        let hover_frac = if (is_hov || is_scrubbing) && dur > 0 {
            self.layer_pointer()
                .map(|(mx, _)| ((mx - wave_x) / wave_w).clamp(0.0, 1.0))
        } else {
            None
        };

        let mono_px = 12.0 * s;
        let baseline_y = wave_y + 14.5 * s;
        let cell_w = text.measure(FontFace::Mono, mono_px, "M").max(6.0 * s);
        let cols = (((wave_w - cell_w * 2.4).max(0.0) / cell_w).floor() as usize).clamp(16, 60);
        let grid_w = (cols + 2) as f32 * cell_w;
        let grid_x = wave_x + (wave_w - grid_w) * 0.5;
        let bracket_col = if is_hov || is_scrubbing { acc } else { bdr };

        let seed = hash_str(
            self.status
                .song
                .as_ref()
                .map_or("velplay", |song| song.id.as_str()),
        );
        // #1 Track-Handshake Native ASCII Decode on the Timeline (0..0.32s)
        let hs_scan = hs_elapsed.filter(|&e| e < 0.32).map(|e| {
            self.visible_shimmers += 1;
            (e / 0.32) * cols as f32
        });
        // #2 Native Terminal Buffer Wave on seek or PlayState::Loading
        if self.seek_buffer_until.is_some_and(|u| self.now >= u) {
            self.seek_buffer_until = None;
        }
        let is_buffering = !self.bench_mode
            && (self.status.state == PlayState::Loading
                || self.seek_buffer_until.is_some_and(|u| self.now < u));
        let buf_scan_x = if is_buffering {
            self.visible_shimmers += 1;
            Some((self.shimmer_phase * 2.2).fract() * cols as f32)
        } else {
            None
        };

        let playing = self.is_playing();
        let is_radio = dur == 0 && self.status.radio.is_some();
        let play_col = if dur > 0 {
            if progress >= 0.999 {
                cols - 1
            } else {
                ((progress * cols as f32).floor() as usize).min(cols - 1)
            }
        } else {
            0
        };
        let hover_col = hover_frac.map(|hf| {
            if hf >= 0.999 {
                cols - 1
            } else {
                ((hf * cols as f32).floor() as usize).min(cols - 1)
            }
        });

        let wave_glyphs = match self.meter.mode {
            AsciiMeterMode::ShadeBlock => BLOCK_EIGHTHS,
            AsciiMeterMode::PureAscii => ASCII_LEVELS,
        };
        let hs_glyphs: [char; 5] = match self.meter.mode {
            AsciiMeterMode::ShadeBlock => ['▓', '#', '=', '+', '/'],
            AsciiMeterMode::PureAscii => ['#', '=', '+', '/', '-'],
        };
        let hs_placeholder = match self.meter.mode {
            AsciiMeterMode::ShadeBlock => '░',
            AsciiMeterMode::PureAscii => '.',
        };
        let phase_step = (self.shimmer_phase * 24.0) as u64;
        let audio_boost = if playing && dur > 0 {
            self.meter.disp_left.max(self.meter.disp_right) * 0.28
        } else {
            0.0
        };

        let _ = text.draw_char(
            dl,
            FontFace::Mono,
            mono_px,
            grid_x,
            baseline_y,
            bracket_col,
            '[',
        );

        for i in 0..cols {
            let (mut ch, mut col) = if is_radio {
                if playing {
                    let wv = (i as f32 * 0.28 - self.shimmer_phase * 2.4).sin() * 0.55
                        + (i as f32 * 0.13 + self.shimmer_phase * 1.1).cos() * 0.45;
                    let norm = (wv * 0.5 + 0.5).clamp(0.0, 1.0);
                    match self.meter.mode {
                        AsciiMeterMode::ShadeBlock => {
                            if norm > 0.72 {
                                ('▓', pal.acc)
                            } else if norm > 0.40 {
                                ('▒', with_alpha(pal.acc, 0.72))
                            } else {
                                ('░', with_alpha(pal.acc, 0.42))
                            }
                        }
                        AsciiMeterMode::PureAscii => {
                            if norm > 0.78 {
                                ('+', pal.acc)
                            } else if norm > 0.52 {
                                ('=', with_alpha(pal.acc, 0.78))
                            } else if norm > 0.28 {
                                ('-', with_alpha(pal.acc, 0.55))
                            } else {
                                ('·', with_alpha(pal.mut_fg, 0.45))
                            }
                        }
                    }
                } else {
                    ('·', with_alpha(pal.mut_fg, 0.36))
                }
            } else {
                let frac = i as f32 / cols as f32;
                let env = 0.55 + 0.45 * (frac * std::f32::consts::PI).sin().powf(0.55);
                let s1 = (seed & 0xffff) as f32 * 0.013;
                let s2 = ((seed >> 16) & 0xffff) as f32 * 0.017;
                let wave =
                    (i as f32 * 0.37 + s1).sin() * 0.55 + (i as f32 * 0.89 + s2).cos() * 0.45;
                let mut amp = (0.08 + wave.abs() * 0.88 * env).clamp(0.0, 1.0);
                if audio_boost > 0.0 && i.abs_diff(play_col) <= 1 {
                    amp = (amp + audio_boost).clamp(0.0, 1.0);
                }
                let idx = ((amp * 7.99).floor() as usize).min(7);
                let base_ch = wave_glyphs[idx];

                if dur > 0 && i == play_col {
                    let ph_ch = if is_scrubbing { '█' } else { '|' };
                    let ph_col = if is_scrubbing {
                        pal.fg
                    } else if playing {
                        mix_rgba(pal.acc, pal.fg, 0.65)
                    } else {
                        pal.fg
                    };
                    (ph_ch, ph_col)
                } else if hover_col == Some(i) && dur > 0 {
                    ('|', mix_rgba(pal.acc, pal.fg, 0.35))
                } else if dur > 0 && i < play_col {
                    (base_ch, pal.acc)
                } else if hover_col.is_some_and(|hc| dur > 0 && i > play_col && i < hc) {
                    (base_ch, with_alpha(pal.acc, 0.55))
                } else {
                    (base_ch, with_alpha(pal.mut_fg, 0.36))
                }
            };

            // #1 Track-Handshake Native ASCII Decode frontier (0..0.32s)
            if let Some(frontier) = hs_scan {
                let dist = i as f32 - frontier;
                if dist.abs() < 2.2 {
                    let gi = (seed
                        .wrapping_add(i as u64 * 31)
                        .wrapping_add(phase_step * 7) as usize)
                        % hs_glyphs.len();
                    ch = hs_glyphs[gi];
                    col = mix_rgba(pal.acc, pal.fg, 0.45);
                } else if dist > 1.5 {
                    ch = hs_placeholder;
                    col = with_alpha(pal.mut_fg, 0.28);
                }
            }

            // #2 Native Terminal Buffer Wave (wrapped 6-cell shade sweep)
            if let Some(bx_pos) = buf_scan_x {
                let d0 = (i as f32 - bx_pos).abs();
                let d = d0.min(cols as f32 - d0);
                if d < 3.5 {
                    let (b_ch, b_col) = match self.meter.mode {
                        AsciiMeterMode::ShadeBlock => {
                            if d < 0.7 {
                                ('█', mix_rgba(pal.acc, pal.fg, 0.35))
                            } else if d < 1.5 {
                                ('▓', mix_rgba(pal.acc, pal.fg, 0.20))
                            } else if d < 2.4 {
                                ('▒', pal.acc)
                            } else {
                                ('░', with_alpha(pal.acc, 0.78))
                            }
                        }
                        AsciiMeterMode::PureAscii => {
                            if d < 0.65 {
                                ('#', mix_rgba(pal.acc, pal.fg, 0.35))
                            } else if d < 1.35 {
                                ('+', mix_rgba(pal.acc, pal.fg, 0.20))
                            } else if d < 2.1 {
                                ('=', pal.acc)
                            } else if d < 2.85 {
                                ('-', with_alpha(pal.acc, 0.80))
                            } else {
                                ('.', with_alpha(pal.acc, 0.62))
                            }
                        }
                    };
                    ch = b_ch;
                    col = b_col;
                }
            }

            let cell_x = grid_x + (i + 1) as f32 * cell_w;
            let _ = text.draw_char(
                dl,
                FontFace::Mono,
                mono_px,
                cell_x,
                baseline_y,
                to_u32(col),
                ch,
            );
        }

        let _ = text.draw_char(
            dl,
            FontFace::Mono,
            mono_px,
            grid_x + (cols + 1) as f32 * cell_w,
            baseline_y,
            bracket_col,
            ']',
        );

        // Precision floating monospace scrub timestamp chip ([02:14]) above cursor
        if let (Some(hf), Some((mx, _))) = (hover_frac, self.layer_pointer()) {
            let target_sec = if is_scrubbing {
                pos
            } else {
                hf as f64 * dur as f64
            };
            let chip_txt = format!(
                "[{}]",
                format_clock_padded(target_sec.round().max(0.0) as u64)
            );
            let chip_px = 10.5 * s;
            let chip_tw = text.measure(FontFace::Mono, chip_px, &chip_txt);
            let chip_pad_x = 6.0 * s;
            let chip_w = chip_tw + chip_pad_x * 2.0;
            let chip_h = 18.0 * s;
            let chip_y = wave_y - 24.0 * s;
            let chip_x = (mx - chip_w * 0.5)
                .clamp(wave_x, (wave_x + wave_w - chip_w).max(wave_x));
            dl.rect_bordered(
                chip_x,
                chip_y,
                chip_w,
                chip_h,
                5.0 * s,
                to_u32(pal.bg),
                1.0 * s,
                acc,
            );
            text.draw_line(
                dl,
                FontFace::Mono,
                chip_px,
                chip_x + chip_pad_x,
                chip_y + 13.0 * s,
                chip_tw + 2.0 * s,
                fg,
                &chip_txt,
            );
        }

        self.push_hit(self.scrub_rect, HitTarget::ScrubBar);

        // ── Right Zone: Mute + Volume Bar + Queue Toggle ─────────────────
        let right_end = x + w - 16.0 * s;
        let q_btn = [right_end - 32.0 * s, y + 27.0 * s, 32.0 * s, 30.0 * s];
        self.draw_icon_btn(text, dl, pal, q_btn, Icon::Queue, 16.0, self.queue_open, s);
        self.push_hit(q_btn, HitTarget::ToggleQueue);

        let pct_x = q_btn[0] - 42.0 * s;
        let vol_pct = if self.status.muted { 0 } else { self.status.volume };
        let vol_lbl = format!("{vol_pct}%");
        text.draw_line(
            dl,
            FontFace::Mono,
            11.0 * s,
            pct_x,
            y + 46.0 * s,
            38.0 * s,
            mut_fg,
            &vol_lbl,
        );

        let vol_w = (w * 0.09).clamp(68.0 * s, 112.0 * s);
        let vol_x = pct_x - vol_w - 10.0 * s;
        let vol_y = y + 32.0 * s;
        let vol_h = 20.0 * s;
        self.volume_rect = [vol_x, vol_y, vol_w, vol_h];

        let track_y = vol_y + 7.5 * s;
        let track_h = 5.0 * s;
        dl.rect(vol_x, track_y, vol_w, track_h, 2.5 * s, sel);
        let vfrac = (vol_pct as f32 / 100.0).clamp(0.0, 1.0);
        if vfrac > 0.0 {
            dl.rect(vol_x, track_y, vol_w * vfrac, track_h, 2.5 * s, acc);
        }
        let thumb_sz = 11.0 * s;
        dl.rect(
            vol_x + vol_w * vfrac - thumb_sz * 0.5,
            vol_y + (vol_h - thumb_sz) * 0.5,
            thumb_sz,
            thumb_sz,
            thumb_sz * 0.5,
            fg,
        );
        self.push_hit(self.volume_rect, HitTarget::VolumeBar);

        let mute_r = [vol_x - 38.0 * s, y + 27.0 * s, 32.0 * s, 30.0 * s];
        let vol_icon = if self.status.muted || self.status.volume == 0 {
            Icon::Mute
        } else {
            Icon::Volume
        };
        self.draw_icon_btn(text, dl, pal, mute_r, vol_icon, 16.0, self.status.muted, s);
        self.draw_toggle_flash_ring(dl, pal, mute_r, 6.0 * s, "mute", s);
        self.push_hit(mute_r, HitTarget::PlayMute);

        let mix_r = [mute_r[0] - 36.0 * s, y + 27.0 * s, 32.0 * s, 30.0 * s];
        let has_mix_btn = caps.similar_mix && mix_r[0] > wave_x + wave_w + 60.0 * s;
        if has_mix_btn {
            let mix_active = self.status.mix.is_some();
            if self.status.mix_loading {
                let mix_hov = self.is_hovered(mix_r);
                if mix_active {
                    dl.rect_bordered(
                        mix_r[0],
                        mix_r[1],
                        mix_r[2],
                        mix_r[3],
                        6.0 * s,
                        to_u32(with_alpha(pal.acc, 0.18)),
                        1.0 * s,
                        acc,
                    );
                } else if mix_hov {
                    dl.rect(mix_r[0], mix_r[1], mix_r[2], mix_r[3], 6.0 * s, hov);
                }
                draw_throbber(
                    dl,
                    mix_r[0] + mix_r[2] * 0.5,
                    mix_r[1] + mix_r[3] * 0.5,
                    14.0 * s,
                    self.anim_tick,
                    acc,
                );
                self.visible_throbbers += 1;
            } else {
                self.draw_icon_btn(text, dl, pal, mix_r, Icon::Mix, 15.0, mix_active, s);
            }
            self.draw_toggle_flash_ring(dl, pal, mix_r, 6.0 * s, "mix", s);
            self.push_hit(mix_r, HitTarget::ToggleMix);
        }

        // #6 Monospace Codec / Stream Telemetry Badge + Omni Source Badge (top-right above volume/queue controls)
        if w >= 860.0 * s {
            let mut badge_right = right_end;
            let by = y + 6.0 * s;
            let bh = 17.0 * s;
            if let Some(badge) = format_codec_badge(&self.status) {
                let bw = text.measure(FontFace::Mono, 10.0 * s, &badge) + 12.0 * s;
                let bx = badge_right - bw;
                if bx > rep_r[0] + rep_r[2] + 12.0 * s {
                    dl.rect_bordered(bx, by, bw, bh, 5.0 * s, sel, 1.0 * s, bdr);
                    text.draw_line(
                        dl,
                        FontFace::Mono,
                        10.0 * s,
                        bx + 6.0 * s,
                        by + 12.0 * s,
                        bw - 10.0 * s,
                        mut_fg,
                        &badge,
                    );
                    badge_right = bx - 6.0 * s;
                }
            }
            if let Some(src) = self
                .status
                .song
                .as_ref()
                .and_then(|song| song.source.as_deref())
            {
                let btxt = source_badge_text(src, &self.status.omni_profiles);
                let bw = measure_source_badge(text, &btxt, bh, s);
                let bx = badge_right - bw;
                if bx > rep_r[0] + rep_r[2] + 12.0 * s {
                    draw_source_badge(text, dl, &btxt, bx, by, bh, &src.provider, false, pal, s);
                }
            }
        }

        // #8 Compact Stereo ASCII VU Deck in Playbar right zone (when width >= 1040*s)
        if w >= 1040.0 * s {
            let vu_px = 9.5 * s;
            let sample_w = text.measure(FontFace::Mono, vu_px, "L [##########]");
            let deck_w = sample_w + 12.0 * s;
            let deck_h = 34.0 * s;
            let right_anchor = if has_mix_btn { mix_r[0] } else { mute_r[0] } - 10.0 * s;
            let wave_right_end = wave_x + wave_w + 58.0 * s;
            let (deck_x, deck_y) = if right_anchor - deck_w >= wave_right_end {
                (right_anchor - deck_w, y + (h - deck_h) * 0.5)
            } else {
                // Sit cleanly in the upper right lane above the waveform row (y+10..y+44 < y+54)
                let dx = right_anchor - deck_w;
                (dx, y + 10.0 * s)
            };
            if deck_x > rep_r[0] + rep_r[2] + 8.0 * s {
                let bezel = [deck_x, deck_y, deck_w, deck_h];
                let bezel_hov = self.is_hovered(bezel);
                dl.rect_bordered(
                    bezel[0],
                    bezel[1],
                    bezel[2],
                    bezel[3],
                    6.0 * s,
                    to_u32(pal.bg),
                    1.0 * s,
                    if bezel_hov { acc } else { bdr },
                );
                self.draw_toggle_flash_ring(dl, pal, bezel, 6.0 * s, "ascii", s);
                let playing = self.is_playing();
                draw_ascii_vu_row(
                    text,
                    dl,
                    pal,
                    self.meter.mode,
                    'L',
                    self.meter.disp_left,
                    self.meter.peak_left,
                    10,
                    bezel[0] + 6.0 * s,
                    bezel[1] + 13.5 * s,
                    vu_px,
                    false,
                    playing,
                );
                draw_ascii_vu_row(
                    text,
                    dl,
                    pal,
                    self.meter.mode,
                    'R',
                    self.meter.disp_right,
                    self.meter.peak_right,
                    10,
                    bezel[0] + 6.0 * s,
                    bezel[1] + 27.0 * s,
                    vu_px,
                    false,
                    playing,
                );
                self.push_hit(bezel, HitTarget::ToggleAsciiMode);
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_toast(
        &mut self,
        text: &mut TextEngine,
        dl: &mut DrawList,
        pal: &Palette,
        w: f32,
        body_h: f32,
        s: f32,
        tag: &str,
        detail: &str,
        created: Instant,
    ) {
        let elapsed = self.now.saturating_duration_since(created).as_secs_f32();
        if elapsed >= 2.4 {
            self.toast = None;
            return;
        }
        let elapsed_ms = (elapsed * 1000.0) as u64;
        if !self.bench_mode && (elapsed_ms < 180 || (2180..=2420).contains(&elapsed_ms)) {
            self.visible_shimmers += 1;
        }
        let alpha = if elapsed <= 2.2 {
            1.0
        } else {
            ((2.4 - elapsed) / 0.2).clamp(0.0, 1.0)
        };
        let tag_str = format!("[{tag}]");
        let full_str = if detail.is_empty() {
            tag_str.clone()
        } else {
            format!("{tag_str} {detail}")
        };

        let px_sz = 12.0 * s;
        let tw = text.measure(FontFace::Mono, px_sz, &full_str);
        let cursor_pad = 10.0 * s;
        let pw = (tw + 24.0 * s + cursor_pad).min((w - 32.0 * s).max(100.0 * s));
        let ph = 32.0 * s;
        let px = w - pw - 20.0 * s;
        let py = (body_h - ph - 14.0 * s).max(14.0 * s);
        let shadow_a = ((if pal.light { 0x30 } else { 0x70 }) as f32 * alpha).round() as u8;
        dl.shadow(
            px,
            py,
            pw,
            ph,
            8.0 * s,
            12.0 * s,
            4.0 * s,
            rgba(0, 0, 0, shadow_a),
        );
        let overlays_a = self.opacity.effective(self.opacity.overlays, self.focused);
        dl.rect_bordered(
            px,
            py,
            pw,
            ph,
            8.0 * s,
            to_u32(with_alpha(pal.sec, alpha * overlays_a)),
            1.0 * s,
            to_u32(with_alpha(pal.acc, 0.75 * alpha)),
        );

        let tx = px + 12.0 * s;
        let ty = py + 20.5 * s;
        let max_tw = (pw - 24.0 * s - cursor_pad).max(20.0 * s);
        if elapsed < 0.14 && !self.bench_mode {
            let p = (elapsed / 0.14).clamp(0.0, 1.0);
            let dw = draw_shimmer_line(
                text,
                dl,
                FontFace::Mono,
                px_sz,
                tx,
                ty,
                max_tw,
                to_u32(with_alpha(pal.fg, alpha)),
                pal,
                hash_key("toast", &full_str),
                self.shimmer_phase,
                p,
                &full_str,
            );
            let _ = text.draw_char(
                dl,
                FontFace::Mono,
                px_sz,
                tx + dw + 2.0 * s,
                ty,
                to_u32(with_alpha(pal.acc, alpha)),
                '█',
            );
        } else {
            let tag_w = text.draw_line(
                dl,
                FontFace::Mono,
                px_sz,
                tx,
                ty,
                max_tw,
                to_u32(with_alpha(pal.acc, alpha)),
                &tag_str,
            );
            if !detail.is_empty() && max_tw - tag_w > 6.0 * s {
                let rest = format!(" {detail}");
                text.draw_line(
                    dl,
                    FontFace::Mono,
                    px_sz,
                    tx + tag_w,
                    ty,
                    max_tw - tag_w,
                    to_u32(with_alpha(pal.fg, alpha)),
                    &rest,
                );
            }
        }
    }

    fn draw_command_palette(
        &mut self,
        text: &mut TextEngine,
        dl: &mut DrawList,
        pal: &Palette,
        w: f32,
        h: f32,
        s: f32,
    ) {
        let overlays_a = self.opacity.effective(self.opacity.overlays, self.focused);
        let scrim_a = self.opacity.scrim.clamp(0.0, 1.0);
        let bg = to_u32(with_alpha(pal.bg, overlays_a));
        let sec = to_u32(with_alpha(pal.sec, overlays_a));
        let sel = to_u32(zone_tint(pal.sel, overlays_a));
        let hov = to_u32(zone_tint(pal.hov, overlays_a));
        let bdr = to_u32(pal.bdr);
        let fg = to_u32(pal.fg);
        let mut_fg = to_u32(pal.mut_fg);
        let ph = to_u32(pal.ph);
        let acc = to_u32(pal.acc);

        // Dimmed full-window scrim (clicking outside closes palette)
        let scrim = modulate_alpha(if pal.light { 0x0000_0052 } else { 0x0000_0094 }, scrim_a);
        dl.rect(0.0, 0.0, w, h, 0.0, scrim);
        self.push_hit([0.0, 0.0, w, h], HitTarget::PaletteBackdrop);

        let entries = self.build_palette_entries();
        let total = entries.len();
        if total > 0 && self.palette_selected >= total {
            self.palette_selected = total - 1;
        }
        let max_vis = 8usize;
        let vis_count = total.min(max_vis);
        let start_idx = if total <= max_vis {
            0
        } else if self.palette_selected >= max_vis {
            (self.palette_selected + 1 - max_vis).min(total - max_vis)
        } else {
            0
        };

        let cw = (540.0 * s).min((w - 32.0 * s).max(260.0 * s));
        let cx = ((w - cw) * 0.5).max(16.0 * s);
        let cy = 84.0 * s;
        let hdr_h = 46.0 * s;
        let row_h = 38.0 * s;
        let body_rows_h = vis_count.max(1) as f32 * row_h + 12.0 * s;
        let ch = hdr_h + 1.0 * s + body_rows_h;

        dl.shadow(
            cx,
            cy,
            cw,
            ch,
            12.0 * s,
            26.0 * s,
            10.0 * s,
            rgba(0, 0, 0, if pal.light { 0x38 } else { 0x88 }),
        );
        dl.rect_bordered(
            cx,
            cy,
            cw,
            ch,
            12.0 * s,
            sec,
            1.0 * s,
            to_u32(with_alpha(pal.acc, 0.65)),
        );
        self.push_hit([cx, cy, cw, ch], HitTarget::PaletteCard);

        // Prompt input row: "> " + query + blinking '█' block cursor + right hint
        let prompt_y = cy + 28.5 * s;
        let prompt_px = 14.0 * s;
        let prompt_x = cx + 16.0 * s;
        let prompt_w = text.draw_line(
            dl,
            FontFace::Mono,
            prompt_px,
            prompt_x,
            prompt_y,
            24.0 * s,
            acc,
            "> ",
        );
        let qx = prompt_x + prompt_w;
        let hint = "ESC to close · ↑↓ navigate · ENTER run";
        let hint_px = 9.5 * s;
        let hint_w = text.measure(FontFace::Mono, hint_px, hint);
        let hint_x = cx + cw - 14.0 * s - hint_w;

        let max_q_w = (cw - 48.0 * s - prompt_w).max(80.0 * s);
        let query_display = tail_fitting(text, FontFace::Mono, prompt_px, &self.palette_query, max_q_w);
        let drawn_q_w = if !query_display.is_empty() {
            text.draw_line(
                dl,
                FontFace::Mono,
                prompt_px,
                qx,
                prompt_y,
                max_q_w,
                fg,
                &query_display,
            )
        } else {
            0.0
        };

        let elapsed_ms = self
            .now
            .saturating_duration_since(self.palette_opened_at)
            .as_millis() as u64;
        let cursor_visible = self.bench_mode || (elapsed_ms / 530).is_multiple_of(2);
        let cursor_x = qx + drawn_q_w + 1.0 * s;
        if cursor_visible {
            let _ = text.draw_char(dl, FontFace::Mono, prompt_px, cursor_x, prompt_y, acc, '█');
        }
        if cursor_x + 16.0 * s < hint_x {
            text.draw_line(
                dl,
                FontFace::Mono,
                hint_px,
                hint_x,
                prompt_y - 1.0 * s,
                hint_w + 4.0 * s,
                ph,
                hint,
            );
        }

        dl.rect(cx + 1.0 * s, cy + hdr_h, cw - 2.0 * s, 1.0 * s, 0.0, bdr);

        // Result rows (max 8 visible rows, staggered 0.16s shimmer decode on open/query change)
        let list_y = cy + hdr_h + 7.0 * s;
        if entries.is_empty() {
            text.draw_line(
                dl,
                FontFace::Mono,
                12.0 * s,
                cx + 18.0 * s,
                list_y + 22.0 * s,
                cw - 36.0 * s,
                mut_fg,
                "No matching commands or items.",
            );
            return;
        }

        let open_elapsed = self
            .now
            .saturating_duration_since(self.palette_opened_at)
            .as_secs_f32();
        let phase = self.shimmer_phase;

        for (vis_idx, entry) in entries
            .iter()
            .enumerate()
            .skip(start_idx)
            .take(max_vis)
            .enumerate()
        {
            let (actual_idx, entry) = entry;
            let ry = list_y + vis_idx as f32 * row_h;
            let rr = [cx + 8.0 * s, ry, cw - 16.0 * s, row_h - 4.0 * s];
            let is_sel = actual_idx == self.palette_selected;
            let is_hov = self.is_hovered(rr);

            if is_sel {
                dl.rect(rr[0], rr[1], rr[2], rr[3], 6.0 * s, sel);
                dl.rect(rr[0], rr[1] + 5.0 * s, 2.0 * s, rr[3] - 10.0 * s, 1.0 * s, acc);
            } else if is_hov {
                dl.rect(rr[0], rr[1], rr[2], rr[3], 6.0 * s, hov);
            }

            let row_delay = vis_idx as f32 * 0.016;
            let p = if self.bench_mode {
                1.0
            } else {
                ((open_elapsed - row_delay) / 0.16).clamp(0.0, 1.0)
            };
            if p < 1.0 {
                self.visible_shimmers += 1;
            }

            // Mono tag chip
            let tag_px = 9.5 * s;
            let tag_w = text.measure(FontFace::Mono, tag_px, entry.tag) + 10.0 * s;
            let tag_r = [rr[0] + 10.0 * s, rr[1] + 7.5 * s, tag_w, 19.0 * s];
            let is_accent_tag = entry.tag == "[CMD]" || entry.tag == "[SEARCH]";
            dl.rect_bordered(
                tag_r[0],
                tag_r[1],
                tag_r[2],
                tag_r[3],
                4.0 * s,
                if is_accent_tag {
                    to_u32(with_alpha(pal.acc, 0.14))
                } else {
                    bg
                },
                1.0 * s,
                if is_accent_tag {
                    to_u32(with_alpha(pal.acc, 0.45))
                } else {
                    bdr
                },
            );
            text.draw_line(
                dl,
                FontFace::Mono,
                tag_px,
                tag_r[0] + 5.0 * s,
                tag_r[1] + 13.0 * s,
                tag_w - 6.0 * s,
                if is_accent_tag { acc } else { mut_fg },
                entry.tag,
            );

            let lbl_x = tag_r[0] + tag_r[2] + 10.0 * s;
            let det_w = text.measure(FontFace::Mono, 10.5 * s, &entry.detail).min(170.0 * s);
            let lbl_max_w = (rr[0] + rr[2] - lbl_x - det_w - 22.0 * s).max(80.0 * s);
            let lbl_face = if entry.tag == "[CMD]" {
                FontFace::Mono
            } else {
                FontFace::UiSemiBold
            };
            let key = hash_key("pal", &entry.label) ^ (actual_idx as u64);
            draw_shimmer_line(
                text,
                dl,
                lbl_face,
                12.5 * s,
                lbl_x,
                rr[1] + 21.5 * s,
                lbl_max_w,
                if is_sel { fg } else { mut_fg },
                pal,
                key,
                phase,
                p,
                &entry.label,
            );

            if !entry.detail.is_empty() {
                let dx = rr[0] + rr[2] - det_w - 12.0 * s;
                if dx > lbl_x + 40.0 * s {
                    text.draw_line(
                        dl,
                        FontFace::Mono,
                        10.5 * s,
                        dx,
                        rr[1] + 21.5 * s,
                        det_w + 4.0 * s,
                        ph,
                        &entry.detail,
                    );
                }
            }

            self.push_hit(rr, HitTarget::PaletteItem(actual_idx));
        }
    }

    fn draw_login_modal(
        &mut self,
        text: &mut TextEngine,
        dl: &mut DrawList,
        pal: &Palette,
        w: f32,
        h: f32,
        s: f32,
    ) {
        let overlays_a = self.opacity.effective(self.opacity.overlays, self.focused);
        let scrim_a = self.opacity.scrim.clamp(0.0, 1.0);
        let bg = to_u32(with_alpha(pal.bg, overlays_a));
        let sec = to_u32(with_alpha(pal.sec, overlays_a));
        let sel = to_u32(zone_tint(pal.sel, overlays_a));
        let hov = to_u32(zone_tint(pal.hov, overlays_a));
        let bdr = to_u32(pal.bdr);
        let fg = to_u32(pal.fg);
        let mut_fg = to_u32(pal.mut_fg);
        let ph = to_u32(pal.ph);
        let acc = to_u32(pal.acc);
        let acc_fg = to_u32(pal.acc_fg);
        let ok = to_u32(pal.ok);
        let err = to_u32(pal.err);

        let scrim = modulate_alpha(if pal.light { 0x0000_0066 } else { 0x0000_00A8 }, scrim_a);
        dl.rect(0.0, 0.0, w, h, 0.0, scrim);
        self.push_hit([0.0, 0.0, w, h], HitTarget::LoginBackdrop);

        let auth = self.selected_auth_kind();
        let specs = self.selected_login_field_specs();
        let show_ytm_browsers =
            self.selected_provider_id() == Some("ytmusic") && !self.detected_browsers.is_empty();
        let n_browser_rows = if show_ytm_browsers {
            self.detected_browsers.len().div_ceil(4)
        } else {
            0
        };
        let ytm_browser_h = if show_ytm_browsers {
            44.0 * s + n_browser_rows as f32 * 34.0 * s
        } else {
            0.0
        };
        let n_tabs = self.providers.len();
        let show_provider_tabs = n_tabs > 1;
        let header_extra_h = if self.status.authenticated {
            8.0 * s
        } else {
            0.0
        };
        let show_legacy_hint = self.providers.is_empty() && self.connected;
        let legacy_hint_h = if show_legacy_hint { 34.0 * s } else { 0.0 };
        let cols_per_row = if n_tabs <= 5 {
            n_tabs.max(1)
        } else {
            n_tabs.div_ceil(2).min(5)
        };
        let n_tab_rows = if show_provider_tabs {
            n_tabs.div_ceil(cols_per_row)
        } else {
            0
        };
        let tab_row_h = if show_provider_tabs {
            n_tab_rows as f32 * 34.0 * s + 6.0 * s
        } else {
            0.0
        };
        let base_cw = if n_tabs > 3 { 460.0 } else { 420.0 };
        let cw = (base_cw * s).min((w - 32.0 * s).max(240.0 * s));
        let pad = 24.0 * s;
        let fw = (cw - pad * 2.0).max(120.0 * s);
        let err_lines = self
            .login_error
            .as_deref()
            .map(|msg| wrap_text_lines(text, FontFace::UiRegular, 12.0 * s, fw, msg, 3))
            .unwrap_or_default();
        let err_extra_h = (err_lines.len().saturating_sub(1) as f32) * 16.0 * s;
        let max_modal_h = (h - 32.0 * s).max(240.0 * s);
        let saved_row_h = 32.0 * s;
        let show_omni_row = self.saved_profiles.len() >= 2;
        let omni_banner_h = if show_omni_row { 40.0 * s } else { 0.0 };
        let mut saved_vis_rows = self.saved_profiles.len().min(3);
        let mut local_vis_rows = self.login_paths.len().min(4);
        let compute_layout_h = |saved_rows: usize, local_rows: usize| -> (f32, f32, f32) {
            let saved_h = if saved_rows > 0 {
                omni_banner_h + (saved_rows as f32 * saved_row_h + 4.0 * s) + 56.0 * s
            } else {
                0.0
            };
            let f_h = if auth == AuthKind::LocalPath {
                if self.login_paths.is_empty() {
                    106.0 * s
                } else {
                    62.0 * s + 16.0 * s + (local_rows as f32 * 28.0 * s + 4.0 * s) + 4.0 * s
                }
            } else if specs.is_empty() {
                86.0 * s
            } else {
                specs.len() as f32 * 66.0 * s + ytm_browser_h
            };
            let total_h =
                170.0 * s + header_extra_h + saved_h + tab_row_h + legacy_hint_h + f_h + err_extra_h;
            (saved_h, f_h, total_h)
        };
        while saved_vis_rows > 1 && compute_layout_h(saved_vis_rows, local_vis_rows).2 > max_modal_h {
            saved_vis_rows -= 1;
        }
        while local_vis_rows > 1 && compute_layout_h(saved_vis_rows, local_vis_rows).2 > max_modal_h {
            local_vis_rows -= 1;
        }
        let (saved_section_h, fields_h, raw_ch) = compute_layout_h(saved_vis_rows, local_vis_rows);
        let ch = raw_ch.min(max_modal_h);
        let anchor_h = if show_provider_tabs {
            (368.0 * s + header_extra_h + saved_section_h + tab_row_h)
                .max(ch)
                .min(max_modal_h)
        } else {
            ch
        };
        let cx = ((w - cw) * 0.5).max(16.0 * s);
        let cy = ((h - anchor_h) * 0.5).max(16.0 * s);

        dl.shadow(
            cx,
            cy,
            cw,
            ch,
            14.0 * s,
            28.0 * s,
            10.0 * s,
            rgba(0, 0, 0, if pal.light { 0x38 } else { 0x88 }),
        );
        dl.rect_bordered(cx, cy, cw, ch, 14.0 * s, sec, 1.0 * s, bdr);
        self.push_hit([cx, cy, cw, ch], HitTarget::LoginCard);

        // Top bar: BrandMark + title (+ active backend subtitle) + Close button
        draw_icon_centered(
            text,
            dl,
            Icon::BrandMark,
            cx + pad + 10.0 * s,
            cy + if self.status.authenticated { 34.0 } else { 32.0 } * s,
            20.0,
            s,
            acc,
        );
        let modal_title = self.login_modal_title();
        text.draw_line(
            dl,
            FontFace::UiSemiBold,
            18.0 * s,
            cx + pad + 28.0 * s,
            cy + if self.status.authenticated { 32.0 } else { 38.0 } * s,
            (cw - pad * 2.0 - 64.0 * s).max(80.0 * s),
            fg,
            &modal_title,
        );
        if self.status.authenticated {
            let subtitle = if let Some(active_name) = self.active_provider_name() {
                format!("Current: {active_name}")
            } else {
                "Switch music backend".to_owned()
            };
            text.draw_line(
                dl,
                FontFace::Mono,
                10.5 * s,
                cx + pad + 28.0 * s,
                cy + 50.0 * s,
                (cw - pad * 2.0 - 64.0 * s).max(80.0 * s),
                mut_fg,
                &subtitle,
            );
        }
        let close_r = [cx + cw - pad - 28.0 * s, cy + 18.0 * s, 28.0 * s, 28.0 * s];
        let close_hov = self.is_hovered(close_r);
        dl.rect_bordered(
            close_r[0],
            close_r[1],
            close_r[2],
            close_r[3],
            6.0 * s,
            if close_hov { hov } else { sel },
            1.0 * s,
            bdr,
        );
        draw_icon_centered(
            text,
            dl,
            Icon::Remove,
            close_r[0] + close_r[2] * 0.5,
            close_r[1] + close_r[3] * 0.5,
            14.0,
            s,
            if close_hov { fg } else { mut_fg },
        );
        self.push_hit(close_r, HitTarget::CloseLogin);

        let hdr_bottom = cy + 56.0 * s + header_extra_h;
        dl.rect(cx + pad, hdr_bottom, cw - pad * 2.0, 1.0 * s, 0.0, bdr);

        // Optional Saved Accounts 1-click switcher above provider tabs/form
        let fx = cx + pad;
        let section_top = hdr_bottom + saved_section_h;
        if saved_vis_rows > 0 {
            let mut sy = hdr_bottom + 10.0 * s;
            text.draw_line(
                dl,
                FontFace::Mono,
                10.0 * s,
                fx,
                sy + 10.0 * s,
                fw,
                mut_fg,
                "SAVED ACCOUNTS",
            );
            sy += 14.0 * s;

            // Pinned "All Providers (Omni)" row when >= 2 saved profiles exist
            if show_omni_row {
                let omni_r = [fx, sy, fw, 34.0 * s];
                let omni_active = self.is_omni_active();
                let omni_hov = self.is_hovered(omni_r);
                dl.rect_bordered(
                    omni_r[0],
                    omni_r[1],
                    omni_r[2],
                    omni_r[3],
                    8.0 * s,
                    if omni_active {
                        to_u32(with_alpha(pal.acc, if pal.light { 0.14 } else { 0.16 }))
                    } else if omni_hov {
                        hov
                    } else {
                        bg
                    },
                    1.0 * s,
                    if omni_active || omni_hov { acc } else { bdr },
                );

                let dot_sz = 6.0 * s;
                let dot_x = omni_r[0] + 12.0 * s;
                let dot_y = omni_r[1] + (omni_r[3] - dot_sz) * 0.5;
                if omni_active {
                    dl.rect(dot_x, dot_y, dot_sz, dot_sz, dot_sz * 0.5, ok);
                } else {
                    dl.rect_bordered(
                        dot_x,
                        dot_y,
                        dot_sz,
                        dot_sz,
                        dot_sz * 0.5,
                        0,
                        1.0 * s,
                        mut_fg,
                    );
                }

                let badge_h = 17.0 * s;
                let badge_x = omni_r[0] + 24.0 * s;
                let badge_y = omni_r[1] + (omni_r[3] - badge_h) * 0.5;
                let badge_w = draw_source_badge(
                    text, dl, "OMNI", badge_x, badge_y, badge_h, "omni", false, pal, s,
                );

                let hint_txt = if omni_active { "Active" } else { "Merge" };
                let hint_face = if omni_active || omni_hov {
                    FontFace::UiSemiBold
                } else {
                    FontFace::UiRegular
                };
                let hint_w = text.measure(hint_face, 10.5 * s, hint_txt);
                let hint_x = omni_r[0] + omni_r[2] - hint_w - 12.0 * s;
                text.draw_line(
                    dl,
                    hint_face,
                    10.5 * s,
                    hint_x,
                    omni_r[1] + 21.0 * s,
                    hint_w + 4.0 * s,
                    if omni_active {
                        ok
                    } else if omni_hov {
                        acc
                    } else {
                        mut_fg
                    },
                    hint_txt,
                );

                let total_n = self.saved_profiles.len();
                let enabled_k = self
                    .saved_profiles
                    .iter()
                    .filter(|p| !self.omni_excluded.iter().any(|ex| ex == &p.id))
                    .count();
                let omni_lbl = format!("All Providers ({enabled_k} of {total_n})");
                let lbl_x = badge_x + badge_w + 8.0 * s;
                let lbl_max_w = (hint_x - lbl_x - 8.0 * s).max(40.0 * s);
                text.draw_line(
                    dl,
                    if omni_active {
                        FontFace::UiSemiBold
                    } else {
                        FontFace::UiRegular
                    },
                    12.0 * s,
                    lbl_x,
                    omni_r[1] + 21.0 * s,
                    lbl_max_w,
                    fg,
                    &omni_lbl,
                );

                self.push_hit(omni_r, HitTarget::SwitchOmni);
                sy += omni_banner_h;
            }

            let vis_h = saved_vis_rows as f32 * saved_row_h;
            let list_h = vis_h + 4.0 * s;
            let list_r = [fx, sy, fw, list_h];
            self.saved_profiles_rect = list_r;
            let total_h = self.saved_profiles.len() as f32 * saved_row_h;
            self.saved_profiles_max_scroll = (total_h - vis_h).max(0.0);
            self.saved_profiles_scroll = self
                .saved_profiles_scroll
                .clamp(0.0, self.saved_profiles_max_scroll);

            dl.rect_bordered(
                list_r[0],
                list_r[1],
                list_r[2],
                list_r[3],
                8.0 * s,
                bg,
                1.0 * s,
                bdr,
            );

            dl.push_clip(list_r[0], list_r[1], list_r[2], list_r[3]);
            let profiles = self.saved_profiles.clone();
            let scroll_bar_pad = if self.saved_profiles_max_scroll > 0.0 {
                6.0 * s
            } else {
                0.0
            };
            for (idx, prof) in profiles.iter().enumerate() {
                let ry =
                    list_r[1] + 2.0 * s + idx as f32 * saved_row_h - self.saved_profiles_scroll;
                if ry + saved_row_h < list_r[1] || ry > list_r[1] + list_r[3] {
                    continue;
                }
                let rr = [
                    list_r[0] + 2.0 * s,
                    ry,
                    list_r[2] - 4.0 * s - scroll_bar_pad,
                    saved_row_h,
                ];
                if idx > 0 {
                    dl.rect(
                        rr[0] + 8.0 * s,
                        rr[1],
                        (rr[2] - 16.0 * s).max(10.0 * s),
                        1.0 * s,
                        0.0,
                        to_u32(with_alpha(pal.bdr, 0.55)),
                    );
                }

                let rem_r = [
                    rr[0] + rr[2] - 24.0 * s,
                    rr[1] + 4.0 * s,
                    22.0 * s,
                    saved_row_h - 8.0 * s,
                ];
                let tog_r = [
                    rem_r[0] - 26.0 * s,
                    rr[1] + 5.0 * s,
                    22.0 * s,
                    saved_row_h - 10.0 * s,
                ];
                let rem_hov = self.is_hovered_clipped(rem_r, list_r);
                let tog_hov = show_omni_row && self.is_hovered_clipped(tog_r, list_r) && !rem_hov;
                let row_hov = self.is_hovered_clipped(rr, list_r) && !rem_hov && !tog_hov;
                let is_active = self.is_profile_active(&prof.id);

                if row_hov {
                    dl.rect(rr[0], rr[1] + 1.0 * s, rr[2], rr[3] - 2.0 * s, 5.0 * s, hov);
                } else if is_active {
                    dl.rect(
                        rr[0],
                        rr[1] + 1.0 * s,
                        rr[2],
                        rr[3] - 2.0 * s,
                        5.0 * s,
                        to_u32(with_alpha(pal.ok, 0.08)),
                    );
                }

                // Active indicator dot
                let dot_sz = 6.0 * s;
                let dot_x = rr[0] + 10.0 * s;
                let dot_y = rr[1] + (saved_row_h - dot_sz) * 0.5;
                if is_active {
                    dl.rect(dot_x, dot_y, dot_sz, dot_sz, dot_sz * 0.5, ok);
                } else {
                    dl.rect_bordered(
                        dot_x,
                        dot_y,
                        dot_sz,
                        dot_sz,
                        dot_sz * 0.5,
                        0,
                        1.0 * s,
                        mut_fg,
                    );
                }

                // Compact uppercase provider badge in FontFace::Mono
                let badge_txt = Self::provider_badge_label(&prof.provider);
                let badge_tw = text.measure(FontFace::Mono, 9.5 * s, &badge_txt);
                let badge_w = (badge_tw + 10.0 * s).max(28.0 * s);
                let badge_h = 17.0 * s;
                let badge_x = rr[0] + 22.0 * s;
                let badge_y = rr[1] + (saved_row_h - badge_h) * 0.5;
                dl.rect_bordered(
                    badge_x,
                    badge_y,
                    badge_w,
                    badge_h,
                    4.0 * s,
                    if is_active {
                        to_u32(with_alpha(pal.acc, 0.16))
                    } else {
                        sel
                    },
                    1.0 * s,
                    if is_active { acc } else { bdr },
                );
                text.draw_line(
                    dl,
                    FontFace::Mono,
                    9.5 * s,
                    badge_x + ((badge_w - badge_tw) * 0.5).max(2.0 * s),
                    badge_y + 12.0 * s,
                    badge_w,
                    if is_active { acc } else { mut_fg },
                    &badge_txt,
                );

                // Right-aligned Switch / Active hint
                let hint_txt = if is_active { "Active" } else { "Switch" };
                let hint_face = if is_active || row_hov {
                    FontFace::UiSemiBold
                } else {
                    FontFace::UiRegular
                };
                let hint_w = text.measure(hint_face, 10.5 * s, hint_txt);
                let hint_anchor = if show_omni_row { tog_r[0] } else { rem_r[0] };
                let hint_x = hint_anchor - hint_w - 8.0 * s;
                let hint_col = if is_active {
                    ok
                } else if row_hov {
                    acc
                } else {
                    mut_fg
                };
                text.draw_line(
                    dl,
                    hint_face,
                    10.5 * s,
                    hint_x,
                    rr[1] + 20.0 * s,
                    hint_w + 4.0 * s,
                    hint_col,
                    hint_txt,
                );

                // Account label (cleanly truncated)
                let lbl_x = badge_x + badge_w + 8.0 * s;
                let lbl_max_w = (hint_x - lbl_x - 8.0 * s).max(40.0 * s);
                let lbl_face = if is_active {
                    FontFace::UiSemiBold
                } else {
                    FontFace::UiRegular
                };
                text.draw_line(
                    dl,
                    lbl_face,
                    12.0 * s,
                    lbl_x,
                    rr[1] + 20.0 * s,
                    lbl_max_w,
                    fg,
                    &prof.label,
                );

                // Compact Omni membership checkbox pill (`[✓]` / `[ ]`) when >= 2 saved accounts
                if show_omni_row {
                    let included = !self.omni_excluded.iter().any(|ex| ex == &prof.id);
                    dl.rect_bordered(
                        tog_r[0],
                        tog_r[1],
                        tog_r[2],
                        tog_r[3],
                        4.0 * s,
                        if included {
                            to_u32(with_alpha(pal.ok, if pal.light { 0.14 } else { 0.18 }))
                        } else if tog_hov {
                            sel
                        } else {
                            0
                        },
                        1.0 * s,
                        if tog_hov {
                            acc
                        } else if included {
                            ok
                        } else {
                            bdr
                        },
                    );
                    if included {
                        draw_icon_centered(
                            text,
                            dl,
                            Icon::Check,
                            tog_r[0] + tog_r[2] * 0.5,
                            tog_r[1] + tog_r[3] * 0.5,
                            11.0,
                            s,
                            ok,
                        );
                    }
                }

                // Compact `×` forget button with distinct hover highlight
                if rem_hov {
                    dl.rect(rem_r[0], rem_r[1], rem_r[2], rem_r[3], 5.0 * s, sel);
                }
                draw_icon_centered(
                    text,
                    dl,
                    Icon::Remove,
                    rem_r[0] + rem_r[2] * 0.5,
                    rem_r[1] + rem_r[3] * 0.5,
                    11.0,
                    s,
                    if rem_hov { err } else { mut_fg },
                );

                // Push row hit first, Omni toggle & forget buttons on top so they win cleanly.
                self.push_clipped_hit(rr, list_r, HitTarget::SwitchProfile(idx));
                if show_omni_row {
                    self.push_clipped_hit(tog_r, list_r, HitTarget::ToggleOmniProfile(idx));
                }
                self.push_clipped_hit(rem_r, list_r, HitTarget::ForgetProfile(idx));
            }
            dl.pop_clip();

            if self.saved_profiles_max_scroll > 0.0 {
                let track_x = list_r[0] + list_r[2] - 5.0 * s;
                let track_y = list_r[1] + 4.0 * s;
                let track_h = (list_r[3] - 8.0 * s).max(16.0 * s);
                let thumb_h = (track_h * (vis_h / total_h.max(1.0))).max(18.0 * s);
                let frac =
                    (self.saved_profiles_scroll / self.saved_profiles_max_scroll).clamp(0.0, 1.0);
                let thumb_y = track_y + frac * (track_h - thumb_h).max(0.0);
                dl.rect(track_x, thumb_y, 3.0 * s, thumb_h, 1.5 * s, mut_fg);
            }

            // Thin divider + ADD OR SWITCH BACKEND micro-header above provider tabs
            let div_y = list_r[1] + list_r[3] + 10.0 * s;
            dl.rect(fx, div_y, fw, 1.0 * s, 0.0, bdr);
            text.draw_line(
                dl,
                FontFace::Mono,
                10.0 * s,
                fx,
                div_y + 19.0 * s,
                fw,
                mut_fg,
                "ADD OR SWITCH BACKEND",
            );
        } else {
            self.saved_profiles_scroll = 0.0;
            self.saved_profiles_max_scroll = 0.0;
            self.saved_profiles_rect = [0.0; 4];
        }

        // Optional provider tabs when multiple providers exist
        if show_provider_tabs {
            let gap = 6.0 * s;
            let th = 28.0 * s;
            let row_stride = 34.0 * s;
            let active_idx = self.selected_provider.min(n_tabs - 1);
            let active_backend_idx = if self.status.authenticated {
                self.active_provider_id
                    .as_deref()
                    .or(self.status.provider.as_deref())
                    .and_then(|id| self.find_provider_index(id))
            } else {
                None
            };
            let provs = self.providers.clone();
            for row in 0..n_tab_rows {
                let start = row * cols_per_row;
                let end = (start + cols_per_row).min(n_tabs);
                let row_count = end - start;
                let tab_w = ((fw - gap * (row_count.saturating_sub(1)) as f32) / row_count as f32)
                    .max(40.0 * s);
                let ty = section_top + 10.0 * s + row as f32 * row_stride;
                for (col, (idx, prov)) in provs[start..end]
                    .iter()
                    .enumerate()
                    .map(|(c, p)| (c, (start + c, p)))
                {
                    let tr = [fx + col as f32 * (tab_w + gap), ty, tab_w, th];
                    let selected = idx == active_idx;
                    let is_active_backend = active_backend_idx == Some(idx);
                    let hovered = self.is_hovered(tr);
                    dl.rect_bordered(
                        tr[0],
                        tr[1],
                        tr[2],
                        tr[3],
                        7.0 * s,
                        if selected {
                            to_u32(with_alpha(pal.acc, 0.18))
                        } else if hovered {
                            hov
                        } else {
                            bg
                        },
                        1.0 * s,
                        if selected { acc } else { bdr },
                    );
                    let tab_lbl = Self::provider_tab_label(prov);
                    let font = if selected {
                        FontFace::UiSemiBold
                    } else {
                        FontFace::UiRegular
                    };
                    let lw = text.measure(font, 11.5 * s, tab_lbl);
                    let dot_w = if is_active_backend { 9.0 * s } else { 0.0 };
                    let start_x = tr[0] + ((tr[2] - (dot_w + lw)) * 0.5).max(6.0 * s);
                    if is_active_backend {
                        dl.rect(
                            start_x,
                            tr[1] + (tr[3] - 5.5 * s) * 0.5,
                            5.5 * s,
                            5.5 * s,
                            2.75 * s,
                            ok,
                        );
                    }
                    text.draw_line(
                        dl,
                        font,
                        11.5 * s,
                        start_x + dot_w,
                        tr[1] + 18.0 * s,
                        (tr[2] - dot_w - 10.0 * s).max(20.0 * s),
                        if selected { acc } else { mut_fg },
                        tab_lbl,
                    );
                    self.push_hit(tr, HitTarget::SelectProvider(idx));
                }
            }
        } else if show_legacy_hint {
            let hr = [fx, section_top + 10.0 * s, fw, 24.0 * s];
            dl.rect_bordered(hr[0], hr[1], hr[2], hr[3], 6.0 * s, bg, 1.0 * s, bdr);
            text.draw_line(
                dl,
                FontFace::UiRegular,
                11.0 * s,
                hr[0] + 10.0 * s,
                hr[1] + 15.5 * s,
                (hr[2] - 20.0 * s).max(40.0 * s),
                mut_fg,
                "Restart velplayd to enable multi-backend switching",
            );
        }

        let pass_masked = if self.login_show_pass {
            self.login_pass.clone()
        } else {
            "*".repeat(self.login_pass.chars().count())
        };

        let mut fy = section_top + 14.0 * s + tab_row_h + legacy_hint_h;
        if specs.is_empty() {
            let box_r = [fx, fy + 4.0 * s, fw, 74.0 * s];
            dl.rect_bordered(
                box_r[0],
                box_r[1],
                box_r[2],
                box_r[3],
                8.0 * s,
                bg,
                1.0 * s,
                bdr,
            );
            let (headline, note) = match auth {
                AuthKind::None => (
                    "Zero-auth live internet radio directory (40,000+ stations)",
                    "Press Enter or click Connect to tune in.",
                ),
                _ => (
                    "Configure this provider in config.toml",
                    "Add its [providers.<id>] section to ~/.config/velplay/config.toml.",
                ),
            };
            text.draw_line(
                dl,
                FontFace::UiSemiBold,
                12.0 * s,
                box_r[0] + 14.0 * s,
                box_r[1] + 30.0 * s,
                (box_r[2] - 28.0 * s).max(60.0 * s),
                fg,
                headline,
            );
            text.draw_line(
                dl,
                FontFace::UiRegular,
                11.5 * s,
                box_r[0] + 14.0 * s,
                box_r[1] + 52.0 * s,
                (box_r[2] - 28.0 * s).max(60.0 * s),
                mut_fg,
                note,
            );
            fy += fields_h;
        } else if auth == AuthKind::LocalPath {
            let spec = &specs[0];
            text.draw_line(
                dl,
                FontFace::UiSemiBold,
                11.5 * s,
                fx,
                fy + 11.0 * s,
                fw,
                mut_fg,
                spec.label,
            );
            let btn_gap = 6.0 * s;
            let add_w = 56.0 * s;
            let browse_w = 76.0 * s;
            let input_w = (fw - add_w - browse_w - btn_gap * 2.0).max(80.0 * s);
            let fr = [fx, fy + 18.0 * s, input_w, 36.0 * s];
            let focused = true;
            let field_hov = self.is_hovered(fr);
            dl.rect_bordered(
                fr[0],
                fr[1],
                fr[2],
                fr[3],
                8.0 * s,
                bg,
                1.0 * s,
                if focused {
                    acc
                } else if field_hov {
                    mut_fg
                } else {
                    bdr
                },
            );
            let text_max_w = (fr[2] - 24.0 * s).max(40.0 * s);
            let display_txt = if !self.login_url.is_empty() {
                let with_caret = format!("{}|", self.login_url);
                tail_fitting(text, FontFace::UiRegular, 13.0 * s, &with_caret, text_max_w)
            } else {
                spec.placeholder.to_owned()
            };
            let display_col = if !self.login_url.is_empty() { fg } else { ph };
            text.draw_line(
                dl,
                FontFace::UiRegular,
                13.0 * s,
                fr[0] + 12.0 * s,
                fr[1] + 22.5 * s,
                text_max_w,
                display_col,
                &display_txt,
            );
            self.push_hit(fr, HitTarget::LoginField(0));

            // `+ Add` compact button
            let add_r = [fr[0] + fr[2] + btn_gap, fr[1], add_w, fr[3]];
            let add_hov = self.is_hovered(add_r);
            dl.rect_bordered(
                add_r[0],
                add_r[1],
                add_r[2],
                add_r[3],
                8.0 * s,
                if add_hov { hov } else { sel },
                1.0 * s,
                if add_hov { acc } else { bdr },
            );
            let add_lbl = "+ Add";
            let add_lw = text.measure(FontFace::UiSemiBold, 12.0 * s, add_lbl);
            text.draw_line(
                dl,
                FontFace::UiSemiBold,
                12.0 * s,
                add_r[0] + ((add_r[2] - add_lw) * 0.5).max(4.0 * s),
                add_r[1] + 22.0 * s,
                (add_r[2] - 8.0 * s).max(20.0 * s),
                if add_hov { acc } else { fg },
                add_lbl,
            );
            self.push_hit(add_r, HitTarget::AddLocalPath);

            // `Browse…` compact button
            let browse_r = [add_r[0] + add_r[2] + btn_gap, fr[1], browse_w, fr[3]];
            let browse_hov = self.is_hovered(browse_r);
            dl.rect_bordered(
                browse_r[0],
                browse_r[1],
                browse_r[2],
                browse_r[3],
                8.0 * s,
                if browse_hov {
                    to_u32(with_alpha(pal.acc, 0.2))
                } else {
                    sel
                },
                1.0 * s,
                if browse_hov { acc } else { bdr },
            );
            let browse_lbl = "Browse...";
            let browse_lw = text.measure(FontFace::UiSemiBold, 12.0 * s, browse_lbl);
            text.draw_line(
                dl,
                FontFace::UiSemiBold,
                12.0 * s,
                browse_r[0] + ((browse_r[2] - browse_lw) * 0.5).max(4.0 * s),
                browse_r[1] + 22.0 * s,
                (browse_r[2] - 8.0 * s).max(20.0 * s),
                if browse_hov { acc } else { fg },
                browse_lbl,
            );
            self.push_hit(browse_r, HitTarget::OpenDirPicker);

            fy += 62.0 * s;

            // Selected Directories section
            if self.login_paths.is_empty() {
                self.login_paths_scroll = 0.0;
                self.login_paths_max_scroll = 0.0;
                let hint_r = [fx, fy + 2.0 * s, fw, 36.0 * s];
                dl.rect_bordered(
                    hint_r[0],
                    hint_r[1],
                    hint_r[2],
                    hint_r[3],
                    8.0 * s,
                    bg,
                    1.0 * s,
                    bdr,
                );
                text.draw_line(
                    dl,
                    FontFace::UiRegular,
                    11.5 * s,
                    hint_r[0] + 12.0 * s,
                    hint_r[1] + 22.0 * s,
                    (hint_r[2] - 24.0 * s).max(60.0 * s),
                    mut_fg,
                    "No folders added yet — type a path or click Browse...",
                );
                fy += 44.0 * s;
            } else {
                let count = self.login_paths.len();
                let header_lbl = format!("Selected Directories ({count})");
                text.draw_line(
                    dl,
                    FontFace::UiSemiBold,
                    11.0 * s,
                    fx,
                    fy + 11.0 * s,
                    fw,
                    mut_fg,
                    &header_lbl,
                );
                fy += 16.0 * s;

                let row_h = 28.0 * s;
                let vis_h = local_vis_rows as f32 * row_h;
                let list_h = vis_h + 4.0 * s;
                let list_r = [fx, fy, fw, list_h];
                let total_h = count as f32 * row_h;
                self.login_paths_max_scroll = (total_h - vis_h).max(0.0);
                self.login_paths_scroll =
                    self.login_paths_scroll.clamp(0.0, self.login_paths_max_scroll);

                dl.rect_bordered(
                    list_r[0],
                    list_r[1],
                    list_r[2],
                    list_r[3],
                    8.0 * s,
                    bg,
                    1.0 * s,
                    bdr,
                );

                dl.push_clip(list_r[0], list_r[1], list_r[2], list_r[3]);
                let paths = self.login_paths.clone();
                let scroll_bar_pad = if self.login_paths_max_scroll > 0.0 {
                    6.0 * s
                } else {
                    0.0
                };
                for (idx, raw_path) in paths.iter().enumerate() {
                    let ry = list_r[1] + 2.0 * s + idx as f32 * row_h - self.login_paths_scroll;
                    if ry + row_h < list_r[1] || ry > list_r[1] + list_r[3] {
                        continue;
                    }
                    let rr = [
                        list_r[0] + 2.0 * s,
                        ry,
                        list_r[2] - 4.0 * s - scroll_bar_pad,
                        row_h,
                    ];
                    if idx > 0 {
                        dl.rect(
                            rr[0] + 8.0 * s,
                            rr[1],
                            (rr[2] - 16.0 * s).max(10.0 * s),
                            1.0 * s,
                            0.0,
                            to_u32(with_alpha(pal.bdr, 0.55)),
                        );
                    }
                    let row_hov = self.is_hovered_clipped(rr, list_r);
                    if row_hov {
                        dl.rect(rr[0], rr[1] + 1.0 * s, rr[2], rr[3] - 2.0 * s, 5.0 * s, hov);
                    }
                    draw_icon_centered(
                        text,
                        dl,
                        Icon::Album,
                        rr[0] + 14.0 * s,
                        rr[1] + row_h * 0.5,
                        13.0,
                        s,
                        acc,
                    );
                    let rem_r = [
                        rr[0] + rr[2] - 24.0 * s,
                        rr[1] + 3.0 * s,
                        22.0 * s,
                        row_h - 6.0 * s,
                    ];
                    let rem_hov = self.is_hovered_clipped(rem_r, list_r);
                    let short = shorten_home_path(raw_path);
                    let path_max_w = (rem_r[0] - (rr[0] + 28.0 * s) - 6.0 * s).max(40.0 * s);
                    let fit = tail_fitting(text, FontFace::Mono, 11.5 * s, &short, path_max_w);
                    text.draw_line(
                        dl,
                        FontFace::Mono,
                        11.5 * s,
                        rr[0] + 28.0 * s,
                        rr[1] + 18.0 * s,
                        path_max_w,
                        fg,
                        &fit,
                    );
                    if rem_hov {
                        dl.rect(rem_r[0], rem_r[1], rem_r[2], rem_r[3], 5.0 * s, sel);
                    }
                    draw_icon_centered(
                        text,
                        dl,
                        Icon::Remove,
                        rem_r[0] + rem_r[2] * 0.5,
                        rem_r[1] + rem_r[3] * 0.5,
                        11.0,
                        s,
                        if rem_hov { err } else { mut_fg },
                    );
                    self.push_clipped_hit(rem_r, list_r, HitTarget::RemoveLocalPath(idx));
                }
                dl.pop_clip();

                if self.login_paths_max_scroll > 0.0 {
                    let track_x = list_r[0] + list_r[2] - 5.0 * s;
                    let track_y = list_r[1] + 4.0 * s;
                    let track_h = (list_r[3] - 8.0 * s).max(16.0 * s);
                    let thumb_h = (track_h * (vis_h / total_h.max(1.0))).max(18.0 * s);
                    let frac =
                        (self.login_paths_scroll / self.login_paths_max_scroll).clamp(0.0, 1.0);
                    let thumb_y = track_y + frac * (track_h - thumb_h).max(0.0);
                    dl.rect(track_x, thumb_y, 3.0 * s, thumb_h, 1.5 * s, mut_fg);
                }

                fy += list_h + 4.0 * s;
            }
        } else {
            if show_ytm_browsers {
                text.draw_line(
                    dl,
                    FontFace::Mono,
                    10.0 * s,
                    fx,
                    fy + 10.0 * s,
                    fw,
                    mut_fg,
                    "IMPORT FROM BROWSER (1-CLICK)",
                );
                fy += 16.0 * s;

                let browsers = self.detected_browsers.clone();
                let n_browsers = browsers.len();
                let gap = 6.0 * s;
                let pill_h = 28.0 * s;
                let row_stride = pill_h + gap;
                let cols = n_browsers.min(4);
                let pill_w =
                    ((fw - gap * (cols.saturating_sub(1)) as f32) / cols as f32).max(40.0 * s);
                let disabled = self.login_submitting;

                for row in 0..n_browser_rows {
                    let start = row * 4;
                    let end = (start + 4).min(n_browsers);
                    let py = fy + row as f32 * row_stride;
                    for (col, (idx, browser)) in browsers[start..end]
                        .iter()
                        .enumerate()
                        .map(|(c, b)| (c, (start + c, b)))
                    {
                        let pr = [fx + col as f32 * (pill_w + gap), py, pill_w, pill_h];
                        let is_importing_this = self.login_submitting
                            && self.login_importing_browser.as_deref()
                                == Some(browser.name.as_str());
                        let hovered = !disabled && self.is_hovered(pr);
                        let fill = if is_importing_this {
                            to_u32(with_alpha(pal.acc, 0.22))
                        } else if hovered {
                            hov
                        } else if disabled {
                            to_u32(with_alpha(pal.bg, 0.65))
                        } else {
                            bg
                        };
                        let border = if is_importing_this || hovered { acc } else { bdr };
                        let txt_col = if is_importing_this || hovered {
                            acc
                        } else if disabled {
                            mut_fg
                        } else {
                            fg
                        };
                        let font = if is_importing_this || hovered {
                            FontFace::UiSemiBold
                        } else {
                            FontFace::UiRegular
                        };
                        dl.rect_bordered(
                            pr[0],
                            pr[1],
                            pr[2],
                            pr[3],
                            7.0 * s,
                            fill,
                            1.0 * s,
                            border,
                        );
                        let lw = text.measure(font, 11.5 * s, &browser.name);
                        let tx = pr[0] + ((pr[2] - lw) * 0.5).max(6.0 * s);
                        text.draw_line(
                            dl,
                            font,
                            11.5 * s,
                            tx,
                            pr[1] + 18.0 * s,
                            (pr[2] - 12.0 * s).max(20.0 * s),
                            txt_col,
                            &browser.name,
                        );
                        self.push_hit(pr, HitTarget::ImportBrowserCookies(idx));
                    }
                }
                fy += n_browser_rows as f32 * row_stride + 4.0 * s;

                // Subtle "OR MANUAL / GUEST" micro-divider
                let div_lbl = "OR MANUAL / GUEST";
                let div_lw = text.measure(FontFace::Mono, 9.5 * s, div_lbl);
                let div_mid_y = fy + 9.0 * s;
                let div_lbl_x = fx + ((fw - div_lw) * 0.5).max(0.0);
                let line_gap = 8.0 * s;
                let left_line_w = (div_lbl_x - fx - line_gap).max(0.0);
                if left_line_w > 2.0 * s {
                    dl.rect(
                        fx,
                        div_mid_y,
                        left_line_w,
                        1.0 * s,
                        0.0,
                        to_u32(with_alpha(pal.bdr, 0.7)),
                    );
                    let right_x = div_lbl_x + div_lw + line_gap;
                    let right_line_w = (fx + fw - right_x).max(0.0);
                    if right_line_w > 2.0 * s {
                        dl.rect(
                            right_x,
                            div_mid_y,
                            right_line_w,
                            1.0 * s,
                            0.0,
                            to_u32(with_alpha(pal.bdr, 0.7)),
                        );
                    }
                }
                text.draw_line(
                    dl,
                    FontFace::Mono,
                    9.5 * s,
                    div_lbl_x,
                    fy + 12.5 * s,
                    fw,
                    mut_fg,
                    div_lbl,
                );
                fy += 24.0 * s;
            }
            let active_field = self.login_field.min((specs.len() - 1) as u8);
            for (i, spec) in specs.iter().enumerate() {
                let idx = i as u8;
                let value: &str = match spec.slot {
                    LoginFieldSlot::Url => &self.login_url,
                    LoginFieldSlot::User => &self.login_user,
                    LoginFieldSlot::Pass => &pass_masked,
                };
                text.draw_line(
                    dl,
                    FontFace::UiSemiBold,
                    11.5 * s,
                    fx,
                    fy + 11.0 * s,
                    fw,
                    mut_fg,
                    spec.label,
                );
                let fr = [fx, fy + 18.0 * s, fw, 36.0 * s];
                let focused = active_field == idx;
                let field_hov = self.is_hovered(fr);
                dl.rect_bordered(
                    fr[0],
                    fr[1],
                    fr[2],
                    fr[3],
                    8.0 * s,
                    bg,
                    1.0 * s,
                    if focused {
                        acc
                    } else if field_hov {
                        mut_fg
                    } else {
                        bdr
                    },
                );

                let right_reserve = if spec.secret { 40.0 * s } else { 14.0 * s };
                let text_max_w = (fr[2] - 12.0 * s - right_reserve).max(40.0 * s);
                let display_txt = if focused {
                    let with_caret = format!("{value}|");
                    tail_fitting(text, FontFace::UiRegular, 13.0 * s, &with_caret, text_max_w)
                } else if !value.is_empty() {
                    value.to_owned()
                } else {
                    spec.placeholder.to_owned()
                };
                let display_col = if focused || !value.is_empty() { fg } else { ph };
                text.draw_line(
                    dl,
                    FontFace::UiRegular,
                    13.0 * s,
                    fr[0] + 12.0 * s,
                    fr[1] + 22.5 * s,
                    text_max_w,
                    display_col,
                    &display_txt,
                );

                self.push_hit(fr, HitTarget::LoginField(idx));

                if spec.secret {
                    let eye_r =
                        [fr[0] + fr[2] - 32.0 * s, fr[1] + 4.0 * s, 28.0 * s, fr[3] - 8.0 * s];
                    let eye_hov = self.is_hovered(eye_r);
                    if eye_hov {
                        dl.rect(eye_r[0], eye_r[1], eye_r[2], eye_r[3], 6.0 * s, hov);
                    }
                    draw_icon_centered(
                        text,
                        dl,
                        if self.login_show_pass {
                            Icon::EyeOff
                        } else {
                            Icon::Eye
                        },
                        eye_r[0] + eye_r[2] * 0.5,
                        eye_r[1] + eye_r[3] * 0.5,
                        15.0,
                        s,
                        if eye_hov { fg } else { mut_fg },
                    );
                    self.push_hit(eye_r, HitTarget::ToggleLoginPass);
                }

                fy += 66.0 * s;
            }
        }

        // Inline error message (wrapped up to 3 lines)
        for (i, line) in err_lines.iter().enumerate() {
            text.draw_line(
                dl,
                FontFace::UiRegular,
                12.0 * s,
                fx,
                fy + 16.0 * s + i as f32 * 16.0 * s,
                fw,
                err,
                line,
            );
        }

        // Full-width accent submit button
        let (_, submitting_lbl) = Self::login_submit_labels(auth);
        let dynamic_submit_lbl = self.login_submit_button_label();
        let btn_r = [fx, cy + ch - pad - 40.0 * s, fw, 40.0 * s];
        let btn_hov = self.is_hovered(btn_r);
        let btn_col = if btn_hov && !self.login_submitting {
            to_u32(mix_rgba(pal.acc, [1.0, 1.0, 1.0, 1.0], 0.1))
        } else {
            acc
        };
        dl.rect(btn_r[0], btn_r[1], btn_r[2], btn_r[3], 8.0 * s, btn_col);
        if self.login_submitting {
            let importing_lbl;
            let lbl = if let Some(name) = self.login_importing_browser.as_deref() {
                importing_lbl = format!("Importing from {name}...");
                importing_lbl.as_str()
            } else {
                submitting_lbl
            };
            let throb_sz = 16.0 * s;
            let lw = text.measure(FontFace::UiSemiBold, 13.5 * s, lbl);
            let total_w = throb_sz + 8.0 * s + lw;
            let sx = btn_r[0] + ((btn_r[2] - total_w) * 0.5).max(12.0 * s);
            draw_throbber(
                dl,
                sx + throb_sz * 0.5,
                btn_r[1] + btn_r[3] * 0.5,
                throb_sz,
                self.anim_tick,
                acc_fg,
            );
            self.visible_throbbers += 1;
            text.draw_line(
                dl,
                FontFace::UiSemiBold,
                13.5 * s,
                sx + throb_sz + 8.0 * s,
                btn_r[1] + 24.5 * s,
                lw + 8.0 * s,
                acc_fg,
                lbl,
            );
        } else {
            let lbl = dynamic_submit_lbl.as_str();
            let lw = text.measure(FontFace::UiSemiBold, 13.5 * s, lbl);
            text.draw_line(
                dl,
                FontFace::UiSemiBold,
                13.5 * s,
                btn_r[0] + ((btn_r[2] - lw) * 0.5).max(12.0 * s),
                btn_r[1] + 24.5 * s,
                lw + 8.0 * s,
                acc_fg,
                lbl,
            );
        }
        self.push_hit(btn_r, HitTarget::SubmitLogin);
    }

    fn draw_dir_picker(
        &mut self,
        text: &mut TextEngine,
        dl: &mut DrawList,
        pal: &Palette,
        w: f32,
        h: f32,
        s: f32,
    ) {
        let overlays_a = self.opacity.effective(self.opacity.overlays, self.focused);
        let scrim_a = self.opacity.scrim.clamp(0.0, 1.0);
        let bg = to_u32(with_alpha(pal.bg, overlays_a));
        let sec = to_u32(with_alpha(pal.sec, overlays_a));
        let sel = to_u32(zone_tint(pal.sel, overlays_a));
        let hov = to_u32(zone_tint(pal.hov, overlays_a));
        let bdr = to_u32(pal.bdr);
        let fg = to_u32(pal.fg);
        let mut_fg = to_u32(pal.mut_fg);
        let acc = to_u32(pal.acc);
        let acc_fg = to_u32(pal.acc_fg);
        let ok = to_u32(pal.ok);
        let err = to_u32(pal.err);

        let scrim = modulate_alpha(if pal.light { 0x0000_0066 } else { 0x0000_00B4 }, scrim_a);
        dl.rect(0.0, 0.0, w, h, 0.0, scrim);
        self.push_hit([0.0, 0.0, w, h], HitTarget::DirPickerBackdrop);

        let cw = (540.0 * s).min((w - 32.0 * s).max(280.0 * s));
        let ch = (460.0 * s).min((h - 32.0 * s).max(260.0 * s));
        let cx = ((w - cw) * 0.5).max(16.0 * s);
        let cy = ((h - ch) * 0.5).max(16.0 * s);
        let pad = 20.0 * s;
        let inner_w = (cw - pad * 2.0).max(120.0 * s);

        dl.shadow(
            cx,
            cy,
            cw,
            ch,
            14.0 * s,
            28.0 * s,
            10.0 * s,
            rgba(0, 0, 0, if pal.light { 0x38 } else { 0x90 }),
        );
        dl.rect_bordered(cx, cy, cw, ch, 14.0 * s, sec, 1.0 * s, bdr);
        self.push_hit([cx, cy, cw, ch], HitTarget::DirPickerCard);

        // Header: icon + title + close button
        draw_icon_centered(
            text,
            dl,
            Icon::Album,
            cx + pad + 9.0 * s,
            cy + 27.0 * s,
            18.0,
            s,
            acc,
        );
        text.draw_line(
            dl,
            FontFace::UiSemiBold,
            16.0 * s,
            cx + pad + 26.0 * s,
            cy + 33.0 * s,
            (inner_w - 64.0 * s).max(80.0 * s),
            fg,
            "Select Music Directories",
        );
        let close_r = [cx + cw - pad - 28.0 * s, cy + 13.0 * s, 28.0 * s, 28.0 * s];
        let close_hov = self.is_hovered(close_r);
        dl.rect_bordered(
            close_r[0],
            close_r[1],
            close_r[2],
            close_r[3],
            6.0 * s,
            if close_hov { hov } else { sel },
            1.0 * s,
            bdr,
        );
        draw_icon_centered(
            text,
            dl,
            Icon::Remove,
            close_r[0] + close_r[2] * 0.5,
            close_r[1] + close_r[3] * 0.5,
            14.0,
            s,
            if close_hov { fg } else { mut_fg },
        );
        self.push_hit(close_r, HitTarget::CloseDirPicker);

        let hdr_bottom = cy + 52.0 * s;
        dl.rect(cx + pad, hdr_bottom, inner_w, 1.0 * s, 0.0, bdr);

        // Toolbar row: `.. Up`, `~ Home`, `/`, `Hidden` toggle + current path readout
        let tb_y = hdr_bottom + 10.0 * s;
        let tb_h = 28.0 * s;
        let gap = 6.0 * s;
        let mut tx = cx + pad;

        let can_up = self
            .dir_picker_cwd
            .parent()
            .is_some_and(|p| p != self.dir_picker_cwd);
        let up_r = [tx, tb_y, 50.0 * s, tb_h];
        let up_hov = can_up && self.is_hovered(up_r);
        dl.rect_bordered(
            up_r[0],
            up_r[1],
            up_r[2],
            up_r[3],
            6.0 * s,
            if up_hov { hov } else { bg },
            1.0 * s,
            if up_hov { acc } else { bdr },
        );
        let up_lbl = ".. Up";
        let up_lw = text.measure(FontFace::UiSemiBold, 11.5 * s, up_lbl);
        text.draw_line(
            dl,
            FontFace::UiSemiBold,
            11.5 * s,
            up_r[0] + ((up_r[2] - up_lw) * 0.5).max(4.0 * s),
            up_r[1] + 18.0 * s,
            up_r[2] - 6.0 * s,
            if !can_up {
                to_u32(with_alpha(pal.mut_fg, 0.45))
            } else if up_hov {
                acc
            } else {
                fg
            },
            up_lbl,
        );
        self.push_hit(up_r, HitTarget::DirPickerUp);
        tx += up_r[2] + gap;

        let home_r = [tx, tb_y, 60.0 * s, tb_h];
        let home_hov = self.is_hovered(home_r);
        dl.rect_bordered(
            home_r[0],
            home_r[1],
            home_r[2],
            home_r[3],
            6.0 * s,
            if home_hov { hov } else { bg },
            1.0 * s,
            if home_hov { acc } else { bdr },
        );
        let home_lbl = "~ Home";
        let home_lw = text.measure(FontFace::UiSemiBold, 11.5 * s, home_lbl);
        text.draw_line(
            dl,
            FontFace::UiSemiBold,
            11.5 * s,
            home_r[0] + ((home_r[2] - home_lw) * 0.5).max(4.0 * s),
            home_r[1] + 18.0 * s,
            home_r[2] - 6.0 * s,
            if home_hov { acc } else { fg },
            home_lbl,
        );
        self.push_hit(home_r, HitTarget::DirPickerHome);
        tx += home_r[2] + gap;

        let root_r = [tx, tb_y, 26.0 * s, tb_h];
        let root_hov = self.is_hovered(root_r);
        dl.rect_bordered(
            root_r[0],
            root_r[1],
            root_r[2],
            root_r[3],
            6.0 * s,
            if root_hov { hov } else { bg },
            1.0 * s,
            if root_hov { acc } else { bdr },
        );
        let root_lw = text.measure(FontFace::Mono, 12.0 * s, "/");
        text.draw_line(
            dl,
            FontFace::Mono,
            12.0 * s,
            root_r[0] + ((root_r[2] - root_lw) * 0.5).max(4.0 * s),
            root_r[1] + 18.5 * s,
            root_r[2] - 4.0 * s,
            if root_hov { acc } else { fg },
            "/",
        );
        self.push_hit(root_r, HitTarget::DirPickerRoot);
        tx += root_r[2] + gap;

        let hid_r = [tx, tb_y, 58.0 * s, tb_h];
        let hid_hov = self.is_hovered(hid_r);
        let hid_on = self.dir_picker_show_hidden;
        dl.rect_bordered(
            hid_r[0],
            hid_r[1],
            hid_r[2],
            hid_r[3],
            6.0 * s,
            if hid_on {
                to_u32(with_alpha(pal.acc, 0.18))
            } else if hid_hov {
                hov
            } else {
                bg
            },
            1.0 * s,
            if hid_on || hid_hov { acc } else { bdr },
        );
        let hid_lbl = "Hidden";
        let hid_lw = text.measure(FontFace::UiSemiBold, 11.5 * s, hid_lbl);
        text.draw_line(
            dl,
            FontFace::UiSemiBold,
            11.5 * s,
            hid_r[0] + ((hid_r[2] - hid_lw) * 0.5).max(4.0 * s),
            hid_r[1] + 18.0 * s,
            hid_r[2] - 6.0 * s,
            if hid_on || hid_hov { acc } else { mut_fg },
            hid_lbl,
        );
        self.push_hit(hid_r, HitTarget::DirPickerToggleHidden);
        tx += hid_r[2] + gap;

        // Current directory readout (remaining toolbar width)
        let path_w = (cx + cw - pad - tx).max(48.0 * s);
        let path_r = [tx, tb_y, path_w, tb_h];
        dl.rect_bordered(
            path_r[0],
            path_r[1],
            path_r[2],
            path_r[3],
            6.0 * s,
            bg,
            1.0 * s,
            bdr,
        );
        let cwd_short = shorten_home_path(&self.dir_picker_cwd.to_string_lossy());
        let cwd_max_w = (path_r[2] - 16.0 * s).max(24.0 * s);
        let cwd_fit = tail_fitting(text, FontFace::Mono, 11.5 * s, &cwd_short, cwd_max_w);
        text.draw_line(
            dl,
            FontFace::Mono,
            11.5 * s,
            path_r[0] + 8.0 * s,
            path_r[1] + 18.0 * s,
            cwd_max_w,
            mut_fg,
            &cwd_fit,
        );

        // Scrollable directory list viewport
        let footer_h = 54.0 * s;
        let footer_y = cy + ch - footer_h;
        let list_y = tb_y + tb_h + 10.0 * s;
        let list_h = (footer_y - list_y - 10.0 * s).max(80.0 * s);
        let list_r = [cx + pad, list_y, inner_w, list_h];
        self.dir_picker_list_h = list_h;

        let row_h = 32.0 * s;
        let total_h = self.dir_picker_entries.len() as f32 * row_h;
        self.dir_picker_max_scroll = (total_h - list_h).max(0.0);
        self.dir_picker_scroll = self.dir_picker_scroll.clamp(0.0, self.dir_picker_max_scroll);

        dl.rect_bordered(
            list_r[0],
            list_r[1],
            list_r[2],
            list_r[3],
            8.0 * s,
            bg,
            1.0 * s,
            bdr,
        );

        dl.push_clip(list_r[0], list_r[1], list_r[2], list_r[3]);
        if let Some(err_msg) = self.dir_picker_error.clone() {
            text.draw_line(
                dl,
                FontFace::UiRegular,
                12.0 * s,
                list_r[0] + 14.0 * s,
                list_r[1] + 28.0 * s,
                (list_r[2] - 28.0 * s).max(60.0 * s),
                err,
                &err_msg,
            );
        } else if self.dir_picker_entries.is_empty() {
            text.draw_line(
                dl,
                FontFace::UiRegular,
                12.0 * s,
                list_r[0] + 14.0 * s,
                list_r[1] + 28.0 * s,
                (list_r[2] - 28.0 * s).max(60.0 * s),
                mut_fg,
                "No subdirectories here — click '+ Add Current Folder' to add this directory.",
            );
        } else {
            let entries = self.dir_picker_entries.clone();
            let sb_pad = if self.dir_picker_max_scroll > 0.0 {
                7.0 * s
            } else {
                0.0
            };
            for (i, entry) in entries.iter().enumerate() {
                let ry = list_r[1] + i as f32 * row_h - self.dir_picker_scroll;
                if ry + row_h < list_r[1] || ry > list_r[1] + list_r[3] {
                    continue;
                }
                let rr = [list_r[0] + 2.0 * s, ry, list_r[2] - 4.0 * s - sb_pad, row_h];
                let is_added = self.is_local_path_selected(&entry.path);
                let pill_w = if is_added { 76.0 * s } else { 62.0 * s };
                let pill_h = 22.0 * s;
                let pill_r = [
                    rr[0] + rr[2] - pill_w - 6.0 * s,
                    rr[1] + (row_h - pill_h) * 0.5,
                    pill_w,
                    pill_h,
                ];
                let enter_r = [
                    rr[0],
                    rr[1],
                    (pill_r[0] - rr[0] - 6.0 * s).max(24.0 * s),
                    row_h,
                ];
                let is_sel = i == self.dir_picker_selected;
                let enter_hov = self.is_hovered_clipped(enter_r, list_r);
                let pill_hov = self.is_hovered_clipped(pill_r, list_r);

                if i > 0 {
                    dl.rect(
                        rr[0] + 8.0 * s,
                        rr[1],
                        (rr[2] - 16.0 * s).max(10.0 * s),
                        1.0 * s,
                        0.0,
                        to_u32(with_alpha(pal.bdr, 0.45)),
                    );
                }
                if is_sel {
                    dl.rect(rr[0], rr[1] + 1.0 * s, rr[2], rr[3] - 2.0 * s, 5.0 * s, sel);
                } else if enter_hov {
                    dl.rect(rr[0], rr[1] + 1.0 * s, rr[2], rr[3] - 2.0 * s, 5.0 * s, hov);
                }

                // Left clickable area: icon + `FolderName/`
                let icon_col = if is_added {
                    ok
                } else if entry.has_audio {
                    acc
                } else {
                    mut_fg
                };
                draw_icon_centered(
                    text,
                    dl,
                    Icon::Album,
                    enter_r[0] + 15.0 * s,
                    enter_r[1] + row_h * 0.5,
                    14.0,
                    s,
                    icon_col,
                );
                let folder_lbl = format!("{}/", entry.name);
                let name_font = if is_sel {
                    FontFace::UiSemiBold
                } else {
                    FontFace::UiRegular
                };
                text.draw_line(
                    dl,
                    name_font,
                    12.5 * s,
                    enter_r[0] + 30.0 * s,
                    enter_r[1] + 20.5 * s,
                    (enter_r[2] - 34.0 * s).max(30.0 * s),
                    fg,
                    &folder_lbl,
                );
                self.push_clipped_hit(enter_r, list_r, HitTarget::DirPickerEnter(i));

                // Right toggle pill: `+ Add` or `[Check] Added`
                if is_added {
                    dl.rect_bordered(
                        pill_r[0],
                        pill_r[1],
                        pill_r[2],
                        pill_r[3],
                        11.0 * s,
                        to_u32(with_alpha(pal.ok, if pill_hov { 0.24 } else { 0.14 })),
                        1.0 * s,
                        ok,
                    );
                    draw_icon_centered(
                        text,
                        dl,
                        Icon::Check,
                        pill_r[0] + 13.0 * s,
                        pill_r[1] + pill_r[3] * 0.5,
                        11.0,
                        s,
                        ok,
                    );
                    text.draw_line(
                        dl,
                        FontFace::UiSemiBold,
                        11.0 * s,
                        pill_r[0] + 22.0 * s,
                        pill_r[1] + 15.0 * s,
                        pill_r[2] - 26.0 * s,
                        ok,
                        "Added",
                    );
                } else {
                    dl.rect_bordered(
                        pill_r[0],
                        pill_r[1],
                        pill_r[2],
                        pill_r[3],
                        11.0 * s,
                        if pill_hov { hov } else { sec },
                        1.0 * s,
                        if pill_hov { acc } else { bdr },
                    );
                    let add_lbl = "+ Add";
                    let lw = text.measure(FontFace::UiSemiBold, 11.0 * s, add_lbl);
                    text.draw_line(
                        dl,
                        FontFace::UiSemiBold,
                        11.0 * s,
                        pill_r[0] + ((pill_r[2] - lw) * 0.5).max(6.0 * s),
                        pill_r[1] + 15.0 * s,
                        pill_r[2] - 8.0 * s,
                        if pill_hov { acc } else { fg },
                        add_lbl,
                    );
                }
                self.push_clipped_hit(pill_r, list_r, HitTarget::DirPickerTogglePath(i));
            }
        }
        dl.pop_clip();

        if self.dir_picker_max_scroll > 0.0 {
            let track_x = list_r[0] + list_r[2] - 5.5 * s;
            let track_y = list_r[1] + 4.0 * s;
            let track_h = (list_r[3] - 8.0 * s).max(20.0 * s);
            let thumb_h = (track_h * (list_h / total_h.max(1.0))).max(20.0 * s);
            let frac = (self.dir_picker_scroll / self.dir_picker_max_scroll).clamp(0.0, 1.0);
            let thumb_y = track_y + frac * (track_h - thumb_h).max(0.0);
            dl.rect(track_x, thumb_y, 3.0 * s, thumb_h, 1.5 * s, mut_fg);
        }

        // Footer bar: `+ Add Current Folder` on left; `<N> selected` + `Done` on right
        dl.rect(cx + pad, footer_y, inner_w, 1.0 * s, 0.0, bdr);
        let btn_y = footer_y + 11.0 * s;
        let btn_h = 32.0 * s;

        let cwd_added = self.is_local_path_selected(&self.dir_picker_cwd);
        let cur_lbl = if cwd_added {
            "Current Added"
        } else {
            "+ Add Current Folder"
        };
        let cur_lw = text.measure(FontFace::UiSemiBold, 12.0 * s, cur_lbl);
        let cur_icon_w = if cwd_added { 18.0 * s } else { 0.0 };
        let cur_w = (cur_lw + cur_icon_w + 22.0 * s).min(inner_w * 0.55);
        let cur_r = [cx + pad, btn_y, cur_w, btn_h];
        let cur_hov = self.is_hovered(cur_r);
        if cwd_added {
            dl.rect_bordered(
                cur_r[0],
                cur_r[1],
                cur_r[2],
                cur_r[3],
                7.0 * s,
                to_u32(with_alpha(pal.ok, if cur_hov { 0.24 } else { 0.14 })),
                1.0 * s,
                ok,
            );
            draw_icon_centered(
                text,
                dl,
                Icon::Check,
                cur_r[0] + 15.0 * s,
                cur_r[1] + cur_r[3] * 0.5,
                12.0,
                s,
                ok,
            );
            text.draw_line(
                dl,
                FontFace::UiSemiBold,
                12.0 * s,
                cur_r[0] + 25.0 * s,
                cur_r[1] + 20.5 * s,
                (cur_r[2] - 30.0 * s).max(40.0 * s),
                ok,
                cur_lbl,
            );
        } else {
            dl.rect_bordered(
                cur_r[0],
                cur_r[1],
                cur_r[2],
                cur_r[3],
                7.0 * s,
                if cur_hov { hov } else { bg },
                1.0 * s,
                if cur_hov { acc } else { bdr },
            );
            text.draw_line(
                dl,
                FontFace::UiSemiBold,
                12.0 * s,
                cur_r[0] + ((cur_r[2] - cur_lw) * 0.5).max(8.0 * s),
                cur_r[1] + 20.5 * s,
                (cur_r[2] - 12.0 * s).max(40.0 * s),
                if cur_hov { acc } else { fg },
                cur_lbl,
            );
        }
        self.push_hit(cur_r, HitTarget::DirPickerAddCurrent);

        let done_w = 76.0 * s;
        let done_r = [cx + cw - pad - done_w, btn_y, done_w, btn_h];
        let done_hov = self.is_hovered(done_r);
        let done_col = if done_hov {
            to_u32(mix_rgba(pal.acc, [1.0, 1.0, 1.0, 1.0], 0.1))
        } else {
            acc
        };
        dl.rect(done_r[0], done_r[1], done_r[2], done_r[3], 7.0 * s, done_col);
        let done_lw = text.measure(FontFace::UiSemiBold, 12.5 * s, "Done");
        text.draw_line(
            dl,
            FontFace::UiSemiBold,
            12.5 * s,
            done_r[0] + ((done_r[2] - done_lw) * 0.5).max(8.0 * s),
            done_r[1] + 20.5 * s,
            done_r[2] - 8.0 * s,
            acc_fg,
            "Done",
        );
        self.push_hit(done_r, HitTarget::CloseDirPicker);

        // Selected count badge to the left of `Done`
        let count_lbl = format!("{} selected", self.login_paths.len());
        let count_lw = text.measure(FontFace::Mono, 11.5 * s, &count_lbl);
        let badge_w = count_lw + 14.0 * s;
        let badge_x = done_r[0] - badge_w - 10.0 * s;
        if badge_x > cur_r[0] + cur_r[2] + 8.0 * s {
            let badge_r = [badge_x, btn_y + 4.0 * s, badge_w, 24.0 * s];
            let has_any = !self.login_paths.is_empty();
            dl.rect_bordered(
                badge_r[0],
                badge_r[1],
                badge_r[2],
                badge_r[3],
                12.0 * s,
                if has_any {
                    to_u32(with_alpha(pal.ok, 0.12))
                } else {
                    bg
                },
                1.0 * s,
                if has_any { ok } else { bdr },
            );
            text.draw_line(
                dl,
                FontFace::Mono,
                11.5 * s,
                badge_r[0] + 7.0 * s,
                badge_r[1] + 16.0 * s,
                count_lw + 4.0 * s,
                if has_any { ok } else { mut_fg },
                &count_lbl,
            );
        }
    }

    // ── Shared UI primitives & cover-art pipeline ────────────────────────

    #[allow(clippy::too_many_arguments)]
    fn draw_cover_tile(
        &mut self,
        text: &mut TextEngine,
        dl: &mut DrawList,
        covers: Option<&mut CoverAtlas>,
        pal: &Palette,
        cover_id: Option<&str>,
        label: &str,
        fallback_icon: Icon,
        x: f32,
        y: f32,
        size: f32,
        radius: f32,
        s: f32,
        cover_reqs: &mut usize,
    ) {
        let bdr = to_u32(with_alpha(pal.bdr, 0.85));
        if let (Some(cid), Some(atlas)) = (cover_id, covers) {
            if let Some(uv) = atlas.get_uv(cid, self.frame) {
                if self.bench_mode {
                    dl.image(x, y, size, size, radius, uv, 0xFFFF_FFFF, 1.0 * s, bdr);
                    return;
                }
                let was_loading = self.cover_was_loading.remove(cid);
                let revealed_at = if was_loading || !self.cover_revealed_at.contains_key(cid) {
                    if self.cover_revealed_at.len() >= MAX_COVER_REVEAL_CACHE {
                        let now = self.now;
                        self.cover_revealed_at.retain(|_, ts| {
                            now.saturating_duration_since(*ts) < Duration::from_secs(2)
                        });
                        if self.cover_revealed_at.len() >= MAX_COVER_REVEAL_CACHE {
                            self.cover_revealed_at.clear();
                        }
                    }
                    self.cover_revealed_at.insert(cid.to_owned(), self.now);
                    self.now
                } else {
                    self.cover_revealed_at[cid]
                };
                let elapsed = self.now.saturating_duration_since(revealed_at).as_secs_f32();
                let t = (elapsed / COVER_DISSOLVE_SECS).clamp(0.0, 1.0);
                let alpha_u8 = (smoothstep(0.0, 0.85, t) * 255.0).round().clamp(0.0, 255.0) as u8;
                if alpha_u8 < 255 {
                    dl.rect(x, y, size, size, radius, to_u32(pal.sec));
                }
                dl.image(
                    x,
                    y,
                    size,
                    size,
                    radius,
                    uv,
                    rgba(0xFF, 0xFF, 0xFF, alpha_u8),
                    1.0 * s,
                    bdr,
                );
                if t < 1.0 {
                    let seed = hash_str(cid);
                    self.draw_cover_dissolve_overlay(
                        text, dl, pal, x, y, size, size, seed, t, s,
                    );
                }
                return;
            }
            if !self.bench_mode && self.connected && !atlas.is_failed(cid) {
                if *cover_reqs < MAX_COVER_REQS_PER_FRAME && atlas.needs_path(cid) {
                    atlas.mark_path_requested(cid);
                    self.pending_actions
                        .push(UiAction::FetchCover(cid.to_owned()));
                    *cover_reqs += 1;
                }
                self.cover_was_loading.insert(cid.to_owned());
                let seed = hash_str(cid);
                self.draw_ascii_matrix_shimmer(text, dl, pal, x, y, size, size, radius, seed, s);
                let throb_sz = (size * 0.28).clamp(14.0 * s, 26.0 * s);
                if size >= 72.0 * s {
                    let halo_sz = throb_sz + 14.0 * s;
                    dl.rect(
                        x + (size - halo_sz) * 0.5,
                        y + (size - halo_sz) * 0.5,
                        halo_sz,
                        halo_sz,
                        halo_sz * 0.5,
                        to_u32(with_alpha(pal.bg, 0.78)),
                    );
                }
                draw_throbber(
                    dl,
                    x + size * 0.5,
                    y + size * 0.5,
                    throb_sz,
                    self.anim_tick,
                    to_u32(pal.acc),
                );
                self.visible_throbbers += 1;
                return;
            }
        }

        // Deterministic tinted placeholder + centered vector icon when cover is missing,
        // failed, disconnected, or in offline --bench mode.
        let h = hash_str(cover_id.unwrap_or(label));
        let top = fallback_tint(h, pal);
        let bot = to_u32(pal.sel);
        dl.gradient(x, y, size, size, radius, top, bot);
        dl.rect_bordered(x, y, size, size, radius, 0, 1.0 * s, bdr);

        let icon_logical = (size / s * 0.34).clamp(16.0, 32.0);
        draw_icon_centered(
            text,
            dl,
            fallback_icon,
            x + size * 0.5,
            y + size * 0.5,
            icon_logical,
            s,
            to_u32(with_alpha(pal.fg, 0.65)),
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_pill_button(
        &self,
        text: &mut TextEngine,
        dl: &mut DrawList,
        pal: &Palette,
        x: f32,
        y: f32,
        icon: Option<Icon>,
        label: &str,
        primary: bool,
        s: f32,
    ) -> [f32; 4] {
        let tw = text.measure(FontFace::UiSemiBold, 12.5 * s, label);
        let icon_pad = if icon.is_some() { 18.0 * s } else { 0.0 };
        let r = [x, y, tw + 28.0 * s + icon_pad, 32.0 * s];
        let hovered = self.is_hovered(r);
        if primary {
            dl.rect(r[0], r[1], r[2], r[3], 16.0 * s, to_u32(pal.acc));
        } else {
            dl.rect_bordered(
                r[0],
                r[1],
                r[2],
                r[3],
                16.0 * s,
                if hovered { to_u32(pal.hov) } else { to_u32(pal.sel) },
                1.0 * s,
                to_u32(pal.bdr),
            );
        }
        let fg_col = if primary {
            to_u32(pal.acc_fg)
        } else {
            to_u32(pal.fg)
        };
        if let Some(ic) = icon {
            draw_icon_centered(
                text,
                dl,
                ic,
                r[0] + 19.0 * s,
                r[1] + r[3] * 0.5,
                14.0,
                s,
                fg_col,
            );
        }
        text.draw_line(
            dl,
            FontFace::UiSemiBold,
            12.5 * s,
            r[0] + 14.0 * s + icon_pad,
            r[1] + 20.5 * s,
            tw + 4.0 * s,
            fg_col,
            label,
        );
        r
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_icon_btn(
        &self,
        text: &mut TextEngine,
        dl: &mut DrawList,
        pal: &Palette,
        r: [f32; 4],
        icon: Icon,
        size_logical: f32,
        active: bool,
        s: f32,
    ) {
        let hovered = self.is_hovered(r);
        if active {
            dl.rect_bordered(
                r[0],
                r[1],
                r[2],
                r[3],
                6.0 * s,
                to_u32(with_alpha(pal.acc, 0.18)),
                1.0 * s,
                to_u32(pal.acc),
            );
        } else if hovered {
            dl.rect(r[0], r[1], r[2], r[3], 6.0 * s, to_u32(pal.hov));
        }
        let col = if active {
            to_u32(pal.acc)
        } else if hovered {
            to_u32(pal.fg)
        } else {
            to_u32(pal.mut_fg)
        };
        draw_icon_centered(
            text,
            dl,
            icon,
            r[0] + r[2] * 0.5,
            r[1] + r[3] * 0.5,
            size_logical,
            s,
            col,
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_ascii_matrix_shimmer(
        &mut self,
        text: &mut TextEngine,
        dl: &mut DrawList,
        pal: &Palette,
        x: f32,
        y: f32,
        w: f32,
        h: f32,
        radius: f32,
        seed: u64,
        s: f32,
    ) {
        dl.rect_bordered(x, y, w, h, radius, to_u32(pal.sec), 1.0 * s, to_u32(pal.bdr));
        self.visible_shimmers += 1;

        if dl.prims.len() >= SHIMMER_PRIM_BUDGET || w < 30.0 * s || h < 24.0 * s {
            return;
        }

        let (cols, rows, font_px, pad) = if w >= 84.0 * s {
            let cols = ((w / (22.0 * s)).round() as usize).clamp(6, 8);
            let rows = ((h / (24.0 * s)).round() as usize).clamp(5, 7);
            let px = (w / 9.5).clamp(10.0 * s, 14.0 * s);
            (cols, rows, px, 6.0 * s)
        } else {
            let px = (w * 0.28).clamp(8.0 * s, 11.0 * s);
            (3usize, 2usize, px, 3.0 * s)
        };

        let inner_w = (w - pad * 2.0).max(1.0);
        let inner_h = (h - pad * 2.0).max(1.0);
        let cell_w = inner_w / cols as f32;
        let cell_h = inner_h / rows as f32;
        let glyph_w = font_px * 0.6;
        let phase = self.shimmer_phase;
        let phase_step = (phase * 14.0) as u64;

        let col_dim = to_u32(with_alpha(pal.ph, 0.32));
        let col_low = to_u32(with_alpha(pal.mut_fg, 0.42));
        let col_mid = to_u32(with_alpha(pal.mut_fg, 0.62));
        let col_hi = to_u32(with_alpha(pal.acc, 0.72));

        dl.push_clip(
            x + 2.0 * s,
            y + 2.0 * s,
            (w - 4.0 * s).max(1.0),
            (h - 4.0 * s).max(1.0),
        );
        for row in 0..rows {
            for col in 0..cols {
                if dl.prims.len() >= SHIMMER_PRIM_BUDGET {
                    break;
                }
                let jitter = (hash01(seed, col, row) - 0.5) * 0.22;
                let wave = (((col as f32 * 0.55 + row as f32 * 0.48) - phase * 4.2).sin() * 0.5
                    + 0.5
                    + jitter)
                    .clamp(0.0, 1.0);
                let sel_h = mix_u64(
                    seed ^ ((col as u64) << 16) ^ (row as u64) ^ (phase_step / 2),
                ) as usize;
                let (ch, color) = if wave < 0.30 {
                    (['·', ':'][sel_h % 2], col_dim)
                } else if wave < 0.62 {
                    (['░', '-', '+'][sel_h % 3], col_low)
                } else if wave < 0.84 {
                    (['▒', '=', '/'][sel_h % 3], col_mid)
                } else {
                    (['▓', '#'][sel_h % 2], col_hi)
                };
                let cell_x = x + pad + col as f32 * cell_w + (cell_w - glyph_w) * 0.5;
                let cell_y = y + pad + row as f32 * cell_h + (cell_h + font_px * 0.72) * 0.5;
                text.draw_char(dl, FontFace::Mono, font_px, cell_x, cell_y, color, ch);
            }
        }
        dl.pop_clip();
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_cover_dissolve_overlay(
        &mut self,
        text: &mut TextEngine,
        dl: &mut DrawList,
        pal: &Palette,
        x: f32,
        y: f32,
        w: f32,
        h: f32,
        seed: u64,
        t: f32,
        s: f32,
    ) {
        self.visible_shimmers += 1;
        if dl.prims.len() >= SHIMMER_PRIM_BUDGET || w < 24.0 * s || h < 24.0 * s {
            return;
        }

        let (cols, rows, font_px) = if w >= 72.0 * s {
            (6usize, 6usize, (w / 8.5).clamp(10.0 * s, 15.0 * s))
        } else {
            (3usize, 2usize, (w * 0.28).clamp(8.0 * s, 11.0 * s))
        };

        let cell_w = w / cols as f32;
        let cell_h = h / rows as f32;
        let glyph_w = font_px * 0.6;
        let phase_step = (self.shimmer_phase * 24.0) as u64;
        let backing_col = to_u32(with_alpha(pal.sec, (1.0 - t * 0.65).clamp(0.15, 0.85)));
        let muted_col = to_u32(with_alpha(pal.mut_fg, (0.68 * (1.0 - t * 0.45)).clamp(0.2, 0.7)));
        let muted_glyphs = ['░', '▒', ':', '+', '/'];
        let frontier_glyphs = ['▓', '#', '=', '+', '>'];

        dl.push_clip(
            x + 1.0 * s,
            y + 1.0 * s,
            (w - 2.0 * s).max(1.0),
            (h - 2.0 * s).max(1.0),
        );
        for row in 0..rows {
            for col in 0..cols {
                if dl.prims.len() >= SHIMMER_PRIM_BUDGET {
                    break;
                }
                let thresh = (row as f32 / rows as f32) * 0.52 + hash01(seed, col, row) * 0.32;
                let cx = x + col as f32 * cell_w;
                let cy = y + row as f32 * cell_h;
                let gx = cx + (cell_w - glyph_w) * 0.5;
                let gy = cy + (cell_h + font_px * 0.72) * 0.5;
                let hval = mix_u64(
                    seed ^ ((col as u64).wrapping_mul(0x9e37_79b9))
                        ^ ((row as u64).wrapping_mul(0x85eb_ca6b))
                        ^ phase_step,
                ) as usize;
                if t < thresh {
                    dl.rect(cx, cy, cell_w + 0.5, cell_h + 0.5, 0.0, backing_col);
                    let ch = muted_glyphs[hval % muted_glyphs.len()];
                    text.draw_char(dl, FontFace::Mono, font_px, gx, gy, muted_col, ch);
                } else if t < thresh + 0.16 {
                    let fade = (1.0 - (t - thresh) / 0.16).clamp(0.0, 1.0);
                    let fcol = to_u32(with_alpha(pal.acc, fade));
                    let ch = frontier_glyphs[hval % frontier_glyphs.len()];
                    text.draw_char(dl, FontFace::Mono, font_px, gx, gy, fcol, ch);
                }
            }
        }
        dl.pop_clip();
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_skeleton_header(
        &mut self,
        text: &mut TextEngine,
        dl: &mut DrawList,
        pal: &Palette,
        x: f32,
        y: f32,
        w: f32,
        s: f32,
        msg: &str,
    ) -> f32 {
        let throb_sz = 16.0 * s;
        draw_throbber(
            dl,
            x + throb_sz * 0.5,
            y + 12.0 * s,
            throb_sz,
            self.anim_tick,
            to_u32(pal.acc),
        );
        self.visible_throbbers += 1;
        self.visible_shimmers += 1;
        text.draw_line(
            dl,
            FontFace::Mono,
            12.0 * s,
            x + throb_sz + 10.0 * s,
            y + 16.5 * s,
            (w - throb_sz - 12.0 * s).max(40.0 * s),
            to_u32(pal.mut_fg),
            msg,
        );
        y + 34.0 * s
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_skeleton_album_grid(
        &mut self,
        text: &mut TextEngine,
        dl: &mut DrawList,
        pal: &Palette,
        x: f32,
        mut y: f32,
        w: f32,
        s: f32,
        msg: &str,
    ) -> f32 {
        y = self.draw_skeleton_header(text, dl, pal, x, y, w, s, msg);

        let gap = 16.0 * s;
        let min_card = 154.0 * s;
        let cols = (((w + gap) / (min_card + gap)).floor() as usize).max(2);
        let card_w = (w - gap * (cols as f32 - 1.0)) / cols as f32;
        let art_sz = card_w - 16.0 * s;
        let card_h = art_sz + 56.0 * s;
        let rows = 2usize;
        let phase = self.shimmer_phase;

        for row in 0..rows {
            for col in 0..cols {
                let cx = x + col as f32 * (card_w + gap);
                let cy = y + row as f32 * (card_h + gap);
                let seed = hash_str("skel-album") ^ ((row * 31 + col) as u64).wrapping_mul(0x9e37_79b9);
                let art_x = cx + 8.0 * s;
                let art_y = cy + 8.0 * s;
                self.draw_ascii_matrix_shimmer(
                    text,
                    dl,
                    pal,
                    art_x,
                    art_y,
                    art_sz,
                    art_sz,
                    8.0 * s,
                    seed,
                    s,
                );
                let title_len = 10 + ((seed as usize) % 6);
                let sub_len = 7 + (((seed >> 8) as usize) % 5);
                draw_skeleton_mono_bar(
                    text,
                    dl,
                    pal,
                    art_x,
                    cy + art_sz + 28.0 * s,
                    art_sz,
                    12.0 * s,
                    title_len,
                    seed ^ 0x1111,
                    phase,
                );
                draw_skeleton_mono_bar(
                    text,
                    dl,
                    pal,
                    art_x,
                    cy + art_sz + 45.0 * s,
                    art_sz * 0.78,
                    10.5 * s,
                    sub_len,
                    seed ^ 0x2222,
                    phase,
                );
            }
        }
        y + rows as f32 * (card_h + gap)
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_skeleton_list(
        &mut self,
        text: &mut TextEngine,
        dl: &mut DrawList,
        pal: &Palette,
        x: f32,
        mut y: f32,
        w: f32,
        s: f32,
        msg: &str,
        rows: usize,
    ) -> f32 {
        y = self.draw_skeleton_header(text, dl, pal, x, y, w, s, msg);

        let row_h = 50.0 * s;
        let phase = self.shimmer_phase;
        let div_col = to_u32(with_alpha(pal.bdr, 0.45));
        for i in 0..rows {
            let ry = y + i as f32 * row_h;
            let seed = hash_str("skel-row") ^ (i as u64).wrapping_mul(0xbf58_476d);
            let av_sz = 34.0 * s;
            self.draw_ascii_matrix_shimmer(
                text,
                dl,
                pal,
                x + 10.0 * s,
                ry + 8.0 * s,
                av_sz,
                av_sz,
                7.0 * s,
                seed,
                s,
            );
            let name_len = 14 + ((seed as usize) % 12);
            draw_skeleton_mono_bar(
                text,
                dl,
                pal,
                x + 56.0 * s,
                ry + 28.0 * s,
                (w - 190.0 * s).max(60.0 * s),
                12.5 * s,
                name_len,
                seed ^ 0x3333,
                phase,
            );
            draw_skeleton_mono_bar(
                text,
                dl,
                pal,
                x + w - 108.0 * s,
                ry + 28.0 * s,
                84.0 * s,
                11.0 * s,
                7,
                seed ^ 0x4444,
                phase,
            );
            dl.rect(
                x + 56.0 * s,
                ry + row_h - 1.0 * s,
                (w - 64.0 * s).max(0.0),
                1.0 * s,
                0.0,
                div_col,
            );
        }
        y + rows as f32 * row_h
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_skeleton_detail(
        &mut self,
        text: &mut TextEngine,
        dl: &mut DrawList,
        pal: &Palette,
        x: f32,
        mut y: f32,
        w: f32,
        s: f32,
        msg: &str,
        round_avatar: bool,
    ) -> f32 {
        let art_sz = if round_avatar { 112.0 * s } else { 156.0 * s };
        let radius = if round_avatar { art_sz * 0.5 } else { 10.0 * s };
        let phase = self.shimmer_phase;
        let hero_seed = hash_str(msg);

        self.draw_ascii_matrix_shimmer(
            text, dl, pal, x, y, art_sz, art_sz, radius, hero_seed, s,
        );

        let info_x = x + art_sz + 24.0 * s;
        let info_w = (w - art_sz - 24.0 * s).max(120.0 * s);
        let throb_sz = 14.0 * s;
        draw_throbber(
            dl,
            info_x + throb_sz * 0.5,
            y + 14.0 * s,
            throb_sz,
            self.anim_tick,
            to_u32(pal.acc),
        );
        self.visible_throbbers += 1;
        text.draw_line(
            dl,
            FontFace::Mono,
            11.0 * s,
            info_x + throb_sz + 8.0 * s,
            y + 18.0 * s,
            (info_w - throb_sz - 10.0 * s).max(40.0 * s),
            to_u32(pal.acc),
            msg,
        );
        draw_skeleton_mono_bar(
            text,
            dl,
            pal,
            info_x,
            y + 52.0 * s,
            info_w * 0.72,
            18.0 * s,
            16,
            hero_seed ^ 0x5555,
            phase,
        );
        draw_skeleton_mono_bar(
            text,
            dl,
            pal,
            info_x,
            y + 80.0 * s,
            info_w * 0.45,
            13.0 * s,
            12,
            hero_seed ^ 0x6666,
            phase,
        );
        draw_skeleton_mono_bar(
            text,
            dl,
            pal,
            info_x,
            y + 104.0 * s,
            info_w * 0.36,
            11.0 * s,
            14,
            hero_seed ^ 0x7777,
            phase,
        );

        y += art_sz + 24.0 * s;
        dl.rect(x, y, w, 1.0 * s, 0.0, to_u32(pal.bdr));
        y += 14.0 * s;

        let row_h = 46.0 * s;
        let div_col = to_u32(with_alpha(pal.bdr, 0.45));
        for i in 0..6usize {
            let ry = y + i as f32 * row_h;
            let seed = hero_seed ^ (i as u64).wrapping_mul(0x94d0_49bb);
            self.draw_ascii_matrix_shimmer(
                text,
                dl,
                pal,
                x + 42.0 * s,
                ry + 7.0 * s,
                32.0 * s,
                32.0 * s,
                5.0 * s,
                seed,
                s,
            );
            let title_len = 12 + ((seed as usize) % 10);
            draw_skeleton_mono_bar(
                text,
                dl,
                pal,
                x + 88.0 * s,
                ry + 26.0 * s,
                (w - 190.0 * s).max(60.0 * s),
                12.5 * s,
                title_len,
                seed ^ 0x8888,
                phase,
            );
            draw_skeleton_mono_bar(
                text,
                dl,
                pal,
                x + w - 58.0 * s,
                ry + 26.0 * s,
                48.0 * s,
                11.0 * s,
                4,
                seed ^ 0x9999,
                phase,
            );
            dl.rect(
                x + 88.0 * s,
                ry + row_h - 1.0 * s,
                (w - 96.0 * s).max(0.0),
                1.0 * s,
                0.0,
                div_col,
            );
        }
        y + 6.0 * row_h
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_loading_footer(
        &mut self,
        text: &mut TextEngine,
        dl: &mut DrawList,
        pal: &Palette,
        x: f32,
        y: f32,
        w: f32,
        s: f32,
        msg: &str,
    ) -> f32 {
        let h = 44.0 * s;
        let fy = y + 10.0 * s;
        let view_top = self.main_rect[1];
        let view_bot = view_top + self.main_rect[3];
        if fy + h >= view_top - 48.0 * s && fy <= view_bot + 48.0 * s {
            let throb_sz = 18.0 * s;
            let lw = text.measure(FontFace::UiRegular, 12.5 * s, msg);
            let total_w = throb_sz + 10.0 * s + lw;
            let sx = x + (w - total_w) * 0.5;
            draw_throbber(
                dl,
                sx + throb_sz * 0.5,
                fy + h * 0.5,
                throb_sz,
                self.anim_tick,
                to_u32(pal.acc),
            );
            self.visible_throbbers += 1;
            text.draw_line(
                dl,
                FontFace::UiRegular,
                12.5 * s,
                sx + throb_sz + 10.0 * s,
                fy + h * 0.5 + 4.5 * s,
                lw + 8.0 * s,
                to_u32(pal.mut_fg),
                msg,
            );
        }
        fy + h + 8.0 * s
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_empty_state(
        &self,
        text: &mut TextEngine,
        dl: &mut DrawList,
        pal: &Palette,
        x: f32,
        y: f32,
        w: f32,
        s: f32,
        msg: &str,
    ) {
        dl.rect_bordered(
            x,
            y,
            w,
            84.0 * s,
            10.0 * s,
            to_u32(pal.sec),
            1.0 * s,
            to_u32(pal.bdr),
        );
        text.draw_line(
            dl,
            FontFace::UiRegular,
            13.5 * s,
            x + 20.0 * s,
            y + 47.0 * s,
            w - 40.0 * s,
            to_u32(pal.mut_fg),
            msg,
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_source_filter_bar(
        &mut self,
        text: &mut TextEngine,
        dl: &mut DrawList,
        pal: &Palette,
        seam: SourceFilterSeam,
        current: Option<&str>,
        counts: Option<(usize, &HashMap<String, usize>)>,
        x: f32,
        y: f32,
        w: f32,
        s: f32,
    ) -> f32 {
        if !self.is_omni_active() {
            return y;
        }
        let eligible: Vec<OmniProfileInfo> = self
            .status
            .omni_profiles
            .iter()
            .filter(|p| match seam {
                SourceFilterSeam::Home => p.capabilities.browse_home,
                SourceFilterSeam::Albums => p.capabilities.browse_albums,
                SourceFilterSeam::Artists => p.capabilities.browse_artists,
                SourceFilterSeam::Starred => p.capabilities.starred,
                SourceFilterSeam::Playlists => p.capabilities.playlists,
                SourceFilterSeam::Radio => p.capabilities.radio,
                SourceFilterSeam::Search => p.capabilities.search,
            })
            .cloned()
            .collect();
        if eligible.len() < 2 {
            return y;
        }

        let pill_h = 24.0 * s;
        let row_stride = 30.0 * s;
        let gap = 7.0 * s;
        let font_px = 11.0 * s;
        let radius = 12.0 * s;
        let bg = to_u32(pal.bg);
        let hov = to_u32(pal.hov);
        let bdr = to_u32(pal.bdr);
        let mut_fg = to_u32(pal.mut_fg);
        let acc = to_u32(pal.acc);

        let mut px = x;
        let mut py = y;

        // "All" pill
        let all_lbl = match counts {
            Some((total, _)) => format!("All ({total})"),
            None => "All".to_owned(),
        };
        let all_active = current.is_none();
        let all_font = if all_active {
            FontFace::UiSemiBold
        } else {
            FontFace::UiRegular
        };
        let all_tw = text.measure(all_font, font_px, &all_lbl);
        let all_w = (all_tw + 20.0 * s).min(w);
        let all_r = [px, py, all_w, pill_h];
        let all_hov = self.is_hovered_clipped(all_r, self.main_rect);
        dl.rect_bordered(
            all_r[0],
            all_r[1],
            all_r[2],
            all_r[3],
            radius,
            if all_active {
                to_u32(with_alpha(pal.acc, if pal.light { 0.16 } else { 0.20 }))
            } else if all_hov {
                hov
            } else {
                bg
            },
            1.0 * s,
            if all_active { acc } else { bdr },
        );
        text.draw_line(
            dl,
            all_font,
            font_px,
            all_r[0] + 10.0 * s,
            all_r[1] + 16.0 * s,
            (all_r[2] - 16.0 * s).max(20.0 * s),
            if all_active { acc } else { mut_fg },
            &all_lbl,
        );
        self.push_clipped_hit(
            all_r,
            self.main_rect,
            HitTarget::SelectSourceFilter(seam, None),
        );
        px += all_w + gap;

        let all_profiles = self.status.omni_profiles.clone();
        for prof in &eligible {
            let same_provider_count = all_profiles
                .iter()
                .filter(|p| p.provider.eq_ignore_ascii_case(&prof.provider))
                .count();
            let base_name = if same_provider_count > 1 && !prof.label.trim().is_empty() {
                let trimmed = prof.label.trim();
                if trimmed.chars().count() > 18 {
                    let mut short: String = trimmed.chars().take(17).collect();
                    short.push('…');
                    short
                } else {
                    trimmed.to_owned()
                }
            } else {
                Self::provider_short_name(&prof.provider).to_owned()
            };
            let lbl = match counts {
                Some((_, map)) => {
                    let c = map.get(&prof.id).copied().unwrap_or(0);
                    format!("{base_name} ({c})")
                }
                None => base_name,
            };
            let active = current == Some(prof.id.as_str());
            let font = if active {
                FontFace::UiSemiBold
            } else {
                FontFace::UiRegular
            };
            let tw = text.measure(font, font_px, &lbl);
            let dot_space = 12.0 * s;
            let pill_w = (tw + 20.0 * s + dot_space).min(w);
            if px + pill_w > x + w && px > x {
                px = x;
                py += row_stride;
            }
            let pr = [px, py, pill_w, pill_h];
            let hovered = self.is_hovered_clipped(pr, self.main_rect);
            let tint_rgba = provider_tint(&prof.provider, pal.light, pal.acc);
            let tint = to_u32(tint_rgba);
            dl.rect_bordered(
                pr[0],
                pr[1],
                pr[2],
                pr[3],
                radius,
                if active {
                    to_u32(with_alpha(tint_rgba, if pal.light { 0.16 } else { 0.20 }))
                } else if hovered {
                    hov
                } else {
                    bg
                },
                1.0 * s,
                if active {
                    tint
                } else if hovered {
                    to_u32(with_alpha(tint_rgba, 0.55))
                } else {
                    bdr
                },
            );
            let dot_sz = 6.0 * s;
            dl.rect(
                pr[0] + 9.0 * s,
                pr[1] + (pill_h - dot_sz) * 0.5,
                dot_sz,
                dot_sz,
                dot_sz * 0.5,
                if active || hovered {
                    tint
                } else {
                    to_u32(with_alpha(tint_rgba, 0.85))
                },
            );
            text.draw_line(
                dl,
                font,
                font_px,
                pr[0] + 19.0 * s,
                pr[1] + 16.0 * s,
                (pr[2] - 26.0 * s).max(20.0 * s),
                if active { tint } else { mut_fg },
                &lbl,
            );
            self.push_clipped_hit(
                pr,
                self.main_rect,
                HitTarget::SelectSourceFilter(seam, Some(prof.id.clone())),
            );
            px += pill_w + gap;
        }

        py + pill_h + 14.0 * s
    }

    fn push_clipped_hit(&mut self, rect: [f32; 4], clip: [f32; 4], target: HitTarget) {
        let x0 = rect[0].max(clip[0]);
        let y0 = rect[1].max(clip[1]);
        let x1 = (rect[0] + rect[2]).min(clip[0] + clip[2]);
        let y1 = (rect[1] + rect[3]).min(clip[1] + clip[3]);
        if x1 > x0 && y1 > y0 {
            self.push_hit([x0, y0, x1 - x0, y1 - y0], target);
        }
    }
}

/// Palette-aware distinct accent color for a music provider.
fn provider_tint(provider: &str, light: bool, acc: [f32; 4]) -> [f32; 4] {
    match provider {
        "local" => {
            if light {
                [0.06, 0.55, 0.33, 1.0]
            } else {
                [0.24, 0.84, 0.56, 1.0]
            }
        }
        "ytmusic" => {
            if light {
                [0.78, 0.16, 0.24, 1.0]
            } else {
                [0.97, 0.40, 0.46, 1.0]
            }
        }
        "subsonic" => {
            if light {
                [0.06, 0.46, 0.72, 1.0]
            } else {
                [0.32, 0.78, 0.98, 1.0]
            }
        }
        "jellyfin" => {
            if light {
                [0.42, 0.24, 0.74, 1.0]
            } else {
                [0.68, 0.52, 0.98, 1.0]
            }
        }
        "plex" => {
            if light {
                [0.72, 0.46, 0.04, 1.0]
            } else {
                [0.96, 0.72, 0.24, 1.0]
            }
        }
        "radio" => {
            if light {
                [0.04, 0.52, 0.50, 1.0]
            } else {
                [0.22, 0.82, 0.78, 1.0]
            }
        }
        _ => acc,
    }
}

/// Formats the compact uppercase source badge tag (`LOCAL`, `YTM`, `SUB`, ...),
/// appending `·1` / `·2` when multiple active Omni profiles share the same provider.
fn source_badge_text(src: &ItemSource, omni_profiles: &[OmniProfileInfo]) -> String {
    let tag = UiState::provider_badge_label(&src.provider);
    let mut same_count = 0usize;
    let mut ordinal = None;
    for prof in omni_profiles {
        if prof.provider.eq_ignore_ascii_case(&src.provider) {
            same_count += 1;
            if prof.id == src.profile_id {
                ordinal = Some(same_count);
            }
        }
    }
    if same_count > 1
        && let Some(ord) = ordinal
    {
        return format!("{tag}·{ord}");
    }
    tag
}

/// Formats the rich detail-hero badge (`"{TAG} · {label}"`).
fn source_hero_badge_text(src: &ItemSource, omni_profiles: &[OmniProfileInfo]) -> String {
    let tag = source_badge_text(src, omni_profiles);
    let lbl = src.label.trim();
    if lbl.is_empty() {
        tag
    } else {
        format!("{tag} · {lbl}")
    }
}

#[inline]
fn source_badge_font_px(h: f32, s: f32) -> f32 {
    if h >= 16.5 * s {
        9.5 * s
    } else if h <= 14.5 * s {
        8.0 * s
    } else {
        8.5 * s
    }
}

fn measure_source_badge(text: &mut TextEngine, label: &str, h: f32, s: f32) -> f32 {
    let font_px = source_badge_font_px(h, s);
    let pad_x = (h * 0.30).clamp(4.0 * s, 6.0 * s);
    text.measure(FontFace::Mono, font_px, label) + pad_x * 2.0
}

#[allow(clippy::too_many_arguments)]
fn draw_source_badge(
    text: &mut TextEngine,
    dl: &mut DrawList,
    label: &str,
    x: f32,
    y: f32,
    h: f32,
    provider: &str,
    overlay_on_art: bool,
    pal: &Palette,
    s: f32,
) -> f32 {
    draw_source_badge_clamped(
        text,
        dl,
        label,
        x,
        y,
        h,
        f32::INFINITY,
        provider,
        overlay_on_art,
        pal,
        s,
    )
}

#[allow(clippy::too_many_arguments)]
fn draw_source_badge_clamped(
    text: &mut TextEngine,
    dl: &mut DrawList,
    label: &str,
    x: f32,
    y: f32,
    h: f32,
    max_w: f32,
    provider: &str,
    overlay_on_art: bool,
    pal: &Palette,
    s: f32,
) -> f32 {
    let font_px = source_badge_font_px(h, s);
    let pad_x = (h * 0.30).clamp(4.0 * s, 6.0 * s);
    let raw_tw = text.measure(FontFace::Mono, font_px, label);
    let bw = (raw_tw + pad_x * 2.0).min(max_w.max(pad_x * 2.0 + 10.0 * s));
    let radius = (h * 0.28).clamp(3.5 * s, 5.0 * s);
    let (fill, border, txt_col) = if overlay_on_art {
        // Dark translucent backdrop keeps art-corner badges legible on bright covers & light themes.
        let tint = provider_tint(provider, false, pal.acc);
        (
            to_u32([0.06, 0.06, 0.08, 0.82]),
            to_u32(with_alpha(tint, 0.55)),
            to_u32(tint),
        )
    } else {
        let tint = provider_tint(provider, pal.light, pal.acc);
        (
            to_u32(with_alpha(tint, if pal.light { 0.14 } else { 0.16 })),
            to_u32(with_alpha(tint, 0.48)),
            to_u32(tint),
        )
    };
    dl.rect_bordered(x, y, bw, h, radius, fill, 1.0 * s, border);
    let baseline = y + (h + font_px * 0.72) * 0.5;
    text.draw_line(
        dl,
        FontFace::Mono,
        font_px,
        x + pad_x,
        baseline,
        (bw - pad_x * 2.0 + 2.0 * s).max(8.0 * s),
        txt_col,
        label,
    );
    bw
}

#[allow(clippy::too_many_arguments)]
fn draw_icon_centered(
    text: &mut TextEngine,
    dl: &mut DrawList,
    icon: Icon,
    cx: f32,
    cy: f32,
    logical_size: f32,
    s: f32,
    color: u32,
) {
    crate::icons::draw_icon_centered(text, dl, icon, cx, cy, logical_size, s, color);
}

#[inline]
fn modulate_alpha(color: u32, factor: f32) -> u32 {
    let base_a = (color & 0xFF) as f32;
    let next_a = (base_a * factor).round().clamp(0.0, 255.0) as u32;
    (color & 0xFFFF_FF00) | next_a
}

/// Renders one frame of Velplay's 10-frame Braille dot-matrix throbber (`⠋..⠏`)
/// centered at `(cx, cy)` using `DrawList`'s active clip rect.
fn draw_throbber(dl: &mut DrawList, cx: f32, cy: f32, size: f32, tick: u64, color: u32) {
    let mask = THROBBER_FRAMES[(tick as usize) % THROBBER_FRAMES.len()];
    let scale = size / 24.0;
    let ox = cx - size * 0.5;
    let oy = cy - size * 0.5;
    for (dx, dy, bit) in THROBBER_DOTS {
        let active = ((mask >> bit) & 1) != 0;
        let r = if active { 1.9 * scale } else { 1.35 * scale };
        let col = if active {
            color
        } else {
            modulate_alpha(color, 0.16)
        };
        dl.rect(ox + dx * scale - r, oy + dy * scale - r, r * 2.0, r * 2.0, r, col);
    }
}

/// Renders one stereo ASCII VU meter row (`L [██████▓▒░·|·]` or `PureAscii` equivalent)
/// using 100% bundled `JetBrainsMono` glyphs via `TextEngine::draw_char`.
#[allow(clippy::too_many_arguments)]
fn draw_ascii_vu_row(
    text: &mut TextEngine,
    dl: &mut DrawList,
    pal: &Palette,
    mode: AsciiMeterMode,
    channel: char,
    level: f32,
    peak: f32,
    cells: usize,
    x: f32,
    baseline_y: f32,
    px: f32,
    show_db: bool,
    playing: bool,
) {
    let mut_fg = to_u32(pal.mut_fg);
    let ok = to_u32(pal.ok);
    let acc = to_u32(pal.acc);
    let err = to_u32(pal.err);
    let floor_col = to_u32(with_alpha(pal.ph, 0.55));
    let ph = to_u32(pal.ph);

    let (full_ch, edge_hi, edge_mid, edge_lo, floor_ch) = match mode {
        AsciiMeterMode::ShadeBlock => ('█', '▓', '▒', '░', '·'),
        AsciiMeterMode::PureAscii => ('#', '=', '+', '-', '.'),
    };

    let mut cx = x;
    cx += text.draw_char(dl, FontFace::Mono, px, cx, baseline_y, mut_fg, channel);
    cx += text.draw_char(dl, FontFace::Mono, px, cx, baseline_y, mut_fg, ' ');
    cx += text.draw_char(dl, FontFace::Mono, px, cx, baseline_y, mut_fg, '[');

    let eff_level = if playing { level.clamp(0.0, 1.0) } else { 0.0 };
    let eff_peak = if playing { peak.clamp(0.0, 1.0) } else { 0.0 };
    let fill = eff_level * cells as f32;
    let peak_idx = if eff_peak > 0.02 {
        Some(((eff_peak * cells as f32).floor() as usize).min(cells.saturating_sub(1)))
    } else {
        None
    };

    for i in 0..cells {
        let frac = (i as f32 + 0.5) / cells.max(1) as f32;
        let zone_col = if frac >= 0.85 {
            err
        } else if frac >= 0.65 {
            acc
        } else {
            ok
        };
        let (ch, col) = if peak_idx == Some(i) && (i as f32) >= fill {
            ('|', if frac >= 0.85 { err } else { acc })
        } else if (i + 1) as f32 <= fill {
            (full_ch, zone_col)
        } else if (i as f32) < fill {
            let rem = fill - i as f32;
            let ch = if rem >= 0.66 {
                edge_hi
            } else if rem >= 0.33 {
                edge_mid
            } else {
                edge_lo
            };
            (ch, zone_col)
        } else {
            (floor_ch, floor_col)
        };
        cx += text.draw_char(dl, FontFace::Mono, px, cx, baseline_y, col, ch);
    }
    cx += text.draw_char(dl, FontFace::Mono, px, cx, baseline_y, mut_fg, ']');

    if show_db {
        let (db_str, db_col) = if !playing || eff_level < 0.005 {
            (" ----".to_owned(), ph)
        } else {
            let db = (20.0 * eff_level.max(0.001).log10()).clamp(-48.0, 0.0).round() as i32;
            (format!(" -{:02}dB", (-db).clamp(0, 48)), mut_fg)
        };
        for ch in db_str.chars() {
            cx += text.draw_char(dl, FontFace::Mono, px, cx, baseline_y, db_col, ch);
        }
    }
}

/// Renders the 4-band audio-reactive inline ASCII track equalizer (`▁..█` or `.:-=+*#%`)
/// sampled from `meter.disp_bands` indices `[1, 3, 5, 7]`.
#[allow(clippy::too_many_arguments)]
fn draw_ascii_track_eq(
    text: &mut TextEngine,
    dl: &mut DrawList,
    pal: &Palette,
    meter: &AudioMeterState,
    x: f32,
    baseline_y: f32,
    px: f32,
    tick: u64,
    playing: bool,
) {
    let acc = to_u32(pal.acc);
    let paused_col = to_u32(with_alpha(pal.acc, 0.55));
    let glyphs = match meter.mode {
        AsciiMeterMode::ShadeBlock => BLOCK_EIGHTHS,
        AsciiMeterMode::PureAscii => ASCII_LEVELS,
    };
    let paused_ch = match meter.mode {
        AsciiMeterMode::ShadeBlock => '·',
        AsciiMeterMode::PureAscii => '.',
    };
    let sample_indices = [1usize, 3, 5, 7];
    let has_signal = sample_indices.iter().any(|&bi| meter.disp_bands[bi] > 0.02);

    let mut cx = x;
    for (slot, &bi) in sample_indices.iter().enumerate() {
        let (ch, col) = if !playing {
            (paused_ch, paused_col)
        } else {
            let level = if has_signal {
                meter.disp_bands[bi].clamp(0.0, 1.0)
            } else {
                // Subtle low idle pulse during silent passages while playing
                let phase = tick as f32 * 0.14 + slot as f32 * 1.4;
                0.08 + (phase.sin() * 0.5 + 0.5) * 0.18
            };
            let idx = ((level * 7.99).floor() as usize).min(7);
            (glyphs[idx], acc)
        };
        cx += text.draw_char(dl, FontFace::Mono, px, cx, baseline_y, col, ch);
    }
}

fn format_khz(sr_hz: u32) -> String {
    if sr_hz.is_multiple_of(1000) {
        format!("{}k", sr_hz / 1000)
    } else {
        let whole = sr_hz / 1000;
        let tenths = (sr_hz % 1000 + 50) / 100;
        if tenths == 0 {
            format!("{whole}k")
        } else if tenths >= 10 {
            format!("{}k", whole + 1)
        } else {
            format!("{whole}.{tenths}k")
        }
    }
}

pub fn format_song_codec_badge(song: &Song) -> Option<String> {
    let suffix = song
        .suffix
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_ascii_uppercase)?;
    let detail = match (song.bit_depth, song.sampling_rate) {
        (Some(bd), Some(sr)) if bd > 0 && sr > 0 => Some(format!("{bd}b/{}", format_khz(sr))),
        (_, Some(sr)) if sr > 0 => Some(format_khz(sr)),
        _ => song
            .bit_rate
            .filter(|&br| br > 0)
            .map(|br| format!("{br}k")),
    };
    Some(match detail {
        Some(d) => format!("[{suffix} · {d}]"),
        None => format!("[{suffix}]"),
    })
}

pub fn format_codec_badge(status: &Status) -> Option<String> {
    if status.radio.is_some() {
        return Some("[LIVE · FM]".to_owned());
    }
    status.song.as_ref().and_then(format_song_codec_badge)
}

fn tail_fitting(
    text: &mut TextEngine,
    face: FontFace,
    px: f32,
    s: &str,
    max_w: f32,
) -> String {
    if text.measure(face, px, s) <= max_w {
        return s.to_owned();
    }
    let chars: Vec<char> = s.chars().collect();
    let mut lo = 1usize;
    let mut hi = chars.len();
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        let candidate: String = chars[mid..].iter().collect();
        if text.measure(face, px, &candidate) <= max_w {
            hi = mid;
        } else {
            lo = mid + 1;
        }
    }
    if lo < chars.len() {
        chars[lo..].iter().collect()
    } else {
        chars.last().map(|c| c.to_string()).unwrap_or_default()
    }
}

fn elide_text_line(
    text: &mut TextEngine,
    face: FontFace,
    size: f32,
    max_w: f32,
    s: &str,
) -> String {
    let ellipsis = "...";
    if text.measure(face, size, ellipsis) > max_w {
        let mut out = String::new();
        for ch in s.chars() {
            out.push(ch);
            if text.measure(face, size, &out) > max_w {
                out.pop();
                break;
            }
        }
        return out;
    }
    let chars: Vec<char> = s.chars().collect();
    let mut lo = 0usize;
    let mut hi = chars.len();
    while lo < hi {
        let mid = lo + (hi - lo).div_ceil(2);
        let prefix: String = chars[..mid].iter().collect();
        let candidate = format!("{}{ellipsis}", prefix.trim_end());
        if text.measure(face, size, &candidate) <= max_w {
            lo = mid;
        } else {
            hi = mid - 1;
        }
    }
    let prefix: String = chars[..lo].iter().collect();
    format!("{}{ellipsis}", prefix.trim_end())
}

fn take_fitting_prefix<'a>(
    text: &mut TextEngine,
    face: FontFace,
    size: f32,
    max_w: f32,
    token: &'a str,
) -> (&'a str, &'a str) {
    let mut split_idx = 0usize;
    let mut acc_w = 0.0f32;
    for (idx, ch) in token.char_indices() {
        let mut buf = [0u8; 4];
        let cw = text.measure(face, size, ch.encode_utf8(&mut buf));
        if split_idx > 0 && acc_w + cw > max_w {
            break;
        }
        acc_w += cw;
        split_idx = idx + ch.len_utf8();
    }
    token.split_at(split_idx)
}

fn wrap_text_lines(
    text: &mut TextEngine,
    face: FontFace,
    size: f32,
    max_w: f32,
    s: &str,
    max_lines: usize,
) -> Vec<String> {
    if max_lines == 0 || max_w <= 0.0 {
        return Vec::new();
    }
    let words: Vec<&str> = s.split_whitespace().collect();
    if words.is_empty() {
        return Vec::new();
    }

    let mut lines: Vec<String> = Vec::new();
    let mut cur = String::new();

    for word in words {
        if !cur.is_empty() {
            let candidate = format!("{cur} {word}");
            if text.measure(face, size, &candidate) <= max_w {
                cur = candidate;
                continue;
            }
            if lines.len() + 1 == max_lines {
                lines.push(elide_text_line(text, face, size, max_w, &candidate));
                return lines;
            }
            lines.push(std::mem::take(&mut cur));
        }

        let mut rem = word;
        while !rem.is_empty() {
            if text.measure(face, size, rem) <= max_w {
                cur.push_str(rem);
                break;
            }
            if lines.len() + 1 == max_lines {
                lines.push(elide_text_line(text, face, size, max_w, rem));
                return lines;
            }
            let (head, tail) = take_fitting_prefix(text, face, size, max_w, rem);
            lines.push(head.to_owned());
            rem = tail;
        }
    }

    if !cur.is_empty() && lines.len() < max_lines {
        lines.push(cur);
    }
    lines
}

fn hit(rect: [f32; 4], x: f32, y: f32) -> bool {
    x >= rect[0] && x <= rect[0] + rect[2] && y >= rect[1] && y <= rect[1] + rect[3]
}

fn shorten_home_path(path: &str) -> String {
    if let Some(home) = dirs::home_dir() {
        let home_str = home.to_string_lossy();
        let home_trimmed = home_str.trim_end_matches('/');
        if !home_trimmed.is_empty() {
            if path == home_trimmed || path.trim_end_matches('/') == home_trimmed {
                return "~".to_owned();
            }
            if let Some(rest) = path.strip_prefix(home_trimmed)
                && rest.starts_with('/')
            {
                return format!("~{rest}");
            }
        }
    }
    path.to_owned()
}

fn expand_home_path(raw: &str) -> PathBuf {
    let trimmed = raw.trim();
    if let Some(home) = dirs::home_dir() {
        if trimmed == "~" {
            return home;
        }
        if let Some(rest) = trimmed.strip_prefix("~/") {
            return home.join(rest);
        }
    }
    PathBuf::from(trimmed)
}

fn normalize_local_path(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed == "/" {
        return Some("/".to_owned());
    }
    let stripped = trimmed.trim_end_matches('/');
    if stripped.is_empty() {
        Some("/".to_owned())
    } else {
        Some(stripped.to_owned())
    }
}

fn local_path_key(raw: &str) -> PathBuf {
    let expanded = expand_home_path(raw);
    let s = expanded.to_string_lossy();
    if s == "/" {
        return PathBuf::from("/");
    }
    let trimmed = s.trim_end_matches('/');
    if trimmed.is_empty() {
        PathBuf::from("/")
    } else {
        PathBuf::from(trimmed)
    }
}

fn dir_has_audio_hint(path: &Path) -> bool {
    let Ok(rd) = std::fs::read_dir(path) else {
        return false;
    };
    for entry in rd.take(24).flatten() {
        let p = entry.path();
        if let Some(ext) = p.extension().and_then(|e| e.to_str())
            && matches!(
                ext.to_ascii_lowercase().as_str(),
                "flac"
                    | "mp3"
                    | "m4a"
                    | "ogg"
                    | "opus"
                    | "wav"
                    | "aiff"
                    | "aif"
                    | "alac"
                    | "aac"
                    | "wma"
                    | "wv"
                    | "ape"
            )
        {
            return true;
        }
    }
    false
}

fn format_clock(secs: u64) -> String {
    match secs / 3600 {
        0 => format!("{}:{:02}", secs / 60, secs % 60),
        h => format!("{h}:{:02}:{:02}", (secs % 3600) / 60, secs % 60),
    }
}

fn format_clock_padded(secs: u64) -> String {
    match secs / 3600 {
        0 => format!("{:02}:{:02}", secs / 60, secs % 60),
        h => format!("{h}:{:02}:{:02}", (secs % 3600) / 60, secs % 60),
    }
}

fn hash_str(s: &str) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in s.as_bytes() {
        h ^= *b as u64;
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    h
}

fn hash_key(tag: &str, id: &str) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in tag.as_bytes() {
        h ^= *b as u64;
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    h ^= 0xFF;
    h = h.wrapping_mul(0x0100_0000_01b3);
    for b in id.as_bytes() {
        h ^= *b as u64;
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    h
}

#[inline]
fn mix_u64(mut x: u64) -> u64 {
    x ^= x >> 33;
    x = x.wrapping_mul(0xff51_afd7_ed55_8ccd);
    x ^= x >> 33;
    x = x.wrapping_mul(0xc4ce_b9fe_1a85_ec53);
    x ^= x >> 33;
    x
}

#[inline]
fn hash01(seed: u64, a: usize, b: usize) -> f32 {
    let h = mix_u64(
        seed ^ (a as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15)
            ^ (b as u64).wrapping_mul(0xbf58_476d_1ce4_e5b9),
    );
    ((h >> 40) as f32) / ((1u32 << 24) as f32)
}

#[inline]
fn smoothstep(edge0: f32, edge1: f32, x: f32) -> f32 {
    let t = ((x - edge0) / (edge1 - edge0)).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

#[allow(clippy::too_many_arguments)]
fn draw_shimmer_line(
    text: &mut TextEngine,
    dl: &mut DrawList,
    face: FontFace,
    px: f32,
    x: f32,
    baseline_y: f32,
    max_width: f32,
    color: u32,
    pal: &Palette,
    seed: u64,
    phase: f32,
    progress: f32,
    s: &str,
) -> f32 {
    if progress >= 1.0 || s.is_empty() || max_width <= 1.0 || dl.prims.len() >= SHIMMER_PRIM_BUDGET
    {
        return text.draw_line(dl, face, px, x, baseline_y, max_width, color, s);
    }

    let mut visible_chars = 0usize;
    let mut acc_w = 0.0f32;
    let mut utf8_buf = [0u8; 4];
    for ch in s.chars() {
        let cw = text.measure(face, px, ch.encode_utf8(&mut utf8_buf));
        if acc_w + cw > max_width {
            break;
        }
        acc_w += cw;
        visible_chars += 1;
    }
    if visible_chars == 0 {
        return 0.0;
    }

    let resolved = ((visible_chars as f32) * progress).floor() as usize;
    let frontier_end = (resolved + 2).min(visible_chars);
    let phase_step = (phase * 22.0) as u64;
    let acc_col = to_u32(pal.acc);
    let trail_col = to_u32(with_alpha(pal.ph, 0.45));
    let mono_px = (px * 0.92).max(8.0);
    let mono_adv_est = mono_px * 0.62;

    let mut cx = x;
    let limit = x + max_width;
    for (idx, ch) in s.chars().take(visible_chars).enumerate() {
        if ch.is_whitespace() {
            let adv = text.draw_char(dl, face, px, cx, baseline_y, color, ' ');
            cx += adv;
            if cx >= limit {
                break;
            }
            continue;
        }

        if idx < resolved {
            let adv = text.draw_char(dl, face, px, cx, baseline_y, color, ch);
            cx += adv;
        } else if idx < frontier_end {
            if cx + mono_adv_est > limit {
                break;
            }
            let h = mix_u64(
                seed ^ (idx as u64).wrapping_mul(0x9e37_79b9)
                    ^ phase_step.wrapping_mul(0x517c_c1b7),
            );
            let gch = FRONTIER_GLYPHS[(h as usize) % FRONTIER_GLYPHS.len()];
            let adv = text.draw_char(dl, FontFace::Mono, mono_px, cx, baseline_y, acc_col, gch);
            cx += adv;
        } else {
            if cx + mono_adv_est > limit {
                break;
            }
            let h = mix_u64(
                seed ^ (idx as u64).wrapping_mul(0x27d4_eb2d)
                    ^ (phase_step / 3).wrapping_mul(0x1656_67b1),
            );
            let gch = TRAIL_GLYPHS[(h as usize) % TRAIL_GLYPHS.len()];
            let adv = text.draw_char(dl, FontFace::Mono, mono_px, cx, baseline_y, trail_col, gch);
            cx += adv;
        }
        if cx >= limit {
            break;
        }
    }
    (cx - x).min(max_width)
}

#[allow(clippy::too_many_arguments)]
fn draw_skeleton_mono_bar(
    text: &mut TextEngine,
    dl: &mut DrawList,
    pal: &Palette,
    x: f32,
    baseline_y: f32,
    max_width: f32,
    px: f32,
    chars: usize,
    seed: u64,
    phase: f32,
) {
    if dl.prims.len() >= SHIMMER_PRIM_BUDGET || max_width <= 4.0 {
        return;
    }
    let mut cx = x;
    let limit = x + max_width;
    let est_adv = px * 0.62;
    for i in 0..chars {
        if cx + est_adv > limit || dl.prims.len() >= SHIMMER_PRIM_BUDGET {
            break;
        }
        let wave = ((i as f32 * 0.42) - phase * 4.8 + hash01(seed, i, 0) * 1.1).sin() * 0.5 + 0.5;
        let (ch, col) = if wave < 0.35 {
            ('·', to_u32(with_alpha(pal.ph, 0.38)))
        } else if wave < 0.72 {
            ('░', to_u32(with_alpha(pal.mut_fg, 0.42)))
        } else if wave < 0.90 {
            ('▒', to_u32(with_alpha(pal.mut_fg, 0.60)))
        } else {
            ('▓', to_u32(with_alpha(pal.acc, 0.65)))
        };
        let adv = text.draw_char(dl, FontFace::Mono, px, cx, baseline_y, col, ch);
        cx += adv;
    }
}

#[inline]
fn mix_rgba(a: [f32; 4], b: [f32; 4], t: f32) -> [f32; 4] {
    [
        a[0] + (b[0] - a[0]) * t,
        a[1] + (b[1] - a[1]) * t,
        a[2] + (b[2] - a[2]) * t,
        a[3] + (b[3] - a[3]) * t,
    ]
}

fn fallback_tint(hash: u64, pal: &Palette) -> u32 {
    let palettes_dark: [[u8; 3]; 6] = [
        [0x3b, 0x2a, 0x20],
        [0x22, 0x33, 0x3d],
        [0x2c, 0x25, 0x3b],
        [0x24, 0x38, 0x2d],
        [0x3d, 0x25, 0x2c],
        [0x34, 0x30, 0x22],
    ];
    let palettes_light: [[u8; 3]; 6] = [
        [0xdc, 0xc7, 0xb4],
        [0xbd, 0xd0, 0xd9],
        [0xcb, 0xc2, 0xdc],
        [0xbe, 0xd5, 0xc7],
        [0xdc, 0xc0, 0xc7],
        [0xd8, 0xd0, 0xb8],
    ];
    let idx = (hash as usize) % 6;
    let [r, g, b] = if pal.light {
        palettes_light[idx]
    } else {
        palettes_dark[idx]
    };
    rgba(r, g, b, 0xFF)
}

#[cfg(test)]
mod tests {
    use super::*;
    use vellum::wayland::Modifiers;

    #[test]
    fn bench_layout_builds_rich_draw_list_without_panics() {
        let mut ui = UiState::new(ThemeKind::Atelier, 1280, 800, 1.0);
        ui.populate_bench_data();
        let mut text = TextEngine::new();
        let mut dl = DrawList::new(8192);

        for &theme in ThemeKind::all() {
            ui.theme = theme;
            ui.build_draw_list(&mut text, &mut dl, None);
            assert!(
                dl.prims.len() > 100,
                "expected rich draw list for {:?}, got {}",
                theme,
                dl.prims.len()
            );
            assert!(!ui.hit_regions.is_empty());
        }
    }

    #[test]
    fn keyboard_shortcuts_theme_cycle_and_search_escape() {
        let mut ui = UiState::new(ThemeKind::Monolith, 1200, 760, 1.0);
        ui.connected = true;

        // 't' cycles through all 4 themes and wraps back.
        for expected in [
            ThemeKind::Atelier,
            ThemeKind::Espresso,
            ThemeKind::Paper,
            ThemeKind::Monolith,
        ] {
            ui.handle_event(WaylandEvent::Key {
                keycode: KEY_T,
                pressed: true,
                modifiers: Modifiers::default(),
                text: Some('t'),
            });
            assert_eq!(ui.theme, expected);
        }

        // '/' focuses search, typing appends text, Esc blurs search WITHOUT quitting.
        ui.handle_event(WaylandEvent::Key {
            keycode: KEY_SLASH,
            pressed: true,
            modifiers: Modifiers::default(),
            text: Some('/'),
        });
        assert!(ui.search_focused);
        ui.handle_event(WaylandEvent::Key {
            keycode: 30, // 'a'
            pressed: true,
            modifiers: Modifiers::default(),
            text: Some('a'),
        });
        ui.handle_event(WaylandEvent::Key {
            keycode: 23, // 'i'
            pressed: true,
            modifiers: Modifiers::default(),
            text: Some('i'),
        });
        assert_eq!(ui.search_query, "ai");

        ui.handle_event(WaylandEvent::Key {
            keycode: KEY_ESC,
            pressed: true,
            modifiers: Modifiers::default(),
            text: None,
        });
        assert!(!ui.search_focused);
        assert!(!ui.quit);

        // Esc outside search exits cleanly.
        ui.handle_event(WaylandEvent::Key {
            keycode: KEY_ESC,
            pressed: true,
            modifiers: Modifiers::default(),
            text: None,
        });
        assert!(ui.quit);
    }

    #[test]
    fn response_handling_and_hit_testing_emit_expected_actions() {
        let mut ui = UiState::new(ThemeKind::Monolith, 1200, 760, 1.0);
        ui.connected = true;
        let mut text = TextEngine::new();
        let mut dl = DrawList::new(8192);

        ui.handle_response(
            Response::UiHome(Home {
                recent: vec![Album {
                    id: "al-42".to_owned(),
                    name: "Moon Safari".to_owned(),
                    artist: "Air".to_owned(),
                    cover_art: Some("al-42".to_owned()),
                    ..Album::default()
                }],
                ..Home::default()
            }),
            None,
        );
        ui.build_draw_list(&mut text, &mut dl, None);

        // Find the OpenAlbum("al-42") hit region and click its center.
        let album_hit = ui
            .hit_regions
            .iter()
            .find(|r| matches!(&r.target, HitTarget::OpenAlbum(id) if id == "al-42"))
            .expect("album hit region")
            .rect;
        let cx = album_hit[0] + album_hit[2] * 0.5;
        let cy = album_hit[1] + album_hit[3] * 0.5;
        ui.handle_event(WaylandEvent::PointerButton {
            button: BTN_LEFT,
            pressed: true,
            x: cx,
            y: cy,
        });

        assert_eq!(ui.page, Page::AlbumDetail("al-42".to_owned()));
        let actions = ui.take_actions();
        assert!(actions.contains(&UiAction::FetchAlbum("al-42".to_owned())));

        // Backspace returns to Home.
        ui.handle_event(WaylandEvent::Key {
            keycode: KEY_BACKSPACE,
            pressed: true,
            modifiers: Modifiers::default(),
            text: None,
        });
        assert_eq!(ui.page, Page::Home);
    }

    #[test]
    fn cover_requests_are_throttled_per_frame_and_deduplicated() {
        let mut ui = UiState::new(ThemeKind::Espresso, 1400, 900, 1.0);
        ui.connected = true;
        ui.page = Page::Albums;
        ui.albums_loaded = true;
        ui.albums = (0..30)
            .map(|i| Album {
                id: format!("al-{i}"),
                name: format!("Album {i}"),
                artist: "Artist".to_owned(),
                cover_art: Some(format!("cov-{i}")),
                ..Album::default()
            })
            .collect();

        let mut atlas = CoverAtlas::new().expect("atlas");
        let mut text = TextEngine::new();
        let mut dl = DrawList::new(8192);

        ui.build_draw_list(&mut text, &mut dl, Some(&mut atlas));
        let first_reqs: Vec<_> = ui
            .take_actions()
            .into_iter()
            .filter(|a| matches!(a, UiAction::FetchCover(_)))
            .collect();
        assert_eq!(first_reqs.len(), MAX_COVER_REQS_PER_FRAME);

        // Second pass requests the next batch without duplicating already-requested IDs.
        ui.build_draw_list(&mut text, &mut dl, Some(&mut atlas));
        let second_reqs: Vec<_> = ui
            .take_actions()
            .into_iter()
            .filter(|a| matches!(a, UiAction::FetchCover(_)))
            .collect();
        assert!(!second_reqs.is_empty());
        for req in &second_reqs {
            assert!(!first_reqs.contains(req));
        }
    }

    #[test]
    fn scrub_volume_queue_and_offline_banner_work_cleanly() {
        let mut ui = UiState::new(ThemeKind::Paper, 1280, 760, 1.0);
        ui.connected = false;
        ui.error_banner = Some("authentication failed".to_owned());
        ui.status.duration = 200;
        ui.status.song = Some(Song {
            id: "s-1".to_owned(),
            title: "Test Track".to_owned(),
            artist: "Air".to_owned(),
            duration: 200,
            ..Song::default()
        });
        ui.queue_open = true;
        ui.queue_songs = vec![ui.status.song.clone().unwrap()];

        let mut text = TextEngine::new();
        let mut dl = DrawList::new(8192);
        ui.build_draw_list(&mut text, &mut dl, None);

        // Click midpoint of scrub bar -> Seek(~100s).
        let sx = ui.scrub_rect[0] + ui.scrub_rect[2] * 0.5;
        let sy = ui.scrub_rect[1] + ui.scrub_rect[3] * 0.5;
        ui.handle_event(WaylandEvent::PointerButton {
            button: BTN_LEFT,
            pressed: true,
            x: sx,
            y: sy,
        });
        ui.handle_event(WaylandEvent::PointerButton {
            button: BTN_LEFT,
            pressed: false,
            x: sx,
            y: sy,
        });
        let actions = ui.take_actions();
        assert!(actions
            .iter()
            .any(|a| matches!(a, UiAction::Seek(sec) if (*sec - 100.0).abs() < 2.0)));

        // Click 75% on volume bar -> Volume(~0.75).
        let vx = ui.volume_rect[0] + ui.volume_rect[2] * 0.75;
        let vy = ui.volume_rect[1] + ui.volume_rect[3] * 0.5;
        ui.handle_event(WaylandEvent::PointerButton {
            button: BTN_LEFT,
            pressed: true,
            x: vx,
            y: vy,
        });
        let actions = ui.take_actions();
        assert!(actions
            .iter()
            .any(|a| matches!(a, UiAction::Volume(v) if (*v - 0.75).abs() < 0.05)));
    }

    #[test]
    fn cursor_shape_maps_hover_and_drag_targets() {
        let mut ui = UiState::new(ThemeKind::Monolith, 1280, 800, 1.0);
        ui.populate_bench_data();
        let mut text = TextEngine::new();
        let mut dl = DrawList::new(8192);
        ui.build_draw_list(&mut text, &mut dl, None);

        // Outside window / empty area -> Default
        ui.mouse_x = -1.0;
        ui.mouse_y = -1.0;
        assert_eq!(ui.cursor_shape(), CursorShape::Default);

        // Search input -> Text
        let search_r = ui
            .hit_regions
            .iter()
            .find(|r| matches!(r.target, HitTarget::SearchInput))
            .expect("search hit region")
            .rect;
        ui.mouse_x = search_r[0] + search_r[2] * 0.5;
        ui.mouse_y = search_r[1] + search_r[3] * 0.5;
        assert_eq!(ui.cursor_shape(), CursorShape::Text);

        // Nav button -> Pointer
        let nav_r = ui
            .hit_regions
            .iter()
            .find(|r| matches!(r.target, HitTarget::Nav(0)))
            .expect("nav hit region")
            .rect;
        ui.mouse_x = nav_r[0] + nav_r[2] * 0.5;
        ui.mouse_y = nav_r[1] + nav_r[3] * 0.5;
        assert_eq!(ui.cursor_shape(), CursorShape::Pointer);

        // ScrubBar & VolumeBar -> EwResize
        ui.mouse_x = ui.scrub_rect[0] + ui.scrub_rect[2] * 0.5;
        ui.mouse_y = ui.scrub_rect[1] + ui.scrub_rect[3] * 0.5;
        assert_eq!(ui.cursor_shape(), CursorShape::EwResize);

        ui.mouse_x = ui.volume_rect[0] + ui.volume_rect[2] * 0.5;
        ui.mouse_y = ui.volume_rect[1] + ui.volume_rect[3] * 0.5;
        assert_eq!(ui.cursor_shape(), CursorShape::EwResize);

        // Dragging scrub or volume -> Grabbing
        ui.handle_event(WaylandEvent::PointerButton {
            button: BTN_LEFT,
            pressed: true,
            x: ui.scrub_rect[0] + ui.scrub_rect[2] * 0.5,
            y: ui.scrub_rect[1] + ui.scrub_rect[3] * 0.5,
        });
        assert_eq!(ui.cursor_shape(), CursorShape::Grabbing);
        ui.handle_event(WaylandEvent::PointerButton {
            button: BTN_LEFT,
            pressed: false,
            x: ui.scrub_rect[0] + ui.scrub_rect[2] * 0.5,
            y: ui.scrub_rect[1] + ui.scrub_rect[3] * 0.5,
        });
        assert_eq!(ui.cursor_shape(), CursorShape::EwResize);
    }

    #[test]
    fn draw_throbber_emits_eight_dots_for_every_frame() {
        let mut dl = DrawList::new(256);
        for tick in 0..THROBBER_FRAMES.len() as u64 {
            dl.begin(400.0, 400.0);
            draw_throbber(&mut dl, 100.0, 100.0, 24.0, tick, 0xE87A_35FF);
            assert_eq!(dl.prims.len(), 8, "expected 8 braille dots for tick {tick}");
            let active_count = dl
                .prims
                .iter()
                .filter(|p| (p.color0 & 0xFF) == 0xFF)
                .count();
            let dim_count = dl
                .prims
                .iter()
                .filter(|p| (p.color0 & 0xFF) < 0x80)
                .count();
            assert!(active_count > 0 && dim_count > 0);
            assert_eq!(active_count + dim_count, 8);
        }
    }

    #[test]
    fn infinite_scroll_auto_loads_albums_search_and_home_with_dedup() {
        let mut text = TextEngine::new();
        let mut dl = DrawList::new(8192);

        // 1. Albums infinite scroll + deduplication + sort generation discard
        let mut ui = UiState::new(ThemeKind::Atelier, 1280, 800, 1.0);
        ui.connected = true;
        ui.page = Page::Albums;
        ui.fetch_albums(false);
        let _ = ui.take_actions();
        let page1: Vec<Album> = (0..48)
            .map(|i| Album {
                id: format!("al-{i}"),
                name: format!("Album {i}"),
                artist: "Artist".to_owned(),
                ..Album::default()
            })
            .collect();
        ui.handle_response(
            Response::UiAlbums {
                albums: page1,
                more: true,
            },
            None,
        );
        ui.build_draw_list(&mut text, &mut dl, None);
        // Scroll near bottom -> maybe_load_more triggers page 2
        ui.scroll_y = (ui.max_scroll_y - 200.0).max(0.0);
        let actions = ui.maybe_load_more();
        assert_eq!(
            actions,
            vec![UiAction::FetchAlbums {
                list: "newest",
                offset: 48,
                count: ALBUMS_PAGE_SIZE,
                source: None,
            }]
        );
        // Deliver overlapping page 2 (contains duplicate al-47 + new al-48)
        ui.handle_response(
            Response::UiAlbums {
                albums: vec![
                    Album {
                        id: "al-47".to_owned(),
                        name: "Dup".to_owned(),
                        ..Album::default()
                    },
                    Album {
                        id: "al-48".to_owned(),
                        name: "Album 48".to_owned(),
                        ..Album::default()
                    },
                ],
                more: false,
            },
            None,
        );
        assert_eq!(ui.albums.len(), 49);
        assert!(!ui.albums_more);
        assert!(ui.maybe_load_more().is_empty());

        // 2. Search infinite scroll + per-category exhaustion + deduplication
        ui.submit_search("ambient".to_owned());
        let init_actions = ui.take_actions();
        assert!(matches!(
            init_actions.as_slice(),
            [UiAction::FetchSearchPage {
                artist_offset: 0,
                album_offset: 0,
                song_offset: 0,
                artist_count: SEARCH_ARTIST_PAGE,
                album_count: SEARCH_ALBUM_PAGE,
                song_count: SEARCH_SONG_PAGE,
                ..
            }]
        ));
        // Artists exhausted (< 30), albums & songs have more (>= 48 / 100)
        ui.handle_response(
            Response::UiFound(Found {
                artists: vec![Artist {
                    id: "ar-0".to_owned(),
                    name: "Brian Eno".to_owned(),
                    ..Artist::default()
                }],
                albums: (0..SEARCH_ALBUM_PAGE)
                    .map(|i| Album {
                        id: format!("sal-{i}"),
                        name: format!("Ambient {i}"),
                        ..Album::default()
                    })
                    .collect(),
                songs: (0..SEARCH_SONG_PAGE)
                    .map(|i| Song {
                        id: format!("ss-{i}"),
                        title: format!("Track {i}"),
                        ..Song::default()
                    })
                    .collect(),
            }),
            None,
        );
        ui.build_draw_list(&mut text, &mut dl, None);
        ui.scroll_y = (ui.max_scroll_y - 100.0).max(0.0);
        let more_search = ui.maybe_load_more();
        assert_eq!(
            more_search,
            vec![UiAction::FetchSearchPage {
                query: "ambient".to_owned(),
                artist_offset: 1,
                album_offset: SEARCH_ALBUM_PAGE,
                song_offset: SEARCH_SONG_PAGE,
                artist_count: 0,
                album_count: SEARCH_ALBUM_PAGE,
                song_count: SEARCH_SONG_PAGE,
                source: None,
            }]
        );
        // Append deduplicated page
        ui.handle_response(
            Response::UiFound(Found {
                artists: vec![],
                albums: vec![
                    Album {
                        id: "sal-0".to_owned(),
                        ..Album::default()
                    },
                    Album {
                        id: "sal-999".to_owned(),
                        ..Album::default()
                    },
                ],
                songs: vec![Song {
                    id: "ss-999".to_owned(),
                    ..Song::default()
                }],
            }),
            None,
        );
        assert_eq!(ui.search_results.albums.len(), SEARCH_ALBUM_PAGE + 1);
        assert_eq!(ui.search_results.songs.len(), SEARCH_SONG_PAGE + 1);
        assert!(ui.maybe_load_more().is_empty());

        // 3. Home Explore Library infinite scroll + deduplication
        let mut home_ui = UiState::new(ThemeKind::Espresso, 1280, 800, 1.0);
        home_ui.connected = true;
        home_ui.page = Page::Home;
        home_ui.handle_response(
            Response::UiHome(Home {
                recent: vec![Album {
                    id: "h-1".to_owned(),
                    name: "Recent".to_owned(),
                    ..Album::default()
                }],
                ..Home::default()
            }),
            None,
        );
        home_ui.build_draw_list(&mut text, &mut dl, None);
        home_ui.scroll_y = home_ui.max_scroll_y;
        let explore_actions = home_ui.maybe_load_more();
        assert_eq!(
            explore_actions,
            vec![UiAction::FetchAlbums {
                list: "newest",
                offset: 0,
                count: HOME_EXPLORE_PAGE_SIZE,
                source: None,
            }]
        );
        home_ui.handle_response(
            Response::UiAlbums {
                albums: vec![
                    Album {
                        id: "ex-1".to_owned(),
                        name: "Explore 1".to_owned(),
                        ..Album::default()
                    },
                    Album {
                        id: "ex-1".to_owned(),
                        name: "Explore 1 Dup".to_owned(),
                        ..Album::default()
                    },
                ],
                more: true,
            },
            None,
        );
        assert_eq!(home_ui.home_explore_albums.len(), 1);
        assert!(home_ui.home_explore_more);
    }

    #[test]
    fn loading_covers_and_active_eq_enable_animation_cadence() {
        let mut ui = UiState::new(ThemeKind::Monolith, 1280, 800, 1.0);
        ui.connected = true;
        ui.page = Page::Starred;
        ui.starred_loaded = true;
        let song = Song {
            id: "s-play".to_owned(),
            title: "Active Track".to_owned(),
            artist: "Air".to_owned(),
            duration: 210,
            cover_art: Some("cov-live".to_owned()),
            ..Song::default()
        };
        ui.starred = vec![song.clone()];
        ui.status.song = Some(song);
        ui.status.state = PlayState::Playing;

        let mut atlas = CoverAtlas::new().expect("atlas");
        let mut text = TextEngine::new();
        let mut dl = DrawList::new(8192);
        ui.build_draw_list(&mut text, &mut dl, Some(&mut atlas));
        assert!(ui.visible_throbbers > 0);
        assert!(ui.has_visible_eq);
        assert!(ui.has_active_animation());

        // Mark cover failed, pause playback, and advance past initial row materialize -> 0 Hz idle wakeup!
        atlas.mark_failed("cov-live");
        ui.status.state = PlayState::Paused;
        let settled = ui.now + Duration::from_millis(300);
        ui.build_draw_list_at(&mut text, &mut dl, Some(&mut atlas), settled);
        assert_eq!(ui.visible_throbbers, 0);
        assert_eq!(ui.visible_shimmers, 0);
        assert!(!ui.has_visible_eq);
        assert!(!ui.has_active_animation());
        assert_eq!(ui.desired_anim_ms(), 0);
    }

    #[test]
    fn list_pages_have_no_top_wash_and_detail_pages_scroll_hero_wash() {
        use vellum::prim::KIND_GRADIENT;

        let mut text = TextEngine::new();
        let mut dl = DrawList::new(8192);

        let full_width_washes = |dl: &DrawList, main_rect: [f32; 4]| {
            dl.prims
                .iter()
                .filter(|p| {
                    ((p.rbk >> 16) & 0xFF) == KIND_GRADIENT
                        && (p.rect[0] - main_rect[0]).abs() < 1.0
                        && (p.rect[2] - main_rect[2]).abs() < 1.0
                })
                .copied()
                .collect::<Vec<_>>()
        };

        let mut ui = UiState::new(ThemeKind::Atelier, 1280, 800, 1.0);
        ui.populate_bench_data();
        ui.connected = true;

        for page in [
            Page::Home,
            Page::Artists,
            Page::Albums,
            Page::Starred,
            Page::Radio,
            Page::Playlists,
            Page::Search,
        ] {
            ui.page = page.clone();
            ui.scroll_y = 0.0;
            ui.build_draw_list(&mut text, &mut dl, None);
            assert!(
                full_width_washes(&dl, ui.main_rect).is_empty(),
                "list page {page:?} should not emit a full-width top gradient wash"
            );
        }

        // Populate detail state for all three detail views (with enough tracks to scroll).
        let songs: Vec<Song> = (0..25)
            .map(|i| Song {
                id: format!("s-{i}"),
                title: format!("Track {i}"),
                artist: "Air".to_owned(),
                duration: 210,
                ..Song::default()
            })
            .collect();
        ui.album_detail = Some(AlbumDetailData {
            album: Album {
                id: "al-1".to_owned(),
                name: "Moon Safari".to_owned(),
                artist: "Air".to_owned(),
                ..Album::default()
            },
            songs: songs.clone(),
        });
        ui.artist_detail = Some(ArtistDetailData {
            artist: Artist {
                id: "ar-1".to_owned(),
                name: "Air".to_owned(),
                ..Artist::default()
            },
            albums: vec![],
            top_songs: songs.clone(),
            about: None,
        });
        ui.playlist_detail_id = Some("pl-1".to_owned());
        ui.playlist_detail_songs = songs;

        let pal = ui.theme.palette();
        let expected_top = to_u32(mix_rgba(pal.bg, pal.acc, 0.07));
        let expected_bot = to_u32(pal.bg);

        for page in [
            Page::AlbumDetail("al-1".to_owned()),
            Page::ArtistDetail("ar-1".to_owned()),
            Page::PlaylistDetail {
                id: "pl-1".to_owned(),
                name: "Late Night".to_owned(),
            },
        ] {
            ui.page = page.clone();
            ui.scroll_y = 0.0;
            ui.build_draw_list(&mut text, &mut dl, None);
            let w0 = full_width_washes(&dl, ui.main_rect);
            assert_eq!(w0.len(), 1, "detail page {page:?} should emit 1 hero wash");
            assert_eq!(w0[0].color0, expected_top);
            assert_eq!(w0[0].color1, expected_bot);
            assert_eq!(w0[0].color0 & 0xFF, 0xFF, "hero wash top must be opaque");
            assert_eq!(w0[0].color1 & 0xFF, 0xFF, "hero wash bottom must be opaque");

            ui.scroll_y = 60.0;
            ui.build_draw_list(&mut text, &mut dl, None);
            let w1 = full_width_washes(&dl, ui.main_rect);
            assert_eq!(w1.len(), 1);
            assert!(
                (w1[0].rect[1] - (w0[0].rect[1] - 60.0)).abs() < 0.5,
                "detail page {page:?} hero wash must scroll with content"
            );
        }
    }

    #[test]
    fn playbar_cover_title_and_artist_hit_regions_navigate() {
        let mut ui = UiState::new(ThemeKind::Atelier, 1280, 800, 1.0);
        ui.connected = true;
        ui.status.song = Some(Song {
            id: "s-1".to_owned(),
            title: "La Femme d'Argent".to_owned(),
            artist: "Air".to_owned(),
            album: "Moon Safari".to_owned(),
            album_id: Some("al-moon".to_owned()),
            artist_id: Some("ar-air".to_owned()),
            duration: 430,
            ..Song::default()
        });

        let mut text = TextEngine::new();
        let mut dl = DrawList::new(8192);
        ui.build_draw_list(&mut text, &mut dl, None);

        let album_hits: Vec<[f32; 4]> = ui
            .hit_regions
            .iter()
            .filter(|r| matches!(&r.target, HitTarget::OpenAlbum(id) if id == "al-moon"))
            .map(|r| r.rect)
            .collect();
        // Both cover tile and title push OpenAlbum("al-moon")
        assert_eq!(album_hits.len(), 2, "expected cover + title OpenAlbum hit regions");

        // Click title hit region -> opens album detail
        let title_r = album_hits[1];
        ui.handle_event(WaylandEvent::PointerButton {
            button: BTN_LEFT,
            pressed: true,
            x: title_r[0] + title_r[2] * 0.5,
            y: title_r[1] + title_r[3] * 0.5,
        });
        assert_eq!(ui.page, Page::AlbumDetail("al-moon".to_owned()));
        assert!(ui.take_actions().contains(&UiAction::FetchAlbum("al-moon".to_owned())));

        // Rebuild and click artist hit region -> opens artist detail
        ui.build_draw_list(&mut text, &mut dl, None);
        let artist_r = ui
            .hit_regions
            .iter()
            .find(|r| matches!(&r.target, HitTarget::OpenArtist(id) if id == "ar-air"))
            .expect("playbar OpenArtist hit region")
            .rect;
        ui.handle_event(WaylandEvent::PointerButton {
            button: BTN_LEFT,
            pressed: true,
            x: artist_r[0] + artist_r[2] * 0.5,
            y: artist_r[1] + artist_r[3] * 0.5,
        });
        assert_eq!(ui.page, Page::ArtistDetail("ar-air".to_owned()));
        assert!(ui.take_actions().contains(&UiAction::FetchArtist("ar-air".to_owned())));
    }

    #[test]
    fn album_card_hover_play_overlay_wins_over_open_album() {
        let mut ui = UiState::new(ThemeKind::Monolith, 1280, 800, 1.0);
        ui.connected = true;
        ui.page = Page::Albums;
        ui.albums_loaded = true;
        ui.albums = vec![Album {
            id: "al-hover".to_owned(),
            name: "In Rainbows".to_owned(),
            artist: "Radiohead".to_owned(),
            ..Album::default()
        }];

        let mut text = TextEngine::new();
        let mut dl = DrawList::new(8192);
        ui.build_draw_list(&mut text, &mut dl, None);

        // Before hover, no PlayAlbum hit target on the grid.
        assert!(!ui.hit_regions.iter().any(|r| matches!(r.target, HitTarget::PlayAlbum { .. })));

        // Move mouse onto the album card so hover overlay appears.
        let card_r = ui
            .hit_regions
            .iter()
            .find(|r| matches!(&r.target, HitTarget::OpenAlbum(id) if id == "al-hover"))
            .expect("album card hit region")
            .rect;
        ui.mouse_x = card_r[0] + card_r[2] * 0.5;
        ui.mouse_y = card_r[1] + card_r[3] * 0.5;
        ui.build_draw_list(&mut text, &mut dl, None);

        let play_r = ui
            .hit_regions
            .iter()
            .find(|r| matches!(&r.target, HitTarget::PlayAlbum { id, start: 0, shuffle: false } if id == "al-hover"))
            .expect("hover PlayAlbum overlay button")
            .rect;

        // Clicking the overlay button emits PlayAlbum and does NOT navigate to AlbumDetail.
        ui.handle_event(WaylandEvent::PointerButton {
            button: BTN_LEFT,
            pressed: true,
            x: play_r[0] + play_r[2] * 0.5,
            y: play_r[1] + play_r[3] * 0.5,
        });
        assert_eq!(ui.page, Page::Albums);
        assert_eq!(
            ui.take_actions(),
            vec![UiAction::PlayAlbum {
                id: "al-hover".to_owned(),
                start: 0,
                shuffle: false,
            }]
        );
    }

    #[test]
    fn song_row_hover_enqueue_and_queue_drawer_remove_and_mix() {
        let mut ui = UiState::new(ThemeKind::Espresso, 1280, 800, 1.0);
        ui.connected = true;
        ui.page = Page::Starred;
        ui.starred_loaded = true;
        let song0 = Song {
            id: "s-0".to_owned(),
            title: "First Track".to_owned(),
            artist: "Boards of Canada".to_owned(),
            duration: 210,
            ..Song::default()
        };
        let song1 = Song {
            id: "s-1".to_owned(),
            title: "Second Track".to_owned(),
            artist: "Boards of Canada".to_owned(),
            duration: 195,
            ..Song::default()
        };
        ui.starred = vec![song0.clone(), song1.clone()];
        ui.queue_open = true;
        ui.queue_songs = vec![song0.clone(), song1];
        ui.queue_index = Some(0);

        let mut text = TextEngine::new();
        let mut dl = DrawList::new(8192);
        ui.build_draw_list(&mut text, &mut dl, None);

        // Hover row 0 in starred table -> PlayNext and AddToQueue targets appear.
        // Use rev() since the header "Play All" pill also emits PlayStarred { start: 0, shuffle: false }.
        let row_r = ui
            .hit_regions
            .iter()
            .rev()
            .find(|r| matches!(r.target, HitTarget::PlayStarred { start: 0, shuffle: false }))
            .expect("starred song row")
            .rect;
        ui.mouse_x = row_r[0] + 100.0;
        ui.mouse_y = row_r[1] + row_r[3] * 0.5;
        ui.build_draw_list(&mut text, &mut dl, None);

        let next_r = ui
            .hit_regions
            .iter()
            .find(|r| matches!(&r.target, HitTarget::EnqueueSong { song, next: true } if song.id == "s-0"))
            .expect("PlayNext hover button")
            .rect;
        let add_r = ui
            .hit_regions
            .iter()
            .find(|r| matches!(&r.target, HitTarget::EnqueueSong { song, next: false } if song.id == "s-0"))
            .expect("AddToQueue hover button")
            .rect;

        ui.handle_event(WaylandEvent::PointerButton {
            button: BTN_LEFT,
            pressed: true,
            x: next_r[0] + next_r[2] * 0.5,
            y: next_r[1] + next_r[3] * 0.5,
        });
        ui.handle_event(WaylandEvent::PointerButton {
            button: BTN_LEFT,
            pressed: true,
            x: add_r[0] + add_r[2] * 0.5,
            y: add_r[1] + add_r[3] * 0.5,
        });
        let actions = ui.take_actions();
        assert_eq!(
            actions,
            vec![
                UiAction::EnqueueSongs {
                    songs: vec![song0],
                    next: true,
                },
                UiAction::EnqueueSongs {
                    songs: vec![ui.starred[0].clone()],
                    next: false,
                },
            ]
        );

        // Hover current queue row (index 0) -> no QueueRemove; hover row 1 -> QueueRemove(1) appears!
        let q0_r = ui
            .hit_regions
            .iter()
            .find(|r| matches!(r.target, HitTarget::QueueJump(0)))
            .expect("queue row 0")
            .rect;
        ui.mouse_x = q0_r[0] + 20.0;
        ui.mouse_y = q0_r[1] + q0_r[3] * 0.5;
        ui.build_draw_list(&mut text, &mut dl, None);
        assert!(!ui.hit_regions.iter().any(|r| matches!(r.target, HitTarget::QueueRemove(0))));

        let q1_r = ui
            .hit_regions
            .iter()
            .find(|r| matches!(r.target, HitTarget::QueueJump(1)))
            .expect("queue row 1")
            .rect;
        ui.mouse_x = q1_r[0] + 20.0;
        ui.mouse_y = q1_r[1] + q1_r[3] * 0.5;
        ui.build_draw_list(&mut text, &mut dl, None);
        let rem_r = ui
            .hit_regions
            .iter()
            .find(|r| matches!(r.target, HitTarget::QueueRemove(1)))
            .expect("queue row 1 remove button")
            .rect;
        ui.handle_event(WaylandEvent::PointerButton {
            button: BTN_LEFT,
            pressed: true,
            x: rem_r[0] + rem_r[2] * 0.5,
            y: rem_r[1] + rem_r[3] * 0.5,
        });
        assert_eq!(ui.take_actions(), vec![UiAction::QueueRemove(1)]);

        // Mix button emits ToggleMix and animates throbber while mix_loading is true.
        ui.status.mix_loading = true;
        ui.build_draw_list(&mut text, &mut dl, None);
        assert!(ui.visible_throbbers > 0);
        let mix_r = ui
            .hit_regions
            .iter()
            .find(|r| matches!(r.target, HitTarget::ToggleMix))
            .expect("mix toggle button")
            .rect;
        ui.handle_event(WaylandEvent::PointerButton {
            button: BTN_LEFT,
            pressed: true,
            x: mix_r[0] + mix_r[2] * 0.5,
            y: mix_r[1] + mix_r[3] * 0.5,
        });
        assert_eq!(ui.take_actions(), vec![UiAction::ToggleMix]);
    }

    #[test]
    fn draggable_main_and_queue_scrollbars_update_cursor_and_scroll() {
        let mut ui = UiState::new(ThemeKind::Monolith, 1280, 720, 1.0);
        ui.populate_bench_data();
        ui.queue_open = true;

        let mut text = TextEngine::new();
        let mut dl = DrawList::new(8192);
        ui.build_draw_list(&mut text, &mut dl, None);

        // Main scrollbar hover -> Grab, press + drag -> Grabbing & scroll_y increases.
        let main_sb = ui.main_scrollbar.expect("main scrollbar geometry");
        assert!(ui.max_scroll_y > 100.0);
        ui.mouse_x = main_sb.hit_rect[0] + main_sb.hit_rect[2] * 0.5;
        ui.mouse_y = main_sb.thumb_y + main_sb.thumb_h * 0.5;
        assert_eq!(ui.cursor_shape(), CursorShape::Grab);

        ui.handle_event(WaylandEvent::PointerButton {
            button: BTN_LEFT,
            pressed: true,
            x: ui.mouse_x,
            y: ui.mouse_y,
        });
        assert_eq!(ui.cursor_shape(), CursorShape::Grabbing);

        let target_y = main_sb.track_y + main_sb.track_h * 0.6;
        ui.handle_event(WaylandEvent::PointerMove {
            x: ui.mouse_x,
            y: target_y,
        });
        assert!(ui.scroll_y > 100.0, "expected main scroll_y to advance, got {}", ui.scroll_y);

        ui.handle_event(WaylandEvent::PointerButton {
            button: BTN_LEFT,
            pressed: false,
            x: ui.mouse_x,
            y: target_y,
        });
        assert_eq!(ui.cursor_shape(), CursorShape::Grab);

        // Queue scrollbar hover -> Grab, press + drag -> Grabbing & queue_scroll_y increases.
        let q_sb = ui.queue_scrollbar.expect("queue scrollbar geometry");
        assert!(ui.queue_max_scroll_y > 50.0);
        ui.mouse_x = q_sb.hit_rect[0] + q_sb.hit_rect[2] * 0.5;
        ui.mouse_y = q_sb.thumb_y + q_sb.thumb_h * 0.5;
        assert_eq!(ui.cursor_shape(), CursorShape::Grab);

        ui.handle_event(WaylandEvent::PointerButton {
            button: BTN_LEFT,
            pressed: true,
            x: ui.mouse_x,
            y: ui.mouse_y,
        });
        assert_eq!(ui.cursor_shape(), CursorShape::Grabbing);

        let q_target_y = q_sb.track_y + q_sb.track_h * 0.7;
        ui.handle_event(WaylandEvent::PointerMove {
            x: ui.mouse_x,
            y: q_target_y,
        });
        assert!(
            ui.queue_scroll_y > 20.0,
            "expected queue_scroll_y to advance, got {}",
            ui.queue_scroll_y
        );
        ui.handle_event(WaylandEvent::PointerButton {
            button: BTN_LEFT,
            pressed: false,
            x: ui.mouse_x,
            y: q_target_y,
        });
        assert_eq!(ui.cursor_shape(), CursorShape::Grab);
    }

    #[test]
    fn login_modal_auto_opens_cycles_fields_toggles_eye_and_handles_responses() {
        let mut ui = UiState::new(ThemeKind::Atelier, 1280, 800, 1.0);
        ui.connected = true;

        // Status with authenticated: false auto-opens Login modal.
        ui.handle_response(
            Response::Status(Box::new(Status {
                authenticated: false,
                ..Status::default()
            })),
            None,
        );
        assert!(ui.login_open);
        assert_eq!(ui.login_field, 0);

        let mut text = TextEngine::new();
        let mut dl = DrawList::new(8192);
        ui.build_draw_list(&mut text, &mut dl, None);

        // Hovering a login field reports CursorShape::Text.
        let f0 = ui
            .hit_regions
            .iter()
            .find(|r| matches!(r.target, HitTarget::LoginField(0)))
            .expect("login field 0")
            .rect;
        ui.mouse_x = f0[0] + 20.0;
        ui.mouse_y = f0[1] + 15.0;
        assert_eq!(ui.cursor_shape(), CursorShape::Text);

        // Tab & Shift+Tab cycle fields 0 -> 1 -> 2 -> 0 and backward 0 -> 2.
        ui.handle_event(WaylandEvent::Key {
            keycode: KEY_TAB,
            pressed: true,
            modifiers: Modifiers::default(),
            text: None,
        });
        assert_eq!(ui.login_field, 1);
        ui.handle_event(WaylandEvent::Key {
            keycode: KEY_TAB,
            pressed: true,
            modifiers: Modifiers::default(),
            text: None,
        });
        assert_eq!(ui.login_field, 2);
        ui.handle_event(WaylandEvent::Key {
            keycode: KEY_TAB,
            pressed: true,
            modifiers: Modifiers {
                shift: true,
                ..Modifiers::default()
            },
            text: None,
        });
        assert_eq!(ui.login_field, 1);

        // Password eye toggle flips login_show_pass.
        let eye_r = ui
            .hit_regions
            .iter()
            .find(|r| matches!(r.target, HitTarget::ToggleLoginPass))
            .expect("password eye toggle")
            .rect;
        assert!(!ui.login_show_pass);
        ui.handle_event(WaylandEvent::PointerButton {
            button: BTN_LEFT,
            pressed: true,
            x: eye_r[0] + eye_r[2] * 0.5,
            y: eye_r[1] + eye_r[3] * 0.5,
        });
        assert!(ui.login_show_pass);

        // Submitting with empty fields sets inline validation error without emitting Login.
        let submit_r = ui
            .hit_regions
            .iter()
            .find(|r| matches!(r.target, HitTarget::SubmitLogin))
            .expect("submit button")
            .rect;
        let _ = ui.take_actions();
        ui.handle_event(WaylandEvent::PointerButton {
            button: BTN_LEFT,
            pressed: true,
            x: submit_r[0] + submit_r[2] * 0.5,
            y: submit_r[1] + submit_r[3] * 0.5,
        });
        assert!(ui.login_error.is_some());
        assert!(!ui.login_submitting);
        assert!(ui.take_actions().is_empty());

        // Fill URL, username, password and submit -> emits UiAction::Login.
        ui.login_url = "https://music.example.com".to_owned();
        ui.login_user = "alice".to_owned();
        ui.login_pass = "secret".to_owned();
        ui.handle_event(WaylandEvent::PointerButton {
            button: BTN_LEFT,
            pressed: true,
            x: submit_r[0] + submit_r[2] * 0.5,
            y: submit_r[1] + submit_r[3] * 0.5,
        });
        assert!(ui.login_submitting);
        assert_eq!(
            ui.take_actions(),
            vec![UiAction::Login {
                provider: None,
                url: "https://music.example.com".to_owned(),
                paths: Vec::new(),
                username: "alice".to_owned(),
                password: "secret".to_owned(),
                browser: None,
                remember: true,
            }]
        );

        // Response::Error while submitting stops throbber and displays inline error.
        ui.handle_response(
            Response::Error {
                message: "invalid credentials".to_owned(),
            },
            None,
        );
        assert!(!ui.login_submitting);
        assert!(ui.login_open);
        assert_eq!(ui.login_error.as_deref(), Some("invalid credentials"));

        // Retry submit -> Response::Ok closes modal, clears password, hydrates library.
        ui.handle_event(WaylandEvent::PointerButton {
            button: BTN_LEFT,
            pressed: true,
            x: submit_r[0] + submit_r[2] * 0.5,
            y: submit_r[1] + submit_r[3] * 0.5,
        });
        let _ = ui.take_actions();
        ui.handle_response(Response::Ok { message: None }, None);
        assert!(!ui.login_submitting);
        assert!(!ui.login_open);
        assert!(ui.login_pass.is_empty());
        assert!(ui.status.authenticated);
        let hydrate = ui.take_actions();
        assert!(hydrate.contains(&UiAction::FetchHome { source: None }));
        assert!(hydrate.contains(&UiAction::FetchQueue));
        assert!(hydrate.contains(&UiAction::FetchPlaylists));
    }

    #[test]
    fn cycle_theme_emits_save_theme_and_ctrl_k_focuses_search() {
        let mut ui = UiState::new(ThemeKind::Monolith, 1280, 800, 1.0);
        ui.connected = true;

        // Keyboard 't' cycles theme and emits SaveTheme.
        ui.handle_event(WaylandEvent::Key {
            keycode: KEY_T,
            pressed: true,
            modifiers: Modifiers::default(),
            text: Some('t'),
        });
        assert_eq!(ui.theme, ThemeKind::Atelier);
        assert_eq!(ui.take_actions(), vec![UiAction::SaveTheme(ThemeKind::Atelier)]);

        // Clicking CycleTheme in sidebar cycles theme and emits SaveTheme.
        let mut text = TextEngine::new();
        let mut dl = DrawList::new(8192);
        ui.build_draw_list(&mut text, &mut dl, None);
        let theme_r = ui
            .hit_regions
            .iter()
            .find(|r| matches!(r.target, HitTarget::CycleTheme))
            .expect("sidebar theme button")
            .rect;
        ui.handle_event(WaylandEvent::PointerButton {
            button: BTN_LEFT,
            pressed: true,
            x: theme_r[0] + theme_r[2] * 0.5,
            y: theme_r[1] + theme_r[3] * 0.5,
        });
        assert_eq!(ui.theme, ThemeKind::Espresso);
        assert_eq!(ui.take_actions(), vec![UiAction::SaveTheme(ThemeKind::Espresso)]);

        // Ctrl+F focuses search from anywhere; Ctrl+K opens Command Palette.
        assert!(!ui.search_focused);
        ui.handle_event(WaylandEvent::Key {
            keycode: KEY_F,
            pressed: true,
            modifiers: Modifiers {
                ctrl: true,
                ..Modifiers::default()
            },
            text: Some('f'),
        });
        assert!(ui.search_focused);

        ui.handle_event(WaylandEvent::Key {
            keycode: KEY_K,
            pressed: true,
            modifiers: Modifiers {
                ctrl: true,
                ..Modifiers::default()
            },
            text: Some('k'),
        });
        assert!(ui.palette_open);
        assert!(!ui.search_focused);
    }

    #[test]
    fn newly_seen_album_cards_and_artist_rows_shimmer_then_settle_to_zero_idle_wakeups() {
        let mut text = TextEngine::new();
        let mut dl = DrawList::new(8192);

        // 1. Newly seen album cards start with active shimmer (33ms cadence) and settle cleanly.
        let mut ui = UiState::new(ThemeKind::Atelier, 1280, 800, 1.0);
        ui.connected = true;
        ui.page = Page::Albums;
        ui.albums_loaded = true;
        ui.albums = (0..6)
            .map(|i| Album {
                id: format!("al-shim-{i}"),
                name: format!("Monolith Suite {i}"),
                artist: "Boards of Canada".to_owned(),
                year: Some(1998 + i as u32),
                ..Album::default()
            })
            .collect();

        let t0 = Instant::now();
        ui.build_draw_list_at(&mut text, &mut dl, None, t0);
        assert!(ui.visible_shimmers > 0);
        assert_eq!(ui.desired_anim_ms(), 33);
        assert!(ui.has_active_animation());
        let prims_shimmering = dl.prims.len();
        assert!(prims_shimmering > 50);

        // Mid-reveal (120ms): still shimmering smoothly.
        ui.build_draw_list_at(&mut text, &mut dl, None, t0 + Duration::from_millis(120));
        assert!(ui.visible_shimmers > 0);
        assert_eq!(ui.desired_anim_ms(), 33);

        // Past stagger + duration (~450ms): settles cleanly to 0 shimmers & 0 ms (0.0 idle wakeups).
        ui.build_draw_list_at(&mut text, &mut dl, None, t0 + Duration::from_millis(460));
        assert_eq!(ui.visible_shimmers, 0);
        assert_eq!(ui.desired_anim_ms(), 0);
        assert!(!ui.has_active_animation());

        // 2. Switching to Artists clears seen_items and triggers materialize for artist rows,
        //    then settles cleanly back to 0.
        ui.artists_loaded = true;
        ui.artists = (0..5)
            .map(|i| Artist {
                id: format!("ar-shim-{i}"),
                name: format!("Artist {i}"),
                album_count: 3 + i as u32,
                ..Artist::default()
            })
            .collect();
        ui.switch_nav(1); // Artists
        let t1 = t0 + Duration::from_millis(600);
        ui.build_draw_list_at(&mut text, &mut dl, None, t1);
        assert!(ui.visible_shimmers > 0);
        assert_eq!(ui.desired_anim_ms(), 33);

        ui.build_draw_list_at(&mut text, &mut dl, None, t1 + Duration::from_millis(460));
        assert_eq!(ui.visible_shimmers, 0);
        assert_eq!(ui.desired_anim_ms(), 0);
        assert!(!ui.has_active_animation());
    }

    #[test]
    fn cover_loading_to_loaded_triggers_dissolve_and_settles_cleanly() {
        let mut ui = UiState::new(ThemeKind::Monolith, 1280, 800, 1.0);
        ui.connected = true;
        ui.page = Page::Albums;
        ui.albums_loaded = true;
        ui.albums = vec![Album {
            id: "al-dissolve".to_owned(),
            name: "Moon Safari".to_owned(),
            artist: "Air".to_owned(),
            cover_art: Some("cov-dissolve".to_owned()),
            ..Album::default()
        }];

        let mut atlas = CoverAtlas::new().expect("atlas");
        let mut text = TextEngine::new();
        let mut dl = DrawList::new(8192);

        // Frame 1: cover not yet loaded -> matrix shimmer + Braille throbber + tracked in cover_was_loading.
        let t0 = Instant::now();
        ui.build_draw_list_at(&mut text, &mut dl, Some(&mut atlas), t0);
        assert!(ui.visible_shimmers > 0);
        assert!(ui.visible_throbbers > 0);
        assert!(ui.cover_was_loading.contains("cov-dissolve"));
        assert_eq!(ui.desired_anim_ms(), 33);

        // Decode a real temporary PNG into CoverAtlas so get_uv returns Some(uv).
        let tmp = std::env::temp_dir().join(format!(
            "velplayui-dissolve-{}.png",
            std::process::id()
        ));
        let img = image::RgbaImage::from_fn(64, 64, |_, _| image::Rgba([80, 140, 220, 255]));
        img.save(&tmp).expect("save temp cover png");
        atlas.submit_path("cov-dissolve".to_owned(), tmp.clone());

        let mut pfd = libc::pollfd {
            fd: atlas.event_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        let ready = unsafe { libc::poll(&mut pfd, 1, 5000) };
        assert!(ready > 0 && (pfd.revents & libc::POLLIN) != 0);
        atlas.drain_eventfd();
        let decoded = atlas.poll_decoded(1);
        assert_eq!(decoded.len(), 1);
        let _ = std::fs::remove_file(&tmp);

        // Frame 2 (after card text reveal has settled): cover transitions loading -> loaded,
        // triggering the 320ms ASCII-curtain dissolve overlay!
        let t_loaded = t0 + Duration::from_millis(500);
        ui.build_draw_list_at(&mut text, &mut dl, Some(&mut atlas), t_loaded);
        assert!(!ui.cover_was_loading.contains("cov-dissolve"));
        assert!(ui.cover_revealed_at.contains_key("cov-dissolve"));
        assert_eq!(ui.visible_throbbers, 0);
        assert!(ui.visible_shimmers > 0, "cover dissolve must keep shimmer active");
        assert_eq!(ui.desired_anim_ms(), 33);

        // Frame 3 (350ms after load): dissolve completes and idle wakeups drop cleanly to 0!
        ui.build_draw_list_at(
            &mut text,
            &mut dl,
            Some(&mut atlas),
            t_loaded + Duration::from_millis(350),
        );
        assert_eq!(ui.visible_throbbers, 0);
        assert_eq!(ui.visible_shimmers, 0);
        assert_eq!(ui.desired_anim_ms(), 0);
        assert!(!ui.has_active_animation());
    }

    #[test]
    fn track_handshake_triggers_on_song_change_and_settles() {
        let mut ui = UiState::new(ThemeKind::Atelier, 1280, 800, 1.0);
        ui.connected = true;
        ui.home_loaded = true;
        let mut text = TextEngine::new();
        let mut dl = DrawList::new(8192);

        let t0 = Instant::now();
        // Settle initial boot scanline first.
        ui.build_draw_list_at(&mut text, &mut dl, None, t0 + Duration::from_millis(300));
        assert_eq!(ui.visible_shimmers, 0);

        // Changing status.song.id triggers playbar_handshake_at and visible_shimmers > 0.
        ui.handle_response(
            Response::Status(Box::new(Status {
                state: PlayState::Paused,
                song: Some(Song {
                    id: "song-hs-1".to_owned(),
                    title: "Roygbiv".to_owned(),
                    artist: "Boards of Canada".to_owned(),
                    album: "Music Has the Right to Children".to_owned(),
                    duration: 151,
                    cover_art: Some("cov-hs-1".to_owned()),
                    ..Song::default()
                }),
                duration: 151,
                authenticated: true,
                ..Status::default()
            })),
            None,
        );
        assert!(ui.playbar_handshake_at.is_some());
        let hs_t0 = ui.playbar_handshake_at.unwrap();

        ui.build_draw_list_at(&mut text, &mut dl, None, hs_t0 + Duration::from_millis(60));
        assert!(ui.visible_shimmers > 0);
        assert_eq!(ui.desired_anim_ms(), 33);

        // After 400 ms handshake completes and settles cleanly to 0 shimmers / 0 ms idle.
        ui.build_draw_list_at(&mut text, &mut dl, None, hs_t0 + Duration::from_millis(400));
        assert_eq!(ui.visible_shimmers, 0);
        assert!(ui.playbar_handshake_at.is_none());
        assert_eq!(ui.desired_anim_ms(), 0);
    }

    #[test]
    fn seek_buffer_wave_activates_on_seek_and_settles_cleanly() {
        let mut ui = UiState::new(ThemeKind::Monolith, 1280, 800, 1.0);
        ui.connected = true;
        ui.home_loaded = true;
        ui.status.state = PlayState::Paused;
        ui.status.duration = 200;
        ui.status.song = Some(Song {
            id: "s-seek".to_owned(),
            title: "Seek Test".to_owned(),
            artist: "Air".to_owned(),
            duration: 200,
            ..Song::default()
        });
        let mut text = TextEngine::new();
        let mut dl = DrawList::new(8192);

        let t0 = Instant::now() + Duration::from_millis(300);
        ui.build_draw_list_at(&mut text, &mut dl, None, t0);
        assert_eq!(ui.visible_shimmers, 0);

        // Right arrow seeks +10s, setting seek_buffer_until and showing "[SEEK] 00:10" toast.
        ui.handle_event(WaylandEvent::Key {
            keycode: KEY_RIGHT,
            pressed: true,
            modifiers: Modifiers::default(),
            text: None,
        });
        assert!(ui.seek_buffer_until.is_some());
        assert!(ui.toast.as_ref().is_some_and(|(tag, detail, _)| tag == "SEEK" && detail == "00:10"));
        assert!(ui.take_actions().contains(&UiAction::Seek(10.0)));

        // During 550ms buffer window -> visible_shimmers > 0.
        ui.build_draw_list_at(&mut text, &mut dl, None, t0 + Duration::from_millis(100));
        assert!(ui.visible_shimmers > 0);
        assert_eq!(ui.desired_anim_ms(), 33);

        // Past 600ms (after seek buffer ends and toast is in steady display) -> visible_shimmers == 0!
        ui.build_draw_list_at(&mut text, &mut dl, None, t0 + Duration::from_millis(600));
        assert!(ui.seek_buffer_until.is_none());
        assert_eq!(ui.visible_shimmers, 0);
        assert_eq!(ui.desired_anim_ms(), 0);
    }

    #[test]
    fn command_palette_opens_switches_theme_toggles_ascii_and_closes_on_esc() {
        let mut ui = UiState::new(ThemeKind::Monolith, 1280, 800, 1.0);
        ui.connected = true;
        let mut text = TextEngine::new();
        let mut dl = DrawList::new(8192);

        // 1. Ctrl+K opens palette; Esc closes cleanly without quitting.
        ui.handle_event(WaylandEvent::Key {
            keycode: KEY_K,
            pressed: true,
            modifiers: Modifiers {
                ctrl: true,
                ..Modifiers::default()
            },
            text: Some('k'),
        });
        assert!(ui.palette_open);
        assert!(ui.palette_query.is_empty());
        ui.build_draw_list(&mut text, &mut dl, None);
        assert!(ui.hit_regions.iter().any(|r| matches!(r.target, HitTarget::PaletteItem(_))));

        ui.handle_event(WaylandEvent::Key {
            keycode: KEY_ESC,
            pressed: true,
            modifiers: Modifiers::default(),
            text: None,
        });
        assert!(!ui.palette_open);
        assert!(!ui.quit);

        // 2. ':' opens docked Vim CommandBar; typing "theme paper" + Enter switches theme & saves.
        ui.handle_event(WaylandEvent::Key {
            keycode: vellum::wayland::KEY_SEMICOLON,
            pressed: true,
            modifiers: Modifiers {
                shift: true,
                ..Modifiers::default()
            },
            text: Some(':'),
        });
        assert!(ui.cmdbar_active);
        assert_eq!(ui.active_layer(), InputLayer::CommandBar);
        assert_eq!(ui.cmdbar.input, "");
        for ch in "theme paper".chars() {
            ui.handle_event(WaylandEvent::Key {
                keycode: 0,
                pressed: true,
                modifiers: Modifiers::default(),
                text: Some(ch),
            });
        }
        assert_eq!(ui.cmdbar.input, "theme paper");
        ui.handle_event(WaylandEvent::Key {
            keycode: KEY_ENTER,
            pressed: true,
            modifiers: Modifiers::default(),
            text: None,
        });
        assert!(!ui.cmdbar_active);
        assert_eq!(ui.theme, ThemeKind::Paper);
        assert_eq!(ui.take_actions(), vec![UiAction::SaveTheme(ThemeKind::Paper)]);

        // 3. Typing ":ascii" + Enter toggles AsciiMeterMode ShadeBlock <-> PureAscii.
        assert_eq!(ui.meter.mode, AsciiMeterMode::ShadeBlock);
        ui.handle_event(WaylandEvent::Key {
            keycode: vellum::wayland::KEY_SEMICOLON,
            pressed: true,
            modifiers: Modifiers {
                shift: true,
                ..Modifiers::default()
            },
            text: Some(':'),
        });
        for ch in "ascii".chars() {
            ui.handle_event(WaylandEvent::Key {
                keycode: 0,
                pressed: true,
                modifiers: Modifiers::default(),
                text: Some(ch),
            });
        }
        ui.handle_event(WaylandEvent::Key {
            keycode: KEY_ENTER,
            pressed: true,
            modifiers: Modifiers::default(),
            text: None,
        });
        assert!(!ui.cmdbar_active);
        assert_eq!(ui.meter.mode, AsciiMeterMode::PureAscii);
    }

    #[test]
    fn terminal_readout_toast_intro_steady_and_expiry() {
        let mut ui = UiState::new(ThemeKind::Espresso, 1280, 800, 1.0);
        ui.connected = true;
        ui.home_loaded = true;
        let mut text = TextEngine::new();
        let mut dl = DrawList::new(8192);

        let t0 = Instant::now() + Duration::from_millis(300);
        ui.build_draw_list_at(&mut text, &mut dl, None, t0);
        ui.show_toast("THEME", "Atelier");
        assert!(ui.toast.is_some());

        // Intro phase (0..180ms): shimmer active.
        ui.build_draw_list_at(&mut text, &mut dl, None, t0 + Duration::from_millis(50));
        assert!(ui.visible_shimmers > 0);
        assert!(ui.toast.is_some());

        // Steady phase (180..2180ms): visible toast with 0 active shimmers (no 33ms spin).
        ui.build_draw_list_at(&mut text, &mut dl, None, t0 + Duration::from_millis(500));
        assert_eq!(ui.visible_shimmers, 0);
        assert!(ui.toast.is_some());

        // Fade-out phase (2180..2400ms): active shimmer for smooth alpha fade.
        ui.build_draw_list_at(&mut text, &mut dl, None, t0 + Duration::from_millis(2280));
        assert!(ui.visible_shimmers > 0);
        assert!(ui.toast.is_some());

        // Past 2400ms: toast expires cleanly and shimmers return to 0.
        ui.build_draw_list_at(&mut text, &mut dl, None, t0 + Duration::from_millis(2500));
        assert!(ui.toast.is_none());
        assert_eq!(ui.visible_shimmers, 0);
        assert_eq!(ui.desired_anim_ms(), 0);
    }

    #[test]
    fn header_scanline_sweep_runs_on_page_switch_and_settles() {
        let mut ui = UiState::new(ThemeKind::Atelier, 1280, 800, 1.0);
        ui.connected = true;
        ui.home_loaded = true;
        ui.artists_loaded = true;
        let mut text = TextEngine::new();
        let mut dl = DrawList::new(8192);

        let t0 = Instant::now() + Duration::from_millis(300);
        ui.build_draw_list_at(&mut text, &mut dl, None, t0);
        assert_eq!(ui.visible_shimmers, 0);

        ui.switch_nav(1); // Artists (empty list -> only header scanline drives shimmer)
        let t1 = t0 + Duration::from_millis(50);
        ui.build_draw_list_at(&mut text, &mut dl, None, t1);
        assert!(ui.visible_shimmers > 0);
        assert_eq!(ui.desired_anim_ms(), 33);

        // After 220 ms (> 180 ms scanline duration): settled cleanly to 0.
        ui.build_draw_list_at(&mut text, &mut dl, None, t1 + Duration::from_millis(220));
        assert_eq!(ui.visible_shimmers, 0);
        assert_eq!(ui.desired_anim_ms(), 0);
    }

    #[test]
    fn codec_badge_formats_flac_mp3_and_live_radio() {
        let flac_hires = Status {
            song: Some(Song {
                suffix: Some("flac".to_owned()),
                bit_depth: Some(24),
                sampling_rate: Some(96_000),
                bit_rate: Some(2800),
                ..Song::default()
            }),
            ..Status::default()
        };
        assert_eq!(
            format_codec_badge(&flac_hires).as_deref(),
            Some("[FLAC · 24b/96k]")
        );

        let mp3 = Status {
            song: Some(Song {
                suffix: Some("mp3".to_owned()),
                bit_rate: Some(320),
                ..Song::default()
            }),
            ..Status::default()
        };
        assert_eq!(format_codec_badge(&mp3).as_deref(), Some("[MP3 · 320k]"));

        let radio = Status {
            radio: Some(crate::client::Radio {
                station: "FIP".to_owned(),
                title: None,
            }),
            ..Status::default()
        };
        assert_eq!(format_codec_badge(&radio).as_deref(), Some("[LIVE · FM]"));
    }

    #[test]
    fn realtime_ascii_audio_deck_ballistics_modes_and_zero_idle_on_pause() {
        let mut ui = UiState::new(ThemeKind::Atelier, 1280, 800, 1.0);
        ui.connected = true;
        ui.home_loaded = true;
        ui.queue_open = true;
        let song = Song {
            id: "s-meter".to_owned(),
            title: "Meter Track".to_owned(),
            artist: "Air".to_owned(),
            duration: 210,
            suffix: Some("flac".to_owned()),
            bit_depth: Some(24),
            sampling_rate: Some(96_000),
            ..Song::default()
        };
        ui.queue_songs = vec![song.clone()];
        ui.queue_index = Some(0);
        ui.status.song = Some(song);
        ui.status.state = PlayState::Playing;

        let mut text = TextEngine::new();
        let mut dl = DrawList::new(8192);

        let t0 = Instant::now() + Duration::from_millis(300);
        ui.build_draw_list_at(&mut text, &mut dl, None, t0);
        assert_eq!(ui.desired_anim_ms(), 40);

        // Feed stereo + 8-band UiMeter sample while playing.
        ui.handle_response(
            Response::UiMeter {
                left: 220,
                right: 180,
                bands: [40, 110, 190, 230, 175, 130, 80, 50],
            },
            None,
        );
        assert!(ui.meter.disp_left > 0.5);
        assert!(ui.meter.disp_right > 0.4);
        assert!(ui.meter.peak_left >= ui.meter.disp_left);
        assert!(ui.meter.disp_bands[3] > 0.5);

        // Render both ShadeBlock and PureAscii modes cleanly without panics.
        ui.meter.mode = AsciiMeterMode::ShadeBlock;
        ui.build_draw_list_at(&mut text, &mut dl, None, t0 + Duration::from_millis(40));
        let shade_prims = dl.prims.len();
        assert!(shade_prims > 100);
        assert!(ui.hit_regions.iter().any(|r| matches!(r.target, HitTarget::ToggleAsciiMode)));

        ui.meter.mode = AsciiMeterMode::PureAscii;
        ui.build_draw_list_at(&mut text, &mut dl, None, t0 + Duration::from_millis(80));
        assert!(dl.prims.len() > 100);

        // Pausing via Status zeroes meter cleanly and restores desired_anim_ms() == 0!
        ui.handle_response(
            Response::Status(Box::new(Status {
                state: PlayState::Paused,
                song: ui.status.song.clone(),
                duration: 210,
                authenticated: true,
                ..Status::default()
            })),
            None,
        );
        assert_eq!(ui.meter.disp_left, 0.0);
        assert_eq!(ui.meter.disp_right, 0.0);
        assert_eq!(ui.meter.peak_left, 0.0);
        assert_eq!(ui.meter.peak_right, 0.0);
        assert_eq!(ui.meter.disp_bands, [0.0; 8]);

        ui.build_draw_list_at(&mut text, &mut dl, None, t0 + Duration::from_millis(500));
        assert_eq!(ui.visible_shimmers, 0);
        assert_eq!(ui.visible_throbbers, 0);
        assert_eq!(ui.desired_anim_ms(), 0);
        assert!(!ui.has_active_animation());
    }

    #[test]
    fn ascii_player_timeline_modes_hover_chip_radio_and_buffering() {
        let mut ui = UiState::new(ThemeKind::Monolith, 1280, 800, 1.0);
        ui.connected = true;
        ui.home_loaded = true;
        ui.status.state = PlayState::Playing;
        ui.status.duration = 240;
        ui.display_position = 60.0;
        ui.status.song = Some(Song {
            id: "s-timeline".to_owned(),
            title: "Timeline Track".to_owned(),
            artist: "Boards of Canada".to_owned(),
            duration: 240,
            ..Song::default()
        });
        ui.meter.disp_left = 0.65;
        ui.meter.disp_right = 0.55;

        let mut text = TextEngine::new();
        let mut dl = DrawList::new(8192);
        let t0 = Instant::now() + Duration::from_millis(400);

        let count_scrub_glyphs = |dl: &DrawList, sr: [f32; 4]| -> usize {
            dl.prims
                .iter()
                .filter(|p| {
                    ((p.rbk >> 16) & 0xFF) == vellum::prim::KIND_GLYPH
                        && p.rect[0] >= sr[0] - 2.0
                        && p.rect[0] + p.rect[2] <= sr[0] + sr[2] + 2.0
                        && p.rect[1] >= sr[1] - 4.0
                        && p.rect[1] + p.rect[3] <= sr[1] + sr[3] + 4.0
                })
                .count()
        };

        // 1. Both ShadeBlock and PureAscii render glyph primitives inside scrub_rect.
        for mode in [AsciiMeterMode::ShadeBlock, AsciiMeterMode::PureAscii] {
            ui.meter.mode = mode;
            ui.build_draw_list_at(&mut text, &mut dl, None, t0);
            assert!(ui.scrub_rect[2] >= 160.0);
            let glyphs = count_scrub_glyphs(&dl, ui.scrub_rect);
            assert!(
                glyphs >= 18,
                "expected bracketed ASCII waveform glyphs in scrub_rect for {mode:?}, got {glyphs}"
            );
        }

        // 2. Hovering scrub_rect draws floating scrub timestamp chip above scrub_rect
        //    while preserving HitTarget::ScrubBar.
        let pal = ui.palette();
        let sr = ui.scrub_rect;
        let find_chip_rect = |dl: &DrawList| {
            dl.prims
                .iter()
                .find(|p| {
                    ((p.rbk >> 16) & 0xFF) == vellum::prim::KIND_RECT
                        && p.border > 0
                        && p.color0 == to_u32(pal.bg)
                        && p.color1 == to_u32(pal.acc)
                        && (p.rect[1] - (sr[1] - 24.0)).abs() < 1.5
                        && p.rect[0] >= sr[0] - 1.0
                        && p.rect[0] + p.rect[2] <= sr[0] + sr[2] + 1.0
                })
                .copied()
        };

        ui.mouse_x = 0.0;
        ui.mouse_y = 0.0;
        ui.build_draw_list_at(&mut text, &mut dl, None, t0);
        assert!(find_chip_rect(&dl).is_none());

        let hov_x = sr[0] + sr[2] * 0.75;
        let hov_y = sr[1] + sr[3] * 0.5;
        ui.mouse_x = hov_x;
        ui.mouse_y = hov_y;
        ui.build_draw_list_at(&mut text, &mut dl, None, t0);
        let chip = find_chip_rect(&dl).expect("floating scrub timestamp chip rect");
        let chip_glyphs = dl
            .prims
            .iter()
            .filter(|p| {
                ((p.rbk >> 16) & 0xFF) == vellum::prim::KIND_GLYPH
                    && p.rect[0] >= chip.rect[0] - 1.0
                    && p.rect[0] + p.rect[2] <= chip.rect[0] + chip.rect[2] + 1.0
                    && p.rect[1] >= chip.rect[1] - 1.0
                    && p.rect[1] + p.rect[3] <= chip.rect[1] + chip.rect[3] + 1.0
            })
            .count();
        assert!(chip_glyphs >= 6, "expected [MM:SS] chip glyphs, got {chip_glyphs}");
        assert!(matches!(
            ui.hit_regions
                .iter()
                .rev()
                .find(|r| hit(r.rect, hov_x, hov_y))
                .map(|r| &r.target),
            Some(HitTarget::ScrubBar)
        ));

        // 3. Radio stream (duration == 0, radio: Some) and buffering (PlayState::Loading)
        //    render cleanly and animate while active, settling to 0 when stopped.
        ui.mouse_x = 0.0;
        ui.mouse_y = 0.0;
        ui.status.song = None;
        ui.status.duration = 0;
        ui.status.radio = Some(crate::client::Radio {
            station: "FIP".to_owned(),
            title: Some("Live Mix".to_owned()),
        });
        ui.status.state = PlayState::Playing;
        ui.build_draw_list_at(&mut text, &mut dl, None, t0 + Duration::from_millis(80));
        assert!(count_scrub_glyphs(&dl, ui.scrub_rect) >= 18);
        assert!(ui.has_active_animation());
        assert!(ui.desired_anim_ms() > 0);

        ui.status.state = PlayState::Loading;
        ui.build_draw_list_at(&mut text, &mut dl, None, t0 + Duration::from_millis(120));
        assert!(count_scrub_glyphs(&dl, ui.scrub_rect) >= 18);
        assert!(ui.visible_shimmers > 0);
        assert!(ui.has_active_animation());
        assert_eq!(ui.desired_anim_ms(), 33);

        ui.status.state = PlayState::Stopped;
        ui.seek_buffer_until = None;
        ui.build_draw_list_at(&mut text, &mut dl, None, t0 + Duration::from_millis(200));
        assert!(count_scrub_glyphs(&dl, ui.scrub_rect) >= 18);
        assert_eq!(ui.visible_shimmers, 0);
        assert_eq!(ui.visible_throbbers, 0);
        assert_eq!(ui.desired_anim_ms(), 0);
        assert!(!ui.has_active_animation());
    }

    #[test]
    fn capability_gating_hides_disabled_nav_star_and_mix_and_falls_back_from_unsupported_page() {
        let mut ui = UiState::new(ThemeKind::Atelier, 1280, 800, 1.0);
        ui.connected = true;
        ui.queue_open = true;
        ui.playlists = vec![Playlist {
            id: "pl-1".to_owned(),
            name: "Night Drive".to_owned(),
            song_count: 5,
            source: None,
        }];
        let sample_song = Song {
            id: "s-1".to_owned(),
            title: "Talisman".to_owned(),
            artist: "Air".to_owned(),
            album: "Moon Safari".to_owned(),
            duration: 240,
            ..Song::default()
        };
        ui.status = Status {
            authenticated: true,
            provider: Some("full".to_owned()),
            capabilities: BackendCapabilities::all(),
            song: Some(sample_song.clone()),
            ..Status::default()
        };
        ui.album_detail = Some(AlbumDetailData {
            album: Album {
                id: "al-1".to_owned(),
                name: "Moon Safari".to_owned(),
                artist: "Air".to_owned(),
                ..Album::default()
            },
            songs: vec![sample_song.clone()],
        });
        ui.page = Page::AlbumDetail("al-1".to_owned());

        let mut text = TextEngine::new();
        let mut dl = DrawList::new(8192);

        // 1. All capabilities enabled: all 6 nav items, Search, Mix, Star buttons, and :mix command are visible.
        ui.build_draw_list(&mut text, &mut dl, None);
        for idx in 0..6 {
            assert!(
                ui.hit_regions
                    .iter()
                    .any(|r| matches!(r.target, HitTarget::Nav(i) if i == idx)),
                "expected Nav({idx}) visible when all capabilities enabled"
            );
        }
        assert!(ui.hit_regions.iter().any(|r| matches!(r.target, HitTarget::SearchInput)));
        assert!(ui.hit_regions.iter().any(|r| matches!(r.target, HitTarget::ToggleMix)));
        assert!(ui.hit_regions.iter().any(|r| matches!(r.target, HitTarget::PlayStarCurrent)));
        assert!(ui.hit_regions.iter().any(|r| matches!(r.target, HitTarget::StarItem { .. })));
        assert!(ui.hit_regions.iter().any(|r| matches!(r.target, HitTarget::OpenPlaylist { .. })));
        assert!(
            ui.built_in_palette_commands()
                .iter()
                .any(|c| matches!(c.action, PaletteAction::ToggleMix))
        );

        // 2. Disable radio, playlists, starred, similar_mix, and search.
        ui.page = Page::Radio;
        let restricted = BackendCapabilities {
            browse_home: true,
            browse_artists: true,
            browse_albums: true,
            playlists: false,
            starred: false,
            radio: false,
            search: false,
            similar_mix: false,
            scrobble: false,
            warm_prefetch: false,
        };
        ui.handle_response(
            Response::Status(Box::new(Status {
                authenticated: true,
                provider: Some("local".to_owned()),
                capabilities: restricted,
                song: Some(sample_song),
                ..Status::default()
            })),
            None,
        );
        // Active page (Radio) is no longer supported -> falls back to Home.
        assert_eq!(ui.page, Page::Home);

        // Switch to AlbumDetail to also verify song-table & hero star gating.
        ui.page = Page::AlbumDetail("al-1".to_owned());
        ui.build_draw_list(&mut text, &mut dl, None);
        assert!(ui.hit_regions.iter().any(|r| matches!(r.target, HitTarget::Nav(0))));
        assert!(ui.hit_regions.iter().any(|r| matches!(r.target, HitTarget::Nav(1))));
        assert!(ui.hit_regions.iter().any(|r| matches!(r.target, HitTarget::Nav(2))));
        assert!(!ui.hit_regions.iter().any(|r| matches!(r.target, HitTarget::Nav(3))));
        assert!(!ui.hit_regions.iter().any(|r| matches!(r.target, HitTarget::Nav(4))));
        assert!(!ui.hit_regions.iter().any(|r| matches!(r.target, HitTarget::Nav(5))));
        assert!(!ui.hit_regions.iter().any(|r| matches!(r.target, HitTarget::SearchInput)));
        assert!(!ui.hit_regions.iter().any(|r| matches!(r.target, HitTarget::ToggleMix)));
        assert!(!ui.hit_regions.iter().any(|r| matches!(r.target, HitTarget::PlayStarCurrent)));
        assert!(!ui.hit_regions.iter().any(|r| matches!(r.target, HitTarget::StarItem { .. })));
        assert!(!ui.hit_regions.iter().any(|r| matches!(r.target, HitTarget::OpenPlaylist { .. })));
        assert!(
            !ui.built_in_palette_commands()
                .iter()
                .any(|c| matches!(c.action, PaletteAction::ToggleMix))
        );

        // Keyboard shortcut 's' does nothing when starred is disabled.
        let _ = ui.take_actions();
        ui.handle_event(WaylandEvent::Key {
            keycode: KEY_S,
            pressed: true,
            modifiers: Modifiers::default(),
            text: Some('s'),
        });
        assert!(ui.take_actions().is_empty());

        // Fallback order when Home is also disabled: Home -> Albums -> Artists -> Search.
        ui.page = Page::Home;
        ui.handle_response(
            Response::Status(Box::new(Status {
                authenticated: true,
                provider: Some("albums-only".to_owned()),
                capabilities: BackendCapabilities {
                    browse_home: false,
                    browse_albums: true,
                    browse_artists: true,
                    ..BackendCapabilities::none()
                },
                ..Status::default()
            })),
            None,
        );
        assert_eq!(ui.page, Page::Albums);
    }

    #[test]
    fn provider_agnostic_copy_and_multi_provider_login_tabs() {
        let mut ui = UiState::new(ThemeKind::Monolith, 1280, 800, 1.0);
        ui.connected = true;

        // Default copy with no provider configured contains no hardcoded backend name.
        assert_eq!(
            ui.unauth_banner_text(),
            "Not signed in — sign in to browse and stream"
        );
        assert_eq!(
            ui.home_subtitle_text(),
            "Recently played, newest additions, and curated picks from your library"
        );
        assert_eq!(
            ui.home_empty_text(),
            "No albums found in library yet. Check your server configuration."
        );
        assert_eq!(
            ui.radio_empty_text(),
            "No internet radio stations configured on your music backend."
        );
        assert_eq!(ui.login_modal_title(), "Connect to Music Backend");

        // Handle UiProviders with two providers; active syncs selected_provider.
        ui.handle_response(
            Response::UiProviders {
                providers: vec![
                    ProviderDescriptor {
                        id: "subsonic".to_owned(),
                        name: "Subsonic".to_owned(),
                        auth: crate::client::AuthKind::Credentials,
                        capabilities: BackendCapabilities::all(),
                    },
                    ProviderDescriptor {
                        id: "jellyfin".to_owned(),
                        name: "Jellyfin".to_owned(),
                        auth: crate::client::AuthKind::Credentials,
                        capabilities: BackendCapabilities {
                            radio: false,
                            ..BackendCapabilities::all()
                        },
                    },
                ],
                active: Some("jellyfin".to_owned()),
                profiles: Vec::new(),
                active_profile: None,
                browsers: Vec::new(),
                omni_mode: false,
                omni_excluded: Vec::new(),
            },
            None,
        );
        assert_eq!(ui.selected_provider, 1);
        assert_eq!(ui.active_provider_name(), Some("Jellyfin"));
        assert!(ui.home_subtitle_text().contains("Jellyfin"));
        assert!(ui.home_empty_text().contains("Jellyfin"));
        assert!(ui.radio_empty_text().contains("Jellyfin"));
        assert_eq!(ui.login_modal_title(), "Connect to Jellyfin");

        // Open login modal and verify provider tabs render and switch selected_provider.
        ui.login_open = true;
        let mut text = TextEngine::new();
        let mut dl = DrawList::new(8192);
        ui.build_draw_list(&mut text, &mut dl, None);
        let tab0 = ui
            .hit_regions
            .iter()
            .find(|r| matches!(r.target, HitTarget::SelectProvider(0)))
            .expect("provider tab 0")
            .rect;
        let _tab1 = ui
            .hit_regions
            .iter()
            .find(|r| matches!(r.target, HitTarget::SelectProvider(1)))
            .expect("provider tab 1")
            .rect;
        ui.handle_event(WaylandEvent::PointerButton {
            button: BTN_LEFT,
            pressed: true,
            x: tab0[0] + tab0[2] * 0.5,
            y: tab0[1] + tab0[3] * 0.5,
        });
        assert_eq!(ui.selected_provider, 0);
        assert_eq!(ui.login_modal_title(), "Connect to Subsonic");

        // Submitting login forwards selected provider id.
        ui.login_url = "https://music.example".to_owned();
        ui.login_user = "alice".to_owned();
        ui.login_pass = "pw".to_owned();
        let _ = ui.take_actions();
        ui.try_submit_login();
        assert_eq!(
            ui.take_actions(),
            vec![UiAction::Login {
                provider: Some("subsonic".to_owned()),
                url: "https://music.example".to_owned(),
                paths: Vec::new(),
                username: "alice".to_owned(),
                password: "pw".to_owned(),
                browser: None,
                remember: true,
            }]
        );
    }

    fn tier1_providers() -> Vec<ProviderDescriptor> {
        vec![
            ProviderDescriptor {
                id: "subsonic".to_owned(),
                name: "Subsonic / Navidrome".to_owned(),
                auth: AuthKind::Credentials,
                capabilities: BackendCapabilities::all(),
            },
            ProviderDescriptor {
                id: "local".to_owned(),
                name: "Local Library".to_owned(),
                auth: AuthKind::LocalPath,
                capabilities: BackendCapabilities {
                    radio: false,
                    scrobble: false,
                    ..BackendCapabilities::all()
                },
            },
            ProviderDescriptor {
                id: "jellyfin".to_owned(),
                name: "Jellyfin".to_owned(),
                auth: AuthKind::Credentials,
                capabilities: BackendCapabilities {
                    radio: false,
                    ..BackendCapabilities::all()
                },
            },
            ProviderDescriptor {
                id: "plex".to_owned(),
                name: "Plex".to_owned(),
                auth: AuthKind::Token,
                capabilities: BackendCapabilities {
                    radio: false,
                    ..BackendCapabilities::all()
                },
            },
            ProviderDescriptor {
                id: "radio".to_owned(),
                name: "Radio Browser".to_owned(),
                auth: AuthKind::None,
                capabilities: BackendCapabilities {
                    radio: true,
                    search: true,
                    starred: true,
                    ..BackendCapabilities::none()
                },
            },
        ]
    }

    #[test]
    fn login_modal_adapts_fields_validation_and_keys_per_auth_kind() {
        let mut ui = UiState::new(ThemeKind::Atelier, 1280, 800, 1.0);
        ui.connected = true;
        ui.handle_response(
            Response::UiProviders {
                providers: tier1_providers(),
                active: Some("subsonic".to_owned()),
                profiles: Vec::new(),
                active_profile: None,
                browsers: Vec::new(),
                omni_mode: false,
                omni_excluded: Vec::new(),
            },
            None,
        );
        ui.login_open = true;

        let mut text = TextEngine::new();
        let mut dl = DrawList::new(8192);
        ui.build_draw_list(&mut text, &mut dl, None);

        // All 5 provider tabs render as distinct hit regions.
        let tab_rects: Vec<[f32; 4]> = (0..5)
            .map(|i| {
                ui.hit_regions
                    .iter()
                    .find(|r| matches!(r.target, HitTarget::SelectProvider(idx) if idx == i))
                    .unwrap_or_else(|| panic!("provider tab {i}"))
                    .rect
            })
            .collect();
        for pair in tab_rects.windows(2) {
            assert!(pair[0][0] + pair[0][2] <= pair[1][0] + 0.01);
        }

        // 1. AuthKind::LocalPath (tab 1): 1 field, Enter submits path only.
        ui.login_field = 2;
        ui.login_error = Some("stale error".to_owned());
        ui.handle_event(WaylandEvent::PointerButton {
            button: BTN_LEFT,
            pressed: true,
            x: tab_rects[1][0] + tab_rects[1][2] * 0.5,
            y: tab_rects[1][1] + tab_rects[1][3] * 0.5,
        });
        assert_eq!(ui.selected_auth_kind(), AuthKind::LocalPath);
        assert_eq!(ui.login_field, 0);
        assert!(ui.login_error.is_none());

        ui.build_draw_list(&mut text, &mut dl, None);
        assert!(ui.hit_regions.iter().any(|r| matches!(r.target, HitTarget::LoginField(0))));
        assert!(!ui.hit_regions.iter().any(|r| matches!(r.target, HitTarget::LoginField(1))));
        assert!(!ui.hit_regions.iter().any(|r| matches!(r.target, HitTarget::ToggleLoginPass)));

        // Empty path fails validation.
        let _ = ui.take_actions();
        ui.handle_event(WaylandEvent::Key {
            keycode: KEY_ENTER,
            pressed: true,
            modifiers: Modifiers::default(),
            text: None,
        });
        assert!(ui.login_error.is_some());
        assert!(ui.take_actions().is_empty());

        // Paste directory and press Enter -> submits immediately with empty user/pass.
        ui.paste_login_text("~/Music");
        ui.handle_event(WaylandEvent::Key {
            keycode: KEY_ENTER,
            pressed: true,
            modifiers: Modifiers::default(),
            text: None,
        });
        assert_eq!(
            ui.take_actions(),
            vec![UiAction::Login {
                provider: Some("local".to_owned()),
                url: "~/Music".to_owned(),
                paths: vec!["~/Music".to_owned()],
                username: String::new(),
                password: String::new(),
                browser: None,
                remember: true,
            }]
        );
        ui.login_submitting = false;

        // 2. AuthKind::Token (tab 3 = Plex): 2 fields, field 1 writes login_pass + eye toggle.
        ui.login_url.clear();
        ui.login_user.clear();
        ui.login_pass.clear();
        ui.handle_event(WaylandEvent::PointerButton {
            button: BTN_LEFT,
            pressed: true,
            x: tab_rects[3][0] + tab_rects[3][2] * 0.5,
            y: tab_rects[3][1] + tab_rects[3][3] * 0.5,
        });
        assert_eq!(ui.selected_auth_kind(), AuthKind::Token);
        ui.build_draw_list(&mut text, &mut dl, None);
        assert!(ui.hit_regions.iter().any(|r| matches!(r.target, HitTarget::LoginField(0))));
        assert!(ui.hit_regions.iter().any(|r| matches!(r.target, HitTarget::LoginField(1))));
        assert!(!ui.hit_regions.iter().any(|r| matches!(r.target, HitTarget::LoginField(2))));
        assert!(ui.hit_regions.iter().any(|r| matches!(r.target, HitTarget::ToggleLoginPass)));

        // Type URL on field 0, Enter advances to field 1 when token is empty.
        ui.paste_login_text("http://127.0.0.1:32400");
        ui.handle_event(WaylandEvent::Key {
            keycode: KEY_ENTER,
            pressed: true,
            modifiers: Modifiers::default(),
            text: None,
        });
        assert_eq!(ui.login_field, 1);
        assert!(ui.take_actions().is_empty());

        // Tab toggles 1 -> 0 -> 1.
        ui.handle_event(WaylandEvent::Key {
            keycode: KEY_TAB,
            pressed: true,
            modifiers: Modifiers::default(),
            text: None,
        });
        assert_eq!(ui.login_field, 0);
        ui.handle_event(WaylandEvent::Key {
            keycode: KEY_TAB,
            pressed: true,
            modifiers: Modifiers::default(),
            text: None,
        });
        assert_eq!(ui.login_field, 1);

        // Typing & pasting on field 1 writes login_pass, leaving login_user untouched.
        ui.handle_event(WaylandEvent::Key {
            keycode: 0,
            pressed: true,
            modifiers: Modifiers::default(),
            text: Some('x'),
        });
        ui.paste_login_text("-plex-token");
        assert_eq!(ui.login_pass, "x-plex-token");
        assert!(ui.login_user.is_empty());

        ui.handle_event(WaylandEvent::Key {
            keycode: KEY_ENTER,
            pressed: true,
            modifiers: Modifiers::default(),
            text: None,
        });
        assert_eq!(
            ui.take_actions(),
            vec![UiAction::Login {
                provider: Some("plex".to_owned()),
                url: "http://127.0.0.1:32400".to_owned(),
                paths: Vec::new(),
                username: String::new(),
                password: "x-plex-token".to_owned(),
                browser: None,
                remember: true,
            }]
        );
        ui.login_submitting = false;

        // 3. AuthKind::None (tab 4 = Radio Browser): 0 fields, Enter submits immediately.
        ui.login_url.clear();
        ui.login_user.clear();
        ui.login_pass.clear();
        ui.handle_event(WaylandEvent::PointerButton {
            button: BTN_LEFT,
            pressed: true,
            x: tab_rects[4][0] + tab_rects[4][2] * 0.5,
            y: tab_rects[4][1] + tab_rects[4][3] * 0.5,
        });
        assert_eq!(ui.selected_auth_kind(), AuthKind::None);
        ui.build_draw_list(&mut text, &mut dl, None);
        assert!(!ui.hit_regions.iter().any(|r| matches!(r.target, HitTarget::LoginField(_))));
        assert!(!ui.hit_regions.iter().any(|r| matches!(r.target, HitTarget::ToggleLoginPass)));

        ui.handle_event(WaylandEvent::Key {
            keycode: KEY_ENTER,
            pressed: true,
            modifiers: Modifiers::default(),
            text: None,
        });
        assert_eq!(
            ui.take_actions(),
            vec![UiAction::Login {
                provider: Some("radio".to_owned()),
                url: String::new(),
                paths: Vec::new(),
                username: String::new(),
                password: String::new(),
                browser: None,
                remember: true,
            }]
        );
    }

    #[test]
    fn live_provider_switch_clears_caches_updates_page_hydrates_and_sidebar_pill_opens_login() {
        let mut ui = UiState::new(ThemeKind::Monolith, 1280, 800, 1.0);
        ui.connected = true;
        ui.handle_response(
            Response::UiProviders {
                providers: tier1_providers(),
                active: Some("subsonic".to_owned()),
                profiles: Vec::new(),
                active_profile: None,
                browsers: Vec::new(),
                omni_mode: false,
                omni_excluded: Vec::new(),
            },
            None,
        );
        // Initial authenticated status records Subsonic as active provider.
        ui.handle_response(
            Response::Status(Box::new(Status {
                authenticated: true,
                provider: Some("subsonic".to_owned()),
                capabilities: BackendCapabilities::all(),
                ..Status::default()
            })),
            None,
        );
        assert_eq!(ui.last_provider.as_deref(), Some("subsonic"));

        // Populate stale Subsonic library caches and scroll state.
        let sample_album = Album {
            id: "al-sub-1".to_owned(),
            name: "Moon Safari".to_owned(),
            artist: "Air".to_owned(),
            ..Album::default()
        };
        ui.home = Home {
            newest: vec![sample_album.clone()],
            ..Home::default()
        };
        ui.home_loaded = true;
        ui.albums = vec![sample_album.clone()];
        ui.albums_more = true;
        ui.albums_loaded = true;
        ui.albums_loading = true;
        ui.artists = vec![Artist {
            id: "ar-1".to_owned(),
            name: "Air".to_owned(),
            ..Artist::default()
        }];
        ui.artists_loaded = true;
        ui.playlists = vec![Playlist {
            id: "pl-1".to_owned(),
            name: "Chill".to_owned(),
            song_count: 3,
            source: None,
        }];
        ui.playlists_loaded = true;
        ui.album_detail = Some(AlbumDetailData {
            album: sample_album,
            songs: Vec::new(),
        });
        ui.scroll_y = 240.0;
        ui.page = Page::Home;

        // Sidebar `src:` pill renders as clickable HitTarget::OpenLogin with Pointer cursor.
        let mut text = TextEngine::new();
        let mut dl = DrawList::new(8192);
        ui.build_draw_list(&mut text, &mut dl, None);
        let src_pill = ui
            .hit_regions
            .iter()
            .find(|r| matches!(r.target, HitTarget::OpenLogin))
            .expect("clickable sidebar src pill")
            .rect;
        ui.mouse_x = src_pill[0] + 10.0;
        ui.mouse_y = src_pill[1] + 10.0;
        assert_eq!(ui.cursor_shape(), CursorShape::Pointer);
        ui.handle_event(WaylandEvent::PointerButton {
            button: BTN_LEFT,
            pressed: true,
            x: src_pill[0] + 10.0,
            y: src_pill[1] + 10.0,
        });
        assert!(ui.login_open);

        // Switching provider to Radio Browser clears caches, switches page to Radio, hydrates, and toasts.
        let _ = ui.take_actions();
        ui.handle_response(
            Response::Status(Box::new(Status {
                authenticated: true,
                provider: Some("radio".to_owned()),
                capabilities: BackendCapabilities {
                    radio: true,
                    search: true,
                    starred: true,
                    ..BackendCapabilities::none()
                },
                ..Status::default()
            })),
            None,
        );
        assert!(!ui.login_open);
        assert_eq!(ui.page, Page::Radio);
        assert_eq!(ui.last_provider.as_deref(), Some("radio"));
        assert!(ui.home.newest.is_empty());
        assert!(!ui.home_loaded);
        assert!(ui.albums.is_empty());
        assert!(!ui.albums_more);
        assert!(!ui.albums_loaded);
        assert!(!ui.albums_loading);
        assert!(ui.artists.is_empty());
        assert!(ui.playlists.is_empty());
        assert!(ui.album_detail.is_none());
        assert_eq!(ui.scroll_y, 0.0);

        let actions = ui.take_actions();
        assert!(actions.contains(&UiAction::FetchProviders));
        assert!(actions.contains(&UiAction::FetchQueue));
        assert!(actions.contains(&UiAction::FetchStations));
        assert!(!actions.contains(&UiAction::FetchHome { source: None }));

        let (toast_tag, toast_detail, _) = ui.toast.as_ref().expect("SRC toast");
        assert_eq!(toast_tag, "SRC");
        assert_eq!(toast_detail, "Radio Browser");
    }

    #[test]
    fn command_palette_backend_commands_instant_switch_and_preselect_modal() {
        let mut ui = UiState::new(ThemeKind::Espresso, 1280, 800, 1.0);
        ui.connected = true;
        ui.handle_response(
            Response::UiProviders {
                providers: tier1_providers(),
                active: Some("subsonic".to_owned()),
                profiles: Vec::new(),
                active_profile: None,
                browsers: Vec::new(),
                omni_mode: false,
                omni_excluded: Vec::new(),
            },
            None,
        );
        let _ = ui.take_actions();

        // `:backend radio` triggers instant zero-click connect for AuthKind::None.
        ui.palette_open = true;
        ui.palette_query = ":backend radio".to_owned();
        let entries = ui.build_palette_entries();
        assert_eq!(entries.first().map(|e| e.label.as_str()), Some(":backend radio"));
        ui.execute_palette_item(0);
        assert!(!ui.palette_open);
        assert!(!ui.login_open);
        assert_eq!(ui.selected_provider_id(), Some("radio"));
        assert_eq!(
            ui.take_actions(),
            vec![UiAction::Login {
                provider: Some("radio".to_owned()),
                url: String::new(),
                paths: Vec::new(),
                username: String::new(),
                password: String::new(),
                browser: None,
                remember: true,
            }]
        );
        assert!(ui.toast.is_some());
        ui.login_submitting = false;

        // `:backend local` opens login modal pre-selected to Local Library.
        ui.palette_open = true;
        ui.palette_query = ":backend local".to_owned();
        let entries = ui.build_palette_entries();
        assert_eq!(entries.first().map(|e| e.label.as_str()), Some(":backend local"));
        ui.execute_palette_item(0);
        assert!(!ui.palette_open);
        assert!(ui.login_open);
        assert_eq!(ui.selected_provider_id(), Some("local"));
        assert_eq!(ui.selected_auth_kind(), AuthKind::LocalPath);
        assert_eq!(ui.login_field, 0);
        assert!(ui.take_actions().is_empty());

        // `:provider` opens login modal via `:backend / :provider`.
        ui.login_open = false;
        ui.palette_open = true;
        ui.palette_query = ":provider".to_owned();
        let entries = ui.build_palette_entries();
        assert_eq!(
            entries.first().map(|e| e.label.as_str()),
            Some(":backend / :provider")
        );
        ui.execute_palette_item(0);
        assert!(ui.login_open);
    }

    #[test]
    fn logged_in_switcher_stays_open_across_status_pushes_and_failed_switch_errors() {
        let mut ui = UiState::new(ThemeKind::Monolith, 1280, 800, 1.0);
        ui.connected = true;
        ui.handle_response(
            Response::UiProviders {
                providers: tier1_providers(),
                active: Some("subsonic".to_owned()),
                profiles: Vec::new(),
                active_profile: None,
                browsers: Vec::new(),
                omni_mode: false,
                omni_excluded: Vec::new(),
            },
            None,
        );
        ui.handle_response(
            Response::Status(Box::new(Status {
                authenticated: true,
                provider: Some("Subsonic".to_owned()),
                capabilities: BackendCapabilities::all(),
                ..Status::default()
            })),
            None,
        );
        assert_eq!(ui.active_provider_id.as_deref(), Some("subsonic"));
        assert_eq!(ui.last_provider.as_deref(), Some("subsonic"));
        let _ = ui.take_actions();

        // Click sidebar switcher button -> opens modal.
        let mut text = TextEngine::new();
        let mut dl = DrawList::new(8192);
        ui.build_draw_list(&mut text, &mut dl, None);
        let switcher_r = ui
            .hit_regions
            .iter()
            .find(|r| matches!(r.target, HitTarget::OpenLogin))
            .expect("sidebar backend switcher button")
            .rect;
        ui.handle_event(WaylandEvent::PointerButton {
            button: BTN_LEFT,
            pressed: true,
            x: switcher_r[0] + 10.0,
            y: switcher_r[1] + 10.0,
        });
        assert!(ui.login_open);
        assert_eq!(ui.selected_provider_id(), Some("subsonic"));

        // User picks Radio tab inside open modal.
        ui.build_draw_list(&mut text, &mut dl, None);
        let radio_tab = ui
            .hit_regions
            .iter()
            .find(|r| matches!(r.target, HitTarget::SelectProvider(4)))
            .expect("radio provider tab")
            .rect;
        ui.handle_event(WaylandEvent::PointerButton {
            button: BTN_LEFT,
            pressed: true,
            x: radio_tab[0] + 10.0,
            y: radio_tab[1] + 10.0,
        });
        assert_eq!(ui.selected_provider_id(), Some("radio"));

        // Periodic playback Status push for current backend MUST NOT close modal or reset tab.
        ui.handle_response(
            Response::Status(Box::new(Status {
                authenticated: true,
                provider: Some("Subsonic".to_owned()),
                position: 42.0,
                capabilities: BackendCapabilities::all(),
                ..Status::default()
            })),
            None,
        );
        assert!(ui.login_open);
        assert_eq!(ui.selected_provider_id(), Some("radio"));

        // User tries switching to Plex with a bad token: daemon publish() + Response::Error.
        ui.selected_provider = 3; // plex
        ui.login_url = "http://127.0.0.1:32400".to_owned();
        ui.login_pass = "bad-token".to_owned();
        ui.try_submit_login();
        assert!(ui.login_submitting);
        let _ = ui.take_actions();

        ui.handle_response(
            Response::Status(Box::new(Status {
                authenticated: true,
                provider: Some("Subsonic".to_owned()),
                position: 43.0,
                capabilities: BackendCapabilities::all(),
                ..Status::default()
            })),
            None,
        );
        assert!(ui.login_open);
        assert!(ui.login_submitting);
        assert_eq!(ui.selected_provider_id(), Some("plex"));

        ui.handle_response(
            Response::Error {
                message: "bad token".to_owned(),
            },
            None,
        );
        assert!(ui.login_open);
        assert!(!ui.login_submitting);
        assert_eq!(ui.login_error.as_deref(), Some("bad token"));
        assert_eq!(ui.selected_provider_id(), Some("plex"));

        // Live switch succeeding when Status arrives before Ok closes modal, clears password,
        // hydrates once, and subsequent Response::Ok does not double-hydrate.
        ui.selected_provider = 4; // radio
        ui.try_submit_login();
        assert!(ui.login_submitting);
        let _ = ui.take_actions();
        ui.handle_response(
            Response::Status(Box::new(Status {
                authenticated: true,
                provider: Some("Radio Browser".to_owned()),
                capabilities: BackendCapabilities {
                    radio: true,
                    search: true,
                    ..BackendCapabilities::none()
                },
                ..Status::default()
            })),
            None,
        );
        assert!(!ui.login_open);
        assert!(!ui.login_submitting);
        assert!(ui.login_pass.is_empty());
        assert_eq!(ui.active_provider_id.as_deref(), Some("radio"));
        let status_actions = ui.take_actions();
        assert!(status_actions.contains(&UiAction::FetchProviders));
        assert!(status_actions.contains(&UiAction::FetchStations));

        ui.handle_response(Response::Ok { message: None }, None);
        assert!(ui.take_actions().is_empty());
    }

    #[test]
    fn same_provider_relogin_and_backdrop_dismiss_preserve_auth_and_refresh_caches() {
        let mut ui = UiState::new(ThemeKind::Atelier, 1280, 800, 1.0);
        ui.connected = true;
        ui.handle_response(
            Response::UiProviders {
                providers: tier1_providers(),
                active: Some("subsonic".to_owned()),
                profiles: Vec::new(),
                active_profile: None,
                browsers: Vec::new(),
                omni_mode: false,
                omni_excluded: Vec::new(),
            },
            None,
        );
        ui.handle_response(
            Response::Status(Box::new(Status {
                authenticated: true,
                provider: Some("Subsonic".to_owned()),
                capabilities: BackendCapabilities::all(),
                ..Status::default()
            })),
            None,
        );

        let sample_album = Album {
            id: "al-1".to_owned(),
            name: "Geogaddi".to_owned(),
            artist: "Boards of Canada".to_owned(),
            ..Album::default()
        };
        ui.home = Home {
            newest: vec![sample_album.clone()],
            ..Home::default()
        };
        ui.home_loaded = true;
        ui.albums = vec![sample_album];
        ui.albums_loaded = true;

        // Open switcher -> clicking empty card surface keeps modal open; clicking backdrop closes.
        let mut text = TextEngine::new();
        let mut dl = DrawList::new(8192);
        ui.build_draw_list(&mut text, &mut dl, None);
        let switcher_r = ui
            .hit_regions
            .iter()
            .find(|r| matches!(r.target, HitTarget::OpenLogin))
            .expect("sidebar switcher button")
            .rect;
        ui.handle_event(WaylandEvent::PointerButton {
            button: BTN_LEFT,
            pressed: true,
            x: switcher_r[0] + 10.0,
            y: switcher_r[1] + 10.0,
        });
        assert!(ui.login_open);

        ui.build_draw_list(&mut text, &mut dl, None);
        let card_r = ui
            .hit_regions
            .iter()
            .find(|r| matches!(r.target, HitTarget::LoginCard))
            .expect("login card hit region")
            .rect;
        // Click top-left padding inside modal card (not on close/tab/field) -> stays open.
        ui.handle_event(WaylandEvent::PointerButton {
            button: BTN_LEFT,
            pressed: true,
            x: card_r[0] + 6.0,
            y: card_r[1] + 6.0,
        });
        assert!(ui.login_open);

        // Click dimmed backdrop outside card -> closes without losing authenticated state.
        ui.handle_event(WaylandEvent::PointerButton {
            button: BTN_LEFT,
            pressed: true,
            x: 8.0,
            y: 8.0,
        });
        assert!(!ui.login_open);
        assert!(ui.status.authenticated);

        // Open again and close via HitTarget::CloseLogin button -> closes without losing auth.
        ui.open_login_modal();
        assert!(ui.login_open);
        ui.build_draw_list(&mut text, &mut dl, None);
        let close_r = ui
            .hit_regions
            .iter()
            .find(|r| matches!(r.target, HitTarget::CloseLogin))
            .expect("close login button")
            .rect;
        ui.handle_event(WaylandEvent::PointerButton {
            button: BTN_LEFT,
            pressed: true,
            x: close_r[0] + close_r[2] * 0.5,
            y: close_r[1] + close_r[3] * 0.5,
        });
        assert!(!ui.login_open);
        assert!(ui.status.authenticated);

        // Re-login on same provider ("subsonic"): Status publish keeps modal open until Ok,
        // then Response::Ok closes modal, clears login_pass, clears library caches, and hydrates.
        ui.open_login_modal();
        ui.login_url = "https://navidrome.example".to_owned();
        ui.login_user = "alice".to_owned();
        ui.login_pass = "new-secret".to_owned();
        ui.try_submit_login();
        assert!(ui.login_submitting);
        let _ = ui.take_actions();

        ui.handle_response(
            Response::Status(Box::new(Status {
                authenticated: true,
                provider: Some("Subsonic".to_owned()),
                capabilities: BackendCapabilities::all(),
                ..Status::default()
            })),
            None,
        );
        assert!(ui.login_open);
        assert!(ui.login_submitting);

        ui.handle_response(Response::Ok { message: None }, None);
        assert!(!ui.login_open);
        assert!(!ui.login_submitting);
        assert!(ui.login_pass.is_empty());
        assert!(ui.home.newest.is_empty());
        assert!(!ui.home_loaded);
        assert!(ui.albums.is_empty());
        assert!(!ui.albums_loaded);
        let actions = ui.take_actions();
        assert!(actions.contains(&UiAction::FetchProviders));
        assert!(actions.contains(&UiAction::FetchHome { source: None }));
        assert!(actions.contains(&UiAction::FetchQueue));
        assert!(actions.contains(&UiAction::FetchPlaylists));
    }

    #[test]
    fn always_visible_sidebar_switcher_and_display_name_provider_matching() {
        let mut ui = UiState::new(ThemeKind::Espresso, 1280, 800, 1.0);
        ui.connected = true;
        // Simulate older daemon: authenticated=true, status.provider=None, providers empty.
        ui.handle_response(
            Response::Status(Box::new(Status {
                authenticated: true,
                provider: None,
                capabilities: BackendCapabilities::all(),
                ..Status::default()
            })),
            None,
        );
        assert!(ui.providers.is_empty());
        assert!(ui.active_provider_name().is_none());
        let _ = ui.take_actions();

        // Sidebar still renders HitTarget::OpenLogin button with Pointer cursor.
        let mut text = TextEngine::new();
        let mut dl = DrawList::new(8192);
        ui.build_draw_list(&mut text, &mut dl, None);
        let switcher_r = ui
            .hit_regions
            .iter()
            .find(|r| matches!(r.target, HitTarget::OpenLogin))
            .expect("always-visible sidebar backend switcher")
            .rect;
        ui.mouse_x = switcher_r[0] + 10.0;
        ui.mouse_y = switcher_r[1] + 10.0;
        assert_eq!(ui.cursor_shape(), CursorShape::Pointer);

        // Clicking it opens modal and queues UiAction::FetchProviders since providers is empty.
        ui.handle_event(WaylandEvent::PointerButton {
            button: BTN_LEFT,
            pressed: true,
            x: switcher_r[0] + 10.0,
            y: switcher_r[1] + 10.0,
        });
        assert!(ui.login_open);
        assert!(ui.take_actions().contains(&UiAction::FetchProviders));

        // Legacy-daemon hint modal renders cleanly while providers is empty.
        ui.build_draw_list(&mut text, &mut dl, None);

        // Once providers arrive, Status display names ("Local Library", "Subsonic") resolve
        // to canonical provider IDs ("local", "subsonic").
        ui.login_open = false;
        ui.handle_response(
            Response::UiProviders {
                providers: tier1_providers(),
                active: None,
                profiles: Vec::new(),
                active_profile: None,
                browsers: Vec::new(),
                omni_mode: false,
                omni_excluded: Vec::new(),
            },
            None,
        );
        ui.handle_response(
            Response::Status(Box::new(Status {
                authenticated: true,
                provider: Some("Local Library".to_owned()),
                capabilities: BackendCapabilities::all(),
                ..Status::default()
            })),
            None,
        );
        assert_eq!(ui.active_provider_id.as_deref(), Some("local"));
        assert_eq!(ui.selected_provider_id(), Some("local"));
        assert_eq!(ui.active_provider_name(), Some("Local Library"));
        assert_eq!(ui.last_provider.as_deref(), Some("local"));

        ui.handle_response(
            Response::Status(Box::new(Status {
                authenticated: true,
                provider: Some("Subsonic".to_owned()),
                capabilities: BackendCapabilities::all(),
                ..Status::default()
            })),
            None,
        );
        assert_eq!(ui.active_provider_id.as_deref(), Some("subsonic"));
        assert_eq!(ui.selected_provider_id(), Some("subsonic"));
        assert_eq!(ui.active_provider_name(), Some("Subsonic / Navidrome"));
    }

    #[test]
    fn modal_layers_suppress_background_hover_and_preserve_active_modal_hover() {
        let mut ui = UiState::new(ThemeKind::Monolith, 1280, 800, 1.0);
        ui.connected = true;
        ui.status.authenticated = true;
        ui.status.state = PlayState::Playing;
        ui.status.duration = 240;
        ui.display_position = 60.0;
        ui.status.song = Some(Song {
            id: "s-play".to_owned(),
            title: "Playing Track".to_owned(),
            artist: "Boards of Canada".to_owned(),
            duration: 240,
            ..Song::default()
        });
        ui.providers = tier1_providers();
        ui.albums_loaded = true;
        ui.albums = vec![Album {
            id: "al-iso".to_owned(),
            name: "Geogaddi".to_owned(),
            artist: "Boards of Canada".to_owned(),
            ..Album::default()
        }];
        ui.starred_loaded = true;
        ui.starred = vec![Song {
            id: "s-star".to_owned(),
            title: "Music Is Math".to_owned(),
            artist: "Boards of Canada".to_owned(),
            duration: 321,
            ..Song::default()
        }];

        let mut text = TextEngine::new();
        let mut dl = DrawList::new(8192);
        let t0 = Instant::now() + Duration::from_millis(400);
        let pal = ui.palette();
        let hov_u32 = to_u32(pal.hov);

        let has_hov_rect_at = |dl: &DrawList, rect: [f32; 4]| {
            dl.prims.iter().any(|p| {
                ((p.rbk >> 16) & 0xFF) == vellum::prim::KIND_RECT
                    && p.color0 == hov_u32
                    && (p.rect[0] - rect[0]).abs() < 1.0
                    && (p.rect[1] - rect[1]).abs() < 1.0
                    && (p.rect[2] - rect[2]).abs() < 1.0
                    && (p.rect[3] - rect[3]).abs() < 1.0
            })
        };

        // 1. Sidebar nav button + Album card + Playbar scrub bar on Page::Albums
        ui.page = Page::Albums;
        ui.build_draw_list_at(&mut text, &mut dl, None, t0);
        let nav_r = ui
            .hit_regions
            .iter()
            .find(|r| matches!(r.target, HitTarget::Nav(1)))
            .expect("sidebar Artists nav button")
            .rect;
        let card_r = ui
            .hit_regions
            .iter()
            .find(|r| matches!(&r.target, HitTarget::OpenAlbum(id) if id == "al-iso"))
            .expect("album card hit region")
            .rect;
        let scrub_r = ui.scrub_rect;
        let has_scrub_chip = |dl: &DrawList| {
            dl.prims.iter().any(|p| {
                ((p.rbk >> 16) & 0xFF) == vellum::prim::KIND_RECT
                    && p.border > 0
                    && p.color0 == to_u32(pal.bg)
                    && p.color1 == to_u32(pal.acc)
                    && (p.rect[1] - (scrub_r[1] - 24.0)).abs() < 1.5
                    && p.rect[0] >= scrub_r[0] - 1.0
                    && p.rect[0] + p.rect[2] <= scrub_r[0] + scrub_r[2] + 1.0
            })
        };

        // 1a. Sidebar button hover works on Base, suppressed under LoginModal & CommandPalette.
        ui.mouse_x = nav_r[0] + nav_r[2] * 0.5;
        ui.mouse_y = nav_r[1] + nav_r[3] * 0.5;
        ui.build_draw_list_at(&mut text, &mut dl, None, t0);
        assert!(has_hov_rect_at(&dl, nav_r), "sidebar nav should hover on Base");

        for open_login in [true, false] {
            ui.login_open = open_login;
            ui.palette_open = !open_login;
            ui.render_layer = InputLayer::Base;
            assert!(ui.layer_pointer().is_none());
            ui.build_draw_list_at(&mut text, &mut dl, None, t0);
            assert!(
                !has_hov_rect_at(&dl, nav_r),
                "sidebar nav hover leaked through modal (login_open={open_login})"
            );
            assert_eq!(ui.cursor_shape(), CursorShape::Default);
        }
        ui.login_open = false;
        ui.palette_open = false;

        // 1b. Album card hover play overlay appears on Base, suppressed under both modals.
        ui.mouse_x = card_r[0] + card_r[2] * 0.5;
        ui.mouse_y = card_r[1] + card_r[3] * 0.5;
        ui.build_draw_list_at(&mut text, &mut dl, None, t0);
        assert!(
            ui.hit_regions
                .iter()
                .any(|r| matches!(&r.target, HitTarget::PlayAlbum { id, .. } if id == "al-iso")),
            "album card play overlay should appear on Base hover"
        );
        for open_login in [true, false] {
            ui.login_open = open_login;
            ui.palette_open = !open_login;
            ui.build_draw_list_at(&mut text, &mut dl, None, t0);
            assert!(
                !ui.hit_regions
                    .iter()
                    .any(|r| matches!(&r.target, HitTarget::PlayAlbum { .. })),
                "album card hover play overlay leaked through modal (login_open={open_login})"
            );
        }
        ui.login_open = false;
        ui.palette_open = false;

        // 1c. Playbar scrub bar [MM:SS] chip appears on Base, suppressed under both modals.
        ui.mouse_x = scrub_r[0] + scrub_r[2] * 0.6;
        ui.mouse_y = scrub_r[1] + scrub_r[3] * 0.5;
        ui.build_draw_list_at(&mut text, &mut dl, None, t0);
        assert!(has_scrub_chip(&dl), "playbar scrub chip should draw on Base hover");
        for open_login in [true, false] {
            ui.login_open = open_login;
            ui.palette_open = !open_login;
            ui.build_draw_list_at(&mut text, &mut dl, None, t0);
            assert!(
                !has_scrub_chip(&dl),
                "playbar scrub chip leaked through modal (login_open={open_login})"
            );
        }
        ui.login_open = false;
        ui.palette_open = false;

        // 2. Song row hover enqueue buttons on Page::Starred appear on Base, suppressed under modals.
        ui.page = Page::Starred;
        ui.mouse_x = -1.0;
        ui.mouse_y = -1.0;
        ui.build_draw_list_at(&mut text, &mut dl, None, t0);
        let row_r = ui
            .hit_regions
            .iter()
            .rev()
            .find(|r| matches!(r.target, HitTarget::PlayStarred { start: 0, shuffle: false }))
            .expect("starred song row")
            .rect;
        ui.mouse_x = row_r[0] + 100.0;
        ui.mouse_y = row_r[1] + row_r[3] * 0.5;
        ui.build_draw_list_at(&mut text, &mut dl, None, t0);
        assert!(
            ui.hit_regions
                .iter()
                .any(|r| matches!(&r.target, HitTarget::EnqueueSong { song, .. } if song.id == "s-star")),
            "song row hover enqueue controls should appear on Base"
        );
        for open_login in [true, false] {
            ui.login_open = open_login;
            ui.palette_open = !open_login;
            ui.build_draw_list_at(&mut text, &mut dl, None, t0);
            assert!(
                !ui.hit_regions
                    .iter()
                    .any(|r| matches!(r.target, HitTarget::EnqueueSong { .. })),
                "song row hover enqueue controls leaked through modal (login_open={open_login})"
            );
        }

        // 3. Active modal controls DO hover and respond normally!
        // 3a. LoginModal Close button
        ui.login_open = true;
        ui.palette_open = false;
        ui.build_draw_list_at(&mut text, &mut dl, None, t0);
        let close_r = ui
            .hit_regions
            .iter()
            .find(|r| r.layer == InputLayer::LoginModal && matches!(r.target, HitTarget::CloseLogin))
            .expect("login close button")
            .rect;
        ui.mouse_x = close_r[0] + close_r[2] * 0.5;
        ui.mouse_y = close_r[1] + close_r[3] * 0.5;
        ui.build_draw_list_at(&mut text, &mut dl, None, t0);
        assert!(has_hov_rect_at(&dl, close_r), "LoginModal close button should hover");
        assert_eq!(ui.cursor_shape(), CursorShape::Pointer);
        ui.handle_event(WaylandEvent::PointerButton {
            button: BTN_LEFT,
            pressed: true,
            x: ui.mouse_x,
            y: ui.mouse_y,
        });
        assert!(!ui.login_open);

        // 3b. CommandPalette non-selected item row
        ui.open_palette("");
        ui.build_draw_list_at(&mut text, &mut dl, None, t0);
        let item_r = ui
            .hit_regions
            .iter()
            .find(|r| {
                r.layer == InputLayer::CommandPalette && matches!(r.target, HitTarget::PaletteItem(1))
            })
            .expect("second command palette item")
            .rect;
        ui.mouse_x = item_r[0] + item_r[2] * 0.5;
        ui.mouse_y = item_r[1] + item_r[3] * 0.5;
        ui.build_draw_list_at(&mut text, &mut dl, None, t0);
        assert!(has_hov_rect_at(&dl, item_r), "CommandPalette row should hover");
        assert_eq!(ui.cursor_shape(), CursorShape::Pointer);
        ui.handle_event(WaylandEvent::PointerButton {
            button: BTN_LEFT,
            pressed: true,
            x: ui.mouse_x,
            y: ui.mouse_y,
        });
        assert!(!ui.palette_open);
    }

    #[test]
    fn same_frame_stale_hit_regions_are_isolated_across_layers() {
        let mut ui = UiState::new(ThemeKind::Atelier, 1280, 800, 1.0);
        ui.connected = true;
        ui.status.authenticated = true;
        ui.page = Page::Home;

        let mut text = TextEngine::new();
        let mut dl = DrawList::new(8192);
        ui.build_draw_list(&mut text, &mut dl, None);
        let _ = ui.take_actions();

        let nav_r = ui
            .hit_regions
            .iter()
            .find(|r| r.layer == InputLayer::Base && matches!(r.target, HitTarget::Nav(1)))
            .expect("Base sidebar Artists nav button")
            .rect;
        let cx = nav_r[0] + nav_r[2] * 0.5;
        let cy = nav_r[1] + nav_r[3] * 0.5;
        ui.mouse_x = cx;
        ui.mouse_y = cy;
        assert!(matches!(ui.hit_at(cx, cy), Some(HitTarget::Nav(1))));
        assert_eq!(ui.cursor_shape(), CursorShape::Pointer);

        // Open LoginModal WITHOUT re-rendering (hit_regions still only contains Base targets).
        ui.open_login_modal();
        let _ = ui.take_actions();
        assert_eq!(ui.active_layer(), InputLayer::LoginModal);
        assert!(ui.hit_at(cx, cy).is_none());
        assert_eq!(ui.cursor_shape(), CursorShape::Default);
        ui.handle_event(WaylandEvent::PointerButton {
            button: BTN_LEFT,
            pressed: true,
            x: cx,
            y: cy,
        });
        assert_eq!(ui.page, Page::Home);
        assert!(ui.take_actions().is_empty());

        // Close LoginModal and open CommandPalette via Ctrl+K WITHOUT re-rendering yet.
        ui.login_open = false;
        ui.handle_event(WaylandEvent::Key {
            keycode: KEY_K,
            pressed: true,
            modifiers: Modifiers {
                ctrl: true,
                ..Modifiers::default()
            },
            text: Some('k'),
        });
        assert_eq!(ui.active_layer(), InputLayer::CommandPalette);
        assert!(ui.hit_at(cx, cy).is_none());
        assert_eq!(ui.cursor_shape(), CursorShape::Default);
        ui.handle_event(WaylandEvent::PointerButton {
            button: BTN_LEFT,
            pressed: true,
            x: cx,
            y: cy,
        });
        assert_eq!(ui.page, Page::Home);
        assert!(ui.take_actions().is_empty());
    }

    #[test]
    fn opening_modal_cancels_active_drag_and_blocks_seek_or_scroll_commit() {
        let mut ui = UiState::new(ThemeKind::Espresso, 1280, 800, 1.0);
        ui.connected = true;
        ui.status.authenticated = true;
        ui.status.duration = 200;
        ui.display_position = 40.0;
        ui.page = Page::Albums;
        ui.albums_loaded = true;
        ui.albums = (0..40)
            .map(|i| Album {
                id: format!("al-{i}"),
                name: format!("Album {i}"),
                artist: "Artist".to_owned(),
                ..Album::default()
            })
            .collect();

        let mut text = TextEngine::new();
        let mut dl = DrawList::new(8192);
        ui.build_draw_list(&mut text, &mut dl, None);
        assert!(ui.max_scroll_y > 0.0);
        let scrub_r = ui.scrub_rect;
        let sb_rect = ui.main_scrollbar.expect("main scrollbar").hit_rect;

        // 1. Start playbar scrub drag, then open CommandPalette via Ctrl+K.
        ui.handle_event(WaylandEvent::PointerButton {
            button: BTN_LEFT,
            pressed: true,
            x: scrub_r[0] + scrub_r[2] * 0.25,
            y: scrub_r[1] + scrub_r[3] * 0.5,
        });
        assert_eq!(ui.drag_mode, DragMode::Scrub);
        assert_eq!(ui.cursor_shape(), CursorShape::Grabbing);
        let _ = ui.take_actions();
        let pos_before_modal = ui.display_position;

        ui.handle_event(WaylandEvent::Key {
            keycode: KEY_K,
            pressed: true,
            modifiers: Modifiers {
                ctrl: true,
                ..Modifiers::default()
            },
            text: Some('k'),
        });
        assert!(ui.palette_open);
        assert_eq!(ui.drag_mode, DragMode::None);
        assert_eq!(ui.cursor_shape(), CursorShape::Default);

        // Moving and releasing pointer while palette is open must not seek.
        ui.handle_event(WaylandEvent::PointerMove {
            x: scrub_r[0] + scrub_r[2] * 0.85,
            y: scrub_r[1] + scrub_r[3] * 0.5,
        });
        ui.handle_event(WaylandEvent::PointerButton {
            button: BTN_LEFT,
            pressed: false,
            x: scrub_r[0] + scrub_r[2] * 0.85,
            y: scrub_r[1] + scrub_r[3] * 0.5,
        });
        assert!(ui.take_actions().is_empty());
        assert!((ui.display_position - pos_before_modal).abs() < 0.01);

        // 2. Start main scrollbar drag, then open LoginModal via open_login_modal().
        ui.palette_open = false;
        ui.build_draw_list(&mut text, &mut dl, None);
        ui.handle_event(WaylandEvent::PointerButton {
            button: BTN_LEFT,
            pressed: true,
            x: sb_rect[0] + sb_rect[2] * 0.5,
            y: sb_rect[1] + 10.0,
        });
        assert!(matches!(ui.drag_mode, DragMode::MainScrollbar { .. }));
        assert_eq!(ui.cursor_shape(), CursorShape::Grabbing);
        let scroll_before = ui.scroll_y;

        ui.open_login_modal();
        assert_eq!(ui.drag_mode, DragMode::None);
        assert_eq!(ui.cursor_shape(), CursorShape::Default);
        ui.handle_event(WaylandEvent::PointerMove {
            x: sb_rect[0] + sb_rect[2] * 0.5,
            y: sb_rect[1] + sb_rect[3] * 0.8,
        });
        ui.handle_event(WaylandEvent::PointerScroll { dx: 0.0, dy: 40.0 });
        ui.handle_event(WaylandEvent::PointerButton {
            button: BTN_LEFT,
            pressed: false,
            x: sb_rect[0] + sb_rect[2] * 0.5,
            y: sb_rect[1] + sb_rect[3] * 0.8,
        });
        assert!((ui.scroll_y - scroll_before).abs() < 0.01);

        // 3. Auto-opening LoginModal from unauthenticated Response::Status cancels active scrub drag.
        ui.login_open = false;
        ui.login_dismissed = false;
        ui.build_draw_list(&mut text, &mut dl, None);
        ui.handle_event(WaylandEvent::PointerButton {
            button: BTN_LEFT,
            pressed: true,
            x: scrub_r[0] + scrub_r[2] * 0.5,
            y: scrub_r[1] + scrub_r[3] * 0.5,
        });
        assert_eq!(ui.drag_mode, DragMode::Scrub);
        let _ = ui.take_actions();

        ui.handle_response(
            Response::Status(Box::new(Status {
                authenticated: false,
                duration: 200,
                ..Status::default()
            })),
            None,
        );
        assert!(ui.login_open);
        assert_eq!(ui.drag_mode, DragMode::None);
        ui.handle_event(WaylandEvent::PointerLeave);
        assert!(
            !ui.take_actions()
                .iter()
                .any(|a| matches!(a, UiAction::Seek(_)))
        );
    }

    #[test]
    fn local_path_multi_directory_add_remove_and_submit() {
        let mut ui = UiState::new(ThemeKind::Atelier, 1280, 800, 1.0);
        ui.connected = true;
        ui.handle_response(
            Response::UiProviders {
                providers: tier1_providers(),
                active: Some("local".to_owned()),
                profiles: Vec::new(),
                active_profile: None,
                browsers: Vec::new(),
                omni_mode: false,
                omni_excluded: Vec::new(),
            },
            None,
        );
        ui.open_login_modal();
        assert_eq!(ui.selected_auth_kind(), AuthKind::LocalPath);
        let _ = ui.take_actions();

        let mut text = TextEngine::new();
        let mut dl = DrawList::new(8192);
        ui.build_draw_list(&mut text, &mut dl, None);

        // Locate `+ Add` and `Browse...` hit targets on LoginModal.
        let add_r = ui
            .hit_regions
            .iter()
            .find(|r| r.layer == InputLayer::LoginModal && matches!(r.target, HitTarget::AddLocalPath))
            .expect("+ Add button")
            .rect;
        assert!(ui.hit_regions.iter().any(|r| {
            r.layer == InputLayer::LoginModal && matches!(r.target, HitTarget::OpenDirPicker)
        }));

        // Clicking `+ Add` with empty input shows inline error.
        ui.handle_event(WaylandEvent::PointerButton {
            button: BTN_LEFT,
            pressed: true,
            x: add_r[0] + add_r[2] * 0.5,
            y: add_r[1] + add_r[3] * 0.5,
        });
        assert!(ui.login_error.is_some());
        assert!(ui.login_paths.is_empty());

        // Single typed path without clicking `+ Add` still submits cleanly on Enter.
        ui.paste_login_text("~/Music/");
        ui.handle_event(WaylandEvent::Key {
            keycode: KEY_ENTER,
            pressed: true,
            modifiers: Modifiers::default(),
            text: None,
        });
        assert_eq!(
            ui.take_actions(),
            vec![UiAction::Login {
                provider: Some("local".to_owned()),
                url: "~/Music".to_owned(),
                paths: vec!["~/Music".to_owned()],
                username: String::new(),
                password: String::new(),
                browser: None,
                remember: true,
            }]
        );
        ui.login_submitting = false;

        // Add multiple folders via `+ Add` (including trailing slash dedup).
        ui.login_url = "~/Music/".to_owned();
        ui.handle_event(WaylandEvent::PointerButton {
            button: BTN_LEFT,
            pressed: true,
            x: add_r[0] + add_r[2] * 0.5,
            y: add_r[1] + add_r[3] * 0.5,
        });
        assert_eq!(ui.login_paths, vec!["~/Music"]);
        assert!(ui.login_url.is_empty());

        ui.login_url = "/mnt/nas/flac/".to_owned();
        ui.handle_event(WaylandEvent::PointerButton {
            button: BTN_LEFT,
            pressed: true,
            x: add_r[0] + add_r[2] * 0.5,
            y: add_r[1] + add_r[3] * 0.5,
        });
        ui.login_url = "/mnt/nas/flac".to_owned();
        ui.handle_event(WaylandEvent::PointerButton {
            button: BTN_LEFT,
            pressed: true,
            x: add_r[0] + add_r[2] * 0.5,
            y: add_r[1] + add_r[3] * 0.5,
        });
        ui.login_url = "/media/vinyl".to_owned();
        ui.handle_event(WaylandEvent::PointerButton {
            button: BTN_LEFT,
            pressed: true,
            x: add_r[0] + add_r[2] * 0.5,
            y: add_r[1] + add_r[3] * 0.5,
        });
        assert_eq!(
            ui.login_paths,
            vec!["~/Music", "/mnt/nas/flac", "/media/vinyl"]
        );

        // Render list and remove middle folder (`/mnt/nas/flac`) via its `×` button.
        ui.build_draw_list(&mut text, &mut dl, None);
        let rem1_r = ui
            .hit_regions
            .iter()
            .find(|r| {
                r.layer == InputLayer::LoginModal && matches!(r.target, HitTarget::RemoveLocalPath(1))
            })
            .expect("remove button for index 1")
            .rect;
        ui.handle_event(WaylandEvent::PointerButton {
            button: BTN_LEFT,
            pressed: true,
            x: rem1_r[0] + rem1_r[2] * 0.5,
            y: rem1_r[1] + rem1_r[3] * 0.5,
        });
        assert_eq!(ui.login_paths, vec!["~/Music", "/media/vinyl"]);

        // Typing one more path in input + submitting combines login_paths + login_url!
        ui.login_url = "/srv/ambient".to_owned();
        ui.build_draw_list(&mut text, &mut dl, None);
        let submit_r = ui
            .hit_regions
            .iter()
            .find(|r| r.layer == InputLayer::LoginModal && matches!(r.target, HitTarget::SubmitLogin))
            .expect("submit button")
            .rect;
        ui.handle_event(WaylandEvent::PointerButton {
            button: BTN_LEFT,
            pressed: true,
            x: submit_r[0] + submit_r[2] * 0.5,
            y: submit_r[1] + submit_r[3] * 0.5,
        });
        assert_eq!(
            ui.take_actions(),
            vec![UiAction::Login {
                provider: Some("local".to_owned()),
                url: "~/Music".to_owned(),
                paths: vec![
                    "~/Music".to_owned(),
                    "/media/vinyl".to_owned(),
                    "/srv/ambient".to_owned(),
                ],
                username: String::new(),
                password: String::new(),
                browser: None,
                remember: true,
            }]
        );
    }

    #[test]
    fn dir_picker_layer_isolation_navigation_and_multi_select() {
        let root = std::env::temp_dir().join(format!(
            "velplay-dir-picker-test-{}-{}",
            std::process::id(),
            Instant::now().elapsed().as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let alpha = root.join("Alpha");
        let beta = root.join("beta");
        let nested = alpha.join("Lossless");
        let hidden = root.join(".secret");
        std::fs::create_dir_all(&nested).unwrap();
        std::fs::create_dir_all(&beta).unwrap();
        std::fs::create_dir_all(&hidden).unwrap();
        std::fs::write(alpha.join("track.flac"), b"fake").unwrap();

        let mut ui = UiState::new(ThemeKind::Espresso, 1280, 800, 1.0);
        ui.connected = true;
        ui.status.authenticated = true;
        ui.handle_response(
            Response::UiProviders {
                providers: tier1_providers(),
                active: Some("local".to_owned()),
                profiles: Vec::new(),
                active_profile: None,
                browsers: Vec::new(),
                omni_mode: false,
                omni_excluded: Vec::new(),
            },
            None,
        );
        ui.open_login_modal();
        ui.login_url = root.to_string_lossy().into_owned();

        let mut text = TextEngine::new();
        let mut dl = DrawList::new(16384);
        let pal = ui.palette();
        let hov_u32 = to_u32(pal.hov);
        let t0 = Instant::now();
        ui.build_draw_list_at(&mut text, &mut dl, None, t0);

        let nav_r = ui
            .hit_regions
            .iter()
            .find(|r| r.layer == InputLayer::Base && matches!(r.target, HitTarget::Nav(1)))
            .expect("Base nav button")
            .rect;
        let login_close_r = ui
            .hit_regions
            .iter()
            .find(|r| r.layer == InputLayer::LoginModal && matches!(r.target, HitTarget::CloseLogin))
            .expect("LoginModal close button")
            .rect;
        let browse_r = ui
            .hit_regions
            .iter()
            .find(|r| r.layer == InputLayer::LoginModal && matches!(r.target, HitTarget::OpenDirPicker))
            .expect("Browse button")
            .rect;

        // Open DirPicker by clicking `Browse...`.
        ui.handle_event(WaylandEvent::PointerButton {
            button: BTN_LEFT,
            pressed: true,
            x: browse_r[0] + browse_r[2] * 0.5,
            y: browse_r[1] + browse_r[3] * 0.5,
        });
        assert!(ui.dir_picker_open);
        assert_eq!(ui.active_layer(), InputLayer::DirPicker);
        assert_eq!(ui.dir_picker_cwd, root);
        // Sorted case-insensitively, hidden excluded by default.
        let names: Vec<&str> = ui.dir_picker_entries.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, vec!["Alpha", "beta"]);
        assert!(ui.dir_picker_entries[0].has_audio);
        assert!(!ui.dir_picker_entries[1].has_audio);

        // Hover on BOTH Base (nav_r) and LoginModal (login_close_r) is suppressed under DirPicker!
        let has_hov_rect_at = |dl: &DrawList, rect: [f32; 4]| {
            dl.prims.iter().any(|p| {
                ((p.rbk >> 16) & 0xFF) == vellum::prim::KIND_RECT
                    && p.color0 == hov_u32
                    && (p.rect[0] - rect[0]).abs() < 1.5
                    && (p.rect[1] - rect[1]).abs() < 1.5
                    && (p.rect[2] - rect[2]).abs() < 1.5
                    && (p.rect[3] - rect[3]).abs() < 1.5
            })
        };
        for target_r in [nav_r, login_close_r] {
            ui.mouse_x = target_r[0] + target_r[2] * 0.5;
            ui.mouse_y = target_r[1] + target_r[3] * 0.5;
            ui.build_draw_list_at(&mut text, &mut dl, None, t0);
            assert!(
                !has_hov_rect_at(&dl, target_r),
                "hover leaked through DirPicker to underlying layer"
            );
        }

        // Toggle `Alpha` via its `+ Add` pill (`DirPickerTogglePath(0)`).
        ui.mouse_x = -1.0;
        ui.mouse_y = -1.0;
        ui.build_draw_list_at(&mut text, &mut dl, None, t0);
        let toggle0_r = ui
            .hit_regions
            .iter()
            .find(|r| {
                r.layer == InputLayer::DirPicker && matches!(r.target, HitTarget::DirPickerTogglePath(0))
            })
            .expect("DirPickerTogglePath(0)")
            .rect;
        ui.handle_event(WaylandEvent::PointerButton {
            button: BTN_LEFT,
            pressed: true,
            x: toggle0_r[0] + toggle0_r[2] * 0.5,
            y: toggle0_r[1] + toggle0_r[3] * 0.5,
        });
        assert!(ui.dir_picker_open, "toggling a folder must keep DirPicker open");
        assert_eq!(ui.login_paths, vec![alpha.to_string_lossy().into_owned()]);

        // Navigate into `Alpha` via `DirPickerEnter(0)`.
        let enter0_r = ui
            .hit_regions
            .iter()
            .find(|r| r.layer == InputLayer::DirPicker && matches!(r.target, HitTarget::DirPickerEnter(0)))
            .expect("DirPickerEnter(0)")
            .rect;
        ui.handle_event(WaylandEvent::PointerButton {
            button: BTN_LEFT,
            pressed: true,
            x: enter0_r[0] + enter0_r[2] * 0.5,
            y: enter0_r[1] + enter0_r[3] * 0.5,
        });
        assert_eq!(ui.dir_picker_cwd, alpha);
        assert_eq!(
            ui.dir_picker_entries.iter().map(|e| e.name.as_str()).collect::<Vec<_>>(),
            vec!["Lossless"]
        );

        // Keyboard Space toggles selected child (`Lossless`), Enter descends, AddCurrent toggles cwd.
        ui.handle_event(WaylandEvent::Key {
            keycode: KEY_SPACE,
            pressed: true,
            modifiers: Modifiers::default(),
            text: Some(' '),
        });
        assert_eq!(
            ui.login_paths,
            vec![
                alpha.to_string_lossy().into_owned(),
                nested.to_string_lossy().into_owned(),
            ]
        );

        // Navigate back up via `DirPickerUp` button.
        ui.build_draw_list_at(&mut text, &mut dl, None, t0);
        let up_r = ui
            .hit_regions
            .iter()
            .find(|r| r.layer == InputLayer::DirPicker && matches!(r.target, HitTarget::DirPickerUp))
            .expect("DirPickerUp")
            .rect;
        ui.handle_event(WaylandEvent::PointerButton {
            button: BTN_LEFT,
            pressed: true,
            x: up_r[0] + up_r[2] * 0.5,
            y: up_r[1] + up_r[3] * 0.5,
        });
        assert_eq!(ui.dir_picker_cwd, root);

        // Toggle hidden via `.` key -> `.secret` appears!
        ui.handle_event(WaylandEvent::Key {
            keycode: 52,
            pressed: true,
            modifiers: Modifiers::default(),
            text: Some('.'),
        });
        assert!(ui.dir_picker_show_hidden);
        assert_eq!(
            ui.dir_picker_entries.iter().map(|e| e.name.as_str()).collect::<Vec<_>>(),
            vec![".secret", "Alpha", "beta"]
        );

        // Add current folder (`root`) via `DirPickerAddCurrent`.
        ui.build_draw_list_at(&mut text, &mut dl, None, t0);
        let add_cur_r = ui
            .hit_regions
            .iter()
            .find(|r| {
                r.layer == InputLayer::DirPicker && matches!(r.target, HitTarget::DirPickerAddCurrent)
            })
            .expect("DirPickerAddCurrent")
            .rect;
        ui.handle_event(WaylandEvent::PointerButton {
            button: BTN_LEFT,
            pressed: true,
            x: add_cur_r[0] + add_cur_r[2] * 0.5,
            y: add_cur_r[1] + add_cur_r[3] * 0.5,
        });
        assert_eq!(
            ui.login_paths,
            vec![
                alpha.to_string_lossy().into_owned(),
                nested.to_string_lossy().into_owned(),
                root.to_string_lossy().into_owned(),
            ]
        );

        // Close DirPicker with Esc -> returns to LoginModal with all selected dirs preserved!
        ui.handle_event(WaylandEvent::Key {
            keycode: KEY_ESC,
            pressed: true,
            modifiers: Modifiers::default(),
            text: None,
        });
        assert!(!ui.dir_picker_open);
        assert!(ui.login_open);
        assert_eq!(ui.active_layer(), InputLayer::LoginModal);
        assert_eq!(ui.login_paths.len(), 3);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn saved_accounts_modal_switch_forget_scroll_and_local_prepopulate() {
        let mut ui = UiState::new(ThemeKind::Atelier, 1280, 800, 1.0);
        ui.connected = true;
        ui.status.authenticated = true;
        ui.status.provider = Some("Subsonic".to_owned());
        ui.status.profile_id = Some("subsonic:alice@home".to_owned());
        ui.last_provider = Some("subsonic".to_owned());
        ui.last_profile_id = Some("subsonic:alice@home".to_owned());

        let profiles = vec![
            ProfileSummary {
                id: "subsonic:alice@home".to_owned(),
                provider: "subsonic".to_owned(),
                label: "alice@home.example".to_owned(),
                detail: "https://home.example".to_owned(),
                paths: Vec::new(),
            },
            ProfileSummary {
                id: "subsonic:bob@work".to_owned(),
                provider: "subsonic".to_owned(),
                label: "bob@work.example".to_owned(),
                detail: "https://work.example".to_owned(),
                paths: Vec::new(),
            },
            ProfileSummary {
                id: "local:default".to_owned(),
                provider: "local".to_owned(),
                label: "Local Library".to_owned(),
                detail: "2 folders".to_owned(),
                paths: vec!["~/Music".to_owned(), "/mnt/nas/flac".to_owned()],
            },
            ProfileSummary {
                id: "radio:default".to_owned(),
                provider: "radio".to_owned(),
                label: "Radio Browser".to_owned(),
                detail: "Directory".to_owned(),
                paths: Vec::new(),
            },
        ];

        ui.handle_response(
            Response::UiProviders {
                providers: tier1_providers(),
                active: Some("subsonic".to_owned()),
                profiles,
                active_profile: Some("subsonic:alice@home".to_owned()),
                browsers: Vec::new(),
                omni_mode: false,
                omni_excluded: Vec::new(),
            },
            None,
        );
        assert_eq!(ui.saved_profiles.len(), 4);
        assert_eq!(ui.active_profile_id.as_deref(), Some("subsonic:alice@home"));

        // Opening login modal when connected always refreshes profiles via FetchProviders.
        ui.open_login_modal();
        assert!(ui.take_actions().contains(&UiAction::FetchProviders));

        let mut text = TextEngine::new();
        let mut dl = DrawList::new(16384);
        ui.build_draw_list(&mut text, &mut dl, None);

        // Saved Accounts rows & forget buttons are registered under InputLayer::LoginModal with Pointer cursor.
        let sw0_r = ui
            .hit_regions
            .iter()
            .find(|r| {
                r.layer == InputLayer::LoginModal && matches!(r.target, HitTarget::SwitchProfile(0))
            })
            .expect("SwitchProfile(0)")
            .rect;
        let sw1_r = ui
            .hit_regions
            .iter()
            .find(|r| {
                r.layer == InputLayer::LoginModal && matches!(r.target, HitTarget::SwitchProfile(1))
            })
            .expect("SwitchProfile(1)")
            .rect;
        let fg1_r = ui
            .hit_regions
            .iter()
            .find(|r| {
                r.layer == InputLayer::LoginModal && matches!(r.target, HitTarget::ForgetProfile(1))
            })
            .expect("ForgetProfile(1)")
            .rect;

        ui.mouse_x = sw1_r[0] + 10.0;
        ui.mouse_y = sw1_r[1] + sw1_r[3] * 0.5;
        assert_eq!(ui.cursor_shape(), CursorShape::Pointer);
        ui.mouse_x = fg1_r[0] + fg1_r[2] * 0.5;
        ui.mouse_y = fg1_r[1] + fg1_r[3] * 0.5;
        assert_eq!(ui.cursor_shape(), CursorShape::Pointer);

        // Scrolling under LoginModal scrolls saved_profiles_scroll when > 3 profiles exist.
        assert!(ui.saved_profiles_max_scroll > 0.0);
        ui.handle_event(WaylandEvent::PointerScroll { dx: 0.0, dy: 20.0 });
        assert!(ui.saved_profiles_scroll > 0.0);
        ui.saved_profiles_scroll = 0.0;
        ui.build_draw_list(&mut text, &mut dl, None);

        // Clicking already-active profile (index 0) closes modal cleanly with NO redundant SwitchProfile!
        ui.handle_event(WaylandEvent::PointerButton {
            button: BTN_LEFT,
            pressed: true,
            x: sw0_r[0] + 10.0,
            y: sw0_r[1] + sw0_r[3] * 0.5,
        });
        assert!(!ui.login_open);
        assert!(ui.take_actions().is_empty());

        // Re-open modal and click inactive profile (index 1) -> emits SwitchProfile with 1 click!
        ui.open_login_modal();
        let _ = ui.take_actions();
        ui.build_draw_list(&mut text, &mut dl, None);
        let sw1_r = ui
            .hit_regions
            .iter()
            .find(|r| {
                r.layer == InputLayer::LoginModal && matches!(r.target, HitTarget::SwitchProfile(1))
            })
            .expect("SwitchProfile(1)")
            .rect;
        ui.handle_event(WaylandEvent::PointerButton {
            button: BTN_LEFT,
            pressed: true,
            x: sw1_r[0] + 10.0,
            y: sw1_r[1] + sw1_r[3] * 0.5,
        });
        assert!(ui.login_submitting);
        assert_eq!(
            ui.take_actions(),
            vec![UiAction::SwitchProfile("subsonic:bob@work".to_owned())]
        );

        // Clicking `×` forget button (`ForgetProfile(1)`) emits ForgetProfile + shows [AUTH] toast.
        ui.login_submitting = false;
        let fg1_r = ui
            .hit_regions
            .iter()
            .find(|r| {
                r.layer == InputLayer::LoginModal && matches!(r.target, HitTarget::ForgetProfile(1))
            })
            .expect("ForgetProfile(1)")
            .rect;
        ui.handle_event(WaylandEvent::PointerButton {
            button: BTN_LEFT,
            pressed: true,
            x: fg1_r[0] + fg1_r[2] * 0.5,
            y: fg1_r[1] + fg1_r[3] * 0.5,
        });
        assert_eq!(
            ui.take_actions(),
            vec![UiAction::ForgetProfile("subsonic:bob@work".to_owned())]
        );
        let (tag, detail, _) = ui.toast.as_ref().expect("forget toast");
        assert_eq!(tag, "AUTH");
        assert_eq!(detail, "Removed bob@work.example");

        // Selecting Local tab with empty login_paths pre-populates from saved local profile!
        assert!(ui.login_paths.is_empty());
        let local_idx = ui.find_provider_index("local").expect("local provider");
        ui.build_draw_list(&mut text, &mut dl, None);
        let local_tab_r = ui
            .hit_regions
            .iter()
            .find(|r| {
                r.layer == InputLayer::LoginModal
                    && matches!(r.target, HitTarget::SelectProvider(i) if i == local_idx)
            })
            .expect("Local provider tab")
            .rect;
        ui.handle_event(WaylandEvent::PointerButton {
            button: BTN_LEFT,
            pressed: true,
            x: local_tab_r[0] + local_tab_r[2] * 0.5,
            y: local_tab_r[1] + local_tab_r[3] * 0.5,
        });
        assert_eq!(ui.login_paths, vec!["~/Music", "/mnt/nas/flac"]);
    }

    #[test]
    fn same_provider_profile_id_switch_clears_caches_hydrates_and_closes_modal() {
        let mut ui = UiState::new(ThemeKind::Espresso, 1280, 800, 1.0);
        ui.connected = true;
        ui.handle_response(
            Response::UiProviders {
                providers: tier1_providers(),
                active: Some("subsonic".to_owned()),
                profiles: vec![
                    ProfileSummary {
                        id: "subsonic:a@s1".to_owned(),
                        provider: "subsonic".to_owned(),
                        label: "a@s1".to_owned(),
                        detail: "https://s1.example".to_owned(),
                        paths: Vec::new(),
                    },
                    ProfileSummary {
                        id: "subsonic:b@s2".to_owned(),
                        provider: "subsonic".to_owned(),
                        label: "b@s2".to_owned(),
                        detail: "https://s2.example".to_owned(),
                        paths: Vec::new(),
                    },
                ],
                active_profile: Some("subsonic:a@s1".to_owned()),
                browsers: Vec::new(),
                omni_mode: false,
                omni_excluded: Vec::new(),
            },
            None,
        );
        ui.handle_response(
            Response::Status(Box::new(Status {
                authenticated: true,
                provider: Some("Subsonic".to_owned()),
                profile_id: Some("subsonic:a@s1".to_owned()),
                capabilities: BackendCapabilities::all(),
                ..Status::default()
            })),
            None,
        );
        // Seed library cache from account A.
        ui.home.newest.push(Album {
            id: "al-a".to_owned(),
            name: "Account A Album".to_owned(),
            ..Album::default()
        });
        ui.home_loaded = true;
        ui.albums.push(Album {
            id: "al-a".to_owned(),
            name: "Account A Album".to_owned(),
            ..Album::default()
        });
        ui.albums_loaded = true;
        ui.open_login_modal();
        ui.login_submitting = true;
        let _ = ui.take_actions();

        // Status arrives for account B on the SAME provider ("Subsonic").
        ui.handle_response(
            Response::Status(Box::new(Status {
                authenticated: true,
                provider: Some("Subsonic".to_owned()),
                profile_id: Some("subsonic:b@s2".to_owned()),
                capabilities: BackendCapabilities::all(),
                ..Status::default()
            })),
            None,
        );

        assert!(!ui.login_open);
        assert!(!ui.login_submitting);
        assert_eq!(ui.active_profile_id.as_deref(), Some("subsonic:b@s2"));
        assert_eq!(ui.last_profile_id.as_deref(), Some("subsonic:b@s2"));
        assert!(ui.home.newest.is_empty());
        assert!(!ui.home_loaded);
        assert!(ui.albums.is_empty());
        assert!(!ui.albums_loaded);

        let actions = ui.take_actions();
        assert!(actions.contains(&UiAction::FetchProviders));
        assert!(actions.contains(&UiAction::FetchHome { source: None }));
        assert!(actions.contains(&UiAction::FetchQueue));
        assert!(actions.contains(&UiAction::FetchPlaylists));

        let (tag, detail, _) = ui.toast.as_ref().expect("SRC toast");
        assert_eq!(tag, "SRC");
        assert_eq!(detail, "b@s2");
    }

    #[test]
    fn command_palette_switch_saved_profile_executes_switch_profile_action() {
        let mut ui = UiState::new(ThemeKind::Monolith, 1280, 800, 1.0);
        ui.connected = true;
        ui.status.authenticated = true;
        ui.handle_response(
            Response::UiProviders {
                providers: tier1_providers(),
                active: Some("subsonic".to_owned()),
                profiles: vec![
                    ProfileSummary {
                        id: "subsonic:alice@home".to_owned(),
                        provider: "subsonic".to_owned(),
                        label: "alice@home".to_owned(),
                        detail: "https://home.example".to_owned(),
                        paths: Vec::new(),
                    },
                    ProfileSummary {
                        id: "jellyfin:studio".to_owned(),
                        provider: "jellyfin".to_owned(),
                        label: "studio@jf".to_owned(),
                        detail: "https://jf.example".to_owned(),
                        paths: Vec::new(),
                    },
                ],
                active_profile: Some("subsonic:alice@home".to_owned()),
                browsers: Vec::new(),
                omni_mode: false,
                omni_excluded: Vec::new(),
            },
            None,
        );
        let _ = ui.take_actions();

        ui.open_palette(":switch");
        let entries = ui.build_palette_entries();
        assert!(entries.len() >= 2);
        assert_eq!(entries[0].label, ":switch alice@home");
        assert!(entries[0].detail.contains("active"));
        assert_eq!(entries[1].label, ":switch studio@jf");
        assert!(!entries[1].detail.contains("active"));

        // Narrowing query `:switch studio` selects the exact saved profile.
        ui.palette_query = ":switch studio".to_owned();
        let filtered = ui.build_palette_entries();
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].label, ":switch studio@jf");

        // Execute the inactive Jellyfin saved profile -> emits UiAction::SwitchProfile.
        ui.execute_palette_item(0);
        assert!(!ui.palette_open);
        assert!(ui.login_submitting);
        assert_eq!(
            ui.take_actions(),
            vec![UiAction::SwitchProfile("jellyfin:studio".to_owned())]
        );
    }

    #[test]
    fn ytmusic_guest_and_cookie_login_modal_and_long_cookie_paste() {
        let mut providers = tier1_providers();
        let ytmusic_desc = ProviderDescriptor {
            id: "ytmusic".to_owned(),
            name: "YouTube Music".to_owned(),
            auth: AuthKind::Token,
            capabilities: BackendCapabilities {
                radio: false,
                scrobble: false,
                ..BackendCapabilities::all()
            },
        };
        assert_eq!(UiState::provider_tab_label(&ytmusic_desc), "YT Music");
        assert_eq!(UiState::provider_badge_label("ytmusic"), "YTM");
        providers.push(ytmusic_desc);

        let mut ui = UiState::new(ThemeKind::Atelier, 1280, 800, 1.0);
        ui.connected = true;
        ui.handle_response(
            Response::UiProviders {
                providers,
                active: Some("subsonic".to_owned()),
                profiles: Vec::new(),
                active_profile: None,
                browsers: Vec::new(),
                omni_mode: false,
                omni_excluded: Vec::new(),
            },
            None,
        );
        let _ = ui.take_actions();

        // Command palette lists `:backend ytmusic` with Guest / Cookies auth hint.
        ui.open_palette(":backend ytmusic");
        let palette = ui.build_palette_entries();
        assert_eq!(
            palette.first().map(|e| e.label.as_str()),
            Some(":backend ytmusic")
        );
        assert!(
            palette
                .first()
                .is_some_and(|e| e.detail.contains("YouTube Music") && e.detail.contains("Guest / Cookies"))
        );
        ui.palette_open = false;

        // Selecting Plex keeps standard Server URL + Access Token specs unchanged.
        ui.selected_provider = 3;
        assert_eq!(ui.selected_provider_id(), Some("plex"));
        let plex_specs = ui.selected_login_field_specs();
        assert_eq!(plex_specs.len(), 2);
        assert_eq!(plex_specs[0].label, "Server URL");
        assert_eq!(plex_specs[1].label, "Access Token");
        assert_eq!(ui.login_submit_button_label(), "Connect");

        // Selecting YouTube Music shows 2 optional cookie fields and "Connect (Guest)" when blank.
        ui.selected_provider = 5;
        ui.login_open = true;
        ui.login_field = 0;
        ui.login_url.clear();
        ui.login_user.clear();
        ui.login_pass.clear();
        assert_eq!(ui.selected_provider_id(), Some("ytmusic"));
        assert_eq!(ui.selected_auth_kind(), AuthKind::Token);
        let ytm_specs = ui.selected_login_field_specs();
        assert_eq!(ytm_specs.len(), 2);
        assert_eq!(ytm_specs[0].label, "Cookies File (optional)");
        assert_eq!(ytm_specs[0].placeholder, "~/cookies.txt — blank for guest");
        assert!(!ytm_specs[0].secret);
        assert_eq!(ytm_specs[1].label, "Cookie Header (optional)");
        assert_eq!(ytm_specs[1].placeholder, "SAPISID=... (for personal library)");
        assert!(ytm_specs[1].secret);
        assert_eq!(ui.login_submit_button_label(), "Connect (Guest)");

        let mut text = TextEngine::new();
        let mut dl = DrawList::new(8192);
        ui.build_draw_list(&mut text, &mut dl, None);
        assert!(ui.hit_regions.iter().any(|r| matches!(r.target, HitTarget::LoginField(0))));
        assert!(ui.hit_regions.iter().any(|r| matches!(r.target, HitTarget::LoginField(1))));
        assert!(ui.hit_regions.iter().any(|r| matches!(r.target, HitTarget::ToggleLoginPass)));

        // Pressing Enter with both fields empty submits Guest mode immediately (1-Enter connect).
        ui.handle_event(WaylandEvent::Key {
            keycode: KEY_ENTER,
            pressed: true,
            modifiers: Modifiers::default(),
            text: None,
        });
        assert!(ui.login_error.is_none());
        assert_eq!(
            ui.take_actions(),
            vec![UiAction::Login {
                provider: Some("ytmusic".to_owned()),
                url: String::new(),
                paths: Vec::new(),
                username: String::new(),
                password: String::new(),
                browser: None,
                remember: true,
            }]
        );
        ui.login_submitting = false;

        // Pasting a 2,048-byte Cookie header into Field 1 (login_pass) is NOT truncated at 256 bytes.
        let prefix = "SAPISID=abc123; __Secure-3PAPISID=def456; SID=";
        let long_cookie = format!("{prefix}{}", "x".repeat(2048 - prefix.len()));
        assert_eq!(long_cookie.len(), 2048);

        ui.login_field = 1;
        ui.paste_login_text(&long_cookie);
        assert_eq!(ui.login_pass.len(), 2048);
        assert_eq!(ui.login_pass, long_cookie);
        assert_eq!(ui.login_submit_button_label(), "Connect");

        // Rendering the modal with a 2,048-byte focused Cookie header succeeds cleanly.
        ui.build_draw_list(&mut text, &mut dl, None);

        // Submitting emits the full untruncated 2,048-byte Cookie header.
        ui.handle_event(WaylandEvent::Key {
            keycode: KEY_ENTER,
            pressed: true,
            modifiers: Modifiers::default(),
            text: None,
        });
        assert!(ui.login_error.is_none());
        assert_eq!(
            ui.take_actions(),
            vec![UiAction::Login {
                provider: Some("ytmusic".to_owned()),
                url: String::new(),
                paths: Vec::new(),
                username: String::new(),
                password: long_cookie,
                browser: None,
                remember: true,
            }]
        );
    }

    #[test]
    fn ytmusic_one_click_browser_import_pills_and_palette_command() {
        let mut providers = tier1_providers();
        providers.push(ProviderDescriptor {
            id: "ytmusic".to_owned(),
            name: "YouTube Music".to_owned(),
            auth: AuthKind::Token,
            capabilities: BackendCapabilities {
                radio: false,
                scrobble: false,
                ..BackendCapabilities::all()
            },
        });
        let browsers = vec![
            BrowserOption {
                id: "chrome".to_owned(),
                name: "Chrome".to_owned(),
            },
            BrowserOption {
                id: "brave".to_owned(),
                name: "Brave".to_owned(),
            },
        ];

        let mut ui = UiState::new(ThemeKind::Atelier, 1280, 800, 1.0);
        ui.connected = true;
        ui.handle_response(
            Response::UiProviders {
                providers,
                active: Some("ytmusic".to_owned()),
                profiles: Vec::new(),
                active_profile: None,
                browsers,
                omni_mode: false,
                omni_excluded: Vec::new(),
            },
            None,
        );
        let _ = ui.take_actions();
        assert_eq!(ui.detected_browsers.len(), 2);
        assert_eq!(ui.selected_provider_id(), Some("ytmusic"));

        // Open login modal on YT Music tab -> emits ImportBrowserCookies(0) & (1) on LoginModal layer.
        ui.login_open = true;
        let mut text = TextEngine::new();
        let mut dl = DrawList::new(16384);
        ui.build_draw_list(&mut text, &mut dl, None);

        let chrome_r = ui
            .hit_regions
            .iter()
            .find(|r| {
                r.layer == InputLayer::LoginModal
                    && matches!(r.target, HitTarget::ImportBrowserCookies(0))
            })
            .expect("Chrome import pill")
            .rect;
        let brave_r = ui
            .hit_regions
            .iter()
            .find(|r| {
                r.layer == InputLayer::LoginModal
                    && matches!(r.target, HitTarget::ImportBrowserCookies(1))
            })
            .expect("Brave import pill")
            .rect;
        assert!(chrome_r[0] + chrome_r[2] <= brave_r[0] + 0.01);

        // Pointer cursor over browser pill.
        ui.mouse_x = chrome_r[0] + chrome_r[2] * 0.5;
        ui.mouse_y = chrome_r[1] + chrome_r[3] * 0.5;
        assert_eq!(ui.cursor_shape(), CursorShape::Pointer);

        // Clicking Chrome pill sets login_submitting & login_importing_browser and emits UiAction::Login.
        ui.handle_event(WaylandEvent::PointerButton {
            button: BTN_LEFT,
            pressed: true,
            x: chrome_r[0] + chrome_r[2] * 0.5,
            y: chrome_r[1] + chrome_r[3] * 0.5,
        });
        assert!(ui.login_submitting);
        assert_eq!(ui.login_importing_browser.as_deref(), Some("Chrome"));
        assert_eq!(
            ui.take_actions(),
            vec![UiAction::Login {
                provider: Some("ytmusic".to_owned()),
                url: String::new(),
                paths: Vec::new(),
                username: String::new(),
                password: String::new(),
                browser: Some("chrome".to_owned()),
                remember: true,
            }]
        );

        // Rendering while importing succeeds cleanly (renders "Importing from Chrome...").
        ui.build_draw_list(&mut text, &mut dl, None);

        // Response::Error clears both login_submitting and login_importing_browser.
        ui.handle_response(
            Response::Error {
                message: "No YouTube cookies found".to_owned(),
            },
            None,
        );
        assert!(!ui.login_submitting);
        assert_eq!(ui.login_importing_browser, None);
        assert_eq!(ui.login_error.as_deref(), Some("No YouTube cookies found"));

        // Switching to a non-ytmusic provider hides the browser import pills.
        ui.selected_provider = 0; // Subsonic
        ui.build_draw_list(&mut text, &mut dl, None);
        assert!(!ui
            .hit_regions
            .iter()
            .any(|r| matches!(r.target, HitTarget::ImportBrowserCookies(_))));

        // Command Palette `:import brave` triggers 1-click import immediately.
        ui.login_open = false;
        ui.open_palette(":import brave");
        let entries = ui.build_palette_entries();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].label, ":import brave");
        assert!(entries[0].detail.contains("Brave"));

        ui.execute_palette_item(0);
        assert!(!ui.palette_open);
        assert!(ui.login_submitting);
        assert_eq!(ui.login_importing_browser.as_deref(), Some("Brave"));
        assert_eq!(
            ui.take_actions(),
            vec![UiAction::Login {
                provider: Some("ytmusic".to_owned()),
                url: String::new(),
                paths: Vec::new(),
                username: String::new(),
                password: String::new(),
                browser: Some("brave".to_owned()),
                remember: true,
            }]
        );
        let (tag, detail, _) = ui.toast.as_ref().expect("importing toast");
        assert_eq!(tag, "AUTH");
        assert_eq!(detail, "Importing from Brave...");

        // Response::Ok clears login_submitting & login_importing_browser cleanly.
        ui.handle_response(Response::Ok { message: None }, None);
        assert!(!ui.login_submitting);
        assert_eq!(ui.login_importing_browser, None);
    }

    #[test]
    fn login_error_wraps_multiline_without_overlapping_submit_button() {
        let mut text = TextEngine::new();
        let long_msg = "No YouTube Music session found in Chrome. Sign in at music.youtube.com in Chrome first, then try again.";
        let max_w = 372.0;
        let lines = wrap_text_lines(&mut text, FontFace::UiRegular, 12.0, max_w, long_msg, 3);
        assert!(
            (2..=3).contains(&lines.len()),
            "expected 2-3 wrapped lines, got {}: {lines:?}",
            lines.len()
        );
        for line in &lines {
            let lw = text.measure(FontFace::UiRegular, 12.0, line);
            assert!(
                lw <= max_w + 0.01,
                "wrapped line `{line}` measured {lw} > {max_w}"
            );
        }
        assert_eq!(lines.join(" "), long_msg);

        // Long unbroken token falls back to character break and elides final line when truncated.
        let long_url = "https://music.youtube.com/very/long/unbroken/path/segment/with/many/parts/that/exceeds/multiple/lines/easily/in/modal";
        let url_lines = wrap_text_lines(&mut text, FontFace::UiRegular, 12.0, 180.0, long_url, 2);
        assert_eq!(url_lines.len(), 2);
        assert!(
            url_lines[1].ends_with("..."),
            "truncated final line should be elided: {url_lines:?}"
        );
        for line in &url_lines {
            let lw = text.measure(FontFace::UiRegular, 12.0, line);
            assert!(
                lw <= 180.0 + 0.01,
                "wrapped token line `{line}` measured {lw} > 180.0"
            );
        }

        // Render login modal without vs with long login_error and verify card expands and
        // error glyphs never overlap the submit button.
        let mut providers = tier1_providers();
        providers.push(ProviderDescriptor {
            id: "ytmusic".to_owned(),
            name: "YouTube Music".to_owned(),
            auth: AuthKind::Token,
            capabilities: BackendCapabilities::all(),
        });
        let mut ui = UiState::new(ThemeKind::Atelier, 1280, 800, 1.0);
        ui.connected = true;
        ui.handle_response(
            Response::UiProviders {
                providers,
                active: Some("ytmusic".to_owned()),
                profiles: Vec::new(),
                active_profile: None,
                browsers: vec![BrowserOption {
                    id: "chrome".to_owned(),
                    name: "Chrome".to_owned(),
                }],
                omni_mode: false,
                omni_excluded: Vec::new(),
            },
            None,
        );
        let _ = ui.take_actions();
        ui.login_open = true;

        let mut dl_plain = DrawList::new(16384);
        ui.build_draw_list(&mut text, &mut dl_plain, None);
        let card_plain = ui
            .hit_regions
            .iter()
            .find(|r| r.layer == InputLayer::LoginModal && matches!(r.target, HitTarget::LoginCard))
            .expect("login card without error")
            .rect;

        ui.login_error = Some(long_msg.to_owned());
        let mut dl_err = DrawList::new(16384);
        ui.build_draw_list(&mut text, &mut dl_err, None);
        let card_err = ui
            .hit_regions
            .iter()
            .find(|r| r.layer == InputLayer::LoginModal && matches!(r.target, HitTarget::LoginCard))
            .expect("login card with error")
            .rect;
        let submit_err = ui
            .hit_regions
            .iter()
            .find(|r| {
                r.layer == InputLayer::LoginModal && matches!(r.target, HitTarget::SubmitLogin)
            })
            .expect("submit button with error")
            .rect;

        let modal_fw = (card_err[2] - 48.0).max(120.0);
        let modal_lines =
            wrap_text_lines(&mut text, FontFace::UiRegular, 12.0, modal_fw, long_msg, 3);
        assert!((2..=3).contains(&modal_lines.len()));
        let expected_extra_h = (modal_lines.len() - 1) as f32 * 16.0;
        assert!(
            ((card_err[3] - card_plain[3]) - expected_extra_h).abs() < 0.01,
            "expected modal height to grow by {expected_extra_h}, got {}",
            card_err[3] - card_plain[3]
        );

        let err_col = to_u32(ThemeKind::Atelier.palette().err);
        let err_glyphs: Vec<&vellum::prim::Primitive> = dl_err
            .prims
            .iter()
            .filter(|p| (p.rbk >> 16) == vellum::prim::KIND_GLYPH && p.color0 == err_col)
            .collect();
        assert!(!err_glyphs.is_empty(), "expected rendered error glyphs");

        let min_y = err_glyphs
            .iter()
            .map(|p| p.rect[1])
            .fold(f32::INFINITY, f32::min);
        let max_bottom = err_glyphs
            .iter()
            .map(|p| p.rect[1] + p.rect[3])
            .fold(f32::NEG_INFINITY, f32::max);
        assert!(
            max_bottom - min_y > 16.0,
            "expected multi-line error glyphs spanning >16px vertically, got {}..{}",
            min_y,
            max_bottom
        );
        assert!(
            max_bottom < submit_err[1],
            "error glyphs bottom ({max_bottom}) overlapped submit button top ({})",
            submit_err[1]
        );
    }

    #[test]
    fn status_playback_error_surfaces_dismisses_and_auto_clears() {
        let mut ui = UiState::new(ThemeKind::Atelier, 1280, 800, 1.0);
        ui.connected = true;
        let mut text = TextEngine::new();
        let mut dl = DrawList::new(16384);

        let err1 = "couldn't play track: 403 Forbidden".to_owned();
        let err2 = "couldn't play next track: 404 Not Found".to_owned();

        // 1. Response::Status with error populates ui.error_banner.
        ui.handle_response(
            Response::Status(Box::new(Status {
                error: Some(err1.clone()),
                ..Status::default()
            })),
            None,
        );
        assert_eq!(ui.error_banner.as_deref(), Some(err1.as_str()));

        // 2. Dismissing error_banner via the rendered Dismiss hit region keeps it dismissed
        //    across subsequent identical Status pushes.
        ui.build_draw_list(&mut text, &mut dl, None);
        let dismiss_rect = ui
            .hit_regions
            .iter()
            .find(|r| r.layer == InputLayer::Base && matches!(r.target, HitTarget::DismissError))
            .expect("DismissError hit region should be present when error_banner is set")
            .rect;
        let cx = dismiss_rect[0] + dismiss_rect[2] * 0.5;
        let cy = dismiss_rect[1] + dismiss_rect[3] * 0.5;
        ui.handle_event(WaylandEvent::PointerMove { x: cx, y: cy });
        ui.handle_event(WaylandEvent::PointerButton {
            button: BTN_LEFT,
            pressed: true,
            x: cx,
            y: cy,
        });
        ui.handle_event(WaylandEvent::PointerButton {
            button: BTN_LEFT,
            pressed: false,
            x: cx,
            y: cy,
        });
        assert_eq!(ui.error_banner, None);

        // Repeated identical Status push must not resurrect the dismissed error.
        ui.handle_response(
            Response::Status(Box::new(Status {
                error: Some(err1.clone()),
                ..Status::default()
            })),
            None,
        );
        assert_eq!(ui.error_banner, None);

        // 3. A new distinct error surfaces cleanly even after a prior error was dismissed.
        ui.handle_response(
            Response::Status(Box::new(Status {
                error: Some(err2.clone()),
                ..Status::default()
            })),
            None,
        );
        assert_eq!(ui.error_banner.as_deref(), Some(err2.as_str()));

        // 4. A subsequent Status with error: None auto-clears the undismissed playback error.
        ui.handle_response(
            Response::Status(Box::new(Status {
                state: PlayState::Playing,
                error: None,
                ..Status::default()
            })),
            None,
        );
        assert_eq!(ui.error_banner, None);

        // 5. Re-surfacing err1 after it cleared works, and an unrelated Response::Error
        //    banner is preserved when status.error later clears to None.
        ui.handle_response(
            Response::Status(Box::new(Status {
                error: Some(err1.clone()),
                ..Status::default()
            })),
            None,
        );
        assert_eq!(ui.error_banner.as_deref(), Some(err1.as_str()));

        ui.handle_response(
            Response::Error {
                message: "rpc search failed".to_owned(),
            },
            None,
        );
        assert_eq!(ui.error_banner.as_deref(), Some("rpc search failed"));

        ui.handle_response(
            Response::Status(Box::new(Status {
                state: PlayState::Playing,
                error: None,
                ..Status::default()
            })),
            None,
        );
        assert_eq!(ui.error_banner.as_deref(), Some("rpc search failed"));
    }

    #[test]
    fn hover_warm_dwell_emits_window_only_when_warm_prefetch_enabled_and_respects_modals() {
        let mut ui = UiState::new(ThemeKind::Atelier, 1280, 800, 1.0);
        ui.connected = true;
        ui.page = Page::Starred;
        ui.starred_loaded = true;
        let songs: Vec<Song> = (1..=4)
            .map(|n| Song {
                id: format!("t{n}"),
                title: format!("Track {n}"),
                artist: "Artist".to_owned(),
                album: "Album".to_owned(),
                track: Some(n),
                duration: 180,
                ..Song::default()
            })
            .collect();
        ui.starred = songs.clone();

        let mut text = TextEngine::new();
        let mut dl = DrawList::new(16384);
        let t0 = Instant::now();

        // Initial layout to get row hit-rects for track #2 (idx 1) and track #3 (idx 2).
        ui.build_draw_list_at(&mut text, &mut dl, None, t0);
        let _ = ui.take_actions();
        let row2 = ui
            .hit_regions
            .iter()
            .find(|r| {
                r.layer == InputLayer::Base
                    && matches!(r.target, HitTarget::PlayStarred { start: 1, shuffle: false })
            })
            .expect("row 2 hit region should exist")
            .rect;
        let row3 = ui
            .hit_regions
            .iter()
            .find(|r| {
                r.layer == InputLayer::Base
                    && matches!(r.target, HitTarget::PlayStarred { start: 2, shuffle: false })
            })
            .expect("row 3 hit region should exist")
            .rect;
        let r2_pos = (row2[0] + row2[2] * 0.5, row2[1] + row2[3] * 0.5);
        let r3_pos = (row3[0] + row3[2] * 0.5, row3[1] + row3[3] * 0.5);

        // 1. With warm_prefetch: false (Subsonic/Local), hovering a song row arms no timer
        //    and emits 0 UiAction::WarmSongs.
        ui.handle_response(
            Response::Status(Box::new(Status {
                authenticated: true,
                provider: Some("subsonic".to_owned()),
                capabilities: BackendCapabilities::all(),
                ..Status::default()
            })),
            None,
        );
        let _ = ui.take_actions();
        ui.handle_event(WaylandEvent::PointerMove {
            x: r2_pos.0,
            y: r2_pos.1,
        });
        ui.build_draw_list_at(&mut text, &mut dl, None, t0);
        assert_eq!(ui.hover_warm_remaining_ms(t0), None);
        assert!(!ui.poll_hover_warm(t0 + Duration::from_millis(400)));
        assert!(
            !ui.take_actions()
                .iter()
                .any(|a| matches!(a, UiAction::WarmSongs(_)))
        );

        // 2. With warm_prefetch: true (YouTube Music/Plex), hovering track #2 in a 4-track
        //    table sets hover_warm_remaining_ms == Some(350); before 350ms nothing is emitted;
        //    at +350ms it emits WarmSongs([t2, t3, t1]) and hover_warm_remaining_ms drops to None.
        ui.handle_response(
            Response::Status(Box::new(Status {
                authenticated: true,
                provider: Some("ytmusic".to_owned()),
                capabilities: BackendCapabilities {
                    warm_prefetch: true,
                    ..BackendCapabilities::all()
                },
                ..Status::default()
            })),
            None,
        );
        // Provider switch cleared library caches; repopulate Starred table.
        ui.page = Page::Starred;
        ui.starred = songs;
        ui.starred_loaded = true;
        let _ = ui.take_actions();

        let t1 = t0 + Duration::from_secs(1);
        ui.handle_event(WaylandEvent::PointerMove {
            x: r2_pos.0,
            y: r2_pos.1,
        });
        ui.build_draw_list_at(&mut text, &mut dl, None, t1);
        assert_eq!(ui.hover_warm_remaining_ms(t1), Some(350));
        assert!(!ui.poll_hover_warm(t1 + Duration::from_millis(349)));
        assert!(
            !ui.take_actions()
                .iter()
                .any(|a| matches!(a, UiAction::WarmSongs(_)))
        );

        assert!(ui.poll_hover_warm(t1 + Duration::from_millis(350)));
        assert_eq!(
            ui.hover_warm_remaining_ms(t1 + Duration::from_millis(350)),
            None
        );
        let warm_batches: Vec<Vec<String>> = ui
            .take_actions()
            .into_iter()
            .filter_map(|a| match a {
                UiAction::WarmSongs(list) => Some(list.into_iter().map(|s| s.id).collect()),
                _ => None,
            })
            .collect();
        assert_eq!(
            warm_batches,
            vec![vec!["t2".to_owned(), "t3".to_owned(), "t1".to_owned()]]
        );

        // 3. Hovering track #3 next only emits [t4] (skipping already-warmed t3 & t2).
        let t2 = t1 + Duration::from_secs(1);
        ui.handle_event(WaylandEvent::PointerMove {
            x: r3_pos.0,
            y: r3_pos.1,
        });
        ui.build_draw_list_at(&mut text, &mut dl, None, t2);
        assert_eq!(ui.hover_warm_remaining_ms(t2), Some(350));
        assert!(ui.poll_hover_warm(t2 + Duration::from_millis(350)));
        assert_eq!(
            ui.hover_warm_remaining_ms(t2 + Duration::from_millis(350)),
            None
        );
        let warm_batches_3: Vec<Vec<String>> = ui
            .take_actions()
            .into_iter()
            .filter_map(|a| match a {
                UiAction::WarmSongs(list) => Some(list.into_iter().map(|s| s.id).collect()),
                _ => None,
            })
            .collect();
        assert_eq!(warm_batches_3, vec![vec!["t4".to_owned()]]);

        // 4. Opening LoginModal suppresses hover-warm cleanly (hover_warm_remaining_ms == None,
        //    0 WarmSongs actions).
        ui.hover_warmed_ids.clear();
        let t3 = t2 + Duration::from_secs(1);
        ui.handle_event(WaylandEvent::PointerMove {
            x: r2_pos.0,
            y: r2_pos.1,
        });
        ui.build_draw_list_at(&mut text, &mut dl, None, t3);
        assert_eq!(ui.hover_warm_remaining_ms(t3), Some(350));

        ui.login_open = true;
        assert_eq!(ui.active_layer(), InputLayer::LoginModal);
        assert_eq!(ui.hover_warm_remaining_ms(t3), None);
        ui.build_draw_list_at(&mut text, &mut dl, None, t3 + Duration::from_millis(10));
        assert_eq!(
            ui.hover_warm_remaining_ms(t3 + Duration::from_millis(10)),
            None
        );
        assert!(!ui.poll_hover_warm(t3 + Duration::from_millis(400)));
        assert!(
            !ui.take_actions()
                .iter()
                .any(|a| matches!(a, UiAction::WarmSongs(_)))
        );
    }

    fn sample_omni_profiles() -> Vec<OmniProfileInfo> {
        vec![
            OmniProfileInfo {
                id: "local:default".to_owned(),
                provider: "local".to_owned(),
                label: "~/Music".to_owned(),
                capabilities: BackendCapabilities {
                    radio: false,
                    ..BackendCapabilities::all()
                },
            },
            OmniProfileInfo {
                id: "ytmusic:guest".to_owned(),
                provider: "ytmusic".to_owned(),
                label: "YouTube Music".to_owned(),
                capabilities: BackendCapabilities {
                    starred: false,
                    radio: false,
                    ..BackendCapabilities::all()
                },
            },
            OmniProfileInfo {
                id: "subsonic:home".to_owned(),
                provider: "subsonic".to_owned(),
                label: "alice@home".to_owned(),
                capabilities: BackendCapabilities::all(),
            },
        ]
    }

    fn make_source(profile_id: &str, provider: &str, label: &str) -> Option<Box<ItemSource>> {
        Some(Box::new(ItemSource {
            profile_id: profile_id.to_owned(),
            provider: provider.to_owned(),
            label: label.to_owned(),
        }))
    }

    #[test]
    fn omni_providers_status_badges_disambiguation_and_per_item_caps() {
        let mut ui = UiState::new(ThemeKind::Monolith, 1280, 800, 1.0);
        ui.connected = true;

        ui.handle_response(
            Response::UiProviders {
                providers: tier1_providers(),
                active: Some("omni".to_owned()),
                profiles: vec![
                    ProfileSummary {
                        id: "local:default".to_owned(),
                        provider: "local".to_owned(),
                        label: "~/Music".to_owned(),
                        detail: String::new(),
                        paths: vec!["~/Music".to_owned()],
                    },
                    ProfileSummary {
                        id: "ytmusic:guest".to_owned(),
                        provider: "ytmusic".to_owned(),
                        label: "YouTube Music".to_owned(),
                        detail: String::new(),
                        paths: Vec::new(),
                    },
                    ProfileSummary {
                        id: "radio:default".to_owned(),
                        provider: "radio".to_owned(),
                        label: "Radio Browser".to_owned(),
                        detail: String::new(),
                        paths: Vec::new(),
                    },
                ],
                active_profile: Some("omni".to_owned()),
                browsers: Vec::new(),
                omni_mode: true,
                omni_excluded: vec!["radio:default".to_owned()],
            },
            None,
        );
        assert!(ui.omni_mode);
        assert_eq!(ui.omni_excluded, vec!["radio:default".to_owned()]);

        let profiles = sample_omni_profiles();
        ui.handle_response(
            Response::Status(Box::new(Status {
                authenticated: true,
                provider: Some("omni".to_owned()),
                profile_id: Some("omni".to_owned()),
                capabilities: BackendCapabilities::all(),
                omni_profiles: profiles.clone(),
                ..Status::default()
            })),
            None,
        );
        let _ = ui.take_actions();
        assert!(ui.is_omni_active());
        assert_eq!(ui.active_provider_name(), Some("All Providers"));
        assert_eq!(ui.active_profile_label(), Some("All Providers"));

        // Distinct providers get compact tags; duplicate providers get ·1 / ·2 disambiguation.
        let local_src = ItemSource {
            profile_id: "local:default".to_owned(),
            provider: "local".to_owned(),
            label: "~/Music".to_owned(),
        };
        assert_eq!(source_badge_text(&local_src, &profiles), "LOCAL");
        assert_eq!(source_hero_badge_text(&local_src, &profiles), "LOCAL · ~/Music");

        let dup_profiles = vec![
            OmniProfileInfo {
                id: "subsonic:home".to_owned(),
                provider: "subsonic".to_owned(),
                label: "home".to_owned(),
                capabilities: BackendCapabilities::all(),
            },
            OmniProfileInfo {
                id: "subsonic:work".to_owned(),
                provider: "subsonic".to_owned(),
                label: "work".to_owned(),
                capabilities: BackendCapabilities::all(),
            },
        ];
        let sub1 = ItemSource {
            profile_id: "subsonic:home".to_owned(),
            provider: "subsonic".to_owned(),
            label: "home".to_owned(),
        };
        let sub2 = ItemSource {
            profile_id: "subsonic:work".to_owned(),
            provider: "subsonic".to_owned(),
            label: "work".to_owned(),
        };
        assert_eq!(source_badge_text(&sub1, &dup_profiles), "SUB·1");
        assert_eq!(source_badge_text(&sub2, &dup_profiles), "SUB·2");

        // Per-item capability check suppresses StarItem on Guest YTMusic tracks while keeping it on Subsonic.
        let yt_song = Song {
            id: "omni:yt:1".to_owned(),
            title: "Guest Track".to_owned(),
            artist: "YTM Artist".to_owned(),
            duration: 180,
            source: make_source("ytmusic:guest", "ytmusic", "YouTube Music"),
            ..Song::default()
        };
        let sub_song = Song {
            id: "omni:sub:1".to_owned(),
            title: "Sub Track".to_owned(),
            artist: "Sub Artist".to_owned(),
            duration: 210,
            source: make_source("subsonic:home", "subsonic", "alice@home"),
            ..Song::default()
        };
        ui.page = Page::Search;
        ui.search_submitted = "track".to_owned();
        ui.search_results = Found {
            artists: Vec::new(),
            albums: Vec::new(),
            songs: vec![yt_song, sub_song],
        };
        let mut text = TextEngine::new();
        let mut dl = DrawList::new(16384);
        ui.build_draw_list(&mut text, &mut dl, None);

        let star_ids: Vec<&str> = ui
            .hit_regions
            .iter()
            .filter_map(|r| match &r.target {
                HitTarget::StarItem { id, .. } => Some(id.as_str()),
                _ => None,
            })
            .collect();
        assert!(star_ids.contains(&"omni:sub:1"));
        assert!(!star_ids.contains(&"omni:yt:1"));
    }

    #[test]
    fn omni_all_pages_render_badges_and_client_filters_across_themes() {
        let profiles = sample_omni_profiles();
        let src_local = make_source("local:default", "local", "~/Music");
        let src_ytm = make_source("ytmusic:guest", "ytmusic", "YouTube Music");
        let src_sub = make_source("subsonic:home", "subsonic", "alice@home");

        for theme in [ThemeKind::Monolith, ThemeKind::Paper] {
            let mut ui = UiState::new(theme, 1280, 800, 1.0);
            ui.connected = true;
            ui.queue_open = true;
            ui.status = Status {
                authenticated: true,
                state: PlayState::Paused,
                provider: Some("omni".to_owned()),
                profile_id: Some("omni".to_owned()),
                capabilities: BackendCapabilities::all(),
                omni_profiles: profiles.clone(),
                song: Some(Song {
                    id: "s-now".to_owned(),
                    title: "Now Playing".to_owned(),
                    artist: "Local Artist".to_owned(),
                    album: "Local Album".to_owned(),
                    duration: 240,
                    suffix: Some("flac".to_owned()),
                    bit_depth: Some(24),
                    sampling_rate: Some(96_000),
                    source: src_local.clone(),
                    ..Song::default()
                }),
                duration: 240,
                ..Status::default()
            };
            ui.queue_songs = vec![
                Song {
                    id: "q-1".to_owned(),
                    title: "Queue Local".to_owned(),
                    artist: "Local Artist".to_owned(),
                    duration: 200,
                    source: src_local.clone(),
                    ..Song::default()
                },
                Song {
                    id: "q-2".to_owned(),
                    title: "Queue YTM".to_owned(),
                    artist: "YTM Artist".to_owned(),
                    duration: 185,
                    source: src_ytm.clone(),
                    ..Song::default()
                },
            ];
            ui.queue_index = Some(0);
            ui.home = Home {
                newest: vec![
                    Album {
                        id: "al-l".to_owned(),
                        name: "Local LP".to_owned(),
                        artist: "Local Artist".to_owned(),
                        source: src_local.clone(),
                        ..Album::default()
                    },
                    Album {
                        id: "al-y".to_owned(),
                        name: "YTM LP".to_owned(),
                        artist: "YTM Artist".to_owned(),
                        source: src_ytm.clone(),
                        ..Album::default()
                    },
                ],
                ..Home::default()
            };
            ui.home_loaded = true;
            ui.albums = ui.home.newest.clone();
            ui.albums_loaded = true;
            ui.artists = vec![
                Artist {
                    id: "ar-l".to_owned(),
                    name: "Local Artist".to_owned(),
                    album_count: 3,
                    source: src_local.clone(),
                    ..Artist::default()
                },
                Artist {
                    id: "ar-s".to_owned(),
                    name: "Sub Artist".to_owned(),
                    album_count: 5,
                    starred: true,
                    source: src_sub.clone(),
                    ..Artist::default()
                },
            ];
            ui.artists_loaded = true;
            ui.starred = vec![
                Song {
                    id: "st-l".to_owned(),
                    title: "Local Fav".to_owned(),
                    artist: "Local Artist".to_owned(),
                    starred: true,
                    duration: 190,
                    source: src_local.clone(),
                    ..Song::default()
                },
                Song {
                    id: "st-s".to_owned(),
                    title: "Sub Fav".to_owned(),
                    artist: "Sub Artist".to_owned(),
                    starred: true,
                    duration: 220,
                    source: src_sub.clone(),
                    ..Song::default()
                },
            ];
            ui.starred_loaded = true;
            ui.playlists = vec![
                Playlist {
                    id: "pl-l".to_owned(),
                    name: "Local Mix".to_owned(),
                    song_count: 10,
                    source: src_local.clone(),
                },
                Playlist {
                    id: "pl-y".to_owned(),
                    name: "YTM Mix".to_owned(),
                    song_count: 25,
                    source: src_ytm.clone(),
                },
            ];
            ui.playlists_loaded = true;
            ui.stations = vec![Station {
                id: "rad-1".to_owned(),
                name: "SomaFM".to_owned(),
                stream_url: "https://ice.somafm.com/groove".to_owned(),
                source: src_sub.clone(),
            }];
            ui.stations_loaded = true;
            ui.search_submitted = "local".to_owned();
            ui.search_results = Found {
                artists: ui.artists.clone(),
                albums: ui.albums.clone(),
                songs: ui.starred.clone(),
            };
            ui.album_detail = Some(AlbumDetailData {
                album: ui.albums[0].clone(),
                songs: ui.starred.clone(),
            });
            ui.artist_detail = Some(ArtistDetailData {
                artist: ui.artists[0].clone(),
                albums: ui.albums.clone(),
                about: Some("Bio".to_owned()),
                top_songs: ui.starred.clone(),
            });
            ui.playlist_detail_id = Some("pl-l".to_owned());
            ui.playlist_detail_songs = ui.starred.clone();

            let mut text = TextEngine::new();
            let mut dl = DrawList::new(16384);
            let pages = [
                Page::Home,
                Page::Albums,
                Page::Artists,
                Page::Starred,
                Page::Playlists,
                Page::Radio,
                Page::Search,
                Page::AlbumDetail("al-l".to_owned()),
                Page::ArtistDetail("ar-l".to_owned()),
                Page::PlaylistDetail {
                    id: "pl-l".to_owned(),
                    name: "Local Mix".to_owned(),
                },
            ];
            for page in pages {
                ui.page = page;
                ui.build_draw_list(&mut text, &mut dl, None);
                assert!(!dl.prims.is_empty());
            }

            // Starred client filter pill + Play All emits PlaySongList with only filtered tracks.
            ui.page = Page::Starred;
            ui.build_draw_list(&mut text, &mut dl, None);
            let local_pill = ui
                .hit_regions
                .iter()
                .find(|r| {
                    matches!(
                        &r.target,
                        HitTarget::SelectSourceFilter(SourceFilterSeam::Starred, Some(pid))
                            if pid == "local:default"
                    )
                })
                .expect("starred local filter pill")
                .rect;
            ui.handle_event(WaylandEvent::PointerButton {
                button: BTN_LEFT,
                pressed: true,
                x: local_pill[0] + local_pill[2] * 0.5,
                y: local_pill[1] + local_pill[3] * 0.5,
            });
            assert_eq!(ui.starred_source_filter.as_deref(), Some("local:default"));
            ui.build_draw_list(&mut text, &mut dl, None);
            let play_all_r = ui
                .hit_regions
                .iter()
                .find(|r| {
                    matches!(
                        r.target,
                        HitTarget::PlayStarred {
                            start: 0,
                            shuffle: false
                        }
                    )
                })
                .expect("play all button")
                .rect;
            ui.handle_event(WaylandEvent::PointerButton {
                button: BTN_LEFT,
                pressed: true,
                x: play_all_r[0] + play_all_r[2] * 0.5,
                y: play_all_r[1] + play_all_r[3] * 0.5,
            });
            let actions = ui.take_actions();
            assert_eq!(
                actions,
                vec![UiAction::PlaySongList {
                    songs: vec![ui.starred[0].clone()],
                    start: 0,
                }]
            );
        }
    }

    #[test]
    fn omni_albums_and_search_filter_pills_emit_source_actions_and_monotonic_offsets() {
        let mut ui = UiState::new(ThemeKind::Atelier, 1280, 800, 1.0);
        ui.connected = true;
        ui.status = Status {
            authenticated: true,
            provider: Some("omni".to_owned()),
            profile_id: Some("omni".to_owned()),
            capabilities: BackendCapabilities::all(),
            omni_profiles: sample_omni_profiles(),
            ..Status::default()
        };
        ui.last_profile_id = Some("omni".to_owned());
        ui.last_provider = Some("omni".to_owned());
        ui.page = Page::Albums;
        ui.albums_loaded = true;

        let mut text = TextEngine::new();
        let mut dl = DrawList::new(16384);
        ui.build_draw_list(&mut text, &mut dl, None);

        // Click YT Music filter pill on Page::Albums -> emits FetchAlbums with source = Some("ytmusic:guest").
        let ytm_pill = ui
            .hit_regions
            .iter()
            .find(|r| {
                matches!(
                    &r.target,
                    HitTarget::SelectSourceFilter(SourceFilterSeam::Albums, Some(pid))
                        if pid == "ytmusic:guest"
                )
            })
            .expect("albums ytm filter pill")
            .rect;
        ui.handle_event(WaylandEvent::PointerButton {
            button: BTN_LEFT,
            pressed: true,
            x: ytm_pill[0] + ytm_pill[2] * 0.5,
            y: ytm_pill[1] + ytm_pill[3] * 0.5,
        });
        assert_eq!(ui.albums_source_filter.as_deref(), Some("ytmusic:guest"));
        assert_eq!(
            ui.take_actions(),
            vec![UiAction::FetchAlbums {
                list: "newest",
                offset: 0,
                count: ALBUMS_PAGE_SIZE,
                source: Some("ytmusic:guest".to_owned()),
            }]
        );

        // Partial page (only 12 albums returned, more = true) still advances albums_fetch_offset by ALBUMS_PAGE_SIZE.
        let partial: Vec<Album> = (0..12)
            .map(|i| Album {
                id: format!("yt-al-{i}"),
                name: format!("YT Album {i}"),
                source: make_source("ytmusic:guest", "ytmusic", "YouTube Music"),
                ..Album::default()
            })
            .collect();
        ui.handle_response(
            Response::UiAlbums {
                albums: partial,
                more: true,
            },
            None,
        );
        ui.build_draw_list(&mut text, &mut dl, None);
        ui.scroll_y = ui.max_scroll_y;
        assert_eq!(
            ui.maybe_load_more(),
            vec![UiAction::FetchAlbums {
                list: "newest",
                offset: ALBUMS_PAGE_SIZE,
                count: ALBUMS_PAGE_SIZE,
                source: Some("ytmusic:guest".to_owned()),
            }]
        );

        // Clicking All clears albums_source_filter and refetches with source = None.
        let all_pill = ui
            .hit_regions
            .iter()
            .find(|r| {
                matches!(
                    r.target,
                    HitTarget::SelectSourceFilter(SourceFilterSeam::Albums, None)
                )
            })
            .expect("albums All pill")
            .rect;
        ui.handle_event(WaylandEvent::PointerButton {
            button: BTN_LEFT,
            pressed: true,
            x: all_pill[0] + all_pill[2] * 0.5,
            y: all_pill[1] + all_pill[3] * 0.5,
        });
        assert_eq!(ui.albums_source_filter, None);
        assert_eq!(
            ui.take_actions(),
            vec![UiAction::FetchAlbums {
                list: "newest",
                offset: 0,
                count: ALBUMS_PAGE_SIZE,
                source: None,
            }]
        );

        // Page::Search filter pills emit FetchSearchPage with source = Some(...) and clear back to None.
        ui.page = Page::Search;
        ui.search_query = "ambient".to_owned();
        ui.search_submitted = "ambient".to_owned();
        ui.build_draw_list(&mut text, &mut dl, None);
        let search_local_pill = ui
            .hit_regions
            .iter()
            .find(|r| {
                matches!(
                    &r.target,
                    HitTarget::SelectSourceFilter(SourceFilterSeam::Search, Some(pid))
                        if pid == "local:default"
                )
            })
            .expect("search local pill")
            .rect;
        ui.handle_event(WaylandEvent::PointerButton {
            button: BTN_LEFT,
            pressed: true,
            x: search_local_pill[0] + search_local_pill[2] * 0.5,
            y: search_local_pill[1] + search_local_pill[3] * 0.5,
        });
        assert_eq!(ui.search_source_filter.as_deref(), Some("local:default"));
        assert!(matches!(
            ui.take_actions().as_slice(),
            [UiAction::FetchSearchPage {
                query,
                source: Some(src),
                ..
            }] if query == "ambient" && src == "local:default"
        ));

        ui.build_draw_list(&mut text, &mut dl, None);
        let search_all_pill = ui
            .hit_regions
            .iter()
            .find(|r| {
                matches!(
                    r.target,
                    HitTarget::SelectSourceFilter(SourceFilterSeam::Search, None)
                )
            })
            .expect("search All pill")
            .rect;
        ui.handle_event(WaylandEvent::PointerButton {
            button: BTN_LEFT,
            pressed: true,
            x: search_all_pill[0] + search_all_pill[2] * 0.5,
            y: search_all_pill[1] + search_all_pill[3] * 0.5,
        });
        assert_eq!(ui.search_source_filter, None);
        assert!(matches!(
            ui.take_actions().as_slice(),
            [UiAction::FetchSearchPage {
                query,
                source: None,
                ..
            }] if query == "ambient"
        ));

        // Leaving Omni mode clears all per-seam filters cleanly.
        ui.home_source_filter = Some("local:default".to_owned());
        ui.artists_source_filter = Some("subsonic:home".to_owned());
        ui.handle_response(
            Response::Status(Box::new(Status {
                authenticated: true,
                provider: Some("local".to_owned()),
                profile_id: Some("local:default".to_owned()),
                capabilities: BackendCapabilities::all(),
                omni_profiles: Vec::new(),
                ..Status::default()
            })),
            None,
        );
        assert!(!ui.is_omni_active());
        assert_eq!(ui.home_source_filter, None);
        assert_eq!(ui.artists_source_filter, None);
    }

    #[test]
    fn omni_saved_accounts_modal_switch_toggle_palette_and_layer_isolation() {
        let mut ui = UiState::new(ThemeKind::Espresso, 1280, 800, 1.0);
        ui.connected = true;
        ui.status = Status {
            authenticated: true,
            provider: Some("subsonic".to_owned()),
            profile_id: Some("subsonic:home".to_owned()),
            capabilities: BackendCapabilities::all(),
            ..Status::default()
        };
        ui.handle_response(
            Response::UiProviders {
                providers: tier1_providers(),
                active: Some("subsonic".to_owned()),
                profiles: vec![
                    ProfileSummary {
                        id: "subsonic:home".to_owned(),
                        provider: "subsonic".to_owned(),
                        label: "alice@home".to_owned(),
                        detail: "https://home.example".to_owned(),
                        paths: Vec::new(),
                    },
                    ProfileSummary {
                        id: "local:default".to_owned(),
                        provider: "local".to_owned(),
                        label: "~/Music".to_owned(),
                        detail: String::new(),
                        paths: vec!["~/Music".to_owned()],
                    },
                ],
                active_profile: Some("subsonic:home".to_owned()),
                browsers: Vec::new(),
                omni_mode: false,
                omni_excluded: Vec::new(),
            },
            None,
        );
        let _ = ui.take_actions();

        // 1. Open LoginModal -> pinned SwitchOmni & ToggleOmniProfile hit targets on LoginModal layer.
        ui.login_open = true;
        let mut text = TextEngine::new();
        let mut dl = DrawList::new(16384);
        ui.build_draw_list(&mut text, &mut dl, None);

        let omni_r = ui
            .hit_regions
            .iter()
            .find(|r| {
                r.layer == InputLayer::LoginModal && matches!(r.target, HitTarget::SwitchOmni)
            })
            .expect("pinned All Providers (Omni) row")
            .rect;
        let tog1_r = ui
            .hit_regions
            .iter()
            .find(|r| {
                r.layer == InputLayer::LoginModal
                    && matches!(r.target, HitTarget::ToggleOmniProfile(1))
            })
            .expect("saved profile omni toggle")
            .rect;

        // Click ToggleOmniProfile(1) -> optimistically excludes local:default and emits SetOmniProfile(false).
        ui.handle_event(WaylandEvent::PointerButton {
            button: BTN_LEFT,
            pressed: true,
            x: tog1_r[0] + tog1_r[2] * 0.5,
            y: tog1_r[1] + tog1_r[3] * 0.5,
        });
        assert_eq!(ui.omni_excluded, vec!["local:default".to_owned()]);
        assert_eq!(
            ui.take_actions(),
            vec![UiAction::SetOmniProfile {
                id: "local:default".to_owned(),
                enabled: false,
            }]
        );

        // Click ToggleOmniProfile(1) again -> re-includes local:default and emits SetOmniProfile(true).
        ui.handle_event(WaylandEvent::PointerButton {
            button: BTN_LEFT,
            pressed: true,
            x: tog1_r[0] + tog1_r[2] * 0.5,
            y: tog1_r[1] + tog1_r[3] * 0.5,
        });
        assert!(ui.omni_excluded.is_empty());
        assert_eq!(
            ui.take_actions(),
            vec![UiAction::SetOmniProfile {
                id: "local:default".to_owned(),
                enabled: true,
            }]
        );

        // Click SwitchOmni -> emits SwitchProfile("omni").
        ui.handle_event(WaylandEvent::PointerButton {
            button: BTN_LEFT,
            pressed: true,
            x: omni_r[0] + omni_r[2] * 0.5,
            y: omni_r[1] + omni_r[3] * 0.5,
        });
        assert_eq!(
            ui.take_actions(),
            vec![UiAction::SwitchProfile("omni".to_owned())]
        );

        // 2. Command Palette `:omni` command emits SwitchProfile("omni").
        ui.login_open = false;
        ui.login_submitting = false;
        ui.open_palette(":omni");
        let entries = ui.build_palette_entries();
        assert!(!entries.is_empty());
        assert_eq!(entries[0].label, ":omni");
        ui.execute_palette_item(0);
        assert_eq!(
            ui.take_actions(),
            vec![UiAction::SwitchProfile("omni".to_owned())]
        );

        // 3. InputLayer isolation: hovering behind LoginModal suppresses base-layer filter pills & cards.
        ui.status.provider = Some("omni".to_owned());
        ui.status.profile_id = Some("omni".to_owned());
        ui.status.omni_profiles = sample_omni_profiles();
        ui.page = Page::Albums;
        ui.albums = vec![Album {
            id: "al-iso".to_owned(),
            name: "Isolated".to_owned(),
            source: make_source("local:default", "local", "~/Music"),
            ..Album::default()
        }];
        ui.albums_loaded = true;
        ui.login_open = false;
        ui.build_draw_list(&mut text, &mut dl, None);
        let pill_r = ui
            .hit_regions
            .iter()
            .find(|r| {
                r.layer == InputLayer::Base
                    && matches!(
                        &r.target,
                        HitTarget::SelectSourceFilter(SourceFilterSeam::Albums, Some(pid))
                            if pid == "local:default"
                    )
            })
            .expect("base-layer source filter pill")
            .rect;

        // Open LoginModal, move pointer directly over the base-layer filter pill, and click.
        ui.login_open = true;
        let px = pill_r[0] + pill_r[2] * 0.5;
        let py = pill_r[1] + pill_r[3] * 0.5;
        ui.handle_event(WaylandEvent::PointerMove { x: px, y: py });
        ui.build_draw_list(&mut text, &mut dl, None);
        assert_eq!(ui.active_layer(), InputLayer::LoginModal);
        assert!(!matches!(
            ui.hit_at(px, py),
            Some(HitTarget::SelectSourceFilter(_, _))
        ));
        ui.handle_event(WaylandEvent::PointerButton {
            button: BTN_LEFT,
            pressed: true,
            x: px,
            y: py,
        });
        assert_eq!(ui.albums_source_filter, None);
    }

    #[test]
    fn cmdbar_ex_playback_theme_opacity_and_quit_commands() {
        let mut ui = UiState::new(ThemeKind::Monolith, 1280, 800, 1.0);
        ui.connected = true;

        ui.execute_cmdbar_command("play");
        ui.execute_cmdbar_command("pause");
        ui.execute_cmdbar_command("toggle");
        ui.execute_cmdbar_command("next");
        ui.execute_cmdbar_command("prev");
        assert_eq!(
            ui.take_actions(),
            vec![
                UiAction::Play,
                UiAction::Pause,
                UiAction::Toggle,
                UiAction::Next,
                UiAction::Prev,
            ]
        );

        ui.execute_cmdbar_command("theme espresso");
        assert_eq!(ui.theme, ThemeKind::Espresso);
        assert_eq!(
            ui.take_actions(),
            vec![UiAction::SaveTheme(ThemeKind::Espresso)]
        );

        ui.execute_cmdbar_command("op frosted");
        assert!((ui.opacity.content - 0.82).abs() < 1e-5);
        assert!((ui.opacity.rail - 0.90).abs() < 1e-5);
        assert!((ui.opacity.secondary - 0.88).abs() < 1e-5);
        assert_eq!(ui.take_actions(), vec![UiAction::SaveOpacity(ui.opacity)]);

        ui.execute_cmdbar_command("opacity library 75%");
        assert!((ui.opacity.content - 0.75).abs() < 1e-5);
        ui.execute_cmdbar_command("alpha queue 0.65");
        assert!((ui.opacity.secondary - 0.65).abs() < 1e-5);
        ui.execute_cmdbar_command("op sidebar 0.80");
        assert!((ui.opacity.rail - 0.80).abs() < 1e-5);
        assert_eq!(ui.take_actions().len(), 3);

        // Unknown opacity zone sets error echo without modifying opacity.
        ui.execute_cmdbar_command("op bogus 0.5");
        assert!(matches!(ui.cmdbar_echo, Some((_, _, true, _))));

        assert!(!ui.quit);
        ui.execute_cmdbar_command("q");
        assert!(ui.quit);
    }

    #[test]
    fn cmdbar_completions_cover_verbs_themes_and_opacity_zones() {
        let ui = UiState::new(ThemeKind::Monolith, 1280, 800, 1.0);

        let verbs = ui.build_cmdbar_suggestions("");
        for expected in ["play", "pause", "toggle", "next", "prev", "theme", "opacity", "op", "alpha", "q"] {
            assert!(
                verbs.iter().any(|s| s.label == expected),
                "missing Ex verb completion: {expected}"
            );
        }

        let themes = ui.build_cmdbar_suggestions("theme at");
        assert_eq!(themes.len(), 1);
        assert_eq!(themes[0].label, "Atelier");
        assert_eq!(themes[0].submit_text.as_deref(), Some("theme Atelier"));

        let op_zones = ui.build_cmdbar_suggestions("op ");
        assert!(op_zones.iter().any(|s| s.label == "frosted"));
        for zone in VELPLAY_OPACITY_ZONES {
            assert!(
                op_zones.iter().any(|s| s.label == *zone),
                "missing opacity zone completion: {zone}"
            );
        }

        let op_vals = ui.build_cmdbar_suggestions("op library ");
        assert!(
            op_vals
                .iter()
                .any(|s| s.label == "0.80" && s.submit_text.as_deref() == Some("op library 0.80"))
        );
    }

    #[test]
    fn selective_opacity_modulates_disjoint_zones_and_unfocused_dimming() {
        let mut ui = UiState::new(ThemeKind::Monolith, 1280, 800, 1.0);
        ui.connected = true;
        ui.home_loaded = true;
        ui.queue_open = true;
        let mut op = OpacityConfig::solid();
        op.set_zone("library", 0.70);
        op.set_zone("sidebar", 0.80);
        op.set_zone("queue", 0.85);
        op.set_zone("header", 0.90);
        op.set_zone("bar", 0.92);
        op.set_zone("unfocused", 0.50);
        ui.set_opacity(op);
        ui.set_focused(true);

        let mut text = TextEngine::new();
        let mut dl = DrawList::new(8192);
        ui.build_draw_list(&mut text, &mut dl, None);
        assert_eq!(ui.clear_rgba(), [0.0, 0.0, 0.0, 0.0]);

        let pal = ui.palette();
        let expected_main = to_u32(with_alpha(pal.bg, 0.70));
        let expected_sb_hdr = to_u32(with_alpha(pal.sec, 0.90));
        let expected_sb_body = to_u32(with_alpha(pal.sec, 0.80));
        let expected_queue = to_u32(with_alpha(pal.sec, 0.85));
        let expected_playbar = to_u32(with_alpha(pal.sec, 0.92));

        assert!(dl.prims.iter().any(|p| p.color0 == expected_main));
        assert!(dl.prims.iter().any(|p| p.color0 == expected_sb_hdr));
        assert!(dl.prims.iter().any(|p| p.color0 == expected_sb_body));
        assert!(dl.prims.iter().any(|p| p.color0 == expected_queue));
        assert!(dl.prims.iter().any(|p| p.color0 == expected_playbar));

        // Unfocused multiplies every zone alpha by 0.50.
        ui.set_focused(false);
        ui.build_draw_list(&mut text, &mut dl, None);
        let expected_unfocused_main = to_u32(with_alpha(pal.bg, 0.35));
        assert!(dl.prims.iter().any(|p| p.color0 == expected_unfocused_main));
    }
}
