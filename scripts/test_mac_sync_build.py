"""Exercise mac-sync-build.sh's remote command with stubbed ssh, rsync and Mac tools."""

import shutil
import subprocess
import tempfile
import unittest
from pathlib import Path


# The remote login shell on the build Mac is zsh; bash covers hosts without it.
SHELLS = [path for path in (shutil.which("bash"), shutil.which("zsh")) if path]


if not shutil.which("zsh"):
    print("SKIP: zsh is unavailable; the remote command was tested under bash only")


class MacSyncBuildTests(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name).resolve()
        self.scripts = self.root / "repo" / "scripts"
        self.scripts.mkdir(parents=True)
        shutil.copy(Path(__file__).with_name("mac-sync-build.sh"), self.scripts)
        self.executable(self.scripts / "fetch-onnxruntime.sh", "exit 0")
        home = self.root / "home"
        dest = home / "dev" / "kikigaki-main"
        (dest / "crates" / "kikigaki").mkdir(parents=True)
        (dest / "SYNC_SHA").write_text("x\n")
        self.bin = self.root / "bin"
        self.executable(self.bin / "rsync", "exit 0")
        # The remote command prepends $HOME/.cargo/bin, so these also win over real Mac tools.
        self.remote_bin = home / ".cargo" / "bin"
        git = ["git", "-C", str(self.root / "repo"), "-c", "user.name=t", "-c", "user.email=t@t"]
        subprocess.run(["git", "init", "-q", "-b", "main", str(self.root / "repo")], check=True)
        subprocess.run([*git, "commit", "-q", "--allow-empty", "-m", "x"], check=True)

    def executable(self, path, body):
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(f"#!/bin/sh\n{body}\n")
        path.chmod(0o700)

    def build(self, shell, unlock=0, cargo=0, listing_status=0, identity="kikigaki", password=True):
        flags = "-fc" if shell.endswith("zsh") else "-c"
        self.executable(self.bin / "ssh",
                        f'HOME="{self.root}/home" exec "{shell}" {flags} "$2"')
        self.executable(self.remote_bin / "cargo", f"""case "$*" in
  *--version*) echo 'tauri-cli 2.11.4' ;;
  *) echo 'stub cargo build'; exit {cargo} ;;
esac""")
        self.executable(self.remote_bin / "security", f"""case "$1" in
  find-identity) echo '1) 0 "{identity}"'; exit {listing_status} ;;
  *) exit {unlock} ;;
esac""")
        secret = {"KIKIGAKI_KEYCHAIN_PASSWORD": "x"} if password else {}
        return subprocess.run(
            ["bash", str(self.scripts / "mac-sync-build.sh")],
            env={"PATH": f"{self.bin}:/usr/bin:/bin:{Path(shutil.which('git')).parent}",
                 "HOME": str(self.root / "home"), "KIKIGAKI_MAC": "u@h", **secret},
            capture_output=True, text=True, timeout=30,
        )

    def test_successful_build_signs_and_exits_zero(self):
        for shell in SHELLS:
            with self.subTest(shell=shell):
                result = self.build(shell)
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertIn("signing with identity kikigaki", result.stdout)
                self.assertIn("stub cargo build", result.stdout)

    def test_failed_build_exits_non_zero(self):
        for shell in SHELLS:
            with self.subTest(shell=shell):
                self.assertEqual(self.build(shell, cargo=101).returncode, 101)

    def test_failed_unlock_stops_before_signing_and_building(self):
        for shell in SHELLS:
            with self.subTest(shell=shell):
                result = self.build(shell, unlock=51)
                self.assertEqual(result.returncode, 51, result.stdout)
                self.assertNotIn("signing with identity", result.stdout)
                self.assertNotIn("stub cargo build", result.stdout)

    def test_identity_listing_status_does_not_switch_to_adhoc_signing(self):
        # grep -q can close the pipe early, which pipefail would report as "no identity".
        for shell in SHELLS:
            with self.subTest(shell=shell):
                result = self.build(shell, listing_status=141)
                self.assertIn("signing with identity kikigaki", result.stdout)

    def test_without_the_identity_the_build_is_adhoc_and_needs_no_password(self):
        for shell in SHELLS:
            with self.subTest(shell=shell):
                result = self.build(shell, identity="other", password=False)
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertNotIn("signing with identity", result.stdout)
                self.assertIn("stub cargo build", result.stdout)

    def test_missing_password_stops_a_signed_build(self):
        for shell in SHELLS:
            with self.subTest(shell=shell):
                result = self.build(shell, password=False)
                self.assertNotEqual(result.returncode, 0)
                self.assertNotIn("signing with identity", result.stdout)
                self.assertNotIn("stub cargo build", result.stdout)


if __name__ == "__main__":
    unittest.main()
