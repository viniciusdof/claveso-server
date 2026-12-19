use std::time::Duration;

use axum::http::{Method, StatusCode};

use crate::auth::AuthError;
use crate::catalog::{PruneReport, ScanReport};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SignInChannel {
    Api,
    Web,
    Setup,
    PasswordChange,
    Rename,
}

impl SignInChannel {
    pub const ALL: [Self; 5] = [
        Self::Api,
        Self::Web,
        Self::Setup,
        Self::PasswordChange,
        Self::Rename,
    ];
}

#[derive(Debug, Clone, Copy)]
pub enum SignInOutcome {
    Success,
    WrongCredentials,
    RateLimited,
    Failed,
}

impl SignInOutcome {
    #[must_use]
    pub fn of<T>(result: &Result<T, AuthError>) -> Self {
        match result {
            Ok(_) => Self::Success,
            Err(AuthError::WrongCredentials) => Self::WrongCredentials,
            Err(_) => Self::Failed,
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub enum ArtworkOutcome {
    Original,
    CacheHit,
    Rendered,
    NotModified,
}

#[derive(Debug, Clone, Copy)]
pub enum ScanOutcome {
    Completed,
    Failed,
    Cancelled,
    Stopped,
}

/// Instruments come from the global meter provider, a no-op until telemetry is initialized.
#[derive(Clone)]
pub struct Metrics {
    http_duration: opentelemetry::metrics::Histogram<f64>,
    sign_ins: opentelemetry::metrics::Counter<u64>,
    scan_duration: opentelemetry::metrics::Histogram<f64>,
    scan_files: opentelemetry::metrics::Counter<u64>,
    watch_triggers: opentelemetry::metrics::Counter<u64>,
    catalog_pruned: opentelemetry::metrics::Counter<u64>,
    analysis_duration: opentelemetry::metrics::Histogram<f64>,
    artwork: opentelemetry::metrics::Counter<u64>,
    lyrics: opentelemetry::metrics::Counter<u64>,
    lyrics_remote: opentelemetry::metrics::Counter<u64>,
    metadata: opentelemetry::metrics::Counter<u64>,
    streams: opentelemetry::metrics::Counter<u64>,
    transcodes: opentelemetry::metrics::Counter<u64>,
    connect_sockets: opentelemetry::metrics::UpDownCounter<i64>,
    connect_commands: opentelemetry::metrics::Counter<u64>,
    connect_shared: opentelemetry::metrics::Counter<u64>,
    connect_jam: opentelemetry::metrics::Counter<u64>,
    history: opentelemetry::metrics::Counter<u64>,
    playlist_edits: opentelemetry::metrics::Counter<u64>,
    smart_playlists: opentelemetry::metrics::Counter<u64>,
    settings_updates: opentelemetry::metrics::Counter<u64>,
    favorites: opentelemetry::metrics::Counter<u64>,
    autoplay: opentelemetry::metrics::Counter<u64>,
    connector_requests: opentelemetry::metrics::Counter<u64>,
    connector_duration: opentelemetry::metrics::Histogram<f64>,
    listens_submitted: opentelemetry::metrics::Counter<u64>,
    listens_dropped: opentelemetry::metrics::Counter<u64>,
    listens_queued: opentelemetry::metrics::Gauge<u64>,
    maintenance: opentelemetry::metrics::Counter<u64>,
    artwork_cache: opentelemetry::metrics::Gauge<u64>,
    backup_duration: opentelemetry::metrics::Histogram<f64>,
    backup_failures: opentelemetry::metrics::Counter<u64>,
}

impl std::fmt::Debug for Metrics {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Metrics").finish_non_exhaustive()
    }
}

impl Default for Metrics {
    fn default() -> Self {
        Self::new()
    }
}

impl Metrics {
    #[must_use]
    #[allow(
        clippy::too_many_lines,
        reason = "one constructor registers every instrument"
    )]
    pub fn new() -> Self {
        let meter = opentelemetry::global::meter("claveso-server");
        Self {
            http_duration: meter
                .f64_histogram("http.server.request.duration")
                .with_unit("s")
                .with_description("Duration of HTTP server requests")
                .with_boundaries(vec![
                    0.005, 0.01, 0.025, 0.05, 0.075, 0.1, 0.25, 0.5, 0.75, 1.0, 2.5, 5.0, 7.5, 10.0,
                ])
                .build(),
            sign_ins: meter
                .u64_counter("claveso.auth.sign_ins")
                .with_description("Sign-in attempts by channel and outcome")
                .build(),
            scan_duration: meter
                .f64_histogram("claveso.scan.duration")
                .with_unit("s")
                .with_description("Duration of library scans")
                .with_boundaries(vec![0.1, 0.5, 1.0, 5.0, 15.0, 60.0, 300.0, 900.0, 3600.0])
                .build(),
            analysis_duration: meter
                .f64_histogram("claveso.analysis.duration")
                .with_unit("s")
                .with_description("Duration of track loudness and waveform analyses, by result")
                .with_boundaries(vec![0.1, 0.5, 1.0, 2.5, 5.0, 10.0, 30.0, 60.0, 300.0])
                .build(),
            scan_files: meter
                .u64_counter("claveso.scan.files")
                .with_description("Files seen by library scans, by outcome")
                .build(),
            watch_triggers: meter
                .u64_counter("claveso.scan.watch_triggers")
                .with_description("Scans started by filesystem changes")
                .build(),
            catalog_pruned: meter
                .u64_counter("claveso.catalog.pruned.rows")
                .with_description("Catalog rows removed because nothing referenced them, by kind")
                .build(),
            artwork: meter
                .u64_counter("claveso.artwork.requests")
                .with_description("Cover requests served, by how they were served")
                .build(),
            lyrics: meter
                .u64_counter("claveso.lyrics.requests")
                .with_description("Lyrics requests, by source and kind of lyrics found")
                .build(),
            lyrics_remote: meter
                .u64_counter("claveso.lyrics.remote.lookups")
                .with_description("Remote lyrics lookups, by connector and outcome")
                .build(),
            metadata: meter
                .u64_counter("claveso.metadata.lookups")
                .with_description("Remote metadata lookups, by kind, connector and outcome")
                .build(),
            streams: meter
                .u64_counter("claveso.streaming.requests")
                .with_description("Direct track stream requests, by response kind")
                .build(),
            transcodes: meter
                .u64_counter("claveso.streaming.transcodes")
                .with_description("On-demand transcodes, by profile and outcome")
                .build(),
            connect_sockets: meter
                .i64_up_down_counter("claveso.connect.sockets")
                .with_description("Open Connect WebSockets")
                .build(),
            connect_commands: meter
                .u64_counter("claveso.connect.commands")
                .with_description("Connect commands, by command and result")
                .build(),
            connect_shared: meter
                .u64_counter("claveso.connect.shared_devices")
                .with_description("Shared devices claimed by or released from a session")
                .build(),
            connect_jam: meter
                .u64_counter("claveso.connect.jam")
                .with_description("Jam invitations and membership changes, by action and result")
                .build(),
            history: meter
                .u64_counter("claveso.history.entries")
                .with_description("Reported listening history entries, by whether they were stored")
                .build(),
            playlist_edits: meter
                .u64_counter("claveso.playlists.edits")
                .with_description("Playlist edit requests, by result")
                .build(),
            smart_playlists: meter
                .u64_counter("claveso.playlists.smart.evaluations")
                .with_description("Smart playlist evaluations, by cache result")
                .build(),
            favorites: meter
                .u64_counter("claveso.favorites.changes")
                .with_description("Favorites added or removed, by kind and action")
                .build(),
            autoplay: meter
                .u64_counter("claveso.autoplay.selections")
                .with_description("Autoplay selections, by seed kind and result")
                .build(),
            settings_updates: meter
                .u64_counter("claveso.settings.updates")
                .with_description("Server setting changes, by group")
                .build(),
            connector_requests: meter
                .u64_counter("claveso.connector.requests")
                .with_description(
                    "Connector capability calls, by connector, capability and outcome",
                )
                .build(),
            connector_duration: meter
                .f64_histogram("claveso.connector.duration")
                .with_unit("s")
                .with_description("Duration of connector capability calls")
                .with_boundaries(vec![
                    0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0, 15.0,
                ])
                .build(),
            listens_submitted: meter
                .u64_counter("claveso.listens.submitted")
                .with_description("Listen outbox batches submitted, by connector and outcome")
                .build(),
            listens_dropped: meter
                .u64_counter("claveso.listens.dropped")
                .with_description("Queued listens dropped, by connector and reason")
                .build(),
            listens_queued: meter
                .u64_gauge("claveso.listens.queued")
                .with_description("Listens waiting in the outbox, by connector")
                .build(),
            maintenance: meter
                .u64_counter("claveso.maintenance.runs")
                .with_description("Maintenance steps run, by step and outcome")
                .build(),
            artwork_cache: meter
                .u64_gauge("claveso.artwork.cache.size")
                .with_unit("By")
                .with_description("Size of the cover thumbnail cache")
                .build(),
            backup_duration: meter
                .f64_histogram("claveso.backup.duration")
                .with_unit("s")
                .with_description("Time to write a database backup")
                .build(),
            backup_failures: meter
                .u64_counter("claveso.backup.failures")
                .with_description("Database backups that failed")
                .build(),
        }
    }

    pub fn http_request(
        &self,
        method: &Method,
        route: Option<&str>,
        status: StatusCode,
        elapsed: Duration,
    ) {
        use opentelemetry::KeyValue;

        let mut attributes = vec![
            KeyValue::new("http.request.method", method_attribute(method).to_owned()),
            KeyValue::new("http.response.status_code", i64::from(status.as_u16())),
        ];
        if let Some(route) = route {
            attributes.push(KeyValue::new("http.route", route.to_owned()));
        }
        self.http_duration
            .record(elapsed.as_secs_f64(), &attributes);
    }

    pub fn scan(&self, outcome: ScanOutcome, elapsed: Duration, report: Option<&ScanReport>) {
        use opentelemetry::KeyValue;

        let outcome = match outcome {
            ScanOutcome::Completed => "completed",
            ScanOutcome::Failed => "failed",
            ScanOutcome::Cancelled => "cancelled",
            ScanOutcome::Stopped => "stopped",
        };
        self.scan_duration.record(
            elapsed.as_secs_f64(),
            &[KeyValue::new("claveso.scan.result", outcome)],
        );
        let Some(report) = report else {
            return;
        };
        for (outcome, files) in [
            ("unchanged", report.unchanged),
            ("added", report.added),
            ("updated", report.updated),
            ("moved", report.moved),
            ("restored", report.restored),
            ("missing", report.missing),
            ("failed", report.failed),
        ] {
            if files > 0 {
                self.scan_files.add(
                    files,
                    &[KeyValue::new("claveso.scan.file_outcome", outcome)],
                );
            }
        }
    }

    pub fn watch_trigger(&self) {
        self.watch_triggers.add(1, &[]);
    }

    pub fn pruned(&self, report: &PruneReport) {
        use opentelemetry::KeyValue;

        for (kind, rows) in [
            ("tracks", report.tracks),
            ("albums", report.albums),
            ("artists", report.artists),
            ("genres", report.genres),
        ] {
            if rows > 0 {
                self.catalog_pruned
                    .add(rows, &[KeyValue::new("claveso.catalog.kind", kind)]);
            }
        }
    }

    pub fn artwork(&self, outcome: ArtworkOutcome) {
        let outcome = match outcome {
            ArtworkOutcome::Original => "original",
            ArtworkOutcome::CacheHit => "cache_hit",
            ArtworkOutcome::Rendered => "rendered",
            ArtworkOutcome::NotModified => "not_modified",
        };
        self.artwork.add(
            1,
            &[opentelemetry::KeyValue::new(
                "claveso.artwork.result",
                outcome,
            )],
        );
    }

    pub fn lyrics(&self, found: Option<&claveso_protocol::Lyrics>) {
        use claveso_protocol::LyricsText;
        use opentelemetry::KeyValue;

        let (source, kind) = match found {
            None => ("none", "none"),
            Some(lyrics) => (
                lyrics.source.as_str(),
                match lyrics.text {
                    LyricsText::Synced { .. } => "synced",
                    LyricsText::Plain { .. } => "plain",
                },
            ),
        };
        self.lyrics.add(
            1,
            &[
                KeyValue::new("claveso.lyrics.source", source.to_owned()),
                KeyValue::new("claveso.lyrics.kind", kind),
            ],
        );
    }

    pub fn lyrics_remote(&self, connector: &str, outcome: &'static str) {
        self.lyrics_remote.add(
            1,
            &[
                opentelemetry::KeyValue::new("claveso.connector.id", connector.to_owned()),
                opentelemetry::KeyValue::new("claveso.lyrics.outcome", outcome),
            ],
        );
    }

    pub fn metadata_lookup(&self, kind: &'static str, connector: &str, outcome: &'static str) {
        self.metadata.add(
            1,
            &[
                opentelemetry::KeyValue::new("claveso.metadata.kind", kind),
                opentelemetry::KeyValue::new("claveso.connector.id", connector.to_owned()),
                opentelemetry::KeyValue::new("claveso.metadata.outcome", outcome),
            ],
        );
    }

    pub fn stream(&self, status: StatusCode) {
        let outcome = match status {
            StatusCode::OK => "full",
            StatusCode::PARTIAL_CONTENT => "partial",
            StatusCode::NOT_MODIFIED => "not_modified",
            StatusCode::RANGE_NOT_SATISFIABLE => "range_not_satisfiable",
            _ => "error",
        };
        self.streams.add(
            1,
            &[opentelemetry::KeyValue::new(
                "claveso.streaming.result",
                outcome,
            )],
        );
    }

    pub fn analysis(&self, result: &'static str, elapsed: Duration) {
        use opentelemetry::KeyValue;

        self.analysis_duration.record(
            elapsed.as_secs_f64(),
            &[KeyValue::new("claveso.analysis.result", result)],
        );
    }

    pub fn transcode(&self, profile: &str, result: &'static str) {
        use opentelemetry::KeyValue;

        self.transcodes.add(
            1,
            &[
                KeyValue::new("claveso.streaming.profile", profile.to_owned()),
                KeyValue::new("claveso.streaming.result", result),
            ],
        );
    }

    pub fn connect_shared(&self, event: &'static str) {
        self.connect_shared.add(
            1,
            &[opentelemetry::KeyValue::new("claveso.connect.event", event)],
        );
    }

    pub fn connect_jam(&self, action: &'static str, result: &'static str) {
        use opentelemetry::KeyValue;

        self.connect_jam.add(
            1,
            &[
                KeyValue::new("claveso.connect.jam.action", action),
                KeyValue::new("claveso.connect.jam.result", result),
            ],
        );
    }

    pub fn connect_socket(&self, delta: i64) {
        self.connect_sockets.add(delta, &[]);
    }

    pub fn connect_command(&self, command: &'static str, result: &'static str) {
        use opentelemetry::KeyValue;

        self.connect_commands.add(
            1,
            &[
                KeyValue::new("claveso.connect.command", command),
                KeyValue::new("claveso.connect.result", result),
            ],
        );
    }

    pub fn autoplay(&self, seed: &'static str, result: &'static str) {
        self.autoplay.add(
            1,
            &[
                opentelemetry::KeyValue::new("claveso.autoplay.seed", seed),
                opentelemetry::KeyValue::new("claveso.autoplay.result", result),
            ],
        );
    }

    pub fn playlist_edit(&self, result: &'static str) {
        self.playlist_edits.add(
            1,
            &[opentelemetry::KeyValue::new(
                "claveso.playlists.result",
                result,
            )],
        );
    }

    pub fn smart_playlist(&self, result: &'static str) {
        self.smart_playlists.add(
            1,
            &[opentelemetry::KeyValue::new(
                "claveso.playlists.cache",
                result,
            )],
        );
    }

    pub fn history(&self, recorded: u64, skipped: u64) {
        for (result, count) in [("recorded", recorded), ("skipped", skipped)] {
            if count > 0 {
                self.history.add(
                    count,
                    &[opentelemetry::KeyValue::new(
                        "claveso.history.result",
                        result,
                    )],
                );
            }
        }
    }

    pub fn artwork_cache_size(&self, bytes: u64) {
        self.artwork_cache.record(bytes, &[]);
    }

    pub fn listen_submitted(&self, connector: &str, outcome: &'static str, rows: u64) {
        self.listens_submitted.add(
            rows,
            &[
                opentelemetry::KeyValue::new("claveso.connector.id", connector.to_owned()),
                opentelemetry::KeyValue::new("claveso.listens.outcome", outcome),
            ],
        );
    }

    pub fn listen_dropped(&self, connector: &str, reason: &'static str, rows: u64) {
        self.listens_dropped.add(
            rows,
            &[
                opentelemetry::KeyValue::new("claveso.connector.id", connector.to_owned()),
                opentelemetry::KeyValue::new("claveso.listens.reason", reason),
            ],
        );
    }

    pub fn listen_queued(&self, connector: &str, rows: u64) {
        self.listens_queued.record(
            rows,
            &[opentelemetry::KeyValue::new(
                "claveso.connector.id",
                connector.to_owned(),
            )],
        );
    }

    pub fn backup(&self, ok: bool, elapsed: Duration) {
        self.backup_duration.record(elapsed.as_secs_f64(), &[]);
        if !ok {
            self.backup_failures.add(1, &[]);
        }
    }

    pub fn maintenance(&self, step: &'static str, outcome: &'static str) {
        use opentelemetry::KeyValue;

        self.maintenance.add(
            1,
            &[
                KeyValue::new("claveso.maintenance.step", step),
                KeyValue::new("claveso.maintenance.result", outcome),
            ],
        );
    }

    pub fn favorite(&self, kind: &'static str, action: &'static str) {
        use opentelemetry::KeyValue;

        self.favorites.add(
            1,
            &[
                KeyValue::new("claveso.favorites.kind", kind),
                KeyValue::new("claveso.favorites.action", action),
            ],
        );
    }

    pub fn settings_update(&self, group: &'static str) {
        self.settings_updates.add(
            1,
            &[opentelemetry::KeyValue::new(
                "claveso.settings.group",
                group,
            )],
        );
    }

    pub fn connector_call(
        &self,
        connector: &str,
        capability: &'static str,
        outcome: &'static str,
        elapsed: Duration,
    ) {
        let attributes = [
            opentelemetry::KeyValue::new("claveso.connector.id", connector.to_owned()),
            opentelemetry::KeyValue::new("claveso.connector.capability", capability),
            opentelemetry::KeyValue::new("claveso.connector.outcome", outcome),
        ];
        self.connector_requests.add(1, &attributes);
        self.connector_duration
            .record(elapsed.as_secs_f64(), &attributes);
    }

    pub fn sign_in(&self, channel: SignInChannel, outcome: SignInOutcome) {
        use opentelemetry::KeyValue;

        let channel = match channel {
            SignInChannel::Api => "api",
            SignInChannel::Web => "web",
            SignInChannel::Setup => "setup",
            SignInChannel::PasswordChange => "password_change",
            SignInChannel::Rename => "rename",
        };
        let outcome = match outcome {
            SignInOutcome::Success => "success",
            SignInOutcome::WrongCredentials => "wrong_credentials",
            SignInOutcome::RateLimited => "rate_limited",
            SignInOutcome::Failed => "error",
        };
        self.sign_ins.add(
            1,
            &[
                KeyValue::new("claveso.auth.channel", channel),
                KeyValue::new("claveso.auth.outcome", outcome),
            ],
        );
    }
}

/// Unknown methods would add a metric series each; OpenTelemetry names them `_OTHER`.
fn method_attribute(method: &Method) -> &str {
    match *method {
        Method::GET
        | Method::HEAD
        | Method::POST
        | Method::PUT
        | Method::DELETE
        | Method::CONNECT
        | Method::OPTIONS
        | Method::TRACE
        | Method::PATCH => method.as_str(),
        _ => "_OTHER",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unknown_http_methods_collapse_to_other() {
        assert_eq!(method_attribute(&Method::GET), "GET");
        assert_eq!(method_attribute(&Method::PATCH), "PATCH");
        let custom = Method::from_bytes(b"ABC1").unwrap();
        assert_eq!(method_attribute(&custom), "_OTHER");
    }
}
