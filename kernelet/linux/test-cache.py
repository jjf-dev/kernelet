#!/usr/bin/env python3
# SPDX-License-Identifier: MPL-2.0
"""Exercise cache hits, invalidation and preservation of existing worktrees."""

import argparse
import os
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

import cache


class LinuxCacheTest(unittest.TestCase):
    def setUp(self):
        self.temporary = tempfile.TemporaryDirectory()
        self.addCleanup(self.temporary.cleanup)
        root = Path(self.temporary.name)
        self.args = argparse.Namespace(tree=root / "built", cache=root / "cache",
                                       fragment=root / "config", patches=root / "patches",
                                       version=Path(__file__).with_name("version").read_text().strip(), arch="x86_64")
        self.args.fragment.write_text("CONFIG_SMP=y\n")
        self.args.patches.mkdir()
        (self.args.patches / "hooks.patch").write_text("patch contents")
        for name in cache.ARTIFACTS:
            target = self.args.tree / name
            target.parent.mkdir(parents=True, exist_ok=True)
            target.write_text(name)
        cache.publish(self.args)
        self.args.tree = root / "workspace/linux"

    def test_hit_preserves_cache_and_existing_tree(self):
        self.assertTrue(cache.restore(self.args))
        (self.args.tree / ".config").write_text("local edit")
        self.assertFalse(cache.restore(self.args))
        self.assertEqual((self.args.tree / ".config").read_text(), "local edit")
        self.assertEqual((self.args.cache / "tree/.config").read_text(), ".config")

    def test_changed_config_misses(self):
        self.args.fragment.write_text("CONFIG_SMP=n\n")
        self.assertFalse(cache.restore(self.args))
        self.assertFalse(self.args.tree.exists())

    def test_changed_patch_misses(self):
        (self.args.patches / "hooks.patch").write_text("changed patch")
        self.assertFalse(cache.restore(self.args))

    def test_changed_version_misses(self):
        self.args.version = "6.13"
        self.assertFalse(cache.restore(self.args))

    def test_changed_compiler_flags_miss(self):
        with patch.dict(os.environ, {"KCFLAGS": "-O1"}):
            self.assertFalse(cache.restore(self.args))

    def test_corrupt_artifact_is_rejected(self):
        (self.args.cache / "tree/Module.symvers").write_text("corrupt")
        with self.assertRaises(SystemExit):
            cache.restore(self.args)
        self.assertFalse(self.args.tree.exists())


if __name__ == "__main__":
    unittest.main()
