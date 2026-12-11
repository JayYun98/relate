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


PLAN_LINE = {
    "plan": {"operatorType": "ProduceResults", "args": {"TimeNs": 1000, "Rows": 1}},
    "queryType": "r",
    "notifications": [],
}
TIMING_LINE = {"timings": {"elapsed_ms": 1, "parse_ms": 0.1, "plan_ms": 0.1, "execute_ms": 0.8},
               "planCache": "miss"}


class ComparisonTests(unittest.TestCase):
    def run_captures(self, before, after):
        with tempfile.TemporaryDirectory() as tmp:
            paths = [Path(tmp) / "before.json", Path(tmp) / "after.json"]
            for path, body in zip(paths, (before, after)):
                records = body if isinstance(body, list) else [body]
                path.write_text("\n".join(map(json.dumps, records)))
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
        explain = {**PLAN_LINE, "plan": {"operatorType": "ProduceResults", "args": {"EstimatedRows": 1}}}
        self.assertEqual(self.run_captures(explain, explain).returncode, 2)
        self.assertEqual(self.run_captures(good, {**good, "truncated": True}).returncode, 2)

    def test_rows_named_like_timing_keep_their_values(self):
        before = [{"timings": {"x": 1}, "planCache": "miss"}, PLAN_LINE, TIMING_LINE]
        after = [{"timings": {"x": 2}, "planCache": "miss"}, PLAN_LINE]
        result = self.run_captures(before, after)
        self.assertEqual(result.returncode, 1, result.stderr)
        self.assertEqual(json.loads(result.stdout)["rows"],
                         {"before": 1, "after": 1, "identical_in_order": False})

    def test_only_terminal_metadata_is_ignored(self):
        before = [TIMING_LINE, PLAN_LINE, {"plan": {}, "error": "row value"}, PLAN_LINE]
        after = [*before, {**TIMING_LINE, "planCache": "hit-template"}]
        result = self.run_captures(before, after)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(json.loads(result.stdout)["rows"],
                         {"before": 3, "after": 3, "identical_in_order": True})
        self.assertNotIn("row value", result.stdout)

    def test_empty_is_valid_but_capped_or_nonterminal_plan_is_not(self):
        empty = [PLAN_LINE, TIMING_LINE]
        capped = [{"n": 1}, PLAN_LINE, {"rowCap": {"kept": 1, "total": 2}}, TIMING_LINE]
        dangling_row = [{"n": 1}, PLAN_LINE, {"n": 2}]
        result = self.run_captures(empty, empty)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(json.loads(result.stdout)["rows"]["before"], 0)
        for bad in (capped, dangling_row):
            with self.subTest(bad=bad):
                result = self.run_captures(bad, bad)
                self.assertEqual(result.returncode, 2)
                self.assertEqual(result.stdout, "")
