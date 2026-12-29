//! Unified autonomy policy, configuration (`~/.config/aurora/mcp-policy.toml`),
//! and opt-in supervised approval queue (`Part D`, `A11`, `C6`).
//!
//! By default (`AURORA_MCP_POLICY=autonomous`), **no tool asks for human
//! approval**: safety is enforced via budgets, allowlists, rate limits, and
//! `dry_run`. On-screen action approvals activate only when `supervised` is
//! explicitly enabled.

use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use uuid::Uuid;

const APPROVAL_TTL: Duration = Duration::from_secs(120);
const MAX_PENDING_APPROVALS: usize = 64;
const MAX_DECIDED_APPROVALS: usize = 256;

/// Operating policy mode for MCP tool execution.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum PolicyMode {
    /// Default: agents act autonomously within configured budgets, allowlists, and rate limits.
    #[default]
    Autonomous,
    /// High-risk irreversible/costly actions pause for one-click approval in the viewer control bar.
    Supervised,
    /// Read-only mode: all lease-requiring / mutating actions are refused.
    Locked,
}

impl PolicyMode {
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "autonomous" | "auto" => Some(Self::Autonomous),
            "supervised" | "ask" => Some(Self::Supervised),
            "locked" | "readonly" | "read_only" | "hold" => Some(Self::Locked),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Autonomous => "autonomous",
            Self::Supervised => "supervised",
            Self::Locked => "locked",
        }
    }
}

/// Resolved policy loaded from optional config file + environment overrides.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct McpPolicy {
    pub mode: PolicyMode,
    pub max_pay_lindens: i32,
    pub session_pay_limit: i32,
    pub upload_budget: i32,
    pub debit_allow: String,
    pub settings_allow: Vec<String>,
    pub ask_deny_on_timeout: bool,
    pub destructive_hints: bool,
    pub supervised_pay_threshold: i32,
    pub supervised_upload_threshold: i32,
    pub policy_path: Option<PathBuf>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub load_error: Option<String>,
}

impl Default for McpPolicy {
    fn default() -> Self {
        Self {
            mode: PolicyMode::Autonomous,
            max_pay_lindens: 100,
            session_pay_limit: 500,
            upload_budget: 1000,
            debit_allow: "self".to_owned(),
            settings_allow: Vec::new(),
            ask_deny_on_timeout: false,
            destructive_hints: true,
            supervised_pay_threshold: 10,
            supervised_upload_threshold: 10,
            policy_path: None,
            load_error: None,
        }
    }
}

impl McpPolicy {
    /// Fail-closed locked policy returned when an explicitly configured policy
    /// file cannot be read or parsed.
    pub fn fail_closed(path: PathBuf, reason: impl Into<String>) -> Self {
        Self {
            mode: PolicyMode::Locked,
            max_pay_lindens: 0,
            session_pay_limit: 0,
            upload_budget: 0,
            debit_allow: "self".to_owned(),
            settings_allow: Vec::new(),
            ask_deny_on_timeout: true,
            destructive_hints: true,
            supervised_pay_threshold: 0,
            supervised_upload_threshold: 0,
            policy_path: Some(path),
            load_error: Some(reason.into()),
        }
    }

    /// Loads policy from an explicit path (failing closed to `PolicyMode::Locked`
    /// on missing/unreadable/malformed files) and applies env overrides only when
    /// the policy loaded cleanly.
    pub fn load_explicit_file(path: PathBuf) -> Self {
        match Self::try_load_file(&path) {
            Ok(mut policy) => {
                policy.apply_env();
                policy
            }
            Err(reason) => {
                log::error!(
                    "mcp policy: failed to load explicit AURORA_MCP_POLICY_FILE {}: {reason}; failing closed to Locked",
                    path.display()
                );
                Self::fail_closed(path, reason)
            }
        }
    }

    fn try_load_file(path: &std::path::Path) -> Result<Self, String> {
        let meta = std::fs::symlink_metadata(path).map_err(|e| format!("cannot stat policy file: {e}"))?;
        if meta.file_type().is_symlink() || crate::audit::is_reparse_point_meta(&meta) {
            return Err("refusing to load policy from a symlink or reparse point".into());
        }
        if !meta.file_type().is_file() {
            return Err("policy path is not a regular file".into());
        }
        let text = std::fs::read_to_string(path).map_err(|e| format!("cannot read policy file: {e}"))?;
        let map = if path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("json"))
        {
            parse_json_flat_strict(&text)?
        } else {
            parse_simple_toml_strict(&text)?
        };
        let mut policy = Self::default();
        policy.apply_map(&map)?;
        policy.policy_path = Some(path.to_path_buf());
        Ok(policy)
    }

    /// Loads policy from `$AURORA_MCP_POLICY_FILE` (or `~/.config/aurora/mcp-policy.{toml,json}`)
    /// and applies `AURORA_MCP_*` environment variable overrides on top.
    ///
    /// When `AURORA_MCP_POLICY_FILE` is explicitly set and cannot be read or parsed,
    /// fails closed to [`PolicyMode::Locked`] with zero budgets rather than silently
    /// falling back to the autonomous default.
    pub fn from_env_and_file() -> Self {
        if let Some(explicit) = std::env::var_os("AURORA_MCP_POLICY_FILE").filter(|s| !s.is_empty()) {
            return Self::load_explicit_file(PathBuf::from(explicit));
        }
        let mut policy = Self::default();
        if let Some(path) = discover_default_policy_file() {
            match Self::try_load_file(&path) {
                Ok(loaded) => policy = loaded,
                Err(reason) => {
                    log::error!(
                        "mcp policy: failed to load default policy file {}: {reason}; failing closed to Locked",
                        path.display()
                    );
                    return Self::fail_closed(path, reason);
                }
            }
        }
        policy.apply_env();
        policy
    }

    fn apply_map(&mut self, map: &HashMap<String, Value>) -> Result<(), String> {
        if let Some(raw) = map.get("mode").or_else(|| map.get("policy")) {
            let m = raw
                .as_str()
                .map(str::trim)
                .ok_or_else(|| "policy 'mode' must be a string".to_owned())?;
            let parsed = PolicyMode::parse(m).ok_or_else(|| format!("unrecognized policy mode '{m}'"))?;
            self.mode = parsed;
        }
        if let Some(v) = get_i32_strict(map, "max_pay_lindens")? {
            self.max_pay_lindens = v.max(0);
        }
        if let Some(v) = get_i32_strict(map, "session_pay_limit")? {
            self.session_pay_limit = v.max(0);
        }
        if let Some(v) = get_i32_strict(map, "upload_budget")? {
            self.upload_budget = v.max(0);
        }
        if let Some(v) = get_str_or_list_csv_strict(map, "debit_allow")? {
            self.debit_allow = v;
        }
        if let Some(list) = get_str_list_strict(map, "settings_allow")? {
            for item in list {
                if !self.settings_allow.iter().any(|x| x.eq_ignore_ascii_case(&item)) {
                    self.settings_allow.push(item);
                }
            }
        }
        if let Some(v) = get_bool_strict(map, "ask_deny_on_timeout")? {
            self.ask_deny_on_timeout = v;
        }
        if let Some(v) = get_bool_strict(map, "destructive_hints")? {
            self.destructive_hints = v;
        }
        if let Some(v) = get_i32_strict(map, "supervised_pay_threshold")? {
            self.supervised_pay_threshold = v.max(0);
        }
        if let Some(v) = get_i32_strict(map, "supervised_upload_threshold")? {
            self.supervised_upload_threshold = v.max(0);
        }
        Ok(())
    }

    fn apply_env(&mut self) {
        if let Ok(raw) = std::env::var("AURORA_MCP_POLICY")
            && !raw.trim().is_empty()
        {
            match PolicyMode::parse(&raw) {
                Some(parsed) => self.mode = parsed,
                None => {
                    let reason = format!("unrecognized AURORA_MCP_POLICY value '{}'; failing closed to Locked", raw.trim());
                    log::error!("mcp policy: {reason}");
                    self.mode = PolicyMode::Locked;
                    self.max_pay_lindens = 0;
                    self.session_pay_limit = 0;
                    self.upload_budget = 0;
                    self.ask_deny_on_timeout = true;
                    self.supervised_pay_threshold = 0;
                    self.supervised_upload_threshold = 0;
                    self.load_error = Some(reason);
                    return;
                }
            }
        }
        if let Some(v) = env_i32("AURORA_MCP_MAX_PAY_LINDENS") {
            self.max_pay_lindens = v.max(0);
        }
        if let Some(v) = env_i32("AURORA_MCP_SESSION_PAY_LIMIT") {
            self.session_pay_limit = v.max(0);
        }
        if let Some(v) = env_i32("AURORA_MCP_UPLOAD_BUDGET") {
            self.upload_budget = v.max(0);
        }
        if let Ok(raw) = std::env::var("AURORA_MCP_DEBIT_ALLOW")
            && !raw.trim().is_empty()
        {
            self.debit_allow = raw.trim().to_owned();
        }
        if let Ok(raw) = std::env::var("AURORA_MCP_SETTINGS_ALLOW") {
            for item in raw.split(',').map(str::trim).filter(|s| !s.is_empty()) {
                if !self.settings_allow.iter().any(|x| x.eq_ignore_ascii_case(item)) {
                    self.settings_allow.push(item.to_owned());
                }
            }
        }
        if let Some(v) = env_bool("AURORA_MCP_ASK_DENY_ON_TIMEOUT") {
            self.ask_deny_on_timeout = v;
        }
        if let Some(v) = env_bool("AURORA_MCP_DESTRUCTIVE_HINTS") {
            self.destructive_hints = v;
        }
        if let Some(v) = env_i32("AURORA_MCP_SUPERVISED_PAY_THRESHOLD") {
            self.supervised_pay_threshold = v.max(0);
        }
        if let Some(v) = env_i32("AURORA_MCP_SUPERVISED_UPLOAD_THRESHOLD") {
            self.supervised_upload_threshold = v.max(0);
        }
    }

    /// Comma-separated `settings_allow` list compatible with `mcp_setting_protected`.
    pub fn settings_allow_csv(&self) -> String {
        self.settings_allow.join(",")
    }

    /// Returns a structured approval reason if `mode == Supervised` and
    /// `(tool, args)` crosses the supervised threshold; `None` in `Autonomous` or `Locked`.
    pub fn requires_supervised_approval(&self, tool: &str, args: &Value) -> Option<ApprovalReason> {
        self.requires_supervised_approval_with_upload_cost(tool, args, None)
    }

    /// Variant of [`Self::requires_supervised_approval`] that applies
    /// `supervised_upload_threshold` when the viewer's quoted upload cost is known.
    pub fn requires_supervised_approval_with_upload_cost(
        &self,
        tool: &str,
        args: &Value,
        upload_cost: Option<i64>,
    ) -> Option<ApprovalReason> {
        if self.mode != PolicyMode::Supervised {
            return None;
        }
        match tool {
            "economy_pay_avatar" => {
                let raw = args
                    .get("amount")
                    .filter(|v| !v.is_null())
                    .or_else(|| args.get("amount_l$").filter(|v| !v.is_null()))
                    .and_then(Value::as_i64);
                let amount = raw.filter(|&a| a > 0 && i32::try_from(a).is_ok())?;
                (amount > i64::from(self.supervised_pay_threshold)).then_some(ApprovalReason::PayAvatar { amount })
            }
            "economy_pay_object" => {
                let raw = args
                    .get("amount")
                    .filter(|v| !v.is_null())
                    .or_else(|| args.get("amount_l$").filter(|v| !v.is_null()))
                    .and_then(Value::as_i64);
                let amount = raw.filter(|&a| a > 0 && i32::try_from(a).is_ok())?;
                let local_id = args
                    .get("target_local_id")
                    .filter(|v| !v.is_null())
                    .or_else(|| args.get("local_id").filter(|v| !v.is_null()))
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                (amount > i64::from(self.supervised_pay_threshold)).then_some(ApprovalReason::PayObject { local_id, amount })
            }
            "asset_upload" => {
                let action = args.get("action").and_then(Value::as_str).unwrap_or("").trim();
                if !matches!(action.to_ascii_lowercase().as_str(), "upload" | "start") {
                    return None;
                }
                match upload_cost {
                    Some(cost) => (cost > i64::from(self.supervised_upload_threshold)).then_some(ApprovalReason::AssetUpload),
                    None => Some(ApprovalReason::AssetUpload),
                }
            }
            "ui_click" => {
                let path = args.get("path").and_then(Value::as_str).unwrap_or("").trim().to_ascii_lowercase();
                path.ends_with("/local_mesh/import").then_some(ApprovalReason::AssetUploadUi)
            }
            "ui_invoke_menu" => {
                let menu = args.get("name").and_then(Value::as_str).unwrap_or("").trim().to_ascii_lowercase();
                matches!(menu.as_str(), "world.login" | "viewer.login" | "login").then_some(ApprovalReason::ViewerLoginMenu)
            }
            "script_prompt_respond" => {
                (args.get("grant").and_then(Value::as_bool) == Some(true)).then_some(ApprovalReason::ScriptPromptGrant)
            }
            "social_offer_respond" => {
                (args.get("accept").and_then(Value::as_bool).unwrap_or(true)).then_some(ApprovalReason::SocialOfferAccept)
            }
            "parcel_eject" => Some(ApprovalReason::ParcelEject),
            "parcel_access_list_modify" => Some(ApprovalReason::ParcelAccessListModify),
            "parcel_set_properties" => Some(ApprovalReason::ParcelSetProperties),
            "give_inventory" => Some(ApprovalReason::GiveInventory),
            "inventory_delete" => Some(ApprovalReason::InventoryDelete),
            "task_item_remove" => Some(ApprovalReason::TaskItemRemove),
            "rlva_execute" => Some(ApprovalReason::RlvaExecute),
            "prim_delete" => Some(ApprovalReason::PrimDelete),
            "viewer_login" => Some(ApprovalReason::ViewerLogin),
            "viewer_shutdown" => Some(ApprovalReason::ViewerShutdown),
            "object_take_or_derez" => {
                let action = args.get("action").and_then(Value::as_str).unwrap_or("take").trim();
                matches!(
                    action.to_ascii_lowercase().as_str(),
                    "delete" | "trash" | "return" | "take" | "derez"
                )
                .then_some(ApprovalReason::ObjectDelete)
            }
            _ => None,
        }
    }
}

/// Structured reason for a supervised approval prompt so the viewer UI can
/// render localized messages while MCP JSON/audit retains a canonical English summary.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ApprovalReason {
    PayAvatar { amount: i64 },
    PayObject { local_id: u64, amount: i64 },
    AssetUpload,
    AssetUploadUi,
    ViewerLoginMenu,
    ScriptPromptGrant,
    ParcelEject,
    ParcelAccessListModify,
    ParcelSetProperties,
    GiveInventory,
    InventoryDelete,
    TaskItemRemove,
    RlvaExecute,
    PrimDelete,
    ViewerLogin,
    ViewerShutdown,
    ObjectDelete,
    SocialOfferAccept,
}

impl ApprovalReason {
    pub fn english_summary(&self) -> String {
        match self {
            Self::PayAvatar { amount } => format!("Pay avatar L${amount}"),
            Self::PayObject { local_id, amount } => format!("Pay object {local_id} L${amount}"),
            Self::AssetUpload => "Upload staged assets to grid inventory".to_owned(),
            Self::AssetUploadUi => "Upload staged assets via UI button".to_owned(),
            Self::ViewerLoginMenu => "Initiate viewer login via menu".to_owned(),
            Self::ScriptPromptGrant => "Grant script permission request".to_owned(),
            Self::ParcelEject => "Eject / ban avatar from parcel".to_owned(),
            Self::ParcelAccessListModify => "Modify parcel access/ban list".to_owned(),
            Self::ParcelSetProperties => "Modify parcel properties".to_owned(),
            Self::GiveInventory => "Give inventory item to another avatar".to_owned(),
            Self::InventoryDelete => "Move inventory items to Trash".to_owned(),
            Self::TaskItemRemove => "Remove item from in-world object inventory".to_owned(),
            Self::RlvaExecute => "Execute RLVa commands".to_owned(),
            Self::PrimDelete => "Delete in-world prims".to_owned(),
            Self::ViewerLogin => "Initiate viewer login".to_owned(),
            Self::ViewerShutdown => "Shut down Aurora Viewer".to_owned(),
            Self::ObjectDelete => "Delete / derez in-world object".to_owned(),
            Self::SocialOfferAccept => "Accept incoming social offer (lure, friend, or group invite)".to_owned(),
        }
    }
}

/// Checks whether MCP `destructiveHint` annotations should be emitted (`true` by default).
pub fn destructive_hints_enabled() -> bool {
    McpPolicy::from_env_and_file().destructive_hints
}

/// Public snapshot of an action awaiting human approval in `Supervised` mode.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PendingApprovalView {
    pub id: String,
    pub session_id: String,
    pub tool: String,
    pub reason: ApprovalReason,
    pub summary: String,
    pub waiting_secs: u64,
}

#[derive(Debug, Clone)]
pub enum ApprovalCheck {
    Approved,
    Pending(PendingApprovalView),
    Denied,
    QueueFull,
}

#[derive(Debug, Clone)]
struct PendingItem {
    id: String,
    key: (String, String, String),
    reason: ApprovalReason,
    summary: String,
    created: Instant,
}

#[derive(Default)]
struct ApprovalState {
    pending: Vec<PendingItem>,
    approved: HashMap<(String, String, String), Instant>,
    denied: HashMap<(String, String, String), Instant>,
}

/// Queue of high-risk action requests used only under `PolicyMode::Supervised`.
#[derive(Default)]
pub struct ApprovalQueue {
    state: Mutex<ApprovalState>,
    has_pending: AtomicBool,
}

impl ApprovalQueue {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn has_pending(&self) -> bool {
        self.has_pending.load(Ordering::Acquire)
    }

    fn sync_has_pending(&self, st: &ApprovalState) {
        self.has_pending.store(!st.pending.is_empty(), Ordering::Release);
    }

    fn prune(st: &mut ApprovalState, now: Instant) {
        st.pending.retain(|p| now.duration_since(p.created) < APPROVAL_TTL);
        st.approved.retain(|_, at| now.duration_since(*at) < APPROVAL_TTL);
        st.denied.retain(|_, at| now.duration_since(*at) < APPROVAL_TTL);
    }

    /// Consumes a pre-approved matching request, reports a prior denial, or
    /// queues/returns a pending approval handle for the viewer UI.
    pub fn check_or_request(&self, session_id: &str, tool: &str, args_hash: &str, reason: ApprovalReason) -> ApprovalCheck {
        let now = Instant::now();
        let key = (session_id.to_owned(), tool.to_owned(), args_hash.to_owned());
        let mut st = self.state.lock();
        Self::prune(&mut st, now);

        if st.approved.remove(&key).is_some() {
            self.sync_has_pending(&st);
            return ApprovalCheck::Approved;
        }
        if st.denied.contains_key(&key) {
            self.sync_has_pending(&st);
            return ApprovalCheck::Denied;
        }
        if let Some(existing) = st.pending.iter().find(|p| p.key == key) {
            self.sync_has_pending(&st);
            return ApprovalCheck::Pending(PendingApprovalView {
                id: existing.id.clone(),
                session_id: existing.key.0.clone(),
                tool: existing.key.1.clone(),
                reason: existing.reason.clone(),
                summary: existing.summary.clone(),
                waiting_secs: now.duration_since(existing.created).as_secs(),
            });
        }
        if st.pending.len() >= MAX_PENDING_APPROVALS {
            self.sync_has_pending(&st);
            return ApprovalCheck::QueueFull;
        }
        let summary = reason.english_summary();
        let item = PendingItem {
            id: Uuid::new_v4().to_string(),
            key,
            reason: reason.clone(),
            summary: summary.clone(),
            created: now,
        };
        let view = PendingApprovalView {
            id: item.id.clone(),
            session_id: item.key.0.clone(),
            tool: item.key.1.clone(),
            reason,
            summary,
            waiting_secs: 0,
        };
        st.pending.push(item);
        self.sync_has_pending(&st);
        ApprovalCheck::Pending(view)
    }

    /// Clears all pending, approved, and denied entries (e.g. on human TakeBack / Hold / lease end).
    pub fn clear(&self) {
        let mut st = self.state.lock();
        st.pending.clear();
        st.approved.clear();
        st.denied.clear();
        self.sync_has_pending(&st);
    }

    fn trim_decided_map(map: &mut HashMap<(String, String, String), Instant>) {
        while map.len() >= MAX_DECIDED_APPROVALS {
            let Some(oldest) = map.iter().min_by_key(|(_, at)| *at).map(|(k, _)| k.clone()) else {
                break;
            };
            map.remove(&oldest);
        }
    }

    /// Oldest pending approval request for the viewer's control bar overlay.
    pub fn next_pending(&self) -> Option<PendingApprovalView> {
        let now = Instant::now();
        let mut st = self.state.lock();
        Self::prune(&mut st, now);
        self.sync_has_pending(&st);
        st.pending.first().map(|p| PendingApprovalView {
            id: p.id.clone(),
            session_id: p.key.0.clone(),
            tool: p.key.1.clone(),
            reason: p.reason.clone(),
            summary: p.summary.clone(),
            waiting_secs: now.duration_since(p.created).as_secs(),
        })
    }

    pub fn approve(&self, id: &str) -> bool {
        let now = Instant::now();
        let mut st = self.state.lock();
        Self::prune(&mut st, now);
        let Some(pos) = st.pending.iter().position(|p| p.id == id) else {
            self.sync_has_pending(&st);
            return false;
        };
        let item = st.pending.remove(pos);
        st.denied.remove(&item.key);
        Self::trim_decided_map(&mut st.approved);
        st.approved.insert(item.key, now);
        self.sync_has_pending(&st);
        true
    }

    pub fn deny(&self, id: &str) -> bool {
        let now = Instant::now();
        let mut st = self.state.lock();
        Self::prune(&mut st, now);
        let Some(pos) = st.pending.iter().position(|p| p.id == id) else {
            self.sync_has_pending(&st);
            return false;
        };
        let item = st.pending.remove(pos);
        st.approved.remove(&item.key);
        Self::trim_decided_map(&mut st.denied);
        st.denied.insert(item.key, now);
        self.sync_has_pending(&st);
        true
    }
}

fn path_entry_present_or_unreadable(path: &std::path::Path) -> bool {
    match std::fs::symlink_metadata(path) {
        Ok(_) => true,
        Err(e) => e.kind() != std::io::ErrorKind::NotFound,
    }
}

fn discover_default_policy_file() -> Option<PathBuf> {
    let mut dirs = Vec::new();
    if cfg!(windows) {
        if let Some(dir) = std::env::var_os("APPDATA").filter(|s| !s.is_empty()) {
            dirs.push(PathBuf::from(dir).join("Aurora"));
        }
        if let Some(dir) = std::env::var_os("LOCALAPPDATA").filter(|s| !s.is_empty()) {
            dirs.push(PathBuf::from(dir).join("Aurora"));
        }
        if let Some(home) = std::env::var_os("USERPROFILE").filter(|s| !s.is_empty()) {
            dirs.push(PathBuf::from(home).join(".config").join("aurora"));
        }
    } else if let Some(config_dir) = std::env::var_os("XDG_CONFIG_HOME")
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME")
                .filter(|s| !s.is_empty())
                .map(|h| PathBuf::from(h).join(".config"))
        })
    {
        dirs.push(config_dir.join("aurora"));
    }
    for aurora_dir in dirs {
        let toml_path = aurora_dir.join("mcp-policy.toml");
        if path_entry_present_or_unreadable(&toml_path) {
            return Some(toml_path);
        }
        let json_path = aurora_dir.join("mcp-policy.json");
        if path_entry_present_or_unreadable(&json_path) {
            return Some(json_path);
        }
    }
    None
}

fn parse_json_flat_strict(text: &str) -> Result<HashMap<String, Value>, String> {
    let value: Value = serde_json::from_str(text).map_err(|e| format!("invalid JSON policy: {e}"))?;
    let Value::Object(root) = value else {
        return Err("JSON policy root must be an object".into());
    };
    let mut out = HashMap::new();
    for (k, v) in root {
        if let Value::Object(sub) = v {
            for (sk, sv) in sub {
                out.entry(sk).or_insert(sv);
            }
        } else {
            out.insert(k, v);
        }
    }
    Ok(out)
}

fn parse_simple_toml_strict(text: &str) -> Result<HashMap<String, Value>, String> {
    let mut out = HashMap::new();
    let mut section = String::new();
    for (idx, raw_line) in text.lines().enumerate() {
        let line = strip_toml_comment(raw_line).trim();
        if line.is_empty() {
            continue;
        }
        if line.starts_with('[') {
            let Some(inner) = line.strip_prefix('[').and_then(|s| s.strip_suffix(']')) else {
                return Err(format!("invalid TOML section header on line {}", idx + 1));
            };
            section = inner.trim().to_ascii_lowercase();
            continue;
        }
        let Some((raw_k, raw_v)) = line.split_once('=') else {
            return Err(format!("invalid TOML entry on line {} (expected key = value)", idx + 1));
        };
        let key = raw_k.trim().to_ascii_lowercase();
        if key.is_empty() {
            return Err(format!("empty TOML key on line {}", idx + 1));
        }
        let Some(val) = parse_toml_value(raw_v.trim()) else {
            return Err(format!("invalid TOML value for '{key}' on line {}", idx + 1));
        };
        if !section.is_empty() {
            out.insert(format!("{section}.{key}"), val.clone());
        }
        out.entry(key).or_insert(val);
    }
    Ok(out)
}

/// Lightweight zero-dependency TOML subset parser supporting `#` comments,
/// `[section]` headers, strings, integers, booleans, and single-line string arrays.
pub fn parse_simple_toml(text: &str) -> HashMap<String, Value> {
    let mut out = HashMap::new();
    let mut section = String::new();
    for raw_line in text.lines() {
        let line = strip_toml_comment(raw_line).trim();
        if line.is_empty() {
            continue;
        }
        if let Some(inner) = line.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
            section = inner.trim().to_ascii_lowercase();
            continue;
        }
        let Some((raw_k, raw_v)) = line.split_once('=') else {
            continue;
        };
        let key = raw_k.trim().to_ascii_lowercase();
        let Some(val) = parse_toml_value(raw_v.trim()) else {
            continue;
        };
        if !section.is_empty() {
            out.insert(format!("{section}.{key}"), val.clone());
        }
        out.entry(key).or_insert(val);
    }
    out
}

fn strip_toml_comment(line: &str) -> &str {
    let mut in_dq = false;
    let mut in_sq = false;
    let mut escaped = false;
    for (idx, ch) in line.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        match ch {
            '\\' if in_dq => escaped = true,
            '"' if !in_sq => in_dq = !in_dq,
            '\'' if !in_dq => in_sq = !in_sq,
            '#' if !in_dq && !in_sq => return &line[..idx],
            _ => {}
        }
    }
    line
}

fn split_toml_array_elements(inner: &str) -> Option<Vec<&str>> {
    let mut parts = Vec::new();
    let mut start = 0usize;
    let mut in_dq = false;
    let mut in_sq = false;
    let mut escaped = false;
    let mut depth = 0usize;
    for (idx, ch) in inner.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        match ch {
            '\\' if in_dq => escaped = true,
            '"' if !in_sq => in_dq = !in_dq,
            '\'' if !in_dq => in_sq = !in_sq,
            '[' if !in_dq && !in_sq => depth += 1,
            ']' if !in_dq && !in_sq => {
                depth = depth.checked_sub(1)?;
            }
            ',' if !in_dq && !in_sq && depth == 0 => {
                parts.push(&inner[start..idx]);
                start = idx + 1;
            }
            _ => {}
        }
    }
    if in_dq || in_sq || depth != 0 || escaped {
        return None;
    }
    parts.push(&inner[start..]);
    Some(parts)
}

fn parse_toml_value(raw: &str) -> Option<Value> {
    if raw == "true" {
        return Some(Value::Bool(true));
    }
    if raw == "false" {
        return Some(Value::Bool(false));
    }
    if let Ok(n) = raw.parse::<i64>() {
        return Some(Value::Number(n.into()));
    }
    if let Some(inner) = raw.strip_prefix('"').and_then(|s| s.strip_suffix('"')) {
        return Some(Value::String(inner.replace("\\\"", "\"").replace("\\\\", "\\")));
    }
    if let Some(inner) = raw.strip_prefix('\'').and_then(|s| s.strip_suffix('\'')) {
        return Some(Value::String(inner.to_owned()));
    }
    if let Some(inner) = raw.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
        let parts = split_toml_array_elements(inner)?;
        let mut arr = Vec::new();
        for (idx, part) in parts.iter().enumerate() {
            let p = part.trim();
            if p.is_empty() {
                if idx + 1 == parts.len() {
                    continue;
                }
                return None;
            }
            arr.push(parse_toml_value(p)?);
        }
        return Some(Value::Array(arr));
    }
    None
}

fn get_i32_strict(map: &HashMap<String, Value>, key: &str) -> Result<Option<i32>, String> {
    let Some(val) = map.get(key) else {
        return Ok(None);
    };
    let n = val
        .as_i64()
        .ok_or_else(|| format!("policy key '{key}' must be an integer"))?;
    let v = i32::try_from(n).map_err(|_| format!("policy key '{key}' ({n}) is out of i32 range"))?;
    Ok(Some(v))
}

fn get_bool_strict(map: &HashMap<String, Value>, key: &str) -> Result<Option<bool>, String> {
    let Some(val) = map.get(key) else {
        return Ok(None);
    };
    val.as_bool()
        .map(Some)
        .ok_or_else(|| format!("policy key '{key}' must be a boolean"))
}

fn get_str_list_strict(map: &HashMap<String, Value>, key: &str) -> Result<Option<Vec<String>>, String> {
    let Some(val) = map.get(key) else {
        return Ok(None);
    };
    match val {
        Value::Array(arr) => {
            let mut out = Vec::with_capacity(arr.len());
            for (idx, item) in arr.iter().enumerate() {
                let s = item
                    .as_str()
                    .ok_or_else(|| format!("policy key '{key}[{idx}]' must be a string"))?
                    .trim();
                if !s.is_empty() {
                    out.push(s.to_owned());
                }
            }
            Ok(Some(out))
        }
        Value::String(s) => Ok(Some(
            s.split(',').map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned).collect(),
        )),
        _ => Err(format!("policy key '{key}' must be a string or array of strings")),
    }
}

fn get_str_or_list_csv_strict(map: &HashMap<String, Value>, key: &str) -> Result<Option<String>, String> {
    get_str_list_strict(map, key).map(|opt| opt.map(|list| list.join(",")))
}

fn env_i32(key: &str) -> Option<i32> {
    std::env::var(key).ok().and_then(|s| s.trim().parse::<i32>().ok())
}

fn env_bool(key: &str) -> Option<bool> {
    let val = std::env::var(key).ok()?;
    match val.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Some(true),
        "0" | "false" | "no" | "off" => Some(false),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn default_policy_is_autonomous_with_expected_caps() {
        let p = McpPolicy::default();
        assert_eq!(p.mode, PolicyMode::Autonomous);
        assert_eq!(p.max_pay_lindens, 100);
        assert_eq!(p.session_pay_limit, 500);
        assert_eq!(p.upload_budget, 1000);
        assert_eq!(p.debit_allow, "self");
        assert!(!p.ask_deny_on_timeout);
        assert!(p.destructive_hints);
        assert!(
            p.requires_supervised_approval("economy_pay_avatar", &json!({ "amount": 99 }))
                .is_none()
        );
    }

    #[test]
    fn simple_toml_parses_sections_comments_and_arrays() {
        let toml = r#"
# Aurora policy config
mode = "supervised"
ask_deny_on_timeout = true # strict timeout
destructive_hints = false

[limits]
max_pay_lindens = 250
upload_budget = 2000
debit_allow = ["self", "Trusted Creator"]
settings_allow = ["camera.fov", "draw_distance"]
"#;
        let map = parse_simple_toml(toml);
        let mut p = McpPolicy::default();
        p.apply_map(&map).expect("valid policy map");

        assert_eq!(p.mode, PolicyMode::Supervised);
        assert!(p.ask_deny_on_timeout);
        assert!(!p.destructive_hints);
        assert_eq!(p.max_pay_lindens, 250);
        assert_eq!(p.upload_budget, 2000);
        assert_eq!(p.debit_allow, "self,Trusted Creator");
        assert_eq!(p.settings_allow, vec!["camera.fov", "draw_distance"]);
    }

    #[test]
    fn supervised_thresholds_and_approval_queue_consume_once() {
        let p = McpPolicy {
            mode: PolicyMode::Supervised,
            supervised_pay_threshold: 10,
            ..Default::default()
        };
        assert!(
            p.requires_supervised_approval("economy_pay_avatar", &json!({ "amount": 5 }))
                .is_none()
        );
        let reason = p
            .requires_supervised_approval("economy_pay_avatar", &json!({ "amount": 25 }))
            .expect("above threshold requires approval");
        assert!(reason.english_summary().contains("25"));

        let q = ApprovalQueue::new();
        let req_id = match q.check_or_request("s1", "economy_pay_avatar", "hash1", reason.clone()) {
            ApprovalCheck::Pending(v) => v.id,
            other => panic!("expected Pending, got {other:?}"),
        };
        assert_eq!(q.next_pending().expect("pending view").id, req_id);
        assert!(q.approve(&req_id));
        assert!(matches!(
            q.check_or_request("s1", "economy_pay_avatar", "hash1", reason.clone()),
            ApprovalCheck::Approved
        ));
        // Consumed once; second call re-requests approval.
        assert!(matches!(
            q.check_or_request("s1", "economy_pay_avatar", "hash1", reason.clone()),
            ApprovalCheck::Pending(_)
        ));

        let req_id2 = q.next_pending().expect("second pending").id;
        assert!(q.deny(&req_id2));
        assert!(matches!(
            q.check_or_request("s1", "economy_pay_avatar", "hash1", reason),
            ApprovalCheck::Denied
        ));
    }

    #[test]
    fn supervised_gates_prevent_whitespace_ui_and_high_impact_bypasses() {
        let p = McpPolicy {
            mode: PolicyMode::Supervised,
            ..Default::default()
        };
        // Whitespace-padded action must not bypass asset_upload or object_take_or_derez
        assert!(
            p.requires_supervised_approval("asset_upload", &json!({ "action": " upload " }))
                .is_some()
        );
        assert!(
            p.requires_supervised_approval("asset_upload", &json!({ "action": "\tSTART\n" }))
                .is_some()
        );
        assert!(
            p.requires_supervised_approval("asset_upload", &json!({ "action": "status" }))
                .is_none()
        );
        assert!(
            p.requires_supervised_approval("object_take_or_derez", &json!({ "action": " delete " }))
                .is_some()
        );

        // UI click shortcut to L$-spending upload and UI login menu must be gated
        assert!(
            p.requires_supervised_approval("ui_click", &json!({ "path": "/main_view/local_mesh/import" }))
                .is_some()
        );
        assert!(
            p.requires_supervised_approval("ui_click", &json!({ "path": "/main_view/floaters/inventory" }))
                .is_none()
        );
        assert!(
            p.requires_supervised_approval("ui_invoke_menu", &json!({ "name": " world.login " }))
                .is_some()
        );
        assert!(
            p.requires_supervised_approval("ui_invoke_menu", &json!({ "name": "build.open" }))
                .is_none()
        );

        // High-impact destructive / privilege tools
        for tool in [
            "task_item_remove",
            "rlva_execute",
            "parcel_access_list_modify",
            "parcel_set_properties",
            "viewer_login",
        ] {
            assert!(
                p.requires_supervised_approval(tool, &json!({})).is_some(),
                "{tool} must require approval"
            );
        }
    }

    #[test]
    fn explicit_policy_file_missing_or_malformed_fails_closed_to_locked() {
        let missing = std::env::temp_dir().join(format!("aurora-missing-policy-{}.toml", Uuid::new_v4().simple()));
        let p = McpPolicy::load_explicit_file(missing);
        assert_eq!(p.mode, PolicyMode::Locked);
        assert_eq!(p.max_pay_lindens, 0);
        assert_eq!(p.upload_budget, 0);
        assert!(p.load_error.is_some());

        let bad_json = std::env::temp_dir().join(format!("aurora-bad-policy-{}.json", Uuid::new_v4().simple()));
        std::fs::write(&bad_json, "{not valid json").expect("write bad json");
        let p2 = McpPolicy::load_explicit_file(bad_json.clone());
        assert_eq!(p2.mode, PolicyMode::Locked);
        assert!(p2.load_error.is_some());
        let _ = std::fs::remove_file(&bad_json);

        let bad_toml = std::env::temp_dir().join(format!("aurora-bad-policy-{}.toml", Uuid::new_v4().simple()));
        std::fs::write(&bad_toml, "mode = \"supervised\"\nthis is not valid toml\n").expect("write bad toml");
        let p3 = McpPolicy::load_explicit_file(bad_toml.clone());
        assert_eq!(p3.mode, PolicyMode::Locked);
        assert!(p3.load_error.is_some());
        let _ = std::fs::remove_file(&bad_toml);

        // Wrong-typed JSON field and bad TOML array element both fail closed to Locked.
        let wrong_type = std::env::temp_dir().join(format!("aurora-wrong-type-{}.json", Uuid::new_v4().simple()));
        std::fs::write(&wrong_type, r#"{"mode":"autonomous","max_pay_lindens":"nope"}"#).expect("write wrong type");
        let p4 = McpPolicy::load_explicit_file(wrong_type.clone());
        assert_eq!(p4.mode, PolicyMode::Locked);
        assert!(p4.load_error.is_some());
        let _ = std::fs::remove_file(&wrong_type);

        let bad_arr = std::env::temp_dir().join(format!("aurora-bad-arr-{}.toml", Uuid::new_v4().simple()));
        std::fs::write(&bad_arr, "mode = \"autonomous\"\nsettings_allow = [\"a\", unquoted]\n").expect("write bad arr");
        let p5 = McpPolicy::load_explicit_file(bad_arr.clone());
        assert_eq!(p5.mode, PolicyMode::Locked);
        assert!(p5.load_error.is_some());
        let _ = std::fs::remove_file(&bad_arr);
    }

    #[test]
    fn supervised_null_fallback_take_derez_social_offer_and_upload_threshold() {
        let p = McpPolicy {
            mode: PolicyMode::Supervised,
            supervised_pay_threshold: 5,
            supervised_upload_threshold: 10,
            ..Default::default()
        };
        // Explicit null on primary key must fall back to alias key.
        assert!(matches!(
            p.requires_supervised_approval("economy_pay_avatar", &json!({ "amount": null, "amount_l$": 50 })),
            Some(ApprovalReason::PayAvatar { amount: 50 })
        ));
        assert!(matches!(
            p.requires_supervised_approval(
                "economy_pay_object",
                &json!({ "amount": null, "amount_l$": 20, "target_local_id": null, "local_id": 77 })
            ),
            Some(ApprovalReason::PayObject {
                local_id: 77,
                amount: 20
            })
        ));
        // object_take_or_derez gates delete/trash/return/take/derez (including default "take").
        for action in ["delete", "trash", "return", "take", "derez"] {
            assert!(
                p.requires_supervised_approval("object_take_or_derez", &json!({ "action": action }))
                    .is_some(),
                "action {action} must require approval"
            );
        }
        assert!(p.requires_supervised_approval("object_take_or_derez", &json!({})).is_some());

        // social_offer_respond gates accept: true (and omitted default), not accept: false.
        assert_eq!(
            p.requires_supervised_approval("social_offer_respond", &json!({ "notification_id": 1 })),
            Some(ApprovalReason::SocialOfferAccept)
        );
        assert_eq!(
            p.requires_supervised_approval("social_offer_respond", &json!({ "notification_id": 1, "accept": false })),
            None
        );

        // supervised_upload_threshold gates uploads over threshold (or unknown cost).
        assert!(
            p.requires_supervised_approval_with_upload_cost("asset_upload", &json!({ "action": "upload" }), Some(10))
                .is_none()
        );
        assert!(
            p.requires_supervised_approval_with_upload_cost("asset_upload", &json!({ "action": "upload" }), Some(11))
                .is_some()
        );
        assert!(
            p.requires_supervised_approval_with_upload_cost("asset_upload", &json!({ "action": "upload" }), None)
                .is_some()
        );
    }
}
