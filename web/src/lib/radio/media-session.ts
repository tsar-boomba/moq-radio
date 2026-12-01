// Media Session API integration

import type { Cover } from './cover';
import type { Metadata, Radio } from './subscriber';

/** Returns an unbind function */
export function bindMediaSession(radio: Radio): () => void {
    if (!('mediaSession' in navigator)) return () => {};
    const session = navigator.mediaSession;

    const updateMetadata = () => {
        const meta = radio.metadata.peek();
        session.metadata = meta ? toMediaMetadata(meta, radio.cover.peek()) : null;
    };
    const updateStatus = () => {
        // report paused when stopped so the play button stays
        session.playbackState = radio.status.peek() === 'stopped' ? 'paused' : 'playing';
    };

    updateMetadata();
    updateStatus();
    const disposers = [
        radio.metadata.subscribe(updateMetadata),
        radio.cover.subscribe(updateMetadata),
        radio.status.subscribe(updateStatus),
    ];

    const handlers: [MediaSessionAction, MediaSessionActionHandler | null][] = [
        ['play', () => void radio.start().catch((err) => console.error('radio start failed', err))],
        ['pause', () => radio.stop()],
        ['stop', () => radio.stop()],
        // can't seek or skip live
        ['seekbackward', null],
        ['seekforward', null],
        ['seekto', null],
        ['previoustrack', null],
        ['nexttrack', null],
    ];
    for (const [action, handler] of handlers) setHandler(session, action, handler);

    return () => {
        for (const dispose of disposers) dispose();
        for (const [action] of handlers) setHandler(session, action, null);
        session.metadata = null;
        session.playbackState = 'none';
    };
}

function toMediaMetadata(meta: Metadata, cover: Cover | undefined): MediaMetadata {
    const { tags } = meta;
    const artists = tags.artists.length ? tags.artists : tags.album_artists;
    return new MediaMetadata({
        title: tags.title ?? 'Unknown',
        artist: artists.join(', '),
        album: tags.album ?? '',
        artwork: cover ? [toArtwork(cover)] : [],
    });
}

function toArtwork(cover: Cover): MediaImage {
    const image: MediaImage = { src: cover.url };
    if (cover.width && cover.height) image.sizes = `${cover.width}x${cover.height}`;
    if (cover.mime) image.type = cover.mime;
    return image;
}

function setHandler(
    session: MediaSession,
    action: MediaSessionAction,
    handler: MediaSessionActionHandler | null,
) {
    try {
        session.setActionHandler(action, handler);
    } catch {
        // unsupported
    }
}
