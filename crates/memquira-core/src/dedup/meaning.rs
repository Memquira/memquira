//! Whether two near-identical sentences say the same thing.
//!
//! The near-duplicate rules compare wording: token overlap, or embedding similarity. One word can
//! turn a statement into its opposite ("is **not** moving"), into a guess ("is **probably**
//! moving") or into a past state ("worked there **until** 2023") and still leave the wording almost
//! identical. Dropping the second statement as a duplicate then loses a cancellation or a
//! confirmation without a trace, so a near-duplicate must also agree on these words. Always on: a
//! statement that differs is not a duplicate, whatever the settings.
//!
//! This only ever keeps a statement. It never decides which of two statements is right, and never
//! supersedes one: both stay current until something else resolves them. Exact normalised equality
//! is not subject to it. The words are English; for other languages the previous rules apply.

use std::collections::BTreeSet;

use crate::CandidateFact;
use crate::temporal::is_recurrence;

use super::value_guard::{ValueConflict, with_expression};
use crate::{Fact, FactStructure};

/// The words that carry a sentence's polarity, certainty and bounds.
#[derive(Debug, Default, PartialEq, Eq)]
struct Meaning {
    /// How many times the statement is turned around: "not moving" 1, "cancelled" 1,
    /// "not cancelled" 2.
    reversals: u8,
    suspended: bool,
    rarely: bool,
    tentative: bool,
    /// A plan or intention, as opposed to something that is the case.
    planned: bool,
    /// "will", "going to": a future, which a plan may be reworded as.
    future: bool,
    since: bool,
    until: bool,
    recurring: bool,
    /// The first content word after each "not".
    negated_words: BTreeSet<String>,
    words: BTreeSet<String>,
}

const NOT: &[&str] = &[
    "not", "no", "never", "cannot", "nobody", "nothing", "none", "neither", "nor", "without",
];

/// Words a negation passes over to reach what it negates ("doesn't have any siblings").
const LIGHT_WORDS: &[&str] = &[
    "a",
    "an",
    "the",
    "any",
    "have",
    "has",
    "had",
    "having",
    "be",
    "been",
    "being",
    "to",
    "longer",
    "currently",
    "really",
    "at",
    "all",
    "yet",
    "their",
    "his",
    "her",
    "its",
];

const ENDED: &[&str] = &[
    "stopped",
    "stops",
    "stop",
    "stopping",
    "quit",
    "quits",
    "quitting",
    "ended",
    "cancelled",
    "canceled",
    "cancels",
    "cancel",
    "cancelling",
    "canceling",
    "scrapped",
    "abandoned",
    "withdrew",
    "withdrawn",
    "former",
    "formerly",
    "previously",
    "ex",
];

const ENDED_PHRASES: &[&str] = &[
    " used to ",
    " called off ",
    " gave up ",
    " given up ",
    " fell through ",
    " fallen through ",
    " is off ",
    " are off ",
    " changed their mind ",
];

const SUSPENDED: &[&str] = &["postponed", "paused", "delayed", "suspended", "postponing"];

const RARELY: &[&str] = &["rarely", "seldom", "hardly", "barely", "scarcely"];

const TENTATIVE: &[&str] = &[
    "probably",
    "maybe",
    "might",
    "perhaps",
    "possibly",
    "possible",
    "could",
    "likely",
    "unlikely",
    "considering",
    "considers",
    "tentative",
    "tentatively",
    "unsure",
    "undecided",
    "uncertain",
    "unconfirmed",
    "apparently",
    "supposedly",
    "allegedly",
    "reportedly",
    "suspects",
    "suspected",
    "seems",
    "seemingly",
    "presumably",
    "if",
    "unless",
    "whether",
    "debating",
    "contemplating",
];

const TENTATIVE_PHRASES: &[&str] = &[
    " thinking of ",
    " thinking about ",
    " not sure ",
    " may ",
    " toying with ",
    " leaning towards ",
    " leaning toward ",
    " depends on ",
    " depending on ",
];

const PLANNED: &[&str] = &[
    "plans",
    "planned",
    "planning",
    "intends",
    "intended",
    "intending",
    "hopes",
    "hoping",
    "hoped",
    "aims",
    "aiming",
];

fn words_of(sentence: &str) -> Vec<String> {
    sentence
        .replace('\u{2019}', "'")
        .split(|c: char| !(c.is_alphanumeric() || c == '\''))
        .map(|word| word.trim_matches('\'').to_string())
        .filter(|word| !word.is_empty())
        // "May" is the month; "may" is the hedge.
        .map(|word| {
            if word == "May" {
                "month_may".to_string()
            } else {
                word.to_lowercase()
            }
        })
        .collect()
}

fn meaning_of(sentence: &str) -> Meaning {
    let words = words_of(sentence);
    let joined = format!(" {} ", words.join(" "));
    let has = |list: &[&str]| words.iter().any(|word| list.contains(&word.as_str()));
    let says = |list: &[&str]| list.iter().any(|phrase| joined.contains(phrase));

    let negated_words = words
        .iter()
        .enumerate()
        .filter(|(_, word)| is_not(word))
        .filter_map(|(index, _)| {
            words[index + 1..]
                .iter()
                .find(|word| !LIGHT_WORDS.contains(&word.as_str()))
                .cloned()
        })
        .collect();
    let negated = words.iter().any(|word| is_not(word));
    let ended = has(ENDED) || says(ENDED_PHRASES);
    let habitual = [
        "mornings",
        "afternoons",
        "evenings",
        "nights",
        "weekends",
        "weekdays",
        "mondays",
        "tuesdays",
        "wednesdays",
        "thursdays",
        "fridays",
        "saturdays",
        "sundays",
    ];
    Meaning {
        reversals: u8::from(negated) + u8::from(ended),
        suspended: has(SUSPENDED),
        rarely: has(RARELY),
        tentative: has(TENTATIVE) || says(TENTATIVE_PHRASES),
        planned: has(PLANNED),
        future: has(&["will", "shall", "going", "won't"]),
        since: has(&["since"]),
        until: has(&["until", "till"]),
        recurring: is_recurrence(sentence) || has(&habitual) || says(RATES),
        negated_words,
        words: words.into_iter().collect(),
    }
}

/// "Twice a week" repeats, too.
const RATES: &[&str] = &[
    " times a ",
    " once a ",
    " twice a ",
    " times per ",
    " once per ",
    " twice per ",
];

fn is_not(word: &str) -> bool {
    NOT.contains(&word.strip_suffix("'s").unwrap_or(word)) || word.ends_with("n't")
}

/// `Err` when the near-identical `candidate` and `existing` differ in polarity, certainty or
/// bounds.
fn sentence_meaning_compatibility(candidate: &str, existing: &str) -> Result<(), ValueConflict> {
    let c = meaning_of(candidate);
    let e = meaning_of(existing);
    if c.reversals != e.reversals || c.suspended != e.suspended || c.rarely != e.rarely {
        return Err(ValueConflict::Polarity);
    }
    // "tea but not coffee" / "coffee but not tea": the same words, a different one negated.
    if c.negated_words != e.negated_words
        && !c.negated_words.is_empty()
        && !e.negated_words.is_empty()
        && c.negated_words.is_subset(&e.words)
        && e.negated_words.is_subset(&c.words)
    {
        return Err(ValueConflict::Polarity);
    }
    if c.tentative != e.tentative {
        return Err(ValueConflict::Certainty);
    }
    if c.planned != e.planned && !(if c.planned { e.future } else { c.future }) {
        return Err(ValueConflict::Certainty);
    }
    // A restatement that leaves out "since 2019" or "every Sunday" is only less specific; one that
    // adds it says more. An end is a different state either way.
    if c.until != e.until || (c.since && !e.since) || (c.recurring && !e.recurring) {
        return Err(ValueConflict::Bounds);
    }
    Ok(())
}

/// [`sentence_meaning_compatibility`] of a candidate and a stored fact, each with its time
/// expression as written counted as part of the sentence.
pub(crate) fn meaning_compatibility(
    candidate: &CandidateFact,
    existing: &Fact,
) -> Result<(), ValueConflict> {
    structured(
        &candidate.content,
        &candidate.structure,
        &existing.content,
        &existing.structure,
    )
}

fn structured(
    candidate: &str,
    candidate_structure: &FactStructure,
    existing: &str,
    existing_structure: &FactStructure,
) -> Result<(), ValueConflict> {
    sentence_meaning_compatibility(
        &with_expression(candidate, candidate_structure),
        &with_expression(existing, existing_structure),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn same(a: &str, b: &str) -> bool {
        // The rule must not depend on which was said first, except for a missing qualifier.
        sentence_meaning_compatibility(a, b).is_ok()
    }

    #[test]
    fn one_word_that_changes_the_statement_is_a_conflict() {
        for (a, b) in [
            ("Ana is moving to Oslo.", "Ana isn\u{2019}t moving to Oslo."),
            ("Ana's trip is cancelled.", "Ana's trip is not cancelled."),
            ("Ana smokes.", "Ana used to smoke."),
            ("Ana's trip is on.", "Ana's trip is off."),
            ("Ana's launch is on track.", "Ana's launch is postponed."),
            ("Ana eats meat.", "Ana rarely eats meat."),
            ("Ana may move to Oslo.", "Ana moved to Oslo."),
            (
                "Ana has a stress fracture.",
                "Ana could have a stress fracture.",
            ),
            ("Ana is learning Rust.", "Ana plans on learning Rust."),
            ("Ana lives in Porto.", "Ana lived in Porto until 2023."),
            (
                "Ana likes tea but not coffee.",
                "Ana likes coffee but not tea.",
            ),
        ] {
            assert!(!same(a, b), "{a} / {b}");
            assert!(!same(b, a), "{b} / {a}");
        }
    }

    #[test]
    fn rewordings_are_not_conflicts() {
        for (a, b) in [
            (
                "Ana no longer works at Halden.",
                "Ana stopped working at Halden.",
            ),
            ("Ana doesn't have any siblings.", "Ana has no siblings."),
            ("Ana does not eat meat.", "Ana doesn't eat meat."),
            ("Ana might move to Oslo.", "Ana may move to Oslo."),
            ("Ana plans to move to Oslo.", "Ana intends to move to Oslo."),
            ("Ana plans to move to Oslo.", "Ana will move to Oslo."),
            ("Ana swims every Sunday.", "Ana swims on Sundays."),
            ("Ana was born in May.", "Ana was born in the month of May."),
        ] {
            assert!(same(a, b), "{a} / {b}");
            assert!(same(b, a), "{b} / {a}");
        }
    }

    #[test]
    fn leaving_a_qualifier_out_is_a_restatement_and_adding_one_is_not() {
        for (less, more) in [
            ("Ana works at Halden.", "Ana works at Halden since 2019."),
            ("Ana goes climbing.", "Ana goes climbing every Sunday."),
        ] {
            assert!(same(less, more));
            assert!(!same(more, less));
        }
    }
}
