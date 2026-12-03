use futures_util::SinkExt;
use serde_json::Value;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{connect_async_tls_with_config, Connector};

use crate::tls::pinned_tls_config;
use crate::transport::{AgentLink, EndpointTarget};

pub async fn run_trackpad_loop(link: Arc<AgentLink>, mut rx: mpsc::Receiver<Value>) {
    let mut ws_sink: Option<
        futures_util::stream::SplitSink<
            tokio_tungstenite::WebSocketStream<
                tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
            >,
            Message,
        >,
    > = None;
    let mut ws_gen: u64 = 0;

    while let Some(first) = rx.recv().await {
        // Coalesce consecutive `move` packets waiting in the queue to keep pointer ultra-low-latency.
        let mut msg = first;
        let mut queued = Vec::new();
        while let Ok(next) = rx.try_recv() {
            if msg.get("type").and_then(|v| v.as_str()) == Some("move")
                && next.get("type").and_then(|v| v.as_str()) == Some("move")
            {
                let dx = msg.get("dx").and_then(|v| v.as_f64()).unwrap_or(0.0)
                    + next.get("dx").and_then(|v| v.as_f64()).unwrap_or(0.0);
                let dy = msg.get("dy").and_then(|v| v.as_f64()).unwrap_or(0.0)
                    + next.get("dy").and_then(|v| v.as_f64()).unwrap_or(0.0);
                msg = serde_json::json!({ "type": "move", "dx": dx, "dy": dy });
            } else {
                queued.push(msg);
                msg = next;
            }
        }
        queued.push(msg);

        let cur_gen = link.transport_generation();
        if ws_gen != cur_gen {
            ws_sink = None;
            ws_gen = cur_gen;
        }

        if ws_sink.is_none() {
            if let Some(target) = link.resolve_targets(true).into_iter().next() {
                if let Ok(sink) = connect_trackpad_ws(&link, &target).await {
                    ws_sink = Some(sink);
                }
            }
        }

        for item in queued {
            let text = item.to_string();
            let mut sent = false;
            if let Some(ref mut sink) = ws_sink {
                if sink.send(Message::Text(text.clone().into())).await.is_ok() {
                    sent = true;
                } else {
                    ws_sink = None;
                }
            }
            if !sent {
                let mut hdrs = HashMap::new();
                hdrs.insert("x-hyperdeck-panel".to_string(), "1".to_string());
                hdrs.insert("content-type".to_string(), "application/json".to_string());
                let _ = link
                    .proxy_http("POST", "/agent/api/trackpad", &hdrs, text.into_bytes())
                    .await;
            }
        }
    }
}

async fn connect_trackpad_ws(
    link: &Arc<AgentLink>,
    target: &EndpointTarget,
) -> Result<
    futures_util::stream::SplitSink<
        tokio_tungstenite::WebSocketStream<
            tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
        >,
        Message,
    >,
    String,
> {
    let url = format!("{}/api/trackpad", target.ws_url);
    let mut req = url
        .into_client_request()
        .map_err(|e| format!("bad ws url: {}", e))?;
    let (app_v, dev_id, model, wv) = link.client_headers();
    let h = req.headers_mut();
    h.insert(
        "Authorization",
        format!("Bearer {}", target.token)
            .parse()
            .map_err(|_| "bad auth".to_string())?,
    );
    let _ = h.insert("X-HyperDeck-App", app_v.parse().unwrap());
    let _ = h.insert("X-HyperDeck-Device", dev_id.parse().unwrap());
    let _ = h.insert("X-HyperDeck-Model", model.parse().unwrap());
    let _ = h.insert("X-HyperDeck-WebView", wv.parse().unwrap());
    let _ = h.insert("X-HyperDeck-Platform", "android".parse().unwrap());

    let tls_cfg = Arc::new(pinned_tls_config(&target.fingerprint));
    let (ws, _) = tokio::time::timeout(
        Duration::from_secs(3),
        connect_async_tls_with_config(req, None, false, Some(Connector::Rustls(tls_cfg))),
    )
    .await
    .map_err(|_| "ws connect timeout".to_string())?
    .map_err(|e| format!("ws connect failed: {}", e))?;

    use futures_util::StreamExt;
    let (sink, mut stream) = ws.split();
    tokio::spawn(async move {
        while let Some(Ok(_)) = stream.next().await {}
    });
    Ok(sink)
}
