//! Acoustic fingerprints: a compact "signature" of what a clip *sounds like*,
//! so two different files of the same meme can be recognised as the same sound.
//!
//! This is not a machine-learning embedding. It is the idea behind Shazam
//! (Wang, 2003), in a few hundred lines of plain Rust:
//!
//! 1. **Decode** the clip with ffmpeg to mono 8 kHz samples. Re-encoding a clip
//!    (MP3 → Opus), changing its volume or adding a little noise barely changes
//!    what its loudest spectral peaks are.
//! 2. **Spectrogram**: slide a 64 ms window along the audio every 16 ms and
//!    run an FFT on each, giving "how loud is each frequency, at each moment".
//! 3. **Peaks**: keep only the points that are the loudest in their
//!    neighbourhood (a "constellation map" of stars). Everything else is dropped.
//! 4. **Landmarks**: pair each star with a few stars that come shortly after
//!    it. Each pair becomes one 22-bit hash `(frequency 1, frequency 2, time
//!    gap)` plus the time of the first star. A hash does not depend on *where*
//!    in the clip it is, so a trimmed copy still shares most of them.
//!
//! The fingerprint of a clip is its sorted list of landmarks (a `Vec<u64>`:
//! hash in the upper 32 bits, time in frames in the lower 32). Two clips are
//! compared by looking for shared hashes and checking that they line up with
//! one constant time offset ([`compare`]): real copies share dozens of
//! hashes at the *same* offset, unrelated clips share a few at random offsets.

use std::{path::Path, process::Stdio, time::Duration};

use anyhow::{Context, Result, bail};
use tokio::{io::AsyncReadExt, process::Command};

/// Stored with every fingerprint. Change it when the algorithm changes (any
/// constant below): the backfill then recomputes the old ones.
pub const VERSION: u32 = 1;

/// ffmpeg resamples to this. Speech and most meme sounds live below 4 kHz.
pub const SAMPLE_RATE: usize = 8_000;
/// Window length in samples (64 ms) and the step between windows (16 ms).
const FRAME: usize = 512;
const HOP: usize = 128;
/// Frequency bins kept: 0..256 covers 0-4 kHz at 15.6 Hz per bin.
const BINS: usize = FRAME / 2;
/// Bins below this (about 30 Hz) are rumble and DC offset: not interesting.
/// (Not higher: a bass-heavy "boom" lives at 40-100 Hz.)
const MIN_BIN: usize = 2;

/// A peak must be the loudest within this many bins / frames each way
/// (about ±125 Hz and ±100 ms).
const PEAK_FREQ_RADIUS: usize = 8;
const PEAK_TIME_RADIUS: usize = 6;
/// Peaks quieter than the loudest one by more than this are ignored, so the
/// result does not depend on the clip's volume.
const REL_FLOOR_DB: f32 = 50.0;
/// Absolute floor (about -66 dBFS): digital silence and hiss make no peaks.
const ABS_FLOOR: f32 = 5e-4;
/// At most this many peaks per second of audio (the strongest win).
const PEAKS_PER_SECOND: usize = 40;
const FRAMES_PER_SECOND: usize = SAMPLE_RATE / HOP; // 62

/// Each peak is paired with at most this many later peaks...
const FAN_OUT: usize = 6;
/// ...that are 1 to this many frames later (127 frames, about 2 s)...
const MAX_DT: usize = 127;
/// ...and the gap is stored in steps of this many frames (6 bits). Cutting a
/// clip at a different moment shifts where the 16 ms frames fall, so a peak
/// can land one frame earlier or later; a 2-frame step absorbs most of that.
const DT_STEP: usize = 2;

/// Never decode more than this many seconds, whatever the file claims.
const MAX_SECONDS: usize = 120;
const DECODE_TIMEOUT: Duration = Duration::from_secs(60);

/// Two clips count as "similar" when at least this many landmarks line up...
pub const MIN_ALIGNED: u32 = 8;
/// ...and they make up at least this share of the *smaller* clip's landmarks...
pub const MIN_SIMILARITY: f32 = 0.10;
/// ...or there are at least this many: unrelated clips never got above 3
/// aligned landmarks in 37,000 test pairs, so 24 is overwhelming evidence even
/// when they are a small share. (Held notes and beeps repeat the same landmark
/// over and over, which inflates the clip's size but not the matches.)
pub const STRONG_ALIGNED: u32 = 24;
/// Deltas within this many frames (±16 ms each) count as the same offset: the
/// two copies may be cut a few samples apart.
pub const OFFSET_TOLERANCE: i64 = 1;
/// A hash that appears this many times in both clips (a held note, a loop)
/// says little about alignment; such groups are skipped instead of paired up.
const MAX_GROUP_PAIRS: usize = 16;

/// A landmark: `hash << 32 | frame`. Sorting these sorts by hash, then time.
pub type Landmark = u64;

fn hash_of(l: Landmark) -> u32 {
    (l >> 32) as u32
}

fn frame_of(l: Landmark) -> u32 {
    l as u32
}

/// The Hann window of one frame.
fn hann() -> Vec<f32> {
    (0..FRAME)
        .map(|i| 0.5 - 0.5 * (std::f64::consts::TAU * i as f64 / FRAME as f64).cos() as f32)
        .collect()
}

/// Magnitude spectrogram, frame-major: `frames × BINS` values. Amplitudes are
/// scaled so a full-scale sine reads about 0.5 in its bin.
///
/// The transform is `realfft`'s real-input FFT: audio is real numbers, so it
/// needs half the work of a general complex FFT, and the plan (twiddle
/// factors, SIMD choice) is made once here and reused for every frame.
pub fn spectrogram(samples: &[f32]) -> (Vec<f32>, usize) {
    if samples.len() < FRAME {
        return (Vec::new(), 0);
    }
    let frames = (samples.len() - FRAME) / HOP + 1;
    let fft = realfft::RealFftPlanner::<f32>::new().plan_fft_forward(FRAME);
    let window = hann();
    let scale = 1.0 / (window.iter().sum::<f32>());
    let mut out = vec![0.0f32; frames * BINS];
    let mut input = fft.make_input_vec();
    let mut spectrum = fft.make_output_vec();
    let mut scratch = fft.make_scratch_vec();
    for (f, row) in out.as_chunks_mut::<BINS>().0.iter_mut().enumerate() {
        let chunk = &samples[f * HOP..f * HOP + FRAME];
        for ((x, &s), &w) in input.iter_mut().zip(chunk).zip(&window) {
            *x = s * w;
        }
        fft.process_with_scratch(&mut input, &mut spectrum, &mut scratch)
            .expect("buffers come from the plan, so their sizes match");
        for (m, c) in row.iter_mut().zip(&spectrum) {
            *m = c.norm() * scale;
        }
    }
    (out, frames)
}

/// One local maximum of the spectrogram.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Peak {
    pub frame: u32,
    pub bin: u8,
    pub mag: f32,
}

/// `dst[i] = max(dst[i], src[i])` for every `i`: the time direction of the
/// neighbourhood max is built from it. It works on fixed blocks of 8 floats: the compiler
/// turns a fixed-size block into SIMD `max` instructions on any target, while
/// a plain slice loop was vectorized on a Mac but not in the Linux container.
fn max_into(dst: &mut [f32], src: &[f32]) {
    let n = dst.len().min(src.len());
    let (dst_blocks, dst_rest) = dst[..n].as_chunks_mut::<8>();
    let (src_blocks, src_rest) = src[..n].as_chunks::<8>();
    for (d, s) in dst_blocks.iter_mut().zip(src_blocks) {
        for i in 0..8 {
            d[i] = d[i].max(s[i]);
        }
    }
    for (d, &s) in dst_rest.iter_mut().zip(src_rest) {
        *d = d.max(s);
    }
}

/// Sliding-window maximum: `dst[i]` is the maximum of `src` within `radius`
/// of `i` (van Herk / Gil-Werman): about three comparisons per element
/// however wide the window is. Per window of width `w`, the row is cut into
/// blocks of `w`; every window then covers the end of one block and the start
/// of the next, so it is the larger of a suffix maximum and a prefix maximum,
/// both computed in one sweep. `scratch` is reused between rows.
fn max_filter(src: &[f32], dst: &mut [f32], radius: usize, scratch: &mut Vec<f32>) {
    let n = src.len().min(dst.len());
    if n == 0 {
        return;
    }
    let (w, m) = (2 * radius + 1, n + 2 * radius);
    // `padded` is the row with `radius` minimum values on each side, so every
    // window is a full `w` wide and the edges need no special case.
    scratch.clear();
    scratch.resize(3 * m, f32::MIN);
    let (padded, rest) = scratch.split_at_mut(m);
    let (prefix, suffix) = rest.split_at_mut(m);
    padded[radius..radius + n].copy_from_slice(&src[..n]);
    let mut at = 0; // position inside the current block
    for j in 0..m {
        prefix[j] = if at == 0 {
            padded[j]
        } else {
            prefix[j - 1].max(padded[j])
        };
        at = if at + 1 == w { 0 } else { at + 1 };
    }
    let mut at = (m - 1) % w; // position of the last element inside its block
    for j in (0..m).rev() {
        suffix[j] = if at == w - 1 || j == m - 1 {
            padded[j]
        } else {
            suffix[j + 1].max(padded[j])
        };
        at = if at == 0 { w - 1 } else { at - 1 };
    }
    for (i, out) in dst[..n].iter_mut().enumerate() {
        *out = suffix[i].max(prefix[i + w - 1]);
    }
}

/// For every cell, the maximum of its neighbourhood (`PEAK_FREQ_RADIUS` bins,
/// `PEAK_TIME_RADIUS` frames). Separable: first along frequency (within each
/// frame), then along time (frame against frame, bin by bin).
pub fn dilate(spec: &[f32], frames: usize) -> Vec<f32> {
    let mut along_freq = vec![0.0f32; spec.len()];
    let mut scratch = Vec::new();
    for f in 0..frames {
        max_filter(
            &spec[f * BINS..(f + 1) * BINS],
            &mut along_freq[f * BINS..(f + 1) * BINS],
            PEAK_FREQ_RADIUS,
            &mut scratch,
        );
    }
    let mut dilated = vec![0.0f32; spec.len()];
    for f in 0..frames {
        let out = &mut dilated[f * BINS..(f + 1) * BINS];
        out.copy_from_slice(&along_freq[f * BINS..(f + 1) * BINS]);
        let (lo, hi) = (
            f.saturating_sub(PEAK_TIME_RADIUS),
            (f + PEAK_TIME_RADIUS + 1).min(frames),
        );
        for g in (lo..hi).filter(|&g| g != f) {
            max_into(out, &along_freq[g * BINS..(g + 1) * BINS]);
        }
    }
    dilated
}

/// Local maxima of the spectrogram, strongest `PEAKS_PER_SECOND` per second,
/// in (frame, bin) order.
pub fn find_peaks(spec: &[f32], frames: usize) -> Vec<Peak> {
    if frames == 0 {
        return Vec::new();
    }
    // A cell is a peak when it equals the maximum of its neighbourhood.
    let dilated = dilate(spec, frames);

    let loudest = spec[..].iter().copied().fold(0.0f32, f32::max);
    let floor = ABS_FLOOR.max(loudest * 10f32.powf(-REL_FLOOR_DB / 20.0));
    let mut peaks = Vec::new();
    for f in 0..frames {
        for b in MIN_BIN..BINS {
            let m = spec[f * BINS + b];
            if m >= floor && m == dilated[f * BINS + b] {
                peaks.push(Peak {
                    frame: f as u32,
                    bin: b as u8,
                    mag: m,
                });
            }
        }
    }

    // Keep the strongest few per second so a noisy clip does not drown in
    // landmarks. Sorting by (second, -magnitude, frame, bin) is deterministic.
    peaks.sort_by(|a, b| {
        let (sa, sb) = (
            a.frame as usize / FRAMES_PER_SECOND,
            b.frame as usize / FRAMES_PER_SECOND,
        );
        sa.cmp(&sb)
            .then(b.mag.total_cmp(&a.mag))
            .then(a.frame.cmp(&b.frame))
            .then(a.bin.cmp(&b.bin))
    });
    let mut kept = Vec::with_capacity(peaks.len());
    let (mut current, mut taken) = (usize::MAX, 0);
    for p in peaks {
        let second = p.frame as usize / FRAMES_PER_SECOND;
        if second != current {
            (current, taken) = (second, 0);
        }
        if taken < PEAKS_PER_SECOND {
            kept.push(p);
            taken += 1;
        }
    }
    kept.sort_by_key(|p| (p.frame, p.bin));
    kept
}

/// Pair each peak with the next few peaks within `MAX_DT` frames after it.
/// The result is sorted and has no duplicates.
pub fn landmarks_from_peaks(peaks: &[Peak]) -> Vec<Landmark> {
    let mut out = Vec::new();
    for (i, anchor) in peaks.iter().enumerate() {
        let mut paired = 0;
        for other in &peaks[i + 1..] {
            let dt = (other.frame - anchor.frame) as usize;
            if dt > MAX_DT || paired == FAN_OUT {
                break;
            }
            if dt == 0 {
                continue; // same instant: the gap would carry no information
            }
            let hash = (anchor.bin as u32) << 14 | (other.bin as u32) << 6 | (dt / DT_STEP) as u32;
            out.push((hash as u64) << 32 | anchor.frame as u64);
            paired += 1;
        }
    }
    out.sort_unstable();
    out.dedup();
    out
}

/// The fingerprint of mono samples at [`SAMPLE_RATE`] (sorted landmarks).
/// Silence, or less than one 64 ms window of audio, gives an empty fingerprint.
pub fn fingerprint(samples: &[f32]) -> Vec<Landmark> {
    let (spec, frames) = spectrogram(samples);
    landmarks_from_peaks(&find_peaks(&spec, frames))
}

/// How alike two fingerprints are.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct Match {
    /// Landmarks the two clips share at one common time offset.
    pub aligned: u32,
    /// `aligned` as a share of the smaller fingerprint, 0.0 to 1.0.
    pub similarity: f32,
}

impl Match {
    /// Is this similar enough to warn the user? Always needs a minimum number
    /// of aligned landmarks (so a 3-landmark clip cannot match by luck), and
    /// then either a decent share of the smaller clip or an overwhelming count.
    pub fn is_similar(&self) -> bool {
        self.aligned >= MIN_ALIGNED
            && (self.similarity >= MIN_SIMILARITY || self.aligned >= STRONG_ALIGNED)
    }
}

/// Compare two sorted fingerprints (see [`fingerprint`]).
///
/// Landmarks with the same hash in both clips are candidate matches; each one
/// votes for the time offset `time_in_b - time_in_a`. If the clips are copies
/// of each other, most votes land on one offset (0 for identical clips, 25
/// frames if one has 0.4 s of silence in front). The biggest group of votes
/// (allowing `OFFSET_TOLERANCE` frames of slack) is the score.
pub fn compare(a: &[Landmark], b: &[Landmark]) -> Match {
    let smaller = a.len().min(b.len());
    if smaller == 0 {
        return Match::default();
    }
    let mut offsets: Vec<i64> = Vec::new();
    let (mut i, mut j) = (0, 0);
    while i < a.len() && j < b.len() {
        let (ha, hb) = (hash_of(a[i]), hash_of(b[j]));
        if ha < hb {
            i += 1;
        } else if ha > hb {
            j += 1;
        } else {
            // Runs of equal hashes in both.
            let ei = i + a[i..].iter().take_while(|&&l| hash_of(l) == ha).count();
            let ej = j + b[j..].iter().take_while(|&&l| hash_of(l) == ha).count();
            if (ei - i) * (ej - j) <= MAX_GROUP_PAIRS {
                for &la in &a[i..ei] {
                    for &lb in &b[j..ej] {
                        offsets.push(frame_of(lb) as i64 - frame_of(la) as i64);
                    }
                }
            }
            (i, j) = (ei, ej);
        }
    }
    offsets.sort_unstable();
    // Biggest cluster: a window `2 × tolerance` wide sliding over sorted offsets.
    let (mut best, mut lo) = (0usize, 0usize);
    for hi in 0..offsets.len() {
        while offsets[hi] - offsets[lo] > 2 * OFFSET_TOLERANCE {
            lo += 1;
        }
        best = best.max(hi - lo + 1);
    }
    let aligned = best.min(smaller) as u32;
    Match {
        aligned,
        similarity: aligned as f32 / smaller as f32,
    }
}

/// Fingerprint to bytes for the database: each landmark as 8 little-endian bytes.
pub fn to_blob(fp: &[Landmark]) -> Vec<u8> {
    fp.iter().flat_map(|l| l.to_le_bytes()).collect()
}

/// The inverse of [`to_blob`]. Rejects a blob whose length is not a multiple
/// of 8, and sorts the result if the stored order is not sorted (so a damaged
/// row can never make `compare` read garbage; it just scores low).
pub fn from_blob(blob: &[u8]) -> Result<Vec<Landmark>> {
    if !blob.len().is_multiple_of(8) {
        bail!(
            "fingerprint blob is {} bytes, not a multiple of 8",
            blob.len()
        );
    }
    // The length check above leaves no remainder after the 8-byte chunks.
    let mut fp: Vec<Landmark> = blob
        .as_chunks::<8>()
        .0
        .iter()
        .map(|c| u64::from_le_bytes(*c))
        .collect();
    if !fp.is_sorted() {
        fp.sort_unstable();
    }
    Ok(fp)
}

/// Decode any audio file to mono 8 kHz `f32` samples with ffmpeg.
/// Arguments go through `Command::arg`, never a shell; at most `MAX_SECONDS`
/// are read; the process is killed if it hangs or this future is dropped.
pub async fn decode(path: &Path) -> Result<Vec<f32>> {
    let mut child = Command::new("ffmpeg")
        .args([
            "-nostdin",
            "-v",
            "error",
            "-protocol_whitelist",
            "file",
            "-i",
        ])
        .arg(path)
        .args(["-vn", "-ac", "1", "-ar"])
        .arg(SAMPLE_RATE.to_string())
        .args(["-t", &MAX_SECONDS.to_string(), "-f", "f32le", "-"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .context("could not start ffmpeg (is it installed?)")?;
    let mut stdout = child.stdout.take().context("no stdout")?;
    let mut stderr = child.stderr.take().context("no stderr")?;
    let read_all = async {
        let (mut raw, mut err) = (Vec::new(), String::new());
        // Read both pipes at once, or a chatty stderr could fill its pipe
        // and stall ffmpeg while we wait on stdout.
        let (a, b) = tokio::join!(
            stdout.read_to_end(&mut raw),
            stderr.read_to_string(&mut err)
        );
        a?;
        b?;
        let status = child.wait().await?;
        anyhow::Ok((raw, err, status))
    };
    let (raw, err, status) = tokio::time::timeout(DECODE_TIMEOUT, read_all)
        .await
        .context("ffmpeg took too long to decode")??;
    if !status.success() {
        bail!("ffmpeg failed: {}", err.trim());
    }
    Ok(samples_from_bytes(&raw))
}

/// `f32` samples from raw little-endian bytes; a trailing partial sample is
/// dropped and at most `MAX_SECONDS` are kept.
fn samples_from_bytes(raw: &[u8]) -> Vec<f32> {
    raw.as_chunks::<4>()
        .0
        .iter()
        .take(MAX_SECONDS * SAMPLE_RATE)
        .map(|c| f32::from_le_bytes(*c))
        .collect()
}

/// Fingerprint raw mono `f32le` samples at [`SAMPLE_RATE`] written by ffmpeg
/// (the job's own run; see `media::Pcm`).
pub async fn fingerprint_pcm(path: &Path) -> Result<Vec<Landmark>> {
    let raw = tokio::fs::read(path).await?;
    tokio::task::spawn_blocking(move || fingerprint(&samples_from_bytes(&raw)))
        .await
        .context("fingerprint task failed")
}

/// Fingerprint an audio file: decode with ffmpeg, then the CPU-heavy part on
/// a blocking thread, so the bot keeps answering other users meanwhile.
pub async fn fingerprint_file(path: &Path) -> Result<Vec<Landmark>> {
    let samples = decode(path).await?;
    tokio::task::spawn_blocking(move || fingerprint(&samples))
        .await
        .context("fingerprint task failed")
}

#[cfg(test)]
mod tests {
    use super::*;

    // ---- helpers ----

    /// Tiny deterministic PRNG (xorshift): same test data on every run.
    struct Rng(u64);
    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }
        /// Uniform in [0, 1).
        fn unit(&mut self) -> f32 {
            (self.next() >> 40) as f32 / (1u64 << 24) as f32
        }
    }

    /// A made-up "melody": `notes` notes of 120 ms, each a random pitch with
    /// two overtones, fading in and out. Different seeds give different clips.
    fn melody(seed: u64, notes: usize) -> Vec<f32> {
        let mut rng = Rng(seed);
        let note_len = SAMPLE_RATE * 12 / 100;
        let mut out = Vec::with_capacity(notes * note_len);
        for _ in 0..notes {
            let f = 200.0 + rng.unit() * 1800.0;
            for i in 0..note_len {
                let t = i as f32 / SAMPLE_RATE as f32;
                let env = (std::f32::consts::PI * i as f32 / note_len as f32).sin();
                let tau = std::f32::consts::TAU;
                out.push(
                    env * 0.4
                        * ((tau * f * t).sin()
                            + 0.5 * (tau * 2.0 * f * t).sin()
                            + 0.25 * (tau * 3.0 * f * t).sin()),
                );
            }
        }
        out
    }

    fn sine(freq: f32, secs: f32, amp: f32) -> Vec<f32> {
        (0..(SAMPLE_RATE as f32 * secs) as usize)
            .map(|i| amp * (std::f32::consts::TAU * freq * i as f32 / SAMPLE_RATE as f32).sin())
            .collect()
    }

    fn with_noise(samples: &[f32], amp: f32, seed: u64) -> Vec<f32> {
        let mut rng = Rng(seed);
        samples
            .iter()
            .map(|s| s + amp * (rng.unit() * 2.0 - 1.0))
            .collect()
    }

    fn peak(frame: u32, bin: u8) -> Peak {
        Peak {
            frame,
            bin,
            mag: 1.0,
        }
    }

    // ---- FFT ----

    /// The textbook definition, O(n²): the FFT must agree with it.
    fn naive_dft(x: &[f32]) -> Vec<(f32, f32)> {
        let n = x.len();
        (0..n)
            .map(|k| {
                let (mut re, mut im) = (0.0f64, 0.0f64);
                for (t, &v) in x.iter().enumerate() {
                    let a = -std::f64::consts::TAU * (k * t) as f64 / n as f64;
                    re += v as f64 * a.cos();
                    im += v as f64 * a.sin();
                }
                (re as f32, im as f32)
            })
            .collect()
    }

    #[test]
    fn spectrogram_matches_the_textbook_formula() {
        let mut rng = Rng(7);
        let x: Vec<f32> = (0..FRAME + 3 * HOP)
            .map(|_| rng.unit() * 2.0 - 1.0)
            .collect();
        let (spec, frames) = spectrogram(&x);
        assert_eq!(frames, 4);
        let window = hann();
        let scale = 1.0 / window.iter().sum::<f32>();
        for f in 0..frames {
            let windowed: Vec<f32> = (0..FRAME).map(|i| x[f * HOP + i] * window[i]).collect();
            let want = naive_dft(&windowed);
            for b in 0..BINS {
                let m = (want[b].0.hypot(want[b].1)) * scale;
                assert!((spec[f * BINS + b] - m).abs() < 1e-4, "frame {f} bin {b}");
            }
        }
    }

    #[test]
    fn spectrogram_of_a_constant_is_one_spike_at_zero_frequency() {
        let (spec, frames) = spectrogram(&vec![1.0; FRAME]);
        assert_eq!(frames, 1);
        assert!((spec[0] - 1.0).abs() < 1e-5, "DC reads 1.0: {}", spec[0]);
        // The Hann window leaks a constant into the next bin only.
        assert!(spec[2..].iter().all(|v| v.abs() < 1e-5));
    }

    // ---- spectrogram and peaks ----

    #[test]
    fn spectrogram_of_too_little_audio_is_empty() {
        assert_eq!(spectrogram(&[]).1, 0);
        assert_eq!(spectrogram(&vec![0.5; FRAME - 1]).1, 0);
        assert_eq!(spectrogram(&vec![0.5; FRAME]).1, 1);
        assert_eq!(spectrogram(&vec![0.5; FRAME + HOP]).1, 2);
        assert_eq!(spectrogram(&vec![0.5; FRAME + HOP - 1]).1, 1);
    }

    #[test]
    fn a_sine_shows_up_in_the_right_bin_with_a_known_height() {
        // 1000 Hz at 8 kHz with a 512-point FFT: bin = 1000 / (8000/512) = 64.
        let (spec, frames) = spectrogram(&sine(1000.0, 0.5, 1.0));
        assert!(frames > 10);
        let row = &spec[5 * BINS..6 * BINS];
        let (bin, mag) = row
            .iter()
            .enumerate()
            .fold((0, 0.0), |a, (i, &m)| if m > a.1 { (i, m) } else { a });
        assert_eq!(bin, 64);
        assert!(
            (mag - 0.5).abs() < 0.01,
            "a full-scale sine reads 0.5: {mag}"
        );
    }

    #[test]
    fn silence_and_faint_hiss_have_no_peaks() {
        assert!(fingerprint(&vec![0.0; SAMPLE_RATE * 2]).is_empty());
        let hiss = with_noise(&vec![0.0; SAMPLE_RATE * 2], 5e-4, 1);
        assert!(fingerprint(&hiss).is_empty(), "below the absolute floor");
    }

    #[test]
    fn peaks_are_local_maxima_of_a_single_tone() {
        let (spec, frames) = spectrogram(&sine(1000.0, 1.0, 0.8));
        let peaks = find_peaks(&spec, frames);
        assert!(!peaks.is_empty());
        assert!(
            peaks.iter().all(|p| (63..=65).contains(&p.bin)),
            "{peaks:?}"
        );
        assert!(
            peaks
                .windows(2)
                .all(|w| (w[0].frame, w[0].bin) <= (w[1].frame, w[1].bin))
        );
    }

    #[test]
    fn peaks_per_second_are_capped() {
        // White noise has a peak everywhere; the cap keeps it bounded.
        let noise = with_noise(&vec![0.0; SAMPLE_RATE * 3], 0.5, 9);
        let (spec, frames) = spectrogram(&noise);
        let peaks = find_peaks(&spec, frames);
        for second in 0..3 {
            let n = peaks
                .iter()
                .filter(|p| p.frame as usize / FRAMES_PER_SECOND == second)
                .count();
            assert!(n <= PEAKS_PER_SECOND, "second {second}: {n}");
        }
    }

    /// The first, plain version of the neighbourhood maximum: for each cell,
    /// look at every cell in the window. Slow, obviously right.
    fn dilate_reference(spec: &[f32], frames: usize) -> Vec<f32> {
        let mut out = vec![0.0f32; spec.len()];
        for f in 0..frames {
            for b in 0..BINS {
                let mut m = f32::MIN;
                for g in f.saturating_sub(PEAK_TIME_RADIUS)..(f + PEAK_TIME_RADIUS + 1).min(frames)
                {
                    for c in
                        b.saturating_sub(PEAK_FREQ_RADIUS)..(b + PEAK_FREQ_RADIUS + 1).min(BINS)
                    {
                        m = m.max(spec[g * BINS + c]);
                    }
                }
                out[f * BINS + b] = m;
            }
        }
        out
    }

    #[test]
    fn dilate_matches_the_plain_version_exactly() {
        // 0 and 1 frame, fewer than the radius, exactly the window, and longer.
        for frames in [0usize, 1, 2, 6, 7, 13, 14, 40] {
            let mut x = 0x2545F4914F6CDD1Du64;
            let spec: Vec<f32> = (0..frames * BINS)
                .map(|_| {
                    x ^= x << 13;
                    x ^= x >> 7;
                    x ^= x << 17;
                    (x >> 40) as f32 / 1000.0
                })
                .collect();
            assert_eq!(
                dilate(&spec, frames),
                dilate_reference(&spec, frames),
                "{frames} frames"
            );
        }
    }

    #[test]
    fn dilate_of_a_single_spike_fills_exactly_its_window() {
        let frames = 30;
        let mut spec = vec![0.0f32; frames * BINS];
        spec[15 * BINS + 100] = 1.0;
        let out = dilate(&spec, frames);
        for f in 0..frames {
            for b in 0..BINS {
                let inside =
                    f.abs_diff(15) <= PEAK_TIME_RADIUS && b.abs_diff(100) <= PEAK_FREQ_RADIUS;
                assert_eq!(
                    out[f * BINS + b],
                    if inside { 1.0 } else { 0.0 },
                    "({f},{b})"
                );
            }
        }
    }

    #[test]
    fn max_filter_matches_a_plain_scan_for_every_length_and_radius() {
        let mut x = 0x1234_5678_9ABC_DEF1u64;
        let mut scratch = Vec::new();
        for len in 1..40usize {
            let src: Vec<f32> = (0..len)
                .map(|_| {
                    x ^= x << 13;
                    x ^= x >> 7;
                    x ^= x << 17;
                    (x >> 44) as f32
                })
                .collect();
            for radius in 0..45usize {
                let want: Vec<f32> = (0..len)
                    .map(|i| {
                        let (lo, hi) = (i.saturating_sub(radius), (i + radius + 1).min(len));
                        src[lo..hi].iter().copied().fold(f32::MIN, f32::max)
                    })
                    .collect();
                let mut got = vec![0.0; len];
                max_filter(&src, &mut got, radius, &mut scratch);
                assert_eq!(got, want, "len {len} radius {radius}");
            }
        }
    }

    #[test]
    fn max_filter_covers_the_edges_and_radius_zero() {
        let src = [1.0, 5.0, 2.0, 3.0, 0.0];
        let mut dst = [0.0; 5];
        let mut scratch = Vec::new();
        max_filter(&src, &mut dst, 1, &mut scratch);
        assert_eq!(dst, [5.0, 5.0, 5.0, 3.0, 3.0]);
        max_filter(&src, &mut dst, 0, &mut scratch);
        assert_eq!(dst, src);
        max_filter(&src, &mut dst, 100, &mut scratch);
        assert_eq!(dst, [5.0; 5]);
        max_filter(&[], &mut [], 3, &mut scratch);
    }

    // ---- landmarks ----

    #[test]
    fn a_landmark_packs_both_frequencies_and_the_time_gap() {
        let lms = landmarks_from_peaks(&[peak(10, 40), peak(14, 90)]);
        assert_eq!(lms.len(), 1);
        let (hash, frame) = (hash_of(lms[0]), frame_of(lms[0]));
        assert_eq!(frame, 10, "time of the first peak");
        assert_eq!(hash >> 14, 40);
        assert_eq!((hash >> 6) & 0xff, 90);
        assert_eq!(hash & 0x3f, (14 - 10) / DT_STEP as u32, "gap in steps");
        assert!(hash < 1 << 22, "22 bits");
    }

    #[test]
    fn peaks_at_the_same_instant_are_not_paired() {
        assert!(landmarks_from_peaks(&[peak(5, 10), peak(5, 20)]).is_empty());
    }

    #[test]
    fn fewer_than_two_peaks_make_no_landmarks() {
        assert!(landmarks_from_peaks(&[]).is_empty());
        assert!(landmarks_from_peaks(&[peak(1, 1)]).is_empty());
    }

    #[test]
    fn each_peak_pairs_with_at_most_fan_out_later_peaks() {
        let peaks: Vec<Peak> = (0..20).map(|i| peak(i, 10 + i as u8)).collect();
        let lms = landmarks_from_peaks(&peaks);
        let from_first = lms.iter().filter(|&&l| frame_of(l) == 0).count();
        assert_eq!(from_first, FAN_OUT);
    }

    #[test]
    fn peaks_further_apart_than_max_dt_are_not_paired() {
        assert_eq!(
            landmarks_from_peaks(&[peak(0, 10), peak(MAX_DT as u32, 20)]).len(),
            1,
            "exactly MAX_DT apart"
        );
        assert!(landmarks_from_peaks(&[peak(0, 10), peak(MAX_DT as u32 + 1, 20)]).is_empty());
    }

    #[test]
    fn landmarks_are_sorted_and_unique() {
        let peaks = [peak(0, 9), peak(3, 7), peak(3, 7), peak(8, 5), peak(9, 5)];
        let lms = landmarks_from_peaks(&peaks);
        assert!(lms.windows(2).all(|w| w[0] < w[1]));
    }

    // ---- fingerprint ----

    #[test]
    fn short_or_empty_audio_has_an_empty_fingerprint() {
        assert!(fingerprint(&[]).is_empty());
        assert!(fingerprint(&[0.9; FRAME - 1]).is_empty());
    }

    #[test]
    fn a_melody_has_a_sorted_fingerprint_and_it_is_repeatable() {
        let clip = melody(1, 10);
        let fp = fingerprint(&clip);
        assert!(fp.len() > 50, "got {}", fp.len());
        assert!(fp.is_sorted());
        assert_eq!(fp, fingerprint(&clip), "same input, same output");
    }

    #[test]
    fn nan_and_infinite_samples_do_not_panic() {
        let mut clip = melody(2, 6);
        clip[100] = f32::NAN;
        clip[2000] = f32::INFINITY;
        clip[3000] = f32::NEG_INFINITY;
        let _ = fingerprint(&clip);
    }

    #[test]
    fn volume_does_not_matter() {
        let clip = melody(3, 10);
        let quiet: Vec<f32> = clip.iter().map(|s| s * 0.1).collect();
        let loud: Vec<f32> = clip.iter().map(|s| (s * 2.0).clamp(-1.0, 1.0)).collect();
        let base = fingerprint(&clip);
        assert!(compare(&base, &fingerprint(&quiet)).is_similar());
        assert!(compare(&base, &fingerprint(&loud)).is_similar());
    }

    #[test]
    fn leading_silence_and_light_noise_still_match() {
        let clip = melody(4, 10);
        let base = fingerprint(&clip);
        let mut padded = vec![0.0; SAMPLE_RATE * 2 / 5]; // 0.4 s
        padded.extend(&clip);
        let m = compare(&base, &fingerprint(&padded));
        assert!(m.is_similar(), "{m:?}");
        let noisy = compare(&base, &fingerprint(&with_noise(&clip, 0.01, 5)));
        assert!(noisy.is_similar(), "{noisy:?}");
    }

    #[test]
    fn an_excerpt_matches_the_whole_clip() {
        let clip = melody(5, 20); // 2.4 s
        let excerpt = &clip[SAMPLE_RATE / 2..SAMPLE_RATE * 3 / 2]; // 1 s from the middle
        let m = compare(&fingerprint(&clip), &fingerprint(excerpt));
        assert!(m.is_similar(), "{m:?}");
        assert!(m.similarity > 0.5, "an excerpt is mostly contained: {m:?}");
    }

    #[test]
    fn different_melodies_do_not_match() {
        let a = fingerprint(&melody(10, 12));
        for seed in 11..21 {
            let b = fingerprint(&melody(seed, 12));
            let m = compare(&a, &b);
            assert!(!m.is_similar(), "seed {seed}: {m:?}");
        }
    }

    #[test]
    fn the_same_notes_in_a_different_order_do_not_match() {
        let clip = melody(30, 12);
        let note = clip.len() / 12;
        let mut shuffled = Vec::new();
        for i in (0..12).rev() {
            shuffled.extend(&clip[i * note..(i + 1) * note]);
        }
        let m = compare(&fingerprint(&clip), &fingerprint(&shuffled));
        assert!(!m.is_similar(), "{m:?}");
    }

    // ---- compare ----

    fn lm(hash: u32, frame: u32) -> Landmark {
        (hash as u64) << 32 | frame as u64
    }

    #[test]
    fn identical_fingerprints_score_one() {
        let fp: Vec<Landmark> = (0..40).map(|i| lm(i * 3, i * 2)).collect();
        let m = compare(&fp, &fp);
        assert_eq!(m.aligned, 40);
        assert_eq!(m.similarity, 1.0);
        assert!(m.is_similar());
    }

    #[test]
    fn nothing_to_compare_means_no_match() {
        let fp = vec![lm(1, 1); 1];
        assert_eq!(compare(&[], &[]), Match::default());
        assert_eq!(compare(&fp, &[]), Match::default());
        assert_eq!(compare(&[], &fp), Match::default());
        assert!(!Match::default().is_similar());
    }

    #[test]
    fn a_constant_shift_still_aligns() {
        let a: Vec<Landmark> = (0..30).map(|i| lm(i * 5, i * 3)).collect();
        let b: Vec<Landmark> = a.iter().map(|&l| l + 25).collect(); // 25 frames later
        assert_eq!(compare(&a, &b).aligned, 30);
        assert_eq!(compare(&b, &a).aligned, 30, "and the other way round");
    }

    #[test]
    fn shared_hashes_at_random_times_do_not_align() {
        let a: Vec<Landmark> = (0..30).map(|i| lm(i * 5, i * 3)).collect();
        // Same hashes, but each at an unrelated, widely spread time.
        let b: Vec<Landmark> = (0..30).map(|i| lm(i * 5, (i * i * 37) % 1000)).collect();
        let m = compare(&a, &b);
        assert!(m.aligned < 8, "{m:?}");
        assert!(!m.is_similar());
    }

    #[test]
    fn one_frame_of_jitter_is_tolerated_but_three_is_not() {
        let a: Vec<Landmark> = (0..20).map(|i| lm(i, 10 + i)).collect();
        let jitter = |j: [i64; 3]| -> Vec<Landmark> {
            let mut b: Vec<Landmark> = a
                .iter()
                .enumerate()
                .map(|(i, &l)| (l as i64 + j[i % 3]) as u64)
                .collect();
            b.sort_unstable();
            b
        };
        assert_eq!(compare(&a, &jitter([0, 1, -1])).aligned, 20);
        assert!(compare(&a, &jitter([0, 3, -3])).aligned < 20);
    }

    #[test]
    fn a_short_clip_inside_a_long_one_scores_against_the_short_one() {
        let long: Vec<Landmark> = (0..200).map(|i| lm(i * 7, i)).collect();
        let short = long[50..70].to_vec();
        let m = compare(&long, &short);
        assert_eq!(m.aligned, 20);
        assert_eq!(m.similarity, 1.0, "share of the smaller one");
    }

    #[test]
    fn compare_is_symmetric() {
        let a = fingerprint(&melody(40, 12));
        let b = fingerprint(&melody(40, 8));
        assert_eq!(compare(&a, &b), compare(&b, &a));
    }

    #[test]
    fn a_hash_repeated_everywhere_is_ignored() {
        // 5 x 5 = 25 pairs of the same hash: more than MAX_GROUP_PAIRS.
        let a: Vec<Landmark> = (0..5).map(|i| lm(9, i * 10)).collect();
        let b: Vec<Landmark> = (0..5).map(|i| lm(9, i * 10)).collect();
        assert_eq!(compare(&a, &b).aligned, 0);
        // A small repeat is fine: 2 x 2 = 4 pairs.
        let c = [lm(9, 0), lm(9, 10)];
        assert_eq!(compare(&c, &c).aligned, 2);
    }

    #[test]
    fn aligned_never_exceeds_the_smaller_fingerprint() {
        // Two copies of a hash in `a` both match one in `b`: the votes
        // (2) must not exceed b's size (1).
        let a = [lm(5, 4), lm(5, 5)];
        let b = [lm(5, 4)];
        let m = compare(&a, &b);
        assert!(m.aligned <= 1 && m.similarity <= 1.0, "{m:?}");
    }

    #[test]
    fn the_thresholds_are_inclusive_at_the_edge() {
        let at = |aligned, similarity| {
            Match {
                aligned,
                similarity,
            }
            .is_similar()
        };
        assert!(at(MIN_ALIGNED, MIN_SIMILARITY));
        assert!(
            !at(MIN_ALIGNED - 1, 1.0),
            "too few landmarks, however similar"
        );
        assert!(
            !at(STRONG_ALIGNED - 1, MIN_SIMILARITY - 0.01),
            "big clip, tiny share, not enough landmarks"
        );
        assert!(
            at(STRONG_ALIGNED, 0.01),
            "a lot of aligned landmarks is enough, whatever the share"
        );
        assert!(at(500, 1.0));
    }

    // ---- blob ----

    #[test]
    fn blobs_round_trip() {
        let fp = fingerprint(&melody(50, 8));
        let blob = to_blob(&fp);
        assert_eq!(blob.len(), fp.len() * 8);
        assert_eq!(from_blob(&blob).unwrap(), fp);
        assert_eq!(from_blob(&to_blob(&[])).unwrap(), Vec::<Landmark>::new());
    }

    #[test]
    fn a_blob_of_the_wrong_size_is_rejected() {
        for len in [1, 7, 9, 15] {
            assert!(from_blob(&vec![0; len]).is_err(), "{len} bytes");
        }
    }

    #[test]
    fn an_unsorted_blob_is_sorted_on_load() {
        let blob = to_blob(&[9, 3, 5]);
        assert_eq!(from_blob(&blob).unwrap(), vec![3, 5, 9]);
    }

    #[test]
    fn landmarks_use_the_full_64_bits() {
        let big = lm((1 << 22) - 1, u32::MAX);
        assert_eq!(from_blob(&to_blob(&[big])).unwrap(), vec![big]);
        assert_eq!(frame_of(big), u32::MAX);
        assert_eq!(hash_of(big), (1 << 22) - 1);
    }

    // ---- real ffmpeg ----
    // These call the real binary (installed in CI too).

    /// Write mono 16-bit PCM as a WAV file (44-byte header, then samples).
    fn write_wav(path: &Path, samples: &[f32]) {
        let data: Vec<u8> = samples
            .iter()
            .flat_map(|s| ((s.clamp(-1.0, 1.0) * 32767.0) as i16).to_le_bytes())
            .collect();
        let mut wav = Vec::new();
        wav.extend(b"RIFF");
        wav.extend((36 + data.len() as u32).to_le_bytes());
        wav.extend(b"WAVEfmt ");
        wav.extend(16u32.to_le_bytes());
        wav.extend(1u16.to_le_bytes()); // PCM
        wav.extend(1u16.to_le_bytes()); // mono
        wav.extend((SAMPLE_RATE as u32).to_le_bytes());
        wav.extend((SAMPLE_RATE as u32 * 2).to_le_bytes());
        wav.extend(2u16.to_le_bytes());
        wav.extend(16u16.to_le_bytes());
        wav.extend(b"data");
        wav.extend((data.len() as u32).to_le_bytes());
        wav.extend(data);
        std::fs::write(path, wav).unwrap();
    }

    fn ffmpeg(args: &[&str]) {
        let out = std::process::Command::new("ffmpeg")
            .args(["-nostdin", "-y", "-v", "error"])
            .args(args)
            .output()
            .expect("ffmpeg must be installed to run these tests");
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    #[tokio::test]
    async fn decode_gives_mono_8k_samples() {
        let dir = tempfile::tempdir().unwrap();
        let wav = dir.path().join("a.wav");
        write_wav(&wav, &sine(440.0, 1.0, 0.5));
        let samples = decode(&wav).await.unwrap();
        assert!(
            (samples.len() as i64 - SAMPLE_RATE as i64).abs() < 100,
            "{}",
            samples.len()
        );
        assert!(samples.iter().any(|s| s.abs() > 0.3));
    }

    #[tokio::test]
    async fn the_same_clip_in_other_formats_still_matches() {
        let dir = tempfile::tempdir().unwrap();
        let p = |n: &str| dir.path().join(n);
        let clip = melody(60, 20);
        write_wav(&p("a.wav"), &clip);
        ffmpeg(&[
            "-i",
            p("a.wav").to_str().unwrap(),
            "-c:a",
            "libopus",
            "-b:a",
            "24k",
            p("a.ogg").to_str().unwrap(),
        ]);
        ffmpeg(&[
            "-i",
            p("a.wav").to_str().unwrap(),
            "-c:a",
            "libmp3lame",
            "-b:a",
            "64k",
            p("a.mp3").to_str().unwrap(),
        ]);
        write_wav(&p("other.wav"), &melody(61, 20));

        let wav = fingerprint_file(&p("a.wav")).await.unwrap();
        assert!(wav.len() > 50);
        for name in ["a.ogg", "a.mp3"] {
            let m = compare(&wav, &fingerprint_file(&p(name)).await.unwrap());
            assert!(m.is_similar(), "{name}: {m:?}");
        }
        let other = fingerprint_file(&p("other.wav")).await.unwrap();
        assert!(!compare(&wav, &other).is_similar());
    }

    #[tokio::test]
    async fn silence_decodes_to_an_empty_fingerprint_without_error() {
        let dir = tempfile::tempdir().unwrap();
        let wav = dir.path().join("s.wav");
        write_wav(&wav, &vec![0.0; SAMPLE_RATE]);
        assert!(fingerprint_file(&wav).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_missing_or_non_audio_file_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        assert!(
            fingerprint_file(&dir.path().join("nope.wav"))
                .await
                .is_err()
        );
        let text = dir.path().join("notes.txt");
        std::fs::write(&text, "this is not audio").unwrap();
        assert!(fingerprint_file(&text).await.is_err());
        let empty = dir.path().join("empty.wav");
        std::fs::write(&empty, "").unwrap();
        assert!(fingerprint_file(&empty).await.is_err());
    }

    #[tokio::test]
    async fn a_file_name_that_looks_like_an_option_is_not_one() {
        // Passed with `.arg(path)` after `-i`, so a name starting with "-" is
        // just a name (and here, a missing file), never a flag.
        let dir = tempfile::tempdir().unwrap();
        let tricky = dir.path().join("-f.wav");
        write_wav(&tricky, &sine(500.0, 0.5, 0.5));
        assert!(!decode(&tricky).await.unwrap().is_empty());
    }
}
