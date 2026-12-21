// What the keyboard layout can type. No Shell imports, so it can be tested.

/** Layouts whose letter keys give no Latin letters. */
const NON_LATIN_LAYOUTS = new Set([
    'am', 'ara', 'bd', 'bg', 'bt', 'by', 'dz', 'et', 'ge', 'gr', 'il', 'in', 'iq', 'ir', 'kg', 'kh', 'kz', 'la',
    'lk', 'mk', 'mm', 'mn', 'mv', 'np', 'pk', 'rs', 'ru', 'sy', 'th', 'tj', 'ua',
]);

/** @param {string} xkbId - layout with optional variant, e.g. "us+dvorak" */
export function hasLatinKeys(xkbId) {
    const [layout, variant = ''] = xkbId.split('+');
    return !NON_LATIN_LAYOUTS.has(layout) || /lat|^eng$/.test(variant);
}

/** Whether a Latin layout can be relied on to have every character of `text`. */
export function keyTypeable(text) {
    return /^[\x20-\x7e\t\n]*$/.test(text);
}

/**
 * Cut text into pieces safe to commit through the input method. Wayland drops
 * a client that is sent a message over 4 kB, and a character is at most 4 bytes.
 */
export function splitForCommit(text, max = 500) {
    const chars = [...text];
    const parts = [];
    for (let i = 0; i < chars.length; i += max)
        parts.push(chars.slice(i, i + max).join(''));
    return parts;
}
