//! `velplayd`: headless Subsonic playback, catalog RPC, IPC, and MPRIS daemon.
//!
//! Runs on a minimal single-worker Tokio runtime with zero timer wakeups while
//! paused or stopped.

mod ipc;
mod mpris;

use anyhow::Result;
use futures::future::{Either, join, join4, select};
use ipc::{Claim, Hub, IncomingRequest, Reply};
use std::collections::{HashMap, VecDeque};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::pin::pin;
use std::process::{Child, Command as Process, ExitCode, Stdio};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use velplay_core::backend::{BackendCapabilities, MusicBackend, builtin_providers};
use velplay_core::config::Config;
use velplay_core::control::{
    self, Command, CommandResolution, Dispatch, Response, Status, UiRequest, WindowCommand,
};
use velplay_core::covers;
use velplay_core::engine::{Engine, EngineOutcome};
use velplay_core::library::{MixSeed, SongSource};
use velplay_core::login::{self, AuthRequest, BackendSession, Persist, ProfileSummary};
use velplay_core::model::{AlbumList, Song, StarKind, Station};
use velplay_core::omni::OMNI_PROFILE_ID;
use tokio::sync::{Notify, mpsc};

#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

#[cfg(target_os = "linux")]
const PR_SET_THP_DISABLE: std::ffi::c_int = 41;

/// `mi_option_e::mi_option_purge_delay` in mimalloc v3.
const MI_OPTION_PURGE_DELAY: std::ffi::c_int = 15;
/// `mi_option_e::mi_option_allow_thp` in mimalloc v3.
const MI_OPTION_ALLOW_THP: std::ffi::c_int = 43;

#[cfg(target_os = "linux")]
unsafe extern "C" {
    fn prctl(option: std::ffi::c_int, ...) -> std::ffi::c_int;
}

unsafe extern "C" {
    fn mi_collect(force: bool);
    fn mi_option_set(option: std::ffi::c_int, value: std::ffi::c_long);
}

/// Tick cadence while playback, loading, mix lookup, or pause-suspend is active.
const TICK_INTERVAL: Duration = Duration::from_millis(250);
const HOME_SECTION_SIZE: usize = 16;
const ARTIST_TOP_SONGS: usize = 5;
const MAX_HOVER_WARM_SONGS: usize = 3;

fn reclaim_memory() {
    unsafe { mi_collect(true) };
}

fn main() -> ExitCode {
    #[cfg(target_os = "linux")]
    unsafe {
        prctl(
            PR_SET_THP_DISABLE,
            1 as std::ffi::c_ulong,
            0 as std::ffi::c_ulong,
            0 as std::ffi::c_ulong,
            0 as std::ffi::c_ulong,
        );
    }
    unsafe {
        mi_option_set(MI_OPTION_PURGE_DELAY, 100);
        mi_option_set(MI_OPTION_ALLOW_THP, 0);
    }

    match run_daemon() {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("velplayd: {e:#}");
            ExitCode::FAILURE
        }
    }
}

fn run_daemon() -> Result<()> {
    let Claim::Ours(hub) = ipc::claim()? else {
        return Ok(());
    };
    let config = Config::load()?;
    let engine = Engine::open()?;

    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .max_blocking_threads(4)
        .enable_all()
        .build()?;

    rt.block_on(event_loop(hub, config, engine));
    Ok(())
}

enum LoginState {
    SigningIn,
    SignedIn {
        backend: Arc<dyn MusicBackend>,
        profile_id: Option<String>,
    },
    Unavailable(String),
}

enum BufferedRequest {
    Command(Command),
    Ui(UiRequest),
}

enum UiActionResult {
    PlaySongs {
        result: std::result::Result<(String, Vec<Song>), String>,
        start: usize,
        shuffle: bool,
        reply: Reply,
    },
    PlayStation {
        result: std::result::Result<Station, String>,
        reply: Reply,
    },
    Starred {
        kind: StarKind,
        id: String,
        on: bool,
        result: std::result::Result<(), String>,
        reply: Reply,
    },
}

struct ForgottenOutcome {
    profiles: Vec<ProfileSummary>,
    active_profile: Option<String>,
    omni_mode: bool,
    omni_excluded: Vec<String>,
    next_session: Option<std::result::Result<BackendSession, String>>,
}

enum InternalEvent {
    LoginFinished(std::result::Result<BackendSession, String>),
    UiLoginFinished {
        result: std::result::Result<BackendSession, String>,
        reply: Reply,
    },
    UiOmniRebuilt {
        result: std::result::Result<BackendSession, String>,
        reclaim: bool,
        reply: Reply,
    },
    UiProfileForgotten {
        id: String,
        result: std::result::Result<ForgottenOutcome, String>,
        reply: Reply,
    },
    EngineOutcome(EngineOutcome),
    CommandResolved(CommandResolution, Reply),
    UiAction(UiActionResult),
    NowPlayingCover { id: String, path: Option<PathBuf> },
}

enum LoopEvent {
    Incoming(Option<ipc::Incoming>),
    Internal(Option<Box<InternalEvent>>),
}

struct WarmQueueState {
    backend: Option<Arc<dyn MusicBackend>>,
    generation: u64,
    songs: VecDeque<Song>,
    closed: bool,
}

struct WarmQueue {
    state: Mutex<WarmQueueState>,
    notify: Notify,
}

/// Bounded single-concurrency background warmer for cursor-hover prefetching.
///
/// Runs strictly one `MusicBackend::warm_song` at a time so moving the cursor
/// across track lists never spawns a burst of subprocesses (e.g. `yt-dlp`).
struct WarmCoordinator {
    queue: Arc<WarmQueue>,
}

impl WarmCoordinator {
    fn spawn() -> Self {
        let queue = Arc::new(WarmQueue {
            state: Mutex::new(WarmQueueState {
                backend: None,
                generation: 0,
                songs: VecDeque::new(),
                closed: false,
            }),
            notify: Notify::new(),
        });
        tokio::spawn(warm_worker(Arc::clone(&queue)));
        Self { queue }
    }

    fn set_backend(&self, backend: Option<Arc<dyn MusicBackend>>) {
        let mut state = self.queue.state.lock().unwrap_or_else(|e| e.into_inner());
        state.generation = state.generation.wrapping_add(1);
        state.backend = backend;
        state.songs.clear();
    }

    fn enqueue_hover(&self, songs: Vec<Song>) {
        let mut deduped = VecDeque::with_capacity(songs.len().min(MAX_HOVER_WARM_SONGS));
        for song in songs {
            if deduped.len() >= MAX_HOVER_WARM_SONGS {
                break;
            }
            if !deduped.iter().any(|existing: &Song| existing.id == song.id) {
                deduped.push_back(song);
            }
        }
        let should_notify = {
            let mut state = self.queue.state.lock().unwrap_or_else(|e| e.into_inner());
            if state.closed {
                return;
            }
            state.songs = deduped;
            state.backend.is_some() && !state.songs.is_empty()
        };
        if should_notify {
            self.queue.notify.notify_one();
        }
    }
}

impl Drop for WarmCoordinator {
    fn drop(&mut self) {
        {
            let mut state = self.queue.state.lock().unwrap_or_else(|e| e.into_inner());
            state.closed = true;
            state.backend = None;
            state.songs.clear();
        }
        self.queue.notify.notify_one();
    }
}

async fn warm_worker(queue: Arc<WarmQueue>) {
    loop {
        let next = {
            let mut state = queue.state.lock().unwrap_or_else(|e| e.into_inner());
            if state.closed {
                return;
            }
            if let Some(backend) = state.backend.clone() {
                state
                    .songs
                    .pop_front()
                    .map(|song| (backend, state.generation, song))
            } else {
                None
            }
        };

        if let Some((backend, _generation, song)) = next {
            let _ = backend.warm_song(&song).await;
        } else {
            queue.notify.notified().await;
        }
    }
}

struct Daemon {
    hub: Arc<Hub>,
    config: Arc<Config>,
    engine: Engine,
    login: LoginState,
    warmer: WarmCoordinator,
    buffered: Vec<(BufferedRequest, Reply)>,
    internal_tx: mpsc::Sender<InternalEvent>,
    /// Cached `(cover_art_id, resolved_path)` for the active track so `publish()`
    /// never touches the filesystem.
    now_playing_cover: Option<(String, Option<PathBuf>)>,
    /// Spawned UI children kept for non-blocking `try_wait()` reaping.
    ui_children: Vec<Child>,
}

async fn event_loop(hub: Arc<Hub>, config: Config, engine: Engine) {
    let (incoming_tx, mut incoming_rx) = mpsc::channel::<ipc::Incoming>(64);
    let (internal_tx, mut internal_rx) = mpsc::channel::<InternalEvent>(64);
    let config = Arc::new(config);

    let mut daemon = Daemon {
        hub: Arc::clone(&hub),
        config: Arc::clone(&config),
        engine,
        login: LoginState::SigningIn,
        warmer: WarmCoordinator::spawn(),
        buffered: Vec::new(),
        internal_tx: internal_tx.clone(),
        now_playing_cover: None,
        ui_children: Vec::new(),
    };

    daemon.publish();
    hub.spawn_socket(incoming_tx.clone());
    tokio::spawn(mpris::serve(incoming_tx, hub.subscribe()));

    tokio::spawn(async move {
        let outcome = auto_login(config).await;
        let _ = internal_tx.send(InternalEvent::LoginFinished(outcome)).await;
    });

    let mut next_tick = daemon
        .engine
        .needs_tick()
        .then(|| tokio::time::Instant::now() + TICK_INTERVAL);
    let mut was_active = next_tick.is_some();

    loop {
        let deadline = next_tick;
        let mut tick_fut = pin!(async move {
            if let Some(deadline) = deadline {
                tokio::time::sleep_until(deadline).await;
            } else {
                std::future::pending::<()>().await;
            }
        });
        let mut next_event = pin!(async {
            match select(pin!(incoming_rx.recv()), pin!(internal_rx.recv())).await {
                Either::Left((incoming, _)) => LoopEvent::Incoming(incoming),
                Either::Right((internal, _)) => LoopEvent::Internal(internal.map(Box::new)),
            }
        });

        match select(next_event.as_mut(), tick_fut.as_mut()).await {
            Either::Left((LoopEvent::Incoming(Some((req, reply))), _)) => {
                if daemon.handle_incoming(req, reply).await {
                    break;
                }
            }
            Either::Left((LoopEvent::Incoming(None) | LoopEvent::Internal(None), _)) => break,
            Either::Left((LoopEvent::Internal(Some(ev)), _)) => {
                daemon.handle_internal(*ev);
            }
            Either::Right(((), _)) => {
                next_tick = None;
                daemon.on_tick();
            }
        }

        if daemon.engine.needs_tick() {
            next_tick.get_or_insert_with(|| tokio::time::Instant::now() + TICK_INTERVAL);
            was_active = true;
        } else {
            next_tick = None;
            if std::mem::replace(&mut was_active, false) {
                reclaim_memory();
            }
        }
    }

    daemon.engine.shutdown();
    daemon.hub.close();
}

async fn auto_login(config: Arc<Config>) -> std::result::Result<BackendSession, String> {
    let session = login::auto_connect(&config)
        .await
        .map_err(|e| format!("{e:#}"))?;
    if let Some(warning) = &session.warning {
        eprintln!("velplayd: {warning}");
    }
    Ok(session)
}

fn build_auth_request(
    provider: Option<&str>,
    url: String,
    paths: Vec<String>,
    username: String,
    password: String,
    browser: Option<String>,
) -> std::result::Result<AuthRequest, String> {
    let provider_id = provider
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("subsonic");
    if !builtin_providers().iter().any(|p| p.id == provider_id) {
        return Err(format!("unsupported provider: {provider_id}"));
    }
    match provider_id {
        "subsonic" => Ok(AuthRequest::Subsonic {
            server: url,
            username,
            password,
        }),
        "local" => {
            let explicit: Vec<PathBuf> = paths
                .into_iter()
                .filter_map(|p| {
                    let trimmed = p.trim();
                    if trimmed.is_empty() {
                        None
                    } else {
                        #[cfg(feature = "backend-local")]
                        {
                            Some(velplay_core::local::expand_path(trimmed))
                        }
                        #[cfg(not(feature = "backend-local"))]
                        {
                            Some(PathBuf::from(trimmed))
                        }
                    }
                })
                .collect();
            let parsed_paths = if !explicit.is_empty() {
                explicit
            } else {
                #[cfg(feature = "backend-local")]
                {
                    velplay_core::local::parse_paths(&url)
                }
                #[cfg(not(feature = "backend-local"))]
                {
                    let trimmed = url.trim();
                    if trimmed.is_empty() {
                        Vec::new()
                    } else {
                        vec![PathBuf::from(trimmed)]
                    }
                }
            };
            if parsed_paths.is_empty() {
                return Err("music directory path is required".to_owned());
            }
            Ok(AuthRequest::Local {
                paths: parsed_paths,
            })
        }
        "jellyfin" => Ok(AuthRequest::Jellyfin {
            server: url,
            username,
            password,
        }),
        "plex" => Ok(AuthRequest::Plex {
            server: url,
            token: password,
            section_id: None,
        }),
        "radio" => Ok(AuthRequest::Radio {
            api_url: if url.trim().is_empty() {
                None
            } else {
                Some(url)
            },
        }),
        "ytmusic" => {
            let u = url.trim();
            let cookies_path = if u.is_empty() {
                None
            } else {
                Some(u.to_owned())
            };
            let p = password.trim();
            let cookie_header = if p.is_empty() {
                None
            } else {
                Some(p.to_owned())
            };
            let browser = browser
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
            Ok(AuthRequest::YtMusic {
                cookies_path,
                cookie_header,
                browser,
                yt_dlp: None,
            })
        }
        other => Err(format!("unsupported provider: {other}")),
    }
}

fn is_omni_login(login: &LoginState) -> bool {
    matches!(
        login,
        LoginState::SignedIn {
            backend,
            profile_id,
        } if backend.id() == OMNI_PROFILE_ID || profile_id.as_deref() == Some(OMNI_PROFILE_ID)
    )
}

fn live_child_backends(login: &LoginState) -> HashMap<String, Arc<dyn MusicBackend>> {
    let LoginState::SignedIn {
        backend,
        profile_id,
    } = login
    else {
        return HashMap::new();
    };
    let children = backend.child_backends();
    if !children.is_empty() {
        return children;
    }
    let mut map = HashMap::new();
    if let Some(pid) = profile_id
        && pid != OMNI_PROFILE_ID
    {
        map.insert(pid.clone(), Arc::clone(backend));
    }
    map
}

fn providers_response(login: &LoginState) -> Response {
    let (profiles, saved_active) = login::list_profiles();
    let (omni_mode, omni_excluded) = login::omni_state();
    providers_response_with(login, profiles, saved_active, omni_mode, omni_excluded)
}

fn providers_response_with(
    login: &LoginState,
    profiles: Vec<ProfileSummary>,
    saved_active: Option<String>,
    omni_mode: bool,
    omni_excluded: Vec<String>,
) -> Response {
    let (active, live_profile) = match login {
        LoginState::SignedIn {
            backend,
            profile_id,
        } => (Some(backend.id().to_owned()), profile_id.clone()),
        LoginState::SigningIn | LoginState::Unavailable(_) => (None, None),
    };
    let in_omni = is_omni_login(login);
    let active_profile = if in_omni {
        Some(OMNI_PROFILE_ID.to_owned())
    } else {
        saved_active.or(live_profile)
    };
    Response::UiProviders {
        providers: builtin_providers(),
        active,
        profiles,
        active_profile,
        browsers: login::available_browsers(),
        omni_mode: in_omni || omni_mode,
        omni_excluded,
    }
}

fn stamp_login_status(login: &LoginState, status: &mut Status) {
    match login {
        LoginState::SignedIn {
            backend,
            profile_id,
        } => {
            status.authenticated = true;
            status.provider = Some(backend.display_name().to_owned());
            status.profile_id = profile_id.clone();
            status.capabilities = backend.capabilities();
            status.omni_profiles = backend.omni_profiles();
        }
        LoginState::SigningIn | LoginState::Unavailable(_) => {
            status.authenticated = false;
            status.provider = None;
            status.profile_id = None;
            status.capabilities = BackendCapabilities::default();
            status.omni_profiles.clear();
        }
    }
}

impl Daemon {
    /// Returns `true` when the daemon should exit (`WindowCommand::Quit`).
    async fn handle_incoming(&mut self, request: IncomingRequest, reply: Reply) -> bool {
        self.reap_ui_children();
        match request {
            IncomingRequest::Window(WindowCommand::Show) => {
                match spawn_ui() {
                    Ok(child) => {
                        self.ui_children.push(child);
                        reply.send(Response::Ok { message: None });
                    }
                    Err(e) => {
                        eprintln!("velplayd: {e:#}");
                        reply.send(Response::error(format!("{e:#}")));
                    }
                }
                false
            }
            IncomingRequest::Window(WindowCommand::Hide) => {
                reply.send(Response::Ok { message: None });
                false
            }
            IncomingRequest::Window(WindowCommand::Quit) => {
                self.engine.shutdown();
                reply.send_and_ack(Response::ok("quitting")).await;
                self.hub.close();
                true
            }
            IncomingRequest::Command(cmd) => {
                self.handle_command(cmd, reply);
                false
            }
            IncomingRequest::Ui(ui) => {
                self.handle_ui(ui, reply);
                false
            }
        }
    }

    fn replay_buffered(&mut self) {
        let buffered = std::mem::take(&mut self.buffered);
        for (req, reply) in buffered {
            if reply.is_closed() {
                continue;
            }
            match req {
                BufferedRequest::Command(cmd) => self.handle_command(cmd, reply),
                BufferedRequest::Ui(ui) => self.handle_ui(ui, reply),
            }
        }
    }

    fn handle_internal(&mut self, event: InternalEvent) {
        match event {
            InternalEvent::LoginFinished(Ok(session)) => {
                if matches!(self.login, LoginState::SignedIn { .. }) {
                    return;
                }
                self.warmer.set_backend(Some(Arc::clone(&session.backend)));
                self.login = LoginState::SignedIn {
                    backend: session.backend,
                    profile_id: session.profile_id,
                };
                self.replay_buffered();
                self.sync_after_step();
            }
            InternalEvent::LoginFinished(Err(reason)) => {
                if matches!(self.login, LoginState::SignedIn { .. }) {
                    return;
                }
                eprintln!("velplayd: {reason}");
                self.warmer.set_backend(None);
                self.login = LoginState::Unavailable(reason);
                self.replay_buffered();
                self.publish();
            }
            InternalEvent::UiLoginFinished { result, reply } => match result {
                Ok(session) => {
                    let was_omni = is_omni_login(&self.login);
                    let now_omni = session.backend.id() == OMNI_PROFILE_ID
                        || session.profile_id.as_deref() == Some(OMNI_PROFILE_ID);
                    self.warmer.set_backend(Some(Arc::clone(&session.backend)));
                    self.login = LoginState::SignedIn {
                        backend: session.backend,
                        profile_id: session.profile_id,
                    };
                    self.now_playing_cover = None;
                    if was_omni && !now_omni {
                        reclaim_memory();
                    }
                    self.replay_buffered();
                    self.sync_after_step();
                    reply.send(Response::Ok {
                        message: session.warning,
                    });
                }
                Err(message) => {
                    self.publish();
                    reply.send(Response::error(message));
                }
            },
            InternalEvent::UiOmniRebuilt {
                result,
                reclaim,
                reply,
            } => match result {
                Ok(session) => {
                    if let Some(warning) = &session.warning {
                        eprintln!("velplayd: {warning}");
                    }
                    self.warmer.set_backend(Some(Arc::clone(&session.backend)));
                    self.login = LoginState::SignedIn {
                        backend: session.backend,
                        profile_id: session.profile_id,
                    };
                    self.now_playing_cover = None;
                    if reclaim {
                        reclaim_memory();
                    }
                    self.sync_after_step();
                    reply.send(providers_response(&self.login));
                }
                Err(message) => {
                    self.publish();
                    reply.send(Response::error(message));
                }
            },
            InternalEvent::UiProfileForgotten { id, result, reply } => match result {
                Ok(outcome) => {
                    match outcome.next_session {
                        Some(Ok(session)) => {
                            if let Some(warning) = &session.warning {
                                eprintln!("velplayd: {warning}");
                            }
                            self.warmer.set_backend(Some(Arc::clone(&session.backend)));
                            self.login = LoginState::SignedIn {
                                backend: session.backend,
                                profile_id: session.profile_id,
                            };
                            self.now_playing_cover = None;
                            reclaim_memory();
                            self.sync_after_step();
                        }
                        Some(Err(reason)) => {
                            self.warmer.set_backend(None);
                            self.login = LoginState::Unavailable(reason);
                            self.now_playing_cover = None;
                            reclaim_memory();
                            self.publish();
                        }
                        None => {
                            let mut cleared_active = false;
                            if let LoginState::SignedIn { profile_id, .. } = &mut self.login
                                && profile_id.as_deref() == Some(id.as_str())
                            {
                                *profile_id = None;
                                cleared_active = true;
                            }
                            reclaim_memory();
                            if cleared_active {
                                self.publish();
                            }
                        }
                    }
                    reply.send(providers_response_with(
                        &self.login,
                        outcome.profiles,
                        outcome.active_profile,
                        outcome.omni_mode,
                        outcome.omni_excluded,
                    ));
                }
                Err(message) => reply.send(Response::error(message)),
            },
            InternalEvent::EngineOutcome(outcome) => {
                self.engine.apply(outcome);
                self.sync_after_step();
            }
            InternalEvent::CommandResolved(resolution, reply) => {
                let outcome = control::finish(resolution, &mut self.engine);
                reply.send(outcome.response);
                self.sync_after_step();
            }
            InternalEvent::UiAction(action) => {
                self.finish_ui_action(action);
                self.sync_after_step();
            }
            InternalEvent::NowPlayingCover { id, path } => {
                if self
                    .now_playing_cover
                    .as_ref()
                    .is_some_and(|(current_id, _)| current_id == &id)
                {
                    self.now_playing_cover = Some((id, path));
                    self.publish();
                }
            }
        }
    }

    fn on_tick(&mut self) {
        self.reap_ui_children();
        self.engine.tick();
        self.sync_after_step();
    }

    fn handle_command(&mut self, cmd: Command, reply: Reply) {
        let backend = match &self.login {
            LoginState::SigningIn => {
                self.buffered.retain(|(_, r)| !r.is_closed());
                self.buffered.push((BufferedRequest::Command(cmd), reply));
                return;
            }
            LoginState::Unavailable(reason) => {
                if matches!(cmd, Command::Queue) {
                    reply.send(Response::Queue(self.engine.queue().clone()));
                } else {
                    reply.send(Response::error(reason.clone()));
                }
                return;
            }
            LoginState::SignedIn { backend, .. } => Arc::clone(backend),
        };

        match control::dispatch(cmd, &mut self.engine) {
            Dispatch::Done(outcome) => {
                reply.send(outcome.response);
                self.sync_after_step();
            }
            Dispatch::Pending(pending) => {
                let tx = self.internal_tx.clone();
                tokio::spawn(async move {
                    let resolution = pending.resolve_backend(backend).await;
                    let _ = tx
                        .send(InternalEvent::CommandResolved(resolution, reply))
                        .await;
                });
            }
        }
    }

    fn handle_ui(&mut self, request: UiRequest, reply: Reply) {
        if matches!(request, UiRequest::UiMeter) {
            let m = self.engine.meter();
            reply.send(Response::UiMeter {
                left: m.left,
                right: m.right,
                bands: m.bands,
            });
            return;
        }

        if matches!(request, UiRequest::UiProviders) {
            reply.send(providers_response(&self.login));
            return;
        }

        if let UiRequest::UiWarmSongs { songs } = request {
            if let LoginState::SignedIn { backend, .. } = &self.login
                && backend.capabilities().warm_prefetch
            {
                self.warmer.enqueue_hover(songs);
            }
            reply.send(Response::Ok { message: None });
            return;
        }

        if let UiRequest::UiLogin {
            provider,
            url,
            paths,
            username,
            password,
            remember,
            browser,
        } = request
        {
            let mut auth = match build_auth_request(
                provider.as_deref(),
                url,
                paths,
                username,
                password,
                browser,
            ) {
                Ok(auth) => auth,
                Err(message) => {
                    reply.send(Response::error(message));
                    return;
                }
            };
            if let AuthRequest::YtMusic { ref mut yt_dlp, .. } = auth
                && yt_dlp.is_none()
            {
                *yt_dlp = self
                    .config
                    .provider_config("ytmusic")
                    .and_then(|t| t.get("yt_dlp"))
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned);
            }
            let was_omni = is_omni_login(&self.login);
            let mut existing = if was_omni {
                live_child_backends(&self.login)
            } else {
                HashMap::new()
            };
            let config = Arc::clone(&self.config);
            let tx = self.internal_tx.clone();
            let persist = if remember {
                Persist::Remember
            } else {
                Persist::Forget
            };
            tokio::spawn(async move {
                let result = async move {
                    let session = login::connect(auth, persist)
                        .await
                        .map_err(|e| format!("{e:#}"))?;
                    if was_omni
                        && let Some(new_id) = session.profile_id.clone()
                    {
                        let mut warnings = Vec::new();
                        if let Some(w) = session.warning {
                            warnings.push(w);
                        }
                        existing.insert(new_id, Arc::clone(&session.backend));
                        match login::connect_omni(&config, existing, true).await {
                            Ok(mut omni_session) => {
                                if let Some(w) = omni_session.warning.take() {
                                    warnings.push(w);
                                }
                                omni_session.warning =
                                    (!warnings.is_empty()).then(|| warnings.join("; "));
                                return Ok(omni_session);
                            }
                            Err(err) => {
                                warnings.push(format!("couldn't refresh All Providers mode: {err:#}"));
                                return Ok(BackendSession {
                                    backend: session.backend,
                                    warning: Some(warnings.join("; ")),
                                    profile_id: session.profile_id,
                                });
                            }
                        }
                    }
                    Ok(session)
                }
                .await;
                let _ = tx
                    .send(InternalEvent::UiLoginFinished { result, reply })
                    .await;
            });
            return;
        }

        if let UiRequest::UiSwitchProfile { id } = request {
            let config = Arc::clone(&self.config);
            let tx = self.internal_tx.clone();
            if id == OMNI_PROFILE_ID {
                let existing = live_child_backends(&self.login);
                tokio::spawn(async move {
                    let result = login::connect_omni(&config, existing, true)
                        .await
                        .map_err(|e| format!("{e:#}"));
                    let _ = tx
                        .send(InternalEvent::UiLoginFinished { result, reply })
                        .await;
                });
            } else {
                tokio::spawn(async move {
                    let result = login::connect_profile(&id, &config)
                        .await
                        .map_err(|e| format!("{e:#}"));
                    let _ = tx
                        .send(InternalEvent::UiLoginFinished { result, reply })
                        .await;
                });
            }
            return;
        }

        if let UiRequest::UiSetOmniProfile { id, enabled } = request {
            let was_omni = is_omni_login(&self.login);
            if !enabled && was_omni {
                let (profiles, _) = login::list_profiles();
                let (_, excluded) = login::omni_state();
                let remaining = profiles
                    .iter()
                    .filter(|p| p.id != id && !excluded.iter().any(|ex| ex == &p.id))
                    .count();
                if remaining == 0 {
                    reply.send(Response::error(
                        "At least one provider must stay enabled in Omni mode",
                    ));
                    return;
                }
            }
            if let Err(e) = login::set_omni_profile_enabled(&id, enabled) {
                reply.send(Response::error(format!("{e:#}")));
                return;
            }
            if !was_omni {
                reply.send(providers_response(&self.login));
                return;
            }
            let mut existing = live_child_backends(&self.login);
            if !enabled {
                existing.remove(&id);
            }
            let config = Arc::clone(&self.config);
            let tx = self.internal_tx.clone();
            tokio::spawn(async move {
                let result = login::connect_omni(&config, existing, true)
                    .await
                    .map_err(|e| format!("{e:#}"));
                let _ = tx
                    .send(InternalEvent::UiOmniRebuilt {
                        result,
                        reclaim: !enabled,
                        reply,
                    })
                    .await;
            });
            return;
        }

        if let UiRequest::UiForgetProfile { id } = request {
            let was_omni = is_omni_login(&self.login);
            let existing = if was_omni {
                let mut map = live_child_backends(&self.login);
                map.remove(&id);
                map
            } else {
                HashMap::new()
            };
            let config = Arc::clone(&self.config);
            let tx = self.internal_tx.clone();
            tokio::spawn(async move {
                let result = async {
                    let (profiles, active_profile) = login::forget_profile(&id)
                        .await
                        .map_err(|e| format!("{e:#}"))?;
                    let (omni_mode, omni_excluded) = login::omni_state();
                    let next_session = if was_omni {
                        let remaining_enabled = profiles
                            .iter()
                            .filter(|p| !omni_excluded.iter().any(|ex| ex == &p.id))
                            .count();
                        if remaining_enabled > 0 {
                            Some(
                                login::connect_omni(&config, existing, true)
                                    .await
                                    .map_err(|e| format!("{e:#}")),
                            )
                        } else if let Some(fallback_id) = active_profile
                            .as_deref()
                            .or_else(|| profiles.first().map(|p| p.id.as_str()))
                        {
                            Some(
                                login::connect_profile(fallback_id, &config)
                                    .await
                                    .map_err(|e| format!("{e:#}")),
                            )
                        } else {
                            Some(Err(
                                "no saved profiles remaining; sign in required".to_owned(),
                            ))
                        }
                    } else {
                        None
                    };
                    let (profiles, active_profile, omni_mode, omni_excluded) =
                        if next_session.is_some() {
                            let (p, a) = login::list_profiles();
                            let (m, ex) = login::omni_state();
                            (p, a, m, ex)
                        } else {
                            (profiles, active_profile, omni_mode, omni_excluded)
                        };
                    Ok(ForgottenOutcome {
                        profiles,
                        active_profile,
                        omni_mode,
                        omni_excluded,
                        next_session,
                    })
                }
                .await;
                let _ = tx
                    .send(InternalEvent::UiProfileForgotten { id, result, reply })
                    .await;
            });
            return;
        }

        let backend = match &self.login {
            LoginState::SigningIn => {
                self.buffered.retain(|(_, r)| !r.is_closed());
                self.buffered.push((BufferedRequest::Ui(request), reply));
                return;
            }
            LoginState::Unavailable(reason) => {
                if matches!(request, UiRequest::UiQueue) {
                    reply.send(self.ui_queue_response());
                } else {
                    reply.send(Response::error(reason.clone()));
                }
                return;
            }
            LoginState::SignedIn { backend, .. } => Arc::clone(backend),
        };

        match request {
            UiRequest::UiQueue => {
                reply.send(self.ui_queue_response());
            }
            UiRequest::UiPlaySongList { songs, start } => {
                if songs.is_empty() {
                    reply.send(Response::error("nothing to play"));
                } else {
                    let idx = start.min(songs.len() - 1);
                    let title = songs[idx].title.clone();
                    self.engine.play_list(songs, idx);
                    reply.send(Response::ok(format!("playing {title}")));
                    self.sync_after_step();
                }
            }
            UiRequest::UiPlayAlbum { id, start, shuffle } => {
                let tx = self.internal_tx.clone();
                tokio::spawn(async move {
                    let result = backend
                        .album(&id)
                        .await
                        .map(|(album, songs)| (album.name, songs))
                        .map_err(|e| format!("{e:#}"));
                    let _ = tx
                        .send(InternalEvent::UiAction(UiActionResult::PlaySongs {
                            result,
                            start,
                            shuffle,
                            reply,
                        }))
                        .await;
                });
            }
            UiRequest::UiPlayPlaylist { id, start, shuffle } => {
                let tx = self.internal_tx.clone();
                tokio::spawn(async move {
                    let result = backend
                        .playlist_songs(&id)
                        .await
                        .map(|songs| ("playlist".to_owned(), songs))
                        .map_err(|e| format!("{e:#}"));
                    let _ = tx
                        .send(InternalEvent::UiAction(UiActionResult::PlaySongs {
                            result,
                            start,
                            shuffle,
                            reply,
                        }))
                        .await;
                });
            }
            UiRequest::UiPlayStarred { start, shuffle } => {
                let tx = self.internal_tx.clone();
                tokio::spawn(async move {
                    let result = backend
                        .starred()
                        .await
                        .map(|found| ("starred songs".to_owned(), found.songs))
                        .map_err(|e| format!("{e:#}"));
                    let _ = tx
                        .send(InternalEvent::UiAction(UiActionResult::PlaySongs {
                            result,
                            start,
                            shuffle,
                            reply,
                        }))
                        .await;
                });
            }
            UiRequest::UiPlayStation { id } => {
                let tx = self.internal_tx.clone();
                tokio::spawn(async move {
                    let result = match backend.stations().await {
                        Ok(stations) => stations
                            .into_iter()
                            .find(|s| s.id == id)
                            .ok_or_else(|| format!("station {id:?} not found")),
                        Err(e) => Err(format!("{e:#}")),
                    };
                    let _ = tx
                        .send(InternalEvent::UiAction(UiActionResult::PlayStation {
                            result,
                            reply,
                        }))
                        .await;
                });
            }
            UiRequest::UiStar { kind, id, on } => {
                let tx = self.internal_tx.clone();
                tokio::spawn(async move {
                    let result = backend
                        .set_starred(kind, &id, on)
                        .await
                        .map_err(|e| format!("{e:#}"));
                    let _ = tx
                        .send(InternalEvent::UiAction(UiActionResult::Starred {
                            kind,
                            id,
                            on,
                            result,
                            reply,
                        }))
                        .await;
                });
            }
            UiRequest::UiEnqueueSongs { songs, next } => {
                self.engine.enqueue(songs, next);
                self.sync_after_step();
                reply.send(Response::Ok { message: None });
            }
            UiRequest::UiEnqueueAlbum { id, next } => {
                self.engine.enqueue_from(SongSource::Album(id), next);
                self.sync_after_step();
                reply.send(Response::Ok { message: None });
            }
            UiRequest::UiEnqueuePlaylist { id, next } => {
                self.engine.enqueue_from(SongSource::Playlist(id), next);
                self.sync_after_step();
                reply.send(Response::Ok { message: None });
            }
            UiRequest::UiToggleMix => {
                if self.engine.queue().mix.is_some() || self.engine.mix_loading() {
                    self.engine.stop_mix();
                    self.sync_after_step();
                    reply.send(Response::ok("endless mix off"));
                } else if let Some(song) = self.engine.current_song().cloned() {
                    self.engine.start_mix(MixSeed::song(&song));
                    self.sync_after_step();
                    reply.send(Response::ok("starting endless mix"));
                } else {
                    reply.send(Response::error("nothing playing to start mix from"));
                }
            }
            UiRequest::UiLogin { .. }
            | UiRequest::UiMeter
            | UiRequest::UiProviders
            | UiRequest::UiSwitchProfile { .. }
            | UiRequest::UiForgetProfile { .. }
            | UiRequest::UiSetOmniProfile { .. }
            | UiRequest::UiWarmSongs { .. } => {
                unreachable!("handled before login check")
            }
            read_only => {
                tokio::spawn(async move {
                    let response = handle_ui_query(backend, read_only).await;
                    reply.send(response);
                });
            }
        }
    }

    fn finish_ui_action(&mut self, action: UiActionResult) {
        match action {
            UiActionResult::PlaySongs {
                result: Ok((name, songs)),
                start,
                shuffle,
                reply,
            } => {
                if songs.is_empty() {
                    reply.send(Response::error(format!("{name} has no tracks")));
                } else if shuffle {
                    self.engine.play_shuffled(songs);
                    reply.send(Response::ok(format!("shuffling {name}")));
                } else {
                    let idx = start.min(songs.len() - 1);
                    self.engine.play_list(songs, idx);
                    reply.send(Response::ok(format!("playing {name}")));
                }
            }
            UiActionResult::PlaySongs {
                result: Err(err),
                reply,
                ..
            }
            | UiActionResult::PlayStation {
                result: Err(err),
                reply,
            }
            | UiActionResult::Starred {
                result: Err(err),
                reply,
                ..
            } => reply.send(Response::error(err)),
            UiActionResult::PlayStation {
                result: Ok(station),
                reply,
            } => {
                let name = station.name.clone();
                self.engine.play_station(station);
                reply.send(Response::ok(format!("playing {name}")));
            }
            UiActionResult::Starred {
                kind,
                id,
                on,
                result: Ok(()),
                reply,
            } => {
                if kind == StarKind::Song {
                    self.engine.mark_starred(&id, on);
                }
                reply.send(Response::Ok { message: None });
            }
        }
    }

    fn ui_queue_response(&self) -> Response {
        Response::UiQueue {
            songs: self.engine.queue().songs.clone(),
            index: self.engine.queue().index,
            repeat: self.engine.queue().repeat,
            mix: self.engine.queue().mix.clone(),
            position: self.engine.position().as_secs_f64(),
            state: self.engine.state(),
            volume: (self.engine.volume() * 100.0).round() as u8,
            muted: self.engine.muted(),
        }
    }

    fn sync_after_step(&mut self) {
        let effects = self.engine.take_effects();
        if let LoginState::SignedIn { backend, .. } = &self.login {
            for effect in effects {
                let backend = Arc::clone(backend);
                let tx = self.internal_tx.clone();
                tokio::spawn(async move {
                    if let Some(outcome) = effect.run_backend(backend).await {
                        let _ = tx.send(InternalEvent::EngineOutcome(outcome)).await;
                    }
                });
            }
        }

        for notice in self.engine.take_notices() {
            if notice.error {
                eprintln!("velplayd: {}", notice.text);
            }
        }

        self.ensure_now_playing_cover();
        self.publish();
    }

    fn ensure_now_playing_cover(&mut self) {
        let Some(cover_id) = self
            .engine
            .current_song()
            .and_then(|song| song.cover_art.as_deref())
        else {
            self.now_playing_cover = None;
            return;
        };

        if self
            .now_playing_cover
            .as_ref()
            .is_some_and(|(cached_id, _)| cached_id == cover_id)
        {
            return;
        }

        let LoginState::SignedIn { backend, .. } = &self.login else {
            return;
        };

        let id = cover_id.to_owned();
        self.now_playing_cover = Some((id.clone(), None));
        let backend = Arc::clone(backend);
        let tx = self.internal_tx.clone();
        tokio::spawn(async move {
            let path = covers::fetch_from(backend.as_ref(), &id).await.ok();
            let _ = tx.send(InternalEvent::NowPlayingCover { id, path }).await;
        });
    }

    fn publish(&self) {
        let mut status = self.engine.status();
        stamp_login_status(&self.login, &mut status);
        if let Some(cover_id) = status.song.as_ref().and_then(|s| s.cover_art.as_deref())
            && let Some((cached_id, path)) = &self.now_playing_cover
            && cached_id == cover_id
        {
            status.cover = path.clone();
        }
        self.hub.publish(status, self.engine.seeks());
    }

    fn reap_ui_children(&mut self) {
        self.ui_children
            .retain_mut(|child| matches!(child.try_wait(), Ok(None)));
    }
}

async fn handle_ui_query(backend: Arc<dyn MusicBackend>, request: UiRequest) -> Response {
    match request {
        UiRequest::UiHome { source } => {
            let src = source.as_deref();
            let (r_newest, r_recent, r_frequent, r_random) = join4(
                backend.album_list_filtered(AlbumList::Newest, HOME_SECTION_SIZE, 0, src),
                backend.album_list_filtered(AlbumList::Recent, HOME_SECTION_SIZE, 0, src),
                backend.album_list_filtered(AlbumList::Frequent, HOME_SECTION_SIZE, 0, src),
                backend.album_list_filtered(AlbumList::Random, HOME_SECTION_SIZE, 0, src),
            )
            .await;
            if let (Err(err), Err(_), Err(_), Err(_)) = (&r_newest, &r_recent, &r_frequent, &r_random)
            {
                return Response::error(format!("{err:#}"));
            }
            Response::UiHome {
                newest: r_newest.map(|(a, _)| a).unwrap_or_default(),
                recent: r_recent.map(|(a, _)| a).unwrap_or_default(),
                frequent: r_frequent.map(|(a, _)| a).unwrap_or_default(),
                random: r_random.map(|(a, _)| a).unwrap_or_default(),
            }
        }
        UiRequest::UiArtists => match backend.artists().await {
            Ok(artists) => Response::UiArtists { artists },
            Err(e) => Response::error(format!("{e:#}")),
        },
        UiRequest::UiAlbums {
            list,
            offset,
            count,
            source,
        } => match backend
            .album_list_filtered(list, count, offset, source.as_deref())
            .await
        {
            Ok((albums, more)) => Response::UiAlbums { albums, more },
            Err(e) => Response::error(format!("{e:#}")),
        },
        UiRequest::UiAlbum { id } => match backend.album(&id).await {
            Ok((album, songs)) => Response::UiAlbum { album, songs },
            Err(e) => Response::error(format!("{e:#}")),
        },
        UiRequest::UiArtist { id } => {
            let (artist_res, info_res) = join(backend.artist(&id), backend.artist_info(&id)).await;
            let (artist, albums) = match artist_res {
                Ok(pair) => pair,
                Err(e) => return Response::error(format!("{e:#}")),
            };
            let about = info_res
                .ok()
                .and_then(|info| info.about().map(str::to_owned));
            let top_songs = backend
                .artist_top_songs(&id, &artist.name, ARTIST_TOP_SONGS)
                .await
                .unwrap_or_default();
            Response::UiArtist {
                artist,
                albums,
                about,
                top_songs,
            }
        }
        UiRequest::UiPlaylists => match backend.playlists().await {
            Ok(playlists) => Response::UiPlaylists { playlists },
            Err(e) => Response::error(format!("{e:#}")),
        },
        UiRequest::UiPlaylist { id } => match backend.playlist_songs(&id).await {
            Ok(songs) => Response::UiSongs { songs },
            Err(e) => Response::error(format!("{e:#}")),
        },
        UiRequest::UiStarred => match backend.starred().await {
            Ok(found) => Response::UiFound(found),
            Err(e) => Response::error(format!("{e:#}")),
        },
        UiRequest::UiStations => match backend.stations().await {
            Ok(stations) => Response::UiStations { stations },
            Err(e) => Response::error(format!("{e:#}")),
        },
        UiRequest::UiSearch {
            query,
            artist_offset,
            album_offset,
            song_offset,
            artist_count,
            album_count,
            song_count,
            source,
        } => {
            let ac = artist_count.unwrap_or(30);
            let alc = album_count.unwrap_or(48);
            let sc = song_count.unwrap_or(100);
            match backend
                .search_page_filtered(
                    &query,
                    artist_offset,
                    ac,
                    album_offset,
                    alc,
                    song_offset,
                    sc,
                    source.as_deref(),
                )
                .await
            {
                Ok(found) => Response::UiFound(found),
                Err(e) => Response::error(format!("{e:#}")),
            }
        }
        UiRequest::UiCover { id } => {
            let path = covers::fetch_from(backend.as_ref(), &id).await.ok();
            Response::UiCover { id, path }
        }
        UiRequest::UiQueue
        | UiRequest::UiMeter
        | UiRequest::UiProviders
        | UiRequest::UiSwitchProfile { .. }
        | UiRequest::UiForgetProfile { .. }
        | UiRequest::UiSetOmniProfile { .. }
        | UiRequest::UiPlayAlbum { .. }
        | UiRequest::UiPlayPlaylist { .. }
        | UiRequest::UiPlayStarred { .. }
        | UiRequest::UiPlayStation { .. }
        | UiRequest::UiPlaySongList { .. }
        | UiRequest::UiStar { .. }
        | UiRequest::UiEnqueueSongs { .. }
        | UiRequest::UiEnqueueAlbum { .. }
        | UiRequest::UiEnqueuePlaylist { .. }
        | UiRequest::UiToggleMix
        | UiRequest::UiLogin { .. }
        | UiRequest::UiWarmSongs { .. } => unreachable!("handled on main loop"),
    }
}

fn spawn_ui() -> Result<Child> {
    let exe_dir = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(Path::to_path_buf));
    let mut last_err = None;
    for name in ["velplayui"] {
        if let Some(dir) = &exe_dir {
            let sibling = dir.join(name);
            if sibling.is_file() {
                match spawn_detached(&sibling) {
                    Ok(child) => return Ok(child),
                    Err(e) => {
                        last_err = Some(e);
                        continue;
                    }
                }
            }
        }
        match spawn_detached(Path::new(name)) {
            Ok(child) => return Ok(child),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => last_err = Some(e),
            Err(e) => return Err(e.into()),
        }
    }
    match last_err {
        Some(e) => Err(anyhow::anyhow!("couldn't launch velplayui: {e}")),
        None => Err(anyhow::anyhow!("couldn't find velplayui")),
    }
}

fn spawn_detached(program: &Path) -> std::io::Result<Child> {
    Process::new(program)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0)
        .spawn()
}

#[cfg(test)]
mod tests {
    use super::*;
    use velplay_core::backend::{AudioSource, BoxFuture};
    use velplay_core::model::Playlist;

    struct StubBackend;

    impl MusicBackend for StubBackend {
        fn id(&self) -> &'static str {
            "stub"
        }

        fn display_name(&self) -> &'static str {
            "Stub Music"
        }

        fn cache_key(&self) -> String {
            "stub-cache".to_owned()
        }

        fn capabilities(&self) -> BackendCapabilities {
            BackendCapabilities {
                radio: false,
                scrobble: false,
                ..BackendCapabilities::all()
            }
        }

        fn open_song<'a>(&'a self, _song: &'a Song) -> BoxFuture<'a, Result<AudioSource>> {
            Box::pin(std::future::ready(Err(anyhow::anyhow!("stub"))))
        }

        fn playlists<'a>(&'a self) -> BoxFuture<'a, Result<Vec<Playlist>>> {
            Box::pin(std::future::ready(Ok(vec![Playlist {
                id: "pl-1".to_owned(),
                name: "Stub Mix".to_owned(),
                song_count: 3,
                source: None,
            }])))
        }
    }

    #[test]
    fn providers_response_tracks_login_state() {
        let expected = builtin_providers();
        let sample_profiles = vec![ProfileSummary {
            id: "stub:main".to_owned(),
            provider: "stub".to_owned(),
            label: "Stub Account".to_owned(),
            detail: "https://stub.example".to_owned(),
            paths: Vec::new(),
        }];

        let Response::UiProviders {
            providers,
            active,
            profiles,
            active_profile,
            browsers,
            omni_mode,
            omni_excluded,
        } = providers_response_with(
            &LoginState::SigningIn,
            sample_profiles.clone(),
            None,
            false,
            Vec::new(),
        )
        else {
            panic!("expected UiProviders");
        };
        assert_eq!(providers, expected);
        assert_eq!(active, None);
        assert_eq!(profiles, sample_profiles);
        assert_eq!(active_profile, None);
        assert_eq!(browsers, login::available_browsers());
        assert!(!omni_mode);
        assert!(omni_excluded.is_empty());
        #[cfg(not(feature = "backend-ytmusic"))]
        assert!(browsers.is_empty());

        #[cfg(feature = "backend-subsonic")]
        assert!(providers.iter().any(|p| p.id == "subsonic"));
        #[cfg(not(feature = "backend-subsonic"))]
        assert!(!providers.iter().any(|p| p.id == "subsonic"));

        #[cfg(feature = "backend-local")]
        assert!(providers.iter().any(|p| p.id == "local"));
        #[cfg(not(feature = "backend-local"))]
        assert!(!providers.iter().any(|p| p.id == "local"));

        #[cfg(feature = "backend-jellyfin")]
        assert!(providers.iter().any(|p| p.id == "jellyfin"));
        #[cfg(not(feature = "backend-jellyfin"))]
        assert!(!providers.iter().any(|p| p.id == "jellyfin"));

        #[cfg(feature = "backend-plex")]
        assert!(providers.iter().any(|p| p.id == "plex"));
        #[cfg(not(feature = "backend-plex"))]
        assert!(!providers.iter().any(|p| p.id == "plex"));

        #[cfg(feature = "backend-radio")]
        assert!(providers.iter().any(|p| p.id == "radio"));
        #[cfg(not(feature = "backend-radio"))]
        assert!(!providers.iter().any(|p| p.id == "radio"));

        #[cfg(feature = "backend-ytmusic")]
        assert!(providers.iter().any(|p| p.id == "ytmusic"));
        #[cfg(not(feature = "backend-ytmusic"))]
        assert!(!providers.iter().any(|p| p.id == "ytmusic"));

        let Response::UiProviders {
            active,
            active_profile,
            omni_mode,
            omni_excluded,
            ..
        } = providers_response_with(
            &LoginState::Unavailable("offline".to_owned()),
            sample_profiles.clone(),
            Some("stub:main".to_owned()),
            true,
            vec!["stub:other".to_owned()],
        )
        else {
            panic!("expected UiProviders");
        };
        assert_eq!(active, None);
        assert_eq!(active_profile.as_deref(), Some("stub:main"));
        assert!(omni_mode);
        assert_eq!(omni_excluded, vec!["stub:other".to_owned()]);

        let backend: Arc<dyn MusicBackend> = Arc::new(StubBackend);
        let Response::UiProviders {
            providers,
            active,
            profiles,
            active_profile,
            browsers,
            omni_mode,
            omni_excluded,
        } = providers_response_with(
            &LoginState::SignedIn {
                backend,
                profile_id: Some("stub:main".to_owned()),
            },
            sample_profiles.clone(),
            None,
            false,
            Vec::new(),
        )
        else {
            panic!("expected UiProviders");
        };
        assert_eq!(providers, expected);
        assert_eq!(active.as_deref(), Some("stub"));
        assert_eq!(profiles, sample_profiles);
        assert_eq!(active_profile.as_deref(), Some("stub:main"));
        assert_eq!(browsers, login::available_browsers());
        assert!(!omni_mode);
        assert!(omni_excluded.is_empty());
    }

    #[test]
    fn build_auth_request_dispatches_and_rejects_unknown_providers() {
        assert_eq!(
            build_auth_request(
                Some("unknown"),
                "https://music.example".to_owned(),
                Vec::new(),
                "alice".to_owned(),
                "secret".to_owned(),
                None,
            ),
            Err("unsupported provider: unknown".to_owned())
        );

        let default_res = build_auth_request(
            None,
            "https://music.example".to_owned(),
            Vec::new(),
            "alice".to_owned(),
            "secret".to_owned(),
            None,
        );
        let explicit_res = build_auth_request(
            Some("subsonic"),
            "https://music.example".to_owned(),
            Vec::new(),
            "alice".to_owned(),
            "secret".to_owned(),
            None,
        );

        #[cfg(feature = "backend-subsonic")]
        {
            let expected = Ok(AuthRequest::Subsonic {
                server: "https://music.example".to_owned(),
                username: "alice".to_owned(),
                password: "secret".to_owned(),
            });
            assert_eq!(default_res, expected);
            assert_eq!(explicit_res, expected);
        }

        #[cfg(not(feature = "backend-subsonic"))]
        {
            let expected = Err("unsupported provider: subsonic".to_owned());
            assert_eq!(default_res, expected);
            assert_eq!(explicit_res, expected);
        }

        let local_res = build_auth_request(
            Some("local"),
            "~/Music".to_owned(),
            Vec::new(),
            String::new(),
            String::new(),
            None,
        );
        let local_url_multi = build_auth_request(
            Some("local"),
            "/mnt/a ; /mnt/b\n/mnt/c".to_owned(),
            Vec::new(),
            String::new(),
            String::new(),
            None,
        );
        let local_explicit_paths = build_auth_request(
            Some("local"),
            "/ignored/url".to_owned(),
            vec!["  /mnt/one  ".to_owned(), " ".to_owned(), "/mnt/two".to_owned()],
            String::new(),
            String::new(),
            None,
        );
        let local_empty = build_auth_request(
            Some("local"),
            "   ".to_owned(),
            vec!["  ".to_owned()],
            String::new(),
            String::new(),
            None,
        );
        #[cfg(feature = "backend-local")]
        {
            assert_eq!(
                local_res,
                Ok(AuthRequest::Local {
                    paths: vec![velplay_core::local::expand_path("~/Music")],
                })
            );
            assert_eq!(
                local_url_multi,
                Ok(AuthRequest::Local {
                    paths: vec![
                        PathBuf::from("/mnt/a"),
                        PathBuf::from("/mnt/b"),
                        PathBuf::from("/mnt/c"),
                    ],
                })
            );
            assert_eq!(
                local_explicit_paths,
                Ok(AuthRequest::Local {
                    paths: vec![PathBuf::from("/mnt/one"), PathBuf::from("/mnt/two")],
                })
            );
            assert_eq!(local_empty, Err("music directory path is required".to_owned()));
        }
        #[cfg(not(feature = "backend-local"))]
        {
            let expected = Err("unsupported provider: local".to_owned());
            assert_eq!(local_res, expected);
            assert_eq!(local_url_multi, expected);
            assert_eq!(local_explicit_paths, expected);
            assert_eq!(local_empty, expected);
        }

        let jellyfin_res = build_auth_request(
            Some("jellyfin"),
            "https://jf.example".to_owned(),
            Vec::new(),
            "alice".to_owned(),
            "secret".to_owned(),
            None,
        );
        #[cfg(feature = "backend-jellyfin")]
        assert_eq!(
            jellyfin_res,
            Ok(AuthRequest::Jellyfin {
                server: "https://jf.example".to_owned(),
                username: "alice".to_owned(),
                password: "secret".to_owned(),
            })
        );
        #[cfg(not(feature = "backend-jellyfin"))]
        assert_eq!(jellyfin_res, Err("unsupported provider: jellyfin".to_owned()));

        let plex_res = build_auth_request(
            Some("plex"),
            "https://plex.example:32400".to_owned(),
            Vec::new(),
            String::new(),
            "plex-token-xyz".to_owned(),
            None,
        );
        #[cfg(feature = "backend-plex")]
        assert_eq!(
            plex_res,
            Ok(AuthRequest::Plex {
                server: "https://plex.example:32400".to_owned(),
                token: "plex-token-xyz".to_owned(),
                section_id: None,
            })
        );
        #[cfg(not(feature = "backend-plex"))]
        assert_eq!(plex_res, Err("unsupported provider: plex".to_owned()));

        let radio_default = build_auth_request(
            Some("radio"),
            "   ".to_owned(),
            Vec::new(),
            String::new(),
            String::new(),
            None,
        );
        let radio_custom = build_auth_request(
            Some("radio"),
            "https://de1.api.radio-browser.info".to_owned(),
            Vec::new(),
            String::new(),
            String::new(),
            None,
        );
        #[cfg(feature = "backend-radio")]
        {
            assert_eq!(radio_default, Ok(AuthRequest::Radio { api_url: None }));
            assert_eq!(
                radio_custom,
                Ok(AuthRequest::Radio {
                    api_url: Some("https://de1.api.radio-browser.info".to_owned()),
                })
            );
        }
        #[cfg(not(feature = "backend-radio"))]
        {
            let expected = Err("unsupported provider: radio".to_owned());
            assert_eq!(radio_default, expected);
            assert_eq!(radio_custom, expected);
        }

        let ytmusic_guest = build_auth_request(
            Some("ytmusic"),
            "   ".to_owned(),
            Vec::new(),
            String::new(),
            "  ".to_owned(),
            None,
        );
        let ytmusic_file = build_auth_request(
            Some("ytmusic"),
            "  ~/cookies.txt  ".to_owned(),
            Vec::new(),
            String::new(),
            String::new(),
            None,
        );
        let ytmusic_cookie = build_auth_request(
            Some("ytmusic"),
            String::new(),
            Vec::new(),
            String::new(),
            "  SAPISID=abc; SID=xyz  ".to_owned(),
            None,
        );
        let ytmusic_browser = build_auth_request(
            Some("ytmusic"),
            String::new(),
            Vec::new(),
            String::new(),
            String::new(),
            Some("  chrome  ".to_owned()),
        );
        #[cfg(feature = "backend-ytmusic")]
        {
            assert_eq!(
                ytmusic_guest,
                Ok(AuthRequest::YtMusic {
                    cookies_path: None,
                    cookie_header: None,
                    browser: None,
                    yt_dlp: None,
                })
            );
            assert_eq!(
                ytmusic_file,
                Ok(AuthRequest::YtMusic {
                    cookies_path: Some("~/cookies.txt".to_owned()),
                    cookie_header: None,
                    browser: None,
                    yt_dlp: None,
                })
            );
            assert_eq!(
                ytmusic_cookie,
                Ok(AuthRequest::YtMusic {
                    cookies_path: None,
                    cookie_header: Some("SAPISID=abc; SID=xyz".to_owned()),
                    browser: None,
                    yt_dlp: None,
                })
            );
            assert_eq!(
                ytmusic_browser,
                Ok(AuthRequest::YtMusic {
                    cookies_path: None,
                    cookie_header: None,
                    browser: Some("chrome".to_owned()),
                    yt_dlp: None,
                })
            );
        }
        #[cfg(not(feature = "backend-ytmusic"))]
        {
            let expected = Err("unsupported provider: ytmusic".to_owned());
            assert_eq!(ytmusic_guest, expected);
            assert_eq!(ytmusic_file, expected);
            assert_eq!(ytmusic_cookie, expected);
            assert_eq!(ytmusic_browser, expected);
        }
    }

    #[test]
    fn stamp_login_status_populates_provider_and_capabilities() {
        let mut status = Status::default();
        stamp_login_status(&LoginState::SigningIn, &mut status);
        assert!(!status.authenticated);
        assert_eq!(status.provider, None);
        assert_eq!(status.profile_id, None);
        assert_eq!(status.capabilities, BackendCapabilities::default());

        let backend: Arc<dyn MusicBackend> = Arc::new(StubBackend);
        stamp_login_status(
            &LoginState::SignedIn {
                backend,
                profile_id: Some("stub:main".to_owned()),
            },
            &mut status,
        );
        assert!(status.authenticated);
        assert_eq!(status.provider.as_deref(), Some("Stub Music"));
        assert_eq!(status.profile_id.as_deref(), Some("stub:main"));
        assert!(!status.capabilities.radio);
        assert!(!status.capabilities.scrobble);
        assert!(status.capabilities.browse_home);

        stamp_login_status(&LoginState::Unavailable("disconnected".to_owned()), &mut status);
        assert!(!status.authenticated);
        assert_eq!(status.provider, None);
        assert_eq!(status.profile_id, None);
        assert_eq!(status.capabilities, BackendCapabilities::default());
    }

    #[tokio::test]
    async fn handle_ui_query_routes_through_music_backend() {
        let backend: Arc<dyn MusicBackend> = Arc::new(StubBackend);
        let resp = handle_ui_query(backend, UiRequest::UiPlaylists).await;
        match resp {
            Response::UiPlaylists { playlists } => {
                assert_eq!(playlists.len(), 1);
                assert_eq!(playlists[0].name, "Stub Mix");
            }
            other => panic!("expected UiPlaylists, got {other:?}"),
        }
    }

    struct WarmingStubBackend {
        in_flight: std::sync::atomic::AtomicUsize,
        max_in_flight: std::sync::atomic::AtomicUsize,
        started_tx: mpsc::UnboundedSender<String>,
        finished_tx: mpsc::UnboundedSender<String>,
        release: Arc<tokio::sync::Semaphore>,
    }

    impl MusicBackend for WarmingStubBackend {
        fn id(&self) -> &'static str {
            "warm-stub"
        }

        fn display_name(&self) -> &'static str {
            "Warm Stub"
        }

        fn cache_key(&self) -> String {
            "warm-stub-cache".to_owned()
        }

        fn capabilities(&self) -> BackendCapabilities {
            BackendCapabilities {
                warm_prefetch: true,
                ..BackendCapabilities::all()
            }
        }

        fn open_song<'a>(&'a self, _song: &'a Song) -> BoxFuture<'a, Result<AudioSource>> {
            Box::pin(std::future::ready(Err(anyhow::anyhow!("stub"))))
        }

        fn playlists<'a>(&'a self) -> BoxFuture<'a, Result<Vec<Playlist>>> {
            Box::pin(std::future::ready(Ok(vec![Playlist {
                id: "pl-warm".to_owned(),
                name: "Warm Mix".to_owned(),
                song_count: 1,
                source: None,
            }])))
        }

        fn warm_song<'a>(&'a self, song: &'a Song) -> BoxFuture<'a, Result<()>> {
            Box::pin(async move {
                use std::sync::atomic::Ordering;
                let active = self.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
                self.max_in_flight.fetch_max(active, Ordering::SeqCst);
                let _ = self.started_tx.send(song.id.clone());
                let permit = self
                    .release
                    .acquire()
                    .await
                    .expect("release semaphore stays open");
                permit.forget();
                self.in_flight.fetch_sub(1, Ordering::SeqCst);
                let _ = self.finished_tx.send(song.id.clone());
                Ok(())
            })
        }
    }

    fn stub_song(id: &str) -> Song {
        Song {
            id: id.to_owned(),
            title: format!("Title {id}"),
            artist: "Artist".to_owned(),
            album: "Album".to_owned(),
            track: None,
            disc_number: None,
            duration: 180,
            suffix: None,
            content_type: None,
            bit_rate: None,
            sampling_rate: None,
            bit_depth: None,
            album_id: None,
            artist_id: None,
            starred: false,
            cover_art: None,
            source: None,
        }
    }

    #[tokio::test]
    async fn warm_coordinator_is_single_concurrency_replaces_stale_hover_and_clears_on_backend_reset()
    {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let (started_tx, mut started_rx) = mpsc::unbounded_channel();
        let (finished_tx, mut finished_rx) = mpsc::unbounded_channel();
        let release = Arc::new(tokio::sync::Semaphore::new(0));
        let backend = Arc::new(WarmingStubBackend {
            in_flight: AtomicUsize::new(0),
            max_in_flight: AtomicUsize::new(0),
            started_tx,
            finished_tx,
            release: Arc::clone(&release),
        });

        let warmer = WarmCoordinator::spawn();
        let backend_dyn: Arc<dyn MusicBackend> = Arc::clone(&backend) as Arc<dyn MusicBackend>;
        warmer.set_backend(Some(backend_dyn));

        // 1. Enqueue initial hover batch: only s1 starts; s2 and s3 wait in queue.
        warmer.enqueue_hover(vec![stub_song("s1"), stub_song("s2"), stub_song("s3")]);
        assert_eq!(started_rx.recv().await.as_deref(), Some("s1"));
        assert!(started_rx.try_recv().is_err());

        // 2. New hover batch replaces unstarted [s2, s3], deduplicates s4, and caps at 3.
        warmer.enqueue_hover(vec![
            stub_song("s4"),
            stub_song("s4"),
            stub_song("s5"),
            stub_song("s6"),
            stub_song("s7"),
        ]);

        // Release s1 -> s4 starts next (s2 and s3 were replaced cleanly).
        release.add_permits(1);
        assert_eq!(finished_rx.recv().await.as_deref(), Some("s1"));
        assert_eq!(started_rx.recv().await.as_deref(), Some("s4"));
        assert!(started_rx.try_recv().is_err());

        // Drain s4, s5, s6 sequentially.
        for (current, next) in [("s4", Some("s5")), ("s5", Some("s6")), ("s6", None)] {
            release.add_permits(1);
            assert_eq!(finished_rx.recv().await.as_deref(), Some(current));
            if let Some(expected_next) = next {
                assert_eq!(started_rx.recv().await.as_deref(), Some(expected_next));
                assert!(started_rx.try_recv().is_err());
            }
        }
        // s7 exceeded the cap of 3 and duplicate s4 was deduplicated, so nothing else starts.
        assert!(
            tokio::time::timeout(Duration::from_millis(30), started_rx.recv())
                .await
                .is_err()
        );
        assert_eq!(backend.max_in_flight.load(Ordering::SeqCst), 1);

        // 3. set_backend(None) bumps generation and clears queued songs cleanly.
        let gen_before = warmer.queue.state.lock().unwrap().generation;
        warmer.enqueue_hover(vec![stub_song("s8"), stub_song("s9"), stub_song("s10")]);
        assert_eq!(started_rx.recv().await.as_deref(), Some("s8"));
        warmer.set_backend(None);
        {
            let state = warmer.queue.state.lock().unwrap();
            assert!(state.songs.is_empty());
            assert!(state.backend.is_none());
            assert_eq!(state.generation, gen_before.wrapping_add(1));
        }

        // Finishing in-flight s8 does not start cleared s9 or s10.
        release.add_permits(1);
        assert_eq!(finished_rx.recv().await.as_deref(), Some("s8"));
        assert!(
            tokio::time::timeout(Duration::from_millis(30), started_rx.recv())
                .await
                .is_err()
        );
        assert_eq!(backend.max_in_flight.load(Ordering::SeqCst), 1);
    }

    struct CatalogStub {
        tag: &'static str,
        albums: Vec<velplay_core::model::Album>,
        artist: velplay_core::model::Artist,
        top_songs: Vec<Song>,
        fail_shelves: Vec<AlbumList>,
        caps: BackendCapabilities,
    }

    impl MusicBackend for CatalogStub {
        fn id(&self) -> &'static str {
            self.tag
        }

        fn display_name(&self) -> &'static str {
            self.tag
        }

        fn cache_key(&self) -> String {
            format!("catalog-{}", self.tag)
        }

        fn capabilities(&self) -> BackendCapabilities {
            self.caps
        }

        fn open_song<'a>(&'a self, _song: &'a Song) -> BoxFuture<'a, Result<AudioSource>> {
            Box::pin(std::future::ready(Err(anyhow::anyhow!("stub"))))
        }

        fn artist<'a>(
            &'a self,
            artist_id: &'a str,
        ) -> BoxFuture<'a, Result<(velplay_core::model::Artist, Vec<velplay_core::model::Album>)>>
        {
            let res = if artist_id == self.artist.id {
                Ok((self.artist.clone(), self.albums.clone()))
            } else {
                Err(anyhow::anyhow!("unknown artist {artist_id}"))
            };
            Box::pin(std::future::ready(res))
        }

        fn top_songs<'a>(
            &'a self,
            _artist_name: &'a str,
            count: usize,
        ) -> BoxFuture<'a, Result<Vec<Song>>> {
            let mut songs = self.top_songs.clone();
            songs.truncate(count);
            Box::pin(std::future::ready(Ok(songs)))
        }

        fn album_list<'a>(
            &'a self,
            list: AlbumList,
            size: usize,
            offset: usize,
        ) -> BoxFuture<'a, Result<Vec<velplay_core::model::Album>>> {
            if self.fail_shelves.contains(&list) {
                return Box::pin(std::future::ready(Err(anyhow::anyhow!(
                    "{} shelf {:?} failed",
                    self.tag,
                    list
                ))));
            }
            let page: Vec<_> = self
                .albums
                .iter()
                .skip(offset)
                .take(size)
                .cloned()
                .collect();
            Box::pin(std::future::ready(Ok(page)))
        }

        fn search_page<'a>(
            &'a self,
            query: &'a str,
            _ao: usize,
            _ac: usize,
            _alo: usize,
            _alc: usize,
            _so: usize,
            _sc: usize,
        ) -> BoxFuture<'a, Result<velplay_core::model::Found>> {
            let q = query.to_lowercase();
            let albums = self
                .albums
                .iter()
                .filter(|a| a.name.to_lowercase().contains(&q))
                .cloned()
                .collect();
            let songs = self
                .top_songs
                .iter()
                .filter(|s| s.title.to_lowercase().contains(&q))
                .cloned()
                .collect();
            Box::pin(std::future::ready(Ok(velplay_core::model::Found {
                artists: Vec::new(),
                albums,
                songs,
            })))
        }
    }

    fn make_album(id: &str, name: &str) -> velplay_core::model::Album {
        velplay_core::model::Album {
            id: id.to_owned(),
            name: name.to_owned(),
            artist: "Artist".to_owned(),
            artist_id: Some("ar-1".to_owned()),
            year: Some(2024),
            song_count: 1,
            duration: 180,
            starred: false,
            cover_art: None,
            source: None,
        }
    }

    fn make_omni_pair() -> (Arc<dyn MusicBackend>, String, String) {
        use velplay_core::omni::{OmniBackend, OmniChild};

        let child_a = Arc::new(CatalogStub {
            tag: "local",
            albums: (0..6)
                .map(|i| make_album(&format!("a-{i}"), &format!("Alpha {i}")))
                .collect(),
            artist: velplay_core::model::Artist {
                id: "ar-a".to_owned(),
                name: "Shared Name".to_owned(),
                album_count: 6,
                starred: false,
                cover_art: None,
                source: None,
            },
            top_songs: vec![stub_song("top-a")],
            fail_shelves: vec![AlbumList::Frequent],
            caps: BackendCapabilities {
                radio: false,
                ..BackendCapabilities::all()
            },
        });
        let child_b = Arc::new(CatalogStub {
            tag: "ytmusic",
            albums: vec![make_album("b-0", "Beta 0")],
            artist: velplay_core::model::Artist {
                id: "ar-b".to_owned(),
                name: "Shared Name".to_owned(),
                album_count: 1,
                starred: false,
                cover_art: None,
                source: None,
            },
            top_songs: vec![stub_song("top-b")],
            fail_shelves: vec![AlbumList::Frequent],
            caps: BackendCapabilities {
                warm_prefetch: true,
                ..BackendCapabilities::all()
            },
        });

        let omni = OmniBackend::new(vec![
            OmniChild {
                profile_id: "local:a".to_owned(),
                provider: "local".to_owned(),
                label: "Local Music".to_owned(),
                backend: child_a,
            },
            OmniChild {
                profile_id: "ytmusic:b".to_owned(),
                provider: "ytmusic".to_owned(),
                label: "YTM".to_owned(),
                backend: child_b,
            },
        ]);
        let backend: Arc<dyn MusicBackend> = Arc::new(omni);
        (backend, "local:a".to_owned(), "ytmusic:b".to_owned())
    }

    #[test]
    fn omni_status_providers_and_live_child_extraction() {
        let (omni, pid_a, pid_b) = make_omni_pair();
        let login = LoginState::SignedIn {
            backend: Arc::clone(&omni),
            profile_id: Some(OMNI_PROFILE_ID.to_owned()),
        };

        // Status carries All Providers, profile_id="omni", omni_profiles, union capabilities.
        let mut status = Status::default();
        stamp_login_status(&login, &mut status);
        assert!(status.authenticated);
        assert_eq!(status.provider.as_deref(), Some("All Providers"));
        assert_eq!(status.profile_id.as_deref(), Some(OMNI_PROFILE_ID));
        assert!(status.capabilities.radio);
        assert!(status.capabilities.warm_prefetch);
        assert_eq!(status.omni_profiles.len(), 2);
        assert_eq!(status.omni_profiles[0].id, pid_a);
        assert_eq!(status.omni_profiles[1].id, pid_b);

        // UiProviders reports active="omni", active_profile="omni", omni_mode=true, and exclusions.
        let Response::UiProviders {
            active,
            active_profile,
            omni_mode,
            omni_excluded,
            ..
        } = providers_response_with(
            &login,
            Vec::new(),
            Some(pid_a.clone()),
            true,
            vec!["plex:off".to_owned()],
        )
        else {
            panic!("expected UiProviders");
        };
        assert_eq!(active.as_deref(), Some(OMNI_PROFILE_ID));
        assert_eq!(active_profile.as_deref(), Some(OMNI_PROFILE_ID));
        assert!(omni_mode);
        assert_eq!(omni_excluded, vec!["plex:off".to_owned()]);

        // live_child_backends extracts both Omni children without downcasting.
        let children = live_child_backends(&login);
        assert_eq!(children.len(), 2);
        assert!(children.contains_key(&pid_a));
        assert!(children.contains_key(&pid_b));

        // Single-profile LoginState extracts itself keyed by profile_id.
        let single_login = LoginState::SignedIn {
            backend: Arc::new(StubBackend),
            profile_id: Some("stub:main".to_owned()),
        };
        let single_children = live_child_backends(&single_login);
        assert_eq!(single_children.len(), 1);
        assert!(single_children.contains_key("stub:main"));

        // Switching to Unavailable clears omni_profiles.
        stamp_login_status(&LoginState::Unavailable("gone".to_owned()), &mut status);
        assert!(status.omni_profiles.is_empty());
    }

    #[tokio::test]
    async fn handle_ui_query_omni_home_partial_failure_source_filters_and_artist_routing() {
        let (omni, pid_a, pid_b) = make_omni_pair();

        // 1. UiHome tolerates Frequent failing on both children while other 3 shelves succeed.
        let Response::UiHome {
            newest,
            recent,
            frequent,
            random,
        } = handle_ui_query(Arc::clone(&omni), UiRequest::UiHome { source: None }).await
        else {
            panic!("expected UiHome");
        };
        assert!(!newest.is_empty());
        assert!(!recent.is_empty());
        assert!(frequent.is_empty());
        assert!(!random.is_empty());

        // Source filter on UiHome restricts items to pid_b only.
        let Response::UiHome { newest, .. } = handle_ui_query(
            Arc::clone(&omni),
            UiRequest::UiHome {
                source: Some(pid_b.clone()),
            },
        )
        .await
        else {
            panic!("expected filtered UiHome");
        };
        assert_eq!(newest.len(), 1);
        assert_eq!(newest[0].name, "Beta 0");
        assert_eq!(
            newest[0].source.as_deref().map(|s| s.profile_id.as_str()),
            Some(pid_b.as_str())
        );

        // All 4 shelves failing returns Response::Error.
        let all_fail: Arc<dyn MusicBackend> = Arc::new(CatalogStub {
            tag: "broken",
            albums: Vec::new(),
            artist: velplay_core::model::Artist::default(),
            top_songs: Vec::new(),
            fail_shelves: vec![
                AlbumList::Newest,
                AlbumList::Recent,
                AlbumList::Frequent,
                AlbumList::Random,
            ],
            caps: BackendCapabilities::all(),
        });
        assert!(matches!(
            handle_ui_query(all_fail, UiRequest::UiHome { source: None }).await,
            Response::Error { .. }
        ));

        // 2. UiAlbums uses album_list_filtered's `more` bool (child_b exhausted at 1, child_a has 6).
        let Response::UiAlbums { albums, more } = handle_ui_query(
            Arc::clone(&omni),
            UiRequest::UiAlbums {
                list: AlbumList::Newest,
                offset: 0,
                count: 8,
                source: None,
            },
        )
        .await
        else {
            panic!("expected UiAlbums");
        };
        // child_size = max(8/2, 4) = 4: child_a yields 4 (more=true), child_b yields 1 (more=false).
        // Total is 5 (< 8), yet `more` must stay true because child_a still has albums!
        assert_eq!(albums.len(), 5);
        assert!(more);

        // Source-filtered UiAlbums for pid_b sees only Beta 0 with more=false.
        let Response::UiAlbums { albums, more } = handle_ui_query(
            Arc::clone(&omni),
            UiRequest::UiAlbums {
                list: AlbumList::Newest,
                offset: 0,
                count: 8,
                source: Some(pid_b.clone()),
            },
        )
        .await
        else {
            panic!("expected filtered UiAlbums");
        };
        assert_eq!(albums.len(), 1);
        assert!(!more);

        // 3. UiSearch respects source filter.
        let Response::UiFound(found) = handle_ui_query(
            Arc::clone(&omni),
            UiRequest::UiSearch {
                query: "0".to_owned(),
                artist_offset: 0,
                album_offset: 0,
                song_offset: 0,
                artist_count: Some(10),
                album_count: Some(10),
                song_count: Some(10),
                source: Some(pid_a.clone()),
            },
        )
        .await
        else {
            panic!("expected UiFound");
        };
        assert_eq!(found.albums.len(), 1);
        assert_eq!(found.albums[0].name, "Alpha 0");

        // 4. UiArtist routes artist_top_songs directly to the owning provider.
        let Response::UiHome { newest, .. } = handle_ui_query(
            Arc::clone(&omni),
            UiRequest::UiHome {
                source: Some(pid_b.clone()),
            },
        )
        .await
        else {
            panic!("expected UiHome");
        };
        let wrapped_artist_id = newest[0]
            .artist_id
            .clone()
            .expect("wrapped artist id on album");
        // Build wrapped artist_id for ar-b using the same omni prefix.
        let (key, _) = velplay_core::omni::decode_id(&wrapped_artist_id).unwrap();
        let artist_b_id = velplay_core::omni::encode_id(key, "ar-b");
        let Response::UiArtist {
            artist, top_songs, ..
        } = handle_ui_query(Arc::clone(&omni), UiRequest::UiArtist { id: artist_b_id }).await
        else {
            panic!("expected UiArtist");
        };
        assert_eq!(artist.name, "Shared Name");
        assert_eq!(top_songs.len(), 1);
        assert_eq!(top_songs[0].title, "Title top-b");
    }

    #[tokio::test]
    async fn warm_coordinator_with_omni_skips_non_warming_children_cleanly() {
        use std::sync::atomic::AtomicUsize;
        use velplay_core::omni::{OmniBackend, OmniChild};

        let (started_tx, mut started_rx) = mpsc::unbounded_channel();
        let (finished_tx, mut finished_rx) = mpsc::unbounded_channel();
        let release = Arc::new(tokio::sync::Semaphore::new(1));
        let warm_child = Arc::new(WarmingStubBackend {
            in_flight: AtomicUsize::new(0),
            max_in_flight: AtomicUsize::new(0),
            started_tx,
            finished_tx,
            release,
        });
        let plain_child: Arc<dyn MusicBackend> = Arc::new(StubBackend);
        let omni = OmniBackend::new(vec![
            OmniChild {
                profile_id: "local:a".to_owned(),
                provider: "local".to_owned(),
                label: "Local".to_owned(),
                backend: plain_child,
            },
            OmniChild {
                profile_id: "ytmusic:b".to_owned(),
                provider: "ytmusic".to_owned(),
                label: "YTM".to_owned(),
                backend: warm_child,
            },
        ]);
        let backend: Arc<dyn MusicBackend> = Arc::new(omni);
        assert!(backend.capabilities().warm_prefetch);

        // Obtain deterministic omni prefixes directly from OmniBackend without depending on md5.
        let Response::UiPlaylists { playlists } =
            handle_ui_query(Arc::clone(&backend), UiRequest::UiPlaylists).await
        else {
            panic!("expected UiPlaylists");
        };
        let key_local = playlists
            .iter()
            .find(|p| p.name == "Stub Mix")
            .and_then(|p| velplay_core::omni::decode_id(&p.id))
            .map(|(k, _)| k.to_owned())
            .expect("plain child playlist");
        let key_ytm = playlists
            .iter()
            .find(|p| p.name == "Warm Mix")
            .and_then(|p| velplay_core::omni::decode_id(&p.id))
            .map(|(k, _)| k.to_owned())
            .expect("warm child playlist");
        let local_song = stub_song(&velplay_core::omni::encode_id(&key_local, "track-local"));
        let ytm_song = stub_song(&velplay_core::omni::encode_id(&key_ytm, "track-ytm"));

        let warmer = WarmCoordinator::spawn();
        warmer.set_backend(Some(backend));
        warmer.enqueue_hover(vec![local_song, ytm_song]);

        // Local song is a silent no-op; YTM song is unwrapped to raw ID and warmed.
        assert_eq!(started_rx.recv().await.as_deref(), Some("track-ytm"));
        assert_eq!(finished_rx.recv().await.as_deref(), Some("track-ytm"));
    }
}
