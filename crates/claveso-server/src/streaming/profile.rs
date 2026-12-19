use claveso_protocol::TranscodeProfile;
use serde::{Deserialize, Serialize};
use thiserror::Error;

pub const MIN_PROFILE_BITRATE_KBPS: u32 = 32;
pub const MAX_PROFILE_BITRATE_KBPS: u32 = 512;
pub const MAX_PROFILE_ID_CHARS: usize = 32;
pub const MAX_PROFILES: usize = 16;
pub const MIN_REQUEST_BITRATE_KBPS: u32 = 1;
pub const MAX_REQUEST_BITRATE_KBPS: u32 = 1000;
pub const MAX_ACCEPT_TOKENS: usize = 16;
const MAX_ACCEPT_TOKEN_CHARS: usize = 16;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Codec {
    Opus,
    Aac,
    Mp3,
}

impl Codec {
    pub const ALL: [Self; 3] = [Self::Opus, Self::Aac, Self::Mp3];

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Opus => "opus",
            Self::Aac => "aac",
            Self::Mp3 => "mp3",
        }
    }

    #[must_use]
    pub fn parse(value: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|codec| codec.as_str() == value.trim().to_ascii_lowercase())
    }

    #[must_use]
    pub const fn container(self) -> &'static str {
        match self {
            Self::Opus => "ogg",
            Self::Aac => "adts",
            Self::Mp3 => "mp3",
        }
    }

    #[must_use]
    pub const fn content_type(self) -> &'static str {
        match self {
            Self::Opus => "audio/ogg; codecs=opus",
            Self::Aac => "audio/aac",
            Self::Mp3 => "audio/mpeg",
        }
    }

    const fn ffmpeg_format(self) -> &'static str {
        match self {
            Self::Opus => "ogg",
            Self::Aac => "adts",
            Self::Mp3 => "mp3",
        }
    }

    const fn encoder(self) -> &'static str {
        match self {
            Self::Opus => "libopus",
            Self::Aac => "aac",
            Self::Mp3 => "libmp3lame",
        }
    }
}

impl std::fmt::Display for Codec {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Profile {
    pub id: String,
    pub codec: Codec,
    pub bitrate_kbps: u32,
}

impl Profile {
    #[must_use]
    pub fn new(id: impl Into<String>, codec: Codec, bitrate_kbps: u32) -> Self {
        Self {
            id: id.into(),
            codec,
            bitrate_kbps,
        }
    }

    #[must_use]
    pub fn defaults() -> Vec<Self> {
        vec![
            Self::new("opus-128", Codec::Opus, 128),
            Self::new("aac-256", Codec::Aac, 256),
        ]
    }

    #[must_use]
    pub fn container(&self) -> &'static str {
        self.codec.container()
    }

    #[must_use]
    pub fn content_type(&self) -> &'static str {
        self.codec.content_type()
    }

    #[must_use]
    pub fn cache_tag(&self) -> String {
        format!("{}-{}-{}", self.id, self.codec.as_str(), self.bitrate_kbps)
    }

    #[must_use]
    pub fn encoder_args(&self) -> Vec<String> {
        vec![
            "-c:a".to_owned(),
            self.codec.encoder().to_owned(),
            "-b:a".to_owned(),
            format!("{}k", self.bitrate_kbps),
            "-f".to_owned(),
            self.codec.ffmpeg_format().to_owned(),
        ]
    }

    #[must_use]
    pub fn dto(&self) -> TranscodeProfile {
        TranscodeProfile {
            id: self.id.clone(),
            codec: self.codec.as_str().to_owned(),
            container: self.container().to_owned(),
            bitrate_kbps: self.bitrate_kbps,
        }
    }
}

pub fn validate_profiles(profiles: &[Profile]) -> Result<(), String> {
    if profiles.is_empty() {
        return Err("keep at least one transcode profile".to_owned());
    }
    if profiles.len() > MAX_PROFILES {
        return Err(format!("at most {MAX_PROFILES} profiles"));
    }
    let mut seen = std::collections::HashSet::new();
    for profile in profiles {
        if !valid_id(&profile.id) {
            return Err(format!(
                "profile id {:?} must be 1 to {MAX_PROFILE_ID_CHARS} lowercase letters, digits or hyphens",
                profile.id
            ));
        }
        if !(MIN_PROFILE_BITRATE_KBPS..=MAX_PROFILE_BITRATE_KBPS).contains(&profile.bitrate_kbps) {
            return Err(format!(
                "bitrate must be {MIN_PROFILE_BITRATE_KBPS} to {MAX_PROFILE_BITRATE_KBPS} kbps"
            ));
        }
        if !seen.insert(profile.id.as_str()) {
            return Err(format!("duplicate profile id {:?}", profile.id));
        }
    }
    Ok(())
}

fn valid_id(id: &str) -> bool {
    let mut chars = id.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    (first.is_ascii_lowercase() || first.is_ascii_digit())
        && id.len() <= MAX_PROFILE_ID_CHARS
        && chars.all(|character| {
            character.is_ascii_lowercase() || character.is_ascii_digit() || character == '-'
        })
}

#[must_use]
pub fn source_container(format: &str) -> &str {
    match format {
        "opus" | "vorbis" | "speex" => "ogg",
        "mp4" => "m4a",
        "aac" => "adts",
        other => other,
    }
}

fn normalized_token(token: &str) -> Option<String> {
    let token = token.trim().to_ascii_lowercase();
    if token.is_empty() || token.len() > MAX_ACCEPT_TOKEN_CHARS {
        return None;
    }
    if token == "*" {
        return Some(token);
    }
    if !token
        .chars()
        .all(|character| character.is_ascii_alphanumeric() || matches!(character, '-' | '_'))
    {
        return None;
    }
    Some(match token.as_str() {
        "mp4" => "m4a".to_owned(),
        "oga" => "ogg".to_owned(),
        "aac" => "adts".to_owned(),
        _ => token,
    })
}

pub fn parse_accept(value: &str) -> Result<Vec<String>, String> {
    let mut tokens = Vec::new();
    for token in value.split(',') {
        let token = normalized_token(token).ok_or_else(|| "invalid container token".to_owned())?;
        if !tokens.contains(&token) {
            tokens.push(token);
        }
        if tokens.len() > MAX_ACCEPT_TOKENS {
            return Err(format!("at most {MAX_ACCEPT_TOKENS} accepted containers"));
        }
    }
    if tokens.is_empty() {
        return Err("must list at least one container".to_owned());
    }
    Ok(tokens)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceInfo<'a> {
    pub container: &'a str,
    pub bitrate_kbps: Option<u32>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PlaybackRequest {
    pub max_bitrate_kbps: Option<u32>,
    pub accept: Option<Vec<String>>,
    pub start_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Decision {
    Direct,
    Transcode(Profile),
}

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum NegotiationError {
    #[error("no compatible playback format is available")]
    NoCompatibleFormat,
}

pub fn choose(
    source: &SourceInfo<'_>,
    profiles: &[Profile],
    request: &PlaybackRequest,
) -> Result<Decision, NegotiationError> {
    let accepted = |container: &str| {
        let Some(list) = &request.accept else {
            return Some(0_usize);
        };
        if list.is_empty() || list.iter().any(|token| token == "*") {
            return Some(0);
        }
        list.iter().position(|token| token == container)
    };
    let fits = |bitrate: Option<u32>| {
        request
            .max_bitrate_kbps
            .is_none_or(|max| bitrate.is_some_and(|bitrate| bitrate <= max))
    };
    let direct = accepted(source.container).is_some() && fits(source.bitrate_kbps);
    if request.start_ms == 0 && direct {
        return Ok(Decision::Direct);
    }
    let mut choices: Vec<(u32, usize, &Profile)> = profiles
        .iter()
        .filter_map(|profile| {
            let order = accepted(profile.container())?;
            if request
                .max_bitrate_kbps
                .is_some_and(|max| profile.bitrate_kbps > max)
            {
                return None;
            }
            Some((profile.bitrate_kbps, order, profile))
        })
        .collect();
    choices.sort_by(|left, right| {
        right
            .0
            .cmp(&left.0)
            .then_with(|| left.1.cmp(&right.1))
            .then_with(|| left.2.id.cmp(&right.2.id))
    });
    choices
        .first()
        .map(|(_, _, profile)| Decision::Transcode((*profile).clone()))
        .ok_or(NegotiationError::NoCompatibleFormat)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn profiles() -> Vec<Profile> {
        vec![
            Profile::new("opus-128", Codec::Opus, 128),
            Profile::new("aac-256", Codec::Aac, 256),
            Profile::new("mp3-192", Codec::Mp3, 192),
            Profile::new("opus-64", Codec::Opus, 64),
        ]
    }

    fn source(container: &'static str, bitrate: Option<u32>) -> SourceInfo<'static> {
        SourceInfo {
            container,
            bitrate_kbps: bitrate,
        }
    }

    #[test]
    fn defaults_and_validation_are_sane() {
        let defaults = Profile::defaults();
        validate_profiles(&defaults).unwrap();
        assert_eq!(defaults[0].id, "opus-128");
        assert_eq!(defaults[1].container(), "adts");
        for bad in [
            vec![],
            vec![Profile::new("Bad", Codec::Opus, 128)],
            vec![Profile::new("ok", Codec::Opus, 0)],
            vec![
                Profile::new("same", Codec::Opus, 128),
                Profile::new("same", Codec::Aac, 128),
            ],
            vec![Profile::new("-bad", Codec::Opus, 128)],
        ] {
            assert!(validate_profiles(&bad).is_err(), "{bad:?}");
        }
        let mut too_many: Vec<Profile> = (0..=MAX_PROFILES)
            .map(|index| Profile::new(format!("p{index}"), Codec::Opus, 64))
            .collect();
        assert!(validate_profiles(&too_many).is_err());
        too_many.truncate(MAX_PROFILES);
        validate_profiles(&too_many).unwrap();
    }

    #[test]
    fn source_formats_map_to_containers_and_accept_tokens_normalize() {
        assert_eq!(source_container("flac"), "flac");
        assert_eq!(source_container("opus"), "ogg");
        assert_eq!(source_container("vorbis"), "ogg");
        assert_eq!(source_container("mp4"), "m4a");
        assert_eq!(source_container("aac"), "adts");
        assert_eq!(source_container("weird"), "weird");
        assert_eq!(
            parse_accept(" OGG, mp4, aac,ogg ").unwrap(),
            ["ogg", "m4a", "adts"]
        );
        assert_eq!(parse_accept("*").unwrap(), ["*"]);
        assert!(parse_accept("").is_err());
        assert!(parse_accept("ogg,,mp3").is_err());
        assert!(parse_accept("audio/ogg").is_err());
    }

    #[test]
    fn direct_wins_when_the_source_is_accepted_and_fits() {
        let request = PlaybackRequest {
            max_bitrate_kbps: Some(192),
            accept: Some(vec!["flac".to_owned(), "ogg".to_owned()]),
            start_ms: 0,
        };
        assert_eq!(
            choose(&source("flac", Some(900)), &profiles(), &request),
            Ok(Decision::Transcode(Profile::new(
                "opus-128",
                Codec::Opus,
                128
            )))
        );
        let request = PlaybackRequest {
            max_bitrate_kbps: Some(1000),
            accept: Some(vec!["flac".to_owned()]),
            start_ms: 0,
        };
        assert_eq!(
            choose(&source("flac", Some(900)), &profiles(), &request),
            Ok(Decision::Direct)
        );
        assert_eq!(
            choose(
                &source("flac", None),
                &profiles(),
                &PlaybackRequest::default()
            ),
            Ok(Decision::Direct)
        );
    }

    #[test]
    fn negotiation_picks_the_highest_quality_profile_within_the_cap() {
        let request = PlaybackRequest {
            max_bitrate_kbps: Some(200),
            accept: Some(vec!["adts".to_owned(), "mp3".to_owned()]),
            start_ms: 0,
        };
        assert_eq!(
            choose(&source("flac", Some(900)), &profiles(), &request),
            Ok(Decision::Transcode(Profile::new(
                "mp3-192",
                Codec::Mp3,
                192
            )))
        );
        let request = PlaybackRequest {
            max_bitrate_kbps: Some(200),
            accept: Some(vec!["mp3".to_owned(), "adts".to_owned()]),
            start_ms: 0,
        };
        assert_eq!(
            choose(&source("flac", Some(900)), &profiles(), &request),
            Ok(Decision::Transcode(Profile::new(
                "mp3-192",
                Codec::Mp3,
                192
            )))
        );
        let request = PlaybackRequest {
            accept: Some(vec!["mp3".to_owned()]),
            ..PlaybackRequest::default()
        };
        assert_eq!(
            choose(&source("flac", Some(900)), &profiles(), &request),
            Ok(Decision::Transcode(Profile::new(
                "mp3-192",
                Codec::Mp3,
                192
            )))
        );
    }

    #[test]
    fn request_accept_order_breaks_bitrate_ties_and_unknown_bitrate_needs_a_profile() {
        let ties = vec![
            Profile::new("a", Codec::Aac, 128),
            Profile::new("b", Codec::Mp3, 128),
        ];
        let request = PlaybackRequest {
            accept: Some(vec!["mp3".to_owned(), "adts".to_owned()]),
            ..PlaybackRequest::default()
        };
        assert_eq!(
            choose(&source("flac", Some(900)), &ties, &request),
            Ok(Decision::Transcode(Profile::new("b", Codec::Mp3, 128)))
        );
        let request = PlaybackRequest {
            max_bitrate_kbps: Some(200),
            accept: Some(vec!["flac".to_owned()]),
            start_ms: 0,
        };
        assert_eq!(
            choose(&source("flac", None), &profiles(), &request),
            Err(NegotiationError::NoCompatibleFormat)
        );
    }

    #[test]
    fn seeking_needs_a_transcode_and_no_match_is_an_error() {
        let request = PlaybackRequest {
            accept: Some(vec!["flac".to_owned()]),
            start_ms: 5_000,
            max_bitrate_kbps: None,
        };
        assert_eq!(
            choose(&source("flac", Some(900)), &profiles(), &request),
            Err(NegotiationError::NoCompatibleFormat)
        );
        let request = PlaybackRequest {
            accept: Some(vec!["ogg".to_owned()]),
            start_ms: 5_000,
            max_bitrate_kbps: None,
        };
        assert_eq!(
            choose(&source("flac", Some(900)), &profiles(), &request),
            Ok(Decision::Transcode(Profile::new(
                "opus-128",
                Codec::Opus,
                128
            )))
        );
        let request = PlaybackRequest {
            accept: Some(vec!["mp3".to_owned()]),
            start_ms: 0,
            max_bitrate_kbps: Some(16),
        };
        assert_eq!(
            choose(&source("flac", Some(900)), &profiles(), &request),
            Err(NegotiationError::NoCompatibleFormat)
        );
    }

    #[test]
    fn wildcard_and_absent_accept_allow_any_container() {
        for request in [
            PlaybackRequest::default(),
            PlaybackRequest {
                accept: Some(vec!["*".to_owned()]),
                ..PlaybackRequest::default()
            },
        ] {
            assert_eq!(
                choose(&source("flac", Some(900)), &profiles(), &request),
                Ok(Decision::Direct)
            );
            let seek = PlaybackRequest {
                start_ms: 1,
                ..request
            };
            assert_eq!(
                choose(&source("flac", Some(900)), &profiles(), &seek),
                Ok(Decision::Transcode(Profile::new(
                    "aac-256",
                    Codec::Aac,
                    256
                )))
            );
        }
    }
}
