//! Audio processing with the `ffmpeg` / `ffprobe` binaries.
//!
//! - `probe`: duration + audio codec of any input.
//! - `extract_original`: keep the original audio, minus video, in a `.mka`
//!   (Matroska audio accepts any codec). Already-compressed audio (mp3, aac,
//!   opus...) is stream-copied: no re-encode, no quality loss. Uncompressed PCM
//!   (wav) is turned into FLAC: lossless and about half the size. Given a
//!   `Cut`, only that slice is kept (see `extract_original` for how it's cut).
//! - `extract_original_and_voice`: the same, plus a mono 48 kHz Opus OGG (the
//!   format Telegram voice messages need) from the same ffmpeg run.
//!
//! Arguments are passed with `Command::arg`, never through a shell, so a weird
//! file name can't inject commands. Every run has a timeout and is killed if
//! it's dropped.

use std::{path::Path, process::Stdio, time::Duration};

use anyhow::{Context, Result, bail};
use tokio::process::Command;

/// Uploads are untrusted. Some formats (playlists like HLS, concat lists) can
/// point ffmpeg at other files or URLs. ffmpeg's defaults already refuse the
/// cases tested below; this whitelist is an extra layer in case a future
/// ffmpeg or an odd demuxer is more permissive.
const LOCAL_FILES_ONLY: [&str; 2] = ["-protocol_whitelist", "file"];

const TIMEOUT: Duration = Duration::from_secs(120);

#[derive(Debug, Clone, PartialEq)]
pub struct Probe {
    pub duration_secs: f64,
    pub audio_codec: String,
}

pub async fn probe(input: &Path) -> Result<Probe> {
    let out = run(Command::new("ffprobe")
        .args(["-v", "error", "-select_streams", "a:0"])
        .args(LOCAL_FILES_ONLY)
        .args(["-show_entries", "stream=codec_name:format=duration"])
        .args(["-of", "default=noprint_wrappers=1"])
        .arg(input))
    .await?;
    parse_probe(&out)
}

/// ffprobe prints lines like `codec_name=aac` and `duration=3.20`.
fn parse_probe(out: &str) -> Result<Probe> {
    let mut codec = None;
    let mut duration = None;
    for line in out.lines() {
        match line.split_once('=') {
            // First value wins: `-select_streams a:0` means only that stream should print.
            Some(("codec_name", v)) if codec.is_none() && !v.trim().is_empty() => {
                codec = Some(v.trim().to_string());
            }
            // "N/A", "inf" and "nan" all parse or fail oddly: only real, finite times count.
            Some(("duration", v)) if duration.is_none() => {
                duration = v
                    .trim()
                    .parse::<f64>()
                    .ok()
                    .filter(|d| d.is_finite() && *d >= 0.0);
            }
            _ => {}
        }
    }
    let audio_codec = codec.context("no audio stream found")?;
    let duration_secs = duration.context("could not read the duration")?;
    Ok(Probe {
        duration_secs,
        audio_codec,
    })
}

/// Is a clip longer than the limit? Telegram rounds durations to whole seconds
/// and ffprobe doesn't, so allow half a second of slack: a 20.3 s clip that
/// Telegram calls "20 s" must not pass one check and fail the other.
pub fn too_long(duration_secs: f64, max_secs: u32) -> bool {
    // NaN compares false with everything, so treat it as too long explicitly.
    duration_secs.is_nan() || duration_secs > max_secs as f64 + 0.5
}

/// Is this codec uncompressed (so worth turning into FLAC)?
pub fn is_uncompressed(codec: &str) -> bool {
    codec.starts_with("pcm_")
}

/// A slice of the input to keep: where to start and how long, in seconds.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Cut {
    pub start_secs: f64,
    pub length_secs: f64,
}

/// The `-c:a ...` arguments for the stored original: copy the audio untouched,
/// except that uncompressed PCM becomes FLAC (lossless, about half the size).
/// FLAC slices are re-encoded to FLAC too: its frames are ~90 ms long, too
/// coarse for an exact copy cut.
pub fn original_codec_args(codec: &str, sliced: bool) -> &'static [&'static str] {
    if is_uncompressed(codec) || (sliced && codec == "flac") {
        &["-c:a", "flac"]
    } else {
        &["-c:a", "copy"]
    }
}

/// `-ss`/`-t` for one output. Output options apply to the NEXT output file
/// only, so with two outputs they must be repeated for each.
fn cut_args(cmd: &mut Command, cut: Option<Cut>) {
    if let Some(cut) = cut {
        // These go AFTER `-i` (cutting the output) on purpose. Measured with
        // 10 s files cut at 2.3 s for 3 s: with `-ss` before `-i`, stream copy
        // seeks to the nearest page/keyframe, which made Opus 0.3 s too long
        // and an MP4 with video 4 s too long. Cutting the output instead reads
        // from the start (cheap: uploads are at most 20 MB) and drops packets
        // exactly, so the result is within one packet (about 20-40 ms) of the
        // request, still without re-encoding. Opus voice notes stay Opus.
        cmd.arg("-ss")
            .arg(format!("{:.3}", cut.start_secs))
            .arg("-t")
            .arg(format!("{:.3}", cut.length_secs));
    }
}

/// Output 1: the original audio (first audio stream, no video) as `.mka`.
fn original_output(cmd: &mut Command, output: &Path, codec: &str, cut: Option<Cut>) {
    cut_args(cmd, cut);
    cmd.args(["-map", "0:a:0", "-vn", "-sn", "-dn"])
        .args(original_codec_args(codec, cut.is_some()))
        .arg(output);
}

/// Output 2: mono 48 kHz Opus in OGG, the format Telegram voice messages need.
fn voice_output(cmd: &mut Command, output: &Path, cut: Option<Cut>) {
    cut_args(cmd, cut);
    cmd.args(["-map", "0:a:0", "-vn", "-ac", "1", "-ar", "48000"])
        .args(["-c:a", "libopus", "-b:a", "64k", "-f", "ogg"])
        .arg(output);
}

fn ffmpeg_input(input: &Path) -> Command {
    let mut cmd = Command::new("ffmpeg");
    cmd.args(["-nostdin", "-y", "-v", "error", "-threads", "1"])
        .args(LOCAL_FILES_ONLY)
        .arg("-i")
        .arg(input);
    cmd
}

/// A third output of the same ffmpeg run: raw mono `f32` samples at `rate` Hz,
/// the input of the fingerprint. Decoding for it costs a few milliseconds
/// inside a run that already decodes; a separate ffmpeg process costs 30 ms
/// of CPU just to start.
#[derive(Clone, Copy)]
pub struct Pcm<'a> {
    pub path: &'a Path,
    pub rate: u32,
}

/// Output 3: mono raw `f32le` samples (see [`Pcm`]).
fn pcm_output(cmd: &mut Command, pcm: Pcm<'_>, cut: Option<Cut>) {
    cut_args(cmd, cut);
    cmd.args(["-map", "0:a:0", "-vn", "-ac", "1", "-ar"])
        .arg(pcm.rate.to_string())
        .args(["-f", "f32le"])
        .arg(pcm.path);
}

/// One ffmpeg run that writes the original, the voice if a path is given, and
/// the fingerprint samples if `pcm` is given. If the run fails *with* the
/// samples output, it is repeated without it (the fingerprint is a courtesy
/// and must never make an otherwise good sound fail); the answer says
/// whether the samples were written.
async fn extract(
    input: &Path,
    original: &Path,
    voice: Option<&Path>,
    codec: &str,
    cut: Option<Cut>,
    pcm: Option<Pcm<'_>>,
) -> Result<bool> {
    let build = |with_pcm: Option<Pcm<'_>>| {
        let mut cmd = ffmpeg_input(input);
        original_output(&mut cmd, original, codec, cut);
        if let Some(voice) = voice {
            voice_output(&mut cmd, voice, cut);
        }
        if let Some(pcm) = with_pcm {
            pcm_output(&mut cmd, pcm, cut);
        }
        cmd
    };
    if pcm.is_some() {
        match run(&mut build(pcm)).await {
            Ok(_) => return Ok(true),
            // Trying again would only wait another full timeout.
            Err(e) if e.downcast_ref::<tokio::time::error::Elapsed>().is_some() => return Err(e),
            Err(e) => log::info!("ffmpeg failed with the samples output, retrying without: {e:#}"),
        }
    }
    run(&mut build(None)).await?;
    Ok(false)
}

/// Write the first audio stream of `input` to `output` (a `.mka` path),
/// optionally only the slice `cut`. (The bot itself uses [`extract_for_job`];
/// this and the next are the plain forms the tests and `examples/perf.rs` use.)
#[cfg_attr(not(test), allow(dead_code))]
pub async fn extract_original(
    input: &Path,
    output: &Path,
    codec: &str,
    cut: Option<Cut>,
) -> Result<()> {
    extract(input, output, None, codec, cut, None).await?;
    Ok(())
}

/// The original (`.mka`) AND the OGG/Opus voice in ONE ffmpeg run with two
/// outputs. Each ffmpeg start costs about 30 ms of CPU (loading its libraries,
/// opening and demuxing the input), so doing both in one run saves a whole
/// process per job. Both outputs get the same `cut`, taken from `input`.
#[cfg_attr(not(test), allow(dead_code))]
pub async fn extract_original_and_voice(
    input: &Path,
    original: &Path,
    voice: &Path,
    codec: &str,
    cut: Option<Cut>,
) -> Result<()> {
    extract(input, original, Some(voice), codec, cut, None).await?;
    Ok(())
}

/// What a job runs: the original, the voice (`None` when a voice message is
/// resent by `file_id`) and the fingerprint samples, in one ffmpeg run.
/// Returns whether the samples were written (see [`extract`]).
pub async fn extract_for_job(
    input: &Path,
    original: &Path,
    voice: Option<&Path>,
    codec: &str,
    cut: Option<Cut>,
    pcm: Pcm<'_>,
) -> Result<bool> {
    extract(input, original, voice, codec, cut, Some(pcm)).await
}

/// Convert anything with audio into an OGG/Opus voice file. The bot itself
/// now makes the voice together with the original; this single-output form
/// stays as the simple reference the tests compare against.
#[cfg(test)]
pub async fn to_voice(input: &Path, output: &Path) -> Result<()> {
    let mut cmd = ffmpeg_input(input);
    voice_output(&mut cmd, output, None);
    run(&mut cmd).await?;
    Ok(())
}

/// Run a command with a timeout and return its stdout, or an error with stderr.
async fn run(cmd: &mut Command) -> Result<String> {
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let program = cmd.as_std().get_program().to_string_lossy().into_owned();
    let output = tokio::time::timeout(TIMEOUT, cmd.output())
        .await
        .with_context(|| format!("{program} took too long"))?
        .with_context(|| format!("could not start {program} (is it installed?)"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        bail!("{program} failed: {}", stderr.trim());
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    // ---- parse_probe / is_uncompressed (pure) ----

    #[test]
    fn clip_length_limit_has_half_a_second_of_slack() {
        assert!(!too_long(20.0, 20));
        assert!(
            !too_long(20.5, 20),
            "Telegram would call this 20 s or 21 s; accept"
        );
        assert!(too_long(20.51, 20));
        assert!(too_long(21.0, 20));
        assert!(!too_long(0.0, 20));
        assert!(too_long(1.0, 0), "a limit of 0 rejects real clips");
        assert!(too_long(f64::NAN, 20), "unknown length is never accepted");
        assert!(too_long(f64::INFINITY, 20));
    }

    #[test]
    fn parses_probe_output() {
        let p = parse_probe("codec_name=aac\nduration=3.250000\n").unwrap();
        assert_eq!(
            p,
            Probe {
                duration_secs: 3.25,
                audio_codec: "aac".into()
            }
        );
        assert!(parse_probe("duration=1.0\n").is_err(), "no audio stream");
    }

    #[test]
    fn probe_output_order_does_not_matter() {
        let p = parse_probe("duration=2.5\ncodec_name=mp3\n").unwrap();
        assert_eq!(
            p,
            Probe {
                duration_secs: 2.5,
                audio_codec: "mp3".into()
            }
        );
    }

    #[test]
    fn probe_output_with_crlf_and_padding() {
        let p = parse_probe("codec_name=opus\r\nduration=0.5\r\n").unwrap();
        assert_eq!(
            p,
            Probe {
                duration_secs: 0.5,
                audio_codec: "opus".into()
            }
        );
        let p = parse_probe("  codec_name=opus  \n duration = 1\n");
        // Keys with stray spaces are not ffprobe output: treated as unknown lines.
        assert!(p.is_err());
        let p = parse_probe("codec_name= opus \nduration= 1.5 \n").unwrap();
        assert_eq!(p.audio_codec, "opus");
        assert_eq!(p.duration_secs, 1.5);
    }

    #[test]
    fn probe_output_without_trailing_newline() {
        assert!(parse_probe("codec_name=aac\nduration=1").is_ok());
    }

    #[test]
    fn probe_output_ignores_extra_and_unrelated_lines() {
        let out = "something odd\n\nbit_rate=128000\ncodec_name=aac\nnot a pair\nduration=3.0\nfoo=bar=baz\n";
        let p = parse_probe(out).unwrap();
        assert_eq!(
            p,
            Probe {
                duration_secs: 3.0,
                audio_codec: "aac".into()
            }
        );
    }

    #[test]
    fn probe_output_missing_duration_is_an_error() {
        let e = parse_probe("codec_name=aac\n").unwrap_err().to_string();
        assert!(e.contains("duration"), "{e}");
    }

    #[test]
    fn probe_output_with_na_duration_is_an_error() {
        // ffprobe prints N/A for streams it can't time (e.g. raw, truncated files).
        let e = parse_probe("codec_name=aac\nduration=N/A\n")
            .unwrap_err()
            .to_string();
        assert!(e.contains("duration"), "{e}");
    }

    #[test]
    fn probe_output_with_garbage_duration_is_an_error() {
        for bad in ["", "abc", "1,5", "1.2.3", "--1"] {
            assert!(
                parse_probe(&format!("codec_name=aac\nduration={bad}\n")).is_err(),
                "{bad:?}"
            );
        }
    }

    #[test]
    fn probe_output_with_non_finite_or_negative_duration_is_an_error() {
        // "inf" and "NaN" parse as f64; NaN would sail past any `> max` length check.
        for bad in ["inf", "-inf", "NaN", "nan", "-1.0", "-0.5"] {
            assert!(
                parse_probe(&format!("codec_name=aac\nduration={bad}\n")).is_err(),
                "{bad:?}"
            );
        }
    }

    #[test]
    fn probe_output_accepts_zero_and_scientific_durations() {
        assert_eq!(
            parse_probe("codec_name=aac\nduration=0.000000\n")
                .unwrap()
                .duration_secs,
            0.0
        );
        assert_eq!(
            parse_probe("codec_name=aac\nduration=1e2\n")
                .unwrap()
                .duration_secs,
            100.0
        );
    }

    #[test]
    fn probe_output_empty_or_blank_is_an_error() {
        assert!(parse_probe("").is_err());
        assert!(parse_probe("\n\n").is_err());
    }

    #[test]
    fn probe_output_with_empty_codec_name_is_no_audio() {
        let e = parse_probe("codec_name=\nduration=1.0\n")
            .unwrap_err()
            .to_string();
        assert!(e.contains("no audio"), "{e}");
    }

    #[test]
    fn probe_output_with_several_codec_lines_uses_the_first() {
        let p = parse_probe("codec_name=mp3\ncodec_name=aac\nduration=1.0\n").unwrap();
        assert_eq!(p.audio_codec, "mp3");
    }

    #[test]
    fn probe_output_with_several_duration_lines_uses_the_first() {
        let p = parse_probe("codec_name=mp3\nduration=1.0\nduration=9.0\n").unwrap();
        assert_eq!(p.duration_secs, 1.0);
    }

    #[test]
    fn probe_keys_must_match_exactly() {
        // "codec_name_extra" or "codec_type" must not be mistaken for the codec.
        assert!(parse_probe("codec_type=audio\nduration=1.0\n").is_err());
        assert!(parse_probe("codec_name_x=aac\nduration=1.0\n").is_err());
        assert!(parse_probe("CODEC_NAME=aac\nduration=1.0\n").is_err());
    }

    #[test]
    fn uncompressed_means_pcm_family() {
        for c in ["pcm_s16le", "pcm_s24be", "pcm_f32le", "pcm_u8", "pcm_alaw"] {
            assert!(is_uncompressed(c), "{c}");
        }
    }

    #[test]
    fn compressed_or_odd_codecs_are_not_uncompressed() {
        for c in [
            "mp3",
            "aac",
            "opus",
            "vorbis",
            "flac",
            "alac",
            "wavpack",
            "adpcm_ima_wav",
            "",
        ] {
            assert!(!is_uncompressed(c), "{c:?}");
        }
        // ffprobe always prints lowercase; anything else is not trusted as PCM.
        assert!(!is_uncompressed("PCM_S16LE"));
        assert!(!is_uncompressed(" pcm_s16le"));
        assert!(!is_uncompressed("pcm"), "needs the underscore");
    }

    // ---- real ffmpeg / ffprobe ----
    // The tests below call the real binaries (installed in CI too).

    /// Make a test input with ffmpeg's built-in tone generator (3 s by default).
    async fn make_input(dir: &Path, name: &str, extra: &[&str]) -> PathBuf {
        let path = dir.join(name);
        run(Command::new("ffmpeg")
            .args(["-nostdin", "-y", "-v", "error"])
            .args(["-f", "lavfi", "-i", "sine=frequency=440:duration=3"])
            .args(extra)
            .arg(&path))
        .await
        .unwrap();
        path
    }

    /// Like `make_input` but with no audio at all: a silent-film clip.
    async fn make_video_only(dir: &Path, name: &str) -> PathBuf {
        let path = dir.join(name);
        run(Command::new("ffmpeg")
            .args(["-nostdin", "-y", "-v", "error"])
            .args([
                "-f",
                "lavfi",
                "-i",
                "color=c=red:s=64x64:d=1",
                "-c:v",
                "ffv1",
            ])
            .arg(&path))
        .await
        .unwrap();
        path
    }

    async fn has_video(path: &Path) -> bool {
        let out = run(Command::new("ffprobe")
            .args([
                "-v",
                "error",
                "-select_streams",
                "v",
                "-show_entries",
                "stream=index",
            ])
            .args(["-of", "csv=p=0"])
            .arg(path))
        .await
        .unwrap();
        !out.trim().is_empty()
    }

    /// One stream property of the first audio stream, e.g. "channels" or "sample_rate".
    async fn audio_prop(path: &Path, prop: &str) -> String {
        run(Command::new("ffprobe")
            .args(["-v", "error", "-select_streams", "a:0"])
            .args(["-show_entries", &format!("stream={prop}"), "-of", "csv=p=0"])
            .arg(path))
        .await
        .unwrap()
        .trim()
        .to_string()
    }

    #[tokio::test]
    async fn wav_becomes_smaller_flac_and_voice_is_opus() {
        let dir = tempfile::tempdir().unwrap();
        let wav = make_input(dir.path(), "in.wav", &[]).await;
        let p = probe(&wav).await.unwrap();
        assert!(is_uncompressed(&p.audio_codec), "{}", p.audio_codec);
        assert!((p.duration_secs - 3.0).abs() < 0.1);

        let original = dir.path().join("orig.mka");
        extract_original(&wav, &original, &p.audio_codec, None)
            .await
            .unwrap();
        assert_eq!(probe(&original).await.unwrap().audio_codec, "flac");
        let (wav_len, mka_len) = (
            wav.metadata().unwrap().len(),
            original.metadata().unwrap().len(),
        );
        assert!(
            mka_len < wav_len,
            "flac {mka_len} should beat wav {wav_len}"
        );

        let voice = dir.path().join("voice.ogg");
        to_voice(&original, &voice).await.unwrap();
        let v = probe(&voice).await.unwrap();
        assert_eq!(v.audio_codec, "opus");
        assert!((v.duration_secs - 3.0).abs() < 0.1);
    }

    #[tokio::test]
    async fn compressed_audio_is_copied_not_reencoded() {
        let dir = tempfile::tempdir().unwrap();
        let ogg = make_input(dir.path(), "in.ogg", &["-c:a", "libopus", "-b:a", "32k"]).await;
        let original = dir.path().join("orig.mka");
        extract_original(&ogg, &original, "opus", None)
            .await
            .unwrap();
        assert_eq!(probe(&original).await.unwrap().audio_codec, "opus");
    }

    #[tokio::test]
    async fn mp3_is_copied_and_stays_mp3() {
        let dir = tempfile::tempdir().unwrap();
        let mp3 = make_input(dir.path(), "in.mp3", &["-c:a", "libmp3lame", "-b:a", "64k"]).await;
        let p = probe(&mp3).await.unwrap();
        assert_eq!(p.audio_codec, "mp3");
        assert!(!is_uncompressed(&p.audio_codec));

        let original = dir.path().join("orig.mka");
        extract_original(&mp3, &original, &p.audio_codec, None)
            .await
            .unwrap();
        let o = probe(&original).await.unwrap();
        assert_eq!(
            o.audio_codec, "mp3",
            "must not be re-encoded to something else"
        );
        assert!((o.duration_secs - p.duration_secs).abs() < 0.1);
    }

    #[tokio::test]
    async fn flac_input_is_copied_as_flac() {
        let dir = tempfile::tempdir().unwrap();
        let flac = make_input(dir.path(), "in.flac", &[]).await;
        let p = probe(&flac).await.unwrap();
        assert_eq!(p.audio_codec, "flac");
        let original = dir.path().join("orig.mka");
        extract_original(&flac, &original, &p.audio_codec, None)
            .await
            .unwrap();
        assert_eq!(probe(&original).await.unwrap().audio_codec, "flac");
    }

    #[tokio::test]
    async fn video_track_is_dropped() {
        let dir = tempfile::tempdir().unwrap();
        // A tiny video with the tone as its audio track.
        let mkv = make_input(
            dir.path(),
            "in.mkv",
            &[
                "-f",
                "lavfi",
                "-i",
                "color=c=red:s=64x64:d=3",
                "-c:a",
                "libopus",
                "-c:v",
                "ffv1",
            ],
        )
        .await;
        assert!(has_video(&mkv).await);

        let p = probe(&mkv).await.unwrap();
        let original = dir.path().join("orig.mka");
        extract_original(&mkv, &original, &p.audio_codec, None)
            .await
            .unwrap();
        assert!(!has_video(&original).await);
        assert_eq!(probe(&original).await.unwrap().audio_codec, "opus");
    }

    #[tokio::test]
    async fn voice_from_a_video_has_no_video_track() {
        let dir = tempfile::tempdir().unwrap();
        let mkv = make_input(
            dir.path(),
            "in.mkv",
            &[
                "-f",
                "lavfi",
                "-i",
                "color=c=red:s=64x64:d=3",
                "-c:a",
                "libopus",
                "-c:v",
                "ffv1",
            ],
        )
        .await;
        let voice = dir.path().join("voice.ogg");
        to_voice(&mkv, &voice).await.unwrap();
        assert!(!has_video(&voice).await);
        assert_eq!(probe(&voice).await.unwrap().audio_codec, "opus");
    }

    #[tokio::test]
    async fn very_short_clip_survives_the_whole_pipeline() {
        let dir = tempfile::tempdir().unwrap();
        let wav = make_input(dir.path(), "tiny.wav", &["-t", "0.1"]).await;
        let p = probe(&wav).await.unwrap();
        assert!((p.duration_secs - 0.1).abs() < 0.02, "{}", p.duration_secs);

        let original = dir.path().join("orig.mka");
        extract_original(&wav, &original, &p.audio_codec, None)
            .await
            .unwrap();
        let voice = dir.path().join("voice.ogg");
        to_voice(&original, &voice).await.unwrap();
        let v = probe(&voice).await.unwrap();
        assert_eq!(v.audio_codec, "opus");
        // Opus works in 20 ms frames, so allow a frame or two of padding.
        assert!((v.duration_secs - 0.1).abs() < 0.1, "{}", v.duration_secs);
    }

    #[tokio::test]
    async fn stereo_44k_input_becomes_mono_48k_voice() {
        let dir = tempfile::tempdir().unwrap();
        let wav = make_input(dir.path(), "st.wav", &["-ac", "2", "-ar", "44100"]).await;
        assert_eq!(audio_prop(&wav, "channels").await, "2");
        assert_eq!(audio_prop(&wav, "sample_rate").await, "44100");

        let voice = dir.path().join("voice.ogg");
        to_voice(&wav, &voice).await.unwrap();
        assert_eq!(audio_prop(&voice, "channels").await, "1");
        assert_eq!(audio_prop(&voice, "sample_rate").await, "48000");
    }

    #[tokio::test]
    async fn stereo_is_kept_in_the_original() {
        let dir = tempfile::tempdir().unwrap();
        let wav = make_input(dir.path(), "st.wav", &["-ac", "2"]).await;
        let original = dir.path().join("orig.mka");
        extract_original(&wav, &original, "pcm_s16le", None)
            .await
            .unwrap();
        assert_eq!(audio_prop(&original, "channels").await, "2");
    }

    #[tokio::test]
    async fn only_the_first_audio_stream_is_used() {
        let dir = tempfile::tempdir().unwrap();
        // Two tones in one file: 440 Hz (stream 0) and a second track.
        let two = make_input(
            dir.path(),
            "two.mka",
            &[
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=880:duration=3",
                "-map",
                "0:a",
                "-map",
                "1:a",
            ],
        )
        .await;
        let out = run(Command::new("ffprobe")
            .args([
                "-v",
                "error",
                "-select_streams",
                "a",
                "-show_entries",
                "stream=index",
            ])
            .args(["-of", "csv=p=0"])
            .arg(&two))
        .await
        .unwrap();
        assert_eq!(
            out.lines().count(),
            2,
            "setup should have two audio streams"
        );

        let p = probe(&two).await.unwrap();
        let original = dir.path().join("orig.mka");
        extract_original(&two, &original, &p.audio_codec, None)
            .await
            .unwrap();
        let count = run(Command::new("ffprobe")
            .args([
                "-v",
                "error",
                "-select_streams",
                "a",
                "-show_entries",
                "stream=index",
            ])
            .args(["-of", "csv=p=0"])
            .arg(&original))
        .await
        .unwrap();
        assert_eq!(count.lines().count(), 1);
    }

    #[tokio::test]
    async fn video_without_audio_is_an_error_everywhere() {
        let dir = tempfile::tempdir().unwrap();
        let silent = make_video_only(dir.path(), "silent.mkv").await;
        let e = probe(&silent).await.unwrap_err().to_string();
        assert!(e.contains("no audio"), "{e}");

        let original = dir.path().join("orig.mka");
        assert!(
            extract_original(&silent, &original, "opus", None)
                .await
                .is_err()
        );
        let voice = dir.path().join("voice.ogg");
        assert!(to_voice(&silent, &voice).await.is_err());
    }

    #[tokio::test]
    async fn garbage_input_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let junk = dir.path().join("junk.bin");
        std::fs::write(&junk, b"definitely not audio").unwrap();
        assert!(probe(&junk).await.is_err());
        assert!(
            extract_original(&junk, &dir.path().join("o.mka"), "mp3", None)
                .await
                .is_err()
        );
        assert!(to_voice(&junk, &dir.path().join("v.ogg")).await.is_err());
    }

    #[tokio::test]
    async fn empty_file_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let empty = dir.path().join("empty.mp3");
        std::fs::write(&empty, b"").unwrap();
        assert!(probe(&empty).await.is_err());
        assert!(
            extract_original(&empty, &dir.path().join("o.mka"), "mp3", None)
                .await
                .is_err()
        );
        assert!(to_voice(&empty, &dir.path().join("v.ogg")).await.is_err());
    }

    #[tokio::test]
    async fn truncated_file_does_not_panic() {
        let dir = tempfile::tempdir().unwrap();
        let wav = make_input(dir.path(), "full.wav", &[]).await;
        let bytes = std::fs::read(&wav).unwrap();
        let cut = dir.path().join("cut.wav");
        std::fs::write(&cut, &bytes[..bytes.len() / 2]).unwrap();
        // Either outcome is acceptable (ffmpeg may salvage the half); it must not hang or panic.
        let _ = probe(&cut).await;
    }

    #[tokio::test]
    async fn nonexistent_input_is_an_error_and_creates_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("nope.wav");
        assert!(probe(&missing).await.is_err());

        let original = dir.path().join("orig.mka");
        assert!(
            extract_original(&missing, &original, "pcm_s16le", None)
                .await
                .is_err()
        );
        let voice = dir.path().join("voice.ogg");
        assert!(to_voice(&missing, &voice).await.is_err());
        assert!(!original.exists());
        assert!(!voice.exists());
    }

    #[tokio::test]
    async fn output_in_a_missing_folder_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let wav = make_input(dir.path(), "in.wav", &[]).await;
        let nowhere = dir.path().join("no/such/dir");
        assert!(
            extract_original(&wav, &nowhere.join("o.mka"), "pcm_s16le", None)
                .await
                .is_err()
        );
        assert!(to_voice(&wav, &nowhere.join("v.ogg")).await.is_err());
        assert!(!nowhere.exists(), "must not create folders");
    }

    #[tokio::test]
    async fn existing_output_is_overwritten() {
        let dir = tempfile::tempdir().unwrap();
        let wav = make_input(dir.path(), "in.wav", &[]).await;
        let voice = dir.path().join("voice.ogg");
        std::fs::write(&voice, b"stale").unwrap();
        to_voice(&wav, &voice).await.unwrap();
        assert_eq!(probe(&voice).await.unwrap().audio_codec, "opus");
    }

    #[tokio::test]
    async fn awkward_file_names_are_not_interpreted() {
        let dir = tempfile::tempdir().unwrap();
        let wav = make_input(dir.path(), "in.wav", &[]).await;
        // Spaces, quotes, a shell metacharacter and non-ASCII.
        let weird = dir.path().join("we ird 'name'; echo $HOME ñ 🎉.wav");
        std::fs::copy(&wav, &weird).unwrap();
        assert!(probe(&weird).await.is_ok());
        let out = dir.path().join("o ut;.mka");
        extract_original(&weird, &out, "pcm_s16le", None)
            .await
            .unwrap();
        assert!(out.exists());
    }

    #[tokio::test]
    async fn a_missing_program_is_reported_as_not_installed() {
        let e = run(&mut Command::new("definitely-not-a-real-program-xyz"))
            .await
            .unwrap_err()
            .to_string();
        assert!(e.contains("could not start"), "{e}");
    }

    #[tokio::test]
    async fn a_failing_program_reports_its_stderr() {
        let e = run(Command::new("ffprobe").arg("/no/such/file.wav"))
            .await
            .unwrap_err()
            .to_string();
        assert!(e.contains("ffprobe failed"), "{e}");
        assert!(e.to_lowercase().contains("no such file"), "{e}");
    }

    #[tokio::test]
    async fn playlist_pointing_at_another_local_file_is_refused() {
        // An attacker uploads a "file" that is really a concat list naming another
        // file on the server (say, someone else's original). It must not be read.
        // (Guards the behaviour, whichever layer provides it: see LOCAL_FILES_ONLY.)
        let dir = tempfile::tempdir().unwrap();
        let secret = make_input(dir.path(), "secret.wav", &[]).await;
        let list = dir.path().join("upload");
        std::fs::write(
            &list,
            format!("ffconcat version 1.0\nfile '{}'\n", secret.display()),
        )
        .unwrap();
        assert!(probe(&list).await.is_err());
        assert!(to_voice(&list, &dir.path().join("out.ogg")).await.is_err());
    }

    #[tokio::test]
    async fn playlist_pointing_at_a_url_is_refused_without_network_access() {
        let dir = tempfile::tempdir().unwrap();
        let m3u8 = dir.path().join("upload");
        std::fs::write(&m3u8, "#EXTM3U\n#EXT-X-TARGETDURATION:1\n#EXTINF:1,\nhttp://127.0.0.1:9/a.wav\n#EXT-X-ENDLIST\n").unwrap();
        let started = std::time::Instant::now();
        assert!(probe(&m3u8).await.is_err());
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "should fail fast, not try the network"
        );
    }

    // ---- cutting a slice ----

    /// A 10 s 440 Hz tone, encoded with the given extra ffmpeg arguments.
    async fn tone_10s(dir: &Path, name: &str, encoder: &[&str]) -> PathBuf {
        let path = dir.join(name);
        run(Command::new("ffmpeg")
            .args(["-nostdin", "-y", "-v", "error"])
            .args(["-f", "lavfi", "-i", "sine=frequency=440:duration=10"])
            .args(encoder)
            .arg(&path))
        .await
        .unwrap();
        path
    }

    /// Cut `start`..`start + len` out of `input` and return the slice's probe.
    async fn cut(input: &Path, start: f64, len: f64) -> Probe {
        let p = probe(input).await.unwrap();
        let out = input.with_extension("cut.mka");
        let cut = Cut {
            start_secs: start,
            length_secs: len,
        };
        extract_original(input, &out, &p.audio_codec, Some(cut))
            .await
            .unwrap();
        probe(&out).await.unwrap()
    }

    #[tokio::test]
    async fn slices_are_accurate_for_every_common_audio_codec() {
        let dir = tempfile::tempdir().unwrap();
        let inputs = [
            ("opus.ogg", vec!["-c:a", "libopus", "-b:a", "32k"]),
            ("mp3.mp3", vec!["-c:a", "libmp3lame"]),
            ("aac.m4a", vec!["-c:a", "aac"]),
            ("pcm.wav", vec![]),
            ("flac.flac", vec!["-c:a", "flac"]),
            (
                "vorbis.ogg",
                vec!["-ac", "2", "-c:a", "vorbis", "-strict", "-2"],
            ),
        ];
        for (name, enc) in inputs {
            let input = tone_10s(dir.path(), name, &enc).await;
            // A start that is not on a packet or page boundary, on purpose.
            let got = cut(&input, 2.3, 3.0).await;
            assert!(
                (got.duration_secs - 3.0).abs() < 0.1,
                "{name}: wanted 3.0 s, got {}",
                got.duration_secs
            );
        }
    }

    #[tokio::test]
    async fn slices_keep_their_codec_except_wav_which_becomes_flac() {
        let dir = tempfile::tempdir().unwrap();
        let ogg = tone_10s(dir.path(), "v.ogg", &["-c:a", "libopus"]).await;
        assert_eq!(
            cut(&ogg, 1.0, 2.0).await.audio_codec,
            "opus",
            "copied: no generation loss"
        );
        let wav = tone_10s(dir.path(), "v.wav", &[]).await;
        assert_eq!(cut(&wav, 1.0, 2.0).await.audio_codec, "flac");
        let mp3 = tone_10s(dir.path(), "v.mp3", &["-c:a", "libmp3lame"]).await;
        assert_eq!(
            cut(&mp3, 1.0, 2.0).await.audio_codec,
            "mp3",
            "copied, not re-encoded"
        );
    }

    #[tokio::test]
    async fn slice_from_a_video_has_no_video() {
        let dir = tempfile::tempdir().unwrap();
        let mp4 = dir.path().join("v.mp4");
        run(Command::new("ffmpeg")
            .args(["-nostdin", "-y", "-v", "error"])
            .args(["-f", "lavfi", "-i", "sine=frequency=440:duration=10"])
            .args(["-f", "lavfi", "-i", "color=c=red:s=64x64:d=10"])
            .args(["-c:a", "aac", "-c:v", "libx264", "-shortest"])
            .arg(&mp4))
        .await
        .unwrap();
        let out = dir.path().join("o.mka");
        let cut = Cut {
            start_secs: 4.0,
            length_secs: 3.0,
        };
        extract_original(&mp4, &out, "aac", Some(cut))
            .await
            .unwrap();
        assert!(!has_video(&out).await);
        assert!((probe(&out).await.unwrap().duration_secs - 3.0).abs() < 0.1);
    }

    // ---- original + voice in one ffmpeg run ----

    #[tokio::test]
    async fn one_run_writes_both_outputs_like_two_runs() {
        let dir = tempfile::tempdir().unwrap();
        let wav = make_input(dir.path(), "in.wav", &[]).await;
        let p = probe(&wav).await.unwrap();
        let (original, voice) = (dir.path().join("o.mka"), dir.path().join("v.ogg"));
        extract_original_and_voice(&wav, &original, &voice, &p.audio_codec, None)
            .await
            .unwrap();
        // Same results as the separate steps: WAV becomes FLAC, voice is mono 48 kHz Opus.
        assert_eq!(probe(&original).await.unwrap().audio_codec, "flac");
        let v = probe(&voice).await.unwrap();
        assert_eq!(v.audio_codec, "opus");
        assert!((v.duration_secs - 3.0).abs() < 0.1);
        assert_eq!(audio_prop(&voice, "channels").await, "1");
        assert_eq!(audio_prop(&voice, "sample_rate").await, "48000");
    }

    #[tokio::test]
    async fn one_run_cuts_both_outputs_to_the_same_slice() {
        let dir = tempfile::tempdir().unwrap();
        let cut = Cut {
            start_secs: 2.3,
            length_secs: 3.0,
        };
        for (name, enc) in [
            ("a.ogg", vec!["-c:a", "libopus"]),
            ("a.mp3", vec!["-c:a", "libmp3lame"]),
            ("a.wav", vec![]),
        ] {
            let input = tone_10s(dir.path(), name, &enc).await;
            let p = probe(&input).await.unwrap();
            let (original, voice) = (input.with_extension("o.mka"), input.with_extension("v.ogg"));
            extract_original_and_voice(&input, &original, &voice, &p.audio_codec, Some(cut))
                .await
                .unwrap();
            for out in [&original, &voice] {
                let got = probe(out).await.unwrap().duration_secs;
                assert!((got - 3.0).abs() < 0.1, "{name} {out:?}: got {got}");
            }
        }
    }

    #[tokio::test]
    async fn one_run_drops_video_from_both_outputs() {
        let dir = tempfile::tempdir().unwrap();
        let mp4 = dir.path().join("v.mp4");
        run(Command::new("ffmpeg")
            .args(["-nostdin", "-y", "-v", "error"])
            .args(["-f", "lavfi", "-i", "sine=frequency=440:duration=6"])
            .args(["-f", "lavfi", "-i", "color=c=red:s=64x64:d=6"])
            .args(["-c:a", "aac", "-c:v", "libx264", "-shortest"])
            .arg(&mp4))
        .await
        .unwrap();
        let (original, voice) = (dir.path().join("o.mka"), dir.path().join("v.ogg"));
        extract_original_and_voice(&mp4, &original, &voice, "aac", None)
            .await
            .unwrap();
        assert!(!has_video(&original).await);
        assert!(!has_video(&voice).await);
    }

    #[tokio::test]
    async fn one_run_fails_cleanly_when_the_input_has_no_audio() {
        let dir = tempfile::tempdir().unwrap();
        let junk = dir.path().join("junk.bin");
        std::fs::write(&junk, b"not media at all").unwrap();
        let r = extract_original_and_voice(
            &junk,
            &dir.path().join("o.mka"),
            &dir.path().join("v.ogg"),
            "mp3",
            None,
        )
        .await;
        assert!(r.is_err());
    }

    #[tokio::test]
    async fn slice_end_past_the_media_is_clamped() {
        let dir = tempfile::tempdir().unwrap();
        for (name, enc) in [
            ("a.ogg", vec!["-c:a", "libopus"]),
            ("a.mp3", vec!["-c:a", "libmp3lame"]),
            ("a.wav", vec![]),
        ] {
            let input = tone_10s(dir.path(), name, &enc).await;
            // Asks for 3 s from 8.5 s of a 10 s file: only 1.5 s exist.
            let got = cut(&input, 8.5, 3.0).await;
            assert!(
                (got.duration_secs - 1.5).abs() < 0.1,
                "{name}: {}",
                got.duration_secs
            );
        }
    }

    #[tokio::test]
    async fn slice_from_zero_and_of_the_whole_file() {
        let dir = tempfile::tempdir().unwrap();
        let ogg = tone_10s(dir.path(), "z.ogg", &["-c:a", "libopus"]).await;
        assert!((cut(&ogg, 0.0, 2.0).await.duration_secs - 2.0).abs() < 0.1);
        assert!((cut(&ogg, 0.0, 20.0).await.duration_secs - 10.0).abs() < 0.1);
    }

    #[tokio::test]
    async fn slice_starting_past_the_end_is_an_error_or_empty() {
        let dir = tempfile::tempdir().unwrap();
        let wav = tone_10s(dir.path(), "p.wav", &[]).await;
        let out = dir.path().join("o.mka");
        let cut = Cut {
            start_secs: 30.0,
            length_secs: 3.0,
        };
        // The job checks this before cutting; here we only make sure it can't
        // produce a believable clip.
        let r = extract_original(&wav, &out, "pcm_s16le", Some(cut)).await;
        if r.is_ok() {
            assert!(
                probe(&out)
                    .await
                    .map(|p| p.duration_secs < 0.1)
                    .unwrap_or(true)
            );
        }
    }

    #[test]
    fn codec_arguments_for_whole_files() {
        assert_eq!(original_codec_args("mp3", false), ["-c:a", "copy"]);
        assert_eq!(original_codec_args("opus", false), ["-c:a", "copy"]);
        assert_eq!(original_codec_args("flac", false), ["-c:a", "copy"]);
        assert_eq!(original_codec_args("pcm_s16le", false), ["-c:a", "flac"]);
    }

    #[test]
    fn codec_arguments_for_slices() {
        assert_eq!(original_codec_args("mp3", true), ["-c:a", "copy"]);
        assert_eq!(original_codec_args("opus", true), ["-c:a", "copy"]);
        assert_eq!(original_codec_args("aac", true), ["-c:a", "copy"]);
        assert_eq!(original_codec_args("pcm_s16le", true), ["-c:a", "flac"]);
        assert_eq!(original_codec_args("flac", true), ["-c:a", "flac"]);
    }
}
