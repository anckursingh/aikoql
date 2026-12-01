//! Entity embeddings as one compact binary value: half-precision floats, no JSON.
//!
//! The JSON map spent about 11 bytes per float and had to be parsed whole on first use; this is 2 bytes per float.
//! Layout: magic `EMB1`, then per entry u16 key length, key (UTF-8), u16 dimensions, dimensions x u16 (f16, little endian).
//! Half precision keeps cosine similarity to about 1e-3, far below the gaps between ranked entities.
//! `decode_embeddings` also reads the older JSON text form, so existing snapshots keep working.
use half::f16;
use std::collections::HashMap;

const MAGIC: &[u8; 4] = b"EMB1";

pub fn encode_embeddings(map: &HashMap<String, Vec<f32>>) -> Vec<u8> {
    let mut out = MAGIC.to_vec();
    for (key, v) in map {
        // keys and vectors beyond u16 are not produced (entity names, <= a few thousand dims); skip rather than corrupt
        let (Ok(klen), Ok(dims)) = (u16::try_from(key.len()), u16::try_from(v.len())) else {
            continue;
        };
        out.extend_from_slice(&klen.to_le_bytes());
        out.extend_from_slice(key.as_bytes());
        out.extend_from_slice(&dims.to_le_bytes());
        for x in v {
            out.extend_from_slice(&f16::from_f32(*x).to_le_bytes());
        }
    }
    out
}

pub fn decode_embeddings(bytes: &[u8]) -> Option<HashMap<String, Vec<f32>>> {
    let Some(mut rest) = bytes.strip_prefix(MAGIC) else {
        return serde_json::from_slice(bytes).ok();
    };
    let mut map = HashMap::new();
    while !rest.is_empty() {
        let (klen, r) = take_u16(rest)?;
        let (key, r) = split(r, klen as usize)?;
        let (dims, r) = take_u16(r)?;
        let (raw, r) = split(r, dims as usize * 2)?;
        let v = raw
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| f16::from_le_bytes(*c).to_f32())
            .collect();
        map.insert(String::from_utf8(key.to_vec()).ok()?, v);
        rest = r;
    }
    Some(map)
}

fn split(b: &[u8], n: usize) -> Option<(&[u8], &[u8])> {
    (b.len() >= n).then(|| b.split_at(n))
}

fn take_u16(b: &[u8]) -> Option<(u16, &[u8])> {
    let (h, r) = split(b, 2)?;
    Some((u16::from_le_bytes([h[0], h[1]]), r))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cosine_similarity;

    fn sample(n: usize, dims: usize) -> HashMap<String, Vec<f32>> {
        let mut seed = 7u64;
        let mut next = move || {
            seed = seed
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            ((seed >> 33) as f32 / (1u64 << 31) as f32) - 0.5
        };
        (0..n)
            .map(|i| {
                (
                    format!("doc::Entity{i}"),
                    (0..dims).map(|_| next()).collect(),
                )
            })
            .collect()
    }

    #[test]
    fn it_round_trips_within_half_precision() {
        let m = sample(50, 384);
        let back = decode_embeddings(&encode_embeddings(&m)).expect("decodes");
        assert_eq!(back.len(), m.len());
        for (k, v) in &m {
            let b = &back[k];
            assert_eq!(b.len(), v.len());
            assert!(cosine_similarity(v, b) > 0.99999, "{k}");
        }
    }

    #[test]
    fn it_is_at_least_five_times_smaller_than_the_json_form() {
        let m = sample(200, 384);
        let json = serde_json::to_string(&m).unwrap().len();
        let bin = encode_embeddings(&m).len();
        assert!(
            bin > 0 && bin * 5 <= json,
            "binary {bin} bytes vs json {json}"
        );
    }

    #[test]
    fn it_reads_the_older_json_form() {
        let m = sample(3, 8);
        let json = serde_json::to_string(&m).unwrap();
        assert_eq!(decode_embeddings(json.as_bytes()), Some(m));
    }

    #[test]
    fn a_truncated_or_foreign_value_decodes_to_none() {
        let bin = encode_embeddings(&sample(3, 8));
        for cut in [0, 3, 5, bin.len() - 1] {
            assert!(decode_embeddings(&bin[..cut]).is_none(), "cut {cut}");
        }
        assert!(decode_embeddings(b"not embeddings").is_none());
    }
}
