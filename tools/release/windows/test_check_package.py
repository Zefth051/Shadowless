import hashlib
import json
from pathlib import Path
from struct import pack_into
import subprocess
import sys
import tempfile
import unittest
import warnings
from zipfile import ZipFile, ZipInfo


CHECKER = Path(__file__).with_name("check_package.py")
MANIFEST = CHECKER.with_name("package-manifest.json")
NOTICE_MAP = CHECKER.with_name("notice-map.json")
PAYLOAD_DIR = "Shadowless-0.1.0"
PORTABLE_NAME = "Shadowless-0.1.0-Portable-win-x64.zip"


def pe_fixture(version=(14, 51), import_name=None, *, delay=False):
    """A PE32+ image with one file-backed section and an optional import."""
    image = bytearray(1024)
    image[:2] = b"MZ"
    pack_into("<I", image, 60, 64)
    image[64:68] = b"PE\0\0"
    pack_into("<HH", image, 68, 0x8664, 1)
    pack_into("<H", image, 84, 240)
    optional = 88
    pack_into("<HBB", image, optional, 0x20B, *version)
    pack_into("<I", image, optional + 60, 512)
    pack_into("<I", image, optional + 108, 16)
    pack_into("<III", image, optional + 240 + 12, 0x1000, 512, 512)
    if import_name:
        directory, stride = (13, 32) if delay else (1, 20)
        pack_into("<II", image, optional + 112 + directory * 8, 0x1000, 2 * stride)
        if delay:
            pack_into("<II", image, 512, 1, 0x1080)
        else:
            pack_into("<I", image, 512 + 12, 0x1080)
        image[640:640 + len(import_name)] = import_name
    return image


class InstallerTests(unittest.TestCase):
    def test_installed_quick_editor_runs_on_the_live_smoke_core(self):
        root = CHECKER.parents[3]
        workflow = (root / ".github/workflows/unified-ci.yml").read_text()
        smoke = CHECKER.with_name("Test-InstalledRelease04.ps1").read_text()
        self.assertIn("-BeforeUninstall $quickEditor -AfterQuit $diagnostics", workflow)
        self.assertIn("Test-QuickEditor04.ps1 -InstallDir $InstallDir -Clips $Clips -Pipe $Pipe", workflow)
        self.assertLess(smoke.index("& $BeforeUninstall $installDir $clips $pipe"),
                        smoke.index("Invoke-CheckedProcess $launcher '--quit'"))
        self.assertGreater(smoke.index("& $AfterQuit $installDir $clips"),
                           smoke.index("Invoke-CheckedProcess $launcher '--quit'"))
        allow = (root / "tools/ci/make-ci-branch.sh").read_text().split("ALLOW=(", 1)[1].split(")", 1)[0]
        self.assertIn("tools/release/windows", allow.split())
        self.assertIn(".github/workflows/unified-ci.yml", allow.split())
        editor = CHECKER.with_name("Test-QuickEditor04.ps1").read_text()
        self.assertIn("req $Pipe", editor)
        self.assertIn('1000 4000 all $options', editor)
        self.assertIn("foreach ($options in 'precise', 'precise merge')", editor)

    def test_no_code_line_starts_with_a_character_code(self):
        # Inno's preprocessor reads any line starting with '#' as a directive (#13#10 broke CI run 15).
        root = Path(__file__).resolve().parents[3]
        lines = (root / "installer/Shadowless-0.4.iss").read_text(encoding="utf-8").splitlines()
        bad = [n for n, line in enumerate(lines, 1) if line.lstrip().startswith("#") and line.lstrip()[1:2].isdigit()]
        self.assertEqual(bad, [])

    def test_setup_always_reuses_the_legacy_install_and_replaces_its_log(self):
        root = Path(__file__).resolve().parents[3]
        setup = (root / "installer/Shadowless-0.4.iss").read_text(encoding="utf-8")
        legacy = (root / "installer/Shadowless.iss").read_text(encoding="utf-8")
        builder = CHECKER.with_name("Build-Release04.ps1").read_text(encoding="utf-8")
        app_id = next(line for line in legacy.splitlines() if line.startswith("AppId="))
        legacy_guid = app_id.removeprefix("AppId={{").removesuffix("}")
        self.assertIn(f'#define LegacyAppId "{legacy_guid}"', setup.splitlines())
        self.assertEqual([line for line in setup.splitlines() if line.startswith("AppId=")],
                         ["AppId={{{#LegacyAppId}}"])
        self.assertNotIn("LegacyUpgrade", setup + builder)
        for directive in ("UsePreviousAppDir=yes", "UninstallLogMode=overwrite",
                          "DefaultDirName={autopf}\\Shadowless",
                          "DisableDirPage=no", "PrivilegesRequired=admin",
                          "ArchitecturesInstallIn64BitMode=x64compatible"):
            self.assertIn(directive, setup.splitlines())
        self.assertNotIn("[UninstallDelete]", setup)


class PackageTests(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.package = Path(tmp.name) / "stage"
        self.package.mkdir()
        self.archive = self.package.parent / PORTABLE_NAME
        required = json.loads(MANIFEST.read_text(encoding="utf-8"))["required"]
        notice_map = json.loads(NOTICE_MAP.read_text(encoding="utf-8"))
        for pattern in required:
            name = pattern.replace("*", "1")
            if name != "SHA256SUMS.txt":
                self.put(name)
            for notice in notice_map[pattern]:
                self.put(notice)
        self.put("licenses/third-party/windows/README.md")
        self.checksums()

    def put(self, name, content=None):
        if content is None:
            content = pe_fixture() if Path(name).suffix.lower() in (".dll", ".exe") else b"fixture\n"
        path = self.package / name
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_bytes(content)

    def checksums(self):
        lines = [
            f"{hashlib.sha256(path.read_bytes()).hexdigest()}  "
            f"{path.relative_to(self.package).as_posix()}\n"
            for path in sorted(self.package.rglob("*"))
            if path.is_file() and path.name != "SHA256SUMS.txt"
        ]
        self.put("SHA256SUMS.txt", "".join(lines).encode())

    def zip_package(self, prefix=f"{PAYLOAD_DIR}/"):
        with ZipFile(self.archive, "w") as archive:
            for path in self.package.rglob("*"):
                if path.is_file():
                    archive.write(path, prefix + path.relative_to(self.package).as_posix())

    def check(self, error=None, package=None, checker=CHECKER):
        result = subprocess.run(
            [sys.executable, "-I", str(checker), str(package or self.package)],
            capture_output=True,
            text=True,
        )
        if error is None:
            self.assertEqual(result.returncode, 0, result.stderr)
        else:
            self.assertEqual(result.returncode, 1, result.stderr)
            self.assertIn(error, result.stderr)

    def test_accepts_complete_tree_and_zip(self):
        self.put("engine/msquic.dll")
        self.checksums()
        self.check()
        self.zip_package()
        self.check(package=self.archive)
        with ZipFile(self.archive, "a") as archive:
            archive.writestr(f"{PAYLOAD_DIR}/", "")
        self.check(package=self.archive)

    def test_rejects_wrong_portable_name(self):
        self.zip_package()
        old_name = self.archive.with_name("Shadowless-0.4.0-win-x64-portable.zip")
        self.archive.rename(old_name)
        self.check("expected portable ZIP name", package=old_name)

    def test_rejects_flat_zip_or_wrong_payload_name(self):
        for prefix in ("", "Shadowless-0.4.0/"):
            with self.subTest(prefix=prefix):
                self.zip_package(prefix)
                self.check("outside the ZIP payload", package=self.archive)

    def test_requires_launcher_obs_copy_and_playback_dll_at_payload_root(self):
        for name in ("Shadowless.exe", "runtime/obs.dll", "runtime/libmpv-2.dll"):
            with self.subTest(name=name):
                (self.package / name).unlink(missing_ok=True)
                self.checksums()
                self.check(f"missing required package entries: {name.casefold()}")
                self.put(name)

    def test_rejects_obs_copy_different_from_engine_runtime(self):
        self.put("runtime/obs.dll", pe_fixture(version=(14, 44)))
        self.checksums()
        self.check("runtime/obs.dll differs from engine/obs.dll")

    def test_rejects_missing_required_file_even_with_updated_checksums(self):
        (self.package / "runtime/shadowless-core-proto.exe").unlink()
        self.checksums()
        self.check("missing required")

    def test_rejects_changed_payload(self):
        self.put("BUILD.txt", b"changed\n")
        self.check("hash mismatch")

    def test_rejects_incomplete_checksum_file(self):
        sums = self.package / "SHA256SUMS.txt"
        lines = sums.read_bytes().splitlines(keepends=True)
        sums.write_bytes(b"".join(lines[1:]))
        self.check("checksum coverage")

    def test_rejects_duplicate_checksum(self):
        sums = self.package / "SHA256SUMS.txt"
        lines = sums.read_bytes().splitlines(keepends=True)
        sums.write_bytes(b"".join(lines + lines[:1]))
        self.check("duplicate checksum")

    def test_rejects_unlisted_files(self):
        self.put("extra.dll")
        self.checksums()
        self.check("not allowed")

    def test_rejects_input_access_helper(self):
        self.put("shadowless-input-setup.exe")
        self.checksums()
        self.check("not allowed")

    def test_rejects_bundled_runtime_even_under_allowed_directory(self):
        for filename in ("vcruntime140_1.dll", "MSVCP140.dll", "concrt140.dll",
                         "vccorlib140.dll", "vc_redist.x64.exe"):
            with self.subTest(filename=filename):
                name = f"engine/data/libobs/{filename}"
                self.put(name)
                self.checksums()
                self.check(f"forbidden bundled VC++ runtime: {name}")
                self.zip_package()
                self.check(f"forbidden bundled VC++ runtime: {name}", package=self.archive)
                (self.package / name).unlink()

    def test_requires_linker_minimum_only_for_vc_runtime_importers(self):
        self.put("engine/msquic.dll", pe_fixture((14, 99), b"ucrtbase.dll"))
        self.put("runtime/shadowless-core-proto.exe", pe_fixture((14, 51), b"VCRUNTIME140.dll"))
        self.checksums()
        self.check()
        self.put("runtime/overlay-win.exe", pe_fixture((14, 52), b"Msvcp140.dll", delay=True))
        self.checksums()
        self.check("VC++ linker version 14.52 exceeds the declared minimum: runtime/overlay-win.exe")

    def test_rejects_launcher_runtime_import(self):
        self.put("Shadowless.exe", pe_fixture((14, 44), b"VCRUNTIME140.dll", delay=True))
        self.checksums()
        self.check("Shadowless.exe imports the VC++ runtime")

    def test_rejects_allowed_binary_without_notice_mapping(self):
        checker = self.package.parent / CHECKER.name
        checker.write_bytes(CHECKER.read_bytes())
        manifest = json.loads(MANIFEST.read_text(encoding="utf-8"))
        manifest["allowed"].append("engine/new-dependency.dll")
        checker.with_name(MANIFEST.name).write_text(json.dumps(manifest), encoding="utf-8")
        checker.with_name(NOTICE_MAP.name).write_bytes(NOTICE_MAP.read_bytes())
        self.put("engine/new-dependency.dll")
        self.checksums()
        self.check("no notice mapping for manifest pattern: engine/new-dependency.dll", checker=checker)

    def test_rejects_missing_mapped_notice_with_updated_checksums(self):
        notice = "licenses/third-party/windows/NAudio-c89fee9-license.txt"
        (self.package / notice).unlink()
        self.checksums()
        self.check(f"missing mapped notice: {notice}")

    def test_requires_ffmpeg_040_provenance(self):
        provenance = "licenses/third-party/ffmpeg/BUILD_PROVENANCE-0.4.0.json"
        manifest = json.loads(MANIFEST.read_text(encoding="utf-8"))
        notice_map = json.loads(NOTICE_MAP.read_text(encoding="utf-8"))
        self.assertIn(provenance, manifest["required"])
        for pattern, notices in notice_map.items():
            if "LICENSE.FFmpeg.txt" in notices and pattern != "LICENSE.FFmpeg.txt":
                self.assertIn(provenance, notices, pattern)
        (self.package / provenance).unlink()
        self.checksums()
        self.check(f"missing required package entries: {provenance.casefold()}")

    def test_accepts_known_copying_lib_text_but_rejects_import_library(self):
        self.put("licenses/third-party/obs/w32-pthreads/COPYING.LIB", b"License text\n")
        self.checksums()
        self.check()
        self.put("licenses/third-party/obs/w32-pthreads/import.lib")
        self.checksums()
        self.check("forbidden")

    def test_rejects_dev_artifacts_inside_allowed_subtrees(self):
        for name in (
            ".git/HEAD", ".env.local", "tests/foo.txt", "debug.pdb",
            "clip.mp4", "clip.MKV", "server.key", "id_ed25519",
        ):
            with self.subTest(name=name):
                name = f"engine/data/libobs/{name}"
                self.put(name)
                self.checksums()
                self.check("forbidden")
                (self.package / name).unlink()
                for parent in (self.package / name).parents:
                    if parent == self.package or any(parent.iterdir()):
                        break
                    parent.rmdir()

    def test_rejects_personal_paths_and_private_keys_in_text(self):
        for content in (
            b"state=/ho" + b"me/owner/dev/config",  # split so the publish audit does not flag the fixture
            br"state=C:\Us" + br"ers\owner\dev",
            ("state=C:/Us" + "ers/owner/dev").encode("utf-16-le"),
            b"-----BEGIN OPENSSH " + b"PRIVATE KEY-----",  # split so scanners do not flag the fixture itself
        ):
            with self.subTest(content=content):
                self.put("BUILD.txt", content)
                self.checksums()
                self.check("sensitive text")

    def test_rejects_symlink_in_tree(self):
        try:
            (self.package / "engine/data/libobs/link").symlink_to(self.package / "BUILD.txt")
        except OSError as error:
            self.skipTest(f"symlinks unavailable ({error})")
        self.check("link")

    def test_rejects_zip_paths_unsafe_on_windows(self):
        for name in ("../BUILD.txt", "engine\\obs.dll", "BUILD.txt:stream", "engine/NUL.txt"):
            with self.subTest(name=name):
                self.zip_package()
                with ZipFile(self.archive, "a") as archive:
                    # Passing a string normalizes backslashes on Windows before the validator sees them.
                    # Keep the raw central-directory name in this intentionally malformed ZIP fixture.
                    entry = ZipInfo(f"{PAYLOAD_DIR}/{name}")
                    entry.filename = entry.orig_filename = f"{PAYLOAD_DIR}/{name}"
                    archive.writestr(entry, "bad")
                self.check("unsafe path", package=self.archive)

    def test_rejects_duplicate_zip_entries(self):
        for name in ("BUILD.txt", "build.txt"):
            with self.subTest(name=name):
                self.zip_package()
                with warnings.catch_warnings(), ZipFile(self.archive, "a") as archive:
                    warnings.simplefilter("ignore", UserWarning)
                    archive.writestr(f"{PAYLOAD_DIR}/{name}", "duplicate")
                self.check("duplicate path", package=self.archive)


if __name__ == "__main__":
    unittest.main()
