//! Object representation for Texture3D objects

use crate::avm2::activation::Activation;
use crate::avm2::object::script_object::ScriptObjectData;
use crate::avm2::object::{Object, TObject};
use gc_arena::{Collect, Gc, GcWeak};
use ruffle_common::utils::HasPrefixField;
use ruffle_render::backend::{Context3DTextureFormat, Texture};
#[cfg(feature = "jpegxr")]
use std::cell::RefCell;
use std::rc::Rc;

use super::{ClassObject, Context3DObject};

#[derive(Clone, Collect, Copy)]
#[collect(no_drop)]
pub struct TextureObject<'gc>(pub Gc<'gc, TextureObjectData<'gc>>);

#[derive(Clone, Collect, Copy, Debug)]
#[collect(no_drop)]
pub struct TextureObjectWeak<'gc>(pub GcWeak<'gc, TextureObjectData<'gc>>);

#[cfg(feature = "jpegxr")]
#[derive(Default, Collect)]
#[collect(no_drop)]
struct ATFUploadState(RefCell<Vec<ATFTextureUpload>>);

#[cfg(feature = "jpegxr")]
impl ATFUploadState {
    fn record(&self, side: u32, data: &[u8]) {
        let mut uploads = self.0.borrow_mut();
        if let Some(upload) = uploads.iter_mut().find(|upload| upload.side == side) {
            upload.data.clear();
            upload.data.extend_from_slice(data);
            return;
        }
        uploads.push(ATFTextureUpload {
            side,
            data: data.to_vec(),
        });
    }

    fn clear(&self, side: u32) {
        self.0.borrow_mut().retain(|upload| upload.side != side);
    }

    #[cfg(test)]
    fn uploads(&self) -> Vec<ATFTextureUpload> {
        self.0.borrow().clone()
    }
}

impl<'gc> TextureObject<'gc> {
    pub fn from_handle(
        activation: &mut Activation<'_, 'gc>,
        context3d: Context3DObject<'gc>,
        handle: Rc<dyn Texture>,
        original_format: Context3DTextureFormat,
        class: ClassObject<'gc>,
    ) -> Object<'gc> {
        TextureObject(Gc::new(
            activation.gc(),
            TextureObjectData {
                base: ScriptObjectData::new(class),
                context3d,
                original_format,
                handle,
                #[cfg(feature = "jpegxr")]
                atf_uploads: ATFUploadState::default(),
            },
        ))
        .into()
    }

    pub fn original_format(self) -> Context3DTextureFormat {
        self.0.original_format
    }

    pub fn handle(self) -> Rc<dyn Texture> {
        self.0.handle.clone()
    }

    pub fn context3d(self) -> Context3DObject<'gc> {
        self.0.context3d
    }

    #[cfg(feature = "jpegxr")]
    pub(crate) fn record_atf_upload(self, side: u32, data: &[u8]) {
        self.0.atf_uploads.record(side, data);
    }

    pub(crate) fn clear_atf_upload(self, side: u32) {
        #[cfg(feature = "jpegxr")]
        self.0.atf_uploads.clear(side);
        #[cfg(not(feature = "jpegxr"))]
        let _ = side;
    }
}

#[cfg(feature = "jpegxr")]
#[derive(Clone, Collect)]
#[collect(no_drop)]
struct ATFTextureUpload {
    side: u32,
    data: Vec<u8>,
}

#[derive(Collect, HasPrefixField)]
#[collect(no_drop)]
#[repr(C, align(8))]
pub struct TextureObjectData<'gc> {
    /// Base script object
    base: ScriptObjectData<'gc>,

    context3d: Context3DObject<'gc>,

    #[collect(require_static)]
    original_format: Context3DTextureFormat,

    #[collect(require_static)]
    handle: Rc<dyn Texture>,

    // Renderer texture handles are process-local; retain the last ATF payload per side.
    #[cfg(feature = "jpegxr")]
    atf_uploads: ATFUploadState,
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

#[cfg(all(test, feature = "jpegxr"))]
mod tests {
    use super::*;

    #[test]
    fn atf_upload_state_replaces_each_side_and_clears_non_atf_uploads() {
        let uploads = ATFUploadState::default();
        uploads.record(2, &[1, 2, 3]);
        uploads.record(4, &[4, 5]);
        uploads.record(2, &[6, 7]);

        let snapshot = uploads.uploads();
        assert_eq!(snapshot.len(), 2);
        assert_eq!(snapshot[0].side, 2);
        assert_eq!(snapshot[0].data, [6, 7]);
        assert_eq!(snapshot[1].side, 4);
        assert_eq!(snapshot[1].data, [4, 5]);

        uploads.clear(2);
        assert_eq!(uploads.uploads().len(), 1);
        assert_eq!(uploads.uploads()[0].side, 4);
    }
}
