use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::num::NonZeroU32;
use std::path::{Path, PathBuf};
use std::time::Duration;

use ipnet::IpNet;
use serde::Deserialize;

use crate::auth::AdminSessionLimits;
use crate::error::ConfigError;

pub const DEFAULT_CONFIG_FILE: &str = "claveso.toml";

const DATABASE_FILE: &str = "claveso.db";

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub struct Config {
    pub server: ServerConfig,
    pub logging: LoggingConfig,

    pub openapi: OpenApiConfig,

    pub storage: StorageConfig,

    pub auth: AuthConfig,

    pub tags: TagsConfig,

    pub connect: ConnectConfig,

    pub scan: ScanConfig,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub struct ScanConfig {
    /// Minutes between scans of every library, starting at boot; 0 turns them off.
    pub interval_minutes: u32,
}

impl Default for ScanConfig {
    fn default() -> Self {
        Self {
            interval_minutes: 60,
        }
    }
}

impl ScanConfig {
    #[must_use]
    pub fn interval(&self) -> Option<Duration> {
        (self.interval_minutes > 0).then(|| Duration::from_mins(u64::from(self.interval_minutes)))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub struct ConnectConfig {
    /// How long a disconnected device stays in its session before it is dropped.
    pub presence_grace_secs: u32,
}

impl Default for ConnectConfig {
    fn default() -> Self {
        Self {
            presence_grace_secs: 30,
        }
    }
}

impl ConnectConfig {
    #[must_use]
    pub fn presence_grace(&self) -> Duration {
        Duration::from_secs(u64::from(self.presence_grace_secs))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub struct TagsConfig {
    /// Only split single-valued artist tags; multi-valued `ARTISTS` are taken as they are.
    pub artist_separators: Vec<String>,
    pub role_separators: Vec<String>,
    pub genre_separators: Vec<String>,
    pub split_exceptions: Vec<String>,
}

impl Default for TagsConfig {
    fn default() -> Self {
        let strings = |values: &[&str]| values.iter().map(|&v| v.to_owned()).collect();
        Self {
            artist_separators: strings(&[" / ", " feat. ", " feat ", " ft. ", " ft ", ";"]),
            role_separators: strings(&["/", ";"]),
            genre_separators: strings(&[";", "/", ","]),
            split_exceptions: strings(&["AC/DC"]),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub struct AuthConfig {
    /// Burst per client address (IPv6: per /64), refilled over a minute.
    pub login_attempts_per_minute: NonZeroU32,
    pub admin_session_idle_minutes: NonZeroU32,
    pub admin_session_max_hours: NonZeroU32,
    pub min_password_chars: NonZeroU32,
}

impl Default for AuthConfig {
    fn default() -> Self {
        Self {
            login_attempts_per_minute: NonZeroU32::new(5).unwrap_or(NonZeroU32::MIN),
            admin_session_idle_minutes: NonZeroU32::new(30).unwrap_or(NonZeroU32::MIN),
            admin_session_max_hours: NonZeroU32::new(12).unwrap_or(NonZeroU32::MIN),
            min_password_chars: NonZeroU32::new(8).unwrap_or(NonZeroU32::MIN),
        }
    }
}

impl AuthConfig {
    #[must_use]
    pub fn admin_session_limits(&self) -> AdminSessionLimits {
        AdminSessionLimits {
            idle: Duration::from_mins(u64::from(self.admin_session_idle_minutes.get())),
            max: Duration::from_hours(u64::from(self.admin_session_max_hours.get())),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub struct ServerConfig {
    pub host: IpAddr,

    pub port: u16,
    /// Allowed CORS origins (`["*"]` for any).
    pub cors_allowed_origins: Vec<String>,
    #[serde(deserialize_with = "deserialize_proxies")]
    pub trusted_proxies: Vec<IpNet>,
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            host: IpAddr::V4(Ipv4Addr::LOCALHOST),
            port: 3000,
            cors_allowed_origins: Vec::new(),
            trusted_proxies: Vec::new(),
        }
    }
}

impl ServerConfig {
    #[must_use]
    pub const fn socket_addr(&self) -> SocketAddr {
        SocketAddr::new(self.host, self.port)
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LogFormat {
    #[default]
    Pretty,

    Json,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub struct LoggingConfig {
    pub filter: String,

    pub format: LogFormat,
}

impl Default for LoggingConfig {
    fn default() -> Self {
        Self {
            filter: "warn,claveso_server=info".to_owned(),
            format: LogFormat::Pretty,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub struct OpenApiConfig {
    pub enabled: bool,
}

impl Default for OpenApiConfig {
    fn default() -> Self {
        Self { enabled: true }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub struct StorageConfig {
    pub data_dir: PathBuf,
}

impl Default for StorageConfig {
    fn default() -> Self {
        Self {
            data_dir: PathBuf::from("data"),
        }
    }
}

impl StorageConfig {
    #[must_use]
    pub fn database_path(&self) -> PathBuf {
        self.data_dir.join(DATABASE_FILE)
    }

    #[must_use]
    pub fn covers_dir(&self) -> PathBuf {
        self.data_dir.join("cache").join("covers")
    }
}

impl Config {
    /// Defaults, then `CLAVESO_CONFIG` or `claveso.toml`, then `CLAVESO_*` env.
    pub fn load() -> Result<Self, ConfigError> {
        let toml_content = read_optional_config_file()?;
        Self::load_from_parts(toml_content.as_deref(), non_empty_env)
    }

    pub fn load_from_parts(
        toml_content: Option<&str>,
        env: impl Fn(&str) -> Option<String>,
    ) -> Result<Self, ConfigError> {
        let mut config = match toml_content {
            Some(content) => toml::from_str::<Self>(content)?,
            None => Self::default(),
        };

        apply_env_overrides(&mut config, env)?;
        Ok(config)
    }
}

fn non_empty_env(key: &str) -> Option<String> {
    std::env::var(key).ok().filter(|v| !v.trim().is_empty())
}

fn read_optional_config_file() -> Result<Option<String>, ConfigError> {
    if let Some(explicit_path) = non_empty_env("CLAVESO_CONFIG") {
        let path = PathBuf::from(explicit_path);
        let content = std::fs::read_to_string(&path).map_err(|source| ConfigError::ReadFile {
            path: path.clone(),
            source,
        })?;
        return Ok(Some(content));
    }

    let default_path = Path::new(DEFAULT_CONFIG_FILE);
    if default_path.exists() {
        let content =
            std::fs::read_to_string(default_path).map_err(|source| ConfigError::ReadFile {
                path: default_path.to_path_buf(),
                source,
            })?;
        return Ok(Some(content));
    }

    Ok(None)
}

fn apply_env_overrides(
    config: &mut Config,
    env: impl Fn(&str) -> Option<String>,
) -> Result<(), ConfigError> {
    let env = |key: &str| env(key).filter(|v| !v.trim().is_empty());

    if let Some(value) = env("CLAVESO_HOST") {
        config.server.host = value
            .parse::<IpAddr>()
            .map_err(|err| ConfigError::InvalidEnv {
                key: "CLAVESO_HOST",
                value,
                reason: err.to_string(),
            })?;
    }

    if let Some(value) = env("CLAVESO_PORT") {
        config.server.port = value
            .parse::<u16>()
            .map_err(|err| ConfigError::InvalidEnv {
                key: "CLAVESO_PORT",
                value,
                reason: err.to_string(),
            })?;
    }

    if let Some(value) = env("CLAVESO_CORS_ALLOWED_ORIGINS") {
        config.server.cors_allowed_origins = value
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
            .collect();
    }

    if let Some(value) = env("CLAVESO_TRUSTED_PROXIES") {
        config.server.trusted_proxies = value
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(parse_proxy)
            .collect::<Result<_, _>>()
            .map_err(|reason| ConfigError::InvalidEnv {
                key: "CLAVESO_TRUSTED_PROXIES",
                value: value.clone(),
                reason,
            })?;
    }

    if let Some(value) = env("CLAVESO_DATA_DIR") {
        config.storage.data_dir = PathBuf::from(value);
    }

    if let Some(value) = env("CLAVESO_LOG_FILTER").or_else(|| env("RUST_LOG")) {
        config.logging.filter = value;
    }

    if let Some(value) = env("CLAVESO_LOG_FORMAT") {
        config.logging.format = match value.to_ascii_lowercase().as_str() {
            "pretty" => LogFormat::Pretty,
            "json" => LogFormat::Json,
            _ => {
                return Err(ConfigError::InvalidEnv {
                    key: "CLAVESO_LOG_FORMAT",
                    value,
                    reason: "expected \"pretty\" or \"json\"".to_owned(),
                });
            }
        };
    }

    if let Some(value) = env("CLAVESO_OPENAPI_ENABLED") {
        config.openapi.enabled = parse_bool(&value).ok_or_else(|| ConfigError::InvalidEnv {
            key: "CLAVESO_OPENAPI_ENABLED",
            value,
            reason: "expected \"true\", \"false\", \"1\", or \"0\"".to_owned(),
        })?;
    }

    apply_tag_overrides(&mut config.tags, env)?;

    let auth = &mut config.auth;
    for (key, target) in [
        (
            "CLAVESO_LOGIN_ATTEMPTS_PER_MINUTE",
            &mut auth.login_attempts_per_minute,
        ),
        (
            "CLAVESO_ADMIN_SESSION_IDLE_MINUTES",
            &mut auth.admin_session_idle_minutes,
        ),
        (
            "CLAVESO_ADMIN_SESSION_MAX_HOURS",
            &mut auth.admin_session_max_hours,
        ),
        ("CLAVESO_MIN_PASSWORD_CHARS", &mut auth.min_password_chars),
    ] {
        if let Some(value) = env(key) {
            *target = value
                .trim()
                .parse()
                .map_err(|err: std::num::ParseIntError| ConfigError::InvalidEnv {
                    key,
                    value,
                    reason: err.to_string(),
                })?;
        }
    }

    apply_u32_overrides(config, env)
}

fn apply_u32_overrides(
    config: &mut Config,
    env: impl Fn(&str) -> Option<String>,
) -> Result<(), ConfigError> {
    for (key, target) in [
        (
            "CLAVESO_CONNECT_PRESENCE_GRACE_SECS",
            &mut config.connect.presence_grace_secs,
        ),
        (
            "CLAVESO_SCAN_INTERVAL_MINUTES",
            &mut config.scan.interval_minutes,
        ),
    ] {
        if let Some(value) = env(key) {
            *target = value
                .trim()
                .parse()
                .map_err(|err: std::num::ParseIntError| ConfigError::InvalidEnv {
                    key,
                    value,
                    reason: err.to_string(),
                })?;
        }
    }
    Ok(())
}

fn apply_tag_overrides(
    tags: &mut TagsConfig,
    env: impl Fn(&str) -> Option<String>,
) -> Result<(), ConfigError> {
    for (key, target) in [
        (
            "CLAVESO_TAGS_ARTIST_SEPARATORS",
            &mut tags.artist_separators,
        ),
        ("CLAVESO_TAGS_ROLE_SEPARATORS", &mut tags.role_separators),
        ("CLAVESO_TAGS_GENRE_SEPARATORS", &mut tags.genre_separators),
        ("CLAVESO_TAGS_SPLIT_EXCEPTIONS", &mut tags.split_exceptions),
    ] {
        if let Some(value) = env(key) {
            *target = serde_json::from_str(&value).map_err(|err| ConfigError::InvalidEnv {
                key,
                value,
                reason: format!("expected a JSON array of strings: {err}"),
            })?;
        }
    }
    Ok(())
}

fn parse_proxy(value: &str) -> Result<IpNet, String> {
    value
        .parse::<IpNet>()
        .or_else(|_| value.parse::<IpAddr>().map(IpNet::from))
        .map_err(|_| format!("{value:?} is not an IP address or CIDR range"))
}

fn deserialize_proxies<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Vec<IpNet>, D::Error> {
    Vec::<String>::deserialize(deserializer)?
        .iter()
        .map(|value| parse_proxy(value.trim()).map_err(serde::de::Error::custom))
        .collect()
}

fn parse_bool(value: &str) -> Option<bool> {
    match value.trim().to_ascii_lowercase().as_str() {
        "true" | "1" => Some(true),
        "false" | "0" => Some(false),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::net::Ipv4Addr;

    use super::*;

    #[test]
    fn loads_defaults_when_no_file_or_env() {
        let config = Config::load_from_parts(None, |_| None).unwrap();
        assert_eq!(config.server.host, IpAddr::V4(Ipv4Addr::LOCALHOST));
        assert_eq!(config.server.port, 3000);
        assert_eq!(config.server.cors_allowed_origins, Vec::<String>::new());
        assert_eq!(config.logging.format, LogFormat::Pretty);
        assert!(config.openapi.enabled);
        assert_eq!(
            config.storage.database_path(),
            Path::new("data").join("claveso.db")
        );
    }

    #[test]
    fn layers_toml_and_env_overrides() {
        let toml = r#"
[server]
host = "0.0.0.0"
port = 8080
cors_allowed_origins = ["https://app.example.com"]

[logging]
format = "json"

[openapi]
enabled = false

[storage]
data_dir = "/srv/claveso"
"#;
        let envs = HashMap::from([
            ("CLAVESO_PORT", "9090"),
            (
                "CLAVESO_CORS_ALLOWED_ORIGINS",
                "https://a.example.com, https://b.example.com",
            ),
            ("CLAVESO_OPENAPI_ENABLED", "true"),
            ("CLAVESO_DATA_DIR", "/var/lib/claveso"),
        ]);

        let config =
            Config::load_from_parts(Some(toml), |k| envs.get(k).map(|v| (*v).to_owned())).unwrap();

        assert_eq!(config.server.host, IpAddr::V4(Ipv4Addr::UNSPECIFIED));
        assert_eq!(config.server.port, 9090);
        assert_eq!(
            config.server.cors_allowed_origins,
            vec!["https://a.example.com", "https://b.example.com"]
        );
        assert_eq!(config.logging.format, LogFormat::Json);
        assert!(config.openapi.enabled);
        assert_eq!(config.storage.data_dir, Path::new("/var/lib/claveso"));
    }

    #[test]
    fn tag_separators_come_from_toml_or_json_env() {
        let toml = r#"
[tags]
artist_separators = [" & "]
"#;
        let config = Config::load_from_parts(Some(toml), |k| {
            (k == "CLAVESO_TAGS_GENRE_SEPARATORS").then(|| r#"[",", " / "]"#.to_owned())
        })
        .unwrap();
        assert_eq!(config.tags.artist_separators, [" & "]);
        assert_eq!(config.tags.genre_separators, [",", " / "]);
        assert_eq!(
            config.tags.split_exceptions,
            ["AC/DC"],
            "unset fields keep defaults"
        );

        let err = Config::load_from_parts(None, |k| {
            (k == "CLAVESO_TAGS_ROLE_SEPARATORS").then(|| "/,;".to_owned())
        })
        .unwrap_err();
        assert!(matches!(
            err,
            ConfigError::InvalidEnv {
                key: "CLAVESO_TAGS_ROLE_SEPARATORS",
                ..
            }
        ));
    }

    #[test]
    fn ignores_empty_env_overrides() {
        let envs = HashMap::from([
            ("CLAVESO_HOST", ""),
            ("CLAVESO_PORT", "   "),
            ("CLAVESO_LOG_FILTER", ""),
            ("CLAVESO_LOG_FORMAT", ""),
            ("CLAVESO_OPENAPI_ENABLED", " "),
            ("CLAVESO_DATA_DIR", ""),
        ]);

        let config =
            Config::load_from_parts(None, |k| envs.get(k).map(|v| (*v).to_owned())).unwrap();
        assert_eq!(config, Config::default());
    }

    #[test]
    fn trusted_proxies_accept_addresses_and_ranges() {
        let toml = "[server]\ntrusted_proxies = [\"10.0.0.0/8\", \"::1\"]\n";
        let config = Config::load_from_parts(Some(toml), |_| None).unwrap();
        assert_eq!(
            config.server.trusted_proxies,
            [
                "10.0.0.0/8".parse::<IpNet>().unwrap(),
                "::1/128".parse().unwrap()
            ]
        );

        let config = Config::load_from_parts(Some(toml), |k| {
            (k == "CLAVESO_TRUSTED_PROXIES").then(|| "172.16.0.0/12, 192.0.2.1".to_owned())
        })
        .unwrap();
        assert_eq!(
            config.server.trusted_proxies,
            [
                "172.16.0.0/12".parse::<IpNet>().unwrap(),
                "192.0.2.1/32".parse().unwrap()
            ]
        );

        let bad_toml = "[server]\ntrusted_proxies = [\"proxy.local\"]\n";
        assert!(matches!(
            Config::load_from_parts(Some(bad_toml), |_| None),
            Err(ConfigError::ParseToml(_))
        ));
        let err = Config::load_from_parts(None, |k| {
            (k == "CLAVESO_TRUSTED_PROXIES").then(|| "10.0.0.0/33".to_owned())
        })
        .unwrap_err();
        assert!(matches!(
            err,
            ConfigError::InvalidEnv {
                key: "CLAVESO_TRUSTED_PROXIES",
                ..
            }
        ));
    }

    #[test]
    fn admin_session_limits_layer_and_convert() {
        assert_eq!(
            Config::default().auth.admin_session_limits(),
            AdminSessionLimits {
                idle: Duration::from_mins(30),
                max: Duration::from_hours(12),
            }
        );

        let toml = "[auth]\nadmin_session_idle_minutes = 10\nadmin_session_max_hours = 2\n";
        let config = Config::load_from_parts(Some(toml), |k| {
            (k == "CLAVESO_ADMIN_SESSION_MAX_HOURS").then(|| "4".to_owned())
        })
        .unwrap();
        assert_eq!(
            config.auth.admin_session_limits(),
            AdminSessionLimits {
                idle: Duration::from_mins(10),
                max: Duration::from_hours(4),
            }
        );

        for key in [
            "CLAVESO_ADMIN_SESSION_IDLE_MINUTES",
            "CLAVESO_ADMIN_SESSION_MAX_HOURS",
            "CLAVESO_MIN_PASSWORD_CHARS",
        ] {
            let err = Config::load_from_parts(None, |k| (k == key).then(|| "0".to_owned()));
            assert!(
                matches!(err, Err(ConfigError::InvalidEnv { key: k, .. }) if k == key),
                "{key}"
            );
        }
    }

    #[test]
    fn min_password_chars_defaults_to_8_and_allows_1() {
        assert_eq!(Config::default().auth.min_password_chars.get(), 8);
        let config = Config::load_from_parts(None, |k| {
            (k == "CLAVESO_MIN_PASSWORD_CHARS").then(|| "1".to_owned())
        })
        .unwrap();
        assert_eq!(config.auth.min_password_chars.get(), 1);
    }

    #[test]
    fn login_attempts_layer_and_reject_zero() {
        assert_eq!(Config::default().auth.login_attempts_per_minute.get(), 5);

        let toml = "[auth]\nlogin_attempts_per_minute = 20\n";
        let config = Config::load_from_parts(Some(toml), |_| None).unwrap();
        assert_eq!(config.auth.login_attempts_per_minute.get(), 20);

        let config = Config::load_from_parts(Some(toml), |k| {
            (k == "CLAVESO_LOGIN_ATTEMPTS_PER_MINUTE").then(|| "30".to_owned())
        })
        .unwrap();
        assert_eq!(config.auth.login_attempts_per_minute.get(), 30);

        let toml_zero = "[auth]\nlogin_attempts_per_minute = 0\n";
        assert!(matches!(
            Config::load_from_parts(Some(toml_zero), |_| None),
            Err(ConfigError::ParseToml(_))
        ));
        let err = Config::load_from_parts(None, |k| {
            (k == "CLAVESO_LOGIN_ATTEMPTS_PER_MINUTE").then(|| "0".to_owned())
        })
        .unwrap_err();
        assert!(matches!(
            err,
            ConfigError::InvalidEnv {
                key: "CLAVESO_LOGIN_ATTEMPTS_PER_MINUTE",
                ..
            }
        ));
    }

    #[test]
    fn rejects_invalid_port_env() {
        let err = Config::load_from_parts(None, |k| {
            (k == "CLAVESO_PORT").then(|| "not-a-port".to_owned())
        })
        .unwrap_err();
        assert!(matches!(
            err,
            ConfigError::InvalidEnv {
                key: "CLAVESO_PORT",
                ..
            }
        ));
    }
}
