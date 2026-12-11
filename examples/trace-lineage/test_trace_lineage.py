import json
import os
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
