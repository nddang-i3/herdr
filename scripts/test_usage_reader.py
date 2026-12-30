"""Provider contracts using synthetic data only."""

import datetime as dt
import json
from pathlib import Path
import runpy
import subprocess
import unittest
from unittest.mock import patch

reader = runpy.run_path(str(Path(__file__).resolve().parents[1] / "src/client/shell/usage/reader.py"))
claude, parse_usage, commands = (reader[name] for name in ("claude", "parse_usage", "commands"))

NOW = dt.datetime.fromisoformat("2026-12-30T23:30:00+00:00").timestamp()
EXAMPLE = """Current session: 10% used · resets 1:30am (UTC)
Current week (all models): 6% used · day 3 of 7 · resets Jan 3, 2027, 4am (UTC)
Current week (Fable): 2% used · resets Jan 3, 4am (UTC)
What's contributing to your usage?
Current week (ignored): 30% used
"""


class ReaderTests(unittest.TestCase):
    def test_summary(self):
        out = parse_usage(EXAMPLE, NOW)
        self.assertEqual(set(out), {"", "Fable"})
        self.assertEqual(out[""]["5h"], [90, NOW + 7200])
        self.assertEqual(out[""]["week"], [94, 1798948800])
        self.assertEqual(out["Fable"]["week"], [98, 1798948800])
        self.assertNotIn("5h", out["Fable"])

    def test_missing_reset_and_same_year(self):
        out = parse_usage(
            "Current week: 7% used · resets Dec 31, 11:30pm (UTC)\nCurrent week (Fable): 12% used",
            NOW,
        )
        self.assertEqual(out[""]["week"], [93, NOW + 86400])
        self.assertEqual(out["Fable"], {"week": [88, None]})

    def test_noninteractive(self):
        def run(*cmd):
            if cmd[1] == "auth":
                return subprocess.CompletedProcess(
                    cmd, 0, '{"loggedIn":true,"email":"a@example.com"}'
                )
            self.assertEqual(
                cmd,
                (
                    "claude",
                    "-p",
                    "/usage",
                    "--no-session-persistence",
                    "--settings",
                    '{"disableAllHooks":true}',
                    "--strict-mcp-config",
                    "--tools",
                    "",
                ),
            )
            return subprocess.CompletedProcess(cmd, 0, EXAMPLE)

        self.assertIn("Fable", claude(run)[1])

    def test_service_deadline(self):
        with (
            patch("time.monotonic", return_value=100),
            patch("subprocess.run") as runner,
        ):
            commands(104)("/usr/bin/systemd-run", "--user", "agy", "usage")
            args = runner.call_args.args[0]
            self.assertIn("--property=RuntimeMaxSec=3000ms", args)
            self.assertIn("--property=TimeoutStopSec=500ms", args)
            self.assertIn("--property=KillMode=control-group", args)
            self.assertEqual(runner.call_args.kwargs["timeout"], 4)
            with self.assertRaises(TimeoutError):
                commands(100.5)("/usr/bin/systemd-run", "--user", "agy", "usage")
            runner.assert_called_once()
            commands(110)("agy", "usage")
            self.assertEqual(runner.call_args.args[0], ("agy", "usage"))


    def test_claude_account_change(self):
        emails = iter(["one@example.com", "two@example.com"])

        def run(*cmd):
            text = EXAMPLE
            if cmd[1] == "auth":
                text = json.dumps({"loggedIn": True, "email": next(emails)})
            return subprocess.CompletedProcess(cmd, 0, text)

        self.assertEqual(claude(run), ("Login changed", {}))

    def test_desktop_uses_same_login_and_quota_context(self):
        def run(*cmd):
            if cmd[0] != "/usr/bin/systemd-run":
                self.assertEqual(cmd[-2:], ("login", "--status"))
                return subprocess.CompletedProcess(cmd, 1, "not signed in", "")
            if cmd[-1] == "--status":
                return subprocess.CompletedProcess(cmd, 0, "Signed in as a@example.com", "")
            self.assertEqual(cmd[-2:], ("usage", "--json"))
            group = {"name": "Gemini Models", "buckets": [
                {"name": "Five hour", "remaining_fraction": .76},
                {"name": "Weekly", "window": "weekly", "remaining_fraction": .44},
            ]}
            text = json.dumps({"command": {"data": {"groups": [group]}}})
            return subprocess.CompletedProcess(cmd, 0, text)

        with patch("os.access", return_value=True), patch("sys.platform", "linux"):
            self.assertEqual(reader["agy"](run), ("a@example.com", {
                "Gemini": {"5h": [76, None], "week": [44, None]}
            }))
