# Agent Sweep 项目优化分析报告

## 项目概览

**Agent Sweep** 是一个面向 T3 Code 与 Kettu 的本地智能体会话治理工具，支持：
- 扫描并清理多个 AI 编程工作台（Claude、Codex、Pi、Antigravity、OpenCode）中已删除会话的残留
- 跨工作台离线会话迁移与增量同步
- 自动快照备份与回滚功能
- 丰富的 GUI 界面与命令行支持

**技术栈：**
- Rust 1.89+（Edition 2024）
- GUI 框架：cpui（自研）
- 数据库：SQLite（bundled）
- JSON 处理：serde_json

---

## 优化建议（优先级排序）

### 🔴 **一级优化（高优先级，建议立即处理）**

#### 1. **代码重复与冗余逻辑**
**现状：** 
- `main.rs` 中存在大量的 UI 状态管理重复代码（约 2000+ 行单文件）
- 扫描、清理、迁移三大模块的后台线程管理逻辑相似度很高
- 多个地方重复处理"正在运行"状态检查

**优化方案：**
```rust
// 提取通用的后台任务管理结构
pub struct BackgroundTask<T> {
    rx: Option<Receiver<T>>,
    running: bool,
    started: Option<Instant>,
}

impl<T> BackgroundTask<T> {
    pub fn start<F>(&mut self, f: F) where F: FnOnce() -> T + Send + 'static {
        // 统一的后台任务启动逻辑
    }
    
    pub fn poll(&mut self) -> Option<T> {
        // 统一的结果轮询
    }
}
```

**收益：** 减少 ~300-400 行代码，提高可维护性

---

#### 2. **主状态结构过于臃肿**
**现状：** `Cleaner` 结构体包含 30+ 字段，职责混杂
```rust
struct Cleaner {
    // 核心数据（5个字段）
    roots, include_orphans, plan, error, ...
    
    // UI 状态（10+ 字段）
    page, group_mode, agent_filter, expanded, ...
    
    // 后台任务状态（15+ 字段）
    scan_rx, scan_result, scan_started, scanning, ...
    clean_rx, clean_failures, ...
    migrate_* (10+ 字段)
}
```

**优化方案：** 
按关注点分解：
```rust
struct Cleaner {
    // 核心模型
    core: ClearlaneModel,
    
    // UI 视图状态
    ui: UIState,
    
    // 后台任务管理器
    tasks: TaskManager,
}

struct ClearlaneModel {
    roots: scan::Roots,
    include_orphans: bool,
    plan: Option<Plan>,
}

struct UIState {
    page: Page,
    group_mode: GroupMode,
    agent_filter: Option<Agent>,
    expanded: HashSet<String>,
    cache: OverviewCache,
}

struct TaskManager {
    scan: BackgroundTask<Result<Plan, String>>,
    clean: BackgroundTask<clean::Outcome>,
    migrate: BackgroundTask<MigrationEvent>,
}
```

**收益：** 
- 代码结构更清晰（模型-视图分离）
- 单个结构体字段数 < 10，易于理解
- 便于后续功能扩展

---

#### 3. **main.rs 文件过大（2000+ 行）**
**现状：** 单个文件包含所有 UI 逻辑、事件处理、工具函数

**优化方案：**
```
src/
├── main.rs              (100 行，仅包含入口和应用组装)
├── app.rs               (Cleaner 应用核心)
├── ui/
│   ├── mod.rs
│   ├── overview.rs      (概览页面 UI 逻辑)
│   ├── migration.rs     (迁移页面 UI 逻辑)
│   ├── settings.rs      (设置页面 UI 逻辑)
│   ├── components.rs    (可复用 UI 组件)
│   └── styling.rs       (主题、颜色、尺寸常量)
├── state/
│   ├── mod.rs
│   ├── cache.rs         (缓存管理)
│   ├── ui.rs            (UI 状态)
│   └── tasks.rs         (后台任务管理)
└── utils/
    ├── mod.rs
    ├── format.rs        (格式化函数)
    └── path.rs          (路径处理)
```

**收益：**
- 文件粒度合理，易于定位问题
- 模块化便于测试
- 新团队成员学习成本降低

---

### 🟡 **二级优化（中优先级，建议近期处理）**

#### 4. **错误处理不够一致**
**现状：**
```rust
// 有时候用 Result<T, String>
fn parse_something() -> Result<Plan, String> { ... }

// 有时候用 Option<T> + 单独的 error 字段
app.error: Option<String>

// 有时候用 Vec<failures>
clean::Outcome { failures: Vec<String> }
```

**优化方案：**
```rust
#[derive(Debug, Clone)]
pub enum AppError {
    ScanFailed(String),
    CleanFailed { item: String, reason: String },
    MigrationFailed { phase: &'static str, detail: String },
    FileNotFound(PathBuf),
}

impl Display for AppError { ... }

// 统一使用 Result<T, AppError>
fn scan_build() -> Result<Plan, AppError>
fn run_clean() -> Result<Outcome, AppError>
```

**收益：** 更好的错误定位、一致的错误处理流程

---

#### 5. **缓存策略可进一步优化**
**现状：** `OverviewCache` 只在 `ensure_cache()` 被调用时更新，存在逻辑性检查

**优化方案：**
```rust
// 使用观察者模式或反应式更新
struct CacheInvalidator {
    dirty_flags: BitFlags<CacheDirty>,
}

enum CacheDirty {
    Items,
    Sessions,
    Rows,
    GroupMode,
    AgentFilter,
}

// 状态变化时自动标记
impl Cleaner {
    fn set_group_mode(&mut self, mode: GroupMode) {
        if self.group_mode != mode {
            self.group_mode = mode;
            self.cache.invalidate(CacheDirty::GroupMode | CacheDirty::Rows);
        }
    }
}
```

**收益：** 更清晰的缓存失效时机，减少 bug

---

#### 6. **扫描性能可在大目录场景优化**
**现状：**
- `scan.rs` 中文件遍历和 JSON 解析是串行的
- SQLite 查询没有批量操作优化
- 大型会话库（>50K 条记录）扫描可能较慢

**优化方案：**
```rust
// 使用 rayon 并行遍历
use rayon::prelude::*;

fn scan_agent_dir(path: &Path) -> Result<Vec<Item>, Error> {
    fs::read_dir(path)?
        .par_bridge()  // 并行迭代
        .filter_map(|entry| process_entry(entry).ok())
        .collect()
}

// 批量 SQLite 查询
fn query_all_sessions(conn: &Connection) -> Result<Vec<Session>, Error> {
    let mut stmt = conn.prepare(
        "SELECT id, title FROM sessions WHERE deleted = 0"
    )?;
    
    stmt.query_map([], |row| {
        Ok(Session { id: row.get(0)?, title: row.get(1)? })
    })?
        .collect()
}
```

**收益：** 在大型工作台场景下扫描速度 2-5x 提升

---

#### 7. **命令行参数解析可用标准库优化**
**现状：** 手写参数解析逻辑（见 `main.rs:1902-1951`）

**优化方案：**
```rust
// 引入 clap 或 structopt
use clap::{Parser, Subcommand};

#[derive(Parser)]
#[command(name = "Agent Sweep")]
#[command(about = "智能体会话治理工具", long_about = None)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    List {
        #[arg(long)]
        no_orphans: bool,
    },
    Clean {
        #[arg(long)]
        yes: bool,
        #[arg(long)]
        no_orphans: bool,
    },
    Migrate {
        #[arg(value_name = "DIRECTION")]
        direction: String,
        #[arg(long)]
        yes: bool,
    },
}
```

**收益：** 
- 自动生成帮助信息
- 参数验证更严格
- 代码行数减少 ~50 行

---

### 🟢 **三级优化（低优先级，可作为技术债清理）**

#### 8. **模块间依赖关系可进一步解耦**
**现状：** `migrate.rs` 依赖 `scan.rs`、`t3.rs`、`kettu.rs`，依赖链较深

**优化方案：** 引入中间抽象层减少耦合

---

#### 9. **测试覆盖率可提升**
**现状：** 仅有 1 个集成测试（迁移列表选择保持）

**建议添加：**
- 单元测试：路径验证、JSON 过滤、SQLite 操作
- 集成测试：扫描结果准确性、清理正确性
- 性能测试：大目录场景性能基准

---

#### 10. **文档完善性**
**现状：** 代码注释充分，但架构设计文档缺失

**建议补充：**
- 架构设计文档（模块职责、数据流）
- 扫描流程图
- 迁移算法说明
- 贡献指南

---

## 实施建议

### 第一阶段（1-2 周）
✅ 优化 1、2、3：解构 `main.rs`、简化 `Cleaner` 结构体、统一后台任务管理
- 预期成果：代码行数减少 30-40%，可维护性显著提升

### 第二阶段（2-3 周）
✅ 优化 4、5、6：统一错误处理、改进缓存策略、性能优化
- 预期成果：性能提升 2-5x、错误处理更清晰

### 第三阶段（持续）
✅ 优化 7、8、9、10：参数解析、依赖解耦、测试和文档

---

## 预期收益总结

| 优化项 | 代码简洁性 | 可维护性 | 性能 | 实施难度 |
|--------|----------|--------|------|--------|
| 1. 代码重复消除 | ⬆⬆⬆ | ⬆⬆ | — | 中 |
| 2. 结构体分解 | ⬆⬆⬆ | ⬆⬆⬆ | — | 中 |
| 3. 文件模块化 | ⬆⬆ | ⬆⬆⬆ | — | 中 |
| 4. 错误处理统一 | ⬆ | ⬆⬆ | — | 低 |
| 5. 缓存优化 | ⬆ | ⬆ | ⬆ | 低 |
| 6. 扫描并行化 | — | ⬆ | ⬆⬆⬆ | 高 |
| 7. CLI 框架化 | ⬆⬆ | ⬆ | — | 低 |

**总体预期：**
- 代码规模：-30~40%（从 ~2000 行 main.rs → 多个模块）
- 可维护性：+50%
- 性能：+2-5x（在大型工作台场景）
- 新功能开发速度：+40%

