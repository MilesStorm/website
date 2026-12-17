//! The works bench v2 ranks and samples from, and the matched negatives of MP-AUC
//! (07-engine-v2.md §5): a loved book is compared with books of the same popularity and the same
//! year band, so a method that only knows popularity scores about 0.5. "The same popularity" is
//! the nearest works by popularity rank within the year band, not a fixed percentile bin: loved
//! books sit at the very top of the top percentile, where popularity still varies a hundredfold.
//!
//! The universe is every catalogue work with Goodreads ratings: the works the benchmark readers
//! could have rated, so positives and negatives come from one population.

use std::collections::{HashMap, HashSet};

use crate::trace::Duck;

/// Negatives per loved book.
pub const NEGATIVES: usize = 100;
/// Negatives are drawn from the works nearest in popularity rank within the year band, the same
/// number on each side (at most `WINDOW / 2`), so popularity alone wins as often as it loses.
const WINDOW: usize = 400;
/// A loved book with fewer works than this on either side (the very most popular of its band)
/// has no matched negatives and is left out.
const MIN_SIDE: usize = 60;
/// The top-of-list evaluation (07-engine-v2.md Revision 1 §4): each love ranked in a pool of the
/// `POOL` works nearest in popularity rank within its year band, `POOL / 2` on each side, plus
/// [`NEGATIVES`] popularity-matched works of the same genre from any year (hard negatives).
pub const POOL: usize = 10_000;
/// No genre (no genre shelf or subject).
pub const NO_GENRE: u16 = u16::MAX;

pub struct Universe {
    /// Ascending.
    pub keys: Vec<u64>,
    pub popularity: Vec<f32>,
    /// 0..100, 99 = most popular.
    pub pct: Vec<u8>,
    pub year: Vec<Option<i32>>,
    pub band: Vec<u8>,
    /// Author ids, the work's first author first.
    pub authors: Vec<Vec<i64>>,
    /// A dense series id; `u32::MAX` without a series. Keyed by the series name and the
    /// work's first author, not by `work_series.series_key`: the Goodreads dump gives one series
    /// many ids (each Harry Potter book has its own), so the key alone almost never repeats.
    pub series: Vec<u32>,
    /// The genre aspect with the most shelvings and subjects ([`NO_GENRE`]: none).
    pub genre: Vec<u16>,
    /// Per year band, its works by ascending popularity.
    by_band: HashMap<u8, Vec<u32>>,
    /// Each work's position in its band's list.
    pos: Vec<u32>,
    /// Per genre, its works (all years) by ascending popularity, and each work's position there.
    by_genre: HashMap<u16, Vec<u32>>,
    gpos: Vec<u32>,
}

/// Year bands for matching: finer where most books are.
pub fn year_band(year: Option<i32>) -> u8 {
    match year {
        None => 0,
        Some(y) if y < 1900 => 1,
        Some(y) if y < 1950 => 2,
        Some(y) if y < 1980 => 3,
        Some(y) if y < 1990 => 4,
        Some(y) if y < 2000 => 5,
        Some(y) if y < 2005 => 6,
        Some(y) if y < 2010 => 7,
        Some(y) if y < 2013 => 8,
        Some(y) if y < 2015 => 9,
        Some(_) => 10,
    }
}

impl Universe {
    pub fn load(duck: &Duck) -> anyhow::Result<Universe> {
        let mut statement = duck.conn().prepare(
            "SELECT c.work, p.popularity, c.year, w.authors, s.series_key
             FROM catalogue c
             JOIN popularity p ON p.work = c.work
             JOIN ol_works w ON w.work = c.work
             LEFT JOIN (SELECT s.work, min(lower(trim(s.name)) || ':' || coalesce(w.authors[1], 0)) AS series_key
                        FROM work_series s JOIN ol_works w ON w.work = s.work
                        GROUP BY s.work) s
               ON s.work = c.work
             WHERE c.gr_n > 0
             ORDER BY c.work",
        )?;
        let mut rows = statement.query([])?;
        let mut u = Universe {
            keys: Vec::new(),
            popularity: Vec::new(),
            pct: Vec::new(),
            year: Vec::new(),
            band: Vec::new(),
            authors: Vec::new(),
            series: Vec::new(),
            genre: Vec::new(),
            by_band: HashMap::new(),
            pos: Vec::new(),
            by_genre: HashMap::new(),
            gpos: Vec::new(),
        };
        let mut series_ids: HashMap<String, u32> = HashMap::new();
        while let Some(r) = rows.next()? {
            u.keys.push(r.get::<_, i64>(0)? as u64);
            u.popularity.push(r.get::<_, f64>(1)? as f32);
            let year: Option<i32> = r.get::<_, Option<i16>>(2)?.map(i32::from);
            u.year.push(year);
            u.band.push(year_band(year));
            let authors: duckdb::types::Value = r.get(3)?;
            u.authors.push(match authors {
                duckdb::types::Value::List(items) => items
                    .into_iter()
                    .filter_map(|v| match v {
                        duckdb::types::Value::BigInt(a) => Some(a),
                        duckdb::types::Value::Int(a) => Some(i64::from(a)),
                        _ => None,
                    })
                    .collect(),
                _ => Vec::new(),
            });
            let series: Option<String> = r.get(4)?;
            u.series.push(series.map_or(u32::MAX, |s| {
                let next = series_ids.len() as u32;
                *series_ids.entry(s).or_insert(next)
            }));
        }
        u.genre = vec![NO_GENRE; u.keys.len()];
        let mut statement = duck.conn().prepare(
            "SELECT work, k FROM (
                 SELECT c.work, c.k,
                        row_number() OVER (PARTITION BY c.work ORDER BY c.n DESC, c.k) AS r
                 FROM aspect_counts c JOIN aspect_def d ON d.k = c.k AND d.grp = 'genre')
             WHERE r = 1",
        )?;
        let mut rows = statement.query([])?;
        while let Some(r) = rows.next()? {
            if let Some(i) = u.find(r.get::<_, i64>(0)? as u64) {
                u.genre[i as usize] = r.get::<_, i32>(1)? as u16;
            }
        }
        u.percentiles();
        u.build_bands();
        Ok(u)
    }

    fn percentiles(&mut self) {
        let mut order: Vec<u32> = (0..self.keys.len() as u32).collect();
        order.sort_by(|&a, &b| {
            self.popularity[a as usize]
                .total_cmp(&self.popularity[b as usize])
                .then(a.cmp(&b))
        });
        self.pct = vec![0; self.keys.len()];
        let n = order.len().max(1);
        for (rank, &i) in order.iter().enumerate() {
            self.pct[i as usize] = (rank * 100 / n) as u8;
        }
    }

    fn build_bands(&mut self) {
        for i in 0..self.keys.len() {
            self.by_band.entry(self.band[i]).or_default().push(i as u32);
        }
        self.pos = vec![0; self.keys.len()];
        for list in self.by_band.values_mut() {
            list.sort_by(|&a, &b| {
                self.popularity[a as usize]
                    .total_cmp(&self.popularity[b as usize])
                    .then(a.cmp(&b))
            });
            for (p, &i) in list.iter().enumerate() {
                self.pos[i as usize] = p as u32;
            }
        }
        for i in 0..self.keys.len() {
            if self.genre[i] != NO_GENRE {
                self.by_genre
                    .entry(self.genre[i])
                    .or_default()
                    .push(i as u32);
            }
        }
        self.gpos = vec![u32::MAX; self.keys.len()];
        for list in self.by_genre.values_mut() {
            list.sort_by(|&a, &b| {
                self.popularity[a as usize]
                    .total_cmp(&self.popularity[b as usize])
                    .then(a.cmp(&b))
            });
            for (p, &i) in list.iter().enumerate() {
                self.gpos[i as usize] = p as u32;
            }
        }
    }

    pub fn len(&self) -> usize {
        self.keys.len()
    }

    pub fn is_empty(&self) -> bool {
        self.keys.is_empty()
    }

    pub fn find(&self, key: u64) -> Option<u32> {
        self.keys.binary_search(&key).ok().map(|i| i as u32)
    }

    /// [`NEGATIVES`] works from the cell of `positive`, none of them in `read` (the reader's
    /// whole history), drawn without replacement.
    pub fn negatives(
        &self,
        positive: u32,
        read: &HashSet<u32>,
        rng: &mut impl rand::Rng,
    ) -> Vec<u32> {
        let p = positive as usize;
        let list = &self.by_band[&self.band[p]];
        let at = self.pos[p] as usize;
        let side = (WINDOW / 2).min(at).min(list.len() - 1 - at);
        if side < MIN_SIDE {
            return Vec::new();
        }
        let cell = &list[at - side..=at + side];
        let mut out: Vec<u32> = Vec::with_capacity(NEGATIVES);
        let mut seen: HashSet<u32> = HashSet::with_capacity(NEGATIVES * 2);
        let mut tries = 0;
        while out.len() < NEGATIVES && tries < NEGATIVES * 20 {
            tries += 1;
            let w = cell[rng.random_range(0..cell.len())];
            if w != positive && !read.contains(&w) && seen.insert(w) {
                out.push(w);
            }
        }
        out
    }
}

impl Universe {
    /// The top-of-list pool of `positive`: the [`POOL`] works around it in popularity rank in its
    /// year band (half on each side) and [`NEGATIVES`] popularity-matched works of its genre from
    /// other years, none of them in `read`. `None` when either part cannot be matched (the most
    /// popular works of a band, works without a genre).
    pub fn pool(
        &self,
        positive: u32,
        read: &HashSet<u32>,
        rng: &mut impl rand::Rng,
    ) -> Option<Vec<u32>> {
        let p = positive as usize;
        let list = &self.by_band[&self.band[p]];
        let at = self.pos[p] as usize;
        let side = POOL / 2;
        if at < side || list.len() - 1 - at < side || self.genre[p] == NO_GENRE {
            return None;
        }
        let mut out: Vec<u32> = list[at - side..=at + side]
            .iter()
            .copied()
            .filter(|&w| w != positive && !read.contains(&w))
            .collect();
        let in_pool = |w: u32| {
            self.band[w as usize] == self.band[p]
                && (self.pos[w as usize] as usize).abs_diff(at) <= side
        };
        let genre = &self.by_genre[&self.genre[p]];
        let g = self.gpos[p] as usize;
        let gside = (WINDOW / 2).min(g).min(genre.len() - 1 - g);
        if gside < MIN_SIDE {
            return None;
        }
        let cell = &genre[g - gside..=g + gside];
        let mut seen: HashSet<u32> = HashSet::with_capacity(NEGATIVES * 2);
        let (mut added, mut tries) = (0, 0);
        while added < NEGATIVES && tries < NEGATIVES * 20 {
            tries += 1;
            let w = cell[rng.random_range(0..cell.len())];
            if w != positive && !read.contains(&w) && !in_pool(w) && seen.insert(w) {
                out.push(w);
                added += 1;
            }
        }
        (added == NEGATIVES).then_some(out)
    }
}

/// Where one positive lands among negatives, ties broken uniformly at random (expectations).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Placement {
    /// P(rank ≤ 3), P(rank ≤ 10).
    pub hit3: f64,
    pub hit10: f64,
    /// Partial AUC over false-positive rates [0, 1%], divided by 1% (chance 0.005, perfect 1).
    pub pauc: f64,
}

pub fn place(positive: f32, negatives: &[f32]) -> Option<Placement> {
    if negatives.is_empty() {
        return None;
    }
    let (mut above, mut ties) = (0usize, 0usize);
    for &n in negatives {
        if n > positive {
            above += 1;
        } else if n == positive {
            ties += 1;
        }
    }
    // Ranks above + 1 ..= above + ties + 1, equally likely.
    let hit = |k: usize| (k.min(above + ties + 1).saturating_sub(above)) as f64 / (ties + 1) as f64;
    // The positive's false-positive rate, ties half; the ROC of one positive is a step there.
    const ALPHA: f64 = 0.01;
    let fpr = (above as f64 + ties as f64 / 2.0) / negatives.len() as f64;
    Some(Placement {
        hit3: hit(3),
        hit10: hit(10),
        pauc: (ALPHA - fpr).max(0.0) / ALPHA,
    })
}

/// AUC of one positive against its negatives: the share scored below it, ties half.
pub fn auc(positive: f32, negatives: &[f32]) -> Option<f64> {
    if negatives.is_empty() {
        return None;
    }
    let mut wins = 0.0;
    for &n in negatives {
        if positive > n {
            wins += 1.0;
        } else if positive == n {
            wins += 0.5;
        }
    }
    Some(wins / negatives.len() as f64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn auc_counts_ties_half() {
        assert_eq!(auc(1.0, &[0.0, 1.0, 2.0, f32::NEG_INFINITY]), Some(0.625));
        assert_eq!(auc(f32::NEG_INFINITY, &[f32::NEG_INFINITY]), Some(0.5));
        assert_eq!(auc(0.0, &[]), None);
    }

    #[test]
    fn placement_breaks_ties_evenly() {
        // Two negatives above, the positive tied with four: ranks 3..=7 equally likely.
        let negs = [5.0, 4.0, 1.0, 1.0, 1.0, 1.0, 0.0];
        let p = place(1.0, &negs).unwrap();
        assert!((p.hit3 - 0.2).abs() < 1e-12);
        assert_eq!(p.hit10, 1.0);
        assert_eq!(place(9.0, &[0.0; 200]).unwrap().pauc, 1.0);
        assert_eq!(place(-1.0, &[0.0; 200]).unwrap().pauc, 0.0);
        assert_eq!(place(-1.0, &[0.0; 200]).unwrap().hit10, 0.0);
        assert_eq!(place(0.0, &[]), None);
    }

    #[test]
    fn bands_are_ordered() {
        let years = [
            None,
            Some(1800),
            Some(1960),
            Some(2001),
            Some(2014),
            Some(2024),
        ];
        let bands: Vec<u8> = years.iter().map(|&y| year_band(y)).collect();
        assert!(bands.windows(2).all(|w| w[0] < w[1]));
    }
}
