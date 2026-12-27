"""Exercise recorder output setup without a microphone or controlling terminal."""

import os
import pty
import select
import shutil
import signal
import stat
import subprocess
import sys
import tempfile
import time
import unittest
import wave
from pathlib import Path


class OutputDirectoryTests(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name).resolve()
        self.cwd = self.root / "work"
        self.cwd.mkdir()
        self.bin = self.root / "bin"
        self.bin.mkdir()
        for tool in "bash dirname mkdir sed stat".split():
            (self.bin / tool).symlink_to(shutil.which(tool))
        chmod = self.bin / "chmod"
        chmod.write_text("""#!/bin/sh
: > "$HOME/unexpected-chmod"
exit 1
""")
        chmod.chmod(0o700)
        ffmpeg = self.bin / "ffmpeg"
        ffmpeg.write_text("""#!/bin/sh
case "$*" in
    *-list_devices*) echo 'audio devices: fake' ;;
    *) : > "$HOME/unexpected-ffmpeg"; exit 1 ;;
esac
""")
        ffmpeg.chmod(0o700)

    def record(self, out, *args, manifest="missing.tsv"):
        script = Path(__file__).resolve().with_name("record-voice.sh")
        result = subprocess.run(
            ["bash", script, "--manifest", manifest, "--out", out, *args],
            cwd=self.cwd, env={"PATH": str(self.bin), "HOME": str(self.root)},
            stdin=subprocess.DEVNULL, start_new_session=True, timeout=5,
            capture_output=True, text=True,
        )
        self.assertFalse((self.root / "unexpected-chmod").exists(), "recorder invoked chmod")
        self.assertFalse((self.root / "unexpected-ffmpeg").exists())
        return result

    def assert_rejected(self, result):
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("--out", result.stderr)
        self.assertNotIn("missing.tsv", result.stdout + result.stderr)

    def assert_reached_manifest(self, result):
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("missing missing.tsv", result.stdout + result.stderr)

    def test_shared_current_directory_unchanged_with_missing_manifest(self):
        for mode in (0o755, 0o710, 0o701):
            with self.subTest(mode=oct(mode)):
                self.cwd.chmod(mode)
                result = self.record(".")
                self.assertEqual(stat.S_IMODE(self.cwd.stat().st_mode), mode)
                self.assert_rejected(result)

    def test_rejects_non_0700_private_directory_before_recording(self):
        (self.cwd / "input.tsv").write_text("sample\tspoken\n")
        # Keep cwd searchable even when the output directory is not.
        out = self.cwd / "takes"
        out.mkdir()
        for mode in (0o500, 0o600, 0o400, 0o300, 0o200, 0o100, 0o000, 0o1700):
            with self.subTest(mode=oct(mode)):
                out.chmod(mode)
                result = self.record(out, manifest="input.tsv")
                self.assertEqual(stat.S_IMODE(out.stat().st_mode), mode)
                self.assertNotIn("[sample]", result.stdout)
                self.assert_rejected(result)

    def test_private_current_directory_preserves_mode(self):
        self.cwd.chmod(0o700)
        self.assert_reached_manifest(self.record("."))
        self.assertEqual(stat.S_IMODE(self.cwd.stat().st_mode), 0o700)

    def test_new_directory_is_private(self):
        out = self.cwd / "new/private takes"
        self.assert_reached_manifest(self.record(out))
        for directory in (out.parent, out):
            self.assertEqual(stat.S_IMODE(directory.stat().st_mode), 0o700)

    def test_symlink_to_private_directory(self):
        target = self.cwd / "private"
        target.mkdir(mode=0o700)
        (self.cwd / "link").symlink_to(target)
        for out in ("link", "link/", "link///", "link/.", "link/.//./"):
            with self.subTest(out=out):
                self.assert_rejected(self.record(out))

    def test_macos_stat_fallback_checks_owner_and_special_bits(self):
        # Simulate macOS stat and a foreign uid without changing host ownership.
        tool = self.bin / "stat"
        tool.unlink()
        self.cwd.chmod(0o700)
        uid = self.cwd.stat().st_uid
        for owner, special, check in (
            (uid, 0, self.assert_reached_manifest),
            (uid + 1, 0, self.assert_rejected),
            (uid, 1, self.assert_rejected),
        ):
            with self.subTest(owner=owner, special=special):
                # BSD %Lp holds only rwx bits; %Mp holds setuid, setgid and sticky.
                tool.write_text(f"""#!/bin/sh
[ "$1" = -f ] || exit 1
echo "$2" | sed -e 's/%u/{owner}/' -e 's/%Mp/{special}/' -e 's/%Lp/700/'
""")
                tool.chmod(0o700)
                check(self.record("."))

    def test_list_and_dry_run_skip_output_setup(self):
        (self.cwd / "input.tsv").write_text("id\tspoken\n")
        for flag, expected in (("--list", "audio devices: fake\n"), ("--dry-run", "id\tspoken\n")):
            with self.subTest(flag=flag):
                result = self.record("unused", flag, manifest="input.tsv")
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertEqual(result.stdout, expected)
                self.assertFalse((self.cwd / "unused").exists())


@unittest.skipUnless(shutil.which("bash"), "bash is unavailable")
class RecordingTests(unittest.TestCase):
    """Drive the recording loop through a pseudo-terminal with a fake microphone."""

    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name).resolve()
        self.bin = self.root / "bin"
        self.bin.mkdir()
        (self.root / "input.tsv").write_text("a1\tspoken\n")
        self.out = self.root / "wavs"
        self.ready = self.root / "ready"
        self.output = b""

    def start(self, on_start, on_interrupt):
        ffmpeg = self.bin / "ffmpeg"
        ffmpeg.write_text(f"""#!{sys.executable}
import signal, sys, wave
from pathlib import Path
out = sys.argv[-1]
def write():
    with wave.open(out, 'wb') as w:
        w.setnchannels(1); w.setsampwidth(2); w.setframerate(16000)
        w.writeframes(bytes(32000))
if 'avfoundation' in sys.argv:
    signal.signal(signal.SIGINT, {on_interrupt})
    {on_start}
    Path({str(self.ready)!r}).touch()
    while True: signal.pause()
print('max_volume: -3.0 dB', file=sys.stderr)
""")
        ffprobe = self.bin / "ffprobe"
        ffprobe.write_text("#!/bin/sh\necho 1.0\n")
        for tool in (ffmpeg, ffprobe):
            tool.chmod(0o700)
        script = Path(__file__).resolve().with_name("record-voice.sh")
        env = {"PATH": f"{self.bin}:{os.environ['PATH']}", "HOME": str(self.root)}
        pid, self.fd = pty.fork()
        if pid == 0:
            os.execvpe("bash", ["bash", str(script), "--manifest", str(self.root / "input.tsv"),
                                "--out", str(self.out)], env)
        self.pid = pid
        self.addCleanup(self.stop)

    def stop(self):
        if self.pid:
            os.kill(self.pid, signal.SIGKILL)
            os.waitpid(self.pid, 0)
        os.close(self.fd)

    def wait_for(self, text):
        deadline = time.monotonic() + 15
        while text.encode() not in self.output:
            self.assertLess(time.monotonic(), deadline, f"timeout waiting for {text!r}: {self.output!r}")
            if select.select([self.fd], [], [], 0.1)[0]:
                try:
                    chunk = os.read(self.fd, 4096)
                except OSError:
                    chunk = b""
                self.assertTrue(chunk, f"exited before {text!r}: {self.output!r}")
                self.output += chunk
        seen, _, self.output = self.output.partition(text.encode())
        return seen.decode(errors="replace")

    def record_take(self):
        self.wait_for("スキップ...")
        os.write(self.fd, b" ")
        self.wait_for("録音中")
        deadline = time.monotonic() + 15
        while not self.ready.exists():
            self.assertLess(time.monotonic(), deadline, "fake ffmpeg did not start")
            time.sleep(0.01)
        os.write(self.fd, b" ")

    def finish(self):
        self.wait_for("完了")
        # Drain to EOF: a pty child can block at exit on unread output.
        while select.select([self.fd], [], [], 5)[0]:
            try:
                if not os.read(self.fd, 4096):
                    break
            except OSError:
                break
        os.waitpid(self.pid, 0)
        self.pid = 0

    def test_kept_take_is_saved(self):
        self.start("", "lambda *_: (write(), sys.exit(0))")
        self.record_take()
        self.wait_for("[q]終了")
        os.write(self.fd, b"k")
        self.finish()
        with wave.open(str(self.out / "a1.wav")) as take:
            self.assertEqual(take.getnframes(), 16000)

    def test_take_of_an_externally_killed_ffmpeg_is_rejected(self):
        self.out.mkdir(mode=0o700)
        (self.out / "a1.wav").write_bytes(b"earlier take")
        self.start("", "lambda *_: (write(), signal.raise_signal(signal.SIGKILL))")
        self.record_take()
        before_retry = self.wait_for("スキップ...")
        self.assertNotIn("[k]採用", before_retry)
        os.write(self.fd, b"s")
        self.finish()
        self.assertEqual((self.out / "a1.wav").read_bytes(), b"earlier take")

    def test_killed_take_is_rejected_and_keeps_the_earlier_recording(self):
        self.out.mkdir(mode=0o700)
        (self.out / "a1.wav").write_bytes(b"earlier take")
        self.start("write()", "signal.SIG_IGN")
        self.record_take()
        before_retry = self.wait_for("スキップ...")
        self.assertIn("やり直します", before_retry)
        self.assertNotIn("[k]採用", before_retry)
        os.write(self.fd, b"s")
        self.finish()
        self.assertEqual((self.out / "a1.wav").read_bytes(), b"earlier take")
        self.assertFalse((self.out / ".take.wav").exists())


if __name__ == "__main__":
    unittest.main()
