// Latest-value tracks, mirrors src/latest.rs. Only subscribes, fetched groups get cached by the
// relay and go stale.

import { Time, type Group, type Track } from '@moq/net';

export interface FollowOptions {
    priority: number;
    signal: AbortSignal;
}

/** Calls `onValue` with the current value and each new one */
export async function followLatest(
    track: Track.Consumer,
    { priority, signal }: FollowOptions,
    onValue: (frames: Uint8Array[]) => void,
) {
    const deliver = async (group: Group.Consumer) => {
        const frames = await readAll(group);
        if (frames.length && !signal.aborted) onValue(frames);
    };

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
