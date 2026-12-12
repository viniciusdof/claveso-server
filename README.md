# Claveso

> [!WARNING]
> Claveso is in early development. Features are missing, things will change, and there is no
> upgrade path between builds: expect to reset the database and configuration. Nothing is released
> yet.

Self-hosted, headless music server written in Rust. It indexes your library, streams and transcodes
the audio, and keeps playback in sync across devices through **Connect** (remote control, device
presence, handoff). No built-in player, no catalog browsing in the browser, no Subsonic
compatibility for now: clients talk to it over HTTP and WebSocket.

## Clients

- [claveso-client](https://github.com/viniciusdof/claveso-client): the official clients, a terminal UI
  and a desktop app, built on `claveso-sdk` with Connect remote control and handoff.
- Your own: `claveso-sdk` (Rust) wraps the HTTP API and Connect, and the server serves its OpenAPI
  document with Scalar for clients in other languages.

## Operations

Backups, restore, password recovery and the Docker commands for them: [docs/operations.md](docs/operations.md).
The full command-line reference is [docs/cli.md](docs/cli.md).

## License

- `claveso-server` and `claveso-connectors`: **GPL-3.0-only** — [LICENSE](LICENSE).
- `claveso-protocol`, `claveso-sdk` and `claveso-connector`: **MIT** — the `LICENSE` file inside each
  crate.
