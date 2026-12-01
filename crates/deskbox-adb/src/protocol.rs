use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::time::Duration;
use thiserror::Error;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::time::timeout;

#[derive(Debug, Error)]
pub enum AdbError {
    #[error("adb server io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("adb protocol error: {0}")]
    Protocol(String),
    #[error("adb request timed out")]
    Timeout,
}

pub fn adb_server_addr() -> Option<SocketAddr> {
    if let Ok(sock) = std::env::var("ADB_SERVER_SOCKET") {
        let s = sock.trim();
        if let Some(rest) = s.strip_prefix("tcp:") {
            if let Ok(addr) = rest.parse::<SocketAddr>() {
                return Some(addr);
            }
        }
        if !s.is_empty() {
            return None;
        }
    }
    let host = std::env::var("ANDROID_ADB_SERVER_ADDRESS")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "127.0.0.1".to_string());
    let port: u16 = std::env::var("ANDROID_ADB_SERVER_PORT")
        .ok()
        .and_then(|s| s.parse::<u16>().ok())
        .filter(|&p| p > 0)
        .unwrap_or(5037);

    let ip = match host.as_str() {
        "localhost" | "127.0.0.1" => "127.0.0.1",
        "::1" | "[::1]" => "::1",
        other => return format!("{}:{}", other, port).parse().ok(),
    };
    format!("{}:{}", ip, port).parse().ok()
}

pub fn find_adb(configured: Option<&str>) -> Option<PathBuf> {
    if let Some(c) = configured.map(str::trim).filter(|s| !s.is_empty()) {
        let p = PathBuf::from(c);
        if p.is_file() {
            return Some(p);
        }
    }
    let home = std::env::var("HOME").unwrap_or_default();
    let mut candidates: Vec<PathBuf> = std::env::var("PATH")
        .unwrap_or_default()
        .split(':')
        .filter(|d| !d.is_empty())
        .map(|d| Path::new(d).join("adb"))
        .collect();
    if !home.is_empty() {
        candidates.push(Path::new(&home).join("Android/Sdk/platform-tools/adb"));
        candidates.push(Path::new(&home).join("Library/Android/sdk/platform-tools/adb"));
    }
    candidates.push(PathBuf::from("/Volumes/Drive/.system/homebrew/bin/adb"));
    candidates.push(PathBuf::from("/Volumes/Drive/.system/opt-homebrew/bin/adb"));
    candidates.push(PathBuf::from("/opt/homebrew/bin/adb"));
    candidates.push(PathBuf::from("/usr/local/bin/adb"));
    candidates.push(PathBuf::from("/usr/bin/adb"));
    candidates.push(PathBuf::from("/usr/lib/android-sdk/platform-tools/adb"));
    candidates.into_iter().find(|p| p.is_file())
}

pub async fn send_msg(stream: &mut TcpStream, msg: &str) -> Result<(), AdbError> {
    let payload = msg.as_bytes();
    let header = format!("{:04x}", payload.len());
    stream.write_all(header.as_bytes()).await?;
    stream.write_all(payload).await?;
    Ok(())
}

pub async fn read_status(stream: &mut TcpStream) -> Result<(), AdbError> {
    let mut buf = [0u8; 4];
    stream.read_exact(&mut buf).await?;
    match &buf {
        b"OKAY" => Ok(()),
        b"FAIL" => {
            let msg = read_length_prefixed(stream).await?;
            Err(AdbError::Protocol(msg))
        }
        other => Err(AdbError::Protocol(format!(
            "unexpected status {:?}",
            String::from_utf8_lossy(other)
        ))),
    }
}

pub async fn read_length_prefixed(stream: &mut TcpStream) -> Result<String, AdbError> {
    let mut len_buf = [0u8; 4];
    stream.read_exact(&mut len_buf).await?;
    let len_str = std::str::from_utf8(&len_buf)
        .map_err(|e| AdbError::Protocol(format!("invalid length header: {}", e)))?;
    let len = usize::from_str_radix(len_str, 16)
        .map_err(|e| AdbError::Protocol(format!("invalid hex length {:?}: {}", len_str, e)))?;
    if len > 16 * 1024 * 1024 {
        return Err(AdbError::Protocol(format!("frame too large: {}", len)));
    }
    let mut data = vec![0u8; len];
    stream.read_exact(&mut data).await?;
    Ok(String::from_utf8_lossy(&data).to_string())
}

pub fn parse_track_devices(payload: &str) -> Vec<String> {
    payload
        .lines()
        .filter_map(|line| {
            let mut parts = line.trim().split('\t');
            let serial = parts.next()?.trim();
            let state = parts.next()?.trim();
            if !serial.is_empty() && state == "device" {
                Some(serial.to_string())
            } else {
                None
            }
        })
        .collect()
}

pub fn parse_devices_l(payload: &str) -> HashMap<String, String> {
    let mut map = HashMap::new();
    for line in payload.lines() {
        let parts: Vec<&str> = line.split_whitespace().collect();
        if parts.len() > 1 {
            if let Some(tid) = parts
                .iter()
                .find_map(|p| p.strip_prefix("transport_id:"))
            {
                map.insert(parts[0].to_string(), tid.to_string());
            }
        }
    }
    map
}

pub async fn connect_and_request(addr: SocketAddr, req: &str, dur: Duration) -> Result<TcpStream, AdbError> {
    timeout(dur, async {
        let mut s = TcpStream::connect(addr).await?;
        let _ = s.set_nodelay(true);
        send_msg(&mut s, req).await?;
        read_status(&mut s).await?;
        Ok(s)
    })
    .await
    .map_err(|_| AdbError::Timeout)?
}

pub async fn connect_transport(addr: SocketAddr, serial: &str, dur: Duration) -> Result<TcpStream, AdbError> {
    connect_and_request(addr, &format!("host:transport:{}", serial), dur).await
}

pub async fn query_devices(addr: SocketAddr) -> Result<Vec<String>, AdbError> {
    timeout(Duration::from_secs(8), async {
        let mut s = connect_and_request(addr, "host:devices", Duration::from_secs(4)).await?;
        let body = read_length_prefixed(&mut s).await?;
        Ok(parse_track_devices(&body))
    })
    .await
    .map_err(|_| AdbError::Timeout)?
}

pub async fn query_devices_l(addr: SocketAddr) -> Result<HashMap<String, String>, AdbError> {
    timeout(Duration::from_secs(8), async {
        let mut s = connect_and_request(addr, "host:devices-l", Duration::from_secs(4)).await?;
        let body = read_length_prefixed(&mut s).await?;
        Ok(parse_devices_l(&body))
    })
    .await
    .map_err(|_| AdbError::Timeout)?
}

pub async fn shell(addr: SocketAddr, serial: &str, cmd: &str) -> Result<String, AdbError> {
    timeout(Duration::from_secs(8), async {
        let mut s = connect_transport(addr, serial, Duration::from_secs(4)).await?;
        send_msg(&mut s, &format!("shell:{}", cmd)).await?;
        read_status(&mut s).await?;
        let mut out = Vec::new();
        s.read_to_end(&mut out).await?;
        Ok(String::from_utf8_lossy(&out).to_string())
    })
    .await
    .map_err(|_| AdbError::Timeout)?
}

pub async fn reverse_list(addr: SocketAddr, serial: &str) -> Result<String, AdbError> {
    timeout(Duration::from_secs(8), async {
        let mut s = connect_transport(addr, serial, Duration::from_secs(4)).await?;
        send_msg(&mut s, "reverse:list-forward").await?;
        read_status(&mut s).await?;
        read_length_prefixed(&mut s).await
    })
    .await
    .map_err(|_| AdbError::Timeout)?
}

pub async fn reverse_forward(
    addr: SocketAddr,
    serial: &str,
    remote: &str,
    local: &str,
) -> Result<(), AdbError> {
    timeout(Duration::from_secs(8), async {
        let mut s = connect_transport(addr, serial, Duration::from_secs(4)).await?;
        send_msg(&mut s, &format!("reverse:forward:{};{}", remote, local)).await?;
        read_status(&mut s).await?;
        read_status(&mut s).await?;
        Ok(())
    })
    .await
    .map_err(|_| AdbError::Timeout)?
}

pub async fn reverse_killforward(
    addr: SocketAddr,
    serial: &str,
    remote: &str,
) -> Result<(), AdbError> {
    timeout(Duration::from_secs(4), async {
        let mut s = connect_transport(addr, serial, Duration::from_secs(2)).await?;
        send_msg(&mut s, &format!("reverse:killforward:{}", remote)).await?;
        read_status(&mut s).await?;
        read_status(&mut s).await?;
        Ok(())
    })
    .await
    .map_err(|_| AdbError::Timeout)?
}

pub async fn start_adb_server_once(adb_path: &Path) -> bool {
    let res = tokio::process::Command::new(adb_path)
        .arg("start-server")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .await;
    matches!(res, Ok(s) if s.success())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_track_devices_and_devices_l() {
        let raw = "emulator-5554\toffline\nadb-R58N6544QSK-AXbOuG._adb-tls-connect._tcp\tdevice\n";
        assert_eq!(
            parse_track_devices(raw),
            vec!["adb-R58N6544QSK-AXbOuG._adb-tls-connect._tcp"]
        );

        let dl = "adb-R58N6544QSK-AXbOuG._adb-tls-connect._tcp device product:a71nsxx model:SM_A715F device:a71 transport_id:4\n";
        let m = parse_devices_l(dl);
        assert_eq!(
            m.get("adb-R58N6544QSK-AXbOuG._adb-tls-connect._tcp").map(String::as_str),
            Some("4")
        );
    }
}
