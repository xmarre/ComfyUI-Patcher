import importlib.util
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import time
import unittest
from unittest.mock import patch
import uuid
import zipfile
from concurrent.futures import ThreadPoolExecutor


SCRIPT = Path(__file__).resolve().parents[1] / "src-tauri/src/managed_kitchen_build.py"
SPEC = importlib.util.spec_from_file_location("managed_kitchen_build", SCRIPT)
BUILD = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(BUILD)

UPSTREAM = ["75-real", "80-real", "89", "90a-real", "100f", "120f"]


class ArchitectureTests(unittest.TestCase):
    def test_selects_existing_optimized_code_and_ptx_targets(self):
        for capability, expected in {
            (7, 5): "75-real", (8, 0): "80-real", (8, 6): "80-real",
            (8, 9): "89", (9, 0): "90a-real", (10, 0): "100f",
            (10, 3): "100f", (12, 0): "120f", (12, 1): "120f",
        }.items():
            with self.subTest(capability=capability):
                self.assertEqual(BUILD.auto_targets([("visible", capability)], UPSTREAM), [expected])
        self.assertEqual(BUILD.auto_targets([("a", (12, 0)), ("b", (8, 9)), ("c", (12, 1))], UPSTREAM),
                         ["89", "120f"])

    def test_unknown_devices_and_unsupported_source_defaults_fall_back(self):
        self.assertIsNone(BUILD.auto_targets([], UPSTREAM))
        self.assertIsNone(BUILD.auto_targets([("known", (8, 9)), ("unknown", (11, 0))], UPSTREAM))
        self.assertIsNone(BUILD.auto_targets([("Hopper", (9, 0))], ["89", "120f"]))

    def test_nvcc_virtual_and_cubin_support_are_distinct(self):
        with patch.object(BUILD, "output", return_value=b"") as run:
            self.assertTrue(BUILD.nvcc_supports("nvcc", ["120f-virtual", "120a-real"], {}))
        args = run.call_args.args[0]
        self.assertIn("--dryrun", args)
        self.assertIn("--generate-code=arch=compute_120f,code=[compute_120f]", args)
        self.assertIn("--generate-code=arch=compute_120a,code=[sm_120a]", args)
        with patch.object(BUILD, "output", side_effect=subprocess.CalledProcessError(1, ["nvcc"])):
            self.assertFalse(BUILD.nvcc_supports("nvcc", ["120f"], {}))

    def test_explicit_and_universal_profiles(self):
        self.assertEqual(BUILD.parse_architectures("120f; 89,120f"), ["120f", "89"])
        for bad in ("12.0", "120f; --flag", "120f;;89", "native"):
            with self.subTest(value=bad), self.assertRaises(ValueError):
                BUILD.parse_architectures(bad)
        with patch.object(BUILD, "cuda_setup_policy", return_value=("89;120f", False)):
            with patch.object(BUILD, "visible_gpus", return_value=[]), patch.object(BUILD, "nvcc_supports", return_value=False):
                env = {"COMFY_CUDA_ARCHS": "80"}
                self.assertEqual(BUILD.configure_architectures(env, "upstream", "", None, "nvcc", None, (13, 0)),
                                 ("89;120f", False))
                self.assertNotIn("COMFY_CUDA_ARCHS", env)
                with self.assertRaisesRegex(ValueError, "do not support"):
                    BUILD.configure_architectures(env, "custom", "90a-real", None, "nvcc", None, (13, 0))

    def test_auto_parallelism_honors_memory_and_cgroup_limits(self):
        gib = 1024 ** 3
        with tempfile.TemporaryDirectory() as temporary:
            cgroup = Path(temporary)
            (cgroup / "cpu.max").write_text("400000 100000")
            (cgroup / "memory.max").write_text(str(12 * gib))
            (cgroup / "memory.current").write_text(str(4 * gib))
            with patch.object(BUILD, "linux_resource_limits", return_value=[cgroup]):
                with patch.object(BUILD, "available_memory", return_value=40 * gib):
                    self.assertIn(BUILD.automatic_jobs(), (1, 2))
                    with patch.object(BUILD.os, "sched_getaffinity", create=True, return_value=set(range(16))):
                        self.assertEqual(BUILD.automatic_jobs(), 2)


class WheelCacheTests(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory(prefix="Kitchen test ")
        self.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name)
        self.cache = self.root / "wheels"
        self.cache.mkdir()
        self.wheel = self.root / "comfy_kitchen-0.1-py3-none-any.whl"
        with zipfile.ZipFile(self.wheel, "w") as archive:
            archive.writestr("comfy_kitchen/__init__.py", "BUILD = 1\n")
            for name in ("WHEEL", "METADATA", "RECORD"):
                archive.writestr(f"comfy_kitchen-0.1.dist-info/{name}", "")

    def test_verified_publication_incomplete_and_corrupted_wheels(self):
        key = "a" * 64
        (self.cache / key).mkdir()
        self.assertIsNone(BUILD.cached_wheel(self.cache, key))
        BUILD.publish_wheel(self.cache, key, self.wheel, {"wheelCacheGiB": 1})
        hit = BUILD.cached_wheel(self.cache, key)
        self.assertIsNotNone(hit)
        hit.write_bytes(b"truncated")
        self.assertIsNone(BUILD.cached_wheel(self.cache, key))
        BUILD.publish_wheel(self.cache, key, self.wheel, {"wheelCacheGiB": 1})
        self.assertEqual(BUILD.cached_wheel(self.cache, key).read_bytes(), self.wheel.read_bytes())

    def test_traversal_and_incompatible_tags(self):
        key = "b" * 64
        entry = self.cache / key
        entry.mkdir()
        (entry / "artifact.json").write_text(json.dumps({"file": "../" + self.wheel.name, "sha256": BUILD.file_digest(self.wheel)}))
        self.assertIsNone(BUILD.cached_wheel(self.cache, key))
        incompatible = self.root / "comfy_kitchen-0.1-cp01-cp01-win32.whl"
        shutil.copyfile(self.wheel, incompatible)
        with self.assertRaisesRegex(ValueError, "incompatible"):
            BUILD.validate_wheel(incompatible)

    def test_verified_wheel_survives_eviction_during_its_publication(self):
        older = "b" * 64
        newer = "a" * 64
        BUILD.publish_wheel(self.cache, older, self.wheel, {})
        BUILD.publish_wheel(self.cache, newer, self.wheel, {})
        os.utime(self.cache / older / "artifact.json", (1, 1))
        BUILD.trim_wheels(self.cache, self.wheel.stat().st_size + 200, self.cache / newer)
        self.assertIsNone(BUILD.cached_wheel(self.cache, older))
        self.assertIsNotNone(BUILD.cached_wheel(self.cache, newer))

    def test_interrupted_workspace_is_never_reused(self):
        workspace = BUILD.existing_workspace(self.root)
        (workspace / "in-progress").touch()
        self.assertNotEqual(workspace, BUILD.existing_workspace(self.root))
        self.assertTrue((workspace / "in-progress").exists())

    def test_concurrent_publication_keeps_one_verified_artifact(self):
        key = "c" * 64

        def publish():
            with BUILD.cache_lock(self.root):
                BUILD.publish_wheel(self.cache, key, self.wheel, {})

        with ThreadPoolExecutor(2) as pool:
            list(pool.map(lambda _: publish(), range(2)))
        self.assertEqual(list(self.cache.iterdir()), [self.cache / key])
        self.assertEqual(BUILD.cached_wheel(self.cache, key).read_bytes(), self.wheel.read_bytes())

    @unittest.skipIf(os.name == "nt", "requires symlink creation")
    def test_cache_cleanup_does_not_follow_symlink(self):
        elsewhere = self.root / "external"
        elsewhere.mkdir()
        (elsewhere / "keep").touch()
        (self.cache / ("e" * 64)).symlink_to(elsewhere, target_is_directory=True)
        BUILD.remove_cache_directory(self.cache / ("e" * 64))
        BUILD.trim_wheels(self.cache, 0, None)
        self.assertTrue((elsewhere / "keep").is_file())

    @unittest.skipIf(os.name == "nt", "requires symlink creation")
    def test_external_sdk_symlink_target_participates_in_fingerprint(self):
        headers = self.root / "host-header-location"
        headers.mkdir()
        path = headers / "header.h"
        path.write_text("#define VERSION 1\n")
        (self.cache / "includes").symlink_to(headers, target_is_directory=True)
        (headers / "cycle").symlink_to(self.cache, target_is_directory=True)
        first = BUILD.fingerprint(BUILD.fingerprint_paths([self.cache]))
        path.write_text("#define VERSION 2\n")
        self.assertNotEqual(first, BUILD.fingerprint(BUILD.fingerprint_paths([self.cache])))


class SnapshotTests(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory(prefix="Kitchen fixtures ")
        self.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name)
        self.repo = self.root / "checkout"
        self.repo.mkdir()
        self.workspace = self.root / "workspace"
        self.workspace.mkdir()
        self.git("init", "-q")
        self.git("config", "user.email", "test@example.invalid")
        self.git("config", "user.name", "Kitchen test")

    def git(self, *args):
        return subprocess.check_output(["git", *args], cwd=self.repo).decode().strip()

    def commit(self, msg):
        self.git("add", ".")
        self.git("commit", "-qm", msg)
        return self.git("rev-parse", "HEAD")

    def stage(self, revision):
        entries, _ = BUILD.checkout_manifest(self.repo, revision)
        return BUILD.sync_source(self.workspace, entries)

    def test_equivalent_commits_share_identity_and_ignore_untracked_inputs(self):
        (self.repo / "one.py").write_text("one = 1\n")
        first = self.commit("First tree")
        first_manifest = BUILD.checkout_manifest(self.repo, first)
        self.git("commit", "--allow-empty", "-qm", "Different synthetic commit")
        second = self.git("rev-parse", "HEAD")
        (self.repo / "untracked.py").write_text("never staged\n")
        self.assertNotEqual(first, second)
        self.assertEqual(BUILD.source_digest(first_manifest),
                         BUILD.source_digest(BUILD.checkout_manifest(self.repo, second)))
        source, _ = self.stage(second)
        self.assertFalse((source / "untracked.py").exists())
        self.assertFalse((source / ".git").exists())

    def test_removal_prunes_wheel_staging_and_invalidates_native_state(self):
        (self.repo / "original.py").write_text("one = 1\n")
        source, _ = self.stage(self.commit("Original"))
        (source / "build").mkdir()
        (source / "build" / "stale.py").write_text("stale = True\n")
        (self.repo / "original.py").rename(self.repo / "replacement.py")
        source, structure_changed = self.stage(self.commit("Rename"))
        self.assertTrue(structure_changed)
        self.assertFalse((source / "original.py").exists())
        self.assertFalse((source / "build").exists())
        self.assertTrue((source / "replacement.py").exists())

    def test_source_time_older_than_native_artifacts_invalidates_reuse(self):
        path = self.repo / "native.cpp"
        path.write_text("int value = 2;\n")
        self.stage(self.commit("Original"))
        stamp = self.workspace / "native-built"
        stamp.touch()
        os.utime(stamp, (2_000_000_000, 2_000_000_000))
        path.write_text("int value = 3;\n")
        _, structure_changed = self.stage(self.commit("Clock changed"))
        self.assertTrue(structure_changed)

    def test_submodule_gitlink_is_checked_and_part_of_source_identity(self):
        child = self.root / "child"
        child.mkdir()
        for args in (("init", "-q"), ("config", "user.email", "test@example.invalid"),
                     ("config", "user.name", "Kitchen test")):
            subprocess.check_call(["git", "-C", str(child), *args])
        (child / "header.h").write_text("#define VALUE 5\n")
        for args in (("add", "."), ("commit", "-qm", "header")):
            subprocess.check_call(["git", "-C", str(child), *args])
        self.git("-c", "protocol.file.allow=always", "submodule", "add", "-q", str(child), "vendor")
        base = self.commit("Add submodule")
        baseline = BUILD.source_digest(BUILD.checkout_manifest(self.repo, base))
        submodule = self.repo / "vendor"
        subprocess.check_call(["git", "-C", str(submodule), "-c", "user.email=test@example.invalid",
                               "-c", "user.name=Kitchen test", "commit", "--allow-empty", "-qm", "new gitlink"])
        with self.assertRaisesRegex(ValueError, "does not match"):
            BUILD.checkout_manifest(self.repo, base)
        newer = self.commit("Update submodule revision")
        self.assertNotEqual(baseline, BUILD.source_digest(BUILD.checkout_manifest(self.repo, newer)))

    @unittest.skipUnless(os.environ.get("KITCHEN_TEST_CMAKE") and os.environ.get("KITCHEN_TEST_NINJA"), "requires a CMake/Ninja fixture toolchain")
    def test_real_native_build_reuses_objects_and_tracks_header_edits(self):
        (self.repo / "CMakeLists.txt").write_text(
            "cmake_minimum_required(VERSION 3.18)\nproject(kitchen_fixture LANGUAGES CXX)\n"
            "add_executable(fixture native.cpp other.cpp)\n")
        (self.repo / "native.cpp").write_text('#include "value.h"\nint main() { return VALUE; }\n')
        (self.repo / "other.cpp").write_text("int other() { return 1; }\n")
        (self.repo / "value.h").write_text("#define VALUE 1\n")
        (self.repo / "package.py").write_text("flag = False\n")
        source, _ = self.stage(self.commit("Fixture"))
        env = os.environ.copy()
        ninja = os.environ["KITCHEN_TEST_NINJA"]
        cmake = os.environ["KITCHEN_TEST_CMAKE"]
        directory = self.workspace / "native"
        configure = [cmake, "-S", str(source), "-B", str(directory), "-G", "Ninja", f"-DCMAKE_MAKE_PROGRAM={ninja}"]
        ccache = os.environ.get("KITCHEN_TEST_CCACHE")
        if ccache:
            env.update(CCACHE_DIR=str(self.root / "ccache"), CCACHE_BASEDIR=str(self.workspace), CCACHE_COMPILERCHECK="content")
            configure.append(f"-DCMAKE_CXX_COMPILER_LAUNCHER={ccache}")
        subprocess.check_output(configure, env=env, stderr=subprocess.STDOUT)

        def compile_fixture():
            return subprocess.check_output([cmake, "--build", str(directory)], env=env).decode()

        self.assertIn("native.cpp", compile_fixture())
        (source / "generated.txt").touch()
        (self.repo / "package.py").write_text("flag = True\n")
        self.assertFalse(self.stage(self.commit("Python only"))[1])
        self.assertIn("no work to do", compile_fixture())
        (self.repo / "value.h").write_text("#define VALUE 2\n")
        self.assertFalse(self.stage(self.commit("Header edit"))[1])
        compiled = compile_fixture()
        self.assertIn("native.cpp", compiled)
        self.assertNotIn("other.cpp", compiled)
        if ccache:
            subprocess.check_output([cmake, "--build", str(directory), "--target", "clean"], env=env)
            compile_fixture()
            counters = dict(line.split() for line in subprocess.check_output(
                [ccache, "--print-stats"], env=env, text=True).splitlines())
            self.assertGreaterEqual(int(counters["direct_cache_hit"]) + int(counters["preprocessed_cache_hit"]), 2)


class NativeFailureTests(unittest.TestCase):
    def run_build(self, script):
        return BUILD.build_wheel([sys.executable, "-c", script], None, os.environ.copy())

    def test_compiler_crash_is_reported_before_the_build_exits(self):
        script = (
            "import sys, time\n"
            "print('FAILED: [code=139] ops/kernel.cu.o', file=sys.stderr, flush=True)\n"
            "time.sleep(1)\nsys.exit(1)\n"
        )
        reported = []
        with patch.object(BUILD, "log", side_effect=lambda message: reported.append((time.monotonic(), message))):
            with self.assertRaises(BUILD.NativeBuildFailed) as raised:
                self.run_build(script)
        self.assertTrue(raised.exception.crashed)
        self.assertIn("ops/kernel.cu.o", reported[0][1])
        self.assertGreater(time.monotonic() - reported[0][0], 0.5)

    def test_source_error_is_not_classified_as_a_crash(self):
        with self.assertRaises(BUILD.NativeBuildFailed) as raised:
            self.run_build("import sys; sys.exit('FAILED: [code=2] ops/kernel.cu.o')")
        self.assertFalse(raised.exception.crashed)

    def test_failure_without_a_native_command_keeps_the_process_error(self):
        with self.assertRaises(subprocess.CalledProcessError):
            self.run_build("import sys; sys.exit('dependency error')")

    def attempts_for(self, code):
        attempts = []

        def build_wheel(command, cwd, env):
            attempts.append(env.get("CMAKE_BUILD_PARALLEL_LEVEL"))
            raise BUILD.NativeBuildFailed("kernel.o", code)

        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            source = root / "source"
            source.mkdir()
            with (
                patch.object(BUILD, "sync_source", return_value=(source, False)),
                patch.object(BUILD, "project_requirements"),
                patch.object(BUILD, "select_managed_cuda", return_value=(None, None, None)),
                patch.object(BUILD, "verify_staged_source"),
                patch.object(BUILD, "configure_architectures", return_value=([], True)),
                patch.object(BUILD, "build_wheel", side_effect=build_wheel),
                self.assertRaises(BUILD.NativeBuildFailed),
            ):
                BUILD.build_from_snapshot(
                    root, "revision", ({}, {}), root, None, root, {"maxJobs": 12}, os.environ.copy(), "",
                )
        return attempts

    def test_only_a_compiler_crash_is_retried_once_with_fewer_jobs(self):
        self.assertEqual(self.attempts_for(139), ["12", "6"])
        self.assertEqual(self.attempts_for(2), ["12"])


class IsolatedWheelIntegration(unittest.TestCase):
    @unittest.skipUnless(os.environ.get("KITCHEN_TEST_WHEELHOUSE"), "requires exact fixture build dependencies")
    def test_resolved_build_dependencies_produce_installable_wheel(self):
        with tempfile.TemporaryDirectory(prefix="Kitchen wheel fixture ") as temporary:
            repo = Path(temporary) / "checkout"
            repo.mkdir()
            for args in (("init", "-q"), ("config", "user.email", "test@example.invalid"),
                         ("config", "user.name", "Kitchen test")):
                subprocess.check_call(["git", *args], cwd=repo)
            (repo / "pyproject.toml").write_text(
                '[build-system]\nrequires = ["setuptools", "wheel"]\nbuild-backend = "setuptools.build_meta"\n'
                '[project]\nname = "comfy-kitchen"\nversion = "0.1"\n')
            (repo / "comfy_kitchen").mkdir()
            (repo / "comfy_kitchen/__init__.py").write_text("BUILD = 1\n")
            subprocess.check_call(["git", "add", "."], cwd=repo)
            subprocess.check_call(["git", "commit", "-qm", "Fixture"], cwd=repo)
            revision = BUILD.current_head(repo)
            dist = Path(temporary) / "wheel output"
            dist.mkdir()
            root = Path(temporary) / "state"
            root.mkdir()
            workspace = root / "workspace"
            workspace.mkdir()
            snapshot = BUILD.checkout_manifest(repo, revision)
            env = dict(os.environ, PIP_NO_INDEX="1", PIP_FIND_LINKS=os.environ["KITCHEN_TEST_WHEELHOUSE"])
            settings = {"architectureMode": "upstream"}
            # The fixture has no GPU backend. Give it a fixed toolchain identity
            # to exercise the exact source/dependency wheel-cache contract.
            with (
                patch.object(BUILD, "toolchain_inputs", side_effect=lambda *args: args[3]),
                patch.object(BUILD, "cuda_setup_policy", return_value=(None, True)),
            ):
                BUILD.build_from_snapshot(repo, revision, snapshot, dist, root, workspace, settings, env, "")
                first = next(dist.glob("*.whl"))
                first_digest = BUILD.file_digest(first)
                identity = (dist / "identity").read_text()
                first.unlink()
                (dist / "identity").unlink()
                BUILD.build_from_snapshot(repo, revision, snapshot, dist, root, workspace, settings, env, identity)
                self.assertEqual((dist / "identity").read_text(), identity)
                self.assertFalse(list(dist.glob("*.whl")))
                BUILD.build_from_snapshot(repo, revision, snapshot, dist, root, workspace, settings, env, "")
                second = next(dist.glob("*.whl"))
                self.assertEqual(BUILD.file_digest(second), first_digest)
                self.assertTrue(any("cache hit" in line for line in BUILD.REPORT))
                second.unlink()
                self.assertFalse(BUILD.recover_checkpoint_wheel(root, repo, revision, snapshot, dist, f"{identity}:" + "0" * 64))
                self.assertTrue(BUILD.recover_checkpoint_wheel(
                    root, repo, revision, snapshot, dist, f"{identity}:{first_digest}"
                ))
                self.assertEqual(BUILD.file_digest(next(dist.glob("*.whl"))), first_digest)


if __name__ == "__main__":
    unittest.main()
