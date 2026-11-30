use std::io;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use russh_sftp::extensions::{LimitsExtension, LIMITS};
use russh_sftp::protocol::{
    Close, Extended, ExtendedReply, Handle, Init, Open, OpenFlags, Status, StatusCode, Version,
    Write,
};
use serde::{de::DeserializeOwned, Serialize};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt, DuplexStream, ReadBuf};
use tokio::time::timeout;

use super::{UploadSession, UPLOAD_CHUNK_SIZE, UPLOAD_CONCURRENCY};

const TEST_TIMEOUT: Duration = Duration::from_secs(5);
const REMOTE_PATH: &str = "/upload/test.bin";
const HANDLE: &str = "upload-handle";

#[derive(Default)]
struct Scenario {
    limits: Option<LimitsExtension>,
    first_batch: usize,
    check_full_window: bool,
    fail_writes: bool,
    fail_close: bool,
    cancel_after_batch: bool,
    check_drain: bool,
}

#[derive(Debug)]
struct ReceivedFile {
    data: Vec<u8>,
    writes: usize,
    max_write_len: usize,
    max_packet_len: usize,
    closed: bool,
}

async fn read_message(stream: &mut DuplexStream) -> (u8, Vec<u8>, usize) {
    let len = stream.read_u32().await.expect("request length") as usize;
    let mut frame = vec![0; len];
    stream.read_exact(&mut frame).await.expect("request body");
    (frame[0], frame[1..].to_vec(), len + 4)
}

fn decode<T: DeserializeOwned>(body: Vec<u8>) -> T {
    russh_sftp::de::from_bytes(&mut body.into()).expect("valid SFTP request")
}

async fn reply<T: Serialize>(stream: &mut DuplexStream, kind: u8, body: &T) {
    let payload = russh_sftp::ser::to_bytes(body).expect("response serialization");
    stream
        .write_u32(payload.len() as u32 + 1)
        .await
        .expect("response length");
    stream.write_u8(kind).await.expect("response type");
    stream.write_all(&payload).await.expect("response body");
}

async fn status(stream: &mut DuplexStream, id: u32, fail: bool) {
    reply(
        stream,
        101,
        &Status {
            id,
            status_code: if fail {
                StatusCode::Failure
            } else {
                StatusCode::Ok
            },
            error_message: if fail { "mock failure" } else { "" }.to_string(),
            language_tag: String::new(),
        },
    )
    .await;
}

async fn receive_upload(
    mut stream: DuplexStream,
    scenario: Scenario,
    cancel: Arc<AtomicBool>,
) -> ReceivedFile {
    let (kind, body, _) = read_message(&mut stream).await;
    assert_eq!(kind, 1, "initialize SFTP before opening a file");
    let _: Init = decode(body);
    let mut version = Version::new();
    if scenario.limits.is_some() {
        version.extensions.insert(LIMITS.into(), "1".into());
    }
    reply(&mut stream, 2, &version).await;

    if let Some(limits) = scenario.limits {
        let (kind, body, _) = read_message(&mut stream).await;
        assert_eq!(kind, 200, "negotiate advertised server limits");
        let request: Extended = decode(body);
        assert_eq!(request.request, LIMITS);
        reply(
            &mut stream,
            201,
            &ExtendedReply {
                id: request.id,
                data: russh_sftp::ser::to_bytes(&limits).unwrap().to_vec(),
            },
        )
        .await;
    }

    let (kind, body, _) = read_message(&mut stream).await;
    assert_eq!(kind, 3, "open the destination once");
    let open: Open = decode(body);
    assert_eq!(open.filename, REMOTE_PATH);
    assert!(open.pflags.contains(OpenFlags::WRITE));
    assert!(open.pflags.contains(OpenFlags::CREATE));
    assert!(open.pflags.contains(OpenFlags::TRUNCATE));
    assert!(!open.pflags.contains(OpenFlags::APPEND));
    reply(
        &mut stream,
        102,
        &Handle {
            id: open.id,
            handle: HANDLE.into(),
        },
    )
    .await;

    let mut received = ReceivedFile {
        data: Vec::new(),
        writes: 0,
        max_write_len: 0,
        max_packet_len: 0,
        closed: false,
    };
    let mut batch = Vec::new();
    let mut first_batch_complete = scenario.first_batch == 0;
    loop {
        let (kind, body, packet_len) = read_message(&mut stream).await;
        match kind {
            6 => {
                let write: Write = decode(body);
                assert_eq!(write.handle, HANDLE);
                assert!(!write.data.is_empty(), "no empty WRITE requests");
                let start = write.offset as usize;
                let end = start + write.data.len();
                received.data.resize(received.data.len().max(end), 0);
                received.data[start..end].copy_from_slice(&write.data);
                received.writes += 1;
                received.max_write_len = received.max_write_len.max(write.data.len());
                received.max_packet_len = received.max_packet_len.max(packet_len);

                if first_batch_complete {
                    status(&mut stream, write.id, scenario.fail_writes).await;
                } else {
                    batch.push(write.id);
                    if batch.len() == scenario.first_batch {
                        if scenario.check_full_window {
                            assert!(
                                timeout(Duration::from_millis(30), read_message(&mut stream))
                                    .await
                                    .is_err(),
                                "the upload must stop at the in-flight request limit"
                            );
                        }
                        if scenario.cancel_after_batch {
                            cancel.store(true, Ordering::Relaxed);
                        }
                        // Force replies out of request order to check explicit offsets
                        // and progress accounting independently of response ordering.
                        let mut replies = batch.drain(..).rev();
                        if let Some(id) = replies.next() {
                            status(&mut stream, id, scenario.fail_writes).await;
                        }
                        if scenario.fail_writes
                            || scenario.cancel_after_batch
                            || scenario.check_drain
                        {
                            assert!(
                                timeout(Duration::from_millis(30), read_message(&mut stream))
                                    .await
                                    .is_err(),
                                "neither WRITE nor CLOSE may arrive while earlier ACKs are withheld"
                            );
                        }
                        for id in replies {
                            status(&mut stream, id, scenario.fail_writes).await;
                        }
                        first_batch_complete = true;
                    }
                }
            }
            4 => {
                let close: Close = decode(body);
                assert_eq!(close.handle, HANDLE);
                assert!(
                    batch.is_empty(),
                    "acknowledge outstanding writes before CLOSE"
                );
                status(&mut stream, close.id, scenario.fail_close).await;
                received.closed = true;
                return received;
            }
            other => panic!("unexpected SFTP request type {other}"),
        }
    }
}

async fn run_upload(
    payload: &[u8],
    scenario: Scenario,
) -> (Result<(), String>, ReceivedFile, Vec<u64>) {
    run_upload_reader(payload, scenario).await
}

async fn run_upload_reader<R: AsyncRead + Unpin>(
    reader: R,
    scenario: Scenario,
) -> (Result<(), String>, ReceivedFile, Vec<u64>) {
    timeout(TEST_TIMEOUT, async {
        let (client, server) = tokio::io::duplex(1024 * 1024);
        let cancel = Arc::new(AtomicBool::new(false));
        let server_task = tokio::spawn(receive_upload(server, scenario, cancel.clone()));
        let session = UploadSession::new(client)
            .await
            .expect("SFTP initialization");
        let mut progress = Vec::new();
        let result = session
            .upload(reader, REMOTE_PATH, &cancel, |bytes| progress.push(bytes))
            .await;
        let received = server_task.await.expect("mock SFTP server");
        (result, received, progress)
    })
    .await
    .expect("upload and cleanup must finish without deadlocking")
}

fn payload(len: usize) -> Vec<u8> {
    (0..len).map(|index| (index % 251) as u8).collect()
}

#[tokio::test]
async fn pipelines_a_bounded_window_and_preserves_data_with_reordered_replies() {
    let data = payload(UPLOAD_CHUNK_SIZE * (UPLOAD_CONCURRENCY + 3) + 137);
    let (result, received, progress) = run_upload(
        &data,
        Scenario {
            first_batch: UPLOAD_CONCURRENCY,
            check_full_window: true,
            ..Scenario::default()
        },
    )
    .await;

    assert!(result.is_ok(), "{result:?}");
    assert_eq!(received.data, data);
    assert!(received.closed);
    assert!(received.writes > UPLOAD_CONCURRENCY);
    assert_eq!(progress.last(), Some(&(data.len() as u64)));
    assert!(progress.windows(2).all(|pair| pair[0] < pair[1]));
    assert_eq!(progress.len(), received.writes);
}

#[tokio::test]
async fn respects_server_write_and_packet_limits() {
    for (write_limit, packet_limit) in [(4096, 0), (0, 2048), (1024, 2048)] {
        let data = payload(32 * 1024 + 17);
        let (result, received, progress) = run_upload(
            &data,
            Scenario {
                limits: Some(LimitsExtension {
                    max_packet_len: packet_limit,
                    max_read_len: 0,
                    max_write_len: write_limit,
                    max_open_handles: 1,
                }),
                first_batch: 4,
                ..Scenario::default()
            },
        )
        .await;

        assert!(result.is_ok(), "{result:?}");
        assert_eq!(received.data, data);
        assert!(received.closed);
        if write_limit > 0 {
            assert!(received.max_write_len as u64 <= write_limit);
        }
        if packet_limit > 0 {
            assert!(received.max_packet_len as u64 <= packet_limit);
        }
        assert_eq!(progress.last(), Some(&(data.len() as u64)));
    }
}

#[tokio::test]
async fn write_failure_is_reported_and_the_remote_handle_is_closed() {
    let data = payload(UPLOAD_CHUNK_SIZE * (UPLOAD_CONCURRENCY + 2));
    let (result, received, progress) = run_upload(
        &data,
        Scenario {
            first_batch: UPLOAD_CONCURRENCY,
            fail_writes: true,
            ..Scenario::default()
        },
    )
    .await;

    assert!(result.is_err());
    assert!(
        received.closed,
        "close the handle after outstanding writes settle"
    );
    assert!(
        progress.is_empty(),
        "failed writes must not advance progress"
    );
}

#[tokio::test]
async fn cancellation_stops_new_writes_and_closes_the_remote_handle() {
    let data = payload(UPLOAD_CHUNK_SIZE * (UPLOAD_CONCURRENCY + 2));
    let (result, received, _) = run_upload(
        &data,
        Scenario {
            first_batch: UPLOAD_CONCURRENCY,
            cancel_after_batch: true,
            ..Scenario::default()
        },
    )
    .await;

    assert_eq!(result, Err("Transfer cancelled".to_string()));
    assert_eq!(received.writes, UPLOAD_CONCURRENCY);
    assert!(
        received.closed,
        "drain pending writes and then close on cancellation"
    );
}

struct FailingReader {
    remaining_reads: usize,
}

impl AsyncRead for FailingReader {
    fn poll_read(
        mut self: Pin<&mut Self>,
        _: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        if self.remaining_reads == 0 {
            return Poll::Ready(Err(io::Error::other("mock local read failure")));
        }
        self.remaining_reads -= 1;
        let len = buf.remaining().min(UPLOAD_CHUNK_SIZE);
        buf.put_slice(&vec![0x5a; len]);
        Poll::Ready(Ok(()))
    }
}

#[tokio::test]
async fn local_read_failure_drains_pending_writes_and_closes_the_remote_handle() {
    let (result, received, _) = run_upload_reader(
        FailingReader { remaining_reads: 3 },
        Scenario {
            first_batch: 3,
            check_drain: true,
            ..Scenario::default()
        },
    )
    .await;

    assert!(result.unwrap_err().contains("mock local read failure"));
    assert_eq!(received.writes, 3);
    assert_eq!(received.data, vec![0x5a; UPLOAD_CHUNK_SIZE * 3]);
    assert!(received.closed);
}

#[tokio::test]
async fn close_failure_does_not_report_a_successful_upload() {
    let data = payload(UPLOAD_CHUNK_SIZE + 13);
    let (result, received, progress) = run_upload(
        &data,
        Scenario {
            fail_close: true,
            ..Scenario::default()
        },
    )
    .await;

    assert!(result.is_err());
    assert_eq!(received.data, data);
    assert!(received.closed);
    assert_eq!(progress.last(), Some(&(data.len() as u64)));
}

#[tokio::test]
async fn empty_files_are_created_and_closed_without_write_requests() {
    let (result, received, _) = run_upload(&[], Scenario::default()).await;

    assert!(result.is_ok(), "{result:?}");
    assert!(received.data.is_empty());
    assert_eq!(received.writes, 0);
    assert!(received.closed);
}
