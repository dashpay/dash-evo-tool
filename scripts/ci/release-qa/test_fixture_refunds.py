"""One simulated POST, including its on-disk journal and public observations."""

import copy
import json
import sqlite3
import tempfile
from datetime import datetime, timezone
from decimal import Decimal
import unittest
from contextlib import closing, contextmanager, nullcontext
from pathlib import Path
from unittest.mock import patch

from logic import b58check_decode
from test_wallet import ADDRESS, REFUND_ADDRESS, wallet

FIRST, SECOND = "1" * 32, "1" * 31 + "2"
TX = "b" * 64


class FixtureRefundTests(unittest.TestCase):
    def setUp(self):
        root = Path(self.enterContext(tempfile.TemporaryDirectory()))
        self.path = root / "wallet.json"
        self.enterContext(patch.object(wallet, "ROOT", root))
        self.enterContext(patch.object(wallet, "STATE", self.path))
        self.initial = {
            "funding": "sent",
            "fixture_ready": True,
            "refund": "pending",
            "payout_duffs": wallet.FIXTURE_BUDGET_DUFFS,
            "refund_address": REFUND_ADDRESS,
            "address": ADDRESS,
            "wallet_id": "burner",
        }
        self.core = 10_000_000
        self.entries = [
            {"id": key, "wallet_seed_hashes": ["burner"]} for key in (FIRST, SECOND)
        ]
        self.balances = {FIRST: 1_000_000_000, SECOND: 2_000_000_000}
        self.writes = []
        self.observed = []
        self.evidence = {FIRST: "COMPLETE", SECOND: "COMPLETE"}
        self.on_write = lambda key: None
        self.enterContext(
            patch.object(wallet, "refund_session", return_value=nullcontext(self.det))
        )
        self.enterContext(patch.object(wallet.insight, "read_json", self.platform))
        self.enterContext(patch.object(wallet.insight, "query", self.insight))

    def saved(self):
        return json.loads(self.path.read_text())

    def det(self, tool, *, timeout, **args):
        self.assertGreater(timeout, 0)
        if tool == "core-wallets-list":
            return {"wallets": [{"seed_hash": "burner"}]}
        if tool == "core-balances-get":
            self.assertEqual(args, {"wallet_id": "burner"})
            return {"total_duffs": self.core}
        if tool == "identity-list":
            return {"identities": self.entries}
        key = args.get("identity_id", "core")
        self.assertEqual(
            tool, "core-funds-send" if key == "core" else "identity-credits-withdraw"
        )
        journal = self.saved()
        self.assertEqual(journal["refund"], "unknown")
        record = journal["refunds"][key]
        self.assertEqual(record["status"], "unknown")
        self.assertEqual(record["plan"], args)
        self.assertEqual(args["wallet_id"], "burner")
        self.assertEqual(args.get("address", args.get("to_address")), REFUND_ADDRESS)
        self.assertFalse(self.observed)
        self.writes.append(key)
        self.on_write(key)
        if key == "core":
            self.paid_duffs = args["amount_duffs"]
        return {"txid": TX} if key == "core" else {}

    def platform(self, url, timeout):
        base = "https://testnet.platform-explorer.pshenmic.dev/identity/"
        self.assertTrue(url.startswith(base))
        key, *suffix = url.removeprefix(base).split("/")
        self.assertIn(key, self.balances)
        self.assertGreater(timeout, 0)
        if not suffix:
            return {"identifier": key, "balance": str(self.balances[key])}
        self.assertEqual(suffix, ["withdrawals"])
        self.observed.append(key)
        status = self.evidence[key]
        if isinstance(status, Exception):
            raise status
        doc = {
            "document": key,
            "sender": key,
            "amount": self.balances[key] - 400_000_000,
            "withdrawalAddress": REFUND_ADDRESS,
            "timestamp": datetime.now(timezone.utc).isoformat(timespec="milliseconds"),
            "status": "COMPLETE",
        }
        if isinstance(status, dict):
            doc.update(status)
        else:
            doc["status"] = status
        return {"resultSet": [doc]}

    def insight(self, kind, value, *, timeout):
        self.assertGreater(timeout, 0)
        self.assertEqual((kind, value), ("tx", TX))
        self.observed.append("core")
        return {
            "txid": TX,
            "confirmations": 1,
            "vout": [
                {
                    "value": f"{Decimal(self.paid_duffs).scaleb(-8):.8f}",
                    "scriptPubKey": {"addresses": [REFUND_ADDRESS]},
                }
            ],
        }

    def run_post(self):
        self.path.write_text(json.dumps(self.initial))
        wallet.refund()
        saved = self.saved()
        wallet.refund()
        self.assertEqual(saved, self.saved())
        return saved

    def test_journal_before_every_single_write_then_one_read_only_pass(self):
        self.entries.append(self.entries[0])
        saved = self.run_post()
        self.assertEqual(self.writes, ["core", FIRST, SECOND])
        self.assertCountEqual(self.observed, self.writes)
        self.assertEqual(saved["refund"], "sent")
        self.assertTrue(all(r["status"] == "sent" for r in saved["refunds"].values()))

    def test_unavailable_or_queued_write_stays_unknown(self):
        def unavailable(key):
            if key == FIRST:
                raise ValueError("unavailable before dispatch")

        self.on_write = unavailable
        self.evidence[FIRST] = TimeoutError()
        self.evidence[SECOND] = "QUEUED"
        saved = self.run_post()
        self.assertEqual(self.writes, ["core", FIRST, SECOND])
        self.assertCountEqual(self.observed, self.writes)
        self.assertEqual(saved["refund"], "unknown")
        for key in (FIRST, SECOND):
            self.assertEqual(saved["refunds"][key]["status"], "unknown")
        self.assertEqual(saved["refunds"]["core"]["status"], "sent")

    def test_crash_after_journaling_never_reissues_write(self):
        def crash(_):
            raise KeyboardInterrupt

        self.on_write = crash
        self.path.write_text(json.dumps(self.initial))
        with self.assertRaises(KeyboardInterrupt):
            wallet.refund()
        wallet.refund()
        self.assertEqual(self.writes, ["core"])
        self.assertEqual(self.saved()["refunds"]["core"]["status"], "unknown")

    def test_ownership_and_payout_cap_guard_each_identity(self):
        self.entries[0]["wallet_seed_hashes"] = ["other"]
        self.balances[SECOND] = self.initial["payout_duffs"] * 1000 + 1
        self.core = 0
        self.assertEqual(self.run_post()["refund"], "unknown")
        self.assertEqual(self.writes, [])

    def test_unlinked_identities_are_reported_but_never_read_or_refunded(self):
        public, imported = "1" * 31 + "3", "1" * 31 + "4"
        self.entries += [
            {"id": public, "wallet_seed_hashes": []},
            {"id": imported, "wallet_seed_hashes": ["other"]},
            {"id": public, "wallet_seed_hashes": []},
        ]
        saved = self.run_post()
        self.assertEqual(saved["refund"], "sent")
        self.assertEqual(self.writes, ["core", FIRST, SECOND])
        self.assertCountEqual(self.observed, self.writes)
        self.assertEqual(saved["unlinked_identities"], [public, imported])

    def test_unlinked_identity_keeps_the_payout_cap_on_linked_ones(self):
        public = "1" * 31 + "3"
        self.entries.append({"id": public, "wallet_seed_hashes": []})
        self.balances[SECOND] = self.initial["payout_duffs"] * 1000 + 1
        saved = self.run_post()
        self.assertEqual(saved["refund"], "unknown")
        self.assertEqual(self.writes, ["core", FIRST])
        self.assertEqual(saved["unlinked_identities"], [public])

    def test_interrupted_post_records_no_unlinked_count(self):
        def crash(key):
            if key == FIRST:
                raise KeyboardInterrupt

        self.entries.insert(0, {"id": "1" * 31 + "3", "wallet_seed_hashes": []})
        self.on_write = crash
        self.path.write_text(json.dumps(self.initial))
        with self.assertRaises(KeyboardInterrupt):
            wallet.refund()
        wallet.refund()
        self.assertEqual(self.writes, ["core", FIRST])
        self.assertNotIn("unlinked_identities", self.saved())

    def test_malformed_identity_records_fail_closed(self):
        valid = "1" * 31 + "3"
        for entry in (
            {"id": "0" * 32, "wallet_seed_hashes": []},
            {"id": 1, "wallet_seed_hashes": []},
            {"id": valid},
            {"id": valid, "wallet_seed_hashes": None},
            {"id": valid, "wallet_seed_hashes": "burner"},
            {"id": valid, "wallet_seed_hashes": ""},
            {"id": valid, "wallet_seed_hashes": {}},
            {"id": valid, "wallet_seed_hashes": [None]},
            {"id": valid, "wallet_seed_hashes": ["burner", "other"]},
            valid,
        ):
            with self.subTest(entry=entry):
                self.writes.clear()
                self.observed.clear()
                self.entries = [entry]
                saved = self.run_post()
                self.assertEqual(saved["refund"], "unknown")
                self.assertEqual(self.writes, ["core"])
                self.assertNotIn("unlinked_identities", saved)

    def test_malformed_record_among_valid_ones_records_no_unlinked_count(self):
        public = "1" * 31 + "3"
        self.entries += [
            {"id": public, "wallet_seed_hashes": []},
            {"id": "0" * 32, "wallet_seed_hashes": []},
        ]
        saved = self.run_post()
        self.assertEqual(saved["refund"], "unknown")
        self.assertNotIn("unlinked_identities", saved)

    def test_zero_ready_balance_has_no_refund(self):
        self.core = 0
        self.balances = {FIRST: 0, SECOND: 399_000_000}
        self.assertEqual(self.run_post()["refund"], "not_needed")
        self.assertEqual(self.writes, [])

    def test_unconfirmed_funding_may_arrive_after_zero_balance(self):
        self.initial["fixture_ready"] = False
        self.initial["funding"] = "unknown"
        self.core = 0
        self.entries = []
        self.assertEqual(self.run_post()["refund"], "unknown")
        self.assertEqual(self.writes, [])

    def test_unready_funding_with_a_partial_core_return_stays_incomplete(self):
        self.initial["fixture_ready"] = False
        self.core = self.initial["payout_duffs"] - 1
        saved = self.run_post()
        self.assertEqual(self.writes, ["core"])
        self.assertEqual(self.observed, ["core"])
        self.assertEqual(saved["refunds"]["core"]["status"], "sent")
        self.assertEqual(saved["refund"], "unknown")

    def test_early_funding_with_available_core_still_returns_once(self):
        self.initial["fixture_ready"] = False
        self.core = self.initial["payout_duffs"]
        self.entries = []
        self.assertEqual(self.run_post()["refund"], "sent")
        self.assertEqual(self.writes, ["core"])
        self.assertEqual(self.observed, ["core"])

    def test_old_or_unrelated_withdrawal_does_not_confirm_the_plan(self):
        for mismatch in (
            {"sender": SECOND},
            {"withdrawalAddress": ADDRESS},
            {"amount": 1},
            {"timestamp": "2000-01-01T00:00:00Z"},
        ):
            with self.subTest(mismatch=mismatch):
                self.writes.clear()
                self.observed.clear()
                self.entries = self.entries[:1]
                self.evidence[FIRST] = mismatch
                saved = self.run_post()
                self.assertEqual(saved["refunds"][FIRST]["status"], "unknown")

    def test_lost_write_reply_is_confirmed_only_by_the_final_read(self):
        def lost(key):
            if key == "core":
                raise ConnectionError("lost reply")

        self.on_write = lost
        saved = self.run_post()
        self.assertEqual(saved["refunds"][FIRST]["status"], "sent")
        self.assertEqual(saved["refunds"]["core"]["status"], "unknown")
        self.assertEqual(self.writes, ["core", FIRST, SECOND])
        self.assertEqual(self.observed, [FIRST, SECOND])

    def test_lost_core_reply_requires_exact_chain_evidence_and_never_resends(self):
        self.initial["txid"] = payout = "a" * 64
        self.entries = []
        self.core = self.initial["payout_duffs"]

        def lose_reply(_):
            raise ConnectionError("lost reply")

        self.on_write = lose_reply
        amount = self.core - wallet.fixture_refunds.CORE_FEE_RESERVE_DUFFS
        payout_row = {
            "n": 1,
            "value": f"{Decimal(self.core).scaleb(-8):.8f}",
            "scriptPubKey": {"type": "pubkeyhash", "addresses": [ADDRESS]},
        }
        vin = {"txid": payout, "vout": 1, "addr": ADDRESS, "valueSat": self.core}
        script = {
            "type": "pubkeyhash",
            "addresses": [REFUND_ADDRESS],
            "hex": f"76a914{b58check_decode(REFUND_ADDRESS)[1:].hex()}88ac",
        }
        vout = {"value": f"{Decimal(amount).scaleb(-8):.8f}", "scriptPubKey": script}
        replies = {
            ADDRESS: {"addrStr": ADDRESS, "transactions": [payout, TX]},
            payout: {"txid": payout, "confirmations": 1, "vout": [payout_row]},
            TX: {"txid": TX, "confirmations": 1, "vin": [vin], "vout": [vout]},
        }
        for key, changes, expected in (
            (TX, {}, True),
            (TX, {"confirmations": 0, "txlock": True}, True),
            (TX, {"confirmations": False, "txlock": True}, False),
            (TX, {"confirmations": 0}, False),
            (TX, {"txid": payout}, False),
            (TX, {"vin": [vin, vin]}, False),
            (TX, {"vin": [{**vin, "txid": TX}]}, False),
            (TX, {"vin": [{**vin, "vout": 0}]}, False),
            (TX, {"vin": [{**vin, "vout": True}]}, False),
            (TX, {"vin": [{**vin, "valueSat": self.core - 1}]}, False),
            (TX, {"vin": [{**vin, "addr": REFUND_ADDRESS}]}, False),
            (TX, {"vout": [vout, vout]}, False),
            (TX, {"vout": [{**vout, "value": "0.001"}]}, False),
            (TX, {"vout": [{**vout, "scriptPubKey": {**script, "hex": "00"}}]}, False),
            (
                TX,
                {
                    "vout": [
                        {**vout, "scriptPubKey": {**script, "addresses": [ADDRESS]}}
                    ]
                },
                False,
            ),
            (payout, {"confirmations": 0, "txlock": True}, False),
            (payout, {"vout": [payout_row, payout_row]}, False),
            (ADDRESS, {"addrStr": REFUND_ADDRESS}, False),
            (ADDRESS, {"transactions": [payout]}, False),
            (ADDRESS, {"transactions": [payout, TX, "c" * 64]}, False),
        ):
            with self.subTest(key=key, changes=changes):
                evidence = copy.deepcopy(replies)
                evidence[key].update(changes)
                self.writes.clear()

                def query(kind, value, *, timeout):
                    self.assertGreater(timeout, 0)
                    self.assertLessEqual(timeout, 5)
                    self.assertEqual(self.writes, ["core"])
                    self.assertEqual(kind, "addr" if value == ADDRESS else "tx")
                    return evidence[value]

                with patch.object(wallet.insight, "query", side_effect=query):
                    saved = self.run_post()
                self.assertEqual(self.writes, ["core"])
                record = saved["refunds"]["core"]
                self.assertEqual(record["status"], "sent" if expected else "unknown")
                self.assertEqual(record.get("txid"), TX if expected else None)
                self.assertEqual(saved["refund"], record["status"])

    def test_transport_loss_rebinds_once_without_replaying_writes(self):
        for failure, foreign in (
            ("identity-list", None),
            ("core-balances-get", None),
            ("core", None),
            (FIRST, None),
            ("core", "wallet"),
            ("core", "network"),
        ):
            with self.subTest(failure=failure, foreign=foreign):
                events = []
                opens = 0
                self.writes.clear()
                self.observed.clear()

                @contextmanager
                def open_session(*_):
                    nonlocal opens
                    opens += 1
                    index = opens
                    events.append((index, "open"))

                    def call(tool, **params):
                        events.append((index, tool))
                        if tool == "core-wallets-list" and foreign == "network":
                            raise RuntimeError("The active network is not Testnet")
                        if tool == "core-wallets-list" and foreign == "wallet":
                            return {"wallets": [{"seed_hash": "other"}]}
                        result = self.det(tool, **params)
                        if index == 1 and (
                            tool == failure
                            or (tool == "core-funds-send" and failure == "core")
                            or params.get("identity_id") == failure
                        ):
                            raise ConnectionError("wire closed")
                        return result

                    try:
                        yield call
                    finally:
                        events.append((index, "close"))

                with patch.object(wallet, "refund_session", side_effect=open_session):
                    saved = self.run_post()
                self.assertEqual(opens, 2)
                self.assertLess(events.index((1, "close")), events.index((2, "open")))
                self.assertEqual(
                    events[events.index((2, "open")) + 1], (2, "core-wallets-list")
                )
                self.assertEqual(
                    self.writes, ["core"] if foreign else ["core", FIRST, SECOND]
                )
                if foreign:
                    self.assertEqual(list(saved["refunds"]), ["core"])
                    self.assertEqual(saved["refund"], "unknown")
                if failure in ("identity-list", "core-balances-get"):
                    self.assertEqual(saved["refund"], "sent")

    def test_startup_wire_loss_uses_the_single_verified_replacement(self):
        for failed_starts, expected_writes, refund in (
            (1, ["core", FIRST, SECOND], "sent"),
            (2, [], "unknown"),
        ):
            with self.subTest(failed_starts=failed_starts):
                events = []
                opens = 0
                self.writes.clear()
                self.observed.clear()

                @contextmanager
                def open_session(*_):
                    nonlocal opens
                    opens += 1
                    index = opens
                    if index <= failed_starts:
                        raise ConnectionError("initialize reply lost")

                    def call(tool, **params):
                        events.append(tool)
                        return self.det(tool, **params)

                    yield call

                with patch.object(wallet, "refund_session", side_effect=open_session):
                    saved = self.run_post()
                self.assertEqual(opens, 2)
                self.assertEqual(
                    events[:1], [] if failed_starts == 2 else ["core-wallets-list"]
                )
                self.assertEqual(self.writes, expected_writes)
                self.assertEqual(saved["refund"], refund)

    def test_second_wire_loss_cannot_create_an_unattempted_refund(self):
        def lose_reply(key):
            raise ConnectionError("wire closed")

        self.on_write = lose_reply
        saved = self.run_post()
        self.assertEqual(wallet.refund_session.call_count, 2)
        self.assertEqual(self.writes, ["core", FIRST])
        self.assertEqual(set(saved["refunds"]), {"core", FIRST})
        self.assertEqual(self.observed, [FIRST])
        self.assertEqual(saved["refund"], "unknown")

    def test_two_output_evidence_requires_the_burner_change_script(self):
        change = "yRxmN1L3FMfiDYHnnghP7bEr7tsqxAhyWe"
        payout = "a" * 64
        self.initial["txid"] = payout
        self.entries = []
        self.core = self.initial["payout_duffs"]

        def lose_core_reply(_):
            raise ConnectionError("wire closed")

        self.on_write = lose_core_reply

        def script(addr):
            return "76a914" + b58check_decode(addr)[1:].hex() + "88ac"

        def output(addr, duffs):
            return {
                "value": f"{Decimal(duffs).scaleb(-8):.8f}",
                "scriptPubKey": {
                    "addresses": [addr],
                    "type": "pubkeyhash",
                    "hex": script(addr),
                },
            }

        paid = output(REFUND_ADDRESS, self.core - 75_000)
        returned = output(change, 74_774)
        vin = {"txid": payout, "vout": 1, "addr": ADDRESS, "valueSat": self.core}
        replies = {
            ADDRESS: {"addrStr": ADDRESS, "transactions": [payout, TX]},
            payout: {
                "txid": payout,
                "confirmations": 1,
                "vout": [{"n": 1, **output(ADDRESS, self.core)}],
            },
            TX: {"txid": TX, "confirmations": 1, "vin": [vin], "vout": []},
        }
        directory = self.path.parent / "data"
        directory.mkdir()
        with closing(sqlite3.connect(directory / "det-testnet.sqlite")) as db:
            db.execute(
                "CREATE TABLE core_address_pool(wallet_id BLOB, account_type TEXT, account_index INTEGER, pool_type INTEGER, script BLOB)"
            )
            for owner, pool, addr in [(b"burner", 0, ADDRESS), (b"foreign", 1, change)]:
                db.execute(
                    "INSERT INTO core_address_pool VALUES (?, 'standard_bip44', 0, ?, ?)",
                    (owner, pool, bytes.fromhex(script(addr))),
                )
            db.commit()
            for ownership, outputs, expected in [
                (False, [paid, returned], "unknown"),
                (True, [returned, paid], "sent"),
                (True, [paid, returned, returned], "unknown"),
                (
                    True,
                    [
                        paid,
                        {
                            **returned,
                            "scriptPubKey": {
                                **returned["scriptPubKey"],
                                "hex": script(ADDRESS),
                            },
                        },
                    ],
                    "unknown",
                ),
            ]:
                with self.subTest(ownership=ownership, expected=expected):
                    if ownership:
                        db.execute(
                            "UPDATE core_address_pool SET wallet_id=? WHERE pool_type=1",
                            (b"burner",),
                        )
                        db.commit()
                    self.writes.clear()
                    replies[TX]["vout"] = outputs
                    with patch.object(
                        wallet.insight,
                        "query",
                        side_effect=lambda _, key, **kw: replies[key],
                    ):
                        saved = self.run_post()
                    self.assertEqual(saved["refund"], expected)
                    self.assertEqual(self.writes, ["core"])

    def test_excess_core_balance_still_allows_valid_identity_withdrawals(self):
        self.core = self.initial["payout_duffs"] + 1
        self.assertEqual(self.run_post()["refund"], "unknown")
        self.assertEqual(self.writes, [FIRST, SECOND])

    def test_missing_refund_address_skips_without_writes(self):
        del self.initial["refund_address"]
        self.assertEqual(self.run_post()["refund"], "skipped_no_address")
        self.assertEqual(self.writes, [])

    def test_invalid_faucet_address_or_plan_never_dispatches(self):
        for key, value in (
            ("refund_address", "invalid"),
            ("payout_duffs", True),
            ("payout_duffs", wallet.FIXTURE_BUDGET_DUFFS + 1),
        ):
            with self.subTest(key=key):
                self.path.write_text(json.dumps({**self.initial, key: value}))
                with self.assertRaises(ValueError):
                    wallet.refund()
                wallet.refund()
                self.assertEqual(self.saved()["refund"], "unknown")
                self.assertEqual(self.writes, [])

    def test_write_deadline_leaves_time_for_the_final_observation(self):
        self.initial["fixture_ready"] = False
        self.core = self.initial["payout_duffs"]
        with patch.object(wallet.time, "monotonic", return_value=100) as clock:

            def consume_write_budget(_):
                clock.return_value = wallet.refund_session.call_args.args[1] + 1

            self.on_write = consume_write_budget
            self.assertEqual(self.run_post()["refund"], "sent")
        self.assertEqual(self.observed, ["core"])

    def test_wrong_core_payment_stays_unknown(self):
        self.entries = []
        for field in ("address", "amount", "txid", "unconfirmed"):
            with self.subTest(field=field):
                self.writes.clear()
                self.observed.clear()

                def mismatch(*args, **kwargs):
                    tx = self.insight(*args, **kwargs)
                    if field == "address":
                        tx["vout"][0]["scriptPubKey"]["addresses"] = [ADDRESS]
                    elif field == "amount":
                        tx["vout"][0]["value"] = "0.5"
                    elif field == "txid":
                        tx["txid"] = "a" * 64
                    else:
                        tx["confirmations"] = 0
                    return tx

                with patch.object(
                    wallet.insight, "query", side_effect=mismatch
                ) as observed:
                    saved = self.run_post()
                self.assertEqual(saved["refunds"]["core"]["status"], "unknown")
                observed.assert_called_once()

    def test_refund_after_a_core_payment_to_self_spends_two_outputs_once(self):
        self.entries = []
        outputs = (5_000_000, 5_000_000)
        self.core = sum(outputs)

        def build_payment(key):
            amount = self.saved()["refunds"][key]["plan"]["amount_duffs"]
            self.assertGreater(amount, max(outputs))  # Both outputs must be selected.
            minimum_fee = 10 + 148 * len(outputs) + 34
            if amount + minimum_fee > self.core:
                raise RuntimeError(
                    "Insufficient funds for the two-input transaction fee"
                )

        self.on_write = build_payment
        saved = self.run_post()
        self.assertEqual(self.writes, ["core"])
        self.assertEqual(saved["refunds"]["core"]["status"], "sent")
        self.assertEqual(self.observed, ["core"])
        self.assertEqual(saved["refund"], "sent")

    def test_core_refund_leaves_a_standard_payment_after_the_fee_reserve(self):
        self.entries = []
        self.core = 75_545
        self.assertEqual(self.run_post()["refund"], "not_needed")
        self.assertEqual(self.writes, [])
        self.core += 1
        self.assertEqual(self.run_post()["refund"], "sent")
        self.assertEqual(self.writes, ["core"])
        self.assertEqual(self.paid_duffs, 546)
