use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::{Duration, Instant};

use sqlx_otel::QueryAnnotateExt as _;
use tokio::io::{AsyncRead, AsyncReadExt as _};
use tokio::process::Command;
use tokio::sync::watch;
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;
use tracing::Instrument as _;

use crate::db::{Database, now_ms};
use crate::library::resolve_inside;
use crate::metrics::Metrics;
use crate::settings::SettingsService;

pub mod measure;

use measure::{Loudness, Peaks};

const BATCH: i64 = 32;
const CHUNK_BYTES: usize = 64 * 1024;
const MAX_LOG_BYTES: usize = 256 * 1024;
/// A two-hour mix decodes in well under a minute; anything slower is stuck.
const TIMEOUT: Duration = Duration::from_mins(10);
/// Pause after a batch stored nothing, so a broken database or an offline share is not hammered.
const RETRY: Duration = Duration::from_mins(1);
/// A newer `FFmpeg` may read what an older one rejected.
const RETRY_FAILED_AFTER_MS: i64 = 30 * 24 * 60 * 60 * 1000;
/// `FFmpeg` closes its output before it finishes cleaning up.
const EXIT_WAIT: Duration = Duration::from_secs(5);
const FILTER: &str = "[0:a:0]asplit[l][w];\
    [l]ebur128=peak=true:framelog=verbose[lo];\
    [w]aresample=8000,aformat=sample_fmts=s16:channel_layouts=mono[wo]";

#[derive(Clone)]
pub struct AnalysisService(Arc<Inner>);

struct Inner {
    db: Database,
    ffmpeg: PathBuf,
    settings: SettingsService,
    metrics: Metrics,
    cancel: CancellationToken,
    tasks: TaskTracker,
}

impl std::fmt::Debug for AnalysisService {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AnalysisService").finish_non_exhaustive()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Progress {
    pub tracks: i64,
    pub analyzed: i64,
    pub failed: i64,
}

struct Pending {
    id: i64,
    root_path: String,
    relative_path: String,
    file_modified_at: i64,
    file_size_bytes: i64,
}

impl Pending {
    async fn path(&self) -> Result<PathBuf, Failure> {
        match resolve_inside(Path::new(&self.root_path), &self.relative_path).await {
            Ok(Some(path)) => Ok(path),
            Ok(None) => Err(Failure::Unreachable(
                "the file is missing or outside its library".to_owned(),
            )),
            Err(err) => Err(Failure::Unreachable(err.to_string())),
        }
    }
}

struct Measured {
    loudness: Loudness,
    waveform: Vec<u8>,
}

enum Failure {
    Cancelled,
    /// The file or `FFmpeg` was unreachable; not stored, so the next pass tries again.
    Unreachable(String),
    /// `FFmpeg` read the file and rejected it; stored, so it is not retried on every pass.
    Failed(String),
}

impl AnalysisService {
    #[must_use]
    pub fn new(db: Database, ffmpeg: PathBuf, settings: SettingsService, metrics: Metrics) -> Self {
        Self(Arc::new(Inner {
            db,
            ffmpeg,
            settings,
            metrics,
            cancel: CancellationToken::new(),
            tasks: TaskTracker::new(),
        }))
    }

    pub fn start(&self, mut scans: watch::Receiver<u64>) {
        let service = self.clone();
        let mut settings = self.0.settings.subscribe();
        self.0.tasks.spawn(async move {
            loop {
                let workers = settings.borrow_and_update().analysis.workers();
                if workers > 0 && service.work(workers).await {
                    continue;
                }
                tokio::select! {
                    () = service.0.cancel.cancelled() => return,
                    changed = settings.changed() => if changed.is_err() { return },
                    changed = scans.changed() => if changed.is_err() { return },
                }
            }
        });
    }

    /// `true` while there may be more to do right away.
    async fn work(&self, workers: usize) -> bool {
        let batch = match self.pending().await {
            Ok(batch) if batch.is_empty() => return false,
            Ok(batch) => batch,
            Err(err) => {
                tracing::warn!(error = %err, "cannot list tracks to analyze");
                return self.pause().await;
            }
        };
        let stored = self.analyze_batch(batch, workers).await;
        if self.0.cancel.is_cancelled() {
            return false;
        }
        stored > 0 || self.pause().await
    }

    async fn analyze_batch(&self, batch: Vec<Pending>, workers: usize) -> usize {
        let mut running = JoinSet::new();
        let mut stored = 0;
        for track in batch {
            if running.len() >= workers && matches!(running.join_next().await, Some(Ok(true))) {
                stored += 1;
            }
            let service = self.clone();
            running.spawn(async move { service.analyze(track).await });
        }
        while let Some(done) = running.join_next().await {
            if matches!(done, Ok(true)) {
                stored += 1;
            }
        }
        stored
    }

    async fn pause(&self) -> bool {
        tokio::select! {
            () = self.0.cancel.cancelled() => false,
            () = tokio::time::sleep(RETRY) => true,
        }
    }

    #[tracing::instrument(skip(self), err(level = "info"))]
    async fn pending(&self) -> Result<Vec<Pending>, sqlx::Error> {
        let retry_before = now_ms().saturating_sub(RETRY_FAILED_AFTER_MS);
        sqlx::query_as!(
            Pending,
            r#"SELECT t.id AS "id!", l.root_path, t.relative_path, t.file_modified_at,
                      t.file_size_bytes
               FROM tracks t
               JOIN libraries l ON l.id = t.library_id
               LEFT JOIN track_analysis a ON a.track_id = t.id
               WHERE t.missing_at IS NULL
                 AND (a.track_id IS NULL OR a.file_modified_at != t.file_modified_at
                      OR a.file_size_bytes != t.file_size_bytes
                      OR (a.error IS NOT NULL AND a.analyzed_at < ?1))
               ORDER BY t.id DESC LIMIT ?2"#,
            retry_before,
            BATCH,
        )
        .with_operation("SELECT", "tracks")
        .fetch_all(self.0.db.pool())
        .await
    }

    /// `false` when nothing was stored, such as on shutdown.
    #[tracing::instrument(name = "analysis.track", skip_all, fields(track_id = track.id, result))]
    async fn analyze(&self, track: Pending) -> bool {
        let started = Instant::now();
        let mut measured = match track.path().await {
            Ok(path) => self.measure(&path).await,
            Err(failure) => Err(failure),
        };
        if matches!(measured, Err(Failure::Failed(_)))
            && let Err(gone) = track.path().await
        {
            measured = Err(gone);
        }
        let measured = match measured {
            Ok(measured) => Ok(measured),
            Err(Failure::Failed(error)) => {
                tracing::info!(error, "track analysis failed");
                Err(error)
            }
            Err(Failure::Unreachable(error)) => {
                tracing::info!(error, "track analysis postponed");
                tracing::Span::current().record("result", "postponed");
                self.0.metrics.analysis("postponed", started.elapsed());
                return false;
            }
            Err(Failure::Cancelled) => {
                tracing::Span::current().record("result", "cancelled");
                return false;
            }
        };
        let result = if measured.is_ok() {
            "analyzed"
        } else {
            "failed"
        };
        tracing::Span::current().record("result", result);
        self.0.metrics.analysis(result, started.elapsed());
        match self.store(&track, measured).await {
            Ok(()) => true,
            Err(err) => {
                tracing::warn!(error = %err, "cannot store the track analysis");
                false
            }
        }
    }

    async fn measure(&self, path: &Path) -> Result<Measured, Failure> {
        let mut child = Command::new(&self.0.ffmpeg)
            .args([
                "-nostdin",
                "-hide_banner",
                "-nostats",
                "-loglevel",
                "info",
                "-i",
            ])
            .arg(path)
            .args(["-filter_complex", FILTER])
            .args(["-map", "[lo]", "-f", "null", "-"])
            .args(["-map", "[wo]", "-f", "s16le", "pipe:1"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .map_err(|err| Failure::Unreachable(format!("cannot start ffmpeg: {err}")))?;
        let (Some(mut stdout), Some(stderr)) = (child.stdout.take(), child.stderr.take()) else {
            return Err(Failure::Unreachable("ffmpeg pipes are missing".to_owned()));
        };
        let log = tokio::spawn(read_log(stderr).in_current_span());
        let decode = async {
            let mut peaks = Peaks::default();
            let mut buffer = vec![0_u8; CHUNK_BYTES];
            loop {
                match stdout.read(&mut buffer).await {
                    Ok(0) => return Ok(peaks),
                    Ok(n) => peaks.push(&buffer[..n]),
                    Err(err) => return Err(err),
                }
            }
        };
        let decoded = tokio::select! {
            () = self.0.cancel.cancelled() => Err(Failure::Cancelled),
            decoded = tokio::time::timeout(TIMEOUT, decode) => match decoded {
                Ok(Ok(peaks)) => Ok(peaks),
                Ok(Err(err)) => Err(Failure::Unreachable(format!("cannot read ffmpeg output: {err}"))),
                Err(_) => Err(Failure::Failed("ffmpeg took too long".to_owned())),
            },
        };
        if decoded.is_err() {
            let _ = child.start_kill();
        }
        let status = if let Ok(status) = tokio::time::timeout(EXIT_WAIT, child.wait()).await {
            status
        } else {
            let _ = child.start_kill();
            child.wait().await
        };
        let log = log.await.unwrap_or_default();
        let peaks = decoded?;
        if !status.as_ref().is_ok_and(std::process::ExitStatus::success) {
            let reason = log.lines().rev().find(|line| !line.trim().is_empty());
            return Err(Failure::Failed(format!(
                "ffmpeg failed: {}",
                reason.unwrap_or("no output")
            )));
        }
        let loudness = measure::parse_summary(&log)
            .ok_or_else(|| Failure::Failed("ffmpeg reported no loudness".to_owned()))?;
        Ok(Measured {
            loudness,
            waveform: peaks.finish(),
        })
    }

    async fn store(
        &self,
        track: &Pending,
        measured: Result<Measured, String>,
    ) -> Result<(), sqlx::Error> {
        let (loudness, energy, peak, waveform, error) = match measured {
            Ok(Measured { loudness, waveform }) => (
                loudness.integrated_lufs,
                Some(loudness.energy()),
                Some(loudness.true_peak),
                Some(waveform),
                None,
            ),
            Err(error) => (None, None, None, None, Some(error)),
        };
        let now = now_ms();
        sqlx::query!(
            "INSERT INTO track_analysis
               (track_id, file_modified_at, file_size_bytes, loudness_lufs, energy, true_peak,
                waveform, error, analyzed_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
             ON CONFLICT (track_id) DO UPDATE SET
               file_modified_at = ?2, file_size_bytes = ?3, loudness_lufs = ?4, energy = ?5,
               true_peak = ?6, waveform = ?7, error = ?8, analyzed_at = ?9",
            track.id,
            track.file_modified_at,
            track.file_size_bytes,
            loudness,
            energy,
            peak,
            waveform,
            error,
            now,
        )
        .with_operation("INSERT", "track_analysis")
        .execute(self.0.db.pool())
        .await?;
        Ok(())
    }

    /// `None` until analyzed, when the analysis failed, or when `viewer` cannot see the track.
    #[tracing::instrument(skip(self), err(level = "info"))]
    pub async fn waveform(
        &self,
        viewer: Option<i64>,
        track_id: i64,
    ) -> Result<Option<Vec<u8>>, sqlx::Error> {
        sqlx::query_scalar!(
            r#"SELECT a.waveform AS "waveform!" FROM track_analysis a
               JOIN tracks t ON t.id = a.track_id
               WHERE a.track_id = ?2 AND t.missing_at IS NULL AND a.waveform IS NOT NULL
                 AND a.file_modified_at = t.file_modified_at
                 AND a.file_size_bytes = t.file_size_bytes
                 AND (?1 IS NULL OR EXISTS (SELECT 1 FROM library_permissions p
                                            WHERE p.library_id = t.library_id AND p.user_id = ?1))"#,
            viewer,
            track_id,
        )
        .with_operation("SELECT", "track_analysis")
        .fetch_optional(self.0.db.pool())
        .await
    }

    #[tracing::instrument(skip(self), err(level = "info"))]
    pub async fn progress(&self) -> Result<Progress, sqlx::Error> {
        sqlx::query_as!(
            Progress,
            r#"SELECT COUNT(*) AS "tracks!: i64",
                      COALESCE(SUM(a.track_id IS NOT NULL AND a.error IS NULL), 0) AS "analyzed!: i64",
                      COALESCE(SUM(a.error IS NOT NULL), 0) AS "failed!: i64"
               FROM tracks t
               LEFT JOIN track_analysis a ON a.track_id = t.id
                 AND a.file_modified_at = t.file_modified_at
                 AND a.file_size_bytes = t.file_size_bytes
               WHERE t.missing_at IS NULL"#
        )
        .with_operation("SELECT", "tracks")
        .fetch_one(self.0.db.pool())
        .await
    }

    pub async fn shutdown(&self) {
        self.0.cancel.cancel();
        self.0.tasks.close();
        self.0.tasks.wait().await;
    }
}

/// Keeps only the tail, where the summary is, so a chatty ffmpeg cannot fill memory.
async fn read_log(mut stderr: impl AsyncRead + Unpin) -> String {
    let mut log = Vec::new();
    let mut buffer = vec![0_u8; CHUNK_BYTES];
    while let Ok(n @ 1..) = stderr.read(&mut buffer).await {
        log.extend_from_slice(&buffer[..n]);
        if log.len() > 2 * MAX_LOG_BYTES {
            log.drain(..log.len() - MAX_LOG_BYTES);
        }
    }
    String::from_utf8_lossy(&log).into_owned()
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use claveso_protocol::limits::WAVEFORM_PEAKS;
    use lofty::prelude::ItemKey;

    use super::*;
    use crate::catalog::CatalogService;
    use crate::library::LibraryService;
    use crate::settings::Settings;
    use crate::testing::{TempDir, fixture, retag, scan, user};

    fn tone(path: &Path, volume_db: i32, album: &str) {
        let made = std::process::Command::new("ffmpeg")
            .args(["-nostdin", "-loglevel", "error", "-y", "-f", "lavfi", "-i"])
            .arg("sine=frequency=440:duration=3:sample_rate=44100")
            .arg("-af")
            .arg(format!("volume={volume_db}dB"))
            .arg(path)
            .status()
            .unwrap();
        assert!(made.success());
        retag(
            path,
            &[(ItemKey::AlbumTitle, album), (ItemKey::TrackArtist, "Ann")],
        );
    }

    struct Fixture {
        dir: TempDir,
        db: Database,
        service: AnalysisService,
        catalog: CatalogService,
        alice: i64,
    }

    async fn fixture_with(ffmpeg: &str, files: impl FnOnce(&Path)) -> Fixture {
        let dir = TempDir::new();
        let root = dir.child("music");
        files(Path::new(&root));
        let db = Database::open_in_memory().await.unwrap();
        let libraries = LibraryService::new(db.clone());
        let alice = user(&db, "alice").await;
        let id = libraries.create("Music", &root, None).await.unwrap();
        libraries.set_access(id, &[alice]).await.unwrap();
        scan(&db, &libraries.get(id).await.unwrap()).await;
        let settings = SettingsService::new(db.clone(), Metrics::new(), Settings::default());
        let service =
            AnalysisService::new(db.clone(), PathBuf::from(ffmpeg), settings, Metrics::new());
        Fixture {
            dir,
            catalog: CatalogService::new(db.clone()),
            db,
            service,
            alice,
        }
    }

    impl Fixture {
        async fn drain(&self) {
            while self.service.work(2).await {}
        }

        async fn track(&self, file: &str) -> claveso_protocol::Track {
            let id: i64 = sqlx::query_scalar("SELECT id FROM tracks WHERE relative_path = ?")
                .bind(file)
                .fetch_one(self.db.pool())
                .await
                .unwrap();
            self.catalog
                .track(Some(self.alice), id)
                .await
                .unwrap()
                .unwrap()
        }
    }

    #[tokio::test]
    async fn tracks_get_gains_peaks_and_an_album_gain_once_all_are_measured() {
        let f = fixture_with("ffmpeg", |root| {
            tone(&root.join("loud.flac"), 0, "Tones");
            tone(&root.join("quiet.flac"), -12, "Tones");
        })
        .await;
        sqlx::query("INSERT INTO track_analysis (track_id, file_modified_at, file_size_bytes, error, analyzed_at) SELECT id, file_modified_at, file_size_bytes, 'pretend', CAST(unixepoch('subsec') * 1000 AS INTEGER) FROM tracks WHERE relative_path = 'quiet.flac'")
            .execute(f.db.pool())
            .await
            .unwrap();
        f.drain().await;
        let loud = f.track("loud.flac").await.replay_gain.unwrap();
        assert!((loud.track_gain_db - 3.8).abs() < 0.3, "{loud:?}");
        assert!((loud.track_peak - 0.125).abs() < 0.01, "{loud:?}");
        assert_eq!(
            loud.album_gain_db, None,
            "quiet.flac failed, so no album gain"
        );

        sqlx::query("UPDATE tracks SET file_modified_at = file_modified_at + 1 WHERE relative_path = 'quiet.flac'")
            .execute(f.db.pool())
            .await
            .unwrap();
        f.drain().await;
        let quiet = f.track("quiet.flac").await.replay_gain.unwrap();
        assert!((quiet.track_gain_db - 15.8).abs() < 0.3, "{quiet:?}");
        let album = quiet.album_gain_db.unwrap();
        assert!(
            (album - 6.5).abs() < 0.3,
            "energy mean of -21.8 and -33.8 LUFS: {album}"
        );
        assert_eq!(quiet.album_peak, Some(loud.track_peak));
        assert_eq!(
            f.track("loud.flac")
                .await
                .replay_gain
                .unwrap()
                .album_gain_db,
            Some(album)
        );

        let id = f.track("loud.flac").await.id.get();
        let waveform = f
            .service
            .waveform(Some(f.alice), id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(waveform.len(), WAVEFORM_PEAKS);
        assert!(
            waveform.iter().all(|&peak| (30..=33).contains(&peak)),
            "a steady 1/8 tone"
        );
        let stranger = user(&f.db, "bob").await;
        assert_eq!(f.service.waveform(Some(stranger), id).await.unwrap(), None);
        assert_eq!(
            f.service.progress().await.unwrap(),
            Progress {
                tracks: 2,
                analyzed: 2,
                failed: 0
            }
        );
    }

    #[tokio::test]
    async fn silence_and_broken_files_are_recorded_once() {
        let f = fixture_with("ffmpeg", |root| {
            std::fs::create_dir_all(root).unwrap();
            std::fs::copy(fixture("silence.flac"), root.join("silence.flac")).unwrap();
            std::fs::copy(fixture("silence.flac"), root.join("broken.flac")).unwrap();
        })
        .await;
        let broken = f.dir.join("music/broken.flac");
        let size = std::fs::metadata(&broken).unwrap().len();
        std::fs::write(&broken, vec![0_u8; usize::try_from(size).unwrap()]).unwrap();
        f.drain().await;

        let silence = f.track("silence.flac").await;
        assert_eq!(silence.replay_gain, None);
        let waveform = f
            .service
            .waveform(Some(f.alice), silence.id.get())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(waveform, vec![0; WAVEFORM_PEAKS]);
        assert_eq!(
            f.service.progress().await.unwrap(),
            Progress {
                tracks: 2,
                analyzed: 1,
                failed: 1
            }
        );
        assert_eq!(
            f.service.pending().await.unwrap().len(),
            0,
            "a failure is not retried"
        );
        assert!(!f.service.work(1).await);
    }

    #[tokio::test]
    async fn unreachable_files_and_ffmpeg_are_retried_not_recorded() {
        let f = fixture_with("/nonexistent/ffmpeg", |root| {
            std::fs::create_dir_all(root).unwrap();
            std::fs::copy(fixture("silence.flac"), root.join("a.flac")).unwrap();
            std::fs::copy(fixture("silence.flac"), root.join("gone.flac")).unwrap();
        })
        .await;
        std::fs::remove_file(f.dir.join("music/gone.flac")).unwrap();
        let batch = f.service.pending().await.unwrap();
        assert_eq!(f.service.analyze_batch(batch, 1).await, 0, "nothing stored");
        assert_eq!(
            f.service.progress().await.unwrap(),
            Progress {
                tracks: 2,
                analyzed: 0,
                failed: 0
            }
        );
        assert_eq!(
            f.service.pending().await.unwrap().len(),
            2,
            "both come back"
        );
    }

    #[tokio::test]
    async fn old_failures_are_tried_again() {
        let f = fixture_with("ffmpeg", |root| {
            std::fs::create_dir_all(root).unwrap();
            std::fs::copy(fixture("silence.flac"), root.join("a.flac")).unwrap();
        })
        .await;
        let fail_at = |at: i64| {
            sqlx::query(
                "INSERT INTO track_analysis
                   (track_id, file_modified_at, file_size_bytes, error, analyzed_at)
                 SELECT id, file_modified_at, file_size_bytes, 'old ffmpeg', ? FROM tracks WHERE true
                 ON CONFLICT (track_id) DO UPDATE SET analyzed_at = excluded.analyzed_at",
            )
            .bind(at)
            .execute(f.db.pool())
        };
        fail_at(now_ms()).await.unwrap();
        assert_eq!(
            f.service.pending().await.unwrap().len(),
            0,
            "a fresh failure waits"
        );
        fail_at(now_ms() - RETRY_FAILED_AFTER_MS - 1).await.unwrap();
        f.drain().await;
        assert_eq!(
            f.service.progress().await.unwrap(),
            Progress {
                tracks: 1,
                analyzed: 1,
                failed: 0
            }
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn shutdown_kills_a_running_analysis() {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = TempDir::new();
        let fake = dir.join("ffmpeg");
        std::fs::write(&fake, "#!/bin/sh\nexec sleep 60\n").unwrap();
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
        let f = fixture_with(fake.to_str().unwrap(), |root| {
            std::fs::create_dir_all(root).unwrap();
            std::fs::copy(fixture("silence.flac"), root.join("a.flac")).unwrap();
        })
        .await;
        let (scans, finished) = watch::channel(0_u64);
        f.service.start(finished);
        tokio::time::sleep(Duration::from_millis(200)).await;
        tokio::time::timeout(Duration::from_secs(5), f.service.shutdown())
            .await
            .unwrap();
        assert_eq!(
            f.service.progress().await.unwrap().analyzed
                + f.service.progress().await.unwrap().failed,
            0,
            "nothing stored for a killed run"
        );
        drop(scans);
    }

    #[tokio::test]
    async fn a_finished_scan_wakes_the_worker() {
        let f = fixture_with("ffmpeg", |root| std::fs::create_dir_all(root).unwrap()).await;
        let (scans, finished) = watch::channel(0_u64);
        f.service.start(finished);
        std::fs::copy(fixture("silence.flac"), f.dir.join("music/a.flac")).unwrap();
        let libraries = LibraryService::new(f.db.clone());
        let id = libraries.list().await.unwrap()[0].id;
        scan(&f.db, &libraries.get(id).await.unwrap()).await;
        scans.send_modify(|n| *n += 1);
        tokio::time::timeout(Duration::from_secs(10), async {
            while f.service.progress().await.unwrap().analyzed == 0 {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap();
        f.service.shutdown().await;
    }
}
