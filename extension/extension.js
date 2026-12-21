import Clutter from 'gi://Clutter';
import GLib from 'gi://GLib';
import Meta from 'gi://Meta';
import Shell from 'gi://Shell';
import * as Main from 'resource:///org/gnome/shell/ui/main.js';
import { Extension } from 'resource:///org/gnome/shell/extensions/extension.js';

import { DaemonClient, errorName, isCancelled } from './dbus.js';
import { remaining } from './delivery.js';
import { HoldKey } from './hold.js';
import { RecordingOverlay } from './overlay.js';
import { MODIFIER_MASKS, Paster, currentModifiers } from './paster.js';
import { Scope, ScopeClosed } from './scope.js';
import {
    BUSY_LABELS, OUTDATED, accelLabel, accelModifiers, callErrorText, deliveryText, discardText, errorText, isBusy,
    readingTime,
} from './text.js';

const MODIFIER_POLL_MS = 30;

/** Until a text event has told us the user's settings, for re-pasting. */
const DEFAULT_PLAN = {
    mode: 'paste', to_start_window: false, restore_clipboard: true, type_newlines: false, shift_paste_apps: [],
};

/** One recording, from the first event about it until its text is delivered. */
class Session {
    constructor(id) {
        this.id      = id;
        this.state   = 'Idle';
        this.start   = null;    // the window it was started in
        this.chunk   = '';      // live text so far
        this.live    = { typed: '', broken: false };
        this.liveEnd = false;   // no more live typing
        this.typing  = false;
        this.final   = false;   // the final text has arrived
        this.error   = '';
        this.discard = null;
    }
}

export default class TranscriberExtension extends Extension {

    enable() {
        this._settings    = this.getSettings();
        this._scope       = new Scope();
        this._overlay     = new RecordingOverlay(this._scope, this._settings);
        this._paster      = new Paster(this._scope);
        this._hold        = new HoldKey();
        this._session     = new Session(0);
        this._plan        = DEFAULT_PLAN;
        this._deliveries  = Promise.resolve();
        this._toggling    = false;
        this._tapped      = false;
        this._holdStart   = null;
        this._holdPollId  = 0;
        this._cancelBound = false;

        this._separatePushToTalk();
        this._bindShortcuts();
        this._client = new DaemonClient({
            onEvent:     (id, event) => this._onEvent(id, event),
            onLevel:     level => this._overlay.setLevel(level),
            onConnected: state => this._onConnected(state),
            onGone:      () => this._onGone(),
        });
    }

    disable() {
        // Also runs when the screen locks. With the overlay and hotkeys gone,
        // the microphone must not stay open; the text ends up in the history.
        if (this._session.state === 'Recording')
            this._client.post('StopRecording');

        this._session.liveEnd = true;
        this._unbindShortcuts();
        this._client.destroy();
        this._paster.destroy();
        this._overlay.destroy();
        this._scope.close();

        this._client     = null;
        this._paster     = null;
        this._overlay    = null;
        this._scope      = null;
        this._session    = null;
        this._hold       = null;
        this._holdStart  = null;
        this._plan       = null;
        this._deliveries = null;
        this._settings   = null;
    }

    // ── Following the daemon ─────────────────────────────────────────────────

    /** The daemon was already running, perhaps in the middle of something. */
    _onConnected(state) {
        if (isBusy(state)) this._showBusy(state, null);
        this._session.state = state;
        this._bindCancel(isBusy(state));
    }

    _onGone() {
        const wasBusy = isBusy(this._session.state);
        this._endHold();
        this._replaceSession(0);
        this._bindCancel(false);
        if (wasBusy)
            this._flash('Transcriber stopped. What you recorded so far is kept.');
    }

    _replaceSession(id) {
        const old = this._session;
        old.liveEnd = true;
        // A delivery under way still needs the window, and lets go of it itself.
        if (old.start && !old.final) this._paster.untrack(old.start);
        this._session = new Session(id);
    }

    _onEvent(id, event) {
        // Ids only grow while a daemon runs, so a lower one is a late event.
        if (id < this._session.id) return;
        if (id > this._session.id) this._replaceSession(id);
        const session = this._session;

        switch (event.kind) {
        case 'state':
            this._onState(session, event.state);
            break;
        case 'chunk':
            if (session.final || typeof event.text !== 'string') break;
            session.chunk = event.text;
            this._typeLive(session).catch(e => this._logUnlessClosed('live typing', e));
            break;
        case 'text':
            if (session.final) break;
            session.final = session.liveEnd = true;
            this._plan = { ...DEFAULT_PLAN, ...event };
            this._deliveries = this._deliveries
                .then(() => this._deliver(session, event.text, this._plan))
                .catch(e => this._logUnlessClosed('delivery', e));
            break;
        case 'error':
            session.error = event.message;
            break;
        case 'discarded':
            session.discard = event;
            break;
        }
    }

    _onState(session, state) {
        const previous = session.state;
        session.state = state;
        this._bindCancel(isBusy(state));
        if (previous === 'Recording' && state !== 'Recording') this._endHold();

        if (isBusy(state)) {
            // Recovering an old recording starts in Transcribing.
            if (!isBusy(previous) && !session.start)
                session.start = this._paster.trackFocused();
            if (state === 'Recording' && previous !== 'Recording') {
                this._send('SetSessionApp', [session.id, session.start?.app ?? '']);
                this._showBusy(state, GLib.get_monotonic_time());
            } else {
                this._showBusy(state, null);
            }
            return;
        }

        session.liveEnd = true;
        if (session.start && !session.final) {
            this._paster.untrack(session.start);
            session.start = null;
        }
        if (state === 'Error')
            this._flash(errorText(session.error));
        else if (session.discard)
            this._showDiscarded(session.discard);
        else if (isBusy(previous) && !session.final)
            this._overlay.hide();
        // After the text, "Done" adds nothing: the delivery says how it went.
    }

    _showBusy(state, startedAt) {
        if (state === 'Recording') this._overlay.recording(startedAt);
        else                       this._overlay.status(BUSY_LABELS[state]);
    }

    _showDiscarded(discard) {
        const tapped = this._tapped;
        this._tapped = false;
        if (tapped && discard.reason === 'cancelled')
            this._flash('Hold the shortcut down while you speak');
        else
            this._flash(discardText(discard.reason, discard.recoverable,
                accelLabel(this._settings.get_strv('recover-last')[0])));
    }

    _flash(message) {
        this._overlay.flash(message, readingTime(message));
    }

    /** Say something unless that would cover up a session in progress. */
    _flashIfIdle(message) {
        if (!isBusy(this._session.state)) this._flash(message);
    }

    // ── Delivery ─────────────────────────────────────────────────────────────

    /** Type live text as it comes in, always catching up to the latest. */
    async _typeLive(session) {
        if (session.typing) return;
        session.typing = true;
        try {
            while (!session.liveEnd) {
                const text  = session.chunk;
                const delta = remaining(session.live.typed, text);
                if (delta === '') return;
                // The rest is left to the final text, which may be able to paste it.
                if (delta === null) {
                    session.liveEnd = true;
                    return;
                }
                await this._scope.until(() => session.liveEnd || this._paster.readyForLive(session.start));
                if (session.liveEnd || text !== session.chunk) continue;
                if (await this._paster.typeLive(session.start, delta))
                    session.live.typed = text;
                else
                    session.liveEnd = true;
            }
        } catch (e) {
            // Some of it may be in the window, but not how much.
            session.live.broken = session.liveEnd = true;
            throw e;
        } finally {
            session.typing = false;
        }
    }

    async _deliver(session, text, plan) {
        if (!this._scope) return;
        await this._scope.until(() => !session.typing);
        const { outcome, why } = await this._paster.deliver(text, plan, session.start, session.live);
        if (!this._client) return;
        if (session.start) this._paster.untrack(session.start);
        this._send('ReportDelivery', [session.id, outcome, why]);
        if (this._session === session || !isBusy(this._session.state))
            this._flash(deliveryText(outcome, why));
    }

    async _repasteLast() {
        const [text] = await this._client.call('LastText', [], { autoStart: true });
        if (!text) {
            this._flashIfIdle('There is no text to paste yet');
            return;
        }
        // Asking to paste again means into the window at hand, also for
        // someone who otherwise only has the text copied.
        const plan = {
            ...this._plan, to_start_window: false, mode: this._plan.mode === 'type' ? 'type' : 'paste',
        };
        const { outcome, why } = await this._paster.deliver(text, plan, null);
        if (!this._client) return;
        this._flashIfIdle(deliveryText(outcome, why));
    }

    // ── Calls ────────────────────────────────────────────────────────────────

    /** Call without telling the user if it fails. Never starts the daemon. */
    _send(method, args = []) {
        return this._client.call(method, args).catch(e => {
            if (!isCancelled(e)) console.warn(`Transcriber: ${method} failed: ${e.message}`);
        });
    }

    /**
     * Do what a hotkey asks for, starting the daemon if need be.
     *
     * @returns {Promise<boolean>} whether it worked; if not, the user was told
     */
    async _request(method) {
        if (this._client.outdated) {
            this._tellOutdated();
            return false;
        }
        if (!this._client.running)
            this._overlay.status('Starting…');
        try {
            await this._client.call(method, [], { autoStart: true });
            return true;
        } catch (e) {
            if (isCancelled(e)) return false;
            const message = callErrorText(errorName(e), e.message);
            console.warn(`Transcriber: ${method} failed: ${e.message}`);
            if (message === OUTDATED) this._tellOutdated();
            else                      this._flashIfIdle(message);
            return false;
        }
    }

    _tellOutdated() {
        this._overlay.hide();
        Main.notifyError('Transcriber needs a restart', OUTDATED);
    }

    _logUnlessClosed(what, e) {
        if (!(e instanceof ScopeClosed) && !isCancelled(e))
            console.error(`Transcriber: ${what} failed: ${e.message}\n${e.stack}`);
    }

    // ── Hotkeys ──────────────────────────────────────────────────────────────

    _onToggle() {
        // Pressing again while the daemon starts up is impatience, and would
        // stop the recording the first press is about to start.
        if (this._toggling && !isBusy(this._session.state)) return;
        this._toggling = true;
        this._request('Toggle').finally(() => {
            this._toggling = false;
        });
    }

    _onCancel() {
        this._send('Cancel');
    }

    _onRecover() {
        this._request('RecoverLast');
    }

    _onRepaste() {
        this._repasteLast().catch(e => {
            if (e instanceof ScopeClosed || isCancelled(e)) return;
            console.warn(`Transcriber: pasting again failed: ${e.message}`);
            const message = callErrorText(errorName(e), e.message);
            if (message === OUTDATED) this._tellOutdated();
            else                      this._flashIfIdle(message);
        });
    }

    // Mutter reports the release only if the modifiers are still the ones of
    // the shortcut. Letting go of a modifier first is caught by polling.
    _onPushToTalk() {
        const now     = GLib.get_monotonic_time() / 1000;
        const release = Clutter.get_current_event()?.type() === Clutter.EventType.KEY_RELEASE;
        if (release) {
            this._holdAction(this._hold.release(now));
            return;
        }
        if (this._hold.press(now) === 'stop') {
            this._holdAction('stop');
            return;
        }

        const groups = accelModifiers(this._settings.get_strv('push-to-talk-key')[0]).map(m => MODIFIER_MASKS[m]);
        this._scope.clear(this._holdPollId);
        this._holdPollId = groups.length === 0 ? 0 : this._scope.every(MODIFIER_POLL_MS, () => {
            const held = currentModifiers();
            if (groups.every(mask => held & mask)) return true;
            this._holdPollId = 0;
            this._holdAction(this._hold.release(GLib.get_monotonic_time() / 1000));
            return false;
        });
        // Busy with an earlier session: the key does nothing until pressed anew.
        this._tapped    = false;
        this._holdStart = isBusy(this._session.state) ? Promise.resolve(false) : this._request('StartRecording');
    }

    async _holdAction(action) {
        this._scope.clear(this._holdPollId);
        this._holdPollId = 0;
        const start = this._holdStart;
        if (!action || !start) return;
        this._holdStart = null;
        // The release may come before the daemon has started recording.
        if (!await start || !this._client) return;
        this._tapped = action === 'cancel';
        this._send(action === 'cancel' ? 'Cancel' : 'StopRecording');
    }

    /** The session ended some other way while the key was held. */
    _endHold() {
        this._scope.clear(this._holdPollId);
        this._holdPollId = 0;
        this._holdStart  = null;
        this._hold.reset();
    }

    _bindShortcuts() {
        const flags = Meta.KeyBindingFlags;
        const bind  = (name, handler, extra = 0) => Main.wm.addKeybinding(
            name, this._settings, flags.IGNORE_AUTOREPEAT | extra, Shell.ActionMode.ALL, handler);
        bind('toggle-recording', () => this._onToggle());
        bind('push-to-talk-key', () => this._onPushToTalk(), flags.TRIGGER_RELEASE);
        bind('repaste-last',     () => this._onRepaste());
        bind('recover-last',     () => this._onRecover());
    }

    _unbindShortcuts() {
        for (const name of ['toggle-recording', 'push-to-talk-key', 'repaste-last', 'recover-last'])
            Main.wm.removeKeybinding(name);
        this._bindCancel(false);
    }

    /** Grab the cancel shortcut only while busy, so Escape keeps working elsewhere. */
    _bindCancel(bound) {
        if (bound === this._cancelBound) return;
        this._cancelBound = bound;
        if (bound) {
            Main.wm.addKeybinding(
                'cancel-recording', this._settings, Meta.KeyBindingFlags.IGNORE_AUTOREPEAT,
                Shell.ActionMode.ALL, () => this._onCancel());
        } else {
            Main.wm.removeKeybinding('cancel-recording');
        }
    }

    /** Push-to-talk used to be a mode of the toggle shortcut; give it that shortcut. */
    _separatePushToTalk() {
        if (!this._settings.get_boolean('push-to-talk')) return;
        this._settings.set_strv('push-to-talk-key', this._settings.get_strv('toggle-recording'));
        this._settings.set_strv('toggle-recording', []);
        this._settings.reset('push-to-talk');
    }
}
