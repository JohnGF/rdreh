#!/usr/bin/env python3
"""Minimal zero-dependency HTTP bridge and voice-command router for rdreh."""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import re
import shlex
import shutil
import ssl
import subprocess
import time
from http import HTTPStatus
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from typing import Any
from urllib.parse import parse_qs, urlparse
from zipfile import BadZipFile, ZipFile

HERE = Path(__file__).resolve().parent
STATIC_DIR = HERE / "static"
DEFAULT_LOCAL_RDR = HERE.parent / "target" / "release" / "rdr"
APK_PATH = Path(
    os.environ.get("RDR_VOICE_APK")
    or (HERE / "android" / "app" / "build" / "outputs" / "apk" / "debug" / "app-debug.apk")
)
_APK_CACHE: tuple[tuple[int, int, int, int, int], dict[str, Any]] | None = None


def _apk_metadata() -> dict[str, Any]:
    global _APK_CACHE
    try:
        apk = APK_PATH.open("rb")
    except FileNotFoundError:
        return {"ok": True, "available": False}
    with apk:
        st = os.fstat(apk.fileno())
        key = (st.st_dev, st.st_ino, st.st_mtime_ns, st.st_ctime_ns, st.st_size)
        if _APK_CACHE is not None and _APK_CACHE[0] == key:
            return _APK_CACHE[1]
        h = hashlib.sha256()
        for chunk in iter(lambda: apk.read(65536), b""):
            h.update(chunk)
        metadata = {
            "ok": True,
            "available": True,
            "size": st.st_size,
            "mtime": int(st.st_mtime),
            "sha256": h.hexdigest(),
        }
        try:
            with ZipFile(apk) as archive:
                version = json.loads(archive.read("assets/rdreh-version.json"))
            if isinstance(version, dict) and type(version.get("version_code")) is int and isinstance(version.get("version_name"), str):
                metadata.update(version_code=version["version_code"], version_name=version["version_name"])
        except (BadZipFile, KeyError, ValueError):
            pass
        _APK_CACHE = (key, metadata)
        return metadata

ANSI_RE = re.compile(r"\x1b\[[0-9;?]*[ -/]*[@-~]|\x1b\][^\x07\x1b]*(?:\x07|\x1b\\)")
BOX_RE = re.compile(r"[─│┌┐└┘├┤┬┴┼╭╮╰╯═║╔╗╚╝╠╣╦╩╬▀▄█▌▐░▒▓]+")

# TUI footer / status / chrome lines that should never be spoken aloud
TUI_CHROME_RE = re.compile(
    r"(?i)^(?:"
    r"(?:auto mode on|bypass permissions(?: on)?|shift\+tab|esc to interrupt|esc to cancel|"
    r"enter to select|enter to confirm|[↑↓←→\s]+to navigate|[↑↓←→\s]+to manage|ctrl\+[a-z] to|"
    r"type a message|type your message|send a message)(?:\s*·.*|\s+to\s+\w+(?: \w+){0,4}|\.{0,3})|"
    r"(?:auto|plan|ask|edit|normal|yolo|bypass|default)\s+·\s+.*|"
    r".*\s+·\s+(?:low|medium|high|max|fast|minimal)(?:\s+·\s+.*)?|"
    r"(?:baked|churned|cooked|worked|thought|brewed|ran)\s+for\s+\d+[hms].*|"
    r"(?:ran|read|edited|wrote|created|deleted|searched|listed|fetched)\s+\d+\s+(?:shell|command|file|match|line).*|"
    r"(?:loading|thinking|working|streaming)[.…]{0,3}|"
    r"(?:bash command|command output|press enter to continue)|"
    r"(?:\?|/|@|!)\s+for\s+(?:shortcuts|commands|files|shell mode)"
    r")$"
)

ACTION_PROMPT_RE = re.compile(
    r"(?i)(?:"
    r"\[[yn]/[yn]\]|\([yn]/[yn]\)|\(yes/no\)|"
    r"\b(?:do you want to|would you like to)\b|"
    r"\b(?:please confirm|waiting for (?:approval|confirmation|input|user)|permission required|"
    r"approve this|allow this|allow execution|requested permissions?|approval required|"
    r"select an option|choose an option|please do this now)\b"
    r")"
)

MENU_HINT_RE = re.compile(
    r"(?i)^(?:press\s+)?(?:enter|return|esc(?:ape)?|(?:up|down)(?:/down)?|"
    r"[↑↓←→]+(?:\s*/\s*[↑↓←→]+)?)\s+(?:to\s+)?"
    r"(?:select|submit|confirm|accept|cancel|go back|navigate|move|choose|dismiss)\b"
)

NUMBERED_OPT_RE = re.compile(r"^\s*(?:[❯›▸▹►•\-*]\s*)?(\d{1,2})[.)]\s+(.+)$")
OPTION_CURSOR_RE = re.compile(r"^\s*[❯›▸▹►]\s*\d{1,2}[.)]\s+")
OPTION_CTX_RE = re.compile(
    r"(?i)\b(?:choose|select|pick|prefer|reply|enter\s+(?:a\s+)?number|which\s+(?:one|option|approach))\b"
)
PROMPT_INPUT_RE = re.compile(r"^\s*[❯›$%#]\s*(.*)$")
MARKDOWN_HEADING_RE = re.compile(r"^#{1,6}\s+\S")
TOOL_ROW_RE = re.compile(
    r"^(?:[•●]\s+)?(?:"
    r"Ran\s+(?:\$\s+|(?:cd|git|rg|cat|sed|ls|python3?|pytest|uv|npm|cargo|bash)\s+)|"
    r"Explored\s*$|Edited\s+\S+(?:\s+\(\+\d+\s+-\d+\))?$|[└⎿]\s*\S)"
)
LEADING_SYMBOL_RE = re.compile(r"^[\s●○◉◎◆◇▪▫▸▹►◄▲▼❯›»«✓✔✗✘⚠⚡✻✽✶✳✢⏵⏸⏹⏎←→↑↓↔↕↩↪·•‣⁃⠋⠙⠹⠸⠼⠴⠦⠧⠇⠏\-*]+")


def resolve_rdr_bin() -> str:
    env_bin = os.environ.get("RDR_BIN")
    if env_bin:
        return env_bin
    if DEFAULT_LOCAL_RDR.exists() and os.access(DEFAULT_LOCAL_RDR, os.X_OK):
        return str(DEFAULT_LOCAL_RDR)
    found = shutil.which("rdr")
    if found:
        return found
    raise RuntimeError("Could not find `rdr` binary. Set RDR_BIN or build rdreh.")


def run_rdr(rdr_bin: str, session: str | None, args: list[str]) -> str:
    cmd = [rdr_bin]
    if session:
        cmd.extend(["--session", session])
    cmd.extend(args)
    proc = subprocess.run(cmd, capture_output=True, text=True, timeout=5)
    if proc.returncode != 0:
        err = proc.stderr.strip() or proc.stdout.strip() or f"rdr exited with {proc.returncode}"
        raise RuntimeError(err)
    return proc.stdout


def sanitize_for_speech(text: str) -> str:
    """Keep only spoken words, digits, and natural pause/sentence punctuation."""
    s = ANSI_RE.sub("", text)
    s = BOX_RE.sub(" ", s)
    # Normalize common typographic punctuation before stripping symbols
    s = s.replace("\u2018", "'").replace("\u2019", "'")
    s = s.replace("\u201c", " ").replace("\u201d", " ")
    s = s.replace("\u2013", "-").replace("\u2014", ", ")
    s = s.replace("&", " and ")
    # Convert semicolons and non-prose colons (e.g. :8765) to soft pauses/spaces
    s = s.replace(";", ", ")
    s = re.sub(r":(?!\s)", " ", s)
    # Remove markdown emphasis/code ticks, paths, brackets, and operators
    s = re.sub(r"[`*_~#|\\/<>\[\]{}=+$@^]+", " ", s)
    # Replace parentheses with soft pauses
    s = s.replace("(", ", ").replace(")", ", ")
    # Remove dots inside filenames/IPs/versions (e.g. server.py, 10.0.0.100)
    s = re.sub(r"(?<=\w)\.(?=\w)", " ", s)
    # Keep apostrophes only inside contractions/possessives (e.g. don't, agent's)
    s = re.sub(r"(?<![A-Za-z])'|'(?![A-Za-z])", " ", s)
    # Keep % only immediately after digits (e.g. 50%)
    s = re.sub(r"(?<!\d)%", " ", s)
    # Strip any remaining non-letter/non-digit characters except basic sentence punctuation
    s = re.sub(r"[^A-Za-z0-9.,?!:'\-\s%]", " ", s)
    # Convert spaced dashes into comma pauses, keeping intra-word hyphens (e.g. rdreh-voice, 20-30)
    s = re.sub(r"\s+-+\s+", ", ", s)
    s = re.sub(r"(?<!\w)-+|-(?!\w)", " ", s)
    # Clean up punctuation spacing and repeated punctuation
    s = re.sub(r"\s+([.,?!:])", r"\1", s)
    s = re.sub(r"([.,?!:]){2,}", r"\1", s)
    s = re.sub(r"(?:(?<=^)|(?<=\s))[.,?!:]+(?=\s|$)", " ", s)
    s = re.sub(r"\s+", " ", s).strip()
    return s.strip(" ,:-")


def _extract_clean_lines(text: str) -> list[str]:
    stripped = ANSI_RE.sub("", text)
    cleaned: list[str] = []
    fence = ""
    for raw in stripped.splitlines():
        # Keep tool-output branches distinguishable from box borders.
        if TOOL_ROW_RE.match(raw.strip()):
            continue
        ln = re.sub(r"\s+", " ", BOX_RE.sub(" ", raw)).strip()
        if not ln:
            continue
        marker = re.match(r"^(`{3,}|~{3,})", ln)
        if fence:
            if marker and marker.group(1).startswith(fence) and not ln[marker.end():].strip():
                fence = ""
            continue
        if marker:
            fence = marker.group(1)
            continue
        # Preserve numbered option lines even if prefixed by cursor marker (e.g. "❯ 1. Yes")
        if NUMBERED_OPT_RE.match(ln):
            cleaned.append(ln)
            continue
        # Drop bottom prompt input lines ("❯", "❯ some typed text")
        if PROMPT_INPUT_RE.match(ln) and not MARKDOWN_HEADING_RE.match(ln):
            continue
        # Drop lines with no alphanumeric content (pure dividers/spinners/symbols)
        if not re.search(r"[A-Za-z0-9]", ln):
            continue
        no_marker = LEADING_SYMBOL_RE.sub("", ln).strip()
        if not no_marker or not re.search(r"[A-Za-z0-9]", no_marker):
            continue
        if TUI_CHROME_RE.match(no_marker) or MENU_HINT_RE.match(ln):
            continue
        cleaned.append(ln)
    return cleaned


def _extract_options(lines: list[str]) -> tuple[str, list[dict[str, Any]], bool] | None:
    """Return question, options, and whether the list has a menu cursor."""
    opt_indices = [i for i, ln in enumerate(lines) if NUMBERED_OPT_RE.match(ln)]
    if len(opt_indices) < 2:
        return None
    last_group: list[int] = [opt_indices[-1]]
    for idx in reversed(opt_indices[:-1]):
        next_idx = last_group[-1]
        number = int(NUMBERED_OPT_RE.match(lines[idx]).group(1))
        next_number = int(NUMBERED_OPT_RE.match(lines[next_idx]).group(1))
        if next_idx - idx <= 3 and next_number == number + 1:
            last_group.append(idx)
        else:
            break
    last_group.reverse()
    if len(last_group) < 2:
        return None

    first_opt = last_group[0]
    if last_group[-1] != len(lines) - 1:
        return None
    ctx_start = max(0, first_opt - 3)
    ctx_lines = [LEADING_SYMBOL_RE.sub("", ln).strip() for ln in lines[ctx_start:first_opt]]
    ctx_lines = [c for c in ctx_lines if c]
    question_start = next(
        (i for i in range(len(ctx_lines) - 1, -1, -1)
         if ctx_lines[i].endswith("?") or ACTION_PROMPT_RE.search(ctx_lines[i])),
        0,
    )
    ctx_text = " ".join(ctx_lines[question_start:])
    has_cursor = any(OPTION_CURSOR_RE.match(lines[i]) for i in last_group)
    is_prompt_ctx = (
        "?" in ctx_text
        or bool(ACTION_PROMPT_RE.search(ctx_text))
        or bool(OPTION_CTX_RE.search(ctx_text))
    )
    if not (has_cursor or is_prompt_ctx):
        return None
    options: list[dict[str, Any]] = []
    for position, idx in enumerate(last_group):
        match = NUMBERED_OPT_RE.match(lines[idx])
        end = last_group[position + 1] if position + 1 < len(last_group) else idx + 1
        label = " ".join([match.group(2), *lines[idx + 1:end]])
        options.append({"num": int(match.group(1)), "label": label})
    if len(options) < 2:
        return None
    return ctx_text, options, has_cursor


def _truncate_spoken(text: str, max_chars: int) -> str:
    if len(text) <= max_chars:
        return text
    cut = text[:max_chars].rsplit(" ", 1)[0].rstrip(" ,;:-")
    return cut + "." if cut and cut[-1] not in ".?!" else cut


def analyze_for_tts(text: str, *, max_chars: int = 480) -> dict[str, Any]:
    """Extract only relevant spoken content and classify whether user action is needed."""
    lines = _extract_clean_lines(text)
    if not lines:
        return {"kind": "finished", "spoken": "", "message": "", "question": "", "options": []}
    full_message = "\n".join(lines[-25:])

    # 1. Check for numbered options / choices (e.g. permission menu or multi-choice question)
    extracted = _extract_options(lines[-20:])
    if extracted is not None:
        ctx, options, numbered_menu = extracted
        parts = [ctx] if ctx else []
        for opt in options:
            parts.append(f"Option {opt['num']}: {opt['label']}.")
        raw_spoken = " ".join(parts)
        spoken = sanitize_for_speech(raw_spoken)
        kind = "action" if ACTION_PROMPT_RE.search(raw_spoken) else "question"
        return {
            "kind": kind,
            "spoken": _truncate_spoken(spoken, max_chars),
            "message": full_message,
            "question": ctx,
            "options": options,
            "numbered_menu": numbered_menu,
        }

    # 2. Check recent lines for explicit action/permission prompt or a direct question
    recent_lines = lines[-10:]
    # A subsequent response supersedes any earlier cursor-driven menu.
    last_cursor = next(
        (i for i in range(len(recent_lines) - 1, -1, -1)
         if OPTION_CURSOR_RE.match(recent_lines[i])),
        None,
    )
    if last_cursor is not None:
        after_menu = last_cursor + 1
        while after_menu < len(recent_lines) and NUMBERED_OPT_RE.match(recent_lines[after_menu]):
            after_menu += 1
        if after_menu < len(recent_lines):
            recent_lines = recent_lines[after_menu:]
    recent = [LEADING_SYMBOL_RE.sub("", ln).strip() for ln in recent_lines]
    recent = [ln for ln in recent if ln]
    latest = recent[-1] if recent else ""
    if ACTION_PROMPT_RE.search(latest):
        spoken = sanitize_for_speech(latest)
        return {
            "kind": "action",
            "spoken": _truncate_spoken(spoken, max_chars),
            "message": full_message,
            "question": latest,
            "options": [],
        }

    if latest.endswith("?"):
        spoken = sanitize_for_speech(latest)
        return {
            "kind": "question",
            "spoken": _truncate_spoken(spoken, max_chars),
            "message": full_message,
            "question": latest,
            "options": [],
        }

    # 3. Normal completion: read the concluding prose (skipping code/noise if possible)
    prose = [ln for ln in recent if len(ln.split()) >= 3]
    chosen = prose[-4:] if prose else recent[-3:]
    spoken = sanitize_for_speech(" ".join(chosen))
    return {
        "kind": "finished",
        "spoken": _truncate_spoken(spoken, max_chars),
        "message": full_message,
        "question": "",
        "options": [],
    }


def clean_for_tts(text: str, max_lines: int = 6, max_chars: int = 420) -> str:
    del max_lines  # Kept for signature compatibility
    return analyze_for_tts(text, max_chars=max_chars)["spoken"] or "No recent output."


GENERIC_SHELL_NAMES = {
    "fish",
    "bash",
    "zsh",
    "sh",
    "agy",
    "claude",
    "opencode",
    "codex",
    "env",
    "uv",
    "python",
    "python3",
    "node",
}


def pane_job_label(cwd: str, title: str) -> str:
    """Build a short spoken identifier from the pane directory and/or chat title."""
    cwd_clean = (cwd or "").strip().rstrip("/")
    home_dir = str(Path.home()).rstrip("/")
    dir_name = ""
    if cwd_clean and cwd_clean != home_dir:
        dir_name = sanitize_for_speech(Path(cwd_clean).name)

    chat = (title or "").strip()
    # Strip trailing " - fish", " - agy", etc.
    chat = re.sub(r"\s+-\s+(?:fish|bash|zsh|sh|agy|claude|opencode|codex|env)\s*$", "", chat, flags=re.IGNORECASE)
    # Strip leading path prefix like "~/git/proj: " or "~: "
    chat = re.sub(r"^(?:~|/[A-Za-z0-9_.\-/]+)\s*[:\-]\s*", "", chat)
    # If the remaining title is just a filesystem path (e.g. "~/git/rdreh-voice"), ignore it
    if re.match(r"^(?:~(?:/.*)?|/[A-Za-z0-9_.\-/]*)$", chat):
        chat = ""
    # Strip leading "claude - " or "agy - " prefix if a descriptive title follows
    chat = re.sub(r"^(?:agy|claude|opencode|codex)\s+-\s+", "", chat, flags=re.IGNORECASE)
    chat_clean = sanitize_for_speech(chat)

    if chat_clean.lower() in GENERIC_SHELL_NAMES or chat_clean in {"", "~"}:
        chat_clean = ""
    if dir_name and chat_clean and chat_clean.lower() == dir_name.lower():
        chat_clean = ""

    if dir_name and chat_clean:
        return f"in {dir_name}, {chat_clean}"
    if dir_name:
        return f"in {dir_name}"
    if chat_clean:
        return f"on {chat_clean}"
    return ""


def format_pane_announcement(
    who: str,
    state: str,
    analysis: dict[str, str],
    *,
    job_label: str = "",
) -> str:
    kind = analysis.get("kind", "finished")
    spoken = analysis.get("spoken", "")
    subject = f"{who} {job_label}".strip() if job_label else who
    if kind == "question":
        lead = f"{subject} is asking a question."
        return f"{lead} {spoken}".strip() if spoken else lead
    if kind == "action":
        lead = f"{subject} needs action."
        return f"{lead} {spoken}".strip() if spoken else lead
    if state == "working":
        lead = f"{subject} is working."
        return f"{lead} {spoken}".strip() if spoken else lead
    lead = f"{subject} finished."
    parts = [lead]
    if spoken:
        parts.append(spoken)
    parts.append("What are your actions?")
    return " ".join(parts)


def fetch_panes(rdr_bin: str, session: str | None) -> dict[str, Any]:
    raw_list = json.loads(run_rdr(rdr_bin, session, ["list"]))
    counts_raw = run_rdr(rdr_bin, session, ["counts"]).strip().split()
    counts = {
        "total": int(counts_raw[0]) if len(counts_raw) > 0 else 0,
        "busy": int(counts_raw[1]) if len(counts_raw) > 1 else 0,
        "finished": int(counts_raw[2]) if len(counts_raw) > 2 else 0,
    }

    flat_panes: list[dict[str, Any]] = []
    workspaces: list[dict[str, Any]] = []
    global_num = 1
    agent_num = 1
    for ws in raw_list.get("workspaces", []):
        ws_idx = ws.get("index")
        ws_name = ws.get("name") or f"ws-{ws_idx}"
        ws_panes: list[dict[str, Any]] = []
        for ws_pane_idx, pane in enumerate(ws.get("panes", []), start=1):
            state_raw = str(pane.get("state") or "unknown").lower()
            is_agent = bool(pane.get("agent"))
            center_status = pane.get("center_status")
            if center_status not in {"needs_input", "working", "ready", "inactive"}:
                if not is_agent:
                    center_status = "inactive"
                elif pane.get("needs_input"):
                    center_status = "needs_input"
                elif state_raw == "working" or (state_raw == "unknown" and pane.get("recent_output")):
                    center_status = "working"
                elif state_raw == "idle":
                    center_status = "ready"
                else:
                    center_status = "inactive"
            state_raw = "working" if center_status == "working" else "idle"
            title = pane.get("title") or ""
            if title.strip().lower() == "unknown":
                title = ""
            assigned_agent_num = agent_num if is_agent else None
            if is_agent:
                agent_num += 1
            item = {
                "global_num": global_num,
                "ws_pane_num": ws_pane_idx,
                "agent_num": assigned_agent_num,
                "id": pane["id"],
                "workspace_index": ws_idx,
                "workspace_name": ws_name,
                "focused": bool(pane.get("focused")),
                "command": pane.get("command") or "",
                "launcher": LAUNCH_AGENTS.get(pane.get("launcher"), ""),
                "title": title,
                "agent": is_agent,
                "state": state_raw,
                "center_status": center_status,
                "codex_auto_compact_percent": pane.get("codex_auto_compact_percent"),
                "cwd": pane.get("cwd") or "",
                "job_label": pane_job_label(pane.get("cwd") or "", title),
            }
            flat_panes.append(item)
            ws_panes.append(item)
            global_num += 1

        workspaces.append(
            {
                "index": ws_idx,
                "name": ws_name,
                "layout": ws.get("layout") or "",
                "active": bool(ws.get("active")),
                "panes": ws_panes,
            }
        )

    return {"ok": True, "counts": counts, "workspaces": workspaces, "panes": flat_panes}


def resolve_target_pane(
    panes: list[dict[str, Any]],
    ref: int | None,
    *,
    view_mode: str = "agents",
    active_workspace: int | None = None,
    ws_ref: int | None = None,
) -> dict[str, Any] | None:
    if ws_ref is not None:
        local = [p for p in panes if p["workspace_index"] == ws_ref]
        if ref is None:
            return next((p for p in local if p["focused"]), local[0] if local else None)
        return next((p for p in local if p.get("ws_pane_num") == ref), None)

    if ref is None:
        if view_mode == "workspace" and active_workspace is not None:
            return resolve_target_pane(panes, None, ws_ref=active_workspace)
        if active_workspace is not None:
            ws_focused = next(
                (p for p in panes if p["workspace_index"] == active_workspace and p["focused"]),
                None,
            )
            if ws_focused:
                return ws_focused
        if view_mode == "agents":
            agent_focused = next((p for p in panes if p["agent"] and p["focused"]), None)
            if agent_focused:
                return agent_focused
            first_agent = next((p for p in panes if p["agent"]), None)
            if first_agent:
                return first_agent
        return next((p for p in panes if p["focused"]), panes[0] if panes else None)

    if view_mode == "agents":
        by_agent = next((p for p in panes if p["agent_num"] == ref), None)
        if by_agent:
            return by_agent

    if view_mode == "workspace" and active_workspace is not None:
        by_ws = next(
            (p for p in panes if p["workspace_index"] == active_workspace and p["ws_pane_num"] == ref),
            None,
        )
        if by_ws:
            return by_ws

    by_global = next((p for p in panes if p["global_num"] == ref), None)
    if by_global:
        return by_global
    return next((p for p in panes if p["id"] == ref), None)


def pane_label_num(pane: dict[str, Any], view_mode: str = "agents") -> int:
    if view_mode == "agents" and pane.get("agent_num") is not None:
        return int(pane["agent_num"])
    if view_mode == "workspace" and pane.get("ws_pane_num") is not None:
        return int(pane["ws_pane_num"])
    return int(pane.get("global_num") or pane["id"])


def send_to_pane(rdr_bin: str, session: str | None, pane_id: int, text: str, enter: bool) -> None:
    if text:
        run_rdr(rdr_bin, session, ["send", "--no-enter", str(pane_id), "--", text])
        if enter:
            time.sleep(0.06)
            run_rdr(rdr_bin, session, ["send", str(pane_id), ""])
    elif enter:
        run_rdr(rdr_bin, session, ["send", str(pane_id), ""])


SPOKEN_NUMS = {
    "zero": "0",
    "one": "1",
    "two": "2",
    "three": "3",
    "tree": "3",
    "free": "3",
    "four": "4",
    "for": "4",
    "five": "5",
    "six": "6",
    "seven": "7",
    "eight": "8",
    "ate": "8",
    "nine": "9",
    "ten": "10",
    "won": "1",
    "to": "2",
    "too": "2",
    "tool": "2",
}


def normalize_spoken_targets(text: str) -> str:
    """Convert spoken target numbers and STT homophones like 'agents tree' -> 'agent 3'."""
    text = re.sub(r"\bpageantry\b", "agent 3", text, flags=re.IGNORECASE)
    words = "|".join(SPOKEN_NUMS.keys())
    pattern = re.compile(
        rf"\b(agents?|panes?|windows?|workspaces?|tabs?|patient|pageant|asian)\s+({words}|\d+)\b",
        re.IGNORECASE,
    )

    def _repl(m: re.Match[str]) -> str:
        raw_noun = m.group(1).lower()
        noun = "agent" if raw_noun in {"patient", "pageant", "asian"} else raw_noun.rstrip("s")
        raw_num = m.group(2).lower()
        num = SPOKEN_NUMS.get(raw_num, raw_num)
        return f"{noun} {num}"

    return pattern.sub(_repl, text)


def tail_pane(
    rdr_bin: str, session: str | None, pane_id: int, lines: int = 40
) -> tuple[str, dict[str, Any] | None]:
    out = run_rdr(rdr_bin, session, ["tail", str(pane_id), "-n", str(lines), "--json"])
    data = json.loads(out)
    return str(data.get("text") or ""), data.get("agent_reply")


def analyze_pane_reply(
    text: str, reply: dict[str, Any] | None, *, max_chars: int = 480
) -> dict[str, Any]:
    if isinstance(reply, dict):
        if reply.get("kind") == "reply" and isinstance(reply.get("text"), str):
            message = reply["text"]
            return {
                "kind": "finished", "spoken": _truncate_spoken(sanitize_for_speech(message), max_chars),
                "message": message, "question": "", "options": [],
            }
        if (
            reply.get("kind") == "decision"
            and isinstance(reply.get("question"), str)
            and isinstance(reply.get("options"), list)
            and all(isinstance(label, str) for label in reply["options"])
        ):
            question = reply["question"]
            options = [{"num": n, "label": label} for n, label in enumerate(reply["options"], 1)]
            parts = [question, *(f"Option {opt['num']}: {opt['label']}." for opt in options)]
            return {
                "kind": "action", "spoken": _truncate_spoken(sanitize_for_speech(" ".join(parts)), max_chars),
                "message": "\n".join(parts), "question": question, "options": options,
            }
    return analyze_for_tts(text, max_chars=max_chars)


def _norm_dir_name(name: str) -> str:
    return re.sub(r"[^a-z0-9]+", " ", name.lower()).strip()


def _search_roots(panes: list[dict[str, Any]] | None = None) -> list[Path]:
    roots: list[Path] = []
    for cand in [Path.home() / "git", Path.home()]:
        if cand.is_dir() and cand not in roots:
            roots.append(cand)
    for p in panes or []:
        cwd = p.get("cwd")
        if cwd:
            path = Path(cwd)
            if path.is_dir() and path not in roots:
                roots.append(path)
    return roots


def resolve_spoken_directory(query: str, panes: list[dict[str, Any]] | None = None) -> Path | None:
    """Resolve a spoken folder name or path against ~/git, ~, and open pane directories."""
    cleaned = query.strip().strip("\"'.,!?")
    if not cleaned:
        return None
    direct = Path(cleaned).expanduser()
    if direct.is_dir():
        return direct

    # Support "<sub_dir> in <parent_dir>"
    in_match = re.match(r"^(.+?)\s+in\s+(.+)$", cleaned, re.IGNORECASE)
    if in_match:
        parent = resolve_spoken_directory(in_match.group(2), panes)
        if parent:
            child = resolve_spoken_directory(in_match.group(1), [{"cwd": str(parent)}])
            if child:
                return child

    q_norm = _norm_dir_name(cleaned)
    if not q_norm:
        return None

    candidates: list[tuple[int, Path]] = []
    seen: set[Path] = set()
    for root in _search_roots(panes):
        for depth_path in [root, *(d for d in root.iterdir() if d.is_dir() and not d.name.startswith("."))]:
            if depth_path in seen:
                continue
            seen.add(depth_path)
            name_norm = _norm_dir_name(depth_path.name)
            if name_norm == q_norm:
                candidates.append((0, depth_path))
            elif name_norm.startswith(q_norm):
                candidates.append((1, depth_path))
            elif q_norm in name_norm:
                candidates.append((2, depth_path))
        # Also check 2nd-level directories under ~/git (e.g. ~/git/bci_projects/galaxy_watch_lsl)
        if root == Path.home() / "git":
            for sub in root.iterdir():
                if not sub.is_dir() or sub.name.startswith("."):
                    continue
                for leaf in sub.iterdir():
                    if not leaf.is_dir() or leaf.name.startswith(".") or leaf in seen:
                        continue
                    seen.add(leaf)
                    name_norm = _norm_dir_name(leaf.name)
                    if name_norm == q_norm:
                        candidates.append((3, leaf))
                    elif name_norm.startswith(q_norm):
                        candidates.append((4, leaf))
                    elif q_norm in name_norm:
                        candidates.append((5, leaf))

    if not candidates:
        return None
    candidates.sort(key=lambda item: (item[0], len(item[1].name)))
    return candidates[0][1]


def list_spoken_directories(parent_query: str | None = None, panes: list[dict[str, Any]] | None = None) -> list[str]:
    base = resolve_spoken_directory(parent_query, panes) if parent_query else (Path.home() / "git")
    if base is None or not base.is_dir():
        base = Path.home()
    return sorted(d.name for d in base.iterdir() if d.is_dir() and not d.name.startswith("."))


LAUNCH_AGENTS = {
    "shell": "Shell",
    "codex": "Codex",
    "claude": "Claude Code",
    "gemini": "Gemini",
    "opencode": "OpenCode",
    "pi": "Pi",
    "aider": "Aider",
}


def agent_executable(agent: str) -> str | None:
    local = Path.home() / ".local" / "bin" / agent
    return shutil.which(agent) or shutil.which(str(local))


def browse_directories(path: str | None) -> dict[str, Any]:
    home = Path.home()
    projects = home / "git"
    directory = Path(path).expanduser() if path else projects if projects.is_dir() else home
    if not directory.is_absolute():
        raise ValueError("Folder path must be absolute.")
    directory = directory.resolve(strict=True)
    children = sorted(
        ({"name": p.name, "path": str(p)} for p in directory.iterdir()
         if not p.name.startswith(".") and p.is_dir()),
        key=lambda p: p["name"].casefold(),
    )
    return {
        "ok": True, "path": str(directory),
        "parent": str(directory.parent) if directory != directory.parent else None,
        "directories": children,
        "agents": [
            {"id": agent, "label": label, "available": agent == "shell" or agent_executable(agent) is not None}
            for agent, label in LAUNCH_AGENTS.items()
        ],
    }


def spawn_project_pane(
    rdr_bin: str, session: str | None, directory: Path, agent: str, workspace: int | None
) -> dict[str, Any]:
    if agent not in LAUNCH_AGENTS:
        raise ValueError("Unknown agent.")
    if workspace is not None and (type(workspace) is not int or not 0 <= workspace <= 9):
        raise ValueError("Choose a workspace numbered 0 through 9.")
    directory = directory.resolve(strict=True)
    if not directory.is_dir():
        raise ValueError("Choose an existing folder.")
    args = ["spawn", str(directory)]
    if agent != "shell":
        executable = agent_executable(agent)
        if not executable:
            raise ValueError(f"{LAUNCH_AGENTS[agent]} was not found on the rdreh host.")
        # Keep the executable's basename for tools installed through symlinks.
        args.extend(["--executable", os.path.abspath(executable)])
    if workspace is not None:
        args.extend(["--workspace", str(workspace)])
    result = json.loads(run_rdr(rdr_bin, session, args))
    return {"ok": True, "action": "spawn", **result,
            "spoken": f"Opened {LAUNCH_AGENTS[agent]} in {directory.name or directory}."}


def summarize_git_changes(cwd: str) -> str:
    """Return a concise spoken summary of git working-tree changes in `cwd`."""
    if not cwd:
        return "No working directory for that pane."
    label = Path(cwd).name or cwd
    proc = subprocess.run(
        ["git", "-C", cwd, "status", "--short"],
        capture_output=True,
        text=True,
        timeout=5,
    )
    if proc.returncode != 0:
        return f"Not a git repository in {label}."
    lines = [ln for ln in proc.stdout.splitlines() if ln.strip()]
    if not lines:
        return f"Working tree is clean in {label}."
    modified = sum(1 for ln in lines if not ln.startswith("??"))
    untracked = sum(1 for ln in lines if ln.startswith("??"))
    names = [Path(ln[3:].split(" -> ")[-1].strip()).name for ln in lines[:4]]
    parts = []
    if modified:
        parts.append(f"{modified} modified")
    if untracked:
        parts.append(f"{untracked} untracked")
    file_list = ", ".join(names)
    more = f", and {len(lines) - 4} more" if len(lines) > 4 else ""
    return f"{', '.join(parts)} in {label}: {file_list}{more}."


def summarize_tokens(rdr_bin: str) -> str:
    """Return a concise spoken summary from `rdr tokens --json`."""
    try:
        raw = run_rdr(rdr_bin, None, ["tokens", "--json"])
        data = json.loads(raw)
    except Exception as exc:
        return f"Could not read token usage: {exc}"
    if isinstance(data, dict):
        today = data.get("today") or data.get("Today") or {}
        if isinstance(today, dict) and today:
            total = today.get("total") or today.get("tokens") or sum(
                v for v in today.values() if isinstance(v, (int, float))
            )
            return f"Today's token usage is {int(total):,} tokens."
        if "total" in data and isinstance(data["total"], (int, float)):
            return f"Total token usage is {int(data['total']):,} tokens."
    return "Token telemetry is available, but no summary count was found."


MIN_SPEECH_CONFIDENCE = 0.65


def _select_best_transcript(transcript: str, alternatives: list[str] | None) -> str:
    """Prefer an N-best alternative that explicitly names an agent/pane when the top result does not."""
    if not alternatives:
        return transcript
    explicit_re = re.compile(r"\b(?:agent|pane)\s+\d+\b", re.IGNORECASE)
    if explicit_re.search(normalize_spoken_targets(transcript)):
        return transcript
    for alt in alternatives:
        cand = alt.strip()
        if cand and explicit_re.search(normalize_spoken_targets(cand)):
            return cand
    return transcript


def parse_and_execute_command(
    rdr_bin: str,
    session: str | None,
    transcript: str,
    default_pane: int | None,
    *,
    active_workspace: int | None = None,
    view_mode: str = "agents",
    confidence: float | None = None,
    alternatives: list[str] | None = None,
    confirmed: bool = False,
    safety_mode: bool = False,
) -> dict[str, Any]:
    chosen = _select_best_transcript(transcript, alternatives)
    raw = normalize_spoken_targets(chosen.strip())
    # Strip optional leading wake keyword ("ok rdr", "hey rdr", "rdr", "r d r", "rdreh", "radar")
    raw = re.sub(
        r"^(?:(?:ok|okay|hey)\s+)?(?:r\s*\.?\s*d\s*\.?\s*r\s*\.?|rdreh|radar)\s*[:,]?\s+",
        "",
        raw,
        flags=re.IGNORECASE,
    ).strip()
    if not raw:
        return {"ok": False, "error": "Empty command", "spoken": "Nothing heard."}

    if not confirmed and confidence is not None and 0.0 <= confidence < MIN_SPEECH_CONFIDENCE:
        cleaned = chosen.strip()
        return {
            "ok": False,
            "action": "confirm",
            "confidence": confidence,
            "transcript": cleaned,
            "pending_transcript": cleaned,
            "spoken": f"Did you say: {cleaned}? Say yes to send, or no to cancel.",
        }

    if raw.lower().rstrip(".?!") in {"compact all", "compact all agents", "compact all panes"}:
        if safety_mode and not confirmed:
            return {
                "ok": False, "action": "confirm", "pending_transcript": chosen.strip(),
                "spoken": "Compact all ready Codex panes? Say yes to send, or no to cancel.",
            }
        result = json.loads(run_rdr(rdr_bin, session, ["compact-all"]))
        sent, skipped = len(result["sent"]), len(result["skipped"])
        spoken = f"Compaction requested in {sent} panes." if sent else "No Codex panes were ready to compact."
        if skipped:
            spoken += f" Skipped {skipped} agent panes."
        return {"ok": True, "action": "compact_all", "spoken": spoken, **result}

    state = fetch_panes(rdr_bin, session)
    panes = state["panes"]
    workspaces = state["workspaces"]

    # Optional leading "window N" / "workspace N" scope for cross-window commands
    ws_ref: int | None = None
    scoped_raw = raw
    ws_prefix = re.match(r"^(?:window|workspace|tab)\s+(\d+)\s*[:,]?\s+(.+)$", raw, re.IGNORECASE | re.DOTALL)
    if ws_prefix:
        ws_ref = int(ws_prefix.group(1))
        default_pane = None
        scoped_raw = ws_prefix.group(2).strip()

    def _resolve(num: int | None) -> dict[str, Any] | None:
        return resolve_target_pane(
            panes,
            num,
            view_mode=view_mode,
            active_workspace=active_workspace,
            ws_ref=ws_ref,
        )

    def _resolve_or_default(num: int | None) -> dict[str, Any] | None:
        if num is not None:
            return _resolve(num)
        scope = ws_ref if ws_ref is not None else active_workspace if view_mode == "workspace" else None
        selected = next((p for p in panes if p["id"] == default_pane), None)
        if selected is not None and (scope is None or selected["workspace_index"] == scope):
            return selected
        return _resolve(None)

    def _label(target: dict[str, Any]) -> tuple[int, str]:
        num = pane_label_num(target, "workspace" if ws_ref is not None else view_mode)
        noun = "agent" if (ws_ref is None and view_mode == "agents" and target.get("agent_num") is not None) else "pane"
        return num, noun

    def _send_or_confirm(
        target: dict[str, Any],
        text: str,
        enter: bool,
        *,
        spoken_ok: str,
        confirm_prompt: str,
    ) -> dict[str, Any]:
        if safety_mode and not confirmed:
            cleaned = chosen.strip()
            return {
                "ok": False,
                "action": "confirm",
                "pane": target["id"],
                "transcript": cleaned,
                "pending_transcript": cleaned,
                "spoken": f"{confirm_prompt} Say yes to send, or no to cancel.",
            }
        send_to_pane(rdr_bin, session, target["id"], text, enter)
        return {
            "ok": True,
            "action": "send",
            "pane": target["id"],
            "spoken": spoken_ok,
        }

    # Optional leading target prefix: "agent 3 <cmd/msg>", "tell agent 1 to <msg>", "3 <cmd/msg>", "one clear"
    lead_explicit = re.match(
        r"^(?:(?:send(?:\s+(?:this(?:\s+message)?|a\s+message))?\s+to|tell|ask|on|for|in)\s+)?(?:agent|pane)\s+(\d+)\s*(?:[:,]|\s+(?:tell\s+it\s+to|to)(?=\s))?\s+(.+)$",
        scoped_raw,
        re.IGNORECASE | re.DOTALL,
    )
    if lead_explicit:
        lead_num = int(lead_explicit.group(1))
        lead_target = _resolve(lead_num)
        if not lead_target:
            return {"ok": False, "error": f"Unknown target {lead_num}", "spoken": f"Target {lead_num} not found."}
        default_pane = lead_target["id"]
        scoped_raw = lead_explicit.group(2).strip()
    else:
        num_words = "|".join(SPOKEN_NUMS.keys())
        lead_num_m = re.match(
            rf"^(\d+|{num_words})\s*[:,]?\s+(.+)$",
            scoped_raw,
            re.IGNORECASE | re.DOTALL,
        )
        if lead_num_m:
            raw_lead = lead_num_m.group(1).lower()
            lead_num = int(SPOKEN_NUMS.get(raw_lead, raw_lead))
            lead_target = _resolve(lead_num)
            if lead_target:
                default_pane = lead_target["id"]
                scoped_raw = lead_num_m.group(2).strip()

    lower = scoped_raw.lower().strip(" .!?")

    # View / window switching
    if lower in {"agent center", "show agent center", "open agent center",
                 "agents", "agents tab", "agent tab", "show agents", "all agents"}:
        agent_count = sum(1 for p in panes if p["agent"])
        return {
            "ok": True,
            "action": "switch_view",
            "view_mode": "agents",
            "spoken": f"Agent Center, {agent_count} agents.",
        }

    m = re.match(r"^(?:switch\s+to\s+|show\s+|open\s+)?(?:window|workspace|tab)\s+(\d+)$", lower)
    if m:
        idx = int(m.group(1))
        ws = next((w for w in workspaces if w["index"] == idx), None)
        if not ws:
            return {"ok": False, "error": f"Unknown window {idx}", "spoken": f"Window {idx} not found."}
        return {
            "ok": True,
            "action": "switch_view",
            "view_mode": "workspace",
            "workspace_index": idx,
            "spoken": f"Window {idx}, {ws['name']}, {len(ws['panes'])} panes.",
        }

    # Status / counts
    if lower in {"status", "counts", "report", "summary"}:
        c = state["counts"]
        spoken = f"{c['total']} agents total: {c['busy']} working, {c['finished']} finished."
        return {"ok": True, "action": "status", "spoken": spoken, "counts": c}

    # Repeat last spoken announcement
    if lower in {"repeat", "say again", "what did you say", "pardon"}:
        return {"ok": True, "action": "repeat", "spoken": ""}

    # Token usage summary
    if lower in {"tokens", "token usage", "usage", "spend", "how many tokens"}:
        return {"ok": True, "action": "tokens", "spoken": summarize_tokens(rdr_bin)}

    # List directories ("list projects", "list directories in bci projects")
    m = re.match(
        r"^(?:ls|(?:list|show|what)\s+(?:projects|directories|folders|repos))(?:\s+(?:in\s+)?(.+))?$",
        lower,
    )
    if m:
        parent_q = m.group(1)
        if lower == "ls":
            target = _resolve(None) if ws_ref is not None else _resolve_or_default(None)
            parent_q = target.get("cwd") if target else None
        if parent_q:
            directory = resolve_spoken_directory(parent_q, panes)
            if directory is None:
                return {"ok": False, "error": "Folder not found", "spoken": f"Could not find folder {parent_q}."}
            parent_q = str(directory)
        dirs = list_spoken_directories(parent_q, panes)
        if not dirs:
            return {"ok": True, "action": "list_dirs", "spoken": "No folders found."}
        preview = ", ".join(dirs[:8])
        more = f", and {len(dirs) - 8} more" if len(dirs) > 8 else ""
        return {"ok": True, "action": "list_dirs", "dirs": dirs, "spoken": f"Folders: {preview}{more}."}

    # Start one agent or shell in a fresh workspace or an explicitly scoped window.
    m = re.fullmatch(
        r"(?:start|spawn|launch)\s+(claude(?: code)?|codex|gemini|open\s*code|pi|aider|shell)\s+in\s+(.+)",
        scoped_raw.strip(" .!?"), re.IGNORECASE,
    )
    if m:
        name = m.group(1).lower()
        agent = "claude" if name.startswith("claude") else "".join(name.split())
        directory = resolve_spoken_directory(m.group(2), panes)
        if directory is None:
            return {"ok": False, "error": "Folder not found", "spoken": f"Could not find folder {m.group(2)}."}
        if safety_mode and not confirmed:
            cleaned = chosen.strip()
            return {"ok": False, "action": "confirm", "pending_transcript": cleaned, "transcript": cleaned,
                    "spoken": f"Start {LAUNCH_AGENTS[agent]} in {directory.name}? Say yes to start, or no to cancel."}
        try:
            return spawn_project_pane(rdr_bin, session, directory, agent, ws_ref)
        except (OSError, ValueError, RuntimeError) as exc:
            return {"ok": False, "error": str(exc), "spoken": str(exc)}

    # Open directory as a new workspace ("open project rdreh", "open directory dotfiles", "open rdreh quad")
    m = re.match(
        r"^(?:open|add)\s+(?:(?:project|directory|folder|workspace)\s+)?(.+?)(?:\s+(?:with\s+|in\s+)?(single|dual|tri|quad|rows)\s*(?:layout)?)?$",
        scoped_raw.strip(" .!?"),
        re.IGNORECASE,
    )
    if m and not re.match(r"^(?:window|workspace|tab)\s+\d+$", lower):
        dir_query = m.group(1).strip()
        layout = m.group(2).lower() if m.group(2) else None
        resolved = resolve_spoken_directory(dir_query, panes)
        if not resolved:
            return {
                "ok": False,
                "error": f"Directory not found: {dir_query}",
                "spoken": f"Could not find folder {dir_query}.",
            }
        if not layout:
            directory = resolved.resolve()
            matches = [
                p for p in panes
                if p.get("cwd") and Path(p["cwd"]).resolve() == directory
                and (ws_ref is None or p["workspace_index"] == ws_ref)
            ]
            if matches:
                pane = next((p for p in matches if p["id"] == default_pane), None)
                pane = pane or next((p for p in matches if p["focused"]), matches[0])
                return {
                    "ok": True, "action": "switch_view", "view_mode": "workspace",
                    "workspace_index": pane["workspace_index"], "pane": pane["id"],
                    "spoken": f"Opened {resolved.name} in window {pane['workspace_index']}.",
                }
        args = ["add", str(resolved)]
        if layout:
            args.append(layout)
        run_rdr(rdr_bin, session, args)
        return {
            "ok": True,
            "action": "open_dir",
            "path": str(resolved),
            "spoken": f"Opened {resolved.name}.",
        }

    # Change directory in a shell pane ("cd rdreh", "go to dotfiles in pane 1")
    m = re.match(
        r"^(?:cd|go\s+to|switch\s+directory\s+to)\s+(.+?)(?:\s+(?:in|on)\s+(?:agent\s+|pane\s+)?(\d+))?$",
        scoped_raw.strip(" .!?"),
        re.IGNORECASE,
    )
    if m:
        dir_query = m.group(1).strip()
        num = int(m.group(2)) if m.group(2) else None
        resolved = resolve_spoken_directory(dir_query, panes)
        if not resolved:
            return {
                "ok": False,
                "error": f"Directory not found: {dir_query}",
                "spoken": f"Could not find folder {dir_query}.",
            }
        target = _resolve(num) if num is not None else (
            _resolve(None) if ws_ref is not None else _resolve_or_default(None)
        )
        if not target:
            return {"ok": False, "error": "No target pane available", "spoken": "No pane found."}
        if target.get("agent"):
            spoken = "That pane is running an agent. Start a new pane in the folder to use it there."
            return {"ok": False, "error": spoken, "spoken": spoken}
        lnum, noun = _label(target)
        result = _send_or_confirm(
            target, f"cd -- {shlex.quote(str(resolved.resolve()))}", True,
            spoken_ok=f"Changed {noun} {lnum} to {resolved.name}.",
            confirm_prompt=f"Change {noun} {lnum} to {resolved.name}?",
        )
        if not result["ok"]:
            return result
        return {
            **result,
            "action": "cd",
            "path": str(resolved),
        }

    # Git diff / working tree summary ("what changed", "what changed in agent 1")
    m = re.match(
        r"^(?:what changed|changes|git status)(?:\s+(?:in|for|on)\s+(?:agent\s+|pane\s+)?(\d+))?$",
        lower,
    )
    if m:
        num = int(m.group(1)) if m.group(1) else None
        target = _resolve_or_default(num)
        if not target:
            return {"ok": False, "error": "No target pane available", "spoken": "No pane found."}
        return {
            "ok": True,
            "action": "git_status",
            "pane": target["id"],
            "spoken": summarize_git_changes(target.get("cwd", "")),
        }

    # Focus / select pane ("focus agent 1", "select pane 2", or bare "agent 3")
    m = re.match(r"^(?:(?:focus|select|switch\s+to)\s+)?(?:agent|pane)\s+(\d+)$", lower)
    if m:
        num = int(m.group(1))
        target = resolve_target_pane(
            panes, num, view_mode=view_mode, active_workspace=active_workspace, ws_ref=ws_ref
        )
        if not target:
            return {"ok": False, "error": f"Unknown target {num}", "spoken": f"Target {num} not found."}
        lnum = pane_label_num(target, "workspace" if ws_ref is not None else view_mode)
        noun = "agent" if (ws_ref is None and view_mode == "agents" and target.get("agent_num") is not None) else "pane"
        return {
            "ok": True,
            "action": "focus",
            "pane": target["id"],
            "spoken": f"Focused {noun} {lnum}.",
        }

    # Read all finished / active agents
    if lower in {"read all", "read finished", "read agents"}:
        scope = ws_ref if ws_ref is not None else active_workspace if view_mode == "workspace" else None
        targets = [p for p in panes if p["workspace_index"] == scope] if scope is not None else (
            [p for p in panes if p["agent"]] or panes
        )
        snippets = []
        for p in targets[:4]:
            num, label = _label(p)
            prefix = label.capitalize()
            text, reply = tail_pane(rdr_bin, session, p["id"], 30)
            analysis = analyze_pane_reply(text, reply, max_chars=220)
            snippets.append(
                format_pane_announcement(f"{prefix} {num}", p["state"], analysis, job_label=p.get("job_label", ""))
            )
        return {"ok": True, "action": "read_all", "spoken": " ".join(snippets) if snippets else "No panes."}

    # "compact", "compact agent 1", "clear", "clear agent 1", "new chat"
    m = re.match(
        r"^(compact|clear|reset|new\s+chat)(?:\s+(?:for\s+|on\s+)?(?:agent\s+|pane\s+)?(\d+))?$",
        lower,
    )
    if m:
        verb = m.group(1)
        slash_cmd = "/compact" if verb == "compact" else "/clear"
        num = int(m.group(2)) if m.group(2) else None
        target = _resolve_or_default(num)
        if not target:
            return {"ok": False, "error": "No target pane available", "spoken": "No pane found."}
        lnum, noun = _label(target)
        past = "Compacted" if slash_cmd == "/compact" else "Cleared"
        verb_word = "Compact" if slash_cmd == "/compact" else "Clear"
        return _send_or_confirm(
            target,
            slash_cmd,
            True,
            spoken_ok=f"{past} {noun} {lnum}.",
            confirm_prompt=f"{verb_word} {noun} {lnum}?",
        )

    # "yes", "yes to agent 1", "approve agent 2", "yes 1"
    m = re.match(r"^(yes|yep|yeah|approve|confirm|ok)(?:\s+(?:to\s+)?(?:agent\s+|pane\s+)?(\d+))?$", lower)
    if m:
        num = int(m.group(2)) if m.group(2) else None
        target = _resolve_or_default(num)
        if not target:
            err = f"Unknown target {num}" if num is not None else "No target pane available"
            spoken = f"Target {num} not found." if num is not None else "No pane found."
            return {"ok": False, "error": err, "spoken": spoken}
        lnum, noun = _label(target)
        return _send_or_confirm(
            target,
            "y",
            True,
            spoken_ok=f"Sent yes to {noun} {lnum}.",
            confirm_prompt=f"Send yes to {noun} {lnum}?",
        )

    # "no", "no to agent 1", "reject agent 2", "no 2"
    m = re.match(r"^(no|nope|reject|deny)(?:\s+(?:to\s+)?(?:agent\s+|pane\s+)?(\d+))?$", lower)
    if m:
        num = int(m.group(2)) if m.group(2) else None
        target = _resolve_or_default(num)
        if not target:
            err = f"Unknown target {num}" if num is not None else "No target pane available"
            spoken = f"Target {num} not found." if num is not None else "No pane found."
            return {"ok": False, "error": err, "spoken": spoken}
        lnum, noun = _label(target)
        return _send_or_confirm(
            target,
            "n",
            True,
            spoken_ok=f"Sent no to {noun} {lnum}.",
            confirm_prompt=f"Send no to {noun} {lnum}?",
        )

    # "cancel", "cancel agent 1", "stop agent 1"
    m = re.match(r"^(cancel|stop|abort|interrupt)(?:\s+(?:agent\s+|pane\s+)?(\d+))?$", lower)
    if m:
        num = int(m.group(2)) if m.group(2) else None
        target = _resolve_or_default(num)
        if not target:
            err = f"Unknown target {num}" if num is not None else "No target pane available"
            spoken = f"Target {num} not found." if num is not None else "No pane found."
            return {"ok": False, "error": err, "spoken": spoken}
        lnum, noun = _label(target)
        return _send_or_confirm(
            target,
            "\x03",
            False,
            spoken_ok=f"Cancelled {noun} {lnum}.",
            confirm_prompt=f"Cancel {noun} {lnum}?",
        )

    # "enter", "enter to agent 1", "continue agent 1"
    m = re.match(r"^(enter|continue|submit)(?:\s+(?:to\s+)?(?:agent\s+|pane\s+)?(\d+))?$", lower)
    if m:
        num = int(m.group(2)) if m.group(2) else None
        target = _resolve_or_default(num)
        if not target:
            err = f"Unknown target {num}" if num is not None else "No target pane available"
            spoken = f"Target {num} not found." if num is not None else "No pane found."
            return {"ok": False, "error": err, "spoken": spoken}
        lnum, noun = _label(target)
        return _send_or_confirm(
            target,
            "",
            True,
            spoken_ok=f"Pressed enter on {noun} {lnum}.",
            confirm_prompt=f"Press enter on {noun} {lnum}?",
        )

    if lower in {"which agents need me", "which agents need input", "who needs me", "list decisions"}:
        pending = []
        unavailable = []
        for pane in panes:
            if not pane["agent"] or (ws_ref is not None and pane["workspace_index"] != ws_ref):
                continue
            label = f"Agent {pane['agent_num']}"
            try:
                text, reply = tail_pane(rdr_bin, session, pane["id"], 40)
            except (OSError, ValueError, RuntimeError, subprocess.TimeoutExpired):
                unavailable.append(label)
                continue
            analysis = analyze_pane_reply(text, reply, max_chars=180)
            status = pane.get("center_status")
            detected = analysis["kind"] in {"action", "question"} and (
                status == "ready" or (status != "inactive" and analysis.get("numbered_menu"))
                or (status is None and pane["state"] != "working")
            )
            if status == "needs_input" or detected:
                detail = analysis["spoken"] if analysis["kind"] in {"action", "question"} else "Waiting for input."
                pending.append(f"{label}, window {pane['workspace_index']}. {detail}")
        spoken = " ".join(pending) or ("No decisions found." if unavailable else "No agents need input.")
        if unavailable:
            spoken += f" Could not check {', '.join(unavailable)}."
        return {"ok": True, "action": "list_decisions", "spoken": spoken}

    # Read the current decision on its own, or give the usual pane announcement.
    decision = re.fullmatch(
        r"(?:read (?:the )?(?:decision|question|options)|what needs (?:my )?(?:input|approval))"
        r"(?:\s+(?:in\s+|on\s+|for\s+|from\s+)?(?:agent\s+|pane\s+)?(\d+))?",
        lower,
    )
    m = decision or re.match(
        r"^(?:(?:read|check)(?:\s+(?:it|this|that))?|(?:read|check|what did)\s+(?:agent\s+|pane\s+)?(\d+)(?:\s+say)?|what did it say)$",
        lower,
    )
    if m:
        num = int(m.group(1)) if m.group(1) else None
        target = _resolve_or_default(num)
        if not target:
            err = f"Unknown target {num}" if num is not None else "No target pane available"
            spoken = f"Target {num} not found." if num is not None else "No pane found."
            return {"ok": False, "error": err, "spoken": spoken}
        text, reply = tail_pane(rdr_bin, session, target["id"], 40)
        lnum, noun = _label(target)
        analysis = analyze_pane_reply(text, reply)
        if decision:
            spoken = (
                analysis["spoken"] if analysis["kind"] != "finished"
                else f"No decision pending for {noun} {lnum}."
            )
        else:
            spoken = format_pane_announcement(
                f"{noun.capitalize()} {lnum}",
                target["state"],
                analysis,
                job_label=target.get("job_label", ""),
            )
        return {
            "ok": True,
            "action": "read",
            "pane": target["id"],
            "text": text,
            "kind": analysis["kind"],
            "spoken": spoken,
        }

    # "send to agent 1: <msg>", "tell agent 1 <msg>", "on agent 3 tell it to <msg>", "agent 1: <msg>"
    m = re.match(
        r"^(?:.*?\b(?:send(?:\s+(?:this(?:\s+message)?|a\s+message))?\s+to|tell|ask|on|for|in)\s+)?(?:agent|pane)\s+(\d+)\s*(?:[:,]|\s+(?:tell\s+it\s+to|to)(?=\s))?\s+(.+)$",
        scoped_raw,
        re.IGNORECASE | re.DOTALL,
    )
    if not m:
        # Trailing target: "<msg> agent 3" or "<msg> to agent 3"
        m_tail = re.match(
            r"^(.+?)\s+(?:(?:send\s+)?to\s+|on\s+)?(?:agent|pane)\s+(\d+)$",
            scoped_raw,
            re.IGNORECASE | re.DOTALL,
        )
        if m_tail:
            num = int(m_tail.group(2))
            msg = m_tail.group(1).strip(" ,:")
            target = _resolve(num)
            if not target:
                return {"ok": False, "error": f"Unknown target {num}", "spoken": f"Target {num} not found."}
            lnum, noun = _label(target)
            return _send_or_confirm(
                target,
                msg,
                True,
                spoken_ok=f"Sent to {noun} {lnum}.",
                confirm_prompt=f"{noun.capitalize()} {lnum}: {msg}?",
            )
    if m:
        num = int(m.group(1))
        msg = m.group(2).strip()
        target = _resolve(num)
        if not target:
            return {"ok": False, "error": f"Unknown target {num}", "spoken": f"Target {num} not found."}
        lnum, noun = _label(target)
        return _send_or_confirm(
            target,
            msg,
            True,
            spoken_ok=f"Sent to {noun} {lnum}.",
            confirm_prompt=f"{noun.capitalize()} {lnum}: {msg}?",
        )

    # A selected pane or window provides a destination for an unaddressed follow-up.
    has_window = ws_ref is not None or (view_mode == "workspace" and active_workspace is not None)
    if default_pane is None and not has_window:
        return {
            "ok": False,
            "action": "need_target",
            "transcript": scoped_raw,
            "spoken": "Say which agent first, like agent 1 or agent 2.",
        }
    target = _resolve_or_default(None) if has_window else next((p for p in panes if p["id"] == default_pane), None)
    if not target:
        return {"ok": False, "error": "No target pane available", "spoken": "No pane found."}
    lnum, noun = _label(target)
    return _send_or_confirm(
        target,
        scoped_raw,
        True,
        spoken_ok=f"Sent to {noun} {lnum}.",
        confirm_prompt=f"{noun.capitalize()} {lnum}: {scoped_raw}?",
    )


def make_handler(rdr_bin: str, session: str | None, token: str | None) -> type[BaseHTTPRequestHandler]:
    class Handler(BaseHTTPRequestHandler):
        def log_message(self, fmt: str, *args: Any) -> None:
            pass

        def _authorized(self, query: dict[str, list[str]]) -> bool:
            if not token:
                return True
            auth = self.headers.get("Authorization", "")
            if auth == f"Bearer {token}":
                return True
            return query.get("token", [None])[0] == token

        def _send_json(self, code: int, payload: dict[str, Any]) -> None:
            body = json.dumps(payload).encode("utf-8")
            self.send_response(code)
            self.send_header("Content-Type", "application/json; charset=utf-8")
            self.send_header("Content-Length", str(len(body)))
            self.send_header("Cache-Control", "no-store")
            self.end_headers()
            self.wfile.write(body)

        def _send_file(self, path: Path, content_type: str) -> None:
            if not path.exists():
                self.send_error(HTTPStatus.NOT_FOUND)
                return
            data = path.read_bytes()
            self.send_response(HTTPStatus.OK)
            self.send_header("Content-Type", content_type)
            self.send_header("Content-Length", str(len(data)))
            self.send_header("Cache-Control", "no-store")
            self.end_headers()
            self.wfile.write(data)

        def _read_json_body(self) -> dict[str, Any]:
            length = int(self.headers.get("Content-Length", "0"))
            raw = self.rfile.read(length) if length > 0 else b"{}"
            return json.loads(raw.decode("utf-8"))

        def do_GET(self) -> None:
            parsed = urlparse(self.path)
            query = parse_qs(parsed.query)

            if parsed.path == "/":
                self._send_file(STATIC_DIR / "index.html", "text/html; charset=utf-8")
                return
            if parsed.path == "/manifest.webmanifest":
                self._send_file(STATIC_DIR / "manifest.webmanifest", "application/manifest+json")
                return
            if parsed.path == "/sw.js":
                self._send_file(STATIC_DIR / "sw.js", "application/javascript; charset=utf-8")
                return

            if not self._authorized(query):
                self._send_json(HTTPStatus.UNAUTHORIZED, {"ok": False, "error": "unauthorized"})
                return

            try:
                if parsed.path == "/api/panes":
                    self._send_json(HTTPStatus.OK, fetch_panes(rdr_bin, session))
                elif parsed.path == "/api/directories":
                    self._send_json(HTTPStatus.OK, browse_directories(query.get("path", [None])[0]))
                elif parsed.path == "/api/events":
                    self.send_response(HTTPStatus.OK)
                    self.send_header("Content-Type", "text/event-stream")
                    self.send_header("Cache-Control", "no-cache")
                    self.send_header("Connection", "keep-alive")
                    self.end_headers()
                    last_payload: str | None = None
                    ticks = 0
                    try:
                        while True:
                            try:
                                payload = json.dumps(fetch_panes(rdr_bin, session))
                                if payload != last_payload:
                                    self.wfile.write(f"event: panes\ndata: {payload}\n\n".encode("utf-8"))
                                    self.wfile.flush()
                                    last_payload = payload
                                    ticks = 0
                                elif ticks >= 15:
                                    self.wfile.write(b": ping\n\n")
                                    self.wfile.flush()
                                    ticks = 0
                            except Exception as exc:
                                err_payload = json.dumps({"ok": False, "error": str(exc)})
                                if err_payload != last_payload:
                                    self.wfile.write(f"event: panes\ndata: {err_payload}\n\n".encode("utf-8"))
                                    self.wfile.flush()
                                    last_payload = err_payload
                            time.sleep(1.0)
                            ticks += 1
                    except (BrokenPipeError, ConnectionResetError, OSError):
                        return
                elif parsed.path == "/api/tail":
                    pane_id = int(query["pane"][0])
                    lines = int(query.get("lines", ["40"])[0])
                    if query.get("history") == ["1"]:
                        try:
                            data = json.loads(run_rdr(rdr_bin, session, ["tail", str(pane_id), "--history", "--json"]))
                            if data.get("history") is True:
                                self._send_json(HTTPStatus.OK, {"ok": True, "history": True, "text": data["text"]})
                                return
                        except RuntimeError as exc:
                            if "unexpected argument '--history'" not in str(exc):
                                raise
                    text, reply = tail_pane(rdr_bin, session, pane_id, lines)
                    analysis = analyze_pane_reply(text, reply)
                    self._send_json(
                        HTTPStatus.OK,
                        {
                            "ok": True,
                            "pane": pane_id,
                            "text": text,
                            "kind": analysis["kind"],
                            "spoken": analysis["spoken"],
                            "message": analysis.get("message", ""),
                            "question": analysis.get("question", ""),
                            "options": analysis.get("options", []),
                            "numbered_menu": analysis.get("numbered_menu", False),
                        },
                    )
                elif parsed.path == "/api/tails":
                    raw_ids = query.get("panes", [""])[0]
                    pane_ids = [int(x) for x in raw_ids.split(",") if x.strip().isdigit()]
                    lines = int(query.get("lines", ["24"])[0])
                    tails: dict[str, dict[str, Any]] = {}
                    for pid in pane_ids[:16]:
                        try:
                            text, reply = tail_pane(rdr_bin, session, pid, lines)
                            analysis = analyze_pane_reply(text, reply)
                            tails[str(pid)] = {
                                "text": text,
                                "kind": analysis["kind"],
                                "spoken": analysis["spoken"],
                                "message": analysis.get("message", ""),
                                "question": analysis.get("question", ""),
                                "options": analysis.get("options", []),
                                "numbered_menu": analysis.get("numbered_menu", False),
                            }
                        except Exception as exc:
                            tails[str(pid)] = {
                                "text": f"[error: {exc}]",
                                "kind": "finished",
                                "spoken": "",
                                "question": "",
                                "options": [],
                            }
                    self._send_json(HTTPStatus.OK, {"ok": True, "tails": tails})
                elif parsed.path == "/api/app/version":
                    self._send_json(HTTPStatus.OK, _apk_metadata())
                elif parsed.path == "/api/app/apk":
                    if not APK_PATH.is_file():
                        self._send_json(HTTPStatus.NOT_FOUND, {"ok": False, "error": "APK not built"})
                        return
                    data = APK_PATH.read_bytes()
                    self.send_response(HTTPStatus.OK)
                    self.send_header("Content-Type", "application/vnd.android.package-archive")
                    self.send_header("Content-Disposition", 'attachment; filename="rdreh-voice.apk"')
                    self.send_header("Content-Length", str(len(data)))
                    self.send_header("Cache-Control", "no-store")
                    self.end_headers()
                    self.wfile.write(data)
                else:
                    self._send_json(HTTPStatus.NOT_FOUND, {"ok": False, "error": "not found"})
            except Exception as exc:
                self._send_json(HTTPStatus.BAD_GATEWAY, {"ok": False, "error": str(exc)})

        def do_POST(self) -> None:
            parsed = urlparse(self.path)
            query = parse_qs(parsed.query)
            if not self._authorized(query):
                self._send_json(HTTPStatus.UNAUTHORIZED, {"ok": False, "error": "unauthorized"})
                return

            try:
                body = self._read_json_body()
                if parsed.path == "/api/send":
                    pane_id = int(body["pane"])
                    text = str(body.get("text", ""))
                    enter = bool(body.get("enter", True))
                    send_to_pane(rdr_bin, session, pane_id, text, enter)
                    print(f"[send] pane={pane_id} enter={enter} len={len(text)}", flush=True)
                    self._send_json(HTTPStatus.OK, {"ok": True, "pane": pane_id})
                elif parsed.path == "/api/spawn":
                    workspace = body.get("workspace")
                    result = spawn_project_pane(
                        rdr_bin, session, Path(body["path"]), body["agent"], workspace,
                    )
                    self._send_json(HTTPStatus.OK, result)
                elif parsed.path == "/api/command":
                    transcript = str(body.get("transcript", ""))
                    default_pane = body.get("default_pane")
                    default_num = int(default_pane) if default_pane is not None else None
                    active_ws = body.get("active_workspace")
                    active_ws_idx = int(active_ws) if active_ws is not None else None
                    view_mode = str(body.get("view_mode") or "agents")
                    raw_conf = body.get("confidence")
                    conf = float(raw_conf) if isinstance(raw_conf, (int, float)) else None
                    raw_alts = body.get("alternatives")
                    alts = [str(a) for a in raw_alts] if isinstance(raw_alts, list) else None
                    confirmed = bool(body.get("confirmed", False))
                    safety_mode = bool(body.get("safety_mode", False))
                    res = parse_and_execute_command(
                        rdr_bin,
                        session,
                        transcript,
                        default_num,
                        active_workspace=active_ws_idx,
                        view_mode=view_mode,
                        confidence=conf,
                        alternatives=alts,
                        confirmed=confirmed,
                        safety_mode=safety_mode,
                    )
                    conf_str = f"{conf:.2f}" if conf is not None else "n/a"
                    print(
                        f"[cmd] ok={res.get('ok')} action={res.get('action')} pane={res.get('pane')} conf={conf_str} text={transcript!r}",
                        flush=True,
                    )
                    self._send_json(HTTPStatus.OK if res.get("ok") else HTTPStatus.BAD_REQUEST, res)
                else:
                    self._send_json(HTTPStatus.NOT_FOUND, {"ok": False, "error": "not found"})
            except Exception as exc:
                self._send_json(HTTPStatus.BAD_GATEWAY, {"ok": False, "error": str(exc)})

    return Handler


def main() -> None:
    parser = argparse.ArgumentParser(description="rdreh voice companion server")
    parser.add_argument("--host", default=os.environ.get("RDR_VOICE_HOST", "127.0.0.1"), help="Bind host (default: 127.0.0.1)")
    parser.add_argument("--port", type=int, default=int(os.environ.get("RDR_VOICE_PORT", "8765")), help="Bind port (default: 8765)")
    parser.add_argument("--session", default=os.environ.get("RDR_SESSION"), help="rdreh session name")
    parser.add_argument("--tls-cert", default=os.environ.get("RDR_VOICE_TLS_CERT"), help="Path to TLS certificate PEM")
    parser.add_argument("--tls-key", default=os.environ.get("RDR_VOICE_TLS_KEY"), help="Path to TLS private key PEM")
    args = parser.parse_args()

    rdr_bin = resolve_rdr_bin()
    token = os.environ.get("RDR_VOICE_TOKEN") or None
    server = ThreadingHTTPServer((args.host, args.port), make_handler(rdr_bin, args.session, token))
    scheme = "http"
    if args.tls_cert and args.tls_key:
        ctx = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
        ctx.load_cert_chain(certfile=args.tls_cert, keyfile=args.tls_key)
        server.socket = ctx.wrap_socket(server.socket, server_side=True)
        scheme = "https"
    print(f"rdreh-voice listening on {scheme}://{args.host}:{args.port} (using {rdr_bin})")
    try:
        server.serve_forever()
    except KeyboardInterrupt:
        pass


if __name__ == "__main__":
    main()
