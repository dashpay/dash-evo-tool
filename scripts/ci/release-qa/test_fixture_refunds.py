"""Public chain and wallet records only; cleanup never broadcasts in tests."""

import os
import unittest
from unittest.mock import Mock, patch

os.environ.setdefault("QA_ROOT", "/tmp/release-qa-tests-unused")
import wallet

from test_wallet import ADDRESS, REFUND_ADDRESS


class FixtureRefundTests(unittest.TestCase):
    def test_change_and_multiple_inputs_after_fixture_creation(self):
        import fixture_refunds as cleanup

        first, second, result = "1" * 64, "2" * 64, "3" * 64
        amount = 100_000_000 - (78 + 2 * 148)
        inputs = {(first, 0): 70_000_000, (second, 1): 30_000_000}
        tx = {
            "txid": result,
            "confirmations": 0,
            "txlock": True,
            "vin": [
                {"txid": t, "vout": n, "valueSat": v} for (t, n), v in inputs.items()
            ],
            "vout": [
                {
                    "value": "0.99999626",
                    "scriptPubKey": {
                        "type": "pubkeyhash",
                        "addresses": [REFUND_ADDRESS],
                    },
                }
            ],
        }

        def query(kind, key, **kwargs):
            if key == first:
                return {"txid": first, "vout": [{"n": 0, "spentTxId": result}]}
            self.assertEqual((kind, key), ("tx", result))
            return tx

        def cli(tool, **params):
            self.assertEqual(tool, "core-funds-send")
            self.assertEqual(
                params,
                {"wallet_id": "id", "amount_duffs": amount, "address": REFUND_ADDRESS},
            )
            raise RuntimeError("unconfirmed after broadcast")

        for changed in (False, True):
            with (
                self.subTest(wrong=changed),
                patch.object(cleanup.insight, "query", side_effect=query),
            ):
                tx["vout"][0]["scriptPubKey"]["addresses"] = [
                    ADDRESS if changed else REFUND_ADDRESS
                ]
                call = Mock(side_effect=cli)
                state = {"wallet_id": "id", "refund_address": REFUND_ADDRESS}
                if changed:
                    with self.assertRaises((ValueError, RuntimeError)):
                        cleanup.send_core(state, inputs, call, Mock(), lambda: 5)
                else:
                    cleanup.send_core(state, inputs, call, Mock(), lambda: 5)
                    self.assertEqual(state["refund_txid"], result)
                    self.assertEqual(state["refund_duffs"], amount)
                call.assert_called_once()

    def test_only_verified_completed_identity_withdrawal_counts(self):
        import fixture_refunds as cleanup

        identity = "1" * 32
        credit_balance = 1_000_000_000
        state = {
            "wallet_id": "wallet",
            "refund_address": REFUND_ADDRESS,
            "payout_duffs": 125_000_000,
        }
        entry = {
            "id": identity,
            "identity_type": "User",
            "wallet_seed_hashes": ["wallet"],
            "wallet_index": 0,
        }
        withdrawal = {
            "document_id": ("1" * 31 + "2"),
            "owner_id": identity,
            "address": REFUND_ADDRESS,
            "amount_credits": 600_000_000,
            "status": "complete",
        }

        def call(tool, **params):
            if tool == "identity-credits-withdraw":
                self.assertEqual(
                    params,
                    {
                        "identity_id": identity,
                        "wallet_id": "wallet",
                        "to_address": REFUND_ADDRESS,
                        "amount_credits": 600_000_000,
                    },
                )
                return {
                    "identity_id": identity,
                    "to_address": REFUND_ADDRESS,
                    "amount_credits": 600_000_000,
                }
            self.assertEqual(tool, "platform-withdrawals-get")
            return {"withdrawals": [withdrawal], "next_cursor": None}

        now = Mock(side_effect=[credit_balance, 0])
        withdrawal["created_at_ms"] = 2000
        with (
            patch.object(cleanup, "identity_balance", now),
            patch.object(cleanup.time, "time_ns", return_value=1_000_000_000),
        ):
            cleanup.withdraw_identity(state, entry, call, Mock(), lambda: 5)
            cleanup.settle_identities(state, call, Mock(), lambda: 5)
        self.assertEqual(
            state["identity_refunds"][identity]["document_id"], ("1" * 31 + "2")
        )

    def test_post_uses_spent_faucet_and_remaining_owned_outputs(self):
        import json
        import sqlite3
        import tempfile
        from pathlib import Path

        import fixture_refunds as cleanup

        first, change, sent = "a" * 64, "b" * 64, "c" * 64
        script = bytes.fromhex("76a914" + "42" * 20 + "88ac")

        def output(n, value, spent=None):
            return {
                "n": n,
                "value": value,
                "spentTxId": spent,
                "scriptPubKey": {
                    "type": "pubkeyhash",
                    "hex": script.hex(),
                    "addresses": [ADDRESS],
                },
            }

        fixtures = {
            first: {
                "txid": first,
                "confirmations": 5,
                "vout": [output(0, "1.25000000", change)],
            },
            change: {
                "txid": change,
                "confirmations": 3,
                "vout": [output(0, "0.40000000"), output(1, "0.50000000")],
            },
            sent: {
                "txid": sent,
                "confirmations": 1,
                "vin": [
                    {"txid": change, "vout": 0, "valueSat": 40_000_000},
                    {"txid": change, "vout": 1, "valueSat": 50_000_000},
                ],
                "vout": [
                    {
                        "value": "0.89999626",
                        "scriptPubKey": {
                            "type": "pubkeyhash",
                            "addresses": [REFUND_ADDRESS],
                        },
                    }
                ],
            },
        }

        def query(kind, key, *, timeout):
            self.assertEqual(kind, "tx")
            return fixtures[key]

        for case in (
            "complete",
            "missing_payout",
            "cold_snapshot",
            "unspent_lock",
            "platform_funds",
            "shielded_funds",
        ):
            with self.subTest(case=case), tempfile.TemporaryDirectory() as temp:
                root = Path(temp)
                (root / "data").mkdir()
                path = root / "wallet.json"
                with sqlite3.connect(root / "data/det-testnet.sqlite") as db:
                    db.executescript("""
                        CREATE TABLE wallets(network);
                        INSERT INTO wallets VALUES ('testnet');
                        CREATE TABLE core_utxos(outpoint,value,script,spent);
                        CREATE TABLE identities(identity_id,wallet_id);
                        CREATE TABLE asset_locks(status);
                        CREATE TABLE platform_addresses(balance);
                    """)
                    for tx, n, v, spent_flag in (
                        (first, 0, 125_000_000, 1),
                        (change, 0, 40_000_000, 0),
                        (change, 1, 50_000_000, 0),
                    ):
                        if case == "missing_payout" and tx == first:
                            continue
                        db.execute(
                            "INSERT INTO core_utxos VALUES (?,?,?,?)",
                            (
                                bytes([32]) + bytes.fromhex(tx)[::-1] + bytes([n]),
                                v,
                                script,
                                spent_flag,
                            ),
                        )
                    if case == "unspent_lock":
                        db.execute("INSERT INTO asset_locks VALUES ('broadcast')")
                    if case == "platform_funds":
                        db.execute("INSERT INTO platform_addresses VALUES (20000)")
                path.write_text(
                    json.dumps(
                        {
                            "wallet_id": "id",
                            "funding": "sent",
                            "fixture_ready": True,
                            "address": ADDRESS,
                            "refund_address": REFUND_ADDRESS,
                            "refund": "pending",
                            "txid": first,
                            "payout_duffs": 125_000_000,
                        }
                    )
                )
                sends = []

                def det(tool, *args, timeout):
                    self.assertIn("network=testnet", args)
                    self.assertGreater(timeout, 0)
                    if tool == "core-funds-send":
                        self.assertEqual(
                            json.loads(path.read_text())["refund"], "unknown"
                        )
                        sends.append(tool)
                        self.assertIn("amount_duffs=89999626", args)
                        self.assertIn("address=" + REFUND_ADDRESS, args)
                        return {"txid": sent}
                    return {
                        "core-wallets-list": {"wallets": [{"seed_hash": "id"}]},
                        "core-balances-get": {
                            "total_duffs": 0 if case == "cold_snapshot" else 90_000_000,
                            "unconfirmed_duffs": 0,
                        },
                        "identity-list": {"identities": []},
                        "shielded-balance-get": {
                            "shielded_credits": int(case == "shielded_funds")
                        },
                    }[tool]

                with (
                    patch.object(wallet, "ROOT", root),
                    patch.object(wallet, "STATE", path),
                    patch.object(wallet, "det", side_effect=det),
                    patch.object(cleanup.insight, "query", side_effect=query),
                ):
                    if case == "complete":
                        wallet.refund()
                        self.assertEqual(
                            json.loads(path.read_text())["refund_txid"], sent
                        )
                    else:
                        with self.assertRaises(ValueError):
                            wallet.refund()
                        self.assertEqual(
                            json.loads(path.read_text())["refund"], "unknown"
                        )
                    wallet.refund()
                    self.assertEqual(
                        len(sends), int(case not in ("missing_payout", "cold_snapshot"))
                    )

    def test_faucet_requires_live_limit_and_destination_and_refuses_dry_run(self):
        import json
        import tempfile
        from pathlib import Path

        for limit, destination in (
            (None, REFUND_ADDRESS),
            (1.2, REFUND_ADDRESS),
            (True, REFUND_ADDRESS),
            (10, None),
        ):
            with (
                self.subTest(limit=limit, destination=destination),
                tempfile.TemporaryDirectory() as temp,
            ):
                path = Path(temp) / "wallet.json"
                path.write_text(
                    json.dumps(
                        {
                            "address": ADDRESS,
                            "funding": "not_reached",
                            "refund": "not_needed",
                        }
                    )
                )
                with (
                    patch.dict(os.environ, QA_FAUCET_REFUND_ADDRESS=""),
                    patch.object(wallet, "STATE", path),
                    patch.object(wallet, "token") as cap,
                    patch.object(
                        wallet,
                        "request",
                        return_value=(
                            200,
                            {
                                "network": "testnet",
                                "status": "ok",
                                "amountLimits": {"turnstileAbove": limit},
                                "depositAddress": destination,
                            },
                        ),
                    ) as request,
                ):
                    wallet.fund()
                    cap.assert_not_called()
                    request.assert_called_once()
        self.assertEqual(
            wallet.payout_action(200, {"txid": "a" * 64, "dryRun": True}), "refused"
        )

    def test_identity_cleanup_rejects_foreign_or_unsettled_evidence(self):
        import fixture_refunds as cleanup

        identity = "1" * 32
        destination = REFUND_ADDRESS
        for case in (
            "foreign",
            "queued",
            "stale",
            "wrong_amount",
            "wrong_address",
            "live_residual",
        ):
            with self.subTest(case=case):
                state = {
                    "wallet_id": "id",
                    "refund_address": destination,
                    "payout_duffs": 125_000_000,
                }
                if case == "foreign":
                    call = Mock()
                    with self.assertRaises(ValueError):
                        cleanup.withdraw_identity(
                            state,
                            {
                                "id": identity,
                                "identity_type": "User",
                                "wallet_seed_hashes": ["other"],
                                "wallet_index": 0,
                            },
                            call,
                            Mock(),
                            lambda: 5,
                        )
                    call.assert_not_called()
                    continue
                state["identity_refunds"] = {
                    identity: {"amount_credits": 600_000_000, "started_ms": 2000}
                }
                document = {
                    "owner_id": identity,
                    "document_id": "1" * 31 + "2",
                    "amount_credits": 600_000_001
                    if case == "wrong_amount"
                    else 600_000_000,
                    "address": ADDRESS if case == "wrong_address" else destination,
                    "status": "queued" if case == "queued" else "complete",
                    "created_at_ms": 1000 if case == "stale" else 3000,
                }
                call = Mock(
                    return_value={"withdrawals": [document], "next_cursor": None}
                )
                with (
                    patch.object(cleanup, "identity_balance", return_value=800_000_000),
                    self.assertRaises((ValueError, TimeoutError)),
                ):
                    cleanup.settle_identities(
                        state, call, Mock(), Mock(side_effect=TimeoutError)
                    )
                self.assertNotIn("document_id", state["identity_refunds"][identity])
                call.assert_called_once_with(
                    "platform-withdrawals-get", status="completed", limit=100
                )

    def test_find_spender_before_spent_index_is_populated(self):
        import fixture_refunds as cleanup

        payout, spend = "a" * 64, "b" * 64
        responses = [
            {
                "txid": payout,
                "vout": [
                    {
                        "n": 0,
                        "spentTxId": None,
                        "scriptPubKey": {"addresses": [ADDRESS]},
                    }
                ],
            },
            {"addrStr": ADDRESS, "transactions": [payout, spend]},
            {"txid": spend, "vin": [{"txid": payout, "vout": 0}]},
        ]
        with patch.object(cleanup.insight, "query", side_effect=responses) as query:
            self.assertEqual(cleanup.find_spender(payout, 0, lambda: 5), spend)
            self.assertEqual(query.call_args_list[1].args, ("addr", ADDRESS))
