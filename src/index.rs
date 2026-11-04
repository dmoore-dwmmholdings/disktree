//! Parallel directory scanning into a flat, index-addressed tree.
//!
//! [`scan`] walks a directory and returns a [`Tree`]: a `Vec<Node>` arena in
//! which every node names its parent and its children by index. Sizes and file
//! counts are aggregated bottom-up during the walk, so
//! `tree.nodes[i].size` is already the total for that whole subtree.
//!
//! See the [crate docs](crate) for what the sizes do and do not include.

#[cfg(unix)]
use std::collections::HashSet;
use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

use rayon::prelude::*;

/// One directory in every this many refreshes the displayed "current path".
const PATH_SAMPLE_INTERVAL: u64 = 1024;

/// Live counters a running [`scan`] publishes for a progress display.
///
/// Every field is written by many worker threads and may be read at any time, so
/// the values are a moving snapshot and the four counters are not consistent
/// with each other. They are updated once per directory rather than once per
/// entry, which keeps 32 workers off one cache line.
#[derive(Default)]
pub struct ScanProgress {
    /// Directories entered so far, including ones that turned out to be unreadable.
    pub dirs: AtomicU64,
    /// Files counted so far.
    pub files: AtomicU64,
    /// Bytes counted so far, measured as described in the [crate docs](crate).
    pub bytes: AtomicU64,
    /// Entries that could not be read. See [`Tree::errors`].
    pub errors: AtomicU64,
    /// A recently visited path, for display only.
    ///
    /// Sampled rather than exact: workers write it with `try_lock` and skip the
    /// update if the lock is held, so no worker ever blocks on the UI. Do not
    /// change this to `lock()` — at 32 threads that serializes the whole scan
    /// behind a string nobody can read at that rate anyway.
    pub current: Mutex<String>,
}

/// One file or directory. Owned by [`Tree::nodes`] and referred to by index.
pub struct Node {
    /// This entry's own name, with no directory part.
    ///
    /// The root node is the exception: it holds a display string for the whole
    /// scanned path, which is why [`Tree::path_of`] skips it.
    pub name: OsString,
    /// Whether this is a directory. Symlinks, junctions, and mount points are
    /// recorded as non-directories, since they are never traversed.
    pub is_dir: bool,
    /// Total bytes in this entry, including its whole subtree. The
    /// [crate docs](crate) say what a byte means on each platform.
    pub size: u64,
    /// Total files in this entry, including its whole subtree.
    pub n_files: u64,
    /// Index of the containing directory, or `None` for the root.
    pub parent: Option<usize>,
    /// Indices of the entries directly inside this one, in no particular order.
    pub children: Vec<usize>,
    /// Set by [`Tree::remove`]. Indices stay valid after a delete, so held
    /// indices (such as a set of marked rows) do not dangle; use
    /// [`Tree::is_gone`] to test whether one is still live.
    pub deleted: bool,
}

/// A scanned directory tree, stored as a flat arena.
pub struct Tree {
    /// Every scanned entry. Indices into this are stable for the tree's lifetime.
    pub nodes: Vec<Node>,
    /// Index of the root node in [`Self::nodes`].
    pub root: usize,
    /// The path that was scanned, which the root node represents.
    pub root_path: PathBuf,
    /// How many entries could not be read, usually for lack of permission.
    ///
    /// These contribute zero bytes, so a scan with a nonzero count is an
    /// undercount rather than a failure.
    pub errors: u64,
    /// Wall-clock seconds the walk took.
    pub scan_secs: f64,
}

impl Tree {
    /// Reconstruct the full filesystem path of a node.
    pub fn path_of(&self, mut idx: usize) -> PathBuf {
        let mut parts: Vec<&OsString> = Vec::new();
        while let Some(parent) = self.nodes[idx].parent {
            parts.push(&self.nodes[idx].name);
            idx = parent;
        }
        let mut path = self.root_path.clone();
        for part in parts.iter().rev() {
            path.push(part);
        }
        path
    }

    /// Detach a node from the tree and subtract its size/counts from all ancestors.
    pub fn remove(&mut self, idx: usize) {
        self.nodes[idx].deleted = true;
        let size = self.nodes[idx].size;
        let n_files = self.nodes[idx].n_files;
        if let Some(parent) = self.nodes[idx].parent {
            self.nodes[parent].children.retain(|&c| c != idx);
            let mut ancestor = Some(parent);
            while let Some(i) = ancestor {
                self.nodes[i].size -= size;
                self.nodes[i].n_files -= n_files;
                ancestor = self.nodes[i].parent;
            }
        }
    }

    /// True if this node or any of its ancestors has been deleted.
    pub fn is_gone(&self, mut idx: usize) -> bool {
        loop {
            if self.nodes[idx].deleted {
                return true;
            }
            match self.nodes[idx].parent {
                Some(p) => idx = p,
                None => return false,
            }
        }
    }
}

struct ScanEntry {
    name: OsString,
    is_dir: bool,
    size: u64,
    n_files: u64,
    children: Vec<ScanEntry>,
}

/// Threads to use for directory enumeration when the caller does not choose.
///
/// Cold-cache scanning is bound on directory-index reads rather than CPU: a
/// worker sits blocked in the kernel instead of computing, so one thread per
/// core can leave the device queue short of requests. Hence 2x cores.
///
/// It is deliberately only 2x. A larger pool is defensible in theory, but on the
/// development machine it could not be shown to help: warm throughput is flat
/// from 16 to 128 threads, and a cold comparison was not obtainable (with 64 GB
/// of RAM the NTFS metadata cache never evicts, and dropping it needs
/// privileges). Absent evidence, this stays near the measured-flat region and
/// `--threads` exists for anyone whose workload differs.
fn default_io_threads() -> usize {
    let cpus = std::thread::available_parallelism().map_or(8, |n| n.get());
    (cpus * 2).clamp(8, 64)
}

/// Build the pool used for directory enumeration.
///
/// Deliberately separate from rayon's global pool: the CPU-bound aggregation
/// work wants one thread per core, and this one is intentionally oversubscribed.
fn io_pool(threads: Option<usize>) -> rayon::ThreadPool {
    rayon::ThreadPoolBuilder::new()
        .num_threads(threads.unwrap_or_else(default_io_threads))
        // Recursion depth follows tree depth; this is reserved address space,
        // not committed memory.
        .stack_size(4 << 20)
        .build()
        .expect("build scan thread pool")
}

/// Scan `root` recursively (in parallel) and return the flattened tree.
pub fn scan(root: PathBuf, progress: &ScanProgress) -> Tree {
    scan_with_threads(root, progress, None)
}

/// [`scan`], with an explicit enumeration thread count. `None` picks a default.
pub fn scan_with_threads(root: PathBuf, progress: &ScanProgress, threads: Option<usize>) -> Tree {
    let start = Instant::now();
    let root_name = OsString::from(root.display().to_string());
    let pool = io_pool(threads);
    let fence = Fence::new(&root);
    let entry = pool.install(|| scan_dir(root_name, &root, progress, &fence));
    let scan_secs = start.elapsed().as_secs_f64();

    let expected =
        1 + progress.dirs.load(Ordering::Relaxed) + progress.files.load(Ordering::Relaxed);
    let mut nodes: Vec<Node> = Vec::with_capacity(expected as usize);
    nodes.push(Node {
        name: entry.name,
        is_dir: true,
        size: entry.size,
        n_files: entry.n_files,
        parent: None,
        children: Vec::new(),
        deleted: false,
    });

    let mut stack: Vec<(usize, Vec<ScanEntry>)> = vec![(0, entry.children)];
    while let Some((parent_idx, children)) = stack.pop() {
        for child in children {
            let idx = nodes.len();
            nodes.push(Node {
                name: child.name,
                is_dir: child.is_dir,
                size: child.size,
                n_files: child.n_files,
                parent: Some(parent_idx),
                children: Vec::new(),
                deleted: false,
            });
            nodes[parent_idx].children.push(idx);
            if !child.children.is_empty() {
                stack.push((idx, child.children));
            }
        }
    }

    Tree {
        nodes,
        root: 0,
        root_path: root,
        errors: progress.errors.load(Ordering::Relaxed),
        scan_secs,
    }
}

/// What keeps the walk from counting anything twice or off the scanned volume.
///
/// On Windows every directory boundary is a reparse point, which `is_symlink()`
/// already catches, so this holds nothing there and costs nothing. On Unix a
/// mount point is an ordinary directory, recognisable only by its device
/// differing from the scan root's; on macOS, firmlinks make one directory
/// reachable by two paths; and hard links, which `lstat` exposes for free, make
/// one file reachable by several.
struct Fence {
    /// Device of the scan root. A directory on any other device is a mount point.
    #[cfg(unix)]
    dev: Option<u64>,
    /// See [`firmlink_duplicates`].
    #[cfg(target_os = "macos")]
    firmlinked: HashSet<PathBuf>,
    /// `(device, inode)` of every multiply-linked file counted so far. Only files
    /// with more than one link take this lock, so ordinary files never contend.
    #[cfg(unix)]
    linked: Mutex<HashSet<(u64, u64)>>,
}

impl Fence {
    #[cfg(not(unix))]
    fn new(_root: &Path) -> Self {
        Fence {}
    }

    #[cfg(unix)]
    fn new(root: &Path) -> Self {
        use std::os::unix::fs::MetadataExt;
        Fence {
            dev: fs::metadata(root).ok().map(|m| m.dev()),
            #[cfg(target_os = "macos")]
            firmlinked: match (
                fs::read_to_string("/usr/share/firmlinks"),
                fs::canonicalize(root),
            ) {
                (Ok(table), Ok(canonical)) => firmlink_duplicates(&table, root, &canonical),
                _ => HashSet::new(),
            },
            linked: Mutex::new(HashSet::new()),
        }
    }

    /// The bytes a file counts for.
    ///
    /// On Unix this is what the file occupies on disk, as `du` reports it, and a
    /// hard-linked file counts once, under whichever name the walk reaches first.
    /// Apparent length is badly wrong there: VM and container images are
    /// routinely sparse, and one 1 TB `Docker.raw` holding 100 GB would fill the
    /// display of a 1 TB drive on its own. On Windows it stays the apparent
    /// length, which the directory entry already carries and which the MFT scan
    /// reports identically.
    #[cfg(unix)]
    fn file_size(&self, meta: &fs::Metadata) -> u64 {
        use std::os::unix::fs::MetadataExt;
        if meta.nlink() > 1 && !self.linked.lock().unwrap().insert((meta.dev(), meta.ino())) {
            return 0;
        }
        // st_blocks is in 512-byte units on every Unix, whatever st_blksize says.
        meta.blocks() * 512
    }

    #[cfg(not(unix))]
    fn file_size(&self, meta: &fs::Metadata) -> u64 {
        meta.len()
    }

    /// True if the directory `entry`, at `path`, must not be entered.
    #[cfg(not(unix))]
    fn excludes(&self, _entry: &fs::DirEntry, _path: &Path) -> bool {
        false
    }

    #[cfg(unix)]
    fn excludes(&self, entry: &fs::DirEntry, path: &Path) -> bool {
        use std::os::unix::fs::MetadataExt;
        #[cfg(target_os = "macos")]
        if self.firmlinked.contains(path) {
            return true;
        }
        #[cfg(not(target_os = "macos"))]
        let _ = path;
        // If the stat fails, enter anyway and let read_dir report the error.
        self.dev
            .is_some_and(|root| entry.metadata().is_ok_and(|m| m.dev() != root))
    }
}

/// Paths under the Data volume that duplicate a firmlinked directory in the scan.
///
/// macOS splits the boot volume in two and stitches the writable half back in
/// with firmlinks, so `/Users` and `/System/Volumes/Data/Users` are one
/// directory, on one device, with one inode. Walking both counts every user file
/// twice. `table` is `/usr/share/firmlinks`: one `source<TAB>target` per line,
/// `target` relative to the Data volume. A target is only a duplicate when its
/// source is inside the scan too, so scanning `/System/Volumes/Data` by itself
/// still counts everything in it.
///
/// Returned paths are spelled from `root` as given, because that is how the walk
/// builds the paths they are compared against; `canonical_root` is for deciding
/// what is inside the scan.
#[cfg(target_os = "macos")]
fn firmlink_duplicates(table: &str, root: &Path, canonical_root: &Path) -> HashSet<PathBuf> {
    let data = Path::new("/System/Volumes/Data");
    table
        .lines()
        .filter_map(|line| {
            let (source, target) = line.split_once('\t')?;
            if !Path::new(source).starts_with(canonical_root) {
                return None;
            }
            let duplicate = data.join(target);
            let inside = duplicate.strip_prefix(canonical_root).ok()?;
            Some(root.join(inside))
        })
        .collect()
}

fn scan_dir(name: OsString, path: &Path, progress: &ScanProgress, fence: &Fence) -> ScanEntry {
    // Counters are accumulated locally and published once per directory. Doing
    // it per entry puts 32 workers on the same cache line for no extra fidelity.
    let mut n_files_here = 0u64;
    let mut bytes_here = 0u64;
    let mut errors_here = 0u64;

    let dirs_seen = progress.dirs.fetch_add(1, Ordering::Relaxed);
    // Best-effort telemetry, sampled: this feeds a UI that redraws ~10x/sec, so
    // formatting every path would allocate far more than anyone can read.
    if dirs_seen.is_multiple_of(PATH_SAMPLE_INTERVAL)
        && let Ok(mut current) = progress.current.try_lock()
    {
        *current = path.display().to_string();
    }

    let mut children: Vec<ScanEntry> = Vec::new();
    let mut subdirs: Vec<(OsString, PathBuf)> = Vec::new();

    let read_dir = match fs::read_dir(path) {
        Ok(rd) => rd,
        Err(_) => {
            progress.errors.fetch_add(1, Ordering::Relaxed);
            return ScanEntry {
                name,
                is_dir: true,
                size: 0,
                n_files: 0,
                children,
            };
        }
    };

    for entry in read_dir {
        let entry = match entry {
            Ok(e) => e,
            Err(_) => {
                errors_here += 1;
                continue;
            }
        };
        let file_type = match entry.file_type() {
            Ok(t) => t,
            Err(_) => {
                errors_here += 1;
                continue;
            }
        };

        // Reparse points that are name surrogates (symlinks, junctions, volume
        // mount points) are recorded as zero-byte entries but never traversed:
        // following them would double-count or cycle. They must still appear as
        // nodes, otherwise a volume mounted under the scan root vanishes from
        // the tree entirely rather than showing as empty.
        //
        // The test is deliberately `is_symlink()`, which std implements as
        // "reparse point AND name-surrogate bit". A blanket
        // FILE_ATTRIBUTE_REPARSE_POINT check would also skip Dropbox/OneDrive
        // and dedup-backed files, whose reparse tags are not surrogates and
        // whose contents must be counted.
        if file_type.is_symlink() {
            children.push(ScanEntry {
                name: entry.file_name(),
                is_dir: false,
                size: 0,
                n_files: 0,
                children: Vec::new(),
            });
            continue;
        }

        if file_type.is_dir() {
            // A mount point or firmlink duplicate is shown, like a junction, as
            // an empty entry: it is real, but its contents are not this
            // volume's, or are already counted under another path.
            let child = entry.path();
            if fence.excludes(&entry, &child) {
                children.push(ScanEntry {
                    name: entry.file_name(),
                    is_dir: false,
                    size: 0,
                    n_files: 0,
                    children: Vec::new(),
                });
            } else {
                subdirs.push((entry.file_name(), child));
            }
        } else {
            // On Windows this is served from the cached directory entry and
            // cannot fail; on other platforms it can, and a silent 0 would be
            // reported as a real size, so count it.
            let size = match entry.metadata() {
                Ok(m) => fence.file_size(&m),
                Err(_) => {
                    errors_here += 1;
                    0
                }
            };
            n_files_here += 1;
            bytes_here += size;
            children.push(ScanEntry {
                name: entry.file_name(),
                is_dir: false,
                size,
                n_files: 1,
                children: Vec::new(),
            });
        }
    }

    if n_files_here > 0 {
        progress.files.fetch_add(n_files_here, Ordering::Relaxed);
        progress.bytes.fetch_add(bytes_here, Ordering::Relaxed);
    }
    if errors_here > 0 {
        progress.errors.fetch_add(errors_here, Ordering::Relaxed);
    }

    let mut scanned_dirs: Vec<ScanEntry> = subdirs
        .into_par_iter()
        .map(|(name, path)| scan_dir(name, &path, progress, fence))
        .collect();
    children.append(&mut scanned_dirs);

    let size = children.iter().map(|c| c.size).sum();
    let n_files = children.iter().map(|c| c.n_files).sum();
    ScanEntry {
        name,
        is_dir: true,
        size,
        n_files,
        children,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::File;
    use std::io::Write;

    // Sizes are whole 4 KiB blocks so that apparent and allocated sizes agree,
    // and the same totals hold on every platform.
    fn build_fixture(root: &Path) {
        fs::create_dir_all(root.join("sub").join("inner")).unwrap();
        File::create(root.join("a.txt"))
            .unwrap()
            .write_all(&[0u8; 4096])
            .unwrap();
        File::create(root.join("sub").join("b.txt"))
            .unwrap()
            .write_all(&[0u8; 12288])
            .unwrap();
        File::create(root.join("sub").join("inner").join("c.txt"))
            .unwrap()
            .write_all(&[0u8; 8192])
            .unwrap();
    }

    fn fixture_root(tag: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!("rustree_test_{tag}_{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        build_fixture(&root);
        root
    }

    fn child_by_name(tree: &Tree, parent: usize, name: &str) -> usize {
        *tree.nodes[parent]
            .children
            .iter()
            .find(|&&c| tree.nodes[c].name == name)
            .unwrap()
    }

    #[test]
    fn scan_aggregates_sizes() {
        let root = fixture_root("scan");
        let progress = ScanProgress::default();
        let tree = scan(root.clone(), &progress);

        assert_eq!(tree.nodes[tree.root].size, 24576);
        assert_eq!(tree.nodes[tree.root].n_files, 3);

        let sub = child_by_name(&tree, tree.root, "sub");
        assert_eq!(tree.nodes[sub].size, 20480);
        assert_eq!(tree.nodes[sub].n_files, 2);

        let inner = child_by_name(&tree, sub, "inner");
        assert_eq!(tree.path_of(inner), root.join("sub").join("inner"));

        fs::remove_dir_all(&root).unwrap();
    }

    /// A junction must appear as a zero-byte node and must not be traversed.
    /// Before this, `continue` dropped it entirely, so a volume mounted under the
    /// scan root was absent from the tree rather than shown as empty.
    #[cfg(windows)]
    #[test]
    fn reparse_point_becomes_zero_byte_node() {
        let root = fixture_root("reparse");
        let link = root.join("link_to_sub");
        let target = root.join("sub");
        let status = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(&link)
            .arg(&target)
            .output();
        // Junctions need no elevation, but skip rather than fail if unavailable.
        let created = status.map(|o| o.status.success()).unwrap_or(false);
        if !created {
            let _ = fs::remove_dir_all(&root);
            return;
        }

        let progress = ScanProgress::default();
        let tree = scan(root.clone(), &progress);
        let link_node = *tree.nodes[tree.root]
            .children
            .iter()
            .find(|&&c| tree.nodes[c].name == "link_to_sub")
            .expect("junction missing from tree");

        assert_eq!(tree.nodes[link_node].size, 0, "junction contributed bytes");
        assert!(
            tree.nodes[link_node].children.is_empty(),
            "junction was traversed"
        );
        // The junction's target must still be counted once, via the real path.
        assert_eq!(tree.nodes[tree.root].size, 24576);

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn remove_propagates_up() {
        let root = fixture_root("remove");
        let progress = ScanProgress::default();
        let mut tree = scan(root.clone(), &progress);

        let sub = child_by_name(&tree, tree.root, "sub");
        let inner = child_by_name(&tree, sub, "inner");
        tree.remove(inner);

        assert_eq!(tree.nodes[sub].size, 12288);
        assert_eq!(tree.nodes[sub].n_files, 1);
        assert_eq!(tree.nodes[tree.root].size, 16384);
        assert_eq!(tree.nodes[tree.root].n_files, 2);
        assert!(tree.is_gone(inner));
        assert!(!tree.is_gone(sub));

        fs::remove_dir_all(&root).unwrap();
    }

    /// A sparse file counts for what it occupies. Before this, a 1 TB Docker
    /// image holding 100 GB made a 1 TB Mac report several TB in use.
    #[cfg(unix)]
    #[test]
    fn sparse_file_counts_allocated_bytes() {
        let root = fixture_root("sparse");
        File::create(root.join("disk.img"))
            .unwrap()
            .set_len(1 << 30)
            .unwrap();

        let progress = ScanProgress::default();
        let tree = scan(root.clone(), &progress);
        let img = child_by_name(&tree, tree.root, "disk.img");
        assert!(
            tree.nodes[img].size < 1 << 20,
            "sparse file counted as {} bytes",
            tree.nodes[img].size
        );

        fs::remove_dir_all(&root).unwrap();
    }

    /// Both names of a hard-linked file appear, but its bytes count once.
    #[cfg(unix)]
    #[test]
    fn hard_link_counts_once() {
        let root = fixture_root("hardlink");
        fs::hard_link(root.join("sub").join("b.txt"), root.join("b_again.txt")).unwrap();

        let progress = ScanProgress::default();
        let tree = scan(root.clone(), &progress);
        assert_eq!(tree.nodes[tree.root].size, 24576);
        assert_eq!(tree.nodes[tree.root].n_files, 4);

        fs::remove_dir_all(&root).unwrap();
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn firmlink_duplicates_only_when_both_paths_are_scanned() {
        let table = "/Users\tUsers\n/System/Library/Caches\tSystem/Library/Caches\n";
        let set = |root: &str| {
            let mut v: Vec<PathBuf> = firmlink_duplicates(table, Path::new(root), Path::new(root))
                .into_iter()
                .collect();
            v.sort();
            v
        };

        assert_eq!(
            set("/"),
            [
                PathBuf::from("/System/Volumes/Data/System/Library/Caches"),
                PathBuf::from("/System/Volumes/Data/Users"),
            ]
        );
        // Only the Caches firmlink has both ends under /System.
        assert_eq!(
            set("/System"),
            [PathBuf::from("/System/Volumes/Data/System/Library/Caches")]
        );
        // Scanning the Data volume directly reaches each directory once.
        assert!(set("/System/Volumes/Data").is_empty());
        assert!(set("/Users").is_empty());

        // Paths are spelled from the root as given, not as canonicalized.
        let dup = firmlink_duplicates(table, Path::new("/x/.."), Path::new("/"));
        assert!(dup.contains(Path::new("/x/../System/Volumes/Data/Users")));
    }
}
