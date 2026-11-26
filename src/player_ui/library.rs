//! Persistent episode metadata, playback progress, and tracking state for
//! the native local-video library.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use regex::Regex;
use serde::{Deserialize, Serialize};

/// Current on-disk state schema.
pub const LIBRARY_STATE_VERSION: u32 = 1;

/// User-controlled episode state. Playback progress is stored separately.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum EpisodeStatus {
    Planned,
    Watching,
    Watched,
    Dropped,
}

impl Default for EpisodeStatus {
    fn default() -> Self {
        Self::Watching
    }
}

impl EpisodeStatus {
    /// Short label used by library cards and details.
    pub fn label(self) -> &'static str {
        match self {
            Self::Planned => "Planned",
            Self::Watching => "Watching",
            Self::Watched => "Watched",
            Self::Dropped => "Dropped",
        }
    }
}

/// Series, season, and episode inferred from a media filename.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct EpisodeMeta {
    pub series: String,
    #[serde(default)]
    pub season: Option<u32>,
    #[serde(default)]
    pub episode: Option<u32>,
}

impl EpisodeMeta {
    /// Parse common anime filename forms from a path.
    pub fn from_path(path: &Path) -> Self {
        let name = path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or_default();
        let mut meta = Self::from_name(name);
        let stem = Path::new(name)
            .file_stem()
            .and_then(|stem| stem.to_str())
            .unwrap_or(name);
        if meta.episode.is_some()
            && (meta.series.trim().is_empty() || meta.series.eq_ignore_ascii_case(stem.trim()))
        {
            if let Some(parent_series) = series_from_parent(path) {
                meta.series = parent_series;
            }
        }
        meta
    }

    /// Parse common anime filename forms from a filename or title.
    pub fn from_name(name: &str) -> Self {
        let stem = Path::new(name)
            .file_stem()
            .and_then(|stem| stem.to_str())
            .unwrap_or(name);
        let (season, episode, matched) = episode_numbers(stem);
        let mut series = clean_series(stem, matched);
        if series.is_empty() {
            series = stem.trim().to_string();
        }
        Self {
            series,
            season,
            episode,
        }
    }

    /// `Series · S01E02` label.
    pub fn label(&self) -> String {
        match (self.season, self.episode) {
            (Some(season), Some(episode)) => {
                format!("{} · S{season:02}E{episode:02}", self.series)
            }
            (Some(season), None) => format!("{} · Season {season}", self.series),
            (None, Some(episode)) => format!("{} · Episode {episode}", self.series),
            (None, None) => self.series.clone(),
        }
    }
}

/// One tracked episode and its latest playback state.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct EpisodeRecord {
    pub path: PathBuf,
    pub title: String,
    pub series: String,
    #[serde(default)]
    pub season: Option<u32>,
    #[serde(default)]
    pub episode: Option<u32>,
    #[serde(default)]
    pub position_seconds: f64,
    #[serde(default)]
    pub duration_seconds: f64,
    #[serde(default = "default_episode_status")]
    pub status: EpisodeStatus,
    /// Explicit user selection. `None` lets playback progress infer status.
    #[serde(default)]
    pub explicit_status: Option<EpisodeStatus>,
    /// Unix timestamp in seconds.
    #[serde(default)]
    pub updated_at: i64,
}

fn default_episode_status() -> EpisodeStatus {
    EpisodeStatus::Watching
}

impl EpisodeRecord {
    fn new(path: PathBuf, title: String, meta: EpisodeMeta) -> Self {
        Self {
            path,
            title,
            series: meta.series,
            season: meta.season,
            episode: meta.episode,
            position_seconds: 0.0,
            duration_seconds: 0.0,
            status: EpisodeStatus::Watching,
            explicit_status: None,
            updated_at: now_timestamp(),
        }
    }

    /// Completion percentage, clamped to `0..=100`.
    pub fn progress_percent(&self) -> f32 {
        if self.duration_seconds <= 0.0 {
            return 0.0;
        }
        ((self.position_seconds / self.duration_seconds) * 100.0).clamp(0.0, 100.0) as f32
    }

    /// Whether playback can resume from the stored position.
    pub fn is_resumable(&self) -> bool {
        !matches!(self.status, EpisodeStatus::Watched | EpisodeStatus::Dropped)
            && self.position_seconds >= 5.0
            && self.duration_seconds > 0.0
            && self.position_seconds < self.duration_seconds * 0.95
    }
}

/// Remote tracker IDs linked to one local series.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct SeriesLinks {
    #[serde(default)]
    pub anilist_id: Option<i64>,
    #[serde(default)]
    pub mal_id: Option<i64>,
    /// Last progress pulled from AniList.
    #[serde(default)]
    pub anilist_progress: Option<usize>,
    /// Last progress pulled from MyAnimeList.
    #[serde(default)]
    pub mal_progress: Option<usize>,
    /// Last status pulled from AniList.
    #[serde(default)]
    pub anilist_status: Option<EpisodeStatus>,
    /// Last status pulled from MyAnimeList.
    #[serde(default)]
    pub mal_status: Option<EpisodeStatus>,
}

/// Aggregate state used when pushing one series to a remote tracker.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SeriesProgress {
    pub series: String,
    pub total_episodes: usize,
    pub watched_episodes: usize,
    pub planned_episodes: usize,
    pub dropped_episodes: usize,
    pub current_episodes: usize,
    pub status: EpisodeStatus,
}

/// On-disk library state.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LibraryData {
    #[serde(default = "default_library_version")]
    pub version: u32,
    #[serde(default)]
    pub records: HashMap<String, EpisodeRecord>,
    #[serde(default)]
    pub links: HashMap<String, SeriesLinks>,
}

fn default_library_version() -> u32 {
    LIBRARY_STATE_VERSION
}

impl Default for LibraryData {
    fn default() -> Self {
        Self {
            version: LIBRARY_STATE_VERSION,
            records: HashMap::new(),
            links: HashMap::new(),
        }
    }
}

/// Atomic JSON-backed local library tracker.
#[derive(Debug, Clone)]
pub struct LibraryStore {
    path: PathBuf,
    data: LibraryData,
    load_error: Option<String>,
    persistent: bool,
}

impl LibraryStore {
    /// Create an in-memory store for tests and transient browser instances.
    pub fn in_memory() -> Self {
        Self {
            path: PathBuf::from("player-library.json"),
            data: LibraryData::default(),
            load_error: None,
            persistent: false,
        }
    }

    /// Load `player-library.json` from `config_dir`.
    pub fn load(config_dir: &Path) -> Result<Self, String> {
        let path = Self::path(config_dir);
        let content = match std::fs::read_to_string(&path) {
            Ok(content) => content,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(Self {
                    path,
                    data: LibraryData::default(),
                    load_error: None,
                    persistent: true,
                });
            }
            Err(error) => {
                return Err(format!("failed to read {}: {error}", path.display()));
            }
        };
        let data = serde_json::from_str::<LibraryData>(&content)
            .map_err(|error| format!("invalid library state {}: {error}", path.display()))?;
        Ok(Self {
            path,
            data,
            load_error: None,
            persistent: true,
        })
    }

    /// Load state, retaining a readable error when the file is corrupt.
    pub fn load_or_default(config_dir: &Path) -> Self {
        match Self::load(config_dir) {
            Ok(store) => store,
            Err(error) => Self {
                path: Self::path(config_dir),
                data: LibraryData::default(),
                load_error: Some(error),
                persistent: true,
            },
        }
    }

    /// State file path.
    pub fn path(config_dir: &Path) -> PathBuf {
        config_dir.join("player-library.json")
    }

    /// Error encountered while loading state, if any.
    pub fn load_error(&self) -> Option<&str> {
        self.load_error.as_deref()
    }

    /// Save state atomically.
    pub fn save(&self) -> Result<PathBuf, String> {
        if !self.persistent {
            return Ok(self.path.clone());
        }
        if let Some(parent) = self.path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|error| format!("failed to create {}: {error}", parent.display()))?;
        }
        let content = serde_json::to_string_pretty(&self.data)
            .map_err(|error| format!("failed to serialize library state: {error}"))?;
        let temporary = self.path.with_extension("json.tmp");
        std::fs::write(&temporary, content)
            .map_err(|error| format!("failed to write {}: {error}", temporary.display()))?;
        std::fs::rename(&temporary, &self.path)
            .map_err(|error| format!("failed to rename into {}: {error}", self.path.display()))?;
        Ok(self.path.clone())
    }

    /// Existing record for a media path.
    pub fn record_for_path(&self, path: &Path) -> Option<&EpisodeRecord> {
        self.data.records.get(&media_key(path))
    }

    /// All records, newest update first.
    pub fn records(&self) -> Vec<EpisodeRecord> {
        let mut records: Vec<_> = self.data.records.values().cloned().collect();
        records.sort_by(|left, right| {
            right
                .updated_at
                .cmp(&left.updated_at)
                .then_with(|| episode_sort_key(right).cmp(&episode_sort_key(left)))
                .then_with(|| left.title.cmp(&right.title))
        });
        records
    }

    /// Records for one series, ordered by season and episode.
    pub fn records_for_series(&self, series: &str) -> Vec<EpisodeRecord> {
        let wanted = series_key(series);
        let mut records: Vec<_> = self
            .data
            .records
            .values()
            .filter(|record| series_key(&record.series) == wanted)
            .cloned()
            .collect();
        records.sort_by(|left, right| episode_sort_key(left).cmp(&episode_sort_key(right)));
        records
    }

    /// Records grouped by normalized series key.
    pub fn series_groups(&self) -> BTreeMap<String, Vec<EpisodeRecord>> {
        let mut groups: BTreeMap<String, Vec<EpisodeRecord>> = BTreeMap::new();
        for record in self.data.records.values() {
            groups
                .entry(series_key(&record.series))
                .or_default()
                .push(record.clone());
        }
        for records in groups.values_mut() {
            records.sort_by(|left, right| episode_sort_key(left).cmp(&episode_sort_key(right)));
        }
        groups
    }

    /// Set explicit episode status.
    pub fn set_status(&mut self, path: &Path, title: &str, status: EpisodeStatus) -> EpisodeRecord {
        let key = media_key(path);
        let record = self.data.records.entry(key).or_insert_with(|| {
            let mut meta = EpisodeMeta::from_path(path);
            if meta.series.is_empty() {
                meta.series = path
                    .parent()
                    .and_then(|parent| parent.file_name())
                    .and_then(|name| name.to_str())
                    .unwrap_or("Untitled")
                    .to_string();
            }
            EpisodeRecord::new(path.to_path_buf(), title.to_string(), meta)
        });
        record.status = status;
        record.explicit_status = Some(status);
        record.updated_at = now_timestamp();
        record.clone()
    }

    /// Store playback progress while preserving explicit planned/dropped state.
    pub fn upsert_progress(
        &mut self,
        path: &Path,
        title: &str,
        position_seconds: f64,
        duration_seconds: f64,
    ) -> EpisodeRecord {
        let key = media_key(path);
        let mut meta = EpisodeMeta::from_path(path);
        if meta.series.is_empty() {
            meta.series = path
                .parent()
                .and_then(|parent| parent.file_name())
                .and_then(|name| name.to_str())
                .unwrap_or("Untitled")
                .to_string();
        }
        let record = self
            .data
            .records
            .entry(key)
            .or_insert_with(|| EpisodeRecord::new(path.to_path_buf(), title.to_string(), meta));
        record.position_seconds = position_seconds.max(0.0);
        if duration_seconds > 0.0 {
            record.duration_seconds = duration_seconds;
        }
        record.status = record.explicit_status.unwrap_or(if record.is_complete() {
            EpisodeStatus::Watched
        } else {
            EpisodeStatus::Watching
        });
        record.updated_at = now_timestamp();
        record.clone()
    }

    /// Mark an episode watched, optionally preserving its known duration.
    pub fn mark_watched(
        &mut self,
        path: &Path,
        title: &str,
        duration_seconds: f64,
    ) -> EpisodeRecord {
        let key = media_key(path);
        let mut meta = EpisodeMeta::from_path(path);
        if meta.series.is_empty() {
            meta.series = path
                .parent()
                .and_then(|parent| parent.file_name())
                .and_then(|name| name.to_str())
                .unwrap_or("Untitled")
                .to_string();
        }
        let record = self
            .data
            .records
            .entry(key)
            .or_insert_with(|| EpisodeRecord::new(path.to_path_buf(), title.to_string(), meta));
        if duration_seconds > 0.0 {
            record.duration_seconds = duration_seconds;
        }
        record.position_seconds = record.duration_seconds;
        record.status = record.explicit_status.unwrap_or(EpisodeStatus::Watched);
        record.updated_at = now_timestamp();
        record.clone()
    }

    /// Link one remote tracker media ID to a local series.
    pub fn link_remote(&mut self, series: &str, anilist_id: Option<i64>, mal_id: Option<i64>) {
        let links = self.data.links.entry(series_key(series)).or_default();
        if let Some(anilist_id) = anilist_id {
            if links.anilist_id != Some(anilist_id) {
                links.anilist_progress = None;
                links.anilist_status = None;
            }
            links.anilist_id = Some(anilist_id);
        }
        if let Some(mal_id) = mal_id {
            if links.mal_id != Some(mal_id) {
                links.mal_progress = None;
                links.mal_status = None;
            }
            links.mal_id = Some(mal_id);
        }
    }

    /// Record state pulled from a remote tracker.
    pub fn set_remote_state(
        &mut self,
        series: &str,
        anilist: Option<(usize, EpisodeStatus)>,
        mal: Option<(usize, EpisodeStatus)>,
    ) {
        let links = self.data.links.entry(series_key(series)).or_default();
        if let Some((progress, status)) = anilist {
            links.anilist_progress = Some(progress);
            links.anilist_status = Some(status);
        }
        if let Some((progress, status)) = mal {
            links.mal_progress = Some(progress);
            links.mal_status = Some(status);
        }
    }

    /// Linked remote media IDs for a series.
    pub fn remote_ids(&self, series: &str) -> SeriesLinks {
        self.data
            .links
            .get(&series_key(series))
            .cloned()
            .unwrap_or_default()
    }

    /// All linked series and remote IDs.
    pub fn remote_links(&self) -> Vec<(String, SeriesLinks)> {
        self.data
            .links
            .iter()
            .map(|(series, links)| (series.clone(), links.clone()))
            .collect()
    }

    /// Aggregate local state for one series.
    pub fn series_progress(&self, series: &str) -> SeriesProgress {
        let records = self.records_for_series(series);
        let watched_episodes = records
            .iter()
            .filter(|record| record.status == EpisodeStatus::Watched)
            .count();
        let planned_episodes = records
            .iter()
            .filter(|record| record.status == EpisodeStatus::Planned)
            .count();
        let dropped_episodes = records
            .iter()
            .filter(|record| record.status == EpisodeStatus::Dropped)
            .count();
        let current_episodes = records
            .iter()
            .filter(|record| record.status == EpisodeStatus::Watching)
            .count();
        let status = if !records.is_empty() && watched_episodes == records.len() {
            EpisodeStatus::Watched
        } else if dropped_episodes > 0 && watched_episodes == 0 {
            EpisodeStatus::Dropped
        } else if planned_episodes > 0 && current_episodes == 0 && watched_episodes == 0 {
            EpisodeStatus::Planned
        } else if current_episodes > 0 {
            EpisodeStatus::Watching
        } else {
            EpisodeStatus::Planned
        };
        SeriesProgress {
            series: records
                .first()
                .map(|record| record.series.clone())
                .unwrap_or_else(|| series.to_string()),
            total_episodes: records.len(),
            watched_episodes,
            planned_episodes,
            dropped_episodes,
            current_episodes,
            status,
        }
    }

    /// Apply a remote series state to linked local episodes.
    pub fn apply_remote_series(
        &mut self,
        series: &str,
        progress: usize,
        remote_status: EpisodeStatus,
    ) -> usize {
        let wanted = series_key(series);
        let mut keys: Vec<(String, EpisodeRecord)> = self
            .data
            .records
            .iter()
            .filter(|(_, record)| series_key(&record.series) == wanted)
            .map(|(key, record)| (key.clone(), record.clone()))
            .collect();
        keys.sort_by(|left, right| episode_sort_key(&left.1).cmp(&episode_sort_key(&right.1)));
        let mut changed = 0;
        let progress_episode = u32::try_from(progress).unwrap_or(u32::MAX);
        for (index, (key, _)) in keys.into_iter().enumerate() {
            let Some(record) = self.data.records.get_mut(&key) else {
                continue;
            };
            let watched = record
                .episode
                .map(|episode| episode <= progress_episode)
                .unwrap_or(index < progress);
            let next = if watched {
                EpisodeStatus::Watched
            } else {
                match remote_status {
                    EpisodeStatus::Watched => EpisodeStatus::Watched,
                    EpisodeStatus::Dropped => EpisodeStatus::Dropped,
                    EpisodeStatus::Planned => EpisodeStatus::Planned,
                    EpisodeStatus::Watching => {
                        let current = record
                            .episode
                            .map(|episode| episode == progress_episode.saturating_add(1))
                            .unwrap_or(index == progress);
                        if current {
                            EpisodeStatus::Watching
                        } else {
                            EpisodeStatus::Planned
                        }
                    }
                }
            };
            if record.status != next || record.explicit_status != Some(next) {
                record.status = next;
                record.explicit_status = Some(next);
                record.updated_at = now_timestamp();
                changed += 1;
            }
        }
        changed
    }
}

impl EpisodeRecord {
    fn is_complete(&self) -> bool {
        self.duration_seconds > 0.0 && self.position_seconds >= self.duration_seconds * 0.9
    }
}

/// Parsed library search query.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EpisodeQuery {
    pub text: String,
    pub season: Option<u32>,
    pub episode: Option<u32>,
}

impl EpisodeQuery {
    /// Parse title, `S01E02`, `Season 1 Episode 2`, or `Episode 2` forms.
    pub fn parse(query: &str) -> Self {
        let query = query.trim();
        let (season, episode, matched) = query_numbers(query);
        let mut text = query.to_string();
        if let Some((start, end)) = matched {
            text.replace_range(start..end, " ");
        }
        let text = text
            .replace(['_', '-'], " ")
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        Self {
            text,
            season,
            episode,
        }
    }

    /// Whether episode metadata satisfies this query.
    pub fn matches(&self, meta: &EpisodeMeta) -> bool {
        if let Some(episode) = self.episode {
            if meta.episode != Some(episode) {
                return false;
            }
        }
        if let Some(season) = self.season {
            if meta.season != Some(season) {
                return false;
            }
        }
        if self.text.is_empty() {
            return true;
        }
        let haystack = format!("{} {}", meta.series, meta.label()).to_lowercase();
        haystack.contains(&self.text.to_lowercase())
    }
}

/// Normalize a series name for grouping and links.
pub fn series_key(series: &str) -> String {
    let mut normalized = String::with_capacity(series.len());
    let mut pending_space = false;
    for character in series.trim().chars() {
        if matches!(character, '\'' | '’') {
            continue;
        }
        if character.is_alphanumeric() {
            if pending_space && !normalized.is_empty() {
                normalized.push(' ');
            }
            pending_space = false;
            normalized.extend(character.to_lowercase());
        } else {
            pending_space = true;
        }
    }
    normalized
}

/// Stable media identity independent of filename alone.
pub fn media_key(path: &Path) -> String {
    std::fs::canonicalize(path)
        .unwrap_or_else(|_| {
            if path.is_absolute() {
                path.to_path_buf()
            } else {
                std::env::current_dir()
                    .unwrap_or_else(|_| PathBuf::from("."))
                    .join(path)
            }
        })
        .to_string_lossy()
        .into_owned()
}

fn now_timestamp() -> i64 {
    chrono::Utc::now().timestamp()
}

fn episode_sort_key(record: &EpisodeRecord) -> (u32, u32, String) {
    (
        record.season.unwrap_or(1),
        record.episode.unwrap_or(u32::MAX),
        record.title.to_lowercase(),
    )
}

fn episode_numbers(name: &str) -> (Option<u32>, Option<u32>, Option<(usize, usize)>) {
    static SXXEXX: OnceLock<Regex> = OnceLock::new();
    static SEASON_EPISODE: OnceLock<Regex> = OnceLock::new();
    static SEASON_NUMBER: OnceLock<Regex> = OnceLock::new();
    static EPISODE: OnceLock<Regex> = OnceLock::new();
    static EPISODE_CODE: OnceLock<Regex> = OnceLock::new();
    static TAGGED_NUMBER: OnceLock<Regex> = OnceLock::new();
    static TRAILING_NUMBER: OnceLock<Regex> = OnceLock::new();

    let sxxexx = SXXEXX.get_or_init(|| {
        Regex::new(r"(?i)(?:^|[\s._-])S(?P<season>\d{1,3})[\s._-]*E(?:P(?:ISODE)?)?(?P<episode>\d{1,4})(?:\b|$)")
            .expect("valid SxxExx regex")
    });
    if let Some(captures) = sxxexx.captures(name) {
        let season = captures
            .name("season")
            .and_then(|value| value.as_str().parse().ok());
        let episode = captures
            .name("episode")
            .and_then(|value| value.as_str().parse().ok());
        return (
            season,
            episode,
            captures.get(0).map(|value| (value.start(), value.end())),
        );
    }

    let season_episode = SEASON_EPISODE.get_or_init(|| {
        Regex::new(
            r"(?i)(?:^|[\s._-])Season[\s._-]*(?P<season>\d{1,3})[\s._-]*(?:Episode|Ep)?[\s._-]*(?P<episode>\d{1,4})(?:\b|$)",
        )
        .expect("valid season episode regex")
    });
    if let Some(captures) = season_episode.captures(name) {
        let season = captures
            .name("season")
            .and_then(|value| value.as_str().parse().ok());
        let episode = captures
            .name("episode")
            .and_then(|value| value.as_str().parse().ok());
        return (
            season,
            episode,
            captures.get(0).map(|value| (value.start(), value.end())),
        );
    }

    let season_number = SEASON_NUMBER.get_or_init(|| {
        Regex::new(r"(?i)(?:^|[\s._-])S(?P<season>\d{1,3})[\s._-]+(?P<episode>\d{1,4})(?:\b|$)")
            .expect("valid season number regex")
    });
    if let Some(captures) = season_number.captures(name) {
        let season = captures
            .name("season")
            .and_then(|value| value.as_str().parse().ok());
        let episode = captures
            .name("episode")
            .and_then(|value| value.as_str().parse().ok());
        return (
            season,
            episode,
            captures.get(0).map(|value| (value.start(), value.end())),
        );
    }

    let episode_code = EPISODE_CODE.get_or_init(|| {
        Regex::new(r"(?i)(?:^|[\s._-])E(?:P(?:ISODE)?)?[\s._-]*(?P<episode>\d{1,4})(?:\b|$)")
            .expect("valid episode code regex")
    });
    if let Some(captures) = episode_code.captures(name) {
        let number = captures
            .name("episode")
            .and_then(|value| value.as_str().parse().ok());
        return (
            None,
            number,
            captures.get(0).map(|value| (value.start(), value.end())),
        );
    }

    let episode = EPISODE.get_or_init(|| {
        Regex::new(r"(?i)(?:^|[\s._-])(?:Episode|Ep)[\s._-]*(?P<episode>\d{1,4})(?:\b|$)")
            .expect("valid episode regex")
    });
    if let Some(captures) = episode.captures(name) {
        let number = captures
            .name("episode")
            .and_then(|value| value.as_str().parse().ok());
        return (
            None,
            number,
            captures.get(0).map(|value| (value.start(), value.end())),
        );
    }

    let tagged_number = TAGGED_NUMBER.get_or_init(|| {
        Regex::new(r"(?i)(?:^|[\s._-])(?P<episode>\d{1,4})(?:[\s._-]*(?:\[[^\]]+\])+)?\s*$")
            .expect("valid tagged episode number regex")
    });
    if let Some(captures) = tagged_number.captures(name) {
        let number = captures
            .name("episode")
            .and_then(|value| value.as_str().parse().ok());
        return (
            None,
            number,
            captures.get(0).map(|value| (value.start(), value.end())),
        );
    }

    let trailing = TRAILING_NUMBER.get_or_init(|| {
        Regex::new(r"(?:^|[\s._-])(?P<episode>\d{1,4})$").expect("valid trailing number regex")
    });
    if let Some(captures) = trailing.captures(name) {
        let number = captures
            .name("episode")
            .and_then(|value| value.as_str().parse().ok());
        return (
            None,
            number,
            captures.get(0).map(|value| (value.start(), value.end())),
        );
    }

    (None, None, None)
}

fn query_numbers(query: &str) -> (Option<u32>, Option<u32>, Option<(usize, usize)>) {
    static SXXEXX: OnceLock<Regex> = OnceLock::new();
    static SEASON_EPISODE: OnceLock<Regex> = OnceLock::new();
    static EPISODE: OnceLock<Regex> = OnceLock::new();
    static EPISODE_CODE: OnceLock<Regex> = OnceLock::new();
    static TRAILING_NUMBER: OnceLock<Regex> = OnceLock::new();

    let sxxexx = SXXEXX.get_or_init(|| {
        Regex::new(r"(?i)\bS(?P<season>\d{1,3})[\s._-]*E(?:P(?:ISODE)?)?(?P<episode>\d{1,4})\b")
            .expect("valid query SxxExx regex")
    });
    if let Some(captures) = sxxexx.captures(query) {
        let season = captures
            .name("season")
            .and_then(|value| value.as_str().parse().ok());
        let episode = captures
            .name("episode")
            .and_then(|value| value.as_str().parse().ok());
        return (
            season,
            episode,
            captures.get(0).map(|value| (value.start(), value.end())),
        );
    }

    let season_episode = SEASON_EPISODE.get_or_init(|| {
        Regex::new(
            r"(?i)\bSeason[\s._-]*(?P<season>\d{1,3})[\s._-]*(?:Episode|Ep)?[\s._-]*(?P<episode>\d{1,4})\b",
        )
        .expect("valid query season episode regex")
    });
    if let Some(captures) = season_episode.captures(query) {
        let season = captures
            .name("season")
            .and_then(|value| value.as_str().parse().ok());
        let episode = captures
            .name("episode")
            .and_then(|value| value.as_str().parse().ok());
        return (
            season,
            episode,
            captures.get(0).map(|value| (value.start(), value.end())),
        );
    }

    let episode_code = EPISODE_CODE.get_or_init(|| {
        Regex::new(r"(?i)\bE(?:P(?:ISODE)?)?[\s._-]*(?P<episode>\d{1,4})\b")
            .expect("valid query episode code regex")
    });
    if let Some(captures) = episode_code.captures(query) {
        let number = captures
            .name("episode")
            .and_then(|value| value.as_str().parse().ok());
        return (
            None,
            number,
            captures.get(0).map(|value| (value.start(), value.end())),
        );
    }

    let episode = EPISODE.get_or_init(|| {
        Regex::new(r"(?i)\b(?:Episode|Ep)[\s._-]*(?P<episode>\d{1,4})\b")
            .expect("valid query episode regex")
    });
    if let Some(captures) = episode.captures(query) {
        let number = captures
            .name("episode")
            .and_then(|value| value.as_str().parse().ok());
        return (
            None,
            number,
            captures.get(0).map(|value| (value.start(), value.end())),
        );
    }

    let trailing = TRAILING_NUMBER.get_or_init(|| {
        Regex::new(r"(?:^|[\s._-])(?P<episode>\d{1,4})$")
            .expect("valid query trailing number regex")
    });
    if let Some(captures) = trailing.captures(query) {
        let number = captures
            .name("episode")
            .and_then(|value| value.as_str().parse().ok());
        return (
            None,
            number,
            captures.get(0).map(|value| (value.start(), value.end())),
        );
    }

    (None, None, None)
}

fn series_from_parent(path: &Path) -> Option<String> {
    static SEASON_FOLDER: OnceLock<Regex> = OnceLock::new();
    let parent = path.parent()?;
    let name = parent.file_name()?.to_str()?.trim();
    if name.is_empty() {
        return None;
    }
    let season_folder = SEASON_FOLDER.get_or_init(|| {
        Regex::new(r"(?i)^(?:season|series|s)[\s._-]*\d{1,3}$").expect("valid season folder regex")
    });
    if season_folder.is_match(name) {
        return parent
            .parent()
            .and_then(|grandparent| grandparent.file_name())
            .and_then(|name| name.to_str())
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .map(str::to_string);
    }
    Some(name.to_string())
}

fn clean_series(name: &str, matched: Option<(usize, usize)>) -> String {
    let mut cleaned = name.to_string();
    if let Some((start, end)) = matched {
        cleaned.replace_range(start..end, " ");
    }
    if matched.is_some() {
        cleaned = strip_trailing_bracket_groups(&cleaned);
    }
    cleaned = cleaned
        .trim_start()
        .trim_start_matches('[')
        .split_once(']')
        .map(|(_, rest)| rest.trim_start().to_string())
        .unwrap_or(cleaned);
    cleaned = cleaned.replace(['.', '_'], " ").replace('-', " ");
    let tokens: Vec<&str> = cleaned.split_whitespace().collect();
    let mut end = tokens.len();
    while end > 0 {
        let token = tokens[end - 1].to_lowercase();
        if matches!(
            token.as_str(),
            "1080p"
                | "720p"
                | "480p"
                | "2160p"
                | "bluray"
                | "blu"
                | "ray"
                | "webrip"
                | "web"
                | "dl"
                | "h264"
                | "h265"
                | "x264"
                | "x265"
                | "hevc"
                | "aac"
                | "aac20"
                | "10bit"
                | "8bit"
                | "multi"
                | "subs"
                | "sub"
                | "dub"
        ) {
            end -= 1;
        } else {
            break;
        }
    }
    tokens[..end].join(" ").trim().to_string()
}

fn strip_trailing_bracket_groups(value: &str) -> String {
    let mut cleaned = value.trim_end().to_string();
    loop {
        let Some(open) = cleaned.rfind('[') else {
            break;
        };
        if !cleaned.ends_with(']') || open == 0 {
            break;
        }
        cleaned.truncate(open);
        cleaned = cleaned.trim_end().to_string();
    }
    cleaned
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn parses_common_episode_filename_forms() {
        let cases = [
            ("[Group] Frieren - S01E02.mkv", "Frieren", Some(1), Some(2)),
            ("Frieren S01E02.mkv", "Frieren", Some(1), Some(2)),
            ("Frieren.S01E02.mkv", "Frieren", Some(1), Some(2)),
            ("Frieren - Episode 02.mkv", "Frieren", None, Some(2)),
            (
                "Frieren Season 2 Episode 3.mkv",
                "Frieren",
                Some(2),
                Some(3),
            ),
            ("Frieren - 02.mkv", "Frieren", None, Some(2)),
            ("Frieren S4 - 13.mkv", "Frieren", Some(4), Some(13)),
            ("Frieren E02.mkv", "Frieren", None, Some(2)),
            ("Frieren EP03.mkv", "Frieren", None, Some(3)),
        ];
        for (name, series, season, episode) in cases {
            let parsed = EpisodeMeta::from_name(name);
            assert_eq!(parsed.series, series, "series for {name}");
            assert_eq!(parsed.season, season, "season for {name}");
            assert_eq!(parsed.episode, episode, "episode for {name}");
        }
    }

    #[test]
    fn episode_only_names_use_series_folder() {
        let dir = tempfile::tempdir().unwrap();
        let season = dir.path().join("Show").join("Season 1");
        fs::create_dir_all(&season).unwrap();
        let path = season.join("Episode 1.mkv");
        let parsed = EpisodeMeta::from_path(&path);
        assert_eq!(parsed.series, "Show");
        assert_eq!(parsed.episode, Some(1));
    }

    #[test]
    fn strips_release_suffix_tokens() {
        let parsed = EpisodeMeta::from_name("Frieren - 05 [1080p][HEVC].mkv");
        assert_eq!(parsed.series, "Frieren");
        assert_eq!(parsed.episode, Some(5));
    }

    #[test]
    fn parses_episode_queries() {
        let query = EpisodeQuery::parse("Frieren S02E05");
        assert_eq!(query.text, "Frieren");
        assert_eq!(query.season, Some(2));
        assert_eq!(query.episode, Some(5));

        let query = EpisodeQuery::parse("Season 3 Episode 7");
        assert_eq!(query.season, Some(3));
        assert_eq!(query.episode, Some(7));

        let query = EpisodeQuery::parse("Episode 12");
        assert_eq!(query.season, None);
        assert_eq!(query.episode, Some(12));

        let query = EpisodeQuery::parse("Frieren E04");
        assert_eq!(query.text, "Frieren");
        assert_eq!(query.episode, Some(4));

        let query = EpisodeQuery::parse("Frieren - 05");
        assert_eq!(query.text, "Frieren");
        assert_eq!(query.episode, Some(5));
    }

    #[test]
    fn series_keys_ignore_case_and_punctuation() {
        assert_eq!(
            series_key("Frieren: Beyond Journey's End"),
            series_key("frieren - beyond journeys end")
        );
    }

    #[test]
    fn store_roundtrips_records_and_links() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = LibraryStore::load(dir.path()).unwrap();
        let path = dir.path().join("Frieren - 01.mkv");
        fs::write(&path, b"video").unwrap();
        store.set_status(&path, "Frieren - 01", EpisodeStatus::Planned);
        store.link_remote("Frieren", Some(123), Some(456));
        store.set_remote_state(
            "Frieren",
            Some((8, EpisodeStatus::Watching)),
            Some((7, EpisodeStatus::Watching)),
        );
        store.save().unwrap();

        let loaded = LibraryStore::load(dir.path()).unwrap();
        let record = loaded.record_for_path(&path).unwrap();
        assert_eq!(record.status, EpisodeStatus::Planned);
        assert_eq!(record.explicit_status, Some(EpisodeStatus::Planned));
        assert_eq!(record.series, "Frieren");
        assert_eq!(loaded.remote_ids("Frieren").anilist_id, Some(123));
        assert_eq!(loaded.remote_ids("Frieren").mal_id, Some(456));
        assert_eq!(loaded.remote_ids("Frieren").anilist_progress, Some(8));
        assert_eq!(loaded.remote_ids("Frieren").mal_progress, Some(7));

        let mut relinked = loaded;
        relinked.link_remote("Frieren", Some(999), Some(456));
        assert_eq!(relinked.remote_ids("Frieren").anilist_progress, None);
        assert_eq!(relinked.remote_ids("Frieren").mal_progress, Some(7));
    }

    #[test]
    fn progress_infers_watched_and_resume_range() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = LibraryStore::load(dir.path()).unwrap();
        let path = dir.path().join("Show - 01.mkv");
        fs::write(&path, b"video").unwrap();

        let record = store.upsert_progress(&path, "Show - 01", 120.0, 1_200.0);
        assert_eq!(record.status, EpisodeStatus::Watching);
        assert!(record.is_resumable());

        let record = store.upsert_progress(&path, "Show - 01", 1_180.0, 1_200.0);
        assert_eq!(record.status, EpisodeStatus::Watched);
        assert!(!record.is_resumable());

        let short_path = dir.path().join("Short - 01.mkv");
        fs::write(&short_path, b"video").unwrap();
        let record = store.upsert_progress(&short_path, "Short - 01", 30.0, 60.0);
        assert_eq!(record.status, EpisodeStatus::Watching);
    }

    #[test]
    fn progress_does_not_override_explicit_status() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = LibraryStore::load(dir.path()).unwrap();
        let path = dir.path().join("Show - 01.mkv");
        fs::write(&path, b"video").unwrap();

        store.set_status(&path, "Show - 01", EpisodeStatus::Watched);
        let record = store.upsert_progress(&path, "Show - 01", 30.0, 1_200.0);
        assert_eq!(record.status, EpisodeStatus::Watched);
        assert_eq!(record.explicit_status, Some(EpisodeStatus::Watched));

        store.set_status(&path, "Show - 01", EpisodeStatus::Dropped);
        let record = store.record_for_path(&path).unwrap().clone();
        assert!(!record.is_resumable());
        let record = store.mark_watched(&path, "Show - 01", 1_200.0);
        assert_eq!(record.status, EpisodeStatus::Dropped);
        assert_eq!(record.explicit_status, Some(EpisodeStatus::Dropped));
    }

    #[test]
    fn remote_progress_uses_episode_numbers() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = LibraryStore::load(dir.path()).unwrap();
        for episode in [5, 6, 7] {
            let path = dir.path().join(format!("Show - {episode:02}.mkv"));
            fs::write(&path, b"video").unwrap();
            store.set_status(
                &path,
                &format!("Show - {episode:02}"),
                EpisodeStatus::Planned,
            );
        }
        let changed = store.apply_remote_series("Show", 6, EpisodeStatus::Watching);
        let records = store.records_for_series("Show");
        assert_eq!(changed, 3);
        assert_eq!(records[0].status, EpisodeStatus::Watched);
        assert_eq!(records[1].status, EpisodeStatus::Watched);
        assert_eq!(records[2].status, EpisodeStatus::Watching);
    }

    #[test]
    fn series_progress_aggregates_explicit_states() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = LibraryStore::load(dir.path()).unwrap();
        for (episode, status) in [
            (1, EpisodeStatus::Watched),
            (2, EpisodeStatus::Watching),
            (3, EpisodeStatus::Planned),
            (4, EpisodeStatus::Dropped),
        ] {
            let path = dir.path().join(format!("Show - {episode:02}.mkv"));
            fs::write(&path, b"video").unwrap();
            store.set_status(&path, &format!("Show - {episode:02}"), status);
        }
        let summary = store.series_progress("Show");
        assert_eq!(summary.total_episodes, 4);
        assert_eq!(summary.watched_episodes, 1);
        assert_eq!(summary.current_episodes, 1);
        assert_eq!(summary.planned_episodes, 1);
        assert_eq!(summary.dropped_episodes, 1);
        assert_eq!(summary.status, EpisodeStatus::Watching);
    }
}
