//! HTTP listener on `metrics_addr`: `/ready`, `/health`, and Prometheus
//! metrics on every other path (as the exporter's own listener served them).

use std::{convert::Infallible, net::SocketAddr, sync::Arc};

use http_body_util::Full;
use hyper::{
    Request, Response, StatusCode,
    body::{Bytes, Incoming},
    header::CONTENT_TYPE,
    server::conn::http1,
    service::service_fn,
};
use hyper_util::rt::TokioIo;
use metrics_exporter_prometheus::PrometheusHandle;
use tokio::net::TcpListener;

use crate::applied_config::AppliedConfig;

struct Endpoints {
    metrics: PrometheusHandle,
    applied: Arc<AppliedConfig>,
}

/// Bind `addr` and serve on the current Tokio runtime.
///
/// # Errors
///
/// Binding `addr` fails.
pub fn spawn(
    addr: SocketAddr,
    metrics: PrometheusHandle,
    applied: Arc<AppliedConfig>,
) -> anyhow::Result<()> {
    let listener = std::net::TcpListener::bind(addr)?;
    listener.set_nonblocking(true)?;
    let listener = TcpListener::from_std(listener)?;
    let endpoints = Arc::new(Endpoints { metrics, applied });
    tokio::spawn(async move {
        loop {
            match listener.accept().await {
                Ok((stream, _)) => {
                    let endpoints = Arc::clone(&endpoints);
                    let service = service_fn(move |req| respond(Arc::clone(&endpoints), req));
                    tokio::spawn(async move {
                        if let Err(e) = http1::Builder::new()
                            .serve_connection(TokioIo::new(stream), service)
                            .await
                        {
                            tracing::debug!(error = %e, "metrics connection failed");
                        }
                    });
                }
                Err(e) => {
                    tracing::warn!(error = %e, "metrics listener accept failed");
                    // EMFILE fails at once; don't spin the runtime's only worker.
                    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                }
            }
        }
    });
    tracing::info!(%addr, "metrics and readiness endpoint started");
    Ok(())
}

// Reading the config file and rendering metrics block, so both run on the
// metrics runtime's own blocking slot, never the plugins' pool.
async fn respond(
    endpoints: Arc<Endpoints>,
    req: Request<Incoming>,
) -> Result<Response<Full<Bytes>>, Infallible> {
    let (status, body) = match req.uri().path() {
        "/health" => (StatusCode::OK, "OK".to_owned()),
        "/ready" => {
            match tokio::task::spawn_blocking(move || endpoints.applied.readiness()).await {
                Ok(Ok(digest)) => (StatusCode::OK, format!("ready: {digest}\n")),
                Ok(Err(reason)) => (StatusCode::SERVICE_UNAVAILABLE, format!("{reason}\n")),
                Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, format!("{e}\n")),
            }
        }
        _ => match tokio::task::spawn_blocking(move || endpoints.metrics.render()).await {
            Ok(text) => (StatusCode::OK, text),
            Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, format!("{e}\n")),
        },
    };
    let mut response = Response::new(Full::new(Bytes::from(body)));
    *response.status_mut() = status;
    response.headers_mut().insert(
        CONTENT_TYPE,
        hyper::header::HeaderValue::from_static("text/plain"),
    );
    Ok(response)
}
