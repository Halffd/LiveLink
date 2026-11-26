# Player backends

LiveLink has **two ways to show a picture**, and the server picks one per
run. Most confusion about this codebase comes from reading the docs for one
backend while looking at the code for the other. This page is the map.

## The two backends

|  | **Subprocess player** (the original) | **Player window** (`embedded`) |
|---|---|---|
| Code | `src/services/player.rs`, `src/services/mpv.rs` | `src/player_ui/`, `src/services/libmpv.rs` |
| What it is | `fork()` + `exec mpv` per stream, one OS process | one `lvp`/`livelink-player` process per screen, window stays up |
| Video output | mpv's own window | libmpv renders into an FBO → an egui texture |
| Language features | none (subtitles only if mpv loads them) | whisper panel, reading mode, SRS, subtitle overlay |
| Multi-screen | the server spawns one player per screen | the server (or something else) spawns one `lvp` per screen |
| Selected by | any other `player_type` | `player_type: "embedded"` |

## Which one runs

`Orchestrator::window_playback()` (`src/core/orchestrator/mod.rs`) is
`config.player_type == "embedded"`. It is a **deployment choice, not a
per-screen one**: every screen in a run uses the same backend.

Both modes keep the same server-side machinery — queues, watched history,
filters, screen state, network recovery. Only the last hop differs.

## The bridge: control ports

When a screen plays in a player window, the server still owns that screen's
state but the *window* owns playback. The two talk over a TCP control port
(`src/player_ui/control.rs`):

- One line-delimited JSON command per connection; `{"cmd":"play","url":...}`,
  `{"cmd":"pause"}`, `{"cmd":"volume","value":50}`, `{"cmd":"sub-add","url":...}`, …
- A window on screen **N** listens on `3100 + N` (`DEFAULT_BASE_PORT`), the
  same convention the server uses when it forwards stream changes.
- `control::send_command(port, line)` is the client side, used from:
  - `src/core/orchestrator/player_ops.rs` — server-driven pause/volume/seek,
  - `src/services/transcript.rs` — attaching generated `.srt` files
    (`{"cmd":"sub-add","url":"<file>"}`),
  - scripts and anything else that wants to drive a window.

A window that is not listening means the window is closed;
`send_command` fails with connection refused, which callers treat as a
no-op, not an error.

## Because of this, pause/volume/seek behave differently

In subprocess mode the server drives the mpv process directly. In embedded
mode the same server call must be forwarded to the window instead, or it
would silently do nothing. `player_ops.rs` therefore branches on
`window_playback()` and forwards — both paths are exercised by unit tests
that check the generated JSON lines.

## Local video library in `lvp`

The standalone `lvp` window includes a native Rust/egui video library browser.
It has no JavaScript or webview layer:

- `lvp` opens the library automatically when no media argument is supplied.
- `lvp --library /path/to/videos` selects a different library root.
  `lvp --browser` opens the library even when media was supplied.
- Press `d` at any time to toggle the library; the 📁 button and the
  right-click menu provide the same action.
- Search covers the complete library. Click a card to inspect it, then use
  **Play selected video**, press Enter, or double-click it.
- Sidecar `.srt`, `.vtt`, `.ass`, and `.ssa` files are matched automatically,
  attached to the video, and shown in the existing subtitle-list side rail.

### Episode history and playback state

Library state is stored atomically in `<config-dir>/player-library.json`.
Media identity uses canonical paths, so moving between library views does not
depend on filenames alone.

- **Continue** lists partially played episodes. Reopening one seeks to its
  saved position.
- **History** lists tracked episodes newest first.
- **Planned**, **Watched**, and **Dropped** filter explicit episode status.
  Playback progress remains separate from an explicit user status.
- Playback progress is checkpointed while a local file plays. Reaching EOF
  marks an episode watched unless the user explicitly chose another status.
- Search understands common forms such as `Frieren S01E02`,
  `Frieren Episode 2`, `Frieren E02`, and `Frieren - 02`.

Episode-search shortcuts follow Animebook behavior:

- `O` opens an episode-aware Desuarchive search using inferred series and
  episode.
- `Alt+O` opens the episode dialog with editable title and episode fields.
- `Shift+O` opens the same dialog for a title override while preserving the
  inferred episode.
- `Y` toggles visibility of the **← Videos** button.

The details panel can open the containing folder and search Reddit,
X/Twitter, the 4chan archive, and Desuarchive. **Find 4chan threads** queries
Desuarchive's archive API in a worker thread and ranks episode-specific
threads first.

### AniList and MyAnimeList

Tracker credentials are optional. Enter them in **Player settings → Anime
trackers**, or use these environment overrides:

- `LIVELINK_ANILIST_TOKEN`
- `LIVELINK_MAL_CLIENT_ID`
- `LIVELINK_MAL_TOKEN`

Settings persist in `<config-dir>/player-ui.toml`; environment values take
precedence. Tokens saved in the TOML file are plaintext, so protect that file
or keep credentials in environment variables. AniList title search works with
its public API. Reading and writing list entries requires the corresponding
credentials.

For each local series:

1. Search AniList or MyAnimeList from the details panel.
2. Select returned title to link its media ID.
3. Use **Sync AniList** or **Sync MAL** to push local watched progress and
   series status.
4. Use **Pull AniList** or **Pull MAL** to apply remote progress to linked
   local episodes.

Tracker requests run outside the UI thread and use finite connect and request
timeouts.

## Choosing

- Want the learning features (whisper panel, reading mode, SRS notes,
  subtitle overlay): use `embedded`.
- Want plain TV with no overlay UI and no crash surface: use the subprocess
  player.

Both are first-class; the subprocess path is not deprecated and is what most
of the original docs describe.