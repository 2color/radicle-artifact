-- Indexes for node-wide CID lookups and the per-read freshness check.
--
-- Only indexes change, so binaries built against older schemas keep reading
-- and writing this database correctly: SQLite maintains every index on every
-- write, whichever binary makes it.

-- Serves "WHERE cid = ?" across all repositories (e.g. a FISL lookup). The
-- primary key leads with repo, so it cannot serve a lookup by cid alone.
create index if not exists "ix_locations_cid" on "locations" (cid);

-- Serves "SELECT id, head FROM releases WHERE repo = ?", run before every
-- cached read, as a covering index, so it never loads the release blobs.
-- Supersedes ix_releases_repo (repo, id): this index serves the same lookups,
-- and also covers head.
drop index if exists "ix_releases_repo";
create index if not exists "ix_releases_repo_heads" on "releases" (repo, id, head);
