#!/usr/bin/env python3
"""Drive macOS Calendar.app and assert on what actually reaches the server.

Why this exists, specifically
-----------------------------
Every XML fixture in this repository was written by the same person who wrote
the parser, and so encoded the same assumptions. The prefix-resolution bug is
what that costs: 22 unit tests, all spelling their namespace prefixes the
conventional way, all green, while Calendar.app could not create an account at
all because it writes `<B:calendar-home-set xmlns:B="...">`.

curl cannot close that gap either, because the request is still one I compose.
Only a real client produces real client bytes.

So this harness does two jobs:

  1. **Test.** Perform an action in Calendar.app, then assert on the request
     that arrives at the server -- method, status, and the iCalendar body.
  2. **Harvest.** With `--dump-fixtures`, write every captured body to disk, so
     the next regression test can be built from bytes Apple actually sent
     rather than bytes we imagined.

Requirements
------------
* caldav-rs running with `CALDAV_WIRE_LOG=1` (it raises its own log level).
* An account in Calendar.app already pointing at that server, and the name of
  the calendar passed as `--calendar`. Setting the account up is deliberately
  not automated: it means typing a password into a system application.
* Automation permission for the controlling terminal. macOS prompts once.

    python3 tests/client/calendar_app.py \
        --log ../caldav-portal/.caldav-rs.log --calendar "Thu nghiem"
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
from dataclasses import dataclass, field

ANSI = re.compile(r"\x1b\[[0-9;]*m")
# A wire entry runs from its own header to the next one, or to end of file.
ENTRY = re.compile(
    r"wire (->|<-)\s+(.+?)(?=\n\S*\s*(?:\x1b\[[0-9;]*m)*DEBUG|\Z)", re.S
)


@dataclass
class Exchange:
    """One logged request or response, header line plus everything under it."""

    direction: str  # "->" request, "<-" response
    summary: str  # "PUT /calendars/..." or "201 Created for PUT /..."
    body: str

    @property
    def method(self) -> str:
        return self.summary.split()[0] if self.direction == "->" else ""

    @property
    def status(self) -> int | None:
        if self.direction != "<-":
            return None
        m = re.match(r"(\d{3})", self.summary)
        return int(m.group(1)) if m else None


class WireLog:
    """A cursor into the wire log.

    Byte offsets, never truncation: truncating a file an open process is
    writing to leaves its file offset untouched, so the next write lands past
    the old end and the kernel pads the gap with NULs. grep then treats the
    file as binary and silently prints nothing -- which once read as "the
    client sent nothing" when the client was working fine.
    """

    def __init__(self, path: str):
        self.path = path
        self.offset = self._size()

    def _size(self) -> int:
        return os.path.getsize(self.path) if os.path.exists(self.path) else 0

    def mark(self) -> None:
        self.offset = self._size()

    def since(self) -> list[Exchange]:
        if not os.path.exists(self.path):
            return []
        with open(self.path, "rb") as fh:
            fh.seek(self.offset)
            raw = fh.read().decode("utf-8", "replace")
        text = ANSI.sub("", raw)
        out = []
        for direction, chunk in ENTRY.findall(text):
            head, _, rest = chunk.partition("\n")
            out.append(Exchange(direction, head.strip(), rest))
        return out

    def wait_for(self, pred, timeout: float, poll: float = 1.0):
        """Poll until `pred` finds something in the new entries.

        Returns whatever `pred` returned, or None on timeout. Polling rather
        than a fixed sleep because Calendar.app pushes on its own schedule:
        a sleep long enough to be reliable is far longer than the usual case.
        """
        deadline = time.monotonic() + timeout
        while time.monotonic() < deadline:
            found = pred(self.since())
            if found:
                return found
            time.sleep(poll)
        return None


def unescape_xml(s: str) -> str:
    for a, b in (("&lt;", "<"), ("&gt;", ">"), ("&quot;", '"'), ("&#39;", "'")):
        s = s.replace(a, b)
    return s.replace("&amp;", "&")  # last, or it double-unescapes


def unfold(ics: str) -> str:
    """Undo RFC 5545 line folding.

    A content line longer than 75 octets is split and continued with a leading
    space or tab. Comparing a round-tripped value without undoing that finds a
    difference in every long value and calls correct output a bug.
    """
    return re.sub(r"\r?\n[ \t]", "", ics)


def ical_unescape(s: str) -> str:
    """RFC 5545 3.3.11, in reverse.

    Order matters: `\\\\n` is an escaped backslash followed by the letter n,
    not a newline, so the backslash case cannot be handled first by a chain of
    `str.replace` calls. One pass over the string is the only way to get it
    right.
    """
    out, i = [], 0
    while i < len(s):
        if s[i] == "\\" and i + 1 < len(s):
            nxt = s[i + 1]
            out.append({"n": "\n", "N": "\n"}.get(nxt, nxt))
            i += 2
        else:
            out.append(s[i])
            i += 1
    return "".join(out)


def ics_value(ics: str, prop: str) -> str | None:
    """The value of a property out of an unfolded, unescaped iCalendar body."""
    for line in unfold(ics).splitlines():
        name, _, value = line.partition(":")
        if name.split(";")[0].upper() == prop.upper():
            return ical_unescape(value)
    return None


def as_applescript(value: str) -> str:
    """A Python string as an AppleScript string expression.

    AppleScript has no `\\n`: a literal newline cannot appear inside a quoted
    string and the escape is not interpreted either, so multi-line values have
    to be assembled with the `linefeed` constant. Quotes and backslashes do
    take a backslash escape.
    """
    parts = []
    for i, chunk in enumerate(value.split("\n")):
        if i:
            parts.append("linefeed")
        escaped = chunk.replace("\\", "\\\\").replace('"', '\\"')
        parts.append(f'"{escaped}"')
    return " & ".join(parts) if parts else '""'


def osa(script: str) -> str:
    """Run AppleScript, returning stdout. Raises on failure."""
    r = subprocess.run(
        ["osascript", "-"], input=script, capture_output=True, text=True, timeout=60
    )
    if r.returncode != 0:
        raise RuntimeError(f"osascript failed: {r.stderr.strip()}")
    return r.stdout.strip()


# --- the predicates assertions are built from ----------------------------



def request(method: str):
    def find(entries: list[Exchange]):
        for e in entries:
            if e.direction == "->" and e.method == method:
                return e
        return None

    return find



class Dav:
    """Just enough CalDAV to clean up after the parts AppleScript cannot."""

    def __init__(self, base: str, collection: str, user: str, password: str):
        self.base = base.rstrip("/")
        self.collection = collection
        token = base64.b64encode(f"{user}:{password}".encode()).decode()
        self.auth = f"Basic {token}"

    def _send(self, method: str, path: str, body: bytes | None = None, **headers):
        req = urllib.request.Request(self.base + path, data=body, method=method)
        req.add_header("Authorization", self.auth)
        for k, v in headers.items():
            req.add_header(k.replace("_", "-"), v)
        with urllib.request.urlopen(req, timeout=30) as r:
            return r.status, r.read().decode("utf-8", "replace")

    def fetch(self, needle: str) -> str | None:
        """The stored iCalendar body of the first event matching `needle`."""
        query = (
            '<?xml version="1.0"?>'
            '<c:calendar-query xmlns:d="DAV:" xmlns:c="urn:ietf:params:xml:ns:caldav">'
            "<d:prop><c:calendar-data/></d:prop><c:filter>"
            '<c:comp-filter name="VCALENDAR"><c:comp-filter name="VEVENT"/>'
            "</c:comp-filter></c:filter></c:calendar-query>"
        )
        _, xml = self._send(
            "REPORT",
            self.collection,
            query.encode(),
            Depth="1",
            Content_Type="application/xml",
        )
        for block in re.findall(r"<D:response>.*?</D:response>", xml, re.S):
            data = re.search(
                r"<C:calendar-data[^>]*>(.*?)</C:calendar-data>", block, re.S
            )
            if not data:
                continue
            ics = unescape_xml(data.group(1))
            # Match against the *decoded* body. Searching the raw text for a
            # value containing a comma finds nothing, because iCalendar has
            # already turned it into `\,` -- which looked like "the event
            # never reached the server" for every value with a comma,
            # semicolon or backslash in it.
            if needle in ical_unescape(unfold(ics)):
                return ics
        return None

    def hrefs(self) -> set[str]:
        """Every event href currently in the collection."""
        query = (
            '<?xml version="1.0"?>'
            '<c:calendar-query xmlns:d="DAV:" xmlns:c="urn:ietf:params:xml:ns:caldav">'
            "<d:prop><d:getetag/></d:prop><c:filter>"
            '<c:comp-filter name="VCALENDAR"><c:comp-filter name="VEVENT"/>'
            "</c:comp-filter></c:filter></c:calendar-query>"
        )
        _, xml = self._send(
            "REPORT",
            self.collection,
            query.encode(),
            Depth="1",
            Content_Type="application/xml",
        )
        return set(re.findall(r"<D:href>([^<]+\.ics)</D:href>", xml))

    def purge_new(self, before: set[str]) -> int:
        """Delete every event that appeared since `before` was taken.

        Identity, not content. Three other approaches were tried and each
        failed on a Calendar.app quirk: matching a summary prefix misses the
        field cases that have to *set* the summary to the test value; matching
        the AppleScript `uid` property does not work because it is not the
        iCalendar UID written to the server (`4717BFB1...` locally against
        `F33F989A...` on the wire for the same event); and `delete` through
        AppleScript silently refuses recurring events entirely.

        A set difference needs none of that to be true. The cost is that an
        event added by someone else mid-run would also go, which is acceptable
        for a calendar that exists to be tested against and is why the harness
        takes the collection explicitly rather than guessing it.
        """
        stuck = 0
        for href in self.hrefs() - before:
            try:
                status, _ = self._send("DELETE", href)
                if status not in (200, 204):
                    stuck += 1
            except Exception:  # noqa: BLE001
                stuck += 1
        return stuck



@dataclass
class Result:
    name: str
    ok: bool
    detail: str = ""
    captured: list[Exchange] = field(default_factory=list)


class Harness:
    def __init__(
        self,
        log: WireLog,
        calendar: str,
        timeout: float,
        tag: str,
        dav: "Dav | None" = None,
    ):
        self.log = log
        self.calendar = calendar
        self.timeout = timeout
        self.tag = tag
        self.dav = dav
        self.baseline: set[str] = dav.hrefs() if dav else set()
        self.results: list[Result] = []

    def make_event(self, props: str) -> str:
        """Create an event and remember its UID.

        Remembering matters for cleanup. Matching on a summary prefix is the
        obvious approach and it quietly fails for exactly the cases that most
        need cleaning: a field case that is *testing* the summary has to set
        the summary to the test value, so there is no prefix left to match on.
        Those events survived every run until the calendar had three copies
        of each. The UID is the only identifier that is both unique and
        unaffected by what the case is testing.
        """
        uid = osa(
            f'tell application "Calendar"\n'
            f'  tell calendar "{self.calendar}"\n'
            f"    set e to make new event with properties {{{props}}}\n"
            f"    return uid of e\n"
            f"  end tell\n"
            f"end tell"
        )
        return uid

    def delete_by_summary(self, needle: str) -> None:
        osa(
            f'tell application "Calendar"\n'
            f'  tell calendar "{self.calendar}"\n'
            f'    delete (every event whose summary contains "{needle}")\n'
            f"  end tell\n"
            f"end tell"
        )

    def cleanup(self, needle: str) -> str:
        """Remove this run's events, server-side when it can.

        AppleScript cannot delete a recurring event. Not "sometimes fails":
        `delete` on one returns successfully and removes nothing, whether the
        filter matches many or you delete them one at a time, and stripping
        the `recurrence` property first does not help either. Calendar.app
        wants to ask "this occurrence or all of them?" and a script has no way
        to answer. Six runs of this harness left six `weekly` events behind
        before that was noticed.

        So the recurring case would quietly litter the operator's calendar on
        every run. Deleting at the server instead is both reliable and
        honest about where the authoritative copy lives -- Calendar.app picks
        the removal up on its next sync.
        """
        try:
            self.delete_by_summary(needle)
        except Exception as exc:  # noqa: BLE001
            return f"AppleScript cleanup failed: {exc}"

        # Let the last writes land before taking the closing snapshot.
        # Calendar.app pushes asynchronously, so a cleanup that runs the
        # instant the final case returns deletes what it can see and leaves
        # the stragglers that arrive a second later -- which is how the
        # calendar accumulated three copies of every field case.
        time.sleep(6)

        if not self.dav:
            return (
                "recurring events cannot be removed via AppleScript and no "
                "--caldav-base was given, so any are still in the calendar"
            )
        try:
            left = self.dav.purge_new(self.baseline)
        except Exception as exc:  # noqa: BLE001
            return f"server-side cleanup failed: {exc}"

        # Deleting on the server is not enough on its own: Calendar.app does
        # not notice a remote deletion on any useful timescale, so the events
        # stay in the UI long after they are gone from the store. A local
        # write makes it reconcile the whole collection, and the removals come
        # through with it. Measured: without this the app still listed eleven
        # deleted events twenty seconds later; with it, none.
        try:
            osa(
                f'tell application "Calendar"\n'
                f'  tell calendar "{self.calendar}"\n'
                f"    make new event with properties "
                f'{{summary:"{self.tag}-sync-kick", '
                f"start date:(current date) + 3600, "
                f"end date:(current date) + 7200}}\n"
                f"  end tell\n"
                f"end tell"
            )
            time.sleep(10)
            osa(
                f'tell application "Calendar"\n'
                f'  tell calendar "{self.calendar}"\n'
                f'    delete (every event whose summary is "{self.tag}-sync-kick")\n'
                f"  end tell\n"
                f"end tell"
            )
            time.sleep(8)
        except Exception as exc:  # noqa: BLE001
            return f"removed server-side, but the app may still list them: {exc}"

        return "" if not left else f"{left} event(s) could not be removed"

    def case(self, name: str, act, expect_method: str, assertions=()):
        """Run one case: mark the log, act, wait for the request, assert."""
        self.log.mark()
        try:
            act()
        except Exception as exc:  # noqa: BLE001 -- any failure is a test failure
            self.results.append(Result(name, False, f"action raised: {exc}"))
            return

        hit = self.log.wait_for(request(expect_method), self.timeout)
        if hit is None:
            self.results.append(
                Result(name, False, f"no {expect_method} reached the server")
            )
            return

        entries = self.log.since()
        problems = []
        # Any non-2xx in this window is a failure, whatever else passed:
        # Calendar.app hides errors and retries, so a 4xx here is exactly the
        # kind of thing a human never sees.
        for e in entries:
            if e.direction == "<-" and e.status and not (200 <= e.status < 300):
                if e.status == 404 and "PROPFIND" in e.summary:
                    continue  # a 404 propstat inside 207 is normal; this is the whole response
                problems.append(f"{e.summary}")
        for label, check in assertions:
            if not check(hit, entries):
                problems.append(label)

        self.results.append(
            Result(name, not problems, "; ".join(problems), captured=entries)
        )

    def field_case(
        self,
        name: str,
        prop: str,
        value: str,
        ical_prop: str,
        expect_escape: str | None,
    ) -> None:
        """Set one property, then read the event back off the server.

        Three things have to line up: Calendar.app has to serialise the value,
        the server has to store it, and reading it back has to produce what
        was typed. Checking only the outgoing PUT would pass a server that
        drops half of it.
        """
        marker = f"{self.tag} {re.sub(r'[^a-z0-9]+', '-', name.lower())}"
        self.log.mark()
        try:
            self.make_event(
                f"summary:{as_applescript(marker)}, "
                f"start date:(current date) + 3600, "
                f"end date:(current date) + 7200, "
                f"{prop}:{as_applescript(value)}"
                if prop != "summary"
                else f"summary:{as_applescript(value)}, "
                f"start date:(current date) + 3600, "
                f"end date:(current date) + 7200"
            )
        except Exception as exc:  # noqa: BLE001
            self.results.append(Result(name, False, f"action raised: {exc}"))
            return

        hit = self.log.wait_for(request("PUT"), self.timeout)
        if hit is None:
            self.results.append(Result(name, False, "no PUT reached the server"))
            return

        problems = []
        if expect_escape and expect_escape not in hit.body:
            problems.append(f"PUT body lacks {expect_escape!r}")

        if self.dav:
            # Match on the value for summary (it *is* the summary), on the
            # marker otherwise.
            needle = value.split("\n")[0][:40] if prop == "summary" else marker
            ics = self.dav.fetch(needle)
            if ics is None:
                problems.append("event not found on the server")
            else:
                got = ics_value(ics, ical_prop)
                if got != value:
                    problems.append(f"round trip: sent {value!r}, got {got!r}")
        else:
            problems.append("no --caldav-base, round trip not checked")

        self.results.append(
            Result(name, not problems, "; ".join(problems), captured=self.log.since())
        )


def body_has(*needles: str):
    def check(hit: Exchange, _entries) -> bool:
        return all(n in hit.body for n in needles)

    return check


def header_has(name: str):
    def check(hit: Exchange, _entries) -> bool:
        return any(
            line.strip().lower().startswith(f"{name.lower()}:")
            for line in hit.body.splitlines()
        )

    return check


def build_field_cases(h: Harness) -> None:
    """One property, one value, checked all the way back out again.

    "A PUT arrived" is a weak assertion. These set a value in Calendar.app,
    check how Apple serialised it, then read the event back off the server and
    compare -- so a field that is escaped wrongly on the way in, or stored
    lossily, fails here rather than silently corrupting somebody's calendar.

    The values are chosen for the places iCalendar serialisation actually
    breaks: the four characters RFC 5545 3.3.11 requires escaping, the 75
    octet fold, and non-ASCII. A field tested only with the word "test" is a
    field that has not been tested.
    """
    COMMA = "Hop luc 9, phong A"
    SEMI = "Muc a; muc b"
    BACKSLASH = r"duong dan C:\temp\file"
    QUOTED = 'ghi chu "trich dan" ben trong'
    UNICODE = "Hop nhóm — Đà Nẵng, cà phê sữa đá ☕"
    MULTILINE = "dong mot\ndong hai\ndong ba"
    LONG = "x" * 200

    # SUMMARY: the one field every client shows, so corruption is visible.
    for label, value, expect in (
        ("comma", COMMA, r"\,"),
        ("semicolon", SEMI, r"\;"),
        ("backslash", BACKSLASH, "\\\\"),
        ("double quote", QUOTED, None),
        ("unicode", UNICODE, None),
        ("75+ octets (folding)", LONG, None),
    ):
        h.field_case(f"summary / {label}", "summary", value, "SUMMARY", expect)

    # DESCRIPTION: the only field that legitimately contains newlines, which
    # must travel as the two characters `\n` and come back as one.
    h.field_case(
        "description / newlines", "description", MULTILINE, "DESCRIPTION", r"\n"
    )
    h.field_case("description / unicode", "description", UNICODE, "DESCRIPTION", None)

    # LOCATION: commas are the normal case here, not an edge case.
    h.field_case("location / comma", "location", COMMA, "LOCATION", r"\,")
    h.field_case("location / unicode", "location", UNICODE, "LOCATION", None)

    # URL: a query string is full of characters that look like delimiters.
    h.field_case(
        "url / query string",
        "url",
        "https://example.com/a?x=1&y=2;z=3",
        "URL",
        None,
    )

    # STATUS is deliberately not covered, and that is a finding rather than an
    # omission. The scripting dictionary declares `event status` with
    # cancelled/confirmed/none/tentative, and neither value can actually be
    # set: `cancelled` returns "AppleEvent handler failed (-10000)", and
    # `tentative` collides with the identically-named enumerator of
    # `participation status`, so AppleScript refuses it with "Can't make
    # tentative into type constant (-1700)". Setting it after creation fails
    # the same way.
    #
    # That is the third hole in Calendar.app's scripting support found here,
    # after `reload calendars` doing nothing and `delete` silently refusing
    # recurring events. A case that can only ever fail for a reason unrelated
    # to the server is worse than no case: it trains you to ignore red.

    # Recurrence shapes that exercise different expansion paths.
    for label, rule, expect in (
        ("daily count", "FREQ=DAILY;COUNT=5", "FREQ=DAILY"),
        ("weekly byday", "FREQ=WEEKLY;BYDAY=MO,WE,FR", "BYDAY"),
        ("monthly interval", "FREQ=MONTHLY;INTERVAL=2;COUNT=4", "INTERVAL=2"),
    ):
        h.case(
            f"recurrence / {label}",
            lambda r=rule, lb=label: h.make_event(
                f'summary:"{h.tag} rrule {lb}", start date:(current date) + 3600, '
                f'end date:(current date) + 7200, recurrence:"{r}"'
            ),
            "PUT",
            [(f"RRULE carries {expect}", body_has(expect))],
        )


def build_cases(h: Harness) -> None:
    tag = h.tag

    # Create. The baseline: does a new event leave the machine at all?
    #
    # This also carries the read-path assertion. Calendar.app re-syncs the
    # collection immediately after a successful write, so one write gives a
    # deterministic REPORT -- whereas AppleScript's `reload calendars` turns
    # out to be a no-op at the CalDAV layer: measured, it produces no request
    # of any kind. A separate "refresh" case looked reasonable and could only
    # ever have failed for a reason that had nothing to do with the server.
    h.case(
        "create event",
        lambda: h.make_event(
            f'summary:"{tag} create", start date:(current date) + 3600, '
            f"end date:(current date) + 7200"
        ),
        "PUT",
        [
            ("body carries the SUMMARY", body_has("SUMMARY", f"{tag} create")),
            (
                "a REPORT follows the write",
                lambda _hit, entries: any(
                    e.direction == "->" and e.method == "REPORT" for e in entries
                ),
            ),
        ],
    )

    # All-day. Apple writes DTSTART;VALUE=DATE with no time, which is a
    # different parse path from a timed event and a long-standing source of
    # off-by-one-day bugs across CalDAV servers.
    h.case(
        "all-day event",
        lambda: h.make_event(
            f'summary:"{tag} allday", start date:(current date), '
            f"end date:(current date) + 86400, allday event:true"
        ),
        "PUT",
        [("DTSTART is a DATE", body_has("VALUE=DATE"))],
    )

    # Recurrence. The RRULE round trip is where expansion bugs surface.
    h.case(
        "recurring event",
        lambda: h.make_event(
            f'summary:"{tag} weekly", start date:(current date) + 3600, '
            f'end date:(current date) + 7200, recurrence:"FREQ=WEEKLY;COUNT=3"'
        ),
        "PUT",
        [("body carries an RRULE", body_has("RRULE"))],
    )

    # Edit. The interesting part is not the new text, it is `If-Match`:
    # without it a client cannot detect a lost update, and a server that
    # ignores it will happily let two clients overwrite each other.
    def edit():
        osa(
            f'tell application "Calendar"\n'
            f'  tell calendar "{h.calendar}"\n'
            f'    set theEvents to (every event whose summary contains "{tag} create")\n'
            f"    repeat with e in theEvents\n"
            f'      set summary of e to "{tag} edited"\n'
            f"    end repeat\n"
            f"  end tell\n"
            f"end tell"
        )

    h.case(
        "edit event",
        edit,
        "PUT",
        [
            ("body carries the new SUMMARY", body_has(f"{tag} edited")),
            ("conditional write (If-Match)", header_has("if-match")),
        ],
    )

    # Delete. Should be a DELETE, not a PUT of a cancelled event.
    h.case(
        "delete event",
        lambda: h.delete_by_summary(f"{tag} edited"),
        "DELETE",
        [],
    )


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--log", required=True, help="path to the caldav-rs wire log")
    ap.add_argument("--calendar", required=True, help="calendar name in Calendar.app")
    ap.add_argument("--timeout", type=float, default=45.0)
    ap.add_argument("--dump-fixtures", metavar="DIR", help="write captured bodies here")
    ap.add_argument("--keep", action="store_true", help="skip the cleanup pass")
    ap.add_argument(
        "--fields",
        action="store_true",
        help="run the per-field round-trip cases instead of the action cases",
    )
    # Cleanup needs these because AppleScript cannot delete a recurring event.
    # Optional, so the harness still runs without them -- it just says what it
    # had to leave behind instead of pretending it tidied up.
    ap.add_argument("--caldav-base", help="e.g. http://127.0.0.1:8099")
    ap.add_argument("--collection", help="e.g. /calendars/u1/thunghiem/")
    ap.add_argument("--user")
    ap.add_argument("--password")
    args = ap.parse_args()

    if not os.path.exists(args.log):
        print(f"wire log not found: {args.log}", file=sys.stderr)
        print("start caldav-rs with CALDAV_WIRE_LOG=1", file=sys.stderr)
        return 2

    dav = None
    if args.caldav_base and args.collection and args.user and args.password:
        dav = Dav(args.caldav_base, args.collection, args.user, args.password)

    # Unique per run, so a previous run's leftovers can never satisfy an
    # assertion in this one.
    tag = f"caltest-{int(time.time())}"
    h = Harness(WireLog(args.log), args.calendar, args.timeout, tag, dav)

    try:
        (build_field_cases if args.fields else build_cases)(h)
    finally:
        if not args.keep:
            left = h.cleanup("caltest-")
            if left:
                print(f"  cleanup: {left}", file=sys.stderr)

    if args.dump_fixtures:
        os.makedirs(args.dump_fixtures, exist_ok=True)
        n = 0
        for r in h.results:
            for i, e in enumerate(r.captured):
                if e.direction != "->":
                    continue
                safe = re.sub(r"\W+", "_", f"{r.name}_{i}_{e.method}")
                with open(f"{args.dump_fixtures}/{safe}.txt", "w") as fh:
                    fh.write(f"{e.summary}\n{e.body}")
                n += 1
        print(f"\n  wrote {n} captured requests to {args.dump_fixtures}")

    print()
    failed = 0
    for r in h.results:
        mark = "PASS" if r.ok else "FAIL"
        print(f"  {mark}  {r.name}" + (f"  -- {r.detail}" if r.detail else ""))
        failed += not r.ok
    print(f"\n  {len(h.results) - failed} passed, {failed} failed")
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main())
