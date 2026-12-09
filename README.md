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

Recordings are kept forever. The encoder writes Ogg pages during capture. If it crashes,
completed pages already written to disk remain playable. A power loss can also lose cached writes.

## How it works

`pw-dump --monitor` streams PipeWire graph changes; `callrec` sleeps until one arrives (no timer
wakeups while idle). While a browser has mic + playback open without a call title, `callrec`
rechecks Sway titles every `poll_interval_ms`. It stops polling titles as soon as the call
starts or the browser loses either stream. For each call, `callrec` pipes an unlinked
`pw-record --target 0` node into `callrec encode`, a child process that writes Ogg Opus
using libopusenc. `callrec` links the recorder with `pw-link`:

- app capture stream `monitor_FL` → recorder `input_FL`
- app playback stream `output_FL` → recorder `input_FR`

Graph changes trigger link updates for new or re-created streams. If starting a recorder or
updating a link fails, `callrec` retries while the call remains active. Retry delays double
from 1 second up to 30 seconds.

Requirements: PipeWire with WirePlumber, `pw-dump`, `pw-record`, `pw-link`, and the libopusenc
runtime (`libopusenc.so.0`; Debian: `libopusenc0`). Building does not require the development
headers. `swaymsg` (browser window titles) and `notify-send` are optional.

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

Config: `~/.config/callrec/config.toml`; [contrib/config.toml](contrib/config.toml) lists every key
with its default, commented out. Invalid values (negative `end_grace_secs`, `poll_interval_ms`
below 10, a malformed `bitrate` or regex, unknown keys) are rejected at startup.
- `exclude = ["telegram"]`: never record an app (use the name shown by `callrec status`). Default
  `["audacity"]`: audio editors open mic + playback together while recording.
- `notify = true`: desktop notification on start/stop

## Hooks

Every executable in `~/.config/callrec/hooks.d/` is started (in name order, without waiting for
the previous one) after a recording is finalized, as `hook <file.ogg>` with environment variables:
`CALLREC_FILE CALLREC_APP CALLREC_TITLE CALLREC_STARTED_AT CALLREC_ENDED_AT
CALLREC_DURATION_SECS CALLREC_CHANNELS`. Use them for transcription, backup, indexing, and
similar; see [contrib/hooks/10-index.sh](contrib/hooks/10-index.sh). If capture or encoding fails,
`callrec` keeps nonempty partial files and logs the failure without sending a saved notification
or running hooks. If capture supplies no audio frames, it removes the empty file.

Hooks run inside the service. When `callrec` is stopped it waits for running hooks, but only
until 15 s after the stop request; systemd then kills whatever is left. A hook that needs
longer (transcription) should hand its work off, e.g. `systemd-run --user --collect ...`.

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
  browser calls are detected. When `swaymsg` fails or hangs (killed after 2 s), `callrec` logs
  it once and `callrec status` says so.
- **Legal:** some jurisdictions require consent from everyone on a call before recording. Enable
  `notify` and inform participants where required.

## Tests

```sh
cargo test              # detection, config validation and the per-app call state machine
cargo build && python3 tests/lifecycle.py  # offline lifecycle tests; synthetic audio, no microphone access
tests/e2e.sh            # live PipeWire: fake call / music / mic / browser scenarios (uses your mic ~20 s; needs ffmpeg)
```
