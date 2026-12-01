//! The station timeline every audio track is stamped on, so listeners can line tracks up.

use std::{
    sync::LazyLock,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

/// Groups on every track start at multiples of this on the timeline
pub const GROUP_MICROS: u64 = 250_000;

/// Slack for scheduling jitter on top of each stage's own delay
const MARGIN: Duration = Duration::from_millis(30);

/// Length of a radio mix slot
const MIX_SLOT: Duration = Duration::from_millis(20);

/// How far behind the timeline the publisher works
#[derive(Debug, Clone, Copy)]
pub struct Delays {
    /// The radio mixes this far behind, so the voice for each slot has arrived
    pub mix: Duration,
    /// Every track goes out this long after its timestamps so listeners can switch between them.
    /// Covers the slowest, the radio mix
    pub publish: Duration,
}

impl Delays {
    /// `voice` is how long voice takes to arrive after its timestamps, if there's a voice track
    pub fn new(voice: Option<Duration>) -> Self {
        let mix = voice.unwrap_or_default() + MARGIN;
        Self {
            mix,
            publish: mix + MIX_SLOT + MARGIN,
        }
    }
}

/// Unix µs. `Timestamp::now()` is anchored at 2020 with a random offset so can't use that
pub fn now_micros() -> eyre::Result<u64> {
    static ANCHOR: LazyLock<(Instant, SystemTime)> =
        LazyLock::new(|| (Instant::now(), SystemTime::now()));
    let (instant, system) = *ANCHOR;
    Ok((system + instant.elapsed())
        .duration_since(UNIX_EPOCH)?
        .as_micros()
        .try_into()?)
}

/// Which group slot a frame at `micros` belongs to
pub fn group_slot(micros: u64) -> u64 {
    micros / GROUP_MICROS
}
