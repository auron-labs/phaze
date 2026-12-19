//! Choose among version-like image tags without ever changing a tag's variant.

use phaze_core::Mode;
use semver::Version;

/// Leading components of this many digits are dates (`20240329`), not versions.
const DATE_DIGITS: usize = 6;

/// `v?` + 1 to 3 numeric components + optional `-variant` suffix.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tag {
    pub raw: String,
    v_prefix: bool,
    parts: Vec<u64>,
    suffix: String,
    date: bool,
}

impl Tag {
    pub fn parse(raw: &str) -> Option<Self> {
        let (v_prefix, rest) = raw
            .strip_prefix('v')
            .map_or((false, raw), |rest| (true, rest));
        let end = rest
            .find(|c: char| !(c.is_ascii_digit() || c == '.'))
            .unwrap_or(rest.len());
        let (numbers, suffix) = rest.split_at(end);
        if !(suffix.is_empty() || suffix.starts_with(['-', '_', '+'])) {
            return None;
        }
        let parts = numbers
            .split('.')
            .map(str::parse)
            .collect::<Result<Vec<u64>, _>>()
            .ok()?;
        if parts.len() > 3 {
            return None;
        }
        Some(Self {
            raw: raw.to_owned(),
            v_prefix,
            date: numbers
                .split('.')
                .next()
                .is_some_and(|lead| lead.len() >= DATE_DIGITS),
            parts,
            suffix: suffix.to_owned(),
        })
    }

    fn padded(&self) -> [u64; 3] {
        let mut padded = [0; 3];
        padded[..self.parts.len()].copy_from_slice(&self.parts);
        padded
    }

    /// Order by value, then precision.
    fn rank(&self) -> ([u64; 3], usize) {
        (self.padded(), self.parts.len())
    }

    pub fn version(&self) -> Version {
        let [major, minor, patch] = self.padded();
        Version::new(major, minor, patch)
    }
}

/// The highest tag permitted by `mode` that is a variant-identical, non-lower match.
/// Unpinned selection keeps the current precision; pinning may only add precision.
/// Returns the current tag when nothing better exists.
pub fn select(current: &Tag, tags: &[String], mode: Mode, pin: bool) -> Tag {
    let base = current.padded();
    tags.iter()
        .filter_map(|tag| Tag::parse(tag))
        .filter(|tag| {
            let padded = tag.padded();
            tag.v_prefix == current.v_prefix
                && tag.suffix == current.suffix
                && (current.date || !tag.date)
                && if pin {
                    tag.parts.len() >= current.parts.len()
                } else {
                    tag.parts.len() == current.parts.len()
                }
                && padded >= base
                && match mode {
                    Mode::Default | Mode::Minor => padded[0] == base[0],
                    // A floating `16` already tracks every minor, so only declared parts bind.
                    Mode::Patch => {
                        let declared = current.parts.len().min(2);
                        padded[..declared] == base[..declared]
                    }
                    Mode::Major | Mode::Latest | Mode::Newest => true,
                }
        })
        .max_by_key(Tag::rank)
        .filter(|best| best.rank() > current.rank())
        .unwrap_or_else(|| current.clone())
}
