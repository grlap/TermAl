// Owns bounded control/HTTP preface discrimination on the dedicated listener.
// Does not mount local APIs or authenticate RPCs. Split from listener_io.rs.

use crate::federation::link::FederationChannel;
use crate::federation::rpc::listener_io::FederationSocketListener;
use crate::federation::rpc::rpc::federation_transport_unavailable;
use crate::federation::runtime::federation_wait_stop;
use crate::federation::security::FEDERATION_CONTROL_PREFACE;
use crate::wire::ApiError;
use anyhow::Result;
use axum::Router;
use std::sync::Arc;
use tokio::net::TcpListener;

pub(crate) async fn federation_classify_preface(
    stream: &mut tokio::net::TcpStream,
) -> Result<Vec<u8>, ApiError> {
    use tokio::io::AsyncReadExt;
    let mut prefix = Vec::with_capacity(FEDERATION_CONTROL_PREFACE.len());
    for expected in FEDERATION_CONTROL_PREFACE {
        let mut byte = [0];
        stream
            .read_exact(&mut byte)
            .await
            .map_err(|_| federation_transport_unavailable())?;
        prefix.push(byte[0]);
        if byte[0] != *expected {
            break;
        }
    }
    Ok(prefix)
}

pub(crate) async fn serve_federation_control_listener(
    listener: TcpListener,
    router: Router,
    mut stop: tokio::sync::watch::Receiver<bool>,
    channel: FederationChannel,
) -> std::io::Result<()> {
    let tasks = channel.control_tasks.clone();
    let listener = FederationSocketListener {
        listener,
        stop: stop.clone(),
        connections: Arc::new(tokio::sync::Semaphore::new(4)),
        control: Some(channel),
    };
    let result = axum::serve(listener, router)
        .with_graceful_shutdown(async move { federation_wait_stop(&mut stop).await })
        .await;
    let pending = std::mem::take(&mut *tasks.lock().expect("control tasks mutex poisoned"));
    for task in &pending {
        task.abort();
    }
    for task in pending {
        let _ = task.await;
    }
    result
}
