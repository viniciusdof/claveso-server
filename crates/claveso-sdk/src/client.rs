//! SDK client and builder.

use std::time::Duration;

use bytes::Bytes;
use claveso_protocol::{
    API_VERSION, Album, AlbumDetail, ApiResponse, Artist, ArtistDetail, ArtistListQuery,
    AutoplayRequest, AutoplayResult, CoverQuery, CreatePlaylistRequest, CurrentUser, Favorite,
    FavoriteKind, HistoryEntry, HistoryReceipt, Id, ImportPlaylistRequest, Invitation, Invitations,
    InviteRequest, Library, ListQuery, ListenRule, Lyrics, MemberRole, NewHistoryEntry, Page,
    PageQuery, Playlist, PlaylistDetail, PlaylistOp, PlaylistPatch, RecordHistoryRequest, Related,
    RelatedQuery, ScanStatus, SearchQuery, SearchResults, ServerInfo, SetListenRule,
    SetRoleRequest, SignInRequest, SignInResponse, SmartRules, StartScanQuery, Track,
    TrackBatchRequest, TrackListQuery, UserListenRule, Waveform,
};
use reqwest::{Method, RequestBuilder, Response, StatusCode, Url, header};
use serde::de::DeserializeOwned;

use crate::connect::Backoff;
use crate::{Connect, SdkError};

/// Options for negotiated audio playback.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PlaybackOptions {
    /// Highest bitrate the client accepts, 1 to 1000 kbps.
    pub max_bitrate_kbps: Option<u32>,
    /// Accepted container ids such as `ogg`, `adts`, `mp3` or `flac`; empty accepts any.
    pub accept: Vec<String>,
    /// Start position in milliseconds; a positive value asks the server to transcode,
    /// using any compatible profile when `accept` and `max_bitrate_kbps` are unset.
    pub start_ms: Option<u64>,
}

/// Builder for [`Client`].
#[derive(Clone)]
pub struct ClientBuilder {
    base_url: String,
    token: Option<String>,
    request_timeout: Duration,
    connect_timeout: Duration,
    backoff: Backoff,
}

impl std::fmt::Debug for ClientBuilder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ClientBuilder")
            .field("base_url", &self.base_url)
            .field("has_token", &self.token.is_some())
            .field("request_timeout", &self.request_timeout)
            .field("connect_timeout", &self.connect_timeout)
            .field("backoff", &self.backoff)
            .finish()
    }
}

impl ClientBuilder {
    /// Creates a builder for `base_url`.
    #[must_use]
    pub fn new(base_url: impl Into<String>) -> Self {
        Self {
            base_url: base_url.into(),
            token: None,
            request_timeout: Duration::from_secs(30),
            connect_timeout: Duration::from_secs(10),
            backoff: Backoff::default(),
        }
    }

    /// Limits each API call, body included; defaults to 30 seconds. Audio streams are not limited.
    #[must_use]
    pub const fn request_timeout(mut self, timeout: Duration) -> Self {
        self.request_timeout = timeout;
        self
    }

    /// Limits opening an HTTP connection; defaults to 10 seconds. Connect is bounded by [`claveso_protocol::connect::HELLO_TIMEOUT`].
    #[must_use]
    pub const fn connect_timeout(mut self, timeout: Duration) -> Self {
        self.connect_timeout = timeout;
        self
    }

    /// Connect reconnection waits `first`, then doubles up to `max`; defaults to 0.5 and 30 seconds.
    #[must_use]
    pub fn reconnect_backoff(mut self, first: Duration, max: Duration) -> Self {
        // A zero delay would retry in a tight loop.
        let first = first.max(Duration::from_millis(1));
        self.backoff = Backoff {
            first,
            max: max.max(first),
        };
        self
    }

    /// Sets the Bearer token.
    #[must_use]
    pub fn with_token(mut self, token: impl Into<String>) -> Self {
        self.token = Some(token.into());
        self
    }

    /// Validates configuration and builds a [`Client`].
    ///
    /// # Errors
    ///
    /// [`SdkError::InvalidBaseUrl`] unless `base_url` is an `http` or `https` URL with a host.
    pub fn build(self) -> Result<Client, SdkError> {
        let invalid = || SdkError::InvalidBaseUrl(self.base_url.clone());
        let url = Url::parse(self.base_url.trim()).map_err(|_| invalid())?;
        if !matches!(url.scheme(), "http" | "https")
            || !url.has_host()
            || url.query().is_some()
            || url.fragment().is_some()
        {
            return Err(invalid());
        }
        let http = reqwest::Client::builder()
            .user_agent(concat!("claveso-sdk/", env!("CARGO_PKG_VERSION")))
            .connect_timeout(self.connect_timeout)
            .build()?;
        Ok(Client {
            http,
            base_url: url.as_str().trim_end_matches('/').to_owned(),
            token: self.token,
            request_timeout: self.request_timeout,
            backoff: self.backoff,
        })
    }
}

/// Claveso API client.
#[derive(Clone)]
pub struct Client {
    http: reqwest::Client,
    base_url: String,
    token: Option<String>,
    request_timeout: Duration,
    backoff: Backoff,
}

impl std::fmt::Debug for Client {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Client")
            .field("base_url", &self.base_url)
            .field("has_token", &self.token.is_some())
            .finish_non_exhaustive()
    }
}

/// An album cover or artist image.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cover {
    /// MIME type, such as `image/jpeg`.
    pub content_type: String,
    /// Image bytes.
    pub bytes: Bytes,
    /// Validator to send back as `if_none_match`; changes when the image is replaced.
    pub etag: Option<String>,
}

/// An open audio stream.
#[derive(Debug)]
pub struct TrackStream {
    response: Response,
}

impl TrackStream {
    /// MIME type of the audio, such as `audio/flac`.
    #[must_use]
    pub fn content_type(&self) -> Option<&str> {
        self.response
            .headers()
            .get(header::CONTENT_TYPE)?
            .to_str()
            .ok()
    }

    /// Bytes this stream will deliver, from the requested offset to the end.
    #[must_use]
    pub fn content_length(&self) -> Option<u64> {
        self.response.content_length()
    }

    /// Whether the server sent the original file (`direct`) or a transcode (`transcode`).
    #[must_use]
    pub fn playback_mode(&self) -> Option<&str> {
        self.response
            .headers()
            .get("x-claveso-playback")?
            .to_str()
            .ok()
    }

    /// Transcode profile id chosen or forced for this stream.
    #[must_use]
    pub fn profile(&self) -> Option<&str> {
        self.response
            .headers()
            .get("x-claveso-profile")?
            .to_str()
            .ok()
    }

    /// Next chunk of audio; `None` at the end.
    ///
    /// # Errors
    ///
    /// [`SdkError::Transport`] if the connection fails.
    pub async fn chunk(&mut self) -> Result<Option<Bytes>, SdkError> {
        Ok(self.response.chunk().await?)
    }
}

impl Client {
    /// Returns a [`ClientBuilder`] for `base_url`.
    #[must_use]
    pub fn builder(base_url: impl Into<String>) -> ClientBuilder {
        ClientBuilder::new(base_url)
    }

    /// Normalized server base URL.
    #[must_use]
    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    /// Bearer token, for players that fetch [`Client::stream_url`] themselves.
    #[must_use]
    pub fn token(&self) -> Option<&str> {
        self.token.as_deref()
    }

    /// Returns the `/ws/v1/connect` URL.
    #[must_use]
    pub fn connect_ws_url(&self) -> String {
        let rest = self.base_url.strip_prefix("http").unwrap_or(&self.base_url);
        format!("ws{rest}/ws/{API_VERSION}/connect")
    }

    /// Joins the user's Connect session as a player or a remote control.
    ///
    /// # Errors
    ///
    /// [`SdkError::Unauthorized`] without a valid token, [`SdkError::WebSocket`] if the
    /// server cannot be reached.
    pub async fn connect(&self, player: bool) -> Result<Connect, SdkError> {
        Connect::open(
            self.connect_ws_url(),
            self.token.clone(),
            player,
            self.backoff,
        )
        .await
    }

    /// Server version, protocol versions and enabled features.
    ///
    /// # Errors
    ///
    /// See [`SdkError`].
    pub async fn info(&self) -> Result<ServerInfo, SdkError> {
        self.data(self.request(Method::GET, "/info")).await
    }

    /// Signs in as a new device and keeps its token for later calls.
    ///
    /// # Errors
    ///
    /// [`SdkError::Unauthorized`] for wrong credentials, [`SdkError::RateLimited`] after too many tries.
    pub async fn sign_in(
        &mut self,
        username: &str,
        password: &str,
        device_name: &str,
    ) -> Result<SignInResponse, SdkError> {
        let body = SignInRequest {
            username: username.to_owned(),
            password: password.to_owned(),
            device_name: device_name.to_owned(),
        };
        let sign_in: SignInResponse = self
            .data(self.request(Method::POST, "/auth/sign-in").json(&body))
            .await?;
        self.token = Some(sign_in.token.clone());
        Ok(sign_in)
    }

    /// Revokes this device's token; the token is forgotten even if that fails.
    ///
    /// # Errors
    ///
    /// See [`SdkError`].
    pub async fn sign_out(&mut self) -> Result<(), SdkError> {
        let result = self
            .send(self.request(Method::POST, "/auth/sign-out"))
            .await;
        self.token = None;
        result.map(drop)
    }

    /// The signed-in user.
    ///
    /// # Errors
    ///
    /// See [`SdkError`].
    pub async fn me(&self) -> Result<CurrentUser, SdkError> {
        self.data(self.request(Method::GET, "/me")).await
    }

    /// The listen rule that applies to the signed-in user.
    ///
    /// Read it after sign-in so a play recorded offline counts the way the server will count it.
    ///
    /// # Errors
    ///
    /// See [`SdkError`].
    pub async fn listen_rule(&self) -> Result<UserListenRule, SdkError> {
        self.data(self.request(Method::GET, "/me/listen-rule"))
            .await
    }

    /// Sets the user's own listen rule, or `None` to inherit the server default.
    ///
    /// # Errors
    ///
    /// [`SdkError::Validation`] when the rule is impossible, such as a share outside 1 to 100.
    pub async fn set_listen_rule(
        &self,
        rule: Option<ListenRule>,
    ) -> Result<UserListenRule, SdkError> {
        let body = SetListenRule { rule };
        self.data(self.request(Method::PUT, "/me/listen-rule").json(&body))
            .await
    }

    /// The user's favorites, tracks, albums and artists mixed, newest first.
    ///
    /// # Errors
    ///
    /// See [`SdkError`].
    pub async fn favorites(&self, query: &PageQuery) -> Result<Page<Favorite>, SdkError> {
        self.data(self.request(Method::GET, "/me/favorites").query(query))
            .await
    }

    /// Favorites a track, album or artist; adding an existing favorite changes nothing.
    ///
    /// # Errors
    ///
    /// [`SdkError::NotFound`] when the item is not in the user's libraries.
    pub async fn set_favorite(&self, kind: FavoriteKind, id: Id) -> Result<(), SdkError> {
        self.send(self.request(Method::PUT, &Self::favorite_path(kind, id)))
            .await
            .map(drop)
    }

    /// Removes a favorite; removing one that is not there changes nothing.
    ///
    /// # Errors
    ///
    /// See [`SdkError`].
    pub async fn remove_favorite(&self, kind: FavoriteKind, id: Id) -> Result<(), SdkError> {
        self.send(self.request(Method::DELETE, &Self::favorite_path(kind, id)))
            .await
            .map(drop)
    }

    /// Libraries the user can access.
    ///
    /// # Errors
    ///
    /// See [`SdkError`].
    pub async fn libraries(&self) -> Result<Vec<Library>, SdkError> {
        self.data(self.request(Method::GET, "/libraries")).await
    }

    /// Starts scanning a library unless a scan is running; admins only.
    ///
    /// # Errors
    ///
    /// [`SdkError::Api`] with status 403 for non-admins, [`SdkError::NotFound`] for unknown libraries.
    pub async fn start_scan(&self, library_id: Id) -> Result<Option<ScanStatus>, SdkError> {
        let path = format!("/libraries/{library_id}/scan");
        self.data(self.request(Method::POST, &path)).await
    }

    /// Starts a scan that may mark any share of the library missing; admins only.
    ///
    /// # Errors
    ///
    /// [`SdkError::Api`] with status 403 for non-admins, [`SdkError::NotFound`] for unknown libraries.
    pub async fn start_scan_anyway(&self, library_id: Id) -> Result<Option<ScanStatus>, SdkError> {
        let path = format!("/libraries/{library_id}/scan");
        let query = StartScanQuery { force: true };
        self.data(self.request(Method::POST, &path).query(&query))
            .await
    }

    /// The latest scan of a library, `None` if none ran since the server started; admins only.
    ///
    /// # Errors
    ///
    /// [`SdkError::Api`] with status 403 for non-admins, [`SdkError::NotFound`] for unknown libraries.
    pub async fn library_scan(&self, library_id: Id) -> Result<Option<ScanStatus>, SdkError> {
        let path = format!("/libraries/{library_id}/scan");
        self.data(self.request(Method::GET, &path)).await
    }

    /// Reports listening history from this device; resending the same `client_id` is ignored.
    ///
    /// # Errors
    ///
    /// [`SdkError::Validation`] for an empty or oversized batch, or a bad `client_id`.
    pub async fn record_history(
        &self,
        entries: &[NewHistoryEntry],
    ) -> Result<HistoryReceipt, SdkError> {
        let body = RecordHistoryRequest {
            entries: entries.to_vec(),
        };
        self.data(self.request(Method::POST, "/history").json(&body))
            .await
    }

    /// One page of the user's listening history, newest first.
    ///
    /// # Errors
    ///
    /// See [`SdkError`].
    pub async fn history(&self, query: &PageQuery) -> Result<Page<HistoryEntry>, SdkError> {
        self.data(self.request(Method::GET, "/history").query(query))
            .await
    }

    /// One page of artists.
    ///
    /// # Errors
    ///
    /// See [`SdkError`].
    pub async fn artists(&self, query: &ArtistListQuery) -> Result<Page<Artist>, SdkError> {
        self.data(self.request(Method::GET, "/artists").query(query))
            .await
    }

    /// An artist and their albums.
    ///
    /// # Errors
    ///
    /// See [`SdkError`].
    pub async fn artist(&self, id: Id) -> Result<ArtistDetail, SdkError> {
        self.data(self.request(Method::GET, &format!("/artists/{id}")))
            .await
    }

    /// Artists similar to an artist, best first.
    ///
    /// # Errors
    ///
    /// See [`SdkError`].
    pub async fn similar_artists(
        &self,
        id: Id,
        query: &RelatedQuery,
    ) -> Result<Related<Artist>, SdkError> {
        self.data(
            self.request(Method::GET, &format!("/artists/{id}/similar"))
                .query(query),
        )
        .await
    }

    /// An artist's most popular tracks.
    ///
    /// # Errors
    ///
    /// See [`SdkError`].
    pub async fn top_tracks(
        &self,
        id: Id,
        query: &RelatedQuery,
    ) -> Result<Related<Track>, SdkError> {
        self.data(
            self.request(Method::GET, &format!("/artists/{id}/top-tracks"))
                .query(query),
        )
        .await
    }

    /// Tracks similar to a track, best first; ask again later while `pending`.
    ///
    /// # Errors
    ///
    /// See [`SdkError`].
    pub async fn similar_tracks(
        &self,
        id: Id,
        query: &RelatedQuery,
    ) -> Result<Related<Track>, SdkError> {
        self.data(
            self.request(Method::GET, &format!("/tracks/{id}/similar"))
                .query(query),
        )
        .await
    }

    /// Picks tracks for the seed and appends them to the caller's Connect queue.
    ///
    /// The caller's device must have joined Connect first.
    ///
    /// # Errors
    ///
    /// See [`SdkError`].
    pub async fn autoplay(&self, request: &AutoplayRequest) -> Result<AutoplayResult, SdkError> {
        self.data(
            self.request(Method::POST, "/session/autoplay")
                .json(request),
        )
        .await
    }

    /// One page of albums.
    ///
    /// # Errors
    ///
    /// See [`SdkError`].
    pub async fn albums(&self, query: &ListQuery) -> Result<Page<Album>, SdkError> {
        self.data(self.request(Method::GET, "/albums").query(query))
            .await
    }

    /// One page of tracks, by title.
    ///
    /// # Errors
    ///
    /// See [`SdkError`].
    pub async fn list_tracks(&self, query: &TrackListQuery) -> Result<Page<Track>, SdkError> {
        self.data(self.request(Method::GET, "/tracks").query(query))
            .await
    }

    /// Genres of the tracks the user can access, by name.
    ///
    /// # Errors
    ///
    /// See [`SdkError`].
    pub async fn genres(&self) -> Result<Vec<String>, SdkError> {
        self.data(self.request(Method::GET, "/genres")).await
    }

    /// An album and its tracks.
    ///
    /// # Errors
    ///
    /// See [`SdkError`].
    pub async fn album(&self, id: Id) -> Result<AlbumDetail, SdkError> {
        self.data(self.request(Method::GET, &format!("/albums/{id}")))
            .await
    }

    /// A track.
    ///
    /// # Errors
    ///
    /// See [`SdkError`].
    pub async fn track(&self, id: Id) -> Result<Track, SdkError> {
        self.data(self.request(Method::GET, &format!("/tracks/{id}")))
            .await
    }

    /// Fetches up to [`MAX_TRACK_BATCH`](claveso_protocol::limits::MAX_TRACK_BATCH) tracks in request order; unknown or inaccessible ids are omitted.
    ///
    /// # Errors
    ///
    /// [`SdkError::Validation`] when `ids` exceeds the batch limit.
    pub async fn tracks(&self, ids: &[Id]) -> Result<Vec<Track>, SdkError> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let body = TrackBatchRequest { ids: ids.to_vec() };
        self.data(self.request(Method::POST, "/tracks/batch").json(&body))
            .await
    }

    /// A track's waveform, for drawing a seek bar.
    ///
    /// # Errors
    ///
    /// [`SdkError::NotFound`] until the server has analyzed the track.
    pub async fn waveform(&self, id: Id) -> Result<Waveform, SdkError> {
        self.data(self.request(Method::GET, &format!("/tracks/{id}/waveform")))
            .await
    }

    /// A track's lyrics, synced or plain.
    ///
    /// # Errors
    ///
    /// [`SdkError::NotFound`] when the track has no lyrics.
    pub async fn lyrics(&self, id: Id) -> Result<Lyrics, SdkError> {
        self.data(self.request(Method::GET, &format!("/tracks/{id}/lyrics")))
            .await
    }

    /// Best matching artists, albums and tracks.
    ///
    /// # Errors
    ///
    /// See [`SdkError`].
    pub async fn search(&self, query: &SearchQuery) -> Result<SearchResults, SdkError> {
        self.data(self.request(Method::GET, "/search").query(query))
            .await
    }

    /// Invites another user to the user's session, starting a Jam.
    ///
    /// # Errors
    ///
    /// [`SdkError::RateLimited`] after too many, [`SdkError::Api`] with 403 when the user is a guest elsewhere. An unknown username is not an error.
    pub async fn invite(&self, username: &str, role: MemberRole) -> Result<Invitation, SdkError> {
        let body = InviteRequest {
            username: username.to_owned(),
            role,
        };
        self.data(
            self.request(Method::POST, "/session/invitations")
                .json(&body),
        )
        .await
    }

    /// Pending invitations to and from the user.
    ///
    /// # Errors
    ///
    /// See [`SdkError`].
    pub async fn invitations(&self) -> Result<Invitations, SdkError> {
        self.data(self.request(Method::GET, "/session/invitations"))
            .await
    }

    /// Joins the session of an invitation; the user's devices move there.
    ///
    /// # Errors
    ///
    /// [`SdkError::Api`] with 410 when it expired, 409 while hosting a Jam with guests.
    pub async fn accept_invitation(&self, id: Id) -> Result<(), SdkError> {
        self.send(self.request(Method::POST, &format!("/session/invitations/{id}/accept")))
            .await?;
        Ok(())
    }

    /// Declines an invitation to the user, or cancels one the user sent.
    ///
    /// # Errors
    ///
    /// See [`SdkError`].
    pub async fn dismiss_invitation(&self, id: Id) -> Result<(), SdkError> {
        self.send(self.request(Method::DELETE, &format!("/session/invitations/{id}")))
            .await?;
        Ok(())
    }

    /// Changes what a guest of the user's session may do.
    ///
    /// # Errors
    ///
    /// See [`SdkError`].
    pub async fn set_member_role(&self, user_id: Id, role: MemberRole) -> Result<(), SdkError> {
        let request = self
            .request(Method::PUT, &format!("/session/members/{user_id}/role"))
            .json(&SetRoleRequest { role });
        self.send(request).await?;
        Ok(())
    }

    /// Sends a guest of the user's session home.
    ///
    /// # Errors
    ///
    /// See [`SdkError`].
    pub async fn remove_member(&self, user_id: Id) -> Result<(), SdkError> {
        self.send(self.request(Method::DELETE, &format!("/session/members/{user_id}")))
            .await?;
        Ok(())
    }

    /// Sends every guest of the user's session home.
    ///
    /// # Errors
    ///
    /// See [`SdkError`].
    pub async fn end_jam(&self) -> Result<(), SdkError> {
        self.send(self.request(Method::DELETE, "/session/members"))
            .await?;
        Ok(())
    }

    /// Leaves the Jam the user joined; their devices go back to their own session.
    ///
    /// # Errors
    ///
    /// See [`SdkError`].
    pub async fn leave_jam(&self) -> Result<(), SdkError> {
        self.send(self.request(Method::POST, "/session/leave"))
            .await?;
        Ok(())
    }

    /// One page of the user's playlists, most recently changed first.
    ///
    /// # Errors
    ///
    /// See [`SdkError`].
    pub async fn playlists(&self, query: &PageQuery) -> Result<Page<Playlist>, SdkError> {
        self.data(self.request(Method::GET, "/playlists").query(query))
            .await
    }

    /// A playlist and its entries; unavailable entries have no `track`.
    ///
    /// # Errors
    ///
    /// See [`SdkError`].
    pub async fn playlist(&self, id: Id) -> Result<PlaylistDetail, SdkError> {
        self.data(self.request(Method::GET, &format!("/playlists/{id}")))
            .await
    }

    /// Creates a playlist.
    ///
    /// # Errors
    ///
    /// [`SdkError::Validation`] for a bad name, too many tracks or an inaccessible track.
    pub async fn create_playlist(
        &self,
        name: &str,
        tracks: &[Id],
    ) -> Result<PlaylistDetail, SdkError> {
        let body = CreatePlaylistRequest {
            name: name.to_owned(),
            tracks: tracks.to_vec(),
            rules: None,
        };
        self.data(self.request(Method::POST, "/playlists").json(&body))
            .await
    }

    /// Imports an M3U/M3U8 playlist, matching entries by path then metadata.
    ///
    /// # Errors
    ///
    /// [`SdkError::Validation`] for a bad name or M3U content; see [`Client::create_playlist`].
    pub async fn import_playlist(
        &self,
        name: Option<&str>,
        content: &str,
    ) -> Result<PlaylistDetail, SdkError> {
        let body = ImportPlaylistRequest {
            name: name.map(ToOwned::to_owned),
            content: content.to_owned(),
        };
        self.data(self.request(Method::POST, "/playlists/import").json(&body))
            .await
    }

    /// URL of a playlist as M3U8; needs the Bearer token.
    #[must_use]
    pub fn playlist_export_url(&self, id: Id) -> String {
        self.url(&format!("/playlists/{id}/export"))
    }

    /// Exports a playlist as M3U8.
    ///
    /// # Errors
    ///
    /// See [`SdkError`].
    pub async fn export_playlist(&self, id: Id) -> Result<String, SdkError> {
        let response = self
            .send(self.request(Method::GET, &format!("/playlists/{id}/export")))
            .await?;
        Ok(response.text().await?)
    }

    /// Creates a smart playlist, whose entries are the tracks `rules` match on each read.
    ///
    /// # Errors
    ///
    /// [`SdkError::Validation`] for a bad name or rules out of bounds.
    pub async fn create_smart_playlist(
        &self,
        name: &str,
        rules: &SmartRules,
    ) -> Result<PlaylistDetail, SdkError> {
        let body = CreatePlaylistRequest {
            name: name.to_owned(),
            tracks: Vec::new(),
            rules: Some(rules.clone()),
        };
        self.data(self.request(Method::POST, "/playlists").json(&body))
            .await
    }

    /// Deletes a playlist.
    ///
    /// # Errors
    ///
    /// See [`SdkError`].
    pub async fn delete_playlist(&self, id: Id) -> Result<(), SdkError> {
        self.send(self.request(Method::DELETE, &format!("/playlists/{id}")))
            .await?;
        Ok(())
    }

    /// Applies `patch` to the playlist, which must still be at `patch.revision`.
    ///
    /// # Errors
    ///
    /// [`SdkError::Api`] with status 409 when the playlist changed; reload and retry.
    pub async fn patch_playlist(
        &self,
        id: Id,
        patch: &PlaylistPatch,
    ) -> Result<PlaylistDetail, SdkError> {
        self.data(
            self.request(Method::PATCH, &format!("/playlists/{id}"))
                .json(patch),
        )
        .await
    }

    /// Renames a playlist still at `revision`.
    ///
    /// # Errors
    ///
    /// See [`Client::patch_playlist`].
    pub async fn rename_playlist(
        &self,
        id: Id,
        revision: i64,
        name: &str,
    ) -> Result<PlaylistDetail, SdkError> {
        let ops = [PlaylistOp::Rename {
            name: name.to_owned(),
        }];
        self.patch_playlist(
            id,
            &PlaylistPatch {
                revision,
                ops: ops.into(),
            },
        )
        .await
    }

    /// Replaces the rules of a smart playlist still at `revision`.
    ///
    /// # Errors
    ///
    /// See [`Client::patch_playlist`].
    pub async fn set_playlist_rules(
        &self,
        id: Id,
        revision: i64,
        rules: &SmartRules,
    ) -> Result<PlaylistDetail, SdkError> {
        let ops = [PlaylistOp::SetRules {
            rules: rules.clone(),
        }];
        self.patch_playlist(
            id,
            &PlaylistPatch {
                revision,
                ops: ops.into(),
            },
        )
        .await
    }

    /// Appends tracks to a playlist still at `revision`.
    ///
    /// # Errors
    ///
    /// See [`Client::patch_playlist`].
    pub async fn add_to_playlist(
        &self,
        id: Id,
        revision: i64,
        tracks: &[Id],
    ) -> Result<PlaylistDetail, SdkError> {
        let ops = [PlaylistOp::Append {
            tracks: tracks.to_vec(),
        }];
        self.patch_playlist(
            id,
            &PlaylistPatch {
                revision,
                ops: ops.into(),
            },
        )
        .await
    }

    /// Removes the entry at `position` from a playlist still at `revision`.
    ///
    /// # Errors
    ///
    /// See [`Client::patch_playlist`].
    pub async fn remove_from_playlist(
        &self,
        id: Id,
        revision: i64,
        position: usize,
    ) -> Result<PlaylistDetail, SdkError> {
        let ops = [PlaylistOp::Remove { index: position }];
        self.patch_playlist(
            id,
            &PlaylistPatch {
                revision,
                ops: ops.into(),
            },
        )
        .await
    }

    /// Moves the entry at `from` to `to` in a playlist still at `revision`.
    ///
    /// # Errors
    ///
    /// See [`Client::patch_playlist`].
    pub async fn move_in_playlist(
        &self,
        id: Id,
        revision: i64,
        from: usize,
        to: usize,
    ) -> Result<PlaylistDetail, SdkError> {
        let ops = [PlaylistOp::Move { from, to }];
        self.patch_playlist(
            id,
            &PlaylistPatch {
                revision,
                ops: ops.into(),
            },
        )
        .await
    }

    /// Album cover URL; needs the Bearer token.
    #[must_use]
    pub fn cover_url(&self, album_id: Id, size: Option<u32>) -> String {
        let url = self.url(&format!("/albums/{album_id}/cover"));
        match size {
            Some(size) => format!("{url}?size={size}"),
            None => url,
        }
    }

    /// An album cover, as a 256 or 512 pixel JPEG or the original image.
    ///
    /// Pass the previous cover's [`etag`](Cover::etag) as `if_none_match`; `Ok(None)` means it
    /// did not change (HTTP 304).
    ///
    /// # Errors
    ///
    /// [`SdkError::NotFound`] if the album has no cover.
    pub async fn album_cover(
        &self,
        album_id: Id,
        size: Option<u32>,
        if_none_match: Option<&str>,
    ) -> Result<Option<Cover>, SdkError> {
        self.image(&format!("/albums/{album_id}/cover"), size, if_none_match)
            .await
    }

    /// An artist image, as a 256 or 512 pixel JPEG or the original image.
    ///
    /// `if_none_match` works as in [`Client::album_cover`].
    ///
    /// # Errors
    ///
    /// [`SdkError::NotFound`] if the artist has no image.
    pub async fn artist_image(
        &self,
        artist_id: Id,
        size: Option<u32>,
        if_none_match: Option<&str>,
    ) -> Result<Option<Cover>, SdkError> {
        self.image(&format!("/artists/{artist_id}/image"), size, if_none_match)
            .await
    }

    async fn image(
        &self,
        path: &str,
        size: Option<u32>,
        if_none_match: Option<&str>,
    ) -> Result<Option<Cover>, SdkError> {
        let mut request = self.request(Method::GET, path).query(&CoverQuery { size });
        if let Some(etag) = if_none_match {
            request = request.header(header::IF_NONE_MATCH, etag);
        }
        let response = request.send().await?;
        if response.status() == StatusCode::NOT_MODIFIED {
            return Ok(None);
        }
        if !response.status().is_success() {
            return Err(SdkError::from_response(response).await);
        }
        let etag = response
            .headers()
            .get(header::ETAG)
            .and_then(|value| value.to_str().ok())
            .map(ToOwned::to_owned);
        let content_type = response
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .unwrap_or("application/octet-stream")
            .to_owned();
        Ok(Some(Cover {
            content_type,
            bytes: response.bytes().await?,
            etag,
        }))
    }

    /// Original audio file URL; needs the Bearer token and honors `Range`.
    #[must_use]
    pub fn stream_url(&self, track_id: Id) -> String {
        self.url(&format!("/tracks/{track_id}/stream"))
    }

    /// Live transcode URL from `start_ms`; needs the Bearer token.
    ///
    /// Profiles are advertised by [`Client::info`].
    #[must_use]
    pub fn transcode_url(&self, track_id: Id, profile: &str, start_ms: u64) -> String {
        self.url(&format!(
            "/tracks/{track_id}/stream?profile={profile}&start_ms={start_ms}"
        ))
    }

    /// Explicit transcode URL from `start_ms`; needs the Bearer token.
    ///
    /// Profiles are advertised by [`Client::info`]. For negotiation, use [`Client::playback_url`].
    #[must_use]
    pub fn playback_url(&self, track_id: Id, options: &PlaybackOptions) -> String {
        let base = self.url(&format!("/tracks/{track_id}/stream"));
        let Ok(mut url) = Url::parse(&base) else {
            return base;
        };
        {
            let mut query = url.query_pairs_mut();
            if let Some(max) = options.max_bitrate_kbps {
                query.append_pair("max_bitrate_kbps", &max.to_string());
            }
            if !options.accept.is_empty() {
                query.append_pair("accept", &options.accept.join(","));
            }
            if let Some(start_ms) = options.start_ms {
                query.append_pair("start_ms", &start_ms.to_string());
            }
        }
        url.into()
    }

    /// Opens a negotiated or explicit transcode stream for `options`.
    ///
    /// # Errors
    ///
    /// [`SdkError::Api`] with status 400 for an unknown profile, 404 for a missing track,
    /// 406 when no accepted format fits, 422 for invalid options, and 503 when `FFmpeg` is unavailable.
    pub async fn play_stream(
        &self,
        track_id: Id,
        options: &PlaybackOptions,
    ) -> Result<TrackStream, SdkError> {
        let url = self.playback_url(track_id, options);
        let request = self.untimed_url_request(Method::GET, &url);
        Ok(TrackStream {
            response: self.send(request).await?,
        })
    }

    /// Opens an explicit transcode of a track from `start_ms`.
    ///
    /// # Errors
    ///
    /// [`SdkError::Api`] with status 400 for an unknown profile, 404 for a missing track
    /// and 503 when `FFmpeg` is unavailable.
    pub async fn transcode(
        &self,
        track_id: Id,
        profile: &str,
        start_ms: u64,
    ) -> Result<TrackStream, SdkError> {
        let options = PlaybackOptions {
            max_bitrate_kbps: None,
            accept: Vec::new(),
            start_ms: Some(start_ms),
        };
        let base = self.playback_url(track_id, &options);
        let url = Url::parse(&base).map_or(base, |mut url| {
            url.query_pairs_mut().append_pair("profile", profile);
            url.into()
        });
        let request = self.untimed_url_request(Method::GET, &url);
        Ok(TrackStream {
            response: self.send(request).await?,
        })
    }

    /// Opens a track's original file, starting `offset` bytes in.
    ///
    /// # Errors
    ///
    /// [`SdkError::Api`] with status 416 if `offset` is past the end.
    pub async fn stream(&self, track_id: Id, offset: u64) -> Result<TrackStream, SdkError> {
        let mut request = self.untimed_request(Method::GET, &format!("/tracks/{track_id}/stream"));
        if offset > 0 {
            request = request.header(header::RANGE, format!("bytes={offset}-"));
        }
        Ok(TrackStream {
            response: self.send(request).await?,
        })
    }

    fn favorite_path(kind: FavoriteKind, id: Id) -> String {
        format!("/me/favorites/{}/{}", kind.as_str(), id.get())
    }

    fn url(&self, path: &str) -> String {
        format!("{}/api/{API_VERSION}{path}", self.base_url)
    }

    fn request(&self, method: Method, path: &str) -> RequestBuilder {
        self.untimed_request(method, path)
            .timeout(self.request_timeout)
    }

    fn untimed_request(&self, method: Method, path: &str) -> RequestBuilder {
        self.untimed_url_request(method, &self.url(path))
    }

    fn untimed_url_request(&self, method: Method, url: &str) -> RequestBuilder {
        let request = self.http.request(method, url);
        match &self.token {
            Some(token) => request.bearer_auth(token),
            None => request,
        }
    }

    async fn send(&self, request: RequestBuilder) -> Result<Response, SdkError> {
        let response = request.send().await?;
        if response.status().is_success() {
            Ok(response)
        } else {
            Err(SdkError::from_response(response).await)
        }
    }

    async fn data<T: DeserializeOwned>(&self, request: RequestBuilder) -> Result<T, SdkError> {
        let response = self.send(request).await?;
        Ok(response.json::<ApiResponse<T>>().await?.data)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_and_normalizes_urls() {
        let client = Client::builder("HTTPS://music.example.com/claveso/")
            .with_token("secret-token")
            .build()
            .unwrap();

        assert_eq!(client.base_url(), "https://music.example.com/claveso");
        assert_eq!(client.token(), Some("secret-token"));
        assert_eq!(
            client.stream_url(Id::from(7)),
            "https://music.example.com/claveso/api/v1/tracks/7/stream"
        );
        assert_eq!(
            client.transcode_url(Id::from(7), "opus-128", 1500),
            "https://music.example.com/claveso/api/v1/tracks/7/stream?profile=opus-128&start_ms=1500"
        );
        assert_eq!(
            client.playback_url(
                Id::from(7),
                &PlaybackOptions {
                    max_bitrate_kbps: Some(128),
                    accept: vec!["ogg".to_owned(), "mp3".to_owned()],
                    start_ms: Some(1500),
                }
            ),
            "https://music.example.com/claveso/api/v1/tracks/7/stream?max_bitrate_kbps=128&accept=ogg%2Cmp3&start_ms=1500"
        );
        assert_eq!(
            client.cover_url(Id::from(7), Some(256)),
            "https://music.example.com/claveso/api/v1/albums/7/cover?size=256"
        );
        assert_eq!(
            client.connect_ws_url(),
            "wss://music.example.com/claveso/ws/v1/connect"
        );
    }

    #[test]
    fn debug_output_never_contains_the_token() {
        let builder = Client::builder("https://music.example.com").with_token("secret-token");
        assert!(!format!("{builder:?}").contains("secret-token"));
        let client = builder.build().unwrap();
        assert!(!format!("{client:?}").contains("secret-token"));
    }

    #[test]
    fn reconnect_backoff_never_spins_or_shrinks() {
        let builder =
            Client::builder("http://localhost").reconnect_backoff(Duration::ZERO, Duration::ZERO);
        assert_eq!(
            builder.backoff,
            Backoff {
                first: Duration::from_millis(1),
                max: Duration::from_millis(1),
            }
        );
    }

    #[test]
    fn converts_http_to_ws_for_connect() {
        let client = Client::builder("http://localhost:8080").build().unwrap();
        assert_eq!(client.token(), None);
        assert_eq!(client.connect_ws_url(), "ws://localhost:8080/ws/v1/connect");
    }

    #[test]
    fn rejects_invalid_base_urls() {
        for url in [
            "ftp://example.com",
            "https://",
            "https://music example.com",
            "music.example.com",
            "https://music.example.com/?a=1",
        ] {
            assert!(
                matches!(
                    Client::builder(url).build(),
                    Err(SdkError::InvalidBaseUrl(_))
                ),
                "{url}"
            );
        }
    }
}
