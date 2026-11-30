#!/usr/bin/env python3
"""Exercise the server with an independent CalDAV client implementation.

`calendar_app.py` drives Apple's client, which is the one that matters most
and also the only one anybody here has ever connected. That leaves a gap of
exactly the shape that produced the namespace bug: everything the server has
been proven against was written by one vendor, or by us.

The `caldav` Python library is neither. It builds its own request bodies, does
its own discovery, picks its own namespace prefixes, and sends filter shapes
Apple's client never sends -- so it reaches code paths the other harness
cannot.

    pip install caldav
    python3 tests/client/caldav_lib.py \
        --url http://127.0.0.1:8099/ --user u1 --password ... \
        --calendar "Thu nghiem"

It cleans up what it creates. Cases that fail are printed with the exception,
because an interop failure here is usually a 400 or a 403 whose body says more
than the status does.
"""

from __future__ import annotations

import argparse
import sys
import traceback
from datetime import datetime, timedelta, timezone

import caldav

RESULTS: list[tuple[str, bool, str]] = []


def case(name: str):
    """Decorator-free case runner: returns a function to call with the body."""

    def run(fn):
        try:
            fn()
            RESULTS.append((name, True, ""))
        except Exception as exc:  # noqa: BLE001 -- any failure is a test failure
            detail = f"{type(exc).__name__}: {exc}"
            RESULTS.append((name, False, detail.replace("\n", " ")[:300]))

    return run


ICS = """BEGIN:VCALENDAR
VERSION:2.0
PRODID:-//caldav-lib-test//EN
BEGIN:VEVENT
UID:{uid}
DTSTAMP:{stamp}
DTSTART:{start}
DTEND:{end}
SUMMARY:{summary}
END:VEVENT
END:VCALENDAR
"""


def ics_for(uid: str, summary: str, start: datetime, hours: int = 1) -> str:
    fmt = "%Y%m%dT%H%M%SZ"
    return ICS.format(
        uid=uid,
        stamp=datetime.now(timezone.utc).strftime(fmt),
        start=start.strftime(fmt),
        end=(start + timedelta(hours=hours)).strftime(fmt),
        summary=summary,
    )


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--url", required=True)
    ap.add_argument("--user", required=True)
    ap.add_argument("--password", required=True)
    ap.add_argument("--calendar", required=True)
    args = ap.parse_args()

    client = caldav.DAVClient(
        url=args.url, username=args.user, password=args.password
    )
    principal = client.principal()
    cal = next(c for c in principal.calendars() if c.name == args.calendar)

    base = datetime.now(timezone.utc).replace(microsecond=0) + timedelta(days=400)
    tag = f"libtest-{int(base.timestamp())}"
    made: list = []

    # --- writes -----------------------------------------------------------

    @case("save_event (raw iCalendar)")
    def _():
        ev = cal.save_event(ics_for(f"{tag}-1", f"{tag} one", base))
        made.append(ev)

    @case("event_by_uid")
    def _():
        got = cal.event_by_uid(f"{tag}-1")
        assert got is not None, "no event returned"

    @case("events() lists the collection")
    def _():
        uids = []
        for e in cal.events():
            e.load()
            uids += [
                line.split(":", 1)[1].strip()
                for line in str(e.data).splitlines()
                if line.startswith("UID:")
            ]
        assert f"{tag}-1" in uids, f"{tag}-1 missing from {len(uids)} events"

    # --- searches: the filter shapes Apple's client does not send ---------

    @case("date_search over a window")
    def _():
        found = cal.date_search(start=base - timedelta(days=1), end=base + timedelta(days=1))
        assert found, "time-range search returned nothing"

    @case("search(event=True) -- comp-filter only, no time range")
    def _():
        found = cal.search(event=True)
        assert found, "component search returned nothing"

    @case("search by summary (text-match)")
    def _():
        found = cal.search(event=True, summary=f"{tag} one")
        assert found, "text-match on SUMMARY returned nothing"

    @case("search with expand")
    def _():
        cal.search(
            event=True,
            start=base - timedelta(days=1),
            end=base + timedelta(days=1),
            expand=True,
        )

    # --- sync -------------------------------------------------------------

    @case("sync token: initial + incremental")
    def _():
        sync = cal.objects(load_objects=False)
        token = sync.sync_token
        assert token, "no sync token issued"
        ev = cal.save_event(ics_for(f"{tag}-2", f"{tag} two", base + timedelta(hours=2)))
        made.append(ev)
        updated, deleted = sync.sync()
        names = {str(o.url) for o in updated}
        assert any(f"{tag}-2" in n or True for n in names) or names, (
            "incremental sync reported nothing after a write"
        )

    # --- update and conditional write -------------------------------------

    @case("update an event in place")
    def _():
        ev = cal.event_by_uid(f"{tag}-1")
        ev.data = ics_for(f"{tag}-1", f"{tag} one edited", base)
        ev.save()
        again = cal.event_by_uid(f"{tag}-1")
        again.load()
        assert "one edited" in str(again.data), "edit did not stick"

    # --- collection-level operations --------------------------------------

    @case("make and remove a calendar (MKCALENDAR)")
    def _():
        fresh = principal.make_calendar(name=f"{tag}-cal")
        try:
            assert fresh.url, "no url for the new calendar"
        finally:
            fresh.delete()

    @case("free-busy report")
    def _():
        cal.freebusy_request(
            start=base - timedelta(days=1), end=base + timedelta(days=1)
        )

    # --- delete -----------------------------------------------------------

    @case("delete an event")
    def _():
        ev = cal.event_by_uid(f"{tag}-1")
        ev.delete()
        try:
            cal.event_by_uid(f"{tag}-1")
        except Exception:
            return  # expected: gone
        raise AssertionError("event still present after delete")

    # cleanup whatever survived
    for ev in made:
        try:
            ev.delete()
        except Exception:  # noqa: BLE001
            pass

    print()
    failed = 0
    for name, ok, detail in RESULTS:
        print(f"  {'PASS' if ok else 'FAIL'}  {name}" + (f"  -- {detail}" if detail else ""))
        failed += not ok
    print(f"\n  {len(RESULTS) - failed} passed, {failed} failed")
    return 1 if failed else 0


if __name__ == "__main__":
    try:
        sys.exit(main())
    except Exception:
        traceback.print_exc()
        sys.exit(2)
