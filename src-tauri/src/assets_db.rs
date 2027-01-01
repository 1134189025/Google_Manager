use chrono::{Datelike, Local, NaiveDate};
use rusqlite::{params, Connection, OptionalExtension, Row};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeSet, HashSet};
use std::sync::Mutex;
use crate::cookie_session;

/// 新增扩展表初始化（幂等，在 PRAGMA foreign_keys = ON 之后调用）
pub fn init_asset_tables(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute_batch(
        "
        CREATE TABLE IF NOT EXISTS payment_cards (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            name TEXT NOT NULL,
            issuer TEXT,
            bank_code TEXT,
            network TEXT,
            funding TEXT,
            form_factor TEXT,
            region TEXT,
            region_group TEXT DEFAULT 'unknown',
            last4 TEXT,
            expiry_month TEXT,
            card_number TEXT,
            cvv TEXT,
            cardholder TEXT,
            billing_address TEXT,
            billing_amount REAL,
            billing_currency TEXT DEFAULT 'USD',
            billing_cycle TEXT DEFAULT 'year',
            expires_at TEXT,
            tags TEXT,
            notes TEXT,
            created_at TEXT DEFAULT CURRENT_TIMESTAMP,
            updated_at TEXT DEFAULT CURRENT_TIMESTAMP
        );

        CREATE TABLE IF NOT EXISTS ai_subscriptions (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            name TEXT NOT NULL,
            provider TEXT NOT NULL,
            plan TEXT,
            account_email TEXT,
            key_hint TEXT,
            billing_amount REAL,
            billing_currency TEXT DEFAULT 'USD',
            billing_cycle TEXT DEFAULT 'month',
            renews_at TEXT,
            google_account_id INTEGER REFERENCES accounts(id) ON DELETE SET NULL,
            payment_card_id INTEGER REFERENCES payment_cards(id) ON DELETE SET NULL,
            oauth_provider TEXT,
            oauth_account_id TEXT,
            oauth_token_json TEXT,
            usage_json TEXT,
            usage_checked_at TEXT,
            usage_error TEXT,
            tags TEXT,
            notes TEXT,
            created_at TEXT DEFAULT CURRENT_TIMESTAMP,
            updated_at TEXT DEFAULT CURRENT_TIMESTAMP
        );

        CREATE TABLE IF NOT EXISTS servers (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            name TEXT NOT NULL,
            host TEXT NOT NULL,
            port INTEGER NOT NULL DEFAULT 22,
            username TEXT NOT NULL DEFAULT 'root',
            auth_kind TEXT NOT NULL DEFAULT 'password',
            credential TEXT,
            passphrase TEXT,
            region TEXT,
            os TEXT,
            kernel TEXT,
            collect_enabled INTEGER NOT NULL DEFAULT 1,
            billing_amount REAL,
            billing_currency TEXT DEFAULT 'USD',
            billing_cycle TEXT DEFAULT 'month',
            expires_at TEXT,
            status TEXT NOT NULL DEFAULT 'unknown',
            cpu REAL,
            memory REAL,
            disk REAL,
            mem_total_kb INTEGER,
            disk_total_kb INTEGER,
            loadavg TEXT,
            uptime TEXT,
            services_json TEXT,
            host_fingerprint TEXT,
            probed_at TEXT,
            probe_error TEXT,
            tags TEXT,
            notes TEXT,
            created_at TEXT DEFAULT CURRENT_TIMESTAMP,
            updated_at TEXT DEFAULT CURRENT_TIMESTAMP
        );

        CREATE TABLE IF NOT EXISTS cloudflare_connections (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            name TEXT NOT NULL,
            api_token TEXT NOT NULL,
            account_summary TEXT,
            last_synced_at TEXT,
            created_at TEXT DEFAULT CURRENT_TIMESTAMP,
            updated_at TEXT DEFAULT CURRENT_TIMESTAMP
        );

        CREATE TABLE IF NOT EXISTS domains (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            name TEXT NOT NULL UNIQUE,
            registrar TEXT,
            nameservers_json TEXT,
            statuses_json TEXT,
            auto_renew INTEGER NOT NULL DEFAULT 0,
            billing_amount REAL,
            billing_currency TEXT DEFAULT 'USD',
            billing_cycle TEXT DEFAULT 'year',
            expires_at TEXT,
            cf_connection_id INTEGER REFERENCES cloudflare_connections(id) ON DELETE SET NULL,
            cf_zone_id TEXT,
            server_id INTEGER REFERENCES servers(id) ON DELETE SET NULL,
            probed_at TEXT,
            probe_error TEXT,
            tags TEXT,
            notes TEXT,
            created_at TEXT DEFAULT CURRENT_TIMESTAMP,
            updated_at TEXT DEFAULT CURRENT_TIMESTAMP
        );

        CREATE TABLE IF NOT EXISTS reminders (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            title TEXT NOT NULL,
            note TEXT,
            due_at TEXT NOT NULL,
            repeat TEXT NOT NULL DEFAULT 'none',
            lead_days INTEGER NOT NULL DEFAULT 3,
            done INTEGER NOT NULL DEFAULT 0,
            done_at TEXT,
            ref_kind TEXT,
            ref_id INTEGER,
            created_at TEXT DEFAULT CURRENT_TIMESTAMP,
            updated_at TEXT DEFAULT CURRENT_TIMESTAMP
        );

        CREATE TABLE IF NOT EXISTS agent_messages (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            session_id TEXT NOT NULL DEFAULT 'default',
            role TEXT NOT NULL,
            content TEXT NOT NULL,
            proposals_json TEXT,
            created_at TEXT DEFAULT CURRENT_TIMESTAMP
        );

        CREATE TABLE IF NOT EXISTS agent_compactions (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            session_id TEXT NOT NULL DEFAULT 'default',
            summary TEXT NOT NULL,
            first_kept_message_id INTEGER NOT NULL,
            compacted_message_count INTEGER NOT NULL DEFAULT 0,
            tokens_before INTEGER NOT NULL DEFAULT 0,
            tokens_after INTEGER NOT NULL DEFAULT 0,
            custom_instructions TEXT,
            created_at TEXT DEFAULT CURRENT_TIMESTAMP
        );

        CREATE TABLE IF NOT EXISTS agent_memory_entries (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            target TEXT NOT NULL,
            content TEXT NOT NULL,
            created_at TEXT DEFAULT CURRENT_TIMESTAMP,
            updated_at TEXT DEFAULT CURRENT_TIMESTAMP
        );

        CREATE TABLE IF NOT EXISTS account_categories (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            name TEXT NOT NULL COLLATE NOCASE UNIQUE,
            color TEXT,
            sort_order INTEGER NOT NULL DEFAULT 0,
            created_at TEXT DEFAULT CURRENT_TIMESTAMP,
            updated_at TEXT DEFAULT CURRENT_TIMESTAMP
        );

        CREATE TABLE IF NOT EXISTS account_probes (
            account_id INTEGER PRIMARY KEY REFERENCES accounts(id) ON DELETE CASCADE,
            gemini_oauth_json TEXT,
            colab_oauth_json TEXT,
            detected_status TEXT,
            detected_tier_id TEXT,
            detected_tier_name TEXT,
            detected_credits REAL,
            entitlement_source TEXT,
            antigravity_status TEXT NOT NULL DEFAULT 'unknown',
            antigravity_reason_code TEXT,
            antigravity_message TEXT,
            antigravity_action_url TEXT,
            antigravity_checked_at TEXT,
            antigravity_preflight_status TEXT,
            colab_compute_units REAL,
            colab_consumption_rate REAL,
            colab_tier TEXT,
            colab_source TEXT,
            colab_error TEXT,
            colab_checked_at TEXT,
            browser_login_status TEXT,
            browser_login_checked_at TEXT,
            membership_plan TEXT,
            membership_expires_on TEXT,
            membership_renews_on TEXT,
            membership_channel TEXT,
            membership_auto_renew INTEGER,
            family_role TEXT,
            family_member_count INTEGER,
            membership_checked_at TEXT,
            flow_credits REAL,
            flow_subscription_credits REAL,
            flow_topup_credits REAL,
            flow_paygate_tier TEXT,
            flow_sku TEXT,
            flow_service_tier TEXT,
            flow_refresh_time TEXT,
            flow_status TEXT,
            flow_error TEXT,
            flow_checked_at TEXT,
            appeal_outcome TEXT,
            appeal_mode TEXT,
            appeal_message TEXT,
            appeal_checked_at TEXT,
            manual_status_locked INTEGER NOT NULL DEFAULT 0,
            last_checked_at TEXT,
            last_error TEXT,
            updated_at TEXT DEFAULT CURRENT_TIMESTAMP
        );

        CREATE TABLE IF NOT EXISTS account_cookies (
            account_id INTEGER PRIMARY KEY REFERENCES accounts(id) ON DELETE CASCADE,
            cookies_json TEXT NOT NULL,
            source TEXT NOT NULL DEFAULT 'manual_import',
            source_path TEXT,
            verified_email TEXT,
            status TEXT NOT NULL DEFAULT 'unknown',
            cookie_count INTEGER NOT NULL DEFAULT 0,
            extracted_at TEXT,
            last_verified_at TEXT,
            updated_at TEXT DEFAULT CURRENT_TIMESTAMP
        );

        CREATE INDEX IF NOT EXISTS idx_ai_subscriptions_google ON ai_subscriptions(google_account_id);
        CREATE INDEX IF NOT EXISTS idx_ai_subscriptions_card ON ai_subscriptions(payment_card_id);
        CREATE INDEX IF NOT EXISTS idx_domains_cf ON domains(cf_connection_id);
        CREATE INDEX IF NOT EXISTS idx_domains_server ON domains(server_id);
        CREATE INDEX IF NOT EXISTS idx_reminders_due ON reminders(done, due_at);
        CREATE INDEX IF NOT EXISTS idx_agent_messages_session ON agent_messages(session_id, id);
        CREATE INDEX IF NOT EXISTS idx_agent_compactions_session ON agent_compactions(session_id, id);
        CREATE INDEX IF NOT EXISTS idx_agent_memory_target ON agent_memory_entries(target, id);
        CREATE INDEX IF NOT EXISTS idx_account_probes_antigravity ON account_probes(antigravity_status);
        ",
    )?;

    // 新旧库共用迁移。旧备份恢复时没有该列，NULL 表示以现存日期为准。
    for (table, date_col) in [
        ("servers", "expires_at"),
        ("domains", "expires_at"),
        ("ai_subscriptions", "renews_at"),
    ] {
        let has_anchor: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM pragma_table_info(?1) WHERE name = 'renewal_anchor_day' COLLATE NOCASE)",
            [table],
            |row| row.get(0),
        )?;
        if !has_anchor {
            conn.execute(
                &format!("ALTER TABLE {table} ADD COLUMN renewal_anchor_day INTEGER"),
                [],
            )?;
        }
        // 统一覆盖编辑、助手提案、域名探测及导入。顺延在同一事务内最后补写锚点。
        conn.execute_batch(&format!(
            "CREATE TRIGGER IF NOT EXISTS reset_{table}_renewal_anchor
             AFTER UPDATE OF {date_col}, billing_cycle ON {table}
             WHEN OLD.renewal_anchor_day IS NOT NULL AND
                  (NEW.{date_col} IS NOT OLD.{date_col} OR NEW.billing_cycle IS NOT OLD.billing_cycle)
             BEGIN
                 UPDATE {table} SET renewal_anchor_day = NULL WHERE id = NEW.id;
             END;"
        ))?;
    }

    // 幂等列迁移：旧库升级时补齐 account_probes 新增列
    let existing_probe_cols: HashSet<String> = table_columns(conn, "main", "account_probes")
        .unwrap_or_default()
        .into_iter()
        .map(|c| c.to_ascii_lowercase())
        .collect();
    for (col_name, col_def) in [
        ("browser_login_status", "TEXT"),
        ("browser_login_checked_at", "TEXT"),
        ("antigravity_preflight_status", "TEXT"),
        ("membership_plan", "TEXT"),
        ("membership_expires_on", "TEXT"),
        ("membership_renews_on", "TEXT"),
        ("membership_channel", "TEXT"),
        ("membership_auto_renew", "INTEGER"),
        ("family_role", "TEXT"),
        ("family_member_count", "INTEGER"),
        ("membership_checked_at", "TEXT"),
        ("flow_credits", "REAL"),
        ("flow_subscription_credits", "REAL"),
        ("flow_topup_credits", "REAL"),
        ("flow_paygate_tier", "TEXT"),
        ("flow_sku", "TEXT"),
        ("flow_service_tier", "TEXT"),
        ("flow_refresh_time", "TEXT"),
        ("flow_status", "TEXT"),
        ("flow_error", "TEXT"),
        ("flow_checked_at", "TEXT"),
        ("appeal_outcome", "TEXT"),
        ("appeal_mode", "TEXT"),
        ("appeal_message", "TEXT"),
        ("appeal_checked_at", "TEXT"),
    ] {
        if !existing_probe_cols.contains(col_name) {
            conn.execute(
                &format!("ALTER TABLE account_probes ADD COLUMN {} {}", col_name, col_def),
                [],
            )?;
        }
    }

    // 仅此连接可见，每个活跃订阅只留一份代号与当前凭据摘要，不随主库备份。
    // 显式授权和解除都会写 oauth_account_id，即便值未变也要中断此前请求。
    conn.execute_batch(
        "CREATE TEMP TABLE IF NOT EXISTS ai_oauth_origin (
            subscription_id INTEGER PRIMARY KEY, generation BLOB NOT NULL, digest BLOB NOT NULL,
            issued_seq INTEGER NOT NULL, applied_seq INTEGER NOT NULL
         ) WITHOUT ROWID;
         CREATE TEMP TRIGGER IF NOT EXISTS ai_oauth_rebind
         AFTER UPDATE OF oauth_account_id ON main.ai_subscriptions BEGIN
            DELETE FROM ai_oauth_origin WHERE subscription_id = OLD.id;
         END;
         CREATE TEMP TRIGGER IF NOT EXISTS ai_oauth_provider_change
         AFTER UPDATE OF oauth_provider ON main.ai_subscriptions
         WHEN lower(trim(OLD.oauth_provider)) IS NOT lower(trim(NEW.oauth_provider)) BEGIN
            DELETE FROM ai_oauth_origin WHERE subscription_id = OLD.id;
         END;
         CREATE TEMP TRIGGER IF NOT EXISTS ai_oauth_delete
         AFTER DELETE ON main.ai_subscriptions BEGIN
            DELETE FROM ai_oauth_origin WHERE subscription_id = OLD.id;
         END;
         CREATE TEMP TRIGGER IF NOT EXISTS ai_oauth_insert
         AFTER INSERT ON main.ai_subscriptions BEGIN
            DELETE FROM ai_oauth_origin WHERE subscription_id = NEW.id;
         END;",
    )?;

    // 账号自有授权没有独立的身份列：任何写令牌列的语句都会中断此前请求，
    // 受保护的轮换须在同一事务内补回代号，检测结果的写入语句不得带上令牌列。
    conn.execute_batch(
        "CREATE TEMP TABLE IF NOT EXISTS account_oauth_origin (
            account_id INTEGER NOT NULL, provider TEXT NOT NULL,
            generation BLOB NOT NULL, digest BLOB NOT NULL,
            issued_seq INTEGER NOT NULL, applied_seq INTEGER NOT NULL,
            PRIMARY KEY (account_id, provider)
         ) WITHOUT ROWID;
         CREATE TEMP TRIGGER IF NOT EXISTS account_oauth_gemini_rebind
         AFTER UPDATE OF gemini_oauth_json ON main.account_probes BEGIN
            DELETE FROM account_oauth_origin WHERE account_id = OLD.account_id AND provider = 'gemini';
         END;
         CREATE TEMP TRIGGER IF NOT EXISTS account_oauth_colab_rebind
         AFTER UPDATE OF colab_oauth_json ON main.account_probes BEGIN
            DELETE FROM account_oauth_origin WHERE account_id = OLD.account_id AND provider = 'colab';
         END;
         CREATE TEMP TRIGGER IF NOT EXISTS account_oauth_delete
         AFTER DELETE ON main.account_probes BEGIN
            DELETE FROM account_oauth_origin WHERE account_id = OLD.account_id;
         END;
         CREATE TEMP TRIGGER IF NOT EXISTS account_oauth_insert
         AFTER INSERT ON main.account_probes BEGIN
            DELETE FROM account_oauth_origin WHERE account_id = NEW.account_id;
         END;",
    )?;
    cookie_session::install(conn)
}

/// 所有扩展表定义（按外键依赖拓扑序排列，删除时倒序，恢复时正序）
const ASSET_TABLE_NAMES: &[&str] = &[
    "account_categories",
    "account_probes",
    "account_cookies",
    "payment_cards",
    "ai_subscriptions",
    "servers",
    "cloudflare_connections",
    "domains",
    "reminders",
    "agent_messages",
    "agent_compactions",
    "agent_memory_entries",
];

fn table_columns(conn: &Connection, schema: &str, table: &str) -> Result<Vec<String>, String> {
    let mut stmt = conn
        .prepare(&format!("PRAGMA {}.table_info({})", schema, table))
        .map_err(|e| e.to_string())?;
    let rows = stmt
        .query_map([], |row| row.get::<_, String>(1))
        .map_err(|e| e.to_string())?;
    let mut cols = Vec::new();
    for row in rows {
        cols.push(row.map_err(|e| e.to_string())?);
    }
    Ok(cols)
}

fn backup_has_table(conn: &Connection, table: &str) -> Result<bool, String> {
    let count: i64 = conn
        .query_row(
            "SELECT COUNT(1) FROM backup_db.sqlite_master WHERE type='table' AND name=?1",
            [table],
            |row| row.get(0),
        )
        .map_err(|e| e.to_string())?;
    Ok(count > 0)
}

/// 在 restore 事务内同步恢复所有扩展表（兼容缺少这些表的老版本备份）
pub fn restore_asset_tables_in_tx(
    tx: &rusqlite::Transaction<'_>,
    conn: &Connection,
) -> Result<(), String> {
    for table in ASSET_TABLE_NAMES.iter().rev() {
        tx.execute(&format!("DELETE FROM main.{}", table), [])
            .map_err(|e| format!("清空主库 {} 失败: {}", table, e))?;
    }

    for table in ASSET_TABLE_NAMES {
        if !backup_has_table(conn, table)? {
            continue;
        }
        let main_cols = table_columns(conn, "main", table)?;
        let backup_cols: HashSet<String> = table_columns(conn, "backup_db", table)?
            .into_iter()
            .map(|c| c.to_lowercase())
            .collect();

        let common: Vec<String> = main_cols
            .into_iter()
            .filter(|col| backup_cols.contains(&col.to_lowercase()))
            .collect();

        if common.is_empty() {
            continue;
        }
        let cols_sql = common.join(", ");
        let select_exprs_sql = common
            .iter()
            .map(|col| {
                let col_lower = col.to_ascii_lowercase();
                let parent_table = match (*table, col_lower.as_str()) {
                    ("ai_subscriptions", "google_account_id") => Some("accounts"),
                    ("ai_subscriptions", "payment_card_id") => Some("payment_cards"),
                    ("domains", "cf_connection_id") => Some("cloudflare_connections"),
                    ("domains", "server_id") => Some("servers"),
                    _ => None,
                };
                if let Some(parent) = parent_table {
                    format!(
                        "CASE WHEN {col} IS NOT NULL AND {col} IN (SELECT id FROM main.{parent}) THEN {col} ELSE NULL END",
                        col = col,
                        parent = parent
                    )
                } else {
                    col.clone()
                }
            })
            .collect::<Vec<_>>()
            .join(", ");
        let sql = if *table == "account_probes" || *table == "account_cookies" {
            // 过滤旧备份中可能残留的孤儿探针或 Cookie 记录，避免触发外键约束导致整体恢复失败
            format!(
                "INSERT INTO main.{table} ({cols}) SELECT {select_exprs} FROM backup_db.{table} WHERE account_id IN (SELECT id FROM main.accounts)",
                table = table,
                cols = cols_sql,
                select_exprs = select_exprs_sql
            )
        } else {
            format!(
                "INSERT INTO main.{table} ({cols}) SELECT {select_exprs} FROM backup_db.{table}",
                table = table,
                cols = cols_sql,
                select_exprs = select_exprs_sql
            )
        };
        tx.execute_batch(&sql)
            .map_err(|e| format!("恢复 {} 失败: {}", table, e))?;
    }

    Ok(())
}

// ─── 通用工具 ──────────────────────────────────────────────────────

pub fn normalize_optional(value: Option<&str>) -> Option<String> {
    value
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .map(|v| v.to_string())
}

pub fn normalize_currency(value: Option<&str>, default: &str) -> String {
    match value.map(|s| s.trim().to_ascii_uppercase()).as_deref() {
        Some("CNY") => "CNY".to_string(),
        Some("USD") => "USD".to_string(),
        _ => default.to_string(),
    }
}

pub fn normalize_cycle(value: Option<&str>, default: &str) -> String {
    match value.map(|s| s.trim().to_ascii_lowercase()).as_deref() {
        Some("month") => "month".to_string(),
        Some("year") => "year".to_string(),
        Some("once") => "once".to_string(),
        _ => default.to_string(),
    }
}

pub fn validate_calendar_day(value: &str) -> Result<String, String> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Err("日期不能为空".to_string());
    }
    if trimmed.len() != 10 {
        return Err(format!(
            "日期格式必须为 4 位年份 YYYY-MM-DD（1970-2099）：{}",
            trimmed
        ));
    }
    let parsed = NaiveDate::parse_from_str(trimmed, "%Y-%m-%d")
        .map_err(|_| format!("日期格式必须为 YYYY-MM-DD：{}", trimmed))?;
    if !(1970..=2099).contains(&parsed.year()) {
        return Err(format!(
            "年份必须在 1970 到 2099 之间：{}",
            trimmed
        ));
    }
    Ok(parsed.format("%Y-%m-%d").to_string())
}

pub fn normalize_optional_day(value: Option<&str>) -> Result<Option<String>, String> {
    match normalize_optional(value) {
        Some(day) => validate_calendar_day(&day).map(Some),
        None => Ok(None),
    }
}

pub fn today_local() -> NaiveDate {
    Local::now().date_naive()
}

pub fn shift_day(day: &str, repeat: &str) -> Result<String, String> {
    let date = NaiveDate::parse_from_str(day.trim(), "%Y-%m-%d")
        .map_err(|_| format!("无效日期：{}", day))?;
    let shifted = match repeat {
        "week" => date + chrono::Duration::days(7),
        "month" => add_months_clamped(date, 1, date.day()),
        "year" => add_months_clamped(date, 12, date.day()),
        _ => date,
    };
    Ok(shifted.format("%Y-%m-%d").to_string())
}

fn add_months_clamped(date: NaiveDate, months: i32, anchor_day: u32) -> NaiveDate {
    let total_months = date.year() * 12 + (date.month0() as i32) + months;
    let ny = total_months.div_euclid(12);
    let nm0 = total_months.rem_euclid(12) as u32;
    let nm = nm0 + 1;
    let max_day = days_in_month(ny, nm);
    let nd = anchor_day.min(max_day);
    NaiveDate::from_ymd_opt(ny, nm, nd).unwrap_or(date)
}

fn days_in_month(year: i32, month: u32) -> u32 {
    let (ny, nm) = if month == 12 {
        (year + 1, 1)
    } else {
        (year, month + 1)
    };
    NaiveDate::from_ymd_opt(ny, nm, 1)
        .and_then(|d| d.pred_opt())
        .map(|d| d.day())
        .unwrap_or(28)
}

pub fn days_until(day: &str, today: NaiveDate) -> Option<i64> {
    let parsed = NaiveDate::parse_from_str(day.trim(), "%Y-%m-%d").ok()?;
    Some((parsed - today).num_days())
}

// ─── 备忘提醒 (reminders) ──────────────────────────────────────────

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct Reminder {
    pub id: i64,
    pub title: String,
    pub note: Option<String>,
    pub due_at: String,
    pub repeat: String,
    pub lead_days: i64,
    pub done: bool,
    pub done_at: Option<String>,
    pub ref_kind: Option<String>,
    pub ref_id: Option<i64>,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct ReminderInput {
    pub title: String,
    #[serde(default)]
    pub note: Option<String>,
    pub due_at: String,
    #[serde(default)]
    pub repeat: Option<String>,
    #[serde(default)]
    pub lead_days: Option<i64>,
    #[serde(default)]
    pub ref_kind: Option<String>,
    #[serde(default)]
    pub ref_id: Option<i64>,
}

fn map_reminder(row: &Row) -> rusqlite::Result<Reminder> {
    let done_int: i64 = row.get("done")?;
    Ok(Reminder {
        id: row.get("id")?,
        title: row.get("title")?,
        note: row.get("note")?,
        due_at: row.get("due_at")?,
        repeat: row.get("repeat")?,
        lead_days: row.get("lead_days")?,
        done: done_int != 0,
        done_at: row.get("done_at")?,
        ref_kind: row.get("ref_kind")?,
        ref_id: row.get("ref_id")?,
        created_at: row.get("created_at")?,
        updated_at: row.get("updated_at")?,
    })
}

fn validate_reminder_input(input: &ReminderInput) -> Result<(String, Option<String>, String, String, i64), String> {
    let title = input.title.trim();
    if title.is_empty() || title.chars().count() > 80 {
        return Err("提醒标题不能为空且不能超过 80 个字符".to_string());
    }
    let note = normalize_optional(input.note.as_deref());
    if let Some(ref n) = note {
        if n.chars().count() > 1000 {
            return Err("提醒备注不能超过 1000 个字符".to_string());
        }
    }
    let due_at = validate_calendar_day(&input.due_at)?;
    let repeat = match input.repeat.as_deref().map(str::trim) {
        Some("week") => "week".to_string(),
        Some("month") => "month".to_string(),
        Some("year") => "year".to_string(),
        _ => "none".to_string(),
    };
    let lead_days = input.lead_days.unwrap_or(3);
    if !(0..=90).contains(&lead_days) {
        return Err("提前提醒天数必须在 0 到 90 之间".to_string());
    }
    Ok((title.to_string(), note, due_at, repeat, lead_days))
}

pub fn query_reminders(conn: &Connection) -> Result<Vec<Reminder>, String> {
    let mut stmt = conn
        .prepare(
            "SELECT id, title, note, due_at, repeat, lead_days, done, done_at, ref_kind, ref_id, created_at, updated_at
             FROM reminders
             ORDER BY done ASC, due_at ASC, id DESC",
        )
        .map_err(|e| e.to_string())?;
    let rows = stmt
        .query_map([], map_reminder)
        .map_err(|e| e.to_string())?;
    rows.collect::<Result<Vec<_>, _>>().map_err(|e| e.to_string())
}

pub fn get_reminder_by_id(conn: &Connection, id: i64) -> Result<Reminder, String> {
    conn.query_row(
        "SELECT id, title, note, due_at, repeat, lead_days, done, done_at, ref_kind, ref_id, created_at, updated_at
         FROM reminders WHERE id = ?1",
        [id],
        map_reminder,
    )
    .map_err(|e| e.to_string())
}

pub fn create_reminder(conn: &Connection, input: &ReminderInput) -> Result<Reminder, String> {
    let (title, note, due_at, repeat, lead_days) = validate_reminder_input(input)?;
    conn.execute(
        "INSERT INTO reminders (title, note, due_at, repeat, lead_days, done, ref_kind, ref_id)
         VALUES (?1, ?2, ?3, ?4, ?5, 0, ?6, ?7)",
        params![
            title,
            note,
            due_at,
            repeat,
            lead_days,
            normalize_optional(input.ref_kind.as_deref()),
            input.ref_id
        ],
    )
    .map_err(|e| e.to_string())?;
    let id = conn.last_insert_rowid();
    get_reminder_by_id(conn, id)
}

pub fn update_reminder(
    conn: &Connection,
    id: i64,
    input: &ReminderInput,
) -> Result<Reminder, String> {
    let (title, note, due_at, repeat, lead_days) = validate_reminder_input(input)?;
    let changed = conn
        .execute(
            "UPDATE reminders
             SET title = ?1, note = ?2, due_at = ?3, repeat = ?4, lead_days = ?5,
                 ref_kind = ?6, ref_id = ?7, updated_at = CURRENT_TIMESTAMP
             WHERE id = ?8",
            params![
                title,
                note,
                due_at,
                repeat,
                lead_days,
                normalize_optional(input.ref_kind.as_deref()),
                input.ref_id,
                id
            ],
        )
        .map_err(|e| e.to_string())?;
    if changed == 0 {
        return Err("提醒不存在".to_string());
    }
    get_reminder_by_id(conn, id)
}

pub fn delete_reminder(conn: &Connection, id: i64) -> Result<(), String> {
    let changed = conn
        .execute("DELETE FROM reminders WHERE id = ?1", [id])
        .map_err(|e| e.to_string())?;
    if changed == 0 {
        return Err("提醒不存在".to_string());
    }
    Ok(())
}

pub fn complete_reminder(conn: &Connection, id: i64, today: NaiveDate) -> Result<Reminder, String> {
    let item = get_reminder_by_id(conn, id)?;
    let today_str = today.format("%Y-%m-%d").to_string();
    if item.repeat == "none" {
        conn.execute(
            "UPDATE reminders SET done = 1, done_at = ?1, updated_at = CURRENT_TIMESTAMP WHERE id = ?2",
            params![today_str, id],
        )
        .map_err(|e| e.to_string())?;
    } else {
        let mut next = shift_day(&item.due_at, &item.repeat)?;
        for _ in 0..1000 {
            if next > today_str {
                break;
            }
            next = shift_day(&next, &item.repeat)?;
        }
        conn.execute(
            "UPDATE reminders SET due_at = ?1, done = 0, done_at = NULL, updated_at = CURRENT_TIMESTAMP WHERE id = ?2",
            params![next, id],
        )
        .map_err(|e| e.to_string())?;
    }
    get_reminder_by_id(conn, id)
}

// ─── 费用与续费聚合 ────────────────────────────────────────────────

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct RenewalItem {
    pub kind: String,
    pub id: i64,
    pub name: String,
    pub subtitle: Option<String>,
    pub date: String,
    pub days: i64,
    pub billing_amount: Option<f64>,
    pub billing_currency: String,
    pub billing_cycle: String,
    pub fixed_expiry: bool,
}

#[derive(Debug, Serialize, Deserialize, Clone, Default)]
pub struct SpendCurrencyTotals {
    pub monthly: f64,
    pub yearly: f64,
    pub once: f64,
    pub count: usize,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct SpendSummary {
    pub cny: SpendCurrencyTotals,
    pub usd: SpendCurrencyTotals,
    pub unpriced: usize,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct RenewalsSummary {
    pub timeline: Vec<RenewalItem>,
    pub spend: SpendSummary,
}

fn round2(v: f64) -> f64 {
    (v * 100.0).round() / 100.0
}

fn accumulate_spend(
    summary: &mut SpendSummary,
    amount: Option<f64>,
    currency: &str,
    cycle: &str,
) {
    let Some(amt) = amount.filter(|a| a.is_finite() && *a >= 0.0) else {
        summary.unpriced += 1;
        return;
    };
    let bucket = if currency == "CNY" {
        &mut summary.cny
    } else {
        &mut summary.usd
    };
    bucket.count += 1;
    match cycle {
        "month" => {
            bucket.monthly = round2(bucket.monthly + amt);
            bucket.yearly = round2(bucket.yearly + amt * 12.0);
        }
        "year" => {
            bucket.monthly = round2(bucket.monthly + amt / 12.0);
            bucket.yearly = round2(bucket.yearly + amt);
        }
        "once" => {
            bucket.once = round2(bucket.once + amt);
        }
        _ => {}
    }
}

/// 首页和助手沿用原来的近期窗口，避免长期逾期挤占首页或进入模型上下文。
pub fn get_renewals_summary(
    conn: &Connection,
    within_days: i64,
    today: NaiveDate,
) -> Result<RenewalsSummary, String> {
    query_renewals(conn, -30, within_days, today)
}

/// 费用与续费页只限制未来日期，不截断逾期记录。
pub fn get_renewals_page_summary(
    conn: &Connection,
    within_days: i64,
    today: NaiveDate,
) -> Result<RenewalsSummary, String> {
    query_renewals(conn, i64::MIN, within_days, today)
}

fn query_renewals(
    conn: &Connection,
    from_days: i64,
    within_days: i64,
    today: NaiveDate,
) -> Result<RenewalsSummary, String> {
    let mut timeline: Vec<RenewalItem> = Vec::new();
    let mut spend = SpendSummary {
        cny: SpendCurrencyTotals::default(),
        usd: SpendCurrencyTotals::default(),
        unpriced: 0,
    };

    let push_if_window = |timeline: &mut Vec<RenewalItem>,
                          kind: &str,
                          id: i64,
                          name: String,
                          subtitle: Option<String>,
                          date_opt: Option<String>,
                          amount: Option<f64>,
                          currency: String,
                          cycle: String,
                          fixed_expiry: bool| {
        let Some(day) = date_opt.filter(|d| !d.trim().is_empty()) else {
            return;
        };
        let Some(days) = days_until(&day, today) else {
            return;
        };
        if (from_days..=within_days).contains(&days) {
            timeline.push(RenewalItem {
                kind: kind.to_string(),
                id,
                name,
                subtitle,
                date: day,
                days,
                billing_amount: amount,
                billing_currency: currency,
                billing_cycle: cycle,
                fixed_expiry,
            });
        }
    };

    // 1. 服务器
    {
        let mut stmt = conn
            .prepare(
                "SELECT id, name, host, billing_amount, billing_currency, billing_cycle, expires_at FROM servers",
            )
            .map_err(|e| e.to_string())?;
        let rows = stmt
            .query_map([], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, Option<f64>>(3)?,
                    row.get::<_, Option<String>>(4)?,
                    row.get::<_, Option<String>>(5)?,
                    row.get::<_, Option<String>>(6)?,
                ))
            })
            .map_err(|e| e.to_string())?;
        for r in rows {
            let (id, name, host, amt, cur, cyc, exp) = r.map_err(|e| e.to_string())?;
            let currency = normalize_currency(cur.as_deref(), "USD");
            let cycle = normalize_cycle(cyc.as_deref(), "month");
            accumulate_spend(&mut spend, amt, &currency, &cycle);
            push_if_window(
                &mut timeline,
                "server",
                id,
                name,
                Some(host),
                exp,
                amt,
                currency,
                cycle,
                false,
            );
        }
    }

    // 2. 域名
    {
        let mut stmt = conn
            .prepare(
                "SELECT id, name, registrar, billing_amount, billing_currency, billing_cycle, expires_at FROM domains",
            )
            .map_err(|e| e.to_string())?;
        let rows = stmt
            .query_map([], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, Option<String>>(2)?,
                    row.get::<_, Option<f64>>(3)?,
                    row.get::<_, Option<String>>(4)?,
                    row.get::<_, Option<String>>(5)?,
                    row.get::<_, Option<String>>(6)?,
                ))
            })
            .map_err(|e| e.to_string())?;
        for r in rows {
            let (id, name, registrar, amt, cur, cyc, exp) = r.map_err(|e| e.to_string())?;
            let currency = normalize_currency(cur.as_deref(), "USD");
            let cycle = normalize_cycle(cyc.as_deref(), "year");
            accumulate_spend(&mut spend, amt, &currency, &cycle);
            push_if_window(
                &mut timeline,
                "domain",
                id,
                name,
                registrar,
                exp,
                amt,
                currency,
                cycle,
                false,
            );
        }
    }

    // 3. AI 订阅
    {
        let mut stmt = conn
            .prepare(
                "SELECT id, name, provider, plan, billing_amount, billing_currency, billing_cycle, renews_at FROM ai_subscriptions",
            )
            .map_err(|e| e.to_string())?;
        let rows = stmt
            .query_map([], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, Option<String>>(3)?,
                    row.get::<_, Option<f64>>(4)?,
                    row.get::<_, Option<String>>(5)?,
                    row.get::<_, Option<String>>(6)?,
                    row.get::<_, Option<String>>(7)?,
                ))
            })
            .map_err(|e| e.to_string())?;
        for r in rows {
            let (id, name, provider, plan, amt, cur, cyc, renews) = r.map_err(|e| e.to_string())?;
            let currency = normalize_currency(cur.as_deref(), "USD");
            let cycle = normalize_cycle(cyc.as_deref(), "month");
            accumulate_spend(&mut spend, amt, &currency, &cycle);
            let sub = match plan.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                Some(p) => Some(format!("{} · {}", provider, p)),
                None => Some(provider),
            };
            push_if_window(
                &mut timeline,
                "ai_subscription",
                id,
                name,
                sub,
                renews,
                amt,
                currency,
                cycle,
                false,
            );
        }
    }

    // 4. U 卡与支付卡
    {
        let mut stmt = conn
            .prepare(
                "SELECT id, name, issuer, last4, billing_amount, billing_currency, billing_cycle, expires_at FROM payment_cards",
            )
            .map_err(|e| e.to_string())?;
        let rows = stmt
            .query_map([], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, Option<String>>(2)?,
                    row.get::<_, Option<String>>(3)?,
                    row.get::<_, Option<f64>>(4)?,
                    row.get::<_, Option<String>>(5)?,
                    row.get::<_, Option<String>>(6)?,
                    row.get::<_, Option<String>>(7)?,
                ))
            })
            .map_err(|e| e.to_string())?;
        for r in rows {
            let (id, name, issuer, last4, amt, cur, cyc, exp) = r.map_err(|e| e.to_string())?;
            let currency = normalize_currency(cur.as_deref(), "USD");
            let cycle = normalize_cycle(cyc.as_deref(), "year");
            accumulate_spend(&mut spend, amt, &currency, &cycle);
            let sub = match (
                issuer.as_deref().map(str::trim).filter(|s| !s.is_empty()),
                last4.as_deref().map(str::trim).filter(|s| !s.is_empty()),
            ) {
                (Some(i), Some(l)) => Some(format!("{} · •••• {}", i, l)),
                (Some(i), None) => Some(i.to_string()),
                (None, Some(l)) => Some(format!("•••• {}", l)),
                _ => None,
            };
            push_if_window(
                &mut timeline,
                "payment_card",
                id,
                name,
                sub,
                exp,
                amt,
                currency,
                cycle,
                true,
            );
        }
    }

    timeline.sort_by(|a, b| a.date.cmp(&b.date).then_with(|| a.name.cmp(&b.name)));
    Ok(RenewalsSummary { timeline, spend })
}

pub fn advance_renewal(conn: &Connection, kind: &str, id: i64) -> Result<String, String> {
    let (table, col) = match kind {
        "server" => ("servers", "expires_at"),
        "domain" => ("domains", "expires_at"),
        "ai_subscription" => ("ai_subscriptions", "renews_at"),
        _ => return Err("不支持顺延该类型的到期日".to_string()),
    };

    let tx = conn.unchecked_transaction().map_err(|e| e.to_string())?;
    let (current_date, cycle, anchor): (Option<String>, Option<String>, Option<u32>) = tx
        .query_row(
            &format!(
                "SELECT {col}, billing_cycle, renewal_anchor_day FROM {table} WHERE id = ?1"
            ),
            [id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "目标资产不存在".to_string())?;

    let date_str = current_date
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "该资产尚未设置到期或续费日期".to_string())?;

    let months = match cycle.as_deref().map(str::trim) {
        Some("month") => 1,
        Some("year") => 12,
        _ => return Err("一次性费用无法按周期顺延".to_string()),
    };

    let date = NaiveDate::parse_from_str(&date_str, "%Y-%m-%d")
        .map_err(|_| format!("无效日期：{}", date_str))?;
    let anchor_day = anchor.filter(|d| (1..=31).contains(d)).unwrap_or(date.day());
    let shifted = add_months_clamped(date, months, anchor_day);
    let next = shifted.format("%Y-%m-%d").to_string();
    let changed = tx
        .execute(
            &format!("UPDATE {table} SET {col} = ?1, updated_at = CURRENT_TIMESTAMP WHERE id = ?2"),
            params![next, id],
        )
        .map_err(|e| e.to_string())?;
    if changed != 1 {
        return Err("顺延失败：到期日期未写入".to_string());
    }
    // 日期变化已触发旧锚点清理。仅短月截断时需要另存原定日，连续平年也逐次补写。
    let expected_anchor = (shifted.day() < anchor_day).then_some(anchor_day);
    if let Some(day) = expected_anchor {
        let changed = tx
            .execute(
                &format!("UPDATE {table} SET renewal_anchor_day = ?1 WHERE id = ?2"),
                params![day, id],
            )
            .map_err(|e| e.to_string())?;
        if changed != 1 {
            return Err("顺延失败：原定日未写入".to_string());
        }
    }
    // 影响行数不包含触发器内部更新，提交前还要核对原定日是否正确复位。
    let saved: Option<(Option<String>, Option<u32>)> = tx
        .query_row(
            &format!("SELECT {col}, renewal_anchor_day FROM {table} WHERE id = ?1"),
            [id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .map_err(|e| format!("顺延失败：无法核对写入结果：{e}"))?;
    let (saved_date, saved_anchor) = saved.ok_or("顺延失败：目标资产已不存在")?;
    if saved_date.as_deref() != Some(next.as_str()) || saved_anchor != expected_anchor {
        return Err("顺延失败：到期日期或原定日与预期不符".to_string());
    }
    tx.commit().map_err(|e| e.to_string())?;
    Ok(next)
}

// ─── 全局首页概览 ──────────────────────────────────────────────────

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct WorkspaceOverview {
    pub google_accounts_count: usize,
    pub payment_cards_count: usize,
    pub ai_subscriptions_count: usize,
    pub servers_count: usize,
    pub servers_online_count: usize,
    pub domains_count: usize,
    pub pending_reminders_count: usize,
    pub upcoming_renewals: Vec<RenewalItem>,
    pub due_reminders: Vec<Reminder>,
    pub spend: SpendSummary,
}

fn count_table(conn: &Connection, sql: &str) -> Result<usize, String> {
    conn.query_row(sql, [], |row| row.get::<_, i64>(0))
        .map(|v| v.max(0) as usize)
        .map_err(|e| e.to_string())
}

pub fn get_workspace_overview(
    conn: &Connection,
    today: NaiveDate,
) -> Result<WorkspaceOverview, String> {
    let google_accounts_count = count_table(
        conn,
        "SELECT COUNT(*) FROM accounts WHERE deleted_at IS NULL",
    )?;
    let payment_cards_count = count_table(conn, "SELECT COUNT(*) FROM payment_cards")?;
    let ai_subscriptions_count = count_table(conn, "SELECT COUNT(*) FROM ai_subscriptions")?;
    let servers_count = count_table(conn, "SELECT COUNT(*) FROM servers")?;
    let servers_online_count = count_table(
        conn,
        "SELECT COUNT(*) FROM servers WHERE status = 'online'",
    )?;
    let domains_count = count_table(conn, "SELECT COUNT(*) FROM domains")?;
    let pending_reminders_count =
        count_table(conn, "SELECT COUNT(*) FROM reminders WHERE done = 0")?;

    let renewals = get_renewals_summary(conn, 90, today)?;
    let reminders = query_reminders(conn)?;
    let due_reminders: Vec<Reminder> = reminders
        .into_iter()
        .filter(|r| !r.done)
        .filter(|r| {
            days_until(&r.due_at, today)
                .map(|d| d <= r.lead_days.max(30))
                .unwrap_or(false)
        })
        .take(6)
        .collect();

    Ok(WorkspaceOverview {
        google_accounts_count,
        payment_cards_count,
        ai_subscriptions_count,
        servers_count,
        servers_online_count,
        domains_count,
        pending_reminders_count,
        upcoming_renewals: renewals.timeline.into_iter().take(6).collect(),
        due_reminders,
        spend: renewals.spend,
    })
}

// ─── 谷歌账号自定义分类 (account_categories) ──────────────────────

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct AccountCategory {
    pub id: i64,
    pub name: String,
    pub color: Option<String>,
    pub sort_order: i64,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct AccountCategoryInput {
    pub name: String,
    #[serde(default)]
    pub color: Option<String>,
    #[serde(default)]
    pub sort_order: Option<i64>,
}

pub(crate) const ALLOWED_CATEGORY_COLORS: &[&str] = &[
    "blue", "emerald", "amber", "rose", "violet", "cyan", "orange", "slate",
];

pub(crate) fn validate_account_category_name(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("分类名称不能为空".to_string());
    }
    if trimmed.chars().count() > 40 {
        return Err("分类名称不能超过 40 个字符".to_string());
    }
    if trimmed
        .chars()
        .any(|c| c.is_control() || matches!(c, ',' | '，' | ';' | '；'))
    {
        return Err("分类名称不能包含控制字符、逗号或分号".to_string());
    }
    if matches!(trimmed, "全部" | "未分类") || trimmed.eq_ignore_ascii_case("__uncategorized__") {
        return Err("分类名称不能与系统保留项重名".to_string());
    }
    Ok(trimmed.to_string())
}

pub(crate) fn normalize_category_color(raw: Option<&str>) -> Option<String> {
    let key = raw?.trim().to_ascii_lowercase();
    ALLOWED_CATEGORY_COLORS
        .iter()
        .find(|&&c| c == key)
        .map(|s| (*s).to_string())
}

const GROUP_NAME_SEPARATORS: [char; 5] = ['\n', ',', '，', ';', '；'];

/// 按自定义分类规则拆分账号 `group_name`：
/// - 含显式分隔符（换行/中英文逗号/中英文分号）时按分隔符拆分；
/// - 否则若整体匹配任意已知自定义分类（忽略大小写），保留为完整单项（不拆内部空格）；
/// - 否则兼容旧版按空白字符拆分。
pub fn split_group_name_values(
    raw: &str,
    known_categories_lower: &HashSet<String>,
) -> Vec<String> {
    let normalized = raw.replace("\r\n", "\n").replace('\r', "\n");
    let trimmed = normalized.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }

    let raw_items: Vec<String> = if trimmed.contains(GROUP_NAME_SEPARATORS) {
        trimmed
            .split(GROUP_NAME_SEPARATORS)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .collect()
    } else if known_categories_lower.contains(&trimmed.to_lowercase()) {
        vec![trimmed.to_string()]
    } else {
        trimmed
            .split_whitespace()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .collect()
    };

    let mut out = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for item in raw_items {
        if seen.insert(item.to_lowercase()) {
            out.push(item);
        }
    }
    out
}

/// 将账号 `group_name` 中匹配的分类重命名或移除，支持带空格的自定义分类名与多行标签。
/// 仅当确实命中 `old_name`（大小写不敏感）时返回 `Some(updated)`；未命中则返回 `None`，避免误改无关账号。
fn rewrite_account_group_name(
    raw: &str,
    old_name: &str,
    new_name: Option<&str>,
    known_categories_lower: &HashSet<String>,
) -> Option<Option<String>> {
    let normalized = raw.replace("\r\n", "\n").replace('\r', "\n");
    let trimmed = normalized.trim();
    if trimmed.is_empty() {
        return None;
    }

    let old_lower = old_name.to_lowercase();
    let items: Vec<String> = if trimmed.contains(GROUP_NAME_SEPARATORS) {
        trimmed
            .split(GROUP_NAME_SEPARATORS)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .collect()
    } else {
        let trimmed_lower = trimmed.to_lowercase();
        if trimmed_lower == old_lower || known_categories_lower.contains(&trimmed_lower) {
            vec![trimmed.to_string()]
        } else {
            trimmed
                .split_whitespace()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .collect()
        }
    };

    let mut matched = false;
    let mut out: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for item in items {
        let candidate = if item.to_lowercase() == old_lower {
            matched = true;
            match new_name {
                Some(replacement) => replacement.to_string(),
                None => continue,
            }
        } else {
            item
        };
        if seen.insert(candidate.to_lowercase()) {
            out.push(candidate);
        }
    }

    if !matched {
        return None;
    }

    if out.is_empty() {
        Some(None)
    } else {
        Some(Some(out.join("\n")))
    }
}

pub(crate) fn load_known_category_names_lower(conn: &Connection) -> Result<HashSet<String>, String> {
    let mut stmt = conn
        .prepare("SELECT name FROM account_categories")
        .map_err(|e| e.to_string())?;
    let rows = stmt
        .query_map([], |row| row.get::<_, String>(0))
        .map_err(|e| e.to_string())?;
    let mut set = HashSet::new();
    for row in rows {
        set.insert(row.map_err(|e| e.to_string())?.to_lowercase());
    }
    Ok(set)
}

pub fn query_account_categories(conn: &Connection) -> Result<Vec<AccountCategory>, String> {
    let mut stmt = conn
        .prepare(
            "SELECT id, name, color, sort_order, created_at, updated_at
             FROM account_categories
             ORDER BY sort_order ASC, id ASC",
        )
        .map_err(|e| e.to_string())?;
    let rows = stmt
        .query_map([], |row| {
            Ok(AccountCategory {
                id: row.get(0)?,
                name: row.get(1)?,
                color: row.get(2)?,
                sort_order: row.get(3)?,
                created_at: row.get(4)?,
                updated_at: row.get(5)?,
            })
        })
        .map_err(|e| e.to_string())?;
    rows.collect::<Result<Vec<_>, _>>()
        .map_err(|e| e.to_string())
}

pub(crate) fn get_account_category_by_id(conn: &Connection, id: i64) -> Result<AccountCategory, String> {
    conn.query_row(
        "SELECT id, name, color, sort_order, created_at, updated_at
         FROM account_categories
         WHERE id = ?1",
        [id],
        |row| {
            Ok(AccountCategory {
                id: row.get(0)?,
                name: row.get(1)?,
                color: row.get(2)?,
                sort_order: row.get(3)?,
                created_at: row.get(4)?,
                updated_at: row.get(5)?,
            })
        },
    )
    .map_err(|_| "分类不存在".to_string())
}

pub fn create_account_category(
    conn: &Connection,
    input: &AccountCategoryInput,
) -> Result<AccountCategory, String> {
    let name = validate_account_category_name(&input.name)?;
    if find_account_category_by_name_ci(conn, &name)?.is_some() {
        return Err(format!("分类「{}」已存在", name));
    }
    let color = normalize_category_color(input.color.as_deref()).or_else(|| Some("blue".to_string()));
    let next_order: i64 = input.sort_order.unwrap_or_else(|| {
        conn.query_row(
            "SELECT COALESCE(MAX(sort_order), -1) + 1 FROM account_categories",
            [],
            |r| r.get(0),
        )
        .unwrap_or(0)
    });

    conn.execute(
        "INSERT INTO account_categories (name, color, sort_order) VALUES (?1, ?2, ?3)",
        params![name, color, next_order],
    )
    .map_err(|e| {
        if e.to_string().contains("UNIQUE") {
            format!("分类「{}」已存在", name)
        } else {
            format!("创建分类失败: {}", e)
        }
    })?;

    get_account_category_by_id(conn, conn.last_insert_rowid())
}

pub(crate) fn find_account_category_by_name_ci(
    conn: &Connection,
    name: &str,
) -> Result<Option<AccountCategory>, String> {
    let target_lower = name.trim().to_lowercase();
    if target_lower.is_empty() {
        return Ok(None);
    }
    let categories = query_account_categories(conn)?;
    Ok(categories
        .into_iter()
        .find(|cat| cat.name.to_lowercase() == target_lower))
}

pub(crate) fn update_account_category_in_tx(
    tx: &Connection,
    id: i64,
    input: &AccountCategoryInput,
) -> Result<AccountCategory, String> {
    let existing = get_account_category_by_id(tx, id)?;
    let new_name = validate_account_category_name(&input.name)?;
    if new_name != existing.name {
        if let Some(conflict) = find_account_category_by_name_ci(tx, &new_name)? {
            if conflict.id != id {
                return Err(format!("分类「{}」已存在", new_name));
            }
        }
    }
    let color = if input.color.is_some() {
        normalize_category_color(input.color.as_deref())
    } else {
        existing.color.clone()
    };
    let sort_order = input.sort_order.unwrap_or(existing.sort_order);

    // 先读取变更前全部已知分类名，确保重命名/同步阶段不会把其他含空格分类拆碎
    let known_categories_lower = load_known_category_names_lower(tx)?;

    tx.execute(
        "UPDATE account_categories
         SET name = ?1, color = ?2, sort_order = ?3, updated_at = CURRENT_TIMESTAMP
         WHERE id = ?4",
        params![new_name, color, sort_order, id],
    )
    .map_err(|e| {
        if e.to_string().contains("UNIQUE") {
            format!("分类「{}」已存在", new_name)
        } else {
            format!("更新分类失败: {}", e)
        }
    })?;

    if existing.name != new_name {
        let affected: Vec<(i64, String)> = {
            let mut stmt = tx
                .prepare(
                    "SELECT id, group_name FROM accounts WHERE group_name IS NOT NULL AND TRIM(group_name) != ''",
                )
                .map_err(|e| e.to_string())?;
            let rows = stmt
                .query_map([], |row| Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?)))
                .map_err(|e| e.to_string())?;
            rows.collect::<Result<Vec<_>, _>>()
                .map_err(|e| e.to_string())?
        };
        for (acc_id, raw_group) in affected {
            if let Some(updated) = rewrite_account_group_name(
                &raw_group,
                &existing.name,
                Some(&new_name),
                &known_categories_lower,
            ) {
                if updated.as_deref() != Some(raw_group.as_str()) {
                    tx.execute(
                        "UPDATE accounts SET group_name = ?1, updated_at = CURRENT_TIMESTAMP WHERE id = ?2",
                        params![updated, acc_id],
                    )
                    .map_err(|e| e.to_string())?;
                }
            }
        }
    }

    get_account_category_by_id(tx, id)
}

pub(crate) fn update_account_category_patch_in_tx(
    tx: &Connection,
    id: i64,
    name: Option<&str>,
    color_update: Option<Option<&str>>,
    sort_order: Option<i64>,
    record_history: bool,
) -> Result<AccountCategory, String> {
    let existing = get_account_category_by_id(tx, id)?;
    let new_name = match name {
        Some(raw) => validate_account_category_name(raw)?,
        None => existing.name.clone(),
    };
    if new_name != existing.name {
        if let Some(conflict) = find_account_category_by_name_ci(tx, &new_name)? {
            if conflict.id != id {
                return Err(format!("分类「{}」已存在", new_name));
            }
        }
    }
    let color = match color_update {
        None => existing.color.clone(),
        Some(None) => None,
        Some(Some(raw)) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                None
            } else {
                Some(normalize_category_color(Some(trimmed)).ok_or_else(|| {
                    format!(
                        "不支持的颜色：{}，可选值：{}",
                        trimmed,
                        ALLOWED_CATEGORY_COLORS.join(" / ")
                    )
                })?)
            }
        }
    };
    let next_sort_order = sort_order.unwrap_or(existing.sort_order);

    // 先读取变更前全部已知分类名，确保重命名/同步阶段不会把其他含空格分类拆碎
    let known_categories_lower = load_known_category_names_lower(tx)?;

    tx.execute(
        "UPDATE account_categories
         SET name = ?1, color = ?2, sort_order = ?3, updated_at = CURRENT_TIMESTAMP
         WHERE id = ?4",
        params![new_name, color, next_sort_order, id],
    )
    .map_err(|e| {
        if e.to_string().contains("UNIQUE") {
            format!("分类「{}」已存在", new_name)
        } else {
            format!("更新分类失败: {}", e)
        }
    })?;

    if existing.name != new_name {
        let affected: Vec<(i64, String)> = {
            let mut stmt = tx
                .prepare(
                    "SELECT id, group_name FROM accounts
                     WHERE deleted_at IS NULL
                       AND group_name IS NOT NULL
                       AND TRIM(group_name) != ''",
                )
                .map_err(|e| e.to_string())?;
            let rows = stmt
                .query_map([], |row| Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?)))
                .map_err(|e| e.to_string())?;
            rows.collect::<Result<Vec<_>, _>>()
                .map_err(|e| e.to_string())?
        };
        for (acc_id, raw_group) in affected {
            if let Some(updated) = rewrite_account_group_name(
                &raw_group,
                &existing.name,
                Some(&new_name),
                &known_categories_lower,
            ) {
                if updated.as_deref() != Some(raw_group.as_str()) {
                    tx.execute(
                        "UPDATE accounts SET group_name = ?1, updated_at = CURRENT_TIMESTAMP
                         WHERE id = ?2 AND deleted_at IS NULL",
                        params![updated, acc_id],
                    )
                    .map_err(|e| e.to_string())?;
                    if record_history {
                        tx.execute(
                            "INSERT INTO account_history (account_id, field_name, old_value, new_value)
                             VALUES (?1, 'group_name', ?2, ?3)",
                            params![acc_id, raw_group, updated],
                        )
                        .map_err(|e| e.to_string())?;
                    }
                }
            }
        }
    }

    get_account_category_by_id(tx, id)
}

pub fn update_account_category(
    conn: &Connection,
    id: i64,
    input: &AccountCategoryInput,
) -> Result<AccountCategory, String> {
    let tx = conn
        .unchecked_transaction()
        .map_err(|e| format!("开启事务失败: {}", e))?;
    let updated = update_account_category_in_tx(&tx, id, input)?;
    tx.commit().map_err(|e| format!("提交事务失败: {}", e))?;
    Ok(updated)
}

pub(crate) fn delete_account_category_in_tx_with_options(
    tx: &Connection,
    id: i64,
    active_only: bool,
    record_history: bool,
) -> Result<(), String> {
    let existing = get_account_category_by_id(tx, id)?;

    // 先读取删除前全部已知分类名，避免误拆其他含空格分类
    let known_categories_lower = load_known_category_names_lower(tx)?;

    tx.execute("DELETE FROM account_categories WHERE id = ?1", [id])
        .map_err(|e| e.to_string())?;

    let select_sql = if active_only {
        "SELECT id, group_name FROM accounts WHERE deleted_at IS NULL AND group_name IS NOT NULL AND TRIM(group_name) != ''"
    } else {
        "SELECT id, group_name FROM accounts WHERE group_name IS NOT NULL AND TRIM(group_name) != ''"
    };
    let update_sql = if active_only {
        "UPDATE accounts SET group_name = ?1, updated_at = CURRENT_TIMESTAMP WHERE id = ?2 AND deleted_at IS NULL"
    } else {
        "UPDATE accounts SET group_name = ?1, updated_at = CURRENT_TIMESTAMP WHERE id = ?2"
    };

    let affected: Vec<(i64, String)> = {
        let mut stmt = tx.prepare(select_sql).map_err(|e| e.to_string())?;
        let rows = stmt
            .query_map([], |row| Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?)))
            .map_err(|e| e.to_string())?;
        rows.collect::<Result<Vec<_>, _>>()
            .map_err(|e| e.to_string())?
    };

    for (acc_id, raw_group) in affected {
        if let Some(updated) =
            rewrite_account_group_name(&raw_group, &existing.name, None, &known_categories_lower)
        {
            if updated.as_deref() != Some(raw_group.as_str()) {
                tx.execute(update_sql, params![updated, acc_id])
                    .map_err(|e| e.to_string())?;
                if record_history {
                    tx.execute(
                        "INSERT INTO account_history (account_id, field_name, old_value, new_value)
                         VALUES (?1, 'group_name', ?2, ?3)",
                        params![acc_id, raw_group, updated],
                    )
                    .map_err(|e| e.to_string())?;
                }
            }
        }
    }

    Ok(())
}

pub(crate) fn delete_account_category_in_tx(tx: &Connection, id: i64) -> Result<(), String> {
    delete_account_category_in_tx_with_options(tx, id, false, false)
}

pub fn delete_account_category(conn: &Connection, id: i64) -> Result<(), String> {
    let tx = conn
        .unchecked_transaction()
        .map_err(|e| format!("开启事务失败: {}", e))?;
    delete_account_category_in_tx(&tx, id)?;
    tx.commit().map_err(|e| format!("提交事务失败: {}", e))?;
    Ok(())
}

// ─── U 卡与支付卡 (payment_cards) ─────────────────────────────────

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct PaymentCard {
    pub id: i64,
    pub name: String,
    pub issuer: Option<String>,
    pub bank_code: Option<String>,
    pub network: Option<String>,
    pub funding: Option<String>,
    pub form_factor: Option<String>,
    pub region: Option<String>,
    pub region_group: String,
    pub last4: Option<String>,
    pub expiry_month: Option<String>,
    pub card_number: Option<String>,
    pub cvv: Option<String>,
    pub cardholder: Option<String>,
    pub billing_address: Option<String>,
    pub billing_amount: Option<f64>,
    pub billing_currency: String,
    pub billing_cycle: String,
    pub expires_at: Option<String>,
    pub tags: Option<String>,
    pub notes: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct PaymentCardInput {
    pub name: String,
    #[serde(default)]
    pub issuer: Option<String>,
    #[serde(default)]
    pub bank_code: Option<String>,
    #[serde(default)]
    pub network: Option<String>,
    #[serde(default)]
    pub funding: Option<String>,
    #[serde(default)]
    pub form_factor: Option<String>,
    #[serde(default)]
    pub region: Option<String>,
    #[serde(default)]
    pub region_group: Option<String>,
    #[serde(default)]
    pub last4: Option<String>,
    #[serde(default)]
    pub expiry_month: Option<String>,
    #[serde(default)]
    pub card_number: Option<String>,
    #[serde(default)]
    pub cvv: Option<String>,
    #[serde(default)]
    pub cardholder: Option<String>,
    #[serde(default)]
    pub billing_address: Option<String>,
    #[serde(default)]
    pub billing_amount: Option<f64>,
    #[serde(default)]
    pub billing_currency: Option<String>,
    #[serde(default)]
    pub billing_cycle: Option<String>,
    #[serde(default)]
    pub expires_at: Option<String>,
    #[serde(default)]
    pub tags: Option<String>,
    #[serde(default)]
    pub notes: Option<String>,
}

fn map_payment_card(row: &Row) -> rusqlite::Result<PaymentCard> {
    Ok(PaymentCard {
        id: row.get("id")?,
        name: row.get("name")?,
        issuer: row.get("issuer")?,
        bank_code: row.get("bank_code")?,
        network: row.get("network")?,
        funding: row.get("funding")?,
        form_factor: row.get("form_factor")?,
        region: row.get("region")?,
        region_group: row
            .get::<_, Option<String>>("region_group")?
            .unwrap_or_else(|| "unknown".to_string()),
        last4: row.get("last4")?,
        expiry_month: row.get("expiry_month")?,
        card_number: row.get("card_number")?,
        cvv: row.get("cvv")?,
        cardholder: row.get("cardholder")?,
        billing_address: row.get("billing_address")?,
        billing_amount: row.get("billing_amount")?,
        billing_currency: row
            .get::<_, Option<String>>("billing_currency")?
            .unwrap_or_else(|| "USD".to_string()),
        billing_cycle: row
            .get::<_, Option<String>>("billing_cycle")?
            .unwrap_or_else(|| "year".to_string()),
        expires_at: row.get("expires_at")?,
        tags: row.get("tags")?,
        notes: row.get("notes")?,
        created_at: row.get("created_at")?,
        updated_at: row.get("updated_at")?,
    })
}

fn derive_last4(last4: Option<&str>, card_number: Option<&str>) -> Option<String> {
    if let Some(explicit) = normalize_optional(last4) {
        let digits: String = explicit.chars().filter(|c| c.is_ascii_digit()).collect();
        if digits.len() >= 4 {
            return Some(digits[digits.len() - 4..].to_string());
        }
        return Some(explicit);
    }
    let digits: String = card_number
        .unwrap_or("")
        .chars()
        .filter(|c| c.is_ascii_digit())
        .collect();
    if digits.len() >= 4 {
        Some(digits[digits.len() - 4..].to_string())
    } else {
        None
    }
}

fn normalize_region_group(value: Option<&str>) -> String {
    match value.map(|s| s.trim().to_ascii_lowercase()).as_deref() {
        Some("mainland") | Some("hmt") | Some("overseas") | Some("global") => {
            value.unwrap().trim().to_ascii_lowercase()
        }
        _ => "unknown".to_string(),
    }
}

fn normalize_billing_amount(value: Option<f64>) -> Result<Option<f64>, String> {
    match value {
        None => Ok(None),
        Some(v) => {
            if !v.is_finite() || v < 0.0 || v > 1e9 {
                return Err("费用金额必须是非负有限数字".to_string());
            }
            Ok(Some((v * 100.0).round() / 100.0))
        }
    }
}

const PAYMENT_CARD_COLUMNS: &str = "id, name, issuer, bank_code, network, funding, form_factor, region, region_group, last4, expiry_month, card_number, cvv, cardholder, billing_address, billing_amount, billing_currency, billing_cycle, expires_at, tags, notes, created_at, updated_at";

pub fn query_payment_cards(conn: &Connection) -> Result<Vec<PaymentCard>, String> {
    let mut stmt = conn
        .prepare(&format!(
            "SELECT {} FROM payment_cards ORDER BY updated_at DESC, id DESC",
            PAYMENT_CARD_COLUMNS
        ))
        .map_err(|e| e.to_string())?;
    let rows = stmt
        .query_map([], map_payment_card)
        .map_err(|e| e.to_string())?;
    rows.collect::<Result<Vec<_>, _>>().map_err(|e| e.to_string())
}

pub fn get_payment_card_by_id(conn: &Connection, id: i64) -> Result<PaymentCard, String> {
    conn.query_row(
        &format!(
            "SELECT {} FROM payment_cards WHERE id = ?1",
            PAYMENT_CARD_COLUMNS
        ),
        [id],
        map_payment_card,
    )
    .map_err(|e| e.to_string())
}

pub fn create_payment_card(
    conn: &Connection,
    input: &PaymentCardInput,
) -> Result<PaymentCard, String> {
    let name = input.name.trim();
    if name.is_empty() {
        return Err("卡片名称不能为空".to_string());
    }
    let billing_amount = normalize_billing_amount(input.billing_amount)?;
    let billing_currency = normalize_currency(input.billing_currency.as_deref(), "USD");
    let billing_cycle = normalize_cycle(input.billing_cycle.as_deref(), "year");
    let expires_at = normalize_optional_day(input.expires_at.as_deref())?;
    let last4 = derive_last4(input.last4.as_deref(), input.card_number.as_deref());
    let region_group = normalize_region_group(input.region_group.as_deref());

    conn.execute(
        "INSERT INTO payment_cards
         (name, issuer, bank_code, network, funding, form_factor, region, region_group,
          last4, expiry_month, card_number, cvv, cardholder, billing_address,
          billing_amount, billing_currency, billing_cycle, expires_at, tags, notes)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20)",
        params![
            name,
            normalize_optional(input.issuer.as_deref()),
            normalize_optional(input.bank_code.as_deref()),
            normalize_optional(input.network.as_deref()),
            normalize_optional(input.funding.as_deref()),
            normalize_optional(input.form_factor.as_deref()),
            normalize_optional(input.region.as_deref()),
            region_group,
            last4,
            normalize_optional(input.expiry_month.as_deref()),
            normalize_optional(input.card_number.as_deref()),
            normalize_optional(input.cvv.as_deref()),
            normalize_optional(input.cardholder.as_deref()),
            normalize_optional(input.billing_address.as_deref()),
            billing_amount,
            billing_currency,
            billing_cycle,
            expires_at,
            normalize_optional(input.tags.as_deref()),
            normalize_optional(input.notes.as_deref()),
        ],
    )
    .map_err(|e| format!("创建支付卡失败: {}", e))?;
    get_payment_card_by_id(conn, conn.last_insert_rowid())
}

pub fn update_payment_card(
    conn: &Connection,
    id: i64,
    input: &PaymentCardInput,
) -> Result<PaymentCard, String> {
    let name = input.name.trim();
    if name.is_empty() {
        return Err("卡片名称不能为空".to_string());
    }
    let billing_amount = normalize_billing_amount(input.billing_amount)?;
    let billing_currency = normalize_currency(input.billing_currency.as_deref(), "USD");
    let billing_cycle = normalize_cycle(input.billing_cycle.as_deref(), "year");
    let expires_at = normalize_optional_day(input.expires_at.as_deref())?;
    let last4 = derive_last4(input.last4.as_deref(), input.card_number.as_deref());
    let region_group = normalize_region_group(input.region_group.as_deref());

    let changed = conn
        .execute(
            "UPDATE payment_cards
             SET name = ?1, issuer = ?2, bank_code = ?3, network = ?4, funding = ?5,
                 form_factor = ?6, region = ?7, region_group = ?8, last4 = ?9, expiry_month = ?10,
                 card_number = ?11, cvv = ?12, cardholder = ?13, billing_address = ?14,
                 billing_amount = ?15, billing_currency = ?16, billing_cycle = ?17, expires_at = ?18,
                 tags = ?19, notes = ?20, updated_at = CURRENT_TIMESTAMP
             WHERE id = ?21",
            params![
                name,
                normalize_optional(input.issuer.as_deref()),
                normalize_optional(input.bank_code.as_deref()),
                normalize_optional(input.network.as_deref()),
                normalize_optional(input.funding.as_deref()),
                normalize_optional(input.form_factor.as_deref()),
                normalize_optional(input.region.as_deref()),
                region_group,
                last4,
                normalize_optional(input.expiry_month.as_deref()),
                normalize_optional(input.card_number.as_deref()),
                normalize_optional(input.cvv.as_deref()),
                normalize_optional(input.cardholder.as_deref()),
                normalize_optional(input.billing_address.as_deref()),
                billing_amount,
                billing_currency,
                billing_cycle,
                expires_at,
                normalize_optional(input.tags.as_deref()),
                normalize_optional(input.notes.as_deref()),
                id
            ],
        )
        .map_err(|e| format!("更新支付卡失败: {}", e))?;
    if changed == 0 {
        return Err("支付卡不存在".to_string());
    }
    get_payment_card_by_id(conn, id)
}

pub fn delete_payment_card(conn: &Connection, id: i64) -> Result<(), String> {
    let changed = conn
        .execute("DELETE FROM payment_cards WHERE id = ?1", [id])
        .map_err(|e| e.to_string())?;
    if changed == 0 {
        return Err("支付卡不存在".to_string());
    }
    Ok(())
}

// ─── Cloudflare 连接与域名管理 (cloudflare_connections / domains) ─

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct CloudflareConnection {
    pub id: i64,
    pub name: String,
    pub api_token: String,
    pub account_summary: Option<String>,
    pub last_synced_at: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct CloudflareConnectionView {
    pub id: i64,
    pub name: String,
    pub token_hint: String,
    pub account_summary: Option<String>,
    pub last_synced_at: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct CloudflareConnectionInput {
    pub name: String,
    #[serde(default)]
    pub api_token: Option<String>,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct DomainItem {
    pub id: i64,
    pub name: String,
    pub registrar: Option<String>,
    pub nameservers: Vec<String>,
    pub statuses: Vec<String>,
    pub auto_renew: bool,
    pub billing_amount: Option<f64>,
    pub billing_currency: String,
    pub billing_cycle: String,
    pub expires_at: Option<String>,
    pub cf_connection_id: Option<i64>,
    pub cf_zone_id: Option<String>,
    pub server_id: Option<i64>,
    pub probed_at: Option<String>,
    pub probe_error: Option<String>,
    pub tags: Option<String>,
    pub notes: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct DomainInput {
    pub name: String,
    #[serde(default)]
    pub registrar: Option<String>,
    #[serde(default)]
    pub nameservers: Option<Vec<String>>,
    #[serde(default)]
    pub statuses: Option<Vec<String>>,
    #[serde(default)]
    pub auto_renew: Option<bool>,
    #[serde(default)]
    pub billing_amount: Option<f64>,
    #[serde(default)]
    pub billing_currency: Option<String>,
    #[serde(default)]
    pub billing_cycle: Option<String>,
    #[serde(default)]
    pub expires_at: Option<String>,
    #[serde(default)]
    pub cf_connection_id: Option<i64>,
    #[serde(default)]
    pub cf_zone_id: Option<String>,
    #[serde(default)]
    pub server_id: Option<i64>,
    #[serde(default)]
    pub tags: Option<String>,
    #[serde(default)]
    pub notes: Option<String>,
}

fn mask_token_hint(token: &str) -> String {
    let trimmed = token.trim();
    if trimmed.len() <= 8 {
        "••••••••".to_string()
    } else {
        format!("{}••••{}", &trimmed[..4], &trimmed[trimmed.len() - 4..])
    }
}

pub fn query_cloudflare_connections(conn: &Connection) -> Result<Vec<CloudflareConnectionView>, String> {
    let mut stmt = conn
        .prepare(
            "SELECT id, name, api_token, account_summary, last_synced_at, created_at, updated_at
             FROM cloudflare_connections ORDER BY id DESC",
        )
        .map_err(|e| e.to_string())?;
    let rows = stmt
        .query_map([], |row| {
            let token: String = row.get(2)?;
            Ok(CloudflareConnectionView {
                id: row.get(0)?,
                name: row.get(1)?,
                token_hint: mask_token_hint(&token),
                account_summary: row.get(3)?,
                last_synced_at: row.get(4)?,
                created_at: row.get(5)?,
                updated_at: row.get(6)?,
            })
        })
        .map_err(|e| e.to_string())?;
    rows.collect::<Result<Vec<_>, _>>().map_err(|e| e.to_string())
}

pub fn get_cloudflare_connection(conn: &Connection, id: i64) -> Result<CloudflareConnection, String> {
    conn.query_row(
        "SELECT id, name, api_token, account_summary, last_synced_at, created_at, updated_at
         FROM cloudflare_connections WHERE id = ?1",
        [id],
        |row| {
            Ok(CloudflareConnection {
                id: row.get(0)?,
                name: row.get(1)?,
                api_token: row.get(2)?,
                account_summary: row.get(3)?,
                last_synced_at: row.get(4)?,
                created_at: row.get(5)?,
                updated_at: row.get(6)?,
            })
        },
    )
    .map_err(|_| "Cloudflare 连接不存在".to_string())
}

pub fn save_cloudflare_connection(
    conn: &Connection,
    id: Option<i64>,
    input: &CloudflareConnectionInput,
    summary: Option<&str>,
) -> Result<CloudflareConnectionView, String> {
    let name = input.name.trim();
    if name.is_empty() {
        return Err("连接名称不能为空".to_string());
    }
    let conn_id = match id {
        None => {
            let token = crate::cloudflare::validate_cf_token(
                input.api_token.as_deref().unwrap_or(""),
            )?;
            conn.execute(
                "INSERT INTO cloudflare_connections (name, api_token, account_summary, last_synced_at)
                 VALUES (?1, ?2, ?3, CASE WHEN ?3 IS NOT NULL THEN CURRENT_TIMESTAMP ELSE NULL END)",
                params![name, token, summary],
            )
            .map_err(|e| e.to_string())?;
            conn.last_insert_rowid()
        }
        Some(existing_id) => {
            let existing = get_cloudflare_connection(conn, existing_id)?;
            let token = match normalize_optional(input.api_token.as_deref()) {
                Some(t) => crate::cloudflare::validate_cf_token(&t)?,
                None => existing.api_token,
            };
            conn.execute(
                "UPDATE cloudflare_connections
                 SET name = ?1, api_token = ?2, account_summary = COALESCE(?3, account_summary),
                     last_synced_at = CASE WHEN ?3 IS NOT NULL THEN CURRENT_TIMESTAMP ELSE last_synced_at END,
                     updated_at = CURRENT_TIMESTAMP
                 WHERE id = ?4",
                params![name, token, summary, existing_id],
            )
            .map_err(|e| e.to_string())?;
            existing_id
        }
    };

    let full = get_cloudflare_connection(conn, conn_id)?;
    Ok(CloudflareConnectionView {
        id: full.id,
        name: full.name,
        token_hint: mask_token_hint(&full.api_token),
        account_summary: full.account_summary,
        last_synced_at: full.last_synced_at,
        created_at: full.created_at,
        updated_at: full.updated_at,
    })
}

pub fn update_cloudflare_sync_summary(
    conn: &Connection,
    id: i64,
    summary: Option<&str>,
) -> Result<(), String> {
    conn.execute(
        "UPDATE cloudflare_connections
         SET account_summary = COALESCE(?1, account_summary), last_synced_at = CURRENT_TIMESTAMP, updated_at = CURRENT_TIMESTAMP
         WHERE id = ?2",
        params![summary, id],
    )
    .map_err(|e| e.to_string())?;
    Ok(())
}

pub fn delete_cloudflare_connection(conn: &Connection, id: i64) -> Result<(), String> {
    let changed = conn
        .execute("DELETE FROM cloudflare_connections WHERE id = ?1", [id])
        .map_err(|e| e.to_string())?;
    if changed == 0 {
        return Err("Cloudflare 连接不存在".to_string());
    }
    Ok(())
}

fn parse_string_vec_json(raw: Option<String>) -> Vec<String> {
    raw.and_then(|s| serde_json::from_str::<Vec<String>>(&s).ok())
        .unwrap_or_default()
}

fn map_domain_row(row: &Row) -> rusqlite::Result<DomainItem> {
    let auto_int: i64 = row.get("auto_renew")?;
    Ok(DomainItem {
        id: row.get("id")?,
        name: row.get("name")?,
        registrar: row.get("registrar")?,
        nameservers: parse_string_vec_json(row.get("nameservers_json")?),
        statuses: parse_string_vec_json(row.get("statuses_json")?),
        auto_renew: auto_int != 0,
        billing_amount: row.get("billing_amount")?,
        billing_currency: row
            .get::<_, Option<String>>("billing_currency")?
            .unwrap_or_else(|| "USD".to_string()),
        billing_cycle: row
            .get::<_, Option<String>>("billing_cycle")?
            .unwrap_or_else(|| "year".to_string()),
        expires_at: row.get("expires_at")?,
        cf_connection_id: row.get("cf_connection_id")?,
        cf_zone_id: row.get("cf_zone_id")?,
        server_id: row.get("server_id")?,
        probed_at: row.get("probed_at")?,
        probe_error: row.get("probe_error")?,
        tags: row.get("tags")?,
        notes: row.get("notes")?,
        created_at: row.get("created_at")?,
        updated_at: row.get("updated_at")?,
    })
}

const DOMAIN_COLUMNS: &str = "id, name, registrar, nameservers_json, statuses_json, auto_renew, billing_amount, billing_currency, billing_cycle, expires_at, cf_connection_id, cf_zone_id, server_id, probed_at, probe_error, tags, notes, created_at, updated_at";

pub fn query_domains(conn: &Connection) -> Result<Vec<DomainItem>, String> {
    let mut stmt = conn
        .prepare(&format!(
            "SELECT {} FROM domains ORDER BY CASE WHEN expires_at IS NULL THEN 1 ELSE 0 END, expires_at ASC, name ASC",
            DOMAIN_COLUMNS
        ))
        .map_err(|e| e.to_string())?;
    let rows = stmt
        .query_map([], map_domain_row)
        .map_err(|e| e.to_string())?;
    rows.collect::<Result<Vec<_>, _>>().map_err(|e| e.to_string())
}

pub fn get_domain_by_id(conn: &Connection, id: i64) -> Result<DomainItem, String> {
    conn.query_row(
        &format!("SELECT {} FROM domains WHERE id = ?1", DOMAIN_COLUMNS),
        [id],
        map_domain_row,
    )
    .map_err(|_| "域名不存在".to_string())
}

pub fn create_domain(conn: &Connection, input: &DomainInput) -> Result<DomainItem, String> {
    let name = crate::domain_probe::normalize_domain_name(&input.name)?;
    let billing_amount = normalize_billing_amount(input.billing_amount)?;
    let billing_currency = normalize_currency(input.billing_currency.as_deref(), "USD");
    let billing_cycle = normalize_cycle(input.billing_cycle.as_deref(), "year");
    let expires_at = normalize_optional_day(input.expires_at.as_deref())?;
    let ns_json = input
        .nameservers
        .as_ref()
        .map(|v| serde_json::to_string(v).unwrap_or_else(|_| "[]".to_string()));
    let st_json = input
        .statuses
        .as_ref()
        .map(|v| serde_json::to_string(v).unwrap_or_else(|_| "[]".to_string()));

    conn.execute(
        "INSERT INTO domains
         (name, registrar, nameservers_json, statuses_json, auto_renew, billing_amount,
          billing_currency, billing_cycle, expires_at, cf_connection_id, cf_zone_id, server_id, tags, notes)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)",
        params![
            name,
            normalize_optional(input.registrar.as_deref()),
            ns_json,
            st_json,
            if input.auto_renew.unwrap_or(false) { 1 } else { 0 },
            billing_amount,
            billing_currency,
            billing_cycle,
            expires_at,
            input.cf_connection_id,
            normalize_optional(input.cf_zone_id.as_deref()),
            input.server_id,
            normalize_optional(input.tags.as_deref()),
            normalize_optional(input.notes.as_deref()),
        ],
    )
    .map_err(|e| format!("创建域名失败: {}", e))?;
    get_domain_by_id(conn, conn.last_insert_rowid())
}

pub fn update_domain(conn: &Connection, id: i64, input: &DomainInput) -> Result<DomainItem, String> {
    let name = crate::domain_probe::normalize_domain_name(&input.name)?;
    let billing_amount = normalize_billing_amount(input.billing_amount)?;
    let billing_currency = normalize_currency(input.billing_currency.as_deref(), "USD");
    let billing_cycle = normalize_cycle(input.billing_cycle.as_deref(), "year");
    let expires_at = normalize_optional_day(input.expires_at.as_deref())?;
    let ns_json = input
        .nameservers
        .as_ref()
        .map(|v| serde_json::to_string(v).unwrap_or_else(|_| "[]".to_string()));
    let st_json = input
        .statuses
        .as_ref()
        .map(|v| serde_json::to_string(v).unwrap_or_else(|_| "[]".to_string()));

    let changed = conn
        .execute(
            "UPDATE domains
             SET name = ?1, registrar = ?2,
                 nameservers_json = COALESCE(?3, nameservers_json),
                 statuses_json = COALESCE(?4, statuses_json),
                 auto_renew = ?5, billing_amount = ?6, billing_currency = ?7, billing_cycle = ?8,
                 expires_at = ?9, cf_connection_id = ?10, cf_zone_id = ?11, server_id = ?12,
                 tags = ?13, notes = ?14, updated_at = CURRENT_TIMESTAMP
             WHERE id = ?15",
            params![
                name,
                normalize_optional(input.registrar.as_deref()),
                ns_json,
                st_json,
                if input.auto_renew.unwrap_or(false) { 1 } else { 0 },
                billing_amount,
                billing_currency,
                billing_cycle,
                expires_at,
                input.cf_connection_id,
                normalize_optional(input.cf_zone_id.as_deref()),
                input.server_id,
                normalize_optional(input.tags.as_deref()),
                normalize_optional(input.notes.as_deref()),
                id
            ],
        )
        .map_err(|e| format!("更新域名失败: {}", e))?;
    if changed == 0 {
        return Err("域名不存在".to_string());
    }
    get_domain_by_id(conn, id)
}

pub fn save_domain_probe_result(
    conn: &Connection,
    id: i64,
    result: Result<&crate::domain_probe::DomainProbeResult, &str>,
) -> Result<DomainItem, String> {
    match result {
        Ok(r) => {
            let ns_json = serde_json::to_string(&r.nameservers).unwrap_or_else(|_| "[]".to_string());
            let st_json = serde_json::to_string(&r.statuses).unwrap_or_else(|_| "[]".to_string());
            conn.execute(
                "UPDATE domains
                 SET registrar = COALESCE(?1, registrar),
                     nameservers_json = ?2,
                     statuses_json = ?3,
                     expires_at = COALESCE(?4, expires_at),
                     auto_renew = CASE WHEN ?5 = 1 THEN 1 ELSE auto_renew END,
                     probed_at = CURRENT_TIMESTAMP,
                     probe_error = NULL,
                     updated_at = CURRENT_TIMESTAMP
                 WHERE id = ?6",
                params![
                    r.registrar,
                    ns_json,
                    st_json,
                    r.expires_at,
                    if r.auto_renew { 1 } else { 0 },
                    id
                ],
            )
            .map_err(|e| e.to_string())?;
        }
        Err(err) => {
            conn.execute(
                "UPDATE domains SET probed_at = CURRENT_TIMESTAMP, probe_error = ?1, updated_at = CURRENT_TIMESTAMP WHERE id = ?2",
                params![err, id],
            )
            .map_err(|e| e.to_string())?;
        }
    }
    get_domain_by_id(conn, id)
}

pub fn upsert_cloudflare_domains(
    conn: &Connection,
    cf_connection_id: i64,
    zones: &[crate::cloudflare::CloudflareZone],
) -> Result<usize, String> {
    let tx = conn.unchecked_transaction().map_err(|e| e.to_string())?;
    let mut imported = 0usize;
    for z in zones {
        let name = crate::domain_probe::normalize_domain_name(&z.name)?;
        let ns_json = serde_json::to_string(&z.name_servers).unwrap_or_else(|_| "[]".to_string());
        let existing_id: Option<i64> = tx
            .query_row("SELECT id FROM domains WHERE lower(name) = ?1", [&name], |r| r.get(0))
            .ok();
        if let Some(id) = existing_id {
            tx.execute(
                "UPDATE domains
                 SET cf_connection_id = ?1, cf_zone_id = ?2,
                     nameservers_json = ?3,
                     registrar = COALESCE(?4, registrar),
                     expires_at = COALESCE(?5, expires_at),
                     auto_renew = COALESCE(?6, auto_renew),
                     updated_at = CURRENT_TIMESTAMP
                 WHERE id = ?7",
                params![
                    cf_connection_id,
                    z.zone_id,
                    ns_json,
                    z.registrar,
                    z.expires_at,
                    z.auto_renew.map(|b| if b { 1 } else { 0 }),
                    id
                ],
            )
            .map_err(|e| e.to_string())?;
        } else {
            tx.execute(
                "INSERT INTO domains
                 (name, registrar, nameservers_json, auto_renew, billing_currency, billing_cycle, expires_at, cf_connection_id, cf_zone_id)
                 VALUES (?1, ?2, ?3, ?4, 'USD', 'year', ?5, ?6, ?7)",
                params![
                    name,
                    z.registrar,
                    ns_json,
                    if z.auto_renew.unwrap_or(false) { 1 } else { 0 },
                    z.expires_at,
                    cf_connection_id,
                    z.zone_id,
                ],
            )
            .map_err(|e| e.to_string())?;
        }
        imported += 1;
    }
    tx.commit().map_err(|e| e.to_string())?;
    Ok(imported)
}

pub fn delete_domain(conn: &Connection, id: i64) -> Result<(), String> {
    let changed = conn
        .execute("DELETE FROM domains WHERE id = ?1", [id])
        .map_err(|e| e.to_string())?;
    if changed == 0 {
        return Err("域名不存在".to_string());
    }
    Ok(())
}

// ─── AI 订阅管理 (ai_subscriptions) ───────────────────────────────

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct AiSubscription {
    pub id: i64,
    pub name: String,
    pub provider: String,
    pub plan: Option<String>,
    pub account_email: Option<String>,
    pub key_hint: Option<String>,
    pub billing_amount: Option<f64>,
    pub billing_currency: String,
    pub billing_cycle: String,
    pub renews_at: Option<String>,
    pub google_account_id: Option<i64>,
    pub google_account_email: Option<String>,
    pub payment_card_id: Option<i64>,
    pub payment_card_name: Option<String>,
    pub oauth_provider: Option<String>,
    pub oauth_account_id: Option<String>,
    pub oauth_connected: bool,
    pub usage: Option<crate::ai_quota::NormalizedUsage>,
    pub usage_checked_at: Option<String>,
    pub usage_error: Option<String>,
    pub tags: Option<String>,
    pub notes: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct AiSubscriptionInput {
    pub name: String,
    pub provider: String,
    #[serde(default)]
    pub plan: Option<String>,
    #[serde(default)]
    pub account_email: Option<String>,
    #[serde(default)]
    pub key_hint: Option<String>,
    #[serde(default)]
    pub billing_amount: Option<f64>,
    #[serde(default)]
    pub billing_currency: Option<String>,
    #[serde(default)]
    pub billing_cycle: Option<String>,
    #[serde(default)]
    pub renews_at: Option<String>,
    #[serde(default)]
    pub google_account_id: Option<i64>,
    #[serde(default)]
    pub payment_card_id: Option<i64>,
    #[serde(default)]
    pub oauth_provider: Option<String>,
    #[serde(default)]
    pub tags: Option<String>,
    #[serde(default)]
    pub notes: Option<String>,
}

const AI_SUB_SELECT: &str = "
    SELECT s.id, s.name, s.provider, s.plan, s.account_email, s.key_hint,
           s.billing_amount, s.billing_currency, s.billing_cycle, s.renews_at,
           s.google_account_id,
           CASE WHEN a.deleted_at IS NULL THEN a.email ELSE NULL END AS google_account_email,
           s.payment_card_id,
           c.name AS payment_card_name,
           s.oauth_provider, s.oauth_account_id, s.oauth_token_json,
           s.usage_json, s.usage_checked_at, s.usage_error,
           s.tags, s.notes, s.created_at, s.updated_at
    FROM ai_subscriptions s
    LEFT JOIN accounts a ON a.id = s.google_account_id
    LEFT JOIN payment_cards c ON c.id = s.payment_card_id
";

fn map_ai_subscription(row: &Row) -> rusqlite::Result<AiSubscription> {
    let token_raw: Option<String> = row.get("oauth_token_json")?;
    let usage_raw: Option<String> = row.get("usage_json")?;
    let usage = usage_raw.and_then(|s| serde_json::from_str::<crate::ai_quota::NormalizedUsage>(&s).ok());
    Ok(AiSubscription {
        id: row.get("id")?,
        name: row.get("name")?,
        provider: row.get("provider")?,
        plan: row.get("plan")?,
        account_email: row.get("account_email")?,
        key_hint: row.get("key_hint")?,
        billing_amount: row.get("billing_amount")?,
        billing_currency: row
            .get::<_, Option<String>>("billing_currency")?
            .unwrap_or_else(|| "USD".to_string()),
        billing_cycle: row
            .get::<_, Option<String>>("billing_cycle")?
            .unwrap_or_else(|| "month".to_string()),
        renews_at: row.get("renews_at")?,
        google_account_id: row.get("google_account_id")?,
        google_account_email: row.get("google_account_email")?,
        payment_card_id: row.get("payment_card_id")?,
        payment_card_name: row.get("payment_card_name")?,
        oauth_provider: row.get("oauth_provider")?,
        oauth_account_id: row.get("oauth_account_id")?,
        oauth_connected: token_raw.as_deref().map(|s| !s.trim().is_empty()).unwrap_or(false),
        usage,
        usage_checked_at: row.get("usage_checked_at")?,
        usage_error: row.get("usage_error")?,
        tags: row.get("tags")?,
        notes: row.get("notes")?,
        created_at: row.get("created_at")?,
        updated_at: row.get("updated_at")?,
    })
}

pub fn query_ai_subscriptions(conn: &Connection) -> Result<Vec<AiSubscription>, String> {
    let mut stmt = conn
        .prepare(&format!("{} ORDER BY s.updated_at DESC, s.id DESC", AI_SUB_SELECT))
        .map_err(|e| e.to_string())?;
    let rows = stmt
        .query_map([], map_ai_subscription)
        .map_err(|e| e.to_string())?;
    rows.collect::<Result<Vec<_>, _>>().map_err(|e| e.to_string())
}

pub fn get_ai_subscription_by_id(conn: &Connection, id: i64) -> Result<AiSubscription, String> {
    conn.query_row(
        &format!("{} WHERE s.id = ?1", AI_SUB_SELECT),
        [id],
        map_ai_subscription,
    )
    .map_err(|_| "AI 订阅不存在".to_string())
}

pub fn create_ai_subscription(
    conn: &Connection,
    input: &AiSubscriptionInput,
) -> Result<AiSubscription, String> {
    let name = input.name.trim();
    let provider = input.provider.trim();
    if name.is_empty() || provider.is_empty() {
        return Err("订阅名称与服务商不能为空".to_string());
    }
    let billing_amount = normalize_billing_amount(input.billing_amount)?;
    let billing_currency = normalize_currency(input.billing_currency.as_deref(), "USD");
    let billing_cycle = normalize_cycle(input.billing_cycle.as_deref(), "month");
    let renews_at = normalize_optional_day(input.renews_at.as_deref())?;

    conn.execute(
        "INSERT INTO ai_subscriptions
         (name, provider, plan, account_email, key_hint, billing_amount, billing_currency, billing_cycle,
          renews_at, google_account_id, payment_card_id, oauth_provider, tags, notes)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)",
        params![
            name,
            provider,
            normalize_optional(input.plan.as_deref()),
            normalize_optional(input.account_email.as_deref()),
            normalize_optional(input.key_hint.as_deref()),
            billing_amount,
            billing_currency,
            billing_cycle,
            renews_at,
            input.google_account_id,
            input.payment_card_id,
            normalize_optional(input.oauth_provider.as_deref()),
            normalize_optional(input.tags.as_deref()),
            normalize_optional(input.notes.as_deref()),
        ],
    )
    .map_err(|e| format!("创建 AI 订阅失败: {}", e))?;
    get_ai_subscription_by_id(conn, conn.last_insert_rowid())
}

pub fn update_ai_subscription(
    conn: &Connection,
    id: i64,
    input: &AiSubscriptionInput,
) -> Result<AiSubscription, String> {
    let name = input.name.trim();
    let provider = input.provider.trim();
    if name.is_empty() || provider.is_empty() {
        return Err("订阅名称与服务商不能为空".to_string());
    }
    let billing_amount = normalize_billing_amount(input.billing_amount)?;
    let billing_currency = normalize_currency(input.billing_currency.as_deref(), "USD");
    let billing_cycle = normalize_cycle(input.billing_cycle.as_deref(), "month");
    let renews_at = normalize_optional_day(input.renews_at.as_deref())?;

    let changed = conn
        .execute(
            "UPDATE ai_subscriptions
             SET name = ?1, provider = ?2, plan = ?3, account_email = ?4, key_hint = ?5,
                 billing_amount = ?6, billing_currency = ?7, billing_cycle = ?8, renews_at = ?9,
                 google_account_id = ?10, payment_card_id = ?11,
                 oauth_provider = COALESCE(?12, oauth_provider),
                 tags = ?13, notes = ?14, updated_at = CURRENT_TIMESTAMP
             WHERE id = ?15",
            params![
                name,
                provider,
                normalize_optional(input.plan.as_deref()),
                normalize_optional(input.account_email.as_deref()),
                normalize_optional(input.key_hint.as_deref()),
                billing_amount,
                billing_currency,
                billing_cycle,
                renews_at,
                input.google_account_id,
                input.payment_card_id,
                normalize_optional(input.oauth_provider.as_deref()),
                normalize_optional(input.tags.as_deref()),
                normalize_optional(input.notes.as_deref()),
                id
            ],
        )
        .map_err(|e| format!("更新 AI 订阅失败: {}", e))?;
    if changed == 0 {
        return Err("AI 订阅不存在".to_string());
    }
    get_ai_subscription_by_id(conn, id)
}

pub fn delete_ai_subscription(conn: &Connection, id: i64) -> Result<(), String> {
    let changed = conn
        .execute("DELETE FROM ai_subscriptions WHERE id = ?1", [id])
        .map_err(|e| e.to_string())?;
    if changed == 0 {
        return Err("AI 订阅不存在".to_string());
    }
    Ok(())
}

pub fn save_ai_oauth_tokens(
    conn: &Connection,
    subscription_id: i64,
    oauth_provider: &str,
    tokens: &crate::ai_quota::StoredOAuthTokens,
) -> Result<AiSubscription, String> {
    let json = serde_json::to_string(tokens).map_err(|e| e.to_string())?;
    let changed = conn
        .execute(
            "UPDATE ai_subscriptions
             SET oauth_provider = ?1,
                 oauth_account_id = ?2,
                 oauth_token_json = ?3,
                 account_email = COALESCE(?4, account_email),
                 plan = COALESCE(?5, plan),
                 usage_error = NULL,
                 updated_at = CURRENT_TIMESTAMP
             WHERE id = ?6",
            params![
                oauth_provider,
                tokens.account_id,
                json,
                tokens.email,
                tokens.plan,
                subscription_id
            ],
        )
        .map_err(|e| e.to_string())?;
    if changed == 0 {
        return Err("AI 订阅不存在".to_string());
    }
    get_ai_subscription_by_id(conn, subscription_id)
}

pub fn disconnect_ai_oauth(conn: &Connection, subscription_id: i64) -> Result<AiSubscription, String> {
    let changed = conn
        .execute(
            "UPDATE ai_subscriptions
             SET oauth_account_id = NULL, oauth_token_json = NULL, usage_error = NULL, updated_at = CURRENT_TIMESTAMP
             WHERE id = ?1",
            [subscription_id],
        )
        .map_err(|e| e.to_string())?;
    if changed == 0 {
        return Err("AI 订阅不存在".to_string());
    }
    get_ai_subscription_by_id(conn, subscription_id)
}

// 仅在登记和移除订阅 ID 时短暂加锁，跨 await 的守卫只保存 ID。
static REFRESHING_SUBSCRIPTIONS: Mutex<BTreeSet<i64>> = Mutex::new(BTreeSet::new());

pub(crate) struct SubscriptionRefreshGuard(i64);

impl SubscriptionRefreshGuard {
    pub(crate) fn acquire(id: i64) -> Result<Self, String> {
        let mut active = REFRESHING_SUBSCRIPTIONS.lock().unwrap_or_else(|e| e.into_inner());
        if !active.insert(id) {
            return Err("该订阅正在刷新，请稍后再试".to_string());
        }
        Ok(Self(id))
    }
}

impl Drop for SubscriptionRefreshGuard {
    fn drop(&mut self) {
        REFRESHING_SUBSCRIPTIONS
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.0);
    }
}

pub(crate) struct AiOAuthOrigin {
    _refresh: SubscriptionRefreshGuard,
    pub subscription_id: i64,
    generation: Vec<u8>,
    seq: i64,
    account_id: Option<String>,
}

// 只比较凭据组，不比较 JSON 排版、到期时间、套餐等可独立更新的字段。
// id_token 只参与识别写入来源，不用作用户身份。
fn credential_digest(tokens: &crate::ai_quota::StoredOAuthTokens) -> [u8; 32] {
    use sha2::{Digest, Sha256};
    let mut digest = Sha256::new();
    for value in [
        tokens.access_token.as_str(),
        tokens.refresh_token.as_deref().unwrap_or_default(),
        tokens.id_token.as_deref().unwrap_or_default(),
    ] {
        digest.update(value.len().to_le_bytes());
        digest.update(value.as_bytes());
    }
    digest.finalize().into()
}

// 在读取起始令牌的同一短事务内登记。只有本连接已知的凭据组才能延续代号；
// 外部换令牌后即便又开始了新请求，也不会把先前请求纳入新的一代。
fn ai_oauth_origin(
    conn: &Connection,
    refresh: SubscriptionRefreshGuard,
    tokens: &crate::ai_quota::StoredOAuthTokens,
) -> Result<AiOAuthOrigin, String> {
    let subscription_id = refresh.0;
    let account_id = conn
        .query_row(
            "SELECT oauth_account_id FROM ai_subscriptions WHERE id = ?1",
            [subscription_id],
            |row| row.get(0),
        )
        .map_err(|e| e.to_string())?;
    let (generation, seq) = conn
        .query_row(
            "INSERT INTO temp.ai_oauth_origin (subscription_id, generation, digest, issued_seq, applied_seq)
             VALUES (?1, randomblob(16), ?2, 1, 0)
             ON CONFLICT(subscription_id) DO UPDATE SET
                generation = CASE WHEN digest = excluded.digest THEN generation ELSE excluded.generation END,
                digest = excluded.digest,
                issued_seq = issued_seq + 1
             RETURNING generation, issued_seq",
            params![subscription_id, credential_digest(tokens)],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .map_err(|e| e.to_string())?;
    Ok(AiOAuthOrigin { _refresh: refresh, subscription_id, generation, seq, account_id })
}

pub(crate) fn get_ai_oauth_credentials(
    conn: &Connection,
    refresh: SubscriptionRefreshGuard,
) -> Result<(String, crate::ai_quota::StoredOAuthTokens, AiOAuthOrigin), String> {
    let subscription_id = refresh.0;
    let tx = conn.unchecked_transaction().map_err(|e| e.to_string())?;
    let (provider_opt, token_raw): (Option<String>, Option<String>) = tx
        .query_row(
            "SELECT oauth_provider, oauth_token_json FROM ai_subscriptions WHERE id = ?1",
            [subscription_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .map_err(|_| "AI 订阅不存在".to_string())?;
    let provider = provider_opt
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| "该订阅尚未绑定 OAuth 服务商".to_string())?;
    let raw = token_raw
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| "该订阅尚未授权，请先点击 OAuth 授权".to_string())?;
    let tokens: crate::ai_quota::StoredOAuthTokens =
        serde_json::from_str(&raw).map_err(|_| "已保存的 OAuth 令牌损坏，请重新授权".to_string())?;
    let origin = ai_oauth_origin(&tx, refresh, &tokens)?;
    tx.commit().map_err(|e| e.to_string())?;
    Ok((provider, tokens, origin))
}

fn non_blank(value: Option<&str>) -> Option<&str> {
    value.map(str::trim).filter(|s| !s.is_empty())
}

/// 调用方须先证明库中凭据与本次请求属于同一代授权。本次凭据已被另一路取代则返回 None；
/// 否则返回应保存的令牌，以及本次请求的结果是否仍对应该令牌。
/// 同一授权可能有多路请求并发刷新，附属字段或 JSON 格式的差异不能算作授权变更，否则会丢掉已轮换的 refresh token。
fn merge_ai_oauth_tokens(
    start: &crate::ai_quota::StoredOAuthTokens,
    updated: &crate::ai_quota::StoredOAuthTokens,
    stored: &crate::ai_quota::StoredOAuthTokens,
) -> Option<(crate::ai_quota::StoredOAuthTokens, bool)> {
    let start_refresh = non_blank(start.refresh_token.as_deref());
    let updated_refresh = non_blank(updated.refresh_token.as_deref());
    let rotated = updated_refresh.is_some() && updated_refresh != start_refresh;
    let expiry = |t: &crate::ai_quota::StoredOAuthTokens| {
        chrono::DateTime::parse_from_rfc3339(&t.token_expires_at).ok()
    };
    if non_blank(stored.refresh_token.as_deref()) != start_refresh {
        // 两路各自轮换时服务端只认后签发的一份；到期时间是换取时刻加有效期，可据此判断签发先后。
        let issued_later = matches!(
            (expiry(updated), expiry(stored)),
            (Some(updated), Some(stored)) if updated > stored
        );
        if start_refresh.is_none() || !rotated || !issued_later {
            return None;
        }
    }
    let stored_access_changed = stored.access_token != start.access_token;
    if start_refresh.is_none() && stored_access_changed {
        return None;
    }

    let adopt = rotated
        || (updated.access_token != start.access_token
            && (!stored_access_changed || expiry(updated) > expiry(stored)));

    // 与起始值相同的字段只是沿用旧快照，不能盖掉另一路刚写入的值。
    let pick = |start: &Option<String>, updated: &Option<String>, stored: &Option<String>| {
        let fresh = non_blank(updated.as_deref()).filter(|v| Some(*v) != non_blank(start.as_deref()));
        fresh
            .or(non_blank(stored.as_deref()))
            .or(non_blank(updated.as_deref()))
            .map(str::to_string)
    };
    let mut merged = stored.clone();
    merged.email = pick(&start.email, &updated.email, &stored.email);
    merged.plan = pick(&start.plan, &updated.plan, &stored.plan);
    merged.project_id = pick(&start.project_id, &updated.project_id, &stored.project_id);
    merged.is_gcp_tos = updated
        .is_gcp_tos
        .filter(|v| Some(*v) != start.is_gcp_tos)
        .or(stored.is_gcp_tos)
        .or(updated.is_gcp_tos);
    if adopt {
        merged.access_token = updated.access_token.clone();
        merged.token_expires_at = updated.token_expires_at.clone();
        if updated_refresh.is_some() {
            merged.refresh_token = updated.refresh_token.clone();
        }
        merged.id_token = pick(&start.id_token, &updated.id_token, &stored.id_token);
        merged.oauth_client_id = pick(
            &start.oauth_client_id,
            &updated.oauth_client_id,
            &stored.oauth_client_id,
        );
    }
    Some((merged, adopt || !stored_access_changed))
}

// RFC3339 保留偏移与纳秒；SQLite 旧版无时区时间按 UTC 解释。
fn checked_instant(raw: &str) -> Option<chrono::DateTime<chrono::Utc>> {
    let raw = raw.trim();
    // 两种解析路径都会截断纳秒以后的部分，仅允许不损失精度的尾零。
    if let Some((_, fraction)) = raw.split_once('.') {
        if fraction.bytes().take_while(u8::is_ascii_digit).skip(9).any(|b| b != b'0') {
            return None;
        }
    }
    let instant = if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(raw) {
        dt.to_utc()
    } else {
        ["%Y-%m-%d %H:%M:%S%.f", "%Y-%m-%dT%H:%M:%S%.f"]
            .into_iter()
            .find_map(|fmt| chrono::NaiveDateTime::parse_from_str(raw, fmt).ok())?
            .and_utc()
    };
    // chrono 用超额纳秒表示第 60 秒，订阅检测时间不接受闰秒。
    (instant.timestamp_subsec_nanos() < 1_000_000_000).then_some(instant)
}

const CLOCK_TOLERANCE_MINUTES: i64 = 2;

/// 系统时钟曾偏快时会留下未来的检测时间，不能据此拒绝之后的新结果。
fn is_ahead_of_clock<Tz: chrono::TimeZone>(time: &chrono::DateTime<Tz>) -> bool {
    *time > chrono::Utc::now() + chrono::Duration::minutes(CLOCK_TOLERANCE_MINUTES)
}

fn stored_checked_instant(raw: &str) -> Option<chrono::DateTime<chrono::Utc>> {
    checked_instant(raw).filter(|time| !is_ahead_of_clock(time))
}

// 两处时间不一致时以较新的有效值为准。坏值不能永久挡住修复，但无效新时间不能覆盖已有结果。
fn newer_usage(
    conn: &Connection,
    subscription_id: i64,
    checked_at: &str,
) -> Result<bool, String> {
    let Some(incoming) = checked_instant(checked_at) else {
        return Ok(false);
    };
    let (column, raw): (Option<String>, Option<String>) = conn
        .query_row(
            "SELECT usage_checked_at, usage_json FROM ai_subscriptions WHERE id = ?1",
            [subscription_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .map_err(|e| e.to_string())?;
    let embedded = raw.as_deref()
        .and_then(|s| serde_json::from_str::<serde_json::Value>(s).ok())
        .and_then(|json| stored_checked_instant(json.get("checked_at")?.as_str()?));
    let latest = column.as_deref().and_then(stored_checked_instant).max(embedded);
    Ok(latest.is_none_or(|previous| incoming > previous))
}

pub(crate) enum AiUsageWrite {
    AuthorizationChanged,
    // 可能已保存合法轮换：调用方仍须提交事务，但不再联动业务结果。
    Stale,
    Applied {
        subscription: AiSubscription,
        /// 本次成功并换到新 refresh token，同时清掉了较晚登记的请求用旧令牌留下的失败。
        recovered: bool,
    },
}

/// 先判断授权归属，再独立判断凭据轮换和业务结果的新旧。
/// 调用方须在同一次短写事务内完成本调用及后续联动写入。
pub fn save_ai_usage_result_if_token_unchanged(
    conn: &rusqlite::Transaction<'_>,
    origin: &AiOAuthOrigin,
    oauth_provider: &str,
    start: &crate::ai_quota::StoredOAuthTokens,
    tokens: &crate::ai_quota::StoredOAuthTokens,
    usage_res: Result<&crate::ai_quota::NormalizedUsage, &str>,
) -> Result<AiUsageWrite, String> {
    let subscription_id = origin.subscription_id;
    let current = conn
        .query_row(
            "SELECT s.oauth_token_json, s.oauth_account_id, o.digest, o.applied_seq, s.usage_error IS NOT NULL
             FROM ai_subscriptions s JOIN temp.ai_oauth_origin o ON o.subscription_id = s.id
             WHERE s.id = ?1 AND o.generation = ?2 AND trim(s.oauth_provider) = ?3 COLLATE NOCASE",
            params![subscription_id, origin.generation, oauth_provider.trim()],
            |row| Ok((row.get::<_, Option<String>>(0)?, row.get::<_, Option<String>>(1)?,
                      row.get::<_, Vec<u8>>(2)?, row.get::<_, i64>(3)?, row.get::<_, bool>(4)?)),
        )
        .optional()
        .map_err(|e| e.to_string())?;
    let Some((Some(current_raw), account_id, digest, applied_seq, had_error)) = current else {
        return Ok(AiUsageWrite::AuthorizationChanged);
    };
    let Ok(stored) = serde_json::from_str::<crate::ai_quota::StoredOAuthTokens>(&current_raw) else {
        return Ok(AiUsageWrite::AuthorizationChanged);
    };
    // 先证明当前凭据来自同代读入或本连接的受保护轮换，再比较有效期。
    // 仅 refresh 相同不足以证明归属；非空稳定账号标识之间也不得有冲突。
    let mut ids = [
        origin.account_id.as_deref(),
        account_id.as_deref(),
        Some(start.account_id.as_str()),
        Some(stored.account_id.as_str()),
        Some(tokens.account_id.as_str()),
    ]
    .into_iter()
    .filter_map(non_blank);
    let first = ids.next();
    if digest.as_slice() != credential_digest(&stored) || ids.any(|id| Some(id) != first) {
        return Ok(AiUsageWrite::AuthorizationChanged);
    }
    drop(ids);
    // 凭据已被同一授权的另一路轮换取代，不是授权变更。
    let Some((mut merged, result_is_current)) = merge_ai_oauth_tokens(start, tokens, &stored) else {
        return Ok(AiUsageWrite::Stale);
    };
    let changed = merged.access_token != stored.access_token
        || merged.refresh_token != stored.refresh_token;
    let recovered = usage_res.is_ok()
        && had_error
        && origin.seq < applied_seq
        && non_blank(merged.refresh_token.as_deref()) != non_blank(stored.refresh_token.as_deref());
    // 失败结果没有检测时间，只能按请求登记的先后判断。
    let late = match usage_res {
        Ok(usage) => !newer_usage(conn, subscription_id, &usage.checked_at)?,
        Err(_) => origin.seq < applied_seq,
    };
    let result = match usage_res {
        // 另一路已换上更新的 access token，旧令牌的失败不能记到它头上。
        Err(_) if !result_is_current => return Ok(AiUsageWrite::Stale),
        _ if late => {
            // 迟到的业务结果不能覆盖套餐或其他附属字段。仅接收必要轮换，
            // 不用较长的有效期替换另一路已经更新的同 refresh 凭据。
            if !changed || (merged.refresh_token == stored.refresh_token
                && stored.access_token != start.access_token)
            {
                return Ok(AiUsageWrite::Stale);
            }
            merged.email = stored.email;
            merged.plan = stored.plan;
            merged.project_id = stored.project_id;
            merged.is_gcp_tos = stored.is_gcp_tos;
            let json = serde_json::to_string(&merged).map_err(|e| e.to_string())?;
            conn.execute(
                "UPDATE ai_subscriptions SET oauth_token_json = ?1 WHERE id = ?2",
                params![json, subscription_id],
            )
            .map_err(|e| e.to_string())?;
            AiUsageWrite::Stale
        }
        _ => {
            if usage_res.is_err() && !changed {
                merged = stored;
            }
            AiUsageWrite::Applied {
                subscription: save_ai_usage_result(conn, subscription_id, &merged, usage_res)?,
                recovered,
            }
        }
    };
    let applied_seq = if matches!(result, AiUsageWrite::Applied { .. }) {
        applied_seq.max(origin.seq)
    } else {
        applied_seq
    };
    conn.execute(
        "UPDATE temp.ai_oauth_origin SET digest = ?1, applied_seq = ?2 WHERE subscription_id = ?3",
        params![credential_digest(&merged), applied_seq, subscription_id],
    )
    .map_err(|e| e.to_string())?;
    Ok(result)
}

fn save_ai_usage_result(
    conn: &Connection,
    subscription_id: i64,
    tokens: &crate::ai_quota::StoredOAuthTokens,
    usage_res: Result<&crate::ai_quota::NormalizedUsage, &str>,
) -> Result<AiSubscription, String> {
    let stored_raw: Option<String> = conn
        .query_row(
            "SELECT oauth_token_json FROM ai_subscriptions WHERE id = ?1",
            [subscription_id],
            |row| row.get(0),
        )
        .optional()
        .map_err(|e| e.to_string())?
        .flatten();
    let stored_json = stored_raw
        .and_then(|raw| serde_json::from_str::<crate::ai_quota::StoredOAuthTokens>(&raw).ok())
        .and_then(|stored| serde_json::to_string(&stored).ok());
    let token_json = serde_json::to_string(tokens).map_err(|e| e.to_string())?;
    // 内容未变时传 NULL 保留库中原文，不改写旧格式 JSON。
    let token_json = (stored_json.as_ref() != Some(&token_json)).then_some(token_json);
    match usage_res {
        Ok(usage) => {
            let usage_json = serde_json::to_string(usage).map_err(|e| e.to_string())?;
            conn.execute(
                "UPDATE ai_subscriptions
                 SET oauth_token_json = COALESCE(?1, oauth_token_json),
                     plan = COALESCE(?2, plan),
                     usage_json = ?3,
                     usage_checked_at = ?4,
                     usage_error = NULL,
                     updated_at = CURRENT_TIMESTAMP
                 WHERE id = ?5",
                params![
                    token_json,
                    usage.plan.as_deref().or(tokens.plan.as_deref()),
                    usage_json,
                    usage.checked_at,
                    subscription_id
                ],
            )
            .map_err(|e| e.to_string())?;
        }
        Err(err_msg) => {
            // 保留上次用量并标记 stale，不清空旧数据
            let current = get_ai_subscription_by_id(conn, subscription_id)?;
            let stale_json = current.usage.map(|mut u| {
                u.status = "stale".to_string();
                for w in &mut u.windows {
                    w.stale = true;
                }
                serde_json::to_string(&u).unwrap_or_default()
            });
            conn.execute(
                "UPDATE ai_subscriptions
                 SET oauth_token_json = COALESCE(?1, oauth_token_json),
                     usage_json = COALESCE(?2, usage_json),
                     usage_error = ?3,
                     updated_at = CURRENT_TIMESTAMP
                 WHERE id = ?4",
                params![token_json, stale_json, err_msg, subscription_id],
            )
            .map_err(|e| e.to_string())?;
        }
    }
    get_ai_subscription_by_id(conn, subscription_id)
}

// ─── 服务器台账与监控 (servers) ────────────────────────────────────

pub const SETTING_SERVER_MONITOR_MINUTES: &str = "server.monitor_minutes";

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct AppMonitorSettings {
    pub server_monitor_minutes: u64,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct ServerItem {
    pub id: i64,
    pub name: String,
    pub host: String,
    pub port: i64,
    pub username: String,
    pub auth_kind: String,
    pub credential: Option<String>,
    pub passphrase: Option<String>,
    pub region: Option<String>,
    pub os: Option<String>,
    pub kernel: Option<String>,
    pub collect_enabled: bool,
    pub billing_amount: Option<f64>,
    pub billing_currency: String,
    pub billing_cycle: String,
    pub expires_at: Option<String>,
    pub status: String,
    pub cpu: Option<f64>,
    pub memory: Option<f64>,
    pub disk: Option<f64>,
    pub mem_total_kb: Option<i64>,
    pub disk_total_kb: Option<i64>,
    pub loadavg: Option<String>,
    pub uptime: Option<String>,
    pub services_json: Option<String>,
    pub host_fingerprint: Option<String>,
    pub probed_at: Option<String>,
    pub probe_error: Option<String>,
    pub tags: Option<String>,
    pub notes: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct ServerInput {
    pub name: String,
    pub host: String,
    #[serde(default)]
    pub port: Option<i64>,
    #[serde(default)]
    pub username: Option<String>,
    #[serde(default)]
    pub auth_kind: Option<String>,
    #[serde(default)]
    pub credential: Option<String>,
    #[serde(default)]
    pub passphrase: Option<String>,
    #[serde(default)]
    pub region: Option<String>,
    #[serde(default)]
    pub os: Option<String>,
    #[serde(default)]
    pub kernel: Option<String>,
    #[serde(default)]
    pub collect_enabled: Option<bool>,
    #[serde(default)]
    pub billing_amount: Option<f64>,
    #[serde(default)]
    pub billing_currency: Option<String>,
    #[serde(default)]
    pub billing_cycle: Option<String>,
    #[serde(default)]
    pub expires_at: Option<String>,
    #[serde(default)]
    pub tags: Option<String>,
    #[serde(default)]
    pub notes: Option<String>,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct ServerProbeUpdate {
    pub status: String,
    pub os: Option<String>,
    pub kernel: Option<String>,
    pub cpu: Option<f64>,
    pub memory: Option<f64>,
    pub disk: Option<f64>,
    pub mem_total_kb: Option<i64>,
    pub disk_total_kb: Option<i64>,
    pub loadavg: Option<String>,
    pub uptime: Option<String>,
    pub services_json: Option<String>,
    pub probe_error: Option<String>,
}

const SERVER_COLUMNS: &str = "
    id, name, host, port, username, auth_kind, credential, passphrase,
    region, os, kernel, collect_enabled,
    billing_amount, billing_currency, billing_cycle, expires_at,
    status, cpu, memory, disk, mem_total_kb, disk_total_kb, loadavg, uptime,
    services_json, host_fingerprint, probed_at, probe_error,
    tags, notes, created_at, updated_at
";

fn map_server(row: &Row) -> rusqlite::Result<ServerItem> {
    let collect_int: i64 = row.get("collect_enabled")?;
    Ok(ServerItem {
        id: row.get("id")?,
        name: row.get("name")?,
        host: row.get("host")?,
        port: row.get("port")?,
        username: row.get("username")?,
        auth_kind: row.get("auth_kind")?,
        credential: row.get("credential")?,
        passphrase: row.get("passphrase")?,
        region: row.get("region")?,
        os: row.get("os")?,
        kernel: row.get("kernel")?,
        collect_enabled: collect_int != 0,
        billing_amount: row.get("billing_amount")?,
        billing_currency: row
            .get::<_, Option<String>>("billing_currency")?
            .unwrap_or_else(|| "USD".to_string()),
        billing_cycle: row
            .get::<_, Option<String>>("billing_cycle")?
            .unwrap_or_else(|| "month".to_string()),
        expires_at: row.get("expires_at")?,
        status: row
            .get::<_, Option<String>>("status")?
            .unwrap_or_else(|| "unknown".to_string()),
        cpu: row.get("cpu")?,
        memory: row.get("memory")?,
        disk: row.get("disk")?,
        mem_total_kb: row.get("mem_total_kb")?,
        disk_total_kb: row.get("disk_total_kb")?,
        loadavg: row.get("loadavg")?,
        uptime: row.get("uptime")?,
        services_json: row.get("services_json")?,
        host_fingerprint: row.get("host_fingerprint")?,
        probed_at: row.get("probed_at")?,
        probe_error: row.get("probe_error")?,
        tags: row.get("tags")?,
        notes: row.get("notes")?,
        created_at: row.get("created_at")?,
        updated_at: row.get("updated_at")?,
    })
}

fn validate_server_input(input: &ServerInput) -> Result<(String, String, i64, String, String, Option<f64>, String, String, Option<String>), String> {
    let name = input.name.trim().to_string();
    if name.is_empty() {
        return Err("服务器名称不能为空".to_string());
    }
    let host = input.host.trim().to_string();
    if host.is_empty() || host.contains('\n') || host.contains('\r') {
        return Err("主机地址不能为空且不能包含换行".to_string());
    }
    let port = input.port.unwrap_or(22);
    if !(1..=65535).contains(&port) {
        return Err("SSH 端口必须在 1-65535 之间".to_string());
    }
    let username = input
        .username
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("root")
        .to_string();
    let auth_kind = match input.auth_kind.as_deref().map(str::trim) {
        None | Some("") | Some("password") => "password".to_string(),
        Some("key") => "key".to_string(),
        Some(other) => return Err(format!("不支持的认证方式：{}", other)),
    };
    let billing_amount = normalize_billing_amount(input.billing_amount)?;
    let billing_currency = normalize_currency(input.billing_currency.as_deref(), "USD");
    let billing_cycle = normalize_cycle(input.billing_cycle.as_deref(), "month");
    let expires_at = normalize_optional_day(input.expires_at.as_deref())?;
    Ok((
        name,
        host,
        port,
        username,
        auth_kind,
        billing_amount,
        billing_currency,
        billing_cycle,
        expires_at,
    ))
}

pub fn query_servers(conn: &Connection, search: Option<&str>) -> Result<Vec<ServerItem>, String> {
    let kw = search.map(str::trim).filter(|s| !s.is_empty());
    let mut sql = format!("SELECT {} FROM servers", SERVER_COLUMNS);
    let mut rows_out: Vec<ServerItem> = Vec::new();
    if let Some(q) = kw {
        sql.push_str(
            " WHERE name LIKE ?1 OR host LIKE ?1 OR COALESCE(region, '') LIKE ?1 OR COALESCE(tags, '') LIKE ?1 OR COALESCE(notes, '') LIKE ?1",
        );
        sql.push_str(" ORDER BY id DESC");
        let pattern = format!("%{}%", q);
        let mut stmt = conn.prepare(&sql).map_err(|e| e.to_string())?;
        let iter = stmt.query_map([pattern], map_server).map_err(|e| e.to_string())?;
        for r in iter {
            rows_out.push(r.map_err(|e| e.to_string())?);
        }
    } else {
        sql.push_str(" ORDER BY id DESC");
        let mut stmt = conn.prepare(&sql).map_err(|e| e.to_string())?;
        let iter = stmt.query_map([], map_server).map_err(|e| e.to_string())?;
        for r in iter {
            rows_out.push(r.map_err(|e| e.to_string())?);
        }
    }
    Ok(rows_out)
}

pub fn get_server_by_id(conn: &Connection, id: i64) -> Result<Option<ServerItem>, String> {
    let sql = format!("SELECT {} FROM servers WHERE id = ?1", SERVER_COLUMNS);
    match conn.query_row(&sql, [id], map_server) {
        Ok(item) => Ok(Some(item)),
        Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
        Err(e) => Err(e.to_string()),
    }
}

pub fn require_server_by_id(conn: &Connection, id: i64) -> Result<ServerItem, String> {
    get_server_by_id(conn, id)?.ok_or_else(|| "服务器不存在".to_string())
}

pub fn create_server(conn: &Connection, input: ServerInput) -> Result<ServerItem, String> {
    let (
        name,
        host,
        port,
        username,
        auth_kind,
        billing_amount,
        billing_currency,
        billing_cycle,
        expires_at,
    ) = validate_server_input(&input)?;
    let collect_int: i64 = if input.collect_enabled.unwrap_or(true) { 1 } else { 0 };
    conn.execute(
        "INSERT INTO servers
         (name, host, port, username, auth_kind, credential, passphrase,
          region, os, kernel, collect_enabled,
          billing_amount, billing_currency, billing_cycle, expires_at, tags, notes)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17)",
        params![
            name,
            host,
            port,
            username,
            auth_kind,
            normalize_optional(input.credential.as_deref()),
            normalize_optional(input.passphrase.as_deref()),
            normalize_optional(input.region.as_deref()),
            normalize_optional(input.os.as_deref()),
            normalize_optional(input.kernel.as_deref()),
            collect_int,
            billing_amount,
            billing_currency,
            billing_cycle,
            expires_at,
            normalize_optional(input.tags.as_deref()),
            normalize_optional(input.notes.as_deref()),
        ],
    )
    .map_err(|e| format!("创建服务器失败: {}", e))?;
    require_server_by_id(conn, conn.last_insert_rowid())
}

pub fn update_server(conn: &Connection, id: i64, input: ServerInput) -> Result<ServerItem, String> {
    let existing = require_server_by_id(conn, id)?;
    let (
        name,
        host,
        port,
        username,
        auth_kind,
        billing_amount,
        billing_currency,
        billing_cycle,
        expires_at,
    ) = validate_server_input(&input)?;
    let collect_int: i64 = if input.collect_enabled.unwrap_or(existing.collect_enabled) {
        1
    } else {
        0
    };
    let endpoint_changed = existing.host != host || existing.port != port;
    let next_fingerprint = if endpoint_changed {
        None
    } else {
        existing.host_fingerprint
    };
    conn.execute(
        "UPDATE servers
         SET name = ?1, host = ?2, port = ?3, username = ?4, auth_kind = ?5,
             credential = ?6, passphrase = ?7,
             region = ?8, os = ?9, kernel = ?10, collect_enabled = ?11,
             billing_amount = ?12, billing_currency = ?13, billing_cycle = ?14, expires_at = ?15,
             host_fingerprint = ?16, tags = ?17, notes = ?18, updated_at = CURRENT_TIMESTAMP
         WHERE id = ?19",
        params![
            name,
            host,
            port,
            username,
            auth_kind,
            normalize_optional(input.credential.as_deref()),
            normalize_optional(input.passphrase.as_deref()),
            normalize_optional(input.region.as_deref()),
            normalize_optional(input.os.as_deref()),
            normalize_optional(input.kernel.as_deref()),
            collect_int,
            billing_amount,
            billing_currency,
            billing_cycle,
            expires_at,
            next_fingerprint,
            normalize_optional(input.tags.as_deref()),
            normalize_optional(input.notes.as_deref()),
            id
        ],
    )
    .map_err(|e| format!("更新服务器失败: {}", e))?;
    require_server_by_id(conn, id)
}

pub fn delete_server(conn: &Connection, id: i64) -> Result<(), String> {
    let changed = conn
        .execute("DELETE FROM servers WHERE id = ?1", [id])
        .map_err(|e| e.to_string())?;
    if changed == 0 {
        return Err("服务器不存在".to_string());
    }
    Ok(())
}

pub fn save_server_probe_result(
    conn: &Connection,
    id: i64,
    update: &ServerProbeUpdate,
) -> Result<ServerItem, String> {
    let changed = conn
        .execute(
            "UPDATE servers
             SET status = ?1,
                 os = COALESCE(?2, os),
                 kernel = COALESCE(?3, kernel),
                 cpu = COALESCE(?4, cpu),
                 memory = COALESCE(?5, memory),
                 disk = COALESCE(?6, disk),
                 mem_total_kb = COALESCE(?7, mem_total_kb),
                 disk_total_kb = COALESCE(?8, disk_total_kb),
                 loadavg = COALESCE(?9, loadavg),
                 uptime = COALESCE(?10, uptime),
                 services_json = COALESCE(?11, services_json),
                 probe_error = ?12,
                 probed_at = CURRENT_TIMESTAMP,
                 updated_at = CURRENT_TIMESTAMP
             WHERE id = ?13",
            params![
                update.status,
                update.os,
                update.kernel,
                update.cpu,
                update.memory,
                update.disk,
                update.mem_total_kb,
                update.disk_total_kb,
                update.loadavg,
                update.uptime,
                update.services_json,
                update.probe_error,
                id
            ],
        )
        .map_err(|e| format!("保存探测结果失败: {}", e))?;
    if changed == 0 {
        return Err("服务器不存在".to_string());
    }
    require_server_by_id(conn, id)
}

pub fn set_server_host_fingerprint(
    conn: &Connection,
    id: i64,
    fingerprint: &str,
) -> Result<(), String> {
    let trimmed = fingerprint.trim();
    if trimmed.is_empty() {
        return Ok(());
    }
    conn.execute(
        "UPDATE servers SET host_fingerprint = ?1, updated_at = CURRENT_TIMESTAMP WHERE id = ?2",
        params![trimmed, id],
    )
    .map_err(|e| e.to_string())?;
    Ok(())
}

pub fn reset_server_host_fingerprint(conn: &Connection, id: i64) -> Result<ServerItem, String> {
    let changed = conn
        .execute(
            "UPDATE servers SET host_fingerprint = NULL, probe_error = NULL, updated_at = CURRENT_TIMESTAMP WHERE id = ?1",
            [id],
        )
        .map_err(|e| e.to_string())?;
    if changed == 0 {
        return Err("服务器不存在".to_string());
    }
    require_server_by_id(conn, id)
}

pub fn get_app_monitor_settings(conn: &Connection) -> Result<AppMonitorSettings, String> {
    let raw = crate::database::get_setting(conn, SETTING_SERVER_MONITOR_MINUTES)?;
    // 只有从未配置过的库使用默认周期，非法值不能授予自动采集许可。
    let parsed = match raw.as_deref() {
        None => 5,
        Some(value) => value.parse::<u64>().ok()
            .filter(|m| matches!(m, 0 | 1 | 5 | 15 | 30 | 60) && m.to_string() == value)
            .ok_or_else(|| "采集周期无效，请重新选择并保存".to_string())?,
    };
    Ok(AppMonitorSettings {
        server_monitor_minutes: parsed,
    })
}

pub fn save_app_monitor_settings(
    conn: &Connection,
    minutes: u64,
) -> Result<AppMonitorSettings, String> {
    if !matches!(minutes, 0 | 1 | 5 | 15 | 30 | 60) {
        return Err("采集周期只允许设为 0 / 1 / 5 / 15 / 30 / 60 分钟".to_string());
    }
    let expected = minutes.to_string();
    let tx = conn.unchecked_transaction().map_err(|e| format!("无法保存采集周期: {e}"))?;
    crate::database::set_setting(&tx, SETTING_SERVER_MONITOR_MINUTES, Some(&expected))?;
    // 在提交前核对原文。触发器静默忽略、改写或删除时，连同其副作用一起回滚。
    let actual = crate::database::get_setting(&tx, SETTING_SERVER_MONITOR_MINUTES)?;
    if tx.changes() != 1 || actual.as_deref() != Some(expected.as_str()) {
        return Err("采集周期写入校验失败，未保存".to_string());
    }
    tx.commit().map_err(|e| format!("采集周期未提交: {e}"))?;
    Ok(AppMonitorSettings { server_monitor_minutes: minutes })
}

// ─── 谷歌账号权益 / 反重力 / Colab 探针 (account_probes) ──────────

pub const SETTING_PROBE_AUTO_SYNC_STATUS: &str = "account_probe.auto_sync_status";
pub const SETTING_PROBE_RESPECT_MANUAL_STATUS: &str = "account_probe.respect_manual_status";
pub const SETTING_PROBE_OPEN_OAUTH_IN_ACCOUNT_BROWSER: &str =
    "account_probe.open_oauth_in_account_browser";
pub const SETTING_PROBE_BATCH_DELAY_MS: &str = "account_probe.batch_delay_ms";
pub const SETTING_PROBE_AUTO_REFRESH_HOURS: &str = "account_probe.auto_refresh_hours";

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct AccountProbeView {
    pub account_id: i64,
    pub has_gemini_oauth: bool,
    pub gemini_oauth_email: Option<String>,
    pub gemini_oauth_inherited: bool,
    pub has_colab_oauth: bool,
    pub colab_oauth_email: Option<String>,
    pub detected_status: Option<String>,
    pub detected_tier_id: Option<String>,
    pub detected_tier_name: Option<String>,
    pub detected_credits: Option<f64>,
    pub entitlement_source: Option<String>,
    pub antigravity_status: String,
    pub antigravity_reason_code: Option<String>,
    pub antigravity_message: Option<String>,
    pub antigravity_action_url: Option<String>,
    pub antigravity_checked_at: Option<String>,
    pub antigravity_preflight_status: Option<String>,
    pub colab_compute_units: Option<f64>,
    pub colab_consumption_rate: Option<f64>,
    pub colab_tier: Option<String>,
    pub colab_source: Option<String>,
    pub colab_error: Option<String>,
    pub colab_checked_at: Option<String>,
    pub browser_login_status: Option<String>,
    pub browser_login_checked_at: Option<String>,
    pub membership_plan: Option<String>,
    pub membership_expires_on: Option<String>,
    pub membership_renews_on: Option<String>,
    pub membership_channel: Option<String>,
    pub membership_auto_renew: Option<bool>,
    pub family_role: Option<String>,
    pub family_member_count: Option<i64>,
    pub membership_checked_at: Option<String>,
    pub flow_credits: Option<f64>,
    pub flow_subscription_credits: Option<f64>,
    pub flow_topup_credits: Option<f64>,
    pub flow_paygate_tier: Option<String>,
    pub flow_sku: Option<String>,
    pub flow_service_tier: Option<String>,
    pub flow_refresh_time: Option<String>,
    pub flow_status: Option<String>,
    pub flow_error: Option<String>,
    pub flow_checked_at: Option<String>,
    pub appeal_outcome: Option<String>,
    pub appeal_mode: Option<String>,
    pub appeal_message: Option<String>,
    pub appeal_checked_at: Option<String>,
    pub has_cookies: bool,
    pub cookie_count: i64,
    pub cookie_source: Option<String>,
    pub cookie_status: Option<String>,
    pub cookie_verified_email: Option<String>,
    pub cookie_source_path: Option<String>,
    pub cookie_updated_at: Option<String>,
    pub cookie_verified_at: Option<String>,
    pub manual_status_locked: bool,
    pub last_checked_at: Option<String>,
    pub last_error: Option<String>,
    pub updated_at: Option<String>,
}

impl AccountProbeView {
    #[allow(dead_code)]
    pub fn empty(account_id: i64) -> Self {
        Self {
            account_id,
            has_gemini_oauth: false,
            gemini_oauth_email: None,
            gemini_oauth_inherited: false,
            has_colab_oauth: false,
            colab_oauth_email: None,
            detected_status: None,
            detected_tier_id: None,
            detected_tier_name: None,
            detected_credits: None,
            entitlement_source: None,
            antigravity_status: "unknown".to_string(),
            antigravity_reason_code: None,
            antigravity_message: None,
            antigravity_action_url: None,
            antigravity_checked_at: None,
            antigravity_preflight_status: None,
            colab_compute_units: None,
            colab_consumption_rate: None,
            colab_tier: None,
            colab_source: None,
            colab_error: None,
            colab_checked_at: None,
            browser_login_status: None,
            browser_login_checked_at: None,
            membership_plan: None,
            membership_expires_on: None,
            membership_renews_on: None,
            membership_channel: None,
            membership_auto_renew: None,
            family_role: None,
            family_member_count: None,
            membership_checked_at: None,
            flow_credits: None,
            flow_subscription_credits: None,
            flow_topup_credits: None,
            flow_paygate_tier: None,
            flow_sku: None,
            flow_service_tier: None,
            flow_refresh_time: None,
            flow_status: None,
            flow_error: None,
            flow_checked_at: None,
            appeal_outcome: None,
            appeal_mode: None,
            appeal_message: None,
            appeal_checked_at: None,
            has_cookies: false,
            cookie_count: 0,
            cookie_source: None,
            cookie_status: None,
            cookie_verified_email: None,
            cookie_source_path: None,
            cookie_updated_at: None,
            cookie_verified_at: None,
            manual_status_locked: false,
            last_checked_at: None,
            last_error: None,
            updated_at: None,
        }
    }
}

#[derive(Debug, Serialize, Deserialize, Clone, PartialEq, Eq)]
pub struct AccountProbeSettings {
    pub auto_sync_status: bool,
    pub respect_manual_status: bool,
    pub open_oauth_in_account_browser: bool,
    pub batch_delay_ms: u64,
    pub auto_refresh_hours: u64,
}

impl Default for AccountProbeSettings {
    fn default() -> Self {
        Self {
            auto_sync_status: true,
            respect_manual_status: true,
            open_oauth_in_account_browser: true,
            batch_delay_ms: 2000,
            auto_refresh_hours: 0,
        }
    }
}

#[derive(Debug, Serialize, Deserialize, Clone, Default)]
pub struct AccountProbeSettingsInput {
    #[serde(default)]
    pub auto_sync_status: Option<bool>,
    #[serde(default)]
    pub respect_manual_status: Option<bool>,
    #[serde(default)]
    pub open_oauth_in_account_browser: Option<bool>,
    #[serde(default)]
    pub batch_delay_ms: Option<u64>,
    #[serde(default)]
    pub auto_refresh_hours: Option<u64>,
}

#[derive(Debug, Clone, Default)]
pub struct AccountAntigravityPatch {
    pub detected_status: Option<String>,
    pub detected_tier_id: Option<String>,
    pub detected_tier_name: Option<String>,
    pub detected_credits: Option<f64>,
    pub entitlement_source: Option<String>,
    pub antigravity_status: String,
    pub antigravity_reason_code: Option<String>,
    pub antigravity_message: Option<String>,
    pub antigravity_action_url: Option<String>,
    pub antigravity_checked_at: String,
    pub preflight_status: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct AccountMembershipPatch {
    pub membership_plan: Option<String>,
    pub membership_expires_on: Option<String>,
    pub membership_renews_on: Option<String>,
    pub membership_channel: Option<String>,
    pub membership_auto_renew: Option<bool>,
    pub family_role: Option<String>,
    pub family_member_count: Option<i64>,
    pub checked_at: String,
}

impl AccountMembershipPatch {
    pub(crate) fn membership_text(value: &Option<String>) -> Option<&str> {
        value.as_deref().map(str::trim).filter(|s| !s.is_empty())
    }

    pub fn has_membership(&self) -> bool {
        self.membership_auto_renew.is_some()
            || [
                &self.membership_plan,
                &self.membership_expires_on,
                &self.membership_renews_on,
                &self.membership_channel,
            ]
            .into_iter()
            .any(|value| Self::membership_text(value).is_some())
    }
}

#[allow(dead_code)]
#[derive(Debug, Clone, Default)]
pub struct AccountFlowPatch {
    pub flow_credits: Option<f64>,
    pub flow_subscription_credits: Option<f64>,
    pub flow_topup_credits: Option<f64>,
    pub flow_paygate_tier: Option<String>,
    pub flow_sku: Option<String>,
    pub flow_service_tier: Option<String>,
    pub flow_refresh_time: Option<String>,
    pub flow_status: Option<String>,
    pub flow_error: Option<String>,
    pub flow_checked_at: String,
    pub clear_credits_on_error: bool,
}

#[allow(dead_code)]
#[derive(Debug, Clone, Default)]
pub struct AccountAppealPatch {
    pub appeal_outcome: Option<String>,
    pub appeal_mode: Option<String>,
    pub appeal_message: Option<String>,
    pub appeal_checked_at: String,
}

#[allow(dead_code)]
#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct StoredAccountCookies {
    #[serde(skip)]
    pub(crate) revision: cookie_session::Revision,
    pub account_id: i64,
    pub cookies_json: String,
    pub source: String,
    pub source_path: Option<String>,
    pub verified_email: Option<String>,
    pub status: String,
    pub cookie_count: i64,
    pub extracted_at: Option<String>,
    pub last_verified_at: Option<String>,
    pub updated_at: Option<String>,
}

#[allow(dead_code)]
#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct AccountCookieSummary {
    pub account_id: i64,
    pub has_cookies: bool,
    pub source: Option<String>,
    pub source_path: Option<String>,
    pub verified_email: Option<String>,
    pub status: Option<String>,
    pub cookie_count: i64,
    pub extracted_at: Option<String>,
    pub last_verified_at: Option<String>,
    pub updated_at: Option<String>,
}

impl AccountCookieSummary {
    #[allow(dead_code)]
    pub fn empty(account_id: i64) -> Self {
        Self {
            account_id,
            has_cookies: false,
            source: None,
            source_path: None,
            verified_email: None,
            status: None,
            cookie_count: 0,
            extracted_at: None,
            last_verified_at: None,
            updated_at: None,
        }
    }
}

// ─── 协议全局设置 (app_settings: protocol.*) ──────────────────────

#[allow(dead_code)]
pub const SETTING_PROTOCOL_PROXY_URL: &str = "protocol.proxy_url";
#[allow(dead_code)]
pub const SETTING_PROTOCOL_ENABLED: &str = "protocol.enabled";
#[allow(dead_code)]
pub const SETTING_PROTOCOL_FALLBACK_TO_BROWSER: &str = "protocol.fallback_to_browser";
#[allow(dead_code)]
pub const SETTING_PROTOCOL_CONCURRENCY: &str = "protocol.concurrency";
#[allow(dead_code)]
pub const SETTING_PROTOCOL_REQUEST_TIMEOUT_SEC: &str = "protocol.request_timeout_sec";
#[allow(dead_code)]
pub const SETTING_PROTOCOL_FIREFOX_PROFILE_ROOT: &str = "protocol.firefox_profile_root";

#[allow(dead_code)]
#[derive(Debug, Serialize, Deserialize, Clone, PartialEq, Eq)]
pub struct ProtocolSettings {
    pub proxy_url: Option<String>,
    pub enabled: bool,
    pub fallback_to_browser: bool,
    pub concurrency: u32,
    pub request_timeout_sec: u64,
    pub firefox_profile_root: Option<String>,
}

impl Default for ProtocolSettings {
    fn default() -> Self {
        Self {
            proxy_url: None,
            enabled: true,
            fallback_to_browser: true,
            concurrency: 6,
            request_timeout_sec: 20,
            firefox_profile_root: None,
        }
    }
}

#[allow(dead_code)]
#[derive(Debug, Serialize, Deserialize, Clone, Default)]
pub struct ProtocolSettingsInput {
    #[serde(default)]
    pub proxy_url: Option<String>,
    #[serde(default)]
    pub enabled: Option<bool>,
    #[serde(default)]
    pub fallback_to_browser: Option<bool>,
    #[serde(default)]
    pub concurrency: Option<u32>,
    #[serde(default)]
    pub request_timeout_sec: Option<u64>,
    #[serde(default)]
    pub firefox_profile_root: Option<String>,
}

#[allow(dead_code)]
pub fn get_protocol_settings(conn: &Connection) -> Result<ProtocolSettings, String> {
    let defaults = ProtocolSettings::default();
    let proxy_url = crate::database::get_setting(conn, SETTING_PROTOCOL_PROXY_URL)?
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let enabled = parse_bool_setting(
        crate::database::get_setting(conn, SETTING_PROTOCOL_ENABLED)?,
        defaults.enabled,
    );
    let fallback_to_browser = parse_bool_setting(
        crate::database::get_setting(conn, SETTING_PROTOCOL_FALLBACK_TO_BROWSER)?,
        defaults.fallback_to_browser,
    );
    let concurrency = crate::database::get_setting(conn, SETTING_PROTOCOL_CONCURRENCY)?
        .as_deref()
        .and_then(|s| s.trim().parse::<u32>().ok())
        .map(|v| v.clamp(1, 20))
        .unwrap_or(defaults.concurrency);
    let request_timeout_sec =
        crate::database::get_setting(conn, SETTING_PROTOCOL_REQUEST_TIMEOUT_SEC)?
            .as_deref()
            .and_then(|s| s.trim().parse::<u64>().ok())
            .map(|v| v.clamp(5, 60))
            .unwrap_or(defaults.request_timeout_sec);
    let firefox_profile_root =
        crate::database::get_setting(conn, SETTING_PROTOCOL_FIREFOX_PROFILE_ROOT)?
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());

    Ok(ProtocolSettings {
        proxy_url,
        enabled,
        fallback_to_browser,
        concurrency,
        request_timeout_sec,
        firefox_profile_root,
    })
}

#[allow(dead_code)]
pub fn save_protocol_settings(
    conn: &Connection,
    input: &ProtocolSettingsInput,
) -> Result<ProtocolSettings, String> {
    if let Some(ref raw) = input.proxy_url {
        let normalized = crate::google_protocol::client::normalize_proxy_url(raw)?;
        crate::database::set_setting(conn, SETTING_PROTOCOL_PROXY_URL, normalized.as_deref())?;
    }
    if let Some(v) = input.enabled {
        crate::database::set_setting(
            conn,
            SETTING_PROTOCOL_ENABLED,
            Some(if v { "true" } else { "false" }),
        )?;
    }
    if let Some(v) = input.fallback_to_browser {
        crate::database::set_setting(
            conn,
            SETTING_PROTOCOL_FALLBACK_TO_BROWSER,
            Some(if v { "true" } else { "false" }),
        )?;
    }
    if let Some(v) = input.concurrency {
        let clamped = v.clamp(1, 20);
        crate::database::set_setting(
            conn,
            SETTING_PROTOCOL_CONCURRENCY,
            Some(&clamped.to_string()),
        )?;
    }
    if let Some(v) = input.request_timeout_sec {
        let clamped = v.clamp(5, 60);
        crate::database::set_setting(
            conn,
            SETTING_PROTOCOL_REQUEST_TIMEOUT_SEC,
            Some(&clamped.to_string()),
        )?;
    }
    if let Some(ref raw) = input.firefox_profile_root {
        let trimmed = raw.trim();
        let val = if trimmed.is_empty() {
            None
        } else {
            Some(trimmed)
        };
        crate::database::set_setting(conn, SETTING_PROTOCOL_FIREFOX_PROFILE_ROOT, val)?;
    }
    get_protocol_settings(conn)
}

// ─── 自动化全局设置 (app_settings: automation.*) ──────────────────

pub const SETTING_AUTOMATION_CONCURRENCY: &str = "automation.concurrency";
pub const SETTING_AUTOMATION_STAGGER_MS: &str = "automation.stagger_ms";
pub const SETTING_AUTOMATION_ITEM_DELAY_MS: &str = "automation.item_delay_ms";
pub const SETTING_AUTOMATION_HUMAN_TIMEOUT_SEC: &str = "automation.human_timeout_sec";
pub const SETTING_AUTOMATION_MAX_WAITING_HUMAN: &str = "automation.max_waiting_human";
pub const SETTING_AUTOMATION_CLOSE_BROWSER_AFTER_LOGIN: &str =
    "automation.close_browser_after_login";
pub const SETTING_AUTOMATION_ENABLE_1TOKEN_PREFLIGHT: &str = "automation.enable_1token_preflight";
pub const SETTING_AUTOMATION_ENABLE_MEMBERSHIP_SCAN: &str = "automation.enable_membership_scan";
pub const SETTING_AUTOMATION_SKIP_ALREADY_LOGGED_IN: &str = "automation.skip_already_logged_in";

#[derive(Debug, Serialize, Deserialize, Clone, PartialEq, Eq)]
pub struct AutomationSettings {
    pub concurrency: u32,
    pub stagger_ms: u64,
    pub item_delay_ms: u64,
    pub human_timeout_sec: u64,
    pub max_waiting_human: u32,
    pub close_browser_after_login: bool,
    pub enable_preflight: bool,
    pub enable_membership_scan: bool,
    pub skip_already_logged_in: bool,
}

impl Default for AutomationSettings {
    fn default() -> Self {
        Self {
            concurrency: 2,
            stagger_ms: 1500,
            item_delay_ms: 2000,
            human_timeout_sec: 300,
            max_waiting_human: 4,
            close_browser_after_login: true,
            enable_preflight: true,
            enable_membership_scan: false,
            skip_already_logged_in: true,
        }
    }
}

#[derive(Debug, Serialize, Deserialize, Clone, Default)]
pub struct AutomationSettingsInput {
    #[serde(default)]
    pub concurrency: Option<u32>,
    #[serde(default)]
    pub stagger_ms: Option<u64>,
    #[serde(default)]
    pub item_delay_ms: Option<u64>,
    #[serde(default)]
    pub human_timeout_sec: Option<u64>,
    #[serde(default)]
    pub max_waiting_human: Option<u32>,
    #[serde(default)]
    pub close_browser_after_login: Option<bool>,
    #[serde(default, alias = "enable_1token_preflight")]
    pub enable_preflight: Option<bool>,
    #[serde(default)]
    pub enable_membership_scan: Option<bool>,
    #[serde(default)]
    pub skip_already_logged_in: Option<bool>,
}

pub fn get_automation_settings(conn: &Connection) -> Result<AutomationSettings, String> {
    let defaults = AutomationSettings::default();
    let concurrency = crate::database::get_setting(conn, SETTING_AUTOMATION_CONCURRENCY)?
        .as_deref()
        .and_then(|s| s.trim().parse::<u32>().ok())
        .map(|v| v.clamp(1, 8))
        .unwrap_or(defaults.concurrency);
    let stagger_ms = crate::database::get_setting(conn, SETTING_AUTOMATION_STAGGER_MS)?
        .as_deref()
        .and_then(|s| s.trim().parse::<u64>().ok())
        .map(|v| v.clamp(300, 10000))
        .unwrap_or(defaults.stagger_ms);
    let item_delay_ms = crate::database::get_setting(conn, SETTING_AUTOMATION_ITEM_DELAY_MS)?
        .as_deref()
        .and_then(|s| s.trim().parse::<u64>().ok())
        .map(|v| v.clamp(500, 10000))
        .unwrap_or(defaults.item_delay_ms);
    let human_timeout_sec =
        crate::database::get_setting(conn, SETTING_AUTOMATION_HUMAN_TIMEOUT_SEC)?
            .as_deref()
            .and_then(|s| s.trim().parse::<u64>().ok())
            .map(|v| v.clamp(0, 3600))
            .unwrap_or(defaults.human_timeout_sec);
    let max_waiting_human =
        crate::database::get_setting(conn, SETTING_AUTOMATION_MAX_WAITING_HUMAN)?
            .as_deref()
            .and_then(|s| s.trim().parse::<u32>().ok())
            .map(|v| v.clamp(1, 8))
            .unwrap_or(defaults.max_waiting_human);
    let close_browser_after_login = parse_bool_setting(
        crate::database::get_setting(conn, SETTING_AUTOMATION_CLOSE_BROWSER_AFTER_LOGIN)?,
        defaults.close_browser_after_login,
    );
    let enable_preflight = parse_bool_setting(
        crate::database::get_setting(conn, SETTING_AUTOMATION_ENABLE_1TOKEN_PREFLIGHT)?,
        defaults.enable_preflight,
    );
    let enable_membership_scan = parse_bool_setting(
        crate::database::get_setting(conn, SETTING_AUTOMATION_ENABLE_MEMBERSHIP_SCAN)?,
        defaults.enable_membership_scan,
    );
    let skip_already_logged_in = parse_bool_setting(
        crate::database::get_setting(conn, SETTING_AUTOMATION_SKIP_ALREADY_LOGGED_IN)?,
        defaults.skip_already_logged_in,
    );

    Ok(AutomationSettings {
        concurrency,
        stagger_ms,
        item_delay_ms,
        human_timeout_sec,
        max_waiting_human,
        close_browser_after_login,
        enable_preflight,
        enable_membership_scan,
        skip_already_logged_in,
    })
}

pub fn save_automation_settings(
    conn: &Connection,
    input: &AutomationSettingsInput,
) -> Result<AutomationSettings, String> {
    if let Some(v) = input.concurrency {
        let clamped = v.clamp(1, 8);
        crate::database::set_setting(
            conn,
            SETTING_AUTOMATION_CONCURRENCY,
            Some(&clamped.to_string()),
        )?;
    }
    if let Some(v) = input.stagger_ms {
        let clamped = v.clamp(300, 10000);
        crate::database::set_setting(
            conn,
            SETTING_AUTOMATION_STAGGER_MS,
            Some(&clamped.to_string()),
        )?;
    }
    if let Some(v) = input.item_delay_ms {
        let clamped = v.clamp(500, 10000);
        crate::database::set_setting(
            conn,
            SETTING_AUTOMATION_ITEM_DELAY_MS,
            Some(&clamped.to_string()),
        )?;
    }
    if let Some(v) = input.human_timeout_sec {
        let clamped = v.clamp(0, 3600);
        crate::database::set_setting(
            conn,
            SETTING_AUTOMATION_HUMAN_TIMEOUT_SEC,
            Some(&clamped.to_string()),
        )?;
    }
    if let Some(v) = input.max_waiting_human {
        let clamped = v.clamp(1, 8);
        crate::database::set_setting(
            conn,
            SETTING_AUTOMATION_MAX_WAITING_HUMAN,
            Some(&clamped.to_string()),
        )?;
    }
    if let Some(v) = input.close_browser_after_login {
        crate::database::set_setting(
            conn,
            SETTING_AUTOMATION_CLOSE_BROWSER_AFTER_LOGIN,
            Some(if v { "true" } else { "false" }),
        )?;
    }
    if let Some(v) = input.enable_preflight {
        crate::database::set_setting(
            conn,
            SETTING_AUTOMATION_ENABLE_1TOKEN_PREFLIGHT,
            Some(if v { "true" } else { "false" }),
        )?;
    }
    if let Some(v) = input.enable_membership_scan {
        crate::database::set_setting(
            conn,
            SETTING_AUTOMATION_ENABLE_MEMBERSHIP_SCAN,
            Some(if v { "true" } else { "false" }),
        )?;
    }
    if let Some(v) = input.skip_already_logged_in {
        crate::database::set_setting(
            conn,
            SETTING_AUTOMATION_SKIP_ALREADY_LOGGED_IN,
            Some(if v { "true" } else { "false" }),
        )?;
    }
    get_automation_settings(conn)
}

#[derive(Debug, Clone, Default)]
pub struct AccountColabPatch {
    pub colab_compute_units: Option<f64>,
    pub colab_consumption_rate: Option<f64>,
    pub colab_tier: Option<String>,
    pub colab_source: Option<String>,
    pub colab_error: Option<String>,
    pub colab_checked_at: String,
    pub clear_balance_on_error: bool,
}

fn parse_bool_setting(raw: Option<String>, default_val: bool) -> bool {
    match raw.as_deref().map(|s| s.trim().to_ascii_lowercase()).as_deref() {
        Some("true" | "1" | "yes" | "on") => true,
        Some("false" | "0" | "no" | "off") => false,
        _ => default_val,
    }
}

pub fn get_account_probe_settings(conn: &Connection) -> Result<AccountProbeSettings, String> {
    let defaults = AccountProbeSettings::default();
    let auto_sync_status = parse_bool_setting(
        crate::database::get_setting(conn, SETTING_PROBE_AUTO_SYNC_STATUS)?,
        defaults.auto_sync_status,
    );
    let respect_manual_status = parse_bool_setting(
        crate::database::get_setting(conn, SETTING_PROBE_RESPECT_MANUAL_STATUS)?,
        defaults.respect_manual_status,
    );
    let open_oauth_in_account_browser = parse_bool_setting(
        crate::database::get_setting(conn, SETTING_PROBE_OPEN_OAUTH_IN_ACCOUNT_BROWSER)?,
        defaults.open_oauth_in_account_browser,
    );
    let batch_delay_ms = crate::database::get_setting(conn, SETTING_PROBE_BATCH_DELAY_MS)?
        .as_deref()
        .and_then(|s| s.trim().parse::<u64>().ok())
        .map(|v| v.clamp(500, 10000))
        .unwrap_or(defaults.batch_delay_ms);
    let auto_refresh_hours = crate::database::get_setting(conn, SETTING_PROBE_AUTO_REFRESH_HOURS)?
        .as_deref()
        .and_then(|s| s.trim().parse::<u64>().ok())
        .filter(|h| matches!(h, 0 | 12 | 24 | 48))
        .unwrap_or(defaults.auto_refresh_hours);

    Ok(AccountProbeSettings {
        auto_sync_status,
        respect_manual_status,
        open_oauth_in_account_browser,
        batch_delay_ms,
        auto_refresh_hours,
    })
}

pub fn save_account_probe_settings(
    conn: &Connection,
    input: &AccountProbeSettingsInput,
) -> Result<AccountProbeSettings, String> {
    if let Some(v) = input.auto_sync_status {
        crate::database::set_setting(
            conn,
            SETTING_PROBE_AUTO_SYNC_STATUS,
            Some(if v { "true" } else { "false" }),
        )?;
    }
    if let Some(v) = input.respect_manual_status {
        crate::database::set_setting(
            conn,
            SETTING_PROBE_RESPECT_MANUAL_STATUS,
            Some(if v { "true" } else { "false" }),
        )?;
    }
    if let Some(v) = input.open_oauth_in_account_browser {
        crate::database::set_setting(
            conn,
            SETTING_PROBE_OPEN_OAUTH_IN_ACCOUNT_BROWSER,
            Some(if v { "true" } else { "false" }),
        )?;
    }
    if let Some(ms) = input.batch_delay_ms {
        if !(500..=10000).contains(&ms) {
            return Err("批量防风控间隔必须在 500 ~ 10000 毫秒之间".to_string());
        }
        crate::database::set_setting(conn, SETTING_PROBE_BATCH_DELAY_MS, Some(&ms.to_string()))?;
    }
    if let Some(hours) = input.auto_refresh_hours {
        if !matches!(hours, 0 | 12 | 24 | 48) {
            return Err("自动静默刷新周期只允许设为 0（关闭）/ 12 / 24 / 48 小时".to_string());
        }
        crate::database::set_setting(
            conn,
            SETTING_PROBE_AUTO_REFRESH_HOURS,
            Some(&hours.to_string()),
        )?;
    }
    get_account_probe_settings(conn)
}

fn parse_stored_oauth_email(raw: Option<&str>) -> (bool, Option<String>) {
    let Some(text) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return (false, None);
    };
    match serde_json::from_str::<crate::ai_quota::StoredOAuthTokens>(text) {
        Ok(tok) => (true, tok.email),
        Err(_) => (false, None),
    }
}

fn token_email_matches_account(token_email: Option<&str>, account_email: &str) -> bool {
    let target = account_email.trim().to_ascii_lowercase();
    if target.is_empty() {
        return true;
    }
    let Some(tok_em) = token_email.map(str::trim).filter(|s| !s.is_empty()) else {
        return true;
    };
    tok_em.to_ascii_lowercase() == target
}

fn find_inherited_gemini_token_for_account(
    conn: &Connection,
    account_id: i64,
    account_email: &str,
) -> Option<(i64, crate::ai_quota::StoredOAuthTokens)> {
    // 1. 优先匹配显式绑定 google_account_id 的 Gemini 订阅（校验令牌邮箱一致，防止跨账号串号污染）
    if let Ok(mut stmt) = conn.prepare(
        "SELECT id, oauth_token_json FROM ai_subscriptions
         WHERE google_account_id = ?1
           AND LOWER(COALESCE(oauth_provider, '')) = 'gemini'
           AND oauth_token_json IS NOT NULL AND TRIM(oauth_token_json) != ''
         ORDER BY updated_at DESC, id DESC",
    ) {
        if let Ok(rows) = stmt.query_map([account_id], |r| {
            Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))
        }) {
            for item in rows.flatten() {
                if let Ok(tok) = serde_json::from_str::<crate::ai_quota::StoredOAuthTokens>(&item.1)
                {
                    if token_email_matches_account(tok.email.as_deref(), account_email) {
                        return Some((item.0, tok));
                    }
                }
            }
        }
    }

    // 2. 兜底匹配同邮箱的 Gemini 订阅
    let clean_email = account_email.trim().to_ascii_lowercase();
    if clean_email.is_empty() {
        return None;
    }
    if let Ok(mut stmt2) = conn.prepare(
        "SELECT id, oauth_token_json FROM ai_subscriptions
         WHERE LOWER(COALESCE(oauth_provider, '')) = 'gemini'
           AND LOWER(TRIM(COALESCE(account_email, ''))) = ?1
           AND oauth_token_json IS NOT NULL AND TRIM(oauth_token_json) != ''
         ORDER BY updated_at DESC, id DESC",
    ) {
        if let Ok(rows) = stmt2.query_map([clean_email], |r| {
            Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))
        }) {
            for item in rows.flatten() {
                if let Ok(tok) = serde_json::from_str::<crate::ai_quota::StoredOAuthTokens>(&item.1)
                {
                    if token_email_matches_account(tok.email.as_deref(), account_email) {
                        return Some((item.0, tok));
                    }
                }
            }
        }
    }
    None
}

fn is_oauth_entitlement(source: Option<&str>, status: Option<&str>) -> bool {
    matches!(status, Some("inactive" | "pro" | "ultra_lite" | "ultra"))
        && source.is_some_and(|s| {
            s.trim().eq_ignore_ascii_case("cloud_code_oauth")
                || s.trim().eq_ignore_ascii_case("ai_subscription_sync")
        })
}

fn map_account_probe_row(row: &Row) -> rusqlite::Result<(AccountProbeView, String)> {
    let account_id: i64 = row.get("account_id")?;
    let account_email: String = row.get("account_email")?;
    let gemini_raw: Option<String> = row.get("gemini_oauth_json")?;
    let colab_raw: Option<String> = row.get("colab_oauth_json")?;
    let (has_gemini_oauth, gemini_oauth_email) = parse_stored_oauth_email(gemini_raw.as_deref());
    let (has_colab_oauth, colab_oauth_email) = parse_stored_oauth_email(colab_raw.as_deref());

    let mut view = AccountProbeView {
        account_id,
        has_gemini_oauth,
        gemini_oauth_email,
        gemini_oauth_inherited: false,
        has_colab_oauth,
        colab_oauth_email,
        detected_status: row.get("detected_status")?,
        detected_tier_id: row.get("detected_tier_id")?,
        detected_tier_name: row.get("detected_tier_name")?,
        detected_credits: row.get("detected_credits")?,
        entitlement_source: row.get("entitlement_source")?,
        antigravity_status: row
            .get::<_, Option<String>>("antigravity_status")?
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "unknown".to_string()),
        antigravity_reason_code: row.get("antigravity_reason_code")?,
        antigravity_message: row.get("antigravity_message")?,
        antigravity_action_url: row.get("antigravity_action_url")?,
        antigravity_checked_at: row.get("antigravity_checked_at")?,
        antigravity_preflight_status: row.get("antigravity_preflight_status")?,
        colab_compute_units: row.get("colab_compute_units")?,
        colab_consumption_rate: row.get("colab_consumption_rate")?,
        colab_tier: row.get("colab_tier")?,
        colab_source: row.get("colab_source")?,
        colab_error: row.get("colab_error")?,
        colab_checked_at: row.get("colab_checked_at")?,
        browser_login_status: row.get("browser_login_status")?,
        browser_login_checked_at: row.get("browser_login_checked_at")?,
        membership_plan: row.get("membership_plan")?,
        membership_expires_on: row.get("membership_expires_on")?,
        membership_renews_on: row.get("membership_renews_on")?,
        membership_channel: row.get("membership_channel")?,
        membership_auto_renew: row.get("membership_auto_renew")?,
        family_role: row.get("family_role")?,
        family_member_count: row.get("family_member_count")?,
        membership_checked_at: row.get("membership_checked_at")?,
        flow_credits: row.get("flow_credits")?,
        flow_subscription_credits: row.get("flow_subscription_credits")?,
        flow_topup_credits: row.get("flow_topup_credits")?,
        flow_paygate_tier: row.get("flow_paygate_tier")?,
        flow_sku: row.get("flow_sku")?,
        flow_service_tier: row.get("flow_service_tier")?,
        flow_refresh_time: row.get("flow_refresh_time")?,
        flow_status: row.get("flow_status")?,
        flow_error: row.get("flow_error")?,
        flow_checked_at: row.get("flow_checked_at")?,
        appeal_outcome: row.get("appeal_outcome")?,
        appeal_mode: row.get("appeal_mode")?,
        appeal_message: row.get("appeal_message")?,
        appeal_checked_at: row.get("appeal_checked_at")?,
        has_cookies: row.get::<_, Option<i64>>("has_cookies")?.unwrap_or(0) != 0,
        cookie_count: row.get::<_, Option<i64>>("cookie_count")?.unwrap_or(0),
        cookie_source: row.get("cookie_source")?,
        cookie_status: row.get("cookie_status")?,
        cookie_verified_email: row.get("cookie_verified_email")?,
        cookie_source_path: row.get("cookie_source_path")?,
        cookie_updated_at: row.get("cookie_updated_at")?,
        cookie_verified_at: row.get("cookie_verified_at")?,
        manual_status_locked: row.get::<_, Option<i64>>("manual_status_locked")?.unwrap_or(0) != 0,
        last_checked_at: row.get("last_checked_at")?,
        last_error: row.get("last_error")?,
        updated_at: row.get("updated_at")?,
    };
    // 旧库及备份可能含网页推断的等级；只过滤读模型，不修改原始历史与订阅账期。
    if !is_oauth_entitlement(view.entitlement_source.as_deref(), view.detected_status.as_deref()) {
        view.detected_status = None;
        view.detected_tier_id = None;
        view.detected_tier_name = None;
        view.detected_credits = None;
        view.entitlement_source = None;
    }
    Ok((view, account_email))
}

fn enrich_inherited_gemini_flag(conn: &Connection, view: &mut AccountProbeView, email: &str) {
    if !view.has_gemini_oauth {
        if let Some((_, tok)) = find_inherited_gemini_token_for_account(conn, view.account_id, email)
        {
            view.has_gemini_oauth = true;
            view.gemini_oauth_inherited = true;
            view.gemini_oauth_email = tok.email.or_else(|| Some(email.to_string()));
        }
    }
}

pub fn query_account_probes(
    conn: &Connection,
    account_ids: Option<&[i64]>,
) -> Result<Vec<AccountProbeView>, String> {
    query_account_probe_views(conn, account_ids, true)
}

fn query_account_probe_views(
    conn: &Connection,
    account_ids: Option<&[i64]>,
    include_cookie_summary: bool,
) -> Result<Vec<AccountProbeView>, String> {
    let mut result: Vec<AccountProbeView> = Vec::new();
    // 纯 OAuth 查询不访问 Cookie 表，摘要由独立的列表刷新提供。
    let cookie_join = if include_cookie_summary {
        "LEFT JOIN account_cookies c ON c.account_id = a.id"
    } else {
        "CROSS JOIN (SELECT NULL AS account_id, NULL AS cookies_json, NULL AS cookie_count,
            NULL AS source, NULL AS status, NULL AS verified_email, NULL AS source_path,
            NULL AS updated_at, NULL AS last_verified_at) c"
    };
    let sql_base = format!("
        SELECT a.id AS account_id, a.email AS account_email,
               p.gemini_oauth_json, p.colab_oauth_json,
               p.detected_status, p.detected_tier_id, p.detected_tier_name, p.detected_credits,
               p.entitlement_source,
               p.antigravity_status, p.antigravity_reason_code, p.antigravity_message,
               p.antigravity_action_url, p.antigravity_checked_at, p.antigravity_preflight_status,
               p.colab_compute_units, p.colab_consumption_rate, p.colab_tier,
               p.colab_source, p.colab_error, p.colab_checked_at,
               p.browser_login_status, p.browser_login_checked_at,
               p.membership_plan, p.family_role, p.family_member_count, p.membership_checked_at,
               p.membership_expires_on, p.membership_renews_on, p.membership_channel, p.membership_auto_renew,
               p.flow_credits, p.flow_subscription_credits, p.flow_topup_credits,
               p.flow_paygate_tier, p.flow_sku, p.flow_service_tier, p.flow_refresh_time,
               p.flow_status, p.flow_error, p.flow_checked_at,
               p.appeal_outcome, p.appeal_mode, p.appeal_message, p.appeal_checked_at,
               CASE WHEN c.account_id IS NOT NULL AND TRIM(COALESCE(c.cookies_json, '')) != '' THEN 1 ELSE 0 END AS has_cookies,
               COALESCE(c.cookie_count, 0) AS cookie_count,
               c.source AS cookie_source,
               c.status AS cookie_status,
               c.verified_email AS cookie_verified_email,
               c.source_path AS cookie_source_path,
               c.updated_at AS cookie_updated_at,
               c.last_verified_at AS cookie_verified_at,
               p.manual_status_locked, p.last_checked_at, p.last_error, p.updated_at
        FROM accounts a
        LEFT JOIN account_probes p ON p.account_id = a.id
        {cookie_join}
        WHERE a.deleted_at IS NULL
    ");

    if let Some(ids) = account_ids {
        if ids.is_empty() {
            return Ok(result);
        }
        let placeholders = vec!["?"; ids.len()].join(", ");
        let sql = format!("{} AND a.id IN ({}) ORDER BY a.id ASC", sql_base, placeholders);
        let mut stmt = conn.prepare(&sql).map_err(|e| e.to_string())?;
        let params: Vec<&dyn rusqlite::ToSql> = ids.iter().map(|id| id as &dyn rusqlite::ToSql).collect();
        let rows = stmt
            .query_map(params.as_slice(), map_account_probe_row)
            .map_err(|e| e.to_string())?;
        for row in rows {
            let (mut view, email) = row.map_err(|e| e.to_string())?;
            enrich_inherited_gemini_flag(conn, &mut view, &email);
            result.push(view);
        }
    } else {
        let sql = format!("{} ORDER BY a.id ASC", sql_base);
        let mut stmt = conn.prepare(&sql).map_err(|e| e.to_string())?;
        let rows = stmt
            .query_map([], map_account_probe_row)
            .map_err(|e| e.to_string())?;
        for row in rows {
            let (mut view, email) = row.map_err(|e| e.to_string())?;
            enrich_inherited_gemini_flag(conn, &mut view, &email);
            result.push(view);
        }
    }

    Ok(result)
}

pub fn get_account_probe_by_id(
    conn: &Connection,
    account_id: i64,
) -> Result<AccountProbeView, String> {
    get_probe_snapshot(conn, account_id, true)
}

pub(crate) fn get_probe_snapshot(
    conn: &Connection,
    account_id: i64,
    include_cookie_summary: bool,
) -> Result<AccountProbeView, String> {
    let mut items = query_account_probe_views(conn, Some(&[account_id]), include_cookie_summary)?;
    items
        .pop()
        .ok_or_else(|| "账号不存在或已删除".to_string())
}

fn ensure_account_probe_row(conn: &Connection, account_id: i64) -> Result<(), String> {
    let exists: i64 = conn
        .query_row(
            "SELECT COUNT(1) FROM accounts WHERE id = ?1 AND deleted_at IS NULL",
            [account_id],
            |r| r.get(0),
        )
        .map_err(|e| e.to_string())?;
    if exists == 0 {
        return Err("账号不存在或已删除".to_string());
    }
    conn.execute(
        "INSERT OR IGNORE INTO account_probes (account_id) VALUES (?1)",
        [account_id],
    )
    .map_err(|e| e.to_string())?;
    Ok(())
}

pub fn save_account_oauth_tokens(
    conn: &Connection,
    account_id: i64,
    provider: &str,
    tokens: &crate::ai_quota::StoredOAuthTokens,
) -> Result<AccountProbeView, String> {
    ensure_account_probe_row(conn, account_id)?;
    let json = serde_json::to_string(tokens).map_err(|e| e.to_string())?;
    match provider {
        "gemini" => {
            conn.execute(
                "UPDATE account_probes
                 SET gemini_oauth_json = ?1, last_error = NULL, updated_at = CURRENT_TIMESTAMP
                 WHERE account_id = ?2",
                params![json, account_id],
            )
            .map_err(|e| e.to_string())?;
        }
        "colab" => {
            conn.execute(
                "UPDATE account_probes
                 SET colab_oauth_json = ?1, colab_error = NULL, updated_at = CURRENT_TIMESTAMP
                 WHERE account_id = ?2",
                params![json, account_id],
            )
            .map_err(|e| e.to_string())?;
        }
        _ => return Err("不支持的账号授权类型".to_string()),
    }
    get_account_probe_by_id(conn, account_id)
}

pub fn disconnect_account_oauth(
    conn: &Connection,
    account_id: i64,
    provider: &str,
) -> Result<AccountProbeView, String> {
    ensure_account_probe_row(conn, account_id)?;
    match provider {
        "gemini" => {
            conn.execute(
                "UPDATE account_probes SET gemini_oauth_json = NULL, updated_at = CURRENT_TIMESTAMP WHERE account_id = ?1",
                [account_id],
            )
            .map_err(|e| e.to_string())?;
        }
        "colab" => {
            conn.execute(
                "UPDATE account_probes SET colab_oauth_json = NULL, updated_at = CURRENT_TIMESTAMP WHERE account_id = ?1",
                [account_id],
            )
            .map_err(|e| e.to_string())?;
        }
        "all" => {
            conn.execute(
                "UPDATE account_probes SET gemini_oauth_json = NULL, colab_oauth_json = NULL, updated_at = CURRENT_TIMESTAMP WHERE account_id = ?1",
                [account_id],
            )
            .map_err(|e| e.to_string())?;
        }
        _ => return Err("不支持的账号授权类型".to_string()),
    }
    get_account_probe_by_id(conn, account_id)
}

/// 账号自有授权在请求开始时的归属，以及当时的原始令牌。
pub(crate) struct AccountOAuthOrigin {
    account_id: i64,
    provider: &'static str,
    generation: Vec<u8>,
    seq: i64,
    start: crate::ai_quota::StoredOAuthTokens,
}

pub(crate) enum GeminiRequestOrigin {
    Own(AccountOAuthOrigin),
    Inherited(AiOAuthOrigin, crate::ai_quota::StoredOAuthTokens),
}

// 与 ai_oauth_origin 相同：须在读取起始令牌的同一短事务内登记。
fn account_oauth_origin(
    conn: &Connection,
    account_id: i64,
    provider: &'static str,
    tokens: &crate::ai_quota::StoredOAuthTokens,
) -> Result<AccountOAuthOrigin, String> {
    let (generation, seq) = conn
        .query_row(
            "INSERT INTO temp.account_oauth_origin
                (account_id, provider, generation, digest, issued_seq, applied_seq)
             VALUES (?1, ?2, randomblob(16), ?3, 1, 0)
             ON CONFLICT(account_id, provider) DO UPDATE SET
                generation = CASE WHEN digest = excluded.digest THEN generation ELSE excluded.generation END,
                digest = excluded.digest,
                issued_seq = issued_seq + 1
             RETURNING generation, issued_seq",
            params![account_id, provider, credential_digest(tokens)],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .map_err(|e| e.to_string())?;
    Ok(AccountOAuthOrigin { account_id, provider, generation, seq, start: tokens.clone() })
}

/// 仅真实探测请求登记授权来源，普通查询不登记。
pub(crate) fn resolve_account_gemini_request(
    conn: &Connection,
    account_id: i64,
) -> Result<Option<(crate::ai_quota::StoredOAuthTokens, GeminiRequestOrigin)>, String> {
    let tx = conn.unchecked_transaction().map_err(|e| e.to_string())?;
    let Some((tokens, inherited)) = resolve_account_gemini_tokens(&tx, account_id)? else {
        return Ok(None);
    };
    let origin = match inherited {
        Some(id) => {
            let refresh = SubscriptionRefreshGuard::acquire(id)?;
            GeminiRequestOrigin::Inherited(ai_oauth_origin(&tx, refresh, &tokens)?, tokens.clone())
        }
        None => GeminiRequestOrigin::Own(account_oauth_origin(&tx, account_id, "gemini", &tokens)?),
    };
    tx.commit().map_err(|e| e.to_string())?;
    Ok(Some((tokens, origin)))
}

pub(crate) fn resolve_account_colab_request(
    conn: &Connection,
    account_id: i64,
) -> Result<Option<(crate::ai_quota::StoredOAuthTokens, AccountOAuthOrigin)>, String> {
    let tx = conn.unchecked_transaction().map_err(|e| e.to_string())?;
    let Some(tokens) = get_account_colab_tokens(&tx, account_id)? else {
        return Ok(None);
    };
    let origin = account_oauth_origin(&tx, account_id, "colab", &tokens)?;
    tx.commit().map_err(|e| e.to_string())?;
    Ok(Some((tokens, origin)))
}

pub(crate) enum AccountOAuthWrite {
    AuthorizationChanged,
    // 可能已保存合法轮换：调用方仍须提交事务，但不得写入检测结果。
    Stale,
    Current,
}

/// 核对授权归属并保存合法轮换，返回本次检测结果能否写入。
/// 调用方须在同一事务内写入检测结果。账号在回收站时仍保存轮换，否则恢复后授权失效。
pub(crate) fn save_account_oauth_rotation(
    tx: &rusqlite::Transaction<'_>,
    origin: &AccountOAuthOrigin,
    expected_email: &str,
    updated: &crate::ai_quota::StoredOAuthTokens,
    checked_at: &str,
    failed: bool,
) -> Result<AccountOAuthWrite, String> {
    let (token_col, checked_col) = match origin.provider {
        "gemini" => ("gemini_oauth_json", "antigravity_checked_at"),
        _ => ("colab_oauth_json", "colab_checked_at"),
    };
    let current = tx
        .query_row(
            &format!(
                "SELECT p.{token_col}, o.digest, o.issued_seq, o.applied_seq
                 FROM account_probes p
                 JOIN accounts a ON a.id = p.account_id
                 JOIN temp.account_oauth_origin o ON o.account_id = p.account_id AND o.provider = ?2
                 WHERE p.account_id = ?1 AND o.generation = ?3
                   AND LOWER(TRIM(a.email)) = LOWER(TRIM(?4))"
            ),
            params![origin.account_id, origin.provider, origin.generation, expected_email],
            |row| {
                Ok((
                    row.get::<_, Option<String>>(0)?,
                    row.get::<_, Vec<u8>>(1)?,
                    row.get::<_, i64>(2)?,
                    row.get::<_, i64>(3)?,
                ))
            },
        )
        .optional()
        .map_err(|e| e.to_string())?;
    let Some((Some(raw), digest, issued_seq, applied_seq)) = current else {
        return Ok(AccountOAuthWrite::AuthorizationChanged);
    };
    let Ok(stored) = serde_json::from_str::<crate::ai_quota::StoredOAuthTokens>(&raw) else {
        return Ok(AccountOAuthWrite::AuthorizationChanged);
    };
    if digest.as_slice() != credential_digest(&stored) {
        return Ok(AccountOAuthWrite::AuthorizationChanged);
    }

    let Some((mut merged, result_is_current)) =
        merge_ai_oauth_tokens(&origin.start, updated, &stored)
    else {
        return Ok(AccountOAuthWrite::Stale);
    };
    // 序号只区分同一授权的多路请求；Cookie 检测和订阅联动也会写结果，还须比较检测时间。
    let stale = origin.seq < applied_seq
        || (failed && !result_is_current)
        || !newer_probe(tx, origin.account_id, checked_col, checked_at)?;
    let changed = credential_digest(&merged) != credential_digest(&stored);
    if stale {
        merged.email = stored.email.clone();
        merged.plan = stored.plan.clone();
        merged.project_id = stored.project_id.clone();
        merged.is_gcp_tos = stored.is_gcp_tos;
    }
    let saved = if changed || !(stale || failed) {
        write_account_oauth_json(tx, origin.account_id, token_col, &merged)?;
        &merged
    } else {
        &stored
    };
    tx.execute(
        "INSERT OR REPLACE INTO temp.account_oauth_origin
            (account_id, provider, generation, digest, issued_seq, applied_seq)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params![
            origin.account_id,
            origin.provider,
            origin.generation,
            credential_digest(saved),
            issued_seq,
            if stale { applied_seq } else { origin.seq },
        ],
    )
    .map_err(|e| e.to_string())?;
    Ok(if stale { AccountOAuthWrite::Stale } else { AccountOAuthWrite::Current })
}

// 只更新仍存在的授权，不让已断开的令牌复活。
fn write_account_oauth_json(
    conn: &Connection,
    account_id: i64,
    token_col: &str,
    tokens: &crate::ai_quota::StoredOAuthTokens,
) -> Result<(), String> {
    let json = serde_json::to_string(tokens).map_err(|e| e.to_string())?;
    conn.execute(
        &format!(
            "UPDATE account_probes SET {token_col} = ?1, updated_at = CURRENT_TIMESTAMP
             WHERE account_id = ?2 AND TRIM(COALESCE({token_col}, '')) != ''"
        ),
        params![json, account_id],
    )
    .map_err(|e| e.to_string())?;
    Ok(())
}

pub fn resolve_account_gemini_tokens(
    conn: &Connection,
    account_id: i64,
) -> Result<Option<(crate::ai_quota::StoredOAuthTokens, Option<i64>)>, String> {
    let account = crate::database::get_account_by_id(conn, account_id)?;
    let own_raw: Option<String> = conn
        .query_row(
            "SELECT gemini_oauth_json FROM account_probes WHERE account_id = ?1",
            [account_id],
            |r| r.get(0),
        )
        .ok()
        .flatten();
    if let Some(raw) = own_raw.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        if let Ok(tok) = serde_json::from_str::<crate::ai_quota::StoredOAuthTokens>(raw) {
            return Ok(Some((tok, None)));
        }
    }
    if let Some((sub_id, tok)) =
        find_inherited_gemini_token_for_account(conn, account_id, &account.email)
    {
        return Ok(Some((tok, Some(sub_id))));
    }
    Ok(None)
}

pub fn get_account_colab_tokens(
    conn: &Connection,
    account_id: i64,
) -> Result<Option<crate::ai_quota::StoredOAuthTokens>, String> {
    let raw: Option<String> = conn
        .query_row(
            "SELECT colab_oauth_json FROM account_probes WHERE account_id = ?1",
            [account_id],
            |r| r.get(0),
        )
        .ok()
        .flatten();
    let Some(text) = raw.as_deref().map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    serde_json::from_str::<crate::ai_quota::StoredOAuthTokens>(text)
        .map(Some)
        .map_err(|_| "已保存的 Colab OAuth 令牌损坏，请重新授权".to_string())
}

pub fn verify_account_email_unchanged(
    conn: &Connection,
    account_id: i64,
    expected_email: &str,
) -> Result<bool, String> {
    let current_email: Option<String> = conn
        .query_row(
            "SELECT email FROM accounts WHERE id = ?1 AND deleted_at IS NULL",
            [account_id],
            |r| r.get(0),
        )
        .optional()
        .map_err(|e| e.to_string())?;
    Ok(current_email
        .as_deref()
        .is_some_and(|em| em.trim().eq_ignore_ascii_case(expected_email.trim())))
}

#[cfg(test)]
pub fn has_own_account_oauth_token(conn: &Connection, account_id: i64, provider: &str) -> bool {
    let col = match provider {
        "gemini" => "gemini_oauth_json",
        "colab" => "colab_oauth_json",
        _ => return false,
    };
    let sql = format!("SELECT {} FROM account_probes WHERE account_id = ?1", col);
    conn.query_row(&sql, [account_id], |r| r.get::<_, Option<String>>(0))
        .ok()
        .flatten()
        .is_some_and(|raw| !raw.trim().is_empty())
}

pub fn is_ai_subscription_oauth_connected_for_email(
    conn: &Connection,
    subscription_id: i64,
    expected_email: &str,
) -> bool {
    let raw: Option<String> = conn
        .query_row(
            "SELECT oauth_token_json FROM ai_subscriptions
             WHERE id = ?1
               AND LOWER(COALESCE(oauth_provider, '')) = 'gemini'
               AND oauth_token_json IS NOT NULL
               AND TRIM(oauth_token_json) != ''",
            [subscription_id],
            |r| r.get(0),
        )
        .ok()
        .flatten();
    let Some(text) = raw.as_deref().map(str::trim).filter(|s| !s.is_empty()) else {
        return false;
    };
    serde_json::from_str::<crate::ai_quota::StoredOAuthTokens>(text)
        .ok()
        .is_some_and(|tok| token_email_matches_account(tok.email.as_deref(), expected_email))
}

pub fn save_account_antigravity_result(
    conn: &Connection,
    account_id: i64,
    updated_tokens: Option<&crate::ai_quota::StoredOAuthTokens>,
    patch: &AccountAntigravityPatch,
    last_error: Option<&str>,
) -> Result<AccountProbeView, String> {
    if let Some(tokens) = updated_tokens {
        write_account_oauth_json(conn, account_id, "gemini_oauth_json", tokens)?;
    }
    ensure_account_probe_row(conn, account_id)?;
    let status = patch.detected_status.as_deref().filter(|_| {
        !crate::account_probe::invalid_entitlement_auth(
            &patch.antigravity_status,
            patch.antigravity_reason_code.as_deref(),
        )
    });
    // 仅缺省来源的内部增量结果可沿用已过滤的权益来源，明确来源绝不回退。
    let source = match patch.entitlement_source.as_deref() {
        Some(source) => Some(source.trim().to_ascii_lowercase()),
        None if status.is_some() => {
            let previous = get_probe_snapshot(conn, account_id, false)?;
            // 不可信的无来源增量不能覆盖撤销状态，否则下一次增量会误获信任。
            if !previous.has_gemini_oauth
                || previous.entitlement_source.is_none()
                || crate::account_probe::invalid_entitlement_auth(
                    &previous.antigravity_status,
                    previous.antigravity_reason_code.as_deref(),
                )
            {
                return Ok(previous);
            }
            previous.entitlement_source.map(|s| s.trim().to_ascii_lowercase())
        }
        None => None,
    };
    let detected = status.filter(|s| is_oauth_entitlement(source.as_deref(), Some(*s)));
    let affected = conn.execute(
        "UPDATE account_probes
         SET detected_status = COALESCE(?1, detected_status),
             detected_tier_id = CASE WHEN ?1 IS NOT NULL THEN ?2 ELSE detected_tier_id END,
             detected_tier_name = CASE WHEN ?1 IS NOT NULL THEN ?3 ELSE detected_tier_name END,
             detected_credits = CASE WHEN ?1 IS NOT NULL THEN ?4 ELSE detected_credits END,
             entitlement_source = CASE WHEN ?1 IS NOT NULL THEN ?5 ELSE entitlement_source END,
             antigravity_status = ?6,
             antigravity_reason_code = ?7,
             antigravity_message = ?8,
             antigravity_action_url = ?9,
             antigravity_checked_at = ?10,
             antigravity_preflight_status = ?11,
             last_checked_at = ?10,
             last_error = ?12,
             updated_at = CURRENT_TIMESTAMP
         WHERE account_id = ?13",
        params![
            detected,
            patch.detected_tier_id,
            patch.detected_tier_name,
            patch.detected_credits,
            source,
            patch.antigravity_status,
            patch.antigravity_reason_code,
            patch.antigravity_message,
            patch.antigravity_action_url,
            patch.antigravity_checked_at,
            patch.preflight_status,
            last_error,
            account_id,
        ],
    )
    .map_err(|e| e.to_string())?;

    if affected != 1 {
        return Err(format!("反重力检测结果写入失败：预期更新 1 行，实际更新 {affected} 行"));
    }
    if let Some(detected) = detected {
        let settings = get_account_probe_settings(conn)?;
        if settings.auto_sync_status {
            let _ = crate::database::apply_detected_account_status(
                conn,
                account_id,
                detected,
                settings.respect_manual_status,
            )?;
        }
    }

    get_probe_snapshot(conn, account_id, false)
}

fn stored_probe_instant(value: &str) -> Result<chrono::DateTime<chrono::FixedOffset>, String> {
    // 仅旧库的 SQLite CURRENT_TIMESTAMP（可带小数秒）按 UTC 补时区，不改原文。
    if value.as_bytes().get(10) == Some(&b' ') && value.get(19..).is_some_and(|tail| {
        tail.is_empty() || tail.strip_prefix('.').is_some_and(|digits| {
            !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit())
        })
    }) {
        return probe_instant(&format!("{}T{}Z", &value[..10], &value[11..]));
    }
    probe_instant(value)
}

fn probe_instant(value: &str) -> Result<chrono::DateTime<chrono::FixedOffset>, String> {
    if !matches!(value.as_bytes().get(10), Some(b'T' | b't')) || !value.is_ascii() {
        return Err("检测时间无效，已中止写入".into());
    }
    let time = chrono::DateTime::parse_from_rfc3339(value)
        .map_err(|_| "检测时间无效，已中止写入")?;
    // chrono 用第 59 秒加超额纳秒表示闰秒，SQLite 不支持这种秒值。
    if time.timestamp_subsec_nanos() >= 1_000_000_000 {
        return Err("检测时间秒值无效，已中止写入".into());
    }
    // chrono 只保留纳秒；不能把被截断的不同时间当作同刻。
    if let Some((_, fraction)) = value.split_once('.') {
        if fraction.bytes().take_while(u8::is_ascii_digit).skip(9).any(|b| b != b'0') {
            return Err("检测时间精度超出支持范围，已中止写入".into());
        }
    }
    Ok(time)
}

pub fn save_account_browser_login_status(
    conn: &Connection,
    account_id: i64,
    status: &str,
    checked_at: &str,
) -> Result<AccountProbeView, String> {
    let incoming = probe_instant(checked_at)?;
    // 独立调用自建短事务；关联写入复用外层事务，冲突时由调用方一并回滚。
    let tx = conn.is_autocommit().then(|| conn.unchecked_transaction()).transpose()
        .map_err(|_| "登录状态写入失败")?;
    ensure_account_probe_row(conn, account_id)?;
    let (old_status, old_at): (Option<String>, Option<String>) = conn.query_row(
        "SELECT browser_login_status, browser_login_checked_at FROM account_probes WHERE account_id = ?1",
        [account_id],
        |row| Ok((row.get(0)?, row.get(1)?)),
    ).map_err(|_| "无法确认原登录状态")?;
    if let Some(at) = old_at.as_deref().filter(|s| !s.trim().is_empty()) {
        let old = stored_probe_instant(at)?;
        if !is_ahead_of_clock(&old)
            && (incoming < old || (incoming == old && old_status.as_deref() != Some(status)))
        {
            return Err("登录状态已过期或同刻冲突，已保留原记录".into());
        }
    } else if old_status.is_some() {
        return Err("原登录状态缺少检测时间，已保留原记录".into());
    }
    let changed = conn.execute(
        "UPDATE account_probes
         SET browser_login_status = ?1,
             browser_login_checked_at = ?2,
             updated_at = CURRENT_TIMESTAMP
         WHERE account_id = ?3",
        params![status, checked_at, account_id],
    )
    .map_err(|_| "登录状态写入失败")?;
    let actual = get_account_probe_by_id(conn, account_id)?;
    if changed != 1 || actual.browser_login_status.as_deref() != Some(status)
        || actual.browser_login_checked_at.as_deref() != Some(checked_at)
    {
        return Err("登录状态未按预期保存".into());
    }
    if let Some(tx) = tx {
        tx.commit().map_err(|_| "登录状态提交失败")?;
    }
    Ok(actual)
}

pub fn save_account_membership_result(
    conn: &Connection,
    account_id: i64,
    patch: &AccountMembershipPatch,
) -> Result<AccountProbeView, String> {
    ensure_account_probe_row(conn, account_id)?;

    let has_membership = patch.has_membership();

    // 家庭组与会员是两个独立快照。未识别的整组保留旧值和原检测时间；
    // 会员有新证据则整组换新，避免沿用上个套餐的渠道、续费状态或日期。
    let affected = conn.execute(
        "UPDATE account_probes
         SET membership_plan = CASE WHEN :has_membership THEN :plan ELSE membership_plan END,
             membership_expires_on = CASE WHEN :has_membership THEN :expires ELSE membership_expires_on END,
             membership_renews_on = CASE WHEN :has_membership THEN :renews ELSE membership_renews_on END,
             membership_channel = CASE WHEN :has_membership THEN :channel ELSE membership_channel END,
             membership_auto_renew = CASE WHEN :has_membership THEN :auto_renew ELSE membership_auto_renew END,
             membership_checked_at = CASE WHEN :has_membership THEN :checked_at ELSE membership_checked_at END,
             family_role = COALESCE(:role, family_role),
             family_member_count = CASE WHEN :role IS NOT NULL THEN :members ELSE family_member_count END,
             updated_at = CURRENT_TIMESTAMP
         WHERE account_id = :account_id",
        rusqlite::named_params! {
            ":has_membership": has_membership,
            ":plan": AccountMembershipPatch::membership_text(&patch.membership_plan),
            ":expires": patch.membership_expires_on,
            ":renews": patch.membership_renews_on,
            ":channel": patch.membership_channel,
            ":auto_renew": patch.membership_auto_renew,
            ":checked_at": patch.checked_at,
            ":role": patch.family_role,
            ":members": patch.family_member_count,
            ":account_id": account_id,
        },
    )
    .map_err(|e| e.to_string())?;

    if affected != 1 {
        return Err(format!("家庭组与会员检测结果写入失败：预期更新 1 行，实际更新 {affected} 行"));
    }

    get_account_probe_by_id(conn, account_id)
}

pub fn save_account_colab_result(
    conn: &Connection,
    account_id: i64,
    updated_tokens: Option<&crate::ai_quota::StoredOAuthTokens>,
    patch: &AccountColabPatch,
) -> Result<AccountProbeView, String> {
    ensure_account_probe_row(conn, account_id)?;
    if let Some(tokens) = updated_tokens {
        write_account_oauth_json(conn, account_id, "colab_oauth_json", tokens)?;
    }
    if patch.colab_error.is_some() && !patch.clear_balance_on_error {
        conn.execute(
            "UPDATE account_probes
             SET colab_source = COALESCE(?1, colab_source),
                 colab_error = ?2,
                 colab_checked_at = ?3,
                 last_checked_at = ?3,
                 updated_at = CURRENT_TIMESTAMP
             WHERE account_id = ?4",
            params![
                patch.colab_source,
                patch.colab_error,
                patch.colab_checked_at,
                account_id,
            ],
        )
        .map_err(|e| e.to_string())?;
    } else {
        conn.execute(
            "UPDATE account_probes
             SET colab_compute_units = ?1,
                 colab_consumption_rate = ?2,
                 colab_tier = COALESCE(?3, colab_tier),
                 colab_source = COALESCE(?4, colab_source),
                 colab_error = ?5,
                 colab_checked_at = ?6,
                 last_checked_at = ?6,
                 updated_at = CURRENT_TIMESTAMP
             WHERE account_id = ?7",
            params![
                patch.colab_compute_units,
                patch.colab_consumption_rate,
                patch.colab_tier,
                patch.colab_source,
                patch.colab_error,
                patch.colab_checked_at,
                account_id,
            ],
        )
        .map_err(|e| e.to_string())?;
    }
    get_account_probe_by_id(conn, account_id)
}

#[allow(dead_code)]
pub fn save_account_flow_result(
    conn: &Connection,
    account_id: i64,
    patch: &AccountFlowPatch,
) -> Result<AccountProbeView, String> {
    ensure_account_probe_row(conn, account_id)?;
    let has_error = patch
        .flow_error
        .as_deref()
        .map(str::trim)
        .is_some_and(|s| !s.is_empty());

    if has_error && !patch.clear_credits_on_error {
        conn.execute(
            "UPDATE account_probes
             SET flow_status = ?1,
                 flow_error = ?2,
                 flow_checked_at = ?3,
                 last_checked_at = ?3,
                 flow_paygate_tier = COALESCE(?5, flow_paygate_tier),
                 flow_sku = COALESCE(?6, flow_sku),
                 flow_service_tier = COALESCE(?7, flow_service_tier),
                 flow_refresh_time = COALESCE(?8, flow_refresh_time),
                 updated_at = CURRENT_TIMESTAMP
             WHERE account_id = ?4",
            params![
                patch.flow_status,
                patch.flow_error,
                patch.flow_checked_at,
                account_id,
                patch.flow_paygate_tier,
                patch.flow_sku,
                patch.flow_service_tier,
                patch.flow_refresh_time,
            ],
        )
        .map_err(|e| e.to_string())?;
    } else {
        conn.execute(
            "UPDATE account_probes
             SET flow_credits = ?1,
                 flow_subscription_credits = ?2,
                 flow_topup_credits = ?3,
                 flow_paygate_tier = ?4,
                 flow_sku = ?5,
                 flow_service_tier = ?6,
                 flow_refresh_time = ?7,
                 flow_status = ?8,
                 flow_error = ?9,
                 flow_checked_at = ?10,
                 last_checked_at = ?10,
                 updated_at = CURRENT_TIMESTAMP
             WHERE account_id = ?11",
            params![
                patch.flow_credits,
                patch.flow_subscription_credits,
                patch.flow_topup_credits,
                patch.flow_paygate_tier,
                patch.flow_sku,
                patch.flow_service_tier,
                patch.flow_refresh_time,
                patch.flow_status,
                patch.flow_error,
                patch.flow_checked_at,
                account_id,
            ],
        )
        .map_err(|e| e.to_string())?;
    }

    get_account_probe_by_id(conn, account_id)
}

#[allow(dead_code)]
pub fn save_account_appeal_result(
    conn: &Connection,
    account_id: i64,
    patch: &AccountAppealPatch,
) -> Result<AccountProbeView, String> {
    // 在同一短事务内先辨认应保留的强回执。其余写入即使字段相同也不能接受零行。
    let rank = |outcome: Option<&str>| match outcome {
        Some("approved" | "not_banned") => 4,
        Some("submitted") => 3,
        Some("family_restricted") => 2,
        Some("unconfirmed") => 1,
        _ => 0,
    };
    let tx = conn.is_autocommit().then(|| conn.unchecked_transaction()).transpose()
        .map_err(|_| "回执写入失败")?;
    let previous = get_probe_snapshot(conn, account_id, false)?;
    let old_rank = rank(previous.appeal_outcome.as_deref());
    let new_rank = rank(patch.appeal_outcome.as_deref());
    if old_rank > new_rank {
        return Err("已保留更强的原回执，未写入本次结果".into());
    }
    let incoming = probe_instant(&patch.appeal_checked_at)?;
    let mut latest = (incoming, patch.appeal_checked_at.as_str());
    if let Some(at) = previous.appeal_checked_at.as_deref().filter(|s| !s.trim().is_empty()) {
        let old = stored_probe_instant(at)?;
        let trusted = !is_ahead_of_clock(&old);
        if trusted && old_rank == new_rank {
            let same = previous.appeal_outcome == patch.appeal_outcome
                && previous.appeal_mode == patch.appeal_mode
                && previous.appeal_message == patch.appeal_message;
            if incoming < old || (incoming == old && !same) {
                return Err("回执已过期或同刻冲突，已保留原记录".into());
            }
        }
        // 更强的回执可以迟到，但不能使全局检测时间回退。
        if trusted && old > incoming {
            latest = (old, at);
        }
    } else if old_rank == new_rank && (previous.appeal_outcome.is_some()
        || previous.appeal_mode.is_some() || previous.appeal_message.is_some()) {
        return Err("原回执缺少检测时间，已保留原记录".into());
    }
    if let Some(at) = previous.last_checked_at.as_deref().filter(|s| !s.trim().is_empty()) {
        let global = stored_probe_instant(at)?;
        if !is_ahead_of_clock(&global) && global >= latest.0 {
            latest = (global, at);
        }
    }
    ensure_account_probe_row(conn, account_id)?;
    let changed = conn.execute(
        "UPDATE account_probes
         SET appeal_outcome = ?1,
             appeal_mode = ?2,
             appeal_message = ?3,
             appeal_checked_at = ?4,
             last_checked_at = ?6,
             updated_at = CURRENT_TIMESTAMP
         WHERE account_id = ?5
           AND CASE appeal_outcome
                 WHEN 'approved' THEN 4 WHEN 'not_banned' THEN 4 WHEN 'submitted' THEN 3
                 WHEN 'family_restricted' THEN 2 WHEN 'unconfirmed' THEN 1 ELSE 0 END
            <= CASE ?1
                 WHEN 'approved' THEN 4 WHEN 'not_banned' THEN 4 WHEN 'submitted' THEN 3
                 WHEN 'family_restricted' THEN 2 WHEN 'unconfirmed' THEN 1 ELSE 0 END",
        params![
            patch.appeal_outcome,
            patch.appeal_mode,
            patch.appeal_message,
            patch.appeal_checked_at,
            account_id,
            latest.1,
        ],
    )
    .map_err(|_| "回执写入失败")?;
    let actual = get_account_probe_by_id(conn, account_id)?;
    if changed != 1 || actual.appeal_outcome != patch.appeal_outcome
        || actual.appeal_mode != patch.appeal_mode
        || actual.appeal_message != patch.appeal_message
        || actual.appeal_checked_at.as_deref() != Some(patch.appeal_checked_at.as_str())
        || actual.last_checked_at.as_deref() != Some(latest.1)
    {
        return Err("回执未按预期保存".into());
    }
    if let Some(tx) = tx {
        tx.commit().map_err(|_| "本地回执提交失败")?;
    }
    Ok(actual)
}

// ─── 账号会话 Cookie 存储 (account_cookies) ────────────────────────

#[allow(dead_code)]
fn ensure_active_account_exists(conn: &Connection, account_id: i64) -> Result<(), String> {
    let exists: i64 = conn
        .query_row(
            "SELECT COUNT(1) FROM accounts WHERE id = ?1 AND deleted_at IS NULL",
            [account_id],
            |r| r.get(0),
        )
        .map_err(|e| e.to_string())?;
    if exists == 0 {
        return Err("账号不存在或已删除".to_string());
    }
    Ok(())
}

#[allow(dead_code)]
pub fn get_account_cookies(
    conn: &Connection,
    account_id: i64,
) -> Result<Option<StoredAccountCookies>, String> {
    let revision = cookie_session::revision(conn, account_id)?;
    conn.query_row(
        "SELECT c.account_id, c.cookies_json, c.source, c.source_path, c.verified_email,
                c.status, c.cookie_count, c.extracted_at, c.last_verified_at, c.updated_at
         FROM account_cookies c
         INNER JOIN accounts a ON a.id = c.account_id
         WHERE c.account_id = ?1 AND a.deleted_at IS NULL",
        [account_id],
        |row| {
            Ok(StoredAccountCookies {
                revision,
                account_id: row.get("account_id")?,
                cookies_json: row.get("cookies_json")?,
                source: row.get("source")?,
                source_path: row.get("source_path")?,
                verified_email: row.get("verified_email")?,
                status: row.get("status")?,
                cookie_count: row.get("cookie_count")?,
                extracted_at: row.get("extracted_at")?,
                last_verified_at: row.get("last_verified_at")?,
                updated_at: row.get("updated_at")?,
            })
        },
    )
    .optional()
    .map_err(|e| e.to_string())
}

#[allow(dead_code)]
pub fn get_account_cookie_summary(
    conn: &Connection,
    account_id: i64,
) -> Result<AccountCookieSummary, String> {
    ensure_active_account_exists(conn, account_id)?;
    let row = conn
        .query_row(
            "SELECT account_id, cookies_json, source, source_path, verified_email,
                    status, cookie_count, extracted_at, last_verified_at, updated_at
             FROM account_cookies
             WHERE account_id = ?1",
            [account_id],
            |r| {
                let raw: Option<String> = r.get("cookies_json")?;
                let has_cookies = raw
                    .as_deref()
                    .map(str::trim)
                    .is_some_and(|s| !s.is_empty());
                Ok(AccountCookieSummary {
                    account_id: r.get("account_id")?,
                    has_cookies,
                    source: r.get("source")?,
                    source_path: r.get("source_path")?,
                    verified_email: r.get("verified_email")?,
                    status: r.get("status")?,
                    cookie_count: r.get("cookie_count")?,
                    extracted_at: r.get("extracted_at")?,
                    last_verified_at: r.get("last_verified_at")?,
                    updated_at: r.get("updated_at")?,
                })
            },
        )
        .optional()
        .map_err(|e| e.to_string())?;

    Ok(row.unwrap_or_else(|| AccountCookieSummary::empty(account_id)))
}

#[allow(dead_code)]
#[allow(clippy::too_many_arguments)]
pub fn save_account_cookies(
    conn: &Connection,
    account_id: i64,
    cookies_json: &str,
    cookie_count: i64,
    source: &str,
    source_path: Option<&str>,
    verified_email: Option<&str>,
    status: &str,
    extracted_at: &str,
) -> Result<AccountCookieSummary, String> {
    ensure_active_account_exists(conn, account_id)?;
    let clean_source = {
        let trimmed = source.trim();
        if trimmed.is_empty() {
            "manual_import"
        } else {
            trimmed
        }
    };
    let clean_status = {
        let trimmed = status.trim();
        if trimmed.is_empty() {
            "unknown"
        } else {
            trimmed
        }
    };
    let clean_source_path = source_path.map(str::trim).filter(|s| !s.is_empty());
    let clean_verified_email = verified_email.map(str::trim).filter(|s| !s.is_empty());
    let clean_extracted_at = extracted_at.trim();

    let changed = conn.execute(
        "INSERT INTO account_cookies (
             account_id, cookies_json, source, source_path, verified_email,
             status, cookie_count, extracted_at, updated_at
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, CURRENT_TIMESTAMP)
         ON CONFLICT(account_id) DO UPDATE SET
             cookies_json = excluded.cookies_json,
             source = excluded.source,
             source_path = excluded.source_path,
             verified_email = excluded.verified_email,
             last_verified_at = NULL,
             status = excluded.status,
             cookie_count = excluded.cookie_count,
             extracted_at = excluded.extracted_at,
             updated_at = CURRENT_TIMESTAMP",
        params![
            account_id,
            cookies_json,
            clean_source,
            clean_source_path,
            clean_verified_email,
            clean_status,
            cookie_count.max(0),
            clean_extracted_at,
        ],
    )
    .map_err(|_| "本地会话写入失败")?;
    if changed != 1 {
        return Err("本地会话未写入，已中止状态更新".into());
    }
    get_account_cookie_summary(conn, account_id)
}

pub fn clear_account_cookies(
    conn: &Connection,
    account_id: i64,
) -> Result<AccountCookieSummary, String> {
    let tx = conn.unchecked_transaction().map_err(|_| "无法开始清除本地会话")?;
    ensure_active_account_exists(&tx, account_id)?;
    if tx.execute("DELETE FROM main.account_cookies WHERE account_id = ?1", [account_id])
        .map_err(|_| "清除本地会话失败")? == 0 {
        // 无现存记录也要阻止正在进行的导入在清除之后写入。
        tx.execute("INSERT INTO temp.gm_revision VALUES (?1,1) ON CONFLICT(id) DO UPDATE SET rev=rev+1", [account_id])
            .map_err(|_| "无法更新本地记录版本")?;
    }
    let remains: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM main.account_cookies WHERE account_id = ?1)",
        [account_id],
        |row| row.get(0),
    ).map_err(|_| "无法确认本地会话清除结果")?;
    if remains {
        return Err("本地会话清除未生效，已中止提交".into());
    }
    // 摘要查询会再次确认账号仍活动；失败时连同删除和版本变更一起回滚。
    let summary = get_account_cookie_summary(&tx, account_id)
        .map_err(|_| "无法确认清除后的账号状态与摘要")?;
    if summary.account_id != account_id || summary.has_cookies || summary.cookie_count != 0 {
        return Err("清除后的本地会话摘要异常，已中止提交".into());
    }
    tx.commit().map_err(|_| "本地会话清除提交失败")?;
    Ok(summary)
}

pub fn set_account_manual_status_lock(
    conn: &Connection,
    account_id: i64,
    locked: bool,
) -> Result<AccountProbeView, String> {
    ensure_account_probe_row(conn, account_id)?;
    conn.execute(
        "UPDATE account_probes SET manual_status_locked = ?1, updated_at = CURRENT_TIMESTAMP WHERE account_id = ?2",
        params![if locked { 1i64 } else { 0i64 }, account_id],
    )
    .map_err(|e| e.to_string())?;
    get_account_probe_by_id(conn, account_id)
}

pub fn apply_detected_account_status_manual(
    conn: &Connection,
    account_id: i64,
) -> Result<(crate::database::Account, AccountProbeView), String> {
    let probe = get_account_probe_by_id(conn, account_id)?;
    let detected = probe
        .detected_status
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "当前账号尚未识别到可应用的权益档位".to_string())?;
    let account = crate::database::set_or_cycle_status_internal(conn, account_id, Some(detected), false)?;
    let updated_probe = set_account_manual_status_lock(conn, account_id, false)?;
    Ok((account, updated_probe))
}

pub fn find_linked_google_account_for_ai_sub(
    conn: &Connection,
    subscription_id: i64,
    token_email: Option<&str>,
) -> Result<Option<i64>, String> {
    let (google_account_id, sub_email): (Option<i64>, Option<String>) = conn
        .query_row(
            "SELECT google_account_id, account_email FROM ai_subscriptions WHERE id = ?1",
            [subscription_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .map_err(|e| e.to_string())?;

    if let Some(aid) = google_account_id {
        let linked_email: Option<String> = conn
            .query_row(
                "SELECT email FROM accounts WHERE id = ?1 AND deleted_at IS NULL",
                [aid],
                |r| r.get(0),
            )
            .ok();
        if let Some(ref acc_email) = linked_email {
            // 仅当 OAuth 令牌邮箱为空或与关联账号邮箱一致时才回写，严防跨账号串号污染
            if token_email_matches_account(token_email, acc_email) {
                return Ok(Some(aid));
            }
        }
    }

    // 存在明确 token_email 时仅按 token_email 精准匹配，不再用可能失配的 sub_email 猜账号
    let candidates: Vec<Option<&str>> = if token_email.map(str::trim).is_some_and(|s| !s.is_empty())
    {
        vec![token_email]
    } else {
        vec![sub_email.as_deref()]
    };
    for candidate in candidates {
        if let Some(email) = candidate.map(str::trim).filter(|s| !s.is_empty()) {
            let found: Option<i64> = conn
                .query_row(
                    "SELECT id FROM accounts WHERE LOWER(TRIM(email)) = LOWER(?1) AND deleted_at IS NULL LIMIT 1",
                    [email],
                    |r| r.get(0),
                )
                .ok();
            if found.is_some() {
                return Ok(found);
            }
        }
    }
    Ok(None)
}

/// 双向联动：账号库探测 Gemini/反重力成功后，把套餐与额度同步到仍处于已连接态且邮箱一致的 Gemini AI 订阅。
/// 订阅的令牌与 usage_error 只反映订阅自己的授权，账号检测无论成败都不改动。
pub fn sync_ai_subscriptions_from_account_probe(
    conn: &Connection,
    account_id: i64,
    updated_tokens: &crate::ai_quota::StoredOAuthTokens,
    usage_res: Result<&crate::ai_quota::NormalizedUsage, &str>,
) -> Result<(), String> {
    let Ok(usage) = usage_res else {
        return Ok(());
    };
    // 继承路径复用外层事务；账号自有授权路径也要保证逐订阅比较与更新之间没有其他写入。
    let tx = if conn.is_autocommit() {
        Some(rusqlite::Transaction::new_unchecked(conn, rusqlite::TransactionBehavior::Immediate)
            .map_err(|e| e.to_string())?)
    } else {
        None
    };
    let usage_json = serde_json::to_string(usage).map_err(|e| e.to_string())?;
    let plan = usage.plan.as_deref().or(updated_tokens.plan.as_deref());
    let account = crate::database::get_account_by_id(conn, account_id)?;
    let mut stmt = conn
        .prepare(
            "SELECT id, oauth_token_json FROM ai_subscriptions
             WHERE LOWER(COALESCE(oauth_provider, '')) = 'gemini'
               AND oauth_token_json IS NOT NULL AND TRIM(oauth_token_json) != ''
               AND (google_account_id = ?1 OR LOWER(TRIM(COALESCE(account_email, ''))) = LOWER(TRIM(?2)))",
        )
        .map_err(|e| e.to_string())?;
    let subs: Vec<(i64, String)> = stmt
        .query_map(params![account_id, account.email], |r| {
            Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))
        })
        .map_err(|e| e.to_string())?
        .filter_map(Result::ok)
        .collect();
    drop(stmt);

    for (sub_id, existing_raw) in subs {
        // 若该订阅已授权给其他邮箱，额度不属于同一账号，不同步
        let existing_matches = serde_json::from_str::<crate::ai_quota::StoredOAuthTokens>(&existing_raw)
            .ok()
            .map(|tok| token_email_matches_account(tok.email.as_deref(), &account.email))
            .unwrap_or(true);
        if !existing_matches || !newer_usage(conn, sub_id, &usage.checked_at)? {
            continue;
        }
        conn.execute(
            "UPDATE ai_subscriptions
             SET plan = COALESCE(?1, plan),
                 usage_json = ?2,
                 usage_checked_at = ?3,
                 updated_at = CURRENT_TIMESTAMP
             WHERE id = ?4",
            params![plan, usage_json, usage.checked_at, sub_id],
        )
        .map_err(|e| e.to_string())?;
    }
    if let Some(tx) = tx {
        tx.commit().map_err(|e| e.to_string())?;
    }
    Ok(())
}

/// 返回借用订阅授权的检测结果应记录的时间；None 表示库中已有更新的结果，不应写入。
/// recovered 见 AiUsageWrite::Applied：只放行被旧令牌的授权失效挡住的成功结果。
pub(crate) fn inherited_probe_write_time(
    conn: &Connection,
    account_id: i64,
    checked_at: &str,
    recovered: bool,
) -> Result<Option<String>, String> {
    if newer_probe(conn, account_id, "antigravity_checked_at", checked_at)? {
        return Ok(Some(checked_at.to_string()));
    }
    // 账号有自有授权时，库里的失效结论可能来自那份授权，不能由订阅的结果清掉。
    if !recovered
        || checked_instant(checked_at).is_none()
        || matches!(resolve_account_gemini_tokens(conn, account_id)?, Some((_, None)))
    {
        return Ok(None);
    }
    // 沿用失败记录的时间：检测时间回退会让界面把恢复后的结果当成旧数据丢弃。
    conn.query_row(
        "SELECT antigravity_checked_at FROM account_probes
         WHERE account_id = ?1 AND antigravity_status = 'token_revoked'",
        [account_id],
        |row| row.get(0),
    )
    .optional()
    .map(Option::flatten)
    .map_err(|e| e.to_string())
}

fn newer_probe(
    conn: &Connection,
    account_id: i64,
    checked_col: &str,
    checked_at: &str,
) -> Result<bool, String> {
    let Some(incoming) = checked_instant(checked_at) else {
        return Ok(false);
    };
    let previous: Option<String> = conn
        .query_row(
            &format!("SELECT {checked_col} FROM account_probes WHERE account_id = ?1"),
            [account_id],
            |row| row.get(0),
        )
        .optional()
        .map_err(|e| e.to_string())?
        .flatten();
    Ok(previous.as_deref().and_then(stored_checked_instant).is_none_or(|dt| incoming > dt))
}

/// 双向联动：AI 订阅页刷新 Gemini 额度后，同步回写关联谷歌账号的探针状态与四档权益
pub fn sync_account_probe_from_ai_subscription(
    conn: &Connection,
    subscription_id: i64,
    updated_tokens: &crate::ai_quota::StoredOAuthTokens,
    patch: &AccountAntigravityPatch,
    err_msg: Option<&str>,
    recovered: bool,
) -> Result<Option<i64>, String> {
    let Some(account_id) =
        find_linked_google_account_for_ai_sub(conn, subscription_id, updated_tokens.email.as_deref())?
    else {
        return Ok(None);
    };
    let Some(write_time) =
        inherited_probe_write_time(conn, account_id, &patch.antigravity_checked_at, recovered)?
    else {
        return Ok(None);
    };
    // 账号有自己的授权时，订阅令牌失效、授权范围不足或请求出错不代表账号授权出错；
    // 封禁、待验证、地区或资格不符属于账号本身，仍需同步。自有授权已损坏的账号实际借用订阅授权，不在此列。
    let has_usable_own_oauth = matches!(
        resolve_account_gemini_tokens(conn, account_id)?,
        Some((ref own, None))
            if non_blank(Some(&own.access_token)).is_some()
                || non_blank(own.refresh_token.as_deref()).is_some()
    );
    if has_usable_own_oauth
        && (patch.antigravity_status == "error"
            || crate::account_probe::invalid_entitlement_auth(
                &patch.antigravity_status,
                patch.antigravity_reason_code.as_deref(),
            )
            || (patch.antigravity_status == "ineligible"
                && crate::ai_quota::is_scope_insufficient(
                    patch.antigravity_reason_code.as_deref(),
                    patch.antigravity_message.as_deref(),
                )))
    {
        return Ok(None);
    }
    // 不把 AI 订阅令牌拷贝写入 account_probes.gemini_oauth_json，保持继承关系清晰，
    // 防止后续断开 AI 订阅 OAuth 时在账号侧残留旧令牌。
    // 本次权益来自已匹配账号的 Gemini OAuth 额度刷新，不沿用账号上次的来源。
    let mut synced = patch.clone();
    synced.antigravity_checked_at = write_time;
    if synced.detected_status.is_some() && synced.entitlement_source.is_none() {
        synced.entitlement_source = Some("ai_subscription_sync".to_string());
    }
    let _ = save_account_antigravity_result(conn, account_id, None, &synced, err_msg)?;
    Ok(Some(account_id))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::database::{create_backup_in_dir_for_test, init_database_at_for_test, restore_from_file_for_test};

    fn open_temp_db(dir: &std::path::Path) -> Connection {
        init_database_at_for_test(&dir.join("data.db"), &dir.join("backups")).unwrap()
    }

    #[test]
    fn test_all_9_asset_tables_exist_after_init() {
        let tmp = tempfile::tempdir().unwrap();
        let conn = open_temp_db(tmp.path());
        for table in ASSET_TABLE_NAMES {
            let exists: i64 = conn
                .query_row(
                    "SELECT COUNT(1) FROM sqlite_master WHERE type='table' AND name=?1",
                    [table],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(exists, 1, "missing table {}", table);
        }
    }

    #[test]
    fn test_reminder_crud_and_repeat_completion() {
        let tmp = tempfile::tempdir().unwrap();
        let conn = open_temp_db(tmp.path());

        let monthly = create_reminder(
            &conn,
            &ReminderInput {
                title: "VPS 续费".to_string(),
                note: Some("检查流量".to_string()),
                due_at: "2026-01-31".to_string(),
                repeat: Some("month".to_string()),
                lead_days: Some(5),
                ref_kind: None,
                ref_id: None,
            },
        )
        .unwrap();

        let today = NaiveDate::from_ymd_opt(2026, 2, 1).unwrap();
        let completed = complete_reminder(&conn, monthly.id, today).unwrap();
        assert!(!completed.done);
        // 1月31日顺延一月，二月只有28天，应钳制到 2026-02-28
        assert_eq!(completed.due_at, "2026-02-28");

        let once = create_reminder(
            &conn,
            &ReminderInput {
                title: "一次性任务".to_string(),
                note: None,
                due_at: "2026-02-01".to_string(),
                repeat: Some("none".to_string()),
                lead_days: Some(3),
                ref_kind: None,
                ref_id: None,
            },
        )
        .unwrap();
        let done_once = complete_reminder(&conn, once.id, today).unwrap();
        assert!(done_once.done);
        assert_eq!(done_once.done_at.as_deref(), Some("2026-02-01"));

        delete_reminder(&conn, once.id).unwrap();
        assert!(get_reminder_by_id(&conn, once.id).is_err());
    }

    #[test]
    fn test_renewals_summary_and_advance() {
        let tmp = tempfile::tempdir().unwrap();
        let conn = open_temp_db(tmp.path());

        conn.execute(
            "INSERT INTO servers (name, host, billing_amount, billing_currency, billing_cycle, expires_at)
             VALUES ('Tokyo-1', '1.2.3.4', 5.0, 'USD', 'month', '2026-11-30')",
            [],
        )
        .unwrap();
        let server_id = conn.last_insert_rowid();

        conn.execute(
            "INSERT INTO domains (name, registrar, billing_amount, billing_currency, billing_cycle, expires_at)
             VALUES ('example.com', 'Cloudflare', 72.0, 'CNY', 'year', '2026-12-10')",
            [],
        )
        .unwrap();

        let today = NaiveDate::from_ymd_opt(2026, 11, 24).unwrap();
        let summary = get_renewals_summary(&conn, 30, today).unwrap();
        assert_eq!(summary.timeline.len(), 2);
        assert_eq!(summary.spend.usd.monthly, 5.0);
        assert_eq!(summary.spend.usd.yearly, 60.0);
        assert_eq!(summary.spend.cny.yearly, 72.0);
        assert_eq!(summary.spend.cny.monthly, 6.0);

        let next = advance_renewal(&conn, "server", server_id).unwrap();
        assert_eq!(next, "2026-12-30");
    }

    #[test]
    fn test_backup_restore_roundtrip_with_asset_tables_and_legacy_compat() {
        let tmp = tempfile::tempdir().unwrap();
        let conn = open_temp_db(tmp.path());

        create_reminder(
            &conn,
            &ReminderInput {
                title: "续费域名".to_string(),
                note: None,
                due_at: "2026-12-01".to_string(),
                repeat: Some("year".to_string()),
                lead_days: Some(7),
                ref_kind: None,
                ref_id: None,
            },
        )
        .unwrap();

        let backup = create_backup_in_dir_for_test(&conn, &tmp.path().join("backups")).unwrap();
        conn.execute("DELETE FROM reminders", []).unwrap();
        assert_eq!(query_reminders(&conn).unwrap().len(), 0);

        restore_from_file_for_test(&conn, &backup).unwrap();
        assert_eq!(query_reminders(&conn).unwrap().len(), 1);

        // 兼容没有新表的旧版备份文件：恢复时新表安全清空，不报错
        let legacy = tmp.path().join("legacy_no_assets.db");
        {
            let old = Connection::open(&legacy).unwrap();
            old.execute_batch(
                "CREATE TABLE accounts (id INTEGER PRIMARY KEY, email TEXT, password TEXT);
                 INSERT INTO accounts VALUES (1, 'legacy@example.com', 'pw');",
            )
            .unwrap();
        }
        restore_from_file_for_test(&conn, &legacy).unwrap();
        assert_eq!(query_reminders(&conn).unwrap().len(), 0);
    }

    #[test]
    fn test_payment_card_crud_and_renewals_integration() {
        let tmp = tempfile::tempdir().unwrap();
        let conn = open_temp_db(tmp.path());

        let card = create_payment_card(
            &conn,
            &PaymentCardInput {
                name: "RedotPay U卡".to_string(),
                issuer: Some("RedotPay".to_string()),
                bank_code: None,
                network: Some("Visa".to_string()),
                funding: Some("预付卡".to_string()),
                form_factor: Some("虚拟卡".to_string()),
                region: Some("中国香港".to_string()),
                region_group: Some("hmt".to_string()),
                last4: None,
                expiry_month: Some("12/29".to_string()),
                card_number: Some("4111 2222 3333 4455".to_string()),
                cvv: Some("888".to_string()),
                cardholder: Some("ZHANG SAN".to_string()),
                billing_address: Some("HK".to_string()),
                billing_amount: Some(10.0),
                billing_currency: Some("USD".to_string()),
                billing_cycle: Some("year".to_string()),
                expires_at: Some("2026-12-15".to_string()),
                tags: Some("U卡".to_string()),
                notes: None,
            },
        )
        .unwrap();
        assert_eq!(card.last4.as_deref(), Some("4455"));

        let summary = get_renewals_summary(
            &conn,
            30,
            NaiveDate::from_ymd_opt(2026, 11, 24).unwrap(),
        )
        .unwrap();
        assert_eq!(summary.timeline.len(), 1);
        assert_eq!(summary.timeline[0].kind, "payment_card");
        assert!(summary.timeline[0].fixed_expiry);
        assert_eq!(summary.spend.usd.yearly, 10.0);

        delete_payment_card(&conn, card.id).unwrap();
        assert_eq!(query_payment_cards(&conn).unwrap().len(), 0);
    }

    #[test]
    fn test_domains_cloudflare_and_ai_subscriptions_crud() {
        let tmp = tempfile::tempdir().unwrap();
        let conn = open_temp_db(tmp.path());

        let cf = save_cloudflare_connection(
            &conn,
            None,
            &CloudflareConnectionInput {
                name: "主账号".to_string(),
                api_token: Some("cf_secret_token_1234567890".to_string()),
            },
            Some("1 个域名"),
        )
        .unwrap();
        assert!(cf.token_hint.contains("••••"));
        assert!(!cf.token_hint.contains("secret_token"));

        let imported = upsert_cloudflare_domains(
            &conn,
            cf.id,
            &[crate::cloudflare::CloudflareZone {
                zone_id: "0123456789abcdef0123456789abcdef".to_string(),
                account_id: None,
                name: "example.org".to_string(),
                status: "active".to_string(),
                name_servers: vec!["a.ns.cloudflare.com".to_string()],
                registrar: Some("Cloudflare".to_string()),
                expires_at: Some("2027-06-01".to_string()),
                auto_renew: Some(true),
            }],
        )
        .unwrap();
        assert_eq!(imported, 1);
        let domains = query_domains(&conn).unwrap();
        assert_eq!(domains.len(), 1);
        assert_eq!(domains[0].cf_connection_id, Some(cf.id));

        let sub = create_ai_subscription(
            &conn,
            &AiSubscriptionInput {
                name: "Claude Pro".to_string(),
                provider: "Claude".to_string(),
                plan: Some("Pro".to_string()),
                account_email: Some("ai@example.com".to_string()),
                key_hint: None,
                billing_amount: Some(20.0),
                billing_currency: Some("USD".to_string()),
                billing_cycle: Some("month".to_string()),
                renews_at: Some("2026-12-05".to_string()),
                google_account_id: None,
                payment_card_id: None,
                oauth_provider: Some("claude".to_string()),
                tags: None,
                notes: None,
            },
        )
        .unwrap();
        assert!(!sub.oauth_connected);

        let tokens = crate::ai_quota::StoredOAuthTokens {
            access_token: "at".to_string(),
            refresh_token: Some("rt".to_string()),
            id_token: None,
            token_expires_at: "2026-12-01T00:00:00Z".to_string(),
            account_id: "acct-1".to_string(),
            email: Some("ai@example.com".to_string()),
            plan: Some("max".to_string()),
            oauth_client_id: None,
            project_id: None,
            is_gcp_tos: None,
        };
        let connected = save_ai_oauth_tokens(&conn, sub.id, "claude", &tokens).unwrap();
        assert!(connected.oauth_connected);
        assert_eq!(connected.plan.as_deref(), Some("max"));

        let usage = crate::ai_quota::normalize_usage(
            "claude",
            &serde_json::json!({ "five_hour": { "utilization": 15.0 } }),
            "2026-11-24T10:00:00Z",
        );
        let with_usage = save_ai_usage_result(&conn, sub.id, &tokens, Ok(&usage)).unwrap();
        assert_eq!(with_usage.usage.as_ref().unwrap().status, "available");

        let stale = save_ai_usage_result(&conn, sub.id, &tokens, Err("网络失败")).unwrap();
        assert_eq!(stale.usage.as_ref().unwrap().status, "stale");
        assert_eq!(stale.usage_error.as_deref(), Some("网络失败"));
    }

    #[test]
    fn test_servers_crud_fingerprint_reset_and_monitor_settings() {
        let tmp = tempfile::tempdir().unwrap();
        let conn = open_temp_db(tmp.path());

        let created = create_server(
            &conn,
            ServerInput {
                name: "Tokyo-VPS".to_string(),
                host: "10.0.0.1".to_string(),
                port: Some(22),
                username: Some("ubuntu".to_string()),
                auth_kind: Some("password".to_string()),
                credential: Some("secret".to_string()),
                passphrase: None,
                region: Some("日本东京".to_string()),
                os: None,
                kernel: None,
                collect_enabled: Some(true),
                billing_amount: Some(5.0),
                billing_currency: Some("USD".to_string()),
                billing_cycle: Some("month".to_string()),
                expires_at: Some("2026-12-30".to_string()),
                tags: Some("prod".to_string()),
                notes: None,
            },
        )
        .unwrap();
        assert_eq!(created.port, 22);
        assert_eq!(created.status, "unknown");
        assert!(created.collect_enabled);

        set_server_host_fingerprint(&conn, created.id, "SHA256:abc123").unwrap();
        let pinned = require_server_by_id(&conn, created.id).unwrap();
        assert_eq!(pinned.host_fingerprint.as_deref(), Some("SHA256:abc123"));

        // 变更端口应自动清除旧指纹
        let changed_port = update_server(
            &conn,
            created.id,
            ServerInput {
                name: "Tokyo-VPS".to_string(),
                host: "10.0.0.1".to_string(),
                port: Some(2222),
                username: Some("ubuntu".to_string()),
                auth_kind: Some("password".to_string()),
                credential: Some("secret".to_string()),
                passphrase: None,
                region: Some("日本东京".to_string()),
                os: None,
                kernel: None,
                collect_enabled: Some(true),
                billing_amount: Some(5.0),
                billing_currency: Some("USD".to_string()),
                billing_cycle: Some("month".to_string()),
                expires_at: Some("2026-12-30".to_string()),
                tags: Some("prod".to_string()),
                notes: None,
            },
        )
        .unwrap();
        assert!(changed_port.host_fingerprint.is_none());

        set_server_host_fingerprint(&conn, created.id, "SHA256:newpin").unwrap();
        let reset = reset_server_host_fingerprint(&conn, created.id).unwrap();
        assert!(reset.host_fingerprint.is_none());

        let updated = save_server_probe_result(
            &conn,
            created.id,
            &ServerProbeUpdate {
                status: "online".to_string(),
                os: Some("Ubuntu 24.04".to_string()),
                kernel: Some("6.8.0".to_string()),
                cpu: Some(12.0),
                memory: Some(45.0),
                disk: Some(30.0),
                mem_total_kb: Some(2_048_000),
                disk_total_kb: Some(20_000_000),
                loadavg: Some("0.10 0.20 0.15".to_string()),
                uptime: Some("10 天".to_string()),
                services_json: Some("{\"ports\":[]}".to_string()),
                probe_error: None,
            },
        )
        .unwrap();
        assert_eq!(updated.status, "online");
        assert_eq!(updated.cpu, Some(12.0));

        assert_eq!(get_app_monitor_settings(&conn).unwrap().server_monitor_minutes, 5);
        assert!(save_app_monitor_settings(&conn, 7).is_err());
        assert_eq!(
            save_app_monitor_settings(&conn, 15)
                .unwrap()
                .server_monitor_minutes,
            15
        );

        assert_eq!(query_servers(&conn, Some("Tokyo")).unwrap().len(), 1);
        delete_server(&conn, created.id).unwrap();
        assert!(get_server_by_id(&conn, created.id).unwrap().is_none());
    }

    #[test]
    fn test_validate_calendar_day_enforces_4_digit_year_bounds() {
        assert_eq!(validate_calendar_day("2026-12-04").unwrap(), "2026-12-04");
        assert!(validate_calendar_day("202612-12-04").is_err());
        assert!(validate_calendar_day("1969-12-31").is_err());
        assert!(validate_calendar_day("2100-01-01").is_err());
        assert!(validate_calendar_day("2026-2-4").is_err());
    }

    #[test]
    fn test_account_categories_crud_rename_delete_and_spaced_names() {
        let tmp = tempfile::tempdir().unwrap();
        let conn = open_temp_db(tmp.path());

        // 创建自定义分类（含带空格分类名与重名/保留名校验）
        let cat1 = create_account_category(
            &conn,
            &AccountCategoryInput {
                name: "AI 订阅".to_string(),
                color: Some("violet".to_string()),
                sort_order: None,
            },
        )
        .unwrap();
        assert_eq!(cat1.name, "AI 订阅");
        assert_eq!(cat1.color.as_deref(), Some("violet"));

        assert!(create_account_category(
            &conn,
            &AccountCategoryInput {
                name: "ai 订阅".to_string(),
                color: None,
                sort_order: None,
            },
        )
        .is_err());
        assert!(create_account_category(
            &conn,
            &AccountCategoryInput {
                name: "未分类".to_string(),
                color: None,
                sort_order: None,
            },
        )
        .is_err());

        let cat2 = create_account_category(
            &conn,
            &AccountCategoryInput {
                name: "主号".to_string(),
                color: Some("emerald".to_string()),
                sort_order: None,
            },
        )
        .unwrap();

        // 绑定两个账号：一个仅含带空格分类名，一个含多行分类
        conn.execute(
            "INSERT INTO accounts (email, password, group_name, status, sold_status) VALUES ('a@gmail.com', 'pw', 'AI 订阅', 'pro', 'unsold')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO accounts (email, password, group_name, status, sold_status) VALUES ('b@gmail.com', 'pw', 'AI 订阅\n主号', 'inactive', 'unsold')",
            [],
        )
        .unwrap();

        // 重命名分类后自动同步所有账号的 group_name
        let renamed = update_account_category(
            &conn,
            cat1.id,
            &AccountCategoryInput {
                name: "Gemini 专属".to_string(),
                color: Some("amber".to_string()),
                sort_order: None,
            },
        )
        .unwrap();
        assert_eq!(renamed.name, "Gemini 专属");
        assert_eq!(renamed.color.as_deref(), Some("amber"));

        let g_a: Option<String> = conn
            .query_row("SELECT group_name FROM accounts WHERE email = 'a@gmail.com'", [], |r| r.get(0))
            .unwrap();
        let g_b: Option<String> = conn
            .query_row("SELECT group_name FROM accounts WHERE email = 'b@gmail.com'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(g_a.as_deref(), Some("Gemini 专属"));
        assert_eq!(g_b.as_deref(), Some("Gemini 专属\n主号"));

        // 删除分类后账号本身保留，仅移除已删分类
        delete_account_category(&conn, renamed.id).unwrap();
        let g_a2: Option<String> = conn
            .query_row("SELECT group_name FROM accounts WHERE email = 'a@gmail.com'", [], |r| r.get(0))
            .unwrap();
        let g_b2: Option<String> = conn
            .query_row("SELECT group_name FROM accounts WHERE email = 'b@gmail.com'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(g_a2, None);
        assert_eq!(g_b2.as_deref(), Some("主号"));

        let remaining = query_account_categories(&conn).unwrap();
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].id, cat2.id);
    }

    #[test]
    fn test_category_rename_delete_preserves_unrelated_spaced_and_legacy_groups() {
        let tmp = tempfile::tempdir().unwrap();
        let conn = open_temp_db(tmp.path());

        let cat_spaced = create_account_category(
            &conn,
            &AccountCategoryInput {
                name: "AI 订阅".to_string(),
                color: Some("violet".to_string()),
                sort_order: None,
            },
        )
        .unwrap();
        let cat_prefix = create_account_category(
            &conn,
            &AccountCategoryInput {
                name: "AI".to_string(),
                color: Some("blue".to_string()),
                sort_order: None,
            },
        )
        .unwrap();
        let cat_other = create_account_category(
            &conn,
            &AccountCategoryInput {
                name: "主号".to_string(),
                color: Some("emerald".to_string()),
                sort_order: None,
            },
        )
        .unwrap();

        // 账号 1：单条含空格分类名 "AI 订阅"
        conn.execute(
            "INSERT INTO accounts (email, password, group_name, status, sold_status, updated_at)
             VALUES ('spaced@gmail.com', 'pw', 'AI 订阅', 'pro', 'unsold', '2026-01-01 00:00:00')",
            [],
        )
        .unwrap();
        // 账号 2：旧版逗号分隔自由标签（不含任何目标分类）
        conn.execute(
            "INSERT INTO accounts (email, password, group_name, status, sold_status, updated_at)
             VALUES ('legacy@gmail.com', 'pw', '旧标签1, 旧标签2', 'inactive', 'unsold', '2026-01-01 00:00:00')",
            [],
        )
        .unwrap();
        // 账号 3：大小写不同的 "ai 订阅"
        conn.execute(
            "INSERT INTO accounts (email, password, group_name, status, sold_status, updated_at)
             VALUES ('lower@gmail.com', 'pw', 'ai 订阅', 'inactive', 'unsold', '2026-01-01 00:00:00')",
            [],
        )
        .unwrap();

        // 路径 A & C：重命名无关分类 "主号" -> "核心号"，不能拆碎 "AI 订阅"，也不能改写旧逗号标签或刷新 updated_at
        update_account_category(
            &conn,
            cat_other.id,
            &AccountCategoryInput {
                name: "核心号".to_string(),
                color: None,
                sort_order: None,
            },
        )
        .unwrap();

        let (g1, ts1): (Option<String>, String) = conn
            .query_row(
                "SELECT group_name, updated_at FROM accounts WHERE email = 'spaced@gmail.com'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        let (g2, ts2): (Option<String>, String) = conn
            .query_row(
                "SELECT group_name, updated_at FROM accounts WHERE email = 'legacy@gmail.com'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        let (g3, ts3): (Option<String>, String) = conn
            .query_row(
                "SELECT group_name, updated_at FROM accounts WHERE email = 'lower@gmail.com'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(g1.as_deref(), Some("AI 订阅"));
        assert_eq!(ts1, "2026-01-01 00:00:00");
        assert_eq!(g2.as_deref(), Some("旧标签1, 旧标签2"));
        assert_eq!(ts2, "2026-01-01 00:00:00");
        assert_eq!(g3.as_deref(), Some("ai 订阅"));
        assert_eq!(ts3, "2026-01-01 00:00:00");

        // 路径 B：重命名并删除前缀词分类 "AI"，不能误拆或误伤 "AI 订阅" 与 "ai 订阅"
        let renamed_prefix = update_account_category(
            &conn,
            cat_prefix.id,
            &AccountCategoryInput {
                name: "大模型".to_string(),
                color: None,
                sort_order: None,
            },
        )
        .unwrap();
        delete_account_category(&conn, renamed_prefix.id).unwrap();
        delete_account_category(&conn, cat_other.id).unwrap();

        let g1_after: Option<String> = conn
            .query_row("SELECT group_name FROM accounts WHERE email = 'spaced@gmail.com'", [], |r| r.get(0))
            .unwrap();
        let g2_after: Option<String> = conn
            .query_row("SELECT group_name FROM accounts WHERE email = 'legacy@gmail.com'", [], |r| r.get(0))
            .unwrap();
        let g3_after: Option<String> = conn
            .query_row("SELECT group_name FROM accounts WHERE email = 'lower@gmail.com'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(g1_after.as_deref(), Some("AI 订阅"));
        assert_eq!(g2_after.as_deref(), Some("旧标签1, 旧标签2"));
        assert_eq!(g3_after.as_deref(), Some("ai 订阅"));

        // 重命名 "AI 订阅" -> "AI 会员"，大小写不敏感命中 "AI 订阅" 和 "ai 订阅"
        update_account_category(
            &conn,
            cat_spaced.id,
            &AccountCategoryInput {
                name: "AI 会员".to_string(),
                color: None,
                sort_order: None,
            },
        )
        .unwrap();
        let g1_renamed: Option<String> = conn
            .query_row("SELECT group_name FROM accounts WHERE email = 'spaced@gmail.com'", [], |r| r.get(0))
            .unwrap();
        let g3_renamed: Option<String> = conn
            .query_row("SELECT group_name FROM accounts WHERE email = 'lower@gmail.com'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(g1_renamed.as_deref(), Some("AI 会员"));
        assert_eq!(g3_renamed.as_deref(), Some("AI 会员"));
    }

    #[test]
    fn test_account_probes_crud_manual_lock_email_change_backup_and_ai_sync() {
        let tmp = tempfile::tempdir().unwrap();
        let conn = open_temp_db(tmp.path());

        let acc = crate::database::create_account(
            &conn,
            &crate::database::AccountInput {
                email: "probe-user@gmail.com".to_string(),
                password: "pw".to_string(),
                recovery: None,
                phone: None,
                secret: None,
                sms_url: None,
                reg_year: None,
                country: None,
                group_name: None,
                remark: None,
                status: None,
            },
        )
        .unwrap();

        let tok = crate::ai_quota::StoredOAuthTokens {
            access_token: "ya29.secret-access-token".to_string(),
            refresh_token: Some("1//secret-refresh-token".to_string()),
            id_token: None,
            token_expires_at: "2030-01-01T00:00:00Z".to_string(),
            account_id: "sub-123".to_string(),
            email: Some("probe-user@gmail.com".to_string()),
            plan: Some("Google AI Ultra".to_string()),
            oauth_client_id: Some("cid".to_string()),
            project_id: None,
            is_gcp_tos: None,
        };

        // 1. 保存 OAuth 令牌并验证前端视图 JSON 绝不泄露明文 token
        let view = save_account_oauth_tokens(&conn, acc.id, "gemini", &tok).unwrap();
        assert!(view.has_gemini_oauth);
        assert!(!view.gemini_oauth_inherited);
        let serialized = serde_json::to_string(&view).unwrap();
        assert!(!serialized.contains("secret-access-token"));
        assert!(!serialized.contains("secret-refresh-token"));

        // 2. 自动同步识别结果到 accounts.status，并记入历史
        let patch = AccountAntigravityPatch {
            detected_status: Some("ultra".to_string()),
            detected_tier_id: Some("g1-ultra-tier".to_string()),
            detected_tier_name: Some("Google AI Ultra".to_string()),
            detected_credits: Some(25000.0),
            entitlement_source: Some("cloud_code_oauth".to_string()),
            antigravity_status: "normal".to_string(),
            antigravity_reason_code: None,
            antigravity_message: None,
            antigravity_action_url: None,
            antigravity_checked_at: "2026-12-11T16:00:00Z".to_string(),
            preflight_status: None,
        };
        let after_probe = save_account_antigravity_result(&conn, acc.id, Some(&tok), &patch, None).unwrap();
        assert_eq!(after_probe.antigravity_status, "normal");
        assert_eq!(after_probe.detected_status.as_deref(), Some("ultra"));
        let acc_after = crate::database::get_account_by_id(&conn, acc.id).unwrap();
        assert_eq!(acc_after.status, "ultra");
        let hist = crate::database::get_account_history(&conn, acc.id).unwrap();
        assert!(hist.iter().any(|h| h.field_name == "status" && h.new_value.as_deref() == Some("ultra")));

        // 3. 开启 respect_manual_status 并手动改状态后，再探测不覆盖手动状态，但一键应用可覆盖并解锁
        save_account_probe_settings(
            &conn,
            &AccountProbeSettingsInput {
                respect_manual_status: Some(true),
                ..Default::default()
            },
        )
        .unwrap();
        let manual = crate::database::set_or_cycle_status(&conn, acc.id, Some("pro")).unwrap();
        assert_eq!(manual.status, "pro");
        let locked_view = get_account_probe_by_id(&conn, acc.id).unwrap();
        assert!(locked_view.manual_status_locked);

        let patch_ul = AccountAntigravityPatch {
            detected_status: Some("ultra_lite".to_string()),
            antigravity_status: "banned".to_string(),
            antigravity_reason_code: Some("TOS_VIOLATION".to_string()),
            antigravity_checked_at: "2026-12-11T16:05:00Z".to_string(),
            ..Default::default()
        };
        let _ = save_account_antigravity_result(&conn, acc.id, None, &patch_ul, Some("banned")).unwrap();
        assert_eq!(crate::database::get_account_by_id(&conn, acc.id).unwrap().status, "pro");

        let (applied_acc, applied_probe) = apply_detected_account_status_manual(&conn, acc.id).unwrap();
        assert_eq!(applied_acc.status, "ultra_lite");
        assert!(!applied_probe.manual_status_locked);

        // 4. 保存 Colab CU 并验证备份与恢复兼容
        let _ = save_account_colab_result(
            &conn,
            acc.id,
            None,
            &AccountColabPatch {
                colab_compute_units: Some(92.5),
                colab_consumption_rate: Some(1.2),
                colab_tier: Some("PRO".to_string()),
                colab_source: Some("colab_oauth".to_string()),
                colab_error: None,
                colab_checked_at: "2026-12-11T16:06:00Z".to_string(),
                clear_balance_on_error: false,
            },
        )
        .unwrap();

        let backup_dir = tmp.path().join("backups_check");
        std::fs::create_dir_all(&backup_dir).unwrap();
        let backup_path = create_backup_in_dir_for_test(&conn, &backup_dir).unwrap();

        // 5. 修改邮箱自动清理旧探针与令牌（防串号）
        crate::database::update_account(
            &conn,
            acc.id,
            &crate::database::AccountInput {
                email: "renamed-other@gmail.com".to_string(),
                password: "pw".to_string(),
                recovery: None,
                phone: None,
                secret: None,
                sms_url: None,
                reg_year: None,
                country: None,
                group_name: None,
                remark: None,
                status: None,
            },
        )
        .unwrap();
        let cleared = get_account_probe_by_id(&conn, acc.id).unwrap();
        assert!(!cleared.has_gemini_oauth);
        assert_eq!(cleared.antigravity_status, "unknown");
        assert_eq!(cleared.colab_compute_units, None);

        // 6. 从备份恢复，account_probes 与 Colab CU 完整还原
        restore_from_file_for_test(&conn, &backup_path).unwrap();
        let restored = get_account_probe_by_id(&conn, acc.id).unwrap();
        assert!(restored.has_gemini_oauth);
        assert_eq!(restored.antigravity_status, "banned");
        assert_eq!(restored.colab_compute_units, Some(92.5));

        // 7. 双向联动：关联 AI 订阅刷新同步回写账号探针
        let sub = create_ai_subscription(
            &conn,
            &AiSubscriptionInput {
                name: "Gemini Ultra".to_string(),
                provider: "Google".to_string(),
                plan: None,
                account_email: Some("probe-user@gmail.com".to_string()),
                key_hint: None,
                billing_amount: None,
                billing_currency: None,
                billing_cycle: None,
                renews_at: None,
                google_account_id: Some(acc.id),
                payment_card_id: None,
                oauth_provider: Some("gemini".to_string()),
                tags: None,
                notes: None,
            },
        )
        .unwrap();
        let synced_id = sync_account_probe_from_ai_subscription(
            &conn,
            sub.id,
            &tok,
            &AccountAntigravityPatch {
                detected_status: Some("ultra".to_string()),
                antigravity_status: "normal".to_string(),
                antigravity_checked_at: "2026-12-11T16:10:00Z".to_string(),
                ..Default::default()
            },
            None,
            false,
        )
        .unwrap();
        assert_eq!(synced_id, Some(acc.id));
        assert_eq!(crate::database::get_account_by_id(&conn, acc.id).unwrap().status, "ultra");
        assert_eq!(get_account_probe_by_id(&conn, acc.id).unwrap().antigravity_status, "normal");
    }

    #[test]
    fn test_bidirectional_ai_sync_blocks_cross_account_pollution_and_disconnected_resurrection() {
        let tmp = tempfile::tempdir().unwrap();
        let conn = open_temp_db(tmp.path());

        let alice = crate::database::create_account(
            &conn,
            &crate::database::AccountInput {
                email: "alice@gmail.com".to_string(),
                password: "pw".to_string(),
                recovery: None,
                phone: None,
                secret: None,
                sms_url: None,
                reg_year: None,
                country: None,
                group_name: None,
                remark: None,
                status: None,
            },
        )
        .unwrap();

        let sub = create_ai_subscription(
            &conn,
            &AiSubscriptionInput {
                name: "Linked Sub".to_string(),
                provider: "Google".to_string(),
                plan: None,
                account_email: Some("alice@gmail.com".to_string()),
                key_hint: None,
                billing_amount: None,
                billing_currency: None,
                billing_cycle: None,
                renews_at: None,
                google_account_id: Some(alice.id),
                payment_card_id: None,
                oauth_provider: Some("gemini".to_string()),
                tags: None,
                notes: None,
            },
        )
        .unwrap();

        let bob_tok = crate::ai_quota::StoredOAuthTokens {
            access_token: "bob-access".to_string(),
            refresh_token: Some("bob-refresh".to_string()),
            id_token: None,
            token_expires_at: "2030-01-01T00:00:00Z".to_string(),
            account_id: "bob-sub".to_string(),
            email: Some("bob@gmail.com".to_string()),
            plan: Some("Google AI Ultra".to_string()),
            oauth_client_id: Some("cid".to_string()),
            project_id: None,
            is_gcp_tos: None,
        };
        save_ai_oauth_tokens(&conn, sub.id, "gemini", &bob_tok).unwrap();

        // 1. 订阅实际授权邮箱为 bob@gmail.com 时，绝不复用或回写到 alice@gmail.com
        assert!(resolve_account_gemini_tokens(&conn, alice.id).unwrap().is_none());
        let synced = sync_account_probe_from_ai_subscription(
            &conn,
            sub.id,
            &bob_tok,
            &AccountAntigravityPatch {
                detected_status: Some("ultra".to_string()),
                antigravity_status: "banned".to_string(),
                antigravity_checked_at: "2026-12-11T17:00:00Z".to_string(),
                ..Default::default()
            },
            None,
            false,
        )
        .unwrap();
        assert_eq!(synced, None);
        assert_eq!(crate::database::get_account_by_id(&conn, alice.id).unwrap().status, "inactive");

        // 2. 用户手动断开订阅 OAuth 后，探测 alice 账号绝不把已断开的订阅静默重连
        disconnect_ai_oauth(&conn, sub.id).unwrap();
        let alice_tok = crate::ai_quota::StoredOAuthTokens {
            email: Some("alice@gmail.com".to_string()),
            ..bob_tok.clone()
        };
        sync_ai_subscriptions_from_account_probe(&conn, alice.id, &alice_tok, Err("err")).unwrap();
        let sub_after = get_ai_subscription_by_id(&conn, sub.id).unwrap();
        assert!(!sub_after.oauth_connected);
    }

    #[test]
    fn test_downgrade_clears_stale_credits_and_simultaneous_email_status_edit_keeps_manual_lock() {
        let tmp = tempfile::tempdir().unwrap();
        let conn = open_temp_db(tmp.path());

        let acc = crate::database::create_account(
            &conn,
            &crate::database::AccountInput {
                email: "tier-owner@gmail.com".to_string(),
                password: "pw".to_string(),
                recovery: None,
                phone: None,
                secret: None,
                sms_url: None,
                reg_year: None,
                country: None,
                group_name: None,
                remark: None,
                status: Some("inactive".to_string()),
            },
        )
        .unwrap();

        // 1. 先识别为 Ultra + 25000 积分
        let ultra_patch = AccountAntigravityPatch {
            detected_status: Some("ultra".to_string()),
            detected_tier_id: Some("g1-ultra-tier".to_string()),
            detected_tier_name: Some("Google AI Ultra".to_string()),
            detected_credits: Some(25000.0),
            entitlement_source: Some("cloud_code_oauth".to_string()),
            antigravity_status: "normal".to_string(),
            antigravity_checked_at: "2026-12-12T00:00:00Z".to_string(),
            ..Default::default()
        };
        let p1 = save_account_antigravity_result(&conn, acc.id, None, &ultra_patch, None).unwrap();
        assert_eq!(p1.detected_credits, Some(25000.0));
        assert_eq!(p1.detected_tier_name.as_deref(), Some("Google AI Ultra"));

        // 2. 账号降级为不含 credits/name 的普通档位：旧 25000 积分和 Ultra 名称必须被清除
        let free_patch = AccountAntigravityPatch {
            detected_status: Some("inactive".to_string()),
            detected_tier_id: Some("free-tier".to_string()),
            detected_tier_name: None,
            detected_credits: None,
            entitlement_source: Some("cloud_code_oauth".to_string()),
            antigravity_status: "normal".to_string(),
            antigravity_checked_at: "2026-12-12T01:00:00Z".to_string(),
            ..Default::default()
        };
        let p2 = save_account_antigravity_result(&conn, acc.id, None, &free_patch, None).unwrap();
        assert_eq!(p2.detected_status.as_deref(), Some("inactive"));
        assert_eq!(p2.detected_tier_id.as_deref(), Some("free-tier"));
        assert_eq!(p2.detected_tier_name, None);
        assert_eq!(p2.detected_credits, None);

        // 3. 网络错误未识别到档位（detected_status = None）时，保留上次识别的档位信息
        let err_patch = AccountAntigravityPatch {
            detected_status: None,
            antigravity_status: "error".to_string(),
            antigravity_checked_at: "2026-12-12T01:05:00Z".to_string(),
            ..Default::default()
        };
        let p3 = save_account_antigravity_result(&conn, acc.id, None, &err_patch, Some("timeout")).unwrap();
        assert_eq!(p3.detected_status.as_deref(), Some("inactive"));
        assert_eq!(p3.detected_tier_id.as_deref(), Some("free-tier"));

        // 4. 同时修改邮箱与状态时，先清旧探针再打 manual_status_locked = 1，不能被清表抹掉
        save_account_probe_settings(
            &conn,
            &AccountProbeSettingsInput {
                respect_manual_status: Some(true),
                ..Default::default()
            },
        )
        .unwrap();
        crate::database::update_account(
            &conn,
            acc.id,
            &crate::database::AccountInput {
                email: "renamed-owner@gmail.com".to_string(),
                password: "pw".to_string(),
                recovery: None,
                phone: None,
                secret: None,
                sms_url: None,
                reg_year: None,
                country: None,
                group_name: None,
                remark: None,
                status: Some("pro".to_string()),
            },
        )
        .unwrap();
        let after_edit = get_account_probe_by_id(&conn, acc.id).unwrap();
        assert!(after_edit.manual_status_locked);
        assert_eq!(after_edit.detected_status, None);
        assert_eq!(after_edit.antigravity_status, "unknown");

        // 新一次自动探测不能覆写刚才手动设定的 pro 状态
        let _ = save_account_antigravity_result(&conn, acc.id, None, &ultra_patch, None).unwrap();
        assert_eq!(crate::database::get_account_by_id(&conn, acc.id).unwrap().status, "pro");

        // 5. AI 订阅刷新回写关联账号时不复制 token 到 account_probes，断开订阅即断开继承
        let sub = create_ai_subscription(
            &conn,
            &AiSubscriptionInput {
                name: "Sync Sub".to_string(),
                provider: "Google".to_string(),
                plan: None,
                account_email: Some("renamed-owner@gmail.com".to_string()),
                key_hint: None,
                billing_amount: None,
                billing_currency: None,
                billing_cycle: None,
                renews_at: None,
                google_account_id: Some(acc.id),
                payment_card_id: None,
                oauth_provider: Some("gemini".to_string()),
                tags: None,
                notes: None,
            },
        )
        .unwrap();
        let sub_tok = crate::ai_quota::StoredOAuthTokens {
            access_token: "sub-acc".to_string(),
            refresh_token: Some("sub-ref".to_string()),
            id_token: None,
            token_expires_at: "2030-01-01T00:00:00Z".to_string(),
            account_id: "sub-id".to_string(),
            email: Some("renamed-owner@gmail.com".to_string()),
            plan: None,
            oauth_client_id: None,
            project_id: None,
            is_gcp_tos: None,
        };
        save_ai_oauth_tokens(&conn, sub.id, "gemini", &sub_tok).unwrap();
        let later_patch = AccountAntigravityPatch {
            antigravity_checked_at: "2026-12-12T02:00:00Z".to_string(),
            ..ultra_patch.clone()
        };
        let synced = sync_account_probe_from_ai_subscription(&conn, sub.id, &sub_tok, &later_patch, None, false).unwrap();
        assert_eq!(synced, Some(acc.id));
        assert!(!has_own_account_oauth_token(&conn, acc.id, "gemini"));
        let p_sync = get_account_probe_by_id(&conn, acc.id).unwrap();
        assert!(p_sync.has_gemini_oauth);
        assert!(p_sync.gemini_oauth_inherited);
        disconnect_ai_oauth(&conn, sub.id).unwrap();
        assert!(!get_account_probe_by_id(&conn, acc.id).unwrap().has_gemini_oauth);
    }
}
