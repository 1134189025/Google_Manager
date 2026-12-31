//! 仅在数据库短事务内核对异步操作的本地归属。版本只存在于当前连接，不进入备份。
use crate::assets_db::{self, StoredAccountCookies};
use crate::browser_probe::canonicalize_google_email;
use crate::google_protocol::cookies::{
    has_valid_google_auth_cookies, sanitize_and_dedupe_cookies, GoogleCookie, GoogleCookieJar,
};
use rusqlite::{params, Connection};
use std::sync::atomic::{AtomicBool, Ordering};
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
    let actual = canonicalize_google_email(actual);
    !actual.is_empty() && actual == canonicalize_google_email(expected)
}

pub(crate) struct CookieSession {
    id: i64,
    email: String,
    jar: Arc<GoogleCookieJar>,
    loaded_revision: Revision,
    revision: Mutex<Revision>,
    /// 内容来自来源目录且尚未核验入库；此时库中记录与 jar 不是同一份内容
    pending_reload: AtomicBool,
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
            loaded_revision: stored.revision,
            revision: Mutex::new(stored.revision),
            pending_reload: AtomicBool::new(reloaded),
            // 旧核验结论只针对库中旧内容，不用于判定重新读取的内容
            identity_conflict: stored.status.trim().eq_ignore_ascii_case("mismatch")
                || (!reloaded
                    && stored.status.trim().eq_ignore_ascii_case("valid")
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
        Ok(!self.identity_conflict
            && revision(conn, self.id)? == expected
            && assets_db::verify_account_email_unchanged(conn, self.id, &self.email)?)
    }

    fn is_pending_reload(&self) -> bool {
        self.pending_reload.load(Ordering::SeqCst)
    }

    /// 若会话加载时的版本就是 `from`，返回仅由本会话自身写入推进到的版本；
    /// 外部变更不会反映在返回值里，后续写入仍会因版本不符被拒。
    pub(crate) fn revision_since(&self, from: Revision) -> Option<Revision> {
        if self.loaded_revision != from {
            return None;
        }
        self.revision.lock().ok().map(|rev| *rev)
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
        action: impl FnOnce(&Connection, &mut StoredAccountCookies) -> Result<(), String>,
    ) -> Result<bool, String> {
        let mut rev = self.revision.lock().map_err(|e| e.to_string())?;
        let tx = conn.unchecked_transaction().map_err(|e| e.to_string())?;
        if !self.matches(&tx, *rev)? {
            return Ok(false);
        }
        let mut expected = read_record(&tx, self.id)?;
        action(&tx, &mut expected)?;
        check_record(&tx, &expected, &self.email)?;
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
        if self.is_pending_reload() {
            return Err("会话尚未通过归属核验".into());
        }
        let tx = conn.unchecked_transaction().map_err(|e| e.to_string())?;
        if !self.is_current(&tx)? {
            return Err("本地记录已变更".into());
        }
        let result = assets_db::save_account_appeal_result(&tx, self.id, patch)?;
        if !self.is_current(&tx)? {
            return Err("保存回执时本地记录已变更".into());
        }
        tx.commit().map_err(|_| "本地回执提交失败")?;
        Ok(result)
    }

    pub(crate) fn record_verified(
        &self,
        conn: &Connection,
        email: Option<&str>,
        at: &str,
    ) -> Result<(), String> {
        if !email.is_some_and(|v| matches_email(v, &self.email)) {
            return Err("缺少与本地记录一致的身份依据，已中止".into());
        }
        let reloaded = if self.is_pending_reload() {
            let snapshot = self.jar.snapshot();
            if !has_valid_google_auth_cookies(&snapshot) {
                return Err("重新读取的会话已失去有效登录凭据，已中止".into());
            }
            let json = serde_json::to_string(&snapshot).map_err(|_| "无法保存本地记录")?;
            Some((json, snapshot.len() as i64))
        } else {
            None
        };
        if !self.write(conn, |tx, expected| {
            if let Some((json, count)) = reloaded {
                assets_db::save_account_cookies(
                    tx,
                    self.id,
                    &json,
                    count,
                    "firefox_sqlite",
                    expected.source_path.as_deref(),
                    email,
                    "valid",
                    at,
                )?;
                expected.cookies_json = json;
                expected.cookie_count = count;
                expected.source = "firefox_sqlite".to_string();
                expected.source_path = expected
                    .source_path
                    .as_deref()
                    .map(str::trim)
                    .filter(|v| !v.is_empty())
                    .map(str::to_string);
                expected.extracted_at = Some(at.trim().to_string());
            }
            write_status(tx, expected, "valid", email, at)?;
            assets_db::save_account_browser_login_status(tx, self.id, "logged_in", at)?;
            Ok(())
        })? {
            return Err("本地记录已变更，已中止".into());
        }
        self.pending_reload.store(false, Ordering::SeqCst);
        Ok(())
    }

    /// 返回 `false` 表示库中记录已被更换；未核验的重读会话只报告是否仍为当前记录，不改动库中内容。
    pub(crate) fn record_failure(
        &self,
        conn: &Connection,
        status: &str,
        login: Option<&str>,
        at: &str,
    ) -> Result<bool, String> {
        if self.is_pending_reload() {
            return self.is_current(conn);
        }
        self.write(conn, |tx, expected| {
            write_status(tx, expected, status, None, at)?;
            if let Some(login) = login {
                assets_db::save_account_browser_login_status(tx, self.id, login, at)?;
            }
            Ok(())
        })
    }

    pub(crate) fn record_refreshed(&self, conn: &Connection) -> Result<bool, String> {
        if self.is_pending_reload() || !self.jar.is_dirty() {
            return self.is_current(conn);
        }
        let snapshot = self.jar.snapshot();
        if !has_valid_google_auth_cookies(&snapshot) {
            return Ok(false);
        }
        let json = serde_json::to_string(&snapshot).map_err(|_| "无法保存本地记录")?;
        self.write(conn, |tx, expected| {
            if !expected.verified_email.as_deref().is_some_and(|v| matches_email(v, &self.email)) {
                return Err("本地核验状态已变更".into());
            }
            let changed = tx.execute("UPDATE account_cookies SET cookies_json=?1, cookie_count=?2, updated_at=CURRENT_TIMESTAMP WHERE account_id=?3 AND status='valid'", params![json, snapshot.len(), self.id]).map_err(|_| "本地会话更新失败")?;
            if changed != 1 { return Err("本地核验状态已变更".into()); }
            expected.cookies_json = json;
            expected.cookie_count = snapshot.len() as i64;
            Ok(())
        })
    }
}

/// 记录已通过该账号的归属核验且仍含有效鉴权 Cookie；这样的记录不得被未核验内容替换
fn is_usable_verified(stored: &StoredAccountCookies, email: &str) -> bool {
    stored.status.trim().eq_ignore_ascii_case("valid")
        && stored
            .verified_email
            .as_deref()
            .is_some_and(|v| matches_email(v, email))
        && serde_json::from_str::<Vec<GoogleCookie>>(&stored.cookies_json)
            .is_ok_and(|c| has_valid_google_auth_cookies(&sanitize_and_dedupe_cookies(c)))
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
                || assets_db::get_account_cookies(&tx, id)?
                    .is_some_and(|s| is_usable_verified(&s, self.email)) =>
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
        // 先确认整条替换确已生效，不能把旧内容标成新记录的核验状态。
        let mut expected = read_record(&tx, id)?;
        if expected.cookies_json != json
            || expected.cookie_count != self.cookies.len() as i64
            || expected.source != self.source.trim()
            || expected.source_path.as_deref() != self.source_path.map(str::trim).filter(|v| !v.is_empty())
            || expected.verified_email.as_deref() != email.map(str::trim)
            || expected.status != status
            || expected.extracted_at.as_deref() != Some(extracted.trim())
            || expected.last_verified_at.is_some()
        {
            return Err("本地会话替换未生效，已中止状态更新".into());
        }
        if let Some(at) = checked {
            write_status(&tx, &mut expected, status, email, at)?;
            if email.is_some() {
                assets_db::save_account_browser_login_status(&tx, id, "logged_in", at)?;
            }
        }
        check_record(&tx, &expected, self.email)?;
        tx.commit().map_err(|_| "本地记录提交失败".into())
    }
}

fn read_record(conn: &Connection, id: i64) -> Result<StoredAccountCookies, String> {
    assets_db::get_account_cookies(conn, id)
        .map_err(|_| "无法回读本地会话")?
        .ok_or_else(|| "本地会话不存在".into())
}

// 在最后一次关联写入之后再比对，避免触发器改动前面已写入的内容。
fn check_record(conn: &Connection, expected: &StoredAccountCookies, email: &str) -> Result<(), String> {
    let actual = read_record(conn, expected.account_id)?;
    if actual.cookies_json != expected.cookies_json
        || actual.cookie_count != expected.cookie_count
        || actual.source != expected.source
        || actual.source_path != expected.source_path
        || actual.extracted_at != expected.extracted_at
        || actual.verified_email != expected.verified_email
        || actual.status != expected.status
        || actual.last_verified_at != expected.last_verified_at
        || !assets_db::verify_account_email_unchanged(conn, expected.account_id, email)?
    {
        return Err("本地会话或关联状态未按预期保存".into());
    }
    Ok(())
}

fn write_status(
    conn: &Connection,
    expected: &mut StoredAccountCookies,
    status: &str,
    email: Option<&str>,
    at: &str,
) -> Result<(), String> {
    let changed = conn.execute("UPDATE account_cookies SET status=?1, verified_email=?2, last_verified_at=?3, updated_at=CURRENT_TIMESTAMP WHERE account_id=?4", params![status,email,at,expected.account_id]).map_err(|_| "本地核验状态写入失败")?;
    if changed != 1 {
        return Err("未能更新本地核验状态".into());
    }
    expected.status = status.to_string();
    expected.verified_email = email.map(str::to_string);
    expected.last_verified_at = Some(at.to_string());
    Ok(())
}
