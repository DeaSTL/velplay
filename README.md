# velplay

Fast, native Wayland/Vulkan music player suite built on [`vellum`](https://github.com/DeaSTL/vellum), with a headless multi-backend playback daemon, zero-dependency CLI controller, and single-draw-call SDF desktop UI.

## Binaries

- `velplay` (`crates/ctl`) — Lightweight CLI controller for `velplayd` (`velplay play`, `velplay status`, `velplay queue`, `velplay mix`, etc.).
- `velplayd` (`crates/daemon`) — Headless playback, catalog RPC, Unix IPC (`$XDG_RUNTIME_DIR/velplay.sock`), and MPRIS (`org.mpris.MediaPlayer2.velplay`) daemon supporting Subsonic, Local, Jellyfin, Plex, Internet Radio, and YouTube Music backends.
- `velplayui` (`crates/ui`) — Bare Vulkan 1.3 + direct Wayland + `epoll` + `swash` desktop client built on `vellum`, featuring editorial palettes, selective per-zone transparency, and a docked Vim Ex-command bar (`:`).

## Vim Command Bar (`:`)

Press `:` anywhere (or click the bottom bar) to run Ex commands with fuzzy completion and ghost hints:

- `:play`, `:pause`, `:toggle`, `:next`, `:prev`
- `:queue`, `:shuffle`, `:repeat`, `:mute`, `:mix`, `:ascii`
- `:theme <monolith|atelier|espresso|paper>`
- `:opacity` / `:op` / `:alpha` `[preset|zone] [0.0..1.0|%]`
  - Presets: `solid`, `content-only`, `frosted`, `glass`
  - Zones: `library`, `sidebar`, `queue`, `header`, `bar`, `overlays`, `scrim`, `unfocused`
- `:q` / `:quit`

## Development

Requires [`vellum`](https://github.com/DeaSTL/vellum) cloned as a sibling directory (`../vellum`):

```bash
git clone https://github.com/DeaSTL/vellum ../vellum
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

## License

MIT — Copyright (c) 2026 DeaSTL
