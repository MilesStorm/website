"""Writes the parity fixture of crates/taste/tests/population_parity.rs: trained parameters, seeded
synthetic books (no reader data) and anchors, and the scores of scorer.py in float64."""

import argparse
import json
from pathlib import Path

import numpy as np
import torch

from scorer import project, rho, score

BOOKS = 24
READERS = 12


def r6(x: np.ndarray) -> np.ndarray:
    """Rounded so the fixture holds exactly the numbers both sides compute with."""
    return np.array([float(f"{v:.6g}") for v in np.ravel(x)]).reshape(np.shape(x))


def main() -> None:
    ap = argparse.ArgumentParser()
    ap.add_argument("--params", type=Path, required=True)
    ap.add_argument("--out", type=Path, required=True)
    a = ap.parse_args()
    p = json.loads(a.params.read_text())
    p.pop("report", None)
    for k in ("d", "a"):
        p[k] = r6(np.array(p[k])).tolist()
    for k in ("beta", "gamma"):
        p[k] = float(r6(np.array([p[k]]))[0])
    p["v"] = r6(np.array(p["v"])).tolist()
    p["rho"] = {k: float(r6(np.array([v]))[0]) for k, v in p["rho"].items()}
    rng = np.random.default_rng(5)
    # Traits at the scale the trained d expects (each trait's share of k(i, i) about 1/T), so the
    # kernels are of the size real books give (float32 on the Rust side).
    d = np.maximum(np.array(p["d"]), 1e-12)
    t = r6(np.clip(np.abs(rng.normal(size=(BOOKS, p["t_dim"]))) / np.sqrt(p["t_dim"] * d), 0, 1))
    e = r6(rng.normal(0, 0.05, size=(BOOKS, p["e_dim"])).astype(np.float32))
    has_e = rng.random(BOOKS) < 0.7
    craft = r6(rng.normal(0, 0.3, size=BOOKS).astype(np.float32))

    dd = torch.tensor(p["d"], dtype=torch.float64)
    aa = torch.tensor(p["a"], dtype=torch.float64).reshape(p["e_dim"], p["rank"])
    et = torch.tensor(e, dtype=torch.float64) * torch.tensor(has_e, dtype=torch.float64)[:, None]
    z = project(torch.tensor(t, dtype=torch.float64), et, dd, aa)
    v = torch.tensor(p["v"], dtype=torch.float64)
    rp = p["rho"]
    readers = []
    for _ in range(READERS):
        n = int(rng.integers(1, p["context"] + 1))
        books = rng.integers(0, BOOKS, size=n)
        levels = rng.integers(0, 4, size=n)
        since = np.arange(n)[::-1].copy()
        w = v[torch.tensor(levels)] * rho(torch.tensor(since, dtype=torch.float64),
                                          rp["alpha"], rp["tau_fast"], rp["tau_slow"])
        k = z @ z[torch.tensor(books)].T  # [BOOKS, n]
        valid = torch.ones(1, n, dtype=torch.bool)
        s = score(k, w[None, :], valid, p["beta"], p["gamma"], torch.tensor(craft, dtype=torch.float64))
        readers.append({
            "anchors": [[int(b), int(lv), int(si)] for b, lv, si in zip(books, levels, since)],
            "scores": s.tolist(),
        })
    fixture = {
        "params": p,
        "books": [{"t": t[i].tolist(), "e": e[i].tolist() if has_e[i] else None, "craft": float(craft[i])}
                  for i in range(BOOKS)],
        "readers": readers,
    }
    a.out.write_text(json.dumps(fixture))
    print(f"{a.out}: {a.out.stat().st_size} bytes")


if __name__ == "__main__":
    main()
