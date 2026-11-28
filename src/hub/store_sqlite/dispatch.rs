use super::*;

impl Store for SqliteStore {
    fn owner_notice_invalidation_put(
        &self,
        repository: &str,
        repository_id: i64,
        notice: &NewOwnerNotice,
        now: i64,
    ) -> Result<OwnerNotice> {
        SqliteStore::owner_notice_invalidation_put(self, repository, repository_id, notice, now)
    }
    fn owner_notice_put(
        &self,
        token: &str,
        notice: &NewOwnerNotice,
        now: i64,
    ) -> Result<OwnerNotice> {
        SqliteStore::owner_notice_put(self, token, notice, now)
    }
    fn owner_notice_delivered(
        &self,
        token: &str,
        id: &str,
        proof: &OwnerNoticeDeliveryProof,
        now: i64,
    ) -> Result<OwnerNotice> {
        SqliteStore::owner_notice_delivered(self, token, id, proof, now)
    }
    fn owner_notice_delivery_claim(
        &self,
        reader: &WorkLifecycleReader<'_>,
        id: &str,
        channel: &str,
        now: i64,
    ) -> Result<Option<crate::hub::notices::OwnerNoticeDeliveryClaim>> {
        SqliteStore::owner_notice_delivery_claim(self, reader, id, channel, now)
    }
    fn owner_notice_delivery_report(
        &self,
        reader: &WorkLifecycleReader<'_>,
        id: &str,
        report: &crate::hub::notices::OwnerNoticeDeliveryReport,
        now: i64,
    ) -> Result<OwnerNotice> {
        SqliteStore::owner_notice_delivery_report(self, reader, id, report, now)
    }
    fn owner_notice_list(
        &self,
        reader: &WorkLifecycleReader<'_>,
        after: Option<&str>,
        limit: usize,
        now: i64,
    ) -> Result<OwnerNoticePage> {
        SqliteStore::owner_notice_list(self, reader, after, limit, now)
    }
    fn owner_notice_get(&self, token: &str, id: &str, now: i64) -> Result<OwnerNotice> {
        SqliteStore::owner_notice_get(self, token, id, now)
    }
    fn owner_notice_recipient_status(
        &self,
        reader: &WorkLifecycleReader<'_>,
        id: &str,
        status: OwnerNoticeRecipientStatus,
        now: i64,
    ) -> Result<OwnerNotice> {
        SqliteStore::owner_notice_recipient_status(self, reader, id, status, now)
    }
    fn notice_message_receipts(
        &self,
        owner: &User,
        repository: &str,
        repository_id: i64,
        messages: &[crate::hub::agent_messages::Message],
        now: i64,
    ) -> Result<Vec<crate::hub::agent_messages::MessageReceipt>> {
        SqliteStore::notice_message_receipts(self, owner, repository, repository_id, messages, now)
    }
    fn notice_owner_pending(
        &self,
        reader: &WorkLifecycleReader<'_>,
        now: i64,
    ) -> Result<Vec<NoticeReceipt>> {
        SqliteStore::notice_owner_pending(self, reader, now)
    }
    fn notice_owner_terminal(
        &self,
        reader: &WorkLifecycleReader<'_>,
        work_ids: &[String],
        now: i64,
    ) -> Result<Vec<String>> {
        SqliteStore::notice_owner_terminal(self, reader, work_ids, now)
    }
    fn notice_record(
        &self,
        token: &str,
        source: &crate::hub::notices::NoticeSource,
        recipient: &crate::hub::notices::NoticeRecipient,
        now: i64,
    ) -> Result<NoticeReceipt> {
        SqliteStore::notice_record(self, token, source, recipient, now)
    }
    fn notice_resolve(
        &self,
        token: &str,
        session: &str,
        source: &crate::hub::notices::NoticeSource,
        now: i64,
    ) -> Result<bool> {
        SqliteStore::notice_resolve(self, token, session, source, now)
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
        SqliteStore::notice_message_update(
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
        SqliteStore::lifecycle_register_impl(self, token, request, now)
    }
    fn lifecycle_check(
        &self,
        token: &str,
        session: &str,
        incarnation: Option<&str>,
        now: i64,
    ) -> Result<Option<LifecycleView>> {
        SqliteStore::lifecycle_check_impl(self, token, session, incarnation, now)
    }
    fn lifecycle_get(&self, token: &str, session: &str, now: i64) -> Result<Option<LifecycleView>> {
        SqliteStore::lifecycle_get_impl(self, token, session, now)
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
        SqliteStore::lifecycle_fences_impl(self, token, session, now)
    }
    fn lifecycle_end(
        &self,
        token: &str,
        request: &LifecycleEnd,
        now: i64,
    ) -> Result<LifecycleEndResult> {
        SqliteStore::lifecycle_end_impl(self, token, request, now)
    }
    fn notice_refresh(
        &self,
        token: &str,
        query: &DependencyRefresh,
        now: i64,
    ) -> Result<NoticeRefreshPage> {
        SqliteStore::notice_refresh(self, token, query, now)
    }
    fn notice_offer(
        &self,
        token: &str,
        query: &NoticeOfferRequest,
        now: i64,
    ) -> Result<Option<NoticeOffer>> {
        SqliteStore::notice_offer(self, token, query, now)
    }
    fn notice_transport(
        &self,
        token: &str,
        report: &NoticeTransportReport,
        now: i64,
    ) -> Result<NoticeReceipt> {
        SqliteStore::notice_transport(self, token, report, now)
    }
    fn dependency_notice_ack(
        &self,
        token: &str,
        ack: &DependencyNoticeAck,
        now: i64,
    ) -> Result<NoticeAcknowledgement> {
        SqliteStore::dependency_notice_ack(self, token, ack, now)
    }
    fn notice_pending(&self, token: &str, session: &str, now: i64) -> Result<Vec<NoticeReceipt>> {
        SqliteStore::notice_pending(self, token, session, now)
    }
    fn notice_owner_refresh(
        &self,
        reader: &WorkLifecycleReader<'_>,
        after: Option<&str>,
        limit: usize,
        now: i64,
    ) -> Result<NoticeRefreshPage> {
        SqliteStore::notice_owner_refresh(self, reader, after, limit, now)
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
        "sqlite"
    }

    fn ping(&self) -> Result<()> {
        self.conn().query_row("SELECT 1", [], |_| Ok(()))?;
        Ok(())
    }

    fn upsert_user(&self, identity: &ForgeIdentity, login: &str) -> Result<User> {
        SqliteStore::upsert_user(self, identity, login)
    }

    fn set_user_name(&self, user: &str, name: Option<&str>) -> Result<()> {
        SqliteStore::set_user_name(self, user, name)
    }

    fn set_user_disabled(&self, user: &str, disabled: bool) -> Result<()> {
        self.set_disabled(None, user, disabled)
    }

    fn set_user_disabled_by(&self, actor: &str, user: &str, disabled: bool) -> Result<()> {
        SqliteStore::set_user_disabled_by(self, actor, user, disabled)
    }

    fn insert_agent_token(&self, token: &NewAgentToken) -> Result<String> {
        SqliteStore::insert_agent_token(self, token)
    }

    fn revoke_agent_token(&self, token: &str) -> Result<bool> {
        self.revoke(None, token)
    }

    fn revoke_owned_agent_token(&self, owner: &str, token: &str) -> Result<bool> {
        SqliteStore::revoke_owned_agent_token(self, owner, token)
    }

    fn list_agent_tokens(&self, owner: &str) -> Result<Vec<AgentToken>> {
        SqliteStore::list_agent_tokens(self, owner)
    }

    fn list_users(&self) -> Result<Vec<User>> {
        SqliteStore::list_users(self)
    }

    fn user_by_id(&self, id: &str) -> Result<Option<User>> {
        SqliteStore::user_by_id(self, id)
    }

    fn user_created_at(&self, id: &str) -> Result<Option<i64>> {
        SqliteStore::user_created_at(self, id)
    }

    fn user_for_identity(&self, identity: &ForgeIdentity) -> Result<Option<User>> {
        SqliteStore::user_for_identity(self, identity)
    }

    fn record_sign_in(&self, user: &str, method: &str, admin: bool) -> Result<()> {
        SqliteStore::record_sign_in(self, user, method, admin)
    }

    fn authenticate(&self, digest: &TokenDigest, now: i64) -> Result<Option<Principal>> {
        SqliteStore::authenticate(self, digest, now)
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
        SqliteStore::insert_device(self, owner, name, digest, replaces, app, now)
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
        SqliteStore::enroll_local_ci_device(
            self,
            repository,
            owner,
            by,
            authorization,
            request,
            now,
        )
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
        SqliteStore::change_local_ci_device(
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
        SqliteStore::local_ci_device(self, device_id)
    }

    fn local_ci_devices(
        &self,
        repository: &str,
        owner: Option<&str>,
    ) -> Result<Vec<LocalCiDevice>> {
        SqliteStore::local_ci_devices(self, repository, owner)
    }

    fn local_ci_request(&self, request_id: &str) -> Result<Option<(String, String)>> {
        SqliteStore::local_ci_request(self, request_id)
    }

    fn repository_row(&self, id: &str) -> Result<Option<ConnectedRepository>> {
        SqliteStore::repository_row(self, id)
    }

    fn local_ci_device_events(&self, device_id: &str) -> Result<Vec<HubEvent>> {
        SqliteStore::local_ci_device_events(self, device_id)
    }

    fn authenticate_device(
        &self,
        digest: &TokenDigest,
        now: i64,
    ) -> Result<Option<DevicePrincipal>> {
        SqliteStore::authenticate_device(self, digest, now)
    }

    fn devices(&self, owner: Option<&str>, now: i64) -> Result<Vec<Device>> {
        SqliteStore::devices(self, owner, now)
    }

    fn revoke_device(&self, device: &str, owner: Option<&str>, by: &str, now: i64) -> Result<bool> {
        SqliteStore::revoke_device(self, device, owner, by, now)
    }

    fn revoke_unregistered_apps(&self, registered: &[String], by: &str, now: i64) -> Result<usize> {
        SqliteStore::revoke_unregistered_apps(self, registered, by, now)
    }

    fn rename_device(&self, device: &str, owner: &str, name: &str) -> Result<bool> {
        SqliteStore::rename_device(self, device, owner, name)
    }

    fn insert_device_token(
        &self,
        token: &NewAgentToken,
        device: &str,
        auto: bool,
    ) -> Result<String> {
        SqliteStore::insert_device_token(self, token, device, auto)
    }

    fn record_refusal(&self, refusal: &Refusal) -> Result<()> {
        SqliteStore::record_refusal(self, refusal)
    }

    fn refusals(&self, now: i64) -> Result<Vec<Refusal>> {
        SqliteStore::refusals(self, now)
    }

    fn record_capacity_refusal(&self, refusal: &CapacityRefusal) -> Result<()> {
        SqliteStore::record_capacity_refusal(self, refusal)
    }

    fn capacity_refusals(&self, now: i64) -> Result<Vec<CapacityRefusal>> {
        SqliteStore::capacity_refusals(self, now)
    }
    fn repository_usage(&self, now: i64) -> Result<Vec<RepositoryUsage>> {
        SqliteStore::repository_usage(self, now)
    }

    fn insert_browser_session(
        &self,
        owner: &str,
        digest: &TokenDigest,
        expires_at: i64,
        now: i64,
    ) -> Result<()> {
        SqliteStore::insert_browser_session(self, owner, digest, expires_at, now)
    }

    fn browser_session(
        &self,
        digest: &TokenDigest,
        now: i64,
        slide_to: i64,
    ) -> Result<Option<(User, i64)>> {
        SqliteStore::browser_session(self, digest, now, slide_to)
    }

    fn delete_browser_session(&self, digest: &TokenDigest) -> Result<bool> {
        SqliteStore::delete_browser_session(self, digest)
    }

    fn announce_intent(&self, token: &str, intent: &NewIntent, now: i64) -> Result<Announced> {
        SqliteStore::announce_intent(self, token, intent, now)
    }

    fn renew_intent(
        &self,
        token: &str,
        intent: &str,
        ttl_seconds: i64,
        now: i64,
    ) -> Result<Option<Intent>> {
        SqliteStore::renew_intent(self, token, intent, ttl_seconds, now)
    }

    fn release_intent(&self, token: &str, intent: &str, now: i64) -> Result<bool> {
        SqliteStore::release_intent(self, token, intent, now)
    }

    fn touch_session_named_with_transport(
        &self,
        token: &str,
        call: &SessionCall,
        named: bool,
        incarnation: Option<&str>,
        now: i64,
    ) -> Result<Touched> {
        SqliteStore::touch_session_named_with_transport(self, token, call, named, incarnation, now)
    }

    fn session_activity_with_transport(
        &self,
        token: &str,
        call: &SessionCall,
        phase: CallPhase,
        incarnation: Option<&str>,
        now: i64,
    ) -> Result<Option<String>> {
        SqliteStore::session_activity_with_transport(self, token, call, phase, incarnation, now)
    }

    fn end_session(&self, token: &str, session: Option<&str>, now: i64) -> Result<bool> {
        SqliteStore::end_session(self, token, session, now)
    }

    fn end_session_pausing_with_transport(
        &self,
        token: &str,
        session: Option<&str>,
        via: &str,
        incarnation: Option<&str>,
        now: i64,
    ) -> Result<SessionEnd> {
        SqliteStore::end_session_pausing_with_transport(self, token, session, via, incarnation, now)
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
        SqliteStore::ask_handoff_with_transport(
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
        SqliteStore::answer_handoff_with_transport(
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
        SqliteStore::pickup_create(self, owner, repository, work_id, title, now)
    }

    fn pickup_abandon(
        &self,
        owner: &str,
        repository: &str,
        id: &str,
        now: i64,
    ) -> Result<Option<Pickup>> {
        SqliteStore::pickup_abandon(self, owner, repository, id, now)
    }

    fn pickups_of_owner(
        &self,
        owner: &str,
        repository: &str,
        now: i64,
        limit: usize,
    ) -> Result<Vec<Pickup>> {
        SqliteStore::pickups_of_owner(self, owner, repository, now, limit)
    }

    fn handoffs_of_owner(
        &self,
        owner: &str,
        scope: &str,
        now: i64,
        limit: usize,
    ) -> Result<Vec<HandoffView>> {
        SqliteStore::handoffs_of_owner(self, owner, scope, now, limit)
    }

    fn live_intents(&self, scope: &str, now: i64, limit: usize) -> Result<Vec<Intent>> {
        SqliteStore::live_intents(self, scope, now, limit)
    }

    fn live_intents_scoped(&self, who: &Principal, now: i64, limit: usize) -> Result<Vec<Intent>> {
        SqliteStore::live_intents_scoped(self, who, now, limit)
    }

    fn notices_after(&self, token: &str, after: i64, limit: usize) -> Result<Vec<HubEvent>> {
        SqliteStore::notices_after(self, token, after, limit)
    }

    fn sessions_with(
        &self,
        who: &Principal,
        now: i64,
        limit: usize,
        also: &[String],
    ) -> Result<Vec<SessionView>> {
        SqliteStore::sessions_with(self, who, now, limit, also)
    }

    fn session_started_by(
        &self,
        owner: &str,
        session: &str,
        started_by: &str,
        now: i64,
    ) -> Result<()> {
        SqliteStore::session_started_by(self, owner, session, started_by, now)
    }

    fn session_starts(&self, owner: &str) -> Result<Vec<(String, String)>> {
        SqliteStore::session_starts(self, owner)
    }

    fn owner_lead_sessions(&self, owner: &str) -> Result<Vec<String>> {
        SqliteStore::owner_lead_sessions(self, owner)
    }

    fn repository_events(
        &self,
        who: &Principal,
        before: Option<i64>,
        limit: usize,
    ) -> Result<Vec<ActivityEvent>> {
        SqliteStore::repository_events(self, who, before, limit)
    }

    fn insert_connection(&self, new: &NewConnection, actor: &str) -> Result<ForgeConnection> {
        SqliteStore::insert_connection(self, new, actor)
    }

    fn connections(&self) -> Result<Vec<ForgeConnection>> {
        SqliteStore::connections(self)
    }

    fn connection(&self, id: &str) -> Result<Option<ForgeConnection>> {
        SqliteStore::connection(self, id)
    }

    fn pat_connection(&self, host: &str) -> Result<Option<ForgeConnection>> {
        SqliteStore::pat_connection(self, host)
    }

    fn refresh_connection_app_slug(
        &self,
        id: &str,
        app_id: i64,
        previous: Option<&str>,
        slug: &str,
    ) -> Result<bool> {
        SqliteStore::refresh_connection_app_slug(self, id, app_id, previous, slug)
    }

    fn set_connection_status(&self, id: &str, status: &str, detail: Option<&str>) -> Result<()> {
        SqliteStore::set_connection_status(self, id, status, detail)
    }

    fn set_connection_outbound(&self, id: &str, enabled: bool, actor: &str) -> Result<()> {
        SqliteStore::set_connection_outbound(self, id, enabled, actor)
    }

    fn get_setting(&self, key: &str) -> Result<Option<String>> {
        SqliteStore::get_setting(self, key)
    }

    fn set_setting(&self, key: &str, value: &str, actor: &str) -> Result<()> {
        SqliteStore::set_setting(self, key, value, actor)
    }

    fn get_or_create_setting(&self, key: &str, value: &str, actor: &str) -> Result<String> {
        SqliteStore::get_or_create_setting(self, key, value, actor)
    }

    fn native_question_coverage_mark(
        &self,
        owner: &str,
        scope: &str,
        native: &str,
        rejected_offset: u64,
    ) -> Result<()> {
        SqliteStore::native_question_coverage_mark(self, owner, scope, native, rejected_offset)
    }

    fn native_question_coverage_floor(
        &self,
        owner: &str,
        scope: &str,
        native: &str,
    ) -> Result<Option<u64>> {
        SqliteStore::native_question_coverage_floor(self, owner, scope, native)
    }

    fn native_question_coverage_unavailable(
        &self,
        owner: &str,
        scope: &str,
        native: Option<&str>,
    ) -> Result<bool> {
        SqliteStore::native_question_coverage_unavailable(self, owner, scope, native)
    }

    fn native_question_coverage_resolve(
        &self,
        owner: &str,
        scope: Option<&str>,
        native: &str,
        through_offset: Option<u64>,
    ) -> Result<bool> {
        SqliteStore::native_question_coverage_resolve(self, owner, scope, native, through_offset)
    }

    fn set_next_poll(&self, id: &str, at: i64) -> Result<()> {
        SqliteStore::set_next_poll(self, id, at)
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
        SqliteStore::upsert_repository(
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
        SqliteStore::transfer_repository(self, repo, expect_from, to, installation_id, actor, apply)
    }

    fn repositories(&self, connection: &str) -> Result<Vec<ConnectedRepository>> {
        SqliteStore::repositories(self, connection)
    }

    fn repository_named(&self, host: &str, full_name: &str) -> Result<Option<ConnectedRepository>> {
        SqliteStore::repository_named(self, host, full_name)
    }

    fn repository_by_id(
        &self,
        host: &str,
        repository_id: i64,
    ) -> Result<Option<ConnectedRepository>> {
        SqliteStore::repository_by_id(self, host, repository_id)
    }

    fn repositories_on(&self, host: &str, limit: usize) -> Result<Vec<ConnectedRepository>> {
        SqliteStore::repositories_on(self, host, limit)
    }

    fn set_pulls_etag(&self, repo: &str, etag: Option<&str>) -> Result<()> {
        SqliteStore::set_pulls_etag(self, repo, etag)
    }

    fn record_delivery(&self, connection: &str, delivery: &str, now: i64) -> Result<bool> {
        SqliteStore::record_delivery(self, connection, delivery, now)
    }

    fn observation_floor(&self, repo: &str) -> Result<i64> {
        SqliteStore::observation_floor(self, repo)
    }

    fn observe(
        &self,
        repo: &str,
        kind: &str,
        key: &str,
        data: &str,
        observed_at: i64,
    ) -> Result<Observed> {
        SqliteStore::observe(self, repo, kind, key, data, observed_at)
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
        SqliteStore::forget(self, repo, kind, key, observed_at, data, event)
    }

    fn observation(&self, repo: &str, kind: &str, key: &str) -> Result<Option<Observation>> {
        SqliteStore::observation(self, repo, kind, key)
    }

    fn observation_retained(
        &self,
        repo: &str,
        kind: &str,
        key: &str,
    ) -> Result<Option<(Observation, bool)>> {
        SqliteStore::observation_retained(self, repo, kind, key)
    }

    fn observations(&self, repo: &str, kind: &str) -> Result<Vec<Observation>> {
        SqliteStore::observations(self, repo, kind)
    }

    fn prune_tombstones(&self, before: i64) -> Result<usize> {
        SqliteStore::prune_tombstones(self, before)
    }

    fn outbound(&self, repo: &str, number: i64) -> Result<Option<Outbound>> {
        SqliteStore::outbound(self, repo, number)
    }

    fn set_outbound_comment(
        &self,
        repo: &str,
        number: i64,
        comment_id: i64,
        body_sha256: &str,
    ) -> Result<()> {
        SqliteStore::set_outbound_comment(self, repo, number, comment_id, body_sha256)
    }

    fn set_outbound_status(
        &self,
        repo: &str,
        number: i64,
        sha: &str,
        description: &str,
    ) -> Result<()> {
        SqliteStore::set_outbound_status(self, repo, number, sha, description)
    }

    fn forge_check(&self, repo: &str, number: i64, context: &str) -> Result<Option<ForgeCheck>> {
        SqliteStore::forge_check(self, repo, number, context)
    }

    fn forge_checks_showing_success(
        &self,
        repo: &str,
        scope: &str,
        enabled: &[String],
        limit: usize,
    ) -> Result<Vec<(i64, String, ForgeCheck)>> {
        SqliteStore::forge_checks_showing_success(self, repo, scope, enabled, limit)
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
        SqliteStore::reserve_forge_check(self, repo, number, context, expected, new, now)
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
        SqliteStore::complete_forge_check(self, repo, number, context, generation, phase, now)
    }

    fn observe_merge_group(
        &self,
        repo: &str,
        group: &NewMergeGroup,
        ended: Option<&str>,
        now: i64,
    ) -> Result<MergeGroup> {
        SqliteStore::observe_merge_group(self, repo, group, ended, now)
    }

    fn merge_group(&self, repo: &str, head_sha: &str) -> Result<Option<MergeGroup>> {
        SqliteStore::merge_group(self, repo, head_sha)
    }

    fn active_merge_groups(&self, repo: &str, limit: usize) -> Result<Vec<MergeGroup>> {
        SqliteStore::active_merge_groups(self, repo, limit)
    }

    fn merge_groups_for_pull(
        &self,
        repo: &str,
        pr_number: i64,
        limit: usize,
    ) -> Result<Vec<MergeGroup>> {
        SqliteStore::merge_groups_for_pull(self, repo, pr_number, limit)
    }

    fn end_merge_group(&self, repo: &str, head_sha: &str, reason: &str, now: i64) -> Result<bool> {
        SqliteStore::end_merge_group(self, repo, head_sha, reason, now)
    }

    fn reserve_merge_group_check(
        &self,
        repo: &str,
        head_sha: &str,
        expected: i64,
        new: &NewForgeCheck,
        now: i64,
    ) -> Result<ForgeCheckReserve> {
        SqliteStore::reserve_merge_group_check(self, repo, head_sha, expected, new, now)
    }

    fn complete_merge_group_check(
        &self,
        repo: &str,
        head_sha: &str,
        generation: i64,
        phase: &str,
        now: i64,
    ) -> Result<bool> {
        SqliteStore::complete_merge_group_check(self, repo, head_sha, generation, phase, now)
    }

    fn note_merge_group_source(
        &self,
        repo: &str,
        head_sha: &str,
        ruleset_requirement: &str,
        status_source: &str,
    ) -> Result<()> {
        SqliteStore::note_merge_group_source(
            self,
            repo,
            head_sha,
            ruleset_requirement,
            status_source,
        )
    }

    fn observe_external_run(&self, repo: &str, run: &ExternalRun) -> Result<ExternalObserved> {
        SqliteStore::observe_external_run(self, repo, run)
    }

    fn external_runs(
        &self,
        repo: &str,
        commit_sha: &str,
        kind: ExternalKind,
        limit: usize,
    ) -> Result<Vec<ExternalRun>> {
        SqliteStore::external_runs(self, repo, commit_sha, kind, limit)
    }

    fn mark_external_reconciled(
        &self,
        repo: &str,
        commit_sha: &str,
        at: i64,
        complete: bool,
    ) -> Result<()> {
        SqliteStore::mark_external_reconciled(self, repo, commit_sha, at, complete)
    }

    fn external_reconciled(&self, repo: &str, commit_sha: &str) -> Result<Option<(i64, bool)>> {
        SqliteStore::external_reconciled(self, repo, commit_sha)
    }

    fn merged_publications(
        &self,
        scope: &str,
        after: &str,
        oldest: i64,
        limit: usize,
    ) -> Result<Vec<Publication>> {
        SqliteStore::merged_publications(self, scope, after, oldest, limit)
    }

    fn append_notices(&self, kind: &'static str, notices: &[(String, String)]) -> Result<()> {
        SqliteStore::append_notices(self, kind, notices)
    }

    fn create_bound_publication(
        &self,
        token: &str,
        new: &NewPublication,
        binding: Option<&str>,
        now: i64,
    ) -> Result<Create> {
        SqliteStore::create_bound_publication(self, token, new, binding, now)
    }

    fn publication(&self, scope: &str, id: &str) -> Result<Option<Publication>> {
        SqliteStore::publication(self, scope, id)
    }

    fn publications(
        &self,
        scope: &str,
        before: Option<&str>,
        limit: usize,
    ) -> Result<Vec<Publication>> {
        SqliteStore::publications(self, scope, before, limit)
    }

    fn publication_search(
        &self,
        scope: &str,
        before: Option<&str>,
        search: &str,
        limit: usize,
    ) -> Result<PublicationSearch> {
        SqliteStore::publication_search(self, scope, before, search, limit)
    }

    fn pull_publications(&self, scope: &str, after: i64, limit: usize) -> Result<Vec<Publication>> {
        SqliteStore::pull_publications(self, scope, after, limit)
    }

    fn update_publication(&self, id: &str, update: &Update, now: i64) -> Result<Publication> {
        SqliteStore::update_publication(self, id, update, now)
    }

    fn repair_catchup_publication_merge(
        &self,
        repair: &CatchupPublicationRepair,
        now: i64,
    ) -> Result<CatchupPublicationRepairResult> {
        SqliteStore::repair_catchup_publication_merge(self, repair, now)
    }

    fn record_catchup_merge(
        &self,
        scope: &CatchupRepositoryScope,
        merge: &NewCatchupMerge,
        observed_at: i64,
    ) -> Result<CatchupMergeObservation> {
        SqliteStore::record_catchup_merge(self, scope, merge, observed_at)
    }

    fn catchup_merge_known(
        &self,
        scope: &CatchupRepositoryScope,
        pull_number: i64,
        merge_commit: Option<&str>,
    ) -> Result<bool> {
        SqliteStore::catchup_merge_known(self, scope, pull_number, merge_commit)
    }

    fn catchup_merges_for_pull(
        &self,
        scope: &CatchupRepositoryScope,
        pull_number: i64,
    ) -> Result<Vec<CatchupMergeObservation>> {
        SqliteStore::catchup_merges_for_pull(self, scope, pull_number)
    }

    fn catchup_branch_merges(
        &self,
        scope: &CatchupRepositoryScope,
        branches: &[String],
        per_branch: usize,
    ) -> Result<BranchMergeRows> {
        SqliteStore::catchup_branch_merges(self, scope, branches, per_branch)
    }

    fn recent_branch_merges(
        &self,
        scope: &CatchupRepositoryScope,
        since: i64,
        until: i64,
        limit: usize,
    ) -> Result<(Vec<RecentMergeRow>, bool)> {
        SqliteStore::recent_branch_merges(self, scope, since, until, limit)
    }

    fn record_catchup_source_status(
        &self,
        scope: &CatchupRepositoryScope,
        status: &CatchupSourceStatus,
    ) -> Result<()> {
        SqliteStore::record_catchup_source_status(self, scope, status)
    }

    fn work_start_named_with_transport(
        &self,
        token: &str,
        start: &WorkStart,
        named: bool,
        incarnation: Option<&str>,
        now: i64,
    ) -> Result<WorkStartResult> {
        SqliteStore::work_start_named_with_transport(self, token, start, named, incarnation, now)
    }

    fn work_preflight(
        &self,
        token: &str,
        start: &WorkStart,
        now: i64,
    ) -> Result<crate::hub::work_preflight::WorkPreflightResult> {
        SqliteStore::work_preflight(self, token, start, now)
    }

    fn work_start_auto_with_transport(
        &self,
        token: &str,
        start: &WorkStart,
        incarnation: Option<&str>,
        now: i64,
    ) -> Result<WorkStartResult> {
        SqliteStore::work_start_auto_with_transport(self, token, start, incarnation, now)
    }

    fn work_checkpoint_with_transport(
        &self,
        token: &str,
        checkpoint: &WorkCheckpoint,
        incarnation: Option<&str>,
        now: i64,
    ) -> Result<WorkCheckpointResult> {
        SqliteStore::work_checkpoint_with_transport(self, token, checkpoint, incarnation, now)
    }

    fn work_transition_with_guard(
        &self,
        actor: &WorkTransitionActor<'_>,
        request: &WorkTransitionRequest,
        guard: Option<(&str, Option<&str>, Option<&str>)>,
        now: i64,
    ) -> Result<WorkTransitionResult> {
        SqliteStore::work_transition_with_guard(self, actor, request, guard, now)
    }

    fn work_operational(
        &self,
        reader: &WorkLifecycleReader<'_>,
        select: &OperationalSelect<'_>,
        now: i64,
    ) -> Result<OperationalOverviewV1> {
        SqliteStore::work_operational(self, reader, select, now)
    }

    fn work_recovery_read(
        &self,
        reader: &WorkLifecycleReader<'_>,
        read: &RecoveryRead,
        now: i64,
    ) -> Result<RecoveryFacts> {
        SqliteStore::work_recovery_read(self, reader, read, now)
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
        SqliteStore::work_get(self, token, id, now)
    }

    fn work_get_scoped(
        &self,
        reader: &WorkLifecycleReader<'_>,
        id: &str,
        now: i64,
    ) -> Result<Option<WorkItem>> {
        SqliteStore::work_get_scoped(self, reader, id, now)
    }

    fn work_reconciliation_get(
        &self,
        token: &str,
        id: &str,
        now: i64,
    ) -> Result<Option<declarations::ReconciliationView>> {
        SqliteStore::work_reconciliation_get(self, token, id, now)
    }

    fn work_reconciliation_get_scoped(
        &self,
        reader: &WorkLifecycleReader<'_>,
        id: &str,
        now: i64,
    ) -> Result<Option<declarations::ReconciliationView>> {
        SqliteStore::work_reconciliation_get_scoped(self, reader, id, now)
    }

    fn work_reconciliation_apply(
        &self,
        token: &str,
        update: &declarations::ReconciliationApply,
        now: i64,
    ) -> Result<declarations::ReconciliationResult> {
        SqliteStore::work_reconciliation_apply(self, token, update, now)
    }
    fn work_declarations_get(
        &self,
        token: &str,
        id: &str,
        now: i64,
    ) -> Result<Option<WorkDeclarationsView>> {
        SqliteStore::work_declarations_get(self, token, id, now)
    }

    fn work_declarations_set_with_transport(
        &self,
        token: &str,
        update: &WorkDeclarationsUpdate,
        incarnation: Option<&str>,
        now: i64,
    ) -> Result<WorkDeclarationsResult> {
        SqliteStore::work_declarations_set_with_transport(self, token, update, incarnation, now)
    }

    fn work_issue_link_set(
        &self,
        token: &str,
        update: &crate::hub::work_issues::WorkIssueLinkUpdate,
        now: i64,
    ) -> Result<WorkCheckpointResult> {
        SqliteStore::work_issue_link_set(self, token, update, now)
    }

    fn work_pr_link_get(
        &self,
        token: &str,
        id: &str,
        query: &WorkPrLinkQuery,
        now: i64,
    ) -> Result<Option<WorkPrLinkView>> {
        SqliteStore::work_pr_link_get(self, token, id, query, now)
    }

    fn work_pr_target_scoped(
        &self,
        reader: &WorkLifecycleReader<'_>,
        id: &str,
        now: i64,
    ) -> Result<Option<work_links::WorkPrLinkTarget>> {
        SqliteStore::work_pr_target_scoped(self, reader, id, now)
    }

    fn work_declared_links_scoped(
        &self,
        reader: &WorkLifecycleReader<'_>,
        id: &str,
        now: i64,
    ) -> Result<Option<Vec<work_links::WorkPrLinkTarget>>> {
        SqliteStore::work_declared_links_scoped(self, reader, id, now)
    }

    fn work_pr_link_set(
        &self,
        token: &str,
        update: &WorkPrLinkUpdate,
        now: i64,
    ) -> Result<WorkPrLinkResult> {
        SqliteStore::work_pr_link_set(self, token, update, now)
    }

    fn work_search(
        &self,
        token: &str,
        search: Option<&str>,
        cursor: Option<&str>,
        limit: usize,
        now: i64,
    ) -> Result<WorkSearchPage> {
        SqliteStore::work_search(self, token, search, cursor, limit, now)
    }

    fn work_why(&self, token: &str, subject: &WhySubject, now: i64) -> Result<WhyAnswer> {
        SqliteStore::work_why(self, token, subject, now)
    }

    fn change_ingest(
        &self,
        token: &str,
        batch: &CaptureBatchV1,
        now: i64,
    ) -> Result<IngestReceiptV1> {
        SqliteStore::change_ingest(self, token, batch, now)
    }

    fn shared_body_lookup(
        &self,
        token: &str,
        work_id: &str,
        digest: &str,
        now: i64,
    ) -> Result<Option<SharedBodyAccess>> {
        SqliteStore::shared_body_lookup(self, token, work_id, digest, now)
    }

    fn shared_bodies_own(
        &self,
        token: &str,
        work_id: &str,
        digests: &[String],
        now: i64,
    ) -> Result<Option<Vec<SharedBodyRow>>> {
        SqliteStore::shared_bodies_own(self, token, work_id, digests, now)
    }

    fn shared_conversation_page(
        &self,
        token: &str,
        work_id: &str,
        cursor: Option<&str>,
        audience: ConversationAudience,
        now: i64,
    ) -> Result<Option<Vec<ConversationEntryV1>>> {
        SqliteStore::shared_conversation_page(self, token, work_id, cursor, audience, now)
    }

    fn shared_body_mark_available(
        &self,
        work_id: &str,
        digest: &str,
        author: &str,
        now: i64,
        retention_seconds: i64,
    ) -> Result<Option<SharedBodyState>> {
        SqliteStore::shared_body_mark_available(
            self,
            work_id,
            digest,
            author,
            now,
            retention_seconds,
        )
    }

    fn shared_body_tombstone(
        &self,
        work_id: &str,
        digest: &str,
        author: Option<&str>,
        actor: &str,
        now: i64,
    ) -> Result<Vec<SharedBodyRow>> {
        SqliteStore::shared_body_tombstone(self, work_id, digest, author, actor, now)
    }

    fn shared_bodies_expire(
        &self,
        now: i64,
        limit: usize,
        retention_seconds: i64,
    ) -> Result<Vec<SharedBodyRow>> {
        SqliteStore::shared_bodies_expire(self, now, limit, retention_seconds)
    }

    fn shared_body_demote_available(
        &self,
        work_id: &str,
        digest: &str,
        author: Option<&str>,
    ) -> Result<usize> {
        SqliteStore::shared_body_demote_available(self, work_id, digest, author)
    }

    fn shared_bodies_pending_physical_delete(
        &self,
        now: i64,
        limit: usize,
    ) -> Result<Vec<SharedBodyRow>> {
        SqliteStore::shared_bodies_pending_physical_delete(self, now, limit)
    }

    fn shared_body_object_in_use(&self, work_id: &str, digest: &str) -> Result<bool> {
        SqliteStore::shared_body_object_in_use(self, work_id, digest)
    }

    fn shared_body_mark_physically_deleted(
        &self,
        work_id: &str,
        digest: &str,
        author: &str,
        now: i64,
    ) -> Result<()> {
        SqliteStore::shared_body_mark_physically_deleted(self, work_id, digest, author, now)
    }

    fn shared_body_delete_failed(
        &self,
        work_id: &str,
        digest: &str,
        author: &str,
        retry_at: i64,
    ) -> Result<()> {
        SqliteStore::shared_body_delete_failed(self, work_id, digest, author, retry_at)
    }

    fn change_action_start(
        &self,
        token: &str,
        start: &ActionStartV1,
        now: i64,
    ) -> Result<ActionMutationReceiptV1> {
        SqliteStore::change_action_start(self, token, start, now)
    }

    fn change_action_finish(
        &self,
        token: &str,
        finish: &ActionFinishV1,
        now: i64,
    ) -> Result<ActionMutationReceiptV1> {
        SqliteStore::change_action_finish(self, token, finish, now)
    }

    fn skill_adoption(&self, scope: &str) -> Result<Option<SkillAdoption>> {
        SqliteStore::skill_adoption(self, scope)
    }

    fn skill_adoption_put(&self, a: &SkillAdoption) -> Result<SkillAdoption> {
        SqliteStore::skill_adoption_put(self, a)
    }

    fn skill_adoption_clear(&self, scope: &str, source: Option<&str>) -> Result<()> {
        SqliteStore::skill_adoption_clear(self, scope, source)
    }

    fn skill_evidence_add(&self, r: &EvidenceRow) -> Result<()> {
        SqliteStore::skill_evidence_add(self, r)
    }

    fn skill_evidence(&self, scope: &str, run_id: &str) -> Result<Vec<EvidenceRow>> {
        SqliteStore::skill_evidence(self, scope, run_id)
    }

    fn skill_run_heads(
        &self,
        scope: &str,
        branch: Option<&str>,
        run_id: Option<&str>,
        limit: usize,
    ) -> Result<Vec<RunHead>> {
        SqliteStore::skill_run_heads(self, scope, branch, run_id, limit)
    }

    fn change_record(
        &self,
        token: &str,
        work_id: &str,
        now: i64,
    ) -> Result<Option<ChangeRecordSummaryV1>> {
        SqliteStore::change_record(self, token, work_id, now)
    }

    fn receipt_mode_get(&self, token: &str, session: &str, now: i64) -> Result<Option<String>> {
        SqliteStore::receipt_mode_get(self, token, session, now)
    }
    fn receipt_mode_set(&self, token: &str, session: &str, mode: &str, now: i64) -> Result<()> {
        SqliteStore::receipt_mode_set(self, token, session, mode, now)
    }

    fn receipt_work_remember(
        &self,
        token: &str,
        session: &str,
        work: &str,
        now: i64,
    ) -> Result<()> {
        SqliteStore::receipt_work_remember(self, token, session, work, now)
    }

    fn receipt_work_ids(&self, token: &str, session: &str, now: i64) -> Result<Vec<String>> {
        SqliteStore::receipt_work_ids(self, token, session, now)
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
        SqliteStore::receipt_announce(self, token, session, work, generation, version, now)
    }

    fn value_scope(&self, token: &str, now: i64) -> Result<crate::hub::value_metrics::ValueScope> {
        SqliteStore::value_scope(self, token, now)
    }

    fn value_metrics(
        &self,
        token: &str,
        query: &crate::hub::value_metrics::ValueMetricsQuery,
        now: i64,
    ) -> Result<crate::hub::value_metrics::ValueMetrics> {
        SqliteStore::value_metrics(self, token, query, now)
    }

    fn repository_value_facts(
        &self,
        who: &Principal,
        query: &crate::hub::value_metrics::ValueMetricsQuery,
        now: i64,
    ) -> Result<crate::hub::value_metrics::ValueFacts> {
        SqliteStore::repository_value_facts(self, who, query, now)
    }

    fn value_observe(
        &self,
        token: &str,
        observation: &crate::hub::value_metrics::ValueObservation,
        now: i64,
    ) -> Result<()> {
        SqliteStore::value_observe(self, token, observation, now)
    }

    fn hook_overhead(
        &self,
        token: &str,
        repository: &str,
        sample: &crate::hub::hook_overhead::Sample,
        now: i64,
    ) -> Result<()> {
        SqliteStore::hook_overhead(self, token, repository, sample, now)
    }

    fn work_usage(&self, token: &str, usage: &UsageRecord, now: i64) -> Result<UsageReceipt> {
        SqliteStore::work_usage(self, token, usage, now)
    }

    fn work_usage_reports(
        &self,
        token: &str,
        id: &str,
        query: &UsageReportQuery,
        now: i64,
    ) -> Result<Option<UsageReportPage>> {
        SqliteStore::work_usage_reports(self, token, id, query, now)
    }

    fn work_insight(&self, token: &str, id: &str, now: i64) -> Result<Option<WorkInsight>> {
        SqliteStore::work_insight(self, token, id, now)
    }

    fn work_insights(&self, token: &str, query: &InsightQuery, now: i64) -> Result<InsightPage> {
        SqliteStore::work_insights(self, token, query, now)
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
        SqliteStore::work_for_session(self, token, session, now)
    }

    fn capture_work_for_session_at(
        &self,
        token: &str,
        session: &str,
        work_id: Option<&str>,
        now: i64,
    ) -> Result<Option<WorkItem>> {
        SqliteStore::capture_work_for_session_at(self, token, session, work_id, now)
    }

    fn observe_lease_clock(&self, now: i64) -> Result<()> {
        SqliteStore::observe_lease_clock(self, now)
    }

    fn session_name_for(&self, token: &str, session: Option<&str>, now: i64) -> Result<String> {
        SqliteStore::session_name_for(self, token, session, now)
    }

    fn default_session_bound(&self, token: &str) -> Result<bool> {
        SqliteStore::default_session_bound(self, token)
    }

    fn work_briefing(&self, token: &str, query: &BriefingQuery, now: i64) -> Result<Briefing> {
        SqliteStore::work_briefing(self, token, query, now)
    }

    fn work_ack(&self, token: &str, ack: &BriefingAck, now: i64) -> Result<()> {
        SqliteStore::work_ack(self, token, ack, now)
    }

    fn work_catchup_preview(
        &self,
        token: &str,
        query: &CatchupPreviewQuery,
        now: i64,
    ) -> Result<CatchupPreview> {
        SqliteStore::work_catchup_preview(self, token, query, now)
    }

    fn work_catchup(&self, token: &str, query: &CatchupQuery, now: i64) -> Result<CatchupPage> {
        SqliteStore::work_catchup(self, token, query, now)
    }

    fn work_catchup_ack(
        &self,
        token: &str,
        ack: &CatchupAck,
        now: i64,
    ) -> Result<CatchupAckResult> {
        SqliteStore::work_catchup_ack(self, token, ack, now)
    }

    fn work_repair_repository(
        &self,
        repair: &crate::hub::work::WorkRepositoryRename,
        now: i64,
    ) -> Result<crate::hub::work::WorkRepositoryRenameResult> {
        SqliteStore::work_repair_repository(self, repair, now)
    }

    fn work_compact(
        &self,
        scope: &WorkRepositoryScope,
        before: i64,
        apply: bool,
        now: i64,
    ) -> Result<WorkCompaction> {
        SqliteStore::work_compact(self, scope, before, apply, now)
    }

    fn work_compaction_scopes(&self) -> Result<Vec<WorkRepositoryScope>> {
        SqliteStore::work_compaction_scopes(self)
    }

    fn work_payload_used(&self, scope: &WorkRepositoryScope) -> Result<i64> {
        SqliteStore::work_payload_used(self, scope)
    }

    fn work_briefing_preview_for(
        &self,
        token: &str,
        subscriber: Option<&str>,
        limit: usize,
        now: i64,
    ) -> Result<Briefing> {
        SqliteStore::work_briefing_preview_for(self, token, subscriber, limit, now)
    }

    fn work_overview(
        &self,
        token: &str,
        query: &WorkOverviewQuery,
        now: i64,
    ) -> Result<WorkOverview> {
        SqliteStore::work_overview(self, token, query, now)
    }

    fn repository_work_overview(
        &self,
        owner: &User,
        repository: &str,
        repository_id: i64,
        query: &WorkOverviewQuery,
        now: i64,
    ) -> Result<WorkOverview> {
        SqliteStore::repository_work_overview(self, owner, repository, repository_id, query, now)
    }

    fn work_scope_check(
        &self,
        token: &str,
        session: &str,
        scope: &[String],
        now: i64,
    ) -> Result<WorkScopeCheck> {
        SqliteStore::work_scope_check(self, token, session, scope, now)
    }

    fn coordination_inbox(
        &self,
        token: &str,
        query: &CoordinationInboxQuery,
        now: i64,
    ) -> Result<CoordinationInbox> {
        SqliteStore::coordination_inbox(self, token, query, now)
    }

    fn coordination_list(
        &self,
        token: &str,
        query: &CoordinationListQuery,
        now: i64,
    ) -> Result<CoordinationInbox> {
        SqliteStore::coordination_list(self, token, query, now)
    }

    fn coordination_list_scoped(
        &self,
        reader: &WorkLifecycleReader<'_>,
        query: &CoordinationListQuery,
        now: i64,
    ) -> Result<CoordinationInbox> {
        SqliteStore::coordination_list_scoped(self, reader, query, now)
    }

    fn coordination_ack_with_transport(
        &self,
        token: &str,
        ack: &CoordinationAck,
        incarnation: Option<&str>,
        now: i64,
    ) -> Result<CoordinationRequest> {
        SqliteStore::coordination_ack_with_transport(self, token, ack, incarnation, now)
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
        SqliteStore::work_overlap_preflight(self, token, request, now)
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
        SqliteStore::coordination_reply_with_transport(self, token, reply, incarnation, now)
    }

    fn coordination_resolve_with_transport(
        &self,
        token: &str,
        resolve: &CoordinationResolve,
        incarnation: Option<&str>,
        now: i64,
    ) -> Result<CoordinationRequest> {
        SqliteStore::coordination_resolve_with_transport(self, token, resolve, incarnation, now)
    }

    fn coordination_withdraw_with_transport(
        &self,
        token: &str,
        withdraw: &CoordinationWithdraw,
        incarnation: Option<&str>,
        now: i64,
    ) -> Result<CoordinationRequest> {
        SqliteStore::coordination_withdraw_with_transport(self, token, withdraw, incarnation, now)
    }

    fn promise_create(
        &self,
        workspace_id: &str,
        actor_user: &str,
        request: &PromiseCreateV1,
        admissions: &[PromiseRepositoryAdmissionV1],
        now: i64,
    ) -> Result<PromiseReceiptV1> {
        SqliteStore::promise_create(self, workspace_id, actor_user, request, admissions, now)
    }

    fn promise_adopt(
        &self,
        workspace_id: &str,
        actor_user: &str,
        request: &PromiseAdoptV1,
        admissions: &[PromiseRepositoryAdmissionV1],
        now: i64,
    ) -> Result<PromiseReceiptV1> {
        SqliteStore::promise_adopt(self, workspace_id, actor_user, request, admissions, now)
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
        SqliteStore::promise_change(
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
        SqliteStore::promise_change_replay(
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
        SqliteStore::promise_input(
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
        SqliteStore::promise_get(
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
        SqliteStore::promise_input_get(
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
        SqliteStore::promise_inputs(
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
        SqliteStore::promise_history(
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
        SqliteStore::promise_list(
            self,
            workspace_id,
            permitted_repositories,
            after,
            limit,
            current,
        )
    }

    fn latest_event_seq(&self) -> Result<i64> {
        SqliteStore::latest_event_seq(self)
    }

    fn events_after(&self, seq: i64, limit: usize) -> Result<Vec<HubEvent>> {
        SqliteStore::events_after(self, seq, limit)
    }

    fn claim_merge_prompt(&self, work: &str, audience: &str, now: i64) -> Result<bool> {
        SqliteStore::claim_merge_prompt(self, work, audience, now)
    }

    fn unclaim_merge_prompt(&self, work: &str, audience: &str) -> Result<()> {
        SqliteStore::unclaim_merge_prompt(self, work, audience)
    }

    fn repository_unreserved_merged_work(
        &self,
        owner: &User,
        repository: &str,
        repository_id: i64,
        limit: usize,
        now: i64,
    ) -> Result<Vec<WorkItem>> {
        SqliteStore::repository_unreserved_merged_work(
            self,
            owner,
            repository,
            repository_id,
            limit,
            now,
        )
    }

    fn session_led_work(&self, token: &str, session: &str) -> Result<Vec<WorkItem>> {
        SqliteStore::session_led_work(self, token, session)
    }

    fn merge_prompt_claimed(&self, work: &str, audience: &str) -> Result<bool> {
        SqliteStore::merge_prompt_claimed(self, work, audience)
    }
}
