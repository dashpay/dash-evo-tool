"""One sequential, Testnet-only MCP stdio connection to the release binary."""

import asyncio
import json
import time
from contextlib import ExitStack, contextmanager

from logic import isolated_env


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
                raise ValueError("The fixture CLI session is no longer available")
            budget = min(timeout, deadline - time.monotonic())
            if budget <= 0:
                raise ValueError("Fixture CLI deadline expired")
            request_id += 1
            try:
                reply = loop.run(
                    asyncio.wait_for(exchange(method, params, request_id), budget)
                )
            except (TimeoutError, OSError, ValueError):
                # The server may still have the request in flight. Never start
                # another operation on this connection after losing its reply.
                usable = False
                raise ConnectionError("The fixture CLI reply was lost") from None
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
def refund_calls(root, wallet_id, deadline, open_session):
    """After wire loss, permit one fresh burner-bound connection for independent requests."""
    with ExitStack() as stack:
        try:
            client = stack.enter_context(open_session(root, deadline))
        except ConnectionError:
            client = None  # Only initialize was lost; ready() opens the replacement.
        replaced = False

        def ready(timeout):
            nonlocal client, replaced
            if timeout <= 0 or time.monotonic() >= deadline:
                raise TimeoutError("Fixture CLI deadline expired")
            if client is not None:
                return
            if replaced:
                raise ConnectionError("The replacement fixture CLI is unavailable")
            replaced = True
            fresh = stack.enter_context(open_session(root, deadline))
            # core-wallets-list checks the explicit Testnet argument set by session().
            wallets = fresh("core-wallets-list", timeout=min(timeout, 30))["wallets"]
            if not any(row["seed_hash"] == wallet_id for row in wallets):
                raise ValueError("The replacement fixture CLI cannot find the burner")
            client = fresh

        def call(tool, *, timeout, **args):
            nonlocal client, replaced
            while True:
                ready(timeout)
                try:
                    return client(tool, timeout=min(timeout, 650), **args)
                except ConnectionError:
                    client = None
                    try:
                        stack.close()
                    except Exception:
                        replaced = True
                        raise
                    if replaced or tool not in ("core-balances-get", "identity-list"):
                        raise

        yield call, ready
