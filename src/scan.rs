//! 扫描各个智能体的数据目录，列出待清理的记录。扫描只读取，不改动任何文件。

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{self, File};
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::time::Duration;

use rusqlite::{Connection, OpenFlags};
use serde_json::Value;

use crate::{kettu, pb, t3};

/// 支持的工作台宿主。
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Debug)]
pub enum Workbench {
    T3,
    Kettu,
}

impl Workbench {
    pub fn name(self) -> &'static str {
        match self {
            Workbench::T3 => "T3 Code",
            Workbench::Kettu => "Kettu",
        }
    }
}

/// 扫描目标工作台范围（注意：无论选哪个范围，存活保护始终跨本机所有已安装工作台共同生效）。
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
#[allow(dead_code)] // T3 / Kettu 单工作台筛选暂未在界面暴露。
pub enum WorkbenchScope {
    #[default]
    All,
    T3,
    Kettu,
}

impl WorkbenchScope {
    pub fn includes(self, wb: Workbench) -> bool {
        match self {
            WorkbenchScope::All => true,
            WorkbenchScope::T3 => wb == Workbench::T3,
            WorkbenchScope::Kettu => wb == Workbench::Kettu,
        }
    }
}

/// 支持的智能体。
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Debug)]
pub enum Agent {
    Claude,
    Codex,
    Pi,
    Antigravity,
    OpenCode,
}

impl Agent {
    pub const ALL: [Agent; 5] = [
        Agent::Claude,
        Agent::Codex,
        Agent::Pi,
        Agent::Antigravity,
        Agent::OpenCode,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Agent::Claude => "Claude",
            Agent::Codex => "Codex",
            Agent::Pi => "Pi",
            Agent::Antigravity => "Antigravity",
            Agent::OpenCode => "OpenCode",
        }
    }

    /// 从 T3 的 `driver` 名称映射到智能体。
    pub fn from_t3_driver(driver: &str) -> Option<Agent> {
        match driver {
            "claudeAgent" => Some(Agent::Claude),
            "codex" => Some(Agent::Codex),
            "pi" => Some(Agent::Pi),
            "antigravity" => Some(Agent::Antigravity),
            "opencode" => Some(Agent::OpenCode),
            _ => None,
        }
    }

    /// 从 Kettu 的 `agentId`（可带 `~<slug>` 多账号后缀）映射到智能体。
    pub fn from_kettu_agent(agent_id: &str) -> Option<Agent> {
        match kettu::harness_of(agent_id) {
            "claude-code" => Some(Agent::Claude),
            "codex" => Some(Agent::Codex),
            "pi" => Some(Agent::Pi),
            "antigravity" => Some(Agent::Antigravity),
            "opencode" => Some(Agent::OpenCode),
            _ => None,
        }
    }

    /// 对应的 T3 `driver` 名称。
    pub fn t3_driver(self) -> &'static str {
        match self {
            Agent::Claude => "claudeAgent",
            Agent::Codex => "codex",
            Agent::Pi => "pi",
            Agent::Antigravity => "antigravity",
            Agent::OpenCode => "opencode",
        }
    }

    /// 对应的 Kettu 默认 `harnessId` / `agentId`。
    pub fn kettu_harness(self) -> &'static str {
        match self {
            Agent::Claude => "claude-code",
            Agent::Codex => "codex",
            Agent::Pi => "pi",
            Agent::Antigravity => "antigravity",
            Agent::OpenCode => "opencode",
        }
    }
}

/// 对一条记录执行的处理。
#[derive(Clone, Debug)]
pub enum Action {
    /// 永久删除整个文件或目录。
    Delete,
    /// 删除 jsonl 文件中某个字段的值在 `ids` 里的行。
    JsonlLines { key: &'static str, ids: Vec<String> },
    /// 删除 sqlite 表中某些列的值在 `ids` 里的行。
    SqliteRows { table: String, cols: Vec<String>, ids: Vec<String> },
    /// 删除 protobuf 摘要文件中属于 `ids` 中会话的记录。
    Jetbox { ids: Vec<String> },
}

/// 一条待清理的记录。
#[derive(Clone, Debug)]
pub struct Item {
    pub agent: Agent,
    pub kind: &'static str,
    /// 文件、目录，或要改写的文件的路径。
    pub path: PathBuf,
    /// 所属智能体的数据目录，用于限制清理范围。
    pub root: PathBuf,
    pub action: Action,
    /// 在这项记录中实际匹配的原生会话。
    pub native_ids: Vec<String>,
    pub size: u64,
    /// 按行（条）计数的记录数量。
    pub lines: usize,
}

impl Item {
    fn deleted(agent: Agent, kind: &'static str, path: PathBuf, root: &Path, native_ids: Vec<String>) -> Item {
        let size = path_size(&path);
        Item { agent, kind, path, root: root.to_path_buf(), action: Action::Delete, native_ids, size, lines: 0 }
    }

    fn counted(agent: Agent, kind: &'static str, path: PathBuf, root: &Path, action: Action, matches: Matches) -> Item {
        Item { agent, kind, path, root: root.to_path_buf(), action, native_ids: matches.ids.into_iter().collect(), size: 0, lines: matches.lines }
    }

    /// 用于分组和界面上区分的键。
    pub fn group(&self) -> (Agent, &'static str) {
        (self.agent, self.kind)
    }
}

/// 各个数据目录的位置。
#[derive(Clone, Debug)]
pub struct Roots {
    pub t3_db: PathBuf,
    pub kettu_dir: PathBuf,
    pub kettu_daemon_dir: Option<PathBuf>,
    pub claude: PathBuf,
    pub codex: PathBuf,
    pub pi: PathBuf,
    /// T3 托管的 Antigravity 数据目录。
    pub antigravity: PathBuf,
    /// 未托管时 Antigravity CLI 自己的数据目录，即 `~/.gemini`。
    pub antigravity_user: PathBuf,
    /// OpenCode 数据目录（默认 `~/.local/share/opencode`）。
    pub opencode: PathBuf,
    /// 迁移与同步写入前的自动快照备份目录。
    pub backup_dir: PathBuf,
    /// 扫描目标工作台范围。
    pub scope: WorkbenchScope,
    /// 是否由命令行显式指定了路径。
    pub t3_explicit: bool,
    pub kettu_explicit: bool,
}

impl Roots {
    /// 这台机器上默认的位置。
    pub fn standard() -> Result<Roots, String> {
        let home = std::env::home_dir().ok_or("找不到用户目录")?;
        let opencode = default_opencode_dir(&home);
        let backup_dir = default_backup_dir(&home);
        Ok(Roots {
            t3_db: home.join(".t3").join("userdata").join("statev2.sqlite"),
            kettu_dir: kettu::default_desktop_dir(&home),
            kettu_daemon_dir: kettu::default_daemon_dir(&home),
            claude: home.join(".claude"),
            codex: home.join(".codex"),
            pi: home.join(".pi").join("agent"),
            antigravity: home.join(".t3").join("userdata").join("providers").join("antigravity"),
            antigravity_user: home.join(".gemini"),
            opencode,
            backup_dir,
            scope: WorkbenchScope::All,
            t3_explicit: false,
            kettu_explicit: false,
        })
    }

    /// 供测试使用的隔离目录配置。
    #[cfg(test)]
    pub fn for_test(base: &Path) -> Roots {
        Roots {
            t3_db: base.join("statev2.sqlite"),
            kettu_dir: base.join("kettu"),
            kettu_daemon_dir: None,
            claude: base.join("claude"),
            codex: base.join("codex"),
            pi: base.join("pi"),
            antigravity: base.join("antigravity"),
            antigravity_user: base.join("gemini"),
            opencode: base.join("opencode"),
            backup_dir: base.join("backups"),
            scope: WorkbenchScope::All,
            t3_explicit: false,
            kettu_explicit: false,
        }
    }

    /// 所有候选的 Kettu 数据目录（去重后）。
    pub fn kettu_dirs(&self) -> Vec<PathBuf> {
        let mut list = vec![self.kettu_dir.clone()];
        if let Some(daemon) = &self.kettu_daemon_dir
            && !self.kettu_explicit
        {
            list.push(daemon.clone());
        }
        dedup_paths(list)
    }
}

pub fn default_backup_dir(home: &Path) -> PathBuf {
    if cfg!(windows)
        && let Some(local) = std::env::var_os("LOCALAPPDATA").filter(|v| !v.is_empty())
    {
        return PathBuf::from(local).join("agent-sweep").join("backups");
    }
    if cfg!(target_os = "macos") {
        return home
            .join("Library")
            .join("Application Support")
            .join("agent-sweep")
            .join("backups");
    }
    if let Some(xdg) = std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
    {
        return xdg.join("agent-sweep").join("backups");
    }
    home.join(".local").join("share").join("agent-sweep").join("backups")
}

pub fn default_opencode_dir(home: &Path) -> PathBuf {
    if let Some(db_env) = std::env::var_os("OPENCODE_DB").filter(|v| !v.is_empty()) {
        let db_path = PathBuf::from(db_env);
        if db_path.is_absolute()
            && let Some(parent) = db_path.parent()
        {
            return parent.to_path_buf();
        }
    }
    if let Some(xdg) = std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
    {
        return xdg.join("opencode");
    }
    home.join(".local").join("share").join("opencode")
}

/// 一次扫描的结果。
#[derive(Debug)]
pub struct Plan {
    /// 本次纳入扫描范围并实际存在的工作台。
    #[allow(dead_code)]
    pub workbenches: Vec<Workbench>,
    /// 本机已检测到的全部工作台（用于界面提示与跨工作台保护展示）。
    #[allow(dead_code)]
    pub detected_workbenches: Vec<Workbench>,
    /// 已删除会话总数（按当前 `scope` 汇总）。
    pub deleted: usize,
    /// T3 中已删除的会话数。
    #[allow(dead_code)]
    pub t3_deleted: usize,
    /// Kettu 中已删除的会话数（含历史删除的会话与孤立任务）。
    #[allow(dead_code)]
    pub kettu_deleted: usize,
    /// 其父会话已删除、自身在工作台中仍未删除的子会话数。
    pub orphans: usize,
    /// 是否把孤儿子会话计入。
    pub with_orphans: bool,
    /// 本工具不支持的智能体的原生会话数。
    pub unsupported: usize,
    /// 跳过某些记录的原因。
    pub notes: Vec<String>,
    pub items: Vec<Item>,
    /// 工作台会话键 -> 工作台里的标题。
    pub titles: BTreeMap<String, Option<String>>,
    /// 原生会话在各智能体里的标题，预览时优先显示这些。
    pub native_titles: BTreeMap<Agent, BTreeMap<String, String>>,
    pub native_threads: BTreeMap<Agent, IdMap>,
}

/// 原生会话 ID -> 使用它的工作台会话键。
pub type IdMap = BTreeMap<String, HashSet<String>>;

#[derive(Default)]
struct Matches {
    lines: usize,
    ids: HashSet<String>,
}

pub(crate) fn dedup_paths(paths: impl IntoIterator<Item = PathBuf>) -> Vec<PathBuf> {
    let mut seen_raw = HashSet::new();
    let mut seen_canon = HashSet::new();
    let mut out = Vec::new();
    for path in paths {
        if path.as_os_str().is_empty() || !seen_raw.insert(path.clone()) {
            continue;
        }
        if let Ok(canon) = path.canonicalize()
            && !seen_canon.insert(canon)
        {
            continue;
        }
        out.push(path);
    }
    out
}

fn file_name(path: &Path) -> String {
    path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()
}

fn has_extension(path: &Path, extension: &str) -> bool {
    path.extension().is_some_and(|e| e.to_string_lossy() == extension)
}

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty() && haystack.windows(needle.len()).any(|window| window == needle)
}

/// 把一行文字截短，供标题显示。
fn shorten(line: &str, max: usize) -> String {
    let mut title: String = line.chars().take(max).collect();
    if line.chars().count() > max {
        title.push('…');
    }
    title
}

/// 取第一行非空文字作为标题。
pub(crate) fn clip(text: &str, max: usize) -> Option<String> {
    text.lines().map(str::trim).find(|line| !line.is_empty()).map(|line| shorten(line, max))
}

/// 去掉技能调用包装的说明文字，只留下用户真正输入的内容。
fn without_skill_bridge(text: &str) -> String {
    let (open, close) = ("<skill-bridge>", "</skill-bridge>");
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find(open) {
        out.push_str(&rest[..start]);
        let Some(end) = rest[start..].find(close) else { return out };
        rest = &rest[start + end + close.len()..];
    }
    out.push_str(rest);
    out
}

/// 用户输入的第一行文字，作为没有标题时的备选。
fn one_line(text: &str, max: usize) -> Option<String> {
    let text = without_skill_bridge(text);
    text.lines()
        .map(str::trim)
        .find(|line| !line.is_empty() && !line.starts_with('<'))
        .map(|line| shorten(line, max))
}

/// 一条消息里的纯文本。
fn message_text(value: &Value, max: usize) -> Option<String> {
    match &value["message"]["content"] {
        Value::String(text) => one_line(text, max),
        Value::Array(parts) => {
            let text: Vec<&str> = parts.iter().filter_map(|part| part["text"].as_str()).collect();
            one_line(&text.join("\n"), max)
        }
        _ => None,
    }
}

fn text_field(value: &Value, key: &str, max: usize) -> Option<String> {
    value.get(key).and_then(Value::as_str).and_then(|text| clip(text, max))
}

pub(crate) fn entries(dir: &Path) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = match fs::read_dir(dir) {
        Ok(list) => list.flatten().map(|e| e.path()).collect(),
        Err(_) => Vec::new(),
    };
    out.sort();
    out
}

/// 逐个访问目录下的文件，最多进入 `depth` 层子目录。
fn walk(dir: &Path, depth: u32, visit: &mut impl FnMut(&Path)) {
    for path in entries(dir) {
        if path.is_dir() {
            if depth > 0 {
                walk(&path, depth - 1, visit);
            }
        } else {
            visit(&path);
        }
    }
}

/// 文件的大小，或目录内全部文件的大小。
pub fn path_size(path: &Path) -> u64 {
    if path.is_file() {
        return fs::metadata(path).map(|m| m.len()).unwrap_or(0);
    }
    let mut total = 0;
    walk_unsorted(path, &mut |f| total += fs::metadata(f).map(|m| m.len()).unwrap_or(0));
    total
}

fn walk_unsorted(dir: &Path, visit: &mut impl FnMut(&Path)) {
    let Ok(list) = fs::read_dir(dir) else { return };
    for entry in list.flatten() {
        let path = entry.path();
        if path.is_dir() {
            walk_unsorted(&path, visit);
        } else {
            visit(&path);
        }
    }
}

/// 把本地路径编码成 SQLite 可识别的 URI（只保留安全字符，其余字节做百分比编码）。
fn sqlite_file_uri(path: &Path, query: &str) -> String {
    let raw = path.to_string_lossy();
    let stripped = if let Some(rest) = raw.strip_prefix(r"\\?\UNC\") {
        format!("//{rest}")
    } else if let Some(rest) = raw.strip_prefix(r"\\?\") {
        rest.to_owned()
    } else {
        raw.into_owned()
    };
    let normalized = if cfg!(windows) {
        stripped.replace('\\', "/")
    } else {
        stripped
    };
    let mut encoded = String::with_capacity(normalized.len() + 16 + query.len());
    encoded.push_str("file:");
    for byte in normalized.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' | b'/' | b':' => {
                encoded.push(byte as char);
            }
            _ => {
                const HEX: &[u8; 16] = b"0123456789ABCDEF";
                encoded.push('%');
                encoded.push(HEX[(byte >> 4) as usize] as char);
                encoded.push(HEX[(byte & 0x0F) as usize] as char);
            }
        }
    }
    if !query.is_empty() {
        encoded.push('?');
        encoded.push_str(query);
    }
    encoded
}

/// 只读打开智能体的数据库，并且不在它旁边创建任何文件。
pub(crate) fn open_immutable(path: &Path) -> rusqlite::Result<Connection> {
    let uri = sqlite_file_uri(path, "immutable=1");
    Connection::open_with_flags(uri, OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_URI)
}

/// 打开数据库并读出它的表。优先用只读连接。
pub(crate) fn open_readable(path: &Path) -> rusqlite::Result<Connection> {
    let try_open = |flags| -> rusqlite::Result<Connection> {
        let con = Connection::open_with_flags(path, flags)?;
        con.busy_timeout(Duration::from_secs(5))?;
        table_names(&con)?;
        Ok(con)
    };
    match try_open(OpenFlags::SQLITE_OPEN_READ_ONLY) {
        Ok(con) => Ok(con),
        Err(_) => try_open(OpenFlags::SQLITE_OPEN_READ_WRITE),
    }
}

pub(crate) fn quote_ident(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

pub(crate) fn table_names(con: &Connection) -> rusqlite::Result<Vec<String>> {
    let mut stmt = con.prepare("select name from sqlite_master where type='table'")?;
    let names = stmt.query_map([], |row| row.get::<_, String>(0))?;
    names.collect()
}

pub(crate) fn column_names(con: &Connection, table: &str) -> rusqlite::Result<Vec<String>> {
    let mut stmt = con.prepare(&format!("pragma table_info({})", quote_ident(table)))?;
    let names = stmt.query_map([], |row| row.get::<_, String>(1))?;
    names.collect()
}

/// 名称里带有 thread、session 或名为 id 的列，用来查找引用了某个会话的行。
fn ref_columns(con: &Connection, table: &str) -> rusqlite::Result<Vec<String>> {
    Ok(column_names(con, table)?
        .into_iter()
        .filter(|c| {
            let lower = c.to_ascii_lowercase();
            lower.contains("thread") || lower.contains("session") || c == "id"
        })
        .collect())
}

pub(crate) fn where_in(cols: &[String], ids: &[String]) -> (String, Vec<String>) {
    let marks = vec!["?"; ids.len()].join(",");
    let sql = cols
        .iter()
        .map(|c| format!("{} in ({marks})", quote_ident(c)))
        .collect::<Vec<_>>()
        .join(" or ");
    let params: Vec<String> = cols.iter().flat_map(|_| ids.iter().cloned()).collect();
    (sql, params)
}

fn matching_rows(con: &Connection, table: &str, cols: &[String], ids: &[String]) -> rusqlite::Result<Matches> {
    let mut matches = Matches::default();
    let columns = cols.iter().map(|col| quote_ident(col)).collect::<Vec<_>>().join(", ");
    let table_sql = quote_ident(table);
    let known: HashSet<&str> = ids.iter().map(String::as_str).collect();
    for chunk in ids.chunks(400) {
        let (sql, params) = where_in(cols, chunk);
        let mut stmt = con.prepare(&format!("select {columns} from {table_sql} where {sql}"))?;
        let mut rows = stmt.query(rusqlite::params_from_iter(params))?;
        while let Some(row) = rows.next()? {
            matches.lines += 1;
            for col in 0..cols.len() {
                if let Ok(id) = row.get_ref(col)?.as_str()
                    && known.contains(id)
                {
                    matches.ids.insert(id.to_owned());
                }
            }
        }
    }
    Ok(matches)
}

/// 执行返回两列文字的查询。
fn pairs(con: &Connection, sql: &str) -> rusqlite::Result<Vec<(String, String)>> {
    let mut stmt = con.prepare(sql)?;
    let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
    rows.collect()
}

fn jsonl_matches(path: &Path, key: &str, ids: &IdMap) -> Matches {
    let mut matches = Matches::default();
    let Ok(file) = File::open(path) else { return matches };
    for line in BufReader::new(file).split(b'\n') {
        let Ok(line) = line else { break };
        let Ok(value) = serde_json::from_slice::<Value>(&line) else { continue };
        if let Some(id) = value.get(key).and_then(Value::as_str).filter(|id| ids.contains_key(*id)) {
            matches.lines += 1;
            matches.ids.insert(id.to_owned());
        }
    }
    matches
}

/// 沿 `parent -> children` 将受保护会话向下传递给其所有后代，防止误删存活会话派生的子智能体。
fn propagate_protected(children: &HashMap<String, Vec<String>>, protected: &mut HashSet<String>) {
    let mut frontier: Vec<String> = protected.iter().cloned().collect();
    while let Some(parent) = frontier.pop() {
        for child in children.get(&parent).into_iter().flatten() {
            if protected.insert(child.clone()) {
                frontier.push(child.clone());
            }
        }
    }
}

#[derive(Clone)]
struct Candidate {
    owner_thread: String,
    agent_or_driver: String,
    agent: Option<Agent>,
    native_id: String,
}

/// Pi 会话在 T3 中记为完整 `.jsonl` 文件路径，而在 Kettu 中记为裸会话 UUID。
/// `PiIndex` 统一建立 `UUID <-> 文件路径` 双向索引，保证跨工作台保护、扫描与迁移都能精确对齐。
#[derive(Default)]
pub(crate) struct PiIndex {
    pub uuid_to_files: HashMap<String, Vec<(PathBuf, PathBuf)>>, // uuid -> [(file_path, root)]
    pub path_to_uuid: HashMap<String, String>,                   // normalized_path -> uuid
}

pub(crate) fn normalize_path_key(path: &Path) -> String {
    let raw = path
        .canonicalize()
        .unwrap_or_else(|_| path.to_path_buf())
        .to_string_lossy()
        .into_owned();
    if cfg!(windows) {
        raw.replace('/', "\\").to_ascii_lowercase()
    } else {
        raw
    }
}

impl PiIndex {
    pub fn scan(pi_roots: &[PathBuf]) -> PiIndex {
        let mut idx = PiIndex::default();
        for root in pi_roots {
            let mut register_file = |file: &Path| {
                if !has_extension(file, "jsonl") || !file.is_file() {
                    return;
                }
                let uuid = pi_file_uuid(file);
                if let Some(id) = uuid {
                    let key = normalize_path_key(file);
                    idx.path_to_uuid.insert(key, id.clone());
                    let list = idx.uuid_to_files.entry(id).or_default();
                    if !list.iter().any(|(existing, _)| existing == file) {
                        list.push((file.to_path_buf(), root.clone()));
                    }
                }
            };
            walk(&root.join("sessions"), 4, &mut |path| register_file(path));
            // 兼容自定义 sessionDir 直接放 `.jsonl` 的场景。
            for entry in entries(root) {
                if entry.is_file() {
                    register_file(&entry);
                }
            }
            // 兼容 `~/.pi/pi-acp/session-map.json`。
            if let Some(parent) = root.parent() {
                let map_file = parent.join("pi-acp").join("session-map.json");
                if map_file.is_file()
                    && let Ok(raw) = fs::read_to_string(&map_file)
                    && let Ok(Value::Object(map)) = serde_json::from_str::<Value>(&raw)
                {
                    for (uuid, val) in map {
                        if let Some(p) = val.as_str().map(PathBuf::from)
                            && p.is_file()
                            && p.starts_with(root)
                        {
                            let key = normalize_path_key(&p);
                            idx.path_to_uuid.entry(key).or_insert_with(|| uuid.clone());
                            let list = idx.uuid_to_files.entry(uuid).or_default();
                            if !list.iter().any(|(existing, _)| existing == &p) {
                                list.push((p, root.clone()));
                            }
                        }
                    }
                }
            }
        }
        idx
    }

    /// 把任意 Pi 会话标识（完整路径或裸 UUID）展开成所有等价键（原值 + 规范路径键 + UUID + 关联文件路径）。
    pub fn aliases(&self, raw: &str) -> Vec<String> {
        let mut out = vec![raw.to_owned()];
        let as_path = Path::new(raw);
        let looks_like_path = raw.contains('/') || raw.contains('\\') || raw.ends_with(".jsonl");
        if looks_like_path {
            let key = normalize_path_key(as_path);
            if !out.contains(&key) {
                out.push(key.clone());
            }
            if let Some(uuid) = self.path_to_uuid.get(&key).cloned().or_else(|| pi_uuid_from_path_or_file(as_path)) {
                if !out.contains(&uuid) {
                    out.push(uuid.clone());
                }
                if let Some(files) = self.uuid_to_files.get(&uuid) {
                    for (f, _) in files {
                        let s = f.to_string_lossy().into_owned();
                        if !out.contains(&s) {
                            out.push(s);
                        }
                        let fk = normalize_path_key(f);
                        if !out.contains(&fk) {
                            out.push(fk);
                        }
                    }
                }
            }
        } else if let Some(files) = self.uuid_to_files.get(raw) {
            for (f, _) in files {
                let s = f.to_string_lossy().into_owned();
                if !out.contains(&s) {
                    out.push(s);
                }
                let fk = normalize_path_key(f);
                if !out.contains(&fk) {
                    out.push(fk);
                }
            }
        }
        out
    }
}

pub(crate) fn pi_file_uuid(path: &Path) -> Option<String> {
    if let Ok(file) = File::open(path) {
        let mut reader = BufReader::new(file);
        let mut head = Vec::new();
        if reader.read_until(b'\n', &mut head).is_ok()
            && let Ok(val) = serde_json::from_slice::<Value>(&head)
            && let Some(id) = val.get("id").and_then(Value::as_str).filter(|s| !s.is_empty())
        {
            return Some(id.to_owned());
        }
    }
    pi_uuid_from_filename(path)
}

pub(crate) fn pi_uuid_from_filename(path: &Path) -> Option<String> {
    let stem = path.file_stem()?.to_str()?;
    let candidate = stem.rsplit_once('_').map(|(_, tail)| tail).unwrap_or(stem);
    (candidate.len() >= 8).then(|| candidate.to_owned())
}

fn pi_uuid_from_path_or_file(path: &Path) -> Option<String> {
    if path.is_file() {
        pi_file_uuid(path)
    } else {
        pi_uuid_from_filename(path)
    }
}

/// 扫描并生成清理清单。
pub fn build(roots: &Roots, include_orphans: bool) -> Result<Plan, String> {
    let t3_present = roots.t3_db.is_file();
    if roots.t3_explicit && !t3_present {
        return Err(format!("找不到 T3 数据库：{}", roots.t3_db.display()));
    }
    let kettu_dirs: Vec<PathBuf> = roots
        .kettu_dirs()
        .into_iter()
        .filter(|d| kettu::is_present(d))
        .collect();
    let kettu_present = !kettu_dirs.is_empty();
    if roots.kettu_explicit && !kettu::is_present(&roots.kettu_dir) {
        return Err(format!("找不到 Kettu 数据目录：{}", roots.kettu_dir.display()));
    }
    match roots.scope {
        WorkbenchScope::T3 if !t3_present => {
            return Err(format!("找不到 T3 数据库：{}", roots.t3_db.display()));
        }
        WorkbenchScope::Kettu if !kettu_present => {
            return Err(format!("找不到 Kettu 数据目录：{}", roots.kettu_dir.display()));
        }
        WorkbenchScope::All if !t3_present && !kettu_present => {
            return Err(format!(
                "找不到 T3 数据库（{}）或 Kettu 数据目录（{}）",
                roots.t3_db.display(),
                roots.kettu_dir.display()
            ));
        }
        _ => {}
    }

    let mut detected_workbenches = Vec::new();
    if t3_present {
        detected_workbenches.push(Workbench::T3);
    }
    if kettu_present {
        detected_workbenches.push(Workbench::Kettu);
    }
    let workbenches: Vec<Workbench> = detected_workbenches
        .iter()
        .copied()
        .filter(|wb| roots.scope.includes(*wb))
        .collect();

    // 无论当前 scope 选了哪个工作台，只要本机存在另一个工作台，就一并只读加载以建立跨工作台存活保护集合。
    let t3_data = if t3_present { Some(t3::load(&roots.t3_db)?) } else { None };
    let kettu_data = if kettu_present {
        Some(kettu::load_dirs(&kettu_dirs)?)
    } else {
        None
    };

    // 合并默认智能体目录与 Kettu `settings.json` 中的多账号隔离目录。
    let extra_for = |agent: Agent| -> Vec<PathBuf> {
        kettu_data
            .as_ref()
            .and_then(|k| k.extra_roots.get(&agent))
            .cloned()
            .unwrap_or_default()
    };
    let claude_dirs = dedup_paths(std::iter::once(roots.claude.clone()).chain(extra_for(Agent::Claude)));
    let codex_dirs = dedup_paths(std::iter::once(roots.codex.clone()).chain(extra_for(Agent::Codex)));
    let pi_dirs = dedup_paths(std::iter::once(roots.pi.clone()).chain(extra_for(Agent::Pi)));
    let antigravity_dirs = dedup_paths(
        [roots.antigravity.clone(), roots.antigravity_user.clone()]
            .into_iter()
            .chain(extra_for(Agent::Antigravity)),
    );
    let mut opencode_raw = vec![roots.opencode.clone()];
    if cfg!(windows)
        && !roots.t3_explicit
        && !roots.kettu_explicit
        && let Some(local_appdata) = std::env::var_os("LOCALAPPDATA").filter(|v| !v.is_empty())
    {
        let win_oc = PathBuf::from(local_appdata).join("opencode");
        if win_oc.is_dir() {
            opencode_raw.push(win_oc);
        }
    }
    opencode_raw.extend(extra_for(Agent::OpenCode));
    let opencode_dirs = dedup_paths(opencode_raw);

    let pi_index = PiIndex::scan(&pi_dirs);

    let mut notes = Vec::new();
    if let Some(k) = &kettu_data {
        notes.extend(k.notes.iter().cloned());
    }

    let mut titles: BTreeMap<String, Option<String>> = BTreeMap::new();
    let mut alive_t3: HashMap<Agent, HashSet<String>> = HashMap::new();
    let mut alive_kettu: HashMap<Agent, HashSet<String>> = HashMap::new();
    let mut active_natives: HashMap<Agent, HashSet<String>> = HashMap::new();
    let mut candidates: Vec<Candidate> = Vec::new();

    let mut t3_deleted_count = 0usize;
    let mut t3_orphans_count = 0usize;
    let mut kettu_deleted_count = 0usize;
    let mut kettu_orphans_count = 0usize;

    let insert_set = |map: &mut HashMap<Agent, HashSet<String>>, agent: Agent, raw_id: &str| {
        let entry = map.entry(agent).or_default();
        if agent == Agent::Pi {
            for alias in pi_index.aliases(raw_id) {
                entry.insert(alias);
            }
        } else {
            entry.insert(raw_id.to_owned());
        }
    };

    // ---------- 1. 分析 T3 Code ----------
    if let Some(t3) = &t3_data {
        let deleted: HashSet<String> = t3.threads.iter().filter(|t| t.deleted).map(|t| t.id.clone()).collect();
        let mut orphan_ids: HashSet<String> = HashSet::new();
        let mut cascade = deleted.clone();
        loop {
            let mut added = false;
            for thread in &t3.threads {
                if thread.deleted || orphan_ids.contains(&thread.id) {
                    continue;
                }
                let under_deleted = |parent: &Option<String>| parent.as_ref().is_some_and(|p| cascade.contains(p));
                if under_deleted(&thread.parent) || under_deleted(&thread.root) {
                    orphan_ids.insert(thread.id.clone());
                    cascade.insert(thread.id.clone());
                    added = true;
                }
            }
            if !added {
                break;
            }
        }
        t3_deleted_count = deleted.len();
        t3_orphans_count = orphan_ids.len();

        let mut selected = deleted;
        if include_orphans {
            selected.extend(orphan_ids);
        }

        for native in &t3.natives {
            let Some(agent) = Agent::from_t3_driver(&native.driver) else {
                if roots.scope.includes(Workbench::T3) && selected.contains(&native.thread) {
                    candidates.push(Candidate {
                        owner_thread: native.thread.clone(),
                        agent_or_driver: native.driver.clone(),
                        agent: None,
                        native_id: native.native_id.clone(),
                    });
                }
                continue;
            };
            if native.status == "active" {
                insert_set(&mut active_natives, agent, &native.native_id);
            }
            if !selected.contains(&native.thread) {
                insert_set(&mut alive_t3, agent, &native.native_id);
            } else if roots.scope.includes(Workbench::T3) {
                candidates.push(Candidate {
                    owner_thread: native.thread.clone(),
                    agent_or_driver: native.driver.clone(),
                    agent: Some(agent),
                    native_id: native.native_id.clone(),
                });
            }
        }
        if roots.scope.includes(Workbench::T3) {
            for thread in &t3.threads {
                if selected.contains(&thread.id) {
                    titles.insert(thread.id.clone(), thread.title.clone());
                }
            }
        }
    }

    // ---------- 2. 分析 Kettu ----------
    if let Some(kettu) = &kettu_data {
        let live_ids: HashSet<&str> = kettu.sessions.iter().map(|s| s.id.as_str()).collect();
        let mut orphan_ids: HashSet<String> = HashSet::new();
        loop {
            let mut added = false;
            for session in &kettu.sessions {
                if orphan_ids.contains(&session.id) {
                    continue;
                }
                if let Some(parent) = &session.parent_id
                    && (!live_ids.contains(parent.as_str()) || orphan_ids.contains(parent))
                {
                    orphan_ids.insert(session.id.clone());
                    added = true;
                }
            }
            if !added {
                break;
            }
        }
        kettu_orphans_count = orphan_ids.len();

        // 标记 Kettu 运行中/预热中的原生会话。
        for raw_active in &kettu.active_natives {
            for agent in Agent::ALL {
                insert_set(&mut active_natives, agent, raw_active);
            }
        }

        // 记录仍存活在 Kettu 中的全部原生会话（包含 earlier 与 importInfo 关联会话）。
        for session in &kettu.sessions {
            let is_selected_orphan = include_orphans && orphan_ids.contains(&session.id);
            if is_selected_orphan {
                if roots.scope.includes(Workbench::Kettu) {
                    let owner = format!("kettu:{}", session.id);
                    titles.insert(owner.clone(), session.custom_title.clone().or_else(|| session.title.clone()));
                    if !session.acp_session_id.is_empty() {
                        candidates.push(Candidate {
                            owner_thread: owner.clone(),
                            agent_or_driver: session.agent_id.clone(),
                            agent: Agent::from_kettu_agent(&session.agent_id),
                            native_id: session.acp_session_id.clone(),
                        });
                    }
                    for (earlier_agent, earlier_id) in &session.earlier {
                        candidates.push(Candidate {
                            owner_thread: owner.clone(),
                            agent_or_driver: earlier_agent.clone(),
                            agent: Agent::from_kettu_agent(earlier_agent),
                            native_id: earlier_id.clone(),
                        });
                    }
                }
                continue;
            }

            if !session.acp_session_id.is_empty()
                && let Some(agent) = Agent::from_kettu_agent(&session.agent_id)
            {
                insert_set(&mut alive_kettu, agent, &session.acp_session_id);
            }
            for (earlier_agent, earlier_id) in &session.earlier {
                if let Some(agent) = Agent::from_kettu_agent(earlier_agent) {
                    insert_set(&mut alive_kettu, agent, earlier_id);
                }
            }
            if let Some((source_harness, source_sid)) = &session.import_source
                && let Some(agent) = Agent::from_kettu_agent(source_harness)
            {
                insert_set(&mut alive_kettu, agent, source_sid);
            }
        }

        // 预先将存活的 Antigravity 父会话保护向下传递给其所有子智能体，防止 `ob-sub:` 误命中存活父会话的子智能体。
        let agy_bases: Vec<PathBuf> = antigravity_dirs
            .iter()
            .flat_map(|r| antigravity_bases(r))
            .collect();
        let agy_children = antigravity_children(&agy_bases);
        if let Some(set) = alive_kettu.get_mut(&Agent::Antigravity) {
            propagate_protected(&agy_children, set);
        }
        if let Some(set) = alive_t3.get_mut(&Agent::Antigravity) {
            propagate_protected(&agy_children, set);
        }

        // 从 usage.db (`source = 'kettu'`) 提取已从 Kettu 删除的会话。
        let mut deleted_kettu_threads: HashSet<String> = HashSet::new();
        for rec in &kettu.recorded {
            if let Some(sid) = &rec.kettu_session_id
                && live_ids.contains(sid.as_str())
                && !(include_orphans && orphan_ids.contains(sid))
            {
                continue;
            }
            let agent = Agent::from_kettu_agent(&rec.agent_id);
            // 对 `ob-sub:` 子智能体行，若它已被存活父会话保护则静默跳过（本就不属于已删除会话）。
            if rec.is_subagent_row
                && let Some(a) = agent
                && (alive_kettu.get(&a).is_some_and(|s| s.contains(&rec.native_id))
                    || alive_t3.get(&a).is_some_and(|s| s.contains(&rec.native_id))
                    || active_natives.get(&a).is_some_and(|s| s.contains(&rec.native_id)))
            {
                continue;
            }
            deleted_kettu_threads.insert(rec.owner_key.clone());
            if roots.scope.includes(Workbench::Kettu) {
                titles.entry(rec.owner_key.clone()).or_insert(None);
                candidates.push(Candidate {
                    owner_thread: rec.owner_key.clone(),
                    agent_or_driver: rec.agent_id.clone(),
                    agent,
                    native_id: rec.native_id.clone(),
                });
            }
        }
        kettu_deleted_count = deleted_kettu_threads.len();
    }

    let deleted_total = (if roots.scope.includes(Workbench::T3) { t3_deleted_count } else { 0 })
        + (if roots.scope.includes(Workbench::Kettu) { kettu_deleted_count } else { 0 });
    let orphans_total = (if roots.scope.includes(Workbench::T3) { t3_orphans_count } else { 0 })
        + (if roots.scope.includes(Workbench::Kettu) { kettu_orphans_count } else { 0 });

    let mut plan = Plan {
        workbenches,
        detected_workbenches,
        deleted: deleted_total,
        t3_deleted: t3_deleted_count,
        kettu_deleted: kettu_deleted_count,
        orphans: orphans_total,
        with_orphans: include_orphans,
        unsupported: 0,
        notes,
        items: Vec::new(),
        titles,
        native_titles: BTreeMap::new(),
        native_threads: BTreeMap::new(),
    };

    let mut ids: BTreeMap<Agent, IdMap> = BTreeMap::new();
    let mut noted_skips: HashSet<(String, String)> = HashSet::new();
    for cand in candidates {
        let Some(agent) = cand.agent else {
            plan.unsupported += 1;
            continue;
        };
        let check_keys = if agent == Agent::Pi {
            pi_index.aliases(&cand.native_id)
        } else {
            vec![cand.native_id.clone()]
        };
        let in_t3 = alive_t3
            .get(&agent)
            .is_some_and(|set| check_keys.iter().any(|k| set.contains(k)));
        let in_kettu = alive_kettu
            .get(&agent)
            .is_some_and(|set| check_keys.iter().any(|k| set.contains(k)));
        let is_active = active_natives
            .get(&agent)
            .is_some_and(|set| check_keys.iter().any(|k| set.contains(k)));

        let short_id: String = cand.native_id.chars().take(50).collect();
        if in_t3 {
            if noted_skips.insert((cand.agent_or_driver.clone(), cand.native_id.clone())) {
                plan.notes
                    .push(format!("跳过 {} 会话 {short_id}：仍被未删除的 T3 会话使用", cand.agent_or_driver));
            }
        } else if in_kettu {
            if noted_skips.insert((cand.agent_or_driver.clone(), cand.native_id.clone())) {
                plan.notes
                    .push(format!("跳过 {} 会话 {short_id}：仍被未删除的 Kettu 会话使用", cand.agent_or_driver));
            }
        } else if is_active {
            if noted_skips.insert((cand.agent_or_driver.clone(), cand.native_id.clone())) {
                plan.notes
                    .push(format!("跳过 {} 会话 {short_id}：该智能体会话仍在运行", cand.agent_or_driver));
            }
        } else {
            ids.entry(agent)
                .or_default()
                .entry(cand.native_id)
                .or_default()
                .insert(cand.owner_thread);
        }
    }

    let protected_for = |agent: Agent| -> HashSet<String> {
        let mut set = HashSet::new();
        for map in [&alive_t3, &alive_kettu, &active_natives] {
            if let Some(items) = map.get(&agent) {
                set.extend(items.iter().cloned());
            }
        }
        set
    };

    let mut native_titles: BTreeMap<Agent, BTreeMap<String, String>> = BTreeMap::new();
    if let Some(map) = ids.get_mut(&Agent::Claude) {
        for dir in &claude_dirs {
            scan_claude(dir, map, native_titles.entry(Agent::Claude).or_default(), &mut plan.items);
        }
    }
    if let Some(map) = ids.get_mut(&Agent::Codex) {
        let protected = protected_for(Agent::Codex);
        for dir in &codex_dirs {
            scan_codex(
                dir,
                map,
                native_titles.entry(Agent::Codex).or_default(),
                &protected,
                &mut plan.items,
                &mut plan.notes,
            );
        }
    }
    if let Some(map) = ids.get_mut(&Agent::Pi) {
        let protected = protected_for(Agent::Pi);
        scan_pi_all(
            &pi_dirs,
            &pi_index,
            map,
            native_titles.entry(Agent::Pi).or_default(),
            &protected,
            &mut plan.items,
            &mut plan.notes,
        );
    }
    if let Some(map) = ids.get_mut(&Agent::Antigravity) {
        let protected = protected_for(Agent::Antigravity);
        let refs: Vec<&Path> = antigravity_dirs.iter().map(PathBuf::as_path).collect();
        scan_antigravity(
            &refs,
            map,
            native_titles.entry(Agent::Antigravity).or_default(),
            &protected,
            &mut plan.items,
            &mut plan.notes,
        );
    }
    if let Some(map) = ids.get_mut(&Agent::OpenCode) {
        let protected = protected_for(Agent::OpenCode);
        scan_opencode(
            &opencode_dirs,
            map,
            native_titles.entry(Agent::OpenCode).or_default(),
            &protected,
            &mut plan.items,
            &mut plan.notes,
        );
    }
    plan.native_threads = ids;
    plan.native_titles = native_titles;
    Ok(plan)
}

// ---------- Claude ----------

/// 从会话转录里读 Claude 自己记的标题：自定义标题、智能体名称，最后才是第一句用户输入。
pub(crate) fn claude_title(path: &Path) -> Option<String> {
    let file = File::open(path).ok()?;
    let (mut custom, mut agent, mut summary, mut user) = (None, None, None, None);
    for line in BufReader::new(file).split(b'\n') {
        let Ok(line) = line else { break };
        let interesting = ["custom-title", "agent-name", "\"summary\""]
            .iter()
            .any(|needle| contains(&line, needle.as_bytes()))
            || (contains(&line, b"\"type\"") && contains(&line, b"\"user\""));
        if !interesting {
            continue;
        }
        let Ok(value) = serde_json::from_slice::<Value>(&line) else { continue };
        match value["type"].as_str() {
            Some("custom-title") => {
                if let Some(title) = text_field(&value, "customTitle", 80) {
                    custom = Some(title);
                }
            }
            Some("agent-name") => agent = agent.or_else(|| text_field(&value, "agentName", 80)),
            Some("summary") => summary = summary.or_else(|| text_field(&value, "summary", 80)),
            Some("user") => user = user.or_else(|| message_text(&value, 60)),
            _ => {}
        }
    }
    custom.or(agent).or(summary).or(user)
}

fn claude_titles(project_dirs: &[PathBuf], ids: &IdMap, titles: &mut BTreeMap<String, String>) {
    for id in ids.keys() {
        let Some(path) = project_dirs
            .iter()
            .map(|project| project.join(format!("{id}.jsonl")))
            .find(|path| path.is_file())
        else {
            continue;
        };
        if let Some(title) = claude_title(&path) {
            titles.entry(id.clone()).or_insert(title);
        }
    }
}

fn scan_claude(root: &Path, ids: &IdMap, titles: &mut BTreeMap<String, String>, items: &mut Vec<Item>) {
    let projects = root.join("projects");
    let project_dirs = entries(&projects);
    claude_titles(&project_dirs, ids, titles);
    let mut session_dirs: Vec<PathBuf> = Vec::new();
    for project in &project_dirs {
        for dir in entries(project) {
            let id = file_name(&dir);
            if dir.is_dir() && ids.contains_key(&id) {
                session_dirs.push(dir.clone());
                items.push(Item::deleted(Agent::Claude, "子智能体转录目录", dir, root, vec![id]));
            }
        }
    }
    walk(&projects, 4, &mut |path| {
        let name = file_name(path);
        let Some(id) = ids.keys().find(|id| name.contains(id.as_str())) else { return };
        if session_dirs.iter().any(|dir| path.starts_with(dir)) || !has_extension(path, "jsonl") {
            return;
        }
        let kind = if path.file_stem().is_some_and(|stem| stem == id.as_str()) { "会话转录" } else { "子智能体转录" };
        items.push(Item::deleted(Agent::Claude, kind, path.to_path_buf(), root, vec![id.clone()]));
    });

    for (sub, kind) in [("session-env", "session-env 目录"), ("file-history", "file-history 目录"), ("tasks", "tasks 目录")] {
        for id in ids.keys() {
            let path = root.join(sub).join(id);
            if path.exists() {
                items.push(Item::deleted(Agent::Claude, kind, path, root, vec![id.clone()]));
            }
        }
    }
    for id in ids.keys() {
        let path = root.join("debug").join(format!("{id}.txt"));
        if path.is_file() {
            items.push(Item::deleted(Agent::Claude, "debug 日志", path, root, vec![id.clone()]));
        }
    }
    for path in entries(&root.join("todos")) {
        let name = file_name(&path);
        let matched: Vec<_> = ids.keys()
            .filter(|id| name == format!("{id}.json") || name.starts_with(&format!("{id}-agent-")))
            .cloned().collect();
        if path.is_file() && !matched.is_empty() {
            items.push(Item::deleted(Agent::Claude, "待办列表", path, root, matched));
        }
    }
    let history = root.join("history.jsonl");
    if history.is_file() {
        let matches = jsonl_matches(&history, "sessionId", ids);
        if matches.lines > 0 {
            let action = Action::JsonlLines { key: "sessionId", ids: ids.keys().cloned().collect() };
            items.push(Item::counted(Agent::Claude, "history.jsonl 中的行", history, root, action, matches));
        }
    }
}

// ---------- Codex ----------

/// 返回 {父线程: [子线程]}。
fn codex_children(state: Option<&Path>) -> HashMap<String, Vec<String>> {
    let mut children: HashMap<String, Vec<String>> = HashMap::new();
    let Some(state) = state else { return children };
    let Ok(con) = open_immutable(state) else { return children };
    let Ok(tables) = table_names(&con) else { return children };
    if tables.iter().any(|t| t == "thread_spawn_edges")
        && let Ok(edges) = pairs(&con, "select parent_thread_id, child_thread_id from thread_spawn_edges")
    {
        for (parent, child) in edges {
            children.entry(parent).or_default().push(child);
        }
    }
    if let Ok(cols) = column_names(&con, "threads")
        && cols.iter().any(|c| c == "source")
        && cols.iter().any(|c| c == "attached_thread_parent_id")
    {
        let query = con.prepare("select id, source, attached_thread_parent_id from threads").and_then(|mut s| {
            s.query_map([], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?, r.get::<_, Option<String>>(2)?))
            })
            .map(|rows| rows.flatten().collect::<Vec<_>>())
        });
        if let Ok(rows) = query {
            for (child, source, attached) in rows {
                let spawned = source
                    .and_then(|s| serde_json::from_str::<Value>(&s).ok())
                    .and_then(|v| v["subagent"]["thread_spawn"]["parent_thread_id"].as_str().map(str::to_owned));
                if let Some(parent) = spawned.or(attached) {
                    children.entry(parent).or_default().push(child);
                }
            }
        }
    }
    children
}

/// 选择编号最大的 Codex 状态库（例如 `state_10.sqlite` 优先于 `state_9.sqlite`）。
pub(crate) fn codex_state_db(root: &Path) -> Option<PathBuf> {
    entries(root)
        .into_iter()
        .filter_map(|path| {
            let name = path.file_name()?.to_string_lossy().into_owned();
            let num = name.strip_prefix("state_")?.strip_suffix(".sqlite")?.parse::<u64>().ok()?;
            Some((num, path))
        })
        .max_by_key(|(num, _)| *num)
        .map(|(_, path)| path)
}

/// 从 Codex 的线程表里读出各会话的标题。
fn codex_titles(state: Option<&Path>, ids: &IdMap, titles: &mut BTreeMap<String, String>) {
    let Some(state) = state else { return };
    let Ok(con) = open_immutable(state) else { return };
    let cols = column_names(&con, "threads").unwrap_or_default();
    if !cols.iter().any(|col| col == "id") {
        return;
    }
    let wanted: Vec<&str> = ["title", "name", "preview", "first_user_message"]
        .into_iter()
        .filter(|name| cols.iter().any(|col| col == name))
        .collect();
    if wanted.is_empty() {
        return;
    }
    let all_ids: Vec<String> = ids.keys().cloned().collect();
    let columns: Vec<String> = wanted.iter().map(|col| quote_ident(col)).collect();
    for chunk in all_ids.chunks(400) {
        let (where_sql, params) = where_in(&["id".to_owned()], chunk);
        let sql = format!("select id, {} from threads where {where_sql}", columns.join(", "));
        let Ok(mut stmt) = con.prepare(&sql) else { continue };
        let Ok(rows) = stmt.query_map(rusqlite::params_from_iter(params), |row| {
            let id: String = row.get(0)?;
            let values: Vec<Option<String>> = (0..wanted.len()).map(|index| row.get(index + 1)).collect::<Result<_, _>>()?;
            Ok((id, values))
        }) else {
            continue;
        };
        for (id, values) in rows.flatten() {
            if let Some(title) = values.iter().flatten().find_map(|text| clip(text, 60)) {
                titles.entry(id).or_insert(title);
            }
        }
    }
}

fn scan_codex(
    root: &Path,
    ids: &mut IdMap,
    titles: &mut BTreeMap<String, String>,
    protected: &HashSet<String>,
    items: &mut Vec<Item>,
    notes: &mut Vec<String>,
) {
    let state = codex_state_db(root);
    let children = codex_children(state.as_deref());
    let mut local_protected = protected.clone();
    propagate_protected(&children, &mut local_protected);

    let mut frontier: Vec<String> = ids.keys().cloned().collect();
    while let Some(parent) = frontier.pop() {
        for child in children.get(&parent).into_iter().flatten() {
            if !ids.contains_key(child) && !local_protected.contains(child) {
                ids.insert(child.clone(), ids[&parent].clone());
                frontier.push(child.clone());
            }
        }
    }
    codex_titles(state.as_deref(), ids, titles);

    for sub in ["sessions", "archived_sessions"] {
        walk(&root.join(sub), 5, &mut |path| {
            let name = file_name(path);
            let matched: Vec<_> = ids.keys().filter(|id| name.contains(id.as_str())).cloned().collect();
            if !matched.is_empty() {
                items.push(Item::deleted(Agent::Codex, "rollout 文件", path.to_path_buf(), root, matched));
            }
        });
    }

    let all_ids: Vec<String> = ids.keys().cloned().collect();
    for db in entries(root) {
        if !has_extension(&db, "sqlite") {
            continue;
        }
        let con = match open_immutable(&db) {
            Ok(con) => con,
            Err(error) => {
                notes.push(format!("无法读取 {}：{error}", db.display()));
                continue;
            }
        };
        let Ok(tables) = table_names(&con) else {
            notes.push(format!("无法读取 {} 中的表", db.display()));
            continue;
        };
        for table in tables {
            if table == "rollout_migration_state" || table.starts_with("sqlite_") || table.starts_with("_sqlx") {
                continue;
            }
            let Ok(cols) = ref_columns(&con, &table) else { continue };
            if cols.is_empty() {
                continue;
            }
            if let Ok(matches) = matching_rows(&con, &table, &cols, &all_ids)
                && matches.lines > 0
            {
                let action = Action::SqliteRows { table: table.clone(), cols, ids: all_ids.clone() };
                items.push(Item::counted(Agent::Codex, "sqlite 行", db.clone(), root, action, matches));
            }
        }
    }

    for (name, key, kind) in [
        ("session_index.jsonl", "id", "session_index.jsonl 中的行"),
        ("history.jsonl", "session_id", "history.jsonl 中的行"),
    ] {
        let path = root.join(name);
        if path.is_file() {
            let matches = jsonl_matches(&path, key, ids);
            if matches.lines > 0 {
                let action = Action::JsonlLines { key, ids: all_ids.clone() };
                items.push(Item::counted(Agent::Codex, kind, path, root, action, matches));
            }
        }
    }
}

// ---------- Pi ----------

/// Pi 的会话文件没有标题字段，用第一句用户输入代替。
pub(crate) fn pi_title(path: &Path) -> Option<String> {
    let file = File::open(path).ok()?;
    let mut reader = BufReader::new(file);
    let mut line = Vec::new();
    for _ in 0..200 {
        line.clear();
        if reader.read_until(b'\n', &mut line).ok()? == 0 {
            break;
        }
        let Ok(value) = serde_json::from_slice::<Value>(&line) else { continue };
        if value["type"].as_str() == Some("message")
            && value["message"]["role"].as_str() == Some("user")
            && let Some(title) = message_text(&value, 60)
        {
            return Some(title);
        }
    }
    None
}

fn collect_string_values<'a>(value: &'a Value, out: &mut Vec<&'a str>) {
    match value {
        Value::String(s) => out.push(s.as_str()),
        Value::Array(items) => {
            for item in items {
                collect_string_values(item, out);
            }
        }
        Value::Object(map) => {
            for (k, v) in map {
                if k != "id" {
                    collect_string_values(v, out);
                }
            }
        }
        _ => {}
    }
}

fn scan_pi_all(
    pi_roots: &[PathBuf],
    pi_index: &PiIndex,
    ids: &IdMap,
    titles: &mut BTreeMap<String, String>,
    protected: &HashSet<String>,
    items: &mut Vec<Item>,
    notes: &mut Vec<String>,
) {
    let mut emitted_files: HashSet<String> = HashSet::new();
    let is_protected_path = |path: &Path| -> bool {
        let raw = path.to_string_lossy();
        protected.contains(raw.as_ref()) || protected.contains(&normalize_path_key(path))
    };

    for id in ids.keys() {
        let looks_like_path = id.contains('/') || id.contains('\\') || id.ends_with(".jsonl");
        if looks_like_path {
            let path = PathBuf::from(id);
            if !path.is_file() {
                continue;
            }
            let Some(owner_root) = pi_roots.iter().find(|r| path.starts_with(r)) else {
                notes.push(format!("跳过 Pi 会话 {}：路径不在数据目录内", path.display()));
                continue;
            };
            if is_protected_path(&path) {
                continue;
            }
            if let Some(title) = pi_title(&path) {
                titles.entry(id.clone()).or_insert(title);
            }
            emitted_files.insert(normalize_path_key(&path));
            items.push(Item::deleted(Agent::Pi, "会话文件", path, owner_root, vec![id.clone()]));
        } else if let Some(files) = pi_index.uuid_to_files.get(id) {
            for (path, owner_root) in files {
                if !path.is_file() || is_protected_path(path) {
                    continue;
                }
                let key = normalize_path_key(path);
                if !emitted_files.insert(key) {
                    continue;
                }
                if let Some(title) = pi_title(path) {
                    titles.entry(id.clone()).or_insert(title);
                }
                items.push(Item::deleted(
                    Agent::Pi,
                    "会话文件",
                    path.clone(),
                    owner_root,
                    vec![id.clone()],
                ));
            }
        }
    }

    // 查找头信息引用了已删除父会话的子会话文件（兼容完整路径与裸 UUID）。
    let tokens: Vec<(&String, String)> = ids
        .keys()
        .flat_map(|id| {
            let mut out = Vec::new();
            if let Some(stem) = Path::new(id).file_stem().map(|s| s.to_string_lossy().into_owned()) {
                let tail: String = stem.chars().rev().take(36).collect::<Vec<_>>().into_iter().rev().collect();
                out.push((id, stem));
                if !out.iter().any(|(_, t)| t == &tail) {
                    out.push((id, tail));
                }
            } else {
                out.push((id, id.clone()));
            }
            out
        })
        .filter(|(_, token)| token.len() >= 8)
        .collect();

    for root in pi_roots {
        walk(&root.join("sessions"), 4, &mut |path| {
            if !has_extension(path, "jsonl") || is_protected_path(path) {
                return;
            }
            let norm = normalize_path_key(path);
            if emitted_files.contains(&norm) {
                return;
            }
            let Ok(mut reader) = File::open(path).map(BufReader::new) else { return };
            let mut head = Vec::new();
            if reader.read_until(b'\n', &mut head).is_err() {
                return;
            }
            let Ok(value) = serde_json::from_slice::<Value>(&head) else { return };
            if let Some(self_id) = value.get("id").and_then(Value::as_str)
                && protected.contains(self_id)
            {
                return;
            }
            let mut fields = Vec::new();
            collect_string_values(&value, &mut fields);
            let mut seen = HashSet::new();
            let matched: Vec<_> = tokens
                .iter()
                .filter(|(_, token)| fields.iter().any(|field| field.contains(token.as_str())))
                .filter(|(id, _)| seen.insert((*id).clone()))
                .map(|(id, _)| (*id).clone())
                .collect();
            if !matched.is_empty() {
                emitted_files.insert(norm);
                items.push(Item::deleted(Agent::Pi, "会话文件", path.to_path_buf(), root, matched));
            }
        });
    }
}

// ---------- Antigravity ----------

pub(crate) const ANTIGRAVITY_APP_DIRS: [&str; 2] = ["antigravity-acp", "antigravity-cli"];

/// 一个数据根下的 Antigravity 应用目录。
///
/// T3 托管时是 `<根>/<实例>/antigravity-acp`；CLI 默认是 `~/.gemini/antigravity-{acp,cli}`；
/// Kettu 多账号隔离目录时则是 `<configDir>/.gemini/antigravity-{acp,cli}`。
pub(crate) fn antigravity_bases(root: &Path) -> Vec<PathBuf> {
    let mut bases = Vec::new();
    if root.file_name().is_some_and(|name| ANTIGRAVITY_APP_DIRS.contains(&name.to_str().unwrap_or("")))
        && root.is_dir()
    {
        bases.push(root.to_path_buf());
        return bases;
    }
    let mut consider = |dir: &Path| {
        for name in ANTIGRAVITY_APP_DIRS {
            let base = dir.join(name);
            if base.is_dir() {
                bases.push(base);
            }
        }
    };
    consider(root);
    for child in entries(root) {
        consider(&child);
    }
    bases
}

/// 从各应用目录的 conversation_summaries.db 读出 {父会话: [子会话]}。
fn antigravity_children(bases: &[PathBuf]) -> HashMap<String, Vec<String>> {
    let mut children: HashMap<String, Vec<String>> = HashMap::new();
    for db in bases.iter().map(|base| base.join("conversation_summaries.db")) {
        let Ok(con) = open_immutable(&db) else { continue };
        if let Ok(rows) = pairs(&con, "select conversation_id, parent_conversation_id from conversation_summaries where parent_conversation_id != ''") {
            for (child, parent) in rows {
                children.entry(parent).or_default().push(child);
            }
        }
    }
    children
}

/// 会话摘要表里的标题。
fn antigravity_titles(con: &Connection, ids: &[String], titles: &mut BTreeMap<String, String>) {
    let cols = column_names(con, "conversation_summaries").unwrap_or_default();
    let wanted: Vec<&str> = ["title", "preview"]
        .into_iter()
        .filter(|name| cols.iter().any(|col| col == name))
        .collect();
    if wanted.is_empty() || ids.is_empty() || !cols.iter().any(|col| col == "conversation_id") {
        return;
    }
    let columns: Vec<String> = wanted.iter().map(|col| quote_ident(col)).collect();
    for chunk in ids.chunks(400) {
        let (where_sql, params) = where_in(&["conversation_id".to_owned()], chunk);
        let sql = format!("select conversation_id, {} from conversation_summaries where {where_sql}", columns.join(", "));
        let Ok(mut stmt) = con.prepare(&sql) else { continue };
        let Ok(rows) = stmt.query_map(rusqlite::params_from_iter(params), |row| {
            let id: String = row.get(0)?;
            let values: Vec<Option<String>> = (0..wanted.len()).map(|index| row.get(index + 1)).collect::<Result<_, _>>()?;
            Ok((id, values))
        }) else {
            continue;
        };
        for (id, values) in rows.flatten() {
            if let Some(title) = values.iter().flatten().find_map(|text| clip(text, 60)) {
                titles.entry(id).or_insert(title);
            }
        }
    }
}

fn scan_antigravity(
    roots: &[&Path],
    ids: &mut IdMap,
    titles: &mut BTreeMap<String, String>,
    protected: &HashSet<String>,
    items: &mut Vec<Item>,
    notes: &mut Vec<String>,
) {
    let mut seen = HashSet::new();
    let grouped: Vec<(&Path, Vec<PathBuf>)> = roots
        .iter()
        .map(|root| {
            let bases = antigravity_bases(root)
                .into_iter()
                .filter(|base| {
                    let key = base.canonicalize().unwrap_or_else(|_| base.clone());
                    seen.insert(key)
                })
                .collect();
            (*root, bases)
        })
        .collect();
    let bases: Vec<PathBuf> = grouped.iter().flat_map(|(_, bases)| bases.clone()).collect();
    let children = antigravity_children(&bases);
    let mut local_protected = protected.clone();
    propagate_protected(&children, &mut local_protected);

    let mut frontier: Vec<String> = ids.keys().cloned().collect();
    while let Some(parent) = frontier.pop() {
        for child in children.get(&parent).into_iter().flatten() {
            if !ids.contains_key(child) && !local_protected.contains(child) {
                ids.insert(child.clone(), ids[&parent].clone());
                frontier.push(child.clone());
            }
        }
    }

    let all: Vec<String> = ids.keys().cloned().collect();
    for (root, bases) in &grouped {
        for base in bases {
            for id in &all {
                let brain = base.join("brain").join(id);
                if brain.is_dir() {
                    items.push(Item::deleted(Agent::Antigravity, "brain 工件目录", brain, root, vec![id.clone()]));
                }
                for suffix in [".db", ".db-wal", ".db-shm"] {
                    let path = base.join("conversations").join(format!("{id}{suffix}"));
                    if path.is_file() {
                        items.push(Item::deleted(Agent::Antigravity, "会话记录库", path, root, vec![id.clone()]));
                    }
                }
                let path = base.join("annotations").join(format!("{id}.pbtxt"));
                if path.is_file() {
                    items.push(Item::deleted(Agent::Antigravity, "会话标注", path, root, vec![id.clone()]));
                }
            }

            let db = base.join("conversation_summaries.db");
            if db.is_file() && !all.is_empty() {
                match open_immutable(&db) {
                    Ok(con) => {
                        antigravity_titles(&con, &all, titles);
                        match matching_rows(&con, "conversation_summaries", &["conversation_id".to_owned()], &all) {
                            Ok(matches) if matches.lines > 0 => {
                                let action = Action::SqliteRows {
                                    table: "conversation_summaries".to_owned(),
                                    cols: vec!["conversation_id".to_owned()],
                                    ids: all.clone(),
                                };
                                items.push(Item::counted(Agent::Antigravity, "sqlite 行", db, root, action, matches));
                            }
                            Ok(_) => {}
                            Err(e) => notes.push(format!("无法读取 {}：{e}", db.display())),
                        }
                    }
                    Err(e) => notes.push(format!("无法读取 {}：{e}", db.display())),
                }
            }

            let pb_file = base.join("jetbox_summaries_proto.pb");
            if pb_file.is_file() && !all.is_empty() {
                match fs::read(&pb_file).ok().as_deref().and_then(pb::records) {
                    Some(records) => {
                        let mut matches = Matches::default();
                        for (_, id) in records.into_iter().filter(|(_, id)| ids.contains_key(id)) {
                            matches.lines += 1;
                            matches.ids.insert(id);
                        }
                        if matches.lines > 0 {
                            items.push(Item::counted(
                                Agent::Antigravity,
                                "jetbox 摘要记录",
                                pb_file,
                                root,
                                Action::Jetbox { ids: all.clone() },
                                matches,
                            ));
                        }
                    }
                    None => notes.push(format!("{} 的结构与预期不符，未处理", pb_file.display())),
                }
            }
        }
    }
}

// ---------- OpenCode ----------

/// 在一个 OpenCode 数据根目录下定位所有 `opencode.db`。
pub(crate) fn opencode_dbs(root: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for candidate in [
        root.join("opencode.db"),
        root.join("opencode").join("opencode.db"),
        root.join(".local").join("share").join("opencode").join("opencode.db"),
    ] {
        if candidate.is_file() {
            out.push(candidate);
        }
    }
    out
}

fn opencode_children(dbs: &[PathBuf]) -> HashMap<String, Vec<String>> {
    let mut children: HashMap<String, Vec<String>> = HashMap::new();
    for db in dbs {
        let Ok(con) = open_immutable(db) else { continue };
        let Ok(tables) = table_names(&con) else { continue };
        for table in ["session_v2", "session"] {
            if tables.iter().any(|t| t == table)
                && column_names(&con, table)
                    .unwrap_or_default()
                    .iter()
                    .any(|c| c == "parent_id")
                && let Ok(rows) = pairs(
                    &con,
                    &format!("select id, parent_id from {table} where parent_id is not null and parent_id != ''"),
                )
            {
                for (child, parent) in rows {
                    children.entry(parent).or_default().push(child);
                }
            }
        }
    }
    children
}

fn opencode_titles(con: &Connection, table: &str, ids: &[String], titles: &mut BTreeMap<String, String>) {
    let cols = column_names(con, table).unwrap_or_default();
    if !cols.iter().any(|c| c == "id") || !cols.iter().any(|c| c == "title") || ids.is_empty() {
        return;
    }
    for chunk in ids.chunks(400) {
        let (where_sql, params) = where_in(&["id".to_owned()], chunk);
        let sql = format!("select id, title from {} where {where_sql}", quote_ident(table));
        let Ok(mut stmt) = con.prepare(&sql) else { continue };
        let Ok(rows) = stmt.query_map(rusqlite::params_from_iter(params), |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?))
        }) else {
            continue;
        };
        for (id, title) in rows.flatten() {
            if let Some(title) = title.as_deref().and_then(|t| clip(t, 60)) {
                titles.entry(id).or_insert(title);
            }
        }
    }
}

/// 返回按「子表优先、主表最后」排序的待检查表列表，同时排除虚拟表（如 FTS5 `session_search`）及其影子表。
fn opencode_cleanable_tables(con: &Connection) -> rusqlite::Result<Vec<(String, Vec<String>)>> {
    let mut stmt = con.prepare("select name, coalesce(sql, '') from sqlite_master where type='table'")?;
    let raw: Vec<(String, String)> = stmt
        .query_map([], |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)))?
        .collect::<Result<_, _>>()?;
    let virtual_prefixes: Vec<String> = raw
        .iter()
        .filter(|(_, sql)| sql.trim_start().to_ascii_uppercase().starts_with("CREATE VIRTUAL TABLE"))
        .map(|(name, _)| name.clone())
        .collect();

    let mut children = Vec::new();
    let mut parents = Vec::new();
    for (table, _) in raw {
        if table.starts_with("sqlite_")
            || table.starts_with("__drizzle")
            || table == "schema_migrations"
            || virtual_prefixes
                .iter()
                .any(|v| &table == v || table.starts_with(&format!("{v}_")))
        {
            continue;
        }
        let cols = column_names(con, &table).unwrap_or_default();
        if table == "session_v2" || table == "session" {
            if cols.iter().any(|c| c == "id") {
                parents.push((table, vec!["id".to_owned()]));
            }
        } else if cols.iter().any(|c| c == "session_id") {
            children.push((table, vec!["session_id".to_owned()]));
        }
    }
    // `part` / `session_part` 依赖 `message` / `session_message`，排在前面可兼容外键约束。
    children.sort_by_key(|(name, _)| {
        if name.contains("part") {
            0
        } else if name.contains("message") {
            1
        } else {
            2
        }
    });
    children.extend(parents);
    Ok(children)
}

fn scan_opencode(
    roots: &[PathBuf],
    ids: &mut IdMap,
    titles: &mut BTreeMap<String, String>,
    protected: &HashSet<String>,
    items: &mut Vec<Item>,
    notes: &mut Vec<String>,
) {
    let mut seen_dbs = HashSet::new();
    let grouped: Vec<(&Path, Vec<PathBuf>)> = roots
        .iter()
        .map(|root| {
            let dbs = opencode_dbs(root)
                .into_iter()
                .filter(|db| {
                    let key = db.canonicalize().unwrap_or_else(|_| db.clone());
                    seen_dbs.insert(key)
                })
                .collect();
            (root.as_path(), dbs)
        })
        .collect();
    let all_dbs: Vec<PathBuf> = grouped.iter().flat_map(|(_, dbs)| dbs.clone()).collect();
    let children = opencode_children(&all_dbs);
    let mut local_protected = protected.clone();
    propagate_protected(&children, &mut local_protected);

    let mut frontier: Vec<String> = ids.keys().cloned().collect();
    while let Some(parent) = frontier.pop() {
        for child in children.get(&parent).into_iter().flatten() {
            if !ids.contains_key(child) && !local_protected.contains(child) {
                ids.insert(child.clone(), ids[&parent].clone());
                frontier.push(child.clone());
            }
        }
    }

    let all_ids: Vec<String> = ids.keys().cloned().collect();
    if all_ids.is_empty() {
        return;
    }

    for (root, dbs) in &grouped {
        for db in dbs {
            let con = match open_immutable(db) {
                Ok(con) => con,
                Err(error) => {
                    notes.push(format!("无法读取 {}：{error}", db.display()));
                    continue;
                }
            };
            let Ok(tables) = opencode_cleanable_tables(&con) else {
                notes.push(format!("无法读取 {} 中的表", db.display()));
                continue;
            };
            for (table, _) in &tables {
                if table == "session_v2" || table == "session" {
                    opencode_titles(&con, table, &all_ids, titles);
                }
            }
            for (table, cols) in tables {
                if let Ok(matches) = matching_rows(&con, &table, &cols, &all_ids)
                    && matches.lines > 0
                {
                    let action = Action::SqliteRows { table, cols, ids: all_ids.clone() };
                    items.push(Item::counted(Agent::OpenCode, "sqlite 行", db.clone(), root, action, matches));
                }
            }
        }

        // 兼容早期 OpenCode 1.0 基于 `storage/` 的 JSON 文件存储。
        let storage = root.join("storage");
        if storage.is_dir() {
            walk(&storage.join("session"), 3, &mut |path| {
                if !has_extension(path, "json") {
                    return;
                }
                if let Some(stem) = path.file_stem().and_then(|s| s.to_str())
                    && ids.contains_key(stem)
                {
                    if let Ok(raw) = fs::read_to_string(path)
                        && let Ok(val) = serde_json::from_str::<Value>(&raw)
                        && let Some(title) = text_field(&val, "title", 60)
                    {
                        titles.entry(stem.to_owned()).or_insert(title);
                    }
                    items.push(Item::deleted(
                        Agent::OpenCode,
                        "会话文件",
                        path.to_path_buf(),
                        root,
                        vec![stem.to_owned()],
                    ));
                }
            });
            for id in &all_ids {
                let msg_dir = storage.join("message").join(id);
                if msg_dir.is_dir() {
                    items.push(Item::deleted(
                        Agent::OpenCode,
                        "会话消息目录",
                        msg_dir,
                        root,
                        vec![id.clone()],
                    ));
                }
                for (sub, kind) in [("session_diff", "会话差异文件"), ("todo", "待办列表")] {
                    let f = storage.join(sub).join(format!("{id}.json"));
                    if f.is_file() {
                        items.push(Item::deleted(Agent::OpenCode, kind, f, root, vec![id.clone()]));
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_roots(base: &Path) -> Roots {
        Roots::for_test(base)
    }

    #[test]
    fn finds_multi_level_orphans_without_root_field() {
        fs::create_dir_all("target").unwrap();
        let dir = tempfile::tempdir_in("target").unwrap();
        let roots = test_roots(dir.path());
        let db = Connection::open(&roots.t3_db).unwrap();
        db.execute_batch(
            r#"create table orchestration_v2_projection_threads (thread_id, deleted_at, payload_json);
               create table orchestration_v2_projection_provider_threads (thread_id, provider, driver, status, payload_json);
               insert into orchestration_v2_projection_threads values
                   ('a', 'deleted', '{}'),
                   ('b', null, '{"lineage":{"parentThreadId":"a"}}'),
                   ('c', null, '{"lineage":{"parentThreadId":"b"}}'),
                   ('d', null, '{}');
               insert into orchestration_v2_projection_provider_threads values
                   ('c', 'claudeAgent', null, 'idle', '{"nativeThreadRef":{"nativeId":"sess-c"}}'),
                   ('d', 'claudeAgent', null, 'idle', '{"nativeThreadRef":{"nativeId":"sess-d"}}');"#,
        )
        .unwrap();
        drop(db);

        let plan = build(&roots, true).unwrap();
        assert_eq!(plan.deleted, 1);
        assert_eq!(plan.orphans, 2);
        let claude = &plan.native_threads[&Agent::Claude];
        assert!(claude.contains_key("sess-c"));
        assert!(!claude.contains_key("sess-d"));
    }

    #[test]
    fn codex_children_respects_protected_and_active_threads() {
        fs::create_dir_all("target").unwrap();
        let dir = tempfile::tempdir_in("target").unwrap();
        let roots = test_roots(dir.path());
        let db = Connection::open(&roots.t3_db).unwrap();
        db.execute_batch(
            r#"create table orchestration_v2_projection_threads (thread_id, deleted_at, payload_json);
               create table orchestration_v2_projection_provider_threads (thread_id, provider, driver, status, payload_json);
               insert into orchestration_v2_projection_threads values
                   ('t_del', 'deleted', '{}'),
                   ('t_keep', null, '{}'),
                   ('t_act', 'deleted', '{}');
               insert into orchestration_v2_projection_provider_threads values
                   ('t_del', 'codex', null, 'idle', '{"nativeThreadRef":{"nativeId":"parent"}}'),
                   ('t_keep', 'codex', null, 'idle', '{"nativeThreadRef":{"nativeId":"child-shared"}}'),
                   ('t_act', 'codex', null, 'active', '{"nativeThreadRef":{"nativeId":"child-active"}}');"#,
        )
        .unwrap();
        drop(db);

        fs::create_dir_all(roots.codex.join("sessions")).unwrap();
        let state = Connection::open(roots.codex.join("state_10.sqlite")).unwrap();
        state
            .execute_batch(
                "create table thread_spawn_edges (parent_thread_id text, child_thread_id text);
                 insert into thread_spawn_edges values
                     ('parent', 'child-free'),
                     ('parent', 'child-shared'),
                     ('parent', 'child-active');",
            )
            .unwrap();
        drop(state);
        Connection::open(roots.codex.join("state_9.sqlite")).unwrap();
        assert_eq!(
            codex_state_db(&roots.codex).unwrap().file_name().unwrap(),
            "state_10.sqlite"
        );

        let plan = build(&roots, true).unwrap();
        let codex = &plan.native_threads[&Agent::Codex];
        assert!(codex.contains_key("parent"));
        assert!(codex.contains_key("child-free"));
        assert!(!codex.contains_key("child-shared"));
        assert!(!codex.contains_key("child-active"));
    }

    #[test]
    fn open_immutable_handles_special_uri_characters() {
        fs::create_dir_all("target").unwrap();
        let dir = tempfile::tempdir_in("target").unwrap();
        let special = dir.path().join("user #1 %20");
        fs::create_dir_all(&special).unwrap();
        let db_path = special.join("test#db.sqlite");
        let con = Connection::open(&db_path).unwrap();
        con.execute_batch("create table t (id text); insert into t values ('ok');")
            .unwrap();
        drop(con);

        let ro = open_immutable(&db_path).unwrap();
        let val: String = ro.query_row("select id from t", [], |r| r.get(0)).unwrap();
        assert_eq!(val, "ok");
    }

    #[test]
    fn pi_skips_protected_children_and_paths_outside_root() {
        fs::create_dir_all("target").unwrap();
        let dir = tempfile::tempdir_in("target").unwrap();
        let roots = test_roots(dir.path());
        let sessions = roots.pi.join("sessions");
        fs::create_dir_all(&sessions).unwrap();
        let parent = sessions.join("parent-12345678.jsonl");
        let child_free = sessions.join("child-free.jsonl");
        let child_protected = sessions.join("child-keep.jsonl");
        let outside = dir.path().join("outside-12345678.jsonl");
        fs::write(&parent, "{\"type\":\"session\",\"id\":\"parent-12345678\"}\n").unwrap();
        fs::write(
            &child_free,
            "{\"type\":\"session\",\"id\":\"child-free\",\"parentSession\":\"parent-12345678\"}\n",
        )
        .unwrap();
        fs::write(
            &child_protected,
            "{\"type\":\"session\",\"id\":\"child-keep\",\"parentSession\":\"parent-12345678\"}\n",
        )
        .unwrap();
        fs::write(&outside, "{\"type\":\"session\",\"id\":\"outside\"}\n").unwrap();

        let db = Connection::open(&roots.t3_db).unwrap();
        db.execute_batch(
            r#"create table orchestration_v2_projection_threads (thread_id, deleted_at, payload_json);
               create table orchestration_v2_projection_provider_threads (thread_id, provider, driver, status, payload_json);"#,
        )
        .unwrap();
        db.execute(
            "insert into orchestration_v2_projection_threads values ('t_del', 'deleted', '{}'), ('t_out', 'deleted', '{}'), ('t_keep', null, '{}')",
            [],
        )
        .unwrap();
        for (thread, native) in [
            ("t_del", parent.to_string_lossy().into_owned()),
            ("t_out", outside.to_string_lossy().into_owned()),
            ("t_keep", child_protected.to_string_lossy().into_owned()),
        ] {
            let payload = serde_json::json!({"nativeThreadRef": {"nativeId": native}}).to_string();
            db.execute(
                "insert into orchestration_v2_projection_provider_threads values (?1, 'pi', null, 'idle', ?2)",
                rusqlite::params![thread, payload],
            )
            .unwrap();
        }
        drop(db);

        let plan = build(&roots, true).unwrap();
        let paths: HashSet<PathBuf> = plan.items.iter().map(|i| i.path.clone()).collect();
        assert!(paths.contains(&parent));
        assert!(paths.contains(&child_free));
        assert!(!paths.contains(&child_protected));
        assert!(!paths.contains(&outside));
    }

    #[test]
    fn kettu_usage_provenance_and_cross_workbench_protection() {
        fs::create_dir_all("target").unwrap();
        let dir = tempfile::tempdir_in("target").unwrap();
        let roots = test_roots(dir.path());

        // 1. 构造 Kettu：包含 1 个存活会话、1 个已删多账号 Claude 会话、1 个已删 Pi 会话（UUID）、
        //    1 个已在 Kettu 删除但仍在 T3 存活的共享会话，以及 1 个终端 CLI 独立会话（source='log'，绝不能删）。
        let isolated_claude = dir.path().join("kettu-agents").join("claude-code~work");
        fs::create_dir_all(isolated_claude.join("projects").join("demo")).unwrap();
        fs::write(
            isolated_claude.join("projects").join("demo").join("claude-del-work.jsonl"),
            "{\"type\":\"custom-title\",\"customTitle\":\"多账号已删会话\"}\n",
        )
        .unwrap();

        fs::create_dir_all(roots.claude.join("projects").join("demo")).unwrap();
        for name in ["claude-alive.jsonl", "claude-cli-log.jsonl", "claude-shared-t3.jsonl"] {
            fs::write(roots.claude.join("projects").join("demo").join(name), "{}\n").unwrap();
        }

        let pi_sessions = roots.pi.join("sessions").join("--repo--");
        fs::create_dir_all(&pi_sessions).unwrap();
        let pi_del_file = pi_sessions.join("2026-04-01_pi-uuid-deleted-1234.jsonl");
        let pi_shared_file = pi_sessions.join("2026-04-01_pi-uuid-shared-5678.jsonl");
        fs::write(&pi_del_file, "{\"type\":\"session\",\"id\":\"pi-uuid-deleted-1234\"}\n").unwrap();
        fs::write(&pi_shared_file, "{\"type\":\"session\",\"id\":\"pi-uuid-shared-5678\"}\n").unwrap();

        // OpenCode v2 数据库 + 子智能体级联
        fs::create_dir_all(&roots.opencode).unwrap();
        let oc_db = Connection::open(roots.opencode.join("opencode.db")).unwrap();
        oc_db
            .execute_batch(
                "create table session_v2 (id text primary key, parent_id text, title text);
                 create table session_message (id text primary key, session_id text);
                 create table session_part (id text primary key, session_id text);
                 insert into session_v2 values
                     ('oc-del', null, 'OpenCode 已删主会话'),
                     ('oc-child', 'oc-del', 'OpenCode 子会话'),
                     ('oc-cli-only', null, '终端独立 OpenCode 会话');
                 insert into session_message values ('m1', 'oc-del'), ('m2', 'oc-child'), ('m3', 'oc-cli-only');
                 insert into session_part values ('p1', 'oc-del'), ('p2', 'oc-child'), ('p3', 'oc-cli-only');",
            )
            .unwrap();
        drop(oc_db);

        fs::create_dir_all(roots.kettu_dir.join("state")).unwrap();
        fs::write(
            roots.kettu_dir.join("settings.json"),
            serde_json::json!({
                "addedAgents": [
                    { "id": "claude-code~work", "name": "Work", "configDir": isolated_claude }
                ]
            })
            .to_string(),
        )
        .unwrap();
        fs::write(
            roots.kettu_dir.join("state").join("sessions.json"),
            serde_json::json!({
                "version": 1,
                "sessions": [
                    {
                        "id": "k-alive",
                        "agentId": "claude-code",
                        "acpSessionId": "claude-alive",
                        "projectPath": "/demo",
                        "origin": "user"
                    }
                ]
            })
            .to_string(),
        )
        .unwrap();
        let usage = Connection::open(roots.kettu_dir.join("state").join("usage.db")).unwrap();
        usage
            .execute_batch(
                "create table usage (key text primary key, source text, agent_id text, session_id text);
                 insert into usage values
                     ('ob:k-alive:t1:m', 'kettu', 'claude-code', 'claude-alive'),
                     ('ob:k-del-work:t1:m', 'kettu', 'claude-code~work', 'claude-del-work'),
                     ('ob:k-del-pi:t1:m', 'kettu', 'pi', 'pi-uuid-deleted-1234'),
                     ('ob:k-shared-pi:t1:m', 'kettu', 'pi', 'pi-uuid-shared-5678'),
                     ('ob:k-shared-claude:t1:m', 'kettu', 'claude-code', 'claude-shared-t3'),
                     ('ob:k-del-oc:t1:m', 'kettu', 'opencode', 'oc-del'),
                     ('log:cli-1', 'log', 'claude-code', 'claude-cli-log'),
                     ('log:cli-2', 'log', 'opencode', 'oc-cli-only');",
            )
            .unwrap();
        drop(usage);

        // 2. T3 仍存活持有 `claude-shared-t3` 与 `pi_shared_file`（完整路径 vs Kettu UUID）。
        let t3_db = Connection::open(&roots.t3_db).unwrap();
        t3_db
            .execute_batch(
                "create table orchestration_v2_projection_threads (thread_id, deleted_at, payload_json);
                 create table orchestration_v2_projection_provider_threads (thread_id, provider, driver, status, payload_json);
                 insert into orchestration_v2_projection_threads values ('t_live_1', null, '{}'), ('t_live_2', null, '{}');",
            )
            .unwrap();
        for (tid, drv, nid) in [
            ("t_live_1", "claudeAgent", "claude-shared-t3".to_owned()),
            ("t_live_2", "pi", pi_shared_file.to_string_lossy().into_owned()),
        ] {
            let p = serde_json::json!({"nativeThreadRef": {"nativeId": nid}}).to_string();
            t3_db
                .execute(
                    "insert into orchestration_v2_projection_provider_threads values (?1, ?2, ?2, 'idle', ?3)",
                    rusqlite::params![tid, drv, p],
                )
                .unwrap();
        }
        drop(t3_db);

        let plan = build(&roots, true).unwrap();
        assert_eq!(plan.detected_workbenches, vec![Workbench::T3, Workbench::Kettu]);

        let claude_ids = &plan.native_threads[&Agent::Claude];
        assert!(claude_ids.contains_key("claude-del-work"));
        assert!(!claude_ids.contains_key("claude-alive"));
        assert!(!claude_ids.contains_key("claude-cli-log"));
        assert!(!claude_ids.contains_key("claude-shared-t3"));

        let pi_ids = &plan.native_threads[&Agent::Pi];
        assert!(pi_ids.contains_key("pi-uuid-deleted-1234"));
        assert!(!pi_ids.contains_key("pi-uuid-shared-5678"));
        let item_paths: HashSet<PathBuf> = plan.items.iter().map(|i| i.path.clone()).collect();
        assert!(item_paths.contains(&pi_del_file));
        assert!(!item_paths.contains(&pi_shared_file));

        let oc_ids = &plan.native_threads[&Agent::OpenCode];
        assert!(oc_ids.contains_key("oc-del"));
        assert!(oc_ids.contains_key("oc-child"));
        assert!(!oc_ids.contains_key("oc-cli-only"));
        assert_eq!(plan.native_titles[&Agent::OpenCode]["oc-del"], "OpenCode 已删主会话");
    }
}
