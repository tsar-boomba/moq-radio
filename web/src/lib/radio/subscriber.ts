// Radio subscriber, mirrors src/subscriber.rs. Tracks:
// - "music": first frame of each group starts with a TAF header
// - "metadata": one JSON frame per song
// - "cover.<size>": cover art (see cover.ts)
// - "stats": station stats
// - "info": station name and every substation under it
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
    /** This station's listeners plus every substation's */
    total_listeners: number;
    songs_played: number;
    /** Unix ms */
    started_at: number;
    /** Whether there's a voice track */
    voice: boolean;
    /** Whether the voice is on air right now */
    live: boolean;
}

/** Mirrors `StationInfo` in src/station.rs */
export interface StationInfo {
    name: string;
    /** Every station below this one, parents first */
    substations: Substation[];
}

export interface Substation {
    /** Broadcast path */
    path: string;
    name: string;
}

/** Mirrors `TrackStats` in src/stats.rs, from the `<track>.stats` track */
export interface TrackStats {
    codec: string;
    /** Of the song file, music only */
    container: string | null;
    sample_rate: number;
    channels: number;
    bits_per_sample: number | null;
    /** Bits per second over the last few seconds */
    bitrate: number;
    target_bitrate: number | null;
    frame_ms: number;
    group_ms: number;
    publish_delay_ms: number;
    mix_delay_ms: number | null;
    gain_db: number | null;
}

/** Audio tracks a listener can pick between */
export type AudioTrack = 'music' | 'radio' | 'voice';

export type Status = 'connecting' | 'waiting' | 'playing' | 'stopped';

export interface RadioProps {
    /** Relay */
    url: string;
    /** Broadcast path of the top station, its info lists the substations */
    station: string;
    /** Station to play, defaults to `station` */
    play?: string;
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

/**
 * Frames older than this (by this device's clock) are skipped. After a track's been idle the
 * relay can still hand out what it cached back then
 */
const STALE_US = 5_000_000;

/** Falls back to a hard switch if the new track can't be faded to by then */
const SWITCH_TIMEOUT_MS = 3_000;

/** A running audio track subscription, `source` tags its audio */
interface AudioRun {
    controller: AbortController;
    source: number;
}

const STATS_INTERVAL_MS = 250;

/** UI-agnostic player, state is exposed as signals (see bridge.svelte.ts) */
export class Radio {
    #props: RadioProps;

    readonly #statusSig = new Signals.Signal<Status>('stopped');
    readonly #metadataSig = new Signals.Signal<Metadata | undefined>(undefined);
    readonly #codecSig = new Signals.Signal<Taf | undefined>(undefined);
    readonly #statsSig = new Signals.Signal<Stats>(emptyStats());
    /** Newest cover, might not match the current song yet */
    readonly #latestCoverSig = new Signals.Signal<Cover | undefined>(undefined);
    readonly #stationSig = new Signals.Signal<StationStats | undefined>(undefined);
    readonly #trackSig: Signals.Signal<AudioTrack>;
    readonly #trackStatsSig = new Signals.Signal<TrackStats | undefined>(undefined);
    readonly #infoSig = new Signals.Signal<StationInfo | undefined>(undefined);
    readonly #rootStationSig = new Signals.Signal<StationStats | undefined>(undefined);
    readonly #playingSig: Signals.Signal<string>;

    readonly status: Signals.Getter<Status> = this.#statusSig;
    readonly metadata: Signals.Getter<Metadata | undefined> = this.#metadataSig;
    readonly codec: Signals.Getter<Taf | undefined> = this.#codecSig;
    readonly stats: Signals.Getter<Stats> = this.#statsSig;
    readonly station: Signals.Getter<StationStats | undefined> = this.#stationSig;
    readonly track: Signals.Getter<AudioTrack>;
    /** Of the audio track playing */
    readonly trackStats: Signals.Getter<TrackStats | undefined> = this.#trackStatsSig;
    /** Of the top station, kept after stopping */
    readonly info: Signals.Getter<StationInfo | undefined> = this.#infoSig;
    /** Of the top station, even while a substation plays */
    readonly rootStation: Signals.Getter<StationStats | undefined> = this.#rootStationSig;
    /** Path of the station picked */
    readonly playing: Signals.Getter<string>;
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
    #origin?: Origin.Producer;
    #request?: Origin.Requesting;
    #unwatch?: () => void;
    /** Follows the top station's info */
    #rootRequest?: Origin.Requesting;
    #unwatchRoot?: () => void;
    #rootSession?: AbortController;
    #unwatchConnection?: () => void;
    #session?: AbortController;
    /** The audio track playing, separate so it can be switched without the rest */
    #audio?: AudioRun;
    /** The track being switched to */
    #pending?: AudioRun & { timer: ReturnType<typeof setTimeout> };
    #nextSource = 0;
    #codecs = new Map<number, Taf>();
    #trackStats = new Map<number, TrackStats>();

    constructor(props: RadioProps) {
        this.#props = props;
        this.#trackSig = new Signals.Signal<AudioTrack>(props.track ?? 'music');
        this.track = this.#trackSig;
        this.#playingSig = new Signals.Signal(props.play ?? props.station);
        this.playing = this.#playingSig;
    }

    /** Hard switch, substations don't line up with each other */
    selectStation(path: string) {
        if (path === this.#playingSig.peek()) return;
        this.#playingSig.set(path);
        if (this.#origin) this.#listen(this.#origin, path);
    }

    /** Must be called from a user gesture if playing */
    async connectTo(url: string, station: string) {
        const playing = !!this.#ctx;
        this.stop();
        this.#props = { ...this.#props, url, station, play: undefined };
        this.#playingSig.set(station);
        this.#infoSig.set(undefined);
        if (playing) await this.start();
    }

    /** Crossfades to `track` if playing */
    selectTrack(track: AudioTrack) {
        if (track === this.#trackSig.peek()) return;
        this.#trackSig.set(track);
        const broadcast = this.#current;
        const session = this.#session?.signal;
        if (!broadcast || !session) return;
        if (this.#output?.buffered) this.#switchAudio(broadcast, session);
        else this.#startAudio(broadcast, session);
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
        this.#decoder = new Decoder(this.#output, (source, taf) => {
            this.#codecs.set(source, taf);
            if (source === this.#audio?.source) this.#codecSig.set(taf);
        });
        this.#output.onSwitched = (source) => this.#switched(source);
        this.#statsTimer = setInterval(() => this.#updateStats(), STATS_INTERVAL_MS);

        const origin = new Origin.Producer();
        this.#connection = new Connection({ url: new URL(this.#props.url), consume: origin });
        this.#unwatchConnection = this.#connection.status.subscribe((s) => {
            if (s !== 'connected') this.#status('connecting');
            else if (!this.#request?.active.peek()) this.#status('waiting');
        });

        this.#origin = origin;
        this.#rootRequest = origin.request(Path.from(this.#props.station));
        this.#unwatchRoot = this.#rootRequest.active.subscribe((b) => this.#followRoot(b));
        this.#followRoot(this.#rootRequest.active.peek());
        this.#listen(origin, this.#playingSig.peek());
    }

    /** Plays the station at `path`, following publisher restarts */
    #listen(origin: Origin.Producer, path: string) {
        this.#unwatch?.();
        this.#request?.close();
        this.#metadataSig.set(undefined);
        this.#stationSig.set(undefined);
        this.#setLatestCover(undefined);
        this.#request = origin.request(Path.from(path));
        this.#unwatch = this.#request.active.subscribe((b) => this.#follow(b));
        this.#follow(this.#request.active.peek());
    }

    #rootBroadcast?: Broadcast.Consumer;
    #followRoot(broadcast: Broadcast.Consumer | undefined) {
        if (broadcast === this.#rootBroadcast) return;
        this.#rootBroadcast = broadcast;
        this.#rootSession?.abort();
        this.#rootSession = undefined;
        if (!broadcast) return;
        const session = new AbortController();
        this.#rootSession = session;
        void followLatest(
            broadcast.track('info'),
            { priority: STATION_PRIORITY, signal: session.signal },
            ([json]) =>
                this.#infoSig.set(JSON.parse(new TextDecoder().decode(json)) as StationInfo),
        );
        void followLatest(
            broadcast.track('stats'),
            { priority: STATION_PRIORITY, signal: session.signal },
            ([json]) =>
                this.#rootStationSig.set(
                    JSON.parse(new TextDecoder().decode(json)) as StationStats,
                ),
        );
    }

    stop() {
        clearInterval(this.#statsTimer);
        this.#session?.abort();
        this.#audio = undefined;
        this.#cancelPending();
        this.#codecs.clear();
        this.#trackStats.clear();
        this.#trackStatsSig.set(undefined);
        this.#unwatch?.();
        this.#unwatchConnection?.();
        this.#request?.close();
        this.#rootSession?.abort();
        this.#unwatchRoot?.();
        this.#rootRequest?.close();
        this.#rootBroadcast = undefined;
        this.#connection?.close();
        this.#decoder?.close();
        this.#output?.close();
        void this.#ctx?.close();
        this.#current = undefined;
        this.#session =
            this.#unwatch =
            this.#unwatchConnection =
            this.#request =
            this.#rootSession =
            this.#unwatchRoot =
            this.#rootRequest =
            this.#origin =
            this.#connection =
            this.#decoder =
            this.#output =
            this.#ctx =
                undefined;
        this.#statusSig.set('stopped');
        this.#metadataSig.set(undefined);
        this.#codecSig.set(undefined);
        this.#stationSig.set(undefined);
        this.#rootStationSig.set(undefined);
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

        this.#cancelPending();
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
        this.#cancelPending();
        this.#audio?.controller.abort();
        this.#epoch++;
        this.#output?.reset(this.#epoch);
        this.#jitter.reset();
        this.#decoder?.reset(this.#epoch);
        this.#codecSig.set(undefined);
        this.#codecs.clear();
        this.#trackStats.clear();
        this.#trackStatsSig.set(undefined);
        this.#audio = this.#subscribeAudio(broadcast, session, true);
    }

    /** Plays the selected track alongside the current one until the output fades over to it */
    #switchAudio(broadcast: Broadcast.Consumer, session: AbortSignal) {
        this.#cancelPending();
        const run = this.#subscribeAudio(broadcast, session, false);
        const timer = setTimeout(() => {
            if (this.#pending?.source !== run.source) return;
            const stats = this.#output?.last;
            if (stats?.type === 'stats') {
                const ms = (us?: number) =>
                    us === undefined ? '-' : Math.round(us / 1000) % 100_000;
                console.warn(
                    `track switch timed out, restarting. playhead ${ms(stats.playhead)}, ` +
                        `buffered ${stats.buffered.toFixed(2)}s, new source ${stats.next?.source ?? 'none'} ` +
                        `has ${ms(stats.next?.first)} to ${ms(stats.next?.last)} (ms, mod 100s)`,
                );
            } else console.warn('track switch timed out, restarting');
            this.#startAudio(broadcast, session);
        }, SWITCH_TIMEOUT_MS);
        this.#pending = { ...run, timer };
    }

    #cancelPending() {
        if (!this.#pending) return;
        clearTimeout(this.#pending.timer);
        this.#pending.controller.abort();
        this.#pending = undefined;
    }

    /** The output is playing `source` now */
    #switched(source: number) {
        const pending = this.#pending;
        if (pending?.source !== source) return;
        clearTimeout(pending.timer);
        this.#audio?.controller.abort();
        this.#audio = pending;
        this.#pending = undefined;
        this.#jitter.reset();
        this.#codecSig.set(this.#codecs.get(source));
        this.#trackStatsSig.set(this.#trackStats.get(source));
        for (const old of this.#codecs.keys()) if (old < source) this.#codecs.delete(old);
        for (const old of this.#trackStats.keys()) if (old < source) this.#trackStats.delete(old);
    }

    /**
     * At the live edge for a fresh start, otherwise with enough backlog to reach the playhead
     */
    #subscribeAudio(broadcast: Broadcast.Consumer, session: AbortSignal, liveEdge: boolean) {
        const controller = new AbortController();
        session.addEventListener('abort', () => controller.abort(), { once: true });
        const source = ++this.#nextSource;
        const name = this.#trackSig.peek();
        const sub = broadcast.track(name).subscribe({
            // max age 0 so we join at the live edge, raised after the first group
            maxAge: liveEdge ? Time.Milli(0) : MUSIC_MAX_AGE,
            priority: MUSIC_PRIORITY,
        });
        controller.signal.addEventListener(
            'abort',
            () => {
                sub.close();
                this.#decoder?.closeSource(source);
            },
            { once: true },
        );
        void followLatest(
            broadcast.track(`${name}.stats`),
            { priority: STATION_PRIORITY, signal: controller.signal },
            ([json]) => {
                const stats = JSON.parse(new TextDecoder().decode(json)) as TrackStats;
                this.#trackStats.set(source, stats);
                if (source === this.#audio?.source) this.#trackStatsSig.set(stats);
            },
        );
        this.#runAudio(sub, controller.signal, source, liveEdge).catch((err) => {
            if (!controller.signal.aborted) console.error(`${name} track failed`, err);
        });
        return { controller, source };
    }

    async #runAudio(sub: Track.Subscriber, signal: AbortSignal, source: number, liveEdge: boolean) {
        const decoder = this.#decoder!;
        let joined = !liveEdge;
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
                    const ts = frame.timestamp.asMicros();
                    const now = (performance.timeOrigin + performance.now()) * 1000;
                    if (ts < now - STALE_US) continue;
                    if (source === this.#audio?.source) this.#jitter.record(ts, position);
                    decoder.decode(source, frame.payload, ts, position === 0);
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
