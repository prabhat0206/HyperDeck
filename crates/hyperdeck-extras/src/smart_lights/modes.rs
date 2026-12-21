use serde::Serialize;

use super::protocol::{FamilyCapabilities, ProtocolFamily};

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ModeEntry {
    pub id: u8,
    pub name: &'static str,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ModeCatalog {
    pub family: String,
    pub capabilities: FamilyCapabilities,
    pub modes: Vec<ModeEntry>,
    pub mic_modes: Vec<ModeEntry>,
    pub rgb_orders: Vec<ModeEntry>,
    pub spi_chips: Vec<ModeEntry>,
}

pub const BLE_MODES: &[ModeEntry] = &[
    ModeEntry { id: 135, name: "1: Tricolor Jump" },
    ModeEntry { id: 136, name: "2: Seven-Color Jump" },
    ModeEntry { id: 137, name: "3: Tricolor Gradient" },
    ModeEntry { id: 138, name: "4: Seven-Color Gradient" },
    ModeEntry { id: 139, name: "5: Red Gradient" },
    ModeEntry { id: 140, name: "6: Green Gradient" },
    ModeEntry { id: 141, name: "7: Blue Gradient" },
    ModeEntry { id: 142, name: "8: Yellow Gradient" },
    ModeEntry { id: 143, name: "9: Cyan Gradient" },
    ModeEntry { id: 144, name: "10: Purple Gradient" },
    ModeEntry { id: 145, name: "11: White Gradient" },
    ModeEntry { id: 146, name: "12: Red-Green Gradient" },
    ModeEntry { id: 147, name: "13: Red-Blue Gradient" },
    ModeEntry { id: 148, name: "14: Green-Blue Gradient" },
    ModeEntry { id: 149, name: "15: Seven-Color Flash" },
    ModeEntry { id: 150, name: "16: Red Flash" },
    ModeEntry { id: 151, name: "17: Green Flash" },
    ModeEntry { id: 152, name: "18: Blue Flash" },
    ModeEntry { id: 153, name: "19: Yellow Flash" },
    ModeEntry { id: 154, name: "20: Cyan Flash" },
    ModeEntry { id: 155, name: "21: Purple Flash" },
    ModeEntry { id: 156, name: "22: White Flash" },
    ModeEntry { id: 157, name: "23: Seven-Color Breathe" },
];

pub const DMX03_MODES: &[ModeEntry] = &[
    ModeEntry { id: 255, name: "AUTO" },
    ModeEntry { id: 1, name: "1: Forward Dreaming" },
    ModeEntry { id: 2, name: "2: Backward Dreaming" },
    ModeEntry { id: 3, name: "3: Forward 7 Colors" },
    ModeEntry { id: 4, name: "4: Backward 7 Colors" },
    ModeEntry { id: 5, name: "5: Forward RD/GN/BU" },
    ModeEntry { id: 6, name: "6: Backward RD/GN/BU" },
    ModeEntry { id: 7, name: "7: Forward YE/CN/VT" },
    ModeEntry { id: 8, name: "8: Backward YE/CN/VT" },
    ModeEntry { id: 9, name: "9: Forward 6 Colors RD" },
    ModeEntry { id: 10, name: "10: Backward 6 Colors RD" },
    ModeEntry { id: 11, name: "11: Forward 6 Colors GN" },
    ModeEntry { id: 12, name: "12: Backward 6 Colors GN" },
    ModeEntry { id: 13, name: "13: Forward 6 Colors BU" },
    ModeEntry { id: 14, name: "14: Backward 6 Colors BU" },
    ModeEntry { id: 15, name: "15: Forward 6 Colors CN" },
    ModeEntry { id: 16, name: "16: Backward 6 Colors CN" },
    ModeEntry { id: 17, name: "17: Forward 6 Colors YE" },
    ModeEntry { id: 18, name: "18: Backward 6 Colors YE" },
    ModeEntry { id: 19, name: "19: Forward 6 Colors VT" },
    ModeEntry { id: 20, name: "20: Backward 6 Colors VT" },
    ModeEntry { id: 21, name: "21: Forward 6 Colors WH" },
    ModeEntry { id: 22, name: "22: Backward 6 Colors WH" },
    ModeEntry { id: 23, name: "23: Forward Trailing 7 Colors" },
    ModeEntry { id: 24, name: "24: Backward Trailing 7 Colors" },
    ModeEntry { id: 25, name: "25: Forward Trailing RD" },
    ModeEntry { id: 27, name: "27: Forward Trailing GN" },
    ModeEntry { id: 29, name: "29: Forward Trailing BU" },
    ModeEntry { id: 31, name: "31: Forward Trailing YE" },
    ModeEntry { id: 33, name: "33: Forward Trailing CN" },
    ModeEntry { id: 35, name: "35: Forward Trailing VT" },
    ModeEntry { id: 37, name: "37: Forward Trailing WH" },
    ModeEntry { id: 39, name: "39: Forward Streaming 7 Colors" },
    ModeEntry { id: 40, name: "40: Backward Streaming 7 Colors" },
    ModeEntry { id: 41, name: "41: Forward Streaming RD/GN/BU" },
    ModeEntry { id: 43, name: "43: Forward Streaming YE/CN/VT" },
    ModeEntry { id: 45, name: "45: Forward Streaming RD/GN" },
    ModeEntry { id: 47, name: "47: Forward Streaming GN/BU" },
    ModeEntry { id: 49, name: "49: Forward Streaming YE/BU" },
    ModeEntry { id: 51, name: "51: Forward Streaming YE/CN" },
    ModeEntry { id: 53, name: "53: Forward Streaming CN/VT" },
    ModeEntry { id: 55, name: "55: Forward Streaming BK/WH" },
    ModeEntry { id: 57, name: "57: Open Curtain 7 Colors" },
    ModeEntry { id: 58, name: "58: Close Curtain 7 Colors" },
    ModeEntry { id: 59, name: "59: Open Curtain RD/GN/BU" },
    ModeEntry { id: 61, name: "61: Open Curtain YE/CN/VT" },
    ModeEntry { id: 63, name: "63: Forward Follow Spot 7 Colors" },
    ModeEntry { id: 65, name: "65: Forward Follow Spot RD/GN/BU" },
    ModeEntry { id: 67, name: "67: Forward Follow Spot YE/CN/VT" },
    ModeEntry { id: 69, name: "69: Forward Flutter 7 Colors" },
    ModeEntry { id: 71, name: "71: Forward Flutter RD/GN/BU" },
    ModeEntry { id: 73, name: "73: Forward Flutter BU/YE/CN" },
    ModeEntry { id: 75, name: "75: Forward Flutter CN/VT/WH" },
    ModeEntry { id: 77, name: "77: Hop 7 Colors" },
    ModeEntry { id: 78, name: "78: Hop RD/GN/BU" },
    ModeEntry { id: 79, name: "79: Hop YE/CN/VT" },
    ModeEntry { id: 80, name: "80: Strobe White" },
    ModeEntry { id: 81, name: "81: Forward Horse Race 7 Colors" },
    ModeEntry { id: 83, name: "83: Forward Horse Race RD/GN/BU" },
    ModeEntry { id: 85, name: "85: Forward Horse Race YE/CN/VT" },
    ModeEntry { id: 95, name: "95: Forward Run 7 Colors" },
    ModeEntry { id: 96, name: "96: Backward Run 7 Colors" },
    ModeEntry { id: 123, name: "123: Forward Flow 7 Colors" },
    ModeEntry { id: 124, name: "124: Backward Flow 7 Colors" },
    ModeEntry { id: 137, name: "137: Forward Run 7 Colors on WH" },
    ModeEntry { id: 153, name: "153: Close Curtain 7 Colors" },
    ModeEntry { id: 154, name: "154: Open Curtain 7 Colors" },
    ModeEntry { id: 169, name: "169: Close Curtain 7 Colors on YE" },
    ModeEntry { id: 175, name: "175: Forward Flow RD/GN/BU/YE" },
    ModeEntry { id: 179, name: "179: Forward Flow BU/YE/CN/VT" },
    ModeEntry { id: 183, name: "183: Forward Swab 7 Colors" },
    ModeEntry { id: 184, name: "184: Backward Swab 7 Colors" },
    ModeEntry { id: 203, name: "203: Open Curtain Swab 7 Colors" },
    ModeEntry { id: 204, name: "204: Close Curtain Swab 7 Colors" },
    ModeEntry { id: 209, name: "209: Open Curtain Swab CN/VT" },
    ModeEntry { id: 210, name: "210: Close Curtain Swab CN/VT" },
];

pub const MIC_MODES: &[ModeEntry] = &[
    ModeEntry { id: 0, name: "Jump" },
    ModeEntry { id: 1, name: "Breathe" },
    ModeEntry { id: 2, name: "Flash" },
    ModeEntry { id: 3, name: "Gradient" },
];

pub const RGB_ORDERS_BLE: &[ModeEntry] = &[
    ModeEntry { id: 1, name: "RGB" },
    ModeEntry { id: 2, name: "RBG" },
    ModeEntry { id: 3, name: "GRB" },
    ModeEntry { id: 4, name: "GBR" },
    ModeEntry { id: 5, name: "BRG" },
    ModeEntry { id: 6, name: "BGR" },
];

pub const RGB_ORDERS_DMX: &[ModeEntry] = &[
    ModeEntry { id: 1, name: "RGB" },
    ModeEntry { id: 2, name: "RBG" },
    ModeEntry { id: 3, name: "GRB" },
    ModeEntry { id: 4, name: "GBR" },
    ModeEntry { id: 5, name: "BRG" },
    ModeEntry { id: 6, name: "BGR" },
    ModeEntry { id: 7, name: "RGBW" },
    ModeEntry { id: 8, name: "RBGW" },
    ModeEntry { id: 9, name: "GRBW" },
    ModeEntry { id: 10, name: "GBRW" },
    ModeEntry { id: 11, name: "BRGW" },
    ModeEntry { id: 12, name: "BGRW" },
];

pub const SPI_CHIPS: &[ModeEntry] = &[
    ModeEntry { id: 1, name: "WS2811" },
    ModeEntry { id: 2, name: "WS2812B" },
    ModeEntry { id: 3, name: "UCS1903" },
    ModeEntry { id: 4, name: "SM16703" },
    ModeEntry { id: 5, name: "TM1804" },
    ModeEntry { id: 6, name: "SK6812" },
    ModeEntry { id: 7, name: "GS8206" },
];

pub fn catalog_for_family(family: ProtocolFamily) -> ModeCatalog {
    let capabilities = family.capabilities();
    let (modes, rgb_orders) = if family.is_dmx() {
        let orders = if family == ProtocolFamily::Leddmx02 {
            RGB_ORDERS_BLE.to_vec()
        } else {
            RGB_ORDERS_DMX.to_vec()
        };
        (DMX03_MODES.to_vec(), orders)
    } else {
        (BLE_MODES.to_vec(), RGB_ORDERS_BLE.to_vec())
    };
    ModeCatalog {
        family: family.as_str().to_string(),
        capabilities,
        modes,
        mic_modes: MIC_MODES.to_vec(),
        rgb_orders,
        spi_chips: SPI_CHIPS.to_vec(),
    }
}
