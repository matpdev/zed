use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

use editor::{Editor, EditorEvent};
use gpui::{
    AnyElement, App, AppContext, Context, Entity, EventEmitter, FocusHandle, Focusable,
    ImageSource, InteractiveElement, IntoElement, ParentElement, Render, RenderImage, SharedString,
    Styled, Subscription, WeakEntity, Window, img,
};
use language::BufferEvent;
use parking_lot::Mutex;
use project::Project;
use ui::{
    ActiveTheme, Clickable, Icon, IconButton, IconName, IconSize, Label, LabelCommon, LabelSize,
    h_flex, v_flex,
};
use workspace::item::Item;
use workspace::{Pane, Workspace};
use zed_actions::preview::shader::{OpenPreview, OpenPreviewToTheSide};

use crate::compiler::{compile_to_wgsl, is_supported_shader_path};
use crate::renderer::ShaderGpuRenderer;

pub struct ShaderPreviewView {
    focus_handle: FocusHandle,
    project: Entity<Project>,
    buffer: Entity<language::Buffer>,
    renderer: Arc<Mutex<Option<ShaderGpuRenderer>>>,
    current_image: Option<Arc<RenderImage>>,
    compile_error: Option<String>,
    playing: bool,
    start_time: Instant,
    last_frame_time: Instant,
    paused_elapsed_secs: f32,
    frame_count: f32,
    mouse: [f32; 4],
    render_size: (u32, u32),
    render_in_flight: bool,
    _subscriptions: Vec<Subscription>,
}

impl ShaderPreviewView {
    pub fn register(workspace: &mut Workspace, _window: &mut Window, _cx: &mut Context<Workspace>) {
        workspace.register_action(move |workspace, _: &OpenPreview, window, cx| {
            if let Some(item) = workspace.item_for_action(window, cx)
                && let Some(editor) = item.act_as::<Editor>(cx)
                && Self::is_shader_file(&editor, cx)
                && let Some(pane) = workspace.pane_for_item_id(item.item_id())
            {
                Self::open_preview_in_pane(workspace, editor, pane, window, cx);
            }
        });

        workspace.register_action(move |workspace, _: &OpenPreviewToTheSide, window, cx| {
            if let Some(editor) = Self::resolve_active_shader_editor(workspace, cx) {
                let pane = workspace.active_pane().clone();
                Self::open_preview_to_the_side_of_pane(workspace, editor, pane, window, cx);
            }
        });
    }

    pub fn is_shader_file(editor: &Entity<Editor>, cx: &App) -> bool {
        let Some(buffer) = editor.read(cx).buffer().read(cx).as_singleton() else {
            return false;
        };
        buffer
            .read(cx)
            .file()
            .is_some_and(|file| is_supported_shader_path(file.path().as_std_path()))
    }

    fn resolve_active_shader_editor(workspace: &Workspace, cx: &App) -> Option<Entity<Editor>> {
        let editor = workspace.active_item(cx)?.act_as::<Editor>(cx)?;
        Self::is_shader_file(&editor, cx).then_some(editor)
    }

    pub fn open_preview_in_pane(
        workspace: &mut Workspace,
        editor: Entity<Editor>,
        pane: Entity<Pane>,
        window: &mut Window,
        cx: &mut Context<Workspace>,
    ) {
        let view = Self::create_or_find_preview(workspace, &editor, &pane, window, cx);
        pane.update(cx, |pane, cx| {
            if let Some(index) = pane.index_for_item(&view) {
                pane.activate_item(index, true, true, window, cx);
            } else {
                pane.add_item(Box::new(view), true, true, None, window, cx);
            }
        });
    }

    pub fn open_preview_to_the_side_of_pane(
        workspace: &mut Workspace,
        editor: Entity<Editor>,
        pane: Entity<Pane>,
        window: &mut Window,
        cx: &mut Context<Workspace>,
    ) {
        let view = Self::create_or_find_preview(workspace, &editor, &pane, window, cx);
        let right_pane = workspace.split_pane(
            pane,
            workspace::SplitDirection::Right,
            window,
            cx,
        );
        right_pane.update(cx, |pane, cx| {
            pane.add_item(Box::new(view), true, true, None, window, cx);
        });
    }

    fn create_or_find_preview(
        workspace: &Workspace,
        editor: &Entity<Editor>,
        pane: &Entity<Pane>,
        window: &mut Window,
        cx: &mut App,
    ) -> Entity<Self> {
        let buffer = editor
            .read(cx)
            .buffer()
            .read(cx)
            .as_singleton()
            .expect("shader preview requires singleton buffer");
        let buffer_id = buffer.entity_id();
        if let Some(existing) = pane
            .read(cx)
            .items_of_type::<Self>()
            .find(|view| view.read(cx).buffer.entity_id() == buffer_id)
        {
            return existing;
        }
        let project = workspace.project().clone();
        cx.new(|cx| Self::new(project, editor.clone(), buffer, window, cx))
    }

    fn new(
        project: Entity<Project>,
        editor: Entity<Editor>,
        buffer: Entity<language::Buffer>,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let buffer_sub = cx.subscribe(&buffer, |this, _, event, cx| {
            if matches!(event, BufferEvent::Saved) {
                this.recompile_shader(cx);
            }
        });
        let editor_sub = cx.subscribe(&editor, |this, _, event, cx| {
            if matches!(event, EditorEvent::Saved) {
                this.recompile_shader(cx);
            }
        });

        let mut view = Self {
            focus_handle: cx.focus_handle(),
            project,
            buffer,
            renderer: Arc::new(Mutex::new(None)),
            current_image: None,
            compile_error: None,
            playing: true,
            start_time: Instant::now(),
            last_frame_time: Instant::now(),
            paused_elapsed_secs: 0.0,
            frame_count: 0.0,
            mouse: [0.0; 4],
            render_size: (640, 480),
            render_in_flight: false,
            _subscriptions: vec![buffer_sub, editor_sub],
        };
        view.recompile_shader(cx);
        view
    }

    fn workspace_roots(&self, cx: &App) -> Vec<PathBuf> {
        self.project
            .read(cx)
            .visible_worktrees(cx)
            .map(|worktree| worktree.read(cx).abs_path().to_path_buf())
            .collect()
    }

    fn shader_path(&self, cx: &App) -> Option<PathBuf> {
        let file = self.buffer.read(cx).file()?;
        let worktree = self
            .project
            .read(cx)
            .worktree_for_id(file.worktree_id(cx), cx)?;
        Some(worktree.read(cx).abs_path().join(file.path().as_std_path()))
    }

    fn current_elapsed_secs(&self) -> f32 {
        if self.playing {
            self.paused_elapsed_secs + self.start_time.elapsed().as_secs_f32()
        } else {
            self.paused_elapsed_secs
        }
    }

    fn recompile_shader(&mut self, cx: &mut Context<Self>) {
        let source = self.buffer.read(cx).text();
        let path = self.shader_path(cx);
        let roots = self.workspace_roots(cx);
        let renderer = self.renderer.clone();

        cx.spawn(async move |this: WeakEntity<Self>, cx| {
            let result = cx
                .background_spawn(async move {
                    let wgsl = compile_to_wgsl(&source, path.as_deref(), &roots)?;
                    let mut guard = renderer.lock();
                    if guard.is_none() {
                        *guard = Some(ShaderGpuRenderer::new()?);
                    }
                    if let Some(gpu) = guard.as_mut() {
                        gpu.set_wgsl(&wgsl)?;
                    }
                    anyhow::Ok(())
                })
                .await;

            let _ = this.update(cx, |this, cx| {
                match result {
                    Ok(()) => {
                        this.compile_error = None;
                        this.request_next_frame(cx);
                    }
                    Err(err) => {
                        this.compile_error = Some(err.to_string());
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn request_next_frame(&mut self, cx: &mut Context<Self>) {
        if self.render_in_flight || self.compile_error.is_some() {
            return;
        }
        self.render_in_flight = true;

        let renderer = self.renderer.clone();
        let (width, height) = self.render_size;
        let elapsed = self.current_elapsed_secs();
        let now = Instant::now();
        let delta_time = now.duration_since(self.last_frame_time).as_secs_f32().max(0.0001);
        self.last_frame_time = now;
        let frame = self.frame_count;
        let mouse = self.mouse;

        cx.spawn(async move |this: WeakEntity<Self>, cx| {
            let frame_result = cx
                .background_spawn(async move {
                    let mut guard = renderer.lock();
                    let gpu = guard
                        .as_mut()
                        .ok_or_else(|| anyhow::anyhow!("Renderer not initialized"))?;
                    gpu.render_frame(width, height, elapsed, delta_time, frame, mouse)
                })
                .await;

            let _ = this.update(cx, |this, cx| {
                this.render_in_flight = false;
                match frame_result {
                    Ok(image) => {
                        this.current_image = Some(image);
                        this.frame_count += 1.0;
                    }
                    Err(err) => {
                        this.compile_error = Some(err.to_string());
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn toggle_play(&mut self, cx: &mut Context<Self>) {
        if self.playing {
            self.paused_elapsed_secs = self.current_elapsed_secs();
            self.playing = false;
        } else {
            let now = Instant::now();
            self.start_time = now;
            self.last_frame_time = now;
            self.playing = true;
            self.request_next_frame(cx);
        }
        cx.notify();
    }

    fn reset_time(&mut self, cx: &mut Context<Self>) {
        self.paused_elapsed_secs = 0.0;
        self.frame_count = 0.0;
        let now = Instant::now();
        self.start_time = now;
        self.last_frame_time = now;
        self.request_next_frame(cx);
        cx.notify();
    }
}

impl Focusable for ShaderPreviewView {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl EventEmitter<()> for ShaderPreviewView {}

impl Render for ShaderPreviewView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.playing && self.compile_error.is_none() {
            let view = cx.entity().downgrade();
            window.on_next_frame(move |_window, cx| {
                let _ = view.update(cx, |this, cx| {
                    if this.playing {
                        this.request_next_frame(cx);
                    }
                });
            });
        }

        let elapsed = self.current_elapsed_secs();
        let status_label = if self.compile_error.is_some() {
            "Error"
        } else if self.playing {
            "Live"
        } else {
            "Paused"
        };

        let toolbar = h_flex()
            .w_full()
            .px_3()
            .py_1()
            .gap_2()
            .justify_between()
            .border_b_1()
            .border_color(cx.theme().colors().border)
            .bg(cx.theme().colors().toolbar_background)
            .child(
                h_flex()
                    .gap_1()
                    .child(
                        IconButton::new(
                            "shader-play-pause",
                            if self.playing {
                                IconName::DebugPause
                            } else {
                                IconName::PlayFilled
                            },
                        )
                        .icon_size(IconSize::Small)
                        .on_click(cx.listener(|this, _, _, cx| this.toggle_play(cx))),
                    )
                    .child(
                        IconButton::new("shader-reset", IconName::RotateCcw)
                            .icon_size(IconSize::Small)
                            .on_click(cx.listener(|this, _, _, cx| this.reset_time(cx))),
                    )
                    .child(
                        IconButton::new("shader-reload", IconName::ArrowCircle)
                            .icon_size(IconSize::Small)
                            .on_click(cx.listener(|this, _, _, cx| this.recompile_shader(cx))),
                    ),
            )
            .child(
                h_flex()
                    .gap_3()
                    .child(Label::new(format!("{elapsed:.2}s")).size(LabelSize::Small))
                    .child(
                        Label::new(format!("{}x{}", self.render_size.0, self.render_size.1))
                            .size(LabelSize::Small),
                    )
                    .child(Label::new(status_label).size(LabelSize::Small)),
            );

        let content: AnyElement = if let Some(err) = &self.compile_error {
            v_flex()
                .flex_1()
                .p_4()
                .gap_2()
                .bg(cx.theme().colors().editor_background)
                .child(Label::new("Shader Compile Error").size(LabelSize::Large))
                .child(Label::new(err.clone()).size(LabelSize::Small))
                .into_any_element()
        } else if let Some(image) = &self.current_image {
            img(ImageSource::Render(image.clone()))
                .w_full()
                .flex_1()
                .into_any_element()
        } else {
            v_flex()
                .flex_1()
                .items_center()
                .justify_center()
                .child(Label::new("Compiling shader...").size(LabelSize::Small))
                .into_any_element()
        };

        v_flex()
            .id("shader-preview")
            .track_focus(&self.focus_handle)
            .size_full()
            .bg(cx.theme().colors().editor_background)
            .child(toolbar)
            .child(content)
    }
}

impl Item for ShaderPreviewView {
    type Event = ();

    fn tab_icon(&self, _window: &Window, _cx: &App) -> Option<Icon> {
        Some(Icon::new(IconName::PlayFilled))
    }

    fn tab_content_text(&self, _detail: usize, cx: &App) -> SharedString {
        self.buffer
            .read(cx)
            .file()
            .map(|file| format!("Shader: {}", file.file_name(cx)).into())
            .unwrap_or_else(|| "Shader Preview".into())
    }

    fn telemetry_event_text(&self) -> Option<&'static str> {
        Some("shader preview: open")
    }

    fn to_item_events(_event: &Self::Event, _f: &mut dyn FnMut(workspace::item::ItemEvent)) {}
}
