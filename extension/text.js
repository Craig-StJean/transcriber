// Wording and accelerator parsing. No Shell imports, so it can be tested.

export const OUTDATED =
    'The old version of Transcriber is still running. Log out and back in, or run: ' +
    'systemctl --user restart transcriber-daemon';

const ERROR_MAX_CHARS = 220;

/** Shown while a session is in the given state; also the set of busy states. */
export const BUSY_LABELS = {
    Recording:      '',
    Transcribing:   'Transcribing…',
    PostProcessing: 'Polishing…',
    Streaming:      'Finishing…',
};

export function isBusy(state) {
    return Object.hasOwn(BUSY_LABELS, state);
}

/** 75 → "1:15". */
export function elapsed(seconds) {
    const s = Math.max(0, Math.floor(seconds));
    return `${Math.floor(s / 60)}:${String(s % 60).padStart(2, '0')}`;
}

/** How long a message needs to stay up to be read. */
export function readingTime(text) {
    return Math.min(12000, Math.max(1200, 600 + text.length * 65));
}

/** First line of an error, without D-Bus noise, cut to fit the overlay. */
export function errorText(message) {
    const s = (message ?? '').trim().split('\n')[0].replace(/^GDBus\.Error:\S+:\s*/, '').trim();
    if (!s) return 'Something went wrong. See the history in Transcriber Settings.';
    return s.length > ERROR_MAX_CHARS ? `${s.slice(0, ERROR_MAX_CHARS - 1).trimEnd()}…` : s;
}

/**
 * What to tell the user about a failed call.
 *
 * @param {string} name - D-Bus error name, '' if the bus didn't give one
 * @param {string} message
 */
export function callErrorText(name, message) {
    if (name.endsWith('.UnknownMethod'))
        return OUTDATED;
    if (name.endsWith('.ServiceUnknown'))
        return 'Transcriber is not installed properly. Run its installer again.';
    if (name.includes('.Spawn.') || name.startsWith('org.freedesktop.systemd1.') ||
        name.endsWith('.TimedOut') || name.endsWith('.NoReply'))
        return 'Transcriber did not start. To see why, run: journalctl --user -u transcriber-daemon';
    return errorText(message);
}

/**
 * @param {string} outcome - as reported to the daemon
 * @param {string} why - why the text was only copied, '' if that was the plan
 */
export function deliveryText(outcome, why) {
    switch (outcome) {
    case 'pasted': return 'Pasted';
    case 'typed':  return 'Typed';
    case 'copied': return why ? `Copied, because ${why}. Paste it where you want it.` : 'Copied';
    default:       return 'Could not deliver the text. It is in the history in Transcriber Settings.';
    }
}

/**
 * @param {string} reason
 * @param {boolean} recoverable
 * @param {string} recoverKey - label of the recover shortcut, '' if unset
 */
export function discardText(reason, recoverable, recoverKey) {
    if (reason === 'no-speech') return 'No speech heard';
    if (!recoverable)           return 'Cancelled';
    return recoverKey
        ? `Cancelled. Press ${recoverKey} to get it back.`
        : 'Cancelled. You can still get it back in Transcriber Settings, under History.';
}

const MODIFIERS = {
    super: 'Super', control: 'Ctrl', ctrl: 'Ctrl', primary: 'Ctrl', shift: 'Shift',
    alt: 'Alt', mod1: 'Alt', meta: 'Meta', hyper: 'Hyper',
};

const KEY_LABELS = {
    apostrophe: "'", comma: ',', period: '.', slash: '/', backslash: '\\', semicolon: ';', grave: '`',
    minus: '-', equal: '=', bracketleft: '[', bracketright: ']', space: 'Space', Return: 'Enter',
};

/** Canonical modifier names of a GTK accelerator: "<Super>x" → ["Super"]. */
export function accelModifiers(accel) {
    return [...(accel ?? '').matchAll(/<([^>]+)>/g)]
        .map(([, name]) => MODIFIERS[name.toLowerCase()])
        .filter(name => name);
}

/** "<Super><Shift>apostrophe" → "Super+Shift+'"; '' for an unset shortcut. */
export function accelLabel(accel) {
    const key = (accel ?? '').replace(/<[^>]+>/g, '');
    if (!key) return '';
    const label = KEY_LABELS[key] ?? (key.length === 1 ? key.toUpperCase() : key);
    return [...accelModifiers(accel), label].join('+');
}
