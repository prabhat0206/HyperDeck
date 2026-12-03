use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use qrcode::{QrCode, render::svg};
use rand::RngCore;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::Mutex;
use subtle::ConstantTimeEq;

pub const LIFETIME_MS: i64 = 5 * 60_000;
pub const MAX_FAILURES: usize = 10;

struct PairingState {
    code: Option<Vec<u8>>,
    expires_at: i64,
    failures: usize,
    attempt: i64,
}

pub struct PairingCodes {
    inner: Mutex<PairingState>,
    claims: AtomicI64,
}

impl Default for PairingCodes {
    fn default() -> Self {
        Self::new()
    }
}

impl PairingCodes {
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(PairingState {
                code: None,
                expires_at: 0,
                failures: 0,
                attempt: 0,
            }),
            claims: AtomicI64::new(0),
        }
    }

    pub fn claims(&self) -> i64 {
        self.claims.load(Ordering::Acquire)
    }

    pub fn start(&self, now_ms: i64) -> (String, i64, i64) {
        let mut bytes = [0u8; 16];
        rand::rngs::OsRng.fill_bytes(&mut bytes);
        let code = URL_SAFE_NO_PAD.encode(bytes);
        let mut guard = self.inner.lock().unwrap();
        guard.code = Some(code.as_bytes().to_vec());
        guard.expires_at = now_ms + LIFETIME_MS;
        guard.failures = 0;
        guard.attempt += 1;
        (code, guard.expires_at, guard.attempt)
    }

    pub fn cancel(&self, attempt: i64) {
        let mut guard = self.inner.lock().unwrap();
        if guard.attempt == attempt {
            guard.code = None;
        }
    }

    pub fn claim(&self, code: Option<&str>, now_ms: i64) -> bool {
        let Some(code) = code.filter(|c| !c.is_empty() && c.len() <= 64) else {
            return false;
        };
        let mut guard = self.inner.lock().unwrap();
        let Some(ref expected) = guard.code else {
            return false;
        };
        if now_ms > guard.expires_at {
            guard.code = None;
            return false;
        }
        let eq = code.as_bytes().ct_eq(expected.as_slice()).unwrap_u8() == 1;
        if !eq {
            guard.failures += 1;
            if guard.failures >= MAX_FAILURES {
                guard.code = None;
            }
            return false;
        }
        guard.code = None;
        self.claims.fetch_add(1, Ordering::AcqRel);
        true
    }

    pub fn link(pc: &str, fingerprint: &str, port: i32, hosts: &[String], code: &str) -> String {
        let encoded_pc = pct_encode(pc);
        let encoded_hosts: Vec<String> = hosts.iter().map(|h| pct_encode(h)).collect();
        format!(
            "hyperdeck://pair/#v=1&pc={}&fp={}&port={}&h={}&c={}",
            encoded_pc,
            fingerprint,
            port,
            encoded_hosts.join(","),
            code
        )
    }

    pub fn check(fingerprint: &str) -> String {
        if fingerprint.len() < 8 {
            fingerprint.to_ascii_uppercase()
        } else {
            format!(
                "{} {}",
                fingerprint[..4].to_ascii_uppercase(),
                fingerprint[4..8].to_ascii_uppercase()
            )
        }
    }

    pub fn svg(text: &str) -> String {
        match QrCode::with_error_correction_level(text.as_bytes(), qrcode::EcLevel::M) {
            Ok(qr) => qr
                .render::<svg::Color>()
                .quiet_zone(true)
                .min_dimensions(256, 256)
                .dark_color(svg::Color("#000000"))
                .light_color(svg::Color("#ffffff"))
                .build(),
            Err(_) => String::new(),
        }
    }
}

fn pct_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(*b as char);
        } else {
            out.push_str(&format!("%{:02X}", b));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pairing_code_lifecycle_and_qr_svg() {
        let pc = PairingCodes::new();
        let (code, exp, attempt) = pc.start(1000);
        assert!(exp > 1000);
        assert_eq!(attempt, 1);
        assert!(!pc.claim(Some("wrong"), 1500));
        assert!(pc.claim(Some(&code), 1500));
        assert_eq!(pc.claims(), 1);
        // Single-use
        assert!(!pc.claim(Some(&code), 1600));

        let link = PairingCodes::link("Mac Studio", "deadbeef", 8766, &["192.168.1.10".into()], &code);
        assert!(link.starts_with("hyperdeck://pair/#v=1&pc=Mac%20Studio&fp=deadbeef&port=8766"));
        let svg = PairingCodes::svg(&link);
        assert!(svg.contains("<svg"));
        assert!(svg.contains("#000000"));
    }
}
