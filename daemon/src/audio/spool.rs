//! Recordings in progress, on disk.

use std::fs::File;
use std::io::{Seek, SeekFrom, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

use transcriber_core::session::SessionId;

use super::codec;

pub fn path(dir: &Path, session: SessionId) -> PathBuf {
    dir.join(format!("{session}.wav"))
}

/// Recordings from sessions before `session`, oldest first.
pub fn leftovers(dir: &Path, session: SessionId) -> Vec<(SessionId, PathBuf)> {
    let mut found: Vec<(SessionId, PathBuf)> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .filter_map(|e| {
            let path = e.ok()?.path();
            let id = path.file_name()?.to_str()?.strip_suffix(".wav")?.parse().ok()?;
            (id < session).then_some((id, path))
        })
        .collect();
    found.sort();
    found
}

/// A WAV file that is complete up to the last write at any moment, except
/// that its header doesn't know the length until `finish`.
pub struct Spool {
    file:    File,
    rate:    u32,
    samples: usize,
}

impl Spool {
    pub fn create(path: &Path, rate: u32) -> std::io::Result<Self> {
        let mut file = std::fs::OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(path)?;
        file.write_all(&codec::wav_header(0, rate))?;
        Ok(Self { file, rate, samples: 0 })
    }

    pub fn write(&mut self, samples: &[i16]) -> std::io::Result<()> {
        self.file.write_all(&codec::pcm_bytes(samples))?;
        self.samples += samples.len();
        Ok(())
    }

    pub fn finish(mut self) -> std::io::Result<()> {
        self.file.seek(SeekFrom::Start(0))?;
        self.file.write_all(&codec::wav_header(self.samples, self.rate))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn readable_at_every_moment() {
        let dir = tempfile::tempdir().unwrap();
        let file = path(dir.path(), 7);
        let mut spool = Spool::create(&file, 16_000).unwrap();
        spool.write(&[1, 2, 3]).unwrap();
        assert_eq!(codec::decode(&std::fs::read(&file).unwrap()).unwrap().0, [1, 2, 3], "before finishing");
        spool.write(&[4]).unwrap();
        spool.finish().unwrap();
        assert_eq!(std::fs::read(&file).unwrap(), codec::encode_wav(&[1, 2, 3, 4], 16_000));
        assert_eq!(std::fs::metadata(&file).unwrap().permissions().mode() & 0o777, 0o600);
    }

    #[test]
    fn only_earlier_sessions_are_left_over() {
        let dir = tempfile::tempdir().unwrap();
        for name in ["5.wav", "12.wav", "20.wav", "notes.txt"] {
            std::fs::write(dir.path().join(name), "").unwrap();
        }
        let ids: Vec<_> = leftovers(dir.path(), 20).into_iter().map(|(id, _)| id).collect();
        assert_eq!(ids, [5, 12]);
    }
}
