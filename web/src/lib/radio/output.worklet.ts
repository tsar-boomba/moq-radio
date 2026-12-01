// Audio output processor: runs on the audio rendering thread.
//
// Decoded audio arrives as planar chunks at the song's own sample rate and goes into a ring
// buffer. Each render quantum reads from it through one windowed-sinc resampler, so the stream
// stays continuous across chunks and sample-rate changes are handled in one place. The resampler
// also corrects clock drift between the publisher and this device: it plays a hair faster or
// slower (at most MAX_RATE_ADJUST) to hold the buffer at its target level, instead of dropping
// or re-buffering audio when the two clocks slowly drift apart.

// The AudioWorkletGlobalScope isn't in the DOM typings.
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
    /** Decoded audio, planar. Ignored unless `epoch` matches the last reset's. */
    | { type: 'audio'; epoch: number; sampleRate: number; channels: Float32Array[] }
    /** Drop everything buffered. Audio from before the reset may still be in flight from the
     * decoder, so from here on only audio tagged with `epoch` is played. */
    | { type: 'reset'; epoch: number }
    /** Another port to take messages from: the decoder worker's, so audio skips the main thread. */
    | { type: 'port'; port: MessagePort };

export interface WorkletStats {
    type: 'stats';
    /** Seconds of audio buffered ahead of the playhead. */
    buffered: number;
    underruns: number;
    dropped: number;
    /** Current drift correction: playback speed relative to normal, e.g. 1.0005. */
    rate: number;
}

/** Audio buffered before playback starts, and again after an underrun. Also the target level. */
const PREBUFFER_S = 0.4;

/** Chunks that would take the buffer past this are dropped: a cap on latency. */
const MAX_BUFFER_S = 1.0;

/** Largest drift correction; 0.2% is about 3.5 cents of pitch, far below what's audible. */
const MAX_RATE_ADJUST = 0.002;

/** Drift correction per second of buffer error: 0.1s over target plays 0.1% faster. */
const RATE_GAIN = 0.01;

/** Time constant of the smoothed buffer level drift correction steers by, in seconds. */
const LEVEL_SMOOTHING_S = 2;

const STATS_INTERVAL_S = 0.25;

/** Ring buffer capacity in samples per channel; a power of two. ~5.4s at 48kHz. */
const CAPACITY = 1 << 18;
const MASK = CAPACITY - 1;

/** Sinc kernel half-width in samples; the kernel spans 2 * HALF taps. */
const HALF = 16;
const TAPS = 2 * HALF;
/** Kernel phases tabulated between two samples; others are interpolated. */
const PHASES = 256;

/**
 * Windowed-sinc kernels, by cutoff. Row `p` holds the taps for a read position `p / PHASES`
 * past a sample, for the samples `HALF - 1` before it through `HALF` after it.
 */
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
        // Unity gain at every phase, so the resampler adds no ripple of its own.
        for (let t = 0; t < TAPS; t++) table[p * TAPS + t] /= sum;
    }
    kernels.set(cutoff, table);
    return table;
}

/** Where the samples written from `at` on switch to `rate`. */
interface RateMark {
    at: number;
    rate: number;
}

class OutputProcessor extends AudioWorkletProcessor {
    readonly #left = new Float32Array(CAPACITY);
    readonly #right = new Float32Array(CAPACITY);
    /** Samples written so far; an absolute index into the stream. */
    #written = 0;
    /** Read position in the stream, in source samples; fractional. */
    #read = 0;
    #marks: RateMark[] = [];
    #playing = false;
    #epoch = 0;
    /** The resampling kernel for {@link #tableRate}. */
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

    /** The source rate at the read position. */
    get #sourceRate(): number {
        while (this.#marks.length > 1 && this.#marks[1].at <= this.#read) this.#marks.shift();
        return this.#marks[0]?.rate ?? sampleRate;
    }

    /** Seconds buffered ahead of the read position. */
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
            // Nothing is playing yet, so a backlog beyond the prebuffer (from joining, or a burst
            // after a stall) can be skipped without a sound: start at the target level.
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
        // Otherwise the outputs stay silent (they start zeroed).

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
        // Steer toward the target level by the smoothed level, so arrival jitter doesn't wobble
        // the rate. Faster when there's too much buffered, slower when too little.
        const alpha = frames / (LEVEL_SMOOTHING_S * sampleRate);
        this.#level += alpha * (this.#buffered - this.#level);
        const adjust = (this.#level - PREBUFFER_S) * RATE_GAIN;
        this.#rate = 1 + Math.max(-MAX_RATE_ADJUST, Math.min(MAX_RATE_ADJUST, adjust));

        for (let n = 0; n < frames; n++) {
            const source = this.#sourceRate;
            const i = Math.floor(this.#read);
            if (i + HALF >= this.#written) {
                // Ran dry: silence for the rest of this quantum, then prebuffer again.
                this.#underruns++;
                this.#playing = false;
                return;
            }

            if (source !== this.#tableRate) {
                // Below unity when downsampling, so nothing above the output's Nyquist aliases.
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
