// Reads tracks that carry one current value (song metadata, cover art) rather than a stream.
// Mirrors src/latest.rs. Only subscribes, fetched groups get cached by the relay and go stale.

import { Time, type Group, type Track } from '@moq/net';

export interface FollowOptions {
    /** Delivery priority relative to the session's other subscriptions; higher goes first. */
    priority: number;
    signal: AbortSignal;
}

/**
 * Calls `onValue` with the frames of the track's current value, then of each new one, until
 * `signal` aborts. Empty groups (the publisher has no value yet) are skipped.
 */
export async function followLatest(
    track: Track.Consumer,
    { priority, signal }: FollowOptions,
    onValue: (frames: Uint8Array[]) => void,
) {
    const deliver = async (group: Group.Consumer) => {
        const frames = await readAll(group);
        if (frames.length && !signal.aborted) onValue(frames);
    };

    // Only the newest value matters, so skip any group a newer one has superseded.
    const sub = track.subscribe({ maxAge: Time.Milli(0), priority });
    signal.addEventListener('abort', () => sub.close(), { once: true });
    for (;;) {
        const group = await sub.recvGroup().catch(() => undefined);
        if (!group || signal.aborted) return;
        await deliver(group).catch((err) => console.debug(`skipping ${track.name} group`, err));
    }
}

async function readAll(group: Group.Consumer): Promise<Uint8Array[]> {
    try {
        const frames: Uint8Array[] = [];
        for (;;) {
            const frame = await group.readFrame();
            if (!frame) return frames;
            frames.push(frame.payload);
        }
    } finally {
        group.close();
    }
}
