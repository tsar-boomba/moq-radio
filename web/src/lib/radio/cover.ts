// Cover art, mirrors src/cover.rs. Groups are a JSON header then the image

/** Max pixels per side */
export type CoverSize = 'original' | 700 | 300;

export interface Cover {
    /** Matches `Metadata.cover_hash` */
    hash: string;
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

/** Caller must revoke `url` */
export function parseCover([header, image]: Uint8Array[]): Cover {
    if (!header || !image) throw new Error('cover group needs a header and an image frame');
    const h = JSON.parse(new TextDecoder().decode(header)) as Header;
    // copy, payloads are shared
    const blob = new Blob([image.slice()], h.mime ? { type: h.mime } : undefined);
    return { ...h, url: URL.createObjectURL(blob) };
}
