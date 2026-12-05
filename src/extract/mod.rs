//! Entity and fact extraction with a language model: the engine behind
//! `drevo.extract.entities`, `drevo.extract.facts`, `drevo.extract.ingest`
//! and `drevo.extract.chunks`.
//!
//! A text is cut into overlapping passages ([`chunk`](crate::extract::chunk)); each passage is sent
//! to an OpenAI-compatible chat endpoint with instructions to answer with one
//! JSON object listing the entities and facts it states, each quoting the
//! passage verbatim with a character offset ([`prompt`](crate::extract::prompt)). The answer is read
//! ([`parse`](crate::extract::parse)) and every quote is located in the passage ([`offsets`](crate::extract::offsets)), so a
//! quote the passage does not contain never reaches the graph. An answer
//! that is not JSON is asked for once more before the call fails.
//!
//! With `engine: 'local'` ([`Engine::Local`](crate::extract::Engine::Local)) the entity mentions come from
//! a local span model instead ([`tagger`](crate::extract::tagger)), as exact positions; facts,
//! when asked for, still come from the chat model, told the entities found.
//!
//! The chat endpoint is installed once per process ([`install`](crate::extract::install)); a server
//! installs it from `DREVO_EXTRACT_*` (falling back to
//! `DREVO_TEXT2CYPHER_*`). Nothing here touches the graph:
//!
//! ```
//! use drevo::extract::{extract_text, ExtractOptions, Want};
//! use drevo::llm::{ChatCompleter, ChatRequest, LlmError};
//!
//! struct Canned;
//! impl ChatCompleter for Canned {
//!     fn complete(&self, _: &ChatRequest) -> Result<String, LlmError> {
//!         Ok(r#"{"entities": [{"name": "Dana", "type": "PERSON",
//!                "surface": "Dana", "offset": 0}], "facts": []}"#.into())
//!     }
//! }
//!
//! let found = extract_text(&Canned, "Dana joined Acme.", &ExtractOptions::default(), Want::Entities)
//!     .unwrap();
//! assert_eq!(found.entities[0].name, "Dana");
//! ```

pub mod chunk;
#[cfg(feature = "ner-local")]
pub mod gliner;
pub mod offsets;
pub mod parse;
pub mod prompt;
#[cfg(feature = "http")]
pub mod settings;
pub mod tagger;

use std::sync::Arc;

use std::collections::{BTreeMap, HashSet};

use crate::cypher::executor::Value;
use crate::cypher::provenance::{SourceRef, SourceSpec};
use crate::llm::{ChatCompleter, ChatMessage, ChatRequest, LlmError};

use self::chunk::Chunk;
use self::parse::{upper_snake, AcceptOptions, Accepted};
use self::prompt::{PromptOptions, JSON_NUDGE};

/// The entity types looked for when a call names none: the POLE+O set of
/// `drevo.memory.rememberEntity`.
pub const DEFAULT_TYPES: [&str; 5] = ["PERSON", "OBJECT", "LOCATION", "EVENT", "ORGANIZATION"];

/// The keys an extraction config map accepts, as listed in errors.
pub(crate) const CONFIG_KEYS: &str = "types, relations, schemaHint, language, model, engine, \
     chunkChars, minConfidence, source, session, resolve, dryRun, facts";

/// Why an extraction failed.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ExtractError {
    /// No chat endpoint is installed.
    #[error(
        "no chat upstream is configured for extraction (set DREVO_EXTRACT_UPSTREAM or \
         DREVO_TEXT2CYPHER_UPSTREAM; see CALL drevo.extract.status())"
    )]
    NotConfigured,
    /// `engine: 'local'` was asked for and no entity model is installed.
    #[error(
        "no local entity model is installed for engine 'local' (build with the ner-local \
         feature and set DREVO_NER_MODEL_DIR; see CALL drevo.extract.status())"
    )]
    NoTagger,
    /// Facts were asked for with `engine: 'local'` and no chat endpoint is
    /// installed: the local model finds entities only.
    #[error(
        "facts are read by the chat model and no chat upstream is configured (set \
         DREVO_EXTRACT_UPSTREAM or DREVO_TEXT2CYPHER_UPSTREAM, or ingest with facts: false; \
         engine 'local' finds entities only; see CALL drevo.extract.status())"
    )]
    FactsNeedUpstream,
    /// The local entity model failed.
    #[error("local entity model error: {0}")]
    Tagger(String),
    /// The endpoint setting is unusable.
    #[error("invalid extraction setting: {0}")]
    Invalid(String),
    /// The endpoint call failed in a way a later call may not (a rate
    /// limit, a server error, a timeout, a lost connection).
    #[error("extraction upstream error: {0}")]
    Upstream(String),
    /// The endpoint refused the call in a way it will refuse it again (a
    /// client error other than a rate limit or a timeout).
    #[error("extraction upstream error: {0}")]
    Refused(String),
    /// The model did not answer with the JSON object, even when asked again.
    #[error("the model did not return the extraction JSON after a retry: {0}")]
    Malformed(String),
}

impl ExtractError {
    /// Whether running the same extraction again later may succeed: when
    /// the endpoint failed in a way that passes ([`ExtractError::Upstream`])
    /// or none is installed yet. A refused call, a malformed answer after
    /// the retry and an unusable setting fail the same way again.
    ///
    /// ```
    /// use drevo::extract::ExtractError;
    ///
    /// assert!(ExtractError::Upstream("upstream returned 429".into()).is_retryable());
    /// assert!(!ExtractError::Malformed("no JSON".into()).is_retryable());
    /// ```
    #[must_use]
    pub fn is_retryable(&self) -> bool {
        matches!(
            self,
            Self::Upstream(_) | Self::NotConfigured | Self::NoTagger | Self::FactsNeedUpstream
        )
    }
}

/// How `drevo.extract.ingest` finds an entity that is already known.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Resolve {
    /// The same name and type.
    #[default]
    Exact,
    /// Also a similar name of the same type, as `rememberEntity`
    /// resolves it with `resolve: 'fuzzy'`.
    Fuzzy,
}

/// What finds the entity mentions of an extraction.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Engine {
    /// The chat model, with the facts in the same answer.
    #[default]
    Llm,
    /// The installed local span model ([`tagger`]); facts, when asked
    /// for, still come from the chat model.
    Local,
}

impl Engine {
    /// The config value naming it: `llm` or `local`.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Llm => "llm",
            Self::Local => "local",
        }
    }
}

/// An extraction config map, parsed (see [`ExtractOptions::from_value`]).
#[derive(Debug, Clone, PartialEq)]
pub struct ExtractOptions {
    /// Entity types to look for, upper-snake-case.
    pub types: Vec<String>,
    /// Allowed relations, upper-snake-case; `None` lets the model name them.
    pub relations: Option<Vec<String>>,
    /// Domain vocabulary for the instructions.
    pub schema_hint: Option<String>,
    /// The text's language, or `auto`.
    pub language: String,
    /// The model to ask instead of the endpoint's.
    pub model: Option<String>,
    /// What finds the entity mentions.
    pub engine: Engine,
    /// Passage size in characters.
    pub chunk_chars: usize,
    /// Items below this confidence are dropped.
    pub min_confidence: f64,
    /// `ingest`: the source the text is.
    pub source: Option<SourceRef>,
    /// `ingest`: the conversation whose newest message mentions the entities.
    pub session: Option<String>,
    /// `ingest`: how known entities are found.
    pub resolve: Resolve,
    /// `ingest`: count without writing.
    pub dry_run: bool,
    /// `ingest`: whether facts are read too; `None` is the engine's
    /// default (yes for `llm`, no for `local`).
    pub facts: Option<bool>,
}

/// The keys only `drevo.extract.ingest` takes.
const INGEST_ONLY: [&str; 5] = ["source", "session", "resolve", "dryRun", "facts"];

/// How a config value is shown in an error: a number or string as itself,
/// anything else by its type.
fn describe(v: &Value) -> String {
    match v {
        Value::Integer(n) => n.to_string(),
        Value::Float(f) => f.to_string(),
        Value::String(s) => format!("'{s}'"),
        other => other.type_name().to_string(),
    }
}

/// How a value that should be a number is shown: the number, else its type.
fn number(v: &Value) -> String {
    match v {
        Value::Integer(_) | Value::Float(_) => describe(v),
        other => other.type_name().to_string(),
    }
}

/// A string config value.
fn string(key: &str, v: &Value) -> Result<String, String> {
    match v {
        Value::String(s) => Ok(s.clone()),
        other => Err(format!("{key} must be a string, got {}", other.type_name())),
    }
}

/// A list of strings, or `None` when `v` is not one.
fn strings(v: &Value) -> Option<Vec<String>> {
    match v {
        Value::List(items) => items
            .iter()
            .map(|i| match i {
                Value::String(s) => Some(s.clone()),
                _ => None,
            })
            .collect(),
        _ => None,
    }
}

/// The `types` list: non-empty, no blank entry, upper-snake-cased.
fn type_list(v: &Value) -> Result<Vec<String>, String> {
    let refuse = |got: &str| format!("types must be a non-empty list of strings, got {got}");
    let list = strings(v).ok_or_else(|| refuse(v.type_name()))?;
    if list.is_empty() {
        return Err(refuse("an empty list"));
    }
    let mut types: Vec<String> = Vec::with_capacity(list.len());
    for t in list {
        let t = upper_snake(&t);
        if t.is_empty() {
            return Err(refuse("a blank string"));
        }
        if !types.contains(&t) {
            types.push(t);
        }
    }
    Ok(types)
}

/// The passage size when a call names none.
pub(crate) const DEFAULT_CHUNK_CHARS: usize = 1500;
/// The smallest passage size a call may ask for.
pub(crate) const MIN_CHUNK_CHARS: usize = 20;
/// The largest passage size a call may ask for.
pub(crate) const MAX_CHUNK_CHARS: usize = 100_000;

impl Default for ExtractOptions {
    fn default() -> Self {
        Self {
            types: DEFAULT_TYPES.iter().map(|t| (*t).to_string()).collect(),
            relations: None,
            schema_hint: None,
            language: "auto".into(),
            model: None,
            engine: Engine::Llm,
            chunk_chars: DEFAULT_CHUNK_CHARS,
            min_confidence: 0.5,
            source: None,
            session: None,
            resolve: Resolve::Exact,
            dry_run: false,
            facts: None,
        }
    }
}

impl ExtractOptions {
    /// What `drevo.extract.ingest` reads with these options: the entities,
    /// and the facts unless `facts` says otherwise (by default yes with the
    /// `llm` engine, no with `local`).
    #[must_use]
    pub fn ingest_want(&self) -> Want {
        let facts = self.facts.unwrap_or(self.engine == Engine::Llm);
        if facts {
            Want::Both
        } else {
            Want::Entities
        }
    }

    /// Whether an extraction made with `self` is the one `other` would make:
    /// the same types, relations, schema hint, language, model, engine,
    /// passage size and confidence floor, reading facts or not alike. The keys only `drevo.extract.ingest` reads
    /// (`source`, `session`, `resolve`, `dryRun`) do not change it.
    #[must_use]
    pub fn extracts_like(&self, other: &Self) -> bool {
        self.types == other.types
            && self.relations == other.relations
            && self.schema_hint == other.schema_hint
            && self.language == other.language
            && self.model == other.model
            && self.chunk_chars == other.chunk_chars
            && self.min_confidence.to_bits() == other.min_confidence.to_bits()
            && self.engine == other.engine
            && self.ingest_want() == other.ingest_want()
    }

    /// Parse a config map; `null` gives the defaults. `ingest` allows the
    /// keys only `drevo.extract.ingest` takes (`source`, `session`,
    /// `resolve`, `dryRun`) and requires `source`.
    ///
    /// # Errors
    ///
    /// A message naming the key when it is unknown (listing the accepted
    /// keys), only for `ingest`, of the wrong type or out of range, or when
    /// `ingest` has no `source`.
    pub fn from_value(value: &Value, ingest: bool) -> Result<Self, String> {
        let mut o = Self::default();
        let map = match value {
            Value::Null => BTreeMap::new(),
            Value::Map(map) => map.clone(),
            other => {
                return Err(format!(
                    "the config must be a map, got {}",
                    other.type_name()
                ))
            }
        };
        for (key, v) in &map {
            if matches!(v, Value::Null) {
                continue;
            }
            let key = key.as_str();
            if !ingest && INGEST_ONLY.contains(&key) {
                return Err(format!("`{key}` applies to drevo.extract.ingest only"));
            }
            match key {
                "types" => o.types = type_list(v)?,
                "relations" => {
                    o.relations = Some(
                        strings(v)
                            .ok_or_else(|| {
                                format!(
                                    "relations must be a list of strings or null, got {}",
                                    v.type_name()
                                )
                            })?
                            .iter()
                            .map(|r| upper_snake(r))
                            .filter(|r| !r.is_empty())
                            .collect(),
                    );
                }
                "schemaHint" => o.schema_hint = Some(string("schemaHint", v)?),
                "language" => o.language = string("language", v)?,
                "model" => {
                    let model = string("model", v)?;
                    if model.trim().is_empty() {
                        return Err("model must be a non-blank string, got a blank string".into());
                    }
                    o.model = Some(model.trim().to_string());
                }
                "engine" => {
                    o.engine = match v {
                        Value::String(e) if e.trim().eq_ignore_ascii_case("llm") => Engine::Llm,
                        Value::String(e) if e.trim().eq_ignore_ascii_case("local") => Engine::Local,
                        other => {
                            return Err(format!(
                                "engine must be 'llm' or 'local', got {}",
                                describe(other)
                            ))
                        }
                    };
                }
                "facts" => match v {
                    Value::Bool(b) => o.facts = Some(*b),
                    other => {
                        return Err(format!(
                            "facts must be a boolean, got {}",
                            other.type_name()
                        ))
                    }
                },
                "chunkChars" => {
                    o.chunk_chars = match v {
                        Value::Integer(n) => usize::try_from(*n)
                            .ok()
                            .filter(|n| (MIN_CHUNK_CHARS..=MAX_CHUNK_CHARS).contains(n)),
                        _ => None,
                    }
                    .ok_or_else(|| {
                        format!(
                            "chunkChars must be an integer from {MIN_CHUNK_CHARS} to \
                             {MAX_CHUNK_CHARS}, got {}",
                            number(v)
                        )
                    })?;
                }
                "minConfidence" => {
                    o.min_confidence = match v {
                        Value::Integer(n) => Some(*n as f64),
                        Value::Float(f) => Some(*f),
                        _ => None,
                    }
                    .filter(|c| (0.0..=1.0).contains(c))
                    .ok_or_else(|| {
                        format!(
                            "minConfidence must be a number from 0 to 1, got {}",
                            number(v)
                        )
                    })?;
                }
                "source" => {
                    o.source = Some(match v {
                        Value::String(id) => SourceRef::Id(id.clone()),
                        Value::Map(_) => SourceRef::Spec(SourceSpec::from_value(v)?),
                        other => {
                            return Err(format!(
                                "source must be an id or a map {{id, uri, title, kind}}, got {}",
                                other.type_name()
                            ))
                        }
                    });
                }
                "session" => match v {
                    Value::String(s) => o.session = Some(s.clone()),
                    other => {
                        return Err(format!(
                            "session must be a string or null, got {}",
                            other.type_name()
                        ))
                    }
                },
                "resolve" => {
                    o.resolve = match v {
                        Value::String(s) if s.eq_ignore_ascii_case("exact") => Resolve::Exact,
                        Value::String(s) if s.eq_ignore_ascii_case("fuzzy") => Resolve::Fuzzy,
                        other => {
                            return Err(format!(
                                "resolve must be 'exact' or 'fuzzy', got {}",
                                describe(other)
                            ))
                        }
                    };
                }
                "dryRun" => match v {
                    Value::Bool(b) => o.dry_run = *b,
                    other => {
                        return Err(format!(
                            "dryRun must be a boolean, got {}",
                            other.type_name()
                        ))
                    }
                },
                other => {
                    return Err(format!(
                        "unknown config key `{other}`; expected {CONFIG_KEYS}"
                    ))
                }
            }
        }
        if ingest && o.source.is_none() {
            return Err(
                "drevo.extract.ingest needs a `source`: an id or a map {id, uri, title, kind}"
                    .into(),
            );
        }
        Ok(o)
    }
}

/// Which lists an extraction asks the model to fill.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Want {
    /// Entity mentions only.
    Entities,
    /// Facts only.
    Facts,
    /// Both.
    Both,
}

/// One passage and what was kept from the model's answer for it, with
/// offsets into the passage.
#[derive(Debug, Clone, PartialEq)]
pub struct ChunkExtraction {
    /// The passage.
    pub chunk: Chunk,
    /// The entities and facts located in it.
    pub accepted: Accepted,
}

/// Extract from every passage of `text` (cut at `options.chunk_chars`), one
/// call per passage. A passage that is only whitespace is not sent.
///
/// # Errors
///
/// [`ExtractError::Upstream`] when a call fails, [`ExtractError::Malformed`]
/// when an answer is not the JSON object twice in a row.
pub fn extract_chunks(
    completer: &dyn ChatCompleter,
    text: &str,
    options: &ExtractOptions,
    want: Want,
) -> Result<Vec<ChunkExtraction>, ExtractError> {
    let prompt = prompt::system_prompt(&PromptOptions {
        types: &options.types,
        relations: options.relations.as_deref(),
        schema_hint: options.schema_hint.as_deref(),
        language: &options.language,
        entities: want != Want::Facts,
        facts: want != Want::Entities,
        known: &[],
    });
    let accept_options = AcceptOptions {
        types: &options.types,
        relations: options.relations.as_deref(),
        min_confidence: options.min_confidence,
    };
    let mut out = Vec::new();
    for chunk in chunk::split(text, options.chunk_chars) {
        let accepted = if chunk.text.trim().is_empty() {
            Accepted::default()
        } else {
            let raw = ask(completer, &prompt, &chunk.text, options.model.as_deref())?;
            let mut accepted = parse::accept(&raw, &chunk.text, &accept_options);
            if want == Want::Facts {
                accepted.entities.clear();
            }
            if want == Want::Entities {
                accepted.facts.clear();
            }
            accepted
        };
        out.push(ChunkExtraction { chunk, accepted });
    }
    Ok(out)
}

/// One extraction call for `passage`, asked once more with [`JSON_NUDGE`]
/// when the answer is not the JSON object.
fn ask(
    completer: &dyn ChatCompleter,
    system: &str,
    passage: &str,
    model: Option<&str>,
) -> Result<parse::RawResponse, ExtractError> {
    let upstream = |e: LlmError| {
        if e.is_retryable() {
            ExtractError::Upstream(e.to_string())
        } else {
            ExtractError::Refused(e.to_string())
        }
    };
    let mut request = ChatRequest {
        model: model.map(str::to_string),
        messages: vec![
            ChatMessage::system(system),
            ChatMessage::user(prompt::user_message(passage)),
        ],
    };
    let first = completer.complete(&request).map_err(upstream)?;
    if let Ok(raw) = parse::parse_response(&first) {
        return Ok(raw);
    }
    request.messages.push(ChatMessage::assistant(first));
    request.messages.push(ChatMessage::user(JSON_NUDGE));
    let second = completer.complete(&request).map_err(upstream)?;
    parse::parse_response(&second).map_err(ExtractError::Malformed)
}

/// Extract from `text` with offsets into the whole text: what
/// [`extract_chunks`] finds, with an item read twice where passages overlap
/// kept once.
///
/// # Errors
///
/// As [`extract_chunks`].
pub fn extract_text(
    completer: &dyn ChatCompleter,
    text: &str,
    options: &ExtractOptions,
    want: Want,
) -> Result<Accepted, ExtractError> {
    Ok(merge_chunks(extract_chunks(
        completer, text, options, want,
    )?))
}

/// The items of `found` with offsets into the whole text, an item read
/// twice where passages overlap kept once (what [`extract_text`] returns).
#[must_use]
pub fn merge_chunks(found: Vec<ChunkExtraction>) -> Accepted {
    let mut out = Accepted::default();
    let mut seen_entities = HashSet::new();
    let mut seen_facts = HashSet::new();
    for found in found {
        let base = found.chunk.offset;
        out.skipped += found.accepted.skipped;
        for mut e in found.accepted.entities {
            e.offset += base;
            if seen_entities.insert((e.offset, e.name.clone(), e.entity_type.clone())) {
                out.entities.push(e);
            }
        }
        for mut f in found.accepted.facts {
            f.offset += base;
            let key = (
                f.offset,
                f.subject.clone(),
                f.relation.clone(),
                f.object.clone(),
            );
            if seen_facts.insert(key) {
                out.facts.push(f);
            }
        }
    }
    out
}

/// Extract from every passage of `text` with the local span model: the
/// entities are the tagger's spans ([`tagger::spans_to_entities`]); when
/// `want` includes facts, `completer` is asked for the facts only, told the
/// entities already found. A passage that is only whitespace is not read.
///
/// # Errors
///
/// [`ExtractError::Tagger`] when the model fails,
/// [`ExtractError::FactsNeedUpstream`] when facts are wanted without a
/// `completer`, else as [`extract_chunks`].
pub fn extract_chunks_local(
    tagger: &dyn tagger::EntityTagger,
    completer: Option<&dyn ChatCompleter>,
    text: &str,
    options: &ExtractOptions,
    want: Want,
) -> Result<Vec<ChunkExtraction>, ExtractError> {
    let completer = match want {
        Want::Entities => None,
        _ => Some(completer.ok_or(ExtractError::FactsNeedUpstream)?),
    };
    let accept_options = AcceptOptions {
        types: &options.types,
        relations: options.relations.as_deref(),
        min_confidence: options.min_confidence,
    };
    let mut out = Vec::new();
    for chunk in chunk::split(text, options.chunk_chars) {
        if chunk.text.trim().is_empty() {
            out.push(ChunkExtraction {
                chunk,
                accepted: Accepted::default(),
            });
            continue;
        }
        let spans = tagger
            .tag(&chunk.text, &options.types, options.min_confidence)
            .map_err(ExtractError::Tagger)?;
        let mut accepted = tagger::spans_to_entities(&chunk.text, spans, options);
        if let Some(completer) = completer {
            let mut known: Vec<(String, String)> = Vec::new();
            for e in &accepted.entities {
                let pair = (e.name.clone(), e.entity_type.clone());
                if !known.contains(&pair) {
                    known.push(pair);
                }
            }
            let prompt = prompt::system_prompt(&PromptOptions {
                types: &options.types,
                relations: options.relations.as_deref(),
                schema_hint: options.schema_hint.as_deref(),
                language: &options.language,
                entities: false,
                facts: true,
                known: &known,
            });
            let raw = ask(completer, &prompt, &chunk.text, options.model.as_deref())?;
            let facts = parse::accept(&raw, &chunk.text, &accept_options);
            accepted.facts = facts.facts;
            accepted.skipped += facts.skipped;
        }
        if want == Want::Facts {
            accepted.entities.clear();
        }
        out.push(ChunkExtraction { chunk, accepted });
    }
    Ok(out)
}

/// Whether the installed engines can run an extraction with `options`
/// that wants `want`.
///
/// # Errors
///
/// [`ExtractError::NotConfigured`] for `engine: 'llm'` without a chat
/// endpoint, [`ExtractError::NoTagger`] for `local` without a tagger,
/// [`ExtractError::FactsNeedUpstream`] for `local` facts without a chat
/// endpoint.
pub fn ready(options: &ExtractOptions, want: Want) -> Result<(), ExtractError> {
    match options.engine {
        Engine::Llm => installed().map(|_| ()).ok_or(ExtractError::NotConfigured),
        Engine::Local => {
            tagger::installed().ok_or(ExtractError::NoTagger)?;
            if want != Want::Entities && installed().is_none() {
                return Err(ExtractError::FactsNeedUpstream);
            }
            Ok(())
        }
    }
}

/// Extract from every passage of `text` with the installed engines, as
/// `options.engine` says ([`extract_chunks`] or [`extract_chunks_local`]).
///
/// # Errors
///
/// As [`ready`], then as the engine's extraction.
pub fn extract_installed(
    text: &str,
    options: &ExtractOptions,
    want: Want,
) -> Result<Vec<ChunkExtraction>, ExtractError> {
    ready(options, want)?;
    let completer = installed();
    match options.engine {
        Engine::Llm => {
            let completer = completer.ok_or(ExtractError::NotConfigured)?;
            extract_chunks(completer.as_ref(), text, options, want)
        }
        Engine::Local => {
            let tagger = tagger::installed().ok_or(ExtractError::NoTagger)?;
            extract_chunks_local(tagger.as_ref(), completer.as_deref(), text, options, want)
        }
    }
}

thread_local! {
    /// An extraction already made for a text with some options, used by
    /// `drevo.extract.ingest` on this thread instead of asking the model
    /// again.
    static PREPARED: std::cell::RefCell<Option<Memo>> = const { std::cell::RefCell::new(None) };
}

/// Run `work` with `found` as the extraction of `text` with `options`: a
/// `drevo.extract.ingest` of exactly `text`, with options that extract the
/// same way ([`ExtractOptions::extracts_like`]), that `work` runs on this
/// thread writes `found` instead of calling the model. An ingest job, and a
/// statement that opens with the call, extract outside any transaction, then
/// write this way, so a write retried after a conflict does not ask the
/// model again.
pub(crate) fn with_prepared<R>(
    text: &str,
    options: &ExtractOptions,
    found: Vec<ChunkExtraction>,
    work: impl FnOnce() -> R,
) -> R {
    struct Restore(Option<Memo>);
    impl Drop for Restore {
        fn drop(&mut self) {
            let outer = self.0.take();
            PREPARED.with(|p| *p.borrow_mut() = outer);
        }
    }
    let outer = PREPARED.with(|p| {
        p.borrow_mut()
            .replace((text.to_string(), options.clone(), found))
    });
    let _restore = Restore(outer);
    work()
}

/// The extraction prepared for `text` with `options` on this thread
/// ([`with_prepared`]), if any.
pub(crate) fn prepared_for(text: &str, options: &ExtractOptions) -> Option<Vec<ChunkExtraction>> {
    PREPARED.with(|p| {
        p.borrow()
            .as_ref()
            .filter(|(t, o, _)| t == text && o.extracts_like(options))
            .map(|(_, _, found)| found.clone())
    })
}

thread_local! {
    /// The extractions made on this thread inside [`with_memo`], by text and
    /// options; `None` outside it.
    static MEMO: std::cell::RefCell<Option<Vec<Memo>>> = const { std::cell::RefCell::new(None) };
}

/// One remembered extraction of [`MEMO`].
type Memo = (String, ExtractOptions, Vec<ChunkExtraction>);

/// Run `work` remembering every [`prepare_ingest`] it makes on this thread,
/// so the same text with the same options is extracted once however often
/// `work` asks. A writing statement runs its attempts inside one memo: an
/// attempt retried after a commit conflict does not ask the model again.
/// Nested calls share the outermost memo.
pub(crate) fn with_memo<R>(work: impl FnOnce() -> R) -> R {
    struct Clear;
    impl Drop for Clear {
        fn drop(&mut self) {
            MEMO.with(|m| *m.borrow_mut() = None);
        }
    }
    let outer = MEMO.with(|m| {
        let mut memo = m.borrow_mut();
        let outer = memo.is_some();
        if !outer {
            *memo = Some(Vec::new());
        }
        outer
    });
    if outer {
        return work();
    }
    let _clear = Clear;
    work()
}

/// The extraction of `text` that `drevo.extract.ingest` writes: the one
/// prepared on this thread ([`with_prepared`]), else the one remembered by
/// [`with_memo`], else a call to the installed model per passage (recorded
/// for [`status`]). The ingest scheduler and a statement that opens with the
/// call both prepare it this way before the write begins, outside the
/// writer's turn and the statement timeout.
///
/// # Errors
///
/// As [`ready`] for what the ingest reads ([`ExtractOptions::ingest_want`]),
/// else as [`extract_installed`].
pub(crate) fn prepare_ingest(
    text: &str,
    options: &ExtractOptions,
) -> Result<Vec<ChunkExtraction>, ExtractError> {
    if let Some(found) = prepared_for(text, options) {
        return Ok(found);
    }
    let remembered = MEMO.with(|m| {
        m.borrow().as_ref().and_then(|memo| {
            memo.iter()
                .find(|(t, o, _)| t == text && o.extracts_like(options))
                .map(|(_, _, found)| found.clone())
        })
    });
    if let Some(found) = remembered {
        return Ok(found);
    }
    let want = options.ingest_want();
    ready(options, want)?;
    let found = extract_installed(text, options, want);
    match &found {
        Ok(found) => record(Ok(found.iter().map(|f| f.accepted.skipped).sum())),
        Err(e) => record(Err(e)),
    }
    let found = found?;
    MEMO.with(|m| {
        if let Some(memo) = m.borrow_mut().as_mut() {
            memo.push((text.to_string(), options.clone(), found.clone()));
        }
    });
    Ok(found)
}

/// The process-wide chat endpoint extraction uses.
static GLOBAL: std::sync::RwLock<Option<Arc<dyn ChatCompleter>>> = std::sync::RwLock::new(None);

/// What the last extraction call reported, for `drevo.extract.status()`.
static LAST: std::sync::Mutex<LastRun> = std::sync::Mutex::new(LastRun {
    error: None,
    skipped: None,
});

#[derive(Debug)]
struct LastRun {
    error: Option<String>,
    skipped: Option<u64>,
}

/// Install the chat endpoint extraction uses, replacing any other.
///
/// Every database's ingest scheduler wakes up: jobs queued while no
/// endpoint was installed start now.
pub fn install(completer: Arc<dyn ChatCompleter>) {
    *GLOBAL.write().unwrap_or_else(|e| e.into_inner()) = Some(completer);
    crate::ingest::wake();
}

/// Remove the installed chat endpoint: extraction reports "not configured".
pub fn uninstall() {
    *GLOBAL.write().unwrap_or_else(|e| e.into_inner()) = None;
}

/// The installed chat endpoint, if any.
#[must_use]
pub fn installed() -> Option<Arc<dyn ChatCompleter>> {
    GLOBAL.read().unwrap_or_else(|e| e.into_inner()).clone()
}

/// Record the outcome of an extraction call for [`status`]: its error, or
/// how many items it dropped.
pub fn record(outcome: Result<usize, &ExtractError>) {
    let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
    match outcome {
        Ok(skipped) => {
            last.error = None;
            last.skipped = Some(u64::try_from(skipped).unwrap_or(u64::MAX));
        }
        Err(e) => last.error = Some(e.to_string()),
    }
}

/// The state `drevo.extract.status()` reports.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExtractStatus {
    /// Whether a chat endpoint is installed.
    pub configured: bool,
    /// Its default model.
    pub model: Option<String>,
    /// Its URL (never a key).
    pub upstream: Option<String>,
    /// The error of the last call, `None` when it succeeded.
    pub last_error: Option<String>,
    /// How many items the last successful call dropped.
    pub last_skipped: Option<u64>,
    /// The engines that can find entities now: `llm` with a chat endpoint,
    /// `local` with an entity model.
    pub engines: Vec<String>,
    /// The local entity model's name, when one is installed.
    pub ner_model: Option<String>,
}

/// The installed endpoint and the last call's outcome.
#[must_use]
pub fn status() -> ExtractStatus {
    let completer = installed();
    let ner = tagger::installed();
    let last = LAST.lock().unwrap_or_else(|e| e.into_inner());
    ExtractStatus {
        configured: completer.is_some(),
        model: completer.as_ref().and_then(|c| c.model()),
        upstream: completer.as_ref().and_then(|c| c.upstream()),
        last_error: last.error.clone(),
        last_skipped: last.skipped,
        engines: [
            completer.as_ref().map(|_| Engine::Llm),
            ner.as_ref().map(|_| Engine::Local),
        ]
        .into_iter()
        .flatten()
        .map(|e| e.as_str().to_string())
        .collect(),
        ner_model: ner.as_ref().and_then(|t| t.model()),
    }
}

/// Serialises the unit tests that install a process-wide endpoint.
#[cfg(test)]
pub(crate) static TEST_GLOBAL_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::Mutex;

    use super::*;
    use crate::cypher::provenance::SourceSpec;
    use crate::llm::{ChatRequest, LlmError};

    fn map(pairs: &[(&str, Value)]) -> Value {
        Value::Map(
            pairs
                .iter()
                .map(|(k, v)| ((*k).to_string(), v.clone()))
                .collect::<BTreeMap<_, _>>(),
        )
    }

    fn s(v: &str) -> Value {
        Value::String(v.into())
    }

    fn list(xs: &[&str]) -> Value {
        Value::List(xs.iter().map(|x| s(x)).collect())
    }

    fn err(value: &Value, ingest: bool) -> String {
        ExtractOptions::from_value(value, ingest).unwrap_err()
    }

    // ── options ──────────────────────────────────────────────────────────

    #[test]
    fn null_config_gives_the_defaults() {
        let o = ExtractOptions::from_value(&Value::Null, false).unwrap();
        assert_eq!(o, ExtractOptions::default());
        assert_eq!(o.types, DEFAULT_TYPES);
        assert_eq!(o.chunk_chars, 1500);
        assert!((o.min_confidence - 0.5).abs() < 1e-9);
        assert_eq!(o.language, "auto");
    }

    #[test]
    fn every_key_is_read() {
        let o = ExtractOptions::from_value(
            &map(&[
                ("types", list(&["person", "space ship"])),
                ("relations", list(&["works at"])),
                ("schemaHint", s("A novel.")),
                ("language", s("ru")),
                ("model", s("llama3.1")),
                ("chunkChars", Value::Integer(400)),
                ("minConfidence", Value::Float(0.7)),
                ("source", s("book-1")),
                ("session", s("chat-1")),
                ("resolve", s("fuzzy")),
                ("dryRun", Value::Bool(true)),
            ]),
            true,
        )
        .unwrap();
        assert_eq!(o.types, ["PERSON", "SPACE_SHIP"]);
        assert_eq!(o.relations, Some(vec!["WORKS_AT".to_string()]));
        assert_eq!(o.schema_hint.as_deref(), Some("A novel."));
        assert_eq!(o.language, "ru");
        assert_eq!(o.model.as_deref(), Some("llama3.1"));
        assert_eq!(o.chunk_chars, 400);
        assert!((o.min_confidence - 0.7).abs() < 1e-9);
        assert_eq!(o.source, Some(SourceRef::Id("book-1".into())));
        assert_eq!(o.session.as_deref(), Some("chat-1"));
        assert_eq!(o.resolve, Resolve::Fuzzy);
        assert!(o.dry_run);
    }

    #[test]
    fn a_source_map_is_a_spec() {
        let o = ExtractOptions::from_value(
            &map(&[(
                "source",
                map(&[
                    ("id", s("doc-1")),
                    ("title", s("Notes")),
                    ("kind", s("document")),
                ]),
            )]),
            true,
        )
        .unwrap();
        assert_eq!(
            o.source,
            Some(SourceRef::Spec(SourceSpec {
                id: "doc-1".into(),
                uri: None,
                title: Some("Notes".into()),
                kind: Some("document".into()),
            }))
        );
    }

    #[test]
    fn a_null_value_is_the_default() {
        let o = ExtractOptions::from_value(&map(&[("model", Value::Null)]), false).unwrap();
        assert_eq!(o.model, None);
    }

    #[test]
    fn the_engine_and_facts_keys_are_read() {
        let o = ExtractOptions::from_value(
            &map(&[
                ("engine", s(" Local ")),
                ("source", s("b")),
                ("facts", Value::Bool(true)),
            ]),
            true,
        )
        .unwrap();
        assert_eq!(o.engine, Engine::Local);
        assert_eq!(o.facts, Some(true));
        let o = ExtractOptions::from_value(&map(&[("engine", s("llm"))]), false).unwrap();
        assert_eq!(o.engine, Engine::Llm);
        assert_eq!(ExtractOptions::default().engine, Engine::Llm);
        assert_eq!(ExtractOptions::default().facts, None);
        assert_eq!(Engine::Local.as_str(), "local");
        assert_eq!(Engine::Llm.as_str(), "llm");
    }

    #[test]
    fn ingest_reads_facts_by_default_only_with_the_llm_engine() {
        let with = |engine, facts| ExtractOptions {
            engine,
            facts,
            ..ExtractOptions::default()
        };
        assert_eq!(with(Engine::Llm, None).ingest_want(), Want::Both);
        assert_eq!(with(Engine::Llm, Some(true)).ingest_want(), Want::Both);
        assert_eq!(with(Engine::Llm, Some(false)).ingest_want(), Want::Entities);
        assert_eq!(with(Engine::Local, None).ingest_want(), Want::Entities);
        assert_eq!(
            with(Engine::Local, Some(false)).ingest_want(),
            Want::Entities
        );
        assert_eq!(with(Engine::Local, Some(true)).ingest_want(), Want::Both);
    }

    #[test]
    fn the_engine_and_facts_change_the_extraction() {
        let base = ExtractOptions::default();
        let local = ExtractOptions {
            engine: Engine::Local,
            ..base.clone()
        };
        let no_facts = ExtractOptions {
            facts: Some(false),
            ..base.clone()
        };
        let same_facts = ExtractOptions {
            facts: Some(true),
            ..base.clone()
        };
        assert!(!base.extracts_like(&local));
        assert!(!base.extracts_like(&no_facts));
        assert!(base.extracts_like(&same_facts), "llm reads facts anyway");
    }

    #[test]
    fn an_unknown_key_is_named_with_the_accepted_ones() {
        let e = err(&map(&[("chunkSize", Value::Integer(5))]), false);
        assert_eq!(
            e,
            format!("unknown config key `chunkSize`; expected {CONFIG_KEYS}")
        );
    }

    #[test]
    fn ingest_only_keys_are_refused_elsewhere() {
        for key in ["source", "session", "resolve", "dryRun", "facts"] {
            let e = err(&map(&[(key, s("x"))]), false);
            assert_eq!(
                e,
                format!("`{key}` applies to drevo.extract.ingest only"),
                "{key}"
            );
        }
    }

    #[test]
    fn ingest_needs_a_source() {
        assert_eq!(
            err(&Value::Null, true),
            "drevo.extract.ingest needs a `source`: an id or a map {id, uri, title, kind}"
        );
    }

    #[test]
    fn a_config_that_is_not_a_map_is_refused() {
        assert_eq!(
            err(&Value::Integer(3), false),
            "the config must be a map, got Integer"
        );
    }

    #[test]
    fn wrong_types_and_ranges_are_refused() {
        let cases: Vec<(Value, &str)> = vec![
            (
                map(&[("types", s("PERSON"))]),
                "types must be a non-empty list of strings, got String",
            ),
            (
                map(&[("types", Value::List(vec![]))]),
                "types must be a non-empty list of strings, got an empty list",
            ),
            (
                map(&[("types", list(&["  "]))]),
                "types must be a non-empty list of strings, got a blank string",
            ),
            (
                map(&[("relations", Value::Integer(1))]),
                "relations must be a list of strings or null, got Integer",
            ),
            (
                map(&[("schemaHint", Value::Integer(1))]),
                "schemaHint must be a string, got Integer",
            ),
            (
                map(&[("language", Value::Bool(true))]),
                "language must be a string, got Boolean",
            ),
            (
                map(&[("model", s(" "))]),
                "model must be a non-blank string, got a blank string",
            ),
            (
                map(&[("chunkChars", Value::Integer(5))]),
                "chunkChars must be an integer from 20 to 100000, got 5",
            ),
            (
                map(&[("chunkChars", s("big"))]),
                "chunkChars must be an integer from 20 to 100000, got String",
            ),
            (
                map(&[("minConfidence", Value::Float(1.5))]),
                "minConfidence must be a number from 0 to 1, got 1.5",
            ),
            (
                map(&[("minConfidence", s("high"))]),
                "minConfidence must be a number from 0 to 1, got String",
            ),
            (
                map(&[("engine", s("spacy"))]),
                "engine must be 'llm' or 'local', got 'spacy'",
            ),
            (
                map(&[("engine", Value::Integer(1))]),
                "engine must be 'llm' or 'local', got 1",
            ),
        ];
        for (value, want) in cases {
            assert_eq!(err(&value, false), want);
        }
        let ingest_cases: Vec<(Value, &str)> = vec![
            (
                map(&[("source", Value::Integer(1))]),
                "source must be an id or a map {id, uri, title, kind}, got Integer",
            ),
            (
                map(&[("source", map(&[("title", s("x"))]))]),
                "a source map needs an id",
            ),
            (
                map(&[("source", s("b")), ("session", Value::Integer(1))]),
                "session must be a string or null, got Integer",
            ),
            (
                map(&[("source", s("b")), ("resolve", s("nearest"))]),
                "resolve must be 'exact' or 'fuzzy', got 'nearest'",
            ),
            (
                map(&[("source", s("b")), ("dryRun", s("yes"))]),
                "dryRun must be a boolean, got String",
            ),
            (
                map(&[("source", s("b")), ("facts", s("yes"))]),
                "facts must be a boolean, got String",
            ),
        ];
        for (value, want) in ingest_cases {
            assert_eq!(err(&value, true), want);
        }
    }

    // ── the pipeline, with fake endpoints ────────────────────────────────

    /// Answers each call with the next canned reply and records the requests.
    struct Script {
        replies: Mutex<Vec<Result<String, LlmError>>>,
        seen: Mutex<Vec<ChatRequest>>,
    }

    impl Script {
        fn new(replies: Vec<Result<&str, LlmError>>) -> Self {
            Self {
                replies: Mutex::new(
                    replies
                        .into_iter()
                        .rev()
                        .map(|r| r.map(str::to_string))
                        .collect(),
                ),
                seen: Mutex::new(Vec::new()),
            }
        }

        fn calls(&self) -> Vec<ChatRequest> {
            self.seen.lock().unwrap().clone()
        }
    }

    impl ChatCompleter for Script {
        fn complete(&self, request: &ChatRequest) -> Result<String, LlmError> {
            self.seen.lock().unwrap().push(request.clone());
            self.replies
                .lock()
                .unwrap()
                .pop()
                .unwrap_or_else(|| Err(LlmError::Upstream("no more replies".into())))
        }
    }

    const DANA: &str = r#"{"entities": [{"name": "Dana", "type": "PERSON", "surface": "Dana", "offset": 0}],
  "facts": [{"subject": "Dana", "subjectType": "PERSON", "relation": "joined", "object": "Acme",
             "objectType": "ORGANIZATION", "quote": "Dana joined Acme", "offset": 0}]}"#;

    #[test]
    fn one_passage_is_one_call_with_the_prompt_and_the_text() {
        let script = Script::new(vec![Ok(DANA)]);
        let options = ExtractOptions {
            model: Some("llama3.1".into()),
            ..ExtractOptions::default()
        };
        let found = extract_chunks(&script, "Dana joined Acme.", &options, Want::Both).unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].accepted.entities.len(), 1);
        assert_eq!(found[0].accepted.facts[0].relation, "JOINED");
        let calls = script.calls();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].model.as_deref(), Some("llama3.1"));
        assert_eq!(calls[0].messages[0].role, "system");
        assert!(calls[0].messages[0].content.contains("PERSON, OBJECT"));
        assert!(calls[0].messages[1].content.contains("Dana joined Acme."));
    }

    #[test]
    fn a_malformed_answer_is_asked_for_once_more() {
        let script = Script::new(vec![Ok("Sorry, here you go: Dana."), Ok(DANA)]);
        let found = extract_chunks(
            &script,
            "Dana joined Acme.",
            &ExtractOptions::default(),
            Want::Both,
        )
        .unwrap();
        assert_eq!(found[0].accepted.entities.len(), 1);
        let calls = script.calls();
        assert_eq!(calls.len(), 2);
        let retry = &calls[1].messages;
        assert_eq!(retry[2].role, "assistant");
        assert_eq!(retry[2].content, "Sorry, here you go: Dana.");
        assert_eq!(retry[3].content, prompt::JSON_NUDGE);
    }

    #[test]
    fn a_second_malformed_answer_fails() {
        let script = Script::new(vec![Ok("nope"), Ok("still nope")]);
        let e = extract_chunks(
            &script,
            "Dana joined Acme.",
            &ExtractOptions::default(),
            Want::Both,
        )
        .unwrap_err();
        assert_eq!(
            e.to_string(),
            "the model did not return the extraction JSON after a retry: \
         no JSON object in the answer ('still nope')"
        );
        assert_eq!(script.calls().len(), 2);
    }

    #[test]
    fn an_upstream_failure_is_not_retried() {
        let script = Script::new(vec![Err(LlmError::Upstream(
            "upstream returned 500".into(),
        ))]);
        let e = extract_chunks(
            &script,
            "Dana joined Acme.",
            &ExtractOptions::default(),
            Want::Both,
        )
        .unwrap_err();
        assert_eq!(e, ExtractError::Upstream("upstream returned 500".into()));
        assert_eq!(
            e.to_string(),
            "extraction upstream error: upstream returned 500"
        );
        assert_eq!(script.calls().len(), 1);
    }

    #[test]
    fn a_refused_call_is_not_retryable_and_a_rate_limit_is() {
        let refused = Script::new(vec![Err(LlmError::Status {
            status: 400,
            message: "upstream returned 400 Bad Request: bad model".into(),
        })]);
        let e = extract_chunks(
            &refused,
            "Dana joined Acme.",
            &ExtractOptions::default(),
            Want::Both,
        )
        .unwrap_err();
        assert_eq!(
            e,
            ExtractError::Refused("upstream returned 400 Bad Request: bad model".into())
        );
        assert_eq!(
            e.to_string(),
            "extraction upstream error: upstream returned 400 Bad Request: bad model"
        );
        assert!(!e.is_retryable());
        let limited = Script::new(vec![Err(LlmError::Status {
            status: 429,
            message: "upstream returned 429 Too Many Requests: slow down".into(),
        })]);
        let e = extract_chunks(
            &limited,
            "Dana joined Acme.",
            &ExtractOptions::default(),
            Want::Both,
        )
        .unwrap_err();
        assert_eq!(
            e,
            ExtractError::Upstream("upstream returned 429 Too Many Requests: slow down".into())
        );
        assert!(e.is_retryable());
    }

    #[test]
    fn which_extraction_errors_are_retryable() {
        assert!(ExtractError::Upstream("timed out".into()).is_retryable());
        assert!(ExtractError::NotConfigured.is_retryable());
        assert!(!ExtractError::Refused("401".into()).is_retryable());
        assert!(!ExtractError::Malformed("prose".into()).is_retryable());
        assert!(!ExtractError::Invalid("bad url".into()).is_retryable());
    }

    #[test]
    fn a_blank_text_makes_no_call() {
        let script = Script::new(vec![]);
        let found =
            extract_chunks(&script, "  \n ", &ExtractOptions::default(), Want::Both).unwrap();
        assert!(found.iter().all(|c| c.accepted == Accepted::default()));
        assert!(script.calls().is_empty());
    }

    /// Answers with the mention of every "Dana" in the passage it is sent.
    struct EveryDana;
    impl ChatCompleter for EveryDana {
        fn complete(&self, request: &ChatRequest) -> Result<String, LlmError> {
            let text = request
                .messages
                .last()
                .map(|m| m.content.clone())
                .unwrap_or_default();
            let passage = text
                .split_once("Text:\n")
                .map(|(_, p)| p)
                .unwrap_or_default()
                .to_string();
            let mut items = Vec::new();
            let mut from = 0;
            while let Some(i) = passage[from..].find("Dana") {
                let byte = from + i;
                let offset = passage[..byte].chars().count();
                items.push(serde_json::json!({
                    "name": "Dana", "type": "PERSON", "surface": "Dana", "offset": offset
                }));
                from = byte + 4;
            }
            Ok(serde_json::json!({ "entities": items, "facts": [] }).to_string())
        }
    }

    #[test]
    fn whole_text_offsets_span_passages_and_overlaps_are_kept_once() {
        let text = "Дана и Dana. ".repeat(12);
        let options = ExtractOptions {
            chunk_chars: 40,
            ..ExtractOptions::default()
        };
        let found = extract_text(&EveryDana, &text, &options, Want::Entities).unwrap();
        assert_eq!(found.entities.len(), 12, "{:?}", found.entities);
        for e in &found.entities {
            let at: String = text.chars().skip(e.offset).take(e.length).collect();
            assert_eq!(at, "Dana");
        }
        let mut offsets: Vec<usize> = found.entities.iter().map(|e| e.offset).collect();
        offsets.dedup();
        assert_eq!(offsets.len(), 12);
    }

    #[test]
    fn want_picks_the_lists() {
        let script = Script::new(vec![Ok(DANA)]);
        let found = extract_text(
            &script,
            "Dana joined Acme.",
            &ExtractOptions::default(),
            Want::Facts,
        )
        .unwrap();
        assert!(found.entities.is_empty());
        assert_eq!(found.facts.len(), 1);
        assert!(script.calls()[0].messages[0]
            .content
            .contains("Leave \"entities\" empty"));
    }

    // ── the process-wide endpoint and its status ─────────────────────────

    struct Named;
    impl ChatCompleter for Named {
        fn complete(&self, _: &ChatRequest) -> Result<String, LlmError> {
            Ok("{}".into())
        }
        fn model(&self) -> Option<String> {
            Some("m".into())
        }
        fn upstream(&self) -> Option<String> {
            Some("http://llm.test/v1/chat/completions".into())
        }
    }

    #[test]
    fn install_status_and_uninstall() {
        let _serial = TEST_GLOBAL_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        uninstall();
        assert!(installed().is_none());
        assert!(!status().configured);
        install(Arc::new(Named));
        assert!(installed().is_some());
        let st = status();
        assert!(st.configured);
        assert_eq!(st.model.as_deref(), Some("m"));
        assert_eq!(
            st.upstream.as_deref(),
            Some("http://llm.test/v1/chat/completions")
        );
        record(Err(&ExtractError::Upstream("boom".into())));
        assert_eq!(
            status().last_error.as_deref(),
            Some("extraction upstream error: boom")
        );
        record(Ok(3));
        assert_eq!(status().last_error, None);
        assert_eq!(status().last_skipped, Some(3));
        uninstall();
        assert!(installed().is_none());
    }

    #[test]
    fn a_prepared_extraction_serves_only_its_text_and_only_inside() {
        let found = vec![ChunkExtraction {
            chunk: chunk::Chunk {
                order: 4,
                offset: 10,
                length: 4,
                text: "Dana".into(),
            },
            accepted: Accepted::default(),
        }];
        let o = ExtractOptions::default();
        assert_eq!(prepared_for("Dana", &o), None);
        let inside = with_prepared("Dana", &o, found.clone(), || {
            (prepared_for("Dana", &o), prepared_for("Acme", &o))
        });
        assert_eq!(inside, (Some(found), None));
        assert_eq!(prepared_for("Dana", &o), None);
    }

    /// Counts the calls it answers, each with no item.
    struct Counting(Mutex<usize>);
    impl ChatCompleter for Counting {
        fn complete(&self, _: &ChatRequest) -> Result<String, LlmError> {
            *self.0.lock().unwrap() += 1;
            Ok(r#"{"entities": [], "facts": []}"#.into())
        }
    }

    #[test]
    fn prepare_ingest_asks_once_per_text_and_options_inside_a_memo() {
        let _serial = TEST_GLOBAL_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let model = Arc::new(Counting(Mutex::new(0)));
        install(model.clone());
        let calls = || *model.0.lock().unwrap();
        let text = "Dana joined Acme. Acme is in Oslo.";
        let options = ExtractOptions {
            chunk_chars: 20,
            ..ExtractOptions::default()
        };
        assert!(chunk::split(text, 20).len() >= 2);
        let (first, asked, again) = with_memo(|| {
            let first = prepare_ingest(text, &options).unwrap();
            let asked = calls();
            let again = with_memo(|| prepare_ingest(text, &options).unwrap());
            (first, asked, again)
        });
        assert!(asked > 0);
        assert_eq!(first, again);
        assert_eq!(calls(), asked, "the memo served the second ask");
        let other = ExtractOptions {
            chunk_chars: 40,
            ..options.clone()
        };
        with_memo(|| prepare_ingest(text, &other).unwrap());
        assert!(calls() > asked, "other options are another extraction");
        let before = calls();
        prepare_ingest(text, &options).unwrap();
        assert_eq!(calls(), before + asked, "nothing is remembered outside");
        let before = calls();
        let prepared = with_prepared(text, &options, Vec::new(), || {
            prepare_ingest(text, &options)
        });
        assert_eq!(prepared.unwrap(), Vec::new());
        assert_eq!(calls(), before, "a prepared extraction asks nothing");
        uninstall();
        assert!(matches!(
            prepare_ingest(text, &options),
            Err(ExtractError::NotConfigured)
        ));
    }

    #[test]
    fn an_extraction_serves_only_the_same_text_with_options_that_extract_alike() {
        let _serial = TEST_GLOBAL_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let model = Arc::new(Counting(Mutex::new(0)));
        install(model.clone());
        let calls = || *model.0.lock().unwrap();
        let text = "Dana joined Acme.";
        let base = ExtractOptions::default();
        let variants = [
            ExtractOptions {
                types: vec!["PERSON".into()],
                ..base.clone()
            },
            ExtractOptions {
                relations: Some(vec!["WORKS_AT".into()]),
                ..base.clone()
            },
            ExtractOptions {
                schema_hint: Some("A novel.".into()),
                ..base.clone()
            },
            ExtractOptions {
                language: "ru".into(),
                ..base.clone()
            },
            ExtractOptions {
                model: Some("other".into()),
                ..base.clone()
            },
            ExtractOptions {
                chunk_chars: 400,
                ..base.clone()
            },
            ExtractOptions {
                min_confidence: 0.9,
                ..base.clone()
            },
        ];
        // Ingest-only keys extract the same way.
        let same = ExtractOptions {
            source: Some(SourceRef::Id("book-1".into())),
            session: Some("chat-1".into()),
            resolve: Resolve::Fuzzy,
            dry_run: true,
            ..base.clone()
        };
        with_prepared(text, &base, Vec::new(), || {
            assert_eq!(prepare_ingest(text, &same).unwrap(), Vec::new());
            assert_eq!(calls(), 0, "same text, same extraction: no call");
            for (i, other) in variants.iter().enumerate() {
                prepare_ingest(text, other).unwrap();
                assert_eq!(calls(), i + 1, "another extraction asks: {other:?}");
            }
        });
        with_memo(|| {
            prepare_ingest(text, &base).unwrap();
            let asked = calls();
            prepare_ingest(text, &same).unwrap();
            assert_eq!(calls(), asked, "the memo serves alike options");
            prepare_ingest(text, &variants[0]).unwrap();
            assert_eq!(calls(), asked + 1, "the memo does not serve other types");
        });
        uninstall();
    }

    // ── the local engine, with a fake tagger ────────────────────────────

    /// Tags every occurrence of its words, recording what it was asked.
    struct Words {
        words: Vec<(&'static str, &'static str, f64)>,
        asked: Mutex<Vec<(String, Vec<String>, f64)>>,
        fail: bool,
    }

    impl Words {
        fn new(words: &[(&'static str, &'static str, f64)]) -> Self {
            Self {
                words: words.to_vec(),
                asked: Mutex::new(Vec::new()),
                fail: false,
            }
        }
    }

    impl tagger::EntityTagger for Words {
        fn tag(
            &self,
            passage: &str,
            types: &[String],
            min_score: f64,
        ) -> Result<Vec<tagger::TaggedSpan>, String> {
            self.asked
                .lock()
                .unwrap()
                .push((passage.to_string(), types.to_vec(), min_score));
            if self.fail {
                return Err("out of memory".into());
            }
            let chars: Vec<char> = passage.chars().collect();
            let mut spans = Vec::new();
            for (word, entity_type, score) in &self.words {
                let w: Vec<char> = word.chars().collect();
                for start in 0..chars.len().saturating_sub(w.len() - 1) {
                    if chars[start..start + w.len()] == w[..] {
                        spans.push(tagger::TaggedSpan {
                            offset: start,
                            length: w.len(),
                            entity_type: (*entity_type).to_string(),
                            score: *score,
                        });
                    }
                }
            }
            Ok(spans)
        }

        fn model(&self) -> Option<String> {
            Some("fake-gliner".into())
        }
    }

    fn local() -> ExtractOptions {
        ExtractOptions {
            engine: Engine::Local,
            ..ExtractOptions::default()
        }
    }

    #[test]
    fn local_entities_are_the_tagger_spans_at_their_place_in_each_passage() {
        let tagger = Words::new(&[("Dana", "PERSON", 0.9), ("Acme", "ORGANIZATION", 0.4)]);
        let text = "Dana joined Acme. Later Dana left Oslo for good.";
        let options = ExtractOptions {
            chunk_chars: 24,
            min_confidence: 0.3,
            ..local()
        };
        let found = extract_chunks_local(&tagger, None, text, &options, Want::Entities).unwrap();
        assert!(found.len() >= 2, "{found:?}");
        for f in &found {
            for e in &f.accepted.entities {
                let at: String = f.chunk.text.chars().skip(e.offset).take(e.length).collect();
                assert_eq!(at, e.surface, "offsets are into the passage");
            }
        }
        let merged = merge_chunks(found);
        let got: Vec<(&str, usize)> = merged
            .entities
            .iter()
            .map(|e| (e.surface.as_str(), e.offset))
            .collect();
        assert_eq!(got, vec![("Dana", 0), ("Acme", 12), ("Dana", 24)]);
        let asked = tagger.asked.lock().unwrap();
        assert_eq!(asked[0].1, ExtractOptions::default().types);
        assert!((asked[0].2 - 0.3).abs() < 1e-9, "the floor is passed on");
    }

    #[test]
    fn local_entities_honour_the_types_and_the_floor() {
        let tagger = Words::new(&[("Dana", "PERSON", 0.9), ("Acme", "ORGANIZATION", 0.4)]);
        let options = ExtractOptions {
            types: vec!["PERSON".into(), "ORGANIZATION".into()],
            ..local()
        };
        let found = merge_chunks(
            extract_chunks_local(&tagger, None, "Dana joined Acme.", &options, Want::Entities)
                .unwrap(),
        );
        assert_eq!(found.entities.len(), 1, "Acme is below 0.5: {found:?}");
        assert_eq!(found.skipped, 1);
        let only_orgs = ExtractOptions {
            types: vec!["ORGANIZATION".into()],
            min_confidence: 0.1,
            ..local()
        };
        let found = merge_chunks(
            extract_chunks_local(
                &tagger,
                None,
                "Dana joined Acme.",
                &only_orgs,
                Want::Entities,
            )
            .unwrap(),
        );
        assert_eq!(found.entities[0].surface, "Acme");
        assert_eq!(tagger.asked.lock().unwrap()[1].1, ["ORGANIZATION"]);
    }

    #[test]
    fn local_facts_without_a_chat_model_fail_clearly() {
        let tagger = Words::new(&[("Dana", "PERSON", 0.9)]);
        for want in [Want::Facts, Want::Both] {
            let e = extract_chunks_local(&tagger, None, "Dana joined Acme.", &local(), want)
                .unwrap_err();
            assert_eq!(e, ExtractError::FactsNeedUpstream);
        }
        let m = ExtractError::FactsNeedUpstream.to_string();
        assert!(m.contains("DREVO_EXTRACT_UPSTREAM"), "{m}");
        assert!(m.contains("facts: false"), "{m}");
    }

    #[test]
    fn local_facts_ask_the_chat_model_for_facts_only_naming_the_entities_found() {
        let tagger = Words::new(&[("Dana", "PERSON", 0.9), ("Acme", "ORGANIZATION", 0.8)]);
        // The model also reports an entity: with the local engine only the
        // tagger's count.
        let script = Script::new(vec![Ok(DANA)]);
        let found = extract_chunks_local(
            &tagger,
            Some(&script),
            "Dana joined Acme.",
            &local(),
            Want::Both,
        )
        .unwrap();
        let accepted = &found[0].accepted;
        assert_eq!(accepted.facts.len(), 1);
        assert_eq!(accepted.facts[0].relation, "JOINED");
        let names: Vec<(&str, f64)> = accepted
            .entities
            .iter()
            .map(|e| (e.surface.as_str(), e.confidence))
            .collect();
        assert_eq!(names, vec![("Dana", 0.9), ("Acme", 0.8)]);
        let calls = script.calls();
        assert_eq!(calls.len(), 1);
        let system = &calls[0].messages[0].content;
        assert!(system.contains("Leave \"entities\" empty"), "{system}");
        assert!(
            system.contains("Dana (PERSON), Acme (ORGANIZATION)"),
            "{system}"
        );
        let only_facts = extract_chunks_local(
            &tagger,
            Some(&Script::new(vec![Ok(DANA)])),
            "Dana joined Acme.",
            &local(),
            Want::Facts,
        )
        .unwrap();
        assert!(only_facts[0].accepted.entities.is_empty());
        assert_eq!(only_facts[0].accepted.facts.len(), 1);
    }

    #[test]
    fn local_entities_alone_never_call_the_chat_model() {
        let tagger = Words::new(&[("Dana", "PERSON", 0.9)]);
        let script = Script::new(vec![]);
        extract_chunks_local(
            &tagger,
            Some(&script),
            "Dana ran.",
            &local(),
            Want::Entities,
        )
        .unwrap();
        assert!(script.calls().is_empty());
    }

    #[test]
    fn a_failing_tagger_is_an_error_that_is_not_retried() {
        let mut tagger = Words::new(&[]);
        tagger.fail = true;
        let e =
            extract_chunks_local(&tagger, None, "Dana ran.", &local(), Want::Entities).unwrap_err();
        assert_eq!(e, ExtractError::Tagger("out of memory".into()));
        assert_eq!(e.to_string(), "local entity model error: out of memory");
        assert!(!e.is_retryable());
    }

    #[test]
    fn a_blank_passage_is_not_tagged() {
        let tagger = Words::new(&[]);
        let found =
            extract_chunks_local(&tagger, None, "   \n  ", &local(), Want::Entities).unwrap();
        assert!(found.iter().all(|f| f.accepted == Accepted::default()));
        assert!(tagger.asked.lock().unwrap().is_empty());
    }

    #[test]
    fn readiness_follows_the_engine_and_what_is_wanted() {
        let _serial = TEST_GLOBAL_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        uninstall();
        tagger::uninstall();
        let llm = ExtractOptions::default();
        assert_eq!(
            ready(&llm, Want::Entities),
            Err(ExtractError::NotConfigured)
        );
        assert_eq!(ready(&local(), Want::Entities), Err(ExtractError::NoTagger));
        tagger::install(Arc::new(Words::new(&[])));
        assert_eq!(ready(&local(), Want::Entities), Ok(()));
        assert_eq!(
            ready(&local(), Want::Both),
            Err(ExtractError::FactsNeedUpstream)
        );
        assert_eq!(
            ready(&llm, Want::Entities),
            Err(ExtractError::NotConfigured)
        );
        install(Arc::new(Named));
        assert_eq!(ready(&local(), Want::Both), Ok(()));
        assert_eq!(ready(&llm, Want::Both), Ok(()));
        tagger::uninstall();
        assert_eq!(ready(&local(), Want::Entities), Err(ExtractError::NoTagger));
        uninstall();
        assert!(
            ExtractError::NoTagger.is_retryable(),
            "a model may come later"
        );
        assert!(ExtractError::FactsNeedUpstream.is_retryable());
        let m = ExtractError::NoTagger.to_string();
        assert!(
            m.contains("DREVO_NER_MODEL_DIR") && m.contains("ner-local"),
            "{m}"
        );
    }

    #[test]
    fn the_installed_engines_extract_as_the_options_say() {
        let _serial = TEST_GLOBAL_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        uninstall();
        tagger::uninstall();
        assert_eq!(
            extract_installed("Dana ran.", &local(), Want::Entities),
            Err(ExtractError::NoTagger)
        );
        tagger::install(Arc::new(Words::new(&[("Dana", "PERSON", 0.9)])));
        let found = extract_installed("Dana ran.", &local(), Want::Entities).unwrap();
        assert_eq!(found[0].accepted.entities[0].surface, "Dana");
        let model = Arc::new(Counting(Mutex::new(0)));
        install(model.clone());
        extract_installed("Dana ran.", &ExtractOptions::default(), Want::Both).unwrap();
        assert_eq!(*model.0.lock().unwrap(), 1, "llm asks the chat model");
        extract_installed("Dana ran.", &local(), Want::Entities).unwrap();
        assert_eq!(*model.0.lock().unwrap(), 1, "local entities do not");
        tagger::uninstall();
        uninstall();
    }

    #[test]
    fn a_local_ingest_needs_no_chat_model() {
        let _serial = TEST_GLOBAL_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        uninstall();
        tagger::install(Arc::new(Words::new(&[("Dana", "PERSON", 0.9)])));
        let found = prepare_ingest("Dana ran.", &local()).unwrap();
        assert_eq!(found[0].accepted.entities.len(), 1);
        let with_facts = ExtractOptions {
            facts: Some(true),
            ..local()
        };
        assert_eq!(
            prepare_ingest("Dana ran.", &with_facts),
            Err(ExtractError::FactsNeedUpstream)
        );
        tagger::uninstall();
    }

    #[test]
    fn status_lists_the_engines_that_can_run() {
        let _serial = TEST_GLOBAL_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        uninstall();
        tagger::uninstall();
        assert!(status().engines.is_empty());
        assert_eq!(status().ner_model, None);
        tagger::install(Arc::new(Words::new(&[])));
        assert_eq!(status().engines, ["local"]);
        assert_eq!(status().ner_model.as_deref(), Some("fake-gliner"));
        assert!(
            !status().configured,
            "configured is still the chat endpoint"
        );
        install(Arc::new(Named));
        assert_eq!(status().engines, ["llm", "local"]);
        tagger::uninstall();
        uninstall();
    }

    #[test]
    fn not_configured_names_the_status_procedure() {
        assert!(ExtractError::NotConfigured
            .to_string()
            .contains("CALL drevo.extract.status()"));
    }
}
