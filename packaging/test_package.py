import hashlib
import json
import subprocess
import sys
import shutil
from pathlib import Path
import plistlib
import tempfile
import unittest
from unittest import mock

from package import (
    build_package,
    cargo_metadata,
    dependency_notices,
    macos_package,
    native_version,
    report_dpkg_shlibdeps_diagnostics,
    stage,
    windows_sign,
)
from macos_signing import configure
from verify_release import expected_assets, verify_existing_release


class PackageTests(unittest.TestCase):
    def test_windows_signature_is_timestamped_and_verified(self):
        with mock.patch.dict("os.environ", {}, clear=True), mock.patch("package.subprocess.run") as run:
            windows_sign(Path("app.exe"), "ABC123")
        commands = [call.args[0] for call in run.call_args_list]
        self.assertEqual(commands[0][:4], ["signtool", "sign", "/sha1", "ABC123"])
        self.assertIn("/tr", commands[0])
        self.assertEqual(commands[1][:4], ["signtool", "verify", "/pa", "/all"])

    def test_existing_release_must_match_commit_and_contain_every_asset(self):
        tag = "v1.2.3"
        commit = "0123456789abcdef"
        release = {
            "tagName": tag,
            "targetCommitish": commit,
            "assets": [{"name": name} for name in expected_assets(tag)],
        }
        verify_existing_release(release, tag, commit)

        invalid_releases = {
            "tag": {**release, "tagName": "v1.2.2"},
            "target commit": {**release, "targetCommitish": "fedcba9876543210"},
            "missing assets": {**release, "assets": release["assets"][:-1]},
        }
        for diagnostic, invalid in invalid_releases.items():
            with self.subTest(diagnostic=diagnostic), self.assertRaisesRegex(ValueError, diagnostic):
                verify_existing_release(invalid, tag, commit)

    def test_only_merged_usr_libc6_diversion_diagnostics_are_suppressed(self):
        diagnostics = "\n".join((
            "dpkg-shlibdeps: warning: diversions involved - output may be incorrect",
            " diversion by libc6 from: /lib64/ld-linux-x86-64.so.2",
            "dpkg-shlibdeps: warning: diversions involved - output may be incorrect",
            " diversion by libc6 to: /lib64/ld-linux-x86-64.so.2.usr-is-merged",
            "dpkg-shlibdeps: warning: an unexpected diagnostic",
        ))
        with mock.patch("sys.stderr") as stderr:
            report_dpkg_shlibdeps_diagnostics(diagnostics)
        stderr.write.assert_has_calls([
            mock.call("dpkg-shlibdeps: warning: an unexpected diagnostic"),
            mock.call("\n"),
        ])

    def test_missing_or_partial_apple_release_credentials_fail(self):
        with mock.patch.dict("os.environ", {}, clear=True), mock.patch("macos_signing.subprocess.run") as run:
            with self.assertRaises(SystemExit):
                configure()
            run.assert_not_called()
            with mock.patch.dict("os.environ", {"SIGNING_IDENTITY": "Developer ID: Test"}):
                with self.assertRaises(SystemExit):
                    configure()
            run.assert_not_called()

    @mock.patch.object(Path, "symlink_to", autospec=True)
    def test_macos_seals_the_completed_bundle_before_building_the_image(self, symlink):
        with tempfile.TemporaryDirectory() as temporary, mock.patch.dict("os.environ", {}, clear=True):
            staged = Path(temporary) / "payload"
            staged.mkdir()
            output = Path(temporary) / "release.dmg"
            with mock.patch("package.subprocess.run") as run:
                macos_package(staged, output)
            symlink.assert_called_once_with(staged / "Applications", "/Applications", target_is_directory=True)
            commands = [call.args[0] for call in run.call_args_list]
            self.assertEqual(commands[0][:2], ["xattr", "-cr"])
            self.assertEqual(commands[1][:4], ["codesign", "--force", "--sign", "-"])
            self.assertEqual(commands[2][:4], ["codesign", "--verify", "--deep", "--strict"])
            self.assertEqual(commands[3][:2], ["hdiutil", "create"])
            self.assertEqual(commands[4][:2], ["hdiutil", "verify"])

    @mock.patch.object(Path, "symlink_to", autospec=True)
    def test_distribution_requires_signing_and_staples_only_after_notarization(self, symlink):
        with tempfile.TemporaryDirectory() as temporary, mock.patch.dict("os.environ", {
            "PARCHMINT_REQUIRE_NOTARIZATION": "1",
        }, clear=True):
            staged = Path(temporary) / "payload"
            staged.mkdir()
            output = Path(temporary) / "release.dmg"
            with mock.patch("package.subprocess.run") as run:
                with self.assertRaises(ValueError):
                    macos_package(staged, output)
                run.assert_not_called()
                symlink.assert_not_called()
            with mock.patch.dict("os.environ", {
                "PARCHMINT_MACOS_SIGNING_IDENTITY": "Developer ID Application: Test",
                "PARCHMINT_MACOS_NOTARY_PROFILE": "test-profile",
            }), mock.patch("package.subprocess.run") as run:
                macos_package(staged, output)
            symlink.assert_called_once_with(staged / "Applications", "/Applications", target_is_directory=True)
            commands = [call.args[0] for call in run.call_args_list]
            self.assertIn("--options", commands[1])
            self.assertEqual(commands[-3][:3], ["xcrun", "notarytool", "submit"])
            self.assertEqual(commands[-2][:3], ["xcrun", "stapler", "staple"])
            self.assertEqual(commands[-1][:3], ["xcrun", "stapler", "validate"])

    def test_cargo_metadata_uses_utf8_even_with_a_windows_code_page(self):
        metadata = {"packages": [{"description": "はと — a writing tool"}], "workspace_members": []}
        payload = json.dumps(metadata, ensure_ascii=False).encode("utf-8")
        real_run = subprocess.run

        def emit_metadata(_command, **options):
            return real_run(
                [sys.executable, "-c", f"import os; os.write(1, bytes.fromhex('{payload.hex()}'))"],
                **options,
            )

        # Exercise Python's actual pipe decoder, forcing the Windows fallback
        # even when this directed regression runs on Linux or macOS.
        with mock.patch("subprocess._text_encoding", return_value="cp1252"), \
                mock.patch("package.subprocess.run", side_effect=emit_metadata):
            self.assertEqual(cargo_metadata(), metadata)

    def test_dependency_notices_preserve_source_text_and_version_metadata(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            source = root / "dependency"
            source.mkdir()
            (source / "LICENSE-MIT").write_text("upstream copyright and license")
            destination = root / "release"
            dependency_notices(destination, {
                "workspace_members": [],
                "packages": [{"id": "example", "name": "example", "version": "1.2.3",
                              "license": "MIT", "repository": "https://example.com/source",
                              "manifest_path": str(source / "Cargo.toml"), "license_file": None}],
            })
            notices = destination / "licenses/dependencies"
            self.assertEqual((notices / "example-1.2.3/LICENSE-MIT").read_text(),
                             "upstream copyright and license")
            self.assertIn('"version": "1.2.3"', (notices / "packages.json").read_text())
            self.assertTrue((notices / "Cargo.lock").is_file())

    def test_staging_keeps_executable_and_notices_in_the_installed_application(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            binary = root / "binary"
            binary.write_bytes(b"release executable")
            layouts = {
                "linux": ("usr/bin/parchmint", "usr/share/doc/parchmint"),
                "macos": ("ParchMint.app/Contents/MacOS/parchmint", "ParchMint.app/Contents/Resources"),
                "windows": ("parchmint.exe", "."),
            }
            for platform, (executable, documents) in layouts.items():
                with self.subTest(platform=platform):
                    staged = root / platform
                    documentation = stage(binary, staged, platform, "0.1.0")
                    self.assertEqual(documentation, staged / documents)
                    for name in ("LICENSE", "install.md", "user-guide.md", "licenses/source-sans-3.txt",
                                 "licenses/source-serif-4.txt"):
                        self.assertTrue((documentation / name).is_file(), name)
                    self.assertEqual((staged / executable).read_bytes(), binary.read_bytes())
                    if sys.platform != "win32":
                        self.assertEqual((staged / executable).stat().st_mode & 0o777, 0o755)
                    if platform == "macos":
                        metadata = plistlib.loads((staged / "ParchMint.app/Contents/Info.plist").read_bytes())
                        self.assertEqual(metadata["CFBundleVersion"], "0.1.0")
                        self.assertEqual(metadata["CFBundleExecutable"], "parchmint")

    def test_native_versions_do_not_silently_change_upgrade_ordering(self):
        self.assertEqual(native_version("0.1.0"), "0.1.0")
        for version in ("0.1.0-rc.1", "0.1.0+build", "01.2.3", "256.0.0", "1.256.0", "1.0.65536"):
            with self.subTest(version=version), self.assertRaises(ValueError):
                native_version(version)

    @unittest.skipUnless(sys.platform == "linux" and shutil.which("dpkg-shlibdeps"), "requires Debian packaging tools")
    def test_debian_package_installs_menu_entry_dependencies_and_executable(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            staged = root / "payload"
            binary = Path("/bin/true")  # Small real ELF file exercises dependency discovery.
            stage(binary, staged, "linux", "0.1.0")
            output = root / "ParchMint.deb"
            build_package(staged, output, "linux", "0.1.0", "x86_64")
            control = subprocess.check_output(["dpkg-deb", "--field", str(output)], encoding="utf-8")
            for field in ("Package: parchmint", "Version: 0.1.0", "Architecture: amd64", "libc6 (>=", "libxkbcommon-x11-0"):
                self.assertIn(field, control)
            installed = root / "installed"
            subprocess.run(["dpkg-deb", "--extract", str(output), str(installed)], check=True)
            executable = installed / "usr/bin/parchmint"
            self.assertEqual(executable.read_bytes(), binary.read_bytes())
            self.assertEqual(executable.stat().st_mode & 0o777, 0o755)
            self.assertIn("Exec=parchmint %f", (installed / "usr/share/applications/parchmint.desktop").read_text())
            self.assertTrue((installed / "usr/share/doc/parchmint/LICENSE").is_file())
            digest = hashlib.sha256(output.read_bytes()).hexdigest()
            self.assertEqual(output.with_suffix(".deb.sha256").read_text(), f"{digest}  {output.name}\n")
            with self.assertRaises(FileExistsError):
                build_package(staged, output, "linux", "0.1.0", "x86_64")


if __name__ == "__main__":
    unittest.main()
