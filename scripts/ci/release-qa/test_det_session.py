"""Exercise the tagged CLI's line-framed stdio contract without a network."""

import tempfile
import time
import unittest
from pathlib import Path


class DetSessionTests(unittest.TestCase):
    def test_one_testnet_session_refuses_calls_after_losing_a_reply(self):
        from det_session import session

        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            program = root / "app/dash-evo-tool/det-cli"
            program.parent.mkdir(parents=True)
            program.write_text(r"""#!/usr/bin/python3
import json, sys, time
assert sys.argv[1:] == ["serve"]
warmed = False
for line in sys.stdin:
    message = json.loads(line)
    if message["method"] == "initialize":
        result = {"protocolVersion": message["params"]["protocolVersion"], "capabilities":{"tools":{}}}
    elif message["method"] == "notifications/initialized":
        continue
    else:
        assert message["method"] == "tools/call"
        name, args = message["params"]["name"], message["params"]["arguments"]
        assert args["network"] == "testnet"
        if name == "core_balances_get":
            assert args["wallet_id"] == "burner"
            warmed = True
            result = {"structuredContent":{"total_duffs":0}}
        elif name == "platform_withdrawals_get":
            assert warmed and type(args["limit"]) is int
            result = {"structuredContent":{"withdrawals":[],"next_cursor":None}}
        elif name == "close_stream":
            sys.exit(0)
        elif name == "core_funds_send":
            with open("writes", "a") as journal:
                journal.write("attempt\n")
            time.sleep(0.15)
            result = {"structuredContent":{}}
        else:
            result = {"isError":True, "content":[{"type":"text","text":"private detail"}]}
    print(json.dumps({"jsonrpc":"2.0","id": message["id"], "result":result}),flush=True)
""")
            program.chmod(0o755)
            with session(root, time.monotonic() + 5) as call:
                self.assertEqual(
                    call("core-balances-get", wallet_id="burner", timeout=2),
                    {"total_duffs": 0},
                )
                self.assertEqual(
                    call(
                        "platform-withdrawals-get",
                        status="completed",
                        limit=100,
                        timeout=2,
                    ),
                    {"withdrawals": [], "next_cursor": None},
                )
                with self.assertRaises(RuntimeError) as error:
                    call("identity-list", timeout=2)
                self.assertNotIn("private detail", str(error.exception))
                with self.assertRaises(ConnectionError):
                    call("core-funds-send", timeout=0.05)
                with self.assertRaises(ValueError):
                    call("core-funds-send", timeout=1)
            self.assertEqual((root / "writes").read_text(), "attempt\n")

            with session(root, time.monotonic() + 5) as call:
                with self.assertRaises(ConnectionError):
                    call("close-stream", timeout=1)
                with self.assertRaises(ValueError):
                    call("core-funds-send", timeout=1)
            self.assertEqual((root / "writes").read_text(), "attempt\n")

    def test_unanswered_initialize_raises_connection_error(self):
        from det_session import session

        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            program = root / "app/dash-evo-tool/det-cli"
            program.parent.mkdir(parents=True)
            program.write_text(
                "#!/usr/bin/python3\nimport sys\nfor _ in sys.stdin:\n    pass\n"
            )
            program.chmod(0o755)
            with self.assertRaises(ConnectionError):
                with session(root, time.monotonic() + 1):
                    self.fail("The session must not open without an initialize reply")
