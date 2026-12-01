// Decodes off the main thread, output goes straight to the worklet. One decoder per source, so
// a track can be switched to while the old one still plays.

import type { ToWorklet } from './output.worklet';
import { decodeTaf, decoderConfig, sameTaf, type Taf } from './taf';

export type ToDecoder =
    /** Sent once, first */
    | { type: 'init'; port: MessagePort }
    /** Starts with a TAF header if `first` */
    | { type: 'frame'; source: number; data: Uint8Array; timestamp: number; first: boolean }
    /** Done with a source */
    | { type: 'close'; source: number }
    /** Drops every source */
    | { type: 'reset'; epoch: number };

export type FromDecoder = { type: 'codec'; source: number; taf: Taf };

// not in the DOM typings
const scope = self as unknown as {
    postMessage(msg: FromDecoder): void;
    addEventListener(type: 'message', listener: (e: MessageEvent<ToDecoder>) => void): void;
};

/**
 * Decoders time their output by counting samples from the first chunk, so a jump in input
 * timestamps (a dropped group, stale cache then live) has to restart the decoder
 */
const MAX_STEP_US = 200_000;

interface Source {
    decoder?: AudioDecoder;
    configured?: Uint8Array;
    config?: AudioDecoderConfig;
    /** Previous chunk's timestamp */
    last?: number;
}

let worklet: MessagePort | undefined;
const sources = new Map<number, Source>();
let epoch = 0;

scope.addEventListener('message', ({ data: msg }) => {
    switch (msg.type) {
        case 'init':
            worklet = msg.port;
            break;
        case 'frame': {
            let source = sources.get(msg.source);
            if (!source) sources.set(msg.source, (source = {}));
            decode(msg.source, source, msg.data, msg.timestamp, msg.first);
            break;
        }
        case 'close':
            close(msg.source);
            break;
        case 'reset':
            epoch = msg.epoch;
            for (const id of sources.keys()) close(id);
            break;
    }
});

function close(id: number) {
    const decoder = sources.get(id)?.decoder;
    if (decoder && decoder.state !== 'closed') decoder.close();
    sources.delete(id);
}

function decode(
    id: number,
    source: Source,
    payload: Uint8Array,
    timestamp: number,
    first: boolean,
) {
    let data = payload;
    if (first) {
        const taf = decodeTaf(payload);
        const header = payload.subarray(0, taf.length);
        if (
            !source.configured ||
            !sameTaf(header, source.configured) ||
            source.decoder?.state !== 'configured'
        ) {
            configure(id, source, taf);
            source.configured = header.slice();
        }
        data = payload.subarray(taf.length);
    }

    // not configured until we get a header
    const decoder = source.decoder;
    if (decoder?.state !== 'configured' || !source.config) return;
    if (source.last !== undefined && Math.abs(timestamp - source.last) > MAX_STEP_US) {
        decoder.reset();
        decoder.configure(source.config);
    }
    source.last = timestamp;
    decoder.decode(new EncodedAudioChunk({ type: 'key', timestamp, data }));
}

function configure(id: number, source: Source, taf: Taf) {
    const config = decoderConfig(taf);
    if (!source.decoder || source.decoder.state === 'closed') {
        const decoderEpoch = epoch;
        source.decoder = new AudioDecoder({
            output: (audio) => output(id, decoderEpoch, audio),
            error: (err) => {
                // closes on error, next header recreates it
                console.warn('audio decoder error', err);
                source.configured = undefined;
            },
        });
    }
    source.decoder.configure(config);
    source.config = config;
    console.info('configured decoder', config);
    // oxlint-disable-next-line unicorn/require-post-message-target-origin -- a worker scope, which has no target origin
    scope.postMessage({ type: 'codec', source: id, taf });
}

function output(source: number, decoderEpoch: number, audio: AudioData) {
    try {
        if (!worklet) return;
        const channels: Float32Array[] = [];
        for (let ch = 0; ch < audio.numberOfChannels; ch++) {
            const plane = new Float32Array(audio.numberOfFrames);
            audio.copyTo(plane, { planeIndex: ch, format: 'f32-planar' });
            channels.push(plane);
        }
        const msg: ToWorklet = {
            type: 'audio',
            epoch: decoderEpoch,
            source,
            sampleRate: audio.sampleRate,
            timestamp: audio.timestamp,
            channels,
        };
        worklet.postMessage(
            msg,
            channels.map((c) => c.buffer),
        );
    } finally {
        audio.close();
    }
}
