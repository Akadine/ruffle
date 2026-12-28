//! Public debug surface for the headless worker.
//!
//! NSR's worker publishes AVM1 variables under `avm1.root.*` and `avm1.global.*` in
//! addition to the display-object fields under `avm1.clip.*`. This module exposes the
//! same scalar view from Ruffle's AVM1 objects so one probe key can poll a game variable
//! on either engine. It is diagnostic only: property reads are stored-value reads, so no
//! getter or `__resolve` handler runs, and non-scalar values are omitted.

use crate::avm1::Activation as Avm1Activation;
use crate::avm1::ActivationIdentifier;
use crate::avm1::Object as Avm1Object;
use crate::avm1::Value as Avm1Value;
use crate::context::UpdateContext;
use crate::display_object::{TDisplayObject, TInteractiveObject};
use crate::string::AvmString;

const MAX_SCALARS: usize = 4096;

fn scalar_value<'gc>(value: Avm1Value<'gc>) -> Option<f64> {
    match value {
        Avm1Value::Number(number) => Some(number),
        Avm1Value::Bool(boolean) => Some(if boolean { 1.0 } else { 0.0 }),
        Avm1Value::String(text) => Some(text.to_utf8_lossy().parse::<f64>().unwrap_or(0.0)),
        Avm1Value::Undefined | Avm1Value::Null => Some(0.0),
        _ => None,
    }
}

fn append_object_scalars<'gc>(
    object: Avm1Object<'gc>,
    prefix: &str,
    activation: &mut Avm1Activation<'_, 'gc>,
    scalars: &mut Vec<(String, f64)>,
) {
    let keys = object.get_keys(activation, false);
    for key in keys.into_iter().take(MAX_SCALARS) {
        let name = key.to_utf8_lossy().into_owned();
        // Player metadata, not a game variable. Flash keeps `o` around as a null global
        // and `$version` in flashvars; NSR has neither, so publishing them here would
        // make the shared debug surface differ by engine implementation detail.
        if name.starts_with("__")
            || name == "_children"
            || name == "_listeners"
            || name == "o"
            || name == "$version"
        {
            continue;
        }
        if let Ok(value) = object.get_stored(key, activation) {
            if let Some(scalar) = scalar_value(value) {
                scalars.push((format!("{}{}", prefix, name), scalar));
            }
        }
    }
}

/// Return the AVM1 root and global scalars in NSR's flat key format.
pub fn avm1_scalars<'gc>(context: &mut UpdateContext<'gc>) -> Vec<(String, f64)> {
    let Some(root) = context
        .stage
        .root_clip()
        .and_then(|clip| clip.as_movie_clip())
    else {
        return vec![];
    };

    let mut scalars = vec![];
    let mut activation = Avm1Activation::from_nothing(
        context,
        ActivationIdentifier::root("[debug-state]"),
        root.as_displayobject(),
    );
    // The root's native AVM1 object is constructed lazily. Resolve `_root` through
    // globals so the debug surface works before any script has touched the root.
    let root_object = {
        let key = AvmString::new_utf8(activation.gc(), "_root");
        match activation.global_object().get(key, &mut activation) {
            Ok(Avm1Value::Object(object)) => Some(object),
            _ => root.object1(),
        }
    };
    if let Some(root_object) = root_object {
        append_object_scalars(root_object, "avm1.root.", &mut activation, &mut scalars);
    }
    append_object_scalars(
        activation.global_object(),
        "avm1.global.",
        &mut activation,
        &mut scalars,
    );
    scalars
}
