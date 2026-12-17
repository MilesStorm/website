"""The world build's matrix file (crates/world-build/src/matrix.rs): `KMATRIX1`, row count and
width as little-endian u64, the keys (u64, strictly ascending), then the rows (f32, row-major).
Every per-work input of the population scorer (t, e, craft) is one of these, so the S2/S3 stages
can replace the dev inputs without code changes."""

from pathlib import Path

import numpy as np

MAGIC = b"KMATRIX1"


def read(path: Path) -> tuple[np.ndarray, np.ndarray]:
    with open(path, "rb") as f:
        if f.read(8) != MAGIC:
            raise ValueError(f"{path}: not a matrix file")
        n, dim = np.frombuffer(f.read(16), dtype="<u8")
        keys = np.frombuffer(f.read(8 * int(n)), dtype="<u8")
        rows = np.frombuffer(f.read(4 * int(n) * int(dim)), dtype="<f4").reshape(int(n), int(dim))
    return keys, rows


def write(path: Path, keys: np.ndarray, rows: np.ndarray) -> None:
    keys = np.ascontiguousarray(keys, dtype="<u8")
    rows = np.ascontiguousarray(rows, dtype="<f4")
    assert rows.ndim == 2 and rows.shape[0] == keys.shape[0]
    assert np.all(keys[1:] > keys[:-1]), "keys ascending"
    part = Path(path).with_suffix(".part")
    with open(part, "wb") as f:
        f.write(MAGIC)
        f.write(np.array([rows.shape[0], rows.shape[1]], dtype="<u8").tobytes())
        f.write(keys.tobytes())
        f.write(rows.tobytes())
    part.rename(path)


def align(keys: np.ndarray, rows: np.ndarray, universe: np.ndarray, fill: float = 0.0):
    """Rows for each universe key (`fill` where the matrix has none) and a has-row mask."""
    at = np.searchsorted(keys, universe)
    at = np.minimum(at, len(keys) - 1)
    has = keys[at] == universe
    out = np.full((len(universe), rows.shape[1]), fill, dtype=np.float32)
    out[has] = rows[at[has]]
    return out, has
