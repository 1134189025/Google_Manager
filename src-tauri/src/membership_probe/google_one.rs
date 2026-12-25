//! Google One 主页与管理页的共同规则。只处理页面可见文本，不把网页或原文写入检测结果。
use std::sync::LazyLock;

use chrono::{Datelike, NaiveDate};
use regex::Regex;
use url::Url;

use super::{canonicalize_google_email, MembershipProbeResult};

pub(crate) const HOME: &str = "https://one.google.com/home";
pub(crate) const SETTINGS: &str = "https://one.google.com/settings";

fn page_path(url: &Url) -> &str {
    let path = url.path().trim_end_matches('/');
    if let Some((index, rest)) = path.strip_prefix("/u/").and_then(|p| p.split_once('/')) {
        if !index.is_empty() && index.bytes().all(|b| b.is_ascii_digit()) {
            return rest;
        }
    }
    path.trim_start_matches('/')
}

fn is_one_origin(url: &Url) -> bool {
    url.scheme() == "https" && url.host_str() == Some("one.google.com") && url.port().is_none()
}

fn is_management(path: &str) -> bool {
    matches!(
        path,
        "manage"
            | "manageplan"
            | "manage-plan"
            | "membership"
            | "manage-membership"
            | "managemembership"
            | "membership/manage"
            | "settings/membership"
            | "settings/manage"
    )
}

/// 只取站内已知的管理页路径。丢弃页面给出的账号索引、查询参数及片段，由调用方重新绑定目标账号。
pub(crate) fn management_link(base: &Url, raw: &str) -> Option<String> {
    let url = base.join(raw).ok()?;
    let path = page_path(&url);
    (is_one_origin(&url) && is_management(path)).then(|| format!("https://one.google.com/{path}"))
}

pub(crate) fn is_member_page(url: &Url) -> bool {
    let path = page_path(url);
    is_one_origin(url)
        && (matches!(path, "" | "home" | "settings" | "storage") || is_management(path))
}

pub(crate) fn account_mismatch(url: &Url, email: &str) -> bool {
    url.query_pairs().any(|(k, v)| {
        k.eq_ignore_ascii_case("authuser")
            && v.contains('@')
            && canonicalize_google_email(&v) != canonicalize_google_email(email)
    })
}

#[derive(Debug, Default)]
pub(crate) struct Details {
    pub(crate) plan: Option<String>,
    pub(crate) fallback_plan: Option<String>,
    channel: Option<String>,
    expires_on: Option<String>,
    renews_on: Option<String>,
    auto_renew: Option<bool>,
    conflicts: Conflicts,
}

/// 只在本轮合并中保留，区分缺失信息与已有相反证据的字段。
#[derive(Debug, Default, Clone)]
pub(crate) struct Conflicts {
    plan: bool,
    channel: bool,
    renewal: bool,
    expires: bool,
    renews: bool,
}

impl Conflicts {
    pub(crate) fn is_empty(&self) -> bool {
        !(self.plan || self.channel || self.renewal || self.expires || self.renews)
    }
}

pub(crate) fn warn(result: &mut MembershipProbeResult, message: &str) {
    if let Some(error) = result.error.as_mut() {
        error.push_str("；");
        error.push_str(message);
    } else {
        result.error = Some(message.to_owned());
    }
}

impl Details {
    /// 优先级为首页当前方案、管理页当前方案、有效家庭组提示、单档会员卡或回调。
    pub(crate) fn apply(self, result: &mut MembershipProbeResult) {
        let current = result.plan_source.as_deref() == Some("google_one");
        let mut conflicts = self.conflicts;
        conflicts.plan |= current && differs(&result.membership_plan, &self.plan);
        conflicts.channel |= differs(&result.membership_channel, &self.channel);
        conflicts.renewal |= differs(&result.membership_auto_renew, &self.auto_renew);
        conflicts.expires |= differs(&result.membership_expires_on, &self.expires_on);
        conflicts.renews |= differs(&result.membership_renews_on, &self.renews_on);

        // 每类冲突只提醒一次，后续页面不能用新值覆盖已确认的争议。
        if conflicts.plan && !result.conflicts.plan {
            warn(result, "Google One 当前方案不一致，已忽略账单信息，请核对订阅方案");
        }
        if conflicts.channel && !result.conflicts.channel {
            warn(result, "Google One 订阅渠道不一致，已忽略账单信息，请核对订阅渠道");
        }
        if conflicts.renewal && !result.conflicts.renewal {
            warn(result, "Google One 续费信息不一致，请核对订阅状态");
        }
        if conflicts.expires && !result.conflicts.expires {
            warn(result, "Google One 到期日不一致，请核对订阅日期");
        }
        if conflicts.renews && !result.conflicts.renews {
            warn(result, "Google One 续订日不一致，请核对订阅日期");
        }
        let state = &mut result.conflicts;
        state.plan |= conflicts.plan;
        state.channel |= conflicts.channel;
        state.renewal |= conflicts.renewal;
        state.expires |= conflicts.expires;
        state.renews |= conflicts.renews;
        if self.plan.is_some() && !current {
            result.membership_plan = self.plan;
            result.plan_source = Some("google_one".to_owned());
        } else if !state.plan && self.fallback_plan.is_some() && result.membership_plan.is_none() {
            result.membership_plan = self.fallback_plan;
            result.plan_source = Some("google_one_card".to_owned());
        }

        // 套餐或渠道不同，无法确定账期归属；仅续费状态矛盾时仍可保留一致的渠道。
        if state.plan || state.channel {
            result.membership_channel = None;
        } else if self.channel.is_some() {
            result.membership_channel = self.channel;
        }
        if state.plan || state.channel || state.renewal {
            result.membership_auto_renew = None;
            result.membership_expires_on = None;
            result.membership_renews_on = None;
            return;
        }
        result.membership_auto_renew = self.auto_renew.or(result.membership_auto_renew);
        if state.expires {
            result.membership_expires_on = None;
        } else if self.expires_on.is_some() {
            result.membership_expires_on = self.expires_on;
        }
        if state.renews {
            result.membership_renews_on = None;
        } else if self.renews_on.is_some() {
            result.membership_renews_on = self.renews_on;
        }
    }
}

fn differs<T: PartialEq>(old: &Option<T>, new: &Option<T>) -> bool {
    matches!((old, new), (Some(a), Some(b)) if a != b)
}

/// 同页重复值可合并；发生冲突后，即使第三条与第一条相同也不能恢复。
fn record(value: &mut Option<String>, disputed: &mut bool, incoming: String) {
    if *disputed {
        return;
    }
    if value.as_ref().is_some_and(|old| old != &incoming) {
        *disputed = true;
        *value = None;
    } else {
        *value = Some(incoming);
    }
}

static BENEFITS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?ix)
        (?P<heading>\bmember(?:ship)?\s+benefits\b|(?:会[员員]|會員)(?:权益|權益|福利|优享权益|優惠))
        |\b(?:ways\s+to\s+use\s+your\s+google\s+account\s+storage
            |upgrade\s+for\s+more\s+storage|youtube\s+premium|google\s+(?:home|health)\s+premium)\b
    ").expect("Google One 权益或推广区")
});

static MANAGE_NAV: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?ix)^\s+(?:manage\s+membership\b|管理(?:会[员員]|會員)(?:[资資]格)?)")
        .expect("Google One 管理会员导航")
});

static ADJACENT_CURRENT_CARD: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(
        r"(?ix)^\s*\n\s*{CURRENT_LABEL}\s*[:：]?\s*\n\s*{PAID_PLAN}"
    ))
    .expect("Google One 导航后紧邻的当前套餐卡")
});

fn membership_section(text: &str) -> &str {
    // 侧栏的“会员福利”可能紧邻管理导航，或直接接独立的当前套餐标题和档位。
    for hit in BENEFITS.captures_iter(text) {
        if let Some(heading) = hit.name("heading") {
            let after = &text[heading.end()..];
            if MANAGE_NAV.is_match(after) || ADJACENT_CURRENT_CARD.is_match(after) {
                continue;
            }
        }
        if let Some(section) = hit.get(0) {
            return &text[..section.start()];
        }
    }
    text
}

static CONDITIONAL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?ix)
        \b(?:if|offer|trial|upgrade\s+to|switch\s+to)\b
        |升[级級][至到]|切[换換]到|促[销銷]|试用|試用|如果|假如|若
    ",
    )
    .expect("Google One 条件句与推广文案")
});

static ACTION: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?ix)
        (?:\b(?:upgrade|switch|change|compare|try|extend|turn|enable|disable)\b|升[级級]|切[换換])
        [^.!?。？！\n\r]{0,55}$
    ",
    )
    .expect("Google One 操作提示")
});

fn conditional(text: &str, start: usize) -> bool {
    // 操作按钮仅影响同一行。条件从句可能被多个文本节点拆开，检查到本句开头。
    let prefix = &text[..start];
    let begin = prefix
        .char_indices()
        .rev()
        .nth(256)
        .map_or(0, |(idx, _)| idx);
    let clause = prefix[begin..]
        .rsplit(['.', '!', '?', '。', '！', '？'])
        .next()
        .unwrap_or_default();
    CONDITIONAL.is_match(clause) || ACTION.is_match(clause)
}

// 允许标题、品牌和档位位于相邻节点。标题后须紧跟方案名，不能越过容量和升级提示。
const PAID_PLAN: &str = r"(?:google\s*(?:one\s*)?)?ai\s*
    (?:(?P<lite>ultra[\s\-‑–]*lite(?-u:\b))|(?P<ultra>ultra(?-u:\b)|超[级級]版)|(?P<pro>pro(?-u:\b)|premium(?-u:\b)|[进進][阶階]版|[专專][业業]版))";

const CURRENT_LABEL: &str =
    r"(?:\bcurrent\s+plan\b|当前(?:的)?(?:方案|套餐|计划)|目前(?:的)?(?:方案|訂閱|計劃))";

static CURRENT_PLAN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(r"(?imx)
        (?:{CURRENT_LABEL}|\bactive\s+plan\b|^[^\S\r\n]*(?:your\s+plan|manage\s+(?:your\s+)?(?:plan|subscription))\b
          |您的方案|已[订訂][阅閱])
        \s*[:：\-]?\s*(?:is\s+)?
        (?:{PAID_PLAN}
            |(?P<free>free\s+(?:plan|tier)\b|free(?:[^\S\r\n]*(?:\r?\n|$|\())|no-?cost\b|免[费費](?:版|方案|套餐))
        )")).expect("Google One 当前方案")
});

// 有些管理页只有套餐标题和下一行的入会/续订标签。入会日期本身不参与有效期计算。
static MEMBER_CARD: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(
        r"(?imx)
        ^[^\S\r\n]*{PAID_PLAN}
        (?:\s*\(\s*\d+\s*[gt]b\s*\))?\s*[-·|:/]?\s*
        (?:member\s+since\b|renews\s+on\b|next\s+(?:billing|renewal|payment)\b
           |current\s+plan\b|加入日期|入会时间|下次[续續][费費訂订])
    "
    ))
    .expect("Google One 会员卡")
});

static MIXED_PLAN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?ix)^\s*(?:(?:and\b|or\b|/|,|、|和|或|\+)\s*(?:(?:google\s+)?ai\s+)?|(?:google\s+)?ai\s+)(?:ultra|pro|premium)\b")
        .expect("Google One 混合方案")
});

static UPGRADE_CARD: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(
        r"(?ix)^\s*{PAID_PLAN}\s*\n\s*(?:upgrade\s+now\b|立即升[级級])"
    ))
    .expect("Google One 免费方案后的升级广告")
});

fn read_plan(text: &str, pattern: &Regex, disputed: &mut bool) -> Option<String> {
    let mut plan = None;
    for hit in pattern.captures_iter(text) {
        if conditional(text, hit.get(0)?.start()) {
            continue;
        }
        let after = &text[hit.get(0)?.end()..];
        // 单独一行的 Free 后紧跟付费套餐和升级按钮，付费档属于广告。
        let free_then_offer = hit.name("free").is_some_and(|free| {
            free.as_str().ends_with('\n')
                && text[..free.start()]
                    .trim_end_matches([' ', '\t'])
                    .ends_with('\n')
                && UPGRADE_CARD.is_match(after)
        });
        if MIXED_PLAN.is_match(after) && !free_then_offer {
            return None;
        }
        let value = if hit.name("lite").is_some() {
            "ultra_lite"
        } else if hit.name("ultra").is_some() {
            "ultra"
        } else if hit.name("pro").is_some() {
            "pro"
        } else {
            "inactive"
        };
        if plan.is_some_and(|prev| prev != value) {
            *disputed = true;
            break;
        }
        plan = Some(value);
    }
    plan.map(str::to_owned)
}

// 下载应用的商店链接、支付工具和页面域名均不能证明订阅渠道。
static CHANNEL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?ix)
        (?:
            (?:(?P<manage>manage\s+(?:your\s+)?(?:google\s+one\s+)?(?:plan|subscription|membership))
              |(?:you\s+)?(?:purchased|bought)\s+(?:(?:a|your|the)\s+)?(?:google\s+one\s+)?(?:plan|subscription|membership)
              |(?:subscribed|purchased|billed|managed|paid))
            \s+(?:from|in|on|through|via|by|with)\s+(?:the\s+)?
            |(?:billing\s+provider|purchase\s+channel|[订訂][阅閱]渠道|[购購][买買]渠道)\s*[:：]\s*
            |(?P<zh>在|通[过過]|透過|由|前往|从|從)\s*
        )
        (?P<store>apple\s+app\s+store|app\s+store|google\s+play(?:\s+store)?|google\s+one(?:\s+website)?|苹果应用商店|蘋果應用商店)
        (?:\b|[\x{4e00}-\x{9fff}])").expect("Google One 订阅渠道")
});

fn channel(text: &str, disputed: &mut bool) -> Option<String> {
    let mut value = None;
    for hit in CHANNEL.captures_iter(text) {
        if conditional(text, hit.get(0)?.start()) {
            continue;
        }
        let store = hit.name("store")?;
        let source = store
            .as_str()
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .to_ascii_lowercase();
        let direct = source.starts_with("google one");
        if direct && hit.name("manage").is_some() {
            continue;
        }
        if hit.name("zh").is_some() {
            let context: String = text[store.end()..].chars().take(24).collect();
            // “在 Google One 管理您从 Apple App Store 购买的方案”并非官网购买。
            if direct && context.contains("管理") {
                continue;
            }
            if !(["购买", "購買", "付费", "付費", "扣款"]
                .iter()
                .any(|word| context.contains(word))
                || (!direct
                    && ["管理", "订阅", "訂閱"]
                        .iter()
                        .any(|word| context.contains(word))))
            {
                continue;
            }
        }
        let key = if direct {
            "google_one"
        } else if source.starts_with("google play") {
            "google_play"
        } else {
            "apple_app_store"
        };
        record(&mut value, disputed, key.to_owned());
    }
    value
}

// 日期以页面当地日历日为准。只识别紧邻结束/续费标签的完整日期，禁止按入会日期推算。
const DATE: &str = r"(?:[a-z]{3,9}\.?\s+\d{1,2},?\s+\d{4}(?-u:\b)|\d{1,2}\s+[a-z]{3,9}\.?\s+\d{4}(?-u:\b)|\d{4}\s*年\s*\d{1,2}\s*月\s*\d{1,2}\s*日|\d{4}(?:-\d{1,2}-\d{1,2}|/\d{1,2}/\d{1,2})(?-u:\b))";

const SUBJECT: &str = r"(?:membership|subscription|plan|google\s+(?:one\s+)?ai\s+(?:pro|ultra(?:[\s-]*lite)?|premium))";

const RENEWS: &str = r"(?:(?:will\s+renew|renews)(?:\s+automatically)?|will\s+automatically\s+renew|automatically\s+renews)";

// 裸到期标签只回看相邻两行，不跳过空行。以卡种、品牌和掩码识别卡片，不依赖尾号文案。
fn card_before_expiry(prefix: &str) -> bool {
    static CARD: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?i)\b(?:credit|debit|payment)\s+card\b|信用卡|借[记記]卡|付款卡|支付卡")
            .expect("付款卡标签")
    });
    static BRAND: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?i)\b(?:visa|master\s*card|amex|american\s+express|discover|jcb|unionpay)\b|银联|銀聯")
            .expect("付款卡品牌")
    });
    static MASK: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?i)(?:[*•·…x]\s*){2,}").expect("付款卡掩码")
    });
    static TAIL: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"[0-9]{4}[\s)）：:]*$").expect("付款卡尾号")
    });
    static MEMBER: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?i)\b(?:membership|subscription|plan|google\s+(?:one|ai))\b|[会會][员員]|[订訂][阅閱]|方案|套餐|[计計][划劃]")
            .expect("会员区块边界")
    });

    let Some((above, indent)) = prefix.rsplit_once('\n') else {
        return false;
    };
    if !indent.trim().is_empty() {
        return false;
    }
    let mut lines = above.rsplit('\n').map(str::trim);
    let short = |line: &str| {
        !line.is_empty() && line.chars().count() <= 80 && !MEMBER.is_match(line)
    };
    let Some(line) = lines.next().filter(|line| short(line)) else {
        return false;
    };
    let brand = BRAND.is_match(line);
    let mask = MASK.is_match(line);
    let tail = TAIL.is_match(line);
    CARD.is_match(line)
        || ((brand || mask) && tail)
        || ((brand || mask || tail) && lines.next().is_some_and(|s| short(s) && CARD.is_match(s)))
}

static TERM: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(r"(?imx)
        (?:(?P<end>
            {SUBJECT}\s+(?:will\s+end|ends|expires|will\s+expire|end\s+date|expiration\s+date)
            |(?:^|[.。;；·]|(?P<end_gap>[,，、|\t\p{{Zs}}]))[^\S\r\n]*(?P<bare_end>expires|expir(?:y|ation)\s+date|到期(?:时间|時間|日期)?|[结結]束日期))
          |(?P<renew>
            {SUBJECT}\s+{RENEWS}
            |(?:^|[.。;；·]|(?P<renew_gap>[,，、|\t\p{{Zs}}]))[^\S\r\n]*{RENEWS}
            |next\s+(?:billing|payment|renewal|charge)(?:\s+date)?
            |下(?:一)?次(?:自[动動])?(?:[续續][费費訂订]|扣款|付款)(?:日期|时间|時間)?))
        (?:\s+(?:on|is))?\s*[:：]?\s*(?P<date>{DATE})
        |(?:会[员員](?:[资資]格|身份)?|會員(?:資格|身分)?|[订訂][阅閱]|方案|套餐|[计計][划劃])
        \s*(?:[将將](?:会|會)?)?(?:于|於|在)\s*(?P<zh_date>{DATE})\s*
        (?:(?P<zh_end>到期|[结結]束|失效|[终終]止)|(?:自[动動])?(?:[续續][费費訂订]|扣款))
    ")).expect("Google One 到期及续费日期")
});

static OFF: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?ix)
        auto(?:matic)?[\s-]*renew(?:al)?\s*(?:is\s+|[:：]\s*)?(?:off|disabled|turned\s+off|cancelled|canceled)\b
        |(?:will\s+not|won['’]t)\s+(?:automatically\s+)?renew\b
        |自[动動][续續][费費訂订]\s*[:：]?\s*(?:已)?(?:[关關][闭閉]|停用)|已(?:[关關][闭閉]|取消)自[动動][续續][费費訂订]
    ").expect("Google One 已关闭自动续费")
});

static ON: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?ix)
        auto(?:matic)?[\s-]*renew(?:al)?\s*(?:is\s+|[:：]\s*)?(?:on|enabled|turned\s+on)\b
        |(?:will\s+automatically\s+renew|automatically\s+renews|(?:will\s+renew|renews)\s+automatically)\b
        |自[动動][续續][费費訂订]\s*[:：]?\s*(?:已)?(?:[开開][启啟]|[启啟]用)|已[开開][启啟]自[动動][续續][费費訂订]
    ").expect("Google One 已开启自动续费")
});

fn calendar_day(raw: &str) -> Option<String> {
    let date = raw.replace(['.', ','], "").replace('/', "-");
    let compact: String = if date.contains('年') {
        date.split_whitespace().collect()
    } else {
        date.split_whitespace().collect::<Vec<_>>().join(" ")
    };
    [
        "%Y-%m-%d",
        "%Y年%m月%d日",
        "%B %d %Y",
        "%b %d %Y",
        "%d %B %Y",
        "%d %b %Y",
    ]
    .iter()
    .find_map(|fmt| NaiveDate::parse_from_str(&compact, fmt).ok())
    .filter(|date| date.year() > 0)
    .map(|date| date.to_string())
}

pub(crate) fn parse(text: &str) -> Details {
    let text = text.replace(['\u{200b}', '\u{200e}', '\u{200f}', '\u{feff}'], "");
    let text = membership_section(&text);
    let mut info = Details::default();
    info.plan = read_plan(text, &CURRENT_PLAN, &mut info.conflicts.plan);
    if !CURRENT_PLAN.is_match(text) {
        let mut mixed = false;
        let candidate = read_plan(text, &MEMBER_CARD, &mut mixed);
        if !mixed {
            info.fallback_plan = candidate;
        }
    }
    info.channel = channel(text, &mut info.conflicts.channel);
    let mut switches = Vec::new();
    let mut explicit = |pattern: &Regex| {
        let before = switches.len();
        switches.extend(
            pattern
                .find_iter(text)
                .filter(|hit| !conditional(text, hit.start()))
                .map(|hit| hit.end()),
        );
        switches.len() != before
    };
    let explicit_off = explicit(&OFF);
    let explicit_on = explicit(&ON);
    let mut previous_term = None;
    for hit in TERM.captures_iter(text) {
        let Some(found) = hit.get(0) else { continue };
        if conditional(text, found.start()) {
            continue;
        }
        if let Some(label) = hit.name("bare_end") {
            if card_before_expiry(&text[..label.start()]) {
                continue;
            }
        }
        // 逗号或空格不能单独证明账期归属。只接受紧接已认定账期或开关的并列标签，
        // 避免把 Credit card expires on 等非会员日期算作到期日。
        if let Some(gap) = hit.name("end_gap").or_else(|| hit.name("renew_gap")) {
            let boundary = text[..gap.start()].trim_end().len();
            if previous_term != Some(boundary) && !switches.contains(&boundary) {
                continue;
            }
        }
        let Some(day) = hit
            .name("date")
            .or_else(|| hit.name("zh_date"))
            .and_then(|m| calendar_day(m.as_str()))
        else {
            continue;
        };
        previous_term = Some(found.end());
        if hit.name("end").is_some() || hit.name("zh_end").is_some() {
            record(&mut info.expires_on, &mut info.conflicts.expires, day);
        } else {
            record(&mut info.renews_on, &mut info.conflicts.renews, day);
        }
    }
    // 日期有争议不代表方向未知；两类账期同时出现则连方向也不可信。
    let off = info.conflicts.expires || info.expires_on.is_some() || explicit_off;
    let on = info.conflicts.renews || info.renews_on.is_some() || explicit_on;
    match (off, on) {
        (true, false) => info.auto_renew = Some(false),
        (false, true) => info.auto_renew = Some(true),
        (true, true) => {
            info.conflicts.renewal = true;
            info.expires_on = None;
            info.renews_on = None;
        }
        _ => {}
    }
    info
}
