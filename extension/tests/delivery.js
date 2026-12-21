import { SHIFT_PASTE_APPS, appMatches, needsShiftPaste, remaining, typeable } from '../delivery.js';
import { hasLatinKeys, keyTypeable, splitForCommit } from '../keys.js';
import { equal, repoFile, test } from './harness.js';

const RUST = repoFile('core/src/delivery.rs');

/** Undo Rust string escapes. */
const unquote = s => JSON.parse(`"${s}"`);
const STR = '"((?:[^"\\\\]|\\\\.)*)"';

test('the app list is the one in core/src/delivery.rs', () => {
    const list = RUST.match(/const SHIFT_PASTE_APPS[^=]*= &\[([\s\S]*?)\n\];/)[1].replace(/\/\/.*$/gm, '');
    const apps = [...list.matchAll(/"([^"]+)"/g)].map(m => m[1]);
    equal(apps.length > 30, true, 'found the list');
    equal([...SHIFT_PASTE_APPS].sort(), apps.sort());
});

// Runs the assertions of the Rust tests against this implementation, so a rule
// changed there has to be changed here too.
test('the cases tested in core/src/delivery.rs hold here', () => {
    const cases = RUST.slice(RUST.indexOf('#[cfg(test)]'));
    let n = 0;
    const each = (pattern, check) => {
        const found = [...cases.matchAll(new RegExp(pattern, 'g'))];
        equal(found.length > 0, true, `cases for ${pattern}`);
        n += found.length;
        found.forEach(([, ...m]) => check(...m));
    };
    each(`assert!\\((!?)needs_shift_paste\\(${STR}, &\\[(?:${STR}\\.into\\(\\))?\\]\\)\\)`, (not, app, extra) =>
        equal(needsShiftPaste(unquote(app), extra === undefined ? [] : [unquote(extra)]), !not, app));
    each(`assert!\\((!?)app_matches\\(${STR}, ${STR}\\)\\)`, (not, pattern, app) =>
        equal(appMatches(unquote(pattern), unquote(app)), !not, `${pattern} ~ ${app}`));
    each(`assert_eq!\\(typeable\\(${STR}, (true|false)\\), ${STR}\\)`, (text, newlines, out) =>
        equal(typeable(unquote(text), newlines === 'true'), unquote(out), text));
    each(`assert_eq!\\(remaining\\(${STR}, ${STR}\\), Remaining::(\\w+)(?:\\(${STR}\\))?\\)`, (typed, full, kind, rest) =>
        equal(remaining(unquote(typed), unquote(full)),
            { Nothing: '', Type: rest, Mismatch: null }[kind], `${typed} → ${full}`));
    equal(n, (cases.match(/assert(_eq)?!/g) ?? []).length, 'assertions understood');
});

test('wildcards', () => {
    equal(appMatches('a*b*c', 'aXbYc'), true);
    equal(appMatches('ab*ba', 'aba'), false, 'the ends may not overlap');
    equal(appMatches('*b*b', 'ab'), false);
    equal(appMatches('*', ''), true);
    equal(appMatches('a.c', 'abc'), false, 'nothing but * is special');
    equal(appMatches(' Kitty* ', 'kitty-1'), true);
});

test('typing', () => {
    equal(typeable('one\r\ntwo', false), 'one two');
    equal(typeable('one\r\ntwo', true), 'one\ntwo');
    equal(keyTypeable('Plain, "text" ~ 1\n'), true);
    equal(keyTypeable('café'), false);
    equal(hasLatinKeys('us+dvorak'), true);
    equal(hasLatinKeys('ru'), false);
    equal(hasLatinKeys('rs+latin'), true);
    equal(splitForCommit('a😀b', 2), ['a😀', 'b']);
    equal(splitForCommit(''), []);
});
