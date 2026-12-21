import Gio from 'gi://Gio';
import GLib from 'gi://GLib';

export const BUS_NAME    = 'org.transcriber.Daemon';
export const OBJECT_PATH = '/org/transcriber/Daemon';
export const INTERFACE   = 'org.transcriber.Daemon';

/**
 * The part of the daemon's interface the extension uses, documented in
 * docs/architecture.md. Argument types for calls are taken from here.
 */
export const INTERFACE_XML = `
<node>
  <interface name="${INTERFACE}">
    <method name="Toggle"/>
    <method name="StartRecording"/>
    <method name="StopRecording"/>
    <method name="Cancel"/>
    <method name="RecoverLast"/>
    <method name="SetSessionApp">
      <arg type="t" name="session" direction="in"/>
      <arg type="s" name="app" direction="in"/>
    </method>
    <method name="ReportDelivery">
      <arg type="t" name="session" direction="in"/>
      <arg type="s" name="outcome" direction="in"/>
      <arg type="s" name="detail" direction="in"/>
    </method>
    <method name="LastText">
      <arg type="s" name="text" direction="out"/>
    </method>
    <property name="CurrentState" type="s" access="read"/>
    <property name="Version" type="s" access="read"/>
    <signal name="SessionEvent">
      <arg type="t" name="session"/>
      <arg type="s" name="event"/>
    </signal>
    <signal name="AudioLevel">
      <arg type="d" name="level"/>
    </signal>
  </interface>
</node>`;

const IFACE_INFO = Gio.DBusNodeInfo.new_for_xml(INTERFACE_XML).lookup_interface(INTERFACE);

/** The daemon opens the microphone before it answers, which can be slow on a cold start. */
const CALL_TIMEOUT_MS = 15000;

function signature(args) {
    return `(${args.map(a => a.signature).join('')})`;
}

/**
 * The daemon as seen from the Shell: calls, and its signals for as long as the
 * object lives. Creating one never starts the daemon.
 *
 * Signals are subscribed by the well-known name, once: GDBus then only lets
 * through what the name's current owner sends, across daemon restarts, and the
 * first event of a daemon we have just started can't slip by unheard.
 */
export class DaemonClient {
    /**
     * @param {object} handlers
     * @param {(session: number, event: object) => void} handlers.onEvent
     * @param {(level: number) => void} handlers.onLevel
     * @param {(state: string) => void} handlers.onConnected - the daemon
     *   (re)appeared and nothing has been heard from it yet; what it is doing
     * @param {() => void} handlers.onGone
     */
    constructor({ onEvent, onLevel, onConnected, onGone }) {
        this._bus         = Gio.DBus.session;
        this._cancellable = new Gio.Cancellable();
        this._running     = false;
        this._heard       = false;
        this._outdated    = false;

        const subscribe = (signal, handler) => this._bus.signal_subscribe(
            BUS_NAME, INTERFACE, signal, OBJECT_PATH, null, Gio.DBusSignalFlags.NONE,
            (_conn, _sender, _path, _iface, _name, params) => {
                if (params.get_type_string() !== signature(IFACE_INFO.lookup_signal(signal).args))
                    return;
                handler(...params.deepUnpack());
            });
        this._subscriptions = [
            subscribe('SessionEvent', (session, json) => {
                this._heard = true;
                const event = parseEvent(json);
                if (event) onEvent(session, event);
            }),
            subscribe('AudioLevel', onLevel),
        ];
        this._watchId = Gio.bus_watch_name(
            Gio.BusType.SESSION, BUS_NAME, Gio.BusNameWatcherFlags.NONE,
            () => this._onAppeared(onConnected),
            () => {
                const was = this._running;
                this._running = this._heard = this._outdated = false;
                if (was && !this._cancellable.is_cancelled()) onGone();
            });
    }

    /** Whether the daemon is on the bus right now. */
    get running() {
        return this._running;
    }

    /** Whether the running daemon predates the methods used here. */
    get outdated() {
        return this._outdated;
    }

    _onAppeared(onConnected) {
        this._running  = true;
        this._outdated = false;
        this._properties().then(props => {
            if (!this._running) return;
            this._outdated = !('Version' in props);
            if (!this._heard && !this._outdated)
                onConnected(props.CurrentState);
        }).catch(e => {
            if (!isCancelled(e))
                console.warn(`Transcriber: could not read the daemon's state: ${e.message}`);
        });
    }

    async _properties() {
        const [props] = await this._send(
            'org.freedesktop.DBus.Properties', 'GetAll', new GLib.Variant('(s)', [INTERFACE]), false);
        return Object.fromEntries(Object.entries(props).map(([k, v]) => [k, v.deepUnpack()]));
    }

    /**
     * Call a method of the daemon; resolves to its return values.
     *
     * @param {string} method
     * @param {Array} args
     * @param {object} options
     * @param {boolean} options.autoStart - start the daemon if it isn't running
     */
    call(method, args = [], { autoStart = false } = {}) {
        return this._send(INTERFACE, method, methodArgs(method, args), autoStart);
    }

    /** Call a method without waiting for the outcome; outlives this object. */
    post(method, args = []) {
        this._bus.call(BUS_NAME, OBJECT_PATH, INTERFACE, method, methodArgs(method, args), null,
            Gio.DBusCallFlags.NO_AUTO_START, -1, null, null);
    }

    _send(iface, method, params, autoStart) {
        return new Promise((resolve, reject) => {
            this._bus.call(
                BUS_NAME, OBJECT_PATH, iface, method, params, null,
                autoStart ? Gio.DBusCallFlags.NONE : Gio.DBusCallFlags.NO_AUTO_START,
                CALL_TIMEOUT_MS, this._cancellable,
                (bus, res) => {
                    try {
                        resolve(bus.call_finish(res).deepUnpack());
                    } catch (e) {
                        reject(e);
                    }
                });
        });
    }

    destroy() {
        this._running = false;
        this._cancellable.cancel();
        Gio.bus_unwatch_name(this._watchId);
        this._subscriptions.forEach(id => this._bus.signal_unsubscribe(id));
        this._subscriptions = [];
    }
}

function methodArgs(method, args) {
    return new GLib.Variant(signature(IFACE_INFO.lookup_method(method).in_args), args);
}

function parseEvent(json) {
    try {
        const event = JSON.parse(json);
        return typeof event?.kind === 'string' ? event : null;
    } catch {
        console.warn('Transcriber: ignoring a malformed event from the daemon');
        return null;
    }
}

export function isCancelled(e) {
    return e instanceof GLib.Error && e.matches(Gio.IOErrorEnum, Gio.IOErrorEnum.CANCELLED);
}

/** The D-Bus error name ("org.freedesktop.DBus.Error.…") of a failed call, or ''. */
export function errorName(e) {
    return e instanceof GLib.Error ? Gio.DBusError.get_remote_error(e) ?? '' : '';
}
