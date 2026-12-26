//! How long transcription is likely to take, learned from successful runs.
use serde::{Deserialize, Serialize};

/// One observation: audio length X and transcription time Y, in milliseconds.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Point {
    pub x: f64,
    pub y: f64,
}

/// The fitted line y = slope*x + intercept.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Fit {
    pub slope: f64,
    pub intercept: f64,
    pub n: usize,
    pub outliers: usize,
    pub r2: f64,
    pub ok: bool,
}

impl Fit {
    pub fn describe(&self) -> String {
        if !self.ok {
            return "no data yet".into();
        }
        let mut s = format!("t = {:.3}*audio + {:.0}ms   |   n={}", self.slope, self.intercept, self.n);
        if self.outliers > 0 {
            s += &format!("   |   {} outlier(s) removed", self.outliers);
        }
        if self.n >= 2 {
            s += &format!("   |   r2={:.2}", self.r2);
        }
        s
    }
}

/// Least squares with iterative 2.5 sigma outlier rejection, ported from the stt CLI.
pub fn fit_points(points: &[Point]) -> Fit {
    let pts: Vec<Point> = points.iter().copied().filter(|p| p.x > 0.0 && p.y > 0.0 && !p.x.is_nan() && !p.y.is_nan()).collect();
    if pts.is_empty() {
        return Fit::default();
    }
    if pts.len() == 1 {
        return Fit { slope: pts[0].y / pts[0].x, n: 1, ok: true, ..Default::default() };
    }
    let mut work = pts.clone();
    for _ in 0..5 {
        if work.len() <= 3 {
            break;
        }
        let f = ols(&work);
        let (mean, std) = residual_stats(&work, &f);
        if std == 0.0 {
            break;
        }
        let mut kept = Vec::with_capacity(work.len());
        let mut removed = 0;
        for p in &work {
            let r = p.y - (f.slope * p.x + f.intercept);
            if (r - mean).abs() > 2.5 * std {
                removed += 1;
            } else {
                kept.push(*p);
            }
        }
        if removed == 0 || kept.len() < 2 {
            break;
        }
        work = kept;
    }
    let mut f = ols(&work);
    if f.slope <= 0.0 {
        let (sx, sy) = work.iter().fold((0.0, 0.0), |(sx, sy), p| (sx + p.x, sy + p.y));
        if sx > 0.0 {
            f = Fit { slope: sy / sx, n: work.len(), ..Default::default() };
        }
    }
    f.n = work.len();
    f.outliers = pts.len() - work.len();
    f.r2 = r_squared(&work, &f);
    f.ok = true;
    f
}

fn ols(pts: &[Point]) -> Fit {
    let n = pts.len() as f64;
    let (mut sx, mut sy, mut sxx, mut sxy) = (0.0, 0.0, 0.0, 0.0);
    for p in pts {
        sx += p.x;
        sy += p.y;
        sxx += p.x * p.x;
        sxy += p.x * p.y;
    }
    let (a11, a12, a21, a22) = (n, sx, sx, sxx);
    let (b1, b2) = (sy, sxy);
    let det = a11 * a22 - a12 * a21;
    if det.abs() < 1e-9 {
        return Fit { intercept: sy / n, n: pts.len(), ..Default::default() };
    }
    let intercept = (b1 * a22 - a12 * b2) / det;
    let slope = (a11 * b2 - b1 * a21) / det;
    Fit { slope, intercept, n: pts.len(), ..Default::default() }
}

fn residual_stats(pts: &[Point], f: &Fit) -> (f64, f64) {
    if pts.is_empty() {
        return (0.0, 0.0);
    }
    let rs: Vec<f64> = pts.iter().map(|p| p.y - (f.slope * p.x + f.intercept)).collect();
    let mean = rs.iter().sum::<f64>() / rs.len() as f64;
    let std = (rs.iter().map(|r| (r - mean) * (r - mean)).sum::<f64>() / rs.len() as f64).sqrt();
    (mean, std)
}

fn r_squared(pts: &[Point], f: &Fit) -> f64 {
    if pts.len() < 2 {
        return 0.0;
    }
    let mean_y = pts.iter().map(|p| p.y).sum::<f64>() / pts.len() as f64;
    let mut ss_res = 0.0;
    let mut ss_tot = 0.0;
    for p in pts {
        let pred = f.slope * p.x + f.intercept;
        ss_res += (p.y - pred) * (p.y - pred);
        ss_tot += (p.y - mean_y) * (p.y - mean_y);
    }
    if ss_tot == 0.0 {
        0.0
    } else {
        1.0 - ss_res / ss_tot
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn fits_a_line_and_rejects_an_outlier() {
        let pts: Vec<Point> = [(1000.0, 240.0), (2000.0, 390.0), (3000.0, 540.0), (4000.0, 690.0), (5000.0, 840.0), (6000.0, 5000.0), (7000.0, 1140.0), (8000.0, 1290.0)]
            .iter()
            .map(|&(x, y)| Point { x, y })
            .collect();
        let f = fit_points(&pts);
        assert!(f.ok);
        assert_eq!(f.n, 7);
        assert_eq!(f.outliers, 1);
        assert!((f.slope - 0.15).abs() < 0.001);
        assert!((f.intercept - 90.0).abs() < 0.1);
        assert!(f.r2 > 0.999);
    }
    #[test]
    fn one_point_goes_through_the_origin() {
        let f = fit_points(&[Point { x: 2000.0, y: 100.0 }]);
        assert!(f.ok && (f.slope - 0.05).abs() < 1e-9 && f.n == 1);
    }
    #[test]
    fn no_points_means_no_estimate() {
        assert!(!fit_points(&[]).ok);
    }
}
