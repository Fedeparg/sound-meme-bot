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
    // Cutting mid-sentence can leave a dangling space at the end.
    let title = truncate_chars(&title, MAX_TITLE_CHARS)
        .trim_end()
        .to_string();
    Some(Labels { title, tags })
}

/// Lowercase and strip common accents, so "Canción" matches "cancion".
/// Applied both to stored text and to queries.
pub fn normalize(input: &str) -> String {
    input
        .to_lowercase()
        .chars()
        // Accents typed as a separate combining mark ("e" + U+0301) are dropped too.
        .filter(|c| !('\u{300}'..='\u{36f}').contains(c))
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

    fn tags(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    // ---- parse_labels ----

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
        assert_eq!(l.tags, vec!["wow", "epic"]);
    }

    #[test]
    fn tag_punctuation_is_trimmed() {
        let l = parse_labels("x #nice!").unwrap();
        assert_eq!(l.tags, vec!["nice"]);
        assert_eq!(parse_labels("x #(hi),").unwrap().tags, vec!["hi"]);
    }

    #[test]
    fn tag_keeps_inner_punctuation() {
        assert_eq!(parse_labels("x #a-b").unwrap().tags, vec!["a-b"]);
        assert_eq!(parse_labels("x #c++").unwrap().tags, vec!["c"]);
    }

    #[test]
    fn repeated_hashes_count_as_one_prefix() {
        assert_eq!(parse_labels("x ##wow").unwrap().tags, vec!["wow"]);
    }

    #[test]
    fn empty_is_none() {
        assert_eq!(parse_labels(""), None);
        assert_eq!(parse_labels("   "), None);
        assert_eq!(parse_labels("\n\t "), None);
        assert_eq!(parse_labels("# ##"), None);
    }

    #[test]
    fn punctuation_only_tags_are_not_tags() {
        assert_eq!(parse_labels("#!!! #..."), None);
        let l = parse_labels("title #!!! #ok").unwrap();
        assert_eq!(l.title, "title");
        assert_eq!(l.tags, vec!["ok"]);
    }

    #[test]
    fn hash_in_the_middle_of_a_word_is_not_a_tag() {
        let l = parse_labels("c#sharp a#b").unwrap();
        assert_eq!(l.title, "c#sharp a#b");
        assert!(l.tags.is_empty());
    }

    #[test]
    fn whitespace_runs_collapse_in_title() {
        let l = parse_labels("  big \t sad\n\ntrombone  ").unwrap();
        assert_eq!(l.title, "big sad trombone");
    }

    #[test]
    fn unicode_tags_are_lowercased() {
        let l = parse_labels("ya #ÑANDÚ #🎉 #🎉").unwrap();
        // The emoji is not alphanumeric, so it trims away to nothing.
        assert_eq!(l.tags, vec!["ñandú"]);
    }

    #[test]
    fn long_titles_are_cut_on_char_boundaries() {
        let long = "ñ".repeat(200);
        let l = parse_labels(&long).unwrap();
        assert_eq!(l.title.chars().count(), MAX_TITLE_CHARS);
    }

    #[test]
    fn title_of_exactly_the_max_is_untouched_and_one_more_is_cut() {
        let exact = "a".repeat(MAX_TITLE_CHARS);
        assert_eq!(parse_labels(&exact).unwrap().title, exact);
        let over = "a".repeat(MAX_TITLE_CHARS + 1);
        assert_eq!(parse_labels(&over).unwrap().title, exact);
    }

    #[test]
    fn cut_title_has_no_trailing_space() {
        // The 64th character lands right after a space.
        let input = format!("{} tail", "a".repeat(MAX_TITLE_CHARS - 1));
        let l = parse_labels(&input).unwrap();
        assert_eq!(l.title, "a".repeat(MAX_TITLE_CHARS - 1));
    }

    #[test]
    fn long_title_made_only_of_tags_is_cut_but_tags_are_kept_whole() {
        let l = parse_labels(&format!("#{} #b", "x".repeat(100))).unwrap();
        assert_eq!(l.title.chars().count(), MAX_TITLE_CHARS);
        assert_eq!(l.tags[0].len(), 100);
    }

    #[test]
    fn emoji_in_title_survive() {
        assert_eq!(parse_labels("🎉 party 🎉").unwrap().title, "🎉 party 🎉");
    }

    // ---- normalize ----

    #[test]
    fn normalize_folds_case_and_accents() {
        assert_eq!(normalize("Canción ÑOÑO Über"), "cancion nono uber");
    }

    #[test]
    fn normalize_handles_every_mapped_accent() {
        assert_eq!(
            normalize("áàäâã éèëê íìïî óòöôõ úùüû ñ ç"),
            "aaaaa eeee iiii ooooo uuuu n c"
        );
        assert_eq!(
            normalize("ÁÀÄÂÃ ÉÈËÊ ÍÌÏÎ ÓÒÖÔÕ ÚÙÜÛ Ñ Ç"),
            "aaaaa eeee iiii ooooo uuuu n c"
        );
    }

    #[test]
    fn normalize_empty_and_plain() {
        assert_eq!(normalize(""), "");
        assert_eq!(normalize("already plain 123"), "already plain 123");
    }

    #[test]
    fn normalize_is_idempotent() {
        let once = normalize("Árbol Ñu ÇA");
        assert_eq!(normalize(&once), once);
    }

    #[test]
    fn normalize_treats_decomposed_accents_like_precomposed() {
        // "e" + combining acute (what some keyboards/OSes send) vs. "é".
        assert_eq!(normalize("cancio\u{301}n"), normalize("canción"));
        assert_eq!(normalize("cancio\u{301}n"), "cancion");
    }

    #[test]
    fn normalize_leaves_other_scripts_and_emoji_alone() {
        assert_eq!(normalize("Привет 🎉 日本"), "привет 🎉 日本");
    }

    #[test]
    fn normalize_does_not_strip_symbols_or_whitespace() {
        assert_eq!(normalize("A_b %\\ #x\n"), "a_b %\\ #x\n");
    }

    // ---- search_text ----

    #[test]
    fn search_text_joins_normalized_title_and_tags() {
        assert_eq!(
            search_text("Canción Triste", &tags(&["Sad", "ñu"])),
            "cancion triste sad nu"
        );
    }

    #[test]
    fn search_text_without_tags_is_just_the_title() {
        // Trailing space from the join is harmless for LIKE '%word%' matching.
        assert_eq!(search_text("Hola", &[]).trim(), "hola");
    }

    #[test]
    fn search_text_can_find_title_and_tag_words() {
        let t = search_text("big sad", &tags(&["trombone"]));
        for w in ["big", "sad", "trombone"] {
            assert!(t.contains(w), "{t:?} should contain {w}");
        }
    }

    // ---- truncate_chars ----

    #[test]
    fn truncate_shorter_exact_and_longer() {
        assert_eq!(truncate_chars("abc", 5), "abc");
        assert_eq!(truncate_chars("abc", 3), "abc");
        assert_eq!(truncate_chars("abcd", 3), "abc");
    }

    #[test]
    fn truncate_to_zero_and_of_empty() {
        assert_eq!(truncate_chars("abc", 0), "");
        assert_eq!(truncate_chars("", 3), "");
    }

    #[test]
    fn truncate_counts_chars_not_bytes() {
        assert_eq!(truncate_chars("ñññ", 2), "ññ");
        assert_eq!(truncate_chars("日本語テキスト", 3), "日本語");
        assert_eq!(truncate_chars("🎉🎉🎉", 2), "🎉🎉");
    }

    // ---- sound_id_in ----

    #[test]
    fn sound_id_round_trips_through_caption() {
        let c = saved_caption(42, "bruh", "meme classic");
        assert!(c.contains("#meme #classic"));
        assert_eq!(sound_id_in(&c), Some(42));
        assert_eq!(sound_id_in("no id here"), None);
        assert_eq!(sound_id_in("sound #x"), None);
    }

    #[test]
    fn sound_id_stops_at_first_non_digit() {
        assert_eq!(sound_id_in("sound #12: title"), Some(12));
        assert_eq!(sound_id_in("sound #12abc"), Some(12));
        assert_eq!(sound_id_in("sound #007"), Some(7));
        assert_eq!(sound_id_in("sound #0"), Some(0));
    }

    #[test]
    fn sound_id_absent_or_malformed() {
        assert_eq!(sound_id_in(""), None);
        assert_eq!(sound_id_in("sound #"), None);
        assert_eq!(sound_id_in("sound # 5"), None);
        assert_eq!(sound_id_in("sound #-5"), None);
        assert_eq!(sound_id_in("sound 5"), None);
        assert_eq!(sound_id_in("#5"), None);
        assert_eq!(sound_id_in("Sound #5"), None, "marker is case-sensitive");
    }

    #[test]
    fn sound_id_too_big_for_i64_is_none_not_a_panic() {
        assert_eq!(sound_id_in("sound #9223372036854775807"), Some(i64::MAX));
        assert_eq!(sound_id_in("sound #9223372036854775808"), None);
        assert_eq!(sound_id_in(&format!("sound #{}", "9".repeat(100))), None);
    }

    #[test]
    fn sound_id_uses_the_first_marker() {
        assert_eq!(sound_id_in("sound #1 and sound #2"), Some(1));
    }

    #[test]
    fn sound_id_after_multibyte_text() {
        assert_eq!(sound_id_in("✅ ñandú sound #9"), Some(9));
    }

    #[test]
    fn sound_id_ignores_non_ascii_digits() {
        assert_eq!(sound_id_in("sound #５"), None, "full-width digit");
        assert_eq!(sound_id_in("sound #٣"), None, "arabic-indic digit");
    }

    #[test]
    fn sound_id_is_found_even_if_the_title_looks_like_a_marker() {
        let c = saved_caption(5, "sound #99", "");
        assert_eq!(sound_id_in(&c), Some(5));
    }

    // ---- saved_caption ----

    #[test]
    fn caption_without_tags_has_no_tag_line() {
        let c = saved_caption(1, "wow", "");
        assert!(c.starts_with("✅ Saved as sound #1: wow\n\n"), "{c:?}");
        assert!(!c.contains("\n#"));
    }

    #[test]
    fn caption_with_one_and_many_tags() {
        assert!(saved_caption(1, "wow", "a").contains("wow\n#a\n\n"));
        assert!(saved_caption(1, "wow", "a b c").contains("wow\n#a #b #c\n\n"));
    }

    #[test]
    fn caption_handles_negative_and_huge_ids() {
        assert!(saved_caption(i64::MAX, "t", "").contains(&format!("sound #{}:", i64::MAX)));
        // A negative id can't be read back (no '-' parsing): documents that ids are positive.
        assert_eq!(sound_id_in(&saved_caption(-3, "t", "")), None);
    }

    #[test]
    fn caption_mentions_how_to_rename() {
        assert!(saved_caption(1, "t", "").contains("Reply to this message"));
    }
}
