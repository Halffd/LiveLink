//! Transcript browser: every cached `.srt`, and the history of the attempts
//! that produced them.
//!
//! Two views over one cache directory. "Files" lists the transcripts the
//! transcription worker left behind and opens one as a readable cue list;
//! "History" is the job log — which sources were attempted, with what
//! profile, and how each one ended.
//!
//! The cache file name is a hash of the source URL, so the history log is
//! what turns `4a1f….srt` back into the channel that was transcribed. The
//! panel reads both through the same service the server does, so there is
//! one hash function and one log format in the project.
//!
//! Directory scans parse every file to count its cues, so they run on a
//! worker thread: the UI thread only ever paints what a reply left in place.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::mpsc::{Receiver, Sender};

use eframe::egui;

use crate::player_ui::subtitle::{self, SubtitleInfo};
use crate::services::transcript_history::{
    self, TranscriptFile, TranscriptHistory, TranscriptRecord,
};

/// One request to the worker thread. The directory is carried along because
/// the worker owns the only blocking scan.
enum Request {
    /// Rescan the transcript directory, and the log that names its files.
    Files { dir: PathBuf, history: PathBuf },
    /// Reread the history log on its own.
    History(PathBuf),
    /// Load one transcript's cues.
    Cues(PathBuf),
    /// Wipe the history log.
    ClearHistory(PathBuf),
}

/// The worker's reply, applied by the UI loop.
enum Reply {
    Files {
        files: Vec<TranscriptFile>,
        urls: HashMap<PathBuf, String>,
    },
    History(Vec<TranscriptRecord>),
    Cues {
        path: PathBuf,
        cues: Vec<SubtitleInfo>,
    },
    HistoryCleared(Result<(), String>),
}

/// Which view the panel is showing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Section {
    Files,
    History,
}

impl Section {
    fn label(self) -> &'static str {
        match self {
            Self::Files => "Files",
            Self::History => "History",
        }
    }
}

/// What the panel asks the player to do. Attaching a transcript touches mpv,
/// which the player owns — the panel never reaches into it directly.
#[derive(Debug, Clone, PartialEq)]
pub enum TranscriptAction {
    /// Load this transcript file as a subtitle track.
    Attach(PathBuf),
}

pub struct TranscriptBrowser {
    /// Whether the panel is visible.
    open: bool,
    /// Which view is showing.
    section: Section,
    /// Filter across file names, source URLs, previews and history rows.
    search: String,
    /// The transcript directory of the last scan, so a reopen is cheap.
    scan_dir: Option<PathBuf>,
    /// Scanned transcripts (None = not loaded yet).
    files: Option<Vec<TranscriptFile>>,
    /// Source URL per transcript, resolved from the history log.
    urls: HashMap<PathBuf, String>,
    /// History rows (None = not loaded yet).
    history: Option<Vec<TranscriptRecord>>,
    /// Cues of the transcript opened in the files view.
    cues: Option<Vec<SubtitleInfo>>,
    /// The file those cues came from.
    cues_path: Option<PathBuf>,
    /// Status/error line.
    status: Option<String>,
    /// True while a worker request is in flight.
    busy: bool,
    /// Worker channel, spawned on first use.
    worker_tx: Option<Sender<Request>>,
    worker_rx: Option<Receiver<Reply>>,
}

impl TranscriptBrowser {
    pub fn new() -> Self {
        Self {
            open: false,
            section: Section::Files,
            search: String::new(),
            scan_dir: None,
            files: None,
            urls: HashMap::new(),
            history: None,
            cues: None,
            cues_path: None,
            status: None,
            busy: false,
            worker_tx: None,
            worker_rx: None,
        }
    }

    /// Whether the panel is showing.
    pub fn visible(&self) -> bool {
        self.open
    }

    /// Toggle the panel, loading both views on first open.
    pub fn toggle(&mut self, config_dir: &std::path::Path) {
        self.open = !self.open;
        if self.open {
            self.load(config_dir);
        }
    }

    /// Close the panel and forget the open transcript; the cached lists stay
    /// so reopening is instant.
    pub fn close(&mut self) {
        self.open = false;
        self.cues = None;
        self.cues_path = None;
    }

    /// Reload both views from disk.
    pub fn load(&mut self, config_dir: &std::path::Path) {
        let Some(tx) = self.ensure_worker() else {
            self.status = Some("browser worker unavailable".to_string());
            return;
        };
        let dir = transcript_history::transcripts_dir_from_config_dir(config_dir);
        let history = config_dir.join(transcript_history::HISTORY_FILE_NAME);
        if tx
            .send(Request::Files {
                dir: dir.clone(),
                history: history.clone(),
            })
            .is_err()
        {
            self.status = Some("browser worker stopped".to_string());
            return;
        }
        let _ = tx.send(Request::History(history));
        self.scan_dir = Some(dir);
        self.busy = true;
    }

    /// The worker thread, started on first use.
    fn ensure_worker(&mut self) -> Option<Sender<Request>> {
        if let Some(tx) = &self.worker_tx {
            return Some(tx.clone());
        }
        let (reply_tx, reply_rx) = std::sync::mpsc::channel::<Reply>();
        let (req_tx, req_rx) = std::sync::mpsc::channel::<Request>();
        std::thread::spawn(move || {
            while let Ok(request) = req_rx.recv() {
                let reply = match request {
                    Request::Files { dir, history } => {
                        let files = transcript_history::scan_transcripts(&dir);
                        let records = TranscriptHistory::open(&history).entries();
                        let urls = files
                            .iter()
                            .map(|file| {
                                (
                                    file.path.clone(),
                                    transcript_history::source_url_for(&file.path, &records)
                                        .unwrap_or_default(),
                                )
                            })
                            .collect::<HashMap<_, _>>();
                        Reply::Files { files, urls }
                    }
                    Request::History(path) => {
                        Reply::History(TranscriptHistory::open(&path).entries())
                    }
                    Request::Cues(path) => Reply::Cues {
                        path: path.clone(),
                        cues: subtitle::parse_subtitles(&path.to_string_lossy()),
                    },
                    Request::ClearHistory(path) => Reply::HistoryCleared((|| {
                        TranscriptHistory::open(&path).clear();
                        Ok::<(), String>(())
                    })()),
                };
                if reply_tx.send(reply).is_err() {
                    return; // the panel is gone
                }
            }
        });
        self.worker_tx = Some(req_tx.clone());
        self.worker_rx = Some(reply_rx);
        Some(req_tx)
    }

    /// Apply worker replies. Called from the UI loop, never from paint.
    pub fn drain_replies(&mut self) {
        let Some(rx) = self.worker_rx.take() else {
            return;
        };
        // Requests are collected while the receiver is detached, then sent:
        // re-asking for cues needs `&mut self`, which the channel borrow
        // forbids.
        let mut follow_up_cues: Vec<PathBuf> = Vec::new();
        while let Ok(reply) = rx.try_recv() {
            self.busy = false;
            match reply {
                Reply::Files { files, urls } => {
                    self.files = Some(files);
                    self.urls = urls;
                    // The transcript open before the reload is re-read after
                    // it, so the cue list matches the new file contents.
                    if let Some(path) = self.cues_path.clone() {
                        follow_up_cues.push(path);
                    }
                }
                Reply::History(records) => self.history = Some(records),
                Reply::Cues { path, cues } => {
                    self.cues = Some(cues);
                    self.cues_path = Some(path);
                }
                Reply::HistoryCleared(Ok(())) => {
                    self.history = Some(Vec::new());
                    self.status = Some("history cleared".to_string());
                }
                Reply::HistoryCleared(Err(error)) => {
                    self.status = Some(format!("clear failed: {error}"));
                }
            }
        }
        self.worker_rx = Some(rx);
        for path in follow_up_cues {
            self.request_cues(path);
        }
    }

    /// Ask the worker for one transcript's cues.
    fn request_cues(&mut self, path: PathBuf) {
        let Some(tx) = self.ensure_worker() else {
            return;
        };
        let _ = tx.send(Request::Cues(path));
        self.busy = true;
    }

    /// Delete the history log on the worker thread.
    fn request_clear_history(&mut self, config_dir: &std::path::Path) {
        let Some(tx) = self.ensure_worker() else {
            return;
        };
        let _ = tx.send(Request::ClearHistory(
            config_dir.join(transcript_history::HISTORY_FILE_NAME),
        ));
        self.busy = true;
    }

    /// Paint the panel, returning what the player must do for it.
    pub fn paint(
        &mut self,
        ctx: &egui::Context,
        config_dir: &std::path::Path,
    ) -> Vec<TranscriptAction> {
        if !self.open {
            return Vec::new();
        }
        let mut actions = Vec::new();
        egui::SidePanel::left("transcripts")
            .resizable(true)
            .default_width(360.0)
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    ui.heading("Transcripts");
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui.button("Close").clicked() {
                            self.close();
                        }
                        if ui.button("Reload").clicked() {
                            self.files = None;
                            self.history = None;
                            self.load(config_dir);
                        }
                    });
                });
                ui.separator();

                ui.horizontal(|ui| {
                    for section in [Section::Files, Section::History] {
                        if ui
                            .selectable_label(self.section == section, section.label())
                            .clicked()
                        {
                            self.section = section;
                        }
                    }
                });
                ui.add(
                    egui::TextEdit::singleline(&mut self.search)
                        .hint_text("filter transcripts and history…")
                        .desired_width(f32::INFINITY),
                );
                ui.separator();

                if let Some(status) = self.status.clone() {
                    ui.weak(status);
                    ui.separator();
                }
                if self.busy {
                    ui.horizontal(|ui| {
                        ui.spinner();
                        ui.weak("reading transcript cache…");
                    });
                    ui.separator();
                }

                match self.section {
                    Section::Files => {
                        if let Some(action) = self.paint_files(ui) {
                            actions.push(action);
                        }
                    }
                    Section::History => self.paint_history(ui, config_dir),
                }
            });
        actions
    }

    /// The transcript list: file name, source, cue count, duration.
    fn paint_files(&mut self, ui: &mut egui::Ui) -> Option<TranscriptAction> {
        let Some(files) = &self.files else {
            ui.weak("no transcripts loaded");
            return None;
        };
        let files = files.clone();
        let query = self.search.trim().to_lowercase();
        let visible: Vec<&TranscriptFile> = files
            .iter()
            .filter(|file| {
                let url = self.urls.get(&file.path).cloned().unwrap_or_default();
                transcript_history::matches_query(file, &url, &query)
            })
            .collect();

        ui.horizontal(|ui| {
            ui.weak(format!("{} transcript(s) in the cache", visible.len()));
        });
        ui.separator();

        if visible.is_empty() {
            ui.weak(if query.is_empty() {
                "no transcripts yet — enabled streams are transcribed automatically"
            } else {
                "no transcript matches that filter"
            });
            return None;
        }

        // The list and its cues share the panel: pick a row, read the file.
        egui::ScrollArea::vertical()
            .id_salt("transcript_files")
            .max_height(180.0)
            .show(ui, |ui| {
                for file in &visible {
                    let selected = self.cues_path.as_ref() == Some(&file.path);
                    let url = self.urls.get(&file.path).cloned().unwrap_or_default();
                    let title = if url.is_empty() { file.name() } else { url };
                    if ui
                        .selectable_label(selected, format!("{title}  ({} cues)", file.cues))
                        .clicked()
                    {
                        self.request_cues(file.path.clone());
                    }
                }
            });

        ui.separator();
        let open_path = self.cues_path.clone()?;
        let mut attach = None;
        ui.horizontal(|ui| {
            ui.weak(format!(
                "{} · {} cues · {}",
                open_path
                    .file_name()
                    .map(|name| name.to_string_lossy().to_string())
                    .unwrap_or_default(),
                self.cues.as_ref().map(|cues| cues.len()).unwrap_or(0),
                self.cues
                    .as_ref()
                    .map(|cues| duration_label(cues))
                    .unwrap_or_default()
            ));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.button("Attach to player").clicked() {
                    attach = Some(TranscriptAction::Attach(open_path.clone()));
                }
            });
        });

        let cue_query = self.search.trim().to_lowercase();
        let Some(cues) = &self.cues else {
            ui.weak("loading cues…");
            return attach;
        };
        let matching: Vec<&SubtitleInfo> = cues
            .iter()
            .filter(|cue| cue_query.is_empty() || cue.text.to_lowercase().contains(&cue_query))
            .collect();
        egui::ScrollArea::vertical()
            .id_salt("transcript_cues")
            .show(ui, |ui| {
                for cue in matching {
                    ui.horizontal(|ui| {
                        ui.weak(stamp(cue.start));
                        ui.label(&cue.text);
                    });
                }
            });
        attach
    }

    /// The job log: source, profile, start, outcome.
    fn paint_history(&mut self, ui: &mut egui::Ui, config_dir: &std::path::Path) {
        let Some(records) = &self.history else {
            ui.weak("no history loaded");
            return;
        };
        let records = records.clone();
        let query = self.search.trim().to_lowercase();
        let visible: Vec<&TranscriptRecord> = records
            .iter()
            .filter(|record| {
                query.is_empty()
                    || record.url.to_lowercase().contains(&query)
                    || record
                        .path
                        .as_deref()
                        .unwrap_or_default()
                        .to_lowercase()
                        .contains(&query)
            })
            .collect();

        ui.horizontal(|ui| {
            ui.weak(format!("{} run(s) recorded", visible.len()));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.button("Clear log").clicked() {
                    self.request_clear_history(config_dir);
                }
            });
        });
        ui.separator();

        if visible.is_empty() {
            ui.weak("no transcription attempts recorded");
            return;
        }

        egui::ScrollArea::vertical()
            .id_salt("transcript_history")
            .show(ui, |ui| {
                for record in visible {
                    let stamp = chrono::DateTime::from_timestamp(record.started_at, 0)
                        .map(|time| time.format("%m-%d %H:%M").to_string())
                        .unwrap_or_default();
                    let elapsed = record
                        .status
                        .is_final()
                        .then(|| format!(" ({}s)", record.elapsed_secs().unwrap_or(0)))
                        .unwrap_or_default();
                    let label = format!("{}  {}{}", stamp, record.status.label(), elapsed);
                    let color = match record.status {
                        transcript_history::TranscriptStatus::Completed => {
                            ui.visuals().strong_text_color()
                        }
                        transcript_history::TranscriptStatus::Failed => ui.visuals().error_fg_color,
                        transcript_history::TranscriptStatus::Running => ui.visuals().warn_fg_color,
                        _ => ui.visuals().weak_text_color(),
                    };
                    ui.horizontal(|ui| {
                        ui.colored_label(color, label);
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            ui.weak(record.profile_label());
                        });
                    });
                    ui.weak(&record.url);
                    if let Some(error) = &record.error {
                        ui.colored_label(ui.visuals().error_fg_color, error);
                    }
                    ui.separator();
                }
            });
    }
}

/// One cue's start time as `H:MM:SS`, for a readable list.
fn stamp(seconds: f64) -> String {
    let total = seconds.max(0.0).round() as i64;
    format!(
        "{}:{:02}:{:02}",
        total / 3600,
        (total % 3600) / 60,
        total % 60
    )
}

/// Covered span of a transcript as `H:MM:SS`, from its last cue.
fn duration_label(cues: &[SubtitleInfo]) -> String {
    let end = cues.iter().map(|cue| cue.end).fold(0.0f64, f64::max);
    stamp(end)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cue(text: &str, start: f64, end: f64) -> SubtitleInfo {
        SubtitleInfo {
            text: text.to_string(),
            start,
            end,
        }
    }

    /// The pair the panel showed before this change read like a timestamp,
    /// which is what makes a cue list scannable: locate the line, then seek.
    #[test]
    fn stamps_read_as_hours_minutes_seconds() {
        assert_stamp(0.0, "0:00:00");
        assert_stamp(1.0, "0:00:01");
        assert_stamp(61.5, "0:01:02");
        assert_stamp(3725.0, "1:02:05");
        // Negative or nonsense input cannot render a backwards clock.
        assert_stamp(-3.0, "0:00:00");
    }

    fn assert_stamp(seconds: f64, expected: &str) {
        assert_eq!(stamp(seconds), expected, "stamp({seconds}) wrong");
    }

    #[test]
    fn duration_is_the_last_cue_not_the_longest_start() {
        // Sorted by start, the last cue is the late one: its end is the span.
        let cues = vec![cue("a", 0.0, 2.0), cue("b", 4.0, 3630.5)];
        assert_eq!(duration_label(&cues), "1:00:31");
        assert_eq!(duration_label(&[]), "0:00:00");
    }

    #[test]
    fn a_browser_starts_closed_and_toggles() {
        let dir =
            std::env::temp_dir().join(format!("livelink-transcripts-panel-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let mut panel = TranscriptBrowser::new();
        assert!(!panel.visible());
        panel.toggle(&dir);
        assert!(panel.visible());
        // Draining with no replies in flight is a no-op, not an error.
        panel.drain_replies();
        assert!(panel.visible());
        panel.close();
        assert!(!panel.visible());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
