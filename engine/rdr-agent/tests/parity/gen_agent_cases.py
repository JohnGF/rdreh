#!/usr/bin/env python3
"""Regenerate `agent_cases.json` from the Python oracle.

    uv run --no-project python crates/laya-agent/tests/parity/gen_agent_cases.py

Reads the reference modules straight off disk (`LAYA_PY_REF`, default
`python/laya` in this repo, else `~/.local/share/laya/laya`) so importing the
package `__init__` — which pulls the torch stack — never runs.
"""
from __future__ import annotations

import importlib
import json
import os
import sys
import types
from pathlib import Path

REPO = Path(__file__).resolve().parents[4]
CANDIDATES = [REPO / "python" / "laya", Path.home() / ".local" / "share" / "laya" / "laya"]
REF = Path(os.environ.get("LAYA_PY_REF", CANDIDATES[0]))
if not (REF / "presets.py").exists():
    REF = next(path for path in CANDIDATES if (path / "presets.py").exists())

pkg = types.ModuleType("laya")
pkg.__path__ = [str(REF)]
sys.modules["laya"] = pkg

presets = importlib.import_module("laya.presets")
email = importlib.import_module("laya.email")
hooks = importlib.import_module("laya.hooks")

OUT = Path(__file__).with_name("agent_cases.json")

os.environ.pop("OPENROUTER_PREFER_FREE", None)


# ---------------------------------------------------------------- email corpus
EMAIL_CASES = [
    ("English request plus quoted Gmail history", "Invoice please", "Can you send the invoice?\n\nOn Mon, 5 May 2025 at 10:04, Ana <ana@example.com> wrote:\n> old thread\n> more", None, True, 3000),
    ("Portuguese attribution without a date is prose", None, "Em resposta ao que você escreveu: obrigado.\nSegunda linha.", None, True, 3000),
    ("Portuguese Gmail attribution with a date", None, "Preciso do contrato.\n\nEm seg, 5 de mai de 2025 às 10:04, Ana <ana@example.com> escreveu:\n> historico", None, True, 3000),
    ("Spanish attribution", None, "Necesito la factura.\n\nEl lun, 5 may 2025 a las 10:04, Ana <ana@example.com> escribió:\n> hilo", None, True, 3000),
    ("Outlook original message header", None, "Please confirm.\n\n-----Original Message-----\nFrom: Ana\nSent: Monday", None, True, 3000),
    ("Portuguese Outlook header", None, "Confirme por favor.\n\n-----Mensagem original-----\nDe: Ana", None, True, 3000),
    ("English disclaimer fused to the request", None, "My account is locked\nThis e-mail is confidential and intended solely for the addressee.", None, True, 3000),
    ("English disclaimer as its own paragraph", None, "I cannot log in.\n\nThis message is confidential and may also be privileged.", None, True, 3000),
    ("A question that merely mentions confidentiality", None, "Is this confidential?\n\nI need a refund.", None, True, 3000),
    ("Portuguese confidentiality footer", None, "Preciso de ajuda com o boleto.\n\nEsta mensagem é confidencial e destinada exclusivamente ao destinatário.", None, True, 3000),
    ("Portuguese wrong-recipient footer", None, "Segue o comprovante.\n\nSe você recebeu esta mensagem por engano, apague-a.", None, True, 3000),
    ("Spanish wrong-recipient footer", None, "Adjunto el recibo.\n\nSi ha recibido este mensaje por error, elimínelo.", None, True, 3000),
    ("Print footer tied to the environment", None, "Segue a proposta.\n\nAntes de imprimir pense no meio ambiente.", None, True, 3000),
    ("Print footer without the environmental ending", None, "Antes de imprimir o boleto, confira o valor.", None, True, 3000),
    ("English sign-off", None, "Please deploy the fix.\n\nThanks,\nJohn", None, True, 3000),
    ("English sign-off with a non-ASCII name", None, "Please review.\n\nRegards, Łukasz", None, True, 3000),
    ("Sign-off word used as a sentence", None, "Thanks for the quick reply.\nBut the export still fails.", None, True, 3000),
    ("Portuguese sign-off", None, "Segue em anexo.\n\nAtenciosamente,\nAna", None, True, 3000),
    ("Mobile device footer", None, "Please deploy the fix.\n\nThanks,\nJohn\nSent from my iPhone", None, True, 3000),
    ("Portuguese device footer", None, "Enviado do meu celular", None, True, 3000),
    ("Samsung device footer", None, "Ok\n\nEnviado do meu smartphone Samsung Galaxy.", None, True, 3000),
    ("Quoted lines are dropped", None, "Answer inline please.\n> previous question\n> previous answer", None, True, 3000),
    ("Escaped newlines are normalised", None, "line one\\nline two", None, True, 3000),
    ("CRLF is normalised", None, "line one\r\nline two", None, True, 3000),
    ("Whitespace collapse", None, "a\t\tb   c", None, True, 3000),
    ("Truncation", None, "x" * 500, None, True, 120),
    ("cleaning disabled", " Subject ", "  raw\r\nbody", "ana@example.com", False, 3000),
    ("blank sender is dropped", "s", "b", "", True, 3000),
    ("From header with an address cuts the thread", None, "Hello\nFrom: Ana <ana@example.com>", None, True, 3000),
    ("De header with an address cuts the thread", None, "Olá\nDe: Ana <ana@example.com>", None, True, 3000),
]


def email_cases():
    cases = []
    for name, subject, body, sender, clean, max_chars in EMAIL_CASES:
        cleaned = email.clean_email_body(body, max_chars)
        state = email.email_state(subject, body, sender, clean)
        state_extra = email.email_state(
            subject, body, sender, clean, priority="high", thread=None
        )
        cases.append(
            {
                "name": name,
                "body": body,
                "max_chars": max_chars,
                "cleaned": cleaned,
                "subject": subject,
                "sender": sender,
                "clean": clean,
                "state": state,
                "state_extra": state_extra,
                "has_disclaimer": bool(email._DISCLAIMER.search(body)),
            }
        )
    return cases


def _stub_scientific_stack():
    """`common.py` imports numpy/torch at module scope for its model code.

    `_resolve_noul_labels` is stdlib-only, so stub the scientific stack just far
    enough for the import and the annotations to succeed. No weights, no array
    library, no network.
    """
    class _Module:
        def __init__(self, *args, **kwargs):
            pass

    def _annotation(name):
        return type(name, (), {})

    nn = types.ModuleType("torch.nn")
    nn.Module = _Module
    nn.__getattr__ = _annotation

    checkpoint = types.ModuleType("torch.utils.checkpoint")
    checkpoint.checkpoint = lambda *args, **kwargs: None
    utils = types.ModuleType("torch.utils")
    utils.checkpoint = checkpoint

    torch = types.ModuleType("torch")
    torch.nn = nn
    torch.utils = utils
    torch.__getattr__ = _annotation

    numpy = types.ModuleType("numpy")
    numpy.__getattr__ = _annotation

    sys.modules.update(
        {
            "torch": torch,
            "torch.nn": nn,
            "torch.utils": utils,
            "torch.utils.checkpoint": checkpoint,
            "numpy": numpy,
        }
    )


# ------------------------------------------------------------------- presets
TIERS = ["standard", "reasoning", "frontier", "budget", "flash", "pro", "flash_lite"]
TASKS = ["coding", "math_or_logic", "architecture", "security", "simple", "documentation"]
COMPLEXITY = [1.0, 2.5, 3.0, "complex", "very_complex"]
INTERACTIONS = ["task", "qa"]


def preset_cases():
    openrouter = []
    agy = []
    opencode = []
    for tier in TIERS:
        for task in TASKS:
            for complexity in COMPLEXITY:
                answers = {
                    "model_tier": {"choice": tier},
                    "task_type": {"choice": task},
                    "complexity": {"score": complexity},
                }
                for prefer_free in (None, True, False):
                    openrouter.append(
                        {
                            "answers": answers,
                            "prefer_free": prefer_free,
                            "plan": presets.resolve_openrouter_plan(answers, prefer_free),
                            "model": presets.resolve_openrouter_model(answers, prefer_free),
                        }
                    )
                agy.append({"answers": answers, "plan": presets.resolve_agy_model(answers)})
                opencode.append(
                    {"answers": answers, "plan": presets.resolve_opencode_model(answers)}
                )
    reasoning = [
        ({"needs_strong_reasoning": {"value": True}}, None),
        ({"needs_strong_reasoning": {"choice": "true"}}, None),
        ({"needs_strong_reasoning": {"choice": True}}, None),
        ({"needs_strong_reasoning": {"value": False}}, None),
    ]
    for answers, prefer_free in reasoning:
        openrouter.append(
            {
                "answers": answers,
                "prefer_free": prefer_free,
                "plan": presets.resolve_openrouter_plan(answers, prefer_free),
                "model": presets.resolve_openrouter_model(answers, prefer_free),
            }
        )
        agy.append({"answers": answers, "plan": presets.resolve_agy_model(answers)})
    return {"openrouter": openrouter, "agy": agy, "opencode": opencode}


def noul_cases():
    _stub_scientific_stack()
    common = importlib.import_module("laya.common")
    label_sets = [
        None,
        {"false": "nao", "true": "sim"},
        {"false": "x"},
        {"false": "x", "true": "x"},
        {"false": "", "true": "y"},
        {"false": "x", "true": "y", "maybe": "z"},
        {"false": 1, "true": "y"},
        "x",
    ]
    cases = []
    for labels in label_sets:
        try:
            cases.append({"labels": labels, "result": list(common._resolve_noul_labels(labels))})
        except ValueError as exc:
            cases.append({"labels": labels, "error": str(exc)})
    return cases


# --------------------------------------------------------------------- hooks
EVENT_NAMES = [
    "on_predict_start",
    "on_predict_end",
    "on_route",
    "on_load",
    "on_evict",
    "on_error",
]


def make_hook(name, events):
    attrs = {event: (lambda self, ctx, _event=event: None) for event in events}
    attrs["__init__"] = lambda self: None
    return type(name, (), attrs)()


def hook_cases():
    normalise = []
    event_for = {
        "Start": "on_predict_start",
        "End": "on_predict_end",
        "Route": "on_route",
    }
    combos = [
        (["Start"], "Start", None),
        ([], "Start", "End"),
        (["Route"], None, "End"),
        (["Start", "End"], None, None),
    ]
    for events, start, end in combos:
        hooks_in = [make_hook(name, [event_for[name]]) for name in events]
        start_fn = (lambda ctx: None) if start else None
        end_fn = (lambda ctx: None) if end else None
        result = hooks.normalise_hooks(hooks_in, start_fn, end_fn)
        normalise.append(
            {
                "hooks": events,
                "start": bool(start),
                "end": bool(end),
                "result": [type(hook).__name__ for hook in result],
            }
        )
    try:
        hooks.normalise_hooks([make_hook("Empty", [])])
    except TypeError as exc:
        normalise.append(
            {"hooks": [], "empty_hook": True, "start": False, "end": False, "error": str(exc)}
        )

    compose = []
    hooks.clear_default_hooks()
    hooks.set_default_hooks([make_hook("DefaultA", ["on_predict_start"]), make_hook("DefaultB", ["on_route"])])
    installed = [make_hook("InstalledA", ["on_predict_end"])]
    compose.append(
        {
            "defaults": ["DefaultA", "DefaultB"],
            "installed": ["InstalledA"],
            "per_call": [],
            "skip": False,
            "result": [type(h).__name__ for h in hooks.compose_hooks(installed)],
        }
    )
    compose.append(
        {
            "defaults": ["DefaultA", "DefaultB"],
            "installed": ["InstalledA"],
            "per_call": ["PerCall"],
            "start": True,
            "skip": False,
            "result": [
                type(h).__name__
                for h in hooks.compose_hooks(
                    installed, [make_hook("PerCall", ["on_load"])], lambda ctx: None, None
                )
            ],
        }
    )
    token = hooks._SKIP_DEFAULTS.set(True)
    compose.append(
        {
            "defaults": ["DefaultA", "DefaultB"],
            "installed": ["InstalledA"],
            "per_call": [],
            "skip": True,
            "result": [type(h).__name__ for h in hooks.compose_hooks(installed)],
        }
    )
    hooks._SKIP_DEFAULTS.reset(token)
    hooks.clear_default_hooks()

    usage_cases = [
        [{"usage": {"input_tokens": 10, "output_tokens": 2}}],
        [{"usage": {"input_tokens": "5", "output_tokens": None}}, {}],
        [],
        [{"usage": None}, {"usage": {}}],
    ]
    usage = [
        {"results": results, "total": hooks.aggregate_usage(results)} for results in usage_cases
    ]
    return {"normalise": normalise, "compose": compose, "aggregate_usage": usage}


# --------------------------------------------------------------------- tools
TOOL_QUESTIONS = [
    (
        "valid choice/noul mix",
        {
            "intent": {
                "type": "choice",
                "instructions": "pick one",
                "criteria": {"a": "first", "b": "second"},
                "extra": "dropped",
            },
            "urgent": {"type": "noul", "instructions": "is it urgent?"},
        },
    ),
    ("empty", {}),
    ("missing instructions", {"q": {"type": "noul"}}),
    ("blank instructions", {"q": {"type": "noul", "instructions": "   "}}),
    ("non-string instructions", {"q": {"type": "noul", "instructions": 4}}),
    ("choice without criteria", {"q": {"type": "choice", "instructions": "x"}}),
    ("choice with empty criteria", {"q": {"type": "choice", "instructions": "x", "criteria": {}}}),
    ("score with empty list", {"q": {"type": "score", "instructions": "x", "criteria": []}}),
    ("score with levels", {"q": {"type": "score", "instructions": "x", "criteria": ["low", "high"]}}),
    ("unknown type", {"q": {"type": "bogus", "instructions": "x"}}),
    ("missing type", {"q": {"instructions": "x"}}),
    ("spec is not an object", {"q": "nope"}),
    (
        "noul with labels",
        {"q": {"type": "noul", "instructions": "x", "labels": {"false": "n", "true": "y"}}},
    ),
    (
        "noul with null criteria",
        {"q": {"type": "noul", "instructions": "x", "criteria": None}},
    ),
    (
        "noul with criteria",
        {"q": {"type": "noul", "instructions": "x", "criteria": {"false": "no", "true": "yes"}}},
    ),
    ("noul with non-object criteria", {"q": {"type": "noul", "instructions": "x", "criteria": []}}),
    ("not an object", ["q"]),
    ("choice criteria not an object", {"q": {"type": "choice", "instructions": "x", "criteria": ["a"]}}),
]


def tool_cases():
    tools_mod = importlib.import_module("laya.mcp.tools")
    questions = []
    for name, value in TOOL_QUESTIONS:
        try:
            questions.append({"name": name, "input": value, "cleaned": tools_mod.validate_questions(value)})
        except (tools_mod.ToolError, AttributeError) as exc:
            questions.append({"name": name, "input": value, "error": getattr(exc, "code", "internal_error")})

    states = [
        ({"body": "hi"}, None),
        ({}, "invalid_state"),
        ("text", "invalid_state"),
        ([], "invalid_state"),
    ]
    state_cases = []
    for value, error in states:
        if error:
            state_cases.append({"input": value, "error": error})
        else:
            state_cases.append({"input": value, "cleaned": tools_mod.validate_state(value)})

    presets_cases = []
    for value in ["guard", "moderation", "triage", "model_router", "openroute", "openroute_fast", "open_route", "oc_route", "openrouter", "open_router", "agy", "agy_route", "nope", None]:
        try:
            presets_cases.append({"input": value, "result": tools_mod.validate_preset(value)})
        except (tools_mod.ToolError, AttributeError) as exc:
            presets_cases.append({"input": value, "error": getattr(exc, "code", "internal_error")})

    model_cases = []
    for value in [None, "auto", "english", "multilingual", "typed-decisions", "gpt", 3]:
        try:
            model_cases.append({"input": value, "result": tools_mod.validate_model(value)})
        except (tools_mod.ToolError, AttributeError) as exc:
            model_cases.append({"input": value, "error": getattr(exc, "code", "internal_error")})

    return {
        "questions": questions,
        "state": state_cases,
        "preset": presets_cases,
        "model": model_cases,
    }


payload = {
    "reference": str(REF),
    "email": email_cases(),
    "presets": preset_cases(),
    "noul": noul_cases(),
    "hooks": hook_cases(),
    "tools": tool_cases(),
}
OUT.write_text(json.dumps(payload, indent=1, ensure_ascii=False) + "\n", encoding="utf-8")
print(f"wrote {OUT} ({OUT.stat().st_size} bytes) from {REF}")
