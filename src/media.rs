//! Audio processing with the `ffmpeg` / `ffprobe` binaries.
//!
//! - `probe`: duration + audio codec of any input.
//! - `extract_original`: keep the original audio, minus video, in a `.mka`
//!   (Matroska audio accepts any codec). Already-compressed audio (mp3, aac,
//!   opus...) is stream-copied: no re-encode, no quality loss. Uncompressed PCM
//!   (wav) is turned into FLAC: lossless and about half the size.
//! - `to_voice`: mono 48 kHz Opus in OGG, the format Telegram voice messages need.
//!
//! Arguments are passed with `Command::arg`, never through a shell, so a weird
//! file name can't inject commands. Every run has a timeout and is killed if
//! it's dropped.

use std::{path::Path, process::Stdio, time::Duration};

use anyhow::{Context, Result, bail};
use tokio::process::Command;

const TIMEOUT: Duration = Duration::from_secs(120);

#[derive(Debug, Clone, PartialEq)]
pub struct Probe {
    pub duration_secs: f64,
    pub audio_codec: String,
}

pub async fn probe(input: &Path) -> Result<Probe> {
    let out = run(Command::new("ffprobe")
        .args(["-v", "error", "-select_streams", "a:0"])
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
            Some(("codec_name", v)) => codec = Some(v.trim().to_string()),
            Some(("duration", v)) => duration = v.trim().parse::<f64>().ok(),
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

/// Is this codec uncompressed (so worth turning into FLAC)?
pub fn is_uncompressed(codec: &str) -> bool {
    codec.starts_with("pcm_")
}

/// Write the first audio stream of `input` to `output` (a `.mka` path).
pub async fn extract_original(input: &Path, output: &Path, codec: &str) -> Result<()> {
    let audio_codec = if is_uncompressed(codec) {
        "flac"
    } else {
        "copy"
    };
    run(Command::new("ffmpeg")
        .args(["-nostdin", "-y", "-v", "error", "-threads", "1"])
        .arg("-i")
        .arg(input)
        .args(["-map", "0:a:0", "-vn", "-sn", "-dn", "-c:a", audio_codec])
        .arg(output))
    .await?;
    Ok(())
}

/// Convert anything with audio into an OGG/Opus voice file.
pub async fn to_voice(input: &Path, output: &Path) -> Result<()> {
    run(Command::new("ffmpeg")
        .args(["-nostdin", "-y", "-v", "error", "-threads", "1"])
        .arg("-i")
        .arg(input)
        .args(["-map", "0:a:0", "-vn", "-ac", "1", "-ar", "48000"])
        .args(["-c:a", "libopus", "-b:a", "64k", "-f", "ogg"])
        .arg(output))
    .await?;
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

    // The tests below call the real ffmpeg (installed in CI too).

    /// Make a test input with ffmpeg's built-in tone generator.
    async fn make_input(dir: &Path, name: &str, extra: &[&str]) -> std::path::PathBuf {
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

    #[tokio::test]
    async fn wav_becomes_smaller_flac_and_voice_is_opus() {
        let dir = tempfile::tempdir().unwrap();
        let wav = make_input(dir.path(), "in.wav", &[]).await;
        let p = probe(&wav).await.unwrap();
        assert!(is_uncompressed(&p.audio_codec), "{}", p.audio_codec);
        assert!((p.duration_secs - 3.0).abs() < 0.1);

        let original = dir.path().join("orig.mka");
        extract_original(&wav, &original, &p.audio_codec)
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
        extract_original(&ogg, &original, "opus").await.unwrap();
        assert_eq!(probe(&original).await.unwrap().audio_codec, "opus");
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
        extract_original(&mkv, &original, &p.audio_codec)
            .await
            .unwrap();
        assert!(!has_video(&original).await);
        assert_eq!(probe(&original).await.unwrap().audio_codec, "opus");
    }

    #[tokio::test]
    async fn garbage_input_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let junk = dir.path().join("junk.bin");
        std::fs::write(&junk, b"definitely not audio").unwrap();
        assert!(probe(&junk).await.is_err());
    }
}
