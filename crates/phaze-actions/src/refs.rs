//! Git ref advertisements and version tag selection.

use std::collections::BTreeMap;
use std::io;
use std::sync::LazyLock;

use phaze_core::Mode;
use regex::Regex;
use semver::Version;

/// Tag and branch commit SHAs advertised by a repository. Annotated tags map to their commit.
#[derive(Debug, Default)]
pub(crate) struct Refs {
    pub tags: BTreeMap<String, String>,
    pub heads: BTreeMap<String, String>,
}

/// Parse a protocol v0 `git-upload-pack` advertisement.
pub(crate) fn parse_refs(mut data: &[u8]) -> Result<Refs, io::Error> {
    let malformed = || io::Error::other("malformed pkt-line");
    let mut refs = Refs::default();
    while !data.is_empty() {
        let length = data
            .get(..4)
            .and_then(|hex| str::from_utf8(hex).ok())
            .and_then(|hex| usize::from_str_radix(hex, 16).ok())
            .ok_or_else(malformed)?;
        if length == 0 {
            data = &data[4..];
            continue;
        }
        let packet = data.get(4..length).ok_or_else(malformed)?;
        data = &data[length..];
        let line = String::from_utf8_lossy(packet);
        // The first ref line carries capabilities after a NUL.
        let line = line.split('\0').next().unwrap_or_default().trim_end();
        let Some((sha, name)) = line.split_once(' ') else {
            continue;
        };
        if let Some(tag) = name.strip_prefix("refs/tags/") {
            match tag.strip_suffix("^{}") {
                Some(peeled) => {
                    refs.tags.insert(peeled.to_owned(), sha.to_owned());
                }
                None => {
                    refs.tags
                        .entry(tag.to_owned())
                        .or_insert_with(|| sha.to_owned());
                }
            }
        } else if let Some(head) = name.strip_prefix("refs/heads/") {
            refs.heads.insert(head.to_owned(), sha.to_owned());
        }
    }
    Ok(refs)
}

/// A version tag such as `v4`, `4.1` or `v4.1.0-beta.1`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Tag {
    pub name: String,
    v_prefix: bool,
    precision: usize,
    pub version: Version,
}

#[expect(clippy::expect_used, reason = "the pattern is a constant")]
static TAG: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(v?)(\d+(?:\.\d+){0,2})(-[0-9A-Za-z.-]+)?$").expect("static tag pattern")
});

pub(crate) fn parse_tag(name: &str) -> Option<Tag> {
    let captures = TAG.captures(name)?;
    let precision = captures[2].split('.').count();
    let prerelease = captures.get(3).map_or("", |m| m.as_str());
    let version = Version::parse(&format!(
        "{}{}{prerelease}",
        &captures[2],
        ".0".repeat(3 - precision)
    ))
    .ok()?;
    Some(Tag {
        name: name.to_owned(),
        v_prefix: !captures[1].is_empty(),
        precision,
        version,
    })
}

/// Pick the newest tag `current` may move to, with its commit SHA. SHA output may keep the
/// current version and gain precision; plain tags keep their precision and must be newer.
pub(crate) fn select_tag<'a>(
    current: &Tag,
    refs: &'a Refs,
    mode: Mode,
    sha_output: bool,
) -> Option<(Tag, &'a str)> {
    let (cur, current_pre) = (&current.version, !current.version.pre.is_empty());
    refs.tags
        .iter()
        .filter_map(|(name, sha)| Some((parse_tag(name)?, sha.as_str())))
        .filter(|(tag, _)| {
            let v = &tag.version;
            tag.v_prefix == current.v_prefix
                && (v.pre.is_empty() || mode == Mode::Newest || current_pre)
                && if sha_output {
                    tag.precision >= current.precision && v >= cur
                } else {
                    tag.precision == current.precision && v > cur
                }
                && match mode {
                    Mode::Default | Mode::Minor => v.major == cur.major,
                    // A floating `v4` already tracks every minor, so only declared parts bind.
                    Mode::Patch => {
                        v.major == cur.major && (current.precision == 1 || v.minor == cur.minor)
                    }
                    Mode::Major | Mode::Latest | Mode::Newest => true,
                }
        })
        .max_by(|(a, _), (b, _)| {
            a.version
                .cmp(&b.version)
                .then(a.precision.cmp(&b.precision))
        })
}
