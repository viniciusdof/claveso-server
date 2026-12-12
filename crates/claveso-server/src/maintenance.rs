use std::fmt::Display;
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use tokio::time::MissedTickBehavior;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;
use tracing::Instrument as _;

use crate::auth::AuthService;
use crate::backup::BackupService;
use crate::catalog::ArtworkService;
use crate::history::HistoryService;
use crate::listens::ListensService;
use crate::metrics::Metrics;
use crate::settings::SettingsService;
use crate::streaming::StreamingService;

const EVERY: Duration = Duration::from_hours(1);

/// Periodic cleanup; each step reads the current settings when it runs.
#[derive(Clone)]
pub struct Maintenance(Arc<Inner>);

struct Inner {
    auth: AuthService,
    artwork: ArtworkService,
    history: HistoryService,
    listens: ListensService,
    streaming: StreamingService,
    settings: SettingsService,
    metrics: Metrics,
    backup: BackupService,
    cancel: CancellationToken,
    tasks: TaskTracker,
}

impl std::fmt::Debug for Maintenance {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Maintenance").finish_non_exhaustive()
    }
}

impl Maintenance {
    #[must_use]
    #[allow(
        clippy::too_many_arguments,
        reason = "one wiring point; each service is independent"
    )]
    pub fn new(
        auth: AuthService,
        artwork: ArtworkService,
        history: HistoryService,
        listens: ListensService,
        streaming: StreamingService,
        settings: SettingsService,
        metrics: Metrics,
        backup: BackupService,
    ) -> Self {
        Self(Arc::new(Inner {
            auth,
            artwork,
            history,
            listens,
            streaming,
            settings,
            metrics,
            backup,
            cancel: CancellationToken::new(),
            tasks: TaskTracker::new(),
        }))
    }

    pub fn start(&self) {
        let maintenance = self.clone();
        self.0.tasks.spawn(async move {
            let mut ticks = tokio::time::interval(EVERY);
            ticks.set_missed_tick_behavior(MissedTickBehavior::Delay);
            loop {
                tokio::select! {
                    _ = ticks.tick() => maintenance.run_once().await,
                    () = maintenance.0.cancel.cancelled() => return,
                }
            }
        });
    }

    #[tracing::instrument(name = "maintenance", skip(self))]
    pub async fn run_once(&self) {
        let Inner {
            auth,
            artwork,
            history,
            listens,
            streaming,
            backup,
            ..
        } = &*self.0;
        let settings = self.0.settings.current();
        self.step("web_sign_ins", auth.purge_expired_web_sign_ins())
            .await;
        self.step("device_tokens", auth.revoke_idle_devices()).await;
        self.step("cover_orphans", artwork.remove_orphans()).await;
        if let Some(retention) = settings.history.retention() {
            self.step("history", history.delete_older_than(retention))
                .await;
        }
        self.step("listen_outbox", listens.expire_stale()).await;
        if let Some(max_bytes) = settings.storage.cover_cache_max_bytes() {
            self.step("cover_cache", artwork.trim_cache(max_bytes))
                .await;
        }
        self.step(
            "transcode_cache",
            streaming.trim_cache(settings.storage.transcode_cache_max_bytes()),
        )
        .await;
        self.step("backup", backup.run_due()).await;
    }

    async fn step<E: Display>(
        &self,
        name: &'static str,
        work: impl Future<Output = Result<u64, E>>,
    ) {
        let span = tracing::info_span!(
            "maintenance.step",
            step = name,
            removed = tracing::field::Empty
        );
        let result = work.instrument(span.clone()).await;
        let outcome = match result {
            Ok(removed) => {
                span.record("removed", removed);
                if removed > 0 {
                    span.in_scope(|| tracing::info!(step = name, removed, "maintenance step done"));
                }
                "ok"
            }
            Err(err) => {
                span.in_scope(
                    || tracing::warn!(step = name, error = %err, "maintenance step failed"),
                );
                "error"
            }
        };
        self.0.metrics.maintenance(name, outcome);
    }

    pub async fn shutdown(&self) {
        self.0.cancel.cancel();
        self.0.tasks.close();
        self.0.tasks.wait().await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    use crate::db::Database;
    use crate::settings::Settings;

    #[tokio::test]
    async fn runs_at_start_and_stops_on_shutdown() {
        let db = Database::open_in_memory().await.unwrap();
        let mut settings = Settings::default();
        settings.backup.interval_hours = 0;
        let settings_service = SettingsService::new(db.clone(), Metrics::new(), settings);
        let auth = AuthService::new(db.clone(), settings_service.clone());
        let admin = auth
            .create_first_admin(auth.setup_code(), "root", "password")
            .await
            .unwrap();
        auth.start_web_sign_in(admin).await.unwrap();
        sqlx::query("UPDATE web_sign_ins SET expires_at = 0")
            .execute(db.pool())
            .await
            .unwrap();
        let sign_ins = || async {
            sqlx::query_scalar::<_, i64>("SELECT count(*) FROM web_sign_ins")
                .fetch_one(db.pool())
                .await
                .unwrap()
        };

        let artwork =
            ArtworkService::new(db.clone(), PathBuf::from("/nonexistent"), Metrics::new());
        let connectors = crate::connectors::ConnectorsService::new(
            &crate::config::Config::default(),
            db.clone(),
            Metrics::new(),
        );
        let listens = crate::listens::ListensService::new(
            db.clone(),
            connectors,
            settings_service.clone(),
            Metrics::new(),
        );
        let history = HistoryService::new(
            db.clone(),
            crate::catalog::CatalogService::new(db.clone()),
            listens.clone(),
        );
        let streaming = StreamingService::new(
            db.clone(),
            &crate::config::StreamingConfig::default(),
            PathBuf::from("/nonexistent"),
            &settings_service,
            Metrics::new(),
        );
        let maintenance = Maintenance::new(
            auth,
            artwork,
            history,
            listens,
            streaming,
            settings_service.clone(),
            Metrics::new(),
            BackupService::new(
                db.clone(),
                settings_service,
                PathBuf::from("/nonexistent/backups"),
                Metrics::new(),
            ),
        );
        maintenance.start();
        tokio::time::timeout(Duration::from_secs(30), async {
            while sign_ins().await > 0 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        tokio::time::timeout(Duration::from_secs(30), maintenance.shutdown())
            .await
            .unwrap();
    }
}
