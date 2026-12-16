#!/usr/bin/env python3
# SPDX-License-Identifier: MPL-2.0
"""Check manager kernel/module reuse, invalidation and failed-build recovery."""
import importlib.util
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch

spec = importlib.util.spec_from_file_location("build_kernel", Path(__file__).with_name("build-kernel.py"))
builder = importlib.util.module_from_spec(spec)
spec.loader.exec_module(builder)


class KernelBuildTests(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name)
        self.work = self.root / "work"
        self.work.mkdir()
        version = (builder.ROOT / "linux/version").read_text().strip()
        self.tree = self.work / f"linux-{version}"
        for name in ("Makefile", "linux/cache.py", "linux/check-config.py", "linux/config.fragment",
                     "linux/runkl.config.fragment", "linux/patches/hooks.patch", "endovisor/Makefile",
                     "endovisor/kernelet.h", "endovisor/uapi/endovisor.h", "endovisor/main.c"):
            path = self.root / name
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_text(name)
        (self.root / "linux/version").write_text(version + "\n")
        self.calls = []
        self.fail = None
        real_run = subprocess.run

        def run(command, **kwargs):
            if command[:2] not in (["make", "linux"], ["make", "module"]):
                return real_run(command, **kwargs)
            target = command[1]
            self.calls.append(target)
            if target == self.fail:
                raise subprocess.CalledProcessError(1, command)
            paths = ([self.tree / name for name in builder.linux_cache.ARTIFACTS]
                     if target == "linux" else [self.work / "module/endovisor.ko"])
            for path in paths:
                path.parent.mkdir(parents=True, exist_ok=True)
                path.write_text(f"{path.name}: build {len(self.calls)}")

        for context in (patch.object(builder, "ROOT", self.root),
                        patch.object(builder.subprocess, "run", side_effect=run),
                        patch.dict(os.environ, {"RUNKL_REBUILD_KERNEL": "0"})):
            context.start()
            self.addCleanup(context.stop)

    def build(self, expected):
        self.calls.clear()
        builder.build(self.work)
        self.assertEqual(self.calls, expected)

    def test_unchanged_and_unpacked_source_edits_reuse_artifacts(self):
        self.build(["linux", "module"])
        before = builder.identities([self.work / "bzImage", self.work / "endovisor.ko"])
        self.build([])
        (self.tree / "local-source.c").write_text("unpacked Linux sources are not tracked")
        with patch.dict(os.environ, {"VERBOSE": "1"}):
            self.build([])
        self.assertEqual(builder.identities([self.work / "bzImage", self.work / "endovisor.ko"]), before)

    def test_module_edits_additions_and_deletions_only_build_module(self):
        self.build(["linux", "module"])
        source = self.root / "endovisor/main.c"
        timestamp = source.stat().st_mtime_ns
        source.write_text("changed source")
        os.utime(source, ns=(timestamp, timestamp))
        self.build(["module"])
        extra = self.root / "endovisor/extra.c"
        extra.write_text("new source")
        self.build(["module"])
        extra.unlink()
        self.build(["module"])
        self.assertFalse((self.work / "module/extra.c").exists())
        self.build([])

    def test_configuration_and_patch_changes_build_both(self):
        self.build(["linux", "module"])
        for name in ("linux/config.fragment", "linux/runkl.config.fragment", "linux/patches/hooks.patch"):
            (self.root / name).write_text("changed")
            self.build(["linux", "module"])
        extra = self.root / "linux/patches/new.patch"
        extra.write_text("new patch")
        self.build(["linux", "module"])
        extra.unlink()
        self.build(["linux", "module"])

    def test_missing_outputs_and_copies_are_repaired(self):
        self.build(["linux", "module"])
        (self.work / "bzImage").unlink()
        (self.work / "endovisor.ko").unlink()
        self.build([])
        self.assertTrue((self.work / "bzImage").is_file())
        self.assertTrue((self.work / "endovisor.ko").is_file())
        (self.work / "module/endovisor.ko").unlink()
        self.build(["module"])
        (self.tree / "Module.symvers").unlink()
        self.build(["linux", "module"])

    def test_environment_and_tool_changes_invalidate_builds(self):
        self.build(["linux", "module"])
        with patch.dict(os.environ, {"KCFLAGS": "-O1"}):
            self.build(["linux", "module"])
            self.build([])
        self.build(["linux", "module"])
        with patch.object(builder, "tool_files", return_value={"compiler": "replaced"}):
            self.build(["linux", "module"])

    def test_failed_forced_build_does_not_reuse_old_success(self):
        self.build(["linux", "module"])
        self.fail = "linux"
        with patch.dict(os.environ, {"RUNKL_REBUILD_KERNEL": "1"}), self.assertRaises(subprocess.CalledProcessError):
            builder.build(self.work)
        self.fail = None
        self.build(["linux", "module"])
        self.build([])

    def test_failed_module_retries_without_rebuilding_kernel(self):
        self.fail = "module"
        with self.assertRaises(subprocess.CalledProcessError):
            builder.build(self.work)
        self.fail = None
        self.build(["module"])
        self.build([])


if __name__ == "__main__":
    if sys.argv[1:] == ["--help"]:
        print("Usage: test-build-kernel.py\n" + __doc__)
        sys.exit(0)
    unittest.main()
