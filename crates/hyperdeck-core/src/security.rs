use p12_keystore::{Certificate, EncryptionAlgorithm, KeyStore, KeyStoreEntry, MacAlgorithm, PrivateKeyChain};
use rcgen::{CertificateParams, DnType, ExtendedKeyUsagePurpose, IsCa, KeyPair, KeyUsagePurpose};
use regex::Regex;
use rustls::ServerConfig;
use rustls_pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::ffi::CStr;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpListener};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, RwLock};
use subtle::ConstantTimeEq;

use crate::config::LanConfig;
use crate::helpers::format_mac;
use crate::paths::{restrict_to_owner, write_private_atomic};

pub const HYPERDECK_USB_PACKAGE: &str = "com.prabhat.hyperdeck.panel";
pub const LEGACY_USB_PACKAGE: &str = "net.oxog.phonebox.deskpanel";
pub const USB_PACKAGE: &str = HYPERDECK_USB_PACKAGE;
pub const USB_KEY_URI: &str = "content://com.prabhat.hyperdeck.panel.usb/key";
pub const USB_PIN_URI: &str = "content://com.prabhat.hyperdeck.panel.usb/pin";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AndroidCompanionSpec {
    pub package: &'static str,
    pub key_uri: &'static str,
    pub pin_uri: &'static str,
    pub main_activity: &'static str,
    pub home_alias: &'static str,
}

pub const ANDROID_COMPANIONS: [AndroidCompanionSpec; 2] = [
    AndroidCompanionSpec {
        package: HYPERDECK_USB_PACKAGE,
        key_uri: "content://com.prabhat.hyperdeck.panel.usb/key",
        pin_uri: "content://com.prabhat.hyperdeck.panel.usb/pin",
        main_activity: "com.prabhat.hyperdeck.panel/.MainActivity",
        home_alias: "com.prabhat.hyperdeck.panel/.HomeAlias",
    },
    AndroidCompanionSpec {
        package: LEGACY_USB_PACKAGE,
        key_uri: "content://net.oxog.phonebox.deskpanel.usb/key",
        pin_uri: "content://net.oxog.phonebox.deskpanel.usb/pin",
        main_activity: "net.oxog.phonebox.deskpanel/.MainActivity",
        home_alias: "net.oxog.phonebox.deskpanel/.HomeAlias",
    },
];

static HYPERDECK_PROVIDER_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?m)^\s*\[com\.prabhat\.hyperdeck\.panel\.usb\]:\s*\r?\n\s*Provider\{[0-9a-f]+ com\.prabhat\.hyperdeck\.panel/(?:\.|com\.prabhat\.hyperdeck\.panel\.)UsbKeyProvider\}").unwrap()
});
static OWNED_PROVIDER_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?m)^\s*\[net\.oxog\.phonebox\.deskpanel\.usb\]:\s*\r?\n\s*Provider\{[0-9a-f]+ net\.oxog\.phonebox\.deskpanel/(?:\.|net\.oxog\.phonebox\.deskpanel\.)UsbKeyProvider\}").unwrap()
});
static VERSION_NAME_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"versionName=([0-9][0-9A-Za-z.+-]{0,30})").unwrap());
static KEY_ROW_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?m)\bkey=([A-Za-z0-9_-]{32,128})\s*$").unwrap());
static VPN_CONTAINER_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\b(tun|tap|utun|wg)\d*\b|\b(docker|virbr)\w*|\bveth[0-9a-f]*\b|\bbr-[0-9a-f]{12}\b").unwrap()
});

#[derive(Clone)]
pub struct LanCertificate {
    pub cert_chain: Vec<CertificateDer<'static>>,
    pub key_der: Vec<u8>,
    pub fingerprint: String,
}

impl LanCertificate {
    pub fn load_or_create(config_dir: &Path) -> anyhow::Result<Self> {
        let cert_path = config_dir.join("lan-cert.pfx");
        if cert_path.exists() {
            restrict_to_owner(&cert_path);
            if let Ok(bytes) = std::fs::read(&cert_path) {
                if let Ok(loaded) = Self::from_pkcs12(&bytes) {
                    return Ok(loaded);
                }
            }
        }

        let created = Self::generate_self_signed()?;
        let pfx_bytes = created.to_pkcs12()?;
        std::fs::create_dir_all(config_dir)?;
        write_private_atomic(&cert_path, &pfx_bytes)?;
        Ok(created)
    }

    pub fn from_pkcs12(bytes: &[u8]) -> anyhow::Result<Self> {
        if let Ok(ks) = KeyStore::from_pkcs12(bytes, "") {
            if let Some((_, chain)) = ks.private_key_chain() {
                if !chain.chain().is_empty() {
                    let cert_chain: Vec<CertificateDer<'static>> = chain
                        .chain()
                        .iter()
                        .map(|c| CertificateDer::from(c.as_der().to_vec()))
                        .collect();
                    let fingerprint = sha256_hex(cert_chain[0].as_ref());
                    return Ok(Self {
                        cert_chain,
                        key_der: chain.key().to_vec(),
                        fingerprint,
                    });
                }
            }
        }
        Self::from_pkcs12_null_password(bytes)
    }

    /// Parses PKCS#12 archives exported with a null (0-byte) password, such as
    /// `.NET` `X509Certificate2.Export(X509ContentType.Pfx)`.
    fn from_pkcs12_null_password(bytes: &[u8]) -> anyhow::Result<Self> {
        use cbc::cipher::{block_padding::Pkcs7, BlockDecryptMut, KeyIvInit};
        use cms::encrypted_data::EncryptedData;
        use der::asn1::{ContextSpecific, ObjectIdentifier, OctetString};
        use der::{Decode, Encode};
        use des::TdesEde3;
        use hmac::Mac;
        use pkcs12::authenticated_safe::AuthenticatedSafe;
        use pkcs12::cert_type::CertBag;
        use pkcs12::kdf::{derive_key, Pkcs12KeyType};
        use pkcs12::pbe_params::{EncryptedPrivateKeyInfo, Pkcs12PbeParams};
        use pkcs12::pfx::{Pfx, Version};
        use pkcs12::safe_bag::SafeContents;
        use rc2::Rc2;
        use sha1::Sha1;

        const OID_SHA1: ObjectIdentifier = ObjectIdentifier::new_unwrap("1.3.14.3.2.26");
        const OID_SHA256: ObjectIdentifier = ObjectIdentifier::new_unwrap("2.16.840.1.101.3.4.2.1");
        const OID_DATA: ObjectIdentifier = ObjectIdentifier::new_unwrap("1.2.840.113549.1.7.1");
        const OID_ENC_DATA: ObjectIdentifier = ObjectIdentifier::new_unwrap("1.2.840.113549.1.7.6");
        const OID_PBE_3DES: ObjectIdentifier =
            ObjectIdentifier::new_unwrap("1.2.840.113549.1.12.1.3");
        const OID_PBE_RC2_40: ObjectIdentifier =
            ObjectIdentifier::new_unwrap("1.2.840.113549.1.12.1.6");
        const OID_KEY_BAG: ObjectIdentifier =
            ObjectIdentifier::new_unwrap("1.2.840.113549.1.12.10.1.1");
        const OID_SHROUDED_KEY_BAG: ObjectIdentifier =
            ObjectIdentifier::new_unwrap("1.2.840.113549.1.12.10.1.2");
        const OID_CERT_BAG: ObjectIdentifier =
            ObjectIdentifier::new_unwrap("1.2.840.113549.1.12.10.1.3");
        const OID_X509_CERT: ObjectIdentifier =
            ObjectIdentifier::new_unwrap("1.2.840.113549.1.9.22.1");

        let pbe1_decrypt =
            |alg_oid: ObjectIdentifier, params_der: &[u8], data: &[u8]| -> anyhow::Result<Vec<u8>> {
                let p = Pkcs12PbeParams::from_der(params_der)?;
                let salt = p.salt.as_bytes();
                let iters = p.iterations.max(1);
                let iv = derive_key::<Sha1>(&[], salt, Pkcs12KeyType::Iv, iters, 8);
                match alg_oid {
                    OID_PBE_3DES => {
                        let key =
                            derive_key::<Sha1>(&[], salt, Pkcs12KeyType::EncryptionKey, iters, 24);
                        let dec = cbc::Decryptor::<TdesEde3>::new_from_slices(&key, &iv)
                            .map_err(|_| anyhow::anyhow!("invalid 3DES key/iv"))?;
                        dec.decrypt_padded_vec_mut::<Pkcs7>(data)
                            .map_err(|_| anyhow::anyhow!("PKCS#12 3DES unpad error"))
                    }
                    OID_PBE_RC2_40 => {
                        let key =
                            derive_key::<Sha1>(&[], salt, Pkcs12KeyType::EncryptionKey, iters, 5);
                        let dec = cbc::Decryptor::<Rc2>::new_from_slices(&key, &iv)
                            .map_err(|_| anyhow::anyhow!("invalid RC2 key/iv"))?;
                        dec.decrypt_padded_vec_mut::<Pkcs7>(data)
                            .map_err(|_| anyhow::anyhow!("PKCS#12 RC2 unpad error"))
                    }
                    other => anyhow::bail!("unsupported PKCS#12 PBE scheme: {}", other),
                }
            };

        let pfx = Pfx::from_der(bytes)?;
        if pfx.version != Version::V3 {
            anyhow::bail!("unsupported PKCS#12 version");
        }

        if let Some(mac_data) = pfx.mac_data {
            let auth_bytes = pfx.auth_safe.content.value();
            let salt = mac_data.mac_salt.as_bytes();
            let iters = mac_data.iterations.max(1);
            let expected = mac_data.mac.digest.as_bytes();
            match mac_data.mac.algorithm.oid {
                OID_SHA1 => {
                    let key = derive_key::<Sha1>(&[], salt, Pkcs12KeyType::Mac, iters, 20);
                    let mut mac = hmac::Hmac::<Sha1>::new_from_slice(&key)
                        .map_err(|_| anyhow::anyhow!("invalid HMAC key"))?;
                    mac.update(auth_bytes);
                    mac.verify_slice(expected)
                        .map_err(|_| anyhow::anyhow!("PKCS#12 SHA-1 MAC mismatch"))?;
                }
                OID_SHA256 => {
                    let key = derive_key::<Sha256>(&[], salt, Pkcs12KeyType::Mac, iters, 32);
                    let mut mac = hmac::Hmac::<Sha256>::new_from_slice(&key)
                        .map_err(|_| anyhow::anyhow!("invalid HMAC key"))?;
                    mac.update(auth_bytes);
                    mac.verify_slice(expected)
                        .map_err(|_| anyhow::anyhow!("PKCS#12 SHA-256 MAC mismatch"))?;
                }
                other => anyhow::bail!("unsupported PKCS#12 MAC algorithm: {}", other),
            }
        }

        if pfx.auth_safe.content_type != OID_DATA {
            anyhow::bail!("unsupported PKCS#12 authSafe content type");
        }
        let auth_octet = OctetString::from_der(&pfx.auth_safe.content.to_der()?)?;
        let safes: AuthenticatedSafe = AuthenticatedSafe::from_der(auth_octet.as_bytes())?;

        let mut cert_chain: Vec<CertificateDer<'static>> = Vec::new();
        let mut key_der: Option<Vec<u8>> = None;

        for ci in safes {
            let ci_bytes = match ci.content_type {
                t if t == OID_DATA => {
                    OctetString::from_der(&ci.content.to_der()?)?.into_bytes()
                }
                t if t == OID_ENC_DATA => {
                    let enc = EncryptedData::from_der(&ci.content.to_der()?)?;
                    if let Some(encrypted) = enc.enc_content_info.encrypted_content {
                        let params = enc
                            .enc_content_info
                            .content_enc_alg
                            .parameters
                            .as_ref()
                            .ok_or_else(|| anyhow::anyhow!("missing PBE parameters"))?
                            .to_der()?;
                        pbe1_decrypt(
                            enc.enc_content_info.content_enc_alg.oid,
                            &params,
                            encrypted.as_bytes(),
                        )?
                    } else {
                        Vec::new()
                    }
                }
                other => anyhow::bail!("unsupported PKCS#12 safe content type: {}", other),
            };

            let bags = SafeContents::from_der(&ci_bytes)?;
            for bag in bags {
                if bag.bag_id == OID_CERT_BAG {
                    let cs: ContextSpecific<CertBag> = ContextSpecific::from_der(&bag.bag_value)?;
                    if cs.value.cert_id == OID_X509_CERT {
                        cert_chain.push(CertificateDer::from(cs.value.cert_value.into_bytes()));
                    }
                } else if bag.bag_id == OID_SHROUDED_KEY_BAG {
                    let cs: ContextSpecific<EncryptedPrivateKeyInfo> =
                        ContextSpecific::from_der(&bag.bag_value)?;
                    let params = cs
                        .value
                        .encryption_algorithm
                        .parameters
                        .as_ref()
                        .ok_or_else(|| anyhow::anyhow!("missing key PBE parameters"))?
                        .to_der()?;
                    let plain = pbe1_decrypt(
                        cs.value.encryption_algorithm.oid,
                        &params,
                        cs.value.encrypted_data.as_bytes(),
                    )?;
                    key_der = Some(plain);
                } else if bag.bag_id == OID_KEY_BAG {
                    let cs: ContextSpecific<der::Any> = ContextSpecific::from_der(&bag.bag_value)?;
                    key_der = Some(cs.value.to_der()?);
                }
            }
        }

        if cert_chain.is_empty() {
            anyhow::bail!("missing certificate in PKCS#12");
        }
        let key_der = key_der.ok_or_else(|| anyhow::anyhow!("missing private key in PKCS#12"))?;
        let fingerprint = sha256_hex(cert_chain[0].as_ref());
        Ok(Self {
            cert_chain,
            key_der,
            fingerprint,
        })
    }

    pub fn generate_self_signed() -> anyhow::Result<Self> {
        let key_pair = KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256)?;
        let mut params = CertificateParams::default();
        params.distinguished_name.push(
            DnType::CommonName,
            format!("HyperDeck agent ({})", machine_name()),
        );
        params.is_ca = IsCa::NoCa;
        params.key_usages = vec![KeyUsagePurpose::DigitalSignature];
        params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];

        let now = chrono::Utc::now();
        let yesterday = now - chrono::Duration::days(1);
        let future = now + chrono::Duration::days(365 * 20);
        use chrono::Datelike;
        params.not_before = rcgen::date_time_ymd(
            yesterday.year(),
            yesterday.month() as u8,
            yesterday.day() as u8,
        );
        params.not_after = rcgen::date_time_ymd(
            future.year(),
            future.month() as u8,
            future.day() as u8,
        );

        let cert = params.self_signed(&key_pair)?;
        let cert_der = cert.der().to_vec();
        let key_der = key_pair.serialize_der();
        let fingerprint = sha256_hex(&cert_der);
        Ok(Self {
            cert_chain: vec![CertificateDer::from(cert_der)],
            key_der,
            fingerprint,
        })
    }

    pub fn to_pkcs12(&self) -> anyhow::Result<Vec<u8>> {
        let mut ks = KeyStore::new();
        let p12_certs: Vec<Certificate> = self
            .cert_chain
            .iter()
            .map(|c| Certificate::from_der(c.as_ref()))
            .collect::<Result<Vec<_>, _>>()?;
        let chain = PrivateKeyChain::new(&self.key_der, b"hyperdeck".to_vec(), p12_certs);
        ks.add_entry("hyperdeck", KeyStoreEntry::PrivateKeyChain(chain));
        let bytes = ks
            .writer("")
            .encryption_algorithm(EncryptionAlgorithm::PbeWithShaAnd3KeyTripleDesCbc)
            .encryption_iterations(2000)
            .mac_algorithm(MacAlgorithm::HmacSha1)
            .mac_iterations(2000)
            .write()?;
        Ok(bytes)
    }

    pub fn rustls_config(&self) -> anyhow::Result<Arc<ServerConfig>> {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(self.key_der.clone()));
        let mut cfg = ServerConfig::builder()
            .with_no_client_auth()
            .with_single_cert(self.cert_chain.clone(), key)?;
        cfg.alpn_protocols = vec![b"http/1.1".to_vec()];
        Ok(Arc::new(cfg))
    }
}

pub fn is_public_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_public_v4(v4),
        IpAddr::V6(v6) => {
            if let Some(mapped) = v6.to_ipv4_mapped() {
                return is_public_v4(mapped);
            }
            if v6.is_loopback() || v6.is_unspecified() || v6.is_multicast() {
                return false;
            }
            let s = v6.segments();
            // Unique local fc00::/7, link-local fe80::/10
            if (s[0] & 0xfe00) == 0xfc00 || (s[0] & 0xffc0) == 0xfe80 {
                return false;
            }
            // Global unicast 2000::/3
            if (s[0] & 0xe000) != 0x2000 {
                return false;
            }
            // Teredo 2001:0000::/32, benchmarking 2001:0002::/48, docs 2001:0db8::/32
            if s[0] == 0x2001 && (s[1] == 0x0000 || (s[1] == 0x0002 && s[2] == 0x0000) || s[1] == 0x0db8) {
                return false;
            }
            // 3fff::/20 docs
            if s[0] == 0x3fff && (s[1] & 0xf000) == 0 {
                return false;
            }
            // 2002::/16 6to4
            if s[0] == 0x2002 {
                let embedded = Ipv4Addr::new(
                    (s[1] >> 8) as u8,
                    (s[1] & 0xff) as u8,
                    (s[2] >> 8) as u8,
                    (s[2] & 0xff) as u8,
                );
                return is_public_v4(embedded);
            }
            let _ = Ipv6Addr::LOCALHOST;
            true
        }
    }
}

fn is_public_v4(ip: Ipv4Addr) -> bool {
    let b = ip.octets();
    if b[0] == 0 || b[0] == 10 || b[0] == 127 {
        return false;
    }
    if b[0] == 100 && (b[1] & 0xc0) == 64 {
        return false;
    }
    if b[0] == 169 && b[1] == 254 {
        return false;
    }
    if b[0] == 172 && (16..=31).contains(&b[1]) {
        return false;
    }
    if b[0] == 192 && b[1] == 168 {
        return false;
    }
    if b[0] == 192 && b[1] == 0 && (b[2] == 0 || b[2] == 2) {
        return false;
    }
    if b[0] == 198 && (b[1] == 18 || b[1] == 19 || (b[1] == 51 && b[2] == 100)) {
        return false;
    }
    if b[0] == 203 && b[1] == 0 && b[2] == 113 {
        return false;
    }
    if b[0] >= 224 {
        return false;
    }
    true
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(64);
    for b in digest {
        out.push_str(&format!("{:02x}", b));
    }
    out
}

pub fn machine_name() -> String {
    let mut buf = [0u8; 256];
    let ok = unsafe { libc::gethostname(buf.as_mut_ptr() as *mut libc::c_char, buf.len()) } == 0;
    if ok {
        if let Ok(cstr) = unsafe { CStr::from_ptr(buf.as_ptr() as *const libc::c_char) }.to_str() {
            let trimmed = cstr.trim();
            if !trimmed.is_empty() {
                return trimmed.split('.').next().unwrap_or(trimmed).to_string();
            }
        }
    }
    "Mac".to_string()
}

pub fn port_problem(port: u16, addr: IpAddr) -> Option<&'static str> {
    match TcpListener::bind(SocketAddr::new(addr, port)) {
        Ok(listener) => {
            drop(listener);
            None
        }
        Err(e) => match e.kind() {
            std::io::ErrorKind::PermissionDenied => Some("reserved"),
            std::io::ErrorKind::AddrInUse => Some("in-use"),
            _ => Some("failed"),
        },
    }
}

pub fn free_loopback_port() -> anyhow::Result<u16> {
    let l = TcpListener::bind("127.0.0.1:0")?;
    Ok(l.local_addr()?.port())
}

#[derive(Debug, Clone)]
pub struct LanNic {
    pub name: String,
    pub address: Ipv4Addr,
    pub broadcast: Ipv4Addr,
    pub mac: [u8; 6],
    pub wired: bool,
}

fn should_skip_adapter(desc: &str) -> bool {
    let lower = desc.to_ascii_lowercase();
    lower.contains("virtual")
        || lower.contains("vethernet")
        || lower.contains("hyper-v")
        || lower.contains("wsl")
        || lower.contains("vmware")
        || lower.contains("bluetooth")
}

fn is_vpn_or_container_adapter(desc: &str) -> bool {
    const PARTS: [&str; 13] = [
        "vpn",
        "wireguard",
        "wintun",
        "tailscale",
        "zerotier",
        "hamachi",
        "nordlynx",
        "anyconnect",
        "globalprotect",
        "pangp",
        "fortinet",
        "check point",
        "juniper",
    ];
    let lower = desc.to_ascii_lowercase();
    PARTS.iter().any(|p| lower.contains(p)) || VPN_CONTAINER_RE.is_match(desc)
}

#[cfg(unix)]
pub fn network_addresses() -> Vec<String> {
    let mut lan = Vec::new();
    let mut tailscale = Vec::new();
    let mut ifap: *mut libc::ifaddrs = std::ptr::null_mut();
    if unsafe { libc::getifaddrs(&mut ifap) } != 0 || ifap.is_null() {
        return Vec::new();
    }
    let mut cur = ifap;
    while !cur.is_null() {
        let ifa = unsafe { &*cur };
        cur = ifa.ifa_next;
        let flags = ifa.ifa_flags as i32;
        if (flags & libc::IFF_UP) == 0 || (flags & libc::IFF_LOOPBACK) != 0 {
            continue;
        }
        if ifa.ifa_addr.is_null() || ifa.ifa_name.is_null() {
            continue;
        }
        let family = unsafe { (*ifa.ifa_addr).sa_family } as i32;
        if family != libc::AF_INET {
            continue;
        }
        let name = unsafe { CStr::from_ptr(ifa.ifa_name) }
            .to_string_lossy()
            .to_string();
        let sa_in = unsafe { &*(ifa.ifa_addr as *const libc::sockaddr_in) };
        let ip = Ipv4Addr::from(u32::from_be(sa_in.sin_addr.s_addr));
        let b = ip.octets();
        let is_tailscale_ip = b[0] == 100 && (64..=127).contains(&b[1]);
        if !is_tailscale_ip && should_skip_adapter(&name) {
            continue;
        }
        if is_tailscale_ip {
            tailscale.push(ip.to_string());
        } else if b[0] == 10 || (b[0] == 172 && (16..=31).contains(&b[1])) || (b[0] == 192 && b[1] == 168) {
            lan.push(ip.to_string());
        }
    }
    unsafe { libc::freeifaddrs(ifap) };

    let mut seen = HashSet::new();
    lan.into_iter()
        .chain(tailscale)
        .filter(|a| seen.insert(a.clone()))
        .collect()
}

#[cfg(unix)]
pub fn eligible_lan_nics() -> Vec<LanNic> {
    let mut macs: HashMap<String, ([u8; 6], bool)> = HashMap::new();
    let mut v4_entries: Vec<(String, Ipv4Addr, Ipv4Addr)> = Vec::new();
    let mut ifap: *mut libc::ifaddrs = std::ptr::null_mut();
    if unsafe { libc::getifaddrs(&mut ifap) } != 0 || ifap.is_null() {
        return Vec::new();
    }
    let mut cur = ifap;
    while !cur.is_null() {
        let ifa = unsafe { &*cur };
        cur = ifa.ifa_next;
        let flags = ifa.ifa_flags as i32;
        if (flags & libc::IFF_UP) == 0
            || (flags & libc::IFF_LOOPBACK) != 0
            || (flags & libc::IFF_POINTOPOINT) != 0
        {
            continue;
        }
        if ifa.ifa_addr.is_null() || ifa.ifa_name.is_null() {
            continue;
        }
        let name = unsafe { CStr::from_ptr(ifa.ifa_name) }
            .to_string_lossy()
            .to_string();
        if is_vpn_or_container_adapter(&name) || should_skip_adapter(&name) {
            continue;
        }
        let family = unsafe { (*ifa.ifa_addr).sa_family } as i32;
        #[cfg(target_os = "macos")]
        if family == libc::AF_LINK {
            let sdl = unsafe { &*(ifa.ifa_addr as *const libc::sockaddr_dl) };
            if sdl.sdl_alen == 6 {
                let nlen = sdl.sdl_nlen as usize;
                if nlen + 6 <= sdl.sdl_data.len() {
                    let mut mac = [0u8; 6];
                    for i in 0..6 {
                        mac[i] = sdl.sdl_data[nlen + i] as u8;
                    }
                    if mac.iter().any(|&x| x != 0) {
                        let wired = name != "en0";
                        macs.insert(name, (mac, wired));
                    }
                }
            }
            continue;
        }
        if family == libc::AF_INET && !ifa.ifa_netmask.is_null() {
            let sa_in = unsafe { &*(ifa.ifa_addr as *const libc::sockaddr_in) };
            let mask_in = unsafe { &*(ifa.ifa_netmask as *const libc::sockaddr_in) };
            let ip = Ipv4Addr::from(u32::from_be(sa_in.sin_addr.s_addr));
            let mask = Ipv4Addr::from(u32::from_be(mask_in.sin_addr.s_addr));
            let b = ip.octets();
            let private_lan =
                b[0] == 10 || (b[0] == 172 && (16..=31).contains(&b[1])) || (b[0] == 192 && b[1] == 168);
            if private_lan && mask.octets() != [255, 255, 255, 255] {
                v4_entries.push((name, ip, mask));
            }
        }
    }
    unsafe { libc::freeifaddrs(ifap) };

    v4_entries
        .into_iter()
        .filter_map(|(name, ip, mask)| {
            let (mac, wired) = macs.get(&name).copied()?;
            let a = ip.octets();
            let m = mask.octets();
            let bcast = Ipv4Addr::new(a[0] | !m[0], a[1] | !m[1], a[2] | !m[2], a[3] | !m[3]);
            Some(LanNic {
                name,
                address: ip,
                broadcast: bcast,
                mac,
                wired,
            })
        })
        .collect()
}

pub fn local_macs() -> Vec<String> {
    let mut nics = eligible_lan_nics();
    nics.sort_by_key(|n| std::cmp::Reverse(n.wired));
    let mut seen = HashSet::new();
    nics.into_iter()
        .map(|n| format_mac(n.mac))
        .filter(|m| seen.insert(m.clone()))
        .take(4)
        .collect()
}

pub fn path_starts_with_segment(path: &str, seg: &str) -> bool {
    if path == seg {
        return true;
    }
    path.strip_prefix(seg)
        .is_some_and(|rest| rest.starts_with('/'))
}

pub fn constant_time_matches_bearer(header: Option<&str>, token: &str) -> bool {
    let Some(h) = header else { return false };
    let Some(given) = h.strip_prefix("Bearer ") else {
        return false;
    };
    given.as_bytes().ct_eq(token.as_bytes()).unwrap_u8() == 1
}

pub fn constant_time_matches_query(given: Option<&str>, token: &str) -> bool {
    let Some(g) = given.filter(|s| !s.is_empty()) else {
        return false;
    };
    g.as_bytes().ct_eq(token.as_bytes()).unwrap_u8() == 1
}

pub fn is_webhook_path(path: &str) -> bool {
    path_starts_with_segment(path, "/api/push")
        || path_starts_with_segment(path, "/api/notify")
        || path_starts_with_segment(path, "/api/goto")
        || path_starts_with_segment(path, "/api/refresh")
}

pub fn is_pairing_claim(method: &str, path: &str) -> bool {
    method == "POST" && path == "/api/pair/claim"
}

pub fn is_smart_light_command_path(path: &str) -> bool {
    let Some(rest) = path.strip_prefix("/api/smart-devices/lights/") else {
        return false;
    };
    let Some(id) = rest.strip_suffix("/command") else {
        return false;
    };
    !id.is_empty() && !id.contains('/') && id != "." && id != ".."
}

pub fn allowed_over_lan(path: &str) -> bool {
    path == "/api/controls/spotify/state"
        || path_starts_with_segment(path, "/api/controls/spotify/action")
        || path == "/api/controls/plex/state"
        || path_starts_with_segment(path, "/api/controls/plex/action")
        || path == "/api/controls/state"
        || path == "/api/controls/levels"
        || path == "/api/controls/listen"
        || path_starts_with_segment(path, "/api/controls/radio-logo")
        || path_starts_with_segment(path, "/api/controls/command")
        || path_starts_with_segment(path, "/api/controls/obs")
        || path_starts_with_segment(path, "/api/state")
        || path_starts_with_segment(path, "/api/config")
        || path_starts_with_segment(path, "/api/art")
        || path_starts_with_segment(path, "/api/media")
        || path_starts_with_segment(path, "/api/volume")
        || path_starts_with_segment(path, "/api/quotas")
        || path == "/api/stocks"
        || path == "/api/stocks/minutes"
        || path == "/api/guba"
        || path == "/api/lyrics"
        || path == "/api/wallpaper"
        || path == "/api/avatar/character"
        || path == "/api/avatar/background"
        || path == "/api/llamaswap"
        || path == "/api/mqtt/status"
        || path_starts_with_segment(path, "/api/mqtt/action")
        || path == "/api/smart-devices/lights"
        || path == "/api/smart-devices/modes"
        || is_smart_light_command_path(path)
        || path_starts_with_segment(path, "/api/work")
        || path_starts_with_segment(path, "/api/procs")
        || path_starts_with_segment(path, "/api/run")
        || path_starts_with_segment(path, "/api/apps")
        || path_starts_with_segment(path, "/api/shortcuts/icon")
        || path_starts_with_segment(path, "/api/console")
        || path == "/api/dictate"
        || path == "/api/steam/library"
        || path == "/api/steam/cover"
        || path == "/api/steam/launch"
        || path_starts_with_segment(path, "/api/widget")
        || path_starts_with_segment(path, "/api/calendar")
        || path_starts_with_segment(path, "/api/feeds")
        || path_starts_with_segment(path, "/api/photos")
        || path == "/api/camera"
        || path == "/api/spectrum"
        || path_starts_with_segment(path, "/api/docker")
        || path_starts_with_segment(path, "/api/obs")
        || path_starts_with_segment(path, "/api/discord")
        || path == "/api/steam"
        || path == "/api/steam/avatar"
        || path == "/api/slack"
        || path_starts_with_segment(path, "/api/batteries")
        || path_starts_with_segment(path, "/api/ha/states")
        || path_starts_with_segment(path, "/api/ha/toggle")
        || path_starts_with_segment(path, "/api/approvals")
        || path_starts_with_segment(path, "/api/rules/pause")
        || path_starts_with_segment(path, "/api/phone/battery")
        || path_starts_with_segment(path, "/api/stream")
        || path_starts_with_segment(path, "/api/trackpad")
        || path == "/api/openclaw/status"
        || path == "/api/openclaw/sessions"
        || path == "/api/openclaw/sessions/transcript"
        || path == "/api/openclaw/chat/send"
        || path == "/api/openclaw/chat/abort"
        || path == "/api/openclaw/cron"
        || path == "/api/openclaw/cron/run"
        || path == "/api/openclaw/talk/catalog"
        || path_starts_with_segment(path, "/api/openclaw/voice")
        || path == "/api/phone-mic"
        || path == "/api/phone-mic/mute"
        || path == "/api/phone-mic/ws"
        || path == "/api/pair/claim"
        || path == "/api/wake/macs"
        || path == "/api/bridge/clipboard"
        || path == "/api/bridge/stream"
        || path == "/api/bridge/notification"
        || is_webhook_path(path)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LanAccess {
    Denied,
    Phone,
    Webhook,
    PairingClaim,
}

pub fn authorize_lan_request(
    lan: &LanConfig,
    method: &str,
    path: &str,
    origin: &str,
    authorization: Option<&str>,
    query_token: Option<&str>,
) -> LanAccess {
    if !lan.enabled || !origin.is_empty() || !allowed_over_lan(path) {
        return LanAccess::Denied;
    }
    let shared_key = lan.token == lan.webhook_token;
    if !shared_key {
        if let Some(ref tok) = lan.token.as_deref().filter(|t| !t.is_empty()) {
            if constant_time_matches_bearer(authorization, tok) {
                return LanAccess::Phone;
            }
        }
    }
    if is_webhook_path(path) {
        if let Some(ref wtok) = lan.webhook_token.as_deref().filter(|t| !t.is_empty()) {
            if constant_time_matches_bearer(authorization, wtok)
                || constant_time_matches_query(query_token, wtok)
            {
                return LanAccess::Webhook;
            }
        }
    }
    if is_pairing_claim(method, path) {
        return LanAccess::PairingClaim;
    }
    LanAccess::Denied
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UsbAccess {
    Allowed,
    Unauthorized,
    Forbidden,
}

pub struct UsbLink {
    pub port: u16,
    pub pin: String,
    keys: RwLock<HashMap<String, String>>,
    unknown_key: AtomicBool,
}

impl UsbLink {
    pub fn new(port: u16, pin: String) -> Self {
        Self {
            port,
            pin,
            keys: RwLock::new(HashMap::new()),
            unknown_key: AtomicBool::new(false),
        }
    }

    pub fn has_key(&self, serial: &str) -> bool {
        self.keys.read().unwrap().contains_key(serial)
    }

    pub fn matches_phone(&self, serial: Option<&str>, authorization: Option<&str>) -> bool {
        let Some(serial) = serial else { return false };
        let map = self.keys.read().unwrap();
        let Some(key) = map.get(serial) else {
            return false;
        };
        constant_time_matches_bearer(authorization, key)
    }

    pub fn set_key(&self, serial: &str, key: &str) {
        self.keys
            .write()
            .unwrap()
            .insert(serial.to_string(), key.to_string());
    }

    pub fn forget(&self, serial: &str) {
        self.keys.write().unwrap().remove(serial);
    }

    pub fn retain(&self, serials: &[String]) {
        let mut map = self.keys.write().unwrap();
        map.retain(|k, _| serials.iter().any(|s| s == k));
    }

    pub fn take_unknown_key(&self) -> bool {
        self.unknown_key.swap(false, Ordering::AcqRel)
    }

    pub fn authorize(
        &self,
        method: &str,
        path: &str,
        origin: &str,
        authorization: Option<&str>,
    ) -> UsbAccess {
        if !origin.is_empty() {
            return UsbAccess::Forbidden;
        }
        let mut known = false;
        {
            let map = self.keys.read().unwrap();
            for k in map.values() {
                if constant_time_matches_bearer(authorization, k) {
                    known = true;
                }
            }
        }
        if !known {
            self.unknown_key.store(true, Ordering::Release);
            return UsbAccess::Unauthorized;
        }
        if Self::allowed(method, path) {
            UsbAccess::Allowed
        } else {
            UsbAccess::Forbidden
        }
    }

    pub fn allowed(method: &str, path: &str) -> bool {
        allowed_over_lan(path) || (method == "GET" && (path == "/api/pair" || path == "/api/proxy"))
    }

    pub fn parse_key(output: &str) -> Option<String> {
        KEY_ROW_RE
            .captures(output)
            .and_then(|c| c.get(1))
            .map(|m| m.as_str().to_string())
    }

    pub fn owns_key_provider(dumpsys: &str) -> bool {
        HYPERDECK_PROVIDER_RE.is_match(dumpsys) || OWNED_PROVIDER_RE.is_match(dumpsys)
    }

    pub fn owns_key_provider_for(dumpsys: &str, package: &str) -> bool {
        match package {
            HYPERDECK_USB_PACKAGE => HYPERDECK_PROVIDER_RE.is_match(dumpsys),
            LEGACY_USB_PACKAGE => OWNED_PROVIDER_RE.is_match(dumpsys),
            _ => false,
        }
    }

    pub fn parse_version_name(output: &str) -> Option<String> {
        VERSION_NAME_RE
            .captures(output)
            .and_then(|c| c.get(1))
            .map(|m| m.as_str().to_string())
    }
}

pub fn is_foreign_browser(
    sec_fetch_site: Option<&str>,
    sec_fetch_mode: Option<&str>,
    method: &str,
    path: &str,
) -> bool {
    let Some(site) = sec_fetch_site else {
        return false;
    };
    if site != "cross-site" && site != "same-site" {
        return false;
    }
    let page_nav =
        sec_fetch_mode == Some("navigate") && method == "GET" && !path_starts_with_segment(path, "/api");
    !page_nav
}

pub fn is_bridge_path(path: &str) -> bool {
    path_starts_with_segment(path, "/api/bridge")
        && !path.eq_ignore_ascii_case("/api/bridge/notification/test")
}

pub fn is_ios_app(platform: Option<&str>, model: Option<&str>) -> bool {
    if platform
        .map(|s| s.trim().eq_ignore_ascii_case("ios"))
        .unwrap_or(false)
    {
        return true;
    }
    if let Some(m) = model.map(str::trim) {
        let low = m.to_ascii_lowercase();
        if low.starts_with("ios ")
            || low.starts_with("iphone")
            || low.starts_with("ipad")
            || low.starts_with("ipod")
        {
            return true;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cert_roundtrip_and_fingerprint() {
        let dir = std::env::temp_dir().join(format!("pb_cert_test_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let c1 = LanCertificate::load_or_create(&dir).unwrap();
        assert_eq!(c1.fingerprint.len(), 64);
        let c2 = LanCertificate::load_or_create(&dir).unwrap();
        assert_eq!(c1.fingerprint, c2.fingerprint);
        assert!(c2.rustls_config().is_ok());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn request_gate_and_usb_link_policies() {
        let usb = UsbLink::new(50000, "a".repeat(64));
        usb.set_key("serial1", "secret-usb-key-123456789012345678901234");
        assert_eq!(
            usb.authorize("GET", "/api/pair", "", Some("Bearer secret-usb-key-123456789012345678901234")),
            UsbAccess::Allowed
        );
        assert_eq!(
            usb.authorize("GET", "/api/settings", "", Some("Bearer secret-usb-key-123456789012345678901234")),
            UsbAccess::Forbidden
        );
        assert_eq!(
            usb.authorize("GET", "/api/config", "", Some("Bearer wrong")),
            UsbAccess::Unauthorized
        );
        assert!(usb.take_unknown_key());

        let lan = LanConfig {
            enabled: true,
            port: 8766,
            token: Some("phone-tok".to_string()),
            webhook_token: Some("hook-tok".to_string()),
        };
        assert_eq!(
            authorize_lan_request(&lan, "GET", "/api/state", "", Some("Bearer phone-tok"), None),
            LanAccess::Phone
        );
        assert_eq!(
            authorize_lan_request(&lan, "POST", "/api/push/demo", "", None, Some("hook-tok")),
            LanAccess::Webhook
        );
        assert_eq!(
            authorize_lan_request(&lan, "POST", "/api/push/demo", "", None, Some("phone-tok")),
            LanAccess::Denied
        );
        assert_eq!(
            authorize_lan_request(&lan, "GET", "/api/pair", "", Some("Bearer phone-tok"), None),
            LanAccess::Denied
        );
        assert_eq!(
            authorize_lan_request(&lan, "POST", "/api/pair/claim", "", None, None),
            LanAccess::PairingClaim
        );
    }

    #[test]
    fn usb_provider_and_key_parsing() {
        let legacy_dump = "  [net.oxog.phonebox.deskpanel.usb]:\n    Provider{2389287 net.oxog.phonebox.deskpanel/.UsbKeyProvider}\n    versionName=0.10.4\n";
        assert!(UsbLink::owns_key_provider(legacy_dump));
        assert!(UsbLink::owns_key_provider_for(legacy_dump, LEGACY_USB_PACKAGE));
        assert!(!UsbLink::owns_key_provider_for(legacy_dump, HYPERDECK_USB_PACKAGE));
        let hd_dump = "  [com.prabhat.hyperdeck.panel.usb]:\n    Provider{a1b2c3d com.prabhat.hyperdeck.panel/.UsbKeyProvider}\n    versionName=0.10.4\n";
        assert!(UsbLink::owns_key_provider(hd_dump));
        assert!(UsbLink::owns_key_provider_for(hd_dump, HYPERDECK_USB_PACKAGE));
        assert!(!UsbLink::owns_key_provider_for(hd_dump, LEGACY_USB_PACKAGE));
        assert_eq!(UsbLink::parse_version_name(hd_dump).as_deref(), Some("0.10.4"));
        assert_eq!(
            UsbLink::parse_key("Row: 0 key=B2856MsuyZqtEspwd_JLUTI1wMfCaORtNxZ5gH9To2Q\n").as_deref(),
            Some("B2856MsuyZqtEspwd_JLUTI1wMfCaORtNxZ5gH9To2Q")
        );
    }

    #[test]
    fn smart_devices_lan_allowlist_scopes_commands_and_blocks_ble_management() {
        assert!(allowed_over_lan("/api/smart-devices/lights"));
        assert!(allowed_over_lan("/api/smart-devices/modes"));
        assert!(allowed_over_lan("/api/smart-devices/lights/desk-strip/command"));

        assert!(!allowed_over_lan("/api/smart-devices/status"));
        assert!(!allowed_over_lan("/api/smart-devices/ble/status"));
        assert!(!allowed_over_lan("/api/smart-devices/scan"));
        assert!(!allowed_over_lan("/api/smart-devices/ble/scan"));
        assert!(!allowed_over_lan("/api/smart-devices/lights/desk-strip/connect"));
        assert!(!allowed_over_lan("/api/smart-devices/lights/desk-strip/disconnect"));
        assert!(!allowed_over_lan("/api/smart-devices/lights/../command"));
        assert!(!allowed_over_lan("/api/smart-devices/lights/a/b/command"));
    }
}
