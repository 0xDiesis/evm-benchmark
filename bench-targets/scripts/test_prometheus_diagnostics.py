#!/usr/bin/env python3
"""Unit tests for prometheus-diagnostics.py helpers."""

from __future__ import annotations

import argparse
import importlib.util
import io
import unittest
from contextlib import redirect_stdout
from pathlib import Path
from unittest.mock import patch
from urllib.parse import parse_qs, urlsplit


SCRIPT = Path(__file__).with_name("prometheus-diagnostics.py")
SPEC = importlib.util.spec_from_file_location("prometheus_diagnostics", SCRIPT)
assert SPEC is not None
prometheus_diagnostics = importlib.util.module_from_spec(SPEC)
assert SPEC.loader is not None
SPEC.loader.exec_module(prometheus_diagnostics)


class PrometheusDiagnosticsTests(unittest.TestCase):
    def assert_query_url(self, base_url: str, expected_path: str) -> None:
        url = prometheus_diagnostics.prometheus_query_url(base_url, "sum(metric_total)")
        parsed = urlsplit(url)
        self.assertEqual(parsed.path, expected_path)
        self.assertEqual(parse_qs(parsed.query), {"query": ["sum(metric_total)"]})

    def test_prometheus_query_url_appends_api_path_to_root(self) -> None:
        self.assert_query_url("http://localhost:9090", "/api/v1/query")

    def test_prometheus_query_url_preserves_prefixed_prometheus_path(self) -> None:
        self.assert_query_url("http://localhost:9090/prometheus", "/prometheus/api/v1/query")

    def test_prometheus_query_url_does_not_duplicate_api_query_path(self) -> None:
        self.assert_query_url("http://localhost:9090/api/v1/query", "/api/v1/query")

    def test_prometheus_query_url_strips_unrelated_existing_query(self) -> None:
        url = prometheus_diagnostics.prometheus_query_url(
            "http://localhost:9090/api/v1/query?old=value",
            "up",
        )
        parsed = urlsplit(url)
        self.assertEqual(parsed.path, "/api/v1/query")
        self.assertEqual(parse_qs(parsed.query), {"query": ["up"]})

    def test_bottleneck_scorecard_uses_window_deltas_and_labels(self) -> None:
        lock_site = {"site": "crates/node/src/horizon_producer_service.rs:1205"}
        before = {
            "values": {
                "selected_fsyncs": 10,
                "mpt_publish_child_persistence_and_readback_ms_sum": 10,
                "mpt_publish_child_persistence_and_readback_ms_count": 2,
            },
            "series_values": {
                "selected_fsyncs_by_site": [{"labels": {"site": "journal"}, "value": 3}],
                "selected_owner_hold_ms_sum_by_site": [{"labels": lock_site, "value": 20}],
                "selected_owner_hold_ms_count_by_site": [{"labels": lock_site, "value": 1}],
            },
        }
        after = {
            "values": {
                "selected_fsyncs": 16,
                "mpt_publish_child_persistence_and_readback_ms_sum": 25,
                "mpt_publish_child_persistence_and_readback_ms_count": 5,
            },
            "series_values": {
                "selected_fsyncs_by_site": [
                    {"labels": {"site": "journal"}, "value": 4},
                    {"labels": {"site": "object"}, "value": 5},
                ],
                "selected_owner_hold_ms_sum_by_site": [{"labels": lock_site, "value": 41}],
                "selected_owner_hold_ms_count_by_site": [{"labels": lock_site, "value": 3}],
                "horizon_block_cuts_by_stage_and_cause": [
                    {"labels": {"stage": "authored", "cause": "populated"}, "value": 8},
                    {"labels": {"stage": "authored", "cause": "empty_backlog_hold"}, "value": 3},
                ],
            },
        }
        result = prometheus_diagnostics.compute_delta(before, after)
        self.assertEqual(result["counters"]["selected_fsyncs"]["delta"], 6)
        self.assertEqual(
            result["series_counters"]["selected_fsyncs_by_site"],
            [
                {"labels": {"site": "object"}, "before": 0, "after": 5, "delta": 5},
                {"labels": {"site": "journal"}, "before": 3, "after": 4, "delta": 1},
            ],
        )
        histogram = result["histograms"]["mpt_publish_child_persistence_and_readback_ms"]
        self.assertEqual(
            (histogram["sum_delta"], histogram["count_delta"], histogram["avg"]), (15, 3, 5)
        )
        self.assertEqual(
            prometheus_diagnostics.ALL_QUERIES["mpt_certify_quorum_wait_ms_count"],
            'sum(reth_diesis_mpt_certify_phase_ms_count{phase="quorum_wait"})',
        )
        with patch.object(prometheus_diagnostics, "load_json", return_value=result):
            output = io.StringIO()
            with redirect_stdout(output):
                prometheus_diagnostics.print_summary(argparse.Namespace(delta="fixture.json"))
        self.assertIn("Selected fsyncs: 6", output.getvalue())
        self.assertIn("site=object:5; site=journal:1", output.getvalue())
        self.assertIn("cause=empty_backlog_hold,stage=authored:3", output.getvalue())
        self.assertIn(
            "MPT publish persistence and readback (ms): 5.000 avg, 15.000 total, 3 samples",
            output.getvalue(),
        )
        self.assertIn(
            "(retirement) (ms): 10.500 avg, 21.000 total, 2 samples", output.getvalue()
        )


if __name__ == "__main__":
    unittest.main()
