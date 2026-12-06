---
label: wayfinder:note
ticket: 02-candidate-flag-set
---

# bpfland's "performance" profile resolves to the same CPU domain as the default in a cang guest

Live, 2026-12-06, one boot, no workload: `cang --root --scx off` with a payload that
starts `scx_bpfland` four ways and reads the domain the scheduler prints at load.
Evidence: `/var/tmp/scxws/scx-probe.log` (kept).

## The question

"Does bpfland have a performance preset profile, and does it solve the PTY freeze?"

bpfland 1.1.4 has no `--profile` flag. Its closest thing is `-m/--primary-domain`
with the values `auto | performance | powersave | all | none | <hex mask>`, where
`performance` means "detect and prioritize the fastest CPUs" and `auto` means
"detect from the active power profile". Report of the guest's own topology, read in
the same boot:

```
nproc=24   cpu_capacity=1024 (uniform)   core_type=(empty)
sibling_lists=26   epp_files=0   /sys/devices/system/cpu/cpufreq exists, no EPP files
```

## The reading

| invocation | resolved |
|---|---|
| default (`auto`) | `primary CPU domain = 0x3ffffff` |
| `--primary-domain performance` | `primary CPU domain = 0x3ffffff` |
| `--primary-domain powersave` | `primary CPU domain = 0x3ffffff` |
| `--primary-domain all` | `primary CPU domain = 0x3ffffff` |

All four are **bit-identical**, and this is exactly what note 01 predicted from
source: with no EPP files and a uniform `cpu_capacity`, the "fastest CPUs" set and
the "slowest CPUs" set are both *everything*, so `epp_to_cpumask(Any)` returns the
full mask (`SCX:rust/scx_utils/src/autopower.rs`, `main.rs:425-441`). The guest also
logs `SMT off` and `NUMA nodes: 1` / `Disabling NUMA optimizations`.

## What that settles

**`--primary-domain performance` cannot affect the PTY path at all in a cang guest,
so it cannot solve a freeze: it changes no scheduling decision.** This is a
stronger negative than an A/B would be - the resolved domain is identical *before
any workload exists*, printed by the scheduler itself, so there is no arm to run
and no boot to spend.

The same reasoning removes the rest of the placement family from the candidate list
(`--primary-domain all` is the same mask as the default, `--preferred-idle-scan`
needs ranked cores that do not exist here, `--disable-smt` is redundant with
`SMT off`, `-f/--cpufreq` has no governor or EPP to drive, `--disable-numa` is a
no-op in a single-node guest). What is left of [02](../tickets/02-candidate-flag-set.md)
is the `nice` lever, which is not a bpfland flag at all.

## Reusable fact for any future cang scheduler work

A scheduler arm on a cang guest must **read back what the scheduler logged**
(`primary CPU domain`, `SMT on|off`, `NUMA nodes: N`) before claiming it varied a
flag: on this guest most placement flags resolve to the same mask, and the
scheduler's own startup line says so in one boot, for the price of nothing.
