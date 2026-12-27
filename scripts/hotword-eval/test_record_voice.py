"""Exercise recorder output setup without a microphone or controlling terminal."""

import shutil
import stat
import subprocess
import tempfile
import unittest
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


if __name__ == "__main__":
    unittest.main()
