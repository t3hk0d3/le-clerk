---
name: clerk
description: Lease shared resources through the clerk, and register new ones. Use before you use a dev board, serial device, API token or other thing other agents may use at the same time, a port or service other agents or sessions also use (not your own dev server), or anything the project's docs or your memory say is leased through the clerk; to check who holds a resource or what is free; to hand back a lease; when the user says to take it anyway; when a clerk notice (offer, expiry warning, yield request, cleanup window, a brief after /clear or resume) reaches you; and when the user asks to register, add or set up shared things ("register the boards on my hub"), or you need something `clerk resources` does not show. Not for ordinary local work nobody else shares. Not for working on the clerk's own source.
---

# The clerk

The clerk hands out shared things (boards, ports, services, tokens) one
holder at a time. You use it through the `clerk` command in your Bash tool.
Every result is Markdown: labelled fields (IDs, times with how far away,
a `usage` field), what happened, and a last line `Next: …`
with the step the clerk expects. Errors start `## Error: <code>`, then a
message ending with the next step, then their details (e.g. who is
waiting). Follow `Next:`. Piping to `jq` or `python`? Add `--json`.

**Never coordinate resources by messaging other agents.** No "are you done
with the board?" messages, no claiming in chat or files. The clerk is the
only place leases are taken, queued, yielded and returned.

## The lease loop

1. **Find it:** `clerk resources --tag esp32c6` (every tag must match).
   Nothing fits: it is not registered; read [registering.md](registering.md).
2. **Lease it before you touch it:**
   `clerk acquire <resource> --for 30m --purpose "flash and test OTA"`
   (`<resource>/<unit>` for a specific unit). `--for` may be left out (1h
   default), but declare an honest duration and a purpose others can read;
   `--interruptible` for long work you can pause. A container or bench that
   outlives your session: `clerk hand` (see "Long unattended runs" below).
3. **Granted** (exit 0): read the grant's descriptions and `usage` before
   using the unit: how to connect, gotchas, what "clean" means. A unit handed
   over without confirmed cleanup is marked dirty (or abandoned by its previous
   owner): check it first.
4. **Queued** (exit 6): not a failure; **never acquire again** (a repeat
   returns the same request). The result gives your position and request id;
   the clerk claims the offer for you and wakes you when your turn comes, so
   carry on or end your turn. An offer arrives already claimed: run
   `clerk leases --mine` and read its usage before you touch the unit.
5. **Done:** clean up as the usage says, then
   `clerk release <lease> --note "<state you leave it in>"`. The state
   of the board (firmware on it, what is wired) goes in `--note`, never in the
   unit's description, which says what the unit is.
6. **Who used it before:** `clerk history <resource>/<unit>` shows past
   holders and the notes they left.

## Long unattended runs (soaks, containers, benches)

Your lease ends with your session, not with the bench. Start the bench
first, then `clerk acquire <resource>/<unit> --held-by 4242` (its pid), or
`clerk hand <lease> --pid 4242` for a lease you hold. The lease lives as long
as that process: it never expires or passes on while it runs, and ends
when it exits. For a container use its host pid
(`docker inspect -f '{{.State.Pid}}'`). Release it with a `--note` when you
are done with the bench.

**Queued behind your own bench or container** (you acquired without
`--held-by` and the device it has open blocked you)? Repeat the same
`clerk acquire` with `--skip-checks`: it upgrades your queued request. The
grant is then yours, not the bench's, so run `clerk hand <lease> --pid 4242`
to let the bench hold it. Use `--skip-checks`, never `--override`, for that.

## How the clerk reaches you

You run nothing to hear from the clerk. While you hold or are queued for
something, the clerk wakes you when it needs you, even if your turn has
ended. The notice arrives as hook feedback that starts `Le Clerk notice (not
an error):`, with `## Notice: <kind>` blocks and, for an offer, the lease you
now hold (claimed for you). Act on it.

- An expiry warning wakes you only when someone is waiting for the unit.
- `clerk leases --mine` shows what you hold and your queue positions.
- An error `session_not_hosted`: **tell the user** (the hooks are not
  reaching the clerk); do not work around it.

## While you hold it

- **Expiry warning:** if it says someone is waiting, `clerk extend <lease>
  --for 15m` before the end, or finish up; if it says nobody waits, do
  nothing. An extension may be refused when someone with higher priority
  waits.
- **Past your end:** with nobody waiting, you keep the lease. No extension
  is needed while nobody waits: extend only when the clerk tells you someone
  does. Once someone queues for the unit you get a cleanup window; if you
  don't confirm, the unit is handed over as abandoned.
- **Yield request** (interruptible leases): pause at a safe point, clean up,
  `clerk confirm <lease> yielded`; or `clerk yield <lease> --refuse`.
- **Overridden:** your lease ends; stop using the unit.

[leasing.md](leasing.md) has the details: cleanup windows, borrowers,
overrides, subagents and `claude -p`.

## Rules

- `--override "<the user's reason>"` only when the user told you to take
  something anyway. It is audited. Never on your own judgement. Stopping
  the daemon (`clerk daemon stop`) needs it too; `daemon restart` does not.
- `not_yours`: the lease or request belongs to another holder; leave it.
- After `/clear` the previous conversation's leases are released; the brief
  at the start says so. Lease again if you still need them.
- If you registered something, record its resource and unit ids in the
  project's docs or your memory so later sessions reuse them.
