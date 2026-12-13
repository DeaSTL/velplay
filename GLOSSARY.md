# velplay

A desktop and CLI music player for Subsonic-compatible servers and internet radio, running as a single background-capable instance controlled by a window, CLI, and MPRIS.

## Language

### Playback

**Engine**:
The single owner of active playback state, controlling the **Queue**, active **Station**, **PlayState**, volume, **Mix** lifecycle, and scrobbling.
_Avoid_: Player, backend, playback service

**Queue**:
The ordered list of songs lined up for playback, with a current position and repeat mode.
_Avoid_: Playlist (which is a saved server-side collection)

**Mix**:
An endless playback mode seeded from a song, artist, or album that tops up the **Queue** with similar songs as playback advances.
_Avoid_: Radio (which is a live internet stream), autoplay

**Station**:
A live internet radio stream that plays in place of the **Queue** without losing the **Queue**'s position.
_Avoid_: Radio channel, stream

**PlayState**:
The playback lifecycle state of the **Engine**: stopped, loading, playing, or paused.
_Avoid_: State, player state

**Status**:
A point-in-time snapshot of the **Engine**'s **PlayState**, active song or **Station**, **Queue** position, volume, and playback capabilities shared with external controllers.
_Avoid_: Playback state, snapshot

### Authentication

**Credentials**:
The server address, username, and password resolved from user configuration or remembered login storage.
_Avoid_: Session, saved login

**Session**:
A verified, authenticated connection to a Subsonic server returned after signing in with **Credentials**, optionally accompanied by a non-fatal persistence warning.
_Avoid_: Login, client state

### Window

**LibraryStore**:
The window's in-memory store of fetched catalog data, cover art, artwork tints, and star state across views.
_Avoid_: Cache, data bag

**Navigation**:
The window's browsing state: active page, back/forward history, per-page filters and pagination caps, visible selectable spots, and overlay state.
_Avoid_: Router, view state
