use std::collections::HashMap;
use std::io::SeekFrom;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, UNIX_EPOCH};

use axum::body::{Body, Bytes};
use tokio::fs::File;
use tokio::io::{AsyncReadExt as _, AsyncSeekExt as _, AsyncWriteExt as _};
use tokio::process::{Child, ChildStderr, ChildStdout, Command};
use tokio::sync::{Notify, watch};
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;
use tracing::Instrument as _;

use super::StreamingError;
use crate::config::StreamingConfig;
use crate::metrics::Metrics;
use crate::settings::{Settings, SettingsService};

const CHUNK_BYTES: usize = 64 * 1024;
/// Unfinished parts older than this cannot belong to a live transcode, so they are removed.
const STALE_PART: Duration = Duration::from_hours(1);
/// A local file should produce encoder headers almost immediately.
const FIRST_AUDIO: Duration = Duration::from_secs(30);
/// Encodes run at full speed and free their slot when they end, so a wait is short.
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
    Live(Live),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Progress {
    Running { written: u64 },
    Done { len: u64 },
    Failed { written: u64 },
}

impl Progress {
    const fn available(self) -> u64 {
        match self {
            Self::Running { written } | Self::Failed { written } => written,
            Self::Done { len } => len,
        }
    }
}

struct Encode {
    part: PathBuf,
    path: PathBuf,
    progress: watch::Sender<Progress>,
    cancel: CancellationToken,
}

pub struct Live {
    encode: Arc<Encode>,
    shutdown: CancellationToken,
    _listening: watch::Receiver<Progress>,
}

/// Bytes `start..=end` of a transcode; `total` is unknown until the encode ends.
pub struct Slice {
    pub start: u64,
    pub end: u64,
    pub total: Option<u64>,
    pub body: Body,
}

impl Live {
    pub fn stream(&self) -> Body {
        follow(Arc::clone(&self.encode), self.shutdown.clone(), 0, None)
    }

    /// Bytes `start..=end` once encoded; `None` when the finished audio ends before `start`.
    pub async fn slice(&self, start: u64, end: u64) -> Result<Option<Slice>, StreamingError> {
        let progress = self.wait(|progress| progress.available() > end).await?;
        let (end, total) = match progress {
            Progress::Done { len } if start >= len => return Ok(None),
            Progress::Done { len } => (end.min(len - 1), Some(len)),
            _ => (end, None),
        };
        let body = follow(
            Arc::clone(&self.encode),
            self.shutdown.clone(),
            start,
            Some(end + 1),
        );
        Ok(Some(Slice {
            start,
            end,
            total,
            body,
        }))
    }

    pub async fn finished(&self) -> Result<PathBuf, StreamingError> {
        self.wait(|_| false).await?;
        Ok(self.encode.path.clone())
    }

    async fn wait(&self, ready: impl Fn(Progress) -> bool) -> Result<Progress, StreamingError> {
        let mut progress = self.encode.progress.subscribe();
        loop {
            let now = *progress.borrow_and_update();
            match now {
                Progress::Failed { .. } => return Err(StreamingError::Ffmpeg(stopped())),
                Progress::Done { .. } => return Ok(now),
                Progress::Running { .. } if ready(now) => return Ok(now),
                Progress::Running { .. } => {}
            }
            tokio::select! {
                () = self.shutdown.cancelled() => return Err(StreamingError::Ffmpeg(stopped())),
                changed = progress.changed() => {
                    if changed.is_err() {
                        return Err(StreamingError::Ffmpeg(stopped()));
                    }
                }
            }
        }
    }
}

fn stopped() -> std::io::Error {
    std::io::Error::other("the transcode stopped before the end")
}

fn follow(encode: Arc<Encode>, shutdown: CancellationToken, from: u64, until: Option<u64>) -> Body {
    let reader = Reader {
        progress: encode.progress.subscribe(),
        encode,
        shutdown,
        file: None,
        position: from,
        until,
        ended: false,
    };
    Body::from_stream(futures_util::stream::unfold(
        reader,
        |mut reader| async move {
            let chunk = reader.next().await?;
            Some((chunk, reader))
        },
    ))
}

/// Reads what the encode has written so far and waits for more; a paused client holds only a file.
struct Reader {
    encode: Arc<Encode>,
    progress: watch::Receiver<Progress>,
    shutdown: CancellationToken,
    file: Option<File>,
    position: u64,
    until: Option<u64>,
    ended: bool,
}

impl Reader {
    async fn next(&mut self) -> Option<Result<Bytes, std::io::Error>> {
        if self.ended {
            return None;
        }
        let chunk = self.read().await;
        if !matches!(chunk, Some(Ok(_))) {
            self.ended = true;
        }
        chunk
    }

    async fn read(&mut self) -> Option<Result<Bytes, std::io::Error>> {
        loop {
            if self.until.is_some_and(|until| self.position >= until) {
                return None;
            }
            let progress = *self.progress.borrow_and_update();
            let available = self.until.map_or(progress.available(), |until| {
                until.min(progress.available())
            });
            if self.position < available {
                return Some(self.chunk(available).await);
            }
            match progress {
                Progress::Done { .. } => return None,
                Progress::Failed { .. } => return Some(Err(stopped())),
                Progress::Running { .. } => {}
            }
            tokio::select! {
                () = self.shutdown.cancelled() => return Some(Err(stopped())),
                changed = self.progress.changed() => {
                    if changed.is_err() {
                        return Some(Err(stopped()));
                    }
                }
            }
        }
    }

    async fn chunk(&mut self, available: u64) -> Result<Bytes, std::io::Error> {
        if self.file.is_none() {
            self.file = Some(self.open().await?);
        }
        let Some(file) = self.file.as_mut() else {
            return Err(stopped());
        };
        let want = usize::try_from(available - self.position)
            .unwrap_or(usize::MAX)
            .min(CHUNK_BYTES);
        let mut buffer = vec![0_u8; want];
        let read = file.read(&mut buffer).await?;
        if read == 0 {
            return Err(stopped());
        }
        buffer.truncate(read);
        self.position += read as u64;
        Ok(Bytes::from(buffer))
    }

    /// The part file, or the finished entry once the encode has renamed it.
    async fn open(&self) -> std::io::Result<File> {
        let mut file = match File::open(&self.encode.part).await {
            Ok(file) => file,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                File::open(&self.encode.path).await?
            }
            Err(err) => return Err(err),
        };
        file.seek(SeekFrom::Start(self.position)).await?;
        Ok(file)
    }
}

/// Admission for encodes, server-wide and per user, following the live settings.
#[derive(Debug)]
struct Gate {
    state: StdMutex<GateState>,
    changed: Notify,
}

#[derive(Debug, Default)]
struct GateState {
    limit: usize,
    per_user: usize,
    running: usize,
    by_user: HashMap<i64, usize>,
}

impl Gate {
    fn new(limit: usize, per_user: usize) -> Self {
        Self {
            state: StdMutex::new(GateState {
                limit,
                per_user,
                ..GateState::default()
            }),
            changed: Notify::new(),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, GateState> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn set_limits(&self, limit: usize, per_user: usize) {
        let mut state = self.lock();
        state.limit = limit;
        state.per_user = per_user;
        drop(state);
        self.changed.notify_waiters();
    }

    async fn acquire(self: &Arc<Self>, user: i64) -> Permit {
        loop {
            let notified = self.changed.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            {
                let mut state = self.lock();
                let mine = state.by_user.get(&user).copied().unwrap_or(0);
                if state.running < state.limit && mine < state.per_user {
                    state.running += 1;
                    state.by_user.insert(user, mine + 1);
                    return Permit {
                        gate: Arc::clone(self),
                        user,
                    };
                }
            }
            notified.await;
        }
    }
}

struct Permit {
    gate: Arc<Gate>,
    user: i64,
}

impl Drop for Permit {
    fn drop(&mut self) {
        let mut state = self.gate.lock();
        state.running = state.running.saturating_sub(1);
        if let Some(mine) = state.by_user.get_mut(&self.user) {
            *mine = mine.saturating_sub(1);
            if *mine == 0 {
                state.by_user.remove(&self.user);
            }
        }
        drop(state);
        self.gate.changed.notify_waiters();
    }
}

type Inflight = StdMutex<HashMap<String, Arc<Encode>>>;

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
            gate: Arc::new(Gate::new(
                current.streaming.max_concurrent_transcodes(),
                current.streaming.max_transcodes_per_user(),
            )),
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
                        gate.set_limits(
                            current.streaming.max_concurrent_transcodes(),
                            current.streaming.max_transcodes_per_user(),
                        );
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

    /// A cached transcode, the running encode for the same position, or a new one for `user_id`.
    #[tracing::instrument(
        name = "ffmpeg.transcode",
        skip(self, input),
        fields(profile = profile.id()),
        err(level = "info")
    )]
    pub async fn open(
        &self,
        user_id: i64,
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
        let (encode, listening) = match self.claim(&key, path) {
            Claimed::Joined(encode) => {
                self.metrics.transcode(profile.id(), "joined");
                let listening = encode.progress.subscribe();
                (encode, listening)
            }
            Claimed::Owned(claim, listening) => {
                let encode = Arc::clone(&claim.encode);
                if let Some(len) = cached_len(&encode.path).await {
                    encode.progress.send_replace(Progress::Done { len });
                    return Ok(self.cache_hit(profile, encode.path.clone()));
                }
                self.start(user_id, claim, input, profile, start_ms).await?;
                (encode, listening)
            }
        };
        self.first_audio(profile, encode, listening).await
    }

    #[cfg(test)]
    pub(crate) fn listeners_from(&self, start_ms: u32) -> Option<usize> {
        let suffix = format!("-{start_ms}");
        self.inflight
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .find(|(key, _)| key.ends_with(&suffix))
            .map(|(_, encode)| encode.progress.receiver_count())
    }

    fn claim(&self, key: &str, path: PathBuf) -> Claimed {
        let mut inflight = self
            .inflight
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(encode) = inflight.get(key) {
            return Claimed::Joined(Arc::clone(encode));
        }
        // The owner listens from the start, so the encode cannot stop before anyone attached.
        let (progress, listening) = watch::channel(Progress::Running { written: 0 });
        let encode = Arc::new(Encode {
            part: self
                .cache_dir
                .join(format!("{key}.{}.part", uuid::Uuid::new_v4())),
            path,
            progress,
            cancel: self.cancel.child_token(),
        });
        inflight.insert(key.to_owned(), Arc::clone(&encode));
        let claim = Claim {
            inflight: Arc::clone(&self.inflight),
            key: key.to_owned(),
            encode,
        };
        Claimed::Owned(claim, listening)
    }

    async fn start(
        &self,
        user_id: i64,
        claim: Claim,
        input: &Path,
        profile: Profile,
        start_ms: u64,
    ) -> Result<(), StreamingError> {
        let fail = |claim: Claim, err: std::io::Error| {
            claim
                .encode
                .progress
                .send_replace(Progress::Failed { written: 0 });
            StreamingError::Ffmpeg(err)
        };
        let Ok(permit) = tokio::time::timeout(SLOT_WAIT, self.gate.acquire(user_id)).await else {
            self.metrics.transcode(profile.id(), "busy");
            return Err(fail(
                claim,
                std::io::Error::other("no transcode slot became free in time"),
            ));
        };
        let writer = match create_cache_file(&self.cache_dir, &claim.encode.part).await {
            Ok(writer) => writer,
            Err(err) => return Err(fail(claim, err)),
        };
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
                let _ = tokio::fs::remove_file(&claim.encode.part).await;
                self.metrics.transcode(profile.id(), "failed");
                return Err(fail(claim, err));
            }
        };
        let Some(stdout) = child.stdout.take() else {
            return Err(fail(
                claim,
                std::io::Error::other("ffmpeg stdout is not piped"),
            ));
        };
        self.metrics.transcode(profile.id(), "started");
        let run = Run {
            child,
            stdout,
            writer,
            permit,
            claim,
            cache_dir: self.cache_dir.clone(),
            max_bytes: Some(self.cache_max.load(Ordering::Acquire)).filter(|max| *max > 0),
        };
        self.tasks
            .spawn(run.encode().instrument(tracing::Span::current()));
        Ok(())
    }

    async fn first_audio(
        &self,
        profile: Profile,
        encode: Arc<Encode>,
        mut progress: watch::Receiver<Progress>,
    ) -> Result<Transcode, StreamingError> {
        let audio = tokio::time::timeout(FIRST_AUDIO, async {
            loop {
                let now = *progress.borrow_and_update();
                match now {
                    Progress::Running { written } if written > 0 => return Some(now),
                    Progress::Done { .. } | Progress::Failed { .. } => return Some(now),
                    Progress::Running { .. } => {}
                }
                if progress.changed().await.is_err() {
                    return None;
                }
            }
        })
        .await;
        match audio {
            Ok(Some(Progress::Done { .. })) => Ok(self.cache_hit(profile, encode.path.clone())),
            Ok(Some(Progress::Running { .. })) => Ok(Transcode::Live(Live {
                encode,
                shutdown: self.cancel.clone(),
                _listening: progress,
            })),
            Ok(_) => {
                self.metrics.transcode(profile.id(), "failed");
                Err(StreamingError::Ffmpeg(std::io::Error::other(
                    "ffmpeg produced no audio",
                )))
            }
            Err(_) => {
                encode.cancel.cancel();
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

enum Claimed {
    Joined(Arc<Encode>),
    Owned(Claim, watch::Receiver<Progress>),
}

/// Released on drop, so a failed or abandoned encode cannot block its key.
struct Claim {
    inflight: Arc<Inflight>,
    key: String,
    encode: Arc<Encode>,
}

impl Claim {
    fn release(&self) {
        let mut inflight = self
            .inflight
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if inflight
            .get(&self.key)
            .is_some_and(|existing| Arc::ptr_eq(existing, &self.encode))
        {
            inflight.remove(&self.key);
        }
    }
}

impl Drop for Claim {
    fn drop(&mut self) {
        self.release();
        // An owner dropped before its encode ends must not leave followers waiting forever.
        self.encode
            .progress
            .send_if_modified(|progress| match *progress {
                Progress::Running { written } => {
                    *progress = Progress::Failed { written };
                    true
                }
                _ => false,
            });
    }
}

/// The encoder side: copies `FFmpeg` output into the cache at full speed while anyone listens.
struct Run {
    child: Child,
    stdout: ChildStdout,
    writer: File,
    permit: Permit,
    claim: Claim,
    cache_dir: PathBuf,
    max_bytes: Option<u64>,
}

impl Run {
    async fn encode(mut self) {
        let encode = Arc::clone(&self.claim.encode);
        let stderr = self
            .child
            .stderr
            .take()
            .map(|stderr| tokio::spawn(read_stderr(stderr)));
        let (completed, written) = copy(&mut self.stdout, &mut self.writer, &encode).await;
        if !completed {
            // Requests arriving while ffmpeg winds down start afresh instead of joining a dead encode.
            self.claim.release();
            let _ = self.child.start_kill();
        }
        let status = if let Ok(status) = tokio::time::timeout(EXIT_WAIT, self.child.wait()).await {
            status
        } else {
            let _ = self.child.start_kill();
            self.child.wait().await
        };
        if let Some(task) = stderr
            && let Ok(text) = task.await
            && !text.trim().is_empty()
        {
            tracing::warn!(status = ?status, stderr = text.trim(), "ffmpeg exited with errors");
        }
        let ok = completed
            && written > 0
            && status.as_ref().is_ok_and(std::process::ExitStatus::success);
        let stored = ok && store(&encode.part, &encode.path).await;
        if !stored {
            let _ = tokio::fs::remove_file(&encode.part).await;
        }
        // New requests now hit the cache or start afresh instead of joining a finished encode.
        self.claim.release();
        encode.progress.send_replace(if stored {
            Progress::Done { len: written }
        } else {
            Progress::Failed { written }
        });
        drop(self.permit);
        drop(self.claim);
        if stored
            && let Some(max_bytes) = self.max_bytes
            && let Err(err) = trim_cache(&self.cache_dir, Some(max_bytes)).await
        {
            tracing::warn!(error = %err, "cannot trim the transcode cache");
        }
    }
}

/// Returns whether `FFmpeg` closed its output on its own, and how many bytes reached the cache.
async fn copy(stdout: &mut ChildStdout, writer: &mut File, encode: &Encode) -> (bool, u64) {
    let mut buffer = vec![0_u8; CHUNK_BYTES];
    let mut written = 0_u64;
    loop {
        let read = tokio::select! {
            () = encode.cancel.cancelled() => return (false, written),
            // Every listener left (a seek, a skip): stop rather than encode to the end.
            () = encode.progress.closed() => return (false, written),
            read = stdout.read(&mut buffer) => read,
        };
        let n = match read {
            Ok(0) => return (true, written),
            Ok(n) => n,
            Err(_) => return (false, written),
        };
        // Readers open the file separately, so each chunk must reach the OS before it is announced.
        if let Err(err) = async {
            writer.write_all(&buffer[..n]).await?;
            writer.flush().await
        }
        .await
        {
            tracing::warn!(error = %err, "cannot write the transcode cache");
            return (false, written);
        }
        written += n as u64;
        encode.progress.send_replace(Progress::Running { written });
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

async fn cached_len(path: &Path) -> Option<u64> {
    tokio::fs::metadata(path)
        .await
        .ok()
        .filter(|meta| meta.is_file() && meta.len() > 0)
        .map(|meta| meta.len())
}

async fn is_cached(path: &Path) -> bool {
    cached_len(path).await.is_some()
}

async fn create_cache_file(dir: &Path, path: &Path) -> std::io::Result<File> {
    tokio::fs::create_dir_all(dir).await?;
    File::create(path).await
}

async fn store(partial: &Path, path: &Path) -> bool {
    match tokio::fs::rename(partial, path).await {
        Ok(()) => true,
        Err(err) => {
            tracing::warn!(error = %err, "cannot store the transcode cache");
            false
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

    fn encode(name: &str) -> Arc<Encode> {
        Arc::new(Encode {
            part: PathBuf::from(format!("{name}.part")),
            path: PathBuf::from(name),
            progress: watch::Sender::new(Progress::Running { written: 0 }),
            cancel: CancellationToken::new(),
        })
    }

    #[test]
    fn a_claim_frees_only_its_own_key() {
        let inflight: Arc<Inflight> = Arc::new(StdMutex::new(HashMap::new()));
        let mine = encode("k");
        inflight
            .lock()
            .unwrap()
            .insert("k".to_owned(), Arc::clone(&mine));
        let claim = Claim {
            inflight: Arc::clone(&inflight),
            key: "k".to_owned(),
            encode: mine,
        };
        drop(claim);
        assert!(
            inflight.lock().unwrap().is_empty(),
            "the next request starts a new encode"
        );

        let newer = encode("k");
        inflight
            .lock()
            .unwrap()
            .insert("k".to_owned(), Arc::clone(&newer));
        drop(Claim {
            inflight: Arc::clone(&inflight),
            key: "k".to_owned(),
            encode: encode("k"),
        });
        assert!(
            inflight.lock().unwrap().contains_key("k"),
            "a stale claim leaves a newer encode alone"
        );
    }

    async fn blocked(gate: &Arc<Gate>, user: i64) -> bool {
        tokio::time::timeout(Duration::from_millis(50), gate.acquire(user))
            .await
            .is_err()
    }

    #[tokio::test]
    async fn the_gate_limits_encodes_server_wide_and_per_user() {
        let gate = Arc::new(Gate::new(2, 1));
        let alice = gate.acquire(1).await;
        assert!(blocked(&gate, 1).await, "alice already runs her one encode");
        let bob = gate.acquire(2).await;
        assert!(blocked(&gate, 3).await, "the server runs its two");

        gate.set_limits(3, 1);
        let carol = gate.acquire(3).await;
        drop(alice);
        let again = gate.acquire(1).await;
        assert!(blocked(&gate, 4).await, "three running against limit 3");

        gate.set_limits(1, 1);
        drop(bob);
        drop(carol);
        assert!(
            blocked(&gate, 2).await,
            "one still runs against the lowered limit"
        );
        drop(again);
        let _ = gate.acquire(2).await;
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
