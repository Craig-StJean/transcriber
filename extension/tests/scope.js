import { Scope, ScopeClosed } from '../scope.js';
import { equal, test } from './harness.js';

test('closing a scope ends its timers and waits', async () => {
    const scope = new Scope();
    let ticks = 0;
    scope.every(1, () => { ticks++; });
    equal(await scope.until(() => ticks >= 3), true);
    equal(await scope.until(() => false, 30), false, 'gives up in time');

    const waiting = scope.until(() => false).catch(e => e instanceof ScopeClosed);
    scope.close();
    equal(await waiting, true, 'the wait was ended');
    equal(await scope.sleep(1).catch(e => e instanceof ScopeClosed), true, 'and no new one starts');

    const seen = ticks;
    const other = new Scope();
    await other.sleep(20);
    other.close();
    equal(ticks, seen);
});

test('a timer may clear itself', async () => {
    const scope = new Scope();
    let ticks = 0;
    const id = scope.every(1, () => {
        ticks++;
        scope.clear(id);
        return true;
    });
    await scope.sleep(20);
    equal(ticks, 1);
    scope.close();
});
