//! Single-window libmpv player: video fills the window, controls overlay on
//! demand, settings persisted to player-ui.json.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, Sender};
use std::time::{Duration, Instant};

use eframe::egui;

use crate::core::subtitles::{resolve_delay, SubtitleMode, MAX_SUB_DELAY};
use crate::player_ui::control::{PlayerCommand, QueryHub};
use crate::player_ui::hotkeys::{AppAction, HotkeyCommand, HotkeyConfig};
use crate::player_ui::settings::{
    PlayerUiSettings, CONTROLS_ALWAYS, CONTROLS_AUTO, CONTROLS_NEVER,
};
use crate::player_ui::subtitle::{self, SubtitleInfo};
use crate::player_ui::PlayerWindowConfig;
use crate::services::libmpv::{MpvVideo, PlayerEvent};

const OVERLAY_HIDE_AFTER: Duration = Duration::from_secs(3);

/// Pending subtitle action collected from the settings window, applied after
/// the window closes (the window borrows `self.settings` while open).
#[derive(Debug, Clone, Copy)]
enum SubUiAction {
    CycleMode,
    ToggleSecondary,
    Nudge { secondary: bool, delta: f64 },
    Reset(bool),
}

/// Memento's pause-on-subtitle-end tolerance window in seconds.
const PAUSE_DELTA: f64 = 0.04;
/// Memento's seek epsilon when jumping to a subtitle line.
const SEEK_ERROR: f64 = 0.028;

/// Hover state for one ruby line.
///
/// The renderer clears `hovered` before drawing, so after the pass it holds
/// the word under the cursor *now* — or `None` once the cursor leaves every
/// word, which is what un-underlines it.
#[derive(Debug, Default, Clone)]
pub struct LineInteraction {
    /// The word currently under the cursor, if any.
    pub hovered: Option<crate::player_ui::reading::Token>,
}

/// What a click on a ruby line hit: the line itself (seek), a word
/// (dictionary / SRS), or neither.
#[derive(Debug, Clone)]
pub struct WordClick {
    /// The line's whole-line response, for seek.
    pub line: egui::Response,
    /// The word clicked, when the click landed on one.
    pub word: Option<crate::player_ui::reading::Token>,
}

impl WordClick {
    /// True when the click should seek (hit the line, not a word).
    pub fn seeks(&self) -> bool {
        self.word.is_none() && self.line.clicked()
    }
}

/// One ruby-annotated line: each annotated segment is a centered stack
/// (reading above, base below) laid out horizontally with wrapping.
///
/// Words are their own interactive targets: hovering underlines them and
/// shows the dictionary popup, clicking selects one for the SRS pipeline.
/// The line as a whole stays clickable (seek) so plain text still seeks.
fn paint_ruby_line(
    ui: &mut egui::Ui,
    segments: &[crate::player_ui::reading::RubySegment],
    base_size: f32,
    reading_size: f32,
    interaction: &mut LineInteraction,
) -> WordClick {
    use crate::player_ui::reading::RubySegment;

    // Clear before drawing so a word the cursor has left stops being
    // highlighted on this frame rather than the next one.
    interaction.hovered = None;
    let mut clicked_word = None;
    let inner = ui.horizontal_wrapped(|ui| {
        for segment in segments {
            match segment {
                RubySegment::Plain(text) => {
                    ui.label(egui::RichText::new(text.as_str()).size(base_size));
                }
                RubySegment::Ruby { base, reading } => {
                    ui.with_layout(egui::Layout::top_down(egui::Align::Center), |ui| {
                        if !reading.is_empty() {
                            ui.label(
                                egui::RichText::new(reading.as_str())
                                    .size(reading_size)
                                    .weak(),
                            );
                        }
                        ui.label(egui::RichText::new(base.as_str()).size(base_size).strong());
                    });
                }
                RubySegment::Word(token) => {
                    // Only the word actually under the cursor is underlined.
                    // `hovered` carries state across the line, so compare on
                    // the surface, not on mere presence.
                    let is_hovered = interaction
                        .hovered
                        .as_ref()
                        .is_some_and(|h| h.surface == token.surface);
                    let mut label = egui::RichText::new(token.surface.as_str()).size(base_size);
                    if is_hovered {
                        // egui's RichText::underline takes no argument: it
                        // flips the underline flag on.
                        label = label.underline();
                    }
                    let response = ui.add(
                        egui::Label::new(label)
                            .sense(egui::Sense::click())
                            .selectable(false),
                    );
                    if response.hovered() {
                        interaction.hovered = Some(token.clone());
                    }
                    if response.clicked() {
                        clicked_word = Some(token.clone());
                    }
                }
            }
        }
    });
    let id = ui.id().with("ruby_line");
    let line = ui.interact(inner.response.rect, id, egui::Sense::click());
    WordClick {
        line,
        word: clicked_word,
    }
}

/// One native command-palette menu.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MediaMenuKind {
    AudioTracks,
    VideoTracks,
    Chapters,
    Playlist,
    Properties,
    Profiles,
    AudioDevices,
    RemoveSubtitleTracks,
}

impl MediaMenuKind {
    fn title(self) -> &'static str {
        match self {
            Self::AudioTracks => "Audio tracks",
            Self::VideoTracks => "Video tracks",
            Self::Chapters => "Chapters",
            Self::Playlist => "Playlist",
            Self::Properties => "Properties",
            Self::Profiles => "Profiles",
            Self::AudioDevices => "Audio devices",
            Self::RemoveSubtitleTracks => "Remove subtitle tracks",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EndAction {
    /// Move within the window's own playlist
    AdvanceLocal,
    /// Ask the LiveLink server for the next channel
    NotifyServer,
}

fn end_action(server_driven: bool, has_server: bool) -> EndAction {
    if server_driven && has_server {
        EndAction::NotifyServer
    } else {
        EndAction::AdvanceLocal
    }
}

/// Whether an incoming stop command should stop the window's playback. A
/// server-driven window that already finished its media ignores the redundant
/// transition stop; a stop while playing is always a real stop.
fn apply_stop(server_driven: bool, playing: bool) -> bool {
    !server_driven || playing
}

/// One removed subtitle cue, restored by Animebook-style `u`/`U` undo.
#[derive(Debug, Clone, PartialEq)]
struct DeletedCue {
    /// Subtitle track id whose parsed cache was edited.
    sid: i64,
    /// Index the cue occupied before deletion.
    index: usize,
    /// Removed cue text/timing.
    cue: SubtitleInfo,
}

/// Serialize parsed cues as SRT.
fn cues_to_srt(cues: &[SubtitleInfo]) -> String {
    let mut srt = String::new();
    for (index, cue) in cues.iter().enumerate() {
        srt.push_str(&format!(
            "{}\n{} --> {}\n{}\n\n",
            index + 1,
            srt_timestamp(cue.start),
            srt_timestamp(cue.end),
            cue.text.trim()
        ));
    }
    srt
}

/// `mm:ss` / `h:mm:ss` for menus.
fn format_time(seconds: f64) -> String {
    if !seconds.is_finite() || seconds < 0.0 {
        return "00:00".to_string();
    }
    let total = seconds.round() as u64;
    let hours = total / 3600;
    let minutes = (total % 3600) / 60;
    let seconds = total % 60;
    if hours > 0 {
        format!("{hours:02}:{minutes:02}:{seconds:02}")
    } else {
        format!("{minutes:02}:{seconds:02}")
    }
}

/// SRT timestamp (`hh:mm:ss,mmm`) used by subtitle export.
fn srt_timestamp(seconds: f64) -> String {
    if !seconds.is_finite() || seconds < 0.0 {
        return "00:00:00,000".to_string();
    }
    let milliseconds = (seconds * 1000.0).round() as u64;
    let hours = milliseconds / 3_600_000;
    let minutes = (milliseconds % 3_600_000) / 60_000;
    let seconds = (milliseconds % 60_000) / 1000;
    let milliseconds = milliseconds % 1000;
    format!("{hours:02}:{minutes:02}:{seconds:02},{milliseconds:03}")
}

/// Run a tesseract-compatible OCR tool over `path`. The command form is
/// `<tool> <path> stdout`, which is how tesseract writes recognized text to
/// standard output instead of creating a second file.
fn ocr_image_with_tool(path: &Path, tool: &str) -> Result<String, String> {
    let tool = tool.trim();
    if tool.is_empty() {
        return Err("ocr tool not configured in player-ui.toml".to_string());
    }
    if !path.exists() {
        return Err(format!("captured frame not found: {}", path.display()));
    }

    let output = std::process::Command::new(tool)
        .arg(path)
        .arg("stdout")
        .output()
        .map_err(|error| format!("failed to run {tool}: {error}"))?;
    if !output.status.success() {
        return Err(format!(
            "{tool} exited with {}{}",
            output.status,
            if output.stderr.is_empty() {
                String::new()
            } else {
                format!(": {}", String::from_utf8_lossy(&output.stderr).trim())
            }
        ));
    }

    let text = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if text.is_empty() {
        return Err("OCR returned no text".to_string());
    }
    Ok(text)
}

pub struct PlayerApp {
    mpv: Option<MpvVideo>,
    playlist: Vec<String>,
    index: usize,
    /// Native local-video library browser.
    browser: super::browser::VideoBrowser,
    /// Whether the video-library browser owns the window.
    browser_open: bool,
    /// Whether playback was active when the library opened (resume on close).
    browser_was_playing: bool,
    /// Whether the current video was selected from the local library.
    from_library: bool,
    /// Last local playback progress checkpoint.
    last_progress_save: Instant,
    /// Resume position to apply after mpv reports the next file loaded.
    pending_resume: Option<f64>,
    /// Whether library back button is visible in playback overlay.
    back_button_visible: bool,
    /// External subtitle files/URLs re-attached when each file loads.
    subtitles: Vec<String>,
    settings: PlayerUiSettings,
    settings_dirty: bool,
    config_dir: PathBuf,
    cmd_rx: Receiver<PlayerCommand>,
    /// Out-of-band queries from the control listener: answered in `update()`,
    /// which is the only place the player state is stable.
    query_hub: QueryHub,
    screen: u32,
    control_port: Option<u16>,
    last_pointer_move: Option<Instant>,
    settings_open: bool,
    /// Native command-palette/menu currently open.
    media_menu: Option<MediaMenuKind>,
    /// Whether the hotkey-help table is open.
    hotkey_help_open: bool,
    /// Draft key text for the settings hotkey editor.
    hotkey_edit_key: String,
    /// Draft action text for the settings hotkey editor.
    hotkey_edit_value: String,
    theme_applied: bool,
    /// Slider position while the user is dragging the seek bar.
    seek_drag: Option<f64>,
    /// Whether the subtitle list panel is visible.
    sub_list_open: bool,
    /// Search filter for the subtitle list panel.
    sub_search: String,
    /// Parsed external subtitle lines per track id (Memento's subtitle map).
    subs_parsed: HashMap<i64, Vec<SubtitleInfo>>,
    /// Track id the parsed primary list belongs to.
    tracked_primary_sid: i64,
    /// Track id the parsed secondary list belongs to.
    tracked_secondary_sid: i64,
    /// Set after pausing for the current subtitle (reset when it changes).
    paused_for_subtitle: bool,
    /// Skip the next auto-pause at end of subtitle line.
    skip_auto_pause: bool,
    /// Undo stack of cues deleted from the current subtitle track.
    deleted_cues: Vec<DeletedCue>,
    /// Index of the primary subtitle line active at the last frame.
    last_sub_index: Option<usize>,
    /// Ephemeral secondary-lane toggle flag (ToggleSecondary mode).
    secondary_on: bool,
    /// Session-only primary delay override (cleared per media / on reset).
    delay_primary_ephemeral: Option<f64>,
    /// Session-only secondary delay override.
    delay_secondary_ephemeral: Option<f64>,
    /// LiveLink server base URL for channel surfing.
    server_url: Option<String>,
    /// All configured screens (move-to-screen targets).
    screens: Vec<u32>,
    /// Whether the channel panel is visible.
    channels_open: bool,
    /// Latest channel list snapshot from the server (None = not fetched yet).
    channels: Option<ChannelsSnapshot>,
    /// Failed server contact message, shown in the panel.
    channels_error: Option<String>,
    /// Server POST results from the request worker thread. reqwest::blocking
    /// panics when its runtime is dropped on the eframe main thread (that
    /// thread runs inside tokio's runtime via #[tokio::main]), so every
    /// blocking request goes through a spawned thread.
    post_rx: Receiver<Result<(), String>>,
    post_tx: Sender<Result<(), String>>,
    /// Receiver for background channel snapshots.
    channels_rx: Option<std::sync::mpsc::Receiver<ChannelsSnapshot>>,
    /// mpv binary for SRS audio encoding.
    mpv_path: String,
    /// Source URL of the current media (for SRS mining context).
    current_source: String,
    /// Status message from the last SRS mining job, with its timestamp.
    srs_status: Option<(String, Instant)>,
    /// When the current media was first seen playing, for the decode check.
    media_started_at: Option<Instant>,
    /// Whether the decode check for the current media already ran.
    media_check_done: bool,
    /// User-visible warning from the last decode check, if any.
    video_warning: Option<String>,
    /// Receiver for SRS mining results from the worker thread.
    srs_rx: Option<std::sync::mpsc::Receiver<String>>,
    /// True while a mining job is running.
    srs_busy: bool,
    /// Merged Animebook / mpv / settings hotkey map.
    hotkeys: super::hotkeys::HotkeyConfig,
    /// Receiver for torrent helper results (worker thread).
    torrent_rx: Option<std::sync::mpsc::Receiver<Result<String, String>>>,
    /// True while the torrent helper resolves.
    torrent_busy: bool,
    /// Whether the reading panel is visible.
    reading_open: bool,
    /// Hover/selection state for the reading panel's ruby lines.
    line_interaction: LineInteraction,
    /// The word last clicked in the reading panel: dictionary popup and
    /// SRS target.
    selected_word: Option<crate::player_ui::reading::Token>,
    /// Dictionary for the hover popup, loaded from the reading config dir.
    /// Empty means no popup, never a crash.
    reading_dictionary: crate::player_ui::reading::Dictionary,
    /// When true the popup stays open on the last clicked word instead of
    /// following the cursor — lets you read a definition without holding the
    /// mouse still.
    popup_locked: bool,
    /// True once the LiveLink server loaded this window's media: end-of-media
    /// then means "tell the server to advance the channel", not local skips.
    server_driven: bool,
    /// Whether the WhisperSubs panel is visible.
    ws_open: bool,
    /// Panel section: 0 library, 1 channels, 2 live, 3 subs.
    ws_section: u8,
    /// Drill-down channel in the channels section.
    ws_channel: Option<String>,
    /// Browse lists fetched on demand (None = not loaded).
    ws_library: Option<Vec<serde_json::Value>>,
    ws_channels: Option<Vec<serde_json::Value>>,
    ws_channel_videos: Option<Vec<serde_json::Value>>,
    ws_live: Option<Vec<serde_json::Value>>,
    ws_subs: Option<Vec<serde_json::Value>>,
    /// Panel-wide error/status line.
    ws_error: Option<String>,
    /// Receiver for the transcription monitor thread.
    ws_rx: Option<std::sync::mpsc::Receiver<super::whisper_subs::WsEvent>>,
    /// Request channel to the whisper worker thread; the panel never does
    /// HTTP itself. `None` until the panel first needs the worker.
    ws_req_tx: Option<std::sync::mpsc::Sender<super::whisper_subs::WsRequest>>,
    /// Reply channel from that worker, drained in `update`.
    ws_reply_rx: Option<std::sync::mpsc::Receiver<super::whisper_subs::WsReply>>,
    /// Sections already asked for, so a lazy request is not repeated every
    /// frame while the worker is answering. Reset on reload.
    ws_requested: [bool; 4],
    /// The channel whose video list has been requested (the channel-level
    /// list and the video-level list need separate in-flight guards).
    ws_videos_requested: Option<String>,
    /// Task status line while transcription runs.
    ws_task_status: Option<String>,
    /// Local temp file the growing subtitles stream into.
    ws_live_sub_path: Option<std::path::PathBuf>,
    /// Whether the live subtitle file was already attached to mpv
    /// (sub-add once, sub-reload for every further update).
    ws_live_sub_added: bool,
    /// Whether the frame-OCR panel is visible.
    ocr_open: bool,
    /// Text returned by the OCR tool for the captured frame. It stays
    /// editable so the user can correct recognition before copying it.
    ocr_text: String,
    /// Panel status/error line for OCR capture/recognition.
    ocr_status: Option<String>,
    /// Last captured frame, decoded into an egui texture.
    ocr_image: Option<egui::TextureHandle>,
    /// Filesystem path of the last captured frame, so the UI can decode it
    /// after the worker confirms the screenshot file exists.
    ocr_path: Option<PathBuf>,
    /// True while the OCR tool worker is running.
    ocr_busy: bool,
    /// Receiver for the OCR worker thread.
    ocr_rx: Option<Receiver<Result<String, String>>>,
    /// Focus the OCR text box when the next frame opens, so it is the first
    /// highlighted element rather than an afterthought.
    ocr_focus_pending: bool,
    /// Native transcript browser: the cached transcripts and their history.
    transcripts: super::transcripts::TranscriptBrowser,
}

/// One channel row in the panel.
#[derive(Debug, Clone, Default, serde::Deserialize)]
pub struct ChannelEntry {
    pub url: String,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub is_live: bool,
}

impl ChannelEntry {
    fn label(&self) -> String {
        let live = if self.is_live { "[LIVE] " } else { "" };
        format!("{}{}", live, self.title.as_deref().unwrap_or(&self.url))
    }
}

/// Snapshot of a screen's current channel and queue from the server.
#[derive(Debug, Clone, Default, serde::Deserialize)]
pub struct ChannelsSnapshot {
    #[serde(default)]
    pub current: Option<ChannelEntry>,
    #[serde(default)]
    pub queue: Vec<ChannelEntry>,
}

impl PlayerApp {
    pub fn new(
        cc: &eframe::CreationContext<'_>,
        window: &PlayerWindowConfig,
        cmd_rx: Receiver<PlayerCommand>,
        query_hub: QueryHub,
    ) -> Self {
        let screen_cfg = &window.screen_cfg;

        let mut settings = PlayerUiSettings::load(&window.config_dir);
        if window.borderless {
            settings.borderless = true;
        }

        let mut mpv = None;
        if let (Some(gl), Some(proc_addr)) = (&cc.gl, cc.get_proc_address) {
            // SAFETY: the loader is owned by the eframe runner and outlives the app.
            let proc_addr: &'static dyn Fn(&std::ffi::CStr) -> *const std::ffi::c_void =
                unsafe { std::mem::transmute(proc_addr) };
            match MpvVideo::new(
                gl,
                proc_addr,
                screen_cfg.width,
                screen_cfg.height,
                &window.hwdec,
            ) {
                Ok(mut m) => {
                    let volume = window.volume.unwrap_or(settings.volume);
                    m.set_volume(volume);
                    if window.rotate != 0 {
                        m.set_rotation(window.rotate);
                    }
                    // If the transcript worker wants `record` capture, this
                    // player must actually dump audio for it. The worker
                    // computes the same per-screen path from the same
                    // config, so the two agree without a handshake.
                    if let Some(record_path) = crate::services::whisper_native::record_for_screen(
                        &window.config_dir,
                        screen_cfg.screen,
                    ) {
                        let _ = m.set_stream_record(&record_path);
                    }
                    mpv = Some(m);
                }

                Err(e) => tracing::warn!(error = %e, "libmpv init failed; window will be idle"),
            }
        }

        // Reading layer: imported dictionaries live beside the config unless
        // an explicit directory is configured; mecab is the fallback. Shared
        // with the API server so the popup and `/tokenize` read the same dir.
        let reading_dictionary = crate::player_ui::reading::Dictionary::load_dir(
            &crate::player_ui::reading::settings_dictionary_dir(&window.config_dir, &settings),
        );
        crate::player_ui::reading::init_from_config_dir(&window.config_dir);

        let (post_tx, post_rx) = std::sync::mpsc::channel();
        let tracker_credentials =
            super::tracker::TrackerCredentials::from_player_settings(&settings);
        let hotkeys = super::hotkeys::HotkeyConfig::load(
            &settings.hotkeys,
            &settings.mpv_input_conf,
            &window.config_dir,
        );

        let mut app = Self {
            mpv,
            playlist: window.playlist.clone(),
            index: 0,
            browser: super::browser::VideoBrowser::with_tracking(
                window.library_dir.as_deref(),
                &window.config_dir,
                tracker_credentials,
            ),
            browser_open: window.start_in_browser,
            browser_was_playing: false,
            from_library: false,
            last_progress_save: Instant::now(),
            pending_resume: None,
            back_button_visible: true,
            subtitles: window.subtitles.clone(),
            settings,
            settings_dirty: false,
            config_dir: window.config_dir.clone(),
            cmd_rx,
            query_hub,
            screen: screen_cfg.screen,
            control_port: window.control_port,
            last_pointer_move: None,
            settings_open: false,
            media_menu: None,
            hotkey_help_open: false,
            hotkey_edit_key: String::new(),
            hotkey_edit_value: String::new(),
            theme_applied: false,
            seek_drag: None,
            sub_list_open: false,
            sub_search: String::new(),
            subs_parsed: HashMap::new(),
            tracked_primary_sid: -1,
            tracked_secondary_sid: -1,
            paused_for_subtitle: false,
            skip_auto_pause: false,
            deleted_cues: Vec::new(),
            last_sub_index: None,
            secondary_on: false,
            delay_primary_ephemeral: None,
            delay_secondary_ephemeral: None,
            server_url: window.server_url.clone(),
            screens: window.screens.clone(),
            channels_open: false,
            channels: None,
            channels_error: None,
            post_rx,
            post_tx,
            channels_rx: None,
            mpv_path: window.mpv_path.clone(),
            current_source: String::new(),
            srs_status: None,
            media_started_at: None,
            media_check_done: false,
            video_warning: None,
            srs_rx: None,
            srs_busy: false,
            hotkeys,
            torrent_rx: None,
            torrent_busy: false,
            reading_open: false,
            line_interaction: LineInteraction::default(),
            selected_word: None,
            reading_dictionary,
            popup_locked: false,
            server_driven: false,
            ws_open: false,
            ws_section: 0,
            ws_channel: None,
            ws_library: None,
            ws_channels: None,
            ws_channel_videos: None,
            ws_live: None,
            ws_subs: None,
            ws_error: None,
            ws_rx: None,
            ws_req_tx: None,
            ws_reply_rx: None,
            ws_requested: [false; 4],
            ws_videos_requested: None,
            ws_task_status: None,
            ws_live_sub_path: None,
            ws_live_sub_added: false,
            ocr_open: false,
            ocr_text: String::new(),
            ocr_status: None,
            ocr_image: None,
            ocr_path: None,
            ocr_busy: false,
            ocr_rx: None,
            ocr_focus_pending: false,
            transcripts: super::transcripts::TranscriptBrowser::new(),
        };
        if let Some(server_url) = window.server_url.clone() {
            let (tx, rx) = std::sync::mpsc::channel::<ChannelsSnapshot>();
            Self::spawn_channel_fetch(server_url, screen_cfg.screen, tx);
            app.channels_rx = Some(rx);
        }
        app.apply_sub_settings();
        // A window launched with media on the command line (positional arg,
        // --playlist, --dir) must actually start it. Nothing else kicks off
        // the initial playlist: `load_current` otherwise runs only on a
        // whisper-panel click, a local advance, or the server's "play"
        // command, so a standalone `lvp <url>` would open a black window
        // that never loads the file, emits no mpv events, and never even
        // reaches the decode check.
        if !app.playlist.is_empty() {
            app.load_current();
        }
        app
    }

    /// Current visibility mode (persisted setting, validated).
    fn sub_mode(&self) -> SubtitleMode {
        SubtitleMode::parse(&self.settings.sub_mode).unwrap_or_default()
    }

    /// Effective delays: ephemeral session override wins over the global
    /// default (resolution order ephemeral > global).
    fn effective_delay_primary(&self) -> f64 {
        resolve_delay(
            self.delay_primary_ephemeral,
            self.settings.sub_delay_primary,
        )
    }

    fn effective_delay_secondary(&self) -> f64 {
        resolve_delay(
            self.delay_secondary_ephemeral,
            self.settings.sub_delay_secondary,
        )
    }

    /// Push subtitle mode (derived visibility) and resolved delays to mpv.
    fn apply_subtitle_state(&mut self) {
        let (primary, secondary) = self.sub_mode().resolve(self.secondary_on);
        let primary_delay = self.effective_delay_primary();
        let secondary_delay = self.effective_delay_secondary();
        if let Some(mpv) = &mut self.mpv {
            mpv.set_sub_visible(primary);
            mpv.set_secondary_sub_visible(secondary);
            mpv.set_sub_delay(primary_delay);
            mpv.set_secondary_sub_delay(secondary_delay);
        }
    }

    /// Nudge one delay lane by `delta` seconds (ephemeral override).
    fn nudge_delay(&mut self, secondary: bool, delta: f64) {
        let current = if secondary {
            self.effective_delay_secondary()
        } else {
            self.effective_delay_primary()
        };
        let next = resolve_delay(Some(current + delta), 0.0);
        if secondary {
            self.delay_secondary_ephemeral = Some(next);
        } else {
            self.delay_primary_ephemeral = Some(next);
        }
        self.apply_subtitle_state();
    }

    /// Set one delay lane to an absolute value (ephemeral override).
    fn set_delay(&mut self, secondary: bool, seconds: f64) {
        let clamped = resolve_delay(Some(seconds), 0.0);
        if secondary {
            self.delay_secondary_ephemeral = Some(clamped);
        } else {
            self.delay_primary_ephemeral = Some(clamped);
        }
        self.apply_subtitle_state();
    }

    /// Drop the ephemeral delay override for one lane (back to the default).
    fn reset_delay(&mut self, secondary: bool) {
        if secondary {
            self.delay_secondary_ephemeral = None;
        } else {
            self.delay_primary_ephemeral = None;
        }
        self.apply_subtitle_state();
    }

    /// Switch to the next visibility mode (cycle hotkey/command).
    fn cycle_sub_mode(&mut self) {
        let next = self.sub_mode().next();
        self.settings.sub_mode = next.as_str().to_string();
        self.apply_subtitle_state();
    }

    /// Set an explicit visibility mode; unknown names are ignored with a warn.
    fn set_sub_mode(&mut self, name: &str) {
        match SubtitleMode::parse(name) {
            Some(mode) => {
                self.settings.sub_mode = mode.as_str().to_string();
                self.apply_subtitle_state();
            }
            None => tracing::warn!(
                mode = %name,
                valid = %SubtitleMode::names(),
                "unknown subtitle mode"
            ),
        }
    }

    /// Toggle the secondary lane. Outside ToggleSecondary the flag has no
    /// effect, so the mode switches as well to make the toggle observable.
    fn toggle_secondary(&mut self) {
        self.secondary_on = !self.secondary_on;
        if self.settings.sub_mode != SubtitleMode::ToggleSecondary.as_str() {
            self.settings.sub_mode = SubtitleMode::ToggleSecondary.as_str().to_string();
        }
        self.apply_subtitle_state();
    }

    /// Toggle the primary lane: hide everything when it is on, otherwise show
    /// the primary track alone (primary is derived from the mode).
    fn toggle_primary_lane(&mut self) {
        let (primary, _) = self.sub_mode().resolve(self.secondary_on);
        self.settings.sub_mode = if primary {
            SubtitleMode::Hidden.as_str()
        } else {
            SubtitleMode::PrimaryOnly.as_str()
        }
        .to_string();
        self.apply_subtitle_state();
    }

    /// Push subtitle and video framing settings to mpv (init + Apply).
    fn apply_sub_settings(&mut self) {
        if let Some(mpv) = &mut self.mpv {
            let s = &self.settings;
            mpv.set_sub_pos(s.sub_pos);
            mpv.set_secondary_sub_track(s.sub_secondary_id);
            if !s.sub_font.is_empty() {
                mpv.set_sub_font(&s.sub_font);
            }
            mpv.set_sub_font_size(s.sub_font_size);
            mpv.set_sub_scale(s.sub_scale);
            mpv.set_sub_colors(&s.sub_color, &s.sub_border_color, s.sub_border_size);
            mpv.set_sub_ass_override(s.sub_ass_override);
            mpv.set_video_pan(s.video_pan_x, s.video_pan_y);
            mpv.set_video_zoom(s.video_zoom);
        }
        self.apply_subtitle_state();
    }

    /// Parse (and cache) the subtitle lines of an external track, mirroring
    /// Memento's per-sid subtitle map.
    fn ensure_parsed(&mut self, sid: i64) {
        if sid <= 0 || self.subs_parsed.contains_key(&sid) {
            return;
        }
        let filename = self.mpv.as_ref().and_then(|m| {
            m.sub_tracks()
                .into_iter()
                .find(|t| t.id == sid)
                .and_then(|t| t.external_filename)
        });
        if let Some(file) = filename {
            let parsed = subtitle::parse_subtitles(&file);
            if !parsed.is_empty() {
                self.subs_parsed.insert(sid, parsed);
            }
        }
    }

    /// Re-resolve the parsed lists when the selected tracks change.
    fn refresh_subtitle_lists(&mut self) {
        let Some(mpv) = &self.mpv else {
            return;
        };
        let primary = mpv.current_sub_id();
        let secondary = mpv.current_secondary_sub_id();
        if primary != self.tracked_primary_sid {
            self.tracked_primary_sid = primary;
            self.last_sub_index = None;
            self.paused_for_subtitle = false;
            self.ensure_parsed(primary);
        }
        if secondary != self.tracked_secondary_sid {
            self.tracked_secondary_sid = secondary;
            self.ensure_parsed(secondary);
        }
    }

    /// The primary subtitle line at the current playback position, from the
    /// parsed external track. None without a parsed track.
    fn current_line(&mut self) -> Option<SubtitleInfo> {
        let t = self.mpv.as_mut().map(|m| m.live_time_pos()).unwrap_or(0.0);
        let list = self.subs_parsed.get(&self.tracked_primary_sid)?;
        let idx = list.partition_point(|s| s.start <= t).checked_sub(1)?;
        let line = list.get(idx)?;
        (t < line.end).then(|| line.clone())
    }

    /// Memento's pause-on-subtitle-end: pause once when the current primary
    /// subtitle line reaches its end (within PAUSE_DELTA). No-op without a
    /// parsed track (e.g. embedded youtube subs).
    fn handle_pause_on_subtitle_end(&mut self) {
        if !self.settings.sub_pause_end || self.paused_for_subtitle || self.skip_auto_pause {
            return;
        }
        let playing = self.mpv.as_ref().map(|m| m.playing).unwrap_or(false);
        let paused = self.mpv.as_ref().map(|m| m.paused).unwrap_or(true);
        if !playing || paused {
            return;
        }
        let Some(line) = self.current_line() else {
            return;
        };
        let t = self.mpv.as_ref().map(|m| m.time_pos()).unwrap_or(0.0);
        if self.last_sub_index.is_none() {
            // Seed the index on the first line so the end check works.
            self.last_sub_index = Some(usize::MAX);
        }
        let current_index = self.current_line_index();
        let idx_changed = self.last_sub_index != current_index;
        if idx_changed {
            // New subtitle: allow pausing at its end again.
            self.last_sub_index = current_index;
            self.paused_for_subtitle = false;
            self.skip_auto_pause = false;
            return;
        }
        let time_to_end = line.end - t;
        if time_to_end.abs() <= PAUSE_DELTA && t > PAUSE_DELTA {
            if let Some(mpv) = &mut self.mpv {
                mpv.set_paused(true);
            }
            self.paused_for_subtitle = true;
        }
    }

    /// Index of the current primary subtitle line (None when between lines).
    fn current_line_index(&mut self) -> Option<usize> {
        let t = self.mpv.as_mut().map(|m| m.live_time_pos()).unwrap_or(0.0);
        let list = self.subs_parsed.get(&self.tracked_primary_sid)?;
        let idx = list.partition_point(|s| s.start <= t).checked_sub(1)?;
        (t < list[idx].end).then_some(idx)
    }

    /// Mine the current subtitle line into Anki (screenshot + audio clip +
    /// text) on a background thread.
    fn mine_current_line(&mut self) {
        if self.srs_busy {
            self.srs_status = Some(("already mining".to_string(), Instant::now()));
            return;
        }
        let Some(line) = self.current_line() else {
            self.srs_status = Some((
                "no current subtitle line (external subs needed)".to_string(),
                Instant::now(),
            ));
            return;
        };
        if self.mpv.is_none() || self.current_source.is_empty() {
            self.srs_status = Some(("nothing playing to mine".to_string(), Instant::now()));
            return;
        }

        let dir = std::env::temp_dir().join("livelink-srs");
        let _ = std::fs::create_dir_all(&dir);
        let screenshot_path = dir.join(format!("{}.png", crate::player_ui::srs::artifact_stem()));
        if let Some(mpv) = &mut self.mpv {
            mpv.screenshot_to_file(&screenshot_path.to_string_lossy());
        }

        let (tx, rx) = std::sync::mpsc::channel::<String>();
        crate::player_ui::srs::spawn_mine(
            self.settings.clone(),
            line,
            self.current_source.clone(),
            self.mpv_path.clone(),
            screenshot_path,
            tx,
        );
        self.srs_rx = Some(rx);
        self.srs_busy = true;
        self.srs_status = Some(("mining…".to_string(), Instant::now()));
    }

    /// Drain SRS results from the mining thread and clear busy state.
    fn drain_srs(&mut self) {
        let Some(rx) = &self.srs_rx else {
            return;
        };
        if let Ok(message) = rx.try_recv() {
            self.srs_status = Some((message, Instant::now()));
            self.srs_busy = false;
            self.srs_rx = None;
        }
    }

    /// The subtitle list panel: parsed lines of the primary (and secondary)
    /// track with timestamps, current-line highlight, search, and click to
    /// seek — Memento's subtitle list.
    fn paint_subtitle_list(&mut self, ctx: &egui::Context) {
        let t = self.mpv.as_ref().map(|m| m.time_pos()).unwrap_or(0.0);
        let accent = ctx.style().visuals.hyperlink_color;
        let primary = self
            .subs_parsed
            .get(&self.tracked_primary_sid)
            .cloned()
            .unwrap_or_default();
        let secondary = self
            .subs_parsed
            .get(&self.tracked_secondary_sid)
            .cloned()
            .unwrap_or_default();
        let search = self.sub_search.to_lowercase();
        let matches =
            |line: &SubtitleInfo| search.is_empty() || line.text.to_lowercase().contains(&search);

        egui::SidePanel::right("subtitle_list")
            .resizable(true)
            .default_width(380.0)
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    ui.heading("Subtitles");
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.add(
                            egui::TextEdit::singleline(&mut self.sub_search)
                                .hint_text("Search...")
                                .desired_width(160.0),
                        );
                        if ui
                            .button("＋ Anki")
                            .on_hover_text("Mine current line (a)")
                            .clicked()
                        {
                            self.mine_current_line();
                        }
                    });
                });
                if let Some((message, at)) = &self.srs_status {
                    if at.elapsed() < Duration::from_secs(8) || self.srs_busy {
                        ui.label(egui::RichText::new(message).weak());
                    }
                }
                ui.separator();

                let show_secondary = self.tracked_secondary_sid > 0 && !secondary.is_empty();
                let mut render_list = |ui: &mut egui::Ui, title: &str, list: &[SubtitleInfo]| {
                    ui.strong(title);
                    egui::ScrollArea::vertical()
                        .auto_shrink([false, false])
                        .show(ui, |ui| {
                            for line in list.iter() {
                                if !matches(line) {
                                    continue;
                                }
                                let is_current = t >= line.start && t < line.end;
                                let label = format!(
                                    "[{:02}:{:06.3}] {}",
                                    (line.start / 60.0).floor(),
                                    line.start % 60.0,
                                    line.text.replace('\n', " / ")
                                );
                                let mut text = egui::RichText::new(label);
                                if is_current {
                                    text = text.strong().color(accent);
                                }
                                let response = ui.add(egui::Label::new(text).wrap());
                                if is_current {
                                    response.scroll_to_me(Some(egui::Align::Center));
                                }
                                if response.clicked() {
                                    // Memento seeks to line start + sub-delay + epsilon.
                                    let pos = (line.start + SEEK_ERROR).max(0.0);
                                    if let Some(mpv) = &mut self.mpv {
                                        mpv.seek_absolute(pos);
                                    }
                                }
                            }
                            if list.is_empty() {
                                ui.weak("no parsed lines (external subtitle files only)");
                            }
                        });
                    ui.separator();
                };

                if show_secondary {
                    ui.columns(2, |columns| {
                        render_list(&mut columns[0], "Primary", &primary);
                        render_list(&mut columns[1], "Secondary", &secondary);
                    });
                } else {
                    render_list(ui, "Primary", &primary);
                }
            });
    }

    /// Drain fresh channel snapshots from the background fetch thread.
    fn drain_channels(&mut self) {
        let Some(rx) = &self.channels_rx else {
            return;
        };
        while let Ok(snapshot) = rx.try_recv() {
            self.channels = Some(snapshot);
        }
    }

    /// POST a channel command to the LiveLink server from a worker thread.
    /// Errors surface in the channel panel; they are not fatal. Blocking
    /// reqwest must not run on the eframe main thread (tokio runtime
    /// context), so the result comes back over `post_rx` and is drained in
    /// `update`.
    fn post_channel_command(&mut self, path: &str, body: &serde_json::Value) {
        let Some(server) = self.server_url.clone() else {
            self.channels_error = Some("no server configured".to_string());
            return;
        };
        // The orchestrator API is mounted at the root (see create_router):
        // /channel/next, /channel/prev, /channel/play.
        let url = format!("{}/channel/{}", server, path);
        let body = body.clone();
        let tx = self.post_tx.clone();
        std::thread::spawn(move || {
            let result = (|| {
                let client = reqwest::blocking::Client::builder()
                    .timeout(std::time::Duration::from_secs(3))
                    .build()
                    .map_err(|e| format!("http client: {e}"))?;
                let resp = client
                    .post(&url)
                    .json(&body)
                    .send()
                    .map_err(|e| format!("server unreachable: {e}"))?;
                if resp.status().is_success() {
                    Ok(())
                } else {
                    Err(format!("server: {}", resp.status()))
                }
            })();
            let _ = tx.send(result);
        });
    }

    /// Poll the server for this screen's channels in the background; sends
    /// snapshots into `tx` every few seconds until the app goes away.
    fn spawn_channel_fetch(
        server_url: String,
        screen: u32,
        tx: std::sync::mpsc::Sender<ChannelsSnapshot>,
    ) {
        std::thread::spawn(move || {
            let client = match reqwest::blocking::Client::builder()
                .timeout(std::time::Duration::from_secs(3))
                .build()
            {
                Ok(c) => c,
                Err(_) => return,
            };
            loop {
                if let Ok(resp) = client
                    .get(format!("{}/channels/{}", server_url, screen))
                    .send()
                {
                    if resp.status().is_success() {
                        if let Ok(snapshot) = resp.json::<ChannelsSnapshot>() {
                            if tx.send(snapshot).is_err() {
                                return; // app closed
                            }
                        }
                    }
                }
                std::thread::sleep(std::time::Duration::from_secs(4));
            }
        });
    }

    /// Consume events from the transcription monitor: status line, the
    /// growing subtitle file (written to a temp path, sub-add'ed once,
    /// sub-reloaded afterwards), and completion.
    fn drain_ws(&mut self) {
        let Some(rx) = &self.ws_rx else {
            return;
        };
        while let Ok(event) = rx.try_recv() {
            use super::whisper_subs::WsEvent;
            match event {
                WsEvent::Status(line) => self.ws_task_status = Some(line),
                WsEvent::Srt(text) => {
                    let path = self.ws_live_sub_path.clone().unwrap_or_else(|| {
                        std::env::temp_dir()
                            .join(format!("livelink-ws-live-{}.srt", std::process::id()))
                    });
                    if std::fs::write(&path, &text).is_ok() {
                        let path_str = path.to_string_lossy().to_string();
                        if let Some(mpv) = &mut self.mpv {
                            if self.ws_live_sub_added {
                                mpv.sub_reload();
                            } else {
                                mpv.sub_add(&path_str);
                                self.subtitles.push(path_str);
                                self.ws_live_sub_added = true;
                            }
                        }
                        self.ws_live_sub_path = Some(path);
                    }
                }
                WsEvent::Completed => {
                    self.ws_task_status = Some("completed".to_string());
                }
                WsEvent::Failed(err) => {
                    self.ws_error = Some(format!("transcription failed: {err}"));
                    self.ws_task_status = None;
                }
            }
        }
    }

    /// Kick off transcription of the currently loaded media on the
    /// configured whisper-subs server, then stream the growing subtitles
    /// into the player.
    fn ws_transcribe_current(&mut self) {
        let Some(source) = self.playlist.get(self.index).cloned() else {
            self.ws_error = Some("nothing is loaded".to_string());
            return;
        };
        // Engine/VAD/language come from the transcript config so the F1
        // panel and the automatic worker submit identical pipelines.
        // The file is read here (cheap, synchronous) and only the network
        // call is handed to the worker.
        let transcript_cfg = std::fs::read_to_string(self.config_dir.join("player.json"))
            .ok()
            .and_then(|c| {
                let value: serde_json::Value = serde_json::from_str(&c).ok()?;
                Some((
                    value["transcript"]["engine"]
                        .as_str()
                        .unwrap_or("whisperx")
                        .to_string(),
                    value["transcript"]["language"].as_str().map(str::to_string),
                    value["transcript"]["vad"].as_bool().unwrap_or(true),
                    value["transcript"]["diarization"]
                        .as_bool()
                        .unwrap_or(false),
                ))
            });
        let (engine, language, vad, diarization) =
            transcript_cfg.unwrap_or_else(|| ("whisperx".to_string(), None, true, false));
        self.ws_task_status = Some("submitting…".to_string());
        self.ws_send(super::whisper_subs::WsRequest::Transcribe {
            source,
            engine,
            language,
            vad,
            diarization,
        });
    }

    /// The WhisperSubs panel: server browse (library, channels, live,
    /// the subtitle directory) plus transcribe-current with streaming
    /// subtitles.
    fn paint_whisper_subs(&mut self, ctx: &egui::Context) {
        egui::SidePanel::left("whisper_subs")
            .resizable(true)
            .default_width(340.0)
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    ui.heading("WhisperSubs");
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui.button("↻").on_hover_text("Reload section").clicked() {
                            self.ws_reload_section();
                        }
                    });
                });
                ui.separator();

                if self.settings.whisper_subs_url.trim().is_empty() {
                    ui.weak("configure the server URL in settings");
                    return;
                }
                if let Some(err) = &self.ws_error {
                    ui.colored_label(ui.visuals().error_fg_color, err);
                    ui.separator();
                }

                ui.horizontal(|ui| {
                    for (i, label) in ["Library", "Channels", "Live", "Subs"]
                        .into_iter()
                        .enumerate()
                    {
                        if ui
                            .selectable_label(self.ws_section == i as u8, label)
                            .clicked()
                        {
                            self.ws_section = i as u8;
                            self.ws_channel = None;
                        }
                    }
                });
                ui.separator();

                if let Some(status) = &self.ws_task_status.clone() {
                    ui.weak(format!("task: {status}"));
                    ui.separator();
                }

                // Every fetch runs on the worker thread; paint only reads
                // the caches the replies fill.
                match self.ws_section {
                    0 => self.paint_ws_library(ui),
                    1 => self.paint_ws_channels(ui),
                    2 => self.paint_ws_live(ui),
                    _ => self.paint_ws_subs(ui),
                }
            });
    }

    /// Re-fetch a section list on demand (the reload button).
    fn ws_reload_section(&mut self) {
        self.ws_error = None;
        let section = self.ws_section;
        // Drop the old data first so the panel shows its empty state while
        // the worker answers, which is honest about what the UI knows.
        match section {
            0 => self.ws_library = None,
            1 => match self.ws_channel {
                Some(_) => self.ws_channel_videos = None,
                None => self.ws_channels = None,
            },
            2 => self.ws_live = None,
            _ => self.ws_subs = None,
        }
        if let Some(flag) = self.ws_requested.get_mut(section as usize) {
            *flag = false;
        }
        self.ws_request_section(section);
    }

    fn paint_ws_library(&mut self, ui: &mut egui::Ui) {
        if self.ws_library.is_none() && self.ws_request_section(0) {
            ui.weak("loading library…");
            return;
        }
        ui.horizontal(|ui| {
            if ui
                .button("Transcribe current")
                .on_hover_text("Send the loaded media to the server and stream its subtitles")
                .clicked()
            {
                self.ws_transcribe_current();
            }
        });
        ui.separator();
        let items = self.ws_library.clone().unwrap_or_default();
        egui::ScrollArea::vertical()
            .auto_shrink([false, false])
            .show(ui, |ui| {
                for item in &items {
                    let title = item["title"].as_str().unwrap_or("untitled");
                    let channel = item["channel"].as_str().unwrap_or_default();
                    let media = item["urls"]["media"]
                        .as_array()
                        .map(|a| !a.is_empty())
                        .unwrap_or(false);
                    let srt = item["urls"]["srt"].as_str().unwrap_or_default();
                    let source = item["source_url"].as_str().unwrap_or_default();
                    let playable = (media && !srt.is_empty()) || !source.is_empty();
                    let response = ui.add(egui::Label::new(format!("{title}\n{channel}")).wrap());
                    if playable && response.clicked() {
                        // Pure string work: the panel no longer builds HTTP
                        // requests, but links handed to mpv still need the
                        // server's base URL.
                        let base = self.settings.whisper_subs_url.clone();
                        // Play in this window: media URL via the server, with
                        // its SRT attached; otherwise fall back to the source.
                        if let Some(first) =
                            item["urls"]["media"].as_array().and_then(|a| a.first())
                        {
                            let url = super::whisper_subs::resolve(
                                &base,
                                first["url"].as_str().unwrap_or_default(),
                            );
                            let sub = super::whisper_subs::resolve(&base, srt);
                            // Local playlist files expand so the window's own
                            // next/prev walks the entries; URIs and files pass
                            // through unchanged.
                            self.playlist = super::sources::expand_source(&url);
                            self.index = 0;
                            self.subtitles = vec![sub];
                            self.load_current();
                            self.ws_open = false;
                        } else if !source.is_empty() {
                            self.playlist = vec![source.to_string()];
                            self.index = 0;
                            self.subtitles.clear();
                            self.load_current();
                            self.ws_open = false;
                        }
                    }
                    ui.separator();
                }
                if items.is_empty() {
                    ui.weak("no transcriptions on the server");
                }
            });
    }

    fn paint_ws_channels(&mut self, ui: &mut egui::Ui) {
        if let Some(name) = self.ws_channel.clone() {
            ui.horizontal(|ui| {
                if ui.button("←").clicked() {
                    self.ws_channel = None;
                    self.ws_channel_videos = None;
                    self.ws_videos_requested = None;
                }
                ui.label(&name);
            });
            ui.separator();
            if self.ws_channel_videos.is_none() {
                if self.ws_videos_requested.as_deref() != Some(name.as_str()) {
                    self.ws_videos_requested = Some(name.clone());
                    self.ws_send(super::whisper_subs::WsRequest::Channels {
                        channel: Some(name),
                    });
                }
                ui.weak("loading videos…");
                return;
            }
            let items = self.ws_channel_videos.clone().unwrap_or_default();
            egui::ScrollArea::vertical()
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    for v in &items {
                        let title = v["title"].as_str().unwrap_or("untitled");
                        let transcribed = v["transcribed"].as_bool().unwrap_or(false);
                        let source = v["source_url"].as_str().unwrap_or_default();
                        let response = ui.add(
                            egui::Label::new(format!(
                                "{title}\n{}",
                                if transcribed {
                                    "transcribed"
                                } else {
                                    "not transcribed"
                                }
                            ))
                            .wrap(),
                        );
                        if response.clicked() && !source.is_empty() {
                            self.playlist = vec![source.to_string()];
                            self.index = 0;
                            self.subtitles.clear();
                            self.load_current();
                            self.ws_open = false;
                        }
                        ui.separator();
                    }
                    if items.is_empty() {
                        ui.weak("no videos listed for this channel");
                    }
                });
            return;
        }
        if self.ws_channels.is_none() && self.ws_request_section(1) {
            ui.weak("loading channels…");
            return;
        }
        let items = self.ws_channels.clone().unwrap_or_default();
        egui::ScrollArea::vertical()
            .auto_shrink([false, false])
            .show(ui, |ui| {
                for c in &items {
                    let name = c["name"].as_str().unwrap_or("?");
                    let transcribed = c["transcribed"].as_i64().unwrap_or(0);
                    if ui
                        .add(egui::Label::new(format!("{name} ({transcribed})")).wrap())
                        .clicked()
                    {
                        self.ws_channel = Some(name.to_string());
                        self.ws_channel_videos = None;
                        self.ws_videos_requested = None;
                    }
                    ui.separator();
                }
                if items.is_empty() {
                    ui.weak("no channels on the server");
                }
            });
    }

    fn paint_ws_live(&mut self, ui: &mut egui::Ui) {
        if self.ws_live.is_none() && self.ws_request_section(2) {
            ui.weak("loading live tasks…");
            return;
        }
        let items = self.ws_live.clone().unwrap_or_default();
        egui::ScrollArea::vertical()
            .auto_shrink([false, false])
            .show(ui, |ui| {
                for t in &items {
                    let source = t["source"].as_str().unwrap_or("?");
                    let status = t["status"].as_str().unwrap_or_default();
                    let model = t["model_name"].as_str().unwrap_or_default();
                    ui.add(egui::Label::new(format!("{source}\n{status} · {model}")).wrap());
                    ui.separator();
                }
                if items.is_empty() {
                    ui.weak("no live or running transcription tasks");
                }
            });
    }

    fn paint_ws_subs(&mut self, ui: &mut egui::Ui) {
        if self.ws_subs.is_none() && self.ws_request_section(3) {
            ui.weak("loading subtitles…");
            return;
        }
        let items = self.ws_subs.clone().unwrap_or_default();
        egui::ScrollArea::vertical()
            .auto_shrink([false, false])
            .show(ui, |ui| {
                for s in &items {
                    let name = s["filename"].as_str().unwrap_or("?");
                    let created = s["created"].as_str().unwrap_or_default();
                    let path = s["path"].as_str().unwrap_or_default().to_string();
                    let response = ui.add(egui::Label::new(format!("{name}\n{created}")).wrap());
                    if response.clicked() && !path.is_empty() {
                        self.ws_send(super::whisper_subs::WsRequest::Subtitle { path });
                    }
                    ui.separator();
                }
                if items.is_empty() {
                    ui.weak("no subtitle files on the server");
                }
            });
    }

    /// The channel panel: current channel, queue with click-to-switch, and
    /// move-to-screen buttons — the TV remote.
    fn paint_channels(&mut self, ctx: &egui::Context) {
        egui::SidePanel::left("channels")
            .resizable(true)
            .default_width(320.0)
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    ui.heading("Channels");
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui.button("≫").on_hover_text("Next channel (n)").clicked() {
                            self.post_channel_command(
                                "next",
                                &serde_json::json!({ "screen": self.screen }),
                            );
                        }
                        if ui
                            .button("≪")
                            .on_hover_text("Previous channel (b)")
                            .clicked()
                        {
                            self.post_channel_command(
                                "prev",
                                &serde_json::json!({ "screen": self.screen }),
                            );
                        }
                    });
                });
                ui.separator();

                if self.server_url.is_none() {
                    ui.weak("channel surfing needs the LiveLink server (start livelink)");
                    return;
                }
                if let Some(err) = &self.channels_error {
                    ui.weak(format!("server: {err}"));
                    ui.separator();
                }

                let snapshot = self.channels.clone();
                let Some(snapshot) = snapshot else {
                    ui.weak("loading channels...");
                    return;
                };

                if let Some(current) = &snapshot.current {
                    ui.label(egui::RichText::new(format!("now: {}", current.label())).strong());
                } else {
                    ui.weak("idle");
                }
                ui.separator();

                let other_screens: Vec<u32> = self
                    .screens
                    .iter()
                    .copied()
                    .filter(|s| *s != self.screen)
                    .collect();
                if !other_screens.is_empty() {
                    ui.horizontal(|ui| {
                        ui.label("move to:");
                        for target in other_screens {
                            if ui.button(format!("screen {target}")).clicked() {
                                self.post_channel_command(
                                    "move",
                                    &serde_json::json!({
                                        "from": self.screen,
                                        "to": target,
                                    }),
                                );
                            }
                        }
                    });
                    ui.separator();
                }

                let current_url = snapshot.current.as_ref().map(|c| c.url.clone());
                egui::ScrollArea::vertical()
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        for entry in &snapshot.queue {
                            let is_current = current_url.as_deref() == Some(entry.url.as_str());
                            let mut text = egui::RichText::new(entry.label());
                            if is_current {
                                text = text.strong().color(ui.visuals().hyperlink_color);
                            }
                            let response = ui.add(egui::Label::new(text).wrap());
                            if response.clicked() {
                                self.post_channel_command(
                                    "play",
                                    &serde_json::json!({
                                        "screen": self.screen,
                                        "url": entry.url,
                                    }),
                                );
                            }
                        }
                        if snapshot.queue.is_empty() {
                            ui.weak("queue empty");
                        }
                    });
            });
    }

    /// Ensure the whisper worker thread exists, then hand it one request. The
    /// worker is spawned lazily (first panel use) so a player that never
    /// opens the F1 panel pays nothing for it.
    fn ws_send(&mut self, request: super::whisper_subs::WsRequest) {
        let url = self.settings.whisper_subs_url.clone();
        let key = self.settings.whisper_subs_key.clone();
        if self.ws_req_tx.is_none() {
            let (req_tx, req_rx) = std::sync::mpsc::channel();
            let (reply_tx, reply_rx) = std::sync::mpsc::channel();
            super::whisper_subs::spawn_worker(url, key, req_rx, reply_tx);
            self.ws_req_tx = Some(req_tx);
            self.ws_reply_rx = Some(reply_rx);
        }
        if let Some(tx) = &self.ws_req_tx {
            if tx.send(request).is_err() {
                // The worker is gone; drop it so the next request restarts it.
                self.ws_req_tx = None;
                self.ws_reply_rx = None;
            }
        }
    }

    /// Ask for a section list once, on first view, without repeating the
    /// request while the worker is answering. Returns true when a request
    /// was actually sent (so callers can show "loading" instead of nothing).
    fn ws_request_section(&mut self, section: u8) -> bool {
        let index = section as usize;
        if self.ws_requested.get(index).copied().unwrap_or(false) {
            return false;
        }
        let request = match section {
            0 => super::whisper_subs::WsRequest::Library,
            1 => super::whisper_subs::WsRequest::Channels {
                channel: self.ws_channel.clone(),
            },
            2 => super::whisper_subs::WsRequest::Live,
            _ => super::whisper_subs::WsRequest::Subs,
        };
        self.ws_send(request);
        if let Some(flag) = self.ws_requested.get_mut(index) {
            *flag = true;
        }
        true
    }

    /// Apply one worker reply. Runs on the UI thread, never touching the
    /// network: fetch results fill the panel's caches and the subtitle /
    /// transcription jobs are completed here.
    fn ws_apply_reply(&mut self, reply: super::whisper_subs::WsReply) {
        use super::whisper_subs::WsReply;
        match reply {
            WsReply::Library { result } => match result {
                Ok(items) => self.ws_library = Some(items),
                Err(e) => self.ws_error = Some(e),
            },
            WsReply::Channels {
                channel: Some(name),
                result,
            } => match result {
                // Channel-scoped reply only fills the videos cache while
                // that channel is still selected.
                Ok(items) if self.ws_channel.as_deref() == Some(name.as_str()) => {
                    self.ws_channel_videos = Some(items);
                }
                Ok(_) => {}
                Err(e) => self.ws_error = Some(e),
            },
            WsReply::Channels {
                channel: None,
                result,
            } => match result {
                Ok(items) => self.ws_channels = Some(items),
                Err(e) => self.ws_error = Some(e),
            },
            WsReply::Live(result) => match result {
                Ok(items) => self.ws_live = Some(items),
                Err(e) => self.ws_error = Some(e),
            },
            WsReply::Subs(result) => match result {
                Ok(items) => self.ws_subs = Some(items),
                Err(e) => self.ws_error = Some(e),
            },
            WsReply::Subtitle {
                path: _,
                local,
                error,
            } => {
                if let Some(e) = error {
                    self.ws_error = Some(e);
                } else if let Some(local) = local {
                    if let Some(mpv) = &mut self.mpv {
                        mpv.sub_add(&local);
                        self.subtitles.push(local);
                    }
                }
            }
            WsReply::Transcribe { result } => match result {
                Ok((task_id, rx)) => {
                    self.ws_rx = Some(rx);
                    self.ws_task_status = Some(format!("queued · {task_id}"));
                    self.ws_error = None;
                }
                Err(e) => self.ws_error = Some(e),
            },
        }
    }

    /// Drain every pending worker reply. Called from `update`, not from a
    /// paint function, so the UI thread never blocks on the network.
    fn ws_drain_replies(&mut self) {
        let Some(rx) = self.ws_reply_rx.take() else {
            return;
        };
        while let Ok(reply) = rx.try_recv() {
            self.ws_apply_reply(reply);
        }
        self.ws_reply_rx = Some(rx);
    }

    /// Open the native local-video library. The library replaces the video
    /// surface in the same window; selecting a video returns to playback.
    fn open_video_browser(&mut self) {
        if self.browser_open {
            return;
        }
        // The browser is a full screen, so pause hidden playback and remember
        // whether it should resume when the user returns without selecting a
        // different video.
        self.save_local_progress(true);
        self.browser_was_playing = self
            .mpv
            .as_ref()
            .map(|mpv| mpv.playing && !mpv.paused)
            .unwrap_or(false);
        if self.browser_was_playing {
            if let Some(mpv) = &mut self.mpv {
                mpv.set_paused(true);
            }
        }
        self.browser_open = true;
    }

    /// Close the library and resume the video that was playing behind it.
    fn close_video_browser(&mut self) {
        self.browser_open = false;
        if self.browser_was_playing {
            if let Some(mpv) = &mut self.mpv {
                mpv.set_paused(false);
            }
        }
        self.browser_was_playing = false;
    }

    /// Load a video chosen in the local library. Sidecar subtitles discovered
    /// by the browser are attached automatically, and the subtitle list opens
    /// on the right to provide the familiar Animebook-style reading rail.
    fn play_browser_video(&mut self, video: super::browser::VideoEntry) {
        if !video.path.is_file() {
            tracing::warn!(path = %video.path.display(), "selected library file is unavailable");
            return;
        }
        self.playlist = vec![video.path.to_string_lossy().into_owned()];
        self.index = 0;
        self.subtitles = video
            .subtitles
            .iter()
            .map(|path| path.to_string_lossy().into_owned())
            .collect();
        self.server_driven = false;
        self.browser_was_playing = false;
        self.browser_open = false;
        self.from_library = true;
        self.sub_list_open = !self.subtitles.is_empty();
        self.load_current();
    }

    /// Paint the local-video library and apply the action it requests.
    fn paint_video_browser(&mut self, ctx: &egui::Context) {
        match self.browser.show(ctx) {
            super::browser::BrowserAction::None => {}
            super::browser::BrowserAction::Close => self.close_video_browser(),
            super::browser::BrowserAction::Play(video) => self.play_browser_video(video),
            super::browser::BrowserAction::OpenPath(path) => {
                if let Err(error) = super::external::open_path(&path) {
                    tracing::warn!(error = %error, path = %path.display(), "failed to open library path");
                }
            }
            super::browser::BrowserAction::OpenUrl(url) => {
                if let Err(error) = super::external::open_url(&url) {
                    tracing::warn!(error = %error, url, "failed to open episode search");
                }
            }
        }
    }

    fn load_current(&mut self) {
        self.save_local_progress(true);
        let Some(source) = self.playlist.get(self.index).cloned() else {
            return;
        };
        let source_path = PathBuf::from(&source);
        self.pending_resume = if source_path.is_file() {
            self.browser.resume_position(&source_path)
        } else {
            None
        };
        // Torrents and magnets need a streaming helper; resolve on a worker
        // thread so the UI never blocks, then load whatever URL it prints.
        if matches!(
            super::sources::detect(&source),
            super::sources::SourceKind::Uri
        ) && (source.starts_with("magnet:") || source.ends_with(".torrent"))
        {
            let config = super::sources::TorrentConfig {
                helper: self.settings.torrent_helper.clone(),
                timeout_secs: 120,
            };
            let (tx, rx) = std::sync::mpsc::channel();
            self.torrent_rx = Some(rx);
            self.torrent_busy = true;
            std::thread::spawn(move || {
                let _ = tx.send(config.resolve(&source));
            });
            return;
        }
        self.current_source = source;
        if let Some(mpv) = &mut self.mpv {
            mpv.load(&self.current_source);
        }
        // Reset the decode check for the new media: give mpv ~2s to report
        // a decoded frame before judging the file.
        self.media_started_at = Some(Instant::now());
        self.media_check_done = false;
        self.video_warning = None;
    }

    /// After ~2s of playback, check whether mpv actually decoded anything.
    /// A file that advertises a video track but yields no `video-format` /
    /// width/height means the container or codec parameters are broken —
    /// say so where the user can see it instead of showing a black window.
    fn check_video_decode(&mut self) {
        if self.media_check_done {
            return;
        }
        let Some(started) = self.media_started_at else {
            return;
        };
        if started.elapsed() < Duration::from_secs(2) {
            return;
        }
        self.media_check_done = true;
        let Some(mpv) = &mut self.mpv else {
            return;
        };
        if !mpv.playing {
            return; // stopped or idle: nothing to judge
        }
        let state = mpv.video_state();
        if crate::services::libmpv::missing_video_decode(&state) {
            let message = format!(
                "mpv reports a video stream but cannot decode it \
                 (missing codec parameters — the file may be corrupt). \
                 Try: ffmpeg -i '{}' -c copy fixed.mkv",
                self.current_source
            );
            tracing::warn!(
                source = %self.current_source,
                has_video_track = state.has_video_track,
                "container reports video stream but mpv cannot decode (missing codec parameters)"
            );
            self.video_warning = Some(message);
        } else if state.has_video_track {
            // Positive confirmation for diagnostics: mpv has video and is
            // reporting a decoded frame, so a remaining black window is in
            // the GL path (texture/FBO), not the decode path.
            tracing::info!(
                source = %self.current_source,
                format = %state.format,
                width = state.width,
                height = state.height,
                "media decoded: mpv is producing video frames"
            );
        }
    }

    /// Poll the torrent helper result; load its stream URL on success.
    fn drain_torrent(&mut self) {
        let Some(rx) = &self.torrent_rx else {
            return;
        };
        if let Ok(result) = rx.try_recv() {
            self.torrent_rx = None;
            self.torrent_busy = false;
            match result {
                Ok(url) => {
                    tracing::info!(url = %url, "torrent helper resolved stream");
                    self.current_source = url.clone();
                    if let Some(mpv) = &mut self.mpv {
                        mpv.load(&url);
                    }
                }
                Err(e) => {
                    tracing::warn!(error = %e, "torrent playback unavailable");
                    self.srs_status = Some((e, std::time::Instant::now()));
                }
            }
        }
    }

    /// What to do when the loaded media ends or fails: a server-driven window
    /// asks the orchestrator for the next channel (it decides queue rules,
    /// watched marking, and history); a local playlist advances itself.
    fn handle_media_end(&mut self) {
        tracing::info!("media end; advancing");
        self.navigate(1);
    }

    /// Playlist/channel navigation shared by the overlay buttons and the
    /// control-port next/prev commands: server-driven windows navigate the
    /// orchestrator queue, local playlists advance themselves.
    fn navigate(&mut self, dir: i32) {
        if end_action(self.server_driven, self.server_url.is_some()) == EndAction::NotifyServer {
            let command = if dir > 0 { "next" } else { "prev" };
            self.post_channel_command(command, &serde_json::json!({ "screen": self.screen }));
        } else {
            self.advance(dir);
        }
    }

    fn advance(&mut self, dir: i32) {
        if self.playlist.is_empty() {
            return;
        }
        let mut idx = self.index as i64 + dir as i64;
        if idx < 0 {
            idx = 0;
        }
        if idx as usize >= self.playlist.len() {
            if self.settings.loop_playlist {
                idx = 0;
            } else {
                if let Some(mpv) = &mut self.mpv {
                    mpv.stop();
                }
                return;
            }
        }
        self.index = idx as usize;
        self.load_current();
    }

    /// (position_seconds, duration_seconds) of the loaded media, (0, 0) when
    /// no player exists. The media clock is what lets anything outside this
    /// window line up its own timing with playback.
    fn clock(&mut self) -> (f64, f64) {
        match &mut self.mpv {
            Some(mpv) => (mpv.time_pos(), mpv.duration()),
            None => (0.0, 0.0),
        }
    }

    /// Persist local-video playback progress at a bounded interval.
    fn save_local_progress(&mut self, force: bool) {
        if !force && self.last_progress_save.elapsed() < Duration::from_secs(2) {
            return;
        }
        if self.current_source.is_empty() {
            return;
        }
        let path = PathBuf::from(&self.current_source);
        if !path.is_file() {
            return;
        }
        let title = path
            .file_stem()
            .and_then(|name| name.to_str())
            .unwrap_or("Untitled")
            .to_string();
        let (position, duration) = self.clock();
        if duration <= 0.0 || position <= 0.0 {
            return;
        }
        self.browser
            .update_progress(&path, &title, position, duration);
        self.last_progress_save = Instant::now();
    }

    /// Mark current local episode watched after playback reaches EOF.
    fn mark_current_watched(&mut self) {
        if self.current_source.is_empty() {
            return;
        }
        let path = PathBuf::from(&self.current_source);
        if !path.is_file() {
            return;
        }
        let title = path
            .file_stem()
            .and_then(|name| name.to_str())
            .unwrap_or("Untitled")
            .to_string();
        let (_, duration) = self.clock();
        self.browser.mark_watched(&path, &title, duration);
    }

    /// Answer every `get-*` query the control listener forwarded.
    ///
    /// This is the reason the audio/video offset can exist at all: a query
    /// like `get-position` is how anything outside this window learns the
    /// media clock. Answered here rather than in the listener because this is
    /// the only thread that owns the player state.
    fn answer_queries(&mut self) {
        for (cmd, reply_tx) in self.query_hub.take() {
            let answer = match cmd.as_str() {
                "get-position" => {
                    let (position, duration) = self.clock();
                    serde_json::json!({ "position": position, "duration": duration })
                }
                "get-status" => {
                    let (position, duration) = self.clock();
                    serde_json::json!({
                        "playing": self.mpv.as_ref().map(|m| m.playing).unwrap_or(false),
                        "paused": self.mpv.as_ref().map(|m| m.paused).unwrap_or(false),
                        "volume": self.settings.volume,
                        "speed": self.mpv.as_ref().map(|m| m.speed()).unwrap_or(1.0),
                        "muted": self.mpv.as_ref().map(|m| m.muted()).unwrap_or(false),
                        "index": self.index,
                        "playlist_len": self.playlist.len(),
                        "position": position,
                        "duration": duration,
                        "now_playing": self.playlist.get(self.index).cloned(),
                    })
                }
                // Unknown query: empty object, never a dropped connection.
                other => {
                    tracing::warn!(cmd = %other, "unknown control query");
                    serde_json::json!({})
                }
            };
            let _ = reply_tx.send(answer.to_string());
        }
    }

    fn drain_commands(&mut self, ctx: &egui::Context) {
        self.drain_torrent();
        while let Ok(cmd) = self.cmd_rx.try_recv() {
            match cmd.cmd.as_str() {
                "play" => {
                    if let Some(url) = cmd.url {
                        tracing::info!(url = %url, "window play command");
                        self.browser_was_playing = false;
                        self.browser_open = false;
                        self.from_library = false;
                        self.playlist = vec![url];
                        self.index = 0;
                        // The server drives this window now: media ends go
                        // back to it as channel-next, not local advances.
                        self.server_driven = true;
                        self.load_current();
                    }
                }
                "stop" => {
                    // A server-driven window receives transition stops after
                    // end-of-file (the server stops the old stream before
                    // starting the next); applying them would flash the idle
                    // screen between channels. Only stop real, playing media.
                    let playing = self.mpv.as_ref().map(|m| m.playing).unwrap_or(false);
                    if apply_stop(self.server_driven, playing) {
                        if let Some(mpv) = &mut self.mpv {
                            mpv.stop();
                        }
                    }
                }
                "pause" => {
                    if let Some(mpv) = &mut self.mpv {
                        let value = cmd.value.map(|v| v != 0.0).unwrap_or(!mpv.paused);
                        mpv.set_paused(value);
                    }
                }
                "volume" => {
                    if let Some(mpv) = &mut self.mpv {
                        let v = cmd.value.unwrap_or(100.0).clamp(0.0, 130.0) as i64;
                        mpv.set_volume(v);
                        self.settings.volume = v;
                    }
                }
                "seek" => {
                    if let Some(mpv) = &mut self.mpv {
                        mpv.seek_relative(cmd.value.unwrap_or(10.0));
                    }
                }
                "speed" => {
                    if let Some(mpv) = &mut self.mpv {
                        mpv.set_speed(cmd.value.unwrap_or(1.0).clamp(0.25, 4.0));
                    }
                }
                "mute" => {
                    if let Some(mpv) = &mut self.mpv {
                        let value = cmd.value.map(|v| v != 0.0).unwrap_or(!mpv.muted());
                        mpv.set_mute(value);
                    }
                }
                "sub" => {
                    if let Some(mpv) = &mut self.mpv {
                        mpv.set_sub_track(cmd.value.unwrap_or(0.0) as i64);
                    }
                }
                "sub-pos" => {
                    if let Some(mpv) = &mut self.mpv {
                        mpv.set_sub_pos(cmd.value.unwrap_or(100.0) as i64);
                    }
                }
                "sub-add" => {
                    if let (Some(mpv), Some(url)) = (&mut self.mpv, cmd.url) {
                        mpv.sub_add(&url);
                        self.subtitles.push(url);
                    }
                }
                "mine" => self.mine_current_line(),
                "sub-delay" => self.set_delay(false, cmd.value.unwrap_or(0.0)),
                "sub-delay-by" => self.nudge_delay(false, cmd.value.unwrap_or(0.0)),
                "sub-delay-reset" => self.reset_delay(false),
                "sec-sub-delay" => self.set_delay(true, cmd.value.unwrap_or(0.0)),
                "sec-sub-delay-by" => self.nudge_delay(true, cmd.value.unwrap_or(0.0)),
                "sec-sub-delay-reset" => self.reset_delay(true),
                "sub-mode" => {
                    if let Some(name) = cmd.text.as_deref() {
                        self.set_sub_mode(name);
                    } else {
                        tracing::warn!(command = %cmd.cmd, "sub-mode needs a text argument");
                    }
                }
                "sub-mode-cycle" => self.cycle_sub_mode(),
                "sub-toggle-secondary" => self.toggle_secondary(),
                "next" => self.navigate(1),
                "prev" => self.navigate(-1),
                "reload" => {
                    self.settings = PlayerUiSettings::load(&self.config_dir);
                    self.apply_viewport_settings(ctx);
                    self.theme_applied = false;
                }
                "quit" => ctx.send_viewport_cmd(egui::ViewportCommand::Close),
                other => tracing::warn!(command = %other, "unknown player command"),
            }
        }
    }

    fn handle_events(&mut self) {
        let events = if let Some(mpv) = &mut self.mpv {
            mpv.poll_events()
        } else {
            Vec::new()
        };
        for ev in events {
            tracing::debug!(?ev, "player event");
            match ev {
                PlayerEvent::Loaded => {
                    if let Some(position) = self.pending_resume.take() {
                        if let Some(mpv) = &mut self.mpv {
                            mpv.seek_absolute(position);
                        }
                        tracing::info!(position, "resumed local episode");
                    }
                    let subs = self.subtitles.clone();
                    if !subs.is_empty() {
                        if let Some(mpv) = &mut self.mpv {
                            for sub in &subs {
                                mpv.sub_add(sub);
                            }
                        }
                    }
                    // New media: drop session delay overrides (ephemeral) and
                    // re-assert mode visibility, which mpv resets per file.
                    self.delay_primary_ephemeral = None;
                    self.delay_secondary_ephemeral = None;
                    self.apply_subtitle_state();
                }
                PlayerEvent::Eof => {
                    self.mark_current_watched();
                    self.handle_media_end();
                }
                PlayerEvent::Stopped => {}
                PlayerEvent::Failed => {
                    tracing::warn!(
                        screen = self.screen,
                        url = self
                            .playlist
                            .get(self.index)
                            .map(|s| s.as_str())
                            .unwrap_or(""),
                        "playback failed, advancing"
                    );
                    self.handle_media_end();
                }
            }
        }
    }

    fn render_mpv(&mut self, frame: &mut eframe::Frame) {
        if let Some(mpv) = &mut self.mpv {
            mpv.register_texture(frame);
            mpv.render();
        }
    }

    fn pointer_recently_moved(&mut self, ctx: &egui::Context) -> bool {
        // Any pointer activity counts: movement (velocity covers drags even
        // when the pointer sits still mid-press) or a button press. Slow
        // drifts produce velocity squares of ~0, so also treat a fresh
        // press/release as activity — otherwise controls never come back
        // after the pointer stops.
        let (moved, clicked) = ctx.input(|i| {
            (
                i.pointer.velocity().length_sq() > 0.0,
                i.pointer.any_pressed() || i.pointer.any_released(),
            )
        });
        if moved || clicked {
            self.last_pointer_move = Some(Instant::now());
        }
        // Never shown? Show them once for OVERLAY_HIDE_AFTER so a freshly
        // opened window is usable before the user wiggles the mouse.
        match self.last_pointer_move {
            Some(t) => t.elapsed() < OVERLAY_HIDE_AFTER,
            None => false,
        }
    }

    fn apply_theme(&mut self, ctx: &egui::Context) {
        ctx.set_pixels_per_point(self.settings.font_scale);
        ctx.set_visuals(self.settings.build_visuals());
        self.theme_applied = true;
    }

    /// Bar spacing tuned for a TV-scale overlay. The default egui spacing
    /// packs a 16-control bar into a clump at tiny sizes; the overlay also
    /// consumes `style.spacing` the moment it is applied, so this runs on
    /// every frame rather than once at startup.
    fn apply_controls_style(&self, ctx: &egui::Context) {
        let mut style = (*ctx.style()).clone();
        let scale = self.settings.font_scale.max(0.25);
        for text_style in [
            egui::TextStyle::Body,
            egui::TextStyle::Button,
            egui::TextStyle::Small,
            egui::TextStyle::Monospace,
        ] {
            if let Some(font) = style.text_styles.get_mut(&text_style) {
                font.size = (font.size * scale).max(14.0);
            }
        }
        // Groups of controls need visible gaps; egui's defaults assume a
        // dense tool UI, not a floating video bar.
        style.spacing.item_spacing = egui::vec2(14.0 * scale, 8.0 * scale);
        style.spacing.button_padding = egui::vec2(10.0 * scale, 6.0 * scale);
        style.spacing.interact_size = egui::vec2(0.0, 34.0 * scale);
        style.spacing.menu_margin = egui::Margin::same(10.0);
        ctx.set_style(style);
    }

    fn apply_viewport_settings(&self, ctx: &egui::Context) {
        ctx.send_viewport_cmd(egui::ViewportCommand::Decorations(
            !self.settings.borderless,
        ));
        ctx.send_viewport_cmd(egui::ViewportCommand::WindowLevel(
            if self.settings.always_on_top {
                egui::WindowLevel::AlwaysOnTop
            } else {
                egui::WindowLevel::Normal
            },
        ));
        ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(self.settings.fullscreen));
    }

    /// Run every hotkey pressed this frame. Each key executes once because
    /// these bindings react to `key_pressed`, not key repeat.
    fn run_hotkeys(&mut self, ctx: &egui::Context) {
        // The browser screen owns Escape/Enter. Let it handle those keys and
        // keep only library and episode-search shortcuts live there.
        let input = ctx.input(|input| input.clone());
        let commands = self.hotkeys.pressed(&input);
        for command in commands {
            if self.browser_open {
                let allowed = matches!(
                    command,
                    HotkeyCommand::App(
                        AppAction::EpisodeSearch
                            | AppAction::EpisodeSearchEditTitle
                            | AppAction::EpisodeSearchEditTitleOnly
                            | AppAction::ToggleBackButton
                            | AppAction::ToggleBrowser
                    )
                );
                if !allowed {
                    continue;
                }
            }
            self.run_hotkey_command(command, ctx);
        }
    }

    fn run_hotkey_command(&mut self, command: HotkeyCommand, ctx: &egui::Context) {
        match command {
            HotkeyCommand::Mpv(command) => {
                if let Some(mpv) = &mut self.mpv {
                    mpv.command_line(&command);
                }
            }
            HotkeyCommand::App(action) => self.run_app_action(action, ctx),
        }
    }

    fn run_app_action(&mut self, action: AppAction, ctx: &egui::Context) {
        use AppAction::*;

        match action {
            TogglePause => {
                if let Some(mpv) = &mut self.mpv {
                    mpv.set_paused(!mpv.paused);
                }
            }
            SeekForward(seconds) => {
                if let Some(mpv) = &mut self.mpv {
                    mpv.seek_relative(f64::from(seconds));
                }
            }
            SeekBackward(seconds) => {
                if let Some(mpv) = &mut self.mpv {
                    mpv.seek_relative(-f64::from(seconds));
                }
            }
            SeekPercent(percent) => {
                if let Some(mpv) = &mut self.mpv {
                    mpv.seek_percent(f64::from(percent));
                }
            }
            SeekStart => {
                if let Some(mpv) = &mut self.mpv {
                    mpv.seek_absolute(0.0);
                }
            }
            SeekEnd => {
                let duration = self.clock().1;
                if duration > 0.0 {
                    if let Some(mpv) = &mut self.mpv {
                        mpv.seek_absolute((duration - 0.1).max(0.0));
                    }
                }
            }
            FrameStep => {
                if let Some(mpv) = &mut self.mpv {
                    mpv.frame_step();
                }
            }
            FrameBackStep => {
                if let Some(mpv) = &mut self.mpv {
                    mpv.frame_back_step();
                }
            }
            PlayNext => self.navigate(1),
            PlayPrevious => self.navigate(-1),
            SpeedUp => self.step_speed(0.05),
            SpeedDown => self.step_speed(-0.05),
            SpeedReset => {
                if let Some(mpv) = &mut self.mpv {
                    mpv.set_speed(1.0);
                }
                self.srs_status = Some(("speed 1.00".to_string(), Instant::now()));
            }
            VolumeUp => self.step_volume(5),
            VolumeDown => self.step_volume(-5),
            ToggleMute => {
                if let Some(mpv) = &mut self.mpv {
                    mpv.set_mute(!mpv.muted());
                }
            }

            ToggleFullscreen => {
                self.settings.fullscreen = !self.settings.fullscreen;
                self.apply_viewport_settings(ctx);
                self.save_settings();
            }
            ToggleControls => {
                self.settings.controls = match self.settings.controls.as_str() {
                    CONTROLS_AUTO => CONTROLS_ALWAYS,
                    CONTROLS_ALWAYS => CONTROLS_NEVER,
                    _ => CONTROLS_AUTO,
                }
                .to_string();
                self.save_settings();
            }
            ToggleUi => {
                self.channels_open = false;
                self.ws_open = false;
                self.reading_open = false;
                self.sub_list_open = false;
                self.settings_open = false;
                self.hotkey_help_open = false;
                self.media_menu = None;
                self.close_video_browser();
            }
            ToggleSettings => self.settings_open = !self.settings_open,
            ToggleHotkeyHelp => self.hotkey_help_open = !self.hotkey_help_open,
            ToggleBrowser => {
                if self.browser_open {
                    self.close_video_browser();
                } else {
                    self.open_video_browser();
                }
            }
            ToggleBackButton => self.back_button_visible = !self.back_button_visible,
            ToggleReadingPanel => self.reading_open = !self.reading_open,
            ToggleWhisperPanel => self.ws_open = !self.ws_open,
            ToggleChannelPanel => self.channels_open = !self.channels_open,
            MineWord => self.mine_selected_word(),
            ToggleWordPopup => self.popup_locked = !self.popup_locked,

            EpisodeSearch => self.open_episode_search(ctx, None),
            EpisodeSearchEditTitle => {
                self.open_episode_search(ctx, Some(super::browser::EpisodeDialogMode::Both))
            }
            EpisodeSearchEditTitleOnly => {
                self.open_episode_search(ctx, Some(super::browser::EpisodeDialogMode::TitleOnly))
            }

            ReplayCurrentSubtitle => {
                if let Some(index) = self.current_line_index() {
                    if let Some(line) = self.subtitle_line_at(index) {
                        if let Some(mpv) = &mut self.mpv {
                            mpv.seek_absolute(line.start);
                        }
                        return;
                    }
                }
                if let Some(mpv) = &mut self.mpv {
                    mpv.command_line("sub-seek 0");
                }
            }
            PreviousSubtitle => self.step_subtitle(-1),
            NextSubtitle => self.step_subtitle(1),
            TogglePrimarySubtitles => self.toggle_primary_lane(),
            ToggleSecondarySubtitles => self.toggle_secondary(),
            ToggleAssOverride => {
                self.settings.sub_ass_override = !self.settings.sub_ass_override;
                self.apply_sub_settings();
                self.save_settings();
            }
            CycleSubtitleMode => self.cycle_sub_mode(),
            CycleSubtitleTrack => {
                if let Some(mpv) = &mut self.mpv {
                    mpv.cycle_sub();
                }
            }
            OpenSubtitleList | OpenSubtitleSelection => {
                self.sub_list_open = true;
                self.refresh_subtitle_lists();
            }
            OpenAudioTracks => self.media_menu = Some(MediaMenuKind::AudioTracks),
            OpenVideoTracks => self.media_menu = Some(MediaMenuKind::VideoTracks),
            OpenChapters => self.media_menu = Some(MediaMenuKind::Chapters),
            OpenPlaylist => self.media_menu = Some(MediaMenuKind::Playlist),
            OpenOptions => self.settings_open = true,
            OpenProperties => self.media_menu = Some(MediaMenuKind::Properties),
            OpenProfiles => self.media_menu = Some(MediaMenuKind::Profiles),
            OpenAudioDevices => self.media_menu = Some(MediaMenuKind::AudioDevices),

            SubtitlePositionUp => {
                self.settings.sub_pos = (self.settings.sub_pos + 1).clamp(0, 100);
                self.apply_sub_settings();
                self.save_settings();
            }
            SubtitlePositionDown => {
                self.settings.sub_pos = (self.settings.sub_pos - 1).clamp(0, 100);
                self.apply_sub_settings();
                self.save_settings();
            }
            SubtitleScaleUp => {
                self.settings.sub_scale = (self.settings.sub_scale * 1.1).clamp(0.1, 5.0);
                self.apply_sub_settings();
                self.save_settings();
            }
            SubtitleScaleDown => {
                self.settings.sub_scale = (self.settings.sub_scale / 1.1).clamp(0.1, 5.0);
                self.apply_sub_settings();
                self.save_settings();
            }
            PrimarySubtitleFontSizeUp | SecondarySubtitleFontSizeUp | SubtitleFontSizeUpAll => {
                self.settings.sub_font_size = (self.settings.sub_font_size + 0.1).max(0.1);
                self.apply_sub_settings();
                self.save_settings();
            }
            PrimarySubtitleFontSizeDown
            | SecondarySubtitleFontSizeDown
            | SubtitleFontSizeDownAll => {
                self.settings.sub_font_size = (self.settings.sub_font_size - 0.1).max(0.1);
                self.apply_sub_settings();
                self.save_settings();
            }
            PrimarySubtitleWeightUp
            | SecondarySubtitleWeightUp
            | PrimarySubtitleWeightDown
            | SecondarySubtitleWeightDown => {
                self.srs_status = Some((
                    "font weight is not available in libmpv".to_string(),
                    Instant::now(),
                ));
            }
            PrimarySubtitleShadowUp | SecondarySubtitleShadowUp => {
                self.settings.sub_border_size += 0.1;
                self.apply_sub_settings();
                self.save_settings();
            }
            PrimarySubtitleShadowDown | SecondarySubtitleShadowDown => {
                self.settings.sub_border_size = (self.settings.sub_border_size - 0.1).max(0.0);
                self.apply_sub_settings();
                self.save_settings();
            }
            PrimarySubtitleDelayEarlier => self.nudge_delay(false, -0.1),
            PrimarySubtitleDelayLater => self.nudge_delay(false, 0.1),
            SecondarySubtitleDelayEarlier => self.nudge_delay(true, -0.1),
            SecondarySubtitleDelayLater => self.nudge_delay(true, 0.1),

            CopyCurrentSubtitle => {
                if let Some(line) = self.current_line() {
                    ctx.copy_text(line.text);
                    self.srs_status = Some(("subtitle copied".to_string(), Instant::now()));
                } else {
                    self.srs_status = Some(("no subtitle to copy".to_string(), Instant::now()));
                }
            }
            ExportCurrentSubtitle => self.export_current_subtitle(),
            CopyScreenshot => {
                let path = std::env::temp_dir()
                    .join("livelink-screenshots")
                    .join(format!("{}.png", crate::player_ui::srs::artifact_stem()));
                if let Some(parent) = path.parent() {
                    let _ = std::fs::create_dir_all(parent);
                }
                if let Some(mpv) = &mut self.mpv {
                    mpv.screenshot_to_file(&path.to_string_lossy());
                }
                self.srs_status = Some((
                    format!("screenshot saved to {}", path.display()),
                    Instant::now(),
                ));
            }
            OcrCurrentFrame => self.ocr_current_frame(ctx),
            ToggleTranscripts => {
                let config_dir = self.config_dir.clone();
                self.transcripts.toggle(&config_dir);
            }

            VideoPanRight => {
                self.settings.video_pan_x = (self.settings.video_pan_x + 0.1).clamp(-1.0, 1.0);
                self.apply_sub_settings();
                self.save_settings();
            }
            VideoPanLeft => {
                self.settings.video_pan_x = (self.settings.video_pan_x - 0.1).clamp(-1.0, 1.0);
                self.apply_sub_settings();
                self.save_settings();
            }
            VideoPanDown => {
                self.settings.video_pan_y = (self.settings.video_pan_y + 0.1).clamp(-1.0, 1.0);
                self.apply_sub_settings();
                self.save_settings();
            }
            VideoPanUp => {
                self.settings.video_pan_y = (self.settings.video_pan_y - 0.1).clamp(-1.0, 1.0);
                self.apply_sub_settings();
                self.save_settings();
            }
            VideoZoomIn => {
                self.settings.video_zoom = (self.settings.video_zoom + 0.1).clamp(0.1, 10.0);
                self.apply_sub_settings();
                self.save_settings();
            }
            VideoZoomOut => {
                self.settings.video_zoom = (self.settings.video_zoom - 0.1).clamp(0.1, 10.0);
                self.apply_sub_settings();
                self.save_settings();
            }
            ResetVideoGeometry => {
                self.settings.video_pan_x = 0.0;
                self.settings.video_pan_y = 0.0;
                self.settings.video_zoom = 1.0;
                self.apply_sub_settings();
                self.save_settings();
            }
            ContrastDown => self.adjust_video_number("contrast", -1.0),
            ContrastUp => self.adjust_video_number("contrast", 1.0),
            BrightnessDown => self.adjust_video_number("brightness", -1.0),
            BrightnessUp => self.adjust_video_number("brightness", 1.0),
            GammaDown => self.adjust_video_number("gamma", -1.0),
            GammaUp => self.adjust_video_number("gamma", 1.0),
            SaturationDown => self.adjust_video_number("saturation", -1.0),
            SaturationUp => self.adjust_video_number("saturation", 1.0),
            CycleVideoAspect => {
                if let Some(mpv) = &mut self.mpv {
                    mpv.cycle_string_values(
                        "video-aspect-override",
                        &["16:9", "4:3", "2.35:1", "-1"],
                    );
                }
            }
            ToggleDeinterlace => {
                if let Some(mpv) = &mut self.mpv {
                    mpv.cycle_string_values("deinterlace", &["no", "yes"]);
                }
            }

            CycleAutoPauseMode => {
                self.settings.sub_pause_end = !self.settings.sub_pause_end;
                self.paused_for_subtitle = false;
                self.save_settings();
                self.srs_status = Some((
                    format!(
                        "auto-pause: {}",
                        if self.settings.sub_pause_end {
                            "on subtitle end"
                        } else {
                            "disabled"
                        }
                    ),
                    Instant::now(),
                ));
            }
            SkipAutoPause => {
                if !self.settings.sub_pause_end {
                    self.srs_status = Some(("auto-pause disabled".to_string(), Instant::now()));
                    return;
                }
                let playing = self
                    .mpv
                    .as_ref()
                    .map(|mpv| mpv.playing && !mpv.paused)
                    .unwrap_or(false);
                if playing {
                    self.skip_auto_pause = true;
                    self.srs_status = Some(("skip next auto-pause".to_string(), Instant::now()));
                } else if let Some(mpv) = &mut self.mpv {
                    mpv.set_paused(false);
                }
            }
            DeleteCurrentCue => self.delete_current_cue(),
            UndoDeleteCue => self.undo_delete_cue(),
            RemoveSubtitleTracks => self.media_menu = Some(MediaMenuKind::RemoveSubtitleTracks),
            CycleAudioTrack => {
                if let Some(mpv) = &mut self.mpv {
                    mpv.command_line("cycle audio");
                }
            }
            CycleSubtitleOrder => {
                if let Some(mpv) = &mut self.mpv {
                    mpv.command_line("cycle sub down");
                }
            }
            QuitWithWatchLater => {
                self.save_local_progress(true);
                self.save_settings();
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            }
        }
    }

    fn step_speed(&mut self, delta: f64) {
        let Some(mpv) = &mut self.mpv else {
            return;
        };
        let speed = (mpv.speed() + delta).clamp(0.25, 4.0);
        mpv.set_speed(speed);
        self.srs_status = Some((format!("speed {speed:.2}"), Instant::now()));
    }

    fn step_volume(&mut self, delta: i64) {
        if let Some(mpv) = &mut self.mpv {
            let volume = (mpv.volume + delta).clamp(0, 130);
            mpv.set_volume(volume);
            self.settings.volume = volume;
        }
    }

    fn adjust_video_number(&mut self, property: &str, delta: f64) {
        if let Some(mpv) = &mut self.mpv {
            mpv.add_number_property(property, delta);
        }
    }

    fn subtitle_line_at(&self, index: usize) -> Option<SubtitleInfo> {
        self.subs_parsed
            .get(&self.tracked_primary_sid)
            .and_then(|lines| lines.get(index))
            .cloned()
    }

    fn step_subtitle(&mut self, direction: i32) {
        let Some(current) = self.current_line_index() else {
            if let Some(mpv) = &mut self.mpv {
                mpv.seek_relative(f64::from(direction * 3));
            }
            return;
        };
        let next = if direction < 0 {
            current.checked_sub(1)
        } else {
            Some(current + 1)
        };
        let Some(next) = next else {
            return;
        };
        if let Some(line) = self.subtitle_line_at(next) {
            if let Some(mpv) = &mut self.mpv {
                mpv.seek_absolute(line.start);
            }
        }
    }

    fn open_episode_search(
        &mut self,
        _ctx: &egui::Context,
        mode: Option<super::browser::EpisodeDialogMode>,
    ) {
        let selected = self.browser.selected_path().map(PathBuf::from);
        let current = PathBuf::from(&self.current_source);
        let path = selected
            .filter(|path| path.is_file())
            .or_else(|| current.is_file().then_some(current));

        match mode {
            Some(mode) => {
                if let Some(path) = path {
                    self.browser.open_episode_dialog(&path, mode);
                } else {
                    self.browser.open_empty_episode_dialog();
                }
                self.open_video_browser();
            }
            None => {
                if let Some((series, episode)) = path
                    .as_deref()
                    .and_then(|path| self.browser.inferred_episode(path))
                {
                    if series.trim().is_empty() {
                        self.browser.open_empty_episode_dialog();
                        self.open_video_browser();
                    } else {
                        let url = super::external::discussion_url(
                            super::external::DiscussionService::Desuarchive,
                            &series,
                            episode,
                        );
                        if let Err(error) = super::external::open_url(&url) {
                            tracing::warn!(error = %error, "failed to open inferred episode search");
                        }
                    }
                } else {
                    self.browser.open_empty_episode_dialog();
                    self.open_video_browser();
                }
            }
        }
    }

    fn export_current_subtitle(&mut self) {
        let lines = self
            .subs_parsed
            .get(&self.tracked_primary_sid)
            .cloned()
            .unwrap_or_default();
        if lines.is_empty() {
            self.srs_status = Some((
                "no parsed subtitle lines to export".to_string(),
                Instant::now(),
            ));
            return;
        }
        let path = self.config_dir.join("current-subtitles.srt");
        match self.write_srt(&path, &lines) {
            Ok(()) => {
                self.srs_status = Some((
                    format!("subtitles exported to {}", path.display()),
                    Instant::now(),
                ))
            }
            Err(error) => {
                self.srs_status = Some((format!("subtitle export failed: {error}"), Instant::now()))
            }
        }
    }

    /// Capture the current decoded mpv frame and run OCR over it on a worker
    /// thread. The captured image stays visible while the run happens.
    fn ocr_current_frame(&mut self, _ctx: &egui::Context) {
        self.ocr_open = true;
        self.ocr_focus_pending = true;
        self.ocr_status = Some("capturing frame…".to_string());

        let Some(mpv) = &mut self.mpv else {
            self.ocr_status = Some("nothing playing to OCR".to_string());
            return;
        };
        if self.current_source.is_empty() {
            self.ocr_status = Some("nothing playing to OCR".to_string());
            return;
        }

        let path = std::env::temp_dir()
            .join("livelink-ocr")
            .join(format!("{}.png", crate::player_ui::srs::artifact_stem()));
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        mpv.screenshot_to_file(&path.to_string_lossy());
        self.ocr_path = Some(path.clone());
        self.ocr_image = None;

        let tool = self.settings.ocr_tool.trim().to_string();
        let capture_path = path.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        self.ocr_rx = Some(rx);
        self.ocr_busy = true;
        std::thread::spawn(move || {
            let result = ocr_image_with_tool(&capture_path, &tool);
            let _ = tx.send(result);
        });
    }

    /// Decode the captured PNG into an egui texture. PNG is used rather than
    /// the raw mpv framebuffer because it round-trips through mpv's own
    /// screenshot command and keeps subtitles in the OCR input.
    fn load_ocr_image(&mut self, ctx: &egui::Context, path: &Path) -> Result<(), String> {
        let image = image::open(path)
            .map_err(|error| format!("failed to read {}: {error}", path.display()))?;
        let rgba = image.to_rgba8();
        let size = [rgba.width() as usize, rgba.height() as usize];
        let color = egui::ColorImage::from_rgba_unmultiplied(size, rgba.as_raw());
        let texture = ctx.load_texture(
            "livestream-ocr-frame",
            color,
            egui::TextureOptions::default(),
        );
        self.ocr_image = Some(texture);
        Ok(())
    }

    /// Apply OCR worker results and decode the captured frame when ready.
    fn drain_ocr(&mut self, ctx: &egui::Context) {
        let Some(rx) = &self.ocr_rx else {
            return;
        };
        let Ok(result) = rx.try_recv() else {
            return;
        };
        self.ocr_rx = None;
        self.ocr_busy = false;

        if let Some(path) = self.ocr_path.clone() {
            if let Err(error) = self.load_ocr_image(ctx, &path) {
                self.ocr_status = Some(format!("frame decoded, but {error}"));
            }
        }

        match result {
            Ok(text) => {
                self.ocr_text = text;
                self.ocr_status = Some("OCR done".to_string());
            }
            Err(error) => self.ocr_status = Some(format!("OCR failed: {error}")),
        }
    }

    /// The frame-OCR panel: captured image first, editable recognized text
    /// below. The text box is focused when the panel opens so it is the first
    /// highlighted element rather than the user having to hunt for it.
    fn paint_ocr(&mut self, ctx: &egui::Context) {
        if !self.ocr_open {
            return;
        }
        let mut open = true;
        egui::Window::new("Frame OCR")
            .open(&mut open)
            .resizable(true)
            .default_width(520.0)
            .show(ctx, |ui| {
                if let Some(texture) = &self.ocr_image {
                    ui.add(egui::Image::new((texture.id(), texture.size_vec2())).max_width(480.0));
                } else {
                    ui.label("capturing frame…");
                }

                ui.separator();
                let response = ui.add(
                    egui::TextEdit::multiline(&mut self.ocr_text)
                        .hint_text("recognized text appears here")
                        .desired_rows(8)
                        .lock_focus(true),
                );
                if self.ocr_focus_pending {
                    response.request_focus();
                    self.ocr_focus_pending = false;
                }

                if self.ocr_busy {
                    ui.horizontal(|ui| {
                        ui.spinner();
                        ui.label("reading frame…");
                    });
                } else if ui.button("Recapture").clicked() {
                    self.ocr_current_frame(ctx);
                }
            });
        if !open {
            self.close_ocr_panel();
        }
    }

    /// Closing the panel forgets its transient image/capture state, but keeps
    /// the recognized text so reopening is cheap.
    fn close_ocr_panel(&mut self) {
        self.ocr_open = false;
        self.ocr_busy = false;
        self.ocr_focus_pending = false;
    }

    /// Carry out what the transcript browser asked for. Attaching a cached
    /// transcript is the real thing: the file is added as a subtitle track
    /// and re-attached on the next media load, like any other external sub.
    fn apply_transcript_action(&mut self, action: super::transcripts::TranscriptAction) {
        use super::transcripts::TranscriptAction;
        match action {
            TranscriptAction::Attach(path) => {
                let path_str = path.to_string_lossy().to_string();
                if self.mpv.is_none() {
                    self.srs_status = Some((
                        format!("no player window: {}", path.display()),
                        Instant::now(),
                    ));
                    return;
                }
                if let Some(mpv) = &mut self.mpv {
                    mpv.sub_add(&path_str);
                }
                if !self.subtitles.contains(&path_str) {
                    self.subtitles.push(path_str);
                }
                self.srs_status = Some((
                    format!("attached transcript {}", path.display()),
                    Instant::now(),
                ));
            }
        }
    }

    fn write_srt(&self, path: &Path, cues: &[SubtitleInfo]) -> Result<(), String> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|error| format!("failed to create {}: {error}", parent.display()))?;
        }
        std::fs::write(path, cues_to_srt(cues))
            .map_err(|error| format!("failed to write {}: {error}", path.display()))
    }

    /// Remove the currently visible parsed cue, rewrite the subtitle file, and
    /// re-add it to mpv. Cue editing is real: the loaded track becomes the
    /// rewritten SRT, not a UI-only filter.
    fn delete_current_cue(&mut self) {
        let sid = self.tracked_primary_sid;
        let Some(index) = self.current_line_index() else {
            self.srs_status = Some((
                "no active subtitle cue to delete".to_string(),
                Instant::now(),
            ));
            return;
        };
        let Some(lines) = self.subs_parsed.get(&sid).cloned() else {
            self.srs_status = Some(("no parsed subtitle cue track".to_string(), Instant::now()));
            return;
        };
        if index >= lines.len() {
            return;
        }
        let cue = lines[index].clone();
        let mut remaining = lines;
        remaining.remove(index);
        self.subs_parsed.insert(sid, remaining.clone());
        let path = self.edited_cue_path(sid);
        if let Err(error) = self.write_srt(&path, &remaining) {
            self.srs_status = Some((format!("cue delete failed: {error}"), Instant::now()));
            return;
        }
        if let Err(error) = self.replace_subtitle_file(&path) {
            self.srs_status = Some((format!("cue delete failed: {error}"), Instant::now()));
            return;
        }
        self.deleted_cues.push(DeletedCue { sid, index, cue });
        self.srs_status = Some(("deleted current cue".to_string(), Instant::now()));
    }

    /// Undo the most recent cue deletion and reload the restored cue file.
    fn undo_delete_cue(&mut self) {
        let Some(deleted) = self.deleted_cues.pop() else {
            self.srs_status = Some(("no cue deletion to undo".to_string(), Instant::now()));
            return;
        };
        let Some(lines) = self.subs_parsed.get_mut(&deleted.sid) else {
            self.srs_status = Some(("edited subtitle track is gone".to_string(), Instant::now()));
            return;
        };
        let index = deleted.index.min(lines.len());
        lines.insert(index, deleted.cue.clone());
        let lines = lines.clone();
        let path = self.edited_cue_path(deleted.sid);
        if let Err(error) = self.write_srt(&path, &lines) {
            self.deleted_cues.push(deleted);
            self.srs_status = Some((format!("cue undo failed: {error}"), Instant::now()));
            return;
        }
        if let Err(error) = self.replace_subtitle_file(&path) {
            self.deleted_cues.push(deleted);
            self.srs_status = Some((format!("cue undo failed: {error}"), Instant::now()));
            return;
        }
        self.srs_status = Some(("restored last deleted cue".to_string(), Instant::now()));
    }

    fn edited_cue_path(&self, sid: i64) -> PathBuf {
        self.config_dir
            .join(format!("edited-cues-{sid}-{}.srt", std::process::id()))
    }

    /// Remove a previously edited version of this track, then load `path`.
    /// Reusing filenames is safe because the old edited track is removed by
    /// sid before the new file is added.
    fn replace_subtitle_file(&mut self, path: &Path) -> Result<(), String> {
        let Some(mpv) = &mut self.mpv else {
            return Err("no active player".to_string());
        };
        let key = path.to_string_lossy().to_string();
        let old = mpv
            .sub_tracks()
            .into_iter()
            .find(|track| track.external_filename.as_deref() == Some(key.as_str()))
            .map(|track| track.id);
        if let Some(id) = old {
            mpv.command_line(&format!("sub-remove {id}"));
        }
        mpv.sub_add(&key);
        let current_sid = mpv.current_sub_id();
        // mpv can reuse the sid after sub-remove/sub-add, so a normal refresh
        // would keep the cached cues from the pre-edit track.
        if current_sid > 0 {
            self.subs_parsed.remove(&current_sid);
        }
        self.tracked_primary_sid = -1;
        self.refresh_subtitle_lists();
        Ok(())
    }

    /// Paint command-palette windows ported from mpv's `show-command-palette`
    /// bindings. These use real mpv track/chapter data, not placeholder rows.
    fn paint_media_menu(&mut self, ctx: &egui::Context) {
        if self.browser_open {
            return;
        }
        let Some(kind) = self.media_menu else {
            return;
        };
        let mut open = true;
        egui::Window::new(kind.title())
            .open(&mut open)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
            .show(ctx, |ui| match kind {
                MediaMenuKind::AudioTracks | MediaMenuKind::VideoTracks => {
                    let wanted = if kind == MediaMenuKind::VideoTracks {
                        "video"
                    } else {
                        "audio"
                    };
                    let tracks = self
                        .mpv
                        .as_mut()
                        .map(|mpv| mpv.tracks())
                        .unwrap_or_default()
                        .into_iter()
                        .filter(|track| track.kind == wanted)
                        .collect::<Vec<_>>();
                    if tracks.is_empty() {
                        ui.label("no track loaded");
                    }
                    let mut picked = None;
                    for track in tracks {
                        let mut label = if track.title.is_empty() {
                            track.id.to_string()
                        } else {
                            track.title.clone()
                        };
                        if !track.lang.is_empty() {
                            label = format!("{label} — {}", track.lang);
                        }
                        if ui.selectable_label(track.selected, label).clicked() {
                            picked = Some(track.id);
                        }
                    }
                    if let Some(id) = picked {
                        if let Some(mpv) = &mut self.mpv {
                            mpv.select_track(wanted, id);
                        }
                    }
                }
                MediaMenuKind::Chapters => {
                    let chapters = self
                        .mpv
                        .as_mut()
                        .map(|mpv| mpv.chapters())
                        .unwrap_or_default();
                    if chapters.is_empty() {
                        ui.label("no chapters");
                    }
                    let mut picked = None;
                    for chapter in chapters {
                        if ui
                            .button(format!(
                                "{} · {}",
                                chapter.title,
                                format_time(chapter.seconds)
                            ))
                            .clicked()
                        {
                            picked = Some(chapter.seconds);
                        }
                    }
                    if let Some(seconds) = picked {
                        if let Some(mpv) = &mut self.mpv {
                            mpv.seek_absolute(seconds);
                        }
                    }
                }
                MediaMenuKind::Playlist => {
                    let mut picked = None;
                    for (index, entry) in self.playlist.clone().iter().enumerate() {
                        if ui.selectable_label(index == self.index, entry).clicked() {
                            picked = Some(index);
                        }
                    }
                    if let Some(index) = picked {
                        self.index = index;
                        self.load_current();
                    }
                }
                MediaMenuKind::Properties => {
                    let (position, duration) = self.clock();
                    ui.label(format!("media: {}", self.current_source));
                    ui.label(format!("time: {position:.1} / {duration:.1}"));
                    if let Some(mpv) = &mut self.mpv {
                        let state = mpv.video_state();
                        ui.label(format!(
                            "video: {} {}x{}",
                            state.format, state.width, state.height
                        ));
                        ui.label(format!("audio device: {}", mpv.audio_device()));
                        let title = mpv.media_title();
                        if !title.is_empty() {
                            ui.label(format!("title: {title}"));
                        }
                    }
                }
                MediaMenuKind::Profiles => {
                    ui.label("Profiles are not stored in this player; use Player settings.");
                }
                MediaMenuKind::AudioDevices => {
                    let device = self
                        .mpv
                        .as_mut()
                        .map(|mpv| mpv.audio_device())
                        .unwrap_or_default();
                    if device.is_empty() {
                        ui.label("audio device: unknown");
                    } else {
                        ui.label(format!("audio device: {device}"));
                    }
                    ui.weak("Available devices are configured with mpv's --audio-device option.");
                }
                MediaMenuKind::RemoveSubtitleTracks => {
                    let tracks = self
                        .mpv
                        .as_ref()
                        .map(|mpv| mpv.sub_tracks())
                        .unwrap_or_default();
                    if tracks.is_empty() {
                        ui.label("no subtitle track loaded");
                    }
                    let mut removed = None;
                    for track in tracks {
                        let mut label = if track.title.is_empty() {
                            format!("track {}", track.id)
                        } else {
                            track.title.clone()
                        };
                        if !track.lang.is_empty() {
                            label = format!("{label} — {}", track.lang);
                        }
                        if let Some(file) = &track.external_filename {
                            label = format!("{label} · {file}");
                        }
                        if ui.button(format!("Remove {label}")).clicked() {
                            removed = Some(track.id);
                        }
                    }
                    if let Some(id) = removed {
                        if let Some(mpv) = &mut self.mpv {
                            mpv.command_line(&format!("sub-remove {id}"));
                        }
                        self.media_menu = None;
                    }
                }
            });
        if !open {
            self.media_menu = None;
        }
    }

    /// Native hotkey table loaded from the merged hotkey configuration.
    fn paint_hotkey_help(&mut self, ctx: &egui::Context) {
        if !self.hotkey_help_open {
            return;
        }
        let mut open = true;
        egui::Window::new("Hotkeys")
            .open(&mut open)
            .resizable(true)
            .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
            .show(ctx, |ui| {
                for (hotkey, command) in self.hotkeys.bindings() {
                    let action = match command {
                        HotkeyCommand::App(action) => action.name().to_string(),
                        HotkeyCommand::Mpv(command) => format!("mpv: {command}"),
                    };
                    ui.horizontal(|ui| {
                        ui.monospace(hotkey.display());
                        ui.label(action);
                    });
                }
            });
        if !open {
            self.hotkey_help_open = false;
        }
    }

    /// Rebuild the merged hotkey map after settings changed the map or its mpv
    /// `input.conf` path. Hotkey actions themselves do not call this.
    fn reload_hotkeys(&mut self) {
        self.hotkeys = HotkeyConfig::load(
            &self.settings.hotkeys,
            &self.settings.mpv_input_conf,
            &self.config_dir,
        );
    }

    fn save_settings(&mut self) {
        let tracker_credentials =
            super::tracker::TrackerCredentials::from_player_settings(&self.settings);
        self.browser.set_tracker_credentials(tracker_credentials);
        match self.settings.save(&self.config_dir) {
            Ok(path) => {
                self.settings_dirty = false;
                tracing::info!(path = %path.display(), "player UI settings saved");
            }
            Err(e) => tracing::warn!(error = %e, "failed to save player UI settings"),
        }
    }

    fn paint_video(&mut self, ctx: &egui::Context) {
        let video = self
            .mpv
            .as_mut()
            .map(|m| (m.texture_id(), m.width as f32, m.height as f32, m.playing));
        egui::CentralPanel::default()
            .frame(egui::Frame::none().fill(egui::Color32::BLACK))
            .show(ctx, |ui| {
                let avail = ui.available_size();
                match video {
                    Some((Some(id), w, h, _)) => {
                        ui.with_layout(
                            egui::Layout::centered_and_justified(egui::Direction::LeftToRight),
                            |ui| {
                                ui.add(
                                    egui::Image::new(egui::load::SizedTexture::new(id, [w, h]))
                                        .max_size(avail),
                                );
                            },
                        );
                    }
                    _ => {
                        ui.centered_and_justified(|ui| {
                            ui.vertical_centered(|ui| {
                                ui.add_space(40.0);
                                ui.heading(format!("LiveLink Player — screen {}", self.screen));
                                ui.label(match self.control_port {
                                    Some(port) => format!("control port: {}", port),
                                    None => "control port: disabled".to_string(),
                                });
                                if self.mpv.is_none() {
                                    ui.label("libmpv failed to initialize");
                                } else if self.playlist.is_empty() {
                                    ui.label("waiting for a stream — pass --url, a playlist file, or send {\"cmd\":\"play\",\"url\":\"...\"}");
                                    if ui
                                        .button("📁 Open video library")
                                        .on_hover_text("Browse local videos (d)")
                                        .clicked()
                                    {
                                        self.open_video_browser();
                                    }
                                } else {
                                    ui.label("stopped");
                                }
                            });
                        });
                    }
                }
            });
    }

    /// Right-click menu over the video: playback and panel actions without
    /// memorising the hotkeys.
    fn paint_video_context_menu(&mut self, ctx: &egui::Context) {
        egui::CentralPanel::default()
            .frame(egui::Frame::none().fill(egui::Color32::TRANSPARENT))
            .show(ctx, |ui| {
                let response = ui.interact(
                    ui.max_rect(),
                    egui::Id::new("video_click_catcher"),
                    egui::Sense::click(),
                );
                response.context_menu(|ui| {
                    if ui.button("⏯ play/pause").clicked() {
                        if let Some(mpv) = &mut self.mpv {
                            mpv.set_paused(!mpv.paused);
                        }
                        ui.close_menu();
                    }
                    if ui.button("⏹ stop").clicked() {
                        if let Some(mpv) = &mut self.mpv {
                            mpv.stop();
                        }
                        ui.close_menu();
                    }
                    ui.separator();
                    if ui.button("⏭ next").clicked() {
                        self.navigate(1);
                        ui.close_menu();
                    }
                    if ui.button("⏮ previous").clicked() {
                        self.navigate(-1);
                        ui.close_menu();
                    }
                    ui.separator();
                    if ui.button("📁 video library").clicked() {
                        self.open_video_browser();
                        ui.close_menu();
                    }
                    if ui.button("📋 queue").clicked() {
                        self.channels_open = !self.channels_open;
                        ui.close_menu();
                    }
                    if ui.button("🎞 subtitles").clicked() {
                        self.sub_list_open = !self.sub_list_open;
                        ui.close_menu();
                    }
                    if ui.button("📖 reading").clicked() {
                        self.reading_open = !self.reading_open;
                        ui.close_menu();
                    }
                    if ui.button("🔎 whisper-subs").clicked() {
                        self.ws_open = !self.ws_open;
                        ui.close_menu();
                    }
                    ui.separator();
                    if ui.button("⛶ fullscreen").clicked() {
                        self.settings.fullscreen = !self.settings.fullscreen;
                        self.apply_viewport_settings(ctx);
                        self.save_settings();
                        ui.close_menu();
                    }
                });
            });
    }

    fn paint_overlays(&mut self, ctx: &egui::Context) {
        // Decode warning: shown over the video the black screen belongs to,
        // so a corrupt file explains itself instead of looking like a bug.
        if let Some(message) = self.video_warning.clone() {
            egui::Area::new(egui::Id::new("video_warning"))
                .anchor(egui::Align2::CENTER_TOP, [0.0, 48.0])
                .order(egui::Order::Foreground)
                .show(ctx, |ui| {
                    egui::Frame::default()
                        .fill(egui::Color32::from_black_alpha(220))
                        .rounding(8.0)
                        .inner_margin(egui::Margin::symmetric(14.0, 8.0))
                        .show(ui, |ui| {
                            ui.set_max_width(600.0);
                            ui.colored_label(
                                egui::Color32::from_rgb(255, 170, 60),
                                egui::RichText::new("⚠ video not decoding")
                                    .size(14.0)
                                    .strong(),
                            );
                            ui.label(
                                egui::RichText::new(message)
                                    .size(12.0)
                                    .color(egui::Color32::WHITE),
                            );
                        });
                });
        }

        // A video chosen in the local library keeps a small back button in
        // the top-left, matching Animebook's "Back to Videos" affordance.
        if self.from_library && self.back_button_visible {
            egui::Area::new(egui::Id::new("back_to_library"))
                .anchor(egui::Align2::LEFT_TOP, [12.0, 12.0])
                .order(egui::Order::Foreground)
                .show(ctx, |ui| {
                    egui::Frame::default()
                        .fill(egui::Color32::from_black_alpha(
                            (self.settings.overlay_opacity * 255.0) as u8,
                        ))
                        .rounding(8.0)
                        .inner_margin(egui::Margin::symmetric(8.0, 5.0))
                        .show(ui, |ui| {
                            if ui.button("← Videos").clicked() {
                                self.open_video_browser();
                            }
                        });
                });
        }

        // Style must apply before the bar is laid out this frame.
        self.apply_controls_style(ctx);
        let show_controls = self.settings.controls_always()
            || self.settings_open
            || (self.settings.controls_auto() && self.pointer_recently_moved(ctx));

        let title = self.mpv.as_mut().and_then(|m| {
            if m.playing && self.settings.show_title {
                Some(m.media_title())
            } else {
                None
            }
        });

        if let Some(title) = title {
            let url = self.current_source.clone();
            let (duration, date) = self
                .mpv
                .as_mut()
                .map_or((0.0, String::new()), |m| (m.duration(), m.media_date()));
            egui::Area::new(egui::Id::new("title_overlay"))
                .anchor(egui::Align2::CENTER_TOP, [0.0, 8.0])
                .order(egui::Order::Foreground)
                .show(ctx, |ui| {
                    egui::Frame::default()
                        .fill(egui::Color32::from_black_alpha(
                            (self.settings.overlay_opacity * 255.0) as u8,
                        ))
                        .rounding(8.0)
                        .inner_margin(egui::Margin::symmetric(12.0, 6.0))
                        .show(ui, |ui| {
                            ui.label(
                                egui::RichText::new(title)
                                    .size(16.0)
                                    .color(egui::Color32::WHITE),
                            );
                            if !url.is_empty() {
                                ui.label(
                                    egui::RichText::new(format!("URL: {url}"))
                                        .size(11.0)
                                        .color(egui::Color32::LIGHT_GRAY),
                                );
                            }
                            ui.horizontal(|ui| {
                                if duration > 0.0 {
                                    let mins = (duration / 60.0).floor() as u32;
                                    let secs = (duration % 60.0).round() as u32;
                                    ui.label(
                                        egui::RichText::new(format!("{mins}m {secs}s"))
                                            .size(11.0)
                                            .color(egui::Color32::LIGHT_GRAY),
                                    );
                                }
                                if !date.is_empty() {
                                    ui.label(
                                        egui::RichText::new(date)
                                            .size(11.0)
                                            .color(egui::Color32::LIGHT_GRAY),
                                    );
                                }
                            });
                        });
                });
        }

        if !show_controls {
            return;
        }

        let playing = self.mpv.as_ref().map(|m| m.playing).unwrap_or(false);
        let paused = self.mpv.as_ref().map(|m| m.paused).unwrap_or(false);

        egui::Area::new(egui::Id::new("controls_overlay"))
            .anchor(egui::Align2::CENTER_BOTTOM, [0.0, -10.0])
            .order(egui::Order::Foreground)
            .show(ctx, |ui| {
                egui::Frame::default()
                    .fill(egui::Color32::from_black_alpha(
                        (self.settings.overlay_opacity * 255.0) as u8,
                    ))
                    .rounding(10.0)
                    .inner_margin(egui::Margin::symmetric(14.0, 8.0))
                    .show(ui, |ui| {
                        // The bar is grouped by what a thumb reaches for:
                        // transport, then position, then sound, then panels.
                        // Without the grouping the 16 controls read as one
                        // clump, especially at TV distance.
                        ui.horizontal(|ui| {
                            if ui.button("⏮").clicked() {
                                self.navigate(-1);
                            }
                            if ui.button("⏪").clicked() {
                                if let Some(mpv) = &mut self.mpv {
                                    mpv.seek_relative(-10.0);
                                }
                            }
                            if ui
                                .add_enabled(
                                    playing,
                                    egui::Button::new(if paused { "▶" } else { "⏸" }),
                                )
                                .clicked()
                            {
                                if let Some(mpv) = &mut self.mpv {
                                    mpv.set_paused(!mpv.paused);
                                }
                            }
                            if ui.add_enabled(playing, egui::Button::new("⏹")).clicked() {
                                if let Some(mpv) = &mut self.mpv {
                                    mpv.stop();
                                }
                            }
                            if ui.button("⏩").clicked() {
                                if let Some(mpv) = &mut self.mpv {
                                    mpv.seek_relative(10.0);
                                }
                            }
                            if ui.button("⏭").clicked() {
                                self.navigate(1);
                            }

                            // End of the transport group; the position group
                            // (seek / time / track pickers) starts here.
                            if self.settings.show_progress && playing {
                                let (mut t, dur) = self
                                    .mpv
                                    .as_mut()
                                    .map(|m| (m.time_pos(), m.duration()))
                                    .unwrap_or((0.0, 0.0));
                                if dur > 0.0 {
                                    if let Some(v) = self.seek_drag {
                                        t = v;
                                    }
                                    let text = format!("{:.0}s / {:.0}s", t, dur);
                                    let slider = egui::Slider::new(&mut t, 0.0..=dur).text(text);
                                    let response = ui.add_sized([380.0, 20.0], slider);
                                    if response.dragged() {
                                        self.seek_drag = Some(t);
                                    } else if let Some(v) = self.seek_drag.take() {
                                        if let Some(mpv) = &mut self.mpv {
                                            mpv.seek_absolute(v);
                                        }
                                    } else if response.changed() {
                                        if let Some(mpv) = &mut self.mpv {
                                            mpv.seek_absolute(t);
                                        }
                                    }
                                } else {
                                    // No duration (live): show elapsed time only.
                                    ui.label(format!("{:.0}s", t));
                                }
                            }

                            if let Some(mpv) = &mut self.mpv {
                                let tracks = mpv.sub_tracks();
                                if !tracks.is_empty() {
                                    let mut current = mpv.current_sub_id();
                                    let mut selected = false;
                                    egui::ComboBox::from_id_salt("sub_track")
                                        .selected_text(if current == 0 {
                                            "CC off".to_string()
                                        } else {
                                            tracks
                                                .iter()
                                                .find(|t| t.id == current)
                                                .map(|t| format!("CC: {}", t.label()))
                                                .unwrap_or_else(|| format!("CC: {current}"))
                                        })
                                        .width(140.0)
                                        .show_ui(ui, |ui| {
                                            if ui.selectable_label(current == 0, "off").clicked() {
                                                current = 0;
                                                selected = true;
                                            }
                                            for t in &tracks {
                                                if ui
                                                    .selectable_label(t.id == current, t.label())
                                                    .clicked()
                                                {
                                                    current = t.id;
                                                    selected = true;
                                                }
                                            }
                                        });
                                    if selected {
                                        mpv.set_sub_track(current);
                                    }
                                }
                            }

                            // End of the position group; the audio group
                            // (mute / volume / speed) starts here.
                            let mut save_volume = false;
                            if let Some(mpv) = &mut self.mpv {
                                if ui.button(if mpv.muted() { "🔇" } else { "🔊" }).clicked() {
                                    mpv.set_mute(!mpv.muted());
                                }
                                let mut vol = mpv.volume;
                                let slider =
                                    ui.add(egui::Slider::new(&mut vol, 0..=130).text("Vol"));
                                if slider.changed() {
                                    mpv.set_volume(vol);
                                    self.settings.volume = vol;
                                }
                                save_volume = slider.drag_stopped();

                                let mut speed = mpv.speed();
                                let mut speed_selected = false;
                                egui::ComboBox::from_id_salt("playback_speed")
                                    .selected_text(format!("{speed:.2}x"))
                                    .width(72.0)
                                    .show_ui(ui, |ui| {
                                        for s in [0.25, 0.5, 1.0, 1.5, 2.0, 4.0] {
                                            if ui
                                                .selectable_label(
                                                    (speed - s).abs() < 0.01,
                                                    format!("{s}x"),
                                                )
                                                .clicked()
                                            {
                                                speed = s;
                                                speed_selected = true;
                                            }
                                        }
                                    });
                                if speed_selected {
                                    mpv.set_speed(speed);
                                }
                            }
                            if save_volume {
                                self.save_settings();
                            }

                            // End of the audio group; the panel toggles and
                            // window controls start here.
                            if ui.button("📁").on_hover_text("Video library (d)").clicked() {
                                self.open_video_browser();
                            }
                            if ui.button("📖").on_hover_text("Reading (r)").clicked() {
                                self.reading_open = !self.reading_open;
                            }
                            if ui.button("📺").on_hover_text("Channels (c)").clicked() {
                                self.channels_open = !self.channels_open;
                            }
                            if ui.button("☰").on_hover_text("Subtitle list (l)").clicked() {
                                self.sub_list_open = !self.sub_list_open;
                            }
                            ui.menu_button("💬", |ui| {
                                ui.label("WhisperSubs (F1)");
                                ui.separator();
                                for (i, label) in
                                    ["Library", "Channels", "Live", "Subs"].into_iter().enumerate()
                                {
                                    if ui
                                        .selectable_label(self.ws_section == i as u8, label)
                                        .clicked()
                                    {
                                        self.ws_section = i as u8;
                                        self.ws_channel = None;
                                        self.ws_error = None;
                                        self.ws_open = true;
                                        ui.close_menu();
                                    }
                                }
                                ui.separator();
                                if ui
                                    .button("Transcribe current")
                                    .on_hover_text("Send the loaded media to the whisper-subs server and stream its subtitles")
                                    .clicked()
                                {
                                    self.ws_section = 0;
                                    self.ws_open = true;
                                    self.ws_transcribe_current();
                                    ui.close_menu();
                                }
                            });
                            if ui.button("⚙").clicked() {
                                self.settings_open = !self.settings_open;
                            }
                            if ui.button("✕").clicked() {
                                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                            }
                        });
                    });
            });

        if self.settings_open {
            self.paint_settings_window(ctx);
        }
    }

    /// The reading panel: a teleprompter strip at the bottom with the current
    /// line large and ruby-annotated (furigana/pinyin), recent lines above,
    /// and click-to-seek. Falls back to the live mpv sub-text when no parsed
    /// external track exists.
    fn paint_reading(&mut self, ctx: &egui::Context) {
        let t = self.mpv.as_ref().map(|m| m.time_pos()).unwrap_or(0.0);
        let (list, current) = match self.current_line_index() {
            Some(idx) => {
                let list = self
                    .subs_parsed
                    .get(&self.tracked_primary_sid)
                    .cloned()
                    .unwrap_or_default();
                (list, Some(idx))
            }
            None => (Vec::new(), None),
        };

        egui::TopBottomPanel::bottom("reading_panel")
            .resizable(true)
            .default_height(220.0)
            .show(ctx, |ui| {
                let heading_font = egui::TextStyle::Heading.resolve(ui.style());
                let big = heading_font.size * 0.9;
                let big_reading = heading_font.size * 0.5;
                let body_font = egui::TextStyle::Body.resolve(ui.style());
                let small = body_font.size;
                let small_reading = body_font.size * 0.65;

                // Scrollback of recent lines, oldest on top.
                let history_start = current
                    .map(|idx| idx.saturating_sub(15))
                    .unwrap_or(list.len().saturating_sub(15));
                let history_end = current.unwrap_or(list.len());
                if history_end > history_start {
                    egui::ScrollArea::vertical()
                        .max_height(ui.available_height() * 0.55)
                        .auto_shrink([false, false])
                        .show(ui, |ui| {
                            for line in &list[history_start..history_end] {
                                let click = paint_ruby_line(
                                    ui,
                                    &crate::player_ui::reading::parse_tokens_detailed(&line.text),
                                    small,
                                    small_reading,
                                    &mut self.line_interaction,
                                );
                                if let Some(word) = click.word {
                                    self.selected_word = Some(word);
                                } else if click.seeks() {
                                    let pos = (line.start + SEEK_ERROR).max(0.0);
                                    if let Some(mpv) = &mut self.mpv {
                                        mpv.seek_absolute(pos);
                                    }
                                }
                            }
                        });
                    ui.separator();
                }

                // The current line, large.
                let current_text = match current.and_then(|idx| list.get(idx)) {
                    Some(line) => line.text.clone(),
                    None => self.mpv.as_ref().map(|m| m.sub_text()).unwrap_or_default(),
                };
                if current_text.trim().is_empty() {
                    ui.weak("(no subtitle line showing)");
                } else {
                    let click = paint_ruby_line(
                        ui,
                        &crate::player_ui::reading::parse_tokens_detailed(&current_text),
                        big,
                        big_reading,
                        &mut self.line_interaction,
                    );
                    if let Some(word) = click.word {
                        self.selected_word = Some(word);
                    }
                }
            });
        let _ = t;
    }

    /// Send the cue line containing the selected word into the SRS pipeline.
    ///
    /// The existing miner builds a card from a whole cue with audio
    /// (`encode_audio_clip` needs the cue's start/end), so mining a word
    /// means mining its line with the word named in the note text. True
    /// per-word cards need the word's own char offsets, which the tokenizer
    /// does not report — that is a follow-up, not something to fake here.
    fn mine_selected_word(&mut self) {
        let Some(token) = self
            .selected_word
            .clone()
            .or_else(|| self.line_interaction.hovered.clone())
        else {
            return;
        };
        // The line the word came from, when the panel has one: its start/end
        // are what the audio clip is cut from.
        let line = self
            .current_line_index()
            .and_then(|idx| {
                self.subs_parsed
                    .get(&self.tracked_primary_sid)
                    .and_then(|l| l.get(idx))
            })
            .cloned();
        let Some(line) = line else {
            return;
        };
        let context = crate::player_ui::subtitle::SubtitleInfo {
            text: format!("{} [{}]", line.text, token.surface),
            start: line.start,
            end: line.end,
        };
        let (tx, rx) = std::sync::mpsc::channel::<String>();
        crate::player_ui::srs::spawn_mine(
            self.settings.clone(),
            context,
            self.current_source.clone(),
            self.mpv_path.clone(),
            std::path::PathBuf::new(),
            tx,
        );
        self.srs_rx = Some(rx);
        self.srs_busy = true;
        self.srs_status = Some(("mining…".to_string(), Instant::now()));
    }

    /// Draw the dictionary popup for the word under (or last clicked on) the
    /// cursor, if it has an entry.
    ///
    /// Memento-style: hover shows the definition, so reading a line never needs
    /// a click. Falls back to "no entry" text rather than nothing, so the user
    /// can tell a missing dictionary from a broken feature.
    fn paint_word_popup(&self, ctx: &egui::Context) {
        // Locked: show only the clicked word, never the cursor position.
        // Unlocked: hover wins, so reading a line needs no click.
        let token = if self.popup_locked {
            self.selected_word.as_ref()
        } else {
            self.selected_word
                .as_ref()
                .or(self.line_interaction.hovered.as_ref())
        };
        let Some(token) = token else {
            return;
        };
        let Some(def) = self.reading_dictionary.lookup(token) else {
            return;
        };

        egui::Window::new("word")
            .collapsible(false)
            .resizable(false)
            .title_bar(false)
            .frame(egui::Frame::popup(&ctx.style()))
            .default_pos(ctx.pointer_hover_pos().unwrap_or_default())
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    ui.label(egui::RichText::new(def.term.as_str()).strong());
                    let shown_reading = def.reading.as_deref().or(token.reading.as_deref());
                    if let Some(reading) = shown_reading {
                        ui.label(egui::RichText::new(reading).weak());
                    }
                });
                for meaning in &def.meanings {
                    ui.label(meaning.as_str());
                }
            });
    }
    fn paint_settings_window(&mut self, ctx: &egui::Context) {
        let mut open = self.settings_open;
        let sub_tracks = self
            .mpv
            .as_ref()
            .map(|m| m.sub_tracks())
            .unwrap_or_default();
        let current_sub = self.mpv.as_ref().map(|m| m.current_sub_id()).unwrap_or(0);
        let mut sub_pick: Option<i64> = None;
        let mode_label = self.sub_mode().as_str();
        let primary_delay = self.effective_delay_primary();
        let secondary_delay = self.effective_delay_secondary();
        let primary_override = self.delay_primary_ephemeral.is_some();
        let secondary_override = self.delay_secondary_ephemeral.is_some();
        let mut sub_action: Option<SubUiAction> = None;
        egui::Window::new("Player settings")
            .open(&mut open)
            .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
            .show(ctx, |ui| {
                let s = &mut self.settings;

                ui.horizontal(|ui| {
                    ui.label("Controls:");
                    egui::ComboBox::from_id_salt("controls_mode")
                        .selected_text(&s.controls)
                        .show_ui(ui, |ui| {
                            ui.selectable_value(&mut s.controls, CONTROLS_AUTO.to_string(), "auto");
                            ui.selectable_value(
                                &mut s.controls,
                                CONTROLS_ALWAYS.to_string(),
                                "always",
                            );
                            ui.selectable_value(
                                &mut s.controls,
                                CONTROLS_NEVER.to_string(),
                                "never",
                            );
                        });
                });
                ui.checkbox(&mut s.show_title, "Show media title overlay");
                ui.checkbox(&mut s.show_progress, "Show progress bar");
                ui.checkbox(&mut s.loop_playlist, "Loop playlist");
                ui.separator();
                ui.checkbox(&mut s.borderless, "Borderless window");
                ui.checkbox(&mut s.always_on_top, "Always on top");
                ui.checkbox(&mut s.fullscreen, "Fullscreen");
                ui.separator();
                ui.horizontal(|ui| {
                    ui.label("Font scale:");
                    ui.add(egui::Slider::new(&mut s.font_scale, 0.5..=2.0));
                });
                ui.horizontal(|ui| {
                    ui.label("Overlay opacity:");
                    ui.add(egui::Slider::new(&mut s.overlay_opacity, 0.1..=1.0));
                });
                ui.horizontal(|ui| {
                    ui.label("Theme:");
                    egui::ComboBox::from_id_salt("theme")
                        .selected_text(&s.theme)
                        .show_ui(ui, |ui| {
                            for t in crate::player_ui::settings::THEMES {
                                ui.selectable_value(
                                    &mut s.theme,
                                    t.to_string(),
                                    *t,
                                );
                            }
                        });
                });
                ui.horizontal(|ui| {
                    ui.label("Accent (hex, empty = theme default):");
                    ui.text_edit_singleline(&mut s.accent);
                });
                ui.horizontal(|ui| {
                    ui.label("Rounding:");
                    ui.add(egui::Slider::new(&mut s.rounding, 0.0..=24.0));
                });
                ui.separator();
                ui.heading("Subtitles");
                ui.horizontal(|ui| {
                    ui.label("Mode:");
                    egui::ComboBox::from_id_salt("sub_mode")
                        .selected_text(mode_label)
                        .show_ui(ui, |ui| {
                            for mode in SubtitleMode::ALL {
                                ui.selectable_value(
                                    &mut s.sub_mode,
                                    mode.as_str().to_string(),
                                    mode.as_str(),
                                );
                            }
                        });
                    if ui.button("Cycle (ctrl+m)").clicked() {
                        sub_action = Some(SubUiAction::CycleMode);
                    }
                    if ui.button("Toggle stack (ctrl+s)").clicked() {
                        sub_action = Some(SubUiAction::ToggleSecondary);
                    }
                });
                ui.checkbox(&mut s.sub_pause_end, "Pause when a subtitle ends");
                ui.label("Sync (nudge with ctrl+[ / ctrl+], shift for the stack):");
                ui.horizontal(|ui| {
                    ui.label(format!("Primary: {:+.2}s", primary_delay));
                    if ui.button("-0.1").clicked() {
                        sub_action = Some(SubUiAction::Nudge {
                            secondary: false,
                            delta: -0.1,
                        });
                    }
                    if ui.button("+0.1").clicked() {
                        sub_action = Some(SubUiAction::Nudge {
                            secondary: false,
                            delta: 0.1,
                        });
                    }
                    if ui.button("reset").clicked() {
                        sub_action = Some(SubUiAction::Reset(false));
                    }
                    if primary_override {
                        ui.label("(session override)");
                    }
                });
                ui.horizontal(|ui| {
                    ui.label(format!("Stack: {:+.2}s", secondary_delay));
                    if ui.button("-0.1").clicked() {
                        sub_action = Some(SubUiAction::Nudge {
                            secondary: true,
                            delta: -0.1,
                        });
                    }
                    if ui.button("+0.1").clicked() {
                        sub_action = Some(SubUiAction::Nudge {
                            secondary: true,
                            delta: 0.1,
                        });
                    }
                    if ui.button("reset").clicked() {
                        sub_action = Some(SubUiAction::Reset(true));
                    }
                    if secondary_override {
                        ui.label("(session override)");
                    }
                });
                ui.label(format!(
                    "Global defaults: {:+.2}s / {:+.2}s (max ±{:.0}s)",
                    s.sub_delay_primary, s.sub_delay_secondary, MAX_SUB_DELAY
                ));
                if !sub_tracks.is_empty() {
                    ui.horizontal(|ui| {
                        ui.label("Track:");
                        let current_label = if current_sub == 0 {
                            "off".to_string()
                        } else {
                            sub_tracks
                                .iter()
                                .find(|t| t.id == current_sub)
                                .map(|t| t.label())
                                .unwrap_or_else(|| current_sub.to_string())
                        };
                        egui::ComboBox::from_id_salt("settings_sub_track")
                            .selected_text(current_label)
                            .show_ui(ui, |ui| {
                                if ui.selectable_label(current_sub == 0, "off").clicked() {
                                    sub_pick = Some(0);
                                }
                                for t in &sub_tracks {
                                    if ui.selectable_label(t.id == current_sub, t.label()).clicked()
                                    {
                                        sub_pick = Some(t.id);
                                    }
                                }
                            });
                        ui.label("Stack:");
                        egui::ComboBox::from_id_salt("settings_sub_secondary")
                            .selected_text(if s.sub_secondary_id == 0 {
                                "off".to_string()
                            } else {
                                sub_tracks
                                    .iter()
                                    .find(|t| t.id == s.sub_secondary_id)
                                    .map(|t| t.label())
                                    .unwrap_or_else(|| s.sub_secondary_id.to_string())
                            })
                            .show_ui(ui, |ui| {
                                if ui
                                    .selectable_label(s.sub_secondary_id == 0, "off")
                                    .clicked()
                                {
                                    s.sub_secondary_id = 0;
                                }
                                for t in &sub_tracks {
                                    if ui
                                        .selectable_label(t.id == s.sub_secondary_id, t.label())
                                        .clicked()
                                    {
                                        s.sub_secondary_id = t.id;
                                    }
                                }
                            });
                    });
                }
                ui.horizontal(|ui| {
                    ui.label("Position:");
                    ui.add(egui::Slider::new(&mut s.sub_pos, 0..=100).text("0 = top, 100 = bottom"));
                });
                ui.horizontal(|ui| {
                    ui.label("Font:");
                    ui.text_edit_singleline(&mut s.sub_font);
                });
                ui.horizontal(|ui| {
                    ui.label("Font size:");
                    ui.add(egui::Slider::new(&mut s.sub_font_size, 10.0..=120.0));
                });
                ui.horizontal(|ui| {
                    ui.label("Scale:");
                    ui.add(egui::Slider::new(&mut s.sub_scale, 0.1..=5.0));
                });
                ui.horizontal(|ui| {
                    ui.label("Text color (hex, empty = default):");
                    ui.text_edit_singleline(&mut s.sub_color);
                });
                ui.horizontal(|ui| {
                    ui.label("Border color:");
                    ui.text_edit_singleline(&mut s.sub_border_color);
                });
                ui.horizontal(|ui| {
                    ui.label("Border size:");
                    ui.add(egui::Slider::new(&mut s.sub_border_size, 0.0..=10.0));
                });
                ui.checkbox(
                    &mut s.sub_ass_override,
                    "Force styling on ASS subtitles (needed for youtube/position/scale)",
                );
                ui.separator();
                ui.heading("Video framing");
                ui.horizontal(|ui| {
                    ui.label("Pan X:");
                    ui.add(egui::Slider::new(&mut s.video_pan_x, -1.0..=1.0));
                });
                ui.horizontal(|ui| {
                    ui.label("Pan Y:");
                    ui.add(egui::Slider::new(&mut s.video_pan_y, -1.0..=1.0));
                });
                ui.horizontal(|ui| {
                    ui.label("Zoom:");
                    ui.add(egui::Slider::new(&mut s.video_zoom, 0.5..=4.0));
                });
                ui.separator();
                ui.heading("SRS / Anki");
                ui.horizontal(|ui| {
                    ui.label("AnkiConnect URL:");
                    ui.text_edit_singleline(&mut s.srs_url);
                });
                ui.horizontal(|ui| {
                    ui.label("Deck:");
                    ui.text_edit_singleline(&mut s.srs_deck);
                    ui.label("Model:");
                    ui.text_edit_singleline(&mut s.srs_model);
                });
                ui.horizontal(|ui| {
                    ui.label("Tags:");
                    ui.text_edit_singleline(&mut s.srs_tags);
                });
                ui.checkbox(&mut s.srs_screenshot, "Attach screenshot");
                ui.checkbox(&mut s.srs_audio, "Attach audio clip");
                ui.horizontal(|ui| {
                    ui.label("Audio padding (s):");
                    ui.add(egui::Slider::new(&mut s.srs_audio_pad, 0.0..=2.0));
                });
                ui.separator();
                ui.heading("Anime trackers");
                ui.horizontal(|ui| {
                    ui.label("AniList token:");
                    ui.add(
                        egui::TextEdit::singleline(&mut s.anilist_token)
                            .password(true)
                            .desired_width(360.0),
                    );
                });
                ui.horizontal(|ui| {
                    ui.label("MAL client ID:");
                    ui.add(
                        egui::TextEdit::singleline(&mut s.mal_client_id)
                            .desired_width(360.0),
                    );
                });
                ui.horizontal(|ui| {
                    ui.label("MAL token:");
                    ui.add(
                        egui::TextEdit::singleline(&mut s.mal_token)
                            .password(true)
                            .desired_width(360.0),
                    );
                });
                ui.weak(
                    "Environment overrides: LIVELINK_ANILIST_TOKEN, LIVELINK_MAL_CLIENT_ID, LIVELINK_MAL_TOKEN",
                );
                ui.separator();
                ui.heading("Hotkeys");
                ui.horizontal(|ui| {
                    ui.label("mpv input.conf:");
                    ui.add(
                        egui::TextEdit::singleline(&mut s.mpv_input_conf)
                            .hint_text("~/.config/mpv/input.conf")
                            .desired_width(360.0),
                    );
                });
                ui.weak("Empty uses config-dir input.conf, config-dir mpv/input.conf, then $HOME/.config/mpv/input.conf.");
                let mut bindings = s.hotkeys.clone();
                let mut changes = Vec::new();
                let mut removals = Vec::new();
                for (key, value) in bindings.clone() {
                    let mut key_text = key.clone();
                    let mut value_text = value.clone();
                    ui.horizontal(|ui| {
                        ui.add(
                            egui::TextEdit::singleline(&mut key_text)
                                .desired_width(160.0),
                        );
                        ui.add(
                            egui::TextEdit::singleline(&mut value_text)
                                .hint_text("action or mpv: command")
                                .desired_width(260.0),
                        );
                        if ui.button("Remove").clicked() {
                            removals.push(key.clone());
                        }
                    });
                    if key_text != key {
                        removals.push(key.clone());
                        changes.push((key_text, value_text));
                    } else if value_text != value {
                        changes.push((key, value_text));
                    }
                }
                for (key, value) in changes {
                    bindings.insert(key, value);
                }
                for key in removals {
                    bindings.remove(&key);
                }
                ui.horizontal(|ui| {
                    ui.add(
                        egui::TextEdit::singleline(&mut self.hotkey_edit_key)
                            .hint_text("Ctrl+Shift+O")
                            .desired_width(160.0),
                    );
                    ui.add(
                        egui::TextEdit::singleline(&mut self.hotkey_edit_value)
                            .hint_text("toggle_pause")
                            .desired_width(260.0),
                    );
                    if ui.button("Add").clicked() {
                        let key = self.hotkey_edit_key.trim();
                        let value = self.hotkey_edit_value.trim();
                        if !key.is_empty() && !value.is_empty() {
                            bindings.insert(key.to_string(), value.to_string());
                            self.hotkey_edit_key.clear();
                            self.hotkey_edit_value.clear();
                        }
                    }
                });
                s.hotkeys = bindings;
                ui.separator();
                ui.horizontal(|ui| {
                    if ui.button("Apply").clicked() {
                        self.apply_viewport_settings(ctx);
                        self.apply_sub_settings();
                        self.theme_applied = false;
                        self.save_settings();
                        self.reload_hotkeys();
                    }
                    if ui.button("Reset defaults").clicked() {
                        self.settings = PlayerUiSettings::default();
                        self.apply_viewport_settings(ctx);
                        self.apply_sub_settings();
                        self.theme_applied = false;
                        self.save_settings();
                        self.reload_hotkeys();
                    }
                });
                ui.label(format!(
                    "settings file: {}",
                    PlayerUiSettings::path(&self.config_dir).display()
                ));
                ui.separator();
                ui.label("shortcuts: press ? for the full hotkey table · space pause · ←/→ seek · ↑/↓ volume · m mute · f fullscreen · , . frame step · v primary lane · j next track · ctrl+m sub mode · ctrl+s stack lane · ctrl+[ ] sub delay (shift = stack) · [ ] sub size · l sub list · d video library · o episode search · y videos button");
            });
        if let Some(id) = sub_pick {
            if let Some(mpv) = &mut self.mpv {
                mpv.set_sub_track(id);
            }
        }
        match sub_action {
            Some(SubUiAction::CycleMode) => self.cycle_sub_mode(),
            Some(SubUiAction::ToggleSecondary) => self.toggle_secondary(),
            Some(SubUiAction::Nudge { secondary, delta }) => self.nudge_delay(secondary, delta),
            Some(SubUiAction::Reset(secondary)) => self.reset_delay(secondary),
            None => {}
        }
        self.settings_open = open;
    }
}

impl eframe::App for PlayerApp {
    fn update(&mut self, ctx: &egui::Context, frame: &mut eframe::Frame) {
        if !self.theme_applied {
            self.apply_theme(ctx);
            self.apply_viewport_settings(ctx);
        }

        self.answer_queries();
        self.drain_commands(ctx);
        // Whisper panel replies are applied here (never inside paint, which
        // must not block on the network).
        self.ws_drain_replies();
        while let Ok(result) = self.post_rx.try_recv() {
            self.channels_error = result.err();
        }

        self.refresh_subtitle_lists();
        self.handle_pause_on_subtitle_end();

        // Ignore shortcuts while a text field has the keyboard (search box,
        // settings inputs, browser root field).
        let typing = ctx.wants_keyboard_input();
        if !typing {
            self.run_hotkeys(ctx);
        }

        self.drain_srs();
        self.drain_channels();
        self.drain_ws();
        self.drain_ocr(ctx);
        self.transcripts.drain_replies();
        self.handle_events();
        self.check_video_decode();
        self.render_mpv(frame);
        self.save_local_progress(false);
        if self.browser_open {
            // The library is a full screen of its own: existing side panels
            // stay mounted but are hidden until the user returns to playback.
            self.paint_video_browser(ctx);
        } else {
            // Panels first, then the central video area (egui gives panels the
            // space they claim; the video takes what remains).
            if self.channels_open {
                self.paint_channels(ctx);
            }
            if self.ws_open {
                self.paint_whisper_subs(ctx);
            }
            if self.transcripts.visible() {
                // The browser only ever names an action; attaching a
                // transcript touches mpv, which this app owns.
                let config_dir = self.config_dir.clone();
                for action in self.transcripts.paint(ctx, &config_dir) {
                    self.apply_transcript_action(action);
                }
            }
            if self.sub_list_open {
                self.paint_subtitle_list(ctx);
            }
            if self.reading_open {
                self.paint_reading(ctx);
                self.paint_word_popup(ctx);
            }
            self.paint_video(ctx);
            self.paint_overlays(ctx);
            self.paint_video_context_menu(ctx);
            self.paint_media_menu(ctx);
            self.paint_hotkey_help(ctx);
            self.paint_ocr(ctx);
        }

        let playing = self.mpv.as_ref().map(|m| m.playing).unwrap_or(false);
        if playing {
            ctx.request_repaint();
        } else {
            ctx.request_repaint_after(Duration::from_millis(200));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn media_end_routing_prefers_the_server_when_it_drives_the_window() {
        assert_eq!(end_action(true, true), EndAction::NotifyServer);
        assert_eq!(end_action(true, false), EndAction::AdvanceLocal);
        assert_eq!(end_action(false, true), EndAction::AdvanceLocal);
        assert_eq!(end_action(false, false), EndAction::AdvanceLocal);
    }

    #[test]
    fn cue_editing_serializes_srt_with_original_order() {
        let cues = vec![
            SubtitleInfo {
                text: "second line".to_string(),
                start: 1.0,
                end: 2.5,
            },
            SubtitleInfo {
                text: "third line".to_string(),
                start: 3.0,
                end: 4.0,
            },
        ];
        let srt = cues_to_srt(&cues);
        assert_eq!(
            srt,
            "1\n00:00:01,000 --> 00:00:02,500\nsecond line\n\n\
             2\n00:00:03,000 --> 00:00:04,000\nthird line\n\n"
        );
    }

    #[test]
    fn deleted_cue_stores_index_and_original_timing() {
        let cue = SubtitleInfo {
            text: "gone".to_string(),
            start: 0.25,
            end: 1.25,
        };
        let deleted = DeletedCue {
            sid: 12,
            index: 3,
            cue: cue.clone(),
        };
        assert_eq!(deleted.cue, cue);
        assert_eq!(deleted.index, 3);
    }

    #[test]
    fn redundant_transition_stops_are_ignored_when_server_driven() {
        // Server-driven window, media already ended: transition stop ignored.
        assert!(!apply_stop(true, false));
        // Server-driven window mid-playback: a real stop.
        assert!(apply_stop(true, true));
        // Local window: every stop applies.
        assert!(apply_stop(false, false));
        assert!(apply_stop(false, true));
    }
}
