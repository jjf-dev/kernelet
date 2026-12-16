#!/usr/bin/env python3
# SPDX-License-Identifier: MPL-2.0
"""Check the settings recorded by the collectors against the QEMU command."""
import os
import shlex
import subprocess
import unittest
from unittest.mock import patch

from collect import NATIVE


class VmSettingsTests(unittest.TestCase):
    def setUp(self):
        # Exercise the defaults even when the parent make has local overrides.
        env = patch.dict(os.environ, {"PATH": os.environ["PATH"]}, clear=True)
        env.start()
        self.addCleanup(env.stop)

    def launch_args(self, *options):
        # Skip the image build and print only the final launch recipe.
        recipe = subprocess.check_output(
            ["make", "-s", "--no-print-directory", "-C", NATIVE["KERNELET"],
             "-n", "-o", "stage-asterinas-workload", "run-asterinas", *options],
            text=True,
        )
        return shlex.split(recipe)

    def test_benchmark_vm(self):
        for name, cpus in (("lmbench/tcp_loopback_bw_128", 1), ("lmbench/mem_copy_bw", 1),
                           ("hackbench/group8_smp8", 8)):
            with self.subTest(name=name):
                settings = NATIVE["benchmark_settings"](name, cpus)
                self.assertEqual(settings["outer_cpu"], "Icelake-Server,-pcid,+x2apic,-la57,+invtsc")
                self.assertEqual(settings["outer_machine"], "q35,kernel-irqchip=split")
                self.assertEqual(settings["outer_vcpus"], cpus)
                self.assertEqual(settings["outer_memory_mib"], 8192)
                self.assertEqual(settings["memory_mib"], 4096)
                args = self.launch_args(f"BENCHMARK={name}", f"SMP={cpus}")
                self.assertEqual(args[args.index("-cpu") + 1], settings["outer_cpu"])
                self.assertEqual(args[args.index("-machine") + 1], settings["outer_machine"])
                self.assertEqual(args[args.index("-smp") + 1], str(cpus))
                self.assertEqual(args[args.index("-m") + 1], "8G")

    def test_standalone_cpu(self):
        def cpu(**env):
            args = shlex.split(subprocess.check_output(
                ["bash", "tools/qemu_args.sh", "iommu"], cwd=NATIVE["KERNELET"].parent,
                env={**os.environ, "NETDEV": "tap", **env}, text=True,
            ))
            return args[args.index("-cpu") + 1]

        self.assertEqual(cpu(), "Icelake-Server,+x2apic,+vmx")
        for model in (None, "host"):
            with self.subTest(model=model):
                if model:
                    os.environ["QEMU_CPU"] = model
                selected = NATIVE["benchmark_settings"]("lmbench/mem_copy_bw", 1)["outer_cpu"]
                self.assertEqual(cpu(BENCHMARK_QEMU_CPU=selected), selected)

    def test_non_benchmark_vm(self):
        args = self.launch_args("BENCHMARK=none", "SMP=1")
        self.assertNotIn("-machine", args)
        self.assertEqual(args[args.index("-smp") + 1], "2")
        self.assertEqual(args[args.index("-m") + 1], "2G")
        self.assertEqual(args[args.index("-cpu") + 1], "host,-la57,-amx-tile,-amx-int8,-amx-bf16,+invtsc")


if __name__ == "__main__":
    unittest.main()
