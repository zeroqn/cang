# A `gh` proxy for the cang registry, with host-side approval

## Summary

Extend the shipped `cang registry` with a second route family, `/v1/gh/*`, and a
sibling process, `cang registry gh-worker`. A guest asks for a **typed** `gh`
action (`pr.create`, `issue.create`, `api.delete`, ...). Read verbs answer
immediately. Every mutating verb is parked as a pending request carrying the
argv the host would run and a digest of it; a human approves **on the host**,
over a unix socket the guest has no path to; only then does the worker exec the
host's authenticated `gh`. The GitHub token never enters the guest, and no
destructive action runs without a fresh, single-use, digest-bound approval.

```text
  host                                           guest (cang-<slug>)
  ┌───────────────────────────┐                  ┌──────────────────┐
  │ cang registry gh-worker   │  exec (approved  │ gh shim / curl   │
  │  own Landlock + seccomp   │  actions only)   │  CANG_GH_ADDR    │
  │  execs `gh` on the host   │ ◀──────┐         │  + registry token│
  └───────────┬───────────────┘        │         └────────┬─────────┘
   worker.sock│ (unix, status dir)     │                  │ POST /v1/gh/actions
              ▼                        │                  │ GET  /v1/gh/actions/<id>
  ┌───────────────────────────┐        │                  ▼
  │ cang registry serve       │────────┘       ┌───────────────────────┐
  │  typed verbs, pending     │◀───────────────│ 127.0.0.1:47311       │
  │  table, approval gate     │  gateway addr  │ (guest-reachable too) │
  └───────────┬───────────────┘                └───────────────────────┘
   approvals.sock│ (unix, status dir, 0600, SO_PEERCRED)
              ▼
  ┌───────────────────────────┐
  │ cang registry approvals   │  the human, in a HOST terminal
  └───────────────────────────┘
```

## Goals

- Proxy the `gh` actions an in-guest agent actually needs to finish work:
  create an issue, create a PR, comment/review, merge, close, and the
  destructive family (`api -X DELETE`, branch/release/label/secret deletion).
- **Approval gate.** No mutating action executes without an approval issued by
  the host user, bound to the exact request the user saw, single-use, and
  expiring. `destructive` verbs are never pre-approvable.
- **No credential in the guest.** The guest holds only the HMAC label token it
  already has for `discover`; the GitHub credential stays where `gh` already
  keeps it on the host.
- Keep the guest surface small and inspectable: a closed verb table, not argv
  pass-through; no `gh` binary in the image.
- Reuse the registry's lifecycle, token, status file and confinement discipline
  rather than inventing a second daemon model.
- A durable ledger that answers "who approved what, and what happened".

## Non-goals

- `gh`'s whole CLI surface. Extensions, gists, `ssh-key`, `repo clone`,
  `auth login`, `auth token` and anything that prints a credential are refused
  by name.
- A general HTTPS forward/CONNECT proxy, or a TLS-intercepting MITM.
- Gating `git push`, git-over-HTTPS credentials, or general guest egress. The
  guest keeps its own network; this gate covers the GitHub API surface only
  (see "Honest limits").
- Minting GitHub App installation tokens, or per-repo token scoping.
- Being a boundary against a hostile in-guest agent for non-`gh` traffic.

## Everything this design has to fit

Measured or read at `4274bde9`, 2026-12-13. These are the constraints, not
preferences; each one decides a section below.

| fact | where |
|---|---|
| The daemon binds `127.0.0.1:47311`, one request per connection, `MAX_BODY_BYTES = 64 KiB`, routes `/v1/health`, `/v1/guide`, `/v1/discover`, `/v1/register`, `DELETE /v1/services/<name>` | `crates/cang/src/runtime/registry/server.rs:19-20,136-166` |
| `--map-host-loopback` makes a **loopback-only** listener reachable from a default-mode guest at the host's default-route gateway (measured: `rc=0` at `10.16.1.17:PORT`) | `docs/wayfinder/guest-service-discovery/tickets/03-reachability-contract.md` |
| ⇒ **every route on the daemon's port is guest-reachable.** "Loopback-only" is an egress fact for LAN peers, never a guest boundary. Approval therefore cannot be an HTTP route on that port. | conclusion from the two rows above |
| The daemon's Landlock grants exactly `status_dir` (rw), `/proc`, `/dev` (ro) and one `BindTcp` port; `AccessFs::from_all(ABI::V5)` at `HardRequirement` | `crates/cang/src/runtime/landlock.rs:870-905` |
| That writable set is `ReadFile\|WriteFile\|ReadDir\|Execute\|Truncate\|MakeReg\|MakeDir` - **no `MakeSock`**, so the daemon cannot even create a unix socket today | `crates/cang/src/runtime/landlock.rs:879-884` |
| ⇒ the daemon cannot read `/nix/store` or `~/.config/gh`, so it cannot `exec` a host `gh`; and Landlock domains are monotonic - a child can only narrow, never widen, so no forked child of the daemon can either | `crates/cang/src/runtime/landlock.rs:870-905` |
| The registry seccomp asset is an allowlist with `"mismatch_action": "trap"`, 140 syscalls, applied to the calling thread and inherited by children; no `chdir`, `getppid`, `getpgrp` | `crates/cang/assets/seccomp/registry.json`, `crates/cang/src/runtime/seccomp.rs:692-702` |
| ⇒ a Go binary cannot run under the daemon's policy; the proxy needs its own asset | conclusion |
| Status dir is `/tmp/cang-<uid>/registry`, `0700`, outside the state root; the daemon is `setsid`-detached with stdio on `/dev/null`; a status record is `pid` + `proc_start_time_ticks` + `boot_id` | `crates/cang/src/runtime/registry/mod.rs:129-190,469-490` |
| Guest env from cang (`extra_env`) bypasses the image env allowlist; the registry pair is inserted there from `resolve_for_launch` | `crates/cang/src/runtime/launch/config/guest_env.rs:8-36`, `crates/cang/src/runtime/session/mod.rs:776-800` |
| The image has **no `gh`**, and a check asserts its absence from every image PATH dir | `nix/image/checks.nix:490-501`, `flake.nix:564` |
| The image has `curl` (`:490`), `gitMinimal` (`:502`), `jq` (`:509`) | `nix/image/layers.nix:481-515` |
| The served guide is pinned byte-for-byte to `docs/service-discovery.md` | `crates/cang-repository-tests/tests/repository.rs:3022-3030` |
| The release driver arms the registry smoke whenever the registry surface moves, and the smoke README's arm list is itself pinned | `crates/cang-repository-tests/tests/repository.rs:3110-3147` |
| `gh` 2.106.1 is on this host's PATH, but **is not logged in** (`gh auth status` → "not logged into any GitHub hosts"; `~/.config/gh` holds only a symlinked `config.yml`, no `hosts.yml`) | measured 2026-12-13 |

That last row matters more than it looks: "no GitHub credential" is the *normal
first-run state* on a dev host, so it must be a legible, fail-closed refusal
rather than a mysterious 401 from a queued action later.

## Selected approach

Five parts, each forced by a row above.

1. **Typed verbs over `/v1/gh/*` on the existing daemon.** The guest sends a
   verb name plus constrained fields; the daemon renders argv itself. Rejected
   alternative: relaying the guest's argv.
2. **A memory-only pending table**, like the lease table: an action is
   `pending` until a host approval arrives, expires at `approval_ttl_secs`, and
   does not survive a daemon restart.
3. **Approval over a unix socket in the status dir** (`approvals.sock`, `0600`,
   `SO_PEERCRED` uid check). Unix because it is the one channel the guest has no
   path to: the guest sees only the trees cang grafts (the workspace, `~/.pi`,
   the cargo caches, `/nix`) plus the registry's one TCP port, and the status
   dir under `/tmp` is in none of them.
4. **A sibling worker process** (`cang registry gh-worker`) that owns the widest
   ruleset (it must read `/nix/store` and `~/.config/gh`) and is started by
   `cang registry serve` *before* the daemon confines itself.
5. **A guest client** (phase 3): `cang-gh` installed by guest-init as `gh` in
   `/run/cang/wrappers/bin`, translating a fixed subcommand set into wire calls.
   The wire contract ships first and is usable with `curl`; the shim is a
   convenience over it, never a second contract.

### Why the worker is a separate process, not a child of the daemon

The daemon's own doc comment states the discipline: Landlock and seccomp cover
the calling thread and its future children, and Landlock only ever narrows
(`crates/cang/src/runtime/landlock.rs:852-869`). So:

- `exec`ing `gh` from the daemon is impossible: `/nix/store` is not in its
  ruleset (no `Execute`), and the daemon's 140-syscall seccomp allowlist traps
  what a Go runtime needs.
- Loosening the daemon's ruleset to fix that would make the process that accepts
  guest traffic the one holding the user's GitHub credential and read access to
  the whole store. That is the wrong direction: the daemon's narrowed posture is
  the shipped security property of ticket 04.
- A forked child cannot re-widen a Landlock domain, so "fork then relax" is not
  available either.

Therefore: two processes, two rulesets, one unix socket between them. The worker
is started by the `cang registry serve` CLI process (unconfined at that moment),
detached with `setsid` exactly like the daemon, with its own status record
(`role: "gh-worker"`) so a second `serve` adopts it rather than starting a rival.

### The verb table and the three classes

The table is a `const` in the daemon and is the *only* accepted input. Each row
gives the class, the fields the guest may supply, and the argv template the
daemon renders. Unknown verbs are refused `400 verb_not_proxied`, naming
`/v1/gh/capabilities`.

| class | verbs | default |
|---|---|---|
| `read` | `pr.view`, `pr.list`, `pr.diff`, `pr.checks`, `issue.view`, `issue.list`, `repo.view`, `release.list`, `release.view`, `run.list`, `run.view`, `search.issues`, `api.get` (path allowlisted) | run immediately, never queued |
| `write` | `issue.create`, `issue.comment`, `issue.edit`, `issue.close`, `issue.reopen`, `pr.create`, `pr.comment`, `pr.review`, `pr.merge`, `pr.close`, `pr.reopen`, `release.create` | queued; pre-approvable per verb |
| `destructive` | `api.delete`, `branch.delete`, `release.delete`, `label.delete`, `secret.delete`, `repo.delete`, and `pr.close` **when `delete_branch` is set** - the one verb whose class depends on a field | queued; **never** pre-approvable; the approval must echo the request id |

The three actions named in the request land where they should:

- `gh issue create` → `issue.create` → `write` → **approval required**.
- `gh pr create` → `pr.create` → `write` → **approval required**.
- anything that deletes → `destructive` → **approval required, typed
  confirmation, no policy can waive it**.

`read` answers synchronously with stdout, stderr and the exit code, so an agent
can inspect state without ever touching the gate.

Fields are per-verb and typed (strings, numbers, booleans, `Vec<String>` for
labels). A field that is not in the row is a `400 bad_request`, not "ignored":
silently dropping `--delete-branch` would turn a destructive action into a
write.

### The argv is rendered from the template, never passed through

The daemon builds `Vec<String>` from `(verb, args)` with fixed elements
(`gh`, `pr`, `create`, `--repo`, `--title`, ...) and validated values. It never
splits a guest string on whitespace, never goes through a shell, and never
concatenates. The rendered argv is what the approval prompt shows and what the
digest covers, so what the human approves is byte-identical to what runs.

`GH_HOST` is fixed by configuration (`[registry.gh] host`, default
`github.com`); `--hostname` is never taken from the guest.

### Wire contract (guest → daemon)

Same bearer token as `discover`, same label binding: the token proves
`cang-<slug>`, and an action is readable only by the label that created it.

```http
POST /v1/gh/actions
Authorization: Bearer $CANG_REGISTRY_TOKEN
Content-Type: application/json

{ "verb": "pr.create",
  "repo": "zeroqn/cang",
  "args": { "title": "...", "body": "...", "base": "main", "head": "feat/x" },
  "idempotency_key": "agent-7f3a" }
```

`read` verb → `200`:

```json
{ "verb": "pr.view", "exit_code": 0, "stdout": "...", "stderr": "",
  "truncated": false }
```

Mutating verb → `202`:

```json
{ "id": "gh-7f3a1c9d", "state": "pending", "verb": "pr.create",
  "class": "write", "expires_at_unix_secs": 1770000140,
  "approval": { "host_command": "cang registry approvals",
                "prompt": "approve gh-7f3a1c9d" } }
```

`GET /v1/gh/actions/<id>` → `200` with `state` in
`pending | approved | running | done | failed | denied | expired`, plus
`result` (the same shape as a `read` answer) when it finished, or `error`
as `{"code","message"}`. `GET /v1/gh/capabilities` returns the verb table, the
active policy and two readiness fields:

```json
{ "enabled": true,
  "verbs": [ { "verb": "pr.create", "class": "write",
               "fields": ["title","body","base","head","draft"] } ],
  "policy": { "pre_approve": [], "repos": ["zeroqn/cang"] },
  "worker": "ready",
  "auth": "ok" }
```

`auth` is `no_github_token` when the worker finds no host credential (the state
this host is in today), and `worker` is `unavailable: <reason>` when the socket
does not answer - the two conditions an agent most needs named rather than
guessed at. Both are refusals: a mutating request in either state is `503` and
is **not** queued, so nothing can be approved and then fail silently.

Responses are capped (`1 MiB`), with `"truncated": true`; `MAX_BODY_BYTES`
already caps requests at 64 KiB, which bounds `pr.create` bodies.

### The approval channel

`<status_dir>/approvals.sock`, mode `0600`, line-delimited JSON, one request per
connection - shaped like the HTTP handler (a request, a response, one per
connection) so the pure-router test style carries over unchanged.

```json
{"op":"list"}
{"op":"show","id":"gh-7f3a1c9d"}
{"op":"approve","id":"gh-7f3a1c9d","digest":"sha256:9c1f..."}
{"op":"deny","id":"gh-7f3a1c9d","reason":"wrong base branch"}
{"op":"approve","id":"gh-7f3a1c9d","digest":"sha256:9c1f...","confirm":"gh-7f3a1c9d"}
```

Rules, all of them testable without a VM:

- **Peer uid must equal the daemon's uid**, read from `SO_PEERCRED`. The socket
  is `0600` in a `0700` directory; the uid check is defence in depth, not the
  only control.
- **Digest-bound.** `show` prints `digest`; `approve` must send it back. The
  daemon compares in constant time (`constant_time_eq`, already in
  `runtime/digest.rs`) and refuses a mismatch, so an approval can never be
  applied to a request that changed after it was displayed.
- **Single-use.** A decided request is `approved`/`denied` forever; a second
  decision is `409 already_decided`. The `approved` bit is consumed by exactly
  one dispatch and then `state` is `running`.
- **Expiring.** Past `approval_ttl_secs` the request is `expired` and an
  approval for it is refused. The default is 120 s.
- **Never own-process.** The daemon refuses an approval whose peer pid/start
  time is its own (reusing `process_start_time_ticks`, which the status record
  already uses for exactly this identity problem,
  `crates/cang/src/runtime/registry/mod.rs:259-282`).

Why a unix socket is the answer, and each alternative is not:

| channel | why it fails |
|---|---|
| an HTTP route on `127.0.0.1:47311` | passt's `--map-host-loopback` puts that listener in the guest (measured, ticket 03); the agent could approve itself |
| a file in `/workspace` | the guest can write it; the agent could approve itself |
| the guest console TTY (`cang attach`) | the guest can write it; a prompt there is a *display*, never an acceptor |
| the launching terminal | the daemon is `setsid`-detached with stdio on `/dev/null` (`mod.rs:469-490`), and the terminal belongs to the console pump |
| a desktop notification bus | an extra dependency and authority path for no security gain |

Consequence for the human: approval happens in **another host terminal** -
`cang registry approvals` (add `--watch` to follow). That is also what the
pending response tells the agent to say.

### What the human sees

`cang registry approvals show gh-7f3a1c9d`:

```text
gh-7f3a1c9d   write   requested by cang-cang   14s ago, expires in 106s
repo          zeroqn/cang
argv          gh pr create --repo zeroqn/cang --base main --head feat/x
              --title "registry: typed gh verbs" --body-file -
digest        sha256:9c1f...
body          1 483 bytes
approve with  cang registry approvals approve gh-7f3a1c9d --digest sha256:9c1f...
```

(`--body-file -` is how the daemon passes a multi-kilobyte body without putting
it in argv; the file is written inside the worker's private temp dir and is
unlinked after the run, so the prompt shows the argv plus a body length and a
`show --body` flag for the full text.)

For a `destructive` verb the prompt adds the exact target and demands the typed
id: `cang registry approvals approve gh-7f3a1c9d --digest sha256:... --confirm
gh-7f3a1c9d`.

### Policy: `[registry.gh]`

```toml
[registry.gh]
enabled            = false          # opt-in: this is an authority boundary
binary             = "gh"           # resolved on the worker's PATH; absolute path recommended
host               = "github.com"   # GH_HOST; never taken from the guest
repos              = []             # empty = derive from the launch workspace's origin
pre_approve        = []             # class-write verbs only; a destructive verb here is a config error
approval_ttl_secs  = 120            # 30..900
action_timeout_secs = 60            # 10..600
```

- Default `enabled = false`. The proxy grants the guest the power to change
  GitHub state with the host's credential; it is off until asked for.
- `pre_approve` is *empty by default*, so all three actions in the request are
  gated out of the box. An operator may lighten `write` (e.g.
  `pre_approve = ["issue.create"]`) and still cannot lighten `destructive`:
  `RegistrySettings::new` refuses a destructive name in `pre_approve` with a
  message naming it - the same fail-closed shape as the existing
  non-loopback-bind-without-secret refusal (`mod.rs:90-100`).
- Launch surface: `--gh auto|on|off` alongside `--registry`, defaulting to
  `auto` (hand over `CANG_GH_ADDR` only when the config enables it and a
  registry exists). `--registry off` withholds both. The guest gets
  `CANG_GH_ADDR = <CANG_REGISTRY_ADDR>/v1/gh` next to the existing pair at
  `runtime/session/mod.rs:776-800`; the token is the one already there, so no
  second secret and no second mint.

### The worker's confinement

`apply_gh_worker_rules(binary_dir, config_dir, cache_dir, status_dir)` - a pure
`Vec<(PathBuf, rights)>` function shaped like `render_server_rule_paths`
(`landlock.rs:916-940`), so the rule list is unit-testable:

| path | rights | why |
|---|---|---|
| `/nix/store` | `Execute \| ReadFile \| ReadDir` | the `gh` closure and its loader |
| `<config_dir>` (`~/.config/gh`) | `ReadFile \| ReadDir` | `hosts.yml`, the credential - read-only: the worker never writes it |
| `<cache_dir>` (`<app_dir>/registry/gh-cache`) | read/write | `XDG_CACHE_HOME`; also `TMPDIR` for the body file |
| `/etc` | `ReadFile \| ReadDir` | `/etc/ssl/certs`, `resolv.conf`, `nsswitch.conf`, `hosts` |
| `/proc`, `/dev` | `ReadFile \| ReadDir` | `/dev/urandom`, `/dev/null` |
| `<status_dir>` | read/write **including `MakeSock`** | its own `worker.sock` |

`AccessFs::from_all(ABI::V5)` at `HardRequirement`, same as the daemon: a kernel
without V5 refuses to start the worker rather than running it wide.
`AccessNet::BindTcp` is **not** handled (the worker never listens on TCP;
`ConnectTcp` is unhandled by Landlock in every version, so outbound TLS is
unrestricted - see limits).

The daemon gains one thing: `MakeSock` in the writable set for `status_dir`
(`landlock.rs:879-884`) so it can serve `approvals.sock`, plus a rule for
`<app_dir>/registry` read/write so the ledger survives a reboot. Both are
additive to the existing narrow ruleset and neither is a store or `$HOME` path.

**The seccomp asset is derived, not guessed.** A new
`crates/cang/assets/seccomp/registry-gh.json` in the same
`{"main_thread": {mismatch_action: "trap", ...}}` shape, populated from one
measured run of `gh` under `strace -f -e trace=%all -c` on each verb class. The
registry asset's story is the cautionary precedent: it was written by
enumeration and its first live accept died on a syscall nobody had listed. The
worker keeps `trap` (not `errno`), because a trapped syscall is a loud failure
and a silently failing `gh` is a debugging session. A `[registry.gh] seccomp =
"strict" | "off"` escape hatch mirrors the repo's existing
`--seccomp=off`-style knobs, defaults to `strict`, and prints a warning when
loosened.

### Where the token lives

Unchanged from `gh`'s own behaviour, on purpose:

- The worker execs the host `gh` with `GH_TOKEN` and `GITHUB_TOKEN`
  **removed** from the environment, so `gh` reads `~/.config/gh/hosts.yml`
  itself. The token is therefore never in an argv (`/proc/<pid>/cmdline` is
  world-readable), never in the ledger, never in a response body.
- The worker's environment is a whitelist: `PATH`, `HOME`, `LANG`, `LC_ALL`,
  `TMPDIR`, `XDG_CACHE_HOME`, `GH_CONFIG_DIR`, `GH_HOST`. Everything else is
  dropped, `CANG_*` included.
- `gh auth token` and `gh auth login` are refused by the verb table - the first
  because it would hand the credential to the guest, the second because it is a
  write to the host's config.
- Readiness is probed at worker start (`gh auth status` with a fixed argv, its
  output not forwarded) and reported as `auth: ok | no_github_token` in
  `/v1/gh/capabilities`. On this host today the answer is `no_github_token`, and
  the refusal message says so instead of queueing an action that cannot run.

### Repo inference and the repo allowlist

`gh pr create` infers the repo from the git remote. The worker does **not** run
in the workspace and must not: the guest's `/workspace` is its business.

- The client resolves the repo in the guest (`git remote get-url origin`) and
  sends `repo` explicitly.
- The daemon validates it against `[registry.gh] repos`; an empty list means the
  launch's own origin, which the launch already knows. Anything else is
  `403 repo_not_allowed`, naming the allowlist.
- `api.get` takes a path and is checked against a prefix allowlist
  (`/repos/<allowed repo>/...`, `/search/...`, `/user`), so a read verb cannot
  become a write path or read another tenant's private data.

### Idempotency, expiry and restart

- The client supplies `idempotency_key`; the daemon dedupes
  `(label, verb, repo, digest, key)` for 10 minutes and returns the existing id,
  so a retried `POST` cannot produce two pending requests (or two issues after
  two approvals).
- Pending requests live in memory, like leases, and die with the daemon: an
  `approved`-but-not-yet-dispatched request is re-queued as `pending` after a
  restart, never silently re-run. A human approved a specific moment; the daemon
  is allowed to be conservative and ask again.
- `action_timeout_secs` bounds each exec; the worker kills the child's process
  group on timeout and reports `failed` with `timeout`.

### The ledger

`<app_dir>/registry/gh-audit.jsonl`, one line per event, written by the daemon
only (the worker returns its result over the socket, so there is exactly one
writer): `request`, `decision`, `result`. Each line carries `id`, `verb`,
`class`, `repo`, `argv`, `digest`, `label`, `approver` `{uid, pid,
proc_start_time_ticks}`, `decision`, `exit_code`, `duration_ms`,
`at_unix_secs`. Rolled at 8 MiB with one `.1` generation, so the file cannot
grow unbounded on a long-lived host.

`cang registry approvals log [--json] [--tail N]` prints `tail -f`-friendly. The
ledger records the argv and the body *length*, never the body: a PR body can be
arbitrary user content and is not audit metadata.

### The guest side: no `gh` in the image, a `gh` shim at runtime

The image stays `gh`-free (`nix/image/checks.nix:490-501` stays green), because
shipping the real `gh` would put the binary the credential lives next to inside
the guest, and would invite the setup this design exists to avoid.

Phase 1 and 2 are usable without any shim: the guide's `curl` recipes are the
contract, exactly as `discover` already works. Phase 3 adds ergonomics - a small
Rust binary in the guest-init crate, installed by guest-init at
`/run/cang/wrappers/bin/gh` (root-owned, inside the already-read-only wrapper
tree described in
`docs/design/2026-08-03-cang-explicit-capability-grant-design.md`), which:

- maps `gh pr create …`, `gh issue create …`, `gh pr view …`, `gh api --method
  GET …` and the rest of the table to typed requests, refusing anything outside
  it with `not proxied by cang; see /v1/gh/capabilities on $CANG_GH_ADDR`;
- resolves `repo` from the git remote before sending;
- on `202`, prints the id and the host command to the user, then polls until
  decided or a 300 s deadline, so a blocked agent reports *pending approval
  gh-7f3a1c9d* rather than hanging;
- propagates the worker's exit code and stdout/stderr verbatim on `done`, and
  exits non-zero with the state on `denied`/`expired`;
- has **no code path that can approve**: there is no approval socket in the
  guest to connect to.

## Alternatives considered

| alternative | why not |
|---|---|
| Mount `~/.config/gh` into the guest read-only and run the real `gh` there | the credential becomes readable by any in-guest process - the agent that is supposed to be gated can mint a token and call the API directly; no approval is possible at all |
| `HTTPS_PROXY`/CONNECT proxy with TLS interception | needs a host CA injected into the guest, decrypts everything, and still has to parse requests to tell a `GET` from a `DELETE` - all the hard part of this design plus a TLS MITM |
| Relay the guest's argv (`gh api -X DELETE …` included) | the gate becomes a string filter; `-X`/`--method`/`--input`/`-H` all change the effect of the same words; a `trap`-style deny list is a losing game, so the table must be an allow list of *verbs we render ourselves* |
| Exec `gh` from inside the daemon | impossible under its Landlock/seccomp (above), and wrong even if possible: the guest-facing socket would share a process with the credential |
| A separate `cang gh` daemon on its own port | a second daemon, second status file, second secret, second confinement artifact, for a route family the registry already has the lifecycle for; the port would also be guest-reachable, so it buys nothing |
| Approval on the guest console | the agent can write the console; a prompt there is a display, not an acceptor |
| Blanket pre-approval of `write` | that is exactly the request's requirement inverted; the config knob exists, the default does not use it |
| Run the worker as a different uid / a systemd unit | cang is a single-user CLI; a second identity brings a credential-sharing problem bigger than the one it solves |

## Security properties and honest limits

Properties:

- No GitHub credential crosses into the guest; the guest's only secret is the
  HMAC label token it already had, which proves a label and nothing about GitHub.
- No mutating action runs without a host-side, digest-bound, single-use,
  expiring approval; `destructive` additionally requires the typed id.
- The approval channel is a unix socket under a `0700` host directory, peer-uid
  checked; the guest has no filesystem path to the host, only one TCP port, and
  that port answers `not_found` for the approval API.
- The exec'd argv is byte-identical to the one displayed and digested.
- The worker runs under its own Landlock domain and seccomp allowlist, neither of
  which includes the daemon's port; the daemon runs under neither the store's
  `Execute` nor `$HOME`.
- Every decision and result is in an append-only ledger with the approver's
  uid/pid/start-time.

Limits, stated rather than implied:

- **This gates the GitHub API, not `git push`.** The default network mode gives
  the guest a passt NAT'd interface (`docs/networking.md:3-10`), so an agent can
  push a branch, or `curl` the API with a credential of its own, without passing
  this gate. If push must be gated, that is a credential-and-network question,
  out of scope here.
- **Same-uid host processes can approve.** Anything running as the user on the
  host can open `approvals.sock`. The boundary is host-vs-guest, not
  user-vs-user.
- **Outbound network is not confined.** Landlock has no `connect` allowlist in
  any ABI, so the worker can dial any address the host can. The constraint is the
  rendered argv (`GH_HOST` fixed by config), not the sandbox. A leaked body file
  path or a malicious `gh` on PATH is the attack surface that remains; the
  configured `binary` should be absolute.
- **The body is displayed by length, not inline.** `show --body` prints it on
  demand; a human who approves without reading it approved a length.
- **Seccomp is a derived list, not a proof.** It was measured on the verbs in the
  table at one `gh` version; a `gh` upgrade can add a syscall and the worker will
  die `SIGSYS` loudly rather than misbehave - by design, but it is a
  once-per-upgrade maintenance cost.
- **Read verbs are not approved**, so `pr.diff` on a private repo and
  `issue.list` leak repository content into the guest. That is the point of a
  read, and it is what already happens today by mounting the workspace.

## Failure modes

| condition | what the guest sees |
|---|---|
| `[registry.gh] enabled = false`, or `--gh off` | `CANG_GH_ADDR` absent; no shim; guide says how to enable |
| no host GitHub credential | `503 gh_unavailable` with `auth: no_github_token`, on both read and write, before anything is queued |
| worker not running / socket gone | `503 gh_unavailable` with `worker: unavailable: <reason>`; never a silent fall-back to in-daemon exec |
| unparsed or unknown verb | `400 verb_not_proxied`, naming `/v1/gh/capabilities` |
| field not in the verb's row | `400 bad_request` naming the field |
| repo not in the allowlist | `403 repo_not_allowed` |
| token for another label | `401 label_mismatch` (the existing behaviour) |
| approval never arrives | `expired` after `approval_ttl_secs`; the agent retries or asks |
| approval digest mismatch | `409 digest_mismatch`; nothing runs |
| `gh` exits non-zero | `failed` with the exit code, stdout and stderr verbatim |
| exec exceeds `action_timeout_secs` | `failed`, `timeout`, process group killed |
| ledger not writable | the worker refuses to run an action (`503`), because an unlogged mutation is worse than a blocked one |

## Implementation plan

Phase 1 - the contract and the gate (no worker):

1. `crates/cang/src/runtime/registry/gh/mod.rs` - verb table, rendering,
   classification, digest, idempotency; `gh/pending.rs` - the queue; `gh/approval.rs`
   - the socket server and `SO_PEERCRED`; `gh/ledger.rs`.
2. `server.rs` - `POST /v1/gh/actions`, `GET /v1/gh/actions/<id>`,
   `GET /v1/gh/capabilities`; 405/404 arms; the existing error body shape.
3. `landlock.rs` - `MakeSock` in the registry writable set; the ledger dir rule;
   `apply_gh_worker_rules()` as a pure function.
4. `config/state.rs` - the `[registry.gh]` table and its refusals;
   `cli/mod.rs` - `--gh auto|on|off`, `registry approvals list|show|approve|deny|log`;
   `session/mod.rs` - `CANG_GH_ADDR` insertion.
5. `docs/service-discovery.md` + `crates/cang/assets/registry-guide.md` (kept
   verbatim by the existing pin) and `README.md`.

Phase 2 - the worker:

6. `gh/worker.rs` (`cang registry gh-worker`), its status record `role`, start
   order in `serve()`, stop order in `stop()`, and `assets/seccomp/registry-gh.json`
   derived from a measured run.
7. `nix/pkgs/cang-rust.nix` + the repository test that both package recipes
   install the new seccomp asset beside the other two
   (`crates/cang-repository-tests/tests/repository.rs:3033-3047`).

Phase 3 - the guest shim:

8. `crates/cang-guest-init/src/` - the `cang-gh` binary, its install into
   `/run/cang/wrappers/bin/gh`, and the wrapper-contract test in
   `nix/image/checks.nix`.

Phase 4 - the live gate:

9. `tools/registry-cang-smoke` - new arms (below), its README arm table, and the
   new paths in `scripts/cang-release.sh`'s trigger list, which the repository
   test pins (`repository.rs:3110-3147`).

## Testing

VM-free, in `crates/cang/src/runtime/registry/gh/`:

- Every row of the table has exactly one class, except `pr.close`, whose class
  flips to `destructive` on `delete_branch` (asserted by its own test); a
  destructive verb in `pre_approve` is a config error naming it; a `write` verb
  may be pre-approved.
- Rendering is table-driven: for each verb, the rendered argv equals a literal
  expected vector, and no element of any rendered argv contains the fake token
  planted in the fake `hosts.yml`.
- Digest stability: same request → same digest; one changed byte → different
  digest; `approve` with a stale digest is refused.
- Single use: a second `approve` is `409`; approve-then-deny is refused; an
  approval past its TTL is refused; an expired request cannot be approved.
- Idempotency: the same `idempotency_key` yields one pending request, a
  different key yields two.
- Label binding: a token for `cang-a` cannot read `cang-b`'s action (`401`).
- Field rejection: an unknown field on any verb is `400` naming it, and
  `pr.close` carrying `delete_branch` arrives classified `destructive`.
- `api.get` path allowlist: `/repos/allowed/...` passes,
  `/repos/other/...` and `/user/installations` do not.
- The approval socket: `0600` mode, `SO_PEERCRED` uid compared, a connection
  from the daemon's own pid refused, `list`/`show`/`approve`/`deny` round trip
  over a real `UnixListener`.
- `apply_gh_worker_rules()` returns the expected path/right pairs (a pure list,
  like `render_server_rule_paths`), and the new seccomp asset parses as JSON with
  one `main_thread` lane.
- One fake-`gh` integration test: a recording fake binary on the worker's PATH
  captures argv; approve → exactly one exec with the expected argv; deny → zero
  execs; timeout → the child's group is gone.

Repository invariants (`crates/cang-repository-tests/`):

- The guide and `docs/service-discovery.md` remain byte-identical.
- Both package recipes install `share/cang/seccomp/registry-gh.json`.
- The release driver's registry trigger list names the new module and asset, and
  the smoke README lists the new arms.

Live, in `tools/registry-cang-smoke` (two boots, fake `gh` only - **no arm may
touch real GitHub state**):

- `gh-capabilities-listed` - the guest reads `/v1/gh/capabilities`.
- `gh-read-immediate` - a read verb answers `200` with no approval.
- `gh-write-parked` - `issue.create` is `202`, and the fake `gh` recorded zero
  execs.
- `gh-approve-executes-once` - after a host `approve`, the fake `gh` recorded
  exactly one exec with the approved argv; a second approve is `409`.
- `gh-deny-executes-none` - deny, then zero execs.
- `gh-destructive-needs-confirm` - `branch.delete` without `--confirm` is
  refused, with it succeeds.
- `gh-destructive-not-pre-approvable` - a `cang.toml` with
  `pre_approve = ["branch.delete"]` refuses to start the daemon, naming it.
- `gh-guest-cannot-approve` - `GET /v1/gh/approvals` from the guest is `404`,
  and no approval socket path appears in the guest's filesystem.
- `gh-no-token-refused` - with `hosts.yml` absent, `auth: no_github_token` and a
  `503` on both classes.
- `gh-off-withholds-address` - `--gh off` hands over no `CANG_GH_ADDR`.

## Validation

```sh
nix develop --command cargo fmt --check
nix develop --command cargo clippy --all-targets --all-features -- -D warnings
nix develop --command cargo deny check
nix develop --command cargo test
```

plus `nix build .#cang`, `nix build .#container`, and one run of
`tools/registry-cang-smoke/registry-smoke.sh` with the new arms. Unit and
invariant tests establish the table, the gate, the confinement's shape and the
refusals; only the live arms establish that a guest cannot see the approval
socket and that an approved action executes exactly once.

## Open choices for bob

Three decisions this document takes a position on, so they are visible rather
than buried:

1. **Are `write` verbs gated out of the box?** Taken: yes, `pre_approve` is
   empty by default, so `issue create` and `pr create` need approval exactly as
   the request asks. The config knob lets an operator lighten that later.
2. **Is `pr.merge` `write` or `destructive`?** Taken: `write` (pre-approvable if
   an operator chooses). If merge should be per-request like a delete, it moves
   one row.
3. **Does phase 3 (the `gh` shim) ship at all?** Taken: yes, but last - the wire
   contract and the guide come first, and the shim is a translator over them.
