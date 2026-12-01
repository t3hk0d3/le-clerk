# CLI reference

`clerk --help` and `clerk <command> --help` have every flag; this page is
the map. Concepts are explained in [concepts.md](concepts.md).

## Inventory

```sh
clerk types                                   # types, settings, checks, placeholders
clerk resource create <id> --type device|service|generic [--scope user|project|project:<path>] \
  [--description …] [--tag …]… [--usage … | --usage-file …] \
  [--health <check>]… [--health-command <script>]
clerk resource update <id> [--scope …] [--description …] [--tag …]… | [--add-tag …] [--remove-tag …] \
  [--usage … | --usage-file …] [--health <check>]… [--health-command <script>] [-f <path>]
clerk resource show <id> [--scope …]
clerk resource delete <id> [--scope …]
clerk resources [--tag …]…                    # list, all tags must match (also `resource list`)
clerk resources <resource>[/<unit>] [--scope …]   # same as `resource show`; not with --tag
clerk show <resource>[/<unit>] [--scope …]    # alias of `resource show`

clerk unit add <resource> <unit> [--scope …] [--description …] [-f <path>] \
  --path … | --host … --port … [--listen] [--scheme …] [--service-id …] | --key …
clerk unit update <resource> <unit> …         # the same flags; unset settings are kept
clerk unit retire <resource> <unit> [--scope …]   # removed once its lease ends
clerk unit remove <resource> <unit> [--scope …]   # a free unit, now
clerk unit note <resource> <unit> <text>      # the state you leave the unit in; "" clears it
```

`resource create|update` and `unit add|update` also read their fields from a
YAML file with `-f <path>`, or `-f -` for stdin (stdin is never read
implicitly). On update only the keys present change. A field given both as
a flag and in the YAML is refused, as is an unknown key. `resource update
--tag` replaces every tag; `--add-tag` and `--remove-tag` edit the set (not
together with `--tag`).

```yaml
# clerk resource create c6-boards --type device -f c6.yaml
description: ESP32-C6 dev boards on the USB hub
tags: [esp32, esp32c6, devboard]
usage: |
  Flash with `idf.py -p {unit.path} flash`.
  Clean = erase flash.
```

Without `--scope`, `resource create` uses user scope, or in an agent
session the session's project when there is one (hardware should still go to
user scope: pass `--scope user`). Every `--scope`, on `resource`, `unit` and
the `admin` commands that take one, accepts `user`, `project` (the project of
the working directory) or `project:<path>`. Without it, `update`, `show`,
`delete` and the unit commands look in your project, then in user scope; to
reach a user resource that a project resource hides, say `--scope user`.
An agent may not name a scope on `resource show|update|delete` (refused as
`scope_not_allowed`, exit 4); it works on what its project sees. On
`unit add|update|remove|retire` the same `--scope` is a usage error (exit 2):
a unit takes its resource's scope, so the agent drops `--scope`.

`clerk resources <resource>` and `clerk show <resource>` print what `resource
show` prints, with the same errors and the same `--scope`. `clerk resources`
takes either an id or `--tag`, not both (usage error).

Limits: ids match `^[a-z0-9][a-z0-9._-]{0,62}$`; a description is one line of
at most 200 characters (what the unit *is*; state goes in a note); a resource has at most 16 tags, each 1 to 32 lowercase
letters, digits or `-`, starting with a letter or digit; usage is at most 4096
bytes; a unit note is at most 500 characters (`note_too_long`). Violations
are usage errors (exit 2).

Wherever a command takes `<resource> <unit>` (`unit update|retire|remove|note`)
it also takes `<resource>/<unit>`, and `resource show <resource>/<unit>`
shows that one unit.

## Leasing

```sh
clerk acquire <resource>[/<unit>] [--for <d>] [--purpose …] [--interruptible] \
  [--priority low|normal|high] [--skip-checks] [--held-by <pid>] [--wait | --no-wait]
clerk run <resource>[/<unit>] [--for <d>] [lease options] [--wait] -- <command>…
clerk hand <lease> --pid <pid>                # give a lease to a running process
clerk attach <lease>                          # live view again (claims an offer)
clerk claim <lease>                           # claim an offer
clerk cancel <request>
clerk extend <lease> --for <d>                # new end: now + d
clerk extend <lease> --cleanup                # the one cleanup extension
clerk release <lease> [--cleanup] [--note <text>]
clerk confirm <lease> clean|yielded [--note <text>]
clerk interruptible <lease> on|off
clerk yield <lease> --refuse
clerk reclaim <lease>
clerk wait [--follow] [--once] [--timeout <d>]
```

Durations are `<n>s|m|h|d`, up to 30 days. `--for` may be left out on
`acquire` and `run`: the lease gets `default_duration` from the config (3600
s), and the grant says "1h (default)". Declare an honest duration anyway.

- **`acquire`** on a terminal shows a live view: the queue position, then
  the grant and notices. Ctrl+C releases (or cancels while queued), Ctrl+]
  detaches. Without a terminal it prints the grant, or the queued request and
  exits 6; with `--wait` it waits for the grant. **`--wait` is refused in an
  agent session** (usage error): an agent acquires, and the clerk wakes it
  when its turn comes.
- **`--skip-checks`** grants a specific unit (`<resource>/<unit>`) without
  its health checks: you vouch for it. It never takes a unit from a lease
  holder and is audited. A repeat `acquire` with `--skip-checks` for a
  request already queued upgrades that request, keeping its place and
  re-checking at once (an offer already made stands). On a `device` unit
  whose path is missing it grants with a warning ("not present at <path>;
  reach it another way"), and `claim` of an offer says the same.
- **`--note`** (on `release` and `confirm … clean`, or `clerk unit note`) records the state you
  leave the unit in, for the next holder: up to 500 characters, with its
  writer and time; an empty text clears it. Only the unit's holder or the
  user may set it; declining an offer (`release` of an offered lease) takes
  none (`bad_state`). It shows in grants, `resource show`, `status`,
  `leases --mine` and `history`.
- **`hand` and `--held-by`** give a lease to a running process (a bench or
  container, by its host pid; for a container
  `docker inspect -f '{{.State.Pid}}' <name>`). `hand` takes a live lease of
  yours; `acquire --held-by` leases straight to the process, but only when
  granted at once (a queued request stays yours: `hand` the lease later).
  The lease then follows the process: it never expires or passes to
  another holder while the process runs, even past its end with someone
  waiting (their `blocked_by` names the process), and it ends, unit dirty
  (`holder_gone`), when the process exits or its pid is reused. It is never
  interruptible (`--held-by` with `--interruptible` is a usage error;
  `hand` turns it off and says so), `attach` on it is refused, a borrowed
  lease cannot be handed, and pid 1, the daemon, kernel threads, an
  agent's own Claude Code process and a process of another running agent
  session are refused (`invalid_pid`, saying why). The handing session gets the notices while it is
  alive. The user, the handing session and any agent session of the lease's
  project may release, extend or note it; others need `--override`.
- **`--interruptible`** (on `acquire` and `run`) is for agent sessions only;
  anyone else gets a usage error. Leases from the command line are never
  interrupted.
- **`run`** waits in the queue (people), or in an agent session exits 6 when
  queued unless `--wait` is given; then runs the command with the unit in its
  environment: `CLERK_LEASE_ID`, `CLERK_RESOURCE`, `CLERK_UNIT` and
  `CLERK_UNIT_<SETTING>` (`CLERK_UNIT_PATH`, `CLERK_UNIT_HOST`,
  `CLERK_UNIT_PORT`, …). Exit 0 confirms cleanup; anything else marks the
  unit dirty. When the lease ends before the command does, `run` sends it
  SIGTERM; if it is still running after the cleanup window (at most 30 s) it
  sends SIGKILL.
- **`extend --cleanup`** asks for the lease's one cleanup extension, while it
  is in its cleanup window (the notice says when); it adds
  `cleanup_extension` seconds once and takes no `--for`.
- **`wait`** prints your notices as they arrive. In an agent session it is
  one batch, ending with the first notice that needs action (the plugin's
  `Stop` hook does this for agents); `--follow` keeps printing, for tools that stream a command's
  output (`--timeout <d>` gives up after that long with an empty batch,
  `--once` returns after the first batch). Only one wait runs per session. If
  the daemon is stopped on purpose, a batch `wait` ends with exit 0 and says
  so, while `wait --follow` exits 5.
- **Priority** (`low`, `normal`, `high`) orders the queue for a unit: higher
  first, then first come first served. A request may also ask an
  interruptible holder to yield when its priority is higher, or equal with a
  shorter duration than the holder has left. A holder's `extend` is refused
  while a request of strictly higher priority waits for its unit (unless the
  lease is interruptible).

## Looking around

```sh
clerk status [<resource>[/<unit>]]   # every unit, or one resource or unit: holder, queue, health, dirty flag, note
clerk history <resource>[/<unit>] [--limit n]   # who used it before and what they left
clerk leases [--mine]         # live leases (--mine: this agent session's, and `watched`)
clerk queue <resource>
clerk log [--since <when>] [--actor <holder>] [--action …] [--limit n] [--wide]
clerk promotions
clerk approve <promotion> [--as <id>]
```

`leases --mine` reports `watched`: true once the session's `Stop` hook watcher
has armed, so the clerk wakes the agent. In a watched session `clerk wait`
exits 0 at once and says no wait is needed. A session that `/clear`s is not
watched until its new watcher arms.

Only `get_lease` (what `clerk wait` and the hooks read) carries `contended`;
`release`, `confirm`, `attach` and the other lease answers do not.

`history` shows each unit's live and past leases, newest first (10 per unit,
`--limit` 1 to 100): start, end, how it ended, the dirty flag and the note.
The holder shows as `you`, `an agent of this project`, `another agent`, `a
process` or `the user`; purposes only where `blocked_by` would show them; no
session ids. A project resource asked from another project is `not_found`.
Agents may run it without `--override`.

`log --since` takes `<n>s|m|h|d` ago (`2h`) or an RFC 3339 time; `--actor` takes
`session:<id>`, `pid:<pid>` or `user:<tag>`. Agents need `--override` for `log`,
`promotions` and `approve`.

## Admin

Hard tools for when something goes wrong. They skip the normal rules and are
all logged. The state-changing ones ask for confirmation on a terminal (or
need `--yes`); `admin export` and `admin doctor` without `--fix` just run. An
agent needs `--override "<reason>"` for every `admin` command except those
two.

| Command | Does |
|---------|------|
| `admin release <lease>` | end a lease now, unit dirty (also `release --force`) |
| `admin evict <holder>` | end every lease and request of a holder |
| `admin dequeue <request>`, `admin clear-queue <resource>` | queue surgery |
| `admin remove-unit`, `admin delete-resource` | even if held or queued for (`--scope`) |
| `admin clean <resource>/<unit>` | clear a dirty flag (`--scope`) |
| `admin link <a> <b>`, `admin unlink <a> <b>` | fix duplicate detection (`--scope-a`, `--scope-b`) |
| `admin move <resource> --to user\|project:<path>` | change scope (`--from` when the id exists in several) |
| `admin rename <resource> <new-id>` | a resource, or a unit with `--unit` (`--scope`) |
| `admin edit-lease <lease>` | `--for`, `--priority`, `--interruptible true\|false` (never true for a process-held lease) |
| `admin doctor [--fix]` | find (and repair) damage |
| `admin export [--out f [--force]]`, `admin import --in f [--replace]` | back up and restore the inventory (`--out` makes a new `0600` file; `--force` overwrites, `--replace` overwrites existing resources) |

## The daemon

The first command starts it; it keeps running in the background. `clerk
daemon` with no subcommand runs it in the foreground instead (for systemd or
debugging); it logs to `daemon.log` in the state directory.

```sh
clerk daemon status
clerk daemon restart          # after upgrading clerk; leases survive
clerk daemon stop
clerk hook <event>            # the Claude Code hooks call this; see claude-code.md
```

- **One daemon per store.** The daemon holds a lock next to the database
  (`clerk.db.lock`) for its whole life, so a second `clerk daemon` refuses
  with `daemon_already_running` (exit 5). Clients find the socket through
  `daemon.addr` in the state directory, whatever run directory the daemon
  uses.
- **A stop is deliberate; a crash is not.** `daemon stop` leaves a `stopped`
  marker in the state directory. A command that only waits (`clerk wait`,
  the live view) then does not restart the daemon, and ends saying it was
  stopped; any one-shot command starts a new daemon and clears the marker. A
  crash leaves no marker, so waiters start a daemon again.
- **Versions and protocol.** A client works with a daemon of another version
  if both speak the same protocol (currently 5). On a protocol change the
  client refuses the daemon (`protocol_mismatch`, exit 5) and says to run
  `clerk daemon restart`; waits that are running end with `protocol_mismatch`
  too. After an upgrade, run `clerk daemon restart`.
- **Agent policy.** In an agent session `--override "<reason>"` is required
  for `daemon stop` (a `restart` is open), the `admin` tools except `export`
  and a `doctor` without `--fix`, handing a lease to another holder, and the
  commands listed under `--override` in `clerk --help` (`approve`,
  `promotions`, `log`, `release --force`, taking a unit another holder has).
  The daemon enforces this for its own calls, whichever client sends them.
  The reason is the client's own word: the policy guards agents against
  mistakes, not against a hostile process running as you (see
  [the trust model](claude-code.md#trust-model)).
- **Environment.** An automatically started daemon, and the custom health
  checks it runs, get only `HOME`, `PATH`, `XDG_*`, `CLERK_HOME`, `LANG` and
  `RUST_LOG` from their parent's environment; checks also receive the
  unit's `CLERK_*` variables.
- **Health checks.** `exists`, `accessible`, `not-open` and `port-free` run
  in place; `tcp-connect`, `http` and custom checks run off the engine
  thread, each bounded by `health_timeout`. A cold acquire (no recent check
  result) waits up to `health_timeout` plus 2 s for the check before it
  queues.

[troubleshooting.md](troubleshooting.md) has the error codes and what to do.

## Output

- On a terminal: block lists with colour (`NO_COLOR` turns colour off,
  `--ascii` limits to ASCII).
- Without a terminal: JSON for scripts, one document per command; `--json`
  gives JSON everywhere.
- In a Claude Code agent session (`CLAUDE_CODE_SESSION_ID` set): labelled
  Markdown ending with a `Next:` line, so a script and an agent get different
  output from the same command. `CLERK_AGENT_FORMAT=json` (or `--json`) gives
  JSON instead; `CLERK_AGENT_FORMAT=human` gives the terminal view.

[cli-output.md](cli-output.md) shows each view.

## Exit codes

| Code | Meaning |
|------|---------|
| 0 | done |
| 1 | internal failure |
| 2 | usage error (bad flag, bad value; `ambiguous_path`: a `/dev/serial/by-id/` path of a USB adapter with no serial, which every identical adapter shares: use the `/dev/serial/by-path/…` link the error names) |
| 3 | not found |
| 4 | refused or conflict (`busy`, `not_yours`, `session_not_hosted`, `override_required`, …) |
| 5 | daemon unavailable, unresponsive, speaking another protocol, already running, or its store newer than this build (`store_too_new`) |
| 6 | queued (non-interactive `acquire`, or an agent's `run` without `--wait`) |
| 130 | interactive `acquire` or `attach` ended by Ctrl+C |

**`clerk run`** exits with the command's own status once the command has
started: its code, 127 when it cannot be started, 128+n when signal n killed
it. That can look like a clerk code (a command that exits 4). In an agent
session `run` therefore ends its output with `- child_exit: N` (or
`{"child_exit": N}` in JSON); an error before the command started (codes 1 to
6) prints an `## Error:` block and has no `child_exit` line.

[troubleshooting.md](troubleshooting.md) maps every error code to its exit code.

## Files and configuration

| What | Default | With `CLERK_HOME=<dir>` |
|------|---------|-------------------------|
| socket (`clerk.sock`), `daemon.lock` | `$XDG_RUNTIME_DIR/clerk/` (else `<state dir>/clerk/`) | `<dir>/run/` |
| database (`clerk.db`), `clerk.db.lock`, `daemon.addr`, `stopped`, daemon log (`daemon.log`) | `$XDG_STATE_HOME/clerk/` (default `~/.local/state/clerk/`) | `<dir>/state/` |
| config (`config.toml`) | `$XDG_CONFIG_HOME/clerk/` (default `~/.config/clerk/`) | `<dir>/config/` |

`config.toml` is read when the daemon starts: change it, then run `clerk
daemon restart`. Unknown keys, and values that are not positive (the ratio
must be between 0 and 1), make the daemon refuse to start. It sets timings,
in seconds unless noted, and how long finished records are kept, in days:

```toml
warning_lead_max = 300      # expiry warning, at most this early
warning_lead_ratio = 0.2    # …and at this fraction of the duration
cleanup_window = 120        # how long a holder has to clean up and confirm
cleanup_extension = 120     # added once by `clerk extend <lease> --cleanup`
claim_window = 300          # how long an offer waits to be claimed
yield_window = 120          # how long an interruptible holder has to answer
health_timeout = 10         # one health check's limit
reconnect_grace = 60        # an agent's leases after its Claude Code exits
retention_days = 90         # days (not seconds): ended leases and the audit log
notice_retention_days = 7   # days: delivered notices, and notices nobody will take
default_duration = 3600     # `acquire` and `run` without --for (1 s to 30 days); the CLI reads it
```

The daemon sweeps once a day, and at start, for what is past retention.
Live leases, and notices a live holder has not been given, are never swept.

Environment variables the clerk reads: `CLERK_HOME`, `XDG_STATE_HOME`,
`XDG_CONFIG_HOME`, `XDG_RUNTIME_DIR`, `HOME`; `CLAUDE_CODE_SESSION_ID` and
`CLAUDE_PID` (set by Claude Code: they make a caller an agent session);
`CLERK_AGENT_FORMAT` (`json` or `human`); `NO_COLOR`. The socket path must stay under 107 bytes; pick a short
`CLERK_HOME`.
