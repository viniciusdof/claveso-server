use std::hash::Hash;
use std::net::{IpAddr, SocketAddr};
use std::num::NonZeroU32;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, PoisonError, RwLock};
use std::time::Duration;

use axum::Json;
use axum::extract::rejection::{JsonRejection, PathRejection};
use axum::extract::{ConnectInfo, FromRequestParts, Path, State};
use axum::http::request::Parts;
use axum::http::{HeaderMap, StatusCode, header};
use claveso_protocol::limits::{MAX_DEVICE_NAME_CHARS, MAX_USERNAME_CHARS};
use claveso_protocol::{
    ApiErrorResponse, ApiResponse, ChangePasswordRequest, CurrentUser, Device, Id, Preferences,
    RenameDeviceRequest, SignInRequest, SignInResponse, UpdateProfileRequest, WebSession,
};
use governor::clock::Clock as _;
use governor::{DefaultKeyedRateLimiter, Quota, RateLimiter};

use crate::auth::{AuthError, AuthUser, Keep};
use crate::db::now_ms;
use crate::http::client_ip::client_ip;
use crate::http::error::{HttpError, field_error};
use crate::metrics::{SignInChannel, SignInOutcome};
use crate::settings::SettingsService;
use crate::state::AppState;

/// `retain_recent` scans the whole map, so it runs on a timer, not per request.
const CLEANUP_INTERVAL_MS: i64 = 60 * 1000;

/// One bucket per channel, so a password change does not spend the sign-in quota.
#[derive(Clone)]
pub struct AuthLimiters(Arc<LimitersInner>);

struct LimitersInner {
    settings: SettingsService,
    buckets: RwLock<Arc<Buckets>>,
}

struct Buckets {
    quota: NonZeroU32,
    by_channel: [Bucket<IpAddr>; SignInChannel::ALL.len()],
    by_account: [Bucket<String>; SignInChannel::ALL.len()],
}

struct Bucket<K: Clone + Eq + Hash> {
    limiter: DefaultKeyedRateLimiter<K>,
    last_cleanup_ms: AtomicI64,
}

impl<K: Clone + Eq + Hash> Bucket<K> {
    fn new(quota: NonZeroU32) -> Self {
        Self {
            limiter: RateLimiter::keyed(Quota::per_minute(quota)),
            last_cleanup_ms: AtomicI64::new(now_ms()),
        }
    }
}

impl Buckets {
    fn new(quota: NonZeroU32) -> Self {
        Self {
            quota,
            by_channel: std::array::from_fn(|_| Bucket::new(quota)),
            by_account: std::array::from_fn(|_| Bucket::new(quota)),
        }
    }
}

impl AuthLimiters {
    #[must_use]
    pub fn new(settings: SettingsService) -> Self {
        let quota = settings.current().auth.sign_in_attempts_per_minute;
        Self(Arc::new(LimitersInner {
            settings,
            buckets: RwLock::new(Arc::new(Buckets::new(quota))),
        }))
    }

    /// A new quota resets every bucket.
    fn buckets(&self) -> Arc<Buckets> {
        let quota = self.0.settings.current().auth.sign_in_attempts_per_minute;
        let current = Arc::clone(
            &self
                .0
                .buckets
                .read()
                .unwrap_or_else(PoisonError::into_inner),
        );
        if current.quota == quota {
            return current;
        }
        let mut buckets = self
            .0
            .buckets
            .write()
            .unwrap_or_else(PoisonError::into_inner);
        if buckets.quota != quota {
            *buckets = Arc::new(Buckets::new(quota));
        }
        Arc::clone(&buckets)
    }

    /// `Err` is the time to wait.
    pub(crate) fn check(&self, channel: SignInChannel, ip: IpAddr) -> Result<(), Duration> {
        check(
            &self.buckets().by_channel[channel as usize],
            &client_key(ip),
        )
    }

    pub(crate) fn check_account(
        &self,
        channel: SignInChannel,
        account: &str,
    ) -> Result<(), Duration> {
        let key = account
            .chars()
            .take(MAX_USERNAME_CHARS)
            .collect::<String>()
            .to_lowercase();
        check(&self.buckets().by_account[channel as usize], &key)
    }
}

fn check<K: Clone + Eq + Hash>(bucket: &Bucket<K>, key: &K) -> Result<(), Duration> {
    let now = now_ms();
    let last = bucket.last_cleanup_ms.load(Ordering::Relaxed);
    if now - last >= CLEANUP_INTERVAL_MS
        && bucket
            .last_cleanup_ms
            .compare_exchange(last, now, Ordering::Relaxed, Ordering::Relaxed)
            .is_ok()
    {
        bucket.limiter.retain_recent();
    }

    bucket
        .limiter
        .check_key(key)
        .map_err(|not_until| not_until.wait_time_from(bucket.limiter.clock().now()))
}

impl std::fmt::Debug for AuthLimiters {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AuthLimiters").finish_non_exhaustive()
    }
}

/// One quota per IPv6 /64, the usual per-host allocation.
fn client_key(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V4(_) => ip,
        IpAddr::V6(v6) => IpAddr::V6((v6.to_bits() & (u128::MAX << 64)).into()),
    }
}

impl From<AuthError> for HttpError {
    fn from(err: AuthError) -> Self {
        match err {
            AuthError::WrongCredentials => {
                Self::unauthorized("wrong_credentials", "Wrong username or password")
            }
            AuthError::InvalidToken => {
                Self::unauthorized("unauthorized", "Missing, invalid or revoked Bearer token")
            }
            AuthError::InvalidDeviceName => {
                Self::validation(vec![field_error("name", "invalid", &err.to_string())])
            }
            AuthError::InvalidUsername => Self::validation(vec![field_error(
                "username",
                "invalid",
                &format!("Must be 1 to {MAX_USERNAME_CHARS} characters"),
            )]),
            AuthError::PasswordTooShort(_) => {
                Self::validation(vec![field_error("password", "too_short", &err.to_string())])
            }
            AuthError::InvalidSetupCode => {
                Self::new(StatusCode::FORBIDDEN, "invalid_setup_code", err.to_string())
            }
            AuthError::SetupComplete => {
                Self::new(StatusCode::CONFLICT, "setup_complete", err.to_string())
            }
            AuthError::CannotChangeSelf | AuthError::LastAdmin => {
                Self::new(StatusCode::CONFLICT, "conflict", err.to_string())
            }
            AuthError::UserNotFound => Self::not_found(err.to_string()),
            AuthError::UsernameTaken(_) => {
                Self::new(StatusCode::CONFLICT, "username_taken", err.to_string())
            }
            AuthError::Database(_)
            | AuthError::Clock(_)
            | AuthError::Hashing(_)
            | AuthError::Random(_)
            | AuthError::Task(_) => Self::internal(&err),
        }
    }
}

impl From<AuthUser> for CurrentUser {
    fn from(user: AuthUser) -> Self {
        Self {
            id: user.user_id.into(),
            username: user.username,
            is_admin: user.is_admin,
            device_id: user.device_id.into(),
        }
    }
}

impl FromRequestParts<AppState> for AuthUser {
    type Rejection = HttpError;

    async fn from_request_parts(parts: &mut Parts, state: &AppState) -> Result<Self, HttpError> {
        let token = parts
            .headers
            .get(header::AUTHORIZATION)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.split_once(' '))
            .filter(|(scheme, _)| scheme.eq_ignore_ascii_case("bearer"))
            .map(|(_, token)| token.trim())
            .ok_or(AuthError::InvalidToken)?;

        Ok(state.auth().authenticate(token).await?)
    }
}

#[utoipa::path(
    post,
    path = "/api/v1/auth/sign-in",
    operation_id = "signIn",
    summary = "Sign in a device",
    description = "Exchanges username and password for a Bearer token bound to a new device. The token is returned only once.",
    tag = "auth",
    request_body = SignInRequest,
    responses(
        (status = 200, description = "Credentials accepted", body = ApiResponse<SignInResponse>),
        (status = 401, description = "Wrong username or password", body = ApiErrorResponse),
        (status = 422, description = "Missing or invalid fields", body = ApiErrorResponse),
        (status = 429, description = "Too many sign-in attempts from this client; see `Retry-After`", body = ApiErrorResponse)
    )
)]
pub async fn sign_in(
    State(state): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    body: Result<Json<SignInRequest>, JsonRejection>,
) -> Result<Json<ApiResponse<SignInResponse>>, HttpError> {
    let client = client_ip(peer.ip(), &headers, &state.config().server.trusted_proxies);
    if let Err(wait) = state.sign_in_limiter().check(SignInChannel::Api, client) {
        state
            .metrics()
            .sign_in(SignInChannel::Api, SignInOutcome::RateLimited);
        return Err(HttpError::too_many_requests(wait));
    }
    let Json(request) = body?;
    let username = request.username.trim();
    let device_name = request.device_name.trim();

    let mut details = Vec::new();
    if username.is_empty() {
        details.push(field_error("username", "required", "Must not be empty"));
    }
    if request.password.is_empty() {
        details.push(field_error("password", "required", "Must not be empty"));
    }
    if device_name.is_empty() {
        details.push(field_error("device_name", "required", "Must not be empty"));
    } else if device_name.chars().count() > MAX_DEVICE_NAME_CHARS {
        details.push(field_error(
            "device_name",
            "too_long",
            &format!("Must be at most {MAX_DEVICE_NAME_CHARS} characters"),
        ));
    }
    if !details.is_empty() {
        return Err(HttpError::validation(details));
    }
    if let Err(wait) = state
        .sign_in_limiter()
        .check_account(SignInChannel::Api, username)
    {
        state
            .metrics()
            .sign_in(SignInChannel::Api, SignInOutcome::RateLimited);
        return Err(HttpError::too_many_requests(wait));
    }

    let result = state
        .auth()
        .sign_in(username, &request.password, device_name)
        .await;
    state
        .metrics()
        .sign_in(SignInChannel::Api, SignInOutcome::of(&result));
    let (token, user) = result?;
    Ok(Json(ApiResponse::new(SignInResponse {
        token,
        device_id: user.device_id.into(),
        user: user.into(),
    })))
}

#[utoipa::path(
    get,
    path = "/api/v1/devices",
    operation_id = "listDevices",
    summary = "List the user's devices",
    description = "Devices with an active token, most recently used first.",
    tag = "auth",
    security(("bearer_auth" = [])),
    responses(
        (status = 200, description = "Active devices", body = ApiResponse<Vec<Device>>),
        (status = 401, description = "Missing, invalid or revoked token", body = ApiErrorResponse)
    )
)]
pub async fn list_devices(
    State(state): State<AppState>,
    user: AuthUser,
) -> Result<Json<ApiResponse<Vec<Device>>>, HttpError> {
    let devices = state.auth().devices(user.user_id).await?;
    Ok(Json(ApiResponse::new(
        devices
            .into_iter()
            .map(|device| Device {
                current: device.id == user.device_id,
                id: device.id.into(),
                name: device.name,
                shared: device.shared,
                created_at: device.created_at,
                last_seen_at: device.last_seen_at,
            })
            .collect(),
    )))
}

#[utoipa::path(
    delete,
    path = "/api/v1/devices/{id}",
    operation_id = "revokeDevice",
    summary = "Revoke one of the user's devices",
    description = "Its token stops working at once. Revoking the current device signs it out.",
    tag = "auth",
    security(("bearer_auth" = [])),
    params(("id" = Id, Path, description = "Device id")),
    responses(
        (status = 204, description = "Device revoked"),
        (status = 400, description = "Malformed id", body = ApiErrorResponse),
        (status = 401, description = "Missing, invalid or revoked token", body = ApiErrorResponse),
        (status = 404, description = "No such active device for this user", body = ApiErrorResponse)
    )
)]
pub async fn revoke_device(
    State(state): State<AppState>,
    user: AuthUser,
    id: Result<Path<Id>, PathRejection>,
) -> Result<StatusCode, HttpError> {
    let id = id?.0.get();
    if state.auth().revoke_device(user.user_id, id).await? {
        state.connect().revoke_device(id);
        Ok(StatusCode::NO_CONTENT)
    } else {
        Err(HttpError::not_found("Device not found"))
    }
}

#[utoipa::path(
    patch,
    path = "/api/v1/devices/{id}",
    operation_id = "renameDevice",
    summary = "Rename one of the user's devices",
    tag = "auth",
    security(("bearer_auth" = [])),
    params(("id" = Id, Path, description = "Device id")),
    request_body = RenameDeviceRequest,
    responses(
        (status = 200, description = "Renamed device", body = ApiResponse<Device>),
        (status = 400, description = "Malformed id", body = ApiErrorResponse),
        (status = 401, description = "Missing, invalid or revoked token", body = ApiErrorResponse),
        (status = 404, description = "No such active device for this user", body = ApiErrorResponse),
        (status = 422, description = "Empty or too long name", body = ApiErrorResponse)
    )
)]
pub async fn rename_device(
    State(state): State<AppState>,
    user: AuthUser,
    id: Result<Path<Id>, PathRejection>,
    body: Result<Json<RenameDeviceRequest>, JsonRejection>,
) -> Result<Json<ApiResponse<Device>>, HttpError> {
    let Json(request) = body?;
    let id = id?.0.get();
    let Some(name) = state
        .auth()
        .rename_device(user.user_id, id, &request.name)
        .await
        .map_err(|err| match err {
            AuthError::InvalidDeviceName => {
                HttpError::validation(vec![field_error("name", "invalid", &err.to_string())])
            }
            err => HttpError::from(err),
        })?
    else {
        return Err(HttpError::not_found("Device not found"));
    };
    let device = state
        .auth()
        .devices(user.user_id)
        .await?
        .into_iter()
        .find(|device| device.id == id)
        .ok_or_else(|| HttpError::not_found("Device not found"))?;
    Ok(Json(ApiResponse::new(Device {
        current: id == user.device_id,
        id: device.id.into(),
        name,
        shared: device.shared,
        created_at: device.created_at,
        last_seen_at: device.last_seen_at,
    })))
}

#[utoipa::path(
    get,
    path = "/api/v1/me/preferences",
    operation_id = "getPreferences",
    summary = "Get the user's theme and language",
    tag = "auth",
    security(("bearer_auth" = [])),
    responses(
        (status = 200, description = "Stored preferences", body = ApiResponse<Preferences>),
        (status = 401, description = "Missing, invalid or revoked token", body = ApiErrorResponse)
    )
)]
pub async fn get_preferences(
    State(state): State<AppState>,
    user: AuthUser,
) -> Result<Json<ApiResponse<Preferences>>, HttpError> {
    let stored = state.auth().preferences(user.user_id).await?;
    Ok(Json(ApiResponse::new(Preferences {
        theme: crate::web::theme::resolve(stored.theme.as_deref()).to_owned(),
        locale: stored
            .locale
            .as_deref()
            .and_then(crate::web::i18n::find)
            .map(|language| language.id.to_owned()),
    })))
}

#[utoipa::path(
    put,
    path = "/api/v1/me/preferences",
    operation_id = "setPreferences",
    summary = "Replace the user's theme and language",
    description = "Replaces both fields; leaving out `locale` resets it to follow the browser.",
    tag = "auth",
    security(("bearer_auth" = [])),
    request_body = Preferences,
    responses(
        (status = 204, description = "Preferences saved"),
        (status = 401, description = "Missing, invalid or revoked token", body = ApiErrorResponse),
        (status = 422, description = "Unknown theme or language", body = ApiErrorResponse)
    )
)]
pub async fn set_preferences(
    State(state): State<AppState>,
    user: AuthUser,
    body: Result<Json<Preferences>, JsonRejection>,
) -> Result<StatusCode, HttpError> {
    let Json(request) = body?;
    let Some(theme) = crate::web::theme::find(&request.theme) else {
        return Err(HttpError::validation(vec![field_error(
            "theme",
            "unknown",
            "No such theme",
        )]));
    };
    let locale = match request.locale.as_deref() {
        None => None,
        Some(id) => match crate::web::i18n::find(id) {
            Some(language) => Some(language.id.to_owned()),
            None => {
                return Err(HttpError::validation(vec![field_error(
                    "locale",
                    "unknown",
                    "No such language",
                )]));
            }
        },
    };
    let preferences = crate::auth::Preferences {
        theme: (theme.id != crate::web::theme::DEFAULT).then(|| theme.id.to_owned()),
        locale,
    };
    state
        .auth()
        .set_preferences(user.user_id, &preferences)
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

#[utoipa::path(
    get,
    path = "/api/v1/me/web-sessions",
    operation_id = "listWebSessions",
    summary = "List the user's web sessions",
    description = "Browsers signed in to the web areas, newest first.",
    tag = "auth",
    security(("bearer_auth" = [])),
    responses(
        (status = 200, description = "Active web sessions", body = ApiResponse<Vec<WebSession>>),
        (status = 401, description = "Missing, invalid or revoked token", body = ApiErrorResponse)
    )
)]
pub async fn list_web_sessions(
    State(state): State<AppState>,
    user: AuthUser,
) -> Result<Json<ApiResponse<Vec<WebSession>>>, HttpError> {
    let sessions = state.auth().web_sign_ins(user.user_id).await?;
    Ok(Json(ApiResponse::new(
        sessions
            .into_iter()
            .map(|session| WebSession {
                id: session.id.into(),
                created_at: session.created_at,
                expires_at: session.expires_at,
            })
            .collect(),
    )))
}

#[utoipa::path(
    delete,
    path = "/api/v1/me/web-sessions/{id}",
    operation_id = "revokeWebSession",
    summary = "End one of the user's web sessions",
    tag = "auth",
    security(("bearer_auth" = [])),
    params(("id" = Id, Path, description = "Web session id")),
    responses(
        (status = 204, description = "Session ended"),
        (status = 400, description = "Malformed id", body = ApiErrorResponse),
        (status = 401, description = "Missing, invalid or revoked token", body = ApiErrorResponse),
        (status = 404, description = "No such session for this user", body = ApiErrorResponse)
    )
)]
pub async fn revoke_web_session(
    State(state): State<AppState>,
    user: AuthUser,
    id: Result<Path<Id>, PathRejection>,
) -> Result<StatusCode, HttpError> {
    let id = id?.0.get();
    if state.auth().end_web_sign_in_by_id(user.user_id, id).await? {
        Ok(StatusCode::NO_CONTENT)
    } else {
        Err(HttpError::not_found("Session not found"))
    }
}

#[utoipa::path(
    delete,
    path = "/api/v1/me/web-sessions",
    operation_id = "revokeOtherWebSessions",
    summary = "End all of the user's web sessions",
    description = "Every web session ends; the caller keeps its device token.",
    tag = "auth",
    security(("bearer_auth" = [])),
    responses(
        (status = 204, description = "Sessions ended"),
        (status = 401, description = "Missing, invalid or revoked token", body = ApiErrorResponse)
    )
)]
pub async fn revoke_other_web_sessions(
    State(state): State<AppState>,
    user: AuthUser,
) -> Result<StatusCode, HttpError> {
    state
        .auth()
        .end_other_web_sign_ins(user.user_id, None)
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

#[utoipa::path(
    post,
    path = "/api/v1/auth/sign-out",
    operation_id = "signOut",
    summary = "Sign out the current device",
    description = "Revokes the device the Bearer token belongs to.",
    tag = "auth",
    security(("bearer_auth" = [])),
    responses(
        (status = 204, description = "Device revoked"),
        (status = 401, description = "Missing, invalid or revoked token", body = ApiErrorResponse)
    )
)]
pub async fn sign_out(
    State(state): State<AppState>,
    user: AuthUser,
) -> Result<StatusCode, HttpError> {
    state
        .auth()
        .revoke_device(user.user_id, user.device_id)
        .await?;
    state.connect().revoke_device(user.device_id);
    Ok(StatusCode::NO_CONTENT)
}

#[utoipa::path(
    get,
    path = "/api/v1/me",
    operation_id = "getCurrentUser",
    summary = "Get the authenticated user",
    tag = "auth",
    security(("bearer_auth" = [])),
    responses(
        (status = 200, description = "Authenticated user", body = ApiResponse<CurrentUser>),
        (status = 401, description = "Missing, invalid or revoked token", body = ApiErrorResponse)
    )
)]
pub async fn current_user(user: AuthUser) -> Json<ApiResponse<CurrentUser>> {
    Json(ApiResponse::new(user.into()))
}

#[utoipa::path(
    patch,
    path = "/api/v1/me",
    operation_id = "updateProfile",
    summary = "Update the authenticated user's profile",
    tag = "auth",
    security(("bearer_auth" = [])),
    request_body = UpdateProfileRequest,
    responses(
        (status = 200, description = "Updated user", body = ApiResponse<CurrentUser>),
        (status = 401, description = "Missing, invalid or revoked token", body = ApiErrorResponse),
        (status = 409, description = "Username taken", body = ApiErrorResponse),
        (status = 422, description = "Missing or invalid fields", body = ApiErrorResponse)
    )
)]
pub async fn update_profile(
    State(state): State<AppState>,
    user: AuthUser,
    body: Result<Json<UpdateProfileRequest>, JsonRejection>,
) -> Result<Json<ApiResponse<CurrentUser>>, HttpError> {
    let Json(request) = body?;
    let username = state
        .auth()
        .rename_user(user.user_id, &request.username)
        .await?;
    Ok(Json(ApiResponse::new(CurrentUser {
        username,
        ..user.into()
    })))
}

#[utoipa::path(
    put,
    path = "/api/v1/me/password",
    operation_id = "changePassword",
    summary = "Change the authenticated user's password",
    description = "Revokes every other device and web session of the user; this device stays signed in.",
    tag = "auth",
    security(("bearer_auth" = [])),
    request_body = ChangePasswordRequest,
    responses(
        (status = 204, description = "Password changed"),
        (status = 401, description = "Missing, invalid or revoked token", body = ApiErrorResponse),
        (status = 422, description = "Wrong current password or too short new one", body = ApiErrorResponse),
        (status = 429, description = "Too many attempts from this client; see `Retry-After`", body = ApiErrorResponse)
    )
)]
pub async fn change_password(
    State(state): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    user: AuthUser,
    body: Result<Json<ChangePasswordRequest>, JsonRejection>,
) -> Result<StatusCode, HttpError> {
    let client = client_ip(peer.ip(), &headers, &state.config().server.trusted_proxies);
    if let Err(wait) = state
        .sign_in_limiter()
        .check(SignInChannel::PasswordChange, client)
    {
        state
            .metrics()
            .sign_in(SignInChannel::PasswordChange, SignInOutcome::RateLimited);
        return Err(HttpError::too_many_requests(wait));
    }
    let Json(request) = body?;
    match state
        .auth()
        .change_password(
            user.user_id,
            &user.username,
            &request.current_password,
            &request.new_password,
            Keep::Device(user.device_id),
        )
        .await
    {
        Ok(()) => {
            state
                .connect()
                .forget_user_devices(user.user_id, Some(user.device_id));
            Ok(StatusCode::NO_CONTENT)
        }
        Err(AuthError::WrongCredentials) => Err(HttpError::validation(vec![field_error(
            "current_password",
            "invalid",
            "Does not match",
        )])),
        Err(err @ AuthError::PasswordTooShort(_)) => Err(HttpError::validation(vec![field_error(
            "new_password",
            "too_short",
            &err.to_string(),
        )])),
        Err(err) => Err(err.into()),
    }
}

#[cfg(test)]
mod tests {
    use axum::Router;
    use axum::body::Body;
    use axum::http::Request;
    use http_body_util::BodyExt as _;
    use serde_json::{Value, json};
    use tower::ServiceExt as _;

    use super::*;
    use crate::config::Config;
    use crate::db::Database;
    use crate::http::build_router;
    use crate::settings::Settings;

    async fn app() -> (Router, AppState) {
        let state = AppState::new(
            Config::default(),
            Settings::default(),
            Database::open_in_memory().await.unwrap(),
        );
        state
            .auth()
            .create_user("alice", "s3cret!!", false)
            .await
            .unwrap();
        (build_router(state.clone()).unwrap(), state)
    }

    async fn send(app: &Router, request: Request<Body>) -> (StatusCode, Value) {
        let response = app.clone().oneshot(request).await.unwrap();
        let status = response.status();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let body = if bytes.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&bytes).unwrap()
        };
        (status, body)
    }

    fn sign_in_request(body: &Value) -> Request<Body> {
        sign_in_request_from(body, "192.0.2.1:5000")
    }

    fn sign_in_request_from(body: &Value, peer: &str) -> Request<Body> {
        let peer: SocketAddr = peer.parse().unwrap();
        Request::post("/api/v1/auth/sign-in")
            .header(header::CONTENT_TYPE, "application/json")
            .extension(ConnectInfo(peer))
            .body(Body::from(body.to_string()))
            .unwrap()
    }

    #[tokio::test]
    async fn sign_in_is_rate_limited_per_client() {
        let (app, _) = app().await;
        let bad = |username: String| json!({ "username": username, "password": "nope", "device_name": "phone" });
        let invalid = json!({ "username": "alice", "password": "", "device_name": "phone" });

        for _ in 0..Settings::default().auth.sign_in_attempts_per_minute.get() {
            let (status, _) = send(&app, sign_in_request_from(&invalid, "192.0.2.7:1")).await;
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        }

        let response = app
            .clone()
            .oneshot(sign_in_request_from(
                &bad("fresh".to_owned()),
                "192.0.2.7:2",
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
        let retry_after: u64 = response.headers()[header::RETRY_AFTER]
            .to_str()
            .unwrap()
            .parse()
            .unwrap();
        assert!((1..=60).contains(&retry_after), "{retry_after}");

        // Other clients keep their own quota.
        let (status, _) = send(
            &app,
            sign_in_request_from(&bad("fresh".to_owned()), "192.0.2.8:1"),
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn sign_in_is_rate_limited_per_account_across_clients() {
        let (app, state) = app().await;
        let bad = json!({ "username": " Alice ", "password": "nope", "device_name": "phone" });
        let quota = Settings::default().auth.sign_in_attempts_per_minute.get();

        for _ in 0..quota {
            state
                .sign_in_limiter()
                .check_account(SignInChannel::Api, "alice")
                .unwrap();
        }

        let (status, _) = send(&app, sign_in_request_from(&bad, "198.51.100.200:1")).await;
        assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
    }

    #[tokio::test]
    async fn the_account_bucket_key_is_bounded() {
        let (app, state) = app().await;
        let quota = Settings::default().auth.sign_in_attempts_per_minute.get();
        let base = "x".repeat(MAX_USERNAME_CHARS);

        for attempt in 0..quota {
            state
                .sign_in_limiter()
                .check_account(SignInChannel::Api, &format!("{base}{attempt}"))
                .unwrap();
        }

        let body = json!({
            "username": format!("{base}last"),
            "password": "nope",
            "device_name": "phone",
        });
        let (status, _) = send(&app, sign_in_request_from(&body, "198.18.0.200:1")).await;
        assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
    }

    #[tokio::test]
    async fn channels_have_separate_buckets_and_follow_the_quota_setting() {
        let (_, state) = app().await;
        let limiters = state.sign_in_limiter();
        let ip: IpAddr = "192.0.2.9".parse().unwrap();
        let mut settings = Settings::default();
        settings.auth.sign_in_attempts_per_minute = NonZeroU32::new(2).unwrap();
        state.settings().replace(settings.clone());

        for _ in 0..2 {
            limiters.check(SignInChannel::Api, ip).unwrap();
        }
        assert!(limiters.check(SignInChannel::Api, ip).is_err());
        for channel in [
            SignInChannel::Web,
            SignInChannel::Setup,
            SignInChannel::PasswordChange,
        ] {
            assert!(limiters.check(channel, ip).is_ok(), "{channel:?}");
        }

        settings.auth.sign_in_attempts_per_minute = NonZeroU32::new(3).unwrap();
        state.settings().replace(settings);
        for _ in 0..3 {
            limiters.check(SignInChannel::Api, ip).unwrap();
        }
        assert!(limiters.check(SignInChannel::Api, ip).is_err());
    }

    #[tokio::test]
    async fn clients_behind_a_trusted_proxy_get_their_own_quota() {
        let mut config = Config::default();
        config.server.trusted_proxies = vec!["10.0.0.0/8".parse().unwrap()];
        let state = AppState::new(
            config,
            Settings::default(),
            Database::open_in_memory().await.unwrap(),
        );
        let app = build_router(state).unwrap();
        let bad = |username: String| json!({ "username": username, "password": "nope", "device_name": "phone" });
        let via_proxy = |client: &str, body: &Value| {
            let mut request = sign_in_request_from(body, "10.0.0.1:443");
            request
                .headers_mut()
                .insert("x-forwarded-for", client.parse().unwrap());
            request
        };

        let invalid = json!({ "username": "alice", "password": "", "device_name": "phone" });

        for _ in 0..Settings::default().auth.sign_in_attempts_per_minute.get() {
            let (status, _) = send(&app, via_proxy("198.51.100.1", &invalid)).await;
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        }
        let (status, _) = send(&app, via_proxy("198.51.100.1", &bad("fresh".to_owned()))).await;
        assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);

        let (status, _) = send(&app, via_proxy("198.51.100.2", &bad("fresh".to_owned()))).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
    }

    #[test]
    fn ipv6_clients_share_a_quota_per_64() {
        let key = |ip: &str| client_key(ip.parse().unwrap());

        assert_eq!(key("2001:db8:1:2:aaaa::1"), key("2001:db8:1:2:bbbb::2"));
        assert_ne!(key("2001:db8:1:2::1"), key("2001:db8:1:3::1"));
        assert_ne!(key("192.0.2.1"), key("192.0.2.2"));
    }

    fn with_token(builder: axum::http::request::Builder, token: &str) -> Request<Body> {
        builder
            .header(header::AUTHORIZATION, format!("Bearer {token}"))
            .body(Body::empty())
            .unwrap()
    }

    #[tokio::test]
    async fn sign_in_me_sign_out_flow() {
        let (app, _) = app().await;

        let (status, body) = send(
            &app,
            sign_in_request(&json!({
                "username": " Alice ",
                "password": "s3cret!!",
                "device_name": "phone"
            })),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let sign_in: SignInResponse = serde_json::from_value(body["data"].clone()).unwrap();
        assert_eq!(sign_in.user.username, "alice");
        assert_eq!(sign_in.user.device_id, sign_in.device_id);

        let (status, body) =
            send(&app, with_token(Request::get("/api/v1/me"), &sign_in.token)).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["data"]["id"], sign_in.user.id.to_string());
        assert_eq!(
            body["data"]["device_id"],
            sign_in.device_id.to_string(),
            "the client learns its own device without waiting for Connect"
        );

        let (status, _) = send(
            &app,
            with_token(Request::post("/api/v1/auth/sign-out"), &sign_in.token),
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT);

        let (status, body) =
            send(&app, with_token(Request::get("/api/v1/me"), &sign_in.token)).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert_eq!(body["error"]["code"], "unauthorized");
    }

    #[tokio::test]
    async fn users_list_and_revoke_only_their_own_devices() {
        let (app, state) = app().await;
        state
            .auth()
            .create_user("bob", "password", false)
            .await
            .unwrap();
        let sign_in = |user: &'static str, password: &'static str, device: &'static str| {
            let auth = state.auth().clone();
            async move { auth.sign_in(user, password, device).await.unwrap() }
        };
        let (phone, phone_user) = sign_in("alice", "s3cret!!", "phone").await;
        let (laptop, laptop_user) = sign_in("alice", "s3cret!!", "laptop").await;
        let (_, bob) = sign_in("bob", "password", "tablet").await;

        let (status, body) = send(&app, with_token(Request::get("/api/v1/devices"), &phone)).await;
        assert_eq!(status, StatusCode::OK);
        let devices: Vec<Device> = serde_json::from_value(body["data"].clone()).unwrap();
        let listed: Vec<_> = devices
            .iter()
            .map(|d| (d.name.as_str(), d.current))
            .collect();
        assert_eq!(listed.len(), 2, "bob's tablet is not listed");
        assert!(listed.contains(&("phone", true)) && listed.contains(&("laptop", false)));

        let revoke = |id: String| Request::delete(format!("/api/v1/devices/{id}"));
        let foreign = send(&app, with_token(revoke(bob.device_id.to_string()), &phone)).await;
        assert_eq!(foreign.0, StatusCode::NOT_FOUND);
        let bad = send(&app, with_token(revoke("abc".to_owned()), &phone)).await;
        assert_eq!(bad.0, StatusCode::BAD_REQUEST);

        let laptop_id = laptop_user.device_id.to_string();
        let gone = send(&app, with_token(revoke(laptop_id.clone()), &phone)).await;
        assert_eq!(gone.0, StatusCode::NO_CONTENT);
        let again = send(&app, with_token(revoke(laptop_id), &phone)).await;
        assert_eq!(again.0, StatusCode::NOT_FOUND);
        let (status, _) = send(&app, with_token(Request::get("/api/v1/me"), &laptop)).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);

        let own = send(
            &app,
            with_token(revoke(phone_user.device_id.to_string()), &phone),
        )
        .await;
        assert_eq!(own.0, StatusCode::NO_CONTENT);
        let (status, _) = send(&app, with_token(Request::get("/api/v1/devices"), &phone)).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn devices_are_renamed_and_carry_their_shared_flag() {
        let (app, state) = app().await;
        let (phone, phone_user) = state
            .auth()
            .sign_in("alice", "s3cret!!", "phone")
            .await
            .unwrap();

        let request = Request::patch(format!("/api/v1/devices/{}", phone_user.device_id))
            .header(header::AUTHORIZATION, format!("Bearer {phone}"))
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(json!({ "name": " kitchen " }).to_string()))
            .unwrap();
        let (status, body) = send(&app, request).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["data"]["name"], "kitchen");
        assert_eq!(body["data"]["current"], true);
        assert_eq!(body["data"]["shared"], false);

        let bad = Request::patch(format!("/api/v1/devices/{}", phone_user.device_id))
            .header(header::AUTHORIZATION, format!("Bearer {phone}"))
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(json!({ "name": " " }).to_string()))
            .unwrap();
        let (status, body) = send(&app, bad).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(body["error"]["details"][0]["field"], "name");
        let missing = Request::patch("/api/v1/devices/42")
            .header(header::AUTHORIZATION, format!("Bearer {phone}"))
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(json!({ "name": "x" }).to_string()))
            .unwrap();
        assert_eq!(send(&app, missing).await.0, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn preferences_and_web_sessions_are_the_users_own() {
        let (app, state) = app().await;
        let alice = state.auth().list_users().await.unwrap()[0].id;
        let (phone, _) = state
            .auth()
            .sign_in("alice", "s3cret!!", "phone")
            .await
            .unwrap();
        let other = state.auth().start_web_sign_in(alice).await.unwrap();

        let (status, body) = send(
            &app,
            with_token(Request::get("/api/v1/me/preferences"), &phone),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["data"], json!({ "theme": "terminal", "locale": null }));

        let put = |body: Value| {
            Request::put("/api/v1/me/preferences")
                .header(header::AUTHORIZATION, format!("Bearer {phone}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(body.to_string()))
                .unwrap()
        };
        let (status, _) = send(
            &app,
            put(json!({ "theme": "terminal-dark", "locale": "pt-br" })),
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        let (_, body) = send(
            &app,
            with_token(Request::get("/api/v1/me/preferences"), &phone),
        )
        .await;
        assert_eq!(
            body["data"],
            json!({ "theme": "terminal-dark", "locale": "pt-BR" })
        );
        let (status, _) = send(&app, put(json!({ "theme": "terminal-dark" }))).await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        let (_, body) = send(
            &app,
            with_token(Request::get("/api/v1/me/preferences"), &phone),
        )
        .await;
        assert_eq!(
            body["data"]["locale"],
            Value::Null,
            "none follows the browser"
        );
        let (status, _) = send(&app, put(json!({ "theme": "gone" }))).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        let (status, _) = send(&app, put(json!({ "theme": "terminal", "locale": "xx" }))).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);

        let (status, body) = send(
            &app,
            with_token(Request::get("/api/v1/me/web-sessions"), &phone),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let sessions = body["data"].as_array().unwrap();
        assert_eq!(sessions.len(), 1);

        let revoke = |id: &str| {
            Request::delete(format!("/api/v1/me/web-sessions/{id}"))
                .header(header::AUTHORIZATION, format!("Bearer {phone}"))
                .body(Body::empty())
                .unwrap()
        };
        let (status, _) = send(&app, revoke("42")).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let stored = state.auth().web_sign_ins(alice).await.unwrap();
        let (status, _) = send(&app, revoke(&stored[0].id.to_string())).await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        assert!(state.auth().authenticate_web_sign_in(&other).await.is_err());

        let (status, _) = send(
            &app,
            with_token(Request::delete("/api/v1/me/web-sessions"), &phone),
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT);
    }

    fn json_with_token(method: &str, uri: &str, token: &str, body: &Value) -> Request<Body> {
        Request::builder()
            .method(method)
            .uri(uri)
            .header(header::AUTHORIZATION, format!("Bearer {token}"))
            .header(header::CONTENT_TYPE, "application/json")
            .extension(ConnectInfo("192.0.2.9:1".parse::<SocketAddr>().unwrap()))
            .body(Body::from(body.to_string()))
            .unwrap()
    }

    #[tokio::test]
    async fn users_change_their_password_and_username() {
        let (app, state) = app().await;
        state
            .auth()
            .create_user("bob", "password", false)
            .await
            .unwrap();
        let (phone, _) = state
            .auth()
            .sign_in("alice", "s3cret!!", "phone")
            .await
            .unwrap();
        let (laptop, _) = state
            .auth()
            .sign_in("alice", "s3cret!!", "laptop")
            .await
            .unwrap();
        let change = |current: &str, new: &str| {
            json_with_token(
                "PUT",
                "/api/v1/me/password",
                &phone,
                &json!({ "current_password": current, "new_password": new }),
            )
        };

        let (status, body) = send(&app, change("wrong", "new-password")).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(body["error"]["details"][0]["field"], "current_password");
        let (status, body) = send(&app, change("s3cret!!", "short")).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(body["error"]["details"][0]["field"], "new_password");

        let (status, _) = send(&app, change("s3cret!!", "new-password")).await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        let (status, _) = send(&app, with_token(Request::get("/api/v1/me"), &laptop)).await;
        assert_eq!(
            status,
            StatusCode::UNAUTHORIZED,
            "other devices are signed out"
        );

        let rename = |name: &str| {
            json_with_token("PATCH", "/api/v1/me", &phone, &json!({ "username": name }))
        };
        let (status, body) = send(&app, rename(" Ally ")).await;
        assert_eq!(
            (status, body["data"]["username"].as_str()),
            (StatusCode::OK, Some("Ally"))
        );
        let (status, body) = send(&app, rename("BOB")).await;
        assert_eq!(
            (status, body["error"]["code"].as_str()),
            (StatusCode::CONFLICT, Some("username_taken"))
        );
        let (status, body) = send(&app, with_token(Request::get("/api/v1/me"), &phone)).await;
        assert_eq!(
            (status, body["data"]["username"].as_str()),
            (StatusCode::OK, Some("Ally"))
        );
    }

    #[tokio::test]
    async fn wrong_password_is_unauthorized_with_bearer_challenge() {
        let (app, _) = app().await;
        let response = app
            .oneshot(sign_in_request(&json!({
                "username": "alice",
                "password": "nope",
                "device_name": "phone"
            })))
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(response.headers()[header::WWW_AUTHENTICATE], "Bearer");
    }

    #[tokio::test]
    async fn sign_in_validates_fields_and_body() {
        let (app, _) = app().await;

        let (status, body) = send(
            &app,
            sign_in_request(&json!({
                "username": "  ",
                "password": "",
                "device_name": "x".repeat(101)
            })),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        let fields: Vec<&str> = body["error"]["details"]
            .as_array()
            .unwrap()
            .iter()
            .map(|d| d["field"].as_str().unwrap())
            .collect();
        assert_eq!(fields, ["username", "password", "device_name"]);

        let (status, body) = send(&app, sign_in_request(&json!({ "username": "alice" }))).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(body["error"]["code"], "invalid_body");
    }

    #[tokio::test]
    async fn protected_routes_reject_missing_or_foreign_schemes() {
        let (app, _) = app().await;

        let (status, _) = send(
            &app,
            Request::get("/api/v1/me").body(Body::empty()).unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);

        let basic = Request::get("/api/v1/me")
            .header(header::AUTHORIZATION, "Basic YWxpY2U6czNjcmV0IQ==")
            .body(Body::empty())
            .unwrap();
        let (status, _) = send(&app, basic).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
    }
}
