//! Files in this page's memory, with the `std::fs` names the client uses.
//!
//! Everything here, the device key included, is gone when the page closes. An
//! app that stays paired takes a [`snapshot`] when something changed, keeps it
//! encrypted in the browser's own storage, and calls [`restore`] at the next
//! start. This crate never stores anything itself.
use std::collections::BTreeMap;
use std::io::{self, Error, ErrorKind, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};

static FILES: Mutex<BTreeMap<PathBuf, Vec<u8>>> = Mutex::new(BTreeMap::new());

fn files() -> MutexGuard<'static, BTreeMap<PathBuf, Vec<u8>>> {
    FILES
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Every file there is, with its path. It holds the device key: keep it only
/// encrypted, and never log it.
pub fn snapshot() -> Vec<(PathBuf, Vec<u8>)> {
    let files = files();
    files
        .iter()
        .map(|(path, bytes)| (path.clone(), bytes.clone()))
        .collect()
}

/// Replace every file with an earlier [`snapshot`]; an empty one removes all.
pub fn restore(snapshot: Vec<(PathBuf, Vec<u8>)>) {
    *files() = snapshot.into_iter().collect();
}

pub fn create_dir_all(_path: impl AsRef<Path>) -> io::Result<()> {
    Ok(())
}

pub fn rename(from: impl AsRef<Path>, to: impl AsRef<Path>) -> io::Result<()> {
    let mut files = files();
    let bytes = files.remove(from.as_ref()).ok_or(ErrorKind::NotFound)?;
    files.insert(to.as_ref().to_owned(), bytes);
    Ok(())
}

pub fn remove_file(path: impl AsRef<Path>) -> io::Result<()> {
    files().remove(path.as_ref()).ok_or(ErrorKind::NotFound)?;
    Ok(())
}

pub fn write(path: impl AsRef<Path>, contents: impl AsRef<[u8]>) -> io::Result<()> {
    files().insert(path.as_ref().to_owned(), contents.as_ref().to_owned());
    Ok(())
}

pub fn exists(path: impl AsRef<Path>) -> io::Result<bool> {
    Ok(files().contains_key(path.as_ref()))
}

pub fn read_to_string(path: impl AsRef<Path>) -> io::Result<String> {
    let mut text = String::new();
    File::open(path)?.read_to_string(&mut text)?;
    Ok(text)
}

/// An open file: reads and appends at `position`.
pub struct File {
    path: PathBuf,
    position: usize,
    writable: bool,
}

impl File {
    pub fn open(path: impl AsRef<Path>) -> io::Result<Self> {
        let path = path.as_ref().to_owned();
        if !exists(&path)? {
            return Err(ErrorKind::NotFound.into());
        }
        Ok(Self {
            path,
            position: 0,
            writable: false,
        })
    }

    pub fn sync_all(&self) -> io::Result<()> {
        Ok(())
    }
}

impl Read for File {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let files = files();
        let bytes = files.get(&self.path).ok_or(ErrorKind::NotFound)?;
        let taken = (&bytes[self.position.min(bytes.len())..]).read(buffer)?;
        self.position += taken;
        Ok(taken)
    }
}

impl Write for File {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        if !self.writable {
            return Err(Error::from(ErrorKind::PermissionDenied));
        }
        let mut files = files();
        let bytes = files.get_mut(&self.path).ok_or(ErrorKind::NotFound)?;
        bytes.extend_from_slice(buffer);
        Ok(buffer.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Only new files are opened for writing.
#[derive(Default)]
pub struct OpenOptions {
    create_new: bool,
}

impl OpenOptions {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn write(&mut self, _write: bool) -> &mut Self {
        self
    }

    pub fn create_new(&mut self, create_new: bool) -> &mut Self {
        self.create_new = create_new;
        self
    }

    pub fn open(&self, path: impl AsRef<Path>) -> io::Result<File> {
        if !self.create_new {
            return Err(ErrorKind::Unsupported.into());
        }
        let path = path.as_ref().to_owned();
        let mut files = files();
        if files.contains_key(&path) {
            return Err(ErrorKind::AlreadyExists.into());
        }
        files.insert(path.clone(), Vec::new());
        Ok(File {
            path,
            position: 0,
            writable: true,
        })
    }
}
