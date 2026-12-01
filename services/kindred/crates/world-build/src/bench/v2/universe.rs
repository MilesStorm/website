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
    /// Index into `series_names`; `u32::MAX` without a series.
    pub series: Vec<u32>,
    /// Per year band, its works by ascending popularity.
    by_band: HashMap<u8, Vec<u32>>,
    /// Each work's position in its band's list.
    pos: Vec<u32>,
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
             LEFT JOIN (SELECT work, min(series_key) AS series_key FROM work_series GROUP BY work) s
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
            by_band: HashMap::new(),
            pos: Vec::new(),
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
    pub fn negatives(&self, positive: u32, read: &HashSet<u32>, rng: &mut impl rand::Rng) -> Vec<u32> {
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
    fn bands_are_ordered() {
        let years = [None, Some(1800), Some(1960), Some(2001), Some(2014), Some(2024)];
        let bands: Vec<u8> = years.iter().map(|&y| year_band(y)).collect();
        assert!(bands.windows(2).all(|w| w[0] < w[1]));
    }
}
