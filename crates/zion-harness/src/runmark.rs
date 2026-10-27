//! Stable, filesystem-safe run identifiers.
//!
//! [`run_mark`] names one `(task, mode, k, variant)` configuration. The same
//! inputs always produce the same single path component, and different inputs
//! do not share a mark. The digest is SHA-1 of the raw inputs, the same width
//! the reference uses to fingerprint a harness.

/// Filesystem-safe identifier for one recursion configuration.
///
/// The mark is a single path component: no separators, no spaces, no Windows
/// reserved characters. A full SHA-1 of the raw inputs is appended so sanitized
/// prefixes that collide (`a/b` versus `a_b`) still produce different marks.
pub fn run_mark(task_id: &str, mode: &str, k: usize, variant: &str) -> String {
    let raw = format!("{task_id}\u{1f}{mode}\u{1f}{k}\u{1f}{variant}");
    let digest = sha1_hex(raw.as_bytes());
    let mut parts = vec![
        sanitize_component(task_id),
        sanitize_component(mode),
        format!("k{k}"),
    ];
    if !variant.is_empty() {
        parts.push(sanitize_component(variant));
    }
    parts.push(digest);
    parts.join("--")
}

/// Lowercase hex SHA-1 of `data`.
pub(crate) fn sha1_hex(data: &[u8]) -> String {
    let digest = sha1(data);
    let mut out = String::with_capacity(40);
    for byte in digest {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

/// Lowercase hex SHA-1 of `data`, for callers outside this crate that need a
/// content fingerprint (an approval payload, a snapshot comparison).
///
/// Exposed rather than duplicated: a second hand-rolled SHA-1 in another crate is
/// a second thing to get wrong, and two fingerprints that disagree would be
/// indistinguishable from two payloads that disagree.
pub fn digest_hex(data: &[u8]) -> String {
    sha1_hex(data)
}

fn sanitize_component(value: &str) -> String {
    let mut out = String::new();
    for ch in value.chars() {
        if ch.is_ascii_alphanumeric() || ch == '-' {
            out.push(ch);
        } else {
            out.push('_');
        }
    }
    let trimmed = out.trim_matches('_');
    let clipped: String = trimmed.chars().take(40).collect();
    if clipped.is_empty() {
        "x".to_string()
    } else {
        clipped
    }
}

fn sha1(message: &[u8]) -> [u8; 20] {
    let mut h0: u32 = 0x6745_2301;
    let mut h1: u32 = 0xEFCD_AB89;
    let mut h2: u32 = 0x98BA_DCFE;
    let mut h3: u32 = 0x1032_5476;
    let mut h4: u32 = 0xC3D2_E1F0;

    let bit_len = (message.len() as u64) * 8;
    let mut data = Vec::with_capacity(message.len() + 64);
    data.extend_from_slice(message);
    data.push(0x80);
    while data.len() % 64 != 56 {
        data.push(0);
    }
    data.extend_from_slice(&bit_len.to_be_bytes());

    for chunk in data.chunks(64) {
        let mut w = [0u32; 80];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                chunk[i * 4],
                chunk[i * 4 + 1],
                chunk[i * 4 + 2],
                chunk[i * 4 + 3],
            ]);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }
        let (mut a, mut b, mut c, mut d, mut e) = (h0, h1, h2, h3, h4);
        for (i, word) in w.iter().enumerate() {
            let (f, k) = sha1_round(i, b, c, d);
            let temp = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(*word);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = temp;
        }
        h0 = h0.wrapping_add(a);
        h1 = h1.wrapping_add(b);
        h2 = h2.wrapping_add(c);
        h3 = h3.wrapping_add(d);
        h4 = h4.wrapping_add(e);
    }

    let mut out = [0u8; 20];
    out[0..4].copy_from_slice(&h0.to_be_bytes());
    out[4..8].copy_from_slice(&h1.to_be_bytes());
    out[8..12].copy_from_slice(&h2.to_be_bytes());
    out[12..16].copy_from_slice(&h3.to_be_bytes());
    out[16..20].copy_from_slice(&h4.to_be_bytes());
    out
}

fn sha1_round(i: usize, b: u32, c: u32, d: u32) -> (u32, u32) {
    match i {
        0..=19 => ((b & c) | ((!b) & d), 0x5A82_7999),
        20..=39 => (b ^ c ^ d, 0x6ED9_EBA1),
        40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1B_BCDC),
        _ => (b ^ c ^ d, 0xCA62_C1D6),
    }
}

/// Filesystem-safe, collision-resistant slug for a task id.
///
/// Safe characters are kept. Everything else, including `.` and separators,
/// becomes `_`. A SHA-1 of the original id is always appended, so `a/b` and
/// `a_b` do not share a slug, and the result never contains `..`.
pub fn slug(task_id: &str) -> String {
    let mut safe = String::new();
    for ch in task_id.chars() {
        if ch.is_ascii_alphanumeric() || ch == '-' {
            safe.push(ch);
        } else {
            safe.push('_');
        }
    }
    let trimmed = safe.trim_matches('_');
    let prefix: String = trimmed.chars().take(48).collect();
    let digest = sha1_hex(task_id.as_bytes());
    if prefix.is_empty() {
        format!("t--{digest}")
    } else {
        format!("{prefix}--{digest}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sha1_known_vectors() {
        assert_eq!(sha1_hex(b""), "da39a3ee5e6b4b0d3255bfef95601890afd80709");
        assert_eq!(sha1_hex(b"abc"), "a9993e364706816aba3e25717850c26c9cd0d89d");
    }

    #[test]
    fn run_mark_is_stable_and_filesystem_safe() {
        let mark = run_mark("acme/task 1", "parallel", 2, "v/1");
        assert_eq!(mark, run_mark("acme/task 1", "parallel", 2, "v/1"));
        assert_ne!(mark, run_mark("acme_task 1", "parallel", 2, "v/1"));
        assert_ne!(mark, run_mark("acme/task 1", "sequential", 2, "v/1"));
        assert_ne!(mark, run_mark("acme/task 1", "parallel", 3, "v/1"));
        assert_ne!(mark, run_mark("acme/task 1", "parallel", 2, ""));
        assert!(mark.contains("k2"), "{mark}");
        assert!(!mark.contains('/') && !mark.contains('\\'), "{mark}");
        assert!(!mark.contains(' ') && !mark.contains(':'), "{mark}");
        assert!(!mark.contains(".."), "{mark}");
    }

    #[test]
    fn slug_is_deterministic_and_collision_resistant() {
        assert_eq!(slug("task-1"), slug("task-1"));
        assert_ne!(slug("a/b"), slug("a__b"));
        assert_ne!(slug("a/b"), slug("a_b"));
        assert_ne!(slug("a/b"), slug("a\\b"));
        let slugged = slug("a/b");
        assert!(
            !slugged.contains('/') && !slugged.contains('\\'),
            "{slugged}"
        );
        assert!(!slugged.contains(".."), "{slugged}");
        assert!(slugged.contains("--"), "{slugged}");
        assert_eq!(slug("a/b"), slug("a/b"));
    }
}
