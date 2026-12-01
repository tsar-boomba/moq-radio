// Radio subscriber, mirrors src/subscriber.rs. Tracks:
// - "music": first frame of each group starts with a TAF header
// - "metadata": one JSON frame per song
// - "cover.<size>": cover art (see cover.ts)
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
    /** null if no cover */
    cover_hash: string | null;
}

/** Mirrors `StationStats` in src/publisher.rs */
export interface StationStats {
    listeners: number;
    peak_listeners: number;
    songs_played: number;
    /** Unix ms */
    started_at: number;
    /** Whether there's a voice track */
    voice: boolean;
    /** Whether the voice is on air right now */
    live: boolean;
}

/** Audio tracks a listener can pick between */
export type AudioTrack = 'music' | 'radio' | 'voice';

export type Status = 'connecting' | 'waiting' | 'playing' | 'stopped';

export interface RadioProps {
    url: string;
    broadcast: string;
    /** Defaults to 700 */
    coverSize?: CoverSize;
    /** Defaults to music */
    track?: AudioTrack;
}

export interface Stats {
    /** Seconds */
    buffered: number;
    underruns: number;
    dropped: number;
    /** Drift correction, e.g. 1.0005 */
    rate: number;
    jitter: JitterStats | undefined;
    /** Seconds, base + output latency */
    deviceLatency: number;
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

/** How late a group can be before it's skipped */
const MUSIC_MAX_AGE = Time.Milli(1000);

// Higher goes first, cover last so it never holds up audio
const MUSIC_PRIORITY = 2;
const METADATA_PRIORITY = 1;
const COVER_PRIORITY = 0;
const STATION_PRIORITY = 0;

const STATS_INTERVAL_MS = 250;

/** UI-agnostic player, state is exposed as signals (see bridge.svelte.ts) */
export class Radio {
    readonly #props: RadioProps;

    readonly #statusSig = new Signals.Signal<Status>('stopped');
    readonly #metadataSig = new Signals.Signal<Metadata | undefined>(undefined);
    readonly #codecSig = new Signals.Signal<Taf | undefined>(undefined);
    readonly #statsSig = new Signals.Signal<Stats>(emptyStats());
    /** Newest cover, might not match the current song yet */
    readonly #latestCoverSig = new Signals.Signal<Cover | undefined>(undefined);
    readonly #stationSig = new Signals.Signal<StationStats | undefined>(undefined);
    readonly #trackSig: Signals.Signal<AudioTrack>;

    readonly status: Signals.Getter<Status> = this.#statusSig;
    readonly metadata: Signals.Getter<Metadata | undefined> = this.#metadataSig;
    readonly codec: Signals.Getter<Taf | undefined> = this.#codecSig;
    readonly stats: Signals.Getter<Stats> = this.#statsSig;
    readonly station: Signals.Getter<StationStats | undefined> = this.#stationSig;
    readonly track: Signals.Getter<AudioTrack>;
    /** Only set once the cover matches the current song */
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
    /** Bumped on reset so stale audio gets dropped */
    #epoch = 0;
    #connection?: Connection;
    #request?: Origin.Requesting;
    #unwatch?: () => void;
    #unwatchConnection?: () => void;
    #session?: AbortController;
    /** Just the audio track, so it can be switched without the rest */
    #audio?: AbortController;

    constructor(props: RadioProps) {
        this.#props = props;
        this.#trackSig = new Signals.Signal<AudioTrack>(props.track ?? 'music');
        this.track = this.#trackSig;
    }

    /** Switches the audio track, restarting playback if playing */
    selectTrack(track: AudioTrack) {
        if (track === this.#trackSig.peek()) return;
        this.#trackSig.set(track);
        if (this.#current && this.#session) this.#startAudio(this.#current, this.#session.signal);
    }

    /** Must be called from a user gesture */
    async start() {
        if (this.#ctx) return;
        const ctx = new AudioContext({ latencyHint: 'playback' });
        this.#ctx = ctx;
        // before any await so it's still in the user gesture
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

        // follows publisher restarts
        this.#request = origin.request(Path.from(this.#props.broadcast));
        this.#unwatch = this.#request.active.subscribe((b) => this.#follow(b));
        this.#follow(this.#request.active.peek());
    }

    stop() {
        clearInterval(this.#statsTimer);
        this.#session?.abort();
        this.#audio = undefined;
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
        this.#startAudio(broadcast, signal);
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
    }

    /** (Re)starts the selected audio track from scratch */
    #startAudio(broadcast: Broadcast.Consumer, session: AbortSignal) {
        this.#audio?.abort();
        this.#epoch++;
        this.#output?.reset(this.#epoch);
        this.#jitter.reset();
        this.#decoder?.reset(this.#epoch);
        this.#codecSig.set(undefined);

        const audio = new AbortController();
        this.#audio = audio;
        session.addEventListener('abort', () => audio.abort(), { once: true });

        const name = this.#trackSig.peek();
        // max age 0 so we join at the live edge, raised after the first group
        const sub = broadcast
            .track(name)
            .subscribe({ maxAge: Time.Milli(0), priority: MUSIC_PRIORITY });
        audio.signal.addEventListener('abort', () => sub.close(), { once: true });
        this.#runAudio(sub, audio.signal).catch((err) => {
            if (!audio.signal.aborted) console.error(`${name} track failed`, err);
        });
    }

    async #runAudio(sub: Track.Subscriber, signal: AbortSignal) {
        const decoder = this.#decoder!;
        let joined = false;
        for (;;) {
            const group = await sub.recvGroup();
            if (!group || signal.aborted) return;
            if (!joined) {
                // joined, so tolerate late groups but not ones from before we joined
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
                // dropped group (too old or evicted), just skip it
                if (signal.aborted) return;
                console.debug('skipping dropped group', err);
            } finally {
                group.close();
            }
        }
    }
}
