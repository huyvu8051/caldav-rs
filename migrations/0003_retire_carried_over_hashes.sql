-- Replace the argon2 digests that 0002 renamed into the password column.
--
-- 0002 renamed `password_hash` to `password` and auth.rs switched to a
-- constant-time plaintext comparison. It said what that does to rows written
-- earlier: their digest keeps the new name, a plaintext comparison against
-- `$argon2id$...` never matches, and those principals stop authenticating.
-- That much was intended and is recorded there.
--
-- What it did not account for is that the portal shows the credential. `/me`
-- reads the password back through the provisioning API and prints it, so an
-- account carried across displayed
--
--     $argon2id$v=19$m=19456,t=2,p=1$pE93...$JQgQ...
--
-- in the Password field, as the string to type into a calendar client. Which
-- is also, now, literally true -- the digest IS the stored password, so
-- typing all 97 characters of it would authenticate. A credential nobody can
-- have chosen, displayed as if they had.
--
-- These accounts are already locked out of their real password, and the
-- portal no longer holds a copy to restore (its 0008 dropped the column), so
-- there is nothing to recover and nothing further to break. Issuing a new
-- password is the only move that ends with a working account, and `/me`
-- shows it on the next load.
--
-- Self-guarding by the WHERE clause, which is the whole design and not a
-- detail: migrate() replays every file in this directory on every startup,
-- so an unqualified UPDATE would hand every principal a new password on each
-- boot and break the accounts it just fixed. `LIKE '$argon2%'` matches
-- nothing once this has run, on every boot thereafter, forever.
--
-- Matching argon2 exactly rather than anything PHC-shaped: a person is
-- allowed to choose a password that starts with `$`, and clobbering a
-- working credential to tidy up a pattern is a worse bug than the one being
-- fixed.
--
-- gen_random_uuid(), not md5(random()): random() is not a cryptographic
-- source and this is a credential. Core since PG 13; the cluster is 16.
DO $mig$
DECLARE
    retired int;
BEGIN
    -- `current_schema()`, for the reason 0002 spells out: each integration
    -- test runs in its own schema, and an unscoped catalogue lookup sees
    -- another test's table.
    IF EXISTS (
        SELECT 1 FROM information_schema.columns
        WHERE table_schema = current_schema()
          AND table_name = 'principal'
          AND column_name = 'password'
    ) THEN
        UPDATE principal
           SET password = replace(gen_random_uuid()::text, '-', '')
         WHERE password LIKE '$argon2%';
        GET DIAGNOSTICS retired = ROW_COUNT;
        IF retired > 0 THEN
            -- WARNING, not NOTICE. sqlx logs Postgres notices under
            -- `sqlx::postgres::notice` at INFO, and every deployment runs
            -- `RUST_LOG=info,sqlx=warn` -- so the first run of this file
            -- rotated passwords in production and said nothing, and the only
            -- way to find out was to reload the portal and look. An account
            -- whose password changed with nothing recording that it did is
            -- the failure this line exists to prevent, and at NOTICE it did
            -- not prevent it.
            RAISE WARNING
                'retired % carried-over argon2 digest(s); those principals have a new password, visible on the portal',
                retired;
        END IF;
    END IF;
END
$mig$;
