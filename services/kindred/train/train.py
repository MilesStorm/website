"""Fits the population scorer's shared weights (07-engine-v2.md §4): d, A, β, v, ρ, γ, then the
ordinal map from s to verdict bands. Readers: the training readers of prep.py (outside the
benchmark's test and tuning roles); a hashed 2% of them are held out for validation and the
ordinal map.

Objective: each next loved book (the reader's top star band; loves sharing an author or series
with an earlier read are not targets, Revision 1 §5) against the batch's other targets, logits
corrected by log of each target's sampling frequency (Yi et al. 2019), plus the reader's own
non-loved reads as hard negatives. Anchors: the last L reads before the target.

Writes OUT/params.json (read by crates/taste/src/population.rs).
"""

import argparse
import json
import math
import time
from pathlib import Path

import numpy as np
import torch
import torch.nn.functional as F

import kmatrix
from scorer import LEVELS, project, rho, score

L = 50  # anchors: the bench reveals at most 50 reads
RANK = 32


def band_of(stars: torch.Tensor) -> torch.Tensor:
    """Star verdict level (bench/data.rs verdict): 1–2 not for me, 3 okay, 4 liked, 5 loved."""
    return (stars.long() - 2).clamp(min=0, max=3)


def anchor_level(stars: torch.Tensor, top_so_far: torch.Tensor) -> torch.Tensor:
    """Anchor verdict: the reader's top band so far (≥ 4) is loved, else by stars."""
    lvl = band_of(stars)
    loved = (stars == top_so_far) & (top_so_far >= 4)
    return torch.where(loved, torch.full_like(lvl, 3), lvl.clamp(max=2))


class Model(torch.nn.Module):
    def __init__(self, t_m2: torch.Tensor, e_dim: int):
        super().__init__()
        n_t = t_m2.shape[0]
        # d = softplus(θ) · scale: every trait starts with an equal share of the kernel.
        self.register_buffer("d_scale", 1.0 / (n_t * t_m2.clamp(min=1e-8)))
        self.theta_d = torch.nn.Parameter(torch.full((n_t,), math.log(math.e - 1)))
        self.a = torch.nn.Parameter(torch.randn(e_dim, RANK) / math.sqrt(e_dim * RANK))
        self.beta = torch.nn.Parameter(torch.tensor(0.0))
        self.gamma = torch.nn.Parameter(torch.tensor(0.0))
        self.v = torch.nn.Parameter(torch.tensor([-0.5, 0.0, 0.5, 1.0]))
        self.alpha_logit = torch.nn.Parameter(torch.tensor(0.0))
        self.log_tau = torch.nn.Parameter(torch.tensor([math.log(3.0), math.log(50.0)]))

    def d(self):
        return F.softplus(self.theta_d) * self.d_scale

    def rho_params(self):
        tau = self.log_tau.exp()
        return torch.sigmoid(self.alpha_logit), tau[0], tau[1]

    def weights(self, level, delta):
        alpha, tf, ts = self.rho_params()
        return self.v[level] * rho(delta.float(), alpha, tf, ts)


class Data:
    def __init__(self, run: Path, features: Path, dev: torch.device, val_share: float):
        h = np.load(run / "hist.npz")
        keys = np.load(run / "universe.npy")
        self.n_items = len(keys)
        tk, tr = kmatrix.read(features / "t.bin")
        t, has_t = kmatrix.align(tk, tr, keys)
        # A work without traits gets the population's mean traits.
        t[~has_t] = t[has_t].mean(axis=0)
        ek, er = kmatrix.read(features / "e.bin")
        e, has_e = kmatrix.align(ek, er, keys)
        ck, cr = kmatrix.read(features / "craft.bin")
        craft, _ = kmatrix.align(ck, cr, keys)
        self.trait_ids = json.loads((features / "traits.json").read_text())
        self.coverage = {"t": float(has_t.mean()), "e": float(has_e.mean())}
        self.t = torch.from_numpy(t).to(dev)
        self.e = torch.from_numpy(e).to(dev, torch.float16)
        self.craft = torch.from_numpy(craft[:, 0]).to(dev)
        self.t_m2 = (self.t**2).mean(0)

        offsets = h["offsets"]
        n_readers = len(offsets) - 1
        lens = np.diff(offsets)
        reader = np.repeat(np.arange(n_readers), lens)
        stars = h["stars"].astype(np.int64)
        top = np.maximum.reduceat(stars, offsets[:-1])
        # Top band so far: cumulative max within each reader.
        so_far = np.maximum.accumulate(stars + reader * 10) - reader * 10
        first = np.zeros(len(stars), bool)
        first[offsets[:-1]] = True
        target = (stars == top[reader]) & (top[reader] >= 4) & ~h["repeat"] & ~first
        rng = np.random.default_rng(2017)
        val_reader = rng.random(n_readers) < val_share
        self.val_readers = np.flatnonzero(val_reader)
        is_val = val_reader[reader]
        self.train_targets = torch.from_numpy(np.flatnonzero(target & ~is_val)).to(dev)
        self.val_targets = torch.from_numpy(np.flatnonzero(target & is_val)).to(dev)
        self.repeat_share = float((h["repeat"] & (stars == top[reader]) & ~first).sum()
                                  / max(1, ((stars == top[reader]) & ~first).sum()))
        self.offsets = torch.from_numpy(offsets).to(dev)
        self.reader = torch.from_numpy(reader.astype(np.int32)).to(dev)
        self.work = torch.from_numpy(h["work"].astype(np.int64)).to(dev)
        self.stars = torch.from_numpy(stars.astype(np.int8)).to(dev)
        self.so_far = torch.from_numpy(so_far.astype(np.int8)).to(dev)
        self.top = torch.from_numpy(top.astype(np.int8)).to(dev)
        counts = torch.bincount(self.work[self.train_targets], minlength=self.n_items).float()
        self.log_q = torch.log((counts + 1) / (counts.sum() + self.n_items))

    def context(self, g: torch.Tensor):
        """Anchors of targets at global positions g: the last L reads before each."""
        r = self.reader[g].long()
        start = torch.maximum(self.offsets[r], g - L)
        pos = g[:, None] - L + torch.arange(L, device=g.device)[None, :]
        valid = pos >= start[:, None]
        pos = pos.clamp(min=0)
        delta = (g[:, None] - 1 - pos).clamp(min=0)
        level = anchor_level(self.stars[pos], self.so_far[(g - 1)][:, None])
        return r, pos, valid, delta, level

    def hard_negatives(self, g, r, h: int, gen=None):
        lo, hi = self.offsets[r], self.offsets[r + 1]
        u = torch.rand(len(g), h, device=g.device, generator=gen)
        q = lo[:, None] + (u * (hi - lo)[:, None]).long()
        ok = (self.stars[q] < self.top[r][:, None]) & ((q >= g[:, None]) | (q < (g - L)[:, None]))
        ok &= self.work[q] != self.work[g][:, None]
        return q, ok


def batch_loss(m: Model, data: Data, g: torch.Tensor, hard: int, logq: float, gen=None):
    r, pos, valid, delta, level = data.context(g)
    d = m.d()
    a = m.a

    def z(items):
        return project(data.t[items], data.e[items].float(), d, a)

    w = m.weights(level, delta) * valid
    ctx = z(data.work[pos])  # [B, L, D]
    tgt_items = data.work[g]
    zt = z(tgt_items)  # [B, D]
    # In-batch: every target against every reader's anchors.
    k_in = torch.einsum("bld,cd->bcl", ctx, zt)  # [B, C, L]
    s_in = score(k_in, w[:, None, :], valid[:, None, :], m.beta, m.gamma, data.craft[tgt_items][None, :])
    s_in = s_in - logq * data.log_q[tgt_items][None, :]
    # A batch target the reader has among their anchors, or the same book as their own target,
    # is not a negative.
    eye = torch.eye(len(g), dtype=torch.bool, device=g.device)
    seen = (data.work[pos][:, None, :] == tgt_items[None, :, None]) & valid[:, None, :]
    clash = (seen.any(-1) | (tgt_items[:, None] == tgt_items[None, :])) & ~eye
    s_in = s_in.masked_fill(clash, float("-inf"))
    q, ok = data.hard_negatives(g, r, hard, gen)
    hk = torch.einsum("bld,bhd->bhl", ctx, z(data.work[q]))
    s_h = score(hk, w[:, None, :], valid[:, None, :], m.beta, m.gamma, data.craft[data.work[q]])
    s_h = s_h.masked_fill(~ok, float("-inf"))
    logits = torch.cat([s_in, s_h], dim=1)
    return F.cross_entropy(logits, torch.arange(len(g), device=g.device))


def ordinal_map(m: Model, data: Data, dev, seed=7):
    """Ordered logit P(band ≤ k | s) = σ(c_k − a s) fitted on the held-out readers' future
    ratings at n = 5, 20, 50 revealed (the next 20 reads each)."""
    rng = np.random.default_rng(seed)
    off = data.offsets.cpu().numpy()
    g_list, item_list = [], []
    for r in data.val_readers:
        lo, hi = off[r], off[r + 1]
        ns = [n for n in (5, 20, 50) if hi - lo > n]
        if not ns:
            continue
        n = ns[rng.integers(len(ns))]
        cut = lo + n
        for p in range(cut, min(hi, cut + 20)):
            g_list.append(cut)
            item_list.append(p)
    g = torch.tensor(g_list, device=dev)
    p = torch.tensor(item_list, device=dev)
    ss, bands = [], []
    with torch.no_grad():
        for i in range(0, len(g), 4096):
            gb, pb = g[i:i + 4096], p[i:i + 4096]
            _, pos, valid, delta, level = data.context(gb)
            d = m.d()
            ctx = project(data.t[data.work[pos]], data.e[data.work[pos]].float(), d, m.a)
            zi = project(data.t[data.work[pb]], data.e[data.work[pb]].float(), d, m.a)
            k = torch.einsum("bld,bd->bl", ctx, zi)[:, None, :]
            w = (m.weights(level, delta) * valid)[:, None, :]
            s = score(k, w, valid[:, None, :], m.beta, m.gamma, data.craft[data.work[pb]][:, None])[:, 0]
            again = ((data.work[pos] == data.work[pb][:, None]) & valid).any(-1)
            ss.append(s[~again])
            bands.append(band_of(data.stars[pb])[~again])
    s = torch.cat(ss).double()
    y = torch.cat(bands)
    mu, sd = s.mean(), s.std()
    x = torch.tensor([1.0, -1.0, 0.0, 1.0], dtype=torch.float64, device=dev, requires_grad=True)
    opt = torch.optim.LBFGS([x], max_iter=200, line_search_fn="strong_wolfe")
    z = (s - mu) / sd

    def nll_value():
        a = x[0]
        cuts = torch.cat([x[1:2], x[1:2] + torch.cumsum(F.softplus(x[2:]), 0)])
        cdf = torch.sigmoid(cuts[None, :] - a * z[:, None])
        cdf = torch.cat([torch.zeros_like(z)[:, None], cdf, torch.ones_like(z)[:, None]], 1)
        pr = (cdf[torch.arange(len(y)), y + 1] - cdf[torch.arange(len(y)), y]).clamp(min=1e-12)
        return -pr.log().mean()

    def nll():
        opt.zero_grad()
        loss = nll_value()
        loss.backward()
        return loss

    opt.step(nll)
    with torch.no_grad():
        a = x[0] / sd
        cuts = torch.cat([x[1:2], x[1:2] + torch.cumsum(F.softplus(x[2:]), 0)]) + a * mu
        bits = nll_value().item() / math.log(2)
    return {"scale": a.item(), "cuts": cuts.tolist(), "bits": bits, "n": len(y)}


def main() -> None:
    ap = argparse.ArgumentParser()
    ap.add_argument("--run", type=Path, required=True, help="prep.py output (hist.npz, universe.npy)")
    ap.add_argument("--features", type=Path, help="default RUN/features")
    ap.add_argument("--out", type=Path, required=True)
    ap.add_argument("--batch", type=int, default=1024)
    ap.add_argument("--hard", type=int, default=16, help="hard-negative draws per target")
    ap.add_argument("--steps", type=int, default=6000)
    ap.add_argument("--lr", type=float, default=3e-3)
    ap.add_argument("--logq", type=float, default=1.0, help="strength of the logQ correction")
    ap.add_argument("--no-dense", action="store_true", help="ablation: traits only")
    ap.add_argument("--fixed-beta", type=float, help="ablation: hold β (0 = linear)")
    a = ap.parse_args()
    torch.backends.cuda.matmul.fp32_precision = "tf32"
    dev = torch.device("cuda")
    t0 = time.time()
    data = Data(a.run, a.features or a.run / "features", dev, val_share=0.02)
    t_load = time.time() - t0
    print(f"loaded in {t_load:.0f}s: {len(data.train_targets)} train targets,"
          f" {len(data.val_targets)} val, coverage {data.coverage}, repeat loves {data.repeat_share:.3f}")
    torch.manual_seed(2017)
    m = Model(data.t_m2, data.e.shape[1]).to(dev)
    if a.no_dense:
        m.a.data.zero_()
        m.a.requires_grad_(False)
    if a.fixed_beta is not None:
        m.beta.data.fill_(a.fixed_beta)
        m.beta.requires_grad_(False)
    opt = torch.optim.Adam([p for p in m.parameters() if p.requires_grad], lr=a.lr)
    sched = torch.optim.lr_scheduler.OneCycleLR(opt, max_lr=a.lr, total_steps=a.steps, pct_start=0.05)
    gen = torch.Generator(device=dev).manual_seed(1)
    vgen = torch.Generator(device=dev).manual_seed(2)
    vsel = data.val_targets[torch.randperm(len(data.val_targets), device=dev, generator=vgen)[: 32 * a.batch]]

    def val_loss():
        g2 = torch.Generator(device=dev).manual_seed(3)
        with torch.no_grad():
            return float(np.mean([batch_loss(m, data, vsel[i:i + a.batch], a.hard, a.logq, g2).item()
                                  for i in range(0, len(vsel), a.batch)]))

    log = [{"step": 0, "val": val_loss()}]
    print(log[-1])
    t1 = time.time()
    n = len(data.train_targets)
    perm = torch.randperm(n, device=dev, generator=gen)
    at = 0
    for step in range(1, a.steps + 1):
        if at + a.batch > n:
            perm, at = torch.randperm(n, device=dev, generator=gen), 0
        g = data.train_targets[perm[at:at + a.batch]]
        at += a.batch
        loss = batch_loss(m, data, g, a.hard, a.logq, gen)
        opt.zero_grad(set_to_none=True)
        loss.backward()
        opt.step()
        sched.step()
        if step % 1000 == 0 or step == a.steps:
            log.append({"step": step, "train": loss.item(), "val": val_loss(),
                        "s": round(time.time() - t1)})
            print(log[-1], flush=True)
    t_train = time.time() - t1
    t2 = time.time()
    ordinal = ordinal_map(m, data, dev)
    t_ord = time.time() - t2
    with torch.no_grad():
        d = m.d()
        alpha, tf, ts = m.rho_params()
        contrib = (d * data.t_m2).cpu().numpy()
        dense = float(((data.e[:200000].float() @ m.a) ** 2).sum(-1).mean())
    layers = [x["layer"] for x in data.trait_ids]
    split = {
        layer: float(sum(c for c, l in zip(contrib, layers) if l == layer)) for layer in sorted(set(layers))
    }
    split["dense"] = dense
    top = np.argsort(-contrib)[:15]
    params = {
        "format": 1,
        "traits": [x["id"] for x in data.trait_ids],
        "layers": layers,
        "t_dim": int(data.t.shape[1]),
        "e_dim": int(data.e.shape[1]),
        "rank": RANK,
        "context": L,
        "d": d.cpu().tolist(),
        "a": m.a.detach().cpu().reshape(-1).tolist(),
        "beta": m.beta.item(),
        "gamma": m.gamma.item(),
        "v": m.v.detach().cpu().tolist(),
        "rho": {"alpha": alpha.item(), "tau_fast": tf.item(), "tau_slow": ts.item()},
        "ordinal": {"scale": ordinal["scale"], "cuts": ordinal["cuts"]},
        "report": {
            "kernel_mean_contribution": split,
            "top_traits": [[data.trait_ids[i]["id"], float(contrib[i])] for i in top],
            "rho_at": {str(x): float(rho(torch.tensor(float(x)), alpha, tf, ts)) for x in (0, 1, 5, 20, 49)},
            "ordinal_bits_val": ordinal["bits"],
            "ordinal_n": ordinal["n"],
            "coverage": data.coverage,
            "repeat_loves_masked": data.repeat_share,
            "train_targets": len(data.train_targets),
            "args": {k: (str(v) if isinstance(v, Path) else v) for k, v in vars(a).items()},
            "log": log,
            "wall_s": {"load": round(t_load), "train": round(t_train), "ordinal": round(t_ord)},
        },
    }
    a.out.mkdir(parents=True, exist_ok=True)
    (a.out / "params.json").write_text(json.dumps(params))
    rep = dict(params["report"])
    rep.pop("log")
    print(json.dumps({k: params[k] for k in ("beta", "gamma", "v", "rho", "ordinal")} | rep, indent=1))


if __name__ == "__main__":
    main()
