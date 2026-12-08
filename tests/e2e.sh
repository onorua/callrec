#!/bin/bash
# End-to-end test against the live PipeWire graph using fake apps (pw-play / pw-record with
# spoofed application props). Records from your real default mic for a few seconds.
# Usage: tests/e2e.sh [path/to/callrec]
set -u
BIN=$(realpath "${1:-target/release/callrec}")
T=$(mktemp -d /tmp/callrec-e2e.XXXXXX)
mkdir -p "$T/out" "$T/hooks"
cat > "$T/config.toml" <<EOF
output_dir = "$T/out"
hooks_dir = "$T/hooks"
browsers = ["fakebrowser"]
end_grace_secs = 2
EOF
cat > "$T/hooks/10-log" <<'EOF'
#!/bin/sh
echo "$CALLREC_APP|$CALLREC_TITLE|$CALLREC_DURATION_SECS|$1" >> "$(dirname "$0")/../hook.log"
EOF
chmod +x "$T/hooks/10-log"
ffmpeg -hide_banner -loglevel error -f lavfi -i "sine=frequency=440:duration=30" -ac 2 -ar 48000 "$T/tone.wav"

"$BIN" --config "$T/config.toml" 2> "$T/daemon.log" &
DAEMON=$!
sleep 1

props() { echo "{ application.name = \"$1\" application.process.binary = \"$2\" media.name = \"$3\" }"; }
play() { timeout "$2" pw-play --volume 0.1 -P "$1" "$T/tone.wav"; }
mic() { timeout "$2" pw-record -P "$1" /dev/null; }
scenario() { echo "== $1"; }

scenario "music only (no mic) -> not recorded"
play "$(props FakeMusic fakemusic Song)" 4
sleep 3
scenario "mic only -> not recorded"
mic "$(props FakeDictation fakedictation Dictation)" 4
sleep 3
scenario "music app + different mic app -> not recorded"
play "$(props FakeMusic fakemusic Song)" 4 & mic "$(props FakeDictation fakedictation Dictation)" 4; wait $!
sleep 3
scenario "call: same app mic + output (6s) -> recorded"
P=$(props FakeCall fakecall "Call")
play "$P" 6 & mic "$P" 6; wait $!
sleep 3
scenario "short call (1.5s) -> recorded"
P=$(props ShortCall shortcall "Call")
play "$P" 1.5 & mic "$P" 1.5; wait $!
sleep 3
scenario "browser, YouTube tab + mic -> not recorded"
play "$(props FakeBrowser fakebrowser YouTube)" 4 & mic "$(props FakeBrowser fakebrowser "Voice typing")" 4; wait $!
sleep 3
scenario "audacity via ALSA plugin (mic + output) -> excluded"
P='{ application.name = "PipeWire ALSA [audacity]" application.process.binary = "" media.name = "ALSA Playback" }'
play "$P" 4 & mic "$P" 4; wait $!
sleep 3
scenario "browser, Meet tab -> recorded"
P=$(props FakeBrowser fakebrowser "Meet - abc-defg-hij")
play "$P" 4 & mic "$P" 4; wait $!
sleep 3

kill -TERM $DAEMON; wait $DAEMON
echo "== daemon log"; cat "$T/daemon.log"
echo "== hook log"; cat "$T/hook.log" 2>/dev/null
echo "== files"
fail=0
check() { # app expected_count
  n=$(ls "$T/out" | grep -c "_$1.ogg" || true)
  if [ "$n" = "$2" ]; then echo "ok   $1: $n file(s)"; else echo "FAIL $1: $n file(s), expected $2"; fail=1; fi
}
check FakeMusic 0; check FakeDictation 0; check FakeCall 1; check ShortCall 1; check FakeBrowser-Meet 1; check audacity 0
for f in "$T"/out/*.ogg; do
  [ -e "$f" ] || continue
  dur=$(ffprobe -v error -show_entries format=duration -of csv=p=0 "$f")
  l=$(ffmpeg -hide_banner -i "$f" -af "pan=mono|c0=c0,astats=metadata=0" -f null - 2>&1 | grep -m1 'RMS level dB' | awk '{print $NF}')
  r=$(ffmpeg -hide_banner -i "$f" -af "pan=mono|c0=c1,astats=metadata=0" -f null - 2>&1 | grep -m1 'RMS level dB' | awk '{print $NF}')
  echo "$(basename "$f"): ${dur}s  L(mic) RMS=${l}dB  R(remote) RMS=${r}dB"
done
[ "$(wc -l < "$T/hook.log" 2>/dev/null || echo 0)" = 3 ] && echo "ok   hooks ran 3 times" || { echo "FAIL hooks"; fail=1; }
echo "artifacts: $T"
exit $fail
