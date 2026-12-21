"""Refund contract tests use mocked HTTP/CLI; never request real funds."""

import json
import os
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

os.environ.setdefault("QA_ROOT", "/tmp/release-qa-tests-unused")
import wallet

ADDRESS = "yPrynRN6ViX2rCcRL5SoSi8ntcWgdHSEaS"
REFUND_ADDRESS = "yXH5g3P9cV3mLyZChHJv1F9qUtbu3MrzEu"


class WalletTests(unittest.TestCase):
    def test_refund_address_override_default_and_unavailable(self):
        for config, override, expected in (
            ({"depositAddress": ADDRESS}, "", ADDRESS),
            ({"depositAddress": ADDRESS}, "invalid", ADDRESS),
            ({"depositAddress": "invalid"}, ADDRESS, ADDRESS),
            ({}, "", None),
            ({"depositAddress": "invalid"}, "", None),
        ):
            with self.subTest(config=config, override=override):
                with patch.dict(os.environ, QA_FAUCET_REFUND_ADDRESS=override):
                    self.assertEqual(wallet.refund_address(config), expected)

    def test_det_honors_send_timeout(self):
        with patch.object(wallet.subprocess, "run") as execute:
            execute.return_value.returncode = 0
            execute.return_value.stdout = "{}"
            wallet.det("core-funds-send", timeout=1400)
        self.assertEqual(execute.call_args.kwargs["timeout"], 1400)

    def test_faucet_requires_live_limit_and_destination_and_refuses_dry_run(self):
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

    def test_only_the_requested_confirmed_payout_can_enable_gui_spending(self):
        state = {
            "address": ADDRESS,
            "payout_duffs": wallet.FIXTURE_BUDGET_DUFFS,
            "txid": "a" * 64,
        }
        payment = {
            "value": "1.25000000",
            "scriptPubKey": {"type": "pubkeyhash", "addresses": [ADDRESS]},
            "spentTxId": None,
        }
        tx = {
            "txid": state["txid"],
            "confirmations": 0,
            "txlock": True,
            "vout": [payment],
        }
        for changes in (
            {"txlock": False},
            {"txid": "b" * 64},
            {"vout": [payment, payment]},
            {"vout": [{**payment, "value": "0.99999999"}]},
            {"vout": [{**payment, "scriptPubKey": {"addresses": [REFUND_ADDRESS]}}]},
        ):
            with (
                self.subTest(changes=changes),
                patch.object(wallet.insight, "query", return_value={**tx, **changes}),
                self.assertRaises(ValueError),
            ):
                wallet.payout_seen(state, 5)
        with patch.object(wallet.insight, "query", return_value=tx):
            self.assertEqual(wallet.payout_seen(state, 5), payment)
