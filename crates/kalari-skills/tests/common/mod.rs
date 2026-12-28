//! Builds GitHub-style `.tar.gz` fixtures, including ones `tar::Builder` refuses to write.

use flate2::{Compression, write::GzEncoder};
use tar::{Builder, EntryType, Header};

#[allow(dead_code)] // each test crate uses a different subset of builders
pub struct Entry {
    path: String,
    kind: EntryType,
    data: Vec<u8>,
    link: String,
}

#[allow(dead_code)]
impl Entry {
    fn new(path: &str, kind: EntryType, data: &str, link: &str) -> Self {
        Self {
            path: path.to_string(),
            kind,
            data: data.as_bytes().to_vec(),
            link: link.to_string(),
        }
    }

    pub fn file(path: &str, data: &str) -> Self {
        Self::new(path, EntryType::Regular, data, "")
    }

    /// A file whose path does not fit the fixed header field.
    pub fn long(path: &str, data: &str) -> Self {
        Self::file(path, data)
    }

    pub fn symlink(path: &str, target: &str) -> Self {
        Self::new(path, EntryType::Symlink, "", target)
    }

    pub fn hardlink(path: &str, target: &str) -> Self {
        Self::new(path, EntryType::Link, "", target)
    }

    pub fn name(&self) -> &str {
        &self.path
    }
}

/// Entries are placed under `repo-sha/`, except ones starting with `/`.
pub fn tarball(entries: &[Entry]) -> Vec<u8> {
    let mut builder = Builder::new(GzEncoder::new(Vec::new(), Compression::fast()));
    for entry in entries {
        let path = if entry.path.starts_with('/') {
            entry.path.clone()
        } else {
            format!("repo-sha/{}", entry.path)
        };
        let mut header = Header::new_gnu();
        if path.len() > 100 {
            header.set_size(entry.data.len() as u64);
            header.set_mode(0o644);
            builder
                .append_data(&mut header, &path, entry.data.as_slice())
                .unwrap();
            continue;
        }
        header.as_old_mut().name[..path.len()].copy_from_slice(path.as_bytes());
        header.as_old_mut().linkname[..entry.link.len()].copy_from_slice(entry.link.as_bytes());
        header.set_entry_type(entry.kind);
        header.set_size(entry.data.len() as u64);
        header.set_mode(0o644);
        header.set_cksum();
        builder.append(&header, entry.data.as_slice()).unwrap();
    }
    builder.into_inner().unwrap().finish().unwrap()
}
