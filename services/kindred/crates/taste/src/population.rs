//! The population scorer of 07-engine-v2.md §2, with the shared weights the trainer fits on the
//! public readers (services/kindred/train, `params.json`):
//!
//! s(u, i) = Σ_j w_j a_ij k(i, j) + γ craft(i), k(i, j) = z(i)·z(j) with
//! z(i) = [√d ⊙ t(i) | Aᵀe(i)], a_ij = softmax_j(β k(i, j)), w_j = v(verdict_j) ρ(reads since j),
//! ρ(Δ) = α e^(−Δ/τ_fast) + (1 − α) e^(−Δ/τ_slow).
//!
//! The trainer's `scorer.py` is the same formula; `tests/population_parity.rs` holds the two to
//! 1e-4 on its exported fixture.

use serde::Deserialize;

use crate::Verdict;

/// ρ's parameters.
#[derive(Clone, Debug, Deserialize)]
pub struct Decay {
    pub alpha: f64,
    pub tau_fast: f64,
    pub tau_slow: f64,
}

impl Decay {
    pub fn at(&self, reads_since: f64) -> f64 {
        self.alpha * (-reads_since / self.tau_fast).exp()
            + (1.0 - self.alpha) * (-reads_since / self.tau_slow).exp()
    }
}

/// The ordinal map from s to verdict bands: P(level ≤ k) = σ(cuts[k] − scale·s).
#[derive(Clone, Debug, Deserialize)]
pub struct Ordinal {
    pub scale: f64,
    pub cuts: [f64; 3],
}

impl Ordinal {
    /// P(liked or loved).
    pub fn p_liked(&self, s: f64) -> f64 {
        1.0 - sigmoid(self.cuts[1] - self.scale * s)
    }
}

fn sigmoid(x: f64) -> f64 {
    1.0 / (1.0 + (-x).exp())
}

/// The trained shared weights (`params.json`, format 1).
#[derive(Clone, Debug, Deserialize)]
pub struct Params {
    pub format: u32,
    /// Trait ids, one per column of t.
    pub traits: Vec<String>,
    /// Each trait's layer (appeal, surface, content).
    pub layers: Vec<String>,
    pub t_dim: usize,
    pub e_dim: usize,
    pub rank: usize,
    /// Anchors used: the last `context` reads.
    pub context: usize,
    /// Per trait, ≥ 0.
    pub d: Vec<f64>,
    /// A, `e_dim × rank`, row-major.
    pub a: Vec<f64>,
    pub beta: f64,
    pub gamma: f64,
    /// Per verdict level (taste::Verdict::level): not for me, okay, liked, loved.
    pub v: [f64; 4],
    pub rho: Decay,
    pub ordinal: Ordinal,
}

impl Params {
    pub fn from_json(bytes: &[u8]) -> Result<Params, String> {
        let p: Params = serde_json::from_slice(bytes).map_err(|e| e.to_string())?;
        if p.format != 1
            || p.d.len() != p.t_dim
            || p.a.len() != p.e_dim * p.rank
            || p.traits.len() != p.t_dim
            || p.d.iter().any(|&d| d < 0.0)
        {
            return Err("population params: wrong format or shapes".into());
        }
        Ok(p)
    }

    /// Width of z.
    pub fn dim(&self) -> usize {
        self.t_dim + self.rank
    }

    /// z(i) = [√d ⊙ t | Aᵀe]; a work without an embedding has e = 0.
    pub fn project(&self, t: &[f32], e: Option<&[f32]>) -> Vec<f32> {
        assert_eq!(t.len(), self.t_dim, "trait width");
        let mut z = Vec::with_capacity(self.dim());
        z.extend(
            t.iter()
                .zip(&self.d)
                .map(|(&t, &d)| (f64::from(t) * d.sqrt()) as f32),
        );
        let mut dense = vec![0f64; self.rank];
        if let Some(e) = e {
            assert_eq!(e.len(), self.e_dim, "embedding width");
            for (row, &x) in self.a.chunks_exact(self.rank).zip(e) {
                for (acc, &w) in dense.iter_mut().zip(row) {
                    *acc += f64::from(x) * w;
                }
            }
        }
        z.extend(dense.into_iter().map(|x| x as f32));
        z
    }

    /// An anchor's weight w_j.
    pub fn weight(&self, verdict: Verdict, reads_since: usize) -> f32 {
        (self.v[verdict.level()] * self.rho.at(reads_since as f64)) as f32
    }
}

/// One anchor: its z and weight.
pub struct Anchor<'a> {
    pub z: &'a [f32],
    pub w: f32,
}

/// The anchors' verdicts as the trainer sees them: the reader's top star band so far (at least 4)
/// is loved, otherwise 4 liked, 3 okay, 1–2 not for me.
pub fn verdict(stars: u8, top_so_far: u8) -> Verdict {
    match stars {
        s if s == top_so_far && s >= 4 => Verdict::Loved,
        4 | 5 => Verdict::Liked,
        3 => Verdict::Okay,
        _ => Verdict::NotForMe,
    }
}

fn dot(a: &[f32], b: &[f32]) -> f32 {
    a.iter().zip(b).map(|(x, y)| x * y).sum()
}

/// s(u, i) for a candidate with projection `z` and `craft` (one pass: the attention softmax is
/// accumulated with a running maximum).
pub fn score(p: &Params, anchors: &[Anchor], z: &[f32], craft: f32) -> f32 {
    let beta = p.beta as f32;
    let (mut max, mut num, mut den) = (f32::NEG_INFINITY, 0f32, 0f32);
    for a in anchors {
        let k = dot(a.z, z);
        let x = beta * k;
        if x > max {
            let rescale = (max - x).exp();
            num *= rescale;
            den *= rescale;
            max = x;
        }
        let e = (x - max).exp();
        den += e;
        num += a.w * e * k;
    }
    let attended = if den > 0.0 { num / den } else { 0.0 };
    attended + p.gamma as f32 * craft
}
