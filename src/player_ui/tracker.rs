//! Optional AniList and MyAnimeList synchronization for local series.

use std::time::Duration;

use reqwest::blocking::Client;
use serde_json::{json, Value};

use super::library::{EpisodeStatus, SeriesProgress};

const ANILIST_ENDPOINT: &str = "https://graphql.anilist.co";
const MAL_ENDPOINT: &str = "https://api.myanimelist.net/v2";

/// Remote anime tracker.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrackerService {
    AniList,
    MyAnimeList,
}

impl TrackerService {
    /// Display name.
    pub fn label(self) -> &'static str {
        match self {
            Self::AniList => "AniList",
            Self::MyAnimeList => "MyAnimeList",
        }
    }
}

/// Credentials used by remote tracker clients.
#[derive(Debug, Clone, Default)]
pub struct TrackerCredentials {
    pub anilist_token: String,
    pub mal_client_id: String,
    pub mal_token: String,
}

impl TrackerCredentials {
    /// Build credentials from player settings, with environment overrides.
    pub fn from_player_settings(settings: &super::settings::PlayerUiSettings) -> Self {
        let env_value = |name: &str| {
            std::env::var(name)
                .ok()
                .map(|value| value.trim().to_string())
                .filter(|value| !value.is_empty())
        };
        Self {
            anilist_token: env_value("LIVELINK_ANILIST_TOKEN")
                .unwrap_or_else(|| settings.anilist_token.trim().to_string()),
            mal_client_id: env_value("LIVELINK_MAL_CLIENT_ID")
                .unwrap_or_else(|| settings.mal_client_id.trim().to_string()),
            mal_token: env_value("LIVELINK_MAL_TOKEN")
                .unwrap_or_else(|| settings.mal_token.trim().to_string()),
        }
    }

    /// True when AniList can write list entries.
    pub fn can_write_anilist(&self) -> bool {
        !self.anilist_token.trim().is_empty()
    }

    /// True when MyAnimeList can search titles.
    pub fn can_read_mal(&self) -> bool {
        !self.mal_client_id.trim().is_empty()
    }

    /// True when MyAnimeList can write list entries.
    pub fn can_write_mal(&self) -> bool {
        self.can_read_mal() && !self.mal_token.trim().is_empty()
    }
}

/// One anime returned by remote title search.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteMedia {
    pub service: TrackerService,
    pub media_id: i64,
    pub title: String,
}

/// One remote anime-list entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteListEntry {
    pub service: TrackerService,
    pub media_id: i64,
    pub title: String,
    pub progress: usize,
    pub status: EpisodeStatus,
    pub updated_at: Option<i64>,
}

/// Remote state for one linked series.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteSeriesState {
    pub service: TrackerService,
    pub media_id: i64,
    pub title: String,
    pub progress: usize,
    pub status: EpisodeStatus,
}

/// Search AniList titles.
pub fn search_anilist(
    query: &str,
    credentials: &TrackerCredentials,
) -> Result<Vec<RemoteMedia>, String> {
    let query = query.trim();
    if query.is_empty() {
        return Ok(Vec::new());
    }
    let body = json!({
        "query": r#"
            query ($search: String) {
              Page(page: 1, perPage: 10) {
                media(search: $search, type: ANIME) {
                  id
                  title { romaji english native }
                }
              }
            }
        "#,
        "variables": { "search": query }
    });
    let value = graphql_request(body, &credentials.anilist_token)?;
    let media = value
        .get("data")
        .and_then(|data| data.get("Page"))
        .and_then(|page| page.get("media"))
        .and_then(Value::as_array)
        .ok_or_else(|| "AniList search returned no media list".to_string())?;
    Ok(media.iter().filter_map(parse_anilist_media).collect())
}

/// Search MyAnimeList titles.
pub fn search_mal(
    query: &str,
    credentials: &TrackerCredentials,
) -> Result<Vec<RemoteMedia>, String> {
    let query = query.trim();
    if query.is_empty() {
        return Ok(Vec::new());
    }
    if !credentials.can_read_mal() {
        return Err("MyAnimeList client ID is not configured".to_string());
    }
    let client = http_client()?;
    let response = client
        .get(format!("{MAL_ENDPOINT}/anime"))
        .query(&[("q", query), ("limit", "10"), ("fields", "id,title")])
        .header("X-MAL-CLIENT-ID", credentials.mal_client_id.trim())
        .send()
        .map_err(|error| format!("MyAnimeList search failed: {error}"))?;
    let status = response.status();
    let body = response
        .text()
        .map_err(|error| format!("MyAnimeList search response failed: {error}"))?;
    if !status.is_success() {
        return Err(format!(
            "MyAnimeList search returned {status}: {}",
            response_error(&body)
        ));
    }
    let value: Value = serde_json::from_str(&body)
        .map_err(|error| format!("invalid MyAnimeList search response: {error}"))?;
    Ok(parse_mal_search(&value))
}

/// Fetch authenticated AniList list entries.
pub fn pull_anilist(credentials: &TrackerCredentials) -> Result<Vec<RemoteListEntry>, String> {
    if !credentials.can_write_anilist() {
        return Err("AniList token is not configured".to_string());
    }
    let body = json!({
        "query": r#"
            query {
              Viewer {
                id
                name
                mediaListCollection(type: ANIME) {
                  lists {
                    entries {
                      media {
                        id
                        title { romaji english native }
                      }
                      status
                      progress
                      updatedAt
                    }
                  }
                }
              }
            }
        "#
    });
    let value = graphql_request(body, &credentials.anilist_token)?;
    Ok(parse_anilist_list(&value))
}

/// Fetch authenticated MyAnimeList list entries.
pub fn pull_mal(credentials: &TrackerCredentials) -> Result<Vec<RemoteListEntry>, String> {
    if !credentials.can_read_mal() {
        return Err("MyAnimeList client ID is not configured".to_string());
    }
    let client = http_client()?;
    let mut request = client
        .get(format!("{MAL_ENDPOINT}/users/@me/animelist"))
        .query(&[
            ("fields", "list_status"),
            ("limit", "1000"),
            ("sort", "list_updated_at"),
        ])
        .header("X-MAL-CLIENT-ID", credentials.mal_client_id.trim());
    if !credentials.mal_token.trim().is_empty() {
        request = request.bearer_auth(credentials.mal_token.trim());
    }
    let response = request
        .send()
        .map_err(|error| format!("MyAnimeList list request failed: {error}"))?;
    let status = response.status();
    let body = response
        .text()
        .map_err(|error| format!("MyAnimeList list response failed: {error}"))?;
    if !status.is_success() {
        return Err(format!(
            "MyAnimeList list returned {status}: {}",
            response_error(&body)
        ));
    }
    let value: Value = serde_json::from_str(&body)
        .map_err(|error| format!("invalid MyAnimeList list response: {error}"))?;
    Ok(parse_mal_list(&value))
}

/// Push one local series summary to a remote tracker.
pub fn push_series(
    service: TrackerService,
    media_id: i64,
    title: &str,
    summary: &SeriesProgress,
    credentials: &TrackerCredentials,
) -> Result<RemoteSeriesState, String> {
    match service {
        TrackerService::AniList => push_anilist(media_id, title, summary, credentials),
        TrackerService::MyAnimeList => push_mal(media_id, title, summary, credentials),
    }
}

fn push_anilist(
    media_id: i64,
    title: &str,
    summary: &SeriesProgress,
    credentials: &TrackerCredentials,
) -> Result<RemoteSeriesState, String> {
    if !credentials.can_write_anilist() {
        return Err("AniList token is not configured".to_string());
    }
    let status = anilist_status(summary.status);
    let body = json!({
        "query": r#"
            mutation ($mediaId: Int, $status: MediaListStatus, $progress: Int) {
              SaveMediaListEntry(
                mediaId: $mediaId,
                status: $status,
                progress: $progress
              ) {
                id
                status
                progress
              }
            }
        "#,
        "variables": {
            "mediaId": media_id,
            "status": status,
            "progress": summary.watched_episodes
        }
    });
    let value = graphql_request(body, &credentials.anilist_token)?;
    let entry = value
        .get("data")
        .and_then(|data| data.get("SaveMediaListEntry"))
        .ok_or_else(|| "AniList did not return saved list entry".to_string())?;
    let progress = entry
        .get("progress")
        .and_then(Value::as_u64)
        .unwrap_or(summary.watched_episodes as u64) as usize;
    let saved_status = entry
        .get("status")
        .and_then(Value::as_str)
        .map(parse_anilist_status)
        .unwrap_or(summary.status);
    Ok(RemoteSeriesState {
        service: TrackerService::AniList,
        media_id,
        title: title.to_string(),
        progress,
        status: saved_status,
    })
}

fn push_mal(
    media_id: i64,
    title: &str,
    summary: &SeriesProgress,
    credentials: &TrackerCredentials,
) -> Result<RemoteSeriesState, String> {
    if !credentials.can_write_mal() {
        return Err("MyAnimeList client ID or token is not configured".to_string());
    }
    let client = http_client()?;
    let response = client
        .patch(format!("{MAL_ENDPOINT}/anime/{media_id}/my_list_status"))
        .header("X-MAL-CLIENT-ID", credentials.mal_client_id.trim())
        .bearer_auth(credentials.mal_token.trim())
        .form(&[
            ("status", mal_status(summary.status)),
            (
                "num_watched_episodes",
                &summary.watched_episodes.to_string(),
            ),
        ])
        .send()
        .map_err(|error| format!("MyAnimeList update failed: {error}"))?;
    let status = response.status();
    let body = response
        .text()
        .map_err(|error| format!("MyAnimeList update response failed: {error}"))?;
    if !status.is_success() {
        return Err(format!(
            "MyAnimeList update returned {status}: {}",
            response_error(&body)
        ));
    }
    let value: Value = serde_json::from_str(&body)
        .map_err(|error| format!("invalid MyAnimeList update response: {error}"))?;
    let saved_status = value
        .get("status")
        .and_then(Value::as_str)
        .map(parse_mal_status)
        .unwrap_or(summary.status);
    let progress = value
        .get("num_episodes_watched")
        .and_then(Value::as_u64)
        .unwrap_or(summary.watched_episodes as u64) as usize;
    Ok(RemoteSeriesState {
        service: TrackerService::MyAnimeList,
        media_id,
        title: title.to_string(),
        progress,
        status: saved_status,
    })
}

fn graphql_request(body: Value, token: &str) -> Result<Value, String> {
    let client = http_client()?;
    let mut request = client.post(ANILIST_ENDPOINT).json(&body);
    if !token.trim().is_empty() {
        request = request.bearer_auth(token.trim());
    }
    let response = request
        .send()
        .map_err(|error| format!("AniList request failed: {error}"))?;
    let status = response.status();
    let text = response
        .text()
        .map_err(|error| format!("AniList response failed: {error}"))?;
    if !status.is_success() {
        return Err(format!(
            "AniList returned {status}: {}",
            response_error(&text)
        ));
    }
    let value: Value = serde_json::from_str(&text)
        .map_err(|error| format!("invalid AniList response: {error}"))?;
    validate_graphql_response(&value)?;
    Ok(value)
}

fn validate_graphql_response(value: &Value) -> Result<(), String> {
    let Some(errors) = value.get("errors").and_then(Value::as_array) else {
        return Ok(());
    };
    if errors.is_empty() {
        return Ok(());
    }
    let messages = errors
        .iter()
        .filter_map(|error| error.get("message").and_then(Value::as_str))
        .collect::<Vec<_>>()
        .join("; ");
    Err(format!(
        "AniList error: {}",
        if messages.is_empty() {
            "unknown GraphQL error".to_string()
        } else {
            messages
        }
    ))
}

fn http_client() -> Result<Client, String> {
    Client::builder()
        .user_agent("LiveLink/0.1")
        .timeout(Duration::from_secs(15))
        .connect_timeout(Duration::from_secs(8))
        .build()
        .map_err(|error| format!("failed to build tracker client: {error}"))
}

fn response_error(body: &str) -> String {
    serde_json::from_str::<Value>(body)
        .ok()
        .and_then(|value| {
            value
                .get("message")
                .and_then(Value::as_str)
                .map(str::to_string)
                .or_else(|| {
                    value
                        .get("error")
                        .and_then(Value::as_str)
                        .map(str::to_string)
                })
        })
        .unwrap_or_else(|| body.chars().take(240).collect())
}

fn parse_anilist_media(value: &Value) -> Option<RemoteMedia> {
    let media_id = value.get("id")?.as_i64()?;
    let title_value = value.get("title")?;
    let title = title_value
        .get("english")
        .and_then(Value::as_str)
        .filter(|title| !title.is_empty())
        .or_else(|| title_value.get("romaji").and_then(Value::as_str))
        .or_else(|| title_value.get("native").and_then(Value::as_str))
        .unwrap_or("Untitled");
    Some(RemoteMedia {
        service: TrackerService::AniList,
        media_id,
        title: title.to_string(),
    })
}

fn parse_mal_search(value: &Value) -> Vec<RemoteMedia> {
    value
        .get("data")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|entry| {
            let node = entry.get("node")?;
            let media_id = node.get("id")?.as_i64()?;
            let title = node.get("title")?.as_str()?;
            Some(RemoteMedia {
                service: TrackerService::MyAnimeList,
                media_id,
                title: title.to_string(),
            })
        })
        .collect()
}

fn parse_anilist_list(value: &Value) -> Vec<RemoteListEntry> {
    value
        .get("data")
        .and_then(|data| data.get("Viewer"))
        .and_then(|viewer| viewer.get("mediaListCollection"))
        .and_then(|collection| collection.get("lists"))
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|list| list.get("entries").and_then(Value::as_array))
        .flatten()
        .filter_map(|entry| {
            let media = entry.get("media")?;
            let media_id = media.get("id")?.as_i64()?;
            let title_value = media.get("title")?;
            let title = title_value
                .get("english")
                .and_then(Value::as_str)
                .filter(|title| !title.is_empty())
                .or_else(|| title_value.get("romaji").and_then(Value::as_str))
                .or_else(|| title_value.get("native").and_then(Value::as_str))
                .unwrap_or("Untitled");
            let progress = entry.get("progress").and_then(Value::as_u64).unwrap_or(0) as usize;
            let status = entry
                .get("status")
                .and_then(Value::as_str)
                .map(parse_anilist_status)
                .unwrap_or(EpisodeStatus::Planned);
            let updated_at = entry.get("updatedAt").and_then(Value::as_i64);
            Some(RemoteListEntry {
                service: TrackerService::AniList,
                media_id,
                title: title.to_string(),
                progress,
                status,
                updated_at,
            })
        })
        .collect()
}

fn parse_mal_list(value: &Value) -> Vec<RemoteListEntry> {
    value
        .get("data")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|entry| {
            let node = entry.get("node")?;
            let media_id = node.get("id")?.as_i64()?;
            let title = node.get("title")?.as_str()?;
            let list_status = entry.get("list_status");
            let progress = list_status
                .and_then(|status| {
                    status
                        .get("num_episodes_watched")
                        .or_else(|| status.get("num_watched_episodes"))
                })
                .and_then(Value::as_u64)
                .unwrap_or(0) as usize;
            let status = list_status
                .and_then(|status| status.get("status"))
                .and_then(Value::as_str)
                .map(parse_mal_status)
                .unwrap_or(EpisodeStatus::Planned);
            let updated_at = list_status
                .and_then(|status| status.get("updated_at"))
                .and_then(Value::as_str)
                .and_then(parse_mal_timestamp);
            Some(RemoteListEntry {
                service: TrackerService::MyAnimeList,
                media_id,
                title: title.to_string(),
                progress,
                status,
                updated_at,
            })
        })
        .collect()
}

fn parse_mal_timestamp(value: &str) -> Option<i64> {
    chrono::DateTime::parse_from_rfc3339(value)
        .ok()
        .map(|timestamp| timestamp.timestamp())
}

fn anilist_status(status: EpisodeStatus) -> &'static str {
    match status {
        EpisodeStatus::Planned => "PLANNING",
        EpisodeStatus::Watching => "CURRENT",
        EpisodeStatus::Watched => "COMPLETED",
        EpisodeStatus::Dropped => "DROPPED",
    }
}

fn mal_status(status: EpisodeStatus) -> &'static str {
    match status {
        EpisodeStatus::Planned => "plan_to_watch",
        EpisodeStatus::Watching => "watching",
        EpisodeStatus::Watched => "completed",
        EpisodeStatus::Dropped => "dropped",
    }
}

fn parse_anilist_status(status: &str) -> EpisodeStatus {
    match status.to_ascii_uppercase().as_str() {
        "CURRENT" => EpisodeStatus::Watching,
        "COMPLETED" => EpisodeStatus::Watched,
        "DROPPED" => EpisodeStatus::Dropped,
        _ => EpisodeStatus::Planned,
    }
}

fn parse_mal_status(status: &str) -> EpisodeStatus {
    match status {
        "watching" => EpisodeStatus::Watching,
        "completed" => EpisodeStatus::Watched,
        "dropped" => EpisodeStatus::Dropped,
        _ => EpisodeStatus::Planned,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_anilist_search_response() {
        let value = serde_json::json!({
            "data": {
                "Page": {
                    "media": [
                        {
                            "id": 21,
                            "title": {
                                "romaji": "One Piece",
                                "english": "One Piece",
                                "native": "ワンピース"
                            }
                        }
                    ]
                }
            }
        });
        let media = parse_anilist_media(&value["data"]["Page"]["media"][0]).unwrap();
        assert_eq!(media.service, TrackerService::AniList);
        assert_eq!(media.media_id, 21);
        assert_eq!(media.title, "One Piece");
    }

    #[test]
    fn parses_mal_search_response() {
        let value = serde_json::json!({
            "data": [
                { "node": { "id": 21, "title": "One Piece" } }
            ]
        });
        let media = parse_mal_search(&value);
        assert_eq!(media.len(), 1);
        assert_eq!(media[0].service, TrackerService::MyAnimeList);
        assert_eq!(media[0].title, "One Piece");
    }

    #[test]
    fn maps_remote_statuses() {
        assert_eq!(anilist_status(EpisodeStatus::Watching), "CURRENT");
        assert_eq!(mal_status(EpisodeStatus::Watching), "watching");
        assert_eq!(parse_anilist_status("COMPLETED"), EpisodeStatus::Watched);
        assert_eq!(parse_mal_status("plan_to_watch"), EpisodeStatus::Planned);
        assert_eq!(parse_mal_status("on_hold"), EpisodeStatus::Planned);
    }

    #[test]
    fn parses_remote_lists() {
        let anilist = serde_json::json!({
            "data": {
                "Viewer": {
                    "mediaListCollection": {
                        "lists": [{
                            "entries": [{
                                "media": {
                                    "id": 1,
                                    "title": { "romaji": "Cowboy Bebop", "english": null }
                                },
                                "status": "CURRENT",
                                "progress": 3,
                                "updatedAt": 100
                            }]
                        }]
                    }
                }
            }
        });
        let entries = parse_anilist_list(&anilist);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].progress, 3);
        assert_eq!(entries[0].status, EpisodeStatus::Watching);

        let mal = serde_json::json!({
            "data": [{
                "node": { "id": 2, "title": "Frieren" },
                "list_status": {
                    "status": "completed",
                    "num_episodes_watched": 28,
                    "updated_at": "2026-01-01T00:00:00+00:00"
                }
            }]
        });
        let entries = parse_mal_list(&mal);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].progress, 28);
        assert_eq!(entries[0].status, EpisodeStatus::Watched);
        assert!(entries[0].updated_at.is_some());
    }

    #[test]
    fn detects_graphql_errors() {
        let value = serde_json::json!({
            "data": null,
            "errors": [{ "message": "bad token" }]
        });
        let error = validate_graphql_response(&value).unwrap_err();
        assert!(error.contains("bad token"));
    }
}
