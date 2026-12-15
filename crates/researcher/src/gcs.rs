//! arXiv's PDFs in the public Google Cloud Storage bucket `arxiv-dataset`.
//!
//! The bucket holds one object per paper version. New-style ids are under
//! `arxiv/arxiv/pdf/<YYMM>/<id>v<N>.pdf` (`2611.00001v1.pdf`, `0704.0001v1.pdf`).
//! Old-style ids are under their archive, without the archive in the file
//! name: `cs/0701001` version 1 is `arxiv/cs/pdf/0701/0701001v1.pdf`. A new
//! version is added to the month folder of the paper's id, so a month folder
//! changes for as long as its papers are revised. The bucket is updated in
//! batches one to two weeks apart (tests/fixtures/gcs/README.md). A second
//! tree, `arxiv/pdf/`, holds the same files up to 2508 and is not used.

use anyhow::{Context, Result, bail};
use base64::Engine;
use serde::Deserialize;

/// The JSON API endpoint that lists the bucket's objects.
pub const DEFAULT_LIST_URL: &str = "https://storage.googleapis.com/storage/v1/b/arxiv-dataset/o";

/// Prefix of an object's public download URL; the object name follows.
pub const DEFAULT_DOWNLOAD_URL: &str = "https://storage.googleapis.com/arxiv-dataset/";

/// The fields a listing asks for. Fewer fields make each listed object about
/// 150 bytes instead of about 1 KB.
pub const LIST_FIELDS: &str = "items(name,size,md5Hash,generation),nextPageToken";

/// Objects per listing page; the API's maximum.
pub const LIST_PAGE_SIZE: u32 = 1000;

/// One object from a listing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Object {
    pub name: String,
    pub size: u64,
    /// MD5 of the content. The API omits it for composite objects; none has
    /// been seen in this bucket.
    pub md5: Option<[u8; 16]>,
    pub generation: i64,
}

#[derive(Debug, Default)]
pub struct ListPage {
    pub objects: Vec<Object>,
    /// Absent on the last page.
    pub next_page_token: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawPage {
    // An empty listing is `{}`, with no `items` key.
    #[serde(default)]
    items: Vec<RawObject>,
    next_page_token: Option<String>,
    // An error response (`{"error": {"code": 400, "message": ...}}`) has
    // no `items` either; it must not read as an empty listing.
    error: Option<serde_json::Value>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawObject {
    name: String,
    // The API sends both numbers as strings.
    size: String,
    md5_hash: Option<String>,
    generation: String,
}

/// Parse one page of an objects listing (the JSON API's `storage#objects`).
pub fn parse_list(body: &str) -> Result<ListPage> {
    let raw: RawPage = serde_json::from_str(body).context("parsing a GCS listing")?;
    if let Some(e) = raw.error {
        bail!("GCS error response: {e}");
    }
    let objects = raw
        .items
        .into_iter()
        .map(|o| {
            let md5 = o.md5_hash.as_deref().map(decode_md5).transpose()?;
            Ok(Object {
                size: o
                    .size
                    .parse()
                    .with_context(|| format!("size {:?} of {}", o.size, o.name))?,
                generation: o
                    .generation
                    .parse()
                    .with_context(|| format!("generation {:?} of {}", o.generation, o.name))?,
                md5,
                name: o.name,
            })
        })
        .collect::<Result<_>>()?;
    Ok(ListPage {
        objects,
        next_page_token: raw.next_page_token.filter(|t| !t.is_empty()),
    })
}

/// Decode a base64 MD5 as the API and the `x-goog-hash` header give it.
pub fn decode_md5(b64: &str) -> Result<[u8; 16]> {
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(b64)
        .with_context(|| format!("md5Hash {b64:?} is not base64"))?;
    bytes
        .try_into()
        .map_err(|b: Vec<u8>| anyhow::anyhow!("md5Hash {b64:?} is {} bytes, not 16", b.len()))
}

/// Split an arXiv id into the bucket folder holding its versions and the
/// file-name stem: `2611.00001` gives (`arxiv/arxiv/pdf/2611/`, `2611.00001`),
/// `cs/0701001` gives (`arxiv/cs/pdf/0701/`, `0701001`).
fn folder_and_stem(paper_id: &str) -> Option<(String, &str)> {
    match paper_id.split_once('/') {
        Some((archive, number)) => {
            let ok_archive =
                !archive.is_empty() && archive.bytes().all(|b| b.is_ascii_lowercase() || b == b'-');
            let ok_number = number.len() == 7 && number.bytes().all(|b| b.is_ascii_digit());
            (ok_archive && ok_number)
                .then(|| (format!("arxiv/{archive}/pdf/{}/", &number[..4]), number))
        }
        None => {
            let (yymm, seq) = paper_id.split_once('.')?;
            let ok = yymm.len() == 4
                && yymm.bytes().all(|b| b.is_ascii_digit())
                && (seq.len() == 4 || seq.len() == 5)
                && seq.bytes().all(|b| b.is_ascii_digit());
            ok.then(|| (format!("arxiv/arxiv/pdf/{yymm}/"), paper_id))
        }
    }
}

/// The bucket folder that holds every version of `paper_id`, or `None` if
/// the id is not an arXiv id.
pub fn month_prefix(paper_id: &str) -> Option<String> {
    folder_and_stem(paper_id).map(|(folder, _)| folder)
}

/// The object name of `paper_id` version `version`.
pub fn object_name(paper_id: &str, version: u32) -> Option<String> {
    let (folder, stem) = folder_and_stem(paper_id)?;
    Some(format!("{folder}{stem}v{version}.pdf"))
}

/// The arXiv id and version an object name stands for, or `None` for any
/// object that is not a paper PDF in the layout described above.
pub fn parse_object_name(name: &str) -> Option<(String, u32)> {
    let rest = name.strip_prefix("arxiv/")?;
    let (archive, rest) = rest.split_once("/pdf/")?;
    let (month, file) = rest.split_once('/')?;
    let (stem, version) = file.strip_suffix(".pdf")?.rsplit_once('v')?;
    if version.is_empty()
        || version.starts_with('0')
        || !version.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    let version: u32 = version.parse().ok()?;
    let paper_id = if archive == "arxiv" {
        stem.to_string()
    } else {
        format!("{archive}/{stem}")
    };
    // Accept only names that round-trip, which checks the month folder too.
    let (folder, _) = folder_and_stem(&paper_id)?;
    (folder == format!("arxiv/{archive}/pdf/{month}/")).then_some((paper_id, version))
}

/// Parse a stored version string such as `v3`.
pub fn parse_version(v: &str) -> Result<u32> {
    match v.strip_prefix('v').and_then(|n| n.parse().ok()) {
        Some(n) if n > 0 => Ok(n),
        _ => bail!("version {v:?} is not v<N>"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_round_trip() {
        for (id, v, name) in [
            ("2611.00001", 1, "arxiv/arxiv/pdf/2611/2611.00001v1.pdf"),
            ("0704.0001", 2, "arxiv/arxiv/pdf/0704/0704.0001v2.pdf"),
            ("cs/0701001", 1, "arxiv/cs/pdf/0701/0701001v1.pdf"),
            ("math/0002216", 4, "arxiv/math/pdf/0002/0002216v4.pdf"),
            ("cmp-lg/9404001", 12, "arxiv/cmp-lg/pdf/9404/9404001v12.pdf"),
        ] {
            assert_eq!(object_name(id, v).as_deref(), Some(name));
            assert_eq!(parse_object_name(name), Some((id.to_string(), v)));
        }
        assert_eq!(
            month_prefix("cs/0701001").as_deref(),
            Some("arxiv/cs/pdf/0701/")
        );
    }

    #[test]
    fn rejects_other_names() {
        for name in [
            "arxiv/arxiv/pdf/2611/2611.00001.pdf",    // no version
            "arxiv/arxiv/pdf/2611/2611.00001v0.pdf",  // version 0
            "arxiv/arxiv/pdf/2611/2611.00001v01.pdf", // leading zero
            "arxiv/arxiv/pdf/2610/2611.00001v1.pdf",  // wrong month folder
            "arxiv/arxiv/ps/2611/2611.00001v1.pdf",   // not the pdf tree
            "arxiv/pdf/2311/2311.18677v1.pdf",        // the duplicate tree
            "arxiv/cs/pdf/0701/0701001v1.ps",
            "arxiv/cs/pdf/0702/0701001v1.pdf",
            "arxiv/CS/pdf/0701/0701001v1.pdf",
        ] {
            assert_eq!(parse_object_name(name), None, "{name}");
        }
        for id in [
            "2611.001",
            "26110.0001",
            "cs/070100",
            "cs.DC/0701001",
            "",
            "x",
        ] {
            assert_eq!(month_prefix(id), None, "{id}");
        }
    }

    #[test]
    fn versions() {
        assert_eq!(parse_version("v12").unwrap(), 12);
        for bad in ["12", "v", "v0", "vx", ""] {
            assert!(parse_version(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn md5_decoding() {
        assert_eq!(
            decode_md5("eKhfsgT0YLSJWZlskc0Adg==").unwrap()[..2],
            [0x78, 0xa8]
        );
        assert!(decode_md5("AAAA").is_err());
        assert!(decode_md5("!!").is_err());
    }
}
