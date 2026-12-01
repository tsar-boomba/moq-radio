// Subscribes to the radio broadcast and plays it. Mirrors src/subscriber.rs:
// - "music": groups of frames, the first frame of each group prefixed with a TAF header
// - "metadata": one JSON frame per song; group 0 is fetched on demand for the current song
// - "cover.<size>": the song's cover art, one track per size (see cover.ts)

import { Connection, Origin, Path, Signals, Time, type Broadcast, type Track } from '@moq/net'
import { coverTrackName, parseCover, type Cover, type CoverSize } from './cover'
import { followLatest } from './latest'
import { AudioOutput } from './output'
import { decodeTaf, decoderConfig, sameTaf, type Taf } from './taf'

export interface SongTags {
    title: string | null
    artists: string[]
    artists_tag: string[]
    album_artists: string[]
    album: string | null
    track: number
    disc: number
    year: number
    compilation: boolean
}

export interface Metadata {
    tags: SongTags
    duration_micros: number
    /** Hash of the song's cover art, or null if it has none. See {@link Radio.cover}. */
    cover_hash: string | null
}

export type Status = 'connecting' | 'waiting' | 'playing' | 'stopped'

export interface RadioProps {
    url: string
    broadcast: string
    /** Which cover track to follow. Defaults to 700. */
    coverSize?: CoverSize
}

export interface Stats {
    /** Seconds of audio scheduled ahead of the playhead. */
    buffered: number
    underruns: number
    dropped: number
}

/**
 * How late a music group may be, once playing, before it's skipped. Covers the network jitter
 * (around 200-300ms) with room to spare.
 */
const MUSIC_MAX_AGE = Time.Milli(1000)

/**
 * Subscription priorities (higher goes first): music before song info, and cover art last, so
 * a big image arriving with a new song can't hold up its first audio.
 */
const MUSIC_PRIORITY = 2
const METADATA_PRIORITY = 1
const COVER_PRIORITY = 0

/** How often `stats` refreshes while playing. */
const STATS_INTERVAL_MS = 250

/**
 * UI-agnostic radio player. State is exposed as `@moq/signals` getters; a UI binds to them
 * (see bridge.svelte.ts for Svelte) and calls `start`/`stop`/`volume`.
 */
export class Radio {
    readonly #props: RadioProps

    readonly #statusSig = new Signals.Signal<Status>('stopped')
    readonly #metadataSig = new Signals.Signal<Metadata | undefined>(undefined)
    readonly #codecSig = new Signals.Signal<Taf | undefined>(undefined)
    readonly #statsSig = new Signals.Signal<Stats>({ buffered: 0, underruns: 0, dropped: 0 })
    /** The newest cover received, whichever song it belongs to. */
    readonly #latestCoverSig = new Signals.Signal<Cover | undefined>(undefined)

    readonly status: Signals.Getter<Status> = this.#statusSig
    /** The song playing now. */
    readonly metadata: Signals.Getter<Metadata | undefined> = this.#metadataSig
    /** The format of the audio playing now. */
    readonly codec: Signals.Getter<Taf | undefined> = this.#codecSig
    readonly stats: Signals.Getter<Stats> = this.#statsSig
    /**
     * The cover of the song playing now; undefined if it has none, or it hasn't arrived yet.
     * Covers come on their own track, so one is only shown once it matches the metadata.
     */
    readonly cover: Signals.Getter<Cover | undefined> = new Signals.Derived(
        [this.#metadataSig, this.#latestCoverSig],
        (meta, cover) => (cover && meta?.cover_hash === cover.hash ? cover : undefined),
    )

    #statsTimer?: ReturnType<typeof setInterval>
    #volume = 1
    #ctx?: AudioContext
    #output?: AudioOutput
    #connection?: Connection
    #request?: Origin.Requesting
    #unwatch?: () => void
    #unwatchConnection?: () => void
    /** Aborts the session for the current broadcast. */
    #session?: AbortController

    constructor(props: RadioProps) {
        this.#props = props
    }

    /** Must be called from a user gesture, so the AudioContext may start. */
    async start() {
        if (this.#ctx) return
        const ctx = new AudioContext({ latencyHint: 'playback' })
        this.#ctx = ctx
        // Created before any await, so the media element starts within the user gesture.
        this.#output = new AudioOutput(ctx)
        this.#output.volume = this.#volume
        this.#status('connecting')
        try {
            await Promise.all([ctx.resume(), this.#output.play()])
        } catch (err) {
            if (this.#ctx === ctx) this.stop()
            throw err
        }
        if (this.#ctx !== ctx) return // stopped while starting
        this.#statsTimer = setInterval(() => this.#updateStats(), STATS_INTERVAL_MS)

        const origin = new Origin.Producer()
        this.#connection = new Connection({ url: new URL(this.#props.url), consume: origin })
        this.#unwatchConnection = this.#connection.status.subscribe((s) => {
            if (s !== 'connected') this.#status('connecting')
            else if (!this.#request?.active.peek()) this.#status('waiting')
        })

        // Follows the broadcast across publisher restarts: `active` drops to undefined when the
        // publisher goes away and comes back with a new consumer when it returns.
        this.#request = origin.request(Path.from(this.#props.broadcast))
        this.#unwatch = this.#request.active.subscribe((b) => this.#follow(b))
        this.#follow(this.#request.active.peek())
    }

    stop() {
        clearInterval(this.#statsTimer)
        this.#session?.abort()
        this.#unwatch?.()
        this.#unwatchConnection?.()
        this.#request?.close()
        this.#connection?.close()
        this.#output?.close()
        void this.#ctx?.close()
        this.#current = undefined
        this.#session =
            this.#unwatch =
            this.#unwatchConnection =
            this.#request =
            this.#connection =
            this.#output =
            this.#ctx =
                undefined
        this.#statusSig.set('stopped')
        this.#metadataSig.set(undefined)
        this.#codecSig.set(undefined)
        this.#setLatestCover(undefined)
        this.#statsSig.set({ buffered: 0, underruns: 0, dropped: 0 })
    }

    get volume(): number {
        return this.#volume
    }

    set volume(v: number) {
        this.#volume = v
        if (this.#output) this.#output.volume = v
    }

    #status(s: Status) {
        this.#statusSig.set(s)
    }

    #setLatestCover(cover: Cover | undefined) {
        const old = this.#latestCoverSig.peek()
        this.#latestCoverSig.set(cover)
        if (old) URL.revokeObjectURL(old.url)
    }

    #updateStats() {
        const o = this.#output
        if (o)
            this.#statsSig.set({ buffered: o.buffered, underruns: o.underruns, dropped: o.dropped })
    }

    #current?: Broadcast.Consumer
    #follow(broadcast: Broadcast.Consumer | undefined) {
        if (broadcast === this.#current) return
        this.#current = broadcast

        this.#session?.abort()
        this.#session = undefined
        this.#output?.reset()

        if (!broadcast) {
            this.#status('waiting')
            return
        }

        const session = new AbortController()
        this.#session = session
        this.#run(broadcast, session.signal).catch((err) => {
            if (!session.signal.aborted) console.error('radio session failed', err)
        })
    }

    async #run(broadcast: Broadcast.Consumer, signal: AbortSignal) {
        // Join at the live edge: a max age of 0 asks only for the latest group, not the
        // relay's cached backlog. #runMusic raises it once the first group arrives.
        const music = broadcast
            .track('music')
            .subscribe({ maxAge: Time.Milli(0), priority: MUSIC_PRIORITY })
        signal.addEventListener('abort', () => music.close(), { once: true })

        void followLatest(
            broadcast.track('metadata'),
            { priority: METADATA_PRIORITY, signal },
            ([json]) =>
                this.#metadataSig.set(JSON.parse(new TextDecoder().decode(json)) as Metadata),
        )
        void followLatest(
            broadcast.track(coverTrackName(this.#props.coverSize ?? 700)),
            { priority: COVER_PRIORITY, signal },
            (frames) => {
                try {
                    const cover = parseCover(frames)
                    // Joining fetches the current cover and then gets it again from the
                    // subscription; keep the first.
                    if (cover.hash === this.#latestCoverSig.peek()?.hash)
                        URL.revokeObjectURL(cover.url)
                    else this.#setLatestCover(cover)
                } catch (err) {
                    console.warn('skipping malformed cover', err)
                }
            },
        )
        this.#status('playing')
        await this.#runMusic(music, signal)
    }

    async #runMusic(sub: Track.Subscriber, signal: AbortSignal) {
        const decoder = new Decoder(this.#output!, (taf) => this.#codecSig.set(taf))
        signal.addEventListener('abort', () => decoder.close(), { once: true })

        let joined = false
        for (;;) {
            const group = await sub.recvGroup()
            if (!group || signal.aborted) return
            if (!joined) {
                // Now that we're at the live edge, tolerate late groups instead of skipping
                // every group that isn't the latest. The floor keeps the larger max age from
                // reaching back to groups before the one we joined at.
                sub.update({
                    priority: MUSIC_PRIORITY,
                    maxAge: MUSIC_MAX_AGE,
                    groups: { start: { included: group.sequence } },
                })
                joined = true
            }
            try {
                let first = true
                for (;;) {
                    const frame = await group.readFrame()
                    if (!frame || signal.aborted) break
                    decoder.decode(frame.payload, frame.timestamp.asMicros(), first)
                    first = false
                }
            } catch (err) {
                // A group the relay or our cache dropped (too old, evicted): carry on with the next.
                if (signal.aborted) return
                console.debug('skipping dropped group', err)
            } finally {
                group.close()
            }
        }
    }
}

/** Wraps a WebCodecs AudioDecoder, reconfiguring it whenever the TAF header changes. */
class Decoder {
    #decoder?: AudioDecoder
    #taf?: Uint8Array
    readonly #output: AudioOutput
    readonly #onCodec: (taf: Taf) => void

    constructor(output: AudioOutput, onCodec: (taf: Taf) => void) {
        this.#output = output
        this.#onCodec = onCodec
    }

    /** `payload` starts with a TAF header when `first` is set. */
    decode(payload: Uint8Array, timestampMicros: number, first: boolean) {
        let data = payload
        if (first) {
            const taf = decodeTaf(payload)
            const header = payload.subarray(0, taf.length)
            if (
                !this.#taf ||
                !sameTaf(header, this.#taf) ||
                this.#decoder?.state !== 'configured'
            ) {
                this.#configure(taf)
                this.#taf = header.slice()
            }
            data = payload.subarray(taf.length)
        }

        // Until a group with a header has configured us, there is nothing to decode with.
        if (this.#decoder?.state !== 'configured') return

        this.#decoder.decode(
            new EncodedAudioChunk({ type: 'key', timestamp: timestampMicros, data }),
        )
    }

    #configure(taf: Taf) {
        const config = decoderConfig(taf)
        if (!this.#decoder || this.#decoder.state === 'closed') {
            this.#decoder = new AudioDecoder({
                output: (audio) => this.#output.push(audio),
                error: (err) => {
                    // The decoder closes itself on error; the next header recreates it.
                    console.warn('audio decoder error', err)
                    this.#taf = undefined
                },
            })
        }
        this.#decoder.configure(config)
        console.info('configured decoder', config)
        this.#onCodec(taf)
    }

    close() {
        if (this.#decoder && this.#decoder.state !== 'closed') this.#decoder.close()
    }
}
