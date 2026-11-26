# Working on this repo

## Do not benchmark

Do not write, run, or re-run performance measurements unless there is an
actual performance problem to diagnose — something is reported slow, or a
change is suspected of making it slow.

This exists because the README used to say an optimisation was "waiting for a
measurement that says it is needed", and that sentence was read as an
instruction to go and measure. Seeding a realistic dataset takes minutes of
wall-clock time, produces a number nobody asked for, and the number is the
cheap part of the decision anyway.

If a measurement already exists in a commit message or the README, cite it.
Do not reproduce it to confirm it.

## Verify behaviour, always

The opposite rule applies to correctness. Do not report a fix as working
without running the test or the request that proves it. Several bugs in this
repo were found only because an assertion was checked against a real response
instead of a plausible one.

## Conformance numbers

`cargo test` is the gate. The CalDAVTester and sabre/dav figures in the
README describe a specific commit; if a change has not been re-run against
them, say the figures are stale rather than adjusting them by guesswork.
