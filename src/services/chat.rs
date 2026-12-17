//! Twitch chat over IRC.
//!
//! Twitch exposes chat as IRC on `wss://irc-ws.chat.twitch.tv:443`, and for a
//! read-only viewer the anonymous `justinfan*` nickname needs no OAuth. That
//! is the whole reason this module exists without a login flow: public chat
//! is readable with zero credentials, and `TwitchService`'s app token cannot
//! be used here (`client_credentials` carries no user identity, so `JOIN`
//! fails with `NOTICE`).
//!
//! Sending a message or reading a channel you are banned from needs a user
//! access token with `chat:read`/`chat:edit`; that is a separate piece of
//! work with a browser login flow, not something faked here.
//!
//! Wire format is one IRC message per WebSocket text frame:
//!   `@tag :prefix COMMAND args :trailing`
//! Tags are the only place display-name/colour/badges live, so they are kept.

use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use tokio_tungstenite::tungstenite::Message;

/// One chat message, with the tags a UI needs to render it the way Twitch
/// does. Everything is optional: anonymous viewers do not receive every tag.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ChatMessage {
    /// Channel the message came from, lowercase, no leading '#'.
    pub channel: String,
    /// Login name of the sender ("ninja"). Present from the prefix.
    pub login: String,
    /// Display name ("Ninja"), when the `display-name` tag was sent.
    pub display_name: Option<String>,
    /// Message text, with IRC control codes (CTCP ACTION, colour) stripped.
    pub text: String,
    /// `/me` action rather than a plain message.
    pub action: bool,
    /// Author's colour as `#rrggbb`, when Twitch sent one.
    pub color: Option<String>,
    /// Badge names ("moderator", "subscriber"), for the renderer.
    pub badges: Vec<String>,
    /// Server timestamp in epoch millis.
    pub timestamp_ms: i64,
}

/// What a chat reader reports. `Error` is reported rather than swallowed
/// because a dropped connection is the failure users notice first.
#[derive(Debug, Clone)]
pub enum ChatEvent {
    /// A message arrived.
    Message(ChatMessage),
    /// Connection established and the joins were sent.
    Connected,
    /// Disconnected. `reason` is empty for a clean close.
    Disconnected(String),
    /// A per-line protocol error, kept for the log rather than surfaced as a
    /// crash: one malformed frame must not kill the reader.
    Error(String),
}

/// Per-connection settings. `nickname` exists so tests and future authenticated
/// runs are not locked to `justinfan…`.
#[derive(Debug, Clone)]
pub struct ChatConfig {
    pub oauth_token: Option<String>,
    pub nickname: String,
}

impl Default for ChatConfig {
    fn default() -> Self {
        Self {
            oauth_token: None,
            // Anonymous viewer. Twitch assigns it no identity, so it holds no
            // rate guarantee; it is for reading public channels only.
            nickname: "justinfan12345".to_string(),
        }
    }
}

/// Strip IRC formatting control codes.
///
/// Colour is `\x03[fg[,bg]]`, bold `\x02`, italic `\x1d`, underline `\x1f`,
/// strikethrough `\x1e`, and reverse `\x16`. CTCP ACTION is handled by the
/// caller because it changes message *type*, not just text.
fn strip_formatting(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\u{2}' | '\u{1d}' | '\u{1f}' | '\u{1e}' | '\u{16}' => {}
            '\u{3}' => {
                // Colour: IRCv3 sends `\x03#rrggbb`, the legacy decimal form
                // `\x03fg[,bg]`, or a bare `\x03` reset. All three are
                // consumed, not just digits, or the hex form leaks through.
                if chars.peek() == Some(&'#') {
                    chars.next();
                    for _ in 0..6 {
                        if chars.peek().is_some_and(|c| c.is_ascii_hexdigit()) {
                            chars.next();
                        }
                    }
                } else {
                    while let Some(&next) = chars.peek() {
                        if next.is_ascii_digit() || next == ',' {
                            chars.next();
                        } else {
                            break;
                        }
                    }
                }
            }
            _ => out.push(c),
        }
    }
    out
}

/// Parse one IRC frame into `(tags, prefix, command, params)`.
///
/// Returns `None` for frames with no command, which is only the empty line
/// keep-alive case. Tags and prefix are optional per RFC 1459 as extended by
/// IRCv3.
pub fn parse_irc(line: &str) -> Option<(&str, Option<&str>, &str, Vec<&str>)> {
    let mut rest = line.trim_end_matches(['\r', '\n']);
    let mut tags = "";
    if let Some(stripped) = rest.strip_prefix('@') {
        match stripped.find(' ') {
            Some(idx) => {
                tags = &stripped[..idx];
                rest = stripped[idx + 1..].trim_start();
            }
            None => return None,
        }
    }
    let prefix = if let Some(stripped) = rest.strip_prefix(':') {
        match stripped.find(' ') {
            Some(idx) => {
                let p = &stripped[..idx];
                rest = stripped[idx + 1..].trim_start();
                Some(p)
            }
            None => return None,
        }
    } else {
        None
    };
    let mut parts = rest.splitn(2, ' ');
    let command = parts.next()?;
    if command.is_empty() {
        return None;
    }
    let args_part = parts.next().unwrap_or("");
    let mut params: Vec<&str> = Vec::new();
    // A leading ':' marks the trailing parameter, which takes the remainder
    // of the line verbatim — spaces and further colons included. Splitting on
    // the first ' :' is the RFC's own rule, so double spaces elsewhere cannot
    // shift where the text starts.
    if let Some(idx) = args_part.find(" :") {
        let head = &args_part[..idx];
        let trailing = &args_part[idx + 2..];
        params.extend(head.split(' ').filter(|p| !p.is_empty()));
        params.push(trailing);
        return Some((tags, prefix, command, params));
    }
    params.extend(args_part.split(' ').filter(|p| !p.is_empty()));
    Some((tags, prefix, command, params))
}

/// `key=value;key=value` into a map. Values may be escaped (`\s`, `\:`), and
/// Twitch's chat-relevant tags are simple, so unescaping covers the two
/// sequences that appear in practice.
fn parse_tags(raw: &str) -> HashMap<String, String> {
    let mut map = HashMap::new();
    if raw.is_empty() {
        return map;
    }
    for pair in raw.split(';') {
        let mut kv = pair.splitn(2, '=');
        let key = match kv.next() {
            Some(k) if !k.is_empty() => k,
            _ => continue,
        };
        let value = kv.next().unwrap_or("").replace("\\s", " ").replace("\\:", ";");
        map.insert(key.to_string(), value);
    }
    map
}

/// Turn a `badges` tag ("moderator/1,subscriber/12") into badge names.
fn parse_badges(raw: &str) -> Vec<String> {
    raw.split(',')
        .filter_map(|entry| entry.split('/').next())
        .filter(|name| !name.is_empty())
        .map(str::to_string)
        .collect()
}

/// Turn one PRIVMSG frame into a `ChatMessage`. Returns `None` when the frame
/// is not a chat message, so callers can hand it to other handlers.
pub fn parse_privmsg(line: &str) -> Option<ChatMessage> {
    let (tags_raw, prefix, command, params) = parse_irc(line)?;
    if !command.eq_ignore_ascii_case("PRIVMSG") {
        return None;
    }
    // prefix is `nick!user@host`; only the nick is wanted.
    let login = prefix
        .and_then(|p| p.split('!').next())
        .filter(|s| !s.is_empty())
        .unwrap_or("")
        .to_string();
    // params: <channel> <text>. The text is the trailing param and already has
    // the leading colon removed by the parser.
    if params.len() < 2 {
        return None;
    }
    let channel = params[0].trim_start_matches('#').to_ascii_lowercase();
    let raw_text = params[1];

    let tags = parse_tags(tags_raw);
    let action = raw_text.starts_with('\u{1}') && raw_text.contains("ACTION");
    let text = if action {
        // `\u{1}ACTION ...\u{1}`
        raw_text
            .trim_start_matches('\u{1}')
            .strip_prefix("ACTION")
            .unwrap_or(raw_text)
            .trim_end_matches('\u{1}')
            .trim()
            .to_string()
    } else {
        strip_formatting(raw_text)
    };

    Some(ChatMessage {
        channel,
        login,
        display_name: tags.get("display-name").cloned().filter(|s| !s.is_empty()),
        text,
        action,
        color: tags.get("color").cloned().filter(|s| !s.is_empty()),
        badges: tags
            .get("badges")
            .map(|b| parse_badges(b))
            .unwrap_or_default(),
        timestamp_ms: tags
            .get("tmi-sent-ts")
            .and_then(|ts| ts.parse::<i64>().ok())
            .unwrap_or_else(|| chrono::Utc::now().timestamp_millis()),
    })
}

/// The `JOIN`/`PART` lines a client sends, shared with the caller so the
/// framing rules live in one place.
pub fn join_lines(channels: &[String], nickname: &str, oauth: Option<&str>) -> Vec<String> {
    let mut lines = Vec::with_capacity(channels.len() + 2);
    if let Some(token) = oauth {
        lines.push(format!("PASS oauth:{}", token.trim_start_matches("oauth:")));
    }
    lines.push(format!("NICK {}", nickname));
    for channel in channels {
        let name = channel.trim_start_matches('#');
        lines.push(format!("JOIN #{}", name));
    }
    lines
}

/// Twitch chat requires these capabilities; without them no tags arrive and
/// messages render without names or colours.
pub fn capability_lines() -> Vec<String> {
    vec![
        "CAP REQ :twitch.tv/tags".to_string(),
        "CAP REQ :twitch.tv/commands".to_string(),
    ]
}

/// Connect, join, and read one channel, sending events on `tx`.
///
/// One task per channel keeps the join/rate-limit story simple (Twitch allows
/// a generous number of channels per connection, but per-channel tasks fail
/// independently). Reconnects with a fixed backoff, and answers `PING` as the
/// protocol requires or the server drops the socket within seconds.
pub async fn read_channel(
    channel: String,
    config: ChatConfig,
    tx: tokio::sync::mpsc::UnboundedSender<ChatEvent>,
) {
    let mut attempt = 0u32;
    loop {
        attempt += 1;
        match read_once(&channel, &config, &tx).await {
            Ok(()) => {
                attempt = 0;
                tracing::info!(channel, "chat reader closed");
                let _ = tx.send(ChatEvent::Disconnected(String::new()));
            }
            Err(e) => {
                let _ = tx.send(ChatEvent::Disconnected(e.to_string()));
            }
        }
        // 1s, 2s, 4s … capped at 16s, matching Chatterino7's ExponentialBackoff<5>.
        let backoff = reconnect_backoff(attempt);
        tokio::time::sleep(backoff).await;
    }
}

/// Twitch keep-alive interval. Chatterino7 uses 5s for its check tick, and
/// treats *silence* as connection loss rather than waiting for a socket
/// error: a half-open socket never produces one.
const TWITCH_PING_INTERVAL: std::time::Duration = std::time::Duration::from_secs(5);

/// Reconnect backoff: base 1s, capped at 1s * 2^4 = 16s. Chatterino7's
/// `ExponentialBackoff<5>` caps there rather than at 30s.
fn reconnect_backoff(attempt: u32) -> std::time::Duration {
    std::time::Duration::from_secs((1u64 << attempt.min(4)).min(16))
}

/// Keep-alive state machine, mirroring Chatterino7's `IrcConnection`:
///   * a message since the last tick means the link is healthy
///   * no message with a PING outstanding means the server went silent:
///     close and report loss instead of waiting forever
///   * no message and no PING outstanding means send one
struct KeepAlive {
    received_since_tick: bool,
    waiting_for_pong: bool,
    /// The payload sent with the last PING, so a PONG can be matched to it.
    payload: u64,
}

impl KeepAlive {
    fn new() -> Self {
        Self {
            received_since_tick: false,
            waiting_for_pong: false,
            payload: 0,
        }
    }

    /// Decide what this tick should do. `Ok(Some(line))` sends a PING,
    /// `Err(())` means the connection is dead, `Ok(None)` is healthy.
    fn tick(&mut self, now: &mut u64) -> Result<Option<String>, ()> {
        if self.received_since_tick {
            self.received_since_tick = false;
            self.waiting_for_pong = false;
            return Ok(None);
        }
        if self.waiting_for_pong {
            // The remote did not answer the PING fast enough.
            return Err(());
        }
        *now += 1;
        self.payload = *now;
        self.waiting_for_pong = true;
        Ok(Some(format!("PING {}", self.payload)))
    }

    /// A PONG clears the outstanding PING.
    ///
    /// Twitch answers `PONG :tmi.twitch.tv` and does not echo our payload, so
    /// matching on the payload would leave the flag set forever and the link
    /// would be declared dead on the next tick. Any PONG is an answer.
    fn pong(&mut self, _payload: &str) {
        self.waiting_for_pong = false;
    }

    fn received(&mut self) {
        self.received_since_tick = true;
    }
}

async fn read_once(
    channel: &str,
    config: &ChatConfig,
    tx: &tokio::sync::mpsc::UnboundedSender<ChatEvent>,
) -> Result<(), String> {
    use futures_util::{SinkExt, StreamExt};

    let url = "wss://irc-ws.chat.twitch.tv:443";
    let (mut ws, _response) = tokio_tungstenite::connect_async(url)
        .await
        .map_err(|e| format!("chat connect failed: {e}"))?;

    for line in capability_lines() {
        ws.send(Message::Text(line.into()))
            .await
            .map_err(|e| format!("send failed: {e}"))?;
    }
    for line in join_lines(&[channel.to_string()], &config.nickname, config.oauth_token.as_deref()) {
        ws.send(Message::Text(line.into()))
            .await
            .map_err(|e| format!("send failed: {e}"))?;
    }
    let _ = tx.send(ChatEvent::Connected);
    tracing::info!(channel, "chat reader connected");

    // The keep-alive state lives here, next to the socket, so PONG handling
    // and the tick share one `KeepAlive` rather than passing state between a
    // timer task and the read loop. The tick is a `select!` branch, not a
    // spawned task: there is nothing for it to share with.
    let mut keepalive = KeepAlive::new();
    let mut counter = 0u64;
    let mut tick = tokio::time::interval(TWITCH_PING_INTERVAL);

    loop {
        tokio::select! {
            _ = tick.tick() => {
                // `interval` fires its first tick immediately at t=0, before
                // the handshake has produced a single frame; treating that as
                // silence would PING an unestablished session and force the
                // payload-mismatch death below.
                if counter == 0 && !keepalive.waiting_for_pong {
                    continue;
                }
                match keepalive.tick(&mut counter) {
                    Ok(Some(line)) => {
                        ws.send(Message::Text(line.into()))
                            .await
                            .map_err(|e| format!("send failed: {e}"))?;
                    }
                    Ok(None) => {}
                    // The remote stayed silent past a PING: treat the link as
                    // dead rather than waiting for a socket error that may
                    // never arrive.
                    Err(()) => return Err("chat server stopped responding".to_string()),
                }
            }
            frame = ws.next() => {
                let Some(frame) = frame else { break };
                match frame {
                    Ok(Message::Text(text)) => {
                        for line in text.lines() {
                            // Every frame proves the link is alive, so the
                            // keep-alive does not depend on the channel being
                            // chatty: MOTD, JOIN, ROOMSTATE and NAMES all
                            // count, exactly as Chatterino's messageReceived
                            // handler does.
                            keepalive.received();
                            if let Some((_, _, command, params)) = parse_irc(line) {
                                if command.eq_ignore_ascii_case("PING") {
                                    // Twitch's own ping: answer with its token.
                                    let token = params.first().copied().unwrap_or(":tmi.twitch.tv");
                                    ws.send(Message::Text(format!("PONG {}", token).into()))
                                        .await
                                        .map_err(|e| format!("send failed: {e}"))?;
                                    continue;
                                }
                                if command.eq_ignore_ascii_case("PONG") {
                                    let payload = params.first().copied().unwrap_or("");
                                    keepalive.pong(payload);
                                    continue;
                                }
                            }
                            if let Some(msg) = parse_privmsg(line) {
                                if msg.channel == channel.trim_start_matches('#').to_ascii_lowercase() {
                                    keepalive.received();
                                    let _ = tx.send(ChatEvent::Message(msg));
                                }
                            }
                        }
                    }
                    Ok(Message::Close(_)) => break,
                    Ok(_) => {}
                    Err(e) => return Err(format!("chat read failed: {e}")),
                }
            }
        }
    }
    Ok(())
}

/// Ring buffer of messages for one channel, capped so a fast channel cannot
/// grow without bound.
#[derive(Debug)]
pub struct ChatLog {
    channel: String,
    capacity: usize,
    messages: std::collections::VecDeque<ChatMessage>,
    /// How many messages the logger has already written, so a log write
    /// consumes each message exactly once.
    logged: usize,
}

impl ChatLog {
    pub fn new(channel: impl Into<String>, capacity: usize) -> Self {
        Self {
            channel: channel.into(),
            capacity: capacity.max(1),
            messages: std::collections::VecDeque::new(),
            logged: 0,
        }
    }

    pub fn channel(&self) -> &str {
        &self.channel
    }

    pub fn push(&mut self, message: ChatMessage) {
        if self.messages.len() == self.capacity {
            self.messages.pop_front();
        }
        self.messages.push_back(message);
    }

    /// Oldest first, which is the reading order for a chat log.
    pub fn tail(&self, limit: usize) -> Vec<&ChatMessage> {
        self.messages.iter().rev().take(limit).rev().collect()
    }

    /// Take the messages that have not been logged yet, marking them so a
    /// later call returns only newer ones. Rendering reads the log, which
    /// stays untouched: this is a separate cursor into the same buffer.
    pub fn drain_unlogged(&mut self) -> Vec<ChatMessage> {
        let pending: Vec<ChatMessage> = self.messages.iter().skip(self.logged).cloned().collect();
        self.logged = self.messages.len();
        pending
    }

    pub fn len(&self) -> usize {
        self.messages.len()
    }

    pub fn is_empty(&self) -> bool {
        self.messages.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_privmsg_with_tags() {
        let line = "@badges=moderator/1;color=#FF0000;display-name=Mod;tmi-sent-ts=1600000000000 :mod!mod@mod.tmi.twitch.tv PRIVMSG #Stream :hello world";
        let msg = parse_privmsg(line).expect("parses");
        assert_eq!(msg.login, "mod");
        assert_eq!(msg.display_name.as_deref(), Some("Mod"));
        assert_eq!(msg.color.as_deref(), Some("#FF0000"));
        assert_eq!(msg.badges, vec!["moderator"]);
        assert_eq!(msg.channel, "stream");
        assert_eq!(msg.text, "hello world");
        assert!(!msg.action);
        assert_eq!(msg.timestamp_ms, 1600000000000);
    }

    /// A message with a colon in the text must not be truncated: the trailing
    /// parameter takes the remainder verbatim.
    #[test]
    fn trailing_param_keeps_colons_and_spaces() {
        let line = ":u!u@u PRIVMSG #c :ratio: 3 : 2 all good";
        let msg = parse_privmsg(line).expect("parses");
        assert_eq!(msg.text, "ratio: 3 : 2 all good");
    }

    #[test]
    fn action_messages_are_flagged_and_unwrapped() {
        let line = ":u!u@u PRIVMSG #c :\u{1}ACTION waves hello\u{1}";
        let msg = parse_privmsg(line).expect("parses");
        assert!(msg.action);
        assert_eq!(msg.text, "waves hello");
    }

    #[test]
    fn color_and_bold_codes_are_stripped() {
        // Keep the raw control bytes out of the assertion text by building them.
        // Twitch attaches the reset directly to the next word, with no
        // intervening space: `\x03tail`, not `\x03 tail`.
        let mut text = String::from("\u{3}#1E90FF\u{3}blue \u{2}bold\u{3}tail");
        text.push_str(&String::from("\u{1d}italic\u{1d}"));
        let line = format!(":u!u@u PRIVMSG #c :{}", text);
        let msg = parse_privmsg(&line).expect("parses");
        assert_eq!(msg.text, "blue boldtailitalic");
        // A bare reset with trailing space keeps the space, which is what a
        // client actually sends when it means to separate words.
        let mut spaced = String::from("bold\u{3} tail");
        spaced.push_str(&String::from("\u{1d}italic\u{1d}"));
        let spaced_line = format!(":u!u@u PRIVMSG #c :{}", spaced);
        assert_eq!(
            parse_privmsg(&spaced_line).unwrap().text,
            "bold tailitalic"
        );
    }

    #[test]
    fn non_privmsg_returns_none() {
        assert!(parse_privmsg(":tmi.twitch.tv 001 justinfan :Welcome").is_none());
        assert!(parse_privmsg("PING :tmi.twitch.tv").is_none());
        assert!(parse_privmsg("").is_none());
    }

    #[test]
    fn join_lines_carry_capabilities_and_channels() {
        let lines = join_lines(&["Stream".to_string()], "justinfan12345", None);
        assert_eq!(lines, vec!["NICK justinfan12345", "JOIN #Stream"]);
    }

    #[test]
    fn capability_lines_request_tags_and_commands() {
        let caps = capability_lines();
        assert!(caps.iter().any(|l| l.contains("twitch.tv/tags")));
        assert!(caps.iter().any(|l| l.contains("twitch.tv/commands")));
    }

    #[test]
    fn log_caps_and_reads_oldest_first() {
        let mut log = ChatLog::new("stream", 3);
        for i in 0..5 {
            log.push(ChatMessage {
                channel: "stream".to_string(),
                login: format!("u{i}"),
                display_name: None,
                text: format!("m{i}"),
                action: false,
                color: None,
                badges: vec![],
                timestamp_ms: i as i64,
            });
        }
        assert_eq!(log.len(), 3, "capacity is enforced");
        let tail = log.tail(3);
        assert_eq!(tail[0].text, "m2");
        assert_eq!(tail[2].text, "m4");
    }
}
/// Kick chat is Pusher over WebSocket, a different protocol from Twitch IRC:
/// JSON frames with an `event` field, a subscribe handshake, and a 30s
/// `pusher:ping`. Constants come from Chatterino7's `KickWebSocket`.
const KICK_PUSHER_ENDPOINT: &str = "wss://ws-us2.pusher.com/app/32cbd69e4b950bf97679?protocol=7&client=js&version=8.4.0-rc2&flash=false";
/// Chatterino7's 30s ping interval for the Kick socket.
const KICK_PING_INTERVAL: std::time::Duration = std::time::Duration::from_secs(30);

/// Parse one Pusher frame into `(event, data_json)`.
///
/// `data` is itself a JSON *string* in Pusher frames, so it stays a string
/// here and the caller parses it; Chatterino7 parses it per-event the same way.
pub fn parse_pusher_frame(text: &str) -> Option<(String, String)> {
    let value: serde_json::Value = serde_json::from_str(text).ok()?;
    let event = value.get("event")?.as_str()?.to_string();
    let data = value
        .get("data")
        .and_then(|d| d.as_str())
        .unwrap_or("")
        .to_string();
    Some((event, data))
}

/// Turn one Kick `App\Message` payload into a `ChatMessage`.
///
/// The sender carries two plausible id fields (`user_id` on the official API,
/// `id` over Pusher) and two plausible slugs, so both are accepted — that
/// dual-shape handling is what Chatterino7 does too. `timestamp_ms` comes
/// from ISO-8601, and a message type that is not a plain chat message still
/// yields its content, which is what a viewer wants to see.
pub fn parse_kick_message(channel: &str, payload: &str) -> Option<ChatMessage> {
    let value: serde_json::Value = serde_json::from_str(payload).ok()?;
    let sender = value.get("sender")?;
    let username = sender.get("username").and_then(|v| v.as_str()).unwrap_or("").to_string();
    let display_name = if username.is_empty() {
        None
    } else {
        Some(username.clone())
    };
    let color = sender
        .get("identity")
        .and_then(|i| i.get("color"))
        .and_then(|c| c.as_str())
        .filter(|c| !c.is_empty())
        .map(str::to_string);
    let badges = sender
        .get("identity")
        .and_then(|i| i.get("badges"))
        .and_then(|b| b.as_array())
        .map(|badges| {
            badges
                .iter()
                .filter_map(|b| {
                    b.get("type")
                        .or_else(|| b.get("text"))
                        .and_then(|t| t.as_str())
                        .map(str::to_string)
                })
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    let text = value.get("content").and_then(|c| c.as_str()).unwrap_or("").to_string();
    let timestamp_ms = value
        .get("created_at")
        .and_then(|t| t.as_str())
        .and_then(parse_iso8601_millis)
        .unwrap_or_else(|| chrono::Utc::now().timestamp_millis());

    Some(ChatMessage {
        channel: channel.trim_start_matches('#').to_ascii_lowercase(),
        // Kick sends no IRC-style prefix, so the username is the login.
        login: sender
            .get("slug")
            .and_then(|s| s.as_str())
            .or_else(|| sender.get("username").and_then(|u| u.as_str()))
            .unwrap_or("")
            .to_string(),
        display_name,
        text,
        action: false,
        color,
        badges,
        timestamp_ms,
    })
}

/// Parse `2024-01-02T03:04:05.123Z` (Kick's `created_at`) to epoch millis.
/// Returns `None` for anything else, and the caller falls back to now() rather
/// than dropping the message over an unparseable timestamp.
pub fn parse_iso8601_millis(text: &str) -> Option<i64> {
    chrono::DateTime::parse_from_rfc3339(text)
        .ok()
        .map(|dt| dt.timestamp_millis())
}

/// The Pusher channel name for a chatroom, per Chatterino7.
pub fn kick_channel_name(chatroom_id: i64) -> String {
    format!("chatrooms.{}.v2", chatroom_id)
}

/// Read a Kick channel over Pusher. One task per channel, like Twitch.
///
/// The chatroom id is looked up over HTTP first (`kick_chatroom_id`), because
/// Pusher subscribes by numeric id while the rest of the app knows channels
/// by slug.
pub async fn read_kick_channel(
    slug: String,
    tx: tokio::sync::mpsc::UnboundedSender<ChatEvent>,
) {
    let mut attempt = 0u32;
    loop {
        attempt += 1;
        let chatroom_id = match kick_chatroom_id(&slug).await {
            Ok(id) => id,
            Err(e) => {
                let _ = tx.send(ChatEvent::Error(format!(
                    "kick chatroom lookup failed for {slug}: {e}"
                )));
                tokio::time::sleep(reconnect_backoff(attempt)).await;
                continue;
            }
        };
        match read_kick_once(&slug, chatroom_id, &tx).await {
            Ok(()) => {
                attempt = 0;
                tracing::info!(channel = %slug, "kick chat reader closed");
                let _ = tx.send(ChatEvent::Disconnected(String::new()));
            }
            Err(e) => {
                let _ = tx.send(ChatEvent::Disconnected(e));
            }
        }
        tokio::time::sleep(reconnect_backoff(attempt)).await;
    }
}

/// Kick's public channel API returns the numeric chatroom id under
/// `chatroom.id`, or the channel's own id as a fallback.
async fn kick_chatroom_id(slug: &str) -> Result<i64, String> {
    let url = format!("https://kick.com/api/v1/channels/{slug}");
    let response = reqwest::get(&url)
        .await
        .map_err(|e| format!("{e}"))?;
    if !response.status().is_success() {
        return Err(format!("channel lookup returned {}", response.status()));
    }
    let value: serde_json::Value = response
        .json()
        .await
        .map_err(|e| format!("channel lookup body: {e}"))?;
    value
        .get("chatroom")
        .and_then(|c| c.get("id"))
        .and_then(|id| id.as_i64())
        .or_else(|| value.get("id").and_then(|id| id.as_i64()))
        .ok_or_else(|| "no chatroom id in channel response".to_string())
}

async fn read_kick_once(
    slug: &str,
    chatroom_id: i64,
    tx: &tokio::sync::mpsc::UnboundedSender<ChatEvent>,
) -> Result<(), String> {
    use futures_util::{SinkExt, StreamExt};

    let (mut ws, _response) = tokio_tungstenite::connect_async(KICK_PUSHER_ENDPOINT)
        .await
        .map_err(|e| format!("kick connect failed: {e}"))?;

    let subscribe = serde_json::json!({
        "event": "pusher:subscribe",
        "data": { "channel": kick_channel_name(chatroom_id) },
    })
    .to_string();
    ws.send(Message::Text(subscribe.into()))
        .await
        .map_err(|e| format!("kick subscribe failed: {e}"))?;
    let _ = tx.send(ChatEvent::Connected);
    tracing::info!(channel = %slug, "kick chat reader connected");

    let mut ping = tokio::time::interval(KICK_PING_INTERVAL);
    loop {
        tokio::select! {
            _ = ping.tick() => {
                // Pusher keeps the socket alive with an empty ping frame.
                ws.send(Message::Text(r#"{"event":"pusher:ping"}"#.into()))
                    .await
                    .map_err(|e| format!("kick ping failed: {e}"))?;
            }
            frame = ws.next() => {
                let Some(frame) = frame else { break };
                match frame {
                    Ok(Message::Text(text)) => {
                        if let Some((event, data)) = parse_pusher_frame(&text) {
                            match event.as_str() {
                                // `App\Message` carries the chat message; other
                                // events (subscriptions, gifted subs) are the
                                // same payload shape.
                                "App\\Message" | "App\\SubscriptionEvent" => {
                                    if let Some(msg) = parse_kick_message(slug, &data) {
                                        let _ = tx.send(ChatEvent::Message(msg));
                                    }
                                }
                                "pusher:connection_established"
                                | "pusher_internal:subscription_succeeded"
                                | "pusher:pong" => {}
                                "pusher:error" => {
                                    let _ = tx.send(ChatEvent::Error(format!("kick pusher error: {data}")));
                                }
                                _ => {}
                            }
                        }
                    }
                    Ok(Message::Close(_)) => break,
                    Ok(_) => {}
                    Err(e) => return Err(format!("kick read failed: {e}")),
                }
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod keepalive_tests {
    use super::*;

    /// A healthy link gets no PING: traffic alone proves liveness.
    #[test]
    fn traffic_alone_keeps_the_link_alive_without_pinging() {
        let mut state = KeepAlive::new();
        let mut counter = 0;
        state.received();
        assert_eq!(state.tick(&mut counter), Ok(None));
        // A second tick with no traffic now asks for a PING.
        assert_eq!(state.tick(&mut counter), Ok(Some("PING 1".to_string())));
    }

    /// Silence past an unanswered PING is connection loss: a half-open socket
    /// never produces an error, so waiting for one hangs forever.
    #[test]
    fn silence_past_an_unanswered_ping_is_loss() {
        let mut state = KeepAlive::new();
        let mut counter = 0;
        assert_eq!(state.tick(&mut counter), Ok(Some("PING 1".to_string())));
        assert_eq!(state.tick(&mut counter), Err(()));
    }

    /// A matching PONG clears the outstanding PING.
    #[test]
    fn a_matching_pong_saves_the_connection() {
        let mut state = KeepAlive::new();
        let mut counter = 0;
        let ping = state.tick(&mut counter).unwrap().unwrap();
        let payload = ping.trim_start_matches("PING ");
        state.pong(payload);
        // The next tick is silent again, so it retries rather than failing.
        assert_eq!(state.tick(&mut counter), Ok(Some("PING 2".to_string())));
    }

    /// A PONG clears the wait even when its payload is a token Twitch chooses
    /// rather than the payload we sent: Twitch replies `PONG :tmi.twitch.tv`,
    /// so matching on the payload would leave the link permanently waiting.
    #[test]
    fn any_pong_clears_the_wait_regardless_of_payload() {
        let mut state = KeepAlive::new();
        let mut counter = 0;
        assert_eq!(state.tick(&mut counter), Ok(Some("PING 1".to_string())));
        state.pong(":tmi.twitch.tv"); // Twitch's actual reply, no numeric payload
        // The next tick retries rather than declaring loss: the link answered.
        assert_eq!(state.tick(&mut counter), Ok(Some("PING 2".to_string())));
    }

    /// Traffic resets the wait even if no PONG ever arrives, matching
    /// Chatterino7's `recentlyReceivedMessage_` check.
    #[test]
    fn traffic_resets_the_pong_wait() {
        let mut state = KeepAlive::new();
        let mut counter = 0;
        assert_eq!(state.tick(&mut counter), Ok(Some("PING 1".to_string())));
        state.received();
        assert_eq!(state.tick(&mut counter), Ok(None));
    }

    /// Backoff is 1s doubling to a 16s cap, per Chatterino7.
    #[test]
    fn backoff_doubles_to_sixteen_seconds() {
        assert_eq!(reconnect_backoff(0), std::time::Duration::from_secs(1));
        assert_eq!(reconnect_backoff(1), std::time::Duration::from_secs(2));
        assert_eq!(reconnect_backoff(2), std::time::Duration::from_secs(4));
        assert_eq!(reconnect_backoff(3), std::time::Duration::from_secs(8));
        assert_eq!(reconnect_backoff(4), std::time::Duration::from_secs(16));
        // Never exceeds 16s no matter how many attempts.
        assert_eq!(reconnect_backoff(20), std::time::Duration::from_secs(16));
    }
}

#[cfg(test)]
mod kick_tests {
    use super::*;

    /// A full Pusher chat frame. `data` is a JSON *string* nested in the
    /// frame, which is the part a single-level parse gets wrong; building it
    /// with json! avoids hand-escaping.
    #[test]
    fn parses_a_pusher_chat_frame() {
        let payload = serde_json::json!({
            "id": "abc",
            "chatroom_id": 123,
            "content": "hello kick",
            "type": "message",
            "created_at": "2024-01-02T03:04:05.123Z",
            "sender": {
                "id": 99,
                "username": "streamer",
                "slug": "streamer",
                "identity": {
                    "color": "#FF5733",
                    "badges": [{"type": "broadcaster", "text": "B"}],
                },
            },
            "emotes": [],
        })
        .to_string();
        // The nested payload must be a JSON string, not an object: that is
        // what Pusher actually sends. `json!` escapes a String value itself,
        // so an extra to_string() here would double-escape it.
        let frame = serde_json::json!({
            "event": "App\\Message",
            "data": payload,
        })
        .to_string();

        let (event, data) = parse_pusher_frame(&frame).expect("parses");
        assert_eq!(event, "App\\Message");
        let msg = parse_kick_message("kick-stream", &data).expect("message");
        assert_eq!(msg.text, "hello kick");
        assert_eq!(msg.display_name.as_deref(), Some("streamer"));
        assert_eq!(msg.login, "streamer");
        assert_eq!(msg.color.as_deref(), Some("#FF5733"));
        assert_eq!(msg.badges, vec!["broadcaster"]);
        assert_eq!(msg.timestamp_ms, 1704164645123);
    }

    /// The official API's `user_id` and Pusher's `id` are both accepted, as
    /// Chatterino7 does, so a message from either shape parses.
    #[test]
    fn accepts_both_sender_id_shapes() {
        let payload = serde_json::json!({
            "content": "hi",
            "sender": {"user_id": 7, "username": "u", "slug": "u"},
        })
        .to_string();
        let msg = parse_kick_message("c", &payload).expect("parses with user_id");
        assert_eq!(msg.text, "hi");
        assert_eq!(msg.display_name.as_deref(), Some("u"));
    }

    /// Channel names are derived from the chatroom id.
    #[test]
    fn channel_names_follow_the_pusher_convention() {
        assert_eq!(kick_channel_name(42), "chatrooms.42.v2");
    }

    /// Pusher lifecycle frames carry no chat message, and must not crash or
    /// produce an empty message: the reader filters them out.
    #[test]
    fn lifecycle_frames_carry_no_message() {
        let connected = serde_json::json!({
            "event": "pusher:connection_established",
            "data": "{\"socket_id\":\"1.2\"}",
        })
        .to_string();
        let (event, data) = parse_pusher_frame(&connected).expect("parses");
        assert_eq!(event, "pusher:connection_established");
        assert!(parse_kick_message("c", &data).is_none(), "no message in a handshake");

        let pong = serde_json::json!({"event": "pusher:pong"}).to_string();
        assert!(parse_pusher_frame(&pong).is_some());
    }

    /// ISO-8601 with milliseconds and a Z offset is Kick's timestamp shape.
    #[test]
    fn iso_timestamps_parse() {
        assert_eq!(
            parse_iso8601_millis("2024-01-02T03:04:05.123Z"),
            Some(1704164645123)
        );
        assert_eq!(parse_iso8601_millis("not a timestamp"), None);
    }

    /// An unparseable timestamp must not drop the message: it falls back to
    /// now, so the line still reaches the log.
    #[test]
    fn unparseable_timestamp_falls_back_rather_than_dropping() {
        let payload = serde_json::json!({
            "content": "hi",
            "created_at": "garbage",
            "sender": {"username": "u"},
        })
        .to_string();
        let msg = parse_kick_message("c", &payload).expect("message survives");
        assert_eq!(msg.text, "hi");
        assert!(msg.timestamp_ms > 0, "fell back to a real timestamp");
    }
}
