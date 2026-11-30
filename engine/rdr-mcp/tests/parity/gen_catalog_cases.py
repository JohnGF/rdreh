#!/usr/bin/env python3
"""Regenerate `catalog_cases.json` from the Python MCP sources.

    uv run --no-project python crates/laya-mcp/tests/parity/gen_catalog_cases.py

The Python modules import the optional `mcp` extra at module scope, so they are
read with `ast` instead of being imported: the fixture records exactly what the
Python server declares (wrapper table, advertised tool names, credential path,
blocked environment variables), not a hand-copied opinion.
"""
from __future__ import annotations

import ast
import json
import os
from pathlib import Path

REPO = Path(__file__).resolve().parents[4]
REF = Path(os.environ.get("LAYA_PY_REF", REPO / "python" / "laya"))
if not (REF / "mcp" / "cloud.py").exists():
    REF = Path.home() / ".local" / "share" / "laya" / "laya"

OUT = Path(__file__).with_name("catalog_cases.json")


def module(name: str) -> ast.Module:
    path = REF / "mcp" / name
    return ast.parse(path.read_text(encoding="utf-8"), filename=str(path))


def module_constants(tree: ast.Module) -> dict:
    found = {}
    for node in tree.body:
        target = None
        if isinstance(node, ast.Assign) and len(node.targets) == 1:
            target = node.targets[0]
        elif isinstance(node, ast.AnnAssign) and node.value is not None:
            target = node.target
        if isinstance(target, ast.Name):
            try:
                found[target.id] = ast.literal_eval(node.value)
            except (ValueError, SyntaxError):
                continue
    return found


def evaluate(node: ast.AST, constants: dict):
    """Evaluate a `str` literal, a module constant name, or their `+` sum."""
    if isinstance(node, ast.Constant):
        return node.value
    if isinstance(node, ast.Name):
        return constants[node.id]
    if isinstance(node, ast.BinOp) and isinstance(node.op, ast.Add):
        return evaluate(node.left, constants) + evaluate(node.right, constants)
    if isinstance(node, ast.Subscript):
        value = evaluate(node.value, constants)
        index = ast.literal_eval(node.slice)
        return value[index]
    raise ValueError(f"unsupported description expression: {ast.dump(node)}")


def advertised_tools(tree: ast.Module, constants: dict) -> list:
    """`@server.tool(name=..., description=...)` in declaration order."""
    tools = []
    for node in tree.body:
        if not isinstance(node, ast.FunctionDef):
            continue
        for decorator in node.decorator_list:
            if not isinstance(decorator, ast.Call):
                continue
            if not isinstance(decorator.func, ast.Attribute):
                continue
            if decorator.func.attr != "tool":
                continue
            name = None
            description = None
            for keyword in decorator.keywords:
                if keyword.arg == "name":
                    name = ast.literal_eval(keyword.value)
                elif keyword.arg == "description":
                    description = evaluate(keyword.value, constants)
            if name:
                tools.append(
                    {
                        "name": name,
                        "description": description,
                        "python_function": node.name,
                        "docstring": (ast.get_docstring(node) or "").strip(),
                    }
                )
    return tools


cloud_tree = module("cloud.py")
cloud_constants = module_constants(cloud_tree)
wrappers = cloud_constants["WRAPPERS"]

cloud = {
    "timeout_seconds": cloud_constants["_TIMEOUT_SECONDS"],
    "blocked_env": list(cloud_constants["_BLOCKED_ENV"]),
    "wrappers": [
        {
            "name": name,
            "fish_fn": value[0],
            "description": value[1],
            "default_subcommand": value[2],
        }
        for name, value in wrappers.items()
    ],
    "tools": advertised_tools(cloud_tree, cloud_constants),
    "status_doc": cloud_constants["_STATUS_DOC"],
    "cloud_hint": cloud_constants["_CLOUD_HINT"],
}

device_tree = module("device.py")
device_constants = module_constants(device_tree)

native_tree = module("native.py")
job_actions = [
    node.name for node in native_tree.body if isinstance(node, ast.FunctionDef)
]

payload = {
    "reference": str(REF),
    "cloud": cloud,
    "device": {"env_key": device_constants["_ENV_KEY"]},
    "native": {"functions": job_actions},
}
OUT.write_text(json.dumps(payload, indent=1, ensure_ascii=False) + "\n", encoding="utf-8")
print(f"wrote {OUT} from {REF}")
