"""Build a Kitchen wheel in the managed interpreter's execution environment."""

import sys

# The script runs from the managed checkout. Its modules come from the trusted
# interpreter before any build backend is invoked in a separate process.
if __name__ == "__main__" and sys.path and not sys.path[0]:
    sys.path.pop(0)

import ast
import contextlib
import hashlib
import json
import os
from pathlib import Path
import platform
import re
import shutil
import stat
import subprocess
import sysconfig
import tempfile
import time
import uuid
import zipfile


SCHEMA = "v1"
REPORT = []
NATIVE_DIRECTORY_VARIABLE = "COMFY_KITCHEN_NATIVE_BUILD_DIR"
CCACHE_VERSION = "4.13.6"
CCACHE_RELEASES = {
    ("linux", "x86_64"): ("linux-x86_64-musl-static.tar.xz", "156ec57c5198cc849d92834023d09910b83dc5504c6cf405d09e6ae7b208a3e5"),
    ("linux", "aarch64"): ("linux-aarch64-musl-static.tar.xz", "2098d561e4a8e36bd06a29aedce53ea90c7e365f9573a93d91c230efbf96a958"),
    ("win32", "x86_64"): ("windows-x86_64.zip", "3d7cebb05850ad704e197b3f1d3f0f924ab6c9fdfc561578e146184fe9d89380"),
    ("win32", "aarch64"): ("windows-aarch64.zip", "bec01846b06d6d87bf35eda50544d7c8bf9b9a4859f218417a7081aa45d7fd47"),
}
ARCHITECTURE = re.compile(r"[0-9]{2,3}[af]?(?:-real|-virtual)?")
VISIBILITY = ("CUDA_VISIBLE_DEVICES", "CUDA_DEVICE_ORDER", "NVIDIA_VISIBLE_DEVICES")
INHERITED_FLAGS = re.compile(
    r"^(?:CC$|CXX$|CUDACXX$|CUDAHOSTCXX$|CFLAGS$|CXXFLAGS$|LDFLAGS$|"
    r"CMAKE_|CUDA|COMFY_|NVCC_|HIP|ROCM|CPATH$|CPLUS_INCLUDE_PATH$|C_INCLUDE_PATH$|"
    r"LIBRARY_PATH$|LD_|INCLUDE$|LIB$|LIBPATH$|SDKROOT$|MACOSX_DEPLOYMENT_TARGET$|"
    r"PYTHON|SETUPTOOLS_|SOURCE_DATE_EPOCH$|PATH$|DISTUTILS_)"
)


class CacheUnavailable(Exception):
    pass


class SnapshotUnsupported(CacheUnavailable):
    pass


def log(message):
    REPORT.append(message)
    print(f"Patcher Kitchen {message}", flush=True)


def run(args, cwd=None, *, env=None, capture=False, timeout=None):
    return subprocess.run(
        [os.fspath(arg) for arg in args], cwd=cwd, env=env, check=True,
        stdout=subprocess.PIPE if capture else None,
        stderr=subprocess.PIPE if capture else None, timeout=timeout,
    )


def output(args, cwd=None, *, env=None, timeout=None):
    return run(args, cwd, capture=True, env=env, timeout=timeout).stdout


def encoded(value):
    return json.dumps(value, sort_keys=True, separators=(",", ":"), ensure_ascii=True).encode()


def fingerprint(value):
    return hashlib.sha256(encoded(value)).hexdigest()


def file_digest(path):
    digest = hashlib.sha256()
    with path.open("rb") as stream:
        for chunk in iter(lambda: stream.read(1024 * 1024), b""):
            digest.update(chunk)
    return digest.hexdigest()


def link_or_junction(path):
    info = path.lstat()
    return stat.S_ISLNK(info.st_mode) or bool(
        getattr(info, "st_file_attributes", 0) & getattr(stat, "FILE_ATTRIBUTE_REPARSE_POINT", 0)
    )


def private_dir(path):
    path.mkdir(mode=0o700, exist_ok=True)
    if link_or_junction(path) or not path.is_dir():
        raise CacheUnavailable(f"unsafe cache directory {path}")
    return path


def cache_root(installation, repo):
    identifier = str(uuid.UUID(installation))
    if os.name == "nt":
        base = Path(os.environ.get("LOCALAPPDATA") or Path.home() / "AppData" / "Local")
    else:
        candidate = Path(os.environ.get("XDG_CACHE_HOME") or Path.home() / ".cache")
        # Prefer Linux storage for the WSL build even if XDG points at a Windows mount.
        mounted_windows = re.match(r"^/mnt/[a-z](?:/|$)", str(candidate), re.I)
        base = Path.home() / ".cache" if mounted_windows or not candidate.is_absolute() else candidate
    base = base.resolve()
    root = base / "comfyui-patcher" / "kitchen" / SCHEMA / identifier
    if root.is_relative_to(repo) or repo.is_relative_to(root):
        raise CacheUnavailable("Kitchen cache overlaps the managed checkout")
    base.mkdir(parents=True, exist_ok=True)
    for part in root.relative_to(base).parts:
        base = private_dir(base / part)
    return base


@contextlib.contextmanager
def cache_lock(root):
    path = root / "lock"
    if path.exists() and (link_or_junction(path) or not path.is_file()):
        raise CacheUnavailable(f"unsafe cache lock {path}")
    fd = os.open(path, os.O_CREAT | os.O_RDWR | getattr(os, "O_NOFOLLOW", 0), 0o600)
    with os.fdopen(fd, "r+b") as lock:
        if os.name == "nt":
            import msvcrt

            while True:
                try:
                    lock.seek(0)
                    msvcrt.locking(lock.fileno(), msvcrt.LK_NBLCK, 1)
                    break
                except OSError as error:
                    if error.errno not in (13, 36):
                        raise
                    time.sleep(0.25)
        else:
            import fcntl

            fcntl.flock(lock, fcntl.LOCK_EX)
        yield


def atomic_json(path, value):
    atomic_text(path, encoded(value))


def atomic_text(path, value):
    pending = path.with_name(f"{path.name}-{uuid.uuid4().hex}")
    try:
        pending.write_bytes(value.encode() if isinstance(value, str) else value)
        pending.replace(path)
    finally:
        pending.unlink(missing_ok=True)


def parse_architectures(value):
    targets = list(dict.fromkeys(item.strip() for item in re.split("[;,]", value)))
    if not targets or any(ARCHITECTURE.fullmatch(item) is None for item in targets):
        raise ValueError(f"invalid CUDA architecture list {value!r}")
    return targets


def select_managed_cuda(env):
    # Keep the CUDA package installed in managed Python ahead of a system CUDA 11.
    if sys.platform.startswith("linux"):
        site_paths = sorted({sysconfig.get_path(name) for name in ("purelib", "platlib")} - {None})
        for site_path in site_paths:
            root = Path(site_path) / "nvidia" / "cu13"
            nvcc = root / "bin" / "nvcc"
            if not nvcc.is_file():
                continue
            version = cuda_version(nvcc)
            if version is not None and version >= (12, 8):
                env["CUDA_HOME"] = str(root)
                env["CUDACXX"] = str(nvcc)
                env["PATH"] = str(root / "bin") + os.pathsep + env.get("PATH", "")
                return nvcc, root, version

    home = env.get("CUDA_HOME")
    suffix = "nvcc.exe" if os.name == "nt" else "nvcc"
    candidate = Path(home) / "bin" / suffix if home else None
    if candidate is None or not candidate.is_file():
        candidate = shutil.which("nvcc", path=env.get("PATH")) or Path("/usr/local/cuda/bin/nvcc")
        candidate = Path(candidate)
    if not candidate.is_file():
        return None, None, None
    if os.name == "nt" and home and candidate == Path(home) / "bin" / suffix:
        env["PATH"] = str(candidate.parent) + os.pathsep + env.get("PATH", "")
    return candidate.absolute(), Path(home).absolute() if home else candidate.absolute().parent.parent, cuda_version(candidate)


def cuda_version(nvcc):
    try:
        banner = output([nvcc, "--version"], timeout=8).decode(errors="replace")
    except (OSError, subprocess.SubprocessError):
        return None
    match = re.search(r"release\s+(\d+)\.(\d+)", banner)
    return tuple(map(int, match.groups())) if match else None


def visible_gpus(env):
    script = """
import json
import torch

if torch.version.cuda is None or not torch.cuda.is_available():
    raise SystemExit(1)
print(json.dumps([(torch.cuda.get_device_name(i), torch.cuda.get_device_capability(i))
                  for i in range(torch.cuda.device_count())]))
"""
    try:
        raw = output([sys.executable, "-c", script], env=env, timeout=35)
        return json.loads(raw.splitlines()[-1])
    except (OSError, subprocess.SubprocessError, ValueError, IndexError):
        return []


def cuda_setup_policy(setup):
    """Read declared literal defaults without importing or executing setup.py."""
    try:
        source = setup.read_text(encoding="utf-8")
        syntax = ast.parse(source)
    except (OSError, UnicodeError, SyntaxError):
        return None, False
    platform_name = "WINDOWS" if os.name == "nt" else "LINUX"
    name = f"DEFAULT_CUDA_ARCHS_{platform_name}"
    reusable = any(
        isinstance(node, ast.Assign)
        and any(isinstance(target, ast.Name) and target.id == "LOCAL_BUILD_INPUTS_VERSION" for target in node.targets)
        and isinstance(node.value, ast.Constant)
        and type(node.value.value) is int and node.value.value == 1
        for node in syntax.body
    )
    for node in ast.walk(syntax):
        if (isinstance(node, ast.Assign)
                and any(isinstance(target, ast.Name) and target.id == name for target in node.targets)
                and isinstance(node.value, ast.Constant)
                and isinstance(node.value.value, str)):
            return node.value.value, reusable
    return None, False


def auto_targets(devices, upstream):
    # Select a subset of Kitchen's own targets, retaining their code and PTX forms.
    # Family-specific 120f covers 12.0/12.1 and enables instructions absent in 120.
    capabilities = {
        (7, 5): "75", (8, 0): "80", (8, 6): "80", (8, 7): "80",
        (8, 9): "89", (9, 0): "90a", (10, 0): "100f", (10, 3): "100f",
        (12, 0): "120f", (12, 1): "120f",
    }
    names = {capabilities.get(tuple(capability)) for _, capability in devices}
    upstream_names = {target.split("-")[0] for target in upstream}
    if not names or None in names or not names <= upstream_names:
        return None
    return [target for target in upstream if target.split("-")[0] in names]


def nvcc_supports(nvcc, targets, env):
    # NVCC 13.0 lists 120 but omits both 120a and 120f. Validate the actual
    # driver invocation without launching a compiler or requiring a GPU.
    flags = []
    for target in targets:
        name, _, suffix = target.partition("-")
        images = []
        if suffix != "virtual":
            images.append(f"sm_{name}")
        if suffix != "real":
            images.append(f"compute_{name}")
        flags.append(f"--generate-code=arch=compute_{name},code=[{','.join(images)}]")
    try:
        with tempfile.TemporaryDirectory(prefix="patcher-cuda-probe-") as directory:
            source = Path(directory) / "probe.cu"
            source.write_text("__global__ void arch_probe() {}\n")
            output([nvcc, "--dryrun", *flags, "--compile", source,
                    "--output-file", source.with_suffix(".obj" if os.name == "nt" else ".o")],
                   env=env, timeout=12)
    except (OSError, subprocess.SubprocessError):
        return False
    return True


def available_memory():
    if os.name == "nt":
        import ctypes

        status = (ctypes.c_ulonglong * 8)()
        # MEMORYSTATUSEX starts with two DWORDs followed by seven ULONGLONGs.
        status[0] = ctypes.sizeof(status)
        return status[2] if ctypes.windll.kernel32.GlobalMemoryStatusEx(ctypes.byref(status)) else None
    try:
        status = Path("/proc/meminfo").read_text()
        match = re.search(r"^MemAvailable:\s+(\d+) kB", status, re.M)
        return int(match.group(1)) * 1024 if match else None
    except OSError:
        return None


def linux_resource_limits():
    # cgroup v2 is the default on current Linux and WSL. Walk parents because
    # a limited slice can contain an unlimited leaf.
    try:
        membership = next(line[3:] for line in Path("/proc/self/cgroup").read_text().splitlines() if line.startswith("0::"))
        mount = Path("/sys/fs/cgroup")
        current = mount / membership.lstrip("/")
        while current.is_relative_to(mount):
            yield current
            if current == mount:
                break
            current = current.parent
    except (OSError, StopIteration):
        return


def automatic_jobs():
    jobs = len(os.sched_getaffinity(0)) if hasattr(os, "sched_getaffinity") else (os.cpu_count() or 1)
    memory = available_memory()
    for cgroup in linux_resource_limits():
        try:
            quota, period = (cgroup / "cpu.max").read_text().split()
            if quota != "max":
                jobs = min(jobs, max(1, int(quota) // int(period)))
        except (OSError, ValueError, ZeroDivisionError):
            pass
        try:
            limit = (cgroup / "memory.max").read_text().strip()
            if limit != "max":
                free = int(limit) - int((cgroup / "memory.current").read_text())
                memory = free if memory is None else min(memory, free)
        except (OSError, ValueError):
            pass
    if memory is not None:
        gib = 1024 ** 3
        jobs = min(jobs, max(1, (memory - 2 * gib) // (3 * gib)))
    return max(1, jobs)


def checkout_manifest(repo, revision, prefix="", entries=None, submodules=None):
    """List regular tracked files, checking each submodule against its gitlink."""
    if entries is None:
        entries = {}
    if submodules is None:
        submodules = {}
    manifest = output(["git", "ls-tree", "-rz", "--full-tree", revision], repo)
    for record in manifest.split(b"\0"):
        if not record:
            continue
        metadata, raw_path = record.split(b"\t", 1)
        mode, kind, oid = metadata.decode("ascii").split()
        path = raw_path.decode("utf-8")
        components = path.split("/")
        if any(part in ("", ".", "..") or part.casefold() == ".git" or "\\" in part or ":" in part for part in components):
            raise ValueError(f"unsafe Kitchen source path {path!r}")
        relative = prefix + path
        if kind == "commit" and mode == "160000":
            submodule = repo.joinpath(*components)
            node = submodule
            while node != repo:
                if link_or_junction(node) or not node.is_dir():
                    raise ValueError(f"unsafe Kitchen submodule directory {submodule}")
                node = node.parent
            if not (submodule / ".git").exists() or current_head(submodule) != oid:
                raise ValueError(f"Kitchen submodule {relative} does not match the selected source")
            submodules[relative] = oid
            checkout_manifest(submodule, oid, f"{relative}/", entries, submodules)
        elif kind == "blob" and mode in ("100644", "100755"):
            entries[relative] = (repo, mode, oid)
        else:
            raise SnapshotUnsupported(f"source contains Git mode {mode} at {relative}")
    return entries, submodules


def current_head(repo):
    return output(["git", "rev-parse", "HEAD"], repo).decode("ascii").strip()


def source_digest(snapshot):
    entries, submodules = snapshot
    return fingerprint([{path: (mode, oid) for path, (_, mode, oid) in entries.items()}, submodules])


def write_blobs(source, repo, blobs):
    with subprocess.Popen(
        ["git", "cat-file", "--batch"], cwd=repo, stdin=subprocess.PIPE, stdout=subprocess.PIPE
    ) as git:
        try:
            for path, mode, oid in blobs:
                git.stdin.write(oid.encode("ascii") + b"\n")
                git.stdin.flush()
                reported, kind, size = git.stdout.readline().decode("ascii").split()
                if reported != oid or kind != "blob":
                    raise ValueError(f"Kitchen Git object {oid} is not a blob")
                destination = source / path
                destination.parent.mkdir(parents=True, exist_ok=True)
                with destination.open("wb") as stream:
                    remaining = int(size)
                    while remaining:
                        data = git.stdout.read(min(remaining, 1024 * 1024))
                        if not data:
                            raise ValueError(f"truncated Kitchen Git object {oid}")
                        stream.write(data)
                        remaining -= len(data)
                if git.stdout.read(1) != b"\n":
                    raise ValueError(f"invalid Kitchen Git object stream at {oid}")
                if os.name != "nt":
                    destination.chmod(0o755 if mode == "100755" else 0o644)
        finally:
            git.stdin.close()
        if git.wait():
            raise ValueError("could not read Kitchen source files from Git")


def file_stamp(path):
    info = path.lstat()
    if not stat.S_ISREG(info.st_mode) or link_or_junction(path):
        return None
    return [info.st_size, info.st_mtime_ns, info.st_ctime_ns]


def sync_source(workspace, entries):
    source = private_dir(workspace / "source")
    index = workspace / "source.json"
    previous = json.loads(index.read_bytes()) if index.is_file() and not link_or_junction(index) else {}
    if os.name == "nt" and len({path.casefold() for path in entries}) != len(entries):
        raise ValueError("the Kitchen source tree contains paths that collide on Windows")
    extras = False
    for path in sorted(source.rglob("*"), key=lambda item: len(item.parts), reverse=True):
        relative = path.relative_to(source).as_posix()
        if link_or_junction(path):
            raise CacheUnavailable(f"unsafe link in Kitchen build workspace: {relative}")
        if path.is_file() and relative not in entries:
            path.unlink()
        elif path.is_dir() and not any(path.iterdir()):
            path.rmdir()

    updates = {}
    for path, (repo, mode, oid) in entries.items():
        dest = source / path
        stamp = file_stamp(dest) if dest.exists() else None
        old = previous.get(path)
        if old is not None and old == [oid, mode, stamp] and stamp is not None:
            continue
        if old is not None and old[:2] == [oid, mode]:
            # A build or external process altered an input. Abandon its native state.
            extras = True
        if dest.exists():
            dest.unlink()
        updates.setdefault(repo, []).append((path, mode, oid))
    for repo, blobs in updates.items():
        write_blobs(source, repo, blobs)
    current = {
        path: [oid, mode, file_stamp(source / path)] for path, (_, mode, oid) in entries.items()
    }
    atomic_json(index, current)
    last_build = workspace / "native-built"
    if last_build.is_file():
        last_output = last_build.stat().st_mtime_ns
        # A clock reset or a coarse timestamp can make a changed file appear
        # older than its object; Ninja cannot detect a change in that case.
        extras |= any(current[path][2][1] <= last_output for blobs in updates.values()
                      for path, _, _ in blobs)
    return source, extras or previous.keys() != current.keys()


def verify_staged_source(workspace, entries):
    index = json.loads((workspace / "source.json").read_bytes())
    source = workspace / "source"
    for path in entries:
        if file_stamp(source / path) != index[path][2]:
            raise ValueError(f"build backend changed a tracked Kitchen input: {path}")


def project_requirements(source):
    try:
        import tomllib
    except ModuleNotFoundError:
        from pip._vendor import tomli as tomllib
    config_path = source / "pyproject.toml"
    if not config_path.is_file():
        raise SnapshotUnsupported("source revision has no pyproject.toml")
    with config_path.open("rb") as stream:
        config = tomllib.load(stream)
    build = config.get("build-system", {})
    project = config.get("project", {})
    if (build.get("build-backend") != "setuptools.build_meta" or build.get("backend-path")
            or project.get("name") != "comfy-kitchen" or not project.get("version")
            or project.get("dynamic")):
        raise SnapshotUnsupported("revision has a custom build backend or dynamic metadata")
    requirements = build.get("requires")
    if not isinstance(requirements, list) or not requirements or not all(isinstance(item, str) for item in requirements):
        raise SnapshotUnsupported("revision has no supported build dependency declaration")
    return requirements


FAILED_COMMAND = re.compile(rb"FAILED: (?:\[code=(-?\d+)\] )?(\S+)")
# Shell exit statuses for SIGILL, SIGABRT, SIGBUS, SIGFPE, SIGKILL and SIGSEGV.
CRASH_CODES = {132, 134, 135, 136, 137, 139}


class NativeBuildFailed(ValueError):
    def __init__(self, target, code):
        self.crashed = code is not None and (code < 0 or code in CRASH_CODES)
        reason = "the compiler process crashed or was killed" if self.crashed else "compilation failed"
        super().__init__(f"{reason} for {target}" + (f" (exit code {code})" if code is not None else ""))


def build_wheel(args, cwd, env):
    """Run the wheel build and report a failed native command as soon as it appears."""
    failure = None
    with subprocess.Popen([os.fspath(arg) for arg in args], cwd=cwd, env=env, stderr=subprocess.PIPE) as process:
        for line in process.stderr:
            sys.stderr.buffer.write(line)
            sys.stderr.buffer.flush()
            match = FAILED_COMMAND.search(line) if failure is None else None
            if match:
                target = match[2].decode(errors="replace")
                failure = NativeBuildFailed(target, int(match[1]) if match[1] else None)
                log(f"{failure}; waiting for compiler jobs that are already running")
    if process.returncode:
        raise failure or subprocess.CalledProcessError(process.returncode, process.args)


def pip_python(python, args, *, cwd=None, env=None, capture=False):
    return run([python, "-m", "pip", "--disable-pip-version-check", *args], cwd, env=env, capture=capture)


def env_python(directory):
    return directory / ("Scripts/python.exe" if os.name == "nt" else "bin/python")


def isolated_environment(root, source, env):
    """Resolve build dependencies to exact wheels, then install into a dedicated venv."""
    requirements = project_requirements(source)
    if env.get("PIP_BUILD_CONSTRAINT"):
        raise CacheUnavailable("build constraints require pip's standard isolated resolver")
    python_identity = interpreter_identity()
    # Installer configuration belongs to dependency resolution. Installing the
    # already resolved wheels must never inherit an external target or prefix.
    isolated_base = {
        key: value for key, value in env.items()
        if not key.startswith("PIP_") and key not in ("PYTHONPATH", "PYTHONHOME", "PYTHONUSERBASE")
    }
    isolated_base["PIP_CONFIG_FILE"] = os.devnull
    isolated_base["PYTHONNOUSERSITE"] = "1"
    isolated_base["PYTHONDONTWRITEBYTECODE"] = "1"
    with tempfile.TemporaryDirectory(prefix="dependencies-", dir=root) as download:
        download = Path(download)
        for _ in range(3):
            pip_python(sys.executable, ["download", "--quiet", "--only-binary=:all:", "--dest", download, "--", *requirements], env=env)
            wheels = sorted(download.glob("*.whl"))
            dependencies = {wheel.name: file_digest(wheel) for wheel in wheels}
            key = fingerprint([python_identity, dependencies])
            directory = root / f"python-{key}"
            manifest = root / f"python-{key}.json"
            if directory.exists() and (link_or_junction(directory) or not directory.is_dir()):
                raise CacheUnavailable("unsafe isolated Kitchen build environment")
            if directory.is_dir() and (not manifest.is_file() or link_or_junction(manifest)
                                       or fingerprint(fingerprint_paths([directory])) != manifest.read_text()):
                remove_cache_directory(directory)
            if not directory.is_dir():
                try:
                    run([sys.executable, "-m", "venv", directory], env=isolated_base)
                    pip_python(env_python(directory), ["install", "--quiet", "--no-index",
                                                       "--no-deps", "--force-reinstall", *wheels], env=isolated_base)
                    atomic_text(manifest, fingerprint(fingerprint_paths([directory])))
                except BaseException:
                    shutil.rmtree(directory, ignore_errors=True)
                    raise
            if link_or_junction(directory) or not env_python(directory).is_file():
                raise CacheUnavailable("invalid isolated Kitchen build environment")
            isolated = isolated_base.copy()
            isolated["VIRTUAL_ENV"] = str(directory)
            isolated["PYTHONNOUSERSITE"] = "1"
            isolated["PATH"] = str(env_python(directory).parent) + os.pathsep + isolated.get("PATH", "")
            # setuptools can request further requirements from its PEP 517 hook.
            # Resolve newly declared requirements before any cache lookup.
            hook = """
import json
from setuptools import build_meta
print(json.dumps(build_meta.get_requires_for_build_wheel()))
"""
            data = output([env_python(directory), "-c", hook], source, env=isolated)
            extra = json.loads(data.splitlines()[-1])
            combined = list(dict.fromkeys([*requirements, *extra]))
            if combined == requirements:
                log("isolated build dependencies: " + ", ".join(dependencies))
                return env_python(directory), isolated, fingerprint([key, manifest.read_text()])
            requirements = combined
            for wheel in wheels:
                wheel.unlink()
    raise CacheUnavailable("PEP 517 build requirements did not converge")


def interpreter_identity():
    header = Path(sysconfig.get_path("include"))
    return [
        str(Path(sys.executable).absolute()), file_digest(Path(sys.executable)),
        sys.version, sysconfig.get_platform(), sysconfig.get_config_var("SOABI"),
        sysconfig.get_config_var("EXT_SUFFIX"), header.as_posix(),
    ]


def fingerprint_paths(paths):
    """Track installed tools and headers including replacements at the same path."""
    entries = {}
    visited = set()
    remaining = list(map(Path, paths))
    while remaining:
        child = remaining.pop()
        try:
            node = child.lstat()
        except FileNotFoundError:
            continue
        is_link = stat.S_ISLNK(node.st_mode) or bool(
            getattr(node, "st_file_attributes", 0) & getattr(stat, "FILE_ATTRIBUTE_REPARSE_POINT", 0)
        )
        if is_link:
            resolved = child.resolve()
            entries[str(child)] = ["link", str(resolved), node.st_ctime_ns]
            remaining.append(resolved)
        elif stat.S_ISREG(node.st_mode):
            entries[str(child)] = [node.st_dev, node.st_ino, node.st_size, node.st_mtime_ns, node.st_ctime_ns]
        elif stat.S_ISDIR(node.st_mode):
            resolved = child.resolve()
            if resolved not in visited:
                if resolved == Path(resolved.anchor):
                    raise CacheUnavailable(f"toolchain discovery reached the filesystem root at {child}")
                visited.add(resolved)
                remaining.extend(resolved.iterdir())
        if len(entries) > 400_000:
            raise CacheUnavailable("toolchain paths exceed the reusable build inventory limit")
    return entries


def toolchain_inputs(env, nvcc, cuda_root, dep_key, entries, targets):
    # Unknown compiler wrappers/SDK searches and HIP can still build from a
    # fresh snapshot with their normal upstream behavior.
    if (nvcc is None or cuda_root is None or env.get("CMAKE_GENERATOR") != "Ninja"
            or any(env.get(name) for name in (
                "ROCM_HOME", "ROCM_PATH", "HIP_PATH", "COMFY_KITCHEN_BUILD_HIP",
                "CC", "CXX", "CUDAHOSTCXX", "CMAKE_TOOLCHAIN_FILE", "CMAKE_PREFIX_PATH",
                "CFLAGS", "CXXFLAGS", "LDFLAGS", "CUDAFLAGS", "GCC_EXEC_PREFIX", "COMPILER_PATH",
                "CPATH", "CPLUS_INCLUDE_PATH", "C_INCLUDE_PATH", "LIBRARY_PATH",
                "LD_LIBRARY_PATH", "LD_PRELOAD", "NVCC_PREPEND_FLAGS", "NVCC_APPEND_FLAGS",
                "COMFY_CUDA_COMPILER_LAUNCHER", "COMFY_CXX_COMPILER_LAUNCHER",
            ))
            or any(shutil.which(name, path=env.get("PATH")) for name in ("amdclang++", "hipcc", "rocm-sdk"))
            or Path("/opt/rocm").exists()):
        return None
    if cuda_root.resolve() in (Path("/"), Path("/usr"), Path("/usr/local")):
        return None
    identified = host_toolchain(env)
    if identified is None:
        return None
    host, host_paths = identified
    keep = {
        key: value for key, value in env.items()
        if INHERITED_FLAGS.match(key) and key not in {
            *VISIBILITY, "CMAKE_BUILD_PARALLEL_LEVEL", NATIVE_DIRECTORY_VARIABLE,
            "COMFY_CUDA_COMPILER_LAUNCHER", "COMFY_CXX_COMPILER_LAUNCHER",
        }
    }
    config = {
        path: oid for path, (_, _, oid) in entries.items()
        if Path(path).name in ("setup.py", "pyproject.toml", "MANIFEST.in", "setup.cfg", "CMakeLists.txt")
        or path.endswith(".cmake")
    }
    paths = [cuda_root, *host_paths, Path(sysconfig.get_path("include")),
             Path(sysconfig.get_path("platinclude")), Path(sys.base_prefix) / "libs"]
    try:
        files = fingerprint_paths(paths)
        return fingerprint([
            SCHEMA, platform.machine(), interpreter_identity(), dep_key, targets, keep, config,
            str(nvcc), file_digest(nvcc), [(path, file_digest(Path(path))) for path in host], files,
        ])
    except (OSError, CacheUnavailable) as error:
        log(f"persistent native and wheel reuse unavailable: {error}")
        return None


def host_toolchain(env):
    path = env.get("PATH")
    if sys.platform.startswith("linux"):
        tools = [shutil.which(name, path=path) for name in ("gcc", "g++", "cc", "c++", "ld", "as")]
        if not all(tools) or not all(Path(tool).resolve().is_relative_to(Path("/usr")) for tool in tools):
            return None
        multiarch = sysconfig.get_config_var("MULTIARCH") or f"{platform.machine()}-linux-gnu"
        return tools, [Path("/usr/include"), Path("/usr/local/include"), Path("/usr/lib/gcc"),
                       Path("/usr/lib") / multiarch, Path("/etc/ld.so.cache")]
    if os.name == "nt":
        # A Visual Studio Developer environment identifies the actual MSVC
        # toolset and SDK. Visual Studio generator auto-discovery is handled by
        # the ordinary fresh build path.
        tools = [shutil.which(name, path=path) for name in ("cl.exe", "link.exe", "rc.exe", "mt.exe")]
        msvc = env.get("VCTOOLSINSTALLDIR")
        sdk = env.get("WINDOWSSDKDIR")
        include = env.get("INCLUDE")
        libraries = env.get("LIB")
        if not all(tools) or not (msvc and sdk and include and libraries):
            return None
        roots = [Path(msvc).resolve(), Path(sdk).resolve()]
        if not all(any(Path(tool).resolve().is_relative_to(root) for root in roots) for tool in tools):
            return None
        search = [Path(directory) for value in (include, libraries, env.get("LIBPATH", ""))
                  for directory in value.split(os.pathsep) if directory]
        if any(not directory.is_absolute() for directory in search):
            return None
        return tools, [*search, *(Path(tool).parent for tool in tools)]
    return None


def cmake_accepts_family(cmake, env):
    try:
        text = output([cmake, "--version"], env=env, timeout=8).decode()
        match = re.search(r"cmake version (\d+)\.(\d+)", text)
        return match is not None and tuple(map(int, match.groups())) >= (4, 1)
    except (OSError, UnicodeError, subprocess.SubprocessError):
        return False


def configure_architectures(env, mode, custom, setup, nvcc, cuda_root, version):
    defaults, has_native_control = cuda_setup_policy(setup)
    log(f"CUDA toolkit: {cuda_root or 'unresolved'} ({'.'.join(map(str, version)) if version else 'unknown version'})")
    devices = visible_gpus(env) if nvcc else []
    log("visible CUDA GPUs: " + (", ".join(f"{name} ({cap[0]}.{cap[1]})" for name, cap in devices) or "none detected"))
    if mode == "upstream":
        env.pop("COMFY_CUDA_ARCHS", None)
    if mode == "custom":
        if defaults is None or nvcc is None:
            raise ValueError("this source revision and toolkit could not be verified for custom CUDA architectures")
        requested = parse_architectures(custom)
    elif mode == "auto" and env.get("COMFY_CUDA_ARCHS"):
        requested = parse_architectures(env["COMFY_CUDA_ARCHS"])
    elif mode == "auto" and defaults:
        requested = auto_targets(devices, parse_architectures(defaults))
    else:
        requested = None
    explicit = mode == "custom" or bool(env.get("COMFY_CUDA_ARCHS"))
    cmake = shutil.which("cmake", path=env.get("PATH"))
    if requested:
        supported = nvcc is not None and nvcc_supports(nvcc, requested, env)
        if any("f" in item for item in requested):
            supported = supported and cmake is not None and cmake_accepts_family(cmake, env)
        if supported:
            env["COMFY_CUDA_ARCHS"] = ";".join(requested)
        elif explicit:
            raise ValueError(f"selected NVCC and CMake do not support CUDA targets {';'.join(requested)}")
        else:
            log("the selected CUDA/CMake toolchain could not validate the automatic targets; using upstream defaults")
    effective = env.get("COMFY_CUDA_ARCHS") or defaults
    log(f"effective CUDA targets: {effective or 'selected by the source revision'}")
    return effective, has_native_control


def ccache_environment(root, env, settings, source, signature):
    launcher = find_ccache(root, env)
    if not settings.get("compilerCache", True):
        log("compiler cache disabled")
        return None
    if launcher is None:
        log("compiler cache unavailable; install ccache 4.13.6 or newer in the managed execution environment")
        return None
    try:
        version = ccache_version(launcher)
        if not version or version < (4, 13, 6):
            log("compiler cache unavailable; ccache 4.13.6 or newer is required for this CUDA build")
            return None
        directory = private_dir(root / "ccache")
        config_file = directory / "managed.conf"
        if config_file.exists() and (link_or_junction(config_file) or not config_file.is_file()):
            raise CacheUnavailable("unsafe ccache configuration path")
        config_file.touch()
        # Do not inherit sloppiness, a remote cache, or user ccache config.
        controls = {
            "CCACHE_CONFIGPATH": str(config_file), "CCACHE_DIR": str(directory),
            "CCACHE_BASEDIR": str(source), "CCACHE_COMPILERCHECK": "content",
            "CCACHE_MAXSIZE": f"{settings.get('compilerCacheGiB', 32)}Gi",
            "CCACHE_NAMESPACE": signature,
            "CCACHE_SLOPPINESS": "",
        }
        candidate = {name: value for name, value in env.items() if not name.startswith("CCACHE_")}
        candidate.update(controls)
        output([launcher, "--show-stats"], env=candidate, timeout=10)
        env.clear()
        env.update(candidate)
        # CMake interprets backslashes in several generated paths and treats
        # semicolons as list separators. The executable itself is a single argv.
        env["COMFY_CUDA_COMPILER_LAUNCHER"] = Path(launcher).as_posix()
        env["COMFY_CXX_COMPILER_LAUNCHER"] = Path(launcher).as_posix()
        log(f"ccache {'.'.join(map(str, version))} at {directory}, limit {settings.get('compilerCacheGiB', 32)} GiB")
        return launcher
    except (OSError, CacheUnavailable, subprocess.SubprocessError, ValueError) as error:
        log(f"compiler cache unavailable: {error}")
        return None


def managed_ccache(root):
    return root / "tools" / ("ccache.exe" if os.name == "nt" else "ccache")


def find_ccache(root, env):
    managed = managed_ccache(root)
    if managed.is_file() and not link_or_junction(managed.parent) and not link_or_junction(managed):
        return managed
    return shutil.which("ccache", path=env.get("PATH"))


def ccache_version(launcher):
    if launcher is None:
        return None
    try:
        banner = output([launcher, "--version"], timeout=8).decode()
    except (OSError, UnicodeError, subprocess.SubprocessError):
        return None
    match = re.search(r"ccache version (\d+)\.(\d+)\.(\d+)", banner)
    return tuple(map(int, match.groups())) if match else None


def install_ccache(root):
    from urllib.request import urlopen
    import tarfile

    machine = platform.machine().lower()
    machine = {"amd64": "x86_64", "arm64": "aarch64"}.get(machine, machine)
    release = CCACHE_RELEASES.get((sys.platform, machine))
    if release is None:
        raise ValueError("the managed ccache installer does not support this platform")
    suffix, expected_sha = release
    name = f"ccache-{CCACHE_VERSION}-{suffix}"
    url = f"https://github.com/ccache/ccache/releases/download/v{CCACHE_VERSION}/{name}"
    tools = private_dir(root / "tools")
    destination = managed_ccache(root)
    with tempfile.TemporaryDirectory(prefix="ccache-", dir=tools) as temporary:
        temporary = Path(temporary)
        archive = temporary / name
        with urlopen(url, timeout=30) as response:
            data = response.read(32 * 1024 ** 2 + 1)
        if len(data) > 32 * 1024 ** 2 or hashlib.sha256(data).hexdigest() != expected_sha:
            raise ValueError("ccache release archive SHA-256 verification failed")
        archive.write_bytes(data)
        executable = temporary / destination.name
        if suffix.endswith(".zip"):
            with zipfile.ZipFile(archive) as zipped:
                member, = [item for item in zipped.namelist() if item.rsplit("/", 1)[-1] == destination.name]
                executable.write_bytes(zipped.read(member))
        else:
            with tarfile.open(archive, "r:xz") as tar:
                member, = [item for item in tar.getmembers() if item.name.rsplit("/", 1)[-1] == destination.name and item.isfile()]
                with tar.extractfile(member) as binary, executable.open("wb") as target:
                    shutil.copyfileobj(binary, target)
            executable.chmod(0o700)
        if ccache_version(executable) != tuple(map(int, CCACHE_VERSION.split("."))):
            raise ValueError("the verified ccache binary could not run in this installation")
        executable.replace(destination)


def validate_wheel(path):
    from pip._vendor.packaging.tags import sys_tags
    from pip._vendor.packaging.utils import parse_wheel_filename

    if link_or_junction(path) or not path.is_file():
        raise ValueError("wheel is not a regular file")
    name, _, _, tags = parse_wheel_filename(path.name)
    if name != "comfy-kitchen" or tags.isdisjoint(sys_tags()):
        raise ValueError(f"incompatible Kitchen wheel {path.name}")
    with zipfile.ZipFile(path) as wheel:
        names = wheel.namelist()
        if len(set(names)) != len(names) or any(
            name.startswith("/") or "\\" in name or ".." in name.split("/")
            for name in names
        ):
            raise ValueError(f"invalid paths in Kitchen wheel {path.name}")
        records = [name for name in names if name.endswith(".dist-info/RECORD")]
        if len(records) != 1:
            raise ValueError(f"missing or ambiguous RECORD in Kitchen wheel {path.name}")
        prefix = records[0].removesuffix("RECORD")
        if not {prefix + "WHEEL", prefix + "METADATA", "comfy_kitchen/__init__.py"}.issubset(names):
            raise ValueError(f"missing distribution metadata in Kitchen wheel {path.name}")
        broken = wheel.testzip()
        if broken:
            raise ValueError(f"invalid wheel archive member {broken}")
    return file_digest(path)


def cached_wheel(cache, key):
    directory = cache / key
    try:
        if not directory.is_dir() or link_or_junction(directory):
            return None
        manifest = directory / "artifact.json"
        if link_or_junction(manifest):
            return None
        data = json.loads(manifest.read_bytes())
        name = data["file"]
        if Path(name).name != name or "\\" in name:
            return None
        wheel = directory / name
        if validate_wheel(wheel) != data["sha256"]:
            return None
        os.utime(manifest)
        return wheel
    except (OSError, ValueError, KeyError, TypeError, zipfile.BadZipFile):
        return None


def remove_cache_directory(path):
    if path.is_dir() and not link_or_junction(path):
        shutil.rmtree(path)


def trim_wheels(cache, limit, keep):
    entries = []
    for directory in cache.iterdir():
        if not re.fullmatch(r"[a-f0-9]{64}", directory.name) or link_or_junction(directory) or not directory.is_dir():
            continue
        manifest = directory / "artifact.json"
        if not manifest.is_file() or link_or_junction(manifest):
            remove_cache_directory(directory)
            continue
        size = sum(path.stat().st_size for path in directory.iterdir() if path.is_file() and not link_or_junction(path))
        entries.append((manifest.stat().st_mtime_ns, size, directory))
    total = sum(size for _, size, _ in entries)
    for _, size, directory in sorted(entries):
        if total <= limit:
            break
        if directory != keep:
            remove_cache_directory(directory)
            total -= size
    log(f"completed wheel cache: {total / 1024 ** 2:.1f} MiB in use")


def publish_wheel(cache, key, wheel, settings):
    limit = settings.get("wheelCacheGiB", 8) * 1024 ** 3
    if wheel.stat().st_size > limit:
        log("built wheel exceeds the completed-wheel cache limit")
        return
    directory = cache / key
    with tempfile.TemporaryDirectory(prefix="publish-", dir=cache) as pending_path:
        pending = Path(pending_path) / "entry"
        pending.mkdir()
        shutil.copyfile(wheel, pending / wheel.name)
        digest = validate_wheel(pending / wheel.name)
        atomic_json(pending / "artifact.json", {"file": wheel.name, "sha256": digest})
        if directory.exists():
            remove_cache_directory(directory)
        pending.rename(directory)
    trim_wheels(cache, limit, directory)


def existing_workspace(root):
    pointer = root / "workspace.json"
    if pointer.is_file() and not link_or_junction(pointer):
        try:
            name = json.loads(pointer.read_bytes())
        except (OSError, ValueError):
            name = None
        if isinstance(name, str) and re.fullmatch(r"workspace-[a-f0-9]{32}", name):
            workspace = root / name
            if workspace.is_dir() and not link_or_junction(workspace):
                if not (workspace / "in-progress").exists():
                    return workspace
                # A child of an interrupted build can still hold this workspace.
                # A different path ensures it cannot write to the next build's state.
                log("previous build was interrupted; starting with a fresh native workspace")
    workspace = private_dir(root / f"workspace-{uuid.uuid4().hex}")
    atomic_json(pointer, workspace.name)
    return workspace


def copy_wheel(source, dist):
    destination = dist / source.name
    pending = dist / f"wheel-{uuid.uuid4().hex}.tmp"
    try:
        shutil.copyfile(source, pending)
        pending.replace(destination)
    finally:
        pending.unlink(missing_ok=True)


def capture_source(repo, revision, snapshot):
    if current_head(repo) != revision or checkout_manifest(repo, revision) != snapshot:
        raise ValueError("Kitchen source revision or submodules changed during the build")


def clone_source(repo, revision, destination):
    # Keep Git metadata for projects whose version/backend depends on it.
    # All modules come from their existing local repositories at pinned SHAs.
    run(["git", "clone", "--quiet", "--shared", "--no-checkout", "--", repo, destination])
    run(["git", "-c", "advice.detachedHead=false", "checkout", "--quiet", "--detach", revision], destination)
    for record in output(["git", "ls-tree", "-rz", "--full-tree", revision], repo).split(b"\0"):
        if record.startswith(b"160000 commit "):
            metadata, relative = record.split(b"\t", 1)
            path = relative.decode("utf-8")
            child = repo / path
            child_revision = metadata.split()[-1].decode("ascii")
            if not (child / ".git").exists() or current_head(child) != child_revision:
                raise ValueError(f"Kitchen submodule {path} moved before the build")
            clone_source(child, child_revision, destination / path)


def build_with_git_metadata(repo, revision, dist, settings, env):
    if settings.get("architectureMode") == "custom":
        raise ValueError("custom CUDA targets require a supported Kitchen build declaration")
    with tempfile.TemporaryDirectory(prefix="patcher-kitchen-") as directory:
        source = Path(directory) / "source"
        clone_source(repo, revision, source)
        select_managed_cuda(env)
        env.pop(NATIVE_DIRECTORY_VARIABLE, None)
        if settings.get("architectureMode") == "upstream":
            env.pop("COMFY_CUDA_ARCHS", None)
        if settings.get("cleanRebuild"):
            env.pop("COMFY_CUDA_COMPILER_LAUNCHER", None)
            env.pop("COMFY_CXX_COMPILER_LAUNCHER", None)
        pip_python(sys.executable, ["--verbose", "wheel", "--no-deps", "--no-cache-dir",
                                   "--wheel-dir", dist, "."], cwd=source, env=env)
        if current_head(repo) != revision:
            raise ValueError("Kitchen source revision changed during wheel preparation")
        wheels = list(dist.glob("*.whl"))
        if len(wheels) != 1:
            raise ValueError(f"expected exactly one Kitchen wheel, found {len(wheels)}")
        validate_wheel(wheels[0])


def build_from_snapshot(repo, revision, snapshot, dist, root, workspace, settings, env, installed_key):
    entries, _ = snapshot
    source, structure_changed = sync_source(workspace, entries)
    project_requirements(source)
    nvcc, cuda_root, version = select_managed_cuda(env)
    python = sys.executable
    dep_key = None
    if root is not None:
        try:
            python, env, dep_key = isolated_environment(root, source, env)
        except (OSError, ValueError, CacheUnavailable, subprocess.SubprocessError) as error:
            log(f"managed build dependency resolution unavailable; using ordinary PEP 517 isolation ({type(error).__name__})")
    verify_staged_source(workspace, entries)
    if shutil.which("ninja", path=env.get("PATH")) and not env.get("CMAKE_GENERATOR"):
        # Native Windows can use Ninja only when the MSVC toolchain is already set.
        if os.name != "nt" or shutil.which("cl", path=env.get("PATH")):
            env["CMAKE_GENERATOR"] = "Ninja"
    targets, native_control = configure_architectures(
        env, settings.get("architectureMode", "auto"), settings.get("customArchitectures", ""),
        source / "setup.py", nvcc, cuda_root, version,
    )
    env.pop(NATIVE_DIRECTORY_VARIABLE, None)
    env["PYTHONDONTWRITEBYTECODE"] = "1"
    if native_control:
        env["CMAKE_BUILD_PARALLEL_LEVEL"] = str(settings.get("maxJobs") or automatic_jobs())
        log(f"native job limit: {env['CMAKE_BUILD_PARALLEL_LEVEL']}")
    else:
        log("native job limit controlled by this Kitchen revision")

    signature = toolchain_inputs(env, nvcc, cuda_root, dep_key, entries, targets) if dep_key else None
    signature_env = env.copy()
    key = fingerprint([SCHEMA, signature, source_digest(snapshot)]) if signature and native_control else None
    force = settings.get("cleanRebuild", False)
    if force:
        env.pop("COMFY_CUDA_COMPILER_LAUNCHER", None)
        env.pop("COMFY_CXX_COMPILER_LAUNCHER", None)
    if key and key == installed_key and not force:
        capture_source(repo, revision, snapshot)
        (dist / "identity").write_text(key)
        log("the verified installed wheel already matches these build inputs")
        return
    wheels = None
    if root is not None and key and settings.get("wheelCache", True):
        try:
            wheels = private_dir(root / "wheels")
            hit = cached_wheel(wheels, key) if not force else None
            if hit is not None:
                capture_source(repo, revision, snapshot)
                copy_wheel(hit, dist)
                (dist / "identity").write_text(key)
                log(f"completed wheel cache hit: {hit.name}")
                return
        except (OSError, CacheUnavailable) as error:
            log(f"completed wheel cache unavailable: {error}")
            wheels = None
    log("completed wheel cache miss" if wheels else "completed wheel reuse unavailable")

    if native_control and signature and settings.get("incremental", True):
        native = workspace / "native"
        stamp = workspace / "native.json"
        old = stamp.read_text() if stamp.is_file() else None
        if force or structure_changed or old != signature:
            reason = "clean build requested" if force else ("source files added or removed" if structure_changed and old else "toolchain or build inputs changed")
            remove_cache_directory(native)
            log(f"native CMake workspace regenerated: {reason}")
        else:
            log("reusing native CMake workspace")
        env[NATIVE_DIRECTORY_VARIABLE] = str(private_dir(native))
        atomic_text(stamp, signature)
    else:
        log("using fresh native build state")

    compiler_cache = None
    before_stats = {}
    if root is not None and env.get("CMAKE_GENERATOR") in ("Ninja", "Unix Makefiles", "Ninja Multi-Config"):
        if signature and not force and not any(env.get(name) for name in ("COMFY_CUDA_COMPILER_LAUNCHER", "COMFY_CXX_COMPILER_LAUNCHER")):
            compiler_cache = ccache_environment(root, env, settings, source, signature)
            if compiler_cache:
                before_stats = cache_counters(compiler_cache, env)
        elif settings.get("compilerCache", True):
            log("Patcher compiler cache unavailable for this toolchain or build mode")

    args = ["--verbose", "wheel", "--no-deps", "--no-cache-dir", "--wheel-dir", dist]
    if dep_key:
        # The PEP 517 environment is already isolated and fully resolved above.
        args.append("--no-build-isolation")
    command = [python, "-m", "pip", "--disable-pip-version-check", *args, "."]
    try:
        build_wheel(command, source, env)
    except NativeBuildFailed as error:
        if not error.crashed:
            raise
        if native_control:
            env["CMAKE_BUILD_PARALLEL_LEVEL"] = str(max(1, int(env["CMAKE_BUILD_PARALLEL_LEVEL"]) // 2))
            log(f"retrying the build once with {env['CMAKE_BUILD_PARALLEL_LEVEL']} native jobs")
        else:
            log("retrying the build once")
        remove_cache_directory(source / "build")
        if NATIVE_DIRECTORY_VARIABLE in env:
            remove_cache_directory(workspace / "native")
            private_dir(workspace / "native")
        build_wheel(command, source, env)
    if compiler_cache:
        after_stats = cache_counters(compiler_cache, env)
        if before_stats and after_stats:
            keys = ("direct_cache_hit", "preprocessed_cache_hit", "cache_miss")
            direct, preprocessed, misses = [max(0, after_stats.get(key, 0) - before_stats.get(key, 0)) for key in keys]
            log(f"compiler calls this build: {direct} direct hits, {preprocessed} preprocessed hits, {misses} misses")
        try:
            for line in output([compiler_cache, "--show-stats"], env=env, timeout=10).decode().splitlines():
                log(f"ccache    {line}")
        except (OSError, subprocess.SubprocessError):
            log("ccache statistics unavailable after build")
    found = list(dist.glob("*.whl"))
    if len(found) != 1:
        raise ValueError(f"expected exactly one Kitchen wheel, found {len(found)}")
    capture_source(repo, revision, snapshot)
    verify_staged_source(workspace, entries)
    if signature and toolchain_inputs(signature_env, nvcc, cuda_root, dep_key, entries, targets) != signature:
        raise ValueError("the Kitchen compiler, toolkit or SDK changed during the build")
    if NATIVE_DIRECTORY_VARIABLE in env:
        (workspace / "native-built").touch()
    validate_wheel(found[0])
    if key:
        (dist / "identity").write_text(key)
    if wheels is not None:
        try:
            publish_wheel(wheels, key, found[0], settings)
        except (OSError, ValueError, CacheUnavailable, zipfile.BadZipFile) as error:
            log(f"could not retain completed wheel: {error}")


def recover_checkpoint_wheel(root, repo, revision, snapshot, dist, recovery):
    match = re.fullmatch(r"([0-9a-f]{64}):([0-9a-f]{64})", recovery)
    wheels = root / "wheels"
    if not match or not wheels.is_dir() or link_or_junction(wheels):
        return False
    key, expected = match.groups()
    try:
        wheel = cached_wheel(wheels, key)
        if wheel is None or file_digest(wheel) != expected:
            return False
        capture_source(repo, revision, snapshot)
        copy_wheel(wheel, dist)
    except OSError as error:
        log(f"checkpoint wheel unavailable: {error}")
        return False
    (dist / "identity").write_text(key)
    log(f"recovered checkpoint wheel {wheel.name}")
    return True


def build(repo, revision, dist, installation, settings, visibility, installed_key, recovery=""):
    env = os.environ.copy()
    env.update({key: value for key, value in visibility.items() if key in VISIBILITY})
    env.setdefault("SOURCE_DATE_EPOCH", "315532800")
    try:
        snapshot = checkout_manifest(repo, revision)
        if current_head(repo) != revision:
            raise ValueError("Kitchen source revision changed before the build")
        with contextlib.ExitStack() as stack:
            try:
                root = cache_root(installation, repo)
                stack.enter_context(cache_lock(root))
                if recovery and recover_checkpoint_wheel(root, repo, revision, snapshot, dist, recovery):
                    return
                workspace = existing_workspace(root)
            except (OSError, CacheUnavailable) as error:
                log(f"persistent workspace unavailable; using a fresh workspace ({error})")
            else:
                active = workspace / "in-progress"
                active.touch(exist_ok=False)
                started = time.monotonic()
                before_times = os.times()
                try:
                    build_from_snapshot(repo, revision, snapshot, dist, root, workspace, settings, env, installed_key)
                    active.unlink()
                except SnapshotUnsupported:
                    active.unlink(missing_ok=True)
                    raise
                except CacheUnavailable as error:
                    if any(dist.glob("*.whl")) or (dist / "identity").exists():
                        raise
                    log(f"persistent workspace unavailable; using a fresh workspace ({error})")
                except (OSError, ValueError, subprocess.SubprocessError, zipfile.BadZipFile):
                    # The foreground subprocess has exited. Preserve the staged
                    # sources and ccache, but discard potentially partial objects.
                    remove_cache_directory(workspace / "native")
                    active.unlink(missing_ok=True)
                    raise
                else:
                    return
                finally:
                    log(f"wheel preparation took {time.monotonic() - started:.1f}s")
                    if sys.platform.startswith("linux"):
                        import resource

                        after_times = os.times()
                        cpu_seconds = ((after_times.children_user - before_times.children_user)
                                       + (after_times.children_system - before_times.children_system))
                        peak_mib = resource.getrusage(resource.RUSAGE_CHILDREN).ru_maxrss / 1024
                        log(f"build subprocesses used {cpu_seconds:.1f}s CPU and peaked at {peak_mib:.1f} MiB per process")
                    try:
                        atomic_json(root / "last-build.json", REPORT[-40:])
                    except OSError:
                        pass
        with tempfile.TemporaryDirectory(prefix="patcher-kitchen-") as directory:
            build_from_snapshot(repo, revision, snapshot, dist, None, Path(directory), settings, env, "")
    except SnapshotUnsupported as error:
        log(f"using a fresh Git workspace with standard PEP 517 isolation ({error})")
        build_with_git_metadata(repo, revision, dist, settings, env)


def manage_cache(repo, installation, action):
    root = cache_root(installation, repo)
    if action not in ("status", "clear-wheels", "clear-compiler", "install-compiler"):
        raise ValueError(f"unknown Kitchen cache action {action!r}")
    buckets = {"clear-wheels": "wheels", "clear-compiler": "ccache"}
    with cache_lock(root):
        if action == "install-compiler":
            install_ccache(root)
        if action in buckets:
            remove_cache_directory(root / buckets[action])
        sizes = {}
        for name in buckets.values():
            path = root / name
            sizes[name] = (
                sum(item.stat().st_size for item in path.rglob("*")
                    if item.is_file() and not link_or_junction(item))
                if path.is_dir() and not link_or_junction(path) else 0
            )
        report = root / "last-build.json"
        last = json.loads(report.read_bytes()) if report.is_file() and not link_or_junction(report) else None
        launcher = find_ccache(root, os.environ)
        version = ccache_version(launcher)
        return {
            "location": str(root), "compilerBytes": sizes["ccache"], "wheelBytes": sizes["wheels"],
            "lastBuild": last, "compilerVersion": ".".join(map(str, version)) if version else None,
        }


def cache_counters(launcher, env):
    try:
        table = output([launcher, "--print-stats"], env=env, timeout=10).decode()
        return {key: int(count) for key, count in (line.split() for line in table.splitlines())}
    except (OSError, ValueError, UnicodeError, subprocess.SubprocessError):
        return {}


def main():
    _, mode, *args = sys.argv
    repo = Path.cwd().resolve()
    if mode == "wheel":
        dist, revision, installation, settings, visibility, installed_key, recovery = args
        build(repo, revision, Path(dist).resolve(), installation, json.loads(settings), json.loads(visibility), installed_key, recovery)
    elif mode == "cache":
        print(json.dumps(manage_cache(repo, *args)))
    else:
        raise ValueError(f"unknown Kitchen build mode {mode!r}")


if __name__ == "__main__":
    try:
        main()
    except (OSError, CacheUnavailable, ValueError, subprocess.SubprocessError, zipfile.BadZipFile) as error:
        sys.exit(f"Kitchen build failed: {error}")
