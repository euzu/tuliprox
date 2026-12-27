use crate::{
    model::StreamError,
    utils::{
        async_file_writer, debug_if_enabled,
        request::{DynReader, STREAM_IDLE_TIMEOUT},
        IO_BUFFER_SIZE,
    },
};
use bytes::Bytes;
use log::{debug, error};
use std::{path::Path, sync::Arc};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    select,
    time::{sleep, Duration, Instant},
};
use tokio_stream::{wrappers::ReceiverStream, StreamExt};

pub fn tee_stream<S, W>(
    mut stream: S,
    mut writer: W,
    file_path: &Path,
    callback: Arc<dyn Fn(usize) + Send + Sync>,
) -> ReceiverStream<Result<Bytes, StreamError>>
where
    S: tokio_stream::Stream<Item = Result<Bytes, StreamError>> + Send + Unpin + 'static,
    W: tokio::io::AsyncWrite + Send + Unpin + 'static,
{
    let (tx, rx) = tokio::sync::mpsc::channel::<Result<Bytes, StreamError>>(32);
    let resource_path = file_path.to_owned();

    tokio::spawn(async move {
        let mut total_size = 0usize;
        let mut writer_active = true;
        let mut receiver_active = true;
        let mut write_err: Option<StreamError> = None;
        let mut write_counter = 0usize;

        let idle_timeout = Duration::from_secs(STREAM_IDLE_TIMEOUT);
        let idle = sleep(idle_timeout);
        tokio::pin!(idle);

        loop {
            select! {
                () = &mut idle => {
                   debug!("Persist pipe stream idle for too long, closing");
                   writer_active = false;
                   write_err = Some(StreamError::Stream("upstream idle".to_string()));
                   break;
                }

                chunk = stream.next() => {
                    idle.as_mut().reset(Instant::now() + idle_timeout);
                    match chunk {
                        Some(Ok(bytes)) => {
                            if writer_active {
                                total_size += bytes.len();
                                if let Err(e) = writer.write_all(&bytes).await {
                                    writer_active = false;
                                    write_err = Some(StreamError::StdIo(e.to_string()));
                                } else {
                                    write_counter += bytes.len();
                                    if write_counter >= IO_BUFFER_SIZE {
                                        write_counter = 0;
                                        if let Err(err) = writer.flush().await {
                                            writer_active = false;
                                            write_err = Some(StreamError::StdIo(format!("Failed periodic flush of tee_stream writer {err}")));
                                        }
                                    }
                                }
                            }

                            if receiver_active && tx.send(Ok(bytes)).await.is_err() {
                                receiver_active = false;
                            }
                            // Keep persisting for the cache after a client disconnect, but stop
                            // pulling from upstream once neither consumer can use the data
                            if !writer_active && !receiver_active {
                                debug!("Persist pipe stream has no writer and no receiver, closing");
                                break;
                            }
                        }
                        Some(Err(e)) => {
                            // The rest is missing: a truncated file must not reach the cache.
                            writer_active = false;
                            write_err = Some(StreamError::Stream(e.to_string()));
                            if receiver_active {
                                let _ = tx.send(Err(e)).await;
                            }
                            break;
                        }
                        None => {
                            debug_if_enabled!("Persist pipe stream ended. Closing {}", resource_path.display());
                            break;
                        }
                    }
               }
            }
        }

        // final flush & shutdown
        if writer_active {
            if let Err(e) = writer.flush().await {
                writer_active = false;
                write_err = Some(StreamError::StdIo(e.to_string()));
            }
        }
        let _ = writer.shutdown().await;

        if writer_active {
            debug!("Persisted {total_size} bytes to cache resource");
            (callback)(total_size);
        } else {
            if let Some(err) = write_err {
                error!("Persisted stream error: {err}.");
            }
            drop(writer);
            let _ = tokio::fs::remove_file(&resource_path).await;
        }
    });

    ReceiverStream::new(rx)
}

pub async fn tee_dyn_reader(
    reader: DynReader,
    persist_path: &Path,
    callback: Option<Arc<dyn Fn(usize) + Send + Sync>>,
) -> DynReader {
    let file = match tokio::fs::File::create(persist_path).await {
        Ok(f) => f,
        Err(err) => {
            error!("Can't open file to write: {}, {err}", persist_path.display());
            return reader;
        }
    };

    let (mut tx, rx) = tokio::io::duplex(IO_BUFFER_SIZE);
    let mut writer = async_file_writer(file);
    let reader_arc = reader;

    tokio::spawn(async move {
        let mut total_bytes = 0usize;
        let mut buf = [0u8; 8192];

        let mut reader = reader_arc;
        let mut read_failed = false;

        loop {
            let n = match reader.read(&mut buf).await {
                Ok(0) => break,
                Err(err) => {
                    debug!("tee_dyn_reader: read error, terminating stream: {err}");
                    read_failed = true;
                    break;
                }
                Ok(n) => n,
            };

            total_bytes += n;

            if let Err(err) = tx.write_all(&buf[..n]).await {
                debug!("tee_dyn_reader: downstream write error, terminating: {err}");
                read_failed = true;
                break;
            }

            if let Err(err) = writer.write_all(&buf[..n]).await {
                debug!("tee_dyn_reader: file write error, terminating: {err}");
                read_failed = true;
                break;
            }
        }

        if let Err(err) = writer.flush().await {
            debug!("tee_dyn_reader: flush error: {err}");
            read_failed = true;
        }
        if let Err(err) = tx.shutdown().await {
            debug!("tee_dyn_reader: shutdown error: {err}");
        }

        if !read_failed {
            if let Some(cb) = callback {
                cb(total_bytes);
            }
        }
    });

    Box::pin(rx) as DynReader
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    async fn persist(items: Vec<Result<Bytes, StreamError>>) -> (usize, usize, bool) {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("poster");
        let file = tokio::fs::File::create(&path).await.expect("cache file");
        let cached = Arc::new(AtomicUsize::new(0));
        let on_cached = Arc::clone(&cached);
        let tee = tee_stream(
            tokio_stream::iter(items),
            async_file_writer(file),
            &path,
            Arc::new(move |size| on_cached.store(size, Ordering::SeqCst)),
        );
        let delivered = tee.collect::<Vec<_>>().await.len();
        // The file is settled shortly after the receiver ends.
        for _ in 0..200 {
            if cached.load(Ordering::SeqCst) > 0 || !path.exists() {
                break;
            }
            sleep(Duration::from_millis(5)).await;
        }
        (delivered, cached.load(Ordering::SeqCst), path.exists())
    }

    #[tokio::test]
    async fn a_complete_download_is_cached() {
        let items = vec![Ok(Bytes::from_static(b"one")), Ok(Bytes::from_static(b"two"))];
        assert_eq!(persist(items).await, (2, 6, true));
    }

    #[tokio::test]
    async fn a_broken_download_is_not_cached() {
        let items = vec![Ok(Bytes::from_static(b"one")), Err(StreamError::Stream("reset".to_string()))];
        assert_eq!(persist(items).await, (2, 0, false), "the error reaches the client and the part is removed");
    }
}
