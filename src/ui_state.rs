//! UI 状态管理，分离于核心逻辑。
//!
//! 包含所有与用户界面展示相关的状态，与清理、扫描、迁移的业务逻辑无关。
//! 该状态模型尚未接入现有 `Cleaner`，暂不参与当前版本构建。

#![allow(dead_code)]

use std::collections::HashSet;

use crate::scan::{Agent, Item};

/// 左侧栏的页面。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Page {
    Overview,
    Migration,
    Settings,
}

/// 分组列表的排列方式。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum GroupMode {
    Agent,
    Kind,
}

/// 概览页的衍生缓存。
///
/// 只在扫描结果或筛选/勾选/分组变化时重算，避免每帧都重新计算。
#[derive(Default, Debug, Clone)]
pub struct OverviewCache {
    pub group_mode: Option<GroupMode>,
    pub agent_filter: Option<Option<Agent>>,
    pub pending_items: Vec<Item>,
    pub sessions: Vec<SessionEntry>,
    pub rows: Vec<RowGroup>,
    pub total: usize,
    pub size: u64,
    pub agents: usize,
}

/// 预览里的一条会话。
#[derive(Clone, Debug)]
pub struct SessionEntry {
    pub agent: Agent,
    pub id: String,
    pub title: String,
    pub t3_title: Option<String>,
}

/// 分组列表里的一行。
#[derive(Clone, Debug)]
pub struct RowGroup {
    pub key: String,
    pub title: String,
    pub tag: &'static str,
    pub note: String,
    pub members: Vec<(Agent, &'static str)>,
    pub agents: Vec<Agent>,
    pub items: Vec<Item>,
}

/// UI 相关的全部状态，与业务逻辑无关。
pub struct UIState {
    /// 当前页面。
    pub page: Page,
    /// 分组方式。
    pub group_mode: GroupMode,
    /// 只看某个智能体；`None` 为全部。
    pub agent_filter: Option<Agent>,
    /// 展开显示明细的分组。
    pub expanded: HashSet<String>,
    /// 不参与清理的分组。
    pub excluded: HashSet<(Agent, &'static str)>,
    /// 上次扫描的时间。
    pub scanned: String,
    /// 概览页缓存。
    pub cache: OverviewCache,
    pub cache_dirty: bool,
}

impl UIState {
    pub fn new() -> Self {
        UIState {
            page: Page::Overview,
            group_mode: GroupMode::Agent,
            agent_filter: None,
            expanded: HashSet::new(),
            excluded: HashSet::new(),
            scanned: String::new(),
            cache: OverviewCache::default(),
            cache_dirty: true,
        }
    }

    /// 检查是否需要更新缓存。
    pub fn should_update_cache(&self, group_mode: GroupMode, agent_filter: Option<Agent>) -> bool {
        self.cache_dirty
            || self.cache.group_mode != Some(group_mode)
            || self.cache.agent_filter != Some(agent_filter)
    }

    /// 标记缓存为脏状态。
    pub fn invalidate_cache(&mut self) {
        self.cache_dirty = true;
    }

    /// 切换分组方式。
    pub fn set_group_mode(&mut self, mode: GroupMode) {
        if self.group_mode != mode {
            self.group_mode = mode;
            self.invalidate_cache();
        }
    }

    /// 设置智能体筛选。
    pub fn set_agent_filter(&mut self, filter: Option<Agent>) {
        if self.agent_filter != filter {
            self.agent_filter = filter;
            self.invalidate_cache();
        }
    }

    /// 切换分组的展开状态。
    pub fn toggle_group(&mut self, key: String) {
        if self.expanded.contains(&key) {
            self.expanded.remove(&key);
        } else {
            self.expanded.insert(key);
        }
    }

    /// 切换分组的排除状态。
    pub fn toggle_group_exclusion(&mut self, group: (Agent, &'static str)) {
        if self.excluded.contains(&group) {
            self.excluded.remove(&group);
        } else {
            self.excluded.insert(group);
        }
        self.invalidate_cache();
    }
}

impl Default for UIState {
    fn default() -> Self {
        Self::new()
    }
}
