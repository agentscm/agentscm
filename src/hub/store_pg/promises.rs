use super::*;

const PROMISE_OPERATION_LOCK_CLASS: i32 = 0x7072_6f6d;

fn promise_kind(kind: PromiseVersionKindV1) -> &'static str {
    match kind {
        PromiseVersionKindV1::Create => "create",
        PromiseVersionKindV1::Adopt => "adopt",
        PromiseVersionKindV1::Amend => "amend",
        PromiseVersionKindV1::Correct => "correct",
        PromiseVersionKindV1::Retire => "retire",
        PromiseVersionKindV1::Transfer => "transfer",
        PromiseVersionKindV1::RecoveryTransfer => "recovery_transfer",
    }
}

fn promise_state(state: PromiseStateV1) -> &'static str {
    match state {
        PromiseStateV1::Active => "active",
        PromiseStateV1::Retired => "retired",
    }
}

fn promise_actor_active(
    tx: &mut postgres::Transaction<'_>,
    actor_user: &str,
    actor_token: Option<&str>,
    now: i64,
) -> Result<()> {
    let active: bool = match actor_token {
        Some(token) => tx
            .query_one(
                "SELECT EXISTS(SELECT 1 FROM hub_users u JOIN hub_agent_tokens t ON t.owner=u.id
                 WHERE u.id=$1 AND u.disabled=FALSE AND t.id=$2 AND t.revoked=FALSE AND t.expires_at>$3)",
                &[&actor_user, &token, &now],
            )?
            .get(0),
        None => tx
            .query_one(
                "SELECT EXISTS(SELECT 1 FROM hub_users WHERE id=$1 AND disabled=FALSE)",
                &[&actor_user],
            )?
            .get(0),
    };
    if !active {
        return Err(HubError::Unauthorized);
    }
    Ok(())
}

fn promise_operation_lock(
    tx: &mut postgres::Transaction<'_>,
    workspace_id: &str,
    operation_id: &str,
) -> Result<()> {
    let key = json_string(&(workspace_id, operation_id))?;
    tx.query_one(
        "SELECT pg_advisory_xact_lock($1, hashtext($2))",
        &[&PROMISE_OPERATION_LOCK_CLASS, &key],
    )?;
    Ok(())
}

fn promise_replay(
    tx: &mut postgres::Transaction<'_>,
    workspace_id: &str,
    operation_id: &str,
    actor_user: &str,
    actor_token: Option<&str>,
    fingerprint: &str,
) -> Result<Option<String>> {
    let row = tx.query_opt(
        "SELECT actor_user,actor_token,fingerprint,response FROM hub_promise_operations
         WHERE workspace_id=$1 AND operation_id=$2",
        &[&workspace_id, &operation_id],
    )?;
    match row {
        Some(row)
            if row.get::<_, String>(0) == actor_user
                && row.get::<_, Option<String>>(1).as_deref() == actor_token
                && row.get::<_, String>(2) == fingerprint =>
        {
            Ok(Some(row.get(3)))
        }
        Some(_) => Err(HubError::Invalid("promise_idempotency_conflict".into())),
        None => Ok(None),
    }
}

#[allow(
    clippy::too_many_arguments,
    reason = "each value is an independent immutable operation receipt column"
)]
fn promise_record_operation(
    tx: &mut postgres::Transaction<'_>,
    workspace_id: &str,
    operation_id: &str,
    actor_user: &str,
    actor_token: Option<&str>,
    fingerprint: &str,
    response: &str,
    now: i64,
) -> Result<()> {
    tx.execute(
        "INSERT INTO hub_promise_operations
         (workspace_id,operation_id,actor_user,actor_token,fingerprint,response,created_at)
         VALUES($1,$2,$3,$4,$5,$6,$7)",
        &[
            &workspace_id,
            &operation_id,
            &actor_user,
            &actor_token,
            &fingerprint,
            &response,
            &now,
        ],
    )?;
    Ok(())
}

fn promise_insert_version(
    tx: &mut postgres::Transaction<'_>,
    version: &PromiseVersionV1,
) -> Result<()> {
    let payload = encode_promise(version)?;
    let current_scope = encode_promise(&version.repository_admissions)?;
    let number = i64::try_from(version.reference.version)
        .map_err(|_| HubError::Invalid("promise version exceeds storage range".into()))?;
    tx.execute(
        "INSERT INTO hub_promise_versions
         (promise_id,version,digest,prior_digest,kind,actor_user,payload,current_scope,created_at)
         VALUES($1,$2,$3,$4,$5,$6,$7,($8::text)::jsonb,$9)",
        &[
            &version.reference.promise_id,
            &number,
            &version.reference.digest,
            &version.prior_digest,
            &promise_kind(version.kind),
            &version.created_by,
            &payload,
            &current_scope,
            &version.created_at,
        ],
    )?;
    for admission in &version.repository_admissions {
        let encoded = encode_promise(admission)?;
        tx.execute(
            "INSERT INTO hub_promise_version_repositories
             (workspace_id,promise_id,version,repository_id,admission) VALUES($1,$2,$3,$4,$5)",
            &[
                &version.reference.workspace_id,
                &version.reference.promise_id,
                &number,
                &admission.repository_id,
                &encoded,
            ],
        )?;
    }
    Ok(())
}

fn promise_current(
    client: &mut impl postgres::GenericClient,
    workspace_id: &str,
    promise_id: &str,
    lock: bool,
) -> Result<Option<PromiseVersionV1>> {
    let suffix = if lock { " FOR UPDATE OF p" } else { "" };
    let row = client.query_opt(
        &format!(
            "SELECT p.current_version,p.current_digest,v.payload,v.current_scope::text
             FROM hub_promises p JOIN hub_promise_versions v
               ON v.promise_id=p.id AND v.version=p.current_version
             WHERE p.workspace_id=$1 AND p.id=$2{suffix}"
        ),
        &[&workspace_id, &promise_id],
    )?;
    row.map(|row| {
        let decoded = decode_promise_current_row(
            workspace_id,
            promise_id,
            row.get(0),
            &row.get::<_, String>(1),
            &row.get::<_, String>(2),
        )?;
        if decode_current_scope(&row.get::<_, String>(3)).as_deref()
            != Some(decoded.repository_admissions.as_slice())
            || !promise_index_exact(client, &decoded)?
        {
            return Err(HubError::Unavailable(
                "promise current scope mismatch".into(),
            ));
        }
        Ok(decoded)
    })
    .transpose()
}

fn decode_promise_current_row(
    workspace_id: &str,
    promise_id: &str,
    version: i64,
    digest: &str,
    payload: &str,
) -> Result<PromiseVersionV1> {
    let decoded = decode_version(payload)?;
    if decoded.reference.version != u64::try_from(version).unwrap_or_default()
        || decoded.reference.digest != digest
        || decoded.reference.workspace_id != workspace_id
        || decoded.reference.promise_id != promise_id
    {
        return Err(HubError::Unavailable(
            "promise current pointer mismatch".into(),
        ));
    }
    Ok(decoded)
}

fn promise_index_exact(
    client: &mut impl postgres::GenericClient,
    version: &PromiseVersionV1,
) -> Result<bool> {
    let number = i64::try_from(version.reference.version).unwrap();
    let rows = client.query(
        "SELECT workspace_id,repository_id,admission FROM hub_promise_version_repositories
         WHERE promise_id=$1 AND version=$2 ORDER BY repository_id COLLATE \"C\" LIMIT 9",
        &[&version.reference.promise_id, &number],
    )?;
    let mut index = Vec::new();
    for row in rows {
        let workspace_id: String = row.get(0);
        let key: String = row.get(1);
        let admission: PromiseRepositoryAdmissionV1 =
            serde_json::from_str(&row.get::<_, String>(2))
                .map_err(|_| HubError::Unavailable("invalid promise repository index".into()))?;
        if workspace_id != version.reference.workspace_id || admission.repository_id != key {
            return Ok(false);
        }
        index.push(admission);
    }
    Ok(index == version.repository_admissions)
}

fn promise_lifetime_authorized(
    client: &mut impl postgres::GenericClient,
    workspace_id: &str,
    promise_id: &str,
    permitted: Option<&[String]>,
    current: &PromiseCurrentAdmissionsV1,
) -> Result<Option<Vec<PromiseRepositoryAdmissionV1>>> {
    let row = client.query_opt(
        "SELECT lifetime_scope::text FROM hub_promises WHERE workspace_id=$1 AND id=$2",
        &[&workspace_id, &promise_id],
    )?;
    Ok(row
        .as_ref()
        .and_then(|row| decode_lifetime_scope(&row.get::<_, String>(0)))
        .filter(|scope| scope_authorized(scope, permitted, current)))
}

fn promise_report_parent_authorized(
    client: &mut impl postgres::GenericClient,
    workspace_id: &str,
    promise_id: &str,
    permitted: Option<&[String]>,
    current: &PromiseCurrentAdmissionsV1,
) -> Result<bool> {
    let row = client.query_opt(
        "SELECT p.current_version,v.payload,v.current_scope::text FROM hub_promises p
         JOIN hub_promise_versions v ON v.promise_id=p.id AND v.version=p.current_version
         WHERE p.workspace_id=$1 AND p.id=$2",
        &[&workspace_id, &promise_id],
    )?;
    let Some(row) = row else {
        return Ok(false);
    };
    let version: i64 = row.get(0);
    let payload: String = row.get(1);
    let encoded_scope: String = row.get(2);
    Ok(
        encoded_admissions_authorized(&encoded_scope, permitted, current)
            && payload_admissions_authorized(
                &payload,
                workspace_id,
                promise_id,
                version,
                permitted,
                current,
            ),
    )
}

fn promise_version_visible(
    client: &mut impl postgres::GenericClient,
    workspace_id: &str,
    promise_id: &str,
    number: i64,
    permitted: Option<&[String]>,
    current: &PromiseCurrentAdmissionsV1,
) -> Result<Option<PromiseVersionV1>> {
    let row = client.query_opt(
        "SELECT v.digest,v.payload,v.current_scope::text FROM hub_promise_versions v
         JOIN hub_promises p ON p.id=v.promise_id
         WHERE p.workspace_id=$1 AND v.promise_id=$2 AND v.version=$3",
        &[&workspace_id, &promise_id, &number],
    )?;
    let Some(row) = row else {
        return Ok(None);
    };
    let digest: String = row.get(0);
    let payload: String = row.get(1);
    if !payload_admissions_authorized(
        &payload,
        workspace_id,
        promise_id,
        number,
        permitted,
        current,
    ) {
        return Ok(None);
    }
    let encoded_scope: String = row.get(2);
    if !encoded_admissions_authorized(&encoded_scope, permitted, current) {
        return Ok(None);
    }
    let scope = decode_current_scope(&encoded_scope)
        .ok_or_else(|| HubError::Unavailable("invalid promise version scope".into()))?;
    let version = decode_version(&payload)?;
    if version.reference.workspace_id != workspace_id
        || version.reference.promise_id != promise_id
        || i64::try_from(version.reference.version).ok() != Some(number)
        || version.reference.digest != digest
        || scope != version.repository_admissions
        || !promise_index_exact(client, &version)?
    {
        return Err(HubError::Unavailable(
            "promise version scope mismatch".into(),
        ));
    }
    Ok(Some(version))
}

fn promise_input_visible(
    client: &mut impl postgres::GenericClient,
    workspace_id: &str,
    input_id: &str,
    permitted: Option<&[String]>,
    current: &PromiseCurrentAdmissionsV1,
) -> Result<Option<PromiseInputViewV1>> {
    let row = client.query_opt(
        "SELECT kind,repository_id,admission,promise_id,promise_version,promise_digest
         FROM hub_promise_inputs WHERE workspace_id=$1 AND id=$2",
        &[&workspace_id, &input_id],
    )?;
    let Some(row) = row else {
        return Ok(None);
    };
    let kind: String = row.get(0);
    let repository: String = row.get(1);
    let encoded: String = row.get(2);
    let promise_id: Option<String> = row.get(3);
    let version_number: Option<i64> = row.get(4);
    let digest: Option<String> = row.get(5);
    if permitted.is_some_and(|grants| !grants.contains(&repository)) {
        return Ok(None);
    }
    if encoded != encode_promise(&current_admission(current, &repository))? {
        return Ok(None);
    }
    if kind == "report" {
        let Some(promise_id) = promise_id.as_deref() else {
            return Ok(None);
        };
        let Some(lifetime) =
            promise_lifetime_authorized(client, workspace_id, promise_id, permitted, current)?
        else {
            return Ok(None);
        };
        if !lifetime
            .iter()
            .any(|admission| admission.repository_id == repository)
        {
            return Ok(None);
        }
        let Some(number) = version_number else {
            return Ok(None);
        };
        let Some(version) =
            promise_version_visible(client, workspace_id, promise_id, number, permitted, current)?
        else {
            return Ok(None);
        };
        if digest.as_deref() != Some(version.reference.digest.as_str()) {
            return Ok(None);
        }
    } else if kind != "proposal" {
        return Ok(None);
    }
    let row = client.query_one(
        "SELECT id,kind,repository_id,actor_user,actor_token IS NOT NULL,payload,
                adopted_promise,created_at FROM hub_promise_inputs WHERE workspace_id=$1 AND id=$2",
        &[&workspace_id, &input_id],
    )?;
    let view = decode_input_view(
        row.get(0),
        row.get(1),
        row.get(2),
        row.get(3),
        row.get(4),
        row.get(5),
        row.get(6),
        row.get(7),
    )?;
    if let PromiseInputV1::Report {
        promise_id: payload_id,
        promise_version,
        promise_digest,
        ..
    } = &view.payload
        && (promise_id.as_deref() != Some(payload_id.as_str())
            || version_number != i64::try_from(*promise_version).ok()
            || digest.as_deref() != Some(promise_digest.as_str()))
    {
        return Err(HubError::Unavailable(
            "promise input reference mismatch".into(),
        ));
    }
    Ok(Some(view))
}

fn promise_version_at(
    client: &mut impl postgres::GenericClient,
    reference: &crate::hub::promise::PromiseRefV1,
) -> Result<Option<PromiseVersionV1>> {
    let number = i64::try_from(reference.version).unwrap_or(-1);
    let row = client.query_opt(
        "SELECT v.payload FROM hub_promise_versions v JOIN hub_promises p ON p.id=v.promise_id
         WHERE p.workspace_id=$1 AND v.promise_id=$2 AND v.version=$3 AND v.digest=$4",
        &[
            &reference.workspace_id,
            &reference.promise_id,
            &number,
            &reference.digest,
        ],
    )?;
    row.map(|row| decode_version(&row.get::<_, String>(0)))
        .transpose()
}

fn promise_receipt_matches(
    client: &mut impl postgres::GenericClient,
    receipt: &PromiseReceiptV1,
    admissions: &[PromiseRepositoryAdmissionV1],
) -> Result<()> {
    let version = promise_version_at(client, &receipt.reference)?
        .ok_or_else(|| HubError::Unavailable("retained promise receipt version missing".into()))?;
    if version.repository_admissions != admissions {
        return Err(HubError::Invalid("promise_not_found".into()));
    }
    Ok(())
}

impl PgStore {
    pub(super) fn promise_create(
        &self,
        workspace_id: &str,
        actor_user: &str,
        request: &PromiseCreateV1,
        admissions: &[PromiseRepositoryAdmissionV1],
        now: i64,
    ) -> Result<PromiseReceiptV1> {
        request.validate()?;
        let fingerprint = operation_fingerprint("create", workspace_id, actor_user, request)?;
        self.run(false, |client| {
            let mut tx = client.transaction()?;
            promise_operation_lock(&mut tx, workspace_id, &request.operation_id)?;
            promise_actor_active(&mut tx, actor_user, None, now)?;
            if let Some(response) = promise_replay(
                &mut tx,
                workspace_id,
                &request.operation_id,
                actor_user,
                None,
                &fingerprint,
            )? {
                let mut receipt: PromiseReceiptV1 = serde_json::from_str(&response)
                    .map_err(|_| HubError::Unavailable("invalid promise receipt".into()))?;
                promise_receipt_matches(&mut tx,&receipt,admissions)?;
                receipt.replayed = true;
                tx.commit()?;
                return Ok(receipt);
            }
            ensure_admissions_digest(workspace_id, admissions, &request.expected_admissions_digest)?;
            let promise_id = new_id("prm")?;
            let version = PromiseVersionV1::initial(
                workspace_id,
                &promise_id,
                actor_user,
                None,
                request.definition.clone(),
                admissions.to_vec(),
                now,
            )?;
            let lifetime = encode_promise(&extend_lifetime(&[], &version.repository_admissions)?)?;
            tx.execute(
                "INSERT INTO hub_promises
                 (id,workspace_id,steward_user,current_version,current_digest,lifetime_scope,state,created_at)
                 VALUES($1,$2,$3,1,$4,($5::text)::jsonb,'active',$6)",
                &[
                    &promise_id,
                    &workspace_id,
                    &actor_user,
                    &version.reference.digest,
                    &lifetime,
                    &now,
                ],
            )?;
            promise_insert_version(&mut tx, &version)?;
            let receipt = PromiseReceiptV1 {
                reference: version.reference.clone(),
                replayed: false,
            };
            let response = encode_promise(&receipt)?;
            promise_record_operation(
                &mut tx,
                workspace_id,
                &request.operation_id,
                actor_user,
                None,
                &fingerprint,
                &response,
                now,
            )?;
            append(
                &mut tx,
                &Event::new(
                    "promise_created",
                    &promise_id,
                    json!({"workspace_id":workspace_id,"version":1,"digest":version.reference.digest,"actor":actor_user}),
                )?,
            )?;
            tx.commit()?;
            Ok(receipt)
        })
    }

    pub(super) fn promise_adopt(
        &self,
        workspace_id: &str,
        actor_user: &str,
        request: &PromiseAdoptV1,
        admissions: &[PromiseRepositoryAdmissionV1],
        now: i64,
    ) -> Result<PromiseReceiptV1> {
        request.validate()?;
        let fingerprint = operation_fingerprint("adopt", workspace_id, actor_user, request)?;
        self.run(false, |client| {
            let mut tx = client.transaction()?;
            promise_operation_lock(&mut tx, workspace_id, &request.operation_id)?;
            promise_actor_active(&mut tx, actor_user, None, now)?;
            if let Some(response) = promise_replay(
                &mut tx,
                workspace_id,
                &request.operation_id,
                actor_user,
                None,
                &fingerprint,
            )? {
                let mut receipt: PromiseReceiptV1 = serde_json::from_str(&response)
                    .map_err(|_| HubError::Unavailable("invalid promise receipt".into()))?;
                promise_receipt_matches(&mut tx,&receipt,admissions)?;
                receipt.replayed = true;
                tx.commit()?;
                return Ok(receipt);
            }
            ensure_admissions_digest(workspace_id, admissions, &request.expected_admissions_digest)?;
            let proposal = tx.query_opt(
                "SELECT repository_id,admission FROM hub_promise_inputs
                 WHERE id=$1 AND workspace_id=$2 AND kind='proposal' AND adopted_promise IS NULL
                 FOR UPDATE",
                &[&request.proposal_id, &workspace_id],
            )?;
            let proposal = proposal.ok_or_else(|| HubError::Invalid("promise_not_found".into()))?;
            let proposal_repository: String = proposal.get(0);
            if !request
                .definition
                .repositories
                .iter()
                .any(|repository| repository.repository_id == proposal_repository)
            {
                return Err(HubError::Invalid("promise_not_found".into()));
            }
            let proposal_admission: String = proposal.get(1);
            if admissions.iter().find(|item| item.repository_id == proposal_repository)
                .map(encode_promise).transpose()?.as_deref() != Some(proposal_admission.as_str()) {
                return Err(HubError::Invalid("promise_not_found".into()));
            }
            let promise_id = new_id("prm")?;
            let version = PromiseVersionV1::initial(
                workspace_id,
                &promise_id,
                actor_user,
                Some(request.proposal_id.clone()),
                request.definition.clone(),
                admissions.to_vec(),
                now,
            )?;
            let lifetime = encode_promise(&extend_lifetime(&[], &version.repository_admissions)?)?;
            tx.execute(
                "INSERT INTO hub_promises
                 (id,workspace_id,steward_user,current_version,current_digest,lifetime_scope,state,created_at)
                 VALUES($1,$2,$3,1,$4,($5::text)::jsonb,'active',$6)",
                &[
                    &promise_id,
                    &workspace_id,
                    &actor_user,
                    &version.reference.digest,
                    &lifetime,
                    &now,
                ],
            )?;
            promise_insert_version(&mut tx, &version)?;
            if tx.execute(
                "UPDATE hub_promise_inputs SET adopted_promise=$2
                 WHERE id=$1 AND adopted_promise IS NULL",
                &[&request.proposal_id, &promise_id],
            )? != 1
            {
                return Err(HubError::Invalid("promise_conflict".into()));
            }
            let receipt = PromiseReceiptV1 {
                reference: version.reference.clone(),
                replayed: false,
            };
            let response = encode_promise(&receipt)?;
            promise_record_operation(
                &mut tx,
                workspace_id,
                &request.operation_id,
                actor_user,
                None,
                &fingerprint,
                &response,
                now,
            )?;
            append(
                &mut tx,
                &Event::new(
                    "promise_adopted",
                    &promise_id,
                    json!({"workspace_id":workspace_id,"proposal_id":request.proposal_id,"digest":version.reference.digest,"actor":actor_user}),
                )?,
            )?;
            tx.commit()?;
            Ok(receipt)
        })
    }

    #[allow(clippy::too_many_arguments)] // Mirrors the Store trait signature.
    pub(super) fn promise_change(
        &self,
        workspace_id: &str,
        actor_user: &str,
        promise_id: &str,
        authority: PromiseChangeAuthority,
        request: &PromiseChangeV1,
        admissions: &[PromiseRepositoryAdmissionV1],
        current_map: &PromiseCurrentAdmissionsV1,
        now: i64,
    ) -> Result<PromiseReceiptV1> {
        request.validate()?;
        let fingerprint =
            operation_fingerprint("change", workspace_id, actor_user, &(promise_id, request))?;
        self.run(false, |client| {
            let mut tx = client.transaction()?;
            promise_operation_lock(&mut tx, workspace_id, &request.operation_id)?;
            promise_actor_active(&mut tx, actor_user, None, now)?;
            if let Some(response) = promise_replay(
                &mut tx,
                workspace_id,
                &request.operation_id,
                actor_user,
                None,
                &fingerprint,
            )? {
                let mut receipt: PromiseReceiptV1 = serde_json::from_str(&response)
                    .map_err(|_| HubError::Unavailable("invalid promise receipt".into()))?;
                promise_receipt_matches(&mut tx,&receipt,admissions)?;
                receipt.replayed = true;
                tx.commit()?;
                return Ok(receipt);
            }
            let current = promise_current(&mut tx, workspace_id, promise_id, true)?
                .ok_or_else(|| HubError::Invalid("promise_not_found".into()))?;
            if !admissions_current(&current.repository_admissions,current_map) {
                return Err(HubError::Invalid("promise_not_found".into()));
            }
            if authority == PromiseChangeAuthority::Steward && current.steward_user != actor_user {
                return Err(HubError::Invalid("promise_forbidden".into()));
            }
            if current.reference.version != request.expected_version
                || current.reference.digest != request.expected_digest
            {
                return Err(HubError::Invalid("promise_conflict".into()));
            }
            let version = current.next(actor_user, authority, request, admissions.to_vec(), now)?;
            let retained: String = tx.query_one(
                "SELECT lifetime_scope::text FROM hub_promises WHERE workspace_id=$1 AND id=$2",
                &[&workspace_id, &promise_id],
            )?.get(0);
            let retained = decode_lifetime_scope(&retained)
                .ok_or_else(|| HubError::Unavailable("invalid promise lifetime scope".into()))?;
            let lifetime = encode_promise(&extend_lifetime(&retained, &version.repository_admissions)?)?;
            promise_insert_version(&mut tx, &version)?;
            let old_version = i64::try_from(current.reference.version).unwrap();
            let new_version = i64::try_from(version.reference.version).unwrap();
            if tx.execute(
                "UPDATE hub_promises SET steward_user=$4,current_version=$5,current_digest=$6,state=$7,lifetime_scope=($9::text)::jsonb
                 WHERE workspace_id=$1 AND id=$2 AND current_version=$3 AND current_digest=$8",
                &[
                    &workspace_id,
                    &promise_id,
                    &old_version,
                    &version.steward_user,
                    &new_version,
                    &version.reference.digest,
                    &promise_state(version.state),
                    &current.reference.digest,
                    &lifetime,
                ],
            )? != 1
            {
                return Err(HubError::Invalid("promise_conflict".into()));
            }
            let receipt = PromiseReceiptV1 {
                reference: version.reference.clone(),
                replayed: false,
            };
            let response = encode_promise(&receipt)?;
            promise_record_operation(
                &mut tx,
                workspace_id,
                &request.operation_id,
                actor_user,
                None,
                &fingerprint,
                &response,
                now,
            )?;
            append(
                &mut tx,
                &Event::new(
                    "promise_changed",
                    promise_id,
                    json!({"workspace_id":workspace_id,"version":version.reference.version,"digest":version.reference.digest,"kind":promise_kind(version.kind),"actor":actor_user}),
                )?,
            )?;
            tx.commit()?;
            Ok(receipt)
        })
    }

    pub(super) fn promise_change_replay(
        &self,
        workspace_id: &str,
        actor_user: &str,
        promise_id: &str,
        request: &PromiseChangeV1,
        current: &PromiseCurrentAdmissionsV1,
        now: i64,
    ) -> Result<Option<PromiseReceiptV1>> {
        request.validate()?;
        let fingerprint =
            operation_fingerprint("change", workspace_id, actor_user, &(promise_id, request))?;
        self.run(false, |client| {
            let mut tx = client.transaction()?;
            promise_operation_lock(&mut tx, workspace_id, &request.operation_id)?;
            promise_actor_active(&mut tx, actor_user, None, now)?;
            let response = promise_replay(
                &mut tx,
                workspace_id,
                &request.operation_id,
                actor_user,
                None,
                &fingerprint,
            )?;
            let receipt = response
                .map(|value| {
                    let mut receipt: PromiseReceiptV1 = serde_json::from_str(&value)
                        .map_err(|_| HubError::Unavailable("invalid promise receipt".into()))?;
                    if receipt.reference.promise_id != promise_id
                        || receipt.reference.workspace_id != workspace_id
                    {
                        return Err(HubError::Unavailable(
                            "invalid promise receipt target".into(),
                        ));
                    }
                    let version =
                        promise_version_at(&mut tx, &receipt.reference)?.ok_or_else(|| {
                            HubError::Unavailable("retained promise replay version missing".into())
                        })?;
                    if !admissions_current(&version.repository_admissions, current) {
                        return Err(HubError::Invalid("promise_not_found".into()));
                    }
                    receipt.replayed = true;
                    Ok(receipt)
                })
                .transpose()?;
            tx.commit()?;
            Ok(receipt)
        })
    }

    pub(super) fn promise_input(
        &self,
        workspace_id: &str,
        actor_user: &str,
        actor_token: Option<&str>,
        request: &PromiseInputV1,
        admission: &PromiseRepositoryAdmissionV1,
        now: i64,
    ) -> Result<PromiseInputReceiptV1> {
        request.validate()?;
        admission.validate()?;
        if admission.repository_id != request.repository_id() {
            return Err(HubError::Invalid(
                "promise input admission differs from scope".into(),
            ));
        }
        let fingerprint_actor = actor_token.unwrap_or(actor_user);
        let fingerprint =
            operation_fingerprint(request.kind(), workspace_id, fingerprint_actor, request)?;
        self.run(false, |client| {
            let mut tx = client.transaction()?;
            promise_operation_lock(&mut tx, workspace_id, request.operation_id())?;
            promise_actor_active(&mut tx, actor_user, actor_token, now)?;
            if let Some(response) = promise_replay(
                &mut tx,
                workspace_id,
                request.operation_id(),
                actor_user,
                actor_token,
                &fingerprint,
            )? {
                let mut receipt: PromiseInputReceiptV1 = serde_json::from_str(&response)
                    .map_err(|_| HubError::Unavailable("invalid promise input receipt".into()))?;
                let retained = tx.query_opt("SELECT admission FROM hub_promise_inputs WHERE id=$1 AND workspace_id=$2",&[&receipt.input_id,&workspace_id])?
                    .ok_or_else(|| HubError::Unavailable("retained promise input missing".into()))?;
                let retained: PromiseRepositoryAdmissionV1 = serde_json::from_str(&retained.get::<_,String>(0))
                    .map_err(|_| HubError::Unavailable("invalid retained input admission".into()))?;
                if retained != *admission { return Err(HubError::Invalid("promise_not_found".into())); }
                receipt.replayed = true;
                tx.commit()?;
                return Ok(receipt);
            }
            let (promise_id, promise_version, promise_digest) = match request {
                PromiseInputV1::Proposal { .. } => (None, None, None),
                PromiseInputV1::Report {
                    promise_id,
                    promise_version,
                    promise_digest,
                    repository_id,
                    ..
                } => {
                    let current = promise_current(&mut tx, workspace_id, promise_id, true)?
                        .ok_or_else(|| HubError::Invalid("promise_not_found".into()))?;
                    if current.reference.version != *promise_version
                        || current.reference.digest != *promise_digest
                        || !current
                            .definition
                            .repositories
                            .iter()
                            .any(|repository| repository.repository_id == *repository_id)
                    {
                        return Err(HubError::Invalid("promise_conflict".into()));
                    }
                    if !current.repository_admissions.contains(admission) {
                        return Err(HubError::Invalid("promise_not_found".into()));
                    }
                    (
                        Some(promise_id.as_str()),
                        Some(i64::try_from(*promise_version).unwrap()),
                        Some(promise_digest.as_str()),
                    )
                }
            };
            let input_id = new_id(if matches!(request, PromiseInputV1::Proposal { .. }) {
                "prp"
            } else {
                "prr"
            })?;
            let payload = encode_promise(request)?;
            tx.execute(
                "INSERT INTO hub_promise_inputs
                 (id,workspace_id,kind,repository_id,admission,actor_user,actor_token,promise_id,promise_version,promise_digest,payload,adopted_promise,created_at)
                 VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,NULL,$12)",
                &[
                    &input_id,
                    &workspace_id,
                    &request.kind(),
                    &request.repository_id(),
                    &encode_promise(admission)?,
                    &actor_user,
                    &actor_token,
                    &promise_id,
                    &promise_version,
                    &promise_digest,
                    &payload,
                    &now,
                ],
            )?;
            let receipt = PromiseInputReceiptV1 {
                input_id: input_id.clone(),
                replayed: false,
            };
            let response = encode_promise(&receipt)?;
            promise_record_operation(
                &mut tx,
                workspace_id,
                request.operation_id(),
                actor_user,
                actor_token,
                &fingerprint,
                &response,
                now,
            )?;
            append(
                &mut tx,
                &Event::new(
                    "promise_input_recorded",
                    &input_id,
                    json!({"workspace_id":workspace_id,"kind":request.kind(),"repository_id":request.repository_id(),"actor":actor_user}),
                )?,
            )?;
            tx.commit()?;
            Ok(receipt)
        })
    }

    pub(super) fn promise_get(
        &self,
        workspace_id: &str,
        promise_id: &str,
        permitted_repositories: Option<&[String]>,
        current: &PromiseCurrentAdmissionsV1,
    ) -> Result<Option<PromiseViewV1>> {
        if permitted_repositories.is_some_and(<[String]>::is_empty) {
            return Ok(None);
        }
        let repositories = permitted_repositories.map(<[String]>::to_vec);
        let current_json = encode_promise(current)?;
        self.run(true, |client| {
            let row = client.query_opt(
                "SELECT p.current_version,p.current_digest,v.payload,v.current_scope::text
                 FROM hub_promises p JOIN hub_promise_versions v
                   ON v.promise_id=p.id AND v.version=p.current_version
                 WHERE p.workspace_id=$1 AND p.id=$2
                   AND jsonb_typeof(v.current_scope)='array'
                   AND jsonb_array_length(v.current_scope) BETWEEN 1 AND 8
                   AND ($3::text[] IS NULL OR NOT EXISTS(
                     SELECT 1 FROM jsonb_array_elements(v.current_scope) AS s(value)
                     WHERE jsonb_typeof(s.value)<>'object'
                        OR jsonb_typeof(s.value->'repository_id') IS DISTINCT FROM 'string'
                        OR NOT (s.value->>'repository_id'=ANY($3))))
                   AND NOT EXISTS (SELECT 1 FROM jsonb_array_elements(v.current_scope) AS s(value)
                     WHERE jsonb_typeof(s.value)<>'object'
                        OR jsonb_typeof(s.value->'repository_id') IS DISTINCT FROM 'string'
                        OR s.value<>COALESCE(($4::text)::jsonb->(s.value->>'repository_id'),
                         jsonb_build_object('repository_id',s.value->>'repository_id','forge',NULL,
                                            'native_repository_ids','[]'::jsonb)))",
                &[&workspace_id, &promise_id, &repositories, &current_json],
            )?;
            let Some(row) = row else {
                return Ok(None);
            };
            let encoded_scope: String = row.get(3);
            if !encoded_admissions_authorized(&encoded_scope, permitted_repositories, current) {
                return Ok(None);
            }
            let payload: String = row.get(2);
            if !payload_admissions_authorized(
                &payload,
                workspace_id,
                promise_id,
                row.get(0),
                permitted_repositories,
                current,
            ) {
                return Ok(None);
            }
            let scope = decode_current_scope(&encoded_scope)
                .ok_or_else(|| HubError::Unavailable("invalid promise scope".into()))?;
            let decoded = decode_promise_current_row(
                workspace_id,
                promise_id,
                row.get(0),
                &row.get::<_, String>(1),
                &payload,
            )?;
            if !admissions_current(&decoded.repository_admissions, current)
                || permitted_repositories.is_some_and(|grants| {
                    decoded
                        .definition
                        .repositories
                        .iter()
                        .any(|repository| !grants.contains(&repository.repository_id))
                })
            {
                return Ok(None);
            }
            if scope != decoded.repository_admissions || !promise_index_exact(client, &decoded)? {
                return Err(HubError::Unavailable(
                    "promise current index mismatch".into(),
                ));
            }
            Ok(Some(PromiseViewV1 { current: decoded }))
        })
    }

    pub(super) fn promise_input_get(
        &self,
        workspace_id: &str,
        input_id: &str,
        permitted_repositories: Option<&[String]>,
        current: &PromiseCurrentAdmissionsV1,
    ) -> Result<Option<PromiseInputViewV1>> {
        if !valid_promise_input_id(input_id) {
            return Err(HubError::Invalid("invalid promise input id".into()));
        }
        self.run(true, |client| {
            let mut tx = client
                .build_transaction()
                .isolation_level(postgres::IsolationLevel::RepeatableRead)
                .read_only(true)
                .start()?;
            promise_input_visible(
                &mut tx,
                workspace_id,
                input_id,
                permitted_repositories,
                current,
            )
        })
    }

    pub(super) fn promise_inputs(
        &self,
        workspace_id: &str,
        scope: PromiseInputScope<'_>,
        permitted_repositories: Option<&[String]>,
        after: Option<&str>,
        limit: usize,
        current: &PromiseCurrentAdmissionsV1,
    ) -> Result<PromiseInputPageV1> {
        if !(1..=crate::hub::promise::MAX_PROMISE_PAGE).contains(&limit)
            || after.is_some_and(|id| !valid_promise_input_id(id))
        {
            return Err(HubError::Invalid("invalid promise input page".into()));
        }
        let (kind, scope_id) = match scope {
            PromiseInputScope::Proposal(repository_id) => ("proposal", repository_id),
            PromiseInputScope::Report(promise_id) => ("report", promise_id),
        };
        self.run(true, |client| {
            let mut tx = client.build_transaction()
                .isolation_level(postgres::IsolationLevel::RepeatableRead)
                .read_only(true)
                .start()?;
            let scope = if kind == "report" {
                let Some(scope) = promise_lifetime_authorized(
                    &mut tx, workspace_id, scope_id, permitted_repositories, current,
                )? else {
                    return Err(HubError::Invalid("promise_not_found".into()));
                };
                if !promise_report_parent_authorized(
                    &mut tx, workspace_id, scope_id, permitted_repositories, current,
                )? {
                    return Err(HubError::Invalid("promise_not_found".into()));
                }
                scope
            } else if permitted_repositories.is_some_and(|grants| !grants.iter().any(|key| key == scope_id)) {
                return Ok(PromiseInputPageV1 { inputs: vec![], next: None });
            } else { vec![PromiseRepositoryAdmissionV1::unbound(scope_id)] };
            let scope_column = if kind == "proposal" { "repository_id" } else { "promise_id" };
            if let Some(cursor) = after {
                let cursor_exists: bool = tx.query_one(
                    &format!("SELECT EXISTS(SELECT 1 FROM hub_promise_inputs WHERE workspace_id=$1 AND kind=$2 AND {scope_column}=$3 AND id=$4)"),
                    &[&workspace_id, &kind, &scope_id, &cursor],
                )?.get(0);
                if !cursor_exists || promise_input_visible(
                    &mut tx, workspace_id, cursor, permitted_repositories, current,
                )?.is_none() {
                    return Err(HubError::Invalid("invalid promise input cursor".into()));
                }
            }
            if kind == "report" && promise_current(&mut tx, workspace_id, scope_id, false)?.is_none() {
                return Err(HubError::Invalid("promise_not_found".into()));
            }
            let encoded_by_key = scope.iter().map(|admission| {
                let key = admission.repository_id.clone();
                encode_promise(&current_admission(current, &key)).map(|encoded| (key, encoded))
            }).collect::<Result<BTreeMap<_, _>>>()?;
            let current_json = encode_promise(&encoded_by_key)?;
            let row_limit = i64::try_from(limit + 1).unwrap();
            let rows = tx.query(
                &format!("SELECT i.id FROM hub_promise_inputs i
                    WHERE i.workspace_id=$1 AND i.kind=$2 AND i.{scope_column}=$3
                      AND ($4='' OR (i.created_at,i.id)>(SELECT created_at,id FROM hub_promise_inputs WHERE id=$4))
                      AND i.admission=(($5::text)::jsonb->>i.repository_id)
                    ORDER BY i.created_at,i.id LIMIT $6"),
                &[&workspace_id, &kind, &scope_id, &after.unwrap_or(""), &current_json, &row_limit],
            )?;
            let mut inputs = Vec::with_capacity(rows.len());
            for row in rows {
                let id: String = row.get(0);
                let Some(input) = promise_input_visible(
                    &mut tx, workspace_id, &id, permitted_repositories, current,
                )? else {
                    return Err(HubError::Invalid("promise_not_found".into()));
                };
                inputs.push(input);
            }
            let next = if inputs.len() > limit {
                inputs.pop();
                inputs.last().map(|input| input.input_id.clone())
            } else { None };
            Ok(PromiseInputPageV1 { inputs, next })
        })
    }

    pub(super) fn promise_history(
        &self,
        workspace_id: &str,
        promise_id: &str,
        permitted_repositories: Option<&[String]>,
        before_version: Option<u64>,
        limit: usize,
        current: &PromiseCurrentAdmissionsV1,
    ) -> Result<Option<PromiseHistoryPageV1>> {
        if !(1..=crate::hub::promise::MAX_PROMISE_PAGE).contains(&limit)
            || before_version == Some(0)
        {
            return Err(HubError::Invalid("invalid promise page limit".into()));
        }
        self.run(true, |client| {
            let mut tx = client
                .build_transaction()
                .isolation_level(postgres::IsolationLevel::RepeatableRead)
                .read_only(true)
                .start()?;
            if promise_lifetime_authorized(
                &mut tx,
                workspace_id,
                promise_id,
                permitted_repositories,
                current,
            )?
            .is_none()
            {
                return if before_version.is_some() {
                    Err(HubError::Invalid("invalid promise history cursor".into()))
                } else {
                    Ok(None)
                };
            }
            if let Some(cursor) = before_version {
                promise_version_visible(
                    &mut tx,
                    workspace_id,
                    promise_id,
                    i64::try_from(cursor).unwrap_or(-1),
                    permitted_repositories,
                    current,
                )?
                .ok_or_else(|| HubError::Invalid("invalid promise history cursor".into()))?;
            }
            let before = before_version
                .map(|value| i64::try_from(value).unwrap_or(i64::MAX))
                .unwrap_or(i64::MAX);
            let row_limit = i64::try_from(limit + 1).unwrap();
            let rows = tx.query(
                "SELECT version FROM hub_promise_versions
                 WHERE promise_id=$1 AND version<$2 ORDER BY version DESC LIMIT $3",
                &[&promise_id, &before, &row_limit],
            )?;
            let mut versions = Vec::with_capacity(rows.len());
            for row in rows {
                let Some(version) = promise_version_visible(
                    &mut tx,
                    workspace_id,
                    promise_id,
                    row.get(0),
                    permitted_repositories,
                    current,
                )?
                else {
                    return Ok(None);
                };
                versions.push(version);
            }
            let next = if versions.len() > limit {
                versions.pop();
                versions.last().map(|version| version.reference.version)
            } else {
                None
            };
            Ok(Some(PromiseHistoryPageV1 { versions, next }))
        })
    }

    pub(super) fn promise_list(
        &self,
        workspace_id: &str,
        permitted_repositories: Option<&[String]>,
        after: Option<&str>,
        limit: usize,
        current: &PromiseCurrentAdmissionsV1,
    ) -> Result<PromisePageV1> {
        if !(1..=crate::hub::promise::MAX_PROMISE_PAGE).contains(&limit)
            || after.is_some_and(|value| !valid_promise_id(value))
        {
            return Err(HubError::Invalid("invalid promise page".into()));
        }
        if permitted_repositories.is_some_and(|repositories| repositories.is_empty()) {
            return Ok(PromisePageV1 {
                promises: vec![],
                next: None,
            });
        }
        let repositories = permitted_repositories.map(<[String]>::to_vec);
        let current_json = encode_promise(current)?;
        self.run(true, |client| {
            let mut tx = client
                .build_transaction()
                .isolation_level(postgres::IsolationLevel::RepeatableRead)
                .read_only(true)
                .start()?;
            if let Some(cursor) = after {
                let row = tx.query_opt(
                    "SELECT p.current_version,p.current_digest,v.payload,v.current_scope::text
                     FROM hub_promises p JOIN hub_promise_versions v
                       ON v.promise_id=p.id AND v.version=p.current_version
                     WHERE p.workspace_id=$1 AND p.id=$2
                       AND jsonb_typeof(v.current_scope)='array'
                       AND jsonb_array_length(v.current_scope) BETWEEN 1 AND 8
                       AND ($3::text[] IS NULL OR NOT EXISTS(
                         SELECT 1 FROM jsonb_array_elements(v.current_scope) AS s(value)
                         WHERE jsonb_typeof(s.value)<>'object'
                            OR jsonb_typeof(s.value->'repository_id') IS DISTINCT FROM 'string'
                            OR NOT (s.value->>'repository_id'=ANY($3))))
                       AND NOT EXISTS (SELECT 1 FROM jsonb_array_elements(v.current_scope) AS s(value)
                         WHERE jsonb_typeof(s.value)<>'object'
                            OR jsonb_typeof(s.value->'repository_id') IS DISTINCT FROM 'string'
                            OR s.value<>COALESCE(($4::text)::jsonb->(s.value->>'repository_id'),
                             jsonb_build_object('repository_id',s.value->>'repository_id','forge',NULL,
                                                'native_repository_ids','[]'::jsonb)))",
                    &[&workspace_id, &cursor, &repositories, &current_json],
                )?;
                let row = row.ok_or_else(|| HubError::Invalid("invalid promise cursor".into()))?;
                let encoded_scope: String = row.get(3);
                if !encoded_admissions_authorized(&encoded_scope, permitted_repositories, current) {
                    return Err(HubError::Invalid("invalid promise cursor".into()));
                }
                let payload: String = row.get(2);
                if !payload_admissions_authorized(
                    &payload,
                    workspace_id,
                    cursor,
                    row.get(0),
                    permitted_repositories,
                    current,
                ) {
                    return Err(HubError::Invalid("invalid promise cursor".into()));
                }
                let scope = decode_current_scope(&encoded_scope)
                    .ok_or_else(|| HubError::Unavailable("invalid promise cursor scope".into()))?;
                let decoded = decode_promise_current_row(
                    workspace_id,
                    cursor,
                    row.get(0),
                    &row.get::<_, String>(1),
                    &payload,
                )?;
                if !admissions_current(&decoded.repository_admissions, current)
                    || permitted_repositories.is_some_and(|grants| {
                        decoded.definition.repositories.iter().any(|repository| !grants.contains(&repository.repository_id))
                    })
                {
                    return Err(HubError::Invalid("invalid promise cursor".into()));
                }
                if scope != decoded.repository_admissions || !promise_index_exact(&mut tx, &decoded)? {
                    return Err(HubError::Unavailable("promise cursor index mismatch".into()));
                }
            }
            let mut scan_after = after.unwrap_or("").to_owned();
            let source = if repositories.is_some() {
                "WITH candidate AS MATERIALIZED (
                    SELECT DISTINCT r.promise_id,r.version
                    FROM hub_promise_version_repositories r
                    WHERE r.workspace_id=$1 AND r.repository_id=ANY($3::text[])
                      AND r.promise_id>$2
                 )
                 SELECT p.id,p.current_version,p.current_digest,v.payload,v.current_scope::text FROM candidate c
                 JOIN hub_promises p ON p.id=c.promise_id AND p.current_version=c.version
                 JOIN hub_promise_versions v ON v.promise_id=p.id AND v.version=p.current_version"
            } else {
                "SELECT p.id,p.current_version,p.current_digest,v.payload,v.current_scope::text FROM hub_promises p JOIN hub_promise_versions v
                 ON v.promise_id=p.id AND v.version=p.current_version"
            };
            let sql = format!("{source}
                 WHERE p.workspace_id=$1 AND p.id>$2
                   AND jsonb_typeof(v.current_scope)='array'
                   AND jsonb_array_length(v.current_scope) BETWEEN 1 AND 8
                   AND ($3::text[] IS NULL OR NOT EXISTS(
                     SELECT 1 FROM jsonb_array_elements(v.current_scope) AS s(value)
                     WHERE jsonb_typeof(s.value)<>'object'
                        OR jsonb_typeof(s.value->'repository_id') IS DISTINCT FROM 'string'
                        OR NOT (s.value->>'repository_id'=ANY($3))))
                   AND NOT EXISTS (SELECT 1 FROM jsonb_array_elements(v.current_scope) AS s(value)
                     WHERE jsonb_typeof(s.value)<>'object'
                        OR jsonb_typeof(s.value->'repository_id') IS DISTINCT FROM 'string'
                        OR s.value<>COALESCE(($4::text)::jsonb->(s.value->>'repository_id'),jsonb_build_object('repository_id',s.value->>'repository_id','forge',NULL,'native_repository_ids','[]'::jsonb)))
                 ORDER BY p.id LIMIT $5");
            let mut promises = Vec::new();
            while promises.len() <= limit {
                let row_limit = i64::try_from(limit + 1 - promises.len()).unwrap();
                let rows = tx.query(
                    &sql,
                    &[&workspace_id, &scan_after, &repositories, &current_json, &row_limit],
                )?;
                if rows.is_empty() {
                    break;
                }
                let exhausted = rows.len() < row_limit as usize;
                for row in rows {
                    let id: String = row.get(0);
                    scan_after = id.clone();
                    let current_version: i64 = row.get(1);
                    let current_digest: String = row.get(2);
                    let encoded_scope: String = row.get(4);
                    if !encoded_admissions_authorized(&encoded_scope, permitted_repositories, current) {
                        continue;
                    }
                    let payload: String = row.get(3);
                    if !payload_admissions_authorized(
                        &payload,
                        workspace_id,
                        &id,
                        current_version,
                        permitted_repositories,
                        current,
                    ) {
                        continue;
                    }
                    let scope = decode_current_scope(&encoded_scope)
                        .ok_or_else(|| HubError::Unavailable("invalid promise scope".into()))?;
                    let version = decode_version(&payload)?;
                    if !admissions_current(&version.repository_admissions, current)
                        || permitted_repositories.is_some_and(|grants| version.definition.repositories.iter().any(|repository| !grants.contains(&repository.repository_id)))
                    {
                        continue;
                    }
                    if version.reference.workspace_id != workspace_id
                        || version.reference.promise_id != id
                        || version.reference.version != u64::try_from(current_version).unwrap_or_default()
                        || version.reference.digest != current_digest
                    {
                        return Err(HubError::Unavailable("promise current pointer mismatch".into()));
                    }
                    if scope != version.repository_admissions || !promise_index_exact(&mut tx, &version)? {
                        return Err(HubError::Unavailable("promise version repository index mismatch".into()));
                    }
                    promises.push(PromiseViewV1 { current: version });
                }
                if exhausted {
                    break;
                }
            }
            let next = if promises.len() > limit {
                promises.pop();
                promises
                    .last()
                    .map(|view| view.current.reference.promise_id.clone())
            } else {
                None
            };
            Ok(PromisePageV1 { promises, next })
        })
    }
}
