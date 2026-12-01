"""Controller-only reconciliation for disposable Testnet fixtures."""

import re
import sqlite3
import subprocess
import time
from decimal import Decimal

import insight
from logic import b58decode

PLATFORM = "https://testnet.platform-explorer.pshenmic.dev/"
# The tagged protocol's identity withdrawal admission fee, plus the minimum
# withdrawal and 190-duff Core fee. Smaller balances cannot withdraw to Core.
WITHDRAW_FEE = 400_000_000
MIN_WITHDRAW = 1_190_000
ERRORS = (
    ValueError,
    KeyError,
    IndexError,
    TypeError,
    OSError,
    RuntimeError,
    sqlite3.Error,
    subprocess.SubprocessError,
)


def require(condition):
    if not condition:
        raise ValueError("Burner refund evidence is missing or inconsistent")


def tx_id(value):
    require(isinstance(value, str) and re.fullmatch(r"[a-f0-9]{64}", value))
    return value


def positive_int(n):
    return type(n) is int and n > 0


def chain_tx(txid, remaining):
    tx = insight.query("tx", tx_id(txid), timeout=min(5, remaining()))
    require(tx["txid"] == txid)
    return tx


def verified(tx):
    return (
        type(tx.get("confirmations")) is int
        and tx["confirmations"] >= 0
        and (tx["confirmations"] > 0 or tx.get("txlock") is True)
    )


def payout_seen(state, remaining):
    tx = chain_tx(state["txid"], remaining)
    payments = [
        row
        for row in tx["vout"]
        if row["scriptPubKey"].get("addresses") == [state["address"]]
    ]
    require(
        verified(tx)
        and len(payments) == 1
        and payments[0]["scriptPubKey"]["type"] == "pubkeyhash"
        and payments[0]["value"] == f"{Decimal(state['payout_duffs']).scaleb(-8):.8f}"
    )
    return payments[0]


def inventory(path, payout_txid, payout):
    # Read only public wallet metadata after GUI shutdown. The file is the
    # tagged platform-wallet persister, not DET's obsolete utxos table.
    with sqlite3.connect(path.as_uri() + "?mode=ro", uri=True) as db:
        db.execute("PRAGMA trusted_schema = OFF")
        require(db.execute("SELECT network FROM wallets").fetchall() == [("testnet",)])
        # A cold or incompatible wallet must not pass cleanup with an empty inventory.
        funding_rows = db.execute(
            "SELECT value,script,spent FROM core_utxos WHERE substr(outpoint,2,32)=?",
            (bytes.fromhex(payout_txid)[::-1],),
        ).fetchall()
        require(
            (
                int(Decimal(payout["value"]) * 100_000_000),
                bytes.fromhex(payout["scriptPubKey"]["hex"]),
                int(payout["spentTxId"] is not None),
            )
            in funding_rows
        )
        rows = db.execute(
            "SELECT outpoint,value,script FROM core_utxos WHERE spent=0"
        ).fetchall()
        unsettled = db.execute(
            "SELECT count(*) FROM asset_locks WHERE status != 'consumed'"
        ).fetchone()[0]
        platform = db.execute(
            "SELECT count(*) FROM platform_addresses WHERE balance != 0"
        ).fetchone()[0]
        owned = db.execute(
            "SELECT identity_id FROM identities WHERE wallet_id IS NOT NULL"
        ).fetchall()
    return rows, {i[0] for i in owned}, unsettled, platform


def core_inputs(rows, remaining):
    inputs = {}
    transactions = {}
    for key, value, script in rows:
        # platform-wallet-storage's bincode OutPoint is a length-prefixed
        # 32-byte txid followed by a little-endian unsigned varint.
        require(isinstance(key, bytes) and len(key) >= 34 and key[0] == 32)
        txid = key[1:33][::-1].hex()
        marker = key[33]
        size = {251: 2, 252: 4}.get(marker, 0)
        require(marker <= 252 and len(key) == 34 + size)
        index = int.from_bytes(key[34:], "little") if size else marker
        require(
            positive_int(value)
            and isinstance(script, bytes)
            and len(script) == 25
            and script[:3] == b"\x76\xa9\x14"
            and script[-2:] == b"\x88\xac"
        )
        if txid not in transactions:
            transactions[txid] = chain_tx(txid, remaining)
        tx = transactions[txid]
        require(verified(tx) and index < len(tx["vout"]))
        out = tx["vout"][index]
        require(
            out["n"] == index
            and out["spentTxId"] is None
            and out["scriptPubKey"]["hex"] == script.hex()
            and out["value"] == f"{Decimal(value).scaleb(-8):.8f}"
        )
        require((txid, index) not in inputs)
        inputs[txid, index] = value
    return inputs


def find_spender(previous, index, remaining):
    origin = chain_tx(previous, remaining)["vout"][index]
    require(type(origin["n"]) is int and origin["n"] == index)
    if origin.get("spentTxId"):
        return tx_id(origin["spentTxId"])
    # The spend may be InstantSend-locked while the funding transaction's
    # spent index is still empty. Look only at the input address's recent txs.
    (source,) = origin["scriptPubKey"]["addresses"]
    history = insight.query(
        "addr", insight.address(source), timeout=min(5, remaining())
    )
    require(history["addrStr"] == source and isinstance(history["transactions"], list))
    for candidate in history["transactions"][:10]:
        if candidate == previous:
            continue
        tx = chain_tx(candidate, remaining)
        if any(v.get("txid") == previous and v.get("vout") == index for v in tx["vin"]):
            return candidate
    return None


def send_core(state, inputs, call, save, remaining):
    # key-wallet P2PKH builder reserves 78 + 148*N duffs with change.
    # Inputs worth at most their own fee cannot increase the refund.
    spendable = {k: v for k, v in inputs.items() if v > 148}
    amount = sum(spendable.values()) - 78 - 148 * len(spendable)
    if amount <= 546:
        state["core_dust_duffs"] = sum(inputs.values())
        save(state)
        return
    require(len(spendable) <= 500)
    state["refund_duffs"] = amount
    state["core_dust_duffs"] = sum(inputs.values()) - sum(spendable.values())
    save(state)
    txid = None
    try:
        result = call(
            "core-funds-send",
            wallet_id=state["wallet_id"],
            address=state["refund_address"],
            amount_duffs=amount,
        )
        txid = tx_id(result["txid"])
    except ERRORS:
        pass
    until = time.monotonic() + min(120, remaining())
    while time.monotonic() < until:
        if not txid:
            previous, index = next(iter(spendable))
            txid = find_spender(previous, index, remaining)
        if txid:
            tx = chain_tx(txid, remaining)
            if verified(tx):
                actual = {}
                for item in tx["vin"]:
                    key = (tx_id(item["txid"]), item["vout"])
                    require(
                        type(key[1]) is int
                        and key not in actual
                        and positive_int(item["valueSat"])
                    )
                    actual[key] = item["valueSat"]
                (out,) = tx["vout"]
                require(
                    actual == spendable
                    and out["scriptPubKey"]["type"] == "pubkeyhash"
                    and out["scriptPubKey"]["addresses"] == [state["refund_address"]]
                    and out["value"] == f"{Decimal(amount).scaleb(-8):.8f}"
                )
                state["refund_txid"] = txid
                save(state)
                return
        time.sleep(min(5, remaining(), max(0, until - time.monotonic())))
    raise ValueError("Core refund settlement is unknown")


def identity_bytes(identifier):
    require(isinstance(identifier, str) and 32 <= len(identifier) <= 44)
    raw = b58decode(identifier)
    require(len(raw) == 32)
    return raw


def identity_balance(identifier, remaining):
    identity_bytes(identifier)
    data = insight.read_json(PLATFORM + "identity/" + identifier, min(5, remaining()))
    require(
        data["identifier"] == identifier
        and isinstance(data["balance"], str)
        and re.fullmatch(r"[0-9]{1,20}", data["balance"])
    )
    return int(data["balance"])


def withdraw_identity(state, entry, call, save, remaining, withdrawal_fee=WITHDRAW_FEE):
    identifier = entry["id"]
    identity_bytes(identifier)
    require(
        entry["identity_type"] == "User"
        and entry["wallet_seed_hashes"] == [state["wallet_id"]]
        and type(entry["wallet_index"]) is int
        and entry["wallet_index"] >= 0
    )
    balance = identity_balance(identifier, remaining)
    require(balance <= state["payout_duffs"] * 1000)
    amount = ((balance - withdrawal_fee) // 1000) * 1000
    records = state.setdefault("identity_refunds", {})
    require(identifier not in records)
    if amount < MIN_WITHDRAW:
        require(
            entry["balance_credits"] == balance
            and balance < WITHDRAW_FEE + MIN_WITHDRAW
        )
        records[identifier] = {"unwithdrawable_credits": balance}
        save(state)
        return
    record = {"amount_credits": amount, "started_ms": time.time_ns() // 1_000_000}
    records[identifier] = record
    save(state)
    # A queue receipt establishes submission. Only the completed withdrawal
    # document and the post-withdrawal balance establish settlement.
    try:
        call(
            "identity-credits-withdraw",
            wallet_id=state["wallet_id"],
            identity_id=identifier,
            to_address=state["refund_address"],
            amount_credits=amount,
        )
    except ERRORS:
        # A nonzero client exit can follow a real submission. Resolve only by
        # reading the completed withdrawal; never issue another command.
        return


def settle_identities(state, call, save, remaining):
    pending = {
        key: rec
        for key, rec in state.get("identity_refunds", {}).items()
        if "amount_credits" in rec
    }
    cursor = None
    while pending:
        page = call(
            "platform-withdrawals-get",
            status="completed",
            limit=100,
            **({"start_after": cursor} if cursor else {}),
        )
        for doc in page["withdrawals"]:
            key = doc["owner_id"]
            record = pending.get(key)
            if (
                record
                and doc["address"] == state["refund_address"]
                and doc["amount_credits"] == record["amount_credits"]
                and doc["status"] == "complete"
                and type(doc["created_at_ms"]) is int
                and doc["created_at_ms"] >= record["started_ms"]
            ):
                identity_bytes(doc["document_id"])
                residual = identity_balance(key, remaining)
                require(residual < WITHDRAW_FEE + MIN_WITHDRAW)
                record.update(
                    document_id=doc["document_id"], unwithdrawable_credits=residual
                )
                save(state)
                del pending[key]
        if pending:
            cursor = page["next_cursor"]
            if cursor is None:
                time.sleep(min(10, remaining()))
            else:
                identity_bytes(cursor)


def sweep(state, root, deadline, det, save):
    def remaining():
        seconds = deadline - time.monotonic()
        if seconds <= 0:
            raise TimeoutError("Burner cleanup deadline expired")
        return seconds

    def call(tool, **params):
        return det(
            tool,
            "network=testnet",
            *(f"{key}={value}" for key, value in params.items()),
            timeout=remaining(),
        )

    state["refund"] = "unknown"
    save(state)
    payout = payout_seen(state, remaining)
    (wallet,) = call("core-wallets-list")["wallets"]
    require(wallet["seed_hash"] == state["wallet_id"])
    balance = call("core-balances-get", wallet_id=state["wallet_id"])
    rows, owned, locks, platform = inventory(
        root / "data/det-testnet.sqlite", state["txid"], payout
    )
    errors = []
    try:
        coins = core_inputs(rows, remaining)
        total = sum(coins.values())
        require(
            total <= state["payout_duffs"]
            and type(balance["total_duffs"]) is int
            and total == balance["total_duffs"]
            and type(balance["unconfirmed_duffs"]) is int
            and balance["unconfirmed_duffs"] == 0
        )
        send_core(state, coins, call, save, remaining)
    except ERRORS as error:
        errors.append(type(error).__name__)
    entries = call("identity-list")["identities"]
    if {identity_bytes(item["id"]) for item in entries} != owned:
        errors.append("identity_inventory")
    if owned:
        network = insight.read_json(PLATFORM + "status", min(5, remaining()))
        require(
            str(network["network"]).startswith("dash-testnet-")
            and network["indexer"]["status"] == "synced"
            and network["versions"]["protocol"]["drive"]["current"] in (14, 15)
        )
        multiplier = network["epoch"]["feeMultiplier"]
        require(
            isinstance(multiplier, str) and re.fullmatch(r"[1-9][0-9]{0,8}", multiplier)
        )
        withdrawal_fee = max(WITHDRAW_FEE, WITHDRAW_FEE * int(multiplier) // 1000)
    for entry in entries:
        try:
            require(identity_bytes(entry["id"]) in owned)
            withdraw_identity(state, entry, call, save, remaining, withdrawal_fee)
        except ERRORS as error:
            errors.append(type(error).__name__)
    settle_identities(state, call, save, remaining)
    shielded = call("shielded-balance-get", wallet_id=state["wallet_id"])
    require(type(shielded["shielded_credits"]) is int)
    if locks:
        errors.append("pending_asset_lock")
    if platform:
        errors.append("funded_platform_address")
    if shielded["shielded_credits"]:
        errors.append("funded_shielded_pool")
    if errors:
        state["refund_issues"] = errors
        save(state)
        raise ValueError("Some burner funds could not be reconciled")
    paid_identity = any(
        "document_id" in rec for rec in state.get("identity_refunds", {}).values()
    )
    state["refund"] = (
        "sent" if "refund_txid" in state or paid_identity else "not_needed"
    )
    save(state)
