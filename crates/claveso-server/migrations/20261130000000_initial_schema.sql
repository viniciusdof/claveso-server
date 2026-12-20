CREATE TABLE users (
    id              INTEGER PRIMARY KEY,
    username        TEXT    NOT NULL COLLATE NOCASE UNIQUE,
    password_hash   TEXT    NOT NULL,
    is_admin        INTEGER NOT NULL DEFAULT 0 CHECK (is_admin IN (0, 1)),
    theme     TEXT,
    locale    TEXT,
    listen_min_track_ms INTEGER CHECK (listen_min_track_ms >= 0),
    listen_percent      INTEGER CHECK (listen_percent BETWEEN 1 AND 100),
    listen_max_ms       INTEGER CHECK (listen_max_ms >= 0),
    created_at      INTEGER NOT NULL,
    updated_at      INTEGER NOT NULL
) STRICT;

CREATE TABLE devices (
    id           INTEGER PRIMARY KEY,
    user_id      INTEGER NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    name         TEXT    NOT NULL,
    shared       INTEGER NOT NULL DEFAULT 0 CHECK (shared IN (0, 1)),
    token_hash   BLOB    NOT NULL UNIQUE CHECK (length(token_hash) = 32),
    created_at   INTEGER NOT NULL,
    last_seen_at INTEGER,
    revoked_at   INTEGER
) STRICT;

CREATE INDEX devices_user_id_idx ON devices (user_id);

CREATE TABLE web_sign_ins (
    id         INTEGER PRIMARY KEY,
    user_id    INTEGER NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    token_hash BLOB    NOT NULL UNIQUE CHECK (length(token_hash) = 32),
    created_at INTEGER NOT NULL,
    expires_at INTEGER NOT NULL
) STRICT;

CREATE INDEX web_sign_ins_user_id_idx ON web_sign_ins (user_id);
CREATE INDEX web_sign_ins_expires_at_idx ON web_sign_ins (expires_at);

CREATE TABLE libraries (
    id         INTEGER PRIMARY KEY,
    name       TEXT    NOT NULL COLLATE NOCASE UNIQUE,
    root_path  TEXT    NOT NULL UNIQUE,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL
) STRICT;

CREATE TABLE library_permissions (
    user_id    INTEGER NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    library_id INTEGER NOT NULL REFERENCES libraries (id) ON DELETE CASCADE,
    created_at INTEGER NOT NULL,
    PRIMARY KEY (user_id, library_id)
) STRICT, WITHOUT ROWID;

CREATE INDEX library_permissions_library_id_idx ON library_permissions (library_id);

CREATE TABLE artists (
    id             INTEGER PRIMARY KEY,
    name           TEXT    NOT NULL,
    sort_name      TEXT,
    musicbrainz_id TEXT    UNIQUE,
    match_key      TEXT    NOT NULL DEFAULT '',
    created_at     INTEGER NOT NULL,
    updated_at     INTEGER NOT NULL
) STRICT;

CREATE INDEX artists_name_idx ON artists (name COLLATE NOCASE);
CREATE INDEX artists_match_key_idx ON artists (match_key);
CREATE INDEX artists_sort_idx ON artists (COALESCE(sort_name, name) COLLATE NOCASE, id);

CREATE TABLE library_artists (
    library_id INTEGER NOT NULL REFERENCES libraries (id) ON DELETE CASCADE,
    artist_id  INTEGER NOT NULL REFERENCES artists (id) ON DELETE CASCADE,
    role       TEXT    NOT NULL CHECK (role IN (
        'artist', 'album_artist', 'composer', 'lyricist', 'conductor', 'arranger', 'producer',
        'engineer', 'mixer', 'dj_mixer', 'remixer', 'director', 'performer'
    )),
    PRIMARY KEY (library_id, artist_id, role)
) STRICT, WITHOUT ROWID;

CREATE TABLE scan_state (
    library_id       INTEGER PRIMARY KEY REFERENCES libraries (id) ON DELETE CASCADE,
    tags_fingerprint TEXT,
    last_scan        TEXT
) STRICT;

CREATE TABLE scan_folders (
    library_id     INTEGER NOT NULL REFERENCES libraries (id) ON DELETE CASCADE,
    relative_path  TEXT    NOT NULL,
    mtime_ns       INTEGER NOT NULL,
    deep_at        INTEGER NOT NULL,
    cover          TEXT,
    cover_rank     INTEGER,
    sidecars       TEXT    NOT NULL DEFAULT '[]' CHECK (json_valid(sidecars)),
    playlists      TEXT    NOT NULL DEFAULT '[]' CHECK (json_valid(playlists)),
    present_tracks INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (library_id, relative_path)
) STRICT, WITHOUT ROWID;

CREATE TABLE scan_seen (
    library_id INTEGER NOT NULL,
    track_id   INTEGER NOT NULL,
    restore    INTEGER NOT NULL DEFAULT 0 CHECK (restore IN (0, 1)),
    PRIMARY KEY (library_id, track_id)
) STRICT, WITHOUT ROWID;

CREATE INDEX library_artists_artist_id_idx ON library_artists (artist_id);

CREATE TABLE albums (
    id                           INTEGER PRIMARY KEY,
    library_id                   INTEGER NOT NULL REFERENCES libraries (id) ON DELETE CASCADE,
    title                        TEXT    NOT NULL,
    sort_title                   TEXT,
    release_date                 TEXT CHECK (
        release_date GLOB '[0-9][0-9][0-9][0-9]'
        OR release_date GLOB '[0-9][0-9][0-9][0-9]-[01][0-9]'
        OR release_date GLOB '[0-9][0-9][0-9][0-9]-[01][0-9]-[0-3][0-9]'
    ),
    is_compilation               INTEGER NOT NULL DEFAULT 0 CHECK (is_compilation IN (0, 1)),
    musicbrainz_release_id       TEXT,
    musicbrainz_release_group_id TEXT,
    cover_path                   TEXT,
    -- MusicBrainz release id, else album artists + title + release date + album folder.
    pid                          TEXT    NOT NULL,
    missing_at                   INTEGER,
    created_at                   INTEGER NOT NULL,
    updated_at                   INTEGER NOT NULL,
    UNIQUE (library_id, pid)
) STRICT;

CREATE INDEX albums_sort_idx ON albums (COALESCE(sort_title, title) COLLATE NOCASE, id);
CREATE INDEX albums_release_date_idx ON albums (release_date, id);
CREATE INDEX albums_created_idx ON albums (created_at, id);
CREATE INDEX albums_musicbrainz_release_id_idx ON albums (musicbrainz_release_id);

CREATE TABLE album_artists (
    album_id  INTEGER NOT NULL REFERENCES albums (id) ON DELETE CASCADE,
    artist_id INTEGER NOT NULL REFERENCES artists (id) ON DELETE CASCADE,
    position  INTEGER NOT NULL,
    PRIMARY KEY (album_id, artist_id)
) STRICT, WITHOUT ROWID;

CREATE INDEX album_artists_artist_id_idx ON album_artists (artist_id);

CREATE TABLE external_ids (
    entity_kind TEXT    NOT NULL CHECK (entity_kind IN ('artist', 'album')),
    entity_id   INTEGER NOT NULL,
    namespace   TEXT    NOT NULL,
    value       TEXT    NOT NULL,
    PRIMARY KEY (entity_kind, entity_id, namespace)
) STRICT, WITHOUT ROWID;

CREATE TABLE artist_info (
    artist_id  INTEGER PRIMARY KEY REFERENCES artists (id) ON DELETE CASCADE,
    bio        TEXT,
    url        TEXT,
    fetched_at INTEGER NOT NULL
) STRICT;

CREATE TABLE album_info (
    album_id    INTEGER PRIMARY KEY REFERENCES albums (id) ON DELETE CASCADE,
    description TEXT,
    url         TEXT,
    fetched_at  INTEGER NOT NULL
) STRICT;

CREATE TABLE album_artwork (
    album_id   INTEGER PRIMARY KEY REFERENCES albums (id) ON DELETE CASCADE,
    path       TEXT,
    fetched_at INTEGER NOT NULL
) STRICT;

CREATE TABLE artist_artwork (
    artist_id  INTEGER PRIMARY KEY REFERENCES artists (id) ON DELETE CASCADE,
    path       TEXT,
    fetched_at INTEGER NOT NULL
) STRICT;

CREATE TABLE tracks (
    id                       INTEGER PRIMARY KEY,
    library_id               INTEGER NOT NULL REFERENCES libraries (id) ON DELETE CASCADE,
    album_id                 INTEGER REFERENCES albums (id) ON DELETE SET NULL,
    relative_path            TEXT    NOT NULL,
    folder                   TEXT    NOT NULL DEFAULT '',
    title                    TEXT    NOT NULL,
    match_key                TEXT    NOT NULL DEFAULT '',
    artist_tag               TEXT,
    track_number             INTEGER,
    disc_number              INTEGER,
    track_total              INTEGER CHECK (track_total > 0),
    disc_total               INTEGER CHECK (disc_total > 0),
    disc_subtitle            TEXT,
    duration_ms              INTEGER NOT NULL CHECK (duration_ms >= 0),
    format                   TEXT    NOT NULL,
    bitrate_kbps             INTEGER,
    sample_rate_hz           INTEGER,
    bit_depth                INTEGER,
    channels                 INTEGER,
    file_size_bytes          INTEGER NOT NULL CHECK (file_size_bytes >= 0),
    file_modified_at         INTEGER NOT NULL,
    isrc                     TEXT,
    musicbrainz_recording_id TEXT,
    musicbrainz_track_id     TEXT,
    has_cover                INTEGER NOT NULL DEFAULT 0 CHECK (has_cover IN (0, 1)),
    has_embedded_lyrics      INTEGER NOT NULL DEFAULT 0 CHECK (has_embedded_lyrics IN (0, 1)),
    -- A sidecar `.lrc` file, else the audio file itself when its tags hold lyrics.
    lyrics_path              TEXT,
    pid                      TEXT    NOT NULL,
    -- This file's album tags; album rows aggregate them over all present tracks.
    album_title              TEXT,
    album_sort_title         TEXT,
    album_artist_ids         TEXT    NOT NULL DEFAULT '[]' CHECK (json_valid(album_artist_ids)),
    release_date             TEXT CHECK (
                                 release_date GLOB '[0-9][0-9][0-9][0-9]'
                                 OR release_date GLOB '[0-9][0-9][0-9][0-9]-[01][0-9]'
                                 OR release_date GLOB '[0-9][0-9][0-9][0-9]-[01][0-9]-[0-3][0-9]'
                             ),
    is_compilation           INTEGER NOT NULL DEFAULT 0 CHECK (is_compilation IN (0, 1)),
    musicbrainz_release_group_id TEXT,
    tag_track_gain_db        REAL,
    tag_track_peak           REAL CHECK (tag_track_peak >= 0),
    tag_album_gain_db        REAL,
    tag_album_peak           REAL CHECK (tag_album_peak >= 0),
    -- Kept on removal, so offline mounts and moves keep history.
    missing_at               INTEGER,
    created_at               INTEGER NOT NULL,
    updated_at               INTEGER NOT NULL,
    UNIQUE (library_id, relative_path)
) STRICT;

CREATE TABLE artist_related (
    artist_id    INTEGER NOT NULL REFERENCES artists (id) ON DELETE CASCADE,
    kind         TEXT    NOT NULL CHECK (kind IN ('similar_artists', 'top_tracks')),
    connector_id TEXT    NOT NULL,
    items        TEXT    NOT NULL CHECK (json_valid(items)),
    fetched_at   INTEGER NOT NULL,
    PRIMARY KEY (artist_id, kind, connector_id)
) STRICT;

CREATE TABLE track_related (
    track_id     INTEGER NOT NULL REFERENCES tracks (id) ON DELETE CASCADE,
    connector_id TEXT    NOT NULL,
    items        TEXT    NOT NULL CHECK (json_valid(items)),
    fetched_at   INTEGER NOT NULL,
    PRIMARY KEY (track_id, connector_id)
) STRICT;

CREATE TABLE unreadable_files (
    library_id    INTEGER NOT NULL REFERENCES libraries (id) ON DELETE CASCADE,
    relative_path TEXT    NOT NULL,
    error         TEXT    NOT NULL,
    PRIMARY KEY (library_id, relative_path)
) STRICT, WITHOUT ROWID;

CREATE INDEX tracks_album_id_idx ON tracks (album_id);
CREATE INDEX tracks_created_idx ON tracks (created_at, id);
CREATE INDEX tracks_title_idx ON tracks (title COLLATE NOCASE, id);
CREATE INDEX tracks_match_key_idx ON tracks (match_key);
CREATE INDEX tracks_musicbrainz_recording_id_idx ON tracks (musicbrainz_recording_id)
    WHERE musicbrainz_recording_id IS NOT NULL;
CREATE INDEX tracks_missing_idx ON tracks (library_id, missing_at) WHERE missing_at IS NOT NULL;
CREATE INDEX tracks_folder_idx ON tracks (library_id, folder, missing_at);

CREATE TABLE track_artists (
    track_id   INTEGER NOT NULL REFERENCES tracks (id) ON DELETE CASCADE,
    artist_id  INTEGER NOT NULL REFERENCES artists (id) ON DELETE CASCADE,
    role       TEXT    NOT NULL CHECK (role IN (
        'artist', 'composer', 'lyricist', 'conductor', 'arranger', 'producer',
        'engineer', 'mixer', 'dj_mixer', 'remixer', 'director', 'performer'
    )),
    instrument TEXT    NOT NULL DEFAULT '',
    position   INTEGER NOT NULL,
    PRIMARY KEY (track_id, role, instrument, artist_id)
) STRICT, WITHOUT ROWID;

CREATE INDEX track_artists_artist_id_idx ON track_artists (artist_id);

-- Each file's artist sort tags; artists.sort_name is the most common value.
CREATE TABLE artist_sort_names (
    track_id  INTEGER NOT NULL REFERENCES tracks (id) ON DELETE CASCADE,
    artist_id INTEGER NOT NULL REFERENCES artists (id) ON DELETE CASCADE,
    sort_name TEXT    NOT NULL,
    PRIMARY KEY (track_id, artist_id)
) STRICT, WITHOUT ROWID;

CREATE INDEX artist_sort_names_artist_id_idx ON artist_sort_names (artist_id, sort_name);

-- Valid while the file keeps this size and mtime; energy is 10^(LUFS/10), so album loudness needs no log().
CREATE TABLE track_analysis (
    track_id         INTEGER PRIMARY KEY REFERENCES tracks (id) ON DELETE CASCADE,
    file_modified_at INTEGER NOT NULL,
    file_size_bytes  INTEGER NOT NULL,
    loudness_lufs    REAL,
    energy           REAL    CHECK (energy >= 0),
    true_peak        REAL    CHECK (true_peak >= 0),
    waveform         BLOB,
    error            TEXT,
    analyzed_at      INTEGER NOT NULL,
    next_attempt_at  INTEGER,
    CHECK ((error IS NULL) = (energy IS NOT NULL AND true_peak IS NOT NULL AND waveform IS NOT NULL))
) STRICT;

CREATE INDEX track_analysis_retry_idx ON track_analysis (next_attempt_at)
    WHERE next_attempt_at IS NOT NULL;

CREATE TABLE genres (
    id   INTEGER PRIMARY KEY,
    name TEXT    NOT NULL COLLATE NOCASE UNIQUE
) STRICT;

CREATE TABLE track_genres (
    track_id INTEGER NOT NULL REFERENCES tracks (id) ON DELETE CASCADE,
    genre_id INTEGER NOT NULL REFERENCES genres (id) ON DELETE CASCADE,
    PRIMARY KEY (track_id, genre_id)
) STRICT, WITHOUT ROWID;

CREATE INDEX track_genres_genre_id_idx ON track_genres (genre_id);

CREATE VIRTUAL TABLE artists_fts USING fts5 (
    name,
    tokenize = 'unicode61 remove_diacritics 2', prefix = '2 3'
);

CREATE VIRTUAL TABLE albums_fts USING fts5 (
    title, artists,
    tokenize = 'unicode61 remove_diacritics 2', prefix = '2 3'
);

CREATE VIRTUAL TABLE tracks_fts USING fts5 (
    title, artists, album,
    tokenize = 'unicode61 remove_diacritics 2', prefix = '2 3'
);

CREATE TRIGGER albums_fts_delete AFTER DELETE ON albums BEGIN
    DELETE FROM albums_fts WHERE rowid = old.id;
END;

CREATE TRIGGER tracks_fts_delete AFTER DELETE ON tracks BEGIN
    DELETE FROM tracks_fts WHERE rowid = old.id;
END;

CREATE TRIGGER artists_fts_delete AFTER DELETE ON artists BEGIN
    DELETE FROM artists_fts WHERE rowid = old.id;
END;

CREATE TRIGGER artists_external_ids_delete AFTER DELETE ON artists BEGIN
    DELETE FROM external_ids WHERE entity_kind = 'artist' AND entity_id = old.id;
END;

CREATE TRIGGER albums_external_ids_delete AFTER DELETE ON albums BEGIN
    DELETE FROM external_ids WHERE entity_kind = 'album' AND entity_id = old.id;
END;

CREATE TABLE playlists (
    id          INTEGER PRIMARY KEY,
    user_id     INTEGER REFERENCES users (id) ON DELETE CASCADE,
    library_id  INTEGER REFERENCES libraries (id) ON DELETE CASCADE,
    source_path TEXT,
    name        TEXT    NOT NULL,
    rules       TEXT    CHECK (rules IS NULL OR json_valid(rules)),
    revision    INTEGER NOT NULL DEFAULT 0,
    created_at  INTEGER NOT NULL,
    updated_at  INTEGER NOT NULL,
    CHECK ((user_id IS NOT NULL AND library_id IS NULL AND source_path IS NULL)
        OR (user_id IS NULL AND library_id IS NOT NULL AND source_path IS NOT NULL))
) STRICT;

CREATE INDEX playlists_user_id_idx ON playlists (user_id);
CREATE UNIQUE INDEX playlists_library_source_idx ON playlists (library_id, source_path)
    WHERE library_id IS NOT NULL;

CREATE TABLE playlist_tracks (
    playlist_id INTEGER NOT NULL REFERENCES playlists (id) ON DELETE CASCADE,
    position    INTEGER NOT NULL,
    track_id    INTEGER NOT NULL REFERENCES tracks (id) ON DELETE CASCADE,
    PRIMARY KEY (playlist_id, position)
) STRICT, WITHOUT ROWID;

CREATE INDEX playlist_tracks_track_id_idx ON playlist_tracks (track_id);

CREATE TABLE favorites (
    user_id    INTEGER NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    kind       TEXT    NOT NULL CHECK (kind IN ('track', 'album', 'artist')),
    target_id  INTEGER NOT NULL,
    created_at INTEGER NOT NULL,
    PRIMARY KEY (user_id, kind, target_id)
) STRICT, WITHOUT ROWID;

CREATE INDEX favorites_user_created_idx ON favorites (user_id, created_at);

CREATE TABLE history_entries (
    id          INTEGER PRIMARY KEY,
    client_id   BLOB    NOT NULL CHECK (length(client_id) = 16),
    user_id     INTEGER NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    track_id    INTEGER REFERENCES tracks (id) ON DELETE SET NULL,
    device_id   INTEGER REFERENCES devices (id) ON DELETE SET NULL,
    kind        TEXT    NOT NULL CHECK (kind IN ('play', 'skip')),
    started_at  INTEGER NOT NULL,
    listened_ms INTEGER NOT NULL CHECK (listened_ms >= 0),
    created_at  INTEGER NOT NULL,
    UNIQUE (user_id, client_id)
) STRICT;

CREATE INDEX history_entries_user_id_started_at_idx ON history_entries (user_id, started_at);
CREATE INDEX history_entries_user_track_idx ON history_entries (user_id, track_id, kind, started_at);
CREATE INDEX history_entries_track_id_idx ON history_entries (track_id);
CREATE INDEX history_entries_device_id_idx ON history_entries (device_id);
CREATE INDEX history_entries_started_at_idx ON history_entries (started_at);

CREATE TABLE settings (
    key        TEXT    PRIMARY KEY,
    value      TEXT    NOT NULL,
    updated_at INTEGER NOT NULL,
    updated_by INTEGER REFERENCES users (id) ON DELETE SET NULL
) STRICT;

CREATE TABLE settings_audit (
    id        INTEGER PRIMARY KEY,
    key       TEXT    NOT NULL,
    old_value TEXT,
    new_value TEXT,
    user_id   INTEGER REFERENCES users (id) ON DELETE SET NULL,
    at        INTEGER NOT NULL
) STRICT;

CREATE INDEX settings_audit_at_idx ON settings_audit (at);

CREATE TABLE connectors (
    id         TEXT    PRIMARY KEY,
    enabled    INTEGER NOT NULL DEFAULT 0 CHECK (enabled IN (0, 1)),
    config     TEXT    NOT NULL DEFAULT '{}' CHECK (json_valid(config)),
    secrets    BLOB,
    min_interval_ms INTEGER,
    updated_at INTEGER NOT NULL
) STRICT;

CREATE TABLE connector_order (
    capability   TEXT    NOT NULL,
    connector_id TEXT    NOT NULL REFERENCES connectors (id) ON DELETE CASCADE,
    position     INTEGER NOT NULL,
    PRIMARY KEY (capability, connector_id)
) STRICT, WITHOUT ROWID;

CREATE TABLE connector_accounts (
    user_id       INTEGER NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    connector_id  TEXT    NOT NULL REFERENCES connectors (id) ON DELETE CASCADE,
    external_name TEXT,
    credentials   BLOB    NOT NULL,
    settings      TEXT    NOT NULL DEFAULT '{}' CHECK (json_valid(settings)),
    send_listens  INTEGER NOT NULL DEFAULT 1 CHECK (send_listens IN (0, 1)),
    status        TEXT    NOT NULL CHECK (status IN ('linked', 'needs_relink', 'undecryptable')),
    linked_at     INTEGER NOT NULL,
    last_error    TEXT,
    PRIMARY KEY (user_id, connector_id)
) STRICT, WITHOUT ROWID;

CREATE TABLE listen_outbox (
    history_entry_id INTEGER NOT NULL REFERENCES history_entries (id) ON DELETE CASCADE,
    connector_id     TEXT    NOT NULL REFERENCES connectors (id) ON DELETE CASCADE,
    user_id          INTEGER NOT NULL,
    attempts         INTEGER NOT NULL DEFAULT 0 CHECK (attempts >= 0),
    next_attempt_at  INTEGER NOT NULL,
    last_error       TEXT,
    created_at       INTEGER NOT NULL,
    PRIMARY KEY (history_entry_id, connector_id),
    FOREIGN KEY (user_id, connector_id)
        REFERENCES connector_accounts (user_id, connector_id) ON DELETE CASCADE
) STRICT, WITHOUT ROWID;

CREATE INDEX listen_outbox_due_idx ON listen_outbox (connector_id, next_attempt_at);

CREATE TABLE remote_lyrics (
    track_id     INTEGER NOT NULL REFERENCES tracks (id) ON DELETE CASCADE,
    connector_id TEXT    NOT NULL,
    outcome      TEXT    NOT NULL CHECK (outcome IN ('found', 'not_found')),
    body         TEXT,
    fetched_at   INTEGER NOT NULL,
    saved_by     INTEGER REFERENCES users (id) ON DELETE SET NULL,
    PRIMARY KEY (track_id, connector_id)
) STRICT, WITHOUT ROWID;

CREATE TABLE generations (
    scope INTEGER PRIMARY KEY,
    value INTEGER NOT NULL
) STRICT;

INSERT INTO generations (scope, value) VALUES (0, 0);

CREATE TRIGGER tracks_generation_insert AFTER INSERT ON tracks BEGIN
    UPDATE generations SET value = value + 1 WHERE scope = 0;
END;

CREATE TRIGGER tracks_generation_delete AFTER DELETE ON tracks BEGIN
    UPDATE generations SET value = value + 1 WHERE scope = 0;
END;

CREATE TRIGGER tracks_generation_update AFTER UPDATE OF
    library_id, album_id, title, artist_tag, track_number, disc_number, duration_ms, format,
    missing_at, created_at
ON tracks BEGIN
    UPDATE generations SET value = value + 1 WHERE scope = 0;
END;

CREATE TRIGGER albums_generation_update AFTER UPDATE OF title, sort_title, release_date ON albums BEGIN
    UPDATE generations SET value = value + 1 WHERE scope = 0;
END;

CREATE TRIGGER artists_generation_update AFTER UPDATE OF name ON artists BEGIN
    UPDATE generations SET value = value + 1 WHERE scope = 0;
END;

CREATE TRIGGER track_artists_generation_insert AFTER INSERT ON track_artists BEGIN
    UPDATE generations SET value = value + 1 WHERE scope = 0;
END;

CREATE TRIGGER track_artists_generation_delete AFTER DELETE ON track_artists BEGIN
    UPDATE generations SET value = value + 1 WHERE scope = 0;
END;

CREATE TRIGGER track_genres_generation_insert AFTER INSERT ON track_genres BEGIN
    UPDATE generations SET value = value + 1 WHERE scope = 0;
END;

CREATE TRIGGER track_genres_generation_delete AFTER DELETE ON track_genres BEGIN
    UPDATE generations SET value = value + 1 WHERE scope = 0;
END;

CREATE TRIGGER history_generation_insert AFTER INSERT ON history_entries BEGIN
    INSERT INTO generations (scope, value) VALUES (new.user_id, 1)
        ON CONFLICT (scope) DO UPDATE SET value = value + 1;
END;

CREATE TRIGGER history_generation_delete AFTER DELETE ON history_entries BEGIN
    INSERT INTO generations (scope, value) VALUES (old.user_id, 1)
        ON CONFLICT (scope) DO UPDATE SET value = value + 1;
END;

CREATE TRIGGER history_generation_update AFTER UPDATE OF track_id, kind, started_at
ON history_entries BEGIN
    INSERT INTO generations (scope, value) VALUES (new.user_id, 1)
        ON CONFLICT (scope) DO UPDATE SET value = value + 1;
END;

CREATE TRIGGER favorites_generation_insert AFTER INSERT ON favorites BEGIN
    INSERT INTO generations (scope, value) VALUES (new.user_id, 1)
        ON CONFLICT (scope) DO UPDATE SET value = value + 1;
END;

CREATE TRIGGER favorites_generation_delete AFTER DELETE ON favorites BEGIN
    INSERT INTO generations (scope, value) VALUES (old.user_id, 1)
        ON CONFLICT (scope) DO UPDATE SET value = value + 1;
END;

CREATE TRIGGER permissions_generation_insert AFTER INSERT ON library_permissions BEGIN
    INSERT INTO generations (scope, value) VALUES (new.user_id, 1)
        ON CONFLICT (scope) DO UPDATE SET value = value + 1;
END;

CREATE TRIGGER permissions_generation_delete AFTER DELETE ON library_permissions BEGIN
    INSERT INTO generations (scope, value) VALUES (old.user_id, 1)
        ON CONFLICT (scope) DO UPDATE SET value = value + 1;
END;

CREATE TRIGGER users_generation_delete AFTER DELETE ON users BEGIN
    DELETE FROM generations WHERE scope = old.id;
END;
