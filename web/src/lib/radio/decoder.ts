// Main-thread handle on the decoder worker (decode.worker.ts). Forwards encoded music frames to
// it; the worker sends decoded audio straight to the output worklet.

import type { FromDecoder, ToDecoder } from './decode.worker';
import type { AudioOutput } from './output';
import type { Taf } from './taf';

export class Decoder {
    readonly #worker: Worker;

    /** `output` must be ready. `onCodec` is called whenever the stream's format changes. */
    constructor(output: AudioOutput, onCodec: (taf: Taf) => void) {
        this.#worker = new Worker(new URL('./decode.worker.ts', import.meta.url), {
            type: 'module',
        });
        this.#worker.addEventListener('message', (e: MessageEvent<FromDecoder>) => {
            if (e.data.type === 'codec') onCodec(e.data.taf);
        });
        this.#worker.addEventListener('error', (e) => console.error('decoder worker failed', e));

        const channel = new MessageChannel();
        output.connect(channel.port1);
        this.#post({ type: 'init', port: channel.port2 }, [channel.port2]);
    }

    /** `payload` starts with a TAF header when `first` is set. */
    decode(payload: Uint8Array, timestamp: number, first: boolean) {
        // Copy: frame payloads are shared with other readers, and this one is transferred.
        const data = payload.slice();
        this.#post({ type: 'frame', data, timestamp, first }, [data.buffer]);
    }

    /** Drops decoder state; audio decoded from now on is tagged with `epoch`. */
    reset(epoch: number) {
        this.#post({ type: 'reset', epoch });
    }

    close() {
        this.#worker.terminate();
    }

    #post(msg: ToDecoder, transfer: Transferable[] = []) {
        this.#worker.postMessage(msg, transfer);
    }
}
