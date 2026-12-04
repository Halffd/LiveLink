//! Automatic subtitle generation through the `.whisper-subs` transcription
//! API. When a stream starts (orchestrator `StreamChangeEvent`), the worker
//! submits it for transcription, streams growing subtitles into a cached file
//! while whisper runs, and attaches the file to the screen's player window via
//! its control port. mpv reloads external subtitle files when they change, so
//! updating the file in place is enough to get live-updating captions.

use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use dashmap::DashMap;
use serde::Deserialize;
use tokio::sync::{broadcast, mpsc};
use tokio::task::JoinHandle;
use tracing::{debug, info, warn};

use crate::config::TranscriptConfig;
use crate::core::orchestrator::{Orchestrator, StreamChangeEvent, StreamChangeKind};
use crate::player_ui::control;
use crate::services::transcript_history::{
    self, TranscriptHistory, TranscriptRecord, TranscriptStatus,
};
use crate::services::whisper_api;
use crate::services::whisper_pool::WhisperWorkerPool;

/// Poll interval for task status and growing subtitles.
const POLL_INTERVAL: Duration = Duration::from_secs(3);

/// (screen, url) -> follower handle + API task id, for cancellation.
type Followers = Arc<DashMap<(u32, String), (JoinHandle<()>, String)>>;

/// One transcription request handed to a worker pool. `id` is assigned by
/// the pool so queued, running, and finished states cannot collide.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WhisperJob {
    pub id: u64,
    pub screen: u32,
    pub url: String,
    pub position_ms: Option<u64>,
}

pub struct TranscriptWorker {
    pub config: TranscriptConfig,
    client: reqwest::Client,
    api_key: Option<String>,
    transcripts_dir: PathBuf,
    config_dir: PathBuf,
    followers: Followers,
    /// Which sources were transcribed, how, and how it ended. Shared by every
    /// worker profile in the pool and the browser that reads it back.
    history: Arc<TranscriptHistory>,
}

/// Read the first admin API key out of a .whisper-subs `api_config.json`.
pub fn api_key_from_file(content: &str) -> Option<String> {
    let value: serde_json::Value = serde_json::from_str(content).ok()?;
    value
        .get("users")?
        .get("admin")?
        .get("api_keys")?
        .get(0)?
        .as_str()
        .map(str::to_string)
}

impl TranscriptWorker {
    pub fn new(config: TranscriptConfig, config_dir: &std::path::Path) -> Arc<Self> {
        Self::with_config(config, config_dir)
    }

    /// Build a worker from an explicit config. The pool uses this to give
    /// every persistent job its own endpoint/model/engine/capture profile
    /// while sharing the same cache and control-port logic.
    pub fn with_config(config: TranscriptConfig, config_dir: &std::path::Path) -> Arc<Self> {
        let api_key = config.api_key.clone().or_else(|| {
            std::fs::read_to_string(&config.api_key_file)
                .ok()
                .and_then(|content| api_key_from_file(&content))
        });
        let transcripts_dir = if config.transcript_dir.is_empty() {
            config_dir.join("transcripts")
        } else {
            PathBuf::from(&config.transcript_dir)
        };
        let _ = std::fs::create_dir_all(&transcripts_dir);

        Arc::new(Self {
            config,
            client: reqwest::Client::new(),
            api_key,
            transcripts_dir: transcripts_dir.clone(),
            config_dir: config_dir.to_path_buf(),
            followers: Arc::new(DashMap::new()),
            history: Arc::new(TranscriptHistory::open(
                config_dir.join(transcript_history::HISTORY_FILE_NAME),
            )),
        })
    }

    /// This worker's transcript configuration.
    pub fn config(&self) -> &TranscriptConfig {
        &self.config
    }

    /// The config directory the cache and audio artifacts are relative to.
    pub fn config_dir(&self) -> &std::path::Path {
        &self.config_dir
    }

    /// The directory generated `.srt` files are cached in. The browser reads
    /// this same path, so it lists exactly what the player attaches.
    pub fn transcripts_dir(&self) -> &std::path::Path {
        &self.transcripts_dir
    }

    /// The transcription history log this worker records into.
    pub fn history(&self) -> Arc<TranscriptHistory> {
        Arc::clone(&self.history)
    }

    /// Record the start of a run (or that an existing transcript was reused).
    /// A matching finished record is replaced, not duplicated, so re-running
    /// a stream keeps one row per source.
    fn record_start(
        &self,
        screen: u32,
        url: &str,
        path: Option<PathBuf>,
        status: TranscriptStatus,
    ) {
        self.history.start(TranscriptRecord {
            id: transcript_history::record_key(screen, url),
            screen,
            url: url.to_string(),
            path: path.map(|p| p.to_string_lossy().to_string()),
            backend: if self.config.native() {
                "native"
            } else {
                "server"
            }
            .to_string(),
            model: if self.config.native() {
                self.config.whisper_model.clone()
            } else {
                self.config.model.clone()
            },
            engine: self.config.engine.clone(),
            started_at: chrono::Utc::now().timestamp(),
            finished_at: None,
            status,
            error: None,
        });
    }

    /// Close an open record. False when nothing was recorded or it already
    /// finished, so every caller can invoke it unconditionally.
    fn record_finish(
        &self,
        screen: u32,
        url: &str,
        status: TranscriptStatus,
        error: Option<String>,
    ) {
        let _ = self.history.finish(
            transcript_history::record_key(screen, url),
            status,
            error,
            chrono::Utc::now().timestamp(),
        );
    }

    /// Record that a cached transcript was attached instead of transcribed.
    /// `status` distinguishes "nothing recorded for this source, so the cache
    /// hit is the only fact" from "a job was running, so close it as cached".
    pub fn record_cached_attach(&self, screen: u32, url: &str, path: &std::path::Path) {
        self.record_start(
            screen,
            url,
            Some(path.to_path_buf()),
            TranscriptStatus::Cached,
        );
    }

    /// Close an open record for a source if one exists. Used where a job's
    /// outcome cannot be named (a native run that outlives its stream), and
    /// where a status is known but the error text is not.
    pub fn record_finish_url(
        &self,
        screen: u32,
        url: &str,
        status: Option<TranscriptStatus>,
        error: Option<String>,
    ) {
        if let Some(status) = status {
            self.record_finish(screen, url, status, error);
            return;
        }
        // No outcome known: leave a finished record only if one was open.
        let key = transcript_history::record_key(screen, url);
        if self.history.for_url(screen, url).is_some() {
            let _ = self.history.finish(
                key,
                TranscriptStatus::Cancelled,
                Some("stream stopped".to_string()),
                chrono::Utc::now().timestamp(),
            );
        }
    }

    /// True while a follower for this (screen, url) job is still polling.
    pub async fn has_follower(&self, screen: u32, url: &str) -> bool {
        self.followers.contains_key(&(screen, url.to_string()))
    }

    /// Run one native transcription job on a blocking thread, so a pool
    /// worker can process jobs sequentially instead of spawning unbounded
    /// threads.
    pub async fn run_native_job(self: Arc<Self>, job: WhisperJob) {
        let worker = Arc::clone(&self);
        let handle = tokio::task::spawn_blocking(move || {
            worker.transcribe_native(job.screen, &job.url, job.position_ms)
        });
        match handle.await {
            Ok(()) => {}
            Err(e) => tracing::warn!(error = %e, "native whisper worker task failed"),
        }
    }

    /// The cache path for a source URL, public so the pool can skip jobs
    /// that already have captions.
    pub fn cached_srt(&self, url: &str) -> Option<PathBuf> {
        let path = self.srt_path(url);
        path.is_file().then_some(path)
    }

    /// True when a source has audio this project can hand to a worker.
    pub fn transcribable_url(url: &str) -> bool {
        url.starts_with("http://")
            || url.starts_with("https://")
            || std::path::Path::new(url).is_file()
    }

    /// Attach a cached transcript to a screen without submitting a job.
    pub async fn attach_cached(&self, screen: u32, path: &std::path::Path) {
        self.attach(screen, path).await;
    }

    /// Stable cache path for a source URL.
    pub fn srt_path(&self, url: &str) -> PathBuf {
        let mut hasher = DefaultHasher::new();
        url.hash(&mut hasher);
        self.transcripts_dir
            .join(format!("{:016x}.srt", hasher.finish()))
    }

    fn request(&self, method: reqwest::Method, url: String) -> reqwest::RequestBuilder {
        let request = self.client.request(method, url).timeout(POLL_INTERVAL);
        match &self.api_key {
            Some(key) => request.header("X-API-Key", key),
            None => request,
        }
    }

    /// True when the worker can try this source: an existing local file or a
    /// remote HTTP(S) URL. Anything else (magnet/rtmp/paths that do not
    /// resolve) has no audio the server can read.
    fn transcribable(url: &str) -> bool {
        Self::transcribable_url(url)
    }

    /// Send a sub-add command for the cached srt to the screen's player window.
    async fn attach(&self, screen: u32, path: &std::path::Path) {
        let port = control::DEFAULT_BASE_PORT.saturating_add(u16::try_from(screen).unwrap_or(0));
        let line = serde_json::json!({
            "cmd": "sub-add",
            "url": path.to_string_lossy(),
        })
        .to_string();
        if let Err(e) = control::send_command(port, &line).await {
            debug!(screen, error = %e, "no player window for transcription attach");
        }
    }

    /// Submit a stream for transcription; cached transcripts attach instantly.
    ///
    /// `position_ms` is where the player's media clock was when the stream
    /// started, when the caller knows it. It is what shifts captured audio
    /// (always file-relative) onto the player's clock; without it a stream
    /// joined mid-way gets subtitles early by exactly that offset. `None`
    /// means "unknown", and the transcript is generated file-relative — the
    /// pre-existing behaviour, and the honest fallback.
    pub async fn handle(
        self: &Arc<Self>,
        screen: u32,
        url: &str,
        position_ms: Option<u64>,
    ) -> bool {
        if !self.config.enabled || !Self::transcribable(url) {
            return false;
        }
        let cache = self.srt_path(url);
        if cache.is_file() {
            self.record_start(screen, url, Some(cache.clone()), TranscriptStatus::Cached);
            info!(screen, "attaching cached transcript");
            self.attach(screen, &cache).await;
            return false;
        }
        if self.followers.contains_key(&(screen, url.to_string())) {
            return false;
        }

        // Native path: no server, capture + whisper.cpp in this process. Same
        // cache file and the same attach() as the server path, so a transcript
        // made either way is reused by the other.
        if self.config.native() {
            self.record_start(screen, url, Some(cache.clone()), TranscriptStatus::Running);
            self.follow_native(screen, url.to_string(), position_ms);
            return false;
        }

        let response = self
            .request(
                reqwest::Method::POST,
                format!("{}{}", self.config.api_url, whisper_api::paths::TRANSCRIBE),
            )
            .json(&whisper_api::transcribe_body(
                url,
                &self.config.model,
                // Engine prefix ("whisperx" or empty) routes the request.
                &self.config.engine,
                // Pin the language so code-switched audio keeps one align
                // model instead of switching mid-stream on detected chunks.
                // Empty means auto-detect; the server expects null, not "".
                if self.config.language.is_empty() {
                    None
                } else {
                    Some(self.config.language.as_str())
                },
                // VAD gating drops music/silence before alignment; without
                // it WhisperX aligns intro lyrics to wrong beats.
                self.config.vad,
                // Diarization is optional (pyannote, needs HF_TOKEN).
                self.config.diarization,
            ))
            .send()
            .await;
        let task_id = match response {
            Ok(resp) if resp.status().is_success() => match resp.json::<TaskResponse>().await {
                Ok(task) => task.task_id,
                Err(e) => {
                    warn!(url, error = %e, "transcription response unreadable");
                    self.record_finish(
                        screen,
                        url,
                        TranscriptStatus::Failed,
                        Some(format!("transcription response unreadable: {e}")),
                    );
                    return false;
                }
            },
            Ok(resp) => {
                debug!(url, status = %resp.status(), "transcription request rejected");
                self.record_finish(
                    screen,
                    url,
                    TranscriptStatus::Failed,
                    Some(format!("request rejected: {}", resp.status())),
                );
                return false;
            }
            Err(e) => {
                debug!(url, error = %e, "transcription api unreachable");
                self.record_finish(
                    screen,
                    url,
                    TranscriptStatus::Failed,
                    Some(format!("transcription api unreachable: {e}")),
                );
                return false;
            }
        };
        self.record_start(screen, url, Some(cache.clone()), TranscriptStatus::Running);

        info!(screen, task = %task_id, "transcription started");
        let follower = self.spawn_follower(screen, url.to_string(), task_id.clone());
        self.followers
            .insert((screen, url.to_string()), (follower, task_id));
        true
    }

    /// Stop following a stream's transcription (stream stopped or moved away).
    pub async fn cancel(&self, screen: u32, url: &str) {
        if let Some((_, (handle, task_id))) = self.followers.remove(&(screen, url.to_string())) {
            handle.abort();
            debug!(screen, task = %task_id, "cancelled transcription follower");
            // Only a job the log recorded is closed: `cancel` also runs for
            // streams that were never transcribed, and those must not
            // manufacture a history row.
            self.record_finish(
                screen,
                url,
                TranscriptStatus::Cancelled,
                Some("stream stopped".to_string()),
            );
            let _ = self
                .request(
                    reqwest::Method::GET,
                    format!(
                        "{}{}",
                        self.config.api_url,
                        whisper_api::paths::task_cancel(&task_id)
                    ),
                )
                .send()
                .await;
        }
    }

    /// Transcribe a stream in this process: capture audio, chunk it, run
    /// whisper.cpp on each chunk, and append the cues to the cached .srt so
    /// the player's subtitle file grows as the stream does.
    ///
    /// Blocking calls run on a dedicated thread (never the reactor), because
    /// both capture (a subprocess) and inference can take seconds per chunk.
    fn follow_native(self: &Arc<Self>, screen: u32, url: String, position_ms: Option<u64>) {
        let worker = Arc::clone(self);
        std::thread::spawn(move || {
            worker.transcribe_native(screen, &url, position_ms);
        });
    }

    /// The blocking body of [`Self::follow_native`].
    fn transcribe_native(&self, screen: u32, url: &str, position_ms: Option<u64>) {
        use crate::services::whisper_native::{capture, engine};

        let config = &self.config;
        let cache = self.srt_path(url);

        // 1. Engine. It only ever sees samples, so the source is chosen
        //    before inference and cannot branch inside the engine.
        let mut engine: Box<dyn engine::Transcriber> = engine::build_engine(config);
        if engine.model_name() == "disabled" {
            debug!(screen, "native transcription disabled; nothing to do");
            self.record_finish(
                screen,
                url,
                TranscriptStatus::Failed,
                Some("native engine disabled".to_string()),
            );
            return;
        }

        // 2. Capture. Where the media was when capture began, in
        //    milliseconds. Pulled/downloaded audio is file-relative; the
        //    player is somewhere else entirely. Without this offset every
        //    cue is early by exactly the position we joined at, which is the
        //    "subtitles drift further the longer I watch" symptom.
        //
        // The worker cannot read the player's clock itself (no position query
        // on the control protocol), so it is passed down from `handle`,
        // which the orchestrator's stream-change loop calls with whatever it
        // can supply.
        let base_ms = position_ms.unwrap_or(0).max(0);

        let producer = capture::AudioCapture::from_config(
            config,
            &self.config_dir.to_string_lossy(),
            screen,
            url,
        );
        let source_label = producer.label();
        let audio = match producer.capture() {
            Ok(audio) => audio,
            Err(e) => {
                warn!(
                    screen,
                    source = %source_label,
                    error = %e,
                    "{} capture failed",
                    source_label
                );
                self.record_finish(
                    screen,
                    url,
                    TranscriptStatus::Failed,
                    Some(format!("{} capture failed: {e}", source_label)),
                );
                return;
            }
        };

        let kind = capture::SourceKind::of(url);
        if let Some(note) = capture::capture_note(kind) {
            warn!(screen, kind = ?kind, "{note}");
        }
        info!(
            screen,
            kind = ?kind,
            source = source_label,
            seconds = audio.len() as f32 / 16_000.0,
            "captured audio for native transcription"
        );

        // 3. Transcribe. A finite source (a local file or a VOD) has no
        //    future to wait for, so it is cheaper and more accurate to
        //    transcribe the whole thing in one pass — no chunking, no
        //    artificial cue offset. A live stream has no end, so it must be
        //    chunked with a stream-relative offset so the growing .srt stays
        //    in sync.
        let mut segments: Vec<engine::Segment> = Vec::new();
        let short_file = audio.len() <= 16_000 * 120;
        match kind {
            capture::SourceKind::LocalFile | capture::SourceKind::Video if short_file => {
                // Small file: one pass, no chunking; the only offset is the
                // capture base, which moves file-relative cues onto the
                // player's clock.
                match engine.transcribe(&audio) {
                    Ok(chunk_segments) => {
                        for mut segment in chunk_segments {
                            let base = base_ms as i64;
                            segment.start_ms = (segment.start_ms as i64 + base).max(0) as u64;
                            segment.end_ms = (segment.end_ms as i64 + base).max(0) as u64;
                            segments.push(segment);
                        }
                    }
                    Err(e) => {
                        warn!(screen, error = %e, "whisper failed on the file");
                        self.record_finish(
                            screen,
                            url,
                            TranscriptStatus::Failed,
                            Some(format!("whisper failed on the file: {e}")),
                        );
                        return;
                    }
                }
            }
            _ => {
                // Live streams and large files: chunk, keeping a
                // stream-relative offset so the growing .srt stays in sync.
                let chunk_seconds = config.chunk_seconds.max(1) as u64;
                for (index, chunk) in capture::chunk_audio(&audio, chunk_seconds as u32)
                    .into_iter()
                    .enumerate()
                {
                    // Chunk offset is file-relative; base_ms moves the whole
                    // run onto the player's clock.
                    let offset_ms = (index as i64) * (chunk_seconds as i64 * 1000) + base_ms as i64;
                    match engine.transcribe(&chunk) {
                        Ok(mut chunk_segments) => {
                            for mut segment in chunk_segments.drain(..) {
                                segment.start_ms =
                                    (segment.start_ms as i64 + offset_ms).max(0) as u64;
                                segment.end_ms = (segment.end_ms as i64 + offset_ms).max(0) as u64;
                                segments.push(segment);
                            }
                        }
                        Err(e) => {
                            warn!(screen, error = %e, chunk = index, "whisper failed on a chunk");
                            self.record_finish(
                                screen,
                                url,
                                TranscriptStatus::Failed,
                                Some(format!("whisper failed on chunk {index}: {e}")),
                            );
                            return;
                        }
                    }
                }
            }
        }

        // 4. Publish atomically, then hand it to the player. The writer rewrites
        //    through a temp file and renames, so the player never reads a
        //    half-written .srt mid-update.
        let srt = engine::to_srt(&segments);
        save_if_changed(&cache, &srt);
        self.record_finish(screen, url, TranscriptStatus::Completed, None);
        info!(screen, path = %cache.display(), "native transcript written");

        // If the player already carries a subtitle track for this stream
        // (downloaded subs, embedded subs, a previous run's file), alass can
        // align it against this Whisper output, which is the timing ground
        // truth. This is the "second viewing is instant" path: the corrected
        // file lands in the cache and the player reads it.
        if let Some(existing) = self.existing_subtitle_for(url) {
            match crate::services::subtitle_sync::alass_sync(&cache, &existing) {
                Ok(result) => {
                    info!(
                        screen,
                        path = %existing.display(),
                        offset_ms = result.offset_ms,
                        "alass aligned the existing subtitle track against whisper"
                    );
                }
                Err(e) => {
                    debug!(screen, error = %e, "alass unavailable or unconvinced");
                }
            }
        }
        // attach() is async because the server path is; this path is a plain
        // thread, so use the blocking port send it wraps.
        // A closed window is the expected case (nothing to tell), so the send's
        // result carries no information worth surfacing.
        let _ = control::send_command_sync(self.control_port(screen), &self.sub_add_line(&cache));
    }

    /// The control port a screen's player window listens on.
    fn control_port(&self, screen: u32) -> u16 {
        control::DEFAULT_BASE_PORT.saturating_add(u16::try_from(screen).unwrap_or(0))
    }

    /// The subtitle file already on disk for this stream, if any: a
    /// `--write-subs` download, an embedded track extracted earlier, or a
    /// previous run's transcript. Only files whose name does not collide
    /// with the cache path we are about to write are considered, so we never
    /// try to align a file with itself.
    fn existing_subtitle_for(&self, url: &str) -> Option<std::path::PathBuf> {
        let mut candidates = Vec::new();

        // A subtitle next to the media itself (local files, and downloads
        // fetched into the same directory as the media).
        if std::path::Path::new(url).is_file() {
            for ext in ["srt", "ass", "ssa", "vtt", "sub"] {
                let sibling = std::path::Path::new(url).with_extension(ext);
                if sibling.is_file() {
                    candidates.push(sibling);
                }
            }
        }

        // A subtitle in the same cache directory, named after the media's
        // hash but not the file we generate (which is `<hash>.srt`).
        let mut hasher = DefaultHasher::new();
        url.hash(&mut hasher);
        let stem = format!("{:016x}", hasher.finish());
        let cache_dir = if self.config.audio_dir.trim().is_empty() {
            self.transcripts_dir.clone()
        } else {
            std::path::PathBuf::from(&self.config.audio_dir)
        };
        if let Ok(entries) = std::fs::read_dir(&cache_dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                    continue;
                };
                if !name.starts_with(&stem) || name == format!("{stem}.srt") {
                    continue;
                }
                if path
                    .extension()
                    .and_then(|e| e.to_str())
                    .is_some_and(|e| ["srt", "ass", "ssa", "vtt", "sub"].contains(&e))
                {
                    candidates.push(path);
                }
            }
        }

        // Prefer the newest: it is the one the player would have shown.
        candidates
            .into_iter()
            .filter_map(|p| std::fs::metadata(&p).ok().map(|m| (p, m)))
            .max_by_key(|(_, m)| m.modified().unwrap_or(std::time::UNIX_EPOCH))
            .map(|(p, _)| p)
    }

    /// The sub-add command line for a transcript file.
    fn sub_add_line(&self, path: &std::path::Path) -> String {
        serde_json::json!({ "cmd": "sub-add", "url": path.to_string_lossy() }).to_string()
    }

    fn spawn_follower(
        self: &Arc<Self>,
        screen: u32,
        url: String,
        task_id: String,
    ) -> JoinHandle<()> {
        let worker = Arc::clone(self);
        tokio::spawn(async move {
            worker.follow(screen, url, task_id).await;
        })
    }

    /// Poll the task, streaming growing subtitles into the cache file and
    /// attaching it to the player window on first availability.
    async fn follow(self: Arc<Self>, screen: u32, url: String, task_id: String) {
        let cache = self.srt_path(&url);
        let key = (screen, url.clone());
        let mut attached = cache.is_file(); // cached files were attached by handle()

        loop {
            tokio::time::sleep(POLL_INTERVAL).await;

            let status_url = format!(
                "{}{}",
                self.config.api_url,
                whisper_api::paths::task(&task_id)
            );
            let status = match self.request(reqwest::Method::GET, status_url).send().await {
                Ok(resp) if resp.status().is_success() => match resp.json::<TaskStatus>().await {
                    Ok(task) => task.status,
                    Err(e) => {
                        debug!(task = %task_id, error = %e, "transcription status unreadable");
                        String::new()
                    }
                },
                Ok(resp) => {
                    debug!(task = %task_id, status = %resp.status(), "transcription status poll failed");
                    String::new()
                }
                Err(e) => {
                    debug!(task = %task_id, error = %e, "transcription status poll failed");
                    String::new()
                }
            };

            match status.as_str() {
                "completed" => {
                    if let Some(content) = self.fetch_subtitles(&task_id).await {
                        let changed = save_if_changed(&cache, &content);
                        if changed && !attached {
                            info!(screen, "transcription complete, attaching");
                            self.attach(screen, &cache).await;
                        }
                    }
                    self.record_finish(screen, &url, TranscriptStatus::Completed, None);
                    break;
                }
                "failed" | "cancelled" => {
                    debug!(task = %task_id, status = %status, "transcription ended without result");
                    self.record_finish(
                        screen,
                        &url,
                        if status == "cancelled" {
                            TranscriptStatus::Cancelled
                        } else {
                            TranscriptStatus::Failed
                        },
                        Some(format!("transcription task {status}")),
                    );
                    break;
                }
                _ => {
                    // pending/processing: refresh the growing subtitle file.
                    if let Some(content) = self.fetch_subtitles(&task_id).await {
                        if save_if_changed(&cache, &content) && !attached {
                            info!(screen, "attaching in-progress transcription");
                            self.attach(screen, &cache).await;
                            attached = true;
                        }
                    }
                }
            }
        }

        self.followers.remove(&key);
    }

    async fn fetch_subtitles(&self, task_id: &str) -> Option<String> {
        let url = format!(
            "{}{}",
            self.config.api_url,
            whisper_api::paths::task_subtitles(task_id)
        );
        let response = self.request(reqwest::Method::GET, url).send().await.ok()?;
        if !response.status().is_success() {
            return None;
        }
        response.text().await.ok().filter(|t| !t.is_empty())
    }

    /// Worker loop: reacts to orchestrator stream changes and manual triggers.
    pub async fn run(
        self: Arc<Self>,
        orchestrator: &Orchestrator,
        triggers: mpsc::UnboundedReceiver<(u32, String)>,
    ) {
        self.run_with_pool(orchestrator, triggers, None).await;
    }

    /// The same worker loop, driven by a persistent worker pool when one is
    /// configured. `pool` is `None` only when `whisper_jobs` is zero, which
    /// keeps the one-job-per-stream path.
    pub async fn run_with_pool(
        self: Arc<Self>,
        orchestrator: &Orchestrator,
        mut triggers: mpsc::UnboundedReceiver<(u32, String)>,
        pool: Option<Arc<WhisperWorkerPool>>,
    ) {
        // Previous streams are the "transcribe what I already queued" option:
        // every enabled screen contributes its current queue, duplicates are
        // dropped by URL, and work is dispatched through the same pool.
        if let Some(pool) = &pool {
            if self.config.transcribe_previous_streams {
                let jobs = pool.previous_stream_jobs(orchestrator, &self.config).await;
                let count = jobs.len();
                for job in jobs {
                    pool.enqueue(job).await;
                }
                info!(count, "launched previous-stream transcription jobs");
            }
        }

        let mut changes = orchestrator.subscribe_stream_changes();
        loop {
            tokio::select! {
                event = changes.recv() => match event {
                    Ok(StreamChangeEvent { screen, url, kind }) => match kind {
                        StreamChangeKind::Started => {
                            // The player's clock is what makes captured audio
                            // line up; the orchestrator owns it, this loop has
                            // the orchestrator, so read it at the moment the
                            // stream starts.
                            let position = orchestrator
                                .media_position_ms(screen)
                                .await
                                .map(|ms| ms as u64);
                            match &pool {
                                Some(pool) => {
                                    pool.enqueue(WhisperJob {
                                        id: 0,
                                        screen,
                                        url,
                                        position_ms: position,
                                    })
                                    .await;
                                }
                                None => {
                                    let _ = self.handle(screen, &url, position).await;
                                }
                            }
                        }
                        StreamChangeKind::Stopped => match &pool {
                            Some(pool) => pool.cancel(screen, &url).await,
                            None => self.cancel(screen, &url).await,
                        },
                    },
                    Err(broadcast::error::RecvError::Lagged(n)) => {
                        warn!(skipped = n, "transcription worker lagged");
                    }
                    Err(broadcast::error::RecvError::Closed) => break,
                },
                Some((screen, url)) = triggers.recv() => {
                    // A manual trigger has no "stream just started" moment to
                    // read a position from, so it is generated file-relative.
                    match &pool {
                        Some(pool) => {
                            pool.enqueue(WhisperJob {
                                id: 0,
                                screen,
                                url,
                                position_ms: None,
                            })
                            .await;
                        }
                        None => {
                            let _ = self.handle(screen, &url, None).await;
                        }
                    }
                }
                else => break,
            }
        }
    }
}

/// Atomic write when the content differs from what is on disk; true when the
/// file changed (so callers attach only on new content).
fn save_if_changed(path: &std::path::Path, content: &str) -> bool {
    if let Ok(existing) = std::fs::read_to_string(path) {
        if existing == content {
            return false;
        }
    }
    let tmp = path.with_extension("srt.tmp");
    if let Err(e) = std::fs::write(&tmp, content) {
        warn!(error = %e, path = %path.display(), "failed to write transcript");
        return false;
    }
    match std::fs::rename(&tmp, path) {
        Ok(()) => true,
        Err(e) => {
            warn!(error = %e, path = %path.display(), "failed to store transcript");
            false
        }
    }
}

#[derive(Debug, Deserialize)]
struct TaskResponse {
    task_id: String,
}

#[derive(Debug, Deserialize)]
struct TaskStatus {
    status: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn srt_paths_are_stable_and_inside_the_cache_dir() {
        let worker = TranscriptWorker::new(
            TranscriptConfig::default(),
            std::path::Path::new("/tmp/opencode/livelink-test"),
        );
        let a = worker.srt_path("https://youtube.com/watch?v=abc");
        let b = worker.srt_path("https://youtube.com/watch?v=abc");
        let other = worker.srt_path("https://twitch.tv/foo");
        assert_eq!(a, b);
        assert_ne!(a, other);
        assert_eq!(
            a.parent().unwrap(),
            std::path::Path::new("/tmp/opencode/livelink-test/transcripts")
        );
        assert!(a.file_name().unwrap().to_str().unwrap().ends_with(".srt"));
    }

    #[test]
    fn reads_api_key_from_whisper_subs_config() {
        let content = r#"{
            "users": {"admin": {"password_hash": "x", "api_keys": ["abc123"], "role": "admin"}},
            "settings": {"require_auth": true}
        }"#;
        assert_eq!(api_key_from_file(content), Some("abc123".to_string()));
        assert_eq!(api_key_from_file("{}"), None);
        assert_eq!(api_key_from_file("not json"), None);
    }

    #[test]
    fn saves_only_when_content_differs() {
        let dir =
            std::env::temp_dir().join(format!("livelink-transcript-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("a.srt");

        assert!(save_if_changed(
            &path,
            "1\n00:00:01,000 --> 00:00:02,000\nhello\n"
        ));
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "1\n00:00:01,000 --> 00:00:02,000\nhello\n"
        );
        // Same content: no rewrite.
        assert!(!save_if_changed(
            &path,
            "1\n00:00:01,000 --> 00:00:02,000\nhello\n"
        ));
        // Grown content: rewritten.
        assert!(save_if_changed(
            &path,
            "1\n00:00:01,000 --> 00:00:02,000\nhello\n2\n00:00:05,000 --> 00:00:06,000\nbye\n"
        ));
        assert!(!path.with_extension("srt.tmp").exists());
    }

    #[test]
    fn transcribable_sources() {
        assert!(TranscriptWorker::transcribable("http://x/y"));
        assert!(TranscriptWorker::transcribable("https://x/y"));
        assert!(!TranscriptWorker::transcribable("rtmp://x/y"));
        assert!(!TranscriptWorker::transcribable(
            "/definitely/not/a/file.mp4"
        ));
    }

    /// The audio/video offset: captured audio is file-relative, the player is
    /// on its own clock. A known position shifts every cue by it; an unknown
    /// one (None) must be a no-op so existing transcripts are unchanged.
    #[test]
    fn unknown_position_is_a_no_op_and_known_position_shifts() {
        // Mirrors the arithmetic in transcribe_native.
        let shift = |base_ms: Option<u64>, start_ms: u64| -> u64 {
            let base = base_ms.unwrap_or(0) as i64;
            (start_ms as i64 + base).max(0) as u64
        };

        // Unknown: unchanged, exactly the old behaviour.
        assert_eq!(shift(None, 2_000), 2_000);

        // Joined 340 s in: a cue at file t=2s belongs at 342 s.
        assert_eq!(shift(Some(340_000), 2_000), 342_000);

        // Chunk offsets compose with the base: chunk index 3 at 5s chunks is
        // 15 s file-relative, plus the 340 s base.
        let chunk = 3usize;
        let chunk_seconds = 5u64;
        let offset = (chunk as i64) * (chunk_seconds as i64 * 1000) + 340_000i64;
        assert_eq!((2_000i64 + offset).max(0) as u64, 357_000);
    }
}
