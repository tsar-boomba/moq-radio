<script lang="ts">
    import { onMount } from 'svelte'
    import { reactive } from './lib/bridge.svelte'
    import { bindMediaSession, Radio } from './lib/radio'

    const radio = new Radio({
        url: 'https://cdn.moq.dev/anon/moq-radio/test',
        broadcast: 'ibomb',
    })

    const status = reactive(radio.status)
    const metadata = reactive(radio.metadata)
    const codec = reactive(radio.codec)
    const stats = reactive(radio.stats)
    const cover = reactive(radio.cover)

    let volume = $state(1)
    $effect(() => {
        radio.volume = volume
    })

    onMount(() => {
        const unbind = bindMediaSession(radio)
        return () => {
            unbind()
            radio.stop()
        }
    })

    const tags = $derived(metadata.current?.tags)
    const artists = $derived(
        tags ? (tags.artists.length ? tags.artists : tags.album_artists).join(', ') : '',
    )

    function toggle() {
        if (status.current === 'stopped') radio.start().catch((err) => console.error(err))
        else radio.stop()
    }

    function duration(micros: number): string {
        const s = Math.round(micros / 1e6)
        return `${Math.floor(s / 60)}:${String(s % 60).padStart(2, '0')}`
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
        <h2>Stream</h2>
        <dl>
            <dt>Codec</dt>
            <dd>
                {codec.current
                    ? `${codec.current.codec}, ${codec.current.sampleRate} Hz, ${codec.current.channels === 1 ? 'mono' : 'stereo'}`
                    : '-'}
            </dd>
            <dt>Buffered</dt>
            <dd>{stats.current.buffered.toFixed(2)} s</dd>
            <dt>Underruns</dt>
            <dd>{stats.current.underruns}</dd>
            <dt>Dropped</dt>
            <dd>{stats.current.dropped}</dd>
            <dt>Drift correction</dt>
            <dd>{((stats.current.rate - 1) * 100).toFixed(3)}%</dd>
        </dl>
    </section>
</main>
