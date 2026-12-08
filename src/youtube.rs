//! Import a clip from YouTube: parse the user's message, run `yt-dlp`.
//!
//! The time parsing here (`parse_time`, `parse_upload_text`) is also what
//! trims uploaded voice notes, audio files and videos (see `bot.rs`).
//!
//! The message looks like `https://youtu.be/dQw4w9WgXcQ 0:43 0:50 bruh moment #bruh`:
//! a link, a start time, an optional end time, then an optional title and tags.
//! The start can also come from the link itself (`?t=83`).
//!
//! Safety rule: **user text never reaches yt-dlp**. We pull out the 11-character
//! video ID, check it only contains `[A-Za-z0-9_-]`, and build the URL ourselves.
//! The only other things passed on are numbers we formatted ourselves.
//!
//! Everything before `download` is pure (no I/O), so it is easy to unit-test.

use std::{
    ffi::OsString,
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};

use anyhow::{Context, Result};
use tokio::process::Command;

use crate::{jobs::user_err, media};

/// Hosts we accept links from. Anything else is not "a YouTube link".
const HOSTS: [&str; 5] = [
    "youtube.com",
    "www.youtube.com",
    "m.youtube.com",
    "music.youtube.com",
    "youtu.be",
];

/// Longest start/end time we accept (24 hours), in milliseconds.
const MAX_TIME_MS: u64 = 24 * 60 * 60 * 1000;

/// Whole-process limit for one yt-dlp run.
const TIMEOUT: Duration = Duration::from_secs(90);

/// Name (without extension) of the file yt-dlp writes in the job's temp dir.
const OUTPUT_STEM: &str = "clip";

// ---------------------------------------------------------------------------
// Parsing
// ---------------------------------------------------------------------------

/// Which part of which video. Times are in milliseconds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Clip {
    /// Already validated: exactly 11 characters of `[A-Za-z0-9_-]`.
    pub video_id: String,
    pub start_ms: u32,
    pub end_ms: u32,
}

impl Clip {
    /// Stable ID used for duplicate detection *and* as the original's file name
    /// (`originals/<id>.mka`), so it must be filesystem-safe: the video ID
    /// charset has no `/` or `.`, the rest is digits, and the `yt-` prefix
    /// means a name can never start with `-`.
    pub fn unique_id(&self) -> String {
        format!("yt-{}-{}-{}", self.video_id, self.start_ms, self.end_ms)
    }

    /// The URL we hand to yt-dlp, built from the validated ID only.
    pub fn canonical_url(&self) -> String {
        format!("https://www.youtube.com/watch?v={}", self.video_id)
    }
}

/// A parsed message: the clip plus whatever text followed for title and tags.
#[derive(Debug, PartialEq, Eq)]
pub struct Request {
    pub clip: Clip,
    /// Title and `#tags` (feed it to `text::parse_labels`). May be empty.
    pub rest: String,
}

/// Why a message with a YouTube link can't be used.
#[derive(Debug, PartialEq)]
pub enum ClipError {
    /// The link is fine but there's no start time anywhere.
    MissingStart,
    /// A time was written but couldn't be understood.
    BadTime(String),
    EndNotAfterStart,
    TooLong {
        secs: f64,
        max: u32,
    },
    /// A YouTube host, but no usable video ID (home page, playlist, typo...).
    BadLink,
}

impl ClipError {
    /// The full reply for the user: what's wrong, then how to do it right.
    pub fn reply(&self, max_clip_seconds: u32) -> String {
        let reason = match self {
            ClipError::MissingStart => "I need a start time after the link.".to_string(),
            ClipError::BadTime(t) => format!("I couldn't read the time \"{t}\"."),
            ClipError::EndNotAfterStart => "The end time must be after the start time.".into(),
            ClipError::TooLong { secs, max } => {
                format!("That's {secs:.0} s long; the limit is {max} s.")
            }
            ClipError::BadLink => "That YouTube link doesn't point to one video I can read.".into(),
        };
        format!("❌ {reason}\n\n{}", howto(max_clip_seconds))
    }
}

/// The friendly how-to for every way of adding a sound, shared by /help and
/// by every "I can't use that" reply.
pub fn howto(max_clip_seconds: u32) -> String {
    format!(
        "💡 How to add a sound:
- Send or forward a voice note, audio file or video, with a title and #tags as the caption: bruh moment #bruh. If you forwarded it, reply to it with the title instead.
- Keep only part of it by starting with times: 0:05 0:12 bruh moment #bruh (just a start, 0:05, keeps {max_clip_seconds} s).
- From YouTube, send the link and times:
  youtu.be/dQw4w9WgXcQ 0:43 → {max_clip_seconds} s from 0:43
  youtu.be/dQw4w9WgXcQ 0:43 0:50 bruh moment #bruh → just 0:43–0:50
  youtu.be/dQw4w9WgXcQ?t=43 → uses the link's own timestamp
Times can be 83, 1:23 or 1:02:03. Sounds are at most {max_clip_seconds} s. A time after a link overrides the link's own ?t="
    )
}

/// Look for a YouTube link in `text`.
///
/// - `None`: no YouTube link at all, so this message isn't for us.
/// - `Some(Err(_))`: there is one but it can't be used; reply with the error.
/// - `Some(Ok(_))`: a clip to import.
pub fn parse_message(text: &str, max_clip_seconds: u32) -> Option<Result<Request, ClipError>> {
    let tokens: Vec<&str> = text.split_whitespace().collect();

    // The first YouTube link in the message is the source. A later one is
    // just part of the title.
    let (link_at, link) = tokens
        .iter()
        .enumerate()
        .find_map(|(i, t)| parse_link(t).map(|l| (i, l)))?;
    let link = match link {
        Ok(l) => l,
        Err(e) => return Some(Err(e)),
    };

    let after = &tokens[link_at + 1..];
    let (typed, used) = match typed_times(after) {
        Ok(t) => t,
        Err(e) => return Some(Err(e)),
    };

    // Typed times win over the link's own ?t=.
    let (start, end) = match (typed, link.start_ms) {
        (Some((start, end)), _) => (start, end),
        (None, Some(start)) => (start, None),
        (None, None) => return Some(Err(ClipError::MissingStart)),
    };
    let Span { start_ms, end_ms } = match resolve_span(start, end, max_clip_seconds) {
        Ok(span) => span,
        Err(e) => return Some(Err(e)),
    };

    // Title = words around the link and the times that we didn't use.
    let rest = tokens[..link_at]
        .iter()
        .chain(&after[used..])
        .copied()
        .collect::<Vec<_>>()
        .join(" ");
    Some(Ok(Request {
        clip: Clip {
            video_id: link.video_id,
            start_ms,
            end_ms,
        },
        rest,
    }))
}

/// A start and end inside a media file or video, in milliseconds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Span {
    pub start_ms: u32,
    pub end_ms: u32,
}

/// Fill in a missing end (`start + max`) and enforce the rules every kind of
/// trimming shares: the end is after the start, and the span fits the limit.
fn resolve_span(
    start_ms: u32,
    end_ms: Option<u32>,
    max_clip_seconds: u32,
) -> Result<Span, ClipError> {
    // Saturating: a silly MAX_CLIP_SECONDS must not overflow.
    let end_ms =
        end_ms.unwrap_or_else(|| start_ms.saturating_add(max_clip_seconds.saturating_mul(1000)));
    if end_ms <= start_ms {
        return Err(ClipError::EndNotAfterStart);
    }
    let secs = (end_ms - start_ms) as f64 / 1000.0;
    // Same rule as for uploads (half a second of slack).
    if media::too_long(secs, max_clip_seconds) {
        return Err(ClipError::TooLong {
            secs,
            max: max_clip_seconds,
        });
    }
    Ok(Span { start_ms, end_ms })
}

/// What we learned from the link itself.
struct Link {
    video_id: String,
    /// From `t=` / `start=` / `#t=`, if present and readable.
    start_ms: Option<u32>,
}

/// Is this token a YouTube link? `None` = not a YouTube link at all.
fn parse_link(token: &str) -> Option<Result<Link, ClipError>> {
    // People paste links as <url>, (url), "url" or with a trailing full stop.
    let t = token
        .trim_start_matches(['<', '(', '[', '"', '\'', '“', '«'])
        .trim_end_matches(['>', ')', ']', '"', '\'', '”', '»', '.', ',', ';', '!', '?']);

    // Scheme is optional and case-insensitive.
    let lower = t.to_ascii_lowercase();
    let rest = lower
        .strip_prefix("https://")
        .or_else(|| lower.strip_prefix("http://"))
        .unwrap_or(&lower);
    // Keep the original case for the ID (IDs are case-sensitive): same offset.
    let rest_original = &t[t.len() - rest.len()..];

    let host_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let host = &rest[..host_end];
    if !HOSTS.contains(&host) {
        return None;
    }

    let tail = &rest_original[host_end..];
    // "path?query#fragment"
    let (before_fragment, fragment) = tail.split_once('#').unwrap_or((tail, ""));
    let (path, query) = before_fragment
        .split_once('?')
        .unwrap_or((before_fragment, ""));
    let mut segments = path.split('/').filter(|s| !s.is_empty());

    let candidate = if host == "youtu.be" {
        segments.next()
    } else {
        match segments.next() {
            Some(s) if s.eq_ignore_ascii_case("watch") => query_param(query, "v"),
            Some(s)
                if ["shorts", "embed", "live", "v"]
                    .iter()
                    .any(|k| s.eq_ignore_ascii_case(k)) =>
            {
                segments.next()
            }
            _ => None,
        }
    };
    // `list=` (playlist) is deliberately never read: we only want the one video.
    let Some(id) = candidate.filter(|id| is_valid_video_id(id)) else {
        return Some(Err(ClipError::BadLink));
    };

    // Start time from the link: ?t=, ?start= or #t=.
    let start_ms = ["t", "start"]
        .iter()
        .find_map(|k| query_param(query, k).or_else(|| query_param(fragment, k)))
        .and_then(parse_link_time);
    Some(Ok(Link {
        video_id: id.to_string(),
        start_ms,
    }))
}

/// Value of `key` in `a=1&b=2` (no percent-decoding: we only compare simple values).
fn query_param<'a>(query: &'a str, key: &str) -> Option<&'a str> {
    query
        .split('&')
        .filter_map(|pair| pair.split_once('='))
        .find(|(k, _)| *k == key)
        .map(|(_, v)| v)
}

/// A YouTube video ID: exactly 11 characters from `[A-Za-z0-9_-]`.
pub fn is_valid_video_id(id: &str) -> bool {
    id.len() == 11
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// `t=` values in links: `83`, `83s`, `1m23s`, `1h2m3s`.
fn parse_link_time(value: &str) -> Option<u32> {
    if value.is_empty() {
        return None;
    }
    let mut total: u64 = 0;
    let mut digits = String::new();
    for c in value.chars() {
        if c.is_ascii_digit() {
            digits.push(c);
            continue;
        }
        let unit: u64 = match c {
            'h' => 3600,
            'm' => 60,
            's' => 1,
            _ => return None,
        };
        let n: u64 = digits.parse().ok()?;
        digits.clear();
        total = total.checked_add(n.checked_mul(unit)?)?;
    }
    if !digits.is_empty() {
        // A trailing bare number means seconds ("83" or "1m23").
        total = total.checked_add(digits.parse::<u64>().ok()?)?;
    }
    let ms = total.checked_mul(1000)?;
    (ms <= MAX_TIME_MS).then_some(ms as u32)
}

/// Read the times typed after the link: `start`, `start end`, `start - end`,
/// `start to end` or `start-end`. Returns the times and how many tokens were used.
/// `Ok((None, 0))` means nothing time-like follows the link.
#[allow(clippy::type_complexity)]
fn typed_times(after: &[&str]) -> Result<(Option<(u32, Option<u32>)>, usize), ClipError> {
    let Some(first) = after.first().filter(|t| looks_like_time(t)) else {
        return Ok((None, 0));
    };
    let time = |s: &str| parse_time(s).ok_or_else(|| ClipError::BadTime(s.to_string()));

    // "1:02-1:09" in one token.
    if let Some((a, b)) = split_range(first) {
        return Ok((Some((time(a)?, Some(time(b)?))), 1));
    }
    let start = time(first)?;

    // Optional separator word, then an optional end time.
    let sep = after.get(1).is_some_and(|t| is_separator(t));
    let end_at = if sep { 2 } else { 1 };
    match after.get(end_at).filter(|t| looks_like_time(t)) {
        Some(end) => Ok((Some((start, Some(time(end)?))), end_at + 1)),
        // No end: the clip runs for the maximum length. (A lone separator is dropped.)
        None => Ok((Some((start, None)), 1 + usize::from(sep))),
    }
}

/// Starts like a time? Deliberately loose (any Unicode digit, a dash, a dot), so
/// "٤٢" or "-5" produce "couldn't read the time" instead of silently becoming a title.
fn looks_like_time(token: &str) -> bool {
    token
        .chars()
        .next()
        .is_some_and(|c| c.is_numeric() || matches!(c, '-' | '–' | '—' | '−' | '.'))
}

fn is_separator(token: &str) -> bool {
    matches!(token, "-" | "–" | "—" | "→") || token.eq_ignore_ascii_case("to")
}

const DASHES: [char; 4] = ['-', '–', '—', '−'];

/// "1:02-1:09" -> ("1:02", "1:09"). Needs exactly one dash with text on both sides.
fn split_range(token: &str) -> Option<(&str, &str)> {
    if token.matches(DASHES).count() != 1 {
        return None;
    }
    let (a, b) = token.split_once(DASHES)?;
    (!a.is_empty() && !b.is_empty()).then_some((a, b))
}

/// Parse `ss`, `m:ss` or `h:mm:ss`, with optional fractional seconds
/// (`42.5`, `1:00:05.5`; a comma works as the decimal mark too), into milliseconds.
///
/// Strict on purpose, so a typo can't silently become a different clip:
/// ASCII digits only, seconds and minutes after a colon take exactly two digits
/// and stay below 60 (so `1:5` and `1:75` are rejected, `1:05` is fine), and
/// nothing over 24 hours. A bare `ss` may exceed 59 (`90` is 1:30).
pub fn parse_time(s: &str) -> Option<u32> {
    let (clock, frac) = match s.split_once(['.', ',']) {
        Some((clock, frac)) => (clock, Some(frac)),
        None => (s, None),
    };

    // Fraction: ASCII digits only; keep the first 3 (milliseconds), pad if shorter.
    let frac_ms: u64 = match frac {
        None => 0,
        Some(f) if !f.is_empty() && f.bytes().all(|b| b.is_ascii_digit()) => {
            let first3: String = f.chars().take(3).collect();
            format!("{first3:0<3}").parse().ok()?
        }
        Some(_) => return None, // "5.", "5.x", "5.5.5"
    };

    let fields: Vec<&str> = clock.split(':').collect();
    let number = |f: &str| -> Option<u64> {
        // `parse` alone would also accept "+5"; we want digits only. Six digits
        // is far more than a day needs and keeps the arithmetic from overflowing.
        (!f.is_empty() && f.len() <= 6 && f.bytes().all(|b| b.is_ascii_digit()))
            .then(|| f.parse().ok())
            .flatten()
    };
    let two_digits_below_60 =
        |f: &str| -> Option<u64> { number(f).filter(|&n| f.len() == 2 && n < 60) };

    let secs = match fields.as_slice() {
        [s] => number(s)?,
        [m, s] => number(m)? * 60 + two_digits_below_60(s)?,
        [h, m, s] => number(h)? * 3600 + two_digits_below_60(m)? * 60 + two_digits_below_60(s)?,
        _ => return None,
    };
    let ms = secs * 1000 + frac_ms;
    (ms <= MAX_TIME_MS).then_some(ms as u32)
}

// ---------------------------------------------------------------------------
// Trimming uploads: times at the start of a caption or reply
// ---------------------------------------------------------------------------

/// Split an upload's caption (or a reply's text) into the part of the media to
/// keep and the title/tags.
///
/// The rule for when the start of the text counts as times (a title may begin
/// with a number, so this can't be as loose as after a YouTube link):
///
/// - a time with a colon (`0:05`, `1:02:03.5`) always counts;
/// - a range in one word (`5-12`, `0:05-0:12`) counts;
/// - a plain number (`5`, `12.5`) counts only when it is the whole text, or
///   the next word is also a time (`5 12`, `5 0:12`, `5 - 12`).
///
/// So `0:05 bruh moment` and `5 12 bruh` trim, but `300 spartans #epic` and
/// `5 minutes of silence` are just titles. After the start, an end time is
/// read exactly as after a YouTube link. To title a clip with a leading number,
/// put a word first or use the colon form: `0:05 300 spartans` reads 300 as
/// the end time, so write `0:05 0:12 300 spartans`.
///
/// `Ok((None, text))`: no times, keep the whole media. A malformed colon time
/// (`1:5`) is an error rather than a title, so a typo can't silently skip the cut.
pub fn parse_upload_text(
    text: &str,
    max_clip_seconds: u32,
) -> Result<(Option<Span>, String), ClipError> {
    let tokens: Vec<&str> = text.split_whitespace().collect();
    if !starts_with_times(&tokens) {
        return Ok((None, tokens.join(" ")));
    }
    let (typed, used) = typed_times(&tokens)?;
    let Some((start, end)) = typed else {
        return Ok((None, tokens.join(" ")));
    };
    let span = resolve_span(start, end, max_clip_seconds)?;
    Ok((Some(span), tokens[used..].join(" ")))
}

#[derive(PartialEq)]
enum Word {
    /// Has a colon, only digits and `:.,` otherwise: `0:05`, `1:2`.
    Clock,
    /// `5-12` or `0:05-0:12`: both sides made of digits and `:.,`.
    Range,
    /// `5`, `12.5`
    Number,
    Other,
}

fn classify(token: &str) -> Word {
    let timey = |s: &str| {
        !s.is_empty()
            && s.chars()
                .all(|c| c.is_ascii_digit() || matches!(c, ':' | '.' | ','))
    };
    if let Some((a, b)) = split_range(token) {
        return if timey(a) && timey(b) {
            Word::Range
        } else {
            Word::Other
        };
    }
    if timey(token) && token.contains(':') {
        return Word::Clock;
    }
    let is_digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    let is_number = match token.split_once(['.', ',']) {
        Some((whole, frac)) => is_digits(whole) && is_digits(frac),
        None => is_digits(token),
    };
    if is_number { Word::Number } else { Word::Other }
}

fn starts_with_times(tokens: &[&str]) -> bool {
    let Some(first) = tokens.first() else {
        return false;
    };
    match classify(first) {
        Word::Clock | Word::Range => true,
        Word::Other => false,
        Word::Number => match tokens.get(1) {
            None => true,
            Some(next) if is_separator(next) => tokens
                .get(2)
                .is_some_and(|t| matches!(classify(t), Word::Clock | Word::Number)),
            Some(next) => matches!(classify(next), Word::Clock | Word::Number),
        },
    }
}

// ---------------------------------------------------------------------------
// Running yt-dlp
// ---------------------------------------------------------------------------

/// What `download` hands back.
#[derive(Debug)]
pub struct Downloaded {
    pub path: PathBuf,
    /// The video's title, for sounds sent without one.
    pub title: String,
}

/// Seconds with milliseconds, the way yt-dlp's `*START-END` wants them: `62.500`.
fn format_secs(ms: u32) -> String {
    format!("{}.{:03}", ms / 1000, ms % 1000)
}

/// Whether yt-dlp may run JavaScript to solve YouTube's challenge.
///
/// Solving it needs a JavaScript runtime (QuickJS in the image), and that
/// step is the heaviest part of an import: measured on a 10 s clip, QuickJS
/// alone peaks at ~210 MB (Deno and Node are no better), and the import takes
/// 6-10 s. Without it, yt-dlp still gets the same best audio track in 2-3 s
/// and ~125 MB, but YouTube may refuse or hide formats, and yt-dlp calls that
/// path deprecated. So [`download`] tries without first and falls back.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Js {
    /// `--no-js-runtimes`: overrides the runtime set in /etc/yt-dlp.conf.
    Off,
    /// Whatever the config says (QuickJS in the image).
    On,
}

/// The yt-dlp command line. A pure function so a test can check every argument.
/// Only two things in here come from the user, both validated: the video ID
/// (inside the URL) and the times (re-formatted from numbers).
pub fn ytdlp_args(clip: &Clip, out_dir: &Path, js: Js) -> Vec<OsString> {
    let section = format!(
        "*{}-{}",
        format_secs(clip.start_ms),
        format_secs(clip.end_ms)
    );
    let output_template = out_dir.join(format!("{OUTPUT_STEM}.%(ext)s"));
    let url = clip.canonical_url();

    let mut args: Vec<OsString> = Vec::new();
    // `OsString` because a path isn't always valid UTF-8; everything else is text.
    let mut flags = |list: &[&str]| args.extend(list.iter().map(OsString::from));
    flags(&["--download-sections", &section]);
    // Without this, yt-dlp cuts by stream copy at the nearest packet and the
    // clip can come out seconds too long (seen with ffmpeg 9). For audio-only
    // this only re-encodes a few seconds of Opus, which is cheap.
    flags(&["--force-keyframes-at-cuts"]);
    flags(&[
        "-f",
        "bestaudio",
        "--no-playlist",
        "--no-progress",
        "--quiet",
    ]);
    // `--print` normally implies "don't download"; we ask for it after the file
    // is in place, and --no-simulate makes that explicit.
    flags(&["--no-simulate", "--print", "after_move:%(title).200s"]);
    flags(&["--max-filesize", "50M", "--socket-timeout", "15"]);
    if js == Js::Off {
        flags(&["--no-js-runtimes"]);
    }
    args.push("-o".into());
    args.push(output_template.into_os_string());
    // Everything after `--` is a URL, never an option.
    args.push("--".into());
    args.push(url.into());
    args
}

/// yt-dlp failed with an error we don't recognise (not "private video" and
/// the like). Several of these in a row usually mean yt-dlp is outdated: see
/// `health::YtdlpStreak`.
#[derive(Debug)]
pub struct YtdlpFailed(pub String);

impl std::fmt::Display for YtdlpFailed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "yt-dlp failed: {}", self.0)
    }
}
impl std::error::Error for YtdlpFailed {}

/// Download just the clip's section into `work_dir`: first without
/// JavaScript (light and fast), then with it if YouTube said no in a way we
/// don't recognise (see [`Js`]). A failure we do recognise ("private video",
/// a start past the end...) is the same either way, so it isn't retried.
pub async fn download(ytdlp: &Path, clip: &Clip, work_dir: &Path) -> Result<Downloaded> {
    match attempt(ytdlp, clip, work_dir, Js::Off).await {
        Err(e) if e.downcast_ref::<YtdlpFailed>().is_some() => {
            // Logged so we notice if YouTube starts requiring it for everything.
            log::info!(
                "yt-dlp without JavaScript failed for {}, retrying with it: {e}",
                clip.video_id
            );
            remove_outputs(work_dir).await?;
            attempt(ytdlp, clip, work_dir, Js::On).await
        }
        other => other,
    }
}

/// Delete whatever the failed attempt wrote, so the retry's file is the only
/// `clip.*` in the folder (see [`pick_output`]).
async fn remove_outputs(work_dir: &Path) -> Result<()> {
    let prefix = format!("{OUTPUT_STEM}.");
    let mut dir = tokio::fs::read_dir(work_dir).await?;
    while let Some(entry) = dir.next_entry().await? {
        if entry.file_name().to_string_lossy().starts_with(&prefix) {
            tokio::fs::remove_file(entry.path()).await?;
        }
    }
    Ok(())
}

/// One yt-dlp run.
async fn attempt(ytdlp: &Path, clip: &Clip, work_dir: &Path, js: Js) -> Result<Downloaded> {
    let mut cmd = Command::new(ytdlp);
    cmd.args(ytdlp_args(clip, work_dir, js))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        // If the timeout drops the future, the process is killed too.
        .kill_on_drop(true);

    let output = tokio::time::timeout(TIMEOUT, cmd.output())
        .await
        .map_err(|_| user_err("YouTube took too long to answer. Try again in a bit."))?
        .with_context(|| format!("could not start {} (is yt-dlp installed?)", ytdlp.display()))?;

    let stderr = String::from_utf8_lossy(&output.stderr);
    if !output.status.success() {
        log::info!("yt-dlp failed for {}: {}", clip.video_id, stderr.trim());
        return Err(match friendly_error(&stderr) {
            Some(msg) => user_err(msg),
            None => YtdlpFailed(stderr.trim().to_string()).into(),
        });
    }

    let mut names = Vec::new();
    let mut dir = tokio::fs::read_dir(work_dir).await?;
    while let Some(entry) = dir.next_entry().await? {
        names.push(entry.file_name().to_string_lossy().into_owned());
    }
    let Some(name) = pick_output(&names) else {
        // yt-dlp "succeeded" but wrote nothing: typically a start past the end.
        log::info!(
            "yt-dlp wrote no clip for {}: {}",
            clip.video_id,
            stderr.trim()
        );
        return Err(user_err(
            "I couldn't get any audio from that part of the video. Check the times.",
        ));
    };
    Ok(Downloaded {
        path: work_dir.join(name),
        title: parse_title(&String::from_utf8_lossy(&output.stdout)),
    })
}

/// Which of the files in the temp dir is the download? Exactly one `clip.<ext>`,
/// ignoring yt-dlp's unfinished leftovers. More or fewer means we can't tell.
pub fn pick_output(names: &[String]) -> Option<&str> {
    let prefix = format!("{OUTPUT_STEM}.");
    let mut candidates = names.iter().map(String::as_str).filter(|n| {
        n.starts_with(&prefix)
            && ![".part", ".ytdl", ".temp", ".tmp"]
                .iter()
                .any(|suffix| n.ends_with(suffix))
    });
    let first = candidates.next()?;
    candidates.next().is_none().then_some(first)
}

/// The first non-empty line yt-dlp printed (a title never needs more than one line).
pub fn parse_title(stdout: &str) -> String {
    stdout
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .map(|t| crate::text::truncate_chars(t, crate::text::MAX_TITLE_CHARS))
        .unwrap_or_else(|| "YouTube clip".to_string())
}

/// Turn yt-dlp's complaint into something to show the user, if we recognise it.
/// `None` means "unknown": the caller logs it and shows the generic error.
/// Order matters: "Private video. Sign in if..." also contains "sign in".
pub fn friendly_error(stderr: &str) -> Option<&'static str> {
    let s = stderr.to_lowercase();
    let has = |needle: &str| s.contains(needle);
    Some(if has("private video") {
        "That video is private."
    } else if has("confirm your age") || has("age-restricted") || has("age restricted") {
        "That video is age-restricted, so I can't get it."
    } else if has("not a bot") {
        "YouTube is blocking the bot's server right now. Try again later."
    } else if has("live event") || has("is live") || has("live stream") || has("premieres in") {
        "Live streams and premieres aren't supported. Try again once it has finished."
    } else if has("members-only") || has("members only") || has("join this channel") {
        "That video is for channel members only."
    } else if has("your country") || (has("geo") && has("restrict")) {
        "That video isn't available from where the bot runs."
    } else if has("video unavailable")
        || has("this video is not available")
        || has("has been removed")
        || has("account associated with this video has been terminated")
    {
        "That video is unavailable (removed or not public)."
    } else if has("http error 429") || has("too many requests") {
        "YouTube is rate-limiting the bot. Try again in a few minutes."
    } else {
        return None;
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const MAX: u32 = 20;
    const ID: &str = "dQw4w9WgXcQ";

    /// Parse and unwrap to a request.
    fn ok(text: &str) -> Request {
        parse_message(text, MAX)
            .unwrap_or_else(|| panic!("no link found in {text:?}"))
            .unwrap_or_else(|e| panic!("{text:?} should parse, got {e:?}"))
    }
    fn err(text: &str) -> ClipError {
        parse_message(text, MAX)
            .unwrap_or_else(|| panic!("no link found in {text:?}"))
            .expect_err("should be rejected")
    }
    fn times(text: &str) -> (u32, u32) {
        let c = ok(text).clip;
        (c.start_ms, c.end_ms)
    }

    // ---- parse_time ----

    #[test]
    fn time_formats() {
        assert_eq!(parse_time("5"), Some(5_000));
        assert_eq!(parse_time("0"), Some(0));
        assert_eq!(parse_time("90"), Some(90_000));
        assert_eq!(parse_time("0:42"), Some(42_000));
        assert_eq!(parse_time("1:02"), Some(62_000));
        assert_eq!(parse_time("12:34"), Some(754_000));
        assert_eq!(parse_time("1:00:05"), Some(3_605_000));
        assert_eq!(parse_time("01:02:03"), Some(3_723_000));
    }

    #[test]
    fn fractional_seconds() {
        assert_eq!(parse_time("42.5"), Some(42_500));
        assert_eq!(parse_time("0:05.25"), Some(5_250));
        assert_eq!(parse_time("1:00:05.5"), Some(3_605_500));
        assert_eq!(parse_time("5,5"), Some(5_500));
        assert_eq!(parse_time("5.123456"), Some(5_123), "extra digits are cut");
        assert_eq!(parse_time("5.007"), Some(5_007));
    }

    #[test]
    fn leading_zeros_are_fine() {
        assert_eq!(parse_time("00:05"), Some(5_000));
        assert_eq!(parse_time("005"), Some(5_000));
        assert_eq!(parse_time("00:00:00"), Some(0));
        assert_eq!(parse_time("007:08"), Some(428_000));
    }

    #[test]
    fn seconds_after_a_colon_need_two_digits() {
        assert_eq!(parse_time("1:5"), None);
        assert_eq!(parse_time("1:005"), None);
        assert_eq!(parse_time("1:2:03"), None);
        assert_eq!(parse_time("1:02:3"), None);
    }

    #[test]
    fn sixty_or_more_after_a_colon_is_rejected() {
        assert_eq!(parse_time("0:60"), None);
        assert_eq!(parse_time("1:75"), None);
        assert_eq!(parse_time("1:60:00"), None);
        assert_eq!(parse_time("1:00:60"), None);
        assert_eq!(parse_time("0:59"), Some(59_000));
    }

    #[test]
    fn minutes_before_the_colon_may_exceed_59() {
        assert_eq!(parse_time("75:00"), Some(4_500_000));
    }

    #[test]
    fn garbage_times_are_rejected() {
        for bad in [
            "", ":", "::", ":5", "5:", "1::05", "a", "1a", "5s", "1m2s", "-5", "+5", "1:+5", "5.",
            ".5", ".", "5.x", "5.5.5", "1.5:00", "1:2:3:4", " 5", "5 ", "0x10", "1e3", "NaN",
            "inf",
        ] {
            assert_eq!(parse_time(bad), None, "{bad:?} should be rejected");
        }
    }

    #[test]
    fn unicode_digits_are_rejected() {
        assert_eq!(parse_time("٤٢"), None); // Arabic-Indic
        assert_eq!(parse_time("４２"), None); // full-width
        assert_eq!(parse_time("1:٠٥"), None);
        assert_eq!(parse_time("²"), None);
    }

    #[test]
    fn huge_times_are_rejected_without_overflow() {
        assert_eq!(parse_time("99999999999999999999"), None);
        assert_eq!(parse_time("1000000"), None, "seven digits");
        assert_eq!(parse_time("999999:59:59"), None);
        assert_eq!(
            parse_time("86400"),
            Some(86_400_000),
            "exactly 24 h is the cap"
        );
        assert_eq!(parse_time("86401"), None);
        assert_eq!(parse_time("24:00:00"), Some(86_400_000));
        assert_eq!(parse_time("24:00:01"), None);
    }

    // ---- link t= parsing ----

    #[test]
    fn link_times() {
        assert_eq!(parse_link_time("83"), Some(83_000));
        assert_eq!(parse_link_time("83s"), Some(83_000));
        assert_eq!(parse_link_time("1m23s"), Some(83_000));
        assert_eq!(parse_link_time("1m"), Some(60_000));
        assert_eq!(parse_link_time("1h2m3s"), Some(3_723_000));
        assert_eq!(parse_link_time("1m23"), Some(83_000));
        assert_eq!(parse_link_time("0"), Some(0));
    }

    #[test]
    fn bad_link_times() {
        for bad in [
            "",
            "s",
            "m1",
            "1x",
            "1.5",
            "-5",
            "1m-2s",
            "abc",
            "99999999999999999999s",
            "100000h",
        ] {
            assert_eq!(parse_link_time(bad), None, "{bad:?}");
        }
    }

    // ---- full messages: the documented examples ----

    #[test]
    fn short_link_with_title_and_tag() {
        let r = ok("https://youtu.be/dQw4w9WgXcQ 0:42 0:50 never gonna #rick");
        assert_eq!(
            r.clip,
            Clip {
                video_id: ID.into(),
                start_ms: 42_000,
                end_ms: 50_000
            }
        );
        assert_eq!(r.rest, "never gonna #rick");
    }

    #[test]
    fn watch_link_with_t_and_dash_range() {
        let r = ok("https://www.youtube.com/watch?v=dQw4w9WgXcQ&t=30s 1:02-1:09 title");
        assert_eq!((r.clip.start_ms, r.clip.end_ms), (62_000, 69_000));
        assert_eq!(r.rest, "title");
    }

    #[test]
    fn shorts_without_scheme_and_bare_seconds() {
        let r = ok("youtube.com/shorts/dQw4w9WgXcQ 5 12");
        assert_eq!((r.clip.start_ms, r.clip.end_ms), (5_000, 12_000));
        assert_eq!(r.rest, "");
    }

    #[test]
    fn music_link_with_hours_and_fractions() {
        let r = ok("music.youtube.com/watch?v=dQw4w9WgXcQ 1:00:05.5 1:00:12");
        assert_eq!((r.clip.start_ms, r.clip.end_ms), (3_605_500, 3_612_000));
    }

    // ---- end time optional, ?t= ----

    #[test]
    fn only_a_start_runs_for_the_maximum_length() {
        let r = ok("https://youtu.be/dQw4w9WgXcQ 1:23");
        assert_eq!((r.clip.start_ms, r.clip.end_ms), (83_000, 103_000));
        assert_eq!(r.rest, "");
    }

    #[test]
    fn default_length_follows_the_configured_maximum() {
        let r = parse_message("youtu.be/dQw4w9WgXcQ 10", 7)
            .unwrap()
            .unwrap();
        assert_eq!((r.clip.start_ms, r.clip.end_ms), (10_000, 17_000));
    }

    #[test]
    fn start_then_title_without_end() {
        let r = ok("youtu.be/dQw4w9WgXcQ 1:23 bruh moment #bruh");
        assert_eq!((r.clip.start_ms, r.clip.end_ms), (83_000, 103_000));
        assert_eq!(r.rest, "bruh moment #bruh");
    }

    #[test]
    fn start_end_title_example_from_help() {
        let r = ok("youtu.be/dQw4w9WgXcQ 1:23 1:30 bruh moment #bruh");
        assert_eq!((r.clip.start_ms, r.clip.end_ms), (83_000, 90_000));
        assert_eq!(r.rest, "bruh moment #bruh");
    }

    #[test]
    fn start_from_the_links_own_timestamp() {
        for url in [
            "https://youtu.be/dQw4w9WgXcQ?t=83",
            "https://youtu.be/dQw4w9WgXcQ?t=83s",
            "https://youtu.be/dQw4w9WgXcQ?t=1m23s",
            "https://www.youtube.com/watch?v=dQw4w9WgXcQ&t=83s",
            "https://www.youtube.com/watch?t=83&v=dQw4w9WgXcQ",
            "https://www.youtube.com/watch?v=dQw4w9WgXcQ&start=83",
            "https://www.youtube.com/watch?v=dQw4w9WgXcQ#t=83",
            "https://www.youtube.com/embed/dQw4w9WgXcQ?start=83",
        ] {
            assert_eq!(times(url), (83_000, 103_000), "{url}");
        }
    }

    #[test]
    fn link_timestamp_with_title() {
        let r = ok("https://youtu.be/dQw4w9WgXcQ?t=83 bruh #bruh");
        assert_eq!((r.clip.start_ms, r.clip.end_ms), (83_000, 103_000));
        assert_eq!(r.rest, "bruh #bruh");
    }

    #[test]
    fn typed_start_beats_the_links_t() {
        assert_eq!(
            times("https://youtu.be/dQw4w9WgXcQ?t=83 5"),
            (5_000, 25_000)
        );
    }

    #[test]
    fn typed_start_and_end_beat_the_links_t() {
        assert_eq!(
            times("https://youtu.be/dQw4w9WgXcQ?t=83 5 9"),
            (5_000, 9_000)
        );
        assert_eq!(times("youtu.be/dQw4w9WgXcQ?t=83 5-9"), (5_000, 9_000));
    }

    #[test]
    fn a_broken_typed_time_does_not_fall_back_to_the_links_t() {
        assert_eq!(
            err("youtu.be/dQw4w9WgXcQ?t=83 1:5"),
            ClipError::BadTime("1:5".into())
        );
    }

    #[test]
    fn unreadable_link_t_counts_as_no_start() {
        assert_eq!(err("youtu.be/dQw4w9WgXcQ?t=soon"), ClipError::MissingStart);
        assert_eq!(err("youtu.be/dQw4w9WgXcQ?t="), ClipError::MissingStart);
        // ...but a typed start rescues it
        assert_eq!(times("youtu.be/dQw4w9WgXcQ?t=soon 3"), (3_000, 23_000));
    }

    #[test]
    fn link_t_zero_is_a_valid_start() {
        assert_eq!(times("youtu.be/dQw4w9WgXcQ?t=0"), (0, 20_000));
    }

    // ---- separators ----

    #[test]
    fn range_separators() {
        for text in [
            "youtu.be/dQw4w9WgXcQ 1:02 1:09",
            "youtu.be/dQw4w9WgXcQ 1:02-1:09",
            "youtu.be/dQw4w9WgXcQ 1:02 - 1:09",
            "youtu.be/dQw4w9WgXcQ 1:02 – 1:09",
            "youtu.be/dQw4w9WgXcQ 1:02–1:09",
            "youtu.be/dQw4w9WgXcQ 1:02 to 1:09",
            "youtu.be/dQw4w9WgXcQ 1:02 TO 1:09",
            "youtu.be/dQw4w9WgXcQ 1:02 → 1:09",
        ] {
            assert_eq!(times(text), (62_000, 69_000), "{text}");
        }
    }

    #[test]
    fn dangling_separator_is_not_part_of_the_title() {
        let r = ok("youtu.be/dQw4w9WgXcQ 5 - hello");
        assert_eq!(r.rest, "hello");
        assert_eq!(r.clip.start_ms, 5_000);
    }

    #[test]
    fn extra_spaces_tabs_and_newlines() {
        let r = ok("  youtu.be/dQw4w9WgXcQ \t 0:42   \n 0:50    never   gonna  ");
        assert_eq!((r.clip.start_ms, r.clip.end_ms), (42_000, 50_000));
        assert_eq!(r.rest, "never gonna");
    }

    #[test]
    fn link_on_its_own_line_before_the_times() {
        assert_eq!(
            times("https://youtu.be/dQw4w9WgXcQ\n0:42 0:50"),
            (42_000, 50_000)
        );
    }

    // ---- limits ----

    #[test]
    fn end_must_be_after_start() {
        assert_eq!(
            err("youtu.be/dQw4w9WgXcQ 50 42"),
            ClipError::EndNotAfterStart
        );
        assert_eq!(
            err("youtu.be/dQw4w9WgXcQ 50 50"),
            ClipError::EndNotAfterStart
        );
        assert_eq!(
            err("youtu.be/dQw4w9WgXcQ 50-42"),
            ClipError::EndNotAfterStart
        );
        assert_eq!(
            err("youtu.be/dQw4w9WgXcQ 5.5 5.5"),
            ClipError::EndNotAfterStart
        );
    }

    #[test]
    fn clip_length_limit_matches_uploads() {
        assert!(
            parse_message("youtu.be/dQw4w9WgXcQ 0 20", MAX)
                .unwrap()
                .is_ok()
        );
        // half a second of slack, like media::too_long
        assert!(
            parse_message("youtu.be/dQw4w9WgXcQ 0 20.5", MAX)
                .unwrap()
                .is_ok()
        );
        assert!(matches!(
            err("youtu.be/dQw4w9WgXcQ 0 20.6"),
            ClipError::TooLong { max: 20, .. }
        ));
        assert!(matches!(
            err("youtu.be/dQw4w9WgXcQ 0:00 1:00"),
            ClipError::TooLong { .. }
        ));
    }

    #[test]
    fn explicit_span_over_the_limit_names_the_limit() {
        let text = err("youtu.be/dQw4w9WgXcQ 0:10 1:10").reply(MAX);
        assert!(text.contains("60 s long; the limit is 20 s"), "{text}");
    }

    #[test]
    fn limit_comes_from_the_argument() {
        assert!(
            parse_message("youtu.be/dQw4w9WgXcQ 0 30", 30)
                .unwrap()
                .is_ok()
        );
        assert!(matches!(
            parse_message("youtu.be/dQw4w9WgXcQ 0 30", 10).unwrap(),
            Err(ClipError::TooLong { max: 10, .. })
        ));
    }

    #[test]
    fn zero_limit_still_cannot_overflow() {
        // MAX_CLIP_SECONDS=0: only an (impossible) 0.5 s clip would pass.
        assert!(parse_message("youtu.be/dQw4w9WgXcQ 5", 0).unwrap().is_err());
        // start + a huge limit must not overflow either
        let r = parse_message("youtu.be/dQw4w9WgXcQ 86400", u32::MAX);
        assert!(r.is_some());
    }

    #[test]
    fn hour_long_start_with_default_end() {
        assert_eq!(
            times("youtu.be/dQw4w9WgXcQ 1:00:05.5"),
            (3_605_500, 3_625_500)
        );
    }

    // ---- bad times ----

    #[test]
    fn missing_times_gives_usage() {
        assert_eq!(err("https://youtu.be/dQw4w9WgXcQ"), ClipError::MissingStart);
        assert_eq!(
            err("https://youtu.be/dQw4w9WgXcQ never gonna"),
            ClipError::MissingStart
        );
        assert_eq!(err("youtu.be/dQw4w9WgXcQ #rick"), ClipError::MissingStart);
    }

    #[test]
    fn invalid_times_are_named() {
        assert_eq!(
            err("youtu.be/dQw4w9WgXcQ 1:5 1:30"),
            ClipError::BadTime("1:5".into())
        );
        assert_eq!(
            err("youtu.be/dQw4w9WgXcQ 1:30 1:75"),
            ClipError::BadTime("1:75".into())
        );
        assert_eq!(
            err("youtu.be/dQw4w9WgXcQ 5 12abc"),
            ClipError::BadTime("12abc".into())
        );
        assert_eq!(
            err("youtu.be/dQw4w9WgXcQ ٤٢ ٥٠"),
            ClipError::BadTime("٤٢".into())
        );
        assert_eq!(
            err("youtu.be/dQw4w9WgXcQ -5"),
            ClipError::BadTime("-5".into())
        );
        assert_eq!(
            err("youtu.be/dQw4w9WgXcQ -5 10"),
            ClipError::BadTime("-5".into())
        );
        assert_eq!(
            err("youtu.be/dQw4w9WgXcQ 1-2-3"),
            ClipError::BadTime("1-2-3".into())
        );
        assert_eq!(
            err("youtu.be/dQw4w9WgXcQ 0:10-"),
            ClipError::BadTime("0:10-".into())
        );
    }

    #[test]
    fn huge_times_in_a_message_are_rejected() {
        assert!(matches!(
            err("youtu.be/dQw4w9WgXcQ 99999999999 5"),
            ClipError::BadTime(_)
        ));
        assert!(matches!(
            err("youtu.be/dQw4w9WgXcQ 0 9999999999999"),
            ClipError::BadTime(_)
        ));
    }

    #[test]
    fn a_title_starting_with_a_digit_after_the_times_is_fine() {
        let r = ok("youtu.be/dQw4w9WgXcQ 0:42 0:50 99 luftballons");
        assert_eq!(r.rest, "99 luftballons");
    }

    // ---- URL forms ----

    #[test]
    fn url_variants() {
        let variants = [
            "https://youtu.be/dQw4w9WgXcQ",
            "http://youtu.be/dQw4w9WgXcQ",
            "youtu.be/dQw4w9WgXcQ",
            "HTTPS://YOUTU.BE/dQw4w9WgXcQ",
            "https://YouTube.com/watch?v=dQw4w9WgXcQ",
            "https://WWW.YOUTUBE.COM/watch?v=dQw4w9WgXcQ",
            "https://m.youtube.com/watch?v=dQw4w9WgXcQ",
            "m.youtube.com/watch?v=dQw4w9WgXcQ",
            "https://music.youtube.com/watch?v=dQw4w9WgXcQ&si=abc",
            "https://www.youtube.com/shorts/dQw4w9WgXcQ",
            "https://www.youtube.com/shorts/dQw4w9WgXcQ?feature=share",
            "https://www.youtube.com/embed/dQw4w9WgXcQ",
            "https://www.youtube.com/live/dQw4w9WgXcQ",
            "https://www.youtube.com/v/dQw4w9WgXcQ",
            "https://youtu.be/dQw4w9WgXcQ?si=tracking",
            "https://youtu.be/dQw4w9WgXcQ/",
            "https://www.youtube.com/watch?feature=share&v=dQw4w9WgXcQ",
        ];
        for url in variants {
            let r = ok(&format!("{url} 1 2"));
            assert_eq!(r.clip.video_id, ID, "{url}");
            assert_eq!((r.clip.start_ms, r.clip.end_ms), (1_000, 2_000), "{url}");
        }
    }

    #[test]
    fn playlist_parameter_is_ignored() {
        let r = ok("https://www.youtube.com/watch?v=dQw4w9WgXcQ&list=PLabcdef&index=3 1 2");
        assert_eq!(r.clip.video_id, ID);
        let r = ok("https://youtu.be/dQw4w9WgXcQ?list=PLabcdef 1 2");
        assert_eq!(r.clip.video_id, ID);
    }

    #[test]
    fn playlist_only_links_are_rejected() {
        assert_eq!(
            err("https://www.youtube.com/playlist?list=PLabcdef 1 2"),
            ClipError::BadLink
        );
        assert_eq!(
            err("https://www.youtube.com/watch?list=PLabcdef 1 2"),
            ClipError::BadLink
        );
    }

    #[test]
    fn id_case_is_preserved() {
        let r = ok("youtu.be/AbCdEfGhIjK 1 2");
        assert_eq!(r.clip.video_id, "AbCdEfGhIjK");
        // even when the host is upper case (the ID offset must line up)
        let r = ok("HTTPS://YOUTU.BE/AbCdEfGhIjK 1 2");
        assert_eq!(r.clip.video_id, "AbCdEfGhIjK");
    }

    #[test]
    fn ids_with_dashes_and_underscores() {
        let r = ok("youtu.be/-_-_-_-_-_- 1 2");
        assert_eq!(r.clip.video_id, "-_-_-_-_-_-");
        assert_eq!(r.clip.unique_id(), "yt--_-_-_-_-_--1000-2000");
    }

    #[test]
    fn wrapped_links() {
        for url in [
            "<https://youtu.be/dQw4w9WgXcQ>",
            "(https://youtu.be/dQw4w9WgXcQ)",
            "\"https://youtu.be/dQw4w9WgXcQ\"",
            "[https://youtu.be/dQw4w9WgXcQ]",
            "https://youtu.be/dQw4w9WgXcQ.",
            "https://youtu.be/dQw4w9WgXcQ,",
            "https://youtu.be/dQw4w9WgXcQ!",
            "“https://youtu.be/dQw4w9WgXcQ”",
        ] {
            assert_eq!(ok(&format!("{url} 1 2")).clip.video_id, ID, "{url}");
        }
    }

    #[test]
    fn text_before_the_link_joins_the_title() {
        let r = ok("check this https://youtu.be/dQw4w9WgXcQ 1 2 #fun");
        assert_eq!(r.rest, "check this #fun");
    }

    #[test]
    fn first_link_is_the_source_and_a_link_in_the_title_is_just_text() {
        let r = ok("youtu.be/dQw4w9WgXcQ 1 2 see https://youtu.be/AAAAAAAAAAA now");
        assert_eq!(r.clip.video_id, ID);
        assert_eq!(r.rest, "see https://youtu.be/AAAAAAAAAAA now");
    }

    #[test]
    fn first_link_decides_even_if_it_is_bad() {
        assert_eq!(
            err("youtu.be/short 1 2 youtu.be/dQw4w9WgXcQ"),
            ClipError::BadLink
        );
    }

    #[test]
    fn non_youtube_links_are_not_ours() {
        for text in [
            "https://example.com/watch?v=dQw4w9WgXcQ 1 2",
            "https://vimeo.com/123456 1 2",
            "https://notyoutube.com/watch?v=dQw4w9WgXcQ 1 2",
            "https://youtube.com.evil.com/watch?v=dQw4w9WgXcQ 1 2",
            "https://evil.com/youtu.be/dQw4w9WgXcQ 1 2",
            "https://youtube.com@evil.com/watch?v=dQw4w9WgXcQ 1 2",
            "https://evil.com/?u=youtube.com/watch?v=dQw4w9WgXcQ 1 2",
            "ftp://youtu.be/dQw4w9WgXcQ 1 2",
            "just some words",
            "",
            "   ",
            "0:42 0:50",
        ] {
            assert!(parse_message(text, MAX).is_none(), "{text:?}");
        }
    }

    #[test]
    fn bad_video_ids_are_rejected() {
        for url in [
            "https://youtu.be/",
            "https://youtu.be",
            "https://youtu.be/dQw4w9WgXc",    // 10
            "https://youtu.be/dQw4w9WgXcQQ",  // 12
            "https://youtu.be/dQw4w9WgX!Q",   // bad char
            "https://youtu.be/dQw4w9WgXc%51", // percent-encoded
            "https://youtu.be/dQw4w9WgXc.",   // dot (also not trimmed to valid)
            "https://youtu.be/dQw4w9WgXcé",   // non-ASCII, 12 bytes
            "https://youtu.be/dQw4w9WgXé",    // non-ASCII, 11 bytes
            "https://www.youtube.com/watch?v=",
            "https://www.youtube.com/watch?v=short",
            "https://www.youtube.com/watch",
            "https://www.youtube.com/",
            "https://www.youtube.com/@somechannel",
            "https://www.youtube.com/shorts/",
            "https://youtu.be/dQw4w9WgXcQ;rm",
            "https://youtu.be/dQw4w9WgXcQ$(x)",
        ] {
            assert_eq!(
                parse_message(&format!("{url} 1 2"), MAX)
                    .unwrap()
                    .unwrap_err(),
                ClipError::BadLink,
                "{url}"
            );
        }
    }

    #[test]
    fn id_validation() {
        assert!(is_valid_video_id("dQw4w9WgXcQ"));
        assert!(is_valid_video_id("___________"));
        assert!(!is_valid_video_id(""));
        assert!(!is_valid_video_id("dQw4w9WgXc"));
        assert!(!is_valid_video_id("dQw4w9WgXcQ "));
        assert!(!is_valid_video_id("dQw4w9WgXc/"));
        assert!(!is_valid_video_id("dQw4w9WgXc\n"));
        assert!(!is_valid_video_id("dQw4w9WgXc\0"));
    }

    // ---- unique id / file names ----

    #[test]
    fn unique_id_format() {
        let r = ok("youtu.be/dQw4w9WgXcQ 0:42 0:50");
        assert_eq!(r.clip.unique_id(), "yt-dQw4w9WgXcQ-42000-50000");
    }

    #[test]
    fn same_clip_written_differently_has_the_same_id() {
        let a = ok("https://youtu.be/dQw4w9WgXcQ 0:42 0:50")
            .clip
            .unique_id();
        let b = ok("https://www.youtube.com/watch?v=dQw4w9WgXcQ&t=5 42-50.0 other title")
            .clip
            .unique_id();
        let c = ok("youtube.com/shorts/dQw4w9WgXcQ 00:42.000 00:00:50")
            .clip
            .unique_id();
        assert_eq!(a, b);
        assert_eq!(a, c);
        let d = ok("https://youtu.be/dQw4w9WgXcQ 0:42 0:51")
            .clip
            .unique_id();
        assert_ne!(a, d);
    }

    #[test]
    fn unique_id_is_filesystem_safe_for_any_accepted_input() {
        for text in [
            "youtu.be/-_-_-_-_-_- 1 2",
            "youtu.be/AbCdEfGhIjK 1:00:05.5 1:00:12",
            "youtu.be/dQw4w9WgXcQ 86380 86400",
            "youtu.be/dQw4w9WgXcQ 0 0.5",
        ] {
            let id = ok(text).clip.unique_id();
            assert!(id.starts_with("yt-"), "{id}");
            assert!(
                id.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'),
                "{id}"
            );
            // no path tricks, and short enough for any file system
            assert!(!id.contains(['/', '\\', '.', '\0', ' ']));
            assert!(id.len() < 100);
            // joining it onto a directory keeps the file inside it
            let p = Path::new("/data/originals").join(format!("{id}.mka"));
            assert_eq!(p.parent(), Some(Path::new("/data/originals")));
        }
    }

    #[test]
    fn canonical_url_uses_only_the_id() {
        let r = ok("HTTP://m.YouTube.com/watch?v=dQw4w9WgXcQ&list=PLx&t=9&evil=$(rm) 1 2");
        assert_eq!(
            r.clip.canonical_url(),
            "https://www.youtube.com/watch?v=dQw4w9WgXcQ"
        );
    }

    // ---- error replies and how-to text ----

    #[test]
    fn howto_mentions_the_configured_limit() {
        let h = howto(20);
        assert!(h.contains("20 s from 0:43"), "{h}");
        assert!(h.contains("at most 20 s"));
        let h = howto(7);
        assert!(h.contains("7 s from 0:43"));
        assert!(h.contains("at most 7 s"));
        assert!(h.contains("keeps 7 s"));
        assert!(!h.contains("20 s"));
    }

    #[test]
    fn howto_covers_uploads_forwards_and_youtube() {
        let h = howto(20);
        assert!(h.contains("youtu.be/dQw4w9WgXcQ 0:43 0:50"));
        assert!(h.contains("?t=43"));
        assert!(h.contains("83, 1:23 or 1:02:03"));
        assert!(h.contains("overrides"));
        assert!(h.contains("forward"));
        assert!(h.contains("reply to it"));
        assert!(h.contains("0:05 0:12 bruh moment #bruh"));
    }

    #[test]
    fn howto_lists_with_plain_dashes() {
        // "•" renders oddly in Telegram, so the list uses "- ".
        let h = howto(20);
        assert!(!h.contains('•'), "{h}");
        let items = h.lines().filter(|l| l.starts_with("- ")).count();
        assert_eq!(items, 3, "{h}");
    }

    #[test]
    fn howto_heading_differs_from_the_help_heading() {
        // /help starts with "🔊 Sound-meme bot" and then shows the how-to, so
        // the how-to gets its own emoji instead of a second speaker.
        assert!(howto(20).starts_with("💡 How to add a sound:"));
        assert!(!howto(20).contains('🔊'));
    }

    #[test]
    fn the_howto_youtube_examples_do_what_they_say() {
        // Each example line is "<what to send> → <what you get>": parse the
        // left side and check it against the times the right side promises.
        let h = howto(20);
        let examples: Vec<(&str, &str)> = h
            .lines()
            .filter_map(|l| l.trim().split_once(" → "))
            .collect();
        assert_eq!(examples.len(), 3, "{h}");
        for (send, promise) in examples {
            let clip = parse_message(send, 20)
                .unwrap_or_else(|| panic!("no link in {send:?}"))
                .unwrap_or_else(|e| panic!("{send:?} should parse, got {e:?}"))
                .clip;
            let expected = match promise {
                "20 s from 0:43" | "uses the link's own timestamp" => (43_000, 63_000),
                "just 0:43–0:50 bruh moment #bruh" | "just 0:43–0:50" => (43_000, 50_000),
                other => panic!("unexpected promise {other:?}"),
            };
            assert_eq!((clip.start_ms, clip.end_ms), expected, "{send:?}");
        }
    }

    #[test]
    fn every_error_reply_explains_how_to_do_it_right() {
        for e in [
            ClipError::MissingStart,
            ClipError::BadTime("1:5".into()),
            ClipError::EndNotAfterStart,
            ClipError::TooLong {
                secs: 60.0,
                max: 12,
            },
            ClipError::BadLink,
        ] {
            let reply = e.reply(12);
            assert!(reply.starts_with("❌ "), "{reply}");
            assert!(reply.contains(&howto(12)), "{reply}");
            assert!(reply.contains("12 s"), "{reply}");
        }
    }

    #[test]
    fn error_replies_name_the_problem() {
        assert!(
            ClipError::BadTime("1:5".into())
                .reply(20)
                .contains("\"1:5\"")
        );
        assert!(ClipError::MissingStart.reply(20).contains("start time"));
        assert!(
            ClipError::EndNotAfterStart
                .reply(20)
                .contains("after the start")
        );
        assert!(ClipError::BadLink.reply(20).contains("link"));
    }

    // ---- download: without JavaScript first, then with it ----
    //
    // A fake yt-dlp (a shell script) that logs its arguments to `calls` and
    // behaves as told, separately for runs with and without JavaScript:
    // `ok`, `unknown` (an error we don't recognise), `private` (one we do), or
    // `leftover` (writes a file, then fails with an unknown error).

    #[cfg(unix)]
    fn fake_ytdlp(dir: &Path, without_js: &str, with_js: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let log = dir.join("calls");
        let script = format!(
            r#"#!/bin/sh
echo "$*" >> "{log}"
out=""; prev=""
for a in "$@"; do [ "$prev" = "-o" ] && out="$a"; prev="$a"; done
dir=$(dirname "$out")
case " $* " in *" --no-js-runtimes "*) mode={without_js} ;; *) mode={with_js} ;; esac
case $mode in
  ok) printf x > "$dir/clip.webm"; echo "Fake title" ;;
  leftover) printf x > "$dir/clip.m4a"; echo "ERROR: Requested format is not available" >&2; exit 1 ;;
  unknown) echo "ERROR: Requested format is not available" >&2; exit 1 ;;
  private) echo "ERROR: Private video. Sign in if you've been granted access" >&2; exit 1 ;;
esac
"#,
            log = log.display()
        );
        let path = dir.join("yt-dlp");
        std::fs::write(&path, script).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    #[cfg(unix)]
    fn calls(dir: &Path) -> Vec<String> {
        std::fs::read_to_string(dir.join("calls"))
            .unwrap_or_default()
            .lines()
            .map(String::from)
            .collect()
    }

    #[cfg(unix)]
    fn a_clip() -> Clip {
        Clip {
            video_id: ID.to_string(),
            start_ms: 43_000,
            end_ms: 53_000,
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn without_javascript_is_tried_first_and_is_enough() {
        let (bin, work) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let ytdlp = fake_ytdlp(bin.path(), "ok", "ok");
        let got = download(&ytdlp, &a_clip(), work.path()).await.unwrap();
        assert_eq!(got.path, work.path().join("clip.webm"));
        assert_eq!(got.title, "Fake title");
        let calls = calls(bin.path());
        assert_eq!(calls.len(), 1, "{calls:?}");
        assert!(calls[0].contains("--no-js-runtimes"), "{calls:?}");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn an_unknown_failure_is_retried_with_javascript_in_a_clean_folder() {
        let (bin, work) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let ytdlp = fake_ytdlp(bin.path(), "leftover", "ok");
        let got = download(&ytdlp, &a_clip(), work.path()).await.unwrap();
        // Without the clean-up there would be two clip.* files and no answer.
        assert_eq!(got.path, work.path().join("clip.webm"));
        assert!(!work.path().join("clip.m4a").exists());
        let calls = calls(bin.path());
        assert_eq!(calls.len(), 2, "{calls:?}");
        assert!(calls[0].contains("--no-js-runtimes"));
        assert!(!calls[1].contains("--no-js-runtimes"), "{calls:?}");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_recognised_failure_is_not_retried() {
        let (bin, work) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let ytdlp = fake_ytdlp(bin.path(), "private", "ok");
        let e = download(&ytdlp, &a_clip(), work.path()).await.unwrap_err();
        assert!(
            e.downcast_ref::<crate::jobs::UserError>().is_some(),
            "{e:#}"
        );
        assert!(e.to_string().contains("private"), "{e:#}");
        assert_eq!(calls(bin.path()).len(), 1, "same answer either way");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn failing_both_ways_is_an_unknown_ytdlp_failure() {
        let (bin, work) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let ytdlp = fake_ytdlp(bin.path(), "unknown", "unknown");
        let e = download(&ytdlp, &a_clip(), work.path()).await.unwrap_err();
        // Counted by the "yt-dlp looks broken" alert (health::YtdlpStreak).
        assert!(e.downcast_ref::<YtdlpFailed>().is_some(), "{e:#}");
        assert_eq!(calls(bin.path()).len(), 2);
    }

    #[test]
    fn only_the_light_attempt_turns_javascript_off() {
        let clip = Clip {
            video_id: ID.to_string(),
            start_ms: 0,
            end_ms: 1_000,
        };
        let args = |js| -> Vec<String> {
            ytdlp_args(&clip, Path::new("/w"), js)
                .iter()
                .map(|a| a.to_string_lossy().into_owned())
                .collect()
        };
        let off = args(Js::Off);
        let flag = off.iter().position(|a| a == "--no-js-runtimes").unwrap();
        let urls = off.iter().position(|a| a == "--").unwrap();
        assert!(flag < urls, "an option, not a URL: {off:?}");
        assert_eq!(off.iter().filter(|a| *a == "--no-js-runtimes").count(), 1);
        assert!(!args(Js::On).iter().any(|a| a.contains("js-runtimes")));
    }

    // ---- command construction ----

    fn args(clip: &Clip) -> Vec<String> {
        ytdlp_args(clip, Path::new("/data/tmp/job1"), Js::On)
            .iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect()
    }

    fn clip(start_ms: u32, end_ms: u32) -> Clip {
        Clip {
            video_id: ID.into(),
            start_ms,
            end_ms,
        }
    }

    #[test]
    fn command_line_is_exactly_what_we_expect() {
        assert_eq!(
            args(&clip(42_000, 50_500)),
            [
                "--download-sections",
                "*42.000-50.500",
                "--force-keyframes-at-cuts",
                "-f",
                "bestaudio",
                "--no-playlist",
                "--no-progress",
                "--quiet",
                "--no-simulate",
                "--print",
                "after_move:%(title).200s",
                "--max-filesize",
                "50M",
                "--socket-timeout",
                "15",
                "-o",
                "/data/tmp/job1/clip.%(ext)s",
                "--",
                "https://www.youtube.com/watch?v=dQw4w9WgXcQ",
            ]
        );
    }

    #[test]
    fn only_the_id_and_the_times_come_from_the_user() {
        // A message full of hostile text around a valid link and times.
        let r =
            ok("youtu.be/dQw4w9WgXcQ?t=1&list=--exec%20id 3 7 $(reboot) ; --exec 'rm -rf /' #x");
        let a = args(&r.clip);
        assert!(
            !a.iter()
                .any(|x| x.contains("reboot") || x.contains("exec") || x.contains("rm"))
        );
        // Every argument is either one of our fixed flags or contains the ID / formatted times.
        let from_user: Vec<&String> = a
            .iter()
            .filter(|x| x.contains(ID) || x.contains("3.000") || x.contains("7.000"))
            .collect();
        assert_eq!(from_user.len(), 2, "{from_user:?}");
        assert_eq!(from_user[0], "*3.000-7.000");
        assert_eq!(from_user[1], "https://www.youtube.com/watch?v=dQw4w9WgXcQ");
    }

    #[test]
    fn url_comes_last_after_the_option_terminator() {
        let a = args(&clip(0, 1_000));
        let n = a.len();
        assert_eq!(a[n - 2], "--");
        assert!(a[n - 1].starts_with("https://www.youtube.com/watch?v="));
    }

    #[test]
    fn section_times_are_formatted_with_milliseconds() {
        assert_eq!(format_secs(0), "0.000");
        assert_eq!(format_secs(5), "0.005");
        assert_eq!(format_secs(3_605_500), "3605.500");
        assert_eq!(format_secs(86_400_000), "86400.000");
        let a = args(&clip(3_605_500, 3_612_000));
        assert_eq!(a[1], "*3605.500-3612.000");
    }

    // ---- finding the output file ----

    fn names(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn finds_the_single_output_whatever_its_extension() {
        assert_eq!(pick_output(&names(&["clip.webm"])), Some("clip.webm"));
        assert_eq!(pick_output(&names(&["clip.m4a"])), Some("clip.m4a"));
        assert_eq!(
            pick_output(&names(&["clip.opus", "other"])),
            Some("clip.opus")
        );
    }

    #[test]
    fn unfinished_files_do_not_count() {
        assert_eq!(pick_output(&names(&["clip.webm.part"])), None);
        assert_eq!(
            pick_output(&names(&["clip.webm.ytdl", "clip.webm"])),
            Some("clip.webm")
        );
        assert_eq!(pick_output(&names(&["clip.temp.webm.tmp"])), None);
    }

    #[test]
    fn no_output_or_ambiguous_output_is_none() {
        assert_eq!(pick_output(&[]), None);
        assert_eq!(pick_output(&names(&["input", "original.mka"])), None);
        assert_eq!(
            pick_output(&names(&["clipboard.webm"])),
            None,
            "needs the 'clip.' prefix"
        );
        assert_eq!(pick_output(&names(&["clip.webm", "clip.m4a"])), None);
    }

    #[test]
    fn title_is_the_first_nonempty_line() {
        assert_eq!(parse_title("Me at the zoo\n"), "Me at the zoo");
        assert_eq!(parse_title("\n  \nHello \nsecond line\n"), "Hello");
        assert_eq!(parse_title("Windows\r\n"), "Windows");
    }

    #[test]
    fn missing_title_gets_a_default_and_long_ones_are_cut() {
        assert_eq!(parse_title(""), "YouTube clip");
        assert_eq!(parse_title("\n\n"), "YouTube clip");
        let long = "x".repeat(500);
        assert_eq!(
            parse_title(&long).chars().count(),
            crate::text::MAX_TITLE_CHARS
        );
    }

    // ---- error mapping with fake stderr ----

    #[test]
    fn known_failures_get_friendly_messages() {
        let cases = [
            ("ERROR: [youtube] abc: Video unavailable", "unavailable"),
            (
                "ERROR: [youtube] abc: This video is not available",
                "unavailable",
            ),
            (
                "ERROR: [youtube] abc: Video unavailable. This video has been removed by the uploader",
                "unavailable",
            ),
            (
                "ERROR: [youtube] abc: Private video. Sign in if you've been granted access to this video",
                "private",
            ),
            (
                "ERROR: [youtube] abc: Sign in to confirm your age. This video may be inappropriate for some users.",
                "age-restricted",
            ),
            (
                "ERROR: [youtube] abc: Sign in to confirm you’re not a bot. Use --cookies-from-browser",
                "blocking",
            ),
            (
                "ERROR: [youtube] abc: This live event will begin in 2 hours.",
                "Live streams",
            ),
            ("ERROR: [youtube] abc: Premieres in 3 hours", "Live streams"),
            (
                "ERROR: [youtube] abc: Join this channel to get access to members-only content",
                "members",
            ),
            (
                "ERROR: [youtube] abc: The uploader has not made this video available in your country",
                "from where",
            ),
            (
                "ERROR: unable to download video data: HTTP Error 429: Too Many Requests",
                "rate-limiting",
            ),
        ];
        for (stderr, expect) in cases {
            let msg = friendly_error(stderr).unwrap_or_else(|| panic!("unmapped: {stderr}"));
            assert!(msg.contains(expect), "{stderr:?} -> {msg:?}");
        }
    }

    #[test]
    fn private_beats_sign_in_and_is_case_insensitive() {
        assert!(
            friendly_error("PRIVATE VIDEO. SIGN IN IF YOU'VE BEEN GRANTED ACCESS")
                .unwrap()
                .contains("private")
        );
    }

    #[test]
    fn unknown_failures_are_not_mapped() {
        for stderr in [
            "",
            "ERROR: [youtube] abc: Unable to extract player response",
            "ERROR: Unsupported URL: https://example.com",
            "ERROR: ffmpeg exited with code 1",
            "ERROR: Requested format is not available",
            "Segmentation fault",
        ] {
            assert_eq!(friendly_error(stderr), None, "{stderr:?}");
        }
    }

    // ---- real download (needs network + yt-dlp + ffmpeg) ----

    /// Hits the real YouTube, so it can break for reasons we don't control and
    /// is skipped by a plain `cargo test`. Run it with:
    ///
    ///     cargo test youtube::tests::real_download -- --ignored --nocapture
    ///
    /// Uses "Me at the zoo" (the first video on YouTube, 19 s long). Set
    /// `YTDLP_PATH` to use a yt-dlp that isn't on your PATH.
    #[tokio::test]
    #[ignore = "needs network, yt-dlp and ffmpeg"]
    async fn real_download() {
        let ytdlp = std::env::var("YTDLP_PATH").unwrap_or_else(|_| "yt-dlp".into());
        let dir = tempfile::tempdir().unwrap();
        let clip = Clip {
            video_id: "jNQXAC9IVRw".into(),
            start_ms: 5_000,
            end_ms: 8_000,
        };
        let started = std::time::Instant::now();
        let got = download(Path::new(&ytdlp), &clip, dir.path())
            .await
            .unwrap();
        println!("downloaded in {:?}: {:?}", started.elapsed(), got.path);
        assert_eq!(got.title, "Me at the zoo");
        let probe = media::probe(&got.path).await.unwrap();
        // The cut is accurate to well under a second.
        assert!((probe.duration_secs - 3.0).abs() < 0.5, "{probe:?}");
    }

    /// With only a start (end = start + limit) past the end of the video,
    /// yt-dlp just stops at the end.
    #[tokio::test]
    #[ignore = "needs network, yt-dlp and ffmpeg"]
    async fn real_download_stops_at_the_end_of_the_video() {
        let ytdlp = std::env::var("YTDLP_PATH").unwrap_or_else(|_| "yt-dlp".into());
        let dir = tempfile::tempdir().unwrap();
        let clip = Clip {
            video_id: "jNQXAC9IVRw".into(),
            start_ms: 15_000,
            end_ms: 35_000,
        };
        let got = download(Path::new(&ytdlp), &clip, dir.path())
            .await
            .unwrap();
        let probe = media::probe(&got.path).await.unwrap();
        assert!(probe.duration_secs < 5.0, "{probe:?}");
    }

    // ---- parse_upload_text: times at the start of a caption or reply ----

    fn upload(text: &str) -> (Option<(u32, u32)>, String) {
        let (span, rest) =
            parse_upload_text(text, MAX).unwrap_or_else(|e| panic!("{text:?}: {e:?}"));
        (span.map(|s| (s.start_ms, s.end_ms)), rest)
    }

    #[test]
    fn upload_text_with_start_and_end() {
        assert_eq!(
            upload("0:05 0:12 bruh moment #bruh"),
            (Some((5_000, 12_000)), "bruh moment #bruh".into())
        );
        assert_eq!(upload("5 12 bruh"), (Some((5_000, 12_000)), "bruh".into()));
        assert_eq!(upload("0:05-0:12 x"), (Some((5_000, 12_000)), "x".into()));
        assert_eq!(upload("5-12"), (Some((5_000, 12_000)), "".into()));
        assert_eq!(upload("5 - 12 x"), (Some((5_000, 12_000)), "x".into()));
        assert_eq!(upload("5 to 12 x"), (Some((5_000, 12_000)), "x".into()));
        assert_eq!(
            upload("1:02:03.5 1:02:09"),
            (Some((3_723_500, 3_729_000)), "".into())
        );
    }

    #[test]
    fn upload_text_with_only_a_start_keeps_the_maximum() {
        assert_eq!(upload("0:05"), (Some((5_000, 25_000)), "".into()));
        assert_eq!(upload("5"), (Some((5_000, 25_000)), "".into()));
        assert_eq!(upload("12.5"), (Some((12_500, 32_500)), "".into()));
        assert_eq!(
            upload("0:05 bruh moment #bruh"),
            (Some((5_000, 25_000)), "bruh moment #bruh".into())
        );
        let (span, _) = parse_upload_text("0:05", 8).unwrap();
        assert_eq!(span.unwrap().end_ms, 13_000, "limit comes from config");
    }

    #[test]
    fn titles_that_start_with_a_number_are_not_times() {
        for text in [
            "300 spartans #epic",
            "5 minutes of silence",
            "99 luftballons",
            "1917 #movie",
            "12 angry men",
            "3.5 stars",
            "1,000 ways to die",
            "2 fast 2 furious",
            "5 - hello",
            "5 to nowhere",
            "007 theme",
        ] {
            let (span, rest) = upload(text);
            assert_eq!(span, None, "{text}");
            assert_eq!(rest, text.split_whitespace().collect::<Vec<_>>().join(" "));
        }
    }

    #[test]
    fn a_lone_number_is_a_start_time() {
        // Documented trade-off: "1917" alone is 1917 seconds in, not a title.
        assert_eq!(upload("1917").0, Some((1_917_000, 1_937_000)));
    }

    #[test]
    fn no_times_means_the_whole_media() {
        assert_eq!(upload(""), (None, "".into()));
        assert_eq!(upload("   "), (None, "".into()));
        assert_eq!(
            upload("bruh moment #bruh"),
            (None, "bruh moment #bruh".into())
        );
        assert_eq!(upload("#bruh"), (None, "#bruh".into()));
        assert_eq!(
            upload("bruh 0:05 0:12"),
            (None, "bruh 0:05 0:12".into()),
            "times only count at the start"
        );
        assert_eq!(upload("e:mc2"), (None, "e:mc2".into()));
        assert_eq!(upload("a-b"), (None, "a-b".into()));
        assert_eq!(
            upload("2024-01-05 concert"),
            (None, "2024-01-05 concert".into())
        );
        assert_eq!(upload("-5 degrees"), (None, "-5 degrees".into()));
    }

    #[test]
    fn upload_text_extra_whitespace() {
        assert_eq!(
            upload("  0:05 \t 0:12 \n title   here "),
            (Some((5_000, 12_000)), "title here".into())
        );
    }

    #[test]
    fn malformed_clock_times_are_errors_not_titles() {
        for text in [
            "1:5 title",
            "1:75 title",
            "1:2:3",
            "0:05 1:5",
            "1:5-1:9",
            "5: title",
        ] {
            assert!(
                matches!(parse_upload_text(text, MAX), Err(ClipError::BadTime(_))),
                "{text}"
            );
        }
    }

    #[test]
    fn upload_span_rules_match_youtube() {
        assert_eq!(
            parse_upload_text("0:10 0:05", MAX),
            Err(ClipError::EndNotAfterStart)
        );
        assert_eq!(
            parse_upload_text("0:10 0:10", MAX),
            Err(ClipError::EndNotAfterStart)
        );
        assert!(matches!(
            parse_upload_text("0:10 1:10", MAX),
            Err(ClipError::TooLong { max: 20, .. })
        ));
        assert!(
            parse_upload_text("0:00 0:20.5", MAX).is_ok(),
            "half a second of slack"
        );
        assert!(parse_upload_text("0:00 0:20.6", MAX).is_err());
    }

    #[test]
    fn number_then_number_title_is_read_as_times() {
        // Documented: after a start, a number is the end time.
        assert!(matches!(
            parse_upload_text("0:05 300 spartans", MAX),
            Err(ClipError::TooLong { .. })
        ));
        assert_eq!(
            upload("0:05 0:12 300 spartans"),
            (Some((5_000, 12_000)), "300 spartans".into())
        );
    }

    #[test]
    fn upload_times_agree_with_youtube_times() {
        for t in ["5", "0:05", "1:02", "1:00:05.5", "42.5"] {
            let yt = ok(&format!("youtu.be/dQw4w9WgXcQ {t}")).clip;
            let (span, _) = upload(t);
            assert_eq!(span, Some((yt.start_ms, yt.end_ms)), "{t}");
        }
    }
}
