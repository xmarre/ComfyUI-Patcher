"""Synchronize Python dependencies without replacing managed runtime packages.

Invoked with the selected installation Python via `python -c`. All temporary
requirement copies live beside their originals so relative pip paths continue
to resolve as in the source manifests. No repository manifest is modified.
An empty Kitchen version selects ordinary requirements installation, with the
same targeted handling of the SAM2 source dependency.
"""
import contextlib
from importlib import metadata
import json
import os
from pathlib import Path
import re
import runpy
import shlex
import subprocess
import sys
import tempfile


def is_kitchen_spec(line):
    value = line.strip()
    if not value or value.startswith("#"):
        return False
    match = re.match(r"^([A-Za-z0-9][A-Za-z0-9._-]*)(?=$|[\s<>=!~;@\[])", value)
    if match and re.sub(r"[-_.]+", "-", match.group(1)).lower() == "comfy-kitchen":
        return True
    if value.startswith(("-e ", "--editable ", "--editable=")):
        return bool(re.search(r"(?:#egg=|/|\\)comfy[-_.]+kitchen(?:[/?#&\s]|$)", value, re.I))
    return False


def _include(line):
    value = line.strip()
    for prefix in ("--requirement=", "--constraint=", "-r", "-c"):
        if value.startswith(prefix):
            kind = "-r" if prefix.startswith(("-r", "--requirement")) else "-c"
            part = value[len(prefix):].strip()
            if not part:
                raise ValueError("empty pip requirements/constraints include")
            return kind, part
    for prefix, kind in (("--requirement", "-r"), ("--constraint", "-c")):
        if value.startswith(prefix + " "):
            return kind, value[len(prefix):].strip()
    return None


def _include_path(value):
    parts = shlex.split(value, comments=True)
    if len(parts) != 1:
        raise ValueError("unsupported pip include path: " + value)
    path = os.path.expandvars(parts[0])
    if "$" in path:
        raise ValueError("unresolved variable in pip include: " + value)
    return path


def rewrite_requirements(source, stack, rewritten=None, visiting=None):
    if rewritten is None:
        rewritten = {}
    if visiting is None:
        visiting = set()
    source = Path(source).resolve(strict=True)
    if source in visiting:
        raise ValueError("cyclic pip requirements include: " + str(source))
    if source in rewritten:
        return rewritten[source]
    visiting.add(source)
    try:
        # Use an adjacent copy, preserving relative -e, -f, wheel, and include paths.
        fd, temp_name = tempfile.mkstemp(prefix=".patcher-kitchen-", suffix=".txt", dir=source.parent)
        os.close(fd)
        target = Path(temp_name)
        stack.callback(target.unlink, missing_ok=True)
        rewritten[source] = target
        lines = source.read_text(encoding="utf-8-sig").splitlines(keepends=True)
        result = []
        index = 0
        while index < len(lines):
            group = [lines[index]]
            index += 1
            while group[-1].rstrip("\r\n").rstrip().endswith("\\"):
                if index == len(lines):
                    raise ValueError("unterminated pip requirements continuation in " + str(source))
                group.append(lines[index])
                index += 1
            first = group[0].strip()
            if is_kitchen_spec(first):
                continue
            include = _include(first) if not first.startswith("#") else None
            if include:
                if len(group) != 1:
                    raise ValueError("multiline pip include is unsupported: " + first)
                kind, ref = include
                child = Path(_include_path(ref))
                if not child.is_absolute():
                    child = source.parent / child
                child_copy = rewrite_requirements(child, stack, rewritten, visiting)
                result.append(kind + " " + shlex.quote(str(child_copy)) + "\n")
            else:
                # Reject unsupported direct Kitchen declarations rather than clobber it.
                if first.startswith(("git+", "hg+", "svn+", "bzr+", "http://", "https://", "-e ", "--editable ")):
                    if "comfy-kitchen" in first.lower().replace("_", "-"):
                        raise ValueError("unrecognized Comfy Kitchen dependency declaration: " + first)
                result.extend(group)
        target.write_text("".join(result), encoding="utf-8")
        return target
    finally:
        visiting.remove(source)


def prepare_install_args(args, version, stack):
    if not re.fullmatch(r"[A-Za-z0-9][A-Za-z0-9.+!_-]*", version):
        raise ValueError("invalid installed Comfy Kitchen distribution version")
    if not args or args[0] != "install":
        raise ValueError("Kitchen protection requires a pip install step")
    cleaned = ["install"]
    i = 1
    while i < len(args):
        arg = args[i]
        if arg in ("--force-reinstall", "--ignore-installed", "-U", "--upgrade"):
            raise ValueError("a dependency install may not force-reinstall or upgrade managed Kitchen")
        if arg in ("-r", "--requirement", "-c", "--constraint"):
            if i + 1 >= len(args):
                raise ValueError("missing pip requirements/constraints path")
            kind = "-r" if arg in ("-r", "--requirement") else "-c"
            cleaned.extend((kind, str(rewrite_requirements(args[i + 1], stack))))
            i += 2
        elif arg.startswith(("--requirement=", "--constraint=")):
            kind = "-r" if arg.startswith("--requirement=") else "-c"
            cleaned.extend((kind, str(rewrite_requirements(arg.split("=", 1)[1], stack))))
            i += 1
        elif is_kitchen_spec(arg):
            i += 1
        else:
            cleaned.append(arg)
            i += 1
    # A pyproject can declare only comfy-kitchen. Filtering that sole direct
    # dependency leaves no work for pip and must be a successful no-op.
    if cleaned == ["install"]:
        return []
    fd, constraint_name = tempfile.mkstemp(prefix="patcher-kitchen-", suffix=".txt")
    os.close(fd)
    constraint = Path(constraint_name)
    stack.callback(constraint.unlink, missing_ok=True)
    constraint.write_text("comfy-kitchen==" + version + "\n", encoding="utf-8")
    cleaned.extend(("-c", str(constraint)))
    return cleaned



# The bare, floating upstream SAM2 requirement used by Impact Pack. SAM2's
# build backend imports torch even during metadata preparation. Isolating
# that build installs a second, potentially incompatible PyTorch runtime.
SAM2_URL = "https://github.com/facebookresearch/sam2"
SAM2_REQUIREMENTS = {"git+" + SAM2_URL, "git+" + SAM2_URL + ".git"}
RUNTIME_PACKAGES = ("torch", "torchvision", "torchaudio")


def _distribution(name):
    try:
        return metadata.distribution(name)
    except metadata.PackageNotFoundError:
        return None


def _sam2_source_commit():
    result = subprocess.run(
        ["git", "ls-remote", "--exit-code", SAM2_URL, "HEAD"],
        check=True, stdout=subprocess.PIPE, text=True, timeout=60,
    )
    fields = result.stdout.split()
    if len(fields) != 2 or fields[1] != "HEAD" or not re.fullmatch(r"[0-9a-f]{40}", fields[0]):
        raise ValueError("could not identify the upstream SAM2 HEAD")
    return fields[0]


def _sam2_origin(dist):
    if dist is None:
        return {}
    try:
        data = json.loads(dist.read_text("direct_url.json") or "{}")
        return data if isinstance(data, dict) else {}
    except (ValueError, OSError):
        return {}


def _sam2_matches(dist, commit):
    origin = _sam2_origin(dist)
    url = origin.get("url")
    vcs = origin.get("vcs_info")
    return (dist is not None
            and url in (SAM2_URL, SAM2_URL + ".git")
            and isinstance(vcs, dict) and vcs.get("vcs") == "git"
            and vcs.get("commit_id") == commit
            and dist.locate_file("sam2/__init__.py").is_file())


def _pip_install(args):
    # A separate process for each installation: no stale pip state after a
    # build prerequisite or a wheel is installed. Preserve stdout and stderr.
    subprocess.run([sys.executable, "-m", "pip", "install", *args], check=True)


def _version_satisfies(dist, spec):
    # pip supplies its own PEP 440 implementation, even in a minimal environment.
    from pip._vendor.packaging.specifiers import SpecifierSet
    return dist is not None and SpecifierSet(spec).contains(dist.version, prereleases=True)


def _adjacent_requirements(source, contents, stack):
    fd, filename = tempfile.mkstemp(prefix=".patcher-sam2-", suffix=".txt", dir=source.parent)
    os.close(fd)
    path = Path(filename)
    stack.callback(path.unlink, missing_ok=True)
    path.write_text(contents, encoding="utf-8")
    return path


def prepare_sam2_install_args(args, stack):
    """Handle only a flat manifest with the exact upstream SAM2 Git requirement.

    Leave every other pip invocation alone, including nested/option-bearing
    manifests, explicit revisions, forks and named direct references. Splitting
    those would require preserving their full pip option/constraint semantics.
    """
    if (len(args) not in (3, 5) or args[:2] != ["install", "-r"]
            or (len(args) == 5 and args[3] != "-c")):
        return args
    try:
        source = Path(args[2]).resolve(strict=True)
        lines = source.read_text(encoding="utf-8-sig").splitlines(keepends=True)
    except (OSError, UnicodeError):
        # Let ordinary pip handle its own path and encoding conventions.
        return args
    matches = [i for i, line in enumerate(lines) if line.strip() in SAM2_REQUIREMENTS]
    if len(matches) != 1 or any(
        line.lstrip().startswith("-") or line.rstrip().endswith("\\") or "--hash=" in line
        for line in lines if line.strip() and not line.lstrip().startswith("#")
    ):
        return args

    # Never bootstrap a different torch distribution to satisfy a SAM2 build.
    # Preserve the selected installation's runtime, including local CUDA
    # version suffixes, during both prerequisite and final dependency resolution.
    runtime = {name: _distribution(name) for name in RUNTIME_PACKAGES}
    if not _version_satisfies(runtime["torch"], ">=2.5.1"):
        raise ValueError("SAM2 requires torch>=2.5.1 in the selected ComfyUI Python; "
                         "install a compatible PyTorch runtime before synchronizing dependencies")
    if runtime["torchvision"] is not None and not _version_satisfies(runtime["torchvision"], ">=0.20.1"):
        raise ValueError("SAM2 requires torchvision>=0.20.1; the selected ComfyUI runtime is older")
    fd, constraint_name = tempfile.mkstemp(prefix="patcher-sam2-runtime-", suffix=".txt")
    os.close(fd)
    constraint = Path(constraint_name)
    stack.callback(constraint.unlink, missing_ok=True)
    constraint.write_text("".join(
        name + "==" + dist.version + "\n" for name, dist in runtime.items() if dist is not None
    ), encoding="utf-8")
    constraints = [*args[3:], "-c", str(constraint)]

    commit = _sam2_source_commit()
    installed = _distribution("SAM-2")
    if _sam2_matches(installed, commit):
        print("dependency sync: reusing installed SAM2 at " + commit, flush=True)
    else:
        origin = _sam2_origin(installed)
        if isinstance(origin.get("dir_info"), dict) and origin["dir_info"].get("editable"):
            raise ValueError("SAM2 is installed in editable mode; remove or update that installation "
                             "explicitly before replacing it with the requested upstream Git dependency")
        # No build isolation for SAM2 only. The official build requires
        # setuptools and torch; wheel and numpy are needed by common pip/torch
        # installations. Install only absent or insufficient prerequisites.
        prerequisites = [
            name + spec for name, spec in (("setuptools", ">=61.0"), ("wheel", ""), ("numpy", ">=1.24.4"))
            if not _version_satisfies(_distribution(name), spec)
        ]
        if prerequisites:
            _pip_install([*constraints, *prerequisites])
        print("dependency sync: building SAM2 against installed PyTorch at " + commit, flush=True)
        # A pip-cached VCS wheel may have been built against another torch ABI.
        # Only the already installed, verified revision can take the reuse path.
        flags = ["--no-build-isolation", "--no-deps", "--no-cache-dir"]
        if installed is not None:
            # SAM2 keeps the same distribution version across Git commits.
            # Replace only SAM2, not its dependencies, when the origin differs.
            flags.append("--force-reinstall")
        _pip_install([*flags, "SAM-2 @ git+" + SAM2_URL + "@" + commit])
        installed = _distribution("SAM-2")
        if not _sam2_matches(installed, commit):
            raise ValueError("SAM2 installation did not produce the requested Git revision")

    # Retain SAM2's dependency metadata in the ordinary resolver transaction.
    # Replacing the direct Git URL with the verified installed version avoids
    # a second clone/metadata build without ignoring transitive requirements.
    lines[matches[0]] = "SAM-2==" + installed.version + "\n"
    rewritten = _adjacent_requirements(source, "".join(lines), stack)
    return ["install", "-r", str(rewritten), *constraints]


def main():
    if len(sys.argv) < 3:
        raise ValueError("expected installed Kitchen version and pip install arguments")
    with contextlib.ExitStack() as stack:
        args = prepare_install_args(sys.argv[2:], sys.argv[1], stack) if sys.argv[1] else sys.argv[2:]
        if not args:
            return
        args = prepare_sam2_install_args(args, stack)
        sys.argv = ["pip", *args]
        runpy.run_module("pip", run_name="__main__", alter_sys=True)


if __name__ == "__main__":
    main()
