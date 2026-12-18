use crate::JournalError;
use std::{
    fs::{File, OpenOptions},
    io::{Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    time::Instant,
};
pub const MAX_RAW_SLICE: usize = 64 * 1024;
#[derive(Clone, Debug)]
pub struct JournalRawSlice {
    pub sequence: u64,
    pub offset: u64,
    pub record_bytes: u64,
    pub total_records: u64,
    pub data: Vec<u8>,
    pub timing: Option<JournalTiming>,
}
#[derive(Clone, Copy, Debug)]
pub struct JournalTiming {
    pub elapsed_us: u64,
    pub rows: u16,
    pub cols: u16,
}
pub(super) fn timing_path(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(".cstime");
    name.into()
}
fn options() -> OpenOptions {
    let mut o = OpenOptions::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        o.mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        o.custom_flags(0x0020_0000);
    }
    o
}
fn regular(meta: &std::fs::Metadata) -> bool {
    if !meta.is_file() {
        return false;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if meta.file_attributes() & 0x400 != 0 {
            return false;
        }
    }
    true
}
pub(super) fn open_regular(path: &Path) -> std::io::Result<File> {
    let file = options().read(true).open(path)?;
    if !regular(&file.metadata()?) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "journal input is not a regular file",
        ));
    }
    Ok(file)
}
fn position(sequence: u64) -> Option<u64> {
    sequence.checked_mul(24)?.checked_add(8)
}
pub(super) fn read_timing(path: &Path, sequence: u64) -> Option<JournalTiming> {
    let mut file = options().read(true).open(timing_path(path)).ok()?;
    if !regular(&file.metadata().ok()?) {
        return None;
    }
    let mut header = [0u8; 8];
    file.read_exact(&mut header).ok()?;
    if &header != b"CSJT\x01\x00\x00\x00" {
        return None;
    }
    file.seek(SeekFrom::Start(position(sequence)?)).ok()?;
    let mut row = [0u8; 24];
    file.read_exact(&mut row).ok()?;
    if u64::from_le_bytes(row[0..8].try_into().ok()?) != sequence
        || crc32fast::hash(&row[..20]) != u32::from_le_bytes(row[20..24].try_into().ok()?)
    {
        return None;
    }
    let timing = JournalTiming {
        elapsed_us: u64::from_le_bytes(row[8..16].try_into().ok()?),
        rows: u16::from_le_bytes(row[16..18].try_into().ok()?),
        cols: u16::from_le_bytes(row[18..20].try_into().ok()?),
    };
    (timing.rows > 0 && timing.cols > 0).then_some(timing)
}
#[derive(Debug)]
pub struct JournalTimingWriter {
    file: File,
    started: Instant,
    base: u64,
    next_offset: Option<u64>,
    #[cfg(test)]
    fail_next_seek: bool,
    #[cfg(test)]
    fail_next_write_after: Option<usize>,
}
impl JournalTimingWriter {
    pub fn create(path: &Path, next_sequence: u64) -> Result<Self, JournalError> {
        let sidecar = timing_path(path);
        let mut file = options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&sidecar)?;
        let metadata = file.metadata()?;
        if !regular(&metadata) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "invalid journal timing file",
            )
            .into());
        }
        let valid_header = if metadata.len() >= 8 {
            let mut header = [0u8; 8];
            file.read_exact(&mut header)?;
            &header == b"CSJT\x01\x00\x00\x00"
        } else {
            false
        };
        if !valid_header {
            // The repaired raw journal determines truth; rebuild truncated or corrupt sidecar headers.
            file.set_len(0)?;
            file.seek(SeekFrom::Start(0))?;
            file.write_all(b"CSJT\x01\x00\x00\x00")?;
            file.sync_data()?;
        }
        let base = next_sequence
            .checked_sub(1)
            .and_then(|s| read_timing(path, s))
            .map_or(0, |t| t.elapsed_us);
        // The repaired raw journal determines truth. Discard orphan timing rows.
        let initial_offset = position(next_sequence).ok_or_else(|| {
            std::io::Error::new(std::io::ErrorKind::InvalidInput, "timing range overflow")
        })?;
        file.set_len(initial_offset)?;
        file.seek(SeekFrom::Start(initial_offset))?;
        Ok(Self {
            file,
            started: Instant::now(),
            base,
            next_offset: Some(initial_offset),
            #[cfg(test)]
            fail_next_seek: false,
            #[cfg(test)]
            fail_next_write_after: None,
        })
    }
    fn seek_to(&mut self, offset: u64) -> std::io::Result<()> {
        #[cfg(test)]
        if self.fail_next_seek {
            self.fail_next_seek = false;
            return Err(std::io::Error::other("injected timing seek failure"));
        }
        self.file.seek(SeekFrom::Start(offset))?;
        Ok(())
    }
    fn write_row(&mut self, row: &[u8; 24]) -> std::io::Result<()> {
        #[cfg(test)]
        if let Some(partial) = self.fail_next_write_after.take() {
            let prefix = partial.min(row.len());
            if prefix > 0 {
                self.file.write_all(&row[..prefix])?;
            }
            return Err(std::io::Error::new(
                std::io::ErrorKind::StorageFull,
                "injected partial timing write failure",
            ));
        }
        self.file.write_all(row)
    }
    pub fn append(&mut self, sequence: u64, rows: u16, cols: u16) -> Result<(), JournalError> {
        let micros = u64::try_from(self.started.elapsed().as_micros()).unwrap_or(u64::MAX);
        let mut row = [0u8; 24];
        row[..8].copy_from_slice(&sequence.to_le_bytes());
        row[8..16].copy_from_slice(&self.base.saturating_add(micros).to_le_bytes());
        row[16..18].copy_from_slice(&rows.to_le_bytes());
        row[18..20].copy_from_slice(&cols.to_le_bytes());
        let crc = crc32fast::hash(&row[..20]);
        row[20..].copy_from_slice(&crc.to_le_bytes());
        let offset = position(sequence).ok_or_else(|| {
            std::io::Error::new(std::io::ErrorKind::InvalidInput, "timing range overflow")
        })?;
        let cached_offset = self.next_offset.take();
        if cached_offset != Some(offset) {
            self.seek_to(offset)?;
        }
        self.write_row(&row)?;
        self.next_offset = offset.checked_add(row.len() as u64);
        Ok(())
    }
    pub fn flush(&self) -> Result<(), JournalError> {
        self.file.sync_data()?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::{JournalTimingWriter, position, read_timing, timing_path};

    #[test]
    fn partial_write_and_seek_failures_invalidate_cursor_cache_before_retry()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let journal = directory.path().join("timing-recovery.csjr");
        let mut writer = JournalTimingWriter::create(&journal, 0)?;

        writer.append(0, 24, 80)?;
        assert_eq!(writer.next_offset, position(1));

        // 1) Inject a partial write (10 of 24 bytes) for sequence 1; OS cursor advances, cache must clear.
        writer.fail_next_write_after = Some(10);
        let error = writer.append(1, 30, 100);
        assert!(matches!(error, Err(crate::JournalError::Io(_))));
        assert_eq!(writer.next_offset, None);
        assert!(read_timing(&journal, 1).is_none());

        // Retrying the same sequence on the same writer must re-seek to exact record boundary.
        writer.append(1, 30, 100)?;
        writer.append(2, 40, 120)?;
        writer.flush()?;

        let t0 = read_timing(&journal, 0).ok_or("missing timing row 0")?;
        let t1 = read_timing(&journal, 1).ok_or("missing timing row 1")?;
        let t2 = read_timing(&journal, 2).ok_or("missing timing row 2")?;
        assert_eq!((t0.rows, t0.cols), (24, 80));
        assert_eq!((t1.rows, t1.cols), (30, 100));
        assert_eq!((t2.rows, t2.cols), (40, 120));
        assert_eq!(
            std::fs::metadata(timing_path(&journal))?.len(),
            position(3).ok_or("timing position 3 overflow")?
        );

        // 2) Inject a non-sequential seek failure; cache stays cleared and subsequent append still aligns.
        writer.fail_next_seek = true;
        assert!(writer.append(0, 25, 81).is_err());
        assert_eq!(writer.next_offset, None);

        writer.append(3, 50, 140)?;
        writer.flush()?;
        let t3 = read_timing(&journal, 3).ok_or("missing timing row 3")?;
        assert_eq!((t3.rows, t3.cols), (50, 140));
        assert_eq!(
            std::fs::metadata(timing_path(&journal))?.len(),
            position(4).ok_or("timing position 4 overflow")?
        );
        Ok(())
    }

    #[test]
    fn create_repairs_truncated_or_corrupt_sidecar_headers()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let journal = directory.path().join("truncated-timing.csjr");
        let sidecar = timing_path(&journal);

        // Truncated 3-byte header left behind by a crash during first write.
        std::fs::write(&sidecar, b"CSJ")?;
        let mut writer = JournalTimingWriter::create(&journal, 2)?;
        writer.append(2, 24, 80)?;
        writer.flush()?;
        assert!(read_timing(&journal, 0).is_none());
        let row2 = read_timing(&journal, 2).ok_or("missing repaired timing row 2")?;
        assert_eq!((row2.rows, row2.cols), (24, 80));

        // Corrupt 16-byte header should also be rebuilt cleanly instead of blocking startup.
        std::fs::write(&sidecar, b"NOT_A_VALID_HDR!")?;
        let mut writer = JournalTimingWriter::create(&journal, 1)?;
        writer.append(1, 30, 100)?;
        writer.flush()?;
        let row1 = read_timing(&journal, 1).ok_or("missing rebuilt timing row 1")?;
        assert_eq!((row1.rows, row1.cols), (30, 100));
        Ok(())
    }
}
