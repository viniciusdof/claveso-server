use std::fmt::Display;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::str::FromStr;

use ipnet::IpNet;
use serde::Deserialize;

use crate::error::ConfigError;

pub const DEFAULT_CONFIG_FILE: &str = "claveso.toml";

const DATABASE_FILE: &str = "claveso.db";

const BACKUPS_DIR: &str = "backups";

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    pub server: ServerConfig,
    pub logging: LoggingConfig,

    pub openapi: OpenApiConfig,

    pub storage: StorageConfig,

    pub streaming: StreamingConfig,

    pub connectors: ConnectorsConfig,

    #[serde(skip)]
    pub file: Option<PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ServerConfig {
    pub host: IpAddr,

    pub port: u16,
    /// Allowed CORS origins (`["*"]` for any).
    pub cors_allowed_origins: Vec<String>,
    #[serde(deserialize_with = "deserialize_proxies")]
    pub trusted_proxies: Vec<IpNet>,
    /// Origin browsers use to reach the server, e.g. `https://music.example.com`.
    pub public_url: Option<String>,
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            host: IpAddr::V4(Ipv4Addr::LOCALHOST),
            port: 3000,
            cors_allowed_origins: Vec::new(),
            trusted_proxies: Vec::new(),
            public_url: None,
        }
    }
}

impl ServerConfig {
    #[must_use]
    pub const fn socket_addr(&self) -> SocketAddr {
        SocketAddr::new(self.host, self.port)
    }

    #[must_use]
    pub fn public_https(&self) -> bool {
        self.public_url
            .as_deref()
            .is_some_and(|url| url.starts_with("https://"))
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
#[serde(default, deny_unknown_fields)]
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
#[serde(default, deny_unknown_fields)]
pub struct OpenApiConfig {
    pub enabled: bool,
}

impl Default for OpenApiConfig {
    fn default() -> Self {
        Self { enabled: true }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct StorageConfig {
    pub data_dir: PathBuf,
    /// Defaults to `<data_dir>/backups`.
    pub backups_dir: Option<PathBuf>,
}

impl Default for StorageConfig {
    fn default() -> Self {
        Self {
            data_dir: PathBuf::from("data"),
            backups_dir: None,
        }
    }
}

impl StorageConfig {
    #[must_use]
    pub fn database_path(&self) -> PathBuf {
        self.data_dir.join(DATABASE_FILE)
    }

    #[must_use]
    pub fn backups_dir(&self) -> PathBuf {
        self.backups_dir
            .clone()
            .unwrap_or_else(|| self.data_dir.join(BACKUPS_DIR))
    }

    #[must_use]
    pub fn covers_dir(&self) -> PathBuf {
        self.data_dir.join("cache").join("covers")
    }

    #[must_use]
    pub fn transcodes_dir(&self) -> PathBuf {
        self.data_dir.join("cache").join("transcodes")
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct StreamingConfig {
    /// Executable used for on-demand transcoding.
    pub ffmpeg_path: PathBuf,
}

impl Default for StreamingConfig {
    fn default() -> Self {
        Self {
            ffmpeg_path: PathBuf::from("ffmpeg"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ConnectorsConfig {
    /// The operator's hard off for every connector request.
    pub outbound: bool,
}

impl Default for ConnectorsConfig {
    fn default() -> Self {
        Self { outbound: true }
    }
}

impl Config {
    /// Defaults, then `CLAVESO_CONFIG` or `claveso.toml`, then `CLAVESO_*` env.
    pub fn load() -> Result<Self, ConfigError> {
        let file = read_optional_config_file()?;
        let file = file
            .as_ref()
            .map(|(path, content)| (path.as_path(), content.as_str()));
        Self::load_from_parts(file, non_empty_env)
    }

    /// A relative `data_dir` set in the file is relative to the file, otherwise to the working directory.
    pub fn load_from_parts(
        file: Option<(&Path, &str)>,
        env: impl Fn(&str) -> Option<String>,
    ) -> Result<Self, ConfigError> {
        let mut config = match file {
            Some((path, content)) => {
                let table: toml::Table = toml::from_str(content)?;
                let sets_data_dir = table
                    .get("storage")
                    .and_then(|storage| storage.get("data_dir"))
                    .is_some();
                let mut config: Self = toml::Value::Table(table).try_into()?;
                let absolute = absolute(path)?;
                if sets_data_dir && let Some(folder) = absolute.parent() {
                    config.storage.data_dir = folder.join(&config.storage.data_dir);
                }
                config.file = Some(absolute);
                config
            }
            None => Self::default(),
        };

        apply_env_overrides(&mut config, env)?;
        config.storage.data_dir = absolute(&config.storage.data_dir)?;
        config.validate()?;
        Ok(config)
    }

    fn validate(&self) -> Result<(), ConfigError> {
        let origins = &self.server.cors_allowed_origins;
        if origins.len() > 1 && origins.iter().any(|origin| origin == "*") {
            return Err(ConfigError::Invalid {
                key: "server.cors_allowed_origins",
                reason: "\"*\" must be the only entry".to_owned(),
            });
        }
        for origin in origins.iter().filter(|origin| *origin != "*") {
            validate_origin(origin).map_err(|reason| ConfigError::Invalid {
                key: "server.cors_allowed_origins",
                reason: format!("{origin:?} {reason}"),
            })?;
        }
        if let Some(url) = &self.server.public_url {
            validate_origin(url).map_err(|reason| ConfigError::Invalid {
                key: "server.public_url",
                reason: format!("{url:?} {reason}"),
            })?;
        }
        Ok(())
    }

    pub fn log_summary(&self) {
        tracing::info!(
            config_file = self
                .file
                .as_deref()
                .map_or_else(|| "none".to_owned(), |path| path.display().to_string()),
            listen = %self.server.socket_addr(),
            public_url = self.server.public_url.as_deref().unwrap_or("none"),
            data_dir = %self.storage.data_dir.display(),
            trusted_proxies = self.server.trusted_proxies.len(),
            cors_allowed_origins = ?self.server.cors_allowed_origins,
            openapi = self.openapi.enabled,
            "configuration loaded"
        );
    }
}

fn validate_origin(origin: &str) -> Result<(), &'static str> {
    let uri: axum::http::Uri = origin.parse().map_err(|_| "is not a valid origin")?;
    let valid = matches!(uri.scheme_str(), Some("http" | "https"))
        && uri
            .authority()
            .is_some_and(|authority| !authority.as_str().contains('@'))
        && uri.path_and_query().is_none_or(|path| path.as_str() == "/")
        && !origin.ends_with('/');
    if !valid {
        return Err("must be scheme://host[:port], without a path or trailing slash");
    }
    if origin != origin.to_ascii_lowercase() {
        return Err("must be lowercase, as browsers send it");
    }
    Ok(())
}

fn absolute(path: &Path) -> Result<PathBuf, ConfigError> {
    std::path::absolute(path).map_err(|source| ConfigError::ResolvePath {
        path: path.to_path_buf(),
        source,
    })
}

fn non_empty_env(key: &str) -> Option<String> {
    std::env::var(key).ok().filter(|v| !v.trim().is_empty())
}

fn read_optional_config_file() -> Result<Option<(PathBuf, String)>, ConfigError> {
    let path = match non_empty_env("CLAVESO_CONFIG") {
        Some(explicit_path) => PathBuf::from(explicit_path),
        None if Path::new(DEFAULT_CONFIG_FILE).exists() => PathBuf::from(DEFAULT_CONFIG_FILE),
        None => return Ok(None),
    };
    let content = std::fs::read_to_string(&path).map_err(|source| ConfigError::ReadFile {
        path: path.clone(),
        source,
    })?;
    Ok(Some((path, content)))
}

fn apply_env_overrides(
    config: &mut Config,
    env: impl Fn(&str) -> Option<String>,
) -> Result<(), ConfigError> {
    let env = |key: &str| env(key).filter(|v| !v.trim().is_empty());
    let server = &mut config.server;
    override_from_env(&env, "CLAVESO_SERVER_HOST", &mut server.host, from_str)?;
    override_from_env(&env, "CLAVESO_SERVER_PORT", &mut server.port, from_str)?;
    override_from_env(
        &env,
        "CLAVESO_SERVER_CORS_ALLOWED_ORIGINS",
        &mut server.cors_allowed_origins,
        |value| csv(value, |origin| Ok(origin.to_owned())),
    )?;
    override_from_env(
        &env,
        "CLAVESO_SERVER_TRUSTED_PROXIES",
        &mut server.trusted_proxies,
        |value| csv(value, parse_proxy),
    )?;
    override_from_env(
        &env,
        "CLAVESO_SERVER_PUBLIC_URL",
        &mut server.public_url,
        |value| Ok(Some(value.to_owned())),
    )?;
    override_from_env(
        &env,
        "CLAVESO_STORAGE_DATA_DIR",
        &mut config.storage.data_dir,
        |value| Ok(PathBuf::from(value)),
    )?;
    override_from_env(
        &env,
        "CLAVESO_STORAGE_BACKUPS_DIR",
        &mut config.storage.backups_dir,
        |value| Ok(Some(PathBuf::from(value))),
    )?;
    override_from_env(
        &env,
        "CLAVESO_STREAMING_FFMPEG_PATH",
        &mut config.streaming.ffmpeg_path,
        |value| Ok(PathBuf::from(value)),
    )?;
    override_from_env(
        &env,
        "CLAVESO_CONNECTORS_OUTBOUND",
        &mut config.connectors.outbound,
        parse_bool,
    )?;
    let filter_key = if env("CLAVESO_LOGGING_FILTER").is_some() {
        "CLAVESO_LOGGING_FILTER"
    } else {
        "RUST_LOG"
    };
    override_from_env(&env, filter_key, &mut config.logging.filter, |value| {
        Ok(value.to_owned())
    })?;
    override_from_env(
        &env,
        "CLAVESO_LOGGING_FORMAT",
        &mut config.logging.format,
        parse_log_format,
    )?;
    override_from_env(
        &env,
        "CLAVESO_OPENAPI_ENABLED",
        &mut config.openapi.enabled,
        parse_bool,
    )
}

fn override_from_env<T>(
    env: &impl Fn(&str) -> Option<String>,
    key: &'static str,
    target: &mut T,
    parse: impl Fn(&str) -> Result<T, String>,
) -> Result<(), ConfigError> {
    let Some(value) = env(key) else {
        return Ok(());
    };
    match parse(value.trim()) {
        Ok(parsed) => {
            *target = parsed;
            Ok(())
        }
        Err(reason) => Err(ConfigError::InvalidEnv { key, value, reason }),
    }
}

fn from_str<T: FromStr<Err: Display>>(value: &str) -> Result<T, String> {
    value.parse().map_err(|err: T::Err| err.to_string())
}

fn csv<T>(value: &str, parse: impl Fn(&str) -> Result<T, String>) -> Result<Vec<T>, String> {
    value
        .split(',')
        .map(str::trim)
        .filter(|item| !item.is_empty())
        .map(parse)
        .collect()
}

fn parse_log_format(value: &str) -> Result<LogFormat, String> {
    match value.to_ascii_lowercase().as_str() {
        "pretty" => Ok(LogFormat::Pretty),
        "json" => Ok(LogFormat::Json),
        _ => Err("expected \"pretty\" or \"json\"".to_owned()),
    }
}

fn parse_bool(value: &str) -> Result<bool, String> {
    match value.to_ascii_lowercase().as_str() {
        "true" | "1" => Ok(true),
        "false" | "0" => Ok(false),
        _ => Err("expected \"true\", \"false\", \"1\", or \"0\"".to_owned()),
    }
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

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::net::Ipv4Addr;

    use super::*;

    const FILE: &str = "/etc/claveso/claveso.toml";

    fn load_with_env(toml: Option<&str>, envs: &[(&str, &str)]) -> Result<Config, ConfigError> {
        let envs: HashMap<&str, &str> = envs.iter().copied().collect();
        Config::load_from_parts(toml.map(|toml| (Path::new(FILE), toml)), |k| {
            envs.get(k).map(|v| (*v).to_owned())
        })
    }

    fn load_toml(toml: &str) -> Result<Config, ConfigError> {
        load_with_env(Some(toml), &[])
    }

    fn in_cwd(path: &str) -> PathBuf {
        std::env::current_dir().unwrap().join(path)
    }

    #[test]
    fn loads_defaults_when_no_file_or_env() {
        let config = load_with_env(None, &[]).unwrap();
        assert_eq!(config.file, None);
        assert_eq!(config.server.host, IpAddr::V4(Ipv4Addr::LOCALHOST));
        assert_eq!(config.server.port, 3000);
        assert_eq!(config.server.cors_allowed_origins, Vec::<String>::new());
        assert_eq!(config.logging.format, LogFormat::Pretty);
        assert!(config.openapi.enabled);
        assert!(config.connectors.outbound);
        assert_eq!(config.storage.database_path(), in_cwd("data/claveso.db"));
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
        let config = load_with_env(
            Some(toml),
            &[
                ("CLAVESO_SERVER_PORT", "9090"),
                (
                    "CLAVESO_SERVER_CORS_ALLOWED_ORIGINS",
                    "https://a.example.com, https://b.example.com",
                ),
                ("CLAVESO_OPENAPI_ENABLED", "true"),
                ("CLAVESO_STORAGE_DATA_DIR", "/var/lib/claveso"),
            ],
        )
        .unwrap();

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
    fn every_field_has_an_env_variable() {
        let config = load_with_env(
            None,
            &[
                ("CLAVESO_SERVER_HOST", "0.0.0.0"),
                ("CLAVESO_SERVER_PORT", "9090"),
                (
                    "CLAVESO_SERVER_CORS_ALLOWED_ORIGINS",
                    "https://a.example.com",
                ),
                ("CLAVESO_SERVER_TRUSTED_PROXIES", "10.0.0.0/8"),
                ("CLAVESO_SERVER_PUBLIC_URL", "https://music.example.com"),
                ("CLAVESO_STORAGE_DATA_DIR", "/srv/claveso"),
                ("CLAVESO_STREAMING_FFMPEG_PATH", "/opt/ffmpeg"),
                ("CLAVESO_CONNECTORS_OUTBOUND", "false"),
                ("CLAVESO_LOGGING_FILTER", "debug"),
                ("CLAVESO_LOGGING_FORMAT", "json"),
                ("CLAVESO_OPENAPI_ENABLED", "false"),
            ],
        )
        .unwrap();
        let Config {
            server:
                ServerConfig {
                    host,
                    port,
                    cors_allowed_origins,
                    trusted_proxies,
                    public_url,
                },
            logging: LoggingConfig { filter, format },
            openapi: OpenApiConfig { enabled },
            storage: StorageConfig { data_dir, .. },
            streaming: StreamingConfig { ffmpeg_path },
            connectors: ConnectorsConfig { outbound },
            file: _,
        } = config;
        let defaults = Config::default();
        assert_ne!(host, defaults.server.host);
        assert_ne!(port, defaults.server.port);
        assert_ne!(cors_allowed_origins, defaults.server.cors_allowed_origins);
        assert_ne!(trusted_proxies, defaults.server.trusted_proxies);
        assert_ne!(public_url, defaults.server.public_url);
        assert_ne!(data_dir, defaults.storage.data_dir);
        assert_ne!(ffmpeg_path, defaults.streaming.ffmpeg_path);
        assert_ne!(outbound, defaults.connectors.outbound);
        assert_ne!(filter, defaults.logging.filter);
        assert_ne!(format, defaults.logging.format);
        assert_ne!(enabled, defaults.openapi.enabled);
    }

    #[test]
    fn logging_filter_prefers_its_own_variable_over_rust_log() {
        let rust_log = load_with_env(None, &[("RUST_LOG", "trace")]).unwrap();
        assert_eq!(rust_log.logging.filter, "trace");

        let both = load_with_env(
            None,
            &[("RUST_LOG", "trace"), ("CLAVESO_LOGGING_FILTER", "debug")],
        )
        .unwrap();
        assert_eq!(both.logging.filter, "debug");
    }

    #[test]
    fn ignores_empty_env_overrides() {
        let config = load_with_env(
            None,
            &[
                ("CLAVESO_SERVER_HOST", ""),
                ("CLAVESO_SERVER_PORT", "   "),
                ("CLAVESO_LOGGING_FILTER", ""),
                ("CLAVESO_LOGGING_FORMAT", ""),
                ("CLAVESO_OPENAPI_ENABLED", " "),
                ("CLAVESO_STORAGE_DATA_DIR", ""),
                ("CLAVESO_STREAMING_FFMPEG_PATH", ""),
            ],
        )
        .unwrap();
        assert_eq!(config, load_with_env(None, &[]).unwrap());
    }

    #[test]
    fn trusted_proxies_accept_addresses_and_ranges() {
        let toml = "[server]\ntrusted_proxies = [\"10.0.0.0/8\", \"::1\"]\n";
        let config = load_toml(toml).unwrap();
        assert_eq!(
            config.server.trusted_proxies,
            [
                "10.0.0.0/8".parse::<IpNet>().unwrap(),
                "::1/128".parse().unwrap()
            ]
        );

        let config = load_with_env(
            Some(toml),
            &[("CLAVESO_SERVER_TRUSTED_PROXIES", "172.16.0.0/12, 192.0.2.1")],
        )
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
            load_toml(bad_toml),
            Err(ConfigError::ParseToml(_))
        ));
        let err =
            load_with_env(None, &[("CLAVESO_SERVER_TRUSTED_PROXIES", "10.0.0.0/33")]).unwrap_err();
        assert!(matches!(
            err,
            ConfigError::InvalidEnv {
                key: "CLAVESO_SERVER_TRUSTED_PROXIES",
                ..
            }
        ));
    }

    #[test]
    fn rejects_invalid_env_values_naming_the_variable() {
        for (key, value) in [
            ("CLAVESO_SERVER_HOST", "localhost"),
            ("CLAVESO_SERVER_PORT", "not-a-port"),
            ("CLAVESO_LOGGING_FORMAT", "xml"),
            ("CLAVESO_OPENAPI_ENABLED", "yes"),
        ] {
            let err = load_with_env(None, &[(key, value)]).unwrap_err();
            assert!(
                matches!(err, ConfigError::InvalidEnv { key: k, .. } if k == key),
                "{key}"
            );
        }
    }

    #[test]
    fn rejects_unknown_keys() {
        for toml in [
            "[server]\ntrusted_proxys = [\"10.0.0.0/8\"]\n",
            "[auth]\nmin_password_chars = 4\n",
            "listen = \"0.0.0.0\"\n",
        ] {
            assert!(
                matches!(load_toml(toml), Err(ConfigError::ParseToml(_))),
                "{toml}"
            );
        }
    }

    #[test]
    fn relative_data_dir_follows_its_source() {
        let from_file = load_toml("[storage]\ndata_dir = \"state\"\n").unwrap();
        assert_eq!(from_file.storage.data_dir, Path::new("/etc/claveso/state"));
        assert_eq!(from_file.file.as_deref(), Some(Path::new(FILE)));

        let unset_in_file = load_toml("[server]\nport = 4000\n").unwrap();
        assert_eq!(unset_in_file.storage.data_dir, in_cwd("data"));

        let from_env = load_with_env(
            Some("[storage]\ndata_dir = \"state\"\n"),
            &[("CLAVESO_STORAGE_DATA_DIR", "env-data")],
        )
        .unwrap();
        assert_eq!(from_env.storage.data_dir, in_cwd("env-data"));

        let absolute = load_toml("[storage]\ndata_dir = \"/srv/claveso\"\n").unwrap();
        assert_eq!(absolute.storage.data_dir, Path::new("/srv/claveso"));
    }

    #[test]
    fn cors_origins_must_be_bare_lowercase_origins() {
        for good in ["*", "https://app.example.com", "http://localhost:5173"] {
            let config = load_with_env(None, &[("CLAVESO_SERVER_CORS_ALLOWED_ORIGINS", good)]);
            assert!(config.is_ok(), "{good}");
        }
        for bad in [
            "*, https://app.example.com",
            "https://app.example.com/",
            "https://app.example.com/path",
            "app.example.com",
            "ftp://app.example.com",
            "https://user@app.example.com",
            "https://App.example.com",
        ] {
            let err = load_with_env(None, &[("CLAVESO_SERVER_CORS_ALLOWED_ORIGINS", bad)]);
            assert!(
                matches!(
                    err,
                    Err(ConfigError::Invalid {
                        key: "server.cors_allowed_origins",
                        ..
                    })
                ),
                "{bad}"
            );
        }
    }

    #[test]
    fn public_url_must_be_a_bare_origin() {
        let config = load_toml("[server]\npublic_url = \"https://music.example.com\"\n").unwrap();
        assert!(config.server.public_https());
        assert!(!Config::default().server.public_https());
        for bad in ["https://music.example.com/", "music.example.com"] {
            let err = load_with_env(None, &[("CLAVESO_SERVER_PUBLIC_URL", bad)]);
            assert!(
                matches!(
                    err,
                    Err(ConfigError::Invalid {
                        key: "server.public_url",
                        ..
                    })
                ),
                "{bad}"
            );
        }
    }

    #[test]
    fn documented_example_matches_the_defaults() {
        let example = include_str!("../../../claveso.toml.example");
        let mut config = load_toml(example).unwrap();
        assert_eq!(config.storage.data_dir, Path::new("/etc/claveso/data"));
        config.file = None;
        config.storage.data_dir = in_cwd("data");
        assert_eq!(config, load_with_env(None, &[]).unwrap());

        let public_url = example.replace("# public_url", "public_url");
        assert!(load_toml(&public_url).unwrap().server.public_url.is_some());
    }
}
