//! Hotkey registry for the standalone player.
//!
//! Two layers are merged, in this order:
//!
//! 1. defaults that port Animebook's player keys and the player's own
//!    library/reading shortcuts;
//! 2. an optional mpv `input.conf` file, every active binding translated to
//!    either an mpv command or the closest native action.
//!
//! User settings can then rebind any key with `hotkeys = { "Ctrl+P" =
//! "toggle_pause" }`. `ignore` / `none` unbinds a key.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use eframe::egui;

/// One key combination.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Hotkey {
    pub key: egui::Key,
    pub ctrl: bool,
    pub shift: bool,
    pub alt: bool,
}

impl Hotkey {
    pub const fn new(key: egui::Key) -> Self {
        Self {
            key,
            ctrl: false,
            shift: false,
            alt: false,
        }
    }

    pub const fn ctrl(mut self) -> Self {
        self.ctrl = true;
        self
    }

    pub const fn shift(mut self) -> Self {
        self.shift = true;
        self
    }

    pub const fn alt(mut self) -> Self {
        self.alt = true;
        self
    }

    /// Parse `Ctrl+Shift+O`, `ALT+.`, `SPACE`, `PGUP`, etc.
    pub fn parse(text: &str) -> Option<Self> {
        let parts: Vec<&str> = text
            .trim()
            .split('+')
            .map(str::trim)
            .filter(|part| !part.is_empty())
            .collect();
        if parts.is_empty() {
            return None;
        }
        let key_name = parts.last()?;
        let key = parse_key(key_name)?;
        let mut hotkey = Self::new(key);
        for part in &parts[..parts.len() - 1] {
            match part.to_ascii_lowercase().as_str() {
                "ctrl" | "control" | "cmd" | "meta" | "super" => hotkey.ctrl = true,
                "shift" => hotkey.shift = true,
                "alt" | "altgr" => hotkey.alt = true,
                _ => return None,
            }
        }
        // mpv `input.conf` is case-sensitive: an unmodified uppercase `D`
        // means Shift+D. With explicit modifiers (`Ctrl+A`), uppercase is a
        // conventional spelling, not a shift request.
        let has_modifier = parts.len() > 1;
        let single_uppercase_letter = key_name.len() == 1
            && key_name
                .chars()
                .next()
                .map(|c| c.is_ascii_uppercase())
                .unwrap_or(false);
        if !has_modifier && single_uppercase_letter {
            hotkey.shift = true;
        }
        Some(hotkey)
    }

    /// Canonical display form used in help and settings.
    pub fn display(&self) -> String {
        let mut parts = Vec::new();
        if self.ctrl {
            parts.push("Ctrl".to_string());
        }
        if self.shift {
            parts.push("Shift".to_string());
        }
        if self.alt {
            parts.push("Alt".to_string());
        }
        parts.push(key_display(self.key));
        parts.join("+")
    }

    fn pressed_with(&self, input: &egui::InputState, key: egui::Key) -> bool {
        input.key_pressed(key)
            && input.modifiers.ctrl == self.ctrl
            && input.modifiers.shift == self.shift
            && input.modifiers.alt == self.alt
    }

    /// Whether this exact combination was pressed this frame.
    pub fn pressed(&self, input: &egui::InputState) -> bool {
        self.pressed_with(input, self.key)
    }
}

fn parse_key(name: &str) -> Option<egui::Key> {
    let normalized = name.trim().to_ascii_lowercase();
    let key = match normalized.as_str() {
        "space" | "spacebar" => egui::Key::Space,
        "left" => egui::Key::ArrowLeft,
        "right" => egui::Key::ArrowRight,
        "up" => egui::Key::ArrowUp,
        "down" => egui::Key::ArrowDown,
        "esc" | "escape" => egui::Key::Escape,
        "enter" | "return" => egui::Key::Enter,
        "tab" => egui::Key::Tab,
        "backspace" => egui::Key::Backspace,
        "insert" => egui::Key::Insert,
        "del" | "delete" => egui::Key::Delete,
        "home" => egui::Key::Home,
        "end" => egui::Key::End,
        "pgup" | "pageup" | "prior" => egui::Key::PageUp,
        "pgdwn" | "pagedown" | "next" => egui::Key::PageDown,
        "copy" => egui::Key::Copy,
        "cut" => egui::Key::Cut,
        "paste" => egui::Key::Paste,
        "colon" => egui::Key::Colon,
        "comma" => egui::Key::Comma,
        "backslash" => egui::Key::Backslash,
        "slash" => egui::Key::Slash,
        "pipe" | "bar" | "verticalbar" => egui::Key::Pipe,
        "question" | "questionmark" | "?" => egui::Key::Questionmark,
        "openbracket" | "lbracket" | "[" => egui::Key::OpenBracket,
        "closebracket" | "rbracket" | "]" => egui::Key::CloseBracket,
        "backtick" | "grave" | "`" => egui::Key::Backtick,
        "minus" | "-" => egui::Key::Minus,
        "period" | "." => egui::Key::Period,
        "plus" | "+" => egui::Key::Plus,
        "equals" | "equal" | "=" => egui::Key::Equals,
        "semicolon" | ";" => egui::Key::Semicolon,
        "quote" | "'" => egui::Key::Quote,
        "0" => egui::Key::Num0,
        "1" => egui::Key::Num1,
        "2" => egui::Key::Num2,
        "3" => egui::Key::Num3,
        "4" => egui::Key::Num4,
        "5" => egui::Key::Num5,
        "6" => egui::Key::Num6,
        "7" => egui::Key::Num7,
        "8" => egui::Key::Num8,
        "9" => egui::Key::Num9,
        other => {
            let mut chars = other.chars();
            let letter = chars.next()?;
            if chars.next().is_some() || !letter.is_ascii_alphabetic() {
                return None;
            }
            match letter.to_ascii_uppercase() {
                'A' => egui::Key::A,
                'B' => egui::Key::B,
                'C' => egui::Key::C,
                'D' => egui::Key::D,
                'E' => egui::Key::E,
                'F' => egui::Key::F,
                'G' => egui::Key::G,
                'H' => egui::Key::H,
                'I' => egui::Key::I,
                'J' => egui::Key::J,
                'K' => egui::Key::K,
                'L' => egui::Key::L,
                'M' => egui::Key::M,
                'N' => egui::Key::N,
                'O' => egui::Key::O,
                'P' => egui::Key::P,
                'Q' => egui::Key::Q,
                'R' => egui::Key::R,
                'S' => egui::Key::S,
                'T' => egui::Key::T,
                'U' => egui::Key::U,
                'V' => egui::Key::V,
                'W' => egui::Key::W,
                'X' => egui::Key::X,
                'Y' => egui::Key::Y,
                'Z' => egui::Key::Z,
                _ => return None,
            }
        }
    };
    Some(key)
}

fn key_display(key: egui::Key) -> String {
    match key {
        egui::Key::Space => "Space".to_string(),
        egui::Key::ArrowLeft => "←".to_string(),
        egui::Key::ArrowRight => "→".to_string(),
        egui::Key::ArrowUp => "↑".to_string(),
        egui::Key::ArrowDown => "↓".to_string(),
        egui::Key::PageUp => "PgUp".to_string(),
        egui::Key::PageDown => "PgDwn".to_string(),
        egui::Key::Minus => "-".to_string(),
        egui::Key::Period => ".".to_string(),
        egui::Key::Plus => "+".to_string(),
        egui::Key::Equals => "=".to_string(),
        egui::Key::Comma => ",".to_string(),
        egui::Key::OpenBracket => "[".to_string(),
        egui::Key::CloseBracket => "]".to_string(),
        egui::Key::Semicolon => ";".to_string(),
        egui::Key::Questionmark => "?".to_string(),
        egui::Key::Slash => "/".to_string(),
        egui::Key::Backslash => "\\".to_string(),
        egui::Key::Quote => "'".to_string(),
        egui::Key::Backtick => "`".to_string(),
        egui::Key::Colon => ":".to_string(),
        egui::Key::Pipe => "|".to_string(),
        other => format!("{other:?}").trim_start_matches("Num").to_string(),
    }
}

/// One native action. Raw mpv commands are stored separately, not here.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AppAction {
    TogglePause,
    SeekForward(u8),
    SeekBackward(u8),
    SeekPercent(u8),
    SeekStart,
    SeekEnd,
    FrameStep,
    FrameBackStep,
    PlayNext,
    PlayPrevious,
    SpeedUp,
    SpeedDown,
    SpeedReset,
    VolumeUp,
    VolumeDown,
    ToggleMute,

    ToggleFullscreen,
    ToggleControls,
    ToggleUi,
    ToggleSettings,
    ToggleHotkeyHelp,
    ToggleBrowser,
    ToggleBackButton,
    ToggleReadingPanel,
    ToggleWhisperPanel,
    ToggleChannelPanel,
    MineWord,
    ToggleWordPopup,

    EpisodeSearch,
    EpisodeSearchEditTitle,
    EpisodeSearchEditTitleOnly,

    ReplayCurrentSubtitle,
    PreviousSubtitle,
    NextSubtitle,
    TogglePrimarySubtitles,
    ToggleSecondarySubtitles,
    ToggleAssOverride,
    CycleSubtitleMode,
    CycleSubtitleTrack,
    OpenSubtitleList,
    OpenSubtitleSelection,
    OpenAudioTracks,
    OpenVideoTracks,
    OpenChapters,
    OpenPlaylist,
    OpenOptions,
    OpenProperties,
    OpenProfiles,
    OpenAudioDevices,

    SubtitlePositionUp,
    SubtitlePositionDown,
    SubtitleScaleUp,
    SubtitleScaleDown,
    PrimarySubtitleFontSizeUp,
    PrimarySubtitleFontSizeDown,
    SecondarySubtitleFontSizeUp,
    SecondarySubtitleFontSizeDown,
    PrimarySubtitleWeightUp,
    PrimarySubtitleWeightDown,
    SecondarySubtitleWeightUp,
    SecondarySubtitleWeightDown,
    PrimarySubtitleShadowUp,
    PrimarySubtitleShadowDown,
    SecondarySubtitleShadowUp,
    SecondarySubtitleShadowDown,
    SubtitleFontSizeUpAll,
    SubtitleFontSizeDownAll,
    PrimarySubtitleDelayEarlier,
    PrimarySubtitleDelayLater,
    SecondarySubtitleDelayEarlier,
    SecondarySubtitleDelayLater,

    CopyCurrentSubtitle,
    ExportCurrentSubtitle,
    CopyScreenshot,

    VideoPanRight,
    VideoPanLeft,
    VideoPanDown,
    VideoPanUp,
    VideoZoomIn,
    VideoZoomOut,
    ResetVideoGeometry,
    ContrastDown,
    ContrastUp,
    BrightnessDown,
    BrightnessUp,
    GammaDown,
    GammaUp,
    SaturationDown,
    SaturationUp,
    CycleVideoAspect,
    ToggleDeinterlace,

    CycleAutoPauseMode,
    SkipAutoPause,
    DeleteCurrentCue,
    UndoDeleteCue,
    RemoveSubtitleTracks,
    CycleAudioTrack,
    CycleSubtitleOrder,
    OcrCurrentFrame,
    ToggleTranscripts,

    QuitWithWatchLater,
}

impl AppAction {
    /// Stable name used by the `hotkeys` setting map.
    pub fn name(self) -> &'static str {
        use AppAction::*;
        match self {
            TogglePause => "toggle_pause",
            SeekForward(seconds) => match seconds {
                1 => "seek_forward_1",
                5 => "seek_forward_5",
                15 => "seek_forward_15",
                30 => "seek_forward_30",
                87 => "seek_forward_87",
                90 => "seek_forward_90",
                _ => "seek_forward",
            },
            SeekBackward(seconds) => match seconds {
                1 => "seek_backward_1",
                5 => "seek_backward_5",
                15 => "seek_backward_15",
                30 => "seek_backward_30",
                87 => "seek_backward_87",
                90 => "seek_backward_90",
                _ => "seek_backward",
            },
            SeekPercent(percent) => match percent {
                0 => "seek_percent_0",
                10 => "seek_percent_10",
                20 => "seek_percent_20",
                30 => "seek_percent_30",
                40 => "seek_percent_40",
                50 => "seek_percent_50",
                60 => "seek_percent_60",
                70 => "seek_percent_70",
                80 => "seek_percent_80",
                90 => "seek_percent_90",
                _ => "seek_percent",
            },
            SeekStart => "seek_start",
            SeekEnd => "seek_end",
            FrameStep => "frame_step",
            FrameBackStep => "frame_back_step",
            PlayNext => "playlist_next",
            PlayPrevious => "playlist_previous",
            SpeedUp => "speed_up",
            SpeedDown => "speed_down",
            SpeedReset => "speed_reset",
            VolumeUp => "volume_up",
            VolumeDown => "volume_down",
            ToggleMute => "toggle_mute",
            ToggleFullscreen => "toggle_fullscreen",
            ToggleControls => "toggle_controls",
            ToggleUi => "toggle_ui",
            ToggleSettings => "open_settings",
            ToggleHotkeyHelp => "open_hotkey_help",
            ToggleBrowser => "toggle_library",
            ToggleBackButton => "toggle_videos_button",
            ToggleReadingPanel => "toggle_reading_panel",
            ToggleWhisperPanel => "toggle_whisper_panel",
            ToggleChannelPanel => "toggle_channel_panel",
            MineWord => "mine_word",
            ToggleWordPopup => "toggle_word_popup",
            EpisodeSearch => "episode_search",
            EpisodeSearchEditTitle => "episode_search_edit_title",
            EpisodeSearchEditTitleOnly => "episode_search_edit_title_only",
            ReplayCurrentSubtitle => "replay_current_subtitle",
            PreviousSubtitle => "previous_subtitle",
            NextSubtitle => "next_subtitle",
            TogglePrimarySubtitles => "toggle_primary_subtitles",
            ToggleSecondarySubtitles => "toggle_secondary_subtitles",
            ToggleAssOverride => "toggle_ass_override",
            CycleSubtitleMode => "cycle_subtitle_mode",
            CycleSubtitleTrack => "cycle_subtitle_track",
            OpenSubtitleList => "open_subtitle_list",
            OpenSubtitleSelection => "open_subtitle_selection",
            OpenAudioTracks => "open_audio_tracks",
            OpenVideoTracks => "open_video_tracks",
            OpenChapters => "open_chapters",
            OpenPlaylist => "open_playlist",
            OpenOptions => "open_options",
            OpenProperties => "open_properties",
            OpenProfiles => "open_profiles",
            OpenAudioDevices => "open_audio_devices",
            SubtitlePositionUp => "subtitle_position_up",
            SubtitlePositionDown => "subtitle_position_down",
            SubtitleScaleUp => "subtitle_scale_up",
            SubtitleScaleDown => "subtitle_scale_down",
            PrimarySubtitleFontSizeUp => "subtitle1_font_size_up",
            PrimarySubtitleFontSizeDown => "subtitle1_font_size_down",
            SecondarySubtitleFontSizeUp => "subtitle2_font_size_up",
            SecondarySubtitleFontSizeDown => "subtitle2_font_size_down",
            PrimarySubtitleWeightUp => "subtitle1_weight_up",
            PrimarySubtitleWeightDown => "subtitle1_weight_down",
            SecondarySubtitleWeightUp => "subtitle2_weight_up",
            SecondarySubtitleWeightDown => "subtitle2_weight_down",
            PrimarySubtitleShadowUp => "subtitle1_shadow_up",
            PrimarySubtitleShadowDown => "subtitle1_shadow_down",
            SecondarySubtitleShadowUp => "subtitle2_shadow_up",
            SecondarySubtitleShadowDown => "subtitle2_shadow_down",
            SubtitleFontSizeUpAll => "subtitle_font_size_up_all",
            SubtitleFontSizeDownAll => "subtitle_font_size_down_all",
            PrimarySubtitleDelayEarlier => "subtitle1_delay_earlier",
            PrimarySubtitleDelayLater => "subtitle1_delay_later",
            SecondarySubtitleDelayEarlier => "subtitle2_delay_earlier",
            SecondarySubtitleDelayLater => "subtitle2_delay_later",
            CopyCurrentSubtitle => "copy_current_subtitle",
            ExportCurrentSubtitle => "export_current_subtitle",
            CopyScreenshot => "copy_screenshot",
            VideoPanRight => "video_pan_right",
            VideoPanLeft => "video_pan_left",
            VideoPanDown => "video_pan_down",
            VideoPanUp => "video_pan_up",
            VideoZoomIn => "video_zoom_in",
            VideoZoomOut => "video_zoom_out",
            ResetVideoGeometry => "reset_video_geometry",
            ContrastDown => "contrast_down",
            ContrastUp => "contrast_up",
            BrightnessDown => "brightness_down",
            BrightnessUp => "brightness_up",
            GammaDown => "gamma_down",
            GammaUp => "gamma_up",
            SaturationDown => "saturation_down",
            SaturationUp => "saturation_up",
            CycleVideoAspect => "cycle_video_aspect",
            ToggleDeinterlace => "toggle_deinterlace",
            CycleAutoPauseMode => "cycle_auto_pause_mode",
            SkipAutoPause => "skip_auto_pause",
            DeleteCurrentCue => "delete_current_cue",
            UndoDeleteCue => "undo_delete_cue",
            RemoveSubtitleTracks => "remove_subtitle_tracks",
            CycleAudioTrack => "cycle_audio_track",
            CycleSubtitleOrder => "cycle_subtitle_order",
            OcrCurrentFrame => "ocr_current_frame",
            ToggleTranscripts => "toggle_transcripts",
            QuitWithWatchLater => "quit_watch_later",
        }
    }

    /// Parse a stable action name. Unknown names unbind nothing and are
    /// reported to the caller as an error.
    pub fn parse(name: &str) -> Result<Self, String> {
        use AppAction::*;
        let action = match name.trim().to_ascii_lowercase().as_str() {
            "toggle_pause" | "play_pause" => TogglePause,
            "seek_forward_1" => SeekForward(1),
            "seek_forward_5" => SeekForward(5),
            "seek_forward_15" => SeekForward(15),
            "seek_forward_30" => SeekForward(30),
            "seek_forward_87" => SeekForward(87),
            "seek_forward_90" => SeekForward(90),
            "seek_forward" => SeekForward(10),
            "seek_backward_1" => SeekBackward(1),
            "seek_backward_5" => SeekBackward(5),
            "seek_backward_15" => SeekBackward(15),
            "seek_backward_30" => SeekBackward(30),
            "seek_backward_87" => SeekBackward(87),
            "seek_backward_90" => SeekBackward(90),
            "seek_backward" => SeekBackward(10),
            "seek_percent_0" => SeekPercent(0),
            "seek_percent_10" => SeekPercent(10),
            "seek_percent_20" => SeekPercent(20),
            "seek_percent_30" => SeekPercent(30),
            "seek_percent_40" => SeekPercent(40),
            "seek_percent_50" => SeekPercent(50),
            "seek_percent_60" => SeekPercent(60),
            "seek_percent_70" => SeekPercent(70),
            "seek_percent_80" => SeekPercent(80),
            "seek_percent_90" => SeekPercent(90),
            "seek_percent_100" => SeekPercent(100),
            "seek_start" | "seek_home" => SeekStart,
            "seek_end" => SeekEnd,
            "frame_step" => FrameStep,
            "frame_back_step" => FrameBackStep,
            "playlist_next" | "play_next" => PlayNext,
            "playlist_previous" | "play_prev" => PlayPrevious,
            "speed_up" => SpeedUp,
            "speed_down" => SpeedDown,
            "speed_reset" => SpeedReset,
            "volume_up" => VolumeUp,
            "volume_down" => VolumeDown,
            "toggle_mute" | "mute" => ToggleMute,
            "toggle_fullscreen" | "fullscreen" => ToggleFullscreen,
            "toggle_controls" | "toggle_osc" => ToggleControls,
            "toggle_ui" => ToggleUi,
            "open_settings" | "open_options" => ToggleSettings,
            "open_hotkey_help" | "show_bindings" => ToggleHotkeyHelp,
            "toggle_library" | "toggle_browser" => ToggleBrowser,
            "toggle_videos_button" | "toggle_back_button" => ToggleBackButton,
            "toggle_reading_panel" | "reading" => ToggleReadingPanel,
            "toggle_whisper_panel" | "whisper" => ToggleWhisperPanel,
            "toggle_channel_panel" | "channels" => ToggleChannelPanel,
            "mine_word" => MineWord,
            "toggle_word_popup" => ToggleWordPopup,
            "episode_search" => EpisodeSearch,
            "episode_search_edit_title" => EpisodeSearchEditTitle,
            "episode_search_edit_title_only" => EpisodeSearchEditTitleOnly,
            "replay_current_subtitle" | "replay_caption" => ReplayCurrentSubtitle,
            "previous_subtitle" | "previous_caption" => PreviousSubtitle,
            "next_subtitle" | "next_caption" => NextSubtitle,
            "toggle_primary_subtitles" | "toggle_main_caption" => TogglePrimarySubtitles,
            "toggle_secondary_subtitles" | "toggle_subtitle2" => ToggleSecondarySubtitles,
            "toggle_ass_override" | "toggle_ass_subtitles" => ToggleAssOverride,
            "cycle_subtitle_mode" => CycleSubtitleMode,
            "cycle_subtitle_track" | "cycle_subtitles" => CycleSubtitleTrack,
            "open_subtitle_list" | "open_subtitles" => OpenSubtitleList,
            "open_subtitle_selection" | "subtitle_selection" => OpenSubtitleSelection,
            "open_audio_tracks" | "audio" => OpenAudioTracks,
            "open_video_tracks" | "video" => OpenVideoTracks,
            "open_chapters" | "chapters" => OpenChapters,
            "open_playlist" | "playlist" => OpenPlaylist,
            "open_properties" | "properties" => OpenProperties,
            "open_profiles" | "profiles" => OpenProfiles,
            "open_audio_devices" | "audio_devices" => OpenAudioDevices,
            "subtitle_position_up" => SubtitlePositionUp,
            "subtitle_position_down" => SubtitlePositionDown,
            "subtitle_scale_up" => SubtitleScaleUp,
            "subtitle_scale_down" => SubtitleScaleDown,
            "subtitle1_font_size_up" => PrimarySubtitleFontSizeUp,
            "subtitle1_font_size_down" => PrimarySubtitleFontSizeDown,
            "subtitle2_font_size_up" => SecondarySubtitleFontSizeUp,
            "subtitle2_font_size_down" => SecondarySubtitleFontSizeDown,
            "subtitle1_weight_up" => PrimarySubtitleWeightUp,
            "subtitle1_weight_down" => PrimarySubtitleWeightDown,
            "subtitle2_weight_up" => SecondarySubtitleWeightUp,
            "subtitle2_weight_down" => SecondarySubtitleWeightDown,
            "subtitle1_shadow_up" => PrimarySubtitleShadowUp,
            "subtitle1_shadow_down" => PrimarySubtitleShadowDown,
            "subtitle2_shadow_up" => SecondarySubtitleShadowUp,
            "subtitle2_shadow_down" => SecondarySubtitleShadowDown,
            "subtitle_font_size_up_all" => SubtitleFontSizeUpAll,
            "subtitle_font_size_down_all" => SubtitleFontSizeDownAll,
            "subtitle1_delay_earlier" => PrimarySubtitleDelayEarlier,
            "subtitle1_delay_later" => PrimarySubtitleDelayLater,
            "subtitle2_delay_earlier" => SecondarySubtitleDelayEarlier,
            "subtitle2_delay_later" => SecondarySubtitleDelayLater,
            "copy_current_subtitle" => CopyCurrentSubtitle,
            "export_current_subtitle" => ExportCurrentSubtitle,
            "copy_screenshot" => CopyScreenshot,
            "video_pan_right" => VideoPanRight,
            "video_pan_left" => VideoPanLeft,
            "video_pan_down" => VideoPanDown,
            "video_pan_up" => VideoPanUp,
            "video_zoom_in" => VideoZoomIn,
            "video_zoom_out" => VideoZoomOut,
            "reset_video_geometry" => ResetVideoGeometry,
            "contrast_down" => ContrastDown,
            "contrast_up" => ContrastUp,
            "brightness_down" => BrightnessDown,
            "brightness_up" => BrightnessUp,
            "gamma_down" => GammaDown,
            "gamma_up" => GammaUp,
            "saturation_down" => SaturationDown,
            "saturation_up" => SaturationUp,
            "cycle_video_aspect" => CycleVideoAspect,
            "toggle_deinterlace" => ToggleDeinterlace,
            "cycle_auto_pause_mode" => CycleAutoPauseMode,
            "skip_auto_pause" => SkipAutoPause,
            "delete_current_cue" => DeleteCurrentCue,
            "undo_delete_cue" => UndoDeleteCue,
            "remove_subtitle_tracks" => RemoveSubtitleTracks,
            "cycle_audio_track" | "cycle_audio" => CycleAudioTrack,
            "cycle_subtitle_order" => CycleSubtitleOrder,
            "ocr_current_frame" | "ocr" => OcrCurrentFrame,
            "toggle_transcripts" | "transcripts" => ToggleTranscripts,
            "quit_watch_later" | "quit" => QuitWithWatchLater,
            _ => return Err(format!("unknown hotkey action '{name}'")),
        };
        Ok(action)
    }
}

/// One bound action: either an native action or a raw mpv command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HotkeyCommand {
    App(AppAction),
    Mpv(String),
}

/// Fully merged hotkey map.
#[derive(Debug, Clone)]
pub struct HotkeyConfig {
    bindings: Vec<(Hotkey, HotkeyCommand)>,
    mpv_input_path: Option<PathBuf>,
}

impl HotkeyConfig {
    /// Build defaults, merge the configured mpv `input.conf`, then apply user
    /// `hotkeys` overrides from settings.
    pub fn load(
        hotkey_overrides: &BTreeMap<String, String>,
        mpv_input_conf: &str,
        config_dir: &Path,
    ) -> Self {
        let mut config = Self::default();
        let path = resolve_mpv_input_conf(mpv_input_conf, config_dir);
        if let Some(path) = path.as_deref() {
            config.merge_mpv_input_conf(path);
        }
        for (key_text, action_text) in hotkey_overrides {
            config.apply_setting(key_text, action_text);
        }
        config
    }

    /// Default map: Animebook plus LiveLink's own panels.
    pub fn defaults(&mut self) -> &mut Self {
        for (key, action) in default_bindings() {
            self.set(key, HotkeyCommand::App(action));
        }
        self
    }

    /// Bindings shown by `help` and tests.
    pub fn bindings(&self) -> &[(Hotkey, HotkeyCommand)] {
        &self.bindings
    }

    /// Actions for keys pressed this frame.
    pub fn pressed(&self, input: &egui::InputState) -> Vec<HotkeyCommand> {
        self.bindings
            .iter()
            .filter(|(hotkey, _)| hotkey.pressed(input))
            .map(|(_, command)| command.clone())
            .collect()
    }

    fn set(&mut self, hotkey: Hotkey, command: HotkeyCommand) {
        self.bindings.retain(|(existing, _)| *existing != hotkey);
        self.bindings.push((hotkey, command));
    }

    fn apply_setting(&mut self, key_text: &str, action_text: &str) {
        let Some(hotkey) = Hotkey::parse(key_text) else {
            tracing::warn!(key = %key_text, "invalid hotkey key in player settings");
            return;
        };
        let action_text = action_text.trim();
        if action_text.is_empty() || action_text.eq_ignore_ascii_case("ignore") {
            self.bindings.retain(|(existing, _)| *existing != hotkey);
            return;
        }
        if let Some(command) = action_text.strip_prefix("mpv:") {
            self.set(hotkey, HotkeyCommand::Mpv(command.trim().to_string()));
            return;
        }
        match AppAction::parse(action_text) {
            Ok(action) => self.set(hotkey, HotkeyCommand::App(action)),
            Err(error) => tracing::warn!(%error, "invalid hotkey action in player settings"),
        }
    }

    fn merge_mpv_input_conf(&mut self, path: &Path) {
        self.mpv_input_path = Some(path.to_path_buf());
        let Ok(content) = std::fs::read_to_string(path) else {
            return;
        };
        for line in content.lines() {
            let Some((key_text, command)) = parse_input_conf_line(line) else {
                continue;
            };
            let Some(key) = Hotkey::parse(&key_text) else {
                continue;
            };
            // LiveLink's own library/back-button keys stay stable even when
            // the user's mpv file binds the same keys.
            if matches!(
                (key.key, key.shift, key.alt),
                (egui::Key::Y, false, false) | (egui::Key::D, false, false)
            ) {
                continue;
            }
            if command.trim().eq_ignore_ascii_case("ignore") {
                self.bindings.retain(|(existing, _)| *existing != key);
                continue;
            }
            let translated = translate_mpv_command(command);
            self.merge_mpv_binding(key, translated);
        }
    }

    fn merge_mpv_binding(&mut self, key: Hotkey, command: HotkeyCommand) {
        // A raw mpv command replaces a conflicting default action; a command
        // palette command maps to closest native action instead.
        self.set(key, command);
    }
}

impl Default for HotkeyConfig {
    fn default() -> Self {
        let mut config = Self {
            bindings: Vec::new(),
            mpv_input_path: None,
        };
        config.defaults();
        config
    }
}

fn default_bindings() -> Vec<(Hotkey, AppAction)> {
    use AppAction::*;
    vec![
        (Hotkey::new(egui::Key::Space), TogglePause),
        (Hotkey::new(egui::Key::Enter), ReplayCurrentSubtitle),
        (Hotkey::new(egui::Key::W), TogglePrimarySubtitles),
        (Hotkey::new(egui::Key::W).shift(), SubtitlePositionUp),
        (Hotkey::new(egui::Key::ArrowUp), TogglePrimarySubtitles),
        (Hotkey::new(egui::Key::ArrowUp).shift(), SubtitlePositionUp),
        (Hotkey::new(egui::Key::S), ReplayCurrentSubtitle),
        (Hotkey::new(egui::Key::ArrowDown), ReplayCurrentSubtitle),
        (
            Hotkey::new(egui::Key::ArrowDown).shift(),
            SubtitlePositionDown,
        ),
        (Hotkey::new(egui::Key::ArrowLeft), SeekBackward(1)),
        (Hotkey::new(egui::Key::ArrowLeft).ctrl(), SeekBackward(15)),
        (Hotkey::new(egui::Key::ArrowRight), SeekForward(1)),
        (Hotkey::new(egui::Key::ArrowRight).ctrl(), SeekForward(15)),
        (Hotkey::new(egui::Key::A), PreviousSubtitle),
        (Hotkey::new(egui::Key::D).alt(), NextSubtitle),
        (Hotkey::new(egui::Key::D), ToggleBrowser),
        (Hotkey::new(egui::Key::P), CycleAutoPauseMode),
        (Hotkey::new(egui::Key::Backslash), SkipAutoPause),
        (Hotkey::new(egui::Key::Pipe), SkipAutoPause),
        (Hotkey::new(egui::Key::Delete), DeleteCurrentCue),
        (Hotkey::new(egui::Key::Delete).shift(), RemoveSubtitleTracks),
        (Hotkey::new(egui::Key::U), UndoDeleteCue),
        (Hotkey::new(egui::Key::J), CycleSubtitleOrder),
        (Hotkey::new(egui::Key::K), OpenSubtitleSelection),
        (Hotkey::new(egui::Key::F2), OcrCurrentFrame),
        (Hotkey::new(egui::Key::F3), ToggleTranscripts),
        (Hotkey::new(egui::Key::Questionmark), ToggleHotkeyHelp),
        (Hotkey::new(egui::Key::Semicolon), ToggleSettings),
        (Hotkey::new(egui::Key::S).shift(), CopyScreenshot),
        (Hotkey::new(egui::Key::C), CopyCurrentSubtitle),
        (Hotkey::new(egui::Key::N), ExportCurrentSubtitle),
        (Hotkey::new(egui::Key::V), TogglePrimarySubtitles),
        (Hotkey::new(egui::Key::V).shift(), ToggleSecondarySubtitles),
        (Hotkey::new(egui::Key::V).alt(), ToggleAssOverride),
        (Hotkey::new(egui::Key::Y), ToggleBackButton),
        (Hotkey::new(egui::Key::O), EpisodeSearch),
        (
            Hotkey::new(egui::Key::O).shift(),
            EpisodeSearchEditTitleOnly,
        ),
        (Hotkey::new(egui::Key::O).alt(), EpisodeSearchEditTitle),
        (Hotkey::new(egui::Key::B), ToggleChannelPanel),
        (Hotkey::new(egui::Key::T), CycleAudioTrack),
        (Hotkey::new(egui::Key::Escape), ToggleUi),
        (Hotkey::new(egui::Key::PageDown), SeekForward(87)),
        (Hotkey::new(egui::Key::PageUp), SeekBackward(87)),
        (Hotkey::new(egui::Key::PageDown).shift(), PlayNext),
        (Hotkey::new(egui::Key::PageUp).shift(), PlayPrevious),
        (Hotkey::new(egui::Key::G), PrimarySubtitleFontSizeDown),
        (
            Hotkey::new(egui::Key::G).shift(),
            SecondarySubtitleFontSizeDown,
        ),
        (Hotkey::new(egui::Key::H), PrimarySubtitleFontSizeUp),
        (
            Hotkey::new(egui::Key::H).shift(),
            SecondarySubtitleFontSizeUp,
        ),
        (Hotkey::new(egui::Key::Minus), SubtitleFontSizeDownAll),
        (Hotkey::new(egui::Key::Equals), SubtitleFontSizeUpAll),
        (Hotkey::new(egui::Key::L), OpenSubtitleList),
        (Hotkey::new(egui::Key::L).shift(), OpenSubtitleSelection),
        (Hotkey::new(egui::Key::Z), PrimarySubtitleDelayEarlier),
        (Hotkey::new(egui::Key::X), PrimarySubtitleDelayLater),
        (
            Hotkey::new(egui::Key::Z).shift(),
            SecondarySubtitleDelayEarlier,
        ),
        (
            Hotkey::new(egui::Key::X).shift(),
            SecondarySubtitleDelayLater,
        ),
        (Hotkey::new(egui::Key::Home), SeekStart),
        (Hotkey::new(egui::Key::End), SeekEnd),
        (Hotkey::new(egui::Key::Num0), SeekPercent(0)),
        (Hotkey::new(egui::Key::Num1), SeekPercent(10)),
        (Hotkey::new(egui::Key::Num2), SeekPercent(20)),
        (Hotkey::new(egui::Key::Num3), SeekPercent(30)),
        (Hotkey::new(egui::Key::Num4), SeekPercent(40)),
        (Hotkey::new(egui::Key::Num5), SeekPercent(50)),
        (Hotkey::new(egui::Key::Num6), SeekPercent(60)),
        (Hotkey::new(egui::Key::Num7), SeekPercent(70)),
        (Hotkey::new(egui::Key::Num8), SeekPercent(80)),
        (Hotkey::new(egui::Key::Num9), SeekPercent(90)),
        // LiveLink shortcuts that predate this registry.
        (Hotkey::new(egui::Key::M), ToggleMute),
        (Hotkey::new(egui::Key::F), ToggleFullscreen),
        (Hotkey::new(egui::Key::Period), FrameStep),
        (Hotkey::new(egui::Key::Comma), FrameBackStep),
        (Hotkey::new(egui::Key::OpenBracket), SubtitleScaleDown),
        (Hotkey::new(egui::Key::CloseBracket), SubtitleScaleUp),
        (
            Hotkey::new(egui::Key::OpenBracket).ctrl(),
            PrimarySubtitleDelayEarlier,
        ),
        (
            Hotkey::new(egui::Key::CloseBracket).ctrl(),
            PrimarySubtitleDelayLater,
        ),
        (
            Hotkey::new(egui::Key::OpenBracket).ctrl().shift(),
            SecondarySubtitleDelayEarlier,
        ),
        (
            Hotkey::new(egui::Key::CloseBracket).ctrl().shift(),
            SecondarySubtitleDelayLater,
        ),
        (Hotkey::new(egui::Key::M).ctrl(), CycleSubtitleMode),
        (Hotkey::new(egui::Key::S).ctrl(), ToggleSecondarySubtitles),
        (Hotkey::new(egui::Key::B).ctrl(), ToggleChannelPanel),
        (Hotkey::new(egui::Key::A).alt(), MineWord),
        (Hotkey::new(egui::Key::K).alt(), MineWord),
        (Hotkey::new(egui::Key::R), ToggleReadingPanel),
        (Hotkey::new(egui::Key::F1), ToggleWhisperPanel),
        (Hotkey::new(egui::Key::K).alt().ctrl(), MineWord),
        (Hotkey::new(egui::Key::P).alt(), ToggleWordPopup),
        (Hotkey::new(egui::Key::ArrowUp).ctrl(), VolumeUp),
        (Hotkey::new(egui::Key::ArrowDown).ctrl(), VolumeDown),
        (Hotkey::new(egui::Key::Q).ctrl(), QuitWithWatchLater),
    ]
}

fn resolve_mpv_input_conf(setting: &str, config_dir: &Path) -> Option<PathBuf> {
    let candidates = if setting.trim().is_empty() {
        vec![
            config_dir.join("input.conf"),
            config_dir.join("mpv").join("input.conf"),
        ]
    } else {
        vec![PathBuf::from(setting)]
    };
    candidates
        .into_iter()
        .find(|path| path.is_file())
        .or_else(|| {
            if setting.trim().is_empty() {
                std::env::var_os("HOME").map(|home| {
                    PathBuf::from(home)
                        .join(".config")
                        .join("mpv")
                        .join("input.conf")
                })
            } else {
                None
            }
        })
        .filter(|path| path.is_file())
}

fn parse_input_conf_line(line: &str) -> Option<(String, &str)> {
    let trimmed = line.trim_start();
    if trimmed.is_empty() || trimmed.starts_with('#') {
        return None;
    }
    // Inline comments start with " #"; a leading '#' is already handled.
    let without_comment = match trimmed.find(" #") {
        Some(index) => &trimmed[..index],
        None => trimmed,
    };
    let mut parts = without_comment.trim_end().splitn(2, char::is_whitespace);
    let key = parts.next()?.trim().to_string();
    let command = parts.next()?.trim();
    if key.is_empty() || command.is_empty() {
        return None;
    }
    Some((key, command))
}

fn translate_mpv_command(command: &str) -> HotkeyCommand {
    use AppAction::*;
    let normalized = command.trim().to_ascii_lowercase();
    if let Some(palette) =
        normalized.strip_prefix("script-message-to command_palette show-command-palette")
    {
        let section = palette.trim();
        return HotkeyCommand::App(match section {
            "bindings" => ToggleHotkeyHelp,
            "commands" => ToggleSettings,
            "options" => OpenOptions,
            "properties" => OpenProperties,
            "playlist" => OpenPlaylist,
            "chapters" => OpenChapters,
            "audio" => OpenAudioTracks,
            "subtitles" => OpenSubtitleSelection,
            "video" => OpenVideoTracks,
            "profiles" => OpenProfiles,
            "audio-devices" => OpenAudioDevices,
            _ => ToggleHotkeyHelp,
        });
    }
    if normalized.contains("uosc/toggle-ui")
        || normalized.contains("toggle-elements")
        || normalized.contains("set-min-visibility")
        || normalized.contains("script-binding uosc")
    {
        return HotkeyCommand::App(ToggleUi);
    }
    if normalized.contains("osc/visibility") || normalized.starts_with("cycle-values osc") {
        return HotkeyCommand::App(ToggleControls);
    }
    if normalized.contains("uosc/load-subtitles") {
        return HotkeyCommand::App(OpenSubtitleSelection);
    }
    if normalized.contains("seek_to toggle-seeker") {
        return HotkeyCommand::App(ToggleControls);
    }
    HotkeyCommand::Mpv(command.trim().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_modified_keys() {
        let hotkey = Hotkey::parse("Ctrl+PGDWN").unwrap();
        assert_eq!(hotkey.key, egui::Key::PageDown);
        assert!(hotkey.ctrl);
        assert_eq!(hotkey.display(), "Ctrl+PgDwn");
    }

    #[test]
    fn parses_plain_punctuation() {
        assert_eq!(Hotkey::parse("ALT+.").unwrap().key, egui::Key::Period);
        assert!(Hotkey::parse("ALT+.").unwrap().alt);
    }

    #[test]
    fn unmodified_uppercase_letters_request_shift() {
        let hotkey = Hotkey::parse("D").unwrap();
        assert_eq!(hotkey.key, egui::Key::D);
        assert!(hotkey.shift);
        assert!(!Hotkey::parse("Ctrl+P").unwrap().shift);
    }

    #[test]
    fn default_bindings_are_unique_by_key_and_action() {
        let config = HotkeyConfig::default();
        for (index, (hotkey, _)) in config.bindings().iter().enumerate() {
            assert!(
                !config.bindings()[index + 1..]
                    .iter()
                    .any(|(other, _)| other == hotkey),
                "duplicate default hotkey: {hotkey:?}"
            );
        }
    }

    #[test]
    fn input_conf_commands_map_to_mpv_actions() {
        assert_eq!(
            translate_mpv_command("no-osd seek 1 exact"),
            HotkeyCommand::Mpv("no-osd seek 1 exact".to_string())
        );
        assert_eq!(
            translate_mpv_command("script-message-to command_palette show-command-palette audio"),
            HotkeyCommand::App(AppAction::OpenAudioTracks)
        );
    }

    #[test]
    fn merges_mpv_input_conf_commands() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("input.conf");
        std::fs::write(
            &path,
            "SPACE show-text playing\nS cycle pause\nESC ignore\n",
        )
        .unwrap();
        let mut config = HotkeyConfig::default();
        config.merge_mpv_input_conf(&path);

        let space = config
            .bindings()
            .iter()
            .find(|(hotkey, _)| hotkey.key == egui::Key::Space)
            .unwrap();
        assert_eq!(space.1, HotkeyCommand::Mpv("show-text playing".to_string()));
        assert!(!config
            .bindings()
            .iter()
            .any(|(hotkey, _)| hotkey.key == egui::Key::Escape));
    }

    #[test]
    fn settings_unbind_with_ignore() {
        let mut config = HotkeyConfig::default();
        config.apply_setting("Space", "ignore");
        assert!(!config
            .bindings()
            .iter()
            .any(|(hotkey, _)| hotkey.key == egui::Key::Space));
    }

    #[test]
    fn settings_rebind_replaces_old_action() {
        let mut config = HotkeyConfig::default();
        config.apply_setting("Ctrl+P", "seek_forward_15");
        let binding = config
            .bindings()
            .iter()
            .find(|(hotkey, _)| hotkey.key == egui::Key::P && hotkey.ctrl)
            .unwrap();
        assert_eq!(binding.1, HotkeyCommand::App(AppAction::SeekForward(15)));
    }

    #[test]
    fn action_names_roundtrip_for_parameterless_actions() {
        for action in [AppAction::SeekForward(5), AppAction::SeekPercent(50)] {
            let parsed = AppAction::parse(action.name()).unwrap();
            assert_eq!(parsed, action);
        }
    }
}
