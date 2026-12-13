# Keep global theme palette lookup in style functions

`crates/app/src/style.rs` (28 style functions plus custom canvas widgets) ignores iced's `&Theme` argument and reads the active palette from a global lock instead of threading a custom iced `Theme` type through every `Element` in the app. We keep this trade-off because velplay renders a single window with one active theme, so replacing `iced::Theme` across every view would create wide mechanical churn for no real second adapter; theme resolution and disk persistence are still decoupled from the global lock for testability and async switching.

## Considered Options

- **Custom iced `Theme` type across all views**: eliminates the global lock, but forces changing every `Element<'a, Msg>` and style signature across `crates/app` while only one active theme exists at a time.
- **Keep global palette lookup, decouple resolver + async persistence (chosen)**: eliminates UI-thread disk stalls and makes Vicinae/preset resolution testable without touching view signatures. Revisit if multi-window or per-view theming is ever added.
