import importlib.util
from pathlib import Path
import tempfile
import unittest

SPEC = importlib.util.spec_from_file_location("release_toolchains", Path(__file__).with_name("verify_lemex_release_toolchains.py"))
MODULE = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(MODULE)


class ReleaseToolchainTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)
        (self.root / "codex-rs").mkdir()
        for filename in ("codex-rs/rust-toolchain.toml", "codex-rs/Cargo.lock", "MODULE.bazel"):
            (self.root / filename).write_text((MODULE.ROOT / filename).read_text())

    def test_current_native_release_pins(self):
        self.assertEqual(MODULE.verify(self.root, {}), "1.99.1")

    def test_cargo_nightly_requires_advisory_review(self):
        (self.root / "codex-rs/rust-toolchain.toml").write_text('[toolchain]\nchannel="nightly"\n')
        with self.assertRaisesRegex(ValueError, "stable"):
            MODULE.verify(self.root, {})

    def test_bootstrap_cannot_enable_nightly_backend(self):
        with self.assertRaisesRegex(ValueError, "BOOTSTRAP"):
            MODULE.verify(self.root, {"RUSTC_BOOTSTRAP": "1"})

    def test_dalek_upgrade_requires_removing_or_reviewing_exception(self):
        path = self.root / "codex-rs/Cargo.lock"
        path.write_text(path.read_text().replace('name = "curve25519-dalek"\nversion = "4.1.3"', 'name = "curve25519-dalek"\nversion = "4.2.0"'))
        with self.assertRaisesRegex(ValueError, "Reassess"):
            MODULE.verify(self.root, {})

    def test_nightly_toolchains_cannot_match_linux_or_macos(self):
        path = self.root / "MODULE.bazel"
        path.write_text(path.read_text().replace('"@platforms//os:windows"', '"@platforms//os:linux"'))
        with self.assertRaisesRegex(ValueError, "Windows"):
            MODULE.verify(self.root, {})


if __name__ == "__main__":
    unittest.main()
