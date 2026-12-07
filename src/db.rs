//! SQLite access. Plain runtime queries (`sqlx::query_as`) with bound
//! parameters: no `DATABASE_URL` needed at compile time, which keeps the
//! Docker build simple. Migrations in `migrations/` are embedded into the
//! binary by `sqlx::migrate!` and run on startup.

use std::{path::Path, time::Duration};

use anyhow::Result;
use sqlx::{
    AssertSqlSafe, FromRow, SqlitePool,
    sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions},
};

use crate::text::{self, Labels};

/// A stored sound, as read back from the DB.
#[derive(Debug, Clone, FromRow)]
pub struct Sound {
    pub id: i64,
    pub title: String,
    pub tags: String,
    pub voice_file_id: String,
    pub voice_unique_id: String,
    pub source_unique_id: String,
    pub original_path: String,
    pub original_bytes: i64,
    pub duration_secs: f64,
    pub added_by: i64,
    pub created_at: String,
}

/// What we need to insert a new sound. `search_text` is derived, not passed.
#[derive(Debug, Clone)]
pub struct NewSound {
    pub labels: Labels,
    pub voice_file_id: String,
    pub voice_unique_id: String,
    pub source_unique_id: String,
    pub original_path: String,
    pub original_bytes: i64,
    pub duration_secs: f64,
    pub added_by: i64,
}

/// Open (or create) the DB file and run migrations.
pub async fn connect(path: &Path) -> Result<SqlitePool> {
    let opts = SqliteConnectOptions::new()
        .filename(path)
        .create_if_missing(true)
        // WAL lets readers (inline search) run while a writer inserts.
        .journal_mode(SqliteJournalMode::Wal)
        .busy_timeout(Duration::from_secs(5));
    let pool = SqlitePoolOptions::new()
        .max_connections(4)
        .connect_with(opts)
        .await?;
    sqlx::migrate!().run(&pool).await?;
    Ok(pool)
}

/// Fresh in-memory DB for tests. One connection: each in-memory
/// connection would otherwise be its own separate empty database.
#[cfg(test)]
pub async fn connect_memory() -> Result<SqlitePool> {
    use std::str::FromStr;
    let opts = SqliteConnectOptions::from_str("sqlite::memory:")?;
    let pool = SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(opts)
        .await?;
    sqlx::migrate!().run(&pool).await?;
    Ok(pool)
}

pub async fn insert(pool: &SqlitePool, s: &NewSound) -> Result<i64> {
    let id = sqlx::query(
        "INSERT INTO sounds (title, tags, search_text, voice_file_id, voice_unique_id,
                             source_unique_id, original_path, original_bytes, duration_secs, added_by)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(&s.labels.title)
    .bind(s.labels.tags.join(" "))
    .bind(text::search_text(&s.labels.title, &s.labels.tags))
    .bind(&s.voice_file_id)
    .bind(&s.voice_unique_id)
    .bind(&s.source_unique_id)
    .bind(&s.original_path)
    .bind(s.original_bytes)
    .bind(s.duration_secs)
    .bind(s.added_by)
    .execute(pool)
    .await?
    .last_insert_rowid();
    Ok(id)
}

pub async fn get(pool: &SqlitePool, id: i64) -> Result<Option<Sound>> {
    Ok(sqlx::query_as("SELECT * FROM sounds WHERE id = ?")
        .bind(id)
        .fetch_optional(pool)
        .await?)
}

/// Exact-duplicate lookup: matches what the user sent, or the voice we made from it.
pub async fn find_by_unique_id(pool: &SqlitePool, unique_id: &str) -> Result<Option<Sound>> {
    Ok(sqlx::query_as(
        "SELECT * FROM sounds WHERE source_unique_id = ?1 OR voice_unique_id = ?1 LIMIT 1",
    )
    .bind(unique_id)
    .fetch_optional(pool)
    .await?)
}

/// Every word of the query must appear in the title or tags (accent/case-insensitive).
/// An empty query returns the newest sounds.
pub async fn search(pool: &SqlitePool, query: &str, limit: i64, offset: i64) -> Result<Vec<Sound>> {
    let words: Vec<String> = text::normalize(query)
        .split_whitespace()
        .map(|w| format!("%{}%", escape_like(w.trim_start_matches('#'))))
        .collect();

    // Build "WHERE search_text LIKE ? AND search_text LIKE ? ..." with one `?` per word.
    // Only placeholders go into the SQL string; the words themselves are bound values,
    // so this is still injection-safe. `AssertSqlSafe` tells sqlx we checked that.
    let mut sql = String::from("SELECT * FROM sounds");
    for (i, _) in words.iter().enumerate() {
        sql.push_str(if i == 0 { " WHERE " } else { " AND " });
        sql.push_str(r"search_text LIKE ? ESCAPE '\'");
    }
    sql.push_str(" ORDER BY id DESC LIMIT ? OFFSET ?");

    let mut q = sqlx::query_as::<_, Sound>(AssertSqlSafe(sql));
    for w in words {
        q = q.bind(w);
    }
    Ok(q.bind(limit).bind(offset).fetch_all(pool).await?)
}

/// A user's own sounds, newest first (for /mine).
pub async fn list_by_user(pool: &SqlitePool, user: i64, limit: i64) -> Result<Vec<Sound>> {
    Ok(
        sqlx::query_as("SELECT * FROM sounds WHERE added_by = ? ORDER BY id DESC LIMIT ?")
            .bind(user)
            .bind(limit)
            .fetch_all(pool)
            .await?,
    )
}

pub async fn rename(pool: &SqlitePool, id: i64, labels: &Labels) -> Result<bool> {
    let done = sqlx::query("UPDATE sounds SET title = ?, tags = ?, search_text = ? WHERE id = ?")
        .bind(&labels.title)
        .bind(labels.tags.join(" "))
        .bind(text::search_text(&labels.title, &labels.tags))
        .bind(id)
        .execute(pool)
        .await?;
    Ok(done.rows_affected() == 1)
}

/// Delete and return the row, so the caller can remove the original file too.
pub async fn delete(pool: &SqlitePool, id: i64) -> Result<Option<Sound>> {
    Ok(
        sqlx::query_as("DELETE FROM sounds WHERE id = ? RETURNING *")
            .bind(id)
            .fetch_optional(pool)
            .await?,
    )
}

/// Bytes used by stored originals, according to the DB.
pub async fn total_bytes(pool: &SqlitePool) -> Result<u64> {
    let (sum,): (i64,) = sqlx::query_as("SELECT COALESCE(SUM(original_bytes), 0) FROM sounds")
        .fetch_one(pool)
        .await?;
    Ok(sum as u64)
}

/// Escape LIKE wildcards so a query for "100%" doesn't match everything.
fn escape_like(s: &str) -> String {
    s.replace('\\', r"\\")
        .replace('%', r"\%")
        .replace('_', r"\_")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::text::parse_labels;

    fn sample(caption: &str, uid: &str) -> NewSound {
        NewSound {
            labels: parse_labels(caption).unwrap(),
            voice_file_id: format!("voice-{uid}"),
            voice_unique_id: format!("vu-{uid}"),
            source_unique_id: uid.to_string(),
            original_path: format!("originals/{uid}.mka"),
            original_bytes: 1000,
            duration_secs: 3.5,
            added_by: 42,
        }
    }

    #[tokio::test]
    async fn insert_get_and_total() {
        let pool = connect_memory().await.unwrap();
        let id = insert(&pool, &sample("bruh #meme", "u1")).await.unwrap();
        insert(&pool, &sample("wow", "u2")).await.unwrap();

        let s = get(&pool, id).await.unwrap().unwrap();
        assert_eq!(s.title, "bruh");
        assert_eq!(s.tags, "meme");
        assert_eq!(total_bytes(&pool).await.unwrap(), 2000);
    }

    #[tokio::test]
    async fn duplicate_source_is_rejected_and_findable() {
        let pool = connect_memory().await.unwrap();
        insert(&pool, &sample("a", "same")).await.unwrap();
        assert!(insert(&pool, &sample("b", "same")).await.is_err());
        assert!(find_by_unique_id(&pool, "same").await.unwrap().is_some());
        assert!(find_by_unique_id(&pool, "vu-same").await.unwrap().is_some());
        assert!(find_by_unique_id(&pool, "other").await.unwrap().is_none());
    }

    #[tokio::test]
    async fn search_matches_title_tags_accents_all_words() {
        let pool = connect_memory().await.unwrap();
        insert(&pool, &sample("Canción triste #sad", "u1"))
            .await
            .unwrap();
        insert(&pool, &sample("happy song #fun", "u2"))
            .await
            .unwrap();

        let titles = |v: Vec<Sound>| v.into_iter().map(|s| s.title).collect::<Vec<_>>();
        assert_eq!(
            titles(search(&pool, "CANCION", 50, 0).await.unwrap()),
            ["Canción triste"]
        );
        assert_eq!(
            titles(search(&pool, "#sad", 50, 0).await.unwrap()),
            ["Canción triste"]
        );
        assert_eq!(
            titles(search(&pool, "song fun", 50, 0).await.unwrap()),
            ["happy song"]
        );
        assert!(search(&pool, "song sad", 50, 0).await.unwrap().is_empty());
        // Empty query: newest first.
        assert_eq!(
            titles(search(&pool, "  ", 50, 0).await.unwrap()),
            ["happy song", "Canción triste"]
        );
    }

    #[tokio::test]
    async fn search_paginates() {
        let pool = connect_memory().await.unwrap();
        for i in 0..5 {
            insert(&pool, &sample(&format!("s{i}"), &format!("u{i}")))
                .await
                .unwrap();
        }
        assert_eq!(search(&pool, "", 2, 0).await.unwrap().len(), 2);
        assert_eq!(search(&pool, "", 2, 4).await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn like_wildcards_are_literal() {
        let pool = connect_memory().await.unwrap();
        insert(&pool, &sample("100% real", "u1")).await.unwrap();
        insert(&pool, &sample("plain", "u2")).await.unwrap();
        assert_eq!(search(&pool, "%", 50, 0).await.unwrap().len(), 1);
        assert_eq!(search(&pool, "_", 50, 0).await.unwrap().len(), 0);
    }

    #[tokio::test]
    async fn lists_only_own_sounds() {
        let pool = connect_memory().await.unwrap();
        insert(&pool, &sample("mine", "u1")).await.unwrap();
        let mut other = sample("theirs", "u2");
        other.added_by = 99;
        insert(&pool, &other).await.unwrap();
        let mine = list_by_user(&pool, 42, 50).await.unwrap();
        assert_eq!(mine.len(), 1);
        assert_eq!(mine[0].title, "mine");
    }

    #[tokio::test]
    async fn rename_and_delete() {
        let pool = connect_memory().await.unwrap();
        let id = insert(&pool, &sample("old", "u1")).await.unwrap();
        assert!(
            rename(&pool, id, &parse_labels("new name #x").unwrap())
                .await
                .unwrap()
        );
        assert_eq!(search(&pool, "new x", 50, 0).await.unwrap().len(), 1);
        assert!(search(&pool, "old", 50, 0).await.unwrap().is_empty());

        let gone = delete(&pool, id).await.unwrap().unwrap();
        assert_eq!(gone.original_path, "originals/u1.mka");
        assert!(get(&pool, id).await.unwrap().is_none());
        assert!(delete(&pool, id).await.unwrap().is_none());
    }
}
