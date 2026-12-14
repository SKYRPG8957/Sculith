//! Bedrock content can include comments. Keep server mappings and Java
//! pack metadata on the strict JSON reader.
use std::path::Path;

use anyhow::{Context, Result};
use serde::de::DeserializeOwned;

use crate::{MAX_JSON_BYTES, parse_json, read_bounded};

pub fn read<T: DeserializeOwned>(path: &Path) -> Result<T> {
    parse(&read_bounded(path, MAX_JSON_BYTES)?)
        .with_context(|| format!("invalid Bedrock JSON in {}", path.display()))
}

pub fn parse<T: DeserializeOwned>(bytes: &[u8]) -> Result<T> {
    if !bytes.windows(2).any(|pair| pair == b"//" || pair == b"/*") {
        return Ok(parse_json(bytes)?);
    }
    // Work on the conversion copy only. Replace comments with whitespace
    // so tokens cannot merge and line/column diagnostics stay meaningful.
    let mut data = bytes.to_vec();
    let mut quoted = false;
    let mut i = 0;
    while i < data.len() {
        match data[i] {
            b'"' => quoted = !quoted,
            b'\\' if quoted => i += 1,
            b'/' if !quoted && data.get(i + 1) == Some(&b'/') => {
                while i < data.len() && !matches!(data[i], b'\r' | b'\n') {
                    data[i] = b' ';
                    i += 1;
                }
                continue;
            }
            b'/' if !quoted && data.get(i + 1) == Some(&b'*') => {
                let end = data[i + 2..]
                    .windows(2)
                    .position(|pair| pair == b"*/")
                    .context("unterminated block comment")?
                    + i
                    + 4;
                for byte in &mut data[i..end] {
                    if !matches!(*byte, b'\r' | b'\n') {
                        *byte = b' ';
                    }
                }
                i = end;
                continue;
            }
            _ => {}
        }
        i += 1;
    }
    Ok(parse_json(&data)?)
}

#[cfg(test)]
mod tests {
    use super::parse;
    use serde_json::{Value, json};

    #[test]
    fn handles_escapes_and_preserves_token_boundaries() -> anyhow::Result<()> {
        let text = br#"[ "a\"//b", "c\\", /* " */ "d/*e*/", // inline
        42 ]"#;
        assert_eq!(
            parse::<Value>(text)?,
            json!(["a\"//b", "c\\", "d/*e*/", 42])
        );
        for invalid in ["{} /*", "{} /*/", "[1/**/2]", "tr//\nue", "{\"a\":/}"] {
            assert!(parse::<Value>(invalid.as_bytes()).is_err());
        }
        Ok(())
    }
}
