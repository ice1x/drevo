//! Measure `engine: 'local'` of `drevo.extract.*` (issue #902): the GLiNER
//! tagger's time per passage on CPU and its entities on a small labelled
//! text, next to the chat-model engine when one is given.
//!
//! ```sh
//! cargo run --release --features ner-local --example ner_compare -- \
//!     /path/to/gliner_multi-v2.1
//! cargo run --release --features ner-local,embeddings-proxy --example ner_compare -- \
//!     /path/to/gliner_multi-v2.1 http://localhost:11434/v1/chat/completions qwen2.5:14b
//! ```
//!
//! The model directory is laid out as the admin guide says. Each labelled
//! sentence (Russian and English) is one passage; an entity counts as found
//! when its surface and type match a label exactly. Prints, per engine, the
//! precision, recall and F1 over all sentences, the median and slowest time
//! per sentence, and the time of one passage of 1500 characters.

use std::path::PathBuf;
use std::process::ExitCode;
use std::time::{Duration, Instant};

use drevo::extract::gliner::GlinerTagger;
use drevo::extract::{extract_chunks_local, merge_chunks, Engine, ExtractOptions, Want};

/// A sentence and its entities as `(surface, type)`.
type Labelled = (&'static str, &'static [(&'static str, &'static str)]);

/// The labelled text: a CBT journal, a novel draft, a bug tracker.
const SENTENCES: &[Labelled] = &[
    (
        "Анна Петрова переехала в Казань и устроилась в Сбербанк.",
        &[
            ("Анна Петрова", "PERSON"),
            ("Казань", "LOCATION"),
            ("Сбербанк", "ORGANIZATION"),
        ],
    ),
    (
        "В понедельник я поговорила с доктором Ли в клинике Ривер.",
        &[("Ли", "PERSON"), ("клинике Ривер", "ORGANIZATION")],
    ),
    (
        "Игорь опять опоздал на встречу в Москве, и я разозлилась.",
        &[("Игорь", "PERSON"), ("Москве", "LOCATION")],
    ),
    (
        "Капитан Мира Остен вела корабль «Северный ветер» к маяку Порт-Эллен.",
        &[
            ("Мира Остен", "PERSON"),
            ("Северный ветер", "OBJECT"),
            ("Порт-Эллен", "LOCATION"),
        ],
    ),
    (
        "Компания Яндекс открыла офис в Новосибирске в 2026 году.",
        &[("Яндекс", "ORGANIZATION"), ("Новосибирске", "LOCATION")],
    ),
    (
        "Dana Scully joined the FBI in Washington after medical school.",
        &[
            ("Dana Scully", "PERSON"),
            ("FBI", "ORGANIZATION"),
            ("Washington", "LOCATION"),
        ],
    ),
    (
        "On Monday I talked to Dr. Lee at Riverside Clinic about the panic attacks.",
        &[("Dr. Lee", "PERSON"), ("Riverside Clinic", "ORGANIZATION")],
    ),
    (
        "Captain Mira Osten sailed the Northern Wind to the lighthouse of Port Ellen.",
        &[
            ("Mira Osten", "PERSON"),
            ("Northern Wind", "OBJECT"),
            ("Port Ellen", "LOCATION"),
        ],
    ),
    (
        "Acme moved the whole support team to Oslo before the Berlin conference.",
        &[
            ("Acme", "ORGANIZATION"),
            ("Oslo", "LOCATION"),
            ("Berlin conference", "EVENT"),
        ],
    ),
    (
        "Priya Raman from Globex reported that the Atlas dashboard crashes in Firefox.",
        &[
            ("Priya Raman", "PERSON"),
            ("Globex", "ORGANIZATION"),
            ("Atlas dashboard", "OBJECT"),
            ("Firefox", "OBJECT"),
        ],
    ),
];

/// Counts of one engine over the labelled text.
#[derive(Default)]
struct Score {
    found: usize,
    correct: usize,
    labelled: usize,
    times: Vec<Duration>,
}

impl Score {
    fn add(&mut self, labels: &[(&str, &str)], found: &[(String, String)], took: Duration) {
        self.labelled += labels.len();
        self.found += found.len();
        self.correct += found
            .iter()
            .filter(|(s, t)| labels.iter().any(|(ls, lt)| ls == s && lt == t))
            .count();
        self.times.push(took);
    }

    fn print(&mut self, engine: &str) {
        let precision = self.correct as f64 / self.found.max(1) as f64;
        let recall = self.correct as f64 / self.labelled.max(1) as f64;
        let f1 = if precision + recall > 0.0 {
            2.0 * precision * recall / (precision + recall)
        } else {
            0.0
        };
        self.times.sort();
        let median = self.times[self.times.len() / 2];
        let slowest = self.times[self.times.len() - 1];
        println!(
            "{engine}: precision {precision:.2} ({}/{}), recall {recall:.2} ({}/{}), F1 {f1:.2}, \
             per sentence median {median:?}, slowest {slowest:?}",
            self.correct, self.found, self.correct, self.labelled
        );
    }
}

fn options(engine: Engine) -> ExtractOptions {
    ExtractOptions {
        engine,
        ..ExtractOptions::default()
    }
}

/// A passage of about 1500 characters: the sentences one after another.
fn long_passage() -> String {
    let mut text = String::new();
    while text.chars().count() < 1500 {
        for (sentence, _) in SENTENCES {
            text.push_str(sentence);
            text.push(' ');
        }
    }
    text.chars().take(1500).collect()
}

fn main() -> ExitCode {
    let mut args = std::env::args().skip(1);
    let Some(dir) = args.next().map(PathBuf::from) else {
        eprintln!("usage: ner_compare <GLiNER model directory> [chat upstream URL] [model]");
        return ExitCode::FAILURE;
    };
    let started = Instant::now();
    let tagger = match GlinerTagger::load(&dir) {
        Ok(t) => t,
        Err(e) => {
            eprintln!("{e}");
            return ExitCode::FAILURE;
        }
    };
    println!("GLiNER loaded in {:?}", started.elapsed());
    let local = options(Engine::Local);
    // Warm-up.
    let _ = extract_chunks_local(&tagger, None, SENTENCES[0].0, &local, Want::Entities);
    let mut score = Score::default();
    for (sentence, labels) in SENTENCES {
        let t = Instant::now();
        let found = match extract_chunks_local(&tagger, None, sentence, &local, Want::Entities) {
            Ok(found) => merge_chunks(found),
            Err(e) => {
                eprintln!("{e}");
                return ExitCode::FAILURE;
            }
        };
        let took = t.elapsed();
        let found: Vec<(String, String)> = found
            .entities
            .into_iter()
            .map(|e| (e.surface, e.entity_type))
            .collect();
        println!("  local {took:?} {sentence}\n        {found:?}");
        score.add(labels, &found, took);
    }
    score.print("local");
    let long = long_passage();
    let t = Instant::now();
    if let Err(e) = extract_chunks_local(&tagger, None, &long, &local, Want::Entities) {
        eprintln!("{e}");
        return ExitCode::FAILURE;
    }
    println!("local: one passage of 1500 characters in {:?}", t.elapsed());

    if let Some(upstream) = args.next() {
        let model = args.next().unwrap_or_else(|| "qwen2.5:14b".into());
        return llm(&upstream, &model, &long);
    }
    ExitCode::SUCCESS
}

/// The same measurement with the chat-model engine at `upstream`.
#[cfg(feature = "embeddings-proxy")]
fn llm(upstream: &str, model: &str, long: &str) -> ExitCode {
    use drevo::extract::extract_text;
    use drevo::llm::{ChatEndpoint, SyncChatCompleter};

    let endpoint = ChatEndpoint {
        upstream: upstream.to_string(),
        api_key: None,
        model: model.to_string(),
        timeout: Some(Duration::from_secs(300)),
    };
    let completer = match SyncChatCompleter::spawn(endpoint, "ner_compare", "ner-compare-llm") {
        Ok(c) => c,
        Err(e) => {
            eprintln!("{e}");
            return ExitCode::FAILURE;
        }
    };
    let llm = options(Engine::Llm);
    let mut score = Score::default();
    for (sentence, labels) in SENTENCES {
        let t = Instant::now();
        let found = match extract_text(&completer, sentence, &llm, Want::Entities) {
            Ok(found) => found,
            Err(e) => {
                eprintln!("{e}");
                return ExitCode::FAILURE;
            }
        };
        let took = t.elapsed();
        let found: Vec<(String, String)> = found
            .entities
            .into_iter()
            .map(|e| (e.surface, e.entity_type))
            .collect();
        println!("  llm {took:?} {sentence}\n        {found:?}");
        score.add(labels, &found, took);
    }
    score.print(&format!("llm ({model})"));
    let t = Instant::now();
    if let Err(e) = extract_text(&completer, long, &llm, Want::Entities) {
        eprintln!("{e}");
        return ExitCode::FAILURE;
    }
    println!("llm: one passage of 1500 characters in {:?}", t.elapsed());
    ExitCode::SUCCESS
}

/// Without `embeddings-proxy` there is no chat client to compare with.
#[cfg(not(feature = "embeddings-proxy"))]
fn llm(_upstream: &str, _model: &str, _long: &str) -> ExitCode {
    eprintln!("the chat-model comparison needs the embeddings-proxy feature");
    ExitCode::FAILURE
}
