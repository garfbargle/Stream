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
