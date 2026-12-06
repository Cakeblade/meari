use std::future::Future;
use std::time::Duration;

use axum::Router;
use tokio::net::TcpListener;
use tokio::time;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

/// Serves HTTP and runs the daemon future in the caller's task.
///
/// When `shutdown` is cancelled, the HTTP server stops accepting connections and the task
/// tracker closes. HTTP graceful shutdown, tracked work, and the daemon share one `grace`
/// period. An early daemon exit or an HTTP server failure also cancels `shutdown`.
///
/// If the grace period expires, logs a warning and drops the remaining waits. Returns the
/// daemon's output if it completed before returning.
pub async fn serve_until_stopped<F: Future>(
    listener: TcpListener,
    router: Router,
    daemon: F,
    tasks: TaskTracker,
    shutdown: CancellationToken,
    grace: Duration,
) -> Option<F::Output> {
    let mut output = None;
    {
        let running = async {
            tokio::join!(
                serve_http(listener, router, &shutdown),
                async {
                    output = Some(daemon.await);
                    shutdown.cancel();
                },
                async {
                    shutdown.cancelled().await;
                    tasks.close();
                    tasks.wait().await;
                },
            );
            // A handler already in flight can register work after the tracker closes.
            tasks.wait().await;
        };
        tokio::pin!(running);
        tokio::select! {
            biased;
            () = shutdown.cancelled() => {
                if time::timeout(grace, running).await.is_err() {
                    tracing::warn!(?grace, "daemon HTTP shutdown grace elapsed");
                }
            }
            () = &mut running => {}
        }
    }
    output
}

async fn serve_http(listener: TcpListener, router: Router, shutdown: &CancellationToken) {
    if let Err(error) = axum::serve(listener, router)
        .with_graceful_shutdown(shutdown.clone().cancelled_owned())
        .await
    {
        tracing::error!(%error, "daemon HTTP server failed");
        shutdown.cancel();
    }
}
