use regex::Regex;
use std::collections::HashSet;
use std::sync::LazyLock;

const MAX_GAP_CHARS: usize = 30;

const MONTHS: &str = "jan(?:uary)?|feb(?:ruary)?|mar(?:ch)?|apr(?:il)?|may|june?|july?|aug(?:ust)?|sept?(?:ember)?|oct(?:ober)?|nov(?:ember)?|dec(?:ember)?|ιαν(?:ουαριο[υσ])?|φεβ(?:ρουαριο[υσ])?|μαρ(?:τιο[υσ])?|απρ(?:ιλιο[υσ])?|μαι(?:ο[υσ])?|ιουν(?:ιο[υσ])?|ιουλ(?:ιο[υσ])?|αυγ(?:ουστο[υσ])?|σεπ(?:τεμβριο[υσ])?|οκτ(?:ωβριο[υσ])?|νοε(?:μβριο[υσ])?|δεκ(?:εμβριο[υσ])?";

static CANDIDATE_CORE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?:[0-9]{2,4}[ -][0-9]{2,4}|[0-9]{4,8})").unwrap());

static BAD_PREFIX_RE: LazyLock<Regex> = LazyLock::new(|| {
    let p = format!(
        r"(?:[\p{{L}}\p{{N}}*#]|[€$£¥₹©]\s*|[0-9][ \-./,:]|\b(?:(?:ending|ends)(?: in| with)?|ref|reference|order|invoice|id|no|tel|phone|call|τηλ)\.?:? |\b(?:eur|usd|gbp|chf|inr|rs|ευρω)\.?\s?|\b(?:{m})\.?,? |\b(?:{m})\.? [0-9]{{1,2}}(?:st|nd|rd|th)?, )$",
        m = MONTHS
    );
    Regex::new(&p).unwrap()
});

static BAD_SUFFIX_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(?:[\p{L}\p{N}…]|[ \-./,:][0-9]|\s?(?:eur|usd|gbp|chf|inr|euro|euros|ευρω|€|\$|£))")
        .unwrap()
});

static KEYWORD_CORE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?:(?:code|otp|pin|verification|verify|password)s?|κωδικ\p{L}*|επαληθευσ\p{L}*)")
        .unwrap()
});

static BAD_KEYWORD_PREFIX_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?:\p{L}|(?:zip|postal|post|area|country|promo|coupon|voucher|discount|tracking|error|dial) |ταχυδρομικοσ |ταχυδρομικου )$",
    )
    .unwrap()
});

static LETTER_START_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^\p{L}").unwrap());

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OneTimeCodeMatch {
    pub code: Option<String>,
    pub ambiguous: bool,
}

pub struct OneTimeCode;

impl OneTimeCode {
    pub fn find(text: &str) -> Option<String> {
        Self::search(text).code
    }

    pub fn search(text: &str) -> OneTimeCodeMatch {
        if text.is_empty() {
            return OneTimeCodeMatch {
                code: None,
                ambiguous: false,
            };
        }
        let folded = Self::fold(text);
        Self::search_folded(&folded)
    }

    pub fn fold(text: &str) -> String {
        let mut out = String::with_capacity(text.len());
        for ch in text.chars() {
            for low in ch.to_lowercase() {
                let mapped = match low {
                    'ά' => 'α',
                    'έ' => 'ε',
                    'ή' => 'η',
                    'ί' | 'ϊ' | 'ΐ' => 'ι',
                    'ό' => 'ο',
                    'ύ' | 'ϋ' | 'ΰ' => 'υ',
                    'ώ' => 'ω',
                    'ς' => 'σ',
                    c => c,
                };
                out.push(mapped);
            }
        }
        out
    }

    fn search_folded(folded: &str) -> OneTimeCodeMatch {
        let keywords: Vec<(usize, usize)> = KEYWORD_CORE_RE
            .find_iter(folded)
            .filter(|m| {
                let before = &folded[..m.start()];
                let after = &folded[m.end()..];
                if BAD_KEYWORD_PREFIX_RE.is_match(before) {
                    return false;
                }
                if LETTER_START_RE.is_match(after) {
                    return false;
                }
                if m.as_str() == "code" && after.starts_with(" postal") {
                    return false;
                }
                true
            })
            .map(|m| (m.start(), m.end()))
            .collect();

        if keywords.is_empty() {
            return OneTimeCodeMatch {
                code: None,
                ambiguous: false,
            };
        }

        let starts: Vec<usize> = keywords.iter().map(|k| k.0).collect();
        let mut found: HashSet<String> = HashSet::new();

        for m in CANDIDATE_CORE_RE.find_iter(folded) {
            let (start, end) = (m.start(), m.end());
            if BAD_PREFIX_RE.is_match(&folded[..start]) || BAD_SUFFIX_RE.is_match(&folded[end..]) {
                continue;
            }
            let pos = starts.partition_point(|&s| s < end);
            let near = (pos < keywords.len()
                && Self::near(folded, keywords[pos].0, keywords[pos].1, start, end))
                || (pos > 0
                    && Self::near(folded, keywords[pos - 1].0, keywords[pos - 1].1, start, end));
            if !near {
                continue;
            }
            let digits: String = m.as_str().chars().filter(|c| c.is_ascii_digit()).collect();
            if digits.len() >= 4 {
                found.insert(digits);
                if found.len() > 1 {
                    return OneTimeCodeMatch {
                        code: None,
                        ambiguous: true,
                    };
                }
            }
        }

        if found.len() == 1 {
            OneTimeCodeMatch {
                code: found.into_iter().next(),
                ambiguous: false,
            }
        } else {
            OneTimeCodeMatch {
                code: None,
                ambiguous: false,
            }
        }
    }

    fn near(s: &str, a_start: usize, a_end: usize, b_start: usize, b_end: usize) -> bool {
        let (from, to) = if a_end <= b_start {
            (a_end, b_start)
        } else if b_end <= a_start {
            (b_end, a_start)
        } else {
            (0, 0)
        };
        let gap = &s[from..to];
        if gap.chars().count() > MAX_GAP_CHARS {
            return false;
        }
        !gap.contains('\n') && !gap.contains('\r')
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_valid_otps_and_rejects_ambiguous_or_false_positives() {
        assert_eq!(
            OneTimeCode::find("Your verification code is 482913."),
            Some("482913".to_string())
        );
        assert_eq!(
            OneTimeCode::find("Your OTP: 123-456 for login"),
            Some("123456".to_string())
        );
        assert_eq!(
            OneTimeCode::find("Use code 1234 5678 now"),
            Some("12345678".to_string())
        );
        assert_eq!(
            OneTimeCode::find("Ο κωδικός επαλήθευσής σας είναι 998877"),
            Some("998877".to_string())
        );

        // Two different codes -> ambiguous
        let two = OneTimeCode::search("Your code is 123456 or backup code 654321");
        assert!(two.ambiguous);
        assert_eq!(two.code, None);

        // Zip code, promo code, phone number, currency, card ending, year
        assert_eq!(OneTimeCode::find("Your zip code is 94107"), None);
        assert_eq!(OneTimeCode::find("Use promo code 2026"), None);
        assert_eq!(OneTimeCode::find("Call code 210-555-1234"), None);
        assert_eq!(OneTimeCode::find("Code EUR 1500 approved"), None);
        assert_eq!(OneTimeCode::find("Verify card ending in 4321"), None);
        assert_eq!(OneTimeCode::find("Code valid Nov 24, 2026"), None);
    }
}
