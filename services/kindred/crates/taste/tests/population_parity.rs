//! The Rust population scorer against the trainer's PyTorch formula (07-engine-v2.md §4: parity
//! within 1e-4). The fixture is written by services/kindred/train/parity.py from trained
//! parameters and seeded synthetic books.

use serde::Deserialize;
use taste::Verdict;
use taste::population::{Anchor, Params, score};

#[derive(Deserialize)]
struct Book {
    t: Vec<f32>,
    e: Option<Vec<f32>>,
    craft: f32,
}

#[derive(Deserialize)]
struct Reader {
    /// (book, verdict level, reads since)
    anchors: Vec<(usize, usize, usize)>,
    scores: Vec<f64>,
}

#[derive(Deserialize)]
struct Fixture {
    params: serde_json::Value,
    books: Vec<Book>,
    readers: Vec<Reader>,
}

const LEVELS: [Verdict; 4] = [
    Verdict::NotForMe,
    Verdict::Okay,
    Verdict::Liked,
    Verdict::Loved,
];

#[test]
fn matches_pytorch_within_1e_4() {
    let f: Fixture = serde_json::from_str(include_str!("../../../fixtures/population-parity.json"))
        .expect("fixture");
    let p = Params::from_json(&serde_json::to_vec(&f.params).unwrap()).expect("params");
    let z: Vec<Vec<f32>> = f
        .books
        .iter()
        .map(|b| p.project(&b.t, b.e.as_deref()))
        .collect();
    let mut worst = 0f64;
    for r in &f.readers {
        let anchors: Vec<Anchor> = r
            .anchors
            .iter()
            .map(|&(b, level, since)| Anchor {
                z: &z[b],
                w: p.weight(LEVELS[level], since),
            })
            .collect();
        for (i, &want) in r.scores.iter().enumerate() {
            let got = score(&p, &anchors, &z[i], f.books[i].craft);
            worst = worst.max((f64::from(got) - want).abs());
        }
    }
    assert!(worst <= 1e-4, "largest difference {worst}");
}
