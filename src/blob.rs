use anyhow::{bail, Result};
use serde_json::Value;
use std::collections::BTreeSet;

pub const BASE32_ALPHABET: &[u8; 32] = b"abcdefghijklmnopqrstuvwxyz792013";

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct BlobRef {
    pub hash: String,
    pub shard: u8,
}

pub fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut output = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        output.push(HEX[(byte >> 4) as usize] as char);
        output.push(HEX[(byte & 0x0f) as usize] as char);
    }
    output
}

pub fn hex_decode(value: &str) -> Result<Vec<u8>> {
    if value.len() % 2 != 0 {
        bail!("hex value has odd length");
    }
    let mut output = Vec::with_capacity(value.len() / 2);
    for pair in value.as_bytes().chunks_exact(2) {
        let high = hex_digit(pair[0])?;
        let low = hex_digit(pair[1])?;
        output.push((high << 4) | low);
    }
    Ok(output)
}

fn hex_digit(byte: u8) -> Result<u8> {
    match byte {
        b'0'..=b'9' => Ok(byte - b'0'),
        b'a'..=b'f' => Ok(byte - b'a' + 10),
        b'A'..=b'F' => Ok(byte - b'A' + 10),
        _ => bail!("invalid hex digit"),
    }
}

pub fn decode_base32(value: &str) -> Result<Vec<u8>> {
    let mut accumulator = 0u32;
    let mut bits = 0u32;
    let mut output = Vec::with_capacity(value.len() * 5 / 8);
    for char in value.bytes() {
        let digit = BASE32_ALPHABET
            .iter()
            .position(|candidate| *candidate == char)
            .ok_or_else(|| anyhow::anyhow!("invalid base32 character"))? as u32;
        accumulator = (accumulator << 5) | digit;
        bits += 5;
        while bits >= 8 {
            bits -= 8;
            output.push(((accumulator >> bits) & 0xff) as u8);
            accumulator &= if bits == 0 { 0 } else { (1 << bits) - 1 };
        }
    }
    Ok(output)
}

pub fn encode_base32(bytes: &[u8]) -> String {
    let mut accumulator = 0u32;
    let mut bits = 0u32;
    let mut output = String::with_capacity(bytes.len() * 8 / 5 + 1);
    for byte in bytes {
        accumulator = (accumulator << 8) | *byte as u32;
        bits += 8;
        while bits >= 5 {
            bits -= 5;
            output.push(BASE32_ALPHABET[((accumulator >> bits) & 0x1f) as usize] as char);
            accumulator &= if bits == 0 { 0 } else { (1 << bits) - 1 };
        }
    }
    if bits > 0 {
        output.push(BASE32_ALPHABET[((accumulator << (5 - bits)) & 0x1f) as usize] as char);
    }
    output
}

pub fn decode_id(value: &str) -> Result<u64> {
    let mut result = 0u64;
    for char in value.bytes() {
        let digit = BASE32_ALPHABET
            .iter()
            .position(|candidate| *candidate == char)
            .ok_or_else(|| anyhow::anyhow!("invalid id character"))? as u64;
        result = result
            .checked_mul(32)
            .and_then(|value| value.checked_add(digit))
            .ok_or_else(|| anyhow::anyhow!("id overflow"))?;
    }
    Ok(result)
}

pub fn leb128(mut value: u64) -> Vec<u8> {
    let mut output = Vec::new();
    loop {
        let mut byte = (value & 0x7f) as u8;
        value >>= 7;
        if value != 0 {
            byte |= 0x80;
        }
        output.push(byte);
        if value == 0 {
            return output;
        }
    }
}

/// Extract the raw SHA-256 blob hash and its purge shard from a Stalwart BlobId.
pub fn blob_ref(blob_id: &str) -> Result<BlobRef> {
    let raw = decode_base32(blob_id)?;
    if raw.len() < 33 {
        bail!("BlobId is too short");
    }
    let hash = hex_encode(&raw[1..33]);
    Ok(BlobRef {
        hash,
        shard: raw[1],
    })
}

/// Construct a superuser BlobId for a hash. `fetchAnyBlob` allows checking whether the
/// payload itself still exists, independently of account/document links.
pub fn superuser_blob_id(hash_hex: &str) -> Result<String> {
    let hash = hex_decode(hash_hex)?;
    if hash.len() != 32 {
        bail!("blob hash must contain 32 bytes");
    }
    let mut raw = Vec::with_capacity(1 + 32 + 10 + 10);
    raw.push(0x20); // Reserved class, no section encoding.
    raw.extend_from_slice(&hash);
    raw.extend_from_slice(&leb128(u32::MAX as u64));
    raw.extend_from_slice(&leb128(u64::MAX));
    Ok(encode_base32(&raw))
}

pub fn collect_blob_ids(value: &Value, output: &mut BTreeSet<String>) {
    match value {
        Value::Object(map) => {
            if let Some(Value::String(blob_id)) = map.get("blobId") {
                output.insert(blob_id.clone());
            }
            for child in map.values() {
                collect_blob_ids(child, output);
            }
        }
        Value::Array(items) => {
            for child in items {
                collect_blob_ids(child, output);
            }
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blob_id_decoding_extracts_hash_and_shard() {
        let reference = blob_ref("cgpgfxz112tue13wckbj20ol0szkzcpd0fsmabfymg2ip7ygztogaeiaagsq1ki").unwrap();
        assert_eq!(reference.hash, "9e62df3ef727427bf612829e75cbecb2ac89e3e964c004b861b887eb06ccdc60");
        assert_eq!(reference.shard, 0x9e);
    }

    #[test]
    fn base32_roundtrip_and_superuser_id() {
        for value in [b"a".as_slice(), b"hello".as_slice(), &[0, 1, 2, 3, 254, 255]] {
            assert_eq!(decode_base32(&encode_base32(value)).unwrap(), value);
        }
        let hash = "9e62df3ef727427bf612829e75cbecb2ac89e3e964c004b861b887eb06ccdc60";
        let id = superuser_blob_id(hash).unwrap();
        let raw = decode_base32(&id).unwrap();
        assert_eq!(raw[0], 0x20);
        assert_eq!(hex_encode(&raw[1..33]), hash);
        assert!(raw.len() > 33);
    }

    #[test]
    fn id_decoding_matches_stalwart_ids() {
        assert_eq!(decode_id("b").unwrap(), 1);
        assert_eq!(decode_id("h").unwrap(), 7);
        assert_eq!(decode_id("r").unwrap(), 17);
        assert_eq!(decode_id("u").unwrap(), 20);
        assert_eq!(decode_id("w").unwrap(), 22);
        assert_eq!(decode_id("d333333").unwrap(), u32::MAX as u64);
    }

    #[test]
    fn collects_nested_blob_ids() {
        let value = serde_json::json!({
            "textBody": [{"blobId": "one"}],
            "bodyStructure": {"subParts": [{"blobId": "two"}, {"blobId": null}]},
            "attachments": [{"blobId": "one"}]
        });
        let mut ids = BTreeSet::new();
        collect_blob_ids(&value, &mut ids);
        assert_eq!(ids.into_iter().collect::<Vec<_>>(), vec!["one", "two"]);
    }
}
