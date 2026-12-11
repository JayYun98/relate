import json
import os
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

from trace_lineage import import_rows, inspect

SAMPLE = Path(__file__).with_name("synthetic.json")


class TraceLineageTest(unittest.TestCase):
    def test_duplicate_native_span_does_not_inflate_counts(self):
        rows = json.loads(SAMPLE.read_text())
        self.assertRaises(ValueError, import_rows, rows + [rows[0]])
        self.assertNotIn("statement", import_rows([{**rows[0], "statement": "secret"}])[0])

    @unittest.skipUnless(os.getenv("RELATE_TEST_BINARY"), "set RELATE_TEST_BINARY")
    def test_same_shape_on_a_different_tool_call_does_not_count(self):
        rows = inspect(os.environ["RELATE_TEST_BINARY"], json.loads(SAMPLE.read_text()))
        self.assertEqual(len(rows), 1)
        row, = rows
        self.assertEqual((row["case_id"], row["tool_call"]), ("case-a", "lookup"))
        self.assertEqual((row["baseAttempts"], row["headAttempts"]), (1, 2))
        self.assertEqual((row["baseReads"], row["headReads"]), (10, 20))


SCRIPT = SAMPLE.with_name("trace_lineage.py")
BASE = SAMPLE.with_name("synthetic-base.jsonl")
HEAD = SAMPLE.with_name("synthetic-head.jsonl")


def run_cli(*args, relate=None):
    command = [sys.executable, str(SCRIPT), *map(str, args)]
    if relate is not None:
        command += ["--relate", relate]
    return subprocess.run(command, capture_output=True, text=True, timeout=40)


class TraceLineageInputTest(unittest.TestCase):
    def setUp(self):
        self.directory = tempfile.TemporaryDirectory()
        self.addCleanup(self.directory.cleanup)
        self.base = Path(self.directory.name) / "base.jsonl"
        self.row = json.loads(BASE.read_text().splitlines()[0])

    def test_rejects_invalid_or_conflicting_metadata_without_echoing_it(self):
        row = self.row
        invalid = {
            "malformed": '{"private":"do-not-echo"',
            "non_utf8": b"\xff",
            "conflicting_arm": json.dumps({**row, "arm": "head"}),
            "duplicate_key": json.dumps(row)[:-1] + ', "case":"other"}',
            "zero_id": json.dumps({**row, "span_id": "0" * 16}),
            "bool_counter": json.dumps({**row, "attempt": True}),
            "large_counter": json.dumps({**row, "db_reads": 10**12 + 1}),
            "duplicate_span": "\n".join(map(json.dumps, [row, {**row, "attempt": 2}])),
            "ordinal_conflict": "\n".join(map(json.dumps, [row, {
                **row, "span_id": "1" * 16, "query_shape": "other"
            }])),
            "second_trace": "\n".join(map(json.dumps, [row, {
                **row, "trace_id": "1" * 32
            }])),
            "reused_trace_across_arms": json.dumps({
                **row, "trace_id": "b" * 32, "span_id": "1" * 16
            }),
        }
        for name, data in invalid.items():
            with self.subTest(name=name):
                self.base.write_bytes(data if isinstance(data, bytes) else data.encode())
                result = run_cli("--base", self.base, "--head", HEAD, relate="missing-relate")
                self.assertEqual(result.returncode, 2, result.stderr)
                self.assertEqual(result.stdout, "")
                self.assertTrue(result.stderr.startswith("invalid trace metadata"))
                self.assertNotIn("do-not-echo", result.stderr)

    def test_usage_and_relate_failures_have_distinct_exit_codes(self):
        for args in (("--base", BASE), (SAMPLE, "--base", BASE, "--head", HEAD),
                     ("--unknown", "do-not-echo")):
            with self.subTest(args=args):
                result = run_cli(*args)
                self.assertEqual(result.returncode, 2)
                self.assertEqual(result.stdout, "")
                self.assertNotIn("do-not-echo", result.stderr)

        result = run_cli("--base", BASE, "--head", HEAD,
                         relate=str(self.base.with_name("do-not-echo")))
        self.assertEqual(result.returncode, 1)
        self.assertEqual(result.stdout, "")
        self.assertNotIn("do-not-echo", result.stderr)

    def test_rejects_input_limits(self):
        for name, data in (
            ("bytes", b" " * (4 * 1024**2 + 1)),
            ("rows", b"".join(
                json.dumps({**self.row, "span_id": f"{i:016x}", "attempt": i}).encode()
                + b"\n" for i in range(1, 5002)
            )),
        ):
            with self.subTest(name=name):
                self.base.write_bytes(data)
                result = run_cli("--base", self.base, "--head", HEAD, relate="missing-relate")
                self.assertEqual(result.returncode, 2, result.stderr)
                self.assertIn("limit", result.stderr)
                self.assertEqual(result.stdout, "")


@unittest.skipUnless(os.getenv("RELATE_TEST_BINARY"), "set RELATE_TEST_BINARY")
class TraceLineageCliTest(unittest.TestCase):
    def run_report(self, base=BASE, head=HEAD):
        result = run_cli("--base", base, "--head", head, relate=os.environ["RELATE_TEST_BINARY"])
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stderr, "")
        return json.loads(result.stdout)

    def test_report_pairs_only_matching_shapes_and_preserves_unknown_reads(self):
        report = self.run_report()
        self.assertEqual(report["missing_cases"], {
            "base": ["case-head-only"], "head": ["case-base-only"],
        })
        groups = {(g["case_id"], g["tool_call"], g["query_shape"]): g for g in report["groups"]}
        self.assertEqual(len(report["groups"]), 8)
        self.assertEqual(list(groups), sorted(groups))

        key = ("case-a", "lookup", "entity.lookup")
        paired = groups[key]
        self.assertEqual(paired["base"], {"trace_id": "a" * 32, "attempts": 1, "db_reads": 10})
        self.assertEqual(paired["head"], {"trace_id": "b" * 32, "attempts": 2, "db_reads": 20})
        self.assertEqual((paired["attempt_delta"], paired["db_reads_delta"]), (1, 10))
        self.assertEqual([g for g in groups if groups[g]["regression"]], [key])
        self.assertEqual(paired["status"], "paired")
        self.assertFalse(paired["shape_changed"])

        incomplete = groups["case-incomplete", "lookup", "entity.lookup"]
        self.assertEqual(incomplete["attempt_delta"], 1)
        self.assertEqual(incomplete["base"]["db_reads"], 0)
        self.assertIsNone(incomplete["head"]["db_reads"])
        self.assertIsNone(incomplete["db_reads_delta"])

        for case, call, shape, side, changed in (
            ("case-a", "other-lookup", "entity.lookup", "head", False),
            ("case-shape", "lookup", "entity.lookup", "base", True),
            ("case-shape", "lookup", "entity.lookup.v2", "head", True),
            ("case-base-only", "lookup", "entity.lookup", "base", False),
            ("case-head-only", "lookup", "entity.lookup", "head", False),
        ):
            g = groups[case, call, shape]
            self.assertEqual(g["status"], f"{side}_only")
            self.assertEqual(g["shape_changed"], changed)
            self.assertIsNotNone(g[side])
            self.assertIsNone(g["base" if side == "head" else "head"])
            self.assertIsNone(g["attempt_delta"])
            self.assertIsNone(g["db_reads_delta"])

    def test_empty_input_and_input_order(self):
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "input.jsonl"
            path.write_text("")
            self.assertEqual(self.run_report(path, path), {
                "missing_cases": {"base": [], "head": []}, "groups": [],
            })
            lines = HEAD.read_text().splitlines()
            lines[0] = json.dumps({**json.loads(lines[0]), "arm": "head"})
            path.write_text("\n".join(reversed(lines)))
            self.assertEqual(self.run_report(head=path), self.run_report())

    def test_legacy_positional_output(self):
        result = run_cli(SAMPLE, relate=os.environ["RELATE_TEST_BINARY"])
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(json.loads(result.stdout), [{
            "case_id": "case-a", "tool_call": "lookup", "query_shape": "entity.lookup",
            "base_trace_id": "a" * 32, "head_trace_id": "b" * 32,
            "baseAttempts": 1, "headAttempts": 2, "baseReads": 10, "headReads": 20,
        }])

    def test_payload_larger_than_a_single_argv_entry(self):
        row = {
            **json.loads(HEAD.read_text().splitlines()[0]),
            "case": "z" * 64, "tool_call": "z" * 64, "query_shape": "z" * 64,
        }
        count = 4000
        data = "\n".join(
            json.dumps({**row, "span_id": f"{i:016x}", "attempt": i, "db_reads": 10**12},
                       separators=(",", ":"))
            for i in range(1, count + 1)
        )
        self.assertGreater(len(data.encode()), 1024**2)
        with tempfile.TemporaryDirectory() as directory:
            head = Path(directory) / "head.jsonl"
            head.write_text(data)
            report = self.run_report(head=head)
        group = next(g for g in report["groups"] if g["case_id"] == row["case"])
        self.assertEqual(group["head"]["attempts"], count)
        self.assertEqual(group["head"]["db_reads"], count * 10**12)
