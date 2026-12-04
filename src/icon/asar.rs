use std::collections::HashMap;
use std::fs;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

use super::pixbuf::{has_valid_image_magic, MAX_ICON_FILE_BYTES};

const MAX_ASAR_HEADER_BYTES: u64 = 16 * 1024 * 1024;
const CANDIDATE_SUBDIRS: &[&str] = &["assets", "resources", "build", "dist"];
const SUBDIR_ICON_PATHS: &[&str] = &[
    "assets/icon.png",
    "assets/icon.svg",
    "resources/icon.png",
    "resources/icon.svg",
    "build/icon.png",
    "build/icon.svg",
    "dist/icon.png",
    "dist/icon.svg",
];

#[derive(Default, serde::Deserialize)]
struct AsarLeafEntry {
    #[serde(default)]
    size: Option<u64>,
    #[serde(default, deserialize_with = "de_opt_u64_or_str")]
    offset: Option<u64>,
    #[serde(default)]
    unpacked: Option<bool>,
}

fn de_opt_u64_or_str<'de, D>(deserializer: D) -> Result<Option<u64>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    #[derive(serde::Deserialize)]
    #[serde(untagged)]
    enum NumOrStr {
        Num(u64),
        Str(String),
    }
    match <Option<NumOrStr> as serde::Deserialize>::deserialize(deserializer)? {
        Some(NumOrStr::Num(n)) => Ok(Some(n)),
        Some(NumOrStr::Str(s)) => Ok(s.parse::<u64>().ok()),
        None => Ok(None),
    }
}

#[derive(Default, serde::Deserialize)]
struct AsarPackageJson {
    #[serde(default)]
    icon: Option<String>,
}

fn resolve_leaf(leaf: Option<&AsarLeafEntry>) -> Option<(u64, u64)> {
    let l = leaf?;
    if l.unpacked == Some(true) {
        return None;
    }
    Some((l.offset?, l.size?))
}

struct CandidateSubdirSeed<'a> {
    prefix: &'a str,
    out: &'a mut HashMap<String, (u64, u64)>,
}

impl<'de, 'a> serde::de::DeserializeSeed<'de> for CandidateSubdirSeed<'a> {
    type Value = ();

    fn deserialize<D>(self, deserializer: D) -> Result<(), D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        struct DirVis<'a> {
            prefix: &'a str,
            out: &'a mut HashMap<String, (u64, u64)>,
        }
        impl<'de, 'a> serde::de::Visitor<'de> for DirVis<'a> {
            type Value = ();
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("ASAR directory object")
            }
            fn visit_map<A>(self, mut map: A) -> Result<(), A::Error>
            where
                A: serde::de::MapAccess<'de>,
            {
                while let Some(key) = map.next_key::<std::borrow::Cow<'de, str>>()? {
                    if key == "files" {
                        map.next_value_seed(CandidateSubfilesSeed {
                            prefix: self.prefix,
                            out: self.out,
                        })?;
                    } else {
                        let _ = map.next_value::<serde::de::IgnoredAny>()?;
                    }
                }
                Ok(())
            }
        }
        deserializer.deserialize_map(DirVis {
            prefix: self.prefix,
            out: self.out,
        })
    }
}

struct CandidateSubfilesSeed<'a> {
    prefix: &'a str,
    out: &'a mut HashMap<String, (u64, u64)>,
}

impl<'de, 'a> serde::de::DeserializeSeed<'de> for CandidateSubfilesSeed<'a> {
    type Value = ();

    fn deserialize<D>(self, deserializer: D) -> Result<(), D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        struct SubVis<'a> {
            prefix: &'a str,
            out: &'a mut HashMap<String, (u64, u64)>,
        }
        impl<'de, 'a> serde::de::Visitor<'de> for SubVis<'a> {
            type Value = ();
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("ASAR subdir files map")
            }
            fn visit_map<A>(self, mut map: A) -> Result<(), A::Error>
            where
                A: serde::de::MapAccess<'de>,
            {
                while let Some(key) = map.next_key::<std::borrow::Cow<'de, str>>()? {
                    if key == "icon.png" || key == "icon.svg" {
                        let leaf: AsarLeafEntry = map.next_value()?;
                        if let Some(loc) = resolve_leaf(Some(&leaf)) {
                            self.out.insert(format!("{}/{key}", self.prefix), loc);
                        }
                    } else {
                        let _ = map.next_value::<serde::de::IgnoredAny>()?;
                    }
                }
                Ok(())
            }
        }
        deserializer.deserialize_map(SubVis {
            prefix: self.prefix,
            out: self.out,
        })
    }
}

struct RootFilesSeed<'a>(&'a mut HashMap<String, (u64, u64)>);

impl<'de, 'a> serde::de::DeserializeSeed<'de> for RootFilesSeed<'a> {
    type Value = ();

    fn deserialize<D>(self, deserializer: D) -> Result<(), D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        struct FilesVis<'a>(&'a mut HashMap<String, (u64, u64)>);
        impl<'de, 'a> serde::de::Visitor<'de> for FilesVis<'a> {
            type Value = ();
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("ASAR root files map")
            }
            fn visit_map<A>(self, mut map: A) -> Result<(), A::Error>
            where
                A: serde::de::MapAccess<'de>,
            {
                while let Some(key) = map.next_key::<std::borrow::Cow<'de, str>>()? {
                    if key == "icon.png" || key == "icon.svg" || key == "package.json" {
                        let leaf: AsarLeafEntry = map.next_value()?;
                        if let Some(loc) = resolve_leaf(Some(&leaf)) {
                            self.0.insert(key.into_owned(), loc);
                        }
                    } else if CANDIDATE_SUBDIRS.contains(&key.as_ref()) {
                        let dir_owned = key.into_owned();
                        map.next_value_seed(CandidateSubdirSeed {
                            prefix: &dir_owned,
                            out: self.0,
                        })?;
                    } else {
                        let _ = map.next_value::<serde::de::IgnoredAny>()?;
                    }
                }
                Ok(())
            }
        }
        deserializer.deserialize_map(FilesVis(self.0))
    }
}

struct RootDirSeed<'a>(&'a mut HashMap<String, (u64, u64)>);

impl<'de, 'a> serde::de::DeserializeSeed<'de> for RootDirSeed<'a> {
    type Value = ();

    fn deserialize<D>(self, deserializer: D) -> Result<(), D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        struct RootVis<'a>(&'a mut HashMap<String, (u64, u64)>);
        impl<'de, 'a> serde::de::Visitor<'de> for RootVis<'a> {
            type Value = ();
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("ASAR root object")
            }
            fn visit_map<A>(self, mut map: A) -> Result<(), A::Error>
            where
                A: serde::de::MapAccess<'de>,
            {
                while let Some(key) = map.next_key::<std::borrow::Cow<'de, str>>()? {
                    if key == "files" {
                        map.next_value_seed(RootFilesSeed(self.0))?;
                    } else {
                        let _ = map.next_value::<serde::de::IgnoredAny>()?;
                    }
                }
                Ok(())
            }
        }
        deserializer.deserialize_map(RootVis(self.0))
    }
}

fn collect_candidate_entries_streaming(json: &[u8]) -> Option<HashMap<String, (u64, u64)>> {
    let mut entries = HashMap::new();
    let mut de = serde_json::Deserializer::from_slice(json);
    serde::de::DeserializeSeed::deserialize(RootDirSeed(&mut entries), &mut de).ok()?;
    Some(entries)
}

/// Safely extract an application icon from an Electron `app.asar` archive without writing to disk.
///
/// Uses a single streaming serde pass (`IgnoredAny`) to collect candidate paths while
/// skipping `node_modules` and other large subtrees without building a DOM tree.
pub fn extract_icon_bytes_from_asar(asar_path: &Path) -> Option<Vec<u8>> {
    let mut file = fs::File::open(asar_path).ok()?;
    let file_len = file.metadata().ok()?.len();
    if file_len < 16 {
        return None;
    }

    let mut pre = [0u8; 16];
    file.read_exact(&mut pre).ok()?;
    let u0 = u32::from_le_bytes([pre[0], pre[1], pre[2], pre[3]]);
    let u1 = u64::from(u32::from_le_bytes([pre[4], pre[5], pre[6], pre[7]]));
    let u2 = u64::from(u32::from_le_bytes([pre[8], pre[9], pre[10], pre[11]]));
    let json_len = u64::from(u32::from_le_bytes([pre[12], pre[13], pre[14], pre[15]]));

    if u0 != 4 || json_len == 0 || json_len > MAX_ASAR_HEADER_BYTES || u1 > MAX_ASAR_HEADER_BYTES || u2 + 4 != u1 {
        return None;
    }
    let data_base = 8u64.checked_add(u1)?;
    let json_end = 16u64.checked_add(json_len)?;
    if data_base < json_end || data_base > file_len {
        return None;
    }

    let mut json_buf = vec![0u8; json_len as usize];
    file.read_exact(&mut json_buf).ok()?;
    let candidates = collect_candidate_entries_streaming(&json_buf)?;

    let read_entry = |file: &mut fs::File, offset: u64, size: u64| -> Option<Vec<u8>> {
        if size == 0 || size > MAX_ICON_FILE_BYTES {
            return None;
        }
        let abs_start = data_base.checked_add(offset)?;
        let abs_end = abs_start.checked_add(size)?;
        if abs_end > file_len {
            return None;
        }
        file.seek(SeekFrom::Start(abs_start)).ok()?;
        let mut buf = vec![0u8; size as usize];
        file.read_exact(&mut buf).ok()?;
        Some(buf)
    };

    let try_load = |file: &mut fs::File, rel_path: &str| -> Option<Vec<u8>> {
        let &(off, sz) = candidates.get(rel_path)?;
        let bytes = read_entry(file, off, sz)?;
        has_valid_image_magic(&bytes).then_some(bytes)
    };

    // Fast path: check top-level `icon.png` / `icon.svg` first
    for fast in ["icon.png", "icon.svg"] {
        if let Some(bytes) = try_load(&mut file, fast) {
            return Some(bytes);
        }
    }

    // Check if `package.json` specifies a custom `"icon"` path
    if let Some(&(pkg_off, pkg_sz)) = candidates.get("package.json") {
        if pkg_sz <= 64 * 1024 {
            if let Some(pkg_bytes) = read_entry(&mut file, pkg_off, pkg_sz) {
                if let Ok(pkg_val) = serde_json::from_slice::<AsarPackageJson>(&pkg_bytes) {
                    if let Some(ic) = pkg_val.icon {
                        let custom = ic.trim_start_matches("./");
                        if let Some((off, sz)) = candidates
                            .get(custom)
                            .copied()
                            .or_else(|| find_asar_entry_streaming(&json_buf, custom))
                        {
                            if let Some(bytes) = read_entry(&mut file, off, sz) {
                                if has_valid_image_magic(&bytes) {
                                    return Some(bytes);
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    for candidate in SUBDIR_ICON_PATHS {
        if let Some(bytes) = try_load(&mut file, candidate) {
            return Some(bytes);
        }
    }

    None
}

struct AsarEntrySeed<'a>(&'a [&'a str]);

impl<'de, 'a> serde::de::DeserializeSeed<'de> for AsarEntrySeed<'a> {
    type Value = Option<(u64, u64)>;

    fn deserialize<D>(self, deserializer: D) -> Result<Self::Value, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        if self.0.is_empty() {
            let leaf: AsarLeafEntry = serde::Deserialize::deserialize(deserializer)?;
            return Ok(resolve_leaf(Some(&leaf)));
        }
        struct DirVisitor<'a>(&'a [&'a str]);
        impl<'de, 'a> serde::de::Visitor<'de> for DirVisitor<'a> {
            type Value = Option<(u64, u64)>;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("ASAR directory object")
            }
            fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
            where
                A: serde::de::MapAccess<'de>,
            {
                let mut found = None;
                while let Some(key) = map.next_key::<std::borrow::Cow<'de, str>>()? {
                    if key == "files" && found.is_none() {
                        found = map.next_value_seed(AsarFilesSeed(self.0))?;
                    } else {
                        let _ = map.next_value::<serde::de::IgnoredAny>()?;
                    }
                }
                Ok(found)
            }
        }
        deserializer.deserialize_map(DirVisitor(self.0))
    }
}

struct AsarFilesSeed<'a>(&'a [&'a str]);

impl<'de, 'a> serde::de::DeserializeSeed<'de> for AsarFilesSeed<'a> {
    type Value = Option<(u64, u64)>;

    fn deserialize<D>(self, deserializer: D) -> Result<Self::Value, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        struct FilesVisitor<'a>(&'a [&'a str]);
        impl<'de, 'a> serde::de::Visitor<'de> for FilesVisitor<'a> {
            type Value = Option<(u64, u64)>;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("ASAR files map")
            }
            fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
            where
                A: serde::de::MapAccess<'de>,
            {
                let mut found = None;
                let (head, tail) = (self.0[0], &self.0[1..]);
                while let Some(key) = map.next_key::<std::borrow::Cow<'de, str>>()? {
                    if key == head && found.is_none() {
                        found = map.next_value_seed(AsarEntrySeed(tail))?;
                    } else {
                        let _ = map.next_value::<serde::de::IgnoredAny>()?;
                    }
                }
                Ok(found)
            }
        }
        deserializer.deserialize_map(FilesVisitor(self.0))
    }
}

/// Find `(offset, size)` for a custom relative path inside an ASAR JSON header
/// without building a DOM tree (skips `node_modules` via `IgnoredAny`).
fn find_asar_entry_streaming(json: &[u8], rel_path: &str) -> Option<(u64, u64)> {
    let parts: Vec<&str> = rel_path.split('/').filter(|p| !p.is_empty()).collect();
    if parts.is_empty() || parts.iter().any(|&p| p == ".." || p == ".") {
        return None;
    }
    let mut de = serde_json::Deserializer::from_slice(json);
    serde::de::DeserializeSeed::deserialize(AsarEntrySeed(&parts), &mut de)
        .ok()
        .flatten()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::icon::pixbuf::decode_png_bytes_to_pixbuf;
    use crate::icon::tests_common::{build_fake_asar, write_test_png, TestTempDir};

    #[test]
    fn test_extract_icon_from_asar_valid_png() {
        let temp_dir = TestTempDir::new("asar_valid");
        let png_path = temp_dir.join("sample.png");
        write_test_png(&png_path, 32, 32);
        let png_bytes = std::fs::read(&png_path).unwrap();

        let header = format!(
            r#"{{"files":{{"icon.png":{{"size":{},"offset":"0"}}}}}}"#,
            png_bytes.len()
        );
        let asar_bytes = build_fake_asar(&header, &png_bytes);
        let asar_path = temp_dir.join("app.asar");
        std::fs::write(&asar_path, &asar_bytes).unwrap();

        let extracted = extract_icon_bytes_from_asar(&asar_path);
        assert_eq!(extracted.as_deref(), Some(png_bytes.as_slice()));
    }

    #[test]
    fn test_extract_icon_from_asar_rejects_oversize_and_out_of_bounds() {
        let temp_dir = TestTempDir::new("asar_bounds");

        // 1. Offset + size exceeds file length
        let bad_offset_header = r#"{"files":{"icon.png":{"size":100,"offset":"999999"}}}"#;
        let asar_oob = build_fake_asar(bad_offset_header, b"\x89PNG\r\n\x1a\n1234");
        let oob_path = temp_dir.join("oob.asar");
        std::fs::write(&oob_path, &asar_oob).unwrap();
        assert!(extract_icon_bytes_from_asar(&oob_path).is_none());

        // 2. Non-image payload (e.g. arbitrary text/script pretending to be icon.png)
        let bad_magic_header = r#"{"files":{"icon.png":{"size":16,"offset":"0"}}}"#;
        let asar_bad_magic = build_fake_asar(bad_magic_header, b"#!/bin/sh\necho x");
        let magic_path = temp_dir.join("magic.asar");
        std::fs::write(&magic_path, &asar_bad_magic).unwrap();
        assert!(extract_icon_bytes_from_asar(&magic_path).is_none());

        // 3. Oversize header claim (> 16MB)
        let mut huge_header = Vec::new();
        huge_header.extend_from_slice(&4u32.to_le_bytes());
        huge_header.extend_from_slice(&(32 * 1024 * 1024u32).to_le_bytes());
        huge_header.extend_from_slice(&(32 * 1024 * 1024u32).to_le_bytes());
        huge_header.extend_from_slice(&(32 * 1024 * 1024u32).to_le_bytes());
        let huge_path = temp_dir.join("huge.asar");
        std::fs::write(&huge_path, &huge_header).unwrap();
        assert!(extract_icon_bytes_from_asar(&huge_path).is_none());
    }

    #[test]
    fn test_asar_selective_parser_ignores_huge_node_modules() {
        let temp_dir = TestTempDir::new("asar_fast");
        let png_path = temp_dir.join("fast.png");
        write_test_png(&png_path, 16, 16);
        let png_bytes = std::fs::read(&png_path).unwrap();

        let mut nm_entries = String::new();
        for i in 0..2000 {
            if i > 0 {
                nm_entries.push(',');
            }
            nm_entries.push_str(&format!(
                r#""pkg_{i}":{{"files":{{"index.js":{{"size":123,"offset":"0"}}}}}}"#
            ));
        }
        let header = format!(
            r#"{{"files":{{"node_modules":{{"files":{{{nm_entries}}}}},"icon.png":{{"size":{},"offset":"0"}}}}}}"#,
            png_bytes.len()
        );
        let asar_bytes = build_fake_asar(&header, &png_bytes);
        let asar_path = temp_dir.join("app.asar");
        std::fs::write(&asar_path, &asar_bytes).unwrap();

        let extracted = extract_icon_bytes_from_asar(&asar_path);
        assert_eq!(extracted.as_deref(), Some(png_bytes.as_slice()));
    }

    #[test]
    fn test_extract_icon_from_realistic_fixture_asar() {
        // Committed fixture `src/icon/testdata/sample_app.asar` is a synthetic,
        // personal-information-free Electron-style archive: pickle header, nested
        // directories, node_modules noise, and PNG payloads. See its generator note
        // in `src/icon/testdata/README.md`.
        let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/icon/testdata/sample_app.asar");
        let bytes = extract_icon_bytes_from_asar(&fixture)
            .expect("Fixture sample_app.asar must yield top-level icon.png bytes");
        assert!(bytes.starts_with(b"\x89PNG\r\n\x1a\n"));
        let pb = decode_png_bytes_to_pixbuf(&bytes, 24).expect("Must decode fixture PNG via cairo fast path");
        assert_eq!(pb.width(), 24);
        assert_eq!(pb.height(), 24);
    }

    #[test]
    fn test_find_asar_entry_streaming_skips_node_modules() {
        let json = br#"{"files":{"node_modules":{"files":{"dep":{"files":{"icon.png":{"size":10,"offset":"1"}}}}},"deep":{"files":{"nested":{"files":{"logo.png":{"size":42,"offset":"128"},"unpacked.png":{"size":12,"offset":"200","unpacked":true}}}}}}}"#;
        assert_eq!(find_asar_entry_streaming(json, "deep/nested/logo.png"), Some((128, 42)));
        assert_eq!(
            find_asar_entry_streaming(json, "deep/nested/unpacked.png"),
            None,
            "unpacked entries must be rejected"
        );
        assert_eq!(find_asar_entry_streaming(json, "deep/../logo.png"), None);
    }

    #[test]
    fn test_extract_icon_from_asar_rejects_overlapping_pickle_header() {
        let temp_dir = TestTempDir::new("asar_overlap");
        let png_path = temp_dir.join("sample.png");
        write_test_png(&png_path, 16, 16);
        let png_bytes = std::fs::read(&png_path).unwrap();

        let header = format!(
            r#"{{"files":{{"icon.png":{{"size":{},"offset":"0"}}}}}}"#,
            png_bytes.len()
        );
        let str_len = header.len() as u32;
        let padded = (str_len + 3) & !3;
        // Malformed header where u1 claims data starts BEFORE header ends (u1 = 8 -> data_base = 16 < 16 + str_len)
        let mut bad_asar = Vec::new();
        bad_asar.extend_from_slice(&4u32.to_le_bytes());
        bad_asar.extend_from_slice(&8u32.to_le_bytes());
        bad_asar.extend_from_slice(&(4 + padded).to_le_bytes());
        bad_asar.extend_from_slice(&str_len.to_le_bytes());
        bad_asar.extend_from_slice(header.as_bytes());
        bad_asar.resize(16 + padded as usize, 0);
        bad_asar.extend_from_slice(&png_bytes);

        let asar_path = temp_dir.join("overlap.asar");
        std::fs::write(&asar_path, &bad_asar).unwrap();
        assert!(extract_icon_bytes_from_asar(&asar_path).is_none());
    }
}
