use super::*;

fn pickup_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<crate::hub::pickup::PickupRow> {
    Ok((
        row.get(0)?,
        row.get(1)?,
        row.get(2)?,
        row.get(3)?,
        row.get(4)?,
        row.get(5)?,
        row.get(6)?,
        row.get(7)?,
        row.get(8)?,
        row.get(9)?,
        row.get(10)?,
    ))
}

/// Marks the starting person's waiting hand-off picked up when this start carries its
/// `request_key` or claimed its `work_id`. A start that returned a conflict claimed nothing.
pub(super) fn pickup_in(
    tx: &Transaction<'_>,
    who: &WorkWho,
    start: &WorkStart,
    result: &WorkStartResult,
    now: i64,
) -> Result<()> {
    if result.conflict.is_some() {
        return Ok(());
    }
    tx.execute(
        "UPDATE hub_work_pickups
         SET picked_at = ?1, picked_agent = ?2, picked_session = ?3, picked_work = ?4
         WHERE owner = ?5 AND lower(repository) = lower(?6) AND picked_at IS NULL AND abandoned_at IS NULL
           AND expires_at > ?1 AND ((work_id IS NULL AND id = ?7) OR work_id = ?4)",
        params![
            now,
            who.agent,
            start.session,
            result.item.id,
            who.owner.id,
            who.repository,
            start.request_key
        ],
    )?;
    Ok(())
}

impl SqliteStore {
    pub(super) fn pickup_create(
        &self,
        owner: &str,
        repository: &str,
        work_id: Option<&str>,
        title: Option<&str>,
        now: i64,
    ) -> Result<Pickup> {
        crate::hub::pickup::validate_new(repository, work_id, title)?;
        let id = crate::hub::store::new_id("pku")?;
        let expires_at = now + crate::hub::pickup::PICKUP_TTL_SECONDS;
        let mut conn = self.conn();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            "DELETE FROM hub_work_pickups WHERE owner = ?1 AND created_at < ?2",
            params![owner, now - crate::hub::pickup::PICKUP_RETAIN_SECONDS],
        )?;
        tx.execute(
            "INSERT INTO hub_work_pickups (id, owner, repository, work_id, title, created_at, expires_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![id, owner, repository, work_id, title, now, expires_at],
        )?;
        tx.execute(
            "DELETE FROM hub_work_pickups WHERE id IN (
                SELECT id FROM hub_work_pickups WHERE owner = ?1
                ORDER BY created_at DESC, id DESC LIMIT -1 OFFSET ?2)",
            params![owner, crate::hub::pickup::MAX_PICKUPS_PER_OWNER],
        )?;
        tx.commit()?;
        Ok(Pickup::stored(
            (
                id,
                repository.to_owned(),
                work_id.map(str::to_owned),
                title.map(str::to_owned),
                now,
                expires_at,
                None,
                None,
                None,
                None,
                None,
            ),
            now,
        ))
    }

    pub(super) fn pickup_abandon(
        &self,
        owner: &str,
        repository: &str,
        id: &str,
        now: i64,
    ) -> Result<Option<Pickup>> {
        let mut conn = self.conn();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            "UPDATE hub_work_pickups SET abandoned_at = ?4
             WHERE id = ?1 AND owner = ?2 AND lower(repository) = lower(?3) AND picked_at IS NULL
               AND abandoned_at IS NULL AND expires_at > ?4",
            params![id, owner, repository, now],
        )?;
        let row = tx
            .query_row(
                &format!(
                    "SELECT {} FROM hub_work_pickups WHERE id = ?1 AND owner = ?2 AND lower(repository) = lower(?3)",
                    crate::hub::pickup::PICKUP_COLUMNS
                ),
                params![id, owner, repository],
                pickup_row,
            )
            .optional()?;
        tx.commit()?;
        Ok(row.map(|row| Pickup::stored(row, now)))
    }

    pub(super) fn pickups_of_owner(
        &self,
        owner: &str,
        repository: &str,
        now: i64,
        limit: usize,
    ) -> Result<Vec<Pickup>> {
        let conn = self.conn();
        let mut statement = conn.prepare_cached(&format!(
            "SELECT {} FROM hub_work_pickups WHERE owner = ?1 AND lower(repository) = lower(?2)
             ORDER BY created_at DESC, id LIMIT ?3",
            crate::hub::pickup::PICKUP_COLUMNS
        ))?;
        let rows = statement
            .query_map(
                params![owner, repository, i64::try_from(limit).unwrap_or(i64::MAX)],
                pickup_row,
            )?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows
            .into_iter()
            .map(|row| Pickup::stored(row, now))
            .collect())
    }
}
