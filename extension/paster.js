import Clutter from 'gi://Clutter';
import GLib from 'gi://GLib';
import Meta from 'gi://Meta';
import Shell from 'gi://Shell';
import St from 'gi://St';
import * as Main from 'resource:///org/gnome/shell/ui/main.js';
import { getInputSourceManager } from 'resource:///org/gnome/shell/ui/status/keyboard.js';

import { needsShiftPaste, remaining, typeable } from './delivery.js';
import { hasLatinKeys, keyTypeable, splitForCommit } from './keys.js';
import { ScopeClosed } from './scope.js';

const CLIPBOARD = St.ClipboardType.CLIPBOARD;

const FOCUS_WAIT_MS     = 1500;
const MODIFIER_WAIT_MS  = 2000;
const CLIPBOARD_READ_MS = 500;
/** After activating a window, before it is ready for input. */
const FOCUS_SETTLE_MS   = 120;
/** For the new clipboard to reach the window, X11 ones via Xwayland, before the paste does. */
const CLIPBOARD_SETTLE_MS = 50;
/** The app reads the clipboard some time after the paste keys; nothing tells us when. */
const RESTORE_AFTER_MS  = 1500;
/** At least this long between two pastes, or the first would paste the second's text. */
const PASTE_GAP_MS      = 400;
/** Between committed text and key presses, which reach the window by different routes. */
const TYPE_PAUSE_MS     = 20;

// evdev codes, for layouts that have no Latin letters to look up "v" in.
const EV_LEFTCTRL = 29;
const EV_LEFTSHIFT = 42;
const EV_V = 47;

const M = Clutter.ModifierType;
/** Modifiers by the names text.js uses. */
export const MODIFIER_MASKS = {
    Super: M.SUPER_MASK | M.MOD4_MASK,
    Ctrl:  M.CONTROL_MASK,
    Shift: M.SHIFT_MASK,
    Alt:   M.MOD1_MASK,
    Meta:  M.META_MASK | M.MOD1_MASK,
    Hyper: M.HYPER_MASK,
};
const ANY_MODIFIER = Object.values(MODIFIER_MASKS).reduce((a, b) => a | b, 0);

export function currentModifiers() {
    return global.get_pointer()[2];
}

/** The text can't go into a window, so the clipboard is as far as it gets. */
class CopyOnly extends Error {}

/** A window to come back to, which may be closed in the meantime. */
class StartWindow {
    constructor(win) {
        this.win = win;
        this.app = win.get_wm_class() ?? '';
        this._id = win.connect('unmanaged', () => this.release());
    }

    get closed() {
        return this.win === null;
    }

    release() {
        this.win?.disconnect(this._id);
        this.win = null;
    }
}

/** Puts text into windows and on the clipboard. */
export class Paster {
    constructor(scope) {
        this._scope    = scope;
        this._windows  = new Set();
        // Made now rather than for the first paste: with no other keyboard
        // attached, windows only start listening once this one appears.
        this._keyboard = Clutter.get_default_backend().get_default_seat()
            .create_virtual_device(Clutter.InputDeviceType.KEYBOARD_DEVICE);
        this._pastedAt = 0;      // monotonic microseconds
        this._restore  = null;   // { saved, ours, timer } while a paste is being served

        this._selection   = global.display.get_selection();
        this._owner       = null;
        this._selectionId = this._selection.connect('owner-changed', (_sel, type, source) => {
            if (type === Meta.SelectionType.SELECTION_CLIPBOARD)
                this._owner = source;
        });
    }

    destroy() {
        this._finishRestore();
        this._selection.disconnect(this._selectionId);
        this._windows.forEach(w => w.release());
        this._windows.clear();
        this._owner = this._selection = this._keyboard = null;
    }

    /** Remember the focused window. Null when there is none. */
    trackFocused() {
        const win = global.display.focus_window;
        if (!win) return null;
        const tracked = new StartWindow(win);
        this._windows.add(tracked);
        return tracked;
    }

    untrack(tracked) {
        if (this._windows.delete(tracked))
            tracked.release();
    }

    /**
     * Deliver a text the way `plan` asks.
     *
     * @param {string} text
     * @param {object} plan - the daemon's DeliveryPlan
     * @param {StartWindow|null} start
     * @param {object} live - what live typing has already put into `start`
     * @param {string} live.typed
     * @param {boolean} live.broken - some of the text after `typed` may be there too
     * @returns {Promise<{outcome: string, why: string}>}
     */
    async deliver(text, plan, start, live = { typed: '', broken: false }) {
        try {
            const begun = live.typed !== '' || live.broken;
            if (plan.mode === 'clipboard' && !begun) {
                this._copy(text);
                return { outcome: 'copied', why: '' };
            }

            const rest = live.broken ? null : remaining(live.typed, text);
            if (rest === null)
                throw new CopyOnly('only part of it could be typed as you spoke');
            if (rest === '')
                return { outcome: 'typed', why: '' };

            const wanted = begun || plan.to_start_window ? start : null;
            const win = await this._focus(wanted, plan.to_start_window);
            if (plan.mode === 'paste' && !begun) {
                await this._paste(win, text, plan.shift_paste_apps, plan.restore_clipboard);
                return { outcome: 'pasted', why: '' };
            }
            return { outcome: await this._typeOrPaste(win, rest, plan), why: '' };
        } catch (e) {
            if (e instanceof ScopeClosed) throw e;
            if (!(e instanceof CopyOnly))
                console.error(`Transcriber: delivery failed: ${e.message}\n${e.stack}`);
            const why = e instanceof CopyOnly ? e.message : 'pasting failed';
            try {
                this._copy(text);
                return { outcome: 'copied', why };
            } catch (copyError) {
                console.error(`Transcriber: copying failed: ${copyError.message}`);
                return { outcome: 'failed', why: copyError.message };
            }
        }
    }

    /**
     * Whether live text can go into `start` right now: only while it has the
     * focus, and not while modifiers (say, of push-to-talk) would turn key
     * presses into shortcuts.
     */
    readyForLive(start) {
        return start?.win && this._hasInput(start.win) &&
            (Main.inputMethod.currentFocus || !(currentModifiers() & ANY_MODIFIER));
    }

    /**
     * Type part of a live transcript.
     *
     * @returns {Promise<boolean>} false if nothing was typed because the text
     *   has characters that can't be; throws if it stopped halfway
     */
    typeLive(start, text) {
        return this._type(start.win, typeable(text, false));
    }

    // ── Target window ────────────────────────────────────────────────────────

    /** The keyboard really goes to `win`, not to a dialog or menu of the Shell. */
    _hasInput(win) {
        return Main.actionMode === Shell.ActionMode.NORMAL && global.display.focus_window === win;
    }

    async _focus(wanted, activate) {
        if (wanted?.closed)
            throw new CopyOnly('the window you started in was closed');

        if (wanted && !this._hasInput(wanted.win)) {
            if (!activate)
                throw new CopyOnly('you moved to another window');
            Main.activateWindow(wanted.win);
            const focused = await this._scope.until(
                () => wanted.closed || this._hasInput(wanted.win), FOCUS_WAIT_MS);
            if (wanted.closed)
                throw new CopyOnly('the window you started in was closed');
            if (!focused)
                throw new CopyOnly('the window you started in could not be focused');
            await this._scope.sleep(FOCUS_SETTLE_MS);
            return wanted.win;
        }

        const win = wanted?.win ?? global.display.focus_window;
        if (!win || !this._hasInput(win))
            throw new CopyOnly('no window was focused');
        return win;
    }

    /** Keys still held from the hotkey would combine with the ones we send. */
    async _readyForKeys(win) {
        if (!await this._scope.until(() => !(currentModifiers() & ANY_MODIFIER), MODIFIER_WAIT_MS))
            throw new CopyOnly('a modifier key was held down');
        this._checkFocus(win);
    }

    _checkFocus(win) {
        if (!this._hasInput(win))
            throw new CopyOnly('the focus moved to another window');
    }

    // ── Clipboard ────────────────────────────────────────────────────────────

    /** Set the clipboard; returns our selection source, to tell if it is still ours. */
    _copy(text) {
        this._dropRestore();
        St.Clipboard.get_default().set_text(CLIPBOARD, text);
        return this._owner;
    }

    async _paste(win, text, shiftPasteApps, restore) {
        await this._scope.until(() => GLib.get_monotonic_time() - this._pastedAt > PASTE_GAP_MS * 1000);
        await this._readyForKeys(win);
        // While an earlier paste is still being served the clipboard holds our
        // own text; what the user had is what that paste saved.
        const pending = this._restoreIsOurs() ? this._restore.saved : null;
        const saved   = restore ? pending ?? await this._readClipboard() : null;
        const ours    = this._copy(text);
        await this._scope.sleep(CLIPBOARD_SETTLE_MS);
        await this._readyForKeys(win);

        this._pressPaste(needsShiftPaste(win.get_wm_class() ?? '', shiftPasteApps));
        this._pastedAt = GLib.get_monotonic_time();
        if (saved) {
            this._restore = {
                saved, ours,
                timer: this._scope.after(RESTORE_AFTER_MS, () => this._finishRestore()),
            };
        }
    }

    /** What is on the clipboard, or null if it is empty or can't be put back. */
    async _readClipboard() {
        const clipboard = St.Clipboard.get_default();
        const types     = clipboard.get_mimetypes(CLIPBOARD);
        // A password manager marks and later clears its copies. Putting one
        // back would strip the mark and leave the password there for good.
        if (types.includes('x-kde-passwordManagerHint')) return null;

        let result, done = false;
        if (types.some(t => t.startsWith('text/plain') || t === 'UTF8_STRING' || t === 'STRING')) {
            clipboard.get_text(CLIPBOARD, (_c, text) => {
                result = text ? { text } : null;
                done = true;
            });
        } else {
            const type = types.find(t => t === 'image/png') ?? types.find(t => t.startsWith('image/')) ?? types[0];
            if (!type) return null;
            clipboard.get_content(CLIPBOARD, type, (_c, bytes) => {
                // The bytes are only ours during this call.
                result = bytes?.get_size() ? { type, data: bytes.toArray() } : null;
                done = true;
            });
        }
        // The app that owns the clipboard may be hanging.
        await this._scope.until(() => done, CLIPBOARD_READ_MS);
        return result ?? null;
    }

    _restoreIsOurs() {
        return this._restore !== null && this._owner === this._restore.ours;
    }

    _finishRestore() {
        if (this._restoreIsOurs()) {
            const { text, type, data } = this._restore.saved;
            const clipboard = St.Clipboard.get_default();
            if (data) clipboard.set_content(CLIPBOARD, type, new GLib.Bytes(data));
            else      clipboard.set_text(CLIPBOARD, text);
        }
        this._dropRestore();
    }

    _dropRestore() {
        if (this._restore) this._scope.clear(this._restore.timer);
        this._restore = null;
    }

    // ── Keyboard ─────────────────────────────────────────────────────────────

    _latinLayout() {
        return hasLatinKeys(getInputSourceManager().currentSource?.xkbId ?? 'us');
    }

    _pressPaste(shift) {
        const device = this._keyboard;
        const [send, ctrl, shiftKey, v] = this._latinLayout()
            ? ['notify_keyval', Clutter.KEY_Control_L, Clutter.KEY_Shift_L, Clutter.KEY_v]
            : ['notify_key', EV_LEFTCTRL, EV_LEFTSHIFT, EV_V];
        const keys    = shift ? [ctrl, shiftKey, v] : [ctrl, v];
        const pressed = [];
        try {
            for (const key of keys) {
                pressed.push(key);
                device[send](GLib.get_monotonic_time(), key, Clutter.KeyState.PRESSED);
            }
        } finally {
            for (const key of pressed.reverse())
                device[send](GLib.get_monotonic_time(), key, Clutter.KeyState.RELEASED);
        }
    }

    _tap(keyval) {
        const device = this._keyboard;
        try {
            device.notify_keyval(GLib.get_monotonic_time(), keyval, Clutter.KeyState.PRESSED);
        } finally {
            device.notify_keyval(GLib.get_monotonic_time(), keyval, Clutter.KeyState.RELEASED);
        }
    }

    /**
     * Type `text` into `win`: through the input method where the window takes
     * it, which works for any character on any layout, else as key presses.
     *
     * @returns {Promise<boolean>} false if nothing was typed because the
     *   keyboard layout can't produce the text
     */
    async _type(win, text) {
        // Control characters other than tab and newline would act as shortcuts.
        // eslint-disable-next-line no-control-regex
        const clean = text.replace(/[\x00-\x08\x0b-\x1f\x7f-\x9f]/g, '');
        const x11   = Meta.is_wayland_compositor ? !Meta.is_wayland_compositor() : false;
        // Only X11 sessions can press keys the layout doesn't have; Mutter
        // drops them without a word on Wayland.
        const byKeys = () => !(currentModifiers() & M.LOCK_MASK) &&
            (x11 || (this._latinLayout() && keyTypeable(clean)));
        if (!Main.inputMethod.currentFocus && !byKeys())
            return false;

        for (const [i, line] of clean.split('\n').entries()) {
            if (i > 0) {
                await this._readyForKeys(win);
                this._tap(Clutter.KEY_Return);
                await this._scope.sleep(TYPE_PAUSE_MS);
            }
            for (const part of splitForCommit(line)) {
                if (Main.inputMethod.currentFocus) {
                    this._checkFocus(win);
                    Main.inputMethod.commit(part);
                } else if (byKeys()) {
                    await this._readyForKeys(win);
                    for (const char of part)
                        this._tap(char === '\t' ? Clutter.KEY_Tab : Clutter.unicode_to_keysym(char.codePointAt(0)));
                } else {
                    throw new CopyOnly('the window stopped accepting typed text');
                }
                await this._scope.sleep(TYPE_PAUSE_MS);
            }
        }
        return true;
    }

    async _typeOrPaste(win, text, plan) {
        if (await this._type(win, typeable(text, plan.type_newlines)))
            return 'typed';
        // Someone who picked typing doesn't expect the clipboard to change.
        await this._paste(win, text, plan.shift_paste_apps, true);
        return 'pasted';
    }
}
