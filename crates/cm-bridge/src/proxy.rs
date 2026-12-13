use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use cm_core::{CmError, Result};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;
use tracing::{debug, warn};

/// Callback invoked when traffic flows through a template's bridge.
pub type ActivityCallback = Arc<dyn Fn(&str, &str) + Send + Sync>;

pub struct BridgeHandle {
    pub local_port: u16,
    pub upstream_addr: SocketAddr,
    shutdown_tx: watch::Sender<bool>,
}

impl BridgeHandle {
    pub fn stop(&self) {
        let _ = self.shutdown_tx.send(true);
    }
}

/// Manages active local port bridges for running templates.
#[derive(Clone)]
pub struct BridgeManager {
    bridges: Arc<Mutex<HashMap<String, BridgeHandle>>>,
    bind_host: String,
}

impl Default for BridgeManager {
    fn default() -> Self {
        Self::new()
    }
}

impl BridgeManager {
    /// Bridges listening on loopback only.
    pub fn new() -> Self {
        Self::with_bind_host("127.0.0.1")
    }

    /// Bridges listening on `bind_host` (an IP or hostname, e.g. `0.0.0.0`
    /// to reach pods from the LAN when the daemon runs on a server).
    pub fn with_bind_host(bind_host: impl Into<String>) -> Self {
        Self {
            bridges: Arc::default(),
            bind_host: bind_host.into(),
        }
    }

    pub async fn start_bridge(
        &self,
        template_id: String,
        local_port: u16,
        upstream_addr: SocketAddr,
        on_activity: ActivityCallback,
    ) -> Result<()> {
        self.stop_bridge(&template_id);

        let bind_host = self.bind_host.trim_start_matches('[').trim_end_matches(']');
        let listener = TcpListener::bind((bind_host, local_port))
            .await
            .map_err(|e| {
                CmError::Bridge(format!(
                    "failed to bind {bind_host}:{local_port} for {template_id}: {e}"
                ))
            })?;

        let (shutdown_tx, mut shutdown_rx) = watch::channel(false);
        let handle = BridgeHandle {
            local_port,
            upstream_addr,
            shutdown_tx,
        };
        self.bridges
            .lock()
            .unwrap()
            .insert(template_id.clone(), handle);

        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = shutdown_rx.changed() => {
                        if *shutdown_rx.borrow() {
                            debug!(template = %template_id, "bridge shutting down");
                            break;
                        }
                    }
                    accepted = listener.accept() => {
                        match accepted {
                            Ok((client, peer)) => {
                                let tid = template_id.clone();
                                let cb = on_activity.clone();
                                let mut conn_shutdown = shutdown_rx.clone();
                                tokio::spawn(async move {
                                    if let Err(e) = proxy_connection(client, upstream_addr, &tid, peer, cb, &mut conn_shutdown).await {
                                        debug!(template = %tid, "bridge connection closed: {e}");
                                    }
                                });
                            }
                            Err(e) => {
                                warn!(template = %template_id, "bridge accept error: {e}");
                                tokio::time::sleep(Duration::from_millis(50)).await;
                            }
                        }
                    }
                }
            }
        });

        Ok(())
    }

    pub fn stop_bridge(&self, template_id: &str) {
        if let Some(handle) = self.bridges.lock().unwrap().remove(template_id) {
            handle.stop();
        }
    }

    pub fn is_bridged(&self, template_id: &str) -> bool {
        self.bridges.lock().unwrap().contains_key(template_id)
    }
}

async fn proxy_connection(
    mut client: TcpStream,
    upstream_addr: SocketAddr,
    template_id: &str,
    peer: SocketAddr,
    on_activity: ActivityCallback,
    shutdown_rx: &mut watch::Receiver<bool>,
) -> std::io::Result<()> {
    on_activity(template_id, &format!("connection from {peer}"));

    let mut upstream = match TcpStream::connect(upstream_addr).await {
        Ok(s) => s,
        Err(e) => {
            let body = format!("colab-manager bridge: upstream {upstream_addr} unavailable: {e}");
            let resp = format!(
                "HTTP/1.1 503 Service Unavailable\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = client.write_all(resp.as_bytes()).await;
            return Err(e);
        }
    };

    let (mut cr, mut cw) = client.split();
    let (mut ur, mut uw) = upstream.split();

    let last_reported = Arc::new(Mutex::new(Instant::now()));

    let c2u = async {
        let mut buf = [0u8; 16 * 1024];
        loop {
            let n = cr.read(&mut buf).await?;
            if n == 0 {
                uw.shutdown().await?;
                break;
            }
            uw.write_all(&buf[..n]).await?;
            maybe_report_activity(&last_reported, template_id, &on_activity);
        }
        Ok::<(), std::io::Error>(())
    };

    let u2c = async {
        let mut buf = [0u8; 16 * 1024];
        loop {
            let n = ur.read(&mut buf).await?;
            if n == 0 {
                cw.shutdown().await?;
                break;
            }
            cw.write_all(&buf[..n]).await?;
            maybe_report_activity(&last_reported, template_id, &on_activity);
        }
        Ok::<(), std::io::Error>(())
    };

    tokio::select! {
        res = async { tokio::try_join!(c2u, u2c) } => {
            res?;
        }
        _ = shutdown_rx.changed() => {}
    }
    Ok(())
}

fn maybe_report_activity(
    last_reported: &Mutex<Instant>,
    template_id: &str,
    on_activity: &ActivityCallback,
) {
    let mut guard = last_reported.lock().unwrap();
    if guard.elapsed() >= Duration::from_secs(2) {
        *guard = Instant::now();
        drop(guard);
        on_activity(template_id, "traffic");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[tokio::test]
    async fn bridge_proxies_and_reports_activity() {
        let upstream_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let upstream_addr = upstream_listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut sock, _) = upstream_listener.accept().await.unwrap();
            let mut buf = [0u8; 64];
            let n = sock.read(&mut buf).await.unwrap();
            sock.write_all(&buf[..n]).await.unwrap();
        });

        let local_port = crate::tunnel::free_local_port().unwrap();
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_cb = hits.clone();
        let mgr = BridgeManager::new();
        mgr.start_bridge(
            "test".to_owned(),
            local_port,
            upstream_addr,
            Arc::new(move |_, _| {
                hits_cb.fetch_add(1, Ordering::SeqCst);
            }),
        )
        .await
        .unwrap();

        let mut client = TcpStream::connect(("127.0.0.1", local_port)).await.unwrap();
        client.write_all(b"ping").await.unwrap();
        let mut resp = [0u8; 4];
        client.read_exact(&mut resp).await.unwrap();
        assert_eq!(&resp, b"ping");
        assert!(hits.load(Ordering::SeqCst) >= 1);
        mgr.stop_bridge("test");
    }
}
