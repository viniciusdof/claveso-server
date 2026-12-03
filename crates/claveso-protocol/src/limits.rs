//! Limits the server enforces on requests.

/// Page size when a list request gives none.
pub const DEFAULT_PAGE_LIMIT: i64 = 50;

/// Largest page size a list request may ask for.
pub const MAX_PAGE_LIMIT: i64 = 500;

/// Results per kind when a search gives no limit.
pub const DEFAULT_SEARCH_LIMIT: i64 = 20;

/// Largest number of results per kind a search may ask for.
pub const MAX_SEARCH_LIMIT: i64 = 100;

/// Longest search query, in characters.
pub const MAX_SEARCH_QUERY_CHARS: usize = 200;

/// Cover sizes, in pixels of the longest side, the server renders.
pub const COVER_SIZES: [u32; 2] = [256, 512];

/// Most playbacks one history request may carry.
pub const MAX_HISTORY_BATCH: usize = 500;

/// Longest device name, in characters.
pub const MAX_DEVICE_NAME_CHARS: usize = 100;

/// Longest username, in characters.
pub const MAX_USERNAME_CHARS: usize = 100;

/// Most tracks a Connect queue may hold.
pub const MAX_QUEUE_LEN: usize = 10_000;

/// Most entries a playlist may hold.
pub const MAX_PLAYLIST_LEN: usize = 10_000;

/// Longest playlist name, in characters.
pub const MAX_PLAYLIST_NAME_CHARS: usize = 100;

/// Loudest Connect volume; 0 is silent.
pub const MAX_VOLUME: u8 = 100;
