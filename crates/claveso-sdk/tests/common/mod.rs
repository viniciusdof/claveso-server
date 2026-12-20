use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::time::Duration;

use claveso_server::catalog::ScanStatus;
use claveso_server::config::Config;
use claveso_server::db::Database;
use claveso_server::http::build_router;
use claveso_server::settings::Settings;
use claveso_server::state::AppState;

pub struct TempDir(PathBuf);

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

pub fn testdata(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("testdata")
        .join(name)
}

pub struct Server {
    _dir: TempDir,
    pub url: String,
}

pub async fn server(name: &str) -> Result<Server, Box<dyn std::error::Error>> {
    let dir = std::env::temp_dir().join(format!("claveso-sdk-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let album = dir.join("music/Pablo Honey");
    std::fs::create_dir_all(&album)?;
    std::fs::copy(testdata("creep.flac"), album.join("01 Creep.flac"))?;
    std::fs::copy(testdata("cover.png"), album.join("cover.png"))?;

    let mut config = Config::default();
    config.storage.data_dir = dir.join("data");
    let db = Database::open(&config.storage.database_path()).await?;
    let state = AppState::new(config, Settings::default(), db);
    let alice = state.auth().create_user("alice", "password", false).await?;
    state.auth().create_user("root", "password", true).await?;
    let root = std::fs::canonicalize(dir.join("music"))?;
    let root = root.to_str().ok_or("non-UTF-8 temp dir")?;
    let library = state.libraries().create("Music", root, None).await?;
    state.libraries().set_access(library, &[alice]).await?;
    if !state.scanner().start(library, false) {
        return Err("scan did not start".into());
    }
    let finished = async {
        loop {
            match state.scanner().status(library) {
                Some(ScanStatus::Finished { .. }) => return Ok(()),
                Some(ScanStatus::Running { .. }) => {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                other => return Err(format!("scan did not finish: {other:?}")),
            }
        }
    };
    tokio::time::timeout(Duration::from_secs(30), finished)
        .await
        .map_err(|_| "scan timed out")??;

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let url = format!("http://{}", listener.local_addr()?);
    let app = build_router(state)?.into_make_service_with_connect_info::<SocketAddr>();
    tokio::spawn(async move { axum::serve(listener, app).await });
    Ok(Server {
        _dir: TempDir(dir),
        url,
    })
}
