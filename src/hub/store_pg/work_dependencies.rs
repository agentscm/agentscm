//! Transactional projections of existing prerequisite declarations and a latest-version mailbox.
use std::collections::BTreeMap;

use super::*;
use crate::hub::work_dependencies::*;

pub(super) fn projection(
    tx: &mut postgres::Transaction<'_>,
    who: &WorkWho,
    declared: &WorkDeclarationsView,
    admitted: bool,
    now: i64,
) -> Result<WorkDependencyProjection> {
    let evidence = reconciliation_evidence(tx, who, declared, now)?;
    Ok(project(declared, &evidence, admitted, now))
}

pub(super) fn for_start(
    tx: &mut postgres::Transaction<'_>,
    who: &WorkWho,
    start: &WorkStart,
    existing: Option<&WorkItem>,
    now: i64,
) -> Result<Option<WorkDependencyProjection>> {
    let declared = if let Some(item) = existing {
        declaration_view(tx, item)?
    } else {
        legacy_start_declarations(&start.depends_on)
    };
    if declared.declarations.prerequisites.is_empty() {
        return Ok(None);
    }
    Ok(Some(projection(
        tx,
        who,
        &declared,
        existing.is_some(),
        now,
    )?))
}

/// Reverse edges use durable declarations; legacy hints are only a fallback for missing rows.
pub(super) fn dependents(tx: &mut postgres::Transaction<'_>, id: &str) -> Result<Vec<String>> {
    let sql = store_sql::work_dependents(store_sql::SqlDialect::Postgres);
    let ids: Vec<String> = tx.query(&sql, &[&id])?.iter().map(|r| r.get(0)).collect();
    Ok(ids)
}

pub(super) fn refresh(
    tx: &mut postgres::Transaction<'_>,
    who: &WorkWho,
    id: &str,
    now: i64,
    enforce: bool,
    fanout_complete: Option<bool>,
) -> Result<()> {
    // Match Work mutation order: repository capacity before Work rows, evidence, and the
    // prior projection. This also serializes creation when no baseline row exists yet.
    lock_work_capacity(tx, who)?;
    let Some(item) = scoped_work(tx, who, id, now, false)? else {
        return Ok(());
    };
    let exists: bool = tx
        .query_one(store_sql::WORK_DECLARATIONS_EXISTS, &[&id])?
        .get(0);
    if !exists {
        return Ok(());
    }
    let declared = declaration_view(tx, &item)?;
    let previous: Option<String> = tx
        .query_opt(store_sql::WORK_DEPENDENCY_NOTICE_SELECT, &[&id])?
        .map(|r| r.get(0));
    let Some(plan) = plan_refresh(&declared, previous.as_deref(), fanout_complete)? else {
        return Ok(());
    };
    let mut prerequisite_works = BTreeMap::new();
    for target in sorted_targets(&declared) {
        let other = scoped_work(tx, who, &target, now, false)?;
        prerequisite_works.insert(target, other);
    }
    let evidence = reconciliation_evidence(tx, who, &declared, now)?;
    let Some(write) = decide_refresh(
        &item,
        &declared,
        previous.as_deref(),
        &plan,
        &prerequisite_works,
        &evidence,
        now,
    )?
    else {
        return Ok(());
    };
    let seq = append(tx, &write.event)?;
    tx.execute(
        store_sql::WORK_DEPENDENCY_NOTICE_UPSERT,
        &[&id, &seq, &write.snapshot],
    )?;
    // These are automatic audit facts of an already-authorized transition, including release.
    charge_work_payload(tx, who, write.payload_delta, now, enforce)?;
    Ok(())
}

/// A legacy checkpoint may add an unbound edge, but omission never erases durable conditions.
pub(super) fn add_legacy(
    tx: &mut postgres::Transaction<'_>,
    who: &WorkWho,
    item: &WorkItem,
    added: &[String],
    seq: i64,
    now: i64,
) -> Result<()> {
    if added.is_empty() {
        return Ok(());
    }
    let view = declaration_view(tx, item)?;
    let Some(write) = decide_add_legacy(&view.declarations, added)? else {
        return Ok(());
    };
    tx.execute(
        store_sql::WORK_DECLARATIONS_UPDATE_LEGACY,
        &[&item.id, &write.snapshot, &seq],
    )?;
    record_work_payload_delta(tx, who, write.payload_delta, now)?;
    Ok(())
}

pub(super) fn changed(
    tx: &mut postgres::Transaction<'_>,
    who: &WorkWho,
    item: &WorkItem,
    now: i64,
) -> Result<()> {
    let enforce = enforce_capacity(item.state);
    let dependents = dependents(tx, &item.id)?;
    refresh(
        tx,
        who,
        &item.id,
        now,
        enforce,
        Some(dependents.len() <= MAX_DEPENDENTS),
    )?;
    for dependent in dependents.into_iter().take(MAX_DEPENDENTS) {
        refresh(tx, who, &dependent, now, enforce, None)?;
    }
    Ok(())
}

impl PgStore {
    pub(super) fn dependency_notices(
        &self,
        token: &str,
        query: &WorkDependencyNoticeQuery,
        now: i64,
    ) -> Result<WorkDependencyNoticePage> {
        query.validate()?;
        self.run(true, |client| {
            let mut tx = client
                .build_transaction()
                .isolation_level(IsolationLevel::RepeatableRead)
                .start()?;
            let who = work_who(&mut tx, token, now)?;
            let page = notice_page(&mut tx, &who, query, false, now)?;
            tx.commit()?;
            Ok(page)
        })
    }

    pub(super) fn dependency_owner_notices(
        &self,
        reader: &WorkLifecycleReader<'_>,
        now: i64,
    ) -> Result<WorkDependencyNoticePage> {
        self.run(true, |client| {
            let mut tx = client
                .build_transaction()
                .isolation_level(IsolationLevel::RepeatableRead)
                .start()?;
            let who = reader.who(|token| work_who(&mut tx, token, now))?;
            let query = owner_notices_query();
            let page = notice_page(&mut tx, &who, &query, true, now)?;
            tx.commit()?;
            Ok(page)
        })
    }

    pub(super) fn dependency_notice_delivery(
        &self,
        token: &str,
        session: &str,
        now: i64,
    ) -> Result<Option<WorkDependencyNoticePage>> {
        self.run(false, |client| {
            let mut tx = client.transaction()?;
            let who = work_who(&mut tx, token, now)?;
            if who.read_only {
                return Err(HubError::Unauthorized);
            }
            let cursor_sql =
                store_sql::session_dependency_cursor_select(store_sql::SqlDialect::Postgres);
            let Some(row) = tx.query_opt(&cursor_sql, &[&token, &session])? else {
                return Ok(None);
            };
            let after: i64 = row.get(0);
            let query = delivery_query(session, after);
            let page = notice_page(&mut tx, &who, &query, false, now)?;
            if !delivery_should_advance(after, &page) {
                return Ok(None);
            }
            tx.execute(
                store_sql::SESSION_DEPENDENCY_CURSOR_UPDATE,
                &[&token, &session, &page.next_after],
            )?;
            tx.commit()?;
            Ok(delivery_visible(page))
        })
    }
}

fn notice_page(
    tx: &mut postgres::Transaction<'_>,
    who: &WorkWho,
    query: &WorkDependencyNoticeQuery,
    owner_queue: bool,
    now: i64,
) -> Result<WorkDependencyNoticePage> {
    let dialect = store_sql::SqlDialect::Postgres;
    let through = match query.through {
        Some(through) => through,
        None => tx
            .query_one(
                &store_sql::work_dependency_notice_high_water(dialect),
                &[
                    &who.owner.identity.provider,
                    &who.owner.identity.host,
                    &who.repository,
                    &who.repository_id,
                ],
            )?
            .get(0),
    };
    let rows = tx.query(
        &store_sql::work_dependency_notice_page(dialect),
        &[
            &query.after,
            &through,
            &who.owner.identity.provider,
            &who.owner.identity.host,
            &who.repository,
            &who.repository_id,
            &who.token,
            &query.session,
            &((query.limit + 1) as i64),
            &owner_queue,
            &who.owner.id,
        ],
    )?;
    let coverage_complete: bool = !tx
        .query_one(
            &store_sql::work_dependency_notice_incomplete(dialect),
            &[
                &who.owner.identity.provider,
                &who.owner.identity.host,
                &who.repository,
                &who.repository_id,
            ],
        )?
        .get::<_, bool>(0);
    let mut page = NoticePageBuilder::new(
        through,
        query.after,
        rows.len() > query.limit,
        coverage_complete,
    );
    for row in rows.into_iter().take(query.limit) {
        let sequence: i64 = row.get(0);
        let record: String = row.get(1);
        let snapshot: String = row.get(2);
        let item: WorkItem = json_value(&snapshot)?;
        let declared = declaration_view(tx, &item)?;
        let current = projection(tx, who, &declared, true, now)?;
        if !page.try_push(sequence, &record, current)? {
            break;
        }
    }
    Ok(page.finish())
}
