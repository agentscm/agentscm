use super::*;

impl PgStore {
    pub(super) fn get_setting(&self, key: &str) -> Result<Option<String>> {
        self.run(true, |client| {
            Ok(client
                .query_opt(store_sql::GET_SETTING, &[&key])?
                .map(|row| row.get(0)))
        })
    }

    pub(super) fn set_setting(&self, key: &str, value: &str, actor: &str) -> Result<()> {
        let now = unix_now();
        self.run(false, |client| {
            client.execute(store_sql::SET_SETTING, &[&key, &value, &now, &actor])?;
            Ok(())
        })
    }

    pub(super) fn get_or_create_setting(
        &self,
        key: &str,
        value: &str,
        actor: &str,
    ) -> Result<String> {
        let now = unix_now();
        self.run(false, |client| {
            client.execute(store_sql::CREATE_SETTING, &[&key, &value, &now, &actor])?;
            Ok(client.query_one(store_sql::GET_SETTING, &[&key])?.get(0))
        })
    }
}
