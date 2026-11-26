# caldav-rs

A CalDAV server. Postgres-backed, Rust, MIT/Apache-2.0.

Early: discovery and read work end to end. Writing does not yet.

```bash
# Postgres on 55432 (any instance will do)
createdb caldav
DATABASE_URL=postgres://user:pass@127.0.0.1:55432/caldav cargo run
cargo test
```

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

Each test gets its own Postgres schema, pinned through the connection string.
The first version dropped and recreated shared tables instead, so parallel
tests deleted each other's rows: 11 of 13 failed and the two that passed were
simply the two that got there first. Running them serially would have hidden
that rather than fixed it.

## Not done yet

- `PUT` / `DELETE` — the store supports both, the handlers do not
- `calendar-query` ignores its filter and returns everything. A superset is
  correct but wasteful; narrowing it needs `time-range` over recurring events,
  which means RRULE expansion (`rrule` crate, not by hand)
- `sync-collection` — the schema is ready, the report is not
- `MKCALENDAR`, `PROPPATCH`
- Passwords are compared, not hashed. `auth::verify` is a placeholder and is
  marked as one; argon2 before anything real is stored.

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
