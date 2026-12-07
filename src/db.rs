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

/// A stored sound, as read back from the DB: the full row. Some columns are
/// only read by tests or upcoming features (fingerprints, re-uploads) so far.
#[allow(dead_code)]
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

pub async fn insert<'e>(db: impl sqlx::SqliteExecutor<'e>, s: &NewSound) -> Result<i64> {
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
    .execute(db)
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

const MAX_QUERY_CHARS: usize = 256;

/// Every word of the query must appear in the title or tags (accent/case-insensitive).
/// An empty query returns the newest sounds.
pub async fn search(pool: &SqlitePool, query: &str, limit: i64, offset: i64) -> Result<Vec<Sound>> {
    // Telegram caps inline queries at 256 chars. Cutting here also keeps a huge
    // pasted word from hitting SQLite's "LIKE pattern too complex" error.
    let words: Vec<String> = text::normalize(&text::truncate_chars(query, MAX_QUERY_CHARS))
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

    fn titles(v: Vec<Sound>) -> Vec<String> {
        v.into_iter().map(|s| s.title).collect()
    }

    async fn seeded(captions: &[&str]) -> SqlitePool {
        let pool = connect_memory().await.unwrap();
        for (i, c) in captions.iter().enumerate() {
            insert(&pool, &sample(c, &format!("u{i}"))).await.unwrap();
        }
        pool
    }

    // ---- connect / migrations ----

    #[tokio::test]
    async fn memory_db_starts_empty_with_migrated_table() {
        let pool = connect_memory().await.unwrap();
        assert_eq!(total_bytes(&pool).await.unwrap(), 0);
        assert!(search(&pool, "", 10, 0).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn connect_creates_the_file_and_persists_data_across_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sounds.db");
        assert!(!path.exists());

        let pool = connect(&path).await.unwrap();
        assert!(path.exists(), "create_if_missing");
        let id = insert(&pool, &sample("persisted #yes", "u1"))
            .await
            .unwrap();
        pool.close().await;

        // Second open re-runs migrations: must be a no-op, not "table exists".
        let pool = connect(&path).await.unwrap();
        let s = get(&pool, id).await.unwrap().expect("row survived reopen");
        assert_eq!(s.title, "persisted");
        assert_eq!(search(&pool, "yes", 10, 0).await.unwrap().len(), 1);
        // And ids keep counting from where they were.
        let next = insert(&pool, &sample("second", "u2")).await.unwrap();
        assert!(next > id);
        pool.close().await;

        // A third time, for good measure.
        let pool = connect(&path).await.unwrap();
        assert_eq!(total_bytes(&pool).await.unwrap(), 2000);
    }

    #[tokio::test]
    async fn connect_fails_when_the_folder_does_not_exist() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("missing-folder").join("sounds.db");
        assert!(connect(&path).await.is_err());
    }

    #[tokio::test]
    async fn connect_fails_on_a_file_that_is_not_a_database() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sounds.db");
        std::fs::write(
            &path,
            b"this is definitely not sqlite, it is just long enough to look like a header",
        )
        .unwrap();
        assert!(connect(&path).await.is_err());
    }

    #[tokio::test]
    async fn connect_fails_when_the_path_is_a_directory() {
        let dir = tempfile::tempdir().unwrap();
        assert!(connect(dir.path()).await.is_err());
    }

    // ---- insert / get ----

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
    async fn insert_round_trips_every_field() {
        let pool = connect_memory().await.unwrap();
        let new = sample("Canción #sad", "u1");
        let id = insert(&pool, &new).await.unwrap();
        let s = get(&pool, id).await.unwrap().unwrap();
        assert_eq!(s.id, id);
        assert_eq!(s.title, "Canción");
        assert_eq!(s.voice_file_id, new.voice_file_id);
        assert_eq!(s.voice_unique_id, new.voice_unique_id);
        assert_eq!(s.source_unique_id, new.source_unique_id);
        assert_eq!(s.original_path, new.original_path);
        assert_eq!(s.original_bytes, 1000);
        assert_eq!(s.duration_secs, 3.5);
        assert_eq!(s.added_by, 42);
        assert!(!s.created_at.is_empty(), "created_at defaults to now");
    }

    #[tokio::test]
    async fn insert_without_tags_stores_empty_tags() {
        let pool = connect_memory().await.unwrap();
        let id = insert(&pool, &sample("plain", "u1")).await.unwrap();
        assert_eq!(get(&pool, id).await.unwrap().unwrap().tags, "");
    }

    #[tokio::test]
    async fn ids_are_increasing_and_never_reused() {
        let pool = connect_memory().await.unwrap();
        let a = insert(&pool, &sample("a", "u1")).await.unwrap();
        let b = insert(&pool, &sample("b", "u2")).await.unwrap();
        assert!(b > a);
        delete(&pool, b).await.unwrap();
        let c = insert(&pool, &sample("c", "u3")).await.unwrap();
        // A reused id would let an old "reply to rename" caption hit the wrong sound.
        assert!(c > b, "deleted id {b} was reused as {c}");
    }

    #[tokio::test]
    async fn insert_handles_unicode_and_extreme_numbers() {
        let pool = connect_memory().await.unwrap();
        let mut s = sample("日本語 🎉 #ñandú", "u1");
        s.original_bytes = i64::MAX / 2;
        s.duration_secs = 0.0;
        s.added_by = i64::MAX;
        let id = insert(&pool, &s).await.unwrap();
        let got = get(&pool, id).await.unwrap().unwrap();
        assert_eq!(got.title, "日本語 🎉");
        assert_eq!(got.tags, "ñandú");
        assert_eq!(got.added_by, i64::MAX);
        assert_eq!(total_bytes(&pool).await.unwrap(), (i64::MAX / 2) as u64);
    }

    #[tokio::test]
    async fn get_missing_ids_return_none() {
        let pool = seeded(&["a"]).await;
        assert!(get(&pool, 0).await.unwrap().is_none());
        assert!(get(&pool, -1).await.unwrap().is_none());
        assert!(get(&pool, 9999).await.unwrap().is_none());
        assert!(get(&pool, i64::MAX).await.unwrap().is_none());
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
    async fn failed_duplicate_insert_leaves_the_first_row_untouched() {
        let pool = connect_memory().await.unwrap();
        insert(&pool, &sample("first", "same")).await.unwrap();
        assert!(insert(&pool, &sample("second", "same")).await.is_err());
        assert_eq!(titles(search(&pool, "", 10, 0).await.unwrap()), ["first"]);
        assert_eq!(total_bytes(&pool).await.unwrap(), 1000);
    }

    #[tokio::test]
    async fn same_voice_unique_id_is_allowed_twice() {
        // Only the source id is unique; a converted voice may coincide.
        let pool = connect_memory().await.unwrap();
        let mut a = sample("a", "u1");
        let mut b = sample("b", "u2");
        a.voice_unique_id = "shared".into();
        b.voice_unique_id = "shared".into();
        insert(&pool, &a).await.unwrap();
        insert(&pool, &b).await.unwrap();
        assert!(find_by_unique_id(&pool, "shared").await.unwrap().is_some());
    }

    #[tokio::test]
    async fn find_by_unique_id_is_exact_and_case_sensitive() {
        let pool = seeded(&["a"]).await;
        assert!(find_by_unique_id(&pool, "u0").await.unwrap().is_some());
        assert!(find_by_unique_id(&pool, "U0").await.unwrap().is_none());
        assert!(find_by_unique_id(&pool, "u").await.unwrap().is_none());
        assert!(find_by_unique_id(&pool, "").await.unwrap().is_none());
        assert!(find_by_unique_id(&pool, "u0%").await.unwrap().is_none());
    }

    // ---- search ----

    #[tokio::test]
    async fn search_matches_title_tags_accents_all_words() {
        let pool = connect_memory().await.unwrap();
        insert(&pool, &sample("Canción triste #sad", "u1"))
            .await
            .unwrap();
        insert(&pool, &sample("happy song #fun", "u2"))
            .await
            .unwrap();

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
    async fn search_is_a_substring_match_and_order_independent() {
        let pool = seeded(&["big sad trombone #meme"]).await;
        assert_eq!(search(&pool, "ombo", 10, 0).await.unwrap().len(), 1);
        assert_eq!(search(&pool, "trombone big", 10, 0).await.unwrap().len(), 1);
        assert_eq!(search(&pool, "meme sad", 10, 0).await.unwrap().len(), 1);
        assert_eq!(
            search(&pool, "sad sad sad", 10, 0).await.unwrap().len(),
            1,
            "repeated words"
        );
        assert!(search(&pool, "trombones", 10, 0).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn search_ignores_extra_whitespace_in_the_query() {
        let pool = seeded(&["big sad trombone"]).await;
        assert_eq!(
            search(&pool, "  big \t\n  trombone  ", 10, 0)
                .await
                .unwrap()
                .len(),
            1
        );
    }

    #[tokio::test]
    async fn search_accents_work_in_both_directions_and_for_tags() {
        let pool = seeded(&["cancion triste #ñandú", "CANCIÓN alegre"]).await;
        assert_eq!(search(&pool, "canción", 10, 0).await.unwrap().len(), 2);
        assert_eq!(search(&pool, "cancion", 10, 0).await.unwrap().len(), 2);
        assert_eq!(search(&pool, "NANDU", 10, 0).await.unwrap().len(), 1);
        assert_eq!(search(&pool, "#ñandú", 10, 0).await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn search_finds_decomposed_accent_queries() {
        let pool = seeded(&["canción"]).await;
        assert_eq!(
            search(&pool, "cancio\u{301}n", 10, 0).await.unwrap().len(),
            1
        );
    }

    #[tokio::test]
    async fn search_matches_a_tag_even_when_the_query_has_no_hash() {
        let pool = seeded(&["something #special"]).await;
        assert_eq!(search(&pool, "special", 10, 0).await.unwrap().len(), 1);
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
    async fn pages_do_not_overlap_and_cover_everything_newest_first() {
        let pool = seeded(&["s0", "s1", "s2", "s3", "s4"]).await;
        let mut all = Vec::new();
        for page in 0..3 {
            all.extend(titles(search(&pool, "", 2, page * 2).await.unwrap()));
        }
        assert_eq!(all, ["s4", "s3", "s2", "s1", "s0"]);
    }

    #[tokio::test]
    async fn offset_at_or_past_the_end_is_empty_not_an_error() {
        let pool = seeded(&["a", "b", "c"]).await;
        assert!(search(&pool, "", 10, 3).await.unwrap().is_empty());
        assert!(search(&pool, "", 10, 4).await.unwrap().is_empty());
        assert!(search(&pool, "", 10, i64::MAX).await.unwrap().is_empty());
        assert!(
            search(&pool, "a", 10, 1).await.unwrap().is_empty(),
            "past the one match"
        );
    }

    #[tokio::test]
    async fn limit_zero_returns_nothing_and_huge_limit_returns_all() {
        let pool = seeded(&["a", "b", "c"]).await;
        assert!(search(&pool, "", 0, 0).await.unwrap().is_empty());
        assert_eq!(search(&pool, "", i64::MAX, 0).await.unwrap().len(), 3);
    }

    #[tokio::test]
    async fn search_on_an_empty_table_is_empty() {
        let pool = connect_memory().await.unwrap();
        assert!(search(&pool, "anything", 10, 0).await.unwrap().is_empty());
        assert!(search(&pool, "", 10, 0).await.unwrap().is_empty());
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
    async fn underscore_matches_only_a_real_underscore() {
        let pool = seeded(&["snake_case", "snakeXcase"]).await;
        assert_eq!(
            titles(search(&pool, "snake_case", 10, 0).await.unwrap()),
            ["snake_case"]
        );
        assert_eq!(
            titles(search(&pool, "e_c", 10, 0).await.unwrap()),
            ["snake_case"]
        );
    }

    #[tokio::test]
    async fn percent_in_the_middle_is_literal() {
        let pool = seeded(&["100% real", "100 real", "1002 real"]).await;
        assert_eq!(
            titles(search(&pool, "100%", 10, 0).await.unwrap()),
            ["100% real"]
        );
        assert_eq!(
            titles(search(&pool, "0%25", 10, 0).await.unwrap()),
            Vec::<String>::new()
        );
    }

    #[tokio::test]
    async fn backslash_is_literal_and_does_not_escape_the_next_wildcard() {
        let pool = seeded(&[r"back\slash", r"50\%", "plain", "50% off"]).await;
        let one = |q: &'static str| {
            let pool = pool.clone();
            async move { titles(search(&pool, q, 10, 0).await.unwrap()) }
        };
        assert_eq!(one(r"\").await, [r"50\%", r"back\slash"]);
        assert_eq!(one(r"k\s").await, [r"back\slash"]);
        // A trailing backslash must not swallow the closing '%' of the pattern.
        assert_eq!(one(r"back\").await, [r"back\slash"]);
        // "\%" is backslash followed by percent, not an escaped percent.
        assert_eq!(one(r"\%").await, [r"50\%"]);
        assert!(one(r"\_").await.is_empty());
    }

    #[tokio::test]
    async fn sql_injection_attempts_are_just_text() {
        let pool = seeded(&["safe"]).await;
        for q in [
            "'; DROP TABLE sounds; --",
            "\" OR 1=1 --",
            "safe' OR '1'='1",
            "%' OR '%'='",
        ] {
            assert!(search(&pool, q, 10, 0).await.unwrap().is_empty(), "{q}");
        }
        assert_eq!(
            total_bytes(&pool).await.unwrap(),
            1000,
            "table still intact"
        );
    }

    #[tokio::test]
    async fn whitespace_only_queries_of_every_kind_list_everything() {
        let pool = seeded(&["a", "b"]).await;
        for q in ["", " ", "\t", "\n\r\n", "\u{a0}", "\u{3000}"] {
            assert_eq!(search(&pool, q, 10, 0).await.unwrap().len(), 2, "{q:?}");
        }
    }

    #[tokio::test]
    async fn hash_only_queries_list_everything_like_an_empty_query() {
        let pool = seeded(&["a", "b #t"]).await;
        for q in ["#", "##", "# #", " #  ## "] {
            assert_eq!(search(&pool, q, 10, 0).await.unwrap().len(), 2, "{q:?}");
        }
    }

    #[tokio::test]
    async fn hash_prefix_is_ignored_but_a_hash_inside_a_word_is_kept() {
        let pool = seeded(&["c#sharp", "csharp"]).await;
        assert_eq!(
            titles(search(&pool, "c#sharp", 10, 0).await.unwrap()),
            ["c#sharp"]
        );
        assert_eq!(search(&pool, "##sharp", 10, 0).await.unwrap().len(), 2);
    }

    #[tokio::test]
    async fn punctuation_only_queries_match_literally() {
        let pool = seeded(&["what?!", "plain", "a.b"]).await;
        assert_eq!(
            titles(search(&pool, "?!", 10, 0).await.unwrap()),
            ["what?!"]
        );
        assert_eq!(titles(search(&pool, ".", 10, 0).await.unwrap()), ["a.b"]);
        assert!(search(&pool, "!!!", 10, 0).await.unwrap().is_empty());
        assert!(
            search(&pool, "*", 10, 0).await.unwrap().is_empty(),
            "no glob/regex meaning"
        );
        assert!(search(&pool, "[a-z]", 10, 0).await.unwrap().is_empty());
        assert!(search(&pool, "'", 10, 0).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn emoji_and_non_latin_queries() {
        let pool = seeded(&["fiesta 🎉", "日本語のテキスト", "Привет мир"]).await;
        assert_eq!(
            titles(search(&pool, "🎉", 10, 0).await.unwrap()),
            ["fiesta 🎉"]
        );
        assert_eq!(
            titles(search(&pool, "日本", 10, 0).await.unwrap()),
            ["日本語のテキスト"]
        );
        // Non-ASCII case folding comes from normalize (Rust's to_lowercase), not SQLite.
        assert_eq!(
            titles(search(&pool, "ПРИВЕТ", 10, 0).await.unwrap()),
            ["Привет мир"]
        );
        assert!(search(&pool, "🎊", 10, 0).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn nul_character_in_query_does_not_break_search() {
        let pool = seeded(&["a"]).await;
        // Result doesn't matter, only that it is handled as data and doesn't error.
        search(&pool, "a\0b", 10, 0).await.unwrap();
    }

    #[tokio::test]
    async fn very_long_queries_are_fine() {
        let pool = seeded(&["needle"]).await;
        // Used to fail with "LIKE or GLOB pattern too complex" past ~50k chars.
        let one_huge_word = "x".repeat(100_000);
        assert!(
            search(&pool, &one_huge_word, 10, 0)
                .await
                .unwrap()
                .is_empty()
        );
        // The part of a long query within the cap still works.
        let padded = format!("needle {}", " ".repeat(10_000));
        assert_eq!(search(&pool, &padded, 10, 0).await.unwrap().len(), 1);
        // Many words: one bound parameter each. Telegram caps inline queries
        // at 256 chars, so this is far beyond real input.
        let many = vec!["needle"; 500].join(" ");
        assert_eq!(search(&pool, &many, 10, 0).await.unwrap().len(), 1);
        let many_misses = format!("needle {}", vec!["zzz"; 500].join(" "));
        assert!(search(&pool, &many_misses, 10, 0).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn search_reflects_rename_and_delete_immediately() {
        let pool = seeded(&["old name #a"]).await;
        let id = search(&pool, "old", 10, 0).await.unwrap()[0].id;
        rename(&pool, id, &parse_labels("fresh").unwrap())
            .await
            .unwrap();
        assert!(
            search(&pool, "a", 10, 0).await.unwrap().is_empty(),
            "old tag is gone"
        );
        assert!(search(&pool, "old", 10, 0).await.unwrap().is_empty());
        assert_eq!(search(&pool, "fresh", 10, 0).await.unwrap().len(), 1);
        delete(&pool, id).await.unwrap();
        assert!(search(&pool, "fresh", 10, 0).await.unwrap().is_empty());
    }

    // ---- list_by_user ----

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
    async fn list_by_user_is_newest_first_and_respects_the_limit() {
        let pool = seeded(&["a", "b", "c", "d"]).await;
        assert_eq!(
            titles(list_by_user(&pool, 42, 50).await.unwrap()),
            ["d", "c", "b", "a"]
        );
        assert_eq!(
            titles(list_by_user(&pool, 42, 2).await.unwrap()),
            ["d", "c"]
        );
        assert!(list_by_user(&pool, 42, 0).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn list_by_user_with_no_sounds_or_unknown_user() {
        let pool = seeded(&["a"]).await;
        assert!(list_by_user(&pool, 1, 10).await.unwrap().is_empty());
        assert!(list_by_user(&pool, 0, 10).await.unwrap().is_empty());
        assert!(list_by_user(&pool, -42, 10).await.unwrap().is_empty());
        let empty = connect_memory().await.unwrap();
        assert!(list_by_user(&empty, 42, 10).await.unwrap().is_empty());
    }

    // ---- rename / delete / total_bytes ----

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

    #[tokio::test]
    async fn rename_missing_id_returns_false_and_changes_nothing() {
        let pool = seeded(&["keep"]).await;
        let labels = parse_labels("nope #x").unwrap();
        assert!(!rename(&pool, 999, &labels).await.unwrap());
        assert!(!rename(&pool, 0, &labels).await.unwrap());
        assert!(!rename(&pool, -1, &labels).await.unwrap());
        assert_eq!(titles(search(&pool, "", 10, 0).await.unwrap()), ["keep"]);
        let empty = connect_memory().await.unwrap();
        assert!(!rename(&empty, 1, &labels).await.unwrap());
    }

    #[tokio::test]
    async fn rename_only_touches_labels_and_only_that_row() {
        let pool = seeded(&["one #a", "two #b"]).await;
        let id = search(&pool, "one", 10, 0).await.unwrap()[0].id;
        let before = get(&pool, id).await.unwrap().unwrap();
        rename(&pool, id, &parse_labels("uno #c #d").unwrap())
            .await
            .unwrap();
        let after = get(&pool, id).await.unwrap().unwrap();
        assert_eq!((after.title.as_str(), after.tags.as_str()), ("uno", "c d"));
        assert_eq!(after.source_unique_id, before.source_unique_id);
        assert_eq!(after.original_path, before.original_path);
        assert_eq!(after.created_at, before.created_at);
        assert_eq!(titles(search(&pool, "two", 10, 0).await.unwrap()), ["two"]);
    }

    #[tokio::test]
    async fn rename_to_the_same_labels_still_reports_success() {
        let pool = seeded(&["same"]).await;
        let id = search(&pool, "", 1, 0).await.unwrap()[0].id;
        assert!(
            rename(&pool, id, &parse_labels("same").unwrap())
                .await
                .unwrap()
        );
    }

    #[tokio::test]
    async fn rename_can_drop_all_tags() {
        let pool = seeded(&["x #a #b"]).await;
        let id = search(&pool, "", 1, 0).await.unwrap()[0].id;
        rename(&pool, id, &parse_labels("x").unwrap())
            .await
            .unwrap();
        assert_eq!(get(&pool, id).await.unwrap().unwrap().tags, "");
        assert!(search(&pool, "a", 10, 0).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn delete_missing_id_returns_none_and_deletes_nothing() {
        let pool = seeded(&["a", "b"]).await;
        assert!(delete(&pool, 999).await.unwrap().is_none());
        assert!(delete(&pool, 0).await.unwrap().is_none());
        assert!(delete(&pool, -5).await.unwrap().is_none());
        assert_eq!(search(&pool, "", 10, 0).await.unwrap().len(), 2);
    }

    #[tokio::test]
    async fn delete_frees_the_source_id_for_reupload() {
        let pool = connect_memory().await.unwrap();
        let id = insert(&pool, &sample("a", "same")).await.unwrap();
        delete(&pool, id).await.unwrap();
        assert!(find_by_unique_id(&pool, "same").await.unwrap().is_none());
        insert(&pool, &sample("again", "same")).await.unwrap();
    }

    #[tokio::test]
    async fn total_bytes_on_an_empty_table_is_zero() {
        let pool = connect_memory().await.unwrap();
        assert_eq!(total_bytes(&pool).await.unwrap(), 0);
    }

    #[tokio::test]
    async fn total_bytes_tracks_inserts_and_deletes() {
        let pool = connect_memory().await.unwrap();
        let mut big = sample("big", "u1");
        big.original_bytes = 5_000_000_000; // larger than u32
        let a = insert(&pool, &big).await.unwrap();
        let b = insert(&pool, &sample("small", "u2")).await.unwrap();
        assert_eq!(total_bytes(&pool).await.unwrap(), 5_000_001_000);
        delete(&pool, a).await.unwrap();
        assert_eq!(total_bytes(&pool).await.unwrap(), 1000);
        delete(&pool, b).await.unwrap();
        assert_eq!(total_bytes(&pool).await.unwrap(), 0);
    }

    #[tokio::test]
    async fn total_bytes_counts_zero_byte_originals() {
        let pool = connect_memory().await.unwrap();
        let mut s = sample("empty", "u1");
        s.original_bytes = 0;
        insert(&pool, &s).await.unwrap();
        assert_eq!(total_bytes(&pool).await.unwrap(), 0);
    }

    // ---- escape_like ----

    #[test]
    fn escape_like_escapes_all_three_special_characters() {
        assert_eq!(escape_like("plain"), "plain");
        assert_eq!(escape_like(""), "");
        assert_eq!(escape_like("%"), r"\%");
        assert_eq!(escape_like("_"), r"\_");
        assert_eq!(escape_like(r"\"), r"\\");
        // The backslash must be escaped first, or the ones added for % would double up.
        assert_eq!(escape_like(r"\%"), r"\\\%");
        assert_eq!(escape_like("a%b_c"), r"a\%b\_c");
    }
}
