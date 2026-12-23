use std::sync::Arc;

use anyhow::{Result, anyhow};
use extension::{ExtensionHostProxy, ExtensionSelectionItem, ExtensionUiProxy};
use futures::channel::oneshot;
use fuzzy::{StringMatch, StringMatchCandidate};
use gpui::{
    App, Context, DismissEvent, Entity, EventEmitter, FocusHandle, Focusable, Render,
    Subscription, Task, Window,
};
use picker::{Picker, PickerDelegate};
use ui::{HighlightedLabel, ListItem, ListItemSpacing, prelude::*};
use workspace::{ModalView, MultiWorkspace};

pub(crate) fn register_ui_proxy(cx: &mut App) {
    ExtensionHostProxy::default_global(cx).register_ui_proxy(DebuggerUiExtensionProxy);
}

struct DebuggerUiExtensionProxy;

impl ExtensionUiProxy for DebuggerUiExtensionProxy {
    fn prompt_selection(
        &self,
        title: String,
        items: Vec<ExtensionSelectionItem>,
        cx: &mut App,
    ) -> Task<Result<Option<String>>> {
        let window_handle = cx
            .active_window()
            .and_then(|window| window.downcast::<MultiWorkspace>())
            .or_else(|| {
                cx.windows()
                    .into_iter()
                    .find_map(|window| window.downcast::<MultiWorkspace>())
            });

        let Some(window_handle) = window_handle else {
            return Task::ready(Err(anyhow!("No active workspace window found")));
        };

        let (sender, receiver) = oneshot::channel();
        let update_result = window_handle.update(cx, |multi_workspace, window, cx| {
            let workspace = multi_workspace.workspace().clone();
            workspace.update(cx, |workspace, cx| {
                workspace.toggle_modal(window, cx, |window, cx| {
                    SelectionModal::new(title, items, sender, window, cx)
                });
            });
        });

        if let Err(error) = update_result {
            return Task::ready(Err(anyhow!("Failed to open selection modal: {error}")));
        }

        cx.background_spawn(async move { Ok(receiver.await.unwrap_or(None)) })
    }
}

struct SelectionModal {
    picker: Entity<Picker<SelectionModalDelegate>>,
    _subscription: Subscription,
}

impl SelectionModal {
    fn new(
        title: String,
        items: Vec<ExtensionSelectionItem>,
        sender: oneshot::Sender<Option<String>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let picker = cx.new(|cx| {
            Picker::uniform_list(
                SelectionModalDelegate::new(title, items, sender),
                window,
                cx,
            )
        });
        Self {
            _subscription: cx.subscribe(&picker, |_, _, _, cx| {
                cx.emit(DismissEvent);
            }),
            picker,
        }
    }
}

impl Render for SelectionModal {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        v_flex()
            .key_context("SelectionModal")
            .track_focus(&self.focus_handle(cx))
            .w(rems(34.))
            .child(self.picker.clone())
    }
}

impl EventEmitter<DismissEvent> for SelectionModal {}

impl Focusable for SelectionModal {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.picker.read(cx).focus_handle(cx)
    }
}

impl ModalView for SelectionModal {}

struct SelectionModalDelegate {
    placeholder_text: Arc<str>,
    items: Arc<[ExtensionSelectionItem]>,
    matches: Vec<StringMatch>,
    selected_index: usize,
    sender: Option<oneshot::Sender<Option<String>>>,
}

impl SelectionModalDelegate {
    fn new(
        title: String,
        items: Vec<ExtensionSelectionItem>,
        sender: oneshot::Sender<Option<String>>,
    ) -> Self {
        let matches = items
            .iter()
            .enumerate()
            .map(|(index, item)| StringMatch {
                candidate_id: index,
                score: 0.0,
                positions: Vec::new(),
                string: item.label.clone(),
            })
            .collect();
        Self {
            placeholder_text: Arc::from(title),
            items: Arc::from(items),
            matches,
            selected_index: 0,
            sender: Some(sender),
        }
    }
}

impl Drop for SelectionModalDelegate {
    fn drop(&mut self) {
        if let Some(sender) = self.sender.take() {
            sender.send(None).ok();
        }
    }
}

impl PickerDelegate for SelectionModalDelegate {
    type ListItem = ListItem;

    fn name() -> &'static str {
        "selection modal"
    }

    fn match_count(&self) -> usize {
        self.matches.len()
    }

    fn selected_index(&self) -> usize {
        self.selected_index
    }

    fn set_selected_index(
        &mut self,
        ix: usize,
        _window: &mut Window,
        _: &mut Context<Picker<Self>>,
    ) {
        self.selected_index = ix;
    }

    fn placeholder_text(&self, _window: &mut Window, _cx: &mut App) -> Arc<str> {
        self.placeholder_text.clone()
    }

    fn update_matches(
        &mut self,
        query: String,
        _window: &mut Window,
        cx: &mut Context<Picker<Self>>,
    ) -> Task<()> {
        let items = self.items.clone();
        cx.spawn(async move |this, cx| {
            let candidates = Arc::new(
                items
                    .iter()
                    .enumerate()
                    .map(|(id, item)| {
                        let text = match &item.detail {
                            Some(detail) => format!("{} {}", item.label, detail),
                            None => item.label.clone(),
                        };
                        StringMatchCandidate::new(id, &text)
                    })
                    .collect::<Vec<_>>(),
            );
            let matches = fuzzy::match_strings(
                candidates,
                &query,
                true,
                true,
                100,
                Default::default(),
                cx.background_executor().clone(),
            )
            .await;

            this.update(cx, |this, _| {
                let delegate = &mut this.delegate;
                delegate.matches = matches;
                if delegate.matches.is_empty() {
                    delegate.selected_index = 0;
                } else {
                    delegate.selected_index =
                        delegate.selected_index.min(delegate.matches.len() - 1);
                }
            })
            .ok();
        })
    }

    fn confirm(&mut self, _secondary: bool, _window: &mut Window, cx: &mut Context<Picker<Self>>) {
        let selected_id = self
            .matches
            .get(self.selected_index)
            .and_then(|current_match| self.items.get(current_match.candidate_id))
            .map(|item| item.id.clone());

        if let Some(sender) = self.sender.take() {
            sender.send(selected_id).ok();
        }
        cx.emit(DismissEvent);
    }

    fn dismissed(&mut self, _window: &mut Window, cx: &mut Context<Picker<Self>>) {
        if let Some(sender) = self.sender.take() {
            sender.send(None).ok();
        }
        cx.emit(DismissEvent);
    }

    fn render_match(
        &self,
        ix: usize,
        selected: bool,
        _window: &mut Window,
        _cx: &mut Context<Picker<Self>>,
    ) -> Option<Self::ListItem> {
        let hit = self.matches.get(ix)?;
        let item = self.items.get(hit.candidate_id)?;
        Some(
            ListItem::new(ix)
                .inset(true)
                .spacing(ListItemSpacing::Sparse)
                .toggle_state(selected)
                .child(
                    v_flex()
                        .child(HighlightedLabel::new(
                            item.label.clone(),
                            hit.positions.clone(),
                        ))
                        .when_some(item.detail.clone(), |this, detail| {
                            this.child(Label::new(detail).size(LabelSize::Small).color(Color::Muted))
                        }),
                ),
        )
    }
}
