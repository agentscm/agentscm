use super::*;
use crate::hub::store::validate_native_question_coverage_keys;

impl PgStore {
    pub(super) fn native_question_coverage_mark(
        &self,
        owner: &str,
        scope: &str,
        native: &str,
        rejected_offset: u64,
    ) -> Result<()> {
        validate_native_question_coverage_keys(&[owner, scope, native])?;
        let rejected_offset = format!("{rejected_offset:020}");
        self.run(false, |client| {
            client.execute(
                "INSERT INTO hub_native_question_coverage(owner_hash, scope_hash, native_hash, rejected_offset)
                 VALUES ($1, $2, $3, $4) ON CONFLICT(owner_hash, scope_hash, native_hash)
                 DO UPDATE SET rejected_offset = GREATEST(hub_native_question_coverage.rejected_offset, excluded.rejected_offset)",
                &[&owner, &scope, &native, &rejected_offset],
            )?;
            Ok(())
        })
    }

    pub(super) fn native_question_coverage_floor(
        &self,
        owner: &str,
        scope: &str,
        native: &str,
    ) -> Result<Option<u64>> {
        validate_native_question_coverage_keys(&[owner, scope, native])?;
        self.run(true, |client| {
            client.query_opt(
                "SELECT rejected_offset FROM hub_native_question_coverage WHERE owner_hash = $1 AND scope_hash = $2 AND native_hash = $3",
                &[&owner, &scope, &native],
            )?.map(|row| row.get::<_, String>(0).parse().map_err(|_| HubError::Unavailable("invalid native question retry offset".into()))).transpose()
        })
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
        }
        self.run(true, |client| {
            let row = if let Some(native) = native {
                client.query_one(
                    "SELECT EXISTS(SELECT 1 FROM hub_native_question_coverage WHERE owner_hash = $1 AND scope_hash = $2 AND native_hash = $3)",
                    &[&owner, &scope, &native],
                )?
            } else {
                client.query_one(
                    "SELECT EXISTS(SELECT 1 FROM hub_native_question_coverage WHERE owner_hash = $1 AND scope_hash = $2)",
                    &[&owner, &scope],
                )?
            };
            Ok(row.get(0))
        })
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
        }
        self.run(false, |client| {
            if let Some(scope) = scope {
                let through_offset = through_offset.map(|offset| format!("{offset:020}"));
                client.execute(
                    "DELETE FROM hub_native_question_coverage WHERE owner_hash = $1 AND scope_hash = $2 AND native_hash = $3 AND ($4::text IS NULL OR rejected_offset <= $4)",
                    &[&owner, &scope, &native, &through_offset],
                )?;
                Ok(!client.query_one(
                    "SELECT EXISTS(SELECT 1 FROM hub_native_question_coverage WHERE owner_hash = $1 AND scope_hash = $2 AND native_hash = $3)",
                    &[&owner, &scope, &native],
                )?.get::<_, bool>(0))
            } else {
                client.execute(
                    "DELETE FROM hub_native_question_coverage WHERE owner_hash = $1 AND native_hash = $2",
                    &[&owner, &native],
                )?;
                Ok(true)
            }
        })
    }
}
