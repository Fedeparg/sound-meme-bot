mod bot;
mod commands;
mod config;
mod db;
#[cfg(test)]
mod fake_telegram;
mod fingerprint;
mod health;
mod jobs;
mod media;
mod offer;
mod persist;
mod similar;
mod status;
mod storage;
mod text;
mod usage;
mod youtube;

use std::{sync::Arc, time::Duration};

use anyhow::Context;
use teloxide::{prelude::*, utils::command::BotCommands};

use crate::{commands::Command, config::Config, jobs::Queue, status::ChatActivity};

/// The bot as every handler and job sees it: requests go through teloxide's
/// `Throttle`, which spaces them out to Telegram's rate limits (about one
/// message per second per chat) and waits and retries when Telegram answers
/// "too many requests". Without it, dropping 40 files on the bot at once
/// makes 40 "Got it" messages in a second, and some of them fail.
pub type TgBot = teloxide::adaptors::Throttle<Bot>;

/// Everything handlers need, cloned into each one. Each field is cheap to
/// clone: the pool and the `Arc`s are just reference-counted pointers.
#[derive(Clone)]
pub struct AppState {
    pub pool: sqlx::SqlitePool,
    pub cfg: Arc<Config>,
    pub queue: Queue,
    pub activity: ChatActivity,
    /// Serializes "check budget + store file + insert row".
    pub save_lock: Arc<tokio::sync::Mutex<()>>,
    /// The popular sounds, recomputed hourly in the background.
    pub popular: usage::Popular,
    /// Unrecognised yt-dlp failures in a row (alerts the owner at 3).
    pub ytdlp_streak: health::YtdlpStreak,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    dotenvy::dotenv().ok(); // .env is optional (Docker passes real env vars)
    pretty_env_logger::init_timed();

    let cfg = Config::from_env()?;
    let token =
        std::env::var("TELOXIDE_TOKEN").context("TELOXIDE_TOKEN is not set (see .env.example)")?;

    tokio::fs::create_dir_all(&cfg.data_dir)
        .await
        .with_context(|| {
            format!(
                "can't create {} (is the volume writable by this user?)",
                cfg.data_dir.display()
            )
        })?;
    // Did the last run end cleanly? If not (crash, out of memory, power cut),
    // tell the owner. Then mark this run as running.
    let unclean = health::mark_running(&cfg.data_dir)
        .with_context(|| format!("can't write to {}", cfg.data_dir.display()))?;
    // Leftovers from a crash mid-job are useless (unfinished jobs start over):
    // start with an empty scratch dir.
    jobs::clear_scratch(&cfg).await;
    let pool = db::connect(&cfg.database_path()).await?;

    let state = AppState {
        pool,
        queue: Queue::new(cfg.max_jobs),
        cfg: Arc::new(cfg),
        activity: ChatActivity::default(),
        save_lock: Arc::default(),
        popular: usage::Popular::default(),
        ytdlp_streak: health::YtdlpStreak::default(),
    };
    let data_dir = state.cfg.data_dir.clone();
    if unclean {
        log::warn!("the previous run did not stop cleanly");
        storage::notify_owner(&state.cfg, health::UNCLEAN_RESTART_TEXT).await;
    }
    health::spawn_oom_watch(state.cfg.clone());

    // teloxide's default client gives every request 17 s in total, including
    // file downloads; a 20 MB file on a slow uplink needs longer.
    let client = teloxide::net::default_reqwest_settings()
        .timeout(Duration::from_secs(120))
        .build()?;
    // `throttle` spawns its worker task, so it needs the tokio runtime (we're in it).
    let bot: TgBot =
        Bot::with_client(token, client).throttle(teloxide::adaptors::throttle::Limits::default());
    bot.set_my_commands(Command::bot_commands()).await?;
    usage::spawn_hourly_jobs(state.pool.clone(), state.popular.clone());
    log::info!("Starting @{}", bot.get_me().await?.username());

    // Routing: inline queries anywhere; messages only in private chats with the bot.
    let handler = dptree::entry()
        .branch(Update::filter_inline_query().endpoint(bot::on_inline))
        // Which result someone picked. Telegram only sends these with
        // BotFather's /setinlinefeedback turned on (see docs/botfather.md).
        .branch(Update::filter_chosen_inline_result().endpoint(bot::on_chosen))
        .branch(Update::filter_callback_query().endpoint(offer::on_callback))
        .branch(
            Update::filter_message()
                .filter(|m: Message| m.chat.is_private())
                .inspect(|m: Message, s: AppState| s.activity.user_wrote(m.chat.id, m.id))
                .branch(
                    dptree::entry()
                        .filter_command::<Command>()
                        .endpoint(bot::on_command),
                )
                .endpoint(bot::on_message),
        );

    // Jobs a previous run didn't finish (a deploy, a crash) go first: before
    // new messages, so they keep their users' slots, and before the backfill,
    // which waits for the same processing slots.
    let resumed = persist::resume_all(&bot, &state).await?;
    if resumed.resumed + resumed.gave_up + resumed.over_limit > 0 {
        log::info!(
            "unfinished jobs: {} resumed, {} given up, {} over the limit",
            resumed.resumed,
            resumed.gave_up,
            resumed.over_limit
        );
    }

    // Fingerprint old sounds and clean up unanswered questions, in the background.
    offer::spawn_background(bot.clone(), state.clone());

    // On SIGINT, stop starting queued jobs right away (they stay in the
    // database for the next start) and start the shutdown clock. teloxide
    // listens for the same signal to stop the dispatcher.
    let queue = state.queue.clone();
    let on_signal = queue.clone();
    tokio::spawn(async move {
        if tokio::signal::ctrl_c().await.is_ok() {
            on_signal.shut_down();
        }
    });

    let mut dispatcher = Dispatcher::builder(bot, handler)
        .dependencies(dptree::deps![state])
        .default_handler(|_| async {}) // ignore updates we don't handle
        .error_handler(LoggingErrorHandler::with_custom_text("handler error"))
        .enable_ctrlc_handler()
        .build();
    // On a stop, teloxide finishes the updates it already received first. A
    // reply stuck behind the throttle (after someone dropped 200 files) could
    // hold that past Docker's kill, so stop waiting at the jobs' deadline.
    tokio::select! {
        () = dispatcher.dispatch() => {}
        () = queue.grace_over(jobs::SHUTDOWN_GRACE) => {
            log::warn!("handlers still busy at the shutdown deadline; stopping anyway");
        }
    }
    // Only reached on a clean stop (SIGINT: compose sets stop_signal to it).
    // Give running jobs a few seconds to finish; the rest resume next start.
    queue.shut_down();
    let left = queue.drain(jobs::SHUTDOWN_GRACE).await;
    if left > 0 {
        log::info!("{left} job(s) still running; they start over on the next run");
    }
    health::mark_stopped(&data_dir);
    log::info!("stopped cleanly");
    Ok(())
}
