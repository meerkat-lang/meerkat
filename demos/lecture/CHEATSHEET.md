# Lecture demo cheat sheet (17-350, Dec 2026)

All commands run from the repository root. Dry-run results from Dec 3 2026 on
`issue-315-cli-frontends` @ fc1b69a are shown under each step. The output of
D2, D4, D6 and D8 was rechecked on Dec 7 on `main` @ 78a0ff8, whose `--watch`
prints `[watch] svc.def: old => new` only when a value changes.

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
Watching: view.a (current value: 100)
Watching: view.b (current value: 100)
Watching: view.total (current value: 200)
[watch] view.a: 100 => 90       <- alice arrived alone: total waits, never shows 190
[watch] view.b: 100 => 110
```

`a` and `b` copy the two balances, so each update shows as it arrives, in either order. `total` never prints, because it never changes from 200.

## D3: contention

```bash
mk -f demos/lecture/stress10_alice_bob.mkt -i $ALICE -i $BOB & mk -f demos/lecture/stress10_bob_alice.mkt -i $ALICE -i $BOB; wait
```

Both clients pass (`@test(teller) passed` each), and the watcher from D2 never prints a `view.total` line: `total` stays 200 throughout.

Rechecked Dec 13 on localhost, release build: 6 of 6 runs passed on `main` @ 2e19bb3 and on the #213 PR 4c branch (#364), each run of both clients taking 0.1–0.2 s. This is not yet tried on the VM.

The Dec 3 dry run, on `issue-315-cli-frontends` @ fc1b69a, failed in 8 of 12 client runs, with wait-die aborts after the retry limit and timeouts waiting for remote actions and lookups, and the servers degraded until restarted. Fixes merged since then, likely #359's to dropped inbound streams and the #213 transaction work, appear to have resolved this. The invariant held in every run then too, so if a run does fail, frame it as *safety holds, liveness doesn't yet*, and restart the servers afterwards.

## D4: glitch freedom across machines

```bash
# terminal A
mk -f demos/lecture/watch_diamond.mkt --watch -i $LEFT -i $RIGHT
# terminal B (repeatable)
mk -f demos/lecture/bump.mkt -i $SRC
```

Terminal A shows `bottom.a` and `bottom.b` drifting out of step, and never a `bottom.ok` line:

```
Watching: bottom.a (current value: 1)
Watching: bottom.b (current value: 2)
Watching: bottom.ok (current value: true)
[watch] bottom.a: 1 => 2
[watch] bottom.b: 2 => 4
[watch] bottom.a: 2 => 3
[watch] bottom.a: 3 => 4
[watch] bottom.b: 4 => 8
[watch] bottom.b: 8 => 10      <- right got ahead of left: b = 10 while a = 4
[watch] bottom.a: 4 => 5
...
```

A watch reports changed values, not every message, so updates that arrive close together merge: one run of 30 bumps printed 49 lines rather than 60. The Dec 3 dry run with the old per-update trace was reliable: 5 of 5 runs, 293 of 293 lines `ok = true`.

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
- Terminal A: `Watching: panel.solar (current value: "on")`, then, after `good_update`, `[watch] panel.solar: "on" => "grid_tied"`

## D7: web front end

```bash
# terminal C (leave running; Ctrl+C after the demo)
(cd meerkat-wasm/www && python3 -m http.server 8000)
# terminal B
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

On the machine running the servers (the VM, or the laptop for the localhost fallback):

```bash
demos/lecture/run-servers.sh --stop   # the Meerkat servers this script started
ps -C meerkat -o pid,args             # should be empty
```

Stop the D7 web server and any watchers still running in laptop terminals with Ctrl+C.

If `run-servers.sh` fails or is interrupted while starting the servers, it stops the ones it had already started, so you can fix the problem and run it again.
