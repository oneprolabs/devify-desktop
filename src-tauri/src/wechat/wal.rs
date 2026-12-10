//! Limited WAL replay for decrypted databases.
//!
//! This intentionally implements only the *restricted* recovery path: frames are accepted
//! only when the frame salt matches the WAL header and the page HMAC verifies, and only the
//! prefix up to the last commit frame is applied. SQLite's rolling checksum chain is not
//! validated, so a replayed database may still miss the newest committed transaction. The
//! status string says so, and callers must not present this as a complete recovery.

use serde::Serialize;
use sha2::{Digest, Sha256};
use std::fs::File;
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::path::Path;

use super::crypto;

const WAL_HEADER_LEN: usize = 32;
const FRAME_HEADER_LEN: usize = 24;
const FRAME_LEN: usize = FRAME_HEADER_LEN + crypto::PAGE_SIZE;

#[derive(Serialize, Clone, Debug)]
pub struct WalOutcome {
    pub present: bool,
    pub frames_read: u64,
    pub frames_applied: u64,
    pub final_pages: Option<u64>,
    pub status: String,
    /// Always false for the restricted replay path.
    pub complete: bool,
}

impl WalOutcome {
    fn new(status: impl Into<String>) -> Self {
        WalOutcome {
            present: true,
            frames_read: 0,
            frames_applied: 0,
            final_pages: None,
            status: status.into(),
            complete: false,
        }
    }
}

fn be_u32(buf: &[u8], offset: usize) -> u32 {
    u32::from_be_bytes([
        buf[offset],
        buf[offset + 1],
        buf[offset + 2],
        buf[offset + 3],
    ])
}

fn fingerprint_frame(hash: &mut Sha256, frame: &[u8; FRAME_LEN]) {
    // The replay pass verifies the page HMAC; only the tag and untagged metadata need hashing here.
    hash.update(&frame[..FRAME_HEADER_LEN + crypto::SALT_LEN]);
    hash.update(&frame[FRAME_LEN - crypto::HMAC_LEN..]);
}

/// Replay into an already-decrypted temporary file. The caller must discard it on error.
pub fn apply(
    db: &mut File,
    wal_path: &Path,
    enc_key: &[u8],
    mac_key: &[u8],
) -> Result<WalOutcome, String> {
    let file = File::open(wal_path).map_err(|error| format!("无法打开 WAL：{error}"))?;
    let size = file
        .metadata()
        .map_err(|error| format!("无法读取 WAL 大小：{error}"))?
        .len();
    replay(db, BufReader::new(file), size, enc_key, mac_key)
}

fn replay(
    db: &mut File,
    mut reader: impl BufRead + Seek,
    size: u64,
    enc_key: &[u8],
    mac_key: &[u8],
) -> Result<WalOutcome, String> {
    // Freeze the scan extent so a growing WAL can't keep this read running indefinitely.
    let mut scan = reader.by_ref().take(size);
    let mut header = [0u8; WAL_HEADER_LEN];
    scan.read_exact(&mut header)
        .map_err(|error| format!("读取 WAL 头部失败：{error}"))?;
    let magic = be_u32(&header, 0);
    if magic != 0x377f_0682 && magic != 0x377f_0683 {
        return Err(format!("WAL magic 0x{magic:08x} 不受支持"));
    }
    let page_size = be_u32(&header, 8) as usize;
    if page_size != crypto::PAGE_SIZE {
        return Err(format!("WAL 页大小 {page_size} 不等于 4096，未重放"));
    }
    let wal_salt1 = be_u32(&header, 16);
    let wal_salt2 = be_u32(&header, 20);

    let mut frame = [0u8; FRAME_LEN];
    let mut fingerprint = Sha256::new();
    let mut frames_read = 0;
    let mut last_commit = None;
    let mut stop_reason: Option<String> = None;

    loop {
        if scan
            .fill_buf()
            .map_err(|error| format!("读取 WAL 失败：{error}"))?
            .is_empty()
        {
            break;
        }
        let (frame_header, page) = frame.split_at_mut(FRAME_HEADER_LEN);
        scan.read_exact(frame_header)
            .map_err(|error| format!("读取 WAL 帧头失败：{error}"))?;
        let pgno = be_u32(frame_header, 0);
        let db_size = be_u32(frame_header, 4);
        let salt1 = be_u32(frame_header, 8);
        let salt2 = be_u32(frame_header, 12);

        if salt1 != wal_salt1 || salt2 != wal_salt2 {
            stop_reason =
                Some("帧 salt 与 WAL 头不一致（疑似上一代残留帧），候选前缀到此结束".to_string());
            break;
        }
        if pgno == 0 {
            return Err("WAL 帧页码为 0，格式不合法".into());
        }
        scan.read_exact(page)
            .map_err(|error| format!("读取 WAL 第 {pgno} 页失败：{error}"))?;
        fingerprint_frame(&mut fingerprint, &frame);
        frames_read += 1;
        if db_size != 0 {
            last_commit = Some((frames_read, u64::from(db_size)));
        }
    }

    let expected = fingerprint.finalize();
    reader
        .rewind()
        .map_err(|error| format!("WAL 重读时定位失败：{error}"))?;
    let mut current_header = [0u8; WAL_HEADER_LEN];
    reader
        .read_exact(&mut current_header)
        .map_err(|error| format!("重读 WAL 头部失败：{error}"))?;
    if current_header != header {
        return Err("WAL 在读取期间发生变化。".into());
    }
    let mut replayed = Sha256::new();
    let (applied, final_pages) = last_commit.unwrap_or_default();
    for index in 0..frames_read {
        reader
            .read_exact(&mut frame)
            .map_err(|error| format!("重读 WAL 帧失败：{error}"))?;
        fingerprint_frame(&mut replayed, &frame);
        let pgno = be_u32(&frame, 0);
        let page = &frame[FRAME_HEADER_LEN..];
        if pgno == 0 || !crypto::verify_page(page, mac_key, pgno) {
            return Err(format!("WAL 第 {pgno} 页 HMAC 校验失败"));
        }
        if index >= applied {
            continue;
        }
        let offset = (u64::from(pgno) - 1) * crypto::PAGE_SIZE as u64;
        db.seek(SeekFrom::Start(offset))
            .map_err(|error| format!("重放 WAL 时定位失败：{error}"))?;
        let plain = crypto::decrypt_page(page, enc_key, pgno)
            .map_err(|error| format!("解密 WAL 帧失败：{error}"))?;
        db.write_all(&plain)
            .map_err(|error| format!("重放 WAL 时写入失败：{error}"))?;
    }
    if replayed.finalize() != expected {
        return Err("WAL 在读取期间发生变化。".into());
    }
    if applied == 0 {
        let mut outcome = WalOutcome::new(if frames_read == 0 {
            "WAL 中没有可重放的帧"
        } else {
            "WAL 中没有已提交帧，未重放任何内容"
        });
        outcome.frames_read = frames_read;
        return Ok(outcome);
    }

    let target = final_pages * crypto::PAGE_SIZE as u64;
    db.set_len(target)
        .map_err(|error| format!("重放 WAL 后调整解密库大小失败：{error}"))?;
    db.flush()
        .map_err(|error| format!("刷新 WAL 解密数据失败：{error}"))?;

    let mut outcome = WalOutcome::new(match stop_reason {
        Some(reason) => format!(
            "已回填 {applied} 帧（受限恢复；{reason}；未校验 WAL 校验和，可能缺少最新事务）"
        ),
        None => format!("已回填 {applied} 帧（受限恢复；未校验 WAL 校验和，可能缺少最新事务）"),
    });
    outcome.frames_read = frames_read;
    outcome.frames_applied = applied;
    outcome.final_pages = Some(final_pages);
    Ok(outcome)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    const KEY: [u8; crypto::KEY_LEN] = [0x42; crypto::KEY_LEN];
    const SALT: [u8; crypto::SALT_LEN] = [0x17; crypto::SALT_LEN];

    fn fixture(frames: &[(u32, u32)]) -> Vec<u8> {
        let mut wal = vec![0; WAL_HEADER_LEN];
        wal[..4].copy_from_slice(&0x377f_0682u32.to_be_bytes());
        wal[8..12].copy_from_slice(&(crypto::PAGE_SIZE as u32).to_be_bytes());
        for &(page, commit) in frames {
            let mut header = [0; FRAME_HEADER_LEN];
            header[..4].copy_from_slice(&page.to_be_bytes());
            header[4..8].copy_from_slice(&commit.to_be_bytes());
            wal.extend_from_slice(&header);
            wal.extend_from_slice(&crypto::authenticated_fixture_page(&KEY, &SALT, page));
        }
        wal
    }

    #[test]
    fn replay_uses_last_commit_within_observed_size() {
        let wal = fixture(&[(2, 2), (3, 3), (4, 0), (5, 5)]);
        let mac = crypto::derive_mac_key(&KEY, &SALT).unwrap();
        let mut db = tempfile::tempfile().unwrap();
        // Page 4 is uncommitted in this observation; page 5 arrived after the scan began.
        let observed_size = (WAL_HEADER_LEN + 3 * FRAME_LEN) as u64;
        let outcome = replay(&mut db, Cursor::new(wal), observed_size, &KEY, &mac).unwrap();
        assert_eq!((outcome.frames_read, outcome.frames_applied), (3, 2));
        assert_eq!(outcome.final_pages, Some(3));
        assert_eq!(db.metadata().unwrap().len(), 3 * crypto::PAGE_SIZE as u64);
    }

    #[test]
    fn uncommitted_frames_still_require_authentication() {
        let mut wal = fixture(&[(2, 2), (3, 0)]);
        *wal.last_mut().unwrap() ^= 1;
        let mac = crypto::derive_mac_key(&KEY, &SALT).unwrap();
        let size = wal.len() as u64;
        let mut db = tempfile::tempfile().unwrap();
        assert!(replay(&mut db, Cursor::new(wal), size, &KEY, &mac)
            .unwrap_err()
            .contains("HMAC"));
    }

    #[test]
    fn changed_wal_is_rejected_by_frame_fingerprint_or_page_authentication() {
        struct ChangingWal(Cursor<Vec<u8>>, usize);
        impl Read for ChangingWal {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                self.0.read(buf)
            }
        }
        impl Seek for ChangingWal {
            fn seek(&mut self, pos: SeekFrom) -> std::io::Result<u64> {
                if pos == SeekFrom::Start(0) {
                    self.0.get_mut()[self.1] ^= 1;
                }
                self.0.seek(pos)
            }
        }
        let wal = fixture(&[(2, 2)]);
        let mac = crypto::derive_mac_key(&KEY, &SALT).unwrap();
        let size = wal.len() as u64;
        for (offset, expected) in [
            (WAL_HEADER_LEN + 7, "WAL 在读取期间发生变化。"),
            (
                WAL_HEADER_LEN + FRAME_HEADER_LEN + crypto::SALT_LEN,
                "WAL 第 2 页 HMAC 校验失败",
            ),
        ] {
            let mut db = tempfile::tempfile().unwrap();
            let source = BufReader::new(ChangingWal(Cursor::new(wal.clone()), offset));
            assert_eq!(
                replay(&mut db, source, size, &KEY, &mac).unwrap_err(),
                expected
            );
        }
    }
}
