// Copyright (c) 2026 The perfr Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! The same keys as tools/release/split_debug.py. A build record and an
//! HTTP request are both untrusted. Neither gets to supply a relative path.

use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use perfr_object::{parse_coff_metadata, parse_elf_metadata, pdb_info, PdbDebugInfo};

use crate::symbolize::{try_map_file, FileBytes};

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub(super) struct Key {
    directory: String,
    id: String,
    file: String,
}

impl Key {
    pub fn elf(id: &str) -> Option<Self> {
        (valid_hex(id, 2, 254) && id.len() % 2 == 0).then(|| Self {
            directory: "buildid".into(),
            id: id.to_ascii_lowercase(),
            file: "debuginfo".into(),
        })
    }

    pub fn pdb(info: &PdbDebugInfo) -> Option<Self> {
        let name = info.pdb_file_path.rsplit(['/', '\\']).next()?;
        Self::from_request(name, &guid_age(info.guid, info.age), name)
    }

    pub fn from_request(directory: &str, id: &str, file: &str) -> Option<Self> {
        if directory == "buildid" && file == "debuginfo" {
            return Self::elf(id);
        }
        if directory != file || !valid_pdb_name(file) || !valid_hex(id, 33, 40) {
            return None;
        }
        Some(Self {
            directory: directory.into(),
            id: id.into(),
            file: file.into(),
        })
    }

    pub fn relative(&self) -> String {
        format!("{}/{}/{}", self.directory, self.id, self.file)
    }

    /// The symbols wanted by a shipped binary. Only the basename of its
    /// CodeView path belongs on the wire, even on a non-Windows client.
    pub fn module(path: &Path) -> Result<Self, String> {
        let bytes = mapped(path)?;
        if perfr_object::is_pe(&bytes) {
            let metadata = parse_coff_metadata(&bytes, "module")?;
            return metadata
                .pdb_debug_info
                .as_ref()
                .and_then(Self::pdb)
                .ok_or_else(|| "missing or unsupported CodeView PDB name".into());
        }
        let metadata = parse_elf_metadata(&bytes, "module")?;
        Self::elf(&metadata.build_id).ok_or_else(|| "no usable GNU build ID".into())
    }

    /// The identity actually present in the debug file, independent of
    /// its location in a store or the URL it was downloaded from.
    fn artifact(bytes: &[u8], name: &str) -> Result<Self, String> {
        if bytes.starts_with(b"\x7fELF") {
            let metadata = parse_elf_metadata(bytes, "debug file")?;
            if !metadata.has_symtab && !metadata.has_debug_info {
                return Err("no symbol table or debug info".into());
            }
            return Self::elf(&metadata.build_id).ok_or_else(|| "no usable GNU build ID".into());
        }
        if !valid_pdb_name(name) {
            return Err("expected an ELF debug file or a .pdb file".into());
        }
        let info = pdb_info(bytes)?;
        Self::from_request(name, &guid_age(info.guid, info.age), name)
            .ok_or_else(|| "unsupported PDB name".into())
    }

    pub fn verify(&self, path: &Path) -> Result<(), String> {
        if Self::artifact(&mapped(path)?, &self.file)? != *self {
            return Err(format!("symbols do not match {}", self.relative()));
        }
        Ok(())
    }

    /// The configured root is under the operator's control. Below it,
    /// refuse links and special files, including links in either directory.
    pub fn path(&self, root: &Path, create: bool) -> io::Result<PathBuf> {
        let mut path = root.to_owned();
        if create {
            fs::create_dir_all(root)?;
        }
        for component in [&self.directory, &self.id] {
            path.push(component);
            if create {
                match fs::create_dir(&path) {
                    Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
                    result => result?,
                }
            }
            if !fs::symlink_metadata(&path)?.is_dir() {
                return Err(io::Error::other("expected a directory in the symbol store"));
            }
        }
        path.push(&self.file);
        match fs::symlink_metadata(&path) {
            Ok(meta) if meta.is_file() => Ok(path),
            Ok(_) => Err(io::Error::other("expected a regular symbol file")),
            Err(e) if create && e.kind() == io::ErrorKind::NotFound => Ok(path),
            Err(e) => Err(e),
        }
    }

    pub fn existing(&self, root: &Path) -> Option<PathBuf> {
        let path = self.path(root, false).ok()?;
        self.verify(&path).ok()?;
        Some(path)
    }
}

fn valid_hex(value: &str, min: usize, max: usize) -> bool {
    (min..=max).contains(&value.len()) && value.bytes().all(|b| b.is_ascii_hexdigit())
}

fn valid_pdb_name(name: &str) -> bool {
    if !(5..=255).contains(&name.len())
        || !name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._- +".contains(&b))
        || !name.to_ascii_lowercase().ends_with(".pdb")
    {
        return false;
    }
    // Reserved device names remain special with an extension on Windows.
    let stem = name
        .split('.')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_uppercase();
    !matches!(stem.as_str(), "" | "CON" | "PRN" | "AUX" | "NUL")
        && !(stem.len() == 4
            && stem.ends_with(|c: char| c.is_ascii_digit())
            && (stem.starts_with("COM") || stem.starts_with("LPT")))
}

fn guid_age(mut guid: [u8; 16], age: u32) -> String {
    // RSDS stores the first three fields in little endian. SymSrv spells
    // the GUID in uppercase and appends the age in unpadded lowercase hex.
    guid[..4].reverse();
    guid[4..6].reverse();
    guid[6..8].reverse();
    format!("{:032X}{age:x}", u128::from_be_bytes(guid))
}

fn mapped(path: &Path) -> Result<FileBytes, String> {
    try_map_file(path.to_str().ok_or("non-UTF-8 symbol path")?).map_err(|e| e.to_string())
}

/// CI can retry a publish. A different file under an existing key is a
/// conflict, even if the two writers started at the same time.
pub(super) fn add(root: &Path, source: &Path) -> Result<PathBuf, String> {
    let bytes = mapped(source)?;
    let name = source
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or_default();
    let key = Key::artifact(&bytes, name)?;
    let dest = key.path(root, true).map_err(|e| e.to_string())?;
    // A retry of a large publish should need no extra disk space. A
    // concurrent first publish is still decided by persist_noclobber.
    if dest.is_file() {
        return check_published(dest, &bytes);
    }
    let mut temp =
        tempfile::NamedTempFile::new_in(dest.parent().unwrap()).map_err(|e| e.to_string())?;
    temp.write_all(&bytes).map_err(|e| e.to_string())?;
    match temp.persist_noclobber(&dest) {
        Ok(_) => Ok(dest),
        Err(e) if e.error.kind() == io::ErrorKind::AlreadyExists => check_published(dest, &bytes),
        Err(e) => Err(e.to_string()),
    }
}

fn check_published(path: PathBuf, bytes: &[u8]) -> Result<PathBuf, String> {
    if &*mapped(&path)? == bytes {
        Ok(path)
    } else {
        Err(format!(
            "different symbols already published at {}",
            path.display()
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_match_the_release_splitter_and_contain_no_build_paths() {
        let pdb = PdbDebugInfo {
            pdb_file_path: r"C:\build\private\our engine.pdb".into(),
            guid: [
                0x67, 0x45, 0x23, 0x01, 0xab, 0x89, 0xef, 0xcd, 0x01, 0x23, 0x45, 0x67, 0x89, 0xab,
                0xcd, 0xef,
            ],
            age: 10,
        };
        assert_eq!(
            Key::pdb(&pdb).unwrap().relative(),
            "our engine.pdb/0123456789ABCDEF0123456789ABCDEFa/our engine.pdb"
        );
        assert_eq!(
            Key::elf("ABCD").unwrap().relative(),
            "buildid/abcd/debuginfo"
        );
    }

    #[test]
    fn requests_are_constrained_to_debug_artifacts() {
        for id in ["", "ab0", "ab/1", "..", &"0".repeat(256)] {
            assert!(Key::from_request("buildid", id, "debuginfo").is_none());
        }
        let id = "0123456789ABCDEF0123456789ABCDEF1";
        for name in [
            "file.exe",
            "../file.pdb",
            r"..\file.pdb",
            "con.pdb",
            "COM1.pdb",
            "C:file.pdb",
            "%2F.pdb",
            "a?b.pdb",
        ] {
            assert!(Key::from_request(name, id, name).is_none(), "{name}");
        }
        assert!(Key::from_request("a.pdb", id, "b.pdb").is_none());
        assert!(Key::from_request("a.pdb", "123", "a.pdb").is_none());
    }
}
