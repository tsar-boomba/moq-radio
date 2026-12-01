// Sets up the output worklet (see output.worklet.ts), audio comes straight from the decoder worker

import type { FromWorklet, ToWorklet } from './output.worklet';
// oxlint-disable-next-line import/default -- a Vite import: the bundled worklet's URL, not the module
import workletUrl from './output.worklet.ts?worker&url';

export class AudioOutput {
    readonly ctx: AudioContext;
    readonly #gain: GainNode;
    /**
     * Silent media element so we get OS media controls. Routing the real audio through it
     * causes pitch wobble and crackles in Chrome.
     */
    readonly #anchor: HTMLAudioElement;
    #node?: AudioWorkletNode;
    /** Connect the decoder after this */
    readonly ready: Promise<void>;

    buffered = 0;
    underruns = 0;
    dropped = 0;
    rate = 1;
    /** Last stats from the worklet, for debugging */
    last?: FromWorklet;
    /** Called when the worklet starts playing a source */
    onSwitched?: (source: number) => void;

    constructor(ctx: AudioContext) {
        this.ctx = ctx;
        this.#gain = ctx.createGain();
        this.#gain.connect(ctx.destination);
        this.#anchor = new Audio(silenceUrl());
        this.#anchor.loop = true;

        this.ready = ctx.audioWorklet.addModule(workletUrl).then(() => {
            const node = new AudioWorkletNode(ctx, 'radio-output', {
                numberOfInputs: 0,
                outputChannelCount: [2],
            });
            node.port.addEventListener('message', (e: MessageEvent<FromWorklet>) => {
                const msg = e.data;
                if (msg.type === 'switched') {
                    this.onSwitched?.(msg.source);
                    return;
                }
                this.last = msg;
                this.buffered = msg.buffered;
                this.underruns = msg.underruns;
                this.dropped = msg.dropped;
                this.rate = msg.rate;
            });
            node.port.start();
            node.connect(this.#gain);
            this.#node = node;
        });
    }

    /** Call within a user gesture */
    play(): Promise<void> {
        return this.#anchor.play();
    }

    set volume(v: number) {
        this.#gain.gain.value = v;
    }

    connect(port: MessagePort) {
        this.#post({ type: 'port', port }, [port]);
    }

    reset(epoch: number) {
        this.#post({ type: 'reset', epoch });
    }

    close() {
        this.#node?.port.close();
        this.#node?.disconnect();
        this.#gain.disconnect();
        this.#anchor.pause();
        this.#anchor.removeAttribute('src');
        this.#anchor.load();
    }

    #post(msg: ToWorklet, transfer: Transferable[] = []) {
        this.#node?.port.postMessage(msg, transfer);
    }
}

/** Chrome gives no media controls to clips under ~5s */
const SILENCE_S = 10;
const SILENCE_RATE = 8000;

let silence: string | undefined;

function silenceUrl(): string {
    if (silence) return silence;

    const samples = SILENCE_S * SILENCE_RATE;
    const wav = new Uint8Array(44 + samples);
    const view = new DataView(wav.buffer);
    const ascii = (offset: number, text: string) => {
        for (let i = 0; i < text.length; i++) wav[offset + i] = text.charCodeAt(i);
    };
    ascii(0, 'RIFF');
    view.setUint32(4, 36 + samples, true);
    ascii(8, 'WAVE');
    ascii(12, 'fmt ');
    view.setUint32(16, 16, true); // fmt chunk size
    view.setUint16(20, 1, true); // PCM
    view.setUint16(22, 1, true); // mono
    view.setUint32(24, SILENCE_RATE, true); // sample rate
    view.setUint32(28, SILENCE_RATE, true); // byte rate
    view.setUint16(32, 1, true); // block align
    view.setUint16(34, 8, true); // bits per sample
    ascii(36, 'data');
    view.setUint32(40, samples, true);
    wav.fill(128, 44); // unsigned 8-bit silence

    silence = URL.createObjectURL(new Blob([wav], { type: 'audio/wav' }));
    return silence;
}
