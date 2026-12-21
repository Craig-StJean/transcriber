import Gio from 'gi://Gio';
import GLib from 'gi://GLib';

import { BUS_NAME, DaemonClient, INTERFACE_XML, OBJECT_PATH, errorName } from '../dbus.js';
import { Scope } from '../scope.js';
import { connect } from './bus.js';
import { equal, repoFile, test } from './harness.js';

/** A daemon on a bus connection of its own. */
class FakeDaemon {
    constructor(xml = INTERFACE_XML) {
        this.calls = [];
        this._conn = connect();
        this.CurrentState = 'Idle';
        this.Version = '2.0.0';
        this._object = Gio.DBusExportedObject.wrapJSObject(xml, this);
        this._object.export(this._conn, OBJECT_PATH);
    }

    own() {
        this._conn.call_sync('org.freedesktop.DBus', '/org/freedesktop/DBus', 'org.freedesktop.DBus', 'RequestName',
            new GLib.Variant('(su)', [BUS_NAME, 0]), null, 0, -1, null);
    }

    event(session, event) {
        this._object.emit_signal('SessionEvent', new GLib.Variant('(ts)', [session, JSON.stringify(event)]));
        this._object.flush();
    }

    quit() {
        this._conn.close_sync(null);
    }

    Toggle() { this.calls.push('Toggle'); }
    LastText() { return 'last'; }
    SetSessionApp(session, app) { this.calls.push(['SetSessionApp', session, app]); }
}

test('the interface is the one client/src/lib.rs has', () => {
    const rust  = repoFile('client/src/lib.rs');
    const types = { u64: 't', u32: 'u', i64: 'x', f64: 'd', '&str': 's', String: 's' };
    const camel = s => s.replace(/(^|_)(\w)/g, (_m, _u, c) => c.toUpperCase());
    const fns   = new Map([...rust.matchAll(/(#\[zbus\((\w+)\)\]\s*)?(?:async )?fn (\w+)\(&self(?:, )?([^)]*)\)/g)]
        .map(([, , kind = 'method', name, args]) => [`${kind} ${camel(name)}`,
            args.split(', ').filter(a => a).map(a => types[a.split(': ')[1]]).join('')]));

    const info = Gio.DBusNodeInfo.new_for_xml(INTERFACE_XML).interfaces[0];
    const sig  = args => args.map(a => a.signature).join('');
    for (const m of info.methods)    equal(sig(m.in_args), fns.get(`method ${m.name}`), m.name);
    for (const s of info.signals)    equal(sig(s.args), fns.get(`signal ${s.name}`), s.name);
    for (const p of info.properties) equal(fns.has(`property ${p.name}`), true, p.name);
});

test('the client follows the daemon across restarts', async () => {
    const scope = new Scope();
    const log   = [];
    const seen  = n => scope.until(() => log.length >= n, 2000);
    const client = new DaemonClient({
        onEvent:     (id, event) => log.push([id, event.kind]),
        onLevel:     () => {},
        onConnected: state => log.push(['connected', state]),
        onGone:      () => log.push(['gone']),
    });
    await scope.sleep(50);
    equal(client.running, false);

    // Subscribed before the daemon exists, so its first events are heard, in
    // order, and its state isn't asked for on top.
    const first = new FakeDaemon();
    first.own();
    first.event(1766300000001, { kind: 'state', state: 'Recording' });
    first.event(1766300000001, { kind: 'text', text: 'hi' });
    await seen(2);
    await scope.sleep(50);
    equal(log.splice(0), [[1766300000001, 'state'], [1766300000001, 'text']]);

    equal(await client.call('LastText'), ['last']);
    await client.call('SetSessionApp', [1766300000001, 'kitty']);
    equal(first.calls, [['SetSessionApp', 1766300000001, 'kitty']]);

    first.quit();
    await seen(1);
    const second = new FakeDaemon();
    second.CurrentState = 'Transcribing';
    second.own();
    await seen(2);
    equal(log.splice(0), [['gone'], ['connected', 'Transcribing']]);
    equal(client.outdated, false);

    client.destroy();
    second.event(5, { kind: 'state', state: 'Idle' });
    second.quit();
    await scope.sleep(50);
    equal(log, [], 'nothing is heard after destroy');
    scope.close();
});

test('a daemon without Toggle is recognised', async () => {
    const scope = new Scope();
    const old   = new FakeDaemon(INTERFACE_XML.replace('<method name="Toggle"/>', '')
        .replace('<property name="Version" type="s" access="read"/>', ''));
    old.own();
    const client = new DaemonClient({ onEvent() {}, onLevel() {}, onConnected() {}, onGone() {} });
    equal(await scope.until(() => client.outdated, 2000), true);
    const error = await client.call('Toggle').catch(errorName);
    equal(error, 'org.freedesktop.DBus.Error.UnknownMethod');
    client.destroy();
    old.quit();
    scope.close();
});
