use super::*;

impl PgStore {
    pub(super) fn receipt_mode_get(
        &self,
        token: &str,
        session: &str,
        now: i64,
    ) -> Result<Option<String>> {
        crate::hub::intent::text("receipt session", session, 255)?;
        let key = crate::hub::value_metrics::identity(&[session]);
        self.run(true,|client|{let mut tx=client.transaction()?;let who=work_who(&mut tx,token,now)?;
            tx.execute("SELECT pg_advisory_xact_lock(hashtextextended($1,0))",&[&format!("receipt-preference:{token}")])?;
            tx.execute("DELETE FROM hub_value_receipt_preferences WHERE updated_at<$1",&[&now.saturating_sub(30*86400)])?;
            let _=who;
            let result=tx.query_opt("SELECT mode FROM hub_value_receipt_preferences WHERE token=$1 AND session_key=$2",&[&token,&key])?.map(|r|r.get(0));
            tx.commit()?;Ok(result)})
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
        self.run(true,|client|{let mut tx=client.transaction()?;let who=work_who(&mut tx,token,now)?;
            tx.execute("SELECT pg_advisory_xact_lock(hashtextextended($1,0))",&[&format!("receipt-preference:{token}")])?;
            tx.execute("DELETE FROM hub_value_receipt_preferences WHERE updated_at<$1",&[&now.saturating_sub(30*86400)])?;
            if who.read_only{return Err(HubError::Unauthorized);}
            let (count,exists):(i64,bool)={let row=tx.query_one("SELECT COUNT(*)::bigint,COALESCE(bool_or(session_key=$2),false) FROM hub_value_receipt_preferences WHERE token=$1",&[&token,&key])?;(row.get(0),row.get(1))};
            if count>=32 && !exists{return Err(HubError::Unavailable("receipt preference capacity reached".into()));}
            tx.execute("INSERT INTO hub_value_receipt_preferences(token,session_key,mode,updated_at) VALUES($1,$2,$3,$4) ON CONFLICT(token,session_key) DO UPDATE SET mode=excluded.mode,updated_at=excluded.updated_at",&[&token,&key,&mode,&now])?;
            tx.commit()?;Ok(())})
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
        self.run(true, |client|{ let mut tx=client.transaction()?; let who=work_who(&mut tx,token,now)?;
        tx.execute("SELECT pg_advisory_xact_lock(hashtextextended($1,0))",&[&format!("value-receipt:{token}")])?;
        tx.execute("DELETE FROM hub_value_receipt_announcements WHERE announced_at<$1",&[&now.saturating_sub(30*86400)])?;
        tx.execute("DELETE FROM hub_value_receipt_work WHERE updated_at<$1",&[&now.saturating_sub(30*86400)])?;
        let item=scoped_work(&mut tx,&who,work,now,false)?.ok_or_else(||HubError::Invalid("unknown receipt Work".into()))?;
        if !(item.participants.iter().any(|p|p.token==token && p.session==session) || item.lead_token==token && item.lead_session==session) {return Err(HubError::Unauthorized);}
        tx.execute("INSERT INTO hub_value_receipt_work(token,session_key,work,updated_at) VALUES($1,$2,$3,$4) ON CONFLICT(token,session_key,work) DO UPDATE SET updated_at=excluded.updated_at",&[&token,&key,&work,&now])?;
        tx.execute("DELETE FROM hub_value_receipt_work WHERE token=$1 AND session_key=$2 AND work IN (SELECT work FROM hub_value_receipt_work WHERE token=$1 AND session_key=$2 ORDER BY updated_at DESC,work DESC LIMIT 100000 OFFSET 32)",&[&token,&key])?;
        tx.execute("DELETE FROM hub_value_receipt_work WHERE token=$1 AND (session_key,work) IN (SELECT session_key,work FROM hub_value_receipt_work WHERE token=$1 ORDER BY updated_at DESC,work DESC LIMIT 100000 OFFSET 128)",&[&token])?;
        let result=();
        tx.commit()?; Ok(result)
        })
    }

    pub(super) fn receipt_work_ids(
        &self,
        token: &str,
        session: &str,
        now: i64,
    ) -> Result<Vec<String>> {
        crate::hub::intent::text("receipt session", session, 255)?;
        let key = crate::hub::value_metrics::identity(&[session]);
        self.run(true, |client|{ let mut tx=client.transaction()?; let who=work_who(&mut tx,token,now)?;
        tx.execute("SELECT pg_advisory_xact_lock(hashtextextended($1,0))",&[&format!("value-receipt:{token}")])?;
        tx.execute("DELETE FROM hub_value_receipt_announcements WHERE announced_at<$1",&[&now.saturating_sub(30*86400)])?;
        tx.execute("DELETE FROM hub_value_receipt_work WHERE updated_at<$1",&[&now.saturating_sub(30*86400)])?;
        let _=who;
        let result=tx.query("SELECT work FROM hub_value_receipt_work WHERE token=$1 AND session_key=$2 ORDER BY updated_at DESC,work DESC LIMIT 32",&[&token,&key])?.iter().map(|r|r.get::<_,String>(0)).collect();
        tx.commit()?; Ok(result)
        })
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
        self.run(true, |client|{ let mut tx=client.transaction()?; let who=work_who(&mut tx,token,now)?;
        tx.execute("SELECT pg_advisory_xact_lock(hashtextextended($1,0))",&[&format!("value-receipt:{token}")])?;
        tx.execute("DELETE FROM hub_value_receipt_announcements WHERE announced_at<$1",&[&now.saturating_sub(30*86400)])?;
        tx.execute("DELETE FROM hub_value_receipt_work WHERE updated_at<$1",&[&now.saturating_sub(30*86400)])?;
        let item=scoped_work(&mut tx,&who,work,now,false)?.ok_or_else(||HubError::Invalid("unknown receipt Work".into()))?;
        if !(item.participants.iter().any(|p|p.token==token && p.session==session) || item.lead_token==token && item.lead_session==session) {return Err(HubError::Unauthorized);}
        if item.generation!=generation{return Err(HubError::Invalid("receipt generation changed".into()));}
        tx.execute("INSERT INTO hub_value_receipt_work(token,session_key,work,updated_at) VALUES($1,$2,$3,$4) ON CONFLICT(token,session_key,work) DO UPDATE SET updated_at=excluded.updated_at",&[&token,&key,&work,&now])?;
        let count:i64=tx.query_one("SELECT COUNT(*)::bigint FROM hub_value_receipt_announcements WHERE token=$1 AND session_key=$2 AND work=$3 AND generation=$4",&[&token,&key,&work,&generation])?.get(0);
        if count>=64 { let exists:bool=tx.query_one("SELECT EXISTS(SELECT 1 FROM hub_value_receipt_announcements WHERE token=$1 AND session_key=$2 AND work=$3 AND generation=$4 AND version=$5)",&[&token,&key,&work,&generation,&version])?.get(0);tx.commit()?;return if exists{Ok(false)}else{Err(HubError::Unavailable("receipt announcement capacity reached".into()))}; }
        let result=tx.execute("INSERT INTO hub_value_receipt_announcements(token,session_key,work,generation,version,announced_at) VALUES($1,$2,$3,$4,$5,$6) ON CONFLICT DO NOTHING",&[&token,&key,&work,&generation,&version,&now])?==1;
        tx.commit()?; Ok(result)
        })
    }
}
