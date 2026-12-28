//! A creator's public key as people copy it, `npub1…` (NIP-19), and as a video's address has
//! it, in hex. Public keys only: nothing here reads or writes a secret one.

/// The bech32 alphabet (BIP-173).
pub const ALPHABET: &[u8; 32] = b"qpzry9x8gf2tvdw0s3jn54khce6mua7l";

/// The prefix of a public key.
const HRP: &str = "npub";

/// The public key `key` as an npub.
pub fn encode(key: &[u8; 32]) -> String {
    bech32(HRP, key)
}

/// The public key in hex that `npub` encodes, once its checksum is checked: `None` for
/// anything else, one cut short or mistyped among them.
pub fn key(npub: &str) -> Option<String> {
    let values = npub
        .strip_prefix(HRP)?
        .strip_prefix('1')?
        .bytes()
        .map(|c| ALPHABET.iter().position(|&x| x == c).map(|i| i as u8))
        .collect::<Option<Vec<u8>>>()?;
    let mut summed = hrp_values(HRP);
    summed.extend(&values);
    if polymod(&summed) != 1 {
        return None;
    }
    let (mut out, mut acc, mut bits) = (Vec::new(), 0u32, 0u32);
    for &v in &values[..values.len().checked_sub(6)?] {
        acc = ((acc << 5) | u32::from(v)) & 0xfff;
        bits += 5;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
        }
    }
    // What is left over is padding, all zero.
    (out.len() == 32 && bits < 5 && acc & ((1 << bits) - 1) == 0).then(|| hex(&out))
}

/// `bytes` in lowercase hex.
pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// `data` in bech32 under the prefix `hrp`. The bytes are regrouped into 5-bit values, the
/// last padded with zero bits, and six checksum values follow (BIP-173).
fn bech32(hrp: &str, data: &[u8]) -> String {
    let mut values = Vec::with_capacity(data.len() * 8 / 5 + 1);
    let (mut acc, mut bits) = (0u32, 0u32);
    for &b in data {
        acc = ((acc << 8) | u32::from(b)) & 0xfff;
        bits += 8;
        while bits >= 5 {
            bits -= 5;
            values.push(((acc >> bits) & 31) as u8);
        }
    }
    if bits > 0 {
        values.push(((acc << (5 - bits)) & 31) as u8);
    }
    let mut summed = hrp_values(hrp);
    summed.extend(&values);
    summed.extend([0; 6]);
    let sum = polymod(&summed) ^ 1;
    let check = (0..6).map(|i| ((sum >> (5 * (5 - i))) & 31) as u8);
    let mut out = format!("{hrp}1");
    out.extend(
        values
            .into_iter()
            .chain(check)
            .map(|v| ALPHABET[usize::from(v)] as char),
    );
    out
}

/// The prefix as the checksum covers it: each byte's high bits, a zero, then its low bits.
fn hrp_values(hrp: &str) -> Vec<u8> {
    let mut v: Vec<u8> = hrp.bytes().map(|b| b >> 5).collect();
    v.push(0);
    v.extend(hrp.bytes().map(|b| b & 31));
    v
}

/// The bech32 checksum function over 5-bit values (BIP-173).
fn polymod(values: &[u8]) -> u32 {
    const GEN: [u32; 5] = [
        0x3b6a_57b2,
        0x2650_8e6d,
        0x1ea1_19fa,
        0x3d42_33dd,
        0x2a14_62b3,
    ];
    let mut chk = 1u32;
    for &v in values {
        let top = chk >> 25;
        chk = ((chk & 0x01ff_ffff) << 5) ^ u32::from(v);
        for (i, g) in GEN.iter().enumerate() {
            if (top >> i) & 1 == 1 {
                chk ^= g;
            }
        }
    }
    chk
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_public_key_reads_back_from_its_npub_and_from_nothing_else() {
        // Known pairs: NIP-19's example, and 32 bytes of 0xab.
        let known = "3bf0c63fcb93463407af97a5e5ee64fa883d107ef9e558472c4eb9aaaefa459d";
        let mut bytes = [0u8; 32];
        for (i, b) in bytes.iter_mut().enumerate() {
            *b = u8::from_str_radix(&known[2 * i..2 * i + 2], 16).unwrap();
        }
        let npub = encode(&bytes);
        assert_eq!(
            npub,
            "npub180cvv07tjdrrgpa0j7j7tmnyl2yr6yr7l8j4s3evf6u64th6gkwsyjh6w6"
        );
        assert_eq!(key(&npub).as_deref(), Some(known));
        let ab = encode(&[0xab; 32]);
        assert_eq!(
            ab,
            "npub14w46h2at4w46h2at4w46h2at4w46h2at4w46h2at4w46h2at4w4scf6zts"
        );
        assert_eq!(key(&ab), Some("ab".repeat(32)));
        // One character changed, one left out, another case, another kind of key, too few
        // bytes, and what is no bech32 at all.
        for other in [
            &npub.replace("npub180", "npub181"),
            &npub.replace("npub180c", "npub180d"),
            &npub[..npub.len() - 1],
            &npub.to_uppercase(),
            &bech32("note", &bytes),
            &bech32("npub", &bytes[..31]),
            "npub1",
            "npub",
            "",
            known,
        ] {
            assert_eq!(key(other), None, "{other}");
        }
    }
}
