# callrec

Automatically records voice/video calls (Signal, WhatsApp, Telegram, Zoom, Google Meet,
Jitsi, …) on Linux with PipeWire.

## Rule

An app is **in a call** while the *same app* has both a microphone (capture) stream and a
playback stream open. So:

| Situation                                   | Recorded |
|---------------------------------------------|----------|
| Signal/WhatsApp/Telegram/Zoom call          | yes      |
| Meet / Jitsi / WhatsApp / Zoom in a browser | yes      |
| YouTube / music (output only)               | no       |
| Dictation / voice memo (mic only)           | no       |
| Music in one app + mic in another app       | no       |
| Browser using mic + audio, title not Meet/Jitsi/WhatsApp/Zoom | no   |
| Call with your mic muted in the app         | yes (the app keeps the mic stream open) |

Browsers count only if one of their stream names (Firefox uses the tab title) or one of their
Sway window titles matches `browser_title_regex` (default `meet|jitsi|whatsapp|zoom`). This is checked when
the call starts; after that it stays on, so switching tabs mid-call doesn't stop the recording.

A call ends once the mic or playback stream has been gone for `end_grace_secs` (default 5 s).
There is no minimum length, so short calls are kept.

## Output

`~/Recordings/calls/YYYY-MM-DD_HH-MM-SS_<App>.ogg` (browser calls: `<Browser>-<Meet|WhatsApp|…>`): Opus, 48 kHz
stereo, about 0.5 MB/min at 64k.

- **left channel**: your microphone, exactly what the app receives (follows device switches, Bluetooth, etc.)
- **right channel**: the app's own audio output only (other apps' sounds are not included)

Recordings are kept forever. Files are streamable Ogg, so a crash leaves a playable file.

## How it works

`pw-dump --monitor` streams PipeWire graph changes; `callrec` sleeps until one arrives (no timer
wakeups while idle, apart from browser title re-checks while a browser has mic + playback open). For each
call, `callrec` starts an unlinked `pw-record --target 0` node piped into `ffmpeg -c:a libopus`,
then links it with `pw-link`:

- app capture stream `monitor_FL` → recorder `input_FL`
- app playback stream `output_FL` → recorder `input_FR`

The links are re-synced on every graph change, so new or re-created streams are picked up.

Requirements: PipeWire with WirePlumber, `pw-dump`, `pw-record`, `pw-link`, `ffmpeg` with
libopus, and optionally `swaymsg` (browser window titles) and `notify-send`.

## Install

```sh
./install.sh            # cargo install + systemd user service, enabled and started
journalctl --user -u callrec -f
```

Uninstall: `systemctl --user disable --now callrec && rm ~/.config/systemd/user/callrec.service ~/.cargo/bin/callrec`

## Use

```sh
callrec status          # which apps use audio now, and whether they count as a call
callrec                 # run in the foreground (what the service does)
callrec -c FILE         # alternate config
```

Config: `~/.config/callrec/config.toml`; see [contrib/config.toml](contrib/config.toml) for all keys.
- `exclude = ["telegram"]`: never record an app (use the name shown by `callrec status`). Default
  `["audacity"]`: audio editors open mic + playback together while recording.
- `notify = true`: desktop notification on start/stop

## Hooks

Every executable in `~/.config/callrec/hooks.d/` runs (in name order, non-blocking) after a
recording is finalized, as `hook <file.ogg>` with environment variables:
`CALLREC_FILE CALLREC_APP CALLREC_TITLE CALLREC_STARTED_AT CALLREC_ENDED_AT
CALLREC_DURATION_SECS CALLREC_CHANNELS`. Use them for transcription, backup, indexing, and
similar; see [contrib/hooks/10-index.sh](contrib/hooks/10-index.sh).

## Known behaviour / limits

- **In-app mute:** the left channel is the raw mic feed, so anything you say while muted
  is still recorded, even though the other side didn't hear it.
- **Speakers instead of headphones:** the remote voice also leaks into your mic channel (echo).
- **Start latency:** about 0.1–0.5 s of audio is lost at call start (stream detection plus recorder
  startup). The end of the file may contain up to `end_grace_secs` of silence.
- An app that keeps a playback stream open permanently, and then opens the mic for
  something other than a call (e.g. recording a voice message), is detected as a call.
  Use `exclude` if that's a problem.
- Chrome-based browsers expose no tab title in the stream, so the Meet/Jitsi check uses
  Sway window titles (the active tab of each window). On other compositors, only Firefox
  browser calls are detected.
- **Legal:** some jurisdictions require consent from everyone on a call before recording. Enable
  `notify` and inform participants where required.

## Tests

```sh
cargo test              # detection logic
tests/e2e.sh            # live PipeWire: fake call / music / mic / browser scenarios (uses your mic ~20 s)
```
