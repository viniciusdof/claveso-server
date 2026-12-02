use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Instant;

use super::scan::{ScanError, ScanReport, scan_library};
use crate::config::TagsConfig;
use crate::db::{Database, now_ms};
use crate::library::LibraryService;
use crate::metrics::{Metrics, ScanOutcome};
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScanStatus {
    Running {
        report: ScanReport,
        started_at: i64,
    },
    Finished {
        report: ScanReport,
        finished_at: i64,
        duration_ms: i64,
    },
    Failed {
        error: String,
        finished_at: i64,
    },
}

#[derive(Clone)]
pub struct Scanner(Arc<Inner>);

struct Inner {
    db: Database,
    libraries: LibraryService,
    rules: TagsConfig,
    metrics: Metrics,
    status: Mutex<HashMap<i64, ScanStatus>>,
    cancel: CancellationToken,
    tasks: TaskTracker,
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
        rules: TagsConfig,
        metrics: Metrics,
    ) -> Self {
        Self(Arc::new(Inner {
            db,
            libraries,
            rules,
            metrics,
            status: Mutex::new(HashMap::new()),
            cancel: CancellationToken::new(),
            tasks: TaskTracker::new(),
        }))
    }

    /// Returns `false` when this library is already being scanned.
    #[must_use]
    pub fn start(&self, library_id: i64) -> bool {
        {
            let mut status = self.statuses();
            if matches!(status.get(&library_id), Some(ScanStatus::Running { .. })) {
                return false;
            }
            status.insert(
                library_id,
                ScanStatus::Running {
                    report: ScanReport::default(),
                    started_at: now_ms(),
                },
            );
        }
        let scanner = self.clone();
        self.0
            .tasks
            .spawn(async move { scanner.run(library_id).await });
        true
    }

    #[must_use]
    pub fn status(&self, library_id: i64) -> Option<ScanStatus> {
        self.statuses().get(&library_id).cloned()
    }

    /// Cancels running scans and waits for them, so the database can close safely.
    pub async fn shutdown(&self) {
        self.0.cancel.cancel();
        self.0.tasks.close();
        self.0.tasks.wait().await;
    }

    #[tracing::instrument(name = "scan", skip(self))]
    async fn run(&self, library_id: i64) {
        let started = Instant::now();
        let result = match self.0.libraries.get(library_id).await {
            Ok(library) => {
                scan_library(
                    &self.0.db,
                    &library,
                    &self.0.rules,
                    &self.0.cancel,
                    |report| {
                        if let Some(ScanStatus::Running {
                            report: current, ..
                        }) = self.statuses().get_mut(&library_id)
                        {
                            *current = report;
                        }
                    },
                )
                .await
            }
            Err(err) => {
                let status = ScanStatus::Failed {
                    error: err.to_string(),
                    finished_at: now_ms(),
                };
                self.statuses().insert(library_id, status);
                return;
            }
        };

        let elapsed = started.elapsed();
        let status = match result {
            Ok(report) => {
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
        self.statuses().insert(library_id, status);
    }

    fn statuses(&self) -> std::sync::MutexGuard<'_, HashMap<i64, ScanStatus>> {
        self.0.status.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{TempDir, fixture};

    async fn scanner_with_library() -> (Scanner, i64, TempDir) {
        let dir = TempDir::new();
        std::fs::copy(fixture("silence.flac"), dir.join("a.flac")).unwrap();

        let db = Database::open_in_memory().await.unwrap();
        let libraries = LibraryService::new(db.clone());
        let id = libraries.create("Music", dir.path()).await.unwrap();
        (
            Scanner::new(db, libraries, TagsConfig::default(), Metrics::new()),
            id,
            dir,
        )
    }

    async fn finished(scanner: &Scanner, library_id: i64) -> ScanStatus {
        for _ in 0..1_000_000 {
            match scanner.status(library_id) {
                Some(ScanStatus::Running { .. }) | None => tokio::task::yield_now().await,
                Some(done) => return done,
            }
        }
        panic!("scan did not finish");
    }

    #[tokio::test]
    async fn runs_one_scan_per_library_and_keeps_the_result() {
        let (scanner, id, dir) = scanner_with_library().await;

        assert!(scanner.start(id));
        assert!(!scanner.start(id), "already running");
        match finished(&scanner, id).await {
            ScanStatus::Finished { report, .. } => assert_eq!(report.added, 1, "{report:?}"),
            other => panic!("{other:?}"),
        }
        assert!(scanner.start(id), "a finished library can be scanned again");

        scanner.shutdown().await;
        drop(dir);
    }

    #[tokio::test]
    async fn unknown_libraries_fail() {
        let (scanner, _, _dir) = scanner_with_library().await;
        assert!(scanner.start(0));
        assert!(matches!(
            finished(&scanner, 0).await,
            ScanStatus::Failed { .. }
        ));
    }
}
