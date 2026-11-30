//! The plan a root composition hands the rest of a launch: how big the writable
//! layer is, and which host paths the guest's own init binds into the composed
//! root.

/// The paths libkrun's init binds from the rendezvous share when it composes the
/// root overlay: every path cang's guest init validates, in the order it checks
/// them.
///
/// A path outside this list that a launch serves from the host is still bound -
/// see [`root_bind_targets`] - so this is the stable prefix, not the whole set.
pub const KNOWN_TARGETS: [&str; 5] = [
    "/workspace",
    "/home/dev/.pi",
    "/home/dev/.zvec-grep",
    "/home/dev/.local/share/cortexkit",
    "/home/dev/.cargo",
];

/// The tmpfs upper's cap, in MiB: a quarter of the guest's RAM.
///
/// This is the one rule the composition shares with the others that size a
/// writable layer from the guest's memory, so it lives here rather than beside
/// either caller: the guest's `/` is an overlay whose upper is a tmpfs, and a
/// quarter of the guest's RAM is what the composition contract fixed.
///
/// The result is never zero: a guest memory so small that a quarter of it floors
/// to 1 MiB still gets a positive cap, because a zero-sized tmpfs upper fails
/// the mount inside the guest instead of failing here.
pub fn upper_mib(ram_mib: u32) -> u64 {
    (u64::from(ram_mib) / 4).max(1)
}

/// The paths libkrun's init binds from the rendezvous share when it composes the
/// root overlay: this launch's own graft targets, filtered to the ones cang's
/// guest init validates, and nothing it does not serve.
///
/// `/workspace` is the entry that matters. A `--workspace-disk` launch carries no
/// `/workspace` graft - the tree is the disk, mounted by cang-guest-init - and
/// binding the share's empty `workspace/` over it made the guest see a mounted
/// `/workspace`, so `ensure_ready` skipped the disk mount and the task ran in a
/// directory that is deleted with it. The list is therefore a filter over the
/// launch's mounts rather than a fixed set: one entry per graft, in
/// [`KNOWN_TARGETS`] order first (so the contract's paths keep a stable order),
/// then any other served target in the order the launch declared it.
pub fn root_bind_targets<'a>(mount_targets: &[&'a str]) -> Vec<&'a str> {
    let served = |target: &str| mount_targets.contains(&target);
    let mut targets: Vec<&'a str> = KNOWN_TARGETS
        .iter()
        .copied()
        .filter(|target| served(target))
        .collect();
    for target in mount_targets {
        if !targets.contains(target) {
            targets.push(target);
        }
    }
    targets
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The cap is a quarter of the guest's RAM, and never zero.
    #[test]
    fn the_upper_is_a_quarter_of_the_guests_ram() {
        assert_eq!(upper_mib(4096), 1024);
        assert_eq!(upper_mib(16 * 1024), 4096);
        assert_eq!(upper_mib(1024), 256);
        // A guest this small is not one cang can launch (`--mem` is whole GiB),
        // but the rule still has to produce a mountable cap.
        for ram_mib in [0, 1, 3] {
            assert!(
                upper_mib(ram_mib) > 0,
                "a {ram_mib} MiB guest got a zero-sized upper"
            );
        }
    }

    /// The bind list is a filter over the launch's own mounts, and `/workspace`
    /// is the entry that carries the decision: a share launch keeps it, a
    /// workspace-disk launch drops it.
    #[test]
    fn root_bind_targets_follow_the_launchs_own_mounts() {
        let share_launch = [
            "/workspace",
            "/home/dev/.pi",
            "/home/dev/.cargo",
            "/etc/pki",
        ];
        let targets = root_bind_targets(&share_launch);
        assert!(targets.contains(&"/workspace"), "{targets:?}");
        assert!(targets.contains(&"/home/dev/.cargo"), "{targets:?}");
        assert!(targets.contains(&"/etc/pki"), "{targets:?}");
        assert_eq!(
            targets
                .iter()
                .filter(|target| **target == "/workspace")
                .count(),
            1
        );

        // A workspace-disk launch: the host grafts no /workspace and no host
        // cargo home, so the init must bind neither - the guest mounts its disk,
        // then creates the cargo home inside it.
        let disk_launch = ["/home/dev/.pi", "/home/dev/.local/share/cortexkit"];
        let targets = root_bind_targets(&disk_launch);
        assert!(!targets.contains(&"/workspace"), "{targets:?}");
        assert!(!targets.contains(&"/home/dev/.cargo"), "{targets:?}");
        assert!(targets.contains(&"/home/dev/.pi"), "{targets:?}");
    }

    /// The known targets keep their declared order whatever order the launch
    /// declared its mounts in, and a launch path outside the list follows them,
    /// so two launches serving the same paths produce the same argv.
    #[test]
    fn the_known_targets_are_ordered_before_the_rest() {
        let targets = root_bind_targets(&["/etc/pki", "/workspace", "/home/dev/.cargo"]);
        assert_eq!(targets, vec!["/workspace", "/home/dev/.cargo", "/etc/pki"]);
        assert!(root_bind_targets(&[]).is_empty());
    }
}
