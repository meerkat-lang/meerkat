# Lecture demo cheat sheet (17-350, Dec 2026)

All commands run from the repository root. Dry-run results from Dec 3 2026 on
`issue-315-cli-frontends` @ fc1b69a are shown under each step.

## Before class

```bash
cargo build --release -p meerkat           # no compile pauses during the demo
(cd meerkat-wasm && wasm-pack build --target web --out-dir www/pkg)   # D7: the old pkg/ predates #217
```

### Servers

Pick one:

- **Cloud VM**:
  1. On the VM (repo checked out, release build): `demos/lecture/run-servers.sh --vm`
  2. Copy `/tmp/meerkat-lecture/urls.env` to the laptop and replace the VM's private IP with its public IP if they differ.
  3. Open TCP ports 9200–9801 and 9240–9241. (Avoid 9100: it is the printer port and often blocked.)
- **Localhost fallback**: `demos/lecture/run-servers.sh`

Then, in every laptop terminal:

```bash
source /tmp/meerkat-lecture/urls.env       # $ALICE $BOB $SRC $LEFT $RIGHT $INVERTER $HOMESVC $BOARD $DASH_*
mk() { target/release/meerkat --local "$@"; }   # localhost; for the VM drop --local
```

To reset every demo's state, run `demos/lecture/run-servers.sh --stop` and start the servers again. The updates in D6 and D7 can't be undone.

## D1: vars, defs, actions (laptop only)

```bash
mk -f demos/lecture/counter.mkt
```
→ `Service 'counter' loaded`, `@test(counter) passed`

REPL (`target/release/meerkat`), typing one line at a time:

```
service counter { var count = 0; pub def doubled = count * 2; pub def inc = action { count = count + 1; }; }
watch counter.doubled;
@test(counter) { do inc; do inc; }
```
→ `Watching: counter.doubled (current value: 0)`, then `[watch] counter.doubled: 0 => 4`

## D2: a transaction, then propagation

```bash
# terminal A (leave running through D3)
mk -f demos/lecture/watch_total.mkt --watch -i $ALICE -i $BOB
# terminal B
mk -f demos/lecture/transfer.mkt -i $ALICE -i $BOB
```

Terminal A then shows:

```
[update] alice.balance = Int { val: 90 }
          -> total = Int { val: 200 }      <- alice arrived alone: total waits, never shows 190
[update] bob.balance = Int { val: 110 }
          -> total = Int { val: 200 }
```

The two updates arrive in either order.

## D3: contention (RISKY: see note)

```bash
mk -f demos/lecture/stress10_alice_bob.mkt -i $ALICE -i $BOB & mk -f demos/lecture/stress10_bob_alice.mkt -i $ALICE -i $BOB; wait
```

**Dry-run result:** the invariant always held. Every watcher line said `total = 200` in every run, including failed ones. But most client runs **failed** with one of:
- `Wait-die abort: transaction died contending for read lock on 'balance'` (retry limit reached)
- `Timeout waiting for remote action on service 'alice'`
- `Timeout waiting for remote lookup of 'bob.deposit'`

It failed in 8 of 12 client runs with 50 transfers each, and was no better with 10. Once failures start, the servers degrade until restarted (related: #54 lock leaks after silent aborts, #302 spurious commit timeouts, and Derek's RQ3). If you show it, frame it as *safety holds, liveness doesn't yet*. Restart the servers afterwards.

## D4: glitch freedom across machines

```bash
# terminal A
mk -f demos/lecture/watch_diamond.mkt --watch -i $LEFT -i $RIGHT
# terminal B (repeatable)
mk -f demos/lecture/bump.mkt -i $SRC
```

Expect 60 updates per run, every one `-> ok = Bool { val: true }`, even when `right.b` arrives before `left.a`. Reliable: 5 of 5 runs, 293 of 293 lines true.

## D5: static checks

```bash
mk --check -f meerkat/tests/test_cycle.mkt
```
→ `Error: "Static check error: type check error: dependency cycle detected at service 's1', member 'val1'."`

## D6: live updates that change a type

```bash
# terminal A
mk -f demos/lecture/update/watch_home.mkt --watch -i $HOMESVC
# terminal B
mk -f demos/lecture/update/bad_update.mkt  -i $INVERTER -i $HOMESVC
mk -f demos/lecture/update/good_update.mkt -i $INVERTER -i $HOMESVC
```

- `bad_update`: `Error: "Static check error: type check error: type mismatch: expected bool, found string."`
- `good_update`: `Atomic update transaction completed (2 updates)`, `@test(controller) passed`
- Terminal A: `-> solar = String { val: "on" }`, then `-> solar = String { val: "grid_tied" }`

## D7: web front end

```bash
(cd meerkat-wasm/www && python3 -m http.server 8000) &
echo "http://localhost:8000/?addr=$DASH_WS&path=dashboard.mkt"   # open this in the browser
mk -f demos/demo-2/controller.mkt -i $DASH_INVERTER -i $DASH_BATTERY -i $DASH_HOME
```

The page goes from `4 kW / 85% / true : "bool"` to `1 kW / 35% / "discharging" : "string"`, with Active Supply switching to Battery. Verified in headless Chromium; screenshots are in `demos/lecture/screens/`.

## D8: tables

```bash
# terminal A
mk -f demos/lecture/tables/desk.mkt --watch -i $BOARD
# terminal B
mk -f demos/lecture/tables/plan.mkt -i $BOARD
```

Terminal A: `backlog_min` goes 0 → 3 → 13 → 43, and `long_night` flips to `true`. Restart the `board` server to empty the table. Local alternative: `mk -f demos/demo-3/sprint.mkt`.

## Cleanup

`--stop` stops the Meerkat servers this script started, and the D7 web server on port 8000. It only affects the machine you run it on, so with the VM setup run it on both machines:

```bash
demos/lecture/run-servers.sh --stop   # on the VM: the Meerkat servers
demos/lecture/run-servers.sh --stop   # on the laptop: the D7 web server
ps -C meerkat -o pid,args             # should be empty on both
```

Stop any watchers still running in laptop terminals with Ctrl+C.
