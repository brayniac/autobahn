//! Lexical comparison of two memories (docs/memory.md Section 3): token
//! overlap, and statements about the same things that disagree. No database
//! access.

use std::collections::HashSet;

use super::docs::knowledge_words;

/// From this Jaccard similarity two memories are near-duplicates.
const DUPLICATE_JACCARD: f64 = 0.70;
/// From this share of the smaller memory's tokens found in the other, too.
const DUPLICATE_CONTAINMENT: f64 = 0.85;
/// From this Jaccard similarity a memory is reported as overlapping.
pub(super) const OVERLAP_JACCARD: f64 = 0.30;
/// Two memories are about the same thing from this many shared anchors, or
/// from this Jaccard similarity of their anchors.
const MIN_SHARED_ANCHORS: usize = 2;
const ANCHOR_JACCARD: f64 = 0.30;
/// Terms of one candidate query.
const MAX_QUERY_TOKENS: usize = 20;
/// How many words apart an anchor and the value it has can be.
const VALUE_DISTANCE: usize = 4;

/// Verbs, units and connectives that say nothing about the subject of a
/// memory. Sorted.
const COMMON_WORDS: &[&str] = &[
    "add", "added", "adds", "again", "also", "because", "build", "builds", "call", "called",
    "calls", "change", "changed", "changes", "check", "checks", "contains", "every", "expects",
    "first", "follow", "gets", "give", "goes", "hours", "instead", "keep", "keeps", "let",
    "listen", "listens", "longer", "make", "makes", "minutes", "more", "need", "needs", "new",
    "old", "only", "pass", "put", "reads", "requires", "run", "running", "runs", "same", "seconds",
    "see", "set", "sets", "start", "starts", "stop", "stops", "take", "takes", "time", "two",
    "until", "used", "uses", "using", "wait", "waits", "while", "without", "work", "works",
    "write", "writes",
];

const NEGATIONS: &[&str] = &[
    "cannot",
    "deprecated",
    "disable",
    "disabled",
    "never",
    "not",
    "off",
    "removed",
];

const AFFIRMATIONS: &[&str] = &[
    "always", "default", "enable", "enabled", "must", "required", "use",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Disagreement {
    Polarity,
    Value,
}

#[derive(Debug, Default)]
struct Sentence {
    /// Position in the sentence, and the anchor in lower case.
    anchors: Vec<(usize, String)>,
    values: Vec<Value>,
    negated: bool,
    affirmed: bool,
    /// `on` affirms only against `off`: elsewhere it is a preposition.
    on: bool,
    off: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Value {
    at: usize,
    text: String,
    /// What it counts (`days`, `s`), if it says.
    unit: Option<&'static str>,
}

/// A memory's description and body, prepared for comparison.
#[derive(Debug)]
pub(super) struct Analysis {
    tokens: HashSet<String>,
    anchors: HashSet<String>,
    sentences: Vec<Sentence>,
}

impl Analysis {
    pub(super) fn new(description: &str, body: &str) -> Self {
        let tokens = knowledge_words(description)
            .into_iter()
            .chain(knowledge_words(body))
            .filter(|(w, stop)| !stop && (w.chars().count() >= 3 || is_digits(w)))
            .map(|(w, _)| w.to_lowercase())
            .collect();
        let mut sentences = split_sentences(description);
        sentences.extend(split_sentences(body));
        let anchors = sentences
            .iter()
            .flat_map(|s| s.anchors.iter().map(|(_, a)| a.clone()))
            .collect();
        Self {
            tokens,
            anchors,
            sentences,
        }
    }

    /// The tokens to search for, the most specific first: identifiers and
    /// numbers, then the longest words.
    pub(super) fn query_text(&self) -> String {
        let mut tokens: Vec<&String> = self.tokens.iter().collect();
        tokens.sort_by_key(|t| {
            let specific = t.contains('_') || t.chars().any(|c| c.is_numeric());
            (!specific, std::cmp::Reverse(t.chars().count()), *t)
        });
        tokens.truncate(MAX_QUERY_TOKENS);
        tokens
            .iter()
            .map(|t| t.as_str())
            .collect::<Vec<_>>()
            .join(" ")
    }

    pub(super) fn duplicates(&self, other: &Self) -> bool {
        self.jaccard(other) >= DUPLICATE_JACCARD || self.containment(other) >= DUPLICATE_CONTAINMENT
    }

    pub(super) fn jaccard(&self, other: &Self) -> f64 {
        jaccard(&self.tokens, &other.tokens)
    }

    fn containment(&self, other: &Self) -> f64 {
        let smaller = self.tokens.len().min(other.tokens.len());
        ratio(self.tokens.intersection(&other.tokens).count(), smaller)
    }

    /// How a sentence of one contradicts a sentence of the other, if the two
    /// memories are about the same thing. The sentences must share anchors
    /// too: `not` in one sentence and `use` in an unrelated one is the normal
    /// case for two memories on one topic.
    pub(super) fn disagreement(&self, other: &Self) -> Option<Disagreement> {
        let shared = self.anchors.intersection(&other.anchors).count();
        if shared < MIN_SHARED_ANCHORS && jaccard(&self.anchors, &other.anchors) < ANCHOR_JACCARD {
            return None;
        }
        self.sentences
            .iter()
            .flat_map(|a| other.sentences.iter().map(move |b| (a, b)))
            .filter(|(a, b)| jaccard(&a.anchor_set(), &b.anchor_set()) >= ANCHOR_JACCARD)
            .find_map(|(a, b)| a.disagreement(b))
    }
}

fn is_digits(word: &str) -> bool {
    word.chars().all(char::is_numeric)
}

fn ratio(part: usize, whole: usize) -> f64 {
    if whole == 0 {
        0.0
    } else {
        part as f64 / whole as f64
    }
}

fn jaccard<T: Eq + std::hash::Hash>(a: &HashSet<T>, b: &HashSet<T>) -> f64 {
    let both = a.intersection(b).count();
    ratio(both, a.len() + b.len() - both)
}

/// Split at sentence ends, blank lines and the start of a list item or
/// heading. Other line breaks are wrapped text.
fn split_sentences(text: &str) -> Vec<Sentence> {
    let mut done = Vec::new();
    let mut s = Sentence::default();
    let mut at = 0;
    let mut in_code = false;
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with(['-', '*', '#', '+']) {
            done.push(std::mem::take(&mut s));
        }
        for piece in line.split_whitespace() {
            let ticks = piece.matches('`').count();
            let code = in_code || ticks > 0;
            in_code ^= ticks % 2 == 1;
            at = s.push_piece(piece, code, at);
            let end = piece.trim_end_matches(['`', '"', '\'', ')', ']', '*']);
            if end.ends_with(['.', '!', '?', ';']) {
                done.push(std::mem::take(&mut s));
            }
        }
    }
    done.push(s);
    done
}

impl Sentence {
    fn anchor_set(&self) -> HashSet<&str> {
        self.anchors.iter().map(|(_, a)| a.as_str()).collect()
    }

    fn disagreement(&self, other: &Self) -> Option<Disagreement> {
        // "must not" has an affirmation too, so a negated sentence does not
        // count as affirmed.
        let opposed =
            |a: &Self, b: &Self| a.negated && !b.negated && (b.affirmed || (a.off && b.on));
        if opposed(self, other) || opposed(other, self) {
            return Some(Disagreement::Polarity);
        }
        self.anchor_set()
            .intersection(&other.anchor_set())
            .any(|anchor| {
                let (a, b) = (self.values_of(anchor), other.values_of(anchor));
                let comparable = |v: &&Value, others: &[&Value]| {
                    others
                        .iter()
                        .any(|o| v.unit.is_none() || o.unit.is_none() || v.unit == o.unit)
                };
                let x: HashSet<&str> = (a.iter().filter(|v| comparable(v, &b)))
                    .map(|v| v.text.as_str())
                    .collect();
                let y: HashSet<&str> = (b.iter().filter(|v| comparable(v, &a)))
                    .map(|v| v.text.as_str())
                    .collect();
                x != y
            })
            .then_some(Disagreement::Value)
    }

    /// The values within [`VALUE_DISTANCE`] words of `anchor`.
    fn values_of(&self, anchor: &str) -> Vec<&Value> {
        let near = |v: &&Value| {
            self.anchors
                .iter()
                .any(|(at, a)| a == anchor && at.abs_diff(v.at) <= VALUE_DISTANCE)
        };
        self.values.iter().filter(near).collect()
    }

    /// Add one whitespace-separated piece starting at position `at`, and
    /// return the next position.
    fn push_piece(&mut self, piece: &str, code: bool, mut at: usize) -> usize {
        let piece = piece.replace('`', "");
        let bare = piece.trim_end_matches(['.', ',', ';', ':', '!', '?', ')', ']']);
        for q in ['"', '\''] {
            if let Some(v) = bare.strip_prefix(q).and_then(|v| v.strip_suffix(q))
                && !v.is_empty()
            {
                self.push_value(at, v.to_lowercase(), None);
                return at + 1;
            }
        }
        let bare = bare.trim_matches(|c: char| !c.is_alphanumeric() && !"-_/.~$%".contains(c));
        if bare.contains("://") {
            self.anchors.push((at, bare.to_lowercase()));
            return at + 1;
        }
        for part in bare
            .split(['=', ':'])
            .filter(|p| p.contains(char::is_alphanumeric))
        {
            let lower = part.to_lowercase();
            if let Some((v, u)) = number(&lower) {
                self.push_value(at, v, u);
            } else if is_path(part) || part.starts_with("--") {
                let path = lower.trim_end_matches('/');
                self.anchors.push((at, path.to_string()));
            } else {
                self.push_words(&lower, code, at);
            }
            at += 1;
        }
        at
    }

    fn push_value(&mut self, at: usize, text: String, unit: Option<&'static str>) {
        self.values.push(Value { at, text, unit });
    }

    fn push_words(&mut self, text: &str, code: bool, at: usize) {
        if text.ends_with("n't") || text.ends_with("n\u{2019}t") {
            self.negated = true;
            return;
        }
        // The word after a number, as in "30 days", is its unit.
        if let Some(v) = self.values.last_mut()
            && v.at + 1 == at
            && v.unit.is_none()
        {
            v.unit = unit(text);
        }
        for (word, stop) in knowledge_words(text) {
            self.on |= word == "on";
            self.off |= word == "off";
            if NEGATIONS.contains(&word) {
                self.negated = true;
            } else if AFFIRMATIONS.contains(&word) {
                self.affirmed = true;
            } else if !stop
                && word.chars().any(char::is_alphabetic)
                && (code || (word.chars().count() >= 3 && !COMMON_WORDS.contains(&word)))
            {
                self.anchors.push((at, word.to_string()));
            }
        }
    }
}

/// The value and unit of `5433`, `v1.92`, `10ms` or `5,000`, or None for
/// other text, which includes a date and `1st`.
fn number(word: &str) -> Option<(String, Option<&'static str>)> {
    let word = word.strip_prefix('v').unwrap_or(word);
    if !word.starts_with(|c: char| c.is_ascii_digit()) {
        return None;
    }
    let digits = word.trim_end_matches(|c: char| c.is_alphabetic() || c == '%');
    let suffix = &word[digits.len()..];
    let plain = digits
        .chars()
        .all(|c| c.is_ascii_digit() || matches!(c, '.' | ',' | '_'));
    (plain && suffix.len() <= 3 && !matches!(suffix, "st" | "nd" | "rd" | "th"))
        .then(|| (digits.replace([',', '_'], ""), unit(suffix)))
}

/// One spelling for each unit. A word that is not a known unit gives None,
/// so `5433 rejects` still compares with `5432`.
fn unit(word: &str) -> Option<&'static str> {
    Some(match word {
        "ms" | "millisecond" | "milliseconds" => "ms",
        "s" | "sec" | "secs" | "second" | "seconds" => "s",
        "m" | "min" | "mins" | "minute" | "minutes" => "min",
        "h" | "hr" | "hrs" | "hour" | "hours" => "h",
        "d" | "day" | "days" => "d",
        "week" | "weeks" => "week",
        "month" | "months" => "month",
        "year" | "years" => "year",
        "kb" | "kib" => "kb",
        "mb" | "mib" => "mb",
        "gb" | "gib" => "gb",
        "tb" | "tib" => "tb",
        "%" | "percent" => "%",
        "x" | "times" => "times",
        _ => return None,
    })
}

/// `docs/design.md`, `/etc/hosts`, `client.toml`, `db.example.invalid`.
fn is_path(word: &str) -> bool {
    word.contains('/')
        || word.rsplit_once('.').is_some_and(|(stem, ext)| {
            stem.chars().count() >= 2
                && ext.chars().all(char::is_alphanumeric)
                && ext.chars().any(char::is_alphabetic)
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use Disagreement::{Polarity, Value as Differs};

    fn of(text: &str) -> Analysis {
        Analysis::new(text, "")
    }

    fn compare(a: &str, b: &str) -> Option<Disagreement> {
        let (a, b) = (of(a), of(b));
        let found = a.disagreement(&b);
        assert_eq!(found, b.disagreement(&a), "depends on the order");
        assert_eq!(a.disagreement(&a), None);
        found
    }

    /// How many of each kind of pair are near-duplicates and contradictions.
    /// A change to a threshold or word list moves these counts: record the
    /// new ones in the journal.
    #[test]
    fn counts_on_the_invented_pairs() {
        let mut counts = std::collections::BTreeMap::new();
        for line in include_str!("../../tests/fixtures/memory_pairs.tsv").lines() {
            if line.starts_with('#') {
                continue;
            }
            let [set, kind, a, b] = line.split('\t').collect::<Vec<_>>()[..] else {
                panic!("{line:?}");
            };
            let n = counts.entry((set, kind)).or_insert([0; 3]);
            n[0] += 1;
            n[1] += usize::from(of(a).duplicates(&of(b)));
            n[2] += usize::from(compare(a, b).is_some());
        }
        // (set, kind), [pairs, near-duplicates, contradictions]
        assert_eq!(
            counts.into_iter().collect::<Vec<_>>(),
            [
                (("1", "C"), [11, 2, 11]),
                (("1", "D"), [5, 5, 0]),
                (("1", "N"), [16, 0, 3]),
                (("2", "C"), [12, 2, 8]),
                (("2", "N"), [14, 0, 2]),
            ]
        );
    }

    #[test]
    fn similarity_is_over_words_numbers_and_description_plus_body() {
        let a = Analysis::new("Cache nodes: cache-01", "Port 80 is it");
        let b = of("cache NODES 01 80 port");
        // "is" and "it" are stopwords; 80 and 01 are kept for being numbers.
        assert_eq!((a.jaccard(&b), a.containment(&b)), (1.0, 1.0));
        // 7 of 10 tokens.
        let a = of("alpha bravo charlie delta echo foxtrot golf hotel");
        let b = of("alpha bravo charlie delta echo foxtrot golf india juliet");
        assert_eq!(a.jaccard(&b), 0.7);
        assert!(a.duplicates(&b));
        let c = of("alpha bravo charlie delta echo foxtrot india juliet kilo");
        assert!(!a.duplicates(&c));
        // Nothing to compare.
        assert_eq!(
            (of("it is").jaccard(&of("it is")), of("").containment(&a)),
            (0.0, 0.0)
        );
        assert!(of("Кэш отключён на стенде").duplicates(&of("кэш отключён на стенде")));
    }

    #[test]
    fn the_query_takes_identifiers_and_numbers_before_long_words() {
        let words: Vec<String> = (0..30).map(|i| format!("word{}", "x".repeat(i))).collect();
        let text = format!("{} PG_PORT 5433", words.join(" "));
        let q = of(&text).query_text();
        let q: Vec<&str> = q.split(' ').collect();
        assert_eq!(q.len(), MAX_QUERY_TOKENS);
        assert_eq!(q[..2], ["pg_port", "5433"]);
        assert_eq!(q[2], words[29]);
        assert_eq!(of("it is").query_text(), "");
    }

    #[test]
    fn opposite_statements() {
        let rule = "Use the shared cache for release builds";
        for other in [
            "Do not use the shared cache for release builds",
            "Don't use the shared cache for release builds",
            "Release builds cannot use the shared cache",
            "The shared cache is disabled for release builds",
        ] {
            assert_eq!(compare(rule, other), Some(Polarity), "{other}");
        }
        // Two prohibitions agree, though "do not use" contains "use".
        let no = "Do not use the shared cache for release builds";
        assert_eq!(
            compare(no, "Release builds must not use the shared cache"),
            None
        );
        // "on" affirms against "off" only.
        assert_eq!(
            compare(
                "Tracing is on for the gateway",
                "Tracing is off for the gateway"
            ),
            Some(Polarity)
        );
        assert_eq!(
            compare(
                "The gateway traces on port two",
                "The gateway port is not traced"
            ),
            None
        );
        // A label that two unrelated memories both use is not a subject.
        assert_eq!(
            compare(
                "Port: 5433. The orders replica answers there.",
                "Port: 8080. Admins open their dashboard there."
            ),
            None
        );
        // The opposed sentences have to share a subject.
        assert_eq!(
            compare(
                "The gateway drops slow clients. Logs are not rotated.",
                "Use the gateway metrics page for slow clients."
            ),
            None
        );
    }

    #[test]
    fn different_values() {
        for (a, b) in [
            ("PGPORT=5433 for tests", "PGPORT=5432 for tests"),
            ("`PGPORT` is 5433.", "PGPORT: 5432"),
            ("Use node v22.1 in CI", "Use node 22.3 in CI"),
            (
                "The journal mode is \"wal\"",
                "The journal mode is 'delete'",
            ),
            ("Upload limit: 20MB", "Upload limit: 30 MB"),
            ("Poll every 30s", "Poll every 60 seconds"),
            ("Port 5433 rejects TLS", "Port 5432 speaks TLS"),
            (
                "conf/a.toml sets 4 workers",
                "The workers in `conf/a.toml`: 8",
            ),
        ] {
            assert_eq!(compare(a, b), Some(Differs), "{a} / {b}");
        }
        for (a, b) in [
            ("Upload limit: 5,000 rows", "Upload limit: 5000"),
            // Different quantities.
            ("Uploads take 20 MB", "Uploads take 7 days"),
            ("Uploads retry 5 times", "Uploads expire after 30 days"),
            // A date and an ordinal are not values.
            ("Poller moved 2026-12-01", "Poller moved 2026-12-03"),
            ("The 1st poller leads", "The 2nd poller leads"),
            // Too far from anything shared.
            (
                "poller alpha bravo 5",
                "poller alpha bravo that was with it for the 6",
            ),
        ] {
            assert_eq!(compare(a, b), None, "{a} / {b}");
        }
    }

    #[test]
    fn sentences_end_at_punctuation_blank_lines_and_list_items() {
        let count = |t: &str| {
            split_sentences(t)
                .iter()
                .filter(|s| !s.anchors.is_empty())
                .count()
        };
        assert_eq!(count("alpha bravo\ncharlie delta"), 1);
        assert_eq!(count("alpha (bravo). charlie; delta"), 3);
        assert_eq!(count("alpha\n\nbravo\n- charlie\n- delta"), 4);
        assert_eq!(count("see docs/a.md and db.example.invalid today"), 1);
    }
}
