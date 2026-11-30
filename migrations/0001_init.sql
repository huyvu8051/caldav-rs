-- Every statement here is IF NOT EXISTS, and that is load-bearing rather
-- than tidy: this file runs in full on every process start, so a plain
-- CREATE TABLE fails the second time the server starts. It did. The error
-- was invisible for as long as the caller discarded it, which is the whole
-- argument against discarding it.
-- Schema notes
--
-- `calendar_change` is the part that is easy to get wrong and expensive to
-- add later. RFC 6578 sync-collection has to answer "what changed since token
-- T", *including deletions*, and a row that has been deleted cannot answer
-- for itself. So every create, update and delete appends here, and the
-- calendar's `sync_seq` is the token.
--
-- Shape follows sabre/dav's `calendarchanges` (BSD-3-Clause, read as a design
-- reference, not copied).

CREATE TABLE IF NOT EXISTS principal (
    id            bigserial PRIMARY KEY,
    username      text NOT NULL UNIQUE,
    display_name  text NOT NULL DEFAULT '',
    -- The password itself, not a hash of it, and named for what it holds.
    -- See migrations/0002 for why, and for what that costs.
    password      text NOT NULL,
    created_at    timestamptz NOT NULL DEFAULT now()
);

CREATE TABLE IF NOT EXISTS calendar (
    id            bigserial PRIMARY KEY,
    principal_id  bigint NOT NULL REFERENCES principal(id) ON DELETE CASCADE,
    -- The last path segment: /calendars/<user>/<uri>/
    uri           text NOT NULL,
    display_name  text NOT NULL DEFAULT '',
    description   text NOT NULL DEFAULT '',
    -- "#rrggbb" or "#rrggbbaa", Apple's calendar-color.
    color         text,
    order_hint    int NOT NULL DEFAULT 0,
    -- Olson name for calendar-timezone, e.g. Asia/Ho_Chi_Minh.
    timezone      text,
    -- Bumped on every write below. Serves as both getctag and sync-token.
    sync_seq      bigint NOT NULL DEFAULT 1,
    created_at    timestamptz NOT NULL DEFAULT now(),
    UNIQUE (principal_id, uri)
);

CREATE TABLE IF NOT EXISTS calendar_object (
    id            bigserial PRIMARY KEY,
    calendar_id   bigint NOT NULL REFERENCES calendar(id) ON DELETE CASCADE,
    -- The href's last segment, conventionally "<uid>.ics". Distinct from the
    -- iCalendar UID: a client may name the resource whatever it likes, and
    -- some do.
    uri           text NOT NULL,
    uid           text NOT NULL,
    -- The iCalendar object, stored verbatim. Never re-serialised on read:
    -- round-tripping loses X- properties the client put there.
    ics           text NOT NULL,
    etag          text NOT NULL,
    size          int NOT NULL,
    component     text NOT NULL DEFAULT 'VEVENT',
    -- Denormalised bounds for time-range queries. NULL start means a
    -- recurring object whose expansion has not been bounded yet.
    first_start   timestamptz,
    last_end      timestamptz,
    modified_at   timestamptz NOT NULL DEFAULT now(),
    UNIQUE (calendar_id, uri)
);

CREATE INDEX IF NOT EXISTS calendar_object_range_idx
    ON calendar_object (calendar_id, first_start, last_end);

-- Append-only. A deletion leaves a row here after calendar_object is gone,
-- which is the only way sync-collection can report it.
CREATE TABLE IF NOT EXISTS calendar_change (
    calendar_id   bigint NOT NULL REFERENCES calendar(id) ON DELETE CASCADE,
    sync_seq      bigint NOT NULL,
    uri           text NOT NULL,
    operation     smallint NOT NULL,  -- 1 added, 2 modified, 3 deleted
    PRIMARY KEY (calendar_id, sync_seq, uri)
);

CREATE INDEX IF NOT EXISTS calendar_change_seq_idx ON calendar_change (calendar_id, sync_seq);

-- A home-level sync-token, which is the form Apple's clients ask for. It
-- cannot be derived from the per-calendar counters: each calendar numbers
-- its own changes, so a single number over several of them names no
-- consistent point. The principal gets its own counter, bumped in the same
-- transaction as the calendar's, and the change log records both.
--
-- A sequence would have been the obvious choice and the wrong one: values
-- are assigned at insert and committed in another order, so a token holding
-- the highest value seen skips any transaction that took a lower number and
-- committed later. Incrementing a row serialises writes per principal, which
-- for a calendar server is no constraint at all, and leaves no gaps.
ALTER TABLE principal ADD COLUMN IF NOT EXISTS sync_seq bigint NOT NULL DEFAULT 1;
ALTER TABLE calendar_change ADD COLUMN IF NOT EXISTS home_seq bigint NOT NULL DEFAULT 0;
CREATE INDEX IF NOT EXISTS calendar_change_home_idx ON calendar_change (home_seq);

-- Pre-filtering a calendar-query by the indexed extent, rather than opening
-- every object to find out.
--
-- `last_end` already existed, but it recorded the master component's end,
-- which for a recurring event is the end of its *first* occurrence. Skipping
-- on that would drop a weekly meeting from every query after its first week.
-- It now holds the end of the last occurrence, and NULL means the series is
-- unbounded -- an RRULE with no COUNT and no UNTIL genuinely has no end, and
-- a row claiming one would be lying.
--
-- `horizon_known` exists because rows written before this change still carry
-- the old meaning, and nothing can recompute them without re-parsing every
-- object. FALSE means "this row's extent cannot be trusted", and the
-- pre-filter leaves those alone. New writes set it TRUE. A row that is never
-- rewritten is never skipped, which is slow and correct rather than fast and
-- wrong.
ALTER TABLE calendar_object
    ADD COLUMN IF NOT EXISTS horizon_known boolean NOT NULL DEFAULT false;
