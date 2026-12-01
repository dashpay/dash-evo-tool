"""One sequential, Testnet-only MCP stdio connection to the release binary."""

import asyncio
import json
import time
from contextlib import ExitStack, contextmanager

from logic import isolated_env


class ReplyLost(ConnectionError):
    """A dispatched request may have completed without delivering its reply."""


class CallNotSent(ValueError):
    """The controller refused the operation before writing to the pipe."""


@contextmanager
def session(root, deadline):
    protocol = "2025-11-25"
    with asyncio.Runner() as loop:
        process = loop.run(
            asyncio.create_subprocess_exec(
                str(root / "app/dash-evo-tool/det-cli"),
                "serve",
                cwd=root,
                env=isolated_env(root),
                stdin=asyncio.subprocess.PIPE,
                stdout=asyncio.subprocess.PIPE,
                stderr=asyncio.subprocess.DEVNULL,
                limit=1_000_000,
            )
        )
        request_id = 0
        usable = True

        async def send(message):
            process.stdin.write(
                json.dumps({"jsonrpc": "2.0", **message}).encode() + b"\n"
            )
            await process.stdin.drain()

        async def exchange(method, params, sequence):
            await send({"id": sequence, "method": method, "params": params})
            while True:
                line = await process.stdout.readline()
                if not line:
                    raise ValueError("The fixture CLI closed its output")
                response = json.loads(line)
                if not isinstance(response, dict) or response.get("jsonrpc") != "2.0":
                    raise ValueError("Invalid fixture CLI response")
                if "id" not in response and str(response.get("method", "")).startswith(
                    "notifications/"
                ):
                    continue
                if type(response.get("id")) is not int or response["id"] != sequence:
                    raise ValueError("Unexpected fixture CLI response ID")
                return response

        def request(method, params, timeout):
            nonlocal request_id, usable
            if not usable:
                raise CallNotSent("The fixture CLI session is no longer available")
            budget = min(timeout, deadline - time.monotonic())
            if budget <= 0:
                raise CallNotSent("Fixture CLI deadline expired")
            request_id += 1
            try:
                reply = loop.run(
                    asyncio.wait_for(exchange(method, params, request_id), budget)
                )
            except (TimeoutError, OSError, ValueError):
                # The server may still have the request in flight. Never start
                # another operation on this connection after losing its reply.
                usable = False
                raise ReplyLost("The fixture CLI reply was lost") from None
            if "error" in reply:
                raise RuntimeError("The fixture CLI rejected the request")
            if not isinstance(reply.get("result"), dict):
                raise ValueError("Missing fixture CLI result")
            return reply["result"]

        def call(tool, *, timeout, **args):
            result = request(
                "tools/call",
                {
                    "name": tool.replace("-", "_"),
                    "arguments": {**args, "network": "testnet"},
                },
                timeout,
            )
            if result.get("isError", False) is not False:
                raise RuntimeError("The fixture CLI could not complete the tool")
            if not isinstance(result.get("structuredContent"), dict):
                raise ValueError("Missing fixture CLI tool output")
            return result["structuredContent"]

        try:
            init = request(
                "initialize",
                {
                    "protocolVersion": protocol,
                    "capabilities": {},
                    "clientInfo": {"name": "release-qa", "version": "1"},
                },
                10,
            )
            if init.get("protocolVersion") != protocol or "tools" not in init.get(
                "capabilities", {}
            ):
                raise ValueError(
                    "The fixture CLI did not negotiate the required protocol"
                )
            loop.run(
                asyncio.wait_for(
                    send({"method": "notifications/initialized"}),
                    min(5, max(0, deadline - time.monotonic())),
                )
            )
            yield call
        finally:
            # EOF lets the tagged server drain its wallet persister before exit.
            process.stdin.close()

            async def finish():
                # A timed-out request may still emit a full page. Draining
                # without retaining it lets the child finish writing and exit.
                while await process.stdout.read(64_000):
                    pass
                return await process.wait()

            try:
                code = loop.run(asyncio.wait_for(finish(), 5))
            except TimeoutError:
                if process.returncode is None:
                    process.kill()
                code = loop.run(asyncio.wait_for(finish(), 5))
                if usable:
                    raise
            if code and usable:
                raise RuntimeError("The fixture CLI did not exit cleanly")


@contextmanager
def refund_session(root, deadline, wallet_id):
    """Reap a broken CLI and verify the same burner before continuing once."""
    reads = {
        "core-wallets-list",
        "core-balances-get",
        "identity-list",
        "platform-withdrawals-get",
    }
    with ExitStack() as processes:
        active = processes.enter_context(session(root, deadline))
        recovery_started = False
        unavailable_ids = set()

        def call(tool, *, timeout, **args):
            nonlocal active, recovery_started
            end = min(deadline, time.monotonic() + timeout)

            def budget():
                seconds = end - time.monotonic()
                if seconds <= 0:
                    raise CallNotSent("No time remains for fixture verification")
                return seconds

            if active is None or recovery_started:
                # The sweep has already authenticated each withdrawal's owner
                # and recorded its intent. Never resume Core sends or transfers.
                if tool not in reads and not (
                    tool == "identity-credits-withdraw"
                    and args.get("wallet_id") == wallet_id
                    and args.get("identity_id")
                    and args["identity_id"] not in unavailable_ids
                ):
                    raise CallNotSent("The write cannot safely follow a lost reply")
            if active is None:
                if recovery_started:
                    raise CallNotSent("The replacement fixture CLI is unavailable")
                recovery_started = True
                try:
                    processes.close()
                    budget()
                    new = processes.enter_context(session(root, deadline))
                    inventory = new("core-wallets-list", timeout=budget())
                    if [row["seed_hash"] for row in inventory["wallets"]] != [
                        wallet_id
                    ]:
                        raise ValueError("Unexpected burner")
                    balance = new(
                        "core-balances-get", wallet_id=wallet_id, timeout=budget()
                    )
                    if not all(
                        type(balance[k]) is int and balance[k] >= 0
                        for k in ("total_duffs", "unconfirmed_duffs")
                    ):
                        raise ValueError("Invalid balance")
                except (
                    OSError,
                    RuntimeError,
                    ValueError,
                    KeyError,
                    TypeError,
                ) as error:
                    raise CallNotSent(
                        "The replacement fixture CLI could not verify the burner"
                    ) from error
                active = new
            allowance = budget()
            if tool == "identity-credits-withdraw":
                unavailable_ids.add(args["identity_id"])
            try:
                return active(tool, timeout=allowance, **args)
            except ReplyLost:
                active = None
                if tool == "identity-credits-transfer":
                    unavailable_ids.update(
                        (args["from_identity_id"], args["to_identity_id"])
                    )
                if tool not in reads or recovery_started:
                    raise
                # Only reads can be replayed. A write moves on to reconciliation.
                return call(tool, timeout=budget(), **args)

        yield call
