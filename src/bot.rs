use crate::config::Config;
use crate::navidrome::{Entry, Navidrome, PlayState};
use anyhow::{anyhow, Context as _, Result};
use serde_json::json;
use serenity::all::*;
use songbird::input::{HttpRequest, Input};
use songbird::tracks::TrackHandle;
use songbird::{Call, SerenityInit};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};
use tokio::sync::Mutex;

pub static SHARED: OnceLock<Arc<Shared>> = OnceLock::new();

pub fn shared() -> &'static Arc<Shared> {
    SHARED.get().expect("shared state initialized")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Target {
    pub guild: GuildId,
    pub channel: ChannelId,
}

pub struct Shared {
    pub cfg: Config,
    pub nav: Navidrome,
    pub http: reqwest::Client,
    pub targets: Mutex<Vec<Target>>,
    pub states: Mutex<HashMap<GuildId, Arc<Mutex<Mirror>>>>,
    pub active: AtomicBool,
    pub force_resync: AtomicBool,
    pub activity_key: Mutex<Option<String>>,
    joining: Mutex<HashSet<GuildId>>,
    poller_started: AtomicBool,
}

impl Shared {
    pub fn new(cfg: Config) -> Result<Self> {
        let nav = Navidrome::new(&cfg)?;
        let http = nav.http();
        Ok(Self {
            active: AtomicBool::new(false),
            force_resync: AtomicBool::new(false),
            activity_key: Mutex::new(None),
            joining: Mutex::new(HashSet::new()),
            poller_started: AtomicBool::new(false),
            cfg,
            nav,
            http,
            targets: Mutex::new(Vec::new()),
            states: Mutex::new(HashMap::new()),
        })
    }

    pub async fn mirror_for(&self, guild: GuildId) -> Arc<Mutex<Mirror>> {
        let mut states = self.states.lock().await;
        states
            .entry(guild)
            .or_insert_with(|| Arc::new(Mutex::new(Mirror::default())))
            .clone()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Mode {
    #[default]
    Mirror,
    Manual,
}

#[derive(Debug, Clone)]
pub struct TrackInfo {
    pub title: String,
    pub artist: String,
    pub cover_art: Option<String>,
}

#[derive(Default)]
pub struct Mirror {
    pub song_id: Option<String>,
    pub title: String,
    pub artist: String,
    pub handle: Option<TrackHandle>,
    pub base_ms: i64,
    pub paused: bool,
    pub mode: Mode,
    pub manual_paused: bool,
    /// Feishin entry at the moment manual mode started.
    pub manual_song: Option<String>,
    pub manual_was_paused: bool,
    pub manual_tracks: HashMap<String, TrackInfo>,
    pub np_key: Option<String>,
    pub np_message: Option<MessageId>,
    pub last_activity: Option<Instant>,
    pub last_error: Option<String>,
}

/// Offset to request from Navidrome for a song, compensating for output latency.
pub fn start_offset_ms(entry: &Entry, lead_ms: i64) -> u64 {
    let duration_ms = (entry.duration as i64).saturating_mul(1000);
    let mut offset = entry.position_ms as i64 + lead_ms;
    if duration_ms > 1000 {
        offset = offset.min(duration_ms - 1000);
    }
    offset.max(0) as u64
}

pub struct Handler;

#[serenity::async_trait]
impl EventHandler for Handler {
    async fn ready(&self, ctx: Context, ready: Ready) {
        tracing::info!(bot = %ready.user.name, "connected to Discord");

        let commands = json!([
            {
                "name": "njoinme",
                "description": "Join my voice channel and mirror my Navidrome playback",
                "dm_permission": false,
                "contexts": [0]
            },
            {
                "name": "nleave",
                "description": "Stop mirroring and leave the voice channel",
                "dm_permission": false,
                "contexts": [0]
            },
            {
                "name": "nplay",
                "description": "Play music from the Navidrome library",
                "dm_permission": false,
                "contexts": [0],
                "options": [
                    {"type": 3, "name": "query", "description": "Song, album or artist", "required": true, "autocomplete": true},
                    {"type": 3, "name": "kind", "description": "What to search for (default: song)", "choices": [
                        {"name": "song", "value": "song"},
                        {"name": "album", "value": "album"},
                        {"name": "artist", "value": "artist"}
                    ]},
                    {"type": 4, "name": "count", "description": "How many songs to queue (song/artist)", "min_value": 1, "max_value": 50}
                ]
            },
            {
                "name": "nskip",
                "description": "Skip the current manual track",
                "dm_permission": false,
                "contexts": [0]
            },
            {
                "name": "npause",
                "description": "Pause or resume the manual queue",
                "dm_permission": false,
                "contexts": [0]
            },
            {
                "name": "nstop",
                "description": "Stop playback and clear the manual queue",
                "dm_permission": false,
                "contexts": [0]
            }
        ]);

        for guild in &ready.guilds {
            if let Err(error) = ctx.http.create_guild_commands(guild.id, &commands).await {
                tracing::warn!(guild = %guild.id, "command registration failed: {error}");
            }
            // Remove the pre-rename commands (this application only).
            let stale = ["joinme", "leave", "play", "skip", "pause", "stop"];
            if let Ok(existing) = ctx.http.get_guild_commands(guild.id).await {
                for command in existing {
                    if stale.contains(&command.name.as_str()) {
                        let _ = ctx.http.delete_guild_command(guild.id, command.id).await;
                    }
                }
            }
        }

        let shared = shared().clone();
        if shared
            .poller_started
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
        {
            tokio::spawn(poll_loop(ctx.clone()));
        }
    }

    async fn interaction_create(&self, ctx: Context, interaction: Interaction) {
        let command = match interaction {
            Interaction::Autocomplete(command) => {
                handle_autocomplete(&ctx, &command).await;
                return;
            }
            Interaction::Command(command) => command,
            _ => return,
        };

        if let Err(error) = command.defer_ephemeral(&ctx).await {
            tracing::warn!("interaction defer failed: {error}");
            return;
        }

        let reply = match command.data.name.as_str() {
            "njoinme" => command_joinme(&ctx, &command).await,
            "nleave" => command_leave(&ctx, &command).await,
            "nplay" => command_play(&ctx, &command).await,
            "nskip" => command_skip(&ctx, &command).await,
            "npause" => command_pause(&ctx, &command).await,
            "nstop" => command_stop(&ctx, &command).await,
            _ => "Unknown command.".to_string(),
        };

        let response = EditInteractionResponse::new().content(reply);
        if let Err(error) = command.edit_response(&ctx.http, response).await {
            tracing::warn!("interaction response failed: {error}");
        }
    }
}

fn option_str(command: &CommandInteraction, name: &str) -> Option<String> {
    command
        .data
        .options
        .iter()
        .find(|option| option.name == name)
        .and_then(|option| match &option.value {
            CommandDataOptionValue::String(value) => Some(value.clone()),
            _ => None,
        })
}

fn option_int(command: &CommandInteraction, name: &str) -> Option<i64> {
    command
        .data
        .options
        .iter()
        .find(|option| option.name == name)
        .and_then(|option| match &option.value {
            CommandDataOptionValue::Integer(value) => Some(*value),
            _ => None,
        })
}

fn truncate_chars(value: &str, max: usize) -> String {
    value.chars().take(max).collect()
}

fn truncate_choice(value: &str) -> String {
    truncate_chars(value, 100)
}

fn image_ext(bytes: &[u8]) -> &'static str {
    if bytes.starts_with(b"\x89PNG") {
        "png"
    } else if bytes.len() > 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        "webp"
    } else {
        "jpg"
    }
}

async fn handle_autocomplete(ctx: &Context, command: &CommandInteraction) {
    let focused = command
        .data
        .options
        .iter()
        .find_map(|option| match &option.value {
            CommandDataOptionValue::Autocomplete { value, .. } => Some(value.clone()),
            _ => None,
        })
        .unwrap_or_default();
    let kind = option_str(command, "kind").unwrap_or_else(|| "song".to_string());

    let mut response = CreateAutocompleteResponse::new();
    if focused.trim().chars().count() >= 2 {
        let shared = shared();
        let nav = &shared.nav;
        let choices: Vec<(String, String)> = match kind.as_str() {
            "album" => nav
                .search_albums(&focused, 10)
                .await
                .unwrap_or_default()
                .into_iter()
                .map(|album| {
                    (
                        format!(
                            "{} — {} ({} tracks)",
                            album.name, album.artist, album.song_count
                        ),
                        format!("album:{}", album.id),
                    )
                })
                .collect(),
            "artist" => nav
                .search_artists(&focused, 10)
                .await
                .unwrap_or_default()
                .into_iter()
                .map(|artist| (artist.name.clone(), format!("artist:{}", artist.id)))
                .collect(),
            _ => nav
                .search_songs(&focused, 10)
                .await
                .unwrap_or_default()
                .into_iter()
                .map(|song| {
                    (
                        format!("{} — {}", song.title, song.artist),
                        format!("song:{}", song.id),
                    )
                })
                .collect(),
        };
        for (name, value) in choices {
            response = response.add_string_choice(truncate_choice(&name), value);
        }
    }

    let _ = command
        .create_response(&ctx.http, CreateInteractionResponse::Autocomplete(response))
        .await;
}

/// Join the invoker's channel (if needed) and register it as a target.
async fn resolve_target(ctx: &Context, command: &CommandInteraction) -> Result<Target, String> {
    let guild_id = command
        .guild_id
        .ok_or_else(|| "Use this in a server.".to_string())?;
    let channel = ctx
        .cache
        .guild(guild_id)
        .and_then(|guild| {
            guild
                .voice_states
                .get(&command.user.id)
                .and_then(|state| state.channel_id)
        })
        .ok_or_else(|| "Join a voice channel first.".to_string())?;

    let target = Target {
        guild: guild_id,
        channel,
    };
    if !ensure_connected(ctx, target)
        .await
        .map_err(|error| format!("Voice join failed: {error:#}"))?
    {
        return Err("Voice connection did not complete; try again in a moment.".to_string());
    }

    let shared = shared();
    {
        let mut targets = shared.targets.lock().await;
        targets.retain(|existing| existing.guild != guild_id);
        targets.push(target);
        shared.active.store(true, Ordering::SeqCst);
    }
    Ok(target)
}

async fn stop_queue(ctx: &Context, guild_id: GuildId) {
    if let Ok(call) = connected_call(ctx, guild_id).await {
        call.lock().await.queue().stop();
    }
}

async fn command_joinme(ctx: &Context, command: &CommandInteraction) -> String {
    let Some(guild_id) = command.guild_id else {
        return "Use this in a server.".to_string();
    };
    let channel = ctx.cache.guild(guild_id).and_then(|guild| {
        guild
            .voice_states
            .get(&command.user.id)
            .and_then(|state| state.channel_id)
    });
    let Some(channel) = channel else {
        return "Join a voice channel first, then run `/navicomcord action:join`.".to_string();
    };

    let shared = shared();
    {
        let mut targets = shared.targets.lock().await;
        targets.retain(|target| target.guild != guild_id);
        targets.push(Target {
            guild: guild_id,
            channel,
        });
        shared.active.store(true, Ordering::SeqCst);
    }

    let ctx = ctx.clone();
    tokio::spawn(async move {
        if let Err(error) = ensure_connected(
            &ctx,
            Target {
                guild: guild_id,
                channel,
            },
        )
        .await
        {
            tracing::warn!("join failed: {error:#}");
        }
    });

    format!(
        "Joining <#{channel}>. Mirroring `{}` playback.",
        shared.cfg.player_name.as_deref().unwrap_or("any")
    )
}

async fn command_leave(ctx: &Context, command: &CommandInteraction) -> String {
    let Some(guild_id) = command.guild_id else {
        return "Use this in a server.".to_string();
    };
    let shared = shared();
    {
        let mut targets = shared.targets.lock().await;
        targets.retain(|target| target.guild != guild_id);
        shared.active.store(!targets.is_empty(), Ordering::SeqCst);
    }
    shared.joining.lock().await.remove(&guild_id);
    stop_queue(ctx, guild_id).await;
    {
        let mirror = shared.mirror_for(guild_id).await;
        let mut state = mirror.lock().await;
        stop_track(&mut state);
        state.mode = Mode::Mirror;
        state.manual_paused = false;
    }
    if let Err(error) = leave_voice(ctx, guild_id).await {
        return format!("Left, but the voice disconnect failed: {error:#}");
    }
    if !shared.active.load(Ordering::SeqCst) {
        *shared.activity_key.lock().await = Some("idle".to_string());
        ctx.set_activity(None);
    }
    "Left the voice channel. `/njoinme` or `/nplay` starts again.".to_string()
}

fn mmss(seconds: u64) -> String {
    format!("{}:{:02}", seconds / 60, seconds % 60)
}

async fn command_play(ctx: &Context, command: &CommandInteraction) -> String {
    let query = match option_str(command, "query") {
        Some(query) if !query.trim().is_empty() => query,
        _ => return "Give me a song, album or artist.".to_string(),
    };
    let kind = option_str(command, "kind").unwrap_or_else(|| "song".to_string());
    let count = option_int(command, "count").unwrap_or(if kind == "artist" { 20 } else { 1 });
    let count = count.clamp(1, 50) as u32;

    let target = match resolve_target(ctx, command).await {
        Ok(target) => target,
        Err(error) => return error,
    };
    let shared = shared();

    // Autocomplete selections arrive encoded as `kind:id`.
    let direct = if let Some((tag, id)) = query
        .split_once(':')
        .filter(|(tag, id)| matches!(*tag, "song" | "album" | "artist") && !id.is_empty())
    {
        match tag {
            "song" => match shared.nav.get_song(id).await {
                Ok(Some(song)) => Some((vec![song], format!("`{query}`"))),
                Ok(None) => return format!("No song with id `{id}`."),
                Err(error) => return format!("Song lookup failed: {error:#}"),
            },
            "album" => match shared.nav.album_detail(id).await {
                Ok(Some((name, artist, tracks))) => {
                    let total = tracks.len();
                    Some((
                        tracks,
                        format!("album **{name}** — {artist} ({total} tracks)"),
                    ))
                }
                Ok(None) => return format!("No album with id `{id}`."),
                Err(error) => return format!("Album lookup failed: {error:#}"),
            },
            _ => match shared.nav.artist_name_and_albums(id).await {
                Ok(Some((name, albums))) => {
                    let mut songs = Vec::new();
                    for album in albums {
                        if songs.len() >= count as usize {
                            break;
                        }
                        match shared.nav.album_songs(&album.id).await {
                            Ok(mut tracks) => songs.append(&mut tracks),
                            Err(error) => {
                                tracing::warn!(album = %album.name, "album load failed: {error:#}");
                            }
                        }
                    }
                    songs.truncate(count as usize);
                    Some((songs, format!("artist **{name}**")))
                }
                Ok(None) => return format!("No artist with id `{id}`."),
                Err(error) => return format!("Artist lookup failed: {error:#}"),
            },
        }
    } else {
        None
    };

    let (songs, description) = if let Some(direct) = direct {
        direct
    } else {
        match kind.as_str() {
            "album" => {
                let albums = match shared.nav.search_albums(&query, 1).await {
                    Ok(albums) => albums,
                    Err(error) => return format!("Album search failed: {error:#}"),
                };
                let Some(album) = albums.into_iter().next() else {
                    return format!("No album matching `{query}`.");
                };
                let songs = match shared.nav.album_songs(&album.id).await {
                    Ok(songs) => songs,
                    Err(error) => return format!("Loading album failed: {error:#}"),
                };
                (
                    songs,
                    format!(
                        "album **{}** — {} ({} tracks)",
                        album.name, album.artist, album.song_count
                    ),
                )
            }
            "artist" => {
                let artists = match shared.nav.search_artists(&query, 1).await {
                    Ok(artists) => artists,
                    Err(error) => return format!("Artist search failed: {error:#}"),
                };
                let mut songs = Vec::new();
                let mut name = query.clone();
                if let Some(artist) = artists.into_iter().next() {
                    name = artist.name.clone();
                    match shared.nav.artist_albums(&artist.id).await {
                        Ok(albums) => {
                            for album in albums {
                                if songs.len() >= count as usize {
                                    break;
                                }
                                match shared.nav.album_songs(&album.id).await {
                                    Ok(mut tracks) => songs.append(&mut tracks),
                                    Err(error) => {
                                        tracing::warn!(album = %album.name, "album load failed: {error:#}");
                                    }
                                }
                            }
                        }
                        Err(error) => tracing::warn!("artist albums failed: {error:#}"),
                    }
                }
                if songs.is_empty() {
                    songs = match shared.nav.top_songs(&query, count).await {
                        Ok(songs) if !songs.is_empty() => songs,
                        _ => match shared.nav.search_songs(&query, count).await {
                            Ok(songs) => songs,
                            Err(error) => return format!("Search failed: {error:#}"),
                        },
                    };
                }
                songs.truncate(count as usize);
                (songs, format!("artist **{name}**"))
            }
            _ => {
                let songs = match shared.nav.search_songs(&query, count).await {
                    Ok(songs) => songs,
                    Err(error) => return format!("Search failed: {error:#}"),
                };
                (songs, format!("`{query}`"))
            }
        }
    };

    let songs: Vec<_> = songs
        .into_iter()
        .filter(|song| !song.id.is_empty())
        .take(50)
        .collect();
    if songs.is_empty() {
        return format!("Nothing in the library matches `{query}`.");
    }

    let call = match connected_call(ctx, target.guild).await {
        Ok(call) => call,
        Err(error) => return format!("Voice call missing: {error:#}"),
    };

    let feishin = shared
        .nav
        .now_playing()
        .await
        .ok()
        .and_then(|entries| shared.nav.pick(entries));

    {
        let mirror = shared.mirror_for(target.guild).await;
        let mut state = mirror.lock().await;
        stop_track(&mut state);
        state.mode = Mode::Manual;
        state.manual_paused = false;
        state.song_id = None;
        state.manual_tracks.clear();
        state.np_key = None;
        state.manual_song = feishin.as_ref().map(|entry| entry.id.clone());
        state.manual_was_paused = feishin
            .as_ref()
            .map(|entry| entry.play_state() != PlayState::Playing)
            .unwrap_or(true);
        state.last_activity = Some(Instant::now());
    }

    let http = shared.http.clone();
    let mut enqueued = 0usize;
    let mut queued: Vec<(String, TrackInfo)> = Vec::new();
    {
        let mut call = call.lock().await;
        call.queue().stop();
        for song in &songs {
            let url = match shared.nav.stream_url(&song.id, 0) {
                Ok(url) => url,
                Err(error) => return format!("Bad stream URL: {error:#}"),
            };
            let handle = call
                .enqueue_input(Input::from(HttpRequest::new(http.clone(), url)))
                .await;
            queued.push((
                handle.uuid().to_string(),
                TrackInfo {
                    title: song.title.clone(),
                    artist: song.artist.clone(),
                    cover_art: song.cover_art.clone(),
                },
            ));
            enqueued += 1;
        }
    }
    {
        let mirror = shared.mirror_for(target.guild).await;
        let mut state = mirror.lock().await;
        state.manual_tracks.clear();
        state.np_key = None;
        for (uuid, info) in queued {
            state.manual_tracks.insert(uuid, info);
        }
    }

    tracing::info!(guild = %target.guild, %query, %kind, enqueued, "manual queue started");
    if enqueued == 1 {
        format!(
            "Playing **{}** — {} — {} ({}, {})",
            songs[0].title,
            songs[0].artist,
            songs[0].album,
            mmss(songs[0].duration),
            description
        )
    } else {
        format!("Queued {enqueued} tracks from {description}.")
    }
}

async fn command_skip(ctx: &Context, command: &CommandInteraction) -> String {
    let Some(guild_id) = command.guild_id else {
        return "Use this in a server.".to_string();
    };
    let shared = shared();
    let mode = shared.mirror_for(guild_id).await.lock().await.mode;
    if mode == Mode::Mirror {
        return "Mirroring Feishin — skip there, it follows automatically.".to_string();
    }
    let Ok(call) = connected_call(ctx, guild_id).await else {
        return "Not connected.".to_string();
    };
    let queue = call.lock().await.queue().clone();
    match queue.skip() {
        Ok(()) => "Skipped.".to_string(),
        Err(error) => format!("Skip failed: {error}"),
    }
}

async fn command_pause(ctx: &Context, command: &CommandInteraction) -> String {
    let Some(guild_id) = command.guild_id else {
        return "Use this in a server.".to_string();
    };
    let shared = shared();
    let mirror = shared.mirror_for(guild_id).await;
    let (mode, paused) = {
        let state = mirror.lock().await;
        (state.mode, state.manual_paused)
    };
    if mode == Mode::Mirror {
        return "Mirroring Feishin — pause there, it follows automatically.".to_string();
    }
    let Ok(call) = connected_call(ctx, guild_id).await else {
        return "Not connected.".to_string();
    };
    let queue = call.lock().await.queue().clone();
    if paused {
        if let Err(error) = queue.resume() {
            return format!("Resume failed: {error}");
        }
        mirror.lock().await.manual_paused = false;
        "Resumed.".to_string()
    } else {
        if let Err(error) = queue.pause() {
            return format!("Pause failed: {error}");
        }
        mirror.lock().await.manual_paused = true;
        "Paused.".to_string()
    }
}

async fn command_stop(ctx: &Context, command: &CommandInteraction) -> String {
    let Some(guild_id) = command.guild_id else {
        return "Use this in a server.".to_string();
    };
    let Ok(call) = connected_call(ctx, guild_id).await else {
        return "Not connected.".to_string();
    };
    call.lock().await.queue().stop();
    let mirror = shared().mirror_for(guild_id).await;
    mirror.lock().await.manual_paused = false;
    "Stopped.".to_string()
}

async fn poll_loop(ctx: Context) {
    let shared = shared().clone();
    let mut interval = tokio::time::interval(Duration::from_millis(shared.cfg.poll_interval_ms));
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

    loop {
        interval.tick().await;
        if !shared.active.load(Ordering::SeqCst) {
            continue;
        }
        if let Err(error) = tick(&ctx, &shared).await {
            let message = format!("{error:#}");
            tracing::warn!("poll failed: {message}");
        }
    }
}

async fn tick(ctx: &Context, shared: &Shared) -> Result<()> {
    let entries = shared.nav.now_playing().await?;
    let desired = shared.nav.pick(entries);
    let targets = shared.targets.lock().await.clone();
    let force = shared.force_resync.swap(false, Ordering::SeqCst);
    let mut any_track = false;
    let mut activity_owner = false;

    for target in targets {
        let mirror = shared.mirror_for(target.guild).await;

        // Track whether Feishin was idle since manual mode started: any later
        // play/resume should take over.
        {
            let mut state = mirror.lock().await;
            if state.mode == Mode::Manual {
                let playing = desired
                    .as_ref()
                    .is_some_and(|entry| entry.play_state() == PlayState::Playing);
                if !playing {
                    state.manual_was_paused = true;
                }
            }
        }

        // If Feishin started/changed a playing track, it wins over manual mode.
        let takeover = {
            let state = mirror.lock().await;
            should_takeover(&state, desired.as_ref())
        };
        if takeover {
            if let Some(entry) = &desired {
                tracing::info!(
                    guild = %target.guild,
                    title = %entry.title,
                    "Feishin playback changed, switching back to mirror"
                );
                stop_queue(ctx, target.guild).await;
                let mut state = mirror.lock().await;
                stop_track(&mut state);
                state.mode = Mode::Mirror;
                state.manual_paused = false;
                state.manual_song = Some(entry.id.clone());
                state.manual_was_paused = false;
            }
        }
        if mirror.lock().await.mode == Mode::Manual {
            if let Ok(call) = connected_call(ctx, target.guild).await {
                let current = call.lock().await.queue().current();
                if let Some(handle) = current {
                    let uuid = handle.uuid().to_string();
                    let info = mirror.lock().await.manual_tracks.get(&uuid).cloned();
                    if let Some(info) = info {
                        let key = format!("q:{uuid}");
                        update_now_playing(
                            ctx,
                            shared,
                            target,
                            &mirror,
                            &key,
                            &info,
                            !activity_owner,
                        )
                        .await;
                        activity_owner = true;
                        any_track = true;
                    }
                }
            }
            continue;
        }
        let result = match &desired {
            Some(entry) if !entry.id.is_empty() => {
                if !ensure_connected(ctx, target).await? {
                    continue;
                }
                if entry.play_state() != PlayState::Stopped {
                    let info = TrackInfo {
                        title: entry.title.clone(),
                        artist: entry.artist.clone(),
                        cover_art: entry.cover_art.clone(),
                    };
                    let key = format!("m:{}", entry.id);
                    update_now_playing(ctx, shared, target, &mirror, &key, &info, !activity_owner)
                        .await;
                    activity_owner = true;
                    any_track = true;
                }
                apply_entry(ctx, shared, target, entry, force).await
            }
            _ => idle_or_stop(ctx, shared, target).await,
        };
        if let Err(error) = result {
            tracing::warn!(guild = %target.guild, "target failed: {error:#}");
            shared
                .mirror_for(target.guild)
                .await
                .lock()
                .await
                .last_error = Some(format!("{error:#}"));
        }
    }
    if !any_track {
        set_activity(ctx, shared, "idle", None).await;
    }
    Ok(())
}

async fn set_activity(ctx: &Context, shared: &Shared, key: &str, name: Option<String>) {
    {
        let mut current = shared.activity_key.lock().await;
        if current.as_deref() == Some(key) {
            return;
        }
        *current = Some(key.to_string());
    }
    // Bots reliably display "Playing …"; "Listening to …" is often ignored.
    tracing::info!(activity = ?name, "presence updated");
    ctx.set_activity(name.map(ActivityData::playing));
}

async fn update_now_playing(
    ctx: &Context,
    shared: &Shared,
    target: Target,
    mirror: &Arc<Mutex<Mirror>>,
    key: &str,
    info: &TrackInfo,
    update_activity: bool,
) {
    if mirror.lock().await.np_key.as_deref() == Some(key) {
        return;
    }

    if update_activity {
        let label = format!("{} — {}", info.title, info.artist);
        set_activity(ctx, shared, key, Some(truncate_chars(&label, 128))).await;
    }

    let mut embed = CreateEmbed::new()
        .title(truncate_chars(&info.title, 256))
        .description(truncate_chars(&info.artist, 4096))
        .colour(Colour::from_rgb(0x1d, 0xb9, 0x54));
    let mut files = Vec::new();
    if let Some(cover_id) = &info.cover_art {
        match shared.nav.cover_art(cover_id).await {
            Ok(bytes) => {
                let filename = format!("cover.{}", image_ext(&bytes));
                files.push(CreateAttachment::bytes(bytes, filename.clone()));
                embed = embed.image(format!("attachment://{filename}"));
            }
            Err(error) => tracing::debug!("cover fetch failed: {error:#}"),
        }
    }

    let existing = mirror.lock().await.np_message;
    let result = match existing {
        Some(message_id) => {
            let edit = EditMessage::new().embed(embed);
            ctx.http
                .edit_message(target.channel, message_id, &edit, files)
                .await
        }
        None => {
            let message = CreateMessage::new().embed(embed);
            ctx.http.send_message(target.channel, files, &message).await
        }
    };

    match result {
        Ok(message) => {
            let mut state = mirror.lock().await;
            state.np_message = Some(message.id);
            state.np_key = Some(key.to_string());
            drop(state);
            tracing::info!(guild = %target.guild, title = %info.title, "now playing updated");
        }
        Err(error) => {
            tracing::warn!(guild = %target.guild, "now playing message failed: {error}");
            mirror.lock().await.np_key = Some(key.to_string());
        }
    }
}

async fn apply_entry(
    ctx: &Context,
    shared: &Shared,
    target: Target,
    entry: &Entry,
    force: bool,
) -> Result<()> {
    let mirror = shared.mirror_for(target.guild).await;
    let (current_song, has_handle, paused, base) = {
        let state = mirror.lock().await;
        (
            state.song_id.clone(),
            state.handle.is_some(),
            state.paused,
            state.base_ms,
        )
    };

    let song_changed = current_song.as_deref() != Some(entry.id.as_str());
    if song_changed || !has_handle || force {
        let offset = start_offset_ms(entry, shared.cfg.sync_lead_ms);
        return start_track(ctx, shared, target, entry, offset).await;
    }

    match entry.play_state() {
        PlayState::Stopped => {
            let mut state = mirror.lock().await;
            stop_track(&mut state);
            Ok(())
        }
        PlayState::Paused => {
            let mut state = mirror.lock().await;
            if let Some(handle) = &state.handle {
                let _ = handle.pause();
            }
            state.paused = true;
            state.last_activity = Some(Instant::now());
            Ok(())
        }
        PlayState::Playing => {
            let Some(handle) = mirror.lock().await.handle.clone() else {
                let offset = start_offset_ms(entry, shared.cfg.sync_lead_ms);
                return start_track(ctx, shared, target, entry, offset).await;
            };

            if paused {
                let _ = handle.play();
                mirror.lock().await.paused = false;
            }

            let target_ms = entry.position_ms as i64 + shared.cfg.sync_lead_ms;
            match handle.get_info().await {
                Ok(info) => {
                    let actual = base + info.position.as_millis() as i64;
                    tracing::debug!(
                        guild = %target.guild,
                        actual_ms = actual,
                        target_ms,
                        drift_ms = actual - target_ms,
                        "sync check"
                    );
                    if (actual - target_ms).abs() > shared.cfg.resync_threshold_ms {
                        tracing::info!(
                            guild = %target.guild,
                            drift_ms = actual - target_ms,
                            title = %entry.title,
                            "stream drifted, restarting at source position"
                        );
                        let offset = start_offset_ms(entry, shared.cfg.sync_lead_ms);
                        return start_track(ctx, shared, target, entry, offset).await;
                    }
                }
                Err(_) => {
                    let remaining = entry
                        .duration
                        .saturating_mul(1000)
                        .saturating_sub(entry.position_ms);
                    if remaining > 2000 {
                        let offset = start_offset_ms(entry, shared.cfg.sync_lead_ms);
                        return start_track(ctx, shared, target, entry, offset).await;
                    }
                    let mut state = mirror.lock().await;
                    stop_track(&mut state);
                }
            }
            mirror.lock().await.last_activity = Some(Instant::now());
            Ok(())
        }
    }
}

async fn idle_or_stop(ctx: &Context, shared: &Shared, target: Target) -> Result<()> {
    let mirror = shared.mirror_for(target.guild).await;
    let idle = {
        let mut state = mirror.lock().await;
        stop_track(&mut state);
        state
            .last_activity
            .map(|last| last.elapsed().as_secs() > shared.cfg.idle_leave_secs)
            .unwrap_or(false)
    };
    if idle {
        tracing::info!(guild = %target.guild, "nothing playing, leaving voice after idle timeout");
        leave_voice(ctx, target.guild).await?;
        mirror.lock().await.last_activity = None;
    }
    Ok(())
}

async fn start_track(
    ctx: &Context,
    shared: &Shared,
    target: Target,
    entry: &Entry,
    offset_ms: u64,
) -> Result<()> {
    // A concurrent /play must win over the poller.
    if shared.mirror_for(target.guild).await.lock().await.mode == Mode::Manual {
        return Ok(());
    }
    let call = connected_call(ctx, target.guild).await?;
    let url = shared.nav.stream_url(&entry.id, offset_ms / 1000)?;
    let input = Input::from(HttpRequest::new(shared.http.clone(), url));

    let handle = {
        let mut call = call.lock().await;
        call.stop();
        call.play_input(input)
    };
    if entry.play_state() == PlayState::Paused {
        let _ = handle.pause();
    }

    let mirror = shared.mirror_for(target.guild).await;
    let mut state = mirror.lock().await;
    state.song_id = Some(entry.id.clone());
    state.title = entry.title.clone();
    state.artist = entry.artist.clone();
    state.handle = Some(handle);
    state.base_ms = offset_ms as i64;
    state.paused = entry.play_state() == PlayState::Paused;
    state.last_activity = Some(Instant::now());
    state.last_error = None;
    drop(state);

    tracing::info!(
        guild = %target.guild,
        title = %entry.title,
        artist = %entry.artist,
        offset_ms,
        "streaming"
    );
    Ok(())
}

fn should_takeover(state: &Mirror, desired: Option<&Entry>) -> bool {
    if state.mode != Mode::Manual {
        return false;
    }
    match desired {
        Some(entry) if entry.play_state() == PlayState::Playing => {
            state.manual_song.as_deref() != Some(entry.id.as_str()) || state.manual_was_paused
        }
        _ => false,
    }
}

fn stop_track(state: &mut Mirror) {
    if let Some(handle) = state.handle.take() {
        let _ = handle.stop();
    }
    state.song_id = None;
    state.paused = false;
    state.title.clear();
    state.artist.clear();
}

async fn ensure_connected(ctx: &Context, target: Target) -> Result<bool> {
    let shared = shared();
    let manager = songbird::serenity::get(ctx)
        .await
        .ok_or_else(|| anyhow!("songbird manager missing"))?;

    if let Some(call) = manager.get(target.guild) {
        let connected = {
            let call = call.lock().await;
            call.current_channel()
                .is_some_and(|current| current.0.get() == target.channel.get())
                && call.current_connection().is_some()
        };
        if connected {
            return Ok(true);
        }
    }

    // songbird cancels an in-progress join when a second one arrives, so never
    // issue a concurrent join for the same guild.
    if !shared.joining.lock().await.insert(target.guild) {
        return Ok(false);
    }

    let result = manager.join(target.guild, target.channel).await;
    shared.joining.lock().await.remove(&target.guild);
    match result {
        Ok(_) => {
            tracing::info!(guild = %target.guild, channel = %target.channel, "joined voice channel");
            Ok(true)
        }
        Err(error) => {
            tracing::warn!(guild = %target.guild, "voice join failed: {error:?}");
            Ok(false)
        }
    }
}

async fn connected_call(ctx: &Context, guild_id: GuildId) -> Result<Arc<Mutex<Call>>> {
    songbird::serenity::get(ctx)
        .await
        .ok_or_else(|| anyhow!("songbird manager missing"))?
        .get(guild_id)
        .ok_or_else(|| anyhow!("no voice call for guild {guild_id}"))
}

async fn leave_voice(ctx: &Context, guild_id: GuildId) -> Result<()> {
    if let Some(manager) = songbird::serenity::get(ctx).await {
        manager
            .leave(guild_id)
            .await
            .with_context(|| format!("leave guild {guild_id}"))?;
    }
    Ok(())
}

pub async fn run() -> Result<()> {
    let cfg = Config::from_env(true)?;
    let shared = Arc::new(Shared::new(cfg)?);
    SHARED
        .set(shared.clone())
        .map_err(|_| anyhow!("already initialized"))?;

    let info = shared.nav.ping().await.context("Navidrome ping failed")?;
    tracing::info!(
        server = %info.server_version,
        playback_report = info.playback_report,
        "Navidrome reachable"
    );
    if !info.playback_report {
        tracing::warn!(
            "server does not advertise OpenSubsonic playbackReport; pause/seek sync will be limited"
        );
    }

    let intents = GatewayIntents::GUILDS | GatewayIntents::GUILD_VOICE_STATES;
    let mut client = Client::builder(&shared.cfg.discord_token, intents)
        .event_handler(Handler)
        .register_songbird()
        .await
        .context("create Discord client")?;

    client.start().await.context("Discord client stopped")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(position_ms: u64, duration: u64) -> Entry {
        Entry {
            id: "id".to_string(),
            title: String::new(),
            artist: String::new(),
            duration,
            cover_art: None,
            position_ms,
            state: Some("playing".to_string()),
            player_name: Some("Feishin".to_string()),
            minutes_ago: 0,
        }
    }

    #[test]
    fn offset_adds_lead() {
        assert_eq!(start_offset_ms(&entry(10_000, 200), 400), 10_400);
    }

    #[test]
    fn offset_clamps_near_end() {
        assert_eq!(start_offset_ms(&entry(199_800, 200), 400), 199_000);
    }

    #[test]
    fn offset_never_negative() {
        assert_eq!(start_offset_ms(&entry(0, 0), 0), 0);
    }

    fn manual_state(song: &str, was_paused: bool) -> Mirror {
        Mirror {
            mode: Mode::Manual,
            manual_song: Some(song.to_string()),
            manual_was_paused: was_paused,
            ..Default::default()
        }
    }

    #[test]
    fn takeover_on_new_feishin_track() {
        let state = manual_state("old", false);
        assert!(should_takeover(&state, Some(&entry(0, 200))));
    }

    #[test]
    fn no_takeover_for_same_playing_track() {
        let mut state = manual_state("id", false);
        let entry = entry(0, 200);
        state.manual_song = Some(entry.id.clone());
        assert!(!should_takeover(&state, Some(&entry)));
    }

    #[test]
    fn takeover_after_feishin_resume() {
        let mut state = manual_state("id", true);
        let entry = entry(0, 200);
        state.manual_song = Some(entry.id.clone());
        assert!(should_takeover(&state, Some(&entry)));
    }

    #[test]
    fn no_takeover_in_mirror_mode() {
        let mut state = manual_state("old", true);
        state.mode = Mode::Mirror;
        assert!(!should_takeover(&state, Some(&entry(0, 200))));
    }
}
