pub mod compiler;
pub mod renderer;
pub mod shader_preview_view;

use gpui::App;
use workspace::Workspace;

pub use shader_preview_view::ShaderPreviewView;
pub use zed_actions::preview::shader::{OpenPreview, OpenPreviewToTheSide};

pub fn init(cx: &mut App) {
    cx.observe_new(|workspace: &mut Workspace, window, cx| {
        if let Some(window) = window {
            ShaderPreviewView::register(workspace, window, cx);
        }
    })
    .detach();
}
