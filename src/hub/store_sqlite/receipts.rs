use super::*;

impl SqliteStore {
    pub(super) fn receipt_mode_get(
        &self,
        token: &str,
        session: &str,
        now: i64,
    ) -> Result<Option<String>> {
        crate::hub::intent::text("receipt session", session, 255)?;
        let key = crate::hub::value_metrics::identity(&[session]);
        let mut conn = self.conn();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let who = work_who(&tx, token, now)?;
        tx.execute(
            "DELETE FROM hub_value_receipt_preferences WHERE updated_at<?1",
            [now.saturating_sub(30 * 86400)],
        )?;
        let _ = who;
        let result = tx
            .query_row(
                "SELECT mode FROM hub_value_receipt_preferences WHERE token=?1 AND session_key=?2",
                params![token, key],
                |r| r.get(0),
            )
            .optional()?;
        tx.commit()?;
        Ok(result)
    }

    pub(super) fn receipt_mode_set(
        &self,
        token: &str,
        session: &str,
        mode: &str,
        now: i64,
    ) -> Result<()> {
        if !matches!(mode, "automatic" | "requested_only" | "disabled") {
            return Err(HubError::Invalid("invalid receipt mode".into()));
        }
        crate::hub::intent::text("receipt session", session, 255)?;
        let key = crate::hub::value_metrics::identity(&[session]);
        let mut conn = self.conn();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let who = work_who(&tx, token, now)?;
        tx.execute(
            "DELETE FROM hub_value_receipt_preferences WHERE updated_at<?1",
            [now.saturating_sub(30 * 86400)],
        )?;
        if who.read_only {
            return Err(HubError::Unauthorized);
        }
        let (count,exists):(i64,bool)=tx.query_row("SELECT COUNT(*),COALESCE(MAX(session_key=?2),0) FROM hub_value_receipt_preferences WHERE token=?1",params![token,key],|r|Ok((r.get(0)?,r.get(1)?)))?;
        if count >= 32 && !exists {
            return Err(HubError::Unavailable(
                "receipt preference capacity reached".into(),
            ));
        }
        tx.execute("INSERT INTO hub_value_receipt_preferences(token,session_key,mode,updated_at) VALUES(?1,?2,?3,?4) ON CONFLICT(token,session_key) DO UPDATE SET mode=excluded.mode,updated_at=excluded.updated_at",params![token,key,mode,now])?;
        tx.commit()?;
        Ok(())
    }

    pub(super) fn receipt_work_remember(
        &self,
        token: &str,
        session: &str,
        work: &str,
        now: i64,
    ) -> Result<()> {
        crate::hub::intent::text("receipt session", session, 255)?;
        let key = crate::hub::value_metrics::identity(&[session]);
        let mut conn = self.conn();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let who = work_who(&tx, token, now)?;
        tx.execute(
            "DELETE FROM hub_value_receipt_announcements WHERE announced_at<?1",
            [now.saturating_sub(30 * 86400)],
        )?;
        tx.execute(
            "DELETE FROM hub_value_receipt_work WHERE updated_at<?1",
            [now.saturating_sub(30 * 86400)],
        )?;
        let item = scoped_work(&tx, &who, work, now)?
            .ok_or_else(|| HubError::Invalid("unknown receipt Work".into()))?;
        if !(item
            .participants
            .iter()
            .any(|p| p.token == token && p.session == session)
            || item.lead_token == token && item.lead_session == session)
        {
            return Err(HubError::Unauthorized);
        }
        tx.execute("INSERT INTO hub_value_receipt_work(token,session_key,work,updated_at) VALUES(?1,?2,?3,?4) ON CONFLICT(token,session_key,work) DO UPDATE SET updated_at=excluded.updated_at",params![token,key,work,now])?;
        tx.execute("DELETE FROM hub_value_receipt_work WHERE token=?1 AND session_key=?2 AND work IN (SELECT work FROM hub_value_receipt_work WHERE token=?1 AND session_key=?2 ORDER BY updated_at DESC,work DESC LIMIT 100000 OFFSET 32)",params![token,key])?;
        tx.execute("DELETE FROM hub_value_receipt_work WHERE token=?1 AND (session_key,work) IN (SELECT session_key,work FROM hub_value_receipt_work WHERE token=?1 ORDER BY updated_at DESC,work DESC LIMIT 100000 OFFSET 128)",params![token])?;
        let result = ();
        tx.commit()?;
        Ok(result)
    }

    pub(super) fn receipt_work_ids(
        &self,
        token: &str,
        session: &str,
        now: i64,
    ) -> Result<Vec<String>> {
        crate::hub::intent::text("receipt session", session, 255)?;
        let key = crate::hub::value_metrics::identity(&[session]);
        let mut conn = self.conn();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let who = work_who(&tx, token, now)?;
        tx.execute(
            "DELETE FROM hub_value_receipt_announcements WHERE announced_at<?1",
            [now.saturating_sub(30 * 86400)],
        )?;
        tx.execute(
            "DELETE FROM hub_value_receipt_work WHERE updated_at<?1",
            [now.saturating_sub(30 * 86400)],
        )?;
        let _ = who;
        let result = {
            let mut stmt=tx.prepare("SELECT work FROM hub_value_receipt_work WHERE token=?1 AND session_key=?2 ORDER BY updated_at DESC,work DESC LIMIT 32")?;
            stmt.query_map(params![token, key], |r| r.get::<_, String>(0))?
                .collect::<std::result::Result<Vec<_>, _>>()?
        };
        tx.commit()?;
        Ok(result)
    }

    pub(super) fn receipt_announce(
        &self,
        token: &str,
        session: &str,
        work: &str,
        generation: i64,
        version: &str,
        now: i64,
    ) -> Result<bool> {
        crate::hub::intent::text("receipt version", version, 128)?;
        crate::hub::intent::text("receipt session", session, 255)?;
        let key = crate::hub::value_metrics::identity(&[session]);
        let mut conn = self.conn();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let who = work_who(&tx, token, now)?;
        tx.execute(
            "DELETE FROM hub_value_receipt_announcements WHERE announced_at<?1",
            [now.saturating_sub(30 * 86400)],
        )?;
        tx.execute(
            "DELETE FROM hub_value_receipt_work WHERE updated_at<?1",
            [now.saturating_sub(30 * 86400)],
        )?;
        let item = scoped_work(&tx, &who, work, now)?
            .ok_or_else(|| HubError::Invalid("unknown receipt Work".into()))?;
        if !(item
            .participants
            .iter()
            .any(|p| p.token == token && p.session == session)
            || item.lead_token == token && item.lead_session == session)
        {
            return Err(HubError::Unauthorized);
        }
        if item.generation != generation {
            return Err(HubError::Invalid("receipt generation changed".into()));
        }
        tx.execute("INSERT INTO hub_value_receipt_work(token,session_key,work,updated_at) VALUES(?1,?2,?3,?4) ON CONFLICT(token,session_key,work) DO UPDATE SET updated_at=excluded.updated_at",params![token,key,work,now])?;
        let count:i64=tx.query_row("SELECT COUNT(*) FROM hub_value_receipt_announcements WHERE token=?1 AND session_key=?2 AND work=?3 AND generation=?4",params![token,key,work,generation],|r|r.get(0))?;
        if count >= 64 {
            let exists:bool=tx.query_row("SELECT EXISTS(SELECT 1 FROM hub_value_receipt_announcements WHERE token=?1 AND session_key=?2 AND work=?3 AND generation=?4 AND version=?5)",params![token,key,work,generation,version],|r|r.get(0))?;
            tx.commit()?;
            return if exists {
                Ok(false)
            } else {
                Err(HubError::Unavailable(
                    "receipt announcement capacity reached".into(),
                ))
            };
        }
        let result=tx.execute("INSERT INTO hub_value_receipt_announcements(token,session_key,work,generation,version,announced_at) VALUES(?1,?2,?3,?4,?5,?6) ON CONFLICT DO NOTHING",params![token,key,work,generation,version,now])?==1;
        tx.commit()?;
        Ok(result)
    }
}
