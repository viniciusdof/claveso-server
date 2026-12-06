# Claveso

> [!WARNING]
> Claveso is in early development. Features are missing, things will change, and there is no
> upgrade path between builds: expect to reset the database and configuration. Nothing is released
> yet.

Self-hosted, headless music server written in Rust. It indexes your library, streams and transcodes
the audio, and keeps playback in sync across devices through **Connect** (remote control, device
presence, handoff). No built-in player, no catalog browsing in the browser, no Subsonic
compatibility for now: clients talk to it over HTTP and WebSocket.

## License

- `claveso-server` and `claveso-connectors`: **GPL-3.0-only** — [LICENSE](LICENSE).
- `claveso-protocol`, `claveso-sdk` and `claveso-connector`: **MIT** — the `LICENSE` file inside each
  crate.
