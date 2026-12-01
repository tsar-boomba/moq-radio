// Audio output worklet. Decoded audio goes into a ring buffer per source (track) and is read out
// through a sinc resampler, which also nudges the rate to correct clock drift. Switching tracks
// crossfades to the new source at the same timeline position once it has audio there.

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
    /** Planar, dropped unless `epoch` matches. `timestamp` is µs on the station timeline */
    | {
          type: 'audio';
          epoch: number;
          source: number;
          sampleRate: number;
          timestamp: number;
          channels: Float32Array[];
      }
    /** Drop everything buffered */
    | { type: 'reset'; epoch: number }
    /** Decoder worker's port */
    | { type: 'port'; port: MessagePort };

export type FromWorklet =
    | {
          type: 'stats';
          /** Seconds */
          buffered: number;
          underruns: number;
          dropped: number;
          /** e.g. 1.0005 */
          rate: number;
          /** µs on the timeline being played */
          playhead?: number;
          /** Timeline µs the source being switched to has buffered */
          next?: { source: number; first?: number; last?: number };
      }
    /** Now playing `source`, the old one can go */
    | { type: 'switched'; source: number };

/** Also the target buffer level */
const PREBUFFER_S = 0.4;

/** Chunks past this get dropped */
const MAX_BUFFER_S = 1.0;

/** New source needs this much past the playhead before switching to it */
const SWITCH_MIN_S = 0.3;
const CROSSFADE_S = 0.05;

/** 0.2% is ~3.5 cents, not audible */
const MAX_RATE_ADJUST = 0.002;

/** 0.1s over target plays 0.1% faster */
const RATE_GAIN = 0.01;

const LEVEL_SMOOTHING_S = 2;

const STATS_INTERVAL_S = 0.25;

/** Power of two, ~5.4s at 48kHz */
const CAPACITY = 1 << 18;
const MASK = CAPACITY - 1;

const HALF = 32;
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

/** A chunk's start: its index in the buffer, rate and timestamp (µs) */
interface Mark {
    at: number;
    rate: number;
    ts: number;
}

/** One track's audio */
class Source {
    readonly #left = new Float32Array(CAPACITY);
    readonly #right = new Float32Array(CAPACITY);
    /** -1 when unused */
    id = -1;
    written = 0;
    /** Fractional */
    read = 0;
    #marks: Mark[] = [];
    #table = kernel(1);
    #tableRate = sampleRate;
    /** The sample `next` read */
    l = 0;
    r = 0;

    reset(id: number) {
        this.id = id;
        this.#left.fill(0);
        this.#right.fill(0);
        this.written = 0;
        this.read = 0;
        this.#marks = [];
    }

    write(rate: number, ts: number, channels: Float32Array[]) {
        const frames = channels[0].length;
        this.#marks.push({ at: this.written, rate, ts });
        const left = channels[0];
        const right = channels[1] ?? left; // mono plays on both
        for (let i = 0; i < frames; i++) {
            const at = (this.written + i) & MASK;
            this.#left[at] = left[i];
            this.#right[at] = right[i];
        }
        this.written += frames;
        // never more than the ring holds, matters for a source waiting to be switched to
        this.read = Math.max(this.read, this.written - CAPACITY / 2);
    }

    /** Mark covering the read position */
    get #mark(): Mark | undefined {
        while (this.#marks.length > 1 && this.#marks[1].at <= this.read) this.#marks.shift();
        return this.#marks[0];
    }

    get rate(): number {
        return this.#mark?.rate ?? sampleRate;
    }

    /** Seconds */
    get buffered(): number {
        return Math.max(0, this.written - this.read) / this.rate;
    }

    /** µs at the read position */
    get timestamp(): number | undefined {
        const m = this.#mark;
        return m && m.ts + ((this.read - m.at) / m.rate) * 1e6;
    }

    /** Timeline µs of the first and last audio buffered */
    get range(): { first?: number; last?: number } {
        const first = this.#marks[0];
        const last = this.#marks.at(-1);
        return {
            first:
                first && first.ts + ((Math.max(this.read, first.at) - first.at) / first.rate) * 1e6,
            last: last && last.ts + ((this.written - last.at) / last.rate) * 1e6,
        };
    }

    /** Buffer index of `ts`, if it's buffered */
    indexOf(ts: number): number | undefined {
        for (let k = this.#marks.length - 1; k >= 0; k--) {
            const m = this.#marks[k];
            if (m.ts > ts) continue;
            const end = this.#marks[k + 1]?.at ?? this.written;
            const index = m.at + ((ts - m.ts) * m.rate) / 1e6;
            return index < end ? index : undefined;
        }
        return undefined;
    }

    /** Reads a sample into `l` and `r` and moves on, false if out of audio */
    next(speed: number): boolean {
        const source = this.rate;
        const i = Math.floor(this.read);
        if (i + HALF >= this.written) return false;

        if (source !== this.#tableRate) {
            // lower cutoff when downsampling to avoid aliasing
            this.#table = kernel(0.97 * Math.min(1, sampleRate / source));
            this.#tableRate = source;
        }
        const table = this.#table;
        const pos = (this.read - i) * PHASES;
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
        this.l = l;
        this.r = r;
        this.read += (source / sampleRate) * speed;
        return true;
    }
}

class OutputProcessor extends AudioWorkletProcessor {
    #current = new Source();
    /** Being switched to */
    #next?: Source;
    #spare = new Source();
    /** Crossfade progress 0 to 1, -1 when not fading */
    #fade = -1;
    #playing = false;
    #epoch = 0;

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
                if (msg.epoch === this.#epoch && msg.channels[0]?.length)
                    this.#write(msg.source, msg.sampleRate, msg.timestamp, msg.channels);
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

    #write(id: number, rate: number, ts: number, channels: Float32Array[]) {
        // ids only go up, so anything older is from a source we've moved on from
        const newest = Math.max(this.#current.id, this.#next?.id ?? -1);
        if (id !== this.#current.id && id < newest) return;

        if (id !== this.#current.id) {
            if (this.#current.id !== -1 && this.#playing) {
                // switching, buffer it until it can be faded to
                if (this.#next?.id !== id) {
                    this.#next = this.#spare;
                    this.#next.reset(id);
                    this.#fade = -1;
                }
                this.#next.write(rate, ts, channels);
                return;
            }
            // nothing playing, just start on it
            this.#current.reset(id);
            this.#next = undefined;
            this.#post({ type: 'switched', source: id });
        }

        const current = this.#current;
        const frames = channels[0].length;
        if (this.#playing && current.buffered + frames / rate > MAX_BUFFER_S) {
            this.#dropped++;
            return;
        }
        current.write(rate, ts, channels);

        if (!this.#playing && current.buffered >= PREBUFFER_S) {
            // not playing yet so skip any extra backlog
            current.read = Math.max(current.read, current.written - PREBUFFER_S * current.rate);
            this.#level = PREBUFFER_S;
            this.#playing = true;
        }
    }

    #reset() {
        this.#current.reset(-1);
        this.#next = undefined;
        this.#fade = -1;
        this.#playing = false;
        this.#level = PREBUFFER_S;
        this.#rate = 1;
    }

    /** Makes the source being switched to the current one */
    #promote() {
        const next = this.#next;
        if (!next) return;
        this.#spare = this.#current;
        this.#spare.id = -1;
        this.#current = next;
        this.#next = undefined;
        this.#fade = -1;
        this.#post({ type: 'switched', source: next.id });
    }

    #post(msg: FromWorklet) {
        // oxlint-disable-next-line unicorn/require-post-message-target-origin -- a MessagePort, which has no target origin
        this.port.postMessage(msg);
    }

    process(_inputs: Float32Array[][], outputs: Float32Array[][]): boolean {
        const [outL, outR] = outputs[0];
        const frames = outL.length;

        if (this.#playing) this.#render(outL, outR ?? outL, frames);

        this.#sinceStats += frames;
        if (this.#sinceStats >= STATS_INTERVAL_S * sampleRate) {
            this.#sinceStats = 0;
            this.#post({
                type: 'stats',
                buffered: this.#current.buffered,
                underruns: this.#underruns,
                dropped: this.#dropped,
                rate: this.#rate,
                playhead: this.#playing ? this.#current.timestamp : undefined,
                next: this.#next && { source: this.#next.id, ...this.#next.range },
            });
        }
        return true;
    }

    #render(outL: Float32Array, outR: Float32Array, frames: number) {
        const current = this.#current;
        // steer by the smoothed level so jitter doesn't wobble the rate
        const alpha = frames / (LEVEL_SMOOTHING_S * sampleRate);
        this.#level += alpha * (current.buffered - this.#level);
        const adjust = (this.#level - PREBUFFER_S) * RATE_GAIN;
        this.#rate = 1 + Math.max(-MAX_RATE_ADJUST, Math.min(MAX_RATE_ADJUST, adjust));

        const next = this.#next;
        if (next && this.#fade < 0) {
            // start fading once the new source has audio where we're at
            const ts = current.timestamp;
            const index = ts === undefined ? undefined : next.indexOf(ts);
            if (index !== undefined && (next.written - index) / next.rate >= SWITCH_MIN_S) {
                next.read = index;
                this.#fade = 0;
            }
        }

        const step = 1 / (CROSSFADE_S * sampleRate);
        for (let n = 0; n < frames; n++) {
            if (!current.next(this.#rate)) {
                // ran dry, prebuffer again (on the new source if switching)
                this.#underruns++;
                this.#playing = false;
                this.#promote();
                return;
            }
            let l = current.l;
            let r = current.r;
            if (this.#fade >= 0 && next) {
                if (!next.next(this.#rate)) {
                    this.#promote();
                    return;
                }
                const f = this.#fade;
                l = l * (1 - f) + next.l * f;
                r = r * (1 - f) + next.r * f;
                this.#fade += step;
                if (this.#fade >= 1) {
                    outL[n] = next.l;
                    outR[n] = next.r;
                    this.#promote();
                    // the rest of this quantum comes from the new source
                    for (n++; n < frames && this.#current.next(this.#rate); n++) {
                        outL[n] = this.#current.l;
                        outR[n] = this.#current.r;
                    }
                    return;
                }
            }
            outL[n] = l;
            outR[n] = r;
        }
    }
}

registerProcessor('radio-output', OutputProcessor);
