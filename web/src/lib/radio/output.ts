// Plays decoded AudioData by scheduling it back to back on the AudioContext clock.
// Each chunk becomes an AudioBufferSourceNode started exactly where the previous one ends,
// so the stream is gapless as long as audio arrives ahead of the playhead.

/**
 * Audio queued before playback starts, and again after an underrun. Covers the network jitter,
 * which is around 200-300ms.
 */
const PREBUFFER_S = 0.4

/**
 * Most audio queued ahead of the playhead; chunks that would go past it are dropped. Keeps
 * latency near the prebuffer: on joining, the relay sends up to a second of cached groups at
 * once (the subscription's max age), and without this cap that burst would stay queued, adding
 * its length to the latency for the rest of the session. The slack above the prebuffer absorbs
 * ordinary bursts after a stall without dropping anything.
 */
const MAX_AHEAD_S = PREBUFFER_S + 0.2

export class AudioOutput {
    readonly ctx: AudioContext
    readonly #gain: GainNode
    /**
     * A silent, looping media element played alongside the graph. Browsers only count media
     * elements as "playing media", so this is what gets the page OS media controls and Media
     * Session. The actual audio goes straight to `ctx.destination`: routing it through the
     * element (via a MediaStream) puts it on a second clock, and Chrome's drift correction
     * between the two is audible as pitch wobble and crackles while they settle.
     */
    readonly #anchor: HTMLAudioElement
    /** Context time at which the next chunk should start; 0 when nothing is scheduled. */
    #next = 0
    readonly #sources = new Set<AudioBufferSourceNode>()

    underruns = 0
    dropped = 0

    constructor(ctx: AudioContext) {
        this.ctx = ctx
        this.#gain = ctx.createGain()
        this.#gain.connect(ctx.destination)
        this.#anchor = new Audio(silenceUrl())
        this.#anchor.loop = true
    }

    /** Starts the silent media element. Call within a user gesture, or the browser may refuse. */
    play(): Promise<void> {
        return this.#anchor.play()
    }

    set volume(v: number) {
        this.#gain.gain.value = v
    }

    /** Seconds of audio scheduled past the playhead. */
    get buffered(): number {
        return Math.max(0, this.#next - this.ctx.currentTime)
    }

    /** Schedules `data` and closes it. */
    push(data: AudioData) {
        try {
            const now = this.ctx.currentTime
            if (this.#next < now) {
                // Ran dry (or never started): leave some headroom before resuming.
                if (this.#next !== 0) this.underruns++
                this.#next = now + PREBUFFER_S
            } else if (this.#next + data.duration / 1e6 - now > MAX_AHEAD_S) {
                this.dropped++
                return
            }

            const buffer = this.#toBuffer(data)
            const src = this.ctx.createBufferSource()
            src.buffer = buffer
            src.connect(this.#gain)
            src.addEventListener(
                'ended',
                () => {
                    src.disconnect()
                    this.#sources.delete(src)
                },
                { once: true },
            )
            src.start(this.#next)
            this.#sources.add(src)
            this.#next += buffer.duration
        } finally {
            data.close()
        }
    }

    /** Stops everything scheduled, e.g. before switching to a new broadcast. */
    reset() {
        const sources = [...this.#sources]
        this.#sources.clear()
        for (const src of sources) {
            src.stop()
            src.disconnect()
        }
        this.#next = 0
    }

    close() {
        this.reset()
        this.#gain.disconnect()
        this.#anchor.pause()
        this.#anchor.removeAttribute('src')
        this.#anchor.load()
    }

    #toBuffer(data: AudioData): AudioBuffer {
        // The buffer keeps the source rate; the source node resamples to the context rate.
        const buffer = this.ctx.createBuffer(
            data.numberOfChannels,
            data.numberOfFrames,
            data.sampleRate,
        )
        for (let ch = 0; ch < data.numberOfChannels; ch++) {
            const plane = new Float32Array(data.numberOfFrames)
            data.copyTo(plane, { planeIndex: ch, format: 'f32-planar' })
            buffer.copyToChannel(plane, ch)
        }
        return buffer
    }
}

/**
 * Length of the silent clip. Chrome may treat media under about 5 seconds as a one-off sound and
 * give it no media controls, so keep it well past that.
 */
const SILENCE_S = 10
const SILENCE_RATE = 8000

let silence: string | undefined

/** Object URL of a silent 8-bit mono WAV, made once and reused. */
function silenceUrl(): string {
    if (silence) return silence

    const samples = SILENCE_S * SILENCE_RATE
    const wav = new Uint8Array(44 + samples)
    const view = new DataView(wav.buffer)
    const ascii = (offset: number, text: string) => {
        for (let i = 0; i < text.length; i++) wav[offset + i] = text.charCodeAt(i)
    }
    ascii(0, 'RIFF')
    view.setUint32(4, 36 + samples, true)
    ascii(8, 'WAVE')
    ascii(12, 'fmt ')
    view.setUint32(16, 16, true) // fmt chunk size
    view.setUint16(20, 1, true) // PCM
    view.setUint16(22, 1, true) // mono
    view.setUint32(24, SILENCE_RATE, true) // sample rate
    view.setUint32(28, SILENCE_RATE, true) // byte rate
    view.setUint16(32, 1, true) // block align
    view.setUint16(34, 8, true) // bits per sample
    ascii(36, 'data')
    view.setUint32(40, samples, true)
    wav.fill(128, 44) // unsigned 8-bit silence

    silence = URL.createObjectURL(new Blob([wav], { type: 'audio/wav' }))
    return silence
}
