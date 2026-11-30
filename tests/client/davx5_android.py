#!/usr/bin/env python3
"""Drive DAVx5 on an Android emulator and check both ends of the sync.

What this reaches that the other harnesses do not
--------------------------------------------------
`calendar_app.py` drives Apple's client. `caldav_lib.py` and vdirsyncer are
libraries: they speak CalDAV and stop there. DAVx5 is a third thing -- a real
sync adapter that writes into Android's own calendar provider -- so a test here
checks the whole chain, not just the HTTP conversation:

    Android calendar provider  <->  DAVx5  <->  caldav-rs

An event that reaches the server but never lands in the provider is a failure
no server-side assertion can see, and it is the failure a user would actually
report ("it says it synced and my calendar is empty").

Deliberately almost no UI automation. DAVx5's own screens are driven only to
press sync; everything else goes through the content provider, which is
stable across releases in a way that a tapped button never is.

Prerequisites
-------------
* An emulator running with DAVx5 installed and **an account already set up**.
  Account setup needs a password typed into a third-party app, which is not
  something this script will do.
* The server reachable from the emulator at `10.0.2.2` -- inside the emulator
  `127.0.0.1` is the emulator itself, the same trap that stopped an iPhone
  from ever reaching the host.

    python3 tests/client/davx5_android.py \
        --caldav-base http://127.0.0.1:8099 \
        --collection /calendars/u1/thunghiem/ --user u1 --password ...
"""

from __future__ import annotations

import argparse
import base64
import os
import re
import subprocess
import sys
import time
import urllib.request
import xml.etree.ElementTree as ET

RESULTS: list[tuple[str, bool, str]] = []
ADB = "adb"


def adb(*args: str, timeout: int = 120) -> str:
    r = subprocess.run(
        [ADB, *args], capture_output=True, text=True, timeout=timeout
    )
    if r.returncode != 0:
        raise RuntimeError(f"adb {' '.join(args)}: {r.stderr.strip()[:200]}")
    return r.stdout


def shell(cmd: str, timeout: int = 120) -> str:
    return adb("shell", cmd, timeout=timeout)


# --- the Android calendar provider ---------------------------------------

CAL_URI = "content://com.android.calendar"


def rows(uri: str, projection: str, where: str | None = None) -> list[dict]:
    """`content query` output as dicts.

    The format is `Row: 0 col=val, col=val` with no quoting of any kind, so a
    value containing ", " is indistinguishable from a column separator. Values
    are therefore split on the *next column name*, not on the comma -- which
    matters here because half the point is testing values with commas in them.
    """
    cmd = f"content query --uri {uri} --projection {projection}"
    if where:
        cmd += f" --where \"{where}\""
    out = shell(cmd)
    cols = projection.split(":")
    result = []
    for line in out.splitlines():
        if not line.startswith("Row:"):
            continue
        body = line.split(" ", 2)[2] if len(line.split(" ", 2)) > 2 else ""
        found = {}
        for i, col in enumerate(cols):
            nxt = cols[i + 1] if i + 1 < len(cols) else None
            pat = rf"{re.escape(col)}=(.*?)(?:, {re.escape(nxt)}=|$)" if nxt else rf"{re.escape(col)}=(.*)$"
            m = re.search(pat, body)
            if m:
                found[col] = m.group(1)
        result.append(found)
    return result


def calendars() -> list[dict]:
    return rows(
        f"{CAL_URI}/calendars",
        "_id:calendar_displayName:account_name:account_type",
    )


def events(cal_id: str) -> list[dict]:
    return rows(
        f"{CAL_URI}/events",
        "_id:title:eventLocation:_sync_id:deleted",
        where=f"calendar_id={cal_id}",
    )


def insert_event(cal_id: str, title: str, start_ms: int, minutes: int = 60) -> None:
    """Insert straight into the provider, as any Android calendar app would."""
    shell(
        f"content insert --uri {CAL_URI}/events"
        f" --bind calendar_id:i:{cal_id}"
        f" --bind title:s:'{title}'"
        f" --bind dtstart:l:{start_ms}"
        f" --bind dtend:l:{start_ms + minutes * 60_000}"
        f" --bind eventTimezone:s:UTC"
    )


def delete_event(event_id: str) -> None:
    shell(f"content delete --uri {CAL_URI}/events --where \"_id={event_id}\"")


def sync_count() -> int:
    """How many syncs DAVx5 has recorded for the calendar authority."""
    out = shell("dumpsys content")
    return len(
        [
            l
            for l in out.splitlines()
            if "bitfire.at.davdroid" in l and "com.android.calendar" in l
        ]
    )


def settle(check, timeout: int = 180, account: str | None = None) -> bool:
    """Nudge a sync, then poll until `check()` is true.

    Polling the *outcome* rather than the sync machinery, because every
    attempt to drive the machinery directly was unreliable in its own way:

      * there is no adb command that triggers a sync -- DAVx5 v4 runs on
        WorkManager, and toggling `masterSyncAutomatically` does nothing;
      * pressing the in-app button needs the account detail screen, and a
        tap that lands anywhere else fails silently;
      * `am force-stop` to get a known screen puts the app back into its
        onboarding flow, which breaks the tap in a different way.

    What is reliable: writing to the calendar provider as a non-sync-adapter
    marks rows dirty and Android asks DAVx5 to sync on its own. The button is
    still pressed as a nudge, best-effort, but nothing depends on it -- so a
    missed tap costs time rather than turning into a false "the server never
    received it".
    """
    try:
        if account:
            nudge(account)
    except Exception:  # noqa: BLE001 -- the nudge is optional by design
        pass
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        if check():
            return True
        time.sleep(5)
    return check()


def nudge(account: str, timeout: int = 90) -> None:
    """Press DAVx5's sync button and wait for the pass to be recorded.

    Two things here were wrong in the first version and both failed the same
    way -- as "the event never reached the server", which reads like a server
    bug and is not.

    `AccountsActivity` opens the account *list*; "Synchronize now" lives on
    the account *detail* screen, so the tap has to go through the account row
    first. Tapping the list screen hit a label instead and silently did
    nothing.

    And the wait was a fixed `sleep`. DAVx5 syncs on its own schedule through
    WorkManager -- there is no supported command-line trigger, `pm grant`
    aside -- so the only honest signal is the sync history growing. Polling
    that turns "it did not sync in time" into a timeout that says so, instead
    of an assertion blaming the server.
    """
    before = sync_count()
    # Not `am force-stop` first, which is the obvious way to get a known
    # starting screen and is wrong here: a cold start puts DAVx5 back into its
    # onboarding flow ("Your data. Your choice." / Next), so every case then
    # failed with "no sync control on screen". Re-launching the activity on a
    # warm process keeps the account list.
    adb("shell", "am", "start", "-n", "at.bitfire.davdroid/.ui.AccountsActivity")
    time.sleep(3)

    # Dismiss onboarding if it is up for any other reason.
    for _ in range(6):
        nxt = find_node("Next")
        if not nxt:
            break
        shell(f"input tap {nxt[0]} {nxt[1]}")
        time.sleep(2)

    row = find_node(account)
    if row:
        shell(f"input tap {row[0]} {row[1]}")
        time.sleep(3)

    button = find_node("Synchronize now") or find_node("Synchronize")
    if not button:
        raise RuntimeError("no sync control on screen; DAVx5 may be mid-onboarding")
    shell(f"input tap {button[0]} {button[1]}")

    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        if sync_count() > before:
            time.sleep(6)  # let the last writes land after it is recorded
            return
        time.sleep(3)
    raise RuntimeError(f"no sync recorded within {timeout}s of pressing sync")


def find_node(text: str) -> tuple[int, int] | None:
    """Centre of the first node whose text or content-desc matches."""
    shell("uiautomator dump /sdcard/ui.xml >/dev/null 2>&1")
    xml = shell("cat /sdcard/ui.xml")
    try:
        root = ET.fromstring(xml)
    except ET.ParseError:
        return None
    for node in root.iter("node"):
        if text.lower() not in (
            (node.get("text") or "") + (node.get("content-desc") or "")
        ).lower():
            continue
        m = re.match(r"\[(\d+),(\d+)]\[(\d+),(\d+)]", node.get("bounds") or "")
        if m:
            x1, y1, x2, y2 = map(int, m.groups())
            return (x1 + x2) // 2, (y1 + y2) // 2
    return None


# --- the server side ------------------------------------------------------


class Dav:
    def __init__(self, base: str, collection: str, user: str, password: str):
        self.base = base.rstrip("/")
        self.collection = collection
        self.auth = "Basic " + base64.b64encode(
            f"{user}:{password}".encode()
        ).decode()

    def _send(self, method: str, path: str, body: bytes | None = None, **h):
        req = urllib.request.Request(self.base + path, data=body, method=method)
        req.add_header("Authorization", self.auth)
        for k, v in h.items():
            req.add_header(k.replace("_", "-"), v)
        with urllib.request.urlopen(req, timeout=30) as r:
            return r.status, r.read().decode("utf-8", "replace")

    def summaries(self) -> list[str]:
        q = (
            '<?xml version="1.0"?>'
            '<c:calendar-query xmlns:d="DAV:" xmlns:c="urn:ietf:params:xml:ns:caldav">'
            "<d:prop><c:calendar-data/></d:prop><c:filter>"
            '<c:comp-filter name="VCALENDAR"><c:comp-filter name="VEVENT"/>'
            "</c:comp-filter></c:filter></c:calendar-query>"
        )
        _, xml = self._send(
            "REPORT", self.collection, q.encode(), Depth="1",
            Content_Type="application/xml",
        )
        out = []
        for raw in re.findall(r"SUMMARY:([^\r\n<]*)", xml):
            s = raw.replace("&amp;", "&").replace("&quot;", '"')
            out.append(re.sub(r"\\(.)", r"\1", s))
        return out

    def put(self, name: str, ics: str) -> int:
        status, _ = self._send(
            "PUT", self.collection + name, ics.encode(),
            Content_Type="text/calendar; charset=utf-8",
        )
        return status


def case(name: str):
    def run(fn):
        try:
            fn()
            RESULTS.append((name, True, ""))
        except Exception as exc:  # noqa: BLE001
            RESULTS.append((name, False, f"{type(exc).__name__}: {exc}"[:250]))

    return run


def main() -> int:
    global ADB
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--adb", default=os.environ.get("ADB", "adb"))
    ap.add_argument("--caldav-base", required=True)
    ap.add_argument("--collection", required=True)
    ap.add_argument("--user", required=True)
    ap.add_argument("--password", required=True)
    args = ap.parse_args()
    ADB = args.adb

    dav = Dav(args.caldav_base, args.collection, args.user, args.password)

    cals = calendars()
    davx5 = [c for c in cals if "bitfire" in (c.get("account_type") or "")]
    if not davx5:
        print("  no DAVx5 calendar in the Android provider.", file=sys.stderr)
        print("  Set the account up in DAVx5 first -- that needs a password", file=sys.stderr)
        print("  typed into the app, which this script will not do.", file=sys.stderr)
        return 2
    cal_id = davx5[0]["_id"]
    print(f"  android calendar id={cal_id} ({davx5[0].get('calendar_displayName')})")

    tag = f"davx5-{int(time.time())}"
    start_ms = (int(time.time()) + 86400 * 500) * 1000

    @case("Android -> server: plain event")
    def _():
        insert_event(cal_id, f"{tag} plain", start_ms)
        ok = settle(lambda: f"{tag} plain" in dav.summaries(), account=args.user)
        assert ok, "never arrived on the server"

    @case("Android -> server: comma and unicode")
    def _():
        title = f"{tag} Da Nang, ca phe sua da"
        insert_event(cal_id, title, start_ms + 3_600_000)
        ok = settle(lambda: title in dav.summaries(), account=args.user)
        assert ok, f"not on the server; saw {dav.summaries()[-3:]}"

    @case("server -> Android")
    def _():
        ics = (
            "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:-//probe//EN\r\n"
            "BEGIN:VEVENT\r\nUID:{t}-srv\r\nDTSTAMP:20261130T090000Z\r\n"
            "DTSTART:20280310T020000Z\r\nDTEND:20280310T030000Z\r\n"
            "SUMMARY:{t} from server\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n"
        ).format(t=tag)
        assert dav.put(f"{tag}-srv.ics", ics) in (200, 201, 204), "PUT refused"
        ok = settle(
            lambda: f"{tag} from server" in [e.get("title") for e in events(cal_id)],
            account=args.user,
        )
        assert ok, f"not in the provider; saw {[e.get('title') for e in events(cal_id)][-3:]}"

    @case("delete on Android -> gone from server")
    def _():
        target = [e for e in events(cal_id) if e.get("title") == f"{tag} plain"]
        assert target, "the event to delete is not in the provider"
        delete_event(target[0]["_id"])
        ok = settle(lambda: f"{tag} plain" not in dav.summaries(), account=args.user)
        assert ok, "still on the server"

    # cleanup: remove whatever this run put in, from the provider, and let
    # one more sync carry the removals out to the server.
    for e in events(cal_id):
        if tag in (e.get("title") or ""):
            try:
                delete_event(e["_id"])
            except Exception:  # noqa: BLE001
                pass
    # Cleanup must never take the run down with it: the results below are the
    # point, and losing them to a failed teardown wastes the whole pass.
    try:
        settle(lambda: True, timeout=30, account=args.user)
    except Exception as exc:  # noqa: BLE001
        print(f"  cleanup sync failed: {exc}", file=sys.stderr)

    print()
    failed = 0
    for name, ok, detail in RESULTS:
        print(f"  {'PASS' if ok else 'FAIL'}  {name}" + (f"  -- {detail}" if detail else ""))
        failed += not ok
    print(f"\n  {len(RESULTS) - failed} passed, {failed} failed")
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main())
