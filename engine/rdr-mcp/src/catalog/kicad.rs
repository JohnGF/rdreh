//! KiCad tool catalog: the single source of truth for every KiCad tool the
//! gateway advertises and the downstream server that owns it.
//!
//! This module is data plus lookups only. Category gating (which prompt or
//! profile exposes a given entry) lives in [`crate::gating`]; nothing
//! here inspects prompt text or active categories.

/// One advertised tool, mapped to the downstream server that actually
/// implements it.
///
/// `read_only` drives category membership: read-only entries are advertised by
/// `kicad`, mutating entries only by the explicit `kicad_edit` category.
/// The gateway forwards arguments and results verbatim; it never synthesizes a
/// report for any of these names.
pub struct KicadTool {
    pub name: &'static str,
    pub description: &'static str,
    pub server: &'static str,
    pub read_only: bool,
}

const fn kt(
    name: &'static str,
    description: &'static str,
    server: &'static str,
    read_only: bool,
) -> KicadTool {
    KicadTool { name, description, server, read_only }
}

/// Every KiCad tool the gateway advertises, with its true owning server.
///
/// Names verified against live downstream `tools/list` responses on 2026-10-22:
/// - `kicad`            -> /home/john/tools/KiCAD-MCP-Server (232 tools)
/// - `kicad_jlcpcb`     -> jlcpcb_mcp.py (3 tools)
/// - `kicad_sensor_fab` -> /home/john/tools/kicad-sensor-fab/server.py (6 tools)
///
/// If a name is not in this table it is not advertised, and a call for it is
/// forwarded or rejected downstream rather than answered locally.
pub const KICAD_TOOLS: &[KicadTool] = &[
    // --- Observe: DRC / ERC / lint ---
    kt("run_drc", "Run the KiCad DRC on a board and return the report.", "kicad", true),
    kt("get_drc_violations", "List existing DRC violations for a board.", "kicad", true),
    kt("run_erc", "Run the KiCad ERC on a schematic and return the report.", "kicad", true),
    kt("validate_schematic", "Validate a schematic file and report structural errors.", "kicad", true),
    kt("lint_offgrid", "Report schematic items that are off the grid.", "kicad", true),
    kt("lint_schematic_cosmetic", "Report cosmetic schematic lint findings.", "kicad", true),
    kt("check_clearance", "Check copper clearance violations for a board.", "kicad", true),
    kt("check_courtyard_overlaps", "Check for overlapping footprint courtyards.", "kicad", true),
    kt("check_placement_clearance", "Check component-to-component placement clearance.", "kicad", true),
    kt("find_overlapping_elements", "Find geometrically overlapping board elements.", "kicad", true),
    kt("drc_inspect", "Run DRC and split violations into fabrication blockers vs cosmetic.", "kicad_sensor_fab", true),
    // --- Observe: board / project / layer metadata ---
    kt("get_board_info", "Read board metadata (size, layers, counts).", "kicad", true),
    kt("get_board_extents", "Read the board bounding box extents.", "kicad", true),
    kt("get_project_info", "Read .kicad_pro project metadata.", "kicad", true),
    kt("get_layer_list", "List the copper and technical layers of a board.", "kicad", true),
    kt("get_design_rules", "Read the board design rules and net classes.", "kicad", true),
    // --- Observe: nets ---
    kt("get_nets_list", "List all nets on a board.", "kicad", true),
    kt("get_net_connections", "List the connections belonging to a net.", "kicad", true),
    kt("get_net_pads", "List pads attached to a net.", "kicad", true),
    kt("get_net_at_point", "Resolve the net name at an XY coordinate.", "kicad", true),
    kt("get_ratsnest", "Read the unconnected ratsnest for a board.", "kicad", true),
    // --- Observe: components / footprints / pads ---
    kt("get_component_list", "List placed components with reference and value.", "kicad", true),
    kt("get_component_properties", "Read properties of one placed component.", "kicad", true),
    kt("get_component_pads", "List the pads of one placed component.", "kicad", true),
    kt("get_component_geometry", "Read geometry of one placed component.", "kicad", true),
    kt("get_footprint_info", "Read footprint library footprint metadata.", "kicad", true),
    kt("get_pad_position", "Read the absolute position of a pad.", "kicad", true),
    kt("get_pads", "List pads with position, size and net.", "kicad", true),
    kt("find_component", "Find components by reference, value or footprint.", "kicad", true),
    // --- Observe: traces / zones / regions ---
    kt("query_traces", "Query track and via segments on a board.", "kicad", true),
    kt("query_zones", "Query copper zones and their fill state.", "kicad", true),
    kt("get_elements_in_region", "List board elements inside a region.", "kicad", true),
    // --- Observe: rendered views / exports for inspection ---
    kt("get_board_2d_view", "Render a 2D board view for inspection.", "kicad", true),
    kt("get_schematic_view", "Render a schematic view for inspection.", "kicad", true),
    // --- Observe: schematic graph ---
    kt("list_schematic_nets", "List nets and their connected pins from a schematic.", "kicad", true),
    kt("list_schematic_components", "List schematic components with properties.", "kicad", true),
    kt("inspect_schematic", "Read Ref/Value/Footprint/LCSC for every schematic instance.", "kicad_jlcpcb", true),
    kt("net2llm", "Export the schematic netlist graph as structured Markdown.", "kicad_sensor_fab", true),
    // --- Observe: part lookup ---
    kt("search_jlcpcb_parts", "Search the local JLCPCB parts database by value, description and package.", "kicad_jlcpcb", true),
    kt("search_footprints", "Search footprint libraries by name.", "kicad", true),
    kt("search_symbols", "Search symbol libraries by name.", "kicad", true),
    // --- Edit: only via the explicit `kicad_edit` category ---
    kt("open_board", "Open a board as the active board in the downstream server.", "kicad", false),
    kt("open_project", "Open a project as the active project in the downstream server.", "kicad", false),
    kt("save_board", "Save the active board.", "kicad", false),
    kt("save_project", "Save the active project.", "kicad", false),
    kt("save_as", "Save the active board or project under a new path.", "kicad", false),
    kt("reload_board", "Reload the active board from disk.", "kicad", false),
    kt("snapshot_project", "Snapshot the project before editing.", "kicad", false),
    kt("add_board_outline", "Add a board outline (edge cuts).", "kicad", false),
    kt("replace_board_outline", "Replace the board outline (edge cuts).", "kicad", false),
    kt("add_board_text", "Add free text to a board layer.", "kicad", false),
    kt("add_layer", "Add a copper layer to the board stackup.", "kicad", false),
    kt("set_active_layer", "Change the active layer.", "kicad", false),
    kt("set_board_origin", "Set the board origin.", "kicad", false),
    kt("set_board_size", "Set the board size.", "kicad", false),
    kt("set_design_rules", "Modify board design rules.", "kicad", false),
    kt("set_layer_constraints", "Modify per-layer constraints.", "kicad", false),
    kt("set_footprint_type", "Change a footprint's type attribute.", "kicad", false),
    kt("set_library_table_uri", "Change a library table URI.", "kicad", false),
    kt("add_net", "Add a net to the board.", "kicad", false),
    kt("assign_net_to_class", "Assign a net to a net class.", "kicad", false),
    kt("add_mounting_hole", "Add a mounting hole footprint.", "kicad", false),
    kt("add_copper_pour", "Add a copper pour zone.", "kicad", false),
    kt("add_gnd_stitching_vias", "Add ground stitching vias.", "kicad", false),
    kt("refill_zones", "Refill all copper zones.", "kicad", false),
    kt("add_via", "Add a via.", "kicad", false),
    kt("route_trace", "Route a single track segment.", "kicad", false),
    kt("route_arc_trace", "Route an arc track segment.", "kicad", false),
    kt("route_differential_pair", "Route a differential pair.", "kicad", false),
    kt("route_pad_to_pad", "Route pad to pad.", "kicad", false),
    kt("autoroute", "Autoroute the board.", "kicad", false),
    kt("modify_trace", "Modify an existing track segment.", "kicad", false),
    kt("delete_trace", "Delete a track or via.", "kicad", false),
    kt("delete_component", "Delete a placed component.", "kicad", false),
    kt("place_component", "Place a component.", "kicad", false),
    kt("place_component_array", "Place an array of components.", "kicad", false),
    kt("move_component", "Move a placed component.", "kicad", false),
    kt("batch_move_components", "Move several components at once.", "kicad", false),
    kt("align_components", "Align components to a common axis.", "kicad", false),
    kt("rotate_component", "Rotate a placed component.", "kicad", false),
    kt("replace_component", "Replace a component with another.", "kicad", false),
    kt("edit_component", "Edit component fields.", "kicad", false),
    kt("add_component_3d_model", "Attach a 3D model to a component.", "kicad", false),
    kt("add_footprint_3d_model", "Attach a 3D model to a footprint.", "kicad", false),
    kt("edit_footprint_pad", "Edit a footprint pad.", "kicad", false),
    kt("move_footprint_text", "Move footprint text.", "kicad", false),
    kt("update_graphic", "Update a graphic item.", "kicad", false),
    kt("add_no_connect", "Add a no-connect marker.", "kicad", false),
    kt("add_schematic_component", "Add a component to a schematic.", "kicad", false),
    kt("edit_schematic_component", "Edit a schematic component.", "kicad", false),
    kt("replace_schematic_component", "Replace a schematic component.", "kicad", false),
    kt("move_schematic_component", "Move a schematic component.", "kicad", false),
    kt("rotate_schematic_component", "Rotate a schematic component.", "kicad", false),
    kt("add_schematic_wire", "Add a schematic wire.", "kicad", false),
    kt("add_schematic_net_label", "Add a schematic net label.", "kicad", false),
    kt("move_schematic_net_label", "Move a schematic net label.", "kicad", false),
    kt("add_schematic_hierarchical_label", "Add a hierarchical label.", "kicad", false),
    kt("add_schematic_text", "Add text to a schematic.", "kicad", false),
    kt("add_hierarchical_sheet", "Add a hierarchical sheet.", "kicad", false),
    kt("add_sheet_pin", "Add a sheet pin.", "kicad", false),
    kt("set_sheet_property", "Set a sheet property.", "kicad", false),
    kt("remove_hierarchical_sheet", "Remove a hierarchical sheet.", "kicad", false),
    kt("add_symbol_property", "Add a symbol property.", "kicad", false),
    kt("add_library_symbol_property", "Add a library symbol property.", "kicad", false),
    kt("set_schematic_component_property", "Set a schematic component property.", "kicad", false),
    kt("remove_schematic_component_property", "Remove a schematic component property.", "kicad", false),
    kt("set_schematic_property_position", "Set a schematic property position.", "kicad", false),
    kt("set_symbol_pin_type", "Set a symbol pin electrical type.", "kicad", false),
    kt("rename_symbol", "Rename a symbol.", "kicad", false),
    kt("repair_flat_symbols", "Repair flattened symbol instances.", "kicad", false),
    kt("update_symbol_from_library", "Update a symbol from its library definition.", "kicad", false),
    kt("replace_instance_lib_ids", "Rewrite instance library ids.", "kicad", false),
    kt("sync_schematic_to_board", "Push schematic changes to the board.", "kicad", false),
    kt("backannotate_footprints", "Backannotate footprint changes to the schematic.", "kicad", false),
    kt("snap_to_grid", "Snap items to the grid.", "kicad", false),
    kt("register_footprint_library", "Register a footprint library.", "kicad", false),
    kt("register_symbol_library", "Register a symbol library.", "kicad", false),
    kt("remove_library_table_entry", "Remove a library table entry.", "kicad", false),
    kt("generate_netlist", "Generate a netlist file.", "kicad", false),
    kt("export_3d", "Export a 3D model.", "kicad", false),
    kt("export_3d_cli", "Export a 3D model via kicad-cli.", "kicad", false),
    kt("export_bom", "Export a BOM.", "kicad", false),
    kt("export_drill", "Export drill files.", "kicad", false),
    kt("export_dsn", "Export a DSN file.", "kicad", false),
    kt("export_gencad", "Export GenCAD.", "kicad", false),
    kt("export_gerber", "Export a Gerber layer.", "kicad", false),
    kt("export_gerbers", "Export all Gerber layers.", "kicad", false),
    kt("export_ipc2581", "Export IPC-2581.", "kicad", false),
    kt("export_ipcd356", "Export IPC-D-356.", "kicad", false),
    kt("export_netlist", "Export a netlist.", "kicad", false),
    kt("export_odb", "Export ODB++.", "kicad", false),
    kt("export_pcb_dxf", "Export board DXF.", "kicad", false),
    kt("export_pcb_pdf", "Export board PDF.", "kicad", false),
    kt("export_pcb_svg", "Export board SVG.", "kicad", false),
    kt("export_pdf", "Export PDF.", "kicad", false),
    kt("export_position_file", "Export a position file.", "kicad", false),
    kt("export_sch_bom", "Export a schematic BOM.", "kicad", false),
    kt("export_sch_dxf", "Export schematic DXF.", "kicad", false),
    kt("export_sch_hpgl", "Export schematic HPGL.", "kicad", false),
    kt("export_sch_ps", "Export schematic PostScript.", "kicad", false),
    kt("export_sch_python_bom", "Export a Python-generated schematic BOM.", "kicad", false),
    kt("export_schematic_pdf", "Export schematic PDF.", "kicad", false),
    kt("export_schematic_svg", "Export schematic SVG.", "kicad", false),
    kt("export_svg", "Export SVG.", "kicad", false),
    kt("export_symbol", "Export a symbol.", "kicad", false),
    kt("export_vrml", "Export VRML.", "kicad", false),
    kt("import_easyeda_part", "Import an EasyEDA/LCSC part into project libraries.", "kicad_sensor_fab", false),
    kt("assign_schematic_lcsc", "Write LCSC properties onto schematic components.", "kicad_jlcpcb", false),
    kt("clear_footprint_silkscreen", "Clear footprint silkscreen graphics.", "kicad_sensor_fab", false),
    kt("verify_and_create_sensor_keepouts", "Create or verify electrode sensor keepouts.", "kicad_sensor_fab", false),
    kt("fix_starved_thermals", "Repair starved thermal relief connections.", "kicad_sensor_fab", false),
];

/// Serialise one catalog entry into the tool object the gateway advertises.
pub fn kicad_tool_json(entry: &KicadTool) -> serde_json::Value {
    // The downstream server owns the authoritative input schema; the gateway
    // forwards arguments unmodified, so the advertised schema stays open rather
    // than duplicating (and drifting from) the real one.
    serde_json::json!({
        "name": entry.name,
        "description": entry.description,
        "inputSchema": { "type": "object", "additionalProperties": true },
        "annotations": { "readOnlyHint": entry.read_only }
    })
}

/// Resolve a known KiCad tool name to the downstream server that implements it.
pub fn kicad_tool_server(name: &str) -> Option<&'static str> {
    KICAD_TOOLS.iter().find(|t| t.name == name).map(|t| t.server)
}

/// Verbs that mutate a board, schematic or project on disk. Used to classify
/// downstream tools that are real but not hand-listed in [`KICAD_TOOLS`], so
/// the observe-only guarantee does not depend on perfect enumeration.
const MUTATING_PREFIXES: &[&str] = &[
    "add_", "align_", "apply_", "assign_", "backannotate_", "batch_", "clear_",
    "close_", "create_", "delete_", "edit_", "export_", "fill_", "fix_",
    "generate_", "import_", "insert_", "load_", "modify_", "move_", "open_",
    "overwrite_", "place_", "refill_", "register_", "reload_", "remove_",
    "rename_", "repair_", "replace_", "rotate_", "route_", "save_", "set_",
    "snap_", "sync_", "toggle_", "update_", "verify_",
];

/// True when calling `name` would change board/schematic/project state.
pub fn is_mutating_kicad_tool(name: &str) -> bool {
    if let Some(entry) = KICAD_TOOLS.iter().find(|t| t.name == name) {
        return !entry.read_only;
    }
    name == "autoroute" || MUTATING_PREFIXES.iter().any(|p| name.starts_with(p))
}
