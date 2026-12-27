//! A [`TextEmbedder`] that runs a sentence-embedding model on CPU inside the
//! server (issue #901, feature `embeddings-local`).
//!
//! [`LocalEmbedder::load`] reads a BERT model from a directory holding
//! `config.json`, `tokenizer.json` and `model.safetensors`, plus the
//! sentence-transformers pooling file `1_Pooling/config.json` when there is
//! one (CLS or mean pooling; mean without it). Every vector is scaled to
//! length 1. Models such as `intfloat/multilingual-e5-small` (384
//! dimensions) or `cointegrated/rubert-tiny2` (312) fit. The server loads it
//! from `DREVO_EMBEDDINGS_LOCAL_DIR` at startup; nothing is downloaded.
//!
//! ```
//! use drevo::embeddings::local::{write_tiny_model, LocalEmbedder};
//! use drevo::embeddings::TextEmbedder;
//!
//! let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
//!     .join("target/embeddings-tests")
//!     .join(format!("doc-{}", std::process::id()));
//! write_tiny_model(&dir, "mean").unwrap();
//! let embedder = LocalEmbedder::load(&dir, None).unwrap();
//! let vector = embedder.embed_query("login timeout").unwrap();
//! assert_eq!(Some(vector.len()), embedder.dimension());
//! # std::fs::remove_dir_all(&dir).unwrap();
//! ```

use std::path::Path;
use std::sync::Mutex;

use candle_core::{DType, Device, Tensor, D};
use candle_nn::{VarBuilder, VarMap};
use candle_transformers::models::bert::{BertModel, Config};
use tokenizers::{PaddingParams, PaddingStrategy, Tokenizer, TruncationParams};

use super::{BackendChoice, EmbeddingsError, TextEmbedder};

/// How many texts go through the model at once.
const BATCH: usize = 32;

/// The most tokens a text is cut to, whatever the model could read.
const MAX_TOKENS: usize = 512;

/// How the token vectors of a text become one vector.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Pooling {
    /// The vector of the first token (`[CLS]`).
    Cls,
    /// The mean of the token vectors, padding left out.
    Mean,
}

/// A sentence-embedding model loaded from a directory.
pub struct LocalEmbedder {
    model: BertModel,
    tokenizer: Tokenizer,
    device: Device,
    pooling: Pooling,
    prefix: Option<String>,
    dimension: usize,
    name: String,
    /// One forward pass at a time: a pass already uses every core, so
    /// concurrent callers queue here instead of fighting for them.
    gate: Mutex<()>,
}

/// An [`EmbeddingsError`] about `path` in the model directory.
fn file_error(path: &Path, error: impl std::fmt::Display) -> EmbeddingsError {
    EmbeddingsError::Local(format!("cannot read {}: {error}", path.display()))
}

/// The pooling named by `1_Pooling/config.json`; mean without the file.
fn read_pooling(dir: &Path) -> Result<Pooling, EmbeddingsError> {
    let path = dir.join("1_Pooling").join("config.json");
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Pooling::Mean),
        Err(e) => return Err(file_error(&path, e)),
    };
    let config: serde_json::Value =
        serde_json::from_str(&text).map_err(|e| file_error(&path, e))?;
    let on = |key: &str| config.get(key).and_then(serde_json::Value::as_bool) == Some(true);
    if on("pooling_mode_cls_token") {
        Ok(Pooling::Cls)
    } else if on("pooling_mode_mean_tokens") {
        Ok(Pooling::Mean)
    } else {
        Err(file_error(
            &path,
            "only CLS and mean pooling are supported (pooling_mode_cls_token or \
             pooling_mode_mean_tokens)",
        ))
    }
}

impl LocalEmbedder {
    /// How many texts go through the model at once in
    /// [`embed_batch`](TextEmbedder::embed_batch): bounds the memory of one
    /// forward pass.
    #[must_use]
    pub const fn batch_size() -> usize {
        BATCH
    }

    /// Load the model in `dir`. `prefix`, when given, is put before every
    /// text (e5 models expect `"query: "`).
    ///
    /// # Errors
    ///
    /// [`EmbeddingsError::Local`] naming the file that is missing or cannot
    /// be read.
    pub fn load(dir: &Path, prefix: Option<&str>) -> Result<Self, EmbeddingsError> {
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
        tokenizer
            .with_truncation(Some(TruncationParams {
                max_length: config.max_position_embeddings.min(MAX_TOKENS),
                ..TruncationParams::default()
            }))
            .map_err(|e| file_error(&tokenizer_path, e))?;
        let pad_id = u32::try_from(config.pad_token_id).unwrap_or(0);
        let pad_token = tokenizer
            .id_to_token(pad_id)
            .unwrap_or_else(|| "[PAD]".to_string());
        tokenizer.with_padding(Some(PaddingParams {
            strategy: PaddingStrategy::BatchLongest,
            pad_id,
            pad_token,
            ..PaddingParams::default()
        }));

        let pooling = read_pooling(dir)?;

        let weights_path = dir.join("model.safetensors");
        let weights = candle_core::safetensors::load(&weights_path, &device)
            .map_err(|e| file_error(&weights_path, e))?;
        let vb = VarBuilder::from_tensors(weights, DType::F32, &device);
        let model = BertModel::load(vb, &config).map_err(|e| file_error(&weights_path, e))?;

        let name = dir.file_name().map_or_else(
            || dir.display().to_string(),
            |n| n.to_string_lossy().into_owned(),
        );
        Ok(Self {
            model,
            tokenizer,
            device,
            pooling,
            prefix: prefix.filter(|p| !p.is_empty()).map(str::to_string),
            dimension: config.hidden_size,
            name,
            gate: Mutex::new(()),
        })
    }

    /// The vectors of one batch of texts, each of length 1.
    fn embed_chunk(&self, texts: &[&str]) -> Result<Vec<Vec<f32>>, EmbeddingsError> {
        let failed = |e: &dyn std::fmt::Display| EmbeddingsError::Local(e.to_string());
        let inputs: Vec<String> = texts
            .iter()
            .map(|text| match &self.prefix {
                Some(prefix) => format!("{prefix}{text}"),
                None => (*text).to_string(),
            })
            .collect();
        let encodings = self
            .tokenizer
            .encode_batch(inputs, true)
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
        let pooled = (|| {
            let types = ids.zeros_like()?;
            let hidden = {
                let _turn = self.gate.lock().unwrap_or_else(|e| e.into_inner());
                self.model.forward(&ids, &types, Some(&mask))?
            };
            let pooled = match self.pooling {
                Pooling::Cls => hidden.narrow(1, 0, 1)?.squeeze(1)?,
                Pooling::Mean => {
                    let weights = mask.to_dtype(DType::F32)?.unsqueeze(2)?;
                    let sum = hidden.broadcast_mul(&weights)?.sum(1)?;
                    let count = weights.sum(1)?.clamp(1e-9f32, f32::MAX)?;
                    sum.broadcast_div(&count)?
                }
            };
            let norm = pooled
                .sqr()?
                .sum_keepdim(D::Minus1)?
                .sqrt()?
                .clamp(1e-12f32, f32::MAX)?;
            pooled.broadcast_div(&norm)?.to_vec2::<f32>()
        })()
        .map_err(|e: candle_core::Error| failed(&e))?;
        Ok(pooled)
    }
}

impl TextEmbedder for LocalEmbedder {
    fn embed_query(&self, text: &str) -> Result<Vec<f32>, EmbeddingsError> {
        self.embed_chunk(&[text])?
            .pop()
            .ok_or_else(|| EmbeddingsError::Local("the model returned no vector".into()))
    }

    fn embed_batch(&self, texts: &[&str]) -> Result<Vec<Vec<f32>>, EmbeddingsError> {
        let mut vectors = Vec::with_capacity(texts.len());
        for chunk in texts.chunks(BATCH) {
            vectors.extend(self.embed_chunk(chunk)?);
        }
        Ok(vectors)
    }

    fn backend(&self) -> &'static str {
        BackendChoice::Local.as_str()
    }

    fn dimension(&self) -> Option<usize> {
        Some(self.dimension)
    }

    fn model(&self) -> Option<String> {
        Some(self.name.clone())
    }
}

/// The `config.json` of the tiny model: one layer, 16 hidden units, 16
/// positions (so a long text is cut).
const TINY_CONFIG: &str = r#"{
  "architectures": ["BertModel"],
  "attention_probs_dropout_prob": 0.1,
  "hidden_act": "gelu",
  "hidden_dropout_prob": 0.1,
  "hidden_size": 16,
  "initializer_range": 0.02,
  "intermediate_size": 32,
  "layer_norm_eps": 1e-12,
  "max_position_embeddings": 16,
  "model_type": "bert",
  "num_attention_heads": 2,
  "num_hidden_layers": 1,
  "pad_token_id": 0,
  "position_embedding_type": "absolute",
  "type_vocab_size": 2,
  "vocab_size": 40
}"#;

/// The `tokenizer.json` of the tiny model: whole lower-cased words, laid out
/// as `[CLS] text [SEP]` like BERT's.
const TINY_TOKENIZER: &str = r#"{
  "version": "1.0",
  "truncation": null,
  "padding": null,
  "added_tokens": [],
  "normalizer": {"type": "Lowercase"},
  "pre_tokenizer": {"type": "Whitespace"},
  "post_processor": {
    "type": "BertProcessing",
    "sep": ["[SEP]", 3],
    "cls": ["[CLS]", 2]
  },
  "decoder": null,
  "model": {
    "type": "WordLevel",
    "vocab": {
      "[PAD]": 0, "[UNK]": 1, "[CLS]": 2, "[SEP]": 3,
      "login": 4, "timeout": 5, "session": 6, "cache": 7, "billing": 8,
      "proxy": 9, "deploy": 10, "after": 11, "the": 12, "of": 13,
      "times": 14, "out": 15, "invoice": 16, "export": 17, "is": 18,
      "empty": 19, "cleared": 20, "on": 21, "restart": 22, "query": 23,
      ":": 24, "thought": 25, "record": 26, "number": 27, "automatic": 28,
      "waiting": 29, "review": 30, "ticket": 31, "note": 32, "journal": 33,
      "chapter": 34, "storm": 35, "task": 36, "bug": 37, "server": 38,
      "error": 39
    },
    "unk_token": "[UNK]"
  }
}"#;

/// Write a tiny BERT model with random weights, a word-level tokenizer and a
/// pooling file (`pooling` is `"cls"` or `"mean"`) into `dir`, for tests and
/// examples: it loads and embeds like a real model, but its vectors mean
/// nothing.
///
/// # Errors
///
/// [`EmbeddingsError::Local`] when the directory or a file cannot be written.
pub fn write_tiny_model(dir: &Path, pooling: &str) -> Result<(), EmbeddingsError> {
    let written = |path: &Path, e: &dyn std::fmt::Display| {
        EmbeddingsError::Local(format!("cannot write {}: {e}", path.display()))
    };
    let pooling_dir = dir.join("1_Pooling");
    std::fs::create_dir_all(&pooling_dir).map_err(|e| written(&pooling_dir, &e))?;
    let config: Config = serde_json::from_str(TINY_CONFIG).map_err(|e| written(dir, &e))?;
    let varmap = VarMap::new();
    let vb = VarBuilder::from_varmap(&varmap, DType::F32, &Device::Cpu);
    BertModel::load(vb, &config).map_err(|e| written(dir, &e))?;
    let weights = dir.join("model.safetensors");
    varmap.save(&weights).map_err(|e| written(&weights, &e))?;
    let pooling_config = serde_json::json!({
        "word_embedding_dimension": config.hidden_size,
        "pooling_mode_cls_token": pooling == "cls",
        "pooling_mode_mean_tokens": pooling != "cls",
    })
    .to_string();
    for (path, text) in [
        (dir.join("config.json"), TINY_CONFIG),
        (dir.join("tokenizer.json"), TINY_TOKENIZER),
        (pooling_dir.join("config.json"), pooling_config.as_str()),
    ] {
        std::fs::write(&path, text).map_err(|e| written(&path, &e))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A fresh directory under the repository's `target/`.
    fn scratch(name: &str) -> std::path::PathBuf {
        std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("target/embeddings-tests")
            .join(format!("{name}-{}", std::process::id()))
    }

    fn tiny(name: &str, pooling: &str, prefix: Option<&str>) -> LocalEmbedder {
        let dir = scratch(name);
        let _ = std::fs::remove_dir_all(&dir);
        write_tiny_model(&dir, pooling).unwrap();
        LocalEmbedder::load(&dir, prefix).unwrap()
    }

    fn close(a: &[f32], b: &[f32]) -> bool {
        a.len() == b.len() && a.iter().zip(b).all(|(x, y)| (x - y).abs() <= 1e-4)
    }

    fn norm(v: &[f32]) -> f32 {
        v.iter().map(|x| x * x).sum::<f32>().sqrt()
    }

    #[test]
    fn the_model_reports_its_dimension_name_and_backend() {
        let embedder = tiny("info", "mean", None);
        assert_eq!(embedder.dimension(), Some(16));
        assert_eq!(embedder.backend(), "local");
        assert!(embedder.model().unwrap().starts_with("info-"));
    }

    #[test]
    fn a_vector_has_the_dimension_and_length_one() {
        let embedder = tiny("unit", "mean", None);
        let v = embedder
            .embed_query("login timeout after the deploy")
            .unwrap();
        assert_eq!(v.len(), 16);
        assert!((norm(&v) - 1.0).abs() < 1e-4, "{}", norm(&v));
    }

    #[test]
    fn the_same_text_gets_the_same_vector() {
        let embedder = tiny("same", "mean", None);
        assert_eq!(
            embedder.embed_query("session cache").unwrap(),
            embedder.embed_query("session cache").unwrap()
        );
    }

    #[test]
    fn a_batch_gives_each_text_its_own_vector() {
        let embedder = tiny("batch", "mean", None);
        let long = "login timeout after the deploy of the session cache proxy";
        let batch = embedder.embed_batch(&[long, "proxy", "billing"]).unwrap();
        assert_eq!(batch.len(), 3);
        assert!(close(&batch[1], &embedder.embed_query("proxy").unwrap()));
        assert!(close(&batch[0], &embedder.embed_query(long).unwrap()));
        assert_eq!(embedder.embed_batch(&[]).unwrap(), Vec::<Vec<f32>>::new());
    }

    #[test]
    fn the_pooling_file_decides_between_cls_and_mean() {
        let dir = scratch("pooling");
        let _ = std::fs::remove_dir_all(&dir);
        write_tiny_model(&dir, "cls").unwrap();
        let cls = LocalEmbedder::load(&dir, None).unwrap();
        std::fs::remove_dir_all(dir.join("1_Pooling")).unwrap();
        let mean = LocalEmbedder::load(&dir, None).unwrap();
        let text = "login timeout after the deploy";
        assert!(!close(
            &cls.embed_query(text).unwrap(),
            &mean.embed_query(text).unwrap()
        ));
    }

    #[test]
    fn the_prefix_goes_before_every_text() {
        let dir = scratch("prefix");
        let _ = std::fs::remove_dir_all(&dir);
        write_tiny_model(&dir, "mean").unwrap();
        let plain = LocalEmbedder::load(&dir, None).unwrap();
        let prefixed = LocalEmbedder::load(&dir, Some("query: ")).unwrap();
        assert!(close(
            &prefixed.embed_query("login").unwrap(),
            &plain.embed_query("query: login").unwrap()
        ));
    }

    #[test]
    fn a_text_longer_than_the_model_reads_is_cut() {
        let embedder = tiny("long", "mean", None);
        let v = embedder.embed_query(&"login ".repeat(500)).unwrap();
        assert_eq!(v.len(), 16);
    }

    #[test]
    fn a_missing_file_is_named() {
        let dir = scratch("empty");
        std::fs::create_dir_all(&dir).unwrap();
        let message = match LocalEmbedder::load(&dir, None) {
            Err(e) => e.to_string(),
            Ok(_) => panic!("an empty directory loaded"),
        };
        assert!(message.contains("config.json"), "{message}");
    }
}
