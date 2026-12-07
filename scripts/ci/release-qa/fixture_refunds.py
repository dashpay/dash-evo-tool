"""One write per Testnet refund, followed by one public observation per plan."""

import re
import subprocess
import time
from datetime import datetime, timezone
from decimal import Decimal

import insight
from logic import b58check_decode, b58decode

PLATFORM = "https://testnet.platform-explorer.pshenmic.dev/identity/"
# key-wallet's normal fee is 1 duff/byte: up to 500 P2PKH inputs at 148 bytes
# each, plus the faucet output, change and transaction overhead.
CORE_FEE_RESERVE_DUFFS = 75_000
WITHDRAW_FEE = 400_000_000
MIN_WITHDRAW = 1_190_000
ERRORS = (
    ValueError,
    KeyError,
    TypeError,
    AttributeError,
    OSError,
    RuntimeError,
    subprocess.SubprocessError,
)


def submit_refunds(state, call, save, deadline):
    wallet_id = state["wallet_id"]
    destination = state["refund_address"]
    payout = state["payout_duffs"]
    records = state["refunds"]

    def submit(key, tool, **params):
        record = {
            "status": "unknown",
            "plan": {"wallet_id": wallet_id, **params},
            "started_at": datetime.now(timezone.utc).isoformat(timespec="milliseconds"),
        }
        records[key] = record
        save(state)
        try:
            result = call(tool, timeout=deadline - time.monotonic(), **record["plan"])
            if key == "core" and re.fullmatch(r"[a-f0-9]{64}", result["txid"]):
                record["txid"] = result["txid"]
                save(state)
        except ERRORS:
            pass  # The journal remains authoritative even if dispatch was unavailable.

    complete = True
    entries = []
    funded_gui = state.get("fixture_ready") is True
    if funded_gui:
        try:
            entries = call("identity-list", timeout=deadline - time.monotonic())[
                "identities"
            ]
            if not isinstance(entries, list):
                raise ValueError("Invalid DET identity list")
        except ERRORS:
            entries = []
            complete = False

    try:
        balance = call(
            "core-balances-get",
            wallet_id=wallet_id,
            timeout=deadline - time.monotonic(),
        )["total_duffs"]
        if type(balance) is not int or not 0 <= balance <= payout:
            raise ValueError("Invalid burner balance")
        amount = balance - CORE_FEE_RESERVE_DUFFS
        if amount >= 546:
            submit(
                "core",
                "core-funds-send",
                address=destination,
                amount_duffs=amount,
            )
        elif not funded_gui:
            complete = False  # The faucet payment could still arrive after POST.
    except ERRORS:
        complete = False

    for entry in entries:
        try:
            key = entry["id"]
            if entry["wallet_seed_hashes"] != [wallet_id]:
                raise ValueError("Foreign identity")
            if (
                not isinstance(key, str)
                or not 32 <= len(key) <= 44
                or len(b58decode(key)) != 32
            ):
                raise ValueError("Invalid identity ID")
            if key in records:
                continue
            data = insight.read_json(
                PLATFORM + key, min(5, deadline - time.monotonic())
            )
            if data["identifier"] != key or not re.fullmatch(
                r"[0-9]{1,20}", data["balance"]
            ):
                raise ValueError("Invalid identity balance")
            credits = int(data["balance"])
            if credits > payout * 1000:
                raise ValueError("Identity balance exceeds the faucet payout")
            amount = (credits - WITHDRAW_FEE) // 1000 * 1000
            if amount >= MIN_WITHDRAW:
                submit(
                    key,
                    "identity-credits-withdraw",
                    identity_id=key,
                    to_address=destination,
                    amount_credits=amount,
                )
        except ERRORS:
            complete = False
    return complete


def observed_core_refund(state, plan, deadline):
    payout = state.get("txid")
    if not isinstance(payout, str) or not re.fullmatch(r"[a-f0-9]{64}", payout):
        return None

    def timeout():
        return min(5, deadline - time.monotonic())

    source = state["address"]
    history = insight.query("addr", source, timeout=timeout())
    txids = history["transactions"]
    if (
        history["addrStr"] != source
        or not isinstance(txids, list)
        or len(txids) != 2
        or payout not in txids
    ):
        return None
    (refund,) = (txid for txid in txids if txid != payout)
    if not re.fullmatch(r"[a-f0-9]{64}", refund):
        return None
    original = insight.confirmed_transaction(payout, timeout())
    coin = insight.payout_output(original, source, state["payout_duffs"])
    if (
        not original["confirmations"]
        or type(coin["n"]) is not int
        or not 0 <= coin["n"] <= 0xFFFFFFFF
    ):
        return None
    tx = insight.confirmed_transaction(refund, timeout())
    (vin,) = tx["vin"]
    (vout,) = tx["vout"]
    script = vout["scriptPubKey"]
    destination = plan["address"]
    if (
        vin["txid"] == payout
        and type(vin["vout"]) is int
        and vin["vout"] == coin["n"]
        and vin["addr"] == source
        and type(vin["valueSat"]) is int
        and vin["valueSat"] == state["payout_duffs"]
        and script["type"] == "pubkeyhash"
        and script["addresses"] == [destination]
        and script["hex"] == f"76a914{b58check_decode(destination)[1:].hex()}88ac"
        and vout["value"] == f"{Decimal(plan['amount_duffs']).scaleb(-8):.8f}"
        and time.monotonic() < deadline
    ):
        return refund
    return None


def confirmed(key, record, timeout):
    plan = record["plan"]
    if key == "core":
        tx = insight.confirmed_transaction(record["txid"], timeout)
        amount = f"{Decimal(plan['amount_duffs']).scaleb(-8):.8f}"
        return any(
            row["scriptPubKey"].get("addresses") == [plan["address"]]
            and row["value"] == amount
            for row in tx["vout"]
        )
    docs = insight.read_json(PLATFORM + key + "/withdrawals", timeout)["resultSet"]
    return any(
        doc["sender"] == key
        and doc["withdrawalAddress"] == plan["to_address"]
        and doc["amount"] == plan["amount_credits"]
        and doc["status"] == "COMPLETE"
        and datetime.fromisoformat(doc["timestamp"])
        >= datetime.fromisoformat(record["started_at"])
        for doc in docs
    )


def check_refunds(state, complete, save, deadline):
    for key, record in state["refunds"].items():
        try:
            if key == "core" and "txid" not in record:
                txid = observed_core_refund(state, record["plan"], deadline)
                if txid:
                    record.update(status="sent", txid=txid)
                    continue
            elif confirmed(key, record, min(5, deadline - time.monotonic())):
                record["status"] = "sent"
                continue
        except ERRORS:
            pass
        complete = False
    if complete:
        state["refund"] = "sent" if state["refunds"] else "not_needed"
    save(state)
