// Decodes music frames off the main thread. Encoded frames come from the main thread; decoded
// audio goes straight to the output worklet over a MessagePort, never touching the main thread.

import type { ToWorklet } from './output.worklet';
import { decodeTaf, decoderConfig, sameTaf, type Taf } from './taf';

export type ToDecoder =
    /** The port to the output worklet. Sent once, first. */
    | { type: 'init'; port: MessagePort }
    /** A music frame. `data` starts with a TAF header when `first` is set. */
    | { type: 'frame'; data: Uint8Array; timestamp: number; first: boolean }
    /** Drop decoder state; audio decoded from here on is tagged with `epoch`. */
    | { type: 'reset'; epoch: number };

export type FromDecoder = { type: 'codec'; taf: Taf };

// The DedicatedWorkerGlobalScope isn't in the DOM typings.
const scope = self as unknown as {
    postMessage(msg: FromDecoder): void;
    addEventListener(type: 'message', listener: (e: MessageEvent<ToDecoder>) => void): void;
};

let worklet: MessagePort | undefined;
let decoder: AudioDecoder | undefined;
/** TAF header the decoder is configured for. */
let configured: Uint8Array | undefined;
let epoch = 0;

scope.addEventListener('message', ({ data: msg }) => {
    switch (msg.type) {
        case 'init':
            worklet = msg.port;
            break;
        case 'frame':
            decode(msg.data, msg.timestamp, msg.first);
            break;
        case 'reset':
            epoch = msg.epoch;
            configured = undefined;
            if (decoder?.state === 'configured') decoder.reset();
            break;
    }
});

function decode(payload: Uint8Array, timestamp: number, first: boolean) {
    let data = payload;
    if (first) {
        const taf = decodeTaf(payload);
        const header = payload.subarray(0, taf.length);
        if (!configured || !sameTaf(header, configured) || decoder?.state !== 'configured') {
            configure(taf);
            configured = header.slice();
        }
        data = payload.subarray(taf.length);
    }

    // Until a group with a header has configured us, there is nothing to decode with.
    if (decoder?.state !== 'configured') return;
    decoder.decode(new EncodedAudioChunk({ type: 'key', timestamp, data }));
}

function configure(taf: Taf) {
    const config = decoderConfig(taf);
    if (!decoder || decoder.state === 'closed') {
        decoder = new AudioDecoder({
            output,
            error: (err) => {
                // The decoder closes itself on error; the next header recreates it.
                console.warn('audio decoder error', err);
                configured = undefined;
            },
        });
    }
    decoder.configure(config);
    console.info('configured decoder', config);
    // oxlint-disable-next-line unicorn/require-post-message-target-origin -- a worker scope, which has no target origin
    scope.postMessage({ type: 'codec', taf });
}

/** Hands decoded audio to the worklet as planar samples. */
function output(audio: AudioData) {
    try {
        if (!worklet) return;
        const channels: Float32Array[] = [];
        for (let ch = 0; ch < audio.numberOfChannels; ch++) {
            const plane = new Float32Array(audio.numberOfFrames);
            audio.copyTo(plane, { planeIndex: ch, format: 'f32-planar' });
            channels.push(plane);
        }
        const msg: ToWorklet = { type: 'audio', epoch, sampleRate: audio.sampleRate, channels };
        worklet.postMessage(
            msg,
            channels.map((c) => c.buffer),
        );
    } finally {
        audio.close();
    }
}
