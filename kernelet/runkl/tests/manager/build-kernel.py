#!/usr/bin/env python3
# SPDX-License-Identifier: MPL-2.0
"""Reuse the manager kernel and module when their maintained inputs are unchanged.

Invoke through build-kernel.sh, which holds the workspace build lock. The
unpacked Linux sources are fixed inputs; RUNKL_REBUILD_KERNEL=1 explicitly
rechecks local edits to that tree through Kbuild.
"""

import argparse
import hashlib
import json
import os
from pathlib import Path
import shlex
import shutil
import subprocess
import sys
import tempfile

ROOT = Path(__file__).resolve().parents[3]
sys.path.insert(0, str(ROOT / "linux"))
import cache as linux_cache


def signature(value):
    return hashlib.sha256(json.dumps(value, sort_keys=True).encode()).hexdigest()


def identities(paths):
    """Detect replacement, deletion and edits even with restored mtimes."""
    result = {}
    for path in paths:
        try:
            info = path.stat()
        except FileNotFoundError:
            return None
        result[str(path)] = [info.st_dev, info.st_ino, info.st_mode, info.st_size,
                             info.st_mtime_ns, info.st_ctime_ns]
    return result


def contents(paths):
    return {str(path): linux_cache.digest(path) for path in sorted(paths)}


def environment():
    # Hash rather than persist environment values, which may contain secrets.
    # Runtime selectors and shell bookkeeping do not affect these builds.
    ignored = {"_", "SHLVL", "PWD", "OLDPWD", "VERBOSE", "JOBS", "DOCKERFILE", "IMAGE",
               "NAME", "RUN_ID", "MANAGER", "MANAGER_DAEMON", "RUNKL_SOURCE_IMAGE",
               "RUNKL_REBUILD_KERNEL"}
    return signature({key: value for key, value in os.environ.items() if key not in ignored})


def tool_files():
    names = {"make", "gcc", "g++", "ld", "as", "ar", "nm", "objcopy", "objdump", "strip",
             "clang", "ld.lld", "llvm-ar", "llvm-nm", "llvm-objcopy", "llvm-strip"}
    prefix = os.environ.get("CROSS_COMPILE", "")
    names.update(prefix + name for name in ("gcc", "ld", "as", "ar", "nm", "objcopy", "objdump", "strip"))
    for key in ("CC", "HOSTCC", "HOSTCXX", "LD", "HOSTLD", "AS", "AR", "NM", "OBJCOPY",
                "OBJDUMP", "STRIP", "READELF"):
        names.update(shlex.split(os.environ.get(key, "")))
    return identities([Path(path) for name in sorted(names) if (path := shutil.which(name))])


def build_if_changed(stamp, inputs, outputs, command, force=False):
    """Record only successful builds; a failed forced rebuild also invalidates the stamp."""
    expected = {"inputs": signature(inputs), "outputs": identities(outputs)}
    try:
        previous = json.loads(stamp.read_text())
    except (FileNotFoundError, ValueError):
        previous = None
    if not force and expected["outputs"] is not None and previous == expected:
        print(f"manager: reusing {stamp.stem}", flush=True)
        return expected
    stamp.unlink(missing_ok=True)
    subprocess.run(command, cwd=ROOT, check=True)
    expected["outputs"] = identities(outputs)
    if expected["outputs"] is None:
        raise RuntimeError(f"Build did not produce all outputs: {outputs}")
    with tempfile.NamedTemporaryFile(mode="w", dir=stamp.parent, delete=False) as file:
        json.dump(expected, file)
    os.replace(file.name, stamp)
    return expected


def copy_if_changed(source, destination):
    # Preserve unchanged installed files, including their ctime.
    if not destination.exists() or source.read_bytes() != destination.read_bytes():
        destination.parent.mkdir(parents=True, exist_ok=True)
        shutil.copyfile(source, destination)
        destination.chmod(0o644)


def build(work):
    version = (ROOT / "linux/version").read_text().strip()
    tree = work / f"linux-{version}"
    fragment = ROOT / "linux/runkl.config.fragment"
    args = argparse.Namespace(version=version, arch=os.environ.get("ARCH", "x86_64"),
                              fragment=fragment, patches=ROOT / "linux/patches")
    common = {"environment": environment(), "tools": tool_files(),
              "scripts": contents([ROOT / "Makefile", Path(__file__), Path(__file__).with_suffix(".sh"),
                                   ROOT / "linux/cache.py", ROOT / "linux/check-config.py"])}
    kernel_inputs = {**common, "request": linux_cache.inputs(args),
                     "base_config": linux_cache.digest(ROOT / "linux/config.fragment")}
    jobs = "JOBS=" + os.environ.get("JOBS", "16")
    force = os.environ.get("RUNKL_REBUILD_KERNEL") == "1"
    kernel = build_if_changed(work / "kernel-build.json", kernel_inputs,
                              [tree / name for name in linux_cache.ARTIFACTS],
                              ["make", "linux", f"BUILD={work}", f"FRAGMENT={fragment}", jobs], force)

    module = work / "module"
    sources = [ROOT / "endovisor/Makefile", ROOT / "endovisor/kernelet.h",
               ROOT / "endovisor/uapi/endovisor.h",
               *sorted(p for p in (ROOT / "endovisor").glob("*.c") if not p.name.endswith(".mod.c")),
               *sorted((ROOT / "endovisor").glob("*.S"))]
    module_inputs = {**common, "kernel": kernel, "sources": contents(sources)}
    for source in sources:
        copy_if_changed(source, module / source.relative_to(ROOT / "endovisor"))
    # Removed/renamed source files must not survive in the staging directory.
    for pattern in ("*.c", "*.S"):
        for path in module.glob(pattern):
            if not path.name.endswith(".mod.c") and not (ROOT / "endovisor" / path.name).exists():
                path.unlink()
    build_if_changed(work / "module-build.json", module_inputs, [module / "endovisor.ko"],
                     ["make", "module", f"DIR={module}", f"LINUX_DIR={tree}", jobs], force)
    copy_if_changed(tree / "arch/x86/boot/bzImage", work / "bzImage")
    copy_if_changed(module / "endovisor.ko", work / "endovisor.ko")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--work", type=Path, required=True)
    build(parser.parse_args().work.resolve())
