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

### Hotkeys: Animebook + mpv `input.conf` + settings

Hotkeys are merged in this order:

1. Built-in defaults that port Animebook's player keys and the player's own
   library/reading shortcuts.
2. Active bindings from an mpv `input.conf` file. Raw mpv commands run through
   libmpv; command-palette/uosc script bindings map to the closest native
   window. Later bindings for the same key win, like mpv.
3. `hotkeys` overrides from `<config-dir>/player-ui.toml`.

Reserved defaults stay available when the same key appears in `input.conf`:

- `d` toggles the video library.
- `y` toggles the **← Videos** button.
- uppercase `Y` remains available for mpv's OSC toggle.

Raw mpv commands from `input.conf` replace conflicting default keys. `ignore`
unbinds. `input.conf` key names are case-sensitive: an unmodified uppercase key
(`D`, `T`, `Y`) means Shift+key.

#### Default Animebook-compatible keys

| Key | Action |
|---|---|
| `Space` | play/pause |
| `Enter` | replay current subtitle |
| `S` | replay current subtitle |
| `A` | previous subtitle |
| `Alt+D` | next subtitle (`d` is reserved for library) |
| `W`, `Up` | toggle primary subtitles |
| `Shift+W`, `Shift+Up` | subtitle position up |
| `Down` | replay current subtitle |
| `Shift+Down` | subtitle position down |
| `Left`, `Right` | seek ∓1s |
| `Ctrl+Left`, `Ctrl+Right` | seek ∓15s |
| `P` | cycle auto-pause mode |
| `\`, `\|` | skip next auto-pause |
| `J` | cycle subtitle order |
| `K` | open subtitle selection/list |
| `.` | frame step |
| `,` | frame back step |
| `?` | open hotkey help |
| `;` | open player settings |
| `Shift+S` | save screenshot to temp |
| `C` | copy current subtitle |
| `N` | export current subtitle to `<config-dir>/current-subtitles.srt` |
| `V` | toggle primary subtitles |
| `Shift+V` | toggle stacked secondary subtitles |
| `Alt+V` | toggle ASS override |
| `O` | inferred Animebook episode search |
| `Shift+O` | edit title, preserve inferred episode |
| `Alt+O` | edit title and episode |
| `B` | toggle channel panel (Animebook sidebar) |
| `T` | cycle audio track |
| `Escape` | hide transient UI |
| `PageDown`, `PageUp` | seek ±87s |
| `Shift+PageDown`, `Shift+PageUp` | playlist next/previous |
| `G`, `H` | primary subtitle font size down/up |
| `Shift+G`, `Shift+H` | secondary subtitle font size down/up |
| `-`, `=` | all-lane subtitle font size down/up |
| `L` | open subtitle list |
| `Shift+L` | open subtitle selection |
| `Z`, `X` | primary subtitle delay earlier/later |
| `Shift+Z`, `Shift+X` | secondary subtitle delay earlier/later |
| `Home`, `End` | seek start/end |
| `0`-`9` | seek to percent of duration |

LiveLink keys kept alongside them:

| Key | Action |
|---|---|
| `d` | toggle video library |
| `y` | toggle **← Videos** button |
| `m` | mute |
| `f` | fullscreen |
| `[` | subtitle scale down |
| `]` | subtitle scale up |
| `Ctrl+[`, `Ctrl+]` | primary subtitle delay |
| `Ctrl+Shift+[`, `Ctrl+Shift+]` | secondary subtitle delay |
| `Ctrl+M` | cycle subtitle mode |
| `Ctrl+S` | toggle stacked subtitles |
| `Ctrl+A` | cycle video aspect |
| `Ctrl+Up`, `Ctrl+Down` | volume up/down |
| `Ctrl+Q` | quit and save watch-later state |
| `F1` | toggle WhisperSubs panel |
| `R` | toggle reading panel |
| `A` | mine current line/selected word (reading panel) |
| `Delete` | delete current subtitle cue and reload edited SRT |
| `U` | undo last deleted subtitle cue |
| `Shift+Delete` | open subtitle-track removal menu |
| `F2` | OCR the current decoded frame and open the frame-OCR panel |
| `F3` | toggle the transcript browser |

#### Cue editing

`Delete` removes the currently visible parsed cue, writes the remaining cues to
`<config-dir>/edited-cues-<sid>-<pid>.srt`, removes the previous edited track, and
loads the new file. `U` restores the most recent deleted cue. `Shift+Delete`
removes whole subtitle tracks through mpv `sub-remove`.

#### Frame OCR

`F2` captures the current decoded mpv frame, opens the frame-OCR panel, shows
the frame, and runs an external tesseract-compatible OCR tool on a worker
thread. The OCR tool is configured with `ocr_tool` and invoked as:

```text
<ocr_tool> <captured-frame.png> stdout
```

The panel captures the image with mpv's own screenshot path, decodes the PNG
into an egui texture, and makes the recognized text box the focused element
when the panel opens. The text stays editable so recognition errors can be
corrected. If the configured OCR tool is unavailable, the frame panel still
opens and reports the OCR failure instead of silently showing no text.

#### Transcript browser

`F3` opens the transcript browser: every `.srt` the transcription worker left
in the cache, and the history of the attempts that produced them. The filter
box matches transcript file names, source URLs, previews, and cue text, so
"that line about the merger arc" finds the transcript and the cues inside it.

The **Files** view lists the transcripts newest-modified first with their cue
count. Selecting one reads its cues from the file itself — the same parser the
subtitle panel uses, so SRT, VTT, and ASS all work — and **Attach to player**
loads it as a subtitle track, exactly like any external subtitle file.

The **History** view is the job log: source, screen, backend/model, start time,
and outcome (`running`, `completed`, `failed`, `cancelled`, `cached`). One row
per source, so re-running a stream updates its row instead of duplicating it.
`Clear log` deletes the log file; it does not touch any transcript.

Both views come from `transcript_dir` (see
[CONFIG.md](CONFIG.md#transcript-history)); the source URL for each file is
resolved from the history log, because the cache file name is a hash of it.
Directory scans run on a worker thread, since counting cues means reading and
parsing every file.

The same data is served to the Android remote by `GET /transcripts`.

#### mpv `input.conf` commands

The file is located in this order when `mpv_input_conf` is empty:

1. `<config-dir>/input.conf`
2. `<config-dir>/mpv/input.conf`
3. `$HOME/.config/mpv/input.conf`

Examples from an mpv file are loaded as raw commands, including:

- `RIGHT` / `LEFT` → `no-osd seek 1 exact`
- `Shift+RIGHT` / `Shift+LEFT` → `no-osd seek 5 exact`
- `Shift+UP` / `Shift+DOWN` → `no-osd seek 30/-30 exact`
- `a`, `d`, `w`, `down` → `no-osd sub-seek -1/1/0/0`
- `7`, `8`, `6`, `5` → mpv video pan
- `1`, `2`, `Ctrl+1`, `Ctrl+2` → mpv video zoom
- `=` → reset video zoom/pan
- `T`, `R` → mpv subtitle position
- `q` → `quit-watch-later`
- `3`, `4` → frame back/step
- `alt+.`, `alt+,` → playlist next/previous
- `-` → cycle OSD level
- `Ctrl+\` → seek 90
- `Z`, `X` → subtitle delay
- `alt+1` … `alt+8` → contrast/brightness/gamma/saturation
- `Ctrl+PGUP`, `Ctrl+PGDWN` → playlist next/previous
- `Ctrl+A` → cycle video aspect
- `D` (uppercase) → cycle deinterlace
- `Y` (uppercase) → toggle OSC/controls
- `y` is reserved for **← Videos**, so bind another key if mpv's `y`
  toggle-ui is required.

Command-palette and uosc script bindings map to native equivalents:

| mpv command | Native action |
|---|---|
| `command_palette … bindings` | open hotkey help |
| `command_palette … commands` | open player settings |
| `command_palette … options` | open player settings |
| `command_palette … properties` | open properties menu |
| `command_palette … playlist` | open playlist menu |
| `command_palette … chapters` | open chapters menu |
| `command_palette … audio` | open audio tracks menu |
| `command_palette … subtitles` | open subtitle selection |
| `command_palette … video` | open video tracks menu |
| `command_palette … profiles` | profiles note |
| `command_palette … audio-devices` | open audio devices menu |
| `uosc/toggle-ui`, `toggle-elements`, `set-min-visibility` | hide transient UI |
| `osc/visibility`, `cycle-values osc` | control overlay mode |
| `uosc/load-subtitles` | open subtitle selection |

#### Settings example

```toml
mpv_input_conf = "/home/void/.config/mpv/input.conf"

[hotkeys]
"?" = "open_hotkey_help"
"Ctrl+P" = "toggle_pause"
"d" = "mpv: cycle pause"
"Escape" = "ignore"
"Shift+9" = "mpv: add sub-delay +0.1"
```

Hotkey actions are named strings from `AppAction::name()` in
`src/player_ui/hotkeys.rs`; `mpv: <command>` binds a raw mpv input command;
`ignore` removes a binding. Applied changes rebuild the merged map after
**Apply** in Player settings.

## Choosing

- Want the learning features (whisper panel, reading mode, SRS notes,
  subtitle overlay): use `embedded`.
- Want plain TV with no overlay UI and no crash surface: use the subprocess
  player.

Both are first-class; the subprocess path is not deprecated and is what most
of the original docs describe.