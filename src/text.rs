//! Pure text helpers: parsing "title #tags" and normalizing for search.
//! No I/O here, so they're easy to unit-test (see the tests at the bottom).

/// Title and tags parsed from a caption like `"bruh moment #bruh #classic"`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Labels {
    pub title: String,
    /// Lowercase, no `#`, deduplicated, in input order.
    pub tags: Vec<String>,
}

pub const MAX_TITLE_CHARS: usize = 64;

/// Words starting with `#` become tags; everything else is the title.
/// Returns `None` when there's nothing usable at all.
pub fn parse_labels(input: &str) -> Option<Labels> {
    let mut title_words = Vec::new();
    let mut tags: Vec<String> = Vec::new();

    for word in input.split_whitespace() {
        if let Some(tag) = word.strip_prefix('#') {
            let tag = tag
                .trim_matches(|c: char| !c.is_alphanumeric())
                .to_lowercase();
            if !tag.is_empty() && !tags.contains(&tag) {
                tags.push(tag);
            }
        } else {
            title_words.push(word);
        }
    }

    let mut title = title_words.join(" ");
    if title.is_empty() {
        // Only tags given: use them as the title so the sound has a name.
        title = tags.join(" ");
    }
    if title.is_empty() {
        return None;
    }
    Some(Labels {
        title: truncate_chars(&title, MAX_TITLE_CHARS),
        tags,
    })
}

/// Lowercase and strip common accents, so "Canción" matches "cancion".
/// Applied both to stored text and to queries.
pub fn normalize(input: &str) -> String {
    input
        .to_lowercase()
        .chars()
        .map(|c| match c {
            'á' | 'à' | 'ä' | 'â' | 'ã' => 'a',
            'é' | 'è' | 'ë' | 'ê' => 'e',
            'í' | 'ì' | 'ï' | 'î' => 'i',
            'ó' | 'ò' | 'ö' | 'ô' | 'õ' => 'o',
            'ú' | 'ù' | 'ü' | 'û' => 'u',
            'ñ' => 'n',
            'ç' => 'c',
            other => other,
        })
        .collect()
}

/// The text we search against: normalized title plus tags.
pub fn search_text(title: &str, tags: &[String]) -> String {
    normalize(&format!("{title} {}", tags.join(" ")))
}

/// Cut a string to at most `max` characters (not bytes: never splits a UTF-8 char).
pub fn truncate_chars(s: &str, max: usize) -> String {
    s.chars().take(max).collect()
}

/// Every "saved" caption contains `sound #<id>`. Replying to that message
/// with new text renames the sound, so we read the id back out of it.
pub fn sound_id_in(text: &str) -> Option<i64> {
    let rest = &text[text.find("sound #")? + "sound #".len()..];
    let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
    digits.parse().ok()
}

/// Caption shown under a saved sound.
pub fn saved_caption(id: i64, title: &str, tags: &str) -> String {
    let tags = if tags.is_empty() {
        String::new()
    } else {
        format!(
            "\n{}",
            tags.split(' ')
                .map(|t| format!("#{t}"))
                .collect::<Vec<_>>()
                .join(" ")
        )
    };
    format!(
        "✅ Saved as sound #{id}: {title}{tags}\n\nReply to this message with a new title and #tags to rename it."
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn title_and_tags() {
        let l = parse_labels("bruh moment #Bruh #classic").unwrap();
        assert_eq!(l.title, "bruh moment");
        assert_eq!(l.tags, vec!["bruh", "classic"]);
    }

    #[test]
    fn tags_anywhere_and_deduplicated() {
        let l = parse_labels("#a big #A sad #b trombone").unwrap();
        assert_eq!(l.title, "big sad trombone");
        assert_eq!(l.tags, vec!["a", "b"]);
    }

    #[test]
    fn only_tags_becomes_title() {
        let l = parse_labels("#wow #epic").unwrap();
        assert_eq!(l.title, "wow epic");
    }

    #[test]
    fn tag_punctuation_is_trimmed() {
        let l = parse_labels("x #nice!").unwrap();
        assert_eq!(l.tags, vec!["nice"]);
    }

    #[test]
    fn empty_is_none() {
        assert_eq!(parse_labels("   "), None);
        assert_eq!(parse_labels("# ##"), None);
    }

    #[test]
    fn long_titles_are_cut_on_char_boundaries() {
        let long = "ñ".repeat(200);
        let l = parse_labels(&long).unwrap();
        assert_eq!(l.title.chars().count(), MAX_TITLE_CHARS);
    }

    #[test]
    fn sound_id_round_trips_through_caption() {
        let c = saved_caption(42, "bruh", "meme classic");
        assert!(c.contains("#meme #classic"));
        assert_eq!(sound_id_in(&c), Some(42));
        assert_eq!(sound_id_in("no id here"), None);
        assert_eq!(sound_id_in("sound #x"), None);
    }

    #[test]
    fn normalize_folds_case_and_accents() {
        assert_eq!(normalize("Canción ÑOÑO Über"), "cancion nono uber");
    }
}
