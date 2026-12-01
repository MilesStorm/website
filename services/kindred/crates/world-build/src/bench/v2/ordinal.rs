//! Ordinal calibration for T(n) (07-engine-v2.md §5): a method's score `s` becomes a
//! probability for each verdict band through a cumulative logit,
//! `P(band <= k) = sigma(theta_k - a s)`, k = 1..3, fitted by maximum likelihood. Fitting the
//! map for every method puts them on one footing: T(n) then compares information, not scales.

use nalgebra::{Matrix4, Vector4};

use taste::sigmoid;

/// One scored future rating: the score and the band (0 not for me, 1 okay, 2 liked, 3 loved).
#[derive(Clone, Copy, Debug)]
pub struct Obs {
    pub s: f64,
    pub band: u8,
}

/// The map's parameters: slope `a` and ordered cut points.
#[derive(Clone, Copy, Debug)]
pub struct Calibration {
    pub a: f64,
    pub theta: [f64; 3],
}

/// Unconstrained parameters: (a, theta_1, ln(theta_2 - theta_1), ln(theta_3 - theta_2)).
fn unpack(x: &Vector4<f64>) -> Calibration {
    let t1 = x[1];
    let t2 = t1 + x[2].exp();
    let t3 = t2 + x[3].exp();
    Calibration {
        a: x[0],
        theta: [t1, t2, t3],
    }
}

impl Calibration {
    /// `P(band | s)`, floored so one wrong certainty costs a large finite amount.
    pub fn p(&self, o: Obs) -> f64 {
        let f = |k: usize| -> f64 {
            match k {
                0 => 0.0,
                4 => 1.0,
                k => sigmoid(self.theta[k - 1] - self.a * o.s),
            }
        };
        let b = o.band as usize;
        (f(b + 1) - f(b)).max(1e-12)
    }

    /// Mean log-likelihood and its gradient in the unconstrained parameters.
    fn ll_grad(x: &Vector4<f64>, obs: &[Obs]) -> (f64, Vector4<f64>) {
        let c = unpack(x);
        let (e2, e3) = (x[2].exp(), x[3].exp());
        let mut ll = 0.0;
        let mut g = Vector4::zeros();
        for &o in obs {
            let b = o.band as usize;
            // F and its density at the band's upper (b + 1) and lower (b) cut.
            let at = |k: usize| -> (f64, f64) {
                match k {
                    0 => (0.0, 0.0),
                    4 => (1.0, 0.0),
                    k => {
                        let f = sigmoid(c.theta[k - 1] - c.a * o.s);
                        (f, f * (1.0 - f))
                    }
                }
            };
            let (fu, du) = at(b + 1);
            let (fl, dl) = at(b);
            let p = (fu - fl).max(1e-12);
            ll += p.ln();
            // d ln p / d theta_k for the cuts involved, then the chain to x.
            let mut dtheta = [0.0; 3];
            if b + 1 <= 3 {
                dtheta[b] += du / p;
            }
            if b >= 1 {
                dtheta[b - 1] -= dl / p;
            }
            g[0] += o.s * (dl - du) / p;
            g[1] += dtheta[0] + dtheta[1] + dtheta[2];
            g[2] += e2 * (dtheta[1] + dtheta[2]);
            g[3] += e3 * dtheta[2];
        }
        let n = obs.len().max(1) as f64;
        (ll / n, g / n)
    }

    /// Maximum likelihood by Newton's method (Hessian by central differences of the analytic
    /// gradient) with step halving.
    pub fn fit(obs: &[Obs]) -> Calibration {
        let mut x = Vector4::new(1.0, -1.0, 0.0, 0.0);
        let (mut ll, mut g) = Self::ll_grad(&x, obs);
        for _ in 0..50 {
            if g.amax() < 1e-9 {
                break;
            }
            let h = 1e-5;
            let mut hess = Matrix4::zeros();
            for i in 0..4 {
                let mut up = x;
                up[i] += h;
                let mut down = x;
                down[i] -= h;
                let col = (Self::ll_grad(&up, obs).1 - Self::ll_grad(&down, obs).1) / (2.0 * h);
                hess.set_column(i, &col);
            }
            let hess = (hess + hess.transpose()) * 0.5;
            // Ascent direction: -H^-1 g when H is negative definite, the gradient otherwise.
            let step = (-hess)
                .cholesky()
                .map(|c| c.solve(&g))
                .unwrap_or_else(|| g);
            let mut t = 1.0;
            let mut moved = false;
            for _ in 0..40 {
                let next = x + step * t;
                let (next_ll, next_g) = Self::ll_grad(&next, obs);
                if next_ll >= ll {
                    x = next;
                    ll = next_ll;
                    g = next_g;
                    moved = true;
                    break;
                }
                t *= 0.5;
            }
            if !moved {
                break;
            }
        }
        unpack(&x)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rand::{Rng as _, SeedableRng as _};

    #[test]
    fn recovers_a_planted_map() {
        let truth = Calibration {
            a: 1.7,
            theta: [-1.0, 0.2, 1.5],
        };
        let mut rng = rand_chacha::ChaCha8Rng::seed_from_u64(7);
        let obs: Vec<Obs> = (0..40_000)
            .map(|_| {
                let s: f64 = rng.random_range(-2.0..2.0);
                let u: f64 = rng.random();
                let mut band = 0u8;
                let mut acc = 0.0;
                for b in 0..4u8 {
                    acc += truth.p(Obs { s, band: b });
                    if u < acc {
                        band = b;
                        break;
                    }
                    band = 3;
                }
                Obs { s, band }
            })
            .collect();
        let fitted = Calibration::fit(&obs);
        assert!((fitted.a - truth.a).abs() < 0.08, "{fitted:?}");
        for (f, t) in fitted.theta.iter().zip(truth.theta) {
            assert!((f - t).abs() < 0.08, "{fitted:?}");
        }
        let total: f64 = (0..4).map(|b| fitted.p(Obs { s: 0.3, band: b })).sum();
        assert!((total - 1.0).abs() < 1e-9);
    }
}
