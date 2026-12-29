use super::*;
use std::cell::RefCell;
use std::collections::HashMap;
use std::time::Duration;

const MEMINFO_8_GIB: &str = "MemTotal:        8388608 kB\nMemFree:         1048576 kB\n";
const EIGHT_GIB: u64 = 8 * 1024 * 1024 * 1024;
const FOUR_GIB: u64 = 4 * 1024 * 1024 * 1024;
const TWO_GIB: u64 = 2 * 1024 * 1024 * 1024;
const SIXTEEN_GIB: u64 = 16 * 1024 * 1024 * 1024;

#[test]
fn plan_swap_capacity_matches_guest_ram() {
    assert_eq!(plan_swap_capacity(EIGHT_GIB), EIGHT_GIB);
}

#[test]
fn plan_swap_capacity_floors_tiny_guests() {
    assert_eq!(plan_swap_capacity(64 * 1024 * 1024), MIN_SWAP_BYTES);
}

#[test]
fn plan_mem_limit_bounds_the_device_to_a_quarter_of_guest_ram() {
    assert_eq!(plan_mem_limit(EIGHT_GIB), TWO_GIB);
}

#[test]
fn plan_mem_limit_stays_below_the_capacity_it_bounds() {
    for mem_total_bytes in [
        128 * 1024 * 1024,
        1024 * 1024 * 1024,
        4 * 1024 * 1024 * 1024,
        64 * 1024 * 1024 * 1024,
    ] {
        let capacity = plan_swap_capacity(mem_total_bytes);
        let limit = plan_mem_limit(mem_total_bytes);

        assert!(limit < capacity, "{limit} should stay below {capacity}");
    }
}

#[test]
fn parse_mem_total_reads_kibibytes_from_meminfo() {
    assert_eq!(
        parse_mem_total(MEMINFO_8_GIB).unwrap(),
        8 * 1024 * 1024 * 1024
    );
}

#[test]
fn parse_mem_total_rejects_meminfo_without_the_line() {
    let err = parse_mem_total("MemFree: 1024 kB\n").expect_err("MemTotal is required");

    assert!(format!("{err:#}").contains("MemTotal"));
}

#[test]
fn swap_active_matches_the_device_column_only() {
    let swaps = "Filename\t\t\t\tType\t\tSize\t\tUsed\t\tPriority\n\
                 /dev/zram0                              partition\t4194300\t0\t100\n";

    assert!(swap_active(swaps, DEVICE));
    assert!(!swap_active(swaps, "/dev/zram1"));
    assert!(!swap_active(
        "Filename\t\t\t\tType\t\tSize\t\tUsed\t\tPriority\n",
        DEVICE
    ));
}

#[test]
fn activation_sizes_signs_and_activates_the_zram_device() {
    let backend = FakeSwapBackend::new();

    let report = activate_with(&backend).expect("zram activation should succeed");

    assert_eq!(report.state, GuestSwapState::Ready);
    assert_eq!(report.size_bytes, Some(EIGHT_GIB));
    assert_eq!(report.mem_limit_bytes, Some(TWO_GIB));
    assert_eq!(
        backend.operations(),
        [
            "exists:/sys/block/zram0/disksize",
            "read:/proc/swaps",
            "read:/proc/meminfo",
            "list:/sys/block",
            "write:/sys/block/zram0/disksize=8589934592",
            "write:/sys/block/zram0/mem_limit=2147483648",
            "run:mkswap /dev/zram0",
            "run:swapon -p 100 /dev/zram0",
        ]
    );
}

#[test]
fn activation_reports_the_active_device_without_resizing_it() {
    let backend = FakeSwapBackend::with_active_device("4294967296\n", "1048576\n");

    let report = activate_with(&backend).expect("an active device is not an error");

    assert_eq!(report.state, GuestSwapState::Ready);
    assert_eq!(report.size_bytes, Some(FOUR_GIB));
    assert_eq!(report.mem_limit_bytes, Some(1024 * 1024));
    assert_eq!(
        backend.operations(),
        [
            "exists:/sys/block/zram0/disksize",
            "read:/proc/swaps",
            "read:/sys/block/zram0/disksize",
            "read:/sys/block/zram0/mem_limit",
        ]
    );
}

/// The worker must not size the device while the enter path is still running:
/// measured beside it, the CPU-bound sizing slowed that path by its own cost
/// one-for-one. `--after-exec` is a gate, so the very first thing the activation
/// does is wait.
/// The gate is the change's whole mechanism: the worker is spawned during
/// `enter` and must not act until the enter process lets it.
#[test]
fn the_exec_gate_blocks_the_worker_until_the_hold_is_released() {
    let ExecGate {
        worker_end,
        enter_end,
    } = exec_gate_pipe().expect("the gate pipe should be creatable");
    let reader = std::thread::spawn(move || read_to_eof(worker_end));

    std::thread::sleep(Duration::from_millis(200));
    assert!(
        !reader.is_finished(),
        "the worker must stay blocked while the enter process holds the gate"
    );
    drop(enter_end);
    assert!(
        reader.join().is_ok(),
        "closing the hold must let the worker read its EOF and continue"
    );
}

fn read_to_eof(mut file: std::fs::File) -> usize {
    let mut byte = [0u8; 1];
    let mut read_bytes = 0usize;
    while let Ok(read) = file.read(&mut byte) {
        if read == 0 {
            break;
        }
        read_bytes += read;
    }
    read_bytes
}

#[test]
fn activation_waits_for_the_enter_process_to_exec_first() {
    let backend = FakeSwapBackend::new();
    ensure_gated(&backend, || {
        backend.record("gate: wait for the enter process to exec")
    });

    let operations = backend.operations();
    assert_eq!(
        operations.first().map(String::as_str),
        Some("gate: wait for the enter process to exec"),
        "waiting is the first thing the worker does: {operations:?}"
    );
    assert_eq!(backend.status().lines().next(), Some("state=ready"));
}

#[test]
fn ensure_records_a_ready_device_in_the_status_file() {
    let backend = FakeSwapBackend::new();

    ensure_gated(&backend, || {});

    assert_eq!(
        backend.status(),
        format!(
            "state=ready\ndevice={DEVICE}\nsize_bytes={EIGHT_GIB}\nmem_limit_bytes={TWO_GIB}\n\
             priority={SWAP_PRIORITY}\n"
        )
    );
}

#[test]
fn ensure_treats_a_kernel_without_zram_as_unavailable_and_boots_anyway() {
    let backend = FakeSwapBackend::without_zram();

    ensure_gated(&backend, || {});

    assert_eq!(
        backend.status(),
        format!("state=unavailable\ndevice={DEVICE}\npriority={SWAP_PRIORITY}\n")
    );
    assert_eq!(
        backend.operations(),
        [
            "exists:/sys/block/zram0/disksize",
            "status:state=unavailable",
        ]
    );
}

#[test]
fn ensure_records_a_failed_activation_without_failing_the_session() {
    let backend = FakeSwapBackend::failing_on("mkswap");

    ensure_gated(&backend, || {});

    let status = backend.status();
    assert!(status.contains("state=failed\n"), "status was: {status}");
    assert!(status.contains("error="), "status was: {status}");
    assert!(status.contains("mkswap"), "status was: {status}");
}

#[test]
fn plan_swap_capacity_with_overflow_disk_matches_the_physical_budget() {
    for mem_total_bytes in [FOUR_GIB, EIGHT_GIB, SIXTEEN_GIB] {
        assert_eq!(
            plan_swap_capacity_with_disk(mem_total_bytes),
            plan_mem_limit(mem_total_bytes)
        );
    }
}

#[test]
fn swap_disk_discovery_requires_the_exact_serial_on_a_vd_block() {
    let backend = FakeSwapBackend::new();
    backend.add_disk("vda", "cang-swap-old", (8, 0), SIXTEEN_GIB);
    backend.add_disk("vdb", "cang-swap", (8, 16), SIXTEEN_GIB);
    backend.add_disk("vdc", "cang-swap2", (8, 32), SIXTEEN_GIB);

    assert_eq!(
        find_swap_disk(&backend).unwrap(),
        SwapDiskLookup::Unique("vdb".to_owned())
    );
    let ops = backend.operations();
    assert!(ops.contains(&"read:/sys/block/vda/serial".to_owned()));
    assert!(ops.contains(&"read:/sys/block/vdb/serial".to_owned()));
    assert!(ops.contains(&"read:/sys/block/vdc/serial".to_owned()));
}

#[test]
fn a_swap_disk_absent_or_with_another_serial_changes_nothing() {
    for serial in [None, Some("cang-swap-extra"), Some("xcang-swap")] {
        let backend = FakeSwapBackend::new();
        if let Some(serial) = serial {
            backend.add_disk("vdb", serial, (8, 16), SIXTEEN_GIB);
        }

        let report = activate_with(&backend).expect("zram should still activate");

        assert_eq!(report.state, GuestSwapState::Ready);
        assert_eq!(report.size_bytes, Some(EIGHT_GIB));
        assert_eq!(report.mem_limit_bytes, Some(TWO_GIB));
        assert!(report.swap_disk.is_none());
        let status = backend.status();
        assert!(!status.contains("swap_disk"), "status was: {status}");
        assert!(
            !backend
                .operations()
                .iter()
                .any(|op| op.starts_with("run:mkswap /dev/vd")
                    || op.starts_with("run:swapon -p 10 ")),
            "no disk may be touched without the exact serial"
        );
    }
}

#[test]
fn a_unique_swap_disk_is_validated_then_signed_and_activated_at_priority_10() {
    let backend = FakeSwapBackend::with_swap_disk();

    let report = activate_with(&backend).expect("swap should activate");

    assert_eq!(report.state, GuestSwapState::Ready);
    assert_eq!(report.size_bytes, Some(TWO_GIB));
    assert_eq!(report.mem_limit_bytes, Some(TWO_GIB));
    let disk = report.swap_disk.as_ref().expect("swap disk report");
    assert_eq!(disk.state, SwapDiskState::Ready);
    assert_eq!(disk.device.as_deref(), Some("/dev/vdb"));
    assert_eq!(disk.size_bytes, Some(SIXTEEN_GIB));
    assert!(disk.error.is_none());

    let ops = backend.operations();
    let mkswap = ops
        .iter()
        .position(|op| op == "run:mkswap /dev/vdb")
        .expect("the matched disk is signed");
    let swapon = ops
        .iter()
        .position(|op| op == "run:swapon -p 10 /dev/vdb")
        .expect("the matched disk is activated at priority 10");
    assert!(mkswap < swapon, "mkswap must run before swapon: {ops:?}");
    assert_eq!(
        ops.iter()
            .filter(|op| op.starts_with("run:mkswap /dev/vd"))
            .count(),
        1,
        "only the uniquely matched disk is signed: {ops:?}"
    );
    for validation in [
        "read:/sys/block/vdb/serial",
        "read:/sys/block/vdb/dev",
        "read:/sys/block/vdb/ro",
        "read:/sys/block/vdb/size",
        "read:/proc/mounts",
    ] {
        let index = ops
            .iter()
            .position(|op| op == validation)
            .unwrap_or_else(|| panic!("missing validation step {validation}: {ops:?}"));
        assert!(
            index < mkswap,
            "{validation} must complete before mkswap: {ops:?}"
        );
    }
    assert!(
        !ops.iter().any(|op| op.contains("/dev/vda")),
        "the other disk must not be touched: {ops:?}"
    );

    assert!(
        ops.contains(&"write:/sys/block/zram0/disksize=2147483648".to_owned()),
        "zram logical capacity shrinks to its physical budget: {ops:?}"
    );
    assert!(ops.contains(&"write:/sys/block/zram0/mem_limit=2147483648".to_owned()));
    assert!(ops.contains(&"run:swapon -p 100 /dev/zram0".to_owned()));

    backend.record_status(&report.render());
    let status = backend.status();
    assert!(status.contains("state=ready\n"), "{status}");
    assert!(status.contains("size_bytes=2147483648\n"), "{status}");
    assert!(status.contains("swap_disk=/dev/vdb\n"), "{status}");
    assert!(status.contains("swap_disk_state=ready\n"), "{status}");
    assert!(
        status.contains("swap_disk_size_bytes=17179869184\n"),
        "{status}"
    );
    assert!(status.contains("swap_disk_priority=10\n"), "{status}");
}

#[test]
fn multiple_disks_with_the_swap_serial_are_refused_without_touching_any() {
    let backend = FakeSwapBackend::new();
    backend.add_disk("vdb", "cang-swap", (8, 16), SIXTEEN_GIB);
    backend.add_disk("vdc", "cang-swap", (8, 32), SIXTEEN_GIB);

    let report = activate_with(&backend).expect("zram should still activate");

    assert_eq!(report.state, GuestSwapState::Ready);
    assert_eq!(
        report.size_bytes,
        Some(EIGHT_GIB),
        "an unactivated disk leaves the default zram capacity alone"
    );
    let disk = report.swap_disk.as_ref().expect("failure is reported");
    assert_eq!(disk.state, SwapDiskState::Failed);
    assert!(disk.device.is_none());
    let error = disk.error.as_deref().unwrap_or_default();
    assert!(error.contains("multiple"), "error was: {error}");
    assert!(
        !backend.operations().iter().any(|op| {
            op.starts_with("run:mkswap /dev/vd") || op.starts_with("run:swapon -p 10 ")
        }),
        "an ambiguous match must not touch either disk: {:?}",
        backend.operations()
    );
    backend.record_status(&report.render());
    let status = backend.status();
    assert!(status.contains("swap_disk_state=failed\n"), "{status}");
    assert!(status.contains("swap_disk_error="), "{status}");
}

#[test]
fn swap_disk_queue_limits_are_written_before_mkswap_and_swapon() {
    let backend = FakeSwapBackend::with_swap_disk();
    let report = activate_with(&backend).expect("swap activation");

    assert!(report.swap_disk.as_ref().expect("disk report").state == SwapDiskState::Ready);
    let ops = backend.operations();
    let max_pos = ops
        .iter()
        .position(|op| op == "write:/sys/block/vdb/queue/max_sectors_kb=64")
        .expect("max_sectors_kb write recorded");
    let depth_pos = ops
        .iter()
        .position(|op| op == "write:/sys/block/vdb/queue/nr_requests=16")
        .expect("nr_requests write recorded");
    let mkswap_pos = ops
        .iter()
        .position(|op| op == "run:mkswap /dev/vdb")
        .expect("mkswap runs");
    assert!(max_pos < mkswap_pos && depth_pos < mkswap_pos);
    assert!(!ops.iter().any(|op| op.contains("/sys/block/vda/queue/")));
}

#[test]
fn swap_disk_queue_tuning_failure_leaves_disk_unused() {
    let backend = FakeSwapBackend::with_swap_disk();
    *backend.failing.borrow_mut() = Some("/sys/block/vdb/queue/nr_requests".to_owned());

    let report = activate_with(&backend).expect("zram still activates");

    assert_eq!(report.state, GuestSwapState::Ready);
    assert_eq!(report.size_bytes, Some(EIGHT_GIB));
    let disk = report.swap_disk.as_ref().expect("disk report");
    assert_eq!(disk.state, SwapDiskState::Failed);
    let ops = backend.operations();
    assert!(!ops.iter().any(|op| op == "run:mkswap /dev/vdb"));
    assert!(
        !ops.iter()
            .any(|op| op.starts_with("run:swapon -p 10 /dev/vdb"))
    );
}

#[test]
fn a_mismatched_device_node_is_not_signed() {
    let backend = FakeSwapBackend::with_swap_disk();
    backend.set_rdev("vdb", (8, 32));

    let report = activate_with(&backend).expect("zram should still activate");

    assert_eq!(report.size_bytes, Some(EIGHT_GIB));
    let disk = report.swap_disk.as_ref().unwrap();
    assert_eq!(disk.state, SwapDiskState::Failed);
    let error = disk.error.as_deref().unwrap_or_default();
    assert!(error.contains("8:32") && error.contains("8:16"), "{error}");
    assert_no_disk_activation(&backend);
}

#[test]
fn a_mounted_swap_disk_or_partition_is_not_signed() {
    for mounts in [
        "/dev/vdb /mnt ext4 rw 0 0\n",
        "/dev/vdb1 /data btrfs rw 0 0\n",
    ] {
        let backend = FakeSwapBackend::with_swap_disk();
        *backend.mounts.borrow_mut() = mounts.to_owned();

        let report = activate_with(&backend).expect("zram should still activate");

        assert_eq!(report.size_bytes, Some(EIGHT_GIB));
        let disk = report.swap_disk.as_ref().unwrap();
        assert_eq!(disk.state, SwapDiskState::Failed);
        assert!(
            disk.error
                .as_deref()
                .unwrap_or_default()
                .contains("mounted"),
            "mounts={mounts:?} error={:?}",
            disk.error
        );
        assert_no_disk_activation(&backend);
    }
}

#[test]
fn a_zero_sized_or_read_only_swap_disk_is_not_signed() {
    let zero = FakeSwapBackend::new();
    zero.add_disk("vdb", "cang-swap", (8, 16), 0);
    let report = activate_with(&zero).expect("zram should still activate");
    assert_eq!(
        report.swap_disk.as_ref().unwrap().state,
        SwapDiskState::Failed
    );
    assert!(
        report
            .swap_disk
            .as_ref()
            .unwrap()
            .error
            .as_deref()
            .unwrap_or_default()
            .contains("zero capacity")
    );
    assert_no_disk_activation(&zero);

    let ro = FakeSwapBackend::with_swap_disk();
    ro.read_only
        .borrow_mut()
        .insert("vdb".to_owned(), "1".to_owned());
    let report = activate_with(&ro).expect("zram should still activate");
    assert_eq!(
        report.swap_disk.as_ref().unwrap().state,
        SwapDiskState::Failed
    );
    assert!(
        report
            .swap_disk
            .as_ref()
            .unwrap()
            .error
            .as_deref()
            .unwrap_or_default()
            .contains("read-only")
    );
    assert_no_disk_activation(&ro);
}

#[test]
fn a_failed_swap_disk_activation_is_reported_and_zram_keeps_default_capacity() {
    for failing in ["mkswap /dev/vdb", "swapon -p 10 /dev/vdb"] {
        let backend = FakeSwapBackend::with_swap_disk();
        *backend.failing.borrow_mut() = Some(failing.to_owned());

        let report = activate_with(&backend).expect("zram should still activate");

        assert_eq!(report.state, GuestSwapState::Ready);
        assert_eq!(
            report.size_bytes,
            Some(EIGHT_GIB),
            "zram keeps its default capacity when the overflow disk failed"
        );
        assert_eq!(report.mem_limit_bytes, Some(TWO_GIB));
        let disk = report.swap_disk.as_ref().unwrap();
        assert_eq!(disk.state, SwapDiskState::Failed);
        assert!(disk.error.as_deref().unwrap_or_default().contains("failed"));
        let ops = backend.operations();
        assert!(
            ops.iter().any(|op| op == "run:swapon -p 100 /dev/zram0"),
            "zram is still activated: {ops:?}"
        );
        if failing.starts_with("mkswap") {
            assert!(
                !ops.iter().any(|op| op == "run:swapon -p 10 /dev/vdb"),
                "swapon must not follow a failed mkswap: {ops:?}"
            );
        }
        backend.record_status(&report.render());
        let status = backend.status();
        assert!(status.contains("state=ready\n"), "{status}");
        assert!(status.contains("swap_disk_state=failed\n"), "{status}");
        assert!(status.contains("swap_disk_error="), "{status}");
    }
}

#[test]
fn an_already_active_swap_disk_is_not_resigned_and_still_bounds_zram() {
    let backend = FakeSwapBackend::with_swap_disk();
    *backend.swaps.borrow_mut() = "Filename\t\t\t\tType\t\tSize\t\tUsed\t\tPriority\n\
         /dev/vdb                                partition\t16777216\t0\t10\n"
        .to_owned();

    let report = activate_with(&backend).expect("swap should activate");

    assert_eq!(report.size_bytes, Some(TWO_GIB));
    let disk = report.swap_disk.as_ref().unwrap();
    assert_eq!(disk.state, SwapDiskState::Ready);
    assert_eq!(disk.device.as_deref(), Some("/dev/vdb"));
    let ops = backend.operations();
    assert!(!ops.iter().any(|op| op == "run:mkswap /dev/vdb"), "{ops:?}");
    assert!(
        !ops.iter().any(|op| op == "run:swapon -p 10 /dev/vdb"),
        "{ops:?}"
    );
}

fn assert_no_disk_activation(backend: &FakeSwapBackend) {
    let ops = backend.operations();
    assert!(
        !ops.iter()
            .any(|op| op.starts_with("run:mkswap /dev/vd") || op.starts_with("run:swapon -p 10 ")),
        "a failed validation must never sign or activate a disk: {ops:?}"
    );
}

struct FakeSwapBackend {
    operations: RefCell<Vec<String>>,
    status: RefCell<Option<String>>,
    zram_present: bool,
    swaps: RefCell<String>,
    meminfo: RefCell<String>,
    device_size: RefCell<Option<String>>,
    mem_limit: RefCell<Option<String>>,
    failing: RefCell<Option<String>>,
    vd_blocks: RefCell<Vec<String>>,
    serials: RefCell<HashMap<String, String>>,
    sysfs_devs: RefCell<HashMap<String, (u64, u64)>>,
    rdevs: RefCell<HashMap<String, (u64, u64)>>,
    sectors: RefCell<HashMap<String, u64>>,
    read_only: RefCell<HashMap<String, String>>,
    mounts: RefCell<String>,
}

impl FakeSwapBackend {
    fn new() -> Self {
        Self {
            operations: RefCell::new(Vec::new()),
            status: RefCell::new(None),
            zram_present: true,
            swaps: RefCell::new("Filename\t\t\t\tType\t\tSize\t\tUsed\t\tPriority\n".to_owned()),
            meminfo: RefCell::new(MEMINFO_8_GIB.to_owned()),
            device_size: RefCell::new(None),
            mem_limit: RefCell::new(None),
            failing: RefCell::new(None),
            vd_blocks: RefCell::new(Vec::new()),
            serials: RefCell::new(HashMap::new()),
            sysfs_devs: RefCell::new(HashMap::new()),
            rdevs: RefCell::new(HashMap::new()),
            sectors: RefCell::new(HashMap::new()),
            read_only: RefCell::new(HashMap::new()),
            mounts: RefCell::new(String::new()),
        }
    }

    fn without_zram() -> Self {
        Self {
            zram_present: false,
            ..Self::new()
        }
    }

    fn with_swap_disk() -> Self {
        let backend = Self::new();
        backend.add_disk("vda", "cang-root", (8, 0), SIXTEEN_GIB);
        backend.add_disk("vdb", "cang-swap", (8, 16), SIXTEEN_GIB);
        backend
    }

    fn add_disk(&self, name: &str, serial: &str, number: (u64, u64), size_bytes: u64) {
        self.vd_blocks.borrow_mut().push(name.to_owned());
        self.serials
            .borrow_mut()
            .insert(name.to_owned(), serial.to_owned());
        self.sysfs_devs.borrow_mut().insert(name.to_owned(), number);
        self.rdevs.borrow_mut().insert(name.to_owned(), number);
        self.sectors
            .borrow_mut()
            .insert(name.to_owned(), size_bytes / 512);
    }

    fn set_rdev(&self, name: &str, number: (u64, u64)) {
        self.rdevs.borrow_mut().insert(name.to_owned(), number);
    }

    fn with_active_device(size: &str, mem_limit: &str) -> Self {
        let backend = Self::new();
        *backend.swaps.borrow_mut() = format!(
            "Filename\t\t\t\tType\t\tSize\t\tUsed\t\tPriority\n\
             {DEVICE}                              partition\t4194300\t0\t100\n"
        );
        *backend.device_size.borrow_mut() = Some(size.to_owned());
        *backend.mem_limit.borrow_mut() = Some(mem_limit.to_owned());
        backend
    }

    fn failing_on(program: &str) -> Self {
        let backend = Self::new();
        *backend.failing.borrow_mut() = Some(program.to_owned());
        backend
    }

    fn record(&self, operation: impl Into<String>) {
        self.operations.borrow_mut().push(operation.into());
    }

    fn operations(&self) -> Vec<String> {
        self.operations.borrow().clone()
    }

    fn status(&self) -> String {
        self.status.borrow().clone().unwrap_or_default()
    }
}

impl SwapBackend for FakeSwapBackend {
    fn path_exists(&self, path: &Path) -> bool {
        self.record(format!("exists:{}", path.display()));
        self.zram_present
    }

    fn read(&self, path: &Path) -> Result<String> {
        self.record(format!("read:{}", path.display()));
        let Some(path_str) = path.to_str() else {
            return Err(anyhow!("non-utf8 path"));
        };
        if path_str == PROC_MOUNTS_PATH {
            return Ok(self.mounts.borrow().clone());
        }
        if let Some(rest) = path_str.strip_prefix("/sys/block/")
            && let Some((name, attr)) = rest.split_once('/')
        {
            match attr {
                "serial" => {
                    return self
                        .serials
                        .borrow()
                        .get(name)
                        .cloned()
                        .ok_or_else(|| anyhow!("{name} has no serial"));
                }
                "dev" => {
                    let (major, minor) = self
                        .sysfs_devs
                        .borrow()
                        .get(name)
                        .copied()
                        .ok_or_else(|| anyhow!("{name} has no dev"))?;
                    return Ok(format!("{major}:{minor}\n"));
                }
                "ro" => {
                    return Ok(self
                        .read_only
                        .borrow()
                        .get(name)
                        .cloned()
                        .unwrap_or_else(|| "0\n".to_owned()));
                }
                "size" if self.sectors.borrow().contains_key(name) => {
                    let sectors = self.sectors.borrow()[name];
                    return Ok(format!("{sectors}\n"));
                }
                _ => {}
            }
        }
        match path_str {
            SWAPS_PATH => Ok(self.swaps.borrow().clone()),
            MEMINFO_PATH => Ok(self.meminfo.borrow().clone()),
            DEVICE_SIZE_PATH => self
                .device_size
                .borrow()
                .clone()
                .ok_or_else(|| anyhow!("zram device has no size")),
            MEM_LIMIT_PATH => self
                .mem_limit
                .borrow()
                .clone()
                .ok_or_else(|| anyhow!("zram device has no memory limit")),
            other => Err(anyhow!("unexpected read of {other:?}")),
        }
    }

    fn write(&self, path: &Path, value: &str) -> Result<()> {
        self.record(format!("write:{}={}", path.display(), value.trim()));
        let path_str = path.to_str().unwrap_or_default();
        if self.failing.borrow().as_deref() == Some("write")
            || self.failing.borrow().as_deref() == Some(path_str)
        {
            return Err(anyhow!("failed to write {path_str}"));
        }
        match path.to_str() {
            Some(DEVICE_SIZE_PATH) => {
                *self.device_size.borrow_mut() = Some(value.trim().to_owned())
            }
            Some(MEM_LIMIT_PATH) => *self.mem_limit.borrow_mut() = Some(value.trim().to_owned()),
            Some(p)
                if p.ends_with("/queue/max_sectors_kb") || p.ends_with("/queue/nr_requests") => {}
            other => return Err(anyhow!("unexpected write to {other:?}")),
        }
        Ok(())
    }

    fn run(&self, program: &str, args: &[&str]) -> Result<()> {
        let command_line = format!("{program} {}", args.join(" "));
        self.record(format!("run:{command_line}"));
        if let Some(failing) = self.failing.borrow().as_deref()
            && (failing == program || failing == command_line)
        {
            return Err(anyhow!("{command_line} exited with status 1"));
        }
        Ok(())
    }

    fn record_status(&self, contents: &str) {
        self.record(format!(
            "status:{}",
            contents.lines().next().unwrap_or_default()
        ));
        *self.status.borrow_mut() = Some(contents.to_owned());
    }

    fn vd_block_names(&self) -> Result<Vec<String>> {
        self.record("list:/sys/block");
        Ok(self.vd_blocks.borrow().clone())
    }

    fn block_device_rdev(&self, path: &Path) -> Option<(u64, u64)> {
        let name = path.to_str()?.strip_prefix("/dev/")?;
        self.rdevs.borrow().get(name).copied()
    }
}
