//! `Deezer`: artist images, similar artists and top tracks.

use claveso_connector::{
    AccountKind, ArtistArtworkSource, ArtistLookup, ArtworkCandidate, CONNECTOR_API_VERSION,
    Capability, ConfigSchema, Connector, Host, HttpRequest, Manifest, NetworkPolicy, Outcome,
    RelatedTrack, SimilarArtist, SimilaritySource, async_trait,
};
use serde::Deserialize;
use serde::de::DeserializeOwned;

use crate::util::{fold, percent_encode};

const API: &str = "https://api.deezer.com";
const SEARCH_LIMIT: u8 = 25;
const MAX_ISRC_LOOKUPS: usize = 3;
const ISRC_LEN: usize = 12;
const FAN_LEAD: u64 = 10;
const ISRC_SCORE: u8 = 100;
const NAME_SCORE: u8 = 80;
const RETRY_SECS: u64 = 60;
const RELATED_LIMIT: u8 = 50;
const ID_CACHE_SECS: u64 = 60 * 60;
const EMPTY_MD5: &str = "d41d8cd98f00b204e9800998ecf8427e";

/// Finds artist images, similar artists and top tracks on `Deezer`.
pub struct DeezerConnector {
    manifest: Manifest,
}

impl Default for DeezerConnector {
    fn default() -> Self {
        Self::new()
    }
}

impl DeezerConnector {
    /// Builds the connector.
    #[must_use]
    pub fn new() -> Self {
        Self {
            manifest: Manifest {
                id: "deezer".to_owned(),
                name: "Deezer".to_owned(),
                version: "0.1.0".to_owned(),
                api_version: CONNECTOR_API_VERSION,
                description: "Finds artist images, similar artists and top tracks on Deezer."
                    .to_owned(),
                homepage: Some("https://www.deezer.com".to_owned()),
                capabilities: vec![Capability::ArtistArtwork, Capability::Similarity],
                network: NetworkPolicy {
                    allowed_hosts: vec!["api.deezer.com".to_owned(), "*.dzcdn.net".to_owned()],
                    min_interval_ms: 200,
                },
                server_config: ConfigSchema { fields: Vec::new() },
                user_config: ConfigSchema { fields: Vec::new() },
                account: AccountKind::None,
            },
        }
    }
}

impl Connector for DeezerConnector {
    fn manifest(&self) -> &Manifest {
        &self.manifest
    }

    fn artist_artwork(&self) -> Option<&dyn ArtistArtworkSource> {
        Some(self)
    }

    fn similarity(&self) -> Option<&dyn SimilaritySource> {
        Some(self)
    }
}

#[derive(Deserialize)]
struct ApiError {
    code: i64,
    #[serde(default)]
    message: String,
}

#[derive(Deserialize)]
struct Failure {
    error: ApiError,
}

#[derive(Deserialize)]
struct Artist {
    id: u64,
    name: String,
    #[serde(default)]
    nb_fan: u64,
    picture_xl: Option<String>,
}

#[derive(Deserialize)]
struct Track {
    artist: Artist,
    #[serde(default)]
    contributors: Vec<Artist>,
}

#[derive(Deserialize)]
struct List<T> {
    data: Vec<T>,
}

#[derive(Deserialize)]
struct Named {
    name: String,
}

#[derive(Deserialize)]
struct TopTrack {
    title: String,
    artist: Named,
}

async fn get<T: DeserializeOwned>(cx: &dyn Host, path: &str) -> Outcome<T> {
    let response = match cx.http(HttpRequest::get(format!("{API}{path}"))).await {
        Outcome::Found(response) => response,
        Outcome::NotFound => return Outcome::NotFound,
        Outcome::RetryLater { after_secs } => return Outcome::RetryLater { after_secs },
        Outcome::Unauthorized => return Outcome::Unauthorized,
        Outcome::Failed { reason } => return Outcome::Failed { reason },
    };
    if let Ok(Failure { error }) = serde_json::from_slice(&response.body) {
        return match error.code {
            4 | 700 => Outcome::RetryLater {
                after_secs: RETRY_SECS,
            },
            800 => Outcome::NotFound,
            code => Outcome::Failed {
                reason: format!("Deezer error {code}: {}", error.message),
            },
        };
    }
    match serde_json::from_slice(&response.body) {
        Ok(value) if response.status == 200 => Outcome::Found(value),
        _ => Outcome::Failed {
            reason: format!("Deezer answered {}", response.status),
        },
    }
}

fn candidates(artist: &Artist, score: u8) -> Outcome<Vec<ArtworkCandidate>> {
    match artist.picture_xl.as_deref().filter(|url| is_photo(url)) {
        Some(url) => Outcome::Found(vec![ArtworkCandidate {
            url: url.to_owned(),
            score,
        }]),
        None => Outcome::NotFound,
    }
}

fn is_photo(url: &str) -> bool {
    !url.is_empty() && !url.contains("/artist//") && !url.contains(EMPTY_MD5)
}

fn normalized_isrc(value: &str) -> Option<String> {
    let isrc: String = value
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .map(|character| character.to_ascii_uppercase())
        .collect();
    (isrc.len() == ISRC_LEN).then_some(isrc)
}

fn pick(mut namesakes: Vec<Artist>) -> Option<Artist> {
    namesakes.sort_by_key(|artist| std::cmp::Reverse(artist.nb_fan));
    let runner_up = namesakes.get(1).map(|artist| artist.nb_fan);
    let best = namesakes.into_iter().next()?;
    runner_up
        .is_none_or(|fans| best.nb_fan >= fans.max(1).saturating_mul(FAN_LEAD))
        .then_some(best)
}

async fn resolve(cx: &dyn Host, query: &ArtistLookup) -> Outcome<(Artist, u8)> {
    let name = fold(&query.name);
    let isrcs = query.isrcs.iter().filter_map(|isrc| normalized_isrc(isrc));
    for isrc in isrcs.take(MAX_ISRC_LOOKUPS) {
        match get::<Track>(cx, &format!("/track/isrc:{isrc}")).await {
            Outcome::Found(track) => {
                let credited = std::iter::once(track.artist)
                    .chain(track.contributors)
                    .find(|artist| fold(&artist.name) == name);
                if let Some(artist) = credited {
                    return Outcome::Found((artist, ISRC_SCORE));
                }
            }
            Outcome::NotFound => {}
            Outcome::RetryLater { after_secs } => return Outcome::RetryLater { after_secs },
            Outcome::Unauthorized => return Outcome::Unauthorized,
            Outcome::Failed { reason } => return Outcome::Failed { reason },
        }
    }
    let path = format!(
        "/search/artist?q={}&limit={SEARCH_LIMIT}",
        percent_encode(&query.name)
    );
    match get::<List<Artist>>(cx, &path).await {
        Outcome::Found(search) => {
            let namesakes = search
                .data
                .into_iter()
                .filter(|artist| fold(&artist.name) == name)
                .collect();
            pick(namesakes).map_or(Outcome::NotFound, |artist| {
                Outcome::Found((artist, NAME_SCORE))
            })
        }
        Outcome::NotFound => Outcome::NotFound,
        Outcome::RetryLater { after_secs } => Outcome::RetryLater { after_secs },
        Outcome::Unauthorized => Outcome::Unauthorized,
        Outcome::Failed { reason } => Outcome::Failed { reason },
    }
}

async fn artist_list<T: DeserializeOwned>(
    cx: &dyn Host,
    query: &ArtistLookup,
    list: &str,
) -> Outcome<Vec<T>> {
    let key = format!("artist:{}:{}", query.name, query.isrcs.join(","));
    let cached = cx.cache_get(&key).await;
    let id = if let Some(id) = cached.and_then(|id| String::from_utf8(id).ok()) {
        id
    } else {
        let id = match resolve(cx, query).await {
            Outcome::Found((artist, _)) => artist.id.to_string(),
            Outcome::NotFound => return Outcome::NotFound,
            Outcome::RetryLater { after_secs } => return Outcome::RetryLater { after_secs },
            Outcome::Unauthorized => return Outcome::Unauthorized,
            Outcome::Failed { reason } => return Outcome::Failed { reason },
        };
        cx.cache_put(&key, id.clone().into_bytes(), ID_CACHE_SECS)
            .await;
        id
    };
    let path = format!("/artist/{id}/{list}?limit={RELATED_LIMIT}");
    match get::<List<T>>(cx, &path).await {
        Outcome::Found(found) if found.data.is_empty() => Outcome::NotFound,
        found => found.map(|found| found.data),
    }
}

#[async_trait]
impl ArtistArtworkSource for DeezerConnector {
    async fn artist_images(
        &self,
        cx: &dyn Host,
        query: ArtistLookup,
    ) -> Outcome<Vec<ArtworkCandidate>> {
        match resolve(cx, &query).await {
            Outcome::Found((artist, score)) => candidates(&artist, score),
            Outcome::NotFound => Outcome::NotFound,
            Outcome::RetryLater { after_secs } => Outcome::RetryLater { after_secs },
            Outcome::Unauthorized => Outcome::Unauthorized,
            Outcome::Failed { reason } => Outcome::Failed { reason },
        }
    }
}

#[async_trait]
impl SimilaritySource for DeezerConnector {
    async fn similar_artists(
        &self,
        cx: &dyn Host,
        artist: ArtistLookup,
    ) -> Outcome<Vec<SimilarArtist>> {
        let related = artist_list::<Named>(cx, &artist, "related").await;
        related.map(|artists| {
            let similar = artists.into_iter().map(|artist| SimilarArtist {
                name: artist.name,
                musicbrainz_id: None,
            });
            similar.collect()
        })
    }

    async fn top_tracks(&self, cx: &dyn Host, artist: ArtistLookup) -> Outcome<Vec<RelatedTrack>> {
        let top = artist_list::<TopTrack>(cx, &artist, "top").await;
        top.map(|tracks| {
            let related = tracks.into_iter().map(|track| RelatedTrack {
                title: track.title,
                artist: track.artist.name,
                musicbrainz_recording_id: None,
            });
            related.collect()
        })
    }
}

#[cfg(test)]
mod tests {
    use claveso_connector::HttpResponse;

    use super::*;
    use crate::testing::{ScriptedHost, json};

    const PLACEHOLDER: &str =
        "https://cdn-images.dzcdn.net/images/artist//1000x1000-000000-80-0-0.jpg";

    fn photo(id: &str) -> String {
        format!("https://cdn-images.dzcdn.net/images/artist/{id}/1000x1000-000000-80-0-0.jpg")
    }

    fn artist(name: &str, fans: u64, picture: &str) -> serde_json::Value {
        serde_json::json!({ "id": fans, "name": name, "nb_fan": fans, "picture_xl": picture })
    }

    fn search(artists: &[serde_json::Value]) -> Outcome<HttpResponse> {
        json(200, &serde_json::json!({ "data": artists }).to_string())
    }

    fn track(main: &serde_json::Value, others: &[serde_json::Value]) -> Outcome<HttpResponse> {
        let body = serde_json::json!({ "artist": main, "contributors": others });
        json(200, &body.to_string())
    }

    fn error(code: i64) -> Outcome<HttpResponse> {
        let body = serde_json::json!({ "error": { "code": code, "message": "no" } });
        json(200, &body.to_string())
    }

    async fn lookup(
        name: &str,
        isrcs: &[&str],
        responses: Vec<Outcome<HttpResponse>>,
    ) -> (Outcome<Vec<ArtworkCandidate>>, Vec<String>) {
        let host = ScriptedHost::new(responses);
        let query = ArtistLookup {
            name: name.to_owned(),
            musicbrainz_id: None,
            isrcs: isrcs.iter().map(|&isrc| isrc.to_owned()).collect(),
        };
        let outcome = DeezerConnector::new().artist_images(&host, query).await;
        let urls = host
            .take_requests()
            .into_iter()
            .map(|request| request.url)
            .collect();
        (outcome, urls)
    }

    fn found(id: &str, score: u8) -> Outcome<Vec<ArtworkCandidate>> {
        Outcome::Found(vec![ArtworkCandidate {
            url: photo(id),
            score,
        }])
    }

    #[test]
    fn manifest_is_well_formed() {
        let connector = DeezerConnector::new();
        connector.manifest().validate().unwrap();
        assert!(connector.manifest().supports(Capability::ArtistArtwork));
    }

    #[tokio::test]
    async fn an_isrc_finds_the_exact_artist_among_the_contributors() {
        let responses = vec![track(
            &artist("Star", 9_000, &photo("star")),
            &[artist("John Smith", 5, &photo("guest"))],
        )];
        let (outcome, urls) = lookup("John Smith", &["gb-aye-92-00070"], responses).await;
        assert_eq!(outcome, found("guest", ISRC_SCORE));
        assert_eq!(urls, [format!("{API}/track/isrc:GBAYE9200070")]);
    }

    #[tokio::test]
    async fn an_exact_artist_without_a_photo_is_never_guessed_by_name() {
        let responses = vec![
            track(&artist("Nirvana", 10, PLACEHOLDER), &[]),
            search(&[artist("Nirvana", 10_000_000, &photo("famous"))]),
        ];
        let (outcome, urls) = lookup("Nirvana", &["GBAYE9200070"], responses).await;
        assert_eq!(outcome, Outcome::NotFound);
        assert_eq!(urls.len(), 1);
    }

    #[tokio::test]
    async fn unusable_isrcs_fall_back_to_the_name() {
        let responses = vec![
            error(800),
            track(&artist("Someone Else", 1, &photo("other")), &[]),
            search(&[
                artist("Beyoncé", 12_000_000, &photo("b")),
                artist("Rihanna", 18_000_000, &photo("r")),
            ]),
        ];
        let isrcs = ["../../chart", "GBAYE9200070", "GBAYE9200071"];
        let (outcome, urls) = lookup("Beyonce", &isrcs, responses).await;
        assert_eq!(outcome, found("b", NAME_SCORE));
        assert_eq!(urls.len(), 3, "a malformed ISRC is never sent");
        assert_eq!(urls[2], format!("{API}/search/artist?q=Beyonce&limit=25"));
    }

    #[tokio::test]
    async fn namesakes_need_a_clear_lead() {
        for (fans, expected) in [
            ([100, 10], found("a", NAME_SCORE)),
            ([99, 10], Outcome::NotFound),
            ([5, 0], Outcome::NotFound),
        ] {
            let responses = vec![search(&[
                artist("Nirvana", fans[1], &photo("b")),
                artist("Nirvana", fans[0], &photo("a")),
            ])];
            assert_eq!(lookup("Nirvana", &[], responses).await.0, expected);
        }
    }

    #[tokio::test]
    async fn default_pictures_and_other_names_are_not_found() {
        let empty = photo(EMPTY_MD5);
        for artists in [
            vec![artist("Band", 5, PLACEHOLDER)],
            vec![artist("Band", 5, &empty)],
            vec![artist("Another Band", 5, &photo("x"))],
            Vec::new(),
        ] {
            let (outcome, _) = lookup("Band", &[], vec![search(&artists)]).await;
            assert_eq!(outcome, Outcome::NotFound);
        }
    }

    #[tokio::test]
    async fn quota_errors_are_retried_and_others_fail() {
        for code in [4, 700] {
            let (outcome, urls) = lookup("Band", &["GBAYE9200070"], vec![error(code)]).await;
            assert_eq!(
                outcome,
                Outcome::RetryLater {
                    after_secs: RETRY_SECS
                }
            );
            assert_eq!(urls.len(), 1);
        }
        for response in [error(500), json(502, "<html>")] {
            let (outcome, _) = lookup("Band", &[], vec![response]).await;
            assert!(matches!(outcome, Outcome::Failed { .. }));
        }
    }

    fn nirvana(isrcs: &[&str]) -> ArtistLookup {
        ArtistLookup {
            name: "Nirvana".to_owned(),
            musicbrainz_id: None,
            isrcs: isrcs.iter().map(|&isrc| isrc.to_owned()).collect(),
        }
    }

    #[tokio::test]
    async fn similar_artists_and_top_tracks_resolve_the_artist_once() {
        let related = serde_json::json!({ "data": [{ "name": "Pixies" }, { "name": "Hole" }] });
        let top = serde_json::json!({
            "data": [{ "title": "Lithium", "artist": { "name": "Nirvana" } }]
        });
        let host = ScriptedHost::new(vec![
            track(&artist("Nirvana", 415, &photo("a")), &[]),
            json(200, &related.to_string()),
            json(200, &top.to_string()),
        ]);
        let query = nirvana(&["GBAYE9200070"]);
        let connector = DeezerConnector::new();
        let Outcome::Found(similar) = connector.similar_artists(&host, query.clone()).await else {
            panic!("expected similar artists");
        };
        let names: Vec<&str> = similar.iter().map(|artist| artist.name.as_str()).collect();
        assert_eq!(names, ["Pixies", "Hole"]);
        assert_eq!(
            connector.top_tracks(&host, query).await,
            Outcome::Found(vec![RelatedTrack {
                title: "Lithium".to_owned(),
                artist: "Nirvana".to_owned(),
                musicbrainz_recording_id: None,
            }])
        );
        let urls: Vec<String> = host
            .take_requests()
            .into_iter()
            .map(|request| request.url)
            .collect();
        assert_eq!(
            urls,
            [
                format!("{API}/track/isrc:GBAYE9200070"),
                format!("{API}/artist/415/related?limit=50"),
                format!("{API}/artist/415/top?limit=50"),
            ]
        );
    }

    #[tokio::test]
    async fn an_ambiguous_artist_or_an_empty_list_has_nothing_related() {
        let namesakes = [
            artist("Nirvana", 99, &photo("a")),
            artist("Nirvana", 10, &photo("b")),
        ];
        let host = ScriptedHost::new(vec![search(&namesakes)]);
        let connector = DeezerConnector::new();
        let outcome = connector.similar_artists(&host, nirvana(&[])).await;
        assert_eq!(outcome, Outcome::NotFound);

        let host = ScriptedHost::new(vec![search(&namesakes[..1]), search(&[])]);
        let outcome = connector.top_tracks(&host, nirvana(&[])).await;
        assert_eq!(outcome, Outcome::NotFound);
    }
}
