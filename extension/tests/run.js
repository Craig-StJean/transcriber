// Tests for the parts that work outside GNOME Shell. Not shipped.
// Run: dbus-run-session --config-file=extension/tests/bus.conf -- gjs -m extension/tests/run.js
import GLib from 'gi://GLib';
import System from 'system';

import { tests } from './harness.js';

// First, because it refuses to go on outside a private bus.
import './bus.js';
import './delivery.js';
import './text.js';
import './scope.js';
import './dbus.js';

const loop = GLib.MainLoop.new(null, false);
let failed = 0;

async function run() {
    for (const [name, fn] of tests) {
        try {
            await fn();
            print(`ok    ${name}`);
        } catch (e) {
            failed++;
            print(`FAIL  ${name}\n      ${e.message}\n${e.stack.replace(/^/gm, '      ')}`);
        }
    }
    print(`${tests.length - failed} passed, ${failed} failed`);
}

run().finally(() => loop.quit());
loop.run();
System.exit(failed ? 1 : 0);
