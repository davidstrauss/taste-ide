//! An object's name, in either format the IDE reads.
//!
//! 40 hex digits for SHA-1, 64 for SHA-256, kept as the lowercase hex
//! `git` prints. Two of different lengths are never equal, which is right:
//! they are names in different repositories. This is `taste_git::Oid`,
//! and the only object-id type the crate hands out; libgit2's, which is
//! twenty bytes and so SHA-1 only, stays inside the bodies that still run
//! on libgit2 until the last of them has moved to the git command
//! (docs/spikes/git-cli.md → "The type that changes").
//!
//! **Kept in a fixed buffer rather than a `String`**, so it is `Copy` as
//! libgit2's was: every caller that passed one by value, compared two, or
//! put one in a map key goes on doing so unchanged, and a zero can be a
//! constant.

use std::cmp::Ordering;
use std::fmt;
use std::hash::{Hash, Hasher};
use std::str::FromStr;

use anyhow::{bail, Result};

/// The longest name: a SHA-256 one.
const MAX: usize = 64;

/// An object's name: 40 or 64 lowercase hex digits.
#[derive(Clone, Copy)]
pub struct Oid {
    /// The digits, `len` of them, the rest zero bytes.
    hex: [u8; MAX],
    /// 40 or 64.
    len: u8,
}

impl Oid {
    /// The SHA-1 name of no object, as `update-ref` takes it for "must not
    /// exist" in a SHA-1 repository. A zero carries a format, because git
    /// refuses one of the other repository's length; where the format is
    /// not known — a placeholder that is never handed to git — this is the
    /// one to use, and where it is, [`Oid::zero_like`] makes one the length
    /// of a name from the same repository.
    pub const ZERO_SHA1: Oid = Oid::zeros(40);
    /// The SHA-256 name of no object.
    pub const ZERO_SHA256: Oid = Oid::zeros(64);

    const fn zeros(len: u8) -> Oid {
        let mut hex = [0u8; MAX];
        let mut i = 0;
        while i < len as usize {
            hex[i] = b'0';
            i += 1;
        }
        Oid { hex, len }
    }

    /// `text` as a full object name, lowercased and trimmed; refused unless
    /// it is 40 or 64 hex digits. A short name is not one: it names an
    /// object only in a repository, and `git rev-parse` is what reads it.
    pub fn parse(text: &str) -> Result<Self> {
        let text = text.trim();
        let hex = text.bytes().all(|b| b.is_ascii_hexdigit());
        if !hex || !matches!(text.len(), 40 | 64) {
            bail!("{text:?} is not an object name");
        }
        let mut digits = [0u8; MAX];
        for (to, from) in digits.iter_mut().zip(text.bytes()) {
            *to = from.to_ascii_lowercase();
        }
        Ok(Self {
            hex: digits,
            len: text.len() as u8,
        })
    }

    /// The digits.
    pub fn as_str(&self) -> &str {
        // Only ASCII hex digits are ever written below `len`.
        std::str::from_utf8(&self.hex[..self.len as usize]).expect("an object name is ASCII")
    }

    /// Whether this is the name of no object: all zeros, of either length.
    pub fn is_zero(&self) -> bool {
        self.as_str().bytes().all(|b| b == b'0')
    }

    /// The name of no object in the same format as this one.
    pub fn zero_like(&self) -> Oid {
        Oid::zeros(self.len)
    }

    /// Whether this is a SHA-256 name rather than a SHA-1 one.
    pub fn is_sha256(&self) -> bool {
        self.len as usize == MAX
    }

    /// The first `n` digits, as a short name is printed.
    pub fn short(&self, n: usize) -> &str {
        let digits = self.as_str();
        &digits[..n.min(digits.len())]
    }

    /// libgit2's name for a name of ours. Batch 6 removes this with the
    /// last of libgit2 (docs/spikes/git-cli.md); until then it is how a
    /// body still on libgit2 takes a name from a caller.
    pub(crate) fn from_git2(oid: git2::Oid) -> Oid {
        Oid::parse(&oid.to_string()).expect("libgit2 prints a SHA-1 name")
    }

    /// Ours as libgit2's, refused for a SHA-256 name, which libgit2 cannot
    /// hold. Batch 6 removes this with the last of libgit2.
    pub(crate) fn to_git2(self) -> Result<git2::Oid> {
        if self.is_sha256() {
            bail!(
                "{} is a SHA-256 object name, which the IDE's git library cannot read",
                self.short(12)
            );
        }
        Ok(git2::Oid::from_str(self.as_str())?)
    }
}

impl PartialEq for Oid {
    fn eq(&self, other: &Self) -> bool {
        self.as_str() == other.as_str()
    }
}

impl Eq for Oid {}

impl Hash for Oid {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.as_str().hash(state);
    }
}

impl PartialOrd for Oid {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for Oid {
    fn cmp(&self, other: &Self) -> Ordering {
        self.as_str().cmp(other.as_str())
    }
}

impl fmt::Display for Oid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl fmt::Debug for Oid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Oid({})", self.as_str())
    }
}

impl FromStr for Oid {
    type Err = anyhow::Error;
    fn from_str(text: &str) -> Result<Self> {
        Self::parse(text)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::{fixtures::*, Git};

    #[test]
    fn an_object_name_is_either_length_and_nothing_else() {
        for format in FORMATS {
            let repo = repository(format);
            let head = Git::at(repo.path()).text(&["rev-parse", "HEAD"]).unwrap();
            let id = Oid::parse(&head.to_ascii_uppercase()).unwrap();
            assert_eq!(id.as_str(), head);
            assert_eq!(id.to_string(), head);
            assert_eq!(id.short(7), &head[..7]);
            assert_eq!(id.is_sha256(), format == "sha256");
            assert!(!id.is_zero());
            assert!(id.zero_like().is_zero());
            assert_eq!(id.zero_like().as_str().len(), head.len());
            assert_eq!(head.parse::<Oid>().unwrap(), id);
        }
        assert!(Oid::ZERO_SHA256.is_zero());
        assert_eq!(Oid::ZERO_SHA1.as_str(), "0".repeat(40));
        assert_ne!(Oid::ZERO_SHA1, Oid::ZERO_SHA256);
        for bad in ["", "abc", &"g".repeat(40), &"a".repeat(41)] {
            assert!(Oid::parse(bad).is_err(), "{bad}");
        }
    }

    /// The bridge to libgit2 carries a SHA-1 name both ways and refuses a
    /// SHA-256 one by name.
    #[test]
    fn the_bridge_to_libgit2_carries_sha1_and_refuses_sha256() {
        let sha1 = Oid::parse(&"ab".repeat(20)).unwrap();
        let raw = sha1.to_git2().unwrap();
        assert_eq!(raw.to_string(), sha1.as_str());
        assert_eq!(Oid::from_git2(raw), sha1);
        let sha256 = Oid::parse(&"ab".repeat(32)).unwrap();
        let refused = sha256.to_git2().unwrap_err().to_string();
        assert!(refused.contains("SHA-256"), "{refused}");
    }

    #[test]
    fn names_order_as_their_digits_do() {
        let a = Oid::parse(&"a".repeat(40)).unwrap();
        let b = Oid::parse(&"b".repeat(40)).unwrap();
        let long_a = Oid::parse(&"a".repeat(64)).unwrap();
        assert!(a < b);
        assert!(a < long_a);
        assert!(long_a < b);
    }
}
