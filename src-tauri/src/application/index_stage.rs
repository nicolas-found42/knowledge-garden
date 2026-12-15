use super::*;
use std::os::unix::ffi::{OsStrExt, OsStringExt};

/// A private scratch database holds only the ordered inventory. The resumable
/// generation and its cursor remain in the collection index. BLOB paths retain
/// non-UTF-8 names for the legacy reader and compare in byte order.
pub(super) struct PageInventory {
    db: Connection,
    count: usize,
}

impl PageInventory {
    pub(super) fn scan(app: &Application) -> Result<Self> {
        let mut db = Connection::open("")?;
        db.execute_batch(
            "PRAGMA cache_size=-1024; PRAGMA temp_store=FILE;
             CREATE TABLE candidates(path BLOB PRIMARY KEY, page_id TEXT NOT NULL) WITHOUT ROWID;
             CREATE INDEX by_identity ON candidates(page_id);
             CREATE TABLE ordered_pages(ordinal INTEGER PRIMARY KEY, path BLOB NOT NULL);",
        )?;
        let tx = db.transaction()?;
        {
            let mut insert = tx.prepare("INSERT INTO candidates VALUES (?1, ?2)")?;
            // Recovery can reopen a collection after controlled shutdown.
            // Only extraction and provider work require a running helper pool.
            app.visit_knowledge_candidates(|path| {
                if let Ok(header) = read_knowledge_header(&path) {
                    insert.execute(params![path.as_os_str().as_bytes(), header.page_id])?;
                }
                Ok(())
            })?;
        }
        let count = tx.execute(
            "INSERT INTO ordered_pages(path) SELECT path FROM candidates
             WHERE page_id NOT IN (SELECT page_id FROM candidates GROUP BY page_id HAVING count(*)>1)
             ORDER BY path", [],
        )?;
        tx.commit()?;
        Ok(Self { db, count })
    }

    pub(super) fn len(&self) -> usize {
        self.count
    }

    fn get(&self, index: usize) -> Result<Option<PathBuf>> {
        let mut statement = self
            .db
            .prepare_cached("SELECT path FROM ordered_pages WHERE ordinal=?1")?;
        if index >= self.count {
            return Ok(None);
        }
        let ordinal = i64::try_from(index + 1)
            .map_err(|_| GardenError::Invalid("Page inventory is too large.".into()))?;
        let bytes: Option<Vec<u8>> = statement
            .query_row([ordinal], |row| row.get(0))
            .optional()?;
        Ok(bytes.map(|bytes| PathBuf::from(std::ffi::OsString::from_vec(bytes))))
    }

    pub(super) fn iter(&self) -> impl Iterator<Item = Result<PathBuf>> + '_ {
        (0..self.count).map(|index| {
            self.get(index)?.ok_or_else(|| {
                GardenError::Invalid("Page inventory changed during rebuild.".into())
            })
        })
    }
}

const PAGE_LOOKUP_VERSION: &[u8] = b"page-lookup-v1";
const PAGE_LOOKUP_BATCH: usize = 128;

fn add_field(digest: &mut Sha256, value: &str) {
    digest.update((value.len() as u64).to_be_bytes());
    digest.update(value.as_bytes());
}

fn lookup_digest(paths: &PageInventory) -> Result<Option<String>> {
    let mut digest = Sha256::new();
    digest.update(PAGE_LOOKUP_VERSION);
    for path in paths.iter() {
        let path = &path?;
        let Some(path_text) = path.to_str() else {
            return Ok(None);
        };
        let header = read_knowledge_header(path)?;
        add_field(&mut digest, path_text);
        add_field(&mut digest, &header.page_id);
    }
    Ok(Some(hex::encode(digest.finalize())))
}

fn staged_prefix_matches(
    index: &Connection,
    generation: &str,
    paths: &PageInventory,
    cursor: usize,
) -> Result<bool> {
    let mut statement = index.prepare(
        "SELECT path,page_id FROM rebuild_page_lookup_stage WHERE generation=?1 ORDER BY path",
    )?;
    let mut rows = statement.query([generation])?;
    for path in paths.iter().take(cursor) {
        let path = &path?;
        let Some(row) = rows.next()? else {
            return Ok(false);
        };
        let (Ok(stored_path), Ok(stored_id)) = (row.get::<_, String>(0), row.get::<_, String>(1))
        else {
            return Ok(false);
        };
        let Some(path_text) = path.to_str() else {
            return Ok(false);
        };
        if stored_path != path_text || stored_id != read_knowledge_header(path)?.page_id {
            return Ok(false);
        }
    }
    Ok(rows.next()?.is_none())
}

impl Application {
    pub(super) fn prepare_page_lookup_stage(
        &mut self,
        paths: &PageInventory,
    ) -> Result<Option<String>> {
        let Some(digest) = lookup_digest(paths)? else {
            return Ok(None);
        };
        self.index.execute_batch(
            "CREATE TABLE IF NOT EXISTS rebuild_page_lookup_stage (
                generation TEXT NOT NULL, path TEXT NOT NULL, page_id TEXT NOT NULL,
                PRIMARY KEY(generation,path)
            ) WITHOUT ROWID;
            CREATE TABLE IF NOT EXISTS rebuild_page_lookup_progress (
                singleton INTEGER PRIMARY KEY CHECK(singleton=1), digest TEXT NOT NULL,
                generation TEXT NOT NULL, cursor INTEGER NOT NULL, complete INTEGER NOT NULL
            );",
        )?;
        let stored: Option<(Option<String>, Option<String>, Option<i64>)> = self.index.query_row(
            "SELECT digest,generation,cursor FROM rebuild_page_lookup_progress WHERE singleton=1", [],
            |row| Ok((row.get(0).ok(), row.get(1).ok(), row.get(2).ok())),
        ).optional()?;
        let reusable = if let Some((Some(stored_digest), Some(generation), Some(cursor))) = stored {
            if stored_digest == digest {
                if let Ok(cursor) = usize::try_from(cursor) {
                    if cursor <= paths.len()
                        && staged_prefix_matches(&self.index, &generation, paths, cursor)?
                    {
                        Some((generation, cursor))
                    } else {
                        None
                    }
                } else {
                    None
                }
            } else {
                None
            }
        } else {
            None
        };
        let (generation, mut cursor) = if let Some(reusable) = reusable {
            reusable
        } else {
            let generation = Uuid::new_v4().to_string();
            self.index.execute(
                "INSERT INTO rebuild_page_lookup_progress(singleton,digest,generation,cursor,complete) VALUES(1,?1,?2,0,0) ON CONFLICT(singleton) DO UPDATE SET digest=excluded.digest,generation=excluded.generation,cursor=0,complete=0",
                params![digest, generation],
            )?;
            (generation, 0)
        };
        let mut finished = false;
        while !finished {
            #[cfg(test)]
            let previous_cursor = cursor;
            #[cfg(test)]
            let limit = if self.interrupt_page_lookup_after_batch {
                1
            } else {
                PAGE_LOOKUP_BATCH
            };
            #[cfg(not(test))]
            let limit = PAGE_LOOKUP_BATCH;
            let transaction = self.index.unchecked_transaction()?;
            for _ in 0..limit {
                let mut pruned = transaction.execute(
                    "DELETE FROM rebuild_page_lookup_stage WHERE (generation,path) = (SELECT generation,path FROM rebuild_page_lookup_stage WHERE generation < ?1 ORDER BY generation,path LIMIT 1)",
                    [&generation],
                )?;
                if pruned == 0 {
                    pruned = transaction.execute(
                        "DELETE FROM rebuild_page_lookup_stage WHERE (generation,path) = (SELECT generation,path FROM rebuild_page_lookup_stage WHERE generation > ?1 ORDER BY generation,path LIMIT 1)",
                        [&generation],
                    )?;
                }
                if pruned != 0 {
                    continue;
                }
                let Some(ref path) = paths.get(cursor)? else {
                    finished = true;
                    break;
                };
                let path_text = path
                    .to_str()
                    .expect("non-UTF-8 paths use the existing lookup");
                let header = read_knowledge_header(path)?;
                transaction.execute(
                    "INSERT INTO rebuild_page_lookup_stage(generation,path,page_id) VALUES(?1,?2,?3)",
                    params![generation, path_text, header.page_id],
                )?;
                cursor += 1;
            }
            transaction.execute(
                "UPDATE rebuild_page_lookup_progress SET cursor=?1,complete=0 WHERE singleton=1 AND generation=?2",
                params![i64::try_from(cursor).map_err(|_| GardenError::Invalid("Page lookup is too large.".into()))?, generation],
            )?;
            transaction.commit()?;
            #[cfg(test)]
            if self.interrupt_page_lookup_after_batch && cursor > previous_cursor {
                self.interrupt_page_lookup_after_batch = false;
                return Err(GardenError::Invalid(
                    "Page lookup preparation interrupted for testing.".into(),
                ));
            }
        }
        let current_paths = PageInventory::scan(self)?;
        if lookup_digest(&current_paths)?.as_deref() != Some(digest.as_str())
            || !staged_prefix_matches(&self.index, &generation, paths, paths.len())?
        {
            return Err(GardenError::Invalid(
                "Page identities changed during lookup preparation; retry reconciliation.".into(),
            ));
        }
        self.index.execute(
            "UPDATE rebuild_page_lookup_progress SET complete=1 WHERE singleton=1 AND generation=?1 AND digest=?2",
            params![generation, digest],
        )?;
        Ok(Some(generation))
    }
}
