//! Client-driven, chunked download of files from a remote project.
//!
//! The older `DownloadFileByPath` path asks the server to push the whole file
//! as one burst of 1 MiB notifications on the shared RPC connection. That
//! queues the entire file ahead of terminal output on the server and spawns one
//! foreground task per chunk on the client, so downloading a large file stalled
//! every other remote terminal. This path instead pulls one bounded chunk per
//! request, writes it straight to the destination file, and paces between
//! requests while the user is interacting. It is only used when the server
//! advertises `download_chunks_v1` and the connection source allows custom
//! requests; official and older servers keep the legacy push path.

use anyhow::{Context as _, Result};
use gpui::BackgroundExecutor;
use rpc::{AnyProtoClient, network_pacing, network_pacing::TransferPacer, proto};
use smol::io::AsyncWriteExt as _;
use std::{
    cmp::Ordering,
    path::{Path, PathBuf},
    sync::Arc,
    time::Instant,
};

use crate::file_transfer::TransferHandle;
use util::rel_path::RelPath;
use worktree::{FileTransferProgress, WorktreeId};

/// Largest file accepted through the chunked download path. The server enforces
/// the same bound so a client cannot ask it to stream an unbounded file.
pub const MAX_DOWNLOAD_FILE_BYTES: u64 = 4 * 1024 * 1024 * 1024;

/// Number of paths requested per file listing page. The server also bounds the
/// response on its own, so the client can never be handed an unbounded batch.
pub const LIST_WORKTREE_FILES_PAGE_SIZE: usize = 1024;

/// Largest chunk a single request may return. The client asks for much smaller
/// chunks; this only bounds what one response can allocate.
pub const MAX_DOWNLOAD_CHUNK_BYTES: usize = 8 * 1024 * 1024;

const BUNDLE_THRESHOLD: usize = 100;
pub const SMALL_FILE_BYTES: u64 = 256 * 1024;
pub const MAX_BUNDLE_BYTES: usize = 1024 * 1024;
pub const MAX_BUNDLE_FILES: usize = 256;
pub const MAX_BUNDLE_PATH_BYTES: usize = 512 * 1024;

/// One page of a server-side recursive worktree file listing.
pub struct WorktreeFilePage {
    /// Worktree-relative paths, strictly increasing in depth-first order.
    pub paths: Vec<Arc<RelPath>>,
    sizes: Vec<u64>,
    /// Resume point for the next request; `None` completes the listing.
    pub next_cursor: Option<Arc<RelPath>>,
}

/// Lists the next page of regular files below `root` on the server.
///
/// Unlike the legacy `DownloadFileByPath` path this walks the filesystem on the
/// remote host, so directories that the worktree scanner leaves unloaded are
/// still enumerated.
pub(crate) async fn list_files_page(
    client: &AnyProtoClient,
    worktree_id: WorktreeId,
    root: &Arc<RelPath>,
    cursor: Option<&Arc<RelPath>>,
) -> Result<WorktreeFilePage> {
    let response = client
        .request(proto::ListWorktreeFiles {
            worktree_id: worktree_id.to_proto(),
            path: root.as_unix_str().to_owned(),
            cursor: cursor
                .map(|cursor| cursor.as_unix_str().to_owned())
                .unwrap_or_default(),
            max_files: LIST_WORKTREE_FILES_PAGE_SIZE as u32,
        })
        .await?;

    let invalid_data = i18n::t!("0973a57b0db888f7");
    anyhow::ensure!(
        response.paths.len() <= LIST_WORKTREE_FILES_PAGE_SIZE,
        invalid_data
    );

    let mut paths: Vec<Arc<RelPath>> = Vec::with_capacity(response.paths.len());
    let mut previous = cursor.map(|cursor| cursor.as_ref());
    for path in &response.paths {
        let path = RelPath::from_unix_str(path).context(invalid_data)?;
        anyhow::ensure!(
            path != root.as_ref() && path.starts_with(root),
            invalid_data
        );
        if let Some(previous) = previous {
            anyhow::ensure!(
                path.components().cmp(previous.components()) == Ordering::Greater,
                invalid_data
            );
        }
        previous = Some(path);
        paths.push(Arc::from(path));
    }

    let next_cursor = if response.next_cursor.is_empty() {
        None
    } else {
        let next_cursor = RelPath::from_unix_str(&response.next_cursor).context(invalid_data)?;
        // The cursor must be the last path of this page, otherwise paging can
        // loop forever or silently skip files.
        anyhow::ensure!(
            paths
                .last()
                .is_some_and(|path| path.as_unix_str() == next_cursor.as_unix_str()),
            invalid_data
        );
        Some(Arc::from(next_cursor))
    };

    Ok(WorktreeFilePage {
        paths,
        sizes: response.sizes,
        next_cursor,
    })
}

impl WorktreeFilePage {
    fn next_bundle(&self, start: usize, byte_limit: usize) -> Result<(usize, usize)> {
        let mut count = 0;
        let mut bytes = 0;
        let mut path_bytes = 0;
        for (path, &size) in self
            .paths
            .iter()
            .zip(&self.sizes)
            .skip(start)
            .take(MAX_BUNDLE_FILES)
        {
            anyhow::ensure!(size <= SMALL_FILE_BYTES, i18n::t!("1d731895289f313b"));
            // Even when interactive pacing asks for 64 KiB, a single eligible
            // file must fit so the cursor always advances.
            if (count > 0 && bytes + size as usize > byte_limit.min(MAX_BUNDLE_BYTES))
                || path_bytes + path.as_unix_str().len() > MAX_BUNDLE_PATH_BYTES
            {
                break;
            }
            count += 1;
            path_bytes += path.as_unix_str().len();
            bytes += size as usize;
        }
        anyhow::ensure!(count > 0, i18n::t!("0973a57b0db888f7"));
        Ok((count, bytes))
    }
}

#[derive(Default)]
struct FolderStats {
    count: usize,
    largest: u64,
}

impl FolderStats {
    fn add_page(&mut self, page: &WorktreeFilePage) -> Result<()> {
        anyhow::ensure!(
            page.sizes.len() == page.paths.len(),
            i18n::t!("0973a57b0db888f7")
        );
        self.count += page.paths.len();
        self.largest = self
            .largest
            .max(page.sizes.iter().copied().max().unwrap_or_default());
        Ok(())
    }

    fn should_bundle(&self) -> bool {
        self.count > BUNDLE_THRESHOLD && self.largest <= SMALL_FILE_BYTES
    }
}

pub(crate) async fn download_folder(
    client: &AnyProtoClient,
    worktree_id: WorktreeId,
    root: &Arc<RelPath>,
    destination: &Path,
    progress: &TransferHandle,
    executor: &BackgroundExecutor,
) -> Result<()> {
    let mut stats = FolderStats::default();
    let mut cursor = None;
    // Keep a single page for the common case. Larger trees are paged again
    // rather than retaining a second in-memory copy of the entire worktree.
    let mut cached_page = loop {
        progress.folder_status(i18n::t!("f441f41998fa771c", count = stats.count));
        let page = list_files_page(client, worktree_id, root, cursor.as_ref()).await?;
        stats.add_page(&page)?;
        if page.next_cursor.is_none() {
            break cursor.is_none().then_some(page);
        }
        cursor = page.next_cursor;
    };
    let count = stats.count;
    progress.folder_plan(count, stats.should_bundle());
    ensure_directory(destination)?;
    let mut completed = 0;
    let mut pacer = TransferPacer::new();
    cursor = None;
    loop {
        let page = match cached_page.take() {
            Some(page) => page,
            None => list_files_page(client, worktree_id, root, cursor.as_ref()).await?,
        };
        anyhow::ensure!(
            page.sizes.len() == page.paths.len() && completed + page.paths.len() <= count,
            i18n::t!("1d731895289f313b")
        );
        let mut start = 0;
        while let Some(path) = page.paths.get(start) {
            if !stats.should_bundle() {
                progress.folder_status(i18n::t!(
                    "c481815fa4a37f56",
                    completed = completed,
                    count = count
                ));
                let target = folder_target(destination, root, path)?;
                download_in_chunks(client, worktree_id, path, &target, progress, executor).await?;
                start += 1;
                completed += 1;
                progress.progress(FileTransferProgress::Finished);
                continue;
            }
            let plan = pacer.plan_next_chunk(network_pacing::interactive_activity_age());
            let (length, bytes) = page.next_bundle(start, plan.chunk_size)?;
            let paths = &page.paths[start..start + length];
            let sizes = &page.sizes[start..start + length];
            start += length;
            progress.folder_status(i18n::t!(
                "ad4c209bc7deab65",
                completed = completed,
                count = count
            ));
            let request = proto::DownloadBundle {
                worktree_id: worktree_id.to_proto(),
                root: root.as_unix_str().to_owned(),
                paths: paths
                    .iter()
                    .map(|path| path.as_unix_str().to_owned())
                    .collect(),
                sizes: sizes.to_vec(),
            };
            let started = Instant::now();
            let response = client.request(request).await?;
            pacer.observe_round_trip(started.elapsed());
            progress.folder_status(i18n::t!(
                "fb3cf6b835d9eb9f",
                completed = completed,
                count = count
            ));
            let decoded = decode_bundle(&response.content, bytes)?;
            let mut remaining = decoded.as_slice();
            for (path, &size) in paths.iter().zip(sizes) {
                let target = folder_target(destination, root, path)?;
                let (data, rest) = remaining
                    .split_at_checked(size as usize)
                    .context(i18n::t!("0973a57b0db888f7"))?;
                write_download(&target, data)
                    .with_context(|| i18n::t_args!("ca501ea4078e56a6", target.display()))?;
                remaining = rest;
                completed += 1;
                progress.progress(FileTransferProgress::Finished);
                if completed.is_multiple_of(16) {
                    progress.folder_status(i18n::t!(
                        "fb3cf6b835d9eb9f",
                        completed = completed,
                        count = count
                    ));
                }
                smol::future::yield_now().await;
            }
            if completed < count && !plan.delay.is_zero() {
                executor.timer(plan.delay).await;
            }
        }
        cursor = page.next_cursor;
        if cursor.is_none() {
            anyhow::ensure!(completed == count, i18n::t!("1d731895289f313b"));
            return Ok(());
        }
    }
}

fn decode_bundle(content: &[u8], expected: usize) -> Result<Vec<u8>> {
    let invalid = i18n::t!("0973a57b0db888f7");
    anyhow::ensure!(
        expected <= MAX_BUNDLE_BYTES && content.len() <= zstd::zstd_safe::compress_bound(expected),
        invalid
    );
    let decoded = zstd::bulk::decompress(content, expected).context(invalid)?;
    anyhow::ensure!(decoded.len() == expected, invalid);
    Ok(decoded)
}

pub(crate) fn valid_download_name(name: &str) -> bool {
    !name.is_empty()
        && !name.contains(['\\', ':', '\0'])
        && !name.trim_end_matches(' ').ends_with('.')
}

fn ensure_directory(path: &Path) -> Result<()> {
    match std::fs::create_dir(path) {
        Ok(()) => return Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(error) => {
            return Err(error).with_context(|| i18n::t_args!("82f83796064558c7", path.display()));
        }
    }
    let metadata = std::fs::symlink_metadata(path)?;
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt as _;
        // Directory junctions can redirect writes even when they aren't symlinks.
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
        anyhow::ensure!(
            metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0,
            i18n::t!("643725c41f5941f5", path = path.display())
        );
    }
    anyhow::ensure!(
        metadata.file_type().is_dir(),
        i18n::t!("643725c41f5941f5", path = path.display())
    );
    Ok(())
}

fn folder_target(destination: &Path, root: &RelPath, path: &RelPath) -> Result<PathBuf> {
    let invalid = i18n::t!("0973a57b0db888f7");
    let relative = path.strip_prefix(root).ok().context(invalid)?;
    anyhow::ensure!(!relative.is_empty(), invalid);
    let mut target = destination.to_path_buf();
    let mut components = relative.components().peekable();
    while let Some(name) = components.next() {
        anyhow::ensure!(valid_download_name(name), invalid);
        target.push(name);
        if components.peek().is_some() {
            ensure_directory(&target)?;
        }
    }
    Ok(target)
}

fn write_download(target: &Path, data: &[u8]) -> Result<()> {
    use std::io::Write as _;
    let mut file =
        tempfile::NamedTempFile::new_in(target.parent().context(i18n::t!("0973a57b0db888f7"))?)?;
    file.write_all(data)?;
    file.persist(target)?;
    Ok(())
}

#[cfg(test)]
mod folder_tests {
    use super::*;

    #[test]
    fn compression_requires_every_file_to_be_small_across_pages() -> Result<()> {
        let page = |count, size| WorktreeFilePage {
            paths: vec![RelPath::empty_arc(); count],
            sizes: vec![size; count],
            next_cursor: None,
        };
        let mut stats = FolderStats::default();
        assert!(!stats.should_bundle());
        stats.add_page(&page(100, SMALL_FILE_BYTES))?;
        assert!(!stats.should_bundle());
        stats.add_page(&page(1, 0))?;
        assert!(stats.should_bundle());
        stats.add_page(&page(1, SMALL_FILE_BYTES + 1))?;
        assert!(!stats.should_bundle());
        let mut malformed = page(1, 1);
        malformed.sizes.clear();
        assert!(stats.add_page(&malformed).is_err());
        Ok(())
    }

    #[test]
    fn bundle_limits_always_advance_even_when_busy() -> Result<()> {
        let mut page = WorktreeFilePage {
            paths: vec![RelPath::empty_arc(); 300],
            sizes: vec![0; 300],
            next_cursor: None,
        };
        assert_eq!(page.next_bundle(0, MAX_BUNDLE_BYTES)?, (256, 0));
        assert_eq!(page.next_bundle(256, MAX_BUNDLE_BYTES)?, (44, 0));
        page.sizes.fill(SMALL_FILE_BYTES);
        assert_eq!(
            page.next_bundle(0, MAX_BUNDLE_BYTES)?,
            (4, MAX_BUNDLE_BYTES)
        );
        assert_eq!(
            page.next_bundle(0, 64 * 1024)?,
            (1, SMALL_FILE_BYTES as usize)
        );
        page.sizes.fill(SMALL_FILE_BYTES + 1);
        assert!(page.next_bundle(0, MAX_BUNDLE_BYTES).is_err());
        Ok(())
    }

    #[test]
    fn bounded_decode_rejects_bad_frames_and_wrong_lengths() -> Result<()> {
        let frame = zstd::bulk::compress(b"payload", 1)?;
        assert_eq!(decode_bundle(&frame, 7)?, b"payload");
        assert!(decode_bundle(&frame, 6).is_err());
        assert!(decode_bundle(&frame, 8).is_err());
        assert!(decode_bundle(&frame, MAX_BUNDLE_BYTES + 1).is_err());
        assert!(decode_bundle(b"invalid", 7).is_err());
        assert!(decode_bundle(&zstd::bulk::compress(&[], 1)?, 0)?.is_empty());
        Ok(())
    }

    #[test]
    fn directory_target_stays_inside_selection() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let root = RelPath::from_unix_str("src")?;
        for path in ["src", "src2/file", "src/..\\outside", "src/C:/outside"] {
            assert!(folder_target(directory.path(), root, RelPath::from_unix_str(path)?).is_err());
        }
        #[cfg(unix)]
        {
            let outside = tempfile::tempdir()?;
            std::os::unix::fs::symlink(outside.path(), directory.path().join("link"))?;
            assert!(
                folder_target(
                    directory.path(),
                    root,
                    RelPath::from_unix_str("src/link/data")?
                )
                .is_err()
            );
        }
        Ok(())
    }
}

/// Downloads `path` from the remote worktree into `destination_path`.
///
/// The bytes are staged in a sibling temporary file and renamed into place only
/// after the whole file arrived, so a failed or cancelled download never
/// truncates an existing destination file.
pub(crate) async fn download_in_chunks(
    client: &AnyProtoClient,
    worktree_id: WorktreeId,
    path: &Arc<RelPath>,
    destination_path: &Path,
    progress: &TransferHandle,
    executor: &BackgroundExecutor,
) -> Result<()> {
    let staging_path = staging_path(destination_path);
    let mut staging = StagingFile {
        path: staging_path.clone(),
        published: false,
    };
    pull_file_to_staging(client, worktree_id, path, &staging_path, progress, executor).await?;
    publish_staged_file(&staging_path, destination_path).await?;
    staging.published = true;
    Ok(())
}

/// Removes the partial staging file when a download fails or its task is
/// dropped, so a cancelled download cannot leave a hidden file behind.
struct StagingFile {
    path: PathBuf,
    published: bool,
}

impl Drop for StagingFile {
    fn drop(&mut self) {
        if self.published {
            return;
        }
        match std::fs::remove_file(&self.path) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => log::warn!("failed to remove partial download {:?}: {error}", self.path),
        }
    }
}

async fn pull_file_to_staging(
    client: &AnyProtoClient,
    worktree_id: WorktreeId,
    path: &Arc<RelPath>,
    staging_path: &Path,
    progress: &TransferHandle,
    executor: &BackgroundExecutor,
) -> Result<()> {
    if let Some(parent) = staging_path.parent() {
        smol::fs::create_dir_all(parent)
            .await
            .with_context(|| i18n::t_args!("82f83796064558c7", parent.display()))?;
    }
    let path_str = path.as_unix_str().to_owned();
    let mut file = smol::fs::File::create(staging_path)
        .await
        .with_context(|| i18n::t_args!("ca501ea4078e56a6", staging_path.display()))?;

    let invalid_data = i18n::t!("0973a57b0db888f7");
    let mut pacer = TransferPacer::new();
    let mut offset = 0u64;
    let mut expected_size = 0u64;
    let mut expected_mtime = None;

    loop {
        let plan = pacer.plan_next_chunk(network_pacing::interactive_activity_age());
        let started = Instant::now();
        let response = client
            .request(proto::DownloadFileChunk {
                worktree_id: worktree_id.to_proto(),
                path: path_str.clone(),
                offset,
                expected_size,
                expected_mtime,
                max_bytes: plan.chunk_size.min(u32::MAX as usize) as u32,
            })
            .await?;
        pacer.observe_round_trip(started.elapsed());

        let proto_file = response.file.as_ref().context(invalid_data)?;
        anyhow::ensure!(
            proto_file.worktree_id == worktree_id.to_proto() && proto_file.path == path_str,
            invalid_data
        );
        let content = response.content;
        anyhow::ensure!(content.len() <= plan.chunk_size, invalid_data);

        if offset == 0 {
            anyhow::ensure!(
                response.total_size <= MAX_DOWNLOAD_FILE_BYTES,
                i18n::t!("6b0acd8bbf4d83b5")
            );
            expected_size = response.total_size;
            expected_mtime = proto_file.mtime;
            progress.progress(FileTransferProgress::Bytes(0, expected_size));
        } else {
            anyhow::ensure!(
                response.total_size == expected_size && proto_file.mtime == expected_mtime,
                i18n::t!("1d731895289f313b")
            );
        }

        if content.is_empty() {
            // An empty chunk is only valid once the server has sent every byte,
            // which is also how a zero-byte file completes.
            anyhow::ensure!(offset == expected_size, invalid_data);
            break;
        }
        anyhow::ensure!(offset + content.len() as u64 <= expected_size, invalid_data);

        file.write_all(&content)
            .await
            .with_context(|| i18n::t_args!("ca501ea4078e56a6", staging_path.display()))?;
        offset += content.len() as u64;
        progress.progress(FileTransferProgress::Bytes(offset, expected_size));

        if offset == expected_size {
            break;
        }
        if !plan.delay.is_zero() {
            executor.timer(plan.delay).await;
        }
    }

    file.flush()
        .await
        .with_context(|| i18n::t_args!("ca501ea4078e56a6", staging_path.display()))?;
    // Close explicitly so the destination rename cannot race an open handle on
    // platforms that refuse to rename a file that is still open.
    file.close()
        .await
        .with_context(|| i18n::t_args!("ca501ea4078e56a6", staging_path.display()))?;
    Ok(())
}

/// A hidden sibling of the destination, so the final rename stays on the same
/// filesystem and cannot lose the previous file when the download fails.
fn staging_path(destination: &Path) -> PathBuf {
    let file_name = destination
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "download".to_owned());
    destination.with_file_name(format!(
        ".{file_name}.zed-download-{:016x}",
        rand::random::<u64>()
    ))
}

async fn publish_staged_file(staging_path: &Path, destination_path: &Path) -> Result<()> {
    if let Some(parent) = destination_path.parent() {
        smol::fs::create_dir_all(parent)
            .await
            .with_context(|| i18n::t_args!("82f83796064558c7", parent.display()))?;
    }
    smol::fs::rename(staging_path, destination_path)
        .await
        .with_context(|| i18n::t_args!("ca501ea4078e56a6", destination_path.display()))
}
