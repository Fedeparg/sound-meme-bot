//! The bot's slash commands. `BotCommands` derives parsing ("/rename 3 hi")
//! and the list shown in Telegram's command menu.

// teloxide-macros 0.10 generates code that newer rustc flags as unreachable.
// It's harmless; a module-level allow is the only way to reach derive output.
#![allow(unreachable_code)]

use teloxide::utils::command::BotCommands;

#[derive(BotCommands, Clone, Debug, PartialEq)]
#[command(rename_rule = "lowercase", description = "Commands:")]
pub enum Command {
    #[command(description = "how to use the bot")]
    Start,
    #[command(description = "how to use the bot")]
    Help,
    #[command(description = "list the sounds you added")]
    Mine,
    #[command(description = "rename one of your sounds: /rename 12 new title #tags")]
    Rename(String),
    #[command(description = "delete one of your sounds: /delete 12")]
    Delete(String),
    #[command(description = "how much storage is used")]
    Storage,
    #[command(description = "usage numbers (admin only)")]
    Stats,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(s: &str) -> Result<Command, teloxide::utils::command::ParseError> {
        Command::parse(s, "memebot")
    }

    #[test]
    fn commands_with_arguments_keep_the_rest() {
        assert_eq!(
            p("/rename 3 hi #x").unwrap(),
            Command::Rename("3 hi #x".into())
        );
        assert_eq!(p("/delete 3").unwrap(), Command::Delete("3".into()));
        assert_eq!(
            p("/rename").unwrap(),
            Command::Rename("".into()),
            "args validated later"
        );
    }

    #[test]
    fn mentions_must_be_this_bot() {
        assert_eq!(p("/mine@memebot").unwrap(), Command::Mine);
        assert!(
            p("/mine@otherbot").is_err(),
            "commands for other bots are ignored"
        );
    }

    #[test]
    fn unknown_and_non_commands_fail() {
        assert!(p("/nope").is_err());
        assert!(p("mine").is_err());
    }

    #[test]
    fn every_command_is_listed_for_telegram() {
        let names: Vec<String> = Command::bot_commands()
            .into_iter()
            .map(|c| c.command)
            .collect();
        for c in [
            "/start", "/help", "/mine", "/rename", "/delete", "/storage", "/stats",
        ] {
            assert!(names.iter().any(|n| n == c), "{c} missing from {names:?}");
        }
    }
}
