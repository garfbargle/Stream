use std::fmt;

/// Six decimal digits, generated from a CSPRNG. Displayed as `483 910`.
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct PairingCode(String);

impl PairingCode {
    pub const LEN: usize = 6;

    pub fn generate() -> Self {
        // Uniform in [0, 1_000_000). u32 rejection sampling to avoid modulo bias.
        let n = loop {
            let r: u32 = rand::random();
            if r < u32::MAX - (u32::MAX % 1_000_000) {
                break r % 1_000_000;
            }
        };
        Self(format!("{n:06}"))
    }

    /// Normalize user input (strip spaces/dashes). Returns None unless exactly six digits.
    pub fn parse(s: &str) -> Option<Self> {
        let d: String = s.chars().filter(|c| c.is_ascii_digit()).collect();
        if d.len() == Self::LEN && s.chars().all(|c| c.is_ascii_digit() || c == ' ' || c == '-') {
            Some(Self(d))
        } else {
            None
        }
    }
    pub fn as_str(&self) -> &str {
        &self.0
    }
    pub fn display(&self) -> String {
        format!("{} {}", &self.0[..3], &self.0[3..])
    }
}

impl fmt::Debug for PairingCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("PairingCode(******)")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn parse_and_format() {
        assert_eq!(PairingCode::parse("483 910").unwrap().as_str(), "483910");
        assert_eq!(PairingCode::parse("483-910").unwrap().display(), "483 910");
        assert!(PairingCode::parse("48391").is_none());
        assert!(PairingCode::parse("48391a").is_none());
        assert!(PairingCode::parse("4839100").is_none());
        let g = PairingCode::generate();
        assert_eq!(g.as_str().len(), 6);
    }
}

/// An enrollment code: the secret the *client* issues and the host presents
/// when it claims the enrollment, embedded in the host install command.
///
/// Unlike [`PairingCode`], nobody reads this off a screen and retypes it under
/// time pressure — it is copied as part of a one-line command — so it is sized
/// for entropy rather than for a six-digit display: 10 Crockford base32 symbols
/// ≈ 50 bits. That is what lets the enrollment window be minutes long (a host
/// download and install) instead of the 180 s a guessable code must live under.
///
/// Crockford's alphabet omits I, L, O and U, so the code cannot contain a
/// character that reads as another one, and [`parse`](Self::parse) folds the
/// confusable inputs (`i`/`l` → `1`, `o` → `0`) back before validating.
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct EnrollCode(String);

impl EnrollCode {
    pub const LEN: usize = 10;
    const ALPHABET: &'static [u8] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";

    pub fn generate() -> Self {
        let mut bytes = [0u8; Self::LEN];
        rand::RngCore::fill_bytes(&mut rand::thread_rng(), &mut bytes);
        // 32 symbols divides 256 evenly, so masking to 5 bits is unbiased.
        Self(bytes.iter().map(|b| Self::ALPHABET[(b & 0x1f) as usize] as char).collect())
    }

    /// Normalize user input: case-folded, dashes and spaces stripped, and the
    /// Crockford confusables mapped onto their digits. `None` unless the result
    /// is exactly [`LEN`](Self::LEN) symbols of the alphabet.
    pub fn parse(s: &str) -> Option<Self> {
        let mut out = String::with_capacity(Self::LEN);
        for c in s.chars() {
            match c {
                '-' | ' ' | '_' => continue,
                _ => {}
            }
            let c = match c.to_ascii_uppercase() {
                'I' | 'L' => '1',
                'O' => '0',
                other => other,
            };
            if !Self::ALPHABET.contains(&(c as u8)) {
                return None;
            }
            if out.len() == Self::LEN {
                return None;
            }
            out.push(c);
        }
        (out.len() == Self::LEN).then_some(Self(out))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Grouped for reading aloud or retyping: `K7M2-9XQP-4T`.
    pub fn display(&self) -> String {
        let s = &self.0;
        format!("{}-{}-{}", &s[..4], &s[4..8], &s[8..])
    }
}

impl fmt::Debug for EnrollCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("EnrollCode(**********)")
    }
}

#[cfg(test)]
mod enroll_tests {
    use super::*;

    #[test]
    fn generated_codes_are_alphabet_only_and_unique() {
        let a = EnrollCode::generate();
        let b = EnrollCode::generate();
        assert_eq!(a.as_str().len(), EnrollCode::LEN);
        assert!(a.as_str().bytes().all(|c| EnrollCode::ALPHABET.contains(&c)));
        assert_ne!(a.as_str(), b.as_str(), "50 bits should not collide across two draws");
    }

    #[test]
    fn parse_folds_confusables_and_separators() {
        let c = EnrollCode::parse("k7m2-9xqp-4t").unwrap();
        assert_eq!(c.as_str(), "K7M29XQP4T");
        // I/L/O are not in the alphabet; they fold to the digits they resemble.
        assert_eq!(EnrollCode::parse("IL0O123456").unwrap().as_str(), "1100123456");
        assert_eq!(EnrollCode::parse("K7M2 9XQP 4T").unwrap().as_str(), "K7M29XQP4T");
    }

    #[test]
    fn parse_rejects_wrong_length_and_bad_symbols() {
        assert!(EnrollCode::parse("K7M29XQP4").is_none(), "too short");
        assert!(EnrollCode::parse("K7M29XQP4TZ").is_none(), "too long");
        assert!(EnrollCode::parse("K7M29XQP4!").is_none(), "punctuation is not a separator");
        assert!(EnrollCode::parse("").is_none());
    }

    #[test]
    fn display_groups_without_losing_information() {
        let c = EnrollCode::parse("K7M29XQP4T").unwrap();
        assert_eq!(c.display(), "K7M2-9XQP-4T");
        assert_eq!(EnrollCode::parse(&c.display()).unwrap(), c);
    }
}
