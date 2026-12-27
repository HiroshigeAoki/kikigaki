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

        for tool in "awk bash cat cmp cp dirname grep head ln mkdir mktemp rm rmdir tee tr wc".split():
            (self.bin / tool).symlink_to(shutil.which(tool))
        (self.bin / "python3").symlink_to(sys.executable)
        self.stub("find", f'exec "{shutil.which("find")}" "$@"')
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
  "install tauri-cli") echo install >> "$LOG" ;;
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
  *.dylib) echo 'Mach-O 64-bit dynamically linked shared library arm64' ;;
  *) echo 'Mach-O 64-bit executable arm64' ;;
esac""")
        self.stub("lipo", """
[[ $2 == -verify_arch && $3 == arm64 && -f $1 ]] || exit 93
echo "lipo $1" >> "$LOG"
[[ -z $WRONG_SLICE || $1 != *"$WRONG_SLICE" ]]""")
        self.stub("shasum", """
case "$3" in
  */vendor/onnxruntime/*) echo 18e1f2535084522445927f21ccb4f903b093b47911045750e56b6ce2f2106d79 ;;
  *) if [[ $FAIL == checksum ]]; then exit 45; fi; exec real-shasum "$@" ;;
esac""")
        self.stub("nm", r"printf '0000000100000000 T _main\n                 U _malloc\n'")
        self.stub("strings", r"""
[[ $1 == -a && -f $2 ]] || exit 93
printf '__TEXT\nkikigaki\n'""")
        self.stub("otool", r"""
dep() { printf '\t%s (compatibility version 1.0.0, current version 1.0.0)\n' "$1"; }
case "$1" in
  -l) printf 'Load command 9\n      cmd LC_BUILD_VERSION\n  cmdsize 32\n platform 1\n    minos 13.0\n      sdk 14.2\n' ;;
  -L)
    echo "$2:"
    if [[ $2 == *.dylib ]]; then dep @rpath/libonnxruntime.1.dylib; else dep @executable_path/../Frameworks/libonnxruntime.1.dylib; fi
    dep /usr/lib/libSystem.B.dylib ;;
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
    if [[ $4 != */dmg-root/kikigaki.app ]]; then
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
    [[ " $* " == *" -readonly "* ]] || exit 93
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
        # A test replaces or extends a stand-in through HOOK_<name>.
        hook = 'eval "${HOOK_%s:-}"' % path.stem.replace("-", "_")
        # Bash 3.2 ignores a failing [[ ]] under set -e, so stub assertions exit explicitly.
        path.write_text(f"#!/usr/bin/env bash\nset -eu\n{hook}\n{body}\n")
        path.chmod(0o700)

    def release(self, **settings):
        log = self.root / "log"
        log.write_text("")
        result = subprocess.run(
            ["bash", "scripts/release-mac.sh"], cwd=self.root,
            env=dict(PATH=str(self.bin), HOME=str(self.root), TMPDIR=str(self.tmp),
                     BUILT_APP=str(self.app), FINAL=str(self.dmg), LOG=str(log),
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

    def staged(self, prefix):
        return [e.split("/dmg-root/kikigaki.app/")[1] for e in self.events if e.startswith(prefix)]

    def assert_rejected(self, cases):
        """Each case is (label, expected stderr, environment, template change)."""
        pristine = self.root / "pristine.app"
        shutil.copytree(self.template, pristine)
        for label, message, settings, change in cases:
            shutil.rmtree(self.template)
            shutil.copytree(pristine, self.template)
            shutil.rmtree(self.app.parent, ignore_errors=True)
            self.reset_output()
            with self.subTest(label):
                if change:
                    change(self.template / "Contents")
                result = self.release(**settings)
                self.assertNotEqual(result.returncode, 0, result.stderr)
                self.assertIn(message, result.stderr)
                self.assert_clean()

    def test_build_and_signing_gates(self):
        def hook(tool, condition, action):
            return {f"HOOK_{tool}": f"if [[ {condition} ]]; then {action}; fi"}

        def codesign(args, action):
            return hook("codesign", f'"$1 $2" == "{args}"', action)

        def cargo_version(output):
            return hook("cargo", '"$1 $2" == "tauri --version"', f"{output}; exit 0")

        listing = """echo '1) ABC "kikigaki"'"""
        self.assert_rejected([(label, message, settings, None) for label, message, settings in (
            ("no identity", "not found in keychain", {"HOOK_security": "exit 0"}),
            ("two identities", "more than one", {"HOOK_security": f"{listing}; {listing}; exit 0"}),
            ("identity listing fails", "find-identity failed", {"HOOK_security": f"{listing}; exit 1"}),
            ("CLI version is not literal", "tauri-cli 2.11.4 is required", cargo_version("echo tauri-cli 2x11x4")),
            ("CLI version fails", "tauri-cli 2.11.4 is required", cargo_version("echo tauri-cli 2.11.4; exit 1")),
            ("no app", "kikigaki.app not found", hook("cargo", '"$1 $2" == "tauri build"', "exit 0")),
            ("app signature", "staged signature rejected", hook(
                "codesign", '$1 == --verify && $4 == */dmg-root/*', "echo staged signature rejected >&2; exit 42")),
            ("no certificate leaf", "certificate leaf", codesign("-d -r-", "echo cdhash; exit 0")),
            ("wrong Authority", "Authority is not exactly",
             hook("codesign", "$1 == -dvv", "echo Authority=kikigaki2; exit 0")),
            ("no runtime flag", "hardened runtime", codesign("-d -vvv", "echo 'flags=0x0(none)'; exit 0")),
            ("codesign -vvv fails", "could not inspect signature",
             codesign("-d -vvv", "echo 'flags=0x10000(runtime)'; exit 1")),
            ("entitlements", "entitlements must both", codesign("-d --entitlements", "echo '<plist><dict/></plist>'; exit 0")),
            ("vendor hash", "sha256 mismatch", hook("shasum", "$3 == */vendor/*", "echo bad; exit 0")),
            ("ONNX bytes", "differs from the verified vendor copy",
             hook("codesign", '$1 == --remove-signature && $2 == *ort-bundled*', 'echo changed >> "$2"')),
            ("app not in image", "is missing inside", hook(
                "hdiutil", "$1 == attach",
                'while [[ $1 != -mountpoint ]]; do shift; done; echo "$2" > "$HOME/mount"; exit 0')),
        )])

    def test_version_mismatch(self):
        (self.root / "crates/kikigaki/tauri.conf.json").write_text('{"version":"9"}')
        result = self.release()
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("tauri.conf.json version", result.stderr)
        self.assert_clean()
        (self.root / "Cargo.toml").write_text("[workspace.package]\n")
        self.assertIn("could not read [workspace.package] version", self.release().stderr)

    def test_old_entitlements_form(self):
        result = self.release(HOOK_codesign='if [[ $* == "-d --entitlements - --xml"* ]]; then exit 1; fi')
        self.assertEqual(result.returncode, 0, result.stderr)

    def test_mounted_directory_is_preserved(self):
        (self.root / "sitecustomize.py").write_text("import os\nos.path.ismount = lambda path: True\n")
        result = self.release(FAIL="before-mount", PYTHONPATH=str(self.root))
        self.assertEqual(result.returncode, 43, result.stderr)
        self.assertTrue(self.mount().is_dir())

    def test_inspection_gates(self):
        def only(tool, condition, action):
            return {f"HOOK_{tool}": f"if [[ {condition} ]]; then {action}; fi"}

        def otool(*lines):
            body = "".join(f"echo '\t{line} (compatibility version 1.0.0)'; " for line in lines)
            return only("otool", "$1 == -L && $2 == */MacOS/*", f'echo "$2:"; {body}exit 0')

        def helper(contents):
            (contents / "Frameworks/helper.dylib").write_text("fixture")

        def model(contents):
            (contents / "Resources/Models").mkdir()
            (contents / "Resources/Models/x.bin").write_text("fixture")

        rejected = "unexpected linked library"
        no_otool = "no usable otool -L output"
        cases = [
            ("find", "failed to enumerate files", only("find", "$* != */Resources*", "exit 1"), None),
            ("model find", "failed to enumerate bundled model", only("find", "$* == */Resources*", "exit 1"), None),
            ("no Mach-O", "no Mach-O files", {"HOOK_file": "echo data; exit 0"}, None),
            ("main missing", "expected Mach-O", {}, lambda c: (c / "MacOS/kikigaki").unlink()),
            ("ORT missing", "expected Mach-O", {}, lambda c: (c / "Frameworks/libonnxruntime.dylib").unlink()),
            ("nm fails", "nm failed", {"HOOK_nm": "echo T _main; exit 7"}, None),
            ("strings fails", "strings failed", {"HOOK_strings": "echo x; exit 7"}, None),
            ("strings silent", "strings printed nothing", {"HOOK_strings": "exit 0"}, None),
            ("espeak in nm", "espeak_ symbol", {"HOOK_nm": "echo T _espeak_Synth; exit 0"}, None),
            ("espeak in strings", "espeak_ symbol", {"HOOK_strings": "echo espeak_Initialize; exit 0"}, None),
            ("espeak data", "espeak-ng-data", {"HOOK_strings": "echo /x/espeak-ng-data; exit 0"}, None),
            ("otool fails", "otool -L failed", only("otool", "$1 == -L", 'echo "$2:"; exit 7'), None),
            ("otool silent", no_otool, only("otool", "$1 == -L", "exit 0"), None),
            ("otool header only", no_otool, otool(), None),
            ("otool no header", no_otool, only("otool", "$1 == -L", "echo /usr/lib/libSystem.B.dylib; exit 0"), None),
            ("dylib install name only", no_otool,
             only("otool", "$1 == -L && $2 == *.dylib", 'echo "$2:"; echo /usr/lib/self.dylib; exit 0'), None),
            *((lib, rejected, otool("/usr/lib/libSystem.B.dylib", lib), None) for lib in (
                "/opt/homebrew/lib/libunexpected.dylib",
                "/usr/lib/../../opt/homebrew/lib/libx.dylib",
                "/System/Library/x y/..",
                "@loader_path/../../../../tmp/libonnxruntime.dylib",
                "@executable_path/../Frameworks/libonnxruntime.d/../../x.dylib",
            )),
            ("Mach-O under models", "under a models directory",
             only("file", "$2 == */Models/*", "echo Mach-O; exit 0"), model),
        ]
        for name, action in (("silent", "exit 0"), ("cannot open", "echo \"cannot open (x)\"; exit 0"),
                             ("cannot read", "echo \"cannot read (x)\"; exit 0"),
                             ("unreadable", "echo regular file, no read permission; exit 0"),
                             ("error", "echo ERROR: bad magic; exit 0"), ("fails", "echo data; exit 1")):
            cases.append((f"file {name} for a helper", "could not classify",
                          only("file", "$2 == */helper.dylib", action), helper))
            cases.append((f"file {name} for a model", "could not classify",
                          only("file", "$2 == */Models/*", action), model))
        self.assert_rejected(cases)

    def test_metadata_gates(self):
        def plist(key, value):
            return {"HOOK_PlistBuddy": f"if [[ $2 == *{key} ]]; then echo '{value}'; exit 0; fi"}

        def minos(value):
            body = f"printf 'cmd LC_BUILD_VERSION\\nminos {value}\\n'; exit 0"
            return {"HOOK_otool": f"if [[ $1 == -l ]]; then {body}; fi"}

        cases = [(f"{key}={value!r}", message, plist(key, value), None) for key, value, message in (
            ("LSMinimumSystemVersion", "14.0", "LSMinimumSystemVersion is"),
            ("CFBundleIdentifier", "x", "CFBundleIdentifier is"),
            ("LSUIElement", "false", "LSUIElement is not true"),
            ("NSMicrophoneUsageDescription", "", "NSMicrophoneUsageDescription is empty"),
            ("CFBundleShortVersionString", "1.2.4", "CFBundleShortVersionString"),
        )]
        cases += [(f"minos {v}", "not minos 13.0", minos(v), None) for v in ("13.0.1", "13x0", "14.0", "")]

        def directory(path):
            path.unlink()
            path.mkdir()
            (path / "x").write_text("x")

        def link(path):
            path.unlink()
            path.symlink_to(self.root / "Cargo.toml")

        for name in ("NOTICE", "licenses/README", *(f"licenses/{lib}.LICENSE" for lib in (
                "sherpa-onnx", "onnxruntime", "silero-vad", "hayamimi"))):
            cases.append((f"no {name}", "notice/license file", {},
                          lambda c, n=name: (c / "Resources" / n).unlink()))
        for label, change in (("empty", lambda p: p.write_text("")), ("directory", directory), ("link", link)):
            cases.append((f"{label} NOTICE", "notice/license file", {},
                          lambda c, f=change: f(c / "Resources/NOTICE")))
        self.assert_rejected(cases)

    def test_bad_checksum_record(self):
        other = "printf x > other; exec real-shasum -a 256 other"
        for label, action in (("empty", "exit 0"), ("wrong digest", f"echo \"{'0' * 64}  ${{3}}\"; exit 0"),
                              ("other file", f"{other}; exit 0")):
            self.reset_output()
            with self.subTest(label):
                result = self.release(HOOK_shasum=f"if [[ $3 == *.dmg ]]; then {action}; fi")
                self.assertNotEqual(result.returncode, 0, result.stderr)
                self.assert_clean()

    def test_installed_cli_is_used(self):
        result = self.release(HOOK_cargo='if [[ "$1 $2" == "tauri --version" && ! -e "$HOME/seen" ]]; '
                                         'then : > "$HOME/seen"; exit 1; fi')
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("install", self.events)

    def test_rebuild_after_the_copy_does_not_change_the_release(self):
        result = self.release(HOOK_codesign='if [[ "$1 $2" == "-d -vvv" ]]; then '
                              'echo rebuilt > "$BUILT_APP/Contents/MacOS/kikigaki"; '
                              'echo late > "$BUILT_APP/Contents/Frameworks/late.dylib"; fi')
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.main.read_text(), "rebuilt\n")
        self.assertEqual(self.dmg.read_bytes(), b"fixture")

    def test_cdpath_is_ignored(self):
        (self.root / "other/scripts").mkdir(parents=True)
        result = self.release(CDPATH=str(self.root / "other"))
        self.assertEqual(result.returncode, 0, result.stderr)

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
        for name in ("SIGINT", "SIGTERM", "SIGHUP", "SIGQUIT", "SIGUSR1", "SIGALRM"):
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

    def test_replaced_checksum_is_never_unlinked(self):
        # Replaced right after the first link, then the second link fails.
        (self.root / "sitecustomize.py").write_text("""
import os
link = os.link
def replace_checksum(source, dest):
    if dest.endswith(".dmg"):
        raise OSError("simulated link failure")
    link(source, dest)
    os.unlink(dest)
    with open(dest, "w") as other:
        other.write("concurrent")
os.link = replace_checksum
""")
        result = self.release(PYTHONPATH=str(self.root))
        self.assertNotEqual(result.returncode, 0)
        self.assertEqual(self.checksum.read_text(), "concurrent")
        self.assertFalse(self.dmg.exists())

    def test_lstat_failure_after_first_link(self):
        # The destination cannot be inspected: success needs no inspection, and
        # a rollback that cannot prove ownership leaves the file alone.
        for fail_link in (False, True):
            self.reset_output()
            with self.subTest(fail_link=fail_link):
                (self.root / "sitecustomize.py").write_text(f"""
import os
link, lstat = os.link, os.lstat
def no_lstat(path, *args, **kwargs):
    if str(path).startswith({str(self.out / "kikigaki-")!r}) and str(path).endswith(".sha256") and os.path.exists(path):
        raise OSError("simulated lstat failure")
    return lstat(path, *args, **kwargs)
def maybe_link(source, dest):
    if {fail_link} and dest.endswith(".dmg"):
        raise OSError("simulated link failure")
    link(source, dest)
os.link, os.lstat = maybe_link, no_lstat
""")
                result = self.release(PYTHONPATH=str(self.root))
                if fail_link:
                    self.assertNotEqual(result.returncode, 0)
                    self.assertEqual(list(self.out.iterdir()), [self.checksum])
                else:
                    self.assertEqual(result.returncode, 0, result.stderr)
                    self.assertCountEqual(self.out.iterdir(), [self.dmg, self.checksum])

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
        self.assertCountEqual(self.staged("lipo "),
                              ["Contents/MacOS/kikigaki", "Contents/Frameworks/libonnxruntime.dylib"])
        self.assertEqual(self.events[-5:], [
            f"create {image}", f"verify {image}",
            f"attach {image}", "mounted-signature", f"detach {self.mount()}",
        ])
        build = next(e for e in self.events if e.startswith("build "))
        self.assertTrue(build.startswith("build native "), build)
        self.assertIn(" --target aarch64-apple-darwin ", build.split(" -- ")[0] + " ")
        self.assertTrue(build.endswith(" -- --locked --no-default-features --features punct"), build)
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
        self.assertIn("Contents/MacOS/kikigaki", self.staged("lipo "))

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
        self.assertFalse(any(e.startswith("create ") for e in self.events))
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

    def test_missing_arm64_slice(self):
        extra = self.app / "Contents/Frameworks/extra helper.dylib"
        (self.template / "Contents/Frameworks" / extra.name).write_text("fixture")
        for app_path in (self.main, self.ort, extra):
            path = str(app_path.relative_to(self.app))
            self.reset_output()
            with self.subTest(path=path):
                result = self.release(WRONG_SLICE=path)
                self.assertNotEqual(result.returncode, 0)
                self.assertEqual(self.staged("lipo ")[-1], path)
                self.assert_clean()


if __name__ == "__main__":
    unittest.main()
