use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, UNIX_EPOCH};

use axum::body::{Body, Bytes};
use tokio::fs::File;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::process::{ChildStderr, ChildStdout, Command};
use tokio::sync::{Notify, mpsc, oneshot, watch};
use tokio_stream::wrappers::ReceiverStream;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;
use tracing::Instrument as _;

use super::StreamingError;
use crate::config::StreamingConfig;
use crate::metrics::Metrics;
use crate::settings::{Settings, SettingsService};

const CHUNK_BYTES: usize = 16 * 1024;
const CHANNEL_CHUNKS: usize = 8;
/// Unfinished parts older than this cannot belong to a live transcode, so they are removed.
const STALE_PART: Duration = Duration::from_hours(1);
/// A local file should produce encoder headers almost immediately.
const FIRST_AUDIO: Duration = Duration::from_secs(30);
/// After this long waiting for one encode, a second request starts its own.
const FOLLOW_WAIT: Duration = Duration::from_secs(30);
/// Paused live streams keep their slot, so waiting for one is bounded.
const SLOT_WAIT: Duration = Duration::from_secs(15);
const FFMPEG_PROBE: Duration = Duration::from_secs(5);
/// ffmpeg closes its output before it finishes cleaning up.
const EXIT_WAIT: Duration = Duration::from_secs(5);

pub const PROFILES: [Profile; 2] = [Profile::Opus128, Profile::Aac256];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Profile {
    Opus128,
    Aac256,
}

impl Profile {
    #[must_use]
    pub fn from_id(id: &str) -> Option<Self> {
        PROFILES.into_iter().find(|profile| profile.id() == id)
    }

    #[must_use]
    pub const fn id(self) -> &'static str {
        match self {
            Self::Opus128 => "opus-128",
            Self::Aac256 => "aac-256",
        }
    }

    #[must_use]
    pub const fn codec(self) -> &'static str {
        match self {
            Self::Opus128 => "opus",
            Self::Aac256 => "aac",
        }
    }

    #[must_use]
    pub const fn container(self) -> &'static str {
        match self {
            Self::Opus128 => "ogg",
            Self::Aac256 => "adts",
        }
    }

    #[must_use]
    pub const fn bitrate_kbps(self) -> u32 {
        match self {
            Self::Opus128 => 128,
            Self::Aac256 => 256,
        }
    }

    #[must_use]
    pub const fn content_type(self) -> &'static str {
        match self {
            Self::Opus128 => "audio/ogg; codecs=opus",
            Self::Aac256 => "audio/aac",
        }
    }

    const fn encoder_args(self) -> [&'static str; 6] {
        match self {
            Self::Opus128 => ["-c:a", "libopus", "-b:a", "128k", "-f", "ogg"],
            Self::Aac256 => ["-c:a", "aac", "-b:a", "256k", "-f", "adts"],
        }
    }
}

/// A finished cache entry, or audio still being encoded.
pub enum Transcode {
    Cached(PathBuf),
    Live(Body),
}

/// Admission control that follows the live setting instead of a fixed permit count.
#[derive(Debug)]
struct Gate {
    running: AtomicUsize,
    limit: AtomicUsize,
    changed: Notify,
}

impl Gate {
    fn new(limit: usize) -> Self {
        Self {
            running: AtomicUsize::new(0),
            limit: AtomicUsize::new(limit),
            changed: Notify::new(),
        }
    }

    fn set_limit(&self, limit: usize) {
        if self.limit.swap(limit, Ordering::AcqRel) != limit {
            self.changed.notify_waiters();
        }
    }

    async fn acquire(self: &Arc<Self>) -> Permit {
        loop {
            let notified = self.changed.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            let mut running = self.running.load(Ordering::Acquire);
            loop {
                if running >= self.limit.load(Ordering::Acquire) {
                    break;
                }
                match self.running.compare_exchange_weak(
                    running,
                    running + 1,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                ) {
                    Ok(_) => {
                        return Permit {
                            gate: Arc::clone(self),
                        };
                    }
                    Err(actual) => running = actual,
                }
            }
            notified.await;
        }
    }
}

struct Permit {
    gate: Arc<Gate>,
}

impl Drop for Permit {
    fn drop(&mut self) {
        self.gate.running.fetch_sub(1, Ordering::AcqRel);
        self.gate.changed.notify_waiters();
    }
}

type Inflight = StdMutex<HashMap<String, Arc<Notify>>>;

#[derive(Clone)]
pub struct Transcoder {
    ffmpeg: PathBuf,
    cache_dir: PathBuf,
    gate: Arc<Gate>,
    cache_max: Arc<AtomicU64>,
    inflight: Arc<Inflight>,
    cancel: CancellationToken,
    tasks: TaskTracker,
    metrics: Metrics,
}

impl std::fmt::Debug for Transcoder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Transcoder").finish_non_exhaustive()
    }
}

impl Transcoder {
    #[must_use]
    pub fn new(
        config: &StreamingConfig,
        cache_dir: PathBuf,
        settings: &SettingsService,
        metrics: Metrics,
    ) -> Self {
        let current = settings.current();
        let transcoder = Self {
            ffmpeg: config.ffmpeg_path.clone(),
            cache_dir,
            gate: Arc::new(Gate::new(current.streaming.max_concurrent_transcodes())),
            cache_max: Arc::new(AtomicU64::new(
                current.storage.transcode_cache_max_bytes().unwrap_or(0),
            )),
            inflight: Arc::new(StdMutex::new(HashMap::new())),
            cancel: CancellationToken::new(),
            tasks: TaskTracker::new(),
            metrics,
        };
        transcoder.watch(settings.subscribe());
        transcoder
    }

    fn watch(&self, mut settings: watch::Receiver<Arc<Settings>>) {
        let gate = Arc::clone(&self.gate);
        let cache_max = Arc::clone(&self.cache_max);
        let cancel = self.cancel.clone();
        self.tasks.spawn(async move {
            loop {
                tokio::select! {
                    () = cancel.cancelled() => break,
                    changed = settings.changed() => {
                        if changed.is_err() {
                            break;
                        }
                        let current = settings.borrow_and_update().clone();
                        gate.set_limit(current.streaming.max_concurrent_transcodes());
                        cache_max.store(
                            current.storage.transcode_cache_max_bytes().unwrap_or(0),
                            Ordering::Release,
                        );
                    }
                }
            }
        });
    }

    pub async fn available(&self) -> bool {
        let probe = Command::new(&self.ffmpeg)
            .arg("-version")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        matches!(
            tokio::time::timeout(FFMPEG_PROBE, probe).await,
            Ok(Ok(status)) if status.success()
        )
    }

    #[allow(
        clippy::too_many_lines,
        reason = "one transcode lifecycle: claim, admit, spawn and wait for first audio"
    )]
    #[tracing::instrument(
        name = "ffmpeg.transcode",
        skip(self, input),
        fields(profile = profile.id()),
        err(level = "info")
    )]
    pub async fn open(
        &self,
        track_id: i64,
        input: &Path,
        profile: Profile,
        start_ms: u64,
    ) -> Result<Transcode, StreamingError> {
        let version = file_version(input).await?;
        let key = cache_key(track_id, &version, profile, start_ms);
        let path = self.cache_dir.join(&key);
        if is_cached(&path).await {
            return Ok(self.cache_hit(profile, path));
        }

        let mut owned = None;
        loop {
            if is_cached(&path).await {
                return Ok(self.cache_hit(profile, path));
            }
            let (notify, is_owner) = join(&self.inflight, &key);
            if is_owner {
                owned = Some(Claim {
                    inflight: Arc::clone(&self.inflight),
                    key: key.clone(),
                    notify,
                });
                break;
            }
            let notified = notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if is_cached(&path).await {
                return Ok(self.cache_hit(profile, path));
            }
            if tokio::time::timeout(FOLLOW_WAIT, notified).await.is_err() {
                leave(&self.inflight, &key, &notify);
                if is_cached(&path).await {
                    return Ok(self.cache_hit(profile, path));
                }
                break;
            }
        }
        if owned.is_some() && is_cached(&path).await {
            return Ok(self.cache_hit(profile, path));
        }

        let Ok(permit) = tokio::time::timeout(SLOT_WAIT, self.gate.acquire()).await else {
            self.metrics.transcode(profile.id(), "busy");
            return Err(StreamingError::Ffmpeg(std::io::Error::other(
                "no transcode slot became free in time",
            )));
        };
        if owned.is_some() && is_cached(&path).await {
            return Ok(self.cache_hit(profile, path));
        }

        let mut command = Command::new(&self.ffmpeg);
        command
            .arg("-nostdin")
            .arg("-loglevel")
            .arg("error")
            .arg("-vn");
        if start_ms > 0 {
            command.arg("-ss").arg(seek(start_ms));
        }
        command
            .arg("-i")
            .arg(input)
            .args(profile.encoder_args())
            .arg("pipe:1")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        let mut child = match command.spawn() {
            Ok(child) => child,
            Err(err) => {
                self.metrics.transcode(profile.id(), "failed");
                return Err(StreamingError::Ffmpeg(err));
            }
        };
        self.metrics.transcode(profile.id(), "started");
        let Some(stdout) = child.stdout.take() else {
            return Err(StreamingError::Ffmpeg(std::io::Error::other(
                "ffmpeg stdout is not piped",
            )));
        };
        let stderr = child.stderr.take();
        let partial = self
            .cache_dir
            .join(format!("{key}.{}.part", uuid::Uuid::new_v4()));
        let writer = create_cache_file(&self.cache_dir, &partial).await;
        let max_bytes = self.cache_max.load(Ordering::Acquire);
        let max_bytes = (max_bytes > 0).then_some(max_bytes);
        let (tx, rx) = mpsc::channel(CHANNEL_CHUNKS);
        let (started_tx, started_rx) = oneshot::channel();
        let cancel = self.cancel.child_token();
        let task_cancel = cancel.clone();
        let span = tracing::Span::current();
        let cache_dir = self.cache_dir.clone();
        self.tasks.spawn(
            async move {
                let permit = permit;
                let stderr_text = stderr.map(|stderr| tokio::spawn(read_stderr(stderr)));
                let mut writer = writer;
                let mut started = Some(started_tx);
                let completed = stream_stdout(
                    stdout,
                    &tx,
                    &task_cancel,
                    &mut writer,
                    &mut started,
                )
                .await;
                if !completed {
                    let _ = child.start_kill();
                }
                let status = if let Ok(status) = tokio::time::timeout(EXIT_WAIT, child.wait()).await {
                    status
                } else {
                    let _ = child.start_kill();
                    child.wait().await
                };
                let ok = completed && status.as_ref().is_ok_and(std::process::ExitStatus::success);
                if let Some(started) = started.take() {
                    let _ = started.send(false);
                }
                if let Some(task) = stderr_text
                    && let Ok(text) = task.await
                    && !text.trim().is_empty()
                {
                    tracing::warn!(status = ?status, stderr = text.trim(), "ffmpeg exited with errors");
                }
                let stored = store(&partial, &path, ok, writer).await;
                drop(permit);
                drop(owned);
                if stored
                    && let Some(max_bytes) = max_bytes
                    && let Err(err) = trim_cache(&cache_dir, Some(max_bytes)).await
                {
                    tracing::warn!(error = %err, "cannot trim the transcode cache");
                }
                if completed && !ok {
                    let broken = std::io::Error::other("ffmpeg stopped before the end");
                    tokio::select! {
                        () = task_cancel.cancelled() => {}
                        _ = tx.send(Err(broken)) => {}
                    }
                }
                drop(tx);
            }
            .instrument(span),
        );

        match tokio::time::timeout(FIRST_AUDIO, started_rx).await {
            Ok(Ok(true)) => Ok(Transcode::Live(Body::from_stream(ReceiverStream::new(rx)))),
            Ok(_) => {
                self.metrics.transcode(profile.id(), "failed");
                Err(StreamingError::Ffmpeg(std::io::Error::other(
                    "ffmpeg produced no audio",
                )))
            }
            Err(_) => {
                cancel.cancel();
                self.metrics.transcode(profile.id(), "failed");
                Err(StreamingError::Ffmpeg(std::io::Error::other(
                    "ffmpeg produced no audio in time",
                )))
            }
        }
    }

    fn cache_hit(&self, profile: Profile, path: PathBuf) -> Transcode {
        self.metrics.transcode(profile.id(), "cache_hit");
        Transcode::Cached(path)
    }

    pub async fn trim_cache(&self, max_bytes: Option<u64>) -> std::io::Result<u64> {
        trim_cache(&self.cache_dir, max_bytes).await
    }

    pub async fn shutdown(&self) {
        self.cancel.cancel();
        self.tasks.close();
        self.tasks.wait().await;
    }
}

fn join(inflight: &Inflight, key: &str) -> (Arc<Notify>, bool) {
    let mut inflight = inflight
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(notify) = inflight.get(key) {
        (Arc::clone(notify), false)
    } else {
        let notify = Arc::new(Notify::new());
        inflight.insert(key.to_owned(), Arc::clone(&notify));
        (notify, true)
    }
}

fn leave(inflight: &Inflight, key: &str, notify: &Arc<Notify>) {
    let mut inflight = inflight
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if inflight
        .get(key)
        .is_some_and(|existing| Arc::ptr_eq(existing, notify))
    {
        inflight.remove(key);
    }
    drop(inflight);
    notify.notify_waiters();
}

/// Released on drop, so an abandoned request cannot block its key.
struct Claim {
    inflight: Arc<Inflight>,
    key: String,
    notify: Arc<Notify>,
}

impl Drop for Claim {
    fn drop(&mut self) {
        leave(&self.inflight, &self.key, &self.notify);
    }
}

fn cache_key(track_id: i64, version: &str, profile: Profile, start_ms: u64) -> String {
    format!("{track_id}-{version}-{}-{start_ms}", profile.id())
}

/// Includes size and nanoseconds, so a replacement in the same second still invalidates.
async fn file_version(path: &Path) -> Result<String, StreamingError> {
    let meta = tokio::fs::metadata(path).await?;
    let modified = meta.modified()?;
    let nanos = modified
        .duration_since(UNIX_EPOCH)
        .map_or(0, |age| age.as_nanos());
    Ok(format!("{nanos}-{}", meta.len()))
}

async fn is_cached(path: &Path) -> bool {
    tokio::fs::metadata(path)
        .await
        .is_ok_and(|meta| meta.is_file() && meta.len() > 0)
}

async fn create_cache_file(dir: &Path, path: &Path) -> Option<File> {
    if let Err(err) = tokio::fs::create_dir_all(dir).await {
        tracing::warn!(error = %err, "cannot create the transcode cache");
        return None;
    }
    match File::create(path).await {
        Ok(file) => Some(file),
        Err(err) => {
            tracing::warn!(error = %err, "cannot write the transcode cache");
            None
        }
    }
}

async fn store(partial: &Path, path: &Path, completed: bool, writer: Option<File>) -> bool {
    let mut stored = completed && writer.is_some();
    if let Some(mut writer) = writer
        && writer.flush().await.is_err()
    {
        stored = false;
    }
    if stored {
        match tokio::fs::rename(partial, path).await {
            Ok(()) => return true,
            Err(err) => tracing::warn!(error = %err, "cannot store the transcode cache"),
        }
    }
    let _ = tokio::fs::remove_file(partial).await;
    false
}

async fn stream_stdout(
    mut stdout: ChildStdout,
    tx: &mpsc::Sender<Result<Bytes, std::io::Error>>,
    cancel: &CancellationToken,
    writer: &mut Option<File>,
    started: &mut Option<oneshot::Sender<bool>>,
) -> bool {
    let mut buffer = vec![0_u8; CHUNK_BYTES];
    loop {
        let read = tokio::select! {
            () = cancel.cancelled() => return false,
            read = stdout.read(&mut buffer) => read,
        };
        let n = match read {
            Ok(0) => return true,
            Ok(n) => n,
            Err(err) => {
                let _ = tx.send(Err(err)).await;
                return false;
            }
        };
        if let Some(file) = writer.as_mut()
            && let Err(err) = file.write_all(&buffer[..n]).await
        {
            tracing::warn!(error = %err, "cannot write the transcode cache");
            *writer = None;
        }
        let sent = tokio::select! {
            () = cancel.cancelled() => return false,
            sent = tx.send(Ok(Bytes::copy_from_slice(&buffer[..n]))) => sent,
        };
        if sent.is_err() {
            return false;
        }
        if let Some(started) = started.take() {
            let _ = started.send(true);
        }
    }
}

async fn read_stderr(mut stderr: ChildStderr) -> String {
    let mut text = String::new();
    let _ = stderr.read_to_string(&mut text).await;
    text
}

fn seek(start_ms: u64) -> String {
    format!("{}.{:03}", start_ms / 1000, start_ms % 1000)
}

/// Oldest entries go first; unfinished parts only once they cannot belong to a live transcode.
pub async fn trim_cache(dir: &Path, max_bytes: Option<u64>) -> std::io::Result<u64> {
    let mut entries = match tokio::fs::read_dir(dir).await {
        Ok(entries) => entries,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(0),
        Err(err) => return Err(err),
    };
    let mut removed = 0;
    let mut finished = Vec::new();
    while let Some(entry) = entries.next_entry().await? {
        let meta = match entry.metadata().await {
            Ok(meta) => meta,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
            Err(err) => return Err(err),
        };
        if !meta.is_file() {
            continue;
        }
        let path = entry.path();
        let modified = meta.modified().unwrap_or(UNIX_EPOCH);
        if path
            .extension()
            .is_some_and(|extension| extension == "part")
        {
            if modified.elapsed().unwrap_or_default() > STALE_PART
                && tokio::fs::remove_file(&path).await.is_ok()
            {
                removed += 1;
            }
            continue;
        }
        finished.push((modified, meta.len(), path));
    }
    let Some(max_bytes) = max_bytes else {
        return Ok(removed);
    };
    let mut total: u64 = finished.iter().map(|(_, len, _)| len).sum();
    finished.sort_by_key(|(modified, _, _)| *modified);
    for (_, len, path) in finished {
        if total <= max_bytes {
            break;
        }
        if tokio::fs::remove_file(&path).await.is_ok() {
            total = total.saturating_sub(len);
            removed += 1;
        }
    }
    Ok(removed)
}

#[cfg(test)]
mod tests {
    use std::fs::FileTimes;
    use std::time::SystemTime;

    use super::*;
    use crate::testing::TempDir;

    #[test]
    fn profiles_round_trip_and_seek_is_millisecond_exact() {
        for profile in PROFILES {
            assert_eq!(Profile::from_id(profile.id()), Some(profile));
        }
        assert_eq!(Profile::from_id("mp3"), None);
        assert_eq!(seek(0), "0.000");
        assert_eq!(seek(1), "0.001");
        assert_eq!(seek(142_500), "142.500");
    }

    #[test]
    fn an_abandoned_claim_frees_its_key() {
        let inflight = Arc::new(StdMutex::new(HashMap::new()));
        let (notify, is_owner) = join(&inflight, "k");
        assert!(is_owner);
        let claim = Claim {
            inflight: Arc::clone(&inflight),
            key: "k".to_owned(),
            notify,
        };
        assert!(!join(&inflight, "k").1, "a second request follows");
        drop(claim);
        assert!(
            join(&inflight, "k").1,
            "the next request owns the key again"
        );
    }

    #[tokio::test]
    async fn the_gate_never_lets_more_than_the_current_limit_run() {
        let gate = Arc::new(Gate::new(2));
        let first = gate.acquire().await;
        let second = gate.acquire().await;
        assert!(
            tokio::time::timeout(Duration::from_millis(50), gate.acquire())
                .await
                .is_err(),
            "limit 2 is full"
        );
        gate.set_limit(1);
        drop(first);
        assert!(
            tokio::time::timeout(Duration::from_millis(50), gate.acquire())
                .await
                .is_err(),
            "one still runs against limit 1"
        );
        drop(second);
        let third = gate.acquire().await;
        assert!(
            tokio::time::timeout(Duration::from_millis(50), gate.acquire())
                .await
                .is_err(),
            "limit 1 is full"
        );
        drop(third);
        gate.set_limit(2);
        let _ = gate.acquire().await;
        let _ = gate.acquire().await;
    }

    #[tokio::test]
    async fn file_version_changes_with_size_even_without_a_new_mtime() {
        let dir = TempDir::new();
        let file = dir.join("track.flac");
        std::fs::write(&file, b"a").unwrap();
        let before = file_version(Path::new(&file)).await.unwrap();
        std::fs::write(&file, b"ab").unwrap();
        let after = file_version(Path::new(&file)).await.unwrap();
        assert_ne!(before, after);
    }

    #[tokio::test]
    async fn trim_removes_oldest_entries_and_stale_parts_only() {
        let dir = TempDir::new();
        let path = dir.path();
        let now = SystemTime::now();
        let write = |name: &str, age: Duration| {
            let file = dir.join(name);
            std::fs::write(&file, [b'x'; 6]).unwrap();
            let times = FileTimes::new().set_modified(now - age);
            std::fs::File::options()
                .write(true)
                .open(&file)
                .unwrap()
                .set_times(times)
                .unwrap();
        };
        write("old", Duration::from_hours(3));
        write("middle", Duration::from_hours(2));
        write("new", Duration::from_hours(1));
        write("stale.part", Duration::from_hours(3));
        write("live.part", Duration::from_mins(1));

        let removed = trim_cache(Path::new(path), Some(8)).await.unwrap();
        assert_eq!(removed, 3, "two finished entries and the stale part");
        assert!(!dir.join("old").exists());
        assert!(!dir.join("middle").exists());
        assert!(dir.join("new").exists());
        assert!(!dir.join("stale.part").exists());
        assert!(dir.join("live.part").exists());

        assert_eq!(trim_cache(Path::new(path), None).await.unwrap(), 0);
        assert_eq!(
            trim_cache(Path::new(path), Some(0)).await.unwrap(),
            1,
            "all finished entries go above zero"
        );
    }
}
