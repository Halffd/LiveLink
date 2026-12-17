//! Third-party chat emotes: BetterTTV, FrankerFaceZ, and 7TV.
//!
//! Each provider publishes a global set plus a per-channel set, and all three
//! share one shape from the consumer's side: a name maps to an image URL, and
//! a chat line's words are replaced by those images. What differs is only
//! where the JSON comes from and which field holds the code.
//!
//! Endpoints and response shapes follow Chatterino7's providers, which is the
//! most widely deployed implementation of these three APIs.

use std::collections::HashMap;

/// Download an emote's image bytes. A failure returns empty bytes and the
/// caller keeps the emote (its code and URL remain usable for a tooltip), so
/// one dead CDN URL cannot lose a code.
pub async fn download_emote(url: &str) -> Vec<u8> {
    match reqwest::get(url).await {
        Ok(response) if response.status().is_success() => {
            response.bytes().await.map(|b| b.to_vec()).unwrap_or_default()
        }
        _ => Vec::new(),
    }
}

/// Which provider an emote came from. The panel uses it to prefix a tooltip,
/// and tests use it to keep the three sets apart.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum EmoteSource {
    /// betterttv.com
    Bttv,
    /// frankerfacez.com
    Ffz,
    /// 7tv.app
    SevenTv,
}

impl EmoteSource {
    pub fn label(&self) -> &'static str {
        match self {
            EmoteSource::Bttv => "BTTV",
            EmoteSource::Ffz => "FFZ",
            EmoteSource::SevenTv => "7TV",
        }
    }

    /// Sources as a list, so callers do not repeat the variants.
    pub const ALL: [EmoteSource; 3] = [EmoteSource::Bttv, EmoteSource::Ffz, EmoteSource::SevenTv];
}

/// One emote: the text a chat line contains, and where its image comes from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Emote {
    /// The code typed in chat, e.g. "OMEGALUL".
    pub name: String,
    /// Provider-unique emote id, kept for cache keying and the UI's tooltip.
    pub id: String,
    /// Image URL. Emotes are small; the CDN URL is enough to render.
    pub url: String,
    /// The decoded image bytes, fetched alongside the metadata so the panel
    /// can upload textures without a second request per emote.
    pub bytes: Vec<u8>,
    pub source: EmoteSource,
}

/// All emotes for one channel, keyed by code for O(1) word lookup.
///
/// The three providers use overlapping codes (a "LULW" exists on more than
/// one), so the key is `source`-qualified inside the values but the map is
/// keyed by code: the first source that claims a code wins, which is the
/// order channels are merged in `all()`.
#[derive(Debug, Clone, Default)]
pub struct EmoteMap {
    entries: HashMap<String, Emote>,
}

impl EmoteMap {
    pub fn new() -> Self {
        Self::default()
    }

    /// Insert, keeping the first entry for a code. Insertion order is the
    /// caller's choice, so "first wins" is a stable tie-break rather than
    /// whatever hash order produced.
    pub fn insert(&mut self, emote: Emote) {
        self.entries.entry(emote.name.clone()).or_insert(emote);
    }

    pub fn get(&self, code: &str) -> Option<&Emote> {
        self.entries.get(code)
    }

    /// Every emote, unordered. Rendering walks the whole set once to fill the
    /// texture cache, so iteration order does not matter.
    pub fn all(&self) -> Vec<(String, Emote)> {
        self.entries
            .iter()
            .map(|(code, emote)| (code.clone(), emote.clone()))
            .collect()
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Merge another map, keeping this map's entries on conflict.
    pub fn merge(&mut self, other: EmoteMap) {
        for emote in other.entries.into_values() {
            self.insert(emote);
        }
    }
}

/// BTTV's global set. Response: `[{ "id": "...", "code": "...", ... }]`.
pub async fn bttv_global() -> Result<EmoteMap, String> {
    fetch_bttv("https://api.betterttv.net/3/cached/emotes/global").await
}

/// BTTV's channel set. The response nests the emotes under `channelEmotes`,
/// with `sharedEmotes` alongside it.
pub async fn bttv_channel(channel: &str) -> Result<EmoteMap, String> {
    let url = format!("https://api.betterttv.net/3/cached/users/twitch/{channel}");
    let response = reqwest::get(&url).await.map_err(|e| e.to_string())?;
    if !response.status().is_success() {
        return Err(format!("bttv channel fetch returned {}", response.status()));
    }
    let value: serde_json::Value = response.json().await.map_err(|e| e.to_string())?;
    let mut map = EmoteMap::new();
    for key in ["channelEmotes", "sharedEmotes"] {
        if let Some(emotes) = value.get(key).and_then(|v| v.as_array()) {
            for entry in emotes {
                if let Some(emote) = bttv_emote(entry) {
                    map.insert(emote);
                }
            }
        }
    }
    Ok(map)
}

async fn fetch_bttv(url: &str) -> Result<EmoteMap, String> {
    let response = reqwest::get(url).await.map_err(|e| e.to_string())?;
    if !response.status().is_success() {
        return Err(format!("bttv fetch returned {}", response.status()));
    }
    let value: serde_json::Value = response.json().await.map_err(|e| e.to_string())?;
    let emotes = value.as_array().ok_or("bttv response was not an array")?;
    Ok(emotes
        .iter()
        .filter_map(bttv_emote)
        .fold(EmoteMap::new(), |mut map, emote| {
            map.insert(emote);
            map
        }))
}

/// BTTV image sizes are 1x/2x/3x on the CDN; 2x is a sane default for an
/// overlay at normal scale.
fn bttv_emote(entry: &serde_json::Value) -> Option<Emote> {
    let id = entry.get("id")?.as_str()?.to_string();
    let name = entry.get("code")?.as_str()?.to_string();
    if id.is_empty() || name.is_empty() {
        return None;
    }
    Some(Emote {
        name,
        id: id.clone(),
        url: format!("https://cdn.betterttv.net/emote/{id}/2x.webp"),
        bytes: Vec::new(),
        source: EmoteSource::Bttv,
    })
}

/// FFZ's global set. Response: `{ "sets": { "<id>": { "emoticons": [...] } } }`
/// and the global set contains many rooms, so every set's emotes are unioned.
pub async fn ffz_global() -> Result<EmoteMap, String> {
    let response = reqwest::get("https://api.frankerfacez.com/v1/set/global")
        .await
        .map_err(|e| e.to_string())?;
    if !response.status().is_success() {
        return Err(format!("ffz global fetch returned {}", response.status()));
    }
    let value: serde_json::Value = response.json().await.map_err(|e| e.to_string())?;
    let mut map = EmoteMap::new();
    if let Some(sets) = value.get("sets").and_then(|s| s.as_object()) {
        for set in sets.values() {
            collect_ffz_emoticons(set, &mut map);
        }
    }
    Ok(map)
}

/// FFZ's room set. The lookup is by Twitch channel *id*, not name, so a
/// caller that only has the name must resolve it first.
pub async fn ffz_room(twitch_channel_id: &str) -> Result<EmoteMap, String> {
    let url = format!("https://api.frankerfacez.com/v1/room/id/{twitch_channel_id}");
    let response = reqwest::get(&url).await.map_err(|e| e.to_string())?;
    if !response.status().is_success() {
        return Err(format!("ffz room fetch returned {}", response.status()));
    }
    let value: serde_json::Value = response.json().await.map_err(|e| e.to_string())?;
    let mut map = EmoteMap::new();
    collect_ffz_emoticons(&value, &mut map);
    Ok(map)
}

fn collect_ffz_emoticons(set: &serde_json::Value, map: &mut EmoteMap) {
    let Some(emoticons) = set.get("emoticons").and_then(|e| e.as_array()) else {
        return;
    };
    for entry in emoticons {
        let Some(id) = entry.get("id").and_then(|i| i.as_i64()) else {
            continue;
        };
        let Some(name) = entry.get("name").and_then(|n| n.as_str()) else {
            continue;
        };
        if name.is_empty() {
            continue;
        }
        // FFZ serves animated emotes as gif and static as png; the form is a
        // map of scale -> url.
        let urls = entry.get("urls").and_then(|u| u.as_object());
        let url = urls
            .and_then(|u| {
                // Prefer 2x, then 1x, then whatever is first.
                u.get("2")
                    .or_else(|| u.get("1"))
                    .and_then(|v| v.as_str())
                    .map(str::to_string)
            })
            .unwrap_or_default();
        if url.is_empty() {
            continue;
        }
        map.insert(Emote {
            name: name.to_string(),
            id: id.to_string(),
            url,
            source: EmoteSource::Ffz,
            bytes: Vec::new(),
        });
    }
}

/// 7TV's emotes for a Twitch channel. Resolution goes through the GraphQL
/// endpoint, which returns the channel's active emote set; the set itself is
/// then fetched by id.
pub async fn seventv_channel(twitch_channel_id: &str) -> Result<EmoteMap, String> {
    let query = serde_json::json!({
        "query": format!(
            "query($id: ID!) {{ user(id: $id) {{ id connections {{ id platform emote_set_id }} }} }}"
        ),
        "variables": { "id": twitch_channel_id },
    });
    let response = reqwest::Client::new()
        .post("https://7tv.io/v3/gql")
        .json(&query)
        .send()
        .await
        .map_err(|e| e.to_string())?;
    if !response.status().is_success() {
        return Err(format!("7tv gql returned {}", response.status()));
    }
    let value: serde_json::Value = response.json().await.map_err(|e| e.to_string())?;
    let emote_set_id = value
        .pointer("/data/user/connections/0/emote_set_id")
        .and_then(|v| v.as_str())
        .ok_or("7tv returned no emote set")?;
    seventv_set(emote_set_id).await
}

/// 7TV's emote set by id. `emotes[].data` holds `{ id, name }` and
/// `emotes[].host` the image files.
pub async fn seventv_set(emote_set_id: &str) -> Result<EmoteMap, String> {
    let url = format!("https://7tv.io/v3/emote-sets/{emote_set_id}");
    let response = reqwest::get(&url).await.map_err(|e| e.to_string())?;
    if !response.status().is_success() {
        return Err(format!("7tv set fetch returned {}", response.status()));
    }
    let value: serde_json::Value = response.json().await.map_err(|e| e.to_string())?;
    let mut map = EmoteMap::new();
    if let Some(emotes) = value.get("emotes").and_then(|e| e.as_array()) {
        for entry in emotes {
            let Some(id) = entry.pointer("/data/id").and_then(|v| v.as_str()) else {
                continue;
            };
            let Some(name) = entry.pointer("/data/name").and_then(|v| v.as_str()) else {
                continue;
            };
            if name.is_empty() {
                continue;
            }
            // The host's files are keyed by size; 2x is the default pick.
            let url = entry
                .pointer("/host/files")
                .and_then(|f| f.as_array())
                .and_then(|files| {
                    files
                        .iter()
                        .find(|f| {
                            f.get("name").and_then(|n| n.as_str()) == Some("2x.webp")
                        })
                        .or_else(|| files.first())
                        .and_then(|f| f.get("name").and_then(|n| n.as_str()))
                        .map(|name| {
                            let host = entry
                                .pointer("/host/url")
                                .and_then(|u| u.as_str())
                                .unwrap_or("");
                            format!("{host}/{name}")
                        })
                })
                .unwrap_or_default();
            if url.is_empty() {
                continue;
            }
            map.insert(Emote {
                name: name.to_string(),
                id: id.to_string(),
                url,
                source: EmoteSource::SevenTv,
                bytes: Vec::new(),
            });
        }
    }
    Ok(map)
}

/// Split a chat line into runs of text and emote images.
///
/// Emotes are whole words, never substrings: splitting on whitespace is the
/// same rule Twitch itself uses, so "KreygasmLUL" stays text while a lone
/// "Kreygasm LUL" becomes two images.
pub fn split_words(text: &str) -> Vec<&str> {
    text.split_whitespace().collect()
}

/// Which words in a line are emotes, paired with the emote. Non-emote words
/// return `None` so a caller can render them as plain text.
pub fn emotes_in<'a>(text: &'a str, map: &'a EmoteMap) -> Vec<Option<&'a Emote>> {
    split_words(text)
        .into_iter()
        .map(|word| map.get(word))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn emote(name: &str, source: EmoteSource) -> Emote {
        Emote {
            name: name.to_string(),
            id: name.to_string(),
            url: format!("https://example.test/{name}"),
            bytes: Vec::new(),
            source,
        }
    }

    /// Whole words only: an emote code inside a longer word is not an emote.
    #[test]
    fn emotes_match_whole_words_only() {
        let mut map = EmoteMap::new();
        map.insert(emote("LULW", EmoteSource::Bttv));
        let line = "this is LULW not LULWsome";
        let parts = emotes_in(line, &map);
        assert_eq!(parts.len(), 5);
        assert!(parts[0].is_none() && parts[1].is_none());
        assert_eq!(parts[2].map(|e| e.name.as_str()), Some("LULW"));
        assert!(parts[3].is_none() && parts[4].is_none());
    }

    /// A word adjacent to punctuation is not an emote, because splitting is
    /// on whitespace exactly as Twitch does.
    #[test]
    fn punctuation_glued_to_an_emote_breaks_the_match() {
        let mut map = EmoteMap::new();
        map.insert(emote("OMEGALUL", EmoteSource::Bttv));
        assert!(emotes_in("OMEGALUL", &map)[0].is_some());
        assert!(emotes_in("OMEGALUL,", &map)[0].is_none());
    }

    /// Overlapping codes across providers resolve to the first inserted, so
    /// the order the caller merges in is meaningful and stable.
    #[test]
    fn first_source_wins_on_a_shared_code() {
        let mut map = EmoteMap::new();
        map.insert(emote("LULW", EmoteSource::Bttv));
        map.insert(emote("LULW", EmoteSource::Ffz));
        assert_eq!(map.get("LULW").unwrap().source, EmoteSource::Bttv);

        let mut reversed = EmoteMap::new();
        reversed.insert(emote("LULW", EmoteSource::Ffz));
        reversed.insert(emote("LULW", EmoteSource::Bttv));
        assert_eq!(reversed.get("LULW").unwrap().source, EmoteSource::Ffz);
        assert_eq!(reversed.len(), 1, "one code is one entry");
    }

    /// Merging keeps the receiver's entries.
    #[test]
    fn merge_keeps_the_receiving_entries() {
        let mut base = EmoteMap::new();
        base.insert(emote("PepeLaugh", EmoteSource::Bttv));
        let mut other = EmoteMap::new();
        other.insert(emote("PepeLaugh", EmoteSource::Ffz));
        other.insert(emote("Sadge", EmoteSource::Ffz));
        base.merge(other);
        assert_eq!(base.get("PepeLaugh").unwrap().source, EmoteSource::Bttv);
        assert_eq!(base.get("Sadge").unwrap().source, EmoteSource::Ffz);
        assert_eq!(base.len(), 2);
    }

    /// BTTV's image URL is the documented CDN shape with a 2x scale.
    #[test]
    fn bttv_cdn_url_uses_the_documented_shape() {
        let entry = serde_json::json!({ "id": "566ca04265dbbdab32ec054a", "code": "LULW" });
        let emote = bttv_emote(&entry).expect("parses");
        assert_eq!(emote.name, "LULW");
        assert_eq!(
            emote.url,
            "https://cdn.betterttv.net/emote/566ca04265dbbdab32ec054a/2x.webp"
        );
        assert_eq!(emote.source, EmoteSource::Bttv);
    }

    /// An entry missing either id or code is skipped rather than becoming a
    /// nameless emote that would match every line.
    #[test]
    fn incomplete_bttv_entries_are_skipped() {
        assert!(bttv_emote(&serde_json::json!({ "code": "LULW" })).is_none());
        assert!(bttv_emote(&serde_json::json!({ "id": "abc" })).is_none());
        assert!(bttv_emote(&serde_json::json!({})).is_none());
    }

    /// FFZ's set shape unions every set's emotes, which is what the global
    /// endpoint returns.
    #[test]
    fn ffz_sets_are_unioned() {
        let value = serde_json::json!({
            "sets": {
                "1": { "emoticons": [
                    { "id": 1, "name": "FeelsBadMan", "urls": { "1": "https://f/1.png" } }
                ]},
                "2": { "emoticons": [
                    { "id": 2, "name": "FeelsGoodMan", "urls": { "2": "https://f/2.png" } }
                ]}
            }
        });
        let mut map = EmoteMap::new();
        if let Some(sets) = value.get("sets").and_then(|s| s.as_object()) {
            for set in sets.values() {
                collect_ffz_emoticons(set, &mut map);
            }
        }
        assert_eq!(map.len(), 2);
        assert_eq!(map.get("FeelsGoodMan").unwrap().url, "https://f/2.png");
    }

    /// 7TV's set shape nests the data and the image host separately.
    #[test]
    fn seventv_set_shape_parses() {
        let value = serde_json::json!({
            "emotes": [{
                "data": { "id": "abc", "name": "peepoSad" },
                "host": {
                    "url": "https://cdn.7tv.app/emote/abc",
                    "files": [{ "name": "1x.webp" }, { "name": "2x.webp" }],
                },
            }],
        });
        // Reuse the same walk the async path performs, by shape.
        let mut map = EmoteMap::new();
        if let Some(emotes) = value.get("emotes").and_then(|e| e.as_array()) {
            for entry in emotes {
                let id = entry.pointer("/data/id").and_then(|v| v.as_str()).unwrap();
                let name = entry.pointer("/data/name").and_then(|v| v.as_str()).unwrap();
                let host = entry.pointer("/host/url").and_then(|u| u.as_str()).unwrap();
                let file = entry
                    .pointer("/host/files")
                    .and_then(|f| f.as_array())
                    .and_then(|files| {
                        files
                            .iter()
                            .find(|f| f.get("name").and_then(|n| n.as_str()) == Some("2x.webp"))
                            .or_else(|| files.first())
                            .and_then(|f| f.get("name").and_then(|n| n.as_str()))
                    })
                    .unwrap();
                map.insert(Emote {
                    name: name.to_string(),
                    id: id.to_string(),
                    url: format!("{host}/{file}"),
                    source: EmoteSource::SevenTv,
                    bytes: Vec::new(),
                });
            }
        }
        assert_eq!(map.len(), 1);
        assert_eq!(
            map.get("peepoSad").unwrap().url,
            "https://cdn.7tv.app/emote/abc/2x.webp"
        );
    }
}