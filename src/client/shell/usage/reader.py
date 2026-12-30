"""Read active CLI accounts and emit one JSON line per provider."""

import concurrent.futures
import datetime as dt
import json
import os
import re
import select
import shutil
import subprocess
import sys
import time
from zoneinfo import ZoneInfo, ZoneInfoNotFoundError

SUMMARY = re.compile(
    r"^Current (session|week)(?: \(([^)]+)\))?(?:\s*·\s*\d+x)?\s*:\s*(\d+(?:\.\d+)?)%\s+used\b",
    re.IGNORECASE,
)
RESET = re.compile(
    r"\bresets\s+([^·(]+?)(?:\s*\(([^)]+)\))?(?:\s*·|\s*$)", re.IGNORECASE
)
USAGE = (
    "claude",
    "-p",
    "/usage",
    "--no-session-persistence",
    "--settings",
    '{"disableAllHooks":true}',
    "--strict-mcp-config",
    "--tools",
    "",
)


def parse_reset(text, now=None):
    match = RESET.search(text)
    if not match:
        return None
    try:
        zone = ZoneInfo(match[2]) if match[2] else None
    except (ValueError, ZoneInfoNotFoundError):
        return None
    today = (
        dt.datetime.fromtimestamp(now, zone)
        if now is not None
        else dt.datetime.now(zone)
    )
    value = match[1].strip().replace(" am", "am").replace(" pm", "pm")
    for date in ("%b %d, %Y, ", "%b %d, ", ""):
        for clock in ("%I%p", "%I:%M%p", "%H:%M"):
            dated = bool(date)
            implicit_year = dated and "%Y" not in date
            years = [today.year, today.year + 1] if implicit_year else [None]
            for year in years:
                try:
                    stamp = dt.datetime.strptime(
                        (str(year) + " " if year else "") + value,
                        ("%Y " if year else "") + date + clock,
                    ).replace(tzinfo=zone)
                except ValueError:
                    continue
                if not dated:
                    stamp = dt.datetime.combine(today.date(), stamp.time(), tzinfo=zone)
                    if stamp < today:
                        stamp += dt.timedelta(days=1)
                if implicit_year and stamp < today:
                    continue
                if stamp > today + dt.timedelta(days=8):
                    return None
                return int(stamp.timestamp())
    return None


def parse_usage(text, now=None):
    groups = {}
    for line in text.splitlines():
        if line.startswith("What's contributing"):
            break
        match = SUMMARY.match(line)
        if not match:
            continue
        label = (match[2] or "").strip()
        if label.lower() == "all models":
            label = ""
        used = float(match[3])
        if not 0 <= used <= 100:
            continue
        key = "5h" if match[1].lower() == "session" else "week"
        groups.setdefault(label, {})[key] = [round(100 - used), parse_reset(line, now)]
    return groups


def claude(run):
    def status():
        result = run("claude", "auth", "status", "--json")
        info = json.loads(result.stdout)
        if info.get("loggedIn") is False:
            if sys.platform == "darwin" and os.getenv("SSH_CONNECTION"):
                return "Login unverified"
            return "Signed out"
        result.check_returncode()
        return (
            (info.get("email") or "Signed in")
            if info.get("loggedIn")
            else "Login unverified"
        )

    email = status()
    if "@" not in email:
        return email, {}
    try:
        result = run(*USAGE)
        result.check_returncode()
        groups = parse_usage(result.stdout)
        if email != status():
            return "Login changed", {}
        return email, groups
    except Exception:
        return email, {}


def codex_read(deadline):
    proc = subprocess.Popen(
        ["codex", "app-server", "--stdio"],
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        stderr=subprocess.DEVNULL,
        bufsize=0,
    )
    pending = b""

    def rpc(method, id=None, params=None):
        nonlocal pending
        req = {"method": method}
        if params is not None:
            req["params"] = params
        if id is not None:
            req["id"] = id
        proc.stdin.write((json.dumps(req) + "\n").encode())
        if id is None:
            return
        end = min(deadline, time.monotonic() + 7)
        while time.monotonic() < end:
            if b"\n" not in pending:
                if not select.select(
                    [proc.stdout], [], [], max(0, end - time.monotonic())
                )[0]:
                    break
                chunk = os.read(proc.stdout.fileno(), 65536)
                if not chunk:
                    break
                pending += chunk
                continue
            line, pending = pending.split(b"\n", 1)
            msg = json.loads(line)
            if msg.get("id") == id:
                return msg["result"]
        raise TimeoutError

    def account():
        return rpc("account/read", 2, {"refreshToken": False})["account"]

    try:
        rpc(
            "initialize",
            1,
            {
                "clientInfo": {
                    "name": "herdr_usage",
                    "title": "Herdr Usage",
                    "version": "0.2",
                }
            },
        )
        rpc("initialized")
        acct = account()
        if not acct:
            return "Signed out", {}
        email = acct.get("email")
        if not email:
            return "Signed in", {}
        try:
            d = rpc("account/rateLimits/read", 3)
            limits = d.get("rateLimitsByLimitId") or {"codex": d["rateLimits"]}
            if (account() or {}).get("email") != email:
                return "Login changed", {}
            groups = {}
            for k, v in limits.items():
                title = "" if k == "codex" else v.get("limitName") or k
                for window in [v.get("primary"), v.get("secondary")]:
                    if not window:
                        continue
                    key = {300: "5h", 10080: "week"}.get(
                        window.get("windowDurationMins")
                    )
                    if key:
                        groups.setdefault(title, {})[key] = [
                            100 - window["usedPercent"],
                            window.get("resetsAt"),
                        ]
            return email, groups
        except Exception:
            return email, {}
    finally:
        proc.stdin.close()
        try:
            proc.wait(0.5)
        except subprocess.TimeoutExpired:
            proc.kill()
            proc.wait()
        proc.stdout.close()


def commands(deadline):
    def run(*cmd):
        left = deadline - time.monotonic()
        if left <= 0:
            raise TimeoutError
        timeout = min(10, left)
        if cmd[0] == "/usr/bin/systemd-run":
            # Killing the client does not stop its unit. Bound the unit itself,
            # reserving time for shutdown even if the CLI ignores SIGTERM.
            if timeout <= 1:
                raise TimeoutError
            cmd = (
                cmd[0],
                f"--property=RuntimeMaxSec={int((timeout - 1) * 1000)}ms",
                "--property=TimeoutStopSec=500ms",
                "--property=KillMode=control-group",
                *cmd[1:],
            )
        return subprocess.run(
            cmd,
            stdin=subprocess.DEVNULL,
            check=False,
            capture_output=True,
            timeout=timeout,
            text=True,
            errors="replace",
        )

    return run


def agy(run):
    binary = os.path.expanduser("~/.local/libexec/agy")
    if not os.access(binary, os.X_OK):
        binary = shutil.which("agy")
    if not binary:
        raise FileNotFoundError
    cmd = [binary]

    def invoke(*args):
        return run(*cmd, *args)

    def status():
        result = invoke("login", "--status")
        t = result.stdout + "\n" + result.stderr
        m = re.search(r"Signed in as (\S+@\S+)", t)
        if result.returncode == 0 and m:
            return m[1]
        if "keyring" in t.lower():
            return "Login unverified"
        return "Signed out" if "not signed in" in t else "Unavailable"

    label = status()
    # A non-interactive Linux shell may not see the desktop login. Keep
    # status, usage and the final identity check in the same context.
    manager = "/usr/bin/systemd-run"
    if "@" not in label and sys.platform == "linux" and os.access(manager, os.X_OK):
        cmd = [
            manager, "--user", "--pipe", "--quiet", "--wait", "--collect",
            "--working-directory=" + os.path.expanduser("~"), binary,
        ]
        desktop = status()
        label = desktop if "@" in desktop or desktop == label else "Login unverified"
    if "@" not in label:
        return label, {}
    try:
        usage = invoke("usage", "--json")
        usage.check_returncode()
        d = json.loads(usage.stdout)["command"]["data"]
        groups = {}
        for g in d["groups"]:
            name = {
                "Gemini Models": "Gemini",
                "Claude and GPT models": "Claude / GPT",
            }.get(g["name"], g["name"])
            for b in g["buckets"]:
                if b.get("remaining_fraction") is None:
                    continue
                window = (
                    "week"
                    if b.get("window") == "weekly"
                    else "5h"
                    if "five hour" in b["name"].lower()
                    else None
                )
                if not window:
                    continue
                stamp = b.get("reset_time")
                t = (
                    int(
                        dt.datetime.fromisoformat(
                            stamp.replace("Z", "+00:00")
                        ).timestamp()
                    )
                    if stamp
                    else None
                )
                groups.setdefault(name, {})[window] = [
                    round(100 * b["remaining_fraction"]),
                    t,
                ]
        if label != status():
            return "Login changed", {}
        return label, groups
    except Exception:
        return label, {}


def main():
    os.environ["PATH"] = (
        os.path.expanduser("~/.local/bin") + ":/opt/homebrew/bin:" + os.environ["PATH"]
    )
    os.chdir(os.path.expanduser("~"))
    deadline = time.monotonic() + 15
    run = commands(deadline)
    with concurrent.futures.ThreadPoolExecutor(3) as pool:
        jobs = {
            pool.submit(claude, run): "Claude",
            pool.submit(codex_read, deadline): "Codex",
            pool.submit(agy, run): "agy",
        }
        for job in concurrent.futures.as_completed(jobs):
            try:
                label, groups = job.result()
            except FileNotFoundError:
                label, groups = "Not installed", {}
            except Exception:
                label, groups = "Unavailable", {}
            print(json.dumps([jobs[job], label, groups]), flush=True)


if __name__ == "__main__":
    main()
