---
label: wayfinder:grilling
title: What "foo selects which guest" can actually enforce
status: open
blocked_by: ["05-record-and-lease-semantics"]
claimed_by: ""
---

## Question

**Inherit, do not re-decide:** the label travels as a `guest` query parameter,
absent on discover means unfiltered, `"guest": "*"` is reserved and documented as
advisory, and the register/delete keying is `(name, guest, addr, port)`
([05](05-record-and-lease-semantics.md)). This ticket decides *how much of that
can be enforced* and what the host-side `register` half requires.

Bob's identity choice makes the label the guest's hostname (`cang-<slug>`,
[02](02-transport-reality.md) §C), and his scoping story is "foo launches and
selects which guest to register". Two facts bound what that can mean:

- **Every guest on the host sees the same host address** (`169.254.1.2`), so a
  catalogue entry can be *withheld* from a guest but `foo` cannot be made
  unreachable by addressing.
- **The label is not authenticated**: it is the guest's `hostname`, so any
  process in any guest can claim to be any label when it calls `/v1/discover`,
  and two guests from one directory share a label outright.

Choose the story and write down its edge:

1. **Advisory scoping** (least machinery): the catalogue is filtered by the
   `Host`-side label check, documented as "convenience, not a security
   boundary". `bar` sends `?guest=<label>` (or the registry infers it from the
   source address, which is useless - all guests share one), and a determined
   caller gets everything anyway.
2. **Minted token**: the registry mints a per-guest token at launch, handed to
   the guest alongside the address ([06](06-registry-address-in-guest.md));
   `bar` sends it, `foo` validates it before answering. This is the only shape
   in which "foo selected this guest" survives a hostile guest - and it is the
   one that needs work in `foo`, i.e. it belongs in the
   [guide](08-agent-guide.md), not only in the registry.
3. **Global catalogue** (revert the scoping design): every guest sees every
   service; "which guest" is not a thing. Honest, and the least code - but it
   discards a decision bob has already made, so it needs his word.

Also settle the **host-side** half, now narrower than when this ticket was
written: [06](06-registry-address-in-guest.md) made `127.0.0.1` the bind default,
so `/v1/register` is **not** on the LAN and the only off-box writer is the
explicit `[registry] bind = "0.0.0.0"` opt-in. Does that opt-in require a token or
a shared secret from `cang.toml`, or nothing with the exposure named in the docs?
Answer both halves together, because they use the same mechanism.

