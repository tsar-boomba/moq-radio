//! The station timeline every audio track is stamped on, so listeners can line tracks up.

use std::{
    sync::LazyLock,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

/// Groups on every track start at multiples of this on the timeline
pub const GROUP_MICROS: u64 = 250_000;

/// Every track is sent this long after its timestamps. Covers the slowest one, the radio mix
pub const PUBLISH_DELAY: Duration = Duration::from_millis(300);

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
