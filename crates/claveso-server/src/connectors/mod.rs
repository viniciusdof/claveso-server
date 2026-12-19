#![allow(
    clippy::must_use_candidate,
    reason = "service accessors and snapshot views are self-describing"
)]

mod gate;
mod secrets;

#[cfg(test)]
mod fake;

use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError, RwLock};
use std::time::{Duration, Instant};

use axum::http::StatusCode;
use claveso_connector::{
    Account, AccountKind, AlbumMetadata, AlbumQuery, ArtistLookup, ArtistMetadata, ArtistQuery,
    ArtworkCandidate, ArtworkQuery, Capability, ConfigFieldError, ConfigFieldKind, Connector, Host,
    HttpRequest, HttpResponse, LinkedAccount, Listen, ListenReport, LogLevel,
    Lyrics as ConnectorLyrics, LyricsCandidate as ConnectorLyricsCandidate, LyricsQuery, Manifest,
    NowPlaying, Outcome, RelatedTrack, SimilarArtist, TrackRef, async_trait,
};
use claveso_protocol::{
    Connection, ConnectionStatus, ConnectorAccountKind, ConnectorCapability as ApiCapability,
    ConnectorField, ConnectorFieldKind, ConnectorInfo, ConnectorOption, EnabledConnector,
    UpdateConnectionRequest,
};
use serde_json::{Map, Value};
use sqlx_otel::QueryAnnotateExt as _;
use tokio::sync::watch;
use tracing::Instrument as _;

pub use gate::GateHealth;
pub use secrets::{LyricsClaims, Owner, Secrets, SecretsError, StateClaims};

use crate::db::{Database, now_ms};
use crate::http::error::{HttpError, field_error};
use crate::metrics::Metrics;

const OAUTH_STATE_TTL_MS: i64 = 10 * 60 * 1000;
const CACHE_MAX_ENTRIES: usize = 1024;
const UNDECRYPTABLE: &str = "credentials cannot be decrypted";
const LOOKUPS_IN_FLIGHT: usize = 2;

#[derive(Debug)]
pub enum TrackSeed {
    Artist(ArtistLookup),
    Track(TrackRef),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Lookup {
    Clean,
    Failed,
    Throttled,
}

impl Lookup {
    pub(crate) fn of(throttled: bool, failed: bool) -> Self {
        if throttled {
            Self::Throttled
        } else if failed {
            Self::Failed
        } else {
            Self::Clean
        }
    }
}

/// Whether a background pass may go on; a stray failure must not stop it, a broken connector must.
pub(crate) async fn lookup_all<T, F>(rows: Vec<T>, lookup: impl FnMut(T) -> F) -> bool
where
    F: Future<Output = Lookup>,
{
    use futures_util::StreamExt as _;
    let total = rows.len();
    let results: Vec<Lookup> = futures_util::stream::iter(rows)
        .map(lookup)
        .buffer_unordered(LOOKUPS_IN_FLIGHT)
        .collect()
        .await;
    let failed = results
        .iter()
        .filter(|result| **result == Lookup::Failed)
        .count();
    !results.contains(&Lookup::Throttled) && failed * 2 < total
}

#[derive(Debug, thiserror::Error)]
pub enum ConnectorsError {
    #[error("database error: {0}")]
    Database(#[from] sqlx::Error),

    #[error("no such connector")]
    NotFound,

    #[error("connector is disabled")]
    Disabled,

    #[error("connector is incompatible with this server")]
    Incompatible,

    #[error("connector does not support {0}")]
    Unsupported(&'static str),

    #[error("connector does not accept token linking")]
    NotTokenAccount,

    #[error("connector does not accept OAuth linking")]
    NotOAuthAccount,

    #[error("the service rejected the request: {0}")]
    Rejected(String),

    #[error("the connector secret key is unavailable: {0}")]
    SecretsUnavailable(String),

    #[error("the server has no public URL; set `server.public_url` to use OAuth connectors")]
    NoPublicUrl,

    #[error("invalid settings")]
    Invalid(Vec<ConfigFieldError>),

    #[error(
        "the request interval must be between {} and {} ms",
        claveso_connector::MIN_REQUEST_INTERVAL_MS,
        claveso_connector::MAX_REQUEST_INTERVAL_MS
    )]
    IntervalOutOfRange,

    #[error(transparent)]
    Secrets(#[from] SecretsError),
}

impl From<ConnectorsError> for HttpError {
    fn from(err: ConnectorsError) -> Self {
        match err {
            ConnectorsError::Database(_)
            | ConnectorsError::Secrets(_)
            | ConnectorsError::SecretsUnavailable(_) => Self::internal(&err),
            ConnectorsError::NotFound => Self::not_found(err.to_string()),
            ConnectorsError::Invalid(errors) => Self::validation(
                errors
                    .into_iter()
                    .map(|error| field_error(&error.key, "invalid", &error.message))
                    .collect(),
            ),
            ConnectorsError::Disabled
            | ConnectorsError::Incompatible
            | ConnectorsError::Unsupported(_)
            | ConnectorsError::NotTokenAccount
            | ConnectorsError::NotOAuthAccount
            | ConnectorsError::NoPublicUrl => {
                Self::new(StatusCode::CONFLICT, "connector_conflict", err.to_string())
            }
            ConnectorsError::IntervalOutOfRange => Self::validation(vec![field_error(
                "min_interval_ms",
                "invalid",
                &err.to_string(),
            )]),
            ConnectorsError::Rejected(_) => Self::new(
                StatusCode::UNPROCESSABLE_ENTITY,
                "connector_rejected",
                err.to_string(),
            ),
        }
    }
}

/// One connector in the live registry snapshot.
#[derive(Clone)]
pub struct Entry {
    connector: Arc<dyn Connector>,
    enabled: bool,
    config: Value,
    secret_error: bool,
    secrets: Arc<HashMap<String, String>>,
    interval_override: Option<u32>,
}

impl Entry {
    /// The connector's manifest.
    pub fn manifest(&self) -> &Manifest {
        self.connector.manifest()
    }

    /// The admin's spacing between requests, when it replaces the manifest's.
    pub fn interval_override(&self) -> Option<u32> {
        self.interval_override
    }

    /// The spacing the gate keeps between this connector's requests.
    pub fn request_interval(&self) -> Duration {
        let millis = self
            .interval_override
            .unwrap_or(self.manifest().network.min_interval_ms);
        Duration::from_millis(u64::from(millis))
    }

    /// Whether the contract version matches this server.
    pub fn compatible(&self) -> bool {
        self.manifest().api_version == claveso_connector::CONNECTOR_API_VERSION
    }

    /// Whether this connector may run now.
    pub fn enabled(&self) -> bool {
        self.enabled && self.compatible()
    }

    /// Stored server settings, with defaults applied at load time.
    pub fn config(&self) -> &Value {
        &self.config
    }

    /// Whether stored server secrets could not be decrypted.
    pub fn secret_error(&self) -> bool {
        self.secret_error
    }

    /// Whether a named server secret is stored.
    pub fn has_secret(&self, key: &str) -> bool {
        self.secrets.contains_key(key)
    }
}

/// An immutable view published on every change.
pub struct Snapshot {
    entries: Vec<Entry>,
    order: BTreeMap<Capability, Vec<String>>,
}

impl Snapshot {
    /// Every built-in connector, in registration order.
    pub fn entries(&self) -> &[Entry] {
        &self.entries
    }

    /// One connector by id.
    pub fn get(&self, id: &str) -> Option<&Entry> {
        self.entries.iter().find(|entry| entry.manifest().id == id)
    }

    /// Enabled ids for a capability, in the admin-configured order.
    pub fn order(&self, capability: Capability) -> &[String] {
        self.order.get(&capability).map_or(&[], Vec::as_slice)
    }

    /// Enabled connectors that implement `capability`, in order.
    pub fn sources(&self, capability: Capability) -> Vec<&Entry> {
        self.order(capability)
            .iter()
            .filter_map(|id| self.get(id))
            .collect()
    }
}

#[derive(Clone)]
struct CacheEntry {
    expires: Instant,
    value: Vec<u8>,
}

#[derive(Clone)]
pub struct ConnectorsService(Arc<Inner>);

struct Inner {
    db: Database,
    metrics: Metrics,
    gate: gate::NetworkGate,
    public_url: Option<String>,
    secrets: RwLock<Option<Secrets>>,
    secret_error: RwLock<Option<String>>,
    snapshot: watch::Sender<Arc<Snapshot>>,
    cache: Mutex<HashMap<(String, String), CacheEntry>>,
    used_states: Mutex<HashMap<String, i64>>,
}

impl std::fmt::Debug for ConnectorsService {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ConnectorsService").finish_non_exhaustive()
    }
}

impl ConnectorsService {
    /// Builds the service with every built-in connector disabled until [`Self::reload`] runs.
    pub fn new(config: &crate::config::Config, db: Database, metrics: Metrics) -> Self {
        #[cfg(test)]
        let compiled = {
            let mut compiled = claveso_connectors::builtins();
            compiled.push(Arc::new(fake::FakeConnector::new()));
            compiled.push(Arc::new(fake::OAuthFakeConnector::new()));
            compiled
        };
        #[cfg(not(test))]
        let compiled = claveso_connectors::builtins();
        let builtins: Vec<_> = compiled
            .into_iter()
            .filter(|connector| {
                let manifest = connector.manifest();
                match manifest.validate() {
                    Ok(()) => true,
                    Err(reason) => {
                        tracing::error!(
                            connector = manifest.id,
                            reason,
                            "skipping an invalid built-in connector"
                        );
                        false
                    }
                }
            })
            .collect();
        let snapshot = Snapshot {
            entries: builtins
                .into_iter()
                .map(|connector| Entry {
                    connector,
                    enabled: false,
                    config: Value::Object(Map::new()),
                    secret_error: false,
                    secrets: Arc::new(HashMap::new()),
                    interval_override: None,
                })
                .collect(),
            order: BTreeMap::new(),
        };
        Self(Arc::new(Inner {
            db,
            metrics,
            gate: gate::NetworkGate::new(config.connectors.outbound),
            public_url: config.server.public_url.clone(),
            secrets: RwLock::new(None),
            secret_error: RwLock::new(None),
            snapshot: watch::channel(Arc::new(snapshot)).0,
            cache: Mutex::new(HashMap::new()),
            used_states: Mutex::new(HashMap::new()),
        }))
    }

    /// Loads or generates the secret key; a failure is kept for `/admin` instead of stopping boot.
    pub fn init_secrets(&self, data_dir: &Path) {
        match Secrets::load(data_dir) {
            Ok(secrets) => {
                *self
                    .0
                    .secrets
                    .write()
                    .unwrap_or_else(PoisonError::into_inner) = Some(secrets);
                *self
                    .0
                    .secret_error
                    .write()
                    .unwrap_or_else(PoisonError::into_inner) = None;
            }
            Err(err) => {
                tracing::error!(
                    path = %secrets::key_path(data_dir).display(),
                    error = %err,
                    "connectors cannot encrypt credentials"
                );
                *self
                    .0
                    .secret_error
                    .write()
                    .unwrap_or_else(PoisonError::into_inner) = Some(err.to_string());
            }
        }
    }

    /// The current snapshot.
    pub fn snapshot(&self) -> Arc<Snapshot> {
        Arc::clone(&self.0.snapshot.borrow())
    }

    /// Why the secret key is unavailable, when it is.
    pub fn secret_error(&self) -> Option<String> {
        self.0
            .secret_error
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Whether the operator allowed outbound traffic.
    pub fn outbound(&self) -> bool {
        self.0.gate.outbound()
    }

    /// Health of one connector.
    pub fn health(&self, connector_id: &str) -> GateHealth {
        self.0.gate.health(connector_id)
    }

    /// Reloads DB state into a new snapshot.
    #[tracing::instrument(skip_all, err(level = "info"))]
    pub async fn reload(&self) -> Result<(), sqlx::Error> {
        let now = now_ms();
        for entry in self.snapshot().entries() {
            let id = &entry.manifest().id;
            sqlx::query!(
                "INSERT INTO connectors (id, enabled, config, updated_at)
                 VALUES (?1, 0, '{}', ?2)
                 ON CONFLICT(id) DO NOTHING",
                id,
                now,
            )
            .with_operation("INSERT", "connectors")
            .execute(self.0.db.pool())
            .await?;
        }

        let rows = sqlx::query!(
            "SELECT id, enabled, config, secrets, min_interval_ms FROM connectors ORDER BY id"
        )
        .with_operation("SELECT", "connectors")
        .fetch_all(self.0.db.pool())
        .await?;
        let stored: HashMap<_, _> = rows
            .into_iter()
            .map(|row| {
                let interval = row
                    .min_interval_ms
                    .and_then(|millis| u32::try_from(millis).ok());
                (
                    row.id,
                    (row.enabled != 0, row.config, row.secrets, interval),
                )
            })
            .collect();

        let mut entries = Vec::new();
        for entry in self.snapshot().entries() {
            let id = entry.manifest().id.clone();
            let Some((enabled, config, secrets, interval_override)) = stored.get(&id) else {
                continue;
            };
            let config = serde_json::from_str(config).unwrap_or_else(|_| Value::Object(Map::new()));
            let (secret_error, secrets) = match (self.secrets(), secrets) {
                (Some(secrets), Some(blob)) => match secrets.decrypt(blob, &id, Owner::Server) {
                    Ok(bytes) => match serde_json::from_slice::<HashMap<String, String>>(&bytes) {
                        Ok(secrets) => (false, Arc::new(secrets)),
                        Err(err) => {
                            tracing::warn!(
                                connector = id,
                                error = %err,
                                "cannot read connector server secrets"
                            );
                            (true, Arc::new(HashMap::new()))
                        }
                    },
                    Err(_) => (true, Arc::new(HashMap::new())),
                },
                (None, Some(_)) => (true, Arc::new(HashMap::new())),
                (_, None) => (false, Arc::new(HashMap::new())),
            };
            entries.push(Entry {
                connector: Arc::clone(&entry.connector),
                enabled: *enabled,
                config,
                secret_error,
                secrets,
                interval_override: *interval_override,
            });
        }

        let order = self.load_order(&entries).await?;
        let snapshot = Snapshot { entries, order };
        self.0.snapshot.send_replace(Arc::new(snapshot));
        Ok(())
    }

    async fn load_order(
        &self,
        entries: &[Entry],
    ) -> Result<BTreeMap<Capability, Vec<String>>, sqlx::Error> {
        let rows =
            sqlx::query!("SELECT capability, connector_id FROM connector_order ORDER BY position")
                .with_operation("SELECT", "connector_order")
                .fetch_all(self.0.db.pool())
                .await?;
        let mut order: BTreeMap<Capability, Vec<String>> = BTreeMap::new();
        for row in rows {
            let Some(capability) = Capability::parse(&row.capability) else {
                continue;
            };
            if entries.iter().any(|entry| {
                entry.enabled()
                    && entry.manifest().id == row.connector_id
                    && entry.manifest().supports(capability)
            }) {
                order.entry(capability).or_default().push(row.connector_id);
            }
        }
        for capability in Capability::ALL {
            let configured = order.entry(capability).or_default();
            for entry in entries {
                let id = &entry.manifest().id;
                if entry.enabled()
                    && entry.manifest().supports(capability)
                    && !configured.contains(id)
                {
                    configured.push(id.clone());
                }
            }
        }
        Ok(order)
    }

    /// Enabled connectors, for `GET /api/v1/info`.
    pub fn enabled_info(&self) -> Vec<EnabledConnector> {
        self.snapshot()
            .entries()
            .iter()
            .filter(|entry| entry.enabled())
            .map(|entry| EnabledConnector {
                id: entry.manifest().id.clone(),
                name: entry.manifest().name.clone(),
                capabilities: entry
                    .manifest()
                    .capabilities
                    .iter()
                    .map(|capability| api_capability(*capability))
                    .collect(),
            })
            .collect()
    }

    /// Enabled connectors with their user config schemas.
    pub fn user_facing(&self) -> Vec<ConnectorInfo> {
        self.snapshot()
            .entries()
            .iter()
            .filter(|entry| entry.enabled())
            .map(|entry| {
                let manifest = entry.manifest();
                ConnectorInfo {
                    id: manifest.id.clone(),
                    name: manifest.name.clone(),
                    version: manifest.version.clone(),
                    description: manifest.description.clone(),
                    capabilities: manifest
                        .capabilities
                        .iter()
                        .map(|capability| api_capability(*capability))
                        .collect(),
                    account: api_account_kind(&manifest.account),
                    user_config: manifest.user_config.fields.iter().map(api_field).collect(),
                }
            })
            .collect()
    }

    fn entry(&self, id: &str) -> Result<Entry, ConnectorsError> {
        self.snapshot()
            .get(id)
            .cloned()
            .ok_or(ConnectorsError::NotFound)
    }

    fn enabled_entry(&self, id: &str) -> Result<Entry, ConnectorsError> {
        let entry = self.entry(id)?;
        if !entry.compatible() {
            return Err(ConnectorsError::Incompatible);
        }
        if !entry.enabled() {
            return Err(ConnectorsError::Disabled);
        }
        Ok(entry)
    }

    fn secrets(&self) -> Option<Secrets> {
        self.0
            .secrets
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    pub(crate) fn sign_lyrics(&self, claims: &LyricsClaims) -> Result<String, SecretsError> {
        self.secrets()
            .ok_or(SecretsError::NotLoaded)?
            .sign_lyrics(claims)
    }

    pub(crate) fn verify_lyrics(
        &self,
        token: &str,
        now_ms: i64,
    ) -> Result<LyricsClaims, SecretsError> {
        self.secrets()
            .ok_or(SecretsError::NotLoaded)?
            .verify_lyrics(token, now_ms)
    }

    fn require_secrets(&self) -> Result<Secrets, ConnectorsError> {
        self.secrets().ok_or_else(|| {
            ConnectorsError::SecretsUnavailable(
                self.secret_error()
                    .unwrap_or_else(|| "no secret key".to_owned()),
            )
        })
    }

    fn observe<T>(&self, cx: &ConnectorHost, outcome: Outcome<T>) -> Outcome<T> {
        let id = cx.connector_id.as_str();
        match outcome {
            Outcome::RetryLater { after_secs } => {
                let after_secs = after_secs.min(gate::MAX_RETRY_AFTER_SECS);
                let host = cx.last_host.lock().unwrap_or_else(PoisonError::into_inner);
                self.0.gate.cool_down(id, host.as_deref(), after_secs);
                Outcome::RetryLater { after_secs }
            }
            Outcome::Failed { reason } => {
                self.0.gate.note_error(id, &reason);
                Outcome::Failed { reason }
            }
            outcome => outcome,
        }
    }

    /// Enables or disables one connector.
    #[tracing::instrument(skip_all, fields(connector = id))]
    pub async fn set_enabled(&self, id: &str, enabled: bool) -> Result<(), ConnectorsError> {
        let entry = self.entry(id)?;
        if enabled {
            if !entry.compatible() {
                return Err(ConnectorsError::Incompatible);
            }
            validate_stored_config(&entry)?;
        }
        sqlx::query!(
            "INSERT INTO connectors (id, enabled, config, updated_at)
             VALUES (?1, ?2, '{}', ?3)
             ON CONFLICT(id) DO UPDATE SET enabled = excluded.enabled, updated_at = excluded.updated_at",
            id,
            enabled,
            now_ms(),
        )
        .with_operation("UPSERT", "connectors")
        .execute(self.0.db.pool())
        .await?;
        self.reload().await?;
        Ok(())
    }

    /// Replaces the manifest's spacing between requests; `None` restores it.
    #[tracing::instrument(skip_all, fields(connector = id))]
    pub async fn set_request_interval(
        &self,
        id: &str,
        millis: Option<u32>,
    ) -> Result<(), ConnectorsError> {
        self.entry(id)?;
        let range =
            claveso_connector::MIN_REQUEST_INTERVAL_MS..=claveso_connector::MAX_REQUEST_INTERVAL_MS;
        if millis.is_some_and(|millis| !range.contains(&millis)) {
            return Err(ConnectorsError::IntervalOutOfRange);
        }
        sqlx::query!(
            "UPDATE connectors SET min_interval_ms = ?2, updated_at = ?3 WHERE id = ?1",
            id,
            millis,
            now_ms(),
        )
        .with_operation("UPDATE", "connectors")
        .execute(self.0.db.pool())
        .await?;
        self.reload().await?;
        Ok(())
    }

    /// Validates and saves a connector's server settings.
    #[tracing::instrument(skip_all, fields(connector = id))]
    pub async fn set_server_config(
        &self,
        id: &str,
        input: &Map<String, Value>,
    ) -> Result<(), ConnectorsError> {
        let entry = self.entry(id)?;
        let manifest = entry.manifest();
        let values = manifest
            .server_config
            .validate(input)
            .map_err(ConnectorsError::Invalid)?;
        let secrets = self.secrets();
        let existing = sqlx::query_scalar!("SELECT secrets FROM connectors WHERE id = ?1", id,)
            .with_operation("SELECT", "connectors")
            .fetch_optional(self.0.db.pool())
            .await?
            .flatten();
        let blob = if values.secrets.is_empty() {
            existing
        } else {
            let mut stored = match (&secrets, &existing) {
                (Some(secrets), Some(blob)) => secrets
                    .decrypt(blob, id, Owner::Server)
                    .ok()
                    .and_then(|bytes| serde_json::from_slice::<Map<String, Value>>(&bytes).ok())
                    .unwrap_or_default(),
                _ => Map::new(),
            };
            for (key, value) in values.secrets {
                stored.insert(key, Value::String(value));
            }
            let secrets = self.require_secrets()?;
            let json = serde_json::to_vec(&stored).map_err(|_| SecretsError::Encrypt)?;
            Some(secrets.encrypt(&json, id, Owner::Server)?)
        };
        let config = serde_json::to_string(&values.public).map_err(|_| SecretsError::Encrypt)?;
        sqlx::query!(
            "UPDATE connectors SET config = ?2, secrets = ?3, updated_at = ?4 WHERE id = ?1",
            id,
            config,
            blob,
            now_ms(),
        )
        .with_operation("UPDATE", "connectors")
        .execute(self.0.db.pool())
        .await?;
        self.reload().await?;
        Ok(())
    }

    /// Moves one connector up or down in a capability order.
    #[tracing::instrument(skip_all, fields(capability = capability.as_str(), connector = id))]
    pub async fn move_in_order(
        &self,
        capability: Capability,
        id: &str,
        up: bool,
    ) -> Result<(), ConnectorsError> {
        let snapshot = self.snapshot();
        let mut order: Vec<String> = snapshot.order(capability).to_vec();
        let Some(index) = order.iter().position(|candidate| candidate == id) else {
            return Ok(());
        };
        let target = if up {
            index.saturating_sub(1)
        } else {
            (index + 1).min(order.len().saturating_sub(1))
        };
        order.swap(index, target);
        let mut tx = self.0.db.begin_write().await?;
        sqlx::query!(
            "DELETE FROM connector_order WHERE capability = ?1",
            capability.as_str(),
        )
        .with_operation("DELETE", "connector_order")
        .execute(&mut tx)
        .await?;
        for (position, connector_id) in order.iter().enumerate() {
            let position = i64::try_from(position).unwrap_or(i64::MAX);
            sqlx::query!(
                "INSERT INTO connector_order (capability, connector_id, position)
                 VALUES (?1, ?2, ?3)",
                capability.as_str(),
                connector_id,
                position,
            )
            .with_operation("INSERT", "connector_order")
            .execute(&mut tx)
            .await?;
        }
        tx.commit().await?;
        self.reload().await?;
        Ok(())
    }

    /// The user's linked accounts.
    #[tracing::instrument(skip_all, fields(user_id))]
    pub async fn connections(&self, user_id: i64) -> Result<Vec<Connection>, ConnectorsError> {
        let rows = sqlx::query!(
            "SELECT connector_id, external_name, settings, send_listens, status, linked_at, last_error
             FROM connector_accounts WHERE user_id = ?1",
            user_id,
        )
        .with_operation("SELECT", "connector_accounts")
        .fetch_all(self.0.db.pool())
        .await?;
        let has_key = self.secrets().is_some();
        let mut connections = Vec::new();
        for row in rows {
            let status = if row.status == "linked" && has_key {
                ConnectionStatus::Linked
            } else {
                ConnectionStatus::NeedsRelink
            };
            connections.push(Connection {
                connector_id: row.connector_id,
                external_name: row.external_name,
                status,
                send_listens: row.send_listens != 0,
                settings: serde_json::from_str(&row.settings)
                    .unwrap_or_else(|_| Value::Object(Map::new())),
                linked_at: row.linked_at,
                last_error: row.last_error,
            });
        }
        Ok(connections)
    }

    #[tracing::instrument(skip_all, err(level = "info"), fields(paused, resumed))]
    pub async fn check_credentials(&self) -> Result<(), sqlx::Error> {
        let Some(secrets) = self.secrets() else {
            return Ok(());
        };
        let rows = sqlx::query!(
            "SELECT user_id, connector_id, credentials, status FROM connector_accounts
             WHERE status IN ('linked', 'undecryptable')",
        )
        .with_operation("SELECT", "connector_accounts")
        .fetch_all(self.0.db.pool())
        .await?;
        let (mut paused, mut resumed) = (0_u64, 0_u64);
        for row in rows {
            let decrypts = secrets
                .decrypt(
                    &row.credentials,
                    &row.connector_id,
                    Owner::User(row.user_id),
                )
                .is_ok();
            match (row.status.as_str(), decrypts) {
                ("linked", false) => {
                    self.mark_undecryptable(row.user_id, &row.connector_id, &row.credentials)
                        .await?;
                    paused += 1;
                }
                ("undecryptable", true) => {
                    sqlx::query!(
                        "UPDATE connector_accounts SET status = 'linked', last_error = NULL
                         WHERE user_id = ?1 AND connector_id = ?2 AND status = 'undecryptable'",
                        row.user_id,
                        row.connector_id,
                    )
                    .with_operation("UPDATE", "connector_accounts")
                    .execute(self.0.db.pool())
                    .await?;
                    resumed += 1;
                }
                _ => {}
            }
        }
        let span = tracing::Span::current();
        span.record("paused", paused);
        span.record("resumed", resumed);
        Ok(())
    }

    async fn mark_undecryptable(
        &self,
        user_id: i64,
        connector_id: &str,
        credentials: &[u8],
    ) -> Result<(), sqlx::Error> {
        sqlx::query!(
            "UPDATE connector_accounts SET status = 'undecryptable', last_error = ?3
             WHERE user_id = ?1 AND connector_id = ?2 AND status = 'linked' AND credentials = ?4",
            user_id,
            connector_id,
            UNDECRYPTABLE,
            credentials,
        )
        .with_operation("UPDATE", "connector_accounts")
        .execute(self.0.db.pool())
        .await?;
        Ok(())
    }

    /// One linked account, when present.
    pub async fn connection(
        &self,
        user_id: i64,
        connector_id: &str,
    ) -> Result<Option<Connection>, ConnectorsError> {
        Ok(self
            .connections(user_id)
            .await?
            .into_iter()
            .find(|connection| connection.connector_id == connector_id))
    }

    /// Links a token account.
    #[tracing::instrument(skip_all, fields(user_id, connector = id))]
    pub async fn link_token(
        &self,
        user_id: i64,
        id: &str,
        token: &str,
    ) -> Result<Connection, ConnectorsError> {
        let entry = self.enabled_entry(id)?;
        if !matches!(entry.manifest().account, AccountKind::Token { .. }) {
            return Err(ConnectorsError::NotTokenAccount);
        }
        let token = token.trim();
        if token.is_empty() {
            return Err(ConnectorsError::Rejected(
                "The token must not be empty.".to_owned(),
            ));
        }
        let linker = entry
            .connector
            .account()
            .ok_or(ConnectorsError::NotTokenAccount)?;
        let cx = self.host(id, "account");
        let outcome = linker.validate_token(&cx, token).await;
        let outcome = self.observe(&cx, outcome);
        let remote = match outcome {
            Outcome::Found(value) => value,
            Outcome::Unauthorized => {
                return Err(ConnectorsError::Rejected(
                    "The service rejected this token.".to_owned(),
                ));
            }
            Outcome::NotFound => {
                return Err(ConnectorsError::Rejected(
                    "The service has no account for this token.".to_owned(),
                ));
            }
            Outcome::RetryLater { .. } => {
                return Err(ConnectorsError::Rejected(
                    "The service is unavailable; try again later.".to_owned(),
                ));
            }
            Outcome::Failed { reason } => return Err(ConnectorsError::Rejected(reason)),
        };
        self.store_link(user_id, id, &remote).await?;
        self.connection(user_id, id)
            .await?
            .ok_or(ConnectorsError::NotFound)
    }

    async fn store_link(
        &self,
        user_id: i64,
        id: &str,
        linked: &LinkedAccount,
    ) -> Result<(), ConnectorsError> {
        let secrets = self.require_secrets()?;
        let credentials =
            secrets.encrypt(linked.credentials.as_bytes(), id, Owner::User(user_id))?;
        sqlx::query!(
            "INSERT INTO connector_accounts
                (user_id, connector_id, external_name, credentials, settings, send_listens, status, linked_at, last_error)
             VALUES (?1, ?2, ?3, ?4, '{}', 1, 'linked', ?5, NULL)
             ON CONFLICT(user_id, connector_id) DO UPDATE SET
                external_name = excluded.external_name,
                credentials = excluded.credentials,
                status = 'linked',
                linked_at = excluded.linked_at,
                last_error = NULL",
            user_id,
            id,
            linked.external_name,
            credentials,
            now_ms(),
        )
        .with_operation("UPSERT", "connector_accounts")
        .execute(self.0.db.pool())
        .await?;
        Ok(())
    }

    /// Applies a partial update to a linked account.
    #[tracing::instrument(skip_all, fields(user_id, connector = id))]
    pub async fn update_connection(
        &self,
        user_id: i64,
        id: &str,
        request: &UpdateConnectionRequest,
    ) -> Result<Connection, ConnectorsError> {
        let entry = self.entry(id)?;
        let settings = match &request.settings {
            Some(settings) => {
                let input = settings.as_object().ok_or_else(|| {
                    ConnectorsError::Invalid(vec![ConfigFieldError {
                        key: "settings".to_owned(),
                        message: "must be an object".to_owned(),
                    }])
                })?;
                let values = entry
                    .manifest()
                    .user_config
                    .validate(input)
                    .map_err(ConnectorsError::Invalid)?;
                if !values.secrets.is_empty() {
                    return Err(ConnectorsError::Rejected(
                        "Secret user settings are not supported.".to_owned(),
                    ));
                }
                Some(serde_json::to_string(&values.public).map_err(|_| SecretsError::Encrypt)?)
            }
            None => None,
        };
        if let Some(token) = &request.token {
            self.link_token(user_id, id, token).await?;
        } else {
            self.connection(user_id, id)
                .await?
                .ok_or(ConnectorsError::NotFound)?;
        }
        let mut tx = self.0.db.begin_write().await?;
        if let Some(settings) = settings {
            sqlx::query!(
                "UPDATE connector_accounts SET settings = ?3
                 WHERE user_id = ?1 AND connector_id = ?2",
                user_id,
                id,
                settings,
            )
            .with_operation("UPDATE", "connector_accounts")
            .execute(&mut tx)
            .await?;
        }
        if let Some(send_listens) = request.send_listens {
            sqlx::query!(
                "UPDATE connector_accounts SET send_listens = ?3
                 WHERE user_id = ?1 AND connector_id = ?2",
                user_id,
                id,
                send_listens,
            )
            .with_operation("UPDATE", "connector_accounts")
            .execute(&mut tx)
            .await?;
        }
        tx.commit().await?;
        self.connection(user_id, id)
            .await?
            .ok_or(ConnectorsError::NotFound)
    }

    /// Removes a linked account and its queued listens.
    #[tracing::instrument(skip_all, fields(user_id, connector = id))]
    pub async fn unlink(&self, user_id: i64, id: &str) -> Result<bool, ConnectorsError> {
        let result = sqlx::query!(
            "DELETE FROM connector_accounts WHERE user_id = ?1 AND connector_id = ?2",
            user_id,
            id,
        )
        .with_operation("DELETE", "connector_accounts")
        .execute(self.0.db.pool())
        .await?;
        Ok(result.rows_affected() > 0)
    }

    /// Enabled connectors that accept listens, in registration order.
    pub fn listen_connectors(&self) -> Vec<String> {
        self.snapshot()
            .entries()
            .iter()
            .filter(|entry| entry.enabled() && entry.manifest().supports(Capability::Listens))
            .map(|entry| entry.manifest().id.clone())
            .collect()
    }

    /// One linked account ready to receive listens, or `None` when it cannot.
    #[tracing::instrument(skip_all, fields(user_id, connector = connector_id), err(level = "info"))]
    pub async fn listen_account(
        &self,
        user_id: i64,
        connector_id: &str,
    ) -> Result<Option<Account>, ConnectorsError> {
        let row = sqlx::query!(
            "SELECT external_name, credentials, settings, status
             FROM connector_accounts
             WHERE user_id = ?1 AND connector_id = ?2 AND send_listens = 1",
            user_id,
            connector_id,
        )
        .with_operation("SELECT", "connector_accounts")
        .fetch_optional(self.0.db.pool())
        .await?;
        let Some(row) = row.filter(|row| row.status == "linked") else {
            return Ok(None);
        };
        let Some(secrets) = self.secrets() else {
            return Ok(None);
        };
        let Ok(bytes) = secrets.decrypt(&row.credentials, connector_id, Owner::User(user_id))
        else {
            self.mark_undecryptable(user_id, connector_id, &row.credentials)
                .await?;
            return Ok(None);
        };
        let Ok(credentials) = String::from_utf8(bytes) else {
            self.mark_needs_relink(user_id, connector_id, "credentials are not text")
                .await?;
            return Ok(None);
        };
        Ok(Some(Account {
            external_name: row.external_name,
            credentials,
            settings: serde_json::from_str(&row.settings)
                .unwrap_or_else(|_| Value::Object(Map::new())),
        }))
    }

    /// Pauses a broken account until the user links it again.
    #[tracing::instrument(skip_all, fields(user_id, connector = connector_id))]
    pub async fn mark_needs_relink(
        &self,
        user_id: i64,
        connector_id: &str,
        reason: &str,
    ) -> Result<(), sqlx::Error> {
        sqlx::query!(
            "UPDATE connector_accounts SET status = 'needs_relink', last_error = ?3
             WHERE user_id = ?1 AND connector_id = ?2",
            user_id,
            connector_id,
            reason,
        )
        .with_operation("UPDATE", "connector_accounts")
        .execute(self.0.db.pool())
        .await?;
        Ok(())
    }

    /// Submits one batch through the connector's [`claveso_connector::ListenSink`].
    #[tracing::instrument(skip_all, fields(connector = connector_id, listens = listens.len()))]
    pub async fn submit_listens(
        &self,
        connector_id: &str,
        account: &Account,
        listens: &[Listen],
    ) -> Result<Outcome<ListenReport>, ConnectorsError> {
        let entry = self.enabled_entry(connector_id)?;
        let sink = entry
            .connector
            .listens()
            .ok_or(ConnectorsError::Unsupported("listens"))?;
        let cx = self.host(connector_id, "listens");
        let span = tracing::info_span!(
            "connector.call",
            connector = connector_id,
            capability = "listens"
        );
        let outcome = sink.submit(&cx, account, listens).instrument(span).await;
        Ok(self.observe(&cx, outcome))
    }

    /// Reports one track start through the connector's [`claveso_connector::ListenSink`], best effort.
    #[tracing::instrument(skip_all, fields(connector = connector_id, track = now_playing.track.title))]
    pub async fn now_playing(
        &self,
        connector_id: &str,
        account: &Account,
        now_playing: NowPlaying,
    ) -> Result<Outcome<()>, ConnectorsError> {
        let entry = self.enabled_entry(connector_id)?;
        let sink = entry
            .connector
            .listens()
            .ok_or(ConnectorsError::Unsupported("listens"))?;
        let cx = self.host(connector_id, "listens");
        let span = tracing::info_span!(
            "connector.call",
            connector = connector_id,
            capability = "listens"
        );
        let outcome = sink
            .now_playing(&cx, account, now_playing)
            .instrument(span)
            .await;
        Ok(self.observe(&cx, outcome))
    }

    /// Enabled lyrics sources, in the admin-configured order.
    #[must_use]
    pub fn lyrics_sources(&self) -> Vec<String> {
        self.snapshot()
            .sources(Capability::Lyrics)
            .iter()
            .map(|entry| entry.manifest().id.clone())
            .collect()
    }

    /// Enabled sources for one metadata capability, in the admin-configured order.
    #[must_use]
    pub fn metadata_sources(&self, capability: Capability) -> Vec<String> {
        self.snapshot()
            .sources(capability)
            .iter()
            .map(|entry| entry.manifest().id.clone())
            .collect()
    }

    /// Looks up an artist through one metadata source.
    #[tracing::instrument(skip_all, fields(connector = connector_id))]
    pub async fn artist_metadata(
        &self,
        connector_id: &str,
        query: ArtistQuery,
    ) -> Result<Outcome<ArtistMetadata>, ConnectorsError> {
        let entry = self.enabled_entry(connector_id)?;
        let source = entry
            .connector
            .metadata()
            .ok_or(ConnectorsError::Unsupported("artist metadata"))?;
        let cx = self.host(connector_id, "artist_metadata");
        let span = tracing::info_span!(
            "connector.call",
            connector = connector_id,
            capability = "artist_metadata"
        );
        let outcome = source.artist(&cx, query).instrument(span).await;
        Ok(self.observe(&cx, outcome))
    }

    /// Looks up an album through one metadata source.
    #[tracing::instrument(skip_all, fields(connector = connector_id))]
    pub async fn album_metadata(
        &self,
        connector_id: &str,
        query: AlbumQuery,
    ) -> Result<Outcome<AlbumMetadata>, ConnectorsError> {
        let entry = self.enabled_entry(connector_id)?;
        let source = entry
            .connector
            .metadata()
            .ok_or(ConnectorsError::Unsupported("album metadata"))?;
        let cx = self.host(connector_id, "album_metadata");
        let span = tracing::info_span!(
            "connector.call",
            connector = connector_id,
            capability = "album_metadata"
        );
        let outcome = source.album(&cx, query).instrument(span).await;
        Ok(self.observe(&cx, outcome))
    }

    /// Looks up album artwork candidates through one source.
    #[tracing::instrument(skip_all, fields(connector = connector_id))]
    pub async fn album_artwork(
        &self,
        connector_id: &str,
        query: ArtworkQuery,
    ) -> Result<Outcome<Vec<ArtworkCandidate>>, ConnectorsError> {
        let entry = self.enabled_entry(connector_id)?;
        let source = entry
            .connector
            .artwork()
            .ok_or(ConnectorsError::Unsupported("artwork"))?;
        let cx = self.host(connector_id, "artwork");
        let span = tracing::info_span!(
            "connector.call",
            connector = connector_id,
            capability = "artwork"
        );
        let outcome = source.album_artwork(&cx, query).instrument(span).await;
        Ok(self.observe(&cx, outcome))
    }

    #[tracing::instrument(skip_all, fields(connector = connector_id))]
    pub async fn artist_artwork(
        &self,
        connector_id: &str,
        query: ArtistLookup,
    ) -> Result<Outcome<Vec<ArtworkCandidate>>, ConnectorsError> {
        let entry = self.enabled_entry(connector_id)?;
        let source = entry
            .connector
            .artist_artwork()
            .ok_or(ConnectorsError::Unsupported("artist artwork"))?;
        let cx = self.host(connector_id, "artist_artwork");
        let span = tracing::info_span!(
            "connector.call",
            connector = connector_id,
            capability = "artist_artwork"
        );
        let outcome = source.artist_images(&cx, query).instrument(span).await;
        Ok(self.observe(&cx, outcome))
    }

    #[tracing::instrument(skip_all, fields(connector = connector_id))]
    pub async fn similar_artists(
        &self,
        connector_id: &str,
        artist: ArtistLookup,
    ) -> Result<Outcome<Vec<SimilarArtist>>, ConnectorsError> {
        let entry = self.enabled_entry(connector_id)?;
        let source = entry
            .connector
            .similarity()
            .ok_or(ConnectorsError::Unsupported("similarity"))?;
        let cx = self.host(connector_id, "similarity");
        let span = tracing::info_span!(
            "connector.call",
            connector = connector_id,
            capability = "similarity"
        );
        let outcome = source.similar_artists(&cx, artist).instrument(span).await;
        Ok(self.observe(&cx, outcome))
    }

    #[tracing::instrument(skip_all, fields(connector = connector_id))]
    pub async fn related_tracks(
        &self,
        connector_id: &str,
        seed: TrackSeed,
    ) -> Result<Outcome<Vec<RelatedTrack>>, ConnectorsError> {
        let entry = self.enabled_entry(connector_id)?;
        let source = entry
            .connector
            .similarity()
            .ok_or(ConnectorsError::Unsupported("similarity"))?;
        let cx = self.host(connector_id, "similarity");
        let span = tracing::info_span!(
            "connector.call",
            connector = connector_id,
            capability = "similarity"
        );
        let outcome = async {
            match seed {
                TrackSeed::Artist(artist) => source.top_tracks(&cx, artist).await,
                TrackSeed::Track(track) => source.similar_tracks(&cx, track).await,
            }
        }
        .instrument(span)
        .await;
        Ok(self.observe(&cx, outcome))
    }

    /// Downloads a URL a connector returned, through the same network gate.
    #[tracing::instrument(skip_all, fields(connector = connector_id))]
    pub async fn download_artwork(
        &self,
        connector_id: &str,
        capability: Capability,
        url: &str,
    ) -> Result<Outcome<HttpResponse>, ConnectorsError> {
        let entry = self.enabled_entry(connector_id)?;
        let span = tracing::info_span!(
            "connector.call",
            connector = connector_id,
            capability = capability.as_str(),
            http.response.status_code = tracing::field::Empty,
        );
        let started = Instant::now();
        let outcome = self
            .0
            .gate
            .request(
                connector_id,
                &entry.manifest().network.allowed_hosts,
                entry.request_interval(),
                entry.enabled(),
                HttpRequest::get(url),
            )
            .instrument(span.clone())
            .await;
        if let Outcome::Found(response) = &outcome {
            span.record("http.response.status_code", response.status);
        }
        self.0.metrics.connector_call(
            connector_id,
            capability.as_str(),
            outcome_label(&outcome),
            started.elapsed(),
        );
        Ok(outcome)
    }

    #[cfg(test)]
    pub fn script_network(&self, outcomes: Vec<Outcome<HttpResponse>>) {
        self.0.gate.script(outcomes);
    }

    /// Searches one source for lyrics candidates.
    #[tracing::instrument(skip_all, fields(connector = connector_id))]
    pub async fn search_lyrics(
        &self,
        connector_id: &str,
        query: LyricsQuery,
    ) -> Result<Outcome<Vec<ConnectorLyricsCandidate>>, ConnectorsError> {
        let entry = self.enabled_entry(connector_id)?;
        let source = entry
            .connector
            .lyrics()
            .ok_or(ConnectorsError::Unsupported("lyrics"))?;
        let cx = self.host(connector_id, "lyrics");
        let span = tracing::info_span!(
            "connector.call",
            connector = connector_id,
            capability = "lyrics"
        );
        let outcome = source.search(&cx, query).instrument(span).await;
        Ok(self.observe(&cx, outcome))
    }

    /// Fetches one lyrics candidate from a source.
    #[tracing::instrument(skip_all, fields(connector = connector_id, remote_id))]
    pub async fn fetch_lyrics(
        &self,
        connector_id: &str,
        remote_id: &str,
    ) -> Result<Outcome<ConnectorLyrics>, ConnectorsError> {
        let entry = self.enabled_entry(connector_id)?;
        let source = entry
            .connector
            .lyrics()
            .ok_or(ConnectorsError::Unsupported("lyrics"))?;
        let cx = self.host(connector_id, "lyrics");
        let span = tracing::info_span!(
            "connector.call",
            connector = connector_id,
            capability = "lyrics"
        );
        let outcome = source.fetch(&cx, remote_id).instrument(span).await;
        Ok(self.observe(&cx, outcome))
    }

    /// Builds the OAuth URL for a user.
    #[tracing::instrument(skip_all, fields(user_id, connector = id))]
    pub fn authorize(&self, user_id: i64, id: &str) -> Result<String, ConnectorsError> {
        let entry = self.enabled_entry(id)?;
        if !matches!(entry.manifest().account, AccountKind::OAuth) {
            return Err(ConnectorsError::NotOAuthAccount);
        }
        let public_url = self
            .0
            .public_url
            .clone()
            .ok_or(ConnectorsError::NoPublicUrl)?;
        let secrets = self.require_secrets()?;
        let state = secrets.sign_state(&StateClaims {
            user_id,
            connector_id: id.to_owned(),
            expires_ms: now_ms() + OAUTH_STATE_TTL_MS,
        })?;
        let callback = format!("{public_url}/account/connections/{id}/callback");
        let linker = entry
            .connector
            .account()
            .ok_or(ConnectorsError::NotOAuthAccount)?;
        let cx = self.host(id, "account");
        match linker.authorize_url(&cx, &state, &callback) {
            Outcome::Found(url) => Ok(url),
            Outcome::Failed { reason } => Err(ConnectorsError::Rejected(reason)),
            _ => Err(ConnectorsError::Rejected(
                "the connector could not build an authorization URL".to_owned(),
            )),
        }
    }

    /// Finishes an OAuth link with the code the service sent back.
    #[tracing::instrument(skip_all, fields(user_id, connector = id))]
    pub async fn complete_oauth(
        &self,
        id: &str,
        state: &str,
        code: &str,
    ) -> Result<(), ConnectorsError> {
        let entry = self.enabled_entry(id)?;
        if !matches!(entry.manifest().account, AccountKind::OAuth) {
            return Err(ConnectorsError::NotOAuthAccount);
        }
        let secrets = self.require_secrets()?;
        let now = now_ms();
        let claims = secrets.verify_state(state, now).map_err(|_| {
            ConnectorsError::Rejected("OAuth state is invalid or expired".to_owned())
        })?;
        if claims.connector_id != id {
            return Err(ConnectorsError::Rejected(
                "OAuth state belongs to another connector".to_owned(),
            ));
        }
        if !self.consume_state(state, claims.expires_ms, now) {
            return Err(ConnectorsError::Rejected(
                "OAuth state was already used".to_owned(),
            ));
        }
        let user_id = claims.user_id;
        tracing::Span::current().record("user_id", user_id);
        let linker = entry
            .connector
            .account()
            .ok_or(ConnectorsError::NotOAuthAccount)?;
        let cx = self.host(id, "account");
        let outcome = linker.complete_oauth(&cx, code).await;
        let outcome = self.observe(&cx, outcome);
        let remote = match outcome {
            Outcome::Found(value) => value,
            Outcome::Unauthorized => {
                return Err(ConnectorsError::Rejected(
                    "The service rejected the authorization.".to_owned(),
                ));
            }
            Outcome::NotFound => {
                return Err(ConnectorsError::Rejected(
                    "The service has no account for this authorization.".to_owned(),
                ));
            }
            Outcome::RetryLater { .. } => {
                return Err(ConnectorsError::Rejected(
                    "The service is unavailable; try again later.".to_owned(),
                ));
            }
            Outcome::Failed { reason } => return Err(ConnectorsError::Rejected(reason)),
        };
        self.store_link(user_id, id, &remote).await
    }

    fn consume_state(&self, state: &str, expires_ms: i64, now_ms: i64) -> bool {
        let mut used = self
            .0
            .used_states
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        used.retain(|_, expires| *expires >= now_ms);
        used.insert(state.to_owned(), expires_ms).is_none()
    }

    /// The host context for one capability call.
    fn host(&self, connector_id: &str, capability: &'static str) -> ConnectorHost {
        let snapshot = self.snapshot();
        let entry = snapshot.get(connector_id);
        let config = entry.map_or(Value::Null, |entry| entry.config().clone());
        let secrets = entry.map_or_else(
            || Arc::new(HashMap::new()),
            |entry| Arc::clone(&entry.secrets),
        );
        ConnectorHost {
            service: self.clone(),
            connector_id: connector_id.to_owned(),
            capability,
            config,
            secrets,
            last_host: Mutex::default(),
        }
    }

    fn cache_get(&self, connector_id: &str, key: &str) -> Option<Vec<u8>> {
        let mut cache = self.0.cache.lock().unwrap_or_else(PoisonError::into_inner);
        let entry = cache.get(&(connector_id.to_owned(), key.to_owned()))?;
        if entry.expires <= Instant::now() {
            cache.remove(&(connector_id.to_owned(), key.to_owned()));
            return None;
        }
        Some(entry.value.clone())
    }

    fn cache_put(&self, connector_id: &str, key: &str, value: Vec<u8>, ttl_secs: u64) {
        let mut cache = self.0.cache.lock().unwrap_or_else(PoisonError::into_inner);
        if cache.len() >= CACHE_MAX_ENTRIES {
            cache.retain(|_, entry| entry.expires > Instant::now());
        }
        if cache.len() >= CACHE_MAX_ENTRIES {
            cache.clear();
        }
        cache.insert(
            (connector_id.to_owned(), key.to_owned()),
            CacheEntry {
                expires: Instant::now() + Duration::from_secs(ttl_secs),
                value,
            },
        );
    }
}

struct ConnectorHost {
    service: ConnectorsService,
    connector_id: String,
    capability: &'static str,
    config: Value,
    secrets: Arc<HashMap<String, String>>,
    last_host: Mutex<Option<String>>,
}

#[async_trait]
impl Host for ConnectorHost {
    async fn http(&self, request: HttpRequest) -> Outcome<HttpResponse> {
        let snapshot = self.service.snapshot();
        let Some(entry) = snapshot.get(&self.connector_id) else {
            return failed("connector is not registered");
        };
        *self
            .last_host
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = reqwest::Url::parse(&request.url)
            .ok()
            .and_then(|url| url.host_str().map(str::to_owned));
        let span = tracing::info_span!(
            "connector.call",
            connector = %self.connector_id,
            capability = self.capability,
            http.response.status_code = tracing::field::Empty,
        );
        let started = Instant::now();
        let outcome = self
            .service
            .0
            .gate
            .request(
                &self.connector_id,
                &entry.manifest().network.allowed_hosts,
                entry.request_interval(),
                entry.enabled(),
                request,
            )
            .instrument(span.clone())
            .await;
        if let Outcome::Found(response) = &outcome {
            span.record("http.response.status_code", response.status);
        }
        self.service.0.metrics.connector_call(
            &self.connector_id,
            self.capability,
            outcome_label(&outcome),
            started.elapsed(),
        );
        outcome
    }

    fn server_config(&self) -> &Value {
        &self.config
    }

    fn server_secret(&self, key: &str) -> Option<String> {
        self.secrets.get(key).cloned()
    }

    async fn cache_get(&self, key: &str) -> Option<Vec<u8>> {
        self.service.cache_get(&self.connector_id, key)
    }

    async fn cache_put(&self, key: &str, value: Vec<u8>, ttl_secs: u64) {
        self.service
            .cache_put(&self.connector_id, key, value, ttl_secs);
    }

    fn log(&self, level: LogLevel, message: &str) {
        match level {
            LogLevel::Warn => {
                tracing::warn!(connector = self.connector_id, "{message}");
            }
            LogLevel::Error => {
                tracing::error!(connector = self.connector_id, "{message}");
                self.service.0.gate.note_error(&self.connector_id, message);
            }
            LogLevel::Debug => {
                tracing::debug!(connector = self.connector_id, "{message}");
            }
        }
    }
}

fn failed(reason: &str) -> Outcome<HttpResponse> {
    Outcome::Failed {
        reason: reason.to_owned(),
    }
}

pub(crate) fn outcome_label<T>(outcome: &Outcome<T>) -> &'static str {
    match outcome {
        Outcome::Found(_) => "found",
        Outcome::NotFound => "not_found",
        Outcome::RetryLater { .. } => "retry_later",
        Outcome::Unauthorized => "unauthorized",
        Outcome::Failed { .. } => "failed",
    }
}

/// Checks that a connector's stored settings can be used before enabling it.
fn validate_stored_config(entry: &Entry) -> Result<(), ConnectorsError> {
    let mut input = entry.config().as_object().cloned().unwrap_or_default();
    for field in &entry.manifest().server_config.fields {
        if field.kind == ConfigFieldKind::Secret && entry.has_secret(&field.key) {
            input.insert(field.key.clone(), Value::String("<stored>".to_owned()));
        }
    }
    entry
        .manifest()
        .server_config
        .validate(&input)
        .map_err(ConnectorsError::Invalid)?;
    Ok(())
}

/// One connector setting rendered as a generic form input.
pub(crate) struct ConfigFieldView {
    pub(crate) key: String,
    pub(crate) label: String,
    pub(crate) help: Option<String>,
    pub(crate) kind: &'static str,
    pub(crate) value: String,
    pub(crate) checked: bool,
    pub(crate) required: bool,
    pub(crate) min: Option<i64>,
    pub(crate) max: Option<i64>,
    pub(crate) options: Vec<ConfigOptionView>,
    pub(crate) secret_stored: bool,
}

/// One option of a select setting.
pub(crate) struct ConfigOptionView {
    pub(crate) value: String,
    pub(crate) label: String,
    pub(crate) selected: bool,
}

fn config_field_kind(kind: &ConfigFieldKind) -> &'static str {
    match kind {
        ConfigFieldKind::Text => "text",
        ConfigFieldKind::Secret => "secret",
        ConfigFieldKind::Bool => "bool",
        ConfigFieldKind::Integer { .. } => "integer",
        ConfigFieldKind::Select { .. } => "select",
        ConfigFieldKind::Url => "url",
    }
}

fn config_value_text(value: Option<&Value>) -> String {
    match value {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Bool(flag)) => flag.to_string(),
        Some(Value::Number(number)) => number.to_string(),
        _ => String::new(),
    }
}

/// Builds the generic form fields for a config schema and its stored values.
pub(crate) fn config_field_views(
    schema: &claveso_connector::ConfigSchema,
    values: Option<&Value>,
    secret_stored: impl Fn(&str) -> bool,
) -> Vec<ConfigFieldView> {
    schema
        .fields
        .iter()
        .map(|field| {
            let raw = values
                .and_then(|values| values.get(&field.key))
                .or(field.default.as_ref());
            let (value, checked) = match &field.kind {
                ConfigFieldKind::Bool => {
                    (String::new(), raw.and_then(Value::as_bool).unwrap_or(false))
                }
                ConfigFieldKind::Secret => (String::new(), false),
                _ => (config_value_text(raw), false),
            };
            let (min, max, options) = match &field.kind {
                ConfigFieldKind::Integer { min, max } => (*min, *max, Vec::new()),
                ConfigFieldKind::Select { options } => (
                    None,
                    None,
                    options
                        .iter()
                        .map(|option| ConfigOptionView {
                            value: option.value.clone(),
                            label: option.label.clone(),
                            selected: raw.and_then(Value::as_str) == Some(option.value.as_str()),
                        })
                        .collect(),
                ),
                _ => (None, None, Vec::new()),
            };
            ConfigFieldView {
                key: field.key.clone(),
                label: field.label.clone(),
                help: field.help.clone(),
                kind: config_field_kind(&field.kind),
                value,
                checked,
                required: field.required,
                min,
                max,
                options,
                secret_stored: secret_stored(&field.key),
            }
        })
        .collect()
}

/// Builds a settings object from raw HTML form pairs, typed by the schema.
pub fn config_form_values(
    schema: &claveso_connector::ConfigSchema,
    fields: &[(String, String)],
) -> Map<String, Value> {
    let mut values = Map::new();
    for field in &schema.fields {
        let value = |key: &str| {
            fields
                .iter()
                .find(|(name, _)| name == key)
                .map(|(_, value)| value.as_str())
        };
        match &field.kind {
            claveso_connector::ConfigFieldKind::Bool => {
                let checked = fields.iter().any(|(name, value)| {
                    name == &field.key && matches!(value.as_str(), "true" | "on" | "1")
                });
                values.insert(field.key.clone(), Value::Bool(checked));
            }
            claveso_connector::ConfigFieldKind::Secret => {
                if let Some(value) = value(&field.key).filter(|value| !value.is_empty()) {
                    values.insert(field.key.clone(), Value::String(value.to_owned()));
                }
            }
            claveso_connector::ConfigFieldKind::Integer { .. } => {
                if let Some(value) = value(&field.key).filter(|value| !value.is_empty()) {
                    if let Ok(number) = value.trim().parse::<i64>() {
                        values.insert(field.key.clone(), Value::from(number));
                    } else {
                        values.insert(field.key.clone(), Value::String(value.to_owned()));
                    }
                }
            }
            _ => {
                if let Some(value) = value(&field.key) {
                    values.insert(field.key.clone(), Value::String(value.to_owned()));
                }
            }
        }
    }
    values
}

fn api_capability(capability: Capability) -> ApiCapability {
    match capability {
        Capability::Listens => ApiCapability::Listens,
        Capability::Lyrics => ApiCapability::Lyrics,
        Capability::ArtistMetadata => ApiCapability::ArtistMetadata,
        Capability::AlbumMetadata => ApiCapability::AlbumMetadata,
        Capability::Artwork => ApiCapability::Artwork,
        Capability::ArtistArtwork => ApiCapability::ArtistArtwork,
        Capability::Similarity => ApiCapability::Similarity,
    }
}

fn api_account_kind(account: &AccountKind) -> ConnectorAccountKind {
    match account {
        AccountKind::None => ConnectorAccountKind::None,
        AccountKind::Token { help } => ConnectorAccountKind::Token { help: help.clone() },
        AccountKind::OAuth => ConnectorAccountKind::OAuth,
    }
}

fn api_field(field: &claveso_connector::ConfigField) -> ConnectorField {
    ConnectorField {
        key: field.key.clone(),
        label: field.label.clone(),
        help: field.help.clone(),
        kind: match &field.kind {
            claveso_connector::ConfigFieldKind::Text => ConnectorFieldKind::Text,
            claveso_connector::ConfigFieldKind::Secret => ConnectorFieldKind::Secret,
            claveso_connector::ConfigFieldKind::Bool => ConnectorFieldKind::Bool,
            claveso_connector::ConfigFieldKind::Integer { min, max } => {
                ConnectorFieldKind::Integer {
                    min: *min,
                    max: *max,
                }
            }
            claveso_connector::ConfigFieldKind::Select { options } => ConnectorFieldKind::Select {
                options: options
                    .iter()
                    .map(|option| ConnectorOption {
                        value: option.value.clone(),
                        label: option.label.clone(),
                    })
                    .collect(),
            },
            claveso_connector::ConfigFieldKind::Url => ConnectorFieldKind::Url,
        },
        required: field.required,
        default: field.default.clone(),
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use axum::Router;
    use axum::http::StatusCode;

    use super::*;
    use crate::config::Config;
    use crate::settings::Settings;
    use crate::state::AppState;
    use crate::testing::TempDir;
    use crate::web::tests::{cookie, get_with, location, post_form, send};

    async fn signed_in_state() -> (Router, AppState, TempDir, String) {
        signed_in_state_with(Config::default()).await
    }

    async fn signed_in_state_with(mut config: Config) -> (Router, AppState, TempDir, String) {
        let dir = TempDir::new();
        config.connectors.outbound = true;
        let state = AppState::new(
            config,
            Settings::default(),
            Database::open_in_memory().await.unwrap(),
        );
        state.connectors().init_secrets(Path::new(dir.path()));
        state.connectors().reload().await.unwrap();
        let code = state.auth().setup_code().to_owned();
        let app = crate::http::build_router(state.clone()).unwrap();
        let body = format!("setup_code={code}&username=root&password=password1");
        let (_, headers, _) = send(&app, post_form("/setup", &body, None)).await;
        let cookie = cookie(&headers);
        (app, state, dir, cookie)
    }

    async fn enable(app: &Router, cookie: &str) {
        enable_connector(app, cookie, "fake").await;
    }

    async fn enable_connector(app: &Router, cookie: &str, id: &str) {
        let (status, _, _) = send(
            app,
            post_form(
                &format!("/admin/connectors/{id}/toggle"),
                "enabled=true",
                Some(cookie),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::SEE_OTHER);
    }

    async fn user_id(state: &AppState) -> i64 {
        state.auth().list_users().await.unwrap()[0].id
    }

    #[tokio::test]
    async fn enabling_a_connector_publishes_it_and_persists() {
        let (app, state, _dir, cookie) = signed_in_state().await;
        let (_, _, page) = send(&app, get_with("/admin/connectors", Some(&cookie))).await;
        assert!(page.contains("Fake connector"), "{page}");

        enable(&app, &cookie).await;
        let snapshot = state.connectors().snapshot();
        let entry = snapshot.get("fake").unwrap();
        assert!(entry.enabled());

        let (_, _, page) = send(&app, get_with("/admin/connectors", Some(&cookie))).await;
        assert!(page.contains("enabled"), "{page}");

        assert_eq!(state.server_info().connectors.len(), 1);
        assert_eq!(state.server_info().connectors[0].id, "fake");

        state.connectors().reload().await.unwrap();
        assert!(
            state.connectors().snapshot().get("fake").unwrap().enabled(),
            "the choice survives a reload"
        );
    }

    #[tokio::test]
    async fn an_admin_overrides_and_restores_the_request_interval() {
        let (app, state, _dir, cookie) = signed_in_state().await;
        let interval = |state: &AppState| {
            let snapshot = state.connectors().snapshot();
            let entry = snapshot.get("fake").unwrap();
            (entry.interval_override(), entry.request_interval())
        };
        let post =
            |body: &'static str| post_form("/admin/connectors/fake/interval", body, Some(&cookie));
        assert_eq!(interval(&state), (None, Duration::from_millis(200)));

        let (status, _, _) = send(&app, post("min_interval_ms=1500")).await;
        assert_eq!(status, StatusCode::SEE_OTHER);
        state.connectors().reload().await.unwrap();
        assert_eq!(
            interval(&state),
            (Some(1500), Duration::from_millis(1500)),
            "the override survives a reload"
        );
        let (_, _, page) = send(&app, get_with("/admin/connectors", Some(&cookie))).await;
        assert!(page.contains("value=\"1500\""), "{page}");

        for body in [
            "min_interval_ms=100",
            "min_interval_ms=10001",
            "min_interval_ms=fast",
        ] {
            let (status, _, page) = send(&app, post(body)).await;
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
            assert!(page.contains("between 200 and 10000 ms"), "{page}");
        }
        assert_eq!(
            interval(&state).0,
            Some(1500),
            "a refused value changes nothing"
        );

        let (status, _, _) = send(&app, post("min_interval_ms=")).await;
        assert_eq!(status, StatusCode::SEE_OTHER);
        assert_eq!(interval(&state), (None, Duration::from_millis(200)));
    }

    #[tokio::test]
    async fn server_settings_split_secrets_and_keep_defaults() {
        let (app, state, _dir, cookie) = signed_in_state().await;
        let body =
            "greeting=hi&token=shh&enabled=true&limit=5&mode=b&endpoint=https://example.invalid/x";
        let (status, _, _) = send(
            &app,
            post_form("/admin/connectors/fake/config", body, Some(&cookie)),
        )
        .await;
        assert_eq!(status, StatusCode::SEE_OTHER);

        let snapshot = state.connectors().snapshot();
        let entry = snapshot.get("fake").unwrap();
        assert_eq!(entry.config()["greeting"], serde_json::json!("hi"));
        assert_eq!(entry.config()["limit"], serde_json::json!(5));
        assert_eq!(entry.config()["mode"], serde_json::json!("b"));
        assert!(entry.has_secret("token"));
        assert!(!entry.secret_error());

        let host = state.connectors().host("fake", "account");
        assert_eq!(host.server_config()["limit"], serde_json::json!(5));
        assert_eq!(host.server_secret("token").as_deref(), Some("shh"));

        state.connectors().reload().await.unwrap();
        assert!(
            !state
                .connectors()
                .snapshot()
                .get("fake")
                .unwrap()
                .secret_error(),
            "the same key decrypts the stored secret"
        );

        let (status, _, page) = send(
            &app,
            post_form(
                "/admin/connectors/fake/config",
                "greeting=hi&limit=1000&mode=b",
                Some(&cookie),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert!(page.contains("limit"), "{page}");
    }

    #[tokio::test]
    async fn token_link_survives_a_reload_and_unlinks() {
        let (app, state, _dir, cookie) = signed_in_state().await;
        let user = user_id(&state).await;
        enable(&app, &cookie).await;

        let (status, headers, _) = send(
            &app,
            post_form(
                "/account/connections/fake/link",
                "token=offline",
                Some(&cookie),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::SEE_OTHER);
        assert_eq!(location(&headers), "/account/connections?linked=true");

        let connection = state.connectors().connections(user).await.unwrap();
        assert_eq!(connection.len(), 1);
        assert_eq!(connection[0].connector_id, "fake");
        assert_eq!(connection[0].status, ConnectionStatus::Linked);
        assert!(connection[0].send_listens);

        state.connectors().reload().await.unwrap();
        assert_eq!(state.connectors().connections(user).await.unwrap().len(), 1);

        let (status, _, _) = send(
            &app,
            post_form(
                "/account/connections/fake/listens",
                "send_listens=false",
                Some(&cookie),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::SEE_OTHER);
        assert!(!state.connectors().connections(user).await.unwrap()[0].send_listens);

        let (_, _, page) = send(&app, get_with("/account/connections", Some(&cookie))).await;
        assert!(page.contains("linked"), "{page}");

        let (status, _, _) = send(
            &app,
            post_form("/account/connections/fake/unlink", "", Some(&cookie)),
        )
        .await;
        assert_eq!(status, StatusCode::SEE_OTHER);
        assert_eq!(
            state.connectors().connections(user).await.unwrap(),
            Vec::<claveso_protocol::Connection>::new()
        );
    }

    #[tokio::test]
    async fn a_linked_account_stays_visible_when_its_connector_is_disabled() {
        let (app, _state, _dir, cookie) = signed_in_state().await;
        enable(&app, &cookie).await;
        send(
            &app,
            post_form(
                "/account/connections/fake/link",
                "token=offline",
                Some(&cookie),
            ),
        )
        .await;
        let (status, _, _) = send(
            &app,
            post_form(
                "/admin/connectors/fake/toggle",
                "enabled=false",
                Some(&cookie),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::SEE_OTHER);

        let (_, _, page) = send(&app, get_with("/account/connections", Some(&cookie))).await;
        assert!(page.contains("Fake connector"), "{page}");
        assert!(page.contains("disabled"), "{page}");
        assert!(page.contains("/account/connections/fake/unlink"), "{page}");
    }

    #[tokio::test]
    async fn token_linking_trims_surrounding_space() {
        let (app, state, _dir, cookie) = signed_in_state().await;
        let user = user_id(&state).await;
        enable(&app, &cookie).await;

        state
            .connectors()
            .link_token(user, "fake", " offline ")
            .await
            .unwrap();
        assert_eq!(state.connectors().connections(user).await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn the_right_key_resumes_accounts_another_key_paused() {
        let (app, state, dir, cookie) = signed_in_state().await;
        let user = user_id(&state).await;
        enable(&app, &cookie).await;
        state
            .connectors()
            .link_token(user, "fake", "offline")
            .await
            .unwrap();

        let other = TempDir::new();
        state.connectors().init_secrets(Path::new(other.path()));
        state.connectors().check_credentials().await.unwrap();
        assert!(
            state
                .connectors()
                .listen_account(user, "fake")
                .await
                .unwrap()
                .is_none()
        );
        let connection = &state.connectors().connections(user).await.unwrap()[0];
        assert_eq!(connection.status, ConnectionStatus::NeedsRelink);
        assert_eq!(connection.last_error.as_deref(), Some(UNDECRYPTABLE));

        state.connectors().init_secrets(Path::new(dir.path()));
        state.connectors().check_credentials().await.unwrap();
        let connection = &state.connectors().connections(user).await.unwrap()[0];
        assert_eq!(connection.status, ConnectionStatus::Linked);
        assert_eq!(connection.last_error, None);
        assert!(
            state
                .connectors()
                .listen_account(user, "fake")
                .await
                .unwrap()
                .is_some()
        );
    }

    #[tokio::test]
    async fn a_rejected_account_stays_paused_after_a_credentials_check() {
        let (app, state, _dir, cookie) = signed_in_state().await;
        let user = user_id(&state).await;
        enable(&app, &cookie).await;
        state
            .connectors()
            .link_token(user, "fake", "offline")
            .await
            .unwrap();
        state
            .connectors()
            .mark_needs_relink(user, "fake", "the service rejected the credentials")
            .await
            .unwrap();

        state.connectors().check_credentials().await.unwrap();
        assert_eq!(
            state.connectors().connections(user).await.unwrap()[0].status,
            ConnectionStatus::NeedsRelink
        );
    }

    #[tokio::test]
    async fn connector_api_lists_schemas_and_connections() {
        let (app, _state, _dir, cookie) = signed_in_state().await;
        enable(&app, &cookie).await;

        let (status, _, page) = send(&app, get_with("/api/v1/connectors", Some(&cookie))).await;
        // A web cookie is not a Bearer token.
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert!(page.contains("unauthorized"));

        let sign_in = axum::http::Request::post("/api/v1/auth/sign-in")
            .header(axum::http::header::CONTENT_TYPE, "application/json")
            .extension(axum::extract::ConnectInfo(std::net::SocketAddr::from((
                [192, 0, 2, 1],
                5000,
            ))))
            .body(axum::body::Body::from(
                r#"{"username":"root","password":"password1","device_name":"test"}"#,
            ))
            .unwrap();
        let (status, _, body) = send(&app, sign_in).await;
        assert_eq!(status, StatusCode::OK);
        let envelope: claveso_protocol::ApiResponse<claveso_protocol::SignInResponse> =
            serde_json::from_str(&body).unwrap();
        let token = envelope.data.token;

        let request = axum::http::Request::get("/api/v1/connectors")
            .header(axum::http::header::AUTHORIZATION, format!("Bearer {token}"))
            .body(axum::body::Body::empty())
            .unwrap();
        let (status, _, body) = send(&app, request).await;
        assert_eq!(status, StatusCode::OK);
        let envelope: claveso_protocol::ApiResponse<Vec<claveso_protocol::ConnectorInfo>> =
            serde_json::from_str(&body).unwrap();
        assert_eq!(envelope.data.len(), 1);
        assert_eq!(envelope.data[0].id, "fake");
        assert_ne!(envelope.data[0].user_config, Vec::new());
    }

    async fn submit_scripted(state: &AppState, listen_outcome: &str) -> Outcome<ListenReport> {
        let mut config = serde_json::Map::new();
        config.insert(
            "listen_outcome".to_owned(),
            serde_json::json!(listen_outcome),
        );
        state
            .connectors()
            .set_server_config("fake", &config)
            .await
            .unwrap();
        let user = user_id(state).await;
        state
            .connectors()
            .link_token(user, "fake", "offline")
            .await
            .unwrap();
        let account = state
            .connectors()
            .listen_account(user, "fake")
            .await
            .unwrap()
            .unwrap();
        let listen = claveso_connector::Listen {
            track: claveso_connector::TrackRef {
                title: "Song".to_owned(),
                artist: "Artist".to_owned(),
                album: None,
                duration_ms: 200_000,
                musicbrainz_recording_id: None,
                isrc: None,
                track_number: None,
            },
            listened_at_ms: crate::db::now_ms(),
            listened_ms: 120_000,
        };
        state
            .connectors()
            .submit_listens("fake", &account, &[listen])
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn a_connector_throttling_its_call_cools_it_down() {
        let (app, state, _dir, cookie) = signed_in_state().await;
        enable(&app, &cookie).await;
        let outcome = submit_scripted(&state, "retry").await;
        assert!(matches!(outcome, Outcome::RetryLater { .. }));
        assert!(
            state
                .connectors()
                .health("fake")
                .cooldown_until_ms
                .is_some(),
            "the connector must cool down after RetryLater"
        );
    }

    #[tokio::test]
    async fn a_throttled_call_pauses_only_the_last_host_it_used() {
        let (app, state, _dir, cookie) = signed_in_state().await;
        enable(&app, &cookie).await;
        let service = state.connectors();
        let answer = Outcome::Found(HttpResponse {
            status: 200,
            headers: Vec::new(),
            body: Vec::new(),
        });
        service.0.gate.script(vec![answer.clone(), answer]);
        let cx = service.host("fake", "listens");
        for url in ["https://cdn.example.com/a", "https://api.example.com/b"] {
            let response = cx.http(HttpRequest::get(url)).await;
            assert!(matches!(response, Outcome::Found(_)), "{response:?}");
        }
        let _ = service.observe(&cx, Outcome::<()>::RetryLater { after_secs: 60 });
        let gate = &service.0.gate;
        assert!(gate.cooldown("fake", "api.example.com").is_some());
        assert!(gate.cooldown("fake", "cdn.example.com").is_none());
    }

    #[tokio::test]
    async fn a_failed_call_shows_in_connector_health_and_keeps_the_account() {
        let (app, state, _dir, cookie) = signed_in_state().await;
        enable(&app, &cookie).await;
        let outcome = submit_scripted(&state, "failed").await;
        assert!(matches!(outcome, Outcome::Failed { .. }));
        assert_eq!(
            state.connectors().health("fake").last_error.as_deref(),
            Some("scripted failure")
        );
        let user = user_id(&state).await;
        assert_eq!(
            state.connectors().connections(user).await.unwrap()[0].status,
            ConnectionStatus::Linked
        );
        let (_, _, page) = send(&app, get_with("/admin/connectors", Some(&cookie))).await;
        assert!(page.contains("Last error at "), "{page}");
        assert!(page.contains("scripted failure"), "{page}");
        assert!(!page.contains("Last success"), "{page}");
    }

    #[tokio::test]
    async fn a_connector_error_log_shows_in_its_health() {
        let (_app, state, _dir, _cookie) = signed_in_state().await;
        state
            .connectors()
            .host("fake", "listens")
            .log(LogLevel::Error, "Last.fm error 10: Invalid API key");
        let health = state.connectors().health("fake");
        assert_eq!(
            health.last_error.as_deref(),
            Some("Last.fm error 10: Invalid API key")
        );
        assert!(health.last_error_ms.is_some());
    }

    #[tokio::test]
    async fn a_stale_decrypt_failure_never_pauses_a_fresh_link() {
        let (app, state, _dir, cookie) = signed_in_state().await;
        let user = user_id(&state).await;
        enable(&app, &cookie).await;
        state
            .connectors()
            .link_token(user, "fake", "offline")
            .await
            .unwrap();
        state
            .connectors()
            .mark_undecryptable(user, "fake", b"credentials read before the relink")
            .await
            .unwrap();
        assert_eq!(
            state.connectors().connections(user).await.unwrap()[0].status,
            ConnectionStatus::Linked
        );
    }

    #[tokio::test]
    async fn an_enabled_oauth_connector_warns_about_the_missing_public_url() {
        let (app, _state, _dir, cookie) = signed_in_state().await;
        enable_connector(&app, &cookie, "oauth-fake").await;
        let (_, _, page) = send(&app, get_with("/admin/connectors", Some(&cookie))).await;
        assert!(page.contains("server.public_url"), "{page}");
    }

    #[tokio::test]
    async fn an_enabled_oauth_connector_is_quiet_with_a_public_url() {
        let mut config = Config::default();
        config.server.public_url = Some("https://music.example".to_owned());
        let (app, _state, _dir, cookie) = signed_in_state_with(config).await;
        enable_connector(&app, &cookie, "oauth-fake").await;
        let (_, _, page) = send(&app, get_with("/admin/connectors", Some(&cookie))).await;
        assert!(!page.contains("server.public_url"), "{page}");
    }

    async fn oauth_callback(connector: &str) -> (Router, AppState, TempDir, String, i64) {
        let mut config = Config::default();
        config.server.public_url = Some("https://music.example".to_owned());
        let (app, state, dir, cookie) = signed_in_state_with(config).await;
        enable_connector(&app, &cookie, "oauth-fake").await;
        let user = user_id(&state).await;
        let url = state.connectors().authorize(user, "oauth-fake").unwrap();
        let state_token = url.rsplit('/').next().unwrap();
        let callback = format!("/account/connections/{connector}/callback/{state_token}");
        (app, state, dir, callback, user)
    }

    #[tokio::test]
    async fn an_oauth_callback_accepts_a_token_instead_of_a_code() {
        let (app, state, _dir, callback, user) = oauth_callback("oauth-fake").await;
        let (status, _, page) = send(&app, get_with(&format!("{callback}?token=abc"), None)).await;
        assert_eq!(status, StatusCode::OK);
        assert!(page.contains("Account linked"), "{page}");
        let connections = state.connectors().connections(user).await.unwrap();
        assert_eq!(connections.len(), 1);
        assert_eq!(connections[0].connector_id, "oauth-fake");
    }

    #[tokio::test]
    async fn an_oauth_callback_without_the_cookie_links_the_signed_user() {
        let (app, state, _dir, callback, user) = oauth_callback("oauth-fake").await;
        let (status, headers, page) =
            send(&app, get_with(&format!("{callback}?code=abc"), None)).await;
        assert_eq!(status, StatusCode::OK, "{headers:?}");
        assert!(
            page.contains(r#"content="0;url=/account/connections?linked=true""#),
            "{page}"
        );
        assert_eq!(
            state.connectors().connections(user).await.unwrap()[0].status,
            ConnectionStatus::Linked
        );
    }

    #[tokio::test]
    async fn an_oauth_state_works_only_once() {
        let (app, state, _dir, callback, user) = oauth_callback("oauth-fake").await;
        send(&app, get_with(&format!("{callback}?code=first"), None)).await;
        state.connectors().unlink(user, "oauth-fake").await.unwrap();

        let (_, _, page) = send(&app, get_with(&format!("{callback}?code=second"), None)).await;
        assert!(page.contains("Linking failed"), "{page}");
        assert_eq!(
            state.connectors().connections(user).await.unwrap(),
            Vec::<claveso_protocol::Connection>::new()
        );
    }

    #[tokio::test]
    async fn an_oauth_state_cannot_link_another_connector() {
        let (app, state, _dir, callback, user) = oauth_callback("fake").await;
        let (_, _, page) = send(&app, get_with(&format!("{callback}?code=abc"), None)).await;
        assert!(page.contains("Linking failed"), "{page}");
        assert_eq!(
            state.connectors().connections(user).await.unwrap(),
            Vec::<claveso_protocol::Connection>::new()
        );
    }
}

#[cfg(test)]
mod lookup_tests {
    use super::*;

    async fn verdict(results: &[Lookup]) -> bool {
        lookup_all(results.to_vec(), std::future::ready).await
    }

    #[tokio::test]
    async fn a_pass_survives_stray_failures_but_not_throttling_or_a_broken_connector() {
        let mut batch = vec![Lookup::Clean; 20];
        assert!(verdict(&batch).await);
        batch[3] = Lookup::Failed;
        assert!(verdict(&batch).await, "one timeout keeps the pass going");
        batch[7] = Lookup::Throttled;
        assert!(!verdict(&batch).await, "a cooldown ends the run");
        let broken: Vec<Lookup> = (0..20)
            .map(|i| {
                if i < 10 {
                    Lookup::Failed
                } else {
                    Lookup::Clean
                }
            })
            .collect();
        assert!(!verdict(&broken).await, "half failing ends the run");
    }
}

#[cfg(test)]
mod stored_config_tests {
    use std::sync::Arc;

    use claveso_connector::{ConfigField, ConfigFieldKind, ConfigSchema, NetworkPolicy};
    use serde_json::{Map, Value};

    use super::*;

    struct StrictConnector {
        manifest: Manifest,
    }

    impl Connector for StrictConnector {
        fn manifest(&self) -> &Manifest {
            &self.manifest
        }
    }

    fn strict_manifest() -> Manifest {
        Manifest {
            id: "strict".to_owned(),
            name: "Strict".to_owned(),
            version: "0.1.0".to_owned(),
            api_version: claveso_connector::CONNECTOR_API_VERSION,
            description: String::new(),
            homepage: None,
            capabilities: Vec::new(),
            network: NetworkPolicy {
                allowed_hosts: Vec::new(),
                min_interval_ms: claveso_connector::MIN_REQUEST_INTERVAL_MS,
            },
            server_config: ConfigSchema {
                fields: vec![
                    ConfigField {
                        key: "endpoint".to_owned(),
                        label: "Endpoint".to_owned(),
                        help: None,
                        kind: ConfigFieldKind::Text,
                        required: true,
                        default: None,
                    },
                    ConfigField {
                        key: "token".to_owned(),
                        label: "Token".to_owned(),
                        help: None,
                        kind: ConfigFieldKind::Secret,
                        required: true,
                        default: None,
                    },
                ],
            },
            user_config: ConfigSchema { fields: Vec::new() },
            account: AccountKind::None,
        }
    }

    fn strict_entry(config: Value, secret_keys: Vec<String>) -> Entry {
        let secrets = secret_keys
            .into_iter()
            .map(|key| (key, "secret".to_owned()))
            .collect();
        Entry {
            connector: Arc::new(StrictConnector {
                manifest: strict_manifest(),
            }),
            enabled: false,
            config,
            secret_error: false,
            secrets: Arc::new(secrets),
            interval_override: None,
        }
    }

    #[test]
    fn enabling_requires_required_settings() {
        let empty = strict_entry(Value::Object(Map::new()), Vec::new());
        assert!(validate_stored_config(&empty).is_err());

        let mut public = Map::new();
        public.insert(
            "endpoint".to_owned(),
            Value::String("https://example.invalid".to_owned()),
        );
        let missing_secret = strict_entry(Value::Object(public.clone()), Vec::new());
        assert!(validate_stored_config(&missing_secret).is_err());

        let stored_secret = strict_entry(Value::Object(public), vec!["token".to_owned()]);
        assert!(validate_stored_config(&stored_secret).is_ok());
    }
}
