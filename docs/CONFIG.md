# Configuration Reference

Complete reference for all configuration files.

## File Overview

| File | Purpose |
|------|---------|
| `config.json` | Main configuration (API keys, paths, global settings) |
| `player.json` | Player settings, screens, sources, filters, favorites |
| `mpv.json` | MPV player options |
| `streamlink.json` | Streamlink settings and MPV overrides |
| `vlc.json` | VLC player settings |
| `filters.json` | Stream filtering rules |
| `favorites.json` | Favorite channels per platform |
| `streams.json` | Stream source configurations |
| `transcript.json` | Transcription: server or native whisper, and where audio comes from |

## config.json

```json
{
  "holodex": {
    "api_key": "your_holodex_api_key"
  },
  "twitch": {
    "client_id": "your_twitch_client_id",
    "client_secret": "your_twitch_client_secret"
  },
  "youtube": {
    "api_key": "your_youtube_api_key"
  },
  "streamlink": {
    "path": "streamlink"
  },
  "mpv": {
    "ipc_dir": "/tmp",
    "gpu_context": "auto",
    "priority": "normal"
  },
  "player": {
    "defaultQuality": "best",
    "defaultVolume": 50,
    "maxStreams": 4,
    "autoStart": true
  },
  "player_type": "mpv",
  "default_volume": 50,
  "default_quality": "best",
  "window_maximized": false,
  "debug": false,
  "mpv_debug": false,
  "player_debug": false,
  "log_level": "info",
  "log_file": "livelink.log",
  "log_dir": "logs",
  "screens": [],
  "filters": {}
}
```

## player.json

Complete player configuration with screens, sources, and filters.

### Top-level Fields

| Field | Type | Default | Description |
|-------|------|---------|-------------|
| `defaultQuality` | string | "best" | Default stream quality |
| `defaultVolume` | integer | 50 | Default volume (0-100) |
| `windowMaximized` | boolean | true | Start windows maximized |
| `maxStreams` | integer | 4 | Maximum concurrent streams |
| `autoStart` | boolean | true | Auto-start enabled screens |
| `auto_refresh_interval_seconds` | integer | 60 | Auto-refresh interval |
| `watched_clear_hours` | integer | 10 | Watched history cleanup interval |
| `force_player` | boolean | false | Force specific player |
| `disableHeartbeat` | boolean | true | Disable heartbeat |
| `use_locks` | boolean | true | Enable screen locks |
| `mpv_config_dir` | string | null | MPV config directory |
| `logging` | object | - | Logging configuration |

### Screen Configuration

```json
{
  "id": 1,
  "screen": 1,
  "enabled": true,
  "width": 1920,
  "height": 1080,
  "x": 1366,
  "y": 0,
  "volume": 0,
  "quality": "best",
  "windowMaximized": true,
  "playerType": "both",
  "primary": true,
  "sources": [
    { "type": "youtube", "enabled": true, "priority": 1, "limit": 50 }
  ],
  "sorting": {
    "rules": [
      { "field": "viewerCount", "order": "desc" },
      { "field": "isLive", "order": "desc" }
    ]
  },
  "refresh": 300,
  "auto_start": true,
  "skip_watched_streams": false
}
```

### Screen Fields

| Field | Type | Default | Description |
|-------|------|---------|-------------|
| `id` | integer | - | Internal ID |
| `screen` | integer | - | Screen number (1-based) |
| `enabled` | boolean | true | Whether screen is active |
| `width` | integer | 1920 | Window width |
| `height` | integer | 1080 | Window height |
| `x` | integer | 0 | X position |
| `y` | integer | 0 | Y position |
| `volume` | integer | 50 | Initial volume (0-100) |
| `quality` | string | "best" | Stream quality |
| `windowMaximized` | boolean | false | Start maximized |
| `playerType` | string | "both" | Player type |
| `primary` | boolean | false | Primary screen |
| `sources` | array | [] | Enabled sources with priority |
| `sorting` | object | null | Sort rules for queue |
| `refresh` | integer | 300 | Refresh interval (seconds) |
| `auto_start` | boolean | true | Auto-start on launch |
| `skip_watched_streams` | boolean | false | Skip watched streams |

### Source Configuration

```json
{
  "type": "youtube",
  "enabled": true,
  "priority": 1,
  "limit": 50,
  "name": "YouTube",
  "tags": ["vtuber"]
}
```

| Field | Type | Description |
|-------|------|-------------|
| `type` | string | Platform (youtube, twitch, holodex, kick, niconico, bilibili, facebook) |
| `enabled` | boolean | Whether this source is active |
| `priority` | integer | Lower = higher priority |
| `limit` | integer | Max streams from this source |
| `name` | string | Display name |
| `tags` | array | Tags for filtering |

### Sorting Configuration

```json
{
  "rules": [
    { "field": "viewerCount", "order": "desc" },
    { "field": "priority", "order": "asc" },
    { "field": "name", "order": "asc" },
    { "field": "isLive", "order": "desc" },
    { "field": "platform", "order": "asc" }
  ]
}
```

| Field | Values | Description |
|-------|--------|-------------|
| `field` | viewerCount/viewers, priority, name/title, isLive/live, platform | Sort key |
| `order` | asc, desc | Sort direction |

Applied in reverse order (last rule = primary sort).

### Filters Configuration

```json
{
  "enabled": true,
  "mode": "blacklist",
  "filter_members_only": true,
  "channel_names": ["channel1", "channel2"],
  "channel_names_regex": ["pattern1", "pattern2"],
  "title_patterns": ["membership", "members only", "限定", "歌枠", "雑談", "ASMR"],
  "title_patterns_regex": [],
  "channels": [],
  "rules": [
    {
      "type": "channel",
      "pattern": "pattern",
      "regex": false,
      "ignore_case": true
    },
    {
      "type": "title",
      "pattern": "keyword",
      "regex": false,
      "ignore_case": true
    }
  ],
  "exclude_platforms": []
}
```

| Field | Type | Default | Description |
|-------|------|---------|-------------|
| `enabled` | boolean | true | Enable/disable filtering |
| `mode` | string | "blacklist" | "blacklist" or "whitelist" |
| `filter_members_only` | boolean | true | Exclude members-only streams |
| `channel_names` | array | [] | Exact channel name matches |
| `channel_names_regex` | array | [] | Regex patterns for channel names |
| `title_patterns` | array | [] | Substring matches for titles |
| `title_patterns_regex` | array | [] | Regex patterns for titles |
| `channels` | array | [] | ChannelFilter objects |
| `rules` | array | [] | FilterRule objects |
| `exclude_platforms` | array | [] | Platforms to exclude |

### FilterRule

```json
{
  "type": "channel",
  "pattern": "pattern",
  "regex": false,
  "ignore_case": true
}
```

| Field | Type | Description |
|-------|------|-------------|
| `type` | string | "channel" or "title" (or null for both) |
| `pattern` | string | Pattern to match |
| `regex` | boolean | Treat pattern as regex |
| `ignore_case` | boolean | Case-insensitive matching |

### ChannelFilter

```json
{
  "name": "Channel Name",
  "english_name": "English Name",
  "aliases": ["alias1", "alias2"],
  "exclude_titles": ["title1", "title2"],
  "exclude_titles_regex": ["regex1", "regex2"]
}
```

## mpv.json

Global MPV options.

```json
{
  "path": "mpv",
  "priority": "normal",
  "gpu-context": "auto",
  "volume": 0,
  "border": false,
  "fullscreen": false,
  "ontop": false,
  "pause": false,
  "mute": false,
  "loop": null,
  "vid": "auto",
  "aid": "auto",
  "sid": "auto",
  "keep-open": true,
  "input-default-bindings": true,
  "input-terminal": true,
  "osd-level": 1,
  "force-window": false,
  "cursor": false,
  "config_dir": "~/dotfiles/.mpv-live",
  "extra": {
    "force-seekable": true,
    "video-latency-hacks": true,
    "vd-lavc-threads": 4,
    "ad-lavc-threads": 4,
    "audio-buffer": 0.2,
    "demuxer-max-bytes": "150MiB",
    "demuxer-max-back-bytes": "50MiB",
    "demuxer-lavf-oob": true,
    "hls-bitrate": "auto"
  }
}
```

### Key MPV Options

| Option | Values | Description |
|--------|--------|-------------|
| `path` | string | MPV binary path |
| `priority` | idle, below_normal, normal, above_normal, high, realtime | Process priority |
| `gpu-context` | auto, wayland, x11, cocoa, etc. | GPU backend (auto-detected) |
| `volume` | 0-100 | Initial volume |
| `border` | bool | Window border |
| `fullscreen` | bool | Start fullscreen |
| `ontop` | bool | Keep window on top |
| `pause` | bool | Start paused |
| `mute` | bool | Start muted |
| `loop` | null, "inf", "no", "force" | Loop behavior |
| `speed` | float | Playback speed (1.0 = normal) |
| `keep-open` | bool | Keep window open after playback |
| `extra` | object | Additional mpv options (passthrough) |

**Note:** `gpu-context` is auto-detected (wayland/x11). Per-screen geometry from player.json screens config is applied separately and overrides any geometry in mpv.json.

## streamlink.json

Streamlink settings and MPV overrides.

```json
{
  "path": "streamlink",
  "options": {
    "twitch-disable-hosting": true,
    "twitch-disable-ads": true,
    "stream-timeout": 60,
    "hls-live-edge": 3
  },
  "http_header": {
    "User-Agent": "Mozilla/5.0 (Windows NT 10.0; Win64; x64)",
    "Accept-Language": "en-US,en;q=0.9"
  },
  "mpv": {
    "vo": "gpu",
    "hwdec": "auto"
  },
  "args": ["--low-latency"]
}
```

**Structure:**
- `path`: Path to streamlink executable
- `options`: Streamlink configuration options
- `http_header`: HTTP headers for requests
- `mpv`: MPV-specific settings when launched by streamlink (merged with mpv.json)
- `args`: Additional CLI arguments for streamlink

## transcript.json

Captions are produced once per stream and cached under `<config_dir>/transcripts/<hash>.srt`,
so the second viewing of a stream attaches instantly with no re-run of anything.
Two engines produce them, and they share that cache and the same `sub-add`, so a
transcript made by one is reused by the other.

```json
{
  "enabled": true,
  "backend": "server",
  "capture": "record",
  "model": "small",
  "engine": "whisperx",
  "language": "",
  "vad": true,
  "diarization": false,
  "transcript_dir": "",
  "api_url": "http://localhost:8000",
  "api_key_file": "/host/.whisper-subs/api/api_config.json",
  "chunk_seconds": 5,
  "audio_dir": "",
  "whisper_model": "ggml-small.bin",
  "model_dir": "models",
  "whisper_gpu": true,
  "downloader": "yt-dlp",
  "timeout_seconds": 600,
  "whisper_jobs": 2,
  "whisper_workers": [
    {
      "id": "w1",
      "backend": "remote",
      "url": "http://127.0.0.1:8000",
      "model": "small",
      "engine": "whisperx"
    },
    {
      "id": "w2",
      "backend": "native",
      "model": "ggml-base.bin",
      "capture": "download"
    }
  ],
  "transcribe_previous_streams": false,
  "transcribe_previous_limit": 0
}
```

| Field | Default | Meaning |
|-------|---------|---------|
| `enabled` | `true` | Master switch for transcription. |
| `backend` | `"server"` | `"server"` sends the URL to a `.whisper-subs` server, which fetches and transcribes it for us. `"native"` (also accepted: `"local"`, `"whisper"`) runs whisper.cpp inside this process — no server, no second host. |
| `capture` | `"record"` | Where the `native` backend gets audio. See the table below. Ignored for `"server"`. |
| `model` | `"small"` | Model name sent to a `"server"` backend. |
| `engine` | `"whisperx"` | Engine prefix for `"server"`: `"whisperx"` enables word-level alignment, an empty string uses faster-whisper. |
| `language` | `""` | Language hint (`"ja"`, `"en"`). Empty means auto-detect; pin it when a stream code-switches so the alignment model does not flip mid-stream. |
| `vad` | `true` | Voice-activity gating. Required for quality on streams with music intros. |
| `diarization` | `false` | Speaker diarization (pyannote; needs `HF_TOKEN` on the server). |
| `transcript_dir` | `""` | Where `.srt` files are cached. Empty means `<config_dir>/transcripts`. |
| `api_url` | `http://localhost:8000` | Base URL of the `.whisper-subs` server, when `backend` is `"server"`. |
| `api_key_file` | `/host/.whisper-subs/api/api_config.json` | Where to read an API key from when `api_key` is not set directly. |
| `chunk_seconds` | `5` | Seconds of audio per transcription chunk (native). Smaller means lower latency and worse context. |
| `audio_dir` | `""` | Where captured audio lands, when `capture` needs a file. Empty means the transcript directory. |
| `whisper_model` | `"ggml-small.bin"` | whisper.cpp model file (native). Downloaded by hand; a large download is an explicit operator action, not a surprise on first run. |
| `model_dir` | `"models"` | Directory holding whisper model files. |
| `whisper_gpu` | `true` | Use the GPU for inference when the backend supports it. |
| `downloader` | `"yt-dlp"` | Resolver used by the `"download"` capture (`"yt-dlp"`, `"streamlink"`, or any fetch command). |
| `timeout_seconds` | `600` | Wall-clock cap on one capture/inference pass. |
| `whisper_jobs` | `0` | Number of persistent whisper workers. `0` keeps the existing one-job-per-stream path; `2` launches a round-robin pool. `WHISPER_JOBS` overrides this. |
| `whisper_workers` | `[]` | Explicit worker profiles. Each entry has `id`, `backend` (`remote` or `native`), `url`, `model`, `engine`, `capture`, `whisper_model`, and `model_dir`. Entries are cycled round-robin across `whisper_jobs`. |
| `transcribe_previous_streams` | `false` | At server startup, enqueue transcription jobs for streams already present in every screen queue. Dispatched through the worker pool, so set `whisper_jobs` above zero. |
| `transcribe_previous_limit` | `0` | Maximum previous-stream jobs to enqueue. `0` means no limit. |

### Transcript history

Every transcription attempt is recorded in `<config_dir>/transcript-history.json`:
the source URL, the screen, which backend and model did the work, when it
started, how it ended, and the cache file it wrote. One row per source, so
re-running a stream updates its row instead of appending a duplicate.

The log lives in the config directory, not next to the transcripts, so copying
the cache elsewhere does not drag a job log along with it. It is rewritten
atomically under an advisory `flock` and merges against what is on disk, because
the worker pool holds several workers in one process and the API server can be a
separate one — an overwrite would drop whichever writer read the file first.

Because cache file names are hashes of their source URL, the log is the only
place the mapping lives. The transcript browser (`F3`) uses it to show which
stream `4a1f….srt` came from, and so does `GET /transcripts`.

If the log is missing or corrupt it is treated as empty: losing a history entry
must never stop transcription.

### Whisper worker pool

`whisper_jobs` starts persistent workers, not one thread per submitted
stream. Remote workers submit to their configured `.whisper-subs` URL and
then follow that task; native workers process whisper.cpp jobs sequentially,
so local CPU use is bounded by the configured worker count.

```json
{
  "whisper_jobs": 2,
  "whisper_workers": [
    {
      "id": "small-server",
      "backend": "remote",
      "url": "http://127.0.0.1:8000",
      "model": "small",
      "engine": "whisperx"
    },
    {
      "id": "native-base",
      "backend": "native",
      "whisper_model": "ggml-base.bin",
      "capture": "download"
    }
  ]
}
```

Environment overrides mirror the same pattern:

| Variable | Description |
|----------|-------------|
| `WHISPER_JOBS` | Number of pool workers |
| `WHISPER_WORKER_1`, `WHISPER_WORKER_2` | Worker URLs |
| `WHISPER_MODEL_1`, `WHISPER_MODEL_2` | Worker model names |
| `WHISPER_BACKEND_1`, `WHISPER_BACKEND_2` | `remote` or `native` |
| `WHISPER_ENGINE_1`, `WHISPER_ENGINE_2` | Engine prefix (`whisperx` or empty) |
| `WHISPER_CAPTURE_1`, `WHISPER_CAPTURE_2` | Native capture mode |
| `WHISPER_NATIVE_MODEL_1`, `WHISPER_NATIVE_MODEL_2` | Native `ggml-*.bin` model files |
| `WHISPER_NATIVE_MODEL_DIR_1`, `WHISPER_NATIVE_MODEL_DIR_2` | Native model directories |

### Native audio producers (`backend: "native"`)

Capture and transcription are separate components. Every producer below
returns the same 16 kHz mono samples, so Whisper does not know whether the
audio came from a microphone, an application, a monitor, a livestream, or a
WAV file.

| `capture` | Producer | Where the audio comes from | Choose it when | Cost |
|-----------|----------|----------------------------|----------------|------|
| `microphone` | `MicrophoneCapture` | an input device, captured in Rust with `cpal` | you want live speech in the room | needs a working input device; no external capture command |
| `pipewire`, `pa` | `PipeWireMonitorCapture` | the system's audio output (PulseAudio, or PipeWire's monitor source) | a source the resolver cannot pull directly, and being able to hear it is enough | records what the speakers emit, so a muted screen yields silence; Linux-only |
| `application` | `ApplicationCapture` | a specific PipeWire application node, via `pw-record` | one app's audio matters, not the whole desktop | needs a PipeWire node id; Linux-only |
| `record` | `FileCapture` | the player's dumped audio file | the player cooperates and audio is already being written | needs a file to exist; nothing before playback starts |
| `file` | `FileCapture` | a local media/WAV path passed as the source | you already have the file on disk | no capture tool; no network |
| `download` | `FileCapture` | a short `yt-dlp` / `streamlink` / `curl` run pulls the audio track | you want the cleanest possible audio | needs a working resolver and a destination that permits it; free for live |

`pipewire`/`pa` reads `LIVELINK_AUDIO_MONITOR` when set, otherwise the
default PulseAudio monitor. On PipeWire desktops the PulseAudio
compatibility layer serves the same name, so no extra plumbing is needed.
`microphone` reads `LIVELINK_MICROPHONE`, otherwise `default`.
`LIVELINK_MICROPHONE_SECONDS` sets how long one microphone capture records
before returning samples to Whisper (default 10).
`application` reads `LIVELINK_APP_AUDIO_NODE`, otherwise `default`.

A transcript made while a screen is muted is the expected, documented
behaviour of `record` and `download`; `pipewire`/`pa` captures whatever is
audible, so it needs a screen that is actually sounding.

## favorites.json

Per-platform favorite channels.

```json
{
  "holodex": { "default": [], "channels": [], "ids": [] },
  "twitch": {
    "default": ["channel1", "channel2"],
    "channels": [],
    "ids": []
  },
  "youtube": {
    "default": ["UC...", "UC..."],
    "channels": [],
    "ids": []
  },
  "kick": { "default": [], "channels": [], "ids": [] },
  "niconico": { "default": [], "channels": [], "ids": [] },
  "bilibili": { "default": [], "channels": [], "ids": [] },
  "facebook": { "default": [], "channels": [], "ids": [] }
}
```

Each channel entry:
```json
{ "id": "UC...", "name": "Channel Name", "score": 1000 }
```

**Score**: Higher = higher priority. Default assigns 1000-index.

## filters.json

See [Filters Configuration](#filters-configuration) above.

## Environment Variables

| Variable | Description | Default |
|----------|-------------|---------|
| `HOLODEX_API_KEY` | Holodex API key | - |
| `TWITCH_CLIENT_ID` | Twitch client ID | - |
| `TWITCH_CLIENT_SECRET` | Twitch client secret | - |
| `YOUTUBE_API_KEY` | YouTube API key (optional, RSS fallback used if missing) | - |
| `PORT` | API server port | 3001 |
| `LIVELINK_LOG_DIR` | Log directory | logs/ |
| `RUST_LOG` | Log level filter | info |

## Logging Configuration

```json
{
  "enabled": true,
  "level": "info",
  "maxSizeMB": 50,
  "maxFiles": 5
}
```

| Field | Type | Default | Description |
|-------|------|---------|-------------|
| `enabled` | boolean | true | Enable file logging |
| `level` | string | "info" | Log level (trace, debug, info, warn, error) |
| `maxSizeMB` | integer | 50 | Max log file size in MB |
| `maxFiles` | integer | 5 | Max rotated files to keep |

## CLI Arguments

```bash
livelink start [OPTIONS]

Options:
  --port <PORT>              API server port (default: 3001)
  --screens <SCREENS>        Comma-separated screen numbers (e.g., "1,2")
  --instances <INSTANCES>    Comma-separated instance IDs
  --mpv-config <DIR>         MPV config directory
  --geometry <GEOMETRY>      Screen geometry (WxH+X+Y,...)
  --streamlink <PATH>        Streamlink path
  --no-express               Disable HTTP server
  --refresh-interval <SEC>   Auto-refresh interval
  --max-streams <N>          Maximum concurrent streams
  --config-dir <DIR>         Config directory (default: ./config)
  --debug                    Enable debug logging
```

## Environment Variables

| Variable | Description | Default |
|----------|-------------|---------|
| `HOLODEX_API_KEY` | Holodex API key | - |
| `TWITCH_CLIENT_ID` | Twitch client ID | - |
| `TWITCH_CLIENT_SECRET` | Twitch client secret | - |
| `YOUTUBE_API_KEY` | YouTube API key | - |
| `PORT` | Server port | 3001 |
| `LIVELINK_LOG_DIR` | Log directory | logs/ |
| `RUST_LOG` | Log level filter | info |

## Default Config Files

If config files don't exist, defaults are generated. Run once to generate:

```bash
livelink start --config-dir ./config
# Edit generated files as needed
```