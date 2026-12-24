#!/usr/bin/env python3
"""Offline tests for the Diesis fleet, observer and A/B runner (no Docker, no chain)."""
import contextlib
import importlib.util
import io
import json
import os
from pathlib import Path
import shlex
import subprocess
import sys
import tempfile
import threading
import types
import unittest
from unittest import mock

ROOT = Path(__file__).resolve().parents[2]


def load(path):
    spec = importlib.util.spec_from_file_location(path.stem.replace("-", "_"), path)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


observer = load(ROOT / "bench-targets/scripts/diesis-observer.py")
fleet = load(ROOT / "bench-targets/chains/diesis/fleet.py")
ab = load(ROOT / "bench-targets/scripts/ab.py")
judged = load(ROOT / "bench-targets/scripts/judged.py")
idle = load(ROOT / "bench-targets/scripts/diesis-idle.py")
timeline = load(ROOT / "bench-targets/scripts/diesis-timeline.py")

W0 = 1.795e9


def prom(k, pending=100):
    return {("reth_sync_checkpoint", '{stage="Finish"}'): 10 * k,
            ("reth_diesis_horizon_committed_transactions_total", ""): 9000 * k,
            ("reth_diesis_consensus_current_round", ""): 30 * k,
            ("reth_diesis_lock_hold_ms_sum", '{lock="selected_owner",site="a"}'): 3000 * k,
            ("reth_diesis_lock_hold_ms_sum", '{lock="selected_owner",site="b"}'): 1000 * k,
            ("reth_diesis_lock_hold_ms_sum", '{lock="other",site="c"}'): 99999 * k,
            ("reth_diesis_mpt_certify_phase_ms_sum", '{phase="quorum_wait"}'): 2000 * k,
            ("reth_diesis_mpt_certify_phase_ms", '{phase="quorum_wait",quantile="0.99"}'): 600.0,
            ("reth_transaction_pool_pending_pool_transactions", ""): pending * k,
            ("reth_diesis_commit_proposal_duplicate_skipped_total", ""): 20 * k,
            ("reth_diesis_producer_output_deferred_transactions_total", ""): 50 * k,
            ("reth_diesis_outcome_fallback_entries_total", '{cause="carrier_round_below_quorum"}'): k,
            ("reth_diesis_checkpoint_control_inbound_rejected_total", '{reason="lane_full"}'): 2 * k}


def synthetic(tmp, pending=100, unfinalized_from=None):
    """120 blocks 0.5 s apart from W0, 1,000 txs each (every 10th empty), finalized 1 s after first
    seen; each tx submitted 2 s before its block was seen; one hash never included. Load starts
    at W0 - 2 (first submission), so warmup 7 s and duration 57 s give the window [W0+5, W0+55]."""
    obs = types.SimpleNamespace(lock=threading.Lock(), blocks={}, samples=[], exited=[], errors=[], heads=[])
    rows = []
    for n in range(120):
        seen = W0 + n * 0.5
        hashes = [] if n % 10 == 0 else [f"0x{n:04x}{i:060x}" for i in range(1000)]
        block = dict(seen=seen, hashes=hashes, finalized=seen + 1, all4=seen + 0.2)
        if unfinalized_from is not None and n >= unfinalized_from:
            block.pop("finalized")
        obs.blocks[n] = block
        rows += [(h, int((seen - 2) * 1e6)) for h in hashes]
    rows.insert(0, ("0xfirst", int((W0 - 2) * 1e6)))
    rows.append(("0xdead", int((W0 + 20) * 1e6)))
    for k in range(14):
        obs.samples.append((W0 + k * 5, [prom(k, pending)] * 4, {f"n{i}": int(k * 5e9) for i in range(4)}, 4.0,
                            {f"n{i}": (i + 1) * 1000 + k for i in range(4)},
                            {f"n{i}": (int(k * 5e8), k * 10, k * 50) for i in range(4)}))
    for k in range(600):
        lead = 100 + k // 10
        obs.heads.append((W0 + k * 0.1, [lead, lead, lead - (k % 3), lead], []))
    log = Path(tmp) / "submit-log.csv"
    log.write_text("hash,submit_unix_us\n" + "".join(f"{h},{u}\n" for h, u in rows))
    return obs, log


REPORT = {"results": dict(attempted=60000, accepted=60000, failed=0, submit_ms=60000)}


class ObserverMetrics(unittest.TestCase):
    def metrics(self, report=REPORT, **kw):
        with tempfile.TemporaryDirectory() as tmp:
            obs, log = synthetic(tmp, **kw)
            return observer.window_metrics(obs, log, report, 1000, 57, 7, 50000)

    def test_window_and_latency_population(self):
        m = self.metrics()
        self.assertAlmostEqual(m["window_s"], 50)
        self.assertEqual(m["submit_to_receipt_s"]["p50"], 2.0)
        s = judged.summary(m, 8)
        for field, metric, expected in (("submit_to_receipt_s", "receipt_p90_s", 2.0),
                                        ("submit_to_finalized_s", "finalized_p90_s", 3.0),
                                        ("block_interval_ms", "interval_p90_ms", 500.0)):
            self.assertEqual(s[field]["p90"], expected)
            self.assertEqual(dict(ab.METRICS)[metric](m), expected)
        self.assertEqual(m["submit_to_finalized_s"]["p99"], 3.0)
        self.assertEqual(m["submit_to_finalized_s"]["n"], 91001)
        self.assertAlmostEqual(m["unfinalized_share"], 1 / 91001)
        self.assertEqual(m["latest_to_finalized_s"]["p50"], 1.0)

    def test_unfinalized_tail_reads_null(self):
        m = self.metrics(unfinalized_from=60)
        self.assertIsNone(m["submit_to_finalized_s"]["p90"])
        self.assertIsNone(m["submit_to_finalized_s"]["p99"])
        self.assertGreater(m["unfinalized_share"], 0.3)

    def test_latency_nearest_rank_includes_unfinished_submissions(self):
        values = [observer.INF, *range(9, 0, -1)]
        self.assertEqual(observer.spread(values), dict(p50=5, p90=9, p95=None, p99=None, n=10))
        self.assertIsNone(observer.spread([*values, observer.INF])["p90"])
        self.assertEqual(observer.spread([]), dict(p50=None, p90=None, p95=None, p99=None, n=0))

    def test_per_block_attribution(self):
        m = self.metrics()
        pb = m["per_block_median"]
        self.assertEqual(pb["tx_per_block"], 900)
        self.assertEqual(pb["rounds_per_block"], 3)
        self.assertEqual(pb["hold_ms_per_block"], 400)
        self.assertEqual(pb["quorum_wait_ms_per_block"], 200)
        self.assertEqual(m["quorum_wait_ms_exporter"], {"0.99": 600.0})
        self.assertEqual(m["block_interval_ms"]["p50"], 500)
        self.assertAlmostEqual(m["empty_block_share"], 11 / 101)
        self.assertAlmostEqual(m["pool_slope_tx_per_s"], 20.0)
        self.assertGreater(m["cpu_s_per_tx_median"], 0)
        self.assertAlmostEqual(m["cpu_cores_nodes"]["n0"], 1.0)
        self.assertEqual(m["peak_memory_bytes_nodes"]["n3"], 4000 + 11)  # samples 1-11 fall in the window

    def test_cpu_throttling_rounds_and_attribution_per_block(self):
        m = self.metrics()
        # 5 s CPU per 5 s sample, 0.5 s throttled per 5 s, 30 rounds per sample.
        self.assertAlmostEqual(m["throttled_s_per_s_nodes"]["n0"], 0.1)
        self.assertAlmostEqual(m["throttled_period_share_nodes"]["n0"], 0.2)
        self.assertAlmostEqual(m["cpu_s_per_round_nodes"]["n0"], 5 / 30)
        self.assertEqual(m["hold_ms_per_block_by_site_node1"], {"a": 300, "b": 100})
        pb = m["per_block_median"]
        self.assertEqual(pb["duplicate_proposals_per_block"], 2)
        self.assertEqual(pb["deferred_tx_per_block"], 5)
        self.assertEqual(m["fallback_entries_by_cause_nodes"][0], {"carrier_round_below_quorum": 10})
        self.assertEqual(m["largest_block_txs"], 1000)
        self.assertEqual(m["checkpoint_control_rejected_by_reason_nodes"][3], {"lane_full": 20})
        self.assertEqual(m["validator_head_spread_blocks"]["max"], 2)
        self.assertFalse(m["follower_present"])

    def test_verdicts(self):
        self.assertFalse(self.metrics()["generator_bound"])
        slow = {"results": dict(attempted=50000, accepted=50000, failed=0, submit_ms=60000)}
        self.assertTrue(self.metrics(slow)["generator_bound"])
        rejected = {"results": dict(attempted=60000, accepted=59000, failed=1000, submit_ms=60000)}
        self.assertTrue(self.metrics(rejected)["chain_saturated"])
        full = self.metrics(pending=5000)
        self.assertIsNotNone(full["pool_full_at_s"])
        self.assertTrue(full["chain_saturated"])

    def test_capacity_pressure_on_other_validators_without_double_counting(self):
        with tempfile.TemporaryDirectory() as tmp:
            obs, log = synthetic(tmp)
            args = (obs, log, REPORT, 1000, 57, 7, 50000)
            for _, nodes, *_ in obs.samples:
                nodes[2] = nodes[2] | observer.parse_prom(
                    "reth_transaction_pool_pending_pool_transactions 31000\n"
                    "reth_transaction_pool_queued_pool_transactions 25000\n"
                    "reth_transaction_pool_pending_transactions_evicted 45\n")
            # Independently capped subpools and pre-window evictions aren't saturation.
            self.assertFalse(observer.window_metrics(*args)["chain_saturated"])
            obs.samples[6][1][2].update(observer.parse_prom(
                "reth_transaction_pool_queued_pool_transactions 49000\n"))
            m = observer.window_metrics(*args)
            self.assertTrue(m["chain_saturated"])
            self.assertEqual(m["pool_pressure_at_s"], 25)
            self.assertIsNone(m["pool_full_at_s"])  # existing node 1 slope boundary
            obs.samples[6][1][2].update(observer.parse_prom(
                "reth_transaction_pool_queued_pool_transactions 25000\n"))
            for _, nodes, *_ in obs.samples[7:]:
                nodes[2].update(observer.parse_prom("reth_transaction_pool_pending_transactions_evicted 48\n"))
            m = observer.window_metrics(*args)
            self.assertTrue(m["chain_saturated"])
            self.assertEqual(m["pool_evictions_nodes"], [None, None, 3, None])
            self.assertEqual(judged.summary(m, 8)["pool_evictions_nodes"], [None, None, 3, None])
            self.assertEqual(m["pool_pressure_at_s"], 30)

    def test_pool_pressure_is_limited_to_the_window_and_handles_resets(self):
        def sample(t, counter, pending=0):
            node = observer.parse_prom(f"reth_transaction_pool_queued_transactions_evicted {counter}\n"
                                       f"reth_transaction_pool_pending_pool_transactions {pending}\n")
            return t, [node] * 4

        samples = [sample(1, 5, 50000), sample(2, 10), sample(3, 1), sample(4, 1), sample(5, 4, 50000)]
        self.assertEqual(observer.pool_pressure(samples, 2, 4, 50000), (None, [0] * 4))
        self.assertEqual(observer.pool_pressure(samples, 1, 3, 50000), (0, [5] * 4))

    def test_log_lines_count_parents_and_work_refusals_by_operation(self):
        counts = dict(unknown_parent_vertex=0, work_refused={}, work_admission_limit_errors=0)
        for line in ["\x1b[33mWARN\x1b[0m x: graph recovery: unknown parent vertex 0xab (absent) of vertex 0xcd round 9",
                     'WARN selected owner Work refused; retrying once Work frees operation="append" attempt=1',
                     'WARN selected owner Work refused; not retrying operation="retire" attempt=16',
                     'WARN selected owner Work refused; retrying once Work frees operation="append" attempt=2',
                     "ERROR cause=certified history Work admission: EncodedWorkBytes requires 1077411095, configured limit is 1073741824",
                     "INFO committed block 12"]:
            observer.count_log_line(line, counts)
        self.assertEqual(counts, dict(unknown_parent_vertex=1, work_admission_limit_errors=1,
                                      work_refused={"append": dict(retried=2, not_retried=0),
                                                    "retire": dict(retried=0, not_retried=1)}))

    def test_prometheus_subset_parse(self):
        text = ('# HELP x\nreth_sync_checkpoint{stage="Finish"} 7\nreth_other 3\n'
                'reth_diesis_mpt_certify_phase_ms{phase="quorum_wait",quantile="0.5"} 9.5\n')
        parsed = observer.parse_prom(text)
        self.assertEqual(parsed[("reth_sync_checkpoint", '{stage="Finish"}')], 7)
        self.assertNotIn(("reth_other", ""), parsed)
        self.assertEqual(observer.quantile(parsed, "0.5"), 9.5)

    def test_observer_drain_needs_every_validator_and_subpool(self):
        names = ("pending", "queued", "basefee", "blob")

        def metrics(busy=None):
            return io.BytesIO("".join(
                f"reth_transaction_pool_{kind}_pool_transactions {3 if kind == busy else 0}\n"
                for kind in names
            ).encode())

        with mock.patch.object(observer, "METRICS_URLS", ["a", "b", "c", "d"]):
            for kind in (*names, None):
                with mock.patch.object(observer, "urlopen", side_effect=[metrics(), metrics(), metrics(kind), metrics()]):
                    self.assertEqual(observer.pool_backlog(), 3 if kind else 0)
            for bad in (OSError(), io.BytesIO(b""), io.BytesIO(b"reth_transaction_pool_pending_pool_transactions 0\n"),
                        io.BytesIO(metrics().getvalue() + b"reth_transaction_pool_queued_pool_transactions 0\n")):
                with mock.patch.object(observer, "urlopen", side_effect=[metrics(), metrics(), bad, metrics()]):
                    self.assertIsNone(observer.pool_backlog())
        with mock.patch.object(observer, "METRICS_URLS", ["a", "b", "c", "c/"]):
            self.assertIsNone(observer.pool_backlog())

    def test_drain_waits_for_transactions_included_after_load_stops(self):
        blocks = {2: dict(seen=1, finalized=2, hashes=["a"]), 3: dict(seen=3, hashes=["b"])}
        self.assertFalse(observer.drain_complete(blocks, 2, 0))
        blocks[3]["finalized"] = 4
        blocks[4] = dict(seen=4, hashes=[])  # Empty blocks can keep arriving.
        self.assertFalse(observer.drain_complete(blocks, 2, None))
        self.assertFalse(observer.drain_complete(blocks, 2, 1))
        self.assertTrue(observer.drain_complete(blocks, 2, 0))
        blocks[5] = dict(finalized=5)  # The block fetcher is still behind.
        self.assertFalse(observer.drain_complete(blocks, 2, 0))

    def test_receipt_fetch_cannot_extend_the_finality_cutoff(self):
        obs = types.SimpleNamespace(lock=threading.Lock(), stop=threading.Event(), samples=[], heads=[],
                                    blocks={1: dict(seen=1, finalized=2), 2: dict(seen=3, finalized=5),
                                            3: dict(seen=6), 4: dict(seen=4)}, exited=[], errors=[])
        frozen = observer.freeze_observations(obs, 4)
        self.assertTrue(obs.stop.is_set())
        obs.blocks[4]["finalized"] = 7
        self.assertEqual(frozen.blocks, {1: dict(seen=1, finalized=2), 2: dict(seen=3), 4: dict(seen=4)})

    def test_generator_confirmation_wait_consumes_the_drain_budget(self):
        obs = types.SimpleNamespace(lock=threading.Lock(), blocks={1: dict(seen=1, finalized=2)})
        with mock.patch.object(observer.time, "time", return_value=130), \
                mock.patch.object(observer, "pool_backlog", return_value=0) as read:
            # The generator spent 30 seconds waiting for confirmations.
            self.assertEqual(observer.wait_for_drain(obs, 100, 10), (110, False, None))
            read.assert_not_called()
            self.assertEqual(observer.wait_for_drain(obs, 100, 150), (130, True, 0))
            read.assert_called_once()

    def test_pool_check_finishing_after_the_cutoff_cannot_mark_a_drain(self):
        obs = types.SimpleNamespace(lock=threading.Lock(), blocks={1: dict(seen=1, finalized=2)})
        with mock.patch.object(observer.time, "time", side_effect=[105, 111]), \
                mock.patch.object(observer, "pool_backlog", return_value=0):
            self.assertEqual(observer.wait_for_drain(obs, 100, 10), (110, False, None))


FILL = observer.TRADE_FILL_TOPIC


def with_methods(tmp):
    """The synthetic run with a method column: every 4th hash a SpotTake, the rest ETHTransfer;
    receipts mark every 10th ETHTransfer reverted, and SpotTakes fill makers 0xa and 0xb."""
    obs, log = synthetic(tmp)
    lines = log.read_text().splitlines()
    out, receipts = [lines[0] + ",method"], {}
    for i, line in enumerate(lines[1:]):
        h = line.split(",")[0]
        method = "SpotTake" if i % 4 == 0 else "ETHTransfer"
        out.append(f"{line},{method}")
        if h in ("0xfirst", "0xdead"):
            continue
        if method == "SpotTake":
            receipts[h] = dict(status=1, gas=137908, makers=["0xa", "0xb"])
        else:
            receipts[h] = dict(status=0 if i % 10 == 1 else 1, gas=21000, makers=[])
    log.write_text("\n".join(out) + "\n")
    return obs, log, receipts


class ObserverOutcomes(unittest.TestCase):
    def test_external_observer_needs_no_local_container_daemon(self):
        with mock.patch.dict(os.environ, DIESIS_FLEET="external"), \
                mock.patch.object(observer, "docker_socket", side_effect=FileNotFoundError):
            obs = observer.Observer()
            self.assertEqual(obs.containers, [])
            self.assertIn("exit detection", obs.errors[0])

    def metrics(self, drop_receipts=0):
        with tempfile.TemporaryDirectory() as tmp:
            obs, log, receipts = with_methods(tmp)
            for h in list(receipts)[40000:40000 + drop_receipts]:
                receipts.pop(h)
            return observer.window_metrics(obs, log, REPORT, 1000, 57, 7, 50000, receipts=receipts), receipts

    def test_finalized_tps_counts_successful_receipts_only(self):
        m, receipts = self.metrics()
        included = m["finalized_included_tps"] * m["window_s"]
        reverted = m["outcomes"]["finalized_reverted"]
        self.assertEqual(m["finalized_basis"], "successful")
        self.assertGreater(reverted, 0)
        self.assertAlmostEqual(m["finalized_tps"] * m["window_s"], included - reverted)
        self.assertEqual(m["outcomes"]["finalized_status_unknown"], 0)

    def test_per_type_success_latency_gas_and_fills(self):
        m, _ = self.metrics()
        take, transfer = m["per_type"]["SpotTake"], m["per_type"]["ETHTransfer"]
        self.assertEqual(take["finalized_reverted"], 0)
        self.assertGreater(transfer["finalized_reverted"], 0)
        self.assertEqual(take["gas_used_avg"], 137908)
        self.assertEqual(transfer["gas_used_avg"], 21000)
        self.assertEqual(take["fills"], {"2": take["finalized_successful"]})
        self.assertEqual(take["two_distinct_makers"], take["finalized_successful"])
        self.assertEqual(transfer["fills"], {"0": transfer["finalized_successful"]})
        self.assertEqual(take["submit_to_finalized_s"]["p50"], 3.0)
        shares = sum(t["share_of_successful"] for t in m["per_type"].values())
        self.assertAlmostEqual(shares, 1.0)
        # Reverted transfers leave the latency population and show as a share instead.
        self.assertGreater(m["reverted_share"], 0)
        self.assertLess(m["submit_to_finalized_s"]["n"], 91001)

    def test_missing_receipts_are_status_unknown_not_success(self):
        m, _ = self.metrics(drop_receipts=500)
        self.assertGreater(m["outcomes"]["finalized_status_unknown"], 0)
        self.assertAlmostEqual(
            m["finalized_tps"] * m["window_s"],
            m["finalized_included_tps"] * m["window_s"] - m["outcomes"]["finalized_reverted"]
            - m["outcomes"]["finalized_status_unknown"])

    def test_no_receipts_is_not_the_same_as_skipping_the_pass(self):
        obs = types.SimpleNamespace(lock=threading.Lock(), samples=[], exited=[], errors=[], heads=[], blocks={
            1: dict(seen=W0, finalized=W0 + 1, hashes=["other", "0xabc"]),
        })
        with tempfile.TemporaryDirectory() as tmp:
            log = Path(tmp) / "submit-log.csv"
            log.write_text(f"hash,submit_us,method\n0xabc,{int(W0 * 1e6)},SpotBatch\n")
            m = observer.window_metrics(obs, log, REPORT, 1000, 5, 0, 50000, receipts={}, orderbook_size=8)
        self.assertEqual(m["finalized_included_tps"], 0.2)
        self.assertEqual(m["finalized_basis"], "successful")
        self.assertEqual(m["finalized_tps"], 0)
        self.assertEqual(m["outcomes"]["finalized_status_unknown"], 1)
        self.assertIsNone(m["submit_to_receipt_s"]["p50"])
        self.assertIsNone(m["submit_to_finalized_s"]["p50"])
        self.assertEqual(m["per_type"]["SpotBatch"]["finalized_successful"], 0)
        self.assertEqual(m["orderbook"]["actions_finalized_successful"], 0)
        self.assertTrue(m["invalid_reasons"])

    def test_agreement_requires_four_valid_matching_responses_at_the_right_heights(self):
        obs = types.SimpleNamespace(lock=threading.Lock(), blocks={1: dict(finalized=W0)})
        urls = ["a", "b", "c", "d"]
        digest = "0x" + "21" * 32

        def check(reply, head_hash=lambda _: digest):
            def read(url, method, params):
                if params[0] == "finalized":
                    return dict(number="0x1", hash=head_hash(url))
                if reply is None:
                    raise RuntimeError("same error")
                return reply(url)

            with mock.patch.object(observer, "rpc", read), mock.patch.object(observer, "RPC_URLS", urls):
                return observer.agreement(obs, W0, W0 + 1)

        self.assertFalse(check(None)["agree"])
        self.assertFalse(check(lambda u: dict(number="0x1", hash=None))["agree"])
        self.assertFalse(check(lambda u: dict(number="0x2", hash=digest))["agree"])
        self.assertFalse(check(lambda u: dict(number="0x1", hash="0x" + "23" * 32 if u == "a" else digest))["agree"])
        self.assertTrue(check(lambda u: dict(number="0x1", hash=digest))["agree"])
        self.assertFalse(check(lambda u: dict(number="0x1", hash=digest),
                               lambda u: digest if u == "a" else "0x" + "23" * 32)["agree"])
        self.assertFalse(check(lambda u: dict(number="0x1", hash=digest),
                               lambda u: "0x" + "23" * 32)["agree"])
        obs.blocks[1]["block_hash"] = "0x" + "25" * 32
        self.assertFalse(check(lambda u: dict(number="0x1", hash=digest))["agree"])
        obs.blocks[1]["block_hash"] = digest
        urls[3] = urls[0]
        self.assertFalse(check(lambda u: dict(number="0x1", hash=digest))["agree"])

    def test_one_receipt_pass_feeds_every_success_and_revert_count(self):
        # The post-drain receipt read is the run's only success/revert accounting: no second
        # window pass over a different block set, and the summary prints the same counts.
        self.assertFalse(hasattr(observer, "reverted_receipts"))
        m, _ = self.metrics()
        self.assertNotIn("receipts", m)
        out = io.StringIO()
        with contextlib.redirect_stdout(out):
            observer.print_summary(m)
        o = m["outcomes"]
        self.assertIn(f"succeeded {o['finalized_successful']}  reverted {o['finalized_reverted']}", out.getvalue())

    def test_takers_short_of_two_distinct_makers_invalidate_the_run(self):
        m, _ = self.metrics()
        take = m["per_type"]["SpotTake"]
        self.assertEqual(m["taker_fills"], dict(successful=take["finalized_successful"],
                                                two_distinct_makers=take["finalized_successful"],
                                                fills={"2": take["finalized_successful"]}, valid=True))
        self.assertEqual(m["invalid_reasons"], [])
        with tempfile.TemporaryDirectory() as tmp:
            obs, log, receipts = with_methods(tmp)
            takers = [h for h, r in receipts.items() if r["makers"]]
            short = takers[len(takers) // 2:len(takers) // 2 + 3]  # inside the window
            receipts[short[0]] = dict(receipts[short[0]], makers=["0xa"])
            receipts[short[1]] = dict(receipts[short[1]], makers=["0xa", "0xa"])
            receipts[short[2]] = dict(receipts[short[2]], makers=[])
            bad = observer.window_metrics(obs, log, REPORT, 1000, 57, 7, 50000, receipts=receipts)
        fills = bad["taker_fills"]
        self.assertFalse(fills["valid"])
        self.assertEqual(fills["successful"] - fills["two_distinct_makers"], 3)
        self.assertEqual(fills["fills"]["1"], 1)
        self.assertEqual(fills["fills"]["0"], 1)
        self.assertEqual(len(bad["invalid_reasons"]), 1)
        self.assertIn("3 of", bad["invalid_reasons"][0])
        out = io.StringIO()
        with contextlib.redirect_stdout(out):
            observer.print_summary(bad)
        self.assertIn("INVALID", out.getvalue())
        self.assertIn("Taker fills:", out.getvalue())

    def test_two_column_log_without_receipts_keeps_the_included_basis(self):
        with tempfile.TemporaryDirectory() as tmp:
            obs, log = synthetic(tmp)
            m = observer.window_metrics(obs, log, REPORT, 1000, 57, 7, 50000)
        self.assertEqual(m["finalized_basis"], "included")
        self.assertEqual(set(m["per_type"]), {"unknown"})

    def test_receipt_parse_reads_status_gas_and_distinct_makers(self):
        book = observer.SPOT_BOOK.lower()
        raw = [dict(transactionHash="0x01", status="0x1", gasUsed="0x21aa4", logs=[
                    dict(address=book, topics=[FILL, "0xm", "0xmaker1", "0xt"]),
                    dict(address=book, topics=[FILL, "0xm", "0xmaker2", "0xt"]),
                    dict(address=book, topics=["0xother", "0xm", "0xmaker3", "0xt"])]),
               dict(transactionHash="0x02", status="0x0", gasUsed="0x5208", logs=[])]
        parsed = observer.parse_receipts(raw)
        self.assertEqual(parsed["0x01"], dict(status=1, gas=137892, makers=["0xmaker1", "0xmaker2"]))
        self.assertEqual(parsed["0x02"], dict(status=0, gas=21000, makers=[]))


class OrderBookMetrics(unittest.TestCase):
    @staticmethod
    def outcome(index, accepted, address=observer.SPOT_BOOK):
        topic = observer.ACTION_ACCEPTED_TOPIC if accepted else observer.ACTION_REJECTED_TOPIC
        data = f"0x{1:064x}{2:064x}{index + 1:064x}" + ("" if accepted else "00" * 32)
        return dict(address=address, data=data,
                    topics=[topic, f"0x{index + 1:032x}{0:032x}", f"0x{index:064x}", f"0x{3:064x}"])

    def test_observer_failure_preserves_previous_result_for_all_diesis_mixes(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            target = root / "target"
            (target / "release").mkdir(parents=True)
            metadata = shlex.quote(json.dumps({"target_directory": str(target)}))
            for filename, script in {
                "cargo": f'printf "%s\\n" {metadata}',
                "curl": """echo '{"result":"0x1"}'""",
                "target/release/evm-benchmark": 'exit 0',
                "python3": (
                    'case "$1" in\n'
                    '  */diesis-observer.py) exit 19 ;;\n'
                    '  */fleet.py) exit 0 ;;\n'
                    'esac\n'
                    f'exec {shlex.quote(sys.executable)} "$@"'
                ),
            }.items():
                cmd = root / filename
                cmd.write_text("#!/bin/sh\n" + script + "\n")
                cmd.chmod(0o755)
            previous = root / "previous"
            previous.mkdir()
            (root / "latest").symlink_to(previous)
            env = dict(os.environ, PATH=f"{root}:{os.environ['PATH']}", DIESIS_FLEET="external",
                       BENCH_BLOCK_ADVANCE_TIMEOUT_SECS="0", BENCH_RESULTS_BASE=str(root),
                       BENCH_DIESIS_OBSERVE="true", BENCH_PROMETHEUS_CAPTURE="false",
                       DIESIS_RPC="http://127.0.0.1:1", DIESIS_CHAIN_ID="19803")
            for mix in ("default", "orderbook-batch", "orderbook-batch-seeded"):
                run = subprocess.run(
                    ["bash", str(ROOT / "bench-targets/scripts/bench.sh"), "--chain", "diesis",
                     "--mode", "sustained", "--mix", mix, "--out", str(root / mix)],
                    env=env, capture_output=True, text=True, timeout=12,
                )
                self.assertEqual(run.returncode, 19, run.stdout + run.stderr)
                self.assertEqual((root / "latest").resolve(), previous)

    def test_batch_taker_requires_two_distinct_fills_per_accepted_order(self):
        oid = f"0x{1:064x}"
        accepted = self.outcome(0, True)
        def fill(maker):
            return dict(address=observer.SPOT_BOOK,
                        topics=[observer.TRADE_FILL_TOPIC, f"0x{3:064x}", "0x" + maker * 64, oid])

        def measure(*fills):
            raw = [dict(transactionHash="take", blockHash="0xabc", status="0x1", gasUsed="0x1",
                        logs=[accepted, *fills])]
            with self.assertRaises(ValueError):
                observer.parse_receipts(raw, orderbook=True, block_hash="0xdef")
            parsed = observer.parse_receipts(raw, orderbook=True, block_hash="0xabc")
            return observer.orderbook_metrics(["take"], {"take": "SpotBatchTake"}, parsed, 1, 1, 1)

        self.assertEqual(measure(fill("a"), fill("b"))["actions_accepted"], 1)
        for bad in [measure(), measure(fill("a")), measure(fill("a"), fill("a"))]:
            self.assertEqual(bad["actions_accepted"], 0)
            self.assertEqual(bad["finalized_transactions_with_unknown_outcomes"], 1)
        accepted["topics"][1] = self.outcome(1, True)["topics"][1]
        self.assertEqual(measure(fill("a"), fill("b"))["actions_accepted"], 0)
        accepted = self.outcome(0, True)
        accepted["data"] = "0x"
        self.assertEqual(measure(fill("a"), fill("b"))["actions_accepted"], 0)

    def test_rejected_placement_and_following_cancel_do_not_count_as_success(self):
        receipts = {h: dict(status=1, action_outcomes={0: False}) for h in ("place", "cancel")}
        methods = dict.fromkeys(receipts, "SpotBatch")
        metrics = observer.orderbook_metrics(["place", "cancel"], methods, receipts, 2, 1, 1)
        self.assertEqual(metrics["actions_rpc_accepted"], 2)
        self.assertEqual(metrics["actions_executed"], 2)
        self.assertEqual(metrics["actions_rejected"], 2)
        self.assertEqual(metrics["finalized_actions_per_second"], 0)

    def test_batch_counts_only_finalized_benchmark_receipt_outcomes(self):
        log = self.outcome

        def receipt(h, status, logs=()):
            return dict(transactionHash=h, status=hex(status), gasUsed="0x5208", logs=logs)

        receipts = observer.parse_receipts([
            receipt("good", 1, [log(0, True), log(1, False), log(2, True, "0x123")]),
            receipt("duplicate", 1, [log(0, True), log(0, True)]),
            receipt("incomplete", 1, [log(0, True)]),
            receipt("revert", 0),
            receipt("late", 1, [log(0, True), log(1, True)]),
        ], orderbook=True)
        methods = dict.fromkeys(["good", "duplicate", "incomplete", "revert", "missing", "late"], "SpotBatch")
        metrics = observer.orderbook_metrics(
            ["good", "duplicate", "incomplete", "revert", "missing", "unrelated"],
            methods, receipts, attempted=10, size=2, window=5,
        )
        self.assertEqual(metrics, dict(
            actions_offered=20, actions_accepted=1, actions_rejected=1,
            actions_rpc_accepted=12, actions_executed=4, actions_successful=3,
            actions_failed=1, actions_finalized_successful=1,
            finalized_actions_per_second=0.2, finalized_transactions_per_second=1,
            finalized_transactions_with_unknown_outcomes=3, finalized_reverted_batches=1,
        ))

    def test_direct_counts_status_once_per_action_in_the_finalized_window(self):
        obs = types.SimpleNamespace(lock=threading.Lock(), samples=[], exited=[], errors=[], heads=[], blocks={
            1: dict(seen=W0, finalized=W0 + 1, hashes=["early"]),
            2: dict(seen=W0 + 2, finalized=W0 + 3, hashes=["take", "cancel", "foreign"]),
            3: dict(seen=W0 + 4, finalized=W0 + 6, hashes=["late"]),
        })
        receipts = {
            "take": dict(status=1, gas=151408, makers=["maker1", "maker2"]),
            "cancel": dict(status=0, gas=24288, makers=[]),
            "foreign": dict(status=1, gas=21000, makers=[]),
        }
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "submit-log.csv"
            path.write_text("hash,submit_us,method\n" + "".join(
                f"{h},{int(W0 * 1e6)},{m}\n"
                for h, m in [("early", "SpotPlace"), ("take", "SpotTake"),
                             ("cancel", "SpotCancel"), ("late", "SpotPlace")]
            ))
            args = (obs, path, REPORT, 1000, 5, 2, 50000)
            original = observer.window_metrics(*args, receipts=receipts)
            updated = observer.window_metrics(*args, receipts=receipts, orderbook_size=1)
        metrics = updated.pop("orderbook")
        self.assertEqual(updated, original)
        self.assertEqual(metrics["actions_offered"], updated["attempted"])
        self.assertEqual(metrics["actions_accepted"], 1)
        self.assertEqual(metrics["actions_rejected"], 1)
        self.assertEqual(metrics["finalized_actions_per_second"], 1 / 3)
        self.assertEqual(updated["finalized_tps"], 1 / 3)
        self.assertNotIn("unknown", updated["per_type"])
        self.assertEqual(metrics["finalized_transactions_per_second"], 2 / 3)

    @staticmethod
    def _v3_scalar(value):
        if value == 0:
            return b"\x00"
        if value < 0x80:
            return bytes([value])
        raw = value.to_bytes((value.bit_length() + 7) // 8, "big")
        return bytes([0x80 + len(raw)]) + raw

    @classmethod
    def _v3_place_body(cls, order_id, price, placed, client_id=0, matched=False, resting=None, effects=()):
        out = (cls._v3_scalar(order_id) + cls._v3_scalar(price)
               + cls._v3_scalar(placed) + cls._v3_scalar(client_id))
        if matched:
            out += cls._v3_scalar(0 if resting is None else resting)
            out += cls._v3_scalar(len(effects))
            for eff in effects:
                out += eff
        return out

    @classmethod
    def _v3_cancel_body(cls, order_id, price, cancelled):
        return cls._v3_scalar(order_id) + cls._v3_scalar(price) + cls._v3_scalar(cancelled)

    @classmethod
    def _v3_fill_effect(cls, maker_addr, maker_oid, price, lots, maker_rem, maker_fee=0, taker_fee=0):
        return (b"\x00" + maker_addr + cls._v3_scalar(maker_oid) + cls._v3_scalar(price)
                + cls._v3_scalar(lots) + cls._v3_scalar(maker_rem)
                + cls._v3_scalar(maker_fee) + cls._v3_scalar(taker_fee))

    @classmethod
    def _v3_expired_effect(cls, maker_addr, maker_oid, price, lots):
        return (b"\x01" + maker_addr + cls._v3_scalar(maker_oid)
                + cls._v3_scalar(price) + cls._v3_scalar(lots))

    @staticmethod
    def _v3_log(markets, outcome_bytes_list, principal=b"\x11" * 20, version=1,
                result_hash=b"\x33" * 32, topics=None, extra=b""):
        payload = (bytes([version]) + result_hash + bytes([len(markets)])
                   + len(outcome_bytes_list).to_bytes(2, "big")
                   + b"".join(markets) + b"".join(outcome_bytes_list) + extra)
        if topics is None:
            topics = [observer.COMPACT_BATCH_LOG_V3_TOPIC, "0x" + ("00" * 12) + principal.hex()]
        return dict(address=observer.SPOT_BOOK, topics=topics, data="0x" + payload.hex())

    @staticmethod
    def _compact_v2_log(entries, extra_byte=b"", topics=None):
        # entries: list of (tag, reason, value_bytes32)
        payload = b"\xaa" * 32 + b"\xbb" * 20 + len(entries).to_bytes(2, "big")
        for tag, reason, value in entries:
            payload += bytes([tag]) + reason.to_bytes(2, "big") + value
        payload += extra_byte
        if topics is None:
            topics = [observer.BATCH_OUTCOME_V2_TOPIC]
        return dict(address=observer.SPOT_BOOK, topics=topics, data="0x" + payload.hex())

    def test_compact_v2_batch_outcome_log_decodes_raw_and_rejects_invalid(self):
        oid1 = (101).to_bytes(32, "big")
        oid2 = (102).to_bytes(32, "big")

        def fill(maker_byte, oid_bytes):
            return dict(address=observer.SPOT_BOOK,
                        topics=[observer.TRADE_FILL_TOPIC, f"0x{3:064x}", "0x" + maker_byte * 64, "0x" + oid_bytes.hex()])

        raw_receipts = [
            dict(transactionHash="v2raw", status="0x1", gasUsed="0x5208", logs=[
                self._compact_v2_log([(1, 0, oid1), (3, 7, b"\x00" * 32)]),
            ]),
            dict(transactionHash="v2take", status="0x1", gasUsed="0x5208", logs=[
                self._compact_v2_log([(1, 0, oid1), (1, 0, oid2)]),
                fill("a", oid1), fill("b", oid1), fill("c", oid2), fill("d", oid2),
            ]),
            dict(transactionHash="v2badreason", status="0x1", gasUsed="0x5208", logs=[
                self._compact_v2_log([(1, 0, oid1), (3, 0x0016, b"\x00" * 32)]),
            ]),
            dict(transactionHash="v2badtopic", status="0x1", gasUsed="0x5208", logs=[
                self._compact_v2_log([(1, 0, oid1), (3, 0, b"\x00" * 32)],
                                     topics=[observer.BATCH_OUTCOME_V2_TOPIC, "0x" + "00" * 32]),
            ]),
            dict(transactionHash="v2padded", status="0x1", gasUsed="0x5208", logs=[
                self._compact_v2_log([(1, 0, oid1), (3, 0, b"\x00" * 32)], extra_byte=b"\x00"),
            ]),
            dict(transactionHash="v2mixed", status="0x1", gasUsed="0x5208", logs=[
                self._compact_v2_log([(1, 0, oid1), (3, 0, b"\x00" * 32)]),
                self.outcome(0, True),
            ]),
        ]
        parsed = observer.parse_receipts(raw_receipts, orderbook=True)
        self.assertEqual(parsed["v2raw"]["action_outcomes"], {0: True, 1: False})
        self.assertEqual(parsed["v2take"]["action_outcomes"], {0: True, 1: True})
        self.assertTrue(parsed["v2take"]["complete_takers"])
        self.assertIsNone(parsed["v2badreason"]["action_outcomes"])
        self.assertIsNone(parsed["v2badtopic"]["action_outcomes"])
        self.assertIsNone(parsed["v2padded"]["action_outcomes"])
        self.assertIsNone(parsed["v2mixed"]["action_outcomes"])

        methods = dict(
            v2raw="SpotBatch",
            v2take="SpotBatchTake",
            v2badreason="SpotBatch",
            v2badtopic="SpotBatch",
            v2padded="SpotBatch",
            v2mixed="SpotBatch",
        )
        metrics = observer.orderbook_metrics(list(methods), methods, parsed, attempted=6, size=2, window=2)
        self.assertEqual(metrics["actions_accepted"], 3)
        self.assertEqual(metrics["actions_rejected"], 1)
        self.assertEqual(metrics["finalized_transactions_with_unknown_outcomes"], 4)

    def test_compact_v3_canonical_byte_vectors_and_negative_cases(self):
        market_a = b"\xa1" * 32
        market_b = b"\xb2" * 32
        maker = b"\x22" * 20
        principal = b"\x11" * 20

        # 1. Exact frozen resting-place vector from diesis-exchange-wire compact_batch_v3/tests.rs:
        # head=0x01 (tag=1, buy, on-book, unmatched), market=0, order=200 (0x81 c8), price=100, lots=10, client=0
        frozen_place = bytes([0x01, 0, 0x81, 200, 100, 10, 0])
        frozen_log = self._v3_log([market_a], [frozen_place], principal=principal)
        self.assertEqual(
            bytes.fromhex(frozen_log["data"][2:]),
            b"\x01" + b"\x33" * 32 + b"\x01\x00\x01" + market_a + frozen_place,
        )

        # 2. Mixed batch covering resting place, matched place (2 exhausting fills + expired maker),
        # cancel (tag 3), off-book cancel (tag 2), cancel-replace (tag 4), and rejections
        # (both context_is_market=1 and context_is_market=0).
        matched_place = (
            bytes([0x01 | 0x10 | 0x40, 0])  # tag=1, sell, matched
            + self._v3_place_body(
                order_id=300,
                price=99,
                placed=6,
                client_id=0x7c,
                matched=True,
                resting=0,
                effects=[
                    self._v3_fill_effect(maker, 3, 99, 4, maker_rem=0, maker_fee=0, taker_fee=495),
                    self._v3_expired_effect(principal, 4, 98, 7),
                    self._v3_fill_effect(maker, 5, 99, 2, maker_rem=1, maker_fee=0, taker_fee=200),
                ],
            )
        )
        cancel_client = bytes([0x03 | 0x10, 1]) + self._v3_cancel_body(9, 101, 6)
        cancel_offbook = bytes([0x02 | 0x20, 1]) + self._v3_cancel_body(10, 101, 6)
        cancel_replace = (
            bytes([0x04 | 0x20, 0, 0x01])  # tag=4, new off_book, leg: cancelled sell on-book
            + self._v3_cancel_body(200, 100, 10)
            + self._v3_place_body(order_id=301, price=100, placed=10)
        )
        rej_market_ctx = bytes([0x01 | 0x08 | 0x10, 1]) + (8).to_bytes(2, "big")
        rej_explicit_ctx = bytes([0x03 | 0x08, 0]) + (6).to_bytes(2, "big") + self._v3_scalar(999)

        mixed_log = self._v3_log(
            [market_a, market_b],
            [frozen_place, matched_place, cancel_client, cancel_offbook,
             cancel_replace, rej_market_ctx, rej_explicit_ctx],
            principal=principal,
        )

        # 3. Complete 2-action SpotBatchTake (each taker fills 2 distinct makers exhaustively).
        taker1 = bytes([0x01 | 0x40, 0]) + self._v3_place_body(
            order_id=501, price=105, placed=2, matched=True, resting=0,
            effects=[
                self._v3_fill_effect(maker, 11, 101, 1, maker_rem=0),
                self._v3_fill_effect(maker, 12, 102, 1, maker_rem=0),
            ],
        )
        taker2 = bytes([0x01 | 0x10 | 0x40, 0]) + self._v3_place_body(
            order_id=502, price=95, placed=2, matched=True, resting=0,
            effects=[
                self._v3_fill_effect(maker, 13, 99, 1, maker_rem=0),
                self._v3_fill_effect(maker, 14, 98, 1, maker_rem=0),
            ],
        )
        take_log = self._v3_log([market_a], [taker1, taker2], principal=principal)

        # Negative / malformed V3 cases:
        # a) Non-exhausting fill (maker_remaining > 0 AND taker unfilled > 0)
        non_exhausting = bytes([0x01 | 0x40, 0]) + self._v3_place_body(
            order_id=601, price=100, placed=10, matched=True, resting=0,
            effects=[self._v3_fill_effect(maker, 21, 100, 4, maker_rem=2)],
        )
        # b) Wrong topic count (1 instead of 2)
        bad_topic_count = self._v3_log([market_a], [frozen_place], topics=[observer.COMPACT_BATCH_LOG_V3_TOPIC])
        # c) Dirty principal topic padding (nonzero top 12 bytes)
        dirty_principal = self._v3_log(
            [market_a], [frozen_place],
            topics=[observer.COMPACT_BATCH_LOG_V3_TOPIC, "0x" + "01" * 32],
        )
        # d) Unknown / reserved head bit 0x80
        reserved_head = self._v3_log([market_a], [bytes([0x81, 0, 0x81, 200, 100, 10, 0])])
        # e) Non-canonical scalar (0x81 0x7f instead of 0x7f for order_id=127)
        noncanon_scalar = self._v3_log([market_a], [bytes([0x01, 0, 0x81, 0x7f, 100, 10, 0])])
        # f) Non-canonical rejection context (explicit context equals market_table[idx])
        noncanon_ctx = self._v3_log(
            [market_a],
            [bytes([0x01 | 0x08, 0]) + (8).to_bytes(2, "big") + self._v3_scalar(int.from_bytes(market_a, "big"))],
        )
        # g) Invalid ReasonCodeV2 (0x0016 out of 1..=21)
        bad_reason = self._v3_log([market_a], [bytes([0x01 | 0x08 | 0x10, 0]) + (0x0016).to_bytes(2, "big")])
        # h) Out-of-range market index
        bad_mkt_idx = self._v3_log([market_a], [bytes([0x01, 1, 0x81, 200, 100, 10, 0])])
        # i) Trailing byte
        trailing_byte = self._v3_log([market_a], [frozen_place], extra=b"\x00")
        # j) Unused market table entry
        unused_mkt = self._v3_log([market_a, market_b], [frozen_place])
        # j2) Out-of-order market table first-use ([1, 0] instead of canonical [0, 1])
        place_mkt1 = bytes([0x01, 1, 0x81, 200, 100, 10, 0])
        place_mkt0 = bytes([0x01, 0, 0x81, 201, 100, 10, 0])
        out_of_order_mkt = self._v3_log([market_a, market_b], [place_mkt1, place_mkt0])
        # k) Mixed V3 + legacy fill log (P2-3)
        legacy_fill = dict(
            address=observer.SPOT_BOOK,
            topics=[observer.TRADE_FILL_TOPIC, "0x" + market_a.hex(), f"0x{11:064x}", f"0x{501:064x}"],
            data="0x" + "00" * 160,
        )
        # l) Mixed V3 + legacy L3 mutation log (P2-3)
        legacy_l3 = dict(
            address=observer.SPOT_BOOK,
            topics=[observer.L3_MUTATION_TOPIC, "0x" + market_a.hex(), f"0x{200:064x}", "0x" + "00" * 12 + principal.hex()],
            data="0x" + "00" * 160,
        )

        raw_receipts = [
            dict(transactionHash="v3frozen", status="0x1", gasUsed="0x5208", logs=[frozen_log]),
            dict(transactionHash="v3mixed_ok", status="0x1", gasUsed="0x5208", logs=[mixed_log]),
            dict(transactionHash="v3take_ok", status="0x1", gasUsed="0x5208", logs=[take_log]),
            dict(transactionHash="v3nonexhaust", status="0x1", gasUsed="0x5208",
                 logs=[self._v3_log([market_a], [non_exhausting])]),
            dict(transactionHash="v3badtopics", status="0x1", gasUsed="0x5208", logs=[bad_topic_count]),
            dict(transactionHash="v3dirtyprin", status="0x1", gasUsed="0x5208", logs=[dirty_principal]),
            dict(transactionHash="v3reshead", status="0x1", gasUsed="0x5208", logs=[reserved_head]),
            dict(transactionHash="v3badscalar", status="0x1", gasUsed="0x5208", logs=[noncanon_scalar]),
            dict(transactionHash="v3badctx", status="0x1", gasUsed="0x5208", logs=[noncanon_ctx]),
            dict(transactionHash="v3badreason", status="0x1", gasUsed="0x5208", logs=[bad_reason]),
            dict(transactionHash="v3badmkt", status="0x1", gasUsed="0x5208", logs=[bad_mkt_idx]),
            dict(transactionHash="v3trailing", status="0x1", gasUsed="0x5208", logs=[trailing_byte]),
            dict(transactionHash="v3unusedmkt", status="0x1", gasUsed="0x5208", logs=[unused_mkt]),
            dict(transactionHash="v3badmktord", status="0x1", gasUsed="0x5208", logs=[out_of_order_mkt]),
            dict(transactionHash="v3mixfill", status="0x1", gasUsed="0x5208", logs=[take_log, legacy_fill]),
            dict(transactionHash="v3mixl3", status="0x1", gasUsed="0x5208", logs=[frozen_log, legacy_l3]),
            dict(transactionHash="v3mixleg", status="0x1", gasUsed="0x5208", logs=[frozen_log, self.outcome(0, True)]),
            dict(transactionHash="v3dup", status="0x1", gasUsed="0x5208", logs=[frozen_log, frozen_log]),
        ]

        parsed = observer.parse_receipts(raw_receipts, orderbook=True)
        self.assertEqual(parsed["v3frozen"]["action_outcomes"], {0: True})
        self.assertEqual(parsed["v3mixed_ok"]["action_outcomes"],
                         {0: True, 1: True, 2: True, 3: True, 4: True, 5: False, 6: False})
        self.assertEqual(parsed["v3mixed_ok"]["makers"], [f"0x{3:064x}", f"0x{5:064x}"])
        self.assertEqual(parsed["v3take_ok"]["action_outcomes"], {0: True, 1: True})
        self.assertTrue(parsed["v3take_ok"]["complete_takers"])
        self.assertEqual(parsed["v3take_ok"]["makers"],
                         [f"0x{11:064x}", f"0x{12:064x}", f"0x{13:064x}", f"0x{14:064x}"])

        for bad_hash in (
            "v3nonexhaust", "v3badtopics", "v3dirtyprin", "v3reshead", "v3badscalar",
            "v3badctx", "v3badreason", "v3badmkt", "v3trailing", "v3unusedmkt", "v3badmktord",
            "v3mixfill", "v3mixl3", "v3mixleg", "v3dup",
        ):
            self.assertIsNone(parsed[bad_hash]["action_outcomes"], f"{bad_hash} must be rejected")
            self.assertFalse(parsed[bad_hash]["complete_takers"], f"{bad_hash} complete_takers must be False")

        # End-to-end orderbook_metrics integration on V3 takers + rejected malformed batch.
        methods = dict(v3take_ok="SpotBatchTake", v3mixfill="SpotBatchTake")
        metrics = observer.orderbook_metrics(list(methods), methods, parsed, attempted=2, size=2, window=2)
        self.assertEqual(metrics["actions_accepted"], 2)
        self.assertEqual(metrics["actions_rejected"], 0)
        self.assertEqual(metrics["finalized_transactions_with_unknown_outcomes"], 1)
        self.assertAlmostEqual(metrics["finalized_actions_per_second"], 1.0)


class Fleet(unittest.TestCase):
    def test_profiles_exist_and_capped_is_the_run_rule(self):
        capped = fleet.read_profile("capped")
        self.assertEqual((capped["FLEET_CPUS"], capped["FLEET_MEMORY"], capped["FLEET_PIN_CPUS"]), ("2", "4g", "true"))
        uncapped = fleet.read_profile("uncapped")
        self.assertNotIn("FLEET_CPUS", uncapped)
        self.assertEqual(uncapped["DIESIS_SELECTED_ENCODED_WORK_BYTES"], "17179869184")

    def test_env_precedence_and_no_ambient_injection(self):
        env = fleet.merged_env({"FLEET_CPUS": "2", "DIESIS_A": "profile", "DIESIS_B": "profile"},
                               {"E2E_MIN_ROUND_DELAY": "20ms", "DIESIS_CARGO_TARGET_DIR": "/scratch",
                                "DIESIS_B": "ambient", "BENCH_DIESIS_ENV": "DIESIS_B=explicit RAYON_NUM_THREADS=4",
                                "PATH": "/bin"})
        self.assertEqual(env, {"DIESIS_A": "profile", "DIESIS_B": "explicit", "DIESIS_MIN_ROUND_DELAY": "20ms",
                               "RAYON_NUM_THREADS": "4"})
        with self.assertRaises(SystemExit):
            fleet.merged_env({}, {"BENCH_DIESIS_ENV": "PATH=/tmp"})

    def test_patch_limits_ports_and_scope(self):
        node = lambda: dict(image="x", build={}, environment={"DIESIS_A": "1"},
                            ports=[dict(target=8545, published="18545")],
                            volumes=[dict(type="volume", source="data")])
        rendered = dict(services={**{n: node() for n in fleet.NODES}, "prometheus": dict(ports=[]),
                                  "node-filter": node(), "test-runner": {}},
                        networks={"n": {}}, volumes={"data": {}, "unused": {}})
        c = fleet.patch(rendered, "sha256:abc", {"DIESIS_A": "2"}, {"FLEET_CPUS": "2", "FLEET_MEMORY": "4g",
                                                                     "FLEET_PIN_CPUS": "true"})
        self.assertEqual(sorted(c["services"]), sorted(fleet.NODES + ["prometheus"]))
        n4 = c["services"]["node-4"]
        self.assertEqual((n4["cpus"], n4["cpuset"], n4["mem_limit"], n4["image"]), (2.0, "6-7", "4g", "sha256:abc"))
        self.assertEqual(n4["environment"]["DIESIS_A"], "2")
        self.assertEqual(n4["ports"][0]["host_ip"], "127.0.0.1")
        self.assertNotIn("build", n4)
        self.assertEqual(c["volumes"], {"data": {"name": "diesis-bench_data"}})
        self.assertEqual(c["networks"], {"n": {"name": "diesis-bench_n"}})
        free = fleet.patch(json.loads(json.dumps(rendered)), "sha256:abc", {}, {})
        self.assertNotIn("cpus", free["services"]["node-1"])
        beside = fleet.patch(json.loads(json.dumps(rendered)), "sha256:abc", {}, {"FLEET_CPUS": "2", "FLEET_PIN_CPUS": "true"},
                             cpu_base=4)
        self.assertEqual([beside["services"][n]["cpuset"] for n in fleet.NODES], ["4-5", "6-7", "8-9", "10-11"])

    def test_data_roots_give_each_validator_its_own_filesystem(self):
        self.assertIsNone(fleet.data_roots({}))
        for bad in ("/a,/b", "/a,/b,/c,/a", "a,/b,/c,/d"):
            with self.assertRaises(SystemExit):
                fleet.data_roots({"BENCH_DIESIS_DATA_ROOTS": bad})
        with tempfile.TemporaryDirectory() as temp:
            roots = fleet.data_roots({"BENCH_DIESIS_DATA_ROOTS": ",".join(f"{temp}/d{i}" for i in range(4))})
            node = lambda i: dict(volumes=[dict(type="volume", source=f"data-{i}"), dict(type="bind", source="/x")])
            services = {n: node(i) for i, n in enumerate(fleet.NODES)}
            volumes = {f"data-{i}": dict(name=f"p_data-{i}") for i in range(4)} | {"prometheus": dict(name="p_prom")}
            compose = dict(services=services, volumes=volumes)
            fleet.place_volumes(services, volumes, roots)
            self.assertEqual(volumes["data-2"], dict(name="p_data-2", driver="local", driver_opts=dict(
                type="none", o="bind", device=f"{temp}/d2/data-2")))
            self.assertEqual(volumes["prometheus"], dict(name="p_prom"))
            fleet.prepare_data_directories(compose, fresh=True)
            Path(temp, "d1", "data-1", "old").touch()
            fleet.prepare_data_directories(compose, fresh=False)
            with self.assertRaises(SystemExit):
                fleet.prepare_data_directories(compose, fresh=True)
            shared = {n: dict(volumes=[dict(type="volume", source="data")]) for n in fleet.NODES}
            with self.assertRaises(SystemExit):
                fleet.place_volumes(shared, {"data": {}}, roots)

    def test_file_log_filter_is_set_on_validators_only_when_chosen(self):
        node = lambda: dict(image="x", environment={}, command=["node", "--http", "--log.file.filter=debug"])
        rendered = lambda: dict(services={**{n: node() for n in fleet.NODES}, "prometheus": dict(ports=[])},
                                networks={}, volumes={})
        c = fleet.patch(rendered(), "sha256:abc", {}, {}, file_log_filter="info")
        for n in fleet.NODES:
            self.assertEqual(c["services"][n]["command"], ["node", "--http", "--log.file.filter=info"])
            self.assertNotIn("FLEET_FILE_LOG_FILTER", c["services"][n]["environment"])
        # Unchosen: the rendered command, so reth's own default (debug) applies.
        c = fleet.patch(rendered(), "sha256:abc", {}, {})
        self.assertEqual(c["services"]["node-1"]["command"], ["node", "--http", "--log.file.filter=debug"])

    def test_file_log_filter_comes_from_the_override_then_the_profile(self):
        self.assertEqual(fleet.read_profile("capped").get("FLEET_FILE_LOG_FILTER"), "info")
        self.assertEqual(fleet.read_profile("uncapped").get("FLEET_FILE_LOG_FILTER"), "info")
        self.assertEqual(fleet.file_log_filter({"FLEET_FILE_LOG_FILTER": "info"}, {}), "info")
        self.assertEqual(fleet.file_log_filter({"FLEET_FILE_LOG_FILTER": "info"},
                                               {"BENCH_DIESIS_FILE_LOG_FILTER": "debug"}), "debug")
        self.assertIsNone(fleet.file_log_filter({}, {}))
        self.assertEqual(fleet.file_log_filter_record(None), dict(file_log_filter="debug", file_log_filter_source="reth default"))
        self.assertEqual(fleet.file_log_filter_record("info"), dict(file_log_filter="info", file_log_filter_source="fleet"))
        with self.assertRaises(SystemExit):
            fleet.file_log_filter({}, {"BENCH_DIESIS_FILE_LOG_FILTER": "info --http"})

    def test_cpu_base_keeps_a_lone_fleet_on_0_to_7(self):
        self.assertEqual(fleet.cpuset_cpus("0-1,4"), {0, 1, 4})
        self.assertEqual(fleet.cpuset_cpus(""), set())
        self.assertEqual(fleet.choose_cpu_base(set(), 12, 8), 0)
        self.assertEqual(fleet.choose_cpu_base(set(range(8)), 12, 8), 4)
        self.assertEqual(fleet.choose_cpu_base(set(range(4, 12)), 12, 8), 0)
        self.assertEqual(fleet.choose_cpu_base(set(range(8)), 8, 8), 0)
        self.assertEqual(fleet.choose_cpu_base(set(range(8)), 16, 8), 8)
        lines = "\n".join(["sha256:aa\tcapped\t/capped-node-1\t0-1", "sha256:aa\tcapped\t/capped-node-4\t6-7",
                           "sha256:aa\tuncapped\t/uncapped-node-1\t", "sha256:cc\tother\t/x\t8-9"])
        self.assertEqual(fleet.fleet_containers(lines, {"sha256:aa"}),
                         [("capped", "0-1"), ("capped", "6-7"), ("uncapped", "")])
        with mock.patch.object(fleet, "running_containers", return_value=fleet.fleet_containers(lines, {"sha256:aa"})):
            self.assertEqual(fleet.pinned_cpus(exclude={"diesis-bench"}), {0, 1, 6, 7})
            self.assertEqual(fleet.pinned_cpus(exclude={"capped"}), set())

    def test_interpolation_only_keys_stay_out_of_validator_env(self):
        node = lambda: dict(environment={"RUST_LOG": "info", "DIESIS_MIN_ROUND_DELAY": "50ms"}, ports=[], volumes=[])
        rendered = dict(services={**{n: node() for n in fleet.NODES}, "prometheus": dict(ports=[])}, networks={},
                        volumes={})
        env = {"DIESIS_NODE_RUST_LOG": "info", "DIESIS_MIN_ROUND_DELAY": "20ms",
               "DIESIS_MPT_SERVE_EXECUTED_HEAD": "true"}
        c = fleet.patch(rendered, "sha256:abc", env, {}, {"DIESIS_NODE_RUST_LOG", "DIESIS_MIN_ROUND_DELAY"})
        e = c["services"]["node-1"]["environment"]
        self.assertNotIn("DIESIS_NODE_RUST_LOG", e)
        self.assertEqual(e["DIESIS_MIN_ROUND_DELAY"], "20ms")
        self.assertEqual(e["DIESIS_MPT_SERVE_EXECUTED_HEAD"], "true")

    def test_port_blocks_never_overlap(self):
        blocks = [set(fleet.host_ports(fleet.block_ports(k))) for k in range(fleet.MAX_BLOCKS)]
        for i in range(len(blocks)):
            for j in range(i + 1, len(blocks)):
                self.assertFalse(blocks[i] & blocks[j], (i, j))
        subnets = {fleet.block_ports(k)["subnet_prefix"] for k in range(fleet.MAX_BLOCKS)}
        self.assertEqual(len(subnets), fleet.MAX_BLOCKS)
        self.assertNotIn("10.100.0", subnets)  # the make e2e-up default

    def test_choose_block_keeps_previous_and_skips_busy(self):
        self.assertEqual(fleet.choose_block(None, set(), set())["block"], 0)
        self.assertEqual(fleet.choose_block(3, set(), set())["block"], 3)
        busy0 = {fleet.block_ports(0)["rpc"][2]}
        self.assertEqual(fleet.choose_block(None, busy0, set())["block"], 1)
        self.assertEqual(fleet.choose_block(0, busy0, set())["block"], 1)
        self.assertEqual(fleet.choose_block(None, set(), {"10.100.100", "10.100.101"})["block"], 2)
        everything = {p for k in range(fleet.MAX_BLOCKS) for p in fleet.host_ports(fleet.block_ports(k))}
        with self.assertRaises(SystemExit):
            fleet.choose_block(None, everything, set())

    def test_containers_are_named_per_project(self):
        node = lambda: dict(environment={}, ports=[], volumes=[])
        rendered = dict(services={**{n: node() for n in fleet.NODES}, "prometheus": dict(ports=[])}, networks={},
                        volumes={})
        c = fleet.patch(rendered, "sha256:abc", {}, {}, project="alice-bench")
        self.assertEqual(c["services"]["node-3"]["container_name"], "alice-bench-node-3")
        self.assertEqual(c["services"]["prometheus"]["container_name"], "alice-bench-prometheus")

    def test_shell_env_routes_through_the_selected_block(self):
        import contextlib, io, os, shlex
        with tempfile.TemporaryDirectory() as tmp:
            old = dict(os.environ)
            try:
                os.environ.update(BENCH_RESULTS_BASE=tmp, BENCH_DIESIS_FLEET="alice-bench")
                os.environ.pop("DIESIS_AGED_TAG", None)
                path = fleet.ports_path("diesis-bench-aged-old")
                path.parent.mkdir(parents=True)
                path.write_text(json.dumps(dict(fleet.block_ports(4), containers=["a", "b", "c", "d"],
                                                node_ips=["10.100.104.11", "x", "y", "z"])))
                out = io.StringIO()
                with contextlib.redirect_stdout(out):
                    fleet.cmd_shell_env(None)
                fresh = dict(line.split("=", 1) for line in out.getvalue().splitlines())
                self.assertEqual(fresh["FLEET_BLOCK"], "0")
                self.assertIn("alice-bench-node-1", shlex.split(fresh["FLEET_CONTAINERS"])[0])
                os.environ["DIESIS_AGED_TAG"] = "old"
                out = io.StringIO()
                with contextlib.redirect_stdout(out):
                    fleet.cmd_shell_env(None)
                aged = {k: shlex.split(v)[0] for k, v in (l.split("=", 1) for l in out.getvalue().splitlines())}
                self.assertEqual(aged["FLEET_BLOCK"], "4")
                self.assertTrue(aged["FLEET_RPC"].startswith("http://127.0.0.1:19345"))
                self.assertIn("NODE1_CONTAINER=a NODE1_IP=10.100.104.11", aged["FLEET_TOPOLOGY"])
            finally:
                os.environ.clear()
                os.environ.update(old)

    def test_fleet_slots_count_projects_by_image_id(self):
        lines = "\n".join(["sha256:aa\towner-lock-cuts\t/owner-lock-cuts-node-1",
                           "sha256:aa\towner-lock-cuts\t/owner-lock-cuts-node-2",
                           "sha256:bb\tdiesis-bench\t/diesis-bench-node-1",
                           "sha256:cc\tcoordin\t/coordin-api-1",
                           "sha256:aa\t\t/loose-node",
                           "sha256:aa\t<no value>\t/other-node"])
        self.assertEqual(fleet.fleet_projects(lines, {"sha256:aa", "sha256:bb"}),
                         {"owner-lock-cuts", "diesis-bench", "loose-node", "other-node"})

    def test_wait_for_slot_waits_while_the_host_is_full(self):
        with mock.patch.dict(os.environ, {"BENCH_DIESIS_MAX_FLEETS": ""}), \
                mock.patch.object(fleet, "running_fleets") as running:
            fleet.wait_for_slot("diesis-bench")
            running.assert_not_called()
        with mock.patch.dict(os.environ, {"BENCH_DIESIS_MAX_FLEETS": "2"}), \
                mock.patch.object(fleet, "running_fleets", side_effect=[{"a", "b"}, {"a", "b"}, {"a"}]) as running, \
                mock.patch.object(fleet.time, "sleep") as sleep, mock.patch.object(fleet, "say"):
            fleet.wait_for_slot("diesis-bench")
        self.assertEqual(running.call_count, 3)
        self.assertEqual(sleep.call_count, 2)
        running.assert_called_with(exclude={"diesis-bench"})

    def test_hold_file_yields_the_slot_until_removed(self):
        with tempfile.TemporaryDirectory() as tmp:
            hold = Path(tmp) / "HOLD"
            hold.touch()
            sleeps = []

            def sleep(_seconds):
                sleeps.append(1)
                if len(sleeps) == 2:
                    hold.unlink()

            with mock.patch.dict(os.environ, {"BENCH_DIESIS_MAX_FLEETS": "", "BENCH_DIESIS_HOLD_FILE": str(hold)}), \
                    mock.patch.object(fleet, "running_fleets") as running, \
                    mock.patch.object(fleet.time, "sleep", side_effect=sleep), mock.patch.object(fleet, "say"):
                fleet.wait_for_slot("diesis-bench")
            running.assert_not_called()
            self.assertEqual(len(sleeps), 2)

    def test_fixture_name_carries_image_and_genesis(self):
        m = dict(tag="m6570-5k", genesis_hash="0x" + "ab" * 32, provenance=dict(image_id="sha256:" + "7d" * 32))
        self.assertEqual(fleet.fixture_name(m), "m6570-5k-7d7d7d7d7d7d-abababab" + "ab")

    def test_aged_tags_are_restricted(self):
        self.assertEqual(fleet.aged_project("m832-5k"), "diesis-bench-aged-m832-5k")
        with self.assertRaises(SystemExit):
            fleet.aged_project("../x")

    def test_aging_stops_on_confirmed_validator_exit(self):
        block = dict(containers=["n1", "n2", "n3", "n4"])
        for state, code in (("exited", 1), ("exited", 0), ("dead", 137)):
            with mock.patch.object(fleet, "sh") as inspect:
                inspect.return_value.stdout = f"/n2 running 0\n/n3 {state} {code}\n"
                with self.assertRaisesRegex(SystemExit, f"n3 {state} with exit code {code}"):
                    fleet.check_aging_validators(block, [624, None, None, 624])
                self.assertEqual(inspect.call_args.args[0][-2:], ["n2", "n3"])

    def test_aging_retries_transient_rpc_and_inspect_failures(self):
        block = dict(containers=["n1", "n2", "n3", "n4"])
        with mock.patch.object(fleet, "sh") as inspect:
            fleet.check_aging_validators(block, [10, 10, 10, 10])
            inspect.assert_not_called()
            for output in ("/n2 running 0\n", "", "/n2 restarting 1\n"):
                inspect.return_value.stdout = output
                fleet.check_aging_validators(block, [10, None, 10, 10])
            inspect.side_effect = subprocess.TimeoutExpired("docker", 10)
            fleet.check_aging_validators(block, [10, None, 10, 10])

    def test_aging_needs_all_four_pools_on_each_validator(self):
        ports = dict(metrics=[1, 2, 3, 4])
        def metrics(queued=0):
            return io.BytesIO("".join(
                f"reth_transaction_pool_{name}_pool_transactions {queued if name == 'queued' else 0}\n"
                for name in ("pending", "queued", "basefee", "blob")
            ).encode())
        with mock.patch.object(fleet, "urlopen", side_effect=[metrics(), metrics(), metrics(2), metrics()]):
            self.assertEqual(fleet.pool_pending(ports), [0, 0, 2, 0])
        for data in (b"", b"reth_transaction_pool_pending_pool_transactions 0\n",
                     metrics().getvalue() + b"reth_transaction_pool_pending_pool_transactions 0\n"):
            with mock.patch.object(fleet, "urlopen", return_value=io.BytesIO(data)), self.assertRaises(SystemExit):
                fleet.pool_pending(ports)

    def test_timeout_does_not_turn_a_backlog_into_an_aged_fixture(self):
        with mock.patch.object(fleet, "pool_pending", return_value=[0, 0, 1, 0]), \
                mock.patch.object(fleet.time, "monotonic", side_effect=[0, 1, 181]), \
                mock.patch.object(fleet.time, "sleep"), mock.patch.object(fleet, "aged_checkpoint") as read:
            with self.assertRaisesRegex(SystemExit, "did not drain"):
                fleet.wait_for_aged_chain({}, 5000)
            read.assert_not_called()

    def test_aged_restart_checks_saved_height_even_after_all_tips_advance(self):
        block = dict(rpc=[1, 2, 3, 4])
        start = 5000
        def read(port, method, params):
            self.assertEqual(method, "eth_getBlockByNumber")
            number = start + port if params[0] == "finalized" else int(params[0], 16)
            return dict(number=hex(number), hash=f"0x{number + 1:064x}")
        with mock.patch.object(fleet, "rpc", side_effect=read):
            self.assertIsNone(fleet.aged_checkpoint(block, 5002))
            saved = fleet.aged_checkpoint(block, 5000)
            self.assertEqual(saved["height"], 5001)
            start = 5010
            self.assertEqual(fleet.aged_checkpoint(block, saved["height"], saved)["height"], 5011)
            for key in ("genesis_hash", "finalized_hash"):
                with self.assertRaisesRegex(SystemExit, "Divergent finalized hash"):
                    fleet.aged_checkpoint(block, saved["height"], saved | {key: "0x" + "aa" * 32})

    def test_single_divergent_validator_stops_aging(self):
        def read(port, method, params):
            return dict(number="0x15", hash="0x" + ("aa" if port == 4 else "bb") * 32)
        with mock.patch.object(fleet, "rpc", side_effect=read), self.assertRaisesRegex(SystemExit, "height 21"):
            fleet.aged_checkpoint(dict(rpc=[1, 2, 3, 4]), 20)

    def test_outcome_rule_defaults_to_hybrid_and_bls_only_carries_its_epoch_zero_artifact(self):
        with tempfile.TemporaryDirectory() as tmp:
            repo = Path(tmp)
            # A checkout before the genesis control gets no rule keys its node would refuse.
            self.assertEqual(fleet.outcome_rule_env(repo, {}), ({}, None))
            with self.assertRaises(SystemExit):
                fleet.outcome_rule_env(repo, {"BENCH_DIESIS_OUTCOME_RULE": "bls-only"})
            (repo / "docker" / "epoch").mkdir(parents=True)
            (repo / "docker" / "epoch" / fleet.BLS_ONLY_EPOCH_ZERO).write_text("0x00\n")
            bls_only = {"DIESIS_DEV_OUTCOME_SIGNATURE_RULE": "bls-only",
                        "DIESIS_EPOCH_ZERO_CALLDATA_FILE": "/etc/diesis/epoch/epoch-zero-4v-bls-only.calldata"}
            hybrid = {"DIESIS_DEV_OUTCOME_SIGNATURE_RULE": "hybrid"}
            self.assertEqual(fleet.outcome_rule_env(repo, {}), (hybrid, "hybrid"))
            self.assertEqual(fleet.outcome_rule_env(repo, {"BENCH_DIESIS_OUTCOME_RULE": "bls-only"}),
                             (bls_only, "bls-only"))
            # An aged fleet's recorded rule is the default, and an explicit request still wins.
            self.assertEqual(fleet.outcome_rule_env(repo, {}, "bls-only"), (bls_only, "bls-only"))
            self.assertEqual(fleet.outcome_rule_env(repo, {"BENCH_DIESIS_OUTCOME_RULE": "bls-only"}, "hybrid"),
                             (bls_only, "bls-only"))
            for unknown in ("BLS-only", "bls_only", "true"):
                with self.assertRaises(SystemExit):
                    fleet.outcome_rule_env(repo, {"BENCH_DIESIS_OUTCOME_RULE": unknown})

    def test_outcome_rule_artifact_replaces_the_compose_default(self):
        node = lambda: dict(environment={"DIESIS_EPOCH_ZERO_CALLDATA_FILE": "/etc/diesis/epoch/epoch-zero-4v.calldata"},
                            ports=[], volumes=[])
        rendered = dict(services={**{n: node() for n in fleet.NODES}, "prometheus": dict(ports=[])}, networks={},
                        volumes={})
        env = {"DIESIS_DEV_OUTCOME_SIGNATURE_RULE": "bls-only",
               "DIESIS_EPOCH_ZERO_CALLDATA_FILE": "/etc/diesis/epoch/epoch-zero-4v-bls-only.calldata"}
        c = fleet.patch(rendered, "sha256:abc", env, {}, {"DIESIS_E2E_CHAIN"})
        for name in fleet.NODES:
            self.assertEqual({k: c["services"][name]["environment"][k] for k in env}, env)


class FleetPacking(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.repo = Path(tmp.name)
        self.epoch = self.repo / "docker" / "epoch"
        self.epoch.mkdir(parents=True)
        (self.epoch / "epoch-zero-4v-bls-only.calldata").write_text("0x00\n")
        (self.repo / "docker" / "docker-compose.e2e.yml").write_text("")
        services = {name: {"environment": {}} for name in fleet.NODES}
        services["prometheus"] = {}
        output = {"git": "test-revision\n", "docker": json.dumps(dict(services=services, networks={}))}
        shell = mock.patch.object(fleet, "sh", side_effect=lambda command, **_: types.SimpleNamespace(
            stdout=output[command[0]]))
        self.sh = shell.start()
        self.addCleanup(shell.stop)

    def render(self, packing, rule="bls-only"):
        environ = {"BENCH_DIESIS_OUTCOME_RULE": rule}
        if packing is not None:
            environ["BENCH_DIESIS_ENV"] = f"DIESIS_DEV_EXECUTOR_PACKING={packing}"
        return fleet.render(self.repo, "sha256:abc", "test-tag", "capped", environ=environ)[0]

    def assert_calldata(self, compose, artifact):
        for name in fleet.NODES:
            env = compose["services"][name]["environment"]
            self.assertEqual(env["DIESIS_EPOCH_ZERO_CALLDATA_FILE"], f"/etc/diesis/epoch/{artifact}")

    def test_true_selects_packing_artifact(self):
        artifact = "epoch-zero-4v-bls-only-packing.calldata"
        (self.epoch / artifact).write_text("0x01\n")
        self.assert_calldata(self.render("true"), artifact)

    def test_missing_packing_artifact_fails_before_compose(self):
        with self.assertRaisesRegex(SystemExit, r"missing .*epoch-zero-4v-bls-only-packing\.calldata"):
            self.render("true")
        self.sh.assert_not_called()

    def test_unset_or_false_selects_standard_artifact(self):
        (self.epoch / "epoch-zero-4v-bls-only-packing.calldata").write_text("0x01\n")
        for packing in (None, "false", "True"):
            with self.subTest(packing=packing):
                self.assert_calldata(self.render(packing), "epoch-zero-4v-bls-only.calldata")

    def test_hybrid_packing_selects_or_requires_artifact(self):
        with self.assertRaisesRegex(SystemExit, r"missing .*epoch-zero-4v-packing\.calldata"):
            self.render("true", "hybrid")
        self.sh.assert_not_called()

        artifact = "epoch-zero-4v-packing.calldata"
        (self.epoch / artifact).write_text("0x01\n")
        self.assert_calldata(self.render("true", "hybrid"), artifact)

        carry_artifact = "epoch-zero-4v-packing-carry.calldata"
        with self.assertRaisesRegex(SystemExit, r"missing .*epoch-zero-4v-packing-carry\.calldata"):
            fleet.outcome_rule_env(self.repo, {"BENCH_DIESIS_OUTCOME_RULE": "hybrid"},
                                   packing=True, packing_carry=True)
        (self.epoch / carry_artifact).write_text("0x01\n")
        env, rule = fleet.outcome_rule_env(self.repo, {"BENCH_DIESIS_OUTCOME_RULE": "hybrid"},
                                           packing=True, packing_carry=True)
        self.assertEqual(rule, "hybrid")
        self.assertEqual(env["DIESIS_EPOCH_ZERO_CALLDATA_FILE"], f"/etc/diesis/epoch/{carry_artifact}")

    def test_typed_exchange_selects_its_genesis_and_limits(self):
        limits = self.epoch.parent / "exchange" / "exchange-v2-network-config.json"
        for rule, packing, artifact in (
                ("hybrid", False, "epoch-zero-4v-typed-exchange.calldata"),
                ("hybrid", True, "epoch-zero-4v-packing-typed-exchange.calldata"),
                ("bls-only", False, "epoch-zero-4v-bls-only-typed-exchange.calldata"),
                ("bls-only", True, "epoch-zero-4v-bls-only-packing-typed-exchange.calldata")):
            requested = {} if rule == "hybrid" else {"BENCH_DIESIS_OUTCOME_RULE": rule}

            def select():
                return fleet.outcome_rule_env(self.repo, requested, packing=packing, typed_exchange=True)
            with self.assertRaisesRegex(SystemExit, artifact):
                select()
            (self.epoch / artifact).write_text("0x01\n")
            if not limits.exists():
                with self.assertRaisesRegex(SystemExit, limits.name):
                    select()
                limits.parent.mkdir()
                limits.write_text("{}")
            env, selected = select()
            self.assertEqual(selected, rule)
            self.assertEqual(env["DIESIS_DEV_OUTCOME_SIGNATURE_RULE"], rule)
            self.assertEqual(env["DIESIS_EPOCH_ZERO_CALLDATA_FILE"], f"/etc/diesis/epoch/{artifact}")
            self.assertEqual(env["DIESIS_EXCHANGE_V2_FIXTURE_PATH"], f"/etc/diesis/exchange/{limits.name}")
            self.assertEqual(env["DIESIS_EXCHANGE_V2_FIXTURE_SIGNER"], fleet.EXCHANGE_LIMITS_SIGNER)
        with self.assertRaisesRegex(SystemExit, "carry"):
            fleet.outcome_rule_env(self.repo, {}, packing=True, packing_carry=True, typed_exchange=True)

    def test_typed_exchange_toggle_is_read_as_the_node_reads_it(self):
        typed = "epoch-zero-4v-bls-only-typed-exchange.calldata"
        (self.epoch / typed).write_text("0x01\n")
        limits = self.epoch.parent / "exchange" / "exchange-v2-network-config.json"
        limits.parent.mkdir()
        limits.write_text("{}")

        def environment(value, key="DIESIS_DEV_TYPED_EXCHANGE"):
            environ = {"BENCH_DIESIS_OUTCOME_RULE": "bls-only"}
            if value is not None:
                environ["BENCH_DIESIS_ENV"] = f"{key}='{value}'"
            compose = fleet.render(self.repo, "sha256:abc", "test-tag", "capped", environ=environ)[0]
            return compose["services"][fleet.NODES[0]]["environment"]
        for value, artifact, rendered in (("true", typed, "true"), (" true\n", typed, "true"),
                                          ("\tfalse ", "epoch-zero-4v-bls-only.calldata", "false"),
                                          (None, "epoch-zero-4v-bls-only.calldata", None)):
            with self.subTest(value=value):
                env = environment(value)
                self.assertEqual(env["DIESIS_EPOCH_ZERO_CALLDATA_FILE"], f"/etc/diesis/epoch/{artifact}")
                self.assertEqual("DIESIS_EXCHANGE_V2_FIXTURE_PATH" in env, artifact == typed)
                self.assertEqual(env.get("DIESIS_DEV_TYPED_EXCHANGE"), rendered)
        self.sh.reset_mock()
        for value in ("", "True", "1", "yes"):
            with self.subTest(value=value), self.assertRaisesRegex(SystemExit, "must be true or false"):
                environment(value)
        self.sh.assert_not_called()


class AB(unittest.TestCase):
    def test_schedule_interleaves(self):
        self.assertEqual(ab.schedule(3, True), list("abbaab"))
        self.assertEqual(ab.schedule(3, False), list("aaa"))

    def test_side_parsing(self):
        side = ab.parse_side("profile=uncapped,image=t,env=DIESIS_A=1+DIESIS_B=2,name=cut")
        self.assertEqual((side["profile"], side["env"]), ("uncapped", ["DIESIS_A=1", "DIESIS_B=2"]))
        self.assertEqual(ab.parse_side("")["profile"], "capped")
        with self.assertRaises(SystemExit):
            ab.parse_side("profile=fast")
        with self.assertRaises(SystemExit):
            ab.parse_side("env=PATH=/x")
        self.assertEqual(ab.parse_side("outcome=hybrid,name=pq")["outcome"], "hybrid")
        self.assertNotIn("outcome", ab.parse_side("profile=uncapped"))
        self.assertEqual(ab.parse_side("test=evm")["test"], "evm")
        with self.assertRaises(SystemExit):
            ab.parse_side("test=orderbook")
        with self.assertRaises(SystemExit):
            ab.parse_side("outcome=ml-dsa")

    def test_side_file_log_level_defaults_to_info_and_reaches_the_fleet(self):
        self.assertEqual(ab.parse_side("")["filelog"], "info")
        self.assertEqual(ab.parse_side("filelog=debug")["filelog"], "debug")
        with self.assertRaises(SystemExit):
            ab.parse_side("filelog=info --http")
        self.assertEqual(ab.parse_side("filelog=info+diesis_node=debug")["filelog"], "info,diesis_node=debug")
        self.assertEqual(ab.side_env({}, ab.parse_side("filelog=debug"), 0)["BENCH_DIESIS_FILE_LOG_FILTER"], "debug")
        self.assertEqual(ab.side_env({"BENCH_DIESIS_FILE_LOG_FILTER": "debug"}, ab.parse_side(""), 0)
                         ["BENCH_DIESIS_FILE_LOG_FILTER"], "info")

    def test_probe_step_and_overload(self):
        plan = dict(rates=[1000], duration=300, warmup=0, probe="2:30", max_load=40)
        self.assertEqual(ab.steps_of(plan), [("probe", 2, 30, 0), ("1000", 1000, 300, 0)])
        with tempfile.TemporaryDirectory() as tmp:
            out = Path(tmp)
            for step, load in (("probe", 12.0), ("1000", 55.0)):
                d = out / "arm-1a" / step
                d.mkdir(parents=True)
                (d / "diesis-metrics.json").write_text(json.dumps(dict(host_load_1m=dict(median=load, max=load))))
            self.assertEqual(ab.overloaded(out, 1, "a", plan), 55.0)
            self.assertIsNone(ab.overloaded(out, 1, "a", dict(plan, max_load=60)))

    def test_summary_medians_and_ranges(self):
        with tempfile.TemporaryDirectory() as tmp:
            out = Path(tmp)
            with tempfile.TemporaryDirectory() as tmp2:
                obs, log = synthetic(tmp2)
                base = observer.window_metrics(obs, log, REPORT, 1000, 57, 7, 50000)
            plan = dict(sides={"a": ab.parse_side("profile=capped"), "b": ab.parse_side("profile=uncapped")},
                        order=list("abba"), rates=[1000], note="Both sides: DIESIS_X=2")
            plan["sides"]["b"] = ab.parse_side("profile=uncapped,filelog=debug")
            for (i, key), factor in zip(enumerate(plan["order"], 1), (1.0, 1.1, 0.9, 1.2)):
                d = out / f"arm-{i}{key}" / "1000"
                d.mkdir(parents=True)
                (d / "diesis-metrics.json").write_text(json.dumps(dict(base, finalized_tps=1000 * factor)))
                level = plan["sides"][key]["filelog"]
                (d / "meta.json").write_text(json.dumps(dict(chain_config=dict(validator_file_log_filter=level))))
            ab.summarize(out, plan)
            summary = json.loads((out / "summary.json").read_text())
            self.assertEqual(summary["a"]["file_log_levels"], ["info"])
            self.assertEqual(summary["b"]["file_log_levels"], ["debug"])
            b = summary["b"]["rates"]["1000"]
            self.assertEqual(b["n"], 2)
            self.assertAlmostEqual(b["finalized_tps"]["median"], 1000)
            self.assertAlmostEqual(b["finalized_tps"]["min"], 900)
            md = (out / "summary.md").read_text()
            self.assertIn("| 1000 |", md)
            self.assertIn("> Both sides: DIESIS_X=2", md)
            self.assertIn("host_load_median", md)
            self.assertIn("file log debug", md)
            self.assertIn("file log info", md)


class Judged(unittest.TestCase):
    def test_refusal_records_work_admission_and_exit_reasons(self):
        with tempfile.TemporaryDirectory() as tmp:
            d = Path(tmp)
            (d / "node-3.log").write_text(
                "x INFO start\n\x1b[31mERROR\x1b[0m reth::cli: shutting down due to error err=start selected certified "
                "runtime: certified history Work admission: EncodedWorkBytes requires 1084835969, configured limit is "
                "1073741824\nError: start selected certified runtime: certified history Work admission: EncodedWorkBytes "
                "requires 1084835969, configured limit is 1073741824\n")
            (d / "node-3.state.json").write_text(json.dumps(dict(ExitCode=1, OOMKilled=False)))
            (d / "node-1.log").write_text("y ERROR reth::cli: shutting down due to error err=MPT proposal quorum deadline\n")
            (d / "node-1.state.json").write_text("")
            r = judged.refusal(d)
        self.assertEqual(r["work_admission"], dict(node="node-3", admission="certified history Work admission",
                                                   kind="EncodedWorkBytes", requested_bytes=1084835969,
                                                   limit_bytes=1073741824))
        self.assertEqual(r["nodes"]["node-3"]["exit_code"], 1)
        self.assertIn("quorum deadline", r["nodes"]["node-1"]["exit_reason"])

    def test_summary_marks_busy_windows_functional(self):
        with tempfile.TemporaryDirectory() as tmp:
            obs, log = synthetic(tmp)
            m = observer.window_metrics(obs, log, REPORT, 1000, 57, 7, 50000)
        m["host_load_1m"] = dict(median=10, max=25)
        s = judged.summary(m, 18)
        self.assertTrue(s["functional_only"])
        self.assertEqual(s["submit_to_finalized_s"]["p50"], 3.0)
        self.assertIn("n0", s["peak_memory_bytes_nodes"])
        self.assertFalse(judged.summary(dict(m, host_load_1m=dict(median=5, max=12)), 18)["functional_only"])

    def test_outcome_rule_is_pinned_against_the_fixture(self):
        self.assertEqual(judged.check_outcome_rule("bls-only", "bls-only"), "bls-only")
        with self.assertRaises(SystemExit) as mismatch:
            judged.check_outcome_rule("hybrid", "bls-only")
        self.assertIn("bls-only", str(mismatch.exception))
        with self.assertRaises(SystemExit):
            judged.check_outcome_rule("bls-only", None)

    def test_judged_summary_and_markdown_carry_mix_outcomes_and_rule(self):
        with tempfile.TemporaryDirectory() as tmp:
            obs, log, receipts = with_methods(tmp)
            m = observer.window_metrics(obs, log, REPORT, 1000, 57, 7, 50000, receipts=receipts)
        m["host_load_1m"] = dict(median=5, max=6)
        s = judged.summary(m, 18)
        self.assertEqual(s["finalized_basis"], "successful")
        self.assertGreater(s["outcomes"]["finalized_reverted"], 0)
        self.assertIn("SpotTake", s["per_type"])
        md = judged.markdown(dict(tag="t", fixture=None, profile="capped", rate=1000, status="measured", image="i",
                                  fixture_height=5100, outcome_signature_rule="bls-only", mix="judged",
                                  summary=dict(s, shared_host=False)))
        self.assertIn("- Outcome signature rule: bls-only (pinned)", md)
        self.assertIn("- Mix: judged", md)
        self.assertIn("| SpotTake |", md)
        self.assertIn("reverted", md)
        self.assertTrue(s["valid"])
        self.assertIn("- Validity: valid", md)
        bad = judged.summary(dict(m, invalid_reasons=["3 of 9 successful takers did not fill two distinct makers"]), 18)
        self.assertFalse(bad["valid"])
        md = judged.markdown(dict(tag="t", fixture=None, profile="capped", rate=1000, status="measured", image="i",
                                  fixture_height=5100, summary=dict(bad, shared_host=False)))
        self.assertIn("- Validity: **invalid**: 3 of 9 successful takers", md)

    def judged_record(self, **changes):
        summary = dict(finalized_tps=2000.0, finalized_basis="successful",
                       submit_to_finalized_s=dict(p50=1.5, p90=2.0, p95=2.5, p99=4.0),
                       block_interval_ms=dict(p50=500, p90=700, p95=800, p99=1000),
                       valid=True, invalid_reasons=[], functional_only=False, finalized_agreement=True,
                       validator_exits={})
        summary.update(changes.pop("summary", {}))
        return dict(dict(status="measured", profile="capped", outcome_signature_rule="hybrid", mix="judged",
                         window_s=600, fixture_height=5001, bench_exit=0, summary=summary), **changes)

    def test_verdict_passes_a_run_exactly_on_every_target(self):
        verdict = judged.verdict(self.judged_record())
        self.assertEqual((verdict["passed"], verdict["failures"]), (True, []))

    def test_verdict_fails_each_missed_or_missing_target(self):
        finality, interval = "submit_to_finalized_s", "block_interval_ms"
        good = self.judged_record()["summary"]
        cases = [dict(finalized_tps=value) for value in (1999.9, None, float("nan"))]
        for metric, field, high in ((finality, "p50", 1.51), (finality, "p95", 2.51), (finality, "p99", 4.01),
                                    (interval, "p50", 501), (interval, "p99", 1001)):
            cases += [{metric: dict(good[metric], **{field: value})} for value in (high, None, float("nan"))]
        for change in cases:
            with self.subTest(change=change):
                verdict = judged.verdict(self.judged_record(summary=change))
                self.assertFalse(verdict["passed"])
                self.assertEqual(len(verdict["failures"]), 1)

    def test_verdict_fails_a_run_outside_the_judged_conditions(self):
        for change in (dict(profile="uncapped"), dict(outcome_signature_rule="bls-only"), dict(mix="transfer"),
                       dict(window_s=599), dict(fixture_height=5000), dict(fixture_height=None), dict(bench_exit=1),
                       dict(summary=dict(valid=False, invalid_reasons=["drained book"])),
                       dict(summary=dict(functional_only=True)), dict(summary=dict(finalized_basis="included")),
                       dict(summary=dict(finalized_agreement=None)),
                       dict(summary=dict(validator_exits={"node-1": 1})),
                       dict(status="refused", summary=None), dict(status="failed", summary=None)):
            with self.subTest(change=change):
                record = self.judged_record(**{k: v for k, v in change.items() if v is not None or k != "summary"})
                if change.get("status"):
                    del record["summary"]
                self.assertFalse(judged.verdict(record)["passed"])

    def test_markdown_states_the_verdict_with_its_reasons(self):
        record = dict(tag="t", fixture=None, profile="capped", rate=2000, status="refused", image="i",
                      fixture_height=5100, refusal=dict(nodes={}, work_admission=None))
        md = judged.markdown(dict(record, verdict=dict(passed=False, failures=["finalized TPS 1 is below 2000"])))
        self.assertIn("- Targets: **FAIL**: finalized TPS 1 is below 2000", md)
        self.assertIn("- Targets: **PASS**", judged.markdown(dict(record, verdict=dict(passed=True, failures=[]))))

    def test_judged_fleet_logs_to_file_at_info_and_records_it(self):
        env = judged.fleet_env({"PATH": "/bin", "BENCH_DIESIS_FILE_LOG_FILTER": "debug"}, "t", "capped")
        self.assertEqual(env["BENCH_DIESIS_FILE_LOG_FILTER"], "info")
        self.assertEqual((env["DIESIS_AGED_TAG"], env["BENCH_DIESIS_PROFILE"], env["BENCH_DIESIS_MAX_FLEETS"]),
                         ("t", "capped", "1"))
        self.assertEqual(judged.check_file_log_filter(dict(file_log_filter="info")), "info")
        with self.assertRaises(SystemExit):
            judged.check_file_log_filter(dict(file_log_filter="debug", file_log_filter_source="reth default"))
        md = judged.markdown(dict(tag="t", fixture=None, profile="capped", rate=1000, status="refused", image="i",
                                  fixture_height=5100, file_log_filter="info",
                                  refusal=dict(nodes={}, work_admission=None)))
        self.assertIn("- Validator file log level: info", md)

    def test_judged_window_shared_with_another_fleet_is_functional_only(self):
        quiet = dict(functional_only=False)
        self.assertEqual(judged.mark_shared(quiet, [], []), dict(functional_only=False, shared_host=False))
        self.assertEqual(judged.mark_shared(quiet, [], ["p3-unblock"]), dict(functional_only=True, shared_host=True))
        self.assertTrue(judged.mark_shared(dict(functional_only=True), [], [])["functional_only"])
        md = judged.markdown(dict(tag="t", fixture=None, profile="capped", rate=1000, status="refused", image="i",
                                  fixture_height=5100, cpusets={"node-1": "0-1"}, other_fleets_at_start=[],
                                  other_fleets_at_end=["x"], refusal=dict(nodes={}, work_admission=None)))
        self.assertIn("- Validator cpusets: node-1 0-1", md)
        self.assertIn("start / end: none / ['x']", md)


def idle_arm(number, stretch, cpu, blocks_per_s):
    return dict(arm=number, stretch=stretch, result="completed",
                idle=dict(cpu_pct={f"n{i}": cpu + i for i in range(4)}, cpu_pct_median=cpu + 1.5,
                          host_load_1m=dict(median=3.0, max=4.0)),
                idle_heads=dict(all_advanced=True, blocks_per_s=[blocks_per_s] * 4),
                idle_interval_ms=dict(p50=1000 / blocks_per_s, p90=None, p99=1200 / blocks_per_s, n=10),
                probes=[dict(first_block_s=0.5, receipt_s=0.9, finalized_s=1.5)],
                first_block_s=dict(median=0.5, min=0.5, max=0.5, n=1), receipt_s=dict(median=0.9, min=0.9, max=0.9, n=1),
                finalized_s=dict(median=1.5, min=1.5, max=1.5, n=1), agreement=dict(agree=True, height=5),
                not_running=[], idle_rounds_per_s=[2 * blocks_per_s] * 4,
                idle_mode={f"n{i}": 1 for i in range(4)})


class Idle(unittest.TestCase):
    def test_arms_interleave(self):
        self.assertEqual(idle.schedule(["4", "1"], 2), ["4", "1", "1", "4"])
        self.assertEqual(idle.schedule(["4", "1"], 1), ["4", "1"])
        self.assertEqual(idle.schedule(["4", "1"], 3), ["4", "1", "1", "4", "4", "1"])

    def test_gaps_spread_multi_block_polls(self):
        for got, want in zip(idle.gaps_ms([(0.0, 1), (0.8, 1), (2.4, 2)]), [800.0, 800.0], strict=True):
            self.assertAlmostEqual(got, want)
        self.assertEqual(idle.gaps_ms([(0.0, 1)]), [])

    def test_rounds_per_second_skip_failed_scrapes(self):
        self.assertEqual(idle.per_second([10, None, 4], [30, 9, 8], 10.0), [2.0, None, 0.4])

    def test_advance_requires_every_head_to_move(self):
        start = dict(at=0.0, latest=[10, 10, 10, 10], finalized=[8, 8, 8, 8])
        end = dict(at=10.0, latest=[20, 21, 20, 20], finalized=[18, 18, 18, 18])
        moved = idle.advance(start, end)
        self.assertTrue(moved["all_advanced"])
        self.assertAlmostEqual(moved["blocks_per_s"][1], 1.1)
        self.assertFalse(idle.advance(start, dict(end, finalized=[18, 8, 18, 18]))["all_advanced"])
        self.assertFalse(idle.advance(start, dict(end, latest=[20, None, 20, 20]))["all_advanced"])

    def test_report_has_a_row_per_arm_and_medians_per_stretch(self):
        arms = [idle_arm(1, 4, 10.0, 1.0), idle_arm(2, 1, 30.0, 4.0), idle_arm(3, 1, 32.0, 4.0),
                idle_arm(4, 4, 12.0, 1.0), dict(arm=5, stretch=4, result="failed: x")]
        windows = [dict(seconds=90.0, cpu_pct={"n0": c, "n1": c + 2}, host_load_1m=dict(median=5.0, max=6.0),
                        heads=dict(blocks_per_s=[b, b], all_advanced=True)) for c, b in ((10.0, 0.5), (14.0, 0.7))]
        arms[0]["gap_idle"] = idle.gap_summary(windows)
        self.assertEqual(arms[0]["gap_idle"]["cpu_pct"], {"n0": 12.0, "n1": 14.0})
        self.assertIsNone(idle.gap_summary([]))
        md = idle.report(dict(profile="capped", idle_s=300, probes=1, probe_idle_s=120, arms=arms))
        self.assertIn("| 1 | 4 | 12.0, 14.0 | 13.0 | 0.60 | yes | 5.0/6.0 |", md)
        self.assertIn("| 2 | 1 | - | - | - | - | - |", md)
        self.assertIn("| 1 | 4 | 10.0, 11.0, 12.0, 13.0 | 11.5 | 1.00 | 2.00 | 1000/1200 | 0.50 | 0.90 | "
                      "1.50 (1.50–1.50, n=1) | yes; agree True | 1/1, 1/1, 1/1, 1/1 | 3.0/4.0 |", md)
        self.assertIn("| 5 | 4 | failed: x |", md)
        self.assertIn("| 4 | 2 | 12.5 (10.0–15.0) | 1.00 | 2.00 | 1000/1200 | 0.50 | 0.90 | 1.50 (1.50–1.50, n=2) | "
                      "2/2 |", md)
        self.assertIn("| 1 | 2 | 32.5 (30.0–35.0) | 4.00 | 8.00 | 250/300 |", md)



class DispatchPacing(unittest.TestCase):
    def test_even_sends_fill_every_bucket_equally(self):
        times = [1000 + i / 2000 + 1e-6 for i in range(4000)]
        pacing = observer.dispatch_pacing(times)
        self.assertEqual((pacing["per_1s"]["min"], pacing["per_1s"]["max"]), (2000, 2000))
        self.assertLessEqual(pacing["per_10ms"]["max"], 21)

    def test_synchronized_volleys_show_up_in_the_10_ms_buckets(self):
        times = [1000 + volley * 0.1 for volley in range(20) for _ in range(256)]
        pacing = observer.dispatch_pacing(times)
        self.assertEqual(pacing["per_10ms"]["max"], 256)
        self.assertEqual(pacing["per_10ms"]["p50"], 0)


if __name__ == "__main__":
    unittest.main()


def timeline_line(kind, us, **fields):
    target, message = (("diesis_round_timeline", "round timeline") if kind == "round"
                       else ("diesis_mpt_vote_timeline", "mpt vote timeline"))
    body = " ".join(f'{k}="{v}"' if isinstance(v, str) else f"{k}={v}" for k, v in fields.items())
    return f"2026-11-22T00:00:00.000000Z  INFO {target}: {message} {body} unix_us={int(us * 1e6)}\n"


class TimelineAnalysis(unittest.TestCase):
    """Two sampled transfers submitted between rounds 10 and 11: A to node 1, which owns its
    sender and carries it at round 11; B to node 2, which does not, so node 3 carries it at 12.
    Both land in block 5, cut from the Commit of leader round 14."""

    def test_owner_split_and_stages(self):
        A, B = "0x" + "a" * 64, "0x" + "b" * 64
        t = lambda r, node: 100 + r * 0.2 + node * 0.001
        lines = {n: [] for n in range(1, 5)}
        for n in range(1, 5):
            for r in range(10, 20):
                sampled = A if (n, r) == (1, 11) else B if (n, r) == (3, 12) else ""
                lines[n].append(timeline_line("round", t(r, n), event="vertex_signed", round=r,
                                              leader="true" if (r == 14 and n == 2) else "false",
                                              mode="partitioned", slot=n - 1, proposers=4, carried=1 if sampled else 0,
                                              sampled=sampled))
        lines[1].append(timeline_line("round", 102.05, event="tx_admitted", tx=A, sender="0x1", origin="local"))
        lines[2].append(timeline_line("round", 102.05, event="tx_admitted", tx=B, sender="0x2", origin="local"))
        for n in (1, 3, 4):
            lines[n].append(timeline_line("round", 102.1, event="tx_admitted", tx=B, sender="0x2", origin="external"))
        lines[1].append(timeline_line("round", t(11, 1) - 0.0005, event="tx_selection", round=11, tx=A,
                                      verdict="primary", owner=0, local=0, proposers=4))
        lines[2].append(timeline_line("round", t(11, 2) - 0.0005, event="tx_selection", round=11, tx=B,
                                      verdict="owner_live", owner=2, local=1, proposers=4))
        lines[3].append(timeline_line("round", t(12, 3) - 0.0005, event="tx_selection", round=12, tx=B,
                                      verdict="primary", owner=2, local=2, proposers=4))
        lines[1].append(timeline_line("vote", 103.39, event="round", number=17, detail=""))
        lines[1].append(timeline_line("round", 103.6, event="decided", round=14, offset=0, value="commit",
                                      path="carried_quorum", view=0))
        lines[1].append(timeline_line("round", 103.7, event="installed", round=14, offset=0, changed="true"))
        lines[1].append(timeline_line("round", 103.9, event="block_cut", number=5, round=14, included=2, deferred=0))
        lines[2].append(timeline_line("vote", 104.0, event="requested", number=5, detail=""))
        lines[2].append(timeline_line("vote", 104.2, event="quorum", number=5, detail="collector"))
        with tempfile.TemporaryDirectory() as tmp:
            for n, body in lines.items():
                Path(tmp, f"timeline-bench-node-{n}.log").write_text("".join(body))
            Path(tmp, "timeline-blocks.json").write_text(json.dumps(dict(
                sampled={A: dict(number=5, seen=104.3, finalized=104.4), B: dict(number=5, seen=104.3, finalized=104.4)},
                blocks={})))
            s = timeline.analyze(tmp)
            rows = {r["tx"]: r for r in json.loads(Path(tmp, "stages.json").read_text())["txs"]}
        self.assertEqual(s["sampled_txs"], 2)
        owner, other = s["inclusion"]["owner"], s["inclusion"]["non_owner"]
        self.assertEqual((owner["n"], owner["first_opportunity_share"]), (1, 1.0))
        self.assertEqual((other["n"], other["first_opportunity_share"], other["extra_rounds"]["p50"]), (1, 0.0, 1))
        self.assertAlmostEqual(rows[A]["a"], t(11, 1) - 102.05, places=4)
        self.assertAlmostEqual(rows[A]["b"], t(14, 2) - t(11, 1), places=4)
        self.assertAlmostEqual(rows[A]["c"], 103.39 - t(14, 2), places=4)
        self.assertAlmostEqual(rows[A]["d1"], 103.6 - 103.39, places=4)
        self.assertAlmostEqual(rows[B]["g"], 104.0 - 103.9, places=4)
        self.assertAlmostEqual(rows[B]["h"], 0.2, places=4)
        self.assertAlmostEqual(rows[B]["total"], 104.4 - 102.05, places=4)
        self.assertEqual(rows[B]["rounds_carry_to_leader"], 2)
        self.assertAlmostEqual(s["round_period_s"]["p50"], 0.2)
