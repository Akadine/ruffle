//! Garbage-collectable XML DOM impl

mod iterators;
mod tree;

pub(crate) use tree::XmlNodeRestoreBackup;
pub use tree::{ELEMENT_NODE, TEXT_NODE, XmlNode};
