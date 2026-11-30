//! Static tool catalogs: advertised tool metadata plus lookups.
//!
//! Data only. Which prompt or profile exposes a given entry is decided in
//! [`crate::gating`], never here.

pub mod cloud;
pub mod device;
pub mod hub;
pub mod kicad;

/// Appended to every shell-metacharacter refusal. A bare "refusing" left models
/// alternating `&&` and `;` forever, so say why no rewording can succeed and
/// what to do instead.
pub(crate) const NOT_A_SHELL_HINT: &str = "This tool is not a shell: it runs one CLI invocation, \
splits args on whitespace and does not parse quotes, so these characters are refused everywhere, \
including inside quoted strings. Do not retry with another separator or different quoting: it \
will be refused too. Make one call per command. If the task needs a shell or a chained remote \
command, stop and tell the user this tool cannot do it.";

pub use cloud::{
    CLOUD_WRAPPERS, CloudArgError, CloudWrapper, child_env, cloud_tool_json, cloud_wrapper,
    cloud_wrapper_for_tool,
};
pub use hub::{
    HUB_WRAPPERS, HubArgError, HubWrapper, hub_tool_json, hub_wrapper,
    hub_wrapper_for_tool,
};
pub use device::{
    DeviceReport, DeviceSource, ENV_KEY, agent_device, checkpoint_device, resolve_device,
    status_tool_json,
};
pub use kicad::{KICAD_TOOLS, is_mutating_kicad_tool, kicad_tool_json, kicad_tool_server};
