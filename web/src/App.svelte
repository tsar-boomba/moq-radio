<script lang="ts">
    import { onMount } from 'svelte';
    import { reactive } from './lib/bridge.svelte';
    import { bindMediaSession, Radio, type AudioTrack } from './lib/radio';

    const radio = new Radio({
        url: 'https://cdn.moq.dev/anon/moq-radio/test',
        broadcast: 'ibomb',
    });

    const status = reactive(radio.status);
    const metadata = reactive(radio.metadata);
    const codec = reactive(radio.codec);
    const stats = reactive(radio.stats);
    const cover = reactive(radio.cover);
    const station = reactive(radio.station);
    const track = reactive(radio.track);
    const trackStats = reactive(radio.trackStats);

    let volume = $state(1);
    $effect(() => {
        radio.volume = volume;
    });

    onMount(() => {
        const unbind = bindMediaSession(radio);
        return () => {
            unbind();
            radio.stop();
        };
    });

    const tags = $derived(metadata.current?.tags);
    const jitter = $derived(stats.current.jitter);
    const artists = $derived(
        tags ? (tags.artists.length ? tags.artists : tags.album_artists).join(', ') : '',
    );

    function toggle() {
        if (status.current === 'stopped') radio.start().catch((err) => console.error(err));
        else radio.stop();
    }

    function kbps(bits: number): string {
        return `${Math.round(bits / 1000)} kbps`;
    }

    function ms(value: number): string {
        return Number.isNaN(value) ? '-' : `${Math.round(value)} ms`;
    }

    function duration(micros: number): string {
        const s = Math.round(micros / 1e6);
        return `${Math.floor(s / 60)}:${String(s % 60).padStart(2, '0')}`;
    }
</script>

<main>
    <h1>moq-radio</h1>

    <section class="controls">
        <button onclick={toggle}>{status.current === 'stopped' ? 'Play' : 'Stop'}</button>
        <label>
            Volume
            <input type="range" min="0" max="1" step="0.01" bind:value={volume} />
        </label>
        <label>
            Track
            <select
                value={track.current}
                onchange={(e) => radio.selectTrack(e.currentTarget.value as AudioTrack)}
            >
                <option value="music">Music</option>
                <option value="radio">Radio</option>
                <option value="voice" disabled={!station.current?.voice}>Voice</option>
            </select>
        </label>
        <span>{status.current}</span>
    </section>

    <section>
        <h2>Now playing</h2>
        {#if cover.current}
            <img class="cover" src={cover.current.url} alt="Cover art" />
        {/if}
        {#if tags}
            <dl>
                <dt>Title</dt>
                <dd>{tags.title ?? 'Unknown'}</dd>
                <dt>Artist</dt>
                <dd>{artists || 'Unknown'}</dd>
                <dt>Album</dt>
                <dd>{tags.album ?? 'Unknown'}{tags.year ? ` (${tags.year})` : ''}</dd>
                <dt>Length</dt>
                <dd>{duration(metadata.current!.duration_micros)}</dd>
            </dl>
        {:else}
            <p>Nothing yet.</p>
        {/if}
    </section>

    <section>
        <h2>Station</h2>
        {#if station.current}
            <dl>
                <dt>Listening</dt>
                <dd>{station.current.listeners}</dd>
                <dt>Peak listeners</dt>
                <dd>{station.current.peak_listeners}</dd>
                <dt>Songs played</dt>
                <dd>{station.current.songs_played}</dd>
                <dt>On air since</dt>
                <dd>{new Date(station.current.started_at).toLocaleString()}</dd>
                <dt>Voice</dt>
                <dd>
                    {station.current.voice ? (station.current.live ? 'on air' : 'quiet') : 'none'}
                </dd>
            </dl>
        {:else}
            <p>No stats yet.</p>
        {/if}
    </section>

    <section>
        <h2>Stream</h2>
        <dl>
            <dt>Codec</dt>
            <dd>
                {codec.current
                    ? `${codec.current.codec}, ${codec.current.sampleRate} Hz, ${codec.current.channels === 1 ? 'mono' : 'stereo'}`
                    : '-'}
            </dd>
            {#if trackStats.current}
                {@const t = trackStats.current}
                <dt>Format</dt>
                <dd>
                    {t.codec}{t.container ? ` in ${t.container}` : ''}, {t.sample_rate} Hz,
                    {t.channels === 1 ? 'mono' : 'stereo'}{t.bits_per_sample
                        ? `, ${t.bits_per_sample}-bit`
                        : ''}
                </dd>
                <dt>Bitrate</dt>
                <dd>
                    {kbps(t.bitrate)}{t.target_bitrate ? ` (target ${kbps(t.target_bitrate)})` : ''}
                </dd>
                <dt>Frames / groups</dt>
                <dd>{t.frame_ms.toFixed(1)} ms / {t.group_ms} ms</dd>
                <dt>Publish delay</dt>
                <dd>
                    {t.publish_delay_ms} ms{t.mix_delay_ms !== null
                        ? ` (mixing ${t.mix_delay_ms} ms behind)`
                        : ''}
                </dd>
                {#if t.gain_db !== null}
                    <dt>Voice gain</dt>
                    <dd>+{t.gain_db} dB</dd>
                {/if}
            {/if}
            <dt>Buffered</dt>
            <dd>{stats.current.buffered.toFixed(2)} s</dd>
            <dt>Underruns</dt>
            <dd>{stats.current.underruns}</dd>
            <dt>Dropped</dt>
            <dd>{stats.current.dropped}</dd>
            <dt>Drift correction</dt>
            <dd>{((stats.current.rate - 1) * 100).toFixed(3)}%</dd>
            <dt>Transport</dt>
            <dd>{stats.current.transport ?? '-'}</dd>
            <dt>Device latency</dt>
            <dd>{ms(stats.current.deviceLatency * 1000)}</dd>
        </dl>
    </section>

    <section>
        <h2>Arrival jitter (last 10 s)</h2>
        {#if jitter}
            <dl>
                <dt>Late by, p50 / p95 / p99</dt>
                <dd>{ms(jitter.p50)} / {ms(jitter.p95)} / {ms(jitter.p99)}</dd>
                <dt>Late by, worst</dt>
                <dd>{ms(jitter.max)}</dd>
                <dt>p95 by position in group</dt>
                <dd>{jitter.byPosition.map((late, i) => `#${i}: ${ms(late)}`).join(', ')}</dd>
                <dt>One-way delay</dt>
                <dd>{ms(jitter.minDelay)} (if clocks agree)</dd>
                <dt>Frames</dt>
                <dd>{jitter.samples}</dd>
            </dl>
        {:else}
            <p>No frames yet.</p>
        {/if}
    </section>
</main>
