//! Stage embed (07-engine-v2.md §1, Revision 1 §7): the content embedding e(i) of every
//! catalogue work, from one uniform text — the title, the strongest tags and the start of the
//! blurb (stage evidence), never reviews or author names — through ONNX Runtime (`ort`), on the
//! GPU when there is one. The model is world.toml's [embed] (Qwen3-Embedding-0.6B, last-token
//! pooling, cut to its first dimensions). Embeddings are cached on the scratch volume by the
//! SHA-256 of the model id and the text, so a monthly run embeds only new or changed texts.
//! Writes `model/embeddings.bin`.
//!
//! The fixture world uses a stand-in instead of the model (no download, no GPU in CI): the
//! words of the text hashed into the same number of dimensions, so texts that share words are
//! still close.

use std::collections::HashMap;
use std::io::{BufReader, BufWriter, Read as _, Write as _};
use std::path::{Path, PathBuf};

use anyhow::{Context as _, bail};
use serde::Deserialize;
use sha2::{Digest as _, Sha256};

use crate::config::{Embed, Pooling};
use crate::matrix::Matrix;
use crate::stages::Run;

pub fn path(model: &Path) -> PathBuf {
    model.join("embeddings.bin")
}

/// The tokenizer inside `embed.model_dir` (the model file is `embed.model_file`).
pub const TOKENIZER_FILE: &str = "tokenizer.json";

pub fn run(run: &Run) -> anyhow::Result<()> {
    let config = &run.config.embed;
    let mut embedder = if run.fixture {
        Embedder::StandIn {
            dim: config.dimensions,
        }
    } else {
        Embedder::load(config)?
    };
    let texts = texts(run, config)?;
    let cache_dir = run
        .model
        .parent()
        .expect("model/ is in the scratch volume")
        .join("embed-cache");
    std::fs::create_dir_all(&cache_dir)?;
    let mut cache = Cache::open(
        &cache_dir.join(cache_name(&embedder.id())),
        config.dimensions,
    )?;

    let keyed: Vec<(u64, [u8; 32])> = texts
        .iter()
        .map(|(work, text)| (*work, text_hash(&embedder.id(), text)))
        .collect();
    let mut missing: Vec<usize> = (0..texts.len())
        .filter(|&i| !cache.has(&keyed[i].1))
        .collect();
    tracing::info!(
        works = texts.len(),
        cached = texts.len() - missing.len(),
        to_embed = missing.len(),
        "embedding texts"
    );
    // Similar lengths in one batch: less padding.
    missing.sort_by_key(|&i| texts[i].1.len());
    let started = std::time::Instant::now();
    let mut done = 0usize;
    for chunk in missing.chunks(config.batch.max(1)) {
        let batch: Vec<&str> = chunk.iter().map(|&i| texts[i].1.as_str()).collect();
        let vectors = embedder.embed(&batch, config)?;
        for (&i, v) in chunk.iter().zip(vectors.chunks(config.dimensions)) {
            cache.add(keyed[i].1, v)?;
        }
        done += chunk.len();
        if done % 50_000 < chunk.len() {
            let per_second = done as f64 / started.elapsed().as_secs_f64().max(1e-9);
            tracing::info!(done, of = missing.len(), per_second, "embedding progress");
        }
    }
    cache.flush()?;
    // Keep only this run's texts: the cache does not grow with every month's changes.
    cache.compact(keyed.iter().map(|k| k.1))?;

    let mut order: Vec<usize> = (0..texts.len()).collect();
    order.sort_by_key(|&i| keyed[i].0);
    let mut out = Matrix::new(config.dimensions);
    for i in order {
        out.push(keyed[i].0, cache.get(&keyed[i].1).expect("embedded above"));
    }
    out.write(&path(&run.model))
}

/// (work, text) for every catalogue work: title (and subtitle), tags, the blurb's start. The same
/// recipe for every work, whatever it has (Revision 1 §7); no author names (07 §1: no author
/// identity in φ).
fn texts(run: &Run, config: &Embed) -> anyhow::Result<Vec<(u64, String)>> {
    let mut statement = run.duck.conn().prepare(
        "SELECT work, title || coalesce(': ' || subtitle, ''), array_to_string(tags, ', '),
                left(blurb, ?)
         FROM evidence ORDER BY work",
    )?;
    let rows = statement.query_map(duckdb::params![config.max_description_chars as i64], |r| {
        let work = r.get::<_, i64>(0)? as u64;
        let parts: [Option<String>; 3] = [r.get(1)?, r.get(2)?, r.get(3)?];
        Ok((work, text_of(&parts)))
    })?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// Title, tags and blurb, one per line, empty ones left out.
pub fn text_of(parts: &[Option<String>]) -> String {
    parts
        .iter()
        .flatten()
        .map(|p| p.trim())
        .filter(|p| !p.is_empty())
        .collect::<Vec<_>>()
        .join("\n")
}

fn text_hash(model_id: &str, text: &str) -> [u8; 32] {
    let mut h = Sha256::new();
    h.update(model_id.as_bytes());
    h.update([0]);
    h.update(text.as_bytes());
    h.finalize().into()
}

fn cache_name(model_id: &str) -> String {
    let safe: String = model_id
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '.' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect();
    format!("{safe}.bin")
}

/// The embedding cache: records of (SHA-256, `dim` f32), appended.
struct Cache {
    path: PathBuf,
    dim: usize,
    index: HashMap<[u8; 32], usize>,
    data: Vec<f32>,
    pending: Vec<([u8; 32], usize)>,
}

impl Cache {
    fn open(path: &Path, dim: usize) -> anyhow::Result<Cache> {
        let mut cache = Cache {
            path: path.to_owned(),
            dim,
            index: HashMap::new(),
            data: Vec::new(),
            pending: Vec::new(),
        };
        let Ok(file) = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(path)
        else {
            return Ok(cache);
        };
        let record = 32 + 4 * dim;
        let len = file.metadata()?.len() as usize;
        // A run that died mid-write leaves a partial record: cut it off, so appends stay aligned.
        let whole = len / record;
        if whole * record != len {
            file.set_len((whole * record) as u64)?;
        }
        let mut input = BufReader::with_capacity(1 << 20, file);
        let mut buf = vec![0u8; record];
        let mut row = vec![0f32; dim];
        cache.data.reserve(whole * dim);
        for at in 0..whole {
            input.read_exact(&mut buf)?;
            let hash: [u8; 32] = buf[..32].try_into()?;
            bytemuck::cast_slice_mut::<f32, u8>(&mut row).copy_from_slice(&buf[32..]);
            cache.data.extend_from_slice(&row);
            cache.index.insert(hash, at);
        }
        Ok(cache)
    }

    fn has(&self, hash: &[u8; 32]) -> bool {
        self.index.contains_key(hash)
    }

    fn get(&self, hash: &[u8; 32]) -> Option<&[f32]> {
        self.index
            .get(hash)
            .map(|&i| &self.data[i * self.dim..(i + 1) * self.dim])
    }

    fn add(&mut self, hash: [u8; 32], row: &[f32]) -> anyhow::Result<()> {
        if self.has(&hash) {
            return Ok(());
        }
        let at = self.data.len() / self.dim;
        self.data.extend_from_slice(row);
        self.index.insert(hash, at);
        self.pending.push((hash, at));
        if self.pending.len() >= 10_000 {
            self.flush()?;
        }
        Ok(())
    }

    /// Rewrites the file with only `keep`'s records (written aside, then renamed).
    fn compact(&mut self, keep: impl Iterator<Item = [u8; 32]>) -> anyhow::Result<()> {
        self.flush()?;
        let part = self.path.with_extension("part");
        let mut out = BufWriter::new(std::fs::File::create(&part)?);
        let mut seen = std::collections::HashSet::new();
        for hash in keep {
            if seen.insert(hash)
                && let Some(row) = self.get(&hash)
            {
                out.write_all(&hash)?;
                out.write_all(bytemuck::cast_slice(row))?;
            }
        }
        out.into_inner()?.sync_all()?;
        std::fs::rename(&part, &self.path)?;
        Ok(())
    }

    /// Appends the new records; a crash loses at most what was not flushed yet.
    fn flush(&mut self) -> anyhow::Result<()> {
        if self.pending.is_empty() {
            return Ok(());
        }
        let file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)
            .with_context(|| self.path.display().to_string())?;
        let mut out = BufWriter::new(file);
        for (hash, at) in self.pending.drain(..) {
            out.write_all(&hash)?;
            out.write_all(bytemuck::cast_slice(
                &self.data[at * self.dim..(at + 1) * self.dim],
            ))?;
        }
        out.into_inner()?.sync_all()?;
        Ok(())
    }
}

/// The embedding model and its tokenizer.
pub struct Onnx {
    /// The model file's SHA-256, the token limit and the pooling: part of the cache key, so a
    /// new model revision or setting never reuses old embeddings.
    fingerprint: String,
    session: ort::session::Session,
    /// Only the hidden states are computed out of the session (a decoder export also returns
    /// its key/value cache, which would cost GPU memory per token).
    options: ort::session::RunOptions<ort::session::HasSelectedOutputs>,
    tokenizer: tokenizers::Tokenizer,
    /// The model takes `token_type_ids` too (BERT-style encoders).
    token_types: bool,
    /// The model takes `position_ids` (decoder exports).
    position_ids: bool,
    /// A decoder export's key/value cache inputs, given empty (no earlier tokens): name, element
    /// type, shape with the batch and the past length left to fill.
    past: Vec<(String, ort::value::TensorElementType, Vec<i64>)>,
    pooling: Pooling,
}

pub enum Embedder {
    Model(Box<Onnx>),
    StandIn { dim: usize },
}

/// The model's token-level output.
const HIDDEN: &str = "last_hidden_state";

impl Embedder {
    /// The model from `config.model_dir`, on the GPU when ONNX Runtime's CUDA provider loads,
    /// otherwise on the CPU (02-world-data.md, D12).
    pub fn load(config: &Embed) -> anyhow::Result<Embedder> {
        let model = config.model_dir.join(&config.model_file);
        let tokenizer = config.model_dir.join(TOKENIZER_FILE);
        if !model.exists() || !tokenizer.exists() {
            bail!(
                "the embedding model is not in {} (it is in the image; only the fixture world builds without it)",
                config.model_dir.display()
            );
        }
        let context = |what: &str, e: &dyn std::fmt::Display| anyhow::anyhow!("{what}: {e}");
        let cuda = ort::ep::CUDA::default()
            .with_arena_extend_strategy(ort::ep::ArenaExtendStrategy::SameAsRequested)
            .build();
        let session = ort::session::Session::builder()
            .map_err(|e| context("onnxruntime", &e))?
            .with_execution_providers([cuda])
            .map_err(|e| context("execution providers", &e))?
            .commit_from_file(&model)
            .map_err(|e| context("loading the embedding model", &e))?;
        let has = |name: &str| session.inputs().iter().any(|i| i.name() == name);
        let token_types = has("token_type_ids");
        let position_ids = has("position_ids");
        let mut past = Vec::new();
        for input in session.inputs() {
            if !input.name().starts_with("past_key_values") {
                continue;
            }
            let dtype = input.dtype();
            let (Some(ty), Some(shape)) = (dtype.tensor_type(), dtype.tensor_shape()) else {
                bail!("model input {} is not a tensor", input.name());
            };
            past.push((input.name().to_owned(), ty, shape.iter().copied().collect()));
        }
        let output = if session.outputs().iter().any(|o| o.name() == HIDDEN) {
            HIDDEN.to_owned()
        } else {
            session.outputs()[0].name().to_owned()
        };
        let options = ort::session::RunOptions::new()
            .map_err(|e| context("run options", &e))?
            .with_outputs(ort::session::OutputSelector::no_default().with(output));
        let (_, model_sha) = world::writer::hash_file(&model)?;
        let fingerprint = format!(
            "{}@{}:{}:{:?}:{}",
            config.model_id,
            &model_sha[..16],
            config.max_tokens,
            config.pooling,
            config.dimensions
        );
        let mut tokenizer = tokenizers::Tokenizer::from_file(&tokenizer)
            .map_err(|e| context("loading the tokenizer", &e))?;
        tokenizer
            .with_truncation(Some(tokenizers::TruncationParams {
                max_length: config.max_tokens,
                ..Default::default()
            }))
            .map_err(|e| context("tokenizer truncation", &e))?;
        tokenizer.with_padding(Some(tokenizers::PaddingParams::default()));
        tracing::info!(model = %config.model_id, "embedding model loaded");
        Ok(Embedder::Model(Box::new(Onnx {
            fingerprint,
            session,
            options,
            tokenizer,
            token_types,
            position_ids,
            past,
            pooling: config.pooling,
        })))
    }

    /// What the cache is keyed by: the model, or the stand-in.
    pub fn id(&self) -> String {
        match self {
            Embedder::Model(onnx) => onnx.fingerprint.clone(),
            Embedder::StandIn { dim } => format!("stand-in-{dim}"),
        }
    }

    /// `texts.len() * dimensions` numbers, each vector of unit length.
    pub fn embed(&mut self, texts: &[&str], config: &Embed) -> anyhow::Result<Vec<f32>> {
        let dim = config.dimensions;
        let mut out = match self {
            Embedder::StandIn { dim } => texts.iter().flat_map(|t| stand_in(t, *dim)).collect(),
            Embedder::Model(onnx) => onnx.forward(texts, config)?,
        };
        for v in out.chunks_mut(dim) {
            normalise(v);
        }
        Ok(out)
    }
}

impl Onnx {
    fn forward(&mut self, texts: &[&str], config: &Embed) -> anyhow::Result<Vec<f32>> {
        let dim = config.dimensions;
        let encodings = self
            .tokenizer
            .encode_batch(texts.to_vec(), true)
            .map_err(|e| anyhow::anyhow!("tokenizing: {e}"))?;
        // The batch is padded (on the right) to its longest text; split it so that no forward
        // pass has more than `batch_tokens` tokens.
        let len = encodings.first().map_or(1, |e| e.get_ids().len().max(1));
        let per_pass = (config.batch_tokens / len).max(1);
        let mut out = Vec::with_capacity(encodings.len() * dim);
        for encodings in encodings.chunks(per_pass) {
            let batch = encodings.len();
            let len = encodings.first().map_or(0, |e| e.get_ids().len());
            let column = |f: &dyn Fn(&tokenizers::Encoding) -> &[u32]| -> Vec<i64> {
                encodings
                    .iter()
                    .flat_map(|e| f(e).iter().map(|&v| i64::from(v)))
                    .collect()
            };
            let tensor = |values: Vec<i64>| -> anyhow::Result<ort::value::DynValue> {
                Ok(ort::value::Tensor::from_array(([batch, len], values))
                    .map_err(|e| anyhow::anyhow!("input tensor: {e}"))?
                    .into_dyn())
            };
            let mut inputs: Vec<(String, ort::value::DynValue)> = vec![
                ("input_ids".into(), tensor(column(&|e| e.get_ids()))?),
                (
                    "attention_mask".into(),
                    tensor(column(&|e| e.get_attention_mask()))?,
                ),
            ];
            if self.token_types {
                inputs.push((
                    "token_type_ids".into(),
                    tensor(column(&|e| e.get_type_ids()))?,
                ));
            }
            if self.position_ids {
                // Right padding: a text's real tokens are at 0..n, so positions are 0..len.
                let positions = (0..batch).flat_map(|_| 0..len as i64).collect();
                inputs.push(("position_ids".into(), tensor(positions)?));
            }
            for (name, ty, shape) in &self.past {
                // Batch first, every other unknown dimension (the past length) empty.
                let shape: Vec<i64> = shape
                    .iter()
                    .enumerate()
                    .map(|(i, &d)| match (i, d) {
                        (0, _) => batch as i64,
                        (_, d) if d < 0 => 0,
                        (_, d) => d,
                    })
                    .collect();
                let empty = ort::value::DynTensor::new(
                    &ort::memory::Allocator::default(),
                    *ty,
                    ort::value::Shape::new(shape),
                )
                .map_err(|e| anyhow::anyhow!("empty past input: {e}"))?;
                inputs.push((name.clone(), empty.into_dyn()));
            }
            let outputs = self
                .session
                .run_with_options(inputs, &self.options)
                .map_err(|e| anyhow::anyhow!("embedding forward pass: {e}"))?;
            let (shape, hidden) = outputs[0]
                .try_extract_tensor::<f32>()
                .map_err(|e| anyhow::anyhow!("embedding output: {e}"))?;
            if shape.len() != 3 || (shape[2] as usize) < dim || shape[0] as usize != batch {
                bail!("embedding output has shape {shape:?}");
            }
            let (seq, width) = (shape[1] as usize, shape[2] as usize);
            for (b, encoding) in encodings.iter().enumerate() {
                let token = match self.pooling {
                    Pooling::Cls => 0,
                    // The last real token (the tokenizer's end-of-text).
                    Pooling::LastToken => {
                        let real = encoding
                            .get_attention_mask()
                            .iter()
                            .filter(|&&m| m == 1)
                            .count();
                        real.max(1) - 1
                    }
                };
                let at = (b * seq + token) * width;
                // The first `dim` of the hidden state: the model's own width for an encoder,
                // the Matryoshka cut for a wider one.
                out.extend_from_slice(&hidden[at..at + dim]);
            }
        }
        Ok(out)
    }
}

/// Reference embeddings of a few texts from the model card's own implementation
/// (sentence-transformers: last-token pooling, cut to `dimensions`, normalised), at the revision
/// the image pins.
pub const REFERENCE: &str = include_str!("../../../fixtures/embedding-reference.json");
/// Largest difference allowed in any number. The reference is fp32 and the image's model fp16:
/// rounding alone moves single numbers of a unit vector by about 1e-3 (measured 1.1e-3 on the
/// reference texts), so each number may differ by 2e-3 and each whole vector must keep a
/// cosine of at least MIN_COSINE with its reference (a wrong pooling, tokenizer or input breaks
/// both by orders of magnitude).
pub const PARITY: f32 = 2e-3;
pub const MIN_COSINE: f32 = 0.9995;

#[derive(Deserialize)]
struct Reference {
    model: String,
    texts: Vec<String>,
    embeddings: Vec<Vec<f32>>,
}

/// The parity check: the model through `ort` and the Rust tokenizer must give the reference
/// embeddings. Returns the largest difference. The image runs it when it is built
/// (`kindred-world embed-check`), so a release can't ship an embedder that disagrees.
pub fn check(config: &Embed) -> anyhow::Result<f32> {
    let reference: Reference = serde_json::from_str(REFERENCE)?;
    anyhow::ensure!(
        reference.model == config.model_id,
        "the reference is for {}, the build uses {}",
        reference.model,
        config.model_id
    );
    let mut embedder = Embedder::load(config)?;
    let texts: Vec<&str> = reference.texts.iter().map(String::as_str).collect();
    let got = embedder.embed(&texts, config)?;
    let mut worst = 0f32;
    let mut cosine = 1f32;
    for (want, got) in reference
        .embeddings
        .iter()
        .zip(got.chunks(config.dimensions))
    {
        anyhow::ensure!(want.len() == got.len(), "reference dimensions differ");
        for (a, b) in want.iter().zip(got) {
            worst = worst.max((a - b).abs());
        }
        cosine = cosine.min(want.iter().zip(got).map(|(a, b)| a * b).sum());
    }
    tracing::info!(
        worst = f64::from(worst),
        cosine = f64::from(cosine),
        "embedding against the reference"
    );
    anyhow::ensure!(
        worst <= PARITY && cosine >= MIN_COSINE,
        "the embedding differs from the reference by {worst} (at most {PARITY}), cosine {cosine} (at least {MIN_COSINE})"
    );
    Ok(worst)
}

fn normalise(v: &mut [f32]) {
    let norm = v.iter().map(|x| x * x).sum::<f32>().sqrt();
    if norm > 0.0 {
        v.iter_mut().for_each(|x| *x /= norm);
    }
}

/// The fixture's embedding: each lower-cased word adds ±1 to a dimension chosen by its hash.
fn stand_in(text: &str, dim: usize) -> Vec<f32> {
    let mut v = vec![0f32; dim];
    for word in text
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| w.len() > 2)
    {
        let h = Sha256::digest(word.to_lowercase().as_bytes());
        let i = u64::from_le_bytes(h[..8].try_into().expect("8 bytes")) as usize % dim;
        v[i] += if h[8] & 1 == 0 { 1.0 } else { -1.0 };
    }
    if v.iter().all(|&x| x == 0.0) {
        v[0] = 1.0;
    }
    v
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stand_in_is_unit_and_word_based() {
        let config: crate::config::Config =
            crate::config::parse("world.toml", crate::config::WORLD_TOML).unwrap();
        let mut e = Embedder::StandIn {
            dim: config.embed.dimensions,
        };
        let v = e
            .embed(
                &["dragons and magic", "magic and dragons", "tax law"],
                &config.embed,
            )
            .unwrap();
        let d = config.embed.dimensions;
        let (a, b, c) = (&v[..d], &v[d..2 * d], &v[2 * d..]);
        let dot = |x: &[f32], y: &[f32]| x.iter().zip(y).map(|(p, q)| p * q).sum::<f32>();
        assert!((dot(a, a) - 1.0).abs() < 1e-5);
        assert!((dot(a, b) - 1.0).abs() < 1e-5, "same words, same vector");
        assert!(dot(a, c).abs() < 0.5);
    }

    #[test]
    fn cache_keeps_records_across_opens() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("c.bin");
        let mut c = Cache::open(&path, 3).unwrap();
        c.add([1; 32], &[1.0, 2.0, 3.0]).unwrap();
        c.flush().unwrap();
        // A partial record at the end is ignored.
        std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap()
            .write_all(&[7; 10])
            .unwrap();
        let mut c = Cache::open(&path, 3).unwrap();
        assert_eq!(c.get(&[1; 32]), Some(&[1.0, 2.0, 3.0][..]));
        assert!(!c.has(&[2; 32]));
        // Compaction keeps only the records still wanted.
        c.add([2; 32], &[4.0, 5.0, 6.0]).unwrap();
        c.compact([[2u8; 32]].into_iter()).unwrap();
        let c = Cache::open(&path, 3).unwrap();
        assert!(!c.has(&[1; 32]));
        assert_eq!(c.get(&[2; 32]), Some(&[4.0, 5.0, 6.0][..]));
    }

    #[test]
    fn the_reference_is_for_the_configured_model() {
        let config: crate::config::Config =
            crate::config::parse("world.toml", crate::config::WORLD_TOML).unwrap();
        let reference: Reference = serde_json::from_str(REFERENCE).unwrap();
        assert_eq!(reference.model, config.embed.model_id);
        assert_eq!(reference.texts.len(), reference.embeddings.len());
        for e in &reference.embeddings {
            assert_eq!(e.len(), config.embed.dimensions);
            let norm: f32 = e.iter().map(|x| x * x).sum::<f32>().sqrt();
            assert!((norm - 1.0).abs() < 1e-4);
        }
    }

    #[test]
    fn text_skips_empty_parts() {
        let t = text_of(&[
            Some("Dune".into()),
            None,
            Some(" ".into()),
            Some("Spice.".into()),
        ]);
        assert_eq!(t, "Dune\nSpice.");
    }
}
