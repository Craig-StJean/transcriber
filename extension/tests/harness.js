import Gio from 'gi://Gio';

/** @type {Array<[string, () => void | Promise<void>]>} */
export const tests = [];

export function test(name, fn) {
    tests.push([name, fn]);
}

export function equal(actual, expected, what = '') {
    const [a, e] = [JSON.stringify(actual), JSON.stringify(expected)];
    if (a !== e) throw new Error(`${what ? `${what}: ` : ''}got ${a}, expected ${e}`);
}

/** A file of the repository, by its path from the root. */
export function repoFile(path) {
    const file = Gio.File.new_for_uri(import.meta.url).resolve_relative_path(`../../../${path}`);
    return new TextDecoder().decode(file.load_contents(null)[1]);
}
