use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;

const C1_CHARS: [char; 32] = [
    '\u{20ac}', '\u{0081}', '\u{201a}', '\u{0192}', '\u{201e}', '\u{2026}', '\u{2020}', '\u{2021}',
    '\u{02c6}', '\u{2030}', '\u{0160}', '\u{2039}', '\u{0152}', '\u{008d}', '\u{017d}', '\u{008f}',
    '\u{0090}', '\u{2018}', '\u{2019}', '\u{201c}', '\u{201d}', '\u{2022}', '\u{2013}', '\u{2014}',
    '\u{02dc}', '\u{2122}', '\u{0161}', '\u{203a}', '\u{0153}', '\u{009d}', '\u{017e}', '\u{0178}',
];

static REPAIRS: LazyLock<HashMap<String, &'static str>> = LazyLock::new(|| {
    let mut result = HashMap::new();
    let targets = [
        "\u{2328}\u{fe0f}",
        "\u{2699}\u{fe0f}",
        "\u{2702}\u{fe0f}",
        "\u{2733}\u{fe0f}",
    ];
    for icon in targets {
        let first_char: String = icon.chars().take(1).collect();
        let mut forms: HashSet<String> = [icon.to_string(), first_char].into_iter().collect();
        for _pass in 0..2 {
            let mut next = HashSet::new();
            for form in &forms {
                let bytes = form.as_bytes();
                let latin1: String = bytes.iter().map(|&b| b as char).collect();
                let cp1252: String = bytes
                    .iter()
                    .map(|&b| {
                        if (0x80..=0x9f).contains(&b) {
                            C1_CHARS[(b - 0x80) as usize]
                        } else {
                            b as char
                        }
                    })
                    .collect();
                next.insert(latin1);
                next.insert(cp1252);
            }
            for broken in &next {
                result.insert(broken.clone(), icon);
            }
            forms = next;
        }
    }
    result
});

pub fn repair_icon(value: &str) -> String {
    REPAIRS
        .get(value)
        .map(|s| (*s).to_string())
        .unwrap_or_else(|| value.to_string())
}

pub fn slug(s: &str) -> String {
    let mut mapped = String::with_capacity(s.len());
    for ch in s.chars() {
        let lower = match ch {
            'İ' | 'ı' => 'i',
            'ğ' | 'Ğ' => 'g',
            'ü' | 'Ü' => 'u',
            'ş' | 'Ş' => 's',
            'ö' | 'Ö' => 'o',
            'ç' | 'Ç' => 'c',
            _ => {
                for lc in ch.to_lowercase() {
                    if lc == 'İ' || lc == 'ı' {
                        mapped.push('i');
                    } else if lc.is_ascii_alphanumeric() {
                        mapped.push(lc);
                    } else {
                        mapped.push('-');
                    }
                }
                continue;
            }
        };
        mapped.push(lower);
    }

    let mut out = String::with_capacity(mapped.len());
    let mut last_dash = true;
    for ch in mapped.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch);
            last_dash = false;
        } else if !last_dash {
            out.push('-');
            last_dash = true;
        }
    }
    while out.ends_with('-') {
        out.pop();
    }
    out
}

pub fn cap_chars(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        s.chars().take(max).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slug_maps_turkish_and_punctuation() {
        assert_eq!(slug("İstanbul Şişli 123!"), "istanbul-sisli-123");
        assert_eq!(slug("  --Hello World-- "), "hello-world");
        assert_eq!(slug("VS Code"), "vs-code");
    }

    #[test]
    fn repairs_mojibake_icons() {
        assert_eq!(repair_icon("\u{00e2}\u{0161}\u{2122}\u{00ef}\u{00b8}\u{008f}"), "\u{2699}\u{fe0f}");
        assert_eq!(repair_icon("🏠"), "🏠");
    }
}
