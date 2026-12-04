use axum::{
  extract::{Path, State},
  http::{header, StatusCode},
  response::{IntoResponse, Json, Response},
  routing::{get, post},
  Router,
};
use serde::{Deserialize, Serialize};
use std::sync::Arc;

use crate::core::orchestrator::channel_ops::ChannelStatus;
use crate::core::orchestrator::Orchestrator;
use crate::core::state::StreamState;
use crate::player_ui::subtitle::{self, SubtitleInfo};
use crate::queue::queue::StreamSource;
use crate::services::holodex::QueryOptions;
use crate::services::transcript::TranscriptWorker;
use crate::services::transcript_history::{self, TranscriptRecord};

#[derive(Clone)]
struct AppState {
    orchestrator: Arc<Orchestrator>,
    /// Sends (screen, url) pairs to the transcription worker.
    transcribe_trigger: Option<tokio::sync::mpsc::UnboundedSender<(u32, String)>>,
    /// Gives the mobile companion access to the same cached transcript cue
    /// files the desktop player attaches.
    transcript_worker: Option<Arc<TranscriptWorker>>,
}

#[derive(Serialize)]
struct ScreenStatus {
    screen: u32,
    state: StreamState,
    active_streams: usize,
    max_streams: usize,
}

#[derive(Serialize)]
struct StatusResponse {
    screens: Vec<ScreenStatus>,
    total_active: usize,
    max_streams: usize,
}

/// One companion cue line. The text is intentionally not tokenized here:
/// the mobile client calls `/tokenize`, so furigana rules stay in one place.
#[derive(Serialize)]
struct CompanionCue {
    #[serde(flatten)]
    cue: SubtitleInfo,
}

/// Companion data for one screen: what is playing plus the transcript cues
/// already generated for it. The cue list is the same parse the desktop
/// subtitle panel consumes.
#[derive(Serialize)]
struct CompanionResponse {
    screen: u32,
    current: Option<ChannelStatus>,
    transcript_path: Option<String>,
    cues: Vec<CompanionCue>,
}

#[derive(Deserialize)]
pub struct ChannelPlayRequest {
    screen: u32,
    url: String,
}

#[derive(Deserialize)]
pub struct ChannelMoveRequest {
    from: u32,
    to: u32,
}

#[derive(Deserialize)]
pub struct TranscribeRequest {
    screen: u32,
    url: String,
}

/// Tokenize a subtitle line with readings and dictionary metadata.
///
/// Shared by the desktop reading panel and the mobile companion: both need
/// the same tokens (surface, reading, base, POS), so the tokenizer runs
/// server-side rather than being reimplemented per client.
#[derive(Deserialize)]
pub struct TokenizeRequest {
    text: String,
}

#[derive(Serialize)]
pub struct TokenizeResponse {
    tokens: Vec<crate::player_ui::reading::Token>,
    /// Whether the line contains Japanese at all; lets a client skip work.
    japanese: bool,
}

/// POST /tokenize — one tokenized line.
///
/// Segmentation runs on the blocking pool: it is CPU-bound, and the
/// tokenizer backend is process-global, so a slow call would stall the
/// reactor. Returns 503 when no backend could be built — furigana is not
/// configured — rather than an empty token list that looks like "the
/// dictionary found nothing".
async fn tokenize(
    Json(req): Json<TokenizeRequest>,
) -> Result<Json<TokenizeResponse>, (StatusCode, String)> {
    if !crate::player_ui::reading::tokenizer_ready() {
        return Err((
            StatusCode::SERVICE_UNAVAILABLE,
            "tokenizer unavailable: no ipadic and no mecab fallback".to_string(),
        ));
    }
    let text = req.text.clone();
    let tokens = tokio::task::spawn_blocking(move || {
        crate::player_ui::reading::tokenize_detailed(&text)
    })
    .await
    .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    Ok(Json(TokenizeResponse {
        tokens,
        japanese: crate::player_ui::reading::contains_japanese(&req.text),
    }))
}

#[derive(Deserialize)]
pub struct StartRequest {
    screen: u32,
}

#[derive(Deserialize)]
pub struct StopRequest {
    screen: u32,
}

#[derive(Deserialize)]
pub struct ClearWatchedRequest {
  pub screen: Option<u32>,
}

#[derive(Deserialize)]
pub struct QueryRequest {
  pub search: Option<String>,
  pub category: Option<String>,
  pub tag: Option<String>,
  pub video_type: Option<String>,
  pub status: Option<String>,
  pub platform: Option<String>,
  pub limit: Option<u32>,
}

/// One cached transcript file, with the source URL the cache name hides.
///
/// The cache path is a hash of the URL, so without the source a browser can
/// only show that hash — and no one recognises which stream that was.
#[derive(Serialize)]
struct TranscriptEntry {
    path: String,
    name: String,
    /// Source URL resolved from the history log, when it is known.
    url: Option<String>,
    bytes: u64,
    cues: usize,
    duration_secs: u64,
    preview: String,
    modified_secs: i64,
}

/// The transcript browser's answer: the cache contents plus the log.
#[derive(Serialize)]
struct TranscriptsResponse {
    transcripts: Vec<TranscriptEntry>,
    /// Newest first, one row per source.
    history: Vec<TranscriptRecord>,
    /// Directory the transcripts were read from, so a client can show it.
    dir: String,
}

/// GET /transcripts — every cached transcript and the transcription history.
///
/// The directory scan parses each file to count its cues, so it runs on the
/// blocking pool rather than the reactor.
async fn get_transcripts(
    State(state): State<AppState>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    let Some(worker) = &state.transcript_worker else {
        return Err((
            StatusCode::NOT_FOUND,
            "no transcript worker configured".to_string(),
        ));
    };
    let dir = worker.transcripts_dir().to_path_buf();
    let history_path = worker.config_dir().join(transcript_history::HISTORY_FILE_NAME);

    let (dir_display, files, records) = tokio::task::spawn_blocking(move || {
        let files = transcript_history::scan_transcripts(&dir);
        let records = transcript_history::TranscriptHistory::open(&history_path).entries();
        (dir.to_string_lossy().to_string(), files, records)
    })
    .await
    .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;

    let transcripts = files
        .into_iter()
        .map(|file| {
            let url = transcript_history::source_url_for(&file.path, &records);
            TranscriptEntry {
                path: file.path.to_string_lossy().to_string(),
                name: file.name(),
                url,
                bytes: file.bytes,
                cues: file.cues,
                duration_secs: file.duration_secs,
                preview: file.preview,
                modified_secs: file.modified_secs,
            }
        })
        .collect::<Vec<_>>();

    Ok(Json(serde_json::to_value(TranscriptsResponse {
        transcripts,
        history: records,
        dir: dir_display,
    })
    .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?))
}

#[derive(Serialize)]
struct QueueInfo {
    screen: u32,
    count: usize,
    watched_count: usize,
}

async fn get_status(State(state): State<AppState>) -> Json<StatusResponse> {
    // Derived from config, not a literal: a run configured for three screens
    // must report three, and the cap the caller sees has to be the one the
    // orchestrator actually enforces (otherwise the UI gates "start" on a
    // number that is not the real limit).
    let active = state.orchestrator.count_active_streams();
    let max_streams = state.orchestrator.config.max_streams;
    let mut screens = Vec::new();
    for screen_config in &state.orchestrator.config.screens {
        screens.push(ScreenStatus {
            screen: screen_config.screen,
            state: state
                .orchestrator
                .get_state(screen_config.screen)
                .await
                .unwrap_or(StreamState::Idle),
            active_streams: active,
            max_streams,
        });
    }

    Json(StatusResponse {
        screens,
        total_active: active,
        max_streams,
    })
}

async fn start_stream(
    State(state): State<AppState>,
    Json(req): Json<StartRequest>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    state
        .orchestrator
        .start_stream(req.screen)
        .await
        .map_err(|e| {
            tracing::error!(screen = req.screen, error = %e, "start stream failed");
            (StatusCode::INTERNAL_SERVER_ERROR, e)
        })?;

    Ok(Json(serde_json::json!({
        "success": true,
        "screen": req.screen
    })))
}

async fn channel_next(
    State(state): State<AppState>,
    Json(req): Json<StartRequest>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    state
        .orchestrator
        .next_channel(req.screen)
        .await
        .map_err(|e| {
            tracing::warn!(screen = req.screen, error = %e, "next channel failed");
            (StatusCode::CONFLICT, e)
        })?;
    Ok(Json(serde_json::json!({ "success": true, "screen": req.screen })))
}

async fn channel_prev(
    State(state): State<AppState>,
    Json(req): Json<StartRequest>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    state
        .orchestrator
        .prev_channel(req.screen)
        .await
        .map_err(|e| {
            tracing::warn!(screen = req.screen, error = %e, "prev channel failed");
            (StatusCode::CONFLICT, e)
        })?;
    Ok(Json(serde_json::json!({ "success": true, "screen": req.screen })))
}

async fn channel_play(
    State(state): State<AppState>,
    Json(req): Json<ChannelPlayRequest>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    state
        .orchestrator
        .play_channel(req.screen, &req.url)
        .await
        .map_err(|e| (StatusCode::CONFLICT, e))?;
    Ok(Json(
        serde_json::json!({ "success": true, "screen": req.screen, "url": req.url }),
    ))
}

async fn channel_move(
    State(state): State<AppState>,
    Json(req): Json<ChannelMoveRequest>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    state
        .orchestrator
        .move_stream(req.from, req.to)
        .await
        .map_err(|e| (StatusCode::CONFLICT, e))?;
    Ok(Json(
        serde_json::json!({ "success": true, "from": req.from, "to": req.to }),
    ))
}

/// Queue a stream for transcription now.
async fn transcribe(
    State(state): State<AppState>,
    Json(req): Json<TranscribeRequest>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    match &state.transcribe_trigger {
        Some(trigger) => trigger
            .send((req.screen, req.url.clone()))
            .map_err(|_| (StatusCode::SERVICE_UNAVAILABLE, "transcription worker stopped".to_string()))?,
        None => {
            return Err((
                StatusCode::SERVICE_UNAVAILABLE,
                "transcription not configured".to_string(),
            ))
        }
    }
    Ok(Json(
        serde_json::json!({ "success": true, "screen": req.screen, "url": req.url }),
    ))
}

/// Current channel and full queue of a screen, for the player's channel panel.
async fn get_channels(
    State(state): State<AppState>,
    Path(screen): Path<u32>,
) -> Json<serde_json::Value> {
    let current = state.orchestrator.current_channel(screen).await;
    let queue = {
        let queues = state.orchestrator.get_queue();
        let queues = queues.lock().await;
        queues
            .get_queue(screen)
            .map(|q| q.sources().to_vec())
            .unwrap_or_default()
    };
    Json(serde_json::json!({
        "screen": screen,
        "current": current,
        "queue": queue,
    }))
}

/// Companion data for one screen: current channel plus transcript cues.
///
/// The cue parse uses the same subtitle parser as the desktop subtitle panel,
/// so the mobile companion never reimplements SRT/ASS/VTT handling. Text is
/// left untokenized; the client calls `/tokenize` for furigana.
async fn companion(
    State(state): State<AppState>,
    Path(screen): Path<u32>,
) -> Json<CompanionResponse> {
    let current = state.orchestrator.current_channel(screen).await;
    let mut transcript_path = None;
    let mut cues = Vec::new();

    if let Some(current) = &current {
        if let Some(worker) = &state.transcript_worker {
            if let Some(path) = worker.cached_srt(&current.url) {
                transcript_path = Some(path.to_string_lossy().to_string());
                let parse_path = path;
                let parsed = tokio::task::spawn_blocking(move || {
                    subtitle::parse_subtitles(&parse_path.to_string_lossy())
                })
                .await
                .unwrap_or_default();
                cues = parsed.into_iter().map(|cue| CompanionCue { cue }).collect();
            }
        }
    }

    Json(CompanionResponse {
        screen,
        current,
        transcript_path,
        cues,
    })
}

async fn stop_stream(
    State(state): State<AppState>,
    Json(req): Json<StopRequest>,
) -> Result<Json<serde_json::Value>, StatusCode> {
    state
        .orchestrator
        .stop_stream(req.screen)
        .await
        .map_err(|_e| StatusCode::INTERNAL_SERVER_ERROR)?;

    Ok(Json(serde_json::json!({
        "success": true,
        "screen": req.screen
    })))
}

async fn clear_watched(
    State(state): State<AppState>,
    Json(req): Json<ClearWatchedRequest>,
) -> Result<Json<serde_json::Value>, StatusCode> {
    match req.screen {
        Some(screen) => {
            state.orchestrator.clear_watched(screen).await;
            Ok(Json(serde_json::json!({
                "success": true,
                "message": format!("Cleared watched history for screen {}", screen)
            })))
        }
        None => {
            state.orchestrator.clear_all_watched().await;
            Ok(Json(serde_json::json!({
                "success": true,
                "message": "Cleared all watched history"
            })))
        }
    }
}

async fn get_streams(
  State(state): State<AppState>,
) -> Json<serde_json::Value> {
  let streams = state.orchestrator.fetch_all_streams_internal().await;
  let mut result = serde_json::Map::new();
  for stream in streams {
    let platform = stream.platform.clone().unwrap_or_else(|| "unknown".to_string());
    let entry = result.entry(platform).or_insert_with(|| serde_json::json!([]));
    if let Some(arr) = entry.as_array_mut() {
      arr.push(serde_json::json!({
        "url": stream.url,
        "title": stream.title,
        "platform": stream.platform,
        "channel_id": stream.channel_id,
        "channel": stream.channel,
        "viewer_count": stream.viewer_count,
        "is_live": stream.is_live,
      }));
    }
  }
  Json(serde_json::Value::Object(result))
}

async fn get_favorites(
  State(state): State<AppState>,
) -> Json<serde_json::Value> {
  let favorites = state.orchestrator.get_favorite_channels();
  Json(serde_json::json!({
    "twitch": favorites.twitch.default,
    "youtube": favorites.youtube.default,
    "holodex": favorites.holodex.default,
    "kick": favorites.kick.default,
    "niconico": favorites.niconico.default,
    "bilibili": favorites.bilibili.default,
    "facebook": favorites.facebook.default,
  }))
}

async fn get_watched(
  State(state): State<AppState>,
) -> Json<serde_json::Value> {
  let queue_arc = state.orchestrator.get_queue();
  let queue_service = queue_arc.lock().await;
  let mut all_watched = Vec::new();
  for (screen, queue) in queue_service.get_all_queues() {
    for source in queue.sources() {
      if queue.is_watched(source) {
        all_watched.push(serde_json::json!({
          "screen": screen,
          "url": source.url,
          "title": source.title,
        }));
      }
    }
  }
  Json(serde_json::json!({
    "watched": all_watched,
    "count": all_watched.len()
  }))
}

async fn get_queues(
  State(state): State<AppState>,
) -> Json<serde_json::Value> {
  let queue_arc = state.orchestrator.get_queue();
  let queue_service = queue_arc.lock().await;
  let queues: Vec<QueueInfo> = queue_service
    .get_all_queues()
    .iter()
    .map(|(screen, q)| QueueInfo {
      screen: *screen,
      count: q.len(),
      watched_count: q.get_watched_count(),
    })
    .collect();

  Json(serde_json::json!({
    "queues": queues
  }))
}

async fn get_organizations(
  State(state): State<AppState>,
) -> Json<serde_json::Value> {
  let orgs = state.orchestrator.config.favorite_channels.holodex.default
    .iter()
    .map(|ch| ch.name.clone())
    .collect::<std::collections::HashSet<_>>()
    .into_iter()
    .collect::<Vec<_>>();
  Json(serde_json::json!(orgs))
}

async fn get_filters(
  State(state): State<AppState>,
) -> Json<serde_json::Value> {
  let filters = &state.orchestrator.config.filters;
  Json(serde_json::json!({
    "enabled": filters.enabled,
    "mode": filters.mode,
    "channel_names": filters.channel_names,
    "title_patterns": filters.title_patterns,
    "exclude_platforms": filters.exclude_platforms,
    "filter_members_only": filters.filter_members_only,
  }))
}

async fn get_screens(
  State(state): State<AppState>,
) -> Json<serde_json::Value> {
  let mut screens = Vec::new();
  for screen_config in &state.orchestrator.config.screens {
    let screen_state = state.orchestrator.get_state(screen_config.screen).await.unwrap_or(StreamState::Idle);
    let enabled = state.orchestrator.is_screen_enabled(screen_config.screen).await;
    screens.push(serde_json::json!({
      "screen": screen_config.screen,
      "enabled": enabled,
      "state": format!("{:?}", screen_state),
      "sources": screen_config.sources.iter().map(|s| s.type_.clone()).collect::<Vec<_>>(),
    }));
  }
  Json(serde_json::json!({ "screens": screens }))
}

async fn health_check() -> Json<serde_json::Value> {
  Json(serde_json::json!({ "status": "ok", "timestamp": chrono::Utc::now().timestamp() }))
}

#[derive(Deserialize)]
pub struct QueueAddRequest {
  pub screen: u32,
  pub url: String,
  pub title: Option<String>,
}

async fn queue_add(
  State(state): State<AppState>,
  Json(req): Json<QueueAddRequest>,
) -> Result<Json<serde_json::Value>, StatusCode> {
  let source = StreamSource {
    url: req.url,
    title: req.title,
    ..Default::default()
  };
  state.orchestrator.set_queue(req.screen, vec![source]).await;
  Ok(Json(serde_json::json!({ "success": true })))
}

async fn queue_clear(
  State(state): State<AppState>,
  Json(req): Json<StartRequest>,
) -> Result<Json<serde_json::Value>, StatusCode> {
  state.orchestrator.get_queue().lock().await.clear_queue(req.screen);
  Ok(Json(serde_json::json!({ "success": true })))
}

async fn stop_all(
  State(state): State<AppState>,
) -> Json<serde_json::Value> {
  let _ = state.orchestrator.stop_all_players().await;
  Json(serde_json::json!({ "success": true }))
}

async fn watched_clear(
  State(state): State<AppState>,
  Json(req): Json<ClearWatchedRequest>,
) -> Result<Json<serde_json::Value>, StatusCode> {
  match req.screen {
    Some(screen) => {
      state.orchestrator.clear_watched(screen).await;
      Ok(Json(serde_json::json!({
        "success": true,
        "message": format!("Cleared watched history for screen {}", screen)
      })))
    }
    None => {
      state.orchestrator.clear_all_watched().await;
      Ok(Json(serde_json::json!({
        "success": true,
        "message": "Cleared all watched history"
      })))
    }
  }
}

async fn refresh(
  State(state): State<AppState>,
) -> Json<serde_json::Value> {
  let _ = state.orchestrator.refresh_all_queues().await;
  Json(serde_json::json!({ "success": true }))
}

async fn save_config(
  State(state): State<AppState>,
) -> Result<Json<serde_json::Value>, StatusCode> {
  if state.orchestrator.save_config("config").is_err() {
    return Err(StatusCode::INTERNAL_SERVER_ERROR);
  }
  Ok(Json(serde_json::json!({ "success": true })))
}

#[derive(Deserialize)]
pub struct ScreenToggleRequest {
  pub screen: u32,
}

async fn screen_enable(
  State(state): State<AppState>,
  Json(req): Json<ScreenToggleRequest>,
) -> Json<serde_json::Value> {
  state.orchestrator.enable_screen(req.screen).await;
  let _ = state.orchestrator.start_stream(req.screen).await;
  Json(serde_json::json!({ "success": true, "enabled": true }))
}

async fn screen_disable(
  State(state): State<AppState>,
  Json(req): Json<ScreenToggleRequest>,
) -> Json<serde_json::Value> {
  state.orchestrator.disable_screen(req.screen).await;
  let _ = state.orchestrator.stop_stream(req.screen).await;
  Json(serde_json::json!({ "success": true, "enabled": false }))
}

async fn screen_toggle(
  State(state): State<AppState>,
  Json(req): Json<ScreenToggleRequest>,
) -> Json<serde_json::Value> {
  let enabled = state.orchestrator.is_screen_enabled(req.screen).await;
  if enabled {
    state.orchestrator.disable_screen(req.screen).await;
    let _ = state.orchestrator.stop_stream(req.screen).await;
  } else {
    state.orchestrator.enable_screen(req.screen).await;
    let _ = state.orchestrator.start_stream(req.screen).await;
  }
  Json(serde_json::json!({ "success": true, "enabled": !enabled }))
}

async fn query_streams(
  State(state): State<AppState>,
  Json(req): Json<QueryRequest>,
) -> Result<Json<serde_json::Value>, StatusCode> {
  let options = QueryOptions {
    search: req.search,
    category: req.category,
    tag: req.tag,
    video_type: req.video_type,
    status: req.status,
    platform: req.platform,
    limit: req.limit,
  };

  match state.orchestrator.query_streams(options).await {
    Ok(streams) => {
      let results: Vec<serde_json::Value> = streams
        .iter()
        .map(|s| {
          serde_json::json!({
            "url": s.url,
            "title": s.title,
            "platform": s.platform,
            "channel_id": s.channel_id,
            "channel": s.channel,
            "viewer_count": s.viewer_count,
            "is_live": s.is_live,
          })
        })
        .collect();

      Ok(Json(serde_json::json!({
        "success": true,
        "count": results.len(),
        "results": results
      })))
    }
    Err(_e) => Err(StatusCode::NOT_FOUND),
  }
}

/// The web front end: one page plus one script, both embedded.
async fn ui_index() -> Response {
  (
    [(header::CONTENT_TYPE, "text/html; charset=utf-8")],
    crate::api::assets::INDEX_HTML,
  )
    .into_response()
}

async fn ui_app_js() -> Response {
  (
    [(header::CONTENT_TYPE, "text/javascript; charset=utf-8")],
    crate::api::assets::APP_JS,
  )
    .into_response()
}

/// The Android home-screen manifest.
async fn ui_manifest() -> Response {
  (
    [(header::CONTENT_TYPE, "application/manifest+json; charset=utf-8")],
    crate::api::assets::MANIFEST_JSON,
  )
    .into_response()
}

/// The phone home-screen icon referenced by the manifest.
async fn ui_icon() -> Response {
  (
    [(header::CONTENT_TYPE, "image/svg+xml; charset=utf-8")],
    crate::api::assets::ICON_SVG,
  )
    .into_response()
}

/// Android launcher icon, 192px.
async fn ui_icon_192() -> Response {
  (
    [(header::CONTENT_TYPE, "image/png")],
    crate::api::assets::ICON_192_PNG,
  )
    .into_response()
}

/// Android launcher icon, 512px.
async fn ui_icon_512() -> Response {
  (
    [(header::CONTENT_TYPE, "image/png")],
    crate::api::assets::ICON_512_PNG,
  )
    .into_response()
}

/// The remote's service worker.
async fn ui_service_worker() -> Response {
  (
    [(header::CONTENT_TYPE, "text/javascript; charset=utf-8")],
    crate::api::assets::SERVICE_WORKER_JS,
  )
    .into_response()
}

pub fn create_router(
    orchestrator: Arc<Orchestrator>,
    transcribe_trigger: Option<tokio::sync::mpsc::UnboundedSender<(u32, String)>>,
    transcript_worker: Option<Arc<TranscriptWorker>>,
) -> Router {
  let app_state = AppState {
    orchestrator,
    transcribe_trigger,
    transcript_worker,
  };

  Router::new()
    // The web front end, served by the same server as the API it drives.
    .route("/", get(ui_index))
    .route("/app.js", get(ui_app_js))
    .route("/manifest.webmanifest", get(ui_manifest))
    .route("/icon.svg", get(ui_icon))
    .route("/icon-192.png", get(ui_icon_192))
    .route("/icon-512.png", get(ui_icon_512))
    .route("/service-worker.js", get(ui_service_worker))
    .route("/index.html", get(ui_index))
    .route("/status", get(get_status))
    .route("/streams", get(get_streams))
    .route("/favorites", get(get_favorites))
    .route("/watched", get(get_watched))
    .route("/organizations", get(get_organizations))
    .route("/filters", get(get_filters))
    .route("/screens", get(get_screens))
    .route("/companion/:screen", get(companion))
    .route("/transcripts", get(get_transcripts))
    .route("/health", get(health_check))
    .route("/stream/start", post(start_stream))
    .route("/stream/stop", post(stop_stream))
    .route("/stream/stop-all", post(stop_all))
    .route("/channel/next", post(channel_next))
    .route("/channel/prev", post(channel_prev))
    .route("/channel/play", post(channel_play))
    .route("/channel/move", post(channel_move))
    .route("/channels/:screen", get(get_channels))
    .route("/transcribe", post(transcribe))
    .route("/tokenize", post(tokenize))
    .route("/queue/add", post(queue_add))
    .route("/queue/clear", post(queue_clear))
    .route("/queue/clear-watched", post(clear_watched))
    .route("/queues", get(get_queues))
    .route("/watched/clear", post(watched_clear))
    .route("/refresh", post(refresh))
    .route("/save", post(save_config))
    .route("/screen/enable", post(screen_enable))
    .route("/screen/disable", post(screen_disable))
    .route("/screen/toggle", post(screen_toggle))
    .route("/query", post(query_streams))
    .with_state(app_state)
}