#!/usr/bin/env python3
"""Run Apple's CalDAVTester suites against a running caldav-rs.

CalDAVTester is the conformance suite Apple wrote for the server that largely
drove CalDAV's standardisation, and its 162 CalDAV test files are
Apache-2.0 -- permissively licensed, unlike every CalDAV *server* worth
reading. What is not usable is its harness: the repository was archived in
2024 and `src/manager.py` and `src/caldavtest.py` are Python 2, `print "..."`
and all. Porting twenty thousand lines of it is its own project.

The test files, though, are declarative: method, URI, headers, a body, and a
list of named verification callbacks. This runs that subset directly.

Supported verifications, which between them cover the discovery and read
suites:

    statusCode          the response status is in the expected set
    propfindItems       the named properties came back, under 200 or 404
    multistatusItems    the expected hrefs appear in the multistatus
    dataMatch           the body matches a fixture file
    prepostcondition    the DAV:error carries the expected condition

Anything else is reported as SKIPPED rather than silently passed. A harness
that quietly treats "I cannot check this" as "this is correct" is worse than
no harness: it produces a green result that means nothing.

    python3 tests/conformance/run.py --suite propfind.xml --base http://127.0.0.1:8099
"""

from __future__ import annotations

import argparse
import base64
import http.client
import os
import re
import sys
import xml.etree.ElementTree as ET
from dataclasses import dataclass, field
from urllib.parse import urlparse

DAV = "DAV:"
CALDAV = "urn:ietf:params:xml:ns:caldav"

# Set once in main(); fixture paths in the suites are relative to it.
ROOT = [""]


@dataclass
class Outcome:
    name: str
    description: str
    status: str  # PASS | FAIL | SKIP
    detail: str = ""


@dataclass
class Stats:
    results: list[Outcome] = field(default_factory=list)

    def add(self, o: Outcome) -> None:
        self.results.append(o)

    def count(self, status: str) -> int:
        return sum(1 for r in self.results if r.status == status)


class Client:
    """Minimal DAV client. http.client rather than requests, so the suite has
    no dependency beyond the standard library."""

    def __init__(self, base: str, user: str, password: str):
        u = urlparse(base)
        self.host = u.hostname
        self.port = u.port or (443 if u.scheme == "https" else 80)
        self.secure = u.scheme == "https"
        self.prefix = u.path.rstrip("/")
        token = base64.b64encode(f"{user}:{password}".encode()).decode()
        self.auth = f"Basic {token}"

    def request(
        self, method: str, path: str, headers: dict, body: str | None, auth: bool = True
    ):
        conn = (
            http.client.HTTPSConnection(self.host, self.port, timeout=20)
            if self.secure
            else http.client.HTTPConnection(self.host, self.port, timeout=20)
        )
        # A test may declare `user=""` to mean "send nothing" -- several
        # check that an unauthenticated request is refused. Always attaching
        # credentials made the server look like it was skipping auth when it
        # was the runner handing them over unasked.
        h = dict(headers)
        if auth:
            h["Authorization"] = self.auth
        if body is not None and "Content-Type" not in h:
            h["Content-Type"] = "application/xml; charset=utf-8"
        conn.request(method, self.prefix + path, body=body, headers=h)
        res = conn.getresponse()
        data = res.read().decode("utf-8", "replace")
        conn.close()
        return res.status, dict(res.getheaders()), data


def substitute(text: str, vars: dict[str, str]) -> str:
    """CalDAVTester writes `$calendarhome1:` for its variables. The colon is
    part of the token, not a separator."""
    for key, value in sorted(vars.items(), key=lambda kv: -len(kv[0])):
        text = text.replace(f"${key}:", value)
    return text


def local(tag: str) -> str:
    return tag.rsplit("}", 1)[-1]


def verify(callback: str, args: dict[str, list[str]], status: int, body: str) -> tuple[bool, str]:
    """Returns (ok, detail). Raises NotImplementedError for callbacks this
    runner does not understand -- the caller turns that into SKIP."""
    if callback == "statusCode":
        wanted = args.get("status", [])
        if not wanted:
            return (200 <= status < 300, f"status {status}")
        ok = any(_status_matches(status, w) for w in wanted)
        return ok, f"status {status}, wanted {wanted}"

    if callback in ("propfindItems", "multistatusItems"):
        # CalDAVTester has two operators this runner does not implement:
        #   `$$name:`  capture the value for a later test to compare against
        #   `!$name:`  assert the value differs from a captured one
        # Both need state across tests. Reporting them as failures would be
        # reporting the runner's gap as the server's, so they are unsupported.
        for key in ("okprops", "props", "okhrefs", "hrefs"):
            for want in args.get(key, []):
                if "$$" in want or "!$" in want or "$" in want:
                    raise NotImplementedError("variable capture / comparison")
        missing = []
        for key in ("okprops", "props", "okhrefs", "hrefs"):
            for want in args.get(key, []):
                needle = want.strip()
                if not needle:
                    continue
                # Properties arrive as `{DAV:}displayname`; the body carries
                # them as a prefixed element name.
                if needle.startswith("{"):
                    needle = local(needle)
                if needle not in body:
                    missing.append(want.strip())
        for want in args.get("badprops", []) + args.get("notokprops", []):
            needle = local(want.strip()) if want.strip().startswith("{") else want.strip()
            if needle and needle in body and "404" not in body:
                missing.append(f"unexpected {want.strip()}")
        return not missing, ("missing " + ", ".join(missing[:4])) if missing else "all present"

    if callback == "prepostcondition":
        want = (args.get("error") or [""])[0].strip()
        needle = local(want) if want.startswith("{") else want
        return (needle in body) if needle else False, f"looking for {want}"

    if callback == "dataMatch":
        path = (args.get("filepath") or [""])[0]
        if path and ROOT[0]:
            path = os.path.join(ROOT[0], path)
        if not path or not os.path.exists(path):
            raise NotImplementedError(f"fixture {path} not available")
        expected = open(path, encoding="utf-8").read()
        return _loose_equal(expected, body), "body comparison"

    raise NotImplementedError(callback)


def _status_matches(status: int, want: str) -> bool:
    want = want.strip()
    if want.isdigit():
        return status == int(want)
    # CalDAVTester writes "2xx" and similar.
    m = re.fullmatch(r"(\d)xx", want, re.I)
    return bool(m) and status // 100 == int(m.group(1))


def _loose_equal(a: str, b: str) -> bool:
    norm = lambda s: re.sub(r"\s+", " ", s).strip()
    return norm(a) == norm(b)


def run_suite(
    path: str, root: str, client: Client, vars: dict[str, str], stats: Stats, verbose: bool
):
    try:
        tree = ET.parse(path)
    except ET.ParseError as e:
        stats.add(Outcome(os.path.basename(path), "", "SKIP", f"unparsable: {e}"))
        return

    doc = tree.getroot()
    for suite in doc.iter("test-suite"):
        suite_name = suite.get("name", "?")
        if suite.get("ignore") == "yes":
            continue
        for test in suite.findall("test"):
            if test.get("ignore") == "yes":
                continue
            name = f"{suite_name}/{test.get('name', '?')}"
            desc = (test.findtext("description") or "").strip()
            req = test.find("request")
            if req is None:
                continue

            method = (req.findtext("method") or "GET").strip()
            ruri = substitute((req.findtext("ruri") or "/").strip(), vars)
            headers = {}
            for h in req.findall("header"):
                headers[(h.findtext("name") or "").strip()] = substitute(
                    (h.findtext("value") or "").strip(), vars
                )

            body = None
            data = req.find("data")
            if data is not None:
                fp = (data.findtext("filepath") or "").strip()
                if fp:
                    # `Resource/...` is relative to the checkout root, not to
                    # the suite's own directory.
                    full = os.path.join(root, fp)
                    if not os.path.exists(full):
                        stats.add(Outcome(name, desc, "SKIP", f"fixture missing: {fp}"))
                        continue
                    body = substitute(open(full, encoding="utf-8").read(), vars)

            try:
                # An explicitly empty `user` attribute means anonymous.
                anonymous = req.get("user") is not None and req.get("user").strip() == ""
                status, _, response = client.request(
                    method, ruri, headers, body, auth=not anonymous
                )
            except Exception as e:  # noqa: BLE001 -- any transport failure is a test failure
                stats.add(Outcome(name, desc, "FAIL", f"{type(e).__name__}: {e}"))
                continue

            verifies = req.findall("verify")
            if not verifies:
                stats.add(Outcome(name, desc, "SKIP", "no verification declared"))
                continue

            ok, detail, skipped = True, [], False
            for v in verifies:
                callback = (v.findtext("callback") or "").strip()
                args: dict[str, list[str]] = {}
                for arg in v.findall("arg"):
                    key = (arg.findtext("name") or "").strip()
                    args[key] = [substitute((x.text or ""), vars) for x in arg.findall("value")]
                try:
                    passed, why = verify(callback, args, status, response)
                except NotImplementedError as e:
                    skipped = True
                    detail.append(f"unsupported: {e}")
                    continue
                if not passed:
                    ok = False
                    detail.append(f"{callback}: {why}")

            if skipped and ok:
                stats.add(Outcome(name, desc, "SKIP", "; ".join(detail)))
            elif ok:
                stats.add(Outcome(name, desc, "PASS"))
            else:
                stats.add(Outcome(name, desc, "FAIL", "; ".join(detail)))
            if verbose:
                print(f"  {stats.results[-1].status:5s} {name}  {stats.results[-1].detail}")


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--base", default="http://127.0.0.1:8099")
    ap.add_argument("--user", default="alice")
    ap.add_argument("--password", default="hunter2")
    ap.add_argument("--calendar", default="work")
    ap.add_argument("--tests", default=os.environ.get("CALDAVTESTER", ""),
                    help="path to a ccs-caldavtester checkout")
    ap.add_argument("--suite", action="append", default=[],
                    help="suite filename, repeatable; default is a known-good set")
    ap.add_argument("-v", "--verbose", action="store_true")
    args = ap.parse_args()

    if not args.tests or not os.path.isdir(args.tests):
        print("Point --tests (or $CALDAVTESTER) at a ccs-caldavtester checkout:")
        print("  git clone --depth 1 https://github.com/apple/ccs-caldavtester")
        return 2

    vars = {
        "userid1": args.user,
        "pswd1": args.password,
        "principal1": f"/principals/{args.user}/",
        "principaluri1": f"/principals/{args.user}/",
        "calendarhome1": f"/calendars/{args.user}",
        "calendarpath1": f"/calendars/{args.user}/{args.calendar}",
        "calendar": args.calendar,
        "root": "/",
        "principals_users": "/principals/",
        "principals": "/principals/",
    }

    suites = args.suite or ["propfind.xml", "current-user-principal.xml", "ctag.xml", "get.xml"]
    ROOT[0] = args.tests
    client = Client(args.base, args.user, args.password)
    stats = Stats()

    for suite in suites:
        path = os.path.join(args.tests, "scripts", "tests", "CalDAV", suite)
        if not os.path.exists(path):
            print(f"  SKIP  {suite} (not in this checkout)")
            continue
        print(f"\n{suite}")
        run_suite(path, args.tests, client, vars, stats, args.verbose)

    print(
        f"\n  {stats.count('PASS')} passed, {stats.count('FAIL')} failed, "
        f"{stats.count('SKIP')} skipped"
    )
    for r in stats.results:
        if r.status == "FAIL":
            print(f"    FAIL {r.name}: {r.detail}")
            if r.description:
                print(f"         {r.description}")
    # Skips are not failures, but they are not successes either -- a harness
    # that counts "I could not check this" as green is worse than none.
    return 1 if stats.count("FAIL") else 0


if __name__ == "__main__":
    sys.exit(main())
