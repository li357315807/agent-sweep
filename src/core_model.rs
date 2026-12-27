//! 核心业务逻辑模型，与 UI 状态分离。
//!
//! 包含扫描、清理、迁移的结果和参数，但不涉及 UI 展示细节。
//! 该模型尚未接入现有 `Cleaner` 状态，暂不参与当前版本构建。

#![allow(dead_code)]

use crate::migrate;
use crate::scan::{Plan, Roots};

/// 核心的业务逻辑数据。
pub struct CoreModel {
    /// 数据目录和配置。
    pub roots: Roots,
    /// 是否包含孤儿子会话。
    pub include_orphans: bool,
    /// 最新的扫描结果。
    pub plan: Option<Plan>,
    /// 最后一次错误。
    pub error: Option<String>,

    // 迁移相关状态
    pub migrate_direction: migrate::Direction,
    pub migrate_plan: Option<migrate::MigratePlan>,
    pub migrate_message: Option<String>,
    pub migrate_selected: std::collections::HashSet<String>,
    pub migrate_accum: migrate::MigrateOutcome,
    pub migrate_done: usize,
    pub migrate_total: usize,

    // 清理结果
    pub clean_failures: Vec<String>,
}

impl CoreModel {
    pub fn new(roots: Roots, include_orphans: bool) -> Self {
        CoreModel {
            roots,
            include_orphans,
            plan: None,
            error: None,
            migrate_direction: migrate::Direction::T3ToKettu,
            migrate_plan: None,
            migrate_message: None,
            migrate_selected: std::collections::HashSet::new(),
            migrate_accum: migrate::MigrateOutcome::default(),
            migrate_done: 0,
            migrate_total: 0,
            clean_failures: Vec::new(),
        }
    }

    /// 获取当前会参与清理的记录。
    pub fn pending(&self, excluded: &std::collections::HashSet<(crate::scan::Agent, &'static str)>) -> Vec<crate::scan::Item> {
        match &self.plan {
            Some(plan) => plan
                .items
                .iter()
                .filter(|item| !excluded.contains(&item.group()))
                .cloned()
                .collect(),
            None => Vec::new(),
        }
    }

    /// 设置扫描结果。
    pub fn set_plan(&mut self, plan: Plan) {
        self.plan = Some(plan);
        self.error = None;
    }

    /// 设置错误。
    pub fn set_error(&mut self, error: String) {
        self.error = Some(error);
    }

    /// 清除错误。
    pub fn clear_error(&mut self) {
        self.error = None;
    }

    /// 切换孤儿子会话包含状态。
    pub fn toggle_orphans(&mut self) {
        self.include_orphans = !self.include_orphans;
    }
}
