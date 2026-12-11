import json
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

SCRIPT = Path(__file__).with_name("compare-profile.py")


def document(value, measurement, child):
    return {
        "rows": [{"n": value}],
        "plan": {
            "schema": "relate.plan/v1", "profiled": True, "statement": "SENSITIVE",
            "root": {"operator": "ProduceResults", "actual": {"node_reads": measurement},
                     "children": [{"operator": child, "actual": {"db_hits": 42}}]},
        },
    }


class ComparisonTests(unittest.TestCase):
    def run_captures(self, before, after):
        with tempfile.TemporaryDirectory() as tmp:
            paths = [Path(tmp) / "before.json", Path(tmp) / "after.json"]
            for path, body in zip(paths, (before, after)):
                path.write_text(json.dumps(body))
            return subprocess.run([sys.executable, str(SCRIPT), *map(str, paths)], text=True,
                                  capture_output=True)

    def test_different_row_type_and_changed_subtree(self):
        result = self.run_captures(document(True, None, "AllNodesScan"),
                                   document(1, 0, "NodeIndexSeek"))
        self.assertEqual(result.returncode, 1)
        self.assertNotIn("SENSITIVE", result.stdout)
        report = json.loads(result.stdout)
        self.assertEqual(report["rows"], {"before": 1, "after": 1, "identical_in_order": False})
        self.assertEqual(report["operators"][0]["metrics"]["node_reads"],
                         {"before": None, "after": 0, "delta": None})
        self.assertEqual(report["operators"][1]["alignment"], "changed_subtree")
        self.assertNotIn("metrics", report["operators"][1])

    def test_unprofiled_and_truncated_inputs_refused(self):
        good = document(1, 0, "AllNodesScan")
        explain = {"plan": {"operatorType": "ProduceResults", "args": {"EstimatedRows": 1}}}
        self.assertEqual(self.run_captures(explain, explain).returncode, 2)
        self.assertEqual(self.run_captures(good, {**good, "truncated": True}).returncode, 2)
