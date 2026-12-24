//! When the matcher runs (#610).
//!
//! One pass at a time, with a pause after each. The pause grows with the pass,
//! so a pass is running at most 1 / ([`PAUSE_PER_PASS`] + 1) of the time, and a
//! slow pass is never followed by catch-up passes.

use crate::matching::run_matching_algorithm;
use sqlx::PgPool;
use std::time::{Duration, Instant};

/// Pause between passes unless `MATCHING_INTERVAL_SECONDS` is set.
pub const DEFAULT_INTERVAL: Duration = Duration::from_secs(30);

/// The pause is at least this many times as long as the pass before it.
const PAUSE_PER_PASS: u32 = 20;

/// How often a summary of the passes is logged.
const SUMMARY_PERIOD: Duration = Duration::from_secs(60 * 60);

/// Run the matcher until the process ends.
pub async fn run(pool: PgPool, interval: Duration) {
    repeat(interval, || run_matching_algorithm(&pool)).await
}

/// How long to wait after a pass that took `took`.
fn pause_after(took: Duration, interval: Duration) -> Duration {
    took.saturating_mul(PAUSE_PER_PASS).max(interval)
}

/// Run `pass` forever, one at a time. A failed pass is logged and the next
/// one runs as usual.
async fn repeat<P, F>(interval: Duration, mut pass: P)
where
    P: FnMut() -> F,
    F: Future<Output = Result<i32, String>>,
{
    let mut summary = Summary::default();
    let mut summary_started = Instant::now();
    loop {
        let started = Instant::now();
        let result = pass().await;
        let took = started.elapsed();
        let pause = pause_after(took, interval);

        match result {
            Ok(changed) if changed > 0 || pause > interval => {
                tracing::info!(changed, ?took, ?pause, "matching pass");
            }
            Ok(changed) => tracing::debug!(changed, ?took, "matching pass"),
            Err(error) => tracing::error!(%error, ?took, ?pause, "matching pass failed"),
        }

        summary.add(took);
        if summary_started.elapsed() >= SUMMARY_PERIOD {
            let Summary { passes, max, .. } = summary;
            tracing::info!(passes, average = ?summary.average(), ?max, "matching passes");
            summary = Summary::default();
            summary_started = Instant::now();
        }

        tokio::time::sleep(pause).await;
    }
}

/// Durations of the passes since the last summary.
#[derive(Default)]
struct Summary {
    passes: u32,
    total: Duration,
    max: Duration,
}

impl Summary {
    fn add(&mut self, took: Duration) {
        self.passes += 1;
        self.total += took;
        self.max = self.max.max(took);
    }

    fn average(&self) -> Duration {
        self.total / self.passes.max(1)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    #[test]
    fn fast_passes_wait_for_the_interval() {
        assert_eq!(pause_after(ms(0), ms(30_000)), ms(30_000));
        assert_eq!(pause_after(ms(1_500), ms(30_000)), ms(30_000));
    }

    #[test]
    fn slow_passes_wait_20_times_as_long_as_they_took() {
        assert_eq!(pause_after(ms(1_501), ms(30_000)), ms(30_020));
        assert_eq!(pause_after(ms(30_000), ms(30_000)), ms(600_000));
        assert_eq!(pause_after(Duration::MAX, ms(30_000)), Duration::MAX);
    }

    #[test]
    fn summary_has_the_average_and_the_longest_pass() {
        let mut summary = Summary::default();
        for took in [ms(10), ms(40), ms(10)] {
            summary.add(took);
        }
        assert_eq!(summary.passes, 3);
        assert_eq!(summary.average(), ms(20));
        assert_eq!(summary.max, ms(40));
    }

    #[tokio::test]
    async fn slow_and_failed_passes_are_followed_by_a_pause() {
        // Every pass outlasts the 1 ms interval; the second one also fails.
        let took = ms(10);
        let (sender, mut starts) = tokio::sync::mpsc::unbounded_channel();
        let mut n = 0;
        let job = tokio::spawn(repeat(ms(1), move || {
            sender.send(Instant::now()).unwrap();
            n += 1;
            let result = if n == 2 {
                Err("broken".to_string())
            } else {
                Ok(0)
            };
            async move {
                tokio::time::sleep(took).await;
                result
            }
        }));

        let mut last = starts.recv().await.unwrap();
        for _ in 0..3 {
            let next = starts.recv().await.unwrap();
            let gap = next - last;
            assert!(gap >= took * 21, "next pass started after {gap:?}");
            last = next;
        }
        job.abort();
    }
}
