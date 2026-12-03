use futures_util::StreamExt;
use std::sync::Arc;
use std::time::Duration;

use crate::transport::{AgentLink, EndpointTarget};

pub async fn run_agent_stream_loop(link: Arc<AgentLink>) {
    let wake = link.stream_wake();
    let mut backoff_ms = 500u64;

    loop {
        if link.is_paused() {
            wake.notified().await;
            continue;
        }

        let targets = link.resolve_targets(true);
        if targets.is_empty() {
            tokio::select! {
                _ = wake.notified() => {}
                _ = tokio::time::sleep(Duration::from_secs(2)) => {}
            }
            continue;
        }

        let gen_at_start = link.transport_generation();
        let mut any_connected = false;

        for target in targets {
            if link.is_paused() || link.transport_generation() != gen_at_start {
                break;
            }
            match stream_one(&link, &target, gen_at_start).await {
                StreamOutcome::ConnectedThenClosed => {
                    any_connected = true;
                    backoff_ms = 500;
                    break;
                }
                StreamOutcome::ConnectFailed => {
                    link.mark_target_result(&target, false);
                }
            }
        }

        if link.is_paused() {
            continue;
        }
        if !any_connected {
            backoff_ms = (backoff_ms * 2).min(5000);
        }
        tokio::select! {
            _ = wake.notified() => { backoff_ms = 500; }
            _ = tokio::time::sleep(Duration::from_millis(backoff_ms)) => {}
        }
    }
}

enum StreamOutcome {
    ConnectedThenClosed,
    ConnectFailed,
}

async fn stream_one(
    link: &Arc<AgentLink>,
    target: &EndpointTarget,
    expected_gen: u64,
) -> StreamOutcome {
    let (app_v, dev_id, model, wv) = link.client_headers();
    let url = format!("{}/api/stream", target.base_url);
    let resp = match target
        .client
        .get(&url)
        .header("Authorization", format!("Bearer {}", target.token))
        .header("Accept", "text/event-stream")
        .header("X-HyperDeck-App", &app_v)
        .header("X-PhoneBox-App", &app_v)
        .header("X-HyperDeck-Device", &dev_id)
        .header("X-PhoneBox-Device", &dev_id)
        .header("X-HyperDeck-Model", &model)
        .header("X-PhoneBox-Model", &model)
        .header("X-HyperDeck-WebView", &wv)
        .header("X-PhoneBox-WebView", &wv)
        .header("X-HyperDeck-Platform", "android")
        .header("X-PhoneBox-Platform", "android")
        .send()
        .await
    {
        Ok(r) if r.status().is_success() => r,
        _ => return StreamOutcome::ConnectFailed,
    };

    link.mark_target_result(target, true);
    if target.kind == "usb" {
        link.sync_pair_over_usb_async(target.clone());
    }
    link.emit_stream("open", "");

    let wake = link.stream_wake();
    let mut stream = resp.bytes_stream();
    let mut buf = Vec::<u8>::with_capacity(8192);
    let mut parser = SseFrameParser::default();

    loop {
        if link.is_paused() || link.transport_generation() != expected_gen {
            break;
        }
        let next = tokio::select! {
            _ = wake.notified() => {
                if link.is_paused() || link.transport_generation() != expected_gen {
                    break;
                }
                continue;
            }
            chunk = tokio::time::timeout(Duration::from_secs(45), stream.next()) => chunk,
        };

        match next {
            Ok(Some(Ok(bytes))) => {
                buf.extend_from_slice(&bytes);
                for frame in parser.drain_frames(&mut buf) {
                    if let Some(ev) = frame.event.as_deref() {
                        link.emit_stream(ev, &frame.data);
                    }
                }
            }
            _ => break,
        }
    }

    link.emit_stream("close", "");
    StreamOutcome::ConnectedThenClosed
}

pub async fn run_bridge_stream_loop(link: Arc<AgentLink>) {
    let wake = link.bridge_wake();
    let mut last_id: Option<String> = None;
    let mut backoff_ms = 1000u64;

    loop {
        if !link.bridge_prefs().clipboard_enabled {
            wake.notified().await;
            continue;
        }

        let targets = link.resolve_targets(true);
        if targets.is_empty() {
            tokio::select! {
                _ = wake.notified() => {}
                _ = tokio::time::sleep(Duration::from_secs(3)) => {}
            }
            continue;
        }

        let gen_at_start = link.transport_generation();
        let mut connected = false;

        for target in targets {
            if !link.bridge_prefs().clipboard_enabled
                || link.transport_generation() != gen_at_start
            {
                break;
            }
            let (app_v, dev_id, model, wv) = link.client_headers();
            let url = format!("{}/api/bridge/stream", target.base_url);
            let mut req = target
                .client
                .get(&url)
                .header("Authorization", format!("Bearer {}", target.token))
                .header("Accept", "text/event-stream")
                .header("X-HyperDeck-App", &app_v)
                .header("X-PhoneBox-App", &app_v)
                .header("X-HyperDeck-Device", &dev_id)
                .header("X-PhoneBox-Device", &dev_id)
                .header("X-HyperDeck-Model", &model)
                .header("X-PhoneBox-Model", &model)
                .header("X-HyperDeck-WebView", &wv)
                .header("X-PhoneBox-WebView", &wv)
                .header("X-HyperDeck-Platform", "android")
                .header("X-PhoneBox-Platform", "android");
            if let Some(ref lid) = last_id {
                req = req.header("Last-Event-ID", lid);
            }
            let resp = match req.send().await {
                Ok(r) if r.status().is_success() => r,
                _ => {
                    link.mark_target_result(&target, false);
                    continue;
                }
            };
            link.mark_target_result(&target, true);
            connected = true;
            backoff_ms = 1000;

            let mut stream = resp.bytes_stream();
            let mut buf = Vec::<u8>::with_capacity(4096);
            let mut parser = SseFrameParser::default();

            loop {
                if !link.bridge_prefs().clipboard_enabled
                    || link.transport_generation() != gen_at_start
                {
                    break;
                }
                let next = tokio::select! {
                    _ = wake.notified() => {
                        if !link.bridge_prefs().clipboard_enabled || link.transport_generation() != gen_at_start {
                            break;
                        }
                        continue;
                    }
                    chunk = tokio::time::timeout(Duration::from_secs(45), stream.next()) => chunk,
                };
                match next {
                    Ok(Some(Ok(bytes))) => {
                        buf.extend_from_slice(&bytes);
                        for frame in parser.drain_frames(&mut buf) {
                            if let Some(id) = frame.id {
                                last_id = Some(id);
                            }
                            if let Some(ev) = frame.event.as_deref() {
                                link.emit_bridge(ev, &frame.data);
                            }
                        }
                    }
                    _ => break,
                }
            }
            break;
        }

        if !link.bridge_prefs().clipboard_enabled {
            continue;
        }
        if !connected {
            backoff_ms = (backoff_ms * 2).min(8000);
        }
        tokio::select! {
            _ = wake.notified() => { backoff_ms = 1000; }
            _ = tokio::time::sleep(Duration::from_millis(backoff_ms)) => {}
        }
    }
}

#[derive(Default)]
struct SseFrameParser {
    event: Option<String>,
    id: Option<String>,
    data_lines: Vec<String>,
}

struct ParsedSseFrame {
    id: Option<String>,
    event: Option<String>,
    data: String,
}

impl SseFrameParser {
    fn drain_frames(&mut self, buf: &mut Vec<u8>) -> Vec<ParsedSseFrame> {
        let mut out = Vec::new();
        while let Some(pos) = buf.iter().position(|&b| b == b'\n') {
            let mut line = String::from_utf8_lossy(&buf[..pos]).to_string();
            buf.drain(..=pos);
            if line.ends_with('\r') {
                line.pop();
            }
            if line.is_empty() {
                if !self.data_lines.is_empty() || self.event.is_some() {
                    out.push(ParsedSseFrame {
                        id: self.id.take(),
                        event: self.event.take(),
                        data: self.data_lines.join("\n"),
                    });
                    self.data_lines.clear();
                } else {
                    self.event = None;
                    self.id = None;
                }
                continue;
            }
            if line.starts_with(':') {
                continue;
            }
            let (field, value) = match line.split_once(':') {
                Some((f, v)) => (f, v.strip_prefix(' ').unwrap_or(v)),
                None => (line.as_str(), ""),
            };
            match field {
                "event" => self.event = Some(value.to_string()),
                "id" => self.id = Some(value.to_string()),
                "data" => self.data_lines.push(value.to_string()),
                _ => {}
            }
        }
        out
    }
}
