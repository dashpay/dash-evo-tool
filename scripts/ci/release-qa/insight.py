"""Bounded, read-only testnet Insight queries. Remote JSON is untrusted data."""

import json
import re
import subprocess
from decimal import Decimal

from logic import b58check_decode

BASE = "https://insight.testnet.networks.dash.org/insight-api/"
MAX_BYTES = 1_000_000


def address(value):
    if not isinstance(value, str) or not re.fullmatch(
        r"y[1-9A-HJ-NP-Za-km-z]{33}", value
    ):
        raise ValueError("Expected a testnet P2PKH address")
    payload = b58check_decode(value)
    if len(payload) != 21 or payload[0] != 140:
        raise ValueError("Expected a testnet P2PKH address")
    return value


def query_path(kind, value, *, utxo=False):
    if kind == "addr":
        return "addr/" + address(value) + ("/utxo" if utxo else "")
    if kind == "tx" and not utxo and re.fullmatch(r"[0-9a-fA-F]{64}", value):
        return "tx/" + value
    raise ValueError("Expected an Insight address or transaction query")


def query(kind, value, *, utxo=False, timeout=5):
    return read_json(BASE + query_path(kind, value, utxo=utxo), timeout)


def confirmed_transaction(txid, timeout):
    tx = query("tx", txid, timeout=timeout)
    confirmations = tx["confirmations"]
    if (
        tx["txid"] != txid
        or type(confirmations) is not int
        or confirmations < 0
        or (confirmations == 0 and tx.get("txlock") is not True)
    ):
        raise ValueError("The Testnet transaction is not confirmed or locked")
    return tx


def payout_output(tx, address, duffs):
    payments = [
        row for row in tx["vout"] if row["scriptPubKey"].get("addresses") == [address]
    ]
    if (
        len(payments) != 1
        or payments[0]["scriptPubKey"]["type"] != "pubkeyhash"
        or payments[0]["value"] != f"{Decimal(duffs).scaleb(-8):.8f}"
    ):
        raise ValueError("The faucet payment does not match the requested payout")
    return payments[0]


def read_json(url, timeout):
    if not 0 < timeout <= 5:
        raise ValueError("Insight request budget expired or exceeds five seconds")
    # curl >= 8.4 (Ubuntu 26.04) enforces size even without Content-Length.
    # No config, proxies, redirects or retries; max-time bounds slow streams too.
    result = subprocess.run(
        [
            "/usr/bin/curl",
            "--disable",
            "--silent",
            "--show-error",
            "--proto",
            "=https",
            "--noproxy",
            "*",
            "--request",
            "GET",
            "--max-time",
            str(timeout),
            "--max-filesize",
            str(MAX_BYTES),
            "--write-out",
            "\n%{http_code}",
            url,
        ],
        env={"PATH": "/usr/bin:/bin", "LC_ALL": "C"},
        capture_output=True,
        timeout=timeout,
    )
    if result.returncode or len(result.stdout) > MAX_BYTES + 4:
        raise RuntimeError("Insight request failed or exceeded its response limit")
    body, status = result.stdout.rsplit(b"\n", 1)
    if status != b"200":
        raise ValueError("Insight did not return HTTP 200")
    return json.loads(body)
