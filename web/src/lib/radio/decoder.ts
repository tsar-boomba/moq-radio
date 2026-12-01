// Main thread handle for decode.worker.ts

import type { FromDecoder, ToDecoder } from './decode.worker';
import type { AudioOutput } from './output';
import type { Taf } from './taf';

export class Decoder {
    readonly #worker: Worker;

    /** `output` must be ready */
    constructor(output: AudioOutput, onCodec: (source: number, taf: Taf) => void) {
        this.#worker = new Worker(new URL('./decode.worker.ts', import.meta.url), {
            type: 'module',
        });
        this.#worker.addEventListener('message', (e: MessageEvent<FromDecoder>) => {
            if (e.data.type === 'codec') onCodec(e.data.source, e.data.taf);
        });
        this.#worker.addEventListener('error', (e) => console.error('decoder worker failed', e));

        const channel = new MessageChannel();
        output.connect(channel.port1);
        this.#post({ type: 'init', port: channel.port2 }, [channel.port2]);
    }

    decode(source: number, payload: Uint8Array, timestamp: number, first: boolean) {
        // copy, payloads are shared and this gets transferred
        const data = payload.slice();
        this.#post({ type: 'frame', source, data, timestamp, first }, [data.buffer]);
    }

    /** Done with a source */
    closeSource(source: number) {
        this.#post({ type: 'close', source });
    }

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
