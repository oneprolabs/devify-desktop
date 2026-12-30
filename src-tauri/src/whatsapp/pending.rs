//! Bounded pending probes share a snapshot instead of reopening for each chat.
use super::*;
use crate::chat::backup_checks::Window;
use rusqlite::params;

pub(crate) struct Reader {
    db: SnapshotConnection,
    media: bool,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct Continuation {
    second: i64,
    id: i64,
    ties: usize,
}

#[derive(Debug)]
pub(crate) enum Probe {
    Checked(Option<i64>),
    More(Continuation),
}

impl Reader {
    pub fn open(data: &Path) -> Result<Self, String> {
        let db = open(data)?;
        let cols = columns(&db, "ZWAMESSAGE");
        require(&cols, &["ZMESSAGETYPE"], "ZWAMESSAGE")?;
        require(&cols, &["ZTEXT"], "ZWAMESSAGE")?;
        Ok(Self {
            db,
            media: cols.iter().any(|col| col == "ZMEDIAITEM"),
        })
    }

    pub fn probe(
        &self,
        name: &str,
        window: Window,
        now: i64,
        after: Option<Continuation>,
    ) -> Result<Probe, String> {
        let session: Option<i64> = self
            .db
            .query_row(
                "SELECT Z_PK FROM ZWACHATSESSION WHERE ZCONTACTJID = ?1 LIMIT 1",
                [name],
                |row| row.get(0),
            )
            .optional()
            .map_err(|e| e.to_string())?;
        let Some(session) = session else {
            return Ok(Probe::Checked(None));
        };
        let media = if self.media { "ZMEDIAITEM" } else { "NULL" };
        let time = format!("CAST(ZMESSAGEDATE + {CORE_DATA_EPOCH} AS INTEGER)");
        let second = "CAST(ZMESSAGEDATE AS INTEGER)";
        let mut sql = format!(
            "SELECT {time}, Z_PK, ZMESSAGETYPE, ZTEXT, {media}, {second}
            FROM ZWAMESSAGE WHERE ZCHATSESSION = ?1 AND ZMESSAGEDATE IS NOT NULL"
        );
        if let Some(since) = window.since(now) {
            sql.push_str(&format!(" AND {time} >= {since}"));
        }
        if let Some(until) = window.until {
            sql.push_str(&format!(" AND {time} < {until}"));
        }
        if after.is_some() {
            sql.push_str(&format!(
                " AND ({second} < ?3 OR ({second} = ?3 AND Z_PK < ?4))"
            ));
        }
        sql.push_str(&format!(" ORDER BY {second} DESC, Z_PK DESC LIMIT ?2"));
        // A raw Core Data row is not necessarily a backup message. Stop at the
        // first eligible newer row, or check one bounded same-second tie group.
        let budget = window
            .position
            .and_then(|pos| pos.boundary_count)
            .unwrap_or(0)
            .saturating_add(32)
            .clamp(32, 1001);
        let mut sql = self.db.prepare_cached(&sql).map_err(|e| e.to_string())?;
        let mut rows = match after {
            Some(after) => sql.query(params![session, budget, after.second, after.id]),
            None => sql.query(params![session, budget]),
        }
        .map_err(|e| e.to_string())?;
        let mut read = 0;
        let mut last = after;
        let mut ties = after.map_or(0, |resume| resume.ties);
        while let Some(row) = rows.next().map_err(|e| e.to_string())? {
            read += 1;
            let time: i64 = row.get(0).map_err(|e| e.to_string())?;
            let id: i64 = row.get(1).map_err(|e| e.to_string())?;
            let cursor = window.position;
            if cursor.is_some_and(|cursor| time < cursor.time) {
                return Ok(Probe::Checked(None));
            }
            let kind: Option<i64> = row.get(2).map_err(|e| e.to_string())?;
            let text: Option<String> = row.get(3).map_err(|e| e.to_string())?;
            let id_media: Option<i64> = row.get(4).map_err(|e| e.to_string())?;
            let eligible =
                !render_text(kind.unwrap_or(0), text.as_deref().unwrap_or_default(), None)
                    .is_empty()
                    || id_media.is_some_and(|id| media_info(&self.db, &[id]).contains_key(&id));
            if eligible {
                ties += 1;
                if cursor.is_none_or(|cursor| !cursor.covers_boundary((time, id), ties)) {
                    return Ok(Probe::Checked(Some(time)));
                }
            }
            last = Some(Continuation {
                second: row.get(5).map_err(|e| e.to_string())?,
                id,
                ties,
            });
        }
        if read == budget {
            if let Some(last) = last {
                return Ok(Probe::More(last));
            }
        }
        Ok(Probe::Checked(None))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn housekeeping_only_pages_resume_until_the_first_eligible_row() {
        let fixture = crate::runtime_tests::WhatsappBackupFixture::new();
        let now = 1_800_000_000;
        fixture.message(1, now, "eligible synthetic message");
        for id in 2..=100 {
            fixture.message(id, now, "\u{2003}");
        }
        let reader = Reader::open(&fixture.data).unwrap();
        let window = Window::new(None, None, None);
        let mut after = None;
        for _ in 0..3 {
            let Probe::More(next) = reader.probe("chat@g.us", window, now, after).unwrap() else {
                panic!("housekeeping is not a pending chat message");
            };
            after = Some(next);
        }
        assert!(
            matches!(reader.probe("chat@g.us", window, now, after).unwrap(), Probe::Checked(Some(time)) if time == now)
        );
    }
}
