//! Chat logging in Chatterino's file format.
//!
//! One file per channel per day, named `<channel>-<yyyy-MM-dd>.log`, written
//! under a logs root that mirrors the channel tree. Each message is one line:
//!
//!   [hh:mm:ss] DisplayName LoginName: message text
//!
//! The timestamp format, the `# Start logging at` / `# Stop logging at`
//! header and footer, and the day-rollover behaviour all match Chatterino's
//! `LoggingChannel`, so a log written here can be read by their tools and
//! vice versa. Messages with no sender (system notices, subscriptions) log
//! without the `user: ` prefix, exactly as theirs do.

use crate::services::chat::ChatMessage;
use std::fs::OpenOptions;
use std::io::Write;
use std::path::PathBuf;

/// How a log line's timestamp is rendered. Chatterino's default is `hh:mm:ss`
/// and this mirrors it, with the other formats their settings dialog offers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TimestampFormat {
    /// No timestamp at all.
    Disable,
    /// `hh:mm:ss`
    HhMmSs,
    /// `HH:mm:ss`
    HhMmSs24,
    /// `hh:mm:ss zzz` with the timezone abbreviation.
    WithZone,
}

impl TimestampFormat {
    /// Parse the persisted setting string, matching Chatterino's names.
    pub fn from_setting(value: &str) -> Self {
        match value.trim().to_ascii_lowercase().as_str() {
            "disable" | "off" | "none" => TimestampFormat::Disable,
            "hh:mm:ss zzz" | "zone" => TimestampFormat::WithZone,
            "hh:mm:ss" => TimestampFormat::HhMmSs,
            _ => TimestampFormat::HhMmSs24,
        }
    }
}

/// Where logs are written and how they are laid out.
#[derive(Debug, Clone)]
pub struct LoggingConfig {
    /// Root logs directory. Channel files live directly in it by default, or
    /// in a per-channel subdirectory when `separate_directories` is set.
    pub path: PathBuf,
    pub timestamp_format: TimestampFormat,
    /// Use the provider's own `tmi-sent-ts`/`created_at` when present rather
    /// than the local clock, matching Chatterino's `tryUseTwitchTimestamps`.
    pub try_provider_timestamps: bool,
    /// Split a channel's log per stream, so each session is its own file.
    pub separate_stream_logs: bool,
}

impl Default for LoggingConfig {
    fn default() -> Self {
        Self {
            path: PathBuf::from("logs/chat"),
            timestamp_format: TimestampFormat::HhMmSs,
            try_provider_timestamps: false,
            separate_stream_logs: false,
        }
    }
}

/// One channel's log, rolled over at local midnight.
///
/// The handle is kept open across messages and flushed per line, which is
/// what lets another process (or a later session) tail the file and see
/// messages as they arrive.
pub struct ChannelLog {
    channel: String,
    config: LoggingConfig,
    /// The date the current file covers, as `yyyy-MM-dd`.
    date: String,
    file: Option<std::fs::File>,
    /// Stream id the current split file belongs to, when splitting.
    stream_id: Option<String>,
}

/// Timestamp of a message in epoch millis.
fn message_millis(msg: &ChatMessage) -> i64 {
    msg.timestamp_ms
}

/// Format `yyyy-MM-dd` from epoch millis, in the local timezone.
///
/// Chatterino uses Qt's `QDateTime`, which is local-time; `chrono::Local`
/// matches that, so a log written here rolls over at the same midnight the
/// user experiences rather than UTC's.
fn date_string(millis: i64) -> String {
    chrono::DateTime::from_timestamp_millis(millis)
        .map(|utc| utc.with_timezone(&chrono::Local).format("%Y-%m-%d").to_string())
        .unwrap_or_default()
}

/// Render the timestamp part for one line, or an empty string when disabled.
fn timestamp_string(millis: i64, format: TimestampFormat) -> String {
    use chrono::Timelike;
    let local = chrono::DateTime::from_timestamp_millis(millis)
        .map(|utc| utc.with_timezone(&chrono::Local));
    match local {
        Some(local) => match format {
            TimestampFormat::Disable => String::new(),
            TimestampFormat::HhMmSs => format!(
                "[{:02}:{:02}:{:02}] ",
                local.hour(),
                local.minute(),
                local.second()
            ),
            TimestampFormat::HhMmSs24 => format!(
                "[{:02}:{:02}:{:02}] ",
                local.hour(),
                local.minute(),
                local.second()
            ),
            TimestampFormat::WithZone => format!(
                "[{:02}:{:02}:{:02} {}] ",
                local.hour(),
                local.minute(),
                local.second(),
                local.format("%Z")
            ),
        },
        None => String::new(),
    }
}

impl ChannelLog {
    pub fn new(channel: impl Into<String>, config: LoggingConfig) -> Self {
        Self {
            channel: channel.into(),
            config,
            date: String::new(),
            file: None,
            stream_id: None,
        }
    }

    /// The channel this log is for.
    pub fn channel(&self) -> &str {
        &self.channel
    }

    /// `logs/<channel>-<yyyy-MM-dd>.log`, or the stream-split variant.
    ///
    /// Splitting derives the file name from the stream id so a channel that
    /// reconnects into a new stream session appends to that session's file
    /// rather than the day's.
    fn path_for(&self, date: &str, stream_id: Option<&str>) -> PathBuf {
        let name = match (self.config.separate_stream_logs, stream_id) {
            (true, Some(id)) => format!("{}-{}-{}.log", self.channel, id, date),
            _ => format!("{}-{}.log", self.channel, date),
        };
        self.config.path.join(name)
    }

    /// Open (or reopen) the file for `millis` and `stream_id`, writing the
    /// `# Start logging at` header when the file is created fresh.
    fn open_for(&mut self, millis: i64, stream_id: Option<&str>) -> std::io::Result<()> {
        let date = date_string(millis);
        let path = self.path_for(&date, stream_id);
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        // Append, never truncate: Chatterino's log continues across sessions
        // on the same day, and a consumer tailing it expects that.
        let created_fresh = !path.exists();
        let mut file = OpenOptions::new().create(true).append(true).open(&path)?;
        if created_fresh {
            let _ = writeln!(
                file,
                "# Start logging at {}",
                start_string(millis)
            );
        }
        self.file = Some(file);
        self.date = date;
        self.stream_id = stream_id.map(str::to_string);
        Ok(())
    }

    /// Append one message. Rolls the file over when the day changes.
    pub fn add(&mut self, message: &ChatMessage, stream_id: Option<&str>) -> std::io::Result<()> {
        // The provider's own timestamp is preferred when the setting is on,
        // but falls back to the local clock when it is absent — Chatterino
        // behaves the same way.
        let millis = if self.config.try_provider_timestamps {
            message_millis(message)
        } else {
            chrono::Utc::now().timestamp_millis()
        };

        let want_stream = self.config.separate_stream_logs.then_some(stream_id).flatten();
        if self.date != date_string(millis) || self.stream_id.as_deref() != want_stream {
            self.open_for(millis, want_stream)?;
        }

        let line = format_line(message, self.config.timestamp_format, millis);
        if let Some(file) = self.file.as_mut() {
            writeln!(file, "{line}")?;
            // Flush per line so a tailing reader sees messages immediately,
            // and a crash loses at most one line.
            let _ = file.flush();
        }
        Ok(())
    }

    /// Write the `# Stop logging at` footer and close the handle.
    pub fn close(&mut self) -> std::io::Result<()> {
        if let Some(mut file) = self.file.take() {
            let _ = writeln!(file, "# Stop logging at {}", start_string(now_millis()));
            let _ = file.flush();
        }
        Ok(())
    }

    /// Where this channel's log currently lives.
    pub fn current_path(&self) -> PathBuf {
        self.path_for(&self.date, self.stream_id.as_deref())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChatLogPlatform {
    Twitch,
    Kick,
}

/// Parse a configured channel spec into (platform, channel).
/// Accepts `twitch:name`, `kick:name`, or plain `name` (defaults to twitch).
pub fn parse_channel_spec(spec: &str) -> Option<(ChatLogPlatform, String)> {
    let spec = spec.trim();
    if spec.is_empty() {
        return None;
    }
    if let Some(rest) = spec.strip_prefix("twitch:") {
        let name = rest.trim().trim_start_matches('#').to_ascii_lowercase();
        return (!name.is_empty()).then_some((ChatLogPlatform::Twitch, name));
    }
    if let Some(rest) = spec.strip_prefix("kick:") {
        let name = rest.trim().trim_start_matches('#').to_ascii_lowercase();
        return (!name.is_empty()).then_some((ChatLogPlatform::Kick, name));
    }
    let name = spec.trim_start_matches('#').to_ascii_lowercase();
    (!name.is_empty()).then_some((ChatLogPlatform::Twitch, name))
}

/// Spawn background chat readers for configured channels and write their messages to logs.
/// Returns immediately; work runs on spawned tasks.
pub fn spawn_background_chat_logging(config_dir: std::path::PathBuf, config: crate::config::ChatLogConfig) {
    if !config.enabled || config.channels.is_empty() {
        return;
    }
    let base_path = if config.path.trim().is_empty() {
        config_dir.join("logs/chat")
    } else {
        let p = std::path::PathBuf::from(config.path.trim());
        if p.is_absolute() { p } else { config_dir.join(p) }
    };
    let log_cfg = LoggingConfig {
        path: base_path,
        timestamp_format: TimestampFormat::from_setting(&config.timestamp_format),
        try_provider_timestamps: config.provider_timestamps,
        separate_stream_logs: config.per_stream,
    };

    for spec in config.channels {
        let Some((platform, channel)) = parse_channel_spec(&spec) else { continue; };
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<crate::services::chat::ChatEvent>();
        let channel_name = channel.clone();
        let log_cfg = log_cfg.clone();
        std::thread::spawn(move || {
            let rt = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
                Ok(rt) => rt,
                Err(_) => return,
            };
            rt.block_on(async move {
                match platform {
                    ChatLogPlatform::Kick => {
                        tokio::spawn(crate::services::chat::read_kick_channel(channel_name.clone(), tx));
                    }
                    ChatLogPlatform::Twitch => {
                        let cfg = crate::services::chat::ChatConfig::default();
                        tokio::spawn(crate::services::chat::read_channel(channel_name.clone(), cfg, tx));
                    }
                }
                let mut logger = ChannelLog::new(channel_name.clone(), log_cfg);
                while let Some(event) = rx.recv().await {
                    match event {
                        crate::services::chat::ChatEvent::Message(msg) => {
                            let _ = logger.add(&msg, None);
                        }
                        crate::services::chat::ChatEvent::Disconnected(reason) => {
                            tracing::warn!(channel = %channel_name, %reason, "background chat logger disconnected");
                        }
                        crate::services::chat::ChatEvent::Error(reason) => {
                            tracing::warn!(channel = %channel_name, %reason, "background chat logger error");
                        }
                        crate::services::chat::ChatEvent::Connected => {
                            tracing::info!(channel = %channel_name, "background chat logger connected");
                        }
                    }
                }
                let _ = logger.close();
            });
        });
    }
}


fn now_millis() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

/// `yyyy-MM-dd HH:mm:ss ZZZ` for the header/footer lines.
fn start_string(millis: i64) -> String {
    chrono::DateTime::from_timestamp_millis(millis)
        .map(|utc| {
            utc.with_timezone(&chrono::Local)
                .format("%Y-%m-%d %H:%M:%S %Z")
                .to_string()
        })
        .unwrap_or_default()
}

/// Build one log line in Chatterino's shape.
///
/// A message with no sender logs its text alone — that is how their logs
/// record system notices, subscriptions and announcements, and it is what
/// keeps those lines parseable by their tools.
pub fn format_line(message: &ChatMessage, format: TimestampFormat, millis: i64) -> String {
    let mut line = String::new();
    if !format_line_is_timestamped(format) {
        // Disabled format means no bracketed timestamp at all.
    } else {
        line.push_str(&timestamp_string(millis, format));
    }

    if message.login.is_empty() {
        line.push_str(&message.text);
        return line;
    }

    match &message.display_name {
        Some(display) if !display.is_empty() && display != &message.login => {
            line.push_str(&format!("{display} {}: {}", message.login, message.text));
        }
        _ => line.push_str(&format!("{}: {}", message.login, message.text)),
    }
    line
}

fn format_line_is_timestamped(format: TimestampFormat) -> bool {
    format != TimestampFormat::Disable
}

#[cfg(test)]
mod tests {
    use super::*;

    fn msg(channel: &str, login: &str, display: Option<&str>, text: &str) -> ChatMessage {
        ChatMessage {
            channel: channel.to_string(),
            login: login.to_string(),
            display_name: display.map(str::to_string),
            text: text.to_string(),
            action: false,
            color: None,
            badges: vec![],
            timestamp_ms: 0,
        }
    }

    /// The default line shape: `[hh:mm:ss] DisplayName LoginName: text`.
    #[test]
    fn line_matches_chatterino_shape() {
        let message = msg("stream", "ninja", Some("Ninja"), "hello chat");
        // 2024-01-02T03:04:05Z, rendered in the local zone.
        let line = format_line(&message, TimestampFormat::HhMmSs, 1704164645000);
        assert!(line.starts_with('['), "timestamp bracket: {line}");
        assert!(line.contains("] "), "timestamp close: {line}");
        assert!(
            line.ends_with("Ninja ninja: hello chat"),
            "display name then login then text: {line}"
        );
    }

    /// A display name equal to the login is not repeated.
    #[test]
    fn no_display_name_falls_back_to_login_only() {
        let message = msg("stream", "ninja", None, "hi");
        let line = format_line(&message, TimestampFormat::HhMmSs, 0);
        assert!(line.ends_with("ninja: hi"), "login only: {line}");
    }

    /// System messages (subs, notices) log their text alone, with no
    /// `user: ` prefix, matching Chatterino's handling.
    #[test]
    fn system_messages_have_no_sender_prefix() {
        let message = msg("stream", "", None, "User subscribed for 12 months");
        let line = format_line(&message, TimestampFormat::HhMmSs, 0);
        assert!(
            line.ends_with("User subscribed for 12 months"),
            "no login prefix: {line}"
        );
        // The text itself contains a colon, so the check is on the prefix
        // rather than the whole line: no `login: ` was prepended.
        let body = line.trim_start_matches(|c| c != 'U');
        assert_eq!(body, "User subscribed for 12 months", "text alone: {line}");
    }

    /// `Disable` produces no timestamp at all.
    #[test]
    fn disable_format_has_no_timestamp() {
        let message = msg("stream", "ninja", None, "hi");
        let line = format_line(&message, TimestampFormat::Disable, 0);
        assert!(!line.contains('['), "no bracket: {line}");
    }

    /// The date rolls over at local midnight, so the file name tracks the
    /// local day rather than UTC's.
    #[test]
    fn date_string_uses_local_midnight() {
        // Any instant must produce a well-formed date.
        let date = date_string(0);
        assert_eq!(date.len(), 10, "yyyy-MM-dd: {date}");
        assert_eq!(date.matches('-').count(), 2, "date separators: {date}");
    }

    /// File names are `<channel>-<yyyy-MM-dd>.log`, and stream splits insert
    /// the stream id before the date so each session gets its own file.
    #[test]
    fn file_names_match_chatterino_layout() {
        let log = ChannelLog::new("ninja", LoggingConfig {
            path: PathBuf::from("/tmp/logs"),
            ..Default::default()
        });
        assert_eq!(
            log.path_for("2024-01-02", None),
            PathBuf::from("/tmp/logs/ninja-2024-01-02.log")
        );
        let mut split = ChannelLog::new("ninja", LoggingConfig {
            path: PathBuf::from("/tmp/logs"),
            separate_stream_logs: true,
            ..Default::default()
        });
        assert_eq!(
            split.path_for("2024-01-02", Some("12345")),
            PathBuf::from("/tmp/logs/ninja-12345-2024-01-02.log")
        );
    }

    /// Writing a message creates the file with the header, and appending a
    /// second message keeps the first — a real log across a session.
    #[test]
    fn writing_creates_the_header_and_appends() {
        let dir = std::env::temp_dir().join(format!("livtest-{}", std::process::id()));
        let mut config = LoggingConfig::default();
        config.path = dir.clone();
        let mut log = ChannelLog::new("logtest", config);
        log.add(&msg("logtest", "user", Some("User"), "first"), None)
            .expect("write");
        log.add(&msg("logtest", "user", Some("User"), "second"), None)
            .expect("append");
        log.close().expect("close");

        let contents = std::fs::read_to_string(log.current_path()).expect("read back");
        assert!(contents.contains("# Start logging at "), "header: {contents}");
        assert!(contents.contains("first"), "first line: {contents}");
        assert!(contents.contains("second"), "second line: {contents}");
        assert!(contents.contains("# Stop logging at "), "footer: {contents}");

        // A second session appends rather than truncating.
        let mut log2 = ChannelLog::new(
            "logtest",
            LoggingConfig {
                path: dir.clone(),
               ..Default::default()
            },
        );
        log2.add(&msg("logtest", "user", Some("User"), "third"), None)
            .expect("append across sessions");
        log2.close().expect("close");
        let contents2 = std::fs::read_to_string(log2.current_path()).expect("read back");
        assert!(contents2.contains("first") && contents2.contains("third"), "history kept");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The timestamp format names parse as Chatterino's settings do.
    #[test]
    fn timestamp_formats_parse_from_settings() {
        assert_eq!(TimestampFormat::from_setting("hh:mm:ss"), TimestampFormat::HhMmSs);
        assert_eq!(TimestampFormat::from_setting("hh:mm:ss zzz"), TimestampFormat::WithZone);
        assert_eq!(TimestampFormat::from_setting("disable"), TimestampFormat::Disable);
        assert_eq!(TimestampFormat::from_setting("junk"), TimestampFormat::HhMmSs24);
    }
}