"""Controller-only reconciliation for disposable Testnet fixtures."""

import re
import sqlite3
import subprocess
import time
from contextlib import closing
from decimal import Decimal
from functools import partial

import insight
from det_session import CallNotSent
from logic import b58decode

PLATFORM = "https://testnet.platform-explorer.pshenmic.dev/"
# The tagged protocol's identity withdrawal admission fee, plus the minimum
# withdrawal and 190-duff Core fee. Smaller balances cannot withdraw to Core.
WITHDRAW_FEE = 400_000_000
MIN_WITHDRAW = 1_190_000
MIN_TRANSFER_AMOUNT = 100_000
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
TRANSIENT_READ = (insight.ReadUnavailable, OSError, subprocess.TimeoutExpired)


def retry_read(read, remaining):
    """Wait briefly for an index without repeating a wallet operation."""
    end = time.monotonic() + min(60, remaining())
    while True:
        try:
            return read()
        except TRANSIENT_READ:
            left = min(end - time.monotonic(), remaining())
            if left <= 0:
                raise
            time.sleep(min(2, left))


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


def open_inventory(path):
    db = sqlite3.connect(path.as_uri() + "?mode=ro", uri=True)
    db.execute("PRAGMA trusted_schema = OFF")
    return closing(db)


def inventory(path, payout_txid, payout):
    with open_inventory(path) as db:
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
    return rows


def wallet_domains(path):
    with open_inventory(path) as db:
        require(db.execute("SELECT network FROM wallets").fetchall() == [("testnet",)])
        owned = db.execute(
            "SELECT identity_id FROM identities WHERE wallet_id IS NOT NULL"
        ).fetchall()
    return {i[0] for i in owned}


def unsupported_funds(path):
    # Native Orchard notes are in memory on this release. Look for each GUI
    # route from this run's sole payout into that pool, including spent inputs.
    # Identity -> Orchard is unsupported in the tagged GUI.
    with open_inventory(path) as db:
        checks = (
            (
                "pending_asset_lock",
                "SELECT 1 FROM asset_locks WHERE status != 'consumed' LIMIT 1",
            ),
            (
                "shielded_asset_lock",
                "SELECT 1 FROM asset_locks WHERE shielded_recipient IS NOT NULL LIMIT 1",
            ),
            (
                "funded_platform_address",
                "SELECT 1 FROM platform_addresses WHERE balance != 0 LIMIT 1",
            ),
            # A fully consumed Platform input becomes (balance=0, nonce=0).
            # Its height pin survives. Fresh, unused addresses have no pin.
            (
                "used_platform_address",
                "SELECT 1 FROM platform_addresses WHERE nonce != 0 OR as_of_height != 0 LIMIT 1",
            ),
        )
        issues = [name for name, query in checks if db.execute(query).fetchone()]
    with open_inventory(path.with_name("det-testnet-shielded.sqlite")) as db:
        if (
            db.execute("SELECT 1 FROM shielded_pending_spends LIMIT 1").fetchone()
            or db.execute(
                "SELECT 1 FROM shielded_private_payment_journal LIMIT 1"
            ).fetchone()
        ):
            issues.append("shielded_activity")
    return issues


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
    if amount < 546:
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
    except CallNotSent:
        raise
    except ERRORS:
        pass
    until = time.monotonic() + min(120, remaining())
    while time.monotonic() < until:
        try:
            if not txid:
                previous, index = next(iter(spendable))
                txid = find_spender(previous, index, remaining)
            tx = chain_tx(txid, remaining) if txid else None
        except TRANSIENT_READ:
            tx = None
        if tx:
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
    data = retry_read(
        lambda: insight.read_json(
            PLATFORM + "identity/" + identifier, min(5, remaining())
        ),
        remaining,
    )
    require(
        data["identifier"] == identifier
        and isinstance(data["balance"], str)
        and re.fullmatch(r"[0-9]{1,20}", data["balance"])
    )
    return int(data["balance"])


def require_burner_identity(state, entry):
    identity_bytes(entry["id"])
    require(
        entry["identity_type"] == "User"
        and entry["wallet_seed_hashes"] == [state["wallet_id"]]
        and type(entry["wallet_index"]) is int
        and entry["wallet_index"] >= 0
    )


def consolidation_plan(balances, multiplier):
    # One transfer to an owned identity saves a withdrawal reserve. The pinned
    # DET fee estimator reserves 8,755,720 + 10% at 1,000 permille.
    if len(balances) < 2:
        return None
    *others, (large, target) = sorted(balances)
    reserve = max(9_631_292, 9_631_292 * multiplier // 1000)
    withdrawal_fee = max(WITHDRAW_FEE, WITHDRAW_FEE * multiplier // 1000)
    donors = [
        (small - reserve, key)
        for small, key in others
        if small - reserve >= MIN_TRANSFER_AMOUNT
    ]
    if (
        not donors
        or large + sum(amount for amount, _ in donors) < withdrawal_fee + MIN_WITHDRAW
    ):
        return None
    return large, target, reserve, donors


def combine_balances(state, entries, multiplier, call, save, remaining):
    require("identity_transfers" not in state)
    if len(entries) < 2:
        return
    balances = []
    for entry in entries:
        require_burner_identity(state, entry)
        balance = identity_balance(entry["id"], remaining)
        require(
            type(entry["balance_credits"]) is int
            and entry["balance_credits"] == balance
        )
        balances.append((balance, entry["id"]))
    require(len({key for _, key in balances}) == len(entries))
    require(sum(value for value, _ in balances) <= state["payout_duffs"] * 1000)
    plan = consolidation_plan(balances, multiplier)
    if plan is None:
        return
    large, target, reserve, donors = plan
    for amount, source in donors:
        transfer_and_verify(
            state, source, target, amount, reserve, large, call, save, remaining
        )
        large += amount


def transfer_and_verify(
    state, source, target, amount, reserve, large, call, save, remaining
):
    transfer = {
        "from_identity_id": source,
        "to_identity_id": target,
        "amount_credits": amount,
    }
    record = transfer.copy()
    state.setdefault("identity_transfers", []).append(record)
    save(state)
    try:
        receipt = call(
            "identity-credits-transfer", wallet_id=state["wallet_id"], **transfer
        )
    except CallNotSent:
        state["identity_transfers"].pop()
        if not state["identity_transfers"]:
            del state["identity_transfers"]
        save(state)
        raise
    require(all(receipt[key] == value for key, value in transfer.items()))
    fee = receipt["actual_fee"]
    require(type(fee) is int and 0 <= fee <= reserve)
    expected = {source: reserve - fee, target: large + amount}
    while True:
        try:
            if all(
                identity_balance(key, remaining) == value
                for key, value in expected.items()
            ):
                break
        except TRANSIENT_READ:
            pass
        time.sleep(min(5, remaining()))
    record["actual_fee"] = fee
    save(state)


def withdraw_identity(state, entry, call, save, remaining, withdrawal_fee=WITHDRAW_FEE):
    identifier = entry["id"]
    require_burner_identity(state, entry)
    balance = identity_balance(identifier, remaining)
    require(balance <= state["payout_duffs"] * 1000)
    amount = ((balance - withdrawal_fee) // 1000) * 1000
    records = state.setdefault("identity_refunds", {})
    require(identifier not in records)
    if amount < MIN_WITHDRAW:
        require(
            entry["balance_credits"] == balance
            and balance < withdrawal_fee + MIN_WITHDRAW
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
    except CallNotSent:
        del records[identifier]
        save(state)
        raise
    except ERRORS:
        # A nonzero client exit can follow a real submission. Resolve only by
        # reading the completed withdrawal; never issue another command.
        return


def settle_identities(state, call, save, remaining, withdrawal_fee=WITHDRAW_FEE):
    pending = {
        key: rec
        for key, rec in state.get("identity_refunds", {}).items()
        if "amount_credits" in rec
    }
    cursor = None
    while pending:
        try:
            page = call(
                "platform-withdrawals-get",
                status="completed",
                limit=100,
                **({"start_after": cursor} if cursor else {}),
            )
        except (RuntimeError, subprocess.TimeoutExpired):
            time.sleep(min(10, remaining()))
            continue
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
                try:
                    residual = identity_balance(key, remaining)
                except TRANSIENT_READ:
                    continue
                if residual >= withdrawal_fee + MIN_WITHDRAW:
                    continue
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
    def remaining(end=deadline):
        seconds = end - time.monotonic()
        if seconds <= 0:
            raise TimeoutError("Burner cleanup deadline expired")
        return seconds

    def call(tool, *, budget=remaining, **params):
        try:
            allowance = budget()
        except TimeoutError as error:
            raise CallNotSent(
                "The fixture call deadline expired before dispatch"
            ) from error
        return det(tool, timeout=allowance, **params)

    def core_balance(budget):
        balance = call("core-balances-get", wallet_id=state["wallet_id"], budget=budget)
        require(
            all(
                type(balance[k]) is int and balance[k] >= 0
                for k in ("total_duffs", "unconfirmed_duffs")
            )
        )
        return balance

    state["refund"] = "unknown"
    save(state)
    (wallet,) = call("core-wallets-list")["wallets"]
    require(wallet["seed_hash"] == state["wallet_id"])
    path = root / "data/det-testnet.sqlite"
    owned = wallet_domains(path)
    errors = []
    warmed = False
    try:
        # A stalled Core sync must leave time for independent Platform refunds.
        core_deadline = time.monotonic() + remaining() * (0.50 if owned else 1)

        core_remaining = partial(remaining, core_deadline)
        core_call = partial(call, budget=core_remaining)

        balance = core_balance(core_remaining)
        warmed = True
        payout = retry_read(lambda: payout_seen(state, core_remaining), core_remaining)
        rows = inventory(path, state["txid"], payout)
        coins = retry_read(lambda: core_inputs(rows, core_remaining), core_remaining)
        total = sum(coins.values())
        require(
            total <= state["payout_duffs"]
            and total == balance["total_duffs"]
            and balance["unconfirmed_duffs"] == 0
        )
        send_core(state, coins, core_call, save, core_remaining)
    except ERRORS as error:
        errors.append(type(error).__name__)
    entries = call("identity-list")["identities"]
    listed = {identity_bytes(item["id"]) for item in entries}
    if listed != owned or len(entries) != len(listed):
        errors.append("identity_inventory")
    withdrawal_fee = WITHDRAW_FEE
    multiplier = 1000
    if owned:
        # This read starts chain sync and the proof verifier in this same
        # server. A failing Core payout check need not prevent identity refunds.
        if not warmed:
            core_balance(remaining)
        network = retry_read(
            lambda: insight.read_json(PLATFORM + "status", min(5, remaining())),
            remaining,
        )
        require(
            str(network["network"]).startswith("dash-testnet-")
            and network["indexer"]["status"] == "synced"
            and network["versions"]["protocol"]["drive"]["current"] in (14, 15)
        )
        multiplier = network["epoch"]["feeMultiplier"]
        require(
            isinstance(multiplier, str) and re.fullmatch(r"[1-9][0-9]{0,8}", multiplier)
        )
        multiplier = int(multiplier)
        withdrawal_fee = max(WITHDRAW_FEE, WITHDRAW_FEE * multiplier // 1000)
        if len(owned) > 1 and listed == owned and len(entries) == len(owned):
            # Keep time for withdrawals from unaffected identities if a
            # consolidation receipt or either indexer balance never arrives.
            transfer_remaining = partial(remaining, time.monotonic() + remaining() / 2)
            try:
                combine_balances(
                    state,
                    entries,
                    multiplier,
                    partial(call, budget=transfer_remaining),
                    save,
                    transfer_remaining,
                )
            except CallNotSent:
                # The individual withdrawals and final residual inventory cover
                # every opportunity when a planned transfer never left the CLI.
                pass
            except ERRORS:
                errors.append("unverified_identity_consolidation")
            if "identity_transfers" in state:
                entries = call("identity-list")["identities"]
                require(
                    len(entries) == len(owned)
                    and {identity_bytes(item["id"]) for item in entries} == owned
                )
                pending = state["identity_transfers"][-1]
                if "actual_fee" not in pending:
                    errors.append("unconfirmed_identity_transfer")
                    # Preserve both ends for read-only reconciliation. Other
                    # identities still have independently verifiable funds.
                    affected = {pending["from_identity_id"], pending["to_identity_id"]}
                    entries = [
                        entry for entry in entries if entry["id"] not in affected
                    ]
    for index, entry in enumerate(entries):
        try:
            require(identity_bytes(entry["id"]) in owned)
            # Share the remaining time among submissions and final settlement.
            item_remaining = partial(
                remaining, time.monotonic() + remaining() / (len(entries) - index + 1)
            )
            withdraw_identity(
                state,
                entry,
                partial(call, budget=item_remaining),
                save,
                item_remaining,
                withdrawal_fee,
            )
        except ERRORS as error:
            errors.append(type(error).__name__)
    settle_identities(state, call, save, remaining, withdrawal_fee)
    residuals = [
        (row["unwithdrawable_credits"], key)
        for key, row in state.get("identity_refunds", {}).items()
    ]
    if consolidation_plan(residuals, multiplier) is not None:
        errors.append("combined_identity_residual")
    try:
        errors.extend(unsupported_funds(path))
    except sqlite3.Error:
        errors.append("unverified_wallet_storage")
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
