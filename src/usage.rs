//! Mencari path yang paling banyak memakai disk, mirip `du -x` tanpa spawn proses.

use std::collections::HashSet;
use std::fs::{self, Metadata};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::Instant;

/// Ukuran dijumlahkan per path sedalam ini dari mount (mis. `/var/log`),
/// sehingga hasilnya tidak pernah saling tumpang tindih.
const GROUP_DEPTH: usize = 2;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PathUsage {
    pub path: PathBuf,
    pub bytes: u64,
}

#[derive(Debug, Default)]
pub struct UsageReport {
    pub top: Vec<PathUsage>,
    /// Jumlah direktori yang isinya tidak bisa dibaca (biasanya izin).
    pub unreadable: usize,
    /// Pemindaian dihentikan karena melewati batas waktu.
    pub timed_out: bool,
}

struct Scan {
    device: u64,
    deadline: Instant,
    seen_links: HashSet<u64>,
    unreadable: usize,
    timed_out: bool,
}

impl Scan {
    /// Ruang yang benar-benar terpakai; hard link hanya dihitung sekali.
    fn allocated(&mut self, meta: &Metadata) -> u64 {
        if !meta.is_dir() && meta.nlink() > 1 && !self.seen_links.insert(meta.ino()) {
            return 0;
        }
        meta.blocks().saturating_mul(512)
    }

    /// Isi `dir` yang berada di filesystem yang sama. Symlink tidak diikuti.
    fn children(&mut self, dir: &Path) -> Vec<(PathBuf, Metadata)> {
        if self.timed_out || Instant::now() >= self.deadline {
            self.timed_out = true;
            return Vec::new();
        }
        let Ok(entries) = fs::read_dir(dir) else {
            self.unreadable += 1;
            return Vec::new();
        };
        entries
            .flatten()
            .filter_map(|e| Some((e.path(), e.metadata().ok()?)))
            .filter(|(_, meta)| meta.dev() == self.device)
            .collect()
    }

    fn total_size(&mut self, path: PathBuf, meta: &Metadata) -> u64 {
        let mut total = self.allocated(meta);
        let mut pending = if meta.is_dir() {
            vec![path]
        } else {
            Vec::new()
        };
        while let Some(dir) = pending.pop() {
            for (child, meta) in self.children(&dir) {
                total = total.saturating_add(self.allocated(&meta));
                if meta.is_dir() {
                    pending.push(child);
                }
            }
        }
        total
    }

    fn collect(&mut self, dir: &Path, depth: usize, out: &mut Vec<PathUsage>) {
        for (path, meta) in self.children(dir) {
            if meta.is_dir() && depth < GROUP_DEPTH {
                self.collect(&path, depth + 1, out);
            } else {
                let bytes = self.total_size(path.clone(), &meta);
                out.push(PathUsage { path, bytes });
            }
        }
    }
}

/// `limit` path terbesar di bawah `mount`. Bersifat blocking.
pub fn top_paths(mount: &str, limit: usize, deadline: Instant) -> UsageReport {
    let root = Path::new(mount);
    let Ok(meta) = fs::metadata(root) else {
        return UsageReport {
            unreadable: 1,
            ..UsageReport::default()
        };
    };
    let mut scan = Scan {
        device: meta.dev(),
        deadline,
        seen_links: HashSet::new(),
        unreadable: 0,
        timed_out: false,
    };
    let mut top = Vec::new();
    scan.collect(root, 1, &mut top);
    top.sort_by(|a, b| b.bytes.cmp(&a.bytes).then_with(|| a.path.cmp(&b.path)));
    top.truncate(limit);
    UsageReport {
        top,
        unreadable: scan.unreadable,
        timed_out: scan.timed_out,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn ranks_paths_at_group_depth_without_following_symlinks() -> std::io::Result<()> {
        let root = std::env::temp_dir().join(format!("monitorlite-usage-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("big/sub/deep"))?;
        fs::create_dir_all(root.join("small/sub"))?;
        fs::write(root.join("big/sub/deep/file"), vec![1u8; 300_000])?;
        fs::write(root.join("small/sub/file"), vec![1u8; 20_000])?;
        fs::write(root.join("file"), vec![1u8; 100_000])?;
        fs::hard_link(root.join("file"), root.join("small/link"))?;
        std::os::unix::fs::symlink(root.join("big"), root.join("alias"))?;

        let mount = root.to_string_lossy();
        let report = top_paths(&mount, 2, Instant::now() + Duration::from_secs(10));
        let expired = top_paths(&mount, 2, Instant::now());
        fs::remove_dir_all(&root)?;

        assert_eq!(report.top.len(), 2);
        assert_eq!(report.top[0].path, root.join("big/sub"));
        assert!(report.top[0].bytes >= 300_000);
        // Hard link dihitung sekali, di salah satu dari dua namanya.
        assert!(
            report.top[1].path == root.join("file")
                || report.top[1].path == root.join("small/link")
        );
        assert!(!report.timed_out);
        assert!(expired.timed_out);
        Ok(())
    }
}
