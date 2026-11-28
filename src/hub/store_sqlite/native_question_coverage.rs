use super::*;
use crate::hub::store::validate_native_question_coverage_keys;

impl SqliteStore {
    pub(super) fn native_question_coverage_mark(
        &self,
        owner: &str,
        scope: &str,
        native: &str,
        rejected_offset: u64,
    ) -> Result<()> {
        validate_native_question_coverage_keys(&[owner, scope, native])?;
        self.conn().execute(
            "INSERT INTO hub_native_question_coverage(owner_hash, scope_hash, native_hash, rejected_offset)
             VALUES (?1, ?2, ?3, ?4) ON CONFLICT(owner_hash, scope_hash, native_hash)
             DO UPDATE SET rejected_offset = MAX(hub_native_question_coverage.rejected_offset, excluded.rejected_offset)",
            params![owner, scope, native, format!("{rejected_offset:020}")],
        )?;
        Ok(())
    }

    pub(super) fn native_question_coverage_floor(
        &self,
        owner: &str,
        scope: &str,
        native: &str,
    ) -> Result<Option<u64>> {
        validate_native_question_coverage_keys(&[owner, scope, native])?;
        self.conn().query_row(
            "SELECT rejected_offset FROM hub_native_question_coverage WHERE owner_hash = ?1 AND scope_hash = ?2 AND native_hash = ?3",
            params![owner, scope, native], |row| row.get::<_, String>(0),
        ).optional()?.map(|value| value.parse().map_err(|_| HubError::Unavailable("invalid native question retry offset".into()))).transpose()
    }

    pub(super) fn native_question_coverage_unavailable(
        &self,
        owner: &str,
        scope: &str,
        native: Option<&str>,
    ) -> Result<bool> {
        validate_native_question_coverage_keys(&[owner, scope])?;
        if let Some(native) = native {
            validate_native_question_coverage_keys(&[native])?;
            Ok(self.conn().query_row(
                "SELECT EXISTS(SELECT 1 FROM hub_native_question_coverage WHERE owner_hash = ?1 AND scope_hash = ?2 AND native_hash = ?3)",
                params![owner, scope, native], |row| row.get(0),
            )?)
        } else {
            Ok(self.conn().query_row(
                "SELECT EXISTS(SELECT 1 FROM hub_native_question_coverage WHERE owner_hash = ?1 AND scope_hash = ?2)",
                params![owner, scope], |row| row.get(0),
            )?)
        }
    }

    pub(super) fn native_question_coverage_resolve(
        &self,
        owner: &str,
        scope: Option<&str>,
        native: &str,
        through_offset: Option<u64>,
    ) -> Result<bool> {
        validate_native_question_coverage_keys(&[owner, native])?;
        if let Some(scope) = scope {
            validate_native_question_coverage_keys(&[scope])?;
            let conn = self.conn();
            let through_offset = through_offset.map(|offset| format!("{offset:020}"));
            conn.execute(
                "DELETE FROM hub_native_question_coverage WHERE owner_hash = ?1 AND scope_hash = ?2 AND native_hash = ?3 AND (?4 IS NULL OR rejected_offset <= ?4)",
                params![owner, scope, native, through_offset],
            )?;
            Ok(!conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM hub_native_question_coverage WHERE owner_hash = ?1 AND scope_hash = ?2 AND native_hash = ?3)",
                params![owner, scope, native], |row| row.get::<_, bool>(0),
            )?)
        } else {
            self.conn().execute(
                "DELETE FROM hub_native_question_coverage WHERE owner_hash = ?1 AND native_hash = ?2",
                params![owner, native],
            )?;
            Ok(true)
        }
    }
}
