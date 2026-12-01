// Heartbeats so the publisher can count listeners, see src/listeners.rs

import type { Track } from '@moq/net';

export const LISTENERS_TRACK = 'listeners';

const HEARTBEAT_MS = 30_000;

/** Low bits are the beat count, high bits the id */
const BEAT_BITS = 20;
const BEAT_SPAN = 2 ** BEAT_BITS;

export async function heartbeat(track: Track.Consumer, priority: number, signal: AbortSignal) {
    const [id] = crypto.getRandomValues(new Uint32Array(1));
    for (let beat = 0; !signal.aborted; beat++) {
        const sequence = id * BEAT_SPAN + (beat % BEAT_SPAN);
        // always rejected
        await track
            .fetchGroup(sequence, { priority, signal })
            .then((group) => group.close())
            .catch(() => {});
        await sleep(HEARTBEAT_MS, signal);
    }
}

function sleep(ms: number, signal: AbortSignal): Promise<void> {
    return new Promise((resolve) => {
        const timer = setTimeout(resolve, ms);
        signal.addEventListener(
            'abort',
            () => {
                clearTimeout(timer);
                resolve();
            },
            { once: true },
        );
    });
}
