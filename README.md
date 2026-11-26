# caldav-rs

A CalDAV server. Postgres-backed, Rust, MIT/Apache-2.0.

Discovery, read, write, filtering, free-busy, COPY/MOVE and incremental sync
all work.

```bash
createdb caldav
export DATABASE_URL=postgres://user:pass@localhost/caldav

cargo run -- adduser alice 'a long passphrase' work   # argon2id, prints the href
cargo run                                              # serves on :8099, BIND to change
cargo test
```

`DATABASE_URL` has no default. It briefly had one, and that default pointed
at a throwaway benchmark container on one developer's machine -- which is how
a server quietly writes into whatever happens to be listening.

There is no account until `adduser` makes one. Nothing is seeded.

### Against the cluster's shared Postgres

The role and database live in `infra`'s `postgres-shared` CNPG cluster, named
`caldav` for the namespace, `databaseReclaimPolicy: retain`.

```bash
kubectl port-forward -n postgres-shared svc/shared-rw 55999:5432 &
PW=$(kubectl get secret caldav-role -n postgres-shared -o jsonpath='{.data.password}' | base64 -d)
export DATABASE_URL="postgres://caldav:$PW@127.0.0.1:55999/caldav?sslmode=disable"
```

Two things that cost an hour the first time:

**Check the port-forward actually bound.** `kubectl port-forward` prints its
failure and keeps running, so a port already in use leaves you talking to
whatever else is on it. The first attempt here hit a local Homebrew Postgres
14 on the chosen port and reported `role "caldav" does not exist` -- a true
statement about the wrong server, and one that would have sent anyone
debugging CNPG for an afternoon. Grep the log for `Forwarding from`, and ask
the server what it is:

```bash
psql ... -c 'SELECT version()'      # expect PostgreSQL 16, not 14
```

**Do not point `cargo test` at the shared cluster.** The harness creates and
drops a schema per test, around 70 per run, in a database that sits beside
paying-customer data. Tests belong against a local or throwaway Postgres;
the cluster is for running the server, not for testing it.

## Why this exists

The two established open-source CalDAV servers were measured before writing
anything, and both were ruled out for the same product:

| | rustical | Stalwart |
|---|---|---|
| CalDAV | yes, plus WebDAV-Push | yes, plus RFC 6638 scheduling |
| Storage | SQLite only | internal |
| CORS | **none at all** | present but unusable — see below |
| Licence | AGPL-3.0 | AGPL-3.0 |

AGPL is the deciding factor for a commercial product. CORS was the technical
one, and it is worth recording precisely, because both get it wrong in a way
that looks fine until a browser is involved.

Stalwart answers **every** preflight with a fixed list:

```
access-control-allow-methods: POST, GET, PATCH, PUT, DELETE, HEAD, OPTIONS
```

Measured, including when the request asked about `PROPFIND`. A browser reads
that list, fails to find PROPFIND, and refuses to send it — so discovery never
starts and the client shows no calendars, with no error anywhere. Meanwhile
the same server's own `OPTIONS` response correctly advertises
`PROPFIND, REPORT, MKCALENDAR` in `Allow:`. The server can do it; the CORS
policy will not let a browser ask.

So `dav_cors()` here gets three separate things right, each of which is its
own silent failure:

* `PROPFIND` and `REPORT` in `allow-methods`, or discovery and sync never run
* `Depth` and `If-Match` in `allow-headers`, or `Depth: 1` and conditional
  writes are refused at the preflight
* `ETag` in `expose-headers`, or the client cannot read the version it needs
  for its next conditional write

## Shape

```
src/dav/resource.rs   path  ->  what it names
src/dav/xml.rs        parse requests, build 207 Multi-Status
src/dav/props.rs      which properties each resource answers
src/dav/handlers.rs   OPTIONS, PROPFIND, REPORT, GET
src/store/pg.rs       Postgres
migrations/           schema
```

Two decisions worth knowing about:

**`calendar_change` is append-only.** RFC 6578 sync-collection must report
deletions, and a deleted row cannot report itself. Every write appends here
and the calendar's `sync_seq` is the token. Adding this later would mean
every existing client resyncing from scratch.

**`getctag` and `sync-token` are the same counter.** They answer the same
question in two dialects, and keeping two of them in step is a bug waiting to
happen.

## Tests

The integration tests are not written from the RFC. Every request body in
`tests/discovery.rs` was captured off `rsdav` — the client this has to satisfy
first — talking to a working server. The RFC says what is *permitted*; a
client does one specific thing, and if any step of it breaks the client shows
no calendars and says nothing about why.

Each test gets its own Postgres schema, pinned through the connection string
and dropped by a `Drop` impl rather than a line at the end of the test -- a
failing assertion unwinds past that line and leaks exactly the schemas worth
inspecting. Before the `Drop`, 76 schemas and 32MB had piled up unnoticed.
The first version dropped and recreated shared tables instead, so parallel
tests deleted each other's rows: 11 of 13 failed and the two that passed were
simply the two that got there first. Running them serially would have hidden
that rather than fixed it.

## What works

| | |
|---|---|
| `OPTIONS` | advertises `DAV: 1, 3, calendar-access` |
| `PROPFIND` | Depth 0/1 on root, principal, home, calendar, object |
| `REPORT` | `calendar-query`, `calendar-multiget`, `sync-collection`, `free-busy-query` |
| `GET` / `PUT` / `DELETE` | with `If-Match` and `If-None-Match` |
| `COPY` / `MOVE` | calendar objects only, with `Destination` and `Overwrite` |
| `MKCALENDAR` / `PROPPATCH` | display name, colour, description, order |
| Auth | HTTP Basic over argon2id |

`free-busy-query` answers the busy time in a window as a single `VFREEBUSY`,
merged into the fewest periods. Only VEVENTs count, and only the ones that
occupy their slot: `TRANSP:TRANSPARENT` and `STATUS:CANCELLED` block nothing,
which is the difference between a free-busy report and a list of events.
Back-to-back meetings are one period, not two — there is no instant between
them at which anyone is free, and a zero-length gap is an opening some clients
will try to book.

`calendar-query` evaluates its filter for real: `comp-filter`, `prop-filter`,
`text-match` with `negate-condition`, `is-not-defined`, and `time-range`
including recurrence. Recurrence expansion is the `rrule` crate's — RRULE is
the most error-prone part of RFC 5545 and writing it by hand is a guaranteed
source of wrong answers.

`time-range` is half-open, per RFC 4791 9.9. Using `<=` instead is how a
"today" view grows yesterday's last meeting.

`<C:calendar-data>` honours its children (RFC 4791 9.6), which it previously
did not: the element was recognised as a requested property and the whole
stored object came back, so `<C:expand>`, `<C:limit-recurrence-set>` and a
`<C:comp>` selection were parsed by the client, sent, and discarded on
arrival. A phone asking for one month of a ten-year series still got the
series. All four modifiers now apply — expansion into per-instance components
with a `RECURRENCE-ID` and no recurrence rules, override limiting, partial
retrieval, and `<C:limit-freebusy-set>`.

This is the one place the server produces iCalendar text rather than
returning what was stored, and the exception is deliberate: an expanded
instance was never in the file, and a `<C:prop name="UID"/>` asks for fewer
bytes than arrived, so there is nothing verbatim to send. Even then the text
is built by filtering and rewriting the *original lines* rather than by
printing the parsed struct, so an X- property or an odd parameter quoting
survives. A request with no modifiers is still answered byte-for-byte from
the store, which is the case every client actually hits.

The free-busy merge uses `<=` and is not a counterexample to that: the two
comparisons answer different questions. *Selection* asks whether an event
touches a window, and an event ending exactly as the window opens does not —
`<`. *Coalescing* asks whether two busy stretches leave a gap, and back-to-back
meetings leave none — `<=`. Reusing the selection rule in the merge publishes a
free gap of zero length; reusing the merge rule in selection grows the window
by one meeting. Three unit tests fail if the merge comparison is changed to
`<`, which is the only thing keeping the two straight.

## Conformance

`tests/conformance/run.py` runs Apple's CalDAVTester suites against a running
server. The suites are Apache-2.0 and the harness is not usable: the repo was
archived in 2024 and its `src/manager.py` is Python 2, `print "..."` and all.
The test *files* are declarative, though -- method, URI, headers, body, named
verification callbacks -- so this runs that subset directly.

```sh
git clone --depth 1 https://github.com/apple/ccs-caldavtester /tmp/cdt
cargo run -- adduser alice hunter2 work
BIND=127.0.0.1:8099 cargo run &
python3 tests/conformance/run.py --tests /tmp/cdt --suite propfind.xml
```

Callbacks it does not implement are reported SKIPPED, never passed. A harness
that counts "I could not check this" as green produces a result that means
nothing -- and two of its own gaps looked exactly like server bugs before
they were traced: variable capture (`$$name:`) read as a missing property,
and tests declaring `user=""` for an anonymous request getting credentials
attached anyway, which made the server look like it was skipping auth.

It has already paid for itself. `DAV:propfind-finite-depth` was failing eleven
tests: the server silently clamped `Depth: infinity` to 1, so a client asking
for a whole tree got one level and no indication of it. It now refuses with
403 and the condition, as RFC 4918 allows.

Ten suites, reproducible with the command below, give **78 passed, 103
failed, 76 skipped**:

```
python3 tests/conformance/run.py --tests <ccs-caldavtester> \
  --base http://127.0.0.1:8099 --user alice --password hunter2 --calendar work \
  --suite propfind.xml --suite current-user-principal.xml --suite ctag.xml \
  --suite get.xml --suite options.xml --suite put.xml --suite delete.xml \
  --suite mkcalendar.xml --suite proppatch.xml --suite sync-report.xml
```

Most of the 103 are the harness, not the server. It does not execute the
suites' `<start>` setup blocks, so many REPORTs run against a calendar that
was never populated; it defines ten CalDAVTester variables where the suites
use about twenty, so unsubstituted URIs like `$taskspath1:/11.ics` go out
literally; and it runs only the first `<request>` of each test. Another
group is RFC 6638 scheduling, which this server does not implement.

That run predates COPY and MOVE and has not been repeated since, so the
numbers above still describe a server without them. They are left as
measured rather than adjusted by guesswork -- a conformance figure nobody
re-ran is a claim, not a measurement.

Every one of the 76 skips is the runner admitting it cannot check something,
never the server refusing: 51 need a value captured in one test and compared
in another, 9 need header verification, the rest are callbacks this runner
does not implement. A test is recorded as SKIP only when its checkable parts
*passed* and something else was uncheckable -- so the skip count rising while
failures fall is tests improving, not disappearing.

What is left is worth acting on, and it concentrates in three places:

1. **No `valid-filter` validation.** `<comp-filter name="VBOGUS"/>`, a
   calendar-query with no `<filter>` at all, and a `<time-range/>` with
   neither bound all return 207 instead of 403.
2. **PUT validation stops at "does it parse".** Multiple component types in
   one resource, mismatched UIDs, a duplicate UID at a second href, a UID
   changed on an existing resource, an invalid RRULE -- all accepted.
3. **Sync at the calendar-home level is absent.** `supported-report-set`,
   `sync-token` and `getctag` are 404 on `/calendars/<user>/`, and
   `sync-collection` there returns 403. They work per-calendar. Apple's
   clients use the home-level form.

Also: a bogus `sync-token` is accepted and answered with a full resync rather
than `DAV:valid-sync-token`, so a client whose token corrupts never finds
out; a PROPFIND body whose child is neither `prop`/`allprop`/`propname`
returns 207 rather than 400; and `GET` on a collection is 405 where Apple's
server returns an aggregated iCalendar -- not required by RFC 4791, but it is
why the `get.xml` suite scores 2 of 18.

### sabre/dav's filter table

`cargo test --test sabre_filter` runs sabre/dav's `CalendarQueryValidatorTest`
data -- 88 rows of (iCalendar, filter, expected) -- against this server's
filter. sabre is the implementation most clients were actually tested
against, so where the two disagree, it is worth assuming this one is wrong.

All 83 scored rows agree. They did not at first: 26 disagreed, and they were
four gaps rather than 26 bugs --

- **nested comp-filters never matched.** `ical::parse` modelled a single
  component, so a `VALARM` filter inside `VEVENT` was compared against the
  VEVENT's own name. The parser now builds the whole object as a tree, which
  is also what a filter is now evaluated against.
- **`param-filter` was ignored entirely**, so `DTSTART;VALUE=DATE` could not
  be filtered on. An ignored parameter condition does not make a query
  stricter, it makes it looser -- every such condition silently passed.
- **VTODO used the VEVENT time-range rule.** RFC 4791 9.9 is a table over
  DTSTART, DURATION, DUE, COMPLETED and CREATED, and the differences are not
  cosmetic: a task with only a DUE is in range for a window that *ends* on
  it, where an event with only a DTSTART is not.
- **VALARM trigger times were not computed at all**, including the relative
  triggers (`TRIGGER;RELATED=END:-PT2H`) that are the normal case, and
  `REPEAT`/`DURATION` alarms that fire more than once.

Fixing them moved the Apple run from 77 to 81 as well, which is the argument
for borrowing someone else's table rather than writing one's own: none of the
four was visible there.

One design fault fell out of it. `ical::parse` refused an object with no
UID, which conflated "cannot be stored" with "cannot be read" -- a filter
that says nothing about UID should not be defeated by its absence. The parser
now reads it and PUT is what refuses it.

## Debugging a client

`CALDAV_WIRE_LOG=1` with `RUST_LOG=caldav_rs=debug` logs every request and
response in full -- method, path, status, all headers, both bodies. It is off
by default and attached only when set, because it buffers both bodies to
print them, and a disabled feature that still copies every request into
memory is not disabled.

`Authorization` is redacted to its scheme. Bodies are not: they are the thing
being debugged. **Turning this on puts the contents of people's calendars
into wherever the logs go**, so it is for a development server or a
time-boxed investigation, not a setting to leave on.

A 412 also logs both sides of the comparison at debug level without the wire
log, because it is the one refusal a client cannot diagnose from the outside
-- the response says only "precondition failed", never which tag the server
was holding. That line immediately paid for itself: webcaldav sends
`If-Match: 2fa81e4c…` where the server holds `"2fa81e4c…"`, an entity-tag
with its quotes stripped. RFC 9110 defines an entity-tag as including them,
so the client is at fault, but no amount of staring at a 412 would have said
so.

## Working on this

See CLAUDE.md. The short version: do not benchmark unless something is
actually slow, and do not report a fix without running the thing that proves
it.

## Still missing

**[NOT-IMPLEMENTED.md](NOT-IMPLEMENTED.md)** has the list with the reasoning:
what each thing is, who needs it, why it is absent, and what closing it would
cost. In brief:

- One entry there can produce a *wrong answer* — a `TZID` that is neither an
  IANA name nor defined by a VTIMEZONE in the object has nothing to resolve
  it with and is read as UTC.
- LOCK, scheduling (RFC 6638), CardDAV, ACL and sharing are absent features,
  and none of them is needed by a single-principal calendar that clients only
  read. The `DAV:` header says `1, 3` rather than `1, 2, 3` precisely because
  `2` means LOCK.
- COPY and MOVE answer 501 on a whole collection: every sync token is a
  number inside one calendar, so moving a calendar would either rewrite
  history beneath the tokens clients hold or strand them silently.
- `<C:limit-freebusy-set>` is implemented and unreachable, because a
  VFREEBUSY-only object cannot be stored. The refusal is pinned by a test
  rather than left as an assumption.
- Accounts are created from the command line only.

## Licence and provenance

MIT OR Apache-2.0.

Written against the RFCs: 4918 (WebDAV), 4791 (CalDAV), 6578
(sync-collection), 5545 (iCalendar). No code was ported from any existing
server — `rustical` and Stalwart are both AGPL, and translating a program into
another language produces a derivative work, not a clean one.

`sabre/dav` (BSD-3-Clause) and Apple's `ccs-calendarserver` (Apache-2.0) are
permissively licensed and are the right places to *read* for the parts the
RFCs leave implicit — which properties clients insist on, and which of them
violate the spec in what direction.
