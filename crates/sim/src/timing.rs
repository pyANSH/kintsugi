//! How long things take. Two sets: one to watch, one to hunt with.
use crate::op::{Micros, Pace};
use kintsugi_core::engine::Millis;
use kintsugi_core::raft::Index;
use kintsugi_core::rng::Rng;

const MS: Micros = 1_000;
const SECOND: Micros = 1_000 * MS;

/// A pair is a range to draw from.
#[derive(Clone, Copy, Debug)]
pub struct Timing {
    pub tick: Micros,
    pub election_ticks: u32,
    pub heartbeat_ticks: u32,
    pub latency: (Micros, Micros),
    /// Latency of the unlucky messages under `NetFaults::slow_ppm`.
    pub slow_latency: (Micros, Micros),
    pub fsync: (Micros, Micros),

    /// A request without an answer is repeated after this long.
    pub request_timeout: Micros,
    /// Pause before asking somebody else who the leader is.
    pub redirect_wait: Micros,
    /// An idle worker asks for work this often.
    pub rest: (Micros, Micros),
    pub lease_ms: Millis,
    pub beat: Micros,
    /// Workers differ in what they can run, and may ask for the run they had last by name.
    pub picky: bool,
    /// A service call without an answer is given up after this long.
    pub call_timeout: Micros,
    /// First pause after a failed attempt; doubles up to 16 times this.
    pub retry_ms: Millis,

    /// A client looks at some run this often.
    pub look: (Micros, Micros),
    /// How long a person thinks about an approval.
    pub approve: (Micros, Micros),
    pub first_submit: Micros,
    pub submit_gap: (Micros, Micros),

    /// Largest number of entries in one message.
    pub max_batch: usize,
    /// The log is compacted when it holds this many applied entries.
    pub compact_after: Index,
    /// Replicas are compared at every multiple of this index.
    pub digest_every: Index,
    /// With all faults gone, something has to get done at least this often until all runs have ended. A step that fails
    /// again and again, for which nobody is to blame, needs a while until it gives up.
    pub patience: Micros,
}

impl Timing {
    pub fn of(pace: Pace) -> Timing {
        match pace {
            Pace::Lab => Timing {
                tick: 100 * MS,
                election_ticks: 12,
                heartbeat_ticks: 4,
                latency: (90 * MS, 220 * MS),
                slow_latency: (600 * MS, 6 * SECOND),
                fsync: (30 * MS, 90 * MS),
                request_timeout: 1_300 * MS,
                redirect_wait: 350 * MS,
                rest: (900 * MS, 1_500 * MS),
                lease_ms: 5_000,
                beat: 1_600 * MS,
                picky: false,
                call_timeout: 4_500 * MS,
                retry_ms: 1_500,
                look: (2 * SECOND, 4 * SECOND),
                approve: (3 * SECOND, 8 * SECOND),
                first_submit: 4 * SECOND,
                submit_gap: (3 * SECOND, 8 * SECOND),
                max_batch: 32,
                compact_after: 80,
                digest_every: 1,
                patience: 180 * SECOND,
            },
            Pace::Fast => Timing {
                tick: 10 * MS,
                election_ticks: 15,
                heartbeat_ticks: 5,
                latency: (300, 3 * MS),
                slow_latency: (5 * MS, 1_500 * MS),
                fsync: (200, 2 * MS),
                request_timeout: 80 * MS,
                redirect_wait: 15 * MS,
                rest: (10 * MS, 40 * MS),
                lease_ms: 1_000,
                beat: 300 * MS,
                picky: true,
                call_timeout: 450 * MS,
                retry_ms: 50,
                look: (10 * MS, 60 * MS),
                approve: (100 * MS, 1_500 * MS),
                first_submit: 250 * MS,
                submit_gap: (0, 250 * MS),
                max_batch: 32,
                compact_after: 60,
                digest_every: 16,
                patience: 20 * SECOND,
            },
        }
    }

    /// Hunting looks for trouble at the seams, so every universe has its own.
    pub fn vary(&mut self, pace: Pace, rng: &mut Rng) {
        if pace == Pace::Fast {
            self.latency.1 = [3, 10, 30][rng.range(0, 3) as usize] * MS;
            self.max_batch = 1 << rng.range(0, 6);
            self.compact_after = rng.range(10, 120);
        }
    }

    /// Services think in real time. The lab stretches short calls so that they can be seen, and hunting
    /// shortens all of them to fit more history into a second.
    pub fn thinking(&self, real: Micros) -> Micros {
        if self.tick >= 100 * MS {
            real * 4 / 3 + 470 * MS
        } else {
            real / 5
        }
    }

    /// Pause before attempt `attempt + 1`.
    pub fn backoff_ms(&self, attempt: u32) -> Millis {
        self.retry_ms << attempt.saturating_sub(1).min(4)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agents::PATIENT;

    #[test]
    fn a_step_may_use_up_its_attempts_before_the_run_counts_as_stuck() {
        for pace in [Pace::Lab, Pace::Fast] {
            let timing = Timing::of(pace);
            let pauses: Millis = (1..PATIENT).map(|attempt| timing.backoff_ms(attempt)).sum();
            let attempt = timing.rest.1 + 2 * timing.request_timeout + timing.call_timeout;
            let longest = pauses * MS + Micros::from(PATIENT) * attempt;
            assert!(longest < timing.patience, "{pace:?}: {longest}");
        }
    }
}
