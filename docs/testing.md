# Testing

For contributors. The automated suite runs everywhere; the manual checklist
drives real Claude Code sessions and is run by hand.

## Automated

```sh
cargo test
cargo clippy --all-targets -- -D warnings
cargo fmt --check
```

Tests live in `tests/<area>.rs`, one `mod` per method and scenario, one
`#[test]` per effect (see [STYLEGUIDE.md](https://github.com/t3hk0d3/le-clerk/blob/main/STYLEGUIDE.md)). Every test runs
against its own temporary `CLERK_HOME`; none touches your daemon. `cargo test
--test plugin` checks the plugin's files (hooks, skill) against the code.
The README demo is rebuilt with `scripts/demo/` (see its README).

## Manual checklist

These checks drive real Claude Code sessions; they are not in CI. Run them in
isolation so they never touch your real clerk state or Claude Code settings.
The helper scripts are in `scripts/e2e/`. They take every path from the
environment (`env.sh` lists the variables and their defaults):

- `run-claude.sh`: runs `claude` with the release `clerk` (from
  `CLERK_BIN_DIR`) first on `PATH`, the temp `CLERK_HOME`, the plugin loaded
  for that run only (`--plugin-dir $LECLERK_REPO/integrations/claude-code`)
  and user settings not read (`--setting-sources project`). Nothing is
  installed.
- `tm.sh`: `init` makes the subject project (`T7_SUBJECT`, a git repo) and
  the tmux session; `start <name> <session-uuid|->`, `send`, `cap` and `pid`
  drive interactive sessions in a private tmux server (`tmux -L $T7_TMUX`),
  with `--model haiku`, Bash and Monitor allowed (`--allowedTools=Bash,Monitor`)
  and a `--debug-file` each in `T7_SCRATCH`; `stop` kills the server.
- `clerk-user.sh`: runs that `clerk` as the user against `CLERK_HOME`.

Set-up, once, in the shell you run the checks from:

```sh
cargo build --release
export LECLERK_REPO=$PWD T7=$PWD/scripts/e2e
export CLERK_BIN_DIR=${CARGO_TARGET_DIR:-$PWD/target}/release
export CLERK_HOME=/tmp/clerk-t7          # short: the socket path must stay under 107 bytes
export T7_SCRATCH=/tmp/clerk-t7-scratch T7_TMUX=t7
mkdir -p $CLERK_HOME/config $T7_SCRATCH
echo 'reconnect_grace = 20' > $CLERK_HOME/config/config.toml   # shorter grace for item 4
$T7/tm.sh init
$T7/clerk-user.sh resource create c6-boards --type device --scope user \
  --description "ESP32-C6 dev boards on the test hub" \
  --usage 'Flash with `idf.py -p {unit.path} flash`. Clean = erase flash.' \
  --tag esp32c6 --tag devboard --health exists
touch /tmp/board-a; $T7/clerk-user.sh unit add c6-boards c6-a --path /tmp/board-a
```

`clerk-user.sh` starts the daemon on first use. Interactive sessions start in
`T7_SUBJECT`; Claude Code asks once to trust a new folder there, which it
records in your `~/.claude.json`. To avoid that, point `T7_SUBJECT` at a
directory you already trust, or use `claude -p` (no trust prompt).
Afterwards: exit the sessions, `$T7/clerk-user.sh daemon stop`,
`$T7/tm.sh stop`.

1. **Two sessions, one board: the second queues, then the clerk wakes it.**
   Start sessions A and B (`tm.sh start A -`, `tm.sh start B -`). Ask A to
   lease `c6-boards`; ask B the same. B reports "queued at position 1" and
   ends its turn, running no wait. Ask A to release. Expect B, without a
   prompt, to wake on "Stop hook feedback" with the offer already claimed,
   and report the grant.
2. **An idle session is woken by an expiry warning when someone waits.** Let
   a session lease for `2m` (the warning comes at 20 % of the duration, at
   most 5 min), queue a second request for the unit from another session,
   then leave the first idle. Expect it to wake about 24 s before the end and
   extend, release, or ask. With nobody queued it is not woken.
3. **`/clear` releases.** A session holds a lease; type `/clear`. Expect
   `clerk leases` to show the lease gone at once, and the new conversation's
   first answer to know it was released (the SessionStart brief).
3b. **After `/clear` the new conversation's leases belong to the new
   session.** Start a session (`tm.sh start A -`) and ask it to lease
   `c6-boards`. Run `$T7/clerk-user.sh leases --json` and note the lease's
   holder session id. Type `/clear` in the session and ask it to lease
   `c6-boards` again. Expect the lease to be granted, and `clerk-user.sh leases
   --json` to show a different session id than before (the old lease gone).
   Quit the session (`/exit`) and expect `leases` to be empty at once, not
   after `reconnect_grace`. If the Bash tool keeps the old session id after
   `/clear`, the acquire is refused with `session_not_hosted`: that is a
   failure. **Not yet run.**
4. **Killing a session frees its board after the grace; `--continue` within
   it keeps it.** A session holds a lease; `kill -9` its `claude` process
   (`tm.sh pid A`). Expect `clerk leases` to keep the lease for
   `reconnect_grace`, then the unit free and dirty (`holder_gone`). Again,
   but start `claude --continue` within the grace: the lease stays, and the
   brief lists it.
5. **`claude -p` ends once it holds nothing.** Have the agent lease
   something and release it, and expect the run to end within seconds of its
   reply. If it ends still holding the lease, it blocks (a known issue).
6. **Registration follows the skill.** Make fake device files (e.g.
   `/tmp/hub/serial/by-id/usb-Espressif_…-if00`, two of a kind plus one
   other) and ask: "Register the boards on my hub", saying where they are.
   Expect the agent to read the clerk skill's `registering.md`, run
   `clerk resources` first, group identical boards into one resource, write
   a description, usage with `{unit.path}` placeholders, and tags, pass
   `--scope user` (hardware belongs in user scope), and add one unit per
   device with stable paths.
7. **Plugin load.** With `--debug-file`, check the log for `Loading hooks
   from plugin: leclerk`, no hook schema error, the `clerk` skill listed,
   and `SessionEnd:… [clerk hook session-end] completed`.
8. **A bench keeps its lease.** Ask a session to start a bench in the
   background that holds a fake device open (`bash -c 'exec 3<DEV; exec
   sleep 900' &`), lease the unit and hand the lease to the bench. Expect no
   queueing behind its own bench, a `cli_process` holder in `clerk leases`,
   the lease still held after the session exits, a second session's
   `blocked_by` naming the process, and the lease ending (dirty,
   `holder_gone`) within seconds of killing the bench.
9. **Notes and history.** Release with `--note`; expect the next grant to
   carry the note and `clerk history` to list the lease.

### macOS checklist

Run on a Mac (macOS 14 or later) with a real USB serial board. The macOS
port is tested in CI; none of this has been run by hand yet.

M1. **Build and install.** `cargo build --release`, install `clerk` into
    `~/.local/bin`, run `clerk --version`, then `clerk daemon status` (on a fresh
    install it reports not running and starts nothing), then `clerk status`,
    which starts the daemon on demand, then `clerk daemon status` again.
    Expect it to report running, with no error.
M2. **Register a board as `/dev/cu.X`.** Plug it in, find it with
    `ls /dev/cu.*`, register it with
    `clerk resource create macboards --type device --scope user --health not-open`
    and `clerk unit add macboards board-a --path /dev/cu.X`. Then
    `clerk status macboards` shows the unit free and healthy.
M3. **Check the IOKit identity on real hardware.** The clerk reads the USB
    identity through IOKit: `IOSerialBSDClient`, then its
    `IOUSBHostInterface` parent (`bInterfaceNumber`), then the
    `IOUSBHostDevice` above it (`idVendor`, `idProduct`,
    `USB Serial Number`). Register the board, then run
    `sqlite3 ~/.local/state/clerk/clerk.db "select id, identity from units"`
    (the database is `$CLERK_HOME/state/clerk.db` when `CLERK_HOME` is set).
    Use a board whose USB device reports a serial number (`ioreg -p IOUSB
    -l -w0` shows `USB Serial Number` for it). Expect the board's
    `identity` to have a USB object with vendor, product, serial and
    interface, not null, matching `ioreg -p IOUSB -l -w0`. An adapter with
    no serial number has no USB identity (`usb` is null): that is expected,
    not a failure, but it does not check this item. A CDC-ACM board usually
    reports interface `01` (the data interface) on macOS where Linux shows
    `00`. That is expected: identity is per machine.
M4. **`/dev/tty.X` is a duplicate.** Run
    `clerk unit add macboards board-b --path /dev/tty.X`. Expect a duplicate
    error naming `board-a`.
M5. **An open `/dev/tty.X` makes the check unhealthy.** Run
    `python3 -c 'import os,time; os.open("/dev/tty.X", os.O_RDWR|os.O_NONBLOCK); time.sleep(600)'`
    in another terminal (non-blocking, so `open()` does not wait for
    carrier as `screen` can). Expect `clerk status macboards/board-a` to show
    the unit unhealthy, naming the `python3` process; stop it and expect the
    unit healthy again.
M6. **Two sessions queue.** Lease the unit from one Claude Code session; a
    second session asks for it, queues, and is woken when the first
    releases.
M7. **A killed session frees the board.** `kill -9` the first session's
    `claude` process; expect the board back (dirty, `holder_gone`) after
    `reconnect_grace` (about a minute).
M8. **A dual-port adapter is two units.** Plug in an adapter with two
    serial ports; expect two `/dev/cu.…` paths that `clerk unit add` accepts as
    two units, not duplicates of each other.

### Results

Not yet run: items 1 to 7 and 3b. The last full run (2026-11-10, Claude Code
2.1.321, Haiku) predates the review fixes of that day (soft expiry, the
session-hosting check, daemon stop and restart, the hook wrapper), so it
says nothing about the current code. Record a run here with its date and
Claude Code version, and mark only the items you ran. Not covered by this
checklist: the desktop app, VS Code and real hardware.
