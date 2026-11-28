use super::*;

impl Store for PgStore {
    fn owner_notice_invalidation_put(
        &self,
        repository: &str,
        repository_id: i64,
        notice: &NewOwnerNotice,
        now: i64,
    ) -> Result<OwnerNotice> {
        PgStore::owner_notice_invalidation_put(self, repository, repository_id, notice, now)
    }
    fn owner_notice_put(
        &self,
        token: &str,
        notice: &NewOwnerNotice,
        now: i64,
    ) -> Result<OwnerNotice> {
        PgStore::owner_notice_put(self, token, notice, now)
    }
    fn owner_notice_delivered(
        &self,
        token: &str,
        id: &str,
        proof: &OwnerNoticeDeliveryProof,
        now: i64,
    ) -> Result<OwnerNotice> {
        PgStore::owner_notice_delivered(self, token, id, proof, now)
    }
    fn owner_notice_delivery_claim(
        &self,
        reader: &WorkLifecycleReader<'_>,
        id: &str,
        channel: &str,
        now: i64,
    ) -> Result<Option<crate::hub::notices::OwnerNoticeDeliveryClaim>> {
        PgStore::owner_notice_delivery_claim(self, reader, id, channel, now)
    }
    fn owner_notice_delivery_report(
        &self,
        reader: &WorkLifecycleReader<'_>,
        id: &str,
        report: &crate::hub::notices::OwnerNoticeDeliveryReport,
        now: i64,
    ) -> Result<OwnerNotice> {
        PgStore::owner_notice_delivery_report(self, reader, id, report, now)
    }
    fn owner_notice_list(
        &self,
        reader: &WorkLifecycleReader<'_>,
        after: Option<&str>,
        limit: usize,
        now: i64,
    ) -> Result<OwnerNoticePage> {
        PgStore::owner_notice_list(self, reader, after, limit, now)
    }
    fn owner_notice_get(&self, token: &str, id: &str, now: i64) -> Result<OwnerNotice> {
        PgStore::owner_notice_get(self, token, id, now)
    }
    fn owner_notice_recipient_status(
        &self,
        reader: &WorkLifecycleReader<'_>,
        id: &str,
        status: OwnerNoticeRecipientStatus,
        now: i64,
    ) -> Result<OwnerNotice> {
        PgStore::owner_notice_recipient_status(self, reader, id, status, now)
    }
    fn notice_message_receipts(
        &self,
        owner: &User,
        repository: &str,
        repository_id: i64,
        messages: &[crate::hub::agent_messages::Message],
        now: i64,
    ) -> Result<Vec<crate::hub::agent_messages::MessageReceipt>> {
        PgStore::notice_message_receipts(self, owner, repository, repository_id, messages, now)
    }
    fn notice_owner_pending(
        &self,
        reader: &WorkLifecycleReader<'_>,
        now: i64,
    ) -> Result<Vec<NoticeReceipt>> {
        PgStore::notice_owner_pending(self, reader, now)
    }
    fn notice_owner_terminal(
        &self,
        reader: &WorkLifecycleReader<'_>,
        work_ids: &[String],
        now: i64,
    ) -> Result<Vec<String>> {
        PgStore::notice_owner_terminal(self, reader, work_ids, now)
    }
    fn notice_record(
        &self,
        token: &str,
        source: &crate::hub::notices::NoticeSource,
        recipient: &crate::hub::notices::NoticeRecipient,
        now: i64,
    ) -> Result<NoticeReceipt> {
        PgStore::notice_record(self, token, source, recipient, now)
    }
    fn notice_resolve(
        &self,
        token: &str,
        session: &str,
        source: &crate::hub::notices::NoticeSource,
        now: i64,
    ) -> Result<bool> {
        PgStore::notice_resolve(self, token, session, source, now)
    }
    #[allow(clippy::too_many_arguments)]
    fn notice_message_update(
        &self,
        token: &str,
        session: &str,
        setting_key: &str,
        expected: Option<&str>,
        replacement: &str,
        source: &crate::hub::notices::NoticeSource,
        incarnation: Option<&str>,
        now: i64,
    ) -> Result<Option<crate::hub::agent_messages::Mode>> {
        PgStore::notice_message_update(
            self,
            token,
            session,
            setting_key,
            expected,
            replacement,
            source,
            incarnation,
            now,
        )
    }
    fn lifecycle_register(
        &self,
        token: &str,
        request: &LifecycleRegister,
        now: i64,
    ) -> Result<LifecycleView> {
        PgStore::lifecycle_register_impl(self, token, request, now)
    }
    fn lifecycle_check(
        &self,
        token: &str,
        session: &str,
        incarnation: Option<&str>,
        now: i64,
    ) -> Result<Option<LifecycleView>> {
        PgStore::lifecycle_check_impl(self, token, session, incarnation, now)
    }
    fn lifecycle_get(&self, token: &str, session: &str, now: i64) -> Result<Option<LifecycleView>> {
        PgStore::lifecycle_get_impl(self, token, session, now)
    }
    fn lifecycle_domain_get(
        &self,
        token: &str,
        session: &str,
        now: i64,
    ) -> Result<Option<LifecycleView>> {
        Self::lifecycle_domain_get_impl(self, token, session, now)
    }
    fn clear_native_wait_with_transport(
        &self,
        token: &str,
        session: &str,
        incarnation: Option<&str>,
        setting_key: &str,
        now: i64,
    ) -> Result<()> {
        Self::clear_native_wait_with_transport_impl(
            self,
            token,
            session,
            incarnation,
            setting_key,
            now,
        )
    }
    fn lifecycle_fences(
        &self,
        token: &str,
        session: &str,
        now: i64,
    ) -> Result<Vec<crate::hub::session_lifecycle::WorkFence>> {
        PgStore::lifecycle_fences_impl(self, token, session, now)
    }
    fn lifecycle_end(
        &self,
        token: &str,
        request: &LifecycleEnd,
        now: i64,
    ) -> Result<LifecycleEndResult> {
        PgStore::lifecycle_end_impl(self, token, request, now)
    }
    fn notice_refresh(
        &self,
        token: &str,
        query: &DependencyRefresh,
        now: i64,
    ) -> Result<NoticeRefreshPage> {
        PgStore::notice_refresh(self, token, query, now)
    }
    fn notice_offer(
        &self,
        token: &str,
        query: &NoticeOfferRequest,
        now: i64,
    ) -> Result<Option<NoticeOffer>> {
        PgStore::notice_offer(self, token, query, now)
    }
    fn notice_transport(
        &self,
        token: &str,
        report: &NoticeTransportReport,
        now: i64,
    ) -> Result<NoticeReceipt> {
        PgStore::notice_transport(self, token, report, now)
    }
    fn dependency_notice_ack(
        &self,
        token: &str,
        ack: &DependencyNoticeAck,
        now: i64,
    ) -> Result<NoticeAcknowledgement> {
        PgStore::dependency_notice_ack(self, token, ack, now)
    }
    fn notice_pending(&self, token: &str, session: &str, now: i64) -> Result<Vec<NoticeReceipt>> {
        PgStore::notice_pending(self, token, session, now)
    }
    fn notice_owner_refresh(
        &self,
        reader: &WorkLifecycleReader<'_>,
        after: Option<&str>,
        limit: usize,
        now: i64,
    ) -> Result<NoticeRefreshPage> {
        PgStore::notice_owner_refresh(self, reader, after, limit, now)
    }
    fn configure_validation_summary(
        &self,
        config: &crate::hub::validation_evidence::ValidationSummaryConfig,
    ) -> Result<()> {
        validation_evidence::configure(self, config)
    }
    fn validation_summary_config(
        &self,
        repository: &str,
    ) -> Result<Option<crate::hub::validation_evidence::ValidationSummaryConfig>> {
        validation_evidence::config(self, repository)
    }
    fn receive_validation_evidence(
        &self,
        token: &str,
        proposal: i64,
        bundle: &crate::hub::validation_evidence::DurableValidationBundle,
        now: i64,
    ) -> Result<crate::hub::validation_evidence::ValidationEvidenceReceipt> {
        validation_evidence::receive(self, token, proposal, bundle, now)
    }
    fn validation_evidence_history(
        &self,
        token: &str,
        repository: &str,
        proposal: i64,
        after: i64,
        limit: usize,
        now: i64,
    ) -> Result<crate::hub::validation_evidence::ValidationEvidencePage> {
        validation_evidence::history(self, token, repository, proposal, after, limit, now)
    }
    fn validation_snapshot(
        &self,
        repository: &str,
        proposal: i64,
        limit: usize,
    ) -> Result<crate::hub::validation_evidence::ValidationSnapshot> {
        validation_evidence::snapshot(self, repository, proposal, limit)
    }
    fn validation_fence(
        &self,
        repository: &str,
        proposal: i64,
    ) -> Result<crate::hub::validation_evidence::ValidationFence> {
        validation_evidence::fence(self, repository, proposal)
    }
    fn validation_publication_proposals(
        &self,
        repository: &str,
        after: i64,
        through: Option<i64>,
        limit: usize,
    ) -> Result<crate::hub::validation_evidence::ValidationProposalPage> {
        validation_evidence::publication_proposals(self, repository, after, through, limit)
    }
    fn validation_publication(
        &self,
        repository: &str,
        proposal: i64,
    ) -> Result<Option<crate::hub::validation_evidence::ValidationPublication>> {
        validation_evidence::publication(self, repository, proposal)
    }
    fn compare_validation_publication(
        &self,
        repository: &str,
        proposal: i64,
        expected_revision: i64,
        next: &crate::hub::validation_evidence::ValidationPublication,
    ) -> Result<bool> {
        validation_evidence::compare_publication(
            self,
            repository,
            proposal,
            expected_revision,
            next,
        )
    }

    fn backend(&self) -> &'static str {
        "postgres"
    }

    fn ping(&self) -> Result<()> {
        self.run(true, |client| {
            Ok(client.simple_query("SELECT 1").map(drop)?)
        })
    }

    fn upsert_user(&self, identity: &ForgeIdentity, login: &str) -> Result<User> {
        PgStore::upsert_user(self, identity, login)
    }

    fn set_user_name(&self, user: &str, name: Option<&str>) -> Result<()> {
        PgStore::set_user_name(self, user, name)
    }

    fn set_user_disabled(&self, user: &str, disabled: bool) -> Result<()> {
        self.set_disabled(None, user, disabled)
    }

    fn set_user_disabled_by(&self, actor: &str, user: &str, disabled: bool) -> Result<()> {
        PgStore::set_user_disabled_by(self, actor, user, disabled)
    }

    fn insert_agent_token(&self, token: &NewAgentToken) -> Result<String> {
        PgStore::insert_agent_token(self, token)
    }

    fn revoke_agent_token(&self, token: &str) -> Result<bool> {
        self.revoke(None, token)
    }

    fn revoke_owned_agent_token(&self, owner: &str, token: &str) -> Result<bool> {
        PgStore::revoke_owned_agent_token(self, owner, token)
    }

    fn list_agent_tokens(&self, owner: &str) -> Result<Vec<AgentToken>> {
        PgStore::list_agent_tokens(self, owner)
    }

    fn list_users(&self) -> Result<Vec<User>> {
        PgStore::list_users(self)
    }

    fn user_by_id(&self, id: &str) -> Result<Option<User>> {
        PgStore::user_by_id(self, id)
    }

    fn user_created_at(&self, id: &str) -> Result<Option<i64>> {
        PgStore::user_created_at(self, id)
    }

    fn user_for_identity(&self, identity: &ForgeIdentity) -> Result<Option<User>> {
        PgStore::user_for_identity(self, identity)
    }

    fn record_sign_in(&self, user: &str, method: &str, admin: bool) -> Result<()> {
        PgStore::record_sign_in(self, user, method, admin)
    }

    fn authenticate(&self, digest: &TokenDigest, now: i64) -> Result<Option<Principal>> {
        PgStore::authenticate(self, digest, now)
    }

    fn insert_device(
        &self,
        owner: &str,
        name: &str,
        digest: &TokenDigest,
        replaces: Option<&str>,
        app: Option<&str>,
        now: i64,
    ) -> Result<String> {
        PgStore::insert_device(self, owner, name, digest, replaces, app, now)
    }

    fn enroll_local_ci_device(
        &self,
        repository: &str,
        owner: &str,
        by: &str,
        authorization: &DeviceAuthorization,
        request: &LocalCiRequest,
        now: i64,
    ) -> Result<LocalCiDeviceWrite> {
        PgStore::enroll_local_ci_device(self, repository, owner, by, authorization, request, now)
    }

    fn change_local_ci_device(
        &self,
        device_id: &str,
        expected_generation: u64,
        by: &str,
        next: &DeviceAuthorization,
        request: &LocalCiRequest,
        now: i64,
    ) -> Result<LocalCiDeviceWrite> {
        PgStore::change_local_ci_device(
            self,
            device_id,
            expected_generation,
            by,
            next,
            request,
            now,
        )
    }

    fn local_ci_device(&self, device_id: &str) -> Result<Option<LocalCiDevice>> {
        PgStore::local_ci_device(self, device_id)
    }

    fn local_ci_devices(
        &self,
        repository: &str,
        owner: Option<&str>,
    ) -> Result<Vec<LocalCiDevice>> {
        PgStore::local_ci_devices(self, repository, owner)
    }

    fn local_ci_request(&self, request_id: &str) -> Result<Option<(String, String)>> {
        PgStore::local_ci_request(self, request_id)
    }

    fn repository_row(&self, id: &str) -> Result<Option<ConnectedRepository>> {
        PgStore::repository_row(self, id)
    }

    fn local_ci_device_events(&self, device_id: &str) -> Result<Vec<HubEvent>> {
        PgStore::local_ci_device_events(self, device_id)
    }

    fn authenticate_device(
        &self,
        digest: &TokenDigest,
        now: i64,
    ) -> Result<Option<DevicePrincipal>> {
        PgStore::authenticate_device(self, digest, now)
    }

    fn devices(&self, owner: Option<&str>, now: i64) -> Result<Vec<Device>> {
        PgStore::devices(self, owner, now)
    }

    fn revoke_device(&self, device: &str, owner: Option<&str>, by: &str, now: i64) -> Result<bool> {
        PgStore::revoke_device(self, device, owner, by, now)
    }

    fn revoke_unregistered_apps(&self, registered: &[String], by: &str, now: i64) -> Result<usize> {
        PgStore::revoke_unregistered_apps(self, registered, by, now)
    }

    fn rename_device(&self, device: &str, owner: &str, name: &str) -> Result<bool> {
        PgStore::rename_device(self, device, owner, name)
    }

    fn insert_device_token(
        &self,
        token: &NewAgentToken,
        device: &str,
        auto: bool,
    ) -> Result<String> {
        PgStore::insert_device_token(self, token, device, auto)
    }

    fn record_refusal(&self, refusal: &Refusal) -> Result<()> {
        PgStore::record_refusal(self, refusal)
    }

    fn refusals(&self, now: i64) -> Result<Vec<Refusal>> {
        PgStore::refusals(self, now)
    }

    fn record_capacity_refusal(&self, refusal: &CapacityRefusal) -> Result<()> {
        PgStore::record_capacity_refusal(self, refusal)
    }

    fn capacity_refusals(&self, now: i64) -> Result<Vec<CapacityRefusal>> {
        PgStore::capacity_refusals(self, now)
    }
    fn repository_usage(&self, now: i64) -> Result<Vec<RepositoryUsage>> {
        PgStore::repository_usage(self, now)
    }

    fn insert_browser_session(
        &self,
        owner: &str,
        digest: &TokenDigest,
        expires_at: i64,
        now: i64,
    ) -> Result<()> {
        PgStore::insert_browser_session(self, owner, digest, expires_at, now)
    }

    fn browser_session(
        &self,
        digest: &TokenDigest,
        now: i64,
        slide_to: i64,
    ) -> Result<Option<(User, i64)>> {
        PgStore::browser_session(self, digest, now, slide_to)
    }

    fn delete_browser_session(&self, digest: &TokenDigest) -> Result<bool> {
        PgStore::delete_browser_session(self, digest)
    }

    fn announce_intent(&self, token: &str, intent: &NewIntent, now: i64) -> Result<Announced> {
        PgStore::announce_intent(self, token, intent, now)
    }

    fn renew_intent(
        &self,
        token: &str,
        intent: &str,
        ttl_seconds: i64,
        now: i64,
    ) -> Result<Option<Intent>> {
        PgStore::renew_intent(self, token, intent, ttl_seconds, now)
    }

    fn release_intent(&self, token: &str, intent: &str, now: i64) -> Result<bool> {
        PgStore::release_intent(self, token, intent, now)
    }

    fn touch_session_named_with_transport(
        &self,
        token: &str,
        call: &SessionCall,
        named: bool,
        incarnation: Option<&str>,
        now: i64,
    ) -> Result<Touched> {
        PgStore::touch_session_named_with_transport(self, token, call, named, incarnation, now)
    }

    fn session_activity_with_transport(
        &self,
        token: &str,
        call: &SessionCall,
        phase: CallPhase,
        incarnation: Option<&str>,
        now: i64,
    ) -> Result<Option<String>> {
        PgStore::session_activity_with_transport(self, token, call, phase, incarnation, now)
    }

    fn end_session(&self, token: &str, session: Option<&str>, now: i64) -> Result<bool> {
        PgStore::end_session(self, token, session, now)
    }

    fn end_session_pausing_with_transport(
        &self,
        token: &str,
        session: Option<&str>,
        via: &str,
        incarnation: Option<&str>,
        now: i64,
    ) -> Result<SessionEnd> {
        PgStore::end_session_pausing_with_transport(self, token, session, via, incarnation, now)
    }

    fn ask_handoff_with_transport(
        &self,
        token: &str,
        session: Option<&str>,
        path: &str,
        note: Option<&str>,
        (via, incarnation): (Via, Option<&str>),
        now: i64,
    ) -> Result<Asked> {
        PgStore::ask_handoff_with_transport(
            self,
            token,
            session,
            path,
            note,
            (via, incarnation),
            now,
        )
    }

    fn answer_handoff_with_transport(
        &self,
        token: &str,
        session: Option<&str>,
        path: &str,
        (accept, reason): (bool, Option<&str>),
        (via, incarnation): (Via, Option<&str>),
        now: i64,
    ) -> Result<Answered> {
        PgStore::answer_handoff_with_transport(
            self,
            token,
            session,
            path,
            (accept, reason),
            (via, incarnation),
            now,
        )
    }

    fn memory_write(
        &self,
        token: &str,
        scope: &str,
        note: &crate::hub::memory::NewNote,
        now: i64,
    ) -> Result<crate::hub::memory::Note> {
        memory::write(self, token, scope, note, now)
    }

    fn memory_list(
        &self,
        scope: &str,
        query: &crate::hub::memory::ListQuery,
    ) -> Result<crate::hub::memory::Page> {
        memory::list(self, scope, query)
    }

    fn memory_remove(
        &self,
        scope: &str,
        id: &str,
        by: crate::hub::memory::Actor<'_>,
        now: i64,
    ) -> Result<crate::hub::memory::Removed> {
        memory::remove(self, scope, id, by, now)
    }

    fn memory_promote(
        &self,
        scope: &str,
        id: &str,
        person: &User,
        promoted: bool,
        now: i64,
    ) -> Result<crate::hub::memory::Promoted> {
        memory::promote(self, scope, id, person, promoted, now)
    }

    fn pickup_create(
        &self,
        owner: &str,
        repository: &str,
        work_id: Option<&str>,
        title: Option<&str>,
        now: i64,
    ) -> Result<Pickup> {
        PgStore::pickup_create(self, owner, repository, work_id, title, now)
    }

    fn pickup_abandon(
        &self,
        owner: &str,
        repository: &str,
        id: &str,
        now: i64,
    ) -> Result<Option<Pickup>> {
        PgStore::pickup_abandon(self, owner, repository, id, now)
    }

    fn pickups_of_owner(
        &self,
        owner: &str,
        repository: &str,
        now: i64,
        limit: usize,
    ) -> Result<Vec<Pickup>> {
        PgStore::pickups_of_owner(self, owner, repository, now, limit)
    }

    fn handoffs_of_owner(
        &self,
        owner: &str,
        scope: &str,
        now: i64,
        limit: usize,
    ) -> Result<Vec<HandoffView>> {
        PgStore::handoffs_of_owner(self, owner, scope, now, limit)
    }

    fn live_intents(&self, scope: &str, now: i64, limit: usize) -> Result<Vec<Intent>> {
        PgStore::live_intents(self, scope, now, limit)
    }

    fn live_intents_scoped(&self, who: &Principal, now: i64, limit: usize) -> Result<Vec<Intent>> {
        PgStore::live_intents_scoped(self, who, now, limit)
    }

    fn notices_after(&self, token: &str, after: i64, limit: usize) -> Result<Vec<HubEvent>> {
        PgStore::notices_after(self, token, after, limit)
    }

    fn sessions_with(
        &self,
        who: &Principal,
        now: i64,
        limit: usize,
        also: &[String],
    ) -> Result<Vec<SessionView>> {
        PgStore::sessions_with(self, who, now, limit, also)
    }

    fn session_started_by(
        &self,
        owner: &str,
        session: &str,
        started_by: &str,
        now: i64,
    ) -> Result<()> {
        PgStore::session_started_by(self, owner, session, started_by, now)
    }

    fn session_starts(&self, owner: &str) -> Result<Vec<(String, String)>> {
        PgStore::session_starts(self, owner)
    }

    fn owner_lead_sessions(&self, owner: &str) -> Result<Vec<String>> {
        PgStore::owner_lead_sessions(self, owner)
    }

    fn repository_events(
        &self,
        who: &Principal,
        before: Option<i64>,
        limit: usize,
    ) -> Result<Vec<ActivityEvent>> {
        PgStore::repository_events(self, who, before, limit)
    }

    fn insert_connection(&self, new: &NewConnection, actor: &str) -> Result<ForgeConnection> {
        PgStore::insert_connection(self, new, actor)
    }

    fn connections(&self) -> Result<Vec<ForgeConnection>> {
        PgStore::connections(self)
    }

    fn connection(&self, id: &str) -> Result<Option<ForgeConnection>> {
        PgStore::connection(self, id)
    }

    fn pat_connection(&self, host: &str) -> Result<Option<ForgeConnection>> {
        PgStore::pat_connection(self, host)
    }

    fn refresh_connection_app_slug(
        &self,
        id: &str,
        app_id: i64,
        previous: Option<&str>,
        slug: &str,
    ) -> Result<bool> {
        PgStore::refresh_connection_app_slug(self, id, app_id, previous, slug)
    }

    fn set_connection_status(&self, id: &str, status: &str, detail: Option<&str>) -> Result<()> {
        PgStore::set_connection_status(self, id, status, detail)
    }

    fn set_connection_outbound(&self, id: &str, enabled: bool, actor: &str) -> Result<()> {
        PgStore::set_connection_outbound(self, id, enabled, actor)
    }

    fn get_setting(&self, key: &str) -> Result<Option<String>> {
        PgStore::get_setting(self, key)
    }

    fn set_setting(&self, key: &str, value: &str, actor: &str) -> Result<()> {
        PgStore::set_setting(self, key, value, actor)
    }

    fn get_or_create_setting(&self, key: &str, value: &str, actor: &str) -> Result<String> {
        PgStore::get_or_create_setting(self, key, value, actor)
    }

    fn native_question_coverage_mark(
        &self,
        owner: &str,
        scope: &str,
        native: &str,
        rejected_offset: u64,
    ) -> Result<()> {
        PgStore::native_question_coverage_mark(self, owner, scope, native, rejected_offset)
    }

    fn native_question_coverage_floor(
        &self,
        owner: &str,
        scope: &str,
        native: &str,
    ) -> Result<Option<u64>> {
        PgStore::native_question_coverage_floor(self, owner, scope, native)
    }

    fn native_question_coverage_unavailable(
        &self,
        owner: &str,
        scope: &str,
        native: Option<&str>,
    ) -> Result<bool> {
        PgStore::native_question_coverage_unavailable(self, owner, scope, native)
    }

    fn native_question_coverage_resolve(
        &self,
        owner: &str,
        scope: Option<&str>,
        native: &str,
        through_offset: Option<u64>,
    ) -> Result<bool> {
        PgStore::native_question_coverage_resolve(self, owner, scope, native, through_offset)
    }

    fn set_next_poll(&self, id: &str, at: i64) -> Result<()> {
        PgStore::set_next_poll(self, id, at)
    }

    fn upsert_repository(
        &self,
        connection: &str,
        host: &str,
        repository_id: i64,
        full_name: &str,
        node_id: Option<&str>,
        installation_id: Option<i64>,
    ) -> Result<ConnectedRepository> {
        PgStore::upsert_repository(
            self,
            connection,
            host,
            repository_id,
            full_name,
            node_id,
            installation_id,
        )
    }

    fn transfer_repository(
        &self,
        repo: &str,
        expect_from: &str,
        to: &str,
        installation_id: Option<i64>,
        actor: &str,
        apply: bool,
    ) -> Result<RepositoryTransfer> {
        PgStore::transfer_repository(self, repo, expect_from, to, installation_id, actor, apply)
    }

    fn repositories(&self, connection: &str) -> Result<Vec<ConnectedRepository>> {
        PgStore::repositories(self, connection)
    }

    fn repository_named(&self, host: &str, full_name: &str) -> Result<Option<ConnectedRepository>> {
        PgStore::repository_named(self, host, full_name)
    }

    fn repository_by_id(
        &self,
        host: &str,
        repository_id: i64,
    ) -> Result<Option<ConnectedRepository>> {
        PgStore::repository_by_id(self, host, repository_id)
    }

    fn repositories_on(&self, host: &str, limit: usize) -> Result<Vec<ConnectedRepository>> {
        PgStore::repositories_on(self, host, limit)
    }

    fn set_pulls_etag(&self, repo: &str, etag: Option<&str>) -> Result<()> {
        PgStore::set_pulls_etag(self, repo, etag)
    }

    fn record_delivery(&self, connection: &str, delivery: &str, now: i64) -> Result<bool> {
        PgStore::record_delivery(self, connection, delivery, now)
    }

    fn observation_floor(&self, repo: &str) -> Result<i64> {
        PgStore::observation_floor(self, repo)
    }

    fn observe(
        &self,
        repo: &str,
        kind: &str,
        key: &str,
        data: &str,
        observed_at: i64,
    ) -> Result<Observed> {
        PgStore::observe(self, repo, kind, key, data, observed_at)
    }

    fn forget(
        &self,
        repo: &str,
        kind: &str,
        key: &str,
        observed_at: i64,
        data: &str,
        event: &str,
    ) -> Result<bool> {
        PgStore::forget(self, repo, kind, key, observed_at, data, event)
    }

    fn observation(&self, repo: &str, kind: &str, key: &str) -> Result<Option<Observation>> {
        PgStore::observation(self, repo, kind, key)
    }

    fn observation_retained(
        &self,
        repo: &str,
        kind: &str,
        key: &str,
    ) -> Result<Option<(Observation, bool)>> {
        PgStore::observation_retained(self, repo, kind, key)
    }

    fn observations(&self, repo: &str, kind: &str) -> Result<Vec<Observation>> {
        PgStore::observations(self, repo, kind)
    }

    fn prune_tombstones(&self, before: i64) -> Result<usize> {
        PgStore::prune_tombstones(self, before)
    }

    fn outbound(&self, repo: &str, number: i64) -> Result<Option<Outbound>> {
        PgStore::outbound(self, repo, number)
    }

    fn set_outbound_comment(
        &self,
        repo: &str,
        number: i64,
        comment_id: i64,
        body_sha256: &str,
    ) -> Result<()> {
        PgStore::set_outbound_comment(self, repo, number, comment_id, body_sha256)
    }

    fn set_outbound_status(
        &self,
        repo: &str,
        number: i64,
        sha: &str,
        description: &str,
    ) -> Result<()> {
        PgStore::set_outbound_status(self, repo, number, sha, description)
    }

    fn forge_check(&self, repo: &str, number: i64, context: &str) -> Result<Option<ForgeCheck>> {
        PgStore::forge_check(self, repo, number, context)
    }

    fn forge_checks_showing_success(
        &self,
        repo: &str,
        scope: &str,
        enabled: &[String],
        limit: usize,
    ) -> Result<Vec<(i64, String, ForgeCheck)>> {
        PgStore::forge_checks_showing_success(self, repo, scope, enabled, limit)
    }

    fn reserve_forge_check(
        &self,
        repo: &str,
        number: i64,
        context: &str,
        expected: Option<i64>,
        new: &NewForgeCheck,
        now: i64,
    ) -> Result<ForgeCheckReserve> {
        PgStore::reserve_forge_check(self, repo, number, context, expected, new, now)
    }

    fn complete_forge_check(
        &self,
        repo: &str,
        number: i64,
        context: &str,
        generation: i64,
        phase: &str,
        now: i64,
    ) -> Result<bool> {
        PgStore::complete_forge_check(self, repo, number, context, generation, phase, now)
    }

    fn observe_merge_group(
        &self,
        repo: &str,
        group: &NewMergeGroup,
        ended: Option<&str>,
        now: i64,
    ) -> Result<MergeGroup> {
        PgStore::observe_merge_group(self, repo, group, ended, now)
    }

    fn merge_group(&self, repo: &str, head_sha: &str) -> Result<Option<MergeGroup>> {
        PgStore::merge_group(self, repo, head_sha)
    }

    fn active_merge_groups(&self, repo: &str, limit: usize) -> Result<Vec<MergeGroup>> {
        PgStore::active_merge_groups(self, repo, limit)
    }

    fn merge_groups_for_pull(
        &self,
        repo: &str,
        pr_number: i64,
        limit: usize,
    ) -> Result<Vec<MergeGroup>> {
        PgStore::merge_groups_for_pull(self, repo, pr_number, limit)
    }

    fn end_merge_group(&self, repo: &str, head_sha: &str, reason: &str, now: i64) -> Result<bool> {
        PgStore::end_merge_group(self, repo, head_sha, reason, now)
    }

    fn reserve_merge_group_check(
        &self,
        repo: &str,
        head_sha: &str,
        expected: i64,
        new: &NewForgeCheck,
        now: i64,
    ) -> Result<ForgeCheckReserve> {
        PgStore::reserve_merge_group_check(self, repo, head_sha, expected, new, now)
    }

    fn complete_merge_group_check(
        &self,
        repo: &str,
        head_sha: &str,
        generation: i64,
        phase: &str,
        now: i64,
    ) -> Result<bool> {
        PgStore::complete_merge_group_check(self, repo, head_sha, generation, phase, now)
    }

    fn note_merge_group_source(
        &self,
        repo: &str,
        head_sha: &str,
        ruleset_requirement: &str,
        status_source: &str,
    ) -> Result<()> {
        PgStore::note_merge_group_source(self, repo, head_sha, ruleset_requirement, status_source)
    }

    fn observe_external_run(&self, repo: &str, run: &ExternalRun) -> Result<ExternalObserved> {
        PgStore::observe_external_run(self, repo, run)
    }

    fn external_runs(
        &self,
        repo: &str,
        commit_sha: &str,
        kind: ExternalKind,
        limit: usize,
    ) -> Result<Vec<ExternalRun>> {
        PgStore::external_runs(self, repo, commit_sha, kind, limit)
    }

    fn mark_external_reconciled(
        &self,
        repo: &str,
        commit_sha: &str,
        at: i64,
        complete: bool,
    ) -> Result<()> {
        PgStore::mark_external_reconciled(self, repo, commit_sha, at, complete)
    }

    fn external_reconciled(&self, repo: &str, commit_sha: &str) -> Result<Option<(i64, bool)>> {
        PgStore::external_reconciled(self, repo, commit_sha)
    }

    fn merged_publications(
        &self,
        scope: &str,
        after: &str,
        oldest: i64,
        limit: usize,
    ) -> Result<Vec<Publication>> {
        PgStore::merged_publications(self, scope, after, oldest, limit)
    }

    fn append_notices(&self, kind: &'static str, notices: &[(String, String)]) -> Result<()> {
        PgStore::append_notices(self, kind, notices)
    }

    fn create_bound_publication(
        &self,
        token: &str,
        new: &NewPublication,
        binding: Option<&str>,
        now: i64,
    ) -> Result<Create> {
        PgStore::create_bound_publication(self, token, new, binding, now)
    }

    fn publication(&self, scope: &str, id: &str) -> Result<Option<Publication>> {
        PgStore::publication(self, scope, id)
    }

    fn publications(
        &self,
        scope: &str,
        before: Option<&str>,
        limit: usize,
    ) -> Result<Vec<Publication>> {
        PgStore::publications(self, scope, before, limit)
    }

    fn publication_search(
        &self,
        scope: &str,
        before: Option<&str>,
        search: &str,
        limit: usize,
    ) -> Result<PublicationSearch> {
        PgStore::publication_search(self, scope, before, search, limit)
    }

    fn pull_publications(&self, scope: &str, after: i64, limit: usize) -> Result<Vec<Publication>> {
        PgStore::pull_publications(self, scope, after, limit)
    }

    fn update_publication(&self, id: &str, update: &Update, now: i64) -> Result<Publication> {
        PgStore::update_publication(self, id, update, now)
    }

    fn repair_catchup_publication_merge(
        &self,
        repair: &CatchupPublicationRepair,
        now: i64,
    ) -> Result<CatchupPublicationRepairResult> {
        PgStore::repair_catchup_publication_merge(self, repair, now)
    }

    fn record_catchup_merge(
        &self,
        scope: &CatchupRepositoryScope,
        merge: &NewCatchupMerge,
        observed_at: i64,
    ) -> Result<CatchupMergeObservation> {
        PgStore::record_catchup_merge(self, scope, merge, observed_at)
    }

    fn catchup_merge_known(
        &self,
        scope: &CatchupRepositoryScope,
        pull_number: i64,
        merge_commit: Option<&str>,
    ) -> Result<bool> {
        PgStore::catchup_merge_known(self, scope, pull_number, merge_commit)
    }

    fn catchup_merges_for_pull(
        &self,
        scope: &CatchupRepositoryScope,
        pull_number: i64,
    ) -> Result<Vec<CatchupMergeObservation>> {
        PgStore::catchup_merges_for_pull(self, scope, pull_number)
    }

    fn catchup_branch_merges(
        &self,
        scope: &CatchupRepositoryScope,
        branches: &[String],
        per_branch: usize,
    ) -> Result<BranchMergeRows> {
        PgStore::catchup_branch_merges(self, scope, branches, per_branch)
    }

    fn recent_branch_merges(
        &self,
        scope: &CatchupRepositoryScope,
        since: i64,
        until: i64,
        limit: usize,
    ) -> Result<(Vec<RecentMergeRow>, bool)> {
        PgStore::recent_branch_merges(self, scope, since, until, limit)
    }

    fn record_catchup_source_status(
        &self,
        scope: &CatchupRepositoryScope,
        status: &CatchupSourceStatus,
    ) -> Result<()> {
        PgStore::record_catchup_source_status(self, scope, status)
    }

    fn work_start_named_with_transport(
        &self,
        token: &str,
        start: &WorkStart,
        named: bool,
        incarnation: Option<&str>,
        now: i64,
    ) -> Result<WorkStartResult> {
        PgStore::work_start_named_with_transport(self, token, start, named, incarnation, now)
    }

    fn work_preflight(
        &self,
        token: &str,
        start: &WorkStart,
        now: i64,
    ) -> Result<crate::hub::work_preflight::WorkPreflightResult> {
        PgStore::work_preflight(self, token, start, now)
    }

    fn work_start_auto_with_transport(
        &self,
        token: &str,
        start: &WorkStart,
        incarnation: Option<&str>,
        now: i64,
    ) -> Result<WorkStartResult> {
        PgStore::work_start_auto_with_transport(self, token, start, incarnation, now)
    }

    fn work_checkpoint_with_transport(
        &self,
        token: &str,
        checkpoint: &WorkCheckpoint,
        incarnation: Option<&str>,
        now: i64,
    ) -> Result<WorkCheckpointResult> {
        PgStore::work_checkpoint_with_transport(self, token, checkpoint, incarnation, now)
    }

    fn work_transition_with_guard(
        &self,
        actor: &WorkTransitionActor<'_>,
        request: &WorkTransitionRequest,
        guard: Option<(&str, Option<&str>, Option<&str>)>,
        now: i64,
    ) -> Result<WorkTransitionResult> {
        PgStore::work_transition_with_guard(self, actor, request, guard, now)
    }

    fn work_operational(
        &self,
        reader: &WorkLifecycleReader<'_>,
        select: &OperationalSelect<'_>,
        now: i64,
    ) -> Result<OperationalOverviewV1> {
        PgStore::work_operational(self, reader, select, now)
    }

    fn work_recovery_read(
        &self,
        reader: &WorkLifecycleReader<'_>,
        read: &RecoveryRead,
        now: i64,
    ) -> Result<RecoveryFacts> {
        PgStore::work_recovery_read(self, reader, read, now)
    }

    fn work_intent(
        &self,
        token: &str,
        id: &str,
        now: i64,
    ) -> Result<Option<crate::hub::work_intent::WorkIntentV1>> {
        work_intent::read(self, token, id, now)
    }

    fn work_get(&self, token: &str, id: &str, now: i64) -> Result<Option<WorkItem>> {
        PgStore::work_get(self, token, id, now)
    }

    fn work_get_scoped(
        &self,
        reader: &WorkLifecycleReader<'_>,
        id: &str,
        now: i64,
    ) -> Result<Option<WorkItem>> {
        PgStore::work_get_scoped(self, reader, id, now)
    }

    fn work_reconciliation_get(
        &self,
        token: &str,
        id: &str,
        now: i64,
    ) -> Result<Option<declarations::ReconciliationView>> {
        PgStore::work_reconciliation_get(self, token, id, now)
    }

    fn work_reconciliation_get_scoped(
        &self,
        reader: &WorkLifecycleReader<'_>,
        id: &str,
        now: i64,
    ) -> Result<Option<declarations::ReconciliationView>> {
        PgStore::work_reconciliation_get_scoped(self, reader, id, now)
    }

    fn work_reconciliation_apply(
        &self,
        token: &str,
        update: &declarations::ReconciliationApply,
        now: i64,
    ) -> Result<declarations::ReconciliationResult> {
        PgStore::work_reconciliation_apply(self, token, update, now)
    }

    fn work_declarations_get(
        &self,
        token: &str,
        id: &str,
        now: i64,
    ) -> Result<Option<WorkDeclarationsView>> {
        PgStore::work_declarations_get(self, token, id, now)
    }

    fn work_declarations_set_with_transport(
        &self,
        token: &str,
        update: &WorkDeclarationsUpdate,
        incarnation: Option<&str>,
        now: i64,
    ) -> Result<WorkDeclarationsResult> {
        PgStore::work_declarations_set_with_transport(self, token, update, incarnation, now)
    }

    fn work_issue_link_set(
        &self,
        token: &str,
        update: &crate::hub::work_issues::WorkIssueLinkUpdate,
        now: i64,
    ) -> Result<WorkCheckpointResult> {
        PgStore::work_issue_link_set(self, token, update, now)
    }

    fn work_pr_link_get(
        &self,
        token: &str,
        id: &str,
        query: &WorkPrLinkQuery,
        now: i64,
    ) -> Result<Option<WorkPrLinkView>> {
        PgStore::work_pr_link_get(self, token, id, query, now)
    }

    fn work_pr_target_scoped(
        &self,
        reader: &WorkLifecycleReader<'_>,
        id: &str,
        now: i64,
    ) -> Result<Option<work_links::WorkPrLinkTarget>> {
        PgStore::work_pr_target_scoped(self, reader, id, now)
    }

    fn work_declared_links_scoped(
        &self,
        reader: &WorkLifecycleReader<'_>,
        id: &str,
        now: i64,
    ) -> Result<Option<Vec<work_links::WorkPrLinkTarget>>> {
        PgStore::work_declared_links_scoped(self, reader, id, now)
    }

    fn work_pr_link_set(
        &self,
        token: &str,
        update: &WorkPrLinkUpdate,
        now: i64,
    ) -> Result<WorkPrLinkResult> {
        PgStore::work_pr_link_set(self, token, update, now)
    }

    fn work_search(
        &self,
        token: &str,
        search: Option<&str>,
        cursor: Option<&str>,
        limit: usize,
        now: i64,
    ) -> Result<WorkSearchPage> {
        PgStore::work_search(self, token, search, cursor, limit, now)
    }

    fn work_why(&self, token: &str, subject: &WhySubject, now: i64) -> Result<WhyAnswer> {
        PgStore::work_why(self, token, subject, now)
    }

    fn change_ingest(
        &self,
        token: &str,
        batch: &CaptureBatchV1,
        now: i64,
    ) -> Result<IngestReceiptV1> {
        PgStore::change_ingest(self, token, batch, now)
    }

    fn shared_body_lookup(
        &self,
        token: &str,
        work_id: &str,
        digest: &str,
        now: i64,
    ) -> Result<Option<SharedBodyAccess>> {
        PgStore::shared_body_lookup(self, token, work_id, digest, now)
    }

    fn shared_bodies_own(
        &self,
        token: &str,
        work_id: &str,
        digests: &[String],
        now: i64,
    ) -> Result<Option<Vec<SharedBodyRow>>> {
        PgStore::shared_bodies_own(self, token, work_id, digests, now)
    }

    fn shared_conversation_page(
        &self,
        token: &str,
        work_id: &str,
        cursor: Option<&str>,
        audience: ConversationAudience,
        now: i64,
    ) -> Result<Option<Vec<ConversationEntryV1>>> {
        PgStore::shared_conversation_page(self, token, work_id, cursor, audience, now)
    }

    fn shared_body_mark_available(
        &self,
        work_id: &str,
        digest: &str,
        author: &str,
        now: i64,
        retention_seconds: i64,
    ) -> Result<Option<SharedBodyState>> {
        PgStore::shared_body_mark_available(self, work_id, digest, author, now, retention_seconds)
    }

    fn shared_body_tombstone(
        &self,
        work_id: &str,
        digest: &str,
        author: Option<&str>,
        actor: &str,
        now: i64,
    ) -> Result<Vec<SharedBodyRow>> {
        PgStore::shared_body_tombstone(self, work_id, digest, author, actor, now)
    }

    fn shared_bodies_expire(
        &self,
        now: i64,
        limit: usize,
        retention_seconds: i64,
    ) -> Result<Vec<SharedBodyRow>> {
        PgStore::shared_bodies_expire(self, now, limit, retention_seconds)
    }

    fn shared_body_demote_available(
        &self,
        work_id: &str,
        digest: &str,
        author: Option<&str>,
    ) -> Result<usize> {
        PgStore::shared_body_demote_available(self, work_id, digest, author)
    }

    fn shared_bodies_pending_physical_delete(
        &self,
        now: i64,
        limit: usize,
    ) -> Result<Vec<SharedBodyRow>> {
        PgStore::shared_bodies_pending_physical_delete(self, now, limit)
    }

    fn shared_body_object_in_use(&self, work_id: &str, digest: &str) -> Result<bool> {
        PgStore::shared_body_object_in_use(self, work_id, digest)
    }

    fn shared_body_mark_physically_deleted(
        &self,
        work_id: &str,
        digest: &str,
        author: &str,
        now: i64,
    ) -> Result<()> {
        PgStore::shared_body_mark_physically_deleted(self, work_id, digest, author, now)
    }

    fn shared_body_delete_failed(
        &self,
        work_id: &str,
        digest: &str,
        author: &str,
        retry_at: i64,
    ) -> Result<()> {
        PgStore::shared_body_delete_failed(self, work_id, digest, author, retry_at)
    }

    fn change_action_start(
        &self,
        token: &str,
        start: &ActionStartV1,
        now: i64,
    ) -> Result<ActionMutationReceiptV1> {
        PgStore::change_action_start(self, token, start, now)
    }

    fn change_action_finish(
        &self,
        token: &str,
        finish: &ActionFinishV1,
        now: i64,
    ) -> Result<ActionMutationReceiptV1> {
        PgStore::change_action_finish(self, token, finish, now)
    }

    fn skill_adoption(&self, scope: &str) -> Result<Option<SkillAdoption>> {
        PgStore::skill_adoption(self, scope)
    }

    fn skill_adoption_put(&self, a: &SkillAdoption) -> Result<SkillAdoption> {
        PgStore::skill_adoption_put(self, a)
    }

    fn skill_adoption_clear(&self, scope: &str, source: Option<&str>) -> Result<()> {
        PgStore::skill_adoption_clear(self, scope, source)
    }

    fn skill_evidence_add(&self, r: &EvidenceRow) -> Result<()> {
        PgStore::skill_evidence_add(self, r)
    }

    fn skill_evidence(&self, scope: &str, run_id: &str) -> Result<Vec<EvidenceRow>> {
        PgStore::skill_evidence(self, scope, run_id)
    }

    fn skill_run_heads(
        &self,
        scope: &str,
        branch: Option<&str>,
        run_id: Option<&str>,
        limit: usize,
    ) -> Result<Vec<RunHead>> {
        PgStore::skill_run_heads(self, scope, branch, run_id, limit)
    }

    fn change_record(
        &self,
        token: &str,
        work_id: &str,
        now: i64,
    ) -> Result<Option<ChangeRecordSummaryV1>> {
        PgStore::change_record(self, token, work_id, now)
    }

    fn receipt_mode_get(&self, token: &str, session: &str, now: i64) -> Result<Option<String>> {
        PgStore::receipt_mode_get(self, token, session, now)
    }
    fn receipt_mode_set(&self, token: &str, session: &str, mode: &str, now: i64) -> Result<()> {
        PgStore::receipt_mode_set(self, token, session, mode, now)
    }

    fn receipt_work_remember(
        &self,
        token: &str,
        session: &str,
        work: &str,
        now: i64,
    ) -> Result<()> {
        PgStore::receipt_work_remember(self, token, session, work, now)
    }

    fn receipt_work_ids(&self, token: &str, session: &str, now: i64) -> Result<Vec<String>> {
        PgStore::receipt_work_ids(self, token, session, now)
    }

    fn receipt_announce(
        &self,
        token: &str,
        session: &str,
        work: &str,
        generation: i64,
        version: &str,
        now: i64,
    ) -> Result<bool> {
        PgStore::receipt_announce(self, token, session, work, generation, version, now)
    }

    fn value_scope(&self, token: &str, now: i64) -> Result<crate::hub::value_metrics::ValueScope> {
        PgStore::value_scope(self, token, now)
    }

    fn value_metrics(
        &self,
        token: &str,
        query: &crate::hub::value_metrics::ValueMetricsQuery,
        now: i64,
    ) -> Result<crate::hub::value_metrics::ValueMetrics> {
        PgStore::value_metrics(self, token, query, now)
    }

    fn repository_value_facts(
        &self,
        who: &Principal,
        query: &crate::hub::value_metrics::ValueMetricsQuery,
        now: i64,
    ) -> Result<crate::hub::value_metrics::ValueFacts> {
        PgStore::repository_value_facts(self, who, query, now)
    }

    fn value_observe(
        &self,
        token: &str,
        observation: &crate::hub::value_metrics::ValueObservation,
        now: i64,
    ) -> Result<()> {
        PgStore::value_observe(self, token, observation, now)
    }

    fn hook_overhead(
        &self,
        token: &str,
        repository: &str,
        sample: &crate::hub::hook_overhead::Sample,
        now: i64,
    ) -> Result<()> {
        PgStore::hook_overhead(self, token, repository, sample, now)
    }

    fn work_usage(&self, token: &str, usage: &UsageRecord, now: i64) -> Result<UsageReceipt> {
        PgStore::work_usage(self, token, usage, now)
    }

    fn work_usage_reports(
        &self,
        token: &str,
        id: &str,
        query: &UsageReportQuery,
        now: i64,
    ) -> Result<Option<UsageReportPage>> {
        PgStore::work_usage_reports(self, token, id, query, now)
    }

    fn work_insight(&self, token: &str, id: &str, now: i64) -> Result<Option<WorkInsight>> {
        PgStore::work_insight(self, token, id, now)
    }

    fn work_insights(&self, token: &str, query: &InsightQuery, now: i64) -> Result<InsightPage> {
        PgStore::work_insights(self, token, query, now)
    }

    fn work_id_for_holder(
        &self,
        token: &str,
        holder_token: &str,
        holder_session: &str,
        now: i64,
    ) -> Result<Option<String>> {
        work_intent::holder(self, token, holder_token, holder_session, now)
    }

    fn work_for_session(&self, token: &str, session: &str, now: i64) -> Result<Option<WorkItem>> {
        PgStore::work_for_session(self, token, session, now)
    }

    fn capture_work_for_session_at(
        &self,
        token: &str,
        session: &str,
        work_id: Option<&str>,
        now: i64,
    ) -> Result<Option<WorkItem>> {
        PgStore::capture_work_for_session_at(self, token, session, work_id, now)
    }

    fn observe_lease_clock(&self, now: i64) -> Result<()> {
        PgStore::observe_lease_clock(self, now)
    }

    fn session_name_for(&self, token: &str, session: Option<&str>, now: i64) -> Result<String> {
        PgStore::session_name_for(self, token, session, now)
    }

    fn default_session_bound(&self, token: &str) -> Result<bool> {
        PgStore::default_session_bound(self, token)
    }

    fn work_briefing(&self, token: &str, query: &BriefingQuery, now: i64) -> Result<Briefing> {
        PgStore::work_briefing(self, token, query, now)
    }

    fn work_ack(&self, token: &str, ack: &BriefingAck, now: i64) -> Result<()> {
        PgStore::work_ack(self, token, ack, now)
    }

    fn work_catchup_preview(
        &self,
        token: &str,
        query: &CatchupPreviewQuery,
        now: i64,
    ) -> Result<CatchupPreview> {
        PgStore::work_catchup_preview(self, token, query, now)
    }

    fn work_catchup(&self, token: &str, query: &CatchupQuery, now: i64) -> Result<CatchupPage> {
        PgStore::work_catchup(self, token, query, now)
    }

    fn work_catchup_ack(
        &self,
        token: &str,
        ack: &CatchupAck,
        now: i64,
    ) -> Result<CatchupAckResult> {
        PgStore::work_catchup_ack(self, token, ack, now)
    }

    fn work_repair_repository(
        &self,
        repair: &crate::hub::work::WorkRepositoryRename,
        now: i64,
    ) -> Result<crate::hub::work::WorkRepositoryRenameResult> {
        PgStore::work_repair_repository(self, repair, now)
    }

    fn work_compact(
        &self,
        scope: &WorkRepositoryScope,
        before: i64,
        apply: bool,
        now: i64,
    ) -> Result<WorkCompaction> {
        PgStore::work_compact(self, scope, before, apply, now)
    }

    fn work_compaction_scopes(&self) -> Result<Vec<WorkRepositoryScope>> {
        PgStore::work_compaction_scopes(self)
    }

    fn work_payload_used(&self, scope: &WorkRepositoryScope) -> Result<i64> {
        PgStore::work_payload_used(self, scope)
    }

    fn work_briefing_preview_for(
        &self,
        token: &str,
        subscriber: Option<&str>,
        limit: usize,
        now: i64,
    ) -> Result<Briefing> {
        PgStore::work_briefing_preview_for(self, token, subscriber, limit, now)
    }

    fn work_overview(
        &self,
        token: &str,
        query: &WorkOverviewQuery,
        now: i64,
    ) -> Result<WorkOverview> {
        PgStore::work_overview(self, token, query, now)
    }

    fn repository_work_overview(
        &self,
        owner: &User,
        repository: &str,
        repository_id: i64,
        query: &WorkOverviewQuery,
        now: i64,
    ) -> Result<WorkOverview> {
        PgStore::repository_work_overview(self, owner, repository, repository_id, query, now)
    }

    fn work_scope_check(
        &self,
        token: &str,
        session: &str,
        scope: &[String],
        now: i64,
    ) -> Result<WorkScopeCheck> {
        PgStore::work_scope_check(self, token, session, scope, now)
    }

    fn coordination_inbox(
        &self,
        token: &str,
        query: &CoordinationInboxQuery,
        now: i64,
    ) -> Result<CoordinationInbox> {
        PgStore::coordination_inbox(self, token, query, now)
    }

    fn coordination_list(
        &self,
        token: &str,
        query: &CoordinationListQuery,
        now: i64,
    ) -> Result<CoordinationInbox> {
        PgStore::coordination_list(self, token, query, now)
    }

    fn coordination_list_scoped(
        &self,
        reader: &WorkLifecycleReader<'_>,
        query: &CoordinationListQuery,
        now: i64,
    ) -> Result<CoordinationInbox> {
        PgStore::coordination_list_scoped(self, reader, query, now)
    }

    fn coordination_ack_with_transport(
        &self,
        token: &str,
        ack: &CoordinationAck,
        incarnation: Option<&str>,
        now: i64,
    ) -> Result<CoordinationRequest> {
        PgStore::coordination_ack_with_transport(self, token, ack, incarnation, now)
    }

    fn work_dependency_notice_delivery(
        &self,
        token: &str,
        session: &str,
        now: i64,
    ) -> Result<Option<crate::hub::work_dependencies::WorkDependencyNoticePage>> {
        self.dependency_notice_delivery(token, session, now)
    }
    fn work_dependency_notices(
        &self,
        token: &str,
        query: &crate::hub::work_dependencies::WorkDependencyNoticeQuery,
        now: i64,
    ) -> Result<crate::hub::work_dependencies::WorkDependencyNoticePage> {
        self.dependency_notices(token, query, now)
    }
    fn work_dependency_owner_notices(
        &self,
        reader: &WorkLifecycleReader<'_>,
        now: i64,
    ) -> Result<crate::hub::work_dependencies::WorkDependencyNoticePage> {
        self.dependency_owner_notices(reader, now)
    }
    fn work_overlap_start_with_transport(
        &self,
        token: &str,
        request: &crate::hub::work_overlap::WorkOverlapStart,
        incarnation: Option<&str>,
        now: i64,
    ) -> Result<WorkStartResult> {
        self.overlap_start(token, request, false, incarnation, now)
    }
    fn work_overlap_preflight(
        &self,
        token: &str,
        request: &crate::hub::work_overlap::WorkOverlapStart,
        now: i64,
    ) -> Result<crate::hub::work_preflight::WorkPreflightResult> {
        PgStore::work_overlap_preflight(self, token, request, now)
    }
    fn work_overlap_checkpoint_with_transport(
        &self,
        token: &str,
        request: &crate::hub::work_overlap::WorkOverlapCheckpoint,
        incarnation: Option<&str>,
        now: i64,
    ) -> Result<WorkCheckpointResult> {
        self.overlap_checkpoint(token, request, incarnation, now)
    }
    fn work_overlap_consent_with_transport(
        &self,
        token: &str,
        request: &crate::hub::work_overlap::WorkOverlapConsentRequest,
        incarnation: Option<&str>,
        now: i64,
    ) -> Result<crate::hub::work_overlap::WorkOverlapConsentView> {
        self.overlap_consent(token, request, incarnation, now)
    }
    fn work_overlap_consents(
        &self,
        token: &str,
        request_id: &str,
        session: &str,
        now: i64,
    ) -> Result<Vec<crate::hub::work_overlap::WorkOverlapConsentView>> {
        self.overlap_consents(token, request_id, session, now)
    }
    fn coordination_reply_with_transport(
        &self,
        token: &str,
        reply: &CoordinationReply,
        incarnation: Option<&str>,
        now: i64,
    ) -> Result<CoordinationRequest> {
        PgStore::coordination_reply_with_transport(self, token, reply, incarnation, now)
    }

    fn coordination_resolve_with_transport(
        &self,
        token: &str,
        resolve: &CoordinationResolve,
        incarnation: Option<&str>,
        now: i64,
    ) -> Result<CoordinationRequest> {
        PgStore::coordination_resolve_with_transport(self, token, resolve, incarnation, now)
    }

    fn coordination_withdraw_with_transport(
        &self,
        token: &str,
        withdraw: &CoordinationWithdraw,
        incarnation: Option<&str>,
        now: i64,
    ) -> Result<CoordinationRequest> {
        PgStore::coordination_withdraw_with_transport(self, token, withdraw, incarnation, now)
    }

    fn promise_create(
        &self,
        workspace_id: &str,
        actor_user: &str,
        request: &PromiseCreateV1,
        admissions: &[PromiseRepositoryAdmissionV1],
        now: i64,
    ) -> Result<PromiseReceiptV1> {
        PgStore::promise_create(self, workspace_id, actor_user, request, admissions, now)
    }

    fn promise_adopt(
        &self,
        workspace_id: &str,
        actor_user: &str,
        request: &PromiseAdoptV1,
        admissions: &[PromiseRepositoryAdmissionV1],
        now: i64,
    ) -> Result<PromiseReceiptV1> {
        PgStore::promise_adopt(self, workspace_id, actor_user, request, admissions, now)
    }

    fn promise_change(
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
        PgStore::promise_change(
            self,
            workspace_id,
            actor_user,
            promise_id,
            authority,
            request,
            admissions,
            current_map,
            now,
        )
    }

    fn promise_change_replay(
        &self,
        workspace_id: &str,
        actor_user: &str,
        promise_id: &str,
        request: &PromiseChangeV1,
        current: &PromiseCurrentAdmissionsV1,
        now: i64,
    ) -> Result<Option<PromiseReceiptV1>> {
        PgStore::promise_change_replay(
            self,
            workspace_id,
            actor_user,
            promise_id,
            request,
            current,
            now,
        )
    }

    fn promise_input(
        &self,
        workspace_id: &str,
        actor_user: &str,
        actor_token: Option<&str>,
        request: &PromiseInputV1,
        admission: &PromiseRepositoryAdmissionV1,
        now: i64,
    ) -> Result<PromiseInputReceiptV1> {
        PgStore::promise_input(
            self,
            workspace_id,
            actor_user,
            actor_token,
            request,
            admission,
            now,
        )
    }

    fn promise_get(
        &self,
        workspace_id: &str,
        promise_id: &str,
        permitted_repositories: Option<&[String]>,
        current: &PromiseCurrentAdmissionsV1,
    ) -> Result<Option<PromiseViewV1>> {
        PgStore::promise_get(
            self,
            workspace_id,
            promise_id,
            permitted_repositories,
            current,
        )
    }

    fn promise_input_get(
        &self,
        workspace_id: &str,
        input_id: &str,
        permitted_repositories: Option<&[String]>,
        current: &PromiseCurrentAdmissionsV1,
    ) -> Result<Option<PromiseInputViewV1>> {
        PgStore::promise_input_get(
            self,
            workspace_id,
            input_id,
            permitted_repositories,
            current,
        )
    }

    fn promise_inputs(
        &self,
        workspace_id: &str,
        scope: PromiseInputScope<'_>,
        permitted_repositories: Option<&[String]>,
        after: Option<&str>,
        limit: usize,
        current: &PromiseCurrentAdmissionsV1,
    ) -> Result<PromiseInputPageV1> {
        PgStore::promise_inputs(
            self,
            workspace_id,
            scope,
            permitted_repositories,
            after,
            limit,
            current,
        )
    }

    fn promise_history(
        &self,
        workspace_id: &str,
        promise_id: &str,
        permitted_repositories: Option<&[String]>,
        before_version: Option<u64>,
        limit: usize,
        current: &PromiseCurrentAdmissionsV1,
    ) -> Result<Option<PromiseHistoryPageV1>> {
        PgStore::promise_history(
            self,
            workspace_id,
            promise_id,
            permitted_repositories,
            before_version,
            limit,
            current,
        )
    }

    fn promise_list(
        &self,
        workspace_id: &str,
        permitted_repositories: Option<&[String]>,
        after: Option<&str>,
        limit: usize,
        current: &PromiseCurrentAdmissionsV1,
    ) -> Result<PromisePageV1> {
        PgStore::promise_list(
            self,
            workspace_id,
            permitted_repositories,
            after,
            limit,
            current,
        )
    }

    fn latest_event_seq(&self) -> Result<i64> {
        PgStore::latest_event_seq(self)
    }

    fn events_after(&self, seq: i64, limit: usize) -> Result<Vec<HubEvent>> {
        PgStore::events_after(self, seq, limit)
    }

    fn claim_merge_prompt(&self, work: &str, audience: &str, now: i64) -> Result<bool> {
        PgStore::claim_merge_prompt(self, work, audience, now)
    }

    fn unclaim_merge_prompt(&self, work: &str, audience: &str) -> Result<()> {
        PgStore::unclaim_merge_prompt(self, work, audience)
    }

    fn repository_unreserved_merged_work(
        &self,
        owner: &User,
        repository: &str,
        repository_id: i64,
        limit: usize,
        now: i64,
    ) -> Result<Vec<WorkItem>> {
        PgStore::repository_unreserved_merged_work(
            self,
            owner,
            repository,
            repository_id,
            limit,
            now,
        )
    }

    fn session_led_work(&self, token: &str, session: &str) -> Result<Vec<WorkItem>> {
        PgStore::session_led_work(self, token, session)
    }

    fn merge_prompt_claimed(&self, work: &str, audience: &str) -> Result<bool> {
        PgStore::merge_prompt_claimed(self, work, audience)
    }
}
