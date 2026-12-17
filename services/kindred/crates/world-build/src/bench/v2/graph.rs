//! The two co-reading baselines of bench v2 (07-engine-v2.md §5): item-to-item cosine of co-like
//! counts (I) and RP3β (Paudel et al. 2016, "Updatable, accurate, diverse, and scalable
//! recommendations for interactive applications"): a three-step random walk work → reader → work
//! with the end work's degree raised to −β, which takes popularity out of plain co-counts.
//!
//! Both are built from the likes of readers who are in neither benchmark role, so a measured
//! reader's own future never feeds the graph that scores it.

use std::collections::{HashMap, HashSet};

use rayon::prelude::*;

use crate::trace::Duck;

/// One query work: its cosine list and its RP3β list per β.
type Built = (u64, Vec<(u64, f32)>, Vec<Vec<(u64, f32)>>);

/// The RP3β exponents reported (one pass computes all of them).
pub const BETAS: [f32; 3] = [0.3, 0.5, 0.7];

/// Liked pairs (4 or 5 stars) of the readers outside the benchmark, both directions.
pub struct Graph {
    works: Vec<u64>,
    index: HashMap<u64, u32>,
    by_work: Vec<Vec<u32>>,
    by_user: Vec<Vec<u32>>,
}

impl Graph {
    pub fn load(duck: &Duck) -> anyhow::Result<Graph> {
        let mut statement = duck.conn().prepare(
            "SELECT t.user, t.work FROM train_likes t
             WHERE t.user NOT IN (SELECT user FROM bench_users)
             ORDER BY t.user, t.work",
        )?;
        let mut rows = statement.query([])?;
        let mut users: HashMap<i32, u32> = HashMap::new();
        let mut graph = Graph {
            works: Vec::new(),
            index: HashMap::new(),
            by_work: Vec::new(),
            by_user: Vec::new(),
        };
        while let Some(r) = rows.next()? {
            let user: i32 = r.get(0)?;
            let work = r.get::<_, i64>(1)? as u64;
            let next_user = graph.by_user.len() as u32;
            let u = *users.entry(user).or_insert(next_user);
            if u == next_user {
                graph.by_user.push(Vec::new());
            }
            let next_work = graph.works.len() as u32;
            let w = *graph.index.entry(work).or_insert(next_work);
            if w == next_work {
                graph.works.push(work);
                graph.by_work.push(Vec::new());
            }
            graph.by_user[u as usize].push(w);
            graph.by_work[w as usize].push(u);
        }
        Ok(graph)
    }

    pub fn contains(&self, work: u64) -> bool {
        self.index.contains_key(&work)
    }

    pub fn pairs(&self) -> usize {
        self.by_user.iter().map(Vec::len).sum()
    }
}

/// Per query work, its `keep` nearest works under each similarity.
pub struct Lists {
    /// I: `co(q, j) / sqrt(n_q n_j)`.
    pub cosine: HashMap<u64, Vec<(u64, f32)>>,
    /// RP3β, one map per entry of [`BETAS`]: `sum over u liking q and j of 1 / (n_q n_u)`, times
    /// `n_j^-β`.
    pub rp3: Vec<HashMap<u64, Vec<(u64, f32)>>>,
}

fn top(mut sims: Vec<(u64, f32)>, keep: usize) -> Vec<(u64, f32)> {
    if sims.len() > keep {
        sims.select_nth_unstable_by(keep - 1, |a, b| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)));
        sims.truncate(keep);
    }
    sims.shrink_to_fit();
    sims
}

impl Lists {
    pub fn build(graph: &Graph, queries: &HashSet<u64>, keep: usize) -> Lists {
        let n_work: Vec<f32> = graph.by_work.iter().map(|u| u.len() as f32).collect();
        let n_user: Vec<f32> = graph.by_user.iter().map(|w| w.len() as f32).collect();
        let queries: Vec<u64> = queries
            .iter()
            .copied()
            .filter(|q| graph.contains(*q))
            .collect();
        let built: Vec<Built> = queries
            .par_iter()
            .map_init(
                || {
                    (
                        vec![0u32; graph.works.len()],
                        vec![0f32; graph.works.len()],
                        Vec::<u32>::new(),
                    )
                },
                |(co, walk, touched), &q| {
                    let qi = graph.index[&q];
                    for &u in &graph.by_work[qi as usize] {
                        let step = 1.0 / n_user[u as usize];
                        for &j in &graph.by_user[u as usize] {
                            if j != qi {
                                if co[j as usize] == 0 {
                                    touched.push(j);
                                }
                                co[j as usize] += 1;
                                walk[j as usize] += step;
                            }
                        }
                    }
                    let nq = n_work[qi as usize];
                    let cosine: Vec<(u64, f32)> = touched
                        .iter()
                        .map(|&j| {
                            let s = co[j as usize] as f32 / (nq * n_work[j as usize]).sqrt();
                            (graph.works[j as usize], s)
                        })
                        .collect();
                    let rp3: Vec<Vec<(u64, f32)>> = BETAS
                        .iter()
                        .map(|&beta| {
                            let sims = touched
                                .iter()
                                .map(|&j| {
                                    let s = walk[j as usize] / nq * n_work[j as usize].powf(-beta);
                                    (graph.works[j as usize], s)
                                })
                                .collect();
                            top(sims, keep)
                        })
                        .collect();
                    for &j in touched.iter() {
                        co[j as usize] = 0;
                        walk[j as usize] = 0.0;
                    }
                    touched.clear();
                    (q, top(cosine, keep), rp3)
                },
            )
            .collect();
        let mut lists = Lists {
            cosine: HashMap::with_capacity(built.len()),
            rp3: vec![HashMap::with_capacity(built.len()); BETAS.len()],
        };
        for (q, cosine, rp3) in built {
            lists.cosine.insert(q, cosine);
            for (map, list) in lists.rp3.iter_mut().zip(rp3) {
                map.insert(q, list);
            }
        }
        lists
    }
}

/// `sum over anchors j of weight_j * sim(i, j)` as a sparse map from work to score.
pub fn scores(lists: &HashMap<u64, Vec<(u64, f32)>>, anchors: &[(u64, f32)]) -> HashMap<u64, f32> {
    let mut out: HashMap<u64, f32> = HashMap::new();
    for &(j, weight) in anchors {
        for &(i, s) in lists.get(&j).map_or(&[][..], Vec::as_slice) {
            *out.entry(i).or_default() += weight * s;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn graph(by_user: Vec<Vec<u64>>) -> Graph {
        let mut g = Graph {
            works: Vec::new(),
            index: HashMap::new(),
            by_work: Vec::new(),
            by_user: Vec::new(),
        };
        for (u, works) in by_user.iter().enumerate() {
            g.by_user.push(Vec::new());
            for &w in works {
                let next = g.works.len() as u32;
                let i = *g.index.entry(w).or_insert(next);
                if i == next {
                    g.works.push(w);
                    g.by_work.push(Vec::new());
                }
                g.by_user[u].push(i);
                g.by_work[i as usize].push(u as u32);
            }
        }
        g
    }

    #[test]
    fn cosine_and_walk() {
        // Users 0 and 1 like 10 and 20; user 2 likes 20 and 30.
        let g = graph(vec![vec![10, 20], vec![10, 20], vec![20, 30]]);
        let lists = Lists::build(&g, &[10u64, 30].into_iter().collect(), 10);
        let of10: HashMap<u64, f32> = lists.cosine[&10].iter().copied().collect();
        assert!((of10[&20] - 2.0 / 6f32.sqrt()).abs() < 1e-6);
        // From 30: one liker (user 2, 2 likes) reaches 20 with 1/(1*2); n_20 = 3.
        let beta = BETAS[1];
        let of30: HashMap<u64, f32> = lists.rp3[1][&30].iter().copied().collect();
        assert!((of30[&20] - 0.5 * 3f32.powf(-beta)).abs() < 1e-6);
        let s = scores(&lists.cosine, &[(10, 1.0), (30, -1.0)]);
        assert!((s[&20] - (2.0 / 6f32.sqrt() - 1.0 / 3f32.sqrt())).abs() < 1e-6);
    }
}
