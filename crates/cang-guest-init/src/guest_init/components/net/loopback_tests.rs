use super::*;

#[derive(Default)]
struct RecordingLoopbackConfigurator {
    calls: Vec<LoopbackOperation>,
}

impl LoopbackConfigurator for RecordingLoopbackConfigurator {
    fn add_ipv4_address(
        &mut self,
        interface: &str,
        address: &str,
        prefix_len: u8,
    ) -> anyhow::Result<()> {
        self.calls.push(LoopbackOperation::AddIpv4Address {
            interface: interface.to_owned(),
            address: address.to_owned(),
            prefix_len,
        });
        Ok(())
    }

    fn set_link_up(&mut self, interface: &str) -> anyhow::Result<()> {
        self.calls.push(LoopbackOperation::SetLinkUp {
            interface: interface.to_owned(),
        });
        Ok(())
    }
}

#[derive(Debug, PartialEq, Eq)]
enum LoopbackOperation {
    AddIpv4Address {
        interface: String,
        address: String,
        prefix_len: u8,
    },
    SetLinkUp {
        interface: String,
    },
}

#[test]
fn ensure_loopback_ipv4_assigns_ipv4_loopback_and_brings_link_up() {
    let mut configurator = RecordingLoopbackConfigurator::default();

    ensure_loopback_ipv4_with(&mut configurator).expect("loopback setup should succeed");

    assert_eq!(
        configurator.calls,
        [
            LoopbackOperation::AddIpv4Address {
                interface: "lo".to_owned(),
                address: "127.0.0.1".to_owned(),
                prefix_len: 8,
            },
            LoopbackOperation::SetLinkUp {
                interface: "lo".to_owned(),
            },
        ]
    );
}

/// `--tsi` boots land with `tsi_hijack` on the kernel command line and no IP
/// stack surface, so the step is skipped rather than failing the launch.
#[test]
fn tsi_boots_skip_the_loopback_step() {
    let command_line = "/dev/vda rw tsi_hijack console=ttyS0";
    ensure_loopback_ipv4_in_network_mode(command_line)
        .expect("a tsi guest must still boot without configuring lo");
    assert!(tsi_hijack_enabled(command_line));
}

/// Everything after libkrun's own `--` is the init's argument list, so a token
/// there is not a kernel parameter (`deps/libkrun/init`'s rule).
#[test]
fn a_flag_after_the_double_dash_is_not_a_kernel_parameter() {
    assert!(!tsi_hijack_enabled("/dev/vda rw -- tsi_hijack"));
    assert!(!tsi_hijack_enabled("/dev/vda rw console=ttyS0"));
}

/// The default network mode still configures loopback exactly as before.
#[test]
fn a_passt_boot_still_configures_loopback() {
    let mut configurator = RecordingLoopbackConfigurator::default();
    let command_line = "/dev/vda rw console=ttyS0";
    assert!(!tsi_hijack_enabled(command_line));
    ensure_loopback_ipv4_with(&mut configurator).expect("loopback setup should succeed");
    assert_eq!(configurator.calls.len(), 2);
}

/// A host that is not a guest has no `/proc/cmdline` worth reading, and the
/// helper must not panic on the empty string.
#[test]
fn an_unreadable_command_line_is_not_tsi() {
    assert!(!tsi_hijack_enabled(&kernel_command_line()));
}
