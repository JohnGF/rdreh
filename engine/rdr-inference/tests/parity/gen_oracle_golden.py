#!/usr/bin/env python3
"""Regenerate `tests/fixtures/oracle_guard.json` from the reference implementation.

The reference is the Python service shipped with the model; `rl_reference.py` in
this directory is a transcription of it (see that module for provenance). Only the
tokenizer and ONNX graph come from the local asset directory
(`crates/laya-gateway/model_assets`, checksums in `models/SHA256SUMS`).

The fixture keeps the hand-written `case` / `state` / `questions` inputs and
replaces `expected` with the reference answers, so `tests/test_oracle_parity.rs`
can compare the Rust port against the real decoding path.

  uv run --with onnxruntime --with tokenizers --with numpy \\
      python crates/laya-inference/tests/parity/gen_oracle_golden.py

Set LAYA_MODEL_DIR to point at a different asset directory.
"""
import hashlib
import json
import os
import sys
from pathlib import Path

import numpy as np
import onnxruntime as ort
from tokenizers import Tokenizer

from rl_reference import (
    build_sequence,
    confidence_from_probs,
    temp_bucket,
    to_internal,
)

HERE = Path(__file__).resolve().parent
FIXTURE = HERE.parent / "fixtures" / "oracle_guard.json"
MODEL_DIR = Path(os.environ.get("LAYA_MODEL_DIR", HERE.parents[2] / "laya-gateway" / "model_assets"))

QTYPES = {"choice": 0, "score": 1, "noul": 2}

cfg = json.loads((MODEL_DIR / "rl_agent_config.json").read_text())
tok = Tokenizer.from_file(str(MODEL_DIR / "tokenizer.json"))
PAD_ID = tok.token_to_id("[PAD]")


def encode(state, questions):
    """Build the batch exactly like `rl_common.collate_items`."""
    items = []
    for qid, qdef in questions.items():
        question = to_internal(qdef)
        ids, markers = build_sequence(tok, state, question, cfg["max_len"], cfg["head_max_len"])
        items.append({"qid": qid, "q": question, "ids": ids, "markers": markers,
                      "qtype": QTYPES[question["t"]]})

    n = len(items)
    seq_len = max(len(it["ids"]) for it in items)
    options = max(len(it["markers"]) for it in items)
    input_ids = np.full((n, seq_len), PAD_ID, dtype=np.int64)
    attention = np.zeros((n, seq_len), dtype=np.int64)
    marker_pos = np.zeros((n, options), dtype=np.int64)
    marker_mask = np.zeros((n, options), dtype=bool)
    for i, item in enumerate(items):
        input_ids[i, :len(item["ids"])] = item["ids"]
        attention[i, :len(item["ids"])] = 1
        marker_pos[i, :len(item["markers"])] = item["markers"]
        marker_mask[i, :len(item["markers"])] = True
    feeds = {
        "input_ids": input_ids,
        "attention_mask": attention,
        "marker_pos": marker_pos,
        "marker_mask": marker_mask,
        "qtype": np.array([item["qtype"] for item in items], dtype=np.int64),
    }
    return items, feeds


def act_probabilities(act_logits):
    z = np.asarray(act_logits, dtype=np.float64)
    z = z - z.max(axis=-1, keepdims=True)
    p = np.exp(z)
    return p / p.sum(axis=-1, keepdims=True)


def expected_answers(session, state, questions):
    items, feeds = encode(state, questions)
    logits, act = session.run(None, feeds)
    actp = act_probabilities(act)

    answers = {}
    for row, item in enumerate(items):
        question, k = item["q"], len(item["markers"])
        qtype = item["qtype"]
        temperature = cfg.get("temperature_by_options", {}).get(
            temp_bucket(qtype, k), cfg["temperature"][qtype])
        z = logits[row, :k] / temperature
        p = np.exp(z - z.max())
        p = p / p.sum()

        answer = {"type": question["t"],
                  "action": {"act_probability": round(float(actp[row, 0]), 4)}}
        if question["t"] == "choice":
            labels = list(question["crit"].keys())
            answer["choice"] = labels[int(p.argmax())]
            answer["probabilities"] = {label: round(float(v), 4) for label, v in zip(labels, p)}
            answer["confidence"] = round(confidence_from_probs(p, k), 4)
        elif question["t"] == "score":
            answer["score"] = round(float((np.arange(k) * p).sum()), 4)
            answer["legend"] = {str(i): c for i, c in enumerate(question["crit"])}
            answer["probabilities"] = {str(i): round(float(v), 4) for i, v in enumerate(p)}
            answer["confidence"] = round(confidence_from_probs(p, k), 4)
        else:
            answer["noul"] = round(float(p[1]), 4)
        answers[item["qid"]] = answer

    return {"answers": answers, "input_tokens": sum(len(item["ids"]) for item in items)}


def main():
    session = ort.InferenceSession(str(MODEL_DIR / "laya_model.onnx"),
                                   providers=["CPUExecutionProvider"])
    cases = json.loads(FIXTURE.read_text())
    for case in cases:
        case.pop("response", None)
        case["expected"] = expected_answers(session, case["state"], case["questions"])
    FIXTURE.write_text(json.dumps(cases, indent=2, ensure_ascii=False) + "\n")
    digest = hashlib.sha256(FIXTURE.read_bytes()).hexdigest()
    print("wrote %s (%d cases, sha256 %s)" % (FIXTURE, len(cases), digest))
    return 0


if __name__ == "__main__":
    sys.exit(main())
