use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

use claveso_connector::{HttpMethod, HttpRequest, HttpResponse, Outcome};
use reqwest::Url;
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use tracing::Instrument as _;

use crate::db::now_ms;

const USER_AGENT: &str = concat!("Claveso/", env!("CARGO_PKG_VERSION"));
const TIMEOUT: Duration = Duration::from_secs(15);
const MAX_BODY_BYTES: usize = 2 * 1024 * 1024;
/// Failures in a row that open the circuit.
const FAILURES_TO_OPEN: u32 = 5;
const OPEN_FOR: Duration = Duration::from_secs(60);
const DEFAULT_RETRY_AFTER_SECS: u64 = 30;
pub(super) const MAX_RETRY_AFTER_SECS: u64 = 24 * 60 * 60;
const COOLDOWN_ROUNDING: Duration = Duration::from_secs(2);

const FORBIDDEN_HEADERS: [&str; 6] = [
    "host",
    "content-length",
    "connection",
    "transfer-encoding",
    "upgrade",
    "proxy-authorization",
];

/// What `/admin` shows about one connector's outbound behaviour.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GateHealth {
    /// Last successful request, in Unix milliseconds.
    pub last_success_ms: Option<i64>,
    /// Last failure, without credentials.
    pub last_error: Option<String>,
    pub last_error_ms: Option<i64>,
    /// Unix milliseconds until which requests are refused.
    pub cooldown_until_ms: Option<i64>,
    /// Consecutive failures.
    pub failures: u32,
}

#[derive(Debug, Default)]
struct State {
    last_request: Option<Instant>,
    cooldowns: HashMap<Option<String>, Instant>,
    open_until: Option<Instant>,
    health: GateHealth,
}

/// The only path out of the process for connector traffic.
pub struct NetworkGate {
    outbound: bool,
    client: Option<reqwest::Client>,
    states: Mutex<HashMap<String, State>>,
    #[cfg(test)]
    scripted: Mutex<std::collections::VecDeque<Outcome<HttpResponse>>>,
}

impl std::fmt::Debug for NetworkGate {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NetworkGate")
            .field("outbound", &self.outbound)
            .finish_non_exhaustive()
    }
}

impl NetworkGate {
    /// Builds the gate; an unusable HTTP client refuses every request instead of crashing.
    pub fn new(outbound: bool) -> Self {
        let client = client_builder()
            .https_only(true)
            .build()
            .map_err(|err| tracing::error!(error = %err, "cannot build the connector HTTP client"))
            .ok();
        Self {
            outbound,
            client,
            states: Mutex::new(HashMap::new()),
            #[cfg(test)]
            scripted: Mutex::new(std::collections::VecDeque::new()),
        }
    }

    /// Whether the operator allowed outbound traffic at all.
    pub fn outbound(&self) -> bool {
        self.outbound
    }

    /// Health of one connector.
    pub fn health(&self, connector_id: &str) -> GateHealth {
        let states = self.states.lock().unwrap_or_else(PoisonError::into_inner);
        states
            .get(connector_id)
            .map_or_else(GateHealth::default, |state| {
                let mut health = state.health.clone();
                let now = Instant::now();
                if let Some(until) = state
                    .cooldowns
                    .values()
                    .copied()
                    .chain(state.open_until)
                    .filter(|until| *until > now)
                    .max()
                {
                    health.cooldown_until_ms = Some(now_ms() + delta_ms(until - now));
                }
                health
            })
    }

    #[cfg(test)]
    pub fn script(&self, outcomes: Vec<Outcome<HttpResponse>>) {
        self.scripted
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .extend(outcomes);
    }

    /// Sends one request through every gate check.
    pub async fn request(
        &self,
        connector_id: &str,
        allowed_hosts: &[String],
        min_interval: Duration,
        enabled: bool,
        request: HttpRequest,
    ) -> Outcome<HttpResponse> {
        if !self.outbound {
            return refused("outbound traffic is off for connectors");
        }
        if !enabled {
            return refused("connector is disabled");
        }
        #[cfg(test)]
        if let Some(outcome) = self
            .scripted
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .pop_front()
        {
            return outcome;
        }
        let Some(client) = &self.client else {
            return refused("the connector HTTP client is unavailable");
        };
        let url = match validate_url(&request.url, allowed_hosts) {
            Ok(url) => url,
            Err(reason) => return refused(reason),
        };
        let host = url.host_str().unwrap_or_default().to_owned();

        loop {
            let wait = {
                let mut states = self.states.lock().unwrap_or_else(PoisonError::into_inner);
                let state = states.entry(connector_id.to_owned()).or_default();
                let now = Instant::now();
                let blocked = [None, Some(host.clone())]
                    .iter()
                    .filter_map(|key| state.cooldowns.get(key).copied())
                    .chain(state.open_until)
                    .filter(|until| *until > now)
                    .max();
                if let Some(until) = blocked {
                    return Outcome::RetryLater {
                        after_secs: delta_secs(until - now),
                    };
                }
                if let Some(wait) = spacing_wait(state.last_request, now, min_interval) {
                    Some(wait)
                } else {
                    state.last_request = Some(now);
                    None
                }
            };
            if let Some(wait) = wait {
                tokio::time::sleep(wait).await;
            } else {
                break;
            }
        }
        let port = url.port_or_known_default().unwrap_or(443);
        match resolve_public(&host, port).await {
            Ok(()) => {}
            Err(reason) => return self.failed(connector_id, reason),
        }

        let span = tracing::info_span!(
            "connector.http",
            connector = connector_id,
            "http.request.method" = request.method.as_str(),
            http.response.status_code = tracing::field::Empty,
        );
        let result = send(client, &url, &request).instrument(span.clone()).await;
        match result {
            Ok(Outcome::Found(response)) => {
                span.record("http.response.status_code", response.status);
                if response.status >= 500 {
                    self.note_failure(connector_id, "service answered with a server error");
                } else {
                    self.succeeded(connector_id);
                }
                Outcome::Found(response)
            }
            Ok(Outcome::RetryLater { after_secs }) => {
                self.cool_down(connector_id, Some(&host), after_secs);
                Outcome::RetryLater { after_secs }
            }
            Ok(other) => other,
            Err(reason) => self.failed(connector_id, reason),
        }
    }

    fn succeeded(&self, connector_id: &str) {
        let mut states = self.states.lock().unwrap_or_else(PoisonError::into_inner);
        let state = states.entry(connector_id.to_owned()).or_default();
        state.health.last_success_ms = Some(now_ms());
        state.health.last_error = None;
        state.health.last_error_ms = None;
        state.health.failures = 0;
        state.open_until = None;
    }

    fn failed(&self, connector_id: &str, reason: &str) -> Outcome<HttpResponse> {
        self.note_failure(connector_id, reason);
        refused(reason)
    }

    fn note_failure(&self, connector_id: &str, reason: &str) {
        let mut states = self.states.lock().unwrap_or_else(PoisonError::into_inner);
        let state = states.entry(connector_id.to_owned()).or_default();
        state.health.failures = state.health.failures.saturating_add(1);
        state.health.last_error = Some(reason.to_owned());
        state.health.last_error_ms = Some(now_ms());
        if state.health.failures >= FAILURES_TO_OPEN {
            state.open_until = Some(Instant::now() + OPEN_FOR);
        }
    }

    pub(crate) fn note_error(&self, connector_id: &str, reason: &str) {
        let mut states = self.states.lock().unwrap_or_else(PoisonError::into_inner);
        let state = states.entry(connector_id.to_owned()).or_default();
        state.health.last_error = Some(reason.to_owned());
        state.health.last_error_ms = Some(now_ms());
    }

    pub(crate) fn cool_down(&self, connector_id: &str, host: Option<&str>, after_secs: u64) {
        let now = Instant::now();
        let until = now + Duration::from_secs(after_secs.min(MAX_RETRY_AFTER_SECS));
        let mut states = self.states.lock().unwrap_or_else(PoisonError::into_inner);
        let state = states.entry(connector_id.to_owned()).or_default();
        state.cooldowns.retain(|_, until| *until > now);
        let running = state
            .cooldowns
            .entry(host.map(str::to_owned))
            .or_insert(until);
        if until > *running + COOLDOWN_ROUNDING {
            *running = until;
        }
    }

    #[cfg(test)]
    pub fn cooldown(&self, connector_id: &str, host: &str) -> Option<Instant> {
        let states = self.states.lock().unwrap_or_else(PoisonError::into_inner);
        let cooldowns = &states.get(connector_id)?.cooldowns;
        cooldowns.get(&Some(host.to_owned())).copied()
    }
}

fn client_builder() -> reqwest::ClientBuilder {
    reqwest::Client::builder()
        .user_agent(USER_AGENT)
        .timeout(TIMEOUT)
        .redirect(reqwest::redirect::Policy::none())
}

fn refused(reason: &str) -> Outcome<HttpResponse> {
    Outcome::Failed {
        reason: reason.to_owned(),
    }
}

fn spacing_wait(last: Option<Instant>, now: Instant, interval: Duration) -> Option<Duration> {
    last.filter(|last| now.duration_since(*last) < interval)
        .map(|last| interval.saturating_sub(now.duration_since(last)))
}

fn delta_ms(duration: Duration) -> i64 {
    i64::try_from(duration.as_millis()).unwrap_or(i64::MAX)
}

fn delta_secs(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis().div_ceil(1000)).unwrap_or(u64::MAX)
}

/// Validates a URL against the connector's host allowlist. HTTPS is required.
pub fn validate_url(raw: &str, allowed_hosts: &[String]) -> Result<Url, &'static str> {
    let url = Url::parse(raw).map_err(|_| "connector URL is invalid")?;
    if url.scheme() != "https" {
        return Err("connector URLs must use https");
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err("connector URLs must not contain credentials");
    }
    let host = url.host_str().ok_or("connector URL has no host")?;
    if !host_allowed(host, allowed_hosts) {
        return Err("host is not in the connector's allowlist");
    }
    Ok(url)
}

fn host_allowed(host: &str, allowed_hosts: &[String]) -> bool {
    let host = host.to_ascii_lowercase();
    allowed_hosts.iter().any(|entry| {
        let entry = entry.to_ascii_lowercase();
        entry.strip_prefix("*.").map_or_else(
            || host == entry,
            |suffix| {
                host.strip_suffix(suffix)
                    .is_some_and(|prefix| prefix.ends_with('.'))
            },
        )
    })
}

async fn resolve_public(host: &str, port: u16) -> Result<(), &'static str> {
    // shortcut: reqwest resolves again after this check; pin the resolved address when the client allows it.
    let addresses: Vec<_> = tokio::net::lookup_host((host, port))
        .await
        .map_err(|_| "connector host does not resolve")?
        .collect();
    if addresses.is_empty() {
        return Err("connector host does not resolve");
    }
    if addresses.iter().any(|address| forbidden(address.ip())) {
        return Err("connector host resolves to a private address");
    }
    Ok(())
}

fn forbidden(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => {
            ip.is_loopback()
                || ip.is_private()
                || ip.is_link_local()
                || ip.is_unspecified()
                || ip.is_broadcast()
                || ip.is_multicast()
                || ip.is_documentation()
        }
        IpAddr::V6(ip) => {
            ip.is_loopback()
                || ip.is_unspecified()
                || ip.is_unique_local()
                || ip.is_unicast_link_local()
                || ip.is_multicast()
                || ip
                    .to_ipv4_mapped()
                    .is_some_and(|mapped| forbidden(IpAddr::V4(mapped)))
        }
    }
}

/// A response the gate refuses to hand back, or the raw response.
async fn send(
    client: &reqwest::Client,
    url: &Url,
    request: &HttpRequest,
) -> Result<Outcome<HttpResponse>, &'static str> {
    let method = match request.method {
        HttpMethod::Get => reqwest::Method::GET,
        HttpMethod::Post => reqwest::Method::POST,
        HttpMethod::Put => reqwest::Method::PUT,
        HttpMethod::Patch => reqwest::Method::PATCH,
        HttpMethod::Delete => reqwest::Method::DELETE,
    };
    let mut headers = HeaderMap::new();
    for (name, value) in &request.headers {
        let name = HeaderName::from_bytes(name.as_bytes())
            .map_err(|_| "connector sent an invalid header name")?;
        if FORBIDDEN_HEADERS.contains(&name.as_str()) {
            return Err("connector sent a forbidden header");
        }
        let value =
            HeaderValue::from_str(value).map_err(|_| "connector sent an invalid header value")?;
        headers.append(name, value);
    }
    let mut builder = client.request(method, url.clone()).headers(headers);
    if let Some(body) = &request.body {
        builder = builder.body(body.clone());
    }
    let response = builder.send().await.map_err(|err| {
        if err.is_timeout() {
            "connector request timed out"
        } else {
            "connector request failed"
        }
    })?;
    let status = response.status();
    if status == reqwest::StatusCode::TOO_MANY_REQUESTS
        || status == reqwest::StatusCode::SERVICE_UNAVAILABLE
    {
        let after_secs = response
            .headers()
            .get(reqwest::header::RETRY_AFTER)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.parse().ok())
            .unwrap_or(DEFAULT_RETRY_AFTER_SECS)
            .min(MAX_RETRY_AFTER_SECS);
        return Ok(Outcome::RetryLater { after_secs });
    }
    let mut response_headers = Vec::new();
    for (name, value) in response.headers() {
        if let Ok(value) = value.to_str() {
            response_headers.push((name.as_str().to_owned(), value.to_owned()));
        }
    }
    if response
        .content_length()
        .is_some_and(|length| length > MAX_BODY_BYTES as u64)
    {
        return Err("connector response is too large");
    }
    let mut body = Vec::new();
    let mut response = response;
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|_| "connector response failed")?
    {
        if body.len() + chunk.len() > MAX_BODY_BYTES {
            return Err("connector response is too large");
        }
        body.extend_from_slice(&chunk);
    }
    Ok(Outcome::Found(HttpResponse {
        status: status.as_u16(),
        headers: response_headers,
        body,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hosts() -> Vec<String> {
        vec!["api.example.com".to_owned(), "*.music.example".to_owned()]
    }

    #[test]
    fn allowlist_matches_exact_hosts_and_wildcards() {
        assert!(validate_url("https://api.example.com/v1", &hosts()).is_ok());
        assert!(validate_url("https://a.music.example/v1", &hosts()).is_ok());
        assert!(validate_url("https://example.com/v1", &hosts()).is_err());
        assert!(validate_url("https://music.example/v1", &hosts()).is_err());
        assert!(validate_url("https://notmusic.example/v1", &hosts()).is_err());
        assert!(validate_url("https://evilexample.com/v1", &hosts()).is_err());
    }

    #[test]
    fn refuses_http_credentials_and_other_schemes() {
        assert!(validate_url("http://api.example.com/v1", &hosts()).is_err());
        assert!(validate_url("https://user:pw@api.example.com/v1", &hosts()).is_err());
        assert!(validate_url("file:///etc/passwd", &hosts()).is_err());
    }

    const SPACING: Duration = Duration::from_millis(200);

    #[test]
    fn requests_to_one_connector_wait_for_its_own_spacing() {
        let now = Instant::now();
        assert_eq!(spacing_wait(None, now, SPACING), None);
        assert_eq!(
            spacing_wait(Some(now), now + Duration::from_millis(50), SPACING),
            Some(Duration::from_millis(150))
        );
        assert_eq!(
            spacing_wait(Some(now), now + Duration::from_millis(200), SPACING),
            None
        );
        assert_eq!(
            spacing_wait(
                Some(now),
                now + Duration::from_millis(200),
                Duration::from_secs(1)
            ),
            Some(Duration::from_millis(800)),
            "a slower connector waits longer"
        );
    }

    #[test]
    fn private_addresses_never_leak_through() {
        for address in [
            "127.0.0.1",
            "10.1.2.3",
            "169.254.1.1",
            "0.0.0.0",
            "::1",
            "fd00::1",
            "fe80::1",
        ] {
            assert!(forbidden(address.parse().unwrap()), "{address}");
        }
        assert!(!forbidden("93.184.216.34".parse().unwrap()));
    }

    fn request() -> HttpRequest {
        HttpRequest::get("https://api.example.com/v1")
    }

    #[tokio::test]
    async fn refuses_everything_when_the_operator_switch_is_off() {
        let gate = NetworkGate::new(false);
        let outcome = gate
            .request("fake", &hosts(), SPACING, true, request())
            .await;
        assert!(matches!(outcome, Outcome::Failed { .. }));
    }

    #[tokio::test]
    async fn refuses_a_disabled_connector() {
        let gate = NetworkGate::new(true);
        let outcome = gate
            .request("fake", &hosts(), SPACING, false, request())
            .await;
        assert!(matches!(outcome, Outcome::Failed { .. }));
    }

    #[tokio::test]
    async fn refuses_a_host_outside_the_allowlist_before_any_network_access() {
        let gate = NetworkGate::new(true);
        let outcome = gate
            .request(
                "fake",
                &hosts(),
                SPACING,
                true,
                HttpRequest::get("https://evil.example/v1"),
            )
            .await;
        assert!(matches!(outcome, Outcome::Failed { .. }));
    }

    #[tokio::test]
    async fn refuses_plain_http() {
        let gate = NetworkGate::new(true);
        let outcome = gate
            .request(
                "fake",
                &hosts(),
                SPACING,
                true,
                HttpRequest::get("http://api.example.com/v1"),
            )
            .await;
        assert!(matches!(outcome, Outcome::Failed { .. }));
    }

    async fn local(router: axum::Router) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        format!("http://{address}")
    }

    async fn send_to(
        base: &str,
        path: &str,
        request: HttpRequest,
    ) -> Result<Outcome<HttpResponse>, &'static str> {
        let client = client_builder().build().unwrap();
        let url = Url::parse(&format!("{base}{path}")).unwrap();
        send(&client, &url, &request).await
    }

    fn routes() -> axum::Router {
        use axum::http::{HeaderMap as Headers, StatusCode, header};
        use axum::routing::get;
        axum::Router::new()
            .route(
                "/limited",
                get(|| async { (StatusCode::TOO_MANY_REQUESTS, [(header::RETRY_AFTER, "7")]) }),
            )
            .route("/busy", get(|| async { StatusCode::SERVICE_UNAVAILABLE }))
            .route("/large", get(|| async { vec![b'x'; MAX_BODY_BYTES + 1] }))
            .route(
                "/moved",
                get(|| async {
                    (
                        StatusCode::FOUND,
                        [(header::LOCATION, "https://evil.example/")],
                    )
                }),
            )
            .route(
                "/agent",
                get(|headers: Headers| async move {
                    headers
                        .get(header::USER_AGENT)
                        .and_then(|value| value.to_str().ok())
                        .unwrap_or_default()
                        .to_owned()
                }),
            )
    }

    #[tokio::test]
    async fn a_throttled_answer_carries_its_retry_after() {
        let base = local(routes()).await;
        let get = || HttpRequest::get("https://unused");
        assert_eq!(
            send_to(&base, "/limited", get()).await,
            Ok(Outcome::RetryLater { after_secs: 7 })
        );
        assert_eq!(
            send_to(&base, "/busy", get()).await,
            Ok(Outcome::RetryLater {
                after_secs: DEFAULT_RETRY_AFTER_SECS
            })
        );
    }

    #[tokio::test]
    async fn an_oversized_body_is_refused() {
        let base = local(routes()).await;
        assert_eq!(
            send_to(&base, "/large", HttpRequest::get("https://unused")).await,
            Err("connector response is too large")
        );
    }

    #[tokio::test]
    async fn an_oversized_stream_without_a_length_is_refused() {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = [0_u8; 1024];
            let _ = socket.read(&mut request).await;
            let _ = socket
                .write_all(b"HTTP/1.1 200 OK\r\ntransfer-encoding: chunked\r\n\r\n")
                .await;
            let chunk = vec![b'x'; 64 * 1024];
            for _ in 0..(MAX_BODY_BYTES / chunk.len() + 2) {
                let head = format!("{:x}\r\n", chunk.len());
                if socket.write_all(head.as_bytes()).await.is_err()
                    || socket.write_all(&chunk).await.is_err()
                    || socket.write_all(b"\r\n").await.is_err()
                {
                    return;
                }
            }
            let _ = socket.write_all(b"0\r\n\r\n").await;
        });
        assert_eq!(
            send_to(
                &format!("http://{address}"),
                "/",
                HttpRequest::get("https://unused")
            )
            .await,
            Err("connector response is too large")
        );
    }

    #[tokio::test]
    async fn redirects_are_never_followed() {
        let base = local(routes()).await;
        let Ok(Outcome::Found(response)) =
            send_to(&base, "/moved", HttpRequest::get("https://unused")).await
        else {
            panic!("expected the redirect itself");
        };
        assert_eq!(response.status, 302);
    }

    #[tokio::test]
    async fn every_request_carries_the_claveso_user_agent() {
        let base = local(routes()).await;
        let mut request = HttpRequest::get("https://unused");
        request
            .headers
            .push(("x-trace".to_owned(), "connector".to_owned()));
        let Ok(Outcome::Found(response)) = send_to(&base, "/agent", request).await else {
            panic!("expected an answer");
        };
        assert_eq!(response.text(), Some(USER_AGENT));
    }

    #[tokio::test]
    async fn connectors_cannot_set_hop_or_auth_headers() {
        for name in FORBIDDEN_HEADERS {
            let mut request = HttpRequest::get("https://unused");
            request.headers.push((name.to_owned(), "x".to_owned()));
            assert_eq!(
                send_to("http://127.0.0.1:9", "/", request).await,
                Err("connector sent a forbidden header"),
                "{name}"
            );
        }
        let mut request = HttpRequest::get("https://unused");
        request
            .headers
            .push(("bad name".to_owned(), "x".to_owned()));
        assert_eq!(
            send_to("http://127.0.0.1:9", "/", request).await,
            Err("connector sent an invalid header name")
        );
    }

    #[test]
    fn every_private_range_is_forbidden() {
        for address in [
            "192.168.1.1",
            "172.16.0.1",
            "255.255.255.255",
            "224.0.0.1",
            "192.0.2.1",
            "::ffff:10.0.0.1",
            "::ffff:127.0.0.1",
            "ff02::1",
            "::",
        ] {
            assert!(forbidden(address.parse().unwrap()), "{address}");
        }
        for address in ["1.1.1.1", "2606:4700:4700::1111"] {
            assert!(!forbidden(address.parse().unwrap()), "{address}");
        }
    }

    #[tokio::test]
    async fn a_host_resolving_to_loopback_is_refused() {
        assert_eq!(
            resolve_public("localhost", 443).await,
            Err("connector host resolves to a private address")
        );
    }

    #[tokio::test]
    async fn five_failures_open_the_circuit_until_a_success() {
        let gate = NetworkGate::new(true);
        for _ in 0..FAILURES_TO_OPEN {
            gate.note_failure("fake", "service answered with a server error");
        }
        let health = gate.health("fake");
        assert_eq!(health.failures, FAILURES_TO_OPEN);
        assert!(health.cooldown_until_ms.is_some());
        assert!(matches!(
            gate.request("fake", &hosts(), SPACING, true, request())
                .await,
            Outcome::RetryLater { .. }
        ));

        gate.succeeded("fake");
        let health = gate.health("fake");
        assert_eq!(health.failures, 0);
        assert_eq!(health.last_error, None);
        assert_eq!(health.cooldown_until_ms, None);
    }

    #[tokio::test]
    async fn a_cooldown_refuses_requests_until_it_ends() {
        let gate = NetworkGate::new(true);
        gate.cool_down("fake", None, 30);
        let Outcome::RetryLater { after_secs } = gate
            .request("fake", &hosts(), SPACING, true, request())
            .await
        else {
            panic!("expected the cooldown to refuse the request");
        };
        assert!((1..=30).contains(&after_secs), "{after_secs}");
        assert!(gate.health("other").cooldown_until_ms.is_none());
    }

    #[tokio::test]
    async fn a_cooldown_covers_only_its_host_and_grows_only_for_a_longer_wait() {
        let gate = NetworkGate::new(true);
        let blocked = |host: &str| gate.cooldown("fake", host);
        gate.cool_down("fake", Some("cdn.music.example"), 30);
        assert_eq!(blocked("api.example.com"), None);
        let until = blocked("cdn.music.example").unwrap();
        for shorter_or_rounded in [5, 31] {
            gate.cool_down("fake", Some("cdn.music.example"), shorter_or_rounded);
            assert_eq!(blocked("cdn.music.example"), Some(until));
        }
        gate.cool_down("fake", Some("cdn.music.example"), 3600);
        assert!(blocked("cdn.music.example").unwrap() > until + Duration::from_mins(50));

        let get = |url: &str| HttpRequest::get(url);
        let cdn = get("https://cdn.music.example/a.jpg");
        assert!(matches!(
            gate.request("fake", &hosts(), SPACING, true, cdn).await,
            Outcome::RetryLater { .. }
        ));
    }

    #[tokio::test]
    async fn an_absurd_retry_after_is_clamped() {
        let gate = NetworkGate::new(true);
        gate.cool_down("fake", None, u64::MAX);
        let Outcome::RetryLater { after_secs } = gate
            .request("fake", &hosts(), SPACING, true, request())
            .await
        else {
            panic!("expected the cooldown to refuse the request");
        };
        assert!(after_secs <= MAX_RETRY_AFTER_SECS, "{after_secs}");
    }
}
