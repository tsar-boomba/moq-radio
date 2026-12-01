// Measures how unevenly music frames arrive, to size the jitter buffer from data rather than a
// guess.
//
// The publisher stamps each frame with its wall-clock send time, on a clock that runs through
// song changes. So for each frame, arrival minus timestamp is the one-way delay plus a fixed
// offset between the two clocks. The offset is unknown, but it cancels out in the spread: a
// frame's delay above the window's minimum is how late it was compared with the luckiest frame,
// which is what a jitter buffer has to absorb.

/** How much history the stats cover. */
const WINDOW_MS = 10_000;

/**
 * A delay change bigger than this isn't jitter: the publisher's clock resynced (after a stall)
 * or the broadcast restarted. History from before it is dropped.
 */
const DISCONTINUITY_MS = 2_000;

export interface JitterStats {
    /** Frames in the window. */
    samples: number;
    /**
     * How late frames arrived compared with the earliest-arriving frame in the window, in ms:
     * median, 95th, 99th percentile, and the worst.
     */
    p50: number;
    p95: number;
    p99: number;
    max: number;
    /**
     * p95 by a frame's position in its group: entry 0 is group starts (each opens a new stream),
     * entry 1 the second frames, and so on. Shows whether lateness builds up within a group.
     * NaN for positions with too few samples.
     */
    byPosition: number[];
    /**
     * Smallest arrival-minus-timestamp in the window, in ms: the one-way delay, if the publisher's
     * and this device's clocks agree. They're usually NTP-synced, but can be tens of ms apart.
     */
    minDelay: number;
}

interface Sample {
    /** Arrival, ms since the epoch. */
    at: number;
    /** Arrival minus timestamp, ms. */
    delay: number;
    /** Position in its group, from 0. */
    position: number;
}

/** Fewest samples a position needs to get a percentile in `byPosition`. */
const MIN_POSITION_SAMPLES = 10;

export class JitterMeter {
    #samples: Sample[] = [];

    /** Records a frame stamped `timestampMicros`, at `position` in its group, arriving now. */
    record(timestampMicros: number, position: number) {
        const at = performance.timeOrigin + performance.now();
        const delay = at - timestampMicros / 1000;

        const last = this.#samples.at(-1);
        if (last && Math.abs(delay - last.delay) > DISCONTINUITY_MS) this.#samples = [];

        this.#samples.push({ at, delay, position });
        const cutoff = at - WINDOW_MS;
        let old = 0;
        while (old < this.#samples.length && this.#samples[old].at < cutoff) old++;
        if (old) this.#samples.splice(0, old);
    }

    reset() {
        this.#samples = [];
    }

    stats(): JitterStats | undefined {
        if (!this.#samples.length) return undefined;

        const minDelay = Math.min(...this.#samples.map((s) => s.delay));
        const late = this.#samples.map((s) => s.delay - minDelay).toSorted((a, b) => a - b);
        const byPosition: number[][] = [];
        for (const s of this.#samples) (byPosition[s.position] ??= []).push(s.delay - minDelay);

        return {
            samples: late.length,
            p50: percentile(late, 0.5),
            p95: percentile(late, 0.95),
            p99: percentile(late, 0.99),
            max: late.at(-1)!,
            byPosition: Array.from(byPosition, (atPosition = []) =>
                atPosition.length < MIN_POSITION_SAMPLES
                    ? NaN
                    : percentile(
                          atPosition.toSorted((a, b) => a - b),
                          0.95,
                      ),
            ),
            minDelay,
        };
    }
}

/** The `q` quantile of ascending `sorted`, or NaN if it's empty. */
function percentile(sorted: number[], q: number): number {
    if (!sorted.length) return NaN;
    return sorted[Math.min(sorted.length - 1, Math.floor(q * sorted.length))];
}
