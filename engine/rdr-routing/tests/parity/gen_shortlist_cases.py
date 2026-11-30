#!/usr/bin/env python3
"""Emit the Python decision-surface outputs the Rust ports must reproduce.

Covers three torch-free module groups:

* ``laya/shortlist.py``   -> ``shortlist_cases.json``  (ranking + `predict_shortlist` shaping)
* ``laya/structured.py``  -> ``structured_cases.json`` (schema planning, projection, details)
* ``laya/presets.py``     -> ``preset_cases.json``     (question builders only, no `resolve_*`)

Read-only against the Python reference tree at ``LAYA_PY_REF``
(default ``~/.local/share/laya``). ``laya/__init__.py`` imports torch, so the package shell is
built by hand and only the torch-free submodules are imported. ``laya/common.py`` imports torch
at module scope; a stub module with a ``nn.Module`` base class is enough because nothing
model-related is executed at import time.

Requires numpy (the reference itself imports it). Run with uv:

    uv run --no-project --with numpy python tests/parity/gen_shortlist_cases.py

The generator is deterministic: the same reference tree always produces byte-identical output.
"""
import importlib
import json
import os
import random
import sys
import types
from pathlib import Path

REF = Path(os.environ.get("LAYA_PY_REF", Path.home() / ".local" / "share" / "laya"))
OUT_DIR = Path(__file__).resolve().parent

SEED = 20261022


def _install(name, **attrs):
    mod = types.ModuleType(name)
    for key, value in attrs.items():
        setattr(mod, key, value)
    sys.modules[name] = mod
    return mod


def load_reference():
    """Import the torch-free reference modules without executing `laya/__init__.py`."""
    np = importlib.import_module("numpy")
    pkg = types.ModuleType("laya")
    pkg.__path__ = [str(REF / "laya")]
    sys.modules["laya"] = pkg

    class _Module:
        def __init__(self, *args, **kwargs):
            pass

    def _annotation(name):
        # `common.py` annotates helpers with `torch.Tensor`; annotations evaluate at def time.
        return type(name, (), {})

    nn = _install("torch.nn", Module=_Module)
    nn.__getattr__ = _annotation
    utils = _install("torch.utils")
    checkpoint = _install("torch.utils.checkpoint", checkpoint=lambda *a, **k: None)
    utils.checkpoint = checkpoint
    torch = _install("torch", nn=nn, utils=utils)
    torch.__getattr__ = _annotation

    def _device(*args, **kwargs):
        class _Ctx:
            def __enter__(self):
                return self

            def __exit__(self, *exc):
                return False

        return _Ctx()

    torch.device = _device

    shortlist = importlib.import_module("laya.shortlist")
    structured = importlib.import_module("laya.structured")
    presets = importlib.import_module("laya.presets")
    return np, shortlist, structured, presets


# --------------------------------------------------------------------------------------
# shortlist
# --------------------------------------------------------------------------------------


class RecordingEmbedder:
    """Records every call's texts and rows; `predict_shortlist` calls it once per question."""

    def __init__(self, np, rows=None, factory=None):
        self.np = np
        self.rows = rows
        self.factory = factory
        self.texts = []
        self.rows_by_call = []

    @property
    def calls(self):
        return len(self.texts)

    def __call__(self, texts):
        self.texts.append(list(texts))
        rows = self.factory(texts) if self.factory is not None else self.rows
        self.rows_by_call.append(rows)
        return self.np.asarray(rows, dtype=self.np.float64)


def sorted_deep(value):
    """Sort object keys so Python's insertion order matches `serde_json`'s sorted map."""
    if isinstance(value, dict):
        return {key: sorted_deep(value[key]) for key in sorted(value)}
    if isinstance(value, list):
        return [sorted_deep(item) for item in value]
    return value


def encode_rows(rows):
    """JSON has no NaN/Infinity, so those cells travel as strings."""
    out = []
    for row in rows:
        encoded = []
        for cell in row:
            if cell != cell:
                encoded.append("NaN")
            elif cell == float("inf"):
                encoded.append("Infinity")
            elif cell == float("-inf"):
                encoded.append("-Infinity")
            else:
                encoded.append(cell)
        out.append(encoded)
    return out


def random_rows(rng, count, dim, spread=4):
    return [[rng.randint(-spread, spread) for _ in range(dim)] for _ in range(count)]


def rank_case(sl, np, cid, state, criteria, k, instructions, rows):
    state = sorted_deep(state)
    criteria = sorted_deep(criteria)
    instructions = sorted_deep(instructions)
    rec = RecordingEmbedder(np, rows)
    case = {
        "id": cid,
        "state": state,
        "criteria": criteria,
        "k": k,
        "instructions": instructions,
    }
    try:
        labels, scores, passthrough, n = sl._rank(state, criteria, rec, k, instructions)
    except Exception as exc:  # noqa: BLE001 - the message is the oracle
        case["embed_rows"] = [encode_rows(item) for item in rec.rows_by_call]
        case["expected"] = {
            "error": str(exc),
            "error_type": type(exc).__name__,
            "embed_texts": rec.texts,
        }
        return case
    case["embed_rows"] = [encode_rows(item) for item in rec.rows_by_call]
    case["expected"] = {
        "labels": labels,
        "scores": scores,
        "passthrough": passthrough,
        "n": n,
        "embed_texts": rec.texts,
    }
    return case


def labels_for(size, prefix="label"):
    return ["%s_%02d" % (prefix, i) for i in range(size)]


def shortlist_cases(np, sl):
    cases = []
    rng = random.Random(SEED)

    sizes = {
        "one": 1,
        "two": 2,
        "three": 3,
        "five": 5,
        "eight": 8,
        "nine": 9,
        "eleven": 11,
        "thirteen": 13,
        "sixteen": 16,
        "twenty": 20,
        "twentyone": 21,
        "twentyfour": 24,
        "thirtytwo": 32,
        "forty": 40,
        "sixtyfour": 64,
    }
    ks = [1, 2, 3, 5, 7, 10, 13, 20, 21, 25, 32, 40, 41]
    for name, size in sizes.items():
        labels = labels_for(size)
        dim = rng.choice([3, 4, 5, 8])
        rows = random_rows(rng, size + 1, dim)
        for k in ks:
            cases.append(
                rank_case(
                    sl,
                    np,
                    "rank_%s_k%02d" % (name, k),
                    "Route the ticket about %s." % name,
                    list(labels),
                    k,
                    None,
                    rows if k < size else [],
                )
            )

    # Ties: identical rows must keep criteria order (stable mergesort).
    for name, size in sizes.items():
        labels = labels_for(size)
        dim = 4
        cases.append(
            rank_case(
                sl,
                np,
                "tie_%s" % name,
                "Pick one.",
                list(labels),
                max(1, size // 3),
                None,
                [[1, 2, 3, 4]] * (size + 1),
            )
        )

    # Zero vectors score 0.0 and never outrank an earlier label.
    for name, size in sizes.items():
        labels = labels_for(size)
        zero_rows = [[0, 0, 0]] * (size + 1)
        cases.append(
            rank_case(sl, np, "zero_%s" % name, "Pick one.", list(labels), max(1, size // 2), None, zero_rows)
        )

    # A single non-zero query with zero document rows.
    for name, size in sizes.items():
        labels = labels_for(size)
        rows = [[3, 0, 4]] + [[0, 0, 0] for _ in range(size)]
        cases.append(
            rank_case(sl, np, "zero_docs_%s" % name, "Pick one.", list(labels), max(1, size // 3), None, rows)
        )

    # Dict criteria: values feed `render_options`, so they shape the query rows.
    flavours = {
        "str": lambda i: "description number %d" % i,
        "empty": lambda i: "",
        "none": lambda i: None,
        "int": lambda i: i * 7,
        "float": lambda i: i + 0.5,
        "onekey": lambda i: {"desc": "row %d" % i},
        "list": lambda i: [i, "x"],
    }
    for size in (2, 3, 4, 6, 9, 12, 20):
        for flavour, make in flavours.items():
            criteria = {label: make(i) for i, label in enumerate(labels_for(size, "opt"))}
            rows = random_rows(rng, size + 1, 5)
            for k in (1, 2, 3, 6):
                cases.append(
                    rank_case(
                        sl,
                        np,
                        "dict_%s_%02d_k%d" % (flavour, size, k),
                        {"message": "ticket %d" % size, "lang": "en"},
                        criteria,
                        k,
                        "Choose the matching option",
                        rows if k < size else [],
                    )
                )

    # state shapes: str, object, list, nested, unicode, numeric, bool, null.
    states = {
        "str": "A plain sentence about billing.",
        "object": {"a": 1, "b": [1, 2, 3], "c": {"d": "e"}},
        "list": [1, "two", None, True],
        "nested": {"items": [{"id": 1, "tags": ["x", "y"]}, {"id": 2, "tags": []}]},
        "unicode": "We met at the café and reviewed the résumé.",
        "numeric": {"score": 1.5, "count": 3, "ratio": 0.25},
        "bool": {"ok": True, "off": False},
        "empty_object": {},
    }
    for name, state in states.items():
        for k in (2, 4):
            cases.append(
                rank_case(
                    sl,
                    np,
                    "state_%s_k%d" % (name, k),
                    state,
                    labels_for(6, "kind"),
                    k,
                    None,
                    random_rows(rng, 7, 4),
                )
            )

    # instructions: None, "", str, and non-str (json.dumps fallback).
    instructions_variants = {
        "none": None,
        "empty": "",
        "text": "Answer with one label",
        "dict": {"task": "triage"},
        "list": ["task", "triage"],
        "unicode": "Répondez en français",
    }
    for name, instructions in instructions_variants.items():
        for k in (1, 3):
            cases.append(
                rank_case(
                    sl,
                    np,
                    "instructions_%s_k%d" % (name, k),
                    "state body",
                    labels_for(5, "act"),
                    k,
                    instructions,
                    random_rows(rng, 6, 3),
                )
            )

    # Non-string labels from list criteria.
    label_lists = {
        "ints": [10, 20, 30, 40],
        "mixed": ["a", 1, 2.5, True, None],
        "booltrue": [True, False],
        "zeros": [0, -1, 1],
        "floats": [1.5, -2.25, 3.0],
    }
    for name, labels in label_lists.items():
        for k in (1, 2):
            cases.append(
                rank_case(sl, np, "labels_%s_k%d" % (name, k), "s", list(labels), k, None, random_rows(rng, len(labels) + 1, 3))
            )

    # Embedding patterns: sanitisation, dimension limits, dominance, near-ties.
    patterns = {
        "nan_cell": [[float("nan"), 1, 0], [1, 2, 3], [0, 1, 1], [3, 3, 3], [-1, 0, 1]],
        "inf_cell": [[float("inf"), 0, 0], [1, 0, 0], [2, 0, 0], [0, 1, 0], [-3, 0, 0]],
        "neg_inf_cell": [[0, float("-inf"), 1], [0, 5, 0], [0, -5, 0], [1, 1, 1], [2, 2, 2]],
        "dim_one": [[1], [1], [-1], [2], [0]],
        "large": [[10**6, -10**6], [10**6, 0], [0, 10**6], [-10**6, -10**6], [1, 1]],
        "near_tie": [[1, 0, 0], [1000000, 1, 0], [1000000, 2, 0], [1000000, 1, 0], [-1000000, -1, 0]],
        "dominant": [[1, 1, 1], [100, 1, 1], [1, 100, 1], [1, 1, 100], [0, 0, 0]],
        "one_hot": [[1, 0, 0], [1, 0, 0], [0, 1, 0], [0, 0, 1], [0.5, 0.5, 0]],
        "negatives": [[0, 0, 1], [-1, -1, -1], [-2, 0, 0], [0, -3, 0], [1, 1, 1]],
        "many_dims": [[1] * 16, [2, 1] * 8, [1, 2] * 8, [-1] * 16, [0] * 16],
    }
    for name, rows in patterns.items():
        labels = labels_for(len(rows) - 1)
        for k in (1, 3):
            cases.append(rank_case(sl, np, "pattern_%s_k%d" % (name, k), "state", labels, k, None, rows))

    # Duplicate label sets beyond size 40 (dense tie pressure) are covered above.

    # Errors raised before or instead of ranking.
    error_inputs = {
        "criteria_int": (3, 2, None),
        "criteria_str": ("alpha", 2, None),
        "criteria_null": (None, 2, None),
        "criteria_empty_list": ([], 2, None),
        "criteria_empty_dict": ({}, 2, None),
        "duplicate_list": (["a", "b", "a"], 2, None),
        "dict_two_labels": ({"a": 1, "b": 2}, 2, None),
        "k_zero": (["a", "b"], 0, None),
    }
    for name, (criteria, k, instructions) in error_inputs.items():
        cases.append(rank_case(sl, np, "error_%s" % name, "s", criteria, k, instructions, random_rows(rng, 3, 3)))

    return cases


def shortlist_question_cases(np, sl):
    """`predict_shortlist` shaping: reduced questions plus the `shortlist` metadata block."""
    cases = []
    rng = random.Random(SEED + 1)

    class Agent:
        def __init__(self, response):
            self.response = response
            self.captured = []

        def predict(self, state, questions, **kwargs):
            self.captured.append(questions)
            return self.response

    def dynamic_rows(texts):
        return random_rows(rng, len(texts), 4)

    def build(cid, state, questions, k, response=None, row_factory=None):
        # The embedder must answer with one row per text, so rows are produced lazily and
        # recorded on the case for the Rust replay.
        state = sorted_deep(state)
        questions = sorted_deep(questions)
        rec = RecordingEmbedder(np, factory=row_factory or dynamic_rows)
        agent = Agent({"answers": {}} if response is None else response)
        case = {
            "id": cid,
            "state": state,
            "questions": questions,
            "k": k,
        }
        try:
            out = sl.predict_shortlist(agent, state, questions, rec, k=k)
        except Exception as exc:  # noqa: BLE001
            case["embed_rows"] = [encode_rows(item) for item in rec.rows_by_call]
            case["expected"] = {
                "error": str(exc),
                "error_type": type(exc).__name__,
                "embed_texts": rec.texts,
            }
            return case
        case["embed_rows"] = [encode_rows(item) for item in rec.rows_by_call]
        case["expected"] = {
            "shortlist": out["shortlist"],
            "reduced": agent.captured[-1],
            "embed_texts": rec.texts,
        }
        return case

    def choice(n, prefix):
        return {
            "type": "choice",
            "instructions": "Pick one of `%s`" % prefix,
            "criteria": {label: "option %s" % label for label in labels_for(n, prefix)},
        }

    fixed = {
        "all_choice_two": {"a": choice(5, "x"), "b": choice(3, "y")},
        "mixed": {
            "a": choice(6, "x"),
            "b": {"type": "noul", "instructions": "Is it urgent?"},
            "c": {"type": "score", "instructions": "How urgent?", "criteria": ["low", "high"]},
        },
        "no_criteria": {"a": {"type": "choice", "instructions": "no criteria here"}},
        "not_a_dict": {"a": "nonsense"},
        "choice_null_criteria": {"a": {"type": "choice", "instructions": "x", "criteria": None}},
    }
    for name, questions in fixed.items():
        cases.append(build("questions_%s" % name, "body", questions, 3))

    # Passthrough mix: k covers some questions but not others.
    for k in (1, 2, 3, 4, 5, 8):
        cases.append(
            build(
                "questions_k%d" % k,
                {"message": "hello", "lang": "en"},
                {
                    "tier": choice(8, "tier"),
                    "mode": choice(2, "mode"),
                    "urgent": {"type": "noul", "instructions": "urgent?"},
                },
                k,
            )
        )

    # A wrong embedding shape. (Non-map `questions` and a non-dict `predict` result cannot be
    # expressed through the typed Rust API, so they are not part of the corpus.)
    cases.append(
        build("questions_state_dict", {"a": 1, "b": [1, 2]}, {"a": choice(6, "q")}, 4, response={"answers": {"a": {"choice": "q_00"}}})
    )
    cases.append(
        build(
            "questions_embedding_shape",
            "body",
            {"a": choice(4, "q")},
            2,
            row_factory=lambda texts: random_rows(rng, len(texts) + 2, 3),
        )
    )
    cases.append(
        build(
            "questions_zero_dim_embedding",
            "body",
            {"a": choice(4, "q")},
            2,
            row_factory=lambda texts: [[] for _ in texts],
        )
    )
    return cases


# --------------------------------------------------------------------------------------
# structured
# --------------------------------------------------------------------------------------

ENUM_STR = {"type": "string", "enum": ["low", "medium", "high"], "description": "severity"}
ENUM_INT = {"type": "integer", "enum": [1, 2, 3]}
ENUM_MIXED = {"enum": ["auto", 0, 1.5, None, True, False]}
CONST = {"const": "fixed"}
BOOL = {"type": "boolean"}
BOOL_DESC = {"type": "boolean", "description": "Is the account verified?"}
SCORE = {"type": "integer", "minimum": 0, "maximum": 4}
SCORE_NEG = {"type": "integer", "minimum": -3, "maximum": 3, "description": "sentiment"}
SCORE_NUMBER = {"type": "number", "minimum": 1, "maximum": 5}
SCORE_TEN = {"type": "integer", "minimum": 1, "maximum": 10}
ANYOF_OPTIONAL = {"anyOf": [{"type": "string", "enum": ["a", "b"]}, {"type": "null"}], "description": "optional a/b"}
ONEOF_OPTIONAL = {"oneOf": [{"type": "integer", "minimum": 0, "maximum": 2}, {"type": "null"}]}
TYPE_LIST_OPTIONAL = {"type": ["string", "null"], "enum": ["x", "y"]}
ANYOF_BOOLEAN = {"anyOf": [{"type": "boolean"}, {"type": "null"}]}
ENUM_NULLS = {"type": "string", "enum": [None, "present", "absent"]}

VALID_PROPS = {
    "enum_str": ENUM_STR,
    "enum_int": ENUM_INT,
    "enum_mixed": ENUM_MIXED,
    "const": CONST,
    "bool": BOOL,
    "bool_desc": BOOL_DESC,
    "score": SCORE,
    "score_neg": SCORE_NEG,
    "score_number": SCORE_NUMBER,
    "score_ten": SCORE_TEN,
    "anyof_optional": ANYOF_OPTIONAL,
    "oneof_optional": ONEOF_OPTIONAL,
    "type_list_optional": TYPE_LIST_OPTIONAL,
    "anyof_boolean": ANYOF_BOOLEAN,
    "enum_nulls": ENUM_NULLS,
}

# Property-level rejections; each is wrapped as the `bad` property of a valid schema.
ERROR_PROPS = {
    "free_string": {"type": "string"},
    "array": {"type": "array", "items": {"type": "string"}},
    "nested_object": {"type": "object", "properties": {"x": {"type": "boolean"}}},
    "ref": {"$ref": "#/$defs/Thing"},
    "enum_empty": {"type": "string", "enum": []},
    "enum_too_many": {"type": "string", "enum": ["v%d" % i for i in range(33)]},
    "enum_duplicate_labels": {"enum": [1, "1"]},
    "score_no_bounds": {"type": "integer"},
    "score_below": {"type": "integer", "minimum": 5, "maximum": 2},
    "score_span": {"type": "integer", "minimum": 0, "maximum": 10},
    "score_float_bounds": {"type": "integer", "minimum": 0.5, "maximum": 3},
    "union_two_branches": {"anyOf": [{"type": "string", "enum": ["a"]}, {"type": "integer", "minimum": 0, "maximum": 1}]},
    "union_no_branch": {"oneOf": [{"type": "null"}]},
    "type_list_union": {"type": ["string", "integer"]},
    # These two end their message with a Python `repr(...)`, so only the prefix is comparable.
    "null_type_only": {"type": ["null"]},
    "unsupported": {"format": "email"},
}

# Top-level rejections, used exactly as written.
ERROR_SCHEMAS = {
    "top_level_array": [{"type": "boolean"}],
    "top_level_string": "not a schema",
    "properties_missing": {"type": "object"},
    "properties_empty": {"type": "object", "properties": {}},
    "properties_not_object": {"type": "object", "properties": "nope"},
    "top_level_wrong_type": {"type": "array", "properties": {"a": {"type": "boolean"}}},
    "too_many_properties": {"type": "object", "properties": {"p%02d" % i: {"type": "boolean"} for i in range(33)}},
}


def error_expectation(exc):
    """Record the message, or the stable prefix when it ends in a Python `repr`."""
    message = str(exc)
    expectation = {"error_type": type(exc).__name__}
    marker = "unsupported schema "
    if marker in message:
        expectation["expected_error_prefix"] = message.split(marker)[0] + marker
    else:
        expectation["error"] = message
    return expectation


def field_record(field):
    return {
        "name": field.name,
        "kind": field.kind,
        "question": field.question,
        "options": [[label, value] for label, value in field.options],
        "minimum": field.minimum,
    }


def answers_for(fields, rng):
    answers = {}
    for field in fields:
        if field.kind == "noul":
            answers[field.name] = {"noul": rng.choice([0.0, 0.25, 0.5, 0.75, 1.0]), "confidence": rng.random()}
        elif field.kind == "score":
            lo = field.minimum or 0
            levels = len(field.question["criteria"])
            if rng.random() < 0.5:
                dist = {str(i): rng.random() for i in range(levels)}
                total = sum(dist.values())
                dist = {k: v / total for k, v in dist.items()}
                answers[field.name] = {"probabilities": dist, "confidence": rng.random()}
            else:
                answers[field.name] = {"score": rng.randint(lo, lo + levels - 1), "confidence": rng.random()}
        else:
            labels = [label for label, _ in field.options]
            answers[field.name] = {"choice": rng.choice(labels), "confidence": rng.random()}
    return answers


def structured_cases(np, structured, rng):
    cases = []
    names = sorted(VALID_PROPS)

    # Broad positive corpus: random property combinations plus answers and projections.
    for i in range(380):
        count = rng.choice([1, 1, 2, 2, 3, 3, 4, 5, 6])
        picked = rng.sample(names, min(count, len(names)))
        properties = {}
        for j, key in enumerate(picked):
            properties["field_%02d_%s" % (j, key)] = VALID_PROPS[key]
        schema = {"type": "object", "title": "Case%d" % i, "properties": dict(sorted(properties.items()))}
        fields = structured.plan_from_json_schema(schema)
        answers = answers_for(fields, rng)
        values = structured.answers_to_json(answers, schema)
        case = {
            "id": "schema_%03d" % i,
            "schema": schema,
            "answers": answers,
            "expected": {
                "plan": [field_record(f) for f in fields],
                "questions": structured.questions_from_json_schema(schema),
                "values": values,
            },
        }
        if i % 3 == 0:
            details = structured._details(values, answers, {"answers": answers})
            case["expected"]["details"] = {
                "values": details.values,
                "confidence": details.confidence,
                "probabilities": details.probabilities,
            }
        cases.append(case)

    # Projection edge cases: missing fields, unknown fields, unknown labels, score fallback.
    for i in range(200):
        size = rng.choice([1, 2, 3])
        properties = {"k%d" % j: VALID_PROPS[rng.choice(names)] for j in range(size)}
        schema = {"type": "object", "properties": dict(sorted(properties.items()))}
        fields = structured.plan_from_json_schema(schema)
        answers = answers_for(fields, rng)
        mode = i % 5
        if mode == 1 and answers:
            answers.pop(rng.choice(sorted(answers)))
        elif mode == 2:
            answers["unknown_field"] = {"choice": "whatever", "confidence": 0.1}
        elif mode == 3:
            for field in fields:
                if field.kind == "choice":
                    answers[field.name] = {"choice": "not_a_label"}
                elif field.kind == "score":
                    answers[field.name] = {"probabilities": {}}
        elif mode == 4:
            for field in fields:
                if field.kind == "noul":
                    answers[field.name] = {"noul": 0.5}
                elif field.kind == "score":
                    answers[field.name] = {"probabilities": {"0": 0.1, "1": 0.2}}
        cases.append(
            {
                "id": "project_%03d" % i,
                "schema": schema,
                "answers": answers,
                "expected": {"values": structured.answers_to_json(answers, schema)},
            }
        )

    # Error corpus: schema rejection messages are part of the contract.
    error_schemas = {
        "prop_%s" % name: {"type": "object", "properties": {"ok": {"type": "boolean"}, "bad": prop}}
        for name, prop in ERROR_PROPS.items()
    }
    error_schemas.update(ERROR_SCHEMAS)
    for name, schema in sorted(error_schemas.items()):
        try:
            structured.plan_from_json_schema(schema)
        except Exception as exc:  # noqa: BLE001
            cases.append(
                {
                    "id": "error_%s" % name,
                    "schema": schema,
                    "answers": {},
                    "expected": error_expectation(exc),
                }
            )
        else:  # pragma: no cover - a corpus bug means the error list drifted
            raise AssertionError("error schema %r unexpectedly planned" % name)

    return cases


# --------------------------------------------------------------------------------------
# presets
# --------------------------------------------------------------------------------------


def preset_cases(presets, rng):
    cases = []
    builders = {
        "triage": presets.triage_questions,
        "email_default": presets.email_questions,
        "guard": presets.guard_questions,
        "moderation": presets.moderation_questions,
        "router": presets.router_questions,
        "openroute": presets.openroute_questions,
        "openroute_fast": presets.openroute_fast_questions,
        "openrouter": presets.openrouter_questions,
        "agy_route": presets.agy_route_questions,
    }
    for name, builder in sorted(builders.items()):
        cases.append({"id": "preset_%s" % name, "builder": name, "args": {}, "expected": builder()})

    # email_questions takes a caller-supplied category map; exercise sizes and content.
    for i in range(60):
        size = rng.choice([1, 2, 3, 4, 5, 6, 8])
        categories = {}
        for j in range(size):
            categories["category_%02d" % j] = "handles %s %d" % (rng.choice(["billing", "bug", "sales", "abuse"]), j)
        cases.append(
            {
                "id": "preset_email_custom_%02d" % i,
                "builder": "email_custom",
                "args": {"categories": dict(sorted(categories.items()))},
                "expected": presets.email_questions(dict(sorted(categories.items()))),
            }
        )
    return cases


def write(name, payload, cases, doc):
    payload = dict(payload)
    payload["cases"] = cases
    path = OUT_DIR / name
    path.write_text(json.dumps(payload, ensure_ascii=False, indent=2, sort_keys=True, allow_nan=False) + "\n", encoding="utf-8")
    print("wrote %d cases to %s" % (len(cases), path))


def main():
    np, shortlist, structured, presets = load_reference()
    rng = random.Random(SEED + 2)

    rank_cases = shortlist_cases(np, shortlist)
    question_cases = shortlist_question_cases(np, shortlist)
    write(
        "shortlist_cases.json",
        {
            "generator": "tests/parity/gen_shortlist_cases.py",
            "python_source": "laya/shortlist.py",
            "note": "Regenerate with: uv run --no-project --with numpy python tests/parity/gen_shortlist_cases.py",
        },
        rank_cases + question_cases,
        "shortlist",
    )

    write(
        "structured_cases.json",
        {
            "generator": "tests/parity/gen_shortlist_cases.py",
            "python_source": "laya/structured.py",
            "note": "Regenerate with: uv run --no-project --with numpy python tests/parity/gen_shortlist_cases.py",
        },
        structured_cases(np, structured, rng),
        "structured",
    )

    write(
        "preset_cases.json",
        {
            "generator": "tests/parity/gen_shortlist_cases.py",
            "python_source": "laya/presets.py",
            "note": "Regenerate with: uv run --no-project --with numpy python tests/parity/gen_shortlist_cases.py",
        },
        preset_cases(presets, rng),
        "presets",
    )


if __name__ == "__main__":
    main()
