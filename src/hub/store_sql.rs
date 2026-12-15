//! SQL shared by the SQLite and PostgreSQL stores, written once in PostgreSQL form (`$N`
//! placeholders). SQLite takes the same statement through [`sqlite`]. See
//! `docs/design/store-consolidation.md` for the order in which more statements move here.
use std::borrow::Cow;

pub const GET_SETTING: &str = "SELECT value FROM hub_settings WHERE key = $1";
pub const SET_SETTING: &str = "INSERT INTO hub_settings (key, value, updated_at, updated_by) \
     VALUES ($1, $2, $3, $4) \
     ON CONFLICT (key) DO UPDATE SET value = $2, updated_at = $3, updated_by = $4";
pub const CREATE_SETTING: &str = "INSERT INTO hub_settings (key, value, updated_at, updated_by) \
     VALUES ($1, $2, $3, $4) ON CONFLICT (key) DO NOTHING";

pub const WORK_PR_LINK_SELECT: &str = "SELECT snapshot FROM hub_work_pr_links WHERE work=$1";
pub const WORK_PR_LINK_UPSERT: &str = "INSERT INTO hub_work_pr_links \
     (work,snapshot,number,head_sha) VALUES ($1,$2,$3,$4) \
     ON CONFLICT(work) DO UPDATE SET snapshot=excluded.snapshot, \
     number=excluded.number,head_sha=excluded.head_sha";
pub const WORK_PR_LINK_DELETE: &str = "DELETE FROM hub_work_pr_links WHERE work=$1";
pub const WORK_DECLARATIONS_SNAPSHOT_SELECT: &str =
    "SELECT snapshot FROM hub_work_declarations WHERE work=$1";
pub const WORK_DECLARATIONS_SELECT: &str =
    "SELECT snapshot,event_seq FROM hub_work_declarations WHERE work=$1";
pub const WORK_OP_SELECT: &str = "SELECT o.request,v.snapshot,o.event_seq \
     FROM hub_work_checkpoint_ops o \
     JOIN hub_work_versions v ON v.work=o.work AND v.event_seq=o.event_seq \
     WHERE o.work=$1 AND o.operation_id=$2";
pub const WORK_OP_INSERT: &str = "INSERT INTO hub_work_checkpoint_ops \
     (work,operation_id,request,event_seq) VALUES ($1,$2,$3,$4)";
pub const WORK_MERGE_PROMPT_INSERT: &str = "INSERT INTO hub_work_merge_prompts \
     (work, audience, delivered_at) VALUES ($1, $2, $3) ON CONFLICT DO NOTHING";
pub const WORK_RESERVATION_COLUMNS_SELECT: &str =
    "SELECT terminal_outcome, reservation_basis FROM hub_work_items WHERE id = $1";
pub const WORK_PARTICIPANT_DELETE: &str =
    "DELETE FROM hub_work_participants WHERE work = $1 AND token = $2 AND session = $3";
pub const WORK_PARTICIPANT_DEMOTE_LEAD: &str = "UPDATE hub_work_participants \
     SET role = 'helper', updated_at = $2 WHERE work = $1 AND role = 'lead'";
pub const WORK_PARTICIPANT_UPSERT_LEAD: &str = "INSERT INTO hub_work_participants \
     (work, token, owner, agent, session, role, generation, created_at, updated_at) \
     VALUES ($1, $2, $3, $4, $5, 'lead', $6, $7, $7) \
     ON CONFLICT (work, token, session) DO UPDATE SET role = 'lead', \
     owner = excluded.owner, agent = excluded.agent, \
     generation = excluded.generation, updated_at = excluded.updated_at";
pub const WORK_MISSING_CHECKPOINT_RECEIPT: &str = "SELECT EXISTS(SELECT 1 FROM hub_work_versions v \
     JOIN hub_events e ON e.seq=v.event_seq \
     WHERE v.work=$1 AND v.event_seq>$2 AND e.kind='work_checkpoint' \
     AND NOT EXISTS(SELECT 1 FROM hub_work_checkpoint_ops o \
         WHERE o.work=v.work AND o.event_seq=v.event_seq))";
pub const WORK_VERSION_EXISTS_UP_TO: &str =
    "SELECT 1 FROM hub_work_versions WHERE work = $1 AND event_seq = $2 AND event_seq <= $3";

pub const WORK_DECLARATIONS_EXISTS: &str =
    "SELECT EXISTS(SELECT 1 FROM hub_work_declarations WHERE work=$1)";
pub const WORK_DECLARATIONS_UPDATE: &str =
    "UPDATE hub_work_declarations SET snapshot=$2,event_seq=$3 WHERE work=$1";
pub const WORK_DEPENDENCY_NOTICE_SELECT: &str =
    "SELECT snapshot,event_seq FROM hub_work_dependency_notices WHERE work=$1";
pub const WORK_DEPENDENCY_NOTICE_UPSERT: &str = "INSERT INTO hub_work_dependency_notices(work,event_seq,snapshot) VALUES ($1,$2,$3) \
     ON CONFLICT(work) DO UPDATE SET event_seq=excluded.event_seq,snapshot=excluded.snapshot";
pub const SESSION_DEPENDENCY_CURSOR_UPDATE: &str =
    "UPDATE hub_sessions SET dependency_notice_cursor=$3 WHERE token=$1 AND session=$2";

pub const SKILL_ADOPTION_SELECT: &str = "SELECT repository, source, lock_json, default_branch, observed_at, reported_by, \
     local_skills, repository_scope \
     FROM hub_skill_adoptions WHERE repository_scope = $1";
pub const SKILL_ADOPTION_UPSERT: &str = "INSERT INTO hub_skill_adoptions \
     (repository, source, lock_json, default_branch, observed_at, reported_by, \
      local_skills, repository_scope) \
     VALUES ($1, $2, $3, $4, $5, $6, $7, $8) \
     ON CONFLICT (repository_scope) DO UPDATE SET repository = excluded.repository, \
      source = excluded.source, \
      lock_json = excluded.lock_json, default_branch = excluded.default_branch, \
      observed_at = excluded.observed_at, reported_by = excluded.reported_by, \
      local_skills = excluded.local_skills \
     WHERE excluded.source = 'default_branch' \
        OR hub_skill_adoptions.source <> 'default_branch'";
pub const SKILL_EVIDENCE_INSERT: &str = "INSERT INTO hub_skill_evidence (id, repository, branch, run_id, skill, skill_sha256, \
     gate, kind, head_sha, assurance, summary, url, pull_request, detail, token_id, \
     session, agent, recorded_at, repository_scope) \
     VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16, $17, $18, $19)";
pub const SKILL_EVIDENCE_SELECT: &str = "SELECT id, repository, branch, run_id, skill, skill_sha256, gate, kind, head_sha, \
     assurance, summary, url, pull_request, detail, token_id, session, agent, \
     recorded_at, repository_scope \
     FROM hub_skill_evidence WHERE repository_scope = $1 AND run_id = $2 ORDER BY seq";

pub const USER_INSERT: &str = "INSERT INTO hub_users (id, provider, host, forge_user_id, login, created_at) \
     VALUES ($1, $2, $3, $4, $5, $6) ON CONFLICT DO NOTHING";
pub const USER_UPDATE_LOGIN: &str = "UPDATE hub_users SET login = $2 WHERE id = $1";
pub const USER_UPDATE_NAME: &str = "UPDATE hub_users SET display_name = $2 WHERE id = $1";
pub const USER_LIST: &str = "SELECT id, provider, host, forge_user_id, login, disabled, display_name FROM hub_users \
     ORDER BY created_at, id LIMIT $1";
pub const USER_BY_ID: &str = "SELECT id, provider, host, forge_user_id, login, disabled, display_name FROM hub_users \
     WHERE id = $1";
pub const USER_CREATED_AT: &str = "SELECT created_at FROM hub_users WHERE id = $1";
pub const USER_BY_IDENTITY: &str = "SELECT id, provider, host, forge_user_id, login, disabled, display_name FROM hub_users \
     WHERE provider=$1 AND host=$2 AND forge_user_id=$3";
pub const AGENT_TOKEN_LIST: &str = "SELECT id, name, repository, repository_id, expires_at, revoked, created_at, read_only \
     FROM hub_agent_tokens WHERE owner = $1 \
     ORDER BY created_at DESC, id DESC LIMIT $2";
pub const HUMAN_SESSION_PRUNE_EXPIRED: &str =
    "DELETE FROM hub_browser_sessions WHERE expires_at <= $1";
pub const HUMAN_SESSION_PRUNE_EXCESS: &str = "DELETE FROM hub_browser_sessions WHERE owner = $1 AND kind = $2 AND digest NOT IN \
     (SELECT digest FROM hub_browser_sessions WHERE owner = $1 AND kind = $2 \
      ORDER BY created_at DESC, digest LIMIT $3)";
pub const HUMAN_SESSION_SELECT: &str = "SELECT u.id, u.provider, u.host, u.forge_user_id, u.login, u.disabled, s.expires_at, u.display_name, s.device_id \
     FROM hub_browser_sessions s JOIN hub_users u ON u.id = s.owner \
     LEFT JOIN hub_devices d ON d.id = s.device_id \
     WHERE s.digest = $1 AND s.kind = $2 AND s.expires_at > $3 AND s.created_at > $4 \
     AND (s.device_id IS NULL OR (d.id IS NOT NULL AND d.revoked_at IS NULL))";
pub const HUMAN_SESSION_SLIDE: &str =
    "UPDATE hub_browser_sessions SET expires_at = $2 WHERE digest = $1 AND kind = 'browser'";
pub const HUMAN_SESSION_DELETE: &str = "DELETE FROM hub_browser_sessions WHERE digest = $1";

pub const SHARED_BODY_COLUMNS: &str = "work,digest,size_bytes,session_id,generation,event_id,sequence,\
     declared_token,declared_at,state,uploaded_at,expires_at,deleted_at,deleted_by,physical_deleted_at,\
     author,delete_attempts";
pub const CHANGE_SHARED_BODY_SIZE_SELECT: &str = "SELECT size_bytes FROM hub_change_shared_bodies WHERE work=$1 AND digest=$2 \
     AND author=(SELECT owner FROM hub_agent_tokens WHERE id=$3)";
pub const CHANGE_SHARED_BODY_DECLARE: &str = "INSERT INTO hub_change_shared_bodies \
     (work,digest,author,size_bytes,media,session_id,generation,event_id,sequence,\
      declared_token,declared_at,state) \
     VALUES ($1,$2,(SELECT owner FROM hub_agent_tokens WHERE id=$8),$3,'json',$4,$5,$6,$7,\
             $8,$9,'declared') \
     ON CONFLICT (work,digest,author) DO NOTHING";
pub const CHANGE_CONVERSATION_OCCURRENCE_INSERT: &str = "INSERT INTO hub_change_conversation_occurrences \
     (work,generation,session_id,event_id,sequence,digest,author) \
     VALUES ($1,$2,$3,$4,$5,$6,(SELECT owner FROM hub_agent_tokens WHERE id=$7))";
pub const CHANGE_OP_SELECT: &str = "SELECT author_token,kind,request,response \
     FROM hub_change_operations WHERE work=$1 AND operation_id=$2";
pub const CHANGE_OP_INSERT: &str = "INSERT INTO hub_change_operations \
     (work,operation_id,author_token,kind,request,response,received_at) \
     VALUES ($1,$2,$3,$4,$5,$6,$7)";
pub const WORK_PARTICIPANT_EXISTS: &str = "SELECT 1 FROM hub_work_participants \
     WHERE work=$1 AND token=$2 AND session=$3 AND generation=$4";
pub const CHANGE_EVENT_BY_ID_SELECT: &str = "SELECT sequence,event FROM hub_change_events \
     WHERE work=$1 AND generation=$2 AND session_id=$3 AND event_id=$4";
pub const CHANGE_EVENT_BY_SEQ_EXISTS: &str = "SELECT 1 FROM hub_change_events \
     WHERE work=$1 AND generation=$2 AND session_id=$3 AND sequence=$4";
pub const CHANGE_EVENT_INSERT: &str = "INSERT INTO hub_change_events \
     (work,generation,session_id,event_id,sequence,event,observed_at) \
     VALUES ($1,$2,$3,$4,$5,$6,$7)";
pub const CHANGE_SHARED_BODY_LOOKUP: &str = "SELECT work,digest,size_bytes,session_id,generation,\
     event_id,sequence,declared_token,declared_at,state,uploaded_at,expires_at,deleted_at,\
     deleted_by,physical_deleted_at,author,delete_attempts FROM hub_change_shared_bodies \
     WHERE work=$1 AND digest=$2 ORDER BY declared_at,author";
pub const CHANGE_SHARED_BODY_MARK_AVAILABLE: &str = "UPDATE hub_change_shared_bodies \
     SET state='available', uploaded_at=$4, expires_at=$5 \
     WHERE work=$1 AND digest=$2 AND author=$3 AND state='declared'";
pub const CHANGE_SHARED_BODY_STATE_SELECT: &str = "SELECT state FROM hub_change_shared_bodies \
     WHERE work=$1 AND digest=$2 AND author=$3";
pub const CHANGE_SHARED_BODY_PENDING_DELETE: &str = "SELECT work,digest,size_bytes,session_id,\
     generation,event_id,sequence,declared_token,declared_at,state,uploaded_at,expires_at,\
     deleted_at,deleted_by,physical_deleted_at,author,delete_attempts \
     FROM hub_change_shared_bodies \
     WHERE state IN ('expired','deleted') AND physical_deleted_at IS NULL \
       AND (next_delete_at IS NULL OR next_delete_at<=$1) \
     ORDER BY COALESCE(deleted_at,expires_at),work,digest,author LIMIT $2";
pub const CHANGE_SHARED_BODY_OBJECT_IN_USE: &str = "SELECT EXISTS (SELECT 1 \
     FROM hub_change_shared_bodies WHERE work=$1 AND digest=$2 AND state='available')";
pub const CHANGE_SHARED_BODY_MARK_PHYSICALLY_DELETED: &str = "UPDATE hub_change_shared_bodies SET physical_deleted_at=$4, next_delete_at=NULL \
     WHERE work=$1 AND digest=$2 AND author=$3 AND state IN ('expired','deleted') \
       AND physical_deleted_at IS NULL";
pub const CHANGE_SHARED_BODY_DELETE_FAILED: &str = "UPDATE hub_change_shared_bodies \
     SET physical_deleted_at=NULL, delete_attempts=delete_attempts+1, next_delete_at=$4 \
     WHERE work=$1 AND digest=$2 AND author=$3 AND state IN ('expired','deleted')";
pub const CHANGE_ACTION_NEXT_ORDER: &str =
    "SELECT COALESCE(MAX(received_order),0)+1 FROM hub_change_actions WHERE work=$1";
pub const CHANGE_ACTION_INSERT: &str = "INSERT INTO hub_change_actions \
     (work,action_id,generation,session_id,author_token,source_id,source_kind,start_request,\
      started_at,received_at,received_order,updated_at) \
     VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$10)";
pub const CHANGE_ACTION_FINISH_UPDATE: &str = "UPDATE hub_change_actions \
     SET finish_request=$3,finished_at=$4,updated_at=$5 WHERE work=$1 AND action_id=$2";

/// Minimal backend SQL dialect differences for shared statements.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SqlDialect {
    Sqlite,
    Postgres,
}

impl SqlDialect {
    /// Renders PostgreSQL-form `$N` placeholders for this dialect.
    pub fn render(self, sql: &str) -> Cow<'_, str> {
        match self {
            Self::Sqlite => sqlite(sql),
            Self::Postgres => Cow::Borrowed(sql),
        }
    }

    /// Null-safe equality operator (`IS` in SQLite, `IS NOT DISTINCT FROM` in PostgreSQL).
    pub fn is_eq(self) -> &'static str {
        match self {
            Self::Sqlite => "IS",
            Self::Postgres => "IS NOT DISTINCT FROM",
        }
    }

    /// Row-lock clause on `SELECT` (`""` in SQLite, `" FOR UPDATE"` in PostgreSQL).
    pub fn for_update(self) -> &'static str {
        match self {
            Self::Sqlite => "",
            Self::Postgres => " FOR UPDATE",
        }
    }

    /// Shared row-lock clause on `SELECT` (`""` in SQLite, `" FOR SHARE"` in PostgreSQL).
    pub fn for_share(self) -> &'static str {
        match self {
            Self::Sqlite => "",
            Self::Postgres => " FOR SHARE",
        }
    }

    /// Boolean false predicate (`col = 0` in SQLite, `NOT col` in PostgreSQL).
    pub fn is_false(self, col: &str) -> String {
        match self {
            Self::Sqlite => format!("{col} = 0"),
            Self::Postgres => format!("NOT {col}"),
        }
    }

    /// Nullable text parameter expression (`?N` in SQLite, `$N::text` in PostgreSQL).
    pub fn nullable_text_param(self, index: usize) -> String {
        match self {
            Self::Sqlite => format!("?{index}"),
            Self::Postgres => format!("${index}::text"),
        }
    }

    /// `COUNT(*)` cast to 64-bit integer (`COUNT(*)` in SQLite, `COUNT(*)::bigint` in PostgreSQL).
    pub fn count_all(self) -> &'static str {
        match self {
            Self::Sqlite => "COUNT(*)",
            Self::Postgres => "COUNT(*)::bigint",
        }
    }
    /// Table expression iterating a JSON array of text values as `(value)`.
    pub fn json_array_text(self, col: &str, key: &str, alias: &str) -> String {
        match self {
            Self::Sqlite => format!("json_each({col},'$.{key}') {alias}"),
            Self::Postgres => format!("jsonb_array_elements_text({col}::jsonb->'{key}') {alias}"),
        }
    }

    /// Predicate checking that a JSON boolean field equals `false`.
    pub fn json_bool_is_false(self, col: &str, key: &str) -> String {
        match self {
            Self::Sqlite => format!("json_extract({col},'$.{key}')=0"),
            Self::Postgres => format!("{col}::jsonb->>'{key}'='false'"),
        }
    }
}

pub fn session_dependency_cursor_select(dialect: SqlDialect) -> String {
    let sql = format!(
        "SELECT dependency_notice_cursor FROM hub_sessions WHERE token=$1 AND session=$2{}",
        dialect.for_update()
    );
    dialect.render(&sql).into_owned()
}

pub fn work_dependents(dialect: SqlDialect) -> String {
    let prereq_match = match dialect {
        SqlDialect::Sqlite => {
            "json_each(d.snapshot,'$.prerequisites') p WHERE json_extract(p.value,'$.requirement.work_id')=$1"
        }
        SqlDialect::Postgres => {
            "jsonb_array_elements(d.snapshot::jsonb->'prerequisites') p WHERE p->'requirement'->>'work_id'=$1"
        }
    };
    let sql = format!(
        "SELECT DISTINCT w.id FROM hub_work_items w \
         LEFT JOIN hub_work_declarations d ON d.work=w.id \
         WHERE w.state<>'finished' AND ((d.work IS NULL AND EXISTS(\
         SELECT 1 FROM hub_work_relations r WHERE r.work=w.id AND r.related=$1 AND r.kind='depends_on')) \
         OR EXISTS(SELECT 1 FROM {prereq_match})) \
         ORDER BY w.id LIMIT 101"
    );
    dialect.render(&sql).into_owned()
}

pub fn work_dependency_notice_high_water(dialect: SqlDialect) -> String {
    let sql = format!(
        "SELECT COALESCE(MAX(n.event_seq),0) FROM hub_work_dependency_notices n \
         JOIN hub_work_items w ON w.id=n.work \
         WHERE w.provider=$1 AND w.host=$2 AND w.repository=$3 AND w.repository_id {} $4",
        dialect.is_eq()
    );
    dialect.render(&sql).into_owned()
}

pub fn work_dependency_notice_page(dialect: SqlDialect) -> String {
    let recipients = dialect.json_array_text("n.snapshot", "recipients", "r");
    let sql = format!(
        "SELECT n.event_seq,n.snapshot,w.snapshot FROM hub_work_dependency_notices n \
         JOIN hub_work_items w ON w.id=n.work \
         WHERE n.event_seq>$1 AND n.event_seq<=$2 \
         AND w.provider=$3 AND w.host=$4 AND w.repository=$5 \
         AND w.repository_id {} $6 \
         AND (NOT $10 OR w.state<>'finished') \
         AND EXISTS(SELECT 1 FROM {recipients} \
         JOIN hub_work_items recipient ON recipient.id=r.value \
         WHERE (($10 AND recipient.owner=$11 AND recipient.id<>n.work) \
         OR (NOT $10 AND recipient.lead_token=$7 AND recipient.lead_session=$8))) \
         ORDER BY n.event_seq LIMIT $9",
        dialect.is_eq()
    );
    dialect.render(&sql).into_owned()
}

pub fn work_dependency_notice_incomplete(dialect: SqlDialect) -> String {
    let incomplete = dialect.json_bool_is_false("n.snapshot", "notification_fanout_complete");
    let sql = format!(
        "SELECT EXISTS(SELECT 1 FROM hub_work_dependency_notices n \
         JOIN hub_work_items w ON w.id=n.work \
         WHERE w.provider=$1 AND w.host=$2 AND w.repository=$3 \
         AND w.repository_id {} $4 AND {incomplete})",
        dialect.is_eq()
    );
    dialect.render(&sql).into_owned()
}

pub fn skill_adoption_clear(dialect: SqlDialect) -> String {
    let p2 = dialect.nullable_text_param(2);
    let sql = format!(
        "DELETE FROM hub_skill_adoptions \
         WHERE repository_scope = $1 AND ({p2} IS NULL OR source = $2)"
    );
    dialect.render(&sql).into_owned()
}

pub fn skill_run_heads(dialect: SqlDialect) -> String {
    let p2 = dialect.nullable_text_param(2);
    let p3 = dialect.nullable_text_param(3);
    let sql = format!(
        "SELECT run_id, branch, skill, skill_sha256 FROM hub_skill_evidence \
         WHERE seq IN (SELECT MAX(seq) FROM hub_skill_evidence WHERE repository_scope = $1 \
                       GROUP BY run_id) \
           AND ({p2} IS NULL OR branch = $2) AND ({p3} IS NULL OR run_id = $3) \
         ORDER BY seq DESC LIMIT $4"
    );
    dialect.render(&sql).into_owned()
}

pub fn user_for_upsert_select(dialect: SqlDialect) -> String {
    let sql = format!(
        "SELECT id, login, display_name, disabled FROM hub_users \
         WHERE provider = $1 AND host = $2 AND forge_user_id = $3{}",
        dialect.for_update()
    );
    dialect.render(&sql).into_owned()
}

pub fn user_exists_select(dialect: SqlDialect) -> String {
    let sql = format!(
        "SELECT 1 FROM hub_users WHERE id = $1{}",
        dialect.for_share()
    );
    dialect.render(&sql).into_owned()
}

pub fn agent_token_insert(dialect: SqlDialect) -> String {
    let active = dialect.is_false("disabled");
    let sql = format!(
        "INSERT INTO hub_agent_tokens \
         (id, owner, name, repository, digest, expires_at, created_at, repository_id, read_only) \
         SELECT $1, id, $3, $4, $5, $6, $7, $8, $9 FROM hub_users \
         WHERE id = $2 AND {active}{}",
        dialect.for_share()
    );
    dialect.render(&sql).into_owned()
}

pub fn authenticate_select(dialect: SqlDialect) -> String {
    let not_revoked = dialect.is_false("t.revoked");
    let not_disabled = dialect.is_false("u.disabled");
    let sql = format!(
        "SELECT t.id, t.name, t.repository, t.expires_at, \
         u.id, u.provider, u.host, u.forge_user_id, u.login, t.repository_id, t.read_only \
         FROM hub_agent_tokens t JOIN hub_users u ON u.id = t.owner \
         WHERE t.digest = $1 AND {not_revoked} AND t.expires_at > $2 AND {not_disabled}"
    );
    dialect.render(&sql).into_owned()
}

pub fn human_session_insert(dialect: SqlDialect) -> String {
    let active = dialect.is_false("disabled");
    let sql = format!(
        "INSERT INTO hub_browser_sessions (digest, owner, created_at, expires_at, kind, device_id) \
         SELECT $1, id, $3, $4, $5, NULL FROM hub_users WHERE id = $2 AND {active}{}",
        dialect.for_share()
    );
    dialect.render(&sql).into_owned()
}

pub fn human_session_bind_device(dialect: SqlDialect) -> String {
    let active = dialect.is_false("disabled");
    let sql = format!(
        "UPDATE hub_browser_sessions SET device_id = $3 \
         WHERE digest = $1 AND owner = $2 AND kind = $4 AND device_id IS NULL AND expires_at > $5 \
         AND EXISTS (SELECT 1 FROM hub_users WHERE id = $2 AND {active})"
    );
    dialect.render(&sql).into_owned()
}

pub fn change_session_select(dialect: SqlDialect) -> String {
    let sql = format!(
        "SELECT identity,event_count,watermark,start_count,start_sequence,end_count,end_sequence \
         FROM hub_change_sessions WHERE work=$1 AND generation=$2 AND session_id=$3{}",
        dialect.for_update()
    );
    dialect.render(&sql).into_owned()
}

pub fn change_session_insert(dialect: SqlDialect) -> String {
    let falses = match dialect {
        SqlDialect::Sqlite => "0,0,NULL,NULL,0",
        SqlDialect::Postgres => "FALSE,FALSE,NULL,NULL,FALSE",
    };
    let sql = format!(
        "INSERT INTO hub_change_sessions \
         (work,session_id,generation,identity,watermark,event_count,gap_count,started,ended,\
          start_sequence,end_sequence,lifecycle_valid,first_observed_at,last_observed_at,updated_at) \
         VALUES ($1,$2,$3,$4,0,0,0,{falses},$5,$5,$6)"
    );
    dialect.render(&sql).into_owned()
}

pub fn change_session_update(dialect: SqlDialect) -> String {
    let max_fn = match dialect {
        SqlDialect::Sqlite => "max",
        SqlDialect::Postgres => "GREATEST",
    };
    let sql = format!(
        "UPDATE hub_change_sessions SET watermark=$4,event_count=$5,gap_count=gap_count+$6,\
         started=$7,ended=$8,start_sequence=$9,end_sequence=$10,lifecycle_valid=$11,\
         last_observed_at={max_fn}(last_observed_at,$12),updated_at=$13,start_count=$14,end_count=$15 \
         WHERE work=$1 AND generation=$2 AND session_id=$3"
    );
    dialect.render(&sql).into_owned()
}

pub fn change_operations_count(dialect: SqlDialect) -> String {
    let sql = format!(
        "SELECT {} FROM hub_change_operations WHERE work=$1",
        dialect.count_all()
    );
    dialect.render(&sql).into_owned()
}

pub fn change_actions_count(dialect: SqlDialect) -> String {
    let sql = format!(
        "SELECT {} FROM hub_change_actions WHERE work=$1",
        dialect.count_all()
    );
    dialect.render(&sql).into_owned()
}

pub fn change_action_select_for_finish(dialect: SqlDialect) -> String {
    let sql = format!(
        "SELECT author_token,generation,started_at,finish_request,start_request \
         FROM hub_change_actions WHERE work=$1 AND action_id=$2{}",
        dialect.for_update()
    );
    dialect.render(&sql).into_owned()
}

pub fn change_shared_body_tombstone_update(dialect: SqlDialect) -> String {
    let p3 = dialect.nullable_text_param(3);
    let sql = format!(
        "UPDATE hub_change_shared_bodies SET state='deleted', deleted_at=$4, deleted_by=$5 \
         WHERE work=$1 AND digest=$2 AND ({p3} IS NULL OR author=$3) AND state<>'deleted'"
    );
    dialect.render(&sql).into_owned()
}

pub fn change_shared_body_tombstone_select(dialect: SqlDialect) -> String {
    let p3 = dialect.nullable_text_param(3);
    let sql = format!(
        "SELECT {SHARED_BODY_COLUMNS} FROM hub_change_shared_bodies \
         WHERE work=$1 AND digest=$2 AND ({p3} IS NULL OR author=$3) ORDER BY author"
    );
    dialect.render(&sql).into_owned()
}

pub fn change_shared_body_demote_available(dialect: SqlDialect) -> String {
    let p3 = dialect.nullable_text_param(3);
    let sql = format!(
        "UPDATE hub_change_shared_bodies SET state='declared' \
         WHERE work=$1 AND digest=$2 AND ({p3} IS NULL OR author=$3) AND state='available'"
    );
    dialect.render(&sql).into_owned()
}

pub fn change_record_session_stats(dialect: SqlDialect) -> String {
    let sql = match dialect {
        SqlDialect::Sqlite => {
            "SELECT COUNT(*), \
             COALESCE(SUM(gap_count + CASE WHEN watermark > event_count THEN watermark-event_count ELSE 0 END),0), \
             COALESCE(SUM(CASE WHEN lifecycle_valid=1 AND start_sequence=1 AND end_sequence=watermark THEN 1 ELSE 0 END),0) \
             FROM hub_change_sessions WHERE work=$1 AND generation=$2"
        }
        SqlDialect::Postgres => {
            "SELECT COUNT(*)::bigint, \
             COALESCE(SUM(gap_count + CASE WHEN watermark > event_count THEN watermark-event_count ELSE 0 END),0)::bigint, \
             COALESCE(COUNT(*) FILTER (WHERE lifecycle_valid AND start_sequence=1 AND end_sequence=watermark),0)::bigint \
             FROM hub_change_sessions WHERE work=$1 AND generation=$2"
        }
    };
    dialect.render(sql).into_owned()
}

pub fn change_record_setup_count(dialect: SqlDialect) -> String {
    let has_setup = match dialect {
        SqlDialect::Sqlite => "json_type(event,'$.setup') IS NOT NULL",
        SqlDialect::Postgres => "event::jsonb ? 'setup'",
    };
    let sql = format!(
        "SELECT {} FROM hub_change_events WHERE work=$1 AND generation=$2 AND {has_setup}",
        dialect.count_all()
    );
    dialect.render(&sql).into_owned()
}

pub fn change_record_setups(dialect: SqlDialect) -> String {
    let (model, mode, effort, has_setup, parent, collate) = match dialect {
        SqlDialect::Sqlite => (
            "json_extract(event,'$.setup.model')",
            "json_extract(event,'$.setup.permission_mode')",
            "json_extract(event,'$.setup.effort')",
            "json_type(event,'$.setup') IS NOT NULL",
            "json_extract(s.identity,'$.parent_session_id')",
            "",
        ),
        SqlDialect::Postgres => (
            "event::jsonb->'setup'->>'model'",
            "event::jsonb->'setup'->>'permission_mode'",
            "event::jsonb->'setup'->>'effort'",
            "event::jsonb ? 'setup'",
            "s.identity::jsonb->>'parent_session_id'",
            " COLLATE \"C\"",
        ),
    };
    let sql = format!(
        "WITH latest AS ( \
            SELECT session_id, {model} AS model, {mode} AS permission_mode, {effort} AS effort, \
                   ROW_NUMBER() OVER (PARTITION BY session_id ORDER BY sequence DESC) AS rank \
            FROM hub_change_events WHERE work=$1 AND generation=$2 AND {has_setup} \
         ), picked AS ( \
            SELECT latest.*, COUNT(*) OVER () AS total FROM latest WHERE rank=1 \
         ) \
         SELECT picked.session_id, {parent}, picked.model, picked.permission_mode, picked.effort, picked.total \
         FROM picked JOIN hub_change_sessions s \
           ON s.work=$1 AND s.generation=$2 AND s.session_id=picked.session_id \
         ORDER BY picked.session_id{collate} LIMIT $3"
    );
    dialect.render(&sql).into_owned()
}

pub fn change_record_usage_count(dialect: SqlDialect) -> String {
    let sql = format!(
        "SELECT {} FROM hub_work_model_usage WHERE work=$1 AND generation=$2",
        dialect.count_all()
    );
    dialect.render(&sql).into_owned()
}

pub fn change_record_latest_action(dialect: SqlDialect) -> String {
    let (observed_order, scope_id) = match dialect {
        SqlDialect::Sqlite => (
            "COALESCE(CAST(json_extract(a.start_request,'$.observed_order') AS INTEGER),0)",
            "json_extract(a.start_request,'$.observation_scope_id')",
        ),
        SqlDialect::Postgres => (
            "COALESCE((a.start_request::jsonb->>'observed_order')::bigint,0)",
            "a.start_request::jsonb->>'observation_scope_id'",
        ),
    };
    let sql = format!(
        "WITH scoped AS ( \
            SELECT a.*, {observed_order} AS observed_order, {scope_id} AS observation_scope_id, \
                   COALESCE({scope_id},a.action_id) AS scope_key \
            FROM hub_change_actions a WHERE a.work=$1 AND a.generation=$2 \
         ), scope_state AS ( \
            SELECT scoped.*, \
                   MIN(CASE WHEN observation_scope_id IS NOT NULL AND observed_order>0 THEN 1 ELSE 0 END) \
                       OVER (PARTITION BY scope_key,session_id) AS all_ordered \
            FROM scoped \
         ), ranked AS ( \
            SELECT scope_state.*, \
                   ROW_NUMBER() OVER (PARTITION BY scope_key,session_id ORDER BY \
                       CASE WHEN all_ordered=1 THEN observed_order ELSE received_order END DESC, \
                       received_order DESC) AS scope_rank \
            FROM scope_state \
         ) \
         SELECT start_request,finish_request,source_id,author_token FROM ranked \
         WHERE scope_rank=1 ORDER BY received_order DESC LIMIT 1"
    );
    dialect.render(&sql).into_owned()
}

pub fn change_record_latest_decision(dialect: SqlDialect) -> String {
    let sql = match dialect {
        SqlDialect::Sqlite => {
            "SELECT event_seq,snapshot FROM hub_work_versions \
             WHERE work=$1 AND json_extract(snapshot,'$.current.kind')='decision' \
             ORDER BY event_seq DESC LIMIT 1"
        }
        SqlDialect::Postgres => {
            "SELECT event_seq,snapshot::text FROM hub_work_versions \
             WHERE work=$1 AND snapshot::jsonb #>> '{current,kind}'='decision' \
             ORDER BY event_seq DESC LIMIT 1"
        }
    };
    dialect.render(sql).into_owned()
}

pub fn work_only_joins_since(dialect: SqlDialect) -> String {
    let sql = format!(
        "SELECT EXISTS(SELECT 1 FROM hub_events WHERE subject = $1 AND seq = $2 AND seq < $3) \
         AND NOT EXISTS(SELECT 1 FROM hub_events WHERE subject = $1 \
             AND seq > $2 AND seq <= $3 AND kind <> 'work_joined') \
         AND $2 >= COALESCE((SELECT MAX(r.event_floor_seq) FROM hub_work_retention r \
             JOIN hub_work_items w ON w.id = $1 AND r.provider = w.provider \
             AND r.host = w.host AND r.repository = w.repository \
             AND r.repository_id {} w.repository_id), 0)",
        dialect.is_eq()
    );
    dialect.render(&sql).into_owned()
}

pub fn work_retention_event_floor(dialect: SqlDialect) -> String {
    let sql = format!(
        "SELECT COALESCE(MAX(event_floor_seq),0) FROM hub_work_retention \
         WHERE provider=$1 AND host=$2 AND repository=$3 AND repository_id {} $4",
        dialect.is_eq()
    );
    dialect.render(&sql).into_owned()
}

/// The statement for SQLite: each `$N` placeholder outside a string literal becomes `?N`.
pub fn sqlite(sql: &str) -> Cow<'_, str> {
    if !sql.contains('$') {
        return Cow::Borrowed(sql);
    }
    let mut out = String::with_capacity(sql.len());
    let mut quoted = false;
    let mut chars = sql.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            // A doubled quote inside a literal toggles twice, so it stays inside.
            '\'' => quoted = !quoted,
            '$' if !quoted && chars.peek().is_some_and(char::is_ascii_digit) => {
                out.push('?');
                continue;
            }
            _ => {}
        }
        out.push(c);
    }
    Cow::Owned(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn placeholders_become_sqlite_ones_outside_string_literals() {
        assert_eq!(
            sqlite("SELECT a FROM t WHERE b = $1 AND c = $12"),
            "SELECT a FROM t WHERE b = ?1 AND c = ?12"
        );
        assert_eq!(
            sqlite("SELECT '$1', 'it''s $2' WHERE x = $3"),
            "SELECT '$1', 'it''s $2' WHERE x = ?3"
        );
        assert_eq!(sqlite("SELECT $ FROM t"), "SELECT $ FROM t");
        assert!(matches!(sqlite("SELECT 1"), Cow::Borrowed(_)));
    }

    #[test]
    fn each_shared_statement_renders_the_old_sqlite_text() {
        // The SQLite text each statement replaced, compared with whitespace collapsed.
        let words = |sql: &str| sql.split_whitespace().collect::<Vec<_>>().join(" ");
        for (shared, old) in [
            (GET_SETTING, "SELECT value FROM hub_settings WHERE key = ?1"),
            (
                SET_SETTING,
                "INSERT INTO hub_settings (key, value, updated_at, updated_by) VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT (key) DO UPDATE SET value = ?2, updated_at = ?3, updated_by = ?4",
            ),
            (
                CREATE_SETTING,
                "INSERT INTO hub_settings (key, value, updated_at, updated_by) VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT (key) DO NOTHING",
            ),
            (
                WORK_PR_LINK_SELECT,
                "SELECT snapshot FROM hub_work_pr_links WHERE work=?1",
            ),
            (
                WORK_PR_LINK_UPSERT,
                "INSERT INTO hub_work_pr_links (work,snapshot,number,head_sha) VALUES (?1,?2,?3,?4)
                        ON CONFLICT(work) DO UPDATE SET snapshot=excluded.snapshot,
                        number=excluded.number,head_sha=excluded.head_sha",
            ),
            (
                WORK_PR_LINK_DELETE,
                "DELETE FROM hub_work_pr_links WHERE work=?1",
            ),
            (
                WORK_DECLARATIONS_SNAPSHOT_SELECT,
                "SELECT snapshot FROM hub_work_declarations WHERE work=?1",
            ),
            (
                WORK_DECLARATIONS_SELECT,
                "SELECT snapshot,event_seq FROM hub_work_declarations WHERE work=?1",
            ),
            (
                WORK_OP_SELECT,
                "SELECT o.request,v.snapshot,o.event_seq FROM hub_work_checkpoint_ops o
                 JOIN hub_work_versions v ON v.work=o.work AND v.event_seq=o.event_seq
                 WHERE o.work=?1 AND o.operation_id=?2",
            ),
            (
                WORK_OP_INSERT,
                "INSERT INTO hub_work_checkpoint_ops (work,operation_id,request,event_seq)
                        VALUES (?1,?2,?3,?4)",
            ),
            (
                WORK_MERGE_PROMPT_INSERT,
                "INSERT INTO hub_work_merge_prompts (work, audience, delivered_at) VALUES (?1, ?2, ?3) ON CONFLICT DO NOTHING",
            ),
            (
                WORK_RESERVATION_COLUMNS_SELECT,
                "SELECT terminal_outcome, reservation_basis FROM hub_work_items WHERE id = ?1",
            ),
            (
                WORK_PARTICIPANT_DELETE,
                "DELETE FROM hub_work_participants WHERE work = ?1 AND token = ?2 AND session = ?3",
            ),
            (
                WORK_PARTICIPANT_DEMOTE_LEAD,
                "UPDATE hub_work_participants SET role = 'helper', updated_at = ?2 WHERE work = ?1 AND role = 'lead'",
            ),
            (
                WORK_PARTICIPANT_UPSERT_LEAD,
                "INSERT INTO hub_work_participants
                    (work, token, owner, agent, session, role, generation, created_at, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, 'lead', ?6, ?7, ?7)
                 ON CONFLICT (work, token, session) DO UPDATE SET role = 'lead',
                    owner = excluded.owner, agent = excluded.agent,
                    generation = excluded.generation, updated_at = excluded.updated_at",
            ),
            (
                WORK_MISSING_CHECKPOINT_RECEIPT,
                "SELECT EXISTS(SELECT 1 FROM hub_work_versions v
                 JOIN hub_events e ON e.seq=v.event_seq
                 WHERE v.work=?1 AND v.event_seq>?2 AND e.kind='work_checkpoint'
                 AND NOT EXISTS(SELECT 1 FROM hub_work_checkpoint_ops o
                     WHERE o.work=v.work AND o.event_seq=v.event_seq))",
            ),
            (
                WORK_VERSION_EXISTS_UP_TO,
                "SELECT 1 FROM hub_work_versions WHERE work = ?1 AND event_seq = ?2 AND event_seq <= ?3",
            ),
            (
                WORK_DECLARATIONS_EXISTS,
                "SELECT EXISTS(SELECT 1 FROM hub_work_declarations WHERE work=?1)",
            ),
            (
                WORK_DECLARATIONS_UPDATE,
                "UPDATE hub_work_declarations SET snapshot=?2,event_seq=?3 WHERE work=?1",
            ),
            (
                WORK_DEPENDENCY_NOTICE_SELECT,
                "SELECT snapshot,event_seq FROM hub_work_dependency_notices WHERE work=?1",
            ),
            (
                WORK_DEPENDENCY_NOTICE_UPSERT,
                "INSERT INTO hub_work_dependency_notices(work,event_seq,snapshot) VALUES (?1,?2,?3)
                 ON CONFLICT(work) DO UPDATE SET event_seq=excluded.event_seq,snapshot=excluded.snapshot",
            ),
            (
                SESSION_DEPENDENCY_CURSOR_UPDATE,
                "UPDATE hub_sessions SET dependency_notice_cursor=?3 WHERE token=?1 AND session=?2",
            ),
            (
                SKILL_ADOPTION_SELECT,
                "SELECT repository, source, lock_json, default_branch, observed_at, reported_by,
                        local_skills, repository_scope
                 FROM hub_skill_adoptions WHERE repository_scope = ?1",
            ),
            (
                SKILL_ADOPTION_UPSERT,
                "INSERT INTO hub_skill_adoptions
                     (repository, source, lock_json, default_branch, observed_at, reported_by,
                      local_skills, repository_scope)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
                 ON CONFLICT (repository_scope) DO UPDATE SET repository = excluded.repository,
                     source = excluded.source,
                     lock_json = excluded.lock_json, default_branch = excluded.default_branch,
                     observed_at = excluded.observed_at, reported_by = excluded.reported_by,
                     local_skills = excluded.local_skills
                 WHERE excluded.source = 'default_branch'
                    OR hub_skill_adoptions.source <> 'default_branch'",
            ),
            (
                SKILL_EVIDENCE_INSERT,
                "INSERT INTO hub_skill_evidence (id, repository, branch, run_id, skill, skill_sha256,
                     gate, kind, head_sha, assurance, summary, url, pull_request, detail, token_id,
                     session, agent, recorded_at, repository_scope)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18,
                     ?19)",
            ),
            (
                SKILL_EVIDENCE_SELECT,
                "SELECT id, repository, branch, run_id, skill, skill_sha256, gate, kind, head_sha,
                        assurance, summary, url, pull_request, detail, token_id, session, agent,
                        recorded_at, repository_scope
                 FROM hub_skill_evidence WHERE repository_scope = ?1 AND run_id = ?2 ORDER BY seq",
            ),
            (
                USER_INSERT,
                "INSERT INTO hub_users (id, provider, host, forge_user_id, login, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6) ON CONFLICT DO NOTHING",
            ),
            (USER_UPDATE_LOGIN, "UPDATE hub_users SET login = ?2 WHERE id = ?1"),
            (USER_UPDATE_NAME, "UPDATE hub_users SET display_name = ?2 WHERE id = ?1"),
            (
                USER_LIST,
                "SELECT id, provider, host, forge_user_id, login, disabled, display_name FROM hub_users
                 ORDER BY created_at, id LIMIT ?1",
            ),
            (
                USER_BY_ID,
                "SELECT id, provider, host, forge_user_id, login, disabled, display_name FROM hub_users WHERE id = ?1",
            ),
            (USER_CREATED_AT, "SELECT created_at FROM hub_users WHERE id = ?1"),
            (
                USER_BY_IDENTITY,
                "SELECT id, provider, host, forge_user_id, login, disabled, display_name FROM hub_users WHERE provider=?1 AND host=?2 AND forge_user_id=?3",
            ),
            (
                AGENT_TOKEN_LIST,
                "SELECT id, name, repository, repository_id, expires_at, revoked, created_at, read_only
                 FROM hub_agent_tokens WHERE owner = ?1
                 ORDER BY created_at DESC, id DESC LIMIT ?2",
            ),
            (
                HUMAN_SESSION_PRUNE_EXPIRED,
                "DELETE FROM hub_browser_sessions WHERE expires_at <= ?1",
            ),
            (
                HUMAN_SESSION_PRUNE_EXCESS,
                "DELETE FROM hub_browser_sessions WHERE owner = ?1 AND kind = ?2 AND digest NOT IN
                     (SELECT digest FROM hub_browser_sessions WHERE owner = ?1 AND kind = ?2
                      ORDER BY created_at DESC, digest LIMIT ?3)",
            ),
            (
                HUMAN_SESSION_SELECT,
                "SELECT u.id, u.provider, u.host, u.forge_user_id, u.login, u.disabled, s.expires_at, u.display_name, s.device_id
                 FROM hub_browser_sessions s JOIN hub_users u ON u.id = s.owner
                 LEFT JOIN hub_devices d ON d.id = s.device_id
                 WHERE s.digest = ?1 AND s.kind = ?2 AND s.expires_at > ?3 AND s.created_at > ?4
                 AND (s.device_id IS NULL OR (d.id IS NOT NULL AND d.revoked_at IS NULL))",
            ),
            (
                HUMAN_SESSION_SLIDE,
                "UPDATE hub_browser_sessions SET expires_at = ?2 WHERE digest = ?1 AND kind = 'browser'",
            ),
            (
                HUMAN_SESSION_DELETE,
                "DELETE FROM hub_browser_sessions WHERE digest = ?1",
            ),
            (
                CHANGE_SHARED_BODY_SIZE_SELECT,
                "SELECT size_bytes FROM hub_change_shared_bodies WHERE work=?1 AND digest=?2
                 AND author=(SELECT owner FROM hub_agent_tokens WHERE id=?3)",
            ),
            (
                CHANGE_SHARED_BODY_DECLARE,
                "INSERT INTO hub_change_shared_bodies
                 (work,digest,author,size_bytes,media,session_id,generation,event_id,sequence,declared_token,declared_at,state)
                 VALUES (?1,?2,(SELECT owner FROM hub_agent_tokens WHERE id=?8),?3,'json',?4,?5,?6,?7,?8,?9,'declared')
                 ON CONFLICT (work,digest,author) DO NOTHING",
            ),
            (
                CHANGE_CONVERSATION_OCCURRENCE_INSERT,
                "INSERT INTO hub_change_conversation_occurrences
                 (work,generation,session_id,event_id,sequence,digest,author)
                 VALUES (?1,?2,?3,?4,?5,?6,(SELECT owner FROM hub_agent_tokens WHERE id=?7))",
            ),
            (
                CHANGE_OP_SELECT,
                "SELECT author_token,kind,request,response FROM hub_change_operations WHERE work=?1 AND operation_id=?2",
            ),
            (
                CHANGE_OP_INSERT,
                "INSERT INTO hub_change_operations (work,operation_id,author_token,kind,request,response,received_at)
                 VALUES (?1,?2,?3,?4,?5,?6,?7)",
            ),
            (
                WORK_PARTICIPANT_EXISTS,
                "SELECT 1 FROM hub_work_participants WHERE work=?1 AND token=?2 AND session=?3 AND generation=?4",
            ),
            (
                CHANGE_EVENT_BY_ID_SELECT,
                "SELECT sequence,event FROM hub_change_events WHERE work=?1 AND generation=?2 AND session_id=?3 AND event_id=?4",
            ),
            (
                CHANGE_EVENT_BY_SEQ_EXISTS,
                "SELECT 1 FROM hub_change_events WHERE work=?1 AND generation=?2 AND session_id=?3 AND sequence=?4",
            ),
            (
                CHANGE_EVENT_INSERT,
                "INSERT INTO hub_change_events (work,generation,session_id,event_id,sequence,event,observed_at)
                 VALUES (?1,?2,?3,?4,?5,?6,?7)",
            ),
            (
                CHANGE_SHARED_BODY_LOOKUP,
                "SELECT work,digest,size_bytes,session_id,generation,event_id,sequence,declared_token,declared_at,state,uploaded_at,expires_at,deleted_at,deleted_by,physical_deleted_at,author,delete_attempts FROM hub_change_shared_bodies
                 WHERE work=?1 AND digest=?2 ORDER BY declared_at,author",
            ),
            (
                CHANGE_SHARED_BODY_MARK_AVAILABLE,
                "UPDATE hub_change_shared_bodies SET state='available', uploaded_at=?4, expires_at=?5
                 WHERE work=?1 AND digest=?2 AND author=?3 AND state='declared'",
            ),
            (
                CHANGE_SHARED_BODY_STATE_SELECT,
                "SELECT state FROM hub_change_shared_bodies WHERE work=?1 AND digest=?2 AND author=?3",
            ),
            (
                CHANGE_SHARED_BODY_PENDING_DELETE,
                "SELECT work,digest,size_bytes,session_id,generation,event_id,sequence,declared_token,declared_at,state,uploaded_at,expires_at,deleted_at,deleted_by,physical_deleted_at,author,delete_attempts FROM hub_change_shared_bodies
                 WHERE state IN ('expired','deleted') AND physical_deleted_at IS NULL
                   AND (next_delete_at IS NULL OR next_delete_at<=?1)
                 ORDER BY COALESCE(deleted_at,expires_at),work,digest,author LIMIT ?2",
            ),
            (
                CHANGE_SHARED_BODY_OBJECT_IN_USE,
                "SELECT EXISTS (SELECT 1 FROM hub_change_shared_bodies WHERE work=?1 AND digest=?2 AND state='available')",
            ),
            (
                CHANGE_SHARED_BODY_MARK_PHYSICALLY_DELETED,
                "UPDATE hub_change_shared_bodies SET physical_deleted_at=?4, next_delete_at=NULL
                 WHERE work=?1 AND digest=?2 AND author=?3 AND state IN ('expired','deleted') AND physical_deleted_at IS NULL",
            ),
            (
                CHANGE_SHARED_BODY_DELETE_FAILED,
                "UPDATE hub_change_shared_bodies SET physical_deleted_at=NULL, delete_attempts=delete_attempts+1, next_delete_at=?4
                 WHERE work=?1 AND digest=?2 AND author=?3 AND state IN ('expired','deleted')",
            ),
            (
                CHANGE_ACTION_NEXT_ORDER,
                "SELECT COALESCE(MAX(received_order),0)+1 FROM hub_change_actions WHERE work=?1",
            ),
            (
                CHANGE_ACTION_INSERT,
                "INSERT INTO hub_change_actions
                 (work,action_id,generation,session_id,author_token,source_id,source_kind,start_request,started_at,received_at,received_order,updated_at)
                 VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?10)",
            ),
            (
                CHANGE_ACTION_FINISH_UPDATE,
                "UPDATE hub_change_actions SET finish_request=?3,finished_at=?4,updated_at=?5 WHERE work=?1 AND action_id=?2",
            ),
        ] {
            assert_eq!(words(&sqlite(shared)), words(old));
        }
    }

    #[test]
    fn dialect_builders_render_exact_sqlite_and_postgres_text() {
        let words = |sql: &str| sql.split_whitespace().collect::<Vec<_>>().join(" ");
        for (rendered_sqlite, old_sqlite, rendered_pg, old_pg) in [
            (
                session_dependency_cursor_select(SqlDialect::Sqlite),
                "SELECT dependency_notice_cursor FROM hub_sessions WHERE token=?1 AND session=?2",
                session_dependency_cursor_select(SqlDialect::Postgres),
                "SELECT dependency_notice_cursor FROM hub_sessions WHERE token=$1 AND session=$2 FOR UPDATE",
            ),
            (
                work_dependents(SqlDialect::Sqlite),
                "SELECT DISTINCT w.id FROM hub_work_items w LEFT JOIN hub_work_declarations d ON d.work=w.id
                 WHERE w.state<>'finished' AND ((d.work IS NULL AND EXISTS(SELECT 1 FROM hub_work_relations r WHERE r.work=w.id AND r.related=?1 AND r.kind='depends_on'))
                 OR EXISTS(SELECT 1 FROM json_each(d.snapshot,'$.prerequisites') p WHERE json_extract(p.value,'$.requirement.work_id')=?1))
                 ORDER BY w.id LIMIT 101",
                work_dependents(SqlDialect::Postgres),
                "SELECT DISTINCT w.id FROM hub_work_items w LEFT JOIN hub_work_declarations d ON d.work=w.id
                 WHERE w.state<>'finished' AND ((d.work IS NULL AND EXISTS(SELECT 1 FROM hub_work_relations r WHERE r.work=w.id AND r.related=$1 AND r.kind='depends_on'))
                 OR EXISTS(SELECT 1 FROM jsonb_array_elements(d.snapshot::jsonb->'prerequisites') p WHERE p->'requirement'->>'work_id'=$1))
                 ORDER BY w.id LIMIT 101",
            ),
            (
                work_dependency_notice_high_water(SqlDialect::Sqlite),
                "SELECT COALESCE(MAX(n.event_seq),0) FROM hub_work_dependency_notices n JOIN hub_work_items w ON w.id=n.work
                 WHERE w.provider=?1 AND w.host=?2 AND w.repository=?3 AND w.repository_id IS ?4",
                work_dependency_notice_high_water(SqlDialect::Postgres),
                "SELECT COALESCE(MAX(n.event_seq),0) FROM hub_work_dependency_notices n JOIN hub_work_items w ON w.id=n.work
                 WHERE w.provider=$1 AND w.host=$2 AND w.repository=$3 AND w.repository_id IS NOT DISTINCT FROM $4",
            ),
            (
                work_dependency_notice_page(SqlDialect::Sqlite),
                "SELECT n.event_seq,n.snapshot,w.snapshot FROM hub_work_dependency_notices n JOIN hub_work_items w ON w.id=n.work
                 WHERE n.event_seq>?1 AND n.event_seq<=?2 AND w.provider=?3 AND w.host=?4 AND w.repository=?5 AND w.repository_id IS ?6
                 AND (NOT ?10 OR w.state<>'finished')
                 AND EXISTS(SELECT 1 FROM json_each(n.snapshot,'$.recipients') r JOIN hub_work_items recipient ON recipient.id=r.value
                 WHERE ((?10 AND recipient.owner=?11 AND recipient.id<>n.work) OR (NOT ?10 AND recipient.lead_token=?7 AND recipient.lead_session=?8)))
                 ORDER BY n.event_seq LIMIT ?9",
                work_dependency_notice_page(SqlDialect::Postgres),
                "SELECT n.event_seq,n.snapshot,w.snapshot FROM hub_work_dependency_notices n JOIN hub_work_items w ON w.id=n.work
                 WHERE n.event_seq>$1 AND n.event_seq<=$2 AND w.provider=$3 AND w.host=$4 AND w.repository=$5 AND w.repository_id IS NOT DISTINCT FROM $6
                 AND (NOT $10 OR w.state<>'finished')
                 AND EXISTS(SELECT 1 FROM jsonb_array_elements_text(n.snapshot::jsonb->'recipients') r JOIN hub_work_items recipient ON recipient.id=r.value
                 WHERE (($10 AND recipient.owner=$11 AND recipient.id<>n.work) OR (NOT $10 AND recipient.lead_token=$7 AND recipient.lead_session=$8)))
                 ORDER BY n.event_seq LIMIT $9",
            ),
            (
                work_dependency_notice_incomplete(SqlDialect::Sqlite),
                "SELECT EXISTS(SELECT 1 FROM hub_work_dependency_notices n JOIN hub_work_items w ON w.id=n.work
                 WHERE w.provider=?1 AND w.host=?2 AND w.repository=?3 AND w.repository_id IS ?4
                 AND json_extract(n.snapshot,'$.notification_fanout_complete')=0)",
                work_dependency_notice_incomplete(SqlDialect::Postgres),
                "SELECT EXISTS(SELECT 1 FROM hub_work_dependency_notices n JOIN hub_work_items w ON w.id=n.work
                 WHERE w.provider=$1 AND w.host=$2 AND w.repository=$3 AND w.repository_id IS NOT DISTINCT FROM $4
                 AND n.snapshot::jsonb->>'notification_fanout_complete'='false')",
            ),
            (
                skill_adoption_clear(SqlDialect::Sqlite),
                "DELETE FROM hub_skill_adoptions WHERE repository_scope = ?1 AND (?2 IS NULL OR source = ?2)",
                skill_adoption_clear(SqlDialect::Postgres),
                "DELETE FROM hub_skill_adoptions WHERE repository_scope = $1 AND ($2::text IS NULL OR source = $2)",
            ),
            (
                skill_run_heads(SqlDialect::Sqlite),
                "SELECT run_id, branch, skill, skill_sha256 FROM hub_skill_evidence
                 WHERE seq IN (SELECT MAX(seq) FROM hub_skill_evidence WHERE repository_scope = ?1 GROUP BY run_id)
                   AND (?2 IS NULL OR branch = ?2) AND (?3 IS NULL OR run_id = ?3)
                 ORDER BY seq DESC LIMIT ?4",
                skill_run_heads(SqlDialect::Postgres),
                "SELECT run_id, branch, skill, skill_sha256 FROM hub_skill_evidence
                 WHERE seq IN (SELECT MAX(seq) FROM hub_skill_evidence WHERE repository_scope = $1 GROUP BY run_id)
                   AND ($2::text IS NULL OR branch = $2) AND ($3::text IS NULL OR run_id = $3)
                 ORDER BY seq DESC LIMIT $4",
            ),
            (
                user_for_upsert_select(SqlDialect::Sqlite),
                "SELECT id, login, display_name, disabled FROM hub_users WHERE provider = ?1 AND host = ?2 AND forge_user_id = ?3",
                user_for_upsert_select(SqlDialect::Postgres),
                "SELECT id, login, display_name, disabled FROM hub_users WHERE provider = $1 AND host = $2 AND forge_user_id = $3 FOR UPDATE",
            ),
            (
                user_exists_select(SqlDialect::Sqlite),
                "SELECT 1 FROM hub_users WHERE id = ?1",
                user_exists_select(SqlDialect::Postgres),
                "SELECT 1 FROM hub_users WHERE id = $1 FOR SHARE",
            ),
            (
                agent_token_insert(SqlDialect::Sqlite),
                "INSERT INTO hub_agent_tokens (id, owner, name, repository, digest, expires_at, created_at, repository_id, read_only)
                 SELECT ?1, id, ?3, ?4, ?5, ?6, ?7, ?8, ?9 FROM hub_users WHERE id = ?2 AND disabled = 0",
                agent_token_insert(SqlDialect::Postgres),
                "INSERT INTO hub_agent_tokens (id, owner, name, repository, digest, expires_at, created_at, repository_id, read_only)
                 SELECT $1, id, $3, $4, $5, $6, $7, $8, $9 FROM hub_users WHERE id = $2 AND NOT disabled FOR SHARE",
            ),
            (
                authenticate_select(SqlDialect::Sqlite),
                "SELECT t.id, t.name, t.repository, t.expires_at, u.id, u.provider, u.host, u.forge_user_id, u.login, t.repository_id, t.read_only
                 FROM hub_agent_tokens t JOIN hub_users u ON u.id = t.owner
                 WHERE t.digest = ?1 AND t.revoked = 0 AND t.expires_at > ?2 AND u.disabled = 0",
                authenticate_select(SqlDialect::Postgres),
                "SELECT t.id, t.name, t.repository, t.expires_at, u.id, u.provider, u.host, u.forge_user_id, u.login, t.repository_id, t.read_only
                 FROM hub_agent_tokens t JOIN hub_users u ON u.id = t.owner
                 WHERE t.digest = $1 AND NOT t.revoked AND t.expires_at > $2 AND NOT u.disabled",
            ),
            (
                human_session_insert(SqlDialect::Sqlite),
                "INSERT INTO hub_browser_sessions (digest, owner, created_at, expires_at, kind, device_id)
                 SELECT ?1, id, ?3, ?4, ?5, NULL FROM hub_users WHERE id = ?2 AND disabled = 0",
                human_session_insert(SqlDialect::Postgres),
                "INSERT INTO hub_browser_sessions (digest, owner, created_at, expires_at, kind, device_id)
                 SELECT $1, id, $3, $4, $5, NULL FROM hub_users WHERE id = $2 AND NOT disabled FOR SHARE",
            ),
            (
                human_session_bind_device(SqlDialect::Sqlite),
                "UPDATE hub_browser_sessions SET device_id = ?3
                 WHERE digest = ?1 AND owner = ?2 AND kind = ?4 AND device_id IS NULL AND expires_at > ?5
                 AND EXISTS (SELECT 1 FROM hub_users WHERE id = ?2 AND disabled = 0)",
                human_session_bind_device(SqlDialect::Postgres),
                "UPDATE hub_browser_sessions SET device_id = $3
                 WHERE digest = $1 AND owner = $2 AND kind = $4 AND device_id IS NULL AND expires_at > $5
                 AND EXISTS (SELECT 1 FROM hub_users WHERE id = $2 AND NOT disabled)",
            ),
            (
                change_session_select(SqlDialect::Sqlite),
                "SELECT identity,event_count,watermark,start_count,start_sequence,end_count,end_sequence
                 FROM hub_change_sessions WHERE work=?1 AND generation=?2 AND session_id=?3",
                change_session_select(SqlDialect::Postgres),
                "SELECT identity,event_count,watermark,start_count,start_sequence,end_count,end_sequence
                 FROM hub_change_sessions WHERE work=$1 AND generation=$2 AND session_id=$3 FOR UPDATE",
            ),
            (
                change_session_insert(SqlDialect::Sqlite),
                "INSERT INTO hub_change_sessions
                 (work,session_id,generation,identity,watermark,event_count,gap_count,started,ended,start_sequence,end_sequence,lifecycle_valid,first_observed_at,last_observed_at,updated_at)
                 VALUES (?1,?2,?3,?4,0,0,0,0,0,NULL,NULL,0,?5,?5,?6)",
                change_session_insert(SqlDialect::Postgres),
                "INSERT INTO hub_change_sessions
                 (work,session_id,generation,identity,watermark,event_count,gap_count,started,ended,start_sequence,end_sequence,lifecycle_valid,first_observed_at,last_observed_at,updated_at)
                 VALUES ($1,$2,$3,$4,0,0,0,FALSE,FALSE,NULL,NULL,FALSE,$5,$5,$6)",
            ),
            (
                change_session_update(SqlDialect::Sqlite),
                "UPDATE hub_change_sessions SET watermark=?4,event_count=?5,gap_count=gap_count+?6,started=?7,ended=?8,start_sequence=?9,end_sequence=?10,lifecycle_valid=?11,last_observed_at=max(last_observed_at,?12),updated_at=?13,start_count=?14,end_count=?15
                 WHERE work=?1 AND generation=?2 AND session_id=?3",
                change_session_update(SqlDialect::Postgres),
                "UPDATE hub_change_sessions SET watermark=$4,event_count=$5,gap_count=gap_count+$6,started=$7,ended=$8,start_sequence=$9,end_sequence=$10,lifecycle_valid=$11,last_observed_at=GREATEST(last_observed_at,$12),updated_at=$13,start_count=$14,end_count=$15
                 WHERE work=$1 AND generation=$2 AND session_id=$3",
            ),
            (
                change_operations_count(SqlDialect::Sqlite),
                "SELECT COUNT(*) FROM hub_change_operations WHERE work=?1",
                change_operations_count(SqlDialect::Postgres),
                "SELECT COUNT(*)::bigint FROM hub_change_operations WHERE work=$1",
            ),
            (
                change_actions_count(SqlDialect::Sqlite),
                "SELECT COUNT(*) FROM hub_change_actions WHERE work=?1",
                change_actions_count(SqlDialect::Postgres),
                "SELECT COUNT(*)::bigint FROM hub_change_actions WHERE work=$1",
            ),
            (
                change_action_select_for_finish(SqlDialect::Sqlite),
                "SELECT author_token,generation,started_at,finish_request,start_request FROM hub_change_actions WHERE work=?1 AND action_id=?2",
                change_action_select_for_finish(SqlDialect::Postgres),
                "SELECT author_token,generation,started_at,finish_request,start_request FROM hub_change_actions WHERE work=$1 AND action_id=$2 FOR UPDATE",
            ),
            (
                change_shared_body_tombstone_update(SqlDialect::Sqlite),
                "UPDATE hub_change_shared_bodies SET state='deleted', deleted_at=?4, deleted_by=?5
                 WHERE work=?1 AND digest=?2 AND (?3 IS NULL OR author=?3) AND state<>'deleted'",
                change_shared_body_tombstone_update(SqlDialect::Postgres),
                "UPDATE hub_change_shared_bodies SET state='deleted', deleted_at=$4, deleted_by=$5
                 WHERE work=$1 AND digest=$2 AND ($3::text IS NULL OR author=$3) AND state<>'deleted'",
            ),
            (
                change_shared_body_tombstone_select(SqlDialect::Sqlite),
                "SELECT work,digest,size_bytes,session_id,generation,event_id,sequence,declared_token,declared_at,state,uploaded_at,expires_at,deleted_at,deleted_by,physical_deleted_at,author,delete_attempts FROM hub_change_shared_bodies
                 WHERE work=?1 AND digest=?2 AND (?3 IS NULL OR author=?3) ORDER BY author",
                change_shared_body_tombstone_select(SqlDialect::Postgres),
                "SELECT work,digest,size_bytes,session_id,generation,event_id,sequence,declared_token,declared_at,state,uploaded_at,expires_at,deleted_at,deleted_by,physical_deleted_at,author,delete_attempts FROM hub_change_shared_bodies
                 WHERE work=$1 AND digest=$2 AND ($3::text IS NULL OR author=$3) ORDER BY author",
            ),
            (
                change_shared_body_demote_available(SqlDialect::Sqlite),
                "UPDATE hub_change_shared_bodies SET state='declared'
                 WHERE work=?1 AND digest=?2 AND (?3 IS NULL OR author=?3) AND state='available'",
                change_shared_body_demote_available(SqlDialect::Postgres),
                "UPDATE hub_change_shared_bodies SET state='declared'
                 WHERE work=$1 AND digest=$2 AND ($3::text IS NULL OR author=$3) AND state='available'",
            ),
            (
                change_record_session_stats(SqlDialect::Sqlite),
                "SELECT COUNT(*), COALESCE(SUM(gap_count + CASE WHEN watermark > event_count THEN watermark-event_count ELSE 0 END),0), COALESCE(SUM(CASE WHEN lifecycle_valid=1 AND start_sequence=1 AND end_sequence=watermark THEN 1 ELSE 0 END),0) FROM hub_change_sessions WHERE work=?1 AND generation=?2",
                change_record_session_stats(SqlDialect::Postgres),
                "SELECT COUNT(*)::bigint, COALESCE(SUM(gap_count + CASE WHEN watermark > event_count THEN watermark-event_count ELSE 0 END),0)::bigint, COALESCE(COUNT(*) FILTER (WHERE lifecycle_valid AND start_sequence=1 AND end_sequence=watermark),0)::bigint FROM hub_change_sessions WHERE work=$1 AND generation=$2",
            ),
            (
                change_record_setup_count(SqlDialect::Sqlite),
                "SELECT COUNT(*) FROM hub_change_events WHERE work=?1 AND generation=?2 AND json_type(event,'$.setup') IS NOT NULL",
                change_record_setup_count(SqlDialect::Postgres),
                "SELECT COUNT(*)::bigint FROM hub_change_events WHERE work=$1 AND generation=$2 AND event::jsonb ? 'setup'",
            ),
            (
                change_record_setups(SqlDialect::Sqlite),
                "WITH latest AS ( SELECT session_id, json_extract(event,'$.setup.model') AS model, json_extract(event,'$.setup.permission_mode') AS permission_mode, json_extract(event,'$.setup.effort') AS effort, ROW_NUMBER() OVER (PARTITION BY session_id ORDER BY sequence DESC) AS rank FROM hub_change_events WHERE work=?1 AND generation=?2 AND json_type(event,'$.setup') IS NOT NULL ), picked AS ( SELECT latest.*, COUNT(*) OVER () AS total FROM latest WHERE rank=1 ) SELECT picked.session_id, json_extract(s.identity,'$.parent_session_id'), picked.model, picked.permission_mode, picked.effort, picked.total FROM picked JOIN hub_change_sessions s ON s.work=?1 AND s.generation=?2 AND s.session_id=picked.session_id ORDER BY picked.session_id LIMIT ?3",
                change_record_setups(SqlDialect::Postgres),
                "WITH latest AS ( SELECT session_id, event::jsonb->'setup'->>'model' AS model, event::jsonb->'setup'->>'permission_mode' AS permission_mode, event::jsonb->'setup'->>'effort' AS effort, ROW_NUMBER() OVER (PARTITION BY session_id ORDER BY sequence DESC) AS rank FROM hub_change_events WHERE work=$1 AND generation=$2 AND event::jsonb ? 'setup' ), picked AS ( SELECT latest.*, COUNT(*) OVER () AS total FROM latest WHERE rank=1 ) SELECT picked.session_id, s.identity::jsonb->>'parent_session_id', picked.model, picked.permission_mode, picked.effort, picked.total FROM picked JOIN hub_change_sessions s ON s.work=$1 AND s.generation=$2 AND s.session_id=picked.session_id ORDER BY picked.session_id COLLATE \"C\" LIMIT $3",
            ),
            (
                change_record_usage_count(SqlDialect::Sqlite),
                "SELECT COUNT(*) FROM hub_work_model_usage WHERE work=?1 AND generation=?2",
                change_record_usage_count(SqlDialect::Postgres),
                "SELECT COUNT(*)::bigint FROM hub_work_model_usage WHERE work=$1 AND generation=$2",
            ),
            (
                change_record_latest_action(SqlDialect::Sqlite),
                "WITH scoped AS ( SELECT a.*, COALESCE(CAST(json_extract(a.start_request,'$.observed_order') AS INTEGER),0) AS observed_order, json_extract(a.start_request,'$.observation_scope_id') AS observation_scope_id, COALESCE(json_extract(a.start_request,'$.observation_scope_id'),a.action_id) AS scope_key FROM hub_change_actions a WHERE a.work=?1 AND a.generation=?2 ), scope_state AS ( SELECT scoped.*, MIN(CASE WHEN observation_scope_id IS NOT NULL AND observed_order>0 THEN 1 ELSE 0 END) OVER (PARTITION BY scope_key,session_id) AS all_ordered FROM scoped ), ranked AS ( SELECT scope_state.*, ROW_NUMBER() OVER (PARTITION BY scope_key,session_id ORDER BY CASE WHEN all_ordered=1 THEN observed_order ELSE received_order END DESC, received_order DESC) AS scope_rank FROM scope_state ) SELECT start_request,finish_request,source_id,author_token FROM ranked WHERE scope_rank=1 ORDER BY received_order DESC LIMIT 1",
                change_record_latest_action(SqlDialect::Postgres),
                "WITH scoped AS ( SELECT a.*, COALESCE((a.start_request::jsonb->>'observed_order')::bigint,0) AS observed_order, a.start_request::jsonb->>'observation_scope_id' AS observation_scope_id, COALESCE(a.start_request::jsonb->>'observation_scope_id',a.action_id) AS scope_key FROM hub_change_actions a WHERE a.work=$1 AND a.generation=$2 ), scope_state AS ( SELECT scoped.*, MIN(CASE WHEN observation_scope_id IS NOT NULL AND observed_order>0 THEN 1 ELSE 0 END) OVER (PARTITION BY scope_key,session_id) AS all_ordered FROM scoped ), ranked AS ( SELECT scope_state.*, ROW_NUMBER() OVER (PARTITION BY scope_key,session_id ORDER BY CASE WHEN all_ordered=1 THEN observed_order ELSE received_order END DESC, received_order DESC) AS scope_rank FROM scope_state ) SELECT start_request,finish_request,source_id,author_token FROM ranked WHERE scope_rank=1 ORDER BY received_order DESC LIMIT 1",
            ),
            (
                change_record_latest_decision(SqlDialect::Sqlite),
                "SELECT event_seq,snapshot FROM hub_work_versions WHERE work=?1 AND json_extract(snapshot,'$.current.kind')='decision' ORDER BY event_seq DESC LIMIT 1",
                change_record_latest_decision(SqlDialect::Postgres),
                "SELECT event_seq,snapshot::text FROM hub_work_versions WHERE work=$1 AND snapshot::jsonb #>> '{current,kind}'='decision' ORDER BY event_seq DESC LIMIT 1",
            ),
            (
                work_only_joins_since(SqlDialect::Sqlite),
                "SELECT EXISTS(SELECT 1 FROM hub_events WHERE subject = ?1 AND seq = ?2 AND seq < ?3)
                 AND NOT EXISTS(SELECT 1 FROM hub_events WHERE subject = ?1
                     AND seq > ?2 AND seq <= ?3 AND kind <> 'work_joined')
                 AND ?2 >= COALESCE((SELECT MAX(r.event_floor_seq) FROM hub_work_retention r
                     JOIN hub_work_items w ON w.id = ?1 AND r.provider = w.provider
                     AND r.host = w.host AND r.repository = w.repository
                     AND r.repository_id IS w.repository_id), 0)",
                work_only_joins_since(SqlDialect::Postgres),
                "SELECT EXISTS(SELECT 1 FROM hub_events WHERE subject = $1 AND seq = $2 AND seq < $3)
                 AND NOT EXISTS(SELECT 1 FROM hub_events WHERE subject = $1
                     AND seq > $2 AND seq <= $3 AND kind <> 'work_joined')
                 AND $2 >= COALESCE((SELECT MAX(r.event_floor_seq) FROM hub_work_retention r
                     JOIN hub_work_items w ON w.id = $1 AND r.provider = w.provider
                     AND r.host = w.host AND r.repository = w.repository
                     AND r.repository_id IS NOT DISTINCT FROM w.repository_id), 0)",
            ),
            (
                work_retention_event_floor(SqlDialect::Sqlite),
                "SELECT COALESCE(MAX(event_floor_seq),0) FROM hub_work_retention
                 WHERE provider=?1 AND host=?2 AND repository=?3 AND repository_id IS ?4",
                work_retention_event_floor(SqlDialect::Postgres),
                "SELECT COALESCE(MAX(event_floor_seq),0) FROM hub_work_retention
                 WHERE provider=$1 AND host=$2 AND repository=$3 AND repository_id IS NOT DISTINCT FROM $4",
            ),
        ] {
            assert_eq!(words(&rendered_sqlite), words(old_sqlite));
            assert_eq!(words(&rendered_pg), words(old_pg));
        }
    }
}
