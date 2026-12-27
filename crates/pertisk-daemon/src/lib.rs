//! Node daemon: persisted inventory and VMM lifecycle.

mod cluster;
mod console;
mod control;
mod guest_ssh;
mod http;
pub(crate) mod http3;
mod metrics;
mod notify;
mod service;
mod shell;
mod static_files;
mod store;
mod tls;
mod updates;

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::time::Duration;

use axum_server::tls_rustls::RustlsConfig;
use pertisk_types::{HostConfig, default_home};

pub use control::{AuthUser, ControlStore};
pub use http::router;
pub use service::{DaemonError, Service};
pub use store::Store;
pub use tls::{TlsBind, tls_bind};

use crate::cluster::advertise_peer_url;

fn install_rustls_provider() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let _ = rustls::crypto::ring::default_provider().install_default();
    });
}

pub fn home_dir() -> PathBuf {
    default_home()
}

pub fn load_or_init_config(home: &Path) -> Result<(HostConfig, PathBuf), DaemonError> {
    std::fs::create_dir_all(home)?;
    let path = home.join("config.toml");
    let mut config = if path.exists() {
        let text = std::fs::read_to_string(&path)?;
        toml::from_str(&text)?
    } else {
        let config = HostConfig::default_for(home);
        std::fs::write(&path, toml::to_string_pretty(&config)?)?;
        config
    };
    config.resolve_paths(home);
    Ok((config, path))
}

pub fn save_config(path: &Path, config: &HostConfig) -> Result<(), DaemonError> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    // Persist without expanding absolute storage paths into the file when possible —
    // write the in-memory resolved config (matches current node behavior after edits).
    std::fs::write(path, toml::to_string_pretty(config)?)?;
    Ok(())
}

pub async fn bind_and_serve(
    listen: &str,
    tls: Option<TlsBind>,
    service: Service,
) -> Result<(), DaemonError> {
    install_rustls_provider();
    let listener = tokio::net::TcpListener::bind(listen).await?;
    let addr = listener.local_addr()?;
    let https_addr = if let Some(tls) = &tls {
        tls::ensure_self_signed(&tls.cert, &tls.key)?;
        let https_addr: SocketAddr = tls
            .listen
            .parse()
            .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidInput, err))?;
        tracing::info!(
            listen = %tls.listen,
            cert = %tls.cert.display(),
            "pertiskd https (http/1.1 + http/2 + http/3)"
        );
        Some((https_addr, tls.cert.clone(), tls.key.clone()))
    } else {
        None
    };

    // Prefer HTTPS peer URLs when TLS is enabled — join UI and heartbeats must match.
    let peer = advertise_peer_url(
        &addr.to_string(),
        tls.as_ref().map(|t| t.listen.as_str()),
        service.configured_peer_url(),
    );
    let _ = service.set_peer_url(peer);
    tracing::info!(%listen, bound = %addr, driver = %service.driver(), "pertiskd listening");

    let ticker = service.clone();
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(ticker.heartbeat_period()).await;
            if let Err(err) = ticker.cluster_tick().await {
                tracing::warn!(error = %err, "cluster tick");
            }
        }
    });
    let recon = service.clone();
    tokio::spawn(async move {
        recon.reconcile_local_vms().await;
    });
    let addrs = service.clone();
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(Duration::from_secs(15)).await;
            let job = addrs.clone();
            let _ = tokio::task::spawn_blocking(move || job.refresh_observed_addrs()).await;
        }
    });
    if let Some(peer) = service.join_peer() {
        let joiner = service.clone();
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(250)).await;
            let user = std::env::var("PERTISK_JOIN_USER").unwrap_or_else(|_| "admin".into());
            let pass = std::env::var("PERTISK_ADMIN_PASSWORD").unwrap_or_else(|_| "admin".into());
            match joiner.join_cluster(&peer, &user, &pass).await {
                Ok(status) => tracing::info!(nodes = status.members.len(), "joined cluster"),
                Err(err) => tracing::error!(error = %err, "cluster join failed"),
            }
        });
    }

    let (stop_tx, stop_rx) = tokio::sync::watch::channel(false);
    let shutdown = service.clone();
    tokio::spawn(async move {
        shutdown_signal(shutdown).await;
        let _ = stop_tx.send(true);
    });

    let app = router(service);
    let http = {
        let mut rx = stop_rx.clone();
        axum::serve(listener, app.clone()).with_graceful_shutdown(async move {
            let _ = rx.wait_for(|stop| *stop).await;
        })
    };

    if let Some((https_addr, cert, key)) = https_addr {
        let tls_app = http3::with_alt_svc(app, https_addr.port());
        let rustls = RustlsConfig::from_pem_file(&cert, &key)
            .await
            .map_err(|err| std::io::Error::other(err.to_string()))?;
        let handle = axum_server::Handle::new();
        let https_handle = handle.clone();
        let mut rx = stop_rx.clone();
        tokio::spawn(async move {
            let _ = rx.wait_for(|stop| *stop).await;
            https_handle.graceful_shutdown(Some(Duration::from_secs(5)));
        });
        let h3_app = tls_app.clone();
        let h3_cert = cert.clone();
        let h3_key = key.clone();
        let h3_stop = stop_rx.clone();
        tokio::spawn(async move {
            if let Err(err) = http3::serve(https_addr, &h3_cert, &h3_key, h3_app, h3_stop).await {
                tracing::warn!(error = %err, "http/3 listener unavailable; https stays on tcp");
            }
        });
        let https = axum_server::bind_rustls(https_addr, rustls)
            .handle(handle)
            .serve(tls_app.into_make_service());
        tokio::select! {
            result = http => result?,
            result = https => result?,
        }
    } else {
        http.await?;
    }
    Ok(())
}

async fn shutdown_signal(service: Service) {
    let ctrl_c = async {
        tokio::signal::ctrl_c()
            .await
            .expect("install ctrl+c handler");
    };
    #[cfg(unix)]
    let terminate = async {
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            .expect("install signal handler")
            .recv()
            .await;
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();
    tokio::select! {
        () = ctrl_c => {}
        () = terminate => {}
    }
    tracing::info!("pertiskd stopping; shutting down local guests");
    service.shutdown_all_local_vms().await;
}
