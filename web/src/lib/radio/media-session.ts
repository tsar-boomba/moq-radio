// Connects a Radio to the Media Session API: song info for OS media controls, lock screens and
// hardware media keys, and play/pause/stop from them back to the radio.

import type { Cover } from './cover';
import type { Metadata, Radio } from './subscriber';

/** Keeps `navigator.mediaSession` in sync with `radio`. Returns a function that unbinds it. */
export function bindMediaSession(radio: Radio): () => void {
    if (!('mediaSession' in navigator)) return () => {};
    const session = navigator.mediaSession;

    const updateMetadata = () => {
        const meta = radio.metadata.peek();
        session.metadata = meta ? toMediaMetadata(meta, radio.cover.peek()) : null;
    };
    const updateStatus = () => {
        // A live stream has no pause; stopping is the closest thing, so report it as paused
        // to keep the play control available.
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
        // Nothing to seek or skip in a live broadcast.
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

/** Browsers throw for actions they don't support; those are simply skipped. */
function setHandler(
    session: MediaSession,
    action: MediaSessionAction,
    handler: MediaSessionActionHandler | null,
) {
    try {
        session.setActionHandler(action, handler);
    } catch {
        // Unsupported action.
    }
}
