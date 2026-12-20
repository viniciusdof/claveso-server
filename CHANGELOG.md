# Changelog

All notable changes to this project are documented in this file.

## [0.1.1] - 2026-12-20

### Fixed

- **server:** Release cover memory, prerender thumbnails, authorize ListenBrainz top tracks and verify SDK TLS (18b013b)
## [0.1.0] - 2026-12-20

### Added

- **web:** Translate the web UI with rust-i18n (en, pt-BR) (91247e8)
- **server:** Finish background passes and configure connector rate limits (d50f2c9)
- **server:** Watch library changes and update dependencies (903b59d)
- **server:** Add Deezer artist images and manage accounts only on the web (272bf2e)
- **server:** Add similar artists, similar tracks and top tracks (34bc21b)
- **connectors:** Add ListenBrainz metadata and similarity (3be83d8)
- **server:** Add autoplay that appends selected tracks to Connect (70a1678)
- **streaming:** Negotiate transcodes with configurable profiles (e8d6f29)
- **lyrics:** Cover ttml, srt and txt sidecars (2954e7b)
- **playlists:** Add m3u import, export and library sync (9ad0cf8)

### Fixed

- **server:** Harden connectors, invitations and web responses (35c3fc2)

### Changed

- **server:** Stream capped covers and render thumbnails once per key (3cd1c2f)
- **server:** Stream scans and skip unchanged folders (f3e6357)

### Documentation

- Remove unused docs (c02a8ae)
- Rewrite README with setup and usage guide (9847cf1)
## [0.0.3] - 2026-12-12

### Added

- **catalog:** Add POST /api/v1/tracks/batch and Client::tracks (aaaf6b5)
- **history:** Embed hydrated Track in HistoryEntry (e40a7b9)
- **catalog:** Add has_cover to AlbumRef (77370e7)
- **server:** Add backups, restore and a user CLI (6b2ea6d)
- **connect:** Claim the active device with the command that needs it (70444a3)
- **auth:** Expose the caller's device id in CurrentUser (a0ef7b7)
- Add cover revalidation, listen rule and account history (40a3add)
- Add per-user favorites for tracks, albums and artists (a50c611)
- **catalog:** Sort and filter album and track lists (cef0dfe)
- **catalog:** Page search results and cap ranked candidates (3868ceb)
- **catalog:** Read ReplayGain and R128 gains from tags (644253a)
- **catalog:** Read artist sort names from tags (8fa9138)
- **catalog:** Read disc subtitles and track and disc totals (b738c0f)
- **server:** Cache smart playlists and guard scans against empty mounts (d45b57b)

### Fixed

- **catalog:** Ignore stored remote artwork paths (24b5351)
- **history:** Skip out-of-range started_at entries instead of rejecting the batch (c6e9df7)
- **catalog:** Include cached remote lyrics in Track.has_lyrics (0b6a941)

### Changed

- **ci:** Run packaging beside check and cache the image rebuild (de92bf7)
## [0.0.2] - 2026-12-10

### Added

- **catalog:** Prune orphans and purge missing tracks (70978d6)

### Fixed

- **server:** Bound request time, size, concurrency and sign-in attempts (577cf14)
- **connect:** Bound now-playing fan-out, sockets and commands (835ff52)
- **lyrics:** Sign remote lyrics choices and record their author (0f45127)
- **playlists:** Bump revisions when tracks are removed (ee82203)
- **history:** Reject bad times and keep the listen outbox bounded (caa1cd1)
- **analysis:** Stop stalling on unreachable tracks (37ffe70)
- **connect:** Pause at the socket close and cap the position (3067ae6)
- **connect:** Follow account changes in live sessions (7e44001)
- **deps:** Bump serde to 1.0.230 for the yanked 1.0.229 (412a268)
- **connectors:** Keep Last.fm key errors off user accounts (7b53c16)
- **connectors:** Finish OAuth links from the signed state, not the cookie (ceb3cb1)
- **listens:** Isolate rejected ListenBrainz listens and drop incomplete ones in the core (7ce57cb)
- **catalog:** Cap hostile tags and cover the gate, connector API, boot and concurrent writes (eda50d4)

### Changed

- **db:** Batch long writes and keep authentication unlocked (97f211c)

### Documentation

- Point to claveso-client (ec8a608)
## [0.0.1] - 2026-12-07

### Added

- Split workspace into protocol, server and sdk crates (882e402)
- **server:** Add SQLite database with initial schema (796b104)
- **server:** Add device token auth with login rate limiting (8b94091)
- **server:** Add admin setup and cookie sessions (74804fb)
- **server:** Add admin user management (efa9eea)
- **server:** Add libraries and access permissions (246370b)
- **server:** Instrument HTTP, auth, libraries and database with OpenTelemetry (188e335)
- **server:** Add library scanner with tag reading and catalog sync (0cc93ce)
- **server:** Add catalog API, full-text search and Snowflake ids (1a27ef6)
- **server:** Add album covers with cached thumbnails (8cc332f)
- **server:** Add device listing and revocation API (e8546d8)
- **admin:** Show missing, unreadable and coverless items per library (67bd728)
- **server:** Add artist credits, configurable tag splitting, ignore files and password changes (42e65aa)
- **server:** Add direct track streaming with range requests (888972d)
- **sdk:** Add HTTP client for auth, catalog, covers and streaming (b041282)
- **connect:** Add pure session state machine (7508c7b)
- **connect:** Add WebSocket sessions with presence and grace period (41f31ab)
- **sdk:** Add Connect runtime with reconnection and clock offset (35eb0ab)
- **server:** Add scheduled and API library scans and playback history (ea0a2a4)
- Add live settings, maintenance, SDK timeouts and Astral tests (0f1f400)
- **server:** Add on-demand transcoding with a disk cache (0319959)
- **connect:** Add shuffle, repeat, buffering and player reports (fb0296a)
- **server:** Index search incrementally and follow symlinks inside libraries (9e7c46f)
- **server:** Add playlists with JSON Patch edits (e86ea40)
- **admin:** Redesign the admin UI with themes, Now overview and first-run flow (1eeb287)
- **server:** Add smart playlists with rule-based live evaluation (bbac87b)
- **server:** Add background loudness and waveform analysis (2ec0568)
- **server:** Add synced and plain lyrics from tags and sidecar files (c68ed36)
- Add shared devices and Jam sessions, unify terminology and unit-test admin JS (3cc0340)
- **server:** Add account area with unified web sign-in (ab08192)
- **connectors:** Add the connector contract and host foundation (edfa422)
- **server:** Add listens, remote lyrics and built-in connectors (fd18c4b)
- **connectors:** Add Last.fm with OAuth and server secrets (47bc74c)
- **server:** Add metadata and artwork pipeline (970f717)

### Fixed

- **server:** Keep database files private in existing data dirs (999134d)
- Harden scans, transcoding, shutdown and Connect after the audit (69af9e8)
- **admin:** Keep theme and shortcut choices when navigating away right after (b278a5a)
- **connectors:** Close gate holes and finish the host contract (fbe8045)
- **web:** Drop redundant page hints (4d915ff)
- **web:** Keep user data out of Alpine expressions (d086948)
- **lyrics:** Bound and linearize lyrics parsing (116aa93)
- **catalog:** Identify albums by a stored pid and aggregate their attributes (16461a0)
- **connect:** Carry invitations in the welcome so a joining guest never sees a stale one (221157d)
- **deps:** Bump serde_json to 1.0.157 for RUSTSEC-2026-0649 and RUSTSEC-2026-0650 (d9fd0d9)

### Changed

- **server:** Share the scan test helper and lowercase separators once (283f074)
- **admin:** Move styles to a static stylesheet and vendor libraries (95fe46c)
- **playlists:** Replace JSON Patch with domain operations (57a7d4b)
- **streaming:** Encode into the cache at full speed and let listeners follow it (79558e1)
