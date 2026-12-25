//! 纯协议家庭组与 Google One 订阅资料。套餐不参与权益等级判定。

pub(crate) mod google_one;

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FamilyMemberInfo {
    pub display_name: String,
    pub email: String,
    pub role: String, // "manager" | "parent" | "member" | "invited"
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MembershipProbeResult {
    pub family_status: String, // "in_family" | "solo" | "pending_invitation" | "not_logged_in" | "error"
    pub family_role: Option<String>, // 当前账号自己在家庭组中的角色："manager" | "parent" | "member" | "solo" | "pending_invitation"
    pub family_member_count: Option<i64>,
    pub manager_email: Option<String>,
    pub members: Vec<FamilyMemberInfo>,
    pub membership_plan: Option<String>, // Google One 订阅套餐
    pub membership_expires_on: Option<String>, // 按页面日历日保留 YYYY-MM-DD
    pub membership_renews_on: Option<String>,
    pub membership_channel: Option<String>,
    pub membership_auto_renew: Option<bool>,
    #[serde(skip)]
    pub(crate) conflicts: google_one::Conflicts,
    pub plan_source: Option<String>, // "family_details" | "google_one" | "google_one_card"
    pub checked_at: String,
    pub error: Option<String>,
}

impl MembershipProbeResult {
    pub(crate) fn family_error(checked_at: &str, message: &str) -> Self {
        Self {
            family_status: "error".to_owned(),
            family_role: None,
            family_member_count: None,
            manager_email: None,
            members: Vec::new(),
            membership_plan: None,
            membership_expires_on: None,
            membership_renews_on: None,
            membership_channel: None,
            membership_auto_renew: None,
            conflicts: Default::default(),
            plan_source: None,
            checked_at: checked_at.to_owned(),
            error: Some(message.to_owned()),
        }
    }
}
