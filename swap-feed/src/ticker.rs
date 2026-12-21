use anyhow::{Result, anyhow};
use backoff::backoff::Backoff;
use futures::StreamExt;
use futures::TryStreamExt;
use futures::stream::BoxStream;
use std::future::Future;
use std::sync::Arc;
use std::time::Instant;
use tokio::sync::watch;

pub fn connect<Params, ConnectionNewRet, ConnectionNewError, WirePriceUpdate>(
    label: &'static str,
    params: Params,
    connection_new: fn(Arc<Params>) -> ConnectionNewRet,
) -> Result<PriceUpdates<WirePriceUpdate>>
where
    Params: Sync + Send + 'static,
    ConnectionNewRet: Future<Output = Result<BoxStream<'static, Result<WirePriceUpdate, ConnectionNewError>>>>
        + Send
        + 'static,
    ConnectionNewError: std::error::Error + Send + Sync + 'static,
    WirePriceUpdate: Clone + Send + Sync + 'static,
{
    connect_timestamped(label, params, move |params| async move {
        let stream = connection_new(params).await?;
        Ok(stream.map_ok(|update| (Instant::now(), update)).boxed())
    })
}

pub(crate) fn connect_timestamped<P, F, E, T>(
    label: &'static str,
    params: P,
    connection_new: impl Fn(Arc<P>) -> F + Send + Sync + 'static,
) -> Result<PriceUpdates<T>>
where
    P: Sync + Send + 'static,
    F: Future<Output = Result<BoxStream<'static, Result<(Instant, T), E>>>> + Send,
    E: std::error::Error + Send + Sync + 'static,
    T: Clone + Send + Sync + 'static,
{
    let (sender, inner) = watch::channel(Err(Error::NotYetAvailable));
    let params = Arc::new(params);

    tokio::spawn(async move {
        let mut backoff = backoff::ExponentialBackoff {
            max_elapsed_time: None,
            ..Default::default()
        };

        loop {
            let session = async {
                let mut stream = match connection_new(params.clone()).await {
                    Ok(stream) => stream,
                    Err(error) => return error,
                };
                loop {
                    match stream.next().await {
                        Some(Ok(update)) => {
                            // Only consecutive failures should increase the delay.
                            backoff.reset();
                            let _ = sender.send_replace(Ok(update));
                        }
                        Some(Err(error)) => return error.into(),
                        None => return anyhow!("stream ended"),
                    }
                }
            };
            let error = tokio::select! {
                _ = sender.closed() => return,
                error = session => error,
            };
            let Some(delay) = backoff.next_backoff() else {
                let _ = sender.send_replace(Err(Error::PermanentFailure(error.into())));
                return;
            };
            tracing::debug!(label, ?delay, %error, "Feed failed, retrying");
            let _ = sender.send_replace(Err(Error::TemporaryFailure(error.into())));
            tokio::select! {
                _ = sender.closed() => return,
                _ = tokio::time::sleep(delay) => {}
            }
        }
    });

    Ok(PriceUpdates { inner })
}

#[derive(Clone, Debug)]
pub struct PriceUpdates<WirePriceUpdate: Clone + Send + 'static> {
    inner: watch::Receiver<PriceUpdate<WirePriceUpdate>>,
}

impl<WirePriceUpdate: Clone + Send + 'static> PriceUpdates<WirePriceUpdate> {
    pub async fn wait_for_next_update(&mut self) -> Result<PriceUpdate<WirePriceUpdate>> {
        self.inner.changed().await?;

        Ok(self.inner.borrow().clone())
    }

    pub fn latest_update(&mut self) -> PriceUpdate<WirePriceUpdate> {
        self.inner.borrow().clone()
    }
}

#[derive(Clone, Debug, thiserror::Error)]
pub enum Error {
    #[error("Rate is not yet available")]
    NotYetAvailable,
    #[error("Connection with exchange failed, will retry")]
    TemporaryFailure(Arc<anyhow::Error>),
    #[error("Permanently failed to retrieve rate from exchange")]
    PermanentFailure(Arc<anyhow::Error>),
}

impl PartialEq for Error {
    fn eq(&self, other: &Error) -> bool {
        self.to_string() == other.to_string()
    }
}

pub type PriceUpdate<WirePriceUpdate> = Result<(Instant, WirePriceUpdate), Error>;

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::time::{Duration, Instant};

    #[tokio::test(start_paused = true)]
    async fn successful_update_resets_consecutive_failure_backoff() {
        let mut feed = connect("test", AtomicUsize::new(0), |attempt| async move {
            if attempt.fetch_add(1, Ordering::SeqCst) < 5 {
                anyhow::bail!("offline");
            }
            Ok(futures::stream::iter([Ok::<_, std::io::Error>(())]).boxed())
        })
        .unwrap();

        // Each stream ends immediately, so the watch channel holds the failure.
        let mut last = Instant::now();
        for attempt in 0..7 {
            assert!(matches!(
                feed.wait_for_next_update().await.unwrap(),
                Err(Error::TemporaryFailure(_))
            ));
            let delay = last.elapsed();
            if attempt == 5 {
                assert!(delay > Duration::from_secs(1));
            }
            if attempt == 6 {
                assert!(delay < Duration::from_secs(1));
            }
            last = Instant::now();
        }
    }
}
