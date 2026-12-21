//! Spelling hints: rendering them for Whisper and for the polishing model,
//! recognising Whisper echoing them back, and learning new ones from
//! corrections.

/// Whisper truncates its `prompt` parameter at 224 tokens and gives no error
/// when it does, so the last terms of a long list would silently stop working.
pub const TOKEN_LIMIT: usize = 224;

/// Deliberately pessimistic token cost of one term, separator included.
/// Vocabulary is names and jargon, which the tokenizer splits into far more
/// pieces than prose ("AccuDose" is 3), so count 3 characters per token.
fn cost(term: &str) -> usize {
    term.chars().count().div_ceil(3) + 1
}

fn clean(terms: &[String]) -> impl Iterator<Item = &str> {
    terms.iter().map(|t| t.trim()).filter(|t| !t.is_empty())
}

pub fn estimate_tokens(terms: &[String]) -> usize {
    clean(terms).map(cost).sum()
}

/// Whisper's `prompt`: a bare comma-separated list, cut at a term boundary to
/// fit the limit. Never a sentence. Whisper treats the prompt as preceding
/// transcript, so instructions in it leak into the output as spoken words.
pub fn whisper_prompt(terms: &[String]) -> Option<String> {
    let mut used = 0;
    let kept: Vec<&str> = clean(terms)
        .take_while(|t| {
            used += cost(t);
            used <= TOKEN_LIMIT
        })
        .collect();
    (!kept.is_empty()).then(|| kept.join(", "))
}

fn words(s: &str) -> Vec<String> {
    s.split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty()).map(str::to_lowercase).collect()
}

/// Whether `text` is just Whisper parroting `prompt`, which it does on
/// silence. True when every word is a prompt word and there are at least as
/// many as the prompt has, so dictating a single listed term still works.
pub fn is_prompt_echo(prompt: &str, text: &str) -> bool {
    let (prompt, text) = (words(prompt), words(text));
    !text.is_empty() && text.len() >= prompt.len() && text.iter().all(|w| prompt.contains(w))
}

/// The vocabulary as an instruction for the polishing model, or `None` if
/// there are no terms. Without it the model "corrects" unusual names away.
pub fn polish_instructions(terms: &[String]) -> Option<String> {
    let list: Vec<String> = clean(terms).map(|t| format!("* {t}")).collect();
    (!list.is_empty()).then(|| {
        format!(
            "**Vocabulary:** The speaker uses the terms below. They are the \
             authoritative spellings, even where one looks like a typo or an \
             unusual capitalisation. When the transcript contains a misspelling, \
             phonetic near-match, or split/merged form of one of these terms \
             (e.g. extra spaces, wrong casing, a similar-sounding common word), \
             replace it with the exact form listed here. Do not insert a term \
             the speaker did not say, and do not alter words that are not \
             plausibly one of these terms.\n\n{}",
            list.join("\n")
        )
    })
}

/// Words a correction introduced that look like names or jargon worth adding
/// to the vocabulary: capitalised beyond the start of a sentence, mixed-case,
/// or containing a digit. Ordinary words are left out, since the vocabulary
/// budget is small and hints for common words do nothing.
pub fn suggest(before: &str, after: &str, existing: &[String]) -> Vec<String> {
    let token = |w: &str| w.trim_matches(|c: char| !c.is_alphanumeric()).to_string();
    let old: Vec<String> = before.split_whitespace().map(token).collect();
    let mut out: Vec<String> = Vec::new();
    let mut sentence_start = true;
    for raw in after.split_whitespace() {
        let w = token(raw);
        let starts = std::mem::replace(&mut sentence_start, raw.ends_with(['.', '!', '?', ':']));
        if w.chars().count() < 2 || old.contains(&w) || out.contains(&w) {
            continue;
        }
        if existing.iter().any(|t| t.trim() == w) {
            continue;
        }
        let first_upper = w.chars().next().is_some_and(char::is_uppercase);
        let inner_upper = w.chars().skip(1).any(char::is_uppercase);
        let has_digit   = w.chars().any(|c| c.is_ascii_digit()) && w.chars().any(char::is_alphabetic);
        if inner_upper || has_digit || (first_upper && !starts) {
            out.push(w);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(t: &[&str]) -> Vec<String> {
        t.iter().map(|s| (*s).to_string()).collect()
    }

    #[test]
    fn prompt_is_a_bare_list_of_trimmed_terms() {
        assert_eq!(whisper_prompt(&v(&["  AccuDose ", "", "Safehous"])).as_deref(), Some("AccuDose, Safehous"));
        assert_eq!(whisper_prompt(&v(&["", " "])), None);
    }

    #[test]
    fn long_lists_are_cut_between_terms() {
        let prompt = whisper_prompt(&vec!["Chattanooga".to_string(); 200]).unwrap();
        let kept: Vec<String> = prompt.split(", ").map(str::to_string).collect();
        assert!(estimate_tokens(&kept) <= TOKEN_LIMIT);
        assert!(kept.len() < 200 && kept.iter().all(|t| t == "Chattanooga"));
    }

    #[test]
    fn echoes_are_recognised_but_speech_is_not() {
        let p = "AccuDose, Safehous";
        assert!(is_prompt_echo(p, "accudose safehous. AccuDose, Safehous."));
        assert!(!is_prompt_echo(p, "AccuDose"));
        assert!(!is_prompt_echo(p, "Open AccuDose and Safehous"));
        assert!(!is_prompt_echo(p, ""));
    }

    #[test]
    fn polishing_gets_the_whole_list() {
        let terms: Vec<String> = (0..200).map(|i| format!("Term{i}")).collect();
        assert!(polish_instructions(&terms).unwrap().ends_with("* Term199"));
        assert_eq!(polish_instructions(&[]), None);
    }

    #[test]
    fn corrections_suggest_names_not_ordinary_words() {
        let got = suggest("Open accu dose on hyper land.", "Then open AccuDose on Hyprland with GPT5.", &v(&["GPT5"]));
        assert_eq!(got, ["AccuDose", "Hyprland"]);
        assert!(suggest("teh cat", "The cat", &[]).is_empty());
    }
}
