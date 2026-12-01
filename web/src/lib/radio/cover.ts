// Cover art. Mirrors src/cover.rs: one track per size, each group holding a JSON header then
// the image bytes. The header's hash matches the song metadata's `cover_hash`.

/** `'original'` as embedded in the file, or a number: fit within that many pixels per side. */
export type CoverSize = 'original' | 700 | 300;

export interface Cover {
    /** Matches `Metadata.cover_hash` of the song it belongs to. */
    hash: string;
    /** Object URL of the image, valid until the radio moves on to another cover. */
    url: string;
    mime: string | null;
    width: number | null;
    height: number | null;
}

interface Header {
    hash: string;
    mime: string | null;
    width: number | null;
    height: number | null;
}

export function coverTrackName(size: CoverSize): string {
    return `cover.${size}`;
}

/** Builds a cover from a cover group's frames. The caller owns `url` and must revoke it. */
export function parseCover([header, image]: Uint8Array[]): Cover {
    if (!header || !image) throw new Error('cover group needs a header and an image frame');
    const h = JSON.parse(new TextDecoder().decode(header)) as Header;
    // Copy, since frame payloads are shared with other readers.
    const blob = new Blob([image.slice()], h.mime ? { type: h.mime } : undefined);
    return { ...h, url: URL.createObjectURL(blob) };
}
