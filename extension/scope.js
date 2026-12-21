import GLib from 'gi://GLib';

const POLL_MS = 25;

/** Thrown out of a wait when its scope closes. */
export class ScopeClosed extends Error {}

/**
 * Timers and waits that all end together, so that disabling the extension
 * leaves no main loop source behind and no async function running on.
 */
export class Scope {
    constructor() {
        this._sources = new Map();   // source id → called if the scope closes first
        this._closed  = false;
    }

    get closed() {
        return this._closed;
    }

    /** Call `fn` every `ms` until it returns false. Returns an id for `clear`. */
    every(ms, fn, onClosed = null) {
        if (this._closed) {
            onClosed?.();
            return 0;
        }
        const id = GLib.timeout_add(GLib.PRIORITY_DEFAULT, ms, () => {
            if (fn() !== false && this._sources.has(id))
                return GLib.SOURCE_CONTINUE;
            this._sources.delete(id);
            return GLib.SOURCE_REMOVE;
        });
        this._sources.set(id, onClosed);
        return id;
    }

    after(ms, fn, onClosed = null) {
        return this.every(ms, () => {
            fn();
            return false;
        }, onClosed);
    }

    clear(id) {
        if (this._sources.delete(id))
            GLib.source_remove(id);
    }

    sleep(ms) {
        return new Promise((resolve, reject) => {
            this.after(ms, resolve, () => reject(new ScopeClosed()));
        });
    }

    /** Wait for `test()` to hold; resolves to whether it did within `ms`. */
    async until(test, ms = Infinity) {
        const deadline = GLib.get_monotonic_time() + ms * 1000;
        while (!test()) {
            if (GLib.get_monotonic_time() >= deadline) return false;
            await this.sleep(POLL_MS);
        }
        return true;
    }

    close() {
        this._closed = true;
        const pending = [...this._sources];
        this._sources.clear();
        for (const [id, onClosed] of pending) {
            GLib.source_remove(id);
            onClosed?.();
        }
    }
}
