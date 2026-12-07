//! Calibration and profiling harness for `src/fingerprint.rs` (not part of the
//! bot). It reuses the bot's own module through `#[path]`, so it measures the
//! real code, not a copy.
//!
//!   cargo run --release --example fingerprint_perf -- lab <dir>
#![allow(dead_code)]

#[path = "../src/fingerprint.rs"]
mod fingerprint;

use std::{collections::BTreeMap, path::PathBuf};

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
        _ => {
            eprintln!("usage: fingerprint_perf lab <dir>");
            std::process::exit(2);
        }
    }
}
