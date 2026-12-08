//! A fake Telegram for tests: a tiny HTTP server that answers the few Bot API
//! methods the bot uses, serves files for downloads, and records every call.
//! The real `TgBot` is pointed at it, so tests run the real handlers and jobs
//! end to end (database and files included) without a token or a network.

use std::{
    collections::HashMap,
    path::Path,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
};

use teloxide::prelude::*;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
};

use crate::{AppState, TgBot, config::Config, db, jobs::Queue};

type Calls = Arc<Mutex<Vec<(String, String)>>>;

pub struct Fake {
    pub url: String,
    calls: Calls,
}

impl Fake {
    /// Bodies of every call to `method` (any letter case).
    pub fn calls_to(&self, method: &str) -> Vec<String> {
        self.calls
            .lock()
            .unwrap()
            .iter()
            .filter(|(m, _)| *m == method.to_lowercase())
            .map(|(_, b)| b.clone())
            .collect()
    }
}

/// A Telegram message with the given text-less body.
const MESSAGE: &str =
    r#"{"message_id":7,"date":0,"chat":{"id":42,"type":"private","first_name":"A"}}"#;

/// Start the server. Methods in `failing` answer with an error; `files` maps
/// a `file_path` (what `getFile` returns) to the bytes a download gives.
pub async fn fake_telegram_with(
    failing: &'static [&'static str],
    files: HashMap<String, Vec<u8>>,
) -> Fake {
    fake_telegram_holding(failing, files, None).await
}

/// Like [`fake_telegram_with`], but calls to `hold`'s method (any letter
/// case) are recorded and then wait for a permit on its semaphore before
/// answering: a test can keep the bot waiting on Telegram for as long as it
/// needs, like a rate limit or a slow network would.
pub async fn fake_telegram_holding(
    failing: &'static [&'static str],
    files: HashMap<String, Vec<u8>>,
    hold: Option<(&'static str, Arc<tokio::sync::Semaphore>)>,
) -> Fake {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let calls: Calls = Arc::default();
    let files = Arc::new(files);
    let voices = Arc::new(AtomicUsize::new(0));
    let log = calls.clone();
    tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else {
                return;
            };
            let (log, files, voices, hold) =
                (log.clone(), files.clone(), voices.clone(), hold.clone());
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let mut chunk = [0u8; 4096];
                // Read the headers, then the body: either `Content-Length` bytes or,
                // for streamed uploads, chunks up to the closing "0\r\n\r\n".
                let (head_end, body_len, chunked) = loop {
                    let n = sock.read(&mut chunk).await.unwrap_or(0);
                    if n == 0 {
                        return;
                    }
                    buf.extend_from_slice(&chunk[..n]);
                    if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                        let head = String::from_utf8_lossy(&buf[..pos]).to_lowercase();
                        let len = head
                            .lines()
                            .find_map(|l| l.strip_prefix("content-length:"))
                            .and_then(|v| v.trim().parse::<usize>().ok())
                            .unwrap_or(0);
                        break (pos + 4, len, head.contains("transfer-encoding: chunked"));
                    }
                };
                while if chunked {
                    !buf.ends_with(b"0\r\n\r\n")
                } else {
                    buf.len() < head_end + body_len
                } {
                    let n = sock.read(&mut chunk).await.unwrap_or(0);
                    if n == 0 {
                        break;
                    }
                    buf.extend_from_slice(&chunk[..n]);
                }
                let head = String::from_utf8_lossy(&buf[..head_end]).into_owned();
                let path = head.split_whitespace().nth(1).unwrap_or("").to_string();
                let body = String::from_utf8_lossy(&buf[head_end..]).into_owned();

                // A file download: /file/bot<token>/<file_path>
                if let Some((_, rest)) = path.split_once("/file/") {
                    // `rest` is "bot<token>/<file_path>"; the token may be percent-encoded.
                    // teloxide also encodes the "/" inside the file path.
                    let file_path = rest
                        .split_once('/')
                        .map_or("", |(_, p)| p)
                        .replace("%2F", "/");
                    let reply = match files.get(&file_path) {
                        Some(bytes) => {
                            let mut r = format!(
                                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                bytes.len()
                            )
                            .into_bytes();
                            r.extend_from_slice(bytes);
                            r
                        }
                        None => b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                            .to_vec(),
                    };
                    let _ = sock.write_all(&reply).await;
                    return;
                }

                // teloxide sends names like "EditMessageCaption"; compare lowercase.
                let method = path.rsplit('/').next().unwrap_or("").to_lowercase();
                log.lock().unwrap().push((method.clone(), body.clone()));
                if let Some((held, gate)) = &hold
                    && held.to_lowercase() == method
                {
                    let _ = gate.acquire().await.map(|p| p.forget());
                }
                let (status, json) = if failing.iter().any(|f| f.to_lowercase() == method) {
                    (
                        "400 Bad Request",
                        r#"{"ok":false,"error_code":400,"description":"Bad Request: fake failure"}"#
                            .to_string(),
                    )
                } else {
                    let result = match method.as_str() {
                        "sendvoice" => {
                            let n = voices.fetch_add(1, Ordering::SeqCst) + 1;
                            format!(
                                r#"{{"message_id":{},"date":0,"chat":{{"id":42,"type":"private","first_name":"A"}},"voice":{{"file_id":"voice-{n}","file_unique_id":"vu-{n}","duration":2,"mime_type":"audio/ogg","file_size":1000}}}}"#,
                                100 + n
                            )
                        }
                        "editmessagecaption" | "sendmessage" | "editmessagetext" => {
                            MESSAGE.to_string()
                        }
                        "getfile" => {
                            // The body names the file; its path is "audio/<file_id>".
                            let id = body
                                .split("\"file_id\":\"")
                                .nth(1)
                                .and_then(|r| r.split('"').next())
                                .unwrap_or("x");
                            format!(
                                r#"{{"file_id":"{id}","file_unique_id":"u-{id}","file_path":"audio/{id}"}}"#
                            )
                        }
                        _ => "true".to_string(),
                    };
                    ("200 OK", format!(r#"{{"ok":true,"result":{result}}}"#))
                };
                let reply = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{json}",
                    json.len()
                );
                let _ = sock.write_all(reply.as_bytes()).await;
            });
        }
    });
    Fake { url, calls }
}

pub async fn fake_telegram(failing: &'static [&'static str]) -> Fake {
    fake_telegram_with(failing, HashMap::new()).await
}

/// A `TgBot` that talks to `fake`.
pub fn bot_for(fake: &Fake) -> TgBot {
    Bot::new("123:TEST")
        .set_api_url(url::Url::parse(&fake.url).unwrap())
        // Generous limits: the real ones (1 message per second per chat) only slow tests down.
        .throttle(teloxide::adaptors::throttle::Limits {
            messages_per_sec_overall: 10_000,
            messages_per_sec_chat: 10_000,
            messages_per_min_chat: 1_000_000,
            messages_per_min_channel_or_supergroup: 1_000_000,
        })
}

/// An `AppState` over an in-memory database, with DATA_DIR in `dir`.
pub async fn state_in(dir: &Path, limit_mb: &str) -> AppState {
    let dir = dir.to_string_lossy().into_owned();
    let limit = limit_mb.to_string();
    let cfg = Config::from_lookup(move |k| match k {
        "DATA_DIR" => Some(dir.clone()),
        "STORAGE_LIMIT_MB" => Some(limit.clone()),
        _ => None,
    })
    .unwrap();
    AppState {
        pool: db::connect_memory().await.unwrap(),
        queue: Queue::new(2),
        cfg: Arc::new(cfg),
        activity: Default::default(),
        save_lock: Default::default(),
        popular: Default::default(),
        ytdlp_streak: Default::default(),
    }
}

/// The same bot after a restart: same database and files, but everything
/// that lived only in memory (the queue, slots, locks, chat activity) is new.
/// A real kill leaves exactly that behind.
pub fn restarted(before: &AppState) -> AppState {
    AppState {
        pool: before.pool.clone(),
        queue: Queue::new(2),
        cfg: before.cfg.clone(),
        activity: Default::default(),
        save_lock: Default::default(),
        popular: Default::default(),
        ytdlp_streak: Default::default(),
    }
}
