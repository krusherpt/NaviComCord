<p align="center">
  <h1 align="center">NaviComCord</h1>
  <p align="center">Navidrome companion for Discord — mirror what you play in Feishin into a voice channel.</p>
</p>

NaviComCord is a self-hosted Discord bot that follows your Navidrome playback and
streams the same track into a voice channel. It is not a command-driven music bot:
you keep using [Feishin](https://github.com/jeffvli/feishin) (or any
Subsonic/OpenSubsonic client), and everyone in the voice channel hears the same
music. Pauses, resumes, skips and seeks are followed; drift is corrected by
re-requesting the stream at the source position.

```mermaid
flowchart LR
  F[Feishin] -- scrobble + reportPlayback --> N[Navidrome]
  B[NaviComCord] -- getNowPlaying (2s) --> N
  B -- stream?format=mp3&timeOffset --> N
  B -- Opus / Discord RTP --> D[Voice channel]
```

## How it works

1. Polls `getNowPlaying` on the Subsonic API every `POLL_INTERVAL_MS`.
2. Selects the entry whose `playerName` matches `NAVIDROME_PLAYER_NAME` (`Feishin` by default).
3. Reads the OpenSubsonic `playbackReport` fields — `state` (`playing` / `paused` / `stopped`),
   `positionMs` — and starts the Subsonic `stream` endpoint at that position plus
   `SYNC_LEAD_MS` of output-latency compensation.
4. Every poll compares the decoder's actual position with the source; a drift larger
   than `RESYNC_THRESHOLD_MS` restarts the stream at the correct offset.
5. Leaves the voice channel after `IDLE_LEAVE_SECS` with nothing playing and
   rejoins when playback resumes.

Requires Navidrome 0.65+ (or any server advertising the OpenSubsonic
`playbackReport` extension) for pause/seek sync. Without it the bot still follows
track changes, but starts each track at offset 0.

## Requirements

- Rust 1.83+
- A Discord application/bot
- Navidrome with the Subsonic API enabled
- `libopus` (built from source by `audiopus_sys`; needs `cmake` on Linux)

The bot does its own decoding/re-encoding in Rust (symphonia + songbird); no
external `ffmpeg` is needed. Navidrome transcodes to `STREAM_FORMAT` server-side.

## Discord setup

1. [Discord Developer Portal](https://discord.com/developers/applications) → **New Application** → **Bot** → **Reset Token**.
2. No privileged intents are required (`GUILDS` and `GUILD_VOICE_STATES` only).
3. Invite the bot with `bot` + `applications.commands` scopes and the
   **Connect** and **Speak** permissions:

   ```
   https://discord.com/api/oauth2/authorize?client_id=YOUR_APP_ID&permissions=3145728&scope=bot%20applications.commands
   ```

> The invite must include the **`bot`** scope. Opening the app from the
> applications list with only `applications.commands` registers the commands but
> does not add the bot user, so voice joins fail with a gateway timeout.

## Configuration

Copy `.env.example` to `.env`:

| Variable | Default | Meaning |
| --- | --- | --- |
| `DISCORD_TOKEN` | — | Bot token (required) |
| `NAVIDROME_URL` | — | Base URL, e.g. `https://navidrome.example.com` |
| `NAVIDROME_API_KEY` | — | Preferred: player API key from the Navidrome UI |
| `NAVIDROME_USER` / `NAVIDROME_PASSWORD` | — | Used when no API key is set |
| `NAVIDROME_PLAYER_NAME` | `Feishin` | Player to follow; empty follows any player |
| `POLL_INTERVAL_MS` | `2000` | Now-playing poll interval |
| `STREAM_FORMAT` | `mp3` | Server-side transcode format (`mp3`, `opus`, `flac`, `aac`) |
| `STREAM_BITRATE_KBPS` | `192` | Transcode bitrate |
| `SYNC_LEAD_MS` | `1800` | Start ahead of the source position |
| `RESYNC_THRESHOLD_MS` | `2500` | Drift that triggers a restart |
| `IDLE_LEAVE_SECS` | `300` | Leave voice after this long with nothing playing |

## Run

```sh
# Validate Navidrome credentials and see what would be mirrored (no Discord needed)
cargo run --release -- --check

# Search the library, no Discord needed
cargo run --release -- --search "karetus"

# Run the bot
cargo run --release
```

Join a voice channel and run:

| Command | Effect |
| --- | --- |
| `/njoinme` | Join your channel and mirror the followed Navidrome player |
| `/nplay query:… [kind:song\|album\|artist] [count:1-50]` | Play from the library; `album` queues the album, `artist` queues the discography (up to `count`) |
| `/nskip` | Skip the current manual track |
| `/npause` | Pause or resume the manual queue |
| `/nstop` | Stop playback and clear the manual queue |
| `/nleave` | Disconnect from the voice channel |

Commands are `n`-prefixed so they do not collide with another music bot's
`/play` in the same server.

`/nplay` offers Discord autocomplete: type 2+ characters in `query` and it lists
the top 10 matches for the selected `kind` (songs by default); picking one plays
it directly. `/nplay` switches that guild to manual mode; Feishin takes over again
as soon as it starts or changes a playing track (or `/njoinme` re-arms it
explicitly). While music plays, the bot sets its Discord activity to `Playing <title> —
<artist>`. Discord bot profiles are text-only: there is no API for a bot to show
cover art in its presence, and NaviComCord does not post chat messages.
`/joinme` and `/play` work per guild, so one process can serve several servers
at once; each guild has its own player state, queue and drift correction.

## Docker

```sh
cp .env.example .env    # fill in token + Navidrome credentials
docker compose up -d --build
docker compose logs -f
```

The compose file reads `.env` at runtime; the image contains only the binary.
`docker compose restart` picks up `.env` changes.

## Troubleshooting## Troubleshooting

- `gateway response from Discord timed out`: the bot is not a member of the
  guild, or cannot see the channel. Check `GET /users/@me/guilds` with its token
  and re-invite with the `bot` scope.
- No audio, but the join succeeds: check `STREAM_FORMAT` against the server's
  transcoding support; `mp3` is the safest.

## Limitations

- One voice channel per guild; one followed Navidrome player at a time.
- Manual `/play` temporarily replaces mirroring in that guild; `/joinme` restores it.
- Sync precision is bounded by the server's playback report cadence and by Discord's
  voice latency (roughly ±1 s after resync).
- The bot re-encodes to Opus at Songbird's default bitrate; it does not use Opus
  passthrough because Navidrome serves Ogg Opus rather than WebM Opus.
- Voice joins must be single-flight: songbird cancels an in-progress join when a
  second one is requested, so NaviComCord issues one join at a time.
- Credentials live in `.env`; the streaming URL contains them, so do not log it.

## License

MIT
