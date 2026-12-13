//! `velplayui` — Bare Vulkan 1.3 (`ash`) + direct Wayland (`wayland-client`)
//! + raw Linux `epoll` + bundled-only `swash` text + 1-draw-call SDF UI via `vellum`.
//!
//! Live desktop client for `velplayd`.

#[allow(dead_code)]
mod client;
mod covers;
#[allow(dead_code)]
mod icons;
mod ui;

use client::DaemonClient;
use covers::CoverAtlas;
use std::os::fd::RawFd;
use std::time::{Duration, Instant};
use ui::{UiAction, UiState};
use vellum::clipboard::read_wayland_clipboard;
use vellum::epoll::{EPOLLIN, EPOLLOUT, Epoll, TimerFd};
use vellum::opacity::{load_opacity, save_opacity};
use vellum::prim::DrawList;
use vellum::text::TextEngine;
use vellum::theme::{ThemeKind, load_saved_theme, save_theme};
use vellum::vulkan::{self, MAX_PRIMS, VkRenderer};
use vellum::wayland::{WaylandEvent, WaylandWindow};

const APP_NAME: &str = "velplay";

#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

unsafe extern "C" {
    fn mi_collect(force: bool);
    fn mi_option_set(option: libc::c_int, value: libc::c_long);
}

pub(crate) fn trim_allocator(force: bool) {
    unsafe {
        mi_collect(force);
    }
}

const TOK_WL: u64 = 1;
const TOK_COVER: u64 = 2;
const TOK_TIMER: u64 = 3;
const TOK_WATCH: u64 = 4;
const TOK_RPC: u64 = 5;

struct CliArgs {
    bench_frames: Option<u64>,
    theme_override: Option<ThemeKind>,
}

fn parse_args() -> CliArgs {
    let mut bench_frames = None;
    let mut theme_override = None;
    let mut it = std::env::args().skip(1);
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--bench" => {
                bench_frames = it.next().and_then(|s| s.parse().ok());
            }
            "--theme" => {
                theme_override = it.next().and_then(|s| ThemeKind::from_name(&s));
            }
            _ => {
                if let Some(val) = arg.strip_prefix("--theme=") {
                    theme_override = ThemeKind::from_name(val);
                } else if let Some(val) = arg.strip_prefix("--bench=") {
                    bench_frames = val.parse().ok();
                }
            }
        }
    }
    CliArgs {
        bench_frames,
        theme_override,
    }
}

#[derive(Default)]
struct ClientEpoll {
    watch_fd: Option<RawFd>,
    rpc_fd: Option<RawFd>,
    rpc_wants_write: bool,
}

impl ClientEpoll {
    fn sync(&mut self, epoll: &Epoll, client: &DaemonClient) {
        let cur_watch = client.watch_fd();
        if cur_watch != self.watch_fd {
            self.watch_fd = cur_watch;
            if let Some(fd) = cur_watch {
                epoll.add(fd, EPOLLIN, TOK_WATCH);
            }
        }

        let cur_rpc = client.rpc_fd();
        let wants_write = client.rpc_wants_write();
        let rpc_events = EPOLLIN | if wants_write { EPOLLOUT } else { 0 };

        if cur_rpc != self.rpc_fd {
            self.rpc_fd = cur_rpc;
            self.rpc_wants_write = wants_write;
            if let Some(fd) = cur_rpc {
                epoll.add(fd, rpc_events, TOK_RPC);
            }
        } else if let Some(fd) = cur_rpc
            && self.rpc_wants_write != wants_write
        {
            self.rpc_wants_write = wants_write;
            epoll.modify(fd, rpc_events, TOK_RPC);
        }
    }
}

fn dispatch_actions(actions: Vec<UiAction>, client: &mut DaemonClient, ui: &mut UiState) {
    for action in actions {
        match action {
            UiAction::Play => client.cmd_play(),
            UiAction::Pause => client.cmd_pause(),
            UiAction::Toggle => client.cmd_toggle(),
            UiAction::Next => client.cmd_next(),
            UiAction::Prev => client.cmd_prev(),
            UiAction::Seek(sec) => client.cmd_seek(sec),
            UiAction::Volume(vol) => client.cmd_volume(vol),
            UiAction::VolumeRelative(delta) => client.cmd_volume_percent(delta, true),
            UiAction::Mute => client.cmd_mute(),
            UiAction::Repeat => client.cmd_repeat(),
            UiAction::Shuffle => client.cmd_shuffle(),
            UiAction::Jump(idx) => client.cmd_jump(idx),
            UiAction::QueueRemove(idx) => client.cmd_remove(idx),
            UiAction::ClearQueue => client.cmd_clear(),
            UiAction::EnqueueSongs { songs, next } => client.ui_enqueue_songs(&songs, next),
            UiAction::EnqueueAlbum { id, next } => client.ui_enqueue_album(&id, next),
            UiAction::EnqueuePlaylist { id, next } => client.ui_enqueue_playlist(&id, next),
            UiAction::ToggleMix => client.ui_toggle_mix(),
            UiAction::WarmSongs(songs) => client.ui_warm_songs(&songs),
            UiAction::SaveTheme(kind) => {
                let _ = save_theme(APP_NAME, kind);
            }
            UiAction::SaveOpacity(op) => {
                let _ = save_opacity(APP_NAME, &op);
            }
            UiAction::Login {
                provider,
                url,
                paths,
                username,
                password,
                browser,
                remember,
            } => client.ui_login(
                provider.as_deref(),
                &url,
                &paths,
                &username,
                &password,
                browser.as_deref(),
                remember,
            ),
            UiAction::PasteIntoLogin => {
                if let Some(text) = read_wayland_clipboard() {
                    ui.paste_login_text(&text);
                }
            }
            UiAction::PasteIntoCmdBar => {
                if let Some(text) = read_wayland_clipboard() {
                    ui.paste_cmdbar_text(&text);
                }
            }
            UiAction::FetchProviders => client.ui_providers(),
            UiAction::SwitchProfile(id) => client.ui_switch_profile(&id),
            UiAction::ForgetProfile(id) => client.ui_forget_profile(&id),
            UiAction::SetOmniProfile { id, enabled } => client.ui_set_omni_profile(&id, enabled),
            UiAction::FetchQueue => client.ui_queue(),
            UiAction::FetchHome { source } => client.ui_home(source.as_deref()),
            UiAction::FetchArtists => client.ui_artists(),
            UiAction::FetchAlbums {
                list,
                offset,
                count,
                source,
            } => client.ui_albums(list, offset, count, source.as_deref()),
            UiAction::FetchAlbum(id) => client.ui_album(&id),
            UiAction::FetchArtist(id) => client.ui_artist(&id),
            UiAction::FetchPlaylists => client.ui_playlists(),
            UiAction::FetchPlaylist(id) => client.ui_playlist(&id),
            UiAction::FetchStarred => client.ui_starred(),
            UiAction::FetchStations => client.ui_stations(),
            UiAction::FetchSearchPage {
                query,
                artist_offset,
                album_offset,
                song_offset,
                artist_count,
                album_count,
                song_count,
                source,
            } => client.ui_search(
                &query,
                artist_offset,
                album_offset,
                song_offset,
                artist_count,
                album_count,
                song_count,
                source.as_deref(),
            ),
            UiAction::FetchCover(id) => client.ui_cover(&id),
            UiAction::PlayAlbum { id, start, shuffle } => client.ui_play_album(&id, start, shuffle),
            UiAction::PlayPlaylist { id, start, shuffle } => {
                client.ui_play_playlist(&id, start, shuffle)
            }
            UiAction::PlayStarred { start, shuffle } => client.ui_play_starred(start, shuffle),
            UiAction::PlayStation(id) => client.ui_play_station(&id),
            UiAction::PlaySongList { songs, start } => client.ui_play_song_list(&songs, start),
            UiAction::Star { kind, id, on } => client.ui_star(kind, &id, on),
            UiAction::Reconnect => {
                if client.try_reconnect() {
                    ui.set_connected(true);
                }
            }
        }
    }
}

fn main() -> Result<(), String> {
    vellum::disable_thp();
    unsafe {
        mi_option_set(15, 100); // mi_option_purge_delay = 100ms
        mi_option_set(43, 0); // mi_option_allow_thp = 0
    }

    let t0 = Instant::now();
    let cli = parse_args();
    let theme = cli
        .theme_override
        .unwrap_or_else(|| load_saved_theme(APP_NAME));
    let opacity = load_opacity(APP_NAME);

    let mut window = WaylandWindow::connect("velplay", APP_NAME)?;
    let (pw, ph) = window.phys_size();
    let bench_mode = cli.bench_frames.is_some();
    let mut vk = unsafe {
        VkRenderer::new_with_options(
            c"velplay",
            window.display_ptr(),
            window.surface_ptr(),
            pw,
            ph,
            bench_mode,
            true,
        )?
    };
    let gpu_name = vk.gpu_name.clone();

    let mut text = TextEngine::new();
    let mut dl = DrawList::new(MAX_PRIMS);
    let mut ui = UiState::new(theme, pw, ph, window.scale());
    ui.set_opacity(opacity);
    ui.set_focused(window.keyboard_focused());

    // Benchmark mode: rich synthetic UI rendered for N frames without touching velplayd.
    if let Some(n) = cli.bench_frames {
        ui.populate_bench_data();
        let f0 = Instant::now();
        ui.build_draw_list(&mut text, &mut dl, None);
        let atlas = text.peek_atlas_upload(vulkan::GLYPH_STAGING_ROWS);
        if vk.render_rgba(ui.clear_rgba(), &dl.prims, atlas)?
            && let Some(up) = atlas
        {
            text.commit_atlas_upload(up.y1, up.clear);
        }
        window.flush();
        ui.last_cpu_us = f0.elapsed().as_micros() as u64;
        ui.last_prims = dl.prims.len();
        ui.frame = 1;
        eprintln!(
            "velplayui ready in {:.1} ms | GPU: {} | first frame: {} us ({} prims, 1 draw call)",
            t0.elapsed().as_secs_f64() * 1000.0,
            gpu_name,
            ui.last_cpu_us,
            ui.last_prims,
        );

        let mut total_us = 0u64;
        let mut rendered = 0u64;
        for i in 0..n {
            let mut needs_resize = false;
            for ev in window.poll_events()? {
                match ev {
                    WaylandEvent::Resize { .. } => {
                        needs_resize = true;
                        ui.handle_event(ev);
                    }
                    WaylandEvent::Close => {
                        ui.handle_event(ev);
                    }
                    _ => {}
                }
            }
            if ui.quit {
                break;
            }
            if needs_resize {
                let (w, h) = window.phys_size();
                if (w, h) != vk.extent() {
                    vk.resize(w, h)?;
                }
                ui.width = w;
                ui.height = h;
                ui.scale = window.scale();
            }

            ui.scroll_y = ((i as f32) * 18.0) % 900.0;
            ui.status.position = (ui.status.position + 0.05) % ui.status.duration.max(1) as f64;
            ui.tick_anim();
            let tf = Instant::now();
            text.maybe_reset_atlas();
            ui.build_draw_list(&mut text, &mut dl, None);
            let atlas = text.peek_atlas_upload(vulkan::GLYPH_STAGING_ROWS);
            if vk.render_rgba(ui.clear_rgba(), &dl.prims, atlas)? {
                if let Some(up) = atlas {
                    text.commit_atlas_upload(up.y1, up.clear);
                }
            } else {
                let (w, h) = window.phys_size();
                vk.resize(w, h)?;
                ui.width = w;
                ui.height = h;
                ui.scale = window.scale();
            }
            window.flush();
            let us = tf.elapsed().as_micros() as u64;
            total_us += us;
            ui.last_cpu_us = us;
            ui.last_prims = dl.prims.len();
            ui.frame += 1;
            rendered += 1;
        }
        let avg_us = total_us as f64 / rendered.max(1) as f64;
        eprintln!(
            "bench: {rendered} frames | avg {:.2} ms/frame ({:.1} us) | prims: {}",
            avg_us / 1000.0,
            avg_us,
            ui.last_prims,
        );
        return Ok(());
    }

    let mut covers = CoverAtlas::new().map_err(|e| format!("cover atlas init: {e}"))?;
    let mut client = DaemonClient::connect_or_spawn();
    if client.is_connected() {
        ui.set_connected(true);
        dispatch_actions(ui.take_actions(), &mut client, &mut ui);
    }

    // Initial frame immediately so window maps cleanly with minimal latency.
    let f0 = Instant::now();
    ui.build_draw_list(&mut text, &mut dl, Some(&mut covers));
    window.set_cursor_shape(ui.cursor_shape());
    let atlas = text.peek_atlas_upload(vulkan::GLYPH_STAGING_ROWS);
    if vk.has_pending_tile_uploads() || text.has_pending_upload() {
        window.arm_frame_callback();
    }
    if vk.render_rgba(ui.clear_rgba(), &dl.prims, atlas)?
        && let Some(up) = atlas
    {
        text.commit_atlas_upload(up.y1, up.clear);
    }
    ui.last_cpu_us = f0.elapsed().as_micros() as u64;
    ui.last_prims = dl.prims.len();
    ui.frame = 1;
    let mut init_actions = ui.take_actions();
    let init_more = ui.maybe_load_more();
    let init_triggered_more = !init_more.is_empty();
    init_actions.extend(init_more);
    ui.dirty = init_triggered_more || text.has_pending_upload();
    if !init_actions.is_empty() {
        dispatch_actions(init_actions, &mut client, &mut ui);
    }
    eprintln!(
        "velplayui ready in {:.1} ms | GPU: {} | first frame: {} us ({} prims, 1 draw call)",
        t0.elapsed().as_secs_f64() * 1000.0,
        gpu_name,
        ui.last_cpu_us,
        ui.last_prims,
    );

    // Unified Linux epoll loop: 0.0 wakeups/sec when paused/idle & connected!
    let epoll = Epoll::new().map_err(|e| format!("epoll_create1 failed: {e}"))?;
    let mut timer = TimerFd::new().map_err(|e| format!("timerfd_create failed: {e}"))?;

    epoll.add(window.fd(), EPOLLIN, TOK_WL);
    epoll.add(covers.event_fd(), EPOLLIN, TOK_COVER);
    epoll.add(timer.raw_fd(), EPOLLIN, TOK_TIMER);

    let mut client_epoll = ClientEpoll::default();
    let mut meter_inflight = false;
    let mut covers_were_busy = vk.has_pending_tile_uploads() || covers.has_pending();
    let mut last_reconnect = Instant::now();
    let mut needs_resize = false;
    let mut last_title = String::from("velplay");
    let mut events = [libc::epoll_event { events: 0, u64: 0 }; 16];

    while !ui.quit {
        // Dispatch any UI-queued actions before syncing epoll masks.
        let pending = ui.take_actions();
        if !pending.is_empty() {
            dispatch_actions(pending, &mut client, &mut ui);
        }

        // Sync focus state for unfocused-opacity dimming.
        ui.set_focused(window.keyboard_focused());

        // Keep window title in sync with current track.
        let title = ui.window_title();
        if title != last_title {
            window.set_title(&title);
            last_title = title;
        }

        if needs_resize {
            let (w, h) = window.phys_size();
            if (w, h) != vk.extent() {
                vk.resize(w, h)?;
            }
            ui.width = w;
            ui.height = h;
            ui.scale = window.scale();
            needs_resize = false;
            ui.dirty = true;
        }

        if ui.dirty {
            let tf = Instant::now();
            text.maybe_reset_atlas();
            ui.build_draw_list(&mut text, &mut dl, Some(&mut covers));
            window.set_cursor_shape(ui.cursor_shape());
            let mut post_actions = ui.take_actions();
            let more_actions = ui.maybe_load_more();
            let triggered_more = !more_actions.is_empty();
            post_actions.extend(more_actions);
            if !post_actions.is_empty() {
                dispatch_actions(post_actions, &mut client, &mut ui);
            }
            let atlas = text.peek_atlas_upload(vulkan::GLYPH_STAGING_ROWS);
            let want_next_frame = vk.has_pending_tile_uploads() || text.has_pending_upload();
            if want_next_frame {
                window.arm_frame_callback();
            }
            match vk.render_rgba(ui.clear_rgba(), &dl.prims, atlas)? {
                true => {
                    if let Some(up) = atlas {
                        text.commit_atlas_upload(up.y1, up.clear);
                    }
                    ui.last_cpu_us = tf.elapsed().as_micros() as u64;
                    ui.last_prims = dl.prims.len();
                    ui.frame += 1;
                    ui.dirty = triggered_more;
                }
                false => {
                    needs_resize = true;
                }
            }
        }

        let covers_busy = vk.has_pending_tile_uploads() || covers.has_pending();
        if covers_were_busy && !covers_busy {
            trim_allocator(true);
        }
        covers_were_busy = covers_busy;

        // Sync epoll registrations for watch_fd and rpc_fd (EPOLLOUT only when queued).
        if client.rpc_fd().is_none() {
            meter_inflight = false;
        }
        client_epoll.sync(&epoll, &client);

        let anim_ms = ui.desired_anim_ms() as i64;
        let base_timer_ms = if anim_ms > 0 {
            anim_ms
        } else if !client.is_connected() {
            2000
        } else {
            0
        };
        let hover_ms = ui
            .hover_warm_remaining_ms(Instant::now())
            .map(|ms| ms as i64);
        let desired_timer_ms = match (base_timer_ms, hover_ms) {
            (0, Some(h)) => h,
            (b, Some(h)) => b.min(h),
            (b, None) => b,
        };
        timer.set_interval_ms(desired_timer_ms);

        // Flush Wayland requests and sleep in epoll_wait with 0 CPU until an event arrives.
        window.flush();
        if let Some(guard) = window.prepare_read() {
            let n = epoll.wait(&mut events, -1);
            if n > 0 {
                let mut wl_ready = false;
                let mut cover_ready = false;
                let mut timer_ready = false;
                let mut watch_ready = false;
                let mut rpc_ready = false;

                for ev in &events[..n] {
                    match ev.u64 {
                        TOK_WL => wl_ready = true,
                        TOK_COVER => cover_ready = true,
                        TOK_TIMER => timer_ready = true,
                        TOK_WATCH => watch_ready = true,
                        TOK_RPC => rpc_ready = true,
                        _ => {}
                    }
                }

                if wl_ready {
                    let _ = guard.read();
                } else {
                    drop(guard);
                }

                if cover_ready {
                    covers.drain_eventfd();
                    let decoded = covers.poll_decoded(ui.frame);
                    if !decoded.is_empty() {
                        for (x, y, w, h, rgba) in decoded {
                            vk.queue_tile_upload(x, y, w, h, rgba);
                        }
                        ui.dirty = true;
                    }
                }

                if watch_ready {
                    let resps = client.poll_watch();
                    for resp in resps {
                        ui.handle_response(resp, Some(&mut covers));
                    }
                    if !client.is_connected() {
                        meter_inflight = false;
                        ui.set_connected(false);
                    }
                }

                if rpc_ready {
                    let resps = client.flush_and_poll_rpc();
                    for resp in resps {
                        if matches!(resp, client::Response::UiMeter { .. }) {
                            meter_inflight = false;
                        }
                        ui.handle_response(resp, Some(&mut covers));
                    }
                    if client.rpc_fd().is_none() {
                        meter_inflight = false;
                    }
                    if !client.is_connected() {
                        ui.set_connected(false);
                    }
                }

                if timer_ready {
                    timer.drain();
                    if !client.is_connected() && last_reconnect.elapsed() >= Duration::from_secs(2)
                    {
                        last_reconnect = Instant::now();
                        if client.try_reconnect() {
                            meter_inflight = false;
                            ui.set_connected(true);
                        }
                    }
                    if ui.is_playing()
                        && client.is_connected()
                        && !meter_inflight
                        && cli.bench_frames.is_none()
                    {
                        client.ui_meter();
                        meter_inflight = true;
                    }
                    if ui.has_active_animation() {
                        ui.tick_anim();
                    } else if ui.is_playing() {
                        ui.tick_playback();
                    }
                    if ui.poll_hover_warm(Instant::now()) {
                        let warm_actions = ui.take_actions();
                        if !warm_actions.is_empty() {
                            dispatch_actions(warm_actions, &mut client, &mut ui);
                        }
                    }
                }
            } else {
                drop(guard);
            }
        }

        let mut cursor_dirty = false;
        let mut scrolled = false;
        let prev_scroll = ui.scroll_y;
        for ev in window.dispatch_pending()? {
            if matches!(ev, WaylandEvent::Resize { .. }) {
                needs_resize = true;
            }
            if matches!(
                ev,
                WaylandEvent::PointerMove { .. }
                    | WaylandEvent::PointerButton { .. }
                    | WaylandEvent::PointerScroll { .. }
                    | WaylandEvent::PointerLeave
            ) {
                cursor_dirty = true;
            }
            if matches!(ev, WaylandEvent::PointerScroll { .. })
                && ui.active_layer() == ui::InputLayer::Base
            {
                scrolled = true;
            }
            ui.handle_event(ev);
        }
        ui.set_focused(window.keyboard_focused());
        if ui.active_layer() == ui::InputLayer::Base
            && (scrolled || (ui.scroll_y - prev_scroll).abs() > 0.01)
        {
            let more = ui.maybe_load_more();
            if !more.is_empty() {
                dispatch_actions(more, &mut client, &mut ui);
            }
        }
        if cursor_dirty {
            window.set_cursor_shape(ui.cursor_shape());
        }
    }

    Ok(())
}
