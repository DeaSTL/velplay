//! Ultra-lightweight CLI controller (`velplay`) for `velplayd`.
//!
//! Speaks JSON-lines directly over the Unix control socket with zero audio,
//! HTTP/TLS, async runtime, D-Bus, or GUI dependencies.

mod wire;

use anyhow::{Context, Result, bail};
use clap::{Args, Parser, Subcommand, ValueEnum};
use std::fs::File;
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Command as Process, ExitCode, Stdio};
use std::time::{Duration, Instant};
use wire::{
    Conn, Found, ItemSource, PATIENCE, Queue, Repeat, Request, Response, Song, Status, Target,
    clock,
};

/// Exit status when there's no running daemon to query.
const NOT_RUNNING: u8 = 3;
/// How long a freshly spawned `velplayd` gets to bind its control socket.
const STARTUP: Duration = Duration::from_secs(10);

#[derive(Parser)]
#[command(
    name = "velplay",
    version,
    about = "Control a running velplay daemon.",
    long_about = "Control a running velplay daemon.\n\n\
        Run with no command to open the window; every command steers the \
        running velplayd instance, starting it in the background if need be.",
    after_help = "Things to play are named by kind and then a search:\n  \
        velplay play album moon safari\n  \
        velplay add --next song la femme d'argent\n  \
        velplay mix artist khruangbin\n  \
        velplay play starred"
)]
struct Cli {
    #[command(subcommand)]
    command: Option<Command>,

    /// Print the daemon's answers as JSON, one object per line.
    #[arg(long, global = true)]
    json: bool,
}

#[derive(Subcommand)]
enum Command {
    /// Open the window (the same as no command).
    Show,
    /// Close the window; the music keeps playing.
    Hide,
    /// Stop the music and quit.
    Quit,

    /// Show what's playing.
    Status(Format),
    /// Show the status now and again whenever it changes, until interrupted.
    Watch(Format),

    /// Resume, or play something in place of the queue.
    Play(Thing),
    /// Pause, if playing.
    Pause,
    /// Play or pause.
    Toggle,
    /// Stop; playing again starts the song over.
    Stop,
    /// Skip to the next song.
    Next,
    /// Go back a song, or to the start of this one.
    Prev,
    /// Jump within the song: 1:23, 83 (seconds), +10 or -10.
    Seek {
        #[arg(allow_hyphen_values = true)]
        position: String,
    },
    /// Show or set the volume: 60, +5 or -5.
    Volume {
        #[arg(allow_hyphen_values = true)]
        level: Option<String>,
    },
    /// Mute or unmute; toggles if not told which.
    Mute { state: Option<OnOff> },
    /// Set repeat, or cycle off, all, one.
    Repeat { mode: Option<RepeatMode> },
    /// Shuffle the songs after the current one.
    Shuffle,

    /// List the queue, or change it.
    Queue {
        #[command(subcommand)]
        action: Option<QueueAction>,
    },
    /// Add to the end of the queue, or after the current song.
    Add {
        /// Play after the current song instead.
        #[arg(long, short)]
        next: bool,
        #[command(flatten)]
        thing: Thing,
    },
    /// Start an endless mix of similar songs, from the current song or something else.
    Mix(Thing),
    /// Play a radio station, or list them.
    Radio { station: Vec<String> },
    /// Star the current song, or something else.
    Star(Thing),
    /// Unstar the current song, or something else.
    Unstar(Thing),

    /// Search the library.
    Search {
        #[arg(required = true)]
        query: Vec<String>,
    },
    /// List the playlists.
    Playlists,
    /// List the radio stations.
    Stations,
}

#[derive(Subcommand)]
enum QueueAction {
    /// List the queue (the default).
    List,
    /// Add to the end of the queue, or after the current song.
    Add {
        #[arg(long, short)]
        next: bool,
        #[command(flatten)]
        thing: Thing,
    },
    /// Play the song at a position, counting from 1.
    Jump { position: usize },
    /// Remove the song at a position.
    Remove { position: usize },
    /// Move a song from one position to another.
    Move { from: usize, to: usize },
    /// Remove everything but the current song.
    Clear,
    /// Shuffle the songs after the current one.
    Shuffle,
}

/// Something in the library: a kind, then what to search for.
#[derive(Args)]
struct Thing {
    kind: Option<KindArg>,
    /// What to search for, e.g. an album's name.
    query: Vec<String>,
}

#[derive(Clone, Copy, ValueEnum)]
enum KindArg {
    Song,
    Album,
    Artist,
    Playlist,
    /// All starred songs.
    Starred,
}

#[derive(Args)]
struct Format {
    /// A template such as "{artist} - {title}". Fields: title, artist, album,
    /// state, icon, position, duration, volume, muted, repeat, index, length,
    /// mix, station, cover.
    #[arg(long, short)]
    format: Option<String>,
}

#[derive(Clone, Copy, ValueEnum)]
enum OnOff {
    On,
    Off,
}

#[derive(Clone, Copy, ValueEnum)]
enum RepeatMode {
    Off,
    All,
    One,
}

impl Thing {
    /// `None` when nothing was named, e.g. `velplay play` to resume.
    fn target(&self) -> Result<Option<Target>> {
        let query = self.query.join(" ");
        let Some(kind) = self.kind else {
            return Ok(None);
        };
        let kind = match kind {
            KindArg::Song => wire::Kind::Song,
            KindArg::Album => wire::Kind::Album,
            KindArg::Artist => wire::Kind::Artist,
            KindArg::Playlist => wire::Kind::Playlist,
            KindArg::Starred => wire::Kind::Starred,
        };
        if query.trim().is_empty() && kind != wire::Kind::Starred {
            bail!("say which {kind}, e.g. `{kind} moon safari`");
        }
        Ok(Some(Target { kind, query }))
    }

    fn required(&self) -> Result<Target> {
        self.target()?
            .context("say what: song, album, artist, playlist or starred, then a search")
    }
}

/// How to print a status response.
enum View {
    Plain,
    Template(String),
    /// `volume` with no level: just the volume.
    Volume,
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let command = cli.command.unwrap_or(Command::Show);
    run(command, cli.json).unwrap_or_else(|e| {
        eprintln!("velplay: {e:#}");
        ExitCode::FAILURE
    })
}

fn run(command: Command, json: bool) -> Result<ExitCode> {
    if let Command::Watch(format) = &command {
        return watch(format, json);
    }
    let view = match &command {
        Command::Status(format) => format.format.clone().map_or(View::Plain, View::Template),
        Command::Volume { level: None } => View::Volume,
        _ => View::Plain,
    };
    let request = build_request(command)?;
    let mut conn = match Conn::connect() {
        Ok(conn) => conn,
        Err(_) if !starts_daemon(&request) => {
            if matches!(request, Request::Status | Request::Queue) {
                eprintln!("velplay isn't running");
                return Ok(ExitCode::from(NOT_RUNNING));
            }
            return Ok(ExitCode::SUCCESS);
        }
        Err(_) => start_daemon()?,
    };
    conn.patience(Some(PATIENCE))?;
    let response = conn.ask(&request)?;
    if json {
        println!("{}", serde_json::to_string(&response)?);
        let failed = matches!(response, Response::Error { .. });
        return Ok(if failed {
            ExitCode::FAILURE
        } else {
            ExitCode::SUCCESS
        });
    }
    print(response, &view)
}

fn build_request(command: Command) -> Result<Request> {
    let to_index = |position: usize| {
        position
            .checked_sub(1)
            .context("queue positions count from 1")
    };
    Ok(match command {
        Command::Show => Request::Show,
        Command::Hide => Request::Hide,
        Command::Quit => Request::Quit,
        Command::Status(_) | Command::Volume { level: None } => Request::Status,
        Command::Play(thing) => Request::Play {
            target: thing.target()?,
        },
        Command::Pause => Request::Pause,
        Command::Toggle => Request::Toggle,
        Command::Stop => Request::Stop,
        Command::Next => Request::Next,
        Command::Prev => Request::Prev,
        Command::Seek { position } => {
            let (secs, relative) = parse_position(&position)?;
            Request::Seek { secs, relative }
        }
        Command::Volume { level: Some(level) } => {
            let (percent, relative) = parse_level(&level)?;
            Request::Volume { percent, relative }
        }
        Command::Mute { state } => Request::Mute {
            on: state.map(|s| matches!(s, OnOff::On)),
        },
        Command::Repeat { mode } => Request::Repeat {
            mode: mode.map(|m| match m {
                RepeatMode::Off => Repeat::Off,
                RepeatMode::All => Repeat::All,
                RepeatMode::One => Repeat::One,
            }),
        },
        Command::Shuffle
        | Command::Queue {
            action: Some(QueueAction::Shuffle),
        } => Request::Shuffle,
        Command::Queue {
            action: None | Some(QueueAction::List),
        } => Request::Queue,
        Command::Add { next, thing }
        | Command::Queue {
            action: Some(QueueAction::Add { next, thing }),
        } => Request::Add {
            target: thing.required()?,
            next,
        },
        Command::Queue {
            action: Some(QueueAction::Jump { position }),
        } => Request::Jump {
            index: to_index(position)?,
        },
        Command::Queue {
            action: Some(QueueAction::Remove { position }),
        } => Request::Remove {
            index: to_index(position)?,
        },
        Command::Queue {
            action: Some(QueueAction::Move { from, to }),
        } => Request::Move {
            from: to_index(from)?,
            to: to_index(to)?,
        },
        Command::Queue {
            action: Some(QueueAction::Clear),
        } => Request::Clear,
        Command::Mix(thing) => Request::Mix {
            seed: thing.target()?,
        },
        Command::Radio { station } if station.is_empty() => Request::Stations,
        Command::Radio { station } => Request::Radio {
            station: station.join(" "),
        },
        Command::Star(thing) => Request::Star {
            target: thing.target()?,
            on: true,
        },
        Command::Unstar(thing) => Request::Star {
            target: thing.target()?,
            on: false,
        },
        Command::Search { query } => Request::Search {
            query: query.join(" "),
        },
        Command::Playlists => Request::Playlists,
        Command::Stations => Request::Stations,
        Command::Watch(_) => unreachable!("handled before asking the daemon"),
    })
}

/// Whether the request should auto-start `velplayd` when no daemon is running.
fn starts_daemon(request: &Request) -> bool {
    !matches!(
        request,
        Request::Status
            | Request::Watch
            | Request::Hide
            | Request::Quit
            | Request::Queue
            | Request::Pause
            | Request::Stop
    )
}

/// Locates `velplayd` next to our own executable first, falling back to `PATH`.
fn daemon_bin() -> PathBuf {
    if let Ok(exe) = std::env::current_exe()
        && let Some(sibling) = exe.parent().map(|dir| dir.join("velplayd"))
        && sibling.is_file()
    {
        return sibling;
    }
    PathBuf::from("velplayd")
}

/// Spawns `velplayd` in its own process group and waits with exponential backoff
/// (`15ms -> 30ms -> 60ms -> 100ms`, up to 10s) until the control socket answers.
fn start_daemon() -> Result<Conn> {
    let bin = daemon_bin();
    let log = log_path();
    let output = match log.as_ref().and_then(|p| File::create(p).ok()) {
        Some(file) => Stdio::from(file),
        None => Stdio::null(),
    };
    let mut child = Process::new(&bin)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(output)
        .process_group(0)
        .spawn()
        .with_context(|| format!("couldn't start {}", bin.display()))?;

    let since = Instant::now();
    let mut backoff_ms = 15u64;
    loop {
        if let Ok(conn) = Conn::connect() {
            return Ok(conn);
        }
        let see_log = || match &log {
            Some(path) => format!("; see {}", path.display()),
            None => String::new(),
        };
        if let Some(status) = child.try_wait()? {
            bail!("velplayd stopped as it started ({status}){}", see_log());
        }
        if since.elapsed() > STARTUP {
            bail!("velplayd didn't start listening in time{}", see_log());
        }
        std::thread::sleep(Duration::from_millis(backoff_ms));
        backoff_ms = (backoff_ms * 2).min(100);
    }
}

fn log_path() -> Option<PathBuf> {
    let dir = dirs::state_dir()
        .or_else(dirs::data_local_dir)?
        .join("velplay");
    std::fs::create_dir_all(&dir).ok()?;
    Some(dir.join("velplayd.log"))
}

/// Prints each status as it arrives, skipping unchanged lines. While nothing is
/// running, prints a single empty line (so status bars clear) and polls every 2s.
fn watch(format: &Format, json: bool) -> Result<ExitCode> {
    let mut last: Option<String> = None;
    loop {
        let Ok(mut conn) = Conn::connect() else {
            if last.as_deref() != Some("") {
                println!();
                last = Some(String::new());
            }
            std::thread::sleep(Duration::from_secs(2));
            continue;
        };
        let _ = conn.watch(|status| {
            let line = match (&format.format, json) {
                (_, true) => serde_json::to_string(&status)?,
                (Some(template), false) => fill(template, &status),
                (None, false) => describe(&status),
            };
            if last.as_ref() != Some(&line) {
                println!("{line}");
                last = Some(line);
            }
            Ok(())
        });
    }
}

fn print(response: Response, view: &View) -> Result<ExitCode> {
    match response {
        Response::Ok { message } => {
            if let Some(message) = message {
                println!("{message}");
            }
        }
        Response::Error { message } => {
            eprintln!("velplay: {message}");
            return Ok(ExitCode::FAILURE);
        }
        Response::Status(status) => match view {
            View::Plain => println!("{}", describe(&status)),
            View::Template(template) => println!("{}", fill(template, &status)),
            View::Volume => println!("{}", volume_of(&status)),
        },
        Response::Queue(queue) => print_queue(&queue),
        Response::Found(found) => print_found(&found),
        Response::Playlists { playlists } => {
            for p in playlists {
                println!(
                    "{}  ({} songs){}",
                    p.name,
                    p.song_count,
                    provider_tag(p.source.as_deref())
                );
            }
        }
        Response::Stations { stations } => {
            for s in stations {
                println!("{}{}", s.name, provider_tag(s.source.as_deref()));
            }
        }
        other => println!("{}", serde_json::to_string(&other)?),
    }
    Ok(ExitCode::SUCCESS)
}

fn volume_of(status: &Status) -> String {
    if status.muted {
        format!("{}% (muted)", status.volume)
    } else {
        format!("{}%", status.volume)
    }
}

fn provider_tag(source: Option<&ItemSource>) -> String {
    let Some(src) = source else {
        return String::new();
    };
    let code = match src.provider.as_str() {
        "subsonic" => "SUB",
        "local" => "LOCAL",
        "jellyfin" => "JF",
        "plex" => "PLEX",
        "radio" => "RADIO",
        "ytmusic" => "YTM",
        other => return format!(" [{}]", other.to_ascii_uppercase()),
    };
    format!(" [{code}]")
}

/// Human-readable multi-line status summary.
fn describe(status: &Status) -> String {
    let mark = status.state.icon();
    let mut lines = Vec::new();
    match (&status.radio, &status.song) {
        (Some(radio), _) => {
            lines.push(format!(
                "{mark} {}",
                radio.title.as_deref().unwrap_or(&radio.station)
            ));
            lines.push(format!("  radio: {}", radio.station));
        }
        (None, Some(song)) => {
            lines.push(format!(
                "{mark} {}{}",
                song.title,
                provider_tag(song.source.as_deref())
            ));
            lines.push(format!("  {} \u{2014} {}", song.artist, song.album));
        }
        (None, None) => lines.push(format!("{mark} nothing playing")),
    }
    let mut facts = Vec::new();
    if status.song.is_some() && status.radio.is_none() {
        facts.push(format!(
            "{} / {}",
            clock(status.position.max(0.0) as u64),
            clock(status.duration)
        ));
    }
    if let Some(i) = status.index {
        facts.push(format!("song {} of {}", i + 1, status.length));
    }
    facts.push(format!("volume {}", volume_of(status)));
    if status.repeat != Repeat::Off {
        facts.push(status.repeat.label().to_owned());
    }
    if let Some(mix) = &status.mix {
        facts.push(format!("mix from {mix}"));
    }
    if !status.omni_profiles.is_empty() {
        let n = status.omni_profiles.len();
        let noun = if n == 1 { "provider" } else { "providers" };
        facts.push(format!("omni ({n} {noun})"));
    }
    lines.push(format!("  {}", facts.join(" \u{b7} ")));
    lines.join("\n")
}

/// Fills `{field}` placeholders in a format template; unknown fields stay verbatim.
fn fill(template: &str, status: &Status) -> String {
    let song = status.song.as_ref();
    let field = |name: &str| -> Option<String> {
        Some(match name {
            "title" => match &status.radio {
                Some(radio) => radio.title.clone().unwrap_or_else(|| radio.station.clone()),
                None => song.map(|s| s.title.clone()).unwrap_or_default(),
            },
            "artist" => song.map(|s| s.artist.clone()).unwrap_or_default(),
            "album" => song.map(|s| s.album.clone()).unwrap_or_default(),
            "state" => status.state.as_str().to_owned(),
            "icon" => status.state.icon().to_owned(),
            "position" => clock(status.position.max(0.0) as u64),
            "duration" => clock(status.duration),
            "volume" => status.volume.to_string(),
            "muted" => status.muted.to_string(),
            "repeat" => status.repeat.as_str().to_owned(),
            "index" => status
                .index
                .map(|i| (i + 1).to_string())
                .unwrap_or_default(),
            "length" => status.length.to_string(),
            "mix" => status.mix.clone().unwrap_or_default(),
            "station" => status
                .radio
                .as_ref()
                .map(|r| r.station.clone())
                .unwrap_or_default(),
            "cover" => status
                .cover
                .as_ref()
                .map(|p| p.display().to_string())
                .unwrap_or_default(),
            _ => return None,
        })
    };
    let mut out = String::new();
    let mut rest = template;
    while let Some(open) = rest.find('{') {
        out.push_str(&rest[..open]);
        let after = &rest[open + 1..];
        match after
            .find('}')
            .and_then(|close| Some((field(&after[..close])?, close)))
        {
            Some((value, close)) => {
                out.push_str(&value);
                rest = &after[close + 1..];
            }
            None => {
                out.push('{');
                rest = after;
            }
        }
    }
    out.push_str(rest);
    out
}

fn print_queue(queue: &Queue) {
    if queue.songs.is_empty() {
        println!("the queue is empty");
        return;
    }
    if let Some(mix) = &queue.mix {
        println!("mix from {mix}");
    }
    let width = queue.songs.len().to_string().len();
    for (i, song) in queue.songs.iter().enumerate() {
        let mark = if Some(i) == queue.index {
            "\u{25b6}"
        } else {
            " "
        };
        println!("{mark} {:>width$}  {}", i + 1, line(song));
    }
}

fn print_found(found: &Found) {
    if found.artists.is_empty() && found.albums.is_empty() && found.songs.is_empty() {
        println!("nothing found");
        return;
    }
    if !found.artists.is_empty() {
        println!("Artists");
        for a in &found.artists {
            println!("  {}{}", a.name, provider_tag(a.source.as_deref()));
        }
    }
    if !found.albums.is_empty() {
        println!("Albums");
        for a in &found.albums {
            let year = a.year.map(|y| format!(" ({y})")).unwrap_or_default();
            println!(
                "  {} \u{2014} {}{year}{}",
                a.name,
                a.artist,
                provider_tag(a.source.as_deref())
            );
        }
    }
    if !found.songs.is_empty() {
        println!("Songs");
        for s in &found.songs {
            println!("  {}", line(s));
        }
    }
}

fn line(song: &Song) -> String {
    format!(
        "{} \u{2014} {}  {}{}",
        song.title,
        song.artist,
        clock(song.duration),
        provider_tag(song.source.as_deref()),
    )
}

/// "1:23", "83", "+10" or "-10": seconds, and whether they're relative.
fn parse_position(text: &str) -> Result<(f64, bool)> {
    let text = text.trim();
    let (sign, rest) = match text.as_bytes().first() {
        Some(b'+') => (1.0, &text[1..]),
        Some(b'-') => (-1.0, &text[1..]),
        _ => (1.0, text),
    };
    let mut secs = 0.0;
    for part in rest.split(':') {
        let n: f64 = part
            .parse()
            .with_context(|| format!("{text:?} isn't a position like 1:23, 83, +10 or -10"))?;
        secs = secs * 60.0 + n;
    }
    Ok((sign * secs, rest.len() != text.len()))
}

/// "60", "60%", "+5" or "-5": a percentage, and whether it's relative.
fn parse_level(text: &str) -> Result<(i32, bool)> {
    let text = text.trim().trim_end_matches('%');
    let relative = text.starts_with(['+', '-']);
    let n: i32 = text
        .parse()
        .with_context(|| format!("{text:?} isn't a volume like 60, +5 or -5"))?;
    Ok((n, relative))
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;
    use wire::{PlayState, Radio};

    #[test]
    fn parses_positions_and_volume_levels() {
        assert_eq!(parse_position("1:23").unwrap(), (83.0, false));
        assert_eq!(parse_position("83").unwrap(), (83.0, false));
        assert_eq!(parse_position("+10").unwrap(), (10.0, true));
        assert_eq!(parse_position("-1:00").unwrap(), (-60.0, true));
        assert_eq!(parse_position("1:02:03").unwrap(), (3723.0, false));
        assert!(parse_position("soon").is_err());

        assert_eq!(parse_level("60").unwrap(), (60, false));
        assert_eq!(parse_level("60%").unwrap(), (60, false));
        assert_eq!(parse_level("+5").unwrap(), (5, true));
        assert_eq!(parse_level("-5%").unwrap(), (-5, true));
        assert!(parse_level("loud").is_err());
    }

    #[test]
    fn fills_all_template_fields() {
        let song: Song = serde_json::from_value(serde_json::json!({
            "id": "1",
            "title": "Sexy Boy",
            "artist": "Air",
            "album": "Moon Safari",
            "duration": 298
        }))
        .unwrap();
        let status = Status {
            state: PlayState::Playing,
            song: Some(song),
            position: 61.4,
            duration: 298,
            volume: 75,
            muted: true,
            repeat: Repeat::All,
            index: Some(2),
            length: 10,
            mix: Some("Air".into()),
            cover: Some(PathBuf::from("/tmp/cover.jpg")),
            ..Status::default()
        };
        assert_eq!(
            fill(
                "{icon} {artist} - {title} ({album}) [{position}/{duration}] {state} vol={volume} muted={muted} rep={repeat} {index}/{length} mix={mix} cover={cover} {nope}",
                &status
            ),
            "\u{25b6} Air - Sexy Boy (Moon Safari) [1:01/4:58] playing vol=75 muted=true rep=all 3/10 mix=Air cover=/tmp/cover.jpg {nope}"
        );

        let radio = Status {
            radio: Some(Radio {
                station: "FIP".into(),
                title: None,
            }),
            song: None,
            ..status
        };
        assert_eq!(fill("{title} on {station}", &radio), "FIP on FIP");
    }

    #[test]
    fn parses_cli_subcommands_and_builds_requests() {
        // Bare invocation defaults to Show
        let bare = Cli::try_parse_from(["velplay"]).unwrap();
        assert!(bare.command.is_none());

        // Add --next album
        let cli =
            Cli::try_parse_from(["velplay", "add", "--next", "album", "moon", "safari"])
                .unwrap();
        assert_eq!(
            build_request(cli.command.unwrap()).unwrap(),
            Request::Add {
                target: Target {
                    kind: wire::Kind::Album,
                    query: "moon safari".into(),
                },
                next: true,
            }
        );

        // Negative seek & volume
        let seek = Cli::try_parse_from(["velplay", "seek", "-10"]).unwrap();
        assert_eq!(
            build_request(seek.command.unwrap()).unwrap(),
            Request::Seek {
                secs: -10.0,
                relative: true
            }
        );
        let vol = Cli::try_parse_from(["velplay", "volume", "-5"]).unwrap();
        assert_eq!(
            build_request(vol.command.unwrap()).unwrap(),
            Request::Volume {
                percent: -5,
                relative: true
            }
        );

        // Play starred
        let starred = Cli::try_parse_from(["velplay", "play", "starred"]).unwrap();
        assert_eq!(
            build_request(starred.command.unwrap()).unwrap(),
            Request::Play {
                target: Some(Target {
                    kind: wire::Kind::Starred,
                    query: String::new(),
                })
            }
        );

        // Stations & empty radio both map to Request::Stations
        let st = Cli::try_parse_from(["velplay", "stations"]).unwrap();
        assert_eq!(build_request(st.command.unwrap()).unwrap(), Request::Stations);
        let empty_radio = Cli::try_parse_from(["velplay", "radio"]).unwrap();
        assert_eq!(
            build_request(empty_radio.command.unwrap()).unwrap(),
            Request::Stations
        );

        // Queue 1-based indexing converts to 0-based on wire
        let mv = Cli::try_parse_from(["velplay", "queue", "move", "1", "4"]).unwrap();
        assert_eq!(
            build_request(mv.command.unwrap()).unwrap(),
            Request::Move { from: 0, to: 3 }
        );
        let bad_jump = Cli::try_parse_from(["velplay", "queue", "jump", "0"]).unwrap();
        assert!(build_request(bad_jump.command.unwrap()).is_err());

        // Global --json + status -f
        let status = Cli::try_parse_from([
            "velplay",
            "--json",
            "status",
            "-f",
            "{icon} {title}",
        ])
        .unwrap();
        assert!(status.json);

        // Verify clap schema integrity
        Cli::command().debug_assert();
    }

    #[test]
    fn starts_daemon_matches_expected_commands() {
        assert!(!starts_daemon(&Request::Status));
        assert!(!starts_daemon(&Request::Watch));
        assert!(!starts_daemon(&Request::Hide));
        assert!(!starts_daemon(&Request::Quit));
        assert!(!starts_daemon(&Request::Queue));
        assert!(!starts_daemon(&Request::Pause));
        assert!(!starts_daemon(&Request::Stop));

        assert!(starts_daemon(&Request::Show));
        assert!(starts_daemon(&Request::Play { target: None }));
        assert!(starts_daemon(&Request::Toggle));
        assert!(starts_daemon(&Request::Next));
        assert!(starts_daemon(&Request::Prev));
        assert!(starts_daemon(&Request::Playlists));
        assert!(starts_daemon(&Request::Stations));
        assert!(starts_daemon(&Request::Search {
            query: "air".into()
        }));
    }

    #[test]
    fn describe_and_line_include_omni_provider_tags_when_present() {
        let plain_song: Song = serde_json::from_value(serde_json::json!({
            "id": "s1",
            "title": "Sexy Boy",
            "artist": "Air",
            "album": "Moon Safari",
            "duration": 298
        }))
        .unwrap();
        assert_eq!(line(&plain_song), "Sexy Boy \u{2014} Air  4:58");

        let ytm_song: Song = serde_json::from_value(serde_json::json!({
            "id": "omni:abc:s1",
            "title": "Sexy Boy",
            "artist": "Air",
            "album": "Moon Safari",
            "duration": 298,
            "source": {
                "profileId": "ytmusic:guest",
                "provider": "ytmusic",
                "label": "YouTube Music (Guest)"
            }
        }))
        .unwrap();
        assert_eq!(line(&ytm_song), "Sexy Boy \u{2014} Air  4:58 [YTM]");

        let status = Status {
            state: PlayState::Playing,
            song: Some(ytm_song),
            position: 61.0,
            duration: 298,
            volume: 80,
            provider: Some("All Providers".into()),
            profile_id: Some("omni".into()),
            omni_profiles: vec![
                wire::OmniProfileInfo {
                    id: "local:a".into(),
                    provider: "local".into(),
                    label: "Local".into(),
                    capabilities: wire::BackendCapabilities::default(),
                },
                wire::OmniProfileInfo {
                    id: "ytmusic:guest".into(),
                    provider: "ytmusic".into(),
                    label: "YTM".into(),
                    capabilities: wire::BackendCapabilities::default(),
                },
            ],
            ..Status::default()
        };
        let text = describe(&status);
        assert!(text.contains("Sexy Boy [YTM]"), "got: {text}");
        assert!(text.contains("omni (2 providers)"), "got: {text}");
    }
}
