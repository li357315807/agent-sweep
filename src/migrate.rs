//! T3 Code 与 Kettu 之间的跨工作台离线会话迁移、增量同步、自动快照备份与一键回滚。
//!
//! 设计约束：
//! 1. 写入目标工作台前，必须检测目标工作台未在运行（锁文件 / 活跃本地桥接端口 / 数据库写锁）；若在运行则拒绝离线改写。
//! 2. 任何写入前均自动创建带时间戳的快照清单（记录修改前的原始文件及新创建的文件），支持一键原子回滚。
//! 3. `T3 Code -> Kettu` 自动处理 Pi 路径 -> UUID 转换，并将 T3 托管的 Antigravity 会话库、摘要行与 brain 工件无损合并到 `~/.gemini`。
//! 4. `Kettu -> T3 Code` 自动遵循 T3 V2 `import:<instanceId>:<sessionId>` 契约、事件溯源与动态列适配，支持增量更新。

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use chrono::{DateTime, TimeZone, Utc};
use rusqlite::{Connection, OpenFlags};
use serde_json::{Map, Value, json};

use crate::scan::{self, Agent, PiIndex, Roots, Workbench};
use crate::{kettu, t3};

/// 迁移与同步方向。
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum Direction {
    #[default]
    T3ToKettu,
    KettuToT3,
}

impl Direction {
    pub fn label(self) -> &'static str {
        match self {
            Direction::T3ToKettu => "T3 Code → Kettu",
            Direction::KettuToT3 => "Kettu → T3 Code",
        }
    }

    pub fn source(self) -> Workbench {
        match self {
            Direction::T3ToKettu => Workbench::T3,
            Direction::KettuToT3 => Workbench::Kettu,
        }
    }

    pub fn target(self) -> Workbench {
        match self {
            Direction::T3ToKettu => Workbench::Kettu,
            Direction::KettuToT3 => Workbench::T3,
        }
    }
}

/// 单条会话在目标工作台中的状态。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum MigrateStatus {
    /// 目标工作台尚未导入该会话，将新增桥接记录。
    New,
    /// 目标工作台已有该会话，但源端有更新的标题、时间、归档/置顶状态或待合并工件，可增量同步。
    SyncUpdate,
    /// 目标工作台已有该会话且状态一致，默认无需重复写入。
    UpToDate,
}

impl MigrateStatus {
    pub fn label(self) -> &'static str {
        match self {
            MigrateStatus::New => "待迁移",
            MigrateStatus::SyncUpdate => "待同步",
            MigrateStatus::UpToDate => "已同步",
        }
    }
}

/// 一条可迁移或可增量同步的会话候选。
#[derive(Clone, Debug)]
pub struct Candidate {
    /// 界面勾选与命令行定位用的稳定键。
    pub key: String,
    pub direction: Direction,
    pub agent: Agent,
    /// 源工作台中的会话 ID。
    pub source_id: String,
    /// 源工作台记录的原生会话 ID。
    #[allow(dead_code)]
    pub source_native_id: String,
    /// 转换后写入目标工作台的原生会话 ID（例如 Pi 在 Kettu 为 UUID，在 T3 为 `.jsonl` 路径）。
    pub target_native_id: String,
    /// Pi 在 T3 `import:<instance>:<sessionId>` 中使用的会话 UUID。
    pub pi_uuid: Option<String>,
    pub title: String,
    #[allow(dead_code)]
    pub has_custom_title: bool,
    pub project_path: String,
    pub project_title: String,
    pub project_custom_title: bool,
    pub worktree_path: Option<String>,
    pub branch: Option<String>,
    pub model: Option<String>,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
    pub archived_at_ms: Option<i64>,
    pub pinned_at_ms: Option<i64>,
    pub pull_requests: Vec<String>,
    /// 是否需要将源端 Antigravity 数据合并至目标端可见的 Antigravity 目录。
    pub needs_antigravity_merge: bool,
    pub antigravity_src_base: Option<PathBuf>,
    pub antigravity_dst_base: Option<PathBuf>,
    /// 目标 T3 的 `providerInstanceId`（仅 `KettuToT3` 使用）。
    pub target_t3_instance_id: Option<String>,
    pub status: MigrateStatus,
    pub target_existing_id: Option<String>,
    pub note: Option<String>,
}

/// 一次迁移预览扫描的结果。
#[derive(Clone, Debug, Default)]
pub struct MigratePlan {
    #[allow(dead_code)]
    pub direction: Direction,
    pub candidates: Vec<Candidate>,
    pub target_running: Option<String>,
    pub notes: Vec<String>,
}

impl MigratePlan {
    #[allow(dead_code)]
    pub fn actionable_count(&self) -> usize {
        self.candidates
            .iter()
            .filter(|c| c.status != MigrateStatus::UpToDate)
            .count()
    }
}

/// 一次迁移/同步执行的结果。
#[derive(Clone, Debug, Default)]
pub struct MigrateOutcome {
    pub migrated: usize,
    pub synced: usize,
    pub antigravity_merged: usize,
    pub backup_id: Option<String>,
    pub backup_path: Option<PathBuf>,
    pub notes: Vec<String>,
}

/// 一份历史快照备份的元数据（用于在设置页展示与一键恢复）。
#[allow(dead_code)] // 快照回滚界面入口待接入。
#[derive(Clone, Debug)]
pub struct BackupEntry {
    pub id: String,
    pub created_at: String,
    pub direction: String,
    pub target: String,
    pub sessions_count: usize,
    pub files_count: usize,
    pub dir: PathBuf,
}

#[derive(Clone, Debug)]
struct BackupFileRecord {
    original: PathBuf,
    saved_rel: String,
    existed: bool,
}

struct BackupTracker {
    dir: PathBuf,
    seen: HashSet<PathBuf>,
    records: Vec<BackupFileRecord>,
}

impl BackupTracker {
    fn new(backup_root: &Path, id: &str) -> Result<BackupTracker, String> {
        let dir = backup_root.join(id);
        let files_dir = dir.join("files");
        fs::create_dir_all(&files_dir)
            .map_err(|e| format!("无法创建备份目录 {}：{e}", files_dir.display()))?;
        Ok(BackupTracker {
            dir,
            seen: HashSet::new(),
            records: Vec::new(),
        })
    }

    /// 在修改或创建目标文件前登记备份（SQLite 主库会自动连带登记 `-wal` 与 `-shm`）。
    fn track(&mut self, path: &Path) -> Result<(), String> {
        let mut targets = vec![path.to_path_buf()];
        let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("");
        if matches!(ext, "sqlite" | "db") {
            let base = path.to_string_lossy();
            targets.push(PathBuf::from(format!("{base}-wal")));
            targets.push(PathBuf::from(format!("{base}-shm")));
        }
        for target in targets {
            if !self.seen.insert(target.clone()) {
                continue;
            }
            let idx = self.records.len();
            let name = target
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| "file".to_owned());
            let saved_rel = format!("files/{idx}_{name}");
            let existed = target.is_file();
            if existed {
                let dst = self.dir.join(&saved_rel);
                fs::copy(&target, &dst)
                    .map_err(|e| format!("备份文件 {} 失败：{e}", target.display()))?;
            }
            self.records.push(BackupFileRecord {
                original: target,
                saved_rel,
                existed,
            });
        }
        Ok(())
    }

    fn finalize(
        &self,
        id: &str,
        direction: Direction,
        sessions_count: usize,
    ) -> Result<PathBuf, String> {
        let files_json: Vec<Value> = self
            .records
            .iter()
            .map(|r| {
                json!({
                    "original": r.original.to_string_lossy(),
                    "saved": r.saved_rel,
                    "existed": r.existed,
                })
            })
            .collect();
        let manifest = json!({
            "version": 1,
            "id": id,
            "created_at": chrono::Local::now().format("%Y-%m-%d %H:%M:%S").to_string(),
            "direction": direction.label(),
            "target": direction.target().name(),
            "sessions_count": sessions_count,
            "files": files_json,
        });
        let text = serde_json::to_string_pretty(&manifest).map_err(|e| e.to_string())?;
        write_atomic(&self.dir.join("manifest.json"), text.as_bytes())?;
        Ok(self.dir.clone())
    }
}

fn write_atomic(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let parent = path.parent().ok_or_else(|| format!("无效文件路径：{}", path.display()))?;
    fs::create_dir_all(parent).map_err(|e| format!("无法创建目录 {}：{e}", parent.display()))?;
    let mut tmp = tempfile::NamedTempFile::new_in(parent)
        .map_err(|e| format!("无法创建临时文件（{}）：{e}", parent.display()))?;
    tmp.write_all(bytes).map_err(|e| format!("写入文件失败：{e}"))?;
    tmp.as_file().sync_all().map_err(|e| format!("同步文件到磁盘失败：{e}"))?;
    tmp.persist(path)
        .map_err(|e| format!("替换目标文件 {} 失败：{e}", path.display()))?;
    Ok(())
}

fn now_epoch_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn parse_iso_to_ms(iso: &str) -> Option<i64> {
    DateTime::parse_from_rfc3339(iso)
        .ok()
        .map(|dt| dt.timestamp_millis())
}

fn ms_to_iso(ms: i64) -> String {
    let clamped = if ms <= 0 { now_epoch_ms() } else { ms };
    Utc.timestamp_millis_opt(clamped)
        .single()
        .unwrap_or_else(Utc::now)
        .to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

/// 生成标准 UUID v4 字符串（用于新项目或新 Kettu 会话 ID）。
fn make_uuid_v4(seed_hint: u64) -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0x9e37_79b9_7f4a_7c15);
    let mut s0 = nanos ^ seed_hint.wrapping_mul(0xbf58_476d_1ce4_e5b9) ^ 0x94d0_49bb_1331_11eb;
    let mut next_u64 = || -> u64 {
        s0 = s0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = s0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    };
    let a = next_u64();
    let b = next_u64();
    let mut bytes = [0u8; 16];
    bytes[..8].copy_from_slice(&a.to_le_bytes());
    bytes[8..].copy_from_slice(&b.to_le_bytes());
    // RFC 4122 version 4 & variant 1
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        bytes[0], bytes[1], bytes[2], bytes[3],
        bytes[4], bytes[5],
        bytes[6], bytes[7],
        bytes[8], bytes[9],
        bytes[10], bytes[11], bytes[12], bytes[13], bytes[14], bytes[15]
    )
}

fn percent_encode_component(input: &str) -> String {
    // 严格对应 JavaScript `encodeURIComponent`：保留 A-Z a-z 0-9 - _ . ! ~ * ' ( )
    let mut out = String::with_capacity(input.len() + 16);
    for b in input.bytes() {
        match b {
            b'A'..=b'Z'
            | b'a'..=b'z'
            | b'0'..=b'9'
            | b'-'
            | b'_'
            | b'.'
            | b'!'
            | b'~'
            | b'*'
            | b'\''
            | b'('
            | b')' => out.push(b as char),
            _ => {
                const HEX: &[u8; 16] = b"0123456789ABCDEF";
                out.push('%');
                out.push(HEX[(b >> 4) as usize] as char);
                out.push(HEX[(b & 0x0f) as usize] as char);
            }
        }
    }
    out
}

fn derive_t3_provider_thread_id(driver: &str, instance_id: &str, native_id: &str) -> String {
    format!(
        "provider-thread:provider:{}:provider-instance:{}:native-thread:{}",
        percent_encode_component(driver),
        percent_encode_component(instance_id),
        percent_encode_component(native_id),
    )
}

fn default_t3_model_for(agent: Agent) -> &'static str {
    match agent {
        Agent::Codex => "gpt-6.3-astra",
        Agent::Claude => "claude-opus-5-6",
        Agent::Pi => "default",
        Agent::OpenCode => "openai/gpt-5",
        Agent::Antigravity => "antigravity-default",
    }
}

fn normalize_workspace_key(path: &str) -> String {
    let trimmed = path.trim().trim_end_matches(['/', '\\']);
    if cfg!(windows) {
        trimmed.replace('/', "\\").to_ascii_lowercase()
    } else {
        trimmed.to_owned()
    }
}

fn folder_basename(path: &str) -> String {
    Path::new(path)
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| path.to_owned())
}

// ---------- 运行态进程 / 锁文件安全守卫 ----------

fn is_file_exclusively_locked(path: &Path) -> bool {
    if !path.exists() {
        return false;
    }
    // Windows 下 Electron 单实例锁持有 `lockfile` 时，读写方式打开会返回共享冲突（os error 32）。
    match OpenOptions::new().read(true).write(true).open(path) {
        Ok(_) => false,
        Err(e) => e.raw_os_error() == Some(32) || e.kind() == std::io::ErrorKind::PermissionDenied,
    }
}

fn is_sqlite_write_locked(db_path: &Path) -> bool {
    if !db_path.is_file() {
        return false;
    }
    let Ok(con) = Connection::open_with_flags(db_path, OpenFlags::SQLITE_OPEN_READ_WRITE) else {
        return false;
    };
    let _ = con.busy_timeout(Duration::from_millis(0));
    if con.execute_batch("BEGIN IMMEDIATE;").is_err() {
        return true;
    }
    let _ = con.execute_batch("ROLLBACK;");
    false
}

fn parse_port_in_text(text: &str) -> Option<u16> {
    for token in text.split(|c: char| !c.is_ascii_digit()) {
        if (4..=5).contains(&token.len())
            && let Ok(port) = token.parse::<u16>()
            && port >= 1024
        {
            return Some(port);
        }
    }
    None
}

/// 检测目标工作台是否正在运行；若正在运行则返回友好说明文字。
pub fn detect_target_running(roots: &Roots, target: Workbench) -> Option<String> {
    match target {
        Workbench::Kettu => {
            let dir = &roots.kettu_dir;
            if dir.join("running.lock").exists() {
                return Some(format!("检测到 Kettu 运行锁（{}），请先退出 Kettu 再执行写入。", dir.join("running.lock").display()));
            }
            if is_file_exclusively_locked(&dir.join("lockfile")) {
                return Some("检测到 Kettu 桌面端正在运行（lockfile 被占用），请先关闭 Kettu 再执行迁移或恢复。".to_owned());
            }
            if dir.join("SingletonLock").exists() || dir.join("control.sock").exists() {
                return Some("检测到 Kettu 实例锁或 Daemon 套接字仍处于活跃状态，请先停止 Kettu。".to_owned());
            }
            let bridge = dir.join("mcp-bridge.txt");
            if bridge.is_file()
                && let Ok(text) = fs::read_to_string(&bridge)
                && let Some(port) = parse_port_in_text(&text)
            {
                let addr = SocketAddr::from(([127, 0, 0, 1], port));
                if TcpStream::connect_timeout(&addr, Duration::from_millis(120)).is_ok() {
                    return Some(format!("检测到 Kettu 本地桥接端口（127.0.0.1:{port}）正在运行，请先退出 Kettu。"));
                }
            }
            if is_sqlite_write_locked(&dir.join("state").join("threads.db")) {
                return Some("检测到 Kettu 线程数据库（threads.db）正被写入占用，请先退出 Kettu。".to_owned());
            }
            None
        }
        Workbench::T3 => {
            let db = &roots.t3_db;
            if let Some(userdata) = db.parent() {
                if userdata.join("running.lock").exists() || userdata.join("server.lock").exists() {
                    return Some(format!("检测到 T3 Code 运行锁（{}），请先退出 T3 Code 再执行写入。", userdata.display()));
                }
                if is_file_exclusively_locked(&userdata.join("lockfile")) {
                    return Some("检测到 T3 Code 正在运行（lockfile 被占用），请先关闭 T3 Code 再执行迁移或恢复。".to_owned());
                }
            }
            if is_sqlite_write_locked(db) {
                return Some("检测到 T3 Code 数据库（statev2.sqlite）正被占用，请先退出 T3 Code。".to_owned());
            }
            None
        }
    }
}

// ---------- 备份列表与一键回滚 ----------

#[allow(dead_code)]
pub fn list_backups(backup_root: &Path) -> Vec<BackupEntry> {
    let mut out = Vec::new();
    for dir in scan::entries(backup_root) {
        if !dir.is_dir() {
            continue;
        }
        let manifest_path = dir.join("manifest.json");
        let Ok(raw) = fs::read_to_string(&manifest_path) else {
            continue;
        };
        let Ok(val) = serde_json::from_str::<Value>(&raw) else {
            continue;
        };
        let Some(id) = val.get("id").and_then(Value::as_str).map(str::to_owned) else {
            continue;
        };
        let created_at = val
            .get("created_at")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let direction = val
            .get("direction")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let target = val
            .get("target")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let sessions_count = val
            .get("sessions_count")
            .and_then(Value::as_u64)
            .unwrap_or(0) as usize;
        let files_count = val
            .get("files")
            .and_then(Value::as_array)
            .map(Vec::len)
            .unwrap_or(0);
        out.push(BackupEntry {
            id,
            created_at,
            direction,
            target,
            sessions_count,
            files_count,
            dir,
        });
    }
    // 最新的快照排在前面。
    out.sort_by(|a, b| b.id.cmp(&a.id));
    out
}

/// 将指定快照原子恢复到备份前的状态（包括删除迁移时新创建的文件）。
#[allow(dead_code)]
pub fn restore_backup(roots: &Roots, backup_id: &str) -> Result<usize, String> {
    let dir = roots.backup_dir.join(backup_id);
    let manifest_path = dir.join("manifest.json");
    let raw = fs::read_to_string(&manifest_path)
        .map_err(|e| format!("找不到备份清单 {}：{e}", manifest_path.display()))?;
    let val: Value = serde_json::from_str(&raw)
        .map_err(|e| format!("备份清单损坏（{}）：{e}", manifest_path.display()))?;
    let target_name = val.get("target").and_then(Value::as_str).unwrap_or("");
    let target_wb = if target_name == Workbench::T3.name() {
        Some(Workbench::T3)
    } else if target_name == Workbench::Kettu.name() {
        Some(Workbench::Kettu)
    } else {
        None
    };
    if let Some(wb) = target_wb
        && let Some(reason) = detect_target_running(roots, wb)
    {
        return Err(reason);
    }

    let files = val
        .get("files")
        .and_then(Value::as_array)
        .ok_or("备份清单缺少 files 字段")?;
    let mut restored = 0usize;
    for entry in files {
        let Some(orig_str) = entry.get("original").and_then(Value::as_str) else {
            continue;
        };
        let orig = PathBuf::from(orig_str);
        let existed = entry.get("existed").and_then(Value::as_bool).unwrap_or(false);
        if existed {
            let Some(saved_rel) = entry.get("saved").and_then(Value::as_str) else {
                continue;
            };
            let saved_path = dir.join(saved_rel);
            let bytes = fs::read(&saved_path)
                .map_err(|e| format!("读取备份文件 {} 失败：{e}", saved_path.display()))?;
            write_atomic(&orig, &bytes)?;
            restored += 1;
        } else if orig.is_file() {
            fs::remove_file(&orig)
                .map_err(|e| format!("回滚移除新增文件 {} 失败：{e}", orig.display()))?;
            restored += 1;
        }
    }
    Ok(restored)
}

// ---------- Antigravity 跨目录无损合并 ----------

fn find_antigravity_conv_base(bases: &[PathBuf], conv_id: &str) -> Option<PathBuf> {
    bases
        .iter()
        .find(|base| base.join("conversations").join(format!("{conv_id}.db")).is_file())
        .cloned()
}

fn copy_dir_tracked(src: &Path, dst: &Path, tracker: &mut BackupTracker) -> Result<(), String> {
    if !src.is_dir() {
        return Ok(());
    }
    fs::create_dir_all(dst).map_err(|e| format!("无法创建目录 {}：{e}", dst.display()))?;
    for entry in scan::entries(src) {
        let name = match entry.file_name() {
            Some(n) => n,
            None => continue,
        };
        let target = dst.join(name);
        if entry.is_dir() {
            copy_dir_tracked(&entry, &target, tracker)?;
        } else if entry.is_file() && !target.exists() {
            tracker.track(&target)?;
            let bytes = fs::read(&entry).map_err(|e| e.to_string())?;
            write_atomic(&target, &bytes)?;
        }
    }
    Ok(())
}

/// 将 `src_base` 中的某个 Antigravity 会话（及其子智能体会话）无损合并到 `dst_base`。
fn merge_antigravity_session(
    src_base: &Path,
    dst_base: &Path,
    root_conv_id: &str,
    tracker: &mut BackupTracker,
) -> Result<bool, String> {
    // 收集主会话以及它在 src_base 中的全部子智能体会话 ID。
    let mut conv_ids = vec![root_conv_id.to_owned()];
    let src_sum_db = src_base.join("conversation_summaries.db");
    if src_sum_db.is_file()
        && let Ok(con) = scan::open_readable(&src_sum_db)
        && let Ok(mut stmt) = con.prepare(
            "select conversation_id, parent_conversation_id from conversation_summaries where parent_conversation_id != ''",
        )
        && let Ok(rows) = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
    {
        let mut children: HashMap<String, Vec<String>> = HashMap::new();
        for (c, p) in rows.flatten() {
            children.entry(p).or_default().push(c);
        }
        let mut idx = 0;
        while idx < conv_ids.len() {
            let current = conv_ids[idx].clone();
            idx += 1;
            for child in children.get(&current).into_iter().flatten() {
                if !conv_ids.contains(child) {
                    conv_ids.push(child.clone());
                }
            }
        }
    }

    let mut changed = false;
    fs::create_dir_all(dst_base.join("conversations"))
        .map_err(|e| format!("无法创建目录 {}：{e}", dst_base.display()))?;

    for id in &conv_ids {
        let src_conv = src_base.join("conversations").join(format!("{id}.db"));
        let dst_conv = dst_base.join("conversations").join(format!("{id}.db"));
        if src_conv.is_file() {
            let src_len = fs::metadata(&src_conv).map(|m| m.len()).unwrap_or(0);
            let dst_len = fs::metadata(&dst_conv).map(|m| m.len()).unwrap_or(0);
            if !dst_conv.is_file() || src_len > dst_len {
                tracker.track(&dst_conv)?;
                let bytes = fs::read(&src_conv)
                    .map_err(|e| format!("读取 {} 失败：{e}", src_conv.display()))?;
                write_atomic(&dst_conv, &bytes)?;
                changed = true;
            }
        }

        let src_ann = src_base.join("annotations").join(format!("{id}.pbtxt"));
        let dst_ann = dst_base.join("annotations").join(format!("{id}.pbtxt"));
        if src_ann.is_file() && !dst_ann.is_file() {
            tracker.track(&dst_ann)?;
            let bytes = fs::read(&src_ann).map_err(|e| e.to_string())?;
            write_atomic(&dst_ann, &bytes)?;
            changed = true;
        }

        let src_brain = src_base.join("brain").join(id);
        let dst_brain = dst_base.join("brain").join(id);
        if src_brain.is_dir() {
            copy_dir_tracked(&src_brain, &dst_brain, tracker)?;
        }
    }

    // 合并 conversation_summaries.db 中的摘要行。
    if src_sum_db.is_file() {
        let dst_sum_db = dst_base.join("conversation_summaries.db");
        if let Ok(src_con) = scan::open_readable(&src_sum_db) {
            let create_sql: Option<String> = src_con
                .query_row(
                    "select sql from sqlite_master where type='table' and name='conversation_summaries'",
                    [],
                    |r| r.get(0),
                )
                .ok();
            if let Some(create_sql) = create_sql {
                tracker.track(&dst_sum_db)?;
                let dst_con = Connection::open(&dst_sum_db)
                    .map_err(|e| format!("打开 {} 失败：{e}", dst_sum_db.display()))?;
                let dst_tables = scan::table_names(&dst_con).unwrap_or_default();
                if !dst_tables.iter().any(|t| t == "conversation_summaries") {
                    let _ = dst_con.execute_batch(&create_sql);
                }
                let src_cols = scan::column_names(&src_con, "conversation_summaries").unwrap_or_default();
                let dst_cols = scan::column_names(&dst_con, "conversation_summaries").unwrap_or_default();
                let shared_cols: Vec<String> = src_cols
                    .into_iter()
                    .filter(|c| dst_cols.contains(c))
                    .collect();
                if shared_cols.iter().any(|c| c == "conversation_id") && !shared_cols.is_empty() {
                    let cols_sql = shared_cols
                        .iter()
                        .map(|c| scan::quote_ident(c))
                        .collect::<Vec<_>>()
                        .join(", ");
                    let placeholders = vec!["?"; shared_cols.len()].join(", ");
                    let select_sql =
                        format!("select {cols_sql} from conversation_summaries where conversation_id = ?1");
                    let insert_sql = format!(
                        "insert or replace into conversation_summaries ({cols_sql}) values ({placeholders})"
                    );
                    for id in &conv_ids {
                        if let Ok(mut sel) = src_con.prepare(&select_sql)
                            && let Ok(mut rows) = sel.query([id])
                            && let Ok(Some(row)) = rows.next()
                        {
                            let mut vals: Vec<rusqlite::types::Value> =
                                Vec::with_capacity(shared_cols.len());
                            for idx in 0..shared_cols.len() {
                                if let Ok(v) = row.get::<_, rusqlite::types::Value>(idx) {
                                    vals.push(v);
                                }
                            }
                            if vals.len() == shared_cols.len() {
                                let _ = dst_con.execute(&insert_sql, rusqlite::params_from_iter(vals));
                                changed = true;
                            }
                        }
                    }
                }
            }
        }
    }

    Ok(changed)
}

// ---------- T3 实例发现与历史转录读取 ----------

/// 读取 T3 `settings.json` 或已有 `provider_threads`，确定各驱动默认使用的 `providerInstanceId`。
fn resolve_t3_provider_instances(roots: &Roots, t3_data: Option<&t3::T3>) -> HashMap<Agent, String> {
    let mut out = HashMap::new();
    for agent in Agent::ALL {
        out.insert(agent, agent.t3_driver().to_owned());
    }
    if let Some(userdata) = roots.t3_db.parent() {
        let settings_path = userdata.join("settings.json");
        if settings_path.is_file()
            && let Ok(raw) = fs::read_to_string(&settings_path)
            && let Ok(val) = serde_json::from_str::<Value>(&raw)
            && let Some(instances) = val.get("providerInstances").and_then(Value::as_object)
        {
            for (inst_id, cfg) in instances {
                let enabled = cfg.get("enabled").and_then(Value::as_bool).unwrap_or(true);
                if !enabled {
                    continue;
                }
                if let Some(driver) = cfg.get("driver").and_then(Value::as_str)
                    && let Some(agent) = Agent::from_t3_driver(driver)
                {
                    // 若存在已启用的实例（尤其是 Antigravity 的哈希实例 ID），优先采用。
                    if inst_id == driver || out.get(&agent).is_none_or(|cur| cur == driver) {
                        out.insert(agent, inst_id.clone());
                    }
                }
            }
        }
    }
    if let Some(t3) = t3_data {
        for native in &t3.natives {
            if let (Some(agent), Some(inst)) = (
                Agent::from_t3_driver(&native.driver),
                native.provider_instance_id.as_deref().filter(|s| !s.is_empty()),
            ) && out.get(&agent).is_none_or(|cur| cur == agent.t3_driver())
            {
                out.insert(agent, inst.to_owned());
            }
        }
    }
    out
}

#[derive(Clone, Debug)]
pub(crate) struct ChatTurn {
    pub role: &'static str, // "user" | "assistant"
    pub text: String,
    pub created_at_iso: String,
}

pub(crate) fn preview_turns(roots: &Roots, candidate: &Candidate) -> Result<Vec<ChatTurn>, String> {
    const LIMIT: usize = 20;
    let mut turns = match candidate.direction {
        Direction::KettuToT3 => extract_turns_for_t3(
            roots,
            &candidate.source_id,
            candidate.agent,
            &candidate.target_native_id,
            candidate.updated_at_ms,
        ),
        Direction::T3ToKettu => {
            let con = Connection::open_with_flags(&roots.t3_db, OpenFlags::SQLITE_OPEN_READ_ONLY)
                .map_err(|err| format!("无法读取 T3 Code 对话：{err}"))?;
            if !scan::table_names(&con).map_err(|err| err.to_string())?.iter()
                .any(|table| table == "orchestration_v2_projection_messages")
            {
                return Ok(Vec::new());
            }
            let mut stmt = con.prepare(
                "select role, payload_json, created_at from orchestration_v2_projection_messages
                 where thread_id = ?1 and role in ('user', 'assistant')
                 order by created_at desc, message_id desc",
            ).map_err(|err| err.to_string())?;
            let mut rows = stmt.query([&candidate.source_id]).map_err(|err| err.to_string())?;
            let mut turns = Vec::new();
            while turns.len() < LIMIT && let Some(row) = rows.next().map_err(|err| err.to_string())? {
                let payload: String = row.get(1).map_err(|err| err.to_string())?;
                let Ok(payload) = serde_json::from_str::<Value>(&payload) else { continue };
                let Some(text) = payload["text"].as_str().filter(|text| !text.trim().is_empty()) else {
                    continue;
                };
                let role: String = row.get(0).map_err(|err| err.to_string())?;
                turns.push(ChatTurn {
                    role: if role == "user" { "user" } else { "assistant" },
                    text: text.to_owned(),
                    created_at_iso: row.get(2).map_err(|err| err.to_string())?,
                });
            }
            turns.reverse();
            turns
        }
    };
    if turns.len() > LIMIT {
        turns.drain(..turns.len() - LIMIT);
    }
    for turn in &mut turns {
        if let Some((offset, _)) = turn.text.char_indices().nth(1600) {
            turn.text.truncate(offset);
            turn.text.push('…');
        }
    }
    Ok(turns)
}

/// 优先从 Kettu `threads.db` 读取对话历史，若尚未缓存则回退读取智能体本地原生转录（供迁移到 T3 时首屏即时展示）。
fn extract_turns_for_t3(
    roots: &Roots,
    kettu_session_id: &str,
    agent: Agent,
    native_id: &str,
    fallback_ms: i64,
) -> Vec<ChatTurn> {
    // 1. 尝试从 Kettu `state/threads.db` 的 `entries` 表提取。
    let threads_db = roots.kettu_dir.join("state").join("threads.db");
    if threads_db.is_file()
        && let Ok(con) = Connection::open_with_flags(&threads_db, OpenFlags::SQLITE_OPEN_READ_ONLY)
        && scan::table_names(&con).unwrap_or_default().iter().any(|t| t == "entries")
        && let Ok(mut stmt) =
            con.prepare("select entry_json from entries where session_id = ?1 order by pos asc")
        && let Ok(rows) = stmt.query_map([kettu_session_id], |r| r.get::<_, String>(0))
    {
        let mut turns = Vec::new();
        for raw in rows.flatten() {
            let Ok(v) = serde_json::from_str::<Value>(&raw) else { continue };
            let at_ms = v
                .get("at")
                .and_then(|a| a.as_i64().or_else(|| a.as_f64().map(|f| f as i64)))
                .unwrap_or(fallback_ms);
            match v.get("kind").and_then(Value::as_str) {
                Some("user") => {
                    let text = v
                        .get("content")
                        .and_then(Value::as_array)
                        .map(|parts| {
                            parts
                                .iter()
                                .filter_map(|p| p.get("text").and_then(Value::as_str))
                                .collect::<Vec<_>>()
                                .join("\n")
                        })
                        .unwrap_or_default();
                    if !text.trim().is_empty() {
                        turns.push(ChatTurn {
                            role: "user",
                            text,
                            created_at_iso: ms_to_iso(at_ms),
                        });
                    }
                }
                Some("agent") => {
                    let text = v
                        .get("markdown")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_owned();
                    if !text.trim().is_empty() {
                        turns.push(ChatTurn {
                            role: "assistant",
                            text,
                            created_at_iso: ms_to_iso(at_ms),
                        });
                    }
                }
                _ => {}
            }
        }
        if !turns.is_empty() {
            if turns.len() > 200 {
                let tail_start = turns.len() - 199;
                let mut trimmed = vec![turns[0].clone()];
                trimmed.extend_from_slice(&turns[tail_start..]);
                return trimmed;
            }
            return turns;
        }
    }

    // 2. 回退读取本地原生 JSONL（Claude / Pi）。
    match agent {
        Agent::Claude => {
            for proj in scan::entries(&roots.claude.join("projects")) {
                let file = proj.join(format!("{native_id}.jsonl"));
                if file.is_file() {
                    return read_jsonl_turns(&file, fallback_ms);
                }
            }
        }
        Agent::Pi => {
            let file = Path::new(native_id);
            if file.is_file() {
                return read_jsonl_turns(file, fallback_ms);
            }
        }
        _ => {}
    }
    Vec::new()
}

fn read_jsonl_turns(path: &Path, fallback_ms: i64) -> Vec<ChatTurn> {
    let Ok(file) = File::open(path) else {
        return Vec::new();
    };
    let mut turns = Vec::new();
    for line in BufReader::new(file).split(b'\n').take(1000) {
        let Ok(line) = line else { break };
        let Ok(v) = serde_json::from_slice::<Value>(&line) else { continue };
        let msg = if matches!(v.get("type").and_then(Value::as_str), Some("message" | "user" | "assistant")) {
            &v["message"]
        } else {
            continue;
        };
        let role = match msg.get("role").and_then(Value::as_str) {
            Some("user") => "user",
            Some("assistant") => "assistant",
            _ => continue,
        };
        let text = match &msg["content"] {
            Value::String(s) => s.clone(),
            Value::Array(arr) => arr
                .iter()
                .filter(|p| p.get("type").and_then(Value::as_str).unwrap_or("text") == "text")
                .filter_map(|p| p.get("text").and_then(Value::as_str))
                .collect::<Vec<_>>()
                .join("\n"),
            _ => String::new(),
        };
        if !text.trim().is_empty() {
            let iso = v
                .get("timestamp")
                .and_then(Value::as_str)
                .filter(|s| parse_iso_to_ms(s).is_some())
                .map(str::to_owned)
                .unwrap_or_else(|| ms_to_iso(fallback_ms));
            turns.push(ChatTurn {
                role,
                text,
                created_at_iso: iso,
            });
        }
    }
    if turns.len() > 200 {
        let tail_start = turns.len() - 199;
        let mut trimmed = vec![turns[0].clone()];
        trimmed.extend_from_slice(&turns[tail_start..]);
        return trimmed;
    }
    turns
}

// ---------- 迁移发现与预览 ----------

/// 扫描并生成指定方向下的可迁移与可增量同步清单（完全只读）。
pub fn discover(roots: &Roots, direction: Direction) -> Result<MigratePlan, String> {
    match direction {
        Direction::T3ToKettu => discover_t3_to_kettu(roots),
        Direction::KettuToT3 => discover_kettu_to_t3(roots),
    }
}

fn discover_t3_to_kettu(roots: &Roots) -> Result<MigratePlan, String> {
    if !roots.t3_db.is_file() {
        return Err(format!("找不到源工作台 T3 Code 数据库：{}", roots.t3_db.display()));
    }
    let t3_data = t3::load(&roots.t3_db)?;
    let kettu_data = if kettu::is_present(&roots.kettu_dir) {
        kettu::load_dirs(std::slice::from_ref(&roots.kettu_dir))?
    } else {
        kettu::Kettu::default()
    };

    let mut pi_dirs = vec![roots.pi.clone()];
    if let Some(extra) = kettu_data.extra_roots.get(&Agent::Pi) {
        pi_dirs.extend(extra.iter().cloned());
    }
    let pi_dirs = scan::dedup_paths(pi_dirs);
    let pi_index = PiIndex::scan(&pi_dirs);

    let t3_ag_bases = scan::antigravity_bases(&roots.antigravity);
    let user_ag_bases = scan::antigravity_bases(&roots.antigravity_user);
    let user_default_ag_base = roots.antigravity_user.join("antigravity-acp");

    let projects_by_id: HashMap<&str, &t3::Project> =
        t3_data.projects.iter().map(|p| (p.id.as_str(), p)).collect();
    let mut natives_by_thread: HashMap<&str, Vec<&t3::Native>> = HashMap::new();
    for n in &t3_data.natives {
        natives_by_thread.entry(n.thread.as_str()).or_default().push(n);
    }

    // 建立 Kettu 现有会话索引：(Agent, acp_or_source_id) -> &kettu::Session
    let mut kettu_by_native: HashMap<(Agent, String), &kettu::Session> = HashMap::new();
    for s in &kettu_data.sessions {
        if let Some(agent) = Agent::from_kettu_agent(&s.agent_id)
            && !s.acp_session_id.is_empty()
        {
            kettu_by_native.insert((agent, s.acp_session_id.clone()), s);
        }
        if let Some((ref harness, ref sid)) = s.import_source
            && let Some(agent) = Agent::from_kettu_agent(harness)
        {
            kettu_by_native.entry((agent, sid.clone())).or_insert(s);
        }
    }

    let mut plan = MigratePlan {
        direction: Direction::T3ToKettu,
        candidates: Vec::new(),
        target_running: detect_target_running(roots, Workbench::Kettu),
        notes: Vec::new(),
    };

    for thread in &t3_data.threads {
        if thread.deleted || thread.parent.is_some() {
            continue;
        }
        let Some(natives) = natives_by_thread.get(thread.id.as_str()) else {
            continue;
        };
        // 优先取 active_provider_thread_id 指向的原生会话，否则取最后一个受支持智能体的原生会话。
        let chosen = thread
            .active_provider_thread_id
            .as_deref()
            .and_then(|pt| natives.iter().copied().find(|n| n.provider_thread_id == pt))
            .or_else(|| {
                natives
                    .iter()
                    .rev()
                    .copied()
                    .find(|n| Agent::from_t3_driver(&n.driver).is_some())
            });
        let Some(native) = chosen else {
            continue;
        };
        let Some(agent) = Agent::from_t3_driver(&native.driver) else {
            continue;
        };

        let project = thread
            .project_id
            .as_deref()
            .and_then(|pid| projects_by_id.get(pid).copied());
        let project_path = project
            .map(|p| p.workspace_root.clone())
            .or_else(|| thread.worktree_path.clone())
            .unwrap_or_default();
        if project_path.trim().is_empty() {
            plan.notes.push(format!(
                "跳过 T3 会话 {}：缺少关联的项目路径（workspace_root）",
                thread.title.as_deref().unwrap_or(&thread.id)
            ));
            continue;
        }
        let project_title = project
            .map(|p| p.title.clone())
            .filter(|t| !t.trim().is_empty())
            .unwrap_or_else(|| folder_basename(&project_path));
        let project_custom_title = project.is_some_and(|p| p.has_custom_title);

        // Pi 在 T3 存完整文件路径，在 Kettu 存裸 UUID。
        let (target_native_id, pi_uuid) = if agent == Agent::Pi {
            let as_path = Path::new(&native.native_id);
            let norm = scan::normalize_path_key(as_path);
            let uuid = pi_index
                .path_to_uuid
                .get(&norm)
                .cloned()
                .or_else(|| scan::pi_file_uuid(as_path));
            let Some(uuid) = uuid else {
                plan.notes.push(format!(
                    "跳过 Pi 会话 {}：无法从会话文件中解析 UUID",
                    native.native_id
                ));
                continue;
            };
            (uuid.clone(), Some(uuid))
        } else {
            (native.native_id.clone(), None)
        };

        // 检测 Antigravity 会话是否仅存在于 T3 托管目录、需合并至 `~/.gemini/antigravity-acp`。
        let (mut needs_ag_merge, mut ag_src, mut ag_dst) = (false, None, None);
        if agent == Agent::Antigravity {
            let src_base = find_antigravity_conv_base(&t3_ag_bases, &target_native_id);
            let in_user = find_antigravity_conv_base(&user_ag_bases, &target_native_id);
            if let Some(sb) = src_base {
                let need = match &in_user {
                    None => true,
                    Some(ub) => {
                        let s_len = fs::metadata(sb.join("conversations").join(format!("{target_native_id}.db")))
                            .map(|m| m.len())
                            .unwrap_or(0);
                        let u_len = fs::metadata(ub.join("conversations").join(format!("{target_native_id}.db")))
                            .map(|m| m.len())
                            .unwrap_or(0);
                        s_len > u_len
                    }
                };
                if need {
                    needs_ag_merge = true;
                    ag_src = Some(sb);
                    ag_dst = Some(in_user.unwrap_or_else(|| user_default_ag_base.clone()));
                }
            }
        }

        let created_ms = thread
            .created_at
            .as_deref()
            .and_then(parse_iso_to_ms)
            .unwrap_or_else(now_epoch_ms);
        let updated_ms = thread
            .updated_at
            .as_deref()
            .and_then(parse_iso_to_ms)
            .unwrap_or(created_ms);
        let archived_ms = thread.archived_at.as_deref().and_then(parse_iso_to_ms);
        let pinned_ms = thread.pinned_at.as_deref().and_then(parse_iso_to_ms);
        let title = thread
            .title
            .clone()
            .filter(|t| !t.trim().is_empty() && t != "Untitled thread")
            .unwrap_or_else(|| "未命名会话".to_owned());

        let existing = kettu_by_native.get(&(agent, target_native_id.clone())).copied();
        let (status, target_existing_id, note) = match existing {
            None => {
                let note = needs_ag_merge
                    .then(|| "将自动合并 T3 托管的 Antigravity 会话库至 ~/.gemini".to_owned());
                (MigrateStatus::New, None, note)
            }
            Some(ex) => {
                let mut reasons = Vec::new();
                if updated_ms > ex.updated_at + 1_000 {
                    reasons.push("发现新对话进度");
                }
                let ex_title = ex.custom_title.as_deref().or(ex.title.as_deref()).unwrap_or("");
                if ex.custom_title.is_none() && title != "未命名会话" && title != ex_title {
                    reasons.push("标题已更新");
                }
                if archived_ms.is_some() != ex.archived_at.is_some() {
                    reasons.push("归档状态变更");
                }
                if pinned_ms.is_some() != ex.pinned_at.is_some() {
                    reasons.push("置顶状态变更");
                }
                if needs_ag_merge {
                    reasons.push("需同步 Antigravity 会话数据");
                }
                if reasons.is_empty() {
                    (MigrateStatus::UpToDate, Some(ex.id.clone()), None)
                } else {
                    (
                        MigrateStatus::SyncUpdate,
                        Some(ex.id.clone()),
                        Some(reasons.join(" · ")),
                    )
                }
            }
        };

        plan.candidates.push(Candidate {
            key: format!("t3:{}", thread.id),
            direction: Direction::T3ToKettu,
            agent,
            source_id: thread.id.clone(),
            source_native_id: native.native_id.clone(),
            target_native_id,
            pi_uuid,
            title,
            has_custom_title: false,
            project_path,
            project_title,
            project_custom_title,
            worktree_path: thread.worktree_path.clone(),
            branch: thread.branch.clone(),
            model: thread.model.clone(),
            created_at_ms: created_ms,
            updated_at_ms: updated_ms,
            archived_at_ms: archived_ms,
            pinned_at_ms: pinned_ms,
            pull_requests: thread.pull_requests.clone(),
            needs_antigravity_merge: needs_ag_merge,
            antigravity_src_base: ag_src,
            antigravity_dst_base: ag_dst,
            target_t3_instance_id: None,
            status,
            target_existing_id,
            note,
        });
    }

    plan.candidates
        .sort_by(|a, b| (status_rank(a.status), b.updated_at_ms).cmp(&(status_rank(b.status), a.updated_at_ms)));
    Ok(plan)
}

fn discover_kettu_to_t3(roots: &Roots) -> Result<MigratePlan, String> {
    if !kettu::is_present(&roots.kettu_dir) {
        return Err(format!("找不到源工作台 Kettu 数据目录：{}", roots.kettu_dir.display()));
    }
    if !roots.t3_db.is_file() {
        return Err(format!(
            "找不到目标工作台 T3 Code 数据库（{}），请先启动并初始化一次 T3 Code。",
            roots.t3_db.display()
        ));
    }
    let kettu_data = kettu::load_dirs(std::slice::from_ref(&roots.kettu_dir))?;
    let t3_data = t3::load(&roots.t3_db)?;
    let t3_instances = resolve_t3_provider_instances(roots, Some(&t3_data));

    let mut pi_dirs = vec![roots.pi.clone()];
    if let Some(extra) = kettu_data.extra_roots.get(&Agent::Pi) {
        pi_dirs.extend(extra.iter().cloned());
    }
    let pi_dirs = scan::dedup_paths(pi_dirs);
    let pi_index = PiIndex::scan(&pi_dirs);

    let mut user_ag_roots = vec![roots.antigravity_user.clone()];
    if let Some(extra) = kettu_data.extra_roots.get(&Agent::Antigravity) {
        user_ag_roots.extend(extra.iter().cloned());
    }
    let user_ag_bases: Vec<PathBuf> = scan::dedup_paths(user_ag_roots)
        .iter()
        .flat_map(|r| scan::antigravity_bases(r))
        .collect();
    let t3_ag_bases = scan::antigravity_bases(&roots.antigravity);

    let kettu_projects: HashMap<String, &kettu::Project> = kettu_data
        .projects
        .iter()
        .map(|p| (normalize_workspace_key(&p.path), p))
        .collect();

    // 建立 T3 现有存活会话索引：(Agent, native_id 或 pi_uuid) -> &t3::Thread
    let threads_by_id: HashMap<&str, &t3::Thread> = t3_data
        .threads
        .iter()
        .filter(|t| !t.deleted)
        .map(|t| (t.id.as_str(), t))
        .collect();
    let mut t3_by_native: HashMap<(Agent, String), &t3::Thread> = HashMap::new();
    for n in &t3_data.natives {
        let Some(thread) = threads_by_id.get(n.thread.as_str()).copied() else {
            continue;
        };
        let Some(agent) = Agent::from_t3_driver(&n.driver) else {
            continue;
        };
        if agent == Agent::Pi {
            for alias in pi_index.aliases(&n.native_id) {
                t3_by_native.entry((agent, alias)).or_insert(thread);
            }
        } else {
            t3_by_native.entry((agent, n.native_id.clone())).or_insert(thread);
        }
    }

    let mut plan = MigratePlan {
        direction: Direction::KettuToT3,
        candidates: Vec::new(),
        target_running: detect_target_running(roots, Workbench::T3),
        notes: Vec::new(),
    };

    for session in &kettu_data.sessions {
        if session.parent_id.is_some() || session.origin != "user" {
            continue;
        }
        let Some(agent) = Agent::from_kettu_agent(&session.agent_id) else {
            continue;
        };
        if session.acp_session_id.trim().is_empty() {
            plan.notes.push(format!(
                "跳过 Kettu 副本会话 {}：无底层原生会话 ID（Tier C 静态副本）",
                session
                    .custom_title
                    .as_deref()
                    .or(session.title.as_deref())
                    .unwrap_or(&session.id)
            ));
            continue;
        }
        if session.scratch || session.project_path.trim().is_empty() {
            plan.notes.push(format!(
                "跳过 Kettu 无项目草稿会话 {}：T3 Code 需要绑定具体项目目录",
                session
                    .custom_title
                    .as_deref()
                    .or(session.title.as_deref())
                    .unwrap_or(&session.id)
            ));
            continue;
        }

        // Pi 在 Kettu 存裸 UUID，在 T3 必须存完整 `.jsonl` 文件路径。
        let (target_native_id, pi_uuid) = if agent == Agent::Pi {
            let Some(files) = pi_index.uuid_to_files.get(&session.acp_session_id) else {
                plan.notes.push(format!(
                    "跳过 Kettu Pi 会话 {}：在本地 Pi 目录中未找到对应的 .jsonl 文件",
                    session.acp_session_id
                ));
                continue;
            };
            let path_str = files[0].0.to_string_lossy().into_owned();
            (path_str, Some(session.acp_session_id.clone()))
        } else {
            (session.acp_session_id.clone(), None)
        };

        let instance_id = t3_instances
            .get(&agent)
            .cloned()
            .unwrap_or_else(|| agent.t3_driver().to_owned());

        // 若目标 T3 使用托管的 Antigravity 实例目录，则把 `~/.gemini`（或多账号目录）中的会话合并过去。
        let (mut needs_ag_merge, mut ag_src, mut ag_dst) = (false, None, None);
        if agent == Agent::Antigravity
            && let Some(src_base) = find_antigravity_conv_base(&user_ag_bases, &target_native_id)
        {
            let preferred_dst = if instance_id != "antigravity" {
                Some(roots.antigravity.join(&instance_id).join("antigravity-acp"))
            } else {
                t3_ag_bases.first().cloned()
            };
            if let Some(dst_base) = preferred_dst
                && (roots.antigravity.is_dir() || dst_base.is_dir())
            {
                let dst_conv = dst_base.join("conversations").join(format!("{target_native_id}.db"));
                let src_len = fs::metadata(src_base.join("conversations").join(format!("{target_native_id}.db")))
                    .map(|m| m.len())
                    .unwrap_or(0);
                let dst_len = fs::metadata(&dst_conv).map(|m| m.len()).unwrap_or(0);
                if !dst_conv.is_file() || src_len > dst_len {
                    needs_ag_merge = true;
                    ag_src = Some(src_base);
                    ag_dst = Some(dst_base);
                }
            }
        }

        let proj = kettu_projects
            .get(&normalize_workspace_key(&session.project_path))
            .copied();
        let project_title = proj
            .map(|p| p.name.clone())
            .filter(|t| !t.trim().is_empty())
            .unwrap_or_else(|| folder_basename(&session.project_path));
        let project_custom_title = proj.is_some_and(|p| p.custom_name);

        let has_custom_title = session.custom_title.is_some();
        let title = session
            .custom_title
            .clone()
            .or_else(|| session.title.clone())
            .filter(|t| !t.trim().is_empty())
            .unwrap_or_else(|| "Untitled thread".to_owned());

        let created_ms = if session.created_at > 0 {
            session.created_at
        } else {
            now_epoch_ms()
        };
        let updated_ms = if session.updated_at > 0 {
            session.updated_at
        } else {
            created_ms
        };

        let lookup_key = if agent == Agent::Pi {
            session.acp_session_id.clone()
        } else {
            target_native_id.clone()
        };
        let existing = t3_by_native.get(&(agent, lookup_key)).copied();
        let (status, target_existing_id, note) = match existing {
            None => {
                let mut notes_part = Vec::new();
                if kettu::harness_of(&session.agent_id) != session.agent_id {
                    notes_part.push(format!("来自多账号 {}", session.agent_id));
                }
                if needs_ag_merge {
                    notes_part.push("自动同步会话库至 T3 Antigravity 实例目录".to_owned());
                }
                let note = (!notes_part.is_empty()).then(|| notes_part.join(" · "));
                (MigrateStatus::New, None, note)
            }
            Some(ex) => {
                let ex_updated_ms = ex
                    .updated_at
                    .as_deref()
                    .and_then(parse_iso_to_ms)
                    .unwrap_or(0);
                let ex_title = ex.title.as_deref().unwrap_or("");
                let mut reasons = Vec::new();
                if updated_ms > ex_updated_ms + 1_000 {
                    reasons.push("发现新对话进度");
                }
                if title != "Untitled thread" && title != ex_title {
                    reasons.push("标题已更新");
                }
                if session.archived_at.is_some() != ex.archived_at.is_some() {
                    reasons.push("归档状态变更");
                }
                if session.pinned_at.is_some() != ex.pinned_at.is_some() {
                    reasons.push("置顶状态变更");
                }
                if needs_ag_merge {
                    reasons.push("需同步 Antigravity 会话数据");
                }
                if reasons.is_empty() {
                    (MigrateStatus::UpToDate, Some(ex.id.clone()), None)
                } else {
                    (
                        MigrateStatus::SyncUpdate,
                        Some(ex.id.clone()),
                        Some(reasons.join(" · ")),
                    )
                }
            }
        };

        plan.candidates.push(Candidate {
            key: format!("kettu:{}", session.id),
            direction: Direction::KettuToT3,
            agent,
            source_id: session.id.clone(),
            source_native_id: session.acp_session_id.clone(),
            target_native_id,
            pi_uuid,
            title,
            has_custom_title,
            project_path: session.project_path.clone(),
            project_title,
            project_custom_title,
            worktree_path: session.worktree_path.clone(),
            branch: session.branch.clone(),
            model: session.model.clone(),
            created_at_ms: created_ms,
            updated_at_ms: updated_ms,
            archived_at_ms: session.archived_at,
            pinned_at_ms: session.pinned_at,
            pull_requests: session.pull_requests.clone(),
            needs_antigravity_merge: needs_ag_merge,
            antigravity_src_base: ag_src,
            antigravity_dst_base: ag_dst,
            target_t3_instance_id: Some(instance_id),
            status,
            target_existing_id,
            note,
        });
    }

    plan.candidates
        .sort_by(|a, b| (status_rank(a.status), b.updated_at_ms).cmp(&(status_rank(b.status), a.updated_at_ms)));
    Ok(plan)
}

fn status_rank(s: MigrateStatus) -> u8 {
    match s {
        MigrateStatus::New => 0,
        MigrateStatus::SyncUpdate => 1,
        MigrateStatus::UpToDate => 2,
    }
}

// ---------- 执行迁移与增量同步 ----------

/// 执行用户选中的候选会话迁移或增量同步，自动完成运行态检查与快照备份。
pub fn execute(
    roots: &Roots,
    direction: Direction,
    selected: &[Candidate],
) -> Result<MigrateOutcome, String> {
    if selected.is_empty() {
        return Ok(MigrateOutcome::default());
    }
    if let Some(running_msg) = detect_target_running(roots, direction.target()) {
        return Err(running_msg);
    }
    match direction {
        Direction::T3ToKettu => execute_t3_to_kettu(roots, selected),
        Direction::KettuToT3 => execute_kettu_to_t3(roots, selected),
    }
}

fn make_backup_id(target: Workbench) -> String {
    let stamp = chrono::Local::now().format("%Y%m%d-%H%M%S-%3f");
    let slug = match target {
        Workbench::T3 => "t3",
        Workbench::Kettu => "kettu",
    };
    format!("{stamp}-{slug}-{}", make_uuid_v4(0))
}

fn execute_t3_to_kettu(roots: &Roots, selected: &[Candidate]) -> Result<MigrateOutcome, String> {
    let backup_id = make_backup_id(Workbench::Kettu);
    let mut tracker = BackupTracker::new(&roots.backup_dir, &backup_id)?;

    let state_dir = roots.kettu_dir.join("state");
    fs::create_dir_all(&state_dir)
        .map_err(|e| format!("无法创建 Kettu 状态目录 {}：{e}", state_dir.display()))?;

    let projects_file = state_dir.join("projects.json");
    let sessions_file = state_dir.join("sessions.json");
    let threads_db = state_dir.join("threads.db");
    tracker.track(&projects_file)?;
    tracker.track(&sessions_file)?;
    if threads_db.is_file() {
        tracker.track(&threads_db)?;
    }

    let mut outcome = MigrateOutcome::default();

    // 1. 先执行所需的 Antigravity 托管会话合并。
    for cand in selected {
        if cand.needs_antigravity_merge
            && let (Some(src), Some(dst)) = (&cand.antigravity_src_base, &cand.antigravity_dst_base)
            && merge_antigravity_session(src, dst, &cand.target_native_id, &mut tracker)?
        {
            outcome.antigravity_merged += 1;
        }
    }

    // 2. 读取并更新 `projects.json`（保留所有未知顶层和项目级扩展字段）。
    let mut projects_doc: Value = if projects_file.is_file() {
        let raw = fs::read_to_string(&projects_file)
            .map_err(|e| format!("读取 {} 失败：{e}", projects_file.display()))?;
        serde_json::from_str(&raw)
            .map_err(|e| format!("解析 {} 失败：{e}", projects_file.display()))?
    } else {
        json!({ "version": 1, "projects": [] })
    };
    if !projects_doc.is_object() {
        projects_doc = json!({ "version": 1, "projects": [] });
    }
    projects_doc["version"] = json!(1);
    if !projects_doc.get("projects").is_some_and(Value::is_array) {
        projects_doc["projects"] = json!([]);
    }
    {
        let projects_arr = projects_doc["projects"].as_array_mut().unwrap();
        let mut known_projects: HashSet<String> = projects_arr
            .iter()
            .filter_map(|p| p.get("path").and_then(Value::as_str))
            .map(normalize_workspace_key)
            .collect();
        for cand in selected {
            let key = normalize_workspace_key(&cand.project_path);
            if !key.is_empty() && known_projects.insert(key) {
                let mut proj = Map::new();
                proj.insert("path".to_owned(), json!(cand.project_path));
                proj.insert("name".to_owned(), json!(cand.project_title));
                if cand.project_custom_title {
                    proj.insert("customName".to_owned(), json!(true));
                }
                proj.insert("addedAt".to_owned(), json!(cand.created_at_ms));
                proj.insert("lastOpenedAt".to_owned(), json!(cand.updated_at_ms));
                projects_arr.push(Value::Object(proj));
            }
        }
    }

    // 3. 读取并更新 `sessions.json`。
    let mut sessions_doc: Value = if sessions_file.is_file() {
        let raw = fs::read_to_string(&sessions_file)
            .map_err(|e| format!("读取 {} 失败：{e}", sessions_file.display()))?;
        serde_json::from_str(&raw)
            .map_err(|e| format!("解析 {} 失败：{e}", sessions_file.display()))?
    } else {
        json!({ "version": 1, "sessions": [] })
    };
    if !sessions_doc.is_object() {
        sessions_doc = json!({ "version": 1, "sessions": [] });
    }
    sessions_doc["version"] = json!(1);
    if !sessions_doc.get("sessions").is_some_and(Value::is_array) {
        sessions_doc["sessions"] = json!([]);
    }

    let now_ms = now_epoch_ms();
    let mut stale_thread_cache_ids: Vec<String> = Vec::new();
    {
        let sessions_arr = sessions_doc["sessions"].as_array_mut().unwrap();
        for (idx, cand) in selected.iter().enumerate() {
            let target_agent = cand.agent.kettu_harness();
            let existing_pos = cand
                .target_existing_id
                .as_deref()
                .and_then(|eid| {
                    sessions_arr
                        .iter()
                        .position(|s| s.get("id").and_then(Value::as_str) == Some(eid))
                })
                .or_else(|| {
                    sessions_arr.iter().position(|s| {
                        s.get("acpSessionId").and_then(Value::as_str)
                            == Some(cand.target_native_id.as_str())
                            && s.get("agentId")
                                .and_then(Value::as_str)
                                .and_then(Agent::from_kettu_agent)
                                == Some(cand.agent)
                    })
                });

            if let Some(pos) = existing_pos {
                if let Some(obj) = sessions_arr[pos].as_object_mut() {
                    let prev_updated = obj
                        .get("updatedAt")
                        .and_then(Value::as_i64)
                        .unwrap_or(0);
                    if cand.updated_at_ms > prev_updated {
                        obj.insert("updatedAt".to_owned(), json!(cand.updated_at_ms));
                        obj.remove("outsideTail");
                        if obj.get("imported").and_then(Value::as_bool) == Some(true)
                            && let Some(sid) = obj.get("id").and_then(Value::as_str)
                        {
                            stale_thread_cache_ids.push(sid.to_owned());
                        }
                    }
                    if !obj.contains_key("customTitle") && cand.title != "未命名会话" {
                        obj.insert("title".to_owned(), json!(cand.title));
                        obj.insert("titleSource".to_owned(), json!("agent"));
                    }
                    if let Some(m) = &cand.model {
                        obj.insert("model".to_owned(), json!(m));
                    }
                    if let Some(b) = &cand.branch {
                        obj.insert("branch".to_owned(), json!(b));
                    }
                    match cand.archived_at_ms {
                        Some(ms) => {
                            obj.insert("archivedAt".to_owned(), json!(ms));
                        }
                        None => {
                            obj.remove("archivedAt");
                        }
                    }
                    match cand.pinned_at_ms {
                        Some(ms) => {
                            obj.insert("pinnedAt".to_owned(), json!(ms));
                        }
                        None => {
                            obj.remove("pinnedAt");
                        }
                    }
                    if !cand.pull_requests.is_empty() {
                        let prs: Vec<&String> = cand.pull_requests.iter().take(20).collect();
                        obj.insert("pullRequests".to_owned(), json!(prs));
                    }
                    outcome.synced += 1;
                }
            } else {
                let kettu_id = make_uuid_v4(idx as u64 + 1);
                let title_val = if cand.title == "未命名会话" {
                    Value::Null
                } else {
                    json!(cand.title)
                };
                let mut rec = Map::new();
                rec.insert("id".to_owned(), json!(kettu_id));
                rec.insert("agentId".to_owned(), json!(target_agent));
                rec.insert("acpSessionId".to_owned(), json!(cand.target_native_id));
                rec.insert("projectPath".to_owned(), json!(cand.project_path));
                rec.insert("title".to_owned(), title_val.clone());
                if !title_val.is_null() {
                    rec.insert("titleSource".to_owned(), json!("agent"));
                }
                rec.insert("createdAt".to_owned(), json!(cand.created_at_ms));
                rec.insert("updatedAt".to_owned(), json!(cand.updated_at_ms));
                rec.insert("lastViewedAt".to_owned(), json!(cand.updated_at_ms));
                rec.insert("unarchivedAt".to_owned(), json!(now_ms));
                rec.insert("parentId".to_owned(), Value::Null);
                rec.insert("origin".to_owned(), json!("user"));
                rec.insert("description".to_owned(), Value::Null);
                rec.insert(
                    "branch".to_owned(),
                    cand.branch.as_ref().map(|b| json!(b)).unwrap_or(Value::Null),
                );
                if let Some(m) = &cand.model {
                    rec.insert("model".to_owned(), json!(m));
                }
                if let Some(ms) = cand.pinned_at_ms {
                    rec.insert("pinnedAt".to_owned(), json!(ms));
                }
                if let Some(ms) = cand.archived_at_ms {
                    rec.insert("archivedAt".to_owned(), json!(ms));
                }
                if !cand.pull_requests.is_empty() {
                    let prs: Vec<&String> = cand.pull_requests.iter().take(20).collect();
                    rec.insert("pullRequests".to_owned(), json!(prs));
                }
                if cand.agent == Agent::Claude {
                    rec.insert("instructionsAhead".to_owned(), json!(true));
                }

                let mut import_info = Map::new();
                import_info.insert("tier".to_owned(), json!("native"));
                import_info.insert("sourceHarness".to_owned(), json!(target_agent));
                import_info.insert("sourceSessionId".to_owned(), json!(cand.target_native_id));

                if let Some(wt) = &cand.worktree_path
                    && normalize_workspace_key(wt) != normalize_workspace_key(&cand.project_path)
                {
                    let branch = cand.branch.as_deref().unwrap_or("HEAD");
                    rec.insert(
                        "worktree".to_owned(),
                        json!({
                            "path": wt,
                            "branch": branch,
                            "base": "",
                            "baseOid": "",
                            "externalWorktree": true,
                        }),
                    );
                    rec.insert("externalWorktree".to_owned(), json!(true));
                    import_info.insert("externalWorktree".to_owned(), json!(true));
                }

                rec.insert("imported".to_owned(), json!(true));
                rec.insert("importTimeKept".to_owned(), json!(true));
                rec.insert("importTitleChecked".to_owned(), json!(true));
                rec.insert("importInfo".to_owned(), Value::Object(import_info));
                sessions_arr.push(Value::Object(rec));
                outcome.migrated += 1;
            }
        }
    }

    // 若增量同步的导入会话在源端有新对话，清理 Kettu `threads.db` 中的旧缓存以便下次打开自动重放最新原生对话。
    if !stale_thread_cache_ids.is_empty()
        && threads_db.is_file()
        && let Ok(con) = Connection::open(&threads_db)
    {
        for sid in &stale_thread_cache_ids {
            let _ = con.execute("delete from threads where session_id = ?1", [sid]);
        }
    }

    let mut projects_bytes =
        serde_json::to_vec_pretty(&projects_doc).map_err(|e| e.to_string())?;
    projects_bytes.push(b'\n');
    write_atomic(&projects_file, &projects_bytes)?;

    let mut sessions_bytes =
        serde_json::to_vec_pretty(&sessions_doc).map_err(|e| e.to_string())?;
    sessions_bytes.push(b'\n');
    write_atomic(&sessions_file, &sessions_bytes)?;

    let backup_path = tracker.finalize(
        &backup_id,
        Direction::T3ToKettu,
        outcome.migrated + outcome.synced,
    )?;
    outcome.backup_id = Some(backup_id);
    outcome.backup_path = Some(backup_path);
    Ok(outcome)
}

fn execute_kettu_to_t3(roots: &Roots, selected: &[Candidate]) -> Result<MigrateOutcome, String> {
    if !roots.t3_db.is_file() {
        return Err(format!("找不到 T3 Code 数据库：{}", roots.t3_db.display()));
    }
    let backup_id = make_backup_id(Workbench::T3);
    let mut tracker = BackupTracker::new(&roots.backup_dir, &backup_id)?;
    tracker.track(&roots.t3_db)?;

    let mut outcome = MigrateOutcome::default();

    // 1. 先执行所需的 Antigravity 数据同步（`~/.gemini` -> T3 托管实例目录）。
    for cand in selected {
        if cand.needs_antigravity_merge
            && let (Some(src), Some(dst)) = (&cand.antigravity_src_base, &cand.antigravity_dst_base)
            && merge_antigravity_session(src, dst, &cand.target_native_id, &mut tracker)?
        {
            outcome.antigravity_merged += 1;
        }
    }

    // 预先提取需要写入的对话预览消息（只读访问 Kettu / 本地转录，不放在 T3 写事务内）。
    let mut turns_by_key: HashMap<String, Vec<ChatTurn>> = HashMap::new();
    for cand in selected {
        let turns = extract_turns_for_t3(
            roots,
            &cand.source_id,
            cand.agent,
            &cand.target_native_id,
            cand.created_at_ms,
        );
        turns_by_key.insert(cand.key.clone(), turns);
    }

    // 2. 在单个 SQLite 事务内写入 T3 Code 的项目、事件、投影与运行时游标。
    let mut con = Connection::open_with_flags(&roots.t3_db, OpenFlags::SQLITE_OPEN_READ_WRITE)
        .map_err(|e| format!("无法以写入模式打开 T3 数据库 {}：{e}", roots.t3_db.display()))?;
    con.busy_timeout(Duration::from_secs(5))
        .map_err(|e| e.to_string())?;

    let tables: HashSet<String> = scan::table_names(&con)
        .map_err(|e| format!("读取 T3 表结构失败：{e}"))?
        .into_iter()
        .collect();
    if !tables.contains("orchestration_v2_projection_threads")
        || !tables.contains("orchestration_v2_projection_provider_threads")
    {
        return Err("目标 T3 数据库缺少 V2 会话投影表，请先升级或启动一次新版 T3 Code。".to_owned());
    }

    let mut cols_cache: HashMap<String, HashSet<String>> = HashMap::new();
    for t in [
        "projection_projects",
        "orchestration_events",
        "orchestration_v2_projection_threads",
        "orchestration_v2_projection_provider_threads",
        "orchestration_v2_projection_messages",
        "orchestration_v2_projection_turn_items",
        "orchestration_v2_turn_item_positions",
        "orchestration_v2_projection_metadata",
        "provider_session_runtime",
    ] {
        if tables.contains(t) {
            let set: HashSet<String> = scan::column_names(&con, t)
                .unwrap_or_default()
                .into_iter()
                .collect();
            cols_cache.insert(t.to_owned(), set);
        }
    }

    // 建立已有项目 `normalized_workspace_root -> project_id` 映射。
    let mut project_ids_by_root: HashMap<String, String> = HashMap::new();
    if tables.contains("projection_projects")
        && let Ok(mut stmt) = con.prepare("select project_id, workspace_root, deleted_at from projection_projects")
        && let Ok(rows) = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, Option<String>>(2).ok().flatten(),
            ))
        })
    {
        for (pid, root, deleted_at) in rows.flatten() {
            if deleted_at.is_none() {
                project_ids_by_root.insert(normalize_workspace_key(&root), pid);
            }
        }
    }

    let tx = con.transaction().map_err(|e| format!("开启 T3 数据库事务失败：{e}"))?;

    for (idx, cand) in selected.iter().enumerate() {
        let created_iso = ms_to_iso(cand.created_at_ms);
        let updated_iso = ms_to_iso(cand.updated_at_ms);
        let archived_iso = cand.archived_at_ms.map(ms_to_iso);
        let pinned_iso = cand.pinned_at_ms.map(ms_to_iso);

        // 2.1 确保项目存在于 `projection_projects`。
        let root_key = normalize_workspace_key(&cand.project_path);
        let project_id = if let Some(pid) = project_ids_by_root.get(&root_key) {
            pid.clone()
        } else {
            let pid = format!("project:{}", make_uuid_v4(0x1000 + idx as u64));
            if let Some(pcols) = cols_cache.get("projection_projects") {
                let mut pairs: Vec<(&str, rusqlite::types::Value)> = Vec::new();
                let mut push_str = |col: &'static str, v: String| {
                    if pcols.contains(col) {
                        pairs.push((col, rusqlite::types::Value::Text(v)));
                    }
                };
                push_str("project_id", pid.clone());
                push_str("title", cand.project_title.clone());
                push_str("workspace_root", cand.project_path.clone());
                push_str("scripts_json", "[]".to_owned());
                push_str("tracked_folders_json", "[]".to_owned());
                push_str("created_at", created_iso.clone());
                push_str("updated_at", updated_iso.clone());
                if pcols.contains("has_custom_title") {
                    pairs.push((
                        "has_custom_title",
                        rusqlite::types::Value::Integer(i64::from(cand.project_custom_title)),
                    ));
                }
                if pcols.contains("auto_pull") {
                    pairs.push(("auto_pull", rusqlite::types::Value::Integer(0)));
                }
                upsert_dynamic(&tx, "projection_projects", "project_id", &pairs)?;
            }
            if cols_cache.contains_key("orchestration_events") {
                let ev_id = format!("agent-sweep:project:{pid}:created");
                let payload = json!({
                    "projectId": pid,
                    "title": cand.project_title,
                    "workspaceRoot": cand.project_path,
                    "defaultModelSelection": null,
                    "scripts": [],
                    "createdAt": created_iso,
                    "updatedAt": updated_iso,
                });
                append_t3_event(
                    &tx,
                    cols_cache.get("orchestration_events").unwrap(),
                    &ev_id,
                    "project",
                    &pid,
                    "project.created",
                    &created_iso,
                    &payload,
                    &json!({ "applicationEventVersion": 2 }),
                )?;
            }
            project_ids_by_root.insert(root_key, pid.clone());
            pid
        };

        let driver = cand.agent.t3_driver();
        let instance_id = cand
            .target_t3_instance_id
            .clone()
            .unwrap_or_else(|| driver.to_owned());
        let session_slug = cand
            .pi_uuid
            .as_deref()
            .unwrap_or(&cand.target_native_id);
        let thread_id = cand
            .target_existing_id
            .clone()
            .unwrap_or_else(|| format!("import:{instance_id}:{session_slug}"));
        let provider_thread_id =
            derive_t3_provider_thread_id(driver, &instance_id, &cand.target_native_id);
        let model = cand
            .model
            .clone()
            .filter(|m| !m.trim().is_empty())
            .unwrap_or_else(|| default_t3_model_for(cand.agent).to_owned());
        let title = if cand.title.trim().is_empty() {
            "Untitled thread".to_owned()
        } else {
            cand.title.clone()
        };

        // 若是增量同步已有 T3 线程，读取原有 payload_json 并在其基础上无损合并元数据，避免覆盖已有扩展字段。
        let existing_payload: Option<Value> = tx
            .query_row(
                "select payload_json from orchestration_v2_projection_threads where thread_id = ?1",
                [&thread_id],
                |r| r.get::<_, String>(0),
            )
            .ok()
            .and_then(|s| serde_json::from_str::<Value>(&s).ok());
        let is_update = existing_payload.is_some();

        let app_thread_payload = if let Some(mut prev) = existing_payload {
            if let Some(obj) = prev.as_object_mut() {
                obj.insert("title".to_owned(), json!(title));
                obj.insert("updatedAt".to_owned(), json!(updated_iso));
                obj.insert(
                    "archivedAt".to_owned(),
                    archived_iso.as_ref().map(|s| json!(s)).unwrap_or(Value::Null),
                );
                obj.insert(
                    "pinnedAt".to_owned(),
                    pinned_iso.as_ref().map(|s| json!(s)).unwrap_or(Value::Null),
                );
                if let Some(b) = &cand.branch {
                    obj.insert("branch".to_owned(), json!(b));
                }
            }
            prev
        } else {
            json!({
                "createdBy": "system",
                "creationSource": "server",
                "id": thread_id,
                "projectId": project_id,
                "title": title,
                "providerInstanceId": instance_id,
                "modelSelection": { "instanceId": instance_id, "model": model },
                "runtimeMode": "full-access",
                "interactionMode": "default",
                "branch": cand.branch,
                "worktreePath": cand.worktree_path,
                "linkedPullRequest": null,
                "branchPullRequest": null,
                "activeProviderThreadId": provider_thread_id,
                "historyOrigin": "v1_import",
                "lineage": {
                    "parentThreadId": null,
                    "relationshipToParent": null,
                    "rootThreadId": thread_id,
                },
                "forkedFrom": null,
                "createdAt": created_iso,
                "updatedAt": updated_iso,
                "archivedAt": archived_iso,
                "settledOverride": "settled",
                "settledAt": updated_iso,
                "unsettledAt": null,
                "snoozedUntil": null,
                "snoozedAt": null,
                "pinnedAt": pinned_iso,
                "pinOrderKey": null,
                "activeOrderKey": null,
                "lastVisitedAt": null,
                "deletedAt": null,
            })
        };

        let provider_thread_payload = json!({
            "id": provider_thread_id,
            "driver": driver,
            "providerInstanceId": instance_id,
            "providerSessionId": null,
            "appThreadId": thread_id,
            "ownerNodeId": null,
            "nativeThreadRef": {
                "driver": driver,
                "nativeId": cand.target_native_id,
                "strength": "strong",
            },
            "nativeConversationHeadRef": null,
            "status": "idle",
            "firstRunOrdinal": null,
            "lastRunOrdinal": null,
            "handoffIds": [],
            "forkedFrom": null,
            "pendingBackgroundTasks": [],
            "createdAt": created_iso,
            "updatedAt": updated_iso,
        });

        // 2.2 写入 `orchestration_v2_projection_threads`
        if let Some(tcols) = cols_cache.get("orchestration_v2_projection_threads") {
            let payload_str = serde_json::to_string(&app_thread_payload).map_err(|e| e.to_string())?;
            let mut pairs: Vec<(&str, rusqlite::types::Value)> = Vec::new();
            let mut put = |col: &'static str, v: Option<String>| {
                if tcols.contains(col) {
                    pairs.push((
                        col,
                        v.map(rusqlite::types::Value::Text)
                            .unwrap_or(rusqlite::types::Value::Null),
                    ));
                }
            };
            put("thread_id", Some(thread_id.clone()));
            put("project_id", Some(project_id.clone()));
            put("title", Some(title.clone()));
            put("default_provider", Some(instance_id.clone()));
            put("provider_instance_id", Some(instance_id.clone()));
            put("runtime_mode", Some("full-access".to_owned()));
            put("interaction_mode", Some("default".to_owned()));
            put("active_provider_thread_id", Some(provider_thread_id.clone()));
            put("created_at", Some(created_iso.clone()));
            put("updated_at", Some(updated_iso.clone()));
            put("archived_at", archived_iso.clone());
            put("deleted_at", None);
            put("payload_json", Some(payload_str));
            upsert_dynamic(&tx, "orchestration_v2_projection_threads", "thread_id", &pairs)?;
        }

        // 2.3 写入 `orchestration_v2_projection_provider_threads`（新建或尚未绑定时写入）
        if !is_update
            && let Some(ptcols) = cols_cache.get("orchestration_v2_projection_provider_threads")
        {
            let payload_str =
                serde_json::to_string(&provider_thread_payload).map_err(|e| e.to_string())?;
            let mut pairs: Vec<(&str, rusqlite::types::Value)> = Vec::new();
            let mut put = |col: &'static str, v: Option<String>| {
                if ptcols.contains(col) {
                    pairs.push((
                        col,
                        v.map(rusqlite::types::Value::Text)
                            .unwrap_or(rusqlite::types::Value::Null),
                    ));
                }
            };
            put("provider_thread_id", Some(provider_thread_id.clone()));
            put("thread_id", Some(thread_id.clone()));
            put("owner_node_id", None);
            put("provider", Some(instance_id.clone()));
            put("driver", Some(driver.to_owned()));
            put("provider_instance_id", Some(instance_id.clone()));
            put("provider_session_id", None);
            put("status", Some("idle".to_owned()));
            put("updated_at", Some(updated_iso.clone()));
            put("payload_json", Some(payload_str));
            let pk = if ptcols.contains("provider_thread_id") {
                "provider_thread_id"
            } else {
                "thread_id"
            };
            upsert_dynamic(&tx, "orchestration_v2_projection_provider_threads", pk, &pairs)?;
        }

        // 2.4 写入 `provider_session_runtime` 恢复游标（与 T3 `AgentSessionImporter` 保持一致）。
        if let Some(rcols) = cols_cache.get("provider_session_runtime") {
            let resume_cursor = if cand.agent == Agent::Claude {
                json!({ "threadId": thread_id, "resume": cand.target_native_id })
            } else {
                json!({ "threadId": cand.target_native_id })
            };
            let runtime_payload = json!({
                "cwd": cand.worktree_path.as_deref().unwrap_or(&cand.project_path),
            });
            let mut pairs: Vec<(&str, rusqlite::types::Value)> = Vec::new();
            let mut put = |col: &'static str, v: String| {
                if rcols.contains(col) {
                    pairs.push((col, rusqlite::types::Value::Text(v)));
                }
            };
            put("thread_id", thread_id.clone());
            put("provider_name", driver.to_owned());
            put("provider_instance_id", instance_id.clone());
            put("adapter_key", driver.to_owned());
            put("runtime_mode", "full-access".to_owned());
            put("status", "stopped".to_owned());
            put("last_seen_at", updated_iso.clone());
            put("resume_cursor_json", resume_cursor.to_string());
            put("runtime_payload_json", runtime_payload.to_string());
            upsert_dynamic(&tx, "provider_session_runtime", "thread_id", &pairs)?;
        }

        // 2.5 写入历史消息与时间线项（仅针对未在 T3 产生原生 run 的导入会话）。
        let has_t3_runs = tables.contains("orchestration_v2_projection_runs")
            && tx
                .query_row(
                    "select count(*) from orchestration_v2_projection_runs where thread_id = ?1",
                    [&thread_id],
                    |r| r.get::<_, i64>(0),
                )
                .unwrap_or(0)
                > 0;

        let turns = turns_by_key.get(&cand.key).cloned().unwrap_or_default();
        if !has_t3_runs && !turns.is_empty() {
            for (t_idx, turn) in turns.iter().enumerate() {
                let suffix = format!("{t_idx:06}");
                let ordinal = (t_idx + 1) as i64;
                let msg_id = format!("{thread_id}:{suffix}");
                let item_id = format!("agent-session-import:v2:turn-item:{thread_id}:{suffix}");
                let msg_payload = json!({
                    "createdBy": if turn.role == "user" { "user" } else { "agent" },
                    "creationSource": "server",
                    "id": msg_id,
                    "threadId": thread_id,
                    "runId": null,
                    "nodeId": null,
                    "role": turn.role,
                    "text": turn.text,
                    "attachments": [],
                    "streaming": false,
                    "createdAt": turn.created_at_iso,
                    "updatedAt": turn.created_at_iso,
                });
                let item_payload = if turn.role == "user" {
                    json!({
                        "id": item_id,
                        "threadId": thread_id,
                        "runId": null,
                        "nodeId": null,
                        "providerThreadId": null,
                        "providerTurnId": null,
                        "nativeItemRef": null,
                        "parentItemId": null,
                        "ordinal": ordinal,
                        "status": "completed",
                        "title": null,
                        "startedAt": turn.created_at_iso,
                        "completedAt": turn.created_at_iso,
                        "updatedAt": turn.created_at_iso,
                        "createdBy": "user",
                        "creationSource": "server",
                        "type": "user_message",
                        "messageId": msg_id,
                        "inputIntent": "turn_start",
                        "text": turn.text,
                        "attachments": [],
                    })
                } else {
                    json!({
                        "id": item_id,
                        "threadId": thread_id,
                        "runId": null,
                        "nodeId": null,
                        "providerThreadId": null,
                        "providerTurnId": null,
                        "nativeItemRef": null,
                        "parentItemId": null,
                        "ordinal": ordinal,
                        "status": "completed",
                        "title": null,
                        "startedAt": turn.created_at_iso,
                        "completedAt": turn.created_at_iso,
                        "updatedAt": turn.created_at_iso,
                        "type": "assistant_message",
                        "messageId": msg_id,
                        "text": turn.text,
                        "streaming": false,
                    })
                };

                if let Some(mcols) = cols_cache.get("orchestration_v2_projection_messages") {
                    let mut pairs: Vec<(&str, rusqlite::types::Value)> = Vec::new();
                    let mut put_text = |c: &'static str, s: String| {
                        if mcols.contains(c) {
                            pairs.push((c, rusqlite::types::Value::Text(s)));
                        }
                    };
                    put_text("message_id", msg_id.clone());
                    put_text("thread_id", thread_id.clone());
                    put_text("role", turn.role.to_owned());
                    put_text("created_at", turn.created_at_iso.clone());
                    put_text("updated_at", turn.created_at_iso.clone());
                    put_text("payload_json", msg_payload.to_string());
                    put_text("search_text", turn.text.clone());
                    if mcols.contains("streaming") {
                        pairs.push(("streaming", rusqlite::types::Value::Integer(0)));
                    }
                    upsert_dynamic(&tx, "orchestration_v2_projection_messages", "message_id", &pairs)?;
                }

                if let Some(icols) = cols_cache.get("orchestration_v2_projection_turn_items") {
                    let item_type = if turn.role == "user" {
                        "user_message"
                    } else {
                        "assistant_message"
                    };
                    let mut pairs: Vec<(&str, rusqlite::types::Value)> = Vec::new();
                    let mut put_text = |c: &'static str, s: String| {
                        if icols.contains(c) {
                            pairs.push((c, rusqlite::types::Value::Text(s)));
                        }
                    };
                    put_text("turn_item_id", item_id.clone());
                    put_text("thread_id", thread_id.clone());
                    put_text("type", item_type.to_owned());
                    put_text("status", "completed".to_owned());
                    put_text("updated_at", turn.created_at_iso.clone());
                    put_text("payload_json", item_payload.to_string());
                    if icols.contains("ordinal") {
                        pairs.push(("ordinal", rusqlite::types::Value::Integer(ordinal)));
                    }
                    if icols.contains("inline_work_output") {
                        pairs.push(("inline_work_output", rusqlite::types::Value::Integer(0)));
                    }
                    upsert_dynamic(
                        &tx,
                        "orchestration_v2_projection_turn_items",
                        "turn_item_id",
                        &pairs,
                    )?;
                }

                if cols_cache.contains_key("orchestration_v2_turn_item_positions") {
                    tx.execute(
                        "insert or replace into orchestration_v2_turn_item_positions (thread_id, turn_item_id, ordinal) values (?1, ?2, ?3)",
                        rusqlite::params![thread_id, item_id, ordinal],
                    )
                    .map_err(|e| e.to_string())?;
                }

                if let Some(ecols) = cols_cache.get("orchestration_events") {
                    append_t3_event(
                        &tx,
                        ecols,
                        &format!("agent-session-import:v2:message:{thread_id}:{suffix}"),
                        "thread",
                        &thread_id,
                        "message.updated",
                        &turn.created_at_iso,
                        &msg_payload,
                        &json!({}),
                    )?;
                    append_t3_event(
                        &tx,
                        ecols,
                        &item_id,
                        "thread",
                        &thread_id,
                        "turn-item.updated",
                        &turn.created_at_iso,
                        &item_payload,
                        &json!({}),
                    )?;
                }
            }
        }

        // 2.6 追加线程事件日志（供 T3 事件流游标重放与审计保持一致）。
        if let Some(ecols) = cols_cache.get("orchestration_events") {
            if is_update {
                let ev_id = format!(
                    "agent-sweep:thread:{thread_id}:meta:{}",
                    cand.updated_at_ms
                );
                append_t3_event(
                    &tx,
                    ecols,
                    &ev_id,
                    "thread",
                    &thread_id,
                    "thread.metadata-updated",
                    &updated_iso,
                    &app_thread_payload,
                    &json!({ "providerInstanceId": instance_id }),
                )?;
            } else {
                append_t3_event(
                    &tx,
                    ecols,
                    &format!("agent-session-import:v2:thread:{thread_id}:created"),
                    "thread",
                    &thread_id,
                    "thread.created",
                    &created_iso,
                    &app_thread_payload,
                    &json!({ "providerInstanceId": instance_id }),
                )?;
                append_t3_event(
                    &tx,
                    ecols,
                    &format!("agent-session-import:v2:provider-thread:{provider_thread_id}"),
                    "thread",
                    &thread_id,
                    "provider-thread.updated",
                    &updated_iso,
                    &provider_thread_payload,
                    &json!({ "driver": driver, "providerInstanceId": instance_id }),
                )?;
            }
        }

        if is_update {
            outcome.synced += 1;
        } else {
            outcome.migrated += 1;
        }
    }

    // 2.7 推进 `orchestration_v2_projection_metadata` 的 `last_sequence` 游标。
    if cols_cache.contains_key("orchestration_events")
        && cols_cache.contains_key("orchestration_v2_projection_metadata")
    {
        let now_iso = ms_to_iso(now_epoch_ms());
        let _ = tx.execute(
            "update orchestration_v2_projection_metadata
             set last_sequence = coalesce((select max(sequence) from orchestration_events), last_sequence),
                 updated_at = ?1
             where projection_name = 'thread-projections'",
            [&now_iso],
        );
    }

    tx.commit().map_err(|e| format!("提交 T3 数据库事务失败：{e}"))?;

    let backup_path = tracker.finalize(
        &backup_id,
        Direction::KettuToT3,
        outcome.migrated + outcome.synced,
    )?;
    outcome.backup_id = Some(backup_id);
    outcome.backup_path = Some(backup_path);
    Ok(outcome)
}

fn upsert_dynamic(
    tx: &rusqlite::Transaction<'_>,
    table: &str,
    pk: &str,
    pairs: &[(&str, rusqlite::types::Value)],
) -> Result<(), String> {
    if pairs.is_empty() {
        return Ok(());
    }
    let cols_sql = pairs
        .iter()
        .map(|(c, _)| scan::quote_ident(c))
        .collect::<Vec<_>>()
        .join(", ");
    let marks = vec!["?"; pairs.len()].join(", ");
    let updates: Vec<String> = pairs
        .iter()
        .filter(|(c, _)| *c != pk)
        .map(|(c, _)| {
            let q = scan::quote_ident(c);
            format!("{q} = excluded.{q}")
        })
        .collect();
    let sql = if updates.is_empty() {
        format!(
            "insert or ignore into {} ({cols_sql}) values ({marks})",
            scan::quote_ident(table)
        )
    } else {
        format!(
            "insert into {} ({cols_sql}) values ({marks}) on conflict ({}) do update set {}",
            scan::quote_ident(table),
            scan::quote_ident(pk),
            updates.join(", ")
        )
    };
    let params: Vec<&rusqlite::types::Value> = pairs.iter().map(|(_, v)| v).collect();
    tx.execute(&sql, rusqlite::params_from_iter(params))
        .map_err(|e| format!("写入 T3 表 {table} 失败：{e}"))?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn append_t3_event(
    tx: &rusqlite::Transaction<'_>,
    ecols: &HashSet<String>,
    event_id: &str,
    aggregate_kind: &str,
    stream_id: &str,
    event_type: &str,
    occurred_at: &str,
    payload: &Value,
    metadata: &Value,
) -> Result<(), String> {
    let exists: i64 = tx
        .query_row(
            "select count(*) from orchestration_events where event_id = ?1",
            [event_id],
            |r| r.get(0),
        )
        .unwrap_or(0);
    if exists > 0 {
        return Ok(());
    }
    let next_ver: i64 = tx
        .query_row(
            "select coalesce(max(stream_version) + 1, 0) from orchestration_events where aggregate_kind = ?1 and stream_id = ?2",
            rusqlite::params![aggregate_kind, stream_id],
            |r| r.get(0),
        )
        .unwrap_or(0);
    let mut cols = vec![
        "event_id",
        "aggregate_kind",
        "stream_id",
        "stream_version",
        "event_type",
        "occurred_at",
        "actor_kind",
        "payload_json",
        "metadata_json",
    ];
    let mut vals: Vec<rusqlite::types::Value> = vec![
        rusqlite::types::Value::Text(event_id.to_owned()),
        rusqlite::types::Value::Text(aggregate_kind.to_owned()),
        rusqlite::types::Value::Text(stream_id.to_owned()),
        rusqlite::types::Value::Integer(next_ver),
        rusqlite::types::Value::Text(event_type.to_owned()),
        rusqlite::types::Value::Text(occurred_at.to_owned()),
        rusqlite::types::Value::Text("server".to_owned()),
        rusqlite::types::Value::Text(payload.to_string()),
        rusqlite::types::Value::Text(metadata.to_string()),
    ];
    if ecols.contains("application_event_version") {
        cols.push("application_event_version");
        vals.push(rusqlite::types::Value::Integer(2));
    }
    let cols_sql = cols.iter().map(|c| scan::quote_ident(c)).collect::<Vec<_>>().join(", ");
    let marks = vec!["?"; cols.len()].join(", ");
    let sql = format!("insert into orchestration_events ({cols_sql}) values ({marks})");
    tx.execute(&sql, rusqlite::params_from_iter(vals))
        .map_err(|e| format!("写入 T3 事件日志失败：{e}"))?;
    Ok(())
}

/// 按项目路径将候选会话分组，供界面或命令行展示。
#[allow(dead_code)]
pub fn group_by_project(candidates: &[Candidate]) -> BTreeMap<String, Vec<Candidate>> {
    let mut map: BTreeMap<String, Vec<Candidate>> = BTreeMap::new();
    for cand in candidates {
        map.entry(cand.project_path.clone())
            .or_default()
            .push(cand.clone());
    }
    map
}

#[cfg(test)]
mod tests {
    use super::*;

    fn setup_t3_v2_schema(con: &Connection) {
        con.execute_batch(
            r#"
            CREATE TABLE projection_projects (
                project_id TEXT PRIMARY KEY,
                title TEXT NOT NULL,
                has_custom_title INTEGER NOT NULL DEFAULT 0,
                workspace_root TEXT NOT NULL,
                scripts_json TEXT NOT NULL,
                tracked_folders_json TEXT NOT NULL DEFAULT '[]',
                pinned_at TEXT,
                archived_at TEXT,
                created_at TEXT NOT NULL,
                updated_at TEXT NOT NULL,
                deleted_at TEXT
            );
            CREATE TABLE orchestration_events (
                sequence INTEGER PRIMARY KEY AUTOINCREMENT,
                event_id TEXT NOT NULL UNIQUE,
                aggregate_kind TEXT NOT NULL,
                stream_id TEXT NOT NULL,
                stream_version INTEGER NOT NULL,
                event_type TEXT NOT NULL,
                occurred_at TEXT NOT NULL,
                command_id TEXT,
                causation_event_id TEXT,
                correlation_id TEXT,
                actor_kind TEXT NOT NULL,
                payload_json TEXT NOT NULL,
                metadata_json TEXT NOT NULL,
                application_event_version INTEGER NOT NULL DEFAULT 2
            );
            CREATE TABLE orchestration_v2_projection_threads (
                thread_id TEXT PRIMARY KEY,
                project_id TEXT NOT NULL,
                title TEXT NOT NULL,
                default_provider TEXT NOT NULL,
                provider_instance_id TEXT,
                runtime_mode TEXT NOT NULL,
                interaction_mode TEXT NOT NULL,
                active_provider_thread_id TEXT,
                created_at TEXT NOT NULL,
                updated_at TEXT NOT NULL,
                archived_at TEXT,
                deleted_at TEXT,
                payload_json TEXT NOT NULL
            );
            CREATE TABLE orchestration_v2_projection_provider_threads (
                provider_thread_id TEXT PRIMARY KEY,
                thread_id TEXT,
                owner_node_id TEXT,
                provider TEXT NOT NULL,
                driver TEXT,
                provider_instance_id TEXT,
                provider_session_id TEXT,
                status TEXT NOT NULL,
                first_run_ordinal INTEGER,
                last_run_ordinal INTEGER,
                updated_at TEXT NOT NULL,
                payload_json TEXT NOT NULL
            );
            CREATE TABLE orchestration_v2_projection_messages (
                message_id TEXT PRIMARY KEY,
                thread_id TEXT NOT NULL,
                run_id TEXT,
                node_id TEXT,
                role TEXT NOT NULL,
                streaming INTEGER NOT NULL,
                created_at TEXT NOT NULL,
                updated_at TEXT NOT NULL,
                payload_json TEXT NOT NULL,
                search_text TEXT,
                cjk_bigrams TEXT
            );
            CREATE TABLE orchestration_v2_projection_turn_items (
                turn_item_id TEXT PRIMARY KEY,
                thread_id TEXT NOT NULL,
                run_id TEXT,
                node_id TEXT,
                provider_thread_id TEXT,
                provider_turn_id TEXT,
                parent_item_id TEXT,
                ordinal INTEGER NOT NULL,
                type TEXT NOT NULL,
                status TEXT NOT NULL,
                updated_at TEXT NOT NULL,
                payload_json TEXT NOT NULL,
                inline_work_output INTEGER NOT NULL DEFAULT 0
            );
            CREATE TABLE orchestration_v2_turn_item_positions (
                thread_id TEXT NOT NULL,
                turn_item_id TEXT NOT NULL,
                ordinal INTEGER NOT NULL,
                PRIMARY KEY (thread_id, turn_item_id)
            );
            CREATE TABLE provider_session_runtime (
                thread_id TEXT PRIMARY KEY,
                provider_name TEXT NOT NULL,
                provider_instance_id TEXT,
                adapter_key TEXT NOT NULL,
                runtime_mode TEXT NOT NULL,
                status TEXT NOT NULL,
                last_seen_at TEXT NOT NULL,
                resume_cursor_json TEXT,
                runtime_payload_json TEXT
            );
            "#,
        )
        .unwrap();
    }

    #[test]
    fn t3_to_kettu_migrates_pi_and_antigravity_and_supports_sync_and_rollback() {
        fs::create_dir_all("target").unwrap();
        let dir = tempfile::tempdir_in("target").unwrap();
        let roots = Roots::for_test(dir.path());

        // 1. 准备 Pi 会话文件 + T3 托管的 Antigravity 会话库与摘要行。
        let pi_sessions = roots.pi.join("sessions").join("--app--");
        fs::create_dir_all(&pi_sessions).unwrap();
        let pi_file = pi_sessions.join("2026-04-10_pi-uuid-99998888.jsonl");
        fs::write(&pi_file, "{\"type\":\"session\",\"id\":\"pi-uuid-99998888\"}\n").unwrap();

        let t3_ag_base = roots.antigravity.join("inst-1").join("antigravity-acp");
        fs::create_dir_all(t3_ag_base.join("conversations")).unwrap();
        fs::create_dir_all(t3_ag_base.join("brain").join("agy-conv-1")).unwrap();
        fs::write(t3_ag_base.join("conversations").join("agy-conv-1.db"), b"sqlite-conv-bytes").unwrap();
        fs::write(t3_ag_base.join("brain").join("agy-conv-1").join("plan.md"), b"# Plan").unwrap();
        let sum_con = Connection::open(t3_ag_base.join("conversation_summaries.db")).unwrap();
        sum_con
            .execute_batch(
                "create table conversation_summaries (conversation_id text primary key, parent_conversation_id text, title text);
                 insert into conversation_summaries values ('agy-conv-1', '', 'Agy 原生标题');",
            )
            .unwrap();
        drop(sum_con);

        // 2. 准备 T3 数据库。
        let con = Connection::open(&roots.t3_db).unwrap();
        setup_t3_v2_schema(&con);
        con.execute(
            "insert into projection_projects (project_id, title, has_custom_title, workspace_root, scripts_json, created_at, updated_at)
             values ('p1', 'Agent Sweep', 1, 'C:/repo/agent-sweep', '[]', '2026-04-10T10:00:00.000Z', '2026-04-10T11:00:00.000Z')",
            [],
        )
        .unwrap();
        for (tid, title, pt_id, driver, native_id) in [
            ("th-pi", "重构 Pi 适配器", "pt-pi", "pi", pi_file.to_string_lossy().into_owned()),
            ("th-ag", "实现 Antigravity 合并", "pt-ag", "antigravity", "agy-conv-1".to_owned()),
        ] {
            let t_payload = json!({
                "id": tid,
                "projectId": "p1",
                "title": title,
                "activeProviderThreadId": pt_id,
                "createdAt": "2026-04-10T10:00:00.000Z",
                "updatedAt": "2026-04-10T11:00:00.000Z",
            })
            .to_string();
            con.execute(
                "insert into orchestration_v2_projection_threads
                 values (?1, 'p1', ?2, ?3, ?3, 'full-access', 'default', ?4, '2026-04-10T10:00:00.000Z', '2026-04-10T11:00:00.000Z', null, null, ?5)",
                rusqlite::params![tid, title, driver, pt_id, t_payload],
            )
            .unwrap();
            let pt_payload = json!({
                "id": pt_id,
                "driver": driver,
                "nativeThreadRef": { "driver": driver, "nativeId": native_id },
            })
            .to_string();
            con.execute(
                "insert into orchestration_v2_projection_provider_threads
                 values (?1, ?2, null, ?3, ?3, ?3, null, 'idle', null, null, '2026-04-10T11:00:00.000Z', ?4)",
                rusqlite::params![pt_id, tid, driver, pt_payload],
            )
            .unwrap();
        }
        drop(con);

        // 3. 运行锁检查：当 Kettu 存在 running.lock 时必须拒绝写入。
        fs::create_dir_all(&roots.kettu_dir).unwrap();
        fs::write(roots.kettu_dir.join("running.lock"), b"1").unwrap();
        let plan_locked = discover(&roots, Direction::T3ToKettu).unwrap();
        assert!(plan_locked.target_running.is_some());
        assert!(execute(&roots, Direction::T3ToKettu, &plan_locked.candidates).is_err());
        fs::remove_file(roots.kettu_dir.join("running.lock")).unwrap();

        // 4. 执行迁移。
        let plan = discover(&roots, Direction::T3ToKettu).unwrap();
        assert_eq!(plan.candidates.len(), 2);
        let outcome = execute(&roots, Direction::T3ToKettu, &plan.candidates).unwrap();
        assert_eq!(outcome.migrated, 2);
        assert_eq!(outcome.antigravity_merged, 1);

        // 验证 Kettu 中的 Pi 会话已转换成裸 UUID，且 `~/.gemini/antigravity-acp` 已收到合并文件与摘要行。
        let loaded_kettu = kettu::load_dirs(std::slice::from_ref(&roots.kettu_dir)).unwrap();
        assert_eq!(loaded_kettu.projects.len(), 1);
        assert_eq!(loaded_kettu.sessions.len(), 2);
        let pi_sess = loaded_kettu.sessions.iter().find(|s| s.agent_id == "pi").unwrap();
        assert_eq!(pi_sess.acp_session_id, "pi-uuid-99998888");
        assert!(
            roots
                .antigravity_user
                .join("antigravity-acp/conversations/agy-conv-1.db")
                .is_file()
        );
        assert!(
            roots
                .antigravity_user
                .join("antigravity-acp/brain/agy-conv-1/plan.md")
                .is_file()
        );

        // 再次发现应全部处于 `UpToDate` 状态。
        let plan_after = discover(&roots, Direction::T3ToKettu).unwrap();
        assert!(plan_after.candidates.iter().all(|c| c.status == MigrateStatus::UpToDate));

        // 5. 测试跨工作台保护：此时若在 T3 中把 `th-pi` 标记为已删除，Sweep 绝不能删掉仍存活于 Kettu 的 Pi 文件！
        let con = Connection::open(&roots.t3_db).unwrap();
        con.execute(
            "update orchestration_v2_projection_threads set deleted_at = '2026-04-11T00:00:00.000Z' where thread_id = 'th-pi'",
            [],
        )
        .unwrap();
        drop(con);
        let sweep_plan = scan::build(&roots, true).unwrap();
        assert!(!sweep_plan.items.iter().any(|i| i.path == pi_file));

        // 6. 测试一键回滚：恢复后 Kettu 新创建的 sessions.json / projects.json 与合并的 agy-conv-1.db 均应回到迁移前状态。
        let backup_id = outcome.backup_id.unwrap();
        let backups = list_backups(&roots.backup_dir);
        assert_eq!(backups.len(), 1);
        let restored = restore_backup(&roots, &backup_id).unwrap();
        assert!(restored >= 3);
        assert!(!roots.kettu_dir.join("state/sessions.json").exists());
        assert!(
            !roots
                .antigravity_user
                .join("antigravity-acp/conversations/agy-conv-1.db")
                .exists()
        );
    }

    #[test]
    fn kettu_to_t3_migrates_sessions_with_history_and_incremental_sync() {
        fs::create_dir_all("target").unwrap();
        let dir = tempfile::tempdir_in("target").unwrap();
        let roots = Roots::for_test(dir.path());

        // 1. 初始化空的 T3 V2 数据库。
        let con = Connection::open(&roots.t3_db).unwrap();
        setup_t3_v2_schema(&con);
        drop(con);

        // 2. 准备 Kettu 会话（含 OpenCode 会话 + Pi UUID 会话 + threads.db 对话条目）。
        let pi_sessions = roots.pi.join("sessions").join("--demo--");
        fs::create_dir_all(&pi_sessions).unwrap();
        let pi_file = pi_sessions.join("2026-04-12_pi-kettu-uuid-1111.jsonl");
        fs::write(&pi_file, "{\"type\":\"session\",\"id\":\"pi-kettu-uuid-1111\"}\n").unwrap();

        fs::create_dir_all(roots.kettu_dir.join("state")).unwrap();
        fs::write(
            roots.kettu_dir.join("state/projects.json"),
            json!({
                "version": 1,
                "projects": [
                    { "path": "C:/repo/demo", "name": "Demo Project", "addedAt": 1700000000000i64, "lastOpenedAt": 1700000050000i64 }
                ]
            })
            .to_string(),
        )
        .unwrap();
        fs::write(
            roots.kettu_dir.join("state/sessions.json"),
            json!({
                "version": 1,
                "sessions": [
                    {
                        "id": "ks-oc",
                        "agentId": "opencode",
                        "acpSessionId": "oc-session-42",
                        "projectPath": "C:/repo/demo",
                        "title": "接入 OpenCode",
                        "createdAt": 1700000000000i64,
                        "updatedAt": 1700000050000i64,
                        "parentId": null,
                        "origin": "user"
                    },
                    {
                        "id": "ks-pi",
                        "agentId": "pi",
                        "acpSessionId": "pi-kettu-uuid-1111",
                        "projectPath": "C:/repo/demo",
                        "title": "Pi 跨工具迁移",
                        "createdAt": 1700000000000i64,
                        "updatedAt": 1700000060000i64,
                        "parentId": null,
                        "origin": "user"
                    }
                ]
            })
            .to_string(),
        )
        .unwrap();
        let tdb = Connection::open(roots.kettu_dir.join("state/threads.db")).unwrap();
        tdb.execute_batch(
            "create table entries (session_id text, pos integer, entry_json text);
             insert into entries values
                 ('ks-oc', 1, '{\"kind\":\"user\",\"content\":[{\"type\":\"text\",\"text\":\"你好 OpenCode\"}],\"at\":1700000001000}'),
                 ('ks-oc', 2, '{\"kind\":\"agent\",\"markdown\":\"你好！已完成配置。\",\"at\":1700000002000}');",
        )
        .unwrap();
        drop(tdb);

        // 3. 发现并执行 Kettu -> T3 迁移。
        let plan = discover(&roots, Direction::KettuToT3).unwrap();
        assert_eq!(plan.candidates.len(), 2);
        let candidate = plan.candidates.iter().find(|c| c.agent == Agent::OpenCode).unwrap();
        let preview = preview_turns(&roots, candidate).unwrap();
        assert_eq!(preview.iter().map(|turn| turn.text.as_str()).collect::<Vec<_>>(),
            ["你好 OpenCode", "你好！已完成配置。"]);
        let outcome = execute(&roots, Direction::KettuToT3, &plan.candidates).unwrap();
        assert_eq!(outcome.migrated, 2);

        // 验证 T3 中已生成合法的线程、Pi 完整路径 `nativeId` 以及 2 条导入历史消息。
        let loaded_t3 = t3::load(&roots.t3_db).unwrap();
        assert_eq!(loaded_t3.projects.len(), 1);
        assert_eq!(loaded_t3.threads.len(), 2);
        let pi_native = loaded_t3.natives.iter().find(|n| n.driver == "pi").unwrap();
        assert_eq!(PathBuf::from(&pi_native.native_id), pi_file);

        let check = Connection::open(&roots.t3_db).unwrap();
        let msg_count: i64 = check
            .query_row(
                "select count(*) from orchestration_v2_projection_messages where thread_id = 'import:opencode:oc-session-42'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(msg_count, 2);
        drop(check);

        // 4. 在 Kettu 中修改标题并归档，测试增量同步到 T3。
        fs::write(
            roots.kettu_dir.join("state/sessions.json"),
            json!({
                "version": 1,
                "sessions": [
                    {
                        "id": "ks-oc",
                        "agentId": "opencode",
                        "acpSessionId": "oc-session-42",
                        "projectPath": "C:/repo/demo",
                        "title": "接入 OpenCode（已归档）",
                        "createdAt": 1700000000000i64,
                        "updatedAt": 1700000999000i64,
                        "archivedAt": 1700000999000i64,
                        "parentId": null,
                        "origin": "user"
                    }
                ]
            })
            .to_string(),
        )
        .unwrap();
        let sync_plan = discover(&roots, Direction::KettuToT3).unwrap();
        assert_eq!(sync_plan.candidates.len(), 1);
        assert_eq!(sync_plan.candidates[0].status, MigrateStatus::SyncUpdate);
        let sync_out = execute(&roots, Direction::KettuToT3, &sync_plan.candidates).unwrap();
        assert_eq!(sync_out.synced, 1);

        let updated_t3 = t3::load(&roots.t3_db).unwrap();
        let oc_thread = updated_t3
            .threads
            .iter()
            .find(|t| t.id == "import:opencode:oc-session-42")
            .unwrap();
        assert_eq!(oc_thread.title.as_deref(), Some("接入 OpenCode（已归档）"));
        assert!(oc_thread.archived_at.is_some());
    }
}
