// Measures arrival jitter. Frames are stamped with the publisher's wall clock, so lateness is
// arrival - timestamp relative to the window's minimum (the clock offset cancels out).

const WINDOW_MS = 10_000;

/** Bigger jumps mean the publisher resynced or restarted, so history is dropped */
const DISCONTINUITY_MS = 2_000;

export interface JitterStats {
    samples: number;
    /** ms late compared to the earliest frame */
    p50: number;
    p95: number;
    p99: number;
    max: number;
    /** p95 by position in group, NaN if too few samples */
    byPosition: number[];
    /** One-way delay in ms, only accurate if the clocks agree */
    minDelay: number;
}

interface Sample {
    /** Unix ms */
    at: number;
    delay: number;
    position: number;
}

const MIN_POSITION_SAMPLES = 10;

export class JitterMeter {
    #samples: Sample[] = [];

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

function percentile(sorted: number[], q: number): number {
    if (!sorted.length) return NaN;
    return sorted[Math.min(sorted.length - 1, Math.floor(q * sorted.length))];
}
