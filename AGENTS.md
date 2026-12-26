# Via Core

Via is a Bitcoin rollup forked from zkSync Era. This public repository owns runtime behavior. Deployment repositories
control rollout.

## Keep the re-fork possible

ZKsync OS is the likely successor. Era `main` is no longer a target. No re-fork is approved. Defer target-specific
adapters until the
[start conditions](docs/research/refork-target-and-upstream-direction.md#exit-conditions-before-a-refork-starts) hold.

- Extend the existing Via owner. Prefix new Via components and files alongside inherited code with `via_`, as in
  [via_transactions_dal.rs](core/lib/dal/src/via_transactions_dal.rs). Inside Via directories, follow local naming.
- Separate Bitcoin and settlement rules from Era wiring, storage and configuration. Compose components in Via binaries.
  Keep inherited changes to small hooks. Explain why existing extension points fell short. Avoid cloning components.
- Preserve reusable inputs and expected decisions, including relevant restart and reorg cases.

Read [current guidance](docs/research/refork-target-and-upstream-direction.md#what-current-via-core-work-does-meanwhile)
for Via behavior changes and [prior art](docs/research/refork-preparation-prior-art.md) for re-fork planning.

## Reuse and duplication discipline

Trace callers beyond `via_*` and check both sides of [each affected pair](.github/sibling-paths.yml). Put shared
behavior in its existing owner or `core/lib/`. Each node keeps its scheduling, state and shutdown. Update the sibling,
[scope](.github/via-scopes.yml) and [area](.github/via-areas.yml) maps when ownership or paths change.

## When to ask

Handle edits, tests and refactors independently, including sharing equivalent main-node and verifier code. When a
change affects what either node accepts, signs or stores, who can authorize an action or how recovery works, state the
old and new behavior in the PR, because nodes on different versions can disagree. Ask only when the task leaves the
intended behavior open.

Get approval before deploying, changing live or shared systems, spending funds, using real keys, wallets or nodes, or
publishing private findings. Continue independent work while waiting. Keep secrets and local scratch out of commits.

## Protocol-sensitive changes

Check producers and consumers against the [correctness guide](docs/design/via-correctness-and-monitoring/README.md) and
[accepted decisions](docs/adr/). Explain how changes to messages, serialized bytes, hash inputs, signatures or stored
meaning affect old data and running nodes. Give temporary paths a removal condition.

Verify Bitcoin txid byte order. Match asynchronous block results by height and hash. Preserve error context. Update
dashboards and alerts when metrics change.

## Validation

Use focused tests or replay evidence. Reuse valid checks. Verify documentation facts and links. Run `git diff --check`
before pushing.

Keep Cargo incremental. Run one Cargo command at a time per checkout for Rust changes.

```bash
cargo test -p <crate>
zkstack dev lint --check
scripts/format-changed.sh --check-config
scripts/format-changed.sh --check --base origin/<PR-base-branch>
just via-check
just via-dup-check
```

For sibling paths, [structural rules](.github/lint/via-structural/ast-grep/rules/) or
[their script](.github/scripts/check-via-structural-rules.sh), run `just via-check-strict` even for documentation. It
replaces the last two Rust checks. See the [duplication and structural checks](.github/lint/via-structural/README.md).

Use [changed-line formatting](docs/formatting.md) for Via Rust. Whole-file formatting rewrites untouched code. Check
inherited files with `zkstack dev fmt --check`.

## Delivery and references

- Use the [issue tracker guide](docs/agents/issue-tracker.md) and [PR template](.github/pull_request_template.md).
  Explain deliberate copies and failed or skipped checks.
- Use `<type>(via-<area>): <imperative subject>` with a listed scope. Use `upstream-sync` for upstream integration and
  preserve imported commit messages.
- Record [decisions and terms](docs/agents/domain.md) with the implementing PR. Explain durable reasons in comments and
  cite pinned origins for adapted code.
- Consult the [Via guides](docs/via_guides/),
  [research workflow](docs/research/README.md#research-before-and-during-design-and-implementation) and
  [principle skills](docs/research/README.md#principle-skills-for-concrete-implementation-questions) as needed.
