use super::*;

pub(super) fn catchup_repository_key(repository_id: Option<i64>) -> i64 {
    repository_id.unwrap_or(-1)
}

fn sqlite_check_catchup_delivery_capacity(
    tx: &Transaction<'_>,
    who: &WorkWho,
    repository: &str,
    repository_key: i64,
    subscriber_token: Option<&str>,
    previous_bytes: i64,
    new_bytes: i64,
) -> Result<()> {
    let total: i64 = tx.query_row(
        "SELECT COALESCE(SUM(length(CAST(page AS BLOB))),0) FROM hub_catchup_deliveries
        WHERE owner=?1 AND provider=?2 AND host=?3 AND repository=?4 AND repository_key=?5",
        params![
            who.owner.id,
            who.owner.identity.provider,
            who.owner.identity.host,
            repository,
            repository_key
        ],
        |r| r.get(0),
    )?;
    if total
        .saturating_sub(previous_bytes)
        .saturating_add(new_bytes)
        > CATCHUP_DELIVERY_CAPACITY_BYTES
    {
        return Err(who.capacity(CapacityLimit::CatchupDeliveries));
    }
    if let Some(token) = subscriber_token {
        let agents: i64 = tx.query_row(
            "SELECT COALESCE(SUM(length(CAST(page AS BLOB))),0) FROM hub_catchup_deliveries
            WHERE owner=?1 AND provider=?2 AND host=?3 AND repository=?4 AND repository_key=?5
              AND subscriber_token IS NOT NULL",
            params![
                who.owner.id,
                who.owner.identity.provider,
                who.owner.identity.host,
                repository,
                repository_key
            ],
            |r| r.get(0),
        )?;
        let token_bytes: i64 = tx.query_row(
            "SELECT COALESCE(SUM(length(CAST(page AS BLOB))),0) FROM hub_catchup_deliveries
            WHERE owner=?1 AND provider=?2 AND host=?3 AND repository=?4 AND repository_key=?5
              AND subscriber_token=?6",
            params![
                who.owner.id,
                who.owner.identity.provider,
                who.owner.identity.host,
                repository,
                repository_key,
                token
            ],
            |r| r.get(0),
        )?;
        if agents
            .saturating_sub(previous_bytes)
            .saturating_add(new_bytes)
            > CATCHUP_AGENT_DELIVERY_CAPACITY_BYTES
            || token_bytes
                .saturating_sub(previous_bytes)
                .saturating_add(new_bytes)
                > CATCHUP_AGENT_TOKEN_DELIVERY_CAPACITY_BYTES
        {
            return Err(who.capacity(CapacityLimit::CatchupDeliveries));
        }
    }
    Ok(())
}

fn catchup_merge_id(
    scope: &CatchupRepositoryScope,
    pull_number: i64,
    merge_commit: &str,
) -> String {
    let input = format!(
        "agentscm.hub.catchup-merge.v1\0{}\0{}\0{}\0{}\0{}\0{}",
        scope.provider,
        scope.host,
        repository_namespace(&scope.repository, scope.repository_id),
        catchup_repository_key(scope.repository_id),
        pull_number,
        merge_commit
    );
    format!("mrg_{}", &lower_hex_of(input.as_bytes())[..32])
}

pub(super) struct SqliteCatchupMergeRow {
    id: String,
    seq: i64,
    source: String,
    source_id: String,
    occurred_at: Option<i64>,
    observed_at: i64,
    title: Option<String>,
    branch: String,
    base: String,
    head_commit: String,
    merge_commit: String,
    pull_number: i64,
    paths: String,
    paths_complete: bool,
}

pub(super) fn sqlite_catchup_merge_row(
    row: &rusqlite::Row<'_>,
) -> rusqlite::Result<SqliteCatchupMergeRow> {
    Ok(SqliteCatchupMergeRow {
        id: row.get(0)?,
        seq: row.get(1)?,
        source: row.get(2)?,
        source_id: row.get(3)?,
        occurred_at: row.get(4)?,
        observed_at: row.get(5)?,
        title: row.get(6)?,
        branch: row.get(7)?,
        base: row.get(8)?,
        head_commit: row.get(9)?,
        merge_commit: row.get(10)?,
        pull_number: row.get(11)?,
        paths: row.get(12)?,
        paths_complete: row.get(13)?,
    })
}

pub(super) fn sqlite_catchup_merge(
    value: SqliteCatchupMergeRow,
) -> Result<CatchupMergeObservation> {
    Ok(CatchupMergeObservation {
        id: value.id,
        seq: value.seq,
        source: parse_source(&value.source)?,
        source_id: value.source_id,
        occurred_at: value.occurred_at,
        observed_at: value.observed_at,
        title: value.title,
        branch: value.branch,
        base: value.base,
        head_commit: value.head_commit,
        merge_commit: value.merge_commit,
        pull_number: value.pull_number,
        paths: json_value(&value.paths)?,
        paths_complete: value.paths_complete,
    })
}

pub(super) const CATCHUP_MERGE_COLUMNS: &str = "id,seq,source,source_id,occurred_at,observed_at,title,branch,base,head_commit,merge_commit,pull_number,paths,paths_complete";

fn sqlite_catchup_source_coverage(
    tx: &Transaction<'_>,
    who: &WorkWho,
    repository: &str,
    repository_key: i64,
) -> Result<Vec<CatchupSourceCoverage>> {
    let mut source_coverage = vec![
        CatchupSourceCoverage {
            source: CatchupMergeSource::TrackedPublication,
            state: crate::hub::catchup::CatchupCoverageState::Incomplete,
            checked_at: None,
            unread_pages: 0,
            deferred: 0,
            window_from: None,
        },
        CatchupSourceCoverage {
            source: CatchupMergeSource::ForgePull,
            state: crate::hub::catchup::CatchupCoverageState::Unavailable,
            checked_at: None,
            unread_pages: 0,
            deferred: 0,
            window_from: None,
        },
    ];
    let mut statement = tx.prepare(
        "SELECT source,state,checked_at,unread_pages,deferred,window_from FROM hub_catchup_sources
         WHERE provider=?1 AND host=?2 AND repository=?3 AND repository_key=?4 ORDER BY source",
    )?;
    let rows = statement
        .query_map(
            params![
                who.owner.identity.provider,
                who.owner.identity.host,
                repository,
                repository_key
            ],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, i64>(2)?,
                    row.get::<_, i64>(3)?,
                    row.get::<_, i64>(4)?,
                    row.get::<_, Option<i64>>(5)?,
                ))
            },
        )?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    for (source, state, checked_at, unread_pages, deferred, window_from) in rows {
        let parsed_source = parse_source(&source)?;
        source_coverage.retain(|entry| entry.source != parsed_source);
        source_coverage.push(CatchupSourceCoverage {
            source: parsed_source,
            state: parse_coverage(&state)?,
            checked_at: Some(checked_at),
            unread_pages: unread_pages as u64,
            deferred: deferred as u64,
            window_from,
        });
    }
    source_coverage.sort_by_key(|entry| source_name(entry.source));
    Ok(source_coverage)
}

fn sqlite_catchup_page(
    tx: &Transaction<'_>,
    who: &WorkWho,
    window: &CatchupPageWindow<'_>,
) -> Result<CatchupPage> {
    let CatchupPageWindow {
        subscriber,
        delivery_client,
        delivery,
        event_from,
        event_through,
        event_after,
        merge_from,
        merge_through,
        merge_after,
        limit,
    } = *window;
    if event_after < event_from
        || event_after > event_through
        || merge_after < merge_from
        || merge_after > merge_through
    {
        return Err(HubError::Invalid(
            "catch-up cursor is outside its delivery".into(),
        ));
    }
    let mut statement = tx.prepare(
        "SELECT seq,at,kind,subject,stream,snapshot,title,status,transition FROM (
             SELECT e.seq,e.at,e.kind,e.subject,'work' AS stream,v.snapshot,
                    NULL AS title,NULL AS status,
                    CASE WHEN e.kind='work_transition'
                         THEN json_extract(e.data,'$.transition') END AS transition
               FROM hub_events e JOIN hub_work_versions v ON v.event_seq=e.seq
               JOIN hub_work_items w ON w.id=v.work
              WHERE e.seq>?1 AND e.seq<=?2 AND w.provider=?3 AND w.host=?4
                AND ((?6 IS NOT NULL AND w.repository_id IS ?6)
                  OR (?6 IS NULL AND w.repository=?5 AND w.repository_id IS NULL))
             UNION ALL
             SELECT e.seq,e.at,e.kind,e.subject,'coordination' AS stream,NULL AS snapshot,
                    r.proposed_title,v.status,NULL AS transition
               FROM hub_events e JOIN hub_coordination_versions v ON v.event_seq=e.seq
               JOIN hub_coordination_requests r ON r.id=v.request
              WHERE e.seq>?1 AND e.seq<=?2 AND r.provider=?3 AND r.host=?4
                AND ((?6 IS NOT NULL AND r.repository_id IS ?6)
                  OR (?6 IS NULL AND r.repository=?5 AND r.repository_id IS NULL)))
         ORDER BY seq LIMIT ?7",
    )?;
    let event_rows = statement
        .query_map(
            params![
                event_after,
                event_through,
                who.owner.identity.provider,
                who.owner.identity.host,
                who.repository,
                who.repository_id,
                (limit + 1) as i64
            ],
            |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, String>(4)?,
                    row.get::<_, Option<String>>(5)?,
                    row.get::<_, Option<String>>(6)?,
                    row.get::<_, Option<String>>(7)?,
                    row.get::<_, Option<String>>(8)?,
                ))
            },
        )?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    let mut more_events = event_rows.len() > limit;
    let mut work_events = Vec::new();
    let mut coordination_events = Vec::new();
    let mut last_event = event_after;
    let mut page_payload_bytes = 0usize;
    for (seq, at, kind, subject, stream, snapshot, title, status, transition) in event_rows {
        if work_events.len() + coordination_events.len() >= limit {
            more_events = true;
            break;
        }
        let row_bytes = kind.len()
            + subject.len()
            + snapshot.as_ref().map_or(0, String::len)
            + title.as_ref().map_or(0, String::len)
            + status.as_ref().map_or(0, String::len)
            + transition.as_ref().map_or(0, String::len)
            + 128;
        if page_payload_bytes.saturating_add(row_bytes) > MAX_CATCHUP_PAGE_PAYLOAD_BYTES {
            if work_events.is_empty() && coordination_events.is_empty() {
                return Err(HubError::Unavailable(
                    "a retained catch-up work event exceeds the page byte limit".into(),
                ));
            }
            more_events = true;
            break;
        }
        page_payload_bytes += row_bytes;
        last_event = seq;
        if stream == "work" {
            work_events.push(CatchupWorkEvent {
                seq,
                at,
                kind,
                work_id: subject,
                item: json_value(snapshot.as_deref().ok_or_else(|| {
                    HubError::Unavailable("missing retained work snapshot".into())
                })?)?,
                transition: transition
                    .as_deref()
                    .and_then(work_transition::WorkTransitionKind::from_stored),
            });
        } else {
            coordination_events.push(CatchupCoordinationEvent {
                seq,
                at,
                kind,
                request_id: subject,
                title: title.ok_or_else(|| {
                    HubError::Unavailable("missing retained coordination title".into())
                })?,
                status: status.ok_or_else(|| {
                    HubError::Unavailable("missing retained coordination status".into())
                })?,
            });
        }
    }
    let next_event_after = if more_events {
        last_event
    } else {
        event_through
    };

    let repository_key = catchup_repository_key(who.repository_id);
    let repository = repository_namespace(&who.repository, who.repository_id);
    let mut statement = tx.prepare(&format!(
        "SELECT {CATCHUP_MERGE_COLUMNS} FROM hub_catchup_merges
         WHERE provider=?1 AND host=?2 AND repository=?3 AND repository_key=?4
           AND seq>?5 AND seq<=?6 ORDER BY seq LIMIT ?7"
    ))?;
    let merge_rows = statement
        .query_map(
            params![
                who.owner.identity.provider,
                who.owner.identity.host,
                repository,
                repository_key,
                merge_after,
                merge_through,
                (limit + 1) as i64
            ],
            sqlite_catchup_merge_row,
        )?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    let mut more_merges = merge_rows.len() > limit;
    let mut merges = Vec::new();
    for row in merge_rows {
        if merges.len() >= limit {
            more_merges = true;
            break;
        }
        let row_bytes = row.id.len()
            + row.source.len()
            + row.source_id.len()
            + row.title.as_ref().map_or(0, String::len)
            + row.branch.len()
            + row.base.len()
            + row.head_commit.len()
            + row.merge_commit.len()
            + row.paths.len()
            + 128;
        if page_payload_bytes.saturating_add(row_bytes) > MAX_CATCHUP_PAGE_PAYLOAD_BYTES {
            if work_events.is_empty() && coordination_events.is_empty() && merges.is_empty() {
                return Err(HubError::Unavailable(
                    "a retained catch-up merge exceeds the page byte limit".into(),
                ));
            }
            more_merges = true;
            break;
        }
        page_payload_bytes += row_bytes;
        merges.push(sqlite_catchup_merge(row)?);
    }
    let next_merge_after = if more_merges {
        merges.last().map_or(merge_after, |m| m.seq)
    } else {
        merge_through
    };
    let work_floor = tx.query_row(
        "SELECT COALESCE(MAX(event_floor_seq),0) FROM hub_work_retention
         WHERE provider=?1 AND host=?2 AND ((?4 IS NOT NULL AND repository_id IS ?4)
           OR (?4 IS NULL AND repository=?3 AND repository_id IS NULL))",
        params![
            who.owner.identity.provider,
            who.owner.identity.host,
            who.repository,
            who.repository_id
        ],
        |row| row.get(0),
    )?;
    let coordination_floor = tx.query_row(
        "SELECT COALESCE(MAX(event_floor_seq),0) FROM hub_coordination_retention
             WHERE provider=?1 AND host=?2 AND ((?4 IS NOT NULL AND repository_id IS ?4)
               OR (?4 IS NULL AND repository=?3 AND repository_id IS NULL))",
        params![
            who.owner.identity.provider,
            who.owner.identity.host,
            who.repository,
            who.repository_id
        ],
        |row| row.get(0),
    )?;
    let merge_floor = tx
        .query_row(
            "SELECT merge_floor_seq FROM hub_catchup_repositories WHERE provider=?1 AND host=?2
         AND repository=?3 AND repository_key=?4",
            params![
                who.owner.identity.provider,
                who.owner.identity.host,
                repository,
                repository_key
            ],
            |row| row.get(0),
        )
        .optional()?
        .unwrap_or(0);
    let source_coverage = sqlite_catchup_source_coverage(tx, who, &repository, repository_key)?;
    let owner_notices =
        if subscriber == HUMAN_SUBSCRIBER || event_after != event_from || merge_after != merge_from
        {
            Vec::new()
        } else {
            tx.prepare(
                "SELECT snapshot FROM hub_owner_notices
             WHERE recipient_owner=?1 AND provider=?2 AND host=?3 AND repository_id IS ?4
               AND json_extract(snapshot,'$.acknowledged_at') IS NULL
             ORDER BY id LIMIT ?5",
            )?
            .query_map(
                params![
                    who.owner.id,
                    who.owner.identity.provider,
                    who.owner.identity.host,
                    who.repository_id,
                    MAX_CATCHUP_OWNER_NOTICES as i64
                ],
                |row| row.get::<_, String>(0),
            )?
            .collect::<std::result::Result<Vec<_>, _>>()?
            .into_iter()
            .map(|snapshot| {
                let notice: crate::hub::notices::OwnerNotice = json_value(&snapshot)?;
                Ok(CatchupOwnerNotice {
                    id: notice.id,
                    source_kind: notice.source_kind,
                    created_at: notice.created_at,
                })
            })
            .collect::<Result<Vec<_>>>()?
        };
    Ok(CatchupPage {
        subscriber: subscriber.to_owned(),
        delivery_client: delivery_client.to_owned(),
        delivery: delivery.to_owned(),
        event_from,
        event_through,
        event_after,
        next_event_after,
        merge_from,
        merge_through,
        merge_after,
        next_merge_after,
        work_events,
        coordination_events,
        merges,
        retention: CatchupRetention {
            work_gap: event_from < work_floor,
            coordination_gap: event_from < coordination_floor,
            merge_gap: merge_from < merge_floor,
            event_available_from: work_floor.max(coordination_floor),
            merge_available_from: merge_floor,
        },
        source_coverage,
        owner_notices,
        complete: next_event_after == event_through && next_merge_after == merge_through,
    })
}

pub(super) fn sqlite_record_catchup_merge(
    tx: &Transaction<'_>,
    scope: &CatchupRepositoryScope,
    merge: &NewCatchupMerge,
    observed_at: i64,
) -> Result<CatchupMergeObservation> {
    scope.validate()?;
    merge.validate(observed_at)?;
    let repository_key = catchup_repository_key(scope.repository_id);
    let repository = repository_namespace(&scope.repository, scope.repository_id);
    tx.execute(
        "INSERT OR IGNORE INTO hub_catchup_repositories
            (provider,host,repository,repository_key,repository_id,next_merge_seq,
             merge_floor_seq,created_at,updated_at)
         VALUES (?1,?2,?3,?4,?5,1,0,?6,?6)",
        params![
            scope.provider,
            scope.host,
            repository,
            repository_key,
            scope.repository_id,
            observed_at
        ],
    )?;
    if merge.source == CatchupMergeSource::TrackedPublication {
        tx.execute(
            "INSERT INTO hub_catchup_sources
                (provider,host,repository,repository_key,repository_id,source,state,checked_at,unread_pages,deferred)
             VALUES (?1,?2,?3,?4,?5,'tracked_publication','incomplete',?6,1,0)
             ON CONFLICT(provider,host,repository,repository_key,source) DO UPDATE SET
                checked_at=MAX(checked_at,excluded.checked_at)",
            params![scope.provider,scope.host,repository,repository_key,scope.repository_id,observed_at],
        )?;
    }
    let existing = tx
        .query_row(
            &format!(
                "SELECT {CATCHUP_MERGE_COLUMNS} FROM hub_catchup_merges
         WHERE provider=?1 AND host=?2 AND repository=?3 AND repository_key=?4
           AND pull_number=?5 AND merge_commit=?6"
            ),
            params![
                scope.provider,
                scope.host,
                repository,
                repository_key,
                merge.pull_number,
                merge.merge_commit
            ],
            sqlite_catchup_merge_row,
        )
        .optional()?;
    if let Some(existing) = existing {
        return sqlite_catchup_merge(existing);
    }
    let seq: i64 = tx.query_row(
        "SELECT next_merge_seq FROM hub_catchup_repositories
         WHERE provider=?1 AND host=?2 AND repository=?3 AND repository_key=?4",
        params![scope.provider, scope.host, repository, repository_key],
        |row| row.get(0),
    )?;
    let id = catchup_merge_id(scope, merge.pull_number, &merge.merge_commit);
    let paths = json_string(&merge.paths)?;
    let payload_bytes = [
        merge.source_id.len(),
        merge.title.as_ref().map_or(0, String::len),
        merge.branch.len(),
        merge.base.len(),
        merge.head_commit.len(),
        merge.merge_commit.len(),
        paths.len(),
        128,
    ]
    .into_iter()
    .sum::<usize>() as i64;
    let (retained_rows, retained_bytes): (i64, i64) = tx.query_row(
        "SELECT COUNT(*),COALESCE(SUM(payload_bytes),0) FROM hub_catchup_merges
         WHERE provider=?1 AND host=?2 AND repository=?3 AND repository_key=?4",
        params![scope.provider, scope.host, repository, repository_key],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    if retained_rows >= MAX_CATCHUP_MERGE_ROWS
        || retained_bytes.saturating_add(payload_bytes) > MAX_CATCHUP_MERGE_BYTES
    {
        return Err(scope.capacity(CapacityLimit::MergeObservations));
    }
    tx.execute(
        "INSERT INTO hub_catchup_merges
            (provider,host,repository,repository_key,repository_id,seq,id,source,source_id,
             occurred_at,observed_at,title,branch,base,head_commit,merge_commit,pull_number,
             paths,paths_complete,payload_bytes,same_repository_head)
         VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19,?20,?21)",
        params![
            scope.provider,
            scope.host,
            repository,
            repository_key,
            scope.repository_id,
            seq,
            id,
            source_name(merge.source),
            merge.source_id,
            merge.occurred_at,
            observed_at,
            merge.title,
            merge.branch,
            merge.base,
            merge.head_commit,
            merge.merge_commit,
            merge.pull_number,
            paths,
            merge.paths_complete,
            payload_bytes,
            merge.same_repository_head
        ],
    )?;
    tx.execute(
        "UPDATE hub_catchup_repositories SET next_merge_seq=?5,updated_at=?6
         WHERE provider=?1 AND host=?2 AND repository=?3 AND repository_key=?4",
        params![
            scope.provider,
            scope.host,
            repository,
            repository_key,
            seq + 1,
            observed_at
        ],
    )?;
    tx.execute(
        "INSERT INTO hub_catchup_pull_commits
            (provider,host,repository,repository_key,pull_number,head_commit,merge_commit)
         VALUES (?1,?2,?3,?4,?5,?6,?7) ON CONFLICT DO NOTHING",
        params![
            scope.provider,
            scope.host,
            repository,
            repository_key,
            merge.pull_number,
            merge.head_commit,
            merge.merge_commit
        ],
    )?;
    let merged_at = merge.occurred_at.unwrap_or(observed_at);
    let base_upsert = "INSERT INTO hub_catchup_branch_merges
            (provider,host,repository,repository_key,branch,merged_at,is_base)
         VALUES (?1,?2,?3,?4,?5,?6,?7)
         ON CONFLICT (provider,host,repository,repository_key,branch)
         DO UPDATE SET merged_at=MAX(merged_at,excluded.merged_at),
                       is_base=MAX(is_base,excluded.is_base)";
    tx.execute(
        base_upsert,
        params![
            scope.provider,
            scope.host,
            repository,
            repository_key,
            merge.base,
            merged_at,
            1
        ],
    )?;
    // A branch row settles Work, so it needs a provider merge time; a tracked publication has none.
    if let (true, Some(branch_merged_at)) = (merge.same_repository_head, merge.occurred_at) {
        tx.execute(
            base_upsert,
            params![
                scope.provider,
                scope.host,
                repository,
                repository_key,
                merge.branch,
                branch_merged_at,
                0
            ],
        )?;
    }
    sqlite_catchup_merge(tx.query_row(
        &format!("SELECT {CATCHUP_MERGE_COLUMNS} FROM hub_catchup_merges WHERE id=?1"),
        [&id],
        sqlite_catchup_merge_row,
    )?)
}

const CATCHUP_BACKFILL_BATCH: usize = 100;

pub(super) fn sqlite_publication_catchup_merge(
    publication: &Publication,
    now: i64,
) -> Result<NewCatchupMerge> {
    let manifest = publication.manifest()?;
    let paths = manifest
        .changes
        .iter()
        .map(|change| change.path.clone())
        .collect::<Vec<_>>();
    tracked_publication_merge(TrackedPublicationMergeInput {
        source_id: publication.id.clone(),
        title: manifest.title.clone(),
        branch: publication.branch.clone(),
        base: publication.base.clone(),
        head_commit: publication.commit.clone(),
        merge_commit: publication.merge_commit.clone(),
        pull_number: publication.pr_number,
        paths,
        observed_at: now,
    })
}

pub(super) fn sqlite_record_publication_failure(
    tx: &Transaction<'_>,
    scope: &CatchupRepositoryScope,
    publication: &str,
    now: i64,
) -> Result<()> {
    let repository = repository_namespace(&scope.repository, scope.repository_id);
    tx.execute(
        "INSERT INTO hub_catchup_publication_failures
            (provider,host,repository,repository_key,repository_id,publication,attempts,created_at,updated_at)
         VALUES (?1,?2,?3,?4,?5,?6,1,?7,?7)
         ON CONFLICT(provider,host,repository,repository_key,publication) DO UPDATE SET
            attempts=MIN(1000000,attempts+1),updated_at=excluded.updated_at",
        params![scope.provider,scope.host,repository,catchup_repository_key(scope.repository_id),
            scope.repository_id,publication,now],
    )?;
    Ok(())
}

pub(super) fn sqlite_clear_publication_failure(
    tx: &Transaction<'_>,
    scope: &CatchupRepositoryScope,
    publication: &str,
) -> Result<()> {
    tx.execute(
        "DELETE FROM hub_catchup_publication_failures WHERE provider=?1 AND host=?2
           AND repository=?3 AND repository_key=?4 AND publication=?5",
        params![
            scope.provider,
            scope.host,
            repository_namespace(&scope.repository, scope.repository_id),
            catchup_repository_key(scope.repository_id),
            publication
        ],
    )?;
    Ok(())
}

pub(super) fn sqlite_refresh_publication_coverage(
    tx: &Transaction<'_>,
    scope: &CatchupRepositoryScope,
    now: i64,
) -> Result<()> {
    let repository = repository_namespace(&scope.repository, scope.repository_id);
    let key = catchup_repository_key(scope.repository_id);
    let complete = tx
        .query_row(
            "SELECT complete FROM hub_catchup_backfills WHERE provider=?1 AND host=?2
             AND repository=?3 AND repository_key=?4",
            params![scope.provider, scope.host, repository, key],
            |row| row.get::<_, bool>(0),
        )
        .optional()?
        .unwrap_or(false);
    let deferred: i64 = tx.query_row(
        "SELECT COUNT(*) FROM hub_catchup_publication_failures WHERE provider=?1 AND host=?2
         AND repository=?3 AND repository_key=?4",
        params![scope.provider, scope.host, repository, key],
        |row| row.get(0),
    )?;
    let state = if complete && deferred == 0 {
        "observed_only"
    } else {
        "incomplete"
    };
    tx.execute(
        "INSERT INTO hub_catchup_sources
            (provider,host,repository,repository_key,repository_id,source,state,checked_at,unread_pages,deferred)
         VALUES (?1,?2,?3,?4,?5,'tracked_publication',?6,?7,?8,?9)
         ON CONFLICT(provider,host,repository,repository_key,source) DO UPDATE SET
            state=excluded.state,checked_at=MAX(checked_at,excluded.checked_at),
            unread_pages=excluded.unread_pages,deferred=excluded.deferred",
        params![scope.provider,scope.host,repository,key,scope.repository_id,state,now,
            (!complete) as i64,deferred],
    )?;
    Ok(())
}

fn sqlite_mark_backfill_unavailable(tx: &Transaction<'_>, who: &WorkWho, now: i64) -> Result<()> {
    tx.execute(
        "INSERT INTO hub_catchup_sources
            (provider,host,repository,repository_key,repository_id,source,state,checked_at,unread_pages,deferred)
         VALUES (?1,?2,?3,?4,?5,'tracked_publication','unavailable',?6,1,0)
         ON CONFLICT(provider,host,repository,repository_key,source) DO UPDATE SET
            state='unavailable',checked_at=MAX(checked_at,excluded.checked_at),unread_pages=1",
        params![who.owner.identity.provider,who.owner.identity.host,
            repository_namespace(&who.repository,who.repository_id),catchup_repository_key(who.repository_id),
            who.repository_id,now],
    )?;
    Ok(())
}

pub(super) fn sqlite_try_backfill_catchup_publications(
    tx: &Transaction<'_>,
    who: &WorkWho,
    now: i64,
) -> Result<()> {
    tx.execute_batch("SAVEPOINT catchup_backfill")?;
    match sqlite_backfill_catchup_publications(tx, who, now) {
        Ok(()) => {
            tx.execute_batch("RELEASE catchup_backfill")?;
            Ok(())
        }
        Err(_) => {
            tx.execute_batch("ROLLBACK TO catchup_backfill; RELEASE catchup_backfill")?;
            sqlite_mark_backfill_unavailable(tx, who, now)
        }
    }
}

fn sqlite_backfill_catchup_publications(
    tx: &Transaction<'_>,
    who: &WorkWho,
    now: i64,
) -> Result<()> {
    let key = catchup_repository_key(who.repository_id);
    let repository = repository_namespace(&who.repository, who.repository_id);
    tx.execute(
        "INSERT OR IGNORE INTO hub_catchup_backfills
            (provider,host,repository,repository_key,repository_id,after_publication,complete,deferred,updated_at)
         VALUES (?1,?2,?3,?4,?5,'',0,0,?6)",
        params![who.owner.identity.provider,who.owner.identity.host,repository,key,
            who.repository_id,now],
    )?;
    let (after, complete): (String, bool) = tx.query_row(
        "SELECT after_publication,complete FROM hub_catchup_backfills
         WHERE provider=?1 AND host=?2 AND repository=?3 AND repository_key=?4",
        params![
            who.owner.identity.provider,
            who.owner.identity.host,
            repository,
            key
        ],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    if complete {
        return Ok(());
    }
    let mut statement = tx.prepare(
        "SELECT p.id,p.branch,p.base,p.commit_sha,p.merge_commit,p.pr_number
         FROM hub_publications p JOIN hub_agent_tokens t ON t.id=p.token
         JOIN hub_users u ON u.id=t.owner
         WHERE u.provider=?1 AND u.host=?2
           AND ((?4<>-1 AND t.repository_id=?4) OR (?4=-1 AND t.repository_id IS NULL AND p.repository=?3))
           AND p.merge_commit IS NOT NULL
           AND p.pr_number IS NOT NULL AND p.id>?5 ORDER BY p.id LIMIT ?6",
    )?;
    let mut rows = statement
        .query_map(
            params![
                who.owner.identity.provider,
                who.owner.identity.host,
                who.repository,
                key,
                after,
                (CATCHUP_BACKFILL_BATCH + 1) as i64
            ],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, Option<String>>(4)?,
                    row.get::<_, Option<i64>>(5)?,
                ))
            },
        )?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    let has_more = rows.len() > CATCHUP_BACKFILL_BATCH;
    rows.truncate(CATCHUP_BACKFILL_BATCH);
    let mut last = after;
    let scope = CatchupRepositoryScope {
        provider: who.owner.identity.provider.clone(),
        host: who.owner.identity.host.clone(),
        repository: who.repository.clone(),
        repository_id: who.repository_id,
    };
    for (id, branch, base, head, merge_commit, pull_number) in rows {
        last = id.clone();
        match tracked_publication_merge(TrackedPublicationMergeInput {
            source_id: id,
            title: String::new(),
            branch,
            base,
            head_commit: head,
            merge_commit,
            pull_number,
            paths: Vec::new(),
            observed_at: now,
        }) {
            Ok(mut merge) => {
                merge.title = None;
                merge.paths_complete = false;
                match sqlite_record_catchup_merge(tx, &scope, &merge, now) {
                    Ok(_) => sqlite_clear_publication_failure(tx, &scope, &merge.source_id)?,
                    Err(_) => sqlite_record_publication_failure(tx, &scope, &merge.source_id, now)?,
                }
            }
            Err(_) => sqlite_record_publication_failure(tx, &scope, &last, now)?,
        }
    }
    let deferred: i64 = tx.query_row(
        "SELECT COUNT(*) FROM hub_catchup_publication_failures WHERE provider=?1 AND host=?2
         AND repository=?3 AND repository_key=?4",
        params![
            who.owner.identity.provider,
            who.owner.identity.host,
            repository,
            key
        ],
        |row| row.get(0),
    )?;
    tx.execute(
        "UPDATE hub_catchup_backfills SET after_publication=?5,complete=?6,deferred=?7,updated_at=?8
         WHERE provider=?1 AND host=?2 AND repository=?3 AND repository_key=?4",
        params![who.owner.identity.provider,who.owner.identity.host,repository,key,last,
            !has_more,deferred,now],
    )?;
    sqlite_refresh_publication_coverage(tx, &scope, now)
}

fn catchup_event_high_water(tx: &Transaction<'_>, who: &WorkWho, minimum: i64) -> Result<i64> {
    Ok(tx.query_row(
        "SELECT MAX(value) FROM (
             SELECT COALESCE(MAX(seq),0) AS value FROM hub_events
             UNION ALL SELECT ?5
             UNION ALL SELECT COALESCE(MAX(event_floor_seq),0) FROM hub_work_retention
               WHERE provider=?1 AND host=?2 AND ((?4 IS NOT NULL AND repository_id IS ?4)
                 OR (?4 IS NULL AND repository=?3 AND repository_id IS NULL))
             UNION ALL SELECT COALESCE(MAX(snapshot_floor_seq),0) FROM hub_work_retention
               WHERE provider=?1 AND host=?2 AND ((?4 IS NOT NULL AND repository_id IS ?4)
                 OR (?4 IS NULL AND repository=?3 AND repository_id IS NULL))
             UNION ALL SELECT COALESCE(MAX(event_floor_seq),0) FROM hub_coordination_retention
               WHERE provider=?1 AND host=?2 AND ((?4 IS NOT NULL AND repository_id IS ?4)
                 OR (?4 IS NULL AND repository=?3 AND repository_id IS NULL)))",
        params![
            who.owner.identity.provider,
            who.owner.identity.host,
            who.repository,
            who.repository_id,
            minimum
        ],
        |row| row.get(0),
    )?)
}

impl SqliteStore {
    pub(super) fn repair_catchup_publication_merge(
        &self,
        repair: &CatchupPublicationRepair,
        now: i64,
    ) -> Result<CatchupPublicationRepairResult> {
        repair.validate()?;
        let mut conn = self.conn();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut publication = publication_by_id(&tx, &repair.publication)?
            .filter(|publication| publication.repository == repair.repository)
            .ok_or_else(|| HubError::Invalid("unknown publication in repository".into()))?;
        let current_merge_commit = publication.merge_commit.clone();
        let (provider, host, repository, repository_id): (String, String, String, Option<i64>) = tx
            .query_row(
                "SELECT u.provider,u.host,t.repository,t.repository_id
                 FROM hub_agent_tokens t JOIN hub_users u ON u.id=t.owner WHERE t.id=?1",
                [&publication.token],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )?;
        let scope = CatchupRepositoryScope {
            provider,
            host,
            repository,
            repository_id,
        };
        let retained_failure = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM hub_catchup_publication_failures
             WHERE provider=?1 AND host=?2 AND repository=?3 AND repository_key=?4
               AND publication=?5)",
            params![
                scope.provider,
                scope.host,
                repository_namespace(&scope.repository, scope.repository_id),
                catchup_repository_key(scope.repository_id),
                repair.publication
            ],
            |row| row.get::<_, bool>(0),
        )?;
        if !retained_failure {
            return Err(HubError::Invalid(
                "no retained catch-up projection failure for publication".into(),
            ));
        }

        let (merge, replace_invalid) = match sqlite_publication_catchup_merge(&publication, now) {
            Ok(merge) => {
                if publication.merge_commit.as_deref() != Some(repair.merge_commit.as_str()) {
                    return Err(HubError::Invalid(
                        "publication merge fact is immutable and cannot be repaired".into(),
                    ));
                }
                (merge, false)
            }
            Err(_) => {
                publication.merge_commit = Some(repair.merge_commit.clone());
                publication.updated_at = now;
                let merge = sqlite_publication_catchup_merge(&publication, now).map_err(|_| {
                    HubError::Invalid(
                        "proposed merge commit does not repair the retained projection failure"
                            .into(),
                    )
                })?;
                (merge, true)
            }
        };
        let result = CatchupPublicationRepairResult {
            publication: publication.id.clone(),
            repository: publication.repository.clone(),
            previous_merge_commit_sha256: current_merge_commit
                .as_deref()
                .map(|value| lower_hex_of(value.as_bytes())),
            proposed_merge_commit: repair.merge_commit.clone(),
            applied: repair.apply,
        };
        if !repair.apply {
            tx.commit()?;
            return Ok(result);
        }
        if replace_invalid {
            tx.execute(
                "UPDATE hub_publications SET merge_commit=?2,updated_at=?3 WHERE id=?1",
                params![
                    publication.id,
                    publication.merge_commit,
                    publication.updated_at
                ],
            )?;
        }
        let observation = sqlite_record_catchup_merge(&tx, &scope, &merge, now)?;
        if observation.pull_number != merge.pull_number
            || observation.merge_commit != repair.merge_commit
        {
            return Err(HubError::Unavailable(
                "catch-up publication repair did not retain the exact projection".into(),
            ));
        }
        let deleted = tx.execute(
            "DELETE FROM hub_catchup_publication_failures WHERE provider=?1 AND host=?2
             AND repository=?3 AND repository_key=?4 AND publication=?5",
            params![
                scope.provider,
                scope.host,
                repository_namespace(&scope.repository, scope.repository_id),
                catchup_repository_key(scope.repository_id),
                publication.id
            ],
        )?;
        if deleted != 1 {
            return Err(HubError::Unavailable(
                "retained catch-up projection failure changed during repair".into(),
            ));
        }
        sqlite_refresh_publication_coverage(&tx, &scope, now)?;
        if replace_invalid {
            append(
                &tx,
                &Event::publication_merge_corrected(
                    &publication.repository,
                    &publication.id,
                    current_merge_commit.as_deref(),
                    &repair.merge_commit,
                )?,
            )?;
        }
        tx.commit()?;
        Ok(result)
    }

    pub(super) fn record_catchup_merge(
        &self,
        scope: &CatchupRepositoryScope,
        merge: &NewCatchupMerge,
        observed_at: i64,
    ) -> Result<CatchupMergeObservation> {
        let mut conn = self.conn();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let observation = sqlite_record_catchup_merge(&tx, scope, merge, observed_at)?;
        tx.commit()?;
        Ok(observation)
    }

    pub(super) fn catchup_merge_known(
        &self,
        scope: &CatchupRepositoryScope,
        pull_number: i64,
        merge_commit: Option<&str>,
    ) -> Result<bool> {
        scope.validate()?;
        if pull_number < 1 {
            return Err(HubError::Invalid("pull number must be positive".into()));
        }
        let conn = self.conn();
        let repository = repository_namespace(&scope.repository, scope.repository_id);
        Ok(conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM hub_catchup_merges WHERE provider=?1 AND host=?2
             AND repository=?3 AND repository_key=?4 AND pull_number=?5
             AND (?6 IS NULL OR merge_commit=?6))",
            params![
                scope.provider,
                scope.host,
                repository,
                catchup_repository_key(scope.repository_id),
                pull_number,
                merge_commit
            ],
            |row| row.get(0),
        )?)
    }

    pub(super) fn catchup_merges_for_pull(
        &self,
        scope: &CatchupRepositoryScope,
        pull_number: i64,
    ) -> Result<Vec<CatchupMergeObservation>> {
        scope.validate()?;
        if pull_number < 1 {
            return Err(HubError::Invalid("pull number must be positive".into()));
        }
        let conn = self.conn();
        let mut statement = conn.prepare(&format!(
            "SELECT {CATCHUP_MERGE_COLUMNS} FROM hub_catchup_merges
            WHERE provider=?1 AND host=?2 AND repository=?3 AND repository_key=?4 AND pull_number=?5
            ORDER BY merge_commit COLLATE BINARY LIMIT 17"
        ))?;
        let rows = statement.query_map(
            params![
                scope.provider,
                scope.host,
                repository_namespace(&scope.repository, scope.repository_id),
                catchup_repository_key(scope.repository_id),
                pull_number
            ],
            sqlite_catchup_merge_row,
        )?;
        rows.map(|row| sqlite_catchup_merge(row?)).collect()
    }

    pub(super) fn catchup_branch_merges(
        &self,
        scope: &CatchupRepositoryScope,
        branches: &[String],
        per_branch: usize,
    ) -> Result<BranchMergeRows> {
        scope.validate()?;
        let conn = self.conn();
        let repository = repository_namespace(&scope.repository, scope.repository_id);
        let key = catchup_repository_key(scope.repository_id);
        let mut merges = conn.prepare(
            "SELECT pull_number,head_commit,occurred_at,same_repository_head FROM hub_catchup_merges
             WHERE provider=?1 AND host=?2 AND repository=?3 AND repository_key=?4 AND branch=?5
             ORDER BY occurred_at IS NULL, occurred_at DESC, pull_number DESC LIMIT ?6",
        )?;
        let mut base = conn.prepare(
            "SELECT 1 FROM hub_catchup_branch_merges
             WHERE provider=?1 AND host=?2 AND repository=?3 AND repository_key=?4
               AND branch=?5 AND is_base=1",
        )?;
        let (mut rows, mut bases) = (Vec::new(), BTreeSet::new());
        for branch in branches.iter().collect::<BTreeSet<_>>() {
            let args = params![scope.provider, scope.host, repository, key, branch];
            let limit = i64::try_from(per_branch).unwrap_or(i64::MAX);
            for row in merges.query_map(
                params![scope.provider, scope.host, repository, key, branch, limit],
                |row| {
                    Ok(BranchMerge {
                        pull_number: row.get(0)?,
                        head_commit: row.get(1)?,
                        occurred_at: row.get(2)?,
                        same_repository_head: row.get(3)?,
                    })
                },
            )? {
                rows.push((branch.clone(), row?));
            }
            if base.exists(args)? {
                bases.insert(branch.clone());
            }
        }
        Ok((rows, bases))
    }

    pub(super) fn record_catchup_source_status(
        &self,
        scope: &CatchupRepositoryScope,
        status: &CatchupSourceStatus,
    ) -> Result<()> {
        scope.validate()?;
        status.validate()?;
        let conn = self.conn();
        let repository = repository_namespace(&scope.repository, scope.repository_id);
        conn.execute(
            "INSERT OR IGNORE INTO hub_catchup_sources
                (provider,host,repository,repository_key,repository_id,source,state,checked_at,unread_pages,deferred)
             VALUES (?1,?2,?3,?4,?5,'tracked_publication','incomplete',?6,1,0)",
            params![scope.provider,scope.host,repository,catchup_repository_key(scope.repository_id),
                scope.repository_id,status.checked_at],
        )?;
        conn.execute(
            "INSERT INTO hub_catchup_sources
                (provider,host,repository,repository_key,repository_id,source,state,checked_at,unread_pages,deferred,window_from)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11)
             ON CONFLICT(provider,host,repository,repository_key,source) DO UPDATE SET
                state=excluded.state,checked_at=excluded.checked_at,unread_pages=excluded.unread_pages,
                deferred=excluded.deferred,window_from=excluded.window_from WHERE excluded.checked_at>=hub_catchup_sources.checked_at",
            params![scope.provider,scope.host,repository,catchup_repository_key(scope.repository_id),
                scope.repository_id,source_name(status.source),coverage_name(status.state),status.checked_at,
                status.unread_pages as i64,status.deferred as i64,status.window_from],
        )?;
        Ok(())
    }

    pub(super) fn work_catchup_preview(
        &self,
        token: &str,
        query: &CatchupPreviewQuery,
        now: i64,
    ) -> Result<CatchupPreview> {
        query.validate()?;
        let mut conn = self.conn();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let who = work_who(&tx, token, now)?;
        sqlite_try_backfill_catchup_publications(&tx, &who, now)?;
        let repository_key = catchup_repository_key(who.repository_id);
        let repository = repository_namespace(&who.repository, who.repository_id);
        let subscriber_token = (query.subscriber != HUMAN_SUBSCRIBER).then(|| who.token.clone());
        let (event_ack, merge_ack) = tx
            .query_row(
                "SELECT event_cursor,merge_cursor FROM hub_catchup_acks WHERE owner=?1
                 AND subscriber_token IS ?2 AND subscriber=?3 AND provider=?4 AND host=?5
                 AND repository=?6 AND repository_key=?7",
                params![
                    who.owner.id,
                    subscriber_token,
                    query.subscriber,
                    who.owner.identity.provider,
                    who.owner.identity.host,
                    repository,
                    repository_key
                ],
                |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)),
            )
            .optional()?
            .unwrap_or((0, 0));
        let event_through = catchup_event_high_water(&tx, &who, event_ack)?;
        let merge_through = tx
            .query_row(
                "SELECT next_merge_seq-1 FROM hub_catchup_repositories WHERE provider=?1
                 AND host=?2 AND repository=?3 AND repository_key=?4",
                params![
                    who.owner.identity.provider,
                    who.owner.identity.host,
                    repository,
                    repository_key
                ],
                |row| row.get::<_, i64>(0),
            )
            .optional()?
            .unwrap_or(merge_ack)
            .max(merge_ack);
        let page = sqlite_catchup_page(
            &tx,
            &who,
            &CatchupPageWindow {
                subscriber: &query.subscriber,
                delivery_client: "",
                delivery: "",
                event_from: event_ack,
                event_through,
                event_after: event_ack,
                merge_from: merge_ack,
                merge_through,
                merge_after: merge_ack,
                limit: CATCHUP_PREVIEW_LIMIT,
            },
        )?;
        tx.commit()?;
        Ok(CatchupPreview::from_page(page))
    }

    pub(super) fn work_catchup(
        &self,
        token: &str,
        query: &CatchupQuery,
        now: i64,
    ) -> Result<CatchupPage> {
        query.validate()?;
        let mut conn = self.conn();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let who = work_who(&tx, token, now)?;
        let repository_key = catchup_repository_key(who.repository_id);
        let repository = repository_namespace(&who.repository, who.repository_id);
        let subscriber_token = (query.subscriber != HUMAN_SUBSCRIBER).then(|| who.token.clone());
        if let Some(delivery) = &query.delivery {
            let row = tx
                .query_row(
                    "SELECT event_from,event_through,merge_from,merge_through,page_event_after,
                        page_merge_after,next_event_after,next_merge_after,page
                 FROM hub_catchup_deliveries WHERE id=?1 AND owner=?2 AND subscriber_token IS ?3
                   AND subscriber=?4 AND provider=?5 AND host=?6 AND repository=?7
                   AND repository_key=?8 AND delivery_client=?9 AND updated_at>=?10",
                    params![
                        delivery,
                        who.owner.id,
                        subscriber_token,
                        query.subscriber,
                        who.owner.identity.provider,
                        who.owner.identity.host,
                        repository,
                        repository_key,
                        query.delivery_client,
                        now.saturating_sub(86_400)
                    ],
                    |row| {
                        Ok((
                            row.get::<_, i64>(0)?,
                            row.get::<_, i64>(1)?,
                            row.get::<_, i64>(2)?,
                            row.get::<_, i64>(3)?,
                            row.get::<_, i64>(4)?,
                            row.get::<_, i64>(5)?,
                            row.get::<_, i64>(6)?,
                            row.get::<_, i64>(7)?,
                            row.get::<_, String>(8)?,
                        ))
                    },
                )
                .optional()?
                .ok_or_else(|| HubError::Invalid("unknown catch-up delivery".into()))?;
            let event_after = query.event_after.unwrap();
            let event_through = query.event_through.unwrap();
            let merge_after = query.merge_after.unwrap();
            let merge_through = query.merge_through.unwrap();
            if event_through != row.1 || merge_through != row.3 {
                return Err(HubError::Invalid("catch-up watermark changed".into()));
            }
            if event_after == row.4 && merge_after == row.5 {
                return json_value(&row.8);
            }
            if event_after != row.6 || merge_after != row.7 {
                return Err(HubError::Invalid(
                    "catch-up continuation skipped a page".into(),
                ));
            }
            let page = sqlite_catchup_page(
                &tx,
                &who,
                &CatchupPageWindow {
                    subscriber: &query.subscriber,
                    delivery_client: &query.delivery_client,
                    delivery,
                    event_from: row.0,
                    event_through: row.1,
                    event_after,
                    merge_from: row.2,
                    merge_through: row.3,
                    merge_after,
                    limit: query.limit,
                },
            )?;
            let serialized = json_string(&page)?;
            check_work_delivery_page(&serialized)?;
            sqlite_check_catchup_delivery_capacity(
                &tx,
                &who,
                &repository,
                repository_key,
                subscriber_token.as_deref(),
                row.8.len() as i64,
                serialized.len() as i64,
            )?;
            tx.execute(
                "UPDATE hub_catchup_deliveries SET page_event_after=?2,page_merge_after=?3,
                    next_event_after=?4,next_merge_after=?5,page=?6,complete=?7,updated_at=?8
                 WHERE id=?1",
                params![
                    delivery,
                    event_after,
                    merge_after,
                    page.next_event_after,
                    page.next_merge_after,
                    serialized,
                    page.complete,
                    now
                ],
            )?;
            tx.commit()?;
            return Ok(page);
        }

        sqlite_try_backfill_catchup_publications(&tx, &who, now)?;
        tx.execute(
            "DELETE FROM hub_catchup_deliveries WHERE owner=?1 AND provider=?2 AND host=?3
             AND repository=?4 AND repository_key=?5 AND updated_at<?6",
            params![
                who.owner.id,
                who.owner.identity.provider,
                who.owner.identity.host,
                repository,
                repository_key,
                now.saturating_sub(86_400)
            ],
        )?;
        let cursor = tx
            .query_row(
                "SELECT event_cursor,merge_cursor FROM hub_catchup_acks WHERE owner=?1
                 AND subscriber_token IS ?2 AND subscriber=?3 AND provider=?4 AND host=?5
                 AND repository=?6 AND repository_key=?7",
                params![
                    who.owner.id,
                    subscriber_token,
                    query.subscriber,
                    who.owner.identity.provider,
                    who.owner.identity.host,
                    repository,
                    repository_key
                ],
                |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)),
            )
            .optional()?
            .unwrap_or((0, 0));
        tx.execute(
            "UPDATE hub_catchup_deliveries SET superseded=1,updated_at=?8
             WHERE owner=?1 AND subscriber_token IS ?2 AND subscriber=?3 AND provider=?4
               AND host=?5 AND repository=?6 AND repository_key=?7 AND acknowledged=0
               AND superseded=0 AND (event_from<>?9 OR merge_from<>?10)",
            params![
                who.owner.id,
                subscriber_token,
                query.subscriber,
                who.owner.identity.provider,
                who.owner.identity.host,
                repository,
                repository_key,
                now,
                cursor.0,
                cursor.1
            ],
        )?;

        let existing: Option<(String, String)> = tx
            .query_row(
                "SELECT id,page
             FROM hub_catchup_deliveries WHERE owner=?1 AND subscriber_token IS ?2
               AND subscriber=?3 AND provider=?4 AND host=?5 AND repository=?6
               AND repository_key=?7 AND delivery_client=?8 AND acknowledged=0 AND superseded=0
               ORDER BY created_at DESC,id DESC LIMIT 1",
                params![
                    who.owner.id,
                    subscriber_token,
                    query.subscriber,
                    who.owner.identity.provider,
                    who.owner.identity.host,
                    repository,
                    repository_key,
                    query.delivery_client
                ],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        let (delivery, event_from, event_through, merge_from, merge_through, is_new) =
            if let Some((delivery, page)) = existing {
                tx.execute(
                    "UPDATE hub_catchup_deliveries SET updated_at=?2 WHERE id=?1",
                    params![delivery, now],
                )?;
                let mut page: CatchupPage = json_value(&page)?;
                page.source_coverage =
                    sqlite_catchup_source_coverage(&tx, &who, &repository, repository_key)?;
                tx.commit()?;
                return Ok(page);
            } else {
                let active_total: i64 = tx.query_row(
                    "SELECT COUNT(*) FROM hub_catchup_deliveries WHERE owner=?1 AND provider=?2
                 AND host=?3 AND repository=?4 AND repository_key=?5 AND acknowledged=0
                 AND superseded=0",
                    params![
                        who.owner.id,
                        who.owner.identity.provider,
                        who.owner.identity.host,
                        repository,
                        repository_key
                    ],
                    |row| row.get(0),
                )?;
                let (active_class, class_limit, active_group, group_limit) =
                    if subscriber_token.is_none() {
                        let count = tx.query_row(
                        "SELECT COUNT(*) FROM hub_catchup_deliveries WHERE owner=?1 AND provider=?2
                         AND host=?3 AND repository=?4 AND repository_key=?5
                         AND subscriber_token IS NULL AND acknowledged=0 AND superseded=0",
                        params![
                            who.owner.id,
                            who.owner.identity.provider,
                            who.owner.identity.host,
                            repository,
                            repository_key
                        ],
                        |row| row.get::<_, i64>(0),
                    )?;
                        (
                            count,
                            MAX_ACTIVE_HUMAN_DELIVERIES,
                            active_total,
                            MAX_ACTIVE_CATCHUP_DELIVERIES,
                        )
                    } else {
                        let token_count = tx.query_row(
                        "SELECT COUNT(*) FROM hub_catchup_deliveries WHERE owner=?1 AND provider=?2
                         AND host=?3 AND repository=?4 AND repository_key=?5
                         AND subscriber_token=?6 AND acknowledged=0 AND superseded=0",
                        params![
                            who.owner.id,
                            who.owner.identity.provider,
                            who.owner.identity.host,
                            repository,
                            repository_key,
                            who.token
                        ],
                        |row| row.get::<_, i64>(0),
                    )?;
                        let agent_count = tx.query_row(
                        "SELECT COUNT(*) FROM hub_catchup_deliveries WHERE owner=?1 AND provider=?2
                             AND host=?3 AND repository=?4 AND repository_key=?5
                             AND subscriber_token IS NOT NULL AND acknowledged=0 AND superseded=0",
                        params![
                            who.owner.id,
                            who.owner.identity.provider,
                            who.owner.identity.host,
                            repository,
                            repository_key
                        ],
                        |row| row.get::<_, i64>(0),
                    )?;
                        (
                            token_count,
                            MAX_ACTIVE_AGENT_DELIVERIES_PER_TOKEN,
                            agent_count,
                            MAX_ACTIVE_AGENT_DELIVERIES,
                        )
                    };
                if active_class >= class_limit
                    || active_group >= group_limit
                    || active_total >= MAX_ACTIVE_CATCHUP_DELIVERIES
                {
                    return Err(who.capacity(CapacityLimit::CatchupDeliveries));
                }
                let event_through = catchup_event_high_water(&tx, &who, cursor.0)?;
                let merge_through = tx
                    .query_row(
                        "SELECT next_merge_seq-1 FROM hub_catchup_repositories WHERE provider=?1
                 AND host=?2 AND repository=?3 AND repository_key=?4",
                        params![
                            who.owner.identity.provider,
                            who.owner.identity.host,
                            repository,
                            repository_key
                        ],
                        |row| row.get(0),
                    )
                    .optional()?
                    .unwrap_or(cursor.1)
                    .max(cursor.1);
                (
                    new_id("cup")?,
                    cursor.0,
                    event_through,
                    cursor.1,
                    merge_through,
                    true,
                )
            };
        let page = sqlite_catchup_page(
            &tx,
            &who,
            &CatchupPageWindow {
                subscriber: &query.subscriber,
                delivery_client: &query.delivery_client,
                delivery: &delivery,
                event_from,
                event_through,
                event_after: event_from,
                merge_from,
                merge_through,
                merge_after: merge_from,
                limit: query.limit,
            },
        )?;
        let serialized = json_string(&page)?;
        check_work_delivery_page(&serialized)?;
        let previous_bytes = if is_new {
            0
        } else {
            tx.query_row(
                "SELECT length(CAST(page AS BLOB)) FROM hub_catchup_deliveries WHERE id=?1",
                [&delivery],
                |row| row.get(0),
            )?
        };
        sqlite_check_catchup_delivery_capacity(
            &tx,
            &who,
            &repository,
            repository_key,
            subscriber_token.as_deref(),
            previous_bytes,
            serialized.len() as i64,
        )?;
        if is_new {
            tx.execute(
                "INSERT INTO hub_catchup_deliveries
                    (id,owner,subscriber_token,subscriber,provider,host,repository,repository_key,
                     repository_id,event_from,event_through,merge_from,merge_through,page_event_after,
                     page_merge_after,next_event_after,next_merge_after,page,complete,created_at,updated_at,
                     delivery_client)
                 VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?10,?12,?14,?15,?16,?17,?18,?18,?19)",
                params![delivery,who.owner.id,subscriber_token,query.subscriber,who.owner.identity.provider,
                    who.owner.identity.host,repository,repository_key,who.repository_id,event_from,
                    event_through,merge_from,merge_through,page.next_event_after,page.next_merge_after,
                    serialized,page.complete,now,query.delivery_client],
            )?;
        } else {
            tx.execute(
                "UPDATE hub_catchup_deliveries SET page_event_after=?2,page_merge_after=?3,
                    next_event_after=?4,next_merge_after=?5,page=?6,complete=?7,updated_at=?8 WHERE id=?1",
                params![delivery,event_from,merge_from,page.next_event_after,page.next_merge_after,
                    serialized,page.complete,now],
            )?;
        }
        let pruned = {
            let mut statement=tx.prepare(
            "DELETE FROM hub_catchup_deliveries WHERE owner=?1 AND subscriber_token IS ?2
             AND subscriber=?3 AND delivery_client=?4 AND provider=?5 AND host=?6
             AND repository=?7 AND repository_key=?8 AND (acknowledged=1 OR superseded=1) AND id NOT IN
                (SELECT id FROM hub_catchup_deliveries WHERE owner=?1 AND subscriber_token IS ?2
                 AND subscriber=?3 AND delivery_client=?4 AND provider=?5 AND host=?6
                 AND repository=?7 AND repository_key=?8 AND (acknowledged=1 OR superseded=1)
                 ORDER BY updated_at DESC,id DESC LIMIT 8) RETURNING created_at",
        )?;
            statement
                .query_map(
                    params![
                        who.owner.id,
                        subscriber_token,
                        query.subscriber,
                        query.delivery_client,
                        who.owner.identity.provider,
                        who.owner.identity.host,
                        repository,
                        repository_key
                    ],
                    |r| r.get::<_, i64>(0),
                )?
                .collect::<std::result::Result<Vec<_>, _>>()?
        };
        if let (Some(first), Some(last)) = (pruned.iter().min(), pruned.iter().max()) {
            tx.execute("INSERT INTO hub_value_delivery_pruning(provider,host,repository,repository_key,first_pruned_at,last_pruned_at) VALUES(?1,?2,?3,?4,?5,?6) ON CONFLICT(provider,host,repository,repository_key) DO UPDATE SET first_pruned_at=MIN(first_pruned_at,excluded.first_pruned_at),last_pruned_at=MAX(last_pruned_at,excluded.last_pruned_at)",params![who.owner.identity.provider,who.owner.identity.host,repository,repository_key,first,last])?;
        }

        tx.commit()?;
        Ok(page)
    }

    pub(super) fn work_catchup_ack(
        &self,
        token: &str,
        ack: &CatchupAck,
        now: i64,
    ) -> Result<CatchupAckResult> {
        ack.validate()?;
        let mut conn = self.conn();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let who = work_who(&tx, token, now)?;
        let repository_key = catchup_repository_key(who.repository_id);
        let repository = repository_namespace(&who.repository, who.repository_id);
        let row = tx.query_row(
            "SELECT subscriber_token,subscriber,event_from,event_through,merge_from,merge_through,acknowledged
             FROM hub_catchup_deliveries WHERE id=?1 AND owner=?2 AND provider=?3 AND host=?4
               AND repository=?5 AND repository_key=?6 AND complete=1
               AND (subscriber_token IS NULL OR subscriber_token=?7) AND updated_at>=?8",
            params![ack.delivery,who.owner.id,who.owner.identity.provider,who.owner.identity.host,
                repository,repository_key,who.token,now.saturating_sub(86_400)],
            |row| Ok((row.get::<_,Option<String>>(0)?,row.get::<_,String>(1)?,row.get::<_,i64>(2)?,
                row.get::<_,i64>(3)?,row.get::<_,i64>(4)?,row.get::<_,i64>(5)?,row.get::<_,bool>(6)?)),
        ).optional()?.ok_or_else(|| HubError::Invalid("catch-up delivery is unknown or incomplete".into()))?;
        if ack.expected_event_from != row.2 || ack.expected_merge_from != row.4 {
            return Err(HubError::Invalid(
                "catch-up acknowledgement does not match delivery".into(),
            ));
        }
        let current = tx
            .query_row(
                "SELECT event_cursor,merge_cursor FROM hub_catchup_acks WHERE owner=?1
             AND subscriber_token IS ?2 AND subscriber=?3 AND provider=?4 AND host=?5
             AND repository=?6 AND repository_key=?7",
                params![
                    who.owner.id,
                    row.0,
                    row.1,
                    who.owner.identity.provider,
                    who.owner.identity.host,
                    repository,
                    repository_key
                ],
                |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)),
            )
            .optional()?
            .unwrap_or((0, 0));
        let status = if row.6 {
            CatchupAckStatus::AlreadyAcknowledged
        } else if current != (row.2, row.4) {
            CatchupAckStatus::Conflict
        } else {
            let changed = tx.execute(
                "UPDATE hub_catchup_acks SET event_cursor=?8,merge_cursor=?9,updated_at=?10
                 WHERE owner=?1 AND subscriber_token IS ?2 AND subscriber=?3 AND provider=?4
                   AND host=?5 AND repository=?6 AND repository_key=?7",
                params![
                    who.owner.id,
                    row.0,
                    row.1,
                    who.owner.identity.provider,
                    who.owner.identity.host,
                    repository,
                    repository_key,
                    row.3,
                    row.5,
                    now
                ],
            )?;
            if changed == 0 {
                tx.execute(
                    "INSERT INTO hub_catchup_acks
                        (owner,subscriber_token,subscriber,provider,host,repository,repository_key,
                         repository_id,event_cursor,merge_cursor,updated_at)
                     VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11)",
                    params![
                        who.owner.id,
                        row.0,
                        row.1,
                        who.owner.identity.provider,
                        who.owner.identity.host,
                        repository,
                        repository_key,
                        who.repository_id,
                        row.3,
                        row.5,
                        now
                    ],
                )?;
            }
            tx.execute(
                "UPDATE hub_catchup_deliveries SET acknowledged=1,ack_actor=?2,updated_at=?3 WHERE id=?1",
                params![ack.delivery, who.token, now],
            )?;
            CatchupAckStatus::Advanced
        };
        let current = if status == CatchupAckStatus::Advanced {
            (row.3, row.5)
        } else {
            current
        };
        tx.commit()?;
        Ok(CatchupAckResult {
            status,
            event_through: row.3,
            merge_through: row.5,
            current_event_ack: current.0,
            current_merge_ack: current.1,
        })
    }
}

impl SqliteStore {
    pub(super) fn recent_branch_merges(
        &self,
        scope: &CatchupRepositoryScope,
        since: i64,
        until: i64,
        limit: usize,
    ) -> Result<(Vec<RecentMergeRow>, bool)> {
        scope.validate()?;
        let conn = self.conn();
        let repository = repository_namespace(&scope.repository, scope.repository_id);
        let key = catchup_repository_key(scope.repository_id);
        let fetch = i64::try_from(limit.saturating_add(1)).unwrap_or(i64::MAX);
        let mut statement = conn.prepare(
            "SELECT w.id, m.pull_number, m.occurred_at, l.number IS NOT NULL, m.branch
             FROM hub_catchup_merges m
             JOIN hub_work_items w ON (w.branch = m.branch
                 OR m.branch IN (SELECT value FROM json_each(w.snapshot,'$.branches')))
               AND m.occurred_at >= w.created_at
             LEFT JOIN hub_work_pr_links l ON l.work = w.id AND m.branch = w.branch
             WHERE m.provider=?1 AND m.host=?2 AND m.repository=?3 AND m.repository_key=?4
               AND m.same_repository_head = ?5 AND m.occurred_at >= ?6 AND m.occurred_at <= ?7
               AND w.provider=?1 AND w.host=?2 AND w.repository=?8 AND w.repository_id IS ?9
               AND (l.number = m.pull_number OR (l.number IS NULL AND NOT EXISTS (
                 SELECT 1 FROM hub_catchup_merges o
                 WHERE o.provider=m.provider AND o.host=m.host AND o.repository=m.repository
                   AND o.repository_key=m.repository_key AND o.branch=m.branch
                   AND o.same_repository_head = 1 AND o.pull_number <> m.pull_number
                   AND o.occurred_at >= w.created_at)
                 AND NOT EXISTS (SELECT 1 FROM hub_catchup_branch_merges b
                   WHERE b.provider=m.provider AND b.host=m.host AND b.repository=m.repository
                     AND b.repository_key=m.repository_key AND b.branch=m.branch AND b.is_base=1)))
             ORDER BY m.occurred_at DESC, m.pull_number DESC, w.id ASC LIMIT ?10",
        )?;
        let mut rows = statement
            .query_map(
                params![
                    scope.provider,
                    scope.host,
                    repository,
                    key,
                    1,
                    since,
                    until,
                    scope.repository,
                    scope.repository_id,
                    fetch
                ],
                |row| {
                    Ok(RecentMergeRow {
                        work_id: row.get(0)?,
                        pull_number: row.get(1)?,
                        merged_at: row.get(2)?,
                        explicit_link: row.get(3)?,
                        branch: row.get(4)?,
                    })
                },
            )?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        let complete = rows.len() <= limit;
        rows.truncate(limit);
        Ok((rows, complete))
    }
}
