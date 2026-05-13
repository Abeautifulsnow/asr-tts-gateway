use std::future::Future;
use std::panic::AssertUnwindSafe;

use futures_util::FutureExt;

pub fn spawn_logged<F>(name: &'static str, future: F) -> tokio::task::JoinHandle<()>
where
    F: Future<Output = ()> + Send + 'static,
{
    tokio::spawn(async move {
        if AssertUnwindSafe(future).catch_unwind().await.is_err() {
            tracing::error!("background task panicked: {name}");
        }
    })
}
