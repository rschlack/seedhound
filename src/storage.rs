//! Keeps programs from appearing in the download folder before the user agrees to them.
//!
//! The engine creates every file of a torrent, even those that are not wanted, and data next
//! to a wanted file can fill them. So a program is stored as "setup.exe.blocked", which
//! Windows does not run, until the user has agreed to download it.

use std::{
    any::TypeId,
    collections::{BTreeMap, BTreeSet},
    ffi::OsString,
    io::IoSlice,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

use anyhow::Result;
use librqbit::{
    ManagedTorrentShared, TorrentMetadata,
    storage::{
        BoxStorageFactory, StorageFactory, StorageFactoryExt, TorrentStorage,
        filesystem::{FilesystemStorage, FilesystemStorageFactory},
    },
};

use crate::programs::is_program;

/// Files the user agreed to, by torrent. See `programs::label` for the names.
pub type Allowed = BTreeMap<String, BTreeSet<String>>;

pub fn blocked_path(path: &Path) -> PathBuf {
    let mut p = OsString::from(path);
    p.push(".blocked");
    p.into()
}

/// Gives an allowed program its real name. Works while the engine has the file open.
pub fn unblock(path: &Path) -> std::io::Result<()> {
    let blocked = blocked_path(path);
    if blocked.exists() && !path.exists() { std::fs::rename(blocked, path) } else { Ok(()) }
}

#[derive(Clone)]
pub struct Factory(pub Arc<Mutex<Allowed>>);

impl StorageFactory for Factory {
    type Storage = Storage;

    fn create(&self, shared: &ManagedTorrentShared, metadata: &TorrentMetadata) -> Result<Storage> {
        Ok(Storage {
            files: Box::new(FilesystemStorageFactory::default().create(shared, metadata)?) as Box<FilesystemStorage>,
            folder: shared.output_folder().to_owned(),
            allowed: self.0.clone(),
        })
    }

    // Lets the engine remember these downloads: they are ordinary files.
    fn is_type_id(&self, id: TypeId) -> bool {
        id == TypeId::of::<Self>() || id == TypeId::of::<FilesystemStorageFactory>()
    }

    fn clone_box(&self) -> BoxStorageFactory {
        self.clone().boxed()
    }
}

pub struct Storage {
    files: Box<dyn TorrentStorage>,
    folder: PathBuf,
    allowed: Arc<Mutex<Allowed>>,
}

impl TorrentStorage for Storage {
    fn init(&mut self, shared: &ManagedTorrentShared, metadata: &TorrentMetadata) -> Result<()> {
        let hash = shared.info_hash.as_string();
        let allowed = self.allowed.lock().unwrap_or_else(|e| e.into_inner()).get(&hash).cloned().unwrap_or_default();
        let mut file_infos = metadata.file_infos.clone();
        for f in &mut file_infos {
            let name = f.relative_filename.to_string_lossy().replace('\\', "/");
            if !is_program(&name) {
                continue;
            }
            let path = self.folder.join(&f.relative_filename);
            if allowed.contains(&name) {
                unblock(&path)?;
            } else if !path.exists() {
                // A program that is already there comes from a version without this check.
                f.relative_filename = blocked_path(&f.relative_filename);
            }
        }
        let renamed = TorrentMetadata {
            info: metadata.info.clone(),
            torrent_bytes: metadata.torrent_bytes.clone(),
            info_bytes: metadata.info_bytes.clone(),
            file_infos,
        };
        self.files.init(shared, &renamed)
    }

    fn remove_file(&self, id: usize, name: &Path) -> Result<()> {
        if is_program(&name.to_string_lossy()) {
            let blocked = blocked_path(name);
            if self.folder.join(&blocked).exists() {
                self.files.remove_file(id, &blocked)?;
            }
            if !self.folder.join(name).exists() {
                return Ok(());
            }
        }
        self.files.remove_file(id, name)
    }

    fn take(&self) -> Result<Box<dyn TorrentStorage>> {
        Ok(Box::new(Self { files: self.files.take()?, folder: self.folder.clone(), allowed: self.allowed.clone() }))
    }

    fn pread_exact(&self, id: usize, offset: u64, buf: &mut [u8]) -> Result<()> {
        self.files.pread_exact(id, offset, buf)
    }

    fn pwrite_all(&self, id: usize, offset: u64, buf: &[u8]) -> Result<()> {
        self.files.pwrite_all(id, offset, buf)
    }

    fn pwrite_all_vectored(&self, id: usize, offset: u64, bufs: [IoSlice<'_>; 2]) -> Result<usize> {
        self.files.pwrite_all_vectored(id, offset, bufs)
    }

    fn remove_directory_if_empty(&self, path: &Path) -> Result<()> {
        self.files.remove_directory_if_empty(path)
    }

    fn ensure_file_length(&self, id: usize, length: u64) -> Result<()> {
        self.files.ensure_file_length(id, length)
    }
}
