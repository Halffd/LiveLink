use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;
use tracing::{debug, info, warn};

mod env;
mod favorites;

pub use env::Env;
pub use favorites::{FavoriteChannel, FavoriteChannels, PlatformFavorites};

#[derive(Debug, Clone, Deserialize)]
#[allow(unused)]
pub struct Config {
    pub organizations: Vec<String>,
    pub favorite_channels: FavoriteChannels,
    pub holodex: HolodexConfig,
    pub twitch: TwitchConfig,
    pub youtube: YoutubeConfig,
    pub kick: KickConfig,
    pub niconico: NiconicoConfig,
    pub bilibili: BilibiliConfig,
    pub player: PlayerConfig,
    pub mpv: MpvConfig,
    pub streamlink: StreamlinkConfig,
    pub vlc: VlcConfig,
    pub filters: FiltersConfig,
    pub transcript: TranscriptConfig,
}

/// One whisper worker in a server-side worker pool.
///
/// A worker is either a remote `.whisper-subs` endpoint or a local
/// whisper.cpp profile. `backend` selects the engine; the remaining fields
/// override the matching base `TranscriptConfig` fields.
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq)]
#[serde(default)]
pub struct WhisperWorker {
    /// Stable id shown in logs (`whisper-worker-0`, or a configured name).
    pub id: String,
    /// `remote` submits to `url`; `native` runs whisper.cpp in-process.
    pub backend: String,
    /// `.whisper-subs` base URL (remote workers).
    pub url: String,
    /// Model name used for this worker.
    pub model: String,
    /// Engine prefix used for this worker (`whisperx` or empty). `null` inherits
    /// the base config; `""` is a real override that selects faster-whisper.
    pub engine: Option<String>,
    /// Native capture mode (`record`, `pa`, `download`).
    pub capture: String,
    /// Native model file (`ggml-*.bin`).
    pub whisper_model: String,
    /// Directory holding native model files.
    pub model_dir: String,
}

impl WhisperWorker {
    /// True when this worker runs whisper.cpp locally.
    pub fn is_native(&self) -> bool {
        matches!(self.backend.as_str(), "native" | "local" | "whisper")
    }

    /// This worker's configuration, derived from the base transcript config.
    pub fn config_for(&self, base: &TranscriptConfig) -> TranscriptConfig {
        let mut config = base.clone();
        config.backend = if self.is_native() { "native" } else { "server" }.to_string();
        if !self.url.trim().is_empty() {
            config.api_url = self.url.clone();
        }
        if !self.model.trim().is_empty() {
            config.model = self.model.clone();
            config.whisper_model = self.model.clone();
        }
        if let Some(engine) = &self.engine {
            config.engine = engine.clone();
        }
        if !self.capture.trim().is_empty() {
            config.capture = self.capture.clone();
        }
        if !self.whisper_model.trim().is_empty() {
            config.whisper_model = self.whisper_model.clone();
        }
        if !self.model_dir.trim().is_empty() {
            config.model_dir = self.model_dir.clone();
        }
        config
    }
}

impl Default for WhisperWorker {
    fn default() -> Self {
        Self {
            id: String::new(),
            backend: "remote".to_string(),
            url: String::new(),
            model: String::new(),
            engine: None,
            capture: String::new(),
            whisper_model: String::new(),
            model_dir: String::new(),
        }
    }
}

/// Automatic subtitle generation through the .whisper-subs transcription API.
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq)]
#[serde(default)]
pub struct TranscriptConfig {
    /// Submit streams for transcription when they start
    pub enabled: bool,
    /// Base URL of the .whisper-subs API server
    pub api_url: String,
    /// API key for the transcription server; when unset, the first key is
    /// read from `api_key_file`
    pub api_key: Option<String>,
    /// A .whisper-subs api_config.json to read an API key from when `api_key`
    /// is not set
    pub api_key_file: String,
    /// Whisper model passed to the transcription request
    pub model: String,
    /// Where generated .srt files are cached; defaults to
    /// `<config_dir>/transcripts` when empty
    pub transcript_dir: String,
    /// Transcription engine prefix passed to whisper-subs (`whisperx:`
    /// enables word-level alignment; bare names use faster-whisper).
    #[serde(default = "default_transcript_engine")]
    pub engine: String,
    /// Audio language hint sent to the engine ("ja", "en", empty = auto).
    #[serde(default)]
    pub language: String,
    /// VAD gate transcription requests (drops music/silence before
    /// alignment — required for WhisperX quality on streams with intros).
    #[serde(default = "default_true")]
    pub vad: bool,
    /// Speaker diarization (pyannote; needs HF_TOKEN on the server).
    #[serde(default)]
    pub diarization: bool,
    /// Where audio comes from when the native backend is used, and which
    /// engine runs when no server is reachable:
    ///
    /// - `server`   (default) — send the URL to the `.whisper-subs` server
    ///                that fetches and transcribes it for us.
    /// - `native`   — run whisper.cpp locally (no server, no network).
    ///
    /// For `native`, `capture` decides where the audio comes from:
    ///
    /// - `record`   — ask the player to dump audio to a file and read that.
    /// - `pa`       — capture the system's audio output via PulseAudio/Wayland
    ///                pipewire monitor. Captures whatever is *playing* (so a
    ///                muted screen records silence), and is the only option
    ///                for a stream the resolver cannot pull audio from
    ///                directly.
    /// - `download` — pull the audio track with yt-dlp / streamlink / curl
    ///                (a short subprocess) and read it. Cleanest audio, and
    ///                free for live: the stream is fetched once.
    #[serde(default = "default_transcript_backend")]
    pub backend: String,
    /// Audio source for the native backend: `record`, `pa`, or `download`.
    #[serde(default = "default_transcript_capture")]
    pub capture: String,
    /// Directory for captured audio and generated .srt files (native path).
    #[serde(default)]
    pub audio_dir: String,
    /// whisper.cpp model file (ggml, e.g. `ggml-small.bin`);
    /// downloaded on demand by the worker.
    #[serde(default = "default_whisper_model")]
    pub whisper_model: String,
    /// Directory holding whisper.cpp model files.
    #[serde(default = "default_model_dir")]
    pub model_dir: String,
    /// Use GPU for inference when the backend supports it.
    #[serde(default = "default_true")]
    pub whisper_gpu: bool,
    /// Seconds of audio per transcription chunk (smaller = lower latency,
    /// worse context).
    #[serde(default = "default_chunk_seconds")]
    pub chunk_seconds: u32,
    /// Command used to pull audio (native `download` capture).
    #[serde(default = "default_downloader")]
    pub downloader: String,
    /// Seconds a transcription may run before it is abandoned.
    #[serde(default = "default_transcript_timeout")]
    pub timeout_seconds: u64,
    /// Number of persistent whisper workers to launch. Zero keeps the old
    /// one-job-per-stream path; one or more starts a round-robin pool.
    pub whisper_jobs: u32,
    /// Explicit worker profiles. When omitted, the pool derives workers from
    /// `api_url`/`model` (remote) or `whisper_model` (native).
    pub whisper_workers: Vec<WhisperWorker>,
    /// Transcribe streams already present in every screen queue at startup.
    pub transcribe_previous_streams: bool,
    /// Maximum previous-stream jobs to enqueue at startup (0 = no limit).
    pub transcribe_previous_limit: u32,
}

impl Default for TranscriptConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            api_url: "http://localhost:8000".to_string(),
            api_key: None,
            api_key_file: "/host/.whisper-subs/api/api_config.json".to_string(),
            model: "small".to_string(),
            transcript_dir: String::new(),
            engine: "whisperx".to_string(),
            language: String::new(),
            vad: true,
            diarization: false,
            backend: default_transcript_backend(),
            capture: default_transcript_capture(),
            audio_dir: String::new(),
            whisper_model: default_whisper_model(),
            model_dir: default_model_dir(),
            whisper_gpu: true,
            chunk_seconds: default_chunk_seconds(),
            downloader: default_downloader(),
            timeout_seconds: default_transcript_timeout(),
            whisper_jobs: 0,
            whisper_workers: Vec::new(),
            transcribe_previous_streams: false,
            transcribe_previous_limit: 0,
        }
    }
}

impl TranscriptConfig {
    /// True when transcription runs in-process rather than on a server.
    pub fn native(&self) -> bool {
        matches!(self.backend.as_str(), "native" | "local" | "whisper")
    }
}

fn default_transcript_backend() -> String {
    "server".to_string()
}

fn default_transcript_engine() -> String {
    "whisperx".to_string()
}

fn default_transcript_capture() -> String {
    "record".to_string()
}

fn default_whisper_model() -> String {
    "ggml-small.bin".to_string()
}

fn default_model_dir() -> String {
    "models".to_string()
}

fn default_chunk_seconds() -> u32 {
    5
}

fn default_downloader() -> String {
    "yt-dlp".to_string()
}

fn default_transcript_timeout() -> u64 {
    600
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[allow(unused)]
pub struct ScreenConfig {
    pub id: u32,
    pub screen: u32,
    pub enabled: bool,
    pub width: u32,
    pub height: u32,
    pub x: i32,
    pub y: i32,
    pub volume: u8,
    pub quality: String,
    #[serde(alias = "windowMaximized", default)]
    pub window_maximized: bool,
    #[serde(default)]
    pub primary: bool,
    #[serde(default)]
    pub sources: Vec<SourceConfig>,
    #[serde(default)]
    pub sorting: Option<SortingConfig>,
    #[serde(default)]
    pub refresh: u32,
    #[serde(default, alias = "autoStart")]
    pub auto_start: bool,
    #[serde(default)]
    pub skip_watched_streams: Option<bool>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct SourceConfig {
    #[serde(rename = "type")]
    pub type_: String,
    pub subtype: Option<String>,
    pub enabled: bool,
    pub priority: u32,
    pub limit: Option<usize>,
    pub name: Option<String>,
    pub tags: Option<Vec<String>>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct SortRule {
    pub field: String,
    pub order: String,
    #[serde(default)]
    pub ignore: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct SortingConfig {
    #[serde(default, alias = "fields")]
    pub rules: Option<Vec<SortRule>>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct HolodexConfig {
    #[serde(alias = "apiKey")]
    pub api_key: String,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct TwitchConfig {
    #[serde(alias = "clientId")]
    pub client_id: String,
    #[serde(alias = "clientSecret")]
    pub client_secret: String,
    #[serde(default, alias = "streamersFile")]
    pub streamers_file: String,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct YoutubeConfig {
    #[serde(alias = "apiKey", default)]
    pub api_key: String,
    #[serde(default)]
    pub favorite_channels: Vec<FavoriteChannel>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct KickConfig {
    #[serde(default = "default_true")]
    pub enabled: bool,
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct NiconicoConfig {
    #[serde(default = "default_true")]
    pub enabled: bool,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct BilibiliConfig {
    #[serde(default = "default_true")]
    pub enabled: bool,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct FacebookConfig {
    #[serde(default = "default_true")]
    pub enabled: bool,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct PlayerConfig {
    #[serde(default = "default_player_type", alias = "playerType")]
    pub player_type: String,
    #[serde(alias = "defaultQuality", default = "default_quality")]
    pub default_quality: String,
    #[serde(alias = "defaultVolume", default = "default_volume")]
    pub default_volume: u8,
    #[serde(alias = "windowMaximized", default)]
    pub window_maximized: bool,
    #[serde(alias = "maxStreams", default = "default_max_streams")]
    pub max_streams: usize,
    #[serde(alias = "autoStart", default = "default_auto_start")]
    pub auto_start: bool,
    #[serde(alias = "disableHeartbeat", default)]
    pub disable_heartbeat: bool,

    /// Auto-start the server daemon when no server is reachable on the port.
    #[serde(alias = "daemon", default = "default_daemon")]
    pub daemon: bool,
    #[serde(alias = "forcePlayer", default)]
    pub force_player: bool,
    #[serde(default)]
    pub mpv: MpvConfig,
    #[serde(
        alias = "autoRefreshInterval",
        default = "default_auto_refresh_interval"
    )]
    pub auto_refresh_interval_seconds: u64,
    #[serde(alias = "watchedClearHours", default = "default_watched_clear_hours")]
    pub watched_clear_hours: u64,
    #[serde(alias = "useLocks", default = "default_use_locks")]
    pub use_locks: bool,
    #[serde(alias = "mpvConfigDir", default)]
    pub mpv_config_dir: Option<String>,
    #[serde(alias = "mpvYoutubeCookies", default)]
    pub mpv_youtube_cookies: Option<String>,
    pub logging: LoggingConfig,
    pub screens: Vec<ScreenConfig>,
}

impl Default for PlayerConfig {
    fn default() -> Self {
        Self {
            player_type: default_player_type(),
            default_quality: default_quality(),
            default_volume: default_volume(),
            window_maximized: false,
            max_streams: default_max_streams(),
            auto_start: default_auto_start(),
            disable_heartbeat: false,
            daemon: default_daemon(),
            force_player: false,
            mpv: MpvConfig::default(),
            auto_refresh_interval_seconds: default_auto_refresh_interval(),
            watched_clear_hours: default_watched_clear_hours(),
            use_locks: default_use_locks(),
            mpv_config_dir: None,
            mpv_youtube_cookies: None,
            logging: LoggingConfig::default(),
            screens: Vec::new(),
        }
    }
}

fn default_player_type() -> String {
    "mpv".to_string()
}
fn default_quality() -> String {
    "best".to_string()
}
fn default_volume() -> u8 {
    50
}
fn default_max_streams() -> usize {
    4
}
fn default_auto_start() -> bool {
    true
}
fn default_auto_refresh_interval() -> u64 {
    60
}
fn default_watched_clear_hours() -> u64 {
    10
}
fn default_use_locks() -> bool {
    true
}

fn default_daemon() -> bool {
    true
}

#[derive(Debug, Clone, Deserialize, Serialize, Default)]
pub struct LoggingConfig {
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default = "default_log_level")]
    pub level: String,
    #[serde(alias = "maxSizeMB", default = "default_max_size_mb")]
    pub max_size_mb: u32,
    #[serde(alias = "maxFiles", default = "default_max_files")]
    pub max_files: u32,
}

fn default_log_level() -> String {
    "info".to_string()
}
fn default_max_size_mb() -> u32 {
    50
}
fn default_max_files() -> u32 {
    5
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct MpvConfig {
    #[serde(default = "default_mpv_path")]
    pub path: String,
    #[serde(default = "default_mpv_priority")]
    pub priority: String,
    #[serde(rename = "gpu-context", default = "default_gpu_context")]
    pub gpu_context: String,
    /// Renderer backend: "gpu" (default, uses GPU), "software" (software rendering via swiftshader/llvmpipe),
    /// or "auto" (auto-detect). Only affects subprocess mpv player; embedded player always uses GPU.
    #[serde(rename = "renderer", default = "default_renderer")]
    pub renderer: String,
    #[serde(default)]
    pub border: bool,
    #[serde(default)]
    pub fullscreen: bool,
    #[serde(default)]
    pub ontop: bool,
    #[serde(default)]
    pub pause: bool,
    #[serde(default)]
    pub mute: bool,
    #[serde(default)]
    pub speed: f64,
    #[serde(default)]
    pub loop_: Option<String>,
    #[serde(rename = "audio-file", default)]
    pub audio_file: Option<String>,
    #[serde(default)]
    pub sub_file: Option<String>,
    #[serde(default)]
    pub config_dir: Option<String>,
    #[serde(default)]
    pub sub_lang: Option<String>,
    #[serde(default)]
    pub vid: Option<String>,
    #[serde(default)]
    pub aid: Option<String>,
    #[serde(default)]
    pub sid: Option<String>,
    #[serde(default)]
    pub cache: Option<i64>,
    #[serde(default)]
    pub cache_min: Option<i64>,
    #[serde(default)]
    pub cache_seek_min: Option<i64>,
    #[serde(default)]
    pub keep_open: bool,
    #[serde(default)]
    pub input_default_bindings: bool,
    #[serde(default)]
    pub input_terminal: bool,
    #[serde(rename = "osd-level", default)]
    pub osd_level: Option<u32>,
    #[serde(default)]
    pub force_window: bool,
    #[serde(default)]
    pub cursor: bool,
    #[serde(default)]
    pub no_cursor: bool,
    #[serde(default)]
    pub youtube_cookies: Option<String>,
    #[serde(flatten)]
    pub extra: HashMap<String, serde_json::Value>,
}

fn default_mpv_path() -> String {
    "mpv".to_string()
}
fn default_streamlink_path() -> String {
    "streamlink".to_string()
}
fn default_mpv_priority() -> String {
    "normal".to_string()
}
fn default_gpu_context() -> String {
    "auto".to_string()
}

fn default_renderer() -> String {
    "gpu".to_string()
}

impl Default for MpvConfig {
    fn default() -> Self {
        Self {
            path: default_mpv_path(),
            priority: default_mpv_priority(),
            gpu_context: default_gpu_context(),
            renderer: default_renderer(),
            border: false,
            fullscreen: false,
            ontop: false,
            pause: false,
            mute: false,
            speed: 1.0,
            loop_: None,
            audio_file: None,
            sub_file: None,
            config_dir: None,
            sub_lang: None,
            vid: None,
            aid: None,
            sid: None,
            cache: None,
            cache_min: None,
            cache_seek_min: None,
            keep_open: false,
            input_default_bindings: false,
            input_terminal: false,
            osd_level: None,
            force_window: false,
            cursor: true,
            no_cursor: false,
            youtube_cookies: None,
            extra: HashMap::new(),
        }
    }
}

impl MpvConfig {
    pub fn to_args(&self) -> Vec<String> {
        use std::collections::HashSet;
        let mut seen: HashSet<String> = HashSet::new();
        let mut args = vec![];

        macro_rules! add_arg {
            ($arg:expr) => {
                if seen.insert($arg.clone()) {
                    args.push($arg);
                }
            };
        }

        macro_rules! add_bool_arg {
            ($key:expr, $value:expr) => {
                if $value {
                    add_arg!(format!("--{}", $key));
                } else {
                    add_arg!(format!("--{}=no", $key));
                }
            };
        }

        add_bool_arg!("border", self.border);
        add_bool_arg!("fullscreen", self.fullscreen);
        add_bool_arg!("ontop", self.ontop);
        add_bool_arg!("pause", self.pause);
        add_bool_arg!("mute", self.mute);

        if self.speed > 0.0 && self.speed != 1.0 {
            add_arg!(format!("--speed={}", self.speed));
        }

        if let Some(ref loop_val) = self.loop_ {
            add_arg!(format!("--loop={}", loop_val));
        }

        if let Some(ref audio_file) = self.audio_file {
            add_arg!(format!("--audio-file={}", audio_file));
        }

        if let Some(ref sub_file) = self.sub_file {
            add_arg!(format!("--sub-file={}", sub_file));
        }

        if let Some(ref sub_lang) = self.sub_lang {
            add_arg!(format!("--sub-lang={}", sub_lang));
        }

        if let Some(ref vid) = self.vid {
            add_arg!(format!("--vid={}", vid));
        }

        if let Some(ref aid) = self.aid {
            add_arg!(format!("--aid={}", aid));
        }

        if let Some(ref sid) = self.sid {
            add_arg!(format!("--sid={}", sid));
        }

        if let Some(cache) = self.cache {
            add_arg!(format!("--cache={}", cache));
        }

        if let Some(cache_min) = self.cache_min {
            add_arg!(format!("--cache-min={}", cache_min));
        }

        if let Some(cache_seek_min) = self.cache_seek_min {
            add_arg!(format!("--cache-seek-min={}", cache_seek_min));
        }

        if self.keep_open {
            add_arg!("--keep-open".to_string());
        }

        add_bool_arg!("input-default-bindings", self.input_default_bindings);
        add_bool_arg!("input-terminal", self.input_terminal);

        if let Some(osd_level) = self.osd_level {
            add_arg!(format!("--osd-level={}", osd_level));
        }

        if self.force_window {
            add_arg!("--force-window".to_string());
        }

        if self.cursor {
            add_arg!("--cursor".to_string());
        }

        if self.no_cursor {
            add_arg!("--no-cursor".to_string());
        }

        for (key, value) in &self.extra {
            let arg = match value {
                serde_json::Value::Bool(b) => {
                    if *b {
                        format!("--{}", key)
                    } else {
                        format!("--{}=no", key)
                    }
                }
                serde_json::Value::Number(n) => format!("--{}={}", key, n),
                serde_json::Value::String(s) => format!("--{}={}", key, s),
                _ => continue,
            };
            add_arg!(arg);
        }

        args
    }
}

#[derive(Debug, Clone, Deserialize)]
#[allow(unused)]
pub struct StreamlinkConfig {
    #[serde(default = "default_streamlink_path")]
    pub path: String,
    #[serde(default)]
    pub options: HashMap<String, serde_json::Value>,
    #[serde(default)]
    pub http_header: HashMap<String, String>,
    #[serde(default)]
    pub mpv: MpvConfig,
}

#[derive(Debug, Clone, Deserialize)]
#[allow(unused)]
pub struct VlcConfig {
    #[serde(default = "default_vlc_path")]
    pub path: String,
    #[serde(default)]
    pub extra_args: Vec<String>,
}

fn default_vlc_path() -> String {
    "cvlc".to_string()
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct FilterRule {
    #[serde(rename = "type", default)]
    pub rule_type: Option<String>,
    pub pattern: String,
    #[serde(default)]
    pub regex: bool,
    #[serde(default)]
    pub ignore_case: bool,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct ChannelFilter {
    pub name: String,
    #[serde(default)]
    pub english_name: Option<String>,
    #[serde(default)]
    pub aliases: Vec<String>,
    #[serde(default)]
    pub exclude_titles: Vec<String>,
    #[serde(default)]
    pub exclude_titles_regex: Vec<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize, Default)]
pub struct FiltersConfig {
    #[serde(default = "default_filters_enabled")]
    pub enabled: bool,
    #[serde(default = "default_filter_mode")]
    pub mode: String,
    #[serde(default)]
    pub channel_names: Vec<String>,
    #[serde(default)]
    pub channel_names_regex: Vec<String>,
    #[serde(default)]
    pub title_patterns: Vec<String>,
    #[serde(default)]
    pub title_patterns_regex: Vec<String>,
    #[serde(default)]
    pub channels: Vec<ChannelFilter>,
    #[serde(default)]
    pub rules: Vec<FilterRule>,
    #[serde(default)]
    pub exclude_platforms: Vec<String>,
    #[serde(default = "default_filter_members_only")]
    pub filter_members_only: bool,
}

fn default_filters_enabled() -> bool {
    false
}
fn default_filter_mode() -> String {
    "exclude".to_string()
}
fn default_filter_members_only() -> bool {
    true
}

impl FiltersConfig {
    pub fn matches_channel(&self, channel_name: &str) -> bool {
        if !self.enabled {
            return false;
        }

        let name_lower = channel_name.to_lowercase();

        let is_exclude_mode = self.mode == "exclude" || self.mode == "blacklist";

        // Check channel_names patterns
        for pattern in &self.channel_names {
            if name_lower.contains(&pattern.to_lowercase()) {
                return is_exclude_mode;
            }
        }

        for pattern in &self.channel_names_regex {
            if let Ok(re) = regex::Regex::new(pattern) {
                if re.is_match(channel_name) {
                    return is_exclude_mode;
                }
            }
        }

        // Check rules for channel
        for rule in &self.rules {
            if rule.rule_type.as_deref() == Some("channel") || rule.rule_type.is_none() {
                let pattern = if rule.ignore_case {
                    rule.pattern.to_lowercase()
                } else {
                    rule.pattern.clone()
                };
                let channel_name = if rule.ignore_case {
                    channel_name.to_lowercase()
                } else {
                    channel_name.to_string()
                };

                let matched = if rule.regex {
                    regex::Regex::new(&pattern)
                        .map(|re| re.is_match(&channel_name))
                        .unwrap_or(false)
                } else {
                    channel_name.contains(&pattern)
                };

                if matched {
                    return is_exclude_mode;
                }
            }
        }

        for channel in &self.channels {
            if channel.name.to_lowercase() == name_lower {
                return is_exclude_mode;
            }
            if let Some(ref en_name) = channel.english_name {
                if en_name.to_lowercase() == name_lower {
                    return is_exclude_mode;
                }
            }
            for alias in &channel.aliases {
                if alias.to_lowercase() == name_lower {
                    return is_exclude_mode;
                }
            }
        }

        !is_exclude_mode
    }

    pub fn matches_title(&self, title: &str) -> bool {
        if !self.enabled {
            return false;
        }

        let title_lower = title.to_lowercase();

        let is_exclude_mode = self.mode == "exclude" || self.mode == "blacklist";

        // Check rules for title
        for rule in &self.rules {
            if rule.rule_type.as_deref() == Some("title") || rule.rule_type.is_none() {
                let pattern = if rule.ignore_case {
                    rule.pattern.to_lowercase()
                } else {
                    rule.pattern.clone()
                };
                let title_to_match = if rule.ignore_case {
                    title.to_lowercase()
                } else {
                    title.to_string()
                };

                let matched = if rule.regex {
                    regex::Regex::new(&pattern)
                        .map(|re| re.is_match(&title_to_match))
                        .unwrap_or(false)
                } else {
                    title_to_match.contains(&pattern)
                };

                if matched {
                    return is_exclude_mode;
                }
            }
        }

        let any_matched = self
            .title_patterns
            .iter()
            .any(|p| title_lower.contains(&p.to_lowercase()))
            || self.title_patterns_regex.iter().any(|p| {
                regex::Regex::new(p)
                    .map(|re| re.is_match(title))
                    .unwrap_or(false)
            });

        if any_matched {
            is_exclude_mode
        } else {
            !is_exclude_mode
        }
    }
}

pub struct ConfigLoader {
    config_dir: PathBuf,
}

impl ConfigLoader {
    pub fn new() -> Self {
        let env = Env::load();
        let config_dir = env
            .livelink_config_dir
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("config"));
        Self { config_dir }
    }

    pub fn with_base_path(path: &str) -> Self {
        Self {
            config_dir: PathBuf::from(path),
        }
    }

    fn load_json_file<T: for<'de> Deserialize<'de>>(&self, filename: &str) -> Result<T, String> {
        let path = self.config_dir.join(filename);
        info!("Loading config file: {}", path.display());
        let content = match fs::read_to_string(&path) {
            Ok(content) => content,
            // A missing optional config file is the normal state: defaults
            // apply. Only report it at debug so a sparse config dir doesn't
            // look like a wall of warnings.
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                debug!("{} not present, using defaults", filename);
                return Err(format!(
                    "Failed to read {}: {} (file not present, defaults apply)",
                    path.display(),
                    e
                ));
            }
            Err(e) => {
                warn!("Failed to read {}: {}", path.display(), e);
                return Err(format!("Failed to read {}: {}", path.display(), e));
            }
        };
        serde_json::from_str(&content)
            .map_err(|e| format!("Failed to parse {}: {}", path.display(), e))
    }

    fn try_load_json_file<T: for<'de> Deserialize<'de>>(&self, filename: &str) -> Option<T> {
        match self.load_json_file(filename) {
            Ok(data) => Some(data),
            Err(e) => {
                if !e.contains("file not present") {
                    warn!("Could not load {}: {}", filename, e);
                }
                None
            }
        }
    }

    pub fn load(&self) -> Config {
        let env = Env::load();
        let favorites_path = self.config_dir.join("favorites.json");
        let favorite_channels = if favorites_path.exists() {
            match FavoriteChannels::load_from_file(&favorites_path) {
                Ok(f) => f,
                Err(e) => {
                    warn!("Failed to load favorites.json: {}, using defaults", e);
                    self.default_favorites()
                }
            }
        } else {
            self.default_favorites()
        };

        let streams_data: Option<StreamsFile> = self.try_load_json_file("streams.json");
        let organizations = streams_data.map(|s| s.organizations).unwrap_or_default();

        let mpv: MpvConfig = self
            .try_load_json_file("mpv.json")
            .unwrap_or_else(|| self.default_mpv_config());

        let player: PlayerConfig = self.try_load_json_file("player.json").unwrap_or_else(|| {
            let mut config = self.default_player_config();
            config.mpv_youtube_cookies = mpv.youtube_cookies.clone();
            config
        });
        // `player.json` carries a top-level autoStart that governs the whole
        // file's screens, but a screen that omits its own value deserializes
        // to false, silently overriding it. Read the raw JSON once: a screen
        // that says nothing inherits the file-level flag; a screen that says
        // something keeps it. This is what makes "set autoStart in
        // player.json and the server plays your streams" work.
        let mut player = player;
        if let Ok(raw) = std::fs::read_to_string(self.config_dir.join("player.json")) {
            if let Ok(value) = serde_json::from_str::<serde_json::Value>(&raw) {
                let screen_sets_auto = value
                    .get("screens")
                    .and_then(|s| s.as_array())
                    .map(|screens| {
                        screens
                            .iter()
                            .map(|s| s.get("autoStart").is_some())
                            .collect::<Vec<_>>()
                    })
                    .unwrap_or_default();
                for (screen, set) in player.screens.iter_mut().zip(screen_sets_auto) {
                    if !set {
                        screen.auto_start = player.auto_start;
                    }
                }
            }
        }

        let streamlink: StreamlinkConfig = self
            .try_load_json_file("streamlink.json")
            .unwrap_or_else(|| self.default_streamlink_config());

        let vlc: VlcConfig = self
            .try_load_json_file("vlc.json")
            .unwrap_or_else(|| self.default_vlc_config());

        let filters: FiltersConfig = self.try_load_json_file("filters.json").unwrap_or_default();

        let transcript: TranscriptConfig = self
            .try_load_json_file("transcript.json")
            .unwrap_or_default();

        let main_config: Option<MainConfig> = self.try_load_json_file("config.json");

        Config {
            organizations,
            favorite_channels,
            holodex: HolodexConfig {
                api_key: if env.holodex_api_key.is_empty() {
                    main_config
                        .as_ref()
                        .and_then(|c| c.holodex.as_ref().map(|h| h.api_key.clone()))
                        .unwrap_or_default()
                } else {
                    env.holodex_api_key.clone()
                },
            },
            twitch: TwitchConfig {
                client_id: if env.twitch_client_id.is_empty() {
                    main_config
                        .as_ref()
                        .and_then(|c| c.twitch.as_ref().map(|t| t.client_id.clone()))
                        .unwrap_or_default()
                } else {
                    env.twitch_client_id.clone()
                },
                client_secret: if env.twitch_client_secret.is_empty() {
                    main_config
                        .as_ref()
                        .and_then(|c| c.twitch.as_ref().map(|t| t.client_secret.clone()))
                        .unwrap_or_default()
                } else {
                    env.twitch_client_secret.clone()
                },
                streamers_file: "streamers.json".to_string(),
            },
            youtube: {
                let yt_config_path = self.config_dir.join("yt.json");
                let yt_favorites: Vec<FavoriteChannel> = if yt_config_path.exists() {
                    match FavoriteChannels::load_from_file(&yt_config_path) {
                        Ok(fc) => fc.youtube.default.clone(),
                        Err(e) => {
                            warn!("Failed to load yt.json: {}", e);
                            vec![]
                        }
                    }
                } else {
                    vec![]
                };
                YoutubeConfig {
                    api_key: if let Some(ref key) = env.youtube_api_key {
                        key.clone()
                    } else {
                        main_config
                            .as_ref()
                            .and_then(|c| c.youtube.as_ref().map(|y| y.api_key.clone()))
                            .unwrap_or_default()
                    },
                    favorite_channels: yt_favorites,
                }
            },
            kick: main_config
                .as_ref()
                .and_then(|c| c.kick.clone())
                .unwrap_or(KickConfig { enabled: true }),
            niconico: main_config
                .as_ref()
                .and_then(|c| c.niconico.clone())
                .unwrap_or(NiconicoConfig { enabled: true }),
            bilibili: main_config
                .as_ref()
                .and_then(|c| c.bilibili.clone())
                .unwrap_or(BilibiliConfig { enabled: true }),
            player,
            mpv,
            streamlink,
            vlc,
            filters,
            transcript,
        }
    }

    fn default_favorites(&self) -> FavoriteChannels {
        FavoriteChannels {
            holodex: PlatformFavorites { default: vec![] },
            twitch: PlatformFavorites { default: vec![] },
            youtube: PlatformFavorites { default: vec![] },
            kick: PlatformFavorites { default: vec![] },
            niconico: PlatformFavorites { default: vec![] },
            bilibili: PlatformFavorites { default: vec![] },
            facebook: PlatformFavorites { default: vec![] },
        }
    }

    fn default_player_config(&self) -> PlayerConfig {
        PlayerConfig {
            player_type: "mpv".to_string(),
            default_quality: "best".to_string(),
            default_volume: 50,
            window_maximized: false,
            max_streams: 4,
            auto_start: true,
            disable_heartbeat: false,
            force_player: false,
            daemon: true,
            auto_refresh_interval_seconds: 60,
            watched_clear_hours: 10,
            use_locks: true,
            mpv: MpvConfig::default(),
            mpv_config_dir: None,
            mpv_youtube_cookies: None,
            logging: LoggingConfig {
                enabled: true,
                level: "info".to_string(),
                max_size_mb: 50,
                max_files: 5,
            },
            screens: vec![
                ScreenConfig {
                    id: 1,
                    screen: 1,
                    enabled: true,
                    width: 1280,
                    height: 720,
                    x: 0,
                    y: 0,
                    volume: 50,
                    quality: "best".to_string(),
                    window_maximized: false,
                    primary: true,
                    sources: vec![],
                    sorting: Some(SortingConfig {
                        rules: Some(vec![SortRule {
                            field: "viewerCount".to_string(),
                            order: "desc".to_string(),
                            ignore: None,
                        }]),
                    }),
                    refresh: 300,
                    auto_start: true,
                    skip_watched_streams: None,
                },
                ScreenConfig {
                    id: 2,
                    screen: 2,
                    enabled: true,
                    width: 1280,
                    height: 720,
                    x: 1280,
                    y: 0,
                    volume: 50,
                    quality: "best".to_string(),
                    window_maximized: false,
                    primary: false,
                    sources: vec![],
                    sorting: Some(SortingConfig {
                        rules: Some(vec![SortRule {
                            field: "viewerCount".to_string(),
                            order: "desc".to_string(),
                            ignore: None,
                        }]),
                    }),
                    refresh: 300,
                    auto_start: true,
                    skip_watched_streams: None,
                },
            ],
        }
    }

    fn default_mpv_config(&self) -> MpvConfig {
        MpvConfig {
            path: "mpv".to_string(),
            priority: "normal".to_string(),
            gpu_context: "auto".to_string(),
            config_dir: None,
            youtube_cookies: None,
            extra: HashMap::new(),
            ..Default::default()
        }
    }

    fn default_streamlink_config(&self) -> StreamlinkConfig {
        StreamlinkConfig {
            path: "streamlink".to_string(),
            options: HashMap::new(),
            http_header: HashMap::new(),
            mpv: MpvConfig::default(),
        }
    }

    fn default_vlc_config(&self) -> VlcConfig {
        VlcConfig {
            path: "vlc".to_string(),
            extra_args: vec![],
        }
    }

    pub fn save_json_file<T: Serialize>(&self, filename: &str, data: &T) -> Result<(), String> {
        let path = self.config_dir.join(filename);
        let content = serde_json::to_string_pretty(data)
            .map_err(|e| format!("Failed to serialize {}: {}", filename, e))?;
        fs::write(&path, content)
            .map_err(|e| format!("Failed to write {}: {}", path.display(), e))?;
        info!("Saved config file: {}", path.display());
        Ok(())
    }

    pub fn save_main_config(&self, config: &MainConfig) -> Result<(), String> {
        self.save_json_file("config.json", config)
    }
}

impl Default for ConfigLoader {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Debug, Deserialize)]
struct StreamsFile {
    pub organizations: Vec<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct MainConfig {
    pub holodex: Option<HolodexConfig>,
    pub twitch: Option<TwitchConfig>,
    pub youtube: Option<YoutubeConfig>,
    pub kick: Option<KickConfig>,
    pub niconico: Option<NiconicoConfig>,
    pub bilibili: Option<BilibiliConfig>,
    pub facebook: Option<FacebookConfig>,
    pub player: Option<PlayerConfig>,
}
