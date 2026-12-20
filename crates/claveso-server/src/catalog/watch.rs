use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use notify::{
    Config, Event, EventKind, EventKindMask, RecommendedWatcher, RecursiveMode, Watcher as _,
};
use tokio::sync::mpsc;
use tokio::time::{Instant, MissedTickBehavior};
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

use super::Scanner;
use crate::library::LibraryService;
use crate::metrics::Metrics;
use crate::settings::SettingsService;

const FALLBACK_RECONCILE_INTERVAL: Duration = Duration::from_secs(60);
const FAILED_WATCH_RETRY: Duration = Duration::from_secs(60);
const SHUTDOWN_WAIT: Duration = Duration::from_secs(3);
const EVENT_BUFFER: usize = 256;

#[derive(Clone)]
pub struct WatcherService(Arc<Inner>);

struct Inner {
    libraries: LibraryService,
    scanner: Scanner,
    settings: SettingsService,
    metrics: Metrics,
    cancel: CancellationToken,
    tasks: TaskTracker,
    #[cfg(test)]
    watched_tx: tokio::sync::watch::Sender<Vec<i64>>,
}

impl std::fmt::Debug for WatcherService {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WatcherService").finish_non_exhaustive()
    }
}

struct Active {
    watcher: RecommendedWatcher,
    watched: HashMap<i64, PathBuf>,
    failed: HashMap<i64, FailedWatch>,
    overflow: Arc<AtomicBool>,
}

struct FailedWatch {
    root: PathBuf,
    retry_at: Instant,
}

impl WatcherService {
    #[must_use]
    pub fn new(
        libraries: LibraryService,
        scanner: Scanner,
        settings: SettingsService,
        metrics: Metrics,
    ) -> Self {
        Self(Arc::new(Inner {
            libraries,
            scanner,
            settings,
            metrics,
            cancel: CancellationToken::new(),
            tasks: TaskTracker::new(),
            #[cfg(test)]
            watched_tx: tokio::sync::watch::channel(Vec::new()).0,
        }))
    }

    #[cfg(test)]
    #[must_use]
    pub fn subscribe_watched(&self) -> tokio::sync::watch::Receiver<Vec<i64>> {
        self.0.watched_tx.subscribe()
    }

    pub fn start(&self) {
        let service = self.clone();
        self.0.tasks.spawn(async move { service.run().await });
    }

    pub async fn shutdown(&self) {
        self.0.cancel.cancel();
        self.0.tasks.close();
        let _ = tokio::time::timeout(SHUTDOWN_WAIT, self.0.tasks.wait()).await;
    }

    async fn run(&self) {
        let mut updates = self.0.settings.subscribe();
        let mut libraries_changed = self.0.libraries.subscribe_changes();
        let _ = libraries_changed.borrow_and_update();
        let mut current = Arc::clone(&updates.borrow_and_update());
        let mut delay = current.scan.watch_delay();
        let (tx, mut events) = mpsc::channel::<Event>(EVENT_BUFFER);
        let mut active: Option<Active> = None;
        let mut debounce = Debounce::default();
        let mut ticks = tokio::time::interval(FALLBACK_RECONCILE_INTERVAL);
        ticks.set_missed_tick_behavior(MissedTickBehavior::Delay);
        loop {
            let deadline = debounce.next_deadline();
            tokio::select! {
                () = self.0.cancel.cancelled() => break,
                changed = updates.changed() => {
                    if changed.is_err() {
                        break;
                    }
                    current = Arc::clone(&updates.borrow_and_update());
                    let next = current.scan.watch_delay();
                    let delay_changed = next != delay;
                    if next.is_none() && delay.is_some() {
                        tracing::info!("filesystem watcher disabled");
                        active = None;
                        debounce.clear();
                        #[cfg(test)]
                        {
                            let _ = self.0.watched_tx.send(Vec::new());
                        }
                    } else if next.is_some() && delay.is_none() {
                        if let Some(ms) = next {
                            tracing::info!(debounce_ms = ms.as_millis(), "filesystem watcher enabled");
                        }
                        active = None;
                    }
                    delay = next;
                    if delay.is_some() && delay_changed {
                        let _ = libraries_changed.borrow_and_update();
                        self.ensure_active(&tx, &mut active).await;
                    }
                }
                changed = libraries_changed.changed(), if delay.is_some() => {
                    if changed.is_ok() {
                        self.ensure_active(&tx, &mut active).await;
                    }
                }
                event = events.recv() => {
                    if let (Some(delay), Some(event), Some(current)) =
                        (delay, event, active.as_ref())
                    {
                        handle_event(&event, delay, current, &mut debounce);
                    }
                }
                _ = ticks.tick(), if delay.is_some() => {
                    if let (Some(delay), Some(current)) = (delay, active.as_mut())
                        && current.overflow.swap(false, Ordering::Relaxed)
                    {
                        tracing::warn!("filesystem events overflowed; rescanning watched libraries");
                        for id in current.watched.keys() {
                            debounce.record_full(*id, Instant::now(), delay);
                        }
                    }
                    self.ensure_active(&tx, &mut active).await;
                }
                () = wait_deadline(deadline) => {
                    if delay.is_some() {
                        self.trigger(&mut debounce);
                    }
                }
            }
        }
        drop(active);
    }

    async fn ensure_active(&self, tx: &mpsc::Sender<Event>, active: &mut Option<Active>) {
        if active.is_none() {
            let overflow = Arc::new(AtomicBool::new(false));
            match make_watcher(tx.clone(), Arc::clone(&overflow)) {
                Ok(watcher) => {
                    *active = Some(Active {
                        watcher,
                        watched: HashMap::new(),
                        failed: HashMap::new(),
                        overflow,
                    });
                }
                Err(err) => {
                    tracing::warn!(error = %err, "cannot start the filesystem watcher");
                    return;
                }
            }
        }
        if let Some(active) = active.as_mut() {
            self.reconcile(active).await;
        }
    }

    #[tracing::instrument(name = "watch.reconcile", skip_all)]
    async fn reconcile(&self, active: &mut Active) {
        let libraries = match self.0.libraries.list().await {
            Ok(libraries) => libraries,
            Err(err) => {
                tracing::warn!(error = %err, "cannot list libraries to watch");
                return;
            }
        };
        let desired: HashMap<i64, PathBuf> = libraries
            .into_iter()
            .map(|library| (library.id, PathBuf::from(library.root_path)))
            .collect();
        active.watched.retain(|id, root| {
            if desired.get(id) == Some(root) && root.is_dir() {
                return true;
            }
            if let Err(err) = active.watcher.unwatch(root) {
                tracing::debug!(library_id = id, path = %root.display(), error = %err, "cannot unwatch library");
            }
            false
        });
        active
            .failed
            .retain(|id, failed| desired.get(id) == Some(&failed.root));
        let now = Instant::now();
        for (id, root) in desired {
            if active.watched.contains_key(&id) {
                continue;
            }
            if let Some(failed) = active.failed.get(&id)
                && failed.retry_at > now
            {
                continue;
            }
            match active.watcher.watch(&root, RecursiveMode::Recursive) {
                Ok(()) => {
                    active.failed.remove(&id);
                    tracing::info!(library_id = %id, path = %root.display(), "watching library");
                    active.watched.insert(id, root);
                }
                Err(err) => {
                    let retrying = active.failed.contains_key(&id);
                    if retrying {
                        tracing::debug!(library_id = %id, path = %root.display(), error = %err, "library folder is still unavailable to watch");
                    } else {
                        tracing::warn!(library_id = %id, path = %root.display(), error = %err, "cannot watch library folder");
                    }
                    active.failed.insert(
                        id,
                        FailedWatch {
                            root,
                            retry_at: now + FAILED_WATCH_RETRY,
                        },
                    );
                }
            }
        }
        #[cfg(test)]
        {
            let mut ids: Vec<i64> = active.watched.keys().copied().collect();
            ids.sort_unstable();
            let _ = self.0.watched_tx.send(ids);
        }
    }

    fn trigger(&self, debounce: &mut Debounce) {
        for (library_id, batch) in debounce.due(Instant::now()) {
            self.0.metrics.watch_trigger();
            let span = tracing::info_span!(
                "watch.scan",
                library_id,
                folders = batch.folders.len(),
                full = batch.full
            );
            let _entered = span.enter();
            let started = self
                .0
                .scanner
                .watch_changed(library_id, batch.folders, batch.full);
            if started {
                tracing::info!(
                    library_id,
                    full = batch.full,
                    "filesystem change started a scan"
                );
            } else {
                tracing::debug!(library_id, "scan already running; change queued");
            }
        }
    }
}

fn make_watcher(
    tx: mpsc::Sender<Event>,
    overflow: Arc<AtomicBool>,
) -> Result<RecommendedWatcher, notify::Error> {
    let config = Config::default().with_event_kinds(EventKindMask::CORE);
    RecommendedWatcher::new(
        move |result: Result<Event, notify::Error>| match result {
            Ok(event) => {
                if tx.try_send(event).is_err() {
                    overflow.store(true, Ordering::Relaxed);
                }
            }
            Err(err) => {
                tracing::warn!(error = %err, "filesystem watch error");
                overflow.store(true, Ordering::Relaxed);
            }
        },
        config,
    )
}

fn handle_event(event: &Event, delay: Duration, active: &Active, debounce: &mut Debounce) {
    if !matches!(
        event.kind,
        EventKind::Create(_) | EventKind::Modify(_) | EventKind::Remove(_) | EventKind::Any
    ) {
        return;
    }
    let now = Instant::now();
    if event.paths.is_empty() {
        for id in active.watched.keys() {
            debounce.record_full(*id, now, delay);
        }
        return;
    }
    for path in &event.paths {
        let Some((library_id, root)) = library_for_path(&active.watched, path) else {
            continue;
        };
        let folders = folders_for_path(root, path);
        debounce.record(library_id, folders, false, now, delay);
    }
}

fn library_for_path<'a>(
    watched: &'a HashMap<i64, PathBuf>,
    path: &Path,
) -> Option<(i64, &'a Path)> {
    watched
        .iter()
        .filter(|(_, root)| path.starts_with(root))
        .max_by_key(|(_, root)| root.as_os_str().len())
        .map(|(id, root)| (*id, root.as_path()))
}

fn folders_for_path(root: &Path, path: &Path) -> HashSet<String> {
    let Ok(relative) = path.strip_prefix(root) else {
        return HashSet::new();
    };
    let mut folders = HashSet::new();
    let parent = relative.parent().unwrap_or_else(|| Path::new(""));
    folders.insert(parent.to_string_lossy().into_owned());
    if !relative.as_os_str().is_empty() {
        folders.insert(relative.to_string_lossy().into_owned());
    }
    folders
}

async fn wait_deadline(deadline: Option<Instant>) {
    match deadline {
        Some(deadline) => tokio::time::sleep_until(deadline).await,
        None => std::future::pending::<()>().await,
    }
}

#[derive(Default)]
struct Debounce {
    pending: HashMap<i64, Pending>,
}

struct Pending {
    deadline: Instant,
    folders: HashSet<String>,
    full: bool,
}

struct WatchBatch {
    folders: HashSet<String>,
    full: bool,
}

impl Debounce {
    fn record(
        &mut self,
        library_id: i64,
        folders: HashSet<String>,
        full: bool,
        now: Instant,
        delay: Duration,
    ) {
        let pending = self.pending.entry(library_id).or_insert_with(|| Pending {
            deadline: now,
            folders: HashSet::new(),
            full: false,
        });
        pending.deadline = now + delay;
        pending.folders.extend(folders);
        pending.full |= full;
    }

    fn record_full(&mut self, library_id: i64, now: Instant, delay: Duration) {
        self.record(library_id, HashSet::new(), true, now, delay);
    }

    fn due(&mut self, now: Instant) -> Vec<(i64, WatchBatch)> {
        let mut ids: Vec<i64> = self
            .pending
            .iter()
            .filter(|(_, pending)| pending.deadline <= now)
            .map(|(id, _)| *id)
            .collect();
        ids.sort_unstable();
        ids.into_iter()
            .filter_map(|id| {
                self.pending.remove(&id).map(|pending| {
                    (
                        id,
                        WatchBatch {
                            folders: pending.folders,
                            full: pending.full,
                        },
                    )
                })
            })
            .collect()
    }

    fn next_deadline(&self) -> Option<Instant> {
        self.pending.values().map(|pending| pending.deadline).min()
    }

    fn clear(&mut self) {
        self.pending.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_burst_debounces_and_merges_changed_folders() {
        let start = Instant::now();
        let delay = Duration::from_millis(100);
        let mut debounce = Debounce::default();
        debounce.record(1, HashSet::from(["a".to_owned()]), false, start, delay);
        let later = start + Duration::from_millis(60);
        debounce.record(1, HashSet::from(["b".to_owned()]), false, later, delay);
        debounce.record_full(2, start, delay);

        assert!(debounce.due(later + Duration::from_millis(30)).is_empty());
        let due = debounce.due(start + delay + Duration::from_millis(60));
        assert_eq!(due.len(), 2);
        assert_eq!(due[0].0, 1);
        assert_eq!(
            due[0].1.folders,
            HashSet::from(["a".to_owned(), "b".to_owned()])
        );
        assert!(!due[0].1.full);
        assert_eq!(due[1].0, 2);
        assert!(due[1].1.full);
        assert!(debounce.next_deadline().is_none());
    }

    #[test]
    fn a_change_maps_to_its_folder_and_parent() {
        let root = Path::new("/music");
        assert_eq!(
            folders_for_path(root, Path::new("/music/a/b/song.flac")),
            HashSet::from(["a/b".to_owned(), "a/b/song.flac".to_owned()])
        );
        assert_eq!(
            folders_for_path(root, Path::new("/music/song.flac")),
            HashSet::from([String::new(), "song.flac".to_owned()])
        );
        assert!(folders_for_path(root, Path::new("/elsewhere/song.flac")).is_empty());
    }

    async fn wait_watched(watched: &mut tokio::sync::watch::Receiver<Vec<i64>>, expected: bool) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
        loop {
            let ready = if expected {
                !watched.borrow().is_empty()
            } else {
                watched.borrow().is_empty()
            };
            if ready {
                return;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "watcher did not reach watched={expected}: {:?}",
                *watched.borrow()
            );
            tokio::select! {
                changed = watched.changed() => { let _ = changed; }
                () = tokio::time::sleep_until(deadline) => {}
            }
        }
    }

    async fn wait_tracks(db: &crate::db::Database, expected: i64) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
        loop {
            let tracks: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM tracks")
                .fetch_one(db.pool())
                .await
                .unwrap();
            if tracks == expected {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "watcher did not reach {expected} tracks (has {tracks})"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    async fn wait_scan_finished(scanner: &Scanner, library: i64) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
        loop {
            let running = scanner
                .status(library)
                .is_none_or(|status| matches!(status, crate::catalog::ScanStatus::Running { .. }));
            if !running {
                return;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "the scan did not finish"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    #[tokio::test]
    async fn a_filesystem_change_triggers_a_scan_and_the_setting_turns_it_off() {
        let dir = crate::testing::TempDir::new();
        let root = dir.child("music");
        std::fs::create_dir_all(&root).unwrap();
        let db = crate::db::Database::open_in_memory().await.unwrap();
        let libraries = LibraryService::new(db.clone());
        let library = libraries.create("Music", &root, None).await.unwrap();
        let mut settings = crate::settings::Settings::default();
        settings.scan.interval_minutes = 0;
        settings.scan.watch_debounce_ms = 100;
        let settings = SettingsService::new(db.clone(), Metrics::new(), settings);
        let settings_handle = settings.clone();
        let metrics = Metrics::new();
        let scanner = Scanner::new(
            db.clone(),
            libraries.clone(),
            settings.clone(),
            metrics.clone(),
        );
        let watcher = WatcherService::new(libraries, scanner.clone(), settings, metrics);
        let mut watched_rx = watcher.subscribe_watched();
        watcher.start();
        wait_watched(&mut watched_rx, true).await;

        crate::testing::put(Path::new(&root), "a.flac", "silence.flac", &[]);
        wait_tracks(&db, 1).await;
        wait_scan_finished(&scanner, library).await;

        let mut off = (*settings_handle.current()).clone();
        off.scan.watch_debounce_ms = 0;
        settings_handle.replace(off);
        wait_watched(&mut watched_rx, false).await;
        crate::testing::put(Path::new(&root), "b.flac", "silence.flac", &[]);
        tokio::time::sleep(Duration::from_millis(300)).await;
        let tracks: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM tracks")
            .fetch_one(db.pool())
            .await
            .unwrap();
        assert_eq!(tracks, 1, "watching is off");

        let mut on = (*settings_handle.current()).clone();
        on.scan.watch_debounce_ms = 100;
        settings_handle.replace(on);
        wait_watched(&mut watched_rx, true).await;
        crate::testing::put(Path::new(&root), "c.flac", "silence.flac", &[]);
        wait_tracks(&db, 3).await;

        tokio::time::timeout(Duration::from_secs(30), watcher.shutdown())
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(30), scanner.shutdown())
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn a_library_created_after_start_is_watched() {
        let dir = crate::testing::TempDir::new();
        let root = dir.child("music");
        std::fs::create_dir_all(&root).unwrap();
        let db = crate::db::Database::open_in_memory().await.unwrap();
        let libraries = LibraryService::new(db.clone());
        let mut settings = crate::settings::Settings::default();
        settings.scan.interval_minutes = 0;
        settings.scan.watch_debounce_ms = 100;
        let settings = SettingsService::new(db.clone(), Metrics::new(), settings);
        let metrics = Metrics::new();
        let scanner = Scanner::new(
            db.clone(),
            libraries.clone(),
            settings.clone(),
            metrics.clone(),
        );
        let watcher = WatcherService::new(libraries.clone(), scanner.clone(), settings, metrics);
        let mut watched_rx = watcher.subscribe_watched();
        watcher.start();
        wait_watched(&mut watched_rx, false).await;

        libraries.create("Music", &root, None).await.unwrap();
        wait_watched(&mut watched_rx, true).await;
        crate::testing::put(Path::new(&root), "a.flac", "silence.flac", &[]);
        wait_tracks(&db, 1).await;

        tokio::time::timeout(Duration::from_secs(30), watcher.shutdown())
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(30), scanner.shutdown())
            .await
            .unwrap();
    }
}
