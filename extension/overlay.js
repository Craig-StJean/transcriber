import Clutter from 'gi://Clutter';
import GLib from 'gi://GLib';
import Pango from 'gi://Pango';
import St from 'gi://St';
import * as Main from 'resource:///org/gnome/shell/ui/main.js';

import { elapsed } from './text.js';

const N_BARS       = 8;
const DIM          = 60;
const EDGE_MARGIN  = 100;
const CLOCK_TICK_MS = 250;
const FADE_IN_MS   = 120;
const FADE_OUT_MS  = 400;

/** The pill at the edge of the screen: level meter and clock, or a message. */
export class RecordingOverlay {
    /**
     * @param {Scope} scope
     * @param {Gio.Settings} settings
     */
    constructor(scope, settings) {
        this._scope    = scope;
        this._settings = settings;
        this._box      = null;
        this._hideId   = 0;
        this._clockId  = 0;
    }

    /**
     * Show the level meter, with the time since `startedAt` (monotonic
     * microseconds), or no clock if it is null.
     */
    recording(startedAt) {
        if (!this._prepare()) return;
        this._label.hide();
        this._bars.show();
        this.setLevel(0);
        this._clock.visible = startedAt !== null;
        if (startedAt === null) return;
        const tick = () => {
            this._clock.text = elapsed((GLib.get_monotonic_time() - startedAt) / 1e6);
        };
        tick();
        this._clockId = this._scope.every(CLOCK_TICK_MS, tick);
    }

    /** Show a message until something else is shown. */
    status(message) {
        if (!this._prepare()) return;
        this._bars.hide();
        this._clock.hide();
        this._label.text = message;
        this._label.show();
    }

    /** Show a message for `ms`. */
    flash(message, ms) {
        this.status(message);
        this._hideId = this._scope.after(ms, () => {
            this._hideId = 0;
            this.hide();
        });
    }

    /** Update the level meter, 0 to 1. */
    setLevel(level) {
        if (!this._box) return;
        const lit = Math.round(level * N_BARS);
        this._bars.get_children().forEach((bar, i) => {
            bar.opacity = i < lit ? 255 : DIM;
        });
    }

    hide() {
        this._stopTimers();
        const box = this._box;
        if (!box) return;
        if (!St.Settings.get().enable_animations) {
            this.destroy();
            return;
        }
        box.ease({
            opacity: 0,
            duration: FADE_OUT_MS,
            mode: Clutter.AnimationMode.EASE_OUT_QUAD,
            // Showing something else cancels the transition, which also ends
            // up here, with the box in use again.
            onStopped: finished => {
                if (finished && this._box === box) this.destroy();
            },
        });
    }

    destroy() {
        this._stopTimers();
        this._box?.destroy();
        this._box = this._bars = this._clock = this._label = null;
    }

    // ── internals ────────────────────────────────────────────────────────────

    _stopTimers() {
        this._scope.clear(this._hideId);
        this._scope.clear(this._clockId);
        this._hideId = this._clockId = 0;
    }

    /** Get the box on screen, opaque and without timers. False with no monitor. */
    _prepare() {
        this._stopTimers();
        if (!Main.layoutManager.primaryMonitor) return false;
        if (!this._box) {
            this._build();
        } else {
            this._box.remove_all_transitions();
            if (this._placed) this._box.opacity = 255;
        }
        return true;
    }

    _build() {
        this._box = new St.BoxLayout({
            style_class: 'transcriber-overlay',
            reactive: false,
            // Until the first allocation says how big it is and so where it goes.
            opacity: 0,
        });
        this._placed = false;

        this._bars = new St.BoxLayout({ style_class: 'transcriber-bars', y_align: Clutter.ActorAlign.CENTER });
        for (let i = 0; i < N_BARS; i++)
            this._bars.add_child(new St.Widget({ style_class: 'transcriber-bar', opacity: DIM }));

        this._clock = new St.Label({ style_class: 'transcriber-clock', y_align: Clutter.ActorAlign.CENTER });
        this._label = new St.Label({ style_class: 'transcriber-label', y_align: Clutter.ActorAlign.CENTER });
        this._label.clutter_text.set({
            line_wrap: true,
            line_wrap_mode: Pango.WrapMode.WORD_CHAR,
            line_alignment: Pango.Alignment.CENTER,
            ellipsize: Pango.EllipsizeMode.NONE,
        });

        this._box.add_child(this._bars);
        this._box.add_child(this._clock);
        this._box.add_child(this._label);
        Main.uiGroup.add_child(this._box);

        // The size changes with the message. Monitors may change too, which
        // moves the box the next time it is shown.
        this._box.connect('notify::allocation', () => this._place());
    }

    _monitor() {
        const { monitors, primaryMonitor } = Main.layoutManager;
        if (this._settings.get_string('overlay-monitor') !== 'focused')
            return primaryMonitor;
        const index = global.display.focus_window?.get_monitor() ?? global.display.get_current_monitor();
        return monitors[index] ?? primaryMonitor;
    }

    _place() {
        const { width, height } = this._box;
        const monitor = this._monitor();
        if (width <= 0 || height <= 0 || !monitor) return;
        const x = monitor.x + Math.round((monitor.width - width) / 2);
        const y = this._settings.get_string('overlay-position') === 'top'
            ? monitor.y + EDGE_MARGIN
            : monitor.y + monitor.height - EDGE_MARGIN - height;
        // Moving the box changes its allocation, so this runs once more after it.
        if (x !== this._box.x || y !== this._box.y)
            this._box.set_position(x, y);

        if (this._placed) return;
        this._placed = true;
        if (St.Settings.get().enable_animations) {
            this._box.ease({ opacity: 255, duration: FADE_IN_MS, mode: Clutter.AnimationMode.EASE_OUT_QUAD });
        } else {
            this._box.opacity = 255;
        }
    }
}
