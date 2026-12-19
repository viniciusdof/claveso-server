use std::num::{NonZeroU32, NonZeroUsize};
use std::sync::Arc;
use std::time::Duration;

use serde::de::DeserializeOwned;
use serde_json::Value;
use sqlx_otel::QueryAnnotateExt as _;
use thiserror::Error;
use tokio::sync::{Mutex, watch};

use crate::auth::WebSignInLimits;
use crate::db::{ClockMovedBack, Database, now_ms};
use crate::metrics::Metrics;
use crate::streaming::profile::{Profile, validate_profiles};

pub(crate) const PROFILES_KEY: &str = "streaming.profiles";

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Settings {
    pub auth: AuthSettings,
    pub tags: TagRules,
    pub connect: ConnectSettings,
    pub scan: ScanSettings,
    pub storage: StorageSettings,
    pub streaming: StreamingSettings,
    pub history: HistorySettings,
    pub listens: ListensSettings,
    pub lyrics: LyricsSettings,
    pub analysis: AnalysisSettings,
    pub backup: BackupSettings,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackupSettings {
    /// 0 turns scheduled backups off.
    pub interval_hours: u32,
    pub keep: u32,
}

impl Default for BackupSettings {
    fn default() -> Self {
        Self {
            interval_hours: 24,
            keep: 7,
        }
    }
}

impl BackupSettings {
    #[must_use]
    pub fn interval(&self) -> Option<Duration> {
        (self.interval_hours > 0).then(|| Duration::from_hours(u64::from(self.interval_hours)))
    }
}

/// Remote lyrics cache behaviour.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LyricsSettings {
    /// How long a miss is kept before the track is tried again; 0 keeps misses forever.
    pub miss_ttl_days: u32,
}

impl Default for LyricsSettings {
    fn default() -> Self {
        Self { miss_ttl_days: 7 }
    }
}

impl LyricsSettings {
    #[must_use]
    pub fn miss_cutoff(&self, now_ms: i64) -> i64 {
        if self.miss_ttl_days == 0 {
            i64::MIN
        } else {
            now_ms.saturating_sub(i64::from(self.miss_ttl_days) * 86_400_000)
        }
    }
}

/// The server default for when a play counts as a listen.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListensSettings {
    /// Tracks shorter than this never count.
    pub min_track_ms: u32,
    /// Share of the track that must be heard, in percent.
    pub percent: u32,
    /// Cap on the share above, in milliseconds; 0 means no cap.
    pub max_ms: u32,
}

impl Default for ListensSettings {
    fn default() -> Self {
        Self {
            min_track_ms: 30_000,
            percent: 50,
            max_ms: 240_000,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AnalysisSettings {
    /// Simultaneous `FFmpeg` analyses; 0 turns analysis off.
    pub workers: u32,
}

impl Default for AnalysisSettings {
    fn default() -> Self {
        Self { workers: 1 }
    }
}

impl AnalysisSettings {
    #[must_use]
    pub fn workers(&self) -> usize {
        usize::try_from(self.workers).unwrap_or(usize::MAX)
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HistorySettings {
    /// 0 keeps listening history forever.
    pub retention_days: u32,
}

impl HistorySettings {
    #[must_use]
    pub fn retention(&self) -> Option<Duration> {
        (self.retention_days > 0).then(|| Duration::from_hours(u64::from(self.retention_days) * 24))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StorageSettings {
    /// 0 lets the cover cache grow without limit.
    pub cover_cache_max_mb: u32,
    /// 0 lets the transcode cache grow without limit.
    pub transcode_cache_max_mb: u32,
}

impl Default for StorageSettings {
    fn default() -> Self {
        Self {
            cover_cache_max_mb: 1024,
            transcode_cache_max_mb: 1024,
        }
    }
}

impl StorageSettings {
    #[must_use]
    pub fn cover_cache_max_bytes(&self) -> Option<u64> {
        (self.cover_cache_max_mb > 0).then(|| u64::from(self.cover_cache_max_mb) * 1024 * 1024)
    }

    #[must_use]
    pub fn transcode_cache_max_bytes(&self) -> Option<u64> {
        (self.transcode_cache_max_mb > 0)
            .then(|| u64::from(self.transcode_cache_max_mb) * 1024 * 1024)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScanSettings {
    /// Minutes between scans of every library, starting at boot; 0 turns them off.
    pub interval_minutes: u32,
    pub missing_track_days: u32,
    pub max_missing_percent: u32,
    /// Delay before a filesystem change triggers a scan; 0 turns watching off.
    pub watch_debounce_ms: u32,
}

impl Default for ScanSettings {
    fn default() -> Self {
        Self {
            interval_minutes: 60,
            missing_track_days: 0,
            max_missing_percent: 50,
            watch_debounce_ms: 0,
        }
    }
}

impl ScanSettings {
    #[must_use]
    pub fn interval(&self) -> Option<Duration> {
        (self.interval_minutes > 0).then(|| Duration::from_mins(u64::from(self.interval_minutes)))
    }

    #[must_use]
    pub fn watch_delay(&self) -> Option<Duration> {
        (self.watch_debounce_ms > 0)
            .then(|| Duration::from_millis(u64::from(self.watch_debounce_ms)))
    }

    #[must_use]
    pub fn missing_guard(&self) -> Option<u32> {
        (self.max_missing_percent < 100).then_some(self.max_missing_percent)
    }

    #[must_use]
    pub fn purge_cutoff(&self, now_ms: i64) -> Option<i64> {
        (self.missing_track_days > 0)
            .then(|| now_ms.saturating_sub(i64::from(self.missing_track_days) * 86_400_000))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConnectSettings {
    /// How long a disconnected device stays in its session before it is dropped.
    pub presence_grace_secs: u32,
}

impl Default for ConnectSettings {
    fn default() -> Self {
        Self {
            presence_grace_secs: 30,
        }
    }
}

impl ConnectSettings {
    #[must_use]
    pub fn presence_grace(&self) -> Duration {
        Duration::from_secs(u64::from(self.presence_grace_secs))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StreamingSettings {
    /// Simultaneous `FFmpeg` encodes; listeners of a running or finished encode take no slot.
    pub max_concurrent_transcodes: NonZeroU32,
    pub max_transcodes_per_user: NonZeroU32,
    pub profiles: Vec<Profile>,
}

impl Default for StreamingSettings {
    fn default() -> Self {
        let cpus = std::thread::available_parallelism().map_or(1, NonZeroUsize::get);
        Self {
            max_concurrent_transcodes: NonZeroU32::new(u32::try_from(cpus).unwrap_or(u32::MAX))
                .unwrap_or(NonZeroU32::MIN),
            max_transcodes_per_user: NonZeroU32::new(2).unwrap_or(NonZeroU32::MIN),
            profiles: Profile::defaults(),
        }
    }
}

impl StreamingSettings {
    #[must_use]
    pub fn max_concurrent_transcodes(&self) -> usize {
        usize::try_from(self.max_concurrent_transcodes.get()).unwrap_or(usize::MAX)
    }

    #[must_use]
    pub fn max_transcodes_per_user(&self) -> usize {
        usize::try_from(self.max_transcodes_per_user.get()).unwrap_or(usize::MAX)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TagRules {
    /// Only split single-valued artist tags; multi-valued `ARTISTS` are taken as they are.
    pub artist_separators: Vec<String>,
    pub role_separators: Vec<String>,
    pub genre_separators: Vec<String>,
    pub split_exceptions: Vec<String>,
}

impl Default for TagRules {
    fn default() -> Self {
        let strings = |values: &[&str]| values.iter().map(|&v| v.to_owned()).collect();
        Self {
            artist_separators: strings(&["feat.", "feat", "ft.", "ft", ";"]),
            role_separators: strings(&["/", ";"]),
            genre_separators: strings(&[";", "/", ","]),
            split_exceptions: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthSettings {
    /// Burst per client address (IPv6: per /64), refilled over a minute.
    pub sign_in_attempts_per_minute: NonZeroU32,
    pub web_sign_in_idle_minutes: NonZeroU32,
    pub web_sign_in_max_hours: NonZeroU32,
    pub min_password_chars: NonZeroU32,
    /// 0 keeps unused device tokens forever.
    pub device_token_idle_days: u32,
}

impl Default for AuthSettings {
    fn default() -> Self {
        Self {
            sign_in_attempts_per_minute: NonZeroU32::new(5).unwrap_or(NonZeroU32::MIN),
            web_sign_in_idle_minutes: NonZeroU32::new(30).unwrap_or(NonZeroU32::MIN),
            web_sign_in_max_hours: NonZeroU32::new(12).unwrap_or(NonZeroU32::MIN),
            min_password_chars: NonZeroU32::new(8).unwrap_or(NonZeroU32::MIN),
            device_token_idle_days: 90,
        }
    }
}

impl AuthSettings {
    #[must_use]
    pub fn device_token_idle(&self) -> Option<Duration> {
        (self.device_token_idle_days > 0)
            .then(|| Duration::from_hours(u64::from(self.device_token_idle_days) * 24))
    }

    #[must_use]
    pub fn web_sign_in_limits(&self) -> WebSignInLimits {
        WebSignInLimits {
            idle: Duration::from_mins(u64::from(self.web_sign_in_idle_minutes.get())),
            max: Duration::from_hours(u64::from(self.web_sign_in_max_hours.get())),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum SettingKey {
    MinPasswordChars,
    SignInAttemptsPerMinute,
    WebSignInIdleMinutes,
    WebSignInMaxHours,
    DeviceTokenIdleDays,
    PresenceGraceSecs,
    MaxConcurrentTranscodes,
    MaxTranscodesPerUser,
    ScanIntervalMinutes,
    MissingTrackDays,
    MaxMissingPercent,
    WatchDebounceMs,
    ArtistSeparators,
    RoleSeparators,
    GenreSeparators,
    SplitExceptions,
    CoverCacheMaxMb,
    TranscodeCacheMaxMb,
    HistoryRetentionDays,
    AnalysisWorkers,
    ListenMinTrackMs,
    ListenPercent,
    ListenMaxMs,
    LyricsMissTtlDays,
    BackupIntervalHours,
    BackupKeep,
}

impl SettingKey {
    pub const ALL: [Self; 26] = [
        Self::MinPasswordChars,
        Self::SignInAttemptsPerMinute,
        Self::WebSignInIdleMinutes,
        Self::WebSignInMaxHours,
        Self::DeviceTokenIdleDays,
        Self::PresenceGraceSecs,
        Self::MaxConcurrentTranscodes,
        Self::MaxTranscodesPerUser,
        Self::ScanIntervalMinutes,
        Self::MissingTrackDays,
        Self::MaxMissingPercent,
        Self::WatchDebounceMs,
        Self::ArtistSeparators,
        Self::RoleSeparators,
        Self::GenreSeparators,
        Self::SplitExceptions,
        Self::CoverCacheMaxMb,
        Self::TranscodeCacheMaxMb,
        Self::HistoryRetentionDays,
        Self::AnalysisWorkers,
        Self::ListenMinTrackMs,
        Self::ListenPercent,
        Self::ListenMaxMs,
        Self::LyricsMissTtlDays,
        Self::BackupIntervalHours,
        Self::BackupKeep,
    ];

    /// Stored in the database: never rename.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::MinPasswordChars => "auth.min_password_chars",
            Self::SignInAttemptsPerMinute => "auth.sign_in_attempts_per_minute",
            Self::WebSignInIdleMinutes => "auth.web_sign_in_idle_minutes",
            Self::WebSignInMaxHours => "auth.web_sign_in_max_hours",
            Self::DeviceTokenIdleDays => "auth.device_token_idle_days",
            Self::PresenceGraceSecs => "connect.presence_grace_secs",
            Self::MaxConcurrentTranscodes => "streaming.max_concurrent_transcodes",
            Self::MaxTranscodesPerUser => "streaming.max_transcodes_per_user",
            Self::ScanIntervalMinutes => "scan.interval_minutes",
            Self::MissingTrackDays => "scan.missing_track_days",
            Self::MaxMissingPercent => "scan.max_missing_percent",
            Self::WatchDebounceMs => "scan.watch_debounce_ms",
            Self::ArtistSeparators => "tags.artist_separators",
            Self::RoleSeparators => "tags.role_separators",
            Self::GenreSeparators => "tags.genre_separators",
            Self::SplitExceptions => "tags.split_exceptions",
            Self::CoverCacheMaxMb => "storage.cover_cache_max_mb",
            Self::TranscodeCacheMaxMb => "storage.transcode_cache_max_mb",
            Self::HistoryRetentionDays => "history.retention_days",
            Self::AnalysisWorkers => "analysis.workers",
            Self::ListenMinTrackMs => "listens.min_track_ms",
            Self::ListenPercent => "listens.percent",
            Self::ListenMaxMs => "listens.max_ms",
            Self::LyricsMissTtlDays => "lyrics.miss_ttl_days",
            Self::BackupIntervalHours => "backup.interval_hours",
            Self::BackupKeep => "backup.keep",
        }
    }

    #[must_use]
    pub fn parse(key: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|candidate| candidate.as_str() == key)
    }

    #[must_use]
    pub fn group(self) -> &'static str {
        self.as_str().split('.').next().unwrap_or_default()
    }

    #[must_use]
    pub fn read(self, settings: &Settings) -> Value {
        let auth = &settings.auth;
        let tags = &settings.tags;
        match self {
            Self::MinPasswordChars => auth.min_password_chars.get().into(),
            Self::SignInAttemptsPerMinute => auth.sign_in_attempts_per_minute.get().into(),
            Self::WebSignInIdleMinutes => auth.web_sign_in_idle_minutes.get().into(),
            Self::WebSignInMaxHours => auth.web_sign_in_max_hours.get().into(),
            Self::DeviceTokenIdleDays => auth.device_token_idle_days.into(),
            Self::PresenceGraceSecs => settings.connect.presence_grace_secs.into(),
            Self::MaxConcurrentTranscodes => {
                settings.streaming.max_concurrent_transcodes.get().into()
            }
            Self::MaxTranscodesPerUser => settings.streaming.max_transcodes_per_user.get().into(),
            Self::ScanIntervalMinutes => settings.scan.interval_minutes.into(),
            Self::MissingTrackDays => settings.scan.missing_track_days.into(),
            Self::MaxMissingPercent => settings.scan.max_missing_percent.into(),
            Self::WatchDebounceMs => settings.scan.watch_debounce_ms.into(),
            Self::ArtistSeparators => tags.artist_separators.clone().into(),
            Self::RoleSeparators => tags.role_separators.clone().into(),
            Self::GenreSeparators => tags.genre_separators.clone().into(),
            Self::SplitExceptions => tags.split_exceptions.clone().into(),
            Self::CoverCacheMaxMb => settings.storage.cover_cache_max_mb.into(),
            Self::TranscodeCacheMaxMb => settings.storage.transcode_cache_max_mb.into(),
            Self::HistoryRetentionDays => settings.history.retention_days.into(),
            Self::AnalysisWorkers => settings.analysis.workers.into(),
            Self::ListenMinTrackMs => settings.listens.min_track_ms.into(),
            Self::ListenPercent => settings.listens.percent.into(),
            Self::ListenMaxMs => settings.listens.max_ms.into(),
            Self::LyricsMissTtlDays => settings.lyrics.miss_ttl_days.into(),
            Self::BackupIntervalHours => settings.backup.interval_hours.into(),
            Self::BackupKeep => settings.backup.keep.into(),
        }
    }

    pub fn write(self, settings: &mut Settings, value: Value) -> Result<(), String> {
        let auth = &mut settings.auth;
        let tags = &mut settings.tags;
        match self {
            Self::MinPasswordChars => auth.min_password_chars = parse(value)?,
            Self::SignInAttemptsPerMinute => auth.sign_in_attempts_per_minute = parse(value)?,
            Self::WebSignInIdleMinutes => auth.web_sign_in_idle_minutes = parse(value)?,
            Self::WebSignInMaxHours => auth.web_sign_in_max_hours = parse(value)?,
            Self::DeviceTokenIdleDays => auth.device_token_idle_days = parse(value)?,
            Self::PresenceGraceSecs => settings.connect.presence_grace_secs = parse(value)?,
            Self::MaxConcurrentTranscodes => {
                settings.streaming.max_concurrent_transcodes = parse(value)?;
            }
            Self::MaxTranscodesPerUser => {
                settings.streaming.max_transcodes_per_user = parse(value)?;
            }
            Self::ScanIntervalMinutes => settings.scan.interval_minutes = parse(value)?,
            Self::MissingTrackDays => settings.scan.missing_track_days = parse(value)?,
            Self::ArtistSeparators => tags.artist_separators = parse_strings(value)?,
            Self::RoleSeparators => tags.role_separators = parse_strings(value)?,
            Self::GenreSeparators => tags.genre_separators = parse_strings(value)?,
            Self::SplitExceptions => tags.split_exceptions = parse_strings(value)?,
            Self::CoverCacheMaxMb => settings.storage.cover_cache_max_mb = parse(value)?,
            Self::TranscodeCacheMaxMb => settings.storage.transcode_cache_max_mb = parse(value)?,
            Self::HistoryRetentionDays => settings.history.retention_days = parse(value)?,
            Self::AnalysisWorkers => settings.analysis.workers = parse(value)?,
            Self::ListenMinTrackMs => settings.listens.min_track_ms = parse(value)?,
            Self::MaxMissingPercent => settings.scan.max_missing_percent = percent(value)?,
            Self::WatchDebounceMs => {
                let millis: u32 = parse(value)?;
                if millis > 60_000 {
                    return Err("must be 0 to 60000".to_owned());
                }
                settings.scan.watch_debounce_ms = millis;
            }
            Self::ListenPercent => settings.listens.percent = percent(value)?,
            Self::ListenMaxMs => settings.listens.max_ms = parse(value)?,
            Self::LyricsMissTtlDays => settings.lyrics.miss_ttl_days = parse(value)?,
            Self::BackupIntervalHours => settings.backup.interval_hours = parse(value)?,
            Self::BackupKeep => {
                let keep: u32 = parse(value)?;
                if keep == 0 {
                    return Err("must be at least 1".to_owned());
                }
                settings.backup.keep = keep;
            }
        }
        Ok(())
    }
}

fn percent(value: Value) -> Result<u32, String> {
    let percent: u32 = parse(value)?;
    if !(1..=100).contains(&percent) {
        return Err("must be 1 to 100".to_owned());
    }
    Ok(percent)
}

fn parse<T: DeserializeOwned>(value: Value) -> Result<T, String> {
    serde_json::from_value(value).map_err(|err| err.to_string())
}

/// Surrounding spaces never matter to matching, so entries are stored trimmed.
fn parse_strings(value: Value) -> Result<Vec<String>, String> {
    let values: Vec<String> = parse(value)?;
    let mut entries: Vec<String> = Vec::new();
    for value in values {
        let entry = value.trim();
        if entry.is_empty() {
            return Err("entries must not be empty".to_owned());
        }
        if !entries.iter().any(|seen| seen == entry) {
            entries.push(entry.to_owned());
        }
    }
    Ok(entries)
}

#[derive(Debug, Error)]
pub enum SettingsError {
    #[error("invalid {}: {reason}", key.as_str())]
    Invalid { key: SettingKey, reason: String },

    #[error("invalid transcode profiles: {0}")]
    InvalidProfiles(String),

    #[error("database error: {0}")]
    Database(#[from] sqlx::Error),

    #[error(transparent)]
    Clock(#[from] ClockMovedBack),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuditEntry {
    pub key: String,
    pub old_value: Option<String>,
    pub new_value: Option<String>,
    pub username: Option<String>,
    pub at: i64,
}

/// `None` restores the default.
pub type SettingChange = (SettingKey, Option<Value>);

#[derive(Clone)]
pub struct SettingsService(Arc<Inner>);

struct Inner {
    db: Database,
    metrics: Metrics,
    current: watch::Sender<Arc<Settings>>,
    /// Keeps publication order equal to commit order.
    writes: Mutex<()>,
}

impl std::fmt::Debug for SettingsService {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SettingsService").finish_non_exhaustive()
    }
}

impl SettingsService {
    #[must_use]
    pub fn new(db: Database, metrics: Metrics, settings: Settings) -> Self {
        Self(Arc::new(Inner {
            db,
            metrics,
            current: watch::Sender::new(Arc::new(settings)),
            writes: Mutex::new(()),
        }))
    }

    /// Bad rows are skipped, so one cannot stop the server.
    #[tracing::instrument(skip_all, err(level = "info"))]
    pub async fn load(db: &Database) -> Result<Settings, sqlx::Error> {
        let rows = sqlx::query!("SELECT key, value FROM settings")
            .with_operation("SELECT", "settings")
            .fetch_all(db.pool())
            .await?;
        let mut settings = Settings::default();
        for row in rows {
            if row.key == PROFILES_KEY {
                let applied = serde_json::from_str::<Vec<Profile>>(&row.value)
                    .map_err(|err| err.to_string())
                    .and_then(|profiles| validate_profiles(&profiles).map(|()| profiles));
                match applied {
                    Ok(profiles) => settings.streaming.profiles = profiles,
                    Err(reason) => {
                        tracing::warn!(key = PROFILES_KEY, reason, "ignoring invalid setting");
                    }
                }
                continue;
            }
            let Some(key) = SettingKey::parse(&row.key) else {
                tracing::warn!(key = row.key, "ignoring unknown setting");
                continue;
            };
            let applied = serde_json::from_str(&row.value)
                .map_err(|err| err.to_string())
                .and_then(|value| key.write(&mut settings, value));
            if let Err(reason) = applied {
                tracing::warn!(key = key.as_str(), reason, "ignoring invalid setting");
            }
        }
        Ok(settings)
    }

    #[must_use]
    pub fn current(&self) -> Arc<Settings> {
        Arc::clone(&self.0.current.borrow())
    }

    #[must_use]
    pub fn subscribe(&self) -> watch::Receiver<Arc<Settings>> {
        self.0.current.subscribe()
    }

    /// Newest first, with the total count; `only` limits to those keys.
    #[tracing::instrument(skip(self, only), err(level = "info"))]
    pub async fn history(
        &self,
        only: Option<&[SettingKey]>,
        offset: i64,
        limit: i64,
    ) -> Result<(Vec<AuditEntry>, i64), sqlx::Error> {
        let pool = self.0.db.pool();
        let only = only.map(|keys| {
            serde_json::Value::from(keys.iter().map(|key| key.as_str()).collect::<Vec<_>>())
                .to_string()
        });
        let total = sqlx::query_scalar!(
            r#"SELECT COUNT(*) AS "n!: i64" FROM settings_audit
               WHERE ?1 IS NULL OR key IN (SELECT value FROM json_each(?1))"#,
            only,
        )
        .with_operation("SELECT", "settings_audit")
        .fetch_one(pool)
        .await?;
        let entries = sqlx::query_as!(
            AuditEntry,
            r#"SELECT a.key, a.old_value, a.new_value, u.username AS "username?",
                      a.at
               FROM settings_audit a
               LEFT JOIN users u ON u.id = a.user_id
               WHERE ?1 IS NULL OR a.key IN (SELECT value FROM json_each(?1))
               ORDER BY a.at DESC, a.id DESC
               LIMIT ?2 OFFSET ?3"#,
            only,
            limit,
            offset,
        )
        .with_operation("SELECT", "settings_audit")
        .fetch_all(pool)
        .await?;
        Ok((entries, total))
    }

    /// Replaces the transcode profile list, validates it, audits the change and publishes it.
    #[tracing::instrument(skip(self, profiles), err(level = "info"))]
    pub async fn update_profiles(
        &self,
        user_id: i64,
        profiles: Vec<Profile>,
    ) -> Result<Arc<Settings>, SettingsError> {
        validate_profiles(&profiles).map_err(SettingsError::InvalidProfiles)?;
        let _write = self.0.writes.lock().await;
        let mut next = Settings::clone(&self.current());
        next.streaming.profiles = profiles;
        let defaults = Settings::default();
        let new = (next.streaming.profiles != defaults.streaming.profiles)
            .then(|| serde_json::to_string(&next.streaming.profiles).unwrap_or_default());
        let now = now_ms();
        let mut tx = self.0.db.begin_write().await?;
        let old = sqlx::query_scalar!("SELECT value FROM settings WHERE key = ?", PROFILES_KEY)
            .with_operation("SELECT", "settings")
            .fetch_optional(&mut tx)
            .await?;
        if old == new {
            return Ok(self.current());
        }
        match &new {
            Some(value) => {
                sqlx::query!(
                    "INSERT INTO settings (key, value, updated_at, updated_by)
                     VALUES (?1, ?2, ?3, ?4)
                     ON CONFLICT (key) DO UPDATE
                     SET value = ?2, updated_at = ?3, updated_by = ?4",
                    PROFILES_KEY,
                    value,
                    now,
                    user_id,
                )
                .with_operation("INSERT", "settings")
                .execute(&mut tx)
                .await?;
            }
            None => {
                sqlx::query!("DELETE FROM settings WHERE key = ?", PROFILES_KEY)
                    .with_operation("DELETE", "settings")
                    .execute(&mut tx)
                    .await?;
            }
        }
        let id = self.0.db.new_id()?;
        sqlx::query!(
            "INSERT INTO settings_audit (id, key, old_value, new_value, user_id, at)
             VALUES (?, ?, ?, ?, ?, ?)",
            id,
            PROFILES_KEY,
            old,
            new,
            user_id,
            now,
        )
        .with_operation("INSERT", "settings_audit")
        .execute(&mut tx)
        .await?;
        tx.commit().await?;
        self.0.metrics.settings_update("streaming");
        let next = Arc::new(next);
        self.0.current.send_replace(Arc::clone(&next));
        tracing::info!(%user_id, "transcode profiles updated");
        Ok(next)
    }

    #[cfg(test)]
    pub fn replace(&self, settings: Settings) {
        self.0.current.send_replace(Arc::new(settings));
    }

    #[tracing::instrument(
        name = "settings.update",
        skip(self, changes),
        fields(keys = ?changes.iter().map(|(key, _)| key.as_str()).collect::<Vec<_>>()),
        err(level = "info")
    )]
    pub async fn update(
        &self,
        user_id: i64,
        changes: &[SettingChange],
    ) -> Result<Arc<Settings>, SettingsError> {
        let _write = self.0.writes.lock().await;
        let defaults = Settings::default();
        let mut next = Settings::clone(&self.current());
        for (key, value) in changes {
            let value = value.clone().unwrap_or_else(|| key.read(&defaults));
            key.write(&mut next, value)
                .map_err(|reason| SettingsError::Invalid { key: *key, reason })?;
        }

        let now = now_ms();
        let mut tx = self.0.db.begin_write().await?;
        let mut groups = std::collections::BTreeSet::new();
        for (key, _) in changes {
            let name = key.as_str();
            // Stored as applied, and absent when that is the default, so nothing pins a default.
            let applied = key.read(&next);
            let new = (applied != key.read(&defaults)).then(|| applied.to_string());
            let old = sqlx::query_scalar!("SELECT value FROM settings WHERE key = ?", name)
                .with_operation("SELECT", "settings")
                .fetch_optional(&mut tx)
                .await?;
            if old == new {
                continue;
            }
            match &new {
                Some(new) => {
                    sqlx::query!(
                        "INSERT INTO settings (key, value, updated_at, updated_by)
                         VALUES (?1, ?2, ?3, ?4)
                         ON CONFLICT (key) DO UPDATE
                         SET value = ?2, updated_at = ?3, updated_by = ?4",
                        name,
                        new,
                        now,
                        user_id,
                    )
                    .with_operation("INSERT", "settings")
                    .execute(&mut tx)
                    .await?;
                }
                None => {
                    sqlx::query!("DELETE FROM settings WHERE key = ?", name)
                        .with_operation("DELETE", "settings")
                        .execute(&mut tx)
                        .await?;
                }
            }
            let id = self.0.db.new_id()?;
            sqlx::query!(
                "INSERT INTO settings_audit (id, key, old_value, new_value, user_id, at)
                 VALUES (?, ?, ?, ?, ?, ?)",
                id,
                name,
                old,
                new,
                user_id,
                now,
            )
            .with_operation("INSERT", "settings_audit")
            .execute(&mut tx)
            .await?;
            groups.insert(key.group());
        }
        tx.commit().await?;
        if groups.is_empty() {
            return Ok(self.current());
        }

        for group in groups {
            self.0.metrics.settings_update(group);
        }
        let next = Arc::new(next);
        self.0.current.send_replace(Arc::clone(&next));
        tracing::info!(%user_id, "settings updated");
        Ok(next)
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    async fn service() -> (SettingsService, i64) {
        let db = Database::open_in_memory().await.unwrap();
        let admin = db.new_id().unwrap();
        sqlx::query(
            "INSERT INTO users (id, username, password_hash, is_admin, created_at, updated_at)
             VALUES (?, 'root', 'hash', 1, 0, 0)",
        )
        .bind(admin)
        .execute(db.pool())
        .await
        .unwrap();
        let settings = SettingsService::load(&db).await.unwrap();
        (SettingsService::new(db, Metrics::new(), settings), admin)
    }

    async fn rows(service: &SettingsService, table: &str) -> Vec<(String, Option<String>)> {
        let query = match table {
            "settings" => "SELECT key, value FROM settings ORDER BY key",
            _ => "SELECT key, new_value FROM settings_audit ORDER BY id",
        };
        sqlx::query_as(query)
            .fetch_all(service.0.db.pool())
            .await
            .unwrap()
    }

    #[test]
    fn every_key_round_trips_and_changes_its_own_field() {
        for key in SettingKey::ALL {
            assert_eq!(SettingKey::parse(key.as_str()), Some(key));
            let defaults = Settings::default();
            let mut changed = defaults.clone();
            let value = match key.read(&defaults) {
                Value::Number(n) => json!(n.as_u64().unwrap() + 1),
                _ => json!(["+"]),
            };
            key.write(&mut changed, value.clone()).unwrap();
            assert_ne!(changed, defaults, "{key:?}");
            assert_eq!(key.read(&changed), value, "{key:?}");
        }
    }

    #[test]
    fn writes_are_validated() {
        let mut settings = Settings::default();
        for (key, value) in [
            (SettingKey::MinPasswordChars, json!(0)),
            (SettingKey::SignInAttemptsPerMinute, json!(-1)),
            (SettingKey::ScanIntervalMinutes, json!("60")),
            (SettingKey::MaxConcurrentTranscodes, json!(0)),
            (SettingKey::GenreSeparators, json!([""])),
            (SettingKey::SplitExceptions, json!("AC/DC")),
            (SettingKey::BackupKeep, json!(0)),
        ] {
            assert!(key.write(&mut settings, value).is_err(), "{key:?}");
        }
        assert_eq!(settings, Settings::default());
    }

    #[test]
    fn list_entries_are_trimmed_and_deduplicated() {
        let mut settings = Settings::default();
        SettingKey::ArtistSeparators
            .write(&mut settings, json!([" feat. ", "feat.", ";"]))
            .unwrap();
        assert_eq!(settings.tags.artist_separators, ["feat.", ";"]);
        assert!(
            SettingKey::GenreSeparators
                .write(&mut settings, json!(["  "]))
                .is_err()
        );
    }

    #[tokio::test]
    async fn loading_applies_valid_rows_and_skips_bad_ones() {
        let db = Database::open_in_memory().await.unwrap();
        for (key, value) in [
            ("scan.interval_minutes", "15"),
            ("auth.min_password_chars", "0"),
            ("tags.genre_separators", "not json"),
            ("removed.setting", "1"),
        ] {
            sqlx::query("INSERT INTO settings (key, value, updated_at) VALUES (?, ?, 0)")
                .bind(key)
                .bind(value)
                .execute(db.pool())
                .await
                .unwrap();
        }
        let settings = SettingsService::load(&db).await.unwrap();
        assert_eq!(settings.scan.interval_minutes, 15);
        assert_eq!(settings.auth, AuthSettings::default());
        assert_eq!(settings.tags, TagRules::default());
    }

    #[tokio::test]
    async fn updates_store_audit_and_publish() {
        let (service, admin) = service().await;
        let mut updates = service.subscribe();

        let next = service
            .update(
                admin,
                &[
                    (SettingKey::ScanIntervalMinutes, Some(json!(15))),
                    (SettingKey::PresenceGraceSecs, Some(json!(30))),
                ],
            )
            .await
            .unwrap();
        assert_eq!(next.scan.interval_minutes, 15);
        assert!(updates.has_changed().unwrap());
        assert_eq!(updates.borrow_and_update().scan.interval_minutes, 15);
        assert_eq!(
            rows(&service, "settings").await,
            [("scan.interval_minutes".to_owned(), Some("15".to_owned()))],
            "a default value is not stored"
        );

        service
            .update(admin, &[(SettingKey::ScanIntervalMinutes, Some(json!(15)))])
            .await
            .unwrap();
        assert_eq!(
            rows(&service, "settings_audit").await.len(),
            1,
            "no-op is not audited"
        );
        assert!(!updates.has_changed().unwrap(), "no-op is not published");

        let restored = service
            .update(admin, &[(SettingKey::ScanIntervalMinutes, None)])
            .await
            .unwrap();
        assert_eq!(restored.scan, ScanSettings::default());
        assert_eq!(
            rows(&service, "settings_audit").await.last(),
            Some(&("scan.interval_minutes".to_owned(), None))
        );
        let reloaded = SettingsService::load(&service.0.db).await.unwrap();
        assert_eq!(reloaded, *service.current());
    }

    #[tokio::test]
    async fn lists_are_stored_as_applied_and_defaults_are_not_pinned() {
        let (service, admin) = service().await;
        service
            .update(
                admin,
                &[(
                    SettingKey::GenreSeparators,
                    Some(json!([" ; ", ";", " , "])),
                )],
            )
            .await
            .unwrap();
        assert_eq!(
            rows(&service, "settings").await,
            [(
                "tags.genre_separators".to_owned(),
                Some(r#"[";",","]"#.to_owned())
            )]
        );
        assert_eq!(
            rows(&service, "settings_audit").await,
            [(
                "tags.genre_separators".to_owned(),
                Some(r#"[";",","]"#.to_owned())
            )],
            "the audit shows what took effect"
        );

        let spaced_defaults: Vec<String> = Settings::default()
            .tags
            .genre_separators
            .iter()
            .map(|entry| format!(" {entry} "))
            .collect();
        service
            .update(
                admin,
                &[(SettingKey::GenreSeparators, Some(json!(spaced_defaults)))],
            )
            .await
            .unwrap();
        assert_eq!(
            rows(&service, "settings").await.len(),
            0,
            "back to the default"
        );
    }

    #[tokio::test]
    async fn an_invalid_change_stores_nothing() {
        let (service, admin) = service().await;
        let err = service
            .update(
                admin,
                &[
                    (SettingKey::ScanIntervalMinutes, Some(json!(15))),
                    (SettingKey::MinPasswordChars, Some(json!(0))),
                ],
            )
            .await
            .unwrap_err();
        assert!(matches!(
            err,
            SettingsError::Invalid {
                key: SettingKey::MinPasswordChars,
                ..
            }
        ));
        assert_eq!(rows(&service, "settings").await.len(), 0);
        assert_eq!(*service.current(), Settings::default());
    }

    #[test]
    fn defaults_match_the_documented_policy() {
        let settings = Settings::default();
        assert_eq!(settings.auth.sign_in_attempts_per_minute.get(), 5);
        assert_eq!(settings.auth.min_password_chars.get(), 8);
        assert_eq!(
            settings.auth.web_sign_in_limits(),
            WebSignInLimits {
                idle: Duration::from_mins(30),
                max: Duration::from_hours(12),
            }
        );
        assert_eq!(settings.connect.presence_grace(), Duration::from_secs(30));
        let cpus = std::thread::available_parallelism().unwrap().get();
        assert_eq!(settings.streaming.max_concurrent_transcodes(), cpus);
        assert_eq!(settings.streaming.max_transcodes_per_user.get(), 2);
        assert_eq!(settings.storage.transcode_cache_max_mb, 1024);
        assert_eq!(settings.scan.interval(), Some(Duration::from_mins(60)));
        assert_eq!(settings.scan.missing_track_days, 0);
        assert_eq!(settings.tags.split_exceptions, Vec::<String>::new());
        assert_eq!(
            settings.listens,
            ListensSettings {
                min_track_ms: 30_000,
                percent: 50,
                max_ms: 240_000,
            }
        );
        assert_eq!(settings.lyrics, LyricsSettings { miss_ttl_days: 7 });
        assert_eq!(
            settings.backup,
            BackupSettings {
                interval_hours: 24,
                keep: 7
            }
        );
    }

    #[test]
    fn zero_scan_interval_turns_scheduling_off() {
        let scan = ScanSettings {
            interval_minutes: 0,
            ..ScanSettings::default()
        };
        assert_eq!(scan.interval(), None);
    }

    #[test]
    fn watch_delay_is_off_at_zero_and_milliseconds_otherwise() {
        assert_eq!(Settings::default().scan.watch_delay(), None);
        let scan = ScanSettings {
            watch_debounce_ms: 250,
            ..ScanSettings::default()
        };
        assert_eq!(scan.watch_delay(), Some(Duration::from_millis(250)));
    }

    #[test]
    fn the_missing_guard_is_on_below_one_hundred_percent() {
        assert_eq!(ScanSettings::default().missing_guard(), Some(50));
        let off = ScanSettings {
            max_missing_percent: 100,
            ..ScanSettings::default()
        };
        assert_eq!(off.missing_guard(), None);
        let mut settings = Settings::default();
        for rejected in [0, 101] {
            assert!(
                SettingKey::MaxMissingPercent
                    .write(&mut settings, rejected.into())
                    .is_err()
            );
        }
    }

    #[test]
    fn missing_tracks_are_purged_only_with_a_days_setting() {
        let never = ScanSettings::default();
        assert_eq!(never.purge_cutoff(1_000_000_000_000), None);

        let after_ten_days = ScanSettings {
            missing_track_days: 10,
            ..ScanSettings::default()
        };
        assert_eq!(
            after_ten_days.purge_cutoff(1_000_000_000_000),
            Some(1_000_000_000_000 - 10 * 86_400_000)
        );
    }

    #[tokio::test]
    async fn profiles_are_validated_stored_audited_and_loaded() {
        let (service, admin) = service().await;
        let defaults = Settings::default().streaming.profiles;
        let mut custom = defaults.clone();
        custom.push(Profile::new("mp3-192", crate::streaming::Codec::Mp3, 192));
        let next = service
            .update_profiles(admin, custom.clone())
            .await
            .unwrap();
        assert_eq!(next.streaming.profiles, custom);
        assert_eq!(
            rows(&service, "settings").await,
            [(
                PROFILES_KEY.to_owned(),
                Some(serde_json::to_string(&custom).unwrap())
            )]
        );
        assert_eq!(rows(&service, "settings_audit").await.len(), 1);
        assert_eq!(
            SettingsService::load(&service.0.db).await.unwrap(),
            *service.current()
        );

        let bad = service
            .update_profiles(
                admin,
                vec![Profile::new("opus-128", crate::streaming::Codec::Opus, 0)],
            )
            .await;
        assert!(matches!(bad, Err(SettingsError::InvalidProfiles(_))));
        let restored = service
            .update_profiles(admin, Profile::defaults())
            .await
            .unwrap();
        assert_eq!(restored.streaming.profiles, defaults);
        assert_eq!(rows(&service, "settings").await.len(), 0);
    }

    #[tokio::test]
    async fn loading_ignores_invalid_profiles() {
        let db = Database::open_in_memory().await.unwrap();
        sqlx::query("INSERT INTO settings (key, value, updated_at) VALUES (?, ?, 0)")
            .bind(PROFILES_KEY)
            .bind(r#"[{"id":"Bad","codec":"opus","bitrate_kbps":128}]"#)
            .execute(db.pool())
            .await
            .unwrap();
        let settings = SettingsService::load(&db).await.unwrap();
        assert_eq!(settings.streaming.profiles, Profile::defaults());
    }
}
