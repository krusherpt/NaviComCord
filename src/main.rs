mod bot;
mod config;
mod navidrome;

use anyhow::{Context, Result};
use config::Config;
use tracing_subscriber::EnvFilter;

#[tokio::main]
async fn main() -> Result<()> {
    dotenvy::dotenv().ok();
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| EnvFilter::new("navicomcord=info,songbird=warn,serenity=warn")),
        )
        .init();

    let args: Vec<String> = std::env::args().collect();
    if args.iter().any(|arg| arg == "--check") {
        return check().await;
    }
    if let Some(index) = args.iter().position(|arg| arg == "--search") {
        return search(args.get(index + 1).map(String::as_str).unwrap_or_default()).await;
    }

    bot::run().await
}

/// Print library matches, without Discord.
async fn search(query: &str) -> Result<()> {
    let cfg = Config::from_env(false)?;
    let nav = navidrome::Navidrome::new(&cfg)?;
    let songs = nav.search_songs(query, 10).await?;
    if songs.is_empty() {
        println!("no songs matching {query:?}");
        return Ok(());
    }
    for song in songs {
        println!(
            "{:>4}  {} — {}  [{}]  id={}",
            format!("{}:{:02}", song.duration / 60, song.duration % 60),
            song.artist,
            song.title,
            song.album,
            song.id
        );
    }
    Ok(())
}

/// Validate credentials and show what the bot would mirror, without Discord.
async fn check() -> Result<()> {
    let cfg = Config::from_env(false)?;
    let nav = navidrome::Navidrome::new(&cfg)?;

    let info = nav.ping().await.context("Navidrome ping failed")?;
    println!(
        "Navidrome {} ({}), openSubsonic={}, playbackReport={}",
        info.server_version, info.kind, info.open_subsonic, info.playback_report
    );

    let entries = nav.now_playing().await?;
    if entries.is_empty() {
        println!("Nothing playing.");
        return Ok(());
    }

    for entry in &entries {
        println!(
            "player={:?} state={} position={}ms duration={}s id={} {} - {}",
            entry.player_name,
            entry.state.as_deref().unwrap_or("unknown"),
            entry.position_ms,
            entry.duration,
            entry.id,
            entry.artist,
            entry.title
        );
    }

    match nav.pick(entries) {
        Some(entry) => {
            let offset = bot::start_offset_ms(&entry, cfg.sync_lead_ms);
            println!(
                "selected: {} - {} at {}ms -> start at {}ms",
                entry.artist, entry.title, entry.position_ms, offset
            );
            println!(
                "stream: {}",
                nav.stream_url_preview(&entry.id, offset / 1000)
            );
        }
        None => println!(
            "No entry matches NAVIDROME_PLAYER_NAME={:?}.",
            cfg.player_name
        ),
    }

    Ok(())
}
