//! Client-side local publication. Export paths never cross the IPC boundary.
use std::{
    io,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU8, AtomicU64, Ordering},
};

#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
pub enum ExportFileError {
    #[error("export requires an absolute destination file path")]
    Invalid,
    #[error("export destination already exists; choose a new file")]
    Exists,
    #[error("export staging failed")]
    Staging,
    #[error("export publication is uncertain; inspect the destination before retrying")]
    Uncertain,
    #[error("export was published, but sync or cleanup failed; inspect it before retrying")]
    Published,
}
/// Creates a new exclusive directory atomically restricted to the current user.
///
/// On Windows this applies `O:{TokenUser}D:P(...)` in `CreateDirectoryW` so the
/// directory is never created with inherited parent ACEs or an elevated default
/// `BUILTIN\Administrators` owner. On Unix it sets mode `0o700` at creation time.
pub fn create_private_dir_exclusive(path: &Path) -> io::Result<()> {
    #[cfg(windows)]
    {
        crate::windows_security::create_private_dir_exclusive(path)
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        let mut builder = std::fs::DirBuilder::new();
        builder.mode(0o700);
        builder.create(path)
    }
    #[cfg(not(any(windows, unix)))]
    {
        std::fs::create_dir(path)
    }
}

/// Temporary directory created with current-user private permissions at creation time.
#[derive(Debug)]
pub struct PrivateTempDir {
    #[cfg(unix)]
    inner: Option<tempfile::TempDir>,
    #[cfg(windows)]
    inner: Option<PathBuf>,
}

impl PrivateTempDir {
    pub fn new_in(parent: &Path, prefix: &str) -> io::Result<Self> {
        #[cfg(unix)]
        {
            let dir = tempfile::Builder::new().prefix(prefix).tempdir_in(parent)?;
            Ok(Self { inner: Some(dir) })
        }
        #[cfg(windows)]
        {
            use rand::RngExt;
            let mut rng = rand::rng();
            for _ in 0..32 {
                let suffix: u64 = rng.random();
                let candidate = parent.join(format!("{prefix}{suffix:016x}"));
                match crate::windows_security::create_private_dir_exclusive(&candidate) {
                    Ok(()) => {
                        return Ok(Self {
                            inner: Some(candidate),
                        });
                    }
                    Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
                    Err(error) => return Err(error),
                }
            }
            Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "could not allocate a unique private temporary directory",
            ))
        }
    }

    #[must_use]
    pub fn path(&self) -> &Path {
        match &self.inner {
            #[cfg(unix)]
            Some(dir) => dir.path(),
            #[cfg(windows)]
            Some(path) => path.as_path(),
            None => Path::new(""),
        }
    }

    /// Consumes the guard without removing the directory and returns its path.
    #[must_use]
    pub fn keep(mut self) -> PathBuf {
        match self.inner.take() {
            #[cfg(unix)]
            Some(dir) => dir.keep(),
            #[cfg(windows)]
            Some(path) => path,
            None => PathBuf::new(),
        }
    }

    pub fn close(mut self) -> io::Result<()> {
        match self.inner.take() {
            #[cfg(unix)]
            Some(dir) => dir.close(),
            #[cfg(windows)]
            Some(dir) => std::fs::remove_dir_all(dir),
            None => Ok(()),
        }
    }
}

#[cfg(windows)]
impl Drop for PrivateTempDir {
    fn drop(&mut self) {
        if let Some(dir) = self.inner.take() {
            let _result = std::fs::remove_dir_all(dir);
        }
    }
}

/// Staged streaming publication. The destination remains absent until publish.
#[derive(Debug)]
pub struct ExportStaging {
    destination: PathBuf,
    file: Option<tempfile::NamedTempFile>,
    staging: PrivateTempDir,
}
impl ExportStaging {
    pub fn prepare(path: &Path) -> Result<Self, ExportFileError> {
        if !path.is_absolute() || path.file_name().is_none() {
            return Err(ExportFileError::Invalid);
        }
        let parent = path.parent().ok_or(ExportFileError::Invalid)?;
        match std::fs::symlink_metadata(path) {
            Ok(_) => return Err(ExportFileError::Exists),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(_) => return Err(ExportFileError::Staging),
        }
        let staging = PrivateTempDir::new_in(parent, ".cshell-result-")
            .map_err(|_| ExportFileError::Staging)?;
        crate::RuntimePaths::prepare(staging.path().to_owned())
            .map_err(|_| ExportFileError::Staging)?;
        let file = tempfile::NamedTempFile::new_in(staging.path())
            .map_err(|_| ExportFileError::Staging)?;
        Ok(Self {
            destination: path.to_owned(),
            staging,
            file: Some(file),
        })
    }
    pub fn file_mut(&mut self) -> Result<&mut std::fs::File, ExportFileError> {
        self.file
            .as_mut()
            .map(tempfile::NamedTempFile::as_file_mut)
            .ok_or(ExportFileError::Staging)
    }
    pub fn publish(mut self) -> Result<(), ExportFileError> {
        let file = self.file.take().ok_or(ExportFileError::Staging)?;
        file.as_file()
            .sync_all()
            .map_err(|_| ExportFileError::Staging)?;
        let published = file.persist_noclobber(&self.destination).map_err(|error| {
            if error.error.kind() == io::ErrorKind::AlreadyExists {
                ExportFileError::Exists
            } else {
                ExportFileError::Uncertain
            }
        })?;
        drop(published);
        #[cfg(unix)]
        std::fs::File::open(self.destination.parent().ok_or(ExportFileError::Invalid)?)
            .and_then(|file| file.sync_all())
            .map_err(|_| ExportFileError::Published)?;
        self.staging
            .close()
            .map_err(|_| ExportFileError::Published)?;
        Ok(())
    }
}
/// Cancel can win only before the final publication decision.
#[derive(Debug, Default)]
pub struct ExportTransferControl {
    phase: AtomicU8,
    bytes: AtomicU64,
}
impl ExportTransferControl {
    pub fn request_cancel(&self) -> bool {
        self.phase
            .compare_exchange(0, 1, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
    }
    pub fn cancelled(&self) -> bool {
        self.phase.load(Ordering::Acquire) == 1
    }
    pub fn can_cancel(&self) -> bool {
        self.phase.load(Ordering::Acquire) == 0
    }
    pub fn begin_publication(&self) -> bool {
        self.phase
            .compare_exchange(0, 2, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
    }
    pub fn finish(&self) {
        self.phase.store(3, Ordering::Release);
    }
    pub fn bytes(&self) -> u64 {
        self.bytes.load(Ordering::Acquire)
    }
    pub fn record_bytes(&self, bytes: u64) {
        self.bytes.fetch_add(bytes, Ordering::Release);
    }
}
pub fn publish_export_file(
    path: &Path,
    write: impl FnOnce(&mut std::fs::File) -> io::Result<()>,
) -> Result<(), ExportFileError> {
    if !path.is_absolute() || path.file_name().is_none() {
        return Err(ExportFileError::Invalid);
    }
    let parent = path.parent().ok_or(ExportFileError::Invalid)?;
    let staging = tempfile::Builder::new()
        .prefix(".cshell-result-")
        .tempdir_in(parent)
        .map_err(|_| ExportFileError::Staging)?;
    let mut file =
        tempfile::NamedTempFile::new_in(staging.path()).map_err(|_| ExportFileError::Staging)?;
    write(file.as_file_mut())
        .and_then(|()| file.as_file().sync_all())
        .map_err(|_| ExportFileError::Staging)?;
    let published = file.persist_noclobber(path).map_err(|error| {
        if error.error.kind() == io::ErrorKind::AlreadyExists {
            ExportFileError::Exists
        } else {
            ExportFileError::Uncertain
        }
    })?;
    drop(published);
    #[cfg(unix)]
    std::fs::File::open(parent)
        .and_then(|file| file.sync_all())
        .map_err(|_| ExportFileError::Published)?;
    staging.close().map_err(|_| ExportFileError::Published)?;
    Ok(())
}

fn is_windows_reserved_device_name(name: &str) -> bool {
    let stem = name.split('.').next().unwrap_or(name);
    let upper = stem.to_ascii_uppercase();
    matches!(
        upper.as_str(),
        "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
    )
}

/// A private flat directory export. Reservation is exclusive; publication can be
/// partially visible on failure, reported as Published, and is never auto-replayed.
#[derive(Debug)]
pub struct ExportDirectoryStaging {
    destination: PathBuf,
    directory: PrivateTempDir,
}
impl ExportDirectoryStaging {
    pub fn prepare(path: &Path) -> Result<Self, ExportFileError> {
        if !path.is_absolute() || path.file_name().is_none() {
            return Err(ExportFileError::Invalid);
        }
        match std::fs::symlink_metadata(path) {
            Ok(_) => return Err(ExportFileError::Exists),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(_) => return Err(ExportFileError::Staging),
        }
        let parent = path.parent().ok_or(ExportFileError::Invalid)?;
        let directory = PrivateTempDir::new_in(parent, ".cshell-extract-")
            .map_err(|_| ExportFileError::Staging)?;
        crate::RuntimePaths::prepare(directory.path().to_owned())
            .map_err(|_| ExportFileError::Staging)?;
        Ok(Self {
            destination: path.to_owned(),
            directory,
        })
    }
    pub fn create(&self, name: &str) -> Result<std::fs::File, ExportFileError> {
        if name.is_empty()
            || name.len() > 240
            || name == "."
            || name == ".."
            || !name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
            || name.ends_with('.')
            || is_windows_reserved_device_name(name)
        {
            return Err(ExportFileError::Invalid);
        }
        #[cfg(windows)]
        {
            crate::windows_security::create_private_file(
                &self.directory.path().join(name),
                true,
                false,
            )
            .map_err(|_| ExportFileError::Staging)
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            let mut options = std::fs::OpenOptions::new();
            options.write(true).create_new(true).mode(0o600);
            options
                .open(self.directory.path().join(name))
                .map_err(|_| ExportFileError::Staging)
        }
    }
    pub fn publish(self) -> Result<(), ExportFileError> {
        let mut staged_entries = Vec::new();
        for entry in
            std::fs::read_dir(self.directory.path()).map_err(|_| ExportFileError::Staging)?
        {
            let entry = entry.map_err(|_| ExportFileError::Staging)?;
            if staged_entries.len() >= 12_300 {
                return Err(ExportFileError::Staging);
            }
            let meta =
                std::fs::symlink_metadata(entry.path()).map_err(|_| ExportFileError::Staging)?;
            if !meta.is_file() || meta.file_type().is_symlink() {
                return Err(ExportFileError::Staging);
            }
            // On Windows, FlushFileBuffers (`File::sync_all`) requires GENERIC_WRITE.
            let mut sync_options = std::fs::OpenOptions::new();
            sync_options.read(true);
            #[cfg(windows)]
            sync_options.write(true);
            let file = sync_options
                .open(entry.path())
                .map_err(|_| ExportFileError::Staging)?;
            file.sync_all().map_err(|_| ExportFileError::Staging)?;
            staged_entries.push((entry.path(), entry.file_name()));
        }
        #[cfg(windows)]
        let created = crate::windows_security::create_private_dir_exclusive(&self.destination);
        #[cfg(unix)]
        let created = std::fs::create_dir(&self.destination);
        created.map_err(|e| {
            if e.kind() == io::ErrorKind::AlreadyExists {
                ExportFileError::Exists
            } else {
                ExportFileError::Uncertain
            }
        })?;
        crate::RuntimePaths::prepare(self.destination.clone())
            .map_err(|_| ExportFileError::Published)?;
        for (source, name) in staged_entries {
            std::fs::hard_link(source, self.destination.join(name))
                .map_err(|_| ExportFileError::Published)?;
        }
        #[cfg(unix)]
        {
            std::fs::File::open(&self.destination)
                .and_then(|f| f.sync_all())
                .map_err(|_| ExportFileError::Published)?;
            std::fs::File::open(
                self.destination
                    .parent()
                    .ok_or(ExportFileError::Published)?,
            )
            .and_then(|f| f.sync_all())
            .map_err(|_| ExportFileError::Published)?;
        }
        self.directory
            .close()
            .map_err(|_| ExportFileError::Published)?;
        Ok(())
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn directory_staging_publishes_files_and_rejects_reserved_device_names() {
        let dir = tempfile::tempdir().unwrap();
        let destination = dir.path().join("extracted");
        let staging = ExportDirectoryStaging::prepare(&destination).unwrap();
        assert_eq!(staging.create("CON").unwrap_err(), ExportFileError::Invalid);
        assert_eq!(
            staging.create("nul.txt").unwrap_err(),
            ExportFileError::Invalid
        );
        assert_eq!(
            staging.create("COM1.log").unwrap_err(),
            ExportFileError::Invalid
        );
        let mut manifest = staging.create("manifest.json").unwrap();
        manifest.write_all(br#"{"ok":true}"#).unwrap();
        drop(manifest);
        staging.publish().unwrap();
        assert_eq!(
            std::fs::read_to_string(destination.join("manifest.json")).unwrap(),
            r#"{"ok":true}"#
        );
    }
}
