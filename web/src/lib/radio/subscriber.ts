// Subscribes to the radio broadcast and plays it. Mirrors src/subscriber.rs:
// - "music": groups of frames, the first frame of each group prefixed with a TAF header
// - "metadata": one JSON frame per song
// - "cover.<size>": the song's cover art, one track per size (see cover.ts)
// - "stats": station stats
// - "listeners": heartbeats (see listeners.ts)

import { Connection, Origin, Path, Signals, Time, type Broadcast, type Track } from '@moq/net';
import { Decoder } from './decoder';
import { coverTrackName, parseCover, type Cover, type CoverSize } from './cover';
import { JitterMeter, type JitterStats } from './jitter';
import { followLatest } from './latest';
import { heartbeat, LISTENERS_TRACK } from './listeners';
import { AudioOutput } from './output';
import type { Taf } from './taf';

export interface SongTags {
    title: string | null;
    artists: string[];
    artists_tag: string[];
    album_artists: string[];
    album: string | null;
    track: number;
    disc: number;
    year: number;
    compilation: boolean;
}

export interface Metadata {
    tags: SongTags;
    duration_micros: number;
    /** Hash of the song's cover art, or null if it has none. See {@link Radio.cover}. */
    cover_hash: string | null;
}

/** Mirrors `StationStats` in src/publisher.rs */
export interface StationStats {
    listeners: number;
    peak_listeners: number;
    songs_played: number;
    /** Unix ms */
    started_at: number;
}

export type Status = 'connecting' | 'waiting' | 'playing' | 'stopped';

export interface RadioProps {
    url: string;
    broadcast: string;
    /** Which cover track to follow. Defaults to 700. */
    coverSize?: CoverSize;
}

export interface Stats {
    /** Seconds of audio scheduled ahead of the playhead. */
    buffered: number;
    underruns: number;
    dropped: number;
    /** Drift correction: playback speed relative to normal, e.g. 1.0005. */
    rate: number;
    /** How unevenly music frames arrive; undefined until some have. */
    jitter: JitterStats | undefined;
    /** Seconds the audio device and its driver add after the worklet (base + output latency). */
    deviceLatency: number;
    /** What the relay connection runs over; WebSocket is the TCP fallback. */
    transport: Connection.Transport | undefined;
}

function emptyStats(): Stats {
    return {
        buffered: 0,
        underruns: 0,
        dropped: 0,
        rate: 1,
        jitter: undefined,
        deviceLatency: 0,
        transport: undefined,
    };
}

/**
 * How late a music group may be, once playing, before it's skipped. Covers the network jitter
 * (around 200-300ms) with room to spare.
 */
const MUSIC_MAX_AGE = Time.Milli(1000);

/**
 * Subscription priorities (higher goes first): music before song info, and cover art last, so
 * a big image arriving with a new song can't hold up its first audio.
 */
const MUSIC_PRIORITY = 2;
const METADATA_PRIORITY = 1;
const COVER_PRIORITY = 0;
const STATION_PRIORITY = 0;

/** How often `stats` refreshes while playing. */
const STATS_INTERVAL_MS = 250;

/**
 * UI-agnostic radio player. State is exposed as `@moq/signals` getters; a UI binds to them
 * (see bridge.svelte.ts for Svelte) and calls `start`/`stop`/`volume`.
 */
export class Radio {
    readonly #props: RadioProps;

    readonly #statusSig = new Signals.Signal<Status>('stopped');
    readonly #metadataSig = new Signals.Signal<Metadata | undefined>(undefined);
    readonly #codecSig = new Signals.Signal<Taf | undefined>(undefined);
    readonly #statsSig = new Signals.Signal<Stats>(emptyStats());
    /** The newest cover received, whichever song it belongs to. */
    readonly #latestCoverSig = new Signals.Signal<Cover | undefined>(undefined);
    readonly #stationSig = new Signals.Signal<StationStats | undefined>(undefined);

    readonly status: Signals.Getter<Status> = this.#statusSig;
    /** The song playing now. */
    readonly metadata: Signals.Getter<Metadata | undefined> = this.#metadataSig;
    /** The format of the audio playing now. */
    readonly codec: Signals.Getter<Taf | undefined> = this.#codecSig;
    readonly stats: Signals.Getter<Stats> = this.#statsSig;
    readonly station: Signals.Getter<StationStats | undefined> = this.#stationSig;
    /**
     * The cover of the song playing now; undefined if it has none, or it hasn't arrived yet.
     * Covers come on their own track, so one is only shown once it matches the metadata.
     */
    readonly cover: Signals.Getter<Cover | undefined> = new Signals.Derived(
        [this.#metadataSig, this.#latestCoverSig],
        (meta, cover) => (cover && meta?.cover_hash === cover.hash ? cover : undefined),
    );

    #statsTimer?: ReturnType<typeof setInterval>;
    #volume = 1;
    #ctx?: AudioContext;
    #output?: AudioOutput;
    #decoder?: Decoder;
    readonly #jitter = new JitterMeter();
    /** Bumped whenever playback is reset, so audio from before can be told apart and dropped. */
    #epoch = 0;
    #connection?: Connection;
    #request?: Origin.Requesting;
    #unwatch?: () => void;
    #unwatchConnection?: () => void;
    /** Aborts the session for the current broadcast. */
    #session?: AbortController;

    constructor(props: RadioProps) {
        this.#props = props;
    }

    /** Must be called from a user gesture, so the AudioContext may start. */
    async start() {
        if (this.#ctx) return;
        const ctx = new AudioContext({ latencyHint: 'playback' });
        this.#ctx = ctx;
        // Created before any await, so the media element starts within the user gesture.
        this.#output = new AudioOutput(ctx);
        this.#output.volume = this.#volume;
        this.#status('connecting');
        try {
            await Promise.all([ctx.resume(), this.#output.play(), this.#output.ready]);
        } catch (err) {
            if (this.#ctx === ctx) this.stop();
            throw err;
        }
        if (this.#ctx !== ctx) return; // stopped while starting
        this.#decoder = new Decoder(this.#output, (taf) => this.#codecSig.set(taf));
        this.#statsTimer = setInterval(() => this.#updateStats(), STATS_INTERVAL_MS);

        const origin = new Origin.Producer();
        this.#connection = new Connection({ url: new URL(this.#props.url), consume: origin });
        this.#unwatchConnection = this.#connection.status.subscribe((s) => {
            if (s !== 'connected') this.#status('connecting');
            else if (!this.#request?.active.peek()) this.#status('waiting');
        });

        // Follows the broadcast across publisher restarts: `active` drops to undefined when the
        // publisher goes away and comes back with a new consumer when it returns.
        this.#request = origin.request(Path.from(this.#props.broadcast));
        this.#unwatch = this.#request.active.subscribe((b) => this.#follow(b));
        this.#follow(this.#request.active.peek());
    }

    stop() {
        clearInterval(this.#statsTimer);
        this.#session?.abort();
        this.#unwatch?.();
        this.#unwatchConnection?.();
        this.#request?.close();
        this.#connection?.close();
        this.#decoder?.close();
        this.#output?.close();
        void this.#ctx?.close();
        this.#current = undefined;
        this.#session =
            this.#unwatch =
            this.#unwatchConnection =
            this.#request =
            this.#connection =
            this.#decoder =
            this.#output =
            this.#ctx =
                undefined;
        this.#statusSig.set('stopped');
        this.#metadataSig.set(undefined);
        this.#codecSig.set(undefined);
        this.#stationSig.set(undefined);
        this.#setLatestCover(undefined);
        this.#jitter.reset();
        this.#statsSig.set(emptyStats());
    }

    get volume(): number {
        return this.#volume;
    }

    set volume(v: number) {
        this.#volume = v;
        if (this.#output) this.#output.volume = v;
    }

    #status(s: Status) {
        this.#statusSig.set(s);
    }

    #setLatestCover(cover: Cover | undefined) {
        const old = this.#latestCoverSig.peek();
        this.#latestCoverSig.set(cover);
        if (old) URL.revokeObjectURL(old.url);
    }

    #updateStats() {
        const o = this.#output;
        if (!o) return;
        this.#statsSig.set({
            buffered: o.buffered,
            underruns: o.underruns,
            dropped: o.dropped,
            rate: o.rate,
            jitter: this.#jitter.stats(),
            deviceLatency: o.ctx.baseLatency + (o.ctx.outputLatency || 0),
            transport: this.#connection?.transport.peek(),
        });
    }

    #current?: Broadcast.Consumer;
    #follow(broadcast: Broadcast.Consumer | undefined) {
        if (broadcast === this.#current) return;
        this.#current = broadcast;

        this.#session?.abort();
        this.#session = undefined;
        // Drop what was buffered or is still being decoded for the previous broadcast.
        this.#epoch++;
        this.#output?.reset(this.#epoch);
        this.#jitter.reset();
        this.#decoder?.reset(this.#epoch);

        if (!broadcast) {
            this.#status('waiting');
            return;
        }

        const session = new AbortController();
        this.#session = session;
        this.#run(broadcast, session.signal).catch((err) => {
            if (!session.signal.aborted) console.error('radio session failed', err);
        });
    }

    async #run(broadcast: Broadcast.Consumer, signal: AbortSignal) {
        // Join at the live edge: a max age of 0 asks only for the latest group, not the
        // relay's cached backlog. #runMusic raises it once the first group arrives.
        const music = broadcast
            .track('music')
            .subscribe({ maxAge: Time.Milli(0), priority: MUSIC_PRIORITY });
        signal.addEventListener('abort', () => music.close(), { once: true });

        void followLatest(
            broadcast.track('metadata'),
            { priority: METADATA_PRIORITY, signal },
            ([json]) =>
                this.#metadataSig.set(JSON.parse(new TextDecoder().decode(json)) as Metadata),
        );
        void followLatest(
            broadcast.track(coverTrackName(this.#props.coverSize ?? 700)),
            { priority: COVER_PRIORITY, signal },
            (frames) => {
                try {
                    const cover = parseCover(frames);
                    // same cover can come again after a resubscribe
                    if (cover.hash === this.#latestCoverSig.peek()?.hash)
                        URL.revokeObjectURL(cover.url);
                    else this.#setLatestCover(cover);
                } catch (err) {
                    console.warn('skipping malformed cover', err);
                }
            },
        );
        void followLatest(
            broadcast.track('stats'),
            { priority: STATION_PRIORITY, signal },
            ([json]) =>
                this.#stationSig.set(JSON.parse(new TextDecoder().decode(json)) as StationStats),
        );
        void heartbeat(broadcast.track(LISTENERS_TRACK), STATION_PRIORITY, signal);
        this.#status('playing');
        await this.#runMusic(music, signal);
    }

    async #runMusic(sub: Track.Subscriber, signal: AbortSignal) {
        const decoder = this.#decoder!;
        let joined = false;
        for (;;) {
            const group = await sub.recvGroup();
            if (!group || signal.aborted) return;
            if (!joined) {
                // Now that we're at the live edge, tolerate late groups instead of skipping
                // every group that isn't the latest. The floor keeps the larger max age from
                // reaching back to groups before the one we joined at.
                sub.update({
                    priority: MUSIC_PRIORITY,
                    maxAge: MUSIC_MAX_AGE,
                    groups: { start: { included: group.sequence } },
                });
                joined = true;
            }
            try {
                for (let position = 0; ; position++) {
                    const frame = await group.readFrame();
                    if (!frame || signal.aborted) break;
                    this.#jitter.record(frame.timestamp.asMicros(), position);
                    decoder.decode(frame.payload, frame.timestamp.asMicros(), position === 0);
                }
            } catch (err) {
                // A group the relay or our cache dropped (too old, evicted): carry on with the next.
                if (signal.aborted) return;
                console.debug('skipping dropped group', err);
            } finally {
                group.close();
            }
        }
    }
}
