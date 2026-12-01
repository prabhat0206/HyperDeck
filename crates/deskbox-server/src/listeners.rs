use axum::Router;
use hyper_util::rt::{TokioExecutor, TokioIo};
use hyper_util::server::conn::auto::Builder as AutoConnBuilder;
use hyper_util::service::TowerToHyperService;
use rustls::ServerConfig;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;
use tokio::net::TcpListener;
use tokio::sync::Notify;
use tokio_rustls::TlsAcceptor;

use crate::app_state::{ListenerKind, ListenerMeta};
use crate::gate::PreRouterService;

pub async fn bind_local_http(port: u16) -> anyhow::Result<TcpListener> {
    let addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port);
    Ok(TcpListener::bind(addr).await?)
}

pub async fn bind_usb_https(port: u16) -> anyhow::Result<TcpListener> {
    let addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port);
    Ok(TcpListener::bind(addr).await?)
}

pub async fn bind_lan_https(port: u16) -> anyhow::Result<TcpListener> {
    let addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), port);
    Ok(TcpListener::bind(addr).await?)
}

pub async fn serve_http(
    listener: TcpListener,
    router: Router,
    meta: ListenerMeta,
    shutdown: Arc<Notify>,
) {
    let pre = PreRouterService {
        inner: router,
        meta,
    };
    loop {
        tokio::select! {
            _ = shutdown.notified() => break,
            res = listener.accept() => {
                let (stream, _) = match res {
                    Ok(pair) => pair,
                    Err(e) => {
                        tracing::debug!("accept error ({:?}): {}", meta.kind, e);
                        continue;
                    }
                };
                let _ = stream.set_nodelay(true);
                let svc = TowerToHyperService::new(pre.clone());
                let sd = shutdown.clone();
                tokio::spawn(async move {
                    let io = TokioIo::new(stream);
                    let builder = AutoConnBuilder::new(TokioExecutor::new());
                    let conn = builder.serve_connection_with_upgrades(io, svc);
                    tokio::pin!(conn);
                    tokio::select! {
                        res = conn.as_mut() => {
                            if let Err(e) = res {
                                tracing::debug!("http conn ended: {}", e);
                            }
                        }
                        _ = sd.notified() => {
                            conn.as_mut().graceful_shutdown();
                        }
                    }
                });
            }
        }
    }
}

pub async fn serve_https(
    listener: TcpListener,
    router: Router,
    meta: ListenerMeta,
    tls_cfg: Arc<ServerConfig>,
    shutdown: Arc<Notify>,
) {
    let acceptor = TlsAcceptor::from(tls_cfg);
    let pre = PreRouterService {
        inner: router,
        meta,
    };
    loop {
        tokio::select! {
            _ = shutdown.notified() => break,
            res = listener.accept() => {
                let (stream, _) = match res {
                    Ok(pair) => pair,
                    Err(e) => {
                        tracing::debug!("tls accept error ({:?}): {}", meta.kind, e);
                        continue;
                    }
                };
                let _ = stream.set_nodelay(true);
                let acceptor = acceptor.clone();
                let svc = TowerToHyperService::new(pre.clone());
                let sd = shutdown.clone();
                tokio::spawn(async move {
                    let tls_stream = match tokio::time::timeout(
                        std::time::Duration::from_secs(5),
                        acceptor.accept(stream),
                    )
                    .await
                    {
                        Ok(Ok(s)) => s,
                        Ok(Err(e)) => {
                            tracing::debug!("tls handshake failed ({:?}): {}", meta.kind, e);
                            return;
                        }
                        Err(_) => {
                            tracing::debug!("tls handshake timed out ({:?})", meta.kind);
                            return;
                        }
                    };
                    let io = TokioIo::new(tls_stream);
                    let builder = AutoConnBuilder::new(TokioExecutor::new());
                    let conn = builder.serve_connection_with_upgrades(io, svc);
                    tokio::pin!(conn);
                    tokio::select! {
                        res = conn.as_mut() => {
                            if let Err(e) = res {
                                tracing::debug!("https conn ended: {}", e);
                            }
                        }
                        _ = sd.notified() => {
                            conn.as_mut().graceful_shutdown();
                        }
                    }
                });
            }
        }
    }
}

pub fn make_local_meta(local_port: u16) -> ListenerMeta {
    ListenerMeta {
        kind: ListenerKind::Local,
        local_port,
        is_https: false,
    }
}

pub fn make_usb_meta(usb_port: u16) -> ListenerMeta {
    ListenerMeta {
        kind: ListenerKind::Usb,
        local_port: usb_port,
        is_https: true,
    }
}

pub fn make_lan_meta(lan_port: u16) -> ListenerMeta {
    ListenerMeta {
        kind: ListenerKind::Lan,
        local_port: lan_port,
        is_https: true,
    }
}
