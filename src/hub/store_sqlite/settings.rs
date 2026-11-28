use super::*;

impl SqliteStore {
    pub(super) fn get_setting(&self, key: &str) -> Result<Option<String>> {
        Ok(self
            .conn()
            .query_row(
                &store_sql::sqlite(store_sql::GET_SETTING),
                params![key],
                |row| row.get(0),
            )
            .optional()?)
    }

    pub(super) fn set_setting(&self, key: &str, value: &str, actor: &str) -> Result<()> {
        self.conn().execute(
            &store_sql::sqlite(store_sql::SET_SETTING),
            params![key, value, unix_now(), actor],
        )?;
        Ok(())
    }

    pub(super) fn get_or_create_setting(
        &self,
        key: &str,
        value: &str,
        actor: &str,
    ) -> Result<String> {
        let conn = self.conn();
        conn.execute(
            &store_sql::sqlite(store_sql::CREATE_SETTING),
            params![key, value, unix_now(), actor],
        )?;
        Ok(conn.query_row(
            &store_sql::sqlite(store_sql::GET_SETTING),
            params![key],
            |row| row.get(0),
        )?)
    }
}
