//! Entity extraction with a local span model instead of the chat model
//! (issue #902): the `engine: 'local'` of `drevo.extract.*`.
//!
//! An [`EntityTagger`] reads a passage and a list of entity types and
//! answers spans: a character offset and length in the passage, a type and
//! a score. Spans are positions in the passage, so nothing has to be
//! located again. [`spans_to_entities`] keeps the spans of the asked types
//! scoring at least `minConfidence`, then resolves overlaps: the spans are
//! taken by score, highest first (on a tie the earlier, then the longer
//! one), and a span overlapping one already taken is dropped. The kept
//! spans are returned in text order.
//!
//! The tagger is installed once per process ([`install`]); a server built
//! with the `ner-local` feature installs a GLiNER model from
//! `DREVO_NER_MODEL_DIR`. Tests install a fake:
//!
//! ```
//! use drevo::extract::tagger::{spans_to_entities, TaggedSpan};
//! use drevo::extract::ExtractOptions;
//!
//! let passage = "Dana joined Acme in May.";
//! let spans = vec![
//!     TaggedSpan { offset: 0, length: 4, entity_type: "PERSON".into(), score: 0.9 },
//!     TaggedSpan { offset: 12, length: 4, entity_type: "ORGANIZATION".into(), score: 0.8 },
//! ];
//! let found = spans_to_entities(passage, spans, &ExtractOptions::default());
//! assert_eq!(found.entities[1].surface, "Acme");
//! assert_eq!(found.entities[1].offset, 12);
//! ```

use std::sync::Arc;

use super::parse::{Accepted, Entity};
use super::ExtractOptions;

/// One span a tagger found: where it is in the passage (in characters), its
/// type (one of the types it was asked for) and its score from 0 to 1.
#[derive(Debug, Clone, PartialEq)]
pub struct TaggedSpan {
    /// Character offset in the passage.
    pub offset: usize,
    /// Length in characters.
    pub length: usize,
    /// The entity type, as it was asked for.
    pub entity_type: String,
    /// The model's score, from 0 to 1.
    pub score: f64,
}

/// A model that finds entity mentions of the given types in a passage.
pub trait EntityTagger: Send + Sync {
    /// The spans of `types` in `passage` scoring at least `min_score`, in
    /// any order; overlapping spans are allowed (see [`spans_to_entities`]).
    ///
    /// # Errors
    ///
    /// A message when the model fails.
    fn tag(
        &self,
        passage: &str,
        types: &[String],
        min_score: f64,
    ) -> Result<Vec<TaggedSpan>, String>;

    /// The model's name, if known.
    fn model(&self) -> Option<String> {
        None
    }
}

/// The entity mentions of `spans` in `passage`: the spans of
/// `options.types` scoring at least `options.min_confidence`, overlaps
/// resolved as the module says, in text order. A span outside the passage
/// or covering only whitespace is dropped and counted in `skipped`, like
/// one of another type or below the floor.
#[must_use]
pub fn spans_to_entities(
    passage: &str,
    spans: Vec<TaggedSpan>,
    options: &ExtractOptions,
) -> Accepted {
    let chars: Vec<char> = passage.chars().collect();
    let mut out = Accepted::default();
    let mut candidates: Vec<(usize, usize, String, f64)> = Vec::with_capacity(spans.len());
    for span in spans {
        let wanted = options.types.contains(&span.entity_type);
        let end = span.offset.checked_add(span.length);
        let inside = end.is_some_and(|end| span.length > 0 && end <= chars.len());
        // A NaN score is below any floor.
        let above = span.score >= options.min_confidence;
        if !wanted || !above || !inside {
            out.skipped += 1;
            continue;
        }
        // Whitespace at either edge is not part of the mention.
        let words = &chars[span.offset..span.offset + span.length];
        let lead = words.iter().take_while(|c| c.is_whitespace()).count();
        if lead == words.len() {
            out.skipped += 1;
            continue;
        }
        let trail = words.iter().rev().take_while(|c| c.is_whitespace()).count();
        candidates.push((
            span.offset + lead,
            span.length - lead - trail,
            span.entity_type,
            span.score,
        ));
    }
    candidates.sort_by(|a, b| {
        b.3.total_cmp(&a.3)
            .then_with(|| a.0.cmp(&b.0))
            .then_with(|| b.1.cmp(&a.1))
    });
    let mut kept: Vec<(usize, usize, String, f64)> = Vec::with_capacity(candidates.len());
    for c in candidates {
        let overlaps = kept.iter().any(|k| c.0 < k.0 + k.1 && k.0 < c.0 + c.1);
        if overlaps {
            out.skipped += 1;
        } else {
            kept.push(c);
        }
    }
    kept.sort_by_key(|k| k.0);
    out.entities = kept
        .into_iter()
        .map(|(offset, length, entity_type, score)| {
            let surface: String = chars[offset..offset + length].iter().collect();
            Entity {
                name: surface.split_whitespace().collect::<Vec<_>>().join(" "),
                entity_type,
                description: None,
                offset,
                length,
                surface,
                confidence: score,
            }
        })
        .collect();
    out
}

/// Whether `c` is a word character as Python's `\w` reads it: a letter, a
/// digit or `_`.
fn is_word(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// The words of `text` as GLiNER splits it: a run of word characters,
/// joined by single `-` or `_` to the next run (`e-mail`, `snake_case`), or
/// any other non-space character alone. Each word is its character offset
/// and length.
#[must_use]
pub fn words(text: &str) -> Vec<(usize, usize)> {
    let chars: Vec<char> = text.chars().collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if c.is_whitespace() {
            i += 1;
            continue;
        }
        let start = i;
        if is_word(c) {
            while i < chars.len() && is_word(chars[i]) {
                i += 1;
            }
            // A `-` (or `_`, already a word character) between two runs
            // joins them.
            while i + 1 < chars.len() && chars[i] == '-' && is_word(chars[i + 1]) {
                i += 1;
                while i < chars.len() && is_word(chars[i]) {
                    i += 1;
                }
            }
        } else {
            i += 1;
        }
        out.push((start, i - start));
    }
    out
}

/// The process-wide tagger.
static TAGGER: std::sync::RwLock<Option<Arc<dyn EntityTagger>>> = std::sync::RwLock::new(None);

/// Install the tagger `engine: 'local'` uses, replacing any other. Every
/// database's ingest scheduler wakes up: local jobs queued without one
/// start now.
pub fn install(tagger: Arc<dyn EntityTagger>) {
    *TAGGER.write().unwrap_or_else(|e| e.into_inner()) = Some(tagger);
    crate::ingest::wake();
}

/// Remove the installed tagger.
pub fn uninstall() {
    *TAGGER.write().unwrap_or_else(|e| e.into_inner()) = None;
}

/// The installed tagger, if any.
#[must_use]
pub fn installed() -> Option<Arc<dyn EntityTagger>> {
    TAGGER.read().unwrap_or_else(|e| e.into_inner()).clone()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn span(offset: usize, length: usize, entity_type: &str, score: f64) -> TaggedSpan {
        TaggedSpan {
            offset,
            length,
            entity_type: entity_type.into(),
            score,
        }
    }

    fn surfaces(found: &Accepted) -> Vec<(&str, &str, usize)> {
        found
            .entities
            .iter()
            .map(|e| (e.surface.as_str(), e.entity_type.as_str(), e.offset))
            .collect()
    }

    #[test]
    fn a_span_becomes_an_entity_at_its_exact_place() {
        let passage = "Mira climbs the lighthouse of Port Ellen.";
        let found = spans_to_entities(
            passage,
            vec![span(30, 10, "LOCATION", 0.91), span(0, 4, "PERSON", 0.97)],
            &ExtractOptions::default(),
        );
        assert_eq!(
            surfaces(&found),
            vec![("Mira", "PERSON", 0), ("Port Ellen", "LOCATION", 30)]
        );
        let ellen = &found.entities[1];
        assert_eq!(ellen.name, "Port Ellen");
        assert_eq!(ellen.length, 10);
        assert!((ellen.confidence - 0.91).abs() < 1e-9);
        assert_eq!(ellen.description, None);
        assert_eq!(found.skipped, 0);
    }

    #[test]
    fn offsets_count_characters_not_bytes() {
        let passage = "Встреча с Анной в Казани.";
        let found = spans_to_entities(
            passage,
            vec![span(10, 5, "PERSON", 0.9), span(18, 6, "LOCATION", 0.8)],
            &ExtractOptions::default(),
        );
        assert_eq!(
            surfaces(&found),
            vec![("Анной", "PERSON", 10), ("Казани", "LOCATION", 18)]
        );
    }

    #[test]
    fn spans_below_the_floor_or_of_other_types_are_skipped() {
        let options = ExtractOptions {
            types: vec!["PERSON".into()],
            min_confidence: 0.6,
            ..ExtractOptions::default()
        };
        let found = spans_to_entities(
            "Dana met Lee at Acme.",
            vec![
                span(0, 4, "PERSON", 0.9),
                span(9, 3, "PERSON", 0.59),
                span(16, 4, "ORGANIZATION", 0.95),
            ],
            &options,
        );
        assert_eq!(surfaces(&found), vec![("Dana", "PERSON", 0)]);
        assert_eq!(found.skipped, 2);
    }

    #[test]
    fn a_span_without_a_score_is_skipped() {
        let found = spans_to_entities(
            "Dana",
            vec![span(0, 4, "PERSON", f64::NAN)],
            &ExtractOptions {
                min_confidence: 0.0,
                ..ExtractOptions::default()
            },
        );
        assert!(found.entities.is_empty());
        assert_eq!(found.skipped, 1);
    }

    #[test]
    fn a_span_at_the_floor_is_kept() {
        let options = ExtractOptions {
            min_confidence: 0.5,
            ..ExtractOptions::default()
        };
        let found = spans_to_entities("Dana", vec![span(0, 4, "PERSON", 0.5)], &options);
        assert_eq!(found.entities.len(), 1);
    }

    #[test]
    fn of_overlapping_spans_the_higher_score_wins() {
        let found = spans_to_entities(
            "Bank of Scotland Street",
            vec![
                span(0, 16, "ORGANIZATION", 0.8),
                span(8, 15, "LOCATION", 0.9),
                span(0, 4, "ORGANIZATION", 0.7),
            ],
            &ExtractOptions::default(),
        );
        assert_eq!(
            surfaces(&found),
            vec![
                ("Bank", "ORGANIZATION", 0),
                ("Scotland Street", "LOCATION", 8)
            ]
        );
        assert_eq!(found.skipped, 1);
    }

    #[test]
    fn on_a_tie_the_earlier_then_the_longer_span_wins() {
        let found = spans_to_entities(
            "New York City",
            vec![
                span(4, 9, "LOCATION", 0.8),
                span(0, 8, "LOCATION", 0.8),
                span(0, 13, "LOCATION", 0.8),
            ],
            &ExtractOptions::default(),
        );
        assert_eq!(surfaces(&found), vec![("New York City", "LOCATION", 0)]);
    }

    #[test]
    fn touching_spans_do_not_overlap() {
        let found = spans_to_entities(
            "AcmeCorp",
            vec![
                span(0, 4, "ORGANIZATION", 0.9),
                span(4, 4, "ORGANIZATION", 0.8),
            ],
            &ExtractOptions::default(),
        );
        assert_eq!(found.entities.len(), 2);
    }

    #[test]
    fn the_same_span_with_two_types_keeps_the_higher_one() {
        let found = spans_to_entities(
            "Jordan",
            vec![span(0, 6, "PERSON", 0.7), span(0, 6, "LOCATION", 0.75)],
            &ExtractOptions::default(),
        );
        assert_eq!(surfaces(&found), vec![("Jordan", "LOCATION", 0)]);
    }

    #[test]
    fn a_span_outside_the_passage_or_of_blanks_is_skipped() {
        let found = spans_to_entities(
            "Dana  ran",
            vec![
                span(4, 2, "PERSON", 0.9),
                span(7, 5, "PERSON", 0.9),
                span(0, 0, "PERSON", 0.9),
            ],
            &ExtractOptions::default(),
        );
        assert!(found.entities.is_empty());
        assert_eq!(found.skipped, 3);
    }

    #[test]
    fn the_name_is_the_surface_with_its_spaces_collapsed() {
        let found = spans_to_entities(
            "met Dana\n  Scully today",
            vec![span(4, 13, "PERSON", 0.9)],
            &ExtractOptions::default(),
        );
        assert_eq!(found.entities[0].surface, "Dana\n  Scully");
        assert_eq!(found.entities[0].name, "Dana Scully");
    }

    fn split(text: &str) -> Vec<String> {
        words(text)
            .into_iter()
            .map(|(offset, length)| text.chars().skip(offset).take(length).collect())
            .collect()
    }

    #[test]
    fn words_are_runs_of_word_characters_or_single_marks() {
        assert_eq!(
            split("Dana's e-mail, re: snake_case!"),
            vec![
                "Dana",
                "'",
                "s",
                "e-mail",
                ",",
                "re",
                ":",
                "snake_case",
                "!"
            ]
        );
    }

    #[test]
    fn words_cover_cyrillic_and_digits_with_character_offsets() {
        assert_eq!(words("Анна, 2026"), vec![(0, 4), (4, 1), (6, 4)]);
    }

    #[test]
    fn a_dangling_joiner_is_a_word_of_its_own() {
        assert_eq!(
            split("well- done --x"),
            vec!["well", "-", "done", "-", "-", "x"]
        );
    }

    #[test]
    fn blank_text_has_no_words() {
        assert!(words(" \n\t ").is_empty());
    }
}
