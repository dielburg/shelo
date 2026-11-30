use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use russh_sftp::client::{rawsession::Limits, RawSftpSession};
use russh_sftp::protocol::{FileAttributes, OpenFlags};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite};
use tokio::task::JoinSet;
use tokio::time::{sleep, timeout};
use tracing::{info, warn};

use super::errors::*;

const UPLOAD_CHUNK_SIZE: usize = 32 * 1024;
// Bound queued data to 512 KiB so requests at the end of the window can still
// complete within the transfer timeout on slower connections.
const UPLOAD_CONCURRENCY: usize = 16;

/// A separate SFTP channel on the existing SSH connection, reused across the
/// files in a transfer. Raw writes allow explicit offsets and concurrent ACKs.
pub(super) struct UploadSession {
    raw: Arc<RawSftpSession>,
    write_limit: u64,
    packet_limit: u64,
}

impl UploadSession {
    pub(super) async fn new<S>(stream: S) -> Result<Self, String>
    where
        S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    {
        let mut raw = RawSftpSession::new(stream);
        raw.set_timeout(SFTP_SESSION_TIMEOUT_SECS).await;
        let version = timeout(SFTP_CONNECT_TIMEOUT, raw.init())
            .await
            .map_err(|_| timeout_msg("Upload SFTP session init"))?
            .map_err(map_sftp_error)?;

        let mut write_limit = 0;
        let mut packet_limit = 0;
        if version
            .extensions
            .get(russh_sftp::extensions::LIMITS)
            .map(String::as_str)
            == Some("1")
        {
            let limits = timeout(SFTP_OP_TIMEOUT, raw.limits())
                .await
                .map_err(|_| timeout_msg("Upload SFTP limits"))?
                .map_err(map_sftp_error)?;
            write_limit = limits.max_write_len;
            packet_limit = limits.max_packet_len;
            raw.set_limits(Arc::new(Limits::from(limits)));
        }
        raw.set_timeout(SFTP_TRANSFER_TIMEOUT.as_secs()).await;

        Ok(Self {
            raw: Arc::new(raw),
            write_limit,
            packet_limit,
        })
    }

    pub(super) async fn upload<R, F>(
        &self,
        mut reader: R,
        remote_path: &str,
        cancel: &AtomicBool,
        mut on_progress: F,
    ) -> Result<(), String>
    where
        R: AsyncRead + Unpin,
        F: FnMut(u64),
    {
        if cancel.load(Ordering::Relaxed) {
            return Err("Transfer cancelled".to_string());
        }

        let handle = timeout(
            SFTP_OP_TIMEOUT,
            self.raw.open(
                remote_path,
                OpenFlags::CREATE | OpenFlags::TRUNCATE | OpenFlags::WRITE,
                FileAttributes::empty(),
            ),
        )
        .await
        .map_err(|_| timeout_msg("Create remote file"))?
        .map_err(map_sftp_error)?
        .handle;

        let started = Instant::now();
        let mut offset = 0;
        let mut confirmed = 0;
        let mut last_reply = started;
        let mut last_report = started;
        let mut max_reply_gap = Duration::ZERO;
        let mut max_write_wait = Duration::ZERO;
        let mut max_read_wait = Duration::ZERO;
        let mut writes = JoinSet::new();
        let result = async {
            let mut chunk_size = UPLOAD_CHUNK_SIZE as u64;
            if self.write_limit > 0 {
                chunk_size = chunk_size.min(self.write_limit);
            }
            if self.packet_limit > 0 {
                // Include the length prefix, type, request ID, handle string,
                // offset and data length. This also works for long handles.
                let overhead = 25 + handle.len() as u64;
                chunk_size = chunk_size.min(self.packet_limit.saturating_sub(overhead));
            }
            if chunk_size == 0 {
                return Err("Server SFTP packet limit is too small for uploads".to_string());
            }

            info!(
                chunk_bytes = chunk_size,
                concurrency = UPLOAD_CONCURRENCY,
                server_write_limit = self.write_limit,
                server_packet_limit = self.packet_limit,
                "Pipelined SFTP upload started"
            );
            let mut eof = false;
            while !eof || !writes.is_empty() {
                if cancel.load(Ordering::Relaxed) {
                    return Err("Transfer cancelled".to_string());
                }

                while !eof && writes.len() < UPLOAD_CONCURRENCY {
                    if cancel.load(Ordering::Relaxed) {
                        return Err("Transfer cancelled".to_string());
                    }
                    let mut data = vec![0; chunk_size as usize];
                    let read_started = Instant::now();
                    let len = reader.read(&mut data).await.map_err(map_local_error)?;
                    let read_wait = read_started.elapsed();
                    max_read_wait = max_read_wait.max(read_wait);
                    if read_wait >= Duration::from_secs(1) {
                        warn!(read_wait_ms = read_wait.as_millis() as u64, "Slow local upload read");
                    }
                    if len == 0 {
                        eof = true;
                        break;
                    }
                    data.truncate(len);
                    let raw = self.raw.clone();
                    let handle = handle.clone();
                    let write_offset = offset;
                    offset += len as u64;
                    writes.spawn(async move {
                        let write_started = Instant::now();
                        raw.write(handle, write_offset, data)
                            .await
                            .map_err(|e| format!("Write error: {}", map_sftp_error(e)))?;
                        let replied_at = Instant::now();
                        // This includes local queueing, transport and server
                        // processing. It is not a measurement of TCP RTT.
                        Ok::<_, String>((len as u64, replied_at, replied_at - write_started))
                    });
                }

                if writes.is_empty() {
                    break;
                }
                tokio::select! {
                    result = writes.join_next() => {
                        let (len, replied_at, write_wait) = result.unwrap()
                            .map_err(|e| format!("Upload task failed: {}", e))??;
                        max_reply_gap = max_reply_gap.max(replied_at.saturating_duration_since(last_reply));
                        last_reply = last_reply.max(replied_at);
                        max_write_wait = max_write_wait.max(write_wait);
                        confirmed += len;
                        on_progress(confirmed);
                    }
                    _ = sleep(Duration::from_millis(100)) => {}
                }
                if last_report.elapsed() >= Duration::from_secs(5) {
                    // JoinSet also contains completed tasks waiting to be
                    // collected. These ages are not proof of network silence.
                    info!(
                        queued_bytes = offset,
                        confirmed_bytes = confirmed,
                        pending_tasks = writes.len(),
                        last_collected_reply_age_ms = last_reply.elapsed().as_millis() as u64,
                        max_collected_reply_gap_ms = max_reply_gap.as_millis() as u64,
                        max_successful_write_wait_ms = max_write_wait.as_millis() as u64,
                        max_local_read_ms = max_read_wait.as_millis() as u64,
                        "SFTP upload diagnostics"
                    );
                    last_report = Instant::now();
                }
            }

            if cancel.load(Ordering::Relaxed) {
                return Err("Transfer cancelled".to_string());
            }
            Ok(())
        }
        .await;

        // A sent SFTP write cannot be revoked. Drain its bounded response wait
        // before CLOSE, including on cancellation, read failure or write error.
        // Dropping raw request futures would also leak pending request entries.
        while writes.join_next().await.is_some() {}
        let close_result = timeout(SFTP_OP_TIMEOUT, self.raw.close(handle))
            .await
            .map_err(|_| timeout_msg("Close remote file"))
            .and_then(|result| result.map(|_| ()).map_err(map_sftp_error));
        let result = result.and(close_result);
        info!(
            queued_bytes = offset,
            confirmed_bytes = confirmed,
            elapsed_ms = started.elapsed().as_millis() as u64,
            max_collected_reply_gap_ms = max_reply_gap.as_millis() as u64,
            max_successful_write_wait_ms = max_write_wait.as_millis() as u64,
            max_local_read_ms = max_read_wait.as_millis() as u64,
            partial_statistics = result.is_err(),
            outcome = if result.is_ok() {
                "ok"
            } else {
                "error_or_cancelled"
            },
            "SFTP upload finished"
        );
        result
    }
}

impl Drop for UploadSession {
    fn drop(&mut self) {
        let _ = self.raw.close_session();
    }
}

#[cfg(test)]
#[path = "upload_tests.rs"]
mod tests;
