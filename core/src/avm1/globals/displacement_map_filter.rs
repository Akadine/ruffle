//! flash.filters.DisplacementMapFilter object

use crate::avm1::clamp::Clamp;
use crate::avm1::object::NativeObject;
use crate::avm1::property_decl::{DeclContext, PropertyOrder, StaticDeclarations, SystemClass};
use crate::avm1::{Activation, Error, Object, Value};
use crate::bitmap::bitmap_data::{BitmapData, BitmapDataArchiveState, BitmapDataRestoreState};
use crate::context::UpdateContext;
use gc_arena::barrier::unlock;
use gc_arena::lock::Lock;
use gc_arena::{Collect, Gc, Mutation};
use ruffle_macros::istr;
use ruffle_render::filters::DisplacementMapFilterMode;
use std::cell::Cell;
use std::fmt::Debug;
use swf::{Color, Point};

#[derive(Clone, Collect, Debug, Default)]
#[collect(no_drop)]
struct DisplacementMapFilterData<'gc> {
    map_bitmap: Lock<Option<BitmapData<'gc>>>,
    map_point: Cell<Point<i32>>,
    component_x: Cell<i32>,
    component_y: Cell<i32>,
    scale_x: Cell<f32>,
    scale_y: Cell<f32>,
    mode: Cell<DisplacementMapFilterMode>,
    color: Cell<Color>,
}

#[derive(Collect)]
#[collect(no_drop)]
pub(crate) struct DisplacementMapFilterRestoreState<'gc> {
    map_bitmap: Option<BitmapData<'gc>>,
    #[collect(require_static)]
    map_bitmap_state: Option<BitmapDataRestoreState>,
    #[collect(require_static)]
    map_point: (i32, i32),
    #[collect(require_static)]
    component_x: i32,
    #[collect(require_static)]
    component_y: i32,
    #[collect(require_static)]
    scale_x_bits: u32,
    #[collect(require_static)]
    scale_y_bits: u32,
    #[collect(require_static)]
    mode: DisplacementMapFilterMode,
    #[collect(require_static)]
    color: (u8, u8, u8, u8),
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct DisplacementMapFilterArchiveState {
    pub(crate) map_point: (i32, i32),
    pub(crate) component_x: i32,
    pub(crate) component_y: i32,
    pub(crate) scale_x_bits: u32,
    pub(crate) scale_y_bits: u32,
    pub(crate) mode: DisplacementMapFilterMode,
    pub(crate) color: (u8, u8, u8, u8),
}

impl<'gc> From<ruffle_render::filters::DisplacementMapFilter> for DisplacementMapFilterData<'gc> {
    fn from(
        filter: ruffle_render::filters::DisplacementMapFilter,
    ) -> DisplacementMapFilterData<'gc> {
        Self {
            map_bitmap: Lock::new(None), // TODO: We can't store this object yet
            map_point: Cell::new(Point::new(filter.map_point.0, filter.map_point.1)),
            component_x: Cell::new(filter.component_x as i32),
            component_y: Cell::new(filter.component_y as i32),
            scale_x: Cell::new(filter.scale_x),
            scale_y: Cell::new(filter.scale_y),
            mode: Cell::new(filter.mode),
            color: Cell::new(filter.color),
        }
    }
}

#[derive(Copy, Clone, Debug, Collect)]
#[collect(no_drop)]
#[repr(transparent)]
pub struct DisplacementMapFilter<'gc>(Gc<'gc, DisplacementMapFilterData<'gc>>);

impl<'gc> DisplacementMapFilter<'gc> {
    fn new(activation: &mut Activation<'_, 'gc>, args: &[Value<'gc>]) -> Result<Self, Error<'gc>> {
        let displacement_map_filter = Self(Gc::new(activation.gc(), Default::default()));
        displacement_map_filter.set_map_bitmap(activation, args.get(0))?;
        displacement_map_filter.set_map_point(activation, args.get(1))?;
        displacement_map_filter.set_component_x(activation, args.get(2))?;
        displacement_map_filter.set_component_y(activation, args.get(3))?;
        displacement_map_filter.set_scale_x(activation, args.get(4))?;
        displacement_map_filter.set_scale_y(activation, args.get(5))?;
        displacement_map_filter.set_mode(activation, args.get(6))?;
        displacement_map_filter.set_color(activation, args.get(7))?;
        displacement_map_filter.set_alpha(activation, args.get(8))?;
        Ok(displacement_map_filter)
    }

    pub fn from_filter(
        gc_context: &Mutation<'gc>,
        filter: ruffle_render::filters::DisplacementMapFilter,
    ) -> Self {
        Self(Gc::new(gc_context, filter.into()))
    }

    pub(crate) fn duplicate(self, gc_context: &Mutation<'gc>) -> Self {
        Self(Gc::new(gc_context, self.0.as_ref().clone()))
    }

    pub(crate) fn snapshot_archive_state(self) -> DisplacementMapFilterArchiveState {
        let color = self.0.color.get();
        DisplacementMapFilterArchiveState {
            map_point: (self.0.map_point.get().x, self.0.map_point.get().y),
            component_x: self.0.component_x.get(),
            component_y: self.0.component_y.get(),
            scale_x_bits: self.0.scale_x.get().to_bits(),
            scale_y_bits: self.0.scale_y.get().to_bits(),
            mode: self.0.mode.get(),
            color: (color.r, color.g, color.b, color.a),
        }
    }

    pub(crate) fn from_snapshot_archive_state(
        mc: &Mutation<'gc>,
        state: DisplacementMapFilterArchiveState,
    ) -> Self {
        Self(Gc::new(
            mc,
            DisplacementMapFilterData {
                map_bitmap: Lock::new(None),
                map_point: Cell::new(Point::new(state.map_point.0, state.map_point.1)),
                component_x: Cell::new(state.component_x),
                component_y: Cell::new(state.component_y),
                scale_x: Cell::new(f32::from_bits(state.scale_x_bits)),
                scale_y: Cell::new(f32::from_bits(state.scale_y_bits)),
                mode: Cell::new(state.mode),
                color: Cell::new(Color {
                    r: state.color.0,
                    g: state.color.1,
                    b: state.color.2,
                    a: state.color.3,
                }),
            },
        ))
    }

    pub(crate) fn snapshot_state(
        self,
        renderer: &mut dyn ruffle_render::backend::RenderBackend,
    ) -> DisplacementMapFilterRestoreState<'gc> {
        let map_bitmap = self.0.map_bitmap.get();
        let color = self.0.color.get();
        DisplacementMapFilterRestoreState {
            map_bitmap,
            map_bitmap_state: map_bitmap.map(|bitmap| bitmap.snapshot_restore_state(renderer)),
            map_point: (self.0.map_point.get().x, self.0.map_point.get().y),
            component_x: self.0.component_x.get(),
            component_y: self.0.component_y.get(),
            scale_x_bits: self.0.scale_x.get().to_bits(),
            scale_y_bits: self.0.scale_y.get().to_bits(),
            mode: self.0.mode.get(),
            color: (color.r, color.g, color.b, color.a),
        }
    }

    pub(crate) fn restore_state(
        self,
        mc: &Mutation<'gc>,
        state: DisplacementMapFilterRestoreState<'gc>,
    ) {
        let DisplacementMapFilterRestoreState {
            map_bitmap,
            map_bitmap_state,
            map_point,
            component_x,
            component_y,
            scale_x_bits,
            scale_y_bits,
            mode,
            color,
        } = state;
        unlock!(Gc::write(mc, self.0), DisplacementMapFilterData, map_bitmap).set(map_bitmap);
        self.0.map_point.set(Point::new(map_point.0, map_point.1));
        self.0.component_x.set(component_x);
        self.0.component_y.set(component_y);
        self.0.scale_x.set(f32::from_bits(scale_x_bits));
        self.0.scale_y.set(f32::from_bits(scale_y_bits));
        self.0.mode.set(mode);
        self.0.color.set(Color {
            r: color.0,
            g: color.1,
            b: color.2,
            a: color.3,
        });
        if let (Some(bitmap), Some(bitmap_state)) = (map_bitmap, map_bitmap_state) {
            bitmap.restore_state(mc, bitmap_state);
        }
    }

    pub(crate) fn set_map_bitmap_data(self, mc: &Mutation<'gc>, bitmap: Option<BitmapData<'gc>>) {
        unlock!(Gc::write(mc, self.0), DisplacementMapFilterData, map_bitmap).set(bitmap);
    }

    fn map_bitmap(self, activation: &mut Activation<'_, 'gc>) -> Option<Object<'gc>> {
        if let Some(map_bitmap) = self.0.map_bitmap.get() {
            let class_name = [istr!("flash"), istr!("display"), istr!("BitmapData")];
            let proto = activation.resolve_prototype(class_name);
            let native = NativeObject::BitmapData(map_bitmap);
            Some(Object::new_with_native(activation.strings(), proto, native))
        } else {
            None
        }
    }

    fn set_map_bitmap(
        self,
        activation: &mut Activation<'_, 'gc>,
        value: Option<&Value<'gc>>,
    ) -> Result<(), Error<'gc>> {
        if let Some(object) = value.and_then(|v| v.as_object_ignoring_clip())
            && let NativeObject::BitmapData(bitmap_data) = object.native()
        {
            unlock!(
                Gc::write(activation.gc(), self.0),
                DisplacementMapFilterData,
                map_bitmap
            )
            .set(Some(bitmap_data));
        }
        Ok(())
    }

    fn map_point(self, activation: &mut Activation<'_, 'gc>) -> Result<Value<'gc>, Error<'gc>> {
        let map_point = self.0.map_point.get();
        let path = [istr!("flash"), istr!("geom"), istr!("Point")];
        let args = [map_point.x.into(), map_point.y.into()];
        activation.instantiate_class_as_script(path, &args)
    }

    fn set_map_point(
        self,
        activation: &mut Activation<'_, 'gc>,
        value: Option<&Value<'gc>>,
    ) -> Result<(), Error<'gc>> {
        let Some(value) = value else { return Ok(()) };

        fn result_to_i32(result: &Result<f64, Error<'_>>) -> i32 {
            match result {
                Ok(x) => x.clamp_to_i32(),
                Err(_) => i32::MIN,
            }
        }

        if let Some(object) = value.as_object_ignoring_clip() {
            let x = object
                .get_local_stored(istr!("x"), activation)
                .map(|x| x.coerce_to_f64(activation));
            let y = object
                .get_local_stored(istr!("y"), activation)
                .map(|y| y.coerce_to_f64(activation));

            let mut point = Point::new(0, 0);
            if let (Some(x), Some(y)) = (&x, &y) {
                point.x = result_to_i32(x);
                point.y = result_to_i32(y);
            }
            self.0.map_point.set(point);

            // Propagate possible errors. The value is set regardless of those.
            if let Some(x) = x {
                x?;
            }
            if let Some(y) = y {
                y?;
            }
        } else {
            self.0.map_point.set(Default::default());
        }

        Ok(())
    }

    fn component_x(self) -> i32 {
        self.0.component_x.get()
    }

    fn set_component_x(
        self,
        activation: &mut Activation<'_, 'gc>,
        value: Option<&Value<'gc>>,
    ) -> Result<(), Error<'gc>> {
        if let Some(value) = value {
            let component_x = value.coerce_to_i32(activation)?;
            self.0.component_x.set(component_x);
        }
        Ok(())
    }

    fn component_y(self) -> i32 {
        self.0.component_y.get()
    }

    fn set_component_y(
        self,
        activation: &mut Activation<'_, 'gc>,
        value: Option<&Value<'gc>>,
    ) -> Result<(), Error<'gc>> {
        if let Some(value) = value {
            let component_y = value.coerce_to_i32(activation)?;
            self.0.component_y.set(component_y);
        }
        Ok(())
    }

    fn scale_x(self) -> f32 {
        self.0.scale_x.get()
    }

    fn set_scale_x(
        self,
        activation: &mut Activation<'_, 'gc>,
        value: Option<&Value<'gc>>,
    ) -> Result<(), Error<'gc>> {
        if let Some(value) = value {
            const MAX: f64 = u16::MAX as f64;
            const MIN: f64 = -MAX;
            let scale_x = value.coerce_to_f64(activation)?.clamp_also_nan(MIN, MAX);
            self.0.scale_x.set(scale_x as f32);
        }
        Ok(())
    }

    fn scale_y(self) -> f32 {
        self.0.scale_y.get()
    }

    fn set_scale_y(
        self,
        activation: &mut Activation<'_, 'gc>,
        value: Option<&Value<'gc>>,
    ) -> Result<(), Error<'gc>> {
        if let Some(value) = value {
            const MAX: f64 = u16::MAX as f64;
            const MIN: f64 = -MAX;
            let scale_y = value.coerce_to_f64(activation)?.clamp_also_nan(MIN, MAX);
            self.0.scale_y.set(scale_y as f32);
        }
        Ok(())
    }

    fn mode(self) -> DisplacementMapFilterMode {
        self.0.mode.get()
    }

    fn set_mode(
        self,
        activation: &mut Activation<'_, 'gc>,
        value: Option<&Value<'gc>>,
    ) -> Result<(), Error<'gc>> {
        if let Some(value) = value {
            let mode = value.coerce_to_string(activation)?;

            let mode = if &mode == b"clamp" {
                DisplacementMapFilterMode::Clamp
            } else if &mode == b"ignore" {
                DisplacementMapFilterMode::Ignore
            } else if &mode == b"color" {
                DisplacementMapFilterMode::Color
            } else {
                DisplacementMapFilterMode::Wrap
            };

            self.0.mode.set(mode);
        }
        Ok(())
    }

    fn color(self) -> Color {
        self.0.color.get()
    }

    fn set_color(
        self,
        activation: &mut Activation<'_, 'gc>,
        value: Option<&Value<'gc>>,
    ) -> Result<(), Error<'gc>> {
        if let Some(value) = value {
            let value = value.coerce_to_u32(activation)?;
            let color = self.0.color.get();
            self.0.color.set(Color::from_rgb(value, color.a));
        }
        Ok(())
    }

    fn set_alpha(
        self,
        activation: &mut Activation<'_, 'gc>,
        value: Option<&Value<'gc>>,
    ) -> Result<(), Error<'gc>> {
        if let Some(value) = value {
            let alpha = value.coerce_to_f64(activation)?.clamp_also_nan(0.0, 1.0);
            let mut color = self.0.color.get();
            color.a = (alpha * 255.0) as u8;
            self.0.color.set(color);
        }
        Ok(())
    }

    pub fn map_bitmap_data(self) -> Option<BitmapData<'gc>> {
        self.0.map_bitmap.get()
    }

    pub fn filter(
        self,
        context: &mut UpdateContext<'gc>,
    ) -> ruffle_render::filters::DisplacementMapFilter {
        let filter = self.0;
        let map_point = filter.map_point.get();
        ruffle_render::filters::DisplacementMapFilter {
            color: filter.color.get(),
            component_x: filter.component_x.get() as u32,
            component_y: filter.component_y.get() as u32,
            map_bitmap: filter
                .map_bitmap
                .get()
                .filter(|b| !b.disposed())
                .map(|b| b.bitmap_handle(context.gc(), context.renderer)),
            map_point: (map_point.x, map_point.y),
            mode: filter.mode.get(),
            scale_x: filter.scale_x.get(),
            scale_y: filter.scale_y.get(),
            viewscale_x: 1.0,
            viewscale_y: 1.0,
        }
    }
}

impl<'gc> DisplacementMapFilterRestoreState<'gc> {
    pub(crate) fn map_bitmap_archive_state(
        &self,
    ) -> Option<(BitmapData<'gc>, BitmapDataArchiveState)> {
        Some((self.map_bitmap?, self.map_bitmap_state.clone()?.into()))
    }
}

const PROTO_DECLS: StaticDeclarations = declare_static_properties! {
    use fn method;
    "mapBitmap" => property(GET_MAP_BITMAP, SET_MAP_BITMAP; VERSION_8);
    "mapPoint" => property(GET_MAP_POINT, SET_MAP_POINT; VERSION_8);
    "componentX" => property(GET_COMPONENT_X, SET_COMPONENT_X; VERSION_8);
    "componentY" => property(GET_COMPONENT_Y, SET_COMPONENT_Y; VERSION_8);
    "scaleX" => property(GET_SCALE_X, SET_SCALE_X; VERSION_8);
    "scaleY" => property(GET_SCALE_Y, SET_SCALE_Y; VERSION_8);
    "mode" => property(GET_MODE, SET_MODE; VERSION_8);
    "color" => property(GET_COLOR, SET_COLOR; VERSION_8);
    "alpha" => property(GET_ALPHA, SET_ALPHA; VERSION_8);
};

pub fn create_class<'gc>(
    context: &mut DeclContext<'_, 'gc>,
    super_proto: Object<'gc>,
) -> SystemClass<'gc> {
    let class = context.native_class(
        table_constructor!(method),
        None,
        super_proto,
        PropertyOrder::PrototypeFirst,
    );
    context.define_properties_on(class.proto, PROTO_DECLS(context));
    class
}

pub mod method {
    pub const CONSTRUCTOR: u16 = 0;
    pub const GET_MAP_BITMAP: u16 = 1;
    pub const SET_MAP_BITMAP: u16 = 2;
    pub const GET_MAP_POINT: u16 = 3;
    pub const SET_MAP_POINT: u16 = 4;
    pub const GET_COMPONENT_X: u16 = 5;
    pub const SET_COMPONENT_X: u16 = 6;
    pub const GET_COMPONENT_Y: u16 = 7;
    pub const SET_COMPONENT_Y: u16 = 8;
    pub const GET_SCALE_X: u16 = 9;
    pub const SET_SCALE_X: u16 = 10;
    pub const GET_SCALE_Y: u16 = 11;
    pub const SET_SCALE_Y: u16 = 12;
    pub const GET_MODE: u16 = 13;
    pub const SET_MODE: u16 = 14;
    pub const GET_COLOR: u16 = 15;
    pub const SET_COLOR: u16 = 16;
    pub const GET_ALPHA: u16 = 17;
    pub const SET_ALPHA: u16 = 18;
}

pub fn method<'gc>(
    activation: &mut Activation<'_, 'gc>,
    this: Object<'gc>,
    args: &[Value<'gc>],
    index: u16,
) -> Result<Value<'gc>, Error<'gc>> {
    use method::*;

    if index == CONSTRUCTOR {
        let displacement_map_filter = DisplacementMapFilter::new(activation, args)?;
        this.set_native(
            activation.gc(),
            NativeObject::DisplacementMapFilter(displacement_map_filter),
        );
        return Ok(this.into());
    }

    let NativeObject::DisplacementMapFilter(this) = this.native() else {
        return Ok(Value::Undefined);
    };

    Ok(match index {
        GET_MAP_BITMAP => this
            .map_bitmap(activation)
            .map_or(Value::Undefined, Value::from),
        SET_MAP_BITMAP => {
            this.set_map_bitmap(activation, args.get(0))?;
            Value::Undefined
        }
        GET_MAP_POINT => this.map_point(activation)?,
        SET_MAP_POINT => {
            this.set_map_point(activation, args.get(0))?;
            Value::Undefined
        }
        GET_COMPONENT_X => this.component_x().into(),
        SET_COMPONENT_X => {
            this.set_component_x(activation, args.get(0))?;
            Value::Undefined
        }
        GET_COMPONENT_Y => this.component_y().into(),
        SET_COMPONENT_Y => {
            this.set_component_y(activation, args.get(0))?;
            Value::Undefined
        }
        GET_SCALE_X => this.scale_x().into(),
        SET_SCALE_X => {
            this.set_scale_x(activation, args.get(0))?;
            Value::Undefined
        }
        GET_SCALE_Y => this.scale_y().into(),
        SET_SCALE_Y => {
            this.set_scale_y(activation, args.get(0))?;
            Value::Undefined
        }
        GET_MODE => {
            let mode = match this.mode() {
                DisplacementMapFilterMode::Wrap => istr!("wrap"),
                DisplacementMapFilterMode::Clamp => istr!("clamp"),
                DisplacementMapFilterMode::Ignore => istr!("ignore"),
                DisplacementMapFilterMode::Color => istr!("color"),
            };

            mode.into()
        }
        SET_MODE => {
            this.set_mode(activation, args.get(0))?;
            Value::Undefined
        }
        GET_COLOR => this.color().to_rgb().into(),
        SET_COLOR => {
            this.set_color(activation, args.get(0))?;
            Value::Undefined
        }
        GET_ALPHA => (this.color().a as f64 / 255.0).into(),
        SET_ALPHA => {
            this.set_alpha(activation, args.get(0))?;
            Value::Undefined
        }
        _ => Value::Undefined,
    })
}
