# The path contract, probed on the charting host
2026-12-01. Companion to `01-ownership-vs-directory-probe-2026-12-01.md`; this
one checks two things ticket 03 decides: that the refusal's migration recipe can
be executed by the caller as written, and that a 0755 directory still lets the
CLI `stat` the image (which is what keeps most read-outs out of the namespace).

## Recipe, in the order the refusal prints it

```
mkdir bar
: > work.raw                      # stands in for an existing image
mv work.raw bar/workspace.raw     # 1. while bar is still caller-owned and writable
podman unshare chown -R 1:1 bar   # 2. only now hand it to the mapping
```

Results:

```
after mv:    1000:993    644   bar/workspace.raw
after chown: 165536:165536 755  bar
             165536:165536 644  bar/workspace.raw
caller stat of the image: 0 bytes          <-- still works: dir is 0755
rm -rf proj -> "rm: cannot remove '.../proj/bar/workspace.raw': Permission denied"
               image intact, and present when checked from inside the namespace
rmdir bar   -> "Directory not empty"
```

**The order is load-bearing**: `mv` needs write on `bar`, which after the chown the
caller no longer has. A refusal that printed the chown first would hand the user a
recipe that fails on its own second line.

## What this settles for the contract

- 0755 keeps `stat` of the image working for the caller, so `cang disk resize`'s
  and auto-grow's size read-outs need no namespace trip (ticket 02 still decides
  the mode).
- The migration is complete once the directory and its image carry the mapping's
  ids; nothing else has to be rewritten, and the image is byte-identical (the
  recipe moves it, it does not copy or reformat it).
