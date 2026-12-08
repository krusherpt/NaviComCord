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

        let commands = json!([
            {
                "name": "joinme",
                "description": "Join my voice channel and mirror my Navidrome playback",
                "dm_permission": false,
                "contexts": [0]
            },
            {
                "name": "leave",
                "description": "Stop mirroring and leave the voice channel",
                "dm_permission": false,
                "contexts": [0]
            }
        ]);

        for guild in &ready.guilds {
            if let Err(error) = ctx.http.create_guild_commands(guild.id, &commands).await {
                tracing::warn!(guild = %guild.id, "command registration failed: {error}");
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
        let Interaction::Command(command) = interaction else {
            return;
        };

        let reply = match command.data.name.as_str() {
            "joinme" => command_joinme(&ctx, &command).await,
            "leave" => command_leave(&ctx, &command).await,
            _ => return,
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
    {
        let mirror = shared.mirror_for(guild_id).await;
        let mut state = mirror.lock().await;
        stop_track(&mut state);
    }
    if let Err(error) = leave_voice(ctx, guild_id).await {
        return format!("Left, but the voice disconnect failed: {error:#}");
    }
    "Left the voice channel. `/navicomcord action:join` resumes mirroring.".to_string()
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

    for target in targets {
        let result = match &desired {
            Some(entry) if !entry.id.is_empty() => {
                if !ensure_connected(ctx, target).await? {
                    continue;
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
    Ok(())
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
