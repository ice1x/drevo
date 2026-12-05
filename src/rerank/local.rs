//! A [`Reranker`] that runs a cross-encoder on CPU inside the server (issue
//! #900, feature `rerank-local`).
//!
//! A cross-encoder reads the question and a candidate's text together and
//! answers one relevance number. [`CrossEncoder::load`] reads an XLM-RoBERTa
//! sequence-classification model from a directory holding `config.json`,
//! `tokenizer.json` and `model.safetensors`, such as
//! `cross-encoder/mmarco-mMiniLMv2-L12-H384-v1` (multilingual). The server
//! loads it from `DREVO_RERANK_MODEL_DIR` at startup; nothing is downloaded.
//!
//! ```
//! use drevo::rerank::local::{write_tiny_model, CrossEncoder};
//! use drevo::rerank::Reranker;
//!
//! let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
//!     .join("target/rerank-tests")
//!     .join(format!("doc-{}", std::process::id()));
//! write_tiny_model(&dir).unwrap();
//! let encoder = CrossEncoder::load(&dir).unwrap();
//! let scores = encoder.rerank("login timeout", &["session cache", "billing"]).unwrap();
//! assert_eq!(scores.len(), 2);
//! # std::fs::remove_dir_all(&dir).unwrap();
//! ```

use std::path::Path;

use candle_core::{DType, Device, Tensor};
use candle_nn::{VarBuilder, VarMap};
use candle_transformers::models::xlm_roberta::{Config, XLMRobertaForSequenceClassification};
use tokenizers::{
    EncodeInput, PaddingParams, PaddingStrategy, Tokenizer, TruncationParams, TruncationStrategy,
};

use super::{RerankError, Reranker};

/// How many (question, text) pairs go through the model at once: bounds
/// the memory of one forward pass.
const BATCH: usize = 16;

/// The most tokens a pair is cut to, whatever the model could read.
const MAX_TOKENS: usize = 512;

/// A cross-encoder reranker loaded from a model directory.
pub struct CrossEncoder {
    model: XLMRobertaForSequenceClassification,
    tokenizer: Tokenizer,
    device: Device,
    name: String,
}

/// A [`RerankError`] about `file` in the model directory.
fn file_error(path: &Path, error: impl std::fmt::Display) -> RerankError {
    RerankError(format!("cannot read {}: {error}", path.display()))
}

impl CrossEncoder {
    /// Load the model in `dir`: `config.json`, `tokenizer.json` and
    /// `model.safetensors` of an XLM-RoBERTa sequence classifier with one
    /// output.
    ///
    /// # Errors
    ///
    /// A [`RerankError`] naming the file that is missing or cannot be read.
    pub fn load(dir: &Path) -> Result<Self, RerankError> {
        let device = Device::Cpu;
        let config_path = dir.join("config.json");
        let config: Config = std::fs::read_to_string(&config_path)
            .map_err(|e| file_error(&config_path, e))
            .and_then(|text| {
                serde_json::from_str(&text).map_err(|e| file_error(&config_path, e))
            })?;

        let tokenizer_path = dir.join("tokenizer.json");
        let mut tokenizer =
            Tokenizer::from_file(&tokenizer_path).map_err(|e| file_error(&tokenizer_path, e))?;
        // RoBERTa positions start after the padding id, so a pair may hold
        // `max_position_embeddings - pad_token_id - 1` tokens.
        let pad_id = config.pad_token_id;
        let max_length = config
            .max_position_embeddings
            .saturating_sub(pad_id as usize + 1)
            .min(MAX_TOKENS);
        tokenizer
            .with_truncation(Some(TruncationParams {
                max_length,
                strategy: TruncationStrategy::LongestFirst,
                ..TruncationParams::default()
            }))
            .map_err(|e| file_error(&tokenizer_path, e))?;
        let pad_token = tokenizer
            .id_to_token(pad_id)
            .unwrap_or_else(|| "<pad>".to_string());
        tokenizer.with_padding(Some(PaddingParams {
            strategy: PaddingStrategy::BatchLongest,
            pad_id,
            pad_token,
            ..PaddingParams::default()
        }));

        let weights_path = dir.join("model.safetensors");
        let weights = candle_core::safetensors::load(&weights_path, &device)
            .map_err(|e| file_error(&weights_path, e))?;
        let vb = VarBuilder::from_tensors(weights, DType::F32, &device);
        let model = XLMRobertaForSequenceClassification::new(1, &config, vb)
            .map_err(|e| file_error(&weights_path, e))?;

        let name = dir.file_name().map_or_else(
            || dir.display().to_string(),
            |n| n.to_string_lossy().into_owned(),
        );
        Ok(Self {
            model,
            tokenizer,
            device,
            name,
        })
    }

    /// The scores of one batch of texts.
    fn score_batch(&self, query: &str, texts: &[&str]) -> Result<Vec<f32>, RerankError> {
        let failed = |e: &dyn std::fmt::Display| RerankError(e.to_string());
        let pairs: Vec<EncodeInput> = texts.iter().map(|text| (query, *text).into()).collect();
        let encodings = self
            .tokenizer
            .encode_batch(pairs, true)
            .map_err(|e| failed(&e))?;
        let width = encodings.first().map_or(0, tokenizers::Encoding::len);
        let mut ids = Vec::with_capacity(texts.len() * width);
        let mut mask = Vec::with_capacity(texts.len() * width);
        for encoding in &encodings {
            ids.extend_from_slice(encoding.get_ids());
            mask.extend_from_slice(encoding.get_attention_mask());
        }
        let shape = (encodings.len(), width);
        let ids = Tensor::from_vec(ids, shape, &self.device).map_err(|e| failed(&e))?;
        let mask = Tensor::from_vec(mask, shape, &self.device).map_err(|e| failed(&e))?;
        let types = ids.zeros_like().map_err(|e| failed(&e))?;
        self.model
            .forward(&ids, &mask, &types)
            .and_then(|logits| logits.squeeze(1)?.to_dtype(DType::F32)?.to_vec1::<f32>())
            .map_err(|e| failed(&e))
    }
}

impl Reranker for CrossEncoder {
    fn rerank(&self, query: &str, texts: &[&str]) -> Result<Vec<f32>, RerankError> {
        let mut scores = Vec::with_capacity(texts.len());
        for batch in texts.chunks(BATCH) {
            scores.extend(self.score_batch(query, batch)?);
        }
        Ok(scores)
    }

    fn model(&self) -> Option<String> {
        Some(self.name.clone())
    }
}

/// The `config.json` of the tiny model: one layer, 16 hidden units.
const TINY_CONFIG: &str = r#"{
  "architectures": ["XLMRobertaForSequenceClassification"],
  "attention_probs_dropout_prob": 0.1,
  "hidden_act": "gelu",
  "hidden_dropout_prob": 0.1,
  "hidden_size": 16,
  "intermediate_size": 32,
  "layer_norm_eps": 1e-05,
  "max_position_embeddings": 34,
  "model_type": "xlm-roberta",
  "num_attention_heads": 2,
  "num_hidden_layers": 1,
  "pad_token_id": 1,
  "position_embedding_type": "absolute",
  "type_vocab_size": 1,
  "vocab_size": 16
}"#;

/// The `tokenizer.json` of the tiny model: whole lower-cased words, a pair
/// laid out as `<s> A </s></s> B </s>` like RoBERTa's.
const TINY_TOKENIZER: &str = r#"{
  "version": "1.0",
  "truncation": null,
  "padding": null,
  "added_tokens": [],
  "normalizer": {"type": "Lowercase"},
  "pre_tokenizer": {"type": "Whitespace"},
  "post_processor": {
    "type": "RobertaProcessing",
    "sep": ["</s>", 2],
    "cls": ["<s>", 0],
    "trim_offsets": true,
    "add_prefix_space": false
  },
  "decoder": null,
  "model": {
    "type": "WordLevel",
    "vocab": {
      "<s>": 0, "<pad>": 1, "</s>": 2, "<unk>": 3,
      "login": 4, "timeout": 5, "session": 6, "cache": 7, "billing": 8,
      "proxy": 9, "deploy": 10, "lighthouse": 11, "storm": 12, "ticket": 13,
      "the": 14, "harvest": 15
    },
    "unk_token": "<unk>"
  }
}"#;

/// Write a tiny cross-encoder with random weights and a word-level
/// tokenizer into `dir`, for tests and examples: it loads and scores like a
/// real model, but its scores mean nothing.
///
/// # Errors
///
/// A [`RerankError`] when the directory or a file cannot be written.
pub fn write_tiny_model(dir: &Path) -> Result<(), RerankError> {
    let written = |path: &Path, e: &dyn std::fmt::Display| {
        RerankError(format!("cannot write {}: {e}", path.display()))
    };
    std::fs::create_dir_all(dir).map_err(|e| written(dir, &e))?;
    let config: Config = serde_json::from_str(TINY_CONFIG).map_err(|e| written(dir, &e))?;
    let varmap = VarMap::new();
    let vb = VarBuilder::from_varmap(&varmap, DType::F32, &Device::Cpu);
    XLMRobertaForSequenceClassification::new(1, &config, vb).map_err(|e| written(dir, &e))?;
    let weights = dir.join("model.safetensors");
    varmap.save(&weights).map_err(|e| written(&weights, &e))?;
    for (file, text) in [
        ("config.json", TINY_CONFIG),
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

    /// Equal up to float rounding.
    fn close(a: f32, b: f32) -> bool {
        (a - b).abs() <= 1e-4 * a.abs().max(1.0)
    }

    /// A fresh directory under the repository's `target/`.
    fn scratch(name: &str) -> std::path::PathBuf {
        std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("target/rerank-tests")
            .join(format!("{name}-{}", std::process::id()))
    }

    /// A fresh directory holding a tiny model, and the model loaded.
    fn tiny(name: &str) -> (std::path::PathBuf, CrossEncoder) {
        let dir = scratch(name);
        let _ = std::fs::remove_dir_all(&dir);
        write_tiny_model(&dir).unwrap();
        let encoder = CrossEncoder::load(&dir).unwrap();
        (dir, encoder)
    }

    #[test]
    fn a_model_directory_loads_and_is_named_after_it() {
        let (dir, encoder) = tiny("named");
        assert_eq!(
            encoder.model().as_deref(),
            dir.file_name().and_then(|n| n.to_str())
        );
    }

    #[test]
    fn a_missing_file_is_named() {
        let dir = scratch("empty");
        std::fs::create_dir_all(&dir).unwrap();
        let message = match CrossEncoder::load(&dir) {
            Err(e) => e.to_string(),
            Ok(_) => panic!("an empty directory loaded"),
        };
        assert!(message.contains("config.json"), "{message}");
        assert!(message.contains(&dir.display().to_string()), "{message}");
    }

    #[test]
    fn one_finite_score_per_text() {
        let (_dir, encoder) = tiny("count");
        assert_eq!(encoder.rerank("login", &[]).unwrap(), Vec::<f32>::new());
        let scores = encoder
            .rerank(
                "login timeout",
                &["session cache", "billing page slow", "proxy"],
            )
            .unwrap();
        assert_eq!(scores.len(), 3);
        assert!(scores.iter().all(|s| s.is_finite()), "{scores:?}");
    }

    #[test]
    fn the_same_text_gets_the_same_score() {
        let (_dir, encoder) = tiny("same");
        let a = encoder.rerank("login timeout", &["session cache"]).unwrap();
        let b = encoder.rerank("login timeout", &["session cache"]).unwrap();
        assert_eq!(a, b);
    }

    #[test]
    fn a_score_does_not_depend_on_the_other_texts_of_the_batch() {
        let (_dir, encoder) = tiny("batch");
        let alone = encoder.rerank("login timeout", &["proxy"]).unwrap()[0];
        let long = "session cache eviction after the deploy of the login service";
        let together = encoder.rerank("login timeout", &[long, "proxy"]).unwrap()[1];
        assert!(close(alone, together), "{alone} vs {together}");
    }

    #[test]
    fn more_texts_than_one_batch_are_all_scored_alike() {
        let (_dir, encoder) = tiny("chunks");
        let texts: Vec<String> = (0..40).map(|i| format!("ticket {i} login")).collect();
        let refs: Vec<&str> = texts.iter().map(String::as_str).collect();
        let all = encoder.rerank("login", &refs).unwrap();
        assert_eq!(all.len(), 40);
        let last = encoder.rerank("login", &refs[39..]).unwrap()[0];
        assert!(close(all[39], last), "{} vs {last}", all[39]);
    }

    #[test]
    fn a_text_longer_than_the_model_reads_is_cut() {
        let (_dir, encoder) = tiny("long");
        let long = "login timeout ".repeat(500);
        let scores = encoder.rerank("login", &[long.as_str()]).unwrap();
        assert!(scores[0].is_finite());
    }
}
