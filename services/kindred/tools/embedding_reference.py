"""Writes fixtures/embedding-reference.json: the embedding model card's own implementation
(sentence-transformers, fp32 on the CPU, the model card's pooling) on a few texts in the
build's recipe (title, tags, blurb; embed.rs), cut to world.toml's [embed] dimensions and
normalised. `kindred-world
embed-check` compares the Rust embedder (ort, the image's fp16 ONNX export) with it.

    uv run --no-project --python 3.12 --index https://download.pytorch.org/whl/cpu \
        --with torch --with 'sentence-transformers>=5' python tools/embedding_reference.py
"""

import json
import pathlib
import tomllib

import torch

from sentence_transformers import SentenceTransformer

# The model and revision the Dockerfile pins.
MODEL = "BAAI/bge-small-en-v1.5"
REVISION = "5c38ec7c405ec4b44b94cc5a9bb96e735b38267a"
HERE = pathlib.Path(__file__).resolve().parent.parent
config = tomllib.loads((HERE / "world.toml").read_text())["embed"]
assert config["model_id"] == MODEL, config["model_id"]

TEXTS = [
    "Dune\nscience fiction, desert planets, classics\nA young duke's son, a desert planet and the spice that everyone wants.",
    "Pride and Prejudice\nromance, classics, england -- social life and customs\nElizabeth Bennet meets the proud Mr Darcy.",
    "A cosy mystery in a small Cornish village, solved by a retired baker and her cat.",
    "Une histoire d'amour à Paris, racontée par un vieux libraire.",
    "x",
    " ".join(["The long road north through the mountains, past rivers and ruined towers, went on."] * 60),
]

model = SentenceTransformer(MODEL, revision=REVISION, device="cpu", model_kwargs={"dtype": torch.float32})
model.max_seq_length = config["max_tokens"]
vectors = model.encode(TEXTS, normalize_embeddings=False, convert_to_numpy=True)
vectors = vectors[:, : config["dimensions"]]
vectors = vectors / ((vectors**2).sum(axis=1, keepdims=True) ** 0.5)
out = {
    "model": MODEL,
    "revision": REVISION,
    "max_seq_length": config["max_tokens"],
    "dimensions": config["dimensions"],
    "texts": TEXTS,
    "embeddings": [[round(float(x), 7) for x in v] for v in vectors],
}
(HERE / "fixtures" / "embedding-reference.json").write_text(json.dumps(out, indent=0, ensure_ascii=False) + "\n")
print("wrote", len(TEXTS), "reference embeddings")
