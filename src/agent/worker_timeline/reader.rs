//! Incremental journal reader.

use super::*;

// Reader
// ---------------------------------------------------------------------------

/// Source identity and position in the journal: the file identity (device and
/// inode, hashed), its length and the last `seq` processed. Stored next to the
/// summary cache so a stale cache is provably stale.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceStamp {
    /// Hashed device+inode of `timeline.jsonl`; changes when the file is replaced.
    #[serde(default)]
    pub ident: u64,
    #[serde(default)]
    pub file_len: u64,
    #[serde(default)]
    pub last_seq: u64,
}

/// Stable identity of one journal file (device and inode on Unix).
pub(super) fn ident_of(meta: &fs::Metadata) -> u64 {
    let (device, inode) = file_identity(meta);
    // FNV-1a over the pair: stable, and a replacement file changes it.
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    for byte in device.to_le_bytes().into_iter().chain(inode.to_le_bytes()) {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

/// Result of one incremental read.
#[derive(Debug, Default)]
pub struct Poll {
    /// Complete lines, in file order.
    pub lines: Vec<TimelineLine>,
    /// The file was replaced or truncated: the cache was cleared and the read
    /// restarted from the beginning.
    pub reset: bool,
    /// Lines skipped in this poll (bad JSON or unknown version).
    pub skipped: u64,
}

/// Incremental reader with a saved offset (design §1.4).
///
/// Reads only new bytes, returns only newline-terminated records (a half
/// line stays on disk for the next poll), skips bad lines and unknown schema
/// versions, and restarts from byte 0 when the file is truncated or replaced.
pub struct TimelineReader {
    pub(super) path: PathBuf,
    pub(super) identity: Option<(u64, u64)>,
    pub(super) offset: u64,
    pub(super) stamp: SourceStamp,
    pub(super) skipped: u64,
    pub(super) unknown_version: u64,
}

/// Bytes read per poll; the rest arrives on the next poll.
pub(super) const READ_CHUNK: u64 = 1 << 20;

impl TimelineReader {
    /// Reader for a worker directory's journal.
    pub fn new(dir: &Path) -> Self {
        Self {
            path: dir.join(FILE),
            identity: None,
            offset: 0,
            stamp: SourceStamp::default(),
            skipped: 0,
            unknown_version: 0,
        }
    }

    /// Current position after the last poll.
    pub fn stamp(&self) -> SourceStamp {
        self.stamp
    }

    /// Total skipped lines since construction.
    pub fn skipped(&self) -> u64 {
        self.skipped
    }

    /// Skipped lines that carried a schema version this reader does not know.
    pub fn unknown_version(&self) -> u64 {
        self.unknown_version
    }

    /// Read what has been appended since the previous poll.
    pub fn poll(&mut self) -> Poll {
        let mut poll = Poll::default();
        let Ok(meta) = fs::metadata(&self.path) else {
            // A missing file is not an error: nothing has been written yet.
            return poll;
        };
        let identity = file_identity(&meta);
        if self.identity.is_some_and(|known| known != identity) || meta.len() < self.offset {
            self.offset = 0;
            self.stamp = SourceStamp::default();
            poll.reset = true;
        }
        self.identity = Some(identity);
        self.stamp.ident = ident_of(&meta);
        if meta.len() <= self.offset {
            self.stamp.file_len = meta.len();
            return poll;
        }
        let Ok(mut file) = File::open(&self.path) else {
            return poll;
        };
        if file.seek(SeekFrom::Start(self.offset)).is_err() {
            return poll;
        }
        let mut buf = Vec::new();
        if file.take(READ_CHUNK).read_to_end(&mut buf).is_err() {
            return poll;
        }
        let Some(end) = buf.iter().rposition(|b| *b == b'\n') else {
            // Only a half line so far: leave it for the next poll.
            self.stamp.file_len = meta.len();
            return poll;
        };
        for raw in buf[..end].split(|b| *b == b'\n') {
            if raw.is_empty() {
                continue;
            }
            match serde_json::from_slice::<TimelineLine>(raw) {
                Ok(line) if line.v == VERSION => {
                    self.stamp.last_seq = self.stamp.last_seq.max(line.seq);
                    poll.lines.push(line);
                }
                Ok(_) => {
                    self.skipped += 1;
                    self.unknown_version += 1;
                    poll.skipped += 1;
                }
                Err(_) => {
                    self.skipped += 1;
                    poll.skipped += 1;
                }
            }
        }
        self.offset += (end + 1) as u64;
        self.stamp.file_len = meta.len();
        poll
    }

    /// Read from the beginning in one call (fresh reader, nothing cached).
    pub fn read_all(dir: &Path) -> Poll {
        let mut reader = Self::new(dir);
        let mut poll = reader.poll();
        // A journal larger than one chunk is read in bounded steps.
        while reader.offset < reader.stamp.file_len {
            let next = reader.poll();
            if next.lines.is_empty() && next.skipped == 0 {
                break;
            }
            poll.lines.extend(next.lines);
            poll.skipped += next.skipped;
        }
        poll
    }
}

pub(super) fn file_identity(meta: &fs::Metadata) -> (u64, u64) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        (meta.dev(), meta.ino())
    }
    #[cfg(not(unix))]
    {
        (0, meta.len())
    }
}

/// Every parseable line of a worker directory, in file order.
pub fn read_lines(dir: &Path) -> Vec<TimelineLine> {
    TimelineReader::read_all(dir).lines
}
