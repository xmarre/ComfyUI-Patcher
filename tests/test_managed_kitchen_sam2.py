"""SAM2-specific dependency sync regression tests; no GPU or network required."""
import contextlib
import json
from pathlib import Path
import sys
import tempfile
import unittest
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "src-tauri" / "src"))
import managed_kitchen_pip as guard

COMMIT = "a" * 40


class Distribution:
    def __init__(self, root, version, origin=None):
        self.root, self.version, self.origin = root, version, origin or {}

    def read_text(self, name):
        return json.dumps(self.origin)

    def locate_file(self, name):
        return self.root / name


class Sam2PipTests(unittest.TestCase):
    def setUp(self):
        self.directory = tempfile.TemporaryDirectory()
        self.addCleanup(self.directory.cleanup)
        self.root = Path(self.directory.name)
        self.source = self.root / "requirements.txt"
        self.original = "numpy\nrequests\ngit+" + guard.SAM2_URL + "\n"
        self.source.write_text(self.original)
        self.args = ["install", "-r", str(self.source)]
        (self.root / "sam2").mkdir()
        (self.root / "sam2" / "__init__.py").touch()
        self.distributions = {
            "torch": Distribution(self.root, "2.10.0+cu130"),
            "torchvision": Distribution(self.root, "0.25.0+cu130"),
            "numpy": Distribution(self.root, "2.1.0"),
            "setuptools": Distribution(self.root, "80.0"),
            "wheel": Distribution(self.root, "0.45"),
        }
        self.calls = []
        self.addCleanup(patch.stopall)
        patch.object(guard, "_distribution", side_effect=self.distributions.get).start()
        self.remote = patch.object(guard, "_sam2_source_commit", return_value=COMMIT).start()
        patch.object(guard, "_pip_install", side_effect=self.install).start()

    def install(self, args):
        self.calls.append(args)
        if any(arg.startswith("SAM-2 @ ") for arg in args):
            self.distributions["SAM-2"] = self.sam2()

    def sam2(self, commit=COMMIT):
        return Distribution(self.root, "1.0", {"url": guard.SAM2_URL,
                            "vcs_info": {"vcs": "git", "commit_id": commit}})

    def assert_final(self, result):
        path = Path(result[2])
        self.assertTrue(path.parent.samefile(self.root))
        self.assertEqual(path.read_text(), "numpy\nrequests\nSAM-2==1.0\n")
        constraint = Path(result[-1])
        self.assertEqual(constraint.read_text(), "torch==2.10.0+cu130\ntorchvision==0.25.0+cu130\n")
        self.assertEqual(self.source.read_text(), self.original)
        return path, constraint

    def test_existing_matching_revision_is_reused_and_dependencies_resolved(self):
        self.distributions["SAM-2"] = self.sam2()
        with contextlib.ExitStack() as stack:
            result = guard.prepare_sam2_install_args(self.args, stack)
            path, constraint = self.assert_final(result)
            self.assertEqual(self.calls, [])
            self.remote.assert_called_once()
        self.assertFalse(path.exists())
        self.assertFalse(constraint.exists())

    def test_fresh_install_is_nonisolated_and_only_sam2_has_no_deps(self):
        with contextlib.ExitStack() as stack:
            result = guard.prepare_sam2_install_args(self.args, stack)
            self.assert_final(result)
        self.assertEqual(self.calls, [["--no-build-isolation", "--no-deps", "--no-cache-dir",
                                      "SAM-2 @ git+" + guard.SAM2_URL + "@" + COMMIT]])

    def test_changed_commit_reinstalls_only_sam2_even_at_same_version(self):
        self.distributions["SAM-2"] = self.sam2("b" * 40)
        with contextlib.ExitStack() as stack:
            self.assert_final(guard.prepare_sam2_install_args(self.args, stack))
        self.assertEqual(self.calls[0][:4], ["--no-build-isolation", "--no-deps", "--no-cache-dir", "--force-reinstall"])

    def test_missing_prerequisites_are_installed_under_runtime_and_kitchen_constraints(self):
        del self.distributions["numpy"]
        del self.distributions["wheel"]
        kitchen = self.root / "constraint.txt"
        kitchen.write_text("comfy-kitchen==0.2.40\n")
        with contextlib.ExitStack() as stack:
            result = guard.prepare_sam2_install_args([*self.args, "-c", str(kitchen)], stack)
            self.assertEqual(result[3:5], ["-c", str(kitchen)])
            self.assertEqual(self.calls[0][:2], ["-c", str(kitchen)])
            self.assertEqual(self.calls[0][-2:], ["wheel", "numpy>=1.24.4"])
            self.assertNotIn("--no-build-isolation", self.calls[0])
            self.assertIn("--no-build-isolation", self.calls[1])

    def test_missing_or_incompatible_torch_is_rejected_before_network_or_install(self):
        del self.distributions["torch"]
        with contextlib.ExitStack() as stack:
            with self.assertRaisesRegex(ValueError, "torch>=2.5.1"):
                guard.prepare_sam2_install_args(self.args, stack)
        self.remote.assert_not_called()
        self.assertEqual(self.calls, [])

    def test_non_target_or_option_bearing_manifests_remain_unchanged(self):
        for text in ("numpy\n", "git+" + guard.SAM2_URL + "@main\n",
                     "git+https://github.com/other/sam2\n",
                     self.original + "--require-hashes\n",
                     self.original + "-r other.txt\n"):
            self.source.write_text(text)
            with contextlib.ExitStack() as stack:
                self.assertEqual(guard.prepare_sam2_install_args(self.args, stack), self.args)
        self.remote.assert_not_called()
        self.assertEqual(self.calls, [])

    def test_unrelated_non_utf8_manifest_is_left_to_pip(self):
        self.source.write_bytes(b"# coding: cp1252\n# \xe4\nrequests\n")
        with contextlib.ExitStack() as stack:
            self.assertEqual(guard.prepare_sam2_install_args(self.args, stack), self.args)
        self.remote.assert_not_called()

    def test_editable_sam2_is_not_silently_overwritten(self):
        self.distributions["SAM-2"] = Distribution(self.root, "1.0", {"dir_info": {"editable": True}})
        with contextlib.ExitStack() as stack:
            with self.assertRaisesRegex(ValueError, "editable"):
                guard.prepare_sam2_install_args(self.args, stack)
        self.assertEqual(self.calls, [])

    def test_failed_install_keeps_original_manifest_and_cleans_temporary_files(self):
        with patch.object(guard, "_pip_install", side_effect=RuntimeError("build failed")):
            with contextlib.ExitStack() as stack:
                with self.assertRaisesRegex(RuntimeError, "build failed"):
                    guard.prepare_sam2_install_args(self.args, stack)
        self.assertEqual(self.source.read_text(), self.original)
        self.assertEqual(list(self.root.glob(".patcher-sam2-*")), [])

    def test_incomplete_installed_origin_is_not_accepted(self):
        with patch.object(guard, "_pip_install"):
            with contextlib.ExitStack() as stack:
                with self.assertRaisesRegex(ValueError, "requested Git revision"):
                    guard.prepare_sam2_install_args(self.args, stack)


if __name__ == "__main__":
    unittest.main()
