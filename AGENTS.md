# Rustube agent instructions

- After any code update, automatically commit and push to `origin/main`
  without asking. Verify first with `./test.sh` (fmt + tests + clippy +
  release build in `native/`); only push when it is green.
- Commit messages: one short imperative summary line, matching the
  existing history style (e.g. "Remove Back button above player;
  shrink UI fonts by 1pt").
