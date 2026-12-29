//! What the host does with a loaded plugin module: it calls the module's own `register`, or it lists the parts that an
//! SDK `Plugin` declares and runs none of them.

use super::{NotRun, full_name};
use pyo3::prelude::*;

/// Where a `Plugin` keeps the parts that Mercury can list, and their names in the list.
const LISTED: [(&str, &str); 3] = [
    ("_commands", "sdk:cli_command"),
    ("_memory", "sdk:memory"),
    ("_tools", "sdk:tool"),
];

/// The `Plugin` that the module exports. A `register` of the module goes first, as upstream, unless the plugin declared
/// that same function as one of its parts.
fn declaration<'py>(module: &Bound<'py, PyModule>) -> PyResult<Option<Bound<'py, PyAny>>> {
    let names = module.dict();
    let Some(plugin) = names.get_item("plugin")? else {
        return Ok(None);
    };
    // Before a plugin imports the SDK there is no `Plugin`. A look must not load the SDK for it.
    let modules = module.py().import("sys")?.getattr("modules")?;
    let sdk = modules.call_method1("get", (full_name("plugin"),))?;
    if sdk.is_none() || !plugin.is_instance(&sdk.getattr("Plugin")?)? {
        return Ok(None);
    }
    let Some(register) = names.get_item("register")? else {
        return Ok(Some(plugin));
    };
    for function in plugin.getattr("_functions")?.try_iter()? {
        if function?.is(&register) {
            return Ok(Some(plugin));
        }
    }
    Ok((!register.is_callable()).then_some(plugin))
}

/// The function that the host calls, or nothing and the names of the declared parts.
#[pyfunction]
pub fn read_entry<'py>(
    module: &Bound<'py, PyModule>,
) -> PyResult<(Option<Bound<'py, PyAny>>, Vec<&'static str>)> {
    let Some(plugin) = declaration(module)? else {
        return Ok((Some(module.getattr("register")?), Vec::new()));
    };
    let mut parts = Vec::new();
    for (list, part) in LISTED {
        if plugin.getattr(list)?.is_truthy()? {
            parts.push(part);
        }
    }
    // With nothing to list, the user would see a plugin that is ready and does nothing.
    if parts.is_empty() {
        return Err(NotRun::new_err(()));
    }
    Ok((None, parts))
}
