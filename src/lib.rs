//! HPC for Chimaera (plugin API 0.6): the HPCs (clusters or plain servers)
//! a project may use for compute, two notes on each, whether each is
//! connected, and Slurm jobs. It gives agents context; agents act with
//! their own terminals. Everything but `plugin.rs` is pure and tested
//! natively; `plugin.rs` is the thin glue to the host.

pub mod agent;
pub mod logs;
pub mod model;
pub mod notes;
pub mod plugin;
pub mod slurm;
pub mod ssh;
pub mod util;
pub mod view;

use chimaera_plugin_api::serde_json::{json, Value};

/// A `ui/1` tree whose root is a stack of `children`.
pub fn ui_tree(children: Vec<Value>) -> Value {
    json!({"ui": "1", "root": {"type": "stack", "gap": "large", "children": children}})
}

chimaera_plugin_api::export!(HpcPlugin);
use plugin::HpcPlugin;
