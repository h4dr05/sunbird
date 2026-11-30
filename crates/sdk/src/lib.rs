//! The one dependency a Sunbird wasm plugin needs. `sunbird_sdk::plugin` and
//! the derives expand to paths through this crate, so a plugin's
//! `wit-bindgen` and allocator always match the SDK's.

pub use sunbird_sdk_macros::{
   Choice,
   FromJson,
   Settings,
   Tag,
   ToJson,
   plugin,
};
#[doc(hidden)]
pub use talc;
#[doc(hidden)]
pub use wit_bindgen;
