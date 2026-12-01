// Audio output worklet. Decoded audio goes into a ring buffer and is read out through a sinc
// resampler, which also nudges the rate to correct clock drift.

// not in the DOM typings
declare const sampleRate: number;
declare class AudioWorkletProcessor {
    readonly port: MessagePort;
}
declare function registerProcessor(
    name: string,
    processor: new () => AudioWorkletProcessor & {
        process(inputs: Float32Array[][], outputs: Float32Array[][]): boolean;
    },
): void;

export type ToWorklet =
    /** Planar, dropped unless `epoch` matches */
    | { type: 'audio'; epoch: number; sampleRate: number; channels: Float32Array[] }
    /** Drop everything buffered */
    | { type: 'reset'; epoch: number }
    /** Decoder worker's port */
    | { type: 'port'; port: MessagePort };

export interface WorkletStats {
    type: 'stats';
    /** Seconds */
    buffered: number;
    underruns: number;
    dropped: number;
    /** e.g. 1.0005 */
    rate: number;
}

/** Also the target buffer level */
const PREBUFFER_S = 0.4;

/** Chunks past this get dropped */
const MAX_BUFFER_S = 1.0;

/** 0.2% is ~3.5 cents, not audible */
const MAX_RATE_ADJUST = 0.002;

/** 0.1s over target plays 0.1% faster */
const RATE_GAIN = 0.01;

const LEVEL_SMOOTHING_S = 2;

const STATS_INTERVAL_S = 0.25;

/** Power of two, ~5.4s at 48kHz */
const CAPACITY = 1 << 18;
const MASK = CAPACITY - 1;

const HALF = 16;
const TAPS = 2 * HALF;
const PHASES = 256;

/** Sinc kernels by cutoff, row `p` is the taps for position `p / PHASES` */
const kernels = new Map<number, Float32Array>();

function kernel(cutoff: number): Float32Array {
    let table = kernels.get(cutoff);
    if (table) return table;

    table = new Float32Array((PHASES + 1) * TAPS);
    for (let p = 0; p <= PHASES; p++) {
        const frac = p / PHASES;
        let sum = 0;
        for (let t = 0; t < TAPS; t++) {
            const x = t - (HALF - 1) - frac;
            const sinc = x === 0 ? 1 : Math.sin(Math.PI * cutoff * x) / (Math.PI * cutoff * x);
            // Blackman window over [-HALF, HALF].
            const w =
                0.42 +
                0.5 * Math.cos((Math.PI * x) / HALF) +
                0.08 * Math.cos((2 * Math.PI * x) / HALF);
            const v = Math.abs(x) >= HALF ? 0 : sinc * w;
            table[p * TAPS + t] = v;
            sum += v;
        }
        // normalize to unity gain
        for (let t = 0; t < TAPS; t++) table[p * TAPS + t] /= sum;
    }
    kernels.set(cutoff, table);
    return table;
}

interface RateMark {
    at: number;
    rate: number;
}

class OutputProcessor extends AudioWorkletProcessor {
    readonly #left = new Float32Array(CAPACITY);
    readonly #right = new Float32Array(CAPACITY);
    #written = 0;
    /** Fractional */
    #read = 0;
    #marks: RateMark[] = [];
    #playing = false;
    #epoch = 0;
    #table = kernel(1);
    #tableRate = sampleRate;

    #level = PREBUFFER_S;
    #rate = 1;
    #underruns = 0;
    #dropped = 0;
    #sinceStats = 0;

    constructor() {
        super();
        this.#listen(this.port);
    }

    #listen(port: MessagePort) {
        port.addEventListener('message', (e: MessageEvent<ToWorklet>) => this.#receive(e.data));
        port.start();
    }

    #receive(msg: ToWorklet) {
        switch (msg.type) {
            case 'audio':
                if (msg.epoch === this.#epoch) this.#write(msg.sampleRate, msg.channels);
                break;
            case 'reset':
                this.#epoch = msg.epoch;
                this.#reset();
                break;
            case 'port':
                this.#listen(msg.port);
                break;
        }
    }

    get #sourceRate(): number {
        while (this.#marks.length > 1 && this.#marks[1].at <= this.#read) this.#marks.shift();
        return this.#marks[0]?.rate ?? sampleRate;
    }

    get #buffered(): number {
        return Math.max(0, this.#written - this.#read) / this.#sourceRate;
    }

    #write(rate: number, channels: Float32Array[]) {
        const frames = channels[0]?.length ?? 0;
        if (!frames) return;
        if (this.#playing && this.#buffered + frames / rate > MAX_BUFFER_S) {
            this.#dropped++;
            return;
        }

        if (this.#marks.at(-1)?.rate !== rate) this.#marks.push({ at: this.#written, rate });
        const left = channels[0];
        const right = channels[1] ?? left; // mono plays on both
        for (let i = 0; i < frames; i++) {
            const at = (this.#written + i) & MASK;
            this.#left[at] = left[i];
            this.#right[at] = right[i];
        }
        this.#written += frames;

        if (!this.#playing && this.#buffered >= PREBUFFER_S) {
            // not playing yet so skip any extra backlog
            this.#read = Math.max(this.#read, this.#written - PREBUFFER_S * this.#sourceRate);
            this.#level = PREBUFFER_S;
            this.#playing = true;
        }
    }

    #reset() {
        this.#left.fill(0);
        this.#right.fill(0);
        this.#written = 0;
        this.#read = 0;
        this.#marks = [];
        this.#playing = false;
        this.#level = PREBUFFER_S;
        this.#rate = 1;
    }

    process(_inputs: Float32Array[][], outputs: Float32Array[][]): boolean {
        const [outL, outR] = outputs[0];
        const frames = outL.length;

        if (this.#playing) this.#render(outL, outR ?? outL, frames);

        this.#sinceStats += frames;
        if (this.#sinceStats >= STATS_INTERVAL_S * sampleRate) {
            this.#sinceStats = 0;
            const stats: WorkletStats = {
                type: 'stats',
                buffered: this.#buffered,
                underruns: this.#underruns,
                dropped: this.#dropped,
                rate: this.#rate,
            };
            // oxlint-disable-next-line unicorn/require-post-message-target-origin -- a MessagePort, which has no target origin
            this.port.postMessage(stats);
        }
        return true;
    }

    #render(outL: Float32Array, outR: Float32Array, frames: number) {
        // steer by the smoothed level so jitter doesn't wobble the rate
        const alpha = frames / (LEVEL_SMOOTHING_S * sampleRate);
        this.#level += alpha * (this.#buffered - this.#level);
        const adjust = (this.#level - PREBUFFER_S) * RATE_GAIN;
        this.#rate = 1 + Math.max(-MAX_RATE_ADJUST, Math.min(MAX_RATE_ADJUST, adjust));

        for (let n = 0; n < frames; n++) {
            const source = this.#sourceRate;
            const i = Math.floor(this.#read);
            if (i + HALF >= this.#written) {
                // ran dry, prebuffer again
                this.#underruns++;
                this.#playing = false;
                return;
            }

            if (source !== this.#tableRate) {
                // lower cutoff when downsampling to avoid aliasing
                this.#table = kernel(Math.min(1, sampleRate / source));
                this.#tableRate = source;
            }
            const table = this.#table;
            const pos = (this.#read - i) * PHASES;
            const p = Math.floor(pos);
            const blend = pos - p;
            const a = p * TAPS;
            const b = a + TAPS;

            let l = 0;
            let r = 0;
            const first = i - (HALF - 1);
            for (let t = 0; t < TAPS; t++) {
                const k = table[a + t] + blend * (table[b + t] - table[a + t]);
                const at = (first + t) & MASK;
                l += this.#left[at] * k;
                r += this.#right[at] * k;
            }
            outL[n] = l;
            outR[n] = r;

            this.#read += (source / sampleRate) * this.#rate;
        }
    }
}

registerProcessor('radio-output', OutputProcessor);
