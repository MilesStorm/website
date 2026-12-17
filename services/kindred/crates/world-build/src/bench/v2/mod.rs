//! Bench v2 (07-engine-v2.md §5): measures taste with popularity taken out by construction.
//!
//! - **Readers** (07-engine-v2.md Revision 1 §2, §5): each history ordered by when it was read
//!   (read date, else start date, else shelving date), undated same-day bulk adds dropped; a
//!   *loved* book is one in the reader's own top star band (their highest rating, at least 4).
//! - **MP-AUC** (headline): each future loved book against 100 unread books from the same
//!   popularity percentile and year band ([`universe`]), at n = 5, 20, 50 revealed ratings.
//!   A method that only knows popularity scores 0.5.
//! - **Top of the list** (Revision 1 §4), n = 20: each love ranked in a pool of 10,000
//!   popularity- and year-matched books plus 100 same-genre popularity-matched books; hit@3,
//!   hit@10, partial AUC to 1% false positives.
//! - **Repeats** (Revision 1 §5): share of loves that share an author or series with what the
//!   reader read before them (the targets the rules slots cover).
//! - **Stretch** (Revision 1 §8): each method's top 10 among far, out-of-genre books against
//!   random picks from the same candidates matched in popularity rank.
//! - **Discovery**: MP-AUC on far loves (no revealed author, no revealed series).
//! - **Recency**: MP-AUC on the next three loves; recency-weighted anchors against uniform ones,
//!   paired per reader.
//! - **T(n)**: bits per future rating of M2 over CROWD (reader level + craft), each through its
//!   own ordinal calibration, cross-fitted over two halves of the readers ([`ordinal`]).
//! - **Coverage**: share of catalogue works each method can score (all, 2018+, 2024+).
//! - Reported, never optimised: NDCG@10 and recall@50 over a full ranking, the top 10's
//!   popularity percentile beside the reader's own loves', author and series repeats.
//! - The curated suite ([`curated`]): hand-checked cases backed by co-love lift.
//!
//! Only the tuning readers are measured until the population scorer exists (step 5): the test
//! readers stay unseen. Everything printed is an aggregate (PLAN.md rule 13).

pub mod curated;
pub mod graph;
pub mod ordinal;
pub mod universe;

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use anyhow::Context as _;
use rand::Rng as _;
use rayon::prelude::*;
use serde::Serialize;
use taste::{Hyper, Prior};

use super::data::{self, Rating, Space, User, Users};
use super::methods::RowLists;
use super::{Personal, liking, model_score, ndcg, personal, placed, read_event, rng};
use crate::config::Config;
use crate::matrix::Matrix;
use crate::trace::Duck;
use universe::{Universe, auc};

/// Revealed ratings per reader.
const NS: [usize; 3] = [5, 20, 50];
/// The n of the single-n rows (discovery, recency, ranking, T beside the curve).
const N_MAIN: usize = 20;
/// Half-life of the recency-weighted anchors, in reads.
const RECENT_HALF_LIFE: f64 = 5.0;
/// Neighbours kept per work by I and RP3β.
const KEEP: usize = 200;
/// The "next loves" of the recency row.
const NEXT_LOVES: usize = 3;
/// A day with at least this many undated shelvings is a bulk add (an import or a backfill):
/// its order says nothing about reading order, so those ratings are dropped.
const BULK_ADDS: i64 = 5;
/// Stretch picks per reader.
const STRETCH: usize = 10;
/// A stretch pick's random twin comes from this many candidates nearest in popularity rank.
const STRETCH_WINDOW: usize = 400;

/// The benchmark readers, each history in reading order (Revision 1 §2): read date, else start
/// date, else the shelving date; ratings with neither read nor start date on a day with
/// [`BULK_ADDS`] or more such ratings are dropped.
fn readers(duck: &Duck, which: Users, seed: u64) -> anyhow::Result<Vec<User>> {
    let filter = match which {
        Users::Test => "b.role = 'test'",
        Users::Tuning => "b.role = 'tuning'",
        Users::Gate => "b.role = 'test' AND b.gate",
    };
    let mut statement = duck.conn().prepare(&format!(
        "WITH r AS (
             SELECT b.user, b.role = 'tuning' AS tuning, b.gate, r.work, r.rating, r.added,
                    coalesce(r.read_at, r.started_at) AS dated,
                    coalesce(r.read_at, r.started_at, r.added) AS t
             FROM bench_users b JOIN ratings r ON r.user = b.user
             WHERE {filter}
         ),
         counted AS (
             SELECT *, sum(CASE WHEN dated IS NULL THEN 1 ELSE 0 END)
                         OVER (PARTITION BY user, CAST(added AS DATE)) AS undated_that_day
             FROM r
         )
         SELECT user, tuning, gate, work, rating, epoch(t) / 86400.0
         FROM counted
         WHERE dated IS NOT NULL OR undated_that_day < {BULK_ADDS}
         ORDER BY user, t NULLS LAST, md5(user || ':' || work || ':' || {seed}), work"
    ))?;
    let mut rows = statement.query([])?;
    let mut out: Vec<User> = Vec::new();
    while let Some(r) = rows.next()? {
        let id: i32 = r.get(0)?;
        if out.last().is_none_or(|u| u.id != id) {
            out.push(User {
                id,
                tuning: r.get(1)?,
                gate: r.get(2)?,
                ratings: Vec::new(),
            });
        }
        out.last_mut().expect("pushed").ratings.push(Rating {
            work: r.get::<_, i64>(3)? as u64,
            stars: r.get::<_, i8>(4)? as u8,
            day: r.get::<_, Option<f64>>(5)?.unwrap_or(f64::NAN),
        });
    }
    Ok(out)
}

/// The reader's top star band: their highest rating when it is at least 4 (else nothing is
/// loved).
fn top_band(user: &User) -> u8 {
    user.ratings
        .iter()
        .map(|r| r.stars)
        .max()
        .filter(|&s| s >= 4)
        .unwrap_or(u8::MAX)
}

pub struct Options {
    pub users: Users,
    /// Measure at most this many readers (seeded order); all when `None`.
    pub readers: Option<usize>,
    /// Readers given a full ranking (NDCG, repeats, popularity of the top 10).
    pub rank_readers: usize,
    /// Extra content embeddings, `name=path` to a model matrix (e.g. the v2 embedding).
    pub content: Vec<(String, PathBuf)>,
    pub curated: Option<PathBuf>,
}

/// A content embedding over the universe.
struct ContentSet {
    name: String,
    matrix: Matrix,
    /// Per universe index, its row (`u32::MAX`: none).
    of: Vec<u32>,
}

impl ContentSet {
    fn new(name: String, matrix: Matrix, u: &Universe) -> ContentSet {
        let of = u
            .keys
            .iter()
            .map(|&k| matrix.find(k).map_or(u32::MAX, |i| i as u32))
            .collect();
        ContentSet { name, matrix, of }
    }

    /// The normalised weighted mean of the anchors' embeddings.
    fn query(&self, anchors: &[(u32, f32)]) -> Option<Vec<f32>> {
        let mut q = vec![0f32; self.matrix.dim];
        let mut any = false;
        for &(i, w) in anchors {
            let r = self.of[i as usize];
            if r != u32::MAX {
                any = true;
                q.iter_mut()
                    .zip(self.matrix.row(r as usize))
                    .for_each(|(q, x)| *q += w * x);
            }
        }
        let norm = q.iter().map(|x| x * x).sum::<f32>().sqrt();
        (any && norm > 0.0).then(|| q.iter().map(|x| x / norm).collect())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize)]
enum Kind {
    Pop,
    Crowd,
    M2Mu,
    M2Rank,
    I { recent: bool },
    Rp3(usize),
    Content { which: usize, recent: bool },
}

struct Bench<'a> {
    u: &'a Universe,
    space: &'a Space,
    crowd: &'a Space,
    /// Per universe index, its row in `space` (`u32::MAX`: no M2 vector).
    row: Vec<u32>,
    pickup: &'a RowLists,
    lists: &'a graph::Lists,
    contents: &'a [ContentSet],
    hyper: Hyper,
    prior: Prior,
    seed: u64,
    kinds: Vec<Kind>,
}

impl Bench<'_> {
    fn name(&self, k: Kind) -> String {
        match k {
            Kind::Pop => "POP (popularity; 0.5 by construction)".into(),
            Kind::Crowd => "CROWD (reader level + craft)".into(),
            Kind::M2Mu => "M2 mu (taste fit + neighbourhood)".into(),
            Kind::M2Rank => "M2 as served (mu + pick-up)".into(),
            Kind::I { recent: false } => "I (item-to-item)".into(),
            Kind::I { recent: true } => "I, recency-weighted".into(),
            Kind::Rp3(b) => format!("RP3β (β = {})", graph::BETAS[b]),
            Kind::Content { which, recent } => format!(
                "C {}{}",
                self.contents[which].name,
                if recent { ", recency-weighted" } else { "" }
            ),
        }
    }
}

/// One method fitted to one reader's revealed ratings.
enum Scorer<'a> {
    Pop,
    Crowd(&'a taste::Fit),
    M2 {
        fit: &'a taste::Fit,
        personal: &'a Personal,
        rank: bool,
    },
    Sparse(HashMap<u64, f32>),
    Content(&'a ContentSet, Option<Vec<f32>>),
}

impl Scorer<'_> {
    fn score(&self, b: &Bench, i: u32) -> f32 {
        let row = b.row[i as usize];
        match self {
            Scorer::Pop => b.u.popularity[i as usize],
            Scorer::Crowd(fit) => {
                if row == u32::MAX {
                    f32::NEG_INFINITY
                } else {
                    fit.utility(b.crowd.vector(row)) as f32
                }
            }
            Scorer::M2 {
                fit,
                personal,
                rank,
            } => {
                if row == u32::MAX {
                    f32::NEG_INFINITY
                } else if *rank {
                    model_score(*fit, personal, &b.hyper, b.space, row) as f32
                } else {
                    liking(*fit, personal, &b.hyper, b.space, row) as f32
                }
            }
            Scorer::Sparse(map) => map.get(&b.u.keys[i as usize]).copied().unwrap_or(0.0),
            Scorer::Content(set, q) => {
                let r = set.of[i as usize];
                match q {
                    None => 0.0,
                    Some(_) if r == u32::MAX => f32::NEG_INFINITY,
                    Some(q) => super::methods::dot(q, set.matrix.row(r as usize)),
                }
            }
        }
    }
}

/// One reader's revealed ratings as the methods see them.
struct Revealed<'r> {
    ratings: &'r [Rating],
    /// Universe index of each revealed rating (`None` outside the universe).
    idx: Vec<Option<u32>>,
}

impl Revealed<'_> {
    /// Anchor weights by recency: `0.5^(reads since / half-life)`, or 1.
    fn weight(&self, t: usize, recent: bool) -> f32 {
        if recent {
            0.5f64.powf((self.ratings.len() - 1 - t) as f64 / RECENT_HALF_LIFE) as f32
        } else {
            1.0
        }
    }

    /// (universe index, signed weight) of liked (+) and not-for-me (−) reads.
    fn anchors(&self, recent: bool, with_dislikes: bool) -> Vec<(u32, f32)> {
        self.ratings
            .iter()
            .enumerate()
            .filter_map(|(t, r)| {
                let i = self.idx[t]?;
                let w = self.weight(t, recent);
                match r.stars {
                    4 | 5 => Some((i, w)),
                    1 | 2 if with_dislikes => Some((i, -w)),
                    _ => None,
                }
            })
            .collect()
    }
}

/// The fits shared by the methods at one (reader, n).
struct Fits {
    m2: taste::Fit,
    crowd: taste::Fit,
    personal: Personal,
}

fn fits(b: &Bench, revealed: &[Rating]) -> Fits {
    let now = revealed.last().map_or(f64::NAN, |r| r.day);
    let shown = placed(b.space, revealed);
    let events: Vec<taste::Event> = shown
        .iter()
        .map(|(row, r)| read_event(*row, r, now))
        .collect();
    Fits {
        m2: taste::fit(&events, b.space, &b.hyper, &b.prior),
        crowd: taste::fit(&events, b.crowd, &b.hyper, &b.prior),
        personal: personal(Some(b.pickup), &shown),
    }
}

fn scorer<'a>(b: &'a Bench, k: Kind, f: &'a Fits, rev: &Revealed) -> Scorer<'a> {
    let keys = |anchors: Vec<(u32, f32)>| -> Vec<(u64, f32)> {
        anchors
            .into_iter()
            .map(|(i, w)| (b.u.keys[i as usize], w))
            .collect()
    };
    match k {
        Kind::Pop => Scorer::Pop,
        Kind::Crowd => Scorer::Crowd(&f.crowd),
        Kind::M2Mu | Kind::M2Rank => Scorer::M2 {
            fit: &f.m2,
            personal: &f.personal,
            rank: k == Kind::M2Rank,
        },
        Kind::I { recent } => Scorer::Sparse(graph::scores(
            &b.lists.cosine,
            &keys(rev.anchors(recent, true)),
        )),
        Kind::Rp3(beta) => Scorer::Sparse(graph::scores(
            &b.lists.rp3[beta],
            &keys(rev.anchors(false, false)),
        )),
        Kind::Content { which, recent } => {
            let set = &b.contents[which];
            Scorer::Content(set, set.query(&rev.anchors(recent, false)))
        }
    }
}

/// Mean and standard error over readers.
#[derive(Clone, Copy, Debug, Default, Serialize)]
pub struct Stat {
    sum: f64,
    sq: f64,
    n: f64,
}

impl Stat {
    fn add(&mut self, x: f64) {
        self.sum += x;
        self.sq += x * x;
        self.n += 1.0;
    }

    fn merge(&mut self, o: Stat) {
        self.sum += o.sum;
        self.sq += o.sq;
        self.n += o.n;
    }

    pub fn mean(&self) -> f64 {
        self.sum / self.n.max(1.0)
    }

    pub fn se(&self) -> f64 {
        if self.n < 2.0 {
            return f64::NAN;
        }
        let m = self.mean();
        ((self.sq / self.n - m * m).max(0.0) / (self.n - 1.0)).sqrt()
    }

    fn show(&self) -> String {
        if self.n == 0.0 {
            "–".into()
        } else {
            format!("{:.4} ± {:.4}", self.mean(), self.se())
        }
    }
}

/// (M2 score, CROWD score, verdict band) of one future rating.
type TObs = (f64, f64, u8);

/// What one reader contributes.
#[derive(Default)]
struct Out {
    /// (kind, n): MP-AUC over all loves, far loves, next loves.
    all: HashMap<(Kind, usize), Stat>,
    far: HashMap<(Kind, usize), Stat>,
    next: HashMap<(Kind, usize), Stat>,
    /// (recent kind, n): recent minus uniform on the next loves, per reader.
    recency: HashMap<(Kind, usize), Stat>,
    /// Per n: (M2 score, CROWD score, band) of each future rating with an M2 vector.
    t: HashMap<usize, Vec<TObs>>,
    /// Ranking rows at N_MAIN, per kind.
    rank: HashMap<Kind, RankStat>,
    /// Loves at N_MAIN, and those with matched negatives.
    loves: [f64; 2],
    /// Top of the list at N_MAIN, per kind.
    top: HashMap<Kind, TopStat>,
    /// Loves at N_MAIN with a top-of-list pool.
    pooled: f64,
    /// Per reader: share of all loves sharing (author or series, series) with the reads before
    /// them; the next love after N_MAIN sharing (author or series, series) with the revealed.
    repeat: [Stat; 4],
    /// Stretch at N_MAIN for ranked readers, per kind.
    stretch: HashMap<Kind, StretchStat>,
}

#[derive(Clone, Copy, Debug, Default, Serialize)]
struct TopStat {
    hit3: Stat,
    hit10: Stat,
    pauc: Stat,
}

impl TopStat {
    fn merge(&mut self, o: TopStat) {
        self.hit3.merge(o.hit3);
        self.hit10.merge(o.hit10);
        self.pauc.merge(o.pauc);
    }
}

/// Share of the stretch picks that are future loves / future reads: the method's, its
/// popularity-matched random picks', and the paired difference.
#[derive(Clone, Copy, Debug, Default, Serialize)]
struct StretchStat {
    love: Stat,
    love_random: Stat,
    love_diff: Stat,
    read: Stat,
    read_random: Stat,
    read_diff: Stat,
}

impl StretchStat {
    fn merge(&mut self, o: StretchStat) {
        self.love.merge(o.love);
        self.love_random.merge(o.love_random);
        self.love_diff.merge(o.love_diff);
        self.read.merge(o.read);
        self.read_random.merge(o.read_random);
        self.read_diff.merge(o.read_diff);
    }
}

#[derive(Clone, Copy, Debug, Default, Serialize)]
struct RankStat {
    ndcg: Stat,
    recall: Stat,
    top_pct: Stat,
    own_pct: Stat,
    author_repeat: Stat,
    series_repeat: Stat,
}

impl RankStat {
    fn merge(&mut self, o: RankStat) {
        self.ndcg.merge(o.ndcg);
        self.recall.merge(o.recall);
        self.top_pct.merge(o.top_pct);
        self.own_pct.merge(o.own_pct);
        self.author_repeat.merge(o.author_repeat);
        self.series_repeat.merge(o.series_repeat);
    }
}

impl Out {
    fn merge(mut self, o: Out) -> Out {
        for (mine, theirs) in [
            (&mut self.all, o.all),
            (&mut self.far, o.far),
            (&mut self.next, o.next),
            (&mut self.recency, o.recency),
        ] {
            for (k, v) in theirs {
                mine.entry(k).or_default().merge(v);
            }
        }
        for (n, v) in o.t {
            self.t.entry(n).or_default().extend(v);
        }
        for (k, v) in o.rank {
            self.rank.entry(k).or_default().merge(v);
        }
        self.loves[0] += o.loves[0];
        self.loves[1] += o.loves[1];
        for (k, v) in o.top {
            self.top.entry(k).or_default().merge(v);
        }
        self.pooled += o.pooled;
        for (mine, theirs) in self.repeat.iter_mut().zip(o.repeat) {
            mine.merge(theirs);
        }
        for (k, v) in o.stretch {
            self.stretch.entry(k).or_default().merge(v);
        }
        self
    }
}

/// The top `k` universe works by score, excluding `skip`; ties to the lower index.
fn top_k(scores: &[f32], skip: &HashSet<u32>, k: usize) -> Vec<u32> {
    let all: Vec<u32> = (0..scores.len() as u32)
        .filter(|i| !skip.contains(i))
        .collect();
    top_of(scores, &all, k)
}

/// The top `k` of `candidates` by score; ties to the lower index.
fn top_of(scores: &[f32], candidates: &[u32], k: usize) -> Vec<u32> {
    if k == 0 || candidates.is_empty() {
        return Vec::new();
    }
    let mut items: Vec<(f32, u32)> = candidates
        .iter()
        .map(|&i| {
            let s = scores[i as usize];
            (if s.is_nan() { f32::NEG_INFINITY } else { s }, i)
        })
        .collect();
    let order = |a: &(f32, u32), b: &(f32, u32)| b.0.total_cmp(&a.0).then(a.1.cmp(&b.1));
    if items.len() > k {
        items.select_nth_unstable_by(k - 1, order);
        items.truncate(k);
    }
    items.sort_by(order);
    items.into_iter().map(|(_, i)| i).collect()
}

fn measure_reader(b: &Bench, user: &User, ranked: bool) -> Out {
    let mut out = Out::default();
    let u = b.u;
    let read: HashSet<u32> = user.ratings.iter().filter_map(|r| u.find(r.work)).collect();
    let band_top = top_band(user);
    // Repeats over the whole history: each love against everything read before it.
    {
        let (mut seen_authors, mut seen_series) = (HashSet::new(), HashSet::new());
        let (mut any, mut ser) = (Stat::default(), Stat::default());
        for r in &user.ratings {
            let Some(i) = u.find(r.work) else { continue };
            let (a, s) = (&u.authors[i as usize], u.series[i as usize]);
            if r.stars == band_top {
                let same_series = s != u32::MAX && seen_series.contains(&s);
                any.add(f64::from(u8::from(
                    same_series || a.iter().any(|x| seen_authors.contains(x)),
                )));
                ser.add(f64::from(u8::from(same_series)));
            }
            seen_authors.extend(a.iter().copied());
            if s != u32::MAX {
                seen_series.insert(s);
            }
        }
        if any.n > 0.0 {
            out.repeat[0].add(any.mean());
            out.repeat[1].add(ser.mean());
        }
    }
    for &n in &NS {
        if user.ratings.len() <= n {
            continue;
        }
        let (revealed, future) = user.ratings.split_at(n);
        let rev = Revealed {
            ratings: revealed,
            idx: revealed.iter().map(|r| u.find(r.work)).collect(),
        };
        let revealed_idx: HashSet<u32> = rev.idx.iter().flatten().copied().collect();
        let authors: HashSet<i64> = revealed_idx
            .iter()
            .flat_map(|&i| u.authors[i as usize].iter().copied())
            .collect();
        let series: HashSet<u32> = revealed_idx
            .iter()
            .map(|&i| u.series[i as usize])
            .filter(|&s| s != u32::MAX)
            .collect();
        let mut seen = HashSet::new();
        let loves: Vec<u32> = future
            .iter()
            .filter(|r| r.stars == band_top)
            .filter_map(|r| u.find(r.work))
            .filter(|i| !revealed_idx.contains(i) && seen.insert(*i))
            .collect();
        let far: HashSet<u32> = loves
            .iter()
            .copied()
            .filter(|&i| {
                u.authors[i as usize].iter().all(|a| !authors.contains(a))
                    && (u.series[i as usize] == u32::MAX || !series.contains(&u.series[i as usize]))
            })
            .collect();
        let negatives: Vec<Vec<u32>> = loves
            .iter()
            .map(|&p| {
                let mut r = rng(b.seed, &[user.id as u64, n as u64, u.keys[p as usize]]);
                u.negatives(p, &read, &mut r)
            })
            .collect();
        let pools: Vec<Option<Vec<u32>>> = if n == N_MAIN {
            loves
                .iter()
                .map(|&p| {
                    let mut r = rng(b.seed, &[user.id as u64, n as u64, u.keys[p as usize], 1]);
                    u.pool(p, &read, &mut r)
                })
                .collect()
        } else {
            Vec::new()
        };
        // Stretch candidates (ranked readers): far (no revealed author or series) and out of
        // every revealed genre, by ascending popularity for the matched random picks.
        let mut stretch_cands: Vec<u32> = Vec::new();
        if n == N_MAIN {
            out.loves[0] += loves.len() as f64;
            out.loves[1] += negatives.iter().filter(|x| !x.is_empty()).count() as f64;
            out.pooled += pools.iter().filter(|x| x.is_some()).count() as f64;
            if let Some(&first) = loves.first() {
                let s = u.series[first as usize];
                let same_series = s != u32::MAX && series.contains(&s);
                let any = same_series
                    || u.authors[first as usize]
                        .iter()
                        .any(|a| authors.contains(a));
                out.repeat[2].add(f64::from(u8::from(any)));
                out.repeat[3].add(f64::from(u8::from(same_series)));
            }
            if ranked {
                let genres: HashSet<u16> = revealed_idx
                    .iter()
                    .map(|&i| u.genre[i as usize])
                    .filter(|&g| g != universe::NO_GENRE)
                    .collect();
                for i in 0..u.len() as u32 {
                    let x = i as usize;
                    if u.genre[x] != universe::NO_GENRE
                        && !genres.contains(&u.genre[x])
                        && !revealed_idx.contains(&i)
                        && (u.series[x] == u32::MAX || !series.contains(&u.series[x]))
                        && u.authors[x].iter().all(|a| !authors.contains(a))
                    {
                        stretch_cands.push(i);
                    }
                }
                stretch_cands.sort_by(|&a, &b| {
                    u.popularity[a as usize]
                        .total_cmp(&u.popularity[b as usize])
                        .then(a.cmp(&b))
                });
            }
        }
        let f = fits(b, revealed);

        // T(n): every future rating with an M2 vector.
        let t = out.t.entry(n).or_default();
        for r in future {
            if let Some(row) = b.space.row_of(r.work)
                && !rev.ratings.iter().any(|x| x.work == r.work)
            {
                let m2 = f.m2.utility(b.space.vector(row))
                    + b.hyper.agree * f.personal.agree.get(taste::Row(row), b.hyper.agree_shrink);
                let crowd = f.crowd.utility(b.crowd.vector(row));
                let band = data::verdict(r.stars).level() as u8;
                t.push((m2, crowd, band));
            }
        }

        let mut next_by_kind: HashMap<Kind, f64> = HashMap::new();
        for (ki, &k) in b.kinds.iter().enumerate() {
            let s = scorer(b, k, &f, &rev);
            let (mut all, mut far_s, mut next) =
                (Stat::default(), Stat::default(), Stat::default());
            for (j, (&p, negs)) in loves.iter().zip(&negatives).enumerate() {
                let ps = s.score(b, p);
                let ns: Vec<f32> = negs.iter().map(|&i| s.score(b, i)).collect();
                if let Some(a) = auc(ps, &ns) {
                    all.add(a);
                    if far.contains(&p) {
                        far_s.add(a);
                    }
                    if j < NEXT_LOVES {
                        next.add(a);
                    }
                }
            }
            // Per reader: the mean over their loves, so every reader counts once.
            for (map, stat) in [
                (&mut out.all, all),
                (&mut out.far, far_s),
                (&mut out.next, next),
            ] {
                if stat.n > 0.0 {
                    map.entry((k, n)).or_default().add(stat.mean());
                }
            }
            if next.n > 0.0 {
                next_by_kind.insert(k, next.mean());
            }
            let mut ts = TopStat::default();
            for (&p, pool) in loves.iter().zip(&pools) {
                let Some(pool) = pool else { continue };
                let ns: Vec<f32> = pool.iter().map(|&i| s.score(b, i)).collect();
                if let Some(pl) = universe::place(s.score(b, p), &ns) {
                    ts.hit3.add(pl.hit3);
                    ts.hit10.add(pl.hit10);
                    ts.pauc.add(pl.pauc);
                }
            }
            if ts.hit3.n > 0.0 {
                let t = out.top.entry(k).or_default();
                t.hit3.add(ts.hit3.mean());
                t.hit10.add(ts.hit10.mean());
                t.pauc.add(ts.pauc.mean());
            }

            if ranked && n == N_MAIN {
                let scores: Vec<f32> = (0..u.len() as u32).map(|i| s.score(b, i)).collect();
                let picks = top_of(&scores, &stretch_cands, STRETCH);
                if !picks.is_empty() {
                    let loved_later: HashSet<u32> = loves.iter().copied().collect();
                    let read_later: HashSet<u32> = future
                        .iter()
                        .filter_map(|r| u.find(r.work))
                        .filter(|i| !revealed_idx.contains(i))
                        .collect();
                    let mut r = rng(b.seed, &[user.id as u64, n as u64, ki as u64, 2]);
                    // Each pick's random twin: a candidate among the STRETCH_WINDOW nearest to it
                    // in popularity rank (half on each side, shifted inward at the ends).
                    let random: Vec<u32> = picks
                        .iter()
                        .map(|&p| {
                            let at = stretch_cands
                                .binary_search_by(|&c| {
                                    u.popularity[c as usize]
                                        .total_cmp(&u.popularity[p as usize])
                                        .then(c.cmp(&p))
                                })
                                .expect("a pick is a candidate");
                            let w = STRETCH_WINDOW.min(stretch_cands.len());
                            let lo = at.saturating_sub(w / 2).min(stretch_cands.len() - w);
                            stretch_cands[lo + r.random_range(0..w)]
                        })
                        .collect();
                    let share = |xs: &[u32], set: &HashSet<u32>| {
                        xs.iter().filter(|i| set.contains(i)).count() as f64 / xs.len() as f64
                    };
                    let st = out.stretch.entry(k).or_default();
                    let (ml, rl) = (share(&picks, &loved_later), share(&random, &loved_later));
                    let (mr, rr) = (share(&picks, &read_later), share(&random, &read_later));
                    st.love.add(ml);
                    st.love_random.add(rl);
                    st.love_diff.add(ml - rl);
                    st.read.add(mr);
                    st.read_random.add(rr);
                    st.read_diff.add(mr - rr);
                }
                let top = top_k(&scores, &revealed_idx, 50);
                let relevant: HashSet<u32> = future
                    .iter()
                    .filter(|r| r.stars >= 4)
                    .filter_map(|r| u.find(r.work))
                    .filter(|i| !revealed_idx.contains(i))
                    .collect();
                let rs = out.rank.entry(k).or_default();
                if !relevant.is_empty() {
                    rs.ndcg.add(ndcg(&top[..top.len().min(10)], &relevant, 10));
                    rs.recall.add(
                        top.iter().filter(|i| relevant.contains(i)).count() as f64
                            / relevant.len() as f64,
                    );
                }
                let ten = &top[..top.len().min(10)];
                if !ten.is_empty() {
                    let mean = |f: &dyn Fn(u32) -> f64| {
                        ten.iter().map(|&i| f(i)).sum::<f64>() / ten.len() as f64
                    };
                    rs.top_pct.add(mean(&|i| f64::from(u.pct[i as usize])));
                    rs.author_repeat.add(mean(&|i| {
                        f64::from(u8::from(
                            u.authors[i as usize].iter().any(|a| authors.contains(a)),
                        ))
                    }));
                    rs.series_repeat.add(mean(&|i| {
                        f64::from(u8::from(series.contains(&u.series[i as usize])))
                    }));
                }
                let own: Vec<f64> = rev
                    .ratings
                    .iter()
                    .zip(&rev.idx)
                    .filter(|(r, _)| r.stars == band_top)
                    .filter_map(|(_, i)| i.map(|i| f64::from(u.pct[i as usize])))
                    .collect();
                if !own.is_empty() {
                    rs.own_pct.add(own.iter().sum::<f64>() / own.len() as f64);
                }
            }
        }
        for &k in &b.kinds {
            let uniform = match k {
                Kind::I { recent: true } => Kind::I { recent: false },
                Kind::Content {
                    which,
                    recent: true,
                } => Kind::Content {
                    which,
                    recent: false,
                },
                _ => continue,
            };
            if let (Some(r), Some(un)) = (next_by_kind.get(&k), next_by_kind.get(&uniform)) {
                out.recency.entry((k, n)).or_default().add(r - un);
            }
        }
    }
    out
}

/// T(n): per reader, mean bits per future rating of M2 over CROWD; each method's calibration is
/// fitted on the other half of the readers. Returns (T, M2 bits, CROWD bits), each per reader.
fn t_of(per_reader: &[Vec<TObs>]) -> (Stat, Stat, Stat) {
    let fold = |half: usize, pick: fn(&TObs) -> f64| {
        let obs: Vec<ordinal::Obs> = per_reader
            .iter()
            .enumerate()
            .filter(|(r, _)| r % 2 == half)
            .flat_map(|(_, v)| v.iter())
            .map(|o| ordinal::Obs {
                s: pick(o),
                band: o.2,
            })
            .collect();
        ordinal::Calibration::fit(&obs)
    };
    let m2 = [fold(0, |o| o.0), fold(1, |o| o.0)];
    let crowd = [fold(0, |o| o.1), fold(1, |o| o.1)];
    let (mut t, mut bits_m2, mut bits_crowd) = (Stat::default(), Stat::default(), Stat::default());
    for (r, v) in per_reader.iter().enumerate() {
        if v.is_empty() {
            continue;
        }
        // Calibrated on the other half.
        let other = 1 - r % 2;
        let (mut a, mut c) = (0.0, 0.0);
        for o in v {
            a += m2[other].p(ordinal::Obs { s: o.0, band: o.2 }).log2();
            c += crowd[other].p(ordinal::Obs { s: o.1, band: o.2 }).log2();
        }
        let len = v.len() as f64;
        t.add((a - c) / len);
        bits_m2.add(-a / len);
        bits_crowd.add(-c / len);
    }
    (t, bits_m2, bits_crowd)
}

/// Shares of catalogue works a method can score: all, first published 2018+, 2024+.
#[derive(Clone, Copy, Debug, Default, Serialize)]
pub struct Coverage {
    pub all: f64,
    pub from_2018: f64,
    pub from_2024: f64,
}

fn coverage(catalogue: &[(u64, Option<i32>)], has: impl Fn(u64) -> bool + Sync) -> Coverage {
    let count = |from: i32| {
        let (hit, total) = catalogue
            .par_iter()
            .filter(|(_, y)| from == i32::MIN || y.is_some_and(|y| y >= from))
            .map(|&(k, _)| (u64::from(has(k)), 1u64))
            .reduce(|| (0, 0), |a, b| (a.0 + b.0, a.1 + b.1));
        hit as f64 / total.max(1) as f64
    };
    Coverage {
        all: count(i32::MIN),
        from_2018: count(2018),
        from_2024: count(2024),
    }
}

pub fn catalogue_years(duck: &Duck) -> anyhow::Result<Vec<(u64, Option<i32>)>> {
    let mut statement = duck
        .conn()
        .prepare("SELECT work, year FROM catalogue ORDER BY work")?;
    let rows = statement.query_map([], |r| {
        Ok((
            r.get::<_, i64>(0)? as u64,
            r.get::<_, Option<i16>>(1)?.map(i32::from),
        ))
    })?;
    Ok(rows.collect::<Result<_, _>>()?)
}

#[derive(Serialize)]
struct Report {
    readers: usize,
    ranked_readers: usize,
    universe: usize,
    /// Share of loves (n = 20) with matched negatives.
    matched: f64,
    /// Share of loves (n = 20) with a top-of-list pool.
    pooled: f64,
    /// See [`Out::repeat`].
    repeat: [Stat; 4],
    methods: Vec<MethodRow>,
    t: Vec<TRow>,
    recency: Vec<(String, usize, Stat)>,
    curated: Vec<curated::CaseResult>,
}

#[derive(Serialize)]
struct MethodRow {
    name: String,
    all: Vec<(usize, Stat)>,
    far: Stat,
    next: Stat,
    coverage: Coverage,
    rank: RankStat,
    top: TopStat,
    stretch: StretchStat,
}

#[derive(Serialize)]
struct TRow {
    n: usize,
    t: Stat,
    bits_m2: Stat,
    bits_crowd: Stat,
}

pub fn run(
    duck: &Duck,
    config: &Config,
    aspects: usize,
    model: &Path,
    options: &Options,
) -> anyhow::Result<String> {
    anyhow::ensure!(
        options.users == Users::Tuning,
        "bench v2 measures the tuning readers only until the population scorer exists (07-engine-v2.md §6, step 5)"
    );
    let layout = taste::Layout {
        k: config.factors.k,
        r: config.factors.k_stars,
        a: aspects,
    };
    let space = Space::load(model, false, layout).context("no M2 vectors in model/")?;
    let crowd = space.without(&[layout.c(), layout.r(), layout.a()]);
    let prior: Prior = serde_json::from_slice(&std::fs::read(super::prior_path(model))?)?;
    let pickup = {
        let n = crate::neighbours::read(&crate::neighbours::path(model, false))?;
        RowLists::new(&space, &n)
    };
    let u = Universe::load(duck)?;
    tracing::info!(works = u.len(), "bench v2 universe loaded");
    let mut users = readers(duck, options.users, config.interactions.seed)?;
    if let Some(max) = options.readers {
        users.truncate(max);
    }
    let cases = match &options.curated {
        Some(path) => curated::read(path)?,
        None => Vec::new(),
    };
    let graph = graph::Graph::load(duck)?;
    tracing::info!(
        pairs = graph.pairs(),
        "co-reading graph loaded (benchmark readers left out)"
    );
    let mut queries: HashSet<u64> = users
        .iter()
        .flat_map(|u| u.ratings.iter().take(NS[NS.len() - 1]).map(|r| r.work))
        .collect();
    queries.extend(cases.iter().flat_map(|c| c.loved.iter().map(|k| k.0)));
    let lists = graph::Lists::build(&graph, &queries, KEEP);
    tracing::info!(queries = lists.cosine.len(), "I and RP3β lists built");

    let mut contents = vec![ContentSet::new(
        "bge-small (M2 text)".into(),
        Matrix::read(&crate::embed::path(model))?,
        &u,
    )];
    for (name, path) in &options.content {
        contents.push(ContentSet::new(name.clone(), Matrix::read(path)?, &u));
    }
    let mut kinds = vec![
        Kind::Pop,
        Kind::Crowd,
        Kind::M2Mu,
        Kind::M2Rank,
        Kind::I { recent: false },
        Kind::I { recent: true },
    ];
    kinds.extend((0..graph::BETAS.len()).map(Kind::Rp3));
    for which in 0..contents.len() {
        kinds.push(Kind::Content {
            which,
            recent: false,
        });
        kinds.push(Kind::Content {
            which,
            recent: true,
        });
    }
    let row: Vec<u32> = u
        .keys
        .iter()
        .map(|&k| space.row_of(k).unwrap_or(u32::MAX))
        .collect();
    let bench = Bench {
        u: &u,
        space: &space,
        crowd: &crowd,
        row,
        pickup: &pickup,
        lists: &lists,
        contents: &contents,
        hyper: config.model.clone(),
        prior,
        seed: config.interactions.seed,
        kinds,
    };

    let outs: Vec<Out> = users
        .par_iter()
        .enumerate()
        .map(|(i, user)| measure_reader(&bench, user, i < options.rank_readers))
        .collect();
    let mut t_per_reader: HashMap<usize, Vec<Vec<TObs>>> = HashMap::new();
    let mut total = Out::default();
    for mut o in outs {
        for &n in &NS {
            t_per_reader
                .entry(n)
                .or_default()
                .push(o.t.remove(&n).unwrap_or_default());
        }
        total = total.merge(o);
    }
    let t: Vec<TRow> = NS
        .iter()
        .map(|&n| {
            let (t, bits_m2, bits_crowd) = t_of(&t_per_reader[&n]);
            TRow {
                n,
                t,
                bits_m2,
                bits_crowd,
            }
        })
        .collect();

    let catalogue = catalogue_years(duck)?;
    let methods: Vec<MethodRow> = bench
        .kinds
        .iter()
        .map(|&k| {
            let cov = match k {
                Kind::Pop => coverage(&catalogue, |_| true),
                Kind::Crowd | Kind::M2Mu => coverage(&catalogue, |w| space.row_of(w).is_some()),
                Kind::M2Rank => coverage(&catalogue, |w| {
                    space.row_of(w).is_some_and(|r| space.recommendable(r))
                }),
                Kind::I { .. } | Kind::Rp3(_) => coverage(&catalogue, |w| graph.contains(w)),
                Kind::Content { which, .. } => {
                    coverage(&catalogue, |w| contents[which].matrix.find(w).is_some())
                }
            };
            MethodRow {
                name: bench.name(k),
                all: NS
                    .iter()
                    .map(|&n| (n, total.all.get(&(k, n)).copied().unwrap_or_default()))
                    .collect(),
                far: total.far.get(&(k, N_MAIN)).copied().unwrap_or_default(),
                next: total.next.get(&(k, N_MAIN)).copied().unwrap_or_default(),
                coverage: cov,
                rank: total.rank.get(&k).copied().unwrap_or_default(),
                top: total.top.get(&k).copied().unwrap_or_default(),
                stretch: total.stretch.get(&k).copied().unwrap_or_default(),
            }
        })
        .collect();
    let rec = &total.recency;
    let recency: Vec<(String, usize, Stat)> = bench
        .kinds
        .iter()
        .flat_map(|&k| {
            NS.iter()
                .filter_map(move |&n| rec.get(&(k, n)).map(|s| (k, n, *s)))
        })
        .map(|(k, n, s)| (bench.name(k), n, s))
        .collect();
    let curated = curated::run(duck, &bench, &cases)?;
    let report = Report {
        readers: users.len(),
        ranked_readers: options.rank_readers.min(users.len()),
        universe: u.len(),
        matched: total.loves[1] / total.loves[0].max(1.0),
        pooled: total.pooled / total.loves[0].max(1.0),
        repeat: total.repeat,
        methods,
        t,
        recency,
        curated,
    };
    std::fs::write(
        model.join("bench-v2-tuning.json"),
        serde_json::to_vec_pretty(&report)?,
    )?;
    Ok(markdown(&report))
}

fn markdown(r: &Report) -> String {
    use std::fmt::Write as _;
    let mut s = String::new();
    let _ = writeln!(
        s,
        "# Bench v2 — {} tuning readers, universe {} works (Goodreads-rated)\n",
        r.readers, r.universe
    );
    let _ = writeln!(
        s,
        "MP-AUC: each future loved book vs {} unread books nearest in popularity rank (as many above as below) in its year band; mean over readers ± SE. Loves with matched negatives: {:.1}% (the most popular few of each band have none).\n",
        universe::NEGATIVES,
        100.0 * r.matched
    );
    let _ = writeln!(
        s,
        "| Method | MP-AUC n=5 | n=20 | n=50 | far loves n=20 | next {NEXT_LOVES} loves n=20 | coverage all / 2018+ / 2024+ |"
    );
    let _ = writeln!(s, "|---|---|---|---|---|---|---|");
    for m in &r.methods {
        let _ = writeln!(
            s,
            "| {} | {} | {} | {} | {} | {} | {:.3} / {:.3} / {:.3} |",
            m.name,
            m.all[0].1.show(),
            m.all[1].1.show(),
            m.all[2].1.show(),
            m.far.show(),
            m.next.show(),
            m.coverage.all,
            m.coverage.from_2018,
            m.coverage.from_2024
        );
    }
    let _ = writeln!(
        s,
        "\n## Top of the list, n = {N_MAIN}: each love ranked among {} books nearest in popularity rank in its year band plus {} popularity-matched books of its genre (other years); ties broken at random\n\nLoves with a pool: {:.1}% (the most popular {} of each band and works without a genre have none). Chance: hit@3 {:.5}, hit@10 {:.5}, pAUC@1% 0.005.\n",
        universe::POOL,
        universe::NEGATIVES,
        100.0 * r.pooled,
        universe::POOL / 2,
        3.0 / (universe::POOL + universe::NEGATIVES) as f64,
        10.0 / (universe::POOL + universe::NEGATIVES) as f64,
    );
    let _ = writeln!(s, "| Method | hit@3 | hit@10 | pAUC@1% (normalised) |");
    let _ = writeln!(s, "|---|---|---|---|");
    for m in &r.methods {
        let _ = writeln!(
            s,
            "| {} | {} | {} | {} |",
            m.name,
            m.top.hit3.show(),
            m.top.hit10.show(),
            m.top.pauc.show()
        );
    }
    let _ = writeln!(
        s,
        "\n## Repeats: loves sharing an author or series with earlier reads (per-reader means)\n"
    );
    let _ = writeln!(s, "| Loves | author or series | series |");
    let _ = writeln!(s, "|---|---|---|");
    let _ = writeln!(
        s,
        "| every love vs all reads before it | {} | {} |",
        r.repeat[0].show(),
        r.repeat[1].show()
    );
    let _ = writeln!(
        s,
        "| next love after n = {N_MAIN} vs the revealed | {} | {} |",
        r.repeat[2].show(),
        r.repeat[3].show()
    );
    let _ = writeln!(
        s,
        "\n## Stretch, n = {N_MAIN}, {} ranked readers: top {STRETCH} among far, out-of-genre books (no revealed author, series or genre) vs random picks from the same books matched in popularity rank (each from the {STRETCH_WINDOW} nearest)\n",
        r.ranked_readers
    );
    let _ = writeln!(
        s,
        "| Method | future loves: method | random | difference | future reads: method | random | difference |"
    );
    let _ = writeln!(s, "|---|---|---|---|---|---|---|");
    for m in &r.methods {
        let t = &m.stretch;
        let _ = writeln!(
            s,
            "| {} | {} | {} | {} | {} | {} | {} |",
            m.name,
            t.love.show(),
            t.love_random.show(),
            t.love_diff.show(),
            t.read.show(),
            t.read_random.show(),
            t.read_diff.show()
        );
    }
    let _ = writeln!(
        s,
        "\n## T(n): bits per future rating, M2 over CROWD (cross-fitted calibration; paired SE)\n"
    );
    let _ = writeln!(s, "| n | T(n) | M2 bits | CROWD bits |");
    let _ = writeln!(s, "|---|---|---|---|");
    for t in &r.t {
        let _ = writeln!(
            s,
            "| {} | {} | {} | {} |",
            t.n,
            t.t.show(),
            t.bits_m2.show(),
            t.bits_crowd.show()
        );
    }
    let _ = writeln!(
        s,
        "\n## Recency: recency-weighted minus uniform anchors, MP-AUC on the next {NEXT_LOVES} loves (paired)\n"
    );
    let _ = writeln!(s, "| Method | n | difference |");
    let _ = writeln!(s, "|---|---|---|");
    for (name, n, stat) in &r.recency {
        let _ = writeln!(s, "| {name} | {n} | {} |", stat.show());
    }
    let _ = writeln!(
        s,
        "\n## Reported only, n = {N_MAIN}, {} readers ranked over the whole universe\n",
        r.ranked_readers
    );
    let _ = writeln!(
        s,
        "| Method | NDCG@10 | recall@50 | top-10 pop. percentile | reader's own loves' percentile | top-10 same author | top-10 same series |"
    );
    let _ = writeln!(s, "|---|---|---|---|---|---|---|");
    for m in &r.methods {
        let k = &m.rank;
        let _ = writeln!(
            s,
            "| {} | {} | {} | {:.1} | {:.1} | {:.3} | {:.3} |",
            m.name,
            k.ndcg.show(),
            k.recall.show(),
            k.top_pct.mean(),
            k.own_pct.mean(),
            k.author_repeat.mean(),
            k.series_repeat.mean()
        );
    }
    s.push_str(&curated::markdown(&r.curated));
    s
}
