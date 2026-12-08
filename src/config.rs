use anyhow::{bail, Context, Result};
use std::env;
use std::str::FromStr;

#[derive(Debug, Clone)]
pub struct Config {
    pub discord_token: String,
    pub guild_id: Option<u64>,
    pub voice_channel_id: Option<u64>,
    pub navidrome_url: String,
    pub navidrome_user: Option<String>,
    pub navidrome_password: Option<String>,
    pub navidrome_api_key: Option<String>,
    /// Navidrome player name to follow ("Feishin" by default). `None` follows any player.
    pub player_name: Option<String>,
    pub poll_interval_ms: u64,
    pub stream_format: String,
    pub stream_bitrate_kbps: u32,
    /// How far ahead of the reported position to start the stream, covering
    /// decode + Discord output latency.
    pub sync_lead_ms: i64,
    /// Restart the stream when the bot drifts this far from the source position.
    pub resync_threshold_ms: i64,
    /// Leave the voice channel after this long with nothing playing.
    pub idle_leave_secs: u64,
}

impl Config {
    pub fn from_env(require_discord: bool) -> Result<Self> {
        let discord_token = opt("DISCORD_TOKEN").unwrap_or_default();
        if require_discord && discord_token.is_empty() {
            bail!("DISCORD_TOKEN is required");
        }

        let navidrome_url = opt("NAVIDROME_URL")
            .context("NAVIDROME_URL is required")?
            .trim_end_matches('/')
            .to_string();
        if !navidrome_url.starts_with("http://") && !navidrome_url.starts_with("https://") {
            bail!("NAVIDROME_URL must start with http:// or https://");
        }

        let navidrome_api_key = opt("NAVIDROME_API_KEY");
        let navidrome_user = opt("NAVIDROME_USER");
        let navidrome_password = opt("NAVIDROME_PASSWORD");
        if navidrome_api_key.is_none() && (navidrome_user.is_none() || navidrome_password.is_none())
        {
            bail!("set NAVIDROME_API_KEY, or NAVIDROME_USER and NAVIDROME_PASSWORD");
        }

        let player_name = opt("NAVIDROME_PLAYER_NAME").or_else(|| Some("Feishin".to_string()));

        Ok(Self {
            discord_token,
            guild_id: opt("DISCORD_GUILD_ID")
                .map(|v| num(&v, "DISCORD_GUILD_ID"))
                .transpose()?,
            voice_channel_id: opt("DISCORD_VOICE_CHANNEL_ID")
                .map(|v| num(&v, "DISCORD_VOICE_CHANNEL_ID"))
                .transpose()?,
            navidrome_url,
            navidrome_user,
            navidrome_password,
            navidrome_api_key,
            player_name,
            poll_interval_ms: opt("POLL_INTERVAL_MS")
                .map(|v| num(&v, "POLL_INTERVAL_MS"))
                .transpose()?
                .unwrap_or(2000),
            stream_format: opt("STREAM_FORMAT").unwrap_or_else(|| "mp3".to_string()),
            stream_bitrate_kbps: opt("STREAM_BITRATE_KBPS")
                .map(|v| num(&v, "STREAM_BITRATE_KBPS"))
                .transpose()?
                .unwrap_or(192),
            sync_lead_ms: opt("SYNC_LEAD_MS")
                .map(|v| num(&v, "SYNC_LEAD_MS"))
                .transpose()?
                .unwrap_or(400),
            resync_threshold_ms: opt("RESYNC_THRESHOLD_MS")
                .map(|v| num(&v, "RESYNC_THRESHOLD_MS"))
                .transpose()?
                .unwrap_or(2500),
            idle_leave_secs: opt("IDLE_LEAVE_SECS")
                .map(|v| num(&v, "IDLE_LEAVE_SECS"))
                .transpose()?
                .unwrap_or(300),
        })
    }
}

fn opt(name: &str) -> Option<String> {
    env::var(name)
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

fn num<T: FromStr>(value: &str, name: &str) -> Result<T>
where
    T::Err: std::fmt::Display,
{
    value
        .parse()
        .map_err(|e| anyhow::anyhow!("{name} is invalid: {e}"))
}
