//! Bounded item batches between a feeder and a blocking writer task.
//!
//! The feeder sends batches over a small channel. A `None` batch ends
//! the stream normally. A channel that closes without it aborts the
//! consumer, so a cancelled caller never publishes a partial result.

pub(crate) const ITEM_STREAM_BATCH_ITEMS: usize = 512;
const ITEM_STREAM_CHANNEL_CAPACITY: usize = 4;

/// The sender closed the channel without the end mark.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct StreamAborted;

impl std::fmt::Display for StreamAborted {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("item stream closed before completion")
    }
}

impl std::error::Error for StreamAborted {}

/// Groups an item iterator into bounded batches for a writer task.
pub(crate) fn item_batches<T>(mut items: impl Iterator<Item = T>) -> impl Iterator<Item = Vec<T>> {
    std::iter::from_fn(move || {
        let mut batch = Vec::with_capacity(ITEM_STREAM_BATCH_ITEMS);
        for _ in 0..ITEM_STREAM_BATCH_ITEMS {
            match items.next() {
                Some(item) => batch.push(item),
                None => break,
            }
        }
        if batch.is_empty() {
            None
        } else {
            Some(batch)
        }
    })
}

#[derive(Debug)]
pub(crate) struct ItemStreamSender<T> {
    inner: tokio::sync::mpsc::Sender<Option<Vec<T>>>,
}

impl<T> ItemStreamSender<T> {
    async fn send_batch(&self, batch: Vec<T>) -> bool { self.inner.send(Some(batch)).await.is_ok() }

    async fn finish(&self) { let _ = self.inner.send(None).await; }
}

#[derive(Debug)]
pub(crate) struct ItemStreamReceiver<T> {
    inner: tokio::sync::mpsc::Receiver<Option<Vec<T>>>,
}

impl<T> ItemStreamReceiver<T> {
    /// Returns the next batch, or `None` at the end mark. A closed
    /// channel without the end mark returns [`StreamAborted`].
    pub(crate) fn next_batch(&mut self) -> Result<Option<Vec<T>>, StreamAborted> {
        match self.inner.blocking_recv() {
            Some(Some(batch)) => Ok(Some(batch)),
            Some(None) => Ok(None),
            None => Err(StreamAborted),
        }
    }
}

pub(crate) fn item_stream_channel<T>() -> (ItemStreamSender<T>, ItemStreamReceiver<T>) {
    let (sender, receiver) = tokio::sync::mpsc::channel(ITEM_STREAM_CHANNEL_CAPACITY);
    (ItemStreamSender { inner: sender }, ItemStreamReceiver { inner: receiver })
}

/// Feeds batches to a consumer while it runs. A `None` batch ends the
/// stream normally; a closed channel without it aborts the consumer, so
/// a cancelled caller never publishes a partial result.
pub(crate) async fn run_item_stream<T, O>(
    tx: ItemStreamSender<T>,
    batches: impl Iterator<Item = Vec<T>>,
    mut consumer: std::pin::Pin<Box<dyn std::future::Future<Output = O> + Send>>,
) -> O {
    for batch in batches {
        tokio::select! {
            sent = tx.send_batch(batch) => {
                if !sent {
                    break;
                }
            }
            output = &mut consumer => return output,
        }
    }
    // The consumer may not have started yet, so a full channel must not keep it from being polled.
    tokio::select! {
        () = tx.finish() => {}
        output = &mut consumer => return output,
    }
    consumer.await
}

#[cfg(test)]
mod tests {
    use super::{
        item_batches, item_stream_channel, run_item_stream, ItemStreamReceiver, StreamAborted, ITEM_STREAM_BATCH_ITEMS,
    };
    use std::time::Duration;

    fn collect_items(mut rx: ItemStreamReceiver<u32>) -> Result<(Vec<u32>, Vec<usize>), StreamAborted> {
        let mut items = Vec::new();
        let mut sizes = Vec::new();
        while let Some(batch) = rx.next_batch()? {
            sizes.push(batch.len());
            items.extend(batch);
        }
        Ok((items, sizes))
    }

    #[tokio::test]
    async fn all_items_arrive_in_order_over_several_batches() {
        let total = 2 * ITEM_STREAM_BATCH_ITEMS + 3;
        let items: Vec<u32> = (0..u32::try_from(total).expect("total fits in u32")).collect();
        let (tx, rx) = item_stream_channel();
        let consumer = tokio::task::spawn_blocking(move || collect_items(rx));
        let outcome = run_item_stream(tx, item_batches(items.clone().into_iter()), Box::pin(consumer)).await;
        let (received, sizes) = outcome.expect("consumer task should finish").expect("stream should end normally");
        assert_eq!(received, items);
        assert_eq!(sizes, vec![ITEM_STREAM_BATCH_ITEMS, ITEM_STREAM_BATCH_ITEMS, 3]);
    }

    #[tokio::test]
    async fn empty_input_ends_normally() {
        let (tx, rx) = item_stream_channel::<u32>();
        let consumer = tokio::task::spawn_blocking(move || collect_items(rx));
        let outcome = run_item_stream(tx, item_batches(std::iter::empty::<u32>()), Box::pin(consumer)).await;
        let (received, sizes) = outcome.expect("consumer task should finish").expect("stream should end normally");
        assert_eq!(received, Vec::<u32>::new());
        assert_eq!(sizes, Vec::<usize>::new());
    }

    #[tokio::test]
    async fn consumer_that_starts_on_its_first_poll_never_blocks_the_end_mark() {
        // The feeder polls its two sides in random order, so a single run could pass by luck.
        for _ in 0..400 {
            let total = super::ITEM_STREAM_CHANNEL_CAPACITY * ITEM_STREAM_BATCH_ITEMS;
            let items: Vec<u32> = (0..u32::try_from(total).expect("total fits in u32")).collect();
            let (tx, rx) = item_stream_channel();
            let consumer = async move { tokio::task::spawn_blocking(move || collect_items(rx)).await };
            let outcome = tokio::time::timeout(
                Duration::from_secs(5),
                run_item_stream(tx, item_batches(items.clone().into_iter()), Box::pin(consumer)),
            )
            .await
            .expect("the feeder must not wait for a consumer it never polls");
            let (received, _) = outcome.expect("consumer task should finish").expect("stream should end normally");
            assert_eq!(received, items);
        }
    }

    #[test]
    fn dropped_sender_gives_the_aborted_error() {
        let (tx, mut rx) = item_stream_channel::<u32>();
        drop(tx);
        assert_eq!(rx.next_batch(), Err(StreamAborted));
    }

    #[tokio::test]
    async fn early_consumer_error_does_not_block_the_feeder() {
        let total = 16 * ITEM_STREAM_BATCH_ITEMS;
        let items: Vec<u32> = (0..u32::try_from(total).expect("total fits in u32")).collect();
        let (tx, rx) = item_stream_channel::<u32>();
        let consumer = tokio::task::spawn_blocking(move || -> Result<(), StreamAborted> {
            let mut rx = rx;
            let _first_batch = rx.next_batch()?;
            Err(StreamAborted)
        });
        let outcome = tokio::time::timeout(
            Duration::from_secs(5),
            run_item_stream(tx, item_batches(items.into_iter()), Box::pin(consumer)),
        )
        .await;
        let outcome =
            outcome.expect("feeder should finish after the consumer error").expect("consumer task should finish");
        assert_eq!(outcome, Err(StreamAborted));
    }
}
