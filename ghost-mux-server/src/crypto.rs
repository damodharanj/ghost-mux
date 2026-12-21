//! Small building blocks shared by auth (WebAuthn) and Web Push.

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use sha2::{Digest, Sha256};

pub fn random_bytes<const N: usize>() -> [u8; N] {
    let mut buf = [0u8; N];
    getrandom::getrandom(&mut buf).expect("the OS random number generator is unavailable");
    buf
}

/// A random token of `N` bytes, base64url-encoded.
pub fn random_token<const N: usize>() -> String {
    b64url(&random_bytes::<N>())
}

pub fn b64url(bytes: &[u8]) -> String {
    URL_SAFE_NO_PAD.encode(bytes)
}

/// Decodes base64url or standard base64, with or without padding.
pub fn b64_decode(text: &str) -> Option<Vec<u8>> {
    let cleaned: String = text
        .trim()
        .trim_end_matches('=')
        .chars()
        .map(|c| match c {
            '+' => '-',
            '/' => '_',
            other => other,
        })
        .collect();
    URL_SAFE_NO_PAD.decode(cleaned).ok()
}

pub fn sha256(bytes: &[u8]) -> [u8; 32] {
    Sha256::digest(bytes).into()
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    sha256(bytes).iter().map(|b| format!("{b:02x}")).collect()
}

/// Compares secrets without exiting early on the first difference.
pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

// --- Minimal CBOR (RFC 8949) decoding, enough for WebAuthn attestation objects ---

#[derive(Debug, Clone, PartialEq)]
pub enum Cbor {
    Int(i128),
    Bytes(Vec<u8>),
    Text(String),
    Array(Vec<Cbor>),
    Map(Vec<(Cbor, Cbor)>),
    Simple(u64),
    Float,
}

impl Cbor {
    pub fn get(&self, key: &Cbor) -> Option<&Cbor> {
        match self {
            Cbor::Map(entries) => entries.iter().find(|(k, _)| k == key).map(|(_, v)| v),
            _ => None,
        }
    }

    pub fn get_text(&self, key: &str) -> Option<&Cbor> {
        self.get(&Cbor::Text(key.to_string()))
    }

    pub fn get_int(&self, key: i128) -> Option<&Cbor> {
        self.get(&Cbor::Int(key))
    }

    pub fn as_bytes(&self) -> Option<&[u8]> {
        match self {
            Cbor::Bytes(b) => Some(b),
            _ => None,
        }
    }

    pub fn as_int(&self) -> Option<i128> {
        match self {
            Cbor::Int(i) => Some(*i),
            _ => None,
        }
    }
}

/// Decodes one CBOR item from the start of `data`; returns it and the bytes used.
pub fn cbor_decode(data: &[u8]) -> Result<(Cbor, usize), String> {
    let mut pos = 0;
    let value = decode_item(data, &mut pos, 0)?;
    Ok((value, pos))
}

fn take<'a>(data: &'a [u8], pos: &mut usize, n: usize) -> Result<&'a [u8], String> {
    let end = pos.checked_add(n).filter(|e| *e <= data.len()).ok_or("CBOR: truncated")?;
    let slice = &data[*pos..end];
    *pos = end;
    Ok(slice)
}

fn decode_item(data: &[u8], pos: &mut usize, depth: usize) -> Result<Cbor, String> {
    if depth > 16 {
        return Err("CBOR: nested too deeply".into());
    }
    let initial = take(data, pos, 1)?[0];
    let major = initial >> 5;
    let info = initial & 0x1f;
    let arg: u64 = match info {
        0..=23 => info as u64,
        24 => take(data, pos, 1)?[0] as u64,
        25 => u16::from_be_bytes(take(data, pos, 2)?.try_into().unwrap()) as u64,
        26 => u32::from_be_bytes(take(data, pos, 4)?.try_into().unwrap()) as u64,
        27 => u64::from_be_bytes(take(data, pos, 8)?.try_into().unwrap()),
        _ => return Err("CBOR: indefinite lengths are not supported".into()),
    };
    let len = |arg: u64| -> Result<usize, String> {
        usize::try_from(arg).ok().filter(|n| *n <= data.len()).ok_or_else(|| "CBOR: bad length".to_string())
    };
    Ok(match major {
        0 => Cbor::Int(arg as i128),
        1 => Cbor::Int(-1 - arg as i128),
        2 => Cbor::Bytes(take(data, pos, len(arg)?)?.to_vec()),
        3 => Cbor::Text(String::from_utf8_lossy(take(data, pos, len(arg)?)?).into_owned()),
        4 => {
            let n = len(arg)?;
            let mut items = Vec::with_capacity(n);
            for _ in 0..n {
                items.push(decode_item(data, pos, depth + 1)?);
            }
            Cbor::Array(items)
        }
        5 => {
            let n = len(arg)?;
            let mut entries = Vec::with_capacity(n);
            for _ in 0..n {
                let k = decode_item(data, pos, depth + 1)?;
                let v = decode_item(data, pos, depth + 1)?;
                entries.push((k, v));
            }
            Cbor::Map(entries)
        }
        6 => decode_item(data, pos, depth + 1)?, // tag: keep the tagged value
        7 => match info {
            25..=27 => Cbor::Float,
            _ => Cbor::Simple(arg),
        },
        _ => unreachable!(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cbor_decodes_maps_with_int_and_text_keys() {
        // {1: 2, 3: -7, -1: 1, "fmt": "none", "b": h'0102'}
        let data = [
            0xa5, 0x01, 0x02, 0x03, 0x26, 0x20, 0x01, 0x63, b'f', b'm', b't', 0x64, b'n', b'o', b'n', b'e', 0x61, b'b',
            0x42, 0x01, 0x02,
        ];
        let (value, used) = cbor_decode(&data).unwrap();
        assert_eq!(used, data.len());
        assert_eq!(value.get_int(1).and_then(Cbor::as_int), Some(2));
        assert_eq!(value.get_int(3).and_then(Cbor::as_int), Some(-7));
        assert_eq!(value.get_int(-1).and_then(Cbor::as_int), Some(1));
        assert_eq!(value.get_text("fmt"), Some(&Cbor::Text("none".into())));
        assert_eq!(value.get_text("b").and_then(Cbor::as_bytes), Some(&[1u8, 2][..]));
        assert!(cbor_decode(&[0x42, 0x01]).is_err(), "truncated input is rejected");
    }

    #[test]
    fn base64_accepts_both_alphabets() {
        assert_eq!(b64_decode("-_8").unwrap(), vec![0xfb, 0xff]);
        assert_eq!(b64_decode("+/8=").unwrap(), vec![0xfb, 0xff]);
        assert_eq!(b64url(&[0xfb, 0xff]), "-_8");
    }
}
