//! Beads database dumps (mf-8i1.1): the Beads box's nightly logical dump of each database goes
//! through mf's API into the data root (`beads/<repo>.sql.gz`), so every signed backup tarball
//! carries it to B2 with the same signing and retention as mf's other state. A dump is one
//! compressed SQL file made by `dolt dump`; `deploy/restore-beads.sh` loads it into a fresh
//! Dolt server and serves it with `bd serve`.

use crate::base::Error;
use crate::config::Root;
use flate2::read::MultiGzDecoder;
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::io::{Read, Write};
use std::path::PathBuf;

/// The directory under the data root that holds the newest dump of each Beads database.
pub const DIR: &str = "beads";
/// A dump may decompress to at most this many times its compressed size, and never more than
/// `MAX_SQL_BYTES`: a few MiB of gzip can otherwise expand to many GiB and pin a server thread
/// (a decompression bomb). A real SQL dump compresses only a few times to a few dozen.
pub const MAX_SQL_RATIO: u64 = 256;
/// The absolute cap on a dump's decompressed SQL, regardless of its compressed size.
pub const MAX_SQL_BYTES: u64 = 8 << 30;

/// What a stored dump is, as the upload endpoint answers.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct DumpInfo {
    pub repo: String,
    /// The dump's key under the data root, `beads/<repo>.sql.gz`.
    pub path: String,
    /// Compressed size in bytes.
    pub bytes: u64,
    /// The SQL it decompresses to, in bytes.
    pub sql_bytes: u64,
    /// sha256 of the compressed bytes, as stored.
    pub sha256: String,
}

pub fn dir(root: &Root) -> PathBuf {
    root.dir.join(DIR)
}

pub fn dump_path(root: &Root, repo: &str) -> PathBuf {
    dir(root).join(format!("{repo}.sql.gz"))
}

/// Stores one gzip-compressed SQL dump for `repo`, replacing the previous one only after the new
/// body is complete, within `max` compressed bytes, and decompresses as gzip. The write is
/// streamed to a temporary file beside the destination and renamed into place at the end, so a
/// failed or truncated upload leaves the last good dump alone.
pub fn store(root: &Root, repo: &str, body: &mut dyn Read, max: u64) -> Result<DumpInfo, Error> {
    let dir = dir(root);
    std::fs::create_dir_all(&dir)?;
    let mut tmp = tempfile::NamedTempFile::new_in(&dir)?;
    let mut hash = Sha256::new();
    let mut bytes = 0u64;
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = body.read(&mut buf)?;
        if n == 0 {
            break;
        }
        bytes += n as u64;
        if bytes > max {
            return Err(Error::TooLarge(format!(
                "beads dump is over the largest accepted size ({max} bytes, [serve] max_push_mib)"
            )));
        }
        hash.update(&buf[..n]);
        tmp.write_all(&buf[..n])?;
    }
    tmp.flush()?;
    // Validate it really is gzip before replacing a good dump: a truncated or mislabelled upload
    // must not become the copy the next backup carries. Stop at the decompressed cap, so a
    // high-ratio body can't pin this thread expanding it to many GiB.
    let mut decoder = MultiGzDecoder::new(std::fs::File::open(tmp.path())?);
    let sql_limit = bytes.saturating_mul(MAX_SQL_RATIO).min(MAX_SQL_BYTES);
    let mut sql_bytes = 0u64;
    loop {
        let n = match decoder.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) => return Err(Error::BadRequest(format!("beads dump is not a valid gzip file: {e}"))),
        };
        sql_bytes += n as u64;
        if sql_bytes > sql_limit {
            return Err(Error::BadRequest(format!(
                "beads dump expands past {sql_limit} bytes ({bytes} compressed: at most {MAX_SQL_RATIO}x and {MAX_SQL_BYTES} bytes)"
            )));
        }
    }
    let dest = dump_path(root, repo);
    tmp.persist(&dest).map_err(|e| Error::Internal(anyhow::anyhow!("storing {}: {}", dest.display(), e.error)))?;
    Ok(DumpInfo {
        repo: repo.to_string(),
        path: format!("{DIR}/{repo}.sql.gz"),
        bytes,
        sql_bytes,
        sha256: hex::encode(hash.finalize()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::write::GzEncoder;
    use flate2::Compression;

    fn gzip(body: &[u8]) -> Vec<u8> {
        let mut enc = GzEncoder::new(Vec::new(), Compression::default());
        enc.write_all(body).unwrap();
        enc.finish().unwrap()
    }

    #[test]
    fn a_dump_is_stored_atomically_with_its_sizes_and_sha256() {
        let d = tempfile::tempdir().unwrap();
        let root = Root::new(d.path().join("root"));
        root.ensure().unwrap();
        let sql = b"CREATE DATABASE IF NOT EXISTS `r`; USE `r`;\nCREATE TABLE issues (id int);\nINSERT INTO issues VALUES (1);\n";
        let gz = gzip(sql);
        let info = store(&root, "r", &mut gz.as_slice(), 1 << 20).unwrap();
        assert_eq!(info.repo, "r");
        assert_eq!(info.path, "beads/r.sql.gz");
        assert_eq!(info.bytes, gz.len() as u64);
        assert_eq!(info.sql_bytes, sql.len() as u64);
        assert_eq!(info.sha256, hex::encode(Sha256::digest(&gz)));
        assert_eq!(std::fs::read(dump_path(&root, "r")).unwrap(), gz);
        assert!(!std::fs::read_dir(dir(&root)).unwrap().flatten().any(|e| e.file_name().to_string_lossy().contains("tmp")));
    }

    #[test]
    fn an_invalid_or_oversized_upload_leaves_the_last_good_dump_in_place() {
        let d = tempfile::tempdir().unwrap();
        let root = Root::new(d.path().join("root"));
        root.ensure().unwrap();
        let good = gzip(b"old good dump");
        store(&root, "r", &mut good.as_slice(), 1 << 20).unwrap();
        let e = store(&root, "r", &mut b"not gzip at all".as_slice(), 1 << 20).unwrap_err();
        assert!(matches!(&e, Error::BadRequest(m) if m.contains("gzip")), "{e:?}");
        assert_eq!(std::fs::read(dump_path(&root, "r")).unwrap(), good, "bad upload kept old dump");
        let big = gzip(&vec![b'x'; 4096]);
        let e = store(&root, "r", &mut big.as_slice(), 10).unwrap_err();
        assert!(matches!(&e, Error::TooLarge(_)), "{e:?}");
        assert_eq!(std::fs::read(dump_path(&root, "r")).unwrap(), good, "too-large upload kept old dump");
        let e = store(&root, "r", &mut gzip(b"valid new dump").as_slice(), 0).unwrap_err();
        assert!(matches!(&e, Error::TooLarge(_)), "zero max accepts nothing: {e:?}");
        // A small gzip that expands past the decompressed cap is refused without expanding it
        // all, and leaves the last good dump alone (mf-8i1.1 review: decompression bomb).
        let bomb = gzip(&vec![b'0'; 1 << 20]);
        assert!(bomb.len() < 1 << 14, "the test body really is high ratio: {} bytes", bomb.len());
        let e = store(&root, "r", &mut bomb.as_slice(), 1 << 20).unwrap_err();
        assert!(matches!(&e, Error::BadRequest(m) if m.contains("expands")), "{e:?}");
        assert_eq!(std::fs::read(dump_path(&root, "r")).unwrap(), good, "a bomb kept the last good dump");
    }
}
