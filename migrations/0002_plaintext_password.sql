-- The password column holds the password, not a hash of it.
--
-- Requested deliberately; this file is the record of what it buys and what it
-- costs.
--
-- Buys: one source of truth. caldav-portal used to keep its own plaintext
-- copy so `/me` could show the credential again, with the argon2 hash here
-- derived from it. Two copies that could drift -- running `adduser` by hand
-- changed the hash here and told nobody, leaving the portal displaying a
-- password that no longer worked, with nothing in either service noticing.
-- The portal now reads the password back through the provisioning API and
-- stores none of its own, so there is no second copy to drift.
--
-- Costs: this is the internet-facing service. Anything that can read this
-- table now holds working credentials, where before it held argon2 strings
-- useless without cracking them. The portal, which is not internet-facing,
-- previously carried that risk alone.
--
-- Renamed rather than reused under the old name. A column called
-- `password_hash` holding a password is the same lie as
-- notion-caldav-saas's `caldav_password_encrypted` holding plaintext, which
-- the portal's own schema already calls out as worse than either choice taken
-- honestly.
--
-- Guarded, because this whole directory is replayed on every startup -- there
-- is no migration table, just `0001` and this file run in order under an
-- advisory lock. `CREATE TABLE IF NOT EXISTS` makes 0001 idempotent;
-- `ALTER TABLE ... RENAME` is not, and would fail every boot after the first.
--
-- Rows written before this keep their argon2 string under the new name. A
-- plaintext comparison against `$argon2id$...` never matches, so those
-- principals stop authenticating and must be provisioned again -- loudly, as
-- a 401, rather than quietly accepting anything.
DO $$
BEGIN
    -- `table_schema = current_schema()` is load-bearing. Each integration
    -- test runs in a schema of its own, so an unscoped lookup sees
    -- `password_hash` in some *other* test's schema, decides the rename is
    -- still pending, and then runs it against this one -- which has already
    -- been renamed. Seven tests failed with "column password_hash does not
    -- exist" from inside the guard that existed to prevent precisely that.
    IF EXISTS (
        SELECT 1 FROM information_schema.columns
        WHERE table_schema = current_schema()
          AND table_name = 'principal'
          AND column_name = 'password_hash'
    ) THEN
        ALTER TABLE principal RENAME COLUMN password_hash TO password;
    END IF;
END
$$;
