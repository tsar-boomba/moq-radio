// Tiny Audio Format: the header at the start of the first frame of each music group.
// Mirrors src/taf.rs.
//
// TOC byte: xFFFCCSS
// - FFF: codec. 000 Opus, 001 FLAC (+extra data), 010 AAC-LC (+extra data), 011 MP3
// - CC:  channels. 00 stereo, 01 mono
// - SS:  sample rate. 00 48kHz, 01 44.1kHz
// Codecs with extra data follow the TOC with a length byte, then that many bytes.

export type TafCodec = 'opus' | 'flac' | 'aac' | 'mp3';

export interface Taf {
    codec: TafCodec;
    sampleRate: number;
    channels: number;
    extraData?: Uint8Array;
    /** Bytes the header took up, i.e. where the codec data starts. */
    length: number;
}

const CODECS: TafCodec[] = ['opus', 'flac', 'aac', 'mp3'];

export function decodeTaf(data: Uint8Array): Taf {
    if (data.length < 1) throw new Error('TAF: data empty');
    const toc = data[0];

    const sampleRate = [48_000, 44_100][toc & 0b11];
    if (sampleRate === undefined) throw new Error('TAF: invalid sample rate bits');

    // Rust masks only one channel bit (1 << 2); do the same.
    const channels = (toc & 0b100) === 0 ? 2 : 1;

    const codec = CODECS[(toc >> 4) & 0b111];
    if (codec === undefined) throw new Error('TAF: invalid codec bits');

    const taf: Taf = { codec, sampleRate, channels, length: 1 };
    if (codec === 'flac' || codec === 'aac') {
        if (data.length < 2) throw new Error('TAF: data too short');
        const len = data[1];
        if (data.length < 2 + len) throw new Error('TAF: data too short for extra data');
        taf.extraData = data.slice(2, 2 + len);
        taf.length = 2 + len;
    }
    return taf;
}

/** Whether two frames start with the same TAF header. */
export function sameTaf(a: Uint8Array, b: Uint8Array): boolean {
    if (a.length !== b.length) return false;
    for (let i = 0; i < a.length; i++) if (a[i] !== b[i]) return false;
    return true;
}

export function decoderConfig(taf: Taf): AudioDecoderConfig {
    const base = { sampleRate: taf.sampleRate, numberOfChannels: taf.channels };
    switch (taf.codec) {
        case 'opus':
            // No description: plain Opus packets, mono/stereo mapping family 0.
            return { ...base, codec: 'opus' };
        case 'mp3':
            return { ...base, codec: 'mp3' };
        case 'aac':
            // Extra data is the AudioSpecificConfig, which WebCodecs takes as-is.
            return { ...base, codec: 'mp4a.40.2', description: taf.extraData };
        case 'flac':
            return { ...base, codec: 'flac', description: flacDescription(taf.extraData!) };
    }
}

/**
 * WebCodecs wants "fLaC" followed by the metadata blocks. Symphonia hands us the bare
 * 34-byte STREAMINFO body, so wrap it in a block header (last block, type 0).
 */
function flacDescription(extra: Uint8Array): Uint8Array {
    const out = new Uint8Array(4 + 4 + extra.length);
    out.set([0x66, 0x4c, 0x61, 0x43], 0); // "fLaC"
    out[4] = 0x80; // last-metadata-block flag | STREAMINFO
    out[5] = (extra.length >> 16) & 0xff;
    out[6] = (extra.length >> 8) & 0xff;
    out[7] = extra.length & 0xff;
    out.set(extra, 8);
    return out;
}
