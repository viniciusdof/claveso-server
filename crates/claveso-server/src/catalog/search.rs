use sqlx_otel::QueryAnnotateExt as _;

use crate::db::Tx;

const MAX_TERMS: usize = 10;

/// Turns free text into an FTS5 query where every word is a quoted prefix, so input syntax never leaks.
pub fn match_expression(query: &str) -> Option<String> {
    let terms: Vec<String> = query
        .split_whitespace()
        .map(|word| word.replace('"', ""))
        .filter(|word| word.chars().any(char::is_alphanumeric))
        .take(MAX_TERMS)
        .map(|word| format!("\"{word}\"*"))
        .collect();
    (!terms.is_empty()).then(|| terms.join(" "))
}

pub async fn index_artist(tx: &mut Tx, id: i64, name: &str) -> Result<(), sqlx::Error> {
    sqlx::query!("DELETE FROM artists_fts WHERE rowid = ?", id)
        .with_operation("DELETE", "artists_fts")
        .execute(&mut *tx)
        .await?;
    sqlx::query!(
        "INSERT INTO artists_fts (rowid, name) VALUES (?, ?)",
        id,
        name
    )
    .with_operation("INSERT", "artists_fts")
    .execute(&mut *tx)
    .await?;
    Ok(())
}

pub async fn index_album(tx: &mut Tx, id: i64) -> Result<(), sqlx::Error> {
    sqlx::query!("DELETE FROM albums_fts WHERE rowid = ?", id)
        .with_operation("DELETE", "albums_fts")
        .execute(&mut *tx)
        .await?;
    sqlx::query!(
        "INSERT INTO albums_fts (rowid, title, artists)
         SELECT al.id, al.title,
                COALESCE((SELECT group_concat(ar.name, ' ') FROM album_artists aa
                          JOIN artists ar ON ar.id = aa.artist_id
                          WHERE aa.album_id = al.id), '')
         FROM albums al WHERE al.id = ?",
        id
    )
    .with_operation("INSERT", "albums_fts")
    .execute(&mut *tx)
    .await?;
    Ok(())
}

pub async fn index_track(tx: &mut Tx, id: i64) -> Result<(), sqlx::Error> {
    sqlx::query!("DELETE FROM tracks_fts WHERE rowid = ?", id)
        .with_operation("DELETE", "tracks_fts")
        .execute(&mut *tx)
        .await?;
    sqlx::query!(
        "INSERT INTO tracks_fts (rowid, title, artists, album)
         SELECT t.id, t.title,
                COALESCE((SELECT group_concat(ar.name, ' ') FROM track_artists ta
                          JOIN artists ar ON ar.id = ta.artist_id
                          WHERE ta.track_id = t.id AND ta.role IN ('artist', 'composer')), ''),
                COALESCE(al.title, '')
         FROM tracks t
         LEFT JOIN albums al ON al.id = t.album_id
         WHERE t.id = ?",
        id
    )
    .with_operation("INSERT", "tracks_fts")
    .execute(&mut *tx)
    .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_word_becomes_a_quoted_prefix() {
        assert_eq!(
            match_expression("  Radio  head ").as_deref(),
            Some(r#""Radio"* "head"*"#)
        );
        assert_eq!(
            match_expression(r#"AC/DC "back OR NEAR(x"#).as_deref(),
            Some(r#""AC/DC"* "back"* "OR"* "NEAR(x"*"#)
        );
    }

    #[test]
    fn rejects_queries_without_words_and_caps_terms() {
        assert_eq!(match_expression(""), None);
        assert_eq!(match_expression(r#" - "" * "#), None);
        let long = "a ".repeat(50);
        assert_eq!(
            match_expression(&long).map(|q| q.matches('*').count()),
            Some(MAX_TERMS)
        );
    }
}
