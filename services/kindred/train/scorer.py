"""The population scorer of 07-engine-v2.md §2, the one formula the trainer optimises, the parity
fixture evaluates and the Rust scorer (crates/taste/src/population.rs) mirrors:

    s(u, i) = Σ_j w_j a_ij k(i, j) + γ craft(i)
    k(i, j) = Σ_k d_k t_k(i) t_k(j) + (Aᵀe(i))·(Aᵀe(j)),  d ≥ 0
    a_ij    = softmax_j(β k(i, j))            (over the reader's anchors)
    w_j     = v(verdict_j) ρ(reads since j)
    ρ(Δ)    = α exp(−Δ/τ_fast) + (1 − α) exp(−Δ/τ_slow)

With z(i) = [√d ⊙ t(i) | Aᵀe(i)], k(i, j) = z(i)·z(j).
"""

import torch

# Verdict levels, as taste::Verdict::level: not for me, okay, liked, loved.
LEVELS = 4


def project(t: torch.Tensor, e: torch.Tensor, d: torch.Tensor, a: torch.Tensor) -> torch.Tensor:
    return torch.cat([t * d.sqrt(), e @ a], dim=-1)


def rho(delta: torch.Tensor, alpha, tau_fast, tau_slow) -> torch.Tensor:
    return alpha * torch.exp(-delta / tau_fast) + (1 - alpha) * torch.exp(-delta / tau_slow)


def score(
    k: torch.Tensor, w: torch.Tensor, valid: torch.Tensor, beta, gamma, craft: torch.Tensor
) -> torch.Tensor:
    """k: [..., C, L] kernels of C candidates against L anchors; w, valid: [..., 1, L] or
    broadcastable; craft: [..., C]."""
    logits = (beta * k).masked_fill(~valid, float("-inf"))
    att = torch.softmax(logits, dim=-1)
    return (w * att * k).masked_fill(~valid, 0.0).sum(-1) + gamma * craft
