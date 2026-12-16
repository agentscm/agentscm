use super::*;

/// Whether the Work item currently holds its declared scope against other Work.
pub(super) fn work_holds_reservation(tx: &Transaction<'_>, id: &str) -> Result<bool> {
    Ok(tx.query_row(
        "SELECT reservation_basis IS NOT NULL FROM hub_work_items WHERE id = ?1",
        [id],
        |row| row.get(0),
    )?)
}

/// The stored reservation basis, None when the Work holds nothing.
pub(super) fn work_reservation_basis(
    tx: &Transaction<'_>,
    id: &str,
) -> Result<Option<work_transition::ReservationBasis>> {
    let basis: Option<String> = tx.query_row(
        "SELECT reservation_basis FROM hub_work_items WHERE id = ?1",
        [id],
        |row| row.get(0),
    )?;
    Ok(basis
        .as_deref()
        .and_then(work_transition::ReservationBasis::from_column))
}

/// Overwrites the lifecycle columns, which the Work snapshot does not carry.
pub(super) fn set_work_reservation(
    tx: &Transaction<'_>,
    id: &str,
    outcome: Option<&str>,
    basis: Option<&str>,
) -> Result<()> {
    tx.execute(
        "UPDATE hub_work_items SET terminal_outcome = ?2, reservation_basis = ?3 WHERE id = ?1",
        params![id, outcome, basis],
    )?;
    Ok(())
}

/// Changes the reservation basis column.
pub(super) fn set_work_basis(tx: &Transaction<'_>, id: &str, basis: &str) -> Result<()> {
    tx.execute(
        "UPDATE hub_work_items SET reservation_basis = ?2 WHERE id = ?1",
        params![id, basis],
    )?;
    Ok(())
}

pub(super) fn work_scope_overlaps(
    tx: &Transaction<'_>,
    who: &WorkWho,
    scope: &[String],
    exclude: Option<&str>,
    now: i64,
) -> Result<Vec<WorkScopeOverlap>> {
    if scope.is_empty() {
        return Ok(Vec::new());
    }
    // Check the indexed reservation scope, retaining that exact evidence even if a stored
    // snapshot differs. Only overlapping snapshots need decoding.
    let mut statement = tx.prepare(
        "SELECT id, scope FROM hub_work_items
         WHERE provider = ?1 AND host = ?2 AND repository = ?3 AND repository_id IS ?4
           AND reservation_basis IS NOT NULL AND (?5 IS NULL OR id <> ?5)
         ORDER BY COALESCE(created_seq, 0), id LIMIT 101",
    )?;
    let scopes = statement
        .query_map(
            params![
                who.owner.identity.provider,
                who.owner.identity.host,
                who.repository,
                who.repository_id,
                exclude,
            ],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
        )?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    if scopes.len() > 100 {
        return Err(HubError::WorkOverlapIncomplete);
    }
    let mut found = Vec::new();
    for (id, their_scope) in scopes {
        let their_scope = json_value::<Vec<String>>(&their_scope)?;
        let reasons = scope_overlap_reasons(scope, &their_scope);
        if !reasons.is_empty() {
            let snapshot: String = tx.query_row(
                "SELECT snapshot FROM hub_work_items WHERE id = ?1",
                [&id],
                |row| row.get(0),
            )?;
            let mut item: WorkItem = json_value(&snapshot)?;
            project_claim(tx, &mut item, now)?;
            found.push(WorkScopeOverlap {
                item,
                your_scope: scope.to_vec(),
                their_scope,
                reasons,
            });
        }
    }
    Ok(found)
}

/// Indexed lookup shared by atomic writer admission and the pre-edit check for an
/// unadmitted session still targeting an occupied checkout.
pub(super) fn check_checkout_available(
    tx: &Transaction<'_>,
    who: &WorkWho,
    checkout: &str,
    exclude: Option<&str>,
) -> Result<()> {
    // ponytail: extra checkouts are read from the snapshot JSON, unindexed; add a column if live Works per repository grow large.
    let occupied: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM hub_work_items
             WHERE provider=?1 AND host=?2 AND repository=?3 AND repository_id IS ?4
               AND reservation_basis IS NOT NULL AND (?5 IS NULL OR id <> ?5)
               AND scope <> '[]' AND (checkout_id = ?6 OR EXISTS(
                   SELECT 1 FROM json_each(snapshot,'$.checkouts') c WHERE c.value = ?6)))",
        params![
            who.owner.identity.provider,
            who.owner.identity.host,
            who.repository,
            who.repository_id,
            exclude,
            checkout
        ],
        |row| row.get(0),
    )?;
    if occupied {
        return Err(HubError::reviewed(
            crate::hub::error_envelope::ErrorCode::WorkCheckoutOccupied,
        ));
    }
    Ok(())
}
