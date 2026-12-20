mod connectors;
mod libraries;
pub(crate) mod now;
mod server;
mod settings;
mod users;
mod welcome;

use axum::Router;
use axum::extract::{Path, Query, State};
use axum::http::HeaderMap;
use axum::middleware::{from_fn, from_fn_with_state};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};

use crate::http::error::HttpError;
use crate::state::AppState;
use crate::web::{self, Fields, SignedIn, render};

/// The signed-in browser; every `/admin` route requires the admin role.
type AdminSignIn = SignedIn;
pub(crate) use crate::web::{Shell, capitalize, format_utc};

pub fn router(state: AppState) -> Router {
    Router::new()
        .route("/admin", get(now::page))
        .route("/admin/now/listening", get(now::listening_fragment))
        .route("/admin/status", get(now::status))
        .route("/admin/covers/{id}", get(cover))
        .route("/admin/welcome", get(welcome::start))
        .route(
            "/admin/welcome/folder",
            get(welcome::folder).post(welcome::add_folder),
        )
        .route("/admin/welcome/scan/{id}", get(welcome::scan))
        .route(
            "/admin/welcome/users",
            get(welcome::users).post(welcome::add_user),
        )
        .route("/admin/users", get(users::list).post(users::create))
        .route("/admin/users/{id}", get(users::show))
        .route(
            "/admin/users/{id}/devices/{device_id}/revoke",
            post(users::revoke_device),
        )
        .route(
            "/admin/users/{id}/devices/{device_id}/shared",
            post(users::share_device),
        )
        .route(
            "/admin/users/{id}/sign-ins/{sign_in_id}/revoke",
            post(users::end_sign_in),
        )
        .route("/admin/users/{id}/delete", post(users::delete))
        .route("/admin/users/{id}/role", post(users::set_role))
        .route("/admin/users/{id}/password", post(users::set_password))
        .route("/admin/access", post(users::set_access))
        .route(
            "/admin/libraries",
            get(libraries::list).post(libraries::create),
        )
        .route("/admin/libraries/new", get(libraries::new))
        .route("/admin/libraries/scan", post(libraries::scan_all))
        .route("/admin/libraries/browse", get(libraries::browse))
        .route("/admin/libraries/{id}", get(libraries::show))
        .route("/admin/libraries/{id}/delete", post(libraries::delete))
        .route(
            "/admin/libraries/{id}/scan",
            get(libraries::scan_status).post(libraries::start_scan),
        )
        .route("/admin/settings", get(settings::index))
        .route(
            "/admin/settings/profiles",
            get(settings::profiles_page).post(settings::add_profile),
        )
        .route(
            "/admin/settings/profiles/defaults",
            post(settings::restore_profiles),
        )
        .route(
            "/admin/settings/profiles/{id}/delete",
            post(settings::delete_profile),
        )
        .route(
            "/admin/settings/{section}",
            get(settings::page).post(settings::save),
        )
        .route("/admin/settings/backups/now", post(settings::backup_now))
        .route("/admin/connectors", get(connectors::page))
        .route("/admin/connectors/{id}/toggle", post(connectors::toggle))
        .route(
            "/admin/connectors/{id}/config",
            post(connectors::save_config),
        )
        .route(
            "/admin/connectors/{id}/interval",
            post(connectors::save_interval),
        )
        .route("/admin/connectors/order", post(connectors::move_connector))
        .layer(from_fn(web::require_admin))
        .layer(from_fn(web::require_sign_in))
        .layer(from_fn_with_state(state.clone(), web::load_sign_in))
        .layer(from_fn_with_state(state.clone(), web::reject_cross_site))
        .with_state(state)
}

#[derive(serde::Deserialize)]
struct CoverQuery {
    size: Option<u32>,
}

async fn cover(
    State(state): State<AppState>,
    _: AdminSignIn,
    Path(id): Path<i64>,
    Query(query): Query<CoverQuery>,
    headers: HeaderMap,
) -> Response {
    if query
        .size
        .is_some_and(|size| !claveso_protocol::limits::COVER_SIZES.contains(&size))
    {
        return HttpError::not_found("Cover not found").into_response();
    }
    crate::http::catalog::cover_response(&state, None, id, query.size, &headers)
        .await
        .unwrap_or_else(IntoResponse::into_response)
}
#[cfg(test)]
mod tests {
    use axum::http::StatusCode;
    use tower::ServiceExt as _;

    use super::*;
    use crate::config::Config;
    use crate::testing::{TempDir, fixture};
    use crate::web::tests::{
        QUOTE_PAYLOAD, assert_payload_is_inert, get_with, location, post_form, send, signed_in,
    };

    #[tokio::test]
    async fn hostile_names_stay_text_in_admin_confirmations() {
        let (app, state, admin_cookie) = signed_in(Config::default()).await;
        let me = Some(admin_cookie.as_str());
        let user = state
            .auth()
            .create_user(QUOTE_PAYLOAD, "password1", false)
            .await
            .unwrap();
        state
            .auth()
            .sign_in(QUOTE_PAYLOAD, "password1", QUOTE_PAYLOAD)
            .await
            .unwrap();
        let dir = TempDir::new();
        let library = state
            .libraries()
            .create(QUOTE_PAYLOAD, dir.path(), None)
            .await
            .unwrap();

        let (status, _, html) = send(&app, get_with(&format!("/admin/users/{user}"), me)).await;
        assert_eq!(status, StatusCode::OK);
        assert_payload_is_inert(&html);
        assert!(html.contains("data-confirm=\"Sign x&#39;),alert"), "{html}");
        assert!(
            html.contains("data-confirm=\"Delete x&#39;),alert"),
            "{html}"
        );

        let (status, _, html) =
            send(&app, get_with(&format!("/admin/libraries/{library}"), me)).await;
        assert_eq!(status, StatusCode::OK);
        assert_payload_is_inert(&html);
        assert!(
            html.contains("data-confirm=\"Delete x&#39;),alert"),
            "{html}"
        );
    }

    #[tokio::test]
    async fn users_are_created_with_their_libraries_in_one_step() {
        let (app, state, admin_cookie) = signed_in(Config::default()).await;
        let me = Some(admin_cookie.as_str());
        let jazz_dir = TempDir::new();
        let rock_dir = TempDir::new();
        let jazz = state
            .libraries()
            .create("Jazz", jazz_dir.path(), None)
            .await
            .unwrap();
        let rock = state
            .libraries()
            .create("Rock", rock_dir.path(), None)
            .await
            .unwrap();

        let (_, _, page) = send(&app, get_with("/admin/users", me)).await;
        assert!(page.contains("Jazz") && page.contains("name=\"library\""));

        let body = format!("username=alice&password=password1&library={jazz}");
        let (status, headers, _) = send(&app, post_form("/admin/users", &body, me)).await;
        assert_eq!(status, StatusCode::SEE_OTHER);
        assert_eq!(location(&headers), "/admin/users");

        let alice = state
            .auth()
            .list_users()
            .await
            .unwrap()
            .into_iter()
            .find(|user| user.username == "alice")
            .unwrap();
        let granted = state.libraries().accessible(alice.id).await.unwrap();
        assert_eq!(granted.len(), 1);
        assert_eq!(granted[0].id.get(), jazz);
        assert_ne!(jazz, rock);

        let body = format!("username=alice&password=password1&library={rock}");
        let (status, _, page) = send(&app, post_form("/admin/users", &body, me)).await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert!(page.contains(" data-open>"), "the form stays open: {page}");
        assert!(
            page.contains(&format!("value=\"{rock}\" checked")),
            "the chosen library stays ticked: {page}"
        );
        assert!(
            !page.contains(&format!("value=\"{jazz}\" checked")),
            "{page}"
        );

        let (_, _, page) = send(&app, get_with("/admin/users", me)).await;
        assert!(page.contains(">alice<"), "new user listed");
        assert!(!page.contains(" data-open>"), "{page}");
        let (_, _, page) = send(&app, get_with(&format!("/admin/users/{}", alice.id), me)).await;
        assert!(page.contains("aria-checked=\"true\""), "{page}");
    }

    #[tokio::test]
    async fn deleting_a_library_collects_its_catalog_rows() {
        let (app, state, admin_cookie) = signed_in(Config::default()).await;
        let me = Some(admin_cookie.as_str());
        let dir = TempDir::new();
        crate::testing::put(
            std::path::Path::new(dir.path()),
            "a/1.flac",
            "silence.flac",
            &[
                (lofty::prelude::ItemKey::TrackArtist, "Ann"),
                (lofty::prelude::ItemKey::Genre, "Rock"),
            ],
        );
        let library = state
            .libraries()
            .create("Music", dir.path(), None)
            .await
            .unwrap();
        let stored = state.libraries().get(library).await.unwrap();
        crate::testing::scan(state.db(), &stored).await;

        let (status, headers, _) = send(
            &app,
            post_form(&format!("/admin/libraries/{library}/delete"), "", me),
        )
        .await;
        assert_eq!(status, StatusCode::SEE_OTHER);
        assert_eq!(location(&headers), "/admin/libraries");

        for table in ["artists", "genres"] {
            let count: i64 =
                sqlx::query_scalar(sqlx::AssertSqlSafe(format!("SELECT COUNT(*) FROM {table}")))
                    .fetch_one(state.db().pool())
                    .await
                    .unwrap();
            assert_eq!(count, 0, "{table}");
        }
    }

    #[tokio::test]
    async fn access_can_be_toggled_from_either_side() {
        let (app, state, admin_cookie) = signed_in(Config::default()).await;
        let me = Some(admin_cookie.as_str());
        let dir = TempDir::new();
        let library = state
            .libraries()
            .create("Jazz", dir.path(), None)
            .await
            .unwrap();
        let alice = state
            .auth()
            .create_user("alice", "password1", false)
            .await
            .unwrap();

        let body = format!("user={alice}&library={library}&granted=true");
        let (status, _, html) = send(&app, post_form("/admin/access", &body, me)).await;
        assert_eq!(status, StatusCode::OK);
        assert!(html.contains("aria-checked=\"true\""), "fragment: {html}");
        assert_eq!(state.libraries().accessible(alice).await.unwrap().len(), 1);

        let body = format!("user={alice}&library={library}&granted=false");
        let (_, _, html) = send(&app, post_form("/admin/access", &body, me)).await;
        assert!(html.contains("aria-checked=\"false\""), "fragment: {html}");
        assert_eq!(state.libraries().accessible(alice).await.unwrap().len(), 0);
    }

    #[tokio::test]
    async fn adding_a_library_lets_whoever_added_it_listen() {
        let (app, state, admin_cookie) = signed_in(Config::default()).await;
        let me = Some(admin_cookie.as_str());
        let dir = TempDir::new();
        let body = format!("name=Jazz&path={}", dir.path());
        let (status, _, _) = send(&app, post_form("/admin/libraries", &body, me)).await;
        assert_eq!(status, StatusCode::SEE_OTHER);
        let root = state.auth().list_users().await.unwrap()[0].id;
        let names: Vec<String> = state
            .libraries()
            .accessible(root)
            .await
            .unwrap()
            .into_iter()
            .map(|library| library.name)
            .collect();
        assert_eq!(names, ["Jazz"]);

        let (status, _, page) = send(&app, post_form("/admin/libraries", &body, me)).await;
        assert_eq!(status, StatusCode::CONFLICT, "same name and folder");
        assert!(
            page.contains(&format!("data-path=\"{}\"", dir.path())),
            "the folder stays filled in: {page}"
        );
        assert_eq!(state.libraries().list().await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn dashboard_totals_say_one_in_the_singular() {
        let (app, _, admin_cookie) = signed_in(Config::default()).await;
        let me = Some(admin_cookie.as_str());
        let dir = TempDir::new();
        let body = format!("name=Jazz&path={}", dir.path());
        send(&app, post_form("/admin/libraries", &body, me)).await;

        let (_, _, page) = send(&app, get_with("/admin", me)).await;
        assert!(
            page.contains(">library</span>") && page.contains(">user</span>"),
            "{page}"
        );
        assert!(page.contains(">tracks</span>"), "zero is plural");

        let preferences = "theme=terminal&locale=pt-BR";
        send(&app, post_form("/account/preferences", preferences, me)).await;
        let (_, _, page) = send(&app, get_with("/admin", me)).await;
        assert!(page.contains(">biblioteca</span>") && page.contains(">usuário</span>"));
    }

    #[tokio::test]
    async fn devices_can_be_shared_with_everyone_and_back() {
        let (app, state, admin_cookie) = signed_in(Config::default()).await;
        let me = Some(admin_cookie.as_str());
        let alice = state
            .auth()
            .create_user("alice", "password1", false)
            .await
            .unwrap();
        let (_, speaker) = state
            .auth()
            .sign_in("alice", "password1", "living room")
            .await
            .unwrap();
        let uri = format!("/admin/users/{alice}/devices/{}/shared", speaker.device_id);
        let shared = || async { state.auth().devices(alice).await.unwrap()[0].shared };

        let (status, headers, _) = send(&app, post_form(&uri, "shared=true", me)).await;
        assert_eq!(status, StatusCode::SEE_OTHER);
        assert_eq!(location(&headers), format!("/admin/users/{alice}"));
        assert!(shared().await);
        let (_, _, page) = send(&app, get_with(&format!("/admin/users/{alice}"), me)).await;
        assert!(page.contains("Stop sharing"), "{page}");

        send(&app, post_form(&uri, "shared=false", me)).await;
        assert!(!shared().await);
        let elsewhere = format!("/admin/users/{alice}/devices/42/shared");
        let (status, _, _) = send(&app, post_form(&elsewhere, "shared=true", me)).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn covers_are_admin_only_and_validate_their_size() {
        let (app, _, admin_cookie) = signed_in(Config::default()).await;
        let me = Some(admin_cookie.as_str());
        let (status, _, _) = send(&app, get_with("/admin/covers/1", me)).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "no such album");
        let (status, _, _) = send(&app, get_with("/admin/covers/1?size=9999", me)).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let (_, headers, _) = send(&app, get_with("/admin/covers/1", None)).await;
        assert_eq!(location(&headers), "/sign-in?next=%2Fadmin%2Fcovers%2F1");
    }

    #[tokio::test]
    async fn backups_can_be_taken_and_are_listed() {
        let dir = TempDir::new();
        let mut config = Config::default();
        config.storage.data_dir = std::path::PathBuf::from(dir.path());
        let db = crate::db::Database::open(&config.storage.database_path())
            .await
            .unwrap();
        let (app, state, admin_cookie) = crate::web::tests::signed_in_db(config, db).await;
        let me = Some(admin_cookie.as_str());

        let (_, _, page) = send(&app, get_with("/admin/settings/backups", me)).await;
        assert!(page.contains("No backups yet"), "{page}");
        assert!(page.contains("Automatic backups (hours)"), "{page}");
        assert_eq!(state.backup().list().await.unwrap().len(), 0);

        let (status, headers, _) =
            send(&app, post_form("/admin/settings/backups/now", "", me)).await;
        assert_eq!(status, StatusCode::SEE_OTHER);
        assert_eq!(location(&headers), "/admin/settings/backups?started=true");

        let backups = tokio::time::timeout(std::time::Duration::from_secs(30), async {
            loop {
                let backups = state.backup().list().await.unwrap();
                if !backups.is_empty() {
                    break backups;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the backup finished in time");
        assert_eq!(backups.len(), 1);
        let (_, _, page) = send(&app, get_with("/admin/settings/backups", me)).await;
        assert!(page.contains(&backups[0].name()), "{page}");
    }

    #[tokio::test]
    async fn a_broken_backups_directory_still_shows_the_settings() {
        let dir = TempDir::new();
        let broken = dir.join("not-a-dir");
        std::fs::write(&broken, b"x").unwrap();
        let mut config = Config::default();
        config.storage.data_dir = std::path::PathBuf::from(dir.path());
        config.storage.backups_dir = Some(broken.clone());
        let (app, _, admin_cookie) = signed_in(config).await;
        let me = Some(admin_cookie.as_str());

        let (status, _, page) = send(&app, get_with("/admin/settings/backups", me)).await;
        assert_eq!(status, StatusCode::OK);
        assert!(page.contains("Automatic backups (hours)"), "{page}");
        assert!(page.contains(&broken.display().to_string()), "{page}");
    }

    #[tokio::test]
    async fn settings_are_one_section_at_a_time() {
        let (app, state, admin_cookie) = signed_in(Config::default()).await;
        let me = Some(admin_cookie.as_str());

        let (status, _, _) = send(&app, get_with("/admin/settings", me)).await;
        assert_eq!(status, StatusCode::SEE_OTHER, "the index picks a section");
        let (_, _, page) = send(&app, get_with("/admin/settings/scanning", me)).await;
        assert!(page.contains("Scan interval (minutes)"), "{page}");
        assert!(page.contains("name=\"scan.interval_minutes\""));
        assert!(page.contains("Purge missing tracks after (days)"), "{page}");
        assert!(page.contains("name=\"scan.missing_track_days\""));
        assert!(page.contains("name=\"scan.max_missing_percent\""));
        assert!(page.contains("Filesystem watch debounce (ms)"), "{page}");
        assert!(page.contains("name=\"scan.watch_debounce_ms\""));

        let (status, headers, _) = send(
            &app,
            post_form(
                "/admin/settings/scanning",
                "scan.interval_minutes=15&scan.missing_track_days=30&scan.max_missing_percent=80&scan.watch_debounce_ms=250",
                me,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::SEE_OTHER);
        assert_eq!(location(&headers), "/admin/settings/scanning?saved=true");
        assert_eq!(state.settings().current().scan.interval_minutes, 15);
        assert_eq!(state.settings().current().scan.missing_track_days, 30);
        assert_eq!(state.settings().current().scan.max_missing_percent, 80);
        assert_eq!(state.settings().current().scan.watch_debounce_ms, 250);

        let (status, _, page) = send(
            &app,
            post_form(
                "/admin/settings/scanning",
                "scan.interval_minutes=soon&scan.missing_track_days=0&scan.max_missing_percent=50&scan.watch_debounce_ms=0",
                me,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert!(page.contains("must be a whole number"), "{page}");

        let (status, _, _) = send(&app, get_with("/admin/settings/nope", me)).await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        let (_, _, page) = send(&app, get_with("/admin/settings/server", me)).await;
        assert!(page.contains("127.0.0.1:3000"), "{page}");
        let (_, _, page) = send(&app, get_with("/admin/settings/scanning", me)).await;
        assert!(page.contains("Last changed"), "{page}");
        assert!(page.contains("by root"), "{page}");
        let (_, _, page) = send(&app, get_with("/admin/settings/streaming", me)).await;
        assert!(!page.contains("Last changed"), "{page}");

        let (_, _, page) = send(&app, get_with("/admin/settings/history", me)).await;
        assert!(page.contains("Scan interval (minutes)"), "{page}");
        let (_, _, page) = send(
            &app,
            get_with("/admin/settings/history?section=streaming", me),
        )
        .await;
        assert!(page.contains("Nothing has been changed yet"), "{page}");
        assert!(page.contains("← Streaming"), "{page}");
    }

    #[tokio::test]
    async fn the_first_run_walks_from_folder_to_scan_to_users() {
        let (app, state, admin_cookie) = signed_in(Config::default()).await;
        let me = Some(admin_cookie.as_str());
        let dir = TempDir::new();
        std::fs::copy(fixture("silence.flac"), dir.join("a.flac")).unwrap();

        let (_, headers, _) = send(&app, get_with("/admin/welcome", me)).await;
        assert_eq!(location(&headers), "/admin/welcome/folder");

        let (status, _, page) = send(&app, get_with("/admin/welcome/folder", me)).await;
        assert_eq!(status, StatusCode::OK);
        assert!(page.contains("Music folder"), "{page}");

        let body = "name=Music&path=%2Fno%2Fsuch%2Ffolder";
        let (status, _, page) = send(&app, post_form("/admin/welcome/folder", body, me)).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert!(
            page.contains("data-path=\"/no/such/folder\""),
            "the folder stays filled in: {page}"
        );

        let body = format!("name=Music&path={}", dir.path());
        let (status, headers, _) = send(&app, post_form("/admin/welcome/folder", &body, me)).await;
        assert_eq!(status, StatusCode::SEE_OTHER);
        let scan = location(&headers).to_owned();
        assert!(scan.starts_with("/admin/welcome/scan/"), "{scan}");

        let (status, _, page) = send(&app, get_with(&scan, me)).await;
        assert_eq!(status, StatusCode::OK);
        assert!(
            page.contains("Scanning Music") || page.contains("Last scan"),
            "{page}"
        );

        let (_, headers, _) = send(&app, get_with("/admin/welcome", me)).await;
        assert_eq!(location(&headers), "/admin", "there is a library now");

        let library = state.libraries().list().await.unwrap()[0].id;
        let root = state.auth().list_users().await.unwrap()[0].id;
        assert_eq!(
            state.libraries().granted_user_ids(library).await.unwrap(),
            [root],
            "whoever adds a library can listen to it"
        );
        let body = format!("username=bruno&password=password1&library={library}");
        let (status, headers, _) = send(&app, post_form("/admin/welcome/users", &body, me)).await;
        assert_eq!(
            status,
            StatusCode::SEE_OTHER,
            "a reload must not post again"
        );
        let created = location(&headers).to_owned();
        assert!(
            created.starts_with("/admin/welcome/users?created="),
            "{created}"
        );
        let (_, _, page) = send(&app, get_with(&created, me)).await;
        assert!(page.contains("bruno is in"), "{page}");
        let (status, _, page) = send(&app, post_form("/admin/welcome/users", &body, me)).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert!(page.contains("is taken"), "{page}");

        let body = format!("username=alice&password=password1&library={library}&finish=1");
        let (status, headers, _) = send(&app, post_form("/admin/welcome/users", &body, me)).await;
        assert_eq!(status, StatusCode::SEE_OTHER);
        assert_eq!(location(&headers), "/admin");
        let alice = state
            .auth()
            .list_users()
            .await
            .unwrap()
            .into_iter()
            .find(|user| user.username == "alice")
            .unwrap();
        assert_eq!(
            state.libraries().accessible(alice.id).await.unwrap().len(),
            1
        );
    }

    async fn scan_and_wait(state: &AppState, library: i64) {
        state
            .scanner()
            .scan_all(crate::catalog::ScanTrigger::Manual)
            .await;
        let running = || {
            state
                .scanner()
                .status(library)
                .is_none_or(|status| matches!(status, crate::catalog::ScanStatus::Running { .. }))
        };
        let done = async {
            while running() {
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        };
        tokio::time::timeout(std::time::Duration::from_secs(30), done)
            .await
            .expect("the scan did not finish within 30 s");
    }

    #[tokio::test]
    async fn a_stopped_scan_says_why_and_offers_to_go_on() {
        let dir = TempDir::new();
        let (app, state, admin_cookie) = signed_in(Config::default()).await;
        let me = Some(admin_cookie.as_str());
        let music = dir.child("music");
        crate::testing::put(
            std::path::Path::new(&music),
            "a.flac",
            "silence.flac",
            &[(lofty::prelude::ItemKey::TrackTitle, "One")],
        );
        let library = state
            .libraries()
            .create("Music", &music, None)
            .await
            .unwrap();
        scan_and_wait(&state, library).await;

        std::fs::remove_dir_all(&music).unwrap();
        std::fs::create_dir(&music).unwrap();
        scan_and_wait(&state, library).await;

        let (_, _, page) = send(&app, get_with(&format!("/admin/libraries/{library}"), me)).await;
        assert!(page.contains("Last scan stopped"), "{page}");
        assert!(
            page.contains("1 of 1 files would have gone missing, more than the 50%"),
            "{page}"
        );
        assert!(
            page.contains(&format!("/admin/libraries/{library}/scan?force=true")),
            "{page}"
        );

        let (status, _, page) = send(
            &app,
            post_form(
                &format!("/admin/libraries/{library}/scan?force=true"),
                "",
                me,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert!(!page.contains("Last scan stopped"), "{page}");
        let stopped = || {
            matches!(
                state.scanner().status(library),
                Some(crate::catalog::ScanStatus::Running { .. }) | None
            )
        };
        tokio::time::timeout(std::time::Duration::from_secs(30), async {
            while stopped() {
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        let (_, _, page) = send(&app, get_with(&format!("/admin/libraries/{library}"), me)).await;
        assert!(page.contains("Last scan finished"), "{page}");
        assert!(page.contains("1 missing"), "{page}");
    }

    #[tokio::test]
    async fn every_cover_an_admin_page_shows_loads() {
        let dir = TempDir::new();
        let mut config = Config::default();
        config.storage.data_dir = dir.join("data");
        let (app, state, admin_cookie) = signed_in(config).await;
        let me = Some(admin_cookie.as_str());
        crate::testing::put(
            std::path::Path::new(dir.path()),
            "a/1.flac",
            "silence.flac",
            &[(lofty::prelude::ItemKey::AlbumTitle, "Covered")],
        );
        std::fs::write(dir.join("a/cover.jpg"), crate::testing::jpeg(4, 4)).unwrap();
        let library = state
            .libraries()
            .create("Music", dir.path(), None)
            .await
            .unwrap();
        let root = state.auth().list_users().await.unwrap()[0].id;
        state
            .libraries()
            .set_one_access(library, root, true)
            .await
            .unwrap();
        scan_and_wait(&state, library).await;

        let mut covers = Vec::new();
        for page in [
            "/admin".to_owned(),
            "/admin/libraries".to_owned(),
            format!("/admin/libraries/{library}"),
            "/admin/users".to_owned(),
            format!("/admin/users/{root}"),
        ] {
            let (_, _, html) = send(&app, get_with(&page, me)).await;
            covers.extend(
                html.split("src=\"")
                    .skip(1)
                    .filter_map(|rest| rest.split('"').next())
                    .filter(|src| src.starts_with("/admin/covers/"))
                    .map(|src| src.replace("&#38;", "&")),
            );
        }
        assert!(!covers.is_empty(), "no page showed a cover");
        for cover in covers {
            let response = app.clone().oneshot(get_with(&cover, me)).await.unwrap();
            assert_eq!(response.status(), StatusCode::OK, "{cover}");
        }
    }

    #[tokio::test]
    async fn the_overview_shows_the_collection_and_what_needs_you() {
        let (app, state, admin_cookie) = signed_in(Config::default()).await;
        let me = Some(admin_cookie.as_str());
        let dir = TempDir::new();
        std::fs::copy(fixture("silence.flac"), dir.join("a.flac")).unwrap();
        let library = state
            .libraries()
            .create("Music", dir.path(), None)
            .await
            .unwrap();
        std::mem::drop(state.libraries().accessible(0).await);
        send(
            &app,
            post_form(
                "/admin/access",
                &format!(
                    "user={}&library={library}&granted=true",
                    state.auth().list_users().await.unwrap()[0].id
                ),
                me,
            ),
        )
        .await;
        scan_and_wait(&state, library).await;

        let (status, _, page) = send(&app, get_with("/admin", me)).await;
        assert_eq!(status, StatusCode::OK);
        assert!(page.contains("On this server"), "{page}");
        assert!(
            page.contains(">1</b><span class=\"text-xs text-soft\">track</span>"),
            "totals: {page}"
        );
        assert!(
            !page.contains("Add users"),
            "using Claveso alone is fine: {page}"
        );

        let (_, _, status) = send(&app, get_with("/admin/status", me)).await;
        assert!(!status.contains("need"), "nothing needs you: {status}");
    }

    #[tokio::test]
    async fn the_overview_shows_who_is_listening_together() {
        use claveso_protocol::{Id, MemberRole, SessionCommand};

        use crate::connect::{Joining, UserRef};

        let (app, state, admin_cookie) = signed_in(Config::default()).await;
        let dir = TempDir::new();
        std::fs::copy(fixture("silence.flac"), dir.join("a.flac")).unwrap();
        let library = state
            .libraries()
            .create("Music", dir.path(), None)
            .await
            .unwrap();
        let mut users = Vec::new();
        for name in ["alice", "bob"] {
            let id = state
                .auth()
                .create_user(name, "password1", false)
                .await
                .unwrap();
            users.push(UserRef {
                user_id: Id::from(id),
                username: name.to_owned(),
            });
        }
        let [alice, bob] = [&users[0], &users[1]];
        state
            .libraries()
            .set_access(library, &[alice.user_id.get()])
            .await
            .unwrap();
        scan_and_wait(&state, library).await;
        let track: i64 = sqlx::query_scalar("SELECT id FROM tracks")
            .fetch_one(state.db().pool())
            .await
            .unwrap();
        let connect = state.connect();
        let phone = Id::from(7);
        let _joined = connect.join(Joining {
            user_id: alice.user_id,
            username: alice.username.clone(),
            device_id: phone,
            name: "kitchen".to_owned(),
            player: true,
            shared: false,
        });
        let transfer = SessionCommand::TransferTo { device_id: phone };
        connect
            .command(alice.user_id, phone, 1, None, transfer)
            .await;
        let play = SessionCommand::PlayQueue {
            tracks: vec![Id::from(track)],
            start_index: 0,
        };
        connect.command(alice.user_id, phone, 2, None, play).await;
        let invitation = connect
            .invite(alice, "bob", MemberRole::Contributor)
            .await
            .unwrap();
        connect.accept(bob, invitation.id).unwrap();

        let (_, _, page) = send(&app, get_with("/admin/now/listening", Some(&admin_cookie))).await;
        assert!(page.contains("alice · kitchen"), "{page}");
        assert!(page.contains("with bob"), "{page}");
        connect.end(alice).unwrap();
        let (_, _, page) = send(&app, get_with("/admin/now/listening", Some(&admin_cookie))).await;
        assert!(!page.contains("with bob"), "{page}");
    }

    #[tokio::test]
    async fn transcode_profiles_are_managed_from_the_admin_settings() {
        let (app, state, admin_cookie) = signed_in(Config::default()).await;
        let me = Some(admin_cookie.as_str());
        let (status, _, page) = send(&app, get_with("/admin/settings/profiles", me)).await;
        assert_eq!(status, StatusCode::OK);
        assert!(
            page.contains("opus-128") && page.contains("aac-256"),
            "{page}"
        );

        let (status, headers, _) = send(
            &app,
            post_form(
                "/admin/settings/profiles",
                "id=mp3-192&codec=mp3&bitrate_kbps=192",
                me,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::SEE_OTHER);
        assert_eq!(location(&headers), "/admin/settings/profiles?saved=true");
        let profiles = state.settings().current().streaming.profiles.clone();
        assert!(profiles.iter().any(|profile| profile.id == "mp3-192"));

        let (status, _, _) = send(
            &app,
            post_form(
                "/admin/settings/profiles",
                "id=Bad&codec=opus&bitrate_kbps=128",
                me,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);

        let (status, _, _) = send(
            &app,
            post_form("/admin/settings/profiles/mp3-192/delete", "", me),
        )
        .await;
        assert_eq!(status, StatusCode::SEE_OTHER);
        let profiles = state.settings().current().streaming.profiles.clone();
        assert_eq!(profiles, crate::streaming::Profile::defaults());

        let (status, _, _) =
            send(&app, post_form("/admin/settings/profiles/defaults", "", me)).await;
        assert_eq!(status, StatusCode::SEE_OTHER);
    }
}
