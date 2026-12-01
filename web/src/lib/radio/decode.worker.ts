// Decodes off the main thread, output goes straight to the worklet

import type { ToWorklet } from './output.worklet';
import { decodeTaf, decoderConfig, sameTaf, type Taf } from './taf';

export type ToDecoder =
    /** Sent once, first */
    | { type: 'init'; port: MessagePort }
    /** Starts with a TAF header if `first` */
    | { type: 'frame'; data: Uint8Array; timestamp: number; first: boolean }
    | { type: 'reset'; epoch: number };

export type FromDecoder = { type: 'codec'; taf: Taf };

// not in the DOM typings
const scope = self as unknown as {
    postMessage(msg: FromDecoder): void;
    addEventListener(type: 'message', listener: (e: MessageEvent<ToDecoder>) => void): void;
};

let worklet: MessagePort | undefined;
let decoder: AudioDecoder | undefined;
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

    // not configured until we get a header
    if (decoder?.state !== 'configured') return;
    decoder.decode(new EncodedAudioChunk({ type: 'key', timestamp, data }));
}

function configure(taf: Taf) {
    const config = decoderConfig(taf);
    if (!decoder || decoder.state === 'closed') {
        decoder = new AudioDecoder({
            output,
            error: (err) => {
                // closes on error, next header recreates it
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
