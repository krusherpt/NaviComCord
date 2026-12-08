use crate::config::Config;
use anyhow::{anyhow, bail, Context, Result};
use serde::{Deserialize, Deserializer};
use serde_json::Value;
use url::Url;

pub const API_VERSION: &str = "1.16.1";
pub const CLIENT_NAME: &str = "navicomcord";
pub const USER_AGENT: &str = "NaviComCord/0.1.0";

pub struct Navidrome {
    client: reqwest::Client,
    base: String,
    user: Option<String>,
    password: Option<String>,
    api_key: Option<String>,
    player_name: Option<String>,
    stream_format: String,
    stream_bitrate_kbps: u32,
}

#[derive(Debug, Clone)]
pub struct ServerInfo {
    pub kind: String,
    pub server_version: String,
    pub open_subsonic: bool,
    pub playback_report: bool,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Entry {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub artist: String,
    #[serde(default)]
    pub duration: u64,
    #[serde(default, rename = "coverArt")]
    pub cover_art: Option<String>,
    #[serde(default, rename = "positionMs")]
    pub position_ms: u64,
    #[serde(default)]
    pub state: Option<String>,
    #[serde(default, rename = "playerName")]
    pub player_name: Option<String>,
    #[serde(default, rename = "minutesAgo")]
    pub minutes_ago: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlayState {
    Playing,
    Paused,
    Stopped,
}

impl Entry {
    pub fn play_state(&self) -> PlayState {
        match self.state.as_deref() {
            Some("paused") => PlayState::Paused,
            Some("stopped") => PlayState::Stopped,
            // "playing", "starting", or a server without playbackReport.
            _ => PlayState::Playing,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct Song {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub artist: String,
    #[serde(default)]
    pub album: String,
    #[serde(default)]
    pub duration: u64,
    #[serde(default, rename = "coverArt")]
    pub cover_art: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Album {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub artist: String,
    #[serde(default, rename = "songCount")]
    pub song_count: u32,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Artist {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub name: String,
}

#[derive(Debug, Deserialize)]
struct ArtistDetail {
    #[serde(default)]
    name: String,
    #[serde(default, deserialize_with = "one_or_many")]
    album: Vec<Album>,
}

#[derive(Debug, Deserialize)]
struct SearchResult {
    #[serde(default, deserialize_with = "one_or_many")]
    song: Vec<Song>,
    #[serde(default, deserialize_with = "one_or_many")]
    album: Vec<Album>,
    #[serde(default, deserialize_with = "one_or_many")]
    artist: Vec<Artist>,
}

#[derive(Debug, Deserialize)]
struct AlbumDetail {
    #[serde(default)]
    name: String,
    #[serde(default)]
    artist: String,
    #[serde(default, deserialize_with = "one_or_many")]
    song: Vec<Song>,
}

#[derive(Debug, Deserialize)]
struct TopSongs {
    #[serde(default, deserialize_with = "one_or_many")]
    song: Vec<Song>,
}

#[derive(Debug, Deserialize)]
struct Envelope {
    #[serde(rename = "subsonic-response")]
    response: Response,
}

#[derive(Debug, Deserialize)]
struct Response {
    #[serde(default)]
    status: String,
    #[serde(default, rename = "type")]
    kind: String,
    #[serde(default, rename = "serverVersion")]
    server_version: String,
    #[serde(default, rename = "openSubsonic")]
    open_subsonic: bool,
    #[serde(default)]
    error: Option<ApiError>,
    #[serde(default, rename = "nowPlaying")]
    now_playing: Option<NowPlaying>,
    #[serde(default, rename = "openSubsonicExtensions")]
    extensions: Vec<Extension>,
    #[serde(default, rename = "searchResult3")]
    search_result: Option<SearchResult>,
    #[serde(default)]
    album: Option<AlbumDetail>,
    #[serde(default, rename = "topSongs")]
    top_songs: Option<TopSongs>,
    #[serde(default)]
    artist: Option<ArtistDetail>,
    #[serde(default)]
    song: Option<Song>,
}

#[derive(Debug, Deserialize)]
struct ApiError {
    #[serde(default)]
    code: i64,
    #[serde(default)]
    message: String,
}

#[derive(Debug, Deserialize)]
struct Extension {
    #[serde(default)]
    name: String,
}

#[derive(Debug, Deserialize)]
struct NowPlaying {
    #[serde(default, deserialize_with = "one_or_many")]
    entry: Vec<Entry>,
}

fn one_or_many<'de, D, T>(deserializer: D) -> Result<Vec<T>, D::Error>
where
    D: Deserializer<'de>,
    T: serde::de::DeserializeOwned,
{
    let value = Value::deserialize(deserializer)?;
    match value {
        Value::Null => Ok(Vec::new()),
        Value::Array(items) => items
            .into_iter()
            .map(|item| serde_json::from_value(item).map_err(serde::de::Error::custom))
            .collect(),
        other => serde_json::from_value(other)
            .map(|entry| vec![entry])
            .map_err(serde::de::Error::custom),
    }
}

impl Navidrome {
    pub fn new(cfg: &Config) -> Result<Self> {
        let client = reqwest::Client::builder()
            .user_agent(USER_AGENT)
            .build()
            .context("build HTTP client")?;

        Ok(Self {
            client,
            base: cfg.navidrome_url.clone(),
            user: cfg.navidrome_user.clone(),
            password: cfg.navidrome_password.clone(),
            api_key: cfg.navidrome_api_key.clone(),
            player_name: cfg.player_name.clone(),
            stream_format: cfg.stream_format.clone(),
            stream_bitrate_kbps: cfg.stream_bitrate_kbps,
        })
    }

    pub fn http(&self) -> reqwest::Client {
        self.client.clone()
    }

    pub async fn ping(&self) -> Result<ServerInfo> {
        let response = self.get("ping", &[]).await?;
        // Capabilities live on their own endpoint, not in `ping`.
        let extensions = self.get("getOpenSubsonicExtensions", &[]).await?.extensions;
        Ok(ServerInfo {
            kind: response.kind,
            server_version: response.server_version,
            open_subsonic: response.open_subsonic,
            playback_report: extensions.iter().any(|e| e.name == "playbackReport"),
        })
    }

    pub async fn now_playing(&self) -> Result<Vec<Entry>> {
        let response = self.get("getNowPlaying", &[]).await?;
        Ok(response.now_playing.map(|n| n.entry).unwrap_or_default())
    }

    /// Pick the entry to mirror: filter by player name, then prefer the most
    /// recently active non-stopped entry.
    pub fn pick(&self, mut entries: Vec<Entry>) -> Option<Entry> {
        if let Some(wanted) = &self.player_name {
            entries.retain(|e| {
                e.player_name
                    .as_deref()
                    .is_some_and(|name| name.eq_ignore_ascii_case(wanted))
            });
        }
        entries.retain(|e| e.play_state() != PlayState::Stopped);
        entries.into_iter().min_by_key(|e| e.minutes_ago)
    }

    pub async fn search_songs(&self, query: &str, limit: u32) -> Result<Vec<Song>> {
        let response = self
            .get(
                "search3",
                &[
                    ("query", query.to_string()),
                    ("songCount", limit.to_string()),
                    ("songOffset", "0".to_string()),
                    ("albumCount", "0".to_string()),
                    ("artistCount", "0".to_string()),
                ],
            )
            .await?;
        Ok(response.search_result.map(|r| r.song).unwrap_or_default())
    }

    pub async fn search_albums(&self, query: &str, limit: u32) -> Result<Vec<Album>> {
        let response = self
            .get(
                "search3",
                &[
                    ("query", query.to_string()),
                    ("songCount", "0".to_string()),
                    ("albumCount", limit.to_string()),
                    ("artistCount", "0".to_string()),
                ],
            )
            .await?;
        Ok(response.search_result.map(|r| r.album).unwrap_or_default())
    }

    pub async fn search_artists(&self, query: &str, limit: u32) -> Result<Vec<Artist>> {
        let response = self
            .get(
                "search3",
                &[
                    ("query", query.to_string()),
                    ("songCount", "0".to_string()),
                    ("albumCount", "0".to_string()),
                    ("artistCount", limit.to_string()),
                ],
            )
            .await?;
        Ok(response.search_result.map(|r| r.artist).unwrap_or_default())
    }

    pub async fn get_song(&self, song_id: &str) -> Result<Option<Song>> {
        let response = self.get("getSong", &[("id", song_id.to_string())]).await?;
        Ok(response.song)
    }

    pub async fn album_detail(
        &self,
        album_id: &str,
    ) -> Result<Option<(String, String, Vec<Song>)>> {
        let response = self
            .get("getAlbum", &[("id", album_id.to_string())])
            .await?;
        Ok(response
            .album
            .map(|album| (album.name, album.artist, album.song)))
    }

    pub async fn artist_name_and_albums(
        &self,
        artist_id: &str,
    ) -> Result<Option<(String, Vec<Album>)>> {
        let response = self
            .get("getArtist", &[("id", artist_id.to_string())])
            .await?;
        Ok(response.artist.map(|artist| (artist.name, artist.album)))
    }

    pub async fn artist_albums(&self, artist_id: &str) -> Result<Vec<Album>> {
        let response = self
            .get("getArtist", &[("id", artist_id.to_string())])
            .await?;
        Ok(response
            .artist
            .map(|artist| artist.album)
            .unwrap_or_default())
    }

    pub async fn album_songs(&self, album_id: &str) -> Result<Vec<Song>> {
        let response = self
            .get("getAlbum", &[("id", album_id.to_string())])
            .await?;
        Ok(response.album.map(|album| album.song).unwrap_or_default())
    }

    pub async fn top_songs(&self, artist: &str, limit: u32) -> Result<Vec<Song>> {
        let response = self
            .get(
                "getTopSongs",
                &[("artist", artist.to_string()), ("count", limit.to_string())],
            )
            .await?;
        Ok(response.top_songs.map(|top| top.song).unwrap_or_default())
    }

    pub async fn cover_art(&self, id: &str) -> Result<Vec<u8>> {
        let mut params: Vec<(&str, String)> = vec![
            ("v", API_VERSION.to_string()),
            ("c", CLIENT_NAME.to_string()),
            ("id", id.to_string()),
            ("size", "500".to_string()),
        ];
        params.extend(self.auth_params());

        let response = self
            .client
            .get(format!("{}/rest/getCoverArt", self.base))
            .query(&params)
            .send()
            .await
            .context("GET getCoverArt")?;
        let status = response.status();
        if !status.is_success() {
            bail!("Navidrome getCoverArt returned HTTP {status}");
        }
        Ok(response.bytes().await.context("read cover art")?.to_vec())
    }

    /// Subsonic stream URL for a song, starting at `offset_secs`.
    pub fn stream_url(&self, id: &str, offset_secs: u64) -> Result<String> {
        let mut url =
            Url::parse(&format!("{}/rest/stream", self.base)).context("invalid NAVIDROME_URL")?;
        {
            let mut query = url.query_pairs_mut();
            query
                .append_pair("v", API_VERSION)
                .append_pair("c", CLIENT_NAME)
                .append_pair("f", "json");
            match &self.api_key {
                Some(key) => {
                    query.append_pair("apiKey", key);
                }
                None => {
                    query
                        .append_pair("u", self.user.as_deref().unwrap_or_default())
                        .append_pair("p", self.password.as_deref().unwrap_or_default());
                }
            }
            query
                .append_pair("id", id)
                .append_pair("format", &self.stream_format)
                .append_pair("maxBitRate", &self.stream_bitrate_kbps.to_string());
            if offset_secs > 0 {
                query.append_pair("timeOffset", &offset_secs.to_string());
            }
        }
        Ok(url.to_string())
    }

    /// Credential-free URL for logs and `--check` output.
    pub fn stream_url_preview(&self, id: &str, offset_secs: u64) -> String {
        let mut url = format!(
            "{}/rest/stream?v={API_VERSION}&c={CLIENT_NAME}&f=json&id={id}&format={}&maxBitRate={}",
            self.base, self.stream_format, self.stream_bitrate_kbps
        );
        if offset_secs > 0 {
            url.push_str(&format!("&timeOffset={offset_secs}"));
        }
        url
    }

    fn auth_params(&self) -> Vec<(&'static str, String)> {
        match &self.api_key {
            Some(key) => vec![("apiKey", key.clone())],
            None => vec![
                ("u", self.user.clone().unwrap_or_default()),
                ("p", self.password.clone().unwrap_or_default()),
            ],
        }
    }

    async fn get(&self, endpoint: &str, extra: &[(&str, String)]) -> Result<Response> {
        let mut params: Vec<(&str, String)> = vec![
            ("v", API_VERSION.to_string()),
            ("c", CLIENT_NAME.to_string()),
            ("f", "json".to_string()),
        ];
        params.extend(extra.iter().cloned());
        params.extend(self.auth_params());

        let response = self
            .client
            .get(format!("{}/rest/{}", self.base, endpoint))
            .query(&params)
            .send()
            .await
            .with_context(|| format!("GET {endpoint}"))?;

        let status = response.status();
        if !status.is_success() {
            bail!("Navidrome {endpoint} returned HTTP {status}");
        }

        let envelope: Envelope = response
            .json()
            .await
            .with_context(|| format!("decode {endpoint} response"))?;
        let response = envelope.response;

        if let Some(error) = response.error {
            return Err(anyhow!("Navidrome error {}: {}", error.code, error.message));
        }
        if response.status != "ok" {
            bail!("Navidrome {endpoint} returned status {:?}", response.status);
        }

        Ok(response)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;

    fn config() -> Config {
        Config {
            discord_token: String::new(),
            navidrome_url: "https://music.example.org".to_string(),
            navidrome_user: Some("user".to_string()),
            navidrome_password: Some("pass".to_string()),
            navidrome_api_key: None,
            player_name: Some("Feishin".to_string()),
            poll_interval_ms: 2000,
            stream_format: "mp3".to_string(),
            stream_bitrate_kbps: 192,
            sync_lead_ms: 400,
            resync_threshold_ms: 2500,
            idle_leave_secs: 300,
        }
    }

    fn entry(id: &str, player: &str, minutes_ago: u64, state: &str) -> Entry {
        Entry {
            id: id.to_string(),
            title: id.to_string(),
            artist: String::new(),
            duration: 200,
            cover_art: None,
            position_ms: 0,
            state: Some(state.to_string()),
            player_name: Some(player.to_string()),
            minutes_ago,
        }
    }

    #[test]
    fn parses_now_playing_entry() {
        let json = r#"{
            "subsonic-response": {
                "status": "ok",
                "version": "1.16.1",
                "type": "navidrome",
                "serverVersion": "0.65.0",
                "openSubsonic": true,
                "nowPlaying": {
                    "entry": [{
                        "id": "abc",
                        "title": "Bad Bones",
                        "artist": "Karetus",
                        "album": "Piñata",
                        "duration": 193,
                        "state": "playing",
                        "positionMs": 181871,
                        "playbackRate": 1,
                        "playerName": "Feishin",
                        "minutesAgo": 0
                    }]
                }
            }
        }"#;
        let envelope: Envelope = serde_json::from_str(json).unwrap();
        let entries = envelope.response.now_playing.unwrap().entry;
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].id, "abc");
        assert_eq!(entries[0].play_state(), PlayState::Playing);
        assert_eq!(entries[0].position_ms, 181_871);
        assert!(entries[0].state.is_some());
    }

    #[test]
    fn parses_search_result() {
        let json = r#"{
            "subsonic-response": {
                "status": "ok",
                "searchResult3": {
                    "song": [{
                        "id": "s1",
                        "title": "Bad Bones",
                        "artist": "Karetus",
                        "album": "Piñata",
                        "duration": 193
                    }],
                    "album": [{
                        "id": "a1",
                        "name": "Piñata",
                        "artist": "Karetus",
                        "songCount": 12
                    }]
                }
            }
        }"#;
        let envelope: Envelope = serde_json::from_str(json).unwrap();
        let result = envelope.response.search_result.unwrap();
        assert_eq!(result.song[0].title, "Bad Bones");
        assert_eq!(result.song[0].duration, 193);
        assert_eq!(result.album[0].song_count, 12);
    }

    #[test]
    fn parses_single_entry_object() {
        let json = r#"{"subsonic-response":{"status":"ok","nowPlaying":{"entry":{"id":"x","title":"t"}}}}"#;
        let envelope: Envelope = serde_json::from_str(json).unwrap();
        assert_eq!(envelope.response.now_playing.unwrap().entry.len(), 1);
    }

    #[test]
    fn pick_filters_by_player_and_activity() {
        let nav = Navidrome::new(&config()).unwrap();
        let picked = nav.pick(vec![
            entry("phone", "Symfonium", 0, "playing"),
            entry("old-feishin", "Feishin", 4, "paused"),
            entry("feishin", "Feishin", 0, "playing"),
        ]);
        assert_eq!(picked.unwrap().id, "feishin");
    }

    #[test]
    fn pick_ignores_other_players() {
        let nav = Navidrome::new(&config()).unwrap();
        assert!(nav
            .pick(vec![entry("phone", "Symfonium", 0, "playing")])
            .is_none());
    }

    #[test]
    fn stream_url_has_offset_and_format() {
        let nav = Navidrome::new(&config()).unwrap();
        let url = nav.stream_url("song/id", 42).unwrap();
        assert!(url.contains("format=mp3"));
        assert!(url.contains("timeOffset=42"));
        assert!(url.contains("id=song%2Fid"));
    }
}
