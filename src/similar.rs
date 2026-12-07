//! "Does this new sound already exist?": storing fingerprints, searching them,
//! the table of sounds waiting for their owner's decision, and the backfill.
//!
//! Nothing here talks to Telegram (that is `offer.rs`), so all of it can be
//! tested with an in-memory database and reused by the profiling harness.
//!
//! **How the search works.** Every saved sound has its landmarks twice: as
//! one blob in `fingerprints` (the source of truth) and as one row per
//! landmark in `landmark_index`, ordered by hash. Checking a new clip looks up
//! only the clip's own hashes in the index, counts per saved sound how many
//! of them agree on one time offset, and compares the few sounds with enough
//! agreement for real ([`fingerprint::compare`] on their blobs). The old way,
//! comparing against every blob ([`find_similar_ids_scan`]), is kept as the
//! reference the tests and the profiling harness measure the index against.

use std::{collections::HashMap, path::Path, sync::Arc};

use anyhow::{Context, Result};
use sqlx::{Acquire, FromRow, Sqlite, SqlitePool};

use crate::{
    db::{self, Sound},
    fingerprint::{self, Landmark, Match},
    text::Labels,
};

/// Rows read per query while scanning, and per `spawn_blocking` hop.
const BATCH: i64 = 1000;
/// Most existing sounds shown next to a new one.
pub const MAX_SHOWN: usize = 3;
/// Sounds one user may have waiting for a decision at once.
pub const MAX_PENDING_PER_USER: i64 = 5;
/// A question nobody answers is dropped (and its audio deleted) after this.
pub const PENDING_TTL_SECS: i64 = 24 * 60 * 60;

// ---------- fingerprints in the database ----------

/// Save (or replace) a sound's fingerprint: the blob and its index rows, in
/// one transaction. Takes a pool or a connection; inside a transaction already
/// (a sound's own insert) it joins it, so both commit or neither does.
pub async fn store_fingerprint<'a, A: Acquire<'a, Database = Sqlite>>(
    db: A,
    sound_id: i64,
    fp: &[Landmark],
) -> Result<()> {
    let mut tx = db.begin().await?;
    sqlx::query(
        "INSERT OR REPLACE INTO fingerprints (sound_id, version, landmarks) VALUES (?, ?, ?)",
    )
    .bind(sound_id)
    .bind(fingerprint::VERSION as i64)
    .bind(fingerprint::to_blob(fp))
    .execute(&mut *tx)
    .await?;
    sqlx::query("DELETE FROM landmark_index WHERE sound_id = ?")
        .bind(sound_id)
        .execute(&mut *tx)
        .await?;
    // One statement for all rows: the landmarks go in as a JSON array of
    // integers (a landmark is below 2^54, so JSON keeps it exact) and SQLite
    // splits each into its hash (high 32 bits) and frame (low 32 bits).
    sqlx::query(
        "INSERT INTO landmark_index (hash, sound_id, frame)
         SELECT value >> 32, ?, value & 4294967295 FROM json_each(?)",
    )
    .bind(sound_id)
    .bind(json_ints(fp.iter().map(|&l| l as i64)))
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(())
}

/// `[1,2,3]`: numbers as the JSON text SQLite's `json_each` reads.
fn json_ints(values: impl Iterator<Item = i64>) -> String {
    let mut out = String::from("[");
    for (i, v) in values.enumerate() {
        if i > 0 {
            out.push(',');
        }
        out.push_str(&v.to_string());
    }
    out.push(']');
    out
}

/// A saved sound that resembles the new clip.
#[derive(Debug, Clone)]
pub struct Candidate {
    pub sound: Sound,
    pub score: Match,
}

/// Compare `fp` with one batch of stored blobs; the pure core of the scan.
/// Rows whose blob is damaged are skipped (logged), never fatal.
pub fn scan_batch(fp: &[Landmark], rows: &[(i64, Vec<u8>)]) -> Vec<(i64, Match)> {
    rows.iter()
        .filter_map(|(id, blob)| match fingerprint::from_blob(blob) {
            Ok(other) => {
                let m = fingerprint::compare(fp, &other);
                m.is_similar().then_some((*id, m))
            }
            Err(e) => {
                log::warn!("sound #{id} has a damaged fingerprint: {e}");
                None
            }
        })
        .collect()
}

/// Strongest first (most aligned landmarks, then newest), at most `n`.
pub fn best(mut hits: Vec<(i64, Match)>, n: usize) -> Vec<(i64, Match)> {
    hits.sort_by(|a, b| b.1.aligned.cmp(&a.1.aligned).then(b.0.cmp(&a.0)));
    hits.truncate(n);
    hits
}

/// The reference search: compare `fp` with every stored fingerprint, in
/// batches, on blocking threads. Slower than [`find_similar_ids`] (linear in
/// the library) but trivially correct; the tests check the index against it.
pub async fn find_similar_ids_scan(
    pool: &SqlitePool,
    fp: &[Landmark],
    n: usize,
) -> Result<Vec<(i64, Match)>> {
    if fp.is_empty() {
        return Ok(Vec::new());
    }
    let fp: Arc<[Landmark]> = fp.into();
    let (mut after, mut hits) = (0i64, Vec::new());
    loop {
        let rows: Vec<(i64, Vec<u8>)> = sqlx::query_as(
            "SELECT sound_id, landmarks FROM fingerprints
             WHERE sound_id > ? AND length(landmarks) > 0 ORDER BY sound_id LIMIT ?",
        )
        .bind(after)
        .bind(BATCH)
        .fetch_all(pool)
        .await?;
        let Some(last) = rows.last() else { break };
        after = last.0;
        let full = rows.len() as i64 == BATCH;
        let fp = fp.clone();
        hits.extend(
            tokio::task::spawn_blocking(move || scan_batch(&fp, &rows))
                .await
                .context("fingerprint scan failed")?,
        );
        if !full {
            break;
        }
    }
    Ok(best(hits, n))
}

/// Most candidates the index hands to the exact comparison. A new clip that
/// resembles hundreds of saved sounds (the same meme saved again and again)
/// still shows only the best few, so only the strongest candidates are checked.
const MAX_VERIFY: usize = 200;

/// Votes per saved sound: for every index row whose hash is in `fp`, the pair
/// (saved landmark, new landmark) votes for the time offset between them. A
/// sound's score is its biggest group of votes within the same ±1 frame slack
/// `compare` allows. It is an upper bound of `compare`'s `aligned` (which also
/// ignores hashes shared by too many pairs), so a sound that `compare` would
/// accept is never missed. Strongest first, only sounds with at least
/// `MIN_ALIGNED` votes. Pure: `rows` are `(hash, sound_id, frame)`.
pub fn candidates(fp: &[Landmark], rows: &[(i64, i64, i64)]) -> Vec<(i64, u32)> {
    let mut votes: Vec<(i64, i64)> = Vec::new();
    for &(hash, sound, frame) in rows {
        let first = fp.partition_point(|&l| l < (hash as u64) << 32);
        for &l in fp[first..]
            .iter()
            .take_while(|&&l| (l >> 32) as i64 == hash)
        {
            votes.push((sound, frame - (l as u32) as i64));
        }
    }
    votes.sort_unstable();
    let mut out: HashMap<i64, u32> = HashMap::new();
    let mut lo = 0;
    for hi in 0..votes.len() {
        // Same sound, offsets within the tolerance window of the newest vote.
        while votes[lo].0 != votes[hi].0
            || votes[hi].1 - votes[lo].1 > 2 * fingerprint::OFFSET_TOLERANCE
        {
            lo += 1;
        }
        let best = out.entry(votes[hi].0).or_insert(0);
        *best = (*best).max((hi - lo + 1) as u32);
    }
    let mut out: Vec<(i64, u32)> = out
        .into_iter()
        .filter(|&(_, n)| n >= fingerprint::MIN_ALIGNED)
        .collect();
    out.sort_by(|a, b| b.1.cmp(&a.1).then(b.0.cmp(&a.0)));
    out.truncate(MAX_VERIFY);
    out
}

/// Index rows one check may read per saved sound before giving up on the
/// index. The index is fast because each of a clip's hashes occurs in few
/// saved sounds. When they occur in hundreds (a library full of near-copies of
/// the same sounds) it returns more rows than a scan reads blobs: measured,
/// reading a row costs about 1 µs and scanning a sound about 6 µs, so past
/// ~2 rows per sound the scan wins. The check then falls back to the scan:
/// the same answer, and at worst about 1.5x the time of the scan alone.
const INDEX_ROWS_PER_SOUND: i64 = 2;
/// ...and never fewer than this, so a tiny library does not fall back on a
/// handful of rows.
const MIN_INDEX_ROWS: i64 = 1_000;

/// Ids and scores of the saved sounds that resemble `fp`, strongest first,
/// at most `n`. Looks up the clip's hashes in `landmark_index`, votes
/// ([`candidates`]), then runs the exact comparison on the few candidates.
/// Same answer as [`find_similar_ids_scan`] unless more than `MAX_VERIFY`
/// sounds qualify, in which case the strongest `MAX_VERIFY` are checked.
pub async fn find_similar_ids(
    pool: &SqlitePool,
    fp: &[Landmark],
    n: usize,
) -> Result<Vec<(i64, Match)>> {
    // The newest id stands in for the library size (ids only grow).
    let (newest,): (Option<i64>,) = sqlx::query_as("SELECT MAX(sound_id) FROM fingerprints")
        .fetch_one(pool)
        .await?;
    let max_rows = (newest.unwrap_or(0) * INDEX_ROWS_PER_SOUND).max(MIN_INDEX_ROWS);
    find_similar_ids_limited(pool, fp, n, max_rows as usize).await
}

/// [`find_similar_ids`] with the row limit as a parameter (so tests can reach
/// the fallback without 40,000 rows).
async fn find_similar_ids_limited(
    pool: &SqlitePool,
    fp: &[Landmark],
    n: usize,
    max_rows: usize,
) -> Result<Vec<(i64, Match)>> {
    if fp.is_empty() {
        return Ok(Vec::new());
    }
    let mut hashes: Vec<i64> = fp.iter().map(|&l| (l >> 32) as i64).collect();
    hashes.dedup(); // `fp` is sorted by hash, so equal hashes are adjacent
    let rows: Vec<(i64, i64, i64)> = sqlx::query_as(
        "SELECT hash, sound_id, frame FROM landmark_index
         WHERE hash IN (SELECT value FROM json_each(?)) LIMIT ?",
    )
    .bind(json_ints(hashes.into_iter()))
    .bind(max_rows as i64 + 1)
    .fetch_all(pool)
    .await?;
    if rows.len() > max_rows {
        return find_similar_ids_scan(pool, fp, n).await;
    }
    let fp: Arc<[Landmark]> = fp.into();
    let voting = fp.clone();
    let ids: Vec<i64> = tokio::task::spawn_blocking(move || candidates(&voting, &rows))
        .await
        .context("fingerprint vote failed")?
        .into_iter()
        .map(|(id, _)| id)
        .collect();
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let blobs: Vec<(i64, Vec<u8>)> = sqlx::query_as(
        "SELECT sound_id, landmarks FROM fingerprints
         WHERE sound_id IN (SELECT value FROM json_each(?))",
    )
    .bind(json_ints(ids.into_iter()))
    .fetch_all(pool)
    .await?;
    let hits = tokio::task::spawn_blocking(move || scan_batch(&fp, &blobs))
        .await
        .context("fingerprint comparison failed")?;
    Ok(best(hits, n))
}

/// Like [`find_similar_ids`], with the full sound rows (for showing them).
pub async fn find_similar(pool: &SqlitePool, fp: &[Landmark]) -> Result<Vec<Candidate>> {
    let mut out = Vec::new();
    for (id, score) in find_similar_ids(pool, fp, MAX_SHOWN).await? {
        // A sound deleted between the scan and now is simply not shown.
        if let Some(sound) = db::get(pool, id).await? {
            out.push(Candidate { sound, score });
        }
    }
    Ok(out)
}

// ---------- backfill ----------

/// What a backfill pass did.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Backfilled {
    /// Fingerprints computed and stored (including empty ones).
    pub done: usize,
    /// Original file missing: stored as empty so it is not retried.
    pub missing: usize,
    /// Could not be fingerprinted this time (retried on the next start).
    pub failed: usize,
}

/// Sounds without a fingerprint of the current version, after `after_id`.
async fn next_unfingerprinted(
    pool: &SqlitePool,
    after_id: i64,
    limit: i64,
) -> Result<Vec<(i64, String)>> {
    Ok(sqlx::query_as(
        "SELECT s.id, s.original_path FROM sounds s
         LEFT JOIN fingerprints f ON f.sound_id = s.id
         WHERE s.id > ? AND (f.sound_id IS NULL OR f.version != ?)
         ORDER BY s.id LIMIT ?",
    )
    .bind(after_id)
    .bind(fingerprint::VERSION as i64)
    .bind(limit)
    .fetch_all(pool)
    .await?)
}

/// Fingerprint every saved sound that lacks one (or has an outdated one),
/// oldest first. One sound at a time, and each waits for a permit from `gate`
/// first: pass the job queue's semaphore and the backfill never uses more than
/// one job's worth of CPU, and queued uploads go ahead of it.
///
/// A failure on one sound is logged and skipped, never fatal; it is retried
/// on the next start. (The scan moves forward by id, so a sound that keeps
/// failing cannot make this loop forever.)
pub async fn backfill(
    pool: &SqlitePool,
    data_dir: &Path,
    gate: &tokio::sync::Semaphore,
) -> Result<Backfilled> {
    let mut report = Backfilled::default();
    let mut after = 0;
    loop {
        let batch = next_unfingerprinted(pool, after, 50).await?;
        let Some(last) = batch.last() else { break };
        after = last.0;
        for (id, relative) in batch {
            let _permit = gate.acquire().await?;
            let path = data_dir.join(&relative);
            if !path.is_file() {
                log::warn!("sound #{id}: original {relative} is missing; no fingerprint");
                store_fingerprint(pool, id, &[]).await?;
                report.missing += 1;
                continue;
            }
            match fingerprint::fingerprint_file(&path).await {
                Ok(fp) => {
                    store_fingerprint(pool, id, &fp).await?;
                    report.done += 1;
                }
                Err(e) => {
                    log::warn!("sound #{id}: could not fingerprint {relative}: {e:#}");
                    report.failed += 1;
                }
            }
            if (report.done + report.missing + report.failed) % 100 == 0 {
                log::info!("fingerprint backfill: {report:?} so far");
            }
        }
    }
    Ok(report)
}

// ---------- sounds waiting for a decision ----------

/// A new sound that resembles a saved one, waiting for "Keep mine" / "Discard".
/// The full row; `id` and `created_at` are only read by tests so far.
#[allow(dead_code)]
#[derive(Debug, Clone, FromRow)]
pub struct Pending {
    pub id: i64,
    pub chat_id: i64,
    pub message_id: i64,
    pub added_by: i64,
    pub title: String,
    pub tags: String,
    pub voice_file_id: String,
    pub voice_unique_id: String,
    pub source_unique_id: String,
    pub original_bytes: i64,
    pub duration_secs: f64,
    pub landmarks: Vec<u8>,
    pub created_at: String,
}

impl Pending {
    pub fn labels(&self) -> Labels {
        Labels {
            title: self.title.clone(),
            tags: self.tags.split_whitespace().map(str::to_string).collect(),
        }
    }

    pub fn fingerprint(&self) -> Result<Vec<Landmark>> {
        fingerprint::from_blob(&self.landmarks)
    }
}

/// Where a waiting sound's audio is kept, relative to DATA_DIR. The name comes
/// from `source_unique_id`, which is URL-safe base64 or `yt-<id>-<ms>-<ms>`:
/// safe in a file name, like the names in `originals/`.
pub fn pending_path(source_unique_id: &str) -> String {
    format!("pending/{source_unique_id}.mka")
}

/// What to store when a sound starts waiting.
pub struct NewPending<'a> {
    pub chat_id: i64,
    pub message_id: i64,
    pub added_by: i64,
    pub labels: &'a Labels,
    pub voice_file_id: &'a str,
    pub voice_unique_id: &'a str,
    pub source_unique_id: &'a str,
    pub original_bytes: i64,
    pub duration_secs: f64,
    pub fingerprint: &'a [Landmark],
}

/// Start waiting. `None` means this exact file is already waiting
/// (`source_unique_id` is unique), so nothing was stored.
pub async fn hold(pool: &SqlitePool, p: &NewPending<'_>) -> Result<Option<i64>> {
    let done = sqlx::query(
        "INSERT INTO pending_sounds (chat_id, message_id, added_by, title, tags, voice_file_id,
                                     voice_unique_id, source_unique_id, original_bytes,
                                     duration_secs, landmarks)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(p.chat_id)
    .bind(p.message_id)
    .bind(p.added_by)
    .bind(&p.labels.title)
    .bind(p.labels.tags.join(" "))
    .bind(p.voice_file_id)
    .bind(p.voice_unique_id)
    .bind(p.source_unique_id)
    .bind(p.original_bytes)
    .bind(p.duration_secs)
    .bind(fingerprint::to_blob(p.fingerprint))
    .execute(pool)
    .await;
    match done {
        Ok(r) => Ok(Some(r.last_insert_rowid())),
        Err(e)
            if e.as_database_error()
                .is_some_and(|d| d.is_unique_violation()) =>
        {
            Ok(None)
        }
        Err(e) => Err(e.into()),
    }
}

/// Take a waiting sound to act on it. One statement, so it is atomic: two
/// taps at once, or "Keep" racing "Discard", give the row to exactly one
/// caller. Only the user who added it can take it: for anyone else, and for
/// a row that expired or was already answered, the result is `None`.
pub async fn claim(pool: &SqlitePool, id: i64, user: i64) -> Result<Option<Pending>> {
    Ok(
        sqlx::query_as("DELETE FROM pending_sounds WHERE id = ? AND added_by = ? RETURNING *")
            .bind(id)
            .bind(user)
            .fetch_optional(pool)
            .await?,
    )
}

pub async fn pending_count(pool: &SqlitePool, user: i64) -> Result<i64> {
    let (n,): (i64,) = sqlx::query_as("SELECT COUNT(*) FROM pending_sounds WHERE added_by = ?")
        .bind(user)
        .fetch_one(pool)
        .await?;
    Ok(n)
}

/// Is this exact file already waiting for its owner's answer?
pub async fn is_pending(pool: &SqlitePool, source_unique_id: &str) -> Result<bool> {
    let (n,): (i64,) =
        sqlx::query_as("SELECT COUNT(*) FROM pending_sounds WHERE source_unique_id = ?")
            .bind(source_unique_id)
            .fetch_one(pool)
            .await?;
    Ok(n > 0)
}

/// Disk used by waiting audio. Counted against the storage limit, so
/// questions nobody answers cannot quietly fill the NAS.
pub async fn pending_bytes(pool: &SqlitePool) -> Result<u64> {
    let (sum,): (i64,) =
        sqlx::query_as("SELECT COALESCE(SUM(original_bytes), 0) FROM pending_sounds")
            .fetch_one(pool)
            .await?;
    Ok(sum as u64)
}

/// Remove and return the rows older than `max_age_secs`.
pub async fn take_expired(pool: &SqlitePool, max_age_secs: i64) -> Result<Vec<Pending>> {
    Ok(sqlx::query_as(
        "DELETE FROM pending_sounds WHERE created_at < datetime('now', ?) RETURNING *",
    )
    .bind(format!("-{max_age_secs} seconds"))
    .fetch_all(pool)
    .await?)
}

/// `source_unique_id` of every waiting sound (to spot stray files in `pending/`).
pub async fn pending_ids(pool: &SqlitePool) -> Result<Vec<String>> {
    let rows: Vec<(String,)> = sqlx::query_as("SELECT source_unique_id FROM pending_sounds")
        .fetch_all(pool)
        .await?;
    Ok(rows.into_iter().map(|r| r.0).collect())
}

// ---------- button data and wording (pure) ----------

/// The two answers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Choice {
    Keep,
    Discard,
}

/// What a button carries back to us (Telegram allows up to 64 bytes).
pub fn callback_data(choice: Choice, pending_id: i64) -> String {
    let word = match choice {
        Choice::Keep => "keep",
        Choice::Discard => "drop",
    };
    format!("{word}:{pending_id}")
}

/// The inverse of [`callback_data`]. Strict: callback data comes from the
/// network, so anything but `keep:<digits>` or `drop:<digits>` is refused.
pub fn parse_callback(data: &str) -> Option<(Choice, i64)> {
    let (word, id) = data.split_once(':')?;
    let choice = match word {
        "keep" => Choice::Keep,
        "drop" => Choice::Discard,
        _ => return None,
    };
    if id.is_empty() || !id.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    Some((choice, id.parse().ok()?))
}

/// A friendly word for a score, instead of a percentage that would mislead
/// (a 40% share of landmarks can already be the same meme in another cut).
pub fn closeness(m: &Match) -> &'static str {
    if m.similarity >= 0.6 {
        "almost identical"
    } else if m.similarity >= 0.3 {
        "very similar"
    } else {
        "similar"
    }
}

/// Caption under an existing sound shown next to the new one. It avoids the
/// words "sound #N", which our "Saved" captions use: replying to a message
/// with those words renames that sound.
pub fn existing_caption(id: i64, title: &str, m: &Match) -> String {
    format!("Already saved: #{id} {title} ({})", closeness(m))
}

/// The question under the new sound. `matches` is (id, title) of what it resembles.
pub fn question_caption(matches: &[(i64, String)]) -> String {
    let which = match matches {
        [] => "a sound that is already saved".to_string(),
        [(id, title)] => format!("#{id} {title}"),
        many => format!(
            "{} ({} sounds above)",
            many.iter()
                .map(|(id, _)| format!("#{id}"))
                .collect::<Vec<_>>()
                .join(", "),
            many.len()
        ),
    };
    format!(
        "🔁 This one sounds a lot like {which}.\n\n\
         Do you still want to keep yours? A friendly reminder: one person runs this bot \
         with their own computer and storage, so please don't re-add sounds that already \
         exist. Thank you! 🙏"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::text::parse_labels;

    fn lm(hash: u32, frame: u32) -> Landmark {
        (hash as u64) << 32 | frame as u64
    }

    /// A made-up fingerprint: `n` landmarks, different for each `seed`.
    fn fake(seed: u32, n: u32) -> Vec<Landmark> {
        let mut fp: Vec<Landmark> = (0..n)
            .map(|i| lm(seed * 100_003 + i * 7919 % 4_000_000, i * 2))
            .collect();
        fp.sort_unstable();
        fp
    }

    async fn add_sound(pool: &SqlitePool, caption: &str, uid: &str, user: i64) -> i64 {
        db::insert(
            pool,
            &db::NewSound {
                labels: parse_labels(caption).unwrap(),
                voice_file_id: format!("voice-{uid}"),
                voice_unique_id: format!("vu-{uid}"),
                source_unique_id: uid.to_string(),
                original_path: format!("originals/{uid}.mka"),
                original_bytes: 1000,
                duration_secs: 2.0,
                added_by: user,
            },
        )
        .await
        .unwrap()
    }

    fn new_pending<'a>(
        labels: &'a Labels,
        uid: &'a str,
        user: i64,
        fp: &'a [Landmark],
    ) -> NewPending<'a> {
        NewPending {
            chat_id: user,
            message_id: 77,
            added_by: user,
            labels,
            voice_file_id: "vf",
            voice_unique_id: "vu",
            source_unique_id: uid,
            original_bytes: 500,
            duration_secs: 1.5,
            fingerprint: fp,
        }
    }

    // ---- fingerprints in the database ----

    #[tokio::test]
    async fn a_stored_fingerprint_is_found_by_a_copy_of_itself() {
        let pool = db::connect_memory().await.unwrap();
        let id = add_sound(&pool, "airhorn", "a", 1).await;
        store_fingerprint(&pool, id, &fake(1, 60)).await.unwrap();
        let other = add_sound(&pool, "other", "b", 1).await;
        store_fingerprint(&pool, other, &fake(2, 60)).await.unwrap();

        let found = find_similar(&pool, &fake(1, 60)).await.unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].sound.id, id);
        assert_eq!(found[0].score.similarity, 1.0);
    }

    #[tokio::test]
    async fn nothing_similar_means_an_empty_list() {
        let pool = db::connect_memory().await.unwrap();
        assert!(
            find_similar(&pool, &fake(1, 60)).await.unwrap().is_empty(),
            "empty library"
        );
        let id = add_sound(&pool, "x", "a", 1).await;
        store_fingerprint(&pool, id, &fake(5, 60)).await.unwrap();
        assert!(find_similar(&pool, &fake(6, 60)).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn an_empty_fingerprint_matches_nothing_and_is_never_matched() {
        let pool = db::connect_memory().await.unwrap();
        let id = add_sound(&pool, "silent", "a", 1).await;
        store_fingerprint(&pool, id, &[]).await.unwrap();
        let loud = add_sound(&pool, "loud", "b", 1).await;
        store_fingerprint(&pool, loud, &fake(3, 60)).await.unwrap();
        assert!(
            find_similar(&pool, &[]).await.unwrap().is_empty(),
            "nothing to look for"
        );
        let found = find_similar(&pool, &fake(3, 60)).await.unwrap();
        assert_eq!(
            found.iter().map(|c| c.sound.id).collect::<Vec<_>>(),
            vec![loud]
        );
    }

    #[tokio::test]
    async fn at_most_three_are_returned_strongest_first() {
        let pool = db::connect_memory().await.unwrap();
        let query = fake(9, 80);
        for (i, keep) in [80usize, 40, 60, 20, 30].into_iter().enumerate() {
            let id = add_sound(&pool, "s", &format!("u{i}"), 1).await;
            // Each saved sound shares the first `keep` landmarks with the query.
            let mut fp = query[..keep].to_vec();
            fp.extend(fake(100 + i as u32, 80 - keep as u32));
            fp.sort_unstable();
            store_fingerprint(&pool, id, &fp).await.unwrap();
        }
        let found = find_similar(&pool, &query).await.unwrap();
        assert_eq!(found.len(), MAX_SHOWN);
        let aligned: Vec<u32> = found.iter().map(|c| c.score.aligned).collect();
        assert!(aligned.windows(2).all(|w| w[0] >= w[1]), "{aligned:?}");
        assert_eq!(found[0].sound.id, 1, "the identical one first");
    }

    #[tokio::test]
    async fn more_sounds_than_one_batch_are_all_scanned() {
        let pool = db::connect_memory().await.unwrap();
        let n = BATCH as usize + 5;
        for i in 0..n {
            let id = add_sound(&pool, "s", &format!("u{i}"), 1).await;
            // Only the very last sound (in a second batch) is the match.
            let fp = if i == n - 1 {
                fake(7, 60)
            } else {
                fake(1000 + i as u32, 20)
            };
            store_fingerprint(&pool, id, &fp).await.unwrap();
        }
        let found = find_similar_ids_scan(&pool, &fake(7, 60), MAX_SHOWN)
            .await
            .unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].0, n as i64);
        let found = find_similar(&pool, &fake(7, 60)).await.unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].sound.id, n as i64);
    }

    #[tokio::test]
    async fn storing_twice_replaces_and_deleting_the_sound_removes_it() {
        let pool = db::connect_memory().await.unwrap();
        let id = add_sound(&pool, "x", "a", 1).await;
        store_fingerprint(&pool, id, &fake(1, 30)).await.unwrap();
        store_fingerprint(&pool, id, &fake(2, 30)).await.unwrap();
        let (n, version): (i64, i64) =
            sqlx::query_as("SELECT COUNT(*), MAX(version) FROM fingerprints")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!((n, version), (1, fingerprint::VERSION as i64));
        assert!(
            find_similar(&pool, &fake(1, 30)).await.unwrap().is_empty(),
            "replaced"
        );

        db::delete(&pool, id).await.unwrap();
        let (left,): (i64,) = sqlx::query_as("SELECT COUNT(*) FROM fingerprints")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(left, 0, "ON DELETE CASCADE removed it");
    }

    // ---- the inverted index ----

    /// The same landmarks `by` frames later.
    fn shifted(fp: &[Landmark], by: u32) -> Vec<Landmark> {
        fp.iter().map(|&l| l + by as u64).collect()
    }

    /// A deterministic pseudo-random fingerprint with hashes drawn from a small
    /// range, so different sounds really do share hashes (like real speech).
    fn crowded(seed: u64, n: usize, range: u32) -> Vec<Landmark> {
        let mut x = seed.wrapping_mul(0x9E3779B97F4A7C15) | 1;
        let mut fp: Vec<Landmark> = (0..n)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                lm((x % range as u64) as u32, ((x >> 32) % 400) as u32)
            })
            .collect();
        fp.sort_unstable();
        fp.dedup();
        fp
    }

    #[tokio::test]
    async fn the_index_finds_what_the_full_scan_finds() {
        let pool = db::connect_memory().await.unwrap();
        let mut library = Vec::new();
        for i in 0..60u64 {
            let id = add_sound(&pool, "s", &format!("u{i}"), 1).await;
            // Crowded hash space: unrelated sounds share many hashes by chance.
            let fp = crowded(i + 1, 150 + (i as usize % 5) * 40, 3000);
            store_fingerprint(&pool, id, &fp).await.unwrap();
            library.push(fp);
        }
        let queries: Vec<Vec<Landmark>> = vec![
            library[3].clone(),                                // an exact copy
            shifted(&library[10], 25),                         // 0.4 s of silence in front
            library[20][..library[20].len() / 2].to_vec(),     // half of one
            library[30].iter().step_by(2).copied().collect(),  // every other landmark
            crowded(999, 200, 3000),                           // unrelated
            crowded(1000, 12, 3000),                           // tiny
            [&library[40][..60], &library[41][..60]].concat(), // two halves of two sounds
        ];
        let mut found_any = 0;
        for (i, mut q) in queries.into_iter().enumerate() {
            q.sort_unstable();
            let by_index = find_similar_ids(&pool, &q, 100).await.unwrap();
            let by_scan = find_similar_ids_scan(&pool, &q, 100).await.unwrap();
            assert_eq!(by_index, by_scan, "query {i}");
            found_any += by_index.len();
        }
        assert!(
            found_any >= 4,
            "the test must actually find things: {found_any}"
        );
    }

    #[tokio::test]
    async fn too_many_index_rows_fall_back_to_the_scan_with_the_same_answer() {
        let pool = db::connect_memory().await.unwrap();
        // Ten near-copies of the same sound: each of the query's hashes is in all ten.
        let base = crowded(1, 120, 3000);
        for i in 0..10u32 {
            let id = add_sound(&pool, "s", &format!("u{i}"), 1).await;
            store_fingerprint(&pool, id, &shifted(&base, i))
                .await
                .unwrap();
        }
        let via_index = find_similar_ids_limited(&pool, &base, 5, 1_000_000)
            .await
            .unwrap();
        // 1 row is far below what the lookup returns, so this takes the fallback.
        let via_fallback = find_similar_ids_limited(&pool, &base, 5, 1).await.unwrap();
        let by_scan = find_similar_ids_scan(&pool, &base, 5).await.unwrap();
        assert_eq!(via_index.len(), 5);
        assert_eq!(via_fallback, by_scan);
        assert_eq!(via_index, by_scan);
    }

    #[test]
    fn votes_need_one_offset_and_enough_of_them() {
        let q: Vec<Landmark> = (0..20).map(|i| lm(1000 + i, i * 3)).collect();
        // Sound 7 has all 20 hashes, each 10 frames later in the sound.
        let rows = |sound: i64, delta: i64, count: usize| -> Vec<(i64, i64, i64)> {
            q[..count]
                .iter()
                .map(|&l| ((l >> 32) as i64, sound, (l as u32) as i64 + delta))
                .collect()
        };
        assert_eq!(candidates(&q, &rows(7, 10, 20)), vec![(7, 20)]);
        // Just under and at the minimum.
        assert!(candidates(&q, &rows(7, 10, 7)).is_empty());
        assert_eq!(candidates(&q, &rows(7, 10, 8)), vec![(7, 8)]);
        // Same hashes at scattered offsets agree on nothing.
        let scattered: Vec<_> = q
            .iter()
            .enumerate()
            .map(|(i, &l)| ((l >> 32) as i64, 7, (l as u32) as i64 + 10 * i as i64))
            .collect();
        assert!(candidates(&q, &scattered).is_empty());
        // Offsets one frame apart still count together; three apart do not.
        let mut jitter = rows(7, 10, 20);
        for (i, r) in jitter.iter_mut().enumerate() {
            r.2 += (i % 3) as i64 - 1; // -1, 0, +1
        }
        assert_eq!(candidates(&q, &jitter), vec![(7, 20)]);
        let mut apart = rows(7, 10, 20);
        for (i, r) in apart.iter_mut().enumerate() {
            r.2 += if i % 2 == 0 { 0 } else { 3 };
        }
        assert_eq!(candidates(&q, &apart), vec![(7, 10)]);
    }

    #[test]
    fn candidates_are_ranked_and_capped_and_empty_input_is_fine() {
        let q: Vec<Landmark> = (0..30).map(|i| lm(5 + i, i)).collect();
        assert!(candidates(&q, &[]).is_empty());
        assert!(
            candidates(&[], &[(5, 1, 0)]).is_empty(),
            "no query landmarks"
        );
        let mut rows = Vec::new();
        for sound in 1..=(MAX_VERIFY as i64 + 20) {
            // Sounds with ids above 20 get 10 votes, the first 20 get 30.
            let n = if sound <= 20 { 30 } else { 10 };
            rows.extend(
                q[..n]
                    .iter()
                    .map(|&l| ((l >> 32) as i64, sound, (l as u32) as i64)),
            );
        }
        let found = candidates(&q, &rows);
        assert_eq!(found.len(), MAX_VERIFY, "capped");
        assert!(
            found[..20].iter().all(|&(id, v)| id <= 20 && v == 30),
            "strongest first"
        );
        assert!(found.windows(2).all(|w| w[0].1 >= w[1].1));
    }

    #[test]
    fn a_hash_repeated_in_the_query_votes_for_each_of_its_frames() {
        // The same hash at frames 0 and 50 in the new clip; the saved sound has it at 10 and 60.
        let q: Vec<Landmark> = (0..8)
            .flat_map(|i| [lm(100 + i, 0), lm(100 + i, 50)])
            .collect();
        let rows: Vec<_> = (0..8)
            .flat_map(|i| [(100 + i, 1, 10), (100 + i, 1, 60)])
            .collect();
        // Offsets +10 (0->10, 50->60) get 16 votes; the crossed pairs (+60, -40) get 8 each.
        assert_eq!(candidates(&q, &rows), vec![(1, 16)]);
    }

    #[tokio::test]
    async fn the_index_rows_are_exactly_the_landmarks() {
        let pool = db::connect_memory().await.unwrap();
        let id = add_sound(&pool, "x", "a", 1).await;
        let fp = vec![lm(5, 0), lm(5, 9), lm(4_194_303, 7_000), lm(900, 3)];
        let mut sorted = fp.clone();
        sorted.sort_unstable();
        store_fingerprint(&pool, id, &sorted).await.unwrap();
        let rows: Vec<(i64, i64, i64)> =
            sqlx::query_as("SELECT hash, sound_id, frame FROM landmark_index ORDER BY hash, frame")
                .fetch_all(&pool)
                .await
                .unwrap();
        assert_eq!(
            rows,
            vec![(5, id, 0), (5, id, 9), (900, id, 3), (4_194_303, id, 7_000)]
        );
    }

    #[tokio::test]
    async fn replacing_or_deleting_a_sound_leaves_no_stale_index_rows() {
        let pool = db::connect_memory().await.unwrap();
        let (a, b) = (
            add_sound(&pool, "a", "a", 1).await,
            add_sound(&pool, "b", "b", 1).await,
        );
        store_fingerprint(&pool, a, &fake(1, 40)).await.unwrap();
        store_fingerprint(&pool, b, &fake(2, 40)).await.unwrap();
        store_fingerprint(&pool, a, &fake(3, 25)).await.unwrap(); // replaces
        let count = |id: i64| {
            let pool = pool.clone();
            async move {
                let (n,): (i64,) =
                    sqlx::query_as("SELECT COUNT(*) FROM landmark_index WHERE sound_id = ?")
                        .bind(id)
                        .fetch_one(&pool)
                        .await
                        .unwrap();
                n
            }
        };
        assert_eq!((count(a).await, count(b).await), (25, 40));
        db::delete(&pool, a).await.unwrap();
        assert_eq!((count(a).await, count(b).await), (0, 40));
        // An empty fingerprint is stored with no rows at all.
        store_fingerprint(&pool, b, &[]).await.unwrap();
        assert_eq!(count(b).await, 0);
    }

    #[tokio::test]
    async fn a_rolled_back_save_leaves_neither_blob_nor_index_rows() {
        let pool = db::connect_memory().await.unwrap();
        let id = add_sound(&pool, "x", "a", 1).await;
        let mut tx = pool.begin().await.unwrap();
        store_fingerprint(&mut *tx, id, &fake(1, 30)).await.unwrap();
        tx.rollback().await.unwrap();
        let (blobs, rows): (i64, i64) = sqlx::query_as(
            "SELECT (SELECT COUNT(*) FROM fingerprints), (SELECT COUNT(*) FROM landmark_index)",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!((blobs, rows), (0, 0));
    }

    #[tokio::test]
    async fn the_lookup_uses_the_index_not_a_table_scan() {
        let pool = db::connect_memory().await.unwrap();
        let plan: Vec<(i64, i64, i64, String)> = sqlx::query_as(
            "EXPLAIN QUERY PLAN SELECT hash, sound_id, frame FROM landmark_index
             WHERE hash IN (SELECT value FROM json_each(?))",
        )
        .bind("[1,2,3]")
        .fetch_all(&pool)
        .await
        .unwrap();
        let text: Vec<&str> = plan.iter().map(|p| p.3.as_str()).collect();
        assert!(
            text.iter()
                .any(|d| d.contains("SEARCH landmark_index") && d.contains("hash=?")),
            "{text:?}"
        );
        assert!(
            !text.iter().any(|d| d.contains("SCAN landmark_index")),
            "{text:?}"
        );
    }

    #[tokio::test]
    async fn a_fingerprint_for_a_missing_sound_is_refused() {
        let pool = db::connect_memory().await.unwrap();
        assert!(store_fingerprint(&pool, 999, &fake(1, 5)).await.is_err());
    }

    #[test]
    fn damaged_rows_are_skipped_not_fatal() {
        let good = fake(4, 40);
        let rows = vec![
            (1, vec![1, 2, 3]),               // not a multiple of 8
            (2, fingerprint::to_blob(&good)), // the real match
            (3, Vec::new()),                  // empty
        ];
        let hits = scan_batch(&good, &rows);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].0, 2);
    }

    #[test]
    fn best_orders_by_aligned_then_newest_and_truncates() {
        let m = |aligned| Match {
            aligned,
            similarity: 0.5,
        };
        let hits = vec![(1, m(10)), (2, m(30)), (3, m(30)), (4, m(20))];
        let ids: Vec<i64> = best(hits.clone(), 3).iter().map(|h| h.0).collect();
        assert_eq!(ids, vec![3, 2, 4], "ties go to the newer sound");
        assert!(best(hits.clone(), 0).is_empty());
        assert_eq!(best(hits, 99).len(), 4);
        assert!(best(Vec::new(), 3).is_empty());
    }

    // ---- backfill ----

    fn write_tone(path: &Path, seed: u32) {
        // A short melody as a WAV via ffmpeg's tone generator: different `seed`, different pitch.
        let freq = 300 + seed * 170;
        let out = std::process::Command::new("ffmpeg")
            .args(["-nostdin", "-y", "-v", "error", "-f", "lavfi", "-i"])
            .arg(format!(
                "aevalsrc=0.5*sin(2*PI*({freq}+{seed}*40*t)*t):d=2:s=8000"
            ))
            .arg(path)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    #[tokio::test]
    async fn backfill_fingerprints_existing_sounds_and_is_idempotent() {
        let pool = db::connect_memory().await.unwrap();
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("originals")).unwrap();
        let gate = tokio::sync::Semaphore::new(1);

        // Empty library: nothing to do.
        assert_eq!(
            backfill(&pool, dir.path(), &gate).await.unwrap(),
            Backfilled::default()
        );

        let with_file = add_sound(&pool, "tone", "t1", 1).await;
        write_tone(&dir.path().join("originals/t1.mka"), 1);
        let missing = add_sound(&pool, "gone", "t2", 1).await; // no file on disk
        let report = backfill(&pool, dir.path(), &gate).await.unwrap();
        assert_eq!(
            report,
            Backfilled {
                done: 1,
                missing: 1,
                failed: 0
            }
        );

        let rows: Vec<(i64, Vec<u8>)> =
            sqlx::query_as("SELECT sound_id, landmarks FROM fingerprints ORDER BY sound_id")
                .fetch_all(&pool)
                .await
                .unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].0, with_file);
        assert!(!rows[0].1.is_empty());
        assert_eq!(rows[1].0, missing);
        assert!(rows[1].1.is_empty(), "stored empty so it is not retried");

        // A second pass has nothing left to do.
        assert_eq!(
            backfill(&pool, dir.path(), &gate).await.unwrap(),
            Backfilled::default()
        );
    }

    #[tokio::test]
    async fn backfill_recomputes_outdated_versions_and_skips_current_ones() {
        let pool = db::connect_memory().await.unwrap();
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("originals")).unwrap();
        let id = add_sound(&pool, "tone", "t1", 1).await;
        write_tone(&dir.path().join("originals/t1.mka"), 2);
        let gate = tokio::sync::Semaphore::new(1);
        backfill(&pool, dir.path(), &gate).await.unwrap();

        sqlx::query("UPDATE fingerprints SET version = version - 1")
            .execute(&pool)
            .await
            .unwrap();
        let report = backfill(&pool, dir.path(), &gate).await.unwrap();
        assert_eq!(report.done, 1, "an old version is recomputed");
        let (v,): (i64,) = sqlx::query_as("SELECT version FROM fingerprints WHERE sound_id = ?")
            .bind(id)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(v, fingerprint::VERSION as i64);
    }

    #[tokio::test]
    async fn backfill_survives_a_corrupt_file_and_does_not_loop() {
        let pool = db::connect_memory().await.unwrap();
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("originals")).unwrap();
        add_sound(&pool, "broken", "t1", 1).await;
        std::fs::write(dir.path().join("originals/t1.mka"), "not audio").unwrap();
        add_sound(&pool, "fine", "t2", 1).await;
        write_tone(&dir.path().join("originals/t2.mka"), 3);
        let gate = tokio::sync::Semaphore::new(1);
        let report = backfill(&pool, dir.path(), &gate).await.unwrap();
        assert_eq!(
            report,
            Backfilled {
                done: 1,
                missing: 0,
                failed: 1
            }
        );
        // The broken one has no row, so it is tried again next time.
        let (n,): (i64,) = sqlx::query_as("SELECT COUNT(*) FROM fingerprints")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(n, 1);
    }

    #[tokio::test]
    async fn backfill_waits_for_a_permit() {
        let pool = db::connect_memory().await.unwrap();
        let dir = tempfile::tempdir().unwrap();
        add_sound(&pool, "gone", "t1", 1).await;
        let gate = Arc::new(tokio::sync::Semaphore::new(0)); // no free slot
        let (pool2, path, gate2) = (pool.clone(), dir.path().to_path_buf(), gate.clone());
        let task = tokio::spawn(async move { backfill(&pool2, &path, &gate2).await });
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        assert!(!task.is_finished(), "blocked while the queue is full");
        gate.add_permits(1);
        assert_eq!(task.await.unwrap().unwrap().missing, 1);
    }

    // ---- sounds waiting for a decision ----

    #[tokio::test]
    async fn a_waiting_sound_round_trips() {
        let pool = db::connect_memory().await.unwrap();
        let labels = parse_labels("bruh moment #bruh #classic").unwrap();
        let fp = fake(1, 25);
        let id = hold(&pool, &new_pending(&labels, "src1", 42, &fp))
            .await
            .unwrap()
            .unwrap();
        let got = claim(&pool, id, 42).await.unwrap().unwrap();
        assert_eq!(got.labels(), labels);
        assert_eq!(got.fingerprint().unwrap(), fp);
        assert_eq!(
            (got.chat_id, got.message_id, got.original_bytes),
            (42, 77, 500)
        );
        assert_eq!(got.source_unique_id, "src1");
    }

    #[tokio::test]
    async fn only_the_owner_can_answer_and_only_once() {
        let pool = db::connect_memory().await.unwrap();
        let labels = parse_labels("x").unwrap();
        let id = hold(&pool, &new_pending(&labels, "s", 42, &[]))
            .await
            .unwrap()
            .unwrap();
        assert!(claim(&pool, id, 7).await.unwrap().is_none(), "someone else");
        assert!(
            claim(&pool, id + 1, 42).await.unwrap().is_none(),
            "another id"
        );
        assert!(claim(&pool, id, 42).await.unwrap().is_some(), "the owner");
        assert!(
            claim(&pool, id, 42).await.unwrap().is_none(),
            "a second tap"
        );
    }

    #[tokio::test]
    async fn two_simultaneous_taps_give_it_to_exactly_one() {
        let pool = db::connect_memory().await.unwrap();
        let labels = parse_labels("x").unwrap();
        let id = hold(&pool, &new_pending(&labels, "s", 42, &[]))
            .await
            .unwrap()
            .unwrap();
        let (a, b) = tokio::join!(claim(&pool, id, 42), claim(&pool, id, 42));
        assert_eq!(
            [a.unwrap().is_some(), b.unwrap().is_some()]
                .iter()
                .filter(|x| **x)
                .count(),
            1
        );
    }

    #[tokio::test]
    async fn the_same_file_cannot_wait_twice() {
        let pool = db::connect_memory().await.unwrap();
        let labels = parse_labels("x").unwrap();
        assert!(
            hold(&pool, &new_pending(&labels, "dup", 1, &[]))
                .await
                .unwrap()
                .is_some()
        );
        assert!(
            hold(&pool, &new_pending(&labels, "dup", 2, &[]))
                .await
                .unwrap()
                .is_none()
        );
        assert!(is_pending(&pool, "dup").await.unwrap());
        assert!(!is_pending(&pool, "other").await.unwrap());
    }

    #[tokio::test]
    async fn counts_and_bytes_follow_the_waiting_rows() {
        let pool = db::connect_memory().await.unwrap();
        let labels = parse_labels("x").unwrap();
        assert_eq!(pending_count(&pool, 1).await.unwrap(), 0);
        assert_eq!(pending_bytes(&pool).await.unwrap(), 0);
        let a = hold(&pool, &new_pending(&labels, "a", 1, &[]))
            .await
            .unwrap()
            .unwrap();
        hold(&pool, &new_pending(&labels, "b", 1, &[]))
            .await
            .unwrap()
            .unwrap();
        hold(&pool, &new_pending(&labels, "c", 2, &[]))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(pending_count(&pool, 1).await.unwrap(), 2);
        assert_eq!(pending_count(&pool, 2).await.unwrap(), 1);
        assert_eq!(pending_bytes(&pool).await.unwrap(), 1500);
        claim(&pool, a, 1).await.unwrap();
        assert_eq!(pending_count(&pool, 1).await.unwrap(), 1);
        assert_eq!(pending_bytes(&pool).await.unwrap(), 1000);
        let mut ids = pending_ids(&pool).await.unwrap();
        ids.sort();
        assert_eq!(ids, vec!["b", "c"]);
    }

    #[tokio::test]
    async fn only_old_rows_expire() {
        let pool = db::connect_memory().await.unwrap();
        let labels = parse_labels("x").unwrap();
        hold(&pool, &new_pending(&labels, "fresh", 1, &[]))
            .await
            .unwrap();
        hold(&pool, &new_pending(&labels, "stale", 1, &[]))
            .await
            .unwrap();
        sqlx::query("UPDATE pending_sounds SET created_at = datetime('now', '-25 hours') WHERE source_unique_id = 'stale'")
            .execute(&pool)
            .await
            .unwrap();
        let gone = take_expired(&pool, PENDING_TTL_SECS).await.unwrap();
        assert_eq!(
            gone.iter()
                .map(|p| p.source_unique_id.as_str())
                .collect::<Vec<_>>(),
            vec!["stale"]
        );
        assert_eq!(pending_ids(&pool).await.unwrap(), vec!["fresh"]);
        assert!(
            take_expired(&pool, PENDING_TTL_SECS)
                .await
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn pending_files_live_in_their_own_folder() {
        assert_eq!(pending_path("AgAD-x_1"), "pending/AgAD-x_1.mka");
    }

    // ---- button data and wording ----

    #[test]
    fn button_data_round_trips() {
        for (choice, id) in [
            (Choice::Keep, 1),
            (Choice::Discard, 98765),
            (Choice::Keep, i64::MAX),
        ] {
            assert_eq!(
                parse_callback(&callback_data(choice, id)),
                Some((choice, id))
            );
        }
        assert!(callback_data(Choice::Keep, i64::MAX).len() <= 64);
    }

    #[test]
    fn strange_button_data_is_refused() {
        for bad in [
            "",
            "keep",
            "keep:",
            ":5",
            "keep:-5",
            "keep:+5",
            "keep: 5",
            "keep:5 ",
            "keep:5:6",
            "KEEP:5",
            "keepp:5",
            "drop:abc",
            "drop:1.5",
            "keep:99999999999999999999999",
            "delete:5",
            "keep:５",
            "\0keep:5",
        ] {
            assert_eq!(parse_callback(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn closeness_has_three_levels() {
        let at = |s| {
            closeness(&Match {
                aligned: 50,
                similarity: s,
            })
        };
        assert_eq!(at(1.0), "almost identical");
        assert_eq!(at(0.6), "almost identical");
        assert_eq!(at(0.59), "very similar");
        assert_eq!(at(0.3), "very similar");
        assert_eq!(at(0.1), "similar");
    }

    #[test]
    fn captions_never_contain_the_rename_trigger() {
        let m = Match {
            aligned: 20,
            similarity: 0.5,
        };
        let existing = existing_caption(12, "Vine boom", &m);
        assert!(
            existing.contains("#12")
                && existing.contains("Vine boom")
                && existing.contains("very similar")
        );
        for matches in [
            vec![],
            vec![(12, "Vine boom".to_string())],
            vec![(1, "a".into()), (2, "b".into()), (3, "c".into())],
        ] {
            let q = question_caption(&matches);
            assert!(!q.contains("sound #"), "{q}");
            assert!(
                q.contains("one person runs this bot"),
                "the polite reminder: {q}"
            );
            assert!(q.chars().count() < 1024, "fits a Telegram caption");
        }
        assert!(!existing.contains("sound #"));
    }

    #[test]
    fn the_question_names_what_it_resembles() {
        let one = question_caption(&[(12, "Vine boom".to_string())]);
        assert!(one.contains("#12 Vine boom"));
        let many = question_caption(&[(1, "a".into()), (2, "b".into()), (3, "c".into())]);
        assert!(
            many.contains("#1, #2, #3") && many.contains("3 sounds above"),
            "{many}"
        );
    }

    #[test]
    fn a_long_title_still_fits_a_caption() {
        let long = "x".repeat(crate::text::MAX_TITLE_CHARS);
        let q = question_caption(&[(123456789, long.clone())]);
        assert!(q.chars().count() < 1024);
        assert!(
            existing_caption(123456789, &long, &Match::default())
                .chars()
                .count()
                < 1024
        );
    }
}
