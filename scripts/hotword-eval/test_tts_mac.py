"""Exercise tts-mac.sh publication with synthetic manifests and local transfers."""

import shutil
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path


class PublicationTests(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name).resolve()
        self.tmp = self.root / "tmp"
        self.tmp.mkdir()
        shutil.copyfile(Path(__file__).with_name("tts-mac.sh"), self.root / "tts-mac.sh")
        data = self.root / "data"
        data.mkdir()
        for manifest, key in (("target", "a"), ("negative", "b")):
            (data / f"{manifest}.tsv").write_text(f"{key}\tspoken\tterm\treading\n")

        # Use an isolated PATH so a missing stub cannot invoke a real SSH client.
        self.bin = self.root / "bin"
        self.bin.mkdir()
        for tool in "awk bash comm dirname find mkdir mktemp mv rm rmdir sed sort".split():
            (self.bin / tool).symlink_to(shutil.which(tool))
        (self.bin / "python3").symlink_to(sys.executable)
        self.stub("ssh", """case "$*" in
    *mktemp*) echo /tmp/kikigaki-tts.fake ;;
esac
""")
        self.stub("scp", """case "$3" in
    fake.invalid:*) ;;  # staged download
    *) exit 0 ;;  # manifest upload
esac
stage=$(cd "$4" && pwd -P)
printf %s "$stage" > "$HOME/stage-path"
case "$stage" in
    "$HOME"/out/*)
        printf concurrent > "$stage/take.txt"
        printf recording > "$stage/original.wav"
        mkdir "$stage/other"
        ;;
esac
printf generated-a > "$4/a.wav"
if [ "$MISSING" = no ]; then printf generated-b > "$4/b.wav"; fi
""")
        self.out = self.root / "out"
        self.out.mkdir()
        (self.out / "original.wav").write_bytes(b"unrelated recording")
        (self.out / "notes.txt").write_bytes(b"keep me")

    def stub(self, name, body):
        path = self.bin / name
        path.write_text("#!/bin/sh\nset -eu\n" + body)
        path.chmod(0o700)

    def publish(self, missing=False):
        return subprocess.run(
            ["bash", "tts-mac.sh", "--out-dir", str(self.out)],
            cwd=self.root,
            env={
                "PATH": str(self.bin),
                "HOME": str(self.root),
                "TMPDIR": str(self.tmp),
                "KIKIGAKI_MAC": "fake.invalid",
                "MISSING": "yes" if missing else "no",
            },
            capture_output=True, text=True,
        )

    def contents(self):
        return {path.name: path.read_bytes() for path in self.out.iterdir()}

    def test_publish_preserves_unrelated_files(self):
        expected = self.contents()
        expected.update({"a.wav": b"generated-a", "b.wav": b"generated-b"})
        result = self.publish()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.contents(), expected)

    def test_cleanup_preserves_files_added_under_output(self):
        self.tmp = self.out
        result = self.publish()
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("unexpected WAV ids:", result.stderr)
        stage = Path((self.root / "stage-path").read_text())
        self.assertIn(self.out, stage.parents)
        self.assertEqual((stage / "original.wav").read_bytes(), b"recording")
        self.assertEqual((stage / "take.txt").read_bytes(), b"concurrent")
        self.assertTrue((stage / "other").is_dir())
        self.assertFalse((stage / "a.wav").exists())
        self.assertFalse((stage / "b.wav").exists())
        self.assertEqual(list(stage.parent.iterdir()), [stage])

    def test_cleanup_skips_replaced_stage(self):
        self.stub("scp", """case "$3" in
    fake.invalid:*) ;;
    *) exit 0 ;;
esac
stage=$(cd "$4" && pwd -P)
printf %s "$stage" > "$HOME/stage-path"
mv "$stage" "$HOME/moved"
mkdir "$stage"
printf recording > "$stage/a.wav"
exit 42
""")
        result = self.publish()
        self.assertEqual(result.returncode, 42, result.stderr)
        stage = Path((self.root / "stage-path").read_text())
        self.assertEqual((stage / "a.wav").read_bytes(), b"recording")

    def test_stages_in_private_temp_directory_with_symlinked_output(self):
        destination = self.out
        self.out = self.root / "out-link"
        self.out.symlink_to(destination, target_is_directory=True)
        result = self.publish()
        self.assertEqual(result.returncode, 0, result.stderr)
        stage = Path((self.root / "stage-path").read_text())
        self.assertIn(self.tmp, stage.parents)
        self.assertEqual(list(self.tmp.iterdir()), [])
        self.assertEqual((destination / "a.wav").read_bytes(), b"generated-a")

    def test_second_id_collision_refuses_entire_batch(self):
        (self.out / "b.wav").write_bytes(b"original take")
        before = self.contents()
        result = self.publish()
        self.assertEqual((result.returncode != 0, self.contents()), (True, before))

    def test_dangling_symlink_refuses_entire_batch(self):
        link = self.out / "b.wav"
        link.symlink_to("missing")
        result = self.publish()
        self.assertNotEqual(result.returncode, 0)
        self.assertEqual(link.readlink(), Path("missing"))
        self.assertFalse((self.out / "a.wav").exists())

    def test_directory_refuses_entire_batch(self):
        directory = self.out / "b.wav"
        directory.mkdir()
        result = self.publish()
        self.assertNotEqual(result.returncode, 0)
        self.assertEqual(list(directory.iterdir()), [])
        self.assertFalse((self.out / "a.wav").exists())

    def test_late_collision_preserves_concurrent_files(self):
        # Create b.wav after batch preflight, just before Python publishes a and b.
        (self.bin / "python3").unlink()
        self.stub("python3", f"""printf recorded > "$HOME/out/b.wav"
exec "{sys.executable}" "$@"
""")
        expected = self.contents()
        expected.update({"a.wav": b"generated-a", "b.wav": b"recorded"})
        result = self.publish()
        self.assertNotEqual(result.returncode, 0)
        self.assertIn(f"refusing to overwrite {self.out / 'b.wav'}", result.stderr)
        self.assertEqual(self.contents(), expected, result.stderr)
        self.assertFalse(Path((self.root / "stage-path").read_text()).exists())

    def test_missing_staged_id_leaves_destination_unchanged(self):
        before = self.contents()
        result = self.publish(missing=True)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("missing WAV ids:", result.stderr)
        self.assertEqual(self.contents(), before)
        self.assertEqual(list(self.tmp.iterdir()), [])


if __name__ == "__main__":
    unittest.main()
