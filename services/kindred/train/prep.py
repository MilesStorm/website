"""Inputs of the population scorer (07-engine-v2.md §4) from a world build's scratch volume.

Two parts, written under --out:

- `features/` — per work, as matrix files ([`kmatrix`]): `t.bin` (trait strengths in [0, 1]) with
  `traits.json` (id and layer per column), `e.bin` (text embedding), `craft.bin` (one column).
  `--dev` writes provisional ones from what exists before S2/S3: crowd tags (Goodreads shelves and
  Open Library subjects, organisational ones dropped) as traits, M2's bge-small embeddings as e,
  craft as the rater-debiased shrunk mean rating of the training readers. S2/S3 write the same
  three files; the trainer and the Rust scorer only read them.
- `hist.npz` — the training readers' histories (readers outside the benchmark's test and tuning
  roles), in reading order exactly as bench v2 orders them (read date, start date, shelving date;
  undated same-day bulk adds dropped), with each read's universe index, stars and whether it
  repeats an author or series read before it (Revision 1 §5: such loves are not targets).

`--before YYYY-MM-DD` keeps only reads dated before the time cut T0 (07-engine-v2.md §5), for the
features (craft) and the histories alike.
"""

import argparse
import json
import re
import time
from pathlib import Path

import duckdb
import numpy as np

import kmatrix

BULK_ADDS = 5
SEED = 2017
SHELF_TRAITS = 208
SUBJECT_TRAITS = 48
# Shrinkage of a work's tag shares toward the population share, in tag counts.
SHELF_PRIOR = 10.0
SUBJECT_PRIOR = 2.0
CRAFT_PRIOR = 10.0

# Tags that say how a reader organises books, not what a book is (the dev stand-in for S3's
# normalisation).
NOT_A_TRAIT = re.compile(
    r"^$|^\d+$|^[a-z]$|favou?r|read|own|kindle|ebook|epub|pdf|kobo|nook|ibook|audio|librar|buy|bought|"
    r"purchas|want|wish|dnf|finish|abandon|gaveup|giveaway|freebie|^free$|review|arcs?$|netgalley|"
    r"shelf|shelv|challenge|20\d\d|19\d\d$|mine|have|^get|toget|need|collection|misc|default|"
    r"scanned|digital|overdrive|scribd|maybe|interest|^next|notin|donot|dont|^meh$|random|unsorted|"
    r"^all|book$|books$|^new|hardcopy|hardcover|paperback|^paper$|^print$|available|^other$|"
    r"recommend|mustread|^my|^stories$|^novels?$|^fiction$|^general$|fictiongeneral|largetype|"
    r"newyorktimes|bestseller|popularworks|^english$|inenglish|fictioninenglish|^literature$|"
    r"^classic$|keep|^work$|^home$|^school$|forschool|schoolbooks|classroom|teaching|textbook|"
    r"^book$|^a$|^sf$|^bio$|^short$|^fun$|^interesting$|^love$|^american$|^america$|^usa$|^uk$|"
    r"unitedstates|translat|^roman$|biblioteca|^modern$|^amazon$|enteredtowin|toacquire|wikipedia"
)

# Appeal layer (07-engine-v2.md §1: structure, lead, satisfactions, tone, prose); every other
# tag is surface (genre, form, setting, audience, subject). Provisional until S3's vocabulary.
APPEAL = re.compile(
    r"humou?r|funny|comedy|dark|suspense|adventure|action|friendship|relationship|comingofage|"
    r"inspir|magic|supernatural|drama|alphamale|romanticsuspense|realistic|thrill|epic|"
    r"psycholog|heartwarm|emotional|sad|cute|creepy|scary|beautiful|lyrical|slowburn|"
    r"enemiestolovers|strongfemale|antihero|twist|clever|witty|feelgood|cozy|cosy|lighthearted|"
    r"angst|tearjerker|quirky|atmospheric|goodandevil|selfactualization|selfimprovement|"
    r"personaldevelopment|motivation|conductoflife"
)


def universe(con) -> np.ndarray:
    """The bench v2 universe (bench/v2/universe.rs): catalogue works with Goodreads ratings."""
    return con.sql(
        """SELECT c.work FROM catalogue c JOIN popularity p ON p.work = c.work
           JOIN ol_works w ON w.work = c.work WHERE c.gr_n > 0 ORDER BY c.work"""
    ).fetchnumpy()["work"].astype(np.uint64)


def traits(con, keys: np.ndarray, out: Path) -> None:
    t0 = time.time()
    shelves = con.sql(
        """SELECT regexp_replace(lower(ws.shelf), '[^a-z0-9]', '', 'g') AS tag, ws.work,
                  sum(ws.n)::DOUBLE AS n
           FROM work_shelves ws JOIN catalogue c USING (work) LEFT JOIN shelf_kind k USING (shelf)
           WHERE c.gr_n > 0 AND NOT coalesce(k.organisational, false)
           GROUP BY ALL"""
    ).fetchnumpy()
    subjects = con.sql(
        """SELECT DISTINCT regexp_replace(lower(x), '[^a-z0-9]', '', 'g') AS tag, work, 1.0 AS n
           FROM (SELECT work, unnest(subjects) AS x FROM catalogue WHERE gr_n > 0)"""
    ).fetchnumpy()
    cols, layers = [], []
    blocks = []
    for name, data, take, prior in [
        ("shelf", shelves, SHELF_TRAITS, SHELF_PRIOR),
        ("subject", subjects, SUBJECT_TRAITS, SUBJECT_PRIOR),
    ]:
        tag = np.asarray(data["tag"], dtype=object)
        work = data["work"].astype(np.uint64)
        n = data["n"].astype(np.float64)
        row = np.searchsorted(keys, work)
        ok = (row < len(keys)) & (keys[np.minimum(row, len(keys) - 1)] == work)
        tag, row, n = tag[ok], row[ok], n[ok]
        total = np.bincount(row, weights=n, minlength=len(keys))  # every non-organisational tag
        names, inv = np.unique(tag, return_inverse=True)
        df = np.bincount(inv, minlength=len(names))
        order = [i for i in np.argsort(-df, kind="stable") if not NOT_A_TRAIT.search(names[i])]
        chosen = order[:take]
        col_of = np.full(len(names), -1)
        col_of[chosen] = np.arange(len(chosen))
        c = col_of[inv]
        sel = c >= 0
        counts = np.zeros((len(keys), len(chosen)), dtype=np.float32)
        np.add.at(counts, (row[sel], c[sel]), n[sel])
        tagged = total > 0
        share = counts[tagged] / total[tagged, None]
        p = share.mean(axis=0)
        t = (counts + prior * p[None, :]) / (total[:, None] + prior)
        blocks.append(t.astype(np.float32))
        for i in chosen:
            cols.append(f"{name}:{names[i]}")
            layers.append("appeal" if APPEAL.search(names[i]) else "surface")
    t = np.concatenate(blocks, axis=1)
    kmatrix.write(out / "t.bin", keys, t)
    (out / "traits.json").write_text(
        json.dumps([{"id": c, "layer": l} for c, l in zip(cols, layers)], indent=0)
    )
    print(f"traits: {t.shape[1]} ({layers.count('appeal')} appeal) in {time.time() - t0:.0f}s")


def embeddings(model: Path, keys: np.ndarray, out: Path) -> None:
    ek, er = kmatrix.read(model / "embeddings.bin")
    keep = np.isin(ek, keys)
    kmatrix.write(out / "e.bin", ek[keep], er[keep])
    print(f"e: {int(keep.sum())} of {len(keys)} universe works, {er.shape[1]} dims")


READS = """
WITH r AS (
    SELECT r.user, r.work, r.rating, r.added,
           coalesce(r.read_at, r.started_at) AS dated,
           coalesce(r.read_at, r.started_at, r.added) AS t
    FROM ratings r
    WHERE r.source = 'goodreads' AND r.user NOT IN (SELECT user FROM bench_users)
),
counted AS (
    SELECT *, sum(CASE WHEN dated IS NULL THEN 1 ELSE 0 END)
                OVER (PARTITION BY user, CAST(added AS DATE)) AS undated_that_day
    FROM r
)
SELECT user, work, rating, t,
       row_number() OVER (PARTITION BY user
                          ORDER BY t NULLS LAST, md5(user || ':' || work || ':' || {seed}), work) AS pos
FROM counted
WHERE (dated IS NOT NULL OR undated_that_day < {bulk}) {cut}
"""


def histories(con, keys: np.ndarray, out: Path, features: Path, cut: str) -> None:
    t0 = time.time()
    con.sql(
        "CREATE TEMP TABLE reads AS "
        + READS.format(seed=SEED, bulk=BULK_ADDS, cut=cut)
    )
    # Craft: rater-debiased shrunk mean rating, from the training readers only.
    craft = con.sql(
        f"""WITH m AS (SELECT user, avg(rating) AS mu FROM reads GROUP BY user)
            SELECT work, sum(rating - mu) / (count(*) + {CRAFT_PRIOR}) AS craft
            FROM reads JOIN m USING (user) GROUP BY work ORDER BY work"""
    ).fetchnumpy()
    ck = craft["work"].astype(np.uint64)
    keep = np.isin(ck, keys)
    kmatrix.write(features / "craft.bin", ck[keep], craft["craft"][keep].astype(np.float32)[:, None])
    # Repeats: a read whose author (any listed) or series (name + first author, as the bench
    # keys it) appears in an earlier read of the same reader.
    con.sql(
        """CREATE TEMP TABLE work_keys AS
           SELECT w.work, list_transform(w.authors, lambda a: 'a' || a)
                  || CASE WHEN s.k IS NULL THEN [] ELSE ['s' || s.k] END AS ks
           FROM ol_works w
           LEFT JOIN (SELECT s.work, min(lower(trim(s.name)) || ':' || coalesce(o.authors[1], 0)) AS k
                      FROM work_series s JOIN ol_works o ON o.work = s.work GROUP BY s.work) s
             ON s.work = w.work
           WHERE w.work IN (SELECT DISTINCT work FROM reads)"""
    )
    h = con.sql(
        """WITH x AS (SELECT r.user, r.pos, unnest(k.ks) AS key
                      FROM reads r JOIN work_keys k USING (work)),
                f AS (SELECT user, key, min(pos) AS first FROM x GROUP BY ALL),
                rep AS (SELECT x.user, x.pos, bool_or(x.pos > f.first) AS repeat
                        FROM x JOIN f USING (user, key) GROUP BY ALL)
           SELECT r.user, r.work, r.rating, coalesce(rep.repeat, false) AS repeat,
                  epoch(r.t) / 86400.0 AS day
           FROM reads r LEFT JOIN rep USING (user, pos)
           ORDER BY r.user, r.pos"""
    ).fetchnumpy()
    user = h["user"].astype(np.int64)
    work = h["work"].astype(np.uint64)
    idx = np.searchsorted(keys, work)
    ok = (idx < len(keys)) & (keys[np.minimum(idx, len(keys) - 1)] == work)
    user, idx = user[ok], idx[ok].astype(np.int32)
    stars = h["rating"].astype(np.int8)[ok]
    repeat = np.asarray(h["repeat"], dtype=bool)[ok]
    day = np.nan_to_num(h["day"].astype(np.float64), nan=np.nan)[ok].astype(np.float32)
    starts = np.flatnonzero(np.r_[True, user[1:] != user[:-1]])
    offsets = np.r_[starts, len(user)].astype(np.int64)
    np.savez(out / "hist.npz", offsets=offsets, work=idx, stars=stars, repeat=repeat, day=day)
    print(
        f"histories: {len(starts)} readers, {len(idx)} reads ({int((~ok).sum())} outside the universe),"
        f" {repeat.mean():.3f} repeats, in {time.time() - t0:.0f}s"
    )


def main() -> None:
    ap = argparse.ArgumentParser()
    ap.add_argument("--scratch", type=Path, required=True)
    ap.add_argument("--out", type=Path, required=True)
    ap.add_argument("--dev", action="store_true", help="write provisional t and e (before S2/S3)")
    ap.add_argument("--features", type=Path, help="feature directory (default: OUT/features)")
    ap.add_argument("--before", help="time cut T0, YYYY-MM-DD")
    a = ap.parse_args()
    features = a.features or a.out / "features"
    features.mkdir(parents=True, exist_ok=True)
    con = duckdb.connect(
        str(a.scratch / "world.duckdb"),
        read_only=True,
        config={"threads": 20, "memory_limit": "22GB", "temp_directory": str(a.out / "tmp")},
    )
    keys = universe(con)
    np.save(a.out / "universe.npy", keys)
    if a.dev:
        traits(con, keys, features)
        embeddings(a.scratch / "model", keys, features)
    cut = f"AND t < DATE '{a.before}'" if a.before else ""
    histories(con, keys, a.out, features, cut)


if __name__ == "__main__":
    main()
