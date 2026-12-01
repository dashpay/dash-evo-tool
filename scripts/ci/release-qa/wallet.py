"""Deterministic burner provisioning/refund. Never log CLI output or secret input."""

import json
import os
import re
import subprocess
import sys
import time
from decimal import Decimal
from pathlib import Path
from urllib.error import HTTPError
from urllib.request import HTTPRedirectHandler, Request, build_opener

import insight
import fixture_refunds
from det_session import refund_session
from atomic import atomic_write
from logic import (
    isolated_env,
    cap_endpoint,
    cap_solve,
    payout_action,
    refund_amount,
)

FAUCET = "https://faucet.thepasta.org"
ROOT = Path(os.environ["QA_ROOT"])
STATE = ROOT / "wallet.json"
FIXTURE_BUDGET_DUFFS = 125_000_000  # Itemized in docs/gui-testing/README.md.


class NoRedirect(HTTPRedirectHandler):
    def redirect_request(self, req, fp, code, msg, headers, newurl):
        return None


def request(url, body=None):
    data = None if body is None else json.dumps(body).encode()
    req = Request(
        url,
        data=data,
        headers={
            "User-Agent": "Mozilla/5.0 release-qa",
            "Content-Type": "application/json",
        },
    )
    try:
        with build_opener(NoRedirect).open(req, timeout=30) as response:
            return response.status, json.loads(response.read(1_000_000))
    except HTTPError as error:
        try:
            return error.code, json.loads(error.read(1_000_000))
        except (ValueError, UnicodeError):
            return error.code, {}


def det(*args, phrase=None, timeout=650):
    env = isolated_env(ROOT)
    result = subprocess.run(
        [str(ROOT / "app/dash-evo-tool/det-cli"), "--standalone", *args],
        env=env,
        cwd=ROOT,
        input=phrase,
        capture_output=True,
        text=True,
        timeout=timeout,
    )
    if result.returncode:
        raise RuntimeError("det-cli command failed (output withheld)")
    return json.loads(result.stdout)


address = insight.address

CLI_SHUTDOWN_WARNING = (
    "Funds were reconciled, but the fixture CLI did not shut down cleanly."
)
REFUND_WARNING = "Refund skipped: no valid faucet depositAddress or QA_FAUCET_REFUND_ADDRESS is available. Funds remain in the disposable testnet wallet."


def refund_address(config):
    for candidate in (
        os.environ.get("QA_FAUCET_REFUND_ADDRESS", "").strip(),
        config.get("depositAddress"),
    ):
        try:
            return address(candidate)
        except (ValueError, OverflowError, TypeError):
            pass
    return None


def save(state):
    atomic_write(STATE, json.dumps(state))


def token(endpoint):
    endpoint = cap_endpoint(endpoint)
    deadline = time.monotonic() + 540  # Leave a minute for redemption/network latency.
    status, challenge = request(endpoint + "challenge", {})
    if status != 200:
        raise RuntimeError("CAP challenge unavailable")
    solutions = cap_solve(challenge["token"], challenge["challenge"], deadline=deadline)
    if time.monotonic() >= deadline:
        raise TimeoutError("CAP challenge expired before redemption")
    status, redeemed = request(
        endpoint + "redeem", {"token": challenge["token"], "solutions": solutions}
    )
    if status != 200 or not isinstance(redeemed.get("token"), str):
        raise RuntimeError("CAP redemption unavailable")
    return redeemed["token"]


def provision():
    from mnemonic import Mnemonic

    state = {"funding": "not_reached", "refund": "not_needed"}
    save(state)
    det("network-switch", "network=testnet")
    phrase = Mnemonic("english").generate(strength=256)
    result = det(
        "core-wallet-import",
        "--mnemonic-stdin",
        "network=testnet",
        "alias=release-qa",
        phrase=phrase + "\n",
    )
    del phrase
    state["wallet_id"] = result["seed_hash"]
    save(state)
    state["address"] = address(
        det(
            "core-address-create", "network=testnet", "wallet_id=" + state["wallet_id"]
        )["address"]
    )
    save(state)


def fund():
    state = json.loads(STATE.read_text())
    if (
        state.get("funding") != "not_reached"
        or state.get("payout_attempted")
        or not state.get("address")
    ):
        return
    status, config = request(FAUCET + "/api/status")
    if (
        status != 200
        or config.get("status") != "ok"
        or config.get("network") != "testnet"
    ):
        return
    destination = refund_address(config)
    if destination is None:
        return
    limit = config.get("amountLimits", {}).get("turnstileAbove")
    if type(limit) not in (int, float) or not Decimal(str(limit)).is_finite():
        return
    amount = Decimal(FIXTURE_BUDGET_DUFFS).scaleb(-8)
    if Decimal(str(limit)) < amount:
        return
    source = address(state["address"])
    if source == destination:
        raise ValueError("The burner and faucet must have different addresses")
    cap = token(config["capEndpoint"])
    # Persist uncertainty before the only payout POST, including on step re-entry.
    state.update(
        funding="unknown",
        refund="pending",
        payout_attempted=True,
        refund_address=destination,
        payout_duffs=FIXTURE_BUDGET_DUFFS,
    )
    save(state)
    status, response = request(
        FAUCET + "/api/core-faucet",
        {"address": source, "amount": float(amount), "capToken": cap},
    )
    action = payout_action(status, response)
    if action in ("sent", "replay"):
        state.update(funding=action, txid=response["txid"])
        save(state)
        deadline = time.monotonic() + 30
        while time.monotonic() < deadline:
            try:
                payout = fixture_refunds.payout_seen(
                    state, lambda: deadline - time.monotonic()
                )
                if payout["spentTxId"] is not None:
                    return
            except fixture_refunds.ERRORS:
                time.sleep(min(2, max(0, deadline - time.monotonic())))
            else:
                state["fixture_ready"] = True
                break
    elif 400 <= status < 500 or action in ("stale", "refused"):
        state.update(funding="not_reached", refund="not_needed")
    save(state)


def refund():
    deadline = time.monotonic() + 25 * 60 - 15  # Reserve final state-write time.
    # Twelve minutes for confirmation leaves 12m45s for SPV sync and the send.
    observation_deadline = deadline - (12 * 60 + 45)
    state = json.loads(STATE.read_text())
    if state.get("refund") != "pending":
        return
    if not state.get("refund_address"):
        state.update(refund="skipped_no_address", warning=REFUND_WARNING)
        save(state)
        print(REFUND_WARNING)
        return
    destination = address(state["refund_address"])
    source = address(state["address"])

    if state.get("fixture_ready") is True:
        reconciled = False
        try:
            with refund_session(ROOT, deadline, state["wallet_id"]) as call:
                fixture_refunds.sweep(state, ROOT, deadline, call, save)
                reconciled = True
        except fixture_refunds.ERRORS:
            if reconciled:
                state["cli_shutdown_warning"] = True
                save(state)
                print(CLI_SHUTDOWN_WARNING)
                return
            state["refund"] = "unknown"
            save(state)
            raise
        return

    # Legacy runs and unknown payouts only exercised the unfunded tour.
    def observe():
        remaining = observation_deadline - time.monotonic()
        if remaining <= 0:
            raise TimeoutError("Refund observation deadline expired")
        return insight.query("addr", source, utxo=True, timeout=min(5, remaining))

    try:
        while time.monotonic() < observation_deadline:
            try:
                utxos = observe()
            except (OSError, ValueError, RuntimeError, subprocess.SubprocessError):
                # Retry unavailable Insight reads within the same observation window.
                remaining = observation_deadline - time.monotonic()
                if remaining > 0:
                    time.sleep(min(30, remaining))
                continue
            if not isinstance(utxos, list) or len(utxos) > 1:
                raise ValueError("Refund needs exactly one unspent faucet output")
            if utxos:
                coin = utxos[0]
                if (
                    not isinstance(coin, dict)
                    or type(coin.get("satoshis")) is not int
                    or type(coin.get("confirmations")) is not int
                    or coin["confirmations"] < 0
                    or type(coin.get("vout")) is not int
                    or not 0 <= coin["vout"] <= 0xFFFFFFFF
                    or coin.get("address") != source
                    or not isinstance(coin.get("txid"), str)
                    or not re.fullmatch(r"[0-9a-f]{64}", coin["txid"])
                ):
                    raise ValueError("Refund UTXO is invalid")
                if (
                    state.get("txid") is not None or state.get("funding") != "unknown"
                ) and (
                    coin["txid"] != state.get("txid")
                    or coin["satoshis"] != state["payout_duffs"]
                ):
                    raise ValueError("Refund input is not the faucet payout")
                amount = refund_amount(coin["satoshis"], state["payout_duffs"])
                if coin["confirmations"] >= 1:
                    break
            remaining = observation_deadline - time.monotonic()
            if remaining > 0:
                time.sleep(min(30, remaining))
        else:
            raise TimeoutError("Refund confirmation window expired; no send attempted")
    except (
        OSError,
        ValueError,
        KeyError,
        TypeError,
        RuntimeError,
        subprocess.SubprocessError,
    ):
        state["refund"] = "unknown"
        save(state)
        raise
    state.update(refund="unknown", txid=coin["txid"])
    save(state)
    remaining = deadline - time.monotonic()
    if remaining <= 0:
        raise TimeoutError("Refund deadline expired before send; do not resend")
    result = det(
        "core-funds-send",
        "network=testnet",
        "wallet_id=" + state["wallet_id"],
        "address=" + destination,
        f"amount_duffs={amount}",
        timeout=remaining,
    )
    if not re.fullmatch(r"[0-9a-f]{64}", result.get("txid", "")):
        raise ValueError("No refund transaction ID; do not resend")
    state.update(refund="sent", refund_txid=result["txid"], refund_duffs=amount)
    save(state)


if __name__ == "__main__":
    try:
        {"pre": provision, "fund": fund, "post": refund}[sys.argv[1]]()
    except Exception as error:
        # Exception text can contain remote data or CLI input. Keep it private.
        print(f"Wallet {sys.argv[1]} incomplete: {type(error).__name__}")
        sys.exit(1)
