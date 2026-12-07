//! Profiling harness (not part of the bot). It reuses the bot's own modules
//! through `#[path]`, so it measures the real code, not a copy.
//!
//!   cargo run --release --example perf -- seed  <db> <n>
//!   cargo run --release --example perf -- search <db> [rounds]
//!   cargo run --release --example perf -- media <dir-with-audio-files> [rounds]
//!
//! Memory: wrap any of these in `/usr/bin/time -l` and read "maximum resident
//! set size".
#![allow(dead_code)]

#[path = "../src/db.rs"]
mod db;
#[path = "../src/media.rs"]
mod media;
#[path = "../src/text.rs"]
mod text;

use std::{
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use anyhow::Result;

/// Tiny deterministic PRNG (xorshift): same seed data on every run, no `rand` dependency.
struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn pick<'a>(&mut self, items: &[&'a str]) -> &'a str {
        items[(self.next() % items.len() as u64) as usize]
    }
}

const WORDS: &[&str] = &[
    "bruh",
    "moment",
    "vine",
    "boom",
    "sorpresa",
    "canción",
    "mamá",
    "niño",
    "pingüino",
    "señor",
    "oof",
    "windows",
    "error",
    "sonido",
    "gracias",
    "por",
    "nada",
    "vamos",
    "no",
    "puede",
    "ser",
    "increíble",
    "mundo",
    "cuándo",
    "dónde",
    "épico",
    "fail",
    "wow",
    "risa",
    "grito",
    "gato",
    "perro",
    "taco",
    "bell",
    "dramatic",
    "chipmunk",
    "sad",
    "violin",
    "airhorn",
    "meme",
    "classic",
    "hola",
    "adiós",
    "café",
    "olé",
    "ñoño",
    "pelota",
    "fútbol",
    "gol",
    "campeón",
    "the",
    "of",
    "yeet",
    "among",
    "us",
    "sus",
    "minecraft",
    "creeper",
    "explosion",
    "notification",
    "pizza",
];

fn title(rng: &mut Rng) -> String {
    let n = 1 + rng.next() % 4;
    (0..n)
        .map(|_| rng.pick(WORDS))
        .collect::<Vec<_>>()
        .join(" ")
}

async fn seed(path: &Path, n: usize) -> Result<()> {
    let _ = std::fs::remove_file(path);
    let pool = db::connect(path).await?;
    let mut rng = Rng(0x9E3779B97F4A7C15);
    for i in 0..n {
        let t = title(&mut rng);
        let tags: Vec<String> = (0..rng.next() % 4)
            .map(|_| rng.pick(WORDS).to_string())
            .collect();
        let caption = format!(
            "{t} {}",
            tags.iter()
                .map(|t| format!("#{t}"))
                .collect::<Vec<_>>()
                .join(" ")
        );
        let labels = text::parse_labels(&caption).unwrap();
        db::insert(
            &pool,
            &db::NewSound {
                labels,
                voice_file_id: format!(
                    "AwACAgQAAxkBAAI{i:08}xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx"
                ),
                voice_unique_id: format!("AgAD{i:08}"),
                source_unique_id: format!("AgAD-src-{i:08}"),
                original_path: format!("originals/AgAD-src-{i:08}.mka"),
                original_bytes: 40_000,
                duration_secs: 3.5,
                added_by: 1 + (i % 20) as i64,
            },
        )
        .await?;
    }
    println!("seeded {n} sounds into {}", path.display());
    Ok(())
}

fn stats(label: &str, mut samples: Vec<Duration>) {
    samples.sort();
    let med = samples[samples.len() / 2];
    let p95 = samples[samples.len() * 95 / 100];
    println!(
        "{label:<34} median {:>9.3} ms   p95 {:>9.3} ms",
        ms(med),
        ms(p95)
    );
}

fn ms(d: Duration) -> f64 {
    d.as_secs_f64() * 1000.0
}

async fn search(path: &Path, rounds: usize) -> Result<()> {
    let pool = db::connect(path).await?;
    let (rows,): (i64,) = sqlx::query_as("SELECT COUNT(*) FROM sounds")
        .fetch_one(&pool)
        .await?;
    println!("search over {rows} rows, {rounds} rounds each");
    // What a user types, one keystroke at a time, plus the shapes that differ.
    let queries = [
        ("", "empty (newest 50)"),
        ("b", "1 char"),
        ("br", "2 chars"),
        ("bru", "3 chars (prefix of a common word)"),
        ("bruh", "common word, many hits"),
        ("bruh moment", "2 words, AND"),
        ("cancion", "accent-folded word"),
        ("pinguino senor", "2 accent-folded words"),
        ("zzzzzz", "no match (full scan)"),
        ("vine boom airhorn", "3 words"),
    ];
    for (q, label) in queries {
        // Warm up once (page cache, statement cache), then time.
        db::search(&pool, q, 50, 0).await?;
        let mut samples = Vec::with_capacity(rounds);
        let mut hits = 0;
        for _ in 0..rounds {
            let t = Instant::now();
            hits = db::search(&pool, q, 50, 0).await?.len();
            samples.push(t.elapsed());
        }
        stats(&format!("{q:?} ({label}) [{hits} hits]"), samples);
    }
    // Page 2+ of a broad query (OFFSET).
    let mut samples = Vec::new();
    for _ in 0..rounds {
        let t = Instant::now();
        db::search(&pool, "bruh", 50, 50).await?;
        samples.push(t.elapsed());
    }
    stats("\"bruh\" page 2 (offset 50)", samples);
    // Concurrent: 4 simultaneous keystrokes (the pool has 4 connections).
    let mut samples = Vec::new();
    for _ in 0..rounds {
        let t = Instant::now();
        let mut set = tokio::task::JoinSet::new();
        for q in ["bru", "vine", "cancion", "pinguino"] {
            let pool = pool.clone();
            set.spawn(async move { db::search(&pool, q, 50, 0).await });
        }
        while let Some(r) = set.join_next().await {
            r??;
        }
        samples.push(t.elapsed());
    }
    stats("4 concurrent searches (wall)", samples);
    Ok(())
}

/// The pipeline as it was before merging: voice made from the stored original
/// in a third process. Kept here only so the old and new can be compared.
async fn old_to_voice(input: &Path, output: &Path) -> Result<()> {
    let st = tokio::process::Command::new("ffmpeg")
        .args([
            "-nostdin",
            "-y",
            "-v",
            "error",
            "-threads",
            "1",
            "-protocol_whitelist",
            "file",
            "-i",
        ])
        .arg(input)
        .args(["-map", "0:a:0", "-vn", "-ac", "1", "-ar", "48000"])
        .args(["-c:a", "libopus", "-b:a", "64k", "-f", "ogg"])
        .arg(output)
        .status()
        .await?;
    anyhow::ensure!(st.success());
    Ok(())
}

fn median(mut s: Vec<Duration>) -> f64 {
    s.sort();
    ms(s[s.len() / 2])
}

/// Per file: wall time of the whole job's media work, old (probe + original +
/// voice = 3 processes) vs new (probe + one two-output run = 2 processes).
async fn media_bench(dir: &Path, rounds: usize) -> Result<()> {
    let mut files: Vec<PathBuf> = std::fs::read_dir(dir)?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.is_file())
        .collect();
    files.sort();
    let out = dir.join("out");
    std::fs::create_dir_all(&out)?;
    let only = std::env::var("PERF_MODE").unwrap_or_default();
    println!(
        "{:<12} {:>9} {:>9} {:>9} {:>10} {:>10}   (median ms of {rounds}; PERF_MODE=old|new to run one)",
        "file", "probe", "original", "voice", "old total", "new total"
    );
    for f in files {
        let name = f.file_name().unwrap().to_string_lossy().into_owned();
        let (mut p, mut o, mut v, mut old, mut new) = (vec![], vec![], vec![], vec![], vec![]);
        for _ in 0..rounds {
            if only != "new" {
                let start = Instant::now();
                let t = Instant::now();
                let probe = media::probe(&f).await?;
                p.push(t.elapsed());
                let t = Instant::now();
                media::extract_original(&f, &out.join("original.mka"), &probe.audio_codec, None)
                    .await?;
                o.push(t.elapsed());
                let t = Instant::now();
                old_to_voice(&out.join("original.mka"), &out.join("voice.ogg")).await?;
                v.push(t.elapsed());
                old.push(start.elapsed());
            }
            if only != "old" {
                let start = Instant::now();
                let probe = media::probe(&f).await?;
                media::extract_original_and_voice(
                    &f,
                    &out.join("original2.mka"),
                    &out.join("voice2.ogg"),
                    &probe.audio_codec,
                    None,
                )
                .await?;
                new.push(start.elapsed());
            }
        }
        let m = |s: Vec<Duration>| if s.is_empty() { f64::NAN } else { median(s) };
        println!(
            "{name:<12} {:>9.1} {:>9.1} {:>9.1} {:>10.1} {:>10.1}",
            m(p),
            m(o),
            m(v),
            m(old),
            m(new)
        );
    }
    Ok(())
}

#[tokio::main]
async fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().collect();
    match args.get(1).map(String::as_str) {
        Some("seed") => seed(Path::new(&args[2]), args[3].parse()?).await,
        Some("search") => {
            search(
                Path::new(&args[2]),
                args.get(3).map_or(Ok(200), |s| s.parse())?,
            )
            .await
        }
        Some("media") => {
            media_bench(
                Path::new(&args[2]),
                args.get(3).map_or(Ok(5), |s| s.parse())?,
            )
            .await
        }
        _ => {
            eprintln!("usage: perf seed <db> <n> | search <db> [rounds] | media <dir> [rounds]");
            Ok(())
        }
    }
}
