"""Run release-mac.sh on Linux with synthetic bundles and an allowlist of tools."""

import shutil
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path


class ReleaseTests(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory(prefix="release test ")
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name).resolve()
        self.bin = self.root / "bin"
        self.tmp = self.root / "tmp"
        scripts = self.root / "scripts"
        crate = self.root / "crates/kikigaki"
        for folder in (self.bin, self.tmp, scripts, crate):
            folder.mkdir(parents=True)
        # Redirect the sole absolute macOS tool path in the disposable script.
        source = Path(__file__).with_name("release-mac.sh").read_text()
        (scripts / "release-mac.sh").write_text(source.replace("/usr/libexec/PlistBuddy", "PlistBuddy"))
        (self.root / "Cargo.toml").write_text('[workspace.package]\nversion = "1.2.3"\n')
        (crate / "tauri.conf.json").write_text('{"version":"1.2.3"}')

        bundle = self.root / "target/release/bundle"
        self.out = bundle / "dmg"
        self.out.mkdir(parents=True)
        self.dmg = self.out / "kikigaki-1.2.3-macos-arm64.dmg"
        self.checksum = self.dmg.with_suffix(".dmg.sha256")
        self.app = self.root / "target/aarch64-apple-darwin/release/bundle/macos/kikigaki.app"
        self.main = self.app / "Contents/MacOS/kikigaki"
        self.ort = self.app / "Contents/Frameworks/libonnxruntime.dylib"
        self.template = self.root / "kikigaki.app"
        contents = self.template / "Contents"
        resources = contents / "Resources"
        for path in (contents / "MacOS/kikigaki", contents / "Frameworks/libonnxruntime.dylib",
                     crate / "vendor/onnxruntime/libonnxruntime.dylib",
                     resources / "NOTICE", resources / "licenses/README",
                     *(resources / f"licenses/{lib}.LICENSE"
                       for lib in ("sherpa-onnx", "onnxruntime", "silero-vad", "hayamimi"))):
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_text("fixture")

        for tool in "awk bash cat cmp cp dirname find grep head ln mkdir mktemp rm rmdir tee tr wc".split():
            (self.bin / tool).symlink_to(shutil.which(tool))
        (self.bin / "python3").symlink_to(sys.executable)
        if shasum := shutil.which("shasum"):
            (self.bin / "real-shasum").symlink_to(shasum)
        else:
            # Linux images may have only the coreutils SHA-256 tool.
            (self.bin / "sha256sum").symlink_to(shutil.which("sha256sum"))
            self.stub("real-shasum", '[[ $1 == -a && $2 == 256 ]] || exit 93\nshift 2\nexec sha256sum "$@"')
        self.stub(scripts / "fetch-onnxruntime.sh", 'echo fetch >> "$LOG"')
        self.stub("rustc", 'echo "host: ${HOST_TRIPLE:-aarch64-apple-darwin}"')
        self.stub("security", 'echo security >> "$LOG"; echo \'1) ABC "kikigaki"\'')
        self.stub("cargo", """
case "$1 $2" in
  "tauri --version") echo 'tauri-cli 2.11.4' ;;
  "tauri build")
    echo "build ${CARGO_BUILD_TARGET:-native} $*" >> "$LOG"
    # Simulate Cargo's build.target default and Tauri's target override.
    target=${CARGO_BUILD_TARGET:-${CONFIG_TARGET:-}}
    shift 2
    while [[ $# -gt 0 && $1 != -- ]]; do
      if [[ $1 == --target ]]; then target=$2; shift; fi
      shift
    done
    dir="$HOME/target/$target/release/bundle/macos"
    mkdir -p "$dir"
    cp -R "$HOME/kikigaki.app" "$dir/" ;;
  "metadata "*) printf '{"target_directory":"%s/target"}' "$HOME" ;;
  *) exit 90 ;;
esac""")
        self.stub("file", """
case "$2" in
  */Resources/*) echo 'ASCII text' ;;
  *) echo Mach-O ;;
esac""")
        self.stub("lipo", """
[[ $2 == -verify_arch && $3 == arm64 && -f $1 ]] || exit 93
echo "lipo $1" >> "$LOG"
[[ $1 != "$WRONG_SLICE" ]]""")
        self.stub("shasum", """
case "$3" in
  */vendor/onnxruntime/*) echo 18e1f2535084522445927f21ccb4f903b093b47911045750e56b6ce2f2106d79 ;;
  *) if [[ $FAIL == checksum ]]; then exit 45; fi; exec real-shasum "$@" ;;
esac""")
        for tool in ("nm", "strings"):
            self.stub(tool, "exit 0")
        self.stub("otool", r"""
case "$1" in
  -l) printf 'LC_BUILD_VERSION\nminos 13.0\n' ;;
  -L)
    echo "$2:"
    printf '\t/usr/lib/libSystem.B.dylib (compatibility version 1.0.0, current version 1319.0.0)\n'
    if [[ $FAIL == library && $2 == "$APP/Contents/MacOS/kikigaki" ]]; then
      printf '\t/opt/homebrew/lib/libunexpected.dylib (compatibility version 1.0.0, current version 1.0.0)\n'
    fi ;;
esac""")
        self.stub("PlistBuddy", """
case "$2" in
  *LSMinimumSystemVersion) echo 13.0 ;;
  *CFBundleIdentifier) echo dev.aoki.kikigaki ;;
  *CFBundleShortVersionString) echo 1.2.3 ;;
  *) echo true ;;
esac""")
        self.stub("codesign", """
case "$1 $2" in
  "--verify --deep")
    [[ $3 == --strict && -d $4 ]] || exit 93
    if [[ $4 != "$APP" ]]; then
      [[ $4 == "$(cat "$HOME/mount")/kikigaki.app" ]] || exit 93
      echo mounted-signature >> "$LOG"
      if [[ $FAIL == signature ]]; then exit 42; fi
    fi ;;
  "--remove-signature "*) ;;
  "-d -r-") echo 'certificate leaf' ;;
  "-dvv "*) echo Authority=kikigaki ;;
  "-d -vvv") echo 'flags=0x10000(runtime)' ;;
  "-d --entitlements") echo '<plist><dict><key>com.apple.security.device.audio-input</key><true/><key>com.apple.security.cs.disable-library-validation</key><true/></dict></plist>' ;;
  *) exit 91 ;;
esac""")
        self.stub("hdiutil", """
last=${!#}
echo "$1 $last" >> "$LOG"
case "$1" in
  create)
    while [[ $1 != -srcfolder ]]; do shift; done
    cp "$2/kikigaki.app/Contents/MacOS/kikigaki" "$last" ;;
  verify)
    [[ -s $last ]] || exit 93
    if [[ $FAIL == verify ]]; then exit 41; fi ;;
  attach)
    while [[ $1 != -mountpoint ]]; do shift; done
    echo "$2" > "$HOME/mount"
    if [[ $FAIL == before-mount ]]; then
      if [[ ${REMOVE_MOUNT:-} == yes ]]; then rmdir "$2"; fi
      exit 43
    fi
    mkdir "$2/kikigaki.app"
    if [[ $FAIL == attach || $FAIL == attach-and-detach ]]; then exit 43; fi ;;
  detach)
    [[ $last == "$(cat "$HOME/mount")" ]] || exit 93
    if [[ $FAIL == busy && $* != *-force* ]]; then exit 44; fi
    if [[ $FAIL == detach || $FAIL == before-mount || $FAIL == attach-and-detach ]]; then exit 44; fi
    if [[ -e $FINAL || -e $FINAL.sha256 ]]; then echo premature >> "$LOG"; fi
    if [[ -n $RACE ]]; then printf concurrent > "$RACE"; fi ;;
  *) exit 92 ;;
esac""")

    def stub(self, name, body):
        path = self.bin / name
        # Bash 3.2 ignores a failing [[ ]] under set -e, so stub assertions exit explicitly.
        path.write_text("#!/usr/bin/env bash\nset -eu\n" + body + "\n")
        path.chmod(0o700)

    def release(self, **settings):
        log = self.root / "log"
        log.write_text("")
        result = subprocess.run(
            ["bash", "scripts/release-mac.sh"], cwd=self.root,
            env=dict(PATH=str(self.bin), HOME=str(self.root), TMPDIR=str(self.tmp),
                     APP=str(self.app), FINAL=str(self.dmg), LOG=str(log),
                     FAIL="", WRONG_SLICE="", RACE="") | settings,
            capture_output=True, text=True,
        )
        self.events = log.read_text().splitlines()
        return result

    def mount(self):
        return Path((self.root / "mount").read_text().strip())

    def created(self):
        return Path(next(e[7:] for e in self.events if e.startswith("create ")))

    def reset_output(self):
        # Give each subtest a fresh destination even if a previous assertion failed.
        shutil.rmtree(self.out)
        self.out.mkdir()

    def assert_clean(self):
        self.assertEqual(list(self.out.iterdir()), [])
        self.assertEqual(list(self.tmp.iterdir()), [])

    def test_verify_failure(self):
        result = self.release(FAIL="verify")
        self.assertEqual(result.returncode, 41, result.stderr)
        self.assertEqual(self.events[-1], f"verify {self.created()}")
        self.assert_clean()

    def test_mounted_signature_failure_then_retry(self):
        result = self.release(FAIL="signature")
        self.assertEqual(result.returncode, 42, result.stderr)
        self.assertEqual(self.events[-1], f"detach {self.mount()}")
        self.assert_clean()
        first = self.created()
        retry = self.release()
        self.assertEqual(retry.returncode, 0, retry.stderr)
        self.assertNotEqual(first, self.created())
        self.assertTrue(self.dmg.exists())

    def test_partial_attach_failure(self):
        result = self.release(FAIL="attach")
        self.assertEqual(result.returncode, 43, result.stderr)
        self.assertEqual(self.events[-1], f"detach {self.mount()}")
        self.assert_clean()

    def test_attach_fails_before_mount_and_detach_fails(self):
        for remove_mount in ("no", "yes"):
            self.reset_output()
            with self.subTest(remove_mount=remove_mount):
                result = self.release(FAIL="before-mount", REMOVE_MOUNT=remove_mount)
                self.assertEqual(result.returncode, 43, result.stderr)
                self.assertEqual(self.events[-1], f"detach {self.mount()}")
                self.assert_clean()

    def test_partial_attach_and_detach_failure_preserves_mount(self):
        result = self.release(FAIL="attach-and-detach")
        self.assertEqual(result.returncode, 43, result.stderr)
        self.assertEqual(self.events[-1], f"detach {self.mount()}")
        self.assertTrue((self.mount() / "kikigaki.app").is_dir())
        self.assertTrue(self.created().is_file())
        self.assertFalse(self.dmg.exists())
        self.assertFalse(self.checksum.exists())

    def test_detach_failure_retries_and_preserves_mount(self):
        result = self.release(FAIL="detach")
        self.assertNotEqual(result.returncode, 0)
        self.assertEqual(self.events.count(f"detach {self.mount()}"), 3)
        self.assertTrue((self.mount() / "kikigaki.app").is_dir())
        self.assertFalse(self.dmg.exists())
        self.assertFalse(self.checksum.exists())

    def test_busy_image_is_forced_off_after_failure(self):
        result = self.release(FAIL="busy")
        self.assertEqual(result.returncode, 44, result.stderr)
        # The release itself, the cleanup retry, then the forced detach.
        self.assertEqual(self.events.count(f"detach {self.mount()}"), 3)
        self.assert_clean()

    def test_no_subshell_can_hide_a_failure(self):
        # Bash 3.2 does not apply set -e to a failing ( ... ). Newer Bash does, so
        # test_checksum_failure alone cannot catch this on Linux.
        source = Path(__file__).with_name("release-mac.sh").read_text()
        self.assertEqual([x for x in source.splitlines() if x.lstrip().startswith("(")], [])

    def test_interrupted_publication_is_complete(self):
        for name in ("SIGINT", "SIGTERM", "SIGHUP"):
            self.reset_output()
            with self.subTest(signal=name):
                (self.root / "sitecustomize.py").write_text(f"""
import os
import signal
link = os.link
def interrupt(source, dest):
    if dest.endswith(".dmg"):
        os.kill(os.getpid(), signal.{name})
    link(source, dest)
os.link = interrupt
""")
                result = self.release(PYTHONPATH=str(self.root))
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertCountEqual(self.out.iterdir(), [self.dmg, self.checksum])

    def test_checksum_removed_when_staging_disappears(self):
        (self.root / "sitecustomize.py").write_text("""
import os
import shutil
link = os.link
def lose_staging(source, dest):
    if dest.endswith(".dmg"):
        shutil.rmtree(os.path.dirname(source))
    link(source, dest)
os.link = lose_staging
""")
        result = self.release(PYTHONPATH=str(self.root))
        self.assertNotEqual(result.returncode, 0)
        self.assert_clean()

    def test_rollback_keeps_checksum_of_another_release(self):
        (self.root / "sitecustomize.py").write_text("""
import os
link = os.link
def replace_checksum(source, dest):
    if dest.endswith(".dmg"):
        os.unlink(dest + ".sha256")
        with open(dest + ".sha256", "w") as other:
            other.write("concurrent")
        raise OSError("simulated link failure")
    link(source, dest)
os.link = replace_checksum
""")
        result = self.release(PYTHONPATH=str(self.root))
        self.assertNotEqual(result.returncode, 0)
        self.assertFalse(self.dmg.exists())
        self.assertEqual(self.checksum.read_text(), "concurrent")

    def test_checksum_failure(self):
        result = self.release(FAIL="checksum")
        self.assertEqual(result.returncode, 45, result.stderr)
        self.assert_clean()

    def test_success(self):
        result = self.release(CARGO_BUILD_TARGET="aarch64-apple-darwin")
        self.assertEqual(result.returncode, 0, result.stderr)
        image = self.created()
        self.assertIn(self.out, image.parents)
        self.assertNotEqual(image, self.dmg)
        self.assertCountEqual([e for e in self.events if e.startswith("lipo ")],
                              [f"lipo {self.main}", f"lipo {self.ort}"])
        self.assertEqual(self.events[-5:], [
            f"create {image}", f"verify {image}",
            f"attach {image}", "mounted-signature", f"detach {self.mount()}",
        ])
        build = next(e for e in self.events if e.startswith("build "))
        self.assertTrue(build.startswith("build native "), build)
        self.assertIn(" --target aarch64-apple-darwin ", build.split(" -- ")[0] + " ")
        self.assertEqual(list(self.tmp.iterdir()), [])
        self.assertCountEqual(self.out.iterdir(), [self.dmg, self.checksum])
        self.assertEqual(self.dmg.read_bytes(), b"fixture")
        self.assertEqual(self.checksum.read_text().split(maxsplit=1)[1].strip(), self.dmg.name)
        subprocess.run(["real-shasum", "-a", "256", "-c", self.checksum.name], cwd=self.out,
                       env=dict(PATH=str(self.bin)), check=True, capture_output=True)

    def test_overrides_configured_target_and_ignores_stale_native_bundle(self):
        stale = self.root / "target/release/bundle/macos/kikigaki.app"
        shutil.copytree(self.template, stale)
        stale_main = stale / "Contents/MacOS/kikigaki"
        stale_main.write_text("stale")
        result = self.release(CONFIG_TARGET="x86_64-apple-darwin")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.dmg.read_bytes(), b"fixture")
        self.assertEqual(stale_main.read_text(), "stale")
        self.assertIn(f"lipo {self.main}", self.events)
        self.assertIn(f"lipo {self.ort}", self.events)

    def test_no_overwrite(self):
        for path in (self.dmg, self.checksum):
            self.reset_output()
            with self.subTest(path=path):
                path.write_bytes(b"original")
                result = self.release()
                self.assertNotEqual(result.returncode, 0)
                self.assertEqual(path.read_bytes(), b"original")
                self.assertFalse(any(e.startswith("create ") for e in self.events))
                path.unlink()
                self.assert_clean()

    def test_dangling_checksum_link(self):
        missing = self.root / "missing"
        self.checksum.symlink_to(missing)
        result = self.release()
        self.assertNotEqual(result.returncode, 0)
        self.assertEqual(self.checksum.readlink(), missing)
        self.assertFalse(missing.exists())
        self.assertFalse(self.dmg.exists())

    def test_late_collision(self):
        for path in (self.dmg, self.checksum):
            self.reset_output()
            with self.subTest(path=path):
                result = self.release(RACE=str(path))
                self.assertNotEqual(result.returncode, 0)
                self.assertEqual(path.read_bytes(), b"concurrent")
                path.unlink()
                self.assert_clean()

    def test_wrong_toolchain_or_target_stops_before_fetch(self):
        for settings in (dict(HOST_TRIPLE="x86_64-apple-darwin"),
                         dict(HOST_TRIPLE="aarch64-unknown-linux-gnu"),
                         dict(CARGO_BUILD_TARGET="x86_64-apple-darwin")):
            self.reset_output()
            with self.subTest(settings=settings):
                result = self.release(**settings)
                self.assertEqual(self.events, [])
                self.assertNotEqual(result.returncode, 0)
                self.assertIn("aarch64-apple-darwin", result.stderr)
                self.assert_clean()

    def test_rejected_library(self):
        result = self.release(FAIL="library")
        self.assertNotEqual(result.returncode, 0)
        self.assertIn(f"unexpected linked library in {self.main}: \t/opt/homebrew/lib/libunexpected.dylib",
                      result.stderr)
        self.assertFalse(any(e.startswith("create ") for e in self.events))
        self.assert_clean()

    def test_missing_arm64_slice(self):
        extra = self.app / "Contents/Frameworks/extra helper.dylib"
        (self.template / "Contents/Frameworks" / extra.name).write_text("fixture")
        for path in (self.main, self.ort, extra):
            self.reset_output()
            with self.subTest(path=path):
                result = self.release(WRONG_SLICE=str(path))
                self.assertNotEqual(result.returncode, 0)
                self.assertEqual(self.events[-1], f"lipo {path}")
                self.assert_clean()


if __name__ == "__main__":
    unittest.main()
