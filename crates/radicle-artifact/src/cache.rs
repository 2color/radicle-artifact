//! SQLite cache for the artifact [`Release`] COB.
//!
//! Reads of the `Release` COB otherwise re-materialize it from every action in
//! git storage on every call. This module stores each materialized `Release` as a JSON blob
//! plus a normalized `locations` index, so steady-state reads become SQLite
//! queries with, at most, a cheap git-ref walk to check freshness (see the
//! `Releases` read paths in the crate root).
//!
//! The cache mirrors heartwood's issue/patch caches (`radicle::cob::cache`) but
//! is owned here, with its own database file and migrations. Because reads
//! populate the cache lazily (a stale entry is re-materialized on read), the handle is
//! always writable; there is no read-only variant. Freshness is validated on
//! read against the COB's tip refs rather than via a git-fetch hook (which this
//! crate has no access to).

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::Arc;
use std::time::Duration;

use radicle::git::Oid;
use radicle::identity::Did;
use radicle::prelude::RepoId;
use sqlite as sql;
use url::Url;

use crate::{Cid, Release, ReleaseId};

/// How long to wait for the database lock before failing.
const DB_TIMEOUT: Duration = Duration::from_secs(6);

/// Filename of the cache database within a node's COBs directory. An internal
/// detail of this module; callers resolve the full path via [`db_path`] rather
/// than hardcoding the name.
const DB_FILE: &str = "artifacts.db";

/// Ordered database migrations. Each entry is applied once, in order, bumping
/// `PRAGMA user_version`.
///
/// Migrations must stay compatible with older binaries sharing this file
/// (radicle-httpd, radicle-desktop, older CLIs): add tables, columns or
/// indexes, never change or drop what old queries use. Older binaries ignore a
/// newer `user_version`, so a breaking change would give them wrong results.
/// A breaking change gets a new [`DB_FILE`] name instead, since the cache is
/// rebuildable from git.
const MIGRATIONS: &[&str] = &[
    include_str!("cache/migrations/1.sql"),
    include_str!("cache/migrations/2.sql"),
    include_str!("cache/migrations/3.sql"),
];

/// A cache error.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// An error from the underlying SQLite database.
    #[error("sqlite: {0}")]
    Sql(#[from] sql::Error),
    /// A cached blob failed to (de)serialize.
    #[error("json: {0}")]
    Json(#[from] serde_json::Error),
    /// A cached value could not be parsed back into its type.
    #[error("parse: {0}")]
    Parse(String),
    /// A query that expected a row returned none.
    #[error("no rows returned")]
    NoRows,
}

/// A file-backed SQLite cache of materialized [`Release`]s.
#[derive(Clone)]
pub struct Store {
    db: Arc<sql::ConnectionThreadSafe>,
}

/// Resolve the cache database path within a node's COBs directory (e.g.
/// `profile.cobs()`).
pub fn db_path(cobs_dir: impl AsRef<Path>) -> PathBuf {
    cobs_dir.as_ref().join(DB_FILE)
}

/// Open a cache at `path` and migrate it to the latest schema.
pub fn open_writer(path: impl AsRef<Path>) -> Result<Store, Error> {
    let mut store = Store::open(path)?;
    store.migrate()?;
    Ok(store)
}

impl Store {
    /// Open (creating if needed) a cache at `path`.
    pub fn open<P: AsRef<Path>>(path: P) -> Result<Self, Error> {
        let mut db = sql::Connection::open_thread_safe(path)?;
        db.set_busy_timeout(DB_TIMEOUT.as_millis() as usize)?;
        // WAL lets the daemon and CLI read concurrently with a single writer;
        // synchronous=NORMAL is the safe, fast pairing for WAL (the cache is
        // rebuildable, so the small crash-durability tradeoff is irrelevant).
        // Both are harmless no-ops for in-memory databases.
        let _ = db.execute("PRAGMA journal_mode = WAL");
        let _ = db.execute("PRAGMA synchronous = NORMAL");
        Ok(Self { db: Arc::new(db) })
    }

    /// Create a new in-memory cache (for tests).
    #[cfg(test)]
    pub fn memory() -> Result<Self, Error> {
        Ok(Self {
            db: Arc::new(sql::Connection::open_thread_safe(":memory:")?),
        })
    }

    /// Builder variant of [`Self::migrate`] (for tests).
    #[cfg(test)]
    pub fn with_migrations(mut self) -> Result<Self, Error> {
        self.migrate()?;
        Ok(self)
    }

    /// Migrate to the latest schema; returns the resulting version. Idempotent,
    /// and safe against concurrent processes (a single write transaction
    /// serializes migration).
    pub fn migrate(&mut self) -> Result<usize, Error> {
        // Fast path: an up-to-date cache needs no write lock. Every open runs
        // this, so taking the lock here would serialize concurrent readers.
        let version = user_version(&self.db)?;
        if version >= MIGRATIONS.len() {
            return Ok(version);
        }
        // Re-read the version under the lock, since another process may have
        // migrated in the meantime.
        transaction(&self.db, |db| {
            let mut version = user_version(db)?;
            while version < MIGRATIONS.len() {
                db.execute(MIGRATIONS[version])?;
                db.execute(format!("PRAGMA user_version = {}", version + 1))?;
                version += 1;
            }
            Ok(version)
        })
    }

    /// Insert or replace a cached release, rebuilding its `locations` rows.
    pub fn update(
        &self,
        repo: &RepoId,
        id: &ReleaseId,
        head: &str,
        release: &Release,
    ) -> Result<(), Error> {
        transaction(&self.db, |db| {
            let mut stmt = db.prepare(
                "INSERT INTO releases (id, repo, head, release)
                 VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT(id) DO UPDATE
                 SET repo = ?2, head = ?3, release = ?4",
            )?;
            stmt.bind((1, sql::Value::String(id.to_string())))?;
            stmt.bind((2, sql::Value::String(repo.to_string())))?;
            stmt.bind((3, sql::Value::String(head.to_string())))?;
            stmt.bind((4, sql::Value::String(serde_json::to_string(release)?)))?;
            stmt.next()?;

            // Rebuild the locations index for this release.
            delete_locations(db, repo, id)?;
            for (cid, artifact) in release.artifacts() {
                let cid = cid.to_string();
                if artifact.locations().is_empty() {
                    // Sentinel row so `releases_for_cid` still matches
                    // location-less artifacts; `locations_for` filters it out.
                    insert_location(db, repo, &cid, id, "", "")?;
                } else {
                    for (did, urls) in artifact.locations() {
                        let did = did.to_string();
                        for url in urls {
                            insert_location(db, repo, &cid, id, &did, url.as_str())?;
                        }
                    }
                }
            }
            Ok(())
        })
    }

    /// Remove a cached release and its `locations` rows.
    pub fn remove(&self, repo: &RepoId, id: &ReleaseId) -> Result<(), Error> {
        transaction(&self.db, |db| {
            let mut stmt = db.prepare("DELETE FROM releases WHERE id = ?1")?;
            stmt.bind((1, sql::Value::String(id.to_string())))?;
            stmt.next()?;
            delete_locations(db, repo, id)?;
            Ok(())
        })
    }

    /// The `(head, release)` for a cached release, if present.
    pub fn get(&self, repo: &RepoId, id: &ReleaseId) -> Result<Option<(String, Release)>, Error> {
        let mut stmt = self
            .db
            .prepare("SELECT id, head, release FROM releases WHERE repo = ?1 AND id = ?2")?;
        stmt.bind((1, sql::Value::String(repo.to_string())))?;
        stmt.bind((2, sql::Value::String(id.to_string())))?;
        match stmt.into_iter().next().transpose()? {
            None => Ok(None),
            Some(row) => {
                let (_, head, release) = parse_release_row(&row)?;
                Ok(Some((head, release)))
            }
        }
    }

    /// Store `release` as a raw blob, to simulate a row in an older format.
    #[cfg(test)]
    pub(crate) fn update_raw(&self, repo: &RepoId, id: &ReleaseId, head: &str, release: &str) {
        let mut stmt = self
            .db
            .prepare(
                "INSERT OR REPLACE INTO releases (id, repo, head, release) VALUES (?1, ?2, ?3, ?4)",
            )
            .unwrap();
        stmt.bind((1, id.to_string().as_str())).unwrap();
        stmt.bind((2, repo.to_string().as_str())).unwrap();
        stmt.bind((3, head)).unwrap();
        stmt.bind((4, release)).unwrap();
        stmt.next().unwrap();
    }

    /// Every cached release for a repository.
    pub fn list(&self, repo: &RepoId) -> Result<Vec<(ReleaseId, Release)>, Error> {
        let mut stmt = self
            .db
            .prepare("SELECT id, head, release FROM releases WHERE repo = ?1")?;
        stmt.bind((1, sql::Value::String(repo.to_string())))?;
        let mut out = Vec::new();
        for row in stmt.into_iter() {
            let (id, _head, release) = parse_release_row(&row?)?;
            out.push((id, release));
        }
        Ok(out)
    }

    /// Cached releases for a repository, newest first, with ties ordered by id.
    ///
    /// Rows are read and parsed one at a time, as the caller pulls them, so
    /// taking the first few rows does not parse the rest.
    pub fn list_by_timestamp(
        &self,
        repo: &RepoId,
    ) -> Result<impl Iterator<Item = Result<(ReleaseId, Release), Error>> + '_, Error> {
        let mut stmt = self.db.prepare(
            "SELECT id, head, release FROM releases
             WHERE repo = ?1
             ORDER BY timestamp DESC, id DESC",
        )?;
        stmt.bind((1, sql::Value::String(repo.to_string())))?;
        Ok(stmt.into_iter().map(|row| {
            let (id, _head, release) = parse_release_row(&row?)?;
            Ok((id, release))
        }))
    }

    /// A map of cached release id to its freshness token, for a repository.
    pub fn heads(&self, repo: &RepoId) -> Result<HashMap<ReleaseId, String>, Error> {
        let mut stmt = self
            .db
            .prepare("SELECT id, head FROM releases WHERE repo = ?1")?;
        stmt.bind((1, sql::Value::String(repo.to_string())))?;
        let mut out = HashMap::new();
        for row in stmt.into_iter() {
            let row = row?;
            let id = parse_release_id(row.try_read::<&str, _>("id")?)?;
            out.insert(id, row.try_read::<&str, _>("head")?.to_string());
        }
        Ok(out)
    }

    /// Release ids that contain an artifact with `cid`.
    pub fn releases_for_cid(&self, repo: &RepoId, cid: &Cid) -> Result<Vec<ReleaseId>, Error> {
        let mut stmt = self
            .db
            .prepare("SELECT DISTINCT release FROM locations WHERE repo = ?1 AND cid = ?2")?;
        stmt.bind((1, sql::Value::String(repo.to_string())))?;
        stmt.bind((2, sql::Value::String(cid.to_string())))?;
        let mut out = Vec::new();
        for row in stmt.into_iter() {
            out.push(parse_release_id(row?.try_read::<&str, _>("release")?)?);
        }
        Ok(out)
    }

    /// All `(release, contributor, url)` locations for `cid` in a repository.
    pub fn locations_for(
        &self,
        repo: &RepoId,
        cid: &Cid,
    ) -> Result<Vec<(ReleaseId, Did, Url)>, Error> {
        let mut stmt = self.db.prepare(
            "SELECT release, did, url FROM locations
             WHERE repo = ?1 AND cid = ?2 AND url <> ''",
        )?;
        stmt.bind((1, sql::Value::String(repo.to_string())))?;
        stmt.bind((2, sql::Value::String(cid.to_string())))?;
        let mut out = Vec::new();
        for row in stmt.into_iter() {
            let row = row?;
            let id = parse_release_id(row.try_read::<&str, _>("release")?)?;
            let did = Did::from_str(row.try_read::<&str, _>("did")?)
                .map_err(|e| Error::Parse(format!("did: {e}")))?;
            let url = Url::parse(row.try_read::<&str, _>("url")?)
                .map_err(|e| Error::Parse(format!("url: {e}")))?;
            out.push((id, did, url));
        }
        Ok(out)
    }

    /// Every repository with cached rows.
    pub fn repos(&self) -> Result<Vec<RepoId>, Error> {
        let stmt = self
            .db
            .prepare("SELECT repo FROM releases UNION SELECT repo FROM locations")?;
        let mut out = Vec::new();
        for row in stmt.into_iter() {
            let repo = row?.try_read::<&str, _>("repo")?.to_owned();
            out.push(RepoId::from_str(&repo).map_err(|e| Error::Parse(format!("repo: {e}")))?);
        }
        Ok(out)
    }

    /// Remove every cached row for a repository.
    pub fn remove_repo(&self, repo: &RepoId) -> Result<(), Error> {
        transaction(&self.db, |db| {
            for table in ["releases", "locations"] {
                let mut stmt = db.prepare(format!("DELETE FROM {table} WHERE repo = ?1"))?;
                stmt.bind((1, sql::Value::String(repo.to_string())))?;
                stmt.next()?;
            }
            Ok(())
        })
    }

    /// All `(repo, release, contributor, url)` locations for `cid` across
    /// every repository, served by `ix_locations_cid`.
    pub fn locations_by_cid(&self, cid: &Cid) -> Result<Vec<(RepoId, ReleaseId, Did, Url)>, Error> {
        let mut stmt = self.db.prepare(
            "SELECT repo, release, did, url FROM locations
             WHERE cid = ?1 AND url <> ''",
        )?;
        stmt.bind((1, sql::Value::String(cid.to_string())))?;
        let mut out = Vec::new();
        for row in stmt.into_iter() {
            let row = row?;
            let repo = RepoId::from_str(row.try_read::<&str, _>("repo")?)
                .map_err(|e| Error::Parse(format!("repo: {e}")))?;
            let id = parse_release_id(row.try_read::<&str, _>("release")?)?;
            let did = Did::from_str(row.try_read::<&str, _>("did")?)
                .map_err(|e| Error::Parse(format!("did: {e}")))?;
            let url = Url::parse(row.try_read::<&str, _>("url")?)
                .map_err(|e| Error::Parse(format!("url: {e}")))?;
            out.push((repo, id, did, url));
        }
        Ok(out)
    }
}

/// Version of the cached [`Release`] format. Bump it when that format
/// changes: older rows then fail the freshness check and are rebuilt on read.
const FORMAT: u32 = 2;

/// Derive a stable freshness token from a COB's tip OIDs and the cache
/// [`FORMAT`]. Equality of the token across two reads means the COB's git
/// state is unchanged and the row has the current format.
pub fn head_token(tips: impl IntoIterator<Item = Oid>) -> String {
    let mut tips: Vec<String> = tips.into_iter().map(|o| o.to_string()).collect();
    tips.sort();
    format!("v{FORMAT}:{}", tips.join(","))
}

/// Run `f` inside an immediate write transaction, committing on `Ok` and rolling
/// back on `Err`. `BEGIN IMMEDIATE` takes the write lock upfront to avoid
/// upgrade deadlocks between processes.
fn transaction<T>(
    db: &sql::ConnectionThreadSafe,
    f: impl FnOnce(&sql::ConnectionThreadSafe) -> Result<T, Error>,
) -> Result<T, Error> {
    db.execute("BEGIN IMMEDIATE")?;
    match f(db) {
        Ok(value) => {
            db.execute("COMMIT")?;
            Ok(value)
        }
        Err(err) => {
            let _ = db.execute("ROLLBACK");
            Err(err)
        }
    }
}

/// Read `PRAGMA user_version`.
fn user_version(db: &sql::ConnectionThreadSafe) -> Result<usize, Error> {
    let version = db
        .prepare("PRAGMA user_version")?
        .into_iter()
        .next()
        .ok_or(Error::NoRows)??
        .read::<i64, _>(0);
    Ok(version as usize)
}

/// Delete a release's rows from the `locations` index.
fn delete_locations(
    db: &sql::ConnectionThreadSafe,
    repo: &RepoId,
    id: &ReleaseId,
) -> Result<(), Error> {
    let mut stmt = db.prepare("DELETE FROM locations WHERE repo = ?1 AND release = ?2")?;
    stmt.bind((1, sql::Value::String(repo.to_string())))?;
    stmt.bind((2, sql::Value::String(id.to_string())))?;
    stmt.next()?;
    Ok(())
}

/// Insert one row into the `locations` index.
fn insert_location(
    db: &sql::ConnectionThreadSafe,
    repo: &RepoId,
    cid: &str,
    release: &ReleaseId,
    did: &str,
    url: &str,
) -> Result<(), Error> {
    let mut stmt = db.prepare(
        "INSERT OR IGNORE INTO locations (repo, cid, release, did, url)
         VALUES (?1, ?2, ?3, ?4, ?5)",
    )?;
    stmt.bind((1, sql::Value::String(repo.to_string())))?;
    stmt.bind((2, sql::Value::String(cid.to_string())))?;
    stmt.bind((3, sql::Value::String(release.to_string())))?;
    stmt.bind((4, sql::Value::String(did.to_string())))?;
    stmt.bind((5, sql::Value::String(url.to_string())))?;
    stmt.next()?;
    Ok(())
}

/// Parse a [`ReleaseId`] from a cached hex OID string.
fn parse_release_id(s: &str) -> Result<ReleaseId, Error> {
    ReleaseId::from_str(s).map_err(|e| Error::Parse(format!("release id: {e}")))
}

/// Parse a `(id, head, release)` triple from a `releases` row.
fn parse_release_row(row: &sql::Row) -> Result<(ReleaseId, String, Release), Error> {
    let id = parse_release_id(row.try_read::<&str, _>("id")?)?;
    let head = row.try_read::<&str, _>("head")?.to_string();
    let release: Release = serde_json::from_str(row.try_read::<&str, _>("release")?)?;
    Ok((id, head, release))
}

#[cfg(test)]
mod tests {
    use radicle::cob;

    use super::*;

    const REPO: &str = "rad:z3gqcJUoA1n9HaHKufZs5FCSGazv5";
    const DID: &str = "did:key:z6MkiTBz1ymuepAQ4HEHYSF1H8quG5GLVVQR3djdX3mDooWp";

    /// A release id and release, from a single hex digit and a time in seconds.
    fn release(digit: char, secs: u64) -> (ReleaseId, Release) {
        let hex: String = std::iter::repeat_n(digit, 40).collect();
        let release = Release::new(
            Oid::from_str(&hex).unwrap(),
            None,
            Did::from_str(DID).unwrap(),
            cob::Timestamp::from_secs(secs),
        );
        (ReleaseId::from_str(&hex).unwrap(), release)
    }

    fn insert(store: &Store, repo: &RepoId, releases: &[(ReleaseId, Release)]) {
        for (id, release) in releases {
            store.update(repo, id, "head", release).unwrap();
        }
    }

    fn ids(store: &Store, repo: &RepoId) -> Vec<ReleaseId> {
        store
            .list_by_timestamp(repo)
            .unwrap()
            .map(|row| row.unwrap().0)
            .collect()
    }

    #[test]
    fn list_by_timestamp_is_newest_first_with_ties_by_id() {
        let store = Store::memory().unwrap().with_migrations().unwrap();
        let repo = RepoId::from_str(REPO).unwrap();
        let (a, b, c, d) = (
            release('a', 20),
            release('b', 10),
            release('c', 30),
            release('d', 20),
        );
        insert(&store, &repo, &[a.clone(), b.clone(), c.clone(), d.clone()]);

        // Newest first; `a` and `d` tie on time, so the larger id comes first.
        assert_eq!(ids(&store, &repo), vec![c.0, d.0, a.0, b.0]);
    }

    #[test]
    fn open_writer_skips_write_lock_when_migrated() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join(DB_FILE);
        open_writer(&path).unwrap();

        // Another process holds the write lock.
        let other = sql::Connection::open(&path).unwrap();
        other.execute("BEGIN IMMEDIATE").unwrap();

        // Opening an up-to-date cache does not wait for it.
        let start = std::time::Instant::now();
        open_writer(&path).unwrap();
        assert!(start.elapsed() < Duration::from_secs(1));
        other.execute("ROLLBACK").unwrap();
    }

    #[test]
    fn migration_2_derives_timestamp_for_existing_rows() {
        let store = Store::memory().unwrap();
        store.db.execute(MIGRATIONS[0]).unwrap();
        store.db.execute("PRAGMA user_version = 1").unwrap();
        let repo = RepoId::from_str(REPO).unwrap();
        let (old, new) = (release('a', 10), release('b', 20));
        insert(&store, &repo, &[old.clone(), new.clone()]);

        let mut store = store;
        assert_eq!(store.migrate().unwrap(), MIGRATIONS.len());

        // Rows written before the column existed sort by their blob's time.
        assert_eq!(ids(&store, &repo), vec![new.0, old.0]);
        let millis = store
            .db
            .prepare("SELECT timestamp FROM releases WHERE id = ?1")
            .and_then(|mut stmt| {
                stmt.bind((1, new.0.to_string().as_str()))?;
                stmt.next()?;
                stmt.read::<i64, _>(0)
            })
            .unwrap();
        assert_eq!(millis, 20_000);
    }

    /// The query plan's detail lines for `sql`.
    fn query_plan(store: &Store, sql: &str) -> String {
        store
            .db
            .prepare(format!("EXPLAIN QUERY PLAN {sql}"))
            .unwrap()
            .into_iter()
            .map(|row| row.unwrap().read::<&str, _>("detail").to_string())
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn migration_3_indexes_cid_and_heads_lookups() {
        let store = Store::memory().unwrap().with_migrations().unwrap();

        let plan = query_plan(
            &store,
            "SELECT repo, release, did, url FROM locations WHERE cid = 'x'",
        );
        assert!(plan.contains("USING INDEX ix_locations_cid"), "{plan}");

        let plan = query_plan(&store, "SELECT id, head FROM releases WHERE repo = 'r'");
        assert!(
            plan.contains("USING COVERING INDEX ix_releases_repo_heads"),
            "{plan}"
        );
    }
}
