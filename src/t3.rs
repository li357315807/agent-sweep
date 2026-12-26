//! 读取 T3 Code 自己的数据库（只读），找出已删除的会话以及它们在各智能体中的原生会话。

use std::path::Path;

use rusqlite::Connection;
use serde_json::Value;

use crate::scan;

/// T3 中的一个会话。
#[derive(Clone, Debug)]
pub struct Thread {
    pub id: String,
    pub project_id: Option<String>,
    pub title: Option<String>,
    pub deleted: bool,
    /// 父会话和根会话（子会话、分叉出的会话才有）。
    pub parent: Option<String>,
    pub root: Option<String>,
    #[allow(dead_code)]
    pub provider_instance_id: Option<String>,
    pub model: Option<String>,
    pub branch: Option<String>,
    pub worktree_path: Option<String>,
    pub created_at: Option<String>,
    pub updated_at: Option<String>,
    pub archived_at: Option<String>,
    pub pinned_at: Option<String>,
    pub active_provider_thread_id: Option<String>,
    pub pull_requests: Vec<String>,
}

/// 某个 T3 会话在某个智能体中的原生会话。
#[derive(Clone, Debug)]
pub struct Native {
    pub provider_thread_id: String,
    pub thread: String,
    /// 智能体的驱动名，例如 `claudeAgent`、`codex`、`pi`、`antigravity`、`opencode`。
    pub driver: String,
    pub provider_instance_id: Option<String>,
    pub native_id: String,
    pub status: String,
}

/// T3 中的一个项目。
#[derive(Clone, Debug)]
pub struct Project {
    pub id: String,
    pub title: String,
    pub has_custom_title: bool,
    pub workspace_root: String,
    #[allow(dead_code)]
    pub created_at: String,
    #[allow(dead_code)]
    pub updated_at: String,
    #[allow(dead_code)]
    pub pinned_at: Option<String>,
    #[allow(dead_code)]
    pub archived_at: Option<String>,
}

#[derive(Clone, Debug, Default)]
pub struct T3 {
    pub projects: Vec<Project>,
    pub threads: Vec<Thread>,
    pub natives: Vec<Native>,
}

fn text(value: &Value, key: &str) -> Option<String> {
    value.get(key).and_then(Value::as_str).map(str::to_owned)
}

fn collect_pr_urls(value: &Value) -> Vec<String> {
    let mut urls = Vec::new();
    let mut push_url = |pr: &Value| {
        if let Some(url) = pr.get("url").and_then(Value::as_str).filter(|u| !u.is_empty())
            && !urls.iter().any(|existing| existing == url)
        {
            urls.push(url.to_owned());
        }
    };
    if let Some(list) = value.get("pullRequests").and_then(Value::as_array) {
        for pr in list {
            push_url(pr);
        }
    }
    if let Some(pr) = value.get("linkedPullRequest") {
        push_url(pr);
    }
    if let Some(pr) = value.get("branchPullRequest") {
        push_url(pr);
    }
    urls
}

/// 只读方式打开 T3 的数据库。
pub fn open(db: &Path) -> Result<Connection, String> {
    if !db.is_file() {
        return Err(format!("找不到 T3 数据库：{}", db.display()));
    }
    scan::open_readable(db).map_err(|e| format!("无法打开 T3 数据库 {}：{e}", db.display()))
}

/// 读取全部会话、原生会话与项目（如存在项目表）。T3 的数据库不会被改动。
pub fn load(db: &Path) -> Result<T3, String> {
    let con = open(db)?;
    let mut t3 = T3::default();
    let tables = scan::table_names(&con).unwrap_or_default();

    if tables.iter().any(|t| t == "projection_projects") {
        let cols = scan::column_names(&con, "projection_projects").unwrap_or_default();
        let has_col = |name: &str| cols.iter().any(|c| c == name);
        if has_col("project_id") && has_col("title") && has_col("workspace_root") {
            let custom_expr = if has_col("has_custom_title") { "coalesce(has_custom_title, 0)" } else { "0" };
            let created_expr = if has_col("created_at") { "coalesce(created_at, '')" } else { "''" };
            let updated_expr = if has_col("updated_at") { "coalesce(updated_at, '')" } else { "''" };
            let pinned_expr = if has_col("pinned_at") { "pinned_at" } else { "null" };
            let archived_expr = if has_col("archived_at") { "archived_at" } else { "null" };
            let where_sql = if has_col("deleted_at") { "where deleted_at is null" } else { "" };
            let sql = format!(
                "select project_id, title, {custom_expr}, workspace_root, {created_expr}, {updated_expr}, {pinned_expr}, {archived_expr} \
                 from projection_projects {where_sql}"
            );
            if let Ok(mut stmt) = con.prepare(&sql)
                && let Ok(rows) = stmt.query_map([], |row| {
                    let custom: i64 = row.get(2).unwrap_or(0);
                    Ok(Project {
                        id: row.get(0)?,
                        title: row.get(1)?,
                        has_custom_title: custom != 0,
                        workspace_root: row.get(3)?,
                        created_at: row.get(4)?,
                        updated_at: row.get(5)?,
                        pinned_at: row.get(6).ok().flatten(),
                        archived_at: row.get(7).ok().flatten(),
                    })
                })
            {
                t3.projects.extend(rows.flatten());
            }
        }
    }

    let thread_cols = scan::column_names(&con, "orchestration_v2_projection_threads").unwrap_or_default();
    let has_project_col = thread_cols.iter().any(|c| c == "project_id");
    let has_archived_col = thread_cols.iter().any(|c| c == "archived_at");
    let has_active_pt_col = thread_cols.iter().any(|c| c == "active_provider_thread_id");
    let project_expr = if has_project_col { "project_id" } else { "null" };
    let archived_expr = if has_archived_col { "archived_at" } else { "null" };
    let active_pt_expr = if has_active_pt_col { "active_provider_thread_id" } else { "null" };
    let thread_sql = format!(
        "select thread_id, deleted_at is not null, payload_json, {project_expr}, {archived_expr}, {active_pt_expr} \
         from orchestration_v2_projection_threads"
    );
    let mut query = con
        .prepare(&thread_sql)
        .map_err(|e| format!("读取 T3 会话失败：{e}"))?;
    let mut rows = query.query([]).map_err(|e| e.to_string())?;
    while let Some(row) = rows.next().map_err(|e| e.to_string())? {
        let id: String = row.get(0).map_err(|e| e.to_string())?;
        let deleted: bool = row.get(1).map_err(|e| e.to_string())?;
        let payload: String = row.get(2).map_err(|e| e.to_string())?;
        let col_project: Option<String> = row.get(3).ok().flatten();
        let col_archived: Option<String> = row.get(4).ok().flatten();
        let col_active_pt: Option<String> = row.get(5).ok().flatten();
        let value: Value = serde_json::from_str(&payload).map_err(|e| format!("会话 {id} 的数据无法解析：{e}"))?;
        let model = value
            .get("modelSelection")
            .and_then(|m| text(m, "model"))
            .or_else(|| text(&value, "model"));
        let provider_instance_id = text(&value, "providerInstanceId")
            .or_else(|| value.get("modelSelection").and_then(|m| text(m, "instanceId")));
        t3.threads.push(Thread {
            id,
            project_id: col_project.or_else(|| text(&value, "projectId")),
            title: text(&value, "title").filter(|title| !title.trim().is_empty()),
            deleted,
            parent: value.get("lineage").and_then(|l| text(l, "parentThreadId")),
            root: value.get("lineage").and_then(|l| text(l, "rootThreadId")),
            provider_instance_id,
            model,
            branch: text(&value, "branch"),
            worktree_path: text(&value, "worktreePath"),
            created_at: text(&value, "createdAt"),
            updated_at: text(&value, "updatedAt"),
            archived_at: col_archived.or_else(|| text(&value, "archivedAt")),
            pinned_at: text(&value, "pinnedAt"),
            active_provider_thread_id: col_active_pt.or_else(|| text(&value, "activeProviderThreadId")),
            pull_requests: collect_pr_urls(&value),
        });
    }

    let pt_cols = scan::column_names(&con, "orchestration_v2_projection_provider_threads").unwrap_or_default();
    let pt_id_expr = if pt_cols.iter().any(|c| c == "provider_thread_id") {
        "coalesce(provider_thread_id, '')"
    } else {
        "''"
    };
    let pt_inst_expr = if pt_cols.iter().any(|c| c == "provider_instance_id") {
        "provider_instance_id"
    } else {
        "null"
    };
    let pt_sql = format!(
        "select thread_id, provider, driver, status, payload_json, {pt_id_expr}, {pt_inst_expr} \
         from orchestration_v2_projection_provider_threads"
    );
    let mut query = con
        .prepare(&pt_sql)
        .map_err(|e| format!("读取 T3 原生会话失败：{e}"))?;
    let mut rows = query.query([]).map_err(|e| e.to_string())?;
    while let Some(row) = rows.next().map_err(|e| e.to_string())? {
        let thread: Option<String> = row.get(0).ok().flatten();
        let Some(thread) = thread.filter(|t| !t.is_empty()) else {
            continue;
        };
        let provider: String = row.get(1).map_err(|e| e.to_string())?;
        let driver: Option<String> = row.get(2).map_err(|e| e.to_string())?;
        let status: String = row.get(3).map_err(|e| e.to_string())?;
        let payload: String = row.get(4).map_err(|e| e.to_string())?;
        let provider_thread_id: String = row.get(5).unwrap_or_default();
        let col_instance: Option<String> = row.get(6).ok().flatten();
        let value: Value = serde_json::from_str(&payload).map_err(|e| e.to_string())?;
        let native_id = value.get("nativeThreadRef").and_then(|n| text(n, "nativeId")).unwrap_or_default();
        let resolved_driver = driver
            .or_else(|| text(&value, "driver"))
            .or_else(|| value.get("nativeThreadRef").and_then(|n| text(n, "driver")))
            .unwrap_or(provider);
        let provider_instance_id = col_instance.or_else(|| text(&value, "providerInstanceId"));
        if !native_id.is_empty() {
            t3.natives.push(Native {
                provider_thread_id: if provider_thread_id.is_empty() {
                    text(&value, "id").unwrap_or_default()
                } else {
                    provider_thread_id
                },
                thread,
                driver: resolved_driver,
                provider_instance_id,
                native_id,
                status,
            });
        }
    }
    Ok(t3)
}
