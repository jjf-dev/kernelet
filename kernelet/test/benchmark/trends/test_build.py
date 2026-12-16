#!/usr/bin/env python3
# SPDX-License-Identifier: MPL-2.0
"""Check branch isolation and compatibility of the generated benchmark site."""
import json
import tempfile
import unittest
from pathlib import Path

from build import branch_path, build
from systems import SYSTEMS


class BuildTests(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.history = Path(temporary.name) / "history"
        (self.history / "runs").mkdir(parents=True)
        self.site = self.history / "site"

    def record(self, run_id, branch, workload="lmbench/process_getppid_lat"):
        run = {
            "schema": 1, "id": str(run_id), "attempt": 1,
            "time": f"2026-12-{run_id:02d}T00:00:00+00:00",
            "sha": str(run_id) * 40, "trigger": "workflow_dispatch",
            "branch": branch, "repository": "TongmingLAIC/kernelet",
            "environment": {"arch": "x86_64"}, "systems": SYSTEMS,
            "workloads": {workload: {
                "metrics": {"latency": {"title": "Latency", "unit": "ns",
                                        "higher": False, "definition": "definition"}},
                "input": "input",
                "systems": {system: {"status": "ok", "metrics": {
                    "latency": {"value": run_id}}} for system in SYSTEMS},
            }},
        }
        (self.history / "runs" / f"{run_id}.json").write_text(json.dumps(run))

    def index(self, path):
        return json.loads((path / "index.json").read_text())

    def assert_dashboard(self, path, branch, run_ids):
        index = self.index(path)
        self.assertEqual(index["branch"], branch)
        self.assertEqual([run["id"] for run in index["runs"]], run_ids)
        self.assertTrue((path / "index.html").is_file())
        self.assertTrue((path / "trends/index.html").is_file())
        self.assertTrue((path / "summary.js").is_file())
        self.assertEqual(sorted(record.stem for record in (path / "runs").glob("*.json")), run_ids)
        for name, workload in index["workloads"].items():
            metric_ids = {run_id for run_id in run_ids if name in json.loads(
                (self.history / "runs" / f"{run_id}.json").read_text())["workloads"]}
            series = json.loads((path / "workloads" / workload["file"]).read_text())
            for metric in series.values():
                self.assertEqual(set(metric), metric_ids)
                for run_id, points in metric.items():
                    self.assertEqual(points["kernelet"]["value"], int(run_id))

    def test_root_and_named_dashboards_isolate_branch_records(self):
        self.record(1, "main")
        self.record(2, "feature")
        self.record(3, "main")
        self.record(4, "feature", "branch-only/workload")
        build(self.history, self.site)
        self.assert_dashboard(self.site, "main", ["1", "3"])
        self.assert_dashboard(self.site / "main", "main", ["1", "3"])
        self.assertEqual(self.index(self.site), self.index(self.site / "main"))
        self.assert_dashboard(self.site / "feature", "feature", ["2", "4"])
        self.assertNotIn("branch-only/workload", self.index(self.site)["workloads"])
        self.assertFalse((self.site / "runs/2.json").exists())
        self.assertFalse((self.site / "feature/runs/1.json").exists())

    def test_rebuild_migrates_mixed_history_and_preserves_other_branches(self):
        self.record(1, "main")
        self.record(2, "feature")
        build(self.history, self.site)
        # Simulate files left by the old publisher, which mixed all branches.
        (self.site / "runs/2.json").write_text("{}")
        (self.site / "workloads/stale.json").write_text("{}")
        self.record(3, "feature")
        build(self.history, self.site)
        self.assert_dashboard(self.site, "main", ["1"])
        self.assert_dashboard(self.site / "feature", "feature", ["2", "3"])
        self.assertFalse((self.site / "runs/2.json").exists())
        self.assertFalse((self.site / "workloads/stale.json").exists())
        self.assertEqual(len(list((self.history / "runs").glob("*.json"))), 3)

    def test_dashboard_omits_hidden_workloads_and_keeps_raw_history(self):
        visible = "lmbench/process_getppid_lat"
        hidden = (
            "lmbench/tcp_loopback_connect_lat",
            "boot/boot_lat",
            "hackbench/group8_smp1",
            "schbench/smp1",
            "sysbench/cpu_lat",
        )
        self.record(1, "main")
        self.record(2, "feature", hidden[-1])
        record_path = self.history / "runs/1.json"
        record = json.loads(record_path.read_text())
        for name in hidden:
            record["workloads"][name] = record["workloads"][visible]
        record["inventory"] = {name: "eligible" for name in record["workloads"]}
        original = json.dumps(record)
        record_path.write_text(original)

        build(self.history, self.site)
        for site in (self.site, self.site / "main"):
            index = self.index(site)
            self.assertEqual(set(index["workloads"]), {visible})
            self.assertEqual(index["runs"][0]["measured"], len(SYSTEMS))
            self.assertEqual(index["runs"][0]["expected"], len(SYSTEMS))
            published = json.loads((site / "runs/1.json").read_text())
            self.assertEqual(set(published["workloads"]), {visible})
            self.assertEqual(set(published["inventory"]), {visible})
            self.assertEqual(len(list((site / "workloads").glob("*.json"))), 1)
        self.assertEqual(self.index(self.site / "feature")["workloads"], {})
        self.assertEqual(record_path.read_text(), original)

    def test_feature_run_does_not_become_the_default_without_main_runs(self):
        self.record(1, "feature")
        build(self.history, self.site)
        self.assert_dashboard(self.site, "main", [])
        self.assert_dashboard(self.site / "main", "main", [])
        self.assert_dashboard(self.site / "feature", "feature", ["1"])

    def test_branch_urls_preserve_names_without_path_or_asset_collisions(self):
        branches = ["feature/foo", "feature~2Ffoo", "trends", "runs", "index.json", "测试", "../outside"]
        for run_id, branch in enumerate(branches, 1):
            self.record(run_id, branch)
        build(self.history, self.site)
        paths = [branch_path(branch) for branch in branches]
        self.assertEqual(len(paths), len(set(paths)))
        self.assertEqual(paths[:3], ["feature~2Ffoo", "feature~7E2Ffoo", "~74rends"])
        for run_id, (branch, path) in enumerate(zip(branches, paths), 1):
            self.assert_dashboard(self.site / path, branch, [str(run_id)])
        self.assertFalse((self.site.parent / "outside").exists())
        self.assertIn("Performance trends", (self.site / "trends/index.html").read_text())


if __name__ == "__main__":
    unittest.main()
