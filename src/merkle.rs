use std::borrow::Cow;
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::chunking::is_indexable_file;
use crate::walker::is_ignore_pattern_warning;
use crate::workspace::index_path_string;

pub(crate) const MAX_INDEXABLE_FILE_BYTES: u64 = 16 * 1024 * 1024;
/// Replaces the metadata hash of a file that vanished before it was indexed.
/// A metadata hash is hexadecimal, so no file on disk has this hash.
const VANISHED_FILE_HASH: &str = "vanished";
/// Replaces the metadata hash of a regular file that may not be read.
const UNREADABLE_FILE_HASH: &str = "unreadable";
/// Replaces the metadata hash of a file if another file had its path when it
/// was indexed.
const REPLACED_FILE_HASH: &str = "replaced";

/// Whether `error` means that this process may not read the regular file at
/// `path`. A contained read that rejects an unsafe path has no OS error code.
/// An ignore file does not count: without its rules, the index would hold the
/// files that it hides.
pub(crate) fn is_unreadable_file(path: &Path, error: &std::io::Error) -> bool {
    error.kind() == std::io::ErrorKind::PermissionDenied
        && error.raw_os_error().is_some()
        && !is_ignore_file(path)
        && fs::symlink_metadata(path).is_ok_and(|metadata| metadata.is_file())
}

fn is_ignore_file(path: &Path) -> bool {
    path.file_name()
        .is_some_and(|name| name == ".gitignore" || name == ".ignore")
}

pub(crate) fn normalized_indexable_content<'a>(path: &Path, bytes: &'a [u8]) -> Cow<'a, [u8]> {
    if !is_indexable_file(path, bytes) || !bytes.windows(2).any(|window| window == b"\r\n") {
        return Cow::Borrowed(bytes);
    }

    let mut normalized = Vec::with_capacity(bytes.len());
    let mut start = 0;
    for (index, window) in bytes.windows(2).enumerate() {
        if window == b"\r\n" {
            normalized.extend_from_slice(&bytes[start..index]);
            start = index + 1;
        }
    }
    normalized.extend_from_slice(&bytes[start..]);
    Cow::Owned(normalized)
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct MerkleSnapshot {
    pub root_hash: String,
    pub files: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MerkleDiff {
    pub added_or_modified: Vec<(PathBuf, bool)>,
    pub deleted: Vec<PathBuf>,
}

/// Identity of one snapshot file's content: size, modification time, and on
/// Unix the inode plus change time. Size and mtime alone can survive an
/// mtime-preserving restore or a same-length overwrite on a coarse-timestamp
/// filesystem; ctime changes on every write and cannot be set by userland, and
/// the inode changes when the file is replaced.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub(crate) struct SnapshotStamp {
    len: u64,
    modified_nanos: u128,
    inode: u64,
    changed_nanos: i128,
}

pub(crate) fn snapshot_stamp(path: &Path) -> Option<SnapshotStamp> {
    let metadata = fs::metadata(path).ok()?;
    let modified_nanos = metadata
        .modified()
        .ok()?
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?
        .as_nanos();
    #[cfg(unix)]
    let (inode, changed_nanos) = {
        use std::os::unix::fs::MetadataExt;
        (
            metadata.ino(),
            i128::from(metadata.ctime()) * 1_000_000_000 + i128::from(metadata.ctime_nsec()),
        )
    };
    #[cfg(not(unix))]
    let (inode, changed_nanos) = (0u64, 0i128);
    Some(SnapshotStamp {
        len: metadata.len(),
        modified_nanos,
        inode,
        changed_nanos,
    })
}

fn verified_stamp_path(path: &Path) -> PathBuf {
    path.with_extension("verified")
}

fn read_verified_stamp(path: &Path) -> Option<SnapshotStamp> {
    let raw = fs::read_to_string(verified_stamp_path(path)).ok()?;
    let mut fields = raw.split_whitespace();
    let stamp = SnapshotStamp {
        len: fields.next()?.parse().ok()?,
        modified_nanos: fields.next()?.parse().ok()?,
        inode: fields.next()?.parse().ok()?,
        changed_nanos: fields.next()?.parse().ok()?,
    };
    fields.next().is_none().then_some(stamp)
}

fn write_verified_stamp(path: &Path, stamp: SnapshotStamp) {
    let sidecar = verified_stamp_path(path);
    let tmp = sidecar.with_extension("verified.tmp");
    let payload = format!(
        "{} {} {} {}\n",
        stamp.len, stamp.modified_nanos, stamp.inode, stamp.changed_nanos
    );
    if fs::write(&tmp, payload).is_ok() {
        let _ = fs::rename(&tmp, &sidecar);
    }
}

impl MerkleSnapshot {
    pub fn empty() -> Self {
        Self {
            root_hash: String::new(),
            files: BTreeMap::new(),
        }
    }

    /// True if the snapshot file exists but cannot be parsed. Such a file makes
    /// an incremental diff impossible (we'd diff against an empty old set, which
    /// re-adds everything but never removes chunks for files deleted before the
    /// corruption), so the caller should force a full rebuild instead.
    ///
    /// Parsing a large snapshot on every health check is expensive (the file
    /// grows with the repository), so a successful parse or save records the
    /// file's size and modification time in a sidecar; while that stamp
    /// matches, the content is known good and the parse is skipped.
    pub fn file_is_corrupt(path: &Path) -> bool {
        let Some(stamp) = snapshot_stamp(path) else {
            // Missing or unreadable (not corrupt content) — let normal IO
            // handling deal.
            return false;
        };
        if read_verified_stamp(path) == Some(stamp) {
            return false;
        }
        match fs::read(path) {
            Ok(data) => {
                let corrupt = serde_json::from_slice::<Self>(&data).is_err();
                if !corrupt {
                    write_verified_stamp(path, stamp);
                }
                corrupt
            }
            Err(_) => false,
        }
    }

    pub fn load(path: &Path) -> Result<Self> {
        if !path.exists() {
            return Ok(Self::empty());
        }
        // Propagate genuine IO errors (permissions, disk) rather than masking
        // them as an empty snapshot. Only *corrupt content* (a truncated/garbage
        // file, typically from a crash mid-write) falls back to empty; that case
        // is also flagged by quick_index_health (file_is_corrupt), which forces
        // a full rebuild that clears orphaned chunks — so we don't wedge
        // incremental indexing forever on every reindex/watcher tick.
        let data = fs::read(path)?;
        match serde_json::from_slice(&data) {
            Ok(snapshot) => Ok(snapshot),
            Err(_) => Ok(Self::empty()),
        }
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        let payload = serde_json::to_vec(self)?;
        // Atomic write: write to a sibling tmp file, then rename.
        // rename() is atomic on POSIX when src and dst are on the same
        // filesystem (guaranteed here since tmp is in the same directory).
        let tmp = path.with_extension("tmp");
        fs::write(&tmp, payload)?;
        fs::rename(&tmp, path)?;
        if let Some(stamp) = snapshot_stamp(path) {
            write_verified_stamp(path, stamp);
        }
        Ok(())
    }

    pub fn build(root: &Path, skip_gitignore: bool) -> Result<Self> {
        Self::build_inner(root, false, skip_gitignore)
    }

    /// Build a snapshot using content-based hashing (reads file contents instead of mtime).
    /// This is slower but produces identical hashes for identical files across worktrees,
    /// enabling correct delta computation when seeding a worktree from a base index.
    pub fn build_content_based(root: &Path, skip_gitignore: bool) -> Result<Self> {
        Self::build_inner(root, true, skip_gitignore)
    }

    pub(crate) fn path_matches_metadata_snapshot(path: &Path, snapshot_hash: &str) -> bool {
        fs::metadata(path).ok().is_some_and(|metadata| {
            metadata.len() <= MAX_INDEXABLE_FILE_BYTES
                && matches_metadata_hash(&metadata, snapshot_hash)
        })
    }

    /// Whether `metadata` of an open file is what the scan recorded for
    /// `rel_path`. A path that the snapshot does not list has no record.
    pub(crate) fn matches_scan(&self, rel_path: &Path, metadata: &fs::Metadata) -> bool {
        self.files
            .get(&index_path_string(rel_path))
            .is_none_or(|hash| matches_metadata_hash(metadata, hash))
    }

    fn build_inner(root: &Path, content_based: bool, skip_gitignore: bool) -> Result<Self> {
        validate_workspace_root(root)?;
        // An incomplete walk cannot establish which old paths were deleted.
        // Keep the first error without adding contention to successful entries.
        // A path that no longer exists is deleted, so the walk skips it. The
        // result is the snapshot of a walk that started a moment later.
        let mut scan_error = OnceLock::new();
        // If skip_gitignore is true, do a fast standard walk first to record which files WOULD have been included properly.
        let unignored_paths = Arc::new(if skip_gitignore {
            let standard_walker = crate::walker::source_walker(root, false);
            let paths = std::sync::Mutex::new(std::collections::HashSet::new());
            let root_owned = root.to_path_buf();
            standard_walker.build_parallel().run(|| {
                let paths_ref = &paths;
                let root_ref = &root_owned;
                let error_ref = &scan_error;
                Box::new(move |entry| {
                    let entry = match entry {
                        Ok(entry) => entry,
                        Err(error)
                            if is_ignore_pattern_warning(&error) || is_vanished_path(&error) =>
                        {
                            return ignore::WalkState::Continue;
                        }
                        Err(error) => {
                            let _ = error_ref.set(anyhow::Error::new(error).context(format!(
                                "failed walking workspace {}",
                                root_ref.display()
                            )));
                            return ignore::WalkState::Quit;
                        }
                    };
                    if entry.file_type().is_some_and(|ft| ft.is_file())
                        && let Ok(rel) = entry.path().strip_prefix(root_ref)
                        && rel.to_str().is_some()
                    {
                        paths_ref.lock().unwrap().insert(index_path_string(rel));
                    }
                    ignore::WalkState::Continue
                })
            });
            if let Some(error) = scan_error.take() {
                return Err(error);
            }
            paths.into_inner().unwrap()
        } else {
            std::collections::HashSet::new()
        });

        let walker = crate::walker::source_walker(root, skip_gitignore);

        let show_progress = crate::indexer::progress_on_terminal();
        let scanned = AtomicUsize::new(0);

        // Each worker thread collects entries into its own buffer with zero
        // lock contention. A FlushGuard wraps the buffer and flushes it into
        // the shared Vec exactly once when the walker drops the per-thread
        // closure (thread exit). This reduces Mutex acquisitions from N (one
        // per file) to T (one per thread, typically 4-8).
        let all_pairs: std::sync::Mutex<Vec<(String, String)>> = std::sync::Mutex::new(Vec::new());
        let root_owned = root.to_path_buf();

        struct FlushGuard<'a> {
            buf: Vec<(String, String)>,
            target: &'a std::sync::Mutex<Vec<(String, String)>>,
        }
        impl Drop for FlushGuard<'_> {
            fn drop(&mut self) {
                if !self.buf.is_empty() {
                    self.target.lock().unwrap().append(&mut self.buf);
                }
            }
        }

        walker.build_parallel().run(|| {
            let root_ref = &root_owned;
            let scanned_ref = &scanned;
            let pairs_ref = &all_pairs;
            let error_ref = &scan_error;
            let unignored_paths_clone = Arc::clone(&unignored_paths);
            let mut guard = FlushGuard {
                buf: Vec::with_capacity(512),
                target: pairs_ref,
            };

            Box::new(move |entry| {
                let fail = |error| {
                    let _ = error_ref.set(error);
                    ignore::WalkState::Quit
                };
                let entry = match entry {
                    Ok(e) => e,
                    Err(error) if is_ignore_pattern_warning(&error) || is_vanished_path(&error) => {
                        return ignore::WalkState::Continue;
                    }
                    Err(error) => {
                        return fail(
                            anyhow::Error::new(error).context(format!(
                                "failed walking workspace {}",
                                root_ref.display()
                            )),
                        );
                    }
                };
                if !entry.file_type().is_some_and(|ft| ft.is_file()) {
                    return ignore::WalkState::Continue;
                }

                let path = entry.path();
                let rel = match path.strip_prefix(root_ref) {
                    Ok(r) => r.to_path_buf(),
                    Err(_) => return ignore::WalkState::Continue,
                };
                // Index keys are UTF-8 strings. A lossy key cannot be reopened,
                // so one such file would otherwise fail the whole index build.
                if rel.to_str().is_none() {
                    tracing::warn!("skipping non-UTF-8 path {}", path.display());
                    return ignore::WalkState::Continue;
                }

                let metadata = fs::metadata(path);
                #[cfg(test)]
                let metadata = test_support::check(test_support::Stage::Scan, path).and(metadata);
                let metadata = match metadata {
                    Ok(m) => m,
                    // The file was deleted after the walker listed it.
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                        return ignore::WalkState::Continue;
                    }
                    Err(error) => {
                        return fail(
                            anyhow::Error::new(error)
                                .context(format!("failed reading metadata for {}", path.display())),
                        );
                    }
                };
                // The walker reports no error for an ignore file that it cannot
                // open, and walks without its rules.
                if is_ignore_file(path)
                    && let Err(error) = fs::File::open(path)
                    && error.kind() != std::io::ErrorKind::NotFound
                {
                    return fail(
                        anyhow::Error::new(error)
                            .context(format!("failed reading source file {}", path.display())),
                    );
                }
                if metadata.len() > MAX_INDEXABLE_FILE_BYTES {
                    return ignore::WalkState::Continue;
                }

                let n = scanned_ref.fetch_add(1, Ordering::Relaxed) + 1;
                if show_progress && n.is_multiple_of(5000) {
                    eprint!("\r\x1b[K  scanning files... {}", n);
                }

                let file_hash = if content_based {
                    let content = match fs::read(path) {
                        Ok(content) => Some(content),
                        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                            return ignore::WalkState::Continue;
                        }
                        Err(error) if is_unreadable_file(path, &error) => None,
                        Err(error) => {
                            return fail(anyhow::Error::new(error).context(format!(
                                "failed reading source file {}",
                                path.display()
                            )));
                        }
                    };
                    content.map_or_else(
                        || UNREADABLE_FILE_HASH.to_string(),
                        |content| {
                            let rel_str = index_path_string(&rel);
                            let content = normalized_indexable_content(path, &content);
                            let mut data = Vec::with_capacity(rel_str.len() + content.len());
                            data.extend_from_slice(rel_str.as_bytes());
                            data.extend_from_slice(content.as_ref());
                            hex::encode(xxhash_rust::xxh3::xxh3_128(&data).to_le_bytes())
                        },
                    )
                } else {
                    metadata_file_hash(&metadata)
                };

                let rel_str = index_path_string(&rel);
                let is_ignored = skip_gitignore && !unignored_paths_clone.contains(&rel_str);
                let final_hash = if is_ignored {
                    format!("{file_hash}-1")
                } else {
                    format!("{file_hash}-0")
                };

                guard.buf.push((rel_str, final_hash));
                ignore::WalkState::Continue
            })
        });

        if show_progress {
            eprint!("\r\x1b[K");
        }
        if let Some(error) = scan_error.into_inner() {
            return Err(error);
        }
        // The walk skips each path that vanished. A root that vanished is not
        // evidence that the files in it were deleted.
        validate_workspace_root(root)?;

        let files: BTreeMap<String, String> = all_pairs.into_inner().unwrap().into_iter().collect();
        let root_hash = root_hash(&files);
        Ok(Self { root_hash, files })
    }

    pub fn diff(&self, newer: &Self) -> MerkleDiff {
        if self.root_hash == newer.root_hash {
            return MerkleDiff::default();
        }

        let mut added_or_modified = Vec::new();
        let mut deleted = Vec::new();
        let mut old = self.files.iter().peekable();
        let mut new = newer.files.iter().peekable();

        while let (Some((old_path, old_hash)), Some((new_path, new_hash))) =
            (old.peek(), new.peek())
        {
            match old_path.cmp(new_path) {
                std::cmp::Ordering::Less => {
                    deleted.push(PathBuf::from(old_path.as_str()));
                    old.next();
                }
                std::cmp::Ordering::Equal => {
                    if old_hash != new_hash {
                        added_or_modified
                            .push((PathBuf::from(new_path.as_str()), new_hash.ends_with("-1")));
                    }
                    old.next();
                    new.next();
                }
                std::cmp::Ordering::Greater => {
                    added_or_modified
                        .push((PathBuf::from(new_path.as_str()), new_hash.ends_with("-1")));
                    new.next();
                }
            }
        }

        for (path, _) in old {
            deleted.push(PathBuf::from(path));
        }
        for (path, hash) in new {
            added_or_modified.push((PathBuf::from(path), hash.ends_with("-1")));
        }

        MerkleDiff {
            added_or_modified,
            deleted,
        }
    }

    /// Refresh a known set of changed files without walking the workspace.
    ///
    /// Returns `None` when a targeted refresh is unsafe and the caller should
    /// fall back to a full snapshot rebuild. Directory changes, new files, and
    /// ignore-rule edits require the full walker to classify affected paths.
    pub fn refresh_paths(
        &self,
        root: &Path,
        rel_paths: &[PathBuf],
        skip_gitignore: bool,
    ) -> Result<Option<(Self, MerkleDiff)>> {
        if skip_gitignore {
            return Ok(None);
        }
        let mut newer = self.clone();
        Ok(newer
            .refresh_paths_in_place(root, rel_paths, skip_gitignore)?
            .map(|diff| (newer, diff)))
    }

    /// Refresh an owned snapshot without cloning its unchanged paths. A full
    /// scan fallback or I/O error leaves the snapshot unchanged.
    pub fn refresh_paths_in_place(
        &mut self,
        root: &Path,
        rel_paths: &[PathBuf],
        skip_gitignore: bool,
    ) -> Result<Option<MerkleDiff>> {
        if skip_gitignore {
            return Ok(None);
        }

        validate_workspace_root(root)?;
        let mut updates = BTreeMap::new();
        for rel_path in rel_paths {
            // Full walks skip non-UTF-8 names; a lossy key could alias a real file.
            if rel_path.to_str().is_none() {
                continue;
            }
            if rel_path.as_os_str().is_empty() || is_ignore_file(rel_path) {
                return Ok(None);
            }

            // A watcher can report a child after its parent was replaced by a
            // symlink. Inspect parents first, without touching link targets.
            let mut path = root.to_path_buf();
            let mut components = rel_path.components().peekable();
            let mut metadata = None;
            while let Some(component) = components.next() {
                path.push(component);
                match fs::symlink_metadata(&path) {
                    Ok(current) if current.file_type().is_symlink() => return Ok(None),
                    Ok(current) if components.peek().is_some() && !current.is_dir() => {
                        return Ok(None);
                    }
                    Ok(current) => metadata = Some(current),
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                        metadata = None;
                        break;
                    }
                    Err(error) => {
                        return Err(error).with_context(|| {
                            format!("failed reading metadata for {}", path.display())
                        });
                    }
                }
            }

            let key = index_path_string(rel_path);
            let next_hash = match metadata {
                Some(metadata)
                    if metadata.is_file() && metadata.len() <= MAX_INDEXABLE_FILE_BYTES =>
                {
                    let is_ignored = self
                        .files
                        .get(&key)
                        .is_some_and(|hash| hash.ends_with("-1"));
                    Some(format!(
                        "{}-{}",
                        metadata_file_hash(&metadata),
                        u8::from(is_ignored)
                    ))
                }
                Some(metadata) if metadata.is_dir() => return Ok(None),
                _ => None,
            };

            match next_hash {
                Some(hash) => {
                    // New files must pass through the full ignore-aware walker.
                    // Existing files already have a visibility classification
                    // in this snapshot, so metadata-only refresh is safe.
                    if !self.files.contains_key(&key) {
                        return Ok(None);
                    }
                    updates.insert(key, Some(hash));
                }
                None => {
                    let dir_prefix = format!("{key}/");
                    if self
                        .files
                        .range(dir_prefix.clone()..)
                        .next()
                        .is_some_and(|(existing, _)| existing.starts_with(&dir_prefix))
                    {
                        return Ok(None);
                    }
                    updates.insert(key, None);
                }
            }
        }

        let mut diff = MerkleDiff::default();
        for (key, next_hash) in updates {
            match next_hash {
                Some(hash) if self.files.get(&key) != Some(&hash) => {
                    diff.added_or_modified
                        .push((PathBuf::from(&key), hash.ends_with("-1")));
                    self.files.insert(key, hash);
                }
                None if self.files.remove(&key).is_some() => diff.deleted.push(PathBuf::from(key)),
                _ => {}
            }
        }
        if !diff.added_or_modified.is_empty() || !diff.deleted.is_empty() {
            self.root_hash = root_hash(&self.files);
        }
        Ok(Some(diff))
    }

    /// Records that `rel_paths` vanished after this snapshot listed them, so
    /// the index holds no chunks for them.
    ///
    /// Each entry stays: if the path is still missing, the next run handles
    /// it as an ordinary deletion. The new hash matches no file: if the file
    /// returned with the same metadata, the next run indexes it again.
    pub(crate) fn mark_vanished(&mut self, rel_paths: &[PathBuf]) {
        self.replace_hashes(rel_paths, VANISHED_FILE_HASH);
    }

    /// Records that the index holds the content of other files for `rel_paths`.
    ///
    /// A file that another one replaced after the scan can return with the
    /// metadata that the scan recorded, as when a directory is renamed away
    /// and back. The new hash matches no file, so the next run reads it again.
    pub(crate) fn mark_replaced(&mut self, rel_paths: &[PathBuf]) {
        self.replace_hashes(rel_paths, REPLACED_FILE_HASH);
    }

    /// Records that `rel_paths` may not be read. The index keeps the chunks
    /// that it has for them, and the next run reads them again.
    pub(crate) fn mark_unreadable(&mut self, rel_paths: &[PathBuf]) {
        self.replace_hashes(rel_paths, UNREADABLE_FILE_HASH);
    }

    fn replace_hashes(&mut self, rel_paths: &[PathBuf], new_hash: &str) {
        if rel_paths.is_empty() {
            return;
        }
        for rel_path in rel_paths {
            if let Some(hash) = self.files.get_mut(&index_path_string(rel_path)) {
                *hash = format!("{new_hash}-{}", u8::from(hash.ends_with("-1")));
            }
        }
        self.root_hash = root_hash(&self.files);
    }

    /// Marks and returns the files that `older` records as unreadable and that
    /// still may not be read, so that they do not make every run an update.
    pub(crate) fn keep_unreadable(&mut self, older: &Self, root: &Path) -> Vec<PathBuf> {
        let unreadable = older
            .files
            .iter()
            .filter(|(path, hash)| {
                hash.starts_with(UNREADABLE_FILE_HASH) && self.files.contains_key(*path)
            })
            .map(|(path, _)| PathBuf::from(path))
            .filter(|path| {
                crate::workspace_file::open(root, path)
                    .is_err_and(|error| is_unreadable_file(&root.join(path), &error))
            })
            .collect::<Vec<_>>();
        self.mark_unreadable(&unreadable);
        unreadable
    }
}

/// True if the walker failed because a path no longer exists, such as a
/// directory removed after its parent listed it.
fn is_vanished_path(error: &ignore::Error) -> bool {
    error
        .io_error()
        .is_some_and(|error| error.kind() == std::io::ErrorKind::NotFound)
}

fn validate_workspace_root(root: &Path) -> Result<()> {
    // A missing workspace is not evidence that its individual files were
    // deleted. Follow an explicit root symlink, as the full walker does.
    let metadata = fs::metadata(root)
        .with_context(|| format!("failed reading workspace root {}", root.display()))?;
    anyhow::ensure!(
        metadata.is_dir(),
        "workspace root {} is not a directory",
        root.display()
    );
    Ok(())
}

fn matches_metadata_hash(metadata: &fs::Metadata, snapshot_hash: &str) -> bool {
    snapshot_hash
        .strip_suffix("-0")
        .or_else(|| snapshot_hash.strip_suffix("-1"))
        .is_some_and(|expected_hash| metadata_file_hash(metadata) == expected_hash)
}

pub(crate) fn metadata_file_hash(metadata: &fs::Metadata) -> String {
    // The relative path is already the map key and participates in root_hash(),
    // so the per-file value only needs metadata.
    let mut data = [0_u8; 40];
    let mut len = 0;
    data[len..len + 8].copy_from_slice(&metadata.len().to_le_bytes());
    len += 8;
    if let Ok(mtime) = metadata.modified()
        && let Ok(duration) = mtime.duration_since(std::time::UNIX_EPOCH)
    {
        data[len..len + 16].copy_from_slice(&duration.as_nanos().to_le_bytes());
        len += 16;
    }
    // On macOS and Linux, ctime changes when contents or inode metadata change
    // even when a caller restores mtime.
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        data[len..len + 8].copy_from_slice(&metadata.ctime().to_le_bytes());
        data[len + 8..len + 16].copy_from_slice(&metadata.ctime_nsec().to_le_bytes());
        len += 16;
    }
    hex::encode(xxhash_rust::xxh3::xxh3_128(&data[..len]).to_le_bytes())
}

/// Hashes every path and file hash. `diff` treats equal root hashes as "no
/// change", so two different maps must not give the hasher the same bytes. A
/// path cannot contain a NUL byte, and neither can a hash.
fn root_hash(files: &BTreeMap<String, String>) -> String {
    let mut hasher = xxhash_rust::xxh3::Xxh3::new();
    for (path, hash) in files {
        hasher.update(path.as_bytes());
        hasher.update(&[0]);
        hasher.update(hash.as_bytes());
        hasher.update(&[0]);
    }
    hex::encode(hasher.digest128().to_le_bytes())
}

/// Reports chosen source files as deleted, or their read as failed, at one
/// stage of an index run. A concurrent `git checkout` deletes listed files too.
#[cfg(test)]
pub(crate) mod test_support {
    use std::collections::HashMap;
    use std::io::ErrorKind;
    use std::path::{Path, PathBuf};
    use std::sync::{LazyLock, Mutex};

    #[derive(Clone, Copy, Eq, Hash, PartialEq)]
    pub(crate) enum Stage {
        /// The snapshot walk reads the metadata of a listed file.
        Scan,
        /// The indexer reads the content of a file that the snapshot lists.
        Index,
    }

    static FAILURES: LazyLock<Mutex<HashMap<(Stage, PathBuf), ErrorKind>>> =
        LazyLock::new(|| Mutex::new(HashMap::new()));

    type Action = Box<dyn FnOnce() + Send>;

    static ACTIONS: LazyLock<Mutex<HashMap<(Stage, PathBuf), Action>>> =
        LazyLock::new(|| Mutex::new(HashMap::new()));

    /// Runs `action` once, when a run reaches `stage` for `path`.
    #[cfg(unix)]
    pub(crate) fn once(stage: Stage, path: &Path, action: impl FnOnce() + Send + 'static) {
        let action: Action = Box::new(action);
        let previous = ACTIONS
            .lock()
            .unwrap()
            .insert((stage, path.to_path_buf()), action);
        assert!(previous.is_none());
    }

    pub(crate) struct FailingFile(Stage, PathBuf);

    impl Drop for FailingFile {
        fn drop(&mut self) {
            FAILURES.lock().unwrap().remove(&(self.0, self.1.clone()));
        }
    }

    pub(crate) fn fail(stage: Stage, path: &Path, kind: ErrorKind) -> FailingFile {
        let previous = FAILURES
            .lock()
            .unwrap()
            .insert((stage, path.to_path_buf()), kind);
        assert!(previous.is_none());
        FailingFile(stage, path.to_path_buf())
    }

    pub(crate) fn vanish(stage: Stage, path: &Path) -> FailingFile {
        fail(stage, path, ErrorKind::NotFound)
    }

    pub(crate) fn check(stage: Stage, path: &Path) -> std::io::Result<()> {
        let action = ACTIONS.lock().unwrap().remove(&(stage, path.to_path_buf()));
        if let Some(action) = action {
            action();
        }
        match FAILURES.lock().unwrap().get(&(stage, path.to_path_buf())) {
            Some(kind) => Err((*kind).into()),
            None => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use tempfile::tempdir;

    use super::*;

    #[cfg(unix)]
    struct RestorePermissions(PathBuf, fs::Permissions);

    #[cfg(unix)]
    impl RestorePermissions {
        fn revoke(path: &Path) -> Self {
            use std::os::unix::fs::PermissionsExt;
            let restore = Self(
                path.to_path_buf(),
                fs::metadata(path).unwrap().permissions(),
            );
            fs::set_permissions(path, fs::Permissions::from_mode(0o000)).unwrap();
            restore
        }
    }

    #[cfg(unix)]
    impl Drop for RestorePermissions {
        fn drop(&mut self) {
            fs::set_permissions(&self.0, self.1.clone()).unwrap();
        }
    }

    #[test]
    fn unavailable_root_is_not_a_complete_snapshot() {
        let dir = tempdir().unwrap();
        fs::write(dir.path().join("file.rs"), "fn not_a_directory() {}\n").unwrap();
        for root in [dir.path().join("missing"), dir.path().join("file.rs")] {
            for content_based in [false, true] {
                for skip_gitignore in [false, true] {
                    assert!(
                        MerkleSnapshot::build_inner(&root, content_based, skip_gitignore).is_err(),
                        "invalid workspace root: {}",
                        root.display()
                    );
                }
            }
        }
    }

    #[test]
    fn unavailable_root_refresh_preserves_original_snapshot() {
        let dir = tempdir().unwrap();
        let root = dir.path().join("workspace");
        fs::create_dir(&root).unwrap();
        fs::write(root.join("kept.rs"), "fn retained() {}\n").unwrap();
        let before = MerkleSnapshot::build(&root, false).unwrap();
        let mut snapshot = before.clone();
        fs::remove_dir_all(&root).unwrap();
        for replace_with_file in [false, true] {
            if replace_with_file {
                fs::write(&root, "not a directory").unwrap();
            }
            assert!(
                snapshot
                    .refresh_paths_in_place(&root, &["kept.rs".into()], false)
                    .is_err()
            );
            assert_eq!(snapshot, before);
        }
    }

    #[test]
    fn malformed_parent_ignore_patterns_preserve_valid_rules() {
        let dir = tempdir().unwrap();
        let root = dir.path().join("workspace");
        fs::create_dir(&root).unwrap();
        fs::write(dir.path().join(".ignore"), "ignored.rs\n[z-a]\n[u-b]\n").unwrap();
        fs::write(root.join("visible.rs"), "fn visible() {}\n").unwrap();
        fs::write(root.join("ignored.rs"), "fn ignored() {}\n").unwrap();

        for content_based in [false, true] {
            for skip_gitignore in [false, true] {
                let snapshot =
                    MerkleSnapshot::build_inner(&root, content_based, skip_gitignore).unwrap();
                assert!(snapshot.files["visible.rs"].ends_with("-0"));
                if skip_gitignore {
                    assert!(snapshot.files["ignored.rs"].ends_with("-1"));
                } else {
                    assert!(!snapshot.files.contains_key("ignored.rs"));
                }
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn explicit_workspace_root_symlink_remains_supported() {
        let dir = tempdir().unwrap();
        let alias = tempdir().unwrap();
        let link = alias.path().join("workspace");
        std::os::unix::fs::symlink(dir.path(), &link).unwrap();
        fs::write(dir.path().join("lib.rs"), "fn original() {}\n").unwrap();
        let mut snapshot = MerkleSnapshot::build(dir.path(), false).unwrap();
        assert_eq!(MerkleSnapshot::build(&link, false).unwrap(), snapshot);

        fs::write(dir.path().join("lib.rs"), "fn updated() {}\n").unwrap();
        snapshot
            .refresh_paths_in_place(&link, &["lib.rs".into()], false)
            .unwrap()
            .unwrap();
        assert_eq!(snapshot, MerkleSnapshot::build(dir.path(), false).unwrap());
    }

    #[cfg(unix)]
    #[test]
    fn unreadable_directory_aborts_snapshot_build() {
        let dir = tempdir().unwrap();
        let locked = dir.path().join("locked");
        fs::create_dir(&locked).unwrap();
        fs::write(locked.join("kept.rs"), "fn retained() {}\n").unwrap();
        fs::write(dir.path().join("other.rs"), "fn other() {}\n").unwrap();
        let _restore = RestorePermissions::revoke(&locked);
        if fs::read_dir(&locked).is_ok() {
            return; // Privileged users can bypass Unix permission bits.
        }
        assert_eq!(
            fs::read_dir(&locked).unwrap_err().kind(),
            std::io::ErrorKind::PermissionDenied
        );
        for content_based in [false, true] {
            for skip_gitignore in [false, true] {
                let error = MerkleSnapshot::build_inner(dir.path(), content_based, skip_gitignore)
                    .unwrap_err();
                assert!(format!("{error:#}").contains("locked"), "{error:#}");
            }
        }
        // Intentional exclusion is still a complete scan. With ignore rules
        // disabled, the second walk must reject that same unreadable directory.
        fs::write(dir.path().join(".ignore"), "locked/\n").unwrap();
        for content_based in [false, true] {
            let snapshot = MerkleSnapshot::build_inner(dir.path(), content_based, false).unwrap();
            assert!(snapshot.files.contains_key("other.rs"));
            assert!(!snapshot.files.contains_key("locked/kept.rs"));
            assert!(MerkleSnapshot::build_inner(dir.path(), content_based, true).is_err());
        }
    }

    #[test]
    fn file_that_vanishes_after_listing_is_skipped() {
        let dir = tempdir().unwrap();
        fs::write(dir.path().join("kept.rs"), "fn retained() {}\n").unwrap();
        fs::write(dir.path().join("gone.rs"), "fn removed() {}\n").unwrap();
        let _vanished =
            test_support::vanish(test_support::Stage::Scan, &dir.path().join("gone.rs"));
        for content_based in [false, true] {
            for skip_gitignore in [false, true] {
                let snapshot =
                    MerkleSnapshot::build_inner(dir.path(), content_based, skip_gitignore).unwrap();
                assert_eq!(snapshot.files.keys().collect::<Vec<_>>(), ["kept.rs"]);
            }
        }
    }

    #[test]
    fn only_a_missing_path_is_a_skippable_walker_error() {
        let walker_error = |kind: std::io::ErrorKind| ignore::Error::WithDepth {
            depth: 1,
            err: Box::new(ignore::Error::WithPath {
                path: PathBuf::from("removed"),
                err: Box::new(ignore::Error::Io(kind.into())),
            }),
        };
        assert!(is_vanished_path(&walker_error(
            std::io::ErrorKind::NotFound
        )));
        assert!(!is_vanished_path(&walker_error(
            std::io::ErrorKind::PermissionDenied
        )));
        assert!(!is_vanished_path(&ignore::Error::Partial(vec![
            walker_error(std::io::ErrorKind::NotFound),
            walker_error(std::io::ErrorKind::PermissionDenied),
        ])));
    }

    #[cfg(unix)]
    #[test]
    fn unreadable_file_matches_no_content_snapshot() {
        let dir = tempdir().unwrap();
        let file = dir.path().join("locked.rs");
        fs::write(&file, "fn locked() {}\n").unwrap();
        fs::write(dir.path().join("kept.rs"), "fn retained() {}\n").unwrap();
        let readable = MerkleSnapshot::build_content_based(dir.path(), false).unwrap();
        let _restore = RestorePermissions::revoke(&file);
        if fs::read(&file).is_ok() {
            return;
        }
        let unreadable = MerkleSnapshot::build_content_based(dir.path(), false).unwrap();
        assert_eq!(unreadable.files["kept.rs"], readable.files["kept.rs"]);
        assert_eq!(unreadable.files["locked.rs"], "unreadable-0");
    }

    #[cfg(unix)]
    #[test]
    fn unreadable_ignore_file_aborts_snapshot_build() {
        for name in [".gitignore", ".ignore"] {
            let dir = tempdir().unwrap();
            fs::create_dir(dir.path().join("nested")).unwrap();
            fs::write(dir.path().join("nested/hidden.rs"), "fn hidden() {}\n").unwrap();
            let rules = dir.path().join("nested").join(name);
            fs::write(&rules, "hidden.rs\n").unwrap();
            let _restore = RestorePermissions::revoke(&rules);
            if fs::read(&rules).is_ok() {
                return; // Privileged users can bypass Unix permission bits.
            }
            for content_based in [false, true] {
                for skip_gitignore in [false, true] {
                    let error =
                        MerkleSnapshot::build_inner(dir.path(), content_based, skip_gitignore)
                            .unwrap_err();
                    assert!(format!("{error:#}").contains(name), "{error:#}");
                }
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn unreadable_path_refresh_preserves_original_snapshot() {
        let dir = tempdir().unwrap();
        let locked = dir.path().join("locked");
        fs::create_dir(&locked).unwrap();
        fs::write(locked.join("kept.rs"), "fn retained() {}\n").unwrap();
        fs::write(dir.path().join("a.rs"), "fn old() {}\n").unwrap();
        fs::write(dir.path().join("b.rs"), "fn removed() {}\n").unwrap();
        let before = MerkleSnapshot::build(dir.path(), false).unwrap();
        let mut snapshot = before.clone();
        fs::write(dir.path().join("a.rs"), "fn updated() {}\n").unwrap();
        fs::remove_file(dir.path().join("b.rs")).unwrap();
        let restore = RestorePermissions::revoke(&locked);
        if fs::symlink_metadata(locked.join("kept.rs")).is_ok() {
            return;
        }
        let paths = ["a.rs".into(), "b.rs".into(), "locked/kept.rs".into()];
        let error = snapshot
            .refresh_paths_in_place(dir.path(), &paths, false)
            .unwrap_err();
        assert_eq!(
            error.downcast_ref::<std::io::Error>().unwrap().kind(),
            std::io::ErrorKind::PermissionDenied
        );
        assert!(format!("{error:#}").contains("locked/kept.rs"));
        assert_eq!(
            snapshot, before,
            "earlier staged changes must not be applied"
        );

        drop(restore);
        let diff = snapshot
            .refresh_paths_in_place(dir.path(), &paths, false)
            .unwrap()
            .unwrap();
        let full = MerkleSnapshot::build(dir.path(), false).unwrap();
        assert_eq!(diff, before.diff(&full));
        assert_eq!(snapshot, full);
    }

    #[cfg(unix)]
    #[test]
    fn targeted_refresh_does_not_probe_unreadable_symlink_targets() {
        let dir = tempdir().unwrap();
        let outside = tempdir().unwrap();
        fs::create_dir(dir.path().join("src")).unwrap();
        fs::write(dir.path().join("src/lib.rs"), "fn original() {}\n").unwrap();
        let before = MerkleSnapshot::build(dir.path(), false).unwrap();
        let mut snapshot = before.clone();
        fs::write(outside.path().join("lib.rs"), "fn external() {}\n").unwrap();
        fs::remove_dir_all(dir.path().join("src")).unwrap();
        std::os::unix::fs::symlink(outside.path(), dir.path().join("src")).unwrap();
        let _restore = RestorePermissions::revoke(outside.path());

        assert!(
            snapshot
                .refresh_paths_in_place(dir.path(), &["src/lib.rs".into()], false)
                .unwrap()
                .is_none()
        );
        assert_eq!(snapshot, before);
        let full = MerkleSnapshot::build(dir.path(), false).unwrap();
        assert_eq!(
            before.diff(&full).deleted,
            vec![PathBuf::from("src/lib.rs")]
        );
    }

    #[test]
    fn rename_to_a_name_with_another_files_hash_changes_the_root_hash() {
        let dir = tempdir().unwrap();
        let root = dir.path();
        fs::create_dir(root.join("d")).unwrap();
        fs::write(root.join("a.rs"), "fn alpha() {}\n").unwrap();
        fs::write(root.join("d/b.rs"), "fn beta() {}\n").unwrap();
        let before = MerkleSnapshot::build(root, false).unwrap();

        // Without a separator, the new path continues the old text: the path
        // and hash of `a.rs`, then the old path of `b.rs`. A directory rename
        // keeps the metadata of the files in the directory.
        let renamed = format!("a.rs{}d", before.files["a.rs"]);
        fs::remove_file(root.join("a.rs")).unwrap();
        fs::rename(root.join("d"), root.join(&renamed)).unwrap();
        let after = MerkleSnapshot::build(root, false).unwrap();

        assert_ne!(before.root_hash, after.root_hash);
        let diff = before.diff(&after);
        assert_eq!(
            diff.deleted,
            vec![PathBuf::from("a.rs"), PathBuf::from("d/b.rs")]
        );
        assert_eq!(
            diff.added_or_modified,
            vec![(PathBuf::from(renamed).join("b.rs"), false)]
        );
    }

    #[test]
    fn streaming_root_hash_matches_contiguous_hash() {
        let files = BTreeMap::from([
            ("README.md".to_string(), "0123456789abcdef".to_string()),
            ("src/lib.rs".to_string(), "fedcba9876543210".to_string()),
            (
                "unicode/ivy-\u{1f33f}.rs".to_string(),
                "00ff00ff".to_string(),
            ),
        ]);
        let contiguous: Vec<u8> = files
            .iter()
            .flat_map(|(path, hash)| {
                let path = path.bytes().chain([0]);
                path.chain(hash.bytes()).chain([0])
            })
            .collect();

        assert_eq!(
            root_hash(&files),
            hex::encode(xxhash_rust::xxh3::xxh3_128(&contiguous).to_le_bytes())
        );
    }

    #[test]
    fn corruption_check_is_memoized_by_verified_stamp() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("merkle_snapshot.json");
        let mut snapshot = MerkleSnapshot::empty();
        snapshot
            .files
            .insert("src/lib.rs".to_string(), "hash-0".to_string());
        snapshot.save(&path).unwrap();

        assert!(
            verified_stamp_path(&path).exists(),
            "save records the stamp"
        );
        assert!(!MerkleSnapshot::file_is_corrupt(&path));

        // Truncate in place: the size changes, so the stamp no longer matches
        // and the content is parsed again.
        let data = fs::read(&path).unwrap();
        fs::write(&path, &data[..data.len() / 2]).unwrap();
        assert!(MerkleSnapshot::file_is_corrupt(&path));

        // Restoring valid content re-verifies and re-records the stamp.
        fs::remove_file(verified_stamp_path(&path)).unwrap();
        fs::write(&path, &data).unwrap();
        assert!(!MerkleSnapshot::file_is_corrupt(&path));
        assert_eq!(read_verified_stamp(&path), snapshot_stamp(&path));

        // A same-length corruption that preserves the mtime (as an
        // mtime-preserving restore would) still invalidates the stamp on Unix
        // because the change time and, after a replace, the inode differ.
        #[cfg(unix)]
        {
            let modified = fs::metadata(&path).unwrap().modified().unwrap();
            let mut garbage = data.clone();
            garbage[0] = b'#';
            let replacement = path.with_extension("replacement");
            fs::write(&replacement, &garbage).unwrap();
            fs::File::open(&replacement)
                .unwrap()
                .set_modified(modified)
                .unwrap();
            fs::rename(&replacement, &path).unwrap();
            assert_eq!(fs::metadata(&path).unwrap().modified().unwrap(), modified);
            assert!(
                MerkleSnapshot::file_is_corrupt(&path),
                "same length and mtime must not bypass validation"
            );
        }
    }

    #[test]
    fn load_corrupt_snapshot_falls_back_to_empty() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("merkle_snapshot.json");
        fs::write(&path, b"{ this is not valid json").unwrap();
        // Must not error (which would wedge incremental indexing forever) —
        // fall back to empty so the next diff does a clean full reindex.
        let snap = MerkleSnapshot::load(&path).unwrap();
        assert!(snap.files.is_empty());
        assert_eq!(snap.root_hash, MerkleSnapshot::empty().root_hash);
    }

    #[test]
    fn merkle_diff_detects_add_modify_delete() {
        let dir = tempdir().unwrap();
        let root = dir.path();

        fs::write(root.join("a.rs"), "fn a() {}\n").unwrap();
        fs::write(root.join("b.py"), "def b():\n    pass\n").unwrap();

        let first = MerkleSnapshot::build(root, false).unwrap();

        fs::remove_file(root.join("a.rs")).unwrap();
        fs::write(root.join("b.py"), "def b():\n    return 1\n").unwrap();
        fs::write(root.join("c.ts"), "export function c() {}\n").unwrap();

        let second = MerkleSnapshot::build(root, false).unwrap();
        let diff = first.diff(&second);

        assert!(diff.deleted.contains(&PathBuf::from("a.rs")));
        assert!(
            diff.added_or_modified
                .contains(&(PathBuf::from("b.py"), false))
        );
        assert!(
            diff.added_or_modified
                .contains(&(PathBuf::from("c.ts"), false))
        );
    }

    #[test]
    fn targeted_refresh_detects_file_modify_delete() {
        let dir = tempdir().unwrap();
        let root = dir.path();
        fs::write(root.join("a.rs"), "fn a() {}\n").unwrap();
        let first = MerkleSnapshot::build(root, false).unwrap();

        fs::write(root.join("a.rs"), "fn a() { println!(\"changed\"); }\n").unwrap();
        let (second, diff) = first
            .refresh_paths(root, &[PathBuf::from("a.rs")], false)
            .unwrap()
            .unwrap();
        assert!(
            diff.added_or_modified
                .contains(&(PathBuf::from("a.rs"), false))
        );

        fs::remove_file(root.join("a.rs")).unwrap();
        let (_, diff) = second
            .refresh_paths(root, &[PathBuf::from("a.rs")], false)
            .unwrap()
            .unwrap();
        assert_eq!(diff.deleted, vec![PathBuf::from("a.rs")]);
    }

    #[test]
    fn targeted_refresh_preserves_existing_visibility_marker() {
        let dir = tempdir().unwrap();
        let root = dir.path();
        fs::write(root.join("a.rs"), "fn a() {}\n").unwrap();
        let mut snapshot = MerkleSnapshot::build(root, false).unwrap();
        let hash = snapshot.files["a.rs"].trim_end_matches("-0").to_string();
        snapshot
            .files
            .insert("a.rs".to_string(), format!("{hash}-1"));
        snapshot.root_hash = root_hash(&snapshot.files);

        fs::write(root.join("a.rs"), "fn a() { println!(\"changed\"); }\n").unwrap();
        let (_, diff) = snapshot
            .refresh_paths(root, &[PathBuf::from("a.rs")], false)
            .unwrap()
            .unwrap();
        assert_eq!(diff.added_or_modified, vec![(PathBuf::from("a.rs"), true)]);
    }

    #[test]
    fn in_place_refresh_matches_full_scan_and_deduplicates_events() {
        let dir = tempdir().unwrap();
        fs::write(dir.path().join("a.rs"), "fn old() {}\n").unwrap();
        fs::write(dir.path().join("b.rs"), "fn removed() {}\n").unwrap();
        let before = MerkleSnapshot::build(dir.path(), false).unwrap();
        let mut snapshot = before.clone();
        fs::write(dir.path().join("a.rs"), "fn updated() {}\n").unwrap();
        fs::remove_file(dir.path().join("b.rs")).unwrap();
        let full = MerkleSnapshot::build(dir.path(), false).unwrap();
        let paths = ["a.rs".into(), "b.rs".into(), "a.rs".into(), "b.rs".into()];
        let diff = snapshot
            .refresh_paths_in_place(dir.path(), &paths, false)
            .unwrap()
            .unwrap();
        assert_eq!(diff, before.diff(&full));
        assert_eq!(snapshot, full);
        assert_eq!(
            snapshot
                .refresh_paths_in_place(dir.path(), &paths, false)
                .unwrap(),
            Some(MerkleDiff::default())
        );
    }

    #[test]
    fn in_place_refresh_fallback_preserves_original_snapshot() {
        let dir = tempdir().unwrap();
        fs::write(dir.path().join("a.rs"), "fn old() {}\n").unwrap();
        let before = MerkleSnapshot::build(dir.path(), false).unwrap();
        let mut snapshot = before.clone();
        fs::write(dir.path().join("a.rs"), "fn updated() {}\n").unwrap();
        fs::write(dir.path().join("new.rs"), "fn added() {}\n").unwrap();
        assert!(
            snapshot
                .refresh_paths_in_place(dir.path(), &["a.rs".into(), "new.rs".into()], false)
                .unwrap()
                .is_none()
        );
        assert_eq!(snapshot, before);
    }

    #[test]
    fn targeted_refresh_falls_back_for_new_file_classification() {
        let dir = tempdir().unwrap();
        let snapshot = MerkleSnapshot::empty();
        fs::write(dir.path().join("new.rs"), "fn new() {}\n").unwrap();

        assert!(
            snapshot
                .refresh_paths(dir.path(), &[PathBuf::from("new.rs")], false)
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn targeted_refresh_falls_back_for_deleted_directory() {
        let dir = tempdir().unwrap();
        fs::create_dir_all(dir.path().join("nested")).unwrap();
        fs::write(dir.path().join("nested/file.rs"), "fn nested() {}\n").unwrap();
        let snapshot = MerkleSnapshot::build(dir.path(), false).unwrap();
        fs::remove_dir_all(dir.path().join("nested")).unwrap();

        assert!(
            snapshot
                .refresh_paths(dir.path(), &[PathBuf::from("nested")], false)
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn targeted_refresh_falls_back_for_ignore_rule_changes() {
        let dir = tempdir().unwrap();
        let snapshot = MerkleSnapshot::empty();
        fs::write(dir.path().join(".gitignore"), "target/\n").unwrap();

        assert!(
            snapshot
                .refresh_paths(dir.path(), &[PathBuf::from(".gitignore")], false)
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn content_based_snapshot_ignores_source_line_ending_style() {
        let left = tempdir().unwrap();
        let right = tempdir().unwrap();
        fs::write(
            left.path().join("lib.rs"),
            "pub fn answer() -> u8 {\n    42\n}\n",
        )
        .unwrap();
        fs::write(
            right.path().join("lib.rs"),
            "pub fn answer() -> u8 {\r\n    42\r\n}\r\n",
        )
        .unwrap();

        assert_eq!(
            MerkleSnapshot::build_content_based(left.path(), false).unwrap(),
            MerkleSnapshot::build_content_based(right.path(), false).unwrap()
        );
    }

    #[test]
    fn snapshot_roundtrip() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("snapshot.json");

        let mut map = BTreeMap::new();
        map.insert("a.rs".to_string(), "hash1".to_string());

        let snapshot = MerkleSnapshot {
            root_hash: "root".to_string(),
            files: map,
        };

        snapshot.save(&path).unwrap();
        let loaded = MerkleSnapshot::load(&path).unwrap();
        assert_eq!(snapshot, loaded);

        let mut f = fs::OpenOptions::new().append(true).open(&path).unwrap();
        f.write_all(b"\n").unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn non_utf8_file_names_are_skipped_without_failing_snapshot() {
        use std::os::unix::ffi::OsStrExt;

        let dir = tempdir().unwrap();
        let root = dir.path();
        fs::write(root.join("valid.rs"), "fn valid() {}\n").unwrap();
        let invalid = root.join(std::ffi::OsStr::from_bytes(b"invalid\xff.rs"));
        if fs::write(&invalid, "fn invalid() {}\n").is_err() {
            // Some filesystems, such as APFS, reject non-UTF-8 names.
            return;
        }

        for snapshot in [
            MerkleSnapshot::build(root, false).unwrap(),
            MerkleSnapshot::build_content_based(root, false).unwrap(),
        ] {
            assert_eq!(snapshot.files.keys().collect::<Vec<_>>(), vec!["valid.rs"]);
        }
    }

    #[cfg(unix)]
    #[test]
    fn non_utf8_path_does_not_hide_ignored_utf8_collision() {
        use std::os::unix::ffi::OsStrExt;

        let dir = tempdir().unwrap();
        let root = dir.path();
        let invalid_name = b"collision\xff.rs";
        let invalid = root.join(std::ffi::OsStr::from_bytes(invalid_name));
        if fs::write(&invalid, "fn invalid() {}\n").is_err() {
            return;
        }

        let lossy_name = String::from_utf8_lossy(invalid_name).into_owned();
        fs::write(root.join(&lossy_name), "fn ignored() {}\n").unwrap();
        fs::write(root.join(".ignore"), format!("{lossy_name}\n")).unwrap();

        for content_based in [false, true] {
            let snapshot = MerkleSnapshot::build_inner(root, content_based, true).unwrap();
            assert!(snapshot.files[&lossy_name].ends_with("-1"));
        }
    }

    #[test]
    fn medium_txt_files_are_included_in_snapshot() {
        let dir = tempdir().unwrap();
        let root = dir.path();
        let content = "lorem ipsum dolor sit amet\n".repeat(160_000);

        fs::write(root.join("shakespeare.txt"), content).unwrap();

        let snapshot = MerkleSnapshot::build(root, false).unwrap();
        assert!(snapshot.files.contains_key("shakespeare.txt"));
    }

    #[test]
    fn unknown_text_files_are_included_in_snapshot() {
        let dir = tempdir().unwrap();
        let root = dir.path();

        fs::write(
            root.join("notes.custom"),
            "plain text in custom extension\n",
        )
        .unwrap();
        // Binary files are included in the Merkle snapshot for change detection.
        // Actual binary filtering happens at chunking time, not scan time.
        fs::write(root.join("blob.custom"), b"\x89PNG\r\n\x1a\n\0\0\0IHDR").unwrap();

        let snapshot = MerkleSnapshot::build(root, false).unwrap();
        assert!(snapshot.files.contains_key("notes.custom"));
        assert!(snapshot.files.contains_key("blob.custom"));
    }

    #[test]
    fn dot_git_directory_is_excluded_but_other_hidden_files_are_included() {
        let dir = tempdir().unwrap();
        let root = dir.path();

        // Simulate a .git directory with objects
        fs::create_dir_all(root.join(".git/objects")).unwrap();
        fs::write(root.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
        fs::write(
            root.join(".git/objects/pack.idx"),
            "fake pack index content\n",
        )
        .unwrap();

        // Regular hidden files that SHOULD be indexed
        fs::write(root.join(".env"), "DATABASE_URL=postgres://localhost\n").unwrap();
        fs::write(root.join(".eslintrc.json"), "{}\n").unwrap();

        // Normal source file
        fs::write(root.join("main.rs"), "fn main() {}\n").unwrap();

        let snapshot = MerkleSnapshot::build(root, false).unwrap();

        // .git contents must be excluded
        assert!(!snapshot.files.contains_key(".git/HEAD"));
        assert!(!snapshot.files.contains_key(".git/objects/pack.idx"));
        assert!(
            snapshot.files.keys().all(|k| !k.starts_with(".git/")),
            "no file under .git/ should be indexed"
        );

        // Other hidden files and normal files must be included
        assert!(snapshot.files.contains_key(".env"));
        assert!(snapshot.files.contains_key(".eslintrc.json"));
        assert!(snapshot.files.contains_key("main.rs"));
    }
}
