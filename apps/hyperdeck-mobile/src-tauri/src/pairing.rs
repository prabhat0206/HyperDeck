use serde::Deserialize;
use std::collections::HashMap;
use url::Url;

use crate::models::{DiscoveredHost, PairedPc};
use crate::tls::{fingerprint_check, pinned_tls_config, probe_tls_certificate};

#[derive(Debug, Clone)]
pub struct PairLinkData {
    pub pc: String,
    pub fingerprint: String,
    pub port: u16,
    pub hosts: Vec<String>,
    pub code: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PairClaimResponse {
    pub enabled: bool,
    pub pc: Option<String>,
    pub port: Option<u16>,
    pub token: Option<String>,
    pub fingerprint: Option<String>,
    #[serde(default)]
    pub hosts: Vec<String>,
    #[serde(default)]
    pub macs: Vec<String>,
}

pub fn parse_pair_link(raw: &str) -> Result<PairLinkData, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("Empty pairing link".to_string());
    }

    let params_str = if let Some((_, frag)) = trimmed.split_once('#') {
        frag
    } else if let Some((_, q)) = trimmed.split_once('?') {
        q
    } else if trimmed.contains("fp=") && trimmed.contains("c=") {
        trimmed
    } else {
        return Err("Unrecognized pairing link format".to_string());
    };

    let mut map: HashMap<String, String> = HashMap::new();
    for (k, v) in url::form_urlencoded::parse(params_str.as_bytes()) {
        map.insert(k.into_owned(), v.into_owned());
    }

    if let Ok(parsed_url) = Url::parse(trimmed) {
        for (k, v) in parsed_url.query_pairs() {
            map.entry(k.into_owned()).or_insert_with(|| v.into_owned());
        }
    }

    let fp = map
        .get("fp")
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| s.len() == 64 && s.chars().all(|c| c.is_ascii_hexdigit()))
        .ok_or_else(|| "Pairing link missing valid certificate fingerprint".to_string())?;

    let code = map
        .get("c")
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "Pairing link missing claim code".to_string())?;

    let port: u16 = map
        .get("port")
        .and_then(|s| s.trim().parse::<u16>().ok())
        .filter(|&p| p >= 1024)
        .unwrap_or(8766);

    let hosts: Vec<String> = map
        .get("h")
        .map(|s| {
            s.split(',')
                .map(|x| x.trim().to_string())
                .filter(|x| !x.is_empty())
                .collect()
        })
        .unwrap_or_default();

    if hosts.is_empty() {
        return Err("Pairing link has no host addresses".to_string());
    }

    let pc = map
        .get("pc")
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "Computer".to_string());

    Ok(PairLinkData {
        pc,
        fingerprint: fp,
        port,
        hosts,
        code,
    })
}

pub async fn claim_pair_link(
    link: &PairLinkData,
    device_model: &str,
) -> Result<PairedPc, String> {
    let tls_cfg = pinned_tls_config(&link.fingerprint);
    let client = reqwest::Client::builder()
        .use_preconfigured_tls(tls_cfg)
        .timeout(std::time::Duration::from_secs(6))
        .build()
        .map_err(|e| format!("TLS client error: {}", e))?;

    let mut last_err = String::from("No host reachable");
    for host in &link.hosts {
        let url = format!("https://{}:{}/api/pair/claim", format_url_host(host), link.port);
        let res = client
            .post(&url)
            .header("X-HyperDeck-Model", device_model)
            .header("X-PhoneBox-Model", device_model)
            .header("X-HyperDeck-Platform", "android")
            .header("X-PhoneBox-Platform", "android")
            .json(&serde_json::json!({ "code": link.code }))
            .send()
            .await;
        match res {
            Ok(resp) if resp.status().is_success() => {
                let claim: PairClaimResponse = resp
                    .json()
                    .await
                    .map_err(|e| format!("Invalid pairing response: {}", e))?;
                let token = claim
                    .token
                    .filter(|t| !t.is_empty())
                    .ok_or_else(|| "Server did not return pairing token".to_string())?;
                let fingerprint = claim
                    .fingerprint
                    .unwrap_or_else(|| link.fingerprint.clone())
                    .to_ascii_lowercase();
                let mut hosts = claim.hosts;
                if !hosts.iter().any(|h| h == host) {
                    hosts.insert(0, host.clone());
                }
                let name = claim.pc.unwrap_or_else(|| link.pc.clone());
                return Ok(PairedPc {
                    id: pc_id_for(&fingerprint, &name),
                    name,
                    hosts,
                    preferred_host: Some(host.clone()),
                    port: claim.port.unwrap_or(link.port),
                    token,
                    fingerprint,
                    macs: claim.macs,
                });
            }
            Ok(resp) => {
                last_err = if resp.status().as_u16() == 403 {
                    "Pairing code rejected or expired".to_string()
                } else {
                    format!("Pairing failed on {} (HTTP {})", host, resp.status())
                };
            }
            Err(e) => {
                last_err = format!("{}: {}", host, e);
            }
        }
    }
    Err(last_err)
}

pub async fn discover_lan_hosts(port: u16, local_ips: &[String]) -> Vec<DiscoveredHost> {
    let mut candidates = Vec::new();
    for raw_ip in local_ips {
        if let Ok(ip) = raw_ip.trim().parse::<std::net::Ipv4Addr>() {
            let oct = ip.octets();
            if oct[0] == 127 || (oct[0] == 169 && oct[1] == 254) {
                continue;
            }
            for host_byte in 1u8..=254u8 {
                if host_byte == oct[3] {
                    continue;
                }
                candidates.push(format!("{}.{}.{}.{}", oct[0], oct[1], oct[2], host_byte));
            }
        }
    }
    candidates.sort();
    candidates.dedup();

    let sem = std::sync::Arc::new(tokio::sync::Semaphore::new(48));
    let mut set = tokio::task::JoinSet::new();
    for host in candidates {
        let permit = sem.clone();
        set.spawn(async move {
            let _p = permit.acquire_owned().await.ok()?;
            let info = probe_tls_certificate(&host, port, 400).await?;
            let name = info.common_name?;
            let check = fingerprint_check(&info.fingerprint);
            Some(DiscoveredHost {
                host,
                port,
                name,
                check,
                fingerprint: info.fingerprint,
            })
        });
    }

    let mut found = Vec::new();
    while let Some(res) = set.join_next().await {
        if let Ok(Some(item)) = res {
            found.push(item);
        }
    }
    found.sort_by(|a, b| a.name.cmp(&b.name).then(a.host.cmp(&b.host)));
    found
}

pub fn pc_id_for(fingerprint: &str, name: &str) -> String {
    let prefix: String = fingerprint.chars().take(12).collect();
    let slug: String = name
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .take(16)
        .collect();
    if slug.is_empty() {
        format!("pc-{}", prefix)
    } else {
        format!("{}-{}", slug.to_ascii_lowercase(), prefix)
    }
}

pub fn format_url_host(host: &str) -> String {
    if host.contains(':') && !host.starts_with('[') {
        format!("[{}]", host)
    } else {
        host.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_hyperdeck_and_legacy_pair_links() {
        let fp = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        let hd = format!(
            "hyperdeck://pair/#v=1&pc=Mac%20Studio&fp={}&port=8766&h=192.168.1.5,10.0.0.2&c=SECRET123",
            fp
        );
        let parsed = parse_pair_link(&hd).unwrap();
        assert_eq!(parsed.pc, "Mac Studio");
        assert_eq!(parsed.port, 8766);
        assert_eq!(parsed.hosts, vec!["192.168.1.5", "10.0.0.2"]);
        assert_eq!(parsed.code, "SECRET123");

        let legacy = format!(
            "https://ersinkoc.github.io/phonebox/pair/#v=1&pc=Mac&fp={}&port=8766&h=192.168.1.5&c=XYZ",
            fp
        );
        let p2 = parse_pair_link(&legacy).unwrap();
        assert_eq!(p2.pc, "Mac");
        assert_eq!(p2.code, "XYZ");
    }
}
