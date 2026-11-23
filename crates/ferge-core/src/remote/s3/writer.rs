//! Writing an object: in one request if it is small, else as a multipart
//! upload, several parts at a time. An upload that is dropped unfinished is
//! aborted, unless the writer was asked to keep it to go on with later
//! ([`FileWriter::keep_unfinished`]).

use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::Ordering;
use std::time::SystemTime;

use async_trait::async_trait;
use bytes::{Bytes, BytesMut};
use futures::stream::FuturesUnordered;
use futures::{FutureExt as _, StreamExt as _};
use opendal::options::WriteOptions;
use tokio::task::JoinHandle;

use super::multipart::{Completion, Object, Part};
use super::{Bucket, MTIME, S3Remote, format_mtime, is_not_implemented, object_error, uploads};
use crate::error::{Error, Result};
use crate::path::RemotePath;
use crate::remote::FileWriter;

/// The most parts an upload may have.
const MAX_PARTS: u64 = 10_000;

/// Parts of this size at most, so that a part's data fits in memory.
const MAX_PART_SIZE: u64 = 512 * 1024 * 1024;

/// The bytes of parts under way at once, at most (one part, if larger).
const IN_FLIGHT_BYTES: u64 = 128 * 1024 * 1024;

/// The part size for a file of `size` bytes: `default`, or larger so that
/// the file fits into the parts S3 allows, with room to spare for a file
/// that grows; whole MiB.
fn part_size_for(default: u64, size: u64) -> u64 {
    let needed = size.div_ceil(MAX_PARTS - 1_000);
    let mib = 1024 * 1024;
    default.max(needed.div_ceil(mib) * mib).min(MAX_PART_SIZE)
}

pub(super) struct S3Writer {
    remote: S3Remote,
    bucket: Bucket,
    bucket_name: String,
    key: String,
    path: RemotePath,
    replace: bool,
    modified: Option<SystemTime>,
    /// Leave an unfinished upload on the server when dropped.
    keep: bool,
    part_size: u64,
    /// Data not yet sent as a part.
    buffer: BytesMut,
    /// The multipart upload, once there is one.
    upload: Option<String>,
    next_part: u32,
    in_flight: FuturesUnordered<JoinHandle<Result<(u32, String)>>>,
    /// The parts on the server, with their ETags.
    done: BTreeMap<u32, String>,
    /// Bytes from the start that an earlier writer left (when resuming).
    base: u64,
    /// Bytes handed to [`FileWriter::write`].
    written: u64,
    finished: bool,
}

impl S3Writer {
    pub(super) fn new(
        remote: S3Remote,
        bucket: Bucket,
        bucket_name: String,
        key: String,
        path: RemotePath,
        replace: bool,
    ) -> Self {
        let part_size = remote.inner.options.part_size as u64;
        Self {
            remote,
            bucket,
            bucket_name,
            key,
            path,
            replace,
            modified: None,
            keep: false,
            part_size,
            buffer: BytesMut::new(),
            upload: None,
            next_part: 1,
            in_flight: FuturesUnordered::new(),
            done: BTreeMap::new(),
            base: 0,
            written: 0,
            finished: false,
        }
    }

    /// Goes on with `upload`, keeping its first `offset` bytes, which
    /// `parts` (all of the upload's part size) hold.
    pub(super) fn resumed(mut self, upload: &uploads::Upload, parts: &[Part], offset: u64) -> Self {
        self.part_size = upload.part_size;
        self.upload = Some(upload.id.clone());
        for part in parts {
            self.done.insert(part.number, part.etag.clone());
        }
        self.next_part = u32::try_from(parts.len())
            .unwrap_or(u32::MAX)
            .saturating_add(1);
        self.base = offset;
        self
    }

    fn object(&self) -> Object {
        self.remote.object(&self.bucket, &self.key, &self.path)
    }

    /// Parts under way at once: as configured, fewer for large parts, so
    /// that a file holds at most about 128 MiB in memory.
    fn parallel(&self) -> usize {
        let fit = usize::try_from(IN_FLIGHT_BYTES / self.part_size.max(1)).unwrap_or(1);
        self.remote.inner.options.parallel_parts.min(fit).max(1)
    }

    /// Whether the end asks for `If-None-Match: *`.
    fn new_only(&self) -> bool {
        !self.replace && self.remote.inner.conditional_writes.load(Ordering::Relaxed)
    }

    fn metadata_headers(&self) -> Vec<(&'static str, String)> {
        self.modified
            .and_then(format_mtime)
            .map(|mtime| vec![("x-amz-meta-mtime", mtime)])
            .unwrap_or_default()
    }

    /// Sends `data` as the next part, starting the upload first if need be,
    /// and waits while as many parts as allowed are under way.
    async fn send_part(&mut self, data: Bytes) -> Result<()> {
        let id = if let Some(id) = &self.upload {
            id.clone()
        } else {
            let id = self.object().create(&self.metadata_headers()).await?;
            uploads::started(uploads::Upload {
                server: self.remote.server(),
                bucket: self.bucket_name.clone(),
                key: self.key.clone(),
                id: id.clone(),
                part_size: self.part_size,
                discard: false,
            });
            self.upload = Some(id.clone());
            id
        };
        let number = self.next_part;
        self.next_part += 1;
        let object = self.object();
        self.in_flight.push(tokio::spawn(async move {
            let etag = object.upload_part(&id, number, data).await?;
            Ok((number, etag))
        }));
        while self.in_flight.len() >= self.parallel() {
            self.collect_one().await?;
        }
        Ok(())
    }

    /// Waits for one part under way.
    async fn collect_one(&mut self) -> Result<()> {
        let finished = self.in_flight.next().await;
        self.settle(finished)
    }

    /// Takes in the parts that are done by now, without waiting, so that
    /// [`FileWriter::confirmed`] is up to date.
    fn collect_done(&mut self) -> Result<()> {
        while let Some(finished) = self.in_flight.next().now_or_never().flatten() {
            self.settle(Some(finished))?;
        }
        Ok(())
    }

    fn settle(
        &mut self,
        finished: Option<std::result::Result<Result<(u32, String)>, tokio::task::JoinError>>,
    ) -> Result<()> {
        match finished {
            Some(Ok(Ok((number, etag)))) => {
                self.done.insert(number, etag);
                Ok(())
            }
            Some(Ok(Err(error))) => Err(error),
            Some(Err(_)) => Err(Error::Disconnected),
            None => Ok(()),
        }
    }

    /// Writes a small file in one request.
    async fn put_whole(&mut self) -> Result<()> {
        let data = std::mem::take(&mut self.buffer).freeze();
        let conditional = self.new_only();
        let mut options = WriteOptions {
            if_not_exists: conditional,
            ..WriteOptions::default()
        };
        if let Some(mtime) = self.modified.and_then(format_mtime) {
            options.user_metadata = Some(HashMap::from([(MTIME.to_owned(), mtime)]));
        }
        let operator = &self.bucket.operator;
        match operator
            .write_options(&self.key, data.clone(), options)
            .await
        {
            Ok(_) => Ok(()),
            Err(error) if conditional && is_not_implemented(&error) => {
                tracing::debug!(path = %self.path, %error, "the server does not take If-None-Match");
                self.remote
                    .inner
                    .conditional_writes
                    .store(false, Ordering::Relaxed);
                // Checked here instead, then written without the condition.
                self.remote
                    .ensure_absent(&self.path, &self.bucket, &self.key)
                    .await?;
                let mut options = WriteOptions::default();
                if let Some(mtime) = self.modified.and_then(format_mtime) {
                    options.user_metadata = Some(HashMap::from([(MTIME.to_owned(), mtime)]));
                }
                operator
                    .write_options(&self.key, data, options)
                    .await
                    .map(drop)
                    .map_err(|error| object_error(&self.path, &error))
            }
            Err(error) => Err(object_error(&self.path, &error)),
        }
    }

    /// Completes the multipart upload `id` from all its parts.
    async fn complete(&mut self, id: &str) -> Result<()> {
        let parts: Vec<(u32, String)> = (1..self.next_part)
            .map(|number| {
                self.done
                    .get(&number)
                    .map(|etag| (number, etag.clone()))
                    .ok_or(Error::Disconnected)
            })
            .collect::<Result<_>>()?;
        if !self.replace {
            // A large file takes a while: what appeared meanwhile must not
            // be replaced, also where the server ignores `If-None-Match`.
            let (file, folder) = futures::join!(
                self.remote
                    .ensure_absent(&self.path, &self.bucket, &self.key),
                self.remote
                    .folder_exists(&self.path, &self.bucket, &self.key)
            );
            file?;
            if folder? {
                return Err(Error::AlreadyExists {
                    path: self.path.clone(),
                });
            }
        }
        let object = self.object();
        let new_only = self.new_only();
        match object.complete(id, &parts, new_only).await? {
            Completion::Done => Ok(()),
            Completion::Exists => Err(Error::AlreadyExists {
                path: self.path.clone(),
            }),
            Completion::ConditionUnknown => {
                self.remote
                    .inner
                    .conditional_writes
                    .store(false, Ordering::Relaxed);
                self.remote
                    .ensure_absent(&self.path, &self.bucket, &self.key)
                    .await?;
                match object.complete(id, &parts, false).await? {
                    Completion::Done => Ok(()),
                    _ => Err(Error::Remote {
                        path: self.path.clone(),
                        message: "the server did not complete the upload".into(),
                    }),
                }
            }
        }
    }

    /// Gives the upload up for good: aborts it, now or once the server can
    /// be reached.
    fn give_up(&mut self) {
        let Some(id) = self.upload.take() else {
            return;
        };
        for part in &self.in_flight {
            part.abort();
        }
        uploads::give_up(
            &self.remote.server(),
            &self.bucket_name,
            &self.key,
            Some(&id),
        );
        let object = self.object();
        let abort = async move {
            match super::abort_fully(&object, &id).await {
                Ok(()) => uploads::ended(&id),
                Err(error) => {
                    tracing::debug!(path = %object.path, %error, "could not abort the S3 upload yet");
                }
            }
        };
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            runtime.spawn(abort);
        }
    }
}

impl std::fmt::Debug for S3Writer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("S3Writer")
            .field("path", &self.path)
            .field("upload", &self.upload)
            .field("written", &self.written)
            .finish_non_exhaustive()
    }
}

impl Drop for S3Writer {
    fn drop(&mut self) {
        if self.finished || self.keep {
            // Kept: parts under way go on in the background, and the
            // upload is recorded to go on with.
            return;
        }
        self.give_up();
    }
}

#[async_trait]
impl FileWriter for S3Writer {
    async fn write(&mut self, data: Bytes) -> Result<()> {
        self.written += data.len() as u64;
        self.buffer.extend_from_slice(&data);
        let part_size = usize::try_from(self.part_size).unwrap_or(usize::MAX);
        while self.buffer.len() >= part_size {
            let part = self.buffer.split_to(part_size).freeze();
            self.send_part(part).await?;
        }
        self.collect_done()
    }

    /// The bytes in the parts on the server, without a gap from the start.
    fn confirmed(&self) -> u64 {
        let complete = (1..self.next_part)
            .take_while(|number| self.done.contains_key(number))
            .count() as u64;
        complete * self.part_size
    }

    fn keep_modified(&mut self, time: SystemTime) {
        self.modified = Some(time);
    }

    fn keep_unfinished(&mut self) {
        self.keep = true;
    }

    fn expect_size(&mut self, size: u64) {
        if self.upload.is_none() {
            self.part_size = part_size_for(self.part_size, size);
        }
    }

    async fn finish(mut self: Box<Self>) -> Result<u64> {
        let length = self.base + self.written;
        let Some(id) = self.upload.clone() else {
            self.put_whole().await?;
            self.finished = true;
            return Ok(length);
        };
        if !self.buffer.is_empty() || self.next_part == 1 {
            let last = std::mem::take(&mut self.buffer).freeze();
            self.send_part(last).await?;
        }
        while !self.in_flight.is_empty() {
            self.collect_one().await?;
        }
        match self.complete(&id).await {
            Ok(()) => {
                uploads::ended(&id);
                self.upload = None;
                self.finished = true;
                Ok(length)
            }
            // Lost on the way: kept or given up when dropped, as asked.
            Err(error) if error.is_connection_lost() => Err(error),
            Err(error) => {
                self.give_up();
                Err(error)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parts_grow_with_the_file() {
        let mib = 1024 * 1024;
        assert_eq!(part_size_for(16 * mib, 10), 16 * mib);
        assert_eq!(part_size_for(16 * mib, 100 * 1024 * mib), 16 * mib);
        // 1 TB needs parts of 106 MiB to stay below 9,000 parts.
        let terabyte = 1_000_000_000_000;
        let part = part_size_for(16 * mib, terabyte);
        assert_eq!(part, 106 * mib);
        assert!(terabyte.div_ceil(part) < MAX_PARTS);
        assert_eq!(part_size_for(16 * mib, u64::MAX), MAX_PART_SIZE);
    }
}
