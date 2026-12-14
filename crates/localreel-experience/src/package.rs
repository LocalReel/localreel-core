//! Packages: a zip whose root holds `manifest.json` and the entry document.
//!
//! Validation happens in three layers, and each refuses rather than repairs:
//! the archive (names, sizes, entry count), the manifest (identity, ranges,
//! dependencies, per-resource digests), and the document (nodes, actions,
//! tokens). `load` reads the declared resources, checks every digest against
//! the bytes actually in the archive, and only then parses the document.

use std::fs::File;
use std::io::Read;
use std::path::Path;

use sha2::{Digest, Sha256};
use zip::ZipArchive;

use crate::document::Document;
use crate::error::{Code, ExperienceError, Result};
use crate::manifest::{
    Manifest, MANIFEST_FILE, MAX_EXTRACTED_BYTES, MAX_MANIFEST_BYTES, MAX_PACKAGE_BYTES,
    MAX_PACKAGE_ENTRIES,
};

/// A verified package: the manifest and the document it names.
#[derive(Debug, Clone)]
pub struct Package {
    pub manifest: Manifest,
    pub document: Document,
    /// SHA-256 of the package file. Recorded by the server at publish time.
    pub digest: String,
}

fn open(path: &Path) -> Result<ZipArchive<File>> {
    let size = std::fs::metadata(path)
        .map_err(|error| ExperienceError::new(Code::ArchiveInvalid, error.to_string()))?
        .len();
    if size > MAX_PACKAGE_BYTES {
        return Err(ExperienceError::new(
            Code::PackageTooLarge,
            format!("package is {size} bytes, limit is {MAX_PACKAGE_BYTES}"),
        ));
    }
    if size == 0 {
        return Err(ExperienceError::new(
            Code::ArchiveInvalid,
            "package is empty",
        ));
    }
    ZipArchive::new(File::open(path).map_err(|error| {
        ExperienceError::new(
            Code::ArchiveInvalid,
            format!("cannot open package: {error}"),
        )
    })?)
    .map_err(|error| ExperienceError::new(Code::ArchiveInvalid, error.to_string()))
}

/// Entry names must be plain relative paths; the archive may not carry a
/// directory traversal, a drive prefix, a backslash or a symlink.
fn check_names(archive: &mut ZipArchive<File>) -> Result<()> {
    if archive.len() > MAX_PACKAGE_ENTRIES {
        return Err(ExperienceError::new(
            Code::TooManyEntries,
            format!("package has {} entries", archive.len()),
        ));
    }
    let mut total: u64 = 0;
    for index in 0..archive.len() {
        let entry = archive
            .by_index(index)
            .map_err(|error| ExperienceError::new(Code::ArchiveInvalid, error.to_string()))?;
        if entry.is_dir() {
            continue;
        }
        let name = entry.name().to_string();
        if !crate::manifest::valid_relative_path(&name) {
            return Err(ExperienceError::new(
                Code::UnsafeEntry,
                format!("unsafe entry {name:?}"),
            ));
        }
        // A zip can claim a Unix mode with the symlink bit; a package has no
        // reason to hold one, and following it would escape the package.
        if entry
            .unix_mode()
            .is_some_and(|mode| mode & 0o170000 == 0o120000)
        {
            return Err(ExperienceError::new(
                Code::UnsafeEntry,
                format!("entry {name:?} is a symlink"),
            ));
        }
        total = total.saturating_add(entry.size());
        if total > MAX_EXTRACTED_BYTES {
            return Err(ExperienceError::new(
                Code::ExtractedTooLarge,
                format!("package expands beyond {MAX_EXTRACTED_BYTES} bytes"),
            ));
        }
    }
    Ok(())
}

fn read_entry(archive: &mut ZipArchive<File>, name: &str) -> Result<Vec<u8>> {
    let mut entry = archive.by_name(name).map_err(|_| {
        ExperienceError::new(
            Code::EntryMissing,
            format!("{name} is missing from the package"),
        )
    })?;
    let mut bytes = Vec::with_capacity(entry.size() as usize);
    entry
        .read_to_end(&mut bytes)
        .map_err(|error| ExperienceError::new(Code::ArchiveInvalid, format!("{name}: {error}")))?;
    Ok(bytes)
}

fn hex(bytes: &[u8]) -> String {
    let mut output = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        use std::fmt::Write as _;
        let _ = write!(output, "{byte:02x}");
    }
    output
}

/// SHA-256 of the package file, the digest the catalog publishes.
pub fn digest(path: &Path) -> Result<String> {
    let mut file = File::open(path).map_err(|error| {
        ExperienceError::new(
            Code::ArchiveInvalid,
            format!("cannot open package: {error}"),
        )
    })?;
    let mut hasher = Sha256::new();
    let mut buffer = [0u8; 64 * 1024];
    loop {
        let read = file.read(&mut buffer).map_err(|error| {
            ExperienceError::new(
                Code::ArchiveInvalid,
                format!("cannot read package: {error}"),
            )
        })?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(hex(&hasher.finalize()))
}

/// Read and validate the manifest without touching the rest of the archive.
pub fn inspect(path: &Path) -> Result<Manifest> {
    let mut archive = open(path)?;
    check_names(&mut archive)?;
    let bytes = read_entry(&mut archive, MANIFEST_FILE)?;
    if bytes.len() > MAX_MANIFEST_BYTES {
        return Err(ExperienceError::new(
            Code::ManifestTooLarge,
            "manifest is too large",
        ));
    }
    let manifest = Manifest::parse(&bytes)?;
    for expected in manifest.declared_paths() {
        if archive.by_name(expected).is_err() {
            return Err(ExperienceError::new(
                Code::ResourceMissing,
                format!("declared path {expected:?} is not in the package"),
            ));
        }
    }
    Ok(manifest)
}

/// Fully verify a package: archive, manifest, resource digests, document.
pub fn load(path: &Path) -> Result<Package> {
    let mut archive = open(path)?;
    check_names(&mut archive)?;
    let manifest = Manifest::parse(&read_entry(&mut archive, MANIFEST_FILE)?)?;

    for resource in &manifest.resources {
        let bytes = read_entry(&mut archive, &resource.path)?;
        if bytes.len() as u64 != resource.bytes {
            return Err(ExperienceError::new(
                Code::BytesMismatch,
                format!(
                    "{} is {} bytes, the manifest says {}",
                    resource.path,
                    bytes.len(),
                    resource.bytes
                ),
            ));
        }
        let actual = hex(&Sha256::digest(&bytes));
        if actual != resource.sha256 {
            return Err(ExperienceError::new(
                Code::ResourceDigestMismatch,
                format!("{} does not match its digest", resource.path),
            ));
        }
    }

    // Even a bundle carries its entry document: one uniform read path, and the
    // bundle's own pages (if it has any) still have to validate.
    let bytes = read_entry(&mut archive, &manifest.entry)?;
    let document = Document::parse(&bytes)?;
    if document.id != manifest.id {
        return Err(ExperienceError::new(
            Code::DocumentJson,
            format!(
                "document id {:?} does not match manifest id {:?}",
                document.id, manifest.id
            ),
        ));
    }

    Ok(Package {
        digest: digest(path)?,
        manifest,
        document,
    })
}

/// Read the raw bytes of one declared resource, after the manifest has been
/// verified by `load`. Used to serve an icon or an asset.
pub fn read_resource(path: &Path, resource: &str) -> Result<Vec<u8>> {
    if !crate::manifest::valid_relative_path(resource) {
        return Err(ExperienceError::new(
            Code::ResourceUnsafe,
            format!("{resource:?} is not a safe path"),
        ));
    }
    let mut archive = open(path)?;
    read_entry(&mut archive, resource)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::path::PathBuf;
    use zip::write::SimpleFileOptions;

    const DOCUMENT: &str = r#"{
        "schema": "localreel.experience/v1",
        "id": "lr.test.demo",
        "api": 1,
        "pages": { "home": { "node": { "type": "stack", "children": [
            { "type": "text", "text": { "en": "Hi" } }
        ] } } },
        "tabs": [{ "key": "home", "label": { "en": "Home" }, "icon": "clapperboard", "page": "home" }]
    }"#;

    fn build(dir: &Path, name: &str, files: &[(&str, &[u8])]) -> PathBuf {
        let path = dir.join(name);
        let mut writer = zip::ZipWriter::new(File::create(&path).unwrap());
        for (entry, bytes) in files {
            writer
                .start_file(*entry, SimpleFileOptions::default())
                .unwrap();
            writer.write_all(bytes).unwrap();
        }
        writer.finish().unwrap();
        path
    }

    fn manifest_for(entry: &str, resources: &[(&str, &[u8])]) -> String {
        let resources: Vec<serde_json::Value> = resources
            .iter()
            .map(|(path, bytes)| {
                serde_json::json!({
                    "path": path,
                    "bytes": bytes.len(),
                    "sha256": hex(&Sha256::digest(bytes)),
                })
            })
            .collect();
        serde_json::json!({
            "schema": "localreel.experience/v1",
            "id": "lr.test.demo",
            "version": "1.0.0",
            "kind": "experience",
            "platforms": ["android"],
            "host": { "min": "1.0.0", "max": "2.0.0" },
            "name": { "en": "Demo", "zh": "示例" },
            "entry": entry,
            "resources": resources
        })
        .to_string()
    }

    fn valid(dir: &Path, name: &str) -> PathBuf {
        let resources = [("experience.json", DOCUMENT.as_bytes())];
        build(
            dir,
            name,
            &[
                (
                    "manifest.json",
                    manifest_for("experience.json", &resources).as_bytes(),
                ),
                ("experience.json", DOCUMENT.as_bytes()),
            ],
        )
    }

    #[test]
    fn loads_a_valid_package_and_its_digest() {
        let dir = tempfile::tempdir().unwrap();
        let path = valid(dir.path(), "demo.lrexp");
        let package = load(&path).unwrap();
        assert_eq!(package.manifest.id, "lr.test.demo");
        assert_eq!(package.document.pages.len(), 1);
        assert_eq!(package.digest.len(), 64);
        assert_eq!(package.digest, digest(&path).unwrap());
    }

    #[test]
    fn refuses_a_resource_whose_bytes_changed() {
        let dir = tempfile::tempdir().unwrap();
        let declared = [("experience.json", DOCUMENT.as_bytes())];
        let path = build(
            dir.path(),
            "tampered.lrexp",
            &[
                (
                    "manifest.json",
                    manifest_for("experience.json", &declared).as_bytes(),
                ),
                (
                    "experience.json",
                    b"{\"schema\":\"localreel.experience/v1\"}",
                ),
            ],
        );
        assert_eq!(load(&path).unwrap_err().code(), Code::BytesMismatch);
    }

    #[test]
    fn refuses_a_declared_path_that_is_not_in_the_archive() {
        let dir = tempfile::tempdir().unwrap();
        let declared = [("experience.json", DOCUMENT.as_bytes())];
        let path = build(
            dir.path(),
            "missing.lrexp",
            &[(
                "manifest.json",
                manifest_for("experience.json", &declared).as_bytes(),
            )],
        );
        assert_eq!(load(&path).unwrap_err().code(), Code::EntryMissing);
        assert_eq!(inspect(&path).unwrap_err().code(), Code::ResourceMissing);
    }

    #[test]
    fn refuses_an_entry_that_climbs_out_of_the_package() {
        let dir = tempfile::tempdir().unwrap();
        let path = build(
            dir.path(),
            "escape.lrexp",
            &[
                (
                    "manifest.json",
                    manifest_for("experience.json", &[]).as_bytes(),
                ),
                ("../evil.json", b"{}"),
                ("experience.json", DOCUMENT.as_bytes()),
            ],
        );
        assert_eq!(load(&path).unwrap_err().code(), Code::UnsafeEntry);
    }

    #[test]
    fn refuses_a_document_that_names_another_package() {
        let dir = tempfile::tempdir().unwrap();
        let other = DOCUMENT.replace("lr.test.demo", "lr.test.other");
        let declared = [("experience.json", other.as_bytes())];
        let path = build(
            dir.path(),
            "mismatch.lrexp",
            &[
                (
                    "manifest.json",
                    manifest_for("experience.json", &declared).as_bytes(),
                ),
                ("experience.json", other.as_bytes()),
            ],
        );
        assert_eq!(load(&path).unwrap_err().code(), Code::DocumentJson);
    }

    #[test]
    fn refuses_an_empty_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("empty.lrexp");
        File::create(&path).unwrap();
        assert_eq!(load(&path).unwrap_err().code(), Code::ArchiveInvalid);
    }

    #[test]
    fn accepts_a_bundle_with_its_own_stub_document() {
        let dir = tempfile::tempdir().unwrap();
        let stub = r#"{"schema":"localreel.experience/v1","id":"lr.test.set","api":1}"#;
        let manifest = serde_json::json!({
            "schema": "localreel.experience/v1",
            "id": "lr.test.set",
            "version": "1.0.0",
            "kind": "bundle",
            "platforms": ["android"],
            "host": { "min": "1.0.0", "max": "2.0.0" },
            "name": { "en": "Set" },
            "entry": "experience.json",
            "bundle": { "members": [{ "id": "lr.test.demo", "version": "1.0.0" }] }
        })
        .to_string();
        let path = build(
            dir.path(),
            "set.lrexp",
            &[
                ("manifest.json", manifest.as_bytes()),
                ("experience.json", stub.as_bytes()),
            ],
        );
        let package = load(&path).unwrap();
        assert_eq!(package.manifest.kind, crate::manifest::Kind::Bundle);
        assert!(package.document.pages.is_empty());
    }
}
