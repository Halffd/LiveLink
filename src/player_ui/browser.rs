//! Native video-library browser for the standalone player.
//!
//! This is the Rust/egui equivalent of SPlayer's file-browser screen: local
//! videos are grouped by folder, can be searched, and sidecar subtitles are
//! associated with their video automatically. Selecting a video returns it to
//! the player, where the existing subtitle-list panel provides the
//! Animebook-style side rail.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver};
use std::time::{SystemTime, UNIX_EPOCH};

use chrono::{Local, TimeZone};
use eframe::egui;

use super::external::{self, ArchiveThread, DiscussionService};
use super::library::{
    media_key, series_key, EpisodeMeta, EpisodeQuery, EpisodeRecord, EpisodeStatus, LibraryStore,
};
use super::tracker::{
    RemoteListEntry, RemoteMedia, RemoteSeriesState, TrackerCredentials, TrackerService,
};

/// Video containers recognized by the library browser.
pub const VIDEO_EXTENSIONS: &[&str] = &[
    "mp4", "m4v", "mkv", "webm", "avi", "mov", "flv", "wmv", "ts", "m2ts", "mpg", "mpeg", "3gp",
];

/// Subtitle formats recognized as sidecars for a video.
pub const SUBTITLE_EXTENSIONS: &[&str] = &["srt", "vtt", "ass", "ssa"];

/// Maximum directory depth scanned below the library root.
const MAX_SCAN_DEPTH: usize = 16;
/// Maximum number of videos retained by one scan.
const MAX_VIDEOS: usize = 20_000;

/// One local video and the subtitle sidecars that belong to it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VideoEntry {
    pub path: PathBuf,
    pub size: u64,
    pub modified: Option<SystemTime>,
    pub subtitles: Vec<PathBuf>,
}

impl VideoEntry {
    /// Title without the container extension.
    pub fn title(&self) -> String {
        self.path
            .file_stem()
            .and_then(|name| name.to_str())
            .filter(|name| !name.is_empty())
            .unwrap_or("Untitled")
            .to_string()
    }

    /// Uppercase container extension, or an empty string for extensionless files.
    pub fn extension(&self) -> String {
        self.path
            .extension()
            .and_then(|ext| ext.to_str())
            .unwrap_or_default()
            .to_ascii_uppercase()
    }

    /// Human-readable file size.
    pub fn size_label(&self) -> String {
        format_size(self.size)
    }

    /// Local date and time of the last modification, when the filesystem has it.
    pub fn modified_label(&self) -> String {
        let Some(modified) = self.modified else {
            return "—".to_string();
        };
        let Ok(delta) = modified.duration_since(UNIX_EPOCH) else {
            return "—".to_string();
        };
        Local
            .timestamp_opt(delta.as_secs() as i64, 0)
            .single()
            .map(|dt| dt.format("%Y-%m-%d %H:%M").to_string())
            .unwrap_or_else(|| "—".to_string())
    }
}

/// What the browser asked the player to do after painting one frame.
#[derive(Debug, Default)]
pub enum BrowserAction {
    #[default]
    None,
    Close,
    Play(VideoEntry),
    OpenPath(PathBuf),
    OpenUrl(String),
}

/// Browser layout: cover-style cards or compact rows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BrowserLayout {
    Grid,
    List,
}

/// Main browser section.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BrowserView {
    Library,
    ContinueWatching,
    History,
    Planned,
    Watched,
    Dropped,
}

impl BrowserView {
    fn label(self) -> &'static str {
        match self {
            Self::Library => "Library",
            Self::ContinueWatching => "Continue",
            Self::History => "History",
            Self::Planned => "Planned",
            Self::Watched => "Watched",
            Self::Dropped => "Dropped",
        }
    }
}

/// Library video plus its persisted tracking record, when present.
#[derive(Debug, Clone)]
struct BrowserItem {
    entry: VideoEntry,
    tracking: Option<EpisodeRecord>,
}

/// Result delivered by a remote tracker worker.
#[derive(Debug)]
enum TrackerEvent {
    Search {
        series: String,
        service: TrackerService,
        results: Vec<RemoteMedia>,
    },
    Push {
        series: String,
        state: Result<RemoteSeriesState, String>,
    },
    Pull {
        service: TrackerService,
        entries: Vec<RemoteListEntry>,
    },
    Error(String),
}

/// Fields editable in manual episode-search dialog.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum EpisodeDialogMode {
    /// Edit title and episode.
    #[default]
    Both,
    /// Edit title while preserving inferred episode.
    TitleOnly,
}

/// Manual episode-search fields.
#[derive(Debug, Clone, Default)]
struct EpisodeDialog {
    title: String,
    episode: String,
    mode: EpisodeDialogMode,
}

/// UI request collected during browser painting.
#[derive(Debug, Clone)]
enum BrowserRequest {
    View(BrowserView),
    Status(PathBuf, String, EpisodeStatus),
    OpenPath(PathBuf),
    OpenUrl(String),
    LocalSearch(String),
    OpenEpisodeDialog,
    TrackerSearch(TrackerService, String),
    TrackerPush(TrackerService, String),
    TrackerPull(TrackerService),
    LinkRemote(TrackerService, String, i64),
    ArchiveSearch(String, Option<u32>),
}

#[derive(Debug)]
struct ScanResult {
    token: u64,
    videos: Vec<VideoEntry>,
    folders: Vec<PathBuf>,
    error: Option<String>,
}

/// State for the native video-library screen.
pub struct VideoBrowser {
    root_dir: PathBuf,
    current_dir: PathBuf,
    root_input: String,
    query: String,
    videos: Vec<VideoEntry>,
    folders: Vec<PathBuf>,
    selected: Option<PathBuf>,
    layout: BrowserLayout,
    view: BrowserView,
    scan_rx: Option<Receiver<ScanResult>>,
    scan_token: u64,
    scan_started: bool,
    scanning: bool,
    error: Option<String>,
    store: LibraryStore,
    credentials: TrackerCredentials,
    tracker_rx: Option<Receiver<TrackerEvent>>,
    tracker_service: Option<TrackerService>,
    tracker_series: String,
    tracker_results: Vec<RemoteMedia>,
    tracker_status: Option<String>,
    tracker_busy: bool,
    archive_rx: Option<Receiver<Result<Vec<ArchiveThread>, String>>>,
    archive_threads: Vec<ArchiveThread>,
    archive_series: String,
    archive_busy: bool,
    episode_dialog: Option<EpisodeDialog>,
}

impl VideoBrowser {
    /// Create a browser rooted at `library_dir`, or at `~/Videos` when that
    /// exists. If neither is available, the current working directory is used.
    pub fn new(library_dir: Option<&Path>) -> Self {
        Self::build(
            resolve_root(library_dir),
            LibraryStore::in_memory(),
            TrackerCredentials::default(),
        )
    }

    /// Create a browser with persistent episode tracking and remote tracker
    /// credentials.
    pub fn with_tracking(
        library_dir: Option<&Path>,
        config_dir: &Path,
        credentials: TrackerCredentials,
    ) -> Self {
        Self::build(
            resolve_root(library_dir),
            LibraryStore::load_or_default(config_dir),
            credentials,
        )
    }

    fn build(root_dir: PathBuf, store: LibraryStore, credentials: TrackerCredentials) -> Self {
        let current_dir = root_dir.clone();
        let root_input = root_dir.to_string_lossy().into_owned();
        let error = store.load_error().map(str::to_string);
        Self {
            root_dir,
            current_dir,
            root_input,
            query: String::new(),
            videos: Vec::new(),
            folders: Vec::new(),
            selected: None,
            layout: BrowserLayout::Grid,
            view: BrowserView::Library,
            scan_rx: None,
            scan_token: 0,
            scan_started: false,
            scanning: false,
            error,
            store,
            credentials,
            tracker_rx: None,
            tracker_service: None,
            tracker_series: String::new(),
            tracker_results: Vec::new(),
            tracker_status: None,
            tracker_busy: false,
            archive_rx: None,
            archive_threads: Vec::new(),
            archive_series: String::new(),
            archive_busy: false,
            episode_dialog: None,
        }
    }

    /// Current library root.
    pub fn root_dir(&self) -> &Path {
        &self.root_dir
    }

    /// Change the library root and scan it from the top.
    pub fn set_root(&mut self, path: &Path) -> Result<(), String> {
        let canonical = fs::canonicalize(path)
            .map_err(|error| format!("cannot open {}: {error}", path.display()))?;
        if !canonical.is_dir() {
            return Err(format!("{} is not a directory", canonical.display()));
        }
        self.root_dir = canonical.clone();
        self.current_dir = canonical.clone();
        self.root_input = canonical.to_string_lossy().into_owned();
        self.selected = None;
        self.start_scan();
        Ok(())
    }

    /// Descend into one of the folders shown by the browser.
    fn open_folder(&mut self, path: &Path) {
        let Ok(canonical) = fs::canonicalize(path) else {
            self.error = Some(format!("cannot open {}", path.display()));
            return;
        };
        if !canonical.starts_with(&self.root_dir) {
            self.error = Some("folder is outside the current library".to_string());
            return;
        }
        self.current_dir = canonical;
        self.selected = None;
        self.start_scan();
    }

    /// Move one directory toward the library root.
    fn go_up(&mut self) {
        if self.current_dir == self.root_dir {
            return;
        }
        let parent = self.current_dir.parent().unwrap_or(&self.root_dir);
        let next = if parent.starts_with(&self.root_dir) {
            parent.to_path_buf()
        } else {
            self.root_dir.clone()
        };
        self.current_dir = next;
        self.selected = None;
        self.start_scan();
    }

    /// Return to the library root.
    fn go_home(&mut self) {
        self.current_dir = self.root_dir.clone();
        self.selected = None;
        self.start_scan();
    }

    /// Start an asynchronous library scan. Older results are ignored by token.
    fn start_scan(&mut self) {
        self.scan_token = self.scan_token.wrapping_add(1);
        let token = self.scan_token;
        let root = self.root_dir.clone();
        let current = self.current_dir.clone();
        let (tx, rx) = mpsc::channel();
        self.scan_rx = Some(rx);
        self.scan_started = true;
        self.scanning = true;
        self.error = None;
        std::thread::spawn(move || {
            let _ = tx.send(scan_library(token, &root, &current));
        });
    }

    /// Apply a completed scan when its worker has delivered it.
    fn drain_scan(&mut self) {
        let Some(rx) = &self.scan_rx else {
            return;
        };
        let result = match rx.try_recv() {
            Ok(result) => result,
            Err(mpsc::TryRecvError::Empty) => return,
            Err(mpsc::TryRecvError::Disconnected) => {
                self.scan_rx = None;
                self.scanning = false;
                self.error = Some("library scan worker stopped unexpectedly".to_string());
                return;
            }
        };
        self.scan_rx = None;
        self.scanning = false;
        if result.token != self.scan_token {
            return;
        }
        self.videos = result.videos;
        self.folders = result.folders;
        self.error = result.error;
        if self.view == BrowserView::Library {
            if let Some(selected) = &self.selected {
                if !self.videos.iter().any(|video| &video.path == selected) {
                    self.selected = None;
                }
            }
        }
    }

    /// Videos visible in the current folder. A non-empty search searches the
    /// whole library and understands `S01E02` and `Episode 2` forms.
    fn visible_videos(&self) -> Vec<VideoEntry> {
        let raw_query = self.query.trim();
        let episode_query = EpisodeQuery::parse(raw_query);
        self.videos
            .iter()
            .filter(|video| {
                if raw_query.is_empty() {
                    video.path.parent() == Some(self.current_dir.as_path())
                } else {
                    let meta = EpisodeMeta::from_path(&video.path);
                    episode_query.matches(&meta)
                        || video
                            .path
                            .to_string_lossy()
                            .to_lowercase()
                            .contains(&raw_query.to_lowercase())
                        || video
                            .title()
                            .to_lowercase()
                            .contains(&raw_query.to_lowercase())
                }
            })
            .cloned()
            .collect()
    }

    /// Items visible in current view, including persisted tracking state.
    fn visible_items(&self) -> Vec<BrowserItem> {
        let items: Vec<BrowserItem> = match self.view {
            BrowserView::Library => self
                .visible_videos()
                .into_iter()
                .map(|entry| {
                    let tracking = self.store.record_for_path(&entry.path).cloned();
                    BrowserItem { entry, tracking }
                })
                .collect(),
            BrowserView::ContinueWatching => self
                .store
                .records()
                .into_iter()
                .filter(EpisodeRecord::is_resumable)
                .map(|record| self.browser_item(record))
                .collect(),
            BrowserView::History => self
                .store
                .records()
                .into_iter()
                .map(|record| self.browser_item(record))
                .collect(),
            BrowserView::Planned => self
                .store
                .records()
                .into_iter()
                .filter(|record| record.status == EpisodeStatus::Planned)
                .map(|record| self.browser_item(record))
                .collect(),
            BrowserView::Watched => self
                .store
                .records()
                .into_iter()
                .filter(|record| record.status == EpisodeStatus::Watched)
                .map(|record| self.browser_item(record))
                .collect(),
            BrowserView::Dropped => self
                .store
                .records()
                .into_iter()
                .filter(|record| record.status == EpisodeStatus::Dropped)
                .map(|record| self.browser_item(record))
                .collect(),
        };
        if self.query.trim().is_empty() {
            return items;
        }
        let query = EpisodeQuery::parse(self.query.trim());
        items
            .into_iter()
            .filter(|item| {
                let meta = EpisodeMeta {
                    series: item
                        .tracking
                        .as_ref()
                        .map(|record| record.series.clone())
                        .unwrap_or_else(|| EpisodeMeta::from_path(&item.entry.path).series),
                    season: item
                        .tracking
                        .as_ref()
                        .and_then(|record| record.season)
                        .or_else(|| EpisodeMeta::from_path(&item.entry.path).season),
                    episode: item
                        .tracking
                        .as_ref()
                        .and_then(|record| record.episode)
                        .or_else(|| EpisodeMeta::from_path(&item.entry.path).episode),
                };
                query.matches(&meta)
                    || item
                        .entry
                        .path
                        .to_string_lossy()
                        .to_lowercase()
                        .contains(&self.query.trim().to_lowercase())
                    || item
                        .entry
                        .title()
                        .to_lowercase()
                        .contains(&self.query.trim().to_lowercase())
            })
            .collect()
    }

    fn browser_item(&self, record: EpisodeRecord) -> BrowserItem {
        let key = media_key(&record.path);
        let entry = self
            .videos
            .iter()
            .find(|video| media_key(&video.path) == key)
            .cloned()
            .unwrap_or_else(|| entry_from_record(&record));
        BrowserItem {
            entry,
            tracking: Some(record),
        }
    }

    /// The currently highlighted video, if any.
    pub fn selected_entry(&self) -> Option<VideoEntry> {
        self.selected_item().map(|item| item.entry)
    }

    fn selected_item(&self) -> Option<BrowserItem> {
        let selected = self.selected.as_ref()?;
        let key = media_key(selected);
        self.visible_items()
            .into_iter()
            .find(|item| media_key(&item.entry.path) == key)
    }

    /// Record playback progress and return saved state.
    pub fn update_progress(
        &mut self,
        path: &Path,
        title: &str,
        position_seconds: f64,
        duration_seconds: f64,
    ) -> Option<EpisodeRecord> {
        if !path.is_file() {
            return None;
        }
        let record = self
            .store
            .upsert_progress(path, title, position_seconds, duration_seconds);
        if let Err(error) = self.store.save() {
            tracing::warn!(error = %error, "failed to save library progress");
        }
        Some(record)
    }

    /// Mark a local episode watched.
    pub fn mark_watched(
        &mut self,
        path: &Path,
        title: &str,
        duration_seconds: f64,
    ) -> Option<EpisodeRecord> {
        if !path.is_file() {
            return None;
        }
        let record = self.store.mark_watched(path, title, duration_seconds);
        if let Err(error) = self.store.save() {
            tracing::warn!(error = %error, "failed to save watched state");
        }
        Some(record)
    }

    /// Stored resume position for a local media path.
    pub fn resume_position(&self, path: &Path) -> Option<f64> {
        self.store
            .record_for_path(path)
            .filter(|record| record.is_resumable())
            .map(|record| record.position_seconds)
    }

    /// Set explicit episode status.
    pub fn set_status(&mut self, path: &Path, title: &str, status: EpisodeStatus) {
        self.store.set_status(path, title, status);
        if let Err(error) = self.store.save() {
            tracing::warn!(error = %error, "failed to save episode status");
        }
    }

    /// Replace remote tracker credentials after settings change.
    pub fn set_tracker_credentials(&mut self, credentials: TrackerCredentials) {
        self.credentials = credentials;
    }

    /// Currently selected local media path.
    pub fn selected_path(&self) -> Option<&Path> {
        self.selected.as_deref()
    }

    /// Open empty manual episode search.
    pub fn open_empty_episode_dialog(&mut self) {
        self.episode_dialog = Some(EpisodeDialog::default());
    }

    /// Infer series title and episode for a local video.
    pub fn inferred_episode(&self, path: &Path) -> Option<(String, Option<u32>)> {
        let meta = EpisodeMeta::from_path(path);
        let record = self.store.record_for_path(path);
        let series = record
            .as_ref()
            .map(|record| record.series.clone())
            .filter(|series| !series.trim().is_empty())
            .unwrap_or(meta.series);
        let episode = record
            .as_ref()
            .and_then(|record| record.episode)
            .or(meta.episode);
        if series.trim().is_empty() && episode.is_none() {
            None
        } else {
            Some((series, episode))
        }
    }

    /// Open manual episode search for a local video.
    pub fn open_episode_dialog(&mut self, path: &Path, mode: EpisodeDialogMode) {
        let (title, episode) = self.inferred_episode(path).unwrap_or_default();
        self.episode_dialog = Some(EpisodeDialog {
            title,
            episode: episode
                .map(|episode| episode.to_string())
                .unwrap_or_default(),
            mode,
        });
    }

    fn drain_tracker(&mut self) {
        let Some(rx) = self.tracker_rx.take() else {
            return;
        };
        let mut disconnected = false;
        let mut received = false;
        loop {
            match rx.try_recv() {
                Ok(event) => {
                    received = true;
                    self.apply_tracker_event(event);
                }
                Err(mpsc::TryRecvError::Empty) => break,
                Err(mpsc::TryRecvError::Disconnected) => {
                    disconnected = true;
                    break;
                }
            }
        }
        if disconnected && !received {
            self.tracker_busy = false;
            self.tracker_status = Some("Tracker worker stopped unexpectedly".to_string());
        } else if !disconnected {
            self.tracker_rx = Some(rx);
        }
    }

    fn apply_tracker_event(&mut self, event: TrackerEvent) {
        self.tracker_busy = false;
        match event {
            TrackerEvent::Search {
                series,
                service,
                results,
            } => {
                self.tracker_service = Some(service);
                self.tracker_series = series;
                self.tracker_results = results;
                self.tracker_status = Some(format!(
                    "{} returned {} title(s)",
                    service.label(),
                    self.tracker_results.len()
                ));
            }
            TrackerEvent::Push { series, state } => match state {
                Ok(state) => {
                    let (anilist_state, mal_state) = match state.service {
                        TrackerService::AniList => (Some((state.progress, state.status)), None),
                        TrackerService::MyAnimeList => (None, Some((state.progress, state.status))),
                    };
                    self.store
                        .set_remote_state(&series, anilist_state, mal_state);
                    if let Err(error) = self.store.save() {
                        tracing::warn!(error = %error, "failed to save pushed tracker state");
                    }
                    self.tracker_status = Some(format!(
                        "Synced {} · {} · {} episode(s)",
                        state.service.label(),
                        state.title,
                        state.progress
                    ));
                }
                Err(error) => {
                    self.tracker_status = Some(error);
                }
            },
            TrackerEvent::Pull { service, entries } => {
                let mut changed = 0;
                for (series, links) in self.store.remote_links() {
                    let media_id = match service {
                        TrackerService::AniList => links.anilist_id,
                        TrackerService::MyAnimeList => links.mal_id,
                    };
                    let Some(media_id) = media_id else {
                        continue;
                    };
                    if let Some(remote) = entries.iter().find(|entry| entry.media_id == media_id) {
                        changed +=
                            self.store
                                .apply_remote_series(&series, remote.progress, remote.status);
                        let (anilist_state, mal_state) = match service {
                            TrackerService::AniList => {
                                (Some((remote.progress, remote.status)), None)
                            }
                            TrackerService::MyAnimeList => {
                                (None, Some((remote.progress, remote.status)))
                            }
                        };
                        self.store
                            .set_remote_state(&series, anilist_state, mal_state);
                    }
                }
                if let Err(error) = self.store.save() {
                    tracing::warn!(error = %error, "failed to save pulled tracker state");
                }
                self.tracker_status = Some(format!(
                    "Pulled {} entries from {} · {changed} local episode(s) updated",
                    entries.len(),
                    service.label()
                ));
            }
            TrackerEvent::Error(error) => {
                self.tracker_status = Some(error);
            }
        }
    }

    fn start_tracker_search(&mut self, service: TrackerService, series: &str) {
        if self.tracker_busy {
            return;
        }
        if series.trim().is_empty() {
            self.tracker_status = Some("Cannot search tracker without a series title".to_string());
            return;
        }
        let credentials = self.credentials.clone();
        let series = series.trim().to_string();
        let (tx, rx) = mpsc::channel();
        self.tracker_rx = Some(rx);
        self.tracker_busy = true;
        self.tracker_status = Some(format!("Searching {}…", service.label()));
        std::thread::spawn(move || {
            let event = match service {
                TrackerService::AniList => {
                    match super::tracker::search_anilist(&series, &credentials) {
                        Ok(results) => TrackerEvent::Search {
                            series,
                            service,
                            results,
                        },
                        Err(error) => TrackerEvent::Error(error),
                    }
                }
                TrackerService::MyAnimeList => {
                    match super::tracker::search_mal(&series, &credentials) {
                        Ok(results) => TrackerEvent::Search {
                            series,
                            service,
                            results,
                        },
                        Err(error) => TrackerEvent::Error(error),
                    }
                }
            };
            let _ = tx.send(event);
        });
    }

    fn start_tracker_push(&mut self, service: TrackerService, series: &str) {
        if self.tracker_busy {
            return;
        }
        let links = self.store.remote_ids(series);
        let media_id = match service {
            TrackerService::AniList => links.anilist_id,
            TrackerService::MyAnimeList => links.mal_id,
        };
        let Some(media_id) = media_id else {
            self.tracker_status = Some(format!(
                "Link this series to {} before syncing",
                service.label()
            ));
            return;
        };
        let credentials = self.credentials.clone();
        let series_name = series.to_string();
        let mut summary = self.store.series_progress(series);
        let (remote_progress, remote_status) = match service {
            TrackerService::AniList => (links.anilist_progress, links.anilist_status),
            TrackerService::MyAnimeList => (links.mal_progress, links.mal_status),
        };
        if let Some(remote_progress) = remote_progress {
            summary.watched_episodes = summary.watched_episodes.max(remote_progress);
            if remote_progress > summary.total_episodes {
                if let Some(remote_status) = remote_status {
                    summary.status = remote_status;
                }
            }
        }
        let (tx, rx) = mpsc::channel();
        self.tracker_rx = Some(rx);
        self.tracker_busy = true;
        self.tracker_status = Some(format!("Syncing {}…", service.label()));
        std::thread::spawn(move || {
            let event = match super::tracker::push_series(
                service,
                media_id,
                &series_name,
                &summary,
                &credentials,
            ) {
                Ok(state) => TrackerEvent::Push {
                    series: series_name.clone(),
                    state: Ok(state),
                },
                Err(error) => TrackerEvent::Push {
                    series: series_name.clone(),
                    state: Err(error),
                },
            };
            let _ = tx.send(event);
        });
    }

    fn start_tracker_pull(&mut self, service: TrackerService) {
        if self.tracker_busy {
            return;
        }
        let credentials = self.credentials.clone();
        let (tx, rx) = mpsc::channel();
        self.tracker_rx = Some(rx);
        self.tracker_busy = true;
        self.tracker_status = Some(format!("Pulling {}…", service.label()));
        std::thread::spawn(move || {
            let event = match service {
                TrackerService::AniList => match super::tracker::pull_anilist(&credentials) {
                    Ok(entries) => TrackerEvent::Pull { service, entries },
                    Err(error) => TrackerEvent::Error(error),
                },
                TrackerService::MyAnimeList => match super::tracker::pull_mal(&credentials) {
                    Ok(entries) => TrackerEvent::Pull { service, entries },
                    Err(error) => TrackerEvent::Error(error),
                },
            };
            let _ = tx.send(event);
        });
    }

    fn link_remote(&mut self, service: TrackerService, series: &str, media_id: i64) {
        let existing = self.store.remote_ids(series);
        match service {
            TrackerService::AniList => {
                self.store
                    .link_remote(series, Some(media_id), existing.mal_id)
            }
            TrackerService::MyAnimeList => {
                self.store
                    .link_remote(series, existing.anilist_id, Some(media_id))
            }
        }
        if let Err(error) = self.store.save() {
            tracing::warn!(error = %error, "failed to save remote tracker link");
        }
        self.tracker_status = Some(format!("Linked {} · #{media_id}", service.label()));
    }

    fn start_archive_search(&mut self, series: &str, episode: Option<u32>) {
        if self.archive_busy {
            return;
        }
        let series = series.trim().to_string();
        if series.is_empty() {
            self.tracker_status = Some("Enter a series title before searching archive".to_string());
            return;
        }
        let (tx, rx) = mpsc::channel();
        self.archive_rx = Some(rx);
        self.archive_busy = true;
        self.archive_threads.clear();
        self.archive_series = series.clone();
        std::thread::spawn(move || {
            let _ = tx.send(external::search_desuarchive(&series, episode));
        });
    }

    fn drain_archive(&mut self) {
        let Some(rx) = self.archive_rx.take() else {
            return;
        };
        match rx.try_recv() {
            Ok(Ok(threads)) => {
                self.archive_busy = false;
                self.archive_threads = threads;
                self.tracker_status = Some(format!(
                    "Archive returned {} thread(s)",
                    self.archive_threads.len()
                ));
            }
            Ok(Err(error)) => {
                self.archive_busy = false;
                self.tracker_status = Some(error);
            }
            Err(mpsc::TryRecvError::Empty) => {
                self.archive_rx = Some(rx);
            }
            Err(mpsc::TryRecvError::Disconnected) => {
                self.archive_busy = false;
                self.tracker_status = Some("Archive worker stopped unexpectedly".to_string());
            }
        }
    }

    /// Paint the complete browser screen and return the requested action.
    pub fn show(&mut self, ctx: &egui::Context) -> BrowserAction {
        self.drain_scan();
        self.drain_tracker();
        self.drain_archive();
        if !self.scan_started {
            // Do not walk the filesystem in windows that never open the
            // library. The first shown frame starts the background scan.
            self.start_scan();
        }

        let typing = ctx.wants_keyboard_input();
        if !typing && ctx.input(|input| input.key_pressed(egui::Key::Escape)) {
            return BrowserAction::Close;
        }
        if !typing && ctx.input(|input| input.key_pressed(egui::Key::Enter)) {
            if let Some(entry) = self.selected_entry() {
                if entry.path.is_file() {
                    return BrowserAction::Play(entry);
                }
            }
        }

        let mut action = BrowserAction::None;
        let mut set_root = None;
        let mut open_folder = None;
        let mut go_up = false;
        let mut go_home = false;
        let mut refresh = false;
        let mut toggle_layout = false;
        let mut selected = None;
        let mut play = None;
        let mut requests = Vec::new();

        egui::TopBottomPanel::top("video_browser_header")
            .resizable(false)
            .frame(
                egui::Frame::default()
                    .fill(ctx.style().visuals.panel_fill)
                    .inner_margin(egui::Margin::symmetric(14.0, 10.0)),
            )
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    ui.heading("🎬 Video library");
                    ui.label(egui::RichText::new(format!("{} videos", self.videos.len())).weak());
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui.button("✕ Close").clicked() {
                            action = BrowserAction::Close;
                        }
                    });
                });

                ui.horizontal_wrapped(|ui| {
                    for view in [
                        BrowserView::Library,
                        BrowserView::ContinueWatching,
                        BrowserView::History,
                        BrowserView::Planned,
                        BrowserView::Watched,
                        BrowserView::Dropped,
                    ] {
                        if ui
                            .selectable_label(self.view == view, view.label())
                            .clicked()
                        {
                            requests.push(BrowserRequest::View(view));
                        }
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui.button("Pull AniList").clicked() {
                            requests.push(BrowserRequest::TrackerPull(TrackerService::AniList));
                        }
                        if ui.button("Pull MAL").clicked() {
                            requests.push(BrowserRequest::TrackerPull(TrackerService::MyAnimeList));
                        }
                    });
                });

                ui.horizontal(|ui| {
                    ui.label("🔎");
                    ui.add(
                        egui::TextEdit::singleline(&mut self.query)
                            .hint_text("Search title, S01E02, or Episode 2…")
                            .desired_width(280.0),
                    );
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui.button("↻ Refresh").clicked() {
                            refresh = true;
                        }
                        if ui
                            .button(match self.layout {
                                BrowserLayout::Grid => "☷ List",
                                BrowserLayout::List => "▦ Grid",
                            })
                            .clicked()
                        {
                            toggle_layout = true;
                        }
                        if ui.button("⌂ Library").clicked() {
                            go_home = true;
                        }
                        if ui.button("↑ Up").clicked() {
                            go_up = true;
                        }
                    });
                });

                if let Some(status) = &self.tracker_status {
                    ui.label(egui::RichText::new(status).weak().size(11.0));
                }

                ui.horizontal(|ui| {
                    ui.label("Root:");
                    let root_edit = ui.add(
                        egui::TextEdit::singleline(&mut self.root_input)
                            .hint_text("/path/to/videos")
                            .desired_width(560.0),
                    );
                    if root_edit.lost_focus()
                        && ui.input(|input| input.key_pressed(egui::Key::Enter))
                    {
                        set_root = Some(PathBuf::from(self.root_input.trim()));
                    }
                    if ui.button("Set root").clicked() {
                        set_root = Some(PathBuf::from(self.root_input.trim()));
                    }
                    ui.label(
                        egui::RichText::new(format!("Current: {}", self.current_dir.display()))
                            .weak(),
                    );
                });
            });

        egui::SidePanel::left("video_browser_folders")
            .resizable(true)
            .default_width(220.0)
            .show(ctx, |ui| {
                ui.strong("Folders");
                ui.separator();
                if ui
                    .selectable_label(self.current_dir == self.root_dir, "⌂ Library root")
                    .clicked()
                {
                    go_home = true;
                }
                if ui
                    .selectable_label(self.current_dir != self.root_dir, "↑ Parent folder")
                    .clicked()
                {
                    go_up = true;
                }
                ui.separator();
                egui::ScrollArea::vertical()
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        for folder in self.folders.clone() {
                            let name = folder
                                .file_name()
                                .and_then(|name| name.to_str())
                                .unwrap_or("folder");
                            if ui
                                .selectable_label(self.current_dir == folder, format!("📁 {name}"))
                                .clicked()
                            {
                                open_folder = Some(folder);
                            }
                        }
                        if self.folders.is_empty() && !self.scanning {
                            ui.weak("no subfolders");
                        }
                    });
            });

        let selected_item = self.selected_item();
        egui::SidePanel::right("video_browser_details")
            .resizable(true)
            .default_width(320.0)
            .show(ctx, |ui| {
                ui.strong("Details");
                ui.separator();
                if let Some(item) = selected_item.as_ref() {
                    let video = &item.entry;
                    let meta = EpisodeMeta::from_path(&video.path);
                    let series = item
                        .tracking
                        .as_ref()
                        .map(|record| record.series.clone())
                        .filter(|series| !series.is_empty())
                        .unwrap_or_else(|| meta.series.clone());
                    let episode = item
                        .tracking
                        .as_ref()
                        .and_then(|record| record.episode)
                        .or(meta.episode);
                    ui.label(egui::RichText::new(video.title()).strong());
                    if !series.is_empty() {
                        detail_row(ui, "Series", &series);
                    }
                    if let Some(episode) = episode {
                        detail_row(ui, "Episode", &episode.to_string());
                    }
                    ui.separator();
                    let file_name = video
                        .path
                        .file_name()
                        .map(|name| name.to_string_lossy().into_owned())
                        .unwrap_or_default();
                    detail_row(ui, "File", &file_name);
                    detail_row(ui, "Type", &video.extension());
                    detail_row(ui, "Size", &video.size_label());
                    detail_row(ui, "Modified", &video.modified_label());
                    detail_row(
                        ui,
                        "Subtitles",
                        &format!("{} available", video.subtitles.len()),
                    );
                    if let Some(record) = item.tracking.as_ref() {
                        ui.separator();
                        detail_row(ui, "Status", record.status.label());
                        ui.add(
                            egui::ProgressBar::new(record.progress_percent() / 100.0)
                                .desired_width(220.0),
                        );
                        ui.label(
                            egui::RichText::new(format!(
                                "{} / {}",
                                format_time(record.position_seconds),
                                format_time(record.duration_seconds)
                            ))
                            .weak(),
                        );
                    }
                    ui.separator();
                    ui.horizontal_wrapped(|ui| {
                        for status in [
                            EpisodeStatus::Planned,
                            EpisodeStatus::Watching,
                            EpisodeStatus::Watched,
                            EpisodeStatus::Dropped,
                        ] {
                            if ui.button(status.label()).clicked() {
                                requests.push(BrowserRequest::Status(
                                    video.path.clone(),
                                    video.title(),
                                    status,
                                ));
                            }
                        }
                    });
                    ui.separator();
                    let button = egui::Button::new("▶ Play selected video")
                        .min_size(egui::vec2(220.0, 38.0));
                    if ui.add_enabled(video.path.is_file(), button).clicked() {
                        play = Some(video.clone());
                    }
                    if !video.path.is_file() {
                        ui.weak("file is no longer available");
                    }
                    ui.horizontal_wrapped(|ui| {
                        if ui.button("Open folder").clicked() {
                            if let Some(parent) = video.path.parent() {
                                requests.push(BrowserRequest::OpenPath(parent.to_path_buf()));
                            }
                        }
                        if ui.button("Search episode").clicked() {
                            let query = match (meta.season, episode) {
                                (Some(season), Some(episode)) => {
                                    format!("{series} S{season:02}E{episode:02}")
                                }
                                (_, Some(episode)) => format!("{series} Episode {episode}"),
                                _ => series.clone(),
                            };
                            requests.push(BrowserRequest::LocalSearch(query));
                        }
                        if ui.button("Episode search…").clicked() {
                            requests.push(BrowserRequest::OpenEpisodeDialog);
                        }
                    });
                    ui.separator();
                    ui.label(egui::RichText::new("Discussion search").strong());
                    ui.horizontal_wrapped(|ui| {
                        for service in [
                            DiscussionService::Reddit,
                            DiscussionService::Twitter,
                            DiscussionService::FourChanArchive,
                            DiscussionService::Desuarchive,
                        ] {
                            if ui.button(service.label()).clicked() {
                                requests.push(BrowserRequest::OpenUrl(external::discussion_url(
                                    service, &series, episode,
                                )));
                            }
                        }
                    });
                    if ui.button("Find 4chan threads").clicked() {
                        requests.push(BrowserRequest::ArchiveSearch(series.clone(), episode));
                    }
                    if self.archive_busy {
                        ui.horizontal(|ui| {
                            ui.spinner();
                            ui.label("Searching archive…");
                        });
                    }
                    if self.archive_series == series {
                        for thread in &self.archive_threads {
                            if ui
                                .button(egui::RichText::new(format!(
                                    "#{} {}",
                                    thread.thread_number, thread.title
                                )))
                                .clicked()
                            {
                                requests.push(BrowserRequest::OpenUrl(thread.url()));
                            }
                        }
                    }
                    ui.separator();
                    ui.label(egui::RichText::new("Remote trackers").strong());
                    let links = self.store.remote_ids(&series);
                    detail_row(
                        ui,
                        "AniList",
                        &links
                            .anilist_id
                            .map(|id| id.to_string())
                            .unwrap_or_else(|| "not linked".to_string()),
                    );
                    detail_row(
                        ui,
                        "MAL",
                        &links
                            .mal_id
                            .map(|id| id.to_string())
                            .unwrap_or_else(|| "not linked".to_string()),
                    );
                    ui.horizontal_wrapped(|ui| {
                        if ui.button("Search AniList").clicked() {
                            requests.push(BrowserRequest::TrackerSearch(
                                TrackerService::AniList,
                                series.clone(),
                            ));
                        }
                        if ui.button("Search MAL").clicked() {
                            requests.push(BrowserRequest::TrackerSearch(
                                TrackerService::MyAnimeList,
                                series.clone(),
                            ));
                        }
                    });
                    ui.horizontal_wrapped(|ui| {
                        if ui.button("Sync AniList").clicked() {
                            requests.push(BrowserRequest::TrackerPush(
                                TrackerService::AniList,
                                series.clone(),
                            ));
                        }
                        if ui.button("Sync MAL").clicked() {
                            requests.push(BrowserRequest::TrackerPush(
                                TrackerService::MyAnimeList,
                                series.clone(),
                            ));
                        }
                    });
                    if self.tracker_busy {
                        ui.horizontal(|ui| {
                            ui.spinner();
                            ui.label("Tracker request running…");
                        });
                    }
                    if let Some(status) = &self.tracker_status {
                        ui.label(egui::RichText::new(status).weak());
                    }
                    if self.tracker_series == series {
                        for remote in &self.tracker_results {
                            if ui
                                .button(format!("{} · #{}", remote.title, remote.media_id))
                                .clicked()
                            {
                                requests.push(BrowserRequest::LinkRemote(
                                    remote.service,
                                    series.clone(),
                                    remote.media_id,
                                ));
                            }
                        }
                    }
                    ui.separator();
                    ui.label(egui::RichText::new("Sidecar subtitles").strong());
                    if video.subtitles.is_empty() {
                        ui.weak("none found next to this video");
                    } else {
                        for subtitle in &video.subtitles {
                            let subtitle_name = subtitle
                                .file_name()
                                .map(|name| name.to_string_lossy().into_owned())
                                .unwrap_or_default();
                            ui.label(egui::RichText::new(subtitle_name).weak());
                        }
                    }
                } else {
                    ui.weak("select a video to see its details");
                }
            });

        egui::CentralPanel::default()
            .frame(egui::Frame::default().fill(ctx.style().visuals.extreme_bg_color))
            .show(ctx, |ui| {
                if self.scanning {
                    ui.horizontal(|ui| {
                        ui.spinner();
                        ui.label("Scanning library…");
                    });
                    ui.separator();
                }
                if let Some(error) = &self.error {
                    ui.colored_label(ui.visuals().error_fg_color, error);
                    ui.separator();
                }

                let videos = self.visible_items();
                if videos.is_empty() {
                    ui.centered_and_justified(|ui| {
                        ui.vertical_centered(|ui| {
                            ui.label("🎞");
                            ui.label(if self.query.trim().is_empty() {
                                match self.view {
                                    BrowserView::Library => "No videos in this folder",
                                    BrowserView::ContinueWatching => "No resumable episodes",
                                    BrowserView::History => "No episode history",
                                    BrowserView::Planned => "No planned episodes",
                                    BrowserView::Watched => "No watched episodes",
                                    BrowserView::Dropped => "No dropped episodes",
                                }
                            } else {
                                "No videos match your search"
                            });
                            if self.view == BrowserView::Library {
                                ui.weak(self.current_dir.to_string_lossy().into_owned());
                            }
                        });
                    });
                    return;
                }

                match self.layout {
                    BrowserLayout::Grid => {
                        paint_grid(ui, &videos, &mut selected, &mut play);
                    }
                    BrowserLayout::List => {
                        paint_list(ui, &videos, &mut selected, &mut play);
                    }
                }
            });

        if let Some(mut dialog) = self.episode_dialog.clone() {
            let mut close = false;
            egui::Window::new("Episode search")
                .collapsible(false)
                .resizable(false)
                .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
                .show(ctx, |ui| {
                    ui.horizontal(|ui| {
                        ui.label("Anime title:");
                        ui.text_edit_singleline(&mut dialog.title);
                    });
                    ui.horizontal(|ui| {
                        ui.label(if dialog.mode == EpisodeDialogMode::TitleOnly {
                            "Episode (preserved):"
                        } else {
                            "Episode:"
                        });
                        ui.add_enabled(
                            dialog.mode == EpisodeDialogMode::Both,
                            egui::TextEdit::singleline(&mut dialog.episode),
                        );
                    });
                    let episode = dialog.episode.trim().parse::<u32>().ok();
                    let title = dialog.title.trim();
                    ui.horizontal_wrapped(|ui| {
                        if ui.button("Search library").clicked() {
                            let query = match episode {
                                Some(episode) if !title.is_empty() => {
                                    format!("{title} Episode {episode}")
                                }
                                Some(episode) => format!("Episode {episode}"),
                                None => title.to_string(),
                            };
                            requests.push(BrowserRequest::LocalSearch(query));
                            close = true;
                        }
                        if ui.button("Reddit").clicked() {
                            requests.push(BrowserRequest::OpenUrl(external::discussion_url(
                                DiscussionService::Reddit,
                                title,
                                episode,
                            )));
                        }
                        if ui.button("X / Twitter").clicked() {
                            requests.push(BrowserRequest::OpenUrl(external::discussion_url(
                                DiscussionService::Twitter,
                                title,
                                episode,
                            )));
                        }
                        if ui.button("4chan archive").clicked() {
                            requests.push(BrowserRequest::OpenUrl(external::discussion_url(
                                DiscussionService::FourChanArchive,
                                title,
                                episode,
                            )));
                        }
                        if ui.button("Desuarchive").clicked() {
                            requests.push(BrowserRequest::OpenUrl(external::discussion_url(
                                DiscussionService::Desuarchive,
                                title,
                                episode,
                            )));
                        }
                    });
                    if ui.button("Find 4chan threads").clicked() {
                        requests.push(BrowserRequest::ArchiveSearch(title.to_string(), episode));
                        close = true;
                    }
                    if ui.button("Cancel").clicked() {
                        close = true;
                    }
                });
            if close {
                self.episode_dialog = None;
            } else {
                self.episode_dialog = Some(dialog);
            }
        }

        if let Some(path) = set_root {
            if let Err(error) = self.set_root(&path) {
                self.error = Some(error);
            }
        }
        if let Some(path) = open_folder {
            self.open_folder(&path);
        }
        if go_up {
            self.go_up();
        }
        if go_home {
            self.go_home();
        }
        if refresh {
            self.start_scan();
        }
        if toggle_layout {
            self.layout = match self.layout {
                BrowserLayout::Grid => BrowserLayout::List,
                BrowserLayout::List => BrowserLayout::Grid,
            };
        }
        if let Some(path) = selected {
            self.selected = Some(path);
        }
        for request in requests {
            match request {
                BrowserRequest::View(view) => {
                    self.view = view;
                    self.selected = None;
                }
                BrowserRequest::Status(path, title, status) => {
                    self.set_status(&path, &title, status);
                }
                BrowserRequest::OpenPath(path) => {
                    action = BrowserAction::OpenPath(path);
                }
                BrowserRequest::OpenUrl(url) => {
                    action = BrowserAction::OpenUrl(url);
                }
                BrowserRequest::LocalSearch(query) => {
                    self.query = query;
                    self.view = BrowserView::Library;
                    self.selected = None;
                }
                BrowserRequest::OpenEpisodeDialog => {
                    if let Some(path) = self.selected.clone() {
                        self.open_episode_dialog(&path, EpisodeDialogMode::Both);
                    }
                }
                BrowserRequest::TrackerSearch(service, series) => {
                    self.start_tracker_search(service, &series);
                }
                BrowserRequest::TrackerPush(service, series) => {
                    self.start_tracker_push(service, &series);
                }
                BrowserRequest::TrackerPull(service) => {
                    self.start_tracker_pull(service);
                }
                BrowserRequest::LinkRemote(service, series, media_id) => {
                    self.link_remote(service, &series, media_id);
                }
                BrowserRequest::ArchiveSearch(series, episode) => {
                    self.start_archive_search(&series, episode);
                }
            }
        }
        if let Some(video) = play {
            return BrowserAction::Play(video);
        }
        action
    }
}

fn detail_row(ui: &mut egui::Ui, label: &str, value: &str) {
    ui.horizontal(|ui| {
        ui.strong(format!("{label}:"));
        ui.label(egui::RichText::new(value).weak());
    });
}

fn paint_grid(
    ui: &mut egui::Ui,
    videos: &[BrowserItem],
    selected: &mut Option<PathBuf>,
    play: &mut Option<VideoEntry>,
) {
    const CARD_WIDTH: f32 = 220.0;
    const CARD_HEIGHT: f32 = 172.0;
    const GAP: f32 = 12.0;

    let columns = ((ui.available_width() + GAP) / (CARD_WIDTH + GAP))
        .floor()
        .max(1.0) as usize;
    for row in videos.chunks(columns) {
        ui.horizontal(|ui| {
            for item in row {
                let video = &item.entry;
                let is_selected = selected.as_ref() == Some(&video.path);
                let mut card = egui::Frame::group(ui.style())
                    .fill(ui.visuals().extreme_bg_color)
                    .inner_margin(egui::Margin::same(10.0));
                if is_selected {
                    card = card
                        .fill(ui.visuals().hyperlink_color.gamma_multiply(0.16))
                        .stroke(egui::Stroke::new(2.0_f32, ui.visuals().hyperlink_color));
                }
                let frame = card.show(ui, |ui| {
                    ui.set_min_size(egui::vec2(CARD_WIDTH - 20.0, CARD_HEIGHT - 20.0));
                    egui::Frame::none()
                        .fill(ui.visuals().panel_fill)
                        .rounding(8.0)
                        .show(ui, |ui| {
                            ui.set_min_height(92.0);
                            ui.centered_and_justified(|ui| {
                                ui.label(
                                    egui::RichText::new("▶")
                                        .size(34.0)
                                        .color(ui.visuals().hyperlink_color),
                                );
                            });
                        });
                    ui.add_space(4.0);
                    ui.label(
                        egui::RichText::new(ellipsize(&video.title(), 28))
                            .strong()
                            .size(13.0),
                    );
                    let mut metadata = format!("{} · {}", video.extension(), video.size_label());
                    if !video.subtitles.is_empty() {
                        metadata.push_str(&format!(" · {} subs", video.subtitles.len()));
                    }
                    if let Some(record) = item.tracking.as_ref() {
                        metadata.push_str(&format!(
                            " · {} · {:.0}%",
                            record.status.label(),
                            record.progress_percent()
                        ));
                    }
                    ui.label(egui::RichText::new(metadata).weak().size(11.0));
                });
                let response = ui
                    .interact(
                        frame.response.rect,
                        egui::Id::new(("video_card", &video.path)),
                        egui::Sense::click(),
                    )
                    .on_hover_text("Click to select · double-click to play");
                if response.clicked() {
                    *selected = Some(video.path.clone());
                }
                if response.double_clicked() && video.path.is_file() {
                    *play = Some(video.clone());
                }
            }
        });
        ui.add_space(GAP);
    }
}

fn paint_list(
    ui: &mut egui::Ui,
    videos: &[BrowserItem],
    selected: &mut Option<PathBuf>,
    play: &mut Option<VideoEntry>,
) {
    for item in videos {
        let video = &item.entry;
        let is_selected = selected.as_ref() == Some(&video.path);
        let mut card = egui::Frame::group(ui.style())
            .fill(ui.visuals().extreme_bg_color)
            .inner_margin(egui::Margin::symmetric(12.0, 9.0));
        if is_selected {
            card = card
                .fill(ui.visuals().hyperlink_color.gamma_multiply(0.16))
                .stroke(egui::Stroke::new(2.0_f32, ui.visuals().hyperlink_color));
        }
        let frame = card.show(ui, |ui| {
            ui.horizontal(|ui| {
                egui::Frame::none()
                    .fill(ui.visuals().panel_fill)
                    .rounding(5.0)
                    .show(ui, |ui| {
                        ui.set_min_size(egui::vec2(72.0, 44.0));
                        ui.centered_and_justified(|ui| {
                            ui.label(
                                egui::RichText::new("▶")
                                    .size(18.0)
                                    .color(ui.visuals().hyperlink_color),
                            );
                        });
                    });
                ui.vertical(|ui| {
                    ui.label(egui::RichText::new(ellipsize(&video.title(), 64)).strong());
                    let mut metadata = format!(
                        "{} · {} · {}",
                        video.extension(),
                        video.size_label(),
                        video.modified_label()
                    );
                    if !video.subtitles.is_empty() {
                        metadata.push_str(&format!(" · {} subtitles", video.subtitles.len()));
                    }
                    if let Some(record) = item.tracking.as_ref() {
                        metadata.push_str(&format!(
                            " · {} · {:.0}%",
                            record.status.label(),
                            record.progress_percent()
                        ));
                    }
                    ui.label(egui::RichText::new(metadata).weak().size(11.0));
                });
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.label("›");
                });
            });
        });
        let response = ui
            .interact(
                frame.response.rect,
                egui::Id::new(("video_row", &video.path)),
                egui::Sense::click(),
            )
            .on_hover_text("Click to select · double-click to play");
        if response.clicked() {
            *selected = Some(video.path.clone());
        }
        if response.double_clicked() {
            *play = Some(video.clone());
        }
        ui.add_space(4.0);
    }
}

fn entry_from_record(record: &EpisodeRecord) -> VideoEntry {
    let metadata = fs::metadata(&record.path).ok();
    VideoEntry {
        path: record.path.clone(),
        size: metadata
            .as_ref()
            .map(|metadata| metadata.len())
            .unwrap_or(0),
        modified: metadata.and_then(|metadata| metadata.modified().ok()),
        subtitles: Vec::new(),
    }
}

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

fn ellipsize(text: &str, max_chars: usize) -> String {
    let count = text.chars().count();
    if count <= max_chars {
        return text.to_string();
    }
    let keep = max_chars.saturating_sub(3);
    let mut result: String = text.chars().take(keep).collect();
    result.push_str("...");
    result
}

/// Choose the initial library root.
fn resolve_root(library_dir: Option<&Path>) -> PathBuf {
    if let Some(path) = library_dir {
        let absolute = if path.is_absolute() {
            path.to_path_buf()
        } else {
            std::env::current_dir()
                .unwrap_or_else(|_| PathBuf::from("."))
                .join(path)
        };
        return fs::canonicalize(&absolute).unwrap_or(absolute);
    }

    if let Some(home) = std::env::var_os("HOME") {
        let videos = PathBuf::from(home).join("Videos");
        if videos.is_dir() {
            return videos;
        }
    }
    std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
}

/// Scan a library tree and return its videos plus the immediate folders of the
/// currently displayed directory.
fn scan_library(token: u64, root: &Path, current: &Path) -> ScanResult {
    let mut videos = Vec::new();
    let mut stack = vec![(root.to_path_buf(), 0usize)];
    let mut error = None;

    while let Some((directory, depth)) = stack.pop() {
        let Ok(entries) = fs::read_dir(&directory) else {
            if directory == root {
                error = Some(format!("cannot read {}", directory.display()));
            }
            continue;
        };

        let mut local_videos = Vec::new();
        let mut local_subtitles = Vec::new();
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            if file_type.is_dir() {
                if depth < MAX_SCAN_DEPTH {
                    stack.push((path, depth + 1));
                }
                continue;
            }
            if !file_type.is_file() {
                continue;
            }
            let Some(extension) = path.extension().and_then(|ext| ext.to_str()) else {
                continue;
            };
            let extension = extension.to_ascii_lowercase();
            if SUBTITLE_EXTENSIONS.contains(&extension.as_str()) {
                local_subtitles.push(path);
            } else if VIDEO_EXTENSIONS.contains(&extension.as_str()) {
                let metadata = entry.metadata().ok();
                local_videos.push(VideoEntry {
                    path,
                    size: metadata
                        .as_ref()
                        .map(|metadata| metadata.len())
                        .unwrap_or(0),
                    modified: metadata.and_then(|metadata| metadata.modified().ok()),
                    subtitles: Vec::new(),
                });
            }
        }

        for mut video in local_videos {
            video.subtitles = matching_subtitles(&video.path, &local_subtitles);
            videos.push(video);
            if videos.len() >= MAX_VIDEOS {
                break;
            }
        }
        if videos.len() >= MAX_VIDEOS {
            error = Some(format!("showing the first {MAX_VIDEOS} videos"));
            break;
        }
    }

    videos.sort_by(|left, right| {
        left.title()
            .to_lowercase()
            .cmp(&right.title().to_lowercase())
            .then_with(|| left.path.cmp(&right.path))
    });

    let mut folders = Vec::new();
    if let Ok(entries) = fs::read_dir(current) {
        for entry in entries.flatten() {
            if entry.file_type().map(|kind| kind.is_dir()).unwrap_or(false) {
                folders.push(entry.path());
            }
        }
    }
    folders.sort_by(|left, right| {
        left.file_name()
            .and_then(|name| name.to_str())
            .unwrap_or_default()
            .to_lowercase()
            .cmp(
                &right
                    .file_name()
                    .and_then(|name| name.to_str())
                    .unwrap_or_default()
                    .to_lowercase(),
            )
    });

    ScanResult {
        token,
        videos,
        folders,
        error,
    }
}

/// Find subtitles whose stem belongs to the video's stem.
fn matching_subtitles(video: &Path, subtitles: &[PathBuf]) -> Vec<PathBuf> {
    let Some(video_stem) = video.file_stem().and_then(|stem| stem.to_str()) else {
        return Vec::new();
    };
    let video_stem = video_stem.to_lowercase();
    let video_meta = EpisodeMeta::from_path(video);
    let mut matches: Vec<PathBuf> = subtitles
        .iter()
        .filter(|subtitle| {
            let stem_match = subtitle
                .file_stem()
                .and_then(|stem| stem.to_str())
                .map(|subtitle_stem| {
                    let subtitle_stem = subtitle_stem.to_lowercase();
                    subtitle_stem == video_stem
                        || subtitle_stem.starts_with(&format!("{video_stem}."))
                        || subtitle_stem.starts_with(&format!("{video_stem} "))
                        || subtitle_stem.starts_with(&format!("{video_stem}-"))
                        || subtitle_stem.starts_with(&format!("{video_stem}_"))
                })
                .unwrap_or(false);
            if stem_match {
                return true;
            }
            let subtitle_meta = EpisodeMeta::from_path(subtitle);
            !video_meta.series.trim().is_empty()
                && video_meta.episode.is_some()
                && video_meta.episode == subtitle_meta.episode
                && video_meta.season == subtitle_meta.season
                && series_key(&video_meta.series) == series_key(&subtitle_meta.series)
        })
        .cloned()
        .collect();
    matches.sort();
    matches
}

/// Format bytes with binary units.
fn format_size(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = KIB * 1024.0;
    const GIB: f64 = MIB * 1024.0;
    const TIB: f64 = GIB * 1024.0;
    let bytes = bytes as f64;
    if bytes < KIB {
        format!("{bytes:.0} B")
    } else if bytes < MIB {
        format!("{:.1} KiB", bytes / KIB)
    } else if bytes < GIB {
        format!("{:.1} MiB", bytes / MIB)
    } else if bytes < TIB {
        format!("{:.1} GiB", bytes / GIB)
    } else {
        format!("{:.1} TiB", bytes / TIB)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scan_finds_videos_and_matching_sidecars() {
        let dir = tempfile::tempdir().unwrap();
        let nested = dir.path().join("Season 1");
        fs::create_dir_all(&nested).unwrap();
        fs::write(nested.join("Episode 1.mkv"), b"video").unwrap();
        fs::write(nested.join("Episode 1.en.srt"), b"subtitle").unwrap();
        fs::write(nested.join("Episode 2.mkv"), b"video").unwrap();
        fs::write(nested.join("notes.txt"), b"ignore").unwrap();

        let result = scan_library(1, dir.path(), dir.path());
        assert_eq!(result.videos.len(), 2);
        let episode = result
            .videos
            .iter()
            .find(|video| video.title() == "Episode 1")
            .unwrap();
        assert_eq!(episode.subtitles.len(), 1);
        assert!(episode.subtitles[0].ends_with("Episode 1.en.srt"));

        let episode_two = result
            .videos
            .iter()
            .find(|video| video.title() == "Episode 2")
            .unwrap();
        assert!(episode_two.subtitles.is_empty());
    }

    #[test]
    fn episode_metadata_matches_alternate_sidecar_names() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("Show - 01.mkv"), b"video").unwrap();
        fs::write(dir.path().join("Show.E01.srt"), b"subtitle").unwrap();

        let result = scan_library(1, dir.path(), dir.path());
        assert_eq!(result.videos.len(), 1);
        assert_eq!(result.videos[0].subtitles.len(), 1);
        assert!(result.videos[0].subtitles[0].ends_with("Show.E01.srt"));
    }

    #[test]
    fn search_filters_the_whole_library_case_insensitively() {
        let dir = tempfile::tempdir().unwrap();
        let mut browser = VideoBrowser::new(Some(dir.path()));
        browser.videos = vec![
            VideoEntry {
                path: dir.path().join("Episode One.mkv"),
                size: 10,
                modified: None,
                subtitles: Vec::new(),
            },
            VideoEntry {
                path: dir.path().join("Different Movie.mp4"),
                size: 20,
                modified: None,
                subtitles: Vec::new(),
            },
        ];
        browser.query = "EPISODE".to_string();
        let visible = browser.visible_videos();
        assert_eq!(visible.len(), 1);
        assert_eq!(visible[0].title(), "Episode One");
    }

    #[test]
    fn episode_aware_search_matches_episode_number() {
        let dir = tempfile::tempdir().unwrap();
        let mut browser = VideoBrowser::new(Some(dir.path()));
        browser.videos = vec![
            VideoEntry {
                path: dir.path().join("Show - 01.mkv"),
                size: 10,
                modified: None,
                subtitles: Vec::new(),
            },
            VideoEntry {
                path: dir.path().join("Show - 02.mkv"),
                size: 10,
                modified: None,
                subtitles: Vec::new(),
            },
        ];
        browser.query = "Show Episode 2".to_string();
        let visible = browser.visible_videos();
        assert_eq!(visible.len(), 1);
        assert!(visible[0].path.ends_with("Show - 02.mkv"));
    }

    #[test]
    fn episode_dialog_preserves_inferred_episode_for_title_override() {
        let dir = tempfile::tempdir().unwrap();
        let mut browser = VideoBrowser::new(Some(dir.path()));
        let path = dir.path().join("Frieren - 03.mkv");
        browser.open_episode_dialog(&path, EpisodeDialogMode::TitleOnly);
        let dialog = browser.episode_dialog.as_ref().unwrap();
        assert_eq!(dialog.title, "Frieren");
        assert_eq!(dialog.episode, "3");
        assert_eq!(dialog.mode, EpisodeDialogMode::TitleOnly);
    }

    #[test]
    fn size_format_uses_binary_units() {
        assert_eq!(format_size(512), "512 B");
        assert_eq!(format_size(1024), "1.0 KiB");
        assert_eq!(format_size(1024 * 1024), "1.0 MiB");
        assert_eq!(format_size(1024 * 1024 * 1024), "1.0 GiB");
    }

    #[test]
    fn ellipsize_keeps_short_text_unchanged() {
        assert_eq!(ellipsize("Episode", 10), "Episode");
        assert_eq!(ellipsize("A long episode title", 10), "A long ...");
    }
}
