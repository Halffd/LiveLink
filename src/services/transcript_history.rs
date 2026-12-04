//! Transcript browser data and the transcription history log.
//!
//! Two surfaces over the same cache directory:
//!
//! - the browser lists every transcript file the worker left behind (cues,
//!   covered duration, first line, size, mtime), so finished subtitles are
//!   readable without a server anywhere in the loop;
//! - the history log records what each attempt did (started when, which
//!   backend and model, how it ended), so a restart keeps the record.
//!
//! The cache file name is a hash of its source URL, so the history log is the
//! only place the file-to-URL mapping lives. That is why both live here: the
//! browser needs the log to name a transcript by its source.
//!
//! The log is one JSON document rewritten atomically under an advisory
//! `flock`, and every write merges against what is already on disk. The pool
//! runs several worker profiles in one process and the API server can be a
//! second process entirely, so a write that blindly overwrote the file would
//! drop the other writer's records.

use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use chrono::DateTime;
use serde::{Deserialize, Serialize};
use tracing::warn;

use crate::player_ui::subtitle;

/// File name of the history log inside the config directory.
pub const HISTORY_FILE_NAME: &str = "transcript-history.json";

/// Rows kept in the log; runs older than this are dropped.
pub const MAX_HISTORY_ENTRIES: usize = 400;

/// Longest preview line kept for one transcript.
const PREVIEW_CHARS: usize = 80;

/// Extensions the browser lists.
const TRANSCRIPT_EXTENSIONS: &[&str] = &["srt", "vtt", "ass", "ssa"];

/// Where one transcription attempt ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TranscriptStatus {
    /// Submitted and being worked on.
    Running,
    /// Finished; the transcript file is in the cache.
    Completed,
    /// Finished without a usable transcript.
    Failed,
    /// Abandoned before it produced anything.
    Cancelled,
    /// No job ran: an already cached transcript was attached instead.
    Cached,
}

impl TranscriptStatus {
    /// Human label for panels and API clients.
    pub fn label(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
            Self::Cached => "cached",
        }
    }

    /// True once this status can no longer change.
    pub fn is_final(self) -> bool {
        matches!(
            self,
            Self::Completed | Self::Failed | Self::Cancelled | Self::Cached
        )
    }
}

/// One transcription attempt for a (screen, url) pair.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TranscriptRecord {
    /// Stable key for the (screen, url) pair, so re-running the same stream
    /// updates one row instead of appending a duplicate.
    pub id: u64,
    pub screen: u32,
    pub url: String,
    /// Cache file this job wrote or attached.
    #[serde(default)]
    pub path: Option<String>,
    /// `native` (in-process whisper.cpp) or `server` (.whisper-subs).
    pub backend: String,
    /// Model used for the run.
    #[serde(default)]
    pub model: String,
    /// Engine prefix passed to the backend ("whisperx" or empty).
    #[serde(default)]
    pub engine: String,
    /// Unix seconds when the job was submitted.
    pub started_at: i64,
    /// Unix seconds when the job ended; `None` while it is still running.
    #[serde(default)]
    pub finished_at: Option<i64>,
    pub status: TranscriptStatus,
    /// Failure or cancellation reason, when there was one.
    #[serde(default)]
    pub error: Option<String>,
}

impl TranscriptRecord {
    /// Seconds the run took, once it has finished.
    pub fn elapsed_secs(&self) -> Option<i64> {
        self.finished_at.map(|done| (done - self.started_at).max(0))
    }

    /// Backend and model as one line, for a history row.
    pub fn profile_label(&self) -> String {
        let model = if self.model.is_empty() {
            self.backend.as_str()
        } else {
            self.model.as_str()
        };
        format!("{} · {}", self.backend, model)
    }
}

/// Stable key for one (screen, url) pair.
pub fn record_key(screen: u32, url: &str) -> u64 {
    let mut hasher = DefaultHasher::new();
    screen.hash(&mut hasher);
    url.hash(&mut hasher);
    hasher.finish()
}

/// One transcript file in the cache directory.
#[derive(Debug, Clone, PartialEq)]
pub struct TranscriptFile {
    pub path: PathBuf,
    pub bytes: u64,
    /// File modification time, unix seconds.
    pub modified_secs: i64,
    /// Cues parsed out of the file (0 for an empty or unparsable one).
    pub cues: usize,
    /// Seconds the transcript covers (the last cue's end).
    pub duration_secs: u64,
    /// First cue text, one line, truncated.
    pub preview: String,
}

impl TranscriptFile {
    /// File name, for a list row.
    pub fn name(&self) -> String {
        self.path
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_default()
    }

    /// Modification time as `YYYY-MM-DD HH:MM`.
    pub fn modified_label(&self) -> String {
        format_timestamp(self.modified_secs)
    }
}

/// `secs` as a local-wall-clock date, or "-" when it is out of range.
fn format_timestamp(secs: i64) -> String {
    DateTime::from_timestamp(secs, 0)
        .map(|time| time.format("%Y-%m-%d %H:%M").to_string())
        .unwrap_or_else(|| "-".to_string())
}

/// Read the directory transcripts are cached in from the server config
/// (`transcript.transcript_dir`), falling back to `<config_dir>/transcripts`
/// exactly like the worker does.
pub fn transcripts_dir_from_config_dir(config_dir: &Path) -> PathBuf {
    if let Ok(content) = std::fs::read_to_string(config_dir.join("player.json")) {
        if let Ok(value) = serde_json::from_str::<serde_json::Value>(&content) {
            if let Some(dir) = value["transcript"]["transcript_dir"].as_str() {
                if !dir.trim().is_empty() {
                    return PathBuf::from(dir);
                }
            }
        }
    }
    config_dir.join("transcripts")
}

/// List every transcript in `dir`, newest first. A file that cannot be read
/// or parsed still appears — it exists, and an empty cue count says the rest.
pub fn scan_transcripts(dir: &Path) -> Vec<TranscriptFile> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut files: Vec<TranscriptFile> = entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.is_file())
        .filter(|path| {
            path.extension()
                .and_then(|ext| ext.to_str())
                .map(|ext| TRANSCRIPT_EXTENSIONS.contains(&ext))
                .unwrap_or(false)
        })
        .map(|path| describe_file(&path))
        .collect();
    files.sort_by(|a, b| b.modified_secs.cmp(&a.modified_secs));
    files
}

/// One file's browser facts: size, mtime, cue count, covered duration, first
/// line.
fn describe_file(path: &Path) -> TranscriptFile {
    let metadata = std::fs::metadata(path).ok();
    let bytes = metadata.as_ref().map(|m| m.len()).unwrap_or(0);
    let modified_secs = metadata
        .as_ref()
        .and_then(|m| m.modified().ok())
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|age| age.as_secs() as i64)
        .unwrap_or_default();

    let cues = subtitle::parse_subtitles(&path.to_string_lossy());
    let duration_secs = cues
        .iter()
        .map(|cue| cue.end)
        .fold(0.0f64, f64::max)
        .max(0.0) as u64;
    let preview = cues
        .iter()
        .map(|cue| cue.text.trim())
        .find(|text| !text.is_empty())
        .map(one_line)
        .unwrap_or_default();

    TranscriptFile {
        path: path.to_path_buf(),
        bytes,
        modified_secs,
        cues: cues.len(),
        duration_secs,
        preview,
    }
}

/// Collapse a cue's newlines to spaces so a preview stays one row.
fn one_line(text: &str) -> String {
    let joined: Vec<&str> = text.split_whitespace().collect();
    let collapsed = joined.join(" ");
    collapsed.chars().take(PREVIEW_CHARS).collect()
}

/// True when `file` matches `query`. An empty query matches everything.
/// Matching covers the file name, its source URL, the cache path and the
/// first line — the text a user can see without opening the file.
pub fn matches_query(file: &TranscriptFile, source_url: &str, query: &str) -> bool {
    let query = query.trim().to_lowercase();
    if query.is_empty() {
        return true;
    }
    let haystacks = [
        file.name().to_lowercase(),
        source_url.to_lowercase(),
        file.path.to_string_lossy().to_lowercase(),
        file.preview.to_lowercase(),
    ];
    haystacks.iter().any(|haystack| haystack.contains(&query))
}

/// The source URL for a cache file, from the history log. The file name is a
/// hash of the URL, so without this the browser can only show that hash.
pub fn source_url_for(path: &Path, records: &[TranscriptRecord]) -> Option<String> {
    let path = path.to_string_lossy().to_string();
    records
        .iter()
        .filter(|record| record.path.as_deref() == Some(path.as_str()))
        .max_by_key(|record| record.started_at)
        .map(|record| record.url.clone())
}

/// The persisted transcription log. Cheap to clone through an `Arc`: the file
/// is only read at load and at merge time.
pub struct TranscriptHistory {
    path: PathBuf,
    entries: Mutex<Vec<TranscriptRecord>>,
}

impl TranscriptHistory {
    /// Load the log at `path`. A missing or unparsable file is an empty log,
    /// never a panic: losing a log must not stop transcription.
    pub fn open(path: impl Into<PathBuf>) -> Self {
        let path = path.into();
        let entries = std::fs::read_to_string(&path)
            .ok()
            .and_then(|content| serde_json::from_str::<Vec<TranscriptRecord>>(&content).ok())
            .unwrap_or_default();
        Self {
            path,
            entries: Mutex::new(entries),
        }
    }

    /// The history file's path.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Records, newest first.
    pub fn entries(&self) -> Vec<TranscriptRecord> {
        let entries = self.lock();
        let mut sorted = entries.clone();
        sorted.sort_by(|a, b| b.started_at.cmp(&a.started_at).then(b.id.cmp(&a.id)));
        sorted
    }

    /// Number of records held.
    pub fn len(&self) -> usize {
        self.lock().len()
    }

    /// True when nothing has been recorded yet.
    pub fn is_empty(&self) -> bool {
        self.lock().is_empty()
    }

    /// Insert or refresh the record for this (screen, url) pair as the start
    /// of a run: a previous final result is replaced, never appended to.
    pub fn start(&self, record: TranscriptRecord) {
        let mut entries = self.lock();
        entries.retain(|entry| entry.id != record.id);
        entries.push(record);
        cap_entries(&mut entries);
        self.persist(&entries);
    }

    /// Close an open record. Returns false when there is nothing to close:
    /// nothing was recorded for the key, or it already finished. That makes
    /// every call site safe to hit on every stream stop.
    pub fn finish(
        &self,
        key: u64,
        status: TranscriptStatus,
        error: Option<String>,
        finished_at: i64,
    ) -> bool {
        let mut entries = self.lock();
        let Some(record) = entries.iter_mut().find(|entry| entry.id == key) else {
            return false;
        };
        if record.status.is_final() {
            return false;
        }
        record.status = status;
        record.finished_at = Some(finished_at);
        record.error = error.filter(|text| !text.is_empty());
        self.persist(&entries);
        true
    }

    /// The latest record for one (screen, url) pair.
    pub fn for_url(&self, screen: u32, url: &str) -> Option<TranscriptRecord> {
        let key = record_key(screen, url);
        let entries = self.lock();
        entries
            .iter()
            .filter(|entry| entry.id == key)
            .max_by_key(|entry| entry.started_at)
            .cloned()
    }

    /// Records whose url, path, profile or error contains `query`.
    pub fn search(&self, query: &str) -> Vec<TranscriptRecord> {
        let query = query.trim().to_lowercase();
        let entries = self.entries();
        if query.is_empty() {
            return entries;
        }
        entries
            .into_iter()
            .filter(|record| {
                let haystacks = [
                    record.url.to_lowercase(),
                    record.path.clone().unwrap_or_default().to_lowercase(),
                    record.profile_label().to_lowercase(),
                    record.error.clone().unwrap_or_default().to_lowercase(),
                ];
                haystacks.iter().any(|hay| hay.contains(&query))
            })
            .collect()
    }

    /// Drop every record and delete the file.
    pub fn clear(&self) {
        let mut entries = self.lock();
        entries.clear();
        if let Err(e) = std::fs::remove_file(&self.path) {
            debug_missing_file(&e, &self.path);
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Vec<TranscriptRecord>> {
        // A poisoned lock still holds the records; recovering them is better
        // than losing the log because one writer panicked mid-merge.
        self.entries.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Write `entries` merged with whatever is on disk. Merging is the point:
    /// the pool's workers and the API process each hold their own copy, and a
    /// plain overwrite would drop whichever writer loaded the file first.
    fn persist(&self, entries: &[TranscriptRecord]) {
        if let Some(parent) = self.path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }

        let lock_path = self.path.with_extension("lock");
        let _lock = FileLock::acquire(&lock_path);

        let mut merged = std::fs::read_to_string(&self.path)
            .ok()
            .and_then(|content| serde_json::from_str::<Vec<TranscriptRecord>>(&content).ok())
            .unwrap_or_default();
        for record in entries {
            merged.retain(|existing| existing.id != record.id);
            merged.push(record.clone());
        }
        cap_entries(&mut merged);

        let json = match serde_json::to_string_pretty(&merged) {
            Ok(json) => json,
            Err(e) => {
                warn!(error = %e, path = %self.path.display(), "merged history not serializable");
                return;
            }
        };
        let tmp = self.path.with_extension("json.tmp");
        if let Err(e) = std::fs::write(&tmp, &json) {
            warn!(error = %e, path = %self.path.display(), "failed to write history");
            return;
        }
        if let Err(e) = std::fs::rename(&tmp, &self.path) {
            warn!(error = %e, path = %self.path.display(), "failed to store history");
        }
    }
}

/// Keep the newest records only, newest first.
fn cap_entries(entries: &mut Vec<TranscriptRecord>) {
    entries.sort_by(|a, b| b.started_at.cmp(&a.started_at).then(b.id.cmp(&a.id)));
    entries.truncate(MAX_HISTORY_ENTRIES);
}

fn debug_missing_file(error: &std::io::Error, path: &Path) {
    if error.kind() != std::io::ErrorKind::NotFound {
        warn!(error = %error, path = %path.display(), "failed to remove history");
    }
}

/// An advisory exclusive lock on a lock file, so two processes do not merge
/// into the same history at once. `None` when the lock file cannot be opened:
/// the write still happens, just without mutual exclusion, which is the
/// behaviour that existed before locks were used at all.
struct FileLock(Option<std::fs::File>);

impl FileLock {
    fn acquire(path: &Path) -> Self {
        let file = std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(false)
            .open(path)
            .ok();
        #[cfg(unix)]
        if let Some(file) = &file {
            use std::os::unix::io::AsRawFd;
            // Blocking request: a waiting writer simply waits, and these
            // writes are rare (once per job).
            let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) };
            if rc != 0 {
                warn!(path = %path.display(), "history lock not acquired");
            }
        }
        Self(file)
    }
}

impl Drop for FileLock {
    fn drop(&mut self) {
        #[cfg(unix)]
        if let Some(file) = &self.0 {
            use std::os::unix::io::AsRawFd;
            let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_UN) };
            if rc != 0 {
                warn!("history lock not released");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("livelink-history-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write(dir: &Path, name: &str, content: &str) -> PathBuf {
        let path = dir.join(name);
        std::fs::write(&path, content).unwrap();
        path
    }

    fn record(screen: u32, url: &str, status: TranscriptStatus) -> TranscriptRecord {
        TranscriptRecord {
            id: record_key(screen, url),
            screen,
            url: url.to_string(),
            path: None,
            backend: "native".to_string(),
            model: "ggml-small.bin".to_string(),
            engine: String::new(),
            started_at: 1_700_000_000,
            finished_at: None,
            status,
            error: None,
        }
    }

    #[test]
    fn records_round_trip_through_disk() {
        let dir = temp_dir("round-trip");
        let path = dir.join(HISTORY_FILE_NAME);
        let history = TranscriptHistory::open(&path);

        history.start(record(1, "https://one", TranscriptStatus::Running));
        assert_eq!(history.len(), 1);

        // A reload is a fresh reader: the record survived the file, not just
        // the struct in memory.
        let reloaded = TranscriptHistory::open(&path);
        let entries = reloaded.entries();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].url, "https://one");
        assert_eq!(entries[0].status, TranscriptStatus::Running);
    }

    #[test]
    fn a_missing_or_corrupt_log_is_empty_not_a_panic() {
        let dir = temp_dir("corrupt");
        let missing = TranscriptHistory::open(dir.join("nope.json"));
        assert!(missing.is_empty());

        let broken = write(&dir, HISTORY_FILE_NAME, "{not an array");
        let history = TranscriptHistory::open(&broken);
        assert!(history.is_empty());
        // A corrupt log can still be written over.
        history.start(record(2, "https://two", TranscriptStatus::Running));
        assert_eq!(history.len(), 1);
    }

    #[test]
    fn start_replaces_a_finished_record_rather_than_duplicating_it() {
        let dir = temp_dir("upsert");
        let history = TranscriptHistory::open(dir.join(HISTORY_FILE_NAME));
        history.start(record(1, "https://one", TranscriptStatus::Running));
        history.finish(
            record_key(1, "https://one"),
            TranscriptStatus::Completed,
            None,
            1_700_000_100,
        );
        // The stream was re-subscribed: one row, back to running.
        history.start(record(1, "https://one", TranscriptStatus::Running));

        assert_eq!(history.len(), 1);
        let entry = history
            .for_url(1, "https://one")
            .expect("record for the url");
        assert_eq!(entry.status, TranscriptStatus::Running);
        assert_eq!(entry.finished_at, None);
    }

    #[test]
    fn finish_is_idempotent_and_false_without_a_record() {
        let dir = temp_dir("finish");
        let history = TranscriptHistory::open(dir.join(HISTORY_FILE_NAME));
        let key = record_key(1, "https://one");

        // Nothing recorded: callers stream-stop on every stop, so this must
        // be a no-op instead of inventing a history row.
        assert!(!history.finish(key, TranscriptStatus::Cancelled, None, 10));
        assert!(history.is_empty());

        history.start(record(1, "https://one", TranscriptStatus::Running));
        assert!(history.finish(
            key,
            TranscriptStatus::Failed,
            Some("boom".to_string()),
            1_700_000_030
        ));
        // Already final: the follower's shutdown path must not reopen it.
        assert!(!history.finish(key, TranscriptStatus::Cancelled, None, 1_700_000_040));

        let entry = history.for_url(1, "https://one").expect("record");
        assert_eq!(entry.status, TranscriptStatus::Failed);
        assert_eq!(entry.error.as_deref(), Some("boom"));
        // 30 wall-clock seconds between the run's start and this finish.
        assert_eq!(entry.elapsed_secs(), Some(30));
    }

    #[test]
    fn persist_merges_records_written_by_another_reader() {
        let dir = temp_dir("merge");
        let path = dir.join(HISTORY_FILE_NAME);

        // Two workers, as the pool builds them: both loaded the log before
        // either wrote.
        let first = TranscriptHistory::open(&path);
        let second = TranscriptHistory::open(&path);

        first.start(record(1, "https://first", TranscriptStatus::Running));
        second.start(record(2, "https://second", TranscriptStatus::Running));

        // Whichever writes last must keep the other's record.
        let essay = TranscriptHistory::open(&path);
        let urls: Vec<String> = essay.entries().into_iter().map(|r| r.url).collect();
        assert_eq!(urls.len(), 2, "one writer dropped the other: {urls:?}");
        assert!(urls.contains(&"https://first".to_string()));
        assert!(urls.contains(&"https://second".to_string()));
    }

    #[test]
    fn entries_are_newest_first_and_capped() {
        let dir = temp_dir("cap");
        let history = TranscriptHistory::open(dir.join(HISTORY_FILE_NAME));
        let total = MAX_HISTORY_ENTRIES + 5;
        for index in 0..total {
            let mut entry = record(1, &format!("https://{index}"), TranscriptStatus::Running);
            entry.started_at = 1_700_000_000 + index as i64;
            history.start(entry);
        }
        assert_eq!(history.len(), MAX_HISTORY_ENTRIES);
        let entries = history.entries();
        // Newest first: the newest run (index total-1) leads, and the oldest
        // run that survived the cap (index total - MAX) trails.
        assert!(entries[0].started_at > entries[1].started_at);
        assert_eq!(entries[0].url, format!("https://{}", total - 1));
        assert_eq!(
            entries.last().unwrap().url,
            format!("https://{}", total - MAX_HISTORY_ENTRIES)
        );
    }

    #[test]
    fn clear_forgets_everything_on_disk_too() {
        let dir = temp_dir("clear");
        let history = TranscriptHistory::open(dir.join(HISTORY_FILE_NAME));
        history.start(record(1, "https://one", TranscriptStatus::Running));
        assert!(history.path().is_file());

        history.clear();
        assert!(history.is_empty());
        assert!(!history.path().is_file());
    }

    #[test]
    fn scan_lists_transcripts_with_their_facts() {
        let dir = temp_dir("scan");
        std::thread::sleep(std::time::Duration::from_millis(20));
        write(
            &dir,
            "aaa.srt",
            "1\n00:00:01,000 --> 00:00:02,000\nfirst line\n\n2\n01:00:00,000 --> 01:00:30,000\nsecond\n",
        );
        // Not a transcript format, and a temp file the writer left behind.
        write(&dir, "notes.txt", "not subtitles");
        write(
            &dir,
            "half.srt.tmp",
            "1\n00:00:01,000 --> 00:00:02,000\npartial\n",
        );

        let files = scan_transcripts(&dir);
        assert_eq!(files.len(), 1, "scan listed a non-transcript: {files:?}");
        let file = &files[0];
        assert_eq!(file.name(), "aaa.srt");
        assert_eq!(file.cues, 2);
        assert_eq!(file.duration_secs, 3630);
        assert_eq!(file.preview, "first line");
        assert!(file.bytes > 0);
        let listen_empty = scan_transcripts(&dir.join("does-not-exist"));
        assert!(listen_empty.is_empty());
    }

    #[test]
    fn source_url_is_resolved_from_the_log_for_hashed_cache_names() {
        let dir = temp_dir("url");
        let cache = write(
            &dir,
            "0123456789abcdef.srt",
            "1\n00:00:01,000 --> 00:00:02,000\nhi\n",
        );
        let mut entry = record(
            1,
            "https://youtube.com/watch?v=abc",
            TranscriptStatus::Completed,
        );
        entry.path = Some(cache.to_string_lossy().to_string());

        assert_eq!(
            source_url_for(&cache, &[entry.clone()]),
            Some("https://youtube.com/watch?v=abc".to_string())
        );
        assert_eq!(source_url_for(&cache, &[]), None);

        // An older record for the same file must not win over the newest.
        let mut older = entry.clone();
        older.started_at = 1;
        older.url = "https://stale".to_string();
        assert_eq!(
            source_url_for(&cache, &[older, entry]),
            Some("https://youtube.com/watch?v=abc".to_string())
        );
    }

    #[test]
    fn query_matches_name_url_and_preview_but_not_unrelated_files() {
        let dir = temp_dir("query");
        let path = write(
            &dir,
            "abc123.srt",
            "1\n00:00:01,000 --> 00:00:02,000\nkonnichiwa sekai\n",
        );
        let file = describe_file(&path);

        assert!(matches_query(&file, "https://youtube.com/watch?v=xyz", ""));
        assert!(matches_query(
            &file,
            "https://youtube.com/watch?v=xyz",
            "YOUTUBE"
        ));
        assert!(matches_query(&file, "", "abc123"));
        assert!(matches_query(&file, "", "sekai"));
        assert!(!matches_query(
            &file,
            "https://youtube.com/watch?v=xyz",
            "twitch"
        ));
    }

    #[test]
    fn search_matches_urls_and_errors_in_the_log() {
        let dir = temp_dir("search");
        let history = TranscriptHistory::open(dir.join(HISTORY_FILE_NAME));
        history.start(record(
            1,
            "https://twitch.tv/foo",
            TranscriptStatus::Running,
        ));
        let key = record_key(1, "https://twitch.tv/foo");
        history.finish(
            key,
            TranscriptStatus::Failed,
            Some("capture failed".to_string()),
            10,
        );

        assert_eq!(history.search("twitch").len(), 1);
        assert_eq!(history.search("CAPTURE").len(), 1);
        assert!(history.search("youtube").is_empty());
        assert_eq!(history.search("").len(), 1);
    }

    #[test]
    fn transcript_dir_comes_from_the_server_config_when_set() {
        let dir = temp_dir("dirs");
        write(
            &dir,
            "player.json",
            r#"{"transcript": {"transcript_dir": "/srv/transcripts"}}"#,
        );
        assert_eq!(
            transcripts_dir_from_config_dir(&dir),
            PathBuf::from("/srv/transcripts")
        );

        // Unset or empty dirs fall back to the worker's own default.
        let bare = temp_dir("dirs-bare");
        assert_eq!(
            transcripts_dir_from_config_dir(&bare),
            bare.join("transcripts")
        );
        let empty = write(
            &dir,
            "empty.json",
            r#"{"transcript": {"transcript_dir": ""}}"#,
        );
        let _ = std::fs::remove_file(dir.join("player.json"));
        std::fs::rename(&empty, dir.join("player.json")).unwrap();
        assert_eq!(
            transcripts_dir_from_config_dir(&dir),
            dir.join("transcripts")
        );
    }
}
