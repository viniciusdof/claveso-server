# Claveso

> [!WARNING]
> Claveso is in early development. Releases are pre-1.0 builds: features are missing, things will
> change, and there is no upgrade path between versions. Expect to reset the database and
> configuration when you upgrade.

Claveso is a self-hosted, headless music server written in Rust. It indexes your library, streams
and transcodes the audio, and keeps playback in sync across your devices through **Connect**: remote
control, device presence and handoff from one device to another.

There is no built-in player: clients use the HTTP and WebSocket API, and the web UI only covers
server admin (`/admin`) and your own account (`/account`).

## Contents

- [Features](#features)
- [Clients](#clients)
- [Install](#install)
- [First run](#first-run)
- [Configuration](#configuration)
- [Reverse proxy](#reverse-proxy)
- [Command line](#command-line)
- [Backups](#backups)
- [Connectors](#connectors)
- [API and SDK](#api-and-sdk)
- [Observability](#observability)
- [Development](#development)
- [License](#license)

## Features

- **Multiple users and libraries.** Each user only sees the libraries they have been granted, so one
  server can hold private libraries alongside shared household ones.
- **Rich catalog.** Reads multiple artists, album artists, genres, sort names, disc subtitles, track
  and disc totals, ReplayGain/R128, MusicBrainz IDs and ISRC from tags. Search uses SQLite FTS5.
  Album identity stays stable across rescans.
- **Scanning that stays safe on network storage.** Scheduled and manual scans work over NFS, SMB and
  Docker mounts. Scheduled scans skip folders whose listing has not changed; manual scans re-check
  every folder. An optional local filesystem watcher (`scan.watch_debounce_ms` in `/admin/settings`,
  off at 0) scans changed folders after a quiet delay. A scan that would suddenly mark most of a
  library as missing, as happens with an unmounted drive, stops and asks first.
- **Streaming and transcoding.** Original files are served with HTTP `Range` support. FFmpeg
  transcodes on demand with client negotiation (maximum bitrate and accepted containers), returning
  the original file when it fits or the best compatible admin-defined profile; seeking, a disk cache
  and limits per server and per user.
- **Connect.** The server holds the queue, the active device and the playback position. Any device
  can control playback, and playback can move to any player device. Shared household devices and Jam
  sessions are supported; in a Jam, contributors can only add to the queue.
- **Listening history and favorites.** Every play and skip is recorded, and offline plays sync later
  without duplicates. Each user can favorite tracks, albums and artists.
- **Playlists.** Regular playlists with conflict-safe edits, rule-based smart playlists built
  from tags, libraries, play history, skips, favorites and dates, and M3U/M3U8 import/export.
  `.m3u`/`.m3u8` files inside a library folder become read-only shared playlists kept in sync by
  scans, matching entries by path and then `#EXTINF` metadata.
- **Autoplay.** Picks tracks for a seed track or artist from what the user can play, using similar
  artists and tracks, genres, favorites and listening history, and appends them to the Connect queue.
- **Lyrics.** Synced and plain lyrics from `.lrc`, `.ttml`, `.srt` and `.txt` sidecars and
  embedded tags, with remote lyrics as a fallback.
- **Audio analysis.** Loudness normalization and waveforms are computed in the background.
- **Connectors.** ListenBrainz and Last.fm for scrobbling and now playing, LRCLIB for lyrics,
  ListenBrainz and Last.fm for metadata, similar artists, similar tracks and top tracks, and Deezer
  for artist images, similar artists and top tracks. They are opt-in and kept behind a single
  network gate.
- **Operations.** A single binary with embedded SQLite, `/healthz` and `/readyz` probes, graceful
  shutdown, automatic backups and OpenTelemetry instrumentation.

## Clients

- [claveso-client](https://github.com/viniciusdof/claveso-client) is the official client, in two
  forms: a terminal UI and a desktop app. Both are built on `claveso-sdk` and support Connect remote
  control and handoff.
- To build your own, use `claveso-sdk` (Rust), which wraps the HTTP API and Connect. Clients in
  other languages can work from the OpenAPI document the server publishes (see
  [API and SDK](#api-and-sdk)).
- Subsonic apps don't work yet. An OpenSubsonic compatibility layer is planned once the server and
  its own clients are complete.

## Install

### Container

Each release publishes a multi-arch image (`linux/amd64`, `linux/arm64`) to
`ghcr.io/viniciusdof/claveso-server`. The image runs as a non-root user, includes FFmpeg, keeps its
data in `/data` and checks its own health against `/readyz`.

```sh
podman run -d --name claveso \
  -p 3000:3000 \
  -v claveso-data:/data \
  -v /path/to/music:/music:ro \
  ghcr.io/viniciusdof/claveso-server:0.1.1
```

### Release binary

Every [release](https://github.com/viniciusdof/claveso-server/releases) includes
`claveso-server-linux-amd64.tar.gz` and `claveso-server-linux-arm64.tar.gz`, each with a `.sha256`
checksum. The archive contains the binary, `claveso.toml.example` and the licenses. Install FFmpeg
separately: it is needed for transcoding and audio analysis.

```sh
sha256sum -c claveso-server-linux-amd64.tar.gz.sha256
tar -xzf claveso-server-linux-amd64.tar.gz
cd claveso-server-linux-amd64
./claveso-server
```

### From source

You need the Rust toolchain pinned in `mise.toml`, plus FFmpeg on the `PATH`.

```sh
cargo build --release --locked -p claveso-server
./target/release/claveso-server
```

## First run

1. Start the server. While no users exist, it logs a one-time setup code:
   `no users yet: open /setup and enter this code`.
2. Open `http://localhost:3000/setup`, enter the code and create the first admin.
3. Follow the welcome steps: add a music folder, run the first scan, and create other users.

After that, everyone signs in at `/sign-in`. Admins land on `/admin`, everyone else on `/account`.
The web pages are in English or Brazilian Portuguese: each user picks one in
`/account/preferences`, otherwise the browser's language decides.

## Configuration

Settings come from three places, in increasing priority: the built-in defaults, an optional
`claveso.toml`, and `CLAVESO_*` environment variables. The server reads `./claveso.toml`, or the
file set in `CLAVESO_CONFIG`. [`claveso.toml.example`](claveso.toml.example) lists every key with
its default and its environment variable.

| Key                           | Environment variable                  | Default                    |
| ----------------------------- | ------------------------------------- | -------------------------- |
| `server.host`                 | `CLAVESO_SERVER_HOST`                 | `127.0.0.1`                |
| `server.port`                 | `CLAVESO_SERVER_PORT`                 | `3000`                     |
| `server.public_url`           | `CLAVESO_SERVER_PUBLIC_URL`           | unset                      |
| `server.trusted_proxies`      | `CLAVESO_SERVER_TRUSTED_PROXIES`      | none                       |
| `server.cors_allowed_origins` | `CLAVESO_SERVER_CORS_ALLOWED_ORIGINS` | none                       |
| `storage.data_dir`            | `CLAVESO_STORAGE_DATA_DIR`            | `data`                     |
| `storage.backups_dir`         | `CLAVESO_STORAGE_BACKUPS_DIR`         | `<data_dir>/backups`       |
| `streaming.ffmpeg_path`       | `CLAVESO_STREAMING_FFMPEG_PATH`       | `ffmpeg`                   |
| `connectors.outbound`         | `CLAVESO_CONNECTORS_OUTBOUND`         | `true`                     |
| —                             | `CLAVESO_SECRET_KEY`                  | `<data_dir>/secret.key`    |
| `logging.filter`              | `CLAVESO_LOGGING_FILTER`, `RUST_LOG`  | `warn,claveso_server=info` |
| `logging.format`              | `CLAVESO_LOGGING_FORMAT`              | `pretty` (or `json`)       |
| `openapi.enabled`             | `CLAVESO_OPENAPI_ENABLED`             | `true`                     |

The file and environment hold operator-level settings. Day-to-day settings, such as scan schedules,
transcoding limits and profiles, the listen rule, history retention, backups and connectors, are
stored in the database and edited in `/admin`. They apply without a restart.

## Reverse proxy

Behind Caddy, Nginx or Traefik:

- Set `server.public_url` to the address browsers use (for example `https://music.example.com`). An
  `https` URL makes the web session cookies `Secure`, and Last.fm sign-in needs it to build its
  callback URL.
- Add the proxy's address to `server.trusted_proxies` so the server sees each client's real IP,
  which its sign-in rate limits rely on.
- Forward WebSocket upgrades for `/ws/v1/connect`.
- Don't buffer responses on `/api/v1/tracks/*/stream`, so audio starts playing immediately.

A minimal Caddyfile, which handles WebSockets on its own:

```caddyfile
music.example.com {
	reverse_proxy 127.0.0.1:3000
}
```

## Command line

Running `claveso-server` with no subcommand starts the server. `claveso-server --help` lists every
command. The full list:

```sh
claveso-server serve                                     # run the server (default)
claveso-server user create <name> [--admin] [--password-stdin]
claveso-server user reset-password <name> [--password-stdin]
claveso-server backup [--out <file>]                     # write a database backup now
claveso-server backup list                               # newest first
claveso-server restore <file> [--yes]                    # the server must be stopped
```

`user` and `backup` work while the server is running. `user reset-password` is also how you recover
a forgotten admin password.

## Backups

By default the server backs up its database every 24 hours and keeps the last 7 copies in
`<data_dir>/backups`. You can change this in `/admin`, which also has a **Back up now** button.
`restore` checks the backup's integrity and confirms it matches this binary's schema. It then saves
a copy of the current database and swaps the backup in.

> [!IMPORTANT]
> Backups do not include `secret.key`, which encrypts connector credentials. Back it up once and
> keep it apart from the database backups, or set `CLAVESO_SECRET_KEY`. If the key is lost, users
> link their connector accounts again and admins re-enter connector secrets such as the Last.fm API
> secret; no other data is lost.

## Connectors

Connectors link Claveso to external services. Each is off until an admin enables it in
`/admin/connectors`. Users then link their own accounts in `/account/connections`.

| Connector    | Provides                                                                          | Setup                                                              |
| ------------ | --------------------------------------------------------------------------------- | ------------------------------------------------------------------ |
| ListenBrainz | Listens, now playing, artist links, similar artists and tracks, top tracks        | Users paste a token for scrobbling; admin adds one for top tracks  |
| Last.fm      | Listens, now playing, metadata, artwork, similar artists and tracks, top tracks   | Admin adds an API key and secret; users sign in with OAuth         |
| LRCLIB       | Synced and plain lyrics                                                           | Nothing                                                            |
| Deezer       | Artist images, similar artists, top tracks                                        | Nothing                                                            |

- **Listens** come only from recorded history. They are checked against the user's listen rule (by
  default the track is at least 30 s long and you played at least half of it, or 4 minutes). Failed
  submissions are retried with backoff, up to an attempt limit.
- **Remote data never slows requests.** Lyrics, metadata and artwork are fetched in the background
  and cached in the database. Lyrics stored with your files always take priority.
- **Every outbound request passes one gate.** That gate enforces each connector's host allowlist,
  SSRF protection, rate limits and timeouts. Set `connectors.outbound = false` to stop all outbound
  traffic, even from enabled connectors.
- **Credentials are encrypted** with AES-256-GCM under the server secret key, never stored in plain
  text.

Connectors implement the public `claveso-connector` contract (MIT). They ship no UI: their settings
forms are generated from the config schema each connector declares.

## API and SDK

- REST under `/api/v1`, and Connect over WebSocket at `/ws/v1/connect`, both JSON.
- `GET /api/v1/info` lists the server version, the Connect protocol version, the transcode profiles
  and the enabled connectors.
- The OpenAPI 3.1 document is served at `/api/openapi.json`, with interactive Scalar docs at
  `/api/docs`. Set `openapi.enabled = false` to hide both.
- Clients authenticate with per-device Bearer tokens. The server stores only token hashes, and each
  device can be revoked on its own.

Using the Rust SDK from git (it is not on crates.io yet):

```toml
[dependencies]
claveso-sdk = { git = "https://github.com/viniciusdof/claveso-server.git", tag = "v0.1.1" }
```

## Observability

Logs use `tracing` (`pretty` or `json`). OpenTelemetry traces and metrics are built into every
binary but are only exported when `OTEL_EXPORTER_OTLP_ENDPOINT` is set (OTLP over HTTP, for example
`http://localhost:4318`). Set `OTEL_SDK_DISABLED=true` to turn exporting off.

The server has no Prometheus scrape endpoint. To read metrics without a full collector, point it at
Prometheus 3 with its OTLP receiver enabled.

## Development

The toolchain is managed by [mise](https://mise.jdx.dev) and the tasks by
[just](https://just.systems).

```sh
just setup        # install tools and git hooks, create .env
just dev          # server + Grafana (localhost:3001) in the background; just dev stop
just dev run      # server in the foreground
just pre-commit   # format, CSS, lint and spell check
just test         # Rust, doctests, web JS and release script tests
just ci           # every gate CI runs
```

Run `just` to see every recipe.

Workspace layout:

| Crate                | Purpose                                             | License      |
| -------------------- | --------------------------------------------------- | ------------ |
| `claveso-server`     | The server: domains, HTTP/WebSocket API, web UI     | GPL-3.0-only |
| `claveso-protocol`   | Shared HTTP and Connect types                       | MIT          |
| `claveso-sdk`        | Official Rust client and Connect runtime            | MIT          |
| `claveso-connector`  | Public, versioned connector contract                | MIT          |
| `claveso-connectors` | Built-in connectors (ListenBrainz, Last.fm, LRCLIB, Deezer) | GPL-3.0-only |

## License

- `claveso-server` and `claveso-connectors`: **GPL-3.0-only**, see [LICENSE](LICENSE).
- `claveso-protocol`, `claveso-sdk` and `claveso-connector`: **MIT**, see the `LICENSE` file in each
  crate.

Third-party licenses are listed in [THIRD_PARTY_LICENSES.html](THIRD_PARTY_LICENSES.html).
