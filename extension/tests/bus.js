import Gio from 'gi://Gio';

/** A connection to the session bus separate from the one this process shares. */
export function connect() {
    const conn = Gio.DBusConnection.new_for_address_sync(
        Gio.dbus_address_get_for_bus_sync(Gio.BusType.SESSION, null),
        Gio.DBusConnectionFlags.AUTHENTICATION_CLIENT | Gio.DBusConnectionFlags.MESSAGE_BUS_CONNECTION, null, null);
    conn.exit_on_close = false;
    return conn;
}

// The tests must never reach the user's own daemon. The bus of bus.conf can't
// start any service, which no real session bus can say of itself.
const [names] = Gio.DBus.session.call_sync('org.freedesktop.DBus', '/org/freedesktop/DBus', 'org.freedesktop.DBus',
    'ListActivatableNames', null, null, Gio.DBusCallFlags.NONE, -1, null).deepUnpack();
if (names.some(name => name !== 'org.freedesktop.DBus'))
    throw new Error('Run me with: dbus-run-session --config-file=extension/tests/bus.conf -- gjs -m extension/tests/run.js');
