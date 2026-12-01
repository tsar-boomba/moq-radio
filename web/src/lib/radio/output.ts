// Plays decoded audio through an AudioWorklet (see output.worklet.ts), which buffers it,
// resamples it to the device rate and corrects clock drift on the audio thread. The audio
// itself comes straight from the decoder worker (see decoder.ts); this side sets up the graph
// and relays control messages and stats.

import type { ToWorklet, WorkletStats } from './output.worklet';
// oxlint-disable-next-line import/default -- a Vite import: the bundled worklet's URL, not the module
import workletUrl from './output.worklet.ts?worker&url';

export class AudioOutput {
    readonly ctx: AudioContext;
    readonly #gain: GainNode;
    /**
     * A silent, looping media element played alongside the graph. Browsers only count media
     * elements as "playing media", so this is what gets the page OS media controls and Media
     * Session. The actual audio goes straight to `ctx.destination`: routing it through the
     * element (via a MediaStream) puts it on a second clock, and Chrome's drift correction
     * between the two is audible as pitch wobble and crackles while they settle.
     */
    readonly #anchor: HTMLAudioElement;
    #node?: AudioWorkletNode;
    /** Resolves once the worklet is loaded; connect the decoder after this. */
    readonly ready: Promise<void>;

    /** Seconds of audio buffered ahead of the playhead. */
    buffered = 0;
    underruns = 0;
    dropped = 0;
    /** Drift correction: playback speed relative to normal, e.g. 1.0005. */
    rate = 1;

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
            node.port.addEventListener('message', (e: MessageEvent<WorkletStats>) => {
                this.buffered = e.data.buffered;
                this.underruns = e.data.underruns;
                this.dropped = e.data.dropped;
                this.rate = e.data.rate;
            });
            node.port.start();
            node.connect(this.#gain);
            this.#node = node;
        });
    }

    /** Starts the silent media element. Call within a user gesture, or the browser may refuse. */
    play(): Promise<void> {
        return this.#anchor.play();
    }

    set volume(v: number) {
        this.#gain.gain.value = v;
    }

    /** Lets the worklet take audio from `port` (the decoder worker's end of a channel). */
    connect(port: MessagePort) {
        this.#post({ type: 'port', port }, [port]);
    }

    /** Drops everything buffered; from now on only audio tagged with `epoch` plays. */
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

/**
 * Length of the silent clip. Chrome may treat media under about 5 seconds as a one-off sound and
 * give it no media controls, so keep it well past that.
 */
const SILENCE_S = 10;
const SILENCE_RATE = 8000;

let silence: string | undefined;

/** Object URL of a silent 8-bit mono WAV, made once and reused. */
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
