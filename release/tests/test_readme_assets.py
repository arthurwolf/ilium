"""Keep the root README's download links aligned with release outputs."""

from pathlib import Path
import hashlib
import re
import sys
import unittest


PROJECT_ROOT = Path(__file__).resolve().parents[2]
MANIFEST = PROJECT_ROOT / "release" / "targets.toml"
sys.path.insert(0, str(PROJECT_ROOT / "release" / "scripts"))
import build_linux_packages
import build_macos_packages
import build_windows_installers
import release_pipeline
import release_tool


LATEST_DOWNLOAD = re.compile(
    r"https://github\.com/arthurwolf/ilium/releases/latest/download/([^\s)]+)"
)


class ReadmeReleaseAssetTests(unittest.TestCase):
    def test_root_readme_links_every_published_user_download(self):
        targets = release_tool.load_targets(MANIFEST)
        expected = {target["archive"] for target in targets}
        expected.add("SHA256SUMS")
        for architecture in ("x86_64", "aarch64"):
            expected.update(build_linux_packages.package_names(architecture))
            expected.update(build_macos_packages.package_names(architecture))
        expected.update(build_windows_installers.INSTALLER_NAMES)

        readme = (PROJECT_ROOT / "README.md").read_text(encoding="utf-8")
        if "Complete preview: [v0.1.1-preview.7]" in readme:
            base = "https://github.com/arthurwolf/ilium/releases/download/v0.1.1-preview.7/"
            pinned = re.findall(re.escape(base) + r"([^\s)]+)", readme)
            self.assertEqual(set(pinned), expected)
            self.assertEqual(len(pinned), len(expected), "duplicate preview download links")
            all_downloads = set(re.findall(
                r"https://github\.com/arthurwolf/ilium/releases/"
                r"(?:latest/download|download/[^/\s)]+)/[^\s)]+", readme,
            ))
            self.assertEqual(all_downloads, {base + name for name in expected})
            rows = {
                "Linux x86_64": {"ilium-linux-x86_64.tar.gz", *build_linux_packages.package_names("x86_64")},
                "Linux ARM64": {"ilium-linux-aarch64.tar.gz", *build_linux_packages.package_names("aarch64")},
                "macOS Apple Silicon": {"ilium-macos-aarch64.tar.gz", *build_macos_packages.package_names("aarch64")},
                "macOS Intel": {"ilium-macos-x86_64.tar.gz", *build_macos_packages.package_names("x86_64")},
                "Windows x86_64": {"ilium-windows-x86_64.zip", *build_windows_installers.INSTALLER_NAMES},
            }
            for system, names in rows.items():
                count = len(names)
                row = re.search(rf"(?m)^\| {re.escape(system)} \({count} of {count} available[^\n]*$", readme)
                self.assertIsNotNone(row, system)
                self.assertEqual(set(re.findall(re.escape(base) + r"([^\s)]+)", row.group())), names, system)
            return
        if "Linux preview: [v0.1.1-linux.3]" in readme:
            # The published documentation can remain on the preview while the
            # workspace is prepared for the next, not-yet-published release.
            base = "https://github.com/arthurwolf/ilium/releases/download/"
            # One combined prerelease carries both architectures; ARM64 rpm and Snap stay "coming soon".
            preview = {
                "v0.1.1-linux.3": {
                    "ilium-linux-x86_64.tar.gz", "SHA256SUMS", *build_linux_packages.package_names("x86_64"),
                    "ilium-linux-aarch64.tar.gz", "ilium-linux-aarch64.deb",
                    "ilium-linux-aarch64.AppImage", "ilium-linux-aarch64.flatpak",
                },
                "v0.1.1-preview.5": {f"ilium-macos-aarch64.{ext}" for ext in ("tar.gz", "zip", "pkg", "dmg")},
                "v0.1.1-preview.6": set(build_windows_installers.INSTALLER_NAMES) | {"ilium-windows-x86_64.zip"},
            }
            for tag, names in preview.items():
                pinned = re.findall(re.escape(base + tag + "/") + r"([^\s)]+)", readme)
                self.assertEqual(set(pinned), names, tag)
                self.assertEqual(len(pinned), len(names), "duplicate preview links in " + tag)
            self.assertEqual(LATEST_DOWNLOAD.findall(readme), [])
            all_downloads = set(re.findall(
                r"https://github\.com/arthurwolf/ilium/releases/"
                r"(?:latest/download|download/[^/\s)]+)/[^\s)]+", readme,
            ))
            allowed = {base + tag + "/" + name for tag, names in preview.items() for name in names}
            self.assertEqual(all_downloads, allowed, "unexpected download channel")
            self.assertNotIn("v0.1.1-linux.1/", readme)
            self.assertNotIn("v0.1.1-linux.2/", readme)
            self.assertRegex(readme, r"(?m)^\| Linux ARM64 \(4 of 6 available and verified;")
            self.assertRegex(readme, r"(?m)^\| macOS Apple Silicon \(4 of 4 available and verified;")
            self.assertRegex(readme, r"(?m)^\| Windows x86_64 \(3 of 3 available and verified;")
            for system in ("macOS Intel",):
                self.assertRegex(readme, rf"(?m)^\| {re.escape(system)} \| .*\*\*\(coming soon; not yet available\)\*\* \|$")
            self.assertIn("two of six Linux ARM64 formats (rpm, Snap)", readme)
            return
        actual = set(LATEST_DOWNLOAD.findall(readme))

        self.assertEqual(
            actual,
            expected,
            "README direct download links differ from the release asset inventory; "
            f"missing={sorted(expected - actual)}, unexpected={sorted(actual - expected)}",
        )

    def test_official_archives_match_rust_and_packaging_inventory(self):
        source = (PROJECT_ROOT / "src/ilium-animation-js/src/release.rs").read_text()
        table = source.split("pub const PACKAGES:", 1)[1].split("];", 1)[0]
        rows = re.findall(
            r'\(\s*"([^"]+)"\s*,\s*"([^"]+)"\s*,\s*"([0-9a-f]{64})"\s*,?\s*\)',
            table,
        )
        inventory = {filename: digest for _identifier, filename, digest in rows}
        self.assertEqual(len(rows), len(inventory), "duplicate Rust release package")
        self.assertEqual(inventory, release_tool.APPROVED_PACKAGES)
        for filename, digest in inventory.items():
            with self.subTest(package=filename):
                archive = PROJECT_ROOT / "src/ilium-animation-js/assets/packages" / filename
                self.assertEqual(hashlib.sha256(archive.read_bytes()).hexdigest(), digest)

    def test_both_installers_pin_current_official_archives(self):
        for installer in ("install.sh", "install.ps1"):
            lines = (PROJECT_ROOT / "release" / installer).read_text().splitlines()
            for filename, expected in release_tool.APPROVED_PACKAGES.items():
                with self.subTest(installer=installer, package=filename):
                    digests = [digest for line in lines if filename in line
                               for digest in re.findall(r"[0-9a-f]{64}", line)]
                    self.assertGreaterEqual(len(digests), 2,
                                            "install and existing-install checks need release pins")
                    self.assertEqual(set(digests), {expected})

    def test_quick_start_commands_match_public_installer_contract(self):
        readme = (PROJECT_ROOT / "README.md").read_text(encoding="utf-8")

        self.assertIn(release_pipeline.POSIX_COMMAND, readme)
        self.assertIn(release_pipeline.WINDOWS_COMMAND, readme)


if __name__ == "__main__":
    unittest.main()
