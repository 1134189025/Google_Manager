//! 仅在数据库短事务内核对异步操作的本地归属。版本只存在于当前连接，不进入备份。
use crate::assets_db::{self, StoredAccountCookies};
use crate::google_protocol::cookies::{
    has_valid_google_auth_cookies, GoogleCookie, GoogleCookieJar,
};
use rusqlite::{params, Connection};
use std::sync::{Arc, Mutex};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Revision(i64, i64);

// 当前连接的变更由 TEMP 触发器跟随事务回滚；其他连接的提交由 data_version 兜底。
// 同值替换、删除后恢复原值及恢复备份也必须使旧快照失效。
pub(crate) fn install(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute_batch("CREATE TEMP TABLE IF NOT EXISTS gm_revision(id INTEGER PRIMARY KEY, rev INTEGER NOT NULL);")?;
    for (table, key) in [("accounts", "id"), ("account_cookies", "account_id")] {
        for (event, row) in [("INSERT", "NEW"), ("UPDATE", "NEW"), ("DELETE", "OLD")] {
            let columns = if event == "UPDATE" && table == "accounts" {
                " OF email, deleted_at"
            } else {
                ""
            };
            conn.execute_batch(&format!(
                "CREATE TEMP TRIGGER IF NOT EXISTS gm_{table}_{event}
                AFTER {event}{columns} ON main.{table} BEGIN
                INSERT INTO gm_revision VALUES ({row}.{key}, 1)
                ON CONFLICT(id) DO UPDATE SET rev=rev+1; END;"
            ))?;
        }
    }
    Ok(())
}

pub(crate) fn revision(conn: &Connection, id: i64) -> Result<Revision, String> {
    conn.query_row("SELECT COALESCE((SELECT rev FROM temp.gm_revision WHERE id=?1),0), data_version FROM pragma_data_version", [id], |r| Ok(Revision(r.get(0)?, r.get(1)?)))
        .map_err(|_| "无法确认本地记录版本".to_string())
}

fn matches_email(actual: &str, expected: &str) -> bool {
    !actual.trim().is_empty() && actual.trim().eq_ignore_ascii_case(expected.trim())
}

pub(crate) struct CookieSession {
    id: i64,
    email: String,
    jar: Arc<GoogleCookieJar>,
    revision: Mutex<Revision>,
    reloaded: bool,
    pub(crate) previously_verified: bool,
    identity_conflict: bool,
}

impl CookieSession {
    pub(crate) fn new(
        stored: &StoredAccountCookies,
        email: &str,
        cookies: Vec<GoogleCookie>,
        reloaded: bool,
    ) -> Self {
        Self {
            id: stored.account_id,
            email: email.to_string(),
            jar: Arc::new(GoogleCookieJar::new(cookies)),
            revision: Mutex::new(stored.revision),
            reloaded,
            identity_conflict: stored.status.trim().eq_ignore_ascii_case("mismatch")
                || (stored.status.trim().eq_ignore_ascii_case("valid")
                    && !stored
                        .verified_email
                        .as_deref()
                        .is_some_and(|v| matches_email(v, email))),
            previously_verified: !reloaded
                && stored.status.eq_ignore_ascii_case("valid")
                && stored
                    .verified_email
                    .as_deref()
                    .is_some_and(|v| matches_email(v, email)),
        }
    }

    pub(crate) fn jar(&self) -> Arc<GoogleCookieJar> {
        Arc::clone(&self.jar)
    }

    fn matches(&self, conn: &Connection, expected: Revision) -> Result<bool, String> {
        Ok(!self.reloaded
            && !self.identity_conflict
            && revision(conn, self.id)? == expected
            && assets_db::verify_account_email_unchanged(conn, self.id, &self.email)?)
    }

    pub(crate) fn is_current(&self, conn: &Connection) -> Result<bool, String> {
        self.matches(conn, *self.revision.lock().map_err(|e| e.to_string())?)
    }

    pub(crate) fn require_current(&self, conn: &Connection) -> Result<(), String> {
        if !self.is_current(conn)? {
            return Err("本地记录已变更，已放弃写入检测结果".into());
        }
        Ok(())
    }

    fn write(
        &self,
        conn: &Connection,
        action: impl FnOnce(&Connection) -> Result<(), String>,
    ) -> Result<bool, String> {
        let mut rev = self.revision.lock().map_err(|e| e.to_string())?;
        let tx = conn.unchecked_transaction().map_err(|e| e.to_string())?;
        if !self.matches(&tx, *rev)? {
            return Ok(false);
        }
        action(&tx)?;
        let next = revision(&tx, self.id)?;
        tx.commit().map_err(|e| e.to_string())?;
        *rev = next;
        Ok(true)
    }

    pub(crate) fn save_receipt(
        &self,
        conn: &Connection,
        patch: &assets_db::AccountAppealPatch,
    ) -> Result<assets_db::AccountProbeView, String> {
        let tx = conn.unchecked_transaction().map_err(|e| e.to_string())?;
        if !self.is_current(&tx)? {
            return Err("本地记录已变更".into());
        }
        let result = assets_db::save_account_appeal_result(&tx, self.id, patch)?;
        tx.commit().map_err(|e| e.to_string())?;
        Ok(result)
    }

    pub(crate) fn record_verified(
        &self,
        conn: &Connection,
        email: Option<&str>,
        at: &str,
    ) -> Result<(), String> {
        if !email.is_some_and(|v| matches_email(v, &self.email)) || self.reloaded {
            return Err("缺少与本地记录一致的身份依据，已中止".into());
        }
        if !self.write(conn, |tx| {
            write_status(tx, self.id, "valid", email, at)?;
            assets_db::save_account_browser_login_status(tx, self.id, "logged_in", at)?;
            Ok(())
        })? {
            return Err("本地记录已变更，已中止".into());
        }
        Ok(())
    }

    pub(crate) fn record_failure(
        &self,
        conn: &Connection,
        status: &str,
        login: Option<&str>,
        at: &str,
    ) -> Result<bool, String> {
        if self.reloaded {
            return Ok(false);
        }
        self.write(conn, |tx| {
            write_status(tx, self.id, status, None, at)?;
            if let Some(login) = login {
                assets_db::save_account_browser_login_status(tx, self.id, login, at)?;
            }
            Ok(())
        })
    }

    pub(crate) fn record_refreshed(&self, conn: &Connection) -> Result<bool, String> {
        if self.reloaded || !self.jar.is_dirty() {
            return self.is_current(conn);
        }
        let snapshot = self.jar.snapshot();
        if !has_valid_google_auth_cookies(&snapshot) {
            return Ok(false);
        }
        let json = serde_json::to_string(&snapshot).map_err(|_| "无法保存本地记录")?;
        self.write(conn, |tx| {
            let changed = tx.execute("UPDATE account_cookies SET cookies_json=?1, cookie_count=?2, updated_at=CURRENT_TIMESTAMP WHERE account_id=?3 AND status='valid' AND verified_email=?4 COLLATE NOCASE", params![json, snapshot.len(), self.id, self.email]).map_err(|e| e.to_string())?;
            if changed != 1 { return Err("本地核验状态已变更".into()); }
            Ok(())
        })
    }
}

pub(crate) struct CookieReplacement<'a> {
    pub account_id: i64,
    pub email: &'a str,
    pub clear_epoch: Revision,
    pub cookies: &'a [GoogleCookie],
    pub source: &'a str,
    pub source_path: Option<&'a str>,
}

impl CookieReplacement<'_> {
    pub(crate) fn save(
        &self,
        conn: &Connection,
        unverified: &str,
        email: Option<&str>,
        checked: Option<&str>,
        extracted: &str,
    ) -> Result<(), String> {
        let tx = conn.unchecked_transaction().map_err(|e| e.to_string())?;
        let id = self.account_id;
        if revision(&tx, id)? != self.clear_epoch
            || !assets_db::verify_account_email_unchanged(&tx, id, self.email)?
        {
            return Err("本地记录已变更，已放弃写入".into());
        }
        let status = match email {
            Some(v)
                if matches_email(v, self.email) && has_valid_google_auth_cookies(self.cookies) =>
            {
                "valid"
            }
            Some(_) => return Err("身份依据不一致，已拒绝写入".into()),
            None if unverified == "valid"
                || assets_db::get_account_cookies(&tx, id)?.is_some_and(|s| {
                    s.status.eq_ignore_ascii_case("valid") || s.verified_email.is_some()
                }) =>
            {
                return Err("未确认归属，已保留原记录".into())
            }
            None => unverified,
        };
        let json = serde_json::to_string(self.cookies).map_err(|_| "无法保存本地记录")?;
        assets_db::save_account_cookies(
            &tx,
            id,
            &json,
            self.cookies.len() as i64,
            self.source,
            self.source_path,
            email,
            status,
            extracted,
        )?;
        if let Some(at) = checked {
            write_status(&tx, id, status, email, at)?;
            if email.is_some() {
                assets_db::save_account_browser_login_status(&tx, id, "logged_in", at)?;
            }
        }
        tx.commit().map_err(|e| e.to_string())
    }
}

fn write_status(
    conn: &Connection,
    id: i64,
    status: &str,
    email: Option<&str>,
    at: &str,
) -> Result<(), String> {
    let changed = conn.execute("UPDATE account_cookies SET status=?1, verified_email=?2, last_verified_at=?3, updated_at=CURRENT_TIMESTAMP WHERE account_id=?4", params![status,email,at,id]).map_err(|e| e.to_string())?;
    if changed != 1 {
        return Err("未能更新本地核验状态".into());
    }
    Ok(())
}
