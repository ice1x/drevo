//! An [`EntityTagger`] that runs a GLiNER span model on CPU inside the server
//! (issue #902, feature `ner-local`).
//!
//! GLiNER reads the entity types as words of its input, so it takes any
//! list of types, and scores every span of up to `max_width` words of the
//! passage against every type. [`GlinerTagger::load`] reads a model
//! directory holding:
//!
//! - `gliner_config.json`, the GLiNER config (`max_width`, `max_len`,
//!   `hidden_size`; the special tokens default to `<<ENT>>` and `<<SEP>>`);
//! - `model.safetensors`, its weights;
//! - `tokenizer.json`, the encoder's tokenizer with the special tokens;
//! - `encoder_config.json`, the DeBERTa-v2 config of the encoder (the
//!   `config.json` of `microsoft/mdeberta-v3-base` for GLiNER multi v2.1),
//!   unless `gliner_config.json` carries it as `encoder_config`.
//!
//! The server loads it from `DREVO_NER_MODEL_DIR` at startup; nothing is
//! downloaded.
//!
//! ```
//! use drevo::extract::gliner::{write_tiny_model, GlinerTagger};
//! use drevo::extract::tagger::EntityTagger;
//!
//! let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
//!     .join("target/ner-tests")
//!     .join(format!("doc-{}", std::process::id()));
//! write_tiny_model(&dir).unwrap();
//! let tagger = GlinerTagger::load(&dir).unwrap();
//! let spans = tagger.tag("dana met lee", &["PERSON".to_string()], 0.0).unwrap();
//! assert!(!spans.is_empty());
//! # std::fs::remove_dir_all(&dir).unwrap();
//! ```

use std::collections::HashMap;
use std::path::Path;
use std::sync::Mutex;

use candle_core::{DType, Device, Module, Tensor};
use candle_nn::{Linear, VarBuilder, VarMap};
use candle_transformers::models::debertav2::{Config as EncoderConfig, DebertaV2Model};
use serde::Deserialize;
use tokenizers::Tokenizer;

use super::tagger::{words, EntityTagger, TaggedSpan};

/// The most tokens one forward pass reads: a window of words whose prompt
/// and text take more is cut in two.
const MAX_TOKENS: usize = 512;

/// Where the GLiNER weights keep the encoder.
const ENCODER: &str = "token_rep_layer.bert_layer.model";

/// The GLiNER config: the keys the model needs, the others ignored.
#[derive(Debug, Clone, Deserialize)]
struct GlinerConfig {
    /// The widest span, in words.
    max_width: usize,
    /// The most words read at once.
    #[serde(default = "default_max_len")]
    max_len: usize,
    /// The width of the span and type vectors.
    hidden_size: usize,
    /// The token before each type in the prompt.
    #[serde(default = "default_ent_token")]
    ent_token: String,
    /// The token closing the prompt.
    #[serde(default = "default_sep_token")]
    sep_token: String,
    /// The encoder's vocabulary with the special tokens; read from the
    /// weights when absent.
    #[serde(default)]
    vocab_size: Option<usize>,
    /// The encoder's config, when it is not in `encoder_config.json`.
    #[serde(default)]
    encoder_config: Option<serde_json::Value>,
    /// How a span is read; only `markerV0` is supported.
    #[serde(default = "default_span_mode")]
    span_mode: String,
    /// Which subtoken stands for a word; only `first` is supported.
    #[serde(default = "default_pooling")]
    subtoken_pooling: String,
}

fn default_max_len() -> usize {
    384
}
fn default_ent_token() -> String {
    "<<ENT>>".into()
}
fn default_sep_token() -> String {
    "<<SEP>>".into()
}
fn default_span_mode() -> String {
    "markerV0".into()
}
fn default_pooling() -> String {
    "first".into()
}

/// Two linear layers with a ReLU between (the dropout of training is off):
/// GLiNER's projection layer, `in -> 4 * out -> out`.
struct Mlp {
    first: Linear,
    second: Linear,
}

impl Mlp {
    fn load(vb: &VarBuilder, input: usize, output: usize) -> candle_core::Result<Self> {
        Ok(Self {
            first: candle_nn::linear(input, output * 4, vb.pp("0"))?,
            second: candle_nn::linear(output * 4, output, vb.pp("3"))?,
        })
    }

    fn forward(&self, x: &Tensor) -> candle_core::Result<Tensor> {
        self.second.forward(&self.first.forward(x)?.relu()?)
    }
}

/// One direction of a PyTorch LSTM layer: gates `i, f, g, o`.
struct LstmDirection {
    w_ih: Tensor,
    w_hh_t: Tensor,
    bias: Tensor,
    hidden: usize,
}

impl LstmDirection {
    fn load(
        vb: &VarBuilder,
        input: usize,
        hidden: usize,
        suffix: &str,
    ) -> candle_core::Result<Self> {
        let init = candle_nn::init::DEFAULT_KAIMING_NORMAL;
        let get = |shape: (usize, usize), name: &str| {
            vb.get_with_hints(shape, &format!("{name}{suffix}"), init)
        };
        let bias = |name: &str| vb.get_with_hints(4 * hidden, &format!("{name}{suffix}"), init);
        Ok(Self {
            w_ih: get((4 * hidden, input), "weight_ih_l0")?,
            w_hh_t: get((4 * hidden, hidden), "weight_hh_l0")?
                .t()?
                .contiguous()?,
            bias: (bias("bias_ih_l0")? + bias("bias_hh_l0")?)?,
            hidden,
        })
    }

    /// The hidden state at every step of `x` (`[steps, input]`), read
    /// backwards when `reverse`, each at its own step.
    fn run(&self, x: &Tensor, reverse: bool) -> candle_core::Result<Tensor> {
        let steps = x.dim(0)?;
        let h = self.hidden;
        let gates_x = x.matmul(&self.w_ih.t()?)?.broadcast_add(&self.bias)?;
        let mut state = Tensor::zeros((1, h), DType::F32, x.device())?;
        let mut cell = state.clone();
        let mut out: Vec<Option<Tensor>> = vec![None; steps];
        let order: Vec<usize> = if reverse {
            (0..steps).rev().collect()
        } else {
            (0..steps).collect()
        };
        for t in order {
            let gates = (gates_x.narrow(0, t, 1)? + state.matmul(&self.w_hh_t)?)?;
            let i = candle_nn::ops::sigmoid(&gates.narrow(1, 0, h)?)?;
            let f = candle_nn::ops::sigmoid(&gates.narrow(1, h, h)?)?;
            let g = gates.narrow(1, 2 * h, h)?.tanh()?;
            let o = candle_nn::ops::sigmoid(&gates.narrow(1, 3 * h, h)?)?;
            cell = ((f * cell)? + (i * g)?)?;
            state = (o * cell.tanh()?)?;
            out[t] = Some(state.clone());
        }
        Tensor::cat(&out.into_iter().flatten().collect::<Vec<_>>(), 0)
    }
}

/// GLiNER's bidirectional LSTM over the word vectors.
struct BiLstm {
    forward: LstmDirection,
    backward: LstmDirection,
}

impl BiLstm {
    fn load(vb: &VarBuilder, width: usize) -> candle_core::Result<Self> {
        let vb = vb.pp("rnn.lstm");
        Ok(Self {
            forward: LstmDirection::load(&vb, width, width / 2, "")?,
            backward: LstmDirection::load(&vb, width, width / 2, "_reverse")?,
        })
    }

    fn forward(&self, x: &Tensor) -> candle_core::Result<Tensor> {
        Tensor::cat(
            &[self.forward.run(x, false)?, self.backward.run(x, true)?],
            1,
        )
    }
}

/// The network: the encoder, the projection to `hidden_size`, the LSTM,
/// the span and type layers.
struct Network {
    encoder: DebertaV2Model,
    projection: Option<Linear>,
    rnn: Option<BiLstm>,
    project_start: Mlp,
    project_end: Mlp,
    out_project: Mlp,
    prompt: Mlp,
}

impl Network {
    fn load(
        vb: &VarBuilder,
        config: &GlinerConfig,
        encoder: &EncoderConfig,
        rnn: bool,
    ) -> candle_core::Result<Self> {
        let width = config.hidden_size;
        let spans = vb.pp("span_rep_layer.span_rep_layer");
        Ok(Self {
            encoder: DebertaV2Model::load(vb.pp(ENCODER), encoder)?,
            projection: if encoder.hidden_size == width {
                None
            } else {
                Some(candle_nn::linear(
                    encoder.hidden_size,
                    width,
                    vb.pp("token_rep_layer.projection"),
                )?)
            },
            rnn: if rnn {
                Some(BiLstm::load(vb, width)?)
            } else {
                None
            },
            project_start: Mlp::load(&spans.pp("project_start"), width, width)?,
            project_end: Mlp::load(&spans.pp("project_end"), width, width)?,
            out_project: Mlp::load(&spans.pp("out_project"), 2 * width, width)?,
            prompt: Mlp::load(&vb.pp("prompt_rep_layer"), width, width)?,
        })
    }
}

/// A GLiNER model loaded from a model directory.
pub struct GlinerTagger {
    network: Network,
    tokenizer: Tokenizer,
    config: GlinerConfig,
    ent_id: u32,
    device: Device,
    name: String,
    /// One passage at a time: bounds the memory of the forward passes.
    gate: Mutex<()>,
}

/// A message about `path`.
fn file_error(path: &Path, error: impl std::fmt::Display) -> String {
    format!("cannot read {}: {error}", path.display())
}

/// Read and parse the JSON file `path`.
fn read_json<T: serde::de::DeserializeOwned>(path: &Path) -> Result<T, String> {
    let text = std::fs::read_to_string(path).map_err(|e| file_error(path, e))?;
    serde_json::from_str(&text).map_err(|e| file_error(path, e))
}

/// The words a type is asked as: `SPACE_SHIP` is `space ship`.
fn label(entity_type: &str) -> String {
    entity_type.to_lowercase().replace('_', " ")
}

/// Why a window could not be read in one pass.
enum WindowError {
    /// Its prompt and words take more than [`MAX_TOKENS`] tokens.
    TooLong,
    /// The model failed.
    Failed(String),
}

impl From<candle_core::Error> for WindowError {
    fn from(e: candle_core::Error) -> Self {
        Self::Failed(e.to_string())
    }
}

impl GlinerTagger {
    /// Load the model in `dir` (see the module docs for its files).
    ///
    /// # Errors
    ///
    /// A message naming the file that is missing or cannot be read, or the
    /// setting that is not supported.
    pub fn load(dir: &Path) -> Result<Self, String> {
        let device = Device::Cpu;
        let config_path = dir.join("gliner_config.json");
        let config: GlinerConfig = read_json(&config_path)?;
        if config.span_mode != "markerV0" {
            return Err(file_error(
                &config_path,
                format!(
                    "span_mode `{}` is not supported (markerV0 is)",
                    config.span_mode
                ),
            ));
        }
        if config.subtoken_pooling != "first" {
            return Err(file_error(
                &config_path,
                format!(
                    "subtoken_pooling `{}` is not supported (first is)",
                    config.subtoken_pooling
                ),
            ));
        }
        let mut encoder: EncoderConfig = match &config.encoder_config {
            Some(v) if !v.is_null() => serde_json::from_value(v.clone())
                .map_err(|e| file_error(&config_path, format!("encoder_config: {e}")))?,
            _ => {
                let path = dir.join("encoder_config.json");
                read_json(&path).map_err(|e| {
                    format!(
                        "{e} (the encoder's DeBERTa-v2 config, or encoder_config in \
                         gliner_config.json)"
                    )
                })?
            }
        };

        let tokenizer_path = dir.join("tokenizer.json");
        let tokenizer =
            Tokenizer::from_file(&tokenizer_path).map_err(|e| file_error(&tokenizer_path, e))?;
        let token = |t: &str| {
            tokenizer
                .token_to_id(t)
                .ok_or_else(|| file_error(&tokenizer_path, format!("no token `{t}`")))
        };
        let ent_id = token(&config.ent_token)?;
        token(&config.sep_token)?;

        let weights_path = dir.join("model.safetensors");
        let weights: HashMap<String, Tensor> =
            candle_core::safetensors::load(&weights_path, &device)
                .map_err(|e| file_error(&weights_path, e))?;
        let embeddings = format!("{ENCODER}.embeddings.word_embeddings.weight");
        encoder.vocab_size = match config.vocab_size {
            Some(n) => n,
            None => weights
                .get(&embeddings)
                .and_then(|t| t.dims().first().copied())
                .ok_or_else(|| file_error(&weights_path, format!("no tensor `{embeddings}`")))?,
        };
        let rnn = weights.contains_key("rnn.lstm.weight_ih_l0");
        let vb = VarBuilder::from_tensors(weights, DType::F32, &device);
        let network =
            Network::load(&vb, &config, &encoder, rnn).map_err(|e| file_error(&weights_path, e))?;

        let name = dir.file_name().map_or_else(
            || dir.display().to_string(),
            |n| n.to_string_lossy().into_owned(),
        );
        Ok(Self {
            network,
            tokenizer,
            config,
            ent_id,
            device,
            name,
            gate: Mutex::new(()),
        })
    }

    /// The score of every span of up to `max_width` of `words` (one window)
    /// for every label: `(start word, end word, label index, score)`.
    fn window(
        &self,
        words: &[&str],
        labels: &[String],
    ) -> Result<Vec<(usize, usize, usize, f32)>, WindowError> {
        let mut input: Vec<&str> = Vec::with_capacity(2 * labels.len() + 1 + words.len());
        for l in labels {
            input.push(&self.config.ent_token);
            input.push(l);
        }
        input.push(&self.config.sep_token);
        let prompt_words = input.len();
        input.extend_from_slice(words);
        let encoding = self
            .tokenizer
            .encode(&input[..], true)
            .map_err(|e| WindowError::Failed(e.to_string()))?;
        if encoding.len() > MAX_TOKENS {
            return Err(WindowError::TooLong);
        }
        let ids = encoding.get_ids();
        let tokens = ids.len();
        // The first subtoken of each word of the text; a word with no token
        // reads as zeros (row `tokens`).
        let mut first = vec![tokens as u32; words.len()];
        let mut seen = vec![false; words.len()];
        for (position, word) in encoding.get_word_ids().iter().enumerate() {
            let Some(word) = word.map(|w| w as usize) else {
                continue;
            };
            if word >= prompt_words {
                let w = word - prompt_words;
                if w < words.len() && !seen[w] {
                    seen[w] = true;
                    first[w] = position as u32;
                }
            }
        }
        let classes: Vec<u32> = ids
            .iter()
            .enumerate()
            .filter(|(_, id)| **id == self.ent_id)
            .map(|(p, _)| p as u32)
            .collect();
        if classes.len() != labels.len() {
            return Err(WindowError::Failed(format!(
                "the prompt holds {} type tokens for {} types",
                classes.len(),
                labels.len()
            )));
        }

        let net = &self.network;
        let input_ids = Tensor::new(ids, &self.device)?.unsqueeze(0)?;
        let hidden = net.encoder.forward(&input_ids, None, None)?.squeeze(0)?;
        let hidden = match &net.projection {
            Some(p) => p.forward(&hidden)?,
            None => hidden,
        };
        let width = hidden.dim(1)?;
        let padded = Tensor::cat(
            &[
                hidden.clone(),
                Tensor::zeros((1, width), DType::F32, &self.device)?,
            ],
            0,
        )?;
        let word_rep = padded.index_select(&Tensor::new(first.as_slice(), &self.device)?, 0)?;
        let word_rep = match &net.rnn {
            Some(rnn) => rnn.forward(&word_rep)?,
            None => word_rep,
        };
        let prompts = hidden.index_select(&Tensor::new(classes.as_slice(), &self.device)?, 0)?;
        let prompts = net.prompt.forward(&prompts)?;

        let mut bounds = Vec::new();
        for start in 0..words.len() {
            for end in start..(start + self.config.max_width).min(words.len()) {
                bounds.push((start, end));
            }
        }
        let starts: Vec<u32> = bounds.iter().map(|b| b.0 as u32).collect();
        let ends: Vec<u32> = bounds.iter().map(|b| b.1 as u32).collect();
        let start_rep = net
            .project_start
            .forward(&word_rep)?
            .index_select(&Tensor::new(starts.as_slice(), &self.device)?, 0)?;
        let end_rep = net
            .project_end
            .forward(&word_rep)?
            .index_select(&Tensor::new(ends.as_slice(), &self.device)?, 0)?;
        let span_rep = net
            .out_project
            .forward(&Tensor::cat(&[start_rep, end_rep], 1)?.relu()?)?;
        let scores = candle_nn::ops::sigmoid(&span_rep.matmul(&prompts.t()?)?)?.to_vec2::<f32>()?;
        let mut out = Vec::with_capacity(bounds.len() * labels.len());
        for ((start, end), row) in bounds.into_iter().zip(scores) {
            for (class, score) in row.into_iter().enumerate() {
                out.push((start, end, class, score));
            }
        }
        Ok(out)
    }

    /// The scored spans of `range` of the passage's words, the range cut in
    /// two while its tokens are too many for one pass.
    fn tag_words(
        &self,
        texts: &[&str],
        range: std::ops::Range<usize>,
        labels: &[String],
        out: &mut Vec<(usize, usize, usize, f32)>,
    ) -> Result<(), String> {
        match self.window(&texts[range.clone()], labels) {
            Ok(spans) => {
                out.extend(
                    spans
                        .into_iter()
                        .map(|(s, e, c, p)| (s + range.start, e + range.start, c, p)),
                );
                Ok(())
            }
            Err(WindowError::TooLong) if range.len() > 1 => {
                let middle = range.start + range.len() / 2;
                self.tag_words(texts, range.start..middle, labels, out)?;
                self.tag_words(texts, middle..range.end, labels, out)
            }
            Err(WindowError::TooLong) => Err(format!(
                "one word and the type list take more than {MAX_TOKENS} tokens"
            )),
            Err(WindowError::Failed(e)) => Err(e),
        }
    }
}

impl EntityTagger for GlinerTagger {
    fn tag(
        &self,
        passage: &str,
        types: &[String],
        min_score: f64,
    ) -> Result<Vec<TaggedSpan>, String> {
        let bounds = words(passage);
        if bounds.is_empty() || types.is_empty() {
            return Ok(Vec::new());
        }
        let chars: Vec<char> = passage.chars().collect();
        let texts: Vec<String> = bounds
            .iter()
            .map(|&(offset, length)| chars[offset..offset + length].iter().collect())
            .collect();
        let texts: Vec<&str> = texts.iter().map(String::as_str).collect();
        let labels: Vec<String> = types.iter().map(|t| label(t)).collect();
        let _gate = self.gate.lock().unwrap_or_else(|e| e.into_inner());
        let mut scored = Vec::new();
        let window = self.config.max_len.max(1);
        let mut start = 0;
        while start < texts.len() {
            let end = (start + window).min(texts.len());
            self.tag_words(&texts, start..end, &labels, &mut scored)?;
            start = end;
        }
        Ok(scored
            .into_iter()
            .filter(|&(_, _, _, score)| f64::from(score) >= min_score)
            .map(|(s, e, class, score)| {
                let offset = bounds[s].0;
                TaggedSpan {
                    offset,
                    length: bounds[e].0 + bounds[e].1 - offset,
                    entity_type: types[class].clone(),
                    score: f64::from(score),
                }
            })
            .collect())
    }

    fn model(&self) -> Option<String> {
        Some(self.name.clone())
    }
}

/// The `encoder_config.json` of the tiny model: one DeBERTa-v2 layer of 16
/// units with relative attention, as mDeBERTa-v3 has.
const TINY_ENCODER: &str = r#"{
  "model_type": "deberta-v2",
  "attention_probs_dropout_prob": 0.1,
  "hidden_act": "gelu",
  "hidden_dropout_prob": 0.1,
  "hidden_size": 16,
  "initializer_range": 0.02,
  "intermediate_size": 32,
  "max_position_embeddings": 64,
  "relative_attention": true,
  "position_buckets": 8,
  "norm_rel_ebd": "layer_norm",
  "share_att_key": true,
  "pos_att_type": "p2c|c2p",
  "layer_norm_eps": 1e-7,
  "max_relative_positions": -1,
  "position_biased_input": false,
  "num_attention_heads": 2,
  "num_hidden_layers": 1,
  "type_vocab_size": 0,
  "vocab_size": 32
}"#;

/// The `gliner_config.json` of the tiny model: spans of up to 3 words,
/// 8 words read at once.
const TINY_CONFIG: &str = r#"{
  "max_width": 3,
  "max_len": 8,
  "hidden_size": 8,
  "model_name": "tiny-deberta",
  "span_mode": "markerV0",
  "subtoken_pooling": "first",
  "ent_token": "<<ENT>>",
  "sep_token": "<<SEP>>"
}"#;

/// The `tokenizer.json` of the tiny model: whole lower-cased words, laid
/// out as `[CLS] words [SEP]` like DeBERTa's.
const TINY_TOKENIZER: &str = r#"{
  "version": "1.0",
  "truncation": null,
  "padding": null,
  "added_tokens": [
    {"id": 0, "content": "[PAD]", "single_word": false, "lstrip": false, "rstrip": false, "normalized": false, "special": true},
    {"id": 1, "content": "[CLS]", "single_word": false, "lstrip": false, "rstrip": false, "normalized": false, "special": true},
    {"id": 2, "content": "[SEP]", "single_word": false, "lstrip": false, "rstrip": false, "normalized": false, "special": true},
    {"id": 3, "content": "[UNK]", "single_word": false, "lstrip": false, "rstrip": false, "normalized": false, "special": true},
    {"id": 4, "content": "<<ENT>>", "single_word": false, "lstrip": false, "rstrip": false, "normalized": false, "special": false},
    {"id": 5, "content": "<<SEP>>", "single_word": false, "lstrip": false, "rstrip": false, "normalized": false, "special": false}
  ],
  "normalizer": {"type": "Lowercase"},
  "pre_tokenizer": {"type": "WhitespaceSplit"},
  "post_processor": {
    "type": "TemplateProcessing",
    "single": [
      {"SpecialToken": {"id": "[CLS]", "type_id": 0}},
      {"Sequence": {"id": "A", "type_id": 0}},
      {"SpecialToken": {"id": "[SEP]", "type_id": 0}}
    ],
    "pair": [
      {"SpecialToken": {"id": "[CLS]", "type_id": 0}},
      {"Sequence": {"id": "A", "type_id": 0}},
      {"SpecialToken": {"id": "[SEP]", "type_id": 0}},
      {"Sequence": {"id": "B", "type_id": 1}},
      {"SpecialToken": {"id": "[SEP]", "type_id": 1}}
    ],
    "special_tokens": {
      "[CLS]": {"id": "[CLS]", "ids": [1], "tokens": ["[CLS]"]},
      "[SEP]": {"id": "[SEP]", "ids": [2], "tokens": ["[SEP]"]}
    }
  },
  "decoder": null,
  "model": {
    "type": "WordLevel",
    "vocab": {
      "[PAD]": 0, "[CLS]": 1, "[SEP]": 2, "[UNK]": 3, "<<ENT>>": 4, "<<SEP>>": 5,
      "person": 6, "organization": 7, "location": 8, "event": 9, "object": 10,
      "dana": 11, "met": 12, "lee": 13, "at": 14, "acme": 15, "in": 16, "oslo": 17,
      "then": 18, ",": 19, "!": 20, "анна": 21, "казань": 22
    },
    "unk_token": "[UNK]"
  }
}"#;

/// Write a tiny GLiNER model with random weights and a word-level
/// tokenizer into `dir`, for tests and examples: it loads and tags like a
/// real model, but its scores mean nothing.
///
/// # Errors
///
/// A message when the directory or a file cannot be written.
pub fn write_tiny_model(dir: &Path) -> Result<(), String> {
    let written =
        |path: &Path, e: &dyn std::fmt::Display| format!("cannot write {}: {e}", path.display());
    std::fs::create_dir_all(dir).map_err(|e| written(dir, &e))?;
    let config: GlinerConfig = serde_json::from_str(TINY_CONFIG).map_err(|e| written(dir, &e))?;
    let encoder: EncoderConfig =
        serde_json::from_str(TINY_ENCODER).map_err(|e| written(dir, &e))?;
    let varmap = VarMap::new();
    let vb = VarBuilder::from_varmap(&varmap, DType::F32, &Device::Cpu);
    Network::load(&vb, &config, &encoder, true).map_err(|e| written(dir, &e))?;
    let weights = dir.join("model.safetensors");
    varmap.save(&weights).map_err(|e| written(&weights, &e))?;
    for (file, text) in [
        ("gliner_config.json", TINY_CONFIG),
        ("encoder_config.json", TINY_ENCODER),
        ("tokenizer.json", TINY_TOKENIZER),
    ] {
        let path = dir.join(file);
        std::fs::write(&path, text).map_err(|e| written(&path, &e))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::extract::tagger::words;

    /// A fresh directory under the repository's `target/`.
    fn scratch(name: &str) -> std::path::PathBuf {
        std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("target/ner-tests")
            .join(format!("{name}-{}", std::process::id()))
    }

    /// A fresh directory holding a tiny model, and the model loaded.
    fn tiny(name: &str) -> (std::path::PathBuf, GlinerTagger) {
        let dir = scratch(name);
        let _ = std::fs::remove_dir_all(&dir);
        write_tiny_model(&dir).unwrap();
        let tagger = GlinerTagger::load(&dir).unwrap();
        (dir, tagger)
    }

    fn types(xs: &[&str]) -> Vec<String> {
        xs.iter().map(|x| (*x).to_string()).collect()
    }

    #[test]
    fn a_model_directory_loads_and_is_named_after_it() {
        let (dir, tagger) = tiny("named");
        assert_eq!(
            tagger.model().as_deref(),
            dir.file_name().and_then(|n| n.to_str())
        );
    }

    #[test]
    fn a_missing_file_is_named() {
        let dir = scratch("empty");
        std::fs::create_dir_all(&dir).unwrap();
        let message = match GlinerTagger::load(&dir) {
            Err(e) => e,
            Ok(_) => panic!("an empty directory loaded"),
        };
        assert!(message.contains("gliner_config.json"), "{message}");
        assert!(message.contains(&dir.display().to_string()), "{message}");
    }

    #[test]
    fn without_an_encoder_config_both_places_are_named() {
        let (dir, _) = tiny("no-encoder");
        std::fs::remove_file(dir.join("encoder_config.json")).unwrap();
        let message = match GlinerTagger::load(&dir) {
            Err(e) => e,
            Ok(_) => panic!("loaded without an encoder config"),
        };
        assert!(message.contains("encoder_config.json"), "{message}");
        assert!(message.contains("encoder_config"), "{message}");
    }

    #[test]
    fn with_no_floor_every_span_of_every_type_is_scored() {
        let (_dir, tagger) = tiny("all");
        // Five words, spans of up to three words: 3 + 3 + 3 + 2 + 1.
        let passage = "dana met lee at acme";
        let spans = tagger
            .tag(passage, &types(&["PERSON", "ORGANIZATION"]), 0.0)
            .unwrap();
        assert_eq!(spans.len(), 12 * 2);
        let bounds = words(passage);
        for span in &spans {
            assert!(bounds.iter().any(|w| w.0 == span.offset), "{span:?}");
            let end = span.offset + span.length;
            assert!(bounds.iter().any(|w| w.0 + w.1 == end), "{span:?}");
            assert!((0.0..=1.0).contains(&span.score), "{span:?}");
            assert!(["PERSON", "ORGANIZATION"].contains(&span.entity_type.as_str()));
        }
    }

    #[test]
    fn the_floor_is_honoured() {
        let (_dir, tagger) = tiny("floor");
        let all = tagger
            .tag("dana met lee at acme", &types(&["PERSON"]), 0.0)
            .unwrap();
        let mut scores: Vec<f64> = all.iter().map(|s| s.score).collect();
        scores.sort_by(f64::total_cmp);
        let floor = scores[scores.len() / 2];
        let kept = tagger
            .tag("dana met lee at acme", &types(&["PERSON"]), floor)
            .unwrap();
        assert!(!kept.is_empty() && kept.len() < all.len());
        assert!(kept.iter().all(|s| s.score >= floor));
    }

    #[test]
    fn the_same_passage_gets_the_same_spans() {
        let (_dir, tagger) = tiny("same");
        let t = types(&["PERSON", "LOCATION"]);
        let a = tagger.tag("dana met lee in oslo", &t, 0.0).unwrap();
        let b = tagger.tag("dana met lee in oslo", &t, 0.0).unwrap();
        assert_eq!(a, b);
    }

    #[test]
    fn character_offsets_hold_for_cyrillic_and_punctuation() {
        let (_dir, tagger) = tiny("cyrillic");
        let passage = "Анна, dana! oslo";
        let spans = tagger.tag(passage, &types(&["PERSON"]), 0.0).unwrap();
        let chars: Vec<char> = passage.chars().collect();
        assert!(spans
            .iter()
            .any(|s| s.offset == 6 && chars[6..10].iter().collect::<String>() == "dana"));
        assert!(spans.iter().all(|s| s.offset + s.length <= chars.len()));
    }

    #[test]
    fn nothing_to_tag_gives_no_spans() {
        let (_dir, tagger) = tiny("nothing");
        assert!(tagger
            .tag("  \n ", &types(&["PERSON"]), 0.0)
            .unwrap()
            .is_empty());
        assert!(tagger.tag("dana met lee", &[], 0.0).unwrap().is_empty());
    }

    #[test]
    fn a_passage_longer_than_the_model_reads_is_tagged_in_windows() {
        let (_dir, tagger) = tiny("long");
        // The tiny model reads 8 words at a time.
        let passage = "dana met lee at acme in oslo then lee met dana in oslo";
        let n = words(passage).len();
        assert!(n > 8);
        let spans = tagger.tag(passage, &types(&["PERSON"]), 0.0).unwrap();
        let last_word = words(passage)[n - 1].0;
        assert!(spans.iter().any(|s| s.offset == last_word), "{spans:?}");
        // No span crosses a window: 8 words then 5, spans of up to 3.
        assert_eq!(n, 13);
        assert_eq!(spans.len(), (3 * 6 + 2 + 1) + (3 * 3 + 2 + 1));
    }
}
