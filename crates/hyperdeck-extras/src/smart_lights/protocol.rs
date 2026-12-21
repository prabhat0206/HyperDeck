use chrono::{Datelike, Local, Timelike};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ProtocolFamily {
    #[serde(rename = "LEDBLE-00-")]
    Ledble00,
    #[serde(rename = "LEDBLE-01-")]
    Ledble01,
    #[serde(rename = "LEDBLE-02-")]
    Ledble02,
    #[serde(rename = "LEDBLE-03-")]
    Ledble03,
    #[serde(rename = "LEDBLE-04-")]
    Ledble04,
    #[serde(rename = "LEDBLE-05-")]
    Ledble05,
    #[serde(rename = "LEDDMX-00-")]
    Leddmx00,
    #[serde(rename = "LEDDMX-01-")]
    Leddmx01,
    #[serde(rename = "LEDDMX-02-")]
    Leddmx02,
    #[serde(rename = "LEDDMX-03-")]
    Leddmx03,
    #[serde(rename = "LEDDMX-04-")]
    Leddmx04,
    #[serde(rename = "LEDDMX-05-")]
    Leddmx05,
    #[serde(rename = "LEDDMX-06-")]
    Leddmx06,
    #[serde(rename = "LEDSMART")]
    Ledsmart,
    #[serde(rename = "LEDSTAGE")]
    Ledstage,
    #[serde(rename = "LEDLIGHT")]
    Ledlight,
}

pub const ALL_FAMILIES: &[ProtocolFamily] = &[
    ProtocolFamily::Leddmx03,
    ProtocolFamily::Leddmx00,
    ProtocolFamily::Leddmx01,
    ProtocolFamily::Leddmx02,
    ProtocolFamily::Leddmx04,
    ProtocolFamily::Leddmx05,
    ProtocolFamily::Leddmx06,
    ProtocolFamily::Ledble00,
    ProtocolFamily::Ledble01,
    ProtocolFamily::Ledble02,
    ProtocolFamily::Ledble03,
    ProtocolFamily::Ledble04,
    ProtocolFamily::Ledble05,
    ProtocolFamily::Ledsmart,
    ProtocolFamily::Ledstage,
    ProtocolFamily::Ledlight,
];

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct FamilyCapabilities {
    pub is_dmx: bool,
    pub supports_direction: bool,
    pub supports_play_pause: bool,
    pub supports_mic: bool,
    pub supports_spi: bool,
    pub supports_white: bool,
    pub min_mode: u8,
    pub max_mode: u8,
}

impl ProtocolFamily {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ledble00 => "LEDBLE-00-",
            Self::Ledble01 => "LEDBLE-01-",
            Self::Ledble02 => "LEDBLE-02-",
            Self::Ledble03 => "LEDBLE-03-",
            Self::Ledble04 => "LEDBLE-04-",
            Self::Ledble05 => "LEDBLE-05-",
            Self::Leddmx00 => "LEDDMX-00-",
            Self::Leddmx01 => "LEDDMX-01-",
            Self::Leddmx02 => "LEDDMX-02-",
            Self::Leddmx03 => "LEDDMX-03-",
            Self::Leddmx04 => "LEDDMX-04-",
            Self::Leddmx05 => "LEDDMX-05-",
            Self::Leddmx06 => "LEDDMX-06-",
            Self::Ledsmart => "LEDSMART",
            Self::Ledstage => "LEDSTAGE",
            Self::Ledlight => "LEDLIGHT",
        }
    }

    pub fn is_ble_short(self) -> bool {
        matches!(self, Self::Ledble03 | Self::Ledble04 | Self::Ledble05)
    }

    pub fn is_dmx_short(self) -> bool {
        matches!(
            self,
            Self::Leddmx02 | Self::Leddmx04 | Self::Leddmx05 | Self::Leddmx06
        )
    }

    pub fn is_dmx_long(self) -> bool {
        matches!(self, Self::Leddmx00 | Self::Leddmx01 | Self::Leddmx03)
    }

    pub fn is_dmx(self) -> bool {
        self.is_dmx_short() || self.is_dmx_long()
    }

    pub fn capabilities(self) -> FamilyCapabilities {
        if self.is_dmx() {
            FamilyCapabilities {
                is_dmx: true,
                supports_direction: true,
                supports_play_pause: true,
                supports_mic: true,
                supports_spi: true,
                supports_white: self == Self::Leddmx04,
                min_mode: 1,
                max_mode: 210,
            }
        } else {
            FamilyCapabilities {
                is_dmx: false,
                supports_direction: false,
                supports_play_pause: false,
                supports_mic: !matches!(self, Self::Ledsmart | Self::Ledstage | Self::Ledlight),
                supports_spi: false,
                supports_white: !matches!(self, Self::Ledsmart | Self::Ledstage | Self::Ledlight),
                min_mode: 135,
                max_mode: 157,
            }
        }
    }
}

pub fn parse_family_override(override_str: &str) -> Option<ProtocolFamily> {
    let trimmed = override_str.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("auto") {
        return None;
    }
    let norm = trimmed.to_ascii_uppercase();
    let norm_no_dash = norm.trim_end_matches('-');
    for &fam in ALL_FAMILIES {
        let fv = fam.as_str();
        if fv == norm || fv.trim_end_matches('-') == norm_no_dash {
            return Some(fam);
        }
    }
    None
}

pub fn resolve_protocol_family(ble_name: &str, override_str: Option<&str>) -> ProtocolFamily {
    if let Some(ov) = override_str.and_then(parse_family_override) {
        return ov;
    }
    let up = ble_name.trim().to_ascii_uppercase();
    for &fam in ALL_FAMILIES {
        if up.contains(fam.as_str()) {
            return fam;
        }
    }
    if up.starts_with("LEDDMX") {
        return ProtocolFamily::Leddmx01;
    }
    if up.starts_with("LEDBLE") || up.starts_with("LED-") || up.starts_with("LED_") {
        return ProtocolFamily::Ledble01;
    }
    ProtocolFamily::Ledble01
}

/// Build post-connect handshake packet(s) matching `ServicesFragment.onConnectSuccess`.
pub fn encode_handshake(family: ProtocolFamily) -> Vec<[u8; 9]> {
    let now = Local::now();
    encode_handshake_at(
        family,
        now.weekday().number_from_monday() as u8,
        now.hour() as u8,
        now.minute() as u8,
        now.second() as u8,
    )
}

pub fn encode_handshake_at(
    family: ProtocolFamily,
    iso_weekday: u8,
    hour: u8,
    minute: u8,
    second: u8,
) -> Vec<[u8; 9]> {
    match family {
        ProtocolFamily::Ledsmart => {
            vec![[0x7D, 0x01, 0x03, hour, minute, second, 0x00, 0xFF, 0xDF]]
        }
        ProtocolFamily::Ledstage | ProtocolFamily::Ledlight => Vec::new(),
        _ => {
            let day_hour = ((iso_weekday & 0x07) << 5) | (hour & 0x1F);
            vec![[0x2A, 0x02, 0xA1, 0x23, 0x45, 0x67, day_hour, minute, 0xAF]]
        }
    }
}

pub fn encode_power(family: ProtocolFamily, on: bool, channel: u8) -> [u8; 9] {
    let v = if on { 0x01 } else { 0x00 };
    let ch = channel.min(2);
    if family == ProtocolFamily::Ledsmart {
        return [0x7D, 0x01, 0x01, v, 0xFF, 0xFF, 0xFF, 0xFF, 0xDF];
    }
    if matches!(family, ProtocolFamily::Ledstage | ProtocolFamily::Ledlight) {
        return [0x7E, 0xFF, 0x04, v, 0xFF, 0xFF, 0xFF, 0xFF, 0xEF];
    }
    if family.is_dmx_short() {
        return [0x7B, 0x04, v, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xBF];
    }
    if family.is_dmx_long() {
        return [0x7B, 0xFF, 0x04, v, 0xFF, 0xFF, 0xFF, 0xFF, 0xBF];
    }
    if family.is_ble_short() {
        return [0x7E, 0x04, v, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xEF];
    }
    if family == ProtocolFamily::Ledble02 {
        return [0x7E, 0xFF, 0x04, v, 0x00, 0xFF, 0xFF, ch, 0xEF];
    }
    [0x7E, 0xFF, 0x04, v, 0x00, 0xFF, 0xFF, 0x00, 0xEF]
}

pub fn encode_rgb(family: ProtocolFamily, r: u8, g: u8, b: u8, w: u8, channel: u8) -> [u8; 9] {
    let ch = channel.min(2);
    if family == ProtocolFamily::Ledsmart {
        return [0x7D, 0x02, 0x01, 0xFF, r, g, b, 0xFF, 0xDF];
    }
    if family.is_dmx_short() {
        return [0x7B, 0x07, r, g, b, 0x00, 0xFF, 0xFF, 0xBF];
    }
    if family.is_dmx_long() {
        return [0x7B, 0xFF, 0x07, r, g, b, 0x00, 0xFF, 0xBF];
    }
    if family.is_ble_short() {
        return [0x7E, 0x05, r, g, b, w, 0xFF, 0xFF, 0xEF];
    }
    if family == ProtocolFamily::Ledble02 {
        return [0x7E, 0xFF, 0x05, 0x03, r, g, b, ch, 0xEF];
    }
    [0x7E, 0xFF, 0x05, 0x03, r, g, b, 0xFF, 0xEF]
}

pub fn encode_brightness(family: ProtocolFamily, brightness: u8, music: bool, channel: u8) -> [u8; 9] {
    let val = brightness.min(100);
    let ch = channel.min(2);
    let mus = if music { 0x01 } else { 0x00 };
    if family == ProtocolFamily::Ledsmart {
        return [0x7D, 0x02, 0x02, val, 0xFF, 0xFF, 0xFF, 0xFF, 0xDF];
    }
    if matches!(family, ProtocolFamily::Ledstage | ProtocolFamily::Ledlight) {
        return [0x7E, 0xFF, 0x01, val, 0xFF, 0xFF, 0xFF, 0xFF, 0xEF];
    }
    if family.is_dmx_short() {
        if music {
            return [0x7B, 0xFF, 0x01, 0xFF, val, 0x01, 0xFF, 0xFF, 0xBF];
        }
        return [0x7B, 0x01, val, 0x00, 0xFF, 0xFF, 0xFF, 0xFF, 0xBF];
    }
    if family.is_dmx_long() {
        let level_32 = if val == 0 {
            0
        } else {
            (((val as u16) * 32) / 100).max(1) as u8
        };
        return [0x7B, 0xFF, 0x01, level_32, val, mus, 0xFF, 0xFF, 0xBF];
    }
    if family.is_ble_short() {
        return [0x7E, 0x01, val, 0x00, 0xFF, 0xFF, 0xFF, 0xFF, 0xEF];
    }
    if family == ProtocolFamily::Ledble02 {
        return [0x7E, 0xFF, 0x01, val, 0x00, 0xFF, 0xFF, ch, 0xEF];
    }
    [0x7E, 0xFF, 0x01, val, mus, 0xFF, 0xFF, 0xFF, 0xEF]
}

pub fn encode_white(family: ProtocolFamily, warm: u8, cool: u8) -> [u8; 9] {
    let w = warm.min(100);
    let c = cool.min(100);
    if family == ProtocolFamily::Leddmx04 {
        return [0x7B, 0x0A, c, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xBF];
    }
    if family.is_ble_short() {
        return [0x7E, 0x06, c, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xEF];
    }
    [0x7E, 0xFF, 0x05, 0x02, w, c, 0xFF, 0xFF, 0xEF]
}

pub fn encode_mode(family: ProtocolFamily, mode: u8, channel: u8) -> [u8; 9] {
    let ch = channel.min(2);
    if family == ProtocolFamily::Ledsmart {
        return [0x7D, 0x02, 0x05, mode, 0xFF, 0xFF, 0xFF, 0xFF, 0xDF];
    }
    if family.is_dmx_short() {
        return [0x7B, 0x03, mode, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xBF];
    }
    if family.is_dmx_long() {
        return [0x7B, 0xFF, 0x03, mode, 0xFF, 0xFF, 0xFF, 0xFF, 0xBF];
    }
    if family.is_ble_short() {
        return [0x7E, 0x03, mode, 0x00, 0xFF, 0xFF, 0xFF, 0xFF, 0xEF];
    }
    if family == ProtocolFamily::Ledble02 {
        return [0x7E, 0xFF, 0x03, mode, 0x03, 0xFF, 0xFF, ch, 0xEF];
    }
    [0x7E, 0xFF, 0x03, mode, 0x03, 0xFF, 0xFF, 0xFF, 0xEF]
}

pub fn encode_speed(family: ProtocolFamily, speed: u8, custom: bool, channel: u8) -> [u8; 9] {
    let spd = speed.clamp(1, 100);
    let ch = channel.min(2);
    let z = if custom { 0x01 } else { 0x00 };
    if family == ProtocolFamily::Ledsmart {
        return [0x7D, 0x02, 0x04, spd, 0xFF, 0xFF, 0xFF, 0xFF, 0xDF];
    }
    if matches!(family, ProtocolFamily::Ledstage | ProtocolFamily::Ledlight) {
        return [0x7E, 0xFF, 0x02, spd, 0xFF, 0xFF, 0xFF, 0xFF, 0xEF];
    }
    if family.is_dmx_short() {
        return [0x7B, 0x02, spd, 0x00, 0xFF, 0xFF, 0xFF, 0xFF, 0xBF];
    }
    if family == ProtocolFamily::Leddmx01 {
        return [0x7B, 0xFF, 0x02, spd, 0xFF, z, 0xFF, 0xFF, 0xBF];
    }
    if family.is_dmx_long() {
        return [0x7B, 0xFF, 0x02, spd, 0xFF, 0x00, 0xFF, 0xFF, 0xBF];
    }
    if family.is_ble_short() {
        return [0x7E, 0x02, spd, z, 0xFF, 0xFF, 0xFF, 0xFF, 0xEF];
    }
    if family == ProtocolFamily::Ledble02 {
        return [0x7E, 0xFF, 0x02, spd, 0x00, 0xFF, 0xFF, ch, 0xEF];
    }
    [0x7E, 0xFF, 0x02, spd, z, 0xFF, 0xFF, 0xFF, 0xEF]
}

pub fn encode_direction(family: ProtocolFamily, reverse: bool) -> [u8; 9] {
    let d = if reverse { 0x01 } else { 0x00 };
    if family.is_dmx_short() {
        [0x7B, 0x0D, d, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xBF]
    } else {
        [0x7B, 0xFF, 0x0D, d, 0xFF, 0xFF, 0xFF, 0xFF, 0xBF]
    }
}

pub fn encode_play_pause(family: ProtocolFamily, playing: bool) -> [u8; 9] {
    let v = if playing { 0x01 } else { 0x00 };
    if family.is_dmx_short() {
        [0x7B, 0x06, v, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xBF]
    } else {
        [0x7B, 0xFF, 0x06, v, 0xFF, 0xFF, 0xFF, 0xFF, 0xBF]
    }
}

pub fn encode_mic_mode(family: ProtocolFamily, mode: u8, channel: u8) -> [u8; 9] {
    let ch = channel.min(2);
    if family.is_dmx_short() {
        return [0x7B, 0x0B, mode, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xBF];
    }
    if family.is_dmx_long() {
        return [0x7B, 0xFF, 0x0B, mode, 0x00, 0xFF, 0xFF, 0xFF, 0xBF];
    }
    if family.is_ble_short() {
        return [0x7E, 0x09, mode, 0x00, 0xFF, 0xFF, 0xFF, 0xFF, 0xEF];
    }
    if family == ProtocolFamily::Ledble02 {
        return [0x7E, 0x00, 0x0E, mode, 0xFF, 0xFF, 0xFF, ch, 0xEF];
    }
    [0x7E, 0x00, 0x0E, mode, 0xFF, 0xFF, 0xFF, 0xFF, 0xEF]
}

pub fn encode_mic_sensitivity(family: ProtocolFamily, sensitivity: u8) -> [u8; 9] {
    let sens = sensitivity.clamp(1, 100);
    if family.is_dmx_short() {
        return [0x7B, 0x0C, sens, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xBF];
    }
    if family.is_dmx_long() {
        return [0x7B, 0xFF, 0x0C, sens, 0x00, 0xFF, 0xFF, 0xFF, 0xBF];
    }
    if family.is_ble_short() {
        return [0x7E, 0x0A, sens, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xEF];
    }
    [0x7E, 0xFF, 0x07, sens, 0xFF, 0xFF, 0xFF, 0xFF, 0xEF]
}

pub fn encode_spi_config(
    family: ProtocolFamily,
    pixel_count: u16,
    rgb_order: u8,
    chip_type: u8,
) -> [u8; 9] {
    let pixels = pixel_count.clamp(1, 1024);
    let hi = ((pixels >> 8) & 0xFF) as u8;
    let lo = (pixels & 0xFF) as u8;
    let order = rgb_order.clamp(1, 12);
    if family.is_dmx_short() {
        return [0x7B, 0x05, order, hi, lo, 0xFF, 0xFF, 0xFF, 0xBF];
    }
    if family.is_dmx_long() {
        return [
            0x7B,
            0xFF,
            0x05,
            chip_type.clamp(1, 20),
            hi,
            lo,
            order,
            0xFF,
            0xBF,
        ];
    }
    [0x7E, 0xFF, 0x08, rgb_order.clamp(1, 6), 0xFF, 0xFF, 0xFF, 0xFF, 0xEF]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_families_from_ble_name_and_override() {
        assert_eq!(
            resolve_protocol_family("LEDDMX-03-BDE8", None),
            ProtocolFamily::Leddmx03
        );
        assert_eq!(
            resolve_protocol_family("LEDBLE-04-1234", None),
            ProtocolFamily::Ledble04
        );
        assert_eq!(
            resolve_protocol_family("Unknown", Some("LEDDMX-03")),
            ProtocolFamily::Leddmx03
        );
        assert_eq!(
            resolve_protocol_family("LEDDMX-03-BDE8", Some("auto")),
            ProtocolFamily::Leddmx03
        );
    }

    #[test]
    fn encodes_verified_leddmx03_frames() {
        let f = ProtocolFamily::Leddmx03;
        assert_eq!(
            encode_power(f, true, 0),
            [0x7B, 0xFF, 0x04, 0x01, 0xFF, 0xFF, 0xFF, 0xFF, 0xBF]
        );
        assert_eq!(
            encode_power(f, false, 0),
            [0x7B, 0xFF, 0x04, 0x00, 0xFF, 0xFF, 0xFF, 0xFF, 0xBF]
        );
        // Byte 6 must be 0x00 (verified LEDDMX-03 hardware rule)
        assert_eq!(
            encode_rgb(f, 0xFF, 0x40, 0x10, 0xFF, 0),
            [0x7B, 0xFF, 0x07, 0xFF, 0x40, 0x10, 0x00, 0xFF, 0xBF]
        );
        // Low non-zero brightness must not collapse L32 to 0
        assert_eq!(
            encode_brightness(f, 1, false, 0),
            [0x7B, 0xFF, 0x01, 0x01, 0x01, 0x00, 0xFF, 0xFF, 0xBF]
        );
        assert_eq!(
            encode_brightness(f, 0, false, 0),
            [0x7B, 0xFF, 0x01, 0x00, 0x00, 0x00, 0xFF, 0xFF, 0xBF]
        );
        assert_eq!(
            encode_brightness(f, 100, false, 0),
            [0x7B, 0xFF, 0x01, 0x20, 0x64, 0x00, 0xFF, 0xFF, 0xBF]
        );
        assert_eq!(
            encode_mode(f, 39, 0),
            [0x7B, 0xFF, 0x03, 0x27, 0xFF, 0xFF, 0xFF, 0xFF, 0xBF]
        );
        assert_eq!(
            encode_speed(f, 75, false, 0),
            [0x7B, 0xFF, 0x02, 0x4B, 0xFF, 0x00, 0xFF, 0xFF, 0xBF]
        );
        assert_eq!(
            encode_direction(f, true),
            [0x7B, 0xFF, 0x0D, 0x01, 0xFF, 0xFF, 0xFF, 0xFF, 0xBF]
        );
        assert_eq!(
            encode_play_pause(f, false),
            [0x7B, 0xFF, 0x06, 0x00, 0xFF, 0xFF, 0xFF, 0xFF, 0xBF]
        );
        assert_eq!(
            encode_mic_mode(f, 2, 0),
            [0x7B, 0xFF, 0x0B, 0x02, 0x00, 0xFF, 0xFF, 0xFF, 0xBF]
        );
        assert_eq!(
            encode_mic_sensitivity(f, 80),
            [0x7B, 0xFF, 0x0C, 0x50, 0x00, 0xFF, 0xFF, 0xFF, 0xBF]
        );
        assert_eq!(
            encode_spi_config(f, 300, 3, 4),
            [0x7B, 0xFF, 0x05, 0x04, 0x01, 0x2C, 0x03, 0xFF, 0xBF]
        );
        assert_eq!(
            encode_handshake_at(f, 3, 14, 35, 0),
            vec![[0x2A, 0x02, 0xA1, 0x23, 0x45, 0x67, (3 << 5) | 14, 35, 0xAF]]
        );
    }

    #[test]
    fn encodes_ble_smart_and_stage_families() {
        assert_eq!(
            encode_power(ProtocolFamily::Ledble01, true, 0),
            [0x7E, 0xFF, 0x04, 0x01, 0x00, 0xFF, 0xFF, 0x00, 0xEF]
        );
        assert_eq!(
            encode_rgb(ProtocolFamily::Ledble03, 10, 20, 30, 255, 0),
            [0x7E, 0x05, 10, 20, 30, 255, 0xFF, 0xFF, 0xEF]
        );
        assert_eq!(
            encode_power(ProtocolFamily::Ledsmart, false, 0),
            [0x7D, 0x01, 0x01, 0x00, 0xFF, 0xFF, 0xFF, 0xFF, 0xDF]
        );
        assert_eq!(
            encode_handshake_at(ProtocolFamily::Ledsmart, 1, 9, 15, 22),
            vec![[0x7D, 0x01, 0x03, 9, 15, 22, 0x00, 0xFF, 0xDF]]
        );
        assert!(encode_handshake_at(ProtocolFamily::Ledstage, 1, 9, 15, 22).is_empty());
        assert!(encode_handshake_at(ProtocolFamily::Ledlight, 1, 9, 15, 22).is_empty());
        assert_eq!(
            encode_rgb(ProtocolFamily::Ledstage, 1, 2, 3, 255, 0),
            [0x7E, 0xFF, 0x05, 0x03, 1, 2, 3, 0xFF, 0xEF]
        );
        assert_eq!(
            encode_brightness(ProtocolFamily::Ledlight, 50, false, 0),
            [0x7E, 0xFF, 0x01, 50, 0xFF, 0xFF, 0xFF, 0xFF, 0xEF]
        );
        assert_eq!(
            encode_brightness(ProtocolFamily::Ledble01, 50, false, 0),
            [0x7E, 0xFF, 0x01, 50, 0x00, 0xFF, 0xFF, 0xFF, 0xEF]
        );
        assert_eq!(
            encode_rgb(ProtocolFamily::Leddmx01, 0x11, 0x22, 0x33, 0xFF, 0),
            [0x7B, 0xFF, 0x07, 0x11, 0x22, 0x33, 0x00, 0xFF, 0xBF]
        );
        assert_eq!(
            encode_brightness(ProtocolFamily::Leddmx03, 3, false, 0),
            [0x7B, 0xFF, 0x01, 0x01, 0x03, 0x00, 0xFF, 0xFF, 0xBF]
        );
    }
}
