# NixOS integration for cang's workspace reverse share.
#
# NixOS 26.11 made `programs.fuse` opt-in. That module installs the setuid
# `/run/wrappers/bin/fusermount3` helper the reverse share mounts through. A
# package dependency cannot provide that setuid wrapper, so a downstream NixOS
# host imports this module alongside the cang package.
{ lib, ... }:
{
  programs.fuse.enable = true;
}
