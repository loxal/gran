// SPDX-FileCopyrightText: Copyright 2026 Alexander Orlov <info@lifub.com>

//! Pure-Rust deterministic SVR4 `newc` CPIO archive writer (with optional
//! deterministic gzip compression via `flate2`).
//!
//! Guarantees:
//! - Exact `070701` magic and 110-byte ASCII hex headers.
//! - 4-byte NUL alignment for every header+name and every file payload.
//! - Every parent directory is emitted before any descendant path.
//! - Deterministic ordering, `mtime = 0`, `uid = 0`, `gid = 0`, and sequential
//!   inode numbers so identical inputs produce byte-identical initramfs images.

use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::path::Path;

use flate2::{Compression, GzBuilder};

pub const NEWC_MAGIC: &[u8; 6] = b"070701";
pub const HEADER_LEN: usize = 110;
pub const TRAILER_NAME: &str = "TRAILER!!!";

const S_IFDIR: u32 = 0o040_000;
const S_IFREG: u32 = 0o100_000;
const S_IFLNK: u32 = 0o120_000;

#[derive(Debug, Clone, PartialEq, Eq)]
enum EntryKind {
    Dir,
    File(Vec<u8>),
    Symlink(Vec<u8>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Entry {
    mode: u32,
    kind: EntryKind,
}

/// Deterministic SVR4 `newc` CPIO builder.
#[derive(Debug, Default, Clone)]
pub struct CpioBuilder {
    entries: BTreeMap<Vec<String>, Entry>,
}

impl CpioBuilder {
    pub fn new() -> Self {
        Self::default()
    }

    /// Add a directory (and automatically ensure all parent directories exist).
    pub fn add_dir(&mut self, guest_path: &str, perms: u32) -> Result<&mut Self, String> {
        let components = normalize_guest_path(guest_path)?;
        self.ensure_parents(&components)?;
        if let Some(existing) = self.entries.get(&components)
            && !matches!(existing.kind, EntryKind::Dir)
        {
            return Err(format!(
                "cannot replace non-directory '/{}' with directory",
                components.join("/")
            ));
        }
        self.entries.insert(
            components,
            Entry {
                mode: S_IFDIR | (perms & 0o7777),
                kind: EntryKind::Dir,
            },
        );
        Ok(self)
    }

    /// Add an in-memory regular file (creating parent directories automatically).
    pub fn add_file_bytes(
        &mut self,
        guest_path: &str,
        data: Vec<u8>,
        perms: u32,
    ) -> Result<&mut Self, String> {
        let components = normalize_guest_path(guest_path)?;
        self.ensure_parents(&components)?;
        self.reject_directory_overwrite(&components)?;
        self.entries.insert(
            components,
            Entry {
                mode: S_IFREG | (perms & 0o7777),
                kind: EntryKind::File(data),
            },
        );
        Ok(self)
    }

    /// Add a regular file read from `host_path` on disk.
    pub fn add_file_from_disk(
        &mut self,
        guest_path: &str,
        host_path: &Path,
        perms: u32,
    ) -> Result<&mut Self, String> {
        let bytes = fs::read(host_path)
            .map_err(|e| format!("read host file {}: {e}", host_path.display()))?;
        self.add_file_bytes(guest_path, bytes, perms)
    }

    /// Add a symbolic link pointing to `target`.
    pub fn add_symlink(&mut self, guest_path: &str, target: &str) -> Result<&mut Self, String> {
        let components = normalize_guest_path(guest_path)?;
        self.ensure_parents(&components)?;
        self.reject_directory_overwrite(&components)?;
        self.entries.insert(
            components,
            Entry {
                mode: S_IFLNK | 0o777,
                kind: EntryKind::Symlink(target.as_bytes().to_vec()),
            },
        );
        Ok(self)
    }

    fn reject_directory_overwrite(&self, components: &[String]) -> Result<(), String> {
        if let Some(existing) = self.entries.get(components)
            && matches!(existing.kind, EntryKind::Dir)
        {
            return Err(format!(
                "cannot overwrite directory '/{}' with non-directory entry",
                components.join("/")
            ));
        }
        Ok(())
    }

    fn ensure_parents(&mut self, components: &[String]) -> Result<(), String> {
        for depth in 1..components.len() {
            let parent = components[..depth].to_vec();
            if let Some(existing) = self.entries.get(&parent) {
                if !matches!(existing.kind, EntryKind::Dir) {
                    return Err(format!(
                        "cannot create child under non-directory '/{}'",
                        parent.join("/")
                    ));
                }
            } else {
                self.entries.insert(
                    parent,
                    Entry {
                        mode: S_IFDIR | 0o755,
                        kind: EntryKind::Dir,
                    },
                );
            }
        }
        Ok(())
    }

    /// Serialize the archive into uncompressed SVR4 `newc` bytes.
    pub fn finish_cpio(&self) -> Result<Vec<u8>, String> {
        let mut out = Vec::new();
        let mut ino: u32 = 1;

        for (components, entry) in &self.entries {
            let name = components.join("/");
            let (nlink, data): (u32, &[u8]) = match &entry.kind {
                EntryKind::Dir => (2, &[]),
                EntryKind::File(bytes) => (1, bytes.as_slice()),
                EntryKind::Symlink(bytes) => (1, bytes.as_slice()),
            };
            write_newc_entry(&mut out, ino, entry.mode, nlink, &name, data)?;
            ino = ino
                .checked_add(1)
                .ok_or_else(|| "cpio inode counter overflow".to_string())?;
        }

        // Standard SVR4 newc trailer record.
        write_newc_entry(&mut out, 0, 0, 1, TRAILER_NAME, &[])?;
        Ok(out)
    }

    /// Serialize the archive into deterministic gzip-compressed `newc` bytes.
    pub fn finish_cpio_gz(&self) -> Result<Vec<u8>, String> {
        let raw = self.finish_cpio()?;
        let mut encoder = GzBuilder::new()
            .mtime(0)
            .write(Vec::new(), Compression::default());
        encoder
            .write_all(&raw)
            .map_err(|e| format!("gzip compress initramfs: {e}"))?;
        encoder
            .finish()
            .map_err(|e| format!("gzip finish initramfs: {e}"))
    }

    /// Write either `.cpio` or `.cpio.gz` to `output_path`.
    pub fn write_to_path(&self, output_path: &Path, gzip: bool) -> Result<usize, String> {
        let bytes = if gzip {
            self.finish_cpio_gz()?
        } else {
            self.finish_cpio()?
        };
        if let Some(parent) = output_path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent).map_err(|e| format!("create {}: {e}", parent.display()))?;
        }
        fs::write(output_path, &bytes)
            .map_err(|e| format!("write {}: {e}", output_path.display()))?;
        Ok(bytes.len())
    }

    /// Return all normalized entry paths currently staged in the builder.
    #[cfg(test)]
    pub fn entry_paths(&self) -> Vec<String> {
        self.entries.keys().map(|parts| parts.join("/")).collect()
    }
}

/// Normalize a guest path into validated relative path components.
pub fn normalize_guest_path(raw: &str) -> Result<Vec<String>, String> {
    let mut parts = Vec::new();
    for segment in raw.split('/') {
        if segment.is_empty() || segment == "." {
            continue;
        }
        if segment == ".." {
            return Err(format!("guest path {raw:?} cannot contain '..'"));
        }
        if segment == TRAILER_NAME {
            return Err(format!(
                "guest path {raw:?} cannot contain reserved CPIO sentinel {TRAILER_NAME:?}"
            ));
        }
        if segment.contains('\0') {
            return Err(format!("guest path {raw:?} cannot contain NUL bytes"));
        }
        parts.push(segment.to_string());
    }
    if parts.is_empty() {
        return Err(format!("guest path {raw:?} resolves to root/empty"));
    }
    Ok(parts)
}

fn write_newc_entry(
    out: &mut Vec<u8>,
    ino: u32,
    mode: u32,
    nlink: u32,
    name: &str,
    data: &[u8],
) -> Result<(), String> {
    let name_bytes = name.as_bytes();
    let namesize =
        u32::try_from(name_bytes.len() + 1).map_err(|_| format!("cpio name too long: {name}"))?;
    let filesize = u32::try_from(data.len())
        .map_err(|_| format!("cpio file {name} exceeds 4 GiB newc limit"))?;

    let magic = std::str::from_utf8(NEWC_MAGIC).expect("ASCII magic");
    let header = format!(
        "{magic}{ino:08X}{mode:08X}{uid:08X}{gid:08X}{nlink:08X}{mtime:08X}{filesize:08X}{devmaj:08X}{devmin:08X}{rdevmaj:08X}{rdevmin:08X}{namesize:08X}{check:08X}",
        uid = 0u32,
        gid = 0u32,
        mtime = 0u32,
        devmaj = 0u32,
        devmin = 0u32,
        rdevmaj = 0u32,
        rdevmin = 0u32,
        check = 0u32,
    );
    debug_assert_eq!(header.len(), HEADER_LEN);

    out.extend_from_slice(header.as_bytes());
    out.extend_from_slice(name_bytes);
    out.push(0);
    pad4(out);

    out.extend_from_slice(data);
    pad4(out);

    Ok(())
}

fn pad4(buf: &mut Vec<u8>) {
    let rem = buf.len() % 4;
    if rem != 0 {
        buf.resize(buf.len() + (4 - rem), 0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::read::GzDecoder;
    use std::collections::HashSet;
    use std::io::Read;

    #[derive(Debug)]
    struct ParsedEntry {
        ino: u32,
        mode: u32,
        nlink: u32,
        name: String,
        data: Vec<u8>,
    }

    fn parse_newc(bytes: &[u8]) -> Vec<ParsedEntry> {
        let mut cursor = 0usize;
        let mut out = Vec::new();
        while cursor < bytes.len() {
            assert_eq!(cursor % 4, 0, "entry header must start on 4-byte boundary");
            assert!(cursor + HEADER_LEN <= bytes.len(), "truncated header");
            let hdr = &bytes[cursor..cursor + HEADER_LEN];
            assert_eq!(&hdr[0..6], NEWC_MAGIC);
            let field = |idx: usize| -> u32 {
                let start = 6 + idx * 8;
                let text = std::str::from_utf8(&hdr[start..start + 8]).unwrap();
                u32::from_str_radix(text, 16).unwrap()
            };
            let ino = field(0);
            let mode = field(1);
            let nlink = field(4);
            let filesize = field(6) as usize;
            let namesize = field(11) as usize;
            let check = field(12);
            assert_eq!(check, 0);

            cursor += HEADER_LEN;
            let name_raw = &bytes[cursor..cursor + namesize];
            assert_eq!(*name_raw.last().unwrap(), 0, "name must be NUL-terminated");
            let name = std::str::from_utf8(&name_raw[..namesize - 1])
                .unwrap()
                .to_string();
            cursor += namesize;
            let name_pad = (4 - (cursor % 4)) % 4;
            assert!(bytes[cursor..cursor + name_pad].iter().all(|&b| b == 0));
            cursor += name_pad;

            let data = bytes[cursor..cursor + filesize].to_vec();
            cursor += filesize;
            let data_pad = (4 - (cursor % 4)) % 4;
            assert!(bytes[cursor..cursor + data_pad].iter().all(|&b| b == 0));
            cursor += data_pad;

            let is_trailer = name == TRAILER_NAME;
            out.push(ParsedEntry {
                ino,
                mode,
                nlink,
                name,
                data,
            });
            if is_trailer {
                break;
            }
        }
        assert_eq!(cursor, bytes.len(), "trailing bytes after TRAILER!!!");
        out
    }

    #[test]
    fn emits_valid_newc_headers_alignment_parents_before_children_and_trailer() {
        let mut builder = CpioBuilder::new();
        builder
            .add_file_bytes("/etc/app/config.toml", b"[listen]\n".to_vec(), 0o644)
            .unwrap()
            .add_file_bytes("/etc-extra/note.txt", b"hi".to_vec(), 0o644)
            .unwrap()
            .add_file_bytes("/init", b"ELF!".to_vec(), 0o755)
            .unwrap()
            .add_symlink("/bin/sh", "/init")
            .unwrap()
            .add_dir("/proc", 0o755)
            .unwrap();

        let archive = builder.finish_cpio().unwrap();
        let parsed = parse_newc(&archive);

        assert_eq!(parsed.last().unwrap().name, TRAILER_NAME);
        assert_eq!(parsed.last().unwrap().ino, 0);
        assert_eq!(parsed.last().unwrap().mode, 0);
        assert_eq!(parsed.last().unwrap().nlink, 1);

        // Verify every parent directory appears strictly before every child.
        let mut seen_dirs = HashSet::new();
        for entry in &parsed[..parsed.len() - 1] {
            if let Some((parent, _)) = entry.name.rsplit_once('/') {
                assert!(
                    seen_dirs.contains(parent),
                    "child {} emitted before parent dir {parent}",
                    entry.name
                );
            }
            if (entry.mode & 0o170_000) == S_IFDIR {
                seen_dirs.insert(entry.name.clone());
            }
        }

        let init = parsed.iter().find(|e| e.name == "init").unwrap();
        assert_eq!(init.mode, S_IFREG | 0o755);
        assert_eq!(init.data, b"ELF!");

        let link = parsed.iter().find(|e| e.name == "bin/sh").unwrap();
        assert_eq!(link.mode, S_IFLNK | 0o777);
        assert_eq!(link.data, b"/init");
    }

    #[test]
    fn gzip_output_is_deterministic_and_roundtrips() {
        let mut b1 = CpioBuilder::new();
        b1.add_file_bytes("/a/b/c.txt", b"hello gran".to_vec(), 0o644)
            .unwrap();
        let mut b2 = CpioBuilder::new();
        b2.add_file_bytes("a/b/c.txt", b"hello gran".to_vec(), 0o644)
            .unwrap();

        let gz1 = b1.finish_cpio_gz().unwrap();
        let gz2 = b2.finish_cpio_gz().unwrap();
        assert_eq!(gz1, gz2, "gzip initramfs must be byte-deterministic");

        let mut dec = GzDecoder::new(gz1.as_slice());
        let mut raw = Vec::new();
        dec.read_to_end(&mut raw).unwrap();
        let parsed = parse_newc(&raw);
        assert_eq!(parsed.len(), 4); // a, a/b, a/b/c.txt, TRAILER!!!
        assert_eq!(parsed[2].data, b"hello gran");
    }

    #[test]
    fn rejects_traversal_and_empty_paths() {
        let mut builder = CpioBuilder::new();
        assert!(builder.add_dir("/", 0o755).is_err());
        assert!(builder.add_file_bytes("../escape", vec![], 0o644).is_err());
    }

    #[test]
    fn rejects_trailer_sentinel_component() {
        let mut builder = CpioBuilder::new();
        assert!(
            builder
                .add_file_bytes("/TRAILER!!!", vec![], 0o644)
                .is_err()
        );
        assert!(
            builder
                .add_file_bytes("/etc/TRAILER!!!/x", vec![], 0o644)
                .is_err()
        );
        assert!(builder.add_dir("TRAILER!!!", 0o755).is_err());
    }

    #[test]
    fn rejects_child_under_non_directory_ancestor() {
        let mut builder = CpioBuilder::new();
        builder
            .add_file_bytes("/etc/foo", b"data".to_vec(), 0o644)
            .unwrap();
        assert!(
            builder
                .add_file_bytes("/etc/foo/bar", b"nested".to_vec(), 0o644)
                .is_err()
        );

        builder.add_symlink("/bin/link", "/init").unwrap();
        assert!(builder.add_dir("/bin/link/sub", 0o755).is_err());
    }

    #[test]
    fn rejects_overwriting_directory_with_file_or_symlink() {
        let mut builder = CpioBuilder::new();
        builder
            .add_file_bytes("/etc/app/config.toml", b"cfg".to_vec(), 0o644)
            .unwrap();
        assert!(
            builder
                .add_file_bytes("/etc/app", b"oops".to_vec(), 0o644)
                .is_err()
        );
        assert!(builder.add_symlink("/etc/app", "/tmp").is_err());

        builder.add_dir("/empty", 0o755).unwrap();
        assert!(
            builder
                .add_file_bytes("/empty", b"oops".to_vec(), 0o644)
                .is_err()
        );
        assert!(builder.add_symlink("/empty", "/tmp").is_err());

        // Replacing a file with a directory is also rejected.
        assert!(builder.add_dir("/etc/app/config.toml", 0o755).is_err());
    }
}
