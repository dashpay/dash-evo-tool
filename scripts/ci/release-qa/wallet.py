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
from atomic import atomic_write
from logic import (
    b58check_decode,
    isolated_env,
    cap_endpoint,
    cap_solve,
    payout_action,
    refund_amount,
)

FAUCET = "https://faucet.thepasta.org"
ROOT = Path(os.environ["QA_ROOT"])
STATE = ROOT / "wallet.json"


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
    if state.get("funding") != "not_reached" or not state.get("address"):
        return
    status, config = request(FAUCET + "/api/status")
    if status != 200 or config.get("network") != "testnet":
        return
    state["refund_address"] = refund_address(config)
    if state["refund_address"] is None:
        state["warning"] = REFUND_WARNING
    state["payout_duffs"] = int(Decimal(str(config["coreFaucetAmount"])) * 100_000_000)
    if not 0 < state["payout_duffs"] <= 100_000_000:
        raise ValueError("Faucet payout exceeds the 1 tDASH burner cap")
    for _ in range(5):
        cap = token(config["capEndpoint"])
        # Persist uncertainty BEFORE sending: a lost response must never be retried.
        state.update(funding="unknown", refund="pending")
        save(state)
        status, response = request(
            FAUCET + "/api/core-faucet",
            {"address": state["address"], "capToken": cap},
        )
        action = payout_action(status, response)
        if action in ("sent", "replay"):
            state.update(funding=action, txid=response["txid"])
            save(state)
            return
        if 400 <= status < 500 or action in ("stale", "refused"):
            state.update(funding="not_reached", refund="not_needed")
            save(state)
        if action != "stale":
            return
    state["funding"] = "not_reached"
    save(state)


def observed_refund(coin, destination, amount, deadline):
    # Allow for explorer indexing and InstantSend, within the original POST budget.
    deadline = min(deadline, time.monotonic() + 120)
    expected_script = f"76a914{b58check_decode(destination)[1:].hex()}88ac"

    def read(kind, value):
        remaining = deadline - time.monotonic()
        if remaining <= 0:
            raise TimeoutError("Refund evidence window expired")
        return insight.query(kind, value, timeout=min(5, remaining))

    while time.monotonic() < deadline:
        try:
            history = read("addr", coin["address"])
            txids = history["transactions"]
            # The disposable address must have exactly the payout and its spend.
            if (
                history["addrStr"] == coin["address"]
                and isinstance(txids, list)
                and len(txids) == 2
                and coin["txid"] in txids
            ):
                (txid,) = (
                    candidate for candidate in txids if candidate != coin["txid"]
                )
                tx = read("tx", txid)
                (vin,) = tx["vin"]
                (vout,) = tx["vout"]
                script = vout["scriptPubKey"]
                confirmed = tx.get("confirmations")
                if (
                    re.fullmatch(r"[0-9a-f]{64}", txid)
                    and tx["txid"] == txid
                    and vin["txid"] == coin["txid"]
                    and type(vin["vout"]) is int
                    and vin["vout"] == coin["vout"]
                    and vin["addr"] == coin["address"]
                    and type(vin["valueSat"]) is int
                    and vin["valueSat"] == coin["satoshis"]
                    and script["type"] == "pubkeyhash"
                    and script["addresses"] == [destination]
                    and script["hex"] == expected_script
                    and vout["value"] == f"{Decimal(amount).scaleb(-8):.8f}"
                    and type(confirmed) is int
                    and confirmed >= 0
                    and (confirmed > 0 or tx.get("txlock") is True)
                    and time.monotonic() < deadline
                ):
                    return txid
        except (
            KeyError,
            TypeError,
            ValueError,
            OSError,
            RuntimeError,
            subprocess.SubprocessError,
        ):
            pass
        time.sleep(max(0, min(5, deadline - time.monotonic())))
    raise RuntimeError("Could not verify the refund on testnet; do not resend")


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

    # The burner address is fresh per run; require a single confirmed output.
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
    try:
        result = det(
            "core-funds-send",
            "network=testnet",
            "wallet_id=" + state["wallet_id"],
            "address=" + destination,
            f"amount_duffs={amount}",
            timeout=remaining,
        )
    except RuntimeError:
        txid = observed_refund(coin, destination, amount, deadline)
    else:
        txid = result.get("txid", "")
        if not re.fullmatch(r"[0-9a-f]{64}", txid):
            raise ValueError("No refund transaction ID; do not resend")
    state.update(refund="sent", refund_txid=txid, refund_duffs=amount)
    save(state)


if __name__ == "__main__":
    try:
        {"pre": provision, "fund": fund, "post": refund}[sys.argv[1]]()
    except Exception as error:
        # Exception text can contain remote data or CLI input. Keep it private.
        print(f"Wallet {sys.argv[1]} incomplete: {type(error).__name__}")
        sys.exit(1)
