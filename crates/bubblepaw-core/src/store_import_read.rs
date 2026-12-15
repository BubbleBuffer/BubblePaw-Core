//! Read side of sessions imported by an earlier release. The import command is
//! gone and nothing here writes: rows already in a chat's `imported_derived`
//! table and the receipt in its metadata stay readable.
use super::*;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

/// A derived source record. Only the fields the host reads are named; the rest
/// round-trips unchanged so exports keep the complete record.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct ImportDerivedRecord {
    pub id: String,
    pub content: Value,
    pub created_at: String,
    #[serde(flatten)]
    pub other: Map<String, Value>,
}

impl Store {
    pub fn import_metadata(&self, session: &str) -> Result<Option<Value>> {
        if let Some(chat) = self.scoped(session)? {
            return chat.import_metadata(session);
        }
        self.session(session)?;
        self.read(|conn| {
            let data: Option<String> = conn
                .query_row(
                    "SELECT value FROM metadata WHERE key=?1",
                    [format!("import:{session}")],
                    |row| row.get(0),
                )
                .optional()?;
            data.map(|data| serde_json::from_str(&data).map_err(Into::into))
                .transpose()
        })
    }

    /// Decode one imported derived record at a time without retaining its neighbours.
    /// The callback must not reenter this Store while its read lock is held.
    pub(crate) fn for_each_import_derived(
        &self,
        session: &str,
        mut visit: impl FnMut(ImportDerivedRecord) -> Result<()>,
    ) -> Result<usize> {
        if let Some(chat) = self.scoped(session)? {
            return chat.for_each_import_derived(session, visit);
        }
        self.read(|conn| {
            let exists: bool = conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE name='imported_derived')",
                [],
                |row| row.get(0),
            )?;
            if !exists {
                return Ok(0);
            }
            let mut statement = conn.prepare(
                "SELECT data FROM imported_derived WHERE session_id=?1 ORDER BY source_line,id",
            )?;
            let mut rows = statement.query([session])?;
            let mut count = 0;
            while let Some(row) = rows.next()? {
                visit(serde_json::from_str(&row.get::<_, String>(0)?)?)?;
                count += 1;
            }
            Ok(count)
        })
    }

    /// The latest compaction boundary: native context records or an imported summary.
    pub(super) fn latest_frontier(conn: &Connection, session: &str) -> Result<Option<i64>> {
        let imported = Self::imported_history_seed_at(conn, session)?.0;
        Ok(ContextTables::latest_boundary(conn, session)?
            .into_iter()
            .chain(imported)
            .max())
    }

    /// Adds the imported summary's identity to a cold-compression signature.
    pub(super) fn push_imported_summary_version(
        conn: &Connection,
        session: &str,
        versions: &mut Vec<(String, String, i64)>,
    ) -> Result<()> {
        let exists: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE name='imported_derived')",
            [],
            |row| row.get(0),
        )?;
        if exists {
            let version: Option<(String, i64)> = conn.query_row("SELECT id,boundary_seq FROM imported_derived WHERE session_id=?1 AND kind IN ('codex_compaction','claude_compaction_summary') AND boundary_seq IS NOT NULL ORDER BY source_line DESC,id DESC LIMIT 1", [session], |row| Ok((row.get(0)?, row.get(1)?))).optional()?;
            if let Some((id, boundary)) = version {
                versions.push(("imported_derived".into(), id, boundary));
            }
        }
        Ok(())
    }
}
