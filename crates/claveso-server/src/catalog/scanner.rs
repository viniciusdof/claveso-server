use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use claveso_protocol::{ScanReport, ScanStatus};

use super::scan::{ScanError, scan_library_with_hints};
use crate::db::{Database, now_ms};
use crate::library::LibraryService;
use crate::metrics::{Metrics, ScanOutcome};
use crate::settings::{Settings, SettingsService};
use sqlx_otel::QueryAnnotateExt as _;
use tokio::sync::watch;
use tokio::time::MissedTickBehavior;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;
use tracing::Instrument as _;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScanTrigger {
    /// Libraries scanned less than this long ago are skipped.
    Boot(Duration),
    Interval,
    RulesChanged,
    Manual,
}

#[derive(Clone)]
pub struct Scanner(Arc<Inner>);

struct Inner {
    db: Database,
    libraries: LibraryService,
    settings: SettingsService,
    metrics: Metrics,
    state: Mutex<State>,
    finished: watch::Sender<u64>,
    cancel: CancellationToken,
    tasks: TaskTracker,
}

#[derive(Default)]
struct State {
    status: HashMap<i64, ScanStatus>,
    /// The rules changed mid-scan: scan these again when they finish.
    rescan: HashSet<i64>,
    /// Filesystem changes seen mid-scan: re-check these folders when it finishes.
    watch_pending: HashMap<i64, WatchHints>,
}

#[derive(Debug, Default)]
struct WatchHints {
    folders: HashSet<String>,
    full: bool,
}

impl WatchHints {
    fn has_work(&self) -> bool {
        self.full || !self.folders.is_empty()
    }

    fn merge(&mut self, other: Self) {
        self.full |= other.full;
        self.folders.extend(other.folders);
    }
}

impl std::fmt::Debug for Scanner {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Scanner").finish_non_exhaustive()
    }
}

impl Scanner {
    #[must_use]
    pub fn new(
        db: Database,
        libraries: LibraryService,
        settings: SettingsService,
        metrics: Metrics,
    ) -> Self {
        Self(Arc::new(Inner {
            db,
            libraries,
            settings,
            metrics,
            state: Mutex::new(State::default()),
            finished: watch::Sender::new(0),
            cancel: CancellationToken::new(),
            tasks: TaskTracker::new(),
        }))
    }

    /// Returns `false` when this library is already being scanned; `force` skips the missing guard.
    #[must_use]
    pub fn start(&self, library_id: i64, force: bool) -> bool {
        self.start_or_queue(library_id, force, false, true, WatchHints::default())
    }

    /// Filesystem changes schedule a scan of the changed folders; running scans queue them.
    #[must_use]
    pub fn watch_changed(&self, library_id: i64, folders: HashSet<String>, full: bool) -> bool {
        let hints = WatchHints { folders, full };
        self.start_or_queue(library_id, false, false, hints.full, hints)
    }

    fn start_or_queue(
        &self,
        library_id: i64,
        force: bool,
        queue_if_running: bool,
        deep: bool,
        hints: WatchHints,
    ) -> bool {
        {
            let mut state = self.state();
            if matches!(
                state.status.get(&library_id),
                Some(ScanStatus::Running { .. })
            ) {
                if hints.has_work() {
                    state
                        .watch_pending
                        .entry(library_id)
                        .or_default()
                        .merge(hints);
                } else if queue_if_running {
                    state.rescan.insert(library_id);
                }
                return false;
            }
            state.status.insert(
                library_id,
                ScanStatus::Running {
                    report: ScanReport::default(),
                    started_at: now_ms(),
                },
            );
        }
        let scanner = self.clone();
        let scan = async move { scanner.run(library_id, force, deep, hints).await };
        self.0
            .tasks
            .spawn(scan.instrument(tracing::Span::current()));
        true
    }

    #[must_use]
    pub fn status(&self, library_id: i64) -> Option<ScanStatus> {
        self.state().status.get(&library_id).cloned()
    }

    /// Changes after every scan that was not cancelled.
    #[must_use]
    pub fn finished(&self) -> watch::Receiver<u64> {
        self.0.finished.subscribe()
    }

    #[must_use]
    pub fn running(&self) -> Vec<(i64, ScanStatus)> {
        self.state()
            .status
            .iter()
            .filter(|(_, status)| matches!(status, ScanStatus::Running { .. }))
            .map(|(id, status)| (*id, status.clone()))
            .collect()
    }

    /// At boot, on every interval, and whenever the tag rules change.
    pub fn schedule(&self) {
        self.schedule_with(|settings| settings.scan.interval());
    }

    fn schedule_with(&self, period: fn(&Settings) -> Option<Duration>) {
        let scanner = self.clone();
        let mut updates = self.0.settings.subscribe();
        self.0.tasks.spawn(async move {
            let mut current = Arc::clone(&updates.borrow_and_update());
            let mut ticks = period(&current).map(|every| ticker(every, true));
            let mut booting = ticks.is_some();
            loop {
                let tick = async {
                    match ticks.as_mut() {
                        Some(ticks) => drop(ticks.tick().await),
                        None => std::future::pending().await,
                    }
                };
                tokio::select! {
                    () = tick => {
                        let trigger = match period(&current) {
                            Some(every) if booting => ScanTrigger::Boot(every),
                            _ => ScanTrigger::Interval,
                        };
                        booting = false;
                        scanner.scan_all(trigger).await;
                    }
                    changed = updates.changed() => {
                        if changed.is_err() {
                            return;
                        }
                        let next = Arc::clone(&updates.borrow_and_update());
                        if next.tags != current.tags {
                            scanner.scan_all(ScanTrigger::RulesChanged).await;
                        }
                        if period(&next) != period(&current) {
                            booting = false;
                            ticks = period(&next).map(|every| ticker(every, false));
                        }
                        current = next;
                    }
                    () = scanner.0.cancel.cancelled() => return,
                }
            }
        });
    }

    #[tracing::instrument(name = "scan.all", skip(self))]
    pub async fn scan_all(&self, trigger: ScanTrigger) {
        let libraries = match self.0.libraries.list().await {
            Ok(libraries) => libraries,
            Err(err) => {
                tracing::error!(error = %err, "cannot list libraries to scan");
                return;
            }
        };
        for library in libraries {
            if let ScanTrigger::Boot(fresh) = trigger
                && self.scanned_within(library.id, fresh)
            {
                continue;
            }
            let _started = self.start_or_queue(
                library.id,
                false,
                trigger == ScanTrigger::RulesChanged,
                !matches!(trigger, ScanTrigger::Interval),
                WatchHints::default(),
            );
        }
    }

    fn scanned_within(&self, library_id: i64, fresh: Duration) -> bool {
        let fresh_ms = i64::try_from(fresh.as_millis()).unwrap_or(i64::MAX);
        matches!(
            self.status(library_id),
            Some(ScanStatus::Finished { finished_at, duration_ms, .. })
                if finished_at - duration_ms > now_ms().saturating_sub(fresh_ms)
        )
    }

    /// Loads the scans finished before the last shutdown.
    #[tracing::instrument(skip(self), err(level = "info"))]
    pub async fn restore(&self) -> Result<(), sqlx::Error> {
        let rows = sqlx::query!(
            r#"SELECT library_id AS "library_id!", last_scan AS "last_scan!"
               FROM scan_state WHERE last_scan IS NOT NULL"#
        )
        .with_operation("SELECT", "scan_state")
        .fetch_all(self.0.db.pool())
        .await?;
        let mut state = self.state();
        for row in rows {
            if let Ok(status) = serde_json::from_str::<ScanStatus>(&row.last_scan)
                && matches!(
                    status,
                    ScanStatus::Finished { .. }
                        | ScanStatus::Failed { .. }
                        | ScanStatus::Stopped { .. }
                )
            {
                state.status.entry(row.library_id).or_insert(status);
            } else {
                tracing::warn!(
                    library_id = row.library_id,
                    "ignoring unreadable scan result"
                );
            }
        }
        Ok(())
    }

    async fn persist(&self, library_id: i64, status: &ScanStatus) {
        let stored = match serde_json::to_string(status) {
            Ok(json) => sqlx::query!(
                "INSERT INTO scan_state (library_id, last_scan) VALUES (?1, ?2)
                 ON CONFLICT (library_id) DO UPDATE SET last_scan = ?2",
                library_id,
                json,
            )
            .with_operation("INSERT", "scan_state")
            .execute(self.0.db.pool())
            .await
            .map(drop)
            .map_err(|err| err.to_string()),
            Err(err) => Err(err.to_string()),
        };
        if let Err(error) = stored {
            tracing::warn!(error, "cannot store the scan result");
        }
    }

    /// Cancels running scans and waits for them, so the database can close safely.
    pub async fn shutdown(&self) {
        self.0.cancel.cancel();
        self.0.tasks.close();
        self.0.tasks.wait().await;
    }

    #[allow(
        clippy::too_many_lines,
        reason = "one scan run: execute, map the result to status, then queue follow-up work"
    )]
    #[tracing::instrument(name = "scan", skip(self))]
    async fn run(&self, library_id: i64, force: bool, deep: bool, hints: WatchHints) {
        let started = Instant::now();
        let settings = Arc::clone(&self.0.settings.current());
        let result = match self.0.libraries.get(library_id).await {
            Ok(library) => {
                scan_library_with_hints(
                    &self.0.db,
                    &library,
                    &settings.tags,
                    settings.scan.missing_guard().filter(|_| !force),
                    &self.0.cancel,
                    |report| {
                        if let Some(ScanStatus::Running {
                            report: current, ..
                        }) = self.state().status.get_mut(&library_id)
                        {
                            *current = report;
                        }
                    },
                    deep,
                    &hints.folders,
                )
                .await
            }
            Err(err) => {
                let status = ScanStatus::Failed {
                    error: err.to_string(),
                    finished_at: now_ms(),
                };
                let mut state = self.state();
                state.status.insert(library_id, status);
                state.rescan.remove(&library_id);
                state.watch_pending.remove(&library_id);
                return;
            }
        };

        let elapsed = started.elapsed();
        let cancelled = matches!(result, Err(ScanError::Cancelled));
        let status = match result {
            Ok(report) => {
                self.prune(library_id, &report).await;
                self.0
                    .metrics
                    .scan(ScanOutcome::Completed, elapsed, Some(&report));
                tracing::info!(?report, "library scan finished");
                ScanStatus::Finished {
                    report,
                    finished_at: now_ms(),
                    duration_ms: i64::try_from(elapsed.as_millis()).unwrap_or(i64::MAX),
                }
            }
            Err(ScanError::TooManyMissing { missing, present }) => {
                self.0.metrics.scan(ScanOutcome::Stopped, elapsed, None);
                tracing::warn!(
                    missing,
                    present,
                    "library scan stopped: too much of it would go missing"
                );
                ScanStatus::Stopped {
                    missing,
                    present,
                    finished_at: now_ms(),
                }
            }
            Err(err) => {
                let outcome = if matches!(err, ScanError::Cancelled) {
                    ScanOutcome::Cancelled
                } else {
                    tracing::error!(error = %err, "library scan failed");
                    ScanOutcome::Failed
                };
                self.0.metrics.scan(outcome, elapsed, None);
                ScanStatus::Failed {
                    error: err.to_string(),
                    finished_at: now_ms(),
                }
            }
        };
        if !cancelled {
            self.persist(library_id, &status).await;
            self.0.finished.send_modify(|scans| *scans += 1);
        }
        let (rescan, hints) = {
            let mut state = self.state();
            state.status.insert(library_id, status);
            let rescan = state.rescan.remove(&library_id);
            let hints = if rescan {
                state.watch_pending.remove(&library_id);
                None
            } else {
                state.watch_pending.remove(&library_id)
            };
            (rescan, hints)
        };
        if self.0.cancel.is_cancelled() {
            return;
        }
        if rescan {
            let _started = self.start(library_id, false);
        } else if let Some(hints) = hints {
            let _started = self.start_or_queue(library_id, false, false, hints.full, hints);
        }
    }

    async fn prune(&self, library_id: i64, report: &ScanReport) {
        let purge = if report.found == 0 {
            None
        } else {
            self.0
                .settings
                .current()
                .scan
                .purge_cutoff(now_ms())
                .map(|before| (library_id, before))
        };
        super::prune_and_record(&self.0.db, &self.0.metrics, purge).await;
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.0.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// After a settings change the first tick waits a full period instead of scanning at once.
fn ticker(every: Duration, immediately: bool) -> tokio::time::Interval {
    let mut ticks = tokio::time::interval(every);
    ticks.set_missed_tick_behavior(MissedTickBehavior::Delay);
    if !immediately {
        ticks.reset();
    }
    ticks
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{TempDir, fixture};

    async fn scanner_with_library() -> (Scanner, i64, TempDir) {
        scanner_with(Settings::default()).await
    }

    async fn scanner_with(settings: Settings) -> (Scanner, i64, TempDir) {
        let dir = TempDir::new();
        std::fs::copy(fixture("silence.flac"), dir.join("a.flac")).unwrap();

        let db = Database::open_in_memory().await.unwrap();
        let libraries = LibraryService::new(db.clone());
        let id = libraries.create("Music", dir.path(), None).await.unwrap();
        let settings = SettingsService::new(db.clone(), Metrics::new(), settings);
        (
            Scanner::new(db, libraries, settings, Metrics::new()),
            id,
            dir,
        )
    }

    /// Tests count interval minutes as tens of milliseconds.
    fn fast(settings: &Settings) -> Option<Duration> {
        let minutes = u64::from(settings.scan.interval_minutes);
        (minutes > 0).then(|| Duration::from_millis(minutes * 10))
    }

    async fn eventually(check: impl Fn() -> bool) {
        tokio::time::timeout(Duration::from_secs(30), async {
            while !check() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
    }

    async fn finished(scanner: &Scanner, library_id: i64) -> ScanStatus {
        let done = async {
            loop {
                match scanner.status(library_id) {
                    Some(ScanStatus::Running { .. }) | None => {
                        tokio::time::sleep(Duration::from_millis(5)).await;
                    }
                    Some(done) => return done,
                }
            }
        };
        tokio::time::timeout(Duration::from_secs(30), done)
            .await
            .expect("the scan did not finish within 30 s")
    }

    #[tokio::test]
    async fn runs_one_scan_per_library_and_keeps_the_result() {
        let (scanner, id, dir) = scanner_with_library().await;

        assert!(scanner.start(id, false));
        assert!(!scanner.start(id, false), "already running");
        match finished(&scanner, id).await {
            ScanStatus::Finished { report, .. } => assert_eq!(report.added, 1, "{report:?}"),
            other => panic!("{other:?}"),
        }
        assert!(
            scanner.start(id, false),
            "a finished library can be scanned again"
        );

        scanner.shutdown().await;
        drop(dir);
    }

    #[tokio::test]
    async fn unknown_libraries_fail() {
        let (scanner, _, _dir) = scanner_with_library().await;
        assert!(scanner.start(0, false));
        assert!(matches!(
            finished(&scanner, 0).await,
            ScanStatus::Failed { .. }
        ));
    }

    #[tokio::test]
    async fn scheduled_scans_run_at_once_then_on_every_tick_until_shutdown() {
        let (scanner, id, dir) = scanner_with_library().await;
        scanner.schedule_with(fast);
        match finished(&scanner, id).await {
            ScanStatus::Finished { report, .. } => assert_eq!(report.added, 1, "{report:?}"),
            other => panic!("{other:?}"),
        }

        std::fs::copy(fixture("silence.mp3"), dir.join("b.part")).unwrap();
        std::fs::rename(dir.join("b.part"), dir.join("b.mp3")).unwrap();
        let picked_up = async {
            loop {
                if let Some(ScanStatus::Finished { report, .. }) = scanner.status(id)
                    && report.found == 2
                {
                    return report;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        };
        let report = tokio::time::timeout(Duration::from_secs(30), picked_up)
            .await
            .unwrap();
        assert_eq!((report.unchanged, report.added), (1, 1));

        tokio::time::timeout(Duration::from_secs(30), scanner.shutdown())
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn the_schedule_follows_setting_changes() {
        let mut settings = Settings::default();
        settings.scan.interval_minutes = 0;
        let (scanner, id, dir) = scanner_with(settings.clone()).await;
        scanner.schedule_with(fast);
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(scanner.status(id), None, "scheduling is off");

        settings.tags.genre_separators = vec![";".to_owned()];
        scanner.0.settings.replace(settings.clone());
        eventually(|| matches!(scanner.status(id), Some(ScanStatus::Finished { .. }))).await;

        std::fs::copy(fixture("silence.mp3"), dir.join("b.mp3")).unwrap();
        settings.scan.interval_minutes = 2;
        scanner.0.settings.replace(settings);
        eventually(|| {
            matches!(scanner.status(id), Some(ScanStatus::Finished { report, .. }) if report.found == 2)
        })
        .await;

        tokio::time::timeout(Duration::from_secs(30), scanner.shutdown())
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn a_rule_change_during_a_scan_queues_another() {
        let (scanner, id, _dir) = scanner_with_library().await;
        scanner.state().status.insert(
            id,
            ScanStatus::Running {
                report: ScanReport::default(),
                started_at: 0,
            },
        );
        scanner.scan_all(ScanTrigger::Interval).await;
        assert!(
            scanner.state().rescan.is_empty(),
            "scheduled ticks just skip"
        );

        scanner.scan_all(ScanTrigger::RulesChanged).await;
        assert!(scanner.state().rescan.contains(&id));

        scanner.run(id, false, true, WatchHints::default()).await;
        assert!(scanner.state().rescan.is_empty());
        assert!(
            matches!(scanner.status(id), Some(ScanStatus::Running { .. })),
            "the queued scan started"
        );
        finished(&scanner, id).await;
        scanner.shutdown().await;
    }

    #[tokio::test]
    async fn watch_changes_during_a_scan_merge_into_one_rescan() {
        let (scanner, id, _dir) = scanner_with_library().await;
        scanner.state().status.insert(
            id,
            ScanStatus::Running {
                report: ScanReport::default(),
                started_at: 0,
            },
        );
        assert!(!scanner.watch_changed(id, HashSet::from(["a".to_owned()]), false));
        assert!(!scanner.watch_changed(id, HashSet::from(["b".to_owned()]), true));
        let pending = scanner.state().watch_pending.remove(&id).unwrap();
        assert_eq!(
            pending.folders,
            HashSet::from(["a".to_owned(), "b".to_owned()])
        );
        assert!(pending.full);
        scanner.state().status.clear();
        scanner.shutdown().await;
    }

    #[tokio::test]
    async fn a_finished_scan_purges_tracks_missing_past_the_setting() {
        let mut settings = Settings::default();
        settings.scan.missing_track_days = 1;
        let (scanner, id, dir) = scanner_with(settings).await;
        std::fs::copy(fixture("silence.mp3"), dir.join("b.mp3")).unwrap();
        assert!(scanner.start(id, false));
        finished(&scanner, id).await;

        std::fs::remove_file(dir.join("a.flac")).unwrap();
        assert!(scanner.start(id, false));
        finished(&scanner, id).await;
        sqlx::query("UPDATE tracks SET missing_at = 1")
            .execute(scanner.0.db.pool())
            .await
            .unwrap();

        assert!(scanner.start(id, false));
        finished(&scanner, id).await;

        let tracks: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM tracks")
            .fetch_one(scanner.0.db.pool())
            .await
            .unwrap();
        assert_eq!(tracks, 1, "the missing track was purged");
        scanner.shutdown().await;
    }

    #[tokio::test]
    async fn a_scan_that_finds_no_files_keeps_tracks_missing() {
        let mut settings = Settings::default();
        settings.scan.missing_track_days = 1;
        let (scanner, id, dir) = scanner_with(settings).await;
        assert!(scanner.start(id, false));
        finished(&scanner, id).await;

        std::fs::remove_file(dir.join("a.flac")).unwrap();
        assert!(scanner.start(id, false));
        finished(&scanner, id).await;
        sqlx::query("UPDATE tracks SET missing_at = 1")
            .execute(scanner.0.db.pool())
            .await
            .unwrap();

        assert!(scanner.start(id, false));
        finished(&scanner, id).await;

        let tracks: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM tracks")
            .fetch_one(scanner.0.db.pool())
            .await
            .unwrap();
        assert_eq!(tracks, 1, "a scan that found no files purges nothing");
        scanner.shutdown().await;
    }

    #[tokio::test]
    async fn a_scan_that_would_empty_the_library_stops_until_forced() {
        let (scanner, id, dir) = scanner_with_library().await;
        std::fs::copy(fixture("silence.mp3"), dir.join("b.mp3")).unwrap();
        assert!(scanner.start(id, false));
        finished(&scanner, id).await;

        std::fs::remove_file(dir.join("a.flac")).unwrap();
        std::fs::remove_file(dir.join("b.mp3")).unwrap();
        assert!(scanner.start(id, false));
        let stopped = finished(&scanner, id).await;
        assert!(
            matches!(
                stopped,
                ScanStatus::Stopped {
                    missing: 2,
                    present: 2,
                    ..
                }
            ),
            "{stopped:?}"
        );
        let present: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM tracks WHERE missing_at IS NULL")
                .fetch_one(scanner.0.db.pool())
                .await
                .unwrap();
        assert_eq!(present, 2, "an unmounted folder marks nothing missing");

        assert!(scanner.start(id, true));
        match finished(&scanner, id).await {
            ScanStatus::Finished { report, .. } => assert_eq!(report.missing, 2),
            other => panic!("{other:?}"),
        }
        scanner.shutdown().await;
    }

    #[tokio::test]
    async fn the_default_setting_keeps_missing_tracks() {
        let (scanner, id, dir) = scanner_with_library().await;
        std::fs::copy(fixture("silence.mp3"), dir.join("b.mp3")).unwrap();
        assert!(scanner.start(id, false));
        finished(&scanner, id).await;

        std::fs::remove_file(dir.join("a.flac")).unwrap();
        assert!(scanner.start(id, false));
        finished(&scanner, id).await;
        sqlx::query("UPDATE tracks SET missing_at = 1")
            .execute(scanner.0.db.pool())
            .await
            .unwrap();

        assert!(scanner.start(id, false));
        finished(&scanner, id).await;

        let tracks: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM tracks")
            .fetch_one(scanner.0.db.pool())
            .await
            .unwrap();
        assert_eq!(tracks, 2, "the default never purges");
        scanner.shutdown().await;
    }

    #[tokio::test]
    async fn huge_scan_intervals_do_not_panic() {
        let _ticks = ticker(Duration::from_mins(u64::from(u32::MAX)), false);
    }

    #[tokio::test]
    async fn results_survive_a_restart_and_spare_fresh_libraries_at_boot() {
        let (scanner, id, _dir) = scanner_with_library().await;
        assert!(scanner.start(id, false));
        let first = finished(&scanner, id).await;
        scanner.shutdown().await;

        let inner = &scanner.0;
        let restarted = Scanner::new(
            inner.db.clone(),
            inner.libraries.clone(),
            inner.settings.clone(),
            Metrics::new(),
        );
        assert_eq!(restarted.status(id), None);
        restarted.restore().await.unwrap();
        assert_eq!(restarted.status(id), Some(first.clone()));

        restarted
            .scan_all(ScanTrigger::Boot(Duration::from_hours(1)))
            .await;
        assert_eq!(restarted.status(id), Some(first), "scanned recently");
        restarted.scan_all(ScanTrigger::Boot(Duration::ZERO)).await;
        assert!(matches!(
            restarted.status(id),
            Some(ScanStatus::Running { .. })
        ));
        finished(&restarted, id).await;
        restarted.shutdown().await;
    }
}
