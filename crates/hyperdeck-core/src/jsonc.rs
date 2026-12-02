use serde::de::DeserializeOwned;
use serde_json::Value;

/// Strips `//` line comments, `/* ... */` block comments, and trailing commas outside JSON strings
/// to match `.NET System.Text.Json`'s `ReadCommentHandling.Skip` + `AllowTrailingCommas = true`.
pub fn strip_jsonc(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(bytes.len());
    let mut i = 0;
    let mut in_string = false;

    while i < bytes.len() {
        let b = bytes[i];
        if in_string {
            if b == b'\\' && i + 1 < bytes.len() {
                let start = i;
                i += 2;
                out.push_str(&input[start..i]);
                continue;
            }
            if b == b'"' {
                in_string = false;
                out.push('"');
                i += 1;
                continue;
            }
            let ch = input[i..].chars().next().unwrap();
            out.push(ch);
            i += ch.len_utf8();
            continue;
        }

        if b == b'"' {
            in_string = true;
            out.push('"');
            i += 1;
        } else if b == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'/' {
            i += 2;
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
        } else if b == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'*' {
            i += 2;
            while i + 1 < bytes.len() && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                if bytes[i] == b'\n' {
                    out.push('\n');
                }
                i += 1;
            }
            if i + 1 < bytes.len() {
                i += 2;
            } else {
                i = bytes.len();
            }
        } else if b == b',' {
            // Look ahead past whitespace and comments to see if next token is `}` or `]`
            let mut j = i + 1;
            let mut trailing = false;
            while j < bytes.len() {
                let c = bytes[j];
                if c.is_ascii_whitespace() {
                    j += 1;
                } else if c == b'/' && j + 1 < bytes.len() && bytes[j + 1] == b'/' {
                    j += 2;
                    while j < bytes.len() && bytes[j] != b'\n' {
                        j += 1;
                    }
                } else if c == b'/' && j + 1 < bytes.len() && bytes[j + 1] == b'*' {
                    j += 2;
                    while j + 1 < bytes.len() && !(bytes[j] == b'*' && bytes[j + 1] == b'/') {
                        j += 1;
                    }
                    j = (j + 2).min(bytes.len());
                } else {
                    if c == b'}' || c == b']' {
                        trailing = true;
                    }
                    break;
                }
            }
            if !trailing {
                out.push(',');
            }
            i += 1;
        } else {
            let ch = input[i..].chars().next().unwrap();
            out.push(ch);
            i += ch.len_utf8();
        }
    }

    out
}

pub fn parse_jsonc_value(input: &str) -> Result<Value, serde_json::Error> {
    let cleaned = strip_jsonc(input);
    serde_json::from_str(&cleaned)
}

pub fn parse_jsonc<T: DeserializeOwned>(input: &str) -> Result<T, serde_json::Error> {
    let cleaned = strip_jsonc(input);
    serde_json::from_str(&cleaned)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_comments_and_trailing_commas_preserving_urls() {
        let src = r#"{
            // comment with "quotes"
            "url": "https://example.com//path/*", /* inline */
            "arr": [1, 2, ],
            /* multi
               line */
            "ok": true,
        }"#;
        let val = parse_jsonc_value(src).unwrap();
        assert_eq!(val["url"], "https://example.com//path/*");
        assert_eq!(val["arr"], serde_json::json!([1, 2]));
        assert_eq!(val["ok"], true);
    }
}
