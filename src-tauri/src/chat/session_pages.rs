//! A page token freezes the roster, not the message database. Fresh previews can
//! move between pages without shifting the continuation or hiding a session.
use crate::{settings::UploadOwner, wechat::query::SessionItem};
use std::{
    collections::{HashSet, VecDeque},
    path::PathBuf,
    sync::Mutex,
};

pub(crate) const EXPIRED: &str = "SESSION_PAGE_EXPIRED: 会话列表已更新，请刷新后继续。";

struct Roster {
    data: PathBuf,
    owner: UploadOwner,
    token: String,
    revision: (u64, u64),
    rows: Vec<SessionItem>,
}

static ROSTERS: Mutex<VecDeque<Roster>> = Mutex::new(VecDeque::new());

pub(crate) fn page(
    data: PathBuf,
    owner: UploadOwner,
    token: String,
    revision: (u64, u64),
    offset: usize,
    limit: usize,
    read: impl FnOnce() -> Result<Vec<SessionItem>, String>,
) -> Result<Vec<SessionItem>, String> {
    if token.len() != 36 || !token.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-') {
        return Err(EXPIRED.into());
    }
    let matches = |entry: &Roster| {
        entry.token == token
            && entry.data == data
            && entry.owner == owner
            && entry.revision == revision
    };
    if offset > 0 {
        let mut rosters = ROSTERS.lock().map_err(|_| EXPIRED)?;
        let index = rosters.iter().position(matches).ok_or(EXPIRED)?;
        let roster = rosters.remove(index).ok_or(EXPIRED)?;
        let rows = slice(&roster.rows, offset, limit);
        rosters.push_front(roster);
        return Ok(rows);
    }
    let mut rows = read()?;
    rows.sort_by(|a, b| {
        b.last_time
            .cmp(&a.last_time)
            .then_with(|| a.username.cmp(&b.username))
    });
    let mut seen = HashSet::with_capacity(rows.len());
    rows.retain(|row| seen.insert(row.username.clone()));
    let first = slice(&rows, 0, limit);
    let mut rosters = ROSTERS.lock().map_err(|_| EXPIRED)?;
    rosters.retain(|entry| !matches(entry));
    rosters.push_front(Roster {
        data,
        owner,
        token,
        revision,
        rows,
    });
    // Bound simultaneous snapshots, not conversations in any snapshot.
    rosters.truncate(40);
    Ok(first)
}

fn slice(rows: &[SessionItem], offset: usize, limit: usize) -> Vec<SessionItem> {
    rows[offset.min(rows.len())..offset.saturating_add(limit.clamp(1, 100)).min(rows.len())]
        .to_vec()
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::Connection;

    #[test]
    fn both_rosters_keep_the_tail_when_activity_moves_across_pages() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("session")).unwrap();
        let wx = Connection::open(dir.path().join("session/session.db")).unwrap();
        wx.execute_batch("CREATE TABLE Session(username TEXT PRIMARY KEY, last_timestamp INTEGER, display_name TEXT);").unwrap();
        let wa_path = dir.path().join("synthetic-wa.sqlite");
        let wa = Connection::open(&wa_path).unwrap();
        wa.execute_batch("CREATE TABLE ZWACHATSESSION(Z_PK INTEGER PRIMARY KEY,ZCONTACTJID TEXT,ZLASTMESSAGEDATE REAL,ZPARTNERNAME TEXT);").unwrap();
        let old_db = std::env::var_os("WECHATIFY_WHATSAPP_DB");
        std::env::set_var("WECHATIFY_WHATSAPP_DB", &wa_path);
        struct Restore(Option<std::ffi::OsString>);
        impl Drop for Restore {
            fn drop(&mut self) {
                if let Some(old) = &self.0 {
                    std::env::set_var("WECHATIFY_WHATSAPP_DB", old);
                } else {
                    std::env::remove_var("WECHATIFY_WHATSAPP_DB");
                }
            }
        }
        let _restore = Restore(old_db);
        for count in [999, 1000, 1001, 3000, 5000, 10000, 30000] {
            wx.execute("DELETE FROM Session", []).unwrap();
            wa.execute("DELETE FROM ZWACHATSESSION", []).unwrap();
            wx.execute("WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<?1) INSERT INTO Session SELECT printf('wx%05d',i), ?1-i, 'Synthetic' FROM n", [count]).unwrap();
            wa.execute("WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<?1) INSERT INTO ZWACHATSESSION SELECT i,printf('%05d@s.whatsapp.net',i), ?1-i, 'Synthetic' FROM n", [count]).unwrap();
            for whatsapp in [false, true] {
                let owner = UploadOwner {
                    account_id: if whatsapp {
                        "12345678@s.whatsapp.net"
                    } else {
                        "wx_local"
                    }
                    .into(),
                    base_url: "http://localhost".into(),
                    space_id: "test".into(),
                    user_id: 1,
                    device_id: "test".into(),
                };
                let token = "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee".to_string();
                let load = || {
                    if whatsapp {
                        crate::whatsapp::session_catalog(dir.path())
                    } else {
                        crate::wechat::query::session_catalog(dir.path())
                    }
                };
                let baseline: Vec<_> = load()
                    .unwrap()
                    .into_iter()
                    .map(|row| row.username)
                    .collect();
                let run = |owner: UploadOwner, revision, offset| {
                    page(
                        dir.path().to_owned(),
                        owner,
                        token.clone(),
                        (revision, 0),
                        offset,
                        100,
                        load,
                    )
                };
                let first = run(owner.clone(), 1, 0).unwrap();
                let mut seen: Vec<_> = first.into_iter().map(|row| row.username).collect();
                // The last unloaded session jumps to the front of a live list.
                if whatsapp {
                    wa.execute(
                        "UPDATE ZWACHATSESSION SET ZLASTMESSAGEDATE=999999 WHERE Z_PK=?1",
                        [count],
                    )
                    .unwrap();
                } else {
                    wx.execute(
                        "UPDATE Session SET last_timestamp=999999 WHERE username=?1",
                        [baseline.last().unwrap()],
                    )
                    .unwrap();
                }
                for offset in (100..=count as usize).step_by(100) {
                    seen.extend(
                        run(owner.clone(), 1, offset)
                            .unwrap()
                            .into_iter()
                            .map(|row| row.username),
                    );
                }
                assert_eq!(seen, baseline);
                assert_eq!(seen.len(), count as usize);
                assert!(run(owner.clone(), 2, 100).is_err());
                assert!(run(
                    UploadOwner {
                        space_id: "other".into(),
                        ..owner
                    },
                    1,
                    100
                )
                .is_err());
            }
        }
    }
}
