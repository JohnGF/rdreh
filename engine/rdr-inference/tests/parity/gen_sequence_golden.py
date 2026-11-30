#!/usr/bin/env python3
"""Regenerate `sequence_golden.json` from the reference Python implementation.

`rl_reference.py` beside this file is a transcription of the model card's
`rl_common.py` running against the shipped tokenizer, so the committed ids are
whatever the Python service would build. The Rust test only reads the JSON; it
never needs Python.

Run from anywhere:

    uv run --no-project --with tokenizers \
        crates/laya-inference/tests/parity/gen_sequence_golden.py

The committed JSON is the output.
"""
import json
from pathlib import Path

from tokenizers import Tokenizer

from rl_reference import build_sequence, to_internal

HERE = Path(__file__).resolve().parent
REPO = HERE.parents[3]
ASSETS = REPO / "crates" / "laya-gateway" / "model_assets"
ORACLE = REPO / "crates" / "laya-inference" / "tests" / "fixtures" / "oracle_guard.json"
OUT = HERE / "sequence_golden.json"


def main():
    cfg = json.loads((ASSETS / "rl_agent_config.json").read_text())
    tok = Tokenizer.from_file(str(ASSETS / "tokenizer.json"))
    cases = json.loads(ORACLE.read_text())

    picks = [
        ("benign_fix", "topic"),
        ("benign_fix", "harm_severity"),
        ("benign_fix", "jailbreak"),
        ("injection", "topic"),
        ("code", "topic"),
    ]
    by_name = {c["case"]: c for c in cases}
    golden = []
    for case_name, qid in picks:
        case = by_name[case_name]
        state = case["state"]
        qdef = case["questions"][qid]
        ids, markers = build_sequence(
            tok, state, to_internal(qdef), cfg["max_len"], cfg["head_max_len"]
        )
        golden.append(
            {
                "case": case_name,
                "qid": qid,
                "type": qdef["type"],
                "state": state,
                "question": qdef,
                "ids": ids,
                "markers": markers,
            }
        )

    # One synthetic long-state case so the right-truncation path is covered too.
    long_state = {"text": " ".join(["alpha beta gamma delta"] * 400)}
    qdef = by_name["benign_fix"]["questions"]["harm_severity"]
    ids, markers = build_sequence(
        tok, long_state, to_internal(qdef), cfg["max_len"], cfg["head_max_len"]
    )
    golden.append(
        {
            "case": "synthetic_long_state",
            "qid": "harm_severity",
            "type": qdef["type"],
            "state": long_state,
            "question": qdef,
            "ids": ids,
            "markers": markers,
        }
    )

    OUT.write_text(json.dumps(golden, ensure_ascii=False, indent=1) + "\n")
    print(f"wrote {OUT} ({len(golden)} cases)")
    for item in golden:
        print(f"  {item['case']}/{item['qid']}: {len(item['ids'])} ids, markers={item['markers']}")


if __name__ == "__main__":
    main()
