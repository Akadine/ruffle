use crate::avm1::Object as Avm1Object;
use crate::avm1::globals::local_connection::LocalConnection as Avm1LocalConnectionObject;
use crate::avm2::Domain as Avm2Domain;
use crate::avm2::object::LocalConnectionObject;
use crate::context::UpdateContext;
use crate::string::AvmString;
use flash_lso::types::Value as AmfValue;
use fnv::FnvHashMap;
use gc_arena::{Collect, Mutation};
use ruffle_macros::istr;
use ruffle_wstr::{WStr, WString};
use std::borrow::Cow;

#[derive(Clone, Collect)]
#[collect(no_drop)]
pub enum LocalConnectionKind<'gc> {
    Avm2(Avm2Domain<'gc>, LocalConnectionObject<'gc>),
    Avm1(Avm1Object<'gc>),
}

impl<'gc> From<(Avm2Domain<'gc>, LocalConnectionObject<'gc>)> for LocalConnectionKind<'gc> {
    fn from(obj: (Avm2Domain<'gc>, LocalConnectionObject<'gc>)) -> Self {
        Self::Avm2(obj.0, obj.1)
    }
}

impl<'gc> From<Avm1Object<'gc>> for LocalConnectionKind<'gc> {
    fn from(obj: Avm1Object<'gc>) -> Self {
        Self::Avm1(obj)
    }
}

impl<'gc> LocalConnectionKind<'gc> {
    pub fn send_status(&self, status: AvmString<'gc>, context: &mut UpdateContext<'gc>) {
        match self {
            LocalConnectionKind::Avm2(_domain, object) => {
                object.send_status(context, status);
            }
            LocalConnectionKind::Avm1(object) => {
                if let Err(e) = Avm1LocalConnectionObject::send_status(context, *object, status) {
                    tracing::error!("Unhandled AVM1 error during LocalConnection onStatus: {e}");
                }
            }
        }
    }

    pub fn run_method(
        &self,
        context: &mut UpdateContext<'gc>,
        method_name: AvmString<'gc>,
        arguments: Vec<AmfValue>,
    ) {
        match self {
            LocalConnectionKind::Avm2(domain, object) => {
                object.run_method(context, *domain, method_name, arguments);
            }
            LocalConnectionKind::Avm1(object) => {
                if let Err(e) =
                    Avm1LocalConnectionObject::run_method(context, *object, method_name, arguments)
                {
                    tracing::error!("Unhandled AVM1 error during LocalConnection onStatus: {e}");
                }
            }
        }
    }
}

#[derive(Clone, Collect)]
#[collect(no_drop)]
pub struct QueuedMessage<'gc> {
    source: LocalConnectionKind<'gc>,
    kind: QueuedMessageKind<'gc>,
}

#[derive(Clone, Collect)]
#[collect(no_drop)]
pub enum QueuedMessageKind<'gc> {
    Failure,
    Message {
        #[collect(require_static)]
        connection_name: WString,
        method_name: AvmString<'gc>,
        #[collect(require_static)]
        arguments: Vec<AmfValue>,
    },
}

pub(crate) enum QueuedMessageArchiveState<'gc> {
    Failure {
        source: Avm1Object<'gc>,
    },
    Message {
        source: Avm1Object<'gc>,
        connection_name: WString,
        method_name: AvmString<'gc>,
        arguments: Vec<AmfValue>,
    },
}

impl<'gc> QueuedMessageKind<'gc> {
    pub fn deliver(self, source: LocalConnectionKind<'gc>, context: &mut UpdateContext<'gc>) {
        match self {
            QueuedMessageKind::Failure => {
                source.send_status(istr!(context, "error"), context);
            }
            QueuedMessageKind::Message {
                connection_name,
                method_name,
                arguments,
            } => {
                if let Some(receiver) = context.local_connections.find_listener(&connection_name) {
                    source.send_status(istr!(context, "status"), context);
                    receiver.run_method(context, method_name, arguments);
                } else {
                    source.send_status(istr!(context, "error"), context);
                }
            }
        }
    }
}

/// An opaque handle to an actively listening LocalConnection.
/// Owning this handle represents ownership of a LocalConnection;
/// However, a LocalConnection must be manually closed, you can't just Drop this handle.
#[derive(Clone, Debug)]
pub struct LocalConnectionHandle(WString);

impl LocalConnectionHandle {
    pub(crate) fn new(name: WString) -> Self {
        Self(name)
    }

    pub(crate) fn name(&self) -> &WStr {
        self.0.as_wstr()
    }
}

/// Manages the collection of local connections.
#[derive(Clone, Collect)]
#[collect(no_drop)]
pub struct LocalConnections<'gc> {
    connections: FnvHashMap<AvmString<'gc>, LocalConnectionKind<'gc>>,
    messages: Vec<QueuedMessage<'gc>>,
}

impl<'gc> LocalConnections<'gc> {
    pub fn empty() -> Self {
        Self {
            connections: Default::default(),
            messages: Default::default(),
        }
    }

    /// Whether listener registrations or queued messages need restore support.
    pub fn has_runtime_state(&self) -> bool {
        !self.connections.is_empty() || !self.messages.is_empty()
    }

    pub fn has_queued_messages(&self) -> bool {
        !self.messages.is_empty()
    }

    pub(crate) fn avm1_registration_roots(&self) -> Vec<Avm1Object<'gc>> {
        self.connections
            .values()
            .filter_map(|connection| match connection {
                LocalConnectionKind::Avm1(object) => Some(*object),
                LocalConnectionKind::Avm2(..) => None,
            })
            .collect()
    }

    pub(crate) fn avm2_registration_states(
        &self,
    ) -> Option<Vec<(Avm2Domain<'gc>, LocalConnectionObject<'gc>, WString)>> {
        let mut states = Vec::new();
        for connection in self.connections.values() {
            let LocalConnectionKind::Avm2(domain, object) = connection else {
                continue;
            };
            states.push((*domain, *object, object.connection_name()?));
        }
        Some(states)
    }

    pub(crate) fn avm1_queued_message_states(&self) -> Option<Vec<QueuedMessageArchiveState<'gc>>> {
        self.messages
            .iter()
            .map(|message| {
                let LocalConnectionKind::Avm1(source) = &message.source else {
                    return None;
                };
                let source = *source;
                Some(match &message.kind {
                    QueuedMessageKind::Failure => QueuedMessageArchiveState::Failure { source },
                    QueuedMessageKind::Message {
                        connection_name,
                        method_name,
                        arguments,
                    } => QueuedMessageArchiveState::Message {
                        source,
                        connection_name: connection_name.clone(),
                        method_name: *method_name,
                        arguments: arguments.clone(),
                    },
                })
            })
            .collect()
    }

    pub(crate) fn restore_avm1_queued_message(
        &mut self,
        source: Avm1Object<'gc>,
        kind: QueuedMessageKind<'gc>,
    ) {
        self.messages.push(QueuedMessage {
            source: LocalConnectionKind::Avm1(source),
            kind,
        });
    }

    pub(crate) fn restore_avm1_registration(
        &mut self,
        gc: &Mutation<'gc>,
        name: WString,
        object: Avm1Object<'gc>,
    ) -> bool {
        if self.connections.contains_key(name.as_wstr()) {
            return false;
        }
        self.connections
            .insert(AvmString::new(gc, name), LocalConnectionKind::Avm1(object));
        true
    }

    pub(crate) fn restore_avm2_registration(
        &mut self,
        gc: &Mutation<'gc>,
        domain: Avm2Domain<'gc>,
        object: LocalConnectionObject<'gc>,
        name: WString,
    ) -> bool {
        if self.connections.contains_key(name.as_wstr()) {
            return false;
        }
        object.restore_connection_name(name.clone());
        self.connections.insert(
            AvmString::new(gc, name),
            LocalConnectionKind::Avm2(domain, object),
        );
        true
    }

    pub fn connect<C: Into<LocalConnectionKind<'gc>>>(
        &mut self,
        gc: &Mutation<'gc>,
        domain: &str,
        connection: C,
        name: &WStr,
    ) -> Option<LocalConnectionHandle> {
        let key = if name.starts_with(b'_') {
            name.to_ascii_lowercase()
        } else {
            let mut key = WString::from_utf8(Self::get_superdomain(domain));
            key.push_char(':');
            key.push_str(name);
            key.make_ascii_lowercase();
            key
        };

        if self.connections.contains_key(key.as_wstr()) {
            return None;
        }

        let handle = LocalConnectionHandle(key.clone());
        self.connections
            .insert(AvmString::new(gc, key), connection.into());

        Some(handle)
    }

    pub fn close(&mut self, handle: LocalConnectionHandle) {
        self.connections.remove(handle.0.as_wstr());
    }

    pub fn send<C: Into<LocalConnectionKind<'gc>>>(
        &mut self,
        domain: &str,
        source: C,
        connection_name: AvmString<'gc>,
        method_name: AvmString<'gc>,
        arguments: Vec<AmfValue>,
    ) {
        // There's two checks for "is connected":
        // 1 - At `send()` time, if there's no connections, just immediately queue up a failure
        // 2 - At `update_connections()` time, if the connection couldn't be found, queue up a failure
        // Even if one becomes available between send and update, it won't be used
        // Similarly, if one becomes unavailable between send and update, it'll error
        // If something *else* takes its place between send and update, it'll use that instead

        let mut connection_name = connection_name.to_ascii_lowercase();
        if !connection_name.contains(b':') && !connection_name.starts_with(b'_') {
            let mut result = WString::from_utf8(Self::get_superdomain(domain));
            result.push_char(':');
            result.push_str(&connection_name);
            connection_name = result;
        }

        let kind = if self.find_listener(&connection_name).is_some() {
            QueuedMessageKind::Message {
                connection_name,
                method_name,
                arguments,
            }
        } else {
            QueuedMessageKind::Failure
        };
        self.messages.push(QueuedMessage {
            source: source.into(),
            kind,
        });
    }

    fn find_listener(&self, name: &WStr) -> Option<LocalConnectionKind<'gc>> {
        self.connections.get(name).cloned()
    }

    pub fn has_listener(&self, name: &WStr) -> bool {
        self.connections.contains_key(name)
    }

    pub fn update_connections(context: &mut UpdateContext<'gc>) {
        if context.local_connections.messages.is_empty() {
            return;
        }

        for message in std::mem::take(&mut context.local_connections.messages) {
            message.kind.deliver(message.source, context);
        }
    }

    pub fn get_domain(url: &str) -> Cow<'static, str> {
        if let Ok(url) = url::Url::parse(url) {
            if url.scheme() == "file" {
                Cow::Borrowed("localhost")
            } else if let Some(domain) = url.domain() {
                Cow::Owned(domain.to_owned())
            } else {
                // no domain?
                Cow::Borrowed("localhost")
            }
        } else {
            tracing::error!("LocalConnection: Unable to parse movie URL: {url}");
            Cow::Borrowed("unknown") // this is surely an error but it'll hopefully highlight this case in issues for us
        }
    }

    pub fn get_superdomain(domain: &str) -> &str {
        domain.rsplit_once('.').map(|(_, b)| b).unwrap_or(domain)
    }
}
