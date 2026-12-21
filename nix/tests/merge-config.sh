#!/usr/bin/env bash
# Tests for ../merge-config.sh. Usage: merge-config.sh PATH_TO_SCRIPT
set -euo pipefail

merge="$1"
root="$(mktemp -d)"
trap 'rm -rf -- "$root"' EXIT
n=0

# begin NAME: a fresh config dir in $dir, and a declared config in $declared.
begin() {
    n=$((n + 1))
    name="$1"
    dir="$root/$n/transcriber"
    file="$dir/config.json"
    declared="$root/$n/declared.json"
    mkdir -p "$root/$n"
    echo '{"transcription":{"provider":"groq","language":"de"},"providers":{"groq":{"api_key_file":"/run/secrets/groq"}},"vocabulary":{"enabled":true}}' > "$declared"
}
fail() { echo "FAIL: $name: $1" >&2; exit 1; }
run()  { bash "$merge" "$dir" "$declared" 2> "$root/$n/stderr" || fail "exit status $?"; }
# expect JQ_FILTER: must be true of the resulting file.
expect() {
    jq -e "$1" "$file" > /dev/null || fail "$1 is not true of $(cat "$file")"
}
tidy() {
    [[ -f "$file" && ! -L "$file" ]] || fail "not a regular file"
    [[ "$(stat -c %a "$file")" == 600 ]] || fail "mode $(stat -c %a "$file")"
    [[ -z "$(find "$dir" -name '.merge*')" ]] || fail "temp files left behind"
    [[ ! -s "$root/$n/stderr" ]] || fail "unexpected warning: $(cat "$root/$n/stderr")"
}
untouched() {
    [[ "$(cat "$file")" == "$1" ]] || fail "the file was changed"
    [[ -s "$root/$n/stderr" ]] || fail "no warning"
    [[ -z "$(find "$dir" -name '.merge*')" ]] || fail "temp files left behind"
}

begin missing
run; tidy
expect '.transcription.language == "de" and .providers.groq.api_key_file == "/run/secrets/groq"'

begin empty
mkdir -p "$dir"; printf '\n' > "$file"
run; tidy
expect '.transcription.language == "de"'

begin broken
mkdir -p "$dir"; printf '{"groq_api_key":"precious",' > "$file"
run; untouched '{"groq_api_key":"precious",'
grep -q 'left untouched' "$root/$n/stderr" || fail "unclear warning"
! grep -q precious "$root/$n/stderr" || fail "the warning shows the key"

begin "valid JSON the daemon can't load"
mkdir -p "$dir"; echo '{"polish":"on","x":"precious"}' > "$file"
run; untouched '{"polish":"on","x":"precious"}'

begin "bad declared config"
mkdir -p "$dir"; echo '{"providers":{"groq":{"api_key":"k"}}}' > "$file"
echo '{"recording":{"max_secs":"ten"}}' > "$declared"
run; untouched '{"providers":{"groq":{"api_key":"k"}}}'

begin "version 2"
mkdir -p "$dir"; chmod 755 "$dir"
echo '{"version":2,"providers":{"groq":{"api_key":"k","polish_model":"m"},"mine":{"url":"http://l/v1"}},"vocabulary":{"terms":["AccuDose"],"enabled":false},"future":[1]}' > "$file"
chmod 644 "$file"
run; tidy
expect '.providers.groq == {"api_key":"k","polish_model":"m","api_key_file":"/run/secrets/groq"}'
expect '.providers.mine.url == "http://l/v1"'
expect '.vocabulary == {"terms":["AccuDose"],"enabled":true} and .future == [1]'
[[ ! -e "$dir/config.v1.json" ]] || fail "a backup of a current file"
before="$(cat "$file")"
run; tidy
[[ "$(cat "$file")" == "$before" ]] || fail "a second run changed the file"

begin "version 1"
v1='{"provider":"custom","custom_api_url":"http://l/v1","groq_api_key":"k","language":"en","sample_rate":16000,"vocabulary":["AccuDose"],"postprocess_enabled":true}'
mkdir -p "$dir"; echo "$v1" > "$file"
run; tidy
expect '.transcription.provider == "groq" and .transcription.language == "de"'
expect '.providers.groq.api_key == "k" and .providers.custom.url == "http://l/v1" and .polish.enabled'
expect '.vocabulary == {"terms":["AccuDose"],"enabled":true}'
expect 'has("provider") or has("groq_api_key") or has("language") | not'
[[ "$(cat "$dir/config.v1.json")" == "$v1" ]] || fail "backup missing or different"
[[ "$(stat -c %a "$dir/config.v1.json")" == 600 ]] || fail "backup readable by others"

begin "version 1 keys added to a version 2 file"
mkdir -p "$dir"
echo '{"transcription":{"language":"en","live":false},"groq_api_key":"new","provider":"custom","providers":{"groq":{"api_key":"old"}}}' > "$file"
echo first > "$dir/config.v1.json"
run; tidy
expect '.transcription.provider == "groq" and .transcription.language == "de" and .transcription.live == false'
expect '.providers.groq.api_key == "new"'
[[ "$(cat "$dir/config.v1.json")" == first ]] || fail "the first backup was replaced"

begin "version 1 keys declared"
echo '{"groq_api_key":"k","direct_injection":true}' > "$declared"
run; tidy
expect '.providers.groq.api_key == "k" and .delivery.mode == "type"'

begin symlink
mkdir -p "$dir"; echo '{"providers":{"groq":{"api_key":"k"}}}' > "$root/$n/target"
ln -s "$root/$n/target" "$file"
run; tidy
expect '.providers.groq.api_key == "k" and .transcription.language == "de"'
[[ "$(cat "$root/$n/target")" == '{"providers":{"groq":{"api_key":"k"}}}' ]] || fail "wrote through the link"

begin "dangling symlink"
mkdir -p "$dir"; ln -s "$root/$n/gone" "$file"
run; tidy
[[ ! -e "$root/$n/gone" ]] || fail "wrote through the link"

begin "directory from before the rename"
mkdir -p "$root/$n/voice-transcriber"
echo '{"groq_api_key":"k"}' > "$root/$n/voice-transcriber/config.json"
run; tidy
expect '.providers.groq.api_key == "k"'

echo "$n merge cases passed"
