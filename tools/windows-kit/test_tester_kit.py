import hashlib
import os
from pathlib import Path
import re
import shutil
import subprocess
import tempfile
import unittest
import zipfile


KIT = Path(__file__).resolve().parent
VERSION = re.search(r"^SHADOWLESS_VERSION=(.+)$", (KIT.parents[1] / "version.env").read_text(), re.M)[1]
PORTABLE = f"Shadowless-{VERSION}"
ROOT = f"{PORTABLE}-prueba/"
MANIFEST = "SHA256SUMS.txt"


class TesterKitTests(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.directory = Path(temp.name)

    def portable_zip(self, *, bad_hash=False, unlisted_file=False):
        archive = self.directory / "candidate.zip"
        files = {
            "Shadowless.exe": b"fixture",
            "licenses/license.txt": b"preserve these\nbytes\n",
            "THIRD_PARTY_NOTICES.md": b"fixture notices",
        }
        manifest = "".join(f"{hashlib.sha256(data).hexdigest()}  {name}\r\n"
                           for name, data in files.items())
        if bad_hash:
            files["Shadowless.exe"] += b"changed"
        if unlisted_file:
            files["runtime/extra.dll"] = b"unlisted"
        files[MANIFEST] = manifest.encode()
        with zipfile.ZipFile(archive, "w") as output:
            for name, data in files.items():
                output.writestr(f"{PORTABLE}/{name}", data)
        return archive, files

    def package(self, archive, output, expected=None):
        if expected is None:
            expected = hashlib.sha256(archive.read_bytes()).hexdigest()
        return subprocess.run(
            ["bash", str(KIT / "make-tester-kit.sh"), str(archive),
             str(KIT / "Collect-Diagnostics.ps1"), str(output)],
            env={**os.environ, "EXPECTED_PORTABLE_SHA256": expected},
            capture_output=True, text=True,
        )

    def test_layout_hashes_line_endings_and_determinism(self):
        archive, files = self.portable_zip()
        output = self.directory / "private kit.zip"
        second = self.directory / "second.zip"
        for path in (output, second):
            result = self.package(archive, path)
            self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(output.read_bytes(), second.read_bytes())
        sidecar = output.with_suffix(".zip.sha256")
        self.assertEqual(sidecar.read_text(),
                         f"{hashlib.sha256(output.read_bytes()).hexdigest()}  {output.name}\n")
        kit_files = {
            "Iniciar Shadowless.cmd", "Iniciar-Shadowless.ps1", "Diagnostico.cmd",
            "Collect-Diagnostics.ps1", "GUIA.txt", "CODIGO-FUENTE.txt", "SHA256SUMS-kit.txt",
        }
        with zipfile.ZipFile(output) as kit:
            names = {f"{PORTABLE}/{name}" for name in files} | kit_files
            self.assertEqual(kit.namelist(), sorted(ROOT + name for name in names))
            self.assertEqual({entry.date_time for entry in kit.infolist()}, {(1980, 1, 1, 0, 0, 0)})
            for name, data in files.items():
                self.assertEqual(kit.read(f"{ROOT}{PORTABLE}/{name}"), data)
            for name in kit_files:
                data = kit.read(ROOT + name)
                self.assertIn(b"\r\n", data, name)
                self.assertNotRegex(data, rb"(?<!\r)\n|\r(?!\n)", name)
            checksums = kit.read(ROOT + "SHA256SUMS-kit.txt").decode()
            self.assertEqual(checksums.splitlines(), [
                f"{hashlib.sha256(kit.read(ROOT + name)).hexdigest()}  {name}"
                for name in sorted(names - {"SHA256SUMS-kit.txt"})
            ])
            self.assertTrue(kit.read(ROOT + "Iniciar-Shadowless.ps1").startswith(b"\xef\xbb\xbf"))

    def test_rejects_bad_or_incomplete_checksums(self):
        for options in ({}, {"bad_hash": True}, {"unlisted_file": True}):
            with self.subTest(options=options):
                archive, _ = self.portable_zip(**options)
                output = self.directory / "rejected.zip"
                result = self.package(archive, output, expected=None if options else "0" * 64)
                self.assertNotEqual(result.returncode, 0)
                self.assertFalse(output.exists())
                self.assertFalse(output.with_suffix(".zip.sha256").exists())

    def test_refuses_to_overwrite_zip_or_sidecar(self):
        archive, _ = self.portable_zip()
        for filename in ("existing.zip", "existing.zip.sha256"):
            with self.subTest(filename=filename):
                existing = self.directory / filename
                existing.write_bytes(b"keep")
                result = self.package(archive, self.directory / "existing.zip")
                self.assertNotEqual(result.returncode, 0)
                self.assertEqual(existing.read_bytes(), b"keep")
                existing.unlink()

    def test_launcher_only_uses_kit_profile_and_checks_running_instances(self):
        launcher = (KIT / "tester" / "Iniciar-Shadowless.ps1").read_text(encoding="utf-8-sig")
        self.assertNotRegex(launcher, r"(?i)registry|HK(?:CU|LM)|reg\.exe|"
                                      r"GetFolderPath|\$env:(APPDATA|LOCALAPPDATA|USERPROFILE)|AppData\\")
        self.assertIn(r"'perfil\Roaming'", launcher)
        self.assertIn(r"'perfil\Local'", launcher)
        self.assertIn("Get-Process", launcher)
        for name in ("Shadowless", "shadowless-core*", "shadowless-app"):
            self.assertIn(f"'{name}'", launcher)
        self.assertIn("$process.Path", launcher)
        self.assertIn(".StartsWith(", launcher)
        self.assertLess(launcher.index("Get-Process"), launcher.index("[Diagnostics.Process]::Start"))

    def test_output_root_encoding(self):
        launcher = (KIT / "tester" / "Iniciar-Shadowless.ps1").read_text(encoding="utf-8-sig")
        encoder = re.search(r"(?ms)^function ConvertTo-SettingsToken\(.*?^}", launcher).group()
        vectors = {
            r"C:\Prueba privada\Clips": "C:%5CPrueba%20privada%5CClips",
            r"D:\Grabación\José\Clips": "D:%5CGrabaci%C3%B3n%5CJos%C3%A9%5CClips",
            r"C:\._-:@+%~\🎮\Clips": "C:%5C._-:@%2B%25%7E%5C%F0%9F%8E%AE%5CClips",
        }
        if pwsh := shutil.which("pwsh"):
            for path, expected in vectors.items():
                result = subprocess.run([pwsh, "-NoProfile", "-Command",
                                         f"{encoder}\nConvertTo-SettingsToken '{path}'"],
                                        capture_output=True, text=True, check=True)
                self.assertTrue(result.stdout.strip().endswith(expected), result.stdout)
        else:
            # Port the launcher byte loop and read its allowed range and hex format from the script.
            keep = re.search(r"-cmatch '\^\[([^\]]+)\]\$'", encoder).group(1)
            hexadecimal = re.search(r"ToString\('(X\d+)'\)", encoder).group(1)
            self.assertIn("[Text.Encoding]::UTF8.GetBytes($value)", encoder)
            self.assertIn("'%' + $byte.ToString", encoder)
            for path, expected in vectors.items():
                encoded = "".join(chr(byte) if re.fullmatch(f"[{keep}]", chr(byte))
                                  else "%" + format(byte, hexadecimal[1:] + hexadecimal[0])
                                  for byte in path.encode("utf-8"))
                self.assertEqual(encoded, expected)
