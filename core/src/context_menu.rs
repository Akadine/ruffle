//! Structure holding the temporary state of an open context menu.
//!
//! The context menu items and callbacks set to `object.menu`
//! are stored aside when the menu is open. This way the context menu
//! items work even if the movie changed `object.menu` in the meantime.

use crate::avm1;
use crate::avm2;
use crate::context::UpdateContext;
use crate::display_object::{DisplayObject, InteractiveObject};
use crate::display_object::{EditText, Stage};
use crate::events::TextControlCode;
use crate::i18n::core_text;
use crate::player_state::{
    DisplayObjectPathAnchor, DisplayObjectPathKind, DisplayObjectPathSnapshot, NodeId,
    PlayerStateGraphBuilder, PlayerStateGraphError, PlayerStateRestoreError, RestoredPlayerGraph,
    RuntimeNodeRecord,
};
use gc_arena::Collect;
use ruffle_render::quality::StageQuality;

#[derive(Clone, Collect, Default)]
#[collect(no_drop)]
pub struct ContextMenuState<'gc> {
    #[collect(require_static)]
    info: Vec<ContextMenuItem>,
    callbacks: Vec<ContextMenuCallback<'gc>>,
    object: Option<DisplayObject<'gc>>,
}

impl<'gc> ContextMenuState<'gc> {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn push(&mut self, item: ContextMenuItem, callback: ContextMenuCallback<'gc>) {
        self.info.push(item);
        self.callbacks.push(callback);
    }

    pub fn info(&self) -> &Vec<ContextMenuItem> {
        &self.info
    }

    pub fn callback(&self, index: usize) -> &ContextMenuCallback<'gc> {
        &self.callbacks[index]
    }

    pub fn get_display_object(&self) -> Option<DisplayObject<'gc>> {
        self.object
    }

    pub fn set_display_object(&mut self, object: Option<DisplayObject<'gc>>) {
        self.object = object;
    }

    /// Capture menu items and callback identities into the Player graph.
    pub(crate) fn snapshot(
        &self,
        context: &mut UpdateContext<'gc>,
        graph: &mut PlayerStateGraphBuilder,
    ) -> Result<ContextMenuStateSnapshot, PlayerStateGraphError> {
        if self.info.len() != self.callbacks.len() || self.info.len() > 4096 {
            return Err(PlayerStateGraphError::UnsupportedRuntimeNode);
        }
        let object = self.object.map(crate::loader::snapshot_display_object_path);
        let mut callbacks = Vec::with_capacity(self.callbacks.len());
        for callback in &self.callbacks {
            callbacks.push(match callback {
                ContextMenuCallback::Zoom => ContextMenuCallbackSnapshot::Zoom,
                ContextMenuCallback::QualityLow => ContextMenuCallbackSnapshot::QualityLow,
                ContextMenuCallback::QualityMedium => ContextMenuCallbackSnapshot::QualityMedium,
                ContextMenuCallback::QualityHigh => ContextMenuCallbackSnapshot::QualityHigh,
                ContextMenuCallback::Play => ContextMenuCallbackSnapshot::Play,
                ContextMenuCallback::Loop => ContextMenuCallbackSnapshot::Loop,
                ContextMenuCallback::Rewind => ContextMenuCallbackSnapshot::Rewind,
                ContextMenuCallback::Forward => ContextMenuCallbackSnapshot::Forward,
                ContextMenuCallback::Back => ContextMenuCallbackSnapshot::Back,
                ContextMenuCallback::Print => ContextMenuCallbackSnapshot::Print,
                ContextMenuCallback::Avm1 { item, callback } => {
                    let item_node = item.snapshot_node(context.gc_context, graph)?;
                    let callback_node = callback.snapshot_node(context.gc_context, graph)?;
                    graph.add_root(item_node);
                    graph.add_root(callback_node);
                    ContextMenuCallbackSnapshot::Avm1 {
                        item_node,
                        callback_node,
                    }
                }
                ContextMenuCallback::Avm2 { item } => {
                    let item_node =
                        avm2::player_state::snapshot_object_root(*item, context, graph)?;
                    graph.add_root(item_node);
                    ContextMenuCallbackSnapshot::Avm2 { item_node }
                }
                ContextMenuCallback::TextControl { code, text } => {
                    ContextMenuCallbackSnapshot::TextControl {
                        code: *code,
                        display_path: crate::loader::snapshot_display_object_path((*text).into()),
                    }
                }
            });
        }
        Ok(ContextMenuStateSnapshot {
            info: self.info.clone(),
            callbacks,
            object,
        })
    }

    pub fn build_builtin_items(
        &mut self,
        item_flags: BuiltInItemFlags,
        context: &mut UpdateContext<'gc>,
    ) {
        let stage = context.stage;
        let language = &context.ui.language();

        // When a text field is focused and the mouse is hovering it,
        // show the copy/paste menu.
        if let Some(text) = context.focus_tracker.get_as_edit_text()
            && InteractiveObject::option_ptr_eq(context.mouse_data.hovered, Some(text.into()))
        {
            self.build_text_items(text, context);
            return;
        }

        let Some(root_mc) = stage.root_clip().and_then(|c| c.as_movie_clip()) else {
            return;
        };
        if item_flags.play {
            let is_playing_root_movie = root_mc.playing();
            self.push(
                ContextMenuItem {
                    enabled: true,
                    separator_before: true,
                    caption: core_text(language, "context-menu-play"),
                    checked: is_playing_root_movie,
                },
                ContextMenuCallback::Play,
            );
        }
        if item_flags.rewind {
            let is_first_frame = root_mc.current_frame() <= 1;
            self.push(
                ContextMenuItem {
                    enabled: !is_first_frame,
                    separator_before: true,
                    caption: core_text(language, "context-menu-rewind"),
                    checked: false,
                },
                ContextMenuCallback::Rewind,
            );
        }
        if item_flags.forward_and_back {
            let is_first_frame = root_mc.current_frame() <= 1;
            self.push(
                ContextMenuItem {
                    enabled: true,
                    separator_before: false,
                    caption: core_text(language, "context-menu-forward"),
                    checked: false,
                },
                ContextMenuCallback::Forward,
            );
            self.push(
                ContextMenuItem {
                    enabled: !is_first_frame,
                    separator_before: false,
                    caption: core_text(language, "context-menu-back"),
                    checked: false,
                },
                ContextMenuCallback::Back,
            );
        }
        if item_flags.quality {
            // TODO: This should be a submenu, but at time of writing those aren't supported
            self.push(
                ContextMenuItem {
                    enabled: stage.quality() != StageQuality::Low,
                    separator_before: true,
                    checked: stage.quality() == StageQuality::Low,
                    caption: core_text(language, "context-menu-quality-low"),
                },
                ContextMenuCallback::QualityLow,
            );
            self.push(
                ContextMenuItem {
                    enabled: stage.quality() != StageQuality::Medium,
                    separator_before: false,
                    checked: stage.quality() == StageQuality::Medium,
                    caption: core_text(language, "context-menu-quality-medium"),
                },
                ContextMenuCallback::QualityMedium,
            );
            self.push(
                ContextMenuItem {
                    enabled: stage.quality() != StageQuality::High,
                    separator_before: false,
                    checked: stage.quality() == StageQuality::High,
                    caption: core_text(language, "context-menu-quality-high"),
                },
                ContextMenuCallback::QualityHigh,
            );
        }
    }

    fn build_text_items(&mut self, text: EditText<'gc>, context: &mut UpdateContext<'gc>) {
        let language = &context.ui.language();
        self.push(
            ContextMenuItem {
                enabled: text.is_text_control_applicable(TextControlCode::Cut, context),
                separator_before: true,
                caption: core_text(language, "context-menu-cut"),
                checked: false,
            },
            ContextMenuCallback::TextControl {
                code: TextControlCode::Cut,
                text,
            },
        );
        self.push(
            ContextMenuItem {
                enabled: text.is_text_control_applicable(TextControlCode::Copy, context),
                separator_before: false,
                caption: core_text(language, "context-menu-copy"),
                checked: false,
            },
            ContextMenuCallback::TextControl {
                code: TextControlCode::Copy,
                text,
            },
        );
        self.push(
            ContextMenuItem {
                enabled: text.is_text_control_applicable(TextControlCode::Paste, context),
                separator_before: false,
                caption: core_text(language, "context-menu-paste"),
                checked: false,
            },
            ContextMenuCallback::TextControl {
                code: TextControlCode::Paste,
                text,
            },
        );
        self.push(
            ContextMenuItem {
                enabled: text.is_text_control_applicable(TextControlCode::Delete, context),
                separator_before: false,
                caption: core_text(language, "context-menu-delete"),
                checked: false,
            },
            ContextMenuCallback::TextControl {
                code: TextControlCode::Delete,
                text,
            },
        );
        self.push(
            ContextMenuItem {
                enabled: text.is_text_control_applicable(TextControlCode::SelectAll, context),
                separator_before: true,
                caption: core_text(language, "context-menu-select-all"),
                checked: false,
            },
            ContextMenuCallback::TextControl {
                code: TextControlCode::SelectAll,
                text,
            },
        );
    }
}

#[derive(Clone, Debug, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct ContextMenuItem {
    pub enabled: bool,
    #[cfg_attr(feature = "serde", serde(rename = "separatorBefore"))]
    pub separator_before: bool,
    pub checked: bool,
    pub caption: String,
}

/// Serializable state for an open context menu and its retained callbacks.
#[derive(Clone, Debug, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct ContextMenuStateSnapshot {
    info: Vec<ContextMenuItem>,
    callbacks: Vec<ContextMenuCallbackSnapshot>,
    object: Option<DisplayObjectPathSnapshot>,
}

/// Callback identity stored without arena pointers.
#[derive(Clone, Debug, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
enum ContextMenuCallbackSnapshot {
    Zoom,
    QualityLow,
    QualityMedium,
    QualityHigh,
    Play,
    Loop,
    Rewind,
    Forward,
    Back,
    Print,
    Avm1 {
        item_node: NodeId,
        callback_node: NodeId,
    },
    Avm2 {
        item_node: NodeId,
    },
    TextControl {
        code: TextControlCode,
        display_path: DisplayObjectPathSnapshot,
    },
}

impl ContextMenuStateSnapshot {
    pub(crate) fn is_valid(&self) -> bool {
        fn valid_path(path: &DisplayObjectPathSnapshot) -> bool {
            path.anchor == DisplayObjectPathAnchor::Stage
                && path.segments.len() <= 512
                && path.segments.iter().all(|segment| {
                    segment.kind != DisplayObjectPathKind::Other
                        && segment
                            .name
                            .as_ref()
                            .is_none_or(|name| name.to_wstring().is_some())
                })
        }

        self.info.len() <= 4096
            && self.info.len() == self.callbacks.len()
            && self.info.iter().all(|item| item.caption.len() <= 65_536)
            && self.object.as_ref().is_none_or(valid_path)
            && self.callbacks.iter().all(|callback| match callback {
                ContextMenuCallbackSnapshot::Avm1 { .. } => true,
                ContextMenuCallbackSnapshot::Avm2 { .. } => true,
                ContextMenuCallbackSnapshot::TextControl { display_path, .. } => {
                    valid_path(display_path)
                        && display_path
                            .segments
                            .last()
                            .is_some_and(|segment| segment.kind == DisplayObjectPathKind::Text)
                }
                _ => true,
            })
    }

    pub(crate) fn root_node_ids(&self) -> Vec<NodeId> {
        self.callbacks
            .iter()
            .flat_map(|callback| match callback {
                ContextMenuCallbackSnapshot::Avm1 {
                    item_node,
                    callback_node,
                } => vec![*item_node, *callback_node],
                ContextMenuCallbackSnapshot::Avm2 { item_node } => vec![*item_node],
                _ => Vec::new(),
            })
            .collect()
    }

    /// Verify callback graph roots can be reconstructed as the archived AVM
    /// object family before Player restore begins mutating its runtime.
    pub(crate) fn has_valid_node_types(&self, nodes: &[RuntimeNodeRecord]) -> bool {
        let is_type = |id: NodeId, prefix: &str| {
            nodes
                .iter()
                .find(|node| node.id == id)
                .is_some_and(|node| node.type_tag.starts_with(prefix))
        };
        self.callbacks.iter().all(|callback| match callback {
            ContextMenuCallbackSnapshot::Avm1 {
                item_node,
                callback_node,
            } => is_type(*item_node, "avm1.") && is_type(*callback_node, "avm1."),
            ContextMenuCallbackSnapshot::Avm2 { item_node } => is_type(*item_node, "ruffle.avm2."),
            _ => true,
        })
    }

    /// Recreate callbacks after the archived runtime graph and Stage are restored.
    pub(crate) fn restore<'gc>(
        &self,
        context: &mut UpdateContext<'gc>,
        graph: &RestoredPlayerGraph<'gc>,
    ) -> Result<ContextMenuState<'gc>, PlayerStateRestoreError> {
        if !self.is_valid() {
            return Err(PlayerStateRestoreError::InvalidNodeData);
        }
        let object = self
            .object
            .as_ref()
            .map(|path| {
                crate::loader::resolve_display_object_path(
                    path,
                    DisplayObject::Stage(context.stage),
                    None,
                )
                .ok_or(PlayerStateRestoreError::UnsupportedRuntimeNode)
            })
            .transpose()?;
        let mut restored = ContextMenuState::new();
        restored.set_display_object(object);
        for (item, callback) in self.info.iter().zip(&self.callbacks) {
            let callback = match callback {
                ContextMenuCallbackSnapshot::Zoom => ContextMenuCallback::Zoom,
                ContextMenuCallbackSnapshot::QualityLow => ContextMenuCallback::QualityLow,
                ContextMenuCallbackSnapshot::QualityMedium => ContextMenuCallback::QualityMedium,
                ContextMenuCallbackSnapshot::QualityHigh => ContextMenuCallback::QualityHigh,
                ContextMenuCallbackSnapshot::Play => ContextMenuCallback::Play,
                ContextMenuCallbackSnapshot::Loop => ContextMenuCallback::Loop,
                ContextMenuCallbackSnapshot::Rewind => ContextMenuCallback::Rewind,
                ContextMenuCallbackSnapshot::Forward => ContextMenuCallback::Forward,
                ContextMenuCallbackSnapshot::Back => ContextMenuCallback::Back,
                ContextMenuCallbackSnapshot::Print => ContextMenuCallback::Print,
                ContextMenuCallbackSnapshot::Avm1 {
                    item_node,
                    callback_node,
                } => ContextMenuCallback::Avm1 {
                    item: avm1::Object::from_snapshot_node(graph, *item_node)?,
                    callback: avm1::Object::from_snapshot_node(graph, *callback_node)?,
                },
                ContextMenuCallbackSnapshot::Avm2 { item_node } => ContextMenuCallback::Avm2 {
                    item: avm2::player_state::restore_object_root(graph, *item_node)?,
                },
                ContextMenuCallbackSnapshot::TextControl { code, display_path } => {
                    let Some(DisplayObject::EditText(text)) =
                        crate::loader::resolve_display_object_path(
                            display_path,
                            DisplayObject::Stage(context.stage),
                            None,
                        )
                    else {
                        return Err(PlayerStateRestoreError::UnsupportedRuntimeNode);
                    };
                    ContextMenuCallback::TextControl { code: *code, text }
                }
            };
            restored.push(item.clone(), callback);
        }
        Ok(restored)
    }
}

#[derive(Clone, Collect)]
#[collect(no_drop)]
pub enum ContextMenuCallback<'gc> {
    Zoom,
    QualityLow,
    QualityMedium,
    QualityHigh,
    Play,
    Loop,
    Rewind,
    Forward,
    Back,
    Print,
    Avm1 {
        item: avm1::Object<'gc>,
        callback: avm1::Object<'gc>,
    },
    Avm2 {
        item: avm2::Object<'gc>,
    },
    TextControl {
        #[collect(require_static)]
        code: TextControlCode,
        text: EditText<'gc>,
    },
}

pub struct BuiltInItemFlags {
    pub forward_and_back: bool,
    pub loop_: bool,
    pub play: bool,
    pub print: bool,
    pub quality: bool,
    pub rewind: bool,
    pub save: bool,
    pub zoom: bool,
}

impl BuiltInItemFlags {
    pub fn for_stage(stage: Stage<'_>) -> Self {
        let root_mc = stage.root_clip().and_then(|c| c.as_movie_clip());
        let is_multiframe_movie = root_mc.is_some_and(|mc| mc.header_frames() > 1);
        if is_multiframe_movie {
            Self {
                forward_and_back: true,
                loop_: true,
                play: true,
                print: true,
                quality: true,
                rewind: true,
                zoom: true,

                save: false,
            }
        } else {
            Self {
                print: true,
                quality: true,
                zoom: true,

                forward_and_back: false,
                rewind: false,
                loop_: false,
                play: false,
                save: false,
            }
        }
    }
}
