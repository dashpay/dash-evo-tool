"""Public chain and wallet records only; cleanup never broadcasts in tests."""

import os
import unittest
from contextlib import closing, nullcontext
from unittest.mock import Mock, patch

os.environ.setdefault("QA_ROOT", "/tmp/release-qa-tests-unused")
import wallet

from test_wallet import ADDRESS, REFUND_ADDRESS


class FixtureRefundTests(unittest.TestCase):
    def test_subminimum_donor_does_not_block_an_individual_withdrawal(self):
        import fixture_refunds as cleanup

        ids = ("1" * 32, "1" * 31 + "2")
        for extra in (99_999, 100_000):
            entries = [
                {
                    "id": key,
                    "identity_type": "User",
                    "wallet_index": index,
                    "wallet_seed_hashes": ["id"],
                    "balance_credits": balance,
                }
                for index, (key, balance) in enumerate(
                    zip(ids, (9_631_292 + extra, 1_000_000_000))
                )
            ]
            with (
                self.subTest(extra=extra),
                patch.object(
                    cleanup,
                    "identity_balance",
                    side_effect=[e["balance_credits"] for e in entries],
                ),
                patch.object(cleanup, "transfer_and_verify") as transfer,
            ):
                cleanup.combine_balances(
                    {"wallet_id": "id", "payout_duffs": 125_000_000},
                    entries,
                    1000,
                    Mock(),
                    Mock(),
                    lambda: 10,
                )
                self.assertEqual(transfer.call_count, int(extra == 100_000))

    def test_scaled_withdrawal_reserve_applies_to_small_balances_and_settlement(self):
        import fixture_refunds as cleanup

        identifier = "1" * 32
        balance = 600_000_000
        state = {
            "wallet_id": "id",
            "payout_duffs": 125_000_000,
            "refund_address": REFUND_ADDRESS,
        }
        entry = {
            "id": identifier,
            "identity_type": "User",
            "wallet_index": 0,
            "wallet_seed_hashes": ["id"],
            "balance_credits": balance,
        }
        with patch.object(cleanup, "identity_balance", return_value=balance):
            write = Mock()
            cleanup.withdraw_identity(
                state, entry, write, Mock(), lambda: 5, 800_000_000
            )
            write.assert_not_called()
            self.assertEqual(
                state["identity_refunds"][identifier]["unwithdrawable_credits"], balance
            )
            state["identity_refunds"][identifier] = {
                "amount_credits": 100_000_000,
                "started_ms": 1,
            }
            page = Mock(
                return_value={
                    "withdrawals": [
                        {
                            "owner_id": identifier,
                            "address": REFUND_ADDRESS,
                            "amount_credits": 100_000_000,
                            "status": "complete",
                            "created_at_ms": 2,
                            "document_id": "1" * 31 + "2",
                        }
                    ],
                    "next_cursor": None,
                }
            )
            cleanup.settle_identities(state, page, Mock(), lambda: 5, 800_000_000)
            self.assertEqual(
                state["identity_refunds"][identifier]["unwithdrawable_credits"], balance
            )

    def test_core_read_failure_still_withdraws_verified_identity(self):
        from pathlib import Path
        import fixture_refunds as cleanup

        identity = "1" * 32
        before = 1_000_000_000
        entry = {
            "id": identity,
            "wallet_index": 0,
            "identity_type": "User",
            "wallet_seed_hashes": ["wallet"],
            "balance_credits": before,
        }
        state = {
            "wallet_id": "wallet",
            "payout_duffs": 125_000_000,
            "refund_address": REFUND_ADDRESS,
        }

        warmed = False

        def det(tool, *, timeout, **args):
            nonlocal warmed
            self.assertGreater(timeout, 0)
            if tool == "core-wallets-list":
                return {"wallets": [{"seed_hash": "wallet"}]}
            if tool == "core-balances-get":
                self.assertEqual(args, {"wallet_id": "wallet"})
                warmed = True
                return {"total_duffs": 0, "unconfirmed_duffs": 0}
            if tool == "identity-list":
                return {"identities": [entry]}
            if tool == "identity-credits-withdraw":
                self.assertTrue(warmed)
                self.assertEqual(args["amount_credits"], 600_000_000)
                return {}
            self.assertEqual(tool, "platform-withdrawals-get")
            self.assertTrue(warmed)
            return {
                "withdrawals": [
                    {
                        "owner_id": identity,
                        "address": REFUND_ADDRESS,
                        "amount_credits": 600_000_000,
                        "status": "complete",
                        "created_at_ms": 2000,
                        "document_id": "1" * 31 + "2",
                    }
                ],
                "next_cursor": None,
            }

        network = {
            "network": "dash-testnet-test",
            "indexer": {"status": "synced"},
            "versions": {"protocol": {"drive": {"current": 15}}},
            "epoch": {"feeMultiplier": "1000"},
        }
        with (
            patch.object(cleanup, "wallet_domains", return_value={bytes(32)}),
            patch.object(cleanup, "payout_seen", side_effect=ValueError),
            patch.object(cleanup.insight, "read_json", return_value=network),
            patch.object(cleanup, "identity_balance", side_effect=[before, 0]),
            patch.object(cleanup, "unsupported_funds", return_value=[]),
            patch.object(cleanup.time, "time_ns", return_value=1_000_000_000),
            self.assertRaises(ValueError),
        ):
            cleanup.sweep(
                state, Path("/unused"), cleanup.time.monotonic() + 500, det, Mock()
            )
        self.assertIn("document_id", state["identity_refunds"][identity])
        self.assertEqual(state["refund"], "unknown")

    def test_combine_two_smaller_balances_once_and_verify_both_identities(self):
        import fixture_refunds as cleanup

        source, target = "1" * 32, "1" * 31 + "2"
        entries = [
            {
                "id": identifier,
                "identity_type": "User",
                "wallet_index": index,
                "wallet_seed_hashes": ["id"],
                "balance_credits": 300_000_000,
            }
            for index, identifier in enumerate((source, target))
        ]
        amount = 300_000_000 - 9_631_292
        receipt = {
            "from_identity_id": source,
            "to_identity_id": target,
            "amount_credits": amount,
            "actual_fee": 900_000,
        }
        for ambiguous in (False, True):
            state = {"wallet_id": "id", "payout_duffs": 125_000_000}
            call = Mock(
                side_effect=RuntimeError if ambiguous else None, return_value=receipt
            )
            now = Mock(
                side_effect=[
                    300_000_000,
                    300_000_000,
                    9_631_292 - 900_000,
                    300_000_000 + amount,
                ]
            )
            with patch.object(cleanup, "identity_balance", now):
                if ambiguous:
                    with self.assertRaises(RuntimeError):
                        cleanup.combine_balances(
                            state, entries, 1000, call, Mock(), lambda: 10
                        )
                    self.assertNotIn("actual_fee", state["identity_transfers"][0])
                else:
                    cleanup.combine_balances(
                        state, entries, 1000, call, Mock(), lambda: 10
                    )
                    self.assertEqual(
                        state["identity_transfers"][0]["actual_fee"], 900_000
                    )
                self.assertEqual(call.call_count, 1)
                with self.assertRaises(ValueError):
                    cleanup.combine_balances(
                        state, entries, 1000, call, Mock(), lambda: 10
                    )
                self.assertEqual(call.call_count, 1)

    def test_three_small_identities_reach_the_withdrawal_floor_together(self):
        import fixture_refunds as cleanup

        ids = ["1" * 31 + char for char in "123"]
        balances = dict.fromkeys(ids, 160_000_000)
        entries = [
            {
                "id": key,
                "wallet_index": i,
                "identity_type": "User",
                "wallet_seed_hashes": ["id"],
                "balance_credits": balances[key],
            }
            for i, key in enumerate(ids)
        ]
        state = {"wallet_id": "id", "payout_duffs": 125_000_000}

        def det(tool, wallet_id, **params):
            self.assertEqual(tool, "identity-credits-transfer")
            self.assertEqual(params["to_identity_id"], ids[-1])
            balances[params["from_identity_id"]] -= params["amount_credits"] + 1_000_000
            balances[params["to_identity_id"]] += params["amount_credits"]
            return dict(params, actual_fee=1_000_000)

        with patch.object(
            cleanup, "identity_balance", side_effect=lambda key, _: balances[key]
        ):
            cleanup.combine_balances(state, entries, 1000, det, Mock(), lambda: 10)
        self.assertEqual(len(state["identity_transfers"]), 2)
        self.assertEqual(balances[ids[-1]], 460_737_416)

    def test_exact_dust_refund_waits_for_indexing_without_resending(self):
        import fixture_refunds as cleanup

        source, result = "1" * 64, "2" * 64
        tx = {
            "txid": result,
            "confirmations": 1,
            "vin": [{"txid": source, "vout": 0, "valueSat": 772}],
            "vout": [
                {
                    "value": "0.00000546",
                    "scriptPubKey": {
                        "type": "pubkeyhash",
                        "addresses": [REFUND_ADDRESS],
                    },
                }
            ],
        }
        state = {"wallet_id": "id", "refund_address": REFUND_ADDRESS}
        call = Mock(return_value={"txid": result})
        with (
            patch.object(cleanup.insight, "query", side_effect=[OSError(), tx]),
            patch.object(cleanup.time, "sleep"),
        ):
            cleanup.send_core(state, {(source, 0): 772}, call, Mock(), lambda: 5)
        self.assertEqual(state["refund_duffs"], 546)
        self.assertEqual(state["refund_txid"], result)
        call.assert_called_once()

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

        now = Mock(side_effect=[credit_balance, credit_balance, 0])
        withdrawal["created_at_ms"] = 2000
        with (
            patch.object(cleanup, "identity_balance", now),
            patch.object(cleanup.time, "sleep"),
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
            "spent_platform",
            "drained_platform",
            "cold_shielded",
        ):
            with self.subTest(case=case), tempfile.TemporaryDirectory() as temp:
                root = Path(temp)
                (root / "data").mkdir()
                path = root / "wallet.json"
                with (
                    closing(sqlite3.connect(root / "data/det-testnet.sqlite")) as db,
                    db,
                ):
                    db.executescript("""
                        CREATE TABLE wallets(network);
                        INSERT INTO wallets VALUES ('testnet');
                        CREATE TABLE core_utxos(outpoint,value,script,spent);
                        CREATE TABLE identities(identity_id,wallet_id);
                        CREATE TABLE asset_locks(status, shielded_recipient);
                        CREATE TABLE platform_addresses(balance, nonce, as_of_height);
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
                        db.execute("INSERT INTO asset_locks VALUES ('broadcast',NULL)")
                    if case == "platform_funds":
                        db.execute("INSERT INTO platform_addresses VALUES (20000,0,9)")
                    if case == "shielded_funds":
                        db.execute(
                            "INSERT INTO asset_locks VALUES ('consumed',zeroblob(43))"
                        )
                    if case == "spent_platform":
                        db.execute("INSERT INTO platform_addresses VALUES (0,1,0)")
                    if case == "drained_platform":
                        db.execute("INSERT INTO platform_addresses VALUES (0,0,9)")
                if case != "cold_shielded":
                    with (
                        closing(
                            sqlite3.connect(root / "data/det-testnet-shielded.sqlite")
                        ) as db,
                        db,
                    ):
                        db.executescript("""
                            CREATE TABLE shielded_pending_spends(wallet_id);
                            CREATE TABLE shielded_private_payment_journal(wallet_id);
                        """)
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

                def det(tool, *, timeout, **args):
                    self.assertGreater(timeout, 0)
                    if tool == "core-funds-send":
                        self.assertEqual(
                            json.loads(path.read_text())["refund"], "unknown"
                        )
                        sends.append(tool)
                        self.assertEqual(args["amount_duffs"], 89_999_626)
                        self.assertEqual(args["address"], REFUND_ADDRESS)
                        return {"txid": sent}
                    return {
                        "core-wallets-list": {"wallets": [{"seed_hash": "id"}]},
                        "core-balances-get": {
                            "total_duffs": 0 if case == "cold_snapshot" else 90_000_000,
                            "unconfirmed_duffs": 0,
                        },
                        "identity-list": {"identities": []},
                        "shielded-balance-get": {"shielded_credits": 0},
                    }[tool]

                with (
                    patch.object(wallet, "ROOT", root),
                    patch.object(wallet, "STATE", path),
                    patch.object(
                        wallet, "refund_session", return_value=nullcontext(det)
                    ) as opened,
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
                    opened.assert_called_once()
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
