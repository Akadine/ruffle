//! Object representation for Texture3D objects

use crate::avm2::activation::Activation;
use crate::avm2::object::script_object::ScriptObjectData;
use crate::avm2::object::{Object, TObject};
use gc_arena::barrier::unlock;
use gc_arena::{Collect, Gc, GcWeak, Mutation, lock::Lock};
use ruffle_common::utils::HasPrefixField;
use ruffle_render::backend::{Context3DTextureFormat, Texture};
use std::cell::RefCell;
use std::rc::Rc;

use super::{ClassObject, Context3DObject};

#[derive(Clone, Collect, Copy)]
#[collect(no_drop)]
pub struct TextureObject<'gc>(pub Gc<'gc, TextureObjectData<'gc>>);

#[derive(Clone, Collect, Copy, Debug)]
#[collect(no_drop)]
pub struct TextureObjectWeak<'gc>(pub GcWeak<'gc, TextureObjectData<'gc>>);

impl<'gc> TextureObject<'gc> {
    pub fn from_handle(
        activation: &mut Activation<'_, 'gc>,
        context3d: Context3DObject<'gc>,
        handle: Rc<dyn Texture>,
        original_format: Context3DTextureFormat,
        descriptor: TextureObjectDescriptor,
        class: ClassObject<'gc>,
    ) -> Object<'gc> {
        TextureObject(Gc::new(
            activation.gc(),
            TextureObjectData {
                base: ScriptObjectData::new(class),
                context3d: Lock::new(Some(context3d)),
                original_format,
                handle: RefCell::new(Some(handle)),
                descriptor,
                upload_history: RefCell::new(Vec::new()),
            },
        ))
        .into()
    }

    pub fn new_for_restore(
        mc: &gc_arena::Mutation<'gc>,
        class: ClassObject<'gc>,
        descriptor: TextureObjectDescriptor,
    ) -> Self {
        let format = descriptor
            .parsed_format()
            .expect("texture descriptor has a validated format");
        TextureObject(Gc::new(
            mc,
            TextureObjectData {
                base: ScriptObjectData::new(class),
                context3d: Lock::new(None),
                original_format: format,
                handle: RefCell::new(None),
                descriptor,
                upload_history: RefCell::new(Vec::new()),
            },
        ))
    }

    pub fn original_format(self) -> Context3DTextureFormat {
        self.0.original_format
    }

    pub fn handle(self) -> Rc<dyn Texture> {
        self.0
            .handle
            .borrow()
            .as_ref()
            .expect("Texture3D renderer handle has not been restored")
            .clone()
    }

    pub fn context3d(self) -> Context3DObject<'gc> {
        self.0
            .context3d
            .get()
            .expect("Texture3D Context3D edge has not been restored")
    }

    pub fn attach_context3d(self, context3d: Context3DObject<'gc>, mc: &Mutation<'gc>) {
        unlock!(Gc::write(mc, self.0), TextureObjectData, context3d).set(Some(context3d));
    }

    pub fn attach_handle(self, handle: Rc<dyn Texture>) {
        self.0.handle.replace(Some(handle));
    }

    pub fn descriptor(self) -> TextureObjectDescriptor {
        self.0.descriptor
    }

    pub(crate) fn record_upload(self, side: u32, width: u32, height: u32, data: &[u8]) {
        self.0.upload_history.borrow_mut().push(TextureUpload {
            side,
            width,
            height,
            data: data.to_vec(),
        });
    }

    pub(crate) fn upload_history(self) -> Vec<TextureUpload> {
        self.0.upload_history.borrow().clone()
    }

    pub(crate) fn restore_upload_history(self, history: Vec<TextureUpload>) {
        self.0.upload_history.replace(history);
    }
}

#[derive(Clone, Collect)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[collect(no_drop)]
pub(crate) struct TextureUpload {
    pub side: u32,
    pub width: u32,
    pub height: u32,
    pub data: Vec<u8>,
}

/// Renderer-independent creation parameters needed to recreate a Texture3D.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Collect)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[collect(require_static)]
pub struct TextureObjectDescriptor {
    pub width: u32,
    pub height: u32,
    /// Stable format ID: BGRA, BGRA packed, BGR packed, compressed,
    /// compressed alpha, then RGBA half-float.
    pub format: u8,
    pub is_cube: bool,
    pub optimize_for_render_to_texture: bool,
    pub streaming_levels: u32,
}

impl TextureObjectDescriptor {
    pub fn new(
        width: u32,
        height: u32,
        format: Context3DTextureFormat,
        is_cube: bool,
        optimize_for_render_to_texture: bool,
        streaming_levels: u32,
    ) -> Self {
        Self {
            width,
            height,
            format: match format {
                Context3DTextureFormat::Bgra => 0,
                Context3DTextureFormat::BgraPacked => 1,
                Context3DTextureFormat::BgrPacked => 2,
                Context3DTextureFormat::Compressed => 3,
                Context3DTextureFormat::CompressedAlpha => 4,
                Context3DTextureFormat::RgbaHalfFloat => 5,
            },
            is_cube,
            optimize_for_render_to_texture,
            streaming_levels,
        }
    }

    pub fn parsed_format(self) -> Option<Context3DTextureFormat> {
        match self.format {
            0 => Some(Context3DTextureFormat::Bgra),
            1 => Some(Context3DTextureFormat::BgraPacked),
            2 => Some(Context3DTextureFormat::BgrPacked),
            3 => Some(Context3DTextureFormat::Compressed),
            4 => Some(Context3DTextureFormat::CompressedAlpha),
            5 => Some(Context3DTextureFormat::RgbaHalfFloat),
            _ => None,
        }
    }
}

#[derive(Collect, HasPrefixField)]
#[collect(no_drop)]
#[repr(C, align(8))]
pub struct TextureObjectData<'gc> {
    /// Base script object
    base: ScriptObjectData<'gc>,

    context3d: Lock<Option<Context3DObject<'gc>>>,

    #[collect(require_static)]
    original_format: Context3DTextureFormat,

    #[collect(require_static)]
    handle: RefCell<Option<Rc<dyn Texture>>>,

    #[collect(require_static)]
    descriptor: TextureObjectDescriptor,

    upload_history: RefCell<Vec<TextureUpload>>,
    // Renderer texture handles are process-local; retain the last ATF payload per side.
}

impl<'gc> TObject<'gc> for TextureObject<'gc> {
    fn gc_base(&self) -> Gc<'gc, ScriptObjectData<'gc>> {
        HasPrefixField::as_prefix_gc(self.0)
    }
}

impl std::fmt::Debug for TextureObject<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Texture3D")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(feature = "serde")]
    #[test]
    fn texture_descriptor_round_trips_creation_parameters() {
        let descriptor = TextureObjectDescriptor::new(
            128,
            64,
            Context3DTextureFormat::CompressedAlpha,
            true,
            true,
            3,
        );
        let encoded = serde_json::to_value(descriptor).unwrap();
        let decoded: TextureObjectDescriptor = serde_json::from_value(encoded).unwrap();
        assert_eq!(decoded, descriptor);
        assert_eq!(decoded.format, 4);
        assert!(matches!(
            decoded.parsed_format(),
            Some(Context3DTextureFormat::CompressedAlpha)
        ));
    }

    #[cfg(feature = "serde")]
    #[test]
    fn texture_upload_history_preserves_order_and_payloads() {
        let history = vec![
            TextureUpload {
                side: 2,
                width: 8,
                height: 4,
                data: vec![1, 2, 3],
            },
            TextureUpload {
                side: 0,
                width: 4,
                height: 2,
                data: vec![4, 5],
            },
        ];
        let encoded = serde_json::to_value(&history).unwrap();
        let decoded: Vec<TextureUpload> = serde_json::from_value(encoded).unwrap();
        assert_eq!(decoded.len(), 2);
        assert_eq!(decoded[0].side, 2);
        assert_eq!(decoded[0].data, [1, 2, 3]);
        assert_eq!(decoded[1].side, 0);
        assert_eq!(decoded[1].data, [4, 5]);
    }
}
