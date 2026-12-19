mod content_cluster;
mod css;
mod download;
mod format;
mod portal;
mod storage;

use crate::i18n::YewI18n;
pub(crate) use content_cluster::content_cluster_presentation;
pub use css::*;
pub use download::*;
pub use format::*;
use futures::stream::{self, StreamExt};
pub use portal::*;
use shared::model::{PlaylistItemType, StreamInfo};
use std::future::Future;
pub use storage::*;
use wasm_bindgen::{prelude::Closure, JsCast};
use web_sys::window;

#[macro_export]
macro_rules! html_if {
    ($cond:expr, $body:tt) => {
        if $cond {
            yew::html! $body
        } else {
            yew::Html::default()
        }
    };
   ($cond:expr, $body:tt, $else:tt) => {
        if $cond {
            yew::html! $body
        } else {
            yew::html! $else
        }
    };
}

pub use html_if;

pub fn set_timeout<F>(callback: F, millis: i32)
where
    F: FnOnce() + 'static,
{
    let cb = Closure::once_into_js(Box::new(callback) as Box<dyn FnOnce()>);
    if let Some(win) = window() {
        if let Err(err) = win.set_timeout_with_callback_and_timeout_and_arguments_0(cb.unchecked_ref(), millis) {
            log::error!("Failed to register timeout: {err:?}");
        }
    }
}

pub fn t_safe(i18n: &YewI18n, key: &str) -> Option<String> {
    let result = i18n.t(key);

    if result.starts_with("Unable to find the key")
        || (result.starts_with("Translation key '") && result.ends_with("' not found."))
        || (result.starts_with("Key '") && result.contains("' not found for language '"))
    {
        None
    } else {
        Some(result)
    }
}

pub fn encoding_for_query(s: &str) -> String {
    js_sys::encode_uri_component(s).as_string().unwrap_or_else(|| s.to_string())
}

pub fn join_non_empty_parts<'a>(parts: impl Iterator<Item = &'a str>, separator: &str) -> String {
    let mut result = String::new();
    for part in parts.filter(|part| !part.is_empty()) {
        if !result.is_empty() {
            result.push_str(separator);
        }
        result.push_str(part);
    }
    result
}

pub fn is_shared_hls_stream(stream: &StreamInfo) -> bool {
    stream.channel.shared
        && (stream.channel.item_type == PlaylistItemType::LiveHls
            || stream.channel.item_type == PlaylistItemType::Catchup)
}

/// Runs `futures` with at most `max_concurrent` in flight at once, preserving input order.
pub(crate) async fn join_bounded<I, Fut, T>(futures: I, max_concurrent: usize) -> Vec<T>
where
    I: IntoIterator<Item = Fut>,
    Fut: Future<Output = T>,
{
    stream::iter(futures).buffered(max_concurrent.max(1)).collect().await
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        pin::Pin,
        rc::Rc,
        sync::atomic::{AtomicUsize, Ordering},
        task::{Context, Poll},
    };

    #[test]
    fn join_bounded_caps_in_flight_futures_and_preserves_order() {
        struct YieldOnce(bool);
        impl Future for YieldOnce {
            type Output = ();
            fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
                if self.0 {
                    Poll::Ready(())
                } else {
                    self.0 = true;
                    cx.waker().wake_by_ref();
                    Poll::Pending
                }
            }
        }

        let in_flight = Rc::new(AtomicUsize::new(0));
        let peak = Rc::new(AtomicUsize::new(0));
        let results = futures::executor::block_on(join_bounded(
            (0..20).map(|idx| {
                let in_flight = Rc::clone(&in_flight);
                let peak = Rc::clone(&peak);
                async move {
                    let current = in_flight.fetch_add(1, Ordering::SeqCst) + 1;
                    peak.fetch_max(current, Ordering::SeqCst);
                    YieldOnce(false).await;
                    in_flight.fetch_sub(1, Ordering::SeqCst);
                    idx
                }
            }),
            4,
        ));
        assert_eq!(peak.load(Ordering::SeqCst), 4);
        assert_eq!(results, (0..20).collect::<Vec<_>>());
    }
}
