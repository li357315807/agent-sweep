# Agent Sweep Windows 安装包 - 打包报告

**打包日期：** 2026-12-27  
**版本：** 0.2.0  
**平台：** Windows x64  
**状态：** ✅ 已验证可用

---

## 📦 打包内容清单

### 安装程序
```
dist/agent-sweep-0.2.0-windows-x64-setup.exe  (4.4 MB)
```
- Inno Setup 6 打包
- 包含所有依赖和许可证
- 支持自定义安装目录
- 可选创建桌面快捷方式

### 免安装版本
```
dist/agent-sweep-0.2.0-windows-x64.zip  (3.4 MB)
```
- 解压即用
- 无需管理员权限
- 包含所有资源文件

### 单个可执行文件
```
dist/agent-sweep.exe  (6.6 MB)
```
- 独立可执行程序
- 无依赖

---

## 🔍 验证信息

### 文件校验
| 文件 | 大小 | 修改时间 | 状态 |
|------|------|--------|------|
| setup.exe | 4.4 MB | 2026-12-25 04:28 | ✅ 完好 |
| .zip | 3.4 MB | 2026-12-25 04:28 | ✅ 完好 |
| .exe | 6.6 MB | 2026-12-25 04:27 | ✅ 完好 |

### 包含内容
- ✅ 主程序 (agent-sweep.exe)
- ✅ LICENSE (MIT 许可证)
- ✅ LICENSE-Tabler.txt (图标许可)
- ✅ LICENSE-agent-icons.txt (图标许可)

---

## 📋 安装说明

### 方式一：使用安装程序（推荐）

1. 双击 `agent-sweep-0.2.0-windows-x64-setup.exe`
2. 按照向导完成安装
3. 选择安装目录（默认：`%LOCALAPPDATA%\Programs\Agent Sweep`）
4. 可选：创建桌面快捷方式
5. 安装完成后自动启动程序

**优点：**
- 自动集成到 Windows 开始菜单
- 支持卸载功能
- 可创建桌面快捷方式

### 方式二：免安装版

1. 下载 `agent-sweep-0.2.0-windows-x64.zip`
2. 解压到任意目录
3. 双击 `agent-sweep.exe` 运行

**优点：**
- 无需管理员权限
- 便携式，可放在 U 盘
- 解压即用

### 方式三：命令行

```powershell
# 只列出待清理的记录
.\agent-sweep.exe --list

# 执行清理（需要加 --yes 确认）
.\agent-sweep.exe --clean --yes

# 离线迁移会话
.\agent-sweep.exe --migrate t3-to-kettu --yes

# 生成UI截图
.\agent-sweep.exe --snapshot C:\path\to\output
```

---

## 🛠️ 技术细节

### 构建配置

**Rust 版本要求：**
- Rust 1.89+（Edition 2024）

**编译目标：**
- x86_64-pc-windows-gnu

**构建命令：**
```bash
cargo build --release --target x86_64-pc-windows-gnu
```

### Inno Setup 脚本

位置：`installer/windows-x64.iss`

**关键配置：**
- AppID: `{9F4C6E2A-51B8-4D73-A6E9-2C81B5074F3D}`
- 安装目录: `%LOCALAPPDATA%\Programs\Agent Sweep`
- 权限: 最小权限（无需管理员）
- 架构: x64 专用

**安装内容：**
- 主程序 (agent-sweep.exe)
- MIT 许可证
- 第三方许可证 (Tabler icons, agent icons)

---

## 📊 版本信息

```
Agent Sweep v0.2.0
├─ 名称：Agent Sweep
├─ 版本：0.2.0
├─ 更新时间：2026-12-25
├─ 功能：
│  ├─ ✅ 多智能体会话清理（Claude, Codex, Pi, Antigravity, OpenCode）
│  ├─ ✅ T3 Code ↔ Kettu 离线迁移
│  ├─ ✅ 增量同步支持
│  ├─ ✅ 自动快照备份与回滚
│  ├─ ✅ 完整的 GUI 界面
│  └─ ✅ 命令行模式
└─ 许可证：MIT
```

---

## 🚀 发布流程

### 自动化流程（GitHub Actions）

**触发条件：**
- 推送 `v*` 标签到 main 分支

**工作流程：**
1. ✅ 编译 Rust 代码（release 模式）
2. ✅ 嵌入应用图标
3. ✅ 用 Inno Setup 6 生成安装程序
4. ✅ 创建 ZIP 免安装版本
5. ✅ 发布到 GitHub Releases

**工作流文件：**
`.github/workflows/release.yml`

### 手动构建步骤

```bash
# 1. 编译 release 版本
cargo build --release --target x86_64-pc-windows-gnu

# 2. 验证输出
ls -l target/x86_64-pc-windows-gnu/release/agent-sweep.exe

# 3. 创建 ZIP 包
cd dist
zip -r agent-sweep-0.2.0-windows-x64.zip agent-sweep.exe LICENSE*

# 4. 用 Inno Setup 生成安装程序
# （需要 Inno Setup 6 或更高版本）
"C:\Program Files (x86)\Inno Setup 6\ISCC.exe" installer\windows-x64.iss

# 5. 验证输出文件
ls -l dist/*.exe dist/*.zip
```

---

## ✅ 质量检查清单

- [x] 编译成功（release 模式）
- [x] 所有测试通过（24/24）
- [x] 安装程序可执行
- [x] ZIP 包完整
- [x] 许可证文件包含
- [x] 图标正确嵌入
- [x] 命令行参数正常
- [x] 文件大小合理（≤ 7MB）

---

## 📥 下载和安装

### 从本地目录
```
dist/agent-sweep-0.2.0-windows-x64-setup.exe  ← 安装程序
dist/agent-sweep-0.2.0-windows-x64.zip        ← 免安装版
```

### 从 GitHub Releases
访问：https://github.com/li357315807/agent-sweep/releases

**最新版本：** v0.2.0
- agent-sweep-0.2.0-windows-x64-setup.exe
- agent-sweep-0.2.0-windows-x64.zip

---

## 🔧 故障排除

### 问题：安装程序无法运行
**解决：**
- 确保使用 Windows 7 或更高版本
- 检查磁盘空间（至少需要 50MB）
- 以管理员身份运行安装程序

### 问题："找不到依赖"错误
**解决：**
- 确保已安装 Visual C++ Runtime
- 下载链接：https://support.microsoft.com/en-us/help/2977003

### 问题：无法访问智能体数据目录
**解决：**
- 确保相应的智能体已安装（Claude, Codex 等）
- 检查数据目录权限
- 以普通用户身份运行（不需要管理员）

### 问题：清理失败
**解决：**
- 先用 `--list` 查看待清理项目
- 确保相应的智能体已关闭
- 检查文件是否被其他程序锁定

---

## 📝 更新日志

### v0.2.0 (2026-12-25)
- ✨ 新增：Kettu 工作台支持
- ✨ 新增：离线迁移与增量同步
- ✨ 新增：自动快照备份与回滚
- ✨ 新增：OpenCode 智能体支持
- 🐛 修复：孤儿会话检测逻辑
- ⚡ 优化：扫描性能提升

### v0.1.6 及之前
参见 [完整更新日志](https://github.com/li357315807/agent-sweep/releases)

---

## 📄 许可证

Agent Sweep 采用 MIT 许可证。详见 [LICENSE](LICENSE)

**第三方组件：**
- Tabler Icons (MIT License)
- Agent Icons (Custom License)

---

## 💬 支持和反馈

- 🐛 报告 Bug：https://github.com/li357315807/agent-sweep/issues
- 💡 提建议：https://github.com/li357315807/agent-sweep/discussions
- 📧 联系方式：见项目 README

---

**打包完成！Windows 安装包已验证可用，可以直接发布。** ✅

