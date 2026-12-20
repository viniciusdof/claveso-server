use crate::auth::AuthUser;
use crate::catalog::{AlbumFilter, CoverSource, ImageBody, PageRequest, TrackFilter};
use crate::http::error::{HttpError, field_error};
use crate::lyrics::LyricsError;
use crate::metrics::ArtworkOutcome;
use crate::state::AppState;
use axum::Json;
use axum::body::Body;
use axum::extract::rejection::{JsonRejection, PathRejection, QueryRejection};
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse as _, Response};
use claveso_protocol::limits::{
    COVER_SIZES, DEFAULT_PAGE_LIMIT, DEFAULT_SEARCH_LIMIT, MAX_GENRE_CHARS, MAX_PAGE_LIMIT,
    MAX_SEARCH_LIMIT, MAX_SEARCH_QUERY_CHARS, MAX_TRACK_BATCH,
};
use claveso_protocol::{
    Album, AlbumDetail, ApiErrorResponse, ApiResponse, Artist, ArtistDetail, ArtistListQuery,
    CoverQuery, Id, ListQuery, Lyrics, LyricsCandidate, Page, Related, RelatedQuery,
    SaveRemoteLyrics, SearchQuery, SearchResults, Track, TrackBatchRequest, TrackListQuery,
    Waveform,
};
use tokio::io::AsyncReadExt as _;
use tokio_util::io::ReaderStream;

const COVER_CACHE_CONTROL: &str = "private, no-cache";

fn cover_sizes_text() -> String {
    let sizes: Vec<String> = COVER_SIZES.iter().map(u32::to_string).collect();
    sizes.join(" or ")
}

/// `None` when the caller's session queue grants the track, else the caller's own libraries.
pub(crate) async fn track_viewer(state: &AppState, user: &AuthUser, track_id: i64) -> Option<i64> {
    let access = state.connect().access(user.user_id, user.device_id).await;
    (!access.queued.contains(&track_id)).then_some(user.user_id)
}

pub(super) fn page_request(
    offset: Option<i64>,
    limit: Option<i64>,
) -> Result<PageRequest, HttpError> {
    let offset = offset.unwrap_or(0);
    let limit = limit.unwrap_or(DEFAULT_PAGE_LIMIT);
    let mut details = Vec::new();
    if offset < 0 {
        details.push(field_error("offset", "out_of_range", "Must be at least 0"));
    }
    if !(1..=MAX_PAGE_LIMIT).contains(&limit) {
        details.push(field_error(
            "limit",
            "out_of_range",
            &format!("Must be 1 to {MAX_PAGE_LIMIT}"),
        ));
    }
    if details.is_empty() {
        Ok(PageRequest { offset, limit })
    } else {
        Err(HttpError::validation(details))
    }
}

fn genre_filter(genre: Option<&str>) -> Result<Option<String>, HttpError> {
    let Some(genre) = genre.map(str::trim).filter(|genre| !genre.is_empty()) else {
        return Ok(None);
    };
    if genre.chars().count() > MAX_GENRE_CHARS {
        return Err(HttpError::validation(vec![field_error(
            "genre",
            "too_long",
            &format!("Must be at most {MAX_GENRE_CHARS} characters"),
        )]));
    }
    Ok(Some(genre.to_owned()))
}

#[utoipa::path(
    get,
    path = "/api/v1/artists",
    operation_id = "listArtists",
    summary = "List artists",
    description = "Artists with an available track or album in a library the user can access, by sort name.",
    tag = "catalog",
    security(("bearer_auth" = [])),
    params(ArtistListQuery),
    responses(
        (status = 200, description = "One page of artists", body = ApiResponse<Page<Artist>>),
        (status = 400, description = "Malformed query string", body = ApiErrorResponse),
        (status = 401, description = "Missing, invalid or revoked token", body = ApiErrorResponse),
        (status = 422, description = "Invalid paging", body = ApiErrorResponse)
    )
)]
pub async fn list_artists(
    State(state): State<AppState>,
    user: AuthUser,
    params: Result<Query<ArtistListQuery>, QueryRejection>,
) -> Result<Json<ApiResponse<Page<Artist>>>, HttpError> {
    let Query(params) = params?;
    let page = state
        .catalog()
        .artists(
            user.user_id,
            params.library_id.map(Id::get),
            params.role,
            params.favorite,
            page_request(params.offset, params.limit)?,
        )
        .await
        .map_err(|err| HttpError::internal(&err))?;
    Ok(Json(ApiResponse::new(page)))
}

#[utoipa::path(
    get,
    path = "/api/v1/artists/{id}",
    operation_id = "getArtist",
    summary = "Get an artist and their albums",
    tag = "catalog",
    security(("bearer_auth" = [])),
    params(("id" = Id, Path, description = "Artist id")),
    responses(
        (status = 200, description = "The artist", body = ApiResponse<ArtistDetail>),
        (status = 400, description = "Malformed id", body = ApiErrorResponse),
        (status = 401, description = "Missing, invalid or revoked token", body = ApiErrorResponse),
        (status = 404, description = "No such artist in the user's libraries", body = ApiErrorResponse)
    )
)]
pub async fn get_artist(
    State(state): State<AppState>,
    user: AuthUser,
    id: Result<Path<Id>, PathRejection>,
) -> Result<Json<ApiResponse<ArtistDetail>>, HttpError> {
    found(
        state.catalog().artist(user.user_id, id?.0.get()).await,
        "Artist",
    )
}

fn related_limit(params: Result<Query<RelatedQuery>, QueryRejection>) -> Result<usize, HttpError> {
    let Query(RelatedQuery { limit }) = params?;
    let page = page_request(None, limit)?;
    Ok(usize::try_from(page.limit).unwrap_or_default())
}

#[utoipa::path(
    get,
    path = "/api/v1/artists/{id}/similar",
    operation_id = "listSimilarArtists",
    summary = "List similar artists",
    description = "From the enabled connectors, limited to what the user can play.",
    tag = "catalog",
    security(("bearer_auth" = [])),
    params(("id" = Id, Path, description = "Artist id"), RelatedQuery),
    responses(
        (status = 200, description = "Similar artists, best first", body = ApiResponse<Related<Artist>>),
        (status = 400, description = "Malformed id or query string", body = ApiErrorResponse),
        (status = 401, description = "Missing, invalid or revoked token", body = ApiErrorResponse),
        (status = 404, description = "No such artist in the user's libraries", body = ApiErrorResponse),
        (status = 422, description = "Invalid limit", body = ApiErrorResponse)
    )
)]
pub async fn list_similar_artists(
    State(state): State<AppState>,
    user: AuthUser,
    id: Result<Path<Id>, PathRejection>,
    params: Result<Query<RelatedQuery>, QueryRejection>,
) -> Result<Json<ApiResponse<Related<Artist>>>, HttpError> {
    let limit = related_limit(params)?;
    let found = state
        .metadata()
        .similar_artists(user.user_id, id?.0.get(), limit)
        .await
        .map_err(|err| HttpError::internal(&err))?
        .ok_or_else(|| HttpError::not_found("Artist not found"))?;
    let items = state
        .catalog()
        .artists_by_id(user.user_id, &found.ids)
        .await
        .map_err(|err| HttpError::internal(&err))?;
    Ok(Json(ApiResponse::new(Related {
        items,
        sources: found.sources,
        pending: found.pending,
    })))
}

#[utoipa::path(
    get,
    path = "/api/v1/artists/{id}/top-tracks",
    operation_id = "listTopTracks",
    summary = "List an artist's most popular tracks",
    description = "From the enabled connectors, limited to what the user can play.",
    tag = "catalog",
    security(("bearer_auth" = [])),
    params(("id" = Id, Path, description = "Artist id"), RelatedQuery),
    responses(
        (status = 200, description = "Top tracks, most popular first", body = ApiResponse<Related<Track>>),
        (status = 400, description = "Malformed id or query string", body = ApiErrorResponse),
        (status = 401, description = "Missing, invalid or revoked token", body = ApiErrorResponse),
        (status = 404, description = "No such artist in the user's libraries", body = ApiErrorResponse),
        (status = 422, description = "Invalid limit", body = ApiErrorResponse)
    )
)]
pub async fn list_top_tracks(
    State(state): State<AppState>,
    user: AuthUser,
    id: Result<Path<Id>, PathRejection>,
    params: Result<Query<RelatedQuery>, QueryRejection>,
) -> Result<Json<ApiResponse<Related<Track>>>, HttpError> {
    let limit = related_limit(params)?;
    let found = state
        .metadata()
        .top_tracks(user.user_id, id?.0.get(), limit)
        .await
        .map_err(|err| HttpError::internal(&err))?
        .ok_or_else(|| HttpError::not_found("Artist not found"))?;
    let items = state
        .catalog()
        .tracks(user.user_id, &[], &found.ids)
        .await
        .map_err(|err| HttpError::internal(&err))?;
    Ok(Json(ApiResponse::new(Related {
        items,
        sources: found.sources,
        pending: found.pending,
    })))
}

#[utoipa::path(
    get,
    path = "/api/v1/tracks/{id}/similar",
    operation_id = "listSimilarTracks",
    summary = "List similar tracks",
    description = "From the enabled connectors, limited to what the user can play. The first request for a track starts the lookup and answers with `pending`.",
    tag = "catalog",
    security(("bearer_auth" = [])),
    params(("id" = Id, Path, description = "Track id"), RelatedQuery),
    responses(
        (status = 200, description = "Similar tracks, best first", body = ApiResponse<Related<Track>>),
        (status = 400, description = "Malformed id or query string", body = ApiErrorResponse),
        (status = 401, description = "Missing, invalid or revoked token", body = ApiErrorResponse),
        (status = 404, description = "No such track in the user's libraries", body = ApiErrorResponse),
        (status = 422, description = "Invalid limit", body = ApiErrorResponse)
    )
)]
pub async fn list_similar_tracks(
    State(state): State<AppState>,
    user: AuthUser,
    id: Result<Path<Id>, PathRejection>,
    params: Result<Query<RelatedQuery>, QueryRejection>,
) -> Result<Json<ApiResponse<Related<Track>>>, HttpError> {
    let limit = related_limit(params)?;
    let found = state
        .metadata()
        .similar_tracks(user.user_id, id?.0.get(), limit)
        .await
        .map_err(|err| HttpError::internal(&err))?
        .ok_or_else(|| HttpError::not_found("Track not found"))?;
    let items = state
        .catalog()
        .tracks(user.user_id, &[], &found.ids)
        .await
        .map_err(|err| HttpError::internal(&err))?;
    Ok(Json(ApiResponse::new(Related {
        items,
        sources: found.sources,
        pending: found.pending,
    })))
}

#[utoipa::path(
    get,
    path = "/api/v1/albums",
    operation_id = "listAlbums",
    summary = "List albums",
    description = "Available albums in the libraries the user can access, by sort title unless a sort is given.",
    tag = "catalog",
    security(("bearer_auth" = [])),
    params(ListQuery),
    responses(
        (status = 200, description = "One page of albums", body = ApiResponse<Page<Album>>),
        (status = 400, description = "Malformed query string", body = ApiErrorResponse),
        (status = 401, description = "Missing, invalid or revoked token", body = ApiErrorResponse),
        (status = 422, description = "Invalid paging or genre", body = ApiErrorResponse)
    )
)]
pub async fn list_albums(
    State(state): State<AppState>,
    user: AuthUser,
    params: Result<Query<ListQuery>, QueryRejection>,
) -> Result<Json<ApiResponse<Page<Album>>>, HttpError> {
    let Query(params) = params?;
    let page = state
        .catalog()
        .albums(
            user.user_id,
            AlbumFilter {
                library_id: params.library_id.map(Id::get),
                favorite: params.favorite,
                genre: genre_filter(params.genre.as_deref())?,
                year: params.year,
                compilation: params.compilation,
                sort: params.sort.unwrap_or_default(),
            },
            page_request(params.offset, params.limit)?,
        )
        .await
        .map_err(|err| HttpError::internal(&err))?;
    Ok(Json(ApiResponse::new(page)))
}

#[utoipa::path(
    get,
    path = "/api/v1/tracks",
    operation_id = "listTracks",
    summary = "List tracks",
    description = "Available tracks in the libraries the user can access, by title.",
    tag = "catalog",
    security(("bearer_auth" = [])),
    params(TrackListQuery),
    responses(
        (status = 200, description = "One page of tracks", body = ApiResponse<Page<Track>>),
        (status = 400, description = "Malformed query string", body = ApiErrorResponse),
        (status = 401, description = "Missing, invalid or revoked token", body = ApiErrorResponse),
        (status = 422, description = "Invalid paging or genre", body = ApiErrorResponse)
    )
)]
pub async fn list_tracks(
    State(state): State<AppState>,
    user: AuthUser,
    params: Result<Query<TrackListQuery>, QueryRejection>,
) -> Result<Json<ApiResponse<Page<Track>>>, HttpError> {
    let Query(params) = params?;
    let page = state
        .catalog()
        .tracks_list(
            user.user_id,
            TrackFilter {
                library_id: params.library_id.map(Id::get),
                favorite: params.favorite,
                genre: genre_filter(params.genre.as_deref())?,
                year: params.year,
                compilation: params.compilation,
            },
            page_request(params.offset, params.limit)?,
        )
        .await
        .map_err(|err| HttpError::internal(&err))?;
    Ok(Json(ApiResponse::new(page)))
}

#[utoipa::path(
    get,
    path = "/api/v1/genres",
    operation_id = "listGenres",
    summary = "List genres",
    description = "Genres of the available tracks in the libraries the user can access, by name.",
    tag = "catalog",
    security(("bearer_auth" = [])),
    responses(
        (status = 200, description = "The genre names", body = ApiResponse<Vec<String>>),
        (status = 401, description = "Missing, invalid or revoked token", body = ApiErrorResponse)
    )
)]
pub async fn list_genres(
    State(state): State<AppState>,
    user: AuthUser,
) -> Result<Json<ApiResponse<Vec<String>>>, HttpError> {
    let genres = state
        .catalog()
        .genres(user.user_id)
        .await
        .map_err(|err| HttpError::internal(&err))?;
    Ok(Json(ApiResponse::new(genres)))
}

#[utoipa::path(
    get,
    path = "/api/v1/albums/{id}",
    operation_id = "getAlbum",
    summary = "Get an album and its tracks",
    tag = "catalog",
    security(("bearer_auth" = [])),
    params(("id" = Id, Path, description = "Album id")),
    responses(
        (status = 200, description = "The album", body = ApiResponse<AlbumDetail>),
        (status = 400, description = "Malformed id", body = ApiErrorResponse),
        (status = 401, description = "Missing, invalid or revoked token", body = ApiErrorResponse),
        (status = 404, description = "No such album in the user's libraries", body = ApiErrorResponse)
    )
)]
pub async fn get_album(
    State(state): State<AppState>,
    user: AuthUser,
    id: Result<Path<Id>, PathRejection>,
) -> Result<Json<ApiResponse<AlbumDetail>>, HttpError> {
    found(
        state.catalog().album(user.user_id, id?.0.get()).await,
        "Album",
    )
}

#[utoipa::path(
    get,
    path = "/api/v1/albums/{id}/cover",
    operation_id = "getAlbumCover",
    summary = "Get an album cover",
    description = "The original image, or a JPEG thumbnail. Honors `If-None-Match`.",
    tag = "catalog",
    security(("bearer_auth" = [])),
    params(("id" = Id, Path, description = "Album id"), CoverQuery),
    responses(
        (status = 200, description = "The cover image", content(
            (Vec<u8> = "image/jpeg"),
            (Vec<u8> = "image/png"),
            (Vec<u8> = "image/webp")
        )),
        (status = 304, description = "Unchanged since the `If-None-Match` ETag"),
        (status = 400, description = "Malformed id or query string", body = ApiErrorResponse),
        (status = 401, description = "Missing, invalid or revoked token", body = ApiErrorResponse),
        (status = 404, description = "No such album in the user's libraries, or no cover", body = ApiErrorResponse),
        (status = 422, description = "Unsupported size", body = ApiErrorResponse)
    )
)]
pub async fn get_album_cover(
    State(state): State<AppState>,
    user: AuthUser,
    id: Result<Path<Id>, PathRejection>,
    params: Result<Query<CoverQuery>, QueryRejection>,
    headers: HeaderMap,
) -> Result<Response, HttpError> {
    let id = id?.0.get();
    let size = image_size(params)?;
    let queued = state
        .connect()
        .access(user.user_id, user.device_id)
        .await
        .queued;
    let granted = state
        .catalog()
        .album_has_any(id, &queued)
        .await
        .map_err(|err| HttpError::internal(&err))?;
    let viewer = (!granted).then_some(user.user_id);
    cover_response(&state, viewer, id, size, &headers).await
}

#[utoipa::path(
    get,
    path = "/api/v1/artists/{id}/image",
    operation_id = "getArtistImage",
    summary = "Get an artist image",
    description = "The original image, or a JPEG thumbnail. Honors `If-None-Match`.",
    tag = "catalog",
    security(("bearer_auth" = [])),
    params(("id" = Id, Path, description = "Artist id"), CoverQuery),
    responses(
        (status = 200, description = "The artist image", content(
            (Vec<u8> = "image/jpeg"),
            (Vec<u8> = "image/png"),
            (Vec<u8> = "image/webp")
        )),
        (status = 304, description = "Unchanged since the `If-None-Match` ETag"),
        (status = 400, description = "Malformed id or query string", body = ApiErrorResponse),
        (status = 401, description = "Missing, invalid or revoked token", body = ApiErrorResponse),
        (status = 404, description = "No such artist in the user's libraries, or no image", body = ApiErrorResponse),
        (status = 422, description = "Unsupported size", body = ApiErrorResponse)
    )
)]
pub async fn get_artist_image(
    State(state): State<AppState>,
    user: AuthUser,
    id: Result<Path<Id>, PathRejection>,
    params: Result<Query<CoverQuery>, QueryRejection>,
    headers: HeaderMap,
) -> Result<Response, HttpError> {
    let id = id?.0.get();
    let size = image_size(params)?;
    let queued = state
        .connect()
        .access(user.user_id, user.device_id)
        .await
        .queued;
    let granted = state
        .catalog()
        .artist_has_any(id, &queued)
        .await
        .map_err(|err| HttpError::internal(&err))?;
    let viewer = (!granted).then_some(user.user_id);
    let source = state
        .artwork()
        .artist_image(viewer, id, size)
        .await
        .map_err(|err| HttpError::internal(&err))?;
    image_response(&state, source, &headers, "Artist image not found").await
}

fn image_size(params: Result<Query<CoverQuery>, QueryRejection>) -> Result<Option<u32>, HttpError> {
    let Query(CoverQuery { size }) = params?;
    if size.is_some_and(|size| !COVER_SIZES.contains(&size)) {
        return Err(HttpError::validation(vec![field_error(
            "size",
            "unsupported",
            &format!("Must be {}", cover_sizes_text()),
        )]));
    }
    Ok(size)
}

/// `viewer` as in `ArtworkService::album_cover`; `size` must already be one of `COVER_SIZES`.
pub(crate) async fn cover_response(
    state: &AppState,
    viewer: Option<i64>,
    album_id: i64,
    size: Option<u32>,
    headers: &HeaderMap,
) -> Result<Response, HttpError> {
    let source = state
        .artwork()
        .album_cover(viewer, album_id, size)
        .await
        .map_err(|err| HttpError::internal(&err))?;
    image_response(state, source, headers, "Cover not found").await
}

async fn image_response(
    state: &AppState,
    source: Option<CoverSource>,
    headers: &HeaderMap,
    missing: &'static str,
) -> Result<Response, HttpError> {
    let not_found = || HttpError::not_found(missing);
    let source = source.ok_or_else(not_found)?;
    let etag = format!("\"{}\"", source.etag);
    let cache_headers = [
        (header::ETAG, etag.clone()),
        (header::CACHE_CONTROL, COVER_CACHE_CONTROL.to_owned()),
    ];
    if headers
        .get(header::IF_NONE_MATCH)
        .is_some_and(|value| etag_matches(value, &etag))
    {
        state.metrics().artwork(ArtworkOutcome::NotModified);
        return Ok((StatusCode::NOT_MODIFIED, cache_headers).into_response());
    }
    let image = state
        .artwork()
        .render(&source)
        .await
        .map_err(|err| HttpError::internal(&err))?
        .ok_or_else(not_found)?;
    let body = match image.body {
        ImageBody::Memory(bytes) => Body::from(bytes),
        ImageBody::File(file) => {
            Body::from_stream(ReaderStream::with_capacity(file.take(image.len), 64 * 1024))
        }
    };
    Ok((
        cache_headers,
        [
            (header::CONTENT_TYPE, image.content_type.to_owned()),
            (header::CONTENT_LENGTH, image.len.to_string()),
        ],
        body,
    )
        .into_response())
}

fn etag_matches(header: &HeaderValue, etag: &str) -> bool {
    header.to_str().is_ok_and(|value| {
        value.split(',').map(str::trim).any(|candidate| {
            candidate == "*" || candidate.strip_prefix("W/").unwrap_or(candidate) == etag
        })
    })
}

#[utoipa::path(
    get,
    path = "/api/v1/tracks/{id}",
    operation_id = "getTrack",
    summary = "Get a track",
    tag = "catalog",
    security(("bearer_auth" = [])),
    params(("id" = Id, Path, description = "Track id")),
    responses(
        (status = 200, description = "The track", body = ApiResponse<Track>),
        (status = 400, description = "Malformed id", body = ApiErrorResponse),
        (status = 401, description = "Missing, invalid or revoked token", body = ApiErrorResponse),
        (status = 404, description = "No such track in the user's libraries", body = ApiErrorResponse)
    )
)]
pub async fn get_track(
    State(state): State<AppState>,
    user: AuthUser,
    id: Result<Path<Id>, PathRejection>,
) -> Result<Json<ApiResponse<Track>>, HttpError> {
    let id = id?.0.get();
    let viewer = track_viewer(&state, &user, id).await;
    found(state.catalog().track(viewer, id).await, "Track")
}

#[utoipa::path(
    post,
    path = "/api/v1/tracks/batch",
    operation_id = "getTracksBatch",
    summary = "Get tracks by id",
    description = "Returns the accessible tracks in the order asked for; unknown or inaccessible ids are dropped.",
    tag = "catalog",
    security(("bearer_auth" = [])),
    request_body = TrackBatchRequest,
    responses(
        (status = 200, description = "Accessible tracks in request order", body = ApiResponse<Vec<Track>>),
        (status = 400, description = "Malformed body", body = ApiErrorResponse),
        (status = 401, description = "Missing, invalid or revoked token", body = ApiErrorResponse),
        (status = 422, description = "Too many ids", body = ApiErrorResponse)
    )
)]
pub async fn get_tracks_batch(
    State(state): State<AppState>,
    user: AuthUser,
    body: Result<Json<TrackBatchRequest>, JsonRejection>,
) -> Result<Json<ApiResponse<Vec<Track>>>, HttpError> {
    let Json(request) = body?;
    if request.ids.len() > MAX_TRACK_BATCH {
        return Err(HttpError::validation(vec![field_error(
            "ids",
            "out_of_range",
            &format!("Must hold at most {MAX_TRACK_BATCH} ids"),
        )]));
    }
    if request.ids.is_empty() {
        return Ok(Json(ApiResponse::new(Vec::new())));
    }
    let ids: Vec<i64> = request.ids.into_iter().map(Id::get).collect();
    let access = state.connect().access(user.user_id, user.device_id).await;
    let granted: Vec<i64> = if access.queued.is_empty() {
        Vec::new()
    } else {
        let requested: std::collections::HashSet<i64> = ids.iter().copied().collect();
        access
            .queued
            .into_iter()
            .filter(|id| requested.contains(id))
            .collect()
    };
    let tracks = state
        .catalog()
        .tracks(user.user_id, &granted, &ids)
        .await
        .map_err(|err| HttpError::internal(&err))?;
    Ok(Json(ApiResponse::new(tracks)))
}

#[utoipa::path(
    get,
    path = "/api/v1/tracks/{id}/waveform",
    operation_id = "getTrackWaveform",
    summary = "Get a track's waveform",
    description = "Measured in the background after a scan, so a new track has none for a while.",
    tag = "catalog",
    security(("bearer_auth" = [])),
    params(("id" = Id, Path, description = "Track id")),
    responses(
        (status = 200, description = "The waveform", body = ApiResponse<Waveform>),
        (status = 400, description = "Malformed id", body = ApiErrorResponse),
        (status = 401, description = "Missing, invalid or revoked token", body = ApiErrorResponse),
        (status = 404, description = "No such track in the user's libraries, or not analyzed (yet)", body = ApiErrorResponse)
    )
)]
pub async fn get_track_waveform(
    State(state): State<AppState>,
    user: AuthUser,
    id: Result<Path<Id>, PathRejection>,
) -> Result<Json<ApiResponse<Waveform>>, HttpError> {
    let id = id?.0.get();
    let peaks = state
        .analysis()
        .waveform(track_viewer(&state, &user, id).await, id)
        .await;
    found(
        peaks.map(|peaks| peaks.map(|peaks| Waveform { peaks })),
        "Waveform",
    )
}

#[utoipa::path(
    get,
    path = "/api/v1/tracks/{id}/lyrics",
    operation_id = "getTrackLyrics",
    summary = "Get a track's lyrics",
    description = "From a sidecar named after the audio file (`.lrc`, `.ttml`, `.srt` or `.txt`, in that order), else from its tags, else the cached remote result. LRC, TTML and SRT timings make them `synced`; anything else is `plain`. This never calls an external service.",
    tag = "catalog",
    security(("bearer_auth" = [])),
    params(("id" = Id, Path, description = "Track id")),
    responses(
        (status = 200, description = "The lyrics", body = ApiResponse<Lyrics>),
        (status = 400, description = "Malformed id", body = ApiErrorResponse),
        (status = 401, description = "Missing, invalid or revoked token", body = ApiErrorResponse),
        (status = 404, description = "No such track in the user's libraries, or no lyrics", body = ApiErrorResponse)
    )
)]
pub async fn get_track_lyrics(
    State(state): State<AppState>,
    user: AuthUser,
    id: Result<Path<Id>, PathRejection>,
) -> Result<Json<ApiResponse<Lyrics>>, HttpError> {
    let id = id?.0.get();
    match state
        .lyrics()
        .lyrics(track_viewer(&state, &user, id).await, id)
        .await
    {
        Ok(Some(lyrics)) => Ok(Json(ApiResponse::new(lyrics))),
        Ok(None) => Err(HttpError::not_found("Lyrics not found")),
        Err(err) => Err(HttpError::internal(&err)),
    }
}

#[utoipa::path(
    get,
    path = "/api/v1/tracks/{id}/lyrics/search",
    operation_id = "searchTrackLyrics",
    summary = "Search remote lyrics sources",
    description = "Candidates from every enabled lyrics connector, in the configured order. Nothing is saved; each token can be used to save that candidate for 10 minutes.",
    tag = "catalog",
    security(("bearer_auth" = [])),
    params(("id" = Id, Path, description = "Track id")),
    responses(
        (status = 200, description = "Candidates", body = ApiResponse<Vec<LyricsCandidate>>),
        (status = 400, description = "Malformed id", body = ApiErrorResponse),
        (status = 401, description = "Missing, invalid or revoked token", body = ApiErrorResponse),
        (status = 404, description = "No such track in the user's libraries", body = ApiErrorResponse)
    )
)]
pub async fn get_track_lyrics_search(
    State(state): State<AppState>,
    user: AuthUser,
    id: Result<Path<Id>, PathRejection>,
) -> Result<Json<ApiResponse<Vec<LyricsCandidate>>>, HttpError> {
    let id = id?.0.get();
    match state
        .lyrics()
        .search(track_viewer(&state, &user, id).await, id)
        .await
    {
        Ok(Some(candidates)) => Ok(Json(ApiResponse::new(candidates))),
        Ok(None) => Err(HttpError::not_found("Track not found")),
        Err(err) => Err(HttpError::internal(&err)),
    }
}

#[utoipa::path(
    put,
    path = "/api/v1/tracks/{id}/lyrics/remote",
    operation_id = "saveRemoteLyrics",
    summary = "Store a remote lyrics result",
    description = "Fetches the candidate whose token the caller picked in a recent search and caches it for everyone with access to this track. The token is valid for 10 minutes.",
    tag = "catalog",
    security(("bearer_auth" = [])),
    params(("id" = Id, Path, description = "Track id")),
    request_body = SaveRemoteLyrics,
    responses(
        (status = 200, description = "Stored lyrics", body = ApiResponse<Lyrics>),
        (status = 400, description = "Malformed id or body", body = ApiErrorResponse),
        (status = 401, description = "Missing, invalid or revoked token", body = ApiErrorResponse),
        (status = 404, description = "No such track or candidate", body = ApiErrorResponse),
        (status = 422, description = "The token expired, belongs to another track, or the connector returned nothing usable", body = ApiErrorResponse)
    )
)]
pub async fn save_track_lyrics(
    State(state): State<AppState>,
    user: AuthUser,
    id: Result<Path<Id>, PathRejection>,
    body: Result<Json<SaveRemoteLyrics>, JsonRejection>,
) -> Result<Json<ApiResponse<Lyrics>>, HttpError> {
    let id = id?.0.get();
    let Json(request) = body?;
    match state
        .lyrics()
        .save_remote(track_viewer(&state, &user, id).await, id, &request.token)
        .await
    {
        Ok(Some(lyrics)) => Ok(Json(ApiResponse::new(lyrics))),
        Ok(None) => Err(HttpError::not_found("Track or lyrics not found")),
        Err(LyricsError::Rejected(message)) => Err(HttpError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "lyrics_rejected",
            message,
        )),
        Err(err) => Err(HttpError::internal(&err)),
    }
}

#[utoipa::path(
    delete,
    path = "/api/v1/tracks/{id}/lyrics",
    operation_id = "resetTrackLyrics",
    summary = "Forget the cached remote lyrics of a track",
    description = "Admins only. Clears every cached remote result for the track; the next background pass searches again.",
    tag = "catalog",
    security(("bearer_auth" = [])),
    params(("id" = Id, Path, description = "Track id")),
    responses(
        (status = 204, description = "Cache cleared"),
        (status = 400, description = "Malformed id", body = ApiErrorResponse),
        (status = 401, description = "Missing, invalid or revoked token", body = ApiErrorResponse),
        (status = 403, description = "Not an admin", body = ApiErrorResponse)
    )
)]
pub async fn reset_track_lyrics(
    State(state): State<AppState>,
    user: AuthUser,
    id: Result<Path<Id>, PathRejection>,
) -> Result<StatusCode, HttpError> {
    if !user.is_admin {
        return Err(HttpError::new(
            StatusCode::FORBIDDEN,
            "forbidden",
            "Only admins can reset shared lyrics",
        ));
    }
    state
        .lyrics()
        .reset_remote(id?.0.get())
        .await
        .map_err(|err| HttpError::internal(&err))?;
    Ok(StatusCode::NO_CONTENT)
}

#[utoipa::path(
    get,
    path = "/api/v1/search",
    operation_id = "search",
    summary = "Search artists, albums and tracks",
    description = "Full-text search over artist names, album titles and artists, and track titles, artists and albums, best matches first. Accents and case are ignored.",
    tag = "catalog",
    security(("bearer_auth" = [])),
    params(SearchQuery),
    responses(
        (status = 200, description = "Best matches per kind", body = ApiResponse<SearchResults>),
        (status = 400, description = "Malformed query string", body = ApiErrorResponse),
        (status = 401, description = "Missing, invalid or revoked token", body = ApiErrorResponse),
        (status = 422, description = "Empty or too long query, or invalid limit or offset", body = ApiErrorResponse)
    )
)]
pub async fn search(
    State(state): State<AppState>,
    user: AuthUser,
    params: Result<Query<SearchQuery>, QueryRejection>,
) -> Result<Json<ApiResponse<SearchResults>>, HttpError> {
    let Query(params) = params?;
    let query = params.q.trim();
    let limit = params.limit.unwrap_or(DEFAULT_SEARCH_LIMIT);
    let mut details = Vec::new();
    if query.is_empty() {
        details.push(field_error("q", "required", "Must not be empty"));
    } else if query.chars().count() > MAX_SEARCH_QUERY_CHARS {
        details.push(field_error(
            "q",
            "too_long",
            &format!("Must be at most {MAX_SEARCH_QUERY_CHARS} characters"),
        ));
    }
    if !(1..=MAX_SEARCH_LIMIT).contains(&limit) {
        details.push(field_error(
            "limit",
            "out_of_range",
            &format!("Must be 1 to {MAX_SEARCH_LIMIT}"),
        ));
    }
    let offset = params.offset.unwrap_or(0);
    if offset < 0 {
        details.push(field_error("offset", "out_of_range", "Must be 0 or more"));
    }
    if !details.is_empty() {
        return Err(HttpError::validation(details));
    }
    let results = state
        .catalog()
        .search(
            user.user_id,
            params.library_id.map(Id::get),
            query,
            PageRequest { offset, limit },
        )
        .await
        .map_err(|err| HttpError::internal(&err))?;
    Ok(Json(ApiResponse::new(results)))
}

pub(super) fn found<T>(
    result: Result<Option<T>, sqlx::Error>,
    kind: &str,
) -> Result<Json<ApiResponse<T>>, HttpError> {
    match result {
        Ok(Some(item)) => Ok(Json(ApiResponse::new(item))),
        Ok(None) => Err(HttpError::not_found(format!("{kind} not found"))),
        Err(err) => Err(HttpError::internal(&err)),
    }
}

#[cfg(test)]
mod tests {
    use axum::body::Body;
    use axum::http::{Request, StatusCode, header};
    use claveso_protocol::limits::{MAX_GENRE_CHARS, MAX_SEARCH_CANDIDATES};
    use http_body_util::BodyExt as _;
    use lofty::prelude::ItemKey;
    use serde_json::Value;
    use tower::ServiceExt as _;

    use crate::config::Config;

    use crate::db::Database;
    use crate::http::build_router;
    use crate::settings::Settings;
    use crate::state::AppState;
    use crate::testing::{TempDir, jpeg, put, scan};

    async fn get(app: &axum::Router, uri: &str, token: Option<&str>) -> (StatusCode, Value) {
        let mut request = Request::get(uri);
        if let Some(token) = token {
            request = request.header(header::AUTHORIZATION, format!("Bearer {token}"));
        }
        let response = app
            .clone()
            .oneshot(request.body(Body::empty()).unwrap())
            .await
            .unwrap();
        let status = response.status();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        (status, serde_json::from_slice(&bytes).unwrap())
    }

    async fn put_json(
        app: &axum::Router,
        uri: &str,
        token: &str,
        body: Value,
    ) -> (StatusCode, Value) {
        let request = Request::put(uri)
            .header(header::AUTHORIZATION, format!("Bearer {token}"))
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(body.to_string()))
            .unwrap();
        let response = app.clone().oneshot(request).await.unwrap();
        let status = response.status();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        (status, serde_json::from_slice(&bytes).unwrap())
    }

    async fn post_json(
        app: &axum::Router,
        uri: &str,
        token: &str,
        body: Value,
    ) -> (StatusCode, Value) {
        let request = Request::post(uri)
            .header(header::AUTHORIZATION, format!("Bearer {token}"))
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(body.to_string()))
            .unwrap();
        let response = app.clone().oneshot(request).await.unwrap();
        let status = response.status();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        (status, serde_json::from_slice(&bytes).unwrap())
    }

    async fn delete(app: &axum::Router, uri: &str, token: &str) -> StatusCode {
        let request = Request::delete(uri)
            .header(header::AUTHORIZATION, format!("Bearer {token}"))
            .body(Body::empty())
            .unwrap();
        app.clone().oneshot(request).await.unwrap().status()
    }

    #[tokio::test]
    async fn track_batch_preserves_order_filters_access_and_caps_size() {
        let state = AppState::new(
            Config::default(),
            Settings::default(),
            Database::open_in_memory().await.unwrap(),
        );
        let auth = state.auth();
        let alice = auth.create_user("alice", "password", false).await.unwrap();
        let bob = auth.create_user("bob", "password", false).await.unwrap();
        let dir = TempDir::new();
        let (root_a, root_b) = (dir.child("a"), dir.child("b"));
        for (root, file, title) in [
            (&root_a, "one.flac", "One"),
            (&root_a, "two.flac", "Two"),
            (&root_b, "secret.flac", "Secret"),
        ] {
            put(
                std::path::Path::new(root),
                file,
                "silence.flac",
                &[(ItemKey::TrackTitle, title)],
            );
        }
        let lib_a = state.libraries().create("A", &root_a, None).await.unwrap();
        let lib_b = state.libraries().create("B", &root_b, None).await.unwrap();
        state.libraries().set_access(lib_a, &[alice]).await.unwrap();
        state.libraries().set_access(lib_b, &[bob]).await.unwrap();
        for lib in [lib_a, lib_b] {
            scan(state.db(), &state.libraries().get(lib).await.unwrap()).await;
        }
        let ids: std::collections::HashMap<String, i64> =
            sqlx::query_as("SELECT title, id FROM tracks")
                .fetch_all(state.db().pool())
                .await
                .unwrap()
                .into_iter()
                .collect();
        let (token, _) = auth.sign_in("alice", "password", "phone").await.unwrap();
        let catalog = state.catalog().clone();
        let app = build_router(state).unwrap();
        let batch = "/api/v1/tracks/batch";

        let (status, body) = post_json(&app, batch, &token, serde_json::json!({ "ids": [] })).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["data"], serde_json::json!([]));

        let (status, body) = post_json(
            &app,
            batch,
            &token,
            serde_json::json!({
                "ids": [
                    ids["Two"].to_string(),
                    "42",
                    ids["Secret"].to_string(),
                    ids["One"].to_string(),
                ]
            }),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let titles: Vec<&str> = body["data"]
            .as_array()
            .unwrap()
            .iter()
            .map(|track| track["title"].as_str().unwrap())
            .collect();
        assert_eq!(titles, vec!["Two", "One"]);

        let granted = catalog
            .tracks(alice, &[ids["Secret"]], &[ids["Secret"], ids["One"]])
            .await
            .unwrap();
        let granted_titles: Vec<&str> = granted.iter().map(|track| track.title.as_str()).collect();
        assert_eq!(granted_titles, vec!["Secret", "One"]);

        let too_many: Vec<String> = (1..=claveso_protocol::limits::MAX_TRACK_BATCH + 1)
            .map(|n| n.to_string())
            .collect();
        let (status, body) =
            post_json(&app, batch, &token, serde_json::json!({ "ids": too_many })).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(body["error"]["details"][0]["field"], "ids");

        let (_, spec) = get(&app, "/api/openapi.json", None).await;
        assert_eq!(
            spec["paths"]["/api/v1/tracks/batch"]["post"]["operationId"],
            "getTracksBatch"
        );
    }

    #[tokio::test]
    async fn waveforms_appear_once_a_track_is_analyzed() {
        let state = AppState::new(
            Config::default(),
            Settings::default(),
            Database::open_in_memory().await.unwrap(),
        );
        let alice = state
            .auth()
            .create_user("alice", "password", false)
            .await
            .unwrap();
        let dir = TempDir::new();
        let root = dir.child("music");
        put(std::path::Path::new(&root), "a.flac", "silence.flac", &[]);
        let id = state
            .libraries()
            .create("Music", &root, None)
            .await
            .unwrap();
        state.libraries().set_access(id, &[alice]).await.unwrap();
        scan(state.db(), &state.libraries().get(id).await.unwrap()).await;
        let track: i64 = sqlx::query_scalar("SELECT id FROM tracks")
            .fetch_one(state.db().pool())
            .await
            .unwrap();
        let (token, _) = state
            .auth()
            .sign_in("alice", "password", "phone")
            .await
            .unwrap();
        let db = state.db().clone();
        let app = build_router(state).unwrap();
        let uri = format!("/api/v1/tracks/{track}/waveform");

        let (status, _) = get(&app, &uri, Some(&token)).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "not analyzed yet");
        sqlx::query(
            "INSERT INTO track_analysis (track_id, file_modified_at, file_size_bytes, loudness_lufs,
                                         energy, true_peak, waveform, analyzed_at)
             SELECT id, file_modified_at, file_size_bytes, -20.0, 0.01, 0.5, zeroblob(1000), 0
             FROM tracks",
        )
        .execute(db.pool())
        .await
        .unwrap();
        let (status, body) = get(&app, &uri, Some(&token)).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["data"]["peaks"].as_array().unwrap().len(), 1000);
        let (_, body) = get(&app, &format!("/api/v1/tracks/{track}"), Some(&token)).await;
        assert_eq!(body["data"]["replay_gain"]["track_gain_db"], 2.0);
        assert_eq!(
            body["data"]["replay_gain"]["album_gain_db"],
            Value::Null,
            "no album"
        );
    }

    fn lyrics_library(music: &std::path::Path) {
        let lyrics = "Verse one\n\nVerse two";
        let plain = [(ItemKey::TrackTitle, "Plain"), (ItemKey::Lyrics, lyrics)];
        put(music, "plain.flac", "silence.flac", &plain);
        put(
            music,
            "synced.flac",
            "silence.flac",
            &[(ItemKey::TrackTitle, "Synced")],
        );
        let lrc = "[ar:Me]\n[00:02.50]Two\n[00:01.00]One\n";
        std::fs::write(music.join("synced.lrc"), lrc).unwrap();
        put(
            music,
            "none.flac",
            "silence.flac",
            &[(ItemKey::TrackTitle, "None")],
        );
    }

    #[tokio::test]
    async fn lyrics_are_served_synced_or_plain_to_permitted_users() {
        let state = AppState::new(
            Config::default(),
            Settings::default(),
            Database::open_in_memory().await.unwrap(),
        );
        let alice = state
            .auth()
            .create_user("alice", "password", false)
            .await
            .unwrap();
        state
            .auth()
            .create_user("bob", "password", false)
            .await
            .unwrap();
        let dir = TempDir::new();
        let root = dir.child("music");
        let music = std::path::Path::new(&root);
        lyrics_library(music);
        let id = state
            .libraries()
            .create("Music", &root, None)
            .await
            .unwrap();
        state.libraries().set_access(id, &[alice]).await.unwrap();
        scan(state.db(), &state.libraries().get(id).await.unwrap()).await;
        let ids: std::collections::HashMap<String, i64> =
            sqlx::query_as("SELECT title, id FROM tracks")
                .fetch_all(state.db().pool())
                .await
                .unwrap()
                .into_iter()
                .collect();
        let (alice_token, _) = state
            .auth()
            .sign_in("alice", "password", "phone")
            .await
            .unwrap();
        let (bob_token, _) = state
            .auth()
            .sign_in("bob", "password", "phone")
            .await
            .unwrap();
        let db = state.db().clone();
        let app = build_router(state).unwrap();
        let uri = |title: &str| format!("/api/v1/tracks/{}/lyrics", ids[title]);
        let me = Some(alice_token.as_str());

        let (status, body) = get(&app, &uri("Synced"), me).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            body["data"],
            serde_json::json!({
                "source": "sidecar",
                "kind": "synced",
                "lines": [{"start_ms": 1000, "text": "One"}, {"start_ms": 2500, "text": "Two"}],
            })
        );
        let (_, body) = get(&app, &uri("Plain"), me).await;
        assert_eq!(
            body["data"],
            serde_json::json!({
                "source": "embedded",
                "kind": "plain",
                "lines": ["Verse one", "", "Verse two"],
            })
        );
        let track = format!("/api/v1/tracks/{}", ids["Plain"]);
        assert_eq!(get(&app, &track, me).await.1["data"]["has_lyrics"], true);
        let track = format!("/api/v1/tracks/{}", ids["None"]);
        assert_eq!(get(&app, &track, me).await.1["data"]["has_lyrics"], false);
        cached_remote_lyrics_flip_has_lyrics(&app, &db, ids["None"], me).await;

        assert_eq!(get(&app, &uri("None"), me).await.0, StatusCode::NOT_FOUND);
        assert_eq!(
            get(&app, &uri("Synced"), Some(&bob_token)).await.0,
            StatusCode::NOT_FOUND,
            "no access to the library"
        );
        std::fs::remove_file(music.join("synced.lrc")).unwrap();
        assert_eq!(
            get(&app, &uri("Synced"), me).await.0,
            StatusCode::NOT_FOUND,
            "a sidecar deleted since the scan"
        );
        let (_, spec) = get(&app, "/api/openapi.json", None).await;
        assert_eq!(
            spec["paths"]["/api/v1/tracks/{id}/lyrics"]["get"]["operationId"],
            "getTrackLyrics"
        );
    }

    async fn cached_remote_lyrics_flip_has_lyrics(
        app: &axum::Router,
        db: &Database,
        track_id: i64,
        me: Option<&str>,
    ) {
        let track = format!("/api/v1/tracks/{track_id}");
        sqlx::query(
            "INSERT INTO remote_lyrics (track_id, connector_id, outcome, body, fetched_at)
             VALUES (?1, 'lrclib', 'not_found', NULL, 1)",
        )
        .bind(track_id)
        .execute(db.pool())
        .await
        .unwrap();
        assert_eq!(
            get(app, &track, me).await.1["data"]["has_lyrics"],
            false,
            "a cached miss does not flip has_lyrics"
        );
        sqlx::query(
            "INSERT INTO remote_lyrics (track_id, connector_id, outcome, body, fetched_at)
             VALUES (?1, 'fake', 'found', 'Remote line', 2)",
        )
        .bind(track_id)
        .execute(db.pool())
        .await
        .unwrap();
        assert_eq!(
            get(app, &track, me).await.1["data"]["has_lyrics"],
            true,
            "cached remote lyrics flip has_lyrics"
        );
        sqlx::query("DELETE FROM remote_lyrics WHERE track_id = ?1")
            .bind(track_id)
            .execute(db.pool())
            .await
            .unwrap();
    }

    struct RemoteLyrics {
        app: axum::Router,
        track: i64,
        alice: String,
        bob: String,
        root: String,
        _dir: TempDir,
    }

    async fn remote_lyrics_fixture() -> RemoteLyrics {
        let state = AppState::new(
            Config::default(),
            Settings::default(),
            Database::open_in_memory().await.unwrap(),
        );
        let alice = state
            .auth()
            .create_user("alice", "password", false)
            .await
            .unwrap();
        state
            .auth()
            .create_user("bob", "password", false)
            .await
            .unwrap();
        let dir = TempDir::new();
        state
            .connectors()
            .init_secrets(std::path::Path::new(dir.path()));
        let root = dir.child("music");
        put(
            std::path::Path::new(&root),
            "none.flac",
            "silence.flac",
            &[(ItemKey::TrackTitle, "None")],
        );
        let id = state
            .libraries()
            .create("Music", &root, None)
            .await
            .unwrap();
        state.libraries().set_access(id, &[alice]).await.unwrap();
        scan(state.db(), &state.libraries().get(id).await.unwrap()).await;
        let track: i64 = sqlx::query_scalar("SELECT id FROM tracks")
            .fetch_one(state.db().pool())
            .await
            .unwrap();
        let (alice_token, _) = state
            .auth()
            .sign_in("alice", "password", "phone")
            .await
            .unwrap();
        let (bob_token, _) = state
            .auth()
            .sign_in("bob", "password", "phone")
            .await
            .unwrap();
        state
            .auth()
            .create_user("root", "password", true)
            .await
            .unwrap();
        let (root_token, _) = state
            .auth()
            .sign_in("root", "password", "phone")
            .await
            .unwrap();
        state.connectors().reload().await.unwrap();
        state.connectors().set_enabled("fake", true).await.unwrap();
        let mut config = serde_json::Map::new();
        config.insert("lyrics".to_owned(), serde_json::json!("found"));
        state
            .connectors()
            .set_server_config("fake", &config)
            .await
            .unwrap();
        RemoteLyrics {
            app: build_router(state).unwrap(),
            track,
            alice: alice_token,
            bob: bob_token,
            root: root_token,
            _dir: dir,
        }
    }

    #[tokio::test]
    async fn remote_lyrics_search_lists_candidates_and_hides_other_libraries() {
        let f = remote_lyrics_fixture().await;
        let (alice_token, bob_token, root_token) = (&f.alice, &f.bob, &f.root);
        let (app, track) = (&f.app, f.track);

        let track_uri = format!("/api/v1/tracks/{track}");
        assert_eq!(
            get(app, &track_uri, Some(alice_token)).await.1["data"]["has_lyrics"],
            false
        );
        let uri = format!("/api/v1/tracks/{track}/lyrics/search");
        let (status, body) = get(app, &uri, Some(alice_token)).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["data"][0]["connector_id"], "fake");
        assert_eq!(body["data"][0]["remote_id"], "fake-1");
        assert_eq!(body["data"][0]["synced"], true);
        let candidate = body["data"][0]["token"].as_str().unwrap().to_owned();
        assert_eq!(
            get(app, &uri, Some(bob_token)).await.0,
            StatusCode::NOT_FOUND,
            "no access to the library"
        );
        let (status, body) = put_json(
            app,
            &format!("/api/v1/tracks/{track}/lyrics/remote"),
            alice_token,
            serde_json::json!({ "token": candidate }),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["data"]["source"], "fake");
        assert_eq!(body["data"]["kind"], "synced");
        assert_eq!(
            get(app, &track_uri, Some(alice_token)).await.1["data"]["has_lyrics"],
            true
        );
        assert_eq!(
            get(
                app,
                &format!("/api/v1/tracks/{track}/lyrics"),
                Some(alice_token)
            )
            .await
            .0,
            StatusCode::OK
        );

        let lyrics = format!("/api/v1/tracks/{track}/lyrics");
        assert_eq!(
            delete(app, &lyrics, alice_token).await,
            StatusCode::FORBIDDEN,
            "only admins reset shared lyrics"
        );
        assert_eq!(
            delete(app, &lyrics, root_token).await,
            StatusCode::NO_CONTENT
        );
        assert_eq!(
            get(app, &track_uri, Some(alice_token)).await.1["data"]["has_lyrics"],
            false
        );
        assert_eq!(
            get(app, &lyrics, Some(alice_token)).await.0,
            StatusCode::NOT_FOUND,
            "the cached result is gone"
        );

        let (_, spec) = get(app, "/api/openapi.json", None).await;
        assert_eq!(
            spec["paths"]["/api/v1/tracks/{id}/lyrics/search"]["get"]["operationId"],
            "searchTrackLyrics"
        );
        assert_eq!(
            spec["paths"]["/api/v1/tracks/{id}/lyrics/remote"]["put"]["operationId"],
            "saveRemoteLyrics"
        );
        assert_eq!(
            spec["paths"]["/api/v1/tracks/{id}/lyrics"]["delete"]["operationId"],
            "resetTrackLyrics"
        );
    }

    #[tokio::test]
    async fn openapi_documents_the_list_routes_and_resolves_refs() {
        let state = AppState::new(
            Config::default(),
            Settings::default(),
            Database::open_in_memory().await.unwrap(),
        );
        let app = build_router(state).unwrap();
        let (_, spec) = get(&app, "/api/openapi.json", None).await;

        let params = |path: &str| -> Vec<String> {
            spec["paths"][path]["get"]["parameters"]
                .as_array()
                .unwrap()
                .iter()
                .map(|param| param["name"].as_str().unwrap().to_owned())
                .collect()
        };
        for name in ["sort", "genre", "year", "compilation"] {
            assert!(
                params("/api/v1/albums").contains(&name.to_owned()),
                "albums document {name}"
            );
        }
        for name in ["genre", "year", "compilation"] {
            assert!(
                params("/api/v1/tracks").contains(&name.to_owned()),
                "tracks document {name}"
            );
        }
        assert_eq!(
            spec["components"]["schemas"]["AlbumSort"]["enum"],
            serde_json::json!(["title", "artist", "release_date", "added", "random"])
        );
        let offset = spec["paths"]["/api/v1/search"]["get"]["parameters"]
            .as_array()
            .unwrap()
            .iter()
            .find(|param| param["name"] == "offset")
            .unwrap();
        assert!(
            offset["description"]
                .as_str()
                .unwrap()
                .contains(&format!("{MAX_SEARCH_CANDIDATES} most recently added"))
        );
        for path in [
            "/api/v1/artists/{id}",
            "/api/v1/albums/{id}",
            "/api/v1/tracks",
            "/api/v1/genres",
            "/api/v1/search",
        ] {
            assert!(
                spec["paths"][path]["get"]["operationId"].is_string(),
                "{path}"
            );
        }
        assert!(spec["paths"]["/api/v1/session/autoplay"]["post"]["operationId"].is_string());

        let schemas = spec["components"]["schemas"].as_object().unwrap();
        let text = spec.to_string();
        for part in text.split(r##""$ref":"#/components/schemas/"##).skip(1) {
            let name = part.split('"').next().unwrap();
            assert!(schemas.contains_key(name), "unresolved schema {name}");
        }
    }

    async fn list_routes_serve_tracks_genres_and_sorted_albums(app: &axum::Router, token: &str) {
        let (status, body) = get(app, "/api/v1/tracks?genre=rock&year=2020", Some(token)).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["data"]["total"], 0, "no release date matches 2020");
        let (status, body) = get(app, "/api/v1/tracks?genre=rock", Some(token)).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["data"]["items"][0]["title"], "Creep");
        let (_, genres) = get(app, "/api/v1/genres", Some(token)).await;
        assert_eq!(genres["data"], serde_json::json!(["Rock"]));

        let (status, body) = get(app, "/api/v1/albums?sort=release_date", Some(token)).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["data"]["items"][0]["title"], "Pablo Honey");
        assert_eq!(
            get(app, "/api/v1/albums?sort=bogus", Some(token)).await.0,
            StatusCode::BAD_REQUEST
        );
        assert_eq!(
            get(app, "/api/v1/albums?year=abc", Some(token)).await.0,
            StatusCode::BAD_REQUEST
        );
        let long = "g".repeat(MAX_GENRE_CHARS + 1);
        let (status, body) = get(app, &format!("/api/v1/tracks?genre={long}"), Some(token)).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(body["error"]["details"][0]["field"], "genre");
    }

    #[tokio::test]
    async fn catalog_routes_validate_authenticate_and_search() {
        let state = AppState::new(
            Config::default(),
            Settings::default(),
            Database::open_in_memory().await.unwrap(),
        );
        let alice = state
            .auth()
            .create_user("alice", "password", false)
            .await
            .unwrap();
        let dir = TempDir::new();
        let root = dir.child("music");
        put(
            std::path::Path::new(&root),
            "a.flac",
            "silence.flac",
            &[
                (ItemKey::TrackTitle, "Creep"),
                (ItemKey::AlbumTitle, "Pablo Honey"),
                (ItemKey::Genre, "Rock"),
            ],
        );
        let id = state
            .libraries()
            .create("Music", &root, None)
            .await
            .unwrap();
        state.libraries().set_access(id, &[alice]).await.unwrap();
        let library = state.libraries().get(id).await.unwrap();
        scan(state.db(), &library).await;
        let (token, _) = state
            .auth()
            .sign_in("alice", "password", "phone")
            .await
            .unwrap();
        let app = build_router(state).unwrap();
        let me = Some(token.as_str());

        assert_eq!(
            get(&app, "/api/v1/albums", None).await.0,
            StatusCode::UNAUTHORIZED
        );
        let (status, body) = get(&app, "/api/v1/albums?limit=0&offset=-1", me).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(body["error"]["details"].as_array().unwrap().len(), 2);
        assert_eq!(
            get(&app, "/api/v1/albums?limit=abc", me).await.0,
            StatusCode::BAD_REQUEST
        );
        assert_eq!(
            get(&app, "/api/v1/search?q=%20", me).await.0,
            StatusCode::UNPROCESSABLE_ENTITY
        );
        let (status, body) = get(&app, "/api/v1/search?q=a&offset=-1", me).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(body["error"]["details"][0]["field"], "offset");
        for uri in [
            "/api/v1/search?q=pablo&offset=1",
            "/api/v1/search?q=pablo&offset=990&limit=100",
        ] {
            let (status, body) = get(&app, uri, me).await;
            assert_eq!(status, StatusCode::OK, "{uri}");
            assert_eq!(body["data"]["tracks"].as_array().unwrap().len(), 0, "{uri}");
        }
        let (status, body) = get(&app, "/api/v1/tracks/nope", me).await;
        assert_eq!(
            (status, body["error"]["code"].as_str()),
            (StatusCode::BAD_REQUEST, Some("invalid_path"))
        );
        let (status, body) = get(&app, "/api/v1/tracks/1864221539372343296", me).await;
        assert_eq!(
            (status, body["error"]["code"].as_str()),
            (StatusCode::NOT_FOUND, Some("not_found"))
        );

        let (status, body) = get(&app, "/api/v1/search?q=pablo", me).await;
        assert_eq!(status, StatusCode::OK);
        let track = &body["data"]["tracks"][0];
        assert_eq!(track["title"], "Creep");
        assert!(
            track.get("relative_path").is_none(),
            "paths never leave the server"
        );

        let uri = format!("/api/v1/tracks/{}", track["id"].as_str().unwrap());
        let (_, body) = get(&app, &uri, me).await;
        assert_eq!(body["data"]["album"]["title"], "Pablo Honey");
        assert_eq!(body["data"]["album"]["has_cover"], false);
        let (_, albums) = get(&app, "/api/v1/albums", me).await;
        assert_eq!(albums["data"]["total"], 1);
        list_routes_serve_tracks_genres_and_sorted_albums(&app, &token).await;
    }

    async fn raw(
        app: &axum::Router,
        uri: &str,
        token: &str,
        if_none_match: Option<&str>,
    ) -> axum::response::Response {
        let mut request =
            Request::get(uri).header(header::AUTHORIZATION, format!("Bearer {token}"));
        if let Some(etag) = if_none_match {
            request = request.header(header::IF_NONE_MATCH, etag);
        }
        app.clone()
            .oneshot(request.body(Body::empty()).unwrap())
            .await
            .unwrap()
    }

    struct CoverFixture {
        dir: TempDir,
        app: axum::Router,
        artwork: crate::catalog::ArtworkService,
        db: Database,
        alice_token: String,
        bob_token: String,
        original: Vec<u8>,
        album_id: String,
    }

    async fn cover_fixture() -> CoverFixture {
        let dir = TempDir::new();
        let mut config = Config::default();
        config.storage.data_dir = dir.join("data");
        let state = AppState::new(
            config,
            Settings::default(),
            Database::open_in_memory().await.unwrap(),
        );
        let alice = state
            .auth()
            .create_user("alice", "password", false)
            .await
            .unwrap();
        state
            .auth()
            .create_user("bob", "password", false)
            .await
            .unwrap();
        let root = dir.child("music");
        put(
            std::path::Path::new(&root),
            "a/1.flac",
            "silence.flac",
            &[
                (ItemKey::TrackTitle, "One"),
                (ItemKey::TrackArtist, "Ann"),
                (ItemKey::AlbumTitle, "Wide"),
            ],
        );
        let original = jpeg(800, 400);
        std::fs::write(dir.join("music/a/cover.jpg"), &original).unwrap();
        let id = state
            .libraries()
            .create("Music", &root, None)
            .await
            .unwrap();
        state.libraries().set_access(id, &[alice]).await.unwrap();
        let library = state.libraries().get(id).await.unwrap();
        scan(state.db(), &library).await;
        let (alice_token, _) = state
            .auth()
            .sign_in("alice", "password", "phone")
            .await
            .unwrap();
        let (bob_token, _) = state
            .auth()
            .sign_in("bob", "password", "phone")
            .await
            .unwrap();
        let artwork = state.artwork().clone();
        let db = state.db().clone();
        let app = build_router(state).unwrap();

        let (_, albums) = get(&app, "/api/v1/albums", Some(&alice_token)).await;
        let album = &albums["data"]["items"][0];
        assert_eq!(album["has_cover"], true);
        let album_id = album["id"].as_str().unwrap().to_owned();
        let (_, detail) = get(
            &app,
            &format!("/api/v1/albums/{album_id}"),
            Some(&alice_token),
        )
        .await;
        assert_eq!(detail["data"]["tracks"][0]["album"]["has_cover"], true);
        CoverFixture {
            dir,
            app,
            artwork,
            db,
            alice_token,
            bob_token,
            original,
            album_id,
        }
    }

    #[tokio::test]
    async fn album_covers_are_resized_cached_and_revalidated() {
        let CoverFixture {
            dir,
            app,
            alice_token,
            bob_token,
            original,
            album_id,
            ..
        } = cover_fixture().await;
        let uri = format!("/api/v1/albums/{album_id}/cover");

        let response = raw(&app, &format!("{uri}?size=256"), &alice_token, None).await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()[header::CONTENT_TYPE], "image/jpeg");
        let etag = response.headers()[header::ETAG]
            .to_str()
            .unwrap()
            .to_owned();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let thumbnail = image::load_from_memory(&bytes).unwrap();
        assert_eq!((thumbnail.width(), thumbnail.height()), (256, 128));
        assert_eq!(
            std::fs::read_dir(dir.join("data/cache/covers"))
                .unwrap()
                .count(),
            1
        );

        let again = raw(&app, &format!("{uri}?size=256"), &alice_token, Some(&etag)).await;
        assert_eq!(again.status(), StatusCode::NOT_MODIFIED);
        let other_size = raw(&app, &format!("{uri}?size=512"), &alice_token, Some(&etag)).await;
        assert_eq!(
            other_size.status(),
            StatusCode::OK,
            "each size has its own ETag"
        );

        let full = raw(&app, &uri, &alice_token, None).await;
        let bytes = full.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(bytes.as_ref(), original.as_slice());

        assert_eq!(
            raw(&app, &format!("{uri}?size=100"), &alice_token, None)
                .await
                .status(),
            StatusCode::UNPROCESSABLE_ENTITY
        );
        assert_eq!(
            raw(&app, &format!("{uri}?size=256"), &bob_token, None)
                .await
                .status(),
            StatusCode::NOT_FOUND
        );
    }

    #[tokio::test]
    async fn covers_are_rendered_ahead_of_requests_within_the_cache_budget() {
        let CoverFixture {
            dir,
            artwork,
            db,
            album_id,
            ..
        } = cover_fixture().await;
        assert_eq!(artwork.warm(Some(1)).await.unwrap(), 0, "no room");
        assert_eq!(artwork.warm(None).await.unwrap(), 2, "one per size");
        assert_eq!(artwork.warm(None).await.unwrap(), 0, "already rendered");

        let cache = dir.join("data/cache/covers").join(&album_id);
        let rendered = || std::fs::read_dir(&cache).map_or(0, Iterator::count);
        assert_eq!(rendered(), 2);
        std::fs::remove_dir_all(&cache).unwrap();

        let (scans, finished) = tokio::sync::watch::channel(0_u64);
        let settings = crate::settings::SettingsService::new(
            db,
            crate::metrics::Metrics::new(),
            Settings::default(),
        );
        artwork.start(settings, finished);
        for pass in 1..=2 {
            tokio::time::timeout(std::time::Duration::from_secs(30), async {
                while rendered() < 2 {
                    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
                }
            })
            .await
            .expect("the covers were never rendered");
            if pass == 1 {
                std::fs::remove_dir_all(&cache).unwrap();
                scans.send_replace(1);
            }
        }
        artwork.shutdown().await;
    }

    #[tokio::test]
    async fn oversized_covers_are_missing_and_originals_are_streamed() {
        let CoverFixture {
            dir,
            app,
            alice_token,
            original,
            album_id,
            ..
        } = cover_fixture().await;
        let uri = format!("/api/v1/albums/{album_id}/cover");

        let full = raw(&app, &uri, &alice_token, None).await;
        assert_eq!(full.headers()[header::CONTENT_TYPE], "image/jpeg");
        assert_eq!(
            full.headers()[header::CONTENT_LENGTH],
            original.len().to_string()
        );

        std::fs::File::options()
            .write(true)
            .open(dir.join("music/a/cover.jpg"))
            .unwrap()
            .set_len(32 * 1024 * 1024 + 1)
            .unwrap();
        for query in ["", "?size=256"] {
            assert_eq!(
                raw(&app, &format!("{uri}{query}"), &alice_token, None)
                    .await
                    .status(),
                StatusCode::NOT_FOUND,
                "{query}"
            );
        }
    }

    #[tokio::test]
    async fn broken_covers_are_missing_and_orphaned_caches_are_removed() {
        let CoverFixture {
            dir,
            app,
            artwork,
            alice_token,
            album_id,
            ..
        } = cover_fixture().await;
        let uri = format!("/api/v1/albums/{album_id}/cover");
        assert_eq!(
            raw(&app, &format!("{uri}?size=256"), &alice_token, None)
                .await
                .status(),
            StatusCode::OK
        );

        std::fs::write(dir.join("music/a/cover.jpg"), b"not an image").unwrap();
        assert_eq!(
            raw(&app, &format!("{uri}?size=256"), &alice_token, None)
                .await
                .status(),
            StatusCode::NOT_FOUND,
            "a broken cover is a missing cover, not a server error"
        );

        let covers = dir.join("data/cache/covers");
        std::fs::create_dir_all(covers.join("42")).unwrap();
        artwork.remove_orphans().await.unwrap();
        let left: Vec<_> = std::fs::read_dir(&covers)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(left, [album_id.as_str()]);
    }

    #[tokio::test]
    async fn artist_images_are_resized_revalidated_and_permission_checked() {
        let CoverFixture {
            app,
            artwork,
            db,
            alice_token,
            bob_token,
            original,
            ..
        } = cover_fixture().await;
        let artist: i64 = sqlx::query_scalar("SELECT id FROM artists")
            .fetch_one(db.pool())
            .await
            .unwrap();
        let uri = format!("/api/v1/artists/{artist}/image");
        assert_eq!(
            raw(&app, &uri, &alice_token, None).await.status(),
            StatusCode::NOT_FOUND
        );

        artwork
            .store_remote(
                crate::catalog::ArtworkOwner::Artist(artist),
                original.clone(),
            )
            .await
            .unwrap();
        sqlx::query("INSERT INTO artist_artwork (artist_id, path, fetched_at) VALUES (?, ?, 1)")
            .bind(artist)
            .bind("remote")
            .execute(db.pool())
            .await
            .unwrap();

        for uri in ["/api/v1/artists", "/api/v1/search?q=ann"] {
            let (_, body) = get(&app, uri, Some(&alice_token)).await;
            let data = &body["data"];
            let item = data["items"].get(0).unwrap_or(&data["artists"][0]);
            assert_eq!(item["has_image"], true, "{uri}");
        }

        let full = raw(&app, &uri, &alice_token, None).await;
        let bytes = full.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(bytes.as_ref(), original.as_slice());

        let sized = format!("{uri}?size=256");
        let response = raw(&app, &sized, &alice_token, None).await;
        let etag = response.headers()[header::ETAG]
            .to_str()
            .unwrap()
            .to_owned();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(image::load_from_memory(&bytes).unwrap().width(), 256);
        assert_eq!(
            raw(&app, &sized, &alice_token, Some(&etag)).await.status(),
            StatusCode::NOT_MODIFIED
        );
        assert_eq!(
            raw(&app, &format!("{uri}?size=100"), &alice_token, None)
                .await
                .status(),
            StatusCode::UNPROCESSABLE_ENTITY
        );
        assert_eq!(
            raw(&app, &sized, &bob_token, None).await.status(),
            StatusCode::NOT_FOUND,
            "another user's library"
        );
    }
}
