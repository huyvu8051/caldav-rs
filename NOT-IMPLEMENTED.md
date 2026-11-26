# What this server does not do, and why

Ordered by whether it would actually bite a deployment, not by size. The
short version: one entry here can produce a *wrong answer*; everything else
is a feature that is absent and says so.

---

## Can produce a wrong answer

### A TZID that is neither an IANA name nor defined in the object

`TZID=` is resolved two ways: as an IANA name (`Europe/Zurich`), which is
what Apple, Google, Thunderbird and DAVx5 all send, and failing that from a
VTIMEZONE carried in the object itself, which is how Outlook's
`W. Europe Standard Time` arrives. A TZID that is neither has nothing to
resolve it with and is read as UTC — wrong by the zone's offset.

Reading it as UTC is deliberate rather than refusing the object: being an
hour out is a smaller failure than losing an event over a zone name nobody
recognised.

There is a second approximation next to it. When the clocks go back, 02:30
happens twice, and nothing in the iCalendar says which one was meant. The
earlier is taken — the same choice `chrono` makes and the one every client
assumes — but it is a choice, not a derivation.

**Cost to close:** small for the first half (a mapping table for the handful
of Microsoft zone names). The ambiguous hour cannot be closed at all without
information the format does not carry.

---

## Absent, and nothing here needs it

### LOCK (WebDAV class 2)

Locking a resource so another client cannot write it while you hold it.

CalDAV does not use it. Concurrency is handled by `ETag` + `If-Match`, which
this server implements and tests, and Apple Calendar, Thunderbird and DAVx5
never take a lock. This is also why the `DAV:` header says `1, 3` and not
`1, 2, 3`: the `2` *means* LOCK. Advertising it unimplemented would have
clients request locks the server ignores, with both sides believing something
is protected.

**Cost to close:** a real subsystem — lock tokens, timeouts, `If:` header
parsing, lock discovery — for a guarantee the clients already get another
way.

### Scheduling (RFC 6638)

Meeting invitations: sending them, receiving replies, keeping each
attendee's `PARTSTAT` in step, and looking up another person's free-busy
before proposing a time.

It needs `schedule-inbox` and `schedule-outbox` collections, the iTIP
protocol on top, and a delivery path — iMIP over email when the other party
is on a different server. This is the largest single item on the list.

It is also irrelevant to what this server currently is: one principal's
calendar, mirrored for clients to read. Scheduling only starts to matter when
several people on *this* server invite each other.

Not to be confused with the `free-busy-query` REPORT, which **is**
implemented: that answers "when is this calendar busy" from the VEVENTs it
holds. What is missing is free-busy *between principals*, through the outbox.

### CardDAV, ACL, sharing

- **CardDAV** is contacts. A separate protocol over the same WebDAV base;
  it would be built beside this, not inside it.
- **ACL** is per-principal permissions. The rule today is that a calendar
  belongs to exactly one principal, and anyone else gets **404, not 403** —
  403 would confirm the resource exists.
- **Sharing** means showing one principal's calendar to another, and needs
  ACL first.

All three only mean anything with more than one user.

### COPY and MOVE of a whole collection

They work on objects. On a calendar or a calendar home they answer **501**.

The reason is not effort. The change log is keyed by `calendar_id`, and every
sync token is a number *inside* one calendar. Moving a calendar either
rewrites history beneath the tokens clients are holding, or strands those
tokens without telling anyone. Both lose data quietly.

501 is chosen over the two tempting alternatives: 405 tells a client to stop
trying the method entirely, which is wrong because objects do support it; 403
reads as a permission problem that might go away as a different user.

**Cost to close:** designing what a sync token means across a move, which is
a schema question, not a handler question.

### `<C:limit-freebusy-set>` cannot be reached

The modifier trims a stored VFREEBUSY's periods to the window asked about.
It is implemented and unit-tested against `render` — and unreachable over
HTTP.

`ical::parse` indexes a row on the object's first VEVENT, VTODO or VJOURNAL.
An object containing only a VFREEBUSY has none, so PUT refuses it, so there
is no stored VFREEBUSY for the modifier to trim.

The fix was deliberately *not* to loosen `parse`: that would relax a storage
decision to serve a rare modifier. Instead `tests/calendar_data.rs` pins the
refusal, so the gap is visible in the suite rather than assumed, and the day
VFREEBUSY becomes storable that test fails and says so.

No client known to this project sends one — busy time is asked for with
`free-busy-query`, which works.

---

## Properties and reports a client may ask for

None of these breaks a request outright -- an unknown property comes back
`404` inside the multistatus, which is the correct answer and what a client
expects for anything optional. They are listed in the order a real client is
likely to miss them.

### `DAV:current-user-privilege-set`

The one worth doing next. Some clients read it to decide whether a collection
is writable and present it read-only when they cannot tell. Behaviour without
it is client-dependent rather than uniformly broken, which is the awkward
kind of gap: it works until it doesn't, on someone else's machine.

### `CALDAV:supported-collation-set`

RFC 4791 7.5.1. A client that checks before using `i;unicode-casemap` gets no
answer. Both collations are implemented, so this is the server failing to
advertise what it can already do.

### `DAV:expand-property` REPORT

Apple's clients use it during discovery to fetch a principal's properties in
one round trip instead of several. They fall back cleanly, so the cost is
latency, not failure. Note that an unrecognised REPORT currently returns 400;
that is correct for a malformed body and arguably wrong here, where the body
is well-formed and names a report this server does not implement.

### `DAV:principal-property-search`, `DAV:principal-search-property-set`

Attendee lookup -- "who can I invite?". Only meaningful alongside scheduling,
which is absent, so these are blocked behind the same decision.

### `DAV:quota-available-bytes`, `DAV:quota-used-bytes`

RFC 4331. Apple asks for them on a calendar home. Nothing here enforces a
quota, so the honest answer is to leave them absent rather than invent a
number.

### Server limits: `min-date-time`, `max-date-time`, `max-instances`, `max-attendees-per-instance`

RFC 4791 5.2.6-5.2.9. `max-resource-size` is advertised; these four are not.
A client cannot learn the limits up front and finds them by being refused.

### `DAV:creationdate`

Trivial, and currently absent; `getlastmodified` is there.

### MKCOL creates a calendar

`MKCOL` is dispatched to the same handler as `MKCALENDAR`, so a client asking
for a plain collection gets a calendar. Nothing in this server has a use for
a plain collection, which is why it was never separated, but the request is
being answered with something other than what it asked for.

### VAVAILABILITY (RFC 7953), managed attachments (RFC 8607), timezones by reference (RFC 7809)

Not implemented, and not asked for by any client this project has seen.

## Operational, not protocol

### Accounts can only be created from the command line

`caldav-rs adduser <name> <password> [calendar]`, which in the cluster means:

```
kubectl exec -n caldav deploy/caldav -- caldav-rs adduser <name> '<password>' personal
```

There is no registration, no password change, no account deletion. For a
personal server that is adequate. For anything resembling the multi-tenant
shape of `notion-caldav-saas` it is the first thing that has to be built, and
it is a product decision rather than a missing RFC.
