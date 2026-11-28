//! Whether macOS's vnode cache can hold every file the fleet's checkouts
//! track. A status read lstats each tracked file; when the fleet has more
//! of them than the kernel keeps vnodes for, each sweep evicts what the
//! last one read and every read starts cold. wt only reports this: the
//! sysctl is the user's to change.

use std::path::Path;

use serde::Serialize;
use wt_app_core::context::AppContext;

/// Kernel memory each cached vnode takes at least, as `zprint` sizes the
/// zones one file's vnode fills on macOS 26 (arm64): `vnodes` 264,
/// `namecache` 104, `ubc_info.zone` 96 and `vnode.pager.structures` 40
/// bytes. APFS keeps more per file in allocations `zprint` does not name,
/// so this is a floor, not the cost.
const VNODE_BYTES_AT_LEAST: u64 = 264 + 104 + 96 + 40;

const SUGGESTION_STEP: u64 = 65_536;

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct VnodeShortfall {
    pub max_vnodes: u64,
    pub tracked_files: u64,
    pub checkouts: usize,
    /// `1.5 x tracked_files`, rounded up to a multiple of `SUGGESTION_STEP`.
    pub suggested: u64,
    pub suggested_bytes_at_least: u64,
}

impl VnodeShortfall {
    pub fn line(&self) -> String {
        format!(
            "vnode cache too small for the fleet: kern.maxvnodes is {}, the {} checkouts track {} files, so every Git status sweep starts cold. Raise it (resets at reboot): sudo sysctl kern.maxvnodes={} (1.5 times the fleet's files, rounded up to a multiple of 65536; at least {} of kernel memory when full)",
            self.max_vnodes,
            self.checkouts,
            self.tracked_files,
            self.suggested,
            super::format_memory(self.suggested_bytes_at_least / 1024),
        )
    }
}

/// The shortfall, when the fleet tracks more files than the cache holds.
pub fn assess(max_vnodes: u64, tracked_files: u64, checkouts: usize) -> Option<VnodeShortfall> {
    if tracked_files <= max_vnodes {
        return None;
    }
    let suggested = tracked_files
        .saturating_mul(3)
        .div_ceil(2)
        .div_ceil(SUGGESTION_STEP)
        .saturating_mul(SUGGESTION_STEP);
    Some(VnodeShortfall {
        max_vnodes,
        tracked_files,
        checkouts,
        suggested,
        suggested_bytes_at_least: suggested.saturating_mul(VNODE_BYTES_AT_LEAST),
    })
}

/// The entry count a Git index header states: `DIRC`, a version from 2 to
/// 4, then the count, each a big-endian 32-bit word. A split or sparse
/// index states fewer entries than the checkout has, which only makes the
/// check quieter.
pub fn index_entries(header: &[u8]) -> Option<u32> {
    let word = |at: usize| Some(u32::from_be_bytes(header.get(at..at + 4)?.try_into().ok()?));
    if header.get(..4)? != b"DIRC" || !(2..=4).contains(&word(4)?) {
        return None;
    }
    word(8)
}

fn read_index_entries(git_dir: &Path) -> Option<u32> {
    use std::io::Read;
    let mut header = [0_u8; 12];
    std::fs::File::open(git_dir.join("index"))
        .ok()?
        .read_exact(&mut header)
        .ok()?;
    index_entries(&header)
}

/// Files tracked across every checkout Git lists, and how many checkouts
/// were counted. A checkout whose index cannot be read counts for nothing.
pub async fn fleet_tracked_files(ctx: &AppContext) -> Option<(u64, usize)> {
    let records = ctx.repository.inventory(&ctx.cancellation).await.ok()?;
    let git_dirs = records
        .into_iter()
        .filter_map(|record| record.git_dir)
        .collect::<Vec<_>>();
    tokio::task::spawn_blocking(move || {
        git_dirs
            .iter()
            .filter_map(|git_dir| read_index_entries(git_dir))
            .fold((0_u64, 0_usize), |(files, checkouts), entries| {
                (files + u64::from(entries), checkouts + 1)
            })
    })
    .await
    .ok()
}

#[cfg(target_os = "macos")]
fn max_vnodes() -> Option<u64> {
    let mut value: libc::c_int = 0;
    let mut size = std::mem::size_of::<libc::c_int>();
    // SAFETY: kern.maxvnodes is a C int and `size` describes the buffer.
    let status = unsafe {
        libc::sysctlbyname(
            c"kern.maxvnodes".as_ptr(),
            (&raw mut value).cast(),
            &raw mut size,
            std::ptr::null_mut(),
            0,
        )
    };
    (status == 0 && value > 0).then_some(value as u64)
}

/// The shortfall on this machine, or `None` where there is none, the
/// platform has no such cache to report on (only macOS is checked), or a
/// read failed.
pub async fn check(ctx: &AppContext) -> Option<VnodeShortfall> {
    #[cfg(target_os = "macos")]
    {
        let max = max_vnodes()?;
        let (files, checkouts) = fleet_tracked_files(ctx).await?;
        assess(max, files, checkouts)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = ctx;
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn header(signature: &[u8; 4], version: u32, entries: u32) -> Vec<u8> {
        [
            signature.as_slice(),
            &version.to_be_bytes(),
            &entries.to_be_bytes(),
        ]
        .concat()
    }

    #[test]
    fn reads_the_entry_count_of_a_git_index_header() {
        for version in 2..=4 {
            assert_eq!(
                index_entries(&header(b"DIRC", version, 16_001)),
                Some(16_001)
            );
        }
        assert_eq!(index_entries(&header(b"DIRC", 5, 1)), None);
        assert_eq!(index_entries(&header(b"DIRX", 2, 1)), None);
        assert_eq!(index_entries(&header(b"DIRC", 2, 1)[..11]), None);
        assert_eq!(index_entries(b""), None);
    }

    #[test]
    fn reports_only_a_fleet_the_cache_cannot_hold() {
        assert_eq!(assess(263_168, 263_168, 10), None);
        assert_eq!(assess(263_168, 166_000, 10), None);
        let short = assess(263_168, 624_039, 39).unwrap();
        // 1.5 x 624039 is 936059, rounded up to 15 x 65536.
        assert_eq!(short.suggested, 983_040);
        assert_eq!(short.suggested_bytes_at_least, 983_040 * 504);
        let line = short.line();
        assert!(line.contains("kern.maxvnodes is 263168"), "{line}");
        assert!(line.contains("39 checkouts track 624039 files"), "{line}");
        assert!(line.contains("sudo sysctl kern.maxvnodes=983040"), "{line}");
        // A step exactly is not rounded further; one more file is.
        assert_eq!(assess(100, 43_690, 1).unwrap().suggested, 65_536);
        assert_eq!(assess(100, 43_691, 1).unwrap().suggested, 131_072);
        assert!(assess(1, u64::MAX, 1).unwrap().suggested >= u64::MAX / 2);
    }

    #[tokio::test]
    async fn counts_the_tracked_files_of_every_checkout_from_its_index() {
        let fixture = wt_app_core::test_support::CommandFixture::new()
            .await
            .unwrap();
        // The main clone and both linked worktrees each track one file.
        assert_eq!(fleet_tracked_files(&fixture.ctx).await, Some((3, 3)));
        fixture.close().await.unwrap();
    }
}
