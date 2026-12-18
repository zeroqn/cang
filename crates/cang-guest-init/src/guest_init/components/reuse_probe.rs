//! Test-only direct-reuse probe. Compiled only with `balloon-diagnostic`.
//!
//! One bounded 64 MiB allocation is mapped, written, read back and compared
//! against the final-return frame set from one device clear. Only counts and
//! integrity results leave the guest; the frame list never appears in a health
//! report or a log line.

use std::collections::BTreeSet;
use std::fs::File;
use std::os::fd::AsRawFd;

use anyhow::{Context, Result, bail};
use cang_exec_protocol::GuestReuseProbeReport;

pub(in crate::guest_init) const PROBE_BYTES: u64 = 64 * 1024 * 1024;
const PAGE_BYTES: u64 = 4096;
const PROBE_PAGES: u64 = PROBE_BYTES / PAGE_BYTES;
const MEMINFO_PATH: &str = "/proc/meminfo";
const PAGEMAP_PATH: &str = "/proc/self/pagemap";
const BOOT_ID_PATH: &str = "/proc/sys/kernel/random/boot_id";

fn read_boot_id() -> Result<String> {
    let text = std::fs::read_to_string(BOOT_ID_PATH).context("read guest boot id")?;
    let id = text.trim().to_owned();
    if id.is_empty() || id.len() > 64 {
        bail!("guest boot id is invalid");
    }
    Ok(id)
}

fn meminfo() -> Option<(u64, u64)> {
    let text = std::fs::read_to_string(MEMINFO_PATH).ok()?;
    let mut total = None;
    let mut available = None;
    for line in text.lines() {
        let mut parts = line.split_whitespace();
        match parts.next()? {
            "MemTotal:" => total = parts.next()?.parse::<u64>().ok().map(|k| k * 1024),
            "MemAvailable:" => available = parts.next()?.parse::<u64>().ok().map(|k| k * 1024),
            _ => {}
        }
    }
    Some((total?, available?))
}

fn safe_headroom_present() -> bool {
    let Some((total, available)) = meminfo() else {
        return false;
    };
    let reserve = (total / 4).max(512 * 1024 * 1024);
    available >= PROBE_BYTES.saturating_add(reserve)
}

struct Mapping {
    ptr: *mut u8,
    len: usize,
}

impl Mapping {
    fn new(len: usize) -> Result<Self> {
        // SAFETY: anonymous private mapping with page-aligned length.
        let ptr = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                len,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
                -1,
                0,
            )
        };
        if ptr == libc::MAP_FAILED {
            return Err(std::io::Error::last_os_error()).context("mmap reuse probe");
        }
        Ok(Self {
            ptr: ptr as *mut u8,
            len,
        })
    }

    fn as_mut_slice(&mut self) -> &mut [u8] {
        // SAFETY: mapping is valid for `len` writable bytes for its lifetime.
        unsafe { std::slice::from_raw_parts_mut(self.ptr, self.len) }
    }
}

impl Drop for Mapping {
    fn drop(&mut self) {
        // SAFETY: unmapping the mapping created in `new`.
        unsafe {
            libc::munmap(self.ptr as *mut libc::c_void, self.len);
        }
    }
}

fn page_pattern(page_index: u64, slot: u64) -> u64 {
    page_index.wrapping_mul(0x9e37_79b9_7f4a_7c15)
        ^ slot.wrapping_mul(0xa076_1d64_78bd_642f)
        ^ 0x5a5a_1234_9876_fedc
}

fn write_pattern(buf: &mut [u8], pages: u64) {
    for page in 0..pages {
        let base = (page * PAGE_BYTES) as usize;
        let first = page_pattern(page, 0).to_le_bytes();
        let last = page_pattern(page, 1).to_le_bytes();
        buf[base..base + 8].copy_from_slice(&first);
        buf[base + 4088..base + 4096].copy_from_slice(&last);
    }
}

fn readback_matches(buf: &[u8], pages: u64) -> bool {
    for page in 0..pages {
        let base = (page * PAGE_BYTES) as usize;
        if buf[base..base + 8] != page_pattern(page, 0).to_le_bytes() {
            return false;
        }
        if buf[base + 4088..base + 4096] != page_pattern(page, 1).to_le_bytes() {
            return false;
        }
    }
    true
}

struct PageMap {
    file: File,
}

impl PageMap {
    fn open() -> Result<Self> {
        let file = File::open(PAGEMAP_PATH).context("open pagemap")?;
        Ok(Self { file })
    }

    fn entry(&self, address: u64) -> Option<u64> {
        let offset = (address / PAGE_BYTES).checked_mul(8)?;
        let mut bytes = [0u8; 8];
        // SAFETY: pread writes 8 bytes to bytes; file descriptor is owned here.
        let rc = unsafe {
            libc::pread(
                self.file.as_raw_fd(),
                bytes.as_mut_ptr() as *mut libc::c_void,
                bytes.len(),
                offset as libc::off_t,
            )
        };
        if rc != 8 {
            return None;
        }
        Some(u64::from_le_bytes(bytes))
    }

    fn present_frame(&self, address: u64) -> Option<u32> {
        let entry = self.entry(address)?;
        let present = entry & (1u64 << 63) != 0;
        let swapped = (entry >> 61) & 0b11 != 0;
        let pfn = (entry & ((1u64 << 55) - 1)) as u32;
        (present && !swapped && pfn != 0).then_some(pfn)
    }
}

fn frame_set(pagemap: &PageMap, address: u64, pages: u64) -> Option<Vec<u32>> {
    let mut frames = Vec::with_capacity(pages as usize);
    for page in 0..pages {
        frames.push(pagemap.present_frame(address + page * PAGE_BYTES)?);
    }
    Some(frames)
}

pub(in crate::guest_init) fn run_probe(
    launch_id: u64,
    request_id: u64,
    device_generation: u64,
    expected_pfns: &[u32],
) -> Result<GuestReuseProbeReport> {
    let boot_id = read_boot_id()?;
    let safe = safe_headroom_present();
    if !safe {
        return Ok(GuestReuseProbeReport {
            launch_id,
            request_id,
            device_generation,
            boot_id,
            allocation_bytes: 0,
            page_count: 0,
            matched_returned_pages: 0,
            stable_present_matched: false,
            access_missing: false,
            safe_headroom_present: false,
            safety_breach: true,
            data_mismatch: false,
            write_readback_matched: false,
        });
    }
    let expected: BTreeSet<u32> = expected_pfns.iter().copied().collect();
    let mut mapping = Mapping::new(PROBE_BYTES as usize)?;
    let address = mapping.ptr as u64;
    {
        let buf = mapping.as_mut_slice();
        write_pattern(buf, PROBE_PAGES);
    }
    let pagemap = PageMap::open();
    let first_frames = match &pagemap {
        Ok(map) => frame_set(map, address, PROBE_PAGES).unwrap_or_default(),
        Err(_) => Vec::new(),
    };
    let readback_ok = readback_matches(mapping.as_mut_slice(), PROBE_PAGES);
    let second_frames = match &pagemap {
        Ok(map) => frame_set(map, address, PROBE_PAGES).unwrap_or_default(),
        Err(_) => Vec::new(),
    };
    let access_missing = first_frames.is_empty() || second_frames.is_empty();
    let mut matched = 0u64;
    if !access_missing {
        for (a, b) in first_frames.iter().zip(second_frames.iter()) {
            if a == b && expected.contains(a) {
                matched = matched.saturating_add(1);
            }
        }
    }
    Ok(GuestReuseProbeReport {
        launch_id,
        request_id,
        device_generation,
        boot_id,
        allocation_bytes: PROBE_BYTES,
        page_count: PROBE_PAGES,
        matched_returned_pages: matched,
        stable_present_matched: matched > 0,
        access_missing,
        safe_headroom_present: true,
        safety_breach: false,
        data_mismatch: !readback_ok,
        write_readback_matched: readback_ok,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pattern_write_readback_detects_one_byte_corruption() {
        let mut buf = vec![0u8; PROBE_BYTES as usize];
        write_pattern(&mut buf, PROBE_PAGES);
        assert!(readback_matches(&buf, PROBE_PAGES));
        let index = 3 * PAGE_BYTES as usize + 4089;
        buf[index] ^= 1;
        assert!(!readback_matches(&buf, PROBE_PAGES));
    }
}
