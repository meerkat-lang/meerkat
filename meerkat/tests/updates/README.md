# Update examples for `--check`

Each program here declares services and then updates them. Its first line
states what `meerkat --check -f <file>` must report:

- `// check: ok`: the static checks pass;
- `// check: error: <text>`: they fail, and the error contains `<text>`.

`meerkat/tests/update_check.rs` runs every file and compares. These cover
E1 of `docs/plan/sequential-code-updates-plan.md`: checking an update's
steps without executing them. They state static validity only. A program
that passes `--check` may still fail when run, until E2 executes updates
step by step; the plan's example corpus (unit X) will add expected runtime
results.
