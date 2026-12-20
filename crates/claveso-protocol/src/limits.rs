//! Limits the server enforces on requests.

/// Page size when a list request gives none.
pub const DEFAULT_PAGE_LIMIT: i64 = 50;

/// Largest page size a list request may ask for.
pub const MAX_PAGE_LIMIT: i64 = 500;

/// Results per kind when a search gives no limit.
pub const DEFAULT_SEARCH_LIMIT: i64 = 20;

/// Largest number of results per kind a search may ask for.
pub const MAX_SEARCH_LIMIT: i64 = 100;

/// Matches per kind a search ranks, the most recently added first.
pub const MAX_SEARCH_CANDIDATES: i64 = 1000;

/// Longest search query, in characters.
pub const MAX_SEARCH_QUERY_CHARS: usize = 200;

/// Longest genre filter, in characters.
pub const MAX_GENRE_CHARS: usize = 200;

/// Cover sizes, in pixels of the longest side, the server renders.
pub const COVER_SIZES: [u32; 2] = [256, 512];

/// Most entries one history request may carry.
pub const MAX_HISTORY_BATCH: usize = 500;

/// Most track ids one batch lookup may ask for.
pub const MAX_TRACK_BATCH: usize = 500;

/// Longest device name, in characters.
pub const MAX_DEVICE_NAME_CHARS: usize = 100;

/// Longest username, in characters.
pub const MAX_USERNAME_CHARS: usize = 100;

/// Tracks picked by an autoplay request when no limit is given.
pub const DEFAULT_AUTOPLAY_LIMIT: u32 = 20;

/// Most tracks an autoplay request may ask for.
pub const MAX_AUTOPLAY_LIMIT: u32 = 50;

/// Most tracks a Connect queue may hold.
pub const MAX_QUEUE_LEN: usize = 10_000;

/// Most entries a playlist may hold.
pub const MAX_PLAYLIST_LEN: usize = 10_000;

/// Most operations one playlist edit may hold.
pub const MAX_PLAYLIST_OPS: usize = 1_000;

/// Longest playlist name, in characters.
pub const MAX_PLAYLIST_NAME_CHARS: usize = 100;

/// Largest M3U/M3U8 playlist file or import body, in bytes.
pub const MAX_M3U_BYTES: usize = 2 * 1024 * 1024;

/// Most rules, groups included, in one smart playlist.
pub const MAX_RULES: usize = 30;

/// Most sort keys in one smart playlist.
pub const MAX_SORT_KEYS: usize = 9;

/// Deepest nesting of smart playlist rules.
pub const MAX_RULE_DEPTH: usize = 8;

/// Longest text in a smart playlist condition, in characters.
pub const MAX_RULE_TEXT_CHARS: usize = 200;

/// Longest `in_last` window of a smart playlist condition, in days.
pub const MAX_RULE_DAYS: u32 = 36_500;

/// Peaks in a track waveform.
pub const WAVEFORM_PEAKS: usize = 1000;

/// Loudest Connect volume; 0 is silent.
pub const MAX_VOLUME: u8 = 100;
