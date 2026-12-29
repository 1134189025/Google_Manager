use rusqlite::Connection;
use serde::Serialize;

#[derive(Serialize)]
pub struct HomeAccountSummary {
    total: usize,
    pro: usize,
    ultra_lite: usize,
    ultra: usize,
    sms: usize,
    browser_accounts: Vec<BrowserAccount>,
    recent_accounts: Vec<RecentAccount>,
}

#[derive(Serialize)]
struct BrowserAccount {
    id: i64,
    email: String,
}

#[derive(Serialize)]
struct RecentAccount {
    id: i64,
    email: String,
    status: String,
    group_name: Option<String>,
    remark: Option<String>,
    updated_at: Option<String>,
}

// 对齐前端 String.trim()，接码地址只在 SQLite 内判断是否配置。
const JS_WHITESPACE: &str = "\t\n\u{b}\u{c}\r \u{a0}\u{1680}\u{2000}\u{2001}\u{2002}\u{2003}\u{2004}\u{2005}\u{2006}\u{2007}\u{2008}\u{2009}\u{200a}\u{2028}\u{2029}\u{202f}\u{205f}\u{3000}\u{feff}";

pub fn query(conn: &Connection) -> rusqlite::Result<HomeAccountSummary> {
    let tx = conn.unchecked_transaction()?;
    let mut summary = HomeAccountSummary {
        total: 0,
        pro: 0,
        ultra_lite: 0,
        ultra: 0,
        sms: 0,
        browser_accounts: Vec::new(),
        recent_accounts: Vec::new(),
    };
    {
        let mut stmt = tx.prepare_cached(
            "SELECT id, email, status, trim(coalesce(sms_url, ''), ?1) <> ''
             FROM accounts WHERE deleted_at IS NULL ORDER BY id DESC",
        )?;
        let mut rows = stmt.query([JS_WHITESPACE])?;
        while let Some(row) = rows.next()? {
            summary.browser_accounts.push(BrowserAccount {
                id: row.get(0)?,
                email: row.get(1)?,
            });
            match row.get::<_, Option<String>>(2)?.as_deref() {
                Some("pro") => summary.pro += 1,
                Some("ultra_lite") => summary.ultra_lite += 1,
                Some("ultra") => summary.ultra += 1,
                _ => {}
            }
            summary.sms += row.get::<_, usize>(3)?;
        }
        summary.total = summary.browser_accounts.len();
    }
    {
        let mut stmt = tx.prepare_cached(
            "SELECT id, email, coalesce(status, 'inactive'), group_name, remark,
                    coalesce(nullif(updated_at, ''), created_at) AS last_change
             FROM accounts WHERE deleted_at IS NULL
             ORDER BY last_change DESC, id DESC LIMIT 5",
        )?;
        let rows = stmt.query_map([], |row| {
            let remark: Option<String> = row.get(4)?;
            Ok(RecentAccount {
                id: row.get(0)?,
                email: row.get(1)?,
                status: row.get(2)?,
                group_name: row.get(3)?,
                remark: remark.and_then(|s| s.split(['\r', '\n']).next().map(str::to_owned)),
                updated_at: row.get(5)?,
            })
        })?;
        summary.recent_accounts = rows.collect::<rusqlite::Result<_>>()?;
    }
    tx.commit()?;
    Ok(summary)
}
