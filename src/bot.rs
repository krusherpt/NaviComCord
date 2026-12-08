use crate::config::Config;
use crate::navidrome::{Entry, Navidrome, PlayState};
use anyhow::{anyhow, Context as _, Result};
use serde_json::json;
use serenity::all::*;
use songbird::input::{HttpRequest, Input};
use songbird::tracks::TrackHandle;
use songbird::{Call, SerenityInit};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};
use tokio::sync::Mutex;

pub static SHARED: OnceLock<Arc<Shared>> = OnceLock::new();

pub fn shared() -> &'static Arc<Shared> {
    SHARED.get().expect("shared state initialized")
}

pub struct Shared {
    pub cfg: Config,
    pub nav: Navidrome,
    pub http: reqwest::Client,
    pub state: Mutex<Mirror>,
    pub channel_id: Mutex<Option<ChannelId>>,
    pub active: AtomicBool,
    pub force_resync: AtomicBool,
    joining: AtomicBool,
    poller_started: AtomicBool,
}

impl Shared {
    pub fn new(cfg: Config) -> Result<Self> {
        let nav = Navidrome::new(&cfg)?;
        let http = nav.http();
        Ok(Self {
            channel_id: Mutex::new(cfg.voice_channel_id.map(ChannelId::new)),
            active: AtomicBool::new(cfg.voice_channel_id.is_some()),
            force_resync: AtomicBool::new(false),
            joining: AtomicBool::new(false),
            poller_started: AtomicBool::new(false),
            cfg,
            nav,
            http,
            state: Mutex::new(Mirror::default()),
        })
    }
}

#[derive(Default)]
pub struct Mirror {
    pub song_id: Option<String>,
    pub title: String,
    pub artist: String,
    pub handle: Option<TrackHandle>,
    pub base_ms: i64,
    pub paused: bool,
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

        let shared = shared().clone();
        let command = json!([{
            "name": "navicomcord",
            "description": "Mirror this Navidrome player's playback into a voice channel",
            "dm_permission": false,
            "options": [{
                "type": 3,
                "name": "action",
                "description": "join, leave, status or resync",
                "required": true,
                "choices": [
                    {"name": "join", "value": "join"},
                    {"name": "leave", "value": "leave"},
                    {"name": "status", "value": "status"},
                    {"name": "resync", "value": "resync"}
                ]
            }]
        }]);

        let result = match shared.cfg.guild_id {
            Some(id) => {
                ctx.http
                    .create_guild_commands(GuildId::new(id), &command)
                    .await
            }
            None => ctx.http.create_global_commands(&command).await,
        };
        if let Err(error) = result {
            tracing::warn!("command registration failed: {error}");
        }

        if shared
            .poller_started
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
        {
            tokio::spawn(poll_loop(ctx.clone()));
        }

        if shared.active.load(Ordering::SeqCst) {
            let channel = *shared.channel_id.lock().await;
            if let (Some(guild), Some(channel)) = (shared.cfg.guild_id, channel) {
                tokio::spawn(async move {
                    if let Err(error) = ensure_connected(&ctx, GuildId::new(guild), channel).await {
                        tracing::warn!("auto-join failed: {error:#}");
                    }
                });
            }
        }
    }

    async fn interaction_create(&self, ctx: Context, interaction: Interaction) {
        let Interaction::Command(command) = interaction else {
            return;
        };
        if command.data.name != "navicomcord" {
            return;
        }

        let action = command
            .data
            .options
            .iter()
            .find(|option| option.name == "action")
            .and_then(|option| match &option.value {
                CommandDataOptionValue::String(value) => Some(value.clone()),
                _ => None,
            })
            .unwrap_or_default();

        let reply = match action.as_str() {
            "join" => command_join(&ctx, &command).await,
            "leave" => command_leave(&ctx, &command).await,
            "status" => command_status().await,
            "resync" => command_resync().await,
            other => format!("unknown action `{other}`"),
        };

        let response = CreateInteractionResponse::Message(
            CreateInteractionResponseMessage::new()
                .content(reply)
                .ephemeral(true),
        );
        if let Err(error) = command.create_response(&ctx.http, response).await {
            tracing::warn!("interaction response failed: {error}");
        }
    }
}

async fn command_join(ctx: &Context, command: &CommandInteraction) -> String {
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
    *shared.channel_id.lock().await = Some(channel);
    shared.active.store(true, Ordering::SeqCst);

    let ctx = ctx.clone();
    tokio::spawn(async move {
        if let Err(error) = ensure_connected(&ctx, guild_id, channel).await {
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
    shared.active.store(false, Ordering::SeqCst);
    {
        let mut state = shared.state.lock().await;
        stop_track(&mut state);
    }
    if let Err(error) = leave_voice(ctx, guild_id).await {
        return format!("Left, but the voice disconnect failed: {error:#}");
    }
    "Left the voice channel. `/navicomcord action:join` resumes mirroring.".to_string()
}

async fn command_status() -> String {
    let shared = shared();
    let (song, artist, title, base, paused, handle, error) = {
        let state = shared.state.lock().await;
        (
            state.song_id.clone(),
            state.artist.clone(),
            state.title.clone(),
            state.base_ms,
            state.paused,
            state.handle.clone(),
            state.last_error.clone(),
        )
    };

    let Some(_) = song else {
        return match error {
            Some(error) => format!("Nothing playing. Last error: {error}"),
            None => "Nothing playing.".to_string(),
        };
    };

    let position = match handle {
        Some(handle) => match handle.get_info().await {
            Ok(info) => format!(
                "{:.1}s",
                (base + info.position.as_millis() as i64) as f64 / 1000.0
            ),
            Err(_) => "unknown".to_string(),
        },
        None => "unknown".to_string(),
    };

    format!(
        "`{} - {}` at {}{} (sync lead {} ms)",
        artist,
        title,
        position,
        if paused { " (paused)" } else { "" },
        shared.cfg.sync_lead_ms
    )
}

async fn command_resync() -> String {
    shared().force_resync.store(true, Ordering::SeqCst);
    "Resyncing to the source position on the next poll.".to_string()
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
            shared.state.lock().await.last_error = Some(message);
        }
    }
}

async fn tick(ctx: &Context, shared: &Shared) -> Result<()> {
    let Some(guild_id) = shared.cfg.guild_id else {
        return Ok(());
    };
    let guild_id = GuildId::new(guild_id);
    let Some(channel) = *shared.channel_id.lock().await else {
        return Ok(());
    };

    let entries = shared.nav.now_playing().await?;
    let desired = shared.nav.pick(entries);

    let Some(entry) = desired else {
        let mut state = shared.state.lock().await;
        stop_track(&mut state);
        let idle = state
            .last_activity
            .map(|last| last.elapsed().as_secs() > shared.cfg.idle_leave_secs)
            .unwrap_or(false);
        drop(state);
        if idle {
            tracing::info!("nothing playing, leaving voice after idle timeout");
            leave_voice(ctx, guild_id).await?;
            shared.state.lock().await.last_activity = None;
        }
        return Ok(());
    };

    if entry.id.is_empty() {
        return Ok(());
    }

    if !ensure_connected(ctx, guild_id, channel).await? {
        return Ok(());
    }

    let force = shared.force_resync.swap(false, Ordering::SeqCst);
    let (current_song, has_handle) = {
        let state = shared.state.lock().await;
        (state.song_id.clone(), state.handle.is_some())
    };

    let song_changed = current_song.as_deref() != Some(entry.id.as_str());
    if song_changed || !has_handle || force {
        let offset = start_offset_ms(&entry, shared.cfg.sync_lead_ms);
        start_track(ctx, shared, guild_id, &entry, offset).await?;
        return Ok(());
    }

    match entry.play_state() {
        PlayState::Paused => {
            let mut state = shared.state.lock().await;
            if let Some(handle) = &state.handle {
                let _ = handle.pause();
            }
            state.paused = true;
            state.last_activity = Some(Instant::now());
            Ok(())
        }
        PlayState::Playing => {
            let (handle, base, was_paused) = {
                let state = shared.state.lock().await;
                (state.handle.clone(), state.base_ms, state.paused)
            };
            let Some(handle) = handle else {
                let offset = start_offset_ms(&entry, shared.cfg.sync_lead_ms);
                return start_track(ctx, shared, guild_id, &entry, offset).await;
            };

            if was_paused {
                let _ = handle.play();
                shared.state.lock().await.paused = false;
            }

            let target = entry.position_ms as i64 + shared.cfg.sync_lead_ms;
            match handle.get_info().await {
                Ok(info) => {
                    let actual = base + info.position.as_millis() as i64;
                    tracing::debug!(
                        actual_ms = actual,
                        target_ms = target,
                        drift_ms = actual - target,
                        "sync check"
                    );
                    if (actual - target).abs() > shared.cfg.resync_threshold_ms {
                        tracing::info!(
                            drift_ms = actual - target,
                            title = %entry.title,
                            "stream drifted, restarting at source position"
                        );
                        let offset = start_offset_ms(&entry, shared.cfg.sync_lead_ms);
                        start_track(ctx, shared, guild_id, &entry, offset).await?;
                    }
                }
                Err(_) => {
                    // The track ended: if the source is also at the end, wait
                    // for the next entry instead of restarting a dead song.
                    let remaining = entry
                        .duration
                        .saturating_mul(1000)
                        .saturating_sub(entry.position_ms);
                    if remaining > 2000 {
                        let offset = start_offset_ms(&entry, shared.cfg.sync_lead_ms);
                        start_track(ctx, shared, guild_id, &entry, offset).await?;
                    } else {
                        let mut state = shared.state.lock().await;
                        stop_track(&mut state);
                    }
                }
            }
            shared.state.lock().await.last_activity = Some(Instant::now());
            Ok(())
        }
        PlayState::Stopped => {
            let mut state = shared.state.lock().await;
            stop_track(&mut state);
            Ok(())
        }
    }
}

async fn start_track(
    ctx: &Context,
    shared: &Shared,
    guild_id: GuildId,
    entry: &Entry,
    offset_ms: u64,
) -> Result<()> {
    let call = connected_call(ctx, guild_id).await?;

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

    let mut state = shared.state.lock().await;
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
        title = %entry.title,
        artist = %entry.artist,
        offset_ms,
        "streaming"
    );
    Ok(())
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

async fn ensure_connected(ctx: &Context, guild_id: GuildId, channel: ChannelId) -> Result<bool> {
    let shared = shared();
    let manager = songbird::serenity::get(ctx)
        .await
        .ok_or_else(|| anyhow!("songbird manager missing"))?;

    if let Some(call) = manager.get(guild_id) {
        let connected = {
            let call = call.lock().await;
            call.current_channel()
                .is_some_and(|current| current.0.get() == channel.get())
                && call.current_connection().is_some()
        };
        if connected {
            return Ok(true);
        }
    }

    // A join is already in flight. songbird cancels an in-progress join when a
    // second one arrives, so never issue a concurrent join.
    if shared.joining.swap(true, Ordering::SeqCst) {
        return Ok(false);
    }

    let result = manager.join(guild_id, channel).await;
    shared.joining.store(false, Ordering::SeqCst);
    match result {
        Ok(_) => {
            tracing::info!(%channel, "joined voice channel");
            Ok(true)
        }
        Err(error) => {
            tracing::warn!("voice join failed: {error:?}");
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
}
