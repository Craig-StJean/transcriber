// Rules for getting text into a window. A mirror of core/src/delivery.rs;
// tests/delivery.js fails if the two drift apart. No Shell imports, so the
// tests can load it with plain gjs.

/**
 * Window classes that paste with Ctrl+Shift+V. Lowercase: windows report their
 * class in whatever case the app chose ("org.gnome.Ptyxis").
 */
export const SHIFT_PASTE_APPS = new Set([
    'alacritty', 'com.mitchellh.ghostty', 'deepin-terminal', 'dev.warp.warp', 'foot', 'footclient', 'ghostty',
    'gnome-terminal', 'gnome-terminal-server', 'guake', 'io.elementary.terminal', 'kgx', 'kitty', 'konsole',
    'lxterminal', 'mate-terminal', 'org.gnome.console', 'org.gnome.ptyxis', 'org.gnome.terminal', 'org.kde.konsole',
    'org.wezfurlong.wezterm', 'st-256color', 'tabby', 'terminator', 'tilda', 'tilix', 'urxvt', 'wezterm',
    'xfce4-terminal', 'xterm', 'yakuake',
    // Editors with a built-in terminal, where Ctrl+V doesn't reach the shell
    // but Ctrl+Shift+V pastes in both.
    'antigravity', 'code', 'cursor', 'dev.zed.zed', 'vscodium', 'windsurf', 'zed',
]);

/**
 * Whether `app` (a window class) pastes with Ctrl+Shift+V.
 *
 * @param {string} app
 * @param {string[]} extra - the user's own list; may use `*` wildcards
 */
export function needsShiftPaste(app, extra = []) {
    const lower = app.toLowerCase();
    return SHIFT_PASTE_APPS.has(lower) || extra.some(p => appMatches(p, lower));
}

/** Case-insensitive match where `*` stands for any run of characters. */
export function appMatches(pattern, app) {
    const p = pattern.trim().toLowerCase();
    const s = app.trim().toLowerCase();
    if (!p) return false;
    const parts = p.split('*');
    if (parts.length === 1) return p === s;

    // Matching each piece at its first possible place is enough, and unlike a
    // regular expression can't blow up on a pattern like "*a*a*a*a*".
    const first = parts.shift();
    const last  = parts.pop();
    if (s.length < first.length + last.length || !s.startsWith(first) || !s.endsWith(last))
        return false;
    const end = s.length - last.length;
    let at = first.length;
    for (const part of parts) {
        const i = s.indexOf(part, at);
        if (i < 0 || i + part.length > end) return false;
        at = i + part.length;
    }
    return true;
}

/**
 * Text as it should be typed: with newlines flattened to spaces unless the
 * user opted in to sending them as Enter.
 */
export function typeable(text, newlines) {
    if (newlines)
        return text.replaceAll('\r\n', '\n');
    let out = text.split('\n').map(l => l.trim()).filter(l => l).join(' ');
    // A chunk of a live transcript may start or end with the space that
    // separates it from its neighbour.
    if (out && text.startsWith(' ')) out = ` ${out}`;
    if (out && text.endsWith(' '))   out = `${out} `;
    return out;
}

/**
 * What is left to type of a cumulative transcript: '' for nothing, or null if
 * the text no longer extends what was typed, which typing more can't correct.
 */
export function remaining(typed, full) {
    return full.startsWith(typed) ? full.slice(typed.length) : null;
}
