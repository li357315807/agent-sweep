//! 改进的 UI 组件，包含优化的动画加载效果。
//! 这些组件尚未接入现有界面，暂不参与当前版本构建。

#![allow(dead_code)]

use crate::animation::{AnimationState, ProgressBar};
use cpui::{Color, Ui};

/// 渲染加载动画条。
pub fn render_loading_bar(
    ui: &mut Ui<'_>,
    text: &str,
    note: &str,
    accent_color: Color,
    animation: &AnimationState,
) {
    ui.row()
        .w_fill()
        .p(12)
        .gap(10)
        .items_center()
        .rounded(10)
        .bg(accent_color.alpha(0.08))
        .children(|ui| {
            // 动画文本图标
            ui.text(animation.text())
                .text_size(16)
                .font_semibold()
                .text_color(accent_color);

            // 文本和进度
            ui.column().w_fill().gap(3).children(|ui| {
                ui.text(text)
                    .text_sm()
                    .font_medium();

                ui.text(note)
                    .text_sm()
                    .muted();
            });

            ui.spacer();

            // 进度条（如果有进度）
            if animation.progress() > 0.0 {
                let pb = ProgressBar::new(15);
                ui.text(pb.render_smooth(animation.progress()))
                    .text_sm()
                    .mono()
                    .muted();
            }
        });
}

/// 渲染带百分比的进度条。
pub fn render_progress_with_percentage(
    ui: &mut Ui<'_>,
    label: &str,
    progress: f32,
    accent_color: Color,
) {
    ui.column().w_fill().gap(6).children(|ui| {
        ui.row().w_fill().items_center().gap(8).children(|ui| {
            ui.text(label)
                .text_sm()
                .font_medium();

            ui.spacer();

            ui.text(format!("{:.0}%", progress * 100.0))
                .text_sm()
                .mono()
                .text_color(accent_color);
        });

        // 进度条
        let pb = ProgressBar::new(30);
        ui.text(pb.render(progress))
            .text_sm()
            .mono();
    });
}

/// 渲染流畅的加载动画（带旋转效果）。
pub fn render_smooth_loading(
    ui: &mut Ui<'_>,
    message: &str,
    accent_color: Color,
) {
    ui.row()
        .w_fill()
        .p(16)
        .gap(12)
        .items_center()
        .rounded(12)
        .bg(accent_color.alpha(0.05))
        .children(|ui| {
            // 旋转加载器
            ui.spinner().size(18);

            ui.text(message)
                .text_sm()
                .font_medium()
                .w_fill();

            ui.spacer();

            // 点点点加载器
            ui.text("…")
                .text_sm()
                .muted();
        });
}

/// 扫描结果为空时的骨架加载动画。
pub fn render_skeleton_loader(ui: &mut Ui<'_>, count: usize) {
    for index in 0..count {
        if index > 0 {
            ui.separator();
        }

        ui.row()
            .w_fill()
            .px(16)
            .py(16)
            .gap(12)
            .items_center()
            .children(|ui| {
                // 图标骨架
                ui.skeleton().w(16).h(16).rounded(4);

                // 文本骨架
                ui.column().w_fill().gap(8).children(|ui| {
                    ui.skeleton().w(260);
                    ui.skeleton().w(150);
                });

                // 计数骨架
                ui.skeleton().w(52);
            });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::animation::AnimationType;

    #[test]
    fn progress_bar_renders() {
        let pb = ProgressBar::new(20);
        let rendered = pb.render(0.5);

        assert!(rendered.contains("50%"));
        assert!(rendered.contains("█"));
    }

    #[test]
    fn progress_bar_smooth_renders() {
        let pb = ProgressBar::new(20);
        let rendered = pb.render_smooth(0.5);

        assert!(rendered.contains("▰"));
        assert!(rendered.contains("▱"));
    }

    #[test]
    fn animation_state_progresses() {
        let mut anim = AnimationState::new(AnimationType::Spinner);

        assert!(anim.is_running());

        anim.set_progress(0.75);
        assert_eq!(anim.progress(), 0.75);

        anim.stop();
        assert!(!anim.is_running());
    }
}

