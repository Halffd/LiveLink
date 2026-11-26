//! External episode discussion search and desktop integration.

use std::path::Path;
use std::process::Command;
use std::sync::OnceLock;
use std::time::Duration;

use regex::Regex;
use reqwest::blocking::Client;
use serde_json::Value;
use urlencoding::encode;

/// External service used to search episode discussions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiscussionService {
    Reddit,
    Twitter,
    FourChanArchive,
    Desuarchive,
}

impl DiscussionService {
    /// Display name.
    pub fn label(self) -> &'static str {
        match self {
            Self::Reddit => "Reddit",
            Self::Twitter => "X / Twitter",
            Self::FourChanArchive => "4chan archive",
            Self::Desuarchive => "Desuarchive",
        }
    }
}

/// One matching 4chan archive thread.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArchiveThread {
    pub board: String,
    pub thread_number: String,
    pub title: String,
    pub excerpt: String,
}

impl ArchiveThread {
    /// Browser URL for this thread.
    pub fn url(&self) -> String {
        format!(
            "https://desuarchive.org/{}/thread/{}/",
            encode(&self.board),
            encode(&self.thread_number)
        )
    }
}

/// Search text for a series and episode.
pub fn episode_query(series: &str, episode: Option<u32>) -> String {
    match episode {
        Some(episode) => format!("{} episode {}", series.trim(), episode),
        None => series.trim().to_string(),
    }
}

/// Search URL for one discussion service.
pub fn discussion_url(service: DiscussionService, series: &str, episode: Option<u32>) -> String {
    let query = episode_query(series, episode);
    match service {
        DiscussionService::Reddit => {
            format!("https://www.reddit.com/search/?q={}", encode(&query))
        }
        DiscussionService::Twitter => {
            format!("https://x.com/search?q={}&src=typed_query", encode(&query))
        }
        DiscussionService::FourChanArchive => {
            format!(
                "https://www.google.com/search?q=site%3Aarchive.4chan.org+{}",
                encode(&query)
            )
        }
        DiscussionService::Desuarchive => match episode {
            Some(_) => format!(
                "https://desuarchive.org/_/search/text/{}/board/a/type/op/",
                encode(&query)
            ),
            None => format!(
                "https://desuarchive.org/_/search/subject/{}/board/a/type/op/",
                encode(series.trim())
            ),
        },
    }
}

/// Search Desuarchive's /a/ subject index and return matching threads.
///
/// Subject lookup uses series title. When an episode is known, threads whose
/// title names that episode are ranked first; general series threads remain
/// available as fallback.
pub fn search_desuarchive(
    series: &str,
    episode: Option<u32>,
) -> Result<Vec<ArchiveThread>, String> {
    let series = series.trim();
    if series.is_empty() {
        return Ok(Vec::new());
    }
    let client = Client::builder()
        .user_agent("LiveLink/0.1")
        .timeout(Duration::from_secs(15))
        .connect_timeout(Duration::from_secs(8))
        .build()
        .map_err(|error| format!("failed to build archive client: {error}"))?;
    let value = fetch_desuarchive_page(&client, series)?;
    let mut threads = parse_desuarchive_threads(&value);
    if let Some(episode) = episode {
        let exact_query = episode_query(series, Some(episode));
        if exact_query != series {
            if let Ok(exact_value) = fetch_desuarchive_page(&client, &exact_query) {
                merge_threads(&mut threads, parse_desuarchive_threads(&exact_value));
            }
        }
        threads.sort_by_key(|thread| {
            (
                !thread_matches_episode(&thread.title, episode),
                std::cmp::Reverse(thread_number(thread)),
            )
        });
    }
    Ok(threads)
}

fn fetch_desuarchive_page(client: &Client, subject: &str) -> Result<Value, String> {
    let response = client
        .get("https://desuarchive.org/_/api/chan/search/")
        .query(&[
            ("boards", "a"),
            ("subject", subject),
            ("type", "op"),
            ("page", "1"),
        ])
        .send()
        .map_err(|error| format!("Desuarchive search failed: {error}"))?;
    let status = response.status();
    let body = response
        .text()
        .map_err(|error| format!("Desuarchive response failed: {error}"))?;
    if !status.is_success() {
        return Err(format!("Desuarchive returned {status}"));
    }
    serde_json::from_str(&body).map_err(|error| format!("invalid Desuarchive response: {error}"))
}

fn merge_threads(threads: &mut Vec<ArchiveThread>, additional: Vec<ArchiveThread>) {
    for thread in additional {
        if !threads
            .iter()
            .any(|existing| existing.thread_number == thread.thread_number)
        {
            threads.push(thread);
        }
    }
}

/// Open a URL in the user's default browser.
pub fn open_url(url: &str) -> Result<(), String> {
    if !(url.starts_with("https://") || url.starts_with("http://")) {
        return Err("refusing to open non-HTTP URL".to_string());
    }
    open_desktop_target(url)
}

/// Open a path in the desktop file manager.
pub fn open_path(path: &Path) -> Result<(), String> {
    if !path.exists() {
        return Err(format!("{} does not exist", path.display()));
    }
    open_desktop_target(&path.to_string_lossy())
}

fn open_desktop_target(target: &str) -> Result<(), String> {
    #[cfg(target_os = "linux")]
    let mut command = {
        let mut command = Command::new("xdg-open");
        command.arg(target);
        command
    };
    #[cfg(target_os = "macos")]
    let mut command = {
        let mut command = Command::new("open");
        command.arg(target);
        command
    };
    #[cfg(target_os = "windows")]
    let mut command = {
        let mut command = Command::new("cmd");
        command.arg("/C").arg("start").arg("").arg(target);
        command
    };
    #[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
    let mut command = {
        let mut command = Command::new("xdg-open");
        command.arg(target);
        command
    };

    let mut child = command
        .spawn()
        .map_err(|error| format!("failed to open desktop target: {error}"))?;
    std::thread::spawn(move || match child.wait() {
        Ok(status) if !status.success() => {
            tracing::warn!(%status, "desktop opener exited unsuccessfully");
        }
        Ok(_) => {}
        Err(error) => {
            tracing::warn!(error = %error, "desktop opener failed while waiting");
        }
    });
    Ok(())
}

fn parse_desuarchive_threads(value: &Value) -> Vec<ArchiveThread> {
    let mut threads = Vec::new();
    let Some(pages) = value.as_object() else {
        return threads;
    };
    for (page, value) in pages {
        if page.parse::<usize>().is_err() {
            continue;
        }
        let Some(posts) = value.get("posts").and_then(Value::as_array) else {
            continue;
        };
        for post in posts {
            let thread_number = match post.get("thread_num") {
                Some(Value::String(value)) => value.clone(),
                Some(Value::Number(value)) => value.to_string(),
                _ => continue,
            };
            let board = post
                .get("board")
                .and_then(|board| board.get("shortname"))
                .and_then(Value::as_str)
                .unwrap_or("a")
                .to_string();
            let title = post_text(post, &["title", "sub", "title_processed"])
                .unwrap_or("Untitled")
                .trim()
                .to_string();
            let excerpt = post_text(post, &["comment_sanitized", "comment", "com"])
                .unwrap_or_default()
                .replace(['\n', '\r'], " ");
            threads.push(ArchiveThread {
                board,
                thread_number,
                title,
                excerpt,
            });
        }
    }
    threads.sort_by_key(|thread| std::cmp::Reverse(thread_number(thread)));
    threads.truncate(30);
    threads
}

fn post_text<'a>(post: &'a Value, keys: &[&str]) -> Option<&'a str> {
    keys.iter().find_map(|key| {
        post.get(*key)
            .and_then(Value::as_str)
            .filter(|value| !value.trim().is_empty())
    })
}

fn thread_number(thread: &ArchiveThread) -> u64 {
    thread.thread_number.parse().unwrap_or(0)
}

fn thread_matches_episode(title: &str, episode: u32) -> bool {
    static EPISODE_NUMBER: OnceLock<Regex> = OnceLock::new();
    let regex = EPISODE_NUMBER.get_or_init(|| {
        Regex::new(
            r"(?i)(?:(?:episode|ep)[ ._-]*0*(\d{1,4})\b|s\d{1,2}[ ._-]*e0*(\d{1,4})\b|[-_][ .]*0*(\d{1,4})(?:\b|\())",
        )
        .expect("valid archive episode number regex")
    });
    regex.captures_iter(title).any(|captures| {
        captures
            .get(1)
            .or_else(|| captures.get(2))
            .or_else(|| captures.get(3))
            .and_then(|value| value.as_str().parse::<u32>().ok())
            == Some(episode)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_discussion_urls() {
        let reddit = discussion_url(DiscussionService::Reddit, "Frieren", Some(2));
        assert!(reddit.starts_with("https://www.reddit.com/search/"));
        assert!(reddit.contains("Frieren"));
        assert!(reddit.contains("episode+2") || reddit.contains("episode%202"));

        let twitter = discussion_url(DiscussionService::Twitter, "Frieren", None);
        assert!(twitter.starts_with("https://x.com/search"));

        let desuarchive = discussion_url(DiscussionService::Desuarchive, "Frieren", Some(2));
        assert!(desuarchive.starts_with("https://desuarchive.org/_/search/text/"));
        assert!(desuarchive.contains("episode+2") || desuarchive.contains("episode%202"));
    }

    #[test]
    fn parses_desuarchive_threads() {
        let value = serde_json::json!({
            "0": {
                "posts": [{
                    "thread_num": "12345",
                    "title": "Frieren episode 2",
                    "comment_sanitized": "discussion body",
                    "board": { "shortname": "a" }
                }, {
                    "thread_num": "12344",
                    "title": "Frieren episode 1",
                    "comment": "earlier discussion"
                }]
            }
        });
        let threads = parse_desuarchive_threads(&value);
        assert_eq!(threads.len(), 2);
        assert_eq!(threads[0].thread_number, "12345");
        assert_eq!(threads[0].title, "Frieren episode 2");
        assert_eq!(threads[0].excerpt, "discussion body");
        assert!(threads[0].url().contains("/a/thread/12345"));
    }

    #[test]
    fn merges_archive_threads_without_duplicates() {
        let mut threads = vec![ArchiveThread {
            board: "a".to_string(),
            thread_number: "10".to_string(),
            title: "Frieren".to_string(),
            excerpt: String::new(),
        }];
        merge_threads(
            &mut threads,
            vec![
                ArchiveThread {
                    board: "a".to_string(),
                    thread_number: "10".to_string(),
                    title: "Frieren".to_string(),
                    excerpt: String::new(),
                },
                ArchiveThread {
                    board: "a".to_string(),
                    thread_number: "11".to_string(),
                    title: "Frieren episode 2".to_string(),
                    excerpt: String::new(),
                },
            ],
        );
        assert_eq!(threads.len(), 2);
    }

    #[test]
    fn recognizes_episode_numbers_in_thread_titles() {
        assert!(thread_matches_episode("Frieren episode 2", 2));
        assert!(thread_matches_episode("Frieren Ep02", 2));
        assert!(thread_matches_episode("Frieren S01E02", 2));
        assert!(thread_matches_episode("Frieren - 02 (1080p)", 2));
        assert!(!thread_matches_episode("Frieren episode 3", 2));
    }

    #[test]
    fn rejects_non_http_urls() {
        let error = open_url("file:///etc/passwd").unwrap_err();
        assert!(error.contains("non-HTTP"));
    }
}
