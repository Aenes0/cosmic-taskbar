//! Latency of the interactions the shell promises to keep fast (preview, menu, start, click): the
//! newest samples of each are kept, and the 95th percentile goes into the `latencias` report.

use std::collections::VecDeque;
use std::time::Duration;

use serde::{Deserialize, Serialize};

/// Samples kept per interaction (the newest).
pub const KEEP: usize = 512;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Interaction {
    Preview,
    Menu,
    Start,
    Click,
}

impl Interaction {
    const ALL: [Interaction; 4] = [Self::Preview, Self::Menu, Self::Start, Self::Click];

    /// The name the report (and the Task 48 budget) uses.
    pub fn name(self) -> &'static str {
        match self {
            Self::Preview => "previa",
            Self::Menu => "menu",
            Self::Start => "iniciar",
            Self::Click => "clique",
        }
    }

    fn slot(self) -> usize {
        match self {
            Self::Preview => 0,
            Self::Menu => 1,
            Self::Start => 2,
            Self::Click => 3,
        }
    }
}

#[derive(Default)]
pub struct Recorder {
    samples: [VecDeque<Duration>; 4],
}

impl Recorder {
    /// Adds one sample; past [`KEEP`] the oldest goes.
    pub fn record(&mut self, what: Interaction, took: Duration) {
        let queue = &mut self.samples[what.slot()];
        if queue.len() == KEEP {
            queue.pop_front();
        }
        queue.push_back(took);
    }

    /// Forgets every sample.
    pub fn clear(&mut self) {
        for queue in &mut self.samples {
            queue.clear();
        }
    }

    /// Nearest rank: the ceil(0.95 * n)-th smallest sample; `None` without samples.
    pub fn p95(&self, what: Interaction) -> Option<Duration> {
        let mut sorted: Vec<Duration> = self.samples[what.slot()].iter().copied().collect();
        if sorted.is_empty() {
            return None;
        }
        sorted.sort_unstable();
        let rank = (95 * sorted.len()).div_ceil(100);
        Some(sorted[rank - 1])
    }

    pub fn count(&self, what: Interaction) -> usize {
        self.samples[what.slot()].len()
    }

    /// One `<name> n=<n> p95_ms=<x>` line per interaction (`-` without samples), then `perdidos=<n>`.
    pub fn report(&self, lost: u64) -> String {
        let mut lines: Vec<String> = Interaction::ALL
            .iter()
            .map(|&what| {
                let p95 = self
                    .p95(what)
                    .map_or_else(|| "-".to_owned(), |d| d.as_millis().to_string());
                format!("{} n={} p95_ms={p95}", what.name(), self.count(what))
            })
            .collect();
        lines.push(format!("perdidos={lost}"));
        lines.join("\n")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    #[test]
    fn p95_of_one_to_a_hundred_ms_is_ninety_five() {
        let mut rec = Recorder::default();
        for n in 1..=100 {
            rec.record(Interaction::Menu, ms(n));
        }
        assert_eq!(rec.p95(Interaction::Menu), Some(ms(95)));
        assert_eq!(rec.count(Interaction::Menu), 100);
        assert_eq!(rec.count(Interaction::Click), 0);
    }

    #[test]
    fn only_the_newest_are_kept() {
        let mut rec = Recorder::default();
        for n in 1..=600 {
            rec.record(Interaction::Preview, ms(n));
        }
        assert_eq!(rec.count(Interaction::Preview), KEEP);
        assert_eq!(KEEP, 512);
        // 1..=88 left: the 512 kept are 89..=600, so the smallest is 89 ms and p95 is the 487th.
        assert_eq!(rec.p95(Interaction::Preview), Some(ms(89 + 486)));
    }

    #[test]
    fn clearing_forgets_every_sample() {
        let mut rec = Recorder::default();
        rec.record(Interaction::Preview, ms(10));
        rec.record(Interaction::Preview, ms(20));
        rec.record(Interaction::Click, ms(30));
        rec.clear();
        for what in Interaction::ALL {
            assert_eq!(rec.count(what), 0, "{}", what.name());
            assert_eq!(rec.p95(what), None, "{}", what.name());
        }
    }

    #[test]
    fn no_samples_no_p95() {
        let rec = Recorder::default();
        assert_eq!(rec.p95(Interaction::Start), None);
        assert_eq!(rec.count(Interaction::Start), 0);
    }

    #[test]
    fn the_report_names_each_interaction_and_the_lost_count() {
        let mut rec = Recorder::default();
        for n in 1..=100 {
            rec.record(Interaction::Preview, ms(n));
        }
        rec.record(Interaction::Click, ms(42));
        assert_eq!(
            rec.report(7),
            "previa n=100 p95_ms=95\nmenu n=0 p95_ms=-\niniciar n=0 p95_ms=-\nclique n=1 p95_ms=42\nperdidos=7"
        );
    }
}
