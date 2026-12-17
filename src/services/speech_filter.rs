//! Blocked words, kept on the settings page (plus `SPEECH_BLOCK_WORDS`, comma separated): a viewer
//! message with one gets no reaction, and the model's reply says a stand-in instead (Python
//! utils/speech_filter.py). What the operator types to be read out is not filtered. Latin letters
//! match whatever their case.

pub const STAND_IN: &str = "那个";
const MIN_LEFT: usize = 3; // characters besides stand-ins and punctuation below which a line is not worth saying

/// The first blocked word `text` contains.
pub fn blocked_in<'a>(text: &str, words: &'a [String]) -> Option<&'a str> {
    let text = text.to_ascii_lowercase();
    words
        .iter()
        .find(|w| !w.is_empty() && text.contains(&w.to_ascii_lowercase()))
        .map(String::as_str)
}

/// The text with each blocked word replaced by a stand-in, longest first; "" when too little of it
/// is left to be worth saying.
pub fn clean(text: &str, words: &[String]) -> String {
    let mut sorted: Vec<&String> = words.iter().filter(|w| !w.is_empty()).collect();
    sorted.sort_by_key(|w| std::cmp::Reverse(w.chars().count()));
    let mut out = text.to_owned();
    let mut hit = false;
    for word in sorted {
        if let Some(replaced) = replace_ignoring_case(&out, word) {
            hit = true;
            out = replaced;
        }
    }
    if !hit {
        return out;
    }
    let doubled = STAND_IN.repeat(2);
    while out.contains(&doubled) {
        out = out.replace(&doubled, STAND_IN);
    }
    let left = out.replace(STAND_IN, "").chars().filter(|c| c.is_alphanumeric()).count();
    if left >= MIN_LEFT { out } else { String::new() }
}

/// `text` with every `word` replaced by the stand-in (ASCII case ignored); None when it has none.
fn replace_ignoring_case(text: &str, word: &str) -> Option<String> {
    // lowering ASCII keeps every byte offset, so the matches found in the lowered text fit the original
    let lower = text.to_ascii_lowercase();
    let needle = word.to_ascii_lowercase();
    let mut out = String::with_capacity(text.len());
    let mut at = 0;
    let mut found = false;
    for (start, _) in lower.match_indices(&needle) {
        out.push_str(&text[at..start]);
        out.push_str(STAND_IN);
        at = start + needle.len();
        found = true;
    }
    if !found {
        return None;
    }
    out.push_str(&text[at..]);
    Some(out)
}
