//! Calibration and profiling harness for `src/fingerprint.rs` (not part of the
//! bot). It reuses the bot's own module through `#[path]`, so it measures the
//! real code, not a copy.
//!
//!   fingerprint_perf lab <dir>                        calibration: variants vs unrelated clips
//!   fingerprint_perf clip <file> [rounds]             cost of fingerprinting one clip
//!   fingerprint_perf job <file> [rounds]              a whole job's ffmpeg work, fingerprint included: separate decode vs the samples output
//!   fingerprint_perf stages <file> [rounds]           time per stage: decode, FFT, dilate, peaks, hashing
//!   fingerprint_perf seed <db> <n> <clip-dir>         fake library of n sounds (see `seed`)
//!   fingerprint_perf search <db> <query> [rounds]     compare time: db scan, in memory, inverted index
//!   fingerprint_perf backfill <clip-dir> <n>          fingerprint n stored sounds from disk
//!
//! Run it in Docker with the production limits: see docs/DEVELOPMENT.md
//! ("Profiling the similarity check") and `examples/fingerprint_perf.Dockerfile`.
#![allow(dead_code)]

#[path = "../src/db.rs"]
mod db;
#[path = "../src/fingerprint.rs"]
mod fingerprint;
#[path = "../src/media.rs"]
mod media;
#[path = "../src/similar.rs"]
mod similar;
#[path = "../src/text.rs"]
mod text;

use std::{
    collections::{BTreeMap, HashMap},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use anyhow::Result;
use fingerprint::{Landmark, compare};

/// `lab`: a directory with `<base>.wav` and `<base>__<variant>.<ext>` files.
/// Prints how each variant scores against its own base (these should match)
/// and the highest score between different bases (these should not).
async fn lab(dir: &str) -> Result<()> {
    let mut files: Vec<PathBuf> = std::fs::read_dir(dir)?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .collect();
    files.sort();
    let mut prints: BTreeMap<String, Vec<Landmark>> = BTreeMap::new();
    for path in &files {
        let name = path.file_stem().unwrap().to_string_lossy().into_owned();
        prints.insert(name, fingerprint::fingerprint_file(path).await?);
    }

    let quiet = std::env::var("QUIET").is_ok();
    let bases: Vec<_> = prints.iter().filter(|(n, _)| !n.contains("__")).collect();
    if !quiet {
        println!("== landmarks per base clip");
        for (name, fp) in &bases {
            println!("{name:<16} {:>5}", fp.len());
        }
    }

    println!("\n== variant vs its own base (aligned / similarity / landmarks)");
    let mut by_variant: BTreeMap<String, Vec<(String, fingerprint::Match, usize)>> =
        BTreeMap::new();
    for (name, fp) in prints.iter().filter(|(n, _)| n.contains("__")) {
        let (base, variant) = name.split_once("__").unwrap();
        let m = compare(&prints[base], fp);
        by_variant
            .entry(variant.to_string())
            .or_default()
            .push((base.to_string(), m, fp.len()));
    }
    for (variant, rows) in &by_variant {
        let sims: Vec<f32> = rows.iter().map(|r| r.1.similarity).collect();
        let min = sims.iter().cloned().fold(f32::MAX, f32::min);
        let hits = rows.iter().filter(|r| r.1.is_similar()).count();
        println!(
            "{variant:<10} flagged {hits:>2}/{:<2} min similarity {min:.2}",
            rows.len()
        );
        for (base, m, n) in rows {
            if !m.is_similar() && !quiet {
                println!(
                    "    missed: {base:<14} aligned {:>3} sim {:.2} ({n} landmarks)",
                    m.aligned, m.similarity
                );
            }
        }
    }

    println!("\n== different clips (every pair, variants included): should NOT match");
    let names: Vec<&String> = prints.keys().collect();
    let (mut worst, mut worst_pair, mut false_pos, mut pairs) =
        (fingerprint::Match::default(), String::new(), 0, 0);
    let mut worst_aligned = 0;
    for (i, a) in names.iter().enumerate() {
        for b in &names[i + 1..] {
            let (base_a, base_b) = (a.split("__").next().unwrap(), b.split("__").next().unwrap());
            if base_a == base_b {
                continue;
            }
            let m = compare(&prints[*a], &prints[*b]);
            pairs += 1;
            if m.is_similar() {
                false_pos += 1;
                println!(
                    "    FALSE POSITIVE {a} vs {b}: {} / {:.2}",
                    m.aligned, m.similarity
                );
            }
            worst_aligned = worst_aligned.max(m.aligned);
            if m.similarity > worst.similarity {
                worst = m;
                worst_pair = format!("{a} vs {b}");
            }
        }
    }
    let total: usize = bases.iter().map(|(_, fp)| fp.len()).sum();
    println!("mean landmarks per base clip: {}", total / bases.len());
    println!(
        "{pairs} pairs, {false_pos} false positives; highest similarity {:.2} ({} aligned) {worst_pair}; most aligned {worst_aligned}",
        worst.similarity, worst.aligned
    );
    Ok(())
}

// ---------- measuring ----------

/// Total CPU time of this container so far (all processes, ffmpeg included),
/// from the cgroup. `None` outside a cgroup-v2 container.
fn cgroup_cpu() -> Option<Duration> {
    let stat = std::fs::read_to_string("/sys/fs/cgroup/cpu.stat").ok()?;
    let usec = stat
        .lines()
        .find_map(|l| l.strip_prefix("usage_usec "))?
        .trim()
        .parse()
        .ok()?;
    Some(Duration::from_micros(usec))
}

/// Peak memory of the whole container so far (includes ffmpeg and page cache).
fn cgroup_peak_mb() -> Option<f64> {
    let b: f64 = std::fs::read_to_string("/sys/fs/cgroup/memory.peak")
        .ok()?
        .trim()
        .parse()
        .ok()?;
    Some(b / 1048576.0)
}

/// CPU time and peak memory of this process (`who` = 0) or of the children
/// it has waited for, i.e. ffmpeg (`who` = -1). Linux only: `getrusage(2)`.
#[cfg(target_os = "linux")]
fn rusage(who: i32) -> Option<(Duration, f64)> {
    unsafe extern "C" {
        fn getrusage(who: i32, usage: *mut [i64; 18]) -> i32;
    }
    // struct rusage = 2 timevals, then 14 longs, of which the first is ru_maxrss in kB.
    let mut r = [0i64; 18];
    if unsafe { getrusage(who, &mut r) } != 0 {
        return None;
    }
    let micros = |s: i64, us: i64| Duration::from_micros((s * 1_000_000 + us) as u64);
    Some((
        micros(r[0], r[1]) + micros(r[2], r[3]),
        r[4] as f64 / 1024.0,
    ))
}

#[cfg(not(target_os = "linux"))]
fn rusage(_who: i32) -> Option<(Duration, f64)> {
    None
}

/// Print CPU (this process, ffmpeg) and the largest memory of either, for the work since `before`.
fn report_cpu(before: [Option<(Duration, f64)>; 2], per: u32) {
    let (me, kids) = (rusage(0), rusage(-1));
    if let (Some(a), Some(b), Some(c), Some(d)) = (before[0], me, before[1], kids) {
        let (own, ff) = ((b.0 - a.0) / per, (d.0 - c.0) / per);
        println!(
            "  CPU per round: bot-side {} + ffmpeg {} = {}",
            ms(own),
            ms(ff),
            ms(own + ff)
        );
    }
    if let (Some(me), Some(kids)) = (me, kids) {
        println!(
            "  peak RSS: harness (the bot's share) {:.1} MB, ffmpeg {:.1} MB",
            me.1, kids.1
        );
    }
}

/// Peak resident memory of this process alone (Linux).
fn rss_peak_mb() -> Option<f64> {
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    let kb: f64 = status
        .lines()
        .find_map(|l| l.strip_prefix("VmHWM:"))?
        .trim()
        .trim_end_matches("kB")
        .trim()
        .parse()
        .ok()?;
    Some(kb / 1024.0)
}

fn report_memory() {
    println!(
        "peak memory: process {} MB, whole container (incl. ffmpeg, page cache) {} MB",
        rss_peak_mb().map_or("?".into(), |v| format!("{v:.1}")),
        cgroup_peak_mb().map_or("?".into(), |v| format!("{v:.1}")),
    );
}

fn median(mut v: Vec<Duration>) -> Duration {
    v.sort();
    v[v.len() / 2]
}

fn ms(d: Duration) -> String {
    format!("{:.2} ms", d.as_secs_f64() * 1000.0)
}

/// `clip`: wall time of ffmpeg decode and of the fingerprint itself, CPU time
/// of the whole container per round, and peak memory.
async fn clip(file: &str, rounds: usize) -> Result<()> {
    let path = Path::new(file);
    let (mut decode_t, mut fp_t) = (Vec::new(), Vec::new());
    let mut landmarks = 0;
    let (cpu0, wall0) = (cgroup_cpu(), Instant::now());
    let before = [rusage(0), rusage(-1)];
    for _ in 0..rounds {
        let t = Instant::now();
        let samples = fingerprint::decode(path).await?;
        decode_t.push(t.elapsed());
        let t = Instant::now();
        let fp = tokio::task::spawn_blocking(move || fingerprint::fingerprint(&samples)).await?;
        fp_t.push(t.elapsed());
        landmarks = fp.len();
    }
    let wall = wall0.elapsed();
    println!("{file}: {rounds} rounds, {landmarks} landmarks");
    println!("  ffmpeg decode (wall, median): {}", ms(median(decode_t)));
    println!("  fingerprint   (wall, median): {}", ms(median(fp_t)));
    report_cpu(before, rounds as u32);
    if let (Some(a), Some(b)) = (cpu0, cgroup_cpu()) {
        println!(
            "  CPU time per round, whole container: {} (wall per round {})",
            ms((b - a) / rounds as u32),
            ms(wall / rounds as u32)
        );
    }
    Ok(())
}

/// `stages`: where the time goes inside one extraction. The ffmpeg decode is a
/// separate process; the rest are the stages of `fingerprint::fingerprint`.
async fn stages(file: &str, rounds: usize) -> Result<()> {
    let path = Path::new(file);
    let samples = fingerprint::decode(path).await?;
    let mut t: [Vec<Duration>; 6] = Default::default();
    for _ in 0..rounds {
        let started = Instant::now();
        fingerprint::decode(path).await?;
        t[0].push(started.elapsed());
        let started = Instant::now();
        let (spec, frames) = fingerprint::spectrogram(&samples);
        t[1].push(started.elapsed());
        let started = Instant::now();
        let dilated = fingerprint::dilate(&spec, frames);
        t[2].push(started.elapsed());
        std::hint::black_box(&dilated);
        let started = Instant::now();
        // `find_peaks` repeats the dilate: subtract it below.
        let peaks = fingerprint::find_peaks(&spec, frames);
        t[3].push(started.elapsed());
        let started = Instant::now();
        let fp = fingerprint::landmarks_from_peaks(&peaks);
        t[4].push(started.elapsed());
        let started = Instant::now();
        std::hint::black_box(fingerprint::fingerprint(&samples));
        t[5].push(started.elapsed());
        std::hint::black_box(fp);
    }
    let m: Vec<Duration> = t.into_iter().map(median).collect();
    println!(
        "{file}: {} samples, {rounds} rounds (medians)",
        samples.len()
    );
    println!("  ffmpeg decode, separate process : {}", ms(m[0]));
    println!("  window + FFT + magnitude        : {}", ms(m[1]));
    println!("  neighbourhood max (dilate)      : {}", ms(m[2]));
    println!(
        "  peak selection + sort           : {}",
        ms(m[3].saturating_sub(m[2]))
    );
    println!("  pairing + hash + sort/dedup     : {}", ms(m[4]));
    println!("  fingerprint() as a whole        : {}", ms(m[5]));
    Ok(())
}

/// `job`: the media work of one upload, as the bot did it before (original +
/// voice in one ffmpeg run, then a second ffmpeg to decode for the
/// fingerprint) and as it does now (the samples are a third output of the
/// first run). Same input, same limits, CPU of this process plus ffmpeg.
async fn job(file: &str, rounds: usize) -> Result<()> {
    let input = Path::new(file);
    let dir = std::env::temp_dir().join("fp-job");
    std::fs::create_dir_all(&dir)?;
    let (original, voice, raw) = (dir.join("o.mka"), dir.join("v.ogg"), dir.join("fp.pcm"));
    let codec = media::probe(input).await?.audio_codec;
    for mode in [
        "before: 2 outputs + separate decode",
        "after: 3 outputs, one run",
    ] {
        let new = mode.starts_with("after");
        let (mut wall, before) = (Vec::new(), [rusage(0), rusage(-1)]);
        let mut landmarks = 0;
        for _ in 0..rounds {
            let t = Instant::now();
            let fp = if new {
                let pcm = media::Pcm {
                    path: &raw,
                    rate: fingerprint::SAMPLE_RATE as u32,
                };
                media::extract_for_job(input, &original, Some(&voice), &codec, None, pcm).await?;
                fingerprint::fingerprint_pcm(&raw).await?
            } else {
                media::extract_original_and_voice(input, &original, &voice, &codec, None).await?;
                fingerprint::fingerprint_file(&original).await?
            };
            wall.push(t.elapsed());
            landmarks = fp.len();
        }
        println!("{file} - {mode}: {landmarks} landmarks");
        println!("  wall per job (median): {}", ms(median(wall)));
        report_cpu(before, rounds as u32);
    }
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

/// Tiny deterministic PRNG (xorshift): same fake data on every run.
struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
}

async fn fingerprints_in(dir: &str) -> Result<Vec<(String, Vec<Landmark>)>> {
    let mut files: Vec<PathBuf> = std::fs::read_dir(dir)?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.is_file())
        .collect();
    files.sort();
    let mut out = Vec::new();
    for f in files {
        let fp = fingerprint::fingerprint_file(&f).await?;
        if !fp.is_empty() {
            out.push((f.file_name().unwrap().to_string_lossy().into_owned(), fp));
        }
    }
    Ok(out)
}

/// `seed`: a database of `n` fake sounds. The first sounds carry the real
/// fingerprints of the clips in `dir`; the rest are those same fingerprints
/// scrambled (a random mask on the hash's low bits, a random time shift), so
/// landmark counts and the spread of hash values are realistic but they
/// match nothing. That is the honest case for timing: a scan that mostly
/// finds no match. With `SEED_MODE=shift` the hashes are NOT masked, so the
/// same hash appears in many sounds: the worst case for an inverted index.
async fn seed(db_path: &str, n: usize, dir: &str) -> Result<()> {
    let real = fingerprints_in(dir).await?;
    anyhow::ensure!(!real.is_empty(), "no audio in {dir}");
    let _ = std::fs::remove_file(db_path);
    let pool = db::connect(Path::new(db_path)).await?;
    let mut rng = Rng(0x9E3779B97F4A7C15);
    let mut tx = pool.begin().await?;
    let mut total = 0usize;
    for i in 0..n {
        let base = &real[i % real.len()].1;
        let fp: Vec<Landmark> = if i < real.len() {
            base.clone()
        } else {
            // SEED_MODE=shift: no mask, so every hash repeats in many sounds (the
            // skewed worst case for an inverted index). Default: flat spread.
            let mask = if std::env::var("SEED_MODE").as_deref() == Ok("shift") {
                0
            } else {
                (rng.next() & 0x3FFF) as u32
            };
            let shift = rng.next() % 300;
            let mut v: Vec<Landmark> = base
                .iter()
                .map(|&l| (((l >> 32) as u32 ^ mask) as u64) << 32 | ((l as u32) as u64 + shift))
                .collect();
            v.sort_unstable();
            v
        };
        total += fp.len();
        let id = db::insert(
            &mut *tx,
            &db::NewSound {
                labels: text::Labels {
                    title: format!("sound {i}"),
                    tags: vec![],
                },
                voice_file_id: format!("v{i}"),
                voice_unique_id: format!("vu{i}"),
                source_unique_id: format!("s{i}"),
                original_path: format!("originals/s{i}.mka"),
                original_bytes: 50_000,
                duration_secs: 3.0,
                added_by: 1,
            },
        )
        .await?;
        similar::store_fingerprint(&mut *tx, id, &fp).await?;
    }
    tx.commit().await?;
    println!(
        "seeded {n} sounds, {} landmarks on average ({} real clips as models), db {:.1} MB",
        total / n,
        real.len(),
        std::fs::metadata(db_path)?.len() as f64 / 1048576.0
    );
    Ok(())
}

/// A minimal inverted index: hash -> every (sound, frame) that has it.
/// Built here only to measure the alternative to scanning; the bot has none.
struct Index {
    by_hash: HashMap<u32, Vec<(u32, u32)>>,
}

impl Index {
    fn build(sounds: &[(i64, Vec<Landmark>)]) -> Self {
        let mut by_hash: HashMap<u32, Vec<(u32, u32)>> = HashMap::new();
        for (id, fp) in sounds {
            for &l in fp {
                by_hash
                    .entry((l >> 32) as u32)
                    .or_default()
                    .push((*id as u32, l as u32));
            }
        }
        Index { by_hash }
    }

    /// Votes per (sound, time offset); the best is the winner.
    fn query(&self, fp: &[Landmark]) -> Option<(u32, u32)> {
        let mut votes: HashMap<(u32, i64), u32> = HashMap::new();
        for &l in fp {
            if let Some(hits) = self.by_hash.get(&((l >> 32) as u32)) {
                for &(id, t) in hits {
                    *votes.entry((id, t as i64 - (l as u32) as i64)).or_default() += 1;
                }
            }
        }
        votes
            .into_iter()
            .max_by_key(|&(_, v)| v)
            .map(|((id, _), v)| (id, v))
    }
}

/// `search`: how long checking one new clip against the whole library takes.
async fn search(db_path: &str, query: &str, rounds: usize, mode: &str) -> Result<()> {
    let pool = db::connect(Path::new(db_path)).await?;
    let fp = fingerprint::fingerprint_file(Path::new(query)).await?;
    let (n,): (i64,) = sqlx::query_as("SELECT COUNT(*) FROM fingerprints")
        .fetch_one(&pool)
        .await?;
    println!(
        "query {query}: {} landmarks; library: {n} sounds, mode {mode}",
        fp.len()
    );

    let timed = |label: &str, times: Vec<Duration>| {
        println!(
            "  {label:<46} median {:>9}  (min {}, max {})",
            ms(median(times.clone())),
            ms(*times.iter().min().unwrap()),
            ms(*times.iter().max().unwrap())
        );
    };
    let (cpu0, wall0) = (cgroup_cpu(), Instant::now());
    match mode {
        // Only what the bot does (nothing else loaded), to read its memory and CPU honestly.
        "scan" => {
            let before = [rusage(0), rusage(-1)];
            let mut times = Vec::new();
            for _ in 0..rounds {
                let t = Instant::now();
                std::hint::black_box(similar::find_similar_ids(&pool, &fp, 3).await?);
                times.push(t.elapsed());
            }
            timed("find_similar_ids (production path)", times);
            report_cpu(before, rounds as u32);
        }
        // What the bot does: read blobs in batches of 1000, compare each batch on a blocking thread.
        "db" => {
            let mut times = Vec::new();
            let mut found = Vec::new();
            for _ in 0..rounds {
                let t = Instant::now();
                found = similar::find_similar_ids(&pool, &fp, 3).await?;
                times.push(t.elapsed());
            }
            timed("find_similar_ids (read from SQLite + compare)", times);
            println!(
                "  best matches: {:?}",
                found.iter().map(|f| (f.0, f.1.aligned)).collect::<Vec<_>>()
            );

            let mut load = Vec::new();
            let mut rows = Vec::new();
            for _ in 0..rounds {
                let t = Instant::now();
                rows = sqlx::query_as::<_, (i64, Vec<u8>)>(
                    "SELECT sound_id, landmarks FROM fingerprints",
                )
                .fetch_all(&pool)
                .await?;
                load.push(t.elapsed());
            }
            timed("  of which reading every blob", load);
            let mut cmp = Vec::new();
            for _ in 0..rounds {
                let t = Instant::now();
                let hits = similar::scan_batch(&fp, &rows);
                cmp.push(t.elapsed());
                std::hint::black_box(hits);
            }
            timed("  of which blob decode + compare (one thread)", cmp);
            let bytes: usize = rows.iter().map(|r| r.1.len()).sum();
            println!("  all blobs: {:.1} MB", bytes as f64 / 1048576.0);
        }
        // Everything already decoded in memory: what a cache would cost per check.
        "mem" => {
            let rows: Vec<(i64, Vec<u8>)> =
                sqlx::query_as("SELECT sound_id, landmarks FROM fingerprints")
                    .fetch_all(&pool)
                    .await?;
            let t = Instant::now();
            let all: Vec<(i64, Vec<Landmark>)> = rows
                .iter()
                .map(|(id, b)| (*id, fingerprint::from_blob(b).unwrap()))
                .collect();
            println!(
                "  decoded {} sounds into memory in {}",
                all.len(),
                ms(t.elapsed())
            );
            drop(rows);
            let mut times = Vec::new();
            for _ in 0..rounds {
                let t = Instant::now();
                let hits: usize = all
                    .iter()
                    .filter(|(_, o)| compare(&fp, o).is_similar())
                    .count();
                times.push(t.elapsed());
                std::hint::black_box(hits);
            }
            timed("compare against every sound, all in memory", times);
        }
        // Inverted index: build once, then one lookup per landmark of the query.
        "index" => {
            let rows: Vec<(i64, Vec<u8>)> =
                sqlx::query_as("SELECT sound_id, landmarks FROM fingerprints")
                    .fetch_all(&pool)
                    .await?;
            let all: Vec<(i64, Vec<Landmark>)> = rows
                .iter()
                .map(|(id, b)| (*id, fingerprint::from_blob(b).unwrap()))
                .collect();
            drop(rows);
            let t = Instant::now();
            let index = Index::build(&all);
            println!(
                "  built index of {} distinct hashes in {}",
                index.by_hash.len(),
                ms(t.elapsed())
            );
            let mut times = Vec::new();
            let mut best = None;
            for _ in 0..rounds {
                let t = Instant::now();
                best = index.query(&fp);
                times.push(t.elapsed());
            }
            timed("one query through the index", times);
            println!("  best: {best:?}");
        }
        other => anyhow::bail!("unknown mode {other:?} (scan, db, mem, index)"),
    }
    if let (Some(a), Some(b)) = (cpu0, cgroup_cpu()) {
        println!(
            "  container CPU for the whole run: {} (wall {})",
            ms(b - a),
            ms(wall0.elapsed())
        );
    }
    report_memory();
    Ok(())
}

/// `backfill`: `n` sounds whose originals are hard links to the clips in
/// `dir` (so no disk is used), fingerprinted by the real backfill code.
async fn backfill(dir: &str, n: usize) -> Result<()> {
    let data = PathBuf::from("/data/backfill");
    let _ = std::fs::remove_dir_all(&data);
    std::fs::create_dir_all(data.join("originals"))?;
    let clips: Vec<PathBuf> = std::fs::read_dir(dir)?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.is_file())
        .collect();
    anyhow::ensure!(!clips.is_empty(), "no audio in {dir}");
    let pool = db::connect(&data.join("sounds.db")).await?;
    let mut tx = pool.begin().await?;
    for i in 0..n {
        std::fs::hard_link(
            &clips[i % clips.len()],
            data.join(format!("originals/s{i}.mka")),
        )
        .or_else(|_| {
            std::fs::copy(
                &clips[i % clips.len()],
                data.join(format!("originals/s{i}.mka")),
            )
            .map(|_| ())
        })?;
        db::insert(
            &mut *tx,
            &db::NewSound {
                labels: text::Labels {
                    title: format!("s{i}"),
                    tags: vec![],
                },
                voice_file_id: format!("v{i}"),
                voice_unique_id: format!("vu{i}"),
                source_unique_id: format!("s{i}"),
                original_path: format!("originals/s{i}.mka"),
                original_bytes: 50_000,
                duration_secs: 3.0,
                added_by: 1,
            },
        )
        .await?;
    }
    tx.commit().await?;

    let gate = tokio::sync::Semaphore::new(1);
    let before = [rusage(0), rusage(-1)];
    let (cpu0, wall0) = (cgroup_cpu(), Instant::now());
    let report = similar::backfill(&pool, &data, &gate).await?;
    let wall = wall0.elapsed();
    println!("backfill of {n} sounds: {report:?}");
    println!(
        "  wall {:.1} s = {} per sound",
        wall.as_secs_f64(),
        ms(wall / n as u32)
    );
    if let (Some(a), Some(b)) = (cpu0, cgroup_cpu()) {
        println!(
            "  CPU time (whole container) {:.1} s = {} per sound",
            (b - a).as_secs_f64(),
            ms((b - a) / n as u32)
        );
    }
    report_cpu(before, n as u32);
    report_memory();
    let _ = std::fs::remove_dir_all(&data);
    Ok(())
}

#[tokio::main]
async fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args
        .iter()
        .map(String::as_str)
        .collect::<Vec<_>>()
        .as_slice()
    {
        ["lab", dir] => lab(dir).await,
        ["clip", file] => clip(file, 20).await,
        ["clip", file, rounds] => clip(file, rounds.parse()?).await,
        ["job", file] => job(file, 40).await,
        ["job", file, rounds] => job(file, rounds.parse()?).await,
        ["stages", file] => stages(file, 50).await,
        ["stages", file, rounds] => stages(file, rounds.parse()?).await,
        ["seed", db, n, dir] => seed(db, n.parse()?, dir).await,
        ["search", db, query] => search(db, query, 20, "db").await,
        ["search", db, query, rounds] => search(db, query, rounds.parse()?, "db").await,
        ["search", db, query, rounds, mode] => search(db, query, rounds.parse()?, mode).await,
        ["backfill", dir, n] => backfill(dir, n.parse()?).await,
        _ => {
            eprintln!("usage: see the top of examples/fingerprint_perf.rs");
            std::process::exit(2);
        }
    }
}
