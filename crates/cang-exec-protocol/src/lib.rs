use anyhow::{Context, Result, anyhow, bail};
use std::io::{Read, Write};

pub const PROTOCOL_VERSION: u16 = 3;
pub const DEFAULT_EXEC_PORT: u32 = 50_428;

const MAX_PAYLOAD_LEN: usize = 1024 * 1024;
const MAX_ARGC: usize = 4096;
const MAX_ARG_LEN: usize = 256 * 1024;

const TAG_HELLO: u8 = 1;
const TAG_READY: u8 = 2;
const TAG_START: u8 = 3;
const TAG_STDIN: u8 = 4;
const TAG_STDIN_EOF: u8 = 5;
const TAG_SIGNAL: u8 = 6;
const TAG_STDOUT: u8 = 7;
const TAG_STDERR: u8 = 8;
const TAG_EXIT: u8 = 9;
const TAG_ERROR: u8 = 10;
const TAG_RECLAIM_MEMORY: u8 = 11;
const TAG_RECLAIMED_MEMORY: u8 = 12;
const TAG_HEALTH_QUERY: u8 = 13;
const TAG_HEALTH_REPORT: u8 = 14;
#[cfg(feature = "balloon-diagnostic")]
const TAG_REUSE_PROBE: u8 = 15;
#[cfg(feature = "balloon-diagnostic")]
const TAG_REUSE_PROBE_REPORT: u8 = 16;
#[cfg(feature = "balloon-diagnostic")]
pub const MAX_REUSE_PROBE_PFNS: usize = 65_536;

const MAX_BOOT_ID_LEN: usize = 64;

/// Guest health evidence answering one [`Frame::HealthQuery`].
///
/// The fields are the read-only facts the host validates against its own
/// monotonic clock, launch identity and boot id. No path, command, target or
/// authorization travels in this report.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GuestHealthReport {
    pub launch_id: u64,
    pub request_id: u64,
    pub boot_id: String,
    pub mem_total_bytes: u64,
    pub mem_available_bytes: u64,
    pub anon_pages_bytes: u64,
    pub cache_bytes: u64,
    pub psi_full_avg10_centipercent: u32,
    pub zram_active: bool,
    pub zram_mem_used_total: u64,
    pub zram_mem_limit: u64,
    pub zram_swap_used_kib: u64,
    pub zram_swap_total_kib: u64,
    pub zram_failed_reads: u64,
    pub zram_failed_writes: u64,
    pub responder_present: bool,
    pub responder_pid: u32,
    pub responder_start_time: u64,
    pub responder_actions: u64,
    pub oom_kill_count: u64,
    pub balloon_counters_valid: bool,
    pub nr_balloon_pages: u64,
    pub inflate_pages: u64,
    pub deflate_pages: u64,
    pub migration_pages: u64,
    pub workload_progress: u64,
}

/// Test-only direct-reuse probe report. It carries counts and integrity
/// results only; no page frame list is returned to the host.
#[cfg(feature = "balloon-diagnostic")]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GuestReuseProbeReport {
    pub launch_id: u64,
    pub request_id: u64,
    pub device_generation: u64,
    pub boot_id: String,
    pub allocation_bytes: u64,
    pub page_count: u64,
    pub matched_returned_pages: u64,
    pub stable_present_matched: bool,
    pub access_missing: bool,
    pub safe_headroom_present: bool,
    pub safety_breach: bool,
    pub data_mismatch: bool,
    pub write_readback_matched: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WaypipeAction {
    Disabled,
    Reuse,
    Replace,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Frame {
    Hello {
        version: u16,
    },
    Ready,
    Start {
        argv: Vec<String>,
        waypipe: WaypipeAction,
    },
    Stdin(Vec<u8>),
    StdinEof,
    Signal {
        signal: i32,
    },
    Stdout(Vec<u8>),
    Stderr(Vec<u8>),
    Exit {
        code: i32,
    },
    Error(String),
    /// Ask the guest to release its reclaimable caches to the host kernel.
    ///
    /// The guest answers with [`Frame::ReclaimedMemory`], or with
    /// [`Frame::Error`] when it could not free anything.
    ReclaimMemory,
    ReclaimedMemory {
        /// Guest `MemFree` growth, in KiB, that the release produced.
        freed_kib: u64,
    },
    /// Ask for one fresh guest health sample bound to this launch and request.
    HealthQuery {
        launch_id: u64,
        request_id: u64,
    },
    /// Read-only guest health sample answering a [`Frame::HealthQuery`].
    HealthReport(GuestHealthReport),
    /// Test-only direct-reuse probe request carrying the final return frame
    /// set from one device clear. Production builds never construct it.
    #[cfg(feature = "balloon-diagnostic")]
    ReuseProbe {
        launch_id: u64,
        request_id: u64,
        device_generation: u64,
        expected_pfns: Vec<u32>,
    },
    /// Test-only direct-reuse probe result: counts and integrity facts only.
    #[cfg(feature = "balloon-diagnostic")]
    ReuseProbeReport(GuestReuseProbeReport),
}

impl Frame {
    fn tag(&self) -> u8 {
        match self {
            Self::Hello { .. } => TAG_HELLO,
            Self::Ready => TAG_READY,
            Self::Start { .. } => TAG_START,
            Self::Stdin(_) => TAG_STDIN,
            Self::StdinEof => TAG_STDIN_EOF,
            Self::Signal { .. } => TAG_SIGNAL,
            Self::Stdout(_) => TAG_STDOUT,
            Self::Stderr(_) => TAG_STDERR,
            Self::Exit { .. } => TAG_EXIT,
            Self::Error(_) => TAG_ERROR,
            Self::ReclaimMemory => TAG_RECLAIM_MEMORY,
            Self::ReclaimedMemory { .. } => TAG_RECLAIMED_MEMORY,
            Self::HealthQuery { .. } => TAG_HEALTH_QUERY,
            Self::HealthReport(_) => TAG_HEALTH_REPORT,
            #[cfg(feature = "balloon-diagnostic")]
            Self::ReuseProbe { .. } => TAG_REUSE_PROBE,
            #[cfg(feature = "balloon-diagnostic")]
            Self::ReuseProbeReport(_) => TAG_REUSE_PROBE_REPORT,
        }
    }

    fn payload(&self) -> Result<Vec<u8>> {
        match self {
            Self::Hello { version } => Ok(version.to_be_bytes().to_vec()),
            Self::Ready | Self::StdinEof => Ok(Vec::new()),
            Self::Start { argv, waypipe } => encode_start(argv, *waypipe),
            Self::Stdin(data) | Self::Stdout(data) | Self::Stderr(data) => Ok(data.clone()),
            Self::Signal { signal } | Self::Exit { code: signal } => {
                Ok(signal.to_be_bytes().to_vec())
            }
            Self::Error(message) => Ok(message.as_bytes().to_vec()),
            Self::ReclaimMemory => Ok(Vec::new()),
            Self::ReclaimedMemory { freed_kib } => Ok(freed_kib.to_be_bytes().to_vec()),
            Self::HealthQuery {
                launch_id,
                request_id,
            } => {
                let mut payload = Vec::with_capacity(16);
                payload.extend(launch_id.to_be_bytes());
                payload.extend(request_id.to_be_bytes());
                Ok(payload)
            }
            Self::HealthReport(report) => encode_health_report(report),
            #[cfg(feature = "balloon-diagnostic")]
            Self::ReuseProbe {
                launch_id,
                request_id,
                device_generation,
                expected_pfns,
            } => {
                if expected_pfns.len() > MAX_REUSE_PROBE_PFNS {
                    bail!("cang exec reuse probe has too many expected frames");
                }
                let mut payload = Vec::with_capacity(28 + expected_pfns.len() * 4);
                payload.extend(launch_id.to_be_bytes());
                payload.extend(request_id.to_be_bytes());
                payload.extend(device_generation.to_be_bytes());
                payload.extend((expected_pfns.len() as u32).to_be_bytes());
                for pfn in expected_pfns {
                    payload.extend(pfn.to_be_bytes());
                }
                Ok(payload)
            }
            #[cfg(feature = "balloon-diagnostic")]
            Self::ReuseProbeReport(report) => encode_reuse_probe_report(report),
        }
    }
}

pub fn write_frame(writer: &mut impl Write, frame: &Frame) -> Result<()> {
    let payload = frame.payload()?;
    if payload.len() > MAX_PAYLOAD_LEN {
        bail!("cang exec protocol payload is too large");
    }
    writer
        .write_all(&[frame.tag()])
        .context("failed to write cang exec protocol frame tag")?;
    writer
        .write_all(&(payload.len() as u32).to_be_bytes())
        .context("failed to write cang exec protocol frame length")?;
    writer
        .write_all(&payload)
        .context("failed to write cang exec protocol frame payload")?;
    writer
        .flush()
        .context("failed to flush cang exec protocol frame")
}

pub fn read_frame(reader: &mut impl Read) -> Result<Option<Frame>> {
    let mut header = [0u8; 5];
    match read_exact_or_eof(reader, &mut header)
        .context("failed to read cang exec protocol frame header")?
    {
        ReadExactOutcome::Complete => {}
        ReadExactOutcome::CleanEof => return Ok(None),
    }
    let payload_len = u32::from_be_bytes([header[1], header[2], header[3], header[4]]) as usize;
    if payload_len > MAX_PAYLOAD_LEN {
        bail!("cang exec protocol frame payload exceeds maximum length");
    }
    let mut payload = vec![0; payload_len];
    reader
        .read_exact(&mut payload)
        .context("failed to read cang exec protocol frame payload")?;
    decode_frame(header[0], payload).map(Some)
}

fn decode_frame(tag: u8, payload: Vec<u8>) -> Result<Frame> {
    match tag {
        TAG_HELLO => Ok(Frame::Hello {
            version: decode_u16(&payload, "hello")?,
        }),
        TAG_READY => {
            require_empty(&payload, "ready")?;
            Ok(Frame::Ready)
        }
        TAG_START => {
            let (argv, waypipe) = decode_start(&payload)?;
            Ok(Frame::Start { argv, waypipe })
        }
        TAG_STDIN => Ok(Frame::Stdin(payload)),
        TAG_STDIN_EOF => {
            require_empty(&payload, "stdin EOF")?;
            Ok(Frame::StdinEof)
        }
        TAG_SIGNAL => Ok(Frame::Signal {
            signal: decode_i32(&payload, "signal")?,
        }),
        TAG_STDOUT => Ok(Frame::Stdout(payload)),
        TAG_STDERR => Ok(Frame::Stderr(payload)),
        TAG_EXIT => Ok(Frame::Exit {
            code: decode_i32(&payload, "exit")?,
        }),
        TAG_ERROR => Ok(Frame::Error(
            String::from_utf8(payload).map_err(|_| anyhow!("error payload is not utf-8"))?,
        )),
        TAG_RECLAIM_MEMORY => {
            require_empty(&payload, "reclaim memory")?;
            Ok(Frame::ReclaimMemory)
        }
        TAG_RECLAIMED_MEMORY => Ok(Frame::ReclaimedMemory {
            freed_kib: decode_u64(&payload, "reclaimed memory")?,
        }),
        TAG_HEALTH_QUERY => {
            let mut offset = 0;
            let launch_id = read_u64_at(&payload, &mut offset, "health query launch id")?;
            let request_id = read_u64_at(&payload, &mut offset, "health query request id")?;
            if offset != payload.len() {
                bail!("cang exec health query has trailing bytes");
            }
            Ok(Frame::HealthQuery {
                launch_id,
                request_id,
            })
        }
        TAG_HEALTH_REPORT => Ok(Frame::HealthReport(decode_health_report(&payload)?)),
        #[cfg(feature = "balloon-diagnostic")]
        TAG_REUSE_PROBE => {
            let mut offset = 0;
            let launch_id = read_u64_at(&payload, &mut offset, "reuse probe launch id")?;
            let request_id = read_u64_at(&payload, &mut offset, "reuse probe request id")?;
            let device_generation =
                read_u64_at(&payload, &mut offset, "reuse probe device generation")?;
            let count = read_u32(&payload, &mut offset, "reuse probe frame count")? as usize;
            if count > MAX_REUSE_PROBE_PFNS {
                bail!("cang exec reuse probe has too many expected frames");
            }
            let remaining = payload.len().saturating_sub(offset);
            if remaining != count.saturating_mul(4) {
                bail!(
                    "cang exec reuse probe expected frame list is truncated or has trailing bytes"
                );
            }
            let mut expected_pfns = Vec::with_capacity(count);
            for _ in 0..count {
                expected_pfns.push(read_u32(
                    &payload,
                    &mut offset,
                    "reuse probe expected frame",
                )?);
            }
            Ok(Frame::ReuseProbe {
                launch_id,
                request_id,
                device_generation,
                expected_pfns,
            })
        }
        #[cfg(feature = "balloon-diagnostic")]
        TAG_REUSE_PROBE_REPORT => Ok(Frame::ReuseProbeReport(decode_reuse_probe_report(
            &payload,
        )?)),
        _ => bail!("unknown cang exec protocol frame tag {tag}"),
    }
}

fn encode_start(argv: &[String], waypipe: WaypipeAction) -> Result<Vec<u8>> {
    let mut payload = vec![match waypipe {
        WaypipeAction::Disabled => 0,
        WaypipeAction::Reuse => 1,
        WaypipeAction::Replace => 2,
    }];
    payload.extend(encode_argv(argv)?);
    Ok(payload)
}

fn decode_start(payload: &[u8]) -> Result<(Vec<String>, WaypipeAction)> {
    let (&action, argv) = payload
        .split_first()
        .ok_or_else(|| anyhow!("cang exec start payload is empty"))?;
    let waypipe = match action {
        0 => WaypipeAction::Disabled,
        1 => WaypipeAction::Reuse,
        2 => WaypipeAction::Replace,
        _ => bail!("cang exec start Waypipe action is invalid"),
    };
    Ok((decode_argv(argv)?, waypipe))
}

fn encode_health_report(report: &GuestHealthReport) -> Result<Vec<u8>> {
    validate_boot_id(&report.boot_id)?;
    let mut payload = Vec::with_capacity(173 + report.boot_id.len());
    payload.extend(report.launch_id.to_be_bytes());
    payload.extend(report.request_id.to_be_bytes());
    payload.push(report.boot_id.len() as u8);
    payload.extend_from_slice(report.boot_id.as_bytes());
    payload.extend(report.mem_total_bytes.to_be_bytes());
    payload.extend(report.mem_available_bytes.to_be_bytes());
    payload.extend(report.anon_pages_bytes.to_be_bytes());
    payload.extend(report.cache_bytes.to_be_bytes());
    payload.extend(report.psi_full_avg10_centipercent.to_be_bytes());
    payload.push(u8::from(report.zram_active));
    payload.extend(report.zram_mem_used_total.to_be_bytes());
    payload.extend(report.zram_mem_limit.to_be_bytes());
    payload.extend(report.zram_swap_used_kib.to_be_bytes());
    payload.extend(report.zram_swap_total_kib.to_be_bytes());
    payload.extend(report.zram_failed_reads.to_be_bytes());
    payload.extend(report.zram_failed_writes.to_be_bytes());
    payload.push(u8::from(report.responder_present));
    payload.extend(report.responder_pid.to_be_bytes());
    payload.extend(report.responder_start_time.to_be_bytes());
    payload.extend(report.responder_actions.to_be_bytes());
    payload.extend(report.oom_kill_count.to_be_bytes());
    payload.push(u8::from(report.balloon_counters_valid));
    payload.extend(report.nr_balloon_pages.to_be_bytes());
    payload.extend(report.inflate_pages.to_be_bytes());
    payload.extend(report.deflate_pages.to_be_bytes());
    payload.extend(report.migration_pages.to_be_bytes());
    payload.extend(report.workload_progress.to_be_bytes());
    Ok(payload)
}

fn decode_health_report(payload: &[u8]) -> Result<GuestHealthReport> {
    let mut offset = 0;
    let launch_id = read_u64_at(payload, &mut offset, "health report launch id")?;
    let request_id = read_u64_at(payload, &mut offset, "health report request id")?;
    let boot_len = read_u8(payload, &mut offset, "health report boot id length")? as usize;
    if boot_len == 0 || boot_len > MAX_BOOT_ID_LEN {
        bail!("cang exec health report boot id length {boot_len} is invalid");
    }
    let boot_end = offset
        .checked_add(boot_len)
        .filter(|end| *end <= payload.len())
        .ok_or_else(|| anyhow!("cang exec health report boot id is truncated"))?;
    let boot_id = std::str::from_utf8(&payload[offset..boot_end])
        .map_err(|_| anyhow!("cang exec health report boot id is not utf-8"))?;
    validate_boot_id(boot_id)?;
    let boot_id = boot_id.to_owned();
    offset = boot_end;
    let mem_total_bytes = read_u64_at(payload, &mut offset, "health report mem total")?;
    let mem_available_bytes = read_u64_at(payload, &mut offset, "health report mem available")?;
    let anon_pages_bytes = read_u64_at(payload, &mut offset, "health report anon pages")?;
    let cache_bytes = read_u64_at(payload, &mut offset, "health report cache")?;
    let psi_full_avg10_centipercent =
        read_u32(payload, &mut offset, "health report psi full avg10")?;
    let zram_active = read_bool(payload, &mut offset, "health report zram active")?;
    let zram_mem_used_total =
        read_u64_at(payload, &mut offset, "health report zram mem used total")?;
    let zram_mem_limit = read_u64_at(payload, &mut offset, "health report zram mem limit")?;
    let zram_swap_used_kib = read_u64_at(payload, &mut offset, "health report zram swap used")?;
    let zram_swap_total_kib = read_u64_at(payload, &mut offset, "health report zram swap total")?;
    let zram_failed_reads = read_u64_at(payload, &mut offset, "health report zram failed reads")?;
    let zram_failed_writes = read_u64_at(payload, &mut offset, "health report zram failed writes")?;
    let responder_present = read_bool(payload, &mut offset, "health report responder present")?;
    let responder_pid = read_u32(payload, &mut offset, "health report responder pid")?;
    let responder_start_time =
        read_u64_at(payload, &mut offset, "health report responder start time")?;
    let responder_actions = read_u64_at(payload, &mut offset, "health report responder actions")?;
    let oom_kill_count = read_u64_at(payload, &mut offset, "health report oom kill count")?;
    let balloon_counters_valid =
        read_bool(payload, &mut offset, "health report balloon counters valid")?;
    let nr_balloon_pages = read_u64_at(payload, &mut offset, "health report balloon pages")?;
    let inflate_pages = read_u64_at(payload, &mut offset, "health report inflate pages")?;
    let deflate_pages = read_u64_at(payload, &mut offset, "health report deflate pages")?;
    let migration_pages = read_u64_at(payload, &mut offset, "health report migration pages")?;
    let workload_progress = read_u64_at(payload, &mut offset, "health report workload progress")?;
    if offset != payload.len() {
        bail!("cang exec health report has trailing bytes");
    }
    Ok(GuestHealthReport {
        launch_id,
        request_id,
        boot_id,
        mem_total_bytes,
        mem_available_bytes,
        anon_pages_bytes,
        cache_bytes,
        psi_full_avg10_centipercent,
        zram_active,
        zram_mem_used_total,
        zram_mem_limit,
        zram_swap_used_kib,
        zram_swap_total_kib,
        zram_failed_reads,
        zram_failed_writes,
        responder_present,
        responder_pid,
        responder_start_time,
        responder_actions,
        oom_kill_count,
        balloon_counters_valid,
        nr_balloon_pages,
        inflate_pages,
        deflate_pages,
        migration_pages,
        workload_progress,
    })
}

#[cfg(feature = "balloon-diagnostic")]
fn encode_reuse_probe_report(report: &GuestReuseProbeReport) -> Result<Vec<u8>> {
    validate_boot_id(&report.boot_id)?;
    let mut payload = Vec::with_capacity(100 + report.boot_id.len());
    payload.extend(report.launch_id.to_be_bytes());
    payload.extend(report.request_id.to_be_bytes());
    payload.extend(report.device_generation.to_be_bytes());
    payload.push(report.boot_id.len() as u8);
    payload.extend_from_slice(report.boot_id.as_bytes());
    payload.extend(report.allocation_bytes.to_be_bytes());
    payload.extend(report.page_count.to_be_bytes());
    payload.extend(report.matched_returned_pages.to_be_bytes());
    payload.push(u8::from(report.stable_present_matched));
    payload.push(u8::from(report.access_missing));
    payload.push(u8::from(report.safe_headroom_present));
    payload.push(u8::from(report.safety_breach));
    payload.push(u8::from(report.data_mismatch));
    payload.push(u8::from(report.write_readback_matched));
    Ok(payload)
}

#[cfg(feature = "balloon-diagnostic")]
fn decode_reuse_probe_report(payload: &[u8]) -> Result<GuestReuseProbeReport> {
    let mut offset = 0;
    let launch_id = read_u64_at(payload, &mut offset, "reuse probe report launch id")?;
    let request_id = read_u64_at(payload, &mut offset, "reuse probe report request id")?;
    let device_generation =
        read_u64_at(payload, &mut offset, "reuse probe report device generation")?;
    let boot_len = read_u8(payload, &mut offset, "reuse probe report boot id length")? as usize;
    if boot_len == 0 || boot_len > MAX_BOOT_ID_LEN {
        bail!("cang exec reuse probe report boot id length {boot_len} is invalid");
    }
    let boot_end = offset
        .checked_add(boot_len)
        .filter(|end| *end <= payload.len())
        .ok_or_else(|| anyhow!("cang exec reuse probe report boot id is truncated"))?;
    let boot_id = std::str::from_utf8(&payload[offset..boot_end])
        .map_err(|_| anyhow!("cang exec reuse probe report boot id is not utf-8"))?
        .to_owned();
    validate_boot_id(&boot_id)?;
    offset = boot_end;
    let allocation_bytes =
        read_u64_at(payload, &mut offset, "reuse probe report allocation bytes")?;
    let page_count = read_u64_at(payload, &mut offset, "reuse probe report page count")?;
    let matched_returned_pages =
        read_u64_at(payload, &mut offset, "reuse probe report matched pages")?;
    let mut read_bool = |field: &str| -> Result<bool> {
        Ok(match read_u8(payload, &mut offset, field)? {
            0 => false,
            1 => true,
            _ => bail!("cang exec reuse probe report {field} is not a boolean"),
        })
    };
    let stable_present_matched = read_bool("stable present matched")?;
    let access_missing = read_bool("access missing")?;
    let safe_headroom_present = read_bool("safe headroom present")?;
    let safety_breach = read_bool("safety breach")?;
    let data_mismatch = read_bool("data mismatch")?;
    let write_readback_matched = read_bool("write readback matched")?;
    if offset != payload.len() {
        bail!("cang exec reuse probe report has trailing bytes");
    }
    Ok(GuestReuseProbeReport {
        launch_id,
        request_id,
        device_generation,
        boot_id,
        allocation_bytes,
        page_count,
        matched_returned_pages,
        stable_present_matched,
        access_missing,
        safe_headroom_present,
        safety_breach,
        data_mismatch,
        write_readback_matched,
    })
}

fn validate_boot_id(boot_id: &str) -> Result<()> {
    if boot_id.is_empty() || boot_id.len() > MAX_BOOT_ID_LEN {
        bail!("cang exec health boot id must be 1..={MAX_BOOT_ID_LEN} bytes");
    }
    if !boot_id
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
    {
        bail!("cang exec health boot id must be safe ascii");
    }
    Ok(())
}

fn encode_argv(argv: &[String]) -> Result<Vec<u8>> {
    if argv.is_empty() {
        bail!("cang exec start argv must not be empty");
    }
    if argv.len() > MAX_ARGC {
        bail!("cang exec start argv has too many arguments");
    }
    let mut payload = Vec::new();
    payload.extend((argv.len() as u32).to_be_bytes());
    for arg in argv {
        let bytes = arg.as_bytes();
        if bytes.len() > MAX_ARG_LEN {
            bail!("cang exec argument is too large");
        }
        payload.extend((bytes.len() as u32).to_be_bytes());
        payload.extend(bytes);
    }
    Ok(payload)
}

fn decode_argv(payload: &[u8]) -> Result<Vec<String>> {
    let mut offset = 0;
    let argc = read_u32(payload, &mut offset, "argv count")? as usize;
    if argc == 0 {
        bail!("cang exec start argv must not be empty");
    }
    if argc > MAX_ARGC {
        bail!("cang exec start argv has too many arguments");
    }
    let mut argv = Vec::with_capacity(argc);
    for _ in 0..argc {
        let len = read_u32(payload, &mut offset, "argument length")? as usize;
        if len > MAX_ARG_LEN {
            bail!("cang exec argument is too large");
        }
        let end = offset
            .checked_add(len)
            .filter(|end| *end <= payload.len())
            .ok_or_else(|| anyhow!("cang exec start argv is truncated"))?;
        let arg = String::from_utf8(payload[offset..end].to_vec())
            .map_err(|_| anyhow!("cang exec argument is not utf-8"))?;
        argv.push(arg);
        offset = end;
    }
    if offset != payload.len() {
        bail!("cang exec start argv has trailing bytes");
    }
    Ok(argv)
}

fn read_u32(payload: &[u8], offset: &mut usize, field: &str) -> Result<u32> {
    let end = offset
        .checked_add(4)
        .filter(|end| *end <= payload.len())
        .ok_or_else(|| anyhow!("cang exec {field} is truncated"))?;
    let value = u32::from_be_bytes(payload[*offset..end].try_into().unwrap());
    *offset = end;
    Ok(value)
}

fn read_u8(payload: &[u8], offset: &mut usize, field: &str) -> Result<u8> {
    let end = offset
        .checked_add(1)
        .filter(|end| *end <= payload.len())
        .ok_or_else(|| anyhow!("cang exec {field} is truncated"))?;
    let value = payload[*offset];
    *offset = end;
    Ok(value)
}

fn read_bool(payload: &[u8], offset: &mut usize, field: &str) -> Result<bool> {
    match read_u8(payload, offset, field)? {
        0 => Ok(false),
        1 => Ok(true),
        value => bail!("cang exec {field} must be 0 or 1, got {value}"),
    }
}

fn read_u64_at(payload: &[u8], offset: &mut usize, field: &str) -> Result<u64> {
    let end = offset
        .checked_add(8)
        .filter(|end| *end <= payload.len())
        .ok_or_else(|| anyhow!("cang exec {field} is truncated"))?;
    let value = u64::from_be_bytes(payload[*offset..end].try_into().unwrap());
    *offset = end;
    Ok(value)
}

fn decode_u16(payload: &[u8], frame: &str) -> Result<u16> {
    let bytes: [u8; 2] = payload
        .try_into()
        .map_err(|_| anyhow!("cang exec {frame} payload must contain a u16"))?;
    Ok(u16::from_be_bytes(bytes))
}

fn decode_u64(payload: &[u8], frame: &str) -> Result<u64> {
    let bytes: [u8; 8] = payload
        .try_into()
        .map_err(|_| anyhow!("cang exec {frame} payload must contain a u64"))?;
    Ok(u64::from_be_bytes(bytes))
}

fn decode_i32(payload: &[u8], frame: &str) -> Result<i32> {
    let bytes: [u8; 4] = payload
        .try_into()
        .map_err(|_| anyhow!("cang exec {frame} payload must contain an i32"))?;
    Ok(i32::from_be_bytes(bytes))
}

fn require_empty(payload: &[u8], frame: &str) -> Result<()> {
    if !payload.is_empty() {
        bail!("cang exec {frame} payload must be empty");
    }
    Ok(())
}

enum ReadExactOutcome {
    Complete,
    CleanEof,
}

fn read_exact_or_eof(
    reader: &mut impl Read,
    buffer: &mut [u8],
) -> std::io::Result<ReadExactOutcome> {
    let mut offset = 0;
    while offset < buffer.len() {
        match reader.read(&mut buffer[offset..])? {
            0 if offset == 0 => return Ok(ReadExactOutcome::CleanEof),
            0 => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    "unexpected EOF",
                ));
            }
            read => offset += read,
        }
    }
    Ok(ReadExactOutcome::Complete)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn round_trip(frame: Frame) {
        let mut bytes = Vec::new();
        write_frame(&mut bytes, &frame).unwrap();
        assert_eq!(read_frame(&mut Cursor::new(bytes)).unwrap(), Some(frame));
    }

    #[test]
    fn frames_round_trip() {
        for frame in [
            Frame::Hello { version: 1 },
            Frame::Ready,
            Frame::Start {
                argv: vec!["sh".into(), "-c".into(), "echo hello".into()],
                waypipe: WaypipeAction::Reuse,
            },
            Frame::Stdin(vec![0, 1, 2]),
            Frame::StdinEof,
            Frame::Signal { signal: 2 },
            Frame::Stdout(b"out".to_vec()),
            Frame::Stderr(b"err".to_vec()),
            Frame::Exit { code: 23 },
            Frame::Error("failed".into()),
            Frame::ReclaimMemory,
            Frame::ReclaimedMemory { freed_kib: 0 },
            Frame::ReclaimedMemory {
                freed_kib: u64::MAX - 7,
            },
        ] {
            round_trip(frame);
        }
    }

    #[test]
    fn argv_preserves_boundaries() {
        round_trip(Frame::Start {
            argv: vec!["printf".into(), "a b".into(), "'quoted'".into(), "".into()],
            waypipe: WaypipeAction::Replace,
        });
    }

    #[test]
    fn clean_eof_returns_none() {
        assert_eq!(
            read_frame(&mut Cursor::new(Vec::<u8>::new())).unwrap(),
            None
        );
    }

    #[test]
    fn empty_argv_is_rejected() {
        let err = write_frame(
            &mut Vec::new(),
            &Frame::Start {
                argv: Vec::new(),
                waypipe: WaypipeAction::Disabled,
            },
        )
        .unwrap_err();
        assert!(format!("{err:#}").contains("must not be empty"));
    }

    #[test]
    fn reclaimed_memory_payload_must_be_a_u64() {
        let bytes = vec![TAG_RECLAIMED_MEMORY, 0, 0, 0, 4, 0, 0, 0, 1];
        let err = read_frame(&mut Cursor::new(bytes)).unwrap_err();
        assert!(format!("{err:#}").contains("u64"));
    }

    #[test]
    fn reclaim_memory_payload_must_be_empty() {
        let bytes = vec![TAG_RECLAIM_MEMORY, 0, 0, 0, 1, 0];
        let err = read_frame(&mut Cursor::new(bytes)).unwrap_err();
        assert!(format!("{err:#}").contains("must be empty"));
    }

    #[test]
    fn malformed_payload_is_rejected() {
        let bytes = vec![TAG_START, 0, 0, 0, 4, 0, 0, 0, 1];
        let err = read_frame(&mut Cursor::new(bytes)).unwrap_err();
        assert!(format!("{err:#}").contains("truncated"));
    }

    fn sample_health_report() -> GuestHealthReport {
        GuestHealthReport {
            launch_id: 0x0102_0304_0506_0708,
            request_id: 0x1112_1314_1516_1718,
            boot_id: "123e4567-e89b-12d3-a456-426614174000".into(),
            mem_total_bytes: 6 * 1024 * 1024 * 1024,
            mem_available_bytes: 3 * 1024 * 1024 * 1024,
            anon_pages_bytes: 123_456 * 4096,
            cache_bytes: 45_678 * 4096,
            psi_full_avg10_centipercent: 99,
            zram_active: true,
            zram_mem_used_total: 79_000_000,
            zram_mem_limit: 100_000_000,
            zram_swap_used_kib: 790,
            zram_swap_total_kib: 1000,
            zram_failed_reads: 2,
            zram_failed_writes: 3,
            responder_present: true,
            responder_pid: 725,
            responder_start_time: 4_294_967_295,
            responder_actions: 1,
            oom_kill_count: 4,
            balloon_counters_valid: true,
            nr_balloon_pages: 65536,
            inflate_pages: 12,
            deflate_pages: 5,
            migration_pages: 2,
            workload_progress: 99,
        }
    }

    #[test]
    fn existing_fixed_wire_bytes_are_unchanged() {
        let cases: [(&Frame, &[u8]); 6] = [
            (&Frame::Hello { version: 3 }, &[1, 0, 0, 0, 2, 0, 3]),
            (&Frame::Ready, &[2, 0, 0, 0, 0]),
            (&Frame::Stdin(vec![0, 1]), &[4, 0, 0, 0, 2, 0, 1]),
            (&Frame::Signal { signal: 2 }, &[6, 0, 0, 0, 4, 0, 0, 0, 2]),
            (&Frame::ReclaimMemory, &[11, 0, 0, 0, 0]),
            (
                &Frame::ReclaimedMemory { freed_kib: 5 },
                &[12, 0, 0, 0, 8, 0, 0, 0, 0, 0, 0, 0, 5],
            ),
        ];
        for (frame, expected) in cases {
            let mut bytes = Vec::new();
            write_frame(&mut bytes, frame).unwrap();
            assert_eq!(bytes, expected, "{frame:?}");
        }
        assert_eq!(
            Frame::Error("x".into()).tag(),
            TAG_ERROR,
            "error tag stays 10"
        );
        assert_eq!(Frame::Exit { code: 1 }.tag(), TAG_EXIT, "exit tag stays 9");
        assert_eq!(
            Frame::Start {
                argv: vec!["a".into()],
                waypipe: WaypipeAction::Disabled,
            }
            .tag(),
            TAG_START,
            "start tag stays 3"
        );
        assert_eq!(
            Frame::StdinEof.tag(),
            TAG_STDIN_EOF,
            "stdin eof tag stays 5"
        );
        assert_eq!(
            Frame::Stdout(Vec::new()).tag(),
            TAG_STDOUT,
            "stdout tag stays 7"
        );
        assert_eq!(
            Frame::Stderr(Vec::new()).tag(),
            TAG_STDERR,
            "stderr tag stays 8"
        );
    }

    #[test]
    fn health_query_round_trips_with_fixed_big_endian_payload() {
        let frame = Frame::HealthQuery {
            launch_id: 0x0102_0304_0506_0708,
            request_id: 0x1112_1314_1516_1718,
        };
        let mut bytes = Vec::new();
        write_frame(&mut bytes, &frame).unwrap();
        assert_eq!(bytes[0], TAG_HEALTH_QUERY);
        assert_eq!(&bytes[1..5], &[0, 0, 0, 16]);
        assert_eq!(
            &bytes[5..],
            &[
                1, 2, 3, 4, 5, 6, 7, 8, 0x11, 0x12, 0x13, 0x14, 0x15, 0x16, 0x17, 0x18
            ]
        );
        round_trip(frame);

        let mut truncated = vec![TAG_HEALTH_QUERY];
        truncated.extend(15u32.to_be_bytes());
        truncated.extend([0u8; 15]);
        let err = read_frame(&mut Cursor::new(truncated)).unwrap_err();
        assert!(format!("{err:#}").contains("truncated"), "{err:#}");
        let err = read_frame(&mut Cursor::new(vec![
            TAG_HEALTH_QUERY,
            0,
            0,
            0,
            17,
            1,
            1,
            1,
            1,
            1,
            1,
            1,
            1,
            1,
            1,
            1,
            1,
            1,
            1,
            1,
            1,
            0,
        ]))
        .unwrap_err();
        assert!(format!("{err:#}").contains("trailing bytes"), "{err:#}");
    }

    #[test]
    fn health_report_round_trips_and_encodes_fixed_fields() {
        let report = sample_health_report();
        let frame = Frame::HealthReport(report.clone());
        let mut bytes = Vec::new();
        write_frame(&mut bytes, &frame).unwrap();
        assert_eq!(bytes[0], TAG_HEALTH_REPORT);
        let payload_len = u32::from_be_bytes(bytes[1..5].try_into().unwrap()) as usize;
        assert_eq!(payload_len, 172 + report.boot_id.len());
        assert_eq!(&bytes[5..13], &0x0102_0304_0506_0708u64.to_be_bytes());
        assert_eq!(&bytes[13..21], &0x1112_1314_1516_1718u64.to_be_bytes());
        assert_eq!(bytes[21] as usize, report.boot_id.len());
        assert_eq!(
            &bytes[22..22 + report.boot_id.len()],
            report.boot_id.as_bytes()
        );
        round_trip(frame);

        let mut minimal = sample_health_report();
        minimal.boot_id = "b".into();
        minimal.zram_active = false;
        minimal.responder_present = false;
        minimal.balloon_counters_valid = false;
        round_trip(Frame::HealthReport(minimal));
    }

    #[test]
    fn health_report_rejects_malformed_truncated_and_oversize_payloads() {
        let report = sample_health_report();
        let mut payload = encode_health_report(&report).unwrap();

        // Truncated at every prefix length must be rejected.
        for cut in 0..payload.len() {
            let bytes = {
                let mut bytes = vec![TAG_HEALTH_REPORT];
                bytes.extend((cut as u32).to_be_bytes());
                bytes.extend(&payload[..cut]);
                bytes
            };
            assert!(
                read_frame(&mut Cursor::new(bytes)).is_err(),
                "prefix length {cut} must be rejected"
            );
        }

        // Trailing byte.
        let mut with_trailing = payload.clone();
        with_trailing.push(0);
        let mut bytes = vec![TAG_HEALTH_REPORT];
        bytes.extend((with_trailing.len() as u32).to_be_bytes());
        bytes.extend(with_trailing);
        let err = read_frame(&mut Cursor::new(bytes)).unwrap_err();
        assert!(format!("{err:#}").contains("trailing bytes"), "{err:#}");

        // Invalid boolean.
        let offset = 2 * 8 + 1 + report.boot_id.len() + 4 * 8 + 4;
        payload[offset] = 2;
        let mut bytes = vec![TAG_HEALTH_REPORT];
        bytes.extend((payload.len() as u32).to_be_bytes());
        bytes.extend(&payload);
        let err = read_frame(&mut Cursor::new(bytes)).unwrap_err();
        assert!(format!("{err:#}").contains("must be 0 or 1"), "{err:#}");

        // Invalid boot id: empty, oversize, unsafe ascii and non-utf8.
        for (boot_id, needle) in [
            (String::new(), "1..=64"),
            ("x".repeat(65), "1..=64"),
            ("bad/id".into(), "safe ascii"),
            ("bad\nid".into(), "safe ascii"),
        ] {
            let mut bad = sample_health_report();
            bad.boot_id = boot_id;
            let err = write_frame(&mut Vec::new(), &Frame::HealthReport(bad))
                .expect_err("unsafe boot id must not encode");
            assert!(format!("{err:#}").contains(needle), "{err:#}");
        }
        let mut bad_non_utf8 = encode_health_report(&sample_health_report()).unwrap();
        bad_non_utf8[22] = 0xff;
        let mut bytes = vec![TAG_HEALTH_REPORT];
        bytes.extend((bad_non_utf8.len() as u32).to_be_bytes());
        bytes.extend(bad_non_utf8);
        let err = read_frame(&mut Cursor::new(bytes)).unwrap_err();
        assert!(format!("{err:#}").contains("utf-8"), "{err:#}");

        // Unknown tag and oversize header.
        let err = read_frame(&mut Cursor::new(vec![99, 0, 0, 0, 0])).unwrap_err();
        assert!(format!("{err:#}").contains("unknown"), "{err:#}");
        let err = read_frame(&mut Cursor::new(vec![TAG_HEALTH_REPORT, 0, 0x10, 0, 1])).unwrap_err();
        assert!(format!("{err:#}").contains("exceeds maximum"), "{err:#}");
    }

    #[cfg(feature = "balloon-diagnostic")]
    #[test]
    fn reuse_probe_and_report_round_trip_and_bound_frames() {
        round_trip(Frame::ReuseProbe {
            launch_id: 7,
            request_id: 9,
            device_generation: 2,
            expected_pfns: vec![1, 2, 65536],
        });
        round_trip(Frame::ReuseProbeReport(GuestReuseProbeReport {
            launch_id: 7,
            request_id: 9,
            device_generation: 2,
            boot_id: "boot-a".into(),
            allocation_bytes: 64 << 20,
            page_count: 16384,
            matched_returned_pages: 3,
            stable_present_matched: true,
            access_missing: false,
            safe_headroom_present: true,
            safety_breach: false,
            data_mismatch: false,
            write_readback_matched: true,
        }));
        let too_many = vec![0u32; MAX_REUSE_PROBE_PFNS + 1];
        let err = write_frame(
            &mut Vec::new(),
            &Frame::ReuseProbe {
                launch_id: 7,
                request_id: 9,
                device_generation: 2,
                expected_pfns: too_many,
            },
        )
        .expect_err("oversize expected frame list must not encode");
        assert!(
            format!("{err:#}").contains("too many expected frames"),
            "{err:#}"
        );
    }
}
