// Push-to-talk as a state machine. No Shell imports, so it can be tested.

/** Held for less than this, the key was tapped, not held to talk. */
export const TAP_MS = 300;

/**
 * Turns presses and releases of the push-to-talk key into what to do.
 * The caller filters out key repeat; times are in milliseconds.
 */
export class HoldKey {
    constructor() {
        this._pressedAt = null;
    }

    get held() {
        return this._pressedAt !== null;
    }

    /** @returns {'start'|'stop'} */
    press(now) {
        // A release can go unseen, e.g. when another modifier was added while
        // holding. The user pressing again then means "stop".
        if (this.held) {
            this._pressedAt = null;
            return 'stop';
        }
        this._pressedAt = now;
        return 'start';
    }

    /** @returns {'stop'|'cancel'|null} */
    release(now) {
        if (!this.held) return null;
        const tapped = now - this._pressedAt < TAP_MS;
        this._pressedAt = null;
        return tapped ? 'cancel' : 'stop';
    }

    reset() {
        this._pressedAt = null;
    }
}
