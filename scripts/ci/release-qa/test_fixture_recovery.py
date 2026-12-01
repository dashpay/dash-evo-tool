"""Reconcile a lost CLI reply and recover independent burner balances."""

import json
import os
import tempfile
import time
import unittest
from contextlib import contextmanager, nullcontext
from pathlib import Path
from unittest.mock import Mock, patch

os.environ.setdefault("QA_ROOT", "/tmp/release-qa-tests-unused")
import det_session
import fixture_refunds as cleanup
import wallet
from test_wallet import ADDRESS, REFUND_ADDRESS


class RecoveryTests(unittest.TestCase):
    def test_residuals_must_cover_both_transfer_and_withdrawal_reserves(self):
        for balance, owes_refund in ((201_000_000, False), (206_000_000, True)):
            ids = ["1" * 32, "1" * 31 + "2"]
            state = {
                "wallet_id": "burner",
                "txid": "a" * 64,
                "payout_duffs": 125_000_000,
            }
            entries = [
                {
                    "id": key,
                    "wallet_index": i,
                    "identity_type": "User",
                    "wallet_seed_hashes": ["burner"],
                    "balance_credits": balance,
                }
                for i, key in enumerate(ids)
            ]
            replies = {
                "core-wallets-list": {"wallets": [{"seed_hash": "burner"}]},
                "core-balances-get": {"total_duffs": 0, "unconfirmed_duffs": 0},
                "identity-list": {"identities": entries},
            }
            with (
                self.subTest(balance=balance),
                patch.object(
                    cleanup,
                    "wallet_domains",
                    return_value={cleanup.identity_bytes(key) for key in ids},
                ),
                patch.object(cleanup, "payout_seen", return_value={}),
                patch.object(cleanup, "inventory", return_value=[]),
                patch.object(cleanup, "unsupported_funds", return_value=[]),
                patch.object(cleanup, "combine_balances"),
                patch.object(cleanup, "identity_balance", return_value=balance),
                patch.object(
                    cleanup.insight,
                    "read_json",
                    return_value={
                        "network": "dash-testnet-test",
                        "indexer": {"status": "synced"},
                        "versions": {"protocol": {"drive": {"current": 15}}},
                        "epoch": {"feeMultiplier": "1000"},
                    },
                ),
            ):
                args = (
                    state,
                    Path("/unused"),
                    time.monotonic() + 15,
                    lambda tool, **kw: replies[tool],
                    Mock(),
                )
                if owes_refund:
                    with self.assertRaises(ValueError):
                        cleanup.sweep(*args)
                    self.assertIn("combined_identity_residual", state["refund_issues"])
                else:
                    cleanup.sweep(*args)
                    self.assertEqual(state["refund"], "not_needed")

    def test_confirm_lost_withdrawal_and_refund_each_untouched_identity_once(self):
        for count in (1, 2):
            with self.subTest(count=count), tempfile.TemporaryDirectory() as tmp:
                root = Path(tmp)
                ids = ["1" * 32, "1" * 31 + "2"][:count]
                state = {
                    "fixture_ready": True,
                    "wallet_id": "burner",
                    "refund": "pending",
                    "refund_address": REFUND_ADDRESS,
                    "address": ADDRESS,
                    "txid": "a" * 64,
                    "payout_duffs": 125_000_000,
                }
                path = root / "wallet.json"
                path.write_text(json.dumps(state))
                entries = [
                    {
                        "id": key,
                        "wallet_index": i,
                        "identity_type": "User",
                        "wallet_seed_hashes": ["burner"],
                        "balance_credits": 700_000_000,
                    }
                    for i, key in enumerate(ids)
                ]
                events = []
                posted = []
                settled = False

                @contextmanager
                def server(root, deadline):
                    recovery = "closed" in events
                    self.assertNotIn("reopened", events)
                    events.append("reopened" if recovery else "opened")

                    def call(tool, *, timeout, **params):
                        nonlocal settled
                        self.assertGreater(timeout, 0)
                        events.append(tool)
                        if recovery and tool == "identity-credits-withdraw":
                            self.assertEqual(params["identity_id"], ids[1])
                        if tool == "core-wallets-list":
                            return {"wallets": [{"seed_hash": "burner"}]}
                        if tool == "core-balances-get":
                            self.assertEqual(params, {"wallet_id": "burner"})
                            return {"total_duffs": 0, "unconfirmed_duffs": 0}
                        if tool == "identity-list":
                            return {"identities": entries}
                        if tool == "identity-credits-withdraw":
                            posted.append(params["identity_id"])
                            if not recovery:
                                raise det_session.ReplyLost()
                            return {}
                        self.assertEqual(tool, "platform-withdrawals-get")
                        self.assertTrue(recovery)
                        self.assertEqual(
                            events[events.index("reopened") + 1 :][:2],
                            ["core-wallets-list", "core-balances-get"],
                        )
                        settled = True
                        return {
                            "withdrawals": [
                                {
                                    "owner_id": key,
                                    "address": REFUND_ADDRESS,
                                    "amount_credits": 300_000_000,
                                    "status": "complete",
                                    "created_at_ms": 2000,
                                    "document_id": key,
                                }
                                for key in ids
                            ],
                            "next_cursor": None,
                        }

                    try:
                        yield call
                    finally:
                        events.append("closed")

                with (
                    patch.object(wallet, "ROOT", root),
                    patch.object(wallet, "STATE", path),
                    patch.object(det_session, "session", server),
                    patch.object(
                        cleanup,
                        "wallet_domains",
                        return_value={cleanup.identity_bytes(key) for key in ids},
                    ),
                    patch.object(cleanup, "combine_balances"),
                    patch.object(cleanup, "payout_seen", return_value={}),
                    patch.object(cleanup, "inventory", return_value=[]),
                    patch.object(cleanup, "unsupported_funds", return_value=[]),
                    patch.object(
                        cleanup,
                        "identity_balance",
                        side_effect=lambda key, _: 0 if settled else 700_000_000,
                    ),
                    patch.object(cleanup.time, "time_ns", return_value=1_000_000_000),
                    patch.object(
                        cleanup.insight,
                        "read_json",
                        return_value={
                            "network": "dash-testnet-test",
                            "indexer": {"status": "synced"},
                            "versions": {"protocol": {"drive": {"current": 15}}},
                            "epoch": {"feeMultiplier": "1000"},
                        },
                    ),
                ):
                    wallet.refund()
                result = json.loads(path.read_text())
                self.assertEqual(posted, ids)
                self.assertEqual(result["refund"], "sent")
                self.assertEqual(set(result["identity_refunds"]), set(ids))
                self.assertEqual(
                    result["identity_refunds"][ids[0]]["document_id"], ids[0]
                )
                self.assertLess(events.index("closed"), events.index("reopened"))

    def test_failed_reader_verification_sends_no_write_and_does_not_reopen_twice(self):
        old = Mock(side_effect=det_session.ReplyLost())
        wrong = Mock(return_value={"wallets": [{"seed_hash": "other"}]})
        with patch.object(
            det_session, "session", side_effect=[nullcontext(old), nullcontext(wrong)]
        ) as opened:
            with det_session.refund_session(
                Path("/unused"), time.monotonic() + 3, "burner"
            ) as call:
                with self.assertRaises(det_session.ReplyLost):
                    call(
                        "identity-credits-transfer",
                        from_identity_id="a",
                        to_identity_id="b",
                        timeout=1,
                    )
                for key in ("a", "b", "c", "d"):
                    with self.assertRaises(det_session.CallNotSent):
                        call(
                            "identity-credits-withdraw",
                            identity_id=key,
                            wallet_id="burner",
                            timeout=1,
                        )
        self.assertEqual(opened.call_count, 2)
        self.assertEqual(wrong.call_count, 1)

    def test_reaped_server_warning_preserves_proven_refund(self):
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "wallet.json"
            path.write_text(
                json.dumps(
                    {
                        "refund": "pending",
                        "fixture_ready": True,
                        "wallet_id": "burner",
                        "address": ADDRESS,
                        "refund_address": REFUND_ADDRESS,
                    }
                )
            )

            @contextmanager
            def server(*args):
                yield Mock()
                raise RuntimeError("nonzero child exit")

            def complete(state, root, deadline, call, save):
                state["refund"] = "sent"
                save(state)

            with (
                patch.object(wallet, "STATE", path),
                patch.object(wallet, "refund_session", server),
                patch.object(cleanup, "sweep", complete),
            ):
                wallet.refund()
            state = json.loads(path.read_text())
            self.assertEqual(state["refund"], "sent")
            self.assertIs(state.get("cli_shutdown_warning"), True)
            self.assertNotIn("warning", state)
