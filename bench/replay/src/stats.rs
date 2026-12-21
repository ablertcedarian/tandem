//! Percentile summaries. Nearest-rank on the sorted sample, so a p99 is always a value that was
//! actually observed (no interpolation between two runs that never happened).

use std::time::Duration;

use serde::Serialize;

#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub struct Summary {
    pub count: usize,
    pub p50_us: f64,
    pub p99_us: f64,
    pub max_us: f64,
}

impl Summary {
    /// `None` for an empty sample: a percentile of nothing is not zero.
    pub fn of(samples: &[Duration]) -> Option<Self> {
        let mut us: Vec<f64> = samples.iter().map(|d| d.as_secs_f64() * 1e6).collect();
        us.sort_by(f64::total_cmp);
        Some(Self {
            count: us.len(),
            p50_us: nearest_rank(&us, 0.50)?,
            p99_us: nearest_rank(&us, 0.99)?,
            max_us: *us.last()?,
        })
    }
}

/// The smallest value with at least `q` of the sample at or below it.
pub fn nearest_rank(sorted: &[f64], q: f64) -> Option<f64> {
    let rank = (q * sorted.len() as f64).ceil() as usize;
    sorted.get(rank.clamp(1, sorted.len().max(1)) - 1).copied()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nearest_rank_matches_the_textbook_definition() {
        let s: Vec<f64> = (1..=100).map(f64::from).collect();
        assert_eq!(nearest_rank(&s, 0.50), Some(50.0));
        assert_eq!(nearest_rank(&s, 0.99), Some(99.0));
        assert_eq!(nearest_rank(&s, 1.0), Some(100.0));
        assert_eq!(nearest_rank(&[7.0], 0.99), Some(7.0));
        assert_eq!(nearest_rank(&[], 0.5), None);
    }

    #[test]
    fn summary_sorts_and_converts() {
        let ms = |n| Duration::from_millis(n);
        let s = Summary::of(&[ms(3), ms(1), ms(2)]).unwrap();
        assert_eq!(
            (s.count, s.p50_us, s.p99_us, s.max_us),
            (3, 2000.0, 3000.0, 3000.0)
        );
        assert_eq!(Summary::of(&[]), None);
    }
}
