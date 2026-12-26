//! 只读读取 Kettu 桌面端与 Daemon 的会话状态、多账号目录配置及 `usage.db` 历史溯源记录。
//!
//! Kettu 删除会话时会从 `state/sessions.json` 与 `state/threads.db` 硬删除会话，但在此之前会将
//! 用量刷入 `state/usage.db`（`source = 'kettu'`）且永不删除。用 `usage.db` 中 `source = 'kettu'`
//! 的记录减去当前仍存活的会话集合，就能精确识别已在 Kettu 中删除的原生会话，同时完全不触碰用户在
//! 独立终端运行的 CLI 会话（`source = 'log'`）。

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

use serde_json::Value;

use crate::scan::{self, Agent};

/// Kettu 中的一个存活会话（来自 `state/sessions.json` 或 `state/threads.db`）。
#[derive(Clone, Debug)]
pub struct Session {
    pub id: String,
    pub agent_id: String,
    pub acp_session_id: String,
    pub project_path: String,
    pub scratch: bool,
    pub title: Option<String>,
    pub custom_title: Option<String>,
    pub created_at: i64,
    pub updated_at: i64,
    pub archived_at: Option<i64>,
    pub pinned_at: Option<i64>,
    pub parent_id: Option<String>,
    pub origin: String,
    pub model: Option<String>,
    pub branch: Option<String>,
    pub worktree_path: Option<String>,
    #[allow(dead_code)]
    pub external_worktree: bool,
    pub config_dir: Option<String>,
    pub pull_requests: Vec<String>,
    /// 该会话在切换智能体前曾绑定过的旧原生会话 `(agent_id, acp_session_id)`。
    pub earlier: Vec<(String, String)>,
    /// 若该会话由外部导入，记录 `(source_harness, source_session_id)`（非 fork）。
    pub import_source: Option<(String, String)>,
}

/// Kettu 中的一个项目（来自 `state/projects.json`）。
#[derive(Clone, Debug)]
pub struct Project {
    pub path: String,
    pub name: String,
    pub custom_name: bool,
    #[allow(dead_code)]
    pub added_at: i64,
    #[allow(dead_code)]
    pub last_opened_at: i64,
    #[allow(dead_code)]
    pub pinned_at: Option<i64>,
    #[allow(dead_code)]
    pub archived_at: Option<i64>,
}

/// 从 `usage.db`（`source = 'kettu'`）识别出的 Kettu 发起过的原生会话关联。
#[derive(Clone, Debug)]
pub struct RecordedNative {
    /// Kettu 侧逻辑线程键，例如 `kettu:<sessionId>`、`kettu-task:<uuid>` 或 `kettu-sub:<id>`。
    pub owner_key: String,
    /// Kettu 原始会话 ID（普通会话才有；隐藏任务或独立子智能体行没有）。
    pub kettu_session_id: Option<String>,
    /// 是否为 `ob-sub:` 形式的 Antigravity 子智能体用量记录。
    pub is_subagent_row: bool,
    /// Kettu 的 `agent_id`（如 `claude-code`、`claude-code~work`、`codex`、`pi`、`antigravity`、`opencode`）。
    pub agent_id: String,
    /// 智能体侧原生会话 ID。
    pub native_id: String,
}

/// 读取一个或多个 Kettu 数据目录汇总后的只读快照。
#[derive(Clone, Debug, Default)]
pub struct Kettu {
    pub projects: Vec<Project>,
    /// 当前存活的 Kettu 会话。
    pub sessions: Vec<Session>,
    /// `usage.db` 中 `source = 'kettu'` 记录过的全部原生会话。
    pub recorded: Vec<RecordedNative>,
    /// 处于运行或预热状态的原生会话 ID（来自 `running-sessions.json` / `prepared-sessions.json`）。
    pub active_natives: HashSet<String>,
    /// Kettu `settings.json` 中配置的额外智能体隔离目录（多账号 `addedAgents` 及自定义 `configDir`）。
    pub extra_roots: BTreeMap<Agent, Vec<PathBuf>>,
    /// Kettu 中已注册的自定义/多账号智能体 `agent_id -> config_dir`。
    pub agent_configs: HashMap<String, PathBuf>,
    /// 读取过程中的非致命提示。
    pub notes: Vec<String>,
}

fn text(value: &Value, key: &str) -> Option<String> {
    value.get(key).and_then(Value::as_str).map(str::to_owned)
}

fn i64_field(value: &Value, key: &str) -> Option<i64> {
    value
        .get(key)
        .and_then(|v| v.as_i64().or_else(|| v.as_f64().map(|f| f as i64)))
}

/// 剥离 Kettu 多账号智能体 ID 的 `~<slug>` 后缀，返回底层 `harnessId`。
pub fn harness_of(agent_id: &str) -> &str {
    agent_id.split('~').next().unwrap_or(agent_id)
}

/// 判断目录是否是已存在的 Kettu 数据目录。
pub fn is_present(dir: &Path) -> bool {
    dir.is_dir() && (dir.join("state").is_dir() || dir.join("settings.json").is_file())
}

/// Kettu 桌面端的默认数据目录。
pub fn default_desktop_dir(home: &Path) -> PathBuf {
    if let Some(override_dir) = std::env::var_os("KETTU_DATA").filter(|v| !v.is_empty()) {
        return PathBuf::from(override_dir);
    }
    if cfg!(windows) {
        if let Some(appdata) = std::env::var_os("APPDATA").filter(|v| !v.is_empty()) {
            return PathBuf::from(appdata).join("Kettu");
        }
        return home.join("AppData").join("Roaming").join("Kettu");
    }
    if cfg!(target_os = "macos") {
        return home.join("Library").join("Application Support").join("Kettu");
    }
    if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
    {
        return xdg.join("Kettu");
    }
    home.join(".config").join("Kettu")
}

/// Kettu Daemon 的默认数据目录。
pub fn default_daemon_dir(home: &Path) -> Option<PathBuf> {
    if let Some(override_dir) = std::env::var_os("KETTU_DAEMON_DATA").filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(override_dir));
    }
    if cfg!(target_os = "macos") {
        return Some(home.join("Library").join("Application Support").join("Kettu Daemon"));
    }
    if let Some(xdg) = std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
    {
        return Some(xdg.join("kettu"));
    }
    Some(home.join(".local").join("share").join("kettu"))
}

/// 只读加载给定 Kettu 数据目录列表中的会话、项目、多账号配置和 `usage.db` 历史记录。
pub fn load_dirs(dirs: &[PathBuf]) -> Result<Kettu, String> {
    let mut out = Kettu::default();
    let home = std::env::home_dir();
    for dir in dirs {
        if !is_present(dir) {
            continue;
        }
        load_one(dir, home.as_deref(), &mut out)?;
    }
    Ok(out)
}

fn push_extra_root(map: &mut BTreeMap<Agent, Vec<PathBuf>>, agent: Agent, path: PathBuf) {
    if path.as_os_str().is_empty() {
        return;
    }
    let list = map.entry(agent).or_default();
    if !list.contains(&path) {
        list.push(path);
    }
}

fn load_one(dir: &Path, home: Option<&Path>, out: &mut Kettu) -> Result<(), String> {
    // 1. settings.json：解析默认智能体覆盖目录与 addedAgents 多账号隔离目录。
    let settings_path = dir.join("settings.json");
    if settings_path.is_file() {
        match fs::read_to_string(&settings_path)
            .ok()
            .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        {
            Some(settings) => {
                if let Some(agents) = settings.get("agents").and_then(Value::as_object) {
                    for (harness, cfg) in agents {
                        if let Some(agent) = Agent::from_kettu_agent(harness)
                            && let Some(config_dir) = text(cfg, "configDir").filter(|s| !s.trim().is_empty())
                        {
                            let path = PathBuf::from(config_dir.trim());
                            out.agent_configs.insert(harness.clone(), path.clone());
                            push_extra_root(&mut out.extra_roots, agent, path);
                        }
                    }
                }
                if let Some(added) = settings.get("addedAgents").and_then(Value::as_array) {
                    for entry in added {
                        let Some(id) = text(entry, "id").filter(|s| !s.is_empty()) else {
                            continue;
                        };
                        let Some(agent) = Agent::from_kettu_agent(&id) else {
                            continue;
                        };
                        let path = text(entry, "configDir")
                            .filter(|s| !s.trim().is_empty())
                            .map(|s| PathBuf::from(s.trim()))
                            .or_else(|| home.map(|h| h.join(".kettu").join("agents").join(&id)));
                        if let Some(path) = path {
                            out.agent_configs.insert(id, path.clone());
                            push_extra_root(&mut out.extra_roots, agent, path);
                        }
                    }
                }
            }
            None => out
                .notes
                .push(format!("无法解析 Kettu 配置文件 {}，已跳过其中的多账号目录", settings_path.display())),
        }
    }

    let state_dir = dir.join("state");

    // 2. state/projects.json
    let projects_path = state_dir.join("projects.json");
    if projects_path.is_file()
        && let Ok(raw) = fs::read_to_string(&projects_path)
        && let Ok(val) = serde_json::from_str::<Value>(&raw)
        && let Some(list) = val.get("projects").and_then(Value::as_array)
    {
        for item in list {
            let (Some(path), Some(name)) = (text(item, "path"), text(item, "name")) else {
                continue;
            };
            out.projects.push(Project {
                path,
                name,
                custom_name: item.get("customName").and_then(Value::as_bool).unwrap_or(false),
                added_at: i64_field(item, "addedAt").unwrap_or(0),
                last_opened_at: i64_field(item, "lastOpenedAt").unwrap_or(0),
                pinned_at: i64_field(item, "pinnedAt"),
                archived_at: i64_field(item, "archivedAt"),
            });
        }
    }

    // 3. state/sessions.json
    let mut seen_sessions = HashSet::new();
    let sessions_path = state_dir.join("sessions.json");
    if sessions_path.is_file() {
        let raw = fs::read_to_string(&sessions_path)
            .map_err(|e| format!("无法读取 Kettu 会话索引 {}：{e}", sessions_path.display()))?;
        let val: Value = serde_json::from_str(&raw)
            .map_err(|e| format!("无法解析 Kettu 会话索引 {}：{e}", sessions_path.display()))?;
        if let Some(list) = val.get("sessions").and_then(Value::as_array) {
            for item in list {
                let Some(session) = parse_session_record(item) else {
                    continue;
                };
                if let Some(agent) = Agent::from_kettu_agent(&session.agent_id)
                    && let Some(cfg) = session.config_dir.as_deref().filter(|s| !s.trim().is_empty())
                {
                    push_extra_root(&mut out.extra_roots, agent, PathBuf::from(cfg));
                }
                seen_sessions.insert(session.id.clone());
                out.sessions.push(session);
            }
        }
    }

    // 4. state/threads.db：补充尚未落盘到 sessions.json 或仅存于 threads 表的存活会话。
    let threads_db = state_dir.join("threads.db");
    if threads_db.is_file() {
        match scan::open_readable(&threads_db) {
            Ok(con) => {
                if scan::table_names(&con).unwrap_or_default().iter().any(|t| t == "threads")
                    && let Ok(mut stmt) =
                        con.prepare("select session_id, agent_id, acp_session_id, session_json from threads")
                    && let Ok(rows) = stmt.query_map([], |row| {
                        Ok((
                            row.get::<_, String>(0)?,
                            row.get::<_, String>(1)?,
                            row.get::<_, String>(2)?,
                            row.get::<_, Option<String>>(3)?,
                        ))
                    })
                {
                    for (id, agent_id, acp_session_id, session_json) in rows.flatten() {
                        if seen_sessions.contains(&id) {
                            // 若 threads.db 中的 acp_session_id 与 sessions.json 不同，也将其记入 earlier 以防误删。
                            if !acp_session_id.is_empty()
                                && let Some(existing) = out.sessions.iter_mut().find(|s| s.id == id)
                                && existing.acp_session_id != acp_session_id
                                && !existing
                                    .earlier
                                    .iter()
                                    .any(|(a, n)| a == &agent_id && n == &acp_session_id)
                            {
                                existing.earlier.push((agent_id, acp_session_id));
                            }
                            continue;
                        }
                        let parsed = session_json
                            .as_deref()
                            .and_then(|s| serde_json::from_str::<Value>(s).ok());
                        let title = parsed.as_ref().and_then(|v| text(v, "title")).filter(|t| !t.trim().is_empty());
                        let project_path = parsed
                            .as_ref()
                            .and_then(|v| text(v, "projectPath"))
                            .unwrap_or_default();
                        seen_sessions.insert(id.clone());
                        out.sessions.push(Session {
                            id,
                            agent_id,
                            acp_session_id,
                            project_path,
                            scratch: false,
                            title,
                            custom_title: None,
                            created_at: 0,
                            updated_at: 0,
                            archived_at: None,
                            pinned_at: None,
                            parent_id: parsed.as_ref().and_then(|v| text(v, "parentId")),
                            origin: parsed
                                .as_ref()
                                .and_then(|v| text(v, "origin"))
                                .unwrap_or_else(|| "user".to_owned()),
                            model: parsed.as_ref().and_then(|v| text(v, "model")),
                            branch: parsed.as_ref().and_then(|v| text(v, "branch")),
                            worktree_path: None,
                            external_worktree: false,
                            config_dir: None,
                            pull_requests: Vec::new(),
                            earlier: Vec::new(),
                            import_source: None,
                        });
                    }
                }
            }
            Err(e) => out.notes.push(format!("无法读取 Kettu 线程库 {}：{e}", threads_db.display())),
        }
    }

    // 5. running-sessions.json 与 prepared-sessions.json：保护运行中与预热中的原生会话。
    for file in ["running-sessions.json", "prepared-sessions.json"] {
        let path = state_dir.join(file);
        if path.is_file()
            && let Ok(raw) = fs::read_to_string(&path)
            && let Ok(val) = serde_json::from_str::<Value>(&raw)
        {
            collect_active_native_ids(&val, &mut out.active_natives);
        }
    }

    // 6. state/usage.db：严格筛选 `source = 'kettu'`，绝不纳入终端独立会话（`source = 'log'`）。
    let usage_db = state_dir.join("usage.db");
    if usage_db.is_file() {
        let con = scan::open_readable(&usage_db)
            .map_err(|e| format!("无法打开 Kettu 用量数据库 {}：{e}", usage_db.display()))?;
        if scan::table_names(&con).unwrap_or_default().iter().any(|t| t == "usage") {
            let mut stmt = con
                .prepare("select key, agent_id, session_id from usage where source = 'kettu'")
                .map_err(|e| format!("查询 Kettu 用量记录失败：{e}"))?;
            let mut rows = stmt.query([]).map_err(|e| e.to_string())?;
            while let Some(row) = rows.next().map_err(|e| e.to_string())? {
                let key: String = row.get(0).map_err(|e| e.to_string())?;
                let agent_id: String = row.get(1).map_err(|e| e.to_string())?;
                let session_id: Option<String> = row.get(2).ok().flatten();
                if let Some(rec) = parse_usage_row(&key, &agent_id, session_id.as_deref()) {
                    out.recorded.push(rec);
                }
            }
        }
    }

    Ok(())
}

fn parse_session_record(item: &Value) -> Option<Session> {
    let id = text(item, "id")?;
    let agent_id = text(item, "agentId")?;
    let acp_session_id = text(item, "acpSessionId").unwrap_or_default();
    let project_path = text(item, "projectPath").unwrap_or_default();
    let custom_title = text(item, "customTitle").filter(|t| !t.trim().is_empty());
    let title = text(item, "title").filter(|t| !t.trim().is_empty());
    let mut earlier = Vec::new();
    if let Some(list) = item.get("earlier").and_then(Value::as_array) {
        for entry in list {
            if let (Some(a), Some(n)) = (text(entry, "agentId"), text(entry, "acpSessionId"))
                && !n.is_empty()
            {
                earlier.push((a, n));
            }
        }
    }
    let import_source = item.get("importInfo").and_then(|info| {
        if info.get("forked").and_then(Value::as_bool) == Some(true) {
            return None;
        }
        let harness = text(info, "sourceHarness")?;
        let sid = text(info, "sourceSessionId").filter(|s| !s.is_empty())?;
        Some((harness, sid))
    });
    let pull_requests = item
        .get("pullRequests")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    let worktree_obj = item.get("worktree");
    let worktree_path = worktree_obj
        .and_then(|w| text(w, "cwd").or_else(|| text(w, "path")))
        .filter(|s| !s.is_empty());
    let external_worktree = item.get("externalWorktree").and_then(Value::as_bool).unwrap_or(false)
        || worktree_obj
            .and_then(|w| w.get("externalWorktree"))
            .and_then(Value::as_bool)
            .unwrap_or(false);

    Some(Session {
        id,
        agent_id,
        acp_session_id,
        project_path,
        scratch: item.get("scratch").and_then(Value::as_bool).unwrap_or(false),
        title,
        custom_title,
        created_at: i64_field(item, "createdAt").unwrap_or(0),
        updated_at: i64_field(item, "updatedAt").unwrap_or(0),
        archived_at: i64_field(item, "archivedAt"),
        pinned_at: i64_field(item, "pinnedAt"),
        parent_id: text(item, "parentId").filter(|s| !s.is_empty()),
        origin: text(item, "origin").unwrap_or_else(|| "user".to_owned()),
        model: text(item, "model").filter(|s| !s.is_empty()),
        branch: text(item, "branch").filter(|s| !s.is_empty()),
        worktree_path,
        external_worktree,
        config_dir: text(item, "configDir").filter(|s| !s.trim().is_empty()),
        pull_requests,
        earlier,
        import_source,
    })
}

/// 解析 `usage` 表中的一行 `source = 'kettu'` 记录：
/// - `ob:<kettuSessionId>:<turnEntryId>:<model>`
/// - `ob:kettu:task-<uuid>:<model>`
/// - `ob-sub:<agentId>:<childAcpSessionId>:<stepIndex>`
fn parse_usage_row(key: &str, agent_id: &str, session_id: Option<&str>) -> Option<RecordedNative> {
    if let Some(rest) = key.strip_prefix("ob-sub:") {
        // ob-sub:<agentId>:<childAcpSessionId>:<stepIndex>
        let mut parts = rest.splitn(3, ':');
        let key_agent = parts.next().unwrap_or("");
        let key_child = parts.next().unwrap_or("");
        let native_id = session_id
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(key_child)
            .to_owned();
        if native_id.is_empty() {
            return None;
        }
        let resolved_agent = if agent_id.is_empty() { key_agent } else { agent_id };
        return Some(RecordedNative {
            owner_key: format!("kettu-sub:{native_id}"),
            kettu_session_id: None,
            is_subagent_row: true,
            agent_id: resolved_agent.to_owned(),
            native_id,
        });
    }

    let native_id = session_id.map(str::trim).filter(|s| !s.is_empty())?.to_owned();
    if let Some(rest) = key.strip_prefix("ob:kettu:") {
        let task_id = rest.split(':').next().unwrap_or("task");
        return Some(RecordedNative {
            owner_key: format!("kettu-task:{task_id}"),
            kettu_session_id: None,
            is_subagent_row: false,
            agent_id: agent_id.to_owned(),
            native_id,
        });
    }
    if let Some(rest) = key.strip_prefix("ob:") {
        let kettu_sid = rest.split(':').next().unwrap_or("").trim();
        if !kettu_sid.is_empty() {
            return Some(RecordedNative {
                owner_key: format!("kettu:{kettu_sid}"),
                kettu_session_id: Some(kettu_sid.to_owned()),
                is_subagent_row: false,
                agent_id: agent_id.to_owned(),
                native_id,
            });
        }
    }
    Some(RecordedNative {
        owner_key: format!("kettu-raw:{native_id}"),
        kettu_session_id: None,
        is_subagent_row: false,
        agent_id: agent_id.to_owned(),
        native_id,
    })
}

fn collect_active_native_ids(value: &Value, out: &mut HashSet<String>) {
    match value {
        Value::Object(map) => {
            for (k, v) in map {
                if matches!(k.as_str(), "acpSessionId" | "nativeSessionId")
                    && let Some(id) = v.as_str().map(str::trim).filter(|s| !s.is_empty())
                {
                    out.insert(id.to_owned());
                } else {
                    collect_active_native_ids(v, out);
                }
            }
        }
        Value::Array(items) => {
            for item in items {
                collect_active_native_ids(item, out);
            }
        }
        _ => {}
    }
}
