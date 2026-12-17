//! The curated suite (07-engine-v2.md §5): hand-checked "loved these → should find that" cases
//! across many kinds of reading, kept in `curated.toml`. A case is admitted only when co-love
//! lift in the data backs it: readers outside the benchmark who loved the first anchor loved the
//! expected book far more often than readers at large. Each build reports, per method, where the
//! expected books rank for a reader who loved only the anchors.

use std::collections::HashSet;
use std::path::Path;

use serde::{Deserialize, Serialize};
use world::WorkKey;

use super::{Bench, Revealed, Stat, fits, scorer};
use crate::trace::Duck;

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Case {
    pub id: String,
    /// The kind of reading, e.g. "romance", "non-fiction/history".
    pub kind: String,
    /// The books the reader loved, oldest first.
    pub loved: Vec<WorkKey>,
    /// Books that should rank within `top`.
    pub expect: Vec<WorkKey>,
    pub top: usize,
    /// Why a reader of the anchors would love the expected books.
    pub why: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct File {
    case: Vec<Case>,
}

pub fn read(path: &Path) -> anyhow::Result<Vec<Case>> {
    let text = std::fs::read_to_string(path)?;
    Ok(toml::from_str::<File>(&text)?.case)
}

/// Co-love among readers outside the benchmark: lift = P(loved b | loved a) / P(loved b), and
/// the number of readers who loved both.
pub fn lift(duck: &Duck, a: u64, b: u64) -> anyhow::Result<(f64, u64)> {
    let (na, nb, nab, all): (i64, i64, i64, i64) = duck.conn().query_row(
        "WITH pool AS (SELECT user, work, rating FROM ratings
                       WHERE user NOT IN (SELECT user FROM bench_users)),
              la AS (SELECT DISTINCT user FROM pool WHERE work = ? AND rating = 5),
              lb AS (SELECT DISTINCT user FROM pool WHERE work = ? AND rating = 5)
         SELECT (SELECT count(*) FROM la), (SELECT count(*) FROM lb),
                (SELECT count(*) FROM la JOIN lb USING (user)),
                (SELECT count(DISTINCT user) FROM pool)",
        duckdb::params![a as i64, b as i64],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
    )?;
    let lift = if na > 0 && nb > 0 {
        (nab as f64 / na as f64) / (nb as f64 / all as f64)
    } else {
        f64::NAN
    };
    Ok((lift, nab as u64))
}

#[derive(Clone, Debug, Serialize)]
pub struct CaseResult {
    pub id: String,
    pub kind: String,
    pub top: usize,
    /// Lift and support of (first anchor → each expected book).
    pub lift: Vec<(f64, u64)>,
    /// Per method: each expected book's rank (1 = first; ties count half), `None` outside the
    /// universe.
    pub ranks: Vec<(String, Vec<Option<usize>>)>,
}

pub(super) fn run(duck: &Duck, b: &Bench, cases: &[Case]) -> anyhow::Result<Vec<CaseResult>> {
    let mut out = Vec::new();
    for case in cases {
        let ratings: Vec<super::Rating> = case
            .loved
            .iter()
            .map(|k| super::Rating {
                work: k.0,
                stars: 5,
                day: f64::NAN,
            })
            .collect();
        let rev = Revealed {
            ratings: &ratings,
            idx: ratings.iter().map(|r| b.u.find(r.work)).collect(),
        };
        let skip: HashSet<u32> = rev.idx.iter().flatten().copied().collect();
        let f = fits(b, &ratings);
        let mut ranks = Vec::new();
        for &k in &b.kinds {
            let s = scorer(b, k, &f, &rev);
            let scores: Vec<f32> = (0..b.u.len() as u32).map(|i| s.score(b, i)).collect();
            let of = case
                .expect
                .iter()
                .map(|e| {
                    let i = b.u.find(e.0)?;
                    let mine = scores[i as usize];
                    // Ties broken at random, rounded down: a method that scores most books
                    // alike (0 for I/RP3β off their lists) gets no credit for the tie.
                    let (mut above, mut ties) = (0usize, 0usize);
                    for (j, &x) in scores.iter().enumerate() {
                        if j == i as usize || skip.contains(&(j as u32)) {
                            continue;
                        }
                        if x > mine {
                            above += 1;
                        } else if x == mine {
                            ties += 1;
                        }
                    }
                    Some(above + ties / 2 + 1)
                })
                .collect();
            ranks.push((b.name(k), of));
        }
        let anchor = case.loved[0].0;
        let lift = case
            .expect
            .iter()
            .map(|e| lift(duck, anchor, e.0))
            .collect::<anyhow::Result<_>>()?;
        out.push(CaseResult {
            id: case.id.clone(),
            kind: case.kind.clone(),
            top: case.top,
            lift,
            ranks,
        });
    }
    Ok(out)
}

pub fn markdown(results: &[CaseResult]) -> String {
    use std::fmt::Write as _;
    if results.is_empty() {
        return String::new();
    }
    let mut s = String::from(
        "\n## Curated suite: expected books within each case's top (hits / expected)\n\n",
    );
    let methods: Vec<&str> = results[0].ranks.iter().map(|(m, _)| m.as_str()).collect();
    let _ = writeln!(
        s,
        "| Case | kind | lift (support) | {} |",
        methods.join(" | ")
    );
    let _ = writeln!(s, "|---|---|---|{}", "---|".repeat(methods.len()));
    let mut totals = vec![Stat::default(); methods.len()];
    for r in results {
        let lift: Vec<String> = r
            .lift
            .iter()
            .map(|(l, n)| format!("{l:.1} ({n})"))
            .collect();
        let cells: Vec<String> = r
            .ranks
            .iter()
            .zip(totals.iter_mut())
            .map(|((_, ranks), total)| {
                let hits = ranks
                    .iter()
                    .filter(|x| x.is_some_and(|x| x <= r.top))
                    .count();
                total.add(hits as f64 / ranks.len().max(1) as f64);
                let best = ranks.iter().flatten().min();
                format!(
                    "{hits}/{} (best {})",
                    ranks.len(),
                    best.map_or("–".into(), |b| b.to_string())
                )
            })
            .collect();
        let _ = writeln!(
            s,
            "| {} (top {}) | {} | {} | {} |",
            r.id,
            r.top,
            r.kind,
            lift.join(", "),
            cells.join(" | ")
        );
    }
    let shares: Vec<String> = totals.iter().map(|t| format!("{:.2}", t.mean())).collect();
    let _ = writeln!(
        s,
        "| **share of expected books hit** | | | {} |",
        shares.join(" | ")
    );
    s
}
