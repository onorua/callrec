"""Offline lifecycle checks: cargo build && python3 tests/lifecycle.py [binary]."""
import json
import math
import os
import shutil
import signal
import struct
from pathlib import Path
import subprocess
import sys
import tempfile
import time
import unittest


BIN = Path(sys.argv.pop(1) if len(sys.argv) > 1 else 'target/debug/callrec').resolve()


def node(i, name, media_class):
    return {'id': i, 'type': 'PipeWire:Interface:Node', 'info': {'props': {
        'node.name': name, 'application.name': name, 'media.class': media_class}}}


def call(i, name):
    return [node(i, name, 'Stream/Input/Audio'), node(i + 1, name, 'Stream/Output/Audio')]


def port(i, owner, name, direction):
    return {'id': i, 'type': 'PipeWire:Interface:Port', 'info': {
        'direction': direction, 'props': {'node.id': owner, 'port.name': name}}}


class Harness(unittest.TestCase):
    """callrec running against scripted pw-dump, pw-record, pw-link and hooks."""
    encoder_env = {'CALLREC_ENCODER': 'encoder'}
    poll_ms = 40
    grace_secs = 0.0

    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.d = Path(tmp.name)
        for name in ('out', 'hooks'):
            (self.d / name).mkdir()
        (self.d / 'config').write_text('output_dir="out"\nhooks_dir="hooks"\n'
                                       f'end_grace_secs={self.grace_secs}\npoll_interval_ms={self.poll_ms}\n')
        os.mkfifo(self.d / 'graph')
        for tool in ('cat', 'sleep'):
            (self.d / tool).symlink_to(shutil.which(tool))
        self.stub('pw-dump', 'exec cat graph')
        self.stub('pw-record', 'echo $$ >> captures; exec sleep 60')
        self.stub('encoder', '''for path do :; done
            echo "$path" >> starts
            if [ -e fail ]; then [ ! -e partial ] || echo partial > "$path"; exit 1; fi
            cat >/dev/null
            case "$path" in *_Slow.ogg) echo draining > draining; read -r _ < release;; esac
            echo encoded > "$path"''')
        self.stub('pw-link', 'echo "$*" >> links; test ! -e fail-link')
        self.stub('hooks/check', 'test -s "$1" && echo "$1" >> saved')
        self.log = (self.d / 'log').open('w')
        self.addCleanup(self.log.close)
        self.proc = subprocess.Popen([BIN, '-c', 'config'], cwd=self.d, stderr=self.log,
                                     env=os.environ | {'PATH': str(self.d)} | self.encoder_env)
        self.addCleanup(self.stop)
        self.graph = os.open(self.d / 'graph', os.O_RDWR)
        self.addCleanup(self.close_graph)

    def stub(self, name, body):
        path = self.d / name
        path.write_text('#!/bin/sh\n' + body + '\n')
        path.chmod(0o700)

    def close_graph(self):
        if self.graph is not None:
            os.close(self.graph)
            self.graph = None

    def stop(self):
        if self.proc.poll() is None:
            self.proc.terminate()
            self.proc.wait(timeout=18)

    def send(self, batch):
        os.write(self.graph, (json.dumps(batch) + '\n').encode())

    def text(self, name):
        path = self.d / name
        return path.read_text() if path.exists() else ''

    def until(self, f, timeout=4):
        end = time.monotonic() + timeout
        while not f():
            if time.monotonic() >= end:
                self.fail('timed out; log:\n' + self.text('log'))
            time.sleep(0.015)


class SlowPoll(Harness):
    poll_ms = 10000
    grace_secs = 0.1

    def test_grace_expires_without_waiting_for_liveness_poll(self):
        self.send(call(1, 'Demo'))
        self.until(lambda: self.text('starts'))
        self.send([{'id': 1, 'info': None}])
        self.until(lambda: self.text('saved'))
        self.send(call(1, 'Demo'))
        self.until(lambda: len(self.text('starts').splitlines()) == 2)


class Lifecycle(Harness):
    def test_colliding_names_reserve_private_files_before_encoding(self):
        # The stub writes its output only when capture stops.
        self.send(call(1, 'A B') + call(3, 'A-B'))
        self.until(lambda: len(self.text('starts').splitlines()) == 2)
        paths = {self.d / p for p in self.text('starts').splitlines()}
        self.assertEqual(len(paths), 2)
        for path in paths:
            self.assertEqual(path.stat().st_mode & 0o777, 0o600)
        self.stop()
        self.assertEqual(len(set(self.text('saved').splitlines())), 2)

    def test_failed_encoder_is_not_saved_and_retries_without_graph_changes(self):
        (self.d / 'fail').touch()
        self.send(call(1, 'Demo'))
        self.until(lambda: 'no recording saved' in self.text('log'))
        (self.d / 'partial').touch()
        self.until(lambda: 'partial recording kept' in self.text('log'))
        self.assertEqual(len(list((self.d / 'out').glob('*.ogg'))), 1)
        self.send([{'id': 1, 'info': None}])  # cancel the next (2s) retry
        time.sleep(2.2)
        self.assertEqual(len(self.text('starts').splitlines()), 2)
        self.assertFalse(self.text('saved'))

    def test_browser_stream_title_skips_sway(self):
        self.stub('swaymsg', 'echo queried >> queries; echo "{}"')
        streams = call(1, 'Firefox')
        streams[1]['info']['props']['media.name'] = 'Meet - demo'
        self.send(streams)
        self.until(lambda: 'Firefox-Meet.ogg' in self.text('starts'))
        self.assertFalse(self.text('queries'))

    def test_pending_browser_rechecks_windows_without_graph_changes(self):
        self.stub('swaymsg', 'echo queried >> queries; cat tree')
        tree = self.d / 'tree'
        tree.write_text('{}')
        self.send(call(1, 'Firefox'))
        self.until(lambda: len(self.text('queries').splitlines()) >= 2)
        self.assertFalse(self.text('starts'))
        tree.write_text(json.dumps({'pid': 1, 'app_id': 'firefox', 'name': 'Meet - demo'}))
        self.until(lambda: 'Firefox-Meet.ogg' in self.text('starts'))
        queries = self.text('queries')
        time.sleep(0.2)  # recording is sticky; no more title polls
        self.assertEqual(self.text('queries'), queries)
        self.send([{'id': 1, 'info': None}])
        self.until(lambda: self.text('saved'))
        time.sleep(0.2)
        self.assertEqual(self.text('queries'), queries)

    def test_unreachable_or_hung_sway_is_logged_once_and_recovers(self):
        failure = 'cannot read Sway window titles'
        self.send(call(1, 'Firefox'))  # no swaymsg on PATH at all
        self.until(lambda: failure in self.text('log'))
        self.assertIn('running swaymsg', self.text('log'))
        # A swaymsg that hangs is killed after 2 s; one that fails is the same ongoing failure.
        self.stub('swaymsg', 'echo hung >> queries; exec sleep 60')
        self.until(lambda: len(self.text('queries').splitlines()) >= 2, timeout=8)
        self.stub('swaymsg', 'echo "no socket" >&2; exit 1')
        time.sleep(0.2)
        self.assertEqual(self.text('log').count(failure), 1)
        self.assertFalse(self.text('starts'))
        self.stub('swaymsg', "echo '%s'" % json.dumps({'pid': 1, 'app_id': 'firefox', 'name': 'Meet - demo'}))
        self.until(lambda: 'Firefox-Meet.ogg' in self.text('starts'))
        self.assertIn('Sway window titles are available again', self.text('log'))

    def test_start_and_link_retries(self):
        # Make create_dir_all fail, then fix it without sending a graph update.
        out = self.d / 'out'
        out.rmdir()
        out.touch()
        self.send(call(1, 'Demo'))
        self.until(lambda: 'cannot start' in self.text('log'))
        out.unlink()
        for _ in range(8):
            self.send([])
            time.sleep(0.02)
        self.assertFalse(self.text('starts'))  # graph noise must not bypass backoff
        self.until(lambda: self.text('starts'))
        (self.d / 'fail-link').touch()
        self.send([node(3, f'callrec-{self.proc.pid}-2', ''), port(4, 3, 'input_FL', 'input'),
                   port(5, 3, 'input_FR', 'input'), port(6, 1, 'monitor_FL', 'output')])
        self.until(lambda: 'pw-link 6 4:' in self.text('log'))
        (self.d / 'fail-link').unlink()
        self.until(lambda: len(self.text('links').splitlines()) == 2)
        self.stop()
        self.until(lambda: self.text('saved'))

    def test_link_already_settled_is_not_retried(self):
        # The graph snapshot lags pw-link: a duplicate create is not a failure.
        self.stub('pw-link', 'echo "$*" >> links; echo "failed to link ports: File exists" >&2; exit 1')
        self.send(call(1, 'Demo'))
        self.until(lambda: self.text('starts'))
        self.send([node(3, f'callrec-{self.proc.pid}-1', ''), port(4, 3, 'input_FL', 'input'),
                   port(5, 3, 'input_FR', 'input'), port(6, 1, 'monitor_FL', 'output')])
        self.until(lambda: self.text('links'))
        time.sleep(1.3)  # past the first retry delay
        self.assertEqual(self.text('links'), '6 4\n')
        self.assertNotIn('pw-link', self.text('log'))

    def test_shutdown_waits_for_running_hooks(self):
        self.stub('hooks/slow', 'sleep 1; echo done > hook-done')
        self.send(call(1, 'Demo'))
        self.until(lambda: self.text('starts'))
        self.stop()
        self.assertTrue(self.text('hook-done'))

    def test_other_call_while_encoder_drains(self):
        os.mkfifo(self.d / 'release')
        release = os.open(self.d / 'release', os.O_RDWR)
        try:
            self.send(call(1, 'Slow'))
            self.until(lambda: self.text('starts'))
            self.send([{'id': 1, 'info': None}])
            self.until(lambda: self.text('draining'))
            self.send(call(8, 'Other'))
            self.until(lambda: 'Other.ogg' in self.text('starts'))
        finally:
            os.write(release, b'go\n')
            os.close(release)
        self.stop()
        self.until(lambda: len(self.text('saved').splitlines()) == 2)

    def test_failed_monitor_respawn_finalizes_capture(self):
        self.send(call(1, 'Demo'))
        self.until(lambda: self.text('starts') and self.text('captures'))
        (self.d / 'pw-dump').unlink()
        self.close_graph()
        self.assertNotEqual(self.proc.wait(timeout=6), 0)
        self.until(lambda: self.text('saved'))
        self.assertFalse(Path('/proc', self.text('captures').strip()).exists())


class RealEncoder(Harness):
    encoder_env = {}

    def test_no_pcm_is_a_failure_not_a_saved_recording(self):
        self.send(call(1, 'Demo'))
        self.until(lambda: self.text('captures'))  # capture is alive, but emits no frames
        self.stop()
        self.assertIn('no recording saved', self.text('log'))
        self.assertFalse(self.text('saved'))
        self.assertEqual(list((self.d / 'out').iterdir()), [])

    def test_capture_error_on_stop_preserves_partial_without_hooks(self):
        (self.d / 'pcm').write_bytes(bytes(4800 * 8))
        self.stub('pw-record', '''trap 'exit 42' INT
            cat pcm; echo ready > ready; while :; do sleep 0.1; done''')
        self.send(call(1, 'Demo'))
        self.until(lambda: self.text('ready'))
        self.stop()
        self.assertIn('exit status: 42', self.text('log'))
        self.assertIn('partial recording kept', self.text('log'))
        self.assertFalse(self.text('saved'))
        path, = (self.d / 'out').glob('*.ogg')
        self.assertGreater(path.stat().st_size, 0)

    @unittest.skipUnless(shutil.which('ffprobe'), 'requires ffprobe to inspect the result')
    def test_real_encoder_finalizes_synthetic_pcm(self):
        (self.d / 'pcm').write_bytes(bytes(24000 * 2 * 4))  # 0.5s, stereo f32 at 48 kHz
        self.stub('pw-record', 'cat pcm; echo ready > ready; exec sleep 60')
        self.send(call(1, 'Demo'))
        self.until(lambda: self.text('ready'))
        self.stop()
        self.until(lambda: self.text('saved'))
        path = self.d / self.text('saved').strip()
        self.assertEqual(path.stat().st_mode & 0o777, 0o600)
        info = subprocess.check_output(['ffprobe', '-v', 'error', '-show_streams',
                                        '-of', 'json', path])
        stream, = json.loads(info)['streams']
        self.assertEqual((stream['codec_name'], stream['sample_rate'], stream['channels']),
                         ('opus', '48000', 2))
        self.assertAlmostEqual(float(stream['duration']), 0.5, delta=0.03)
        self.assertEqual(stream['tags']['title'], 'Demo')


class EncoderCrash(Harness):
    @unittest.skipUnless(shutil.which('ffprobe'), 'requires ffprobe to inspect the result')
    def test_encoder_crash_keeps_playable_pages(self):
        (self.d / 'real-encoder').symlink_to(BIN)
        self.stub('encoder', 'echo $$ > encoder-pid; exec real-encoder "$@"')
        # Silence compresses too well to fill the output buffer in three seconds.
        tone = b''.join(struct.pack('<f', math.sin(i * math.tau / 100) * 0.3) * 2
                        for i in range(100))
        (self.d / 'pcm').write_bytes(tone * 1440)  # 3 seconds at 48 kHz
        self.stub('pw-record', 'cat pcm; echo ready > ready; exec sleep 60')
        self.send(call(1, 'Demo'))
        self.until(lambda: self.text('ready'))
        path, = (self.d / 'out').glob('*.ogg')
        probe = ['ffprobe', '-v', 'quiet', '-show_entries', 'format=duration', '-of', 'csv=p=0', path]

        def playable():
            result = subprocess.run(probe, capture_output=True)
            return result.returncode == 0 and result.stdout.strip() not in (b'', b'N/A') and float(result.stdout) > 2

        self.until(playable)
        os.kill(int(self.text('encoder-pid')), signal.SIGKILL)
        self.until(lambda: 'partial recording kept' in self.text('log'))
        self.assertTrue(playable())
        self.assertFalse(self.text('saved'))


if __name__ == '__main__':
    unittest.main()
