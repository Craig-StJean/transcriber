import Clutter from 'gi://Clutter';
import GLib from 'gi://GLib';
import Pango from 'gi://Pango';
import St from 'gi://St';
import { MonitorConstraint } from 'resource:///org/gnome/shell/ui/layout.js';
import * as Main from 'resource:///org/gnome/shell/ui/main.js';

import { elapsed } from './text.js';

const N_BARS       = 8;
const DIM          = 60;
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
        this._area     = null;   // covers the monitor, so that it lays out the box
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
        this._meter.show();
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
        this._meter.hide();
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
        this._area?.destroy();
        this._area = this._monitor = this._box = this._meter = this._bars = this._clock = this._label = null;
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
        if (this._box) {
            this._box.remove_all_transitions();
            this._box.opacity = 255;
        } else {
            this._build();
        }
        this._place();
        return true;
    }

    _build() {
        // Not a horizontal St.BoxLayout: that wouldn't grow for a wrapped label.
        this._box = new St.Widget({
            style_class: 'transcriber-overlay',
            layout_manager: new Clutter.BinLayout(),
            x_align: Clutter.ActorAlign.CENTER,
            x_expand: true,
            y_expand: true,
        });

        this._meter = new St.BoxLayout({ style_class: 'transcriber-meter' });
        this._bars  = new St.BoxLayout({ style_class: 'transcriber-bars', y_align: Clutter.ActorAlign.CENTER });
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

        this._meter.add_child(this._bars);
        this._meter.add_child(this._clock);
        this._box.add_child(this._meter);
        this._box.add_child(this._label);

        this._monitor = new MonitorConstraint({ primary: true });
        this._area    = new St.Widget({
            style_class: 'transcriber-area', layout_manager: new Clutter.BinLayout(), reactive: false,
        });
        this._area.add_constraint(this._monitor);
        this._area.add_child(this._box);
        Main.uiGroup.add_child(this._area);

        if (St.Settings.get().enable_animations) {
            this._box.opacity = 0;
            this._box.ease({ opacity: 255, duration: FADE_IN_MS, mode: Clutter.AnimationMode.EASE_OUT_QUAD });
        }
    }

    _place() {
        const top = this._settings.get_string('overlay-position') === 'top';
        this._box.y_align = top ? Clutter.ActorAlign.START : Clutter.ActorAlign.END;

        if (this._settings.get_string('overlay-monitor') === 'focused')
            this._monitor.index = global.display.focus_window?.get_monitor() ?? global.display.get_current_monitor();
        else
            this._monitor.primary = true;
    }
}
