import { HoldKey, TAP_MS } from '../hold.js';
import * as Text from '../text.js';
import { equal, repoFile, test } from './harness.js';

test('push-to-talk', () => {
    const key = new HoldKey();
    equal(key.press(0), 'start');
    equal(key.release(TAP_MS), 'stop');
    equal(key.press(5000), 'start');
    equal(key.release(5000 + TAP_MS - 1), 'cancel', 'a tap');
    equal(key.release(6000), null, 'already released');
    equal(key.press(7000), 'start');
    equal(key.press(9000), 'stop', 'the release was missed');
    equal(key.release(9100), null, 'and the one after it means nothing');
});

test('busy states are those of core/src/session.rs', () => {
    const rust  = repoFile('core/src/session.rs');
    const names = Object.fromEntries([...rust.matchAll(/Self::(\w+)\s*=> "(\w+)"/g)].map(m => [m[1], m[2]]));
    const busy  = rust.match(/fn is_busy[\s\S]*?matches!\(self, ([^)]*)\)/)[1].split('|').map(s => names[s.trim().slice(6)]);
    equal(Object.values(names).filter(Text.isBusy).sort(), busy.sort());
});

test('shortcut labels', () => {
    equal(Text.accelLabel('<Super><Shift>apostrophe'), "Super+Shift+'");
    equal(Text.accelLabel('<Primary>r'), 'Ctrl+R');
    equal(Text.accelLabel('F13'), 'F13');
    equal(Text.accelLabel(undefined), '');
    equal(Text.accelModifiers('<Control><Alt>x'), ['Ctrl', 'Alt']);
});

test('messages', () => {
    equal(Text.elapsed(75.9), '1:15');
    equal(Text.errorText('GDBus.Error:org.x.Failed: Groq: 401 invalid API key\nmore'), 'Groq: 401 invalid API key');
    equal(Text.errorText('x'.repeat(500)).length, 220);
    equal(Text.callErrorText('org.freedesktop.DBus.Error.UnknownMethod', 'whatever'), Text.OUTDATED);
    equal(Text.callErrorText('org.freedesktop.DBus.Error.Failed', 'No microphone'), 'No microphone');
    equal(Text.discardText('no-speech', true, ''), 'No speech heard');
    equal(Text.discardText('cancelled', true, 'Super+R'), 'Cancelled. Press Super+R to get it back.');
    equal(Text.discardText('cancelled', false, 'Super+R'), 'Cancelled');
    equal(Text.deliveryText('copied', ''), 'Copied');
});
