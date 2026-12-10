//! Scripted host for offline connector tests.

use std::collections::HashMap;
use std::collections::VecDeque;
use std::sync::Mutex;

use claveso_connector::{Host, HttpRequest, HttpResponse, LogLevel, Outcome, async_trait};

/// Answers queued outcomes and records every request.
pub struct ScriptedHost {
    responses: Mutex<VecDeque<Outcome<HttpResponse>>>,
    requests: Mutex<Vec<HttpRequest>>,
    logs: Mutex<Vec<(LogLevel, String)>>,
    cache: Mutex<HashMap<String, Vec<u8>>>,
    secrets: HashMap<String, String>,
    config: serde_json::Value,
}

impl ScriptedHost {
    #[must_use]
    pub fn new(responses: Vec<Outcome<HttpResponse>>) -> Self {
        Self {
            responses: Mutex::new(responses.into()),
            requests: Mutex::new(Vec::new()),
            logs: Mutex::new(Vec::new()),
            cache: Mutex::new(HashMap::new()),
            secrets: HashMap::new(),
            config: serde_json::Value::Null,
        }
    }

    #[must_use]
    pub fn with_config(mut self, config: serde_json::Value) -> Self {
        self.config = config;
        self
    }

    #[must_use]
    pub fn with_secret(mut self, key: &str, value: &str) -> Self {
        self.secrets.insert(key.to_owned(), value.to_owned());
        self
    }

    #[must_use]
    pub fn take_requests(&self) -> Vec<HttpRequest> {
        std::mem::take(&mut *self.requests.lock().unwrap())
    }

    #[must_use]
    pub fn take_logs(&self) -> Vec<(LogLevel, String)> {
        std::mem::take(&mut *self.logs.lock().unwrap())
    }
}

/// A JSON response with the given status.
#[must_use]
pub fn json(status: u16, body: &str) -> Outcome<HttpResponse> {
    Outcome::Found(HttpResponse {
        status,
        headers: Vec::new(),
        body: body.as_bytes().to_vec(),
    })
}

#[async_trait]
impl Host for ScriptedHost {
    async fn http(&self, request: HttpRequest) -> Outcome<HttpResponse> {
        self.requests.lock().unwrap().push(request);
        self.responses
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or(Outcome::NotFound)
    }

    fn server_config(&self) -> &serde_json::Value {
        &self.config
    }

    fn server_secret(&self, key: &str) -> Option<String> {
        self.secrets.get(key).cloned()
    }

    async fn cache_get(&self, key: &str) -> Option<Vec<u8>> {
        self.cache.lock().unwrap().get(key).cloned()
    }

    async fn cache_put(&self, key: &str, value: Vec<u8>, _ttl_secs: u64) {
        self.cache.lock().unwrap().insert(key.to_owned(), value);
    }

    fn log(&self, level: LogLevel, message: &str) {
        self.logs.lock().unwrap().push((level, message.to_owned()));
    }
}
