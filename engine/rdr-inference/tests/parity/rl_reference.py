"""Reference Python implementation of Laya's sequence building and decoding.

Transcribed from the model card shipped with the checkpoint
(`convaiinnovations/laya @ 7b928d828b7b0e022f929d9bd2e44165aa270148`):

  * ``rl_common.py`` (sha256 ``8d83611d...e23e``): ``serialize_state``,
    ``render_options``, ``build_sequence``, ``temp_bucket``,
    ``confidence_from_probs``.
  * ``rl_agent_api.py``: the public-question mapping and per-question decoding
    used by ``RLAgent.system_one``.

Only the tokenizer is supplied by the caller, so this module has no heavyweight
dependencies and both golden generators use the same code path.

This is a golden generator helper. Nothing here runs at test or run time; the
Rust crate never shells out to Python.
"""
import json
import math

MASK = "[MASK]"


def serialize_state(state):
    if isinstance(state, str):
        return state
    return json.dumps(state, ensure_ascii=False)


def render_options(q):
    """Option texts in label-index order. Noul is always [false, true]."""
    t, crit = q["t"], q.get("crit")
    if t == "choice":
        return [k if not v else "%s: %s" % (k, v) for k, v in crit.items()]
    if t == "score":
        return ["level %d: %s" % (i, c) for i, c in enumerate(crit)]
    crit = crit or {}
    return ["false: " + (crit.get("false") or "no, the statement does not hold"),
            "true: " + (crit.get("true") or "yes, the statement holds")]


def to_internal(question):
    """Public question shape (`type`/`instructions`/`criteria`) -> model shape."""
    t = question["type"]
    crit = question.get("criteria")
    if t == "choice" and isinstance(crit, list):
        crit = {c: None for c in crit}
    instructions = question["instructions"]
    return {
        "t": t,
        "ins": instructions if isinstance(instructions, str) else json.dumps(instructions),
        "crit": crit,
    }


def build_sequence(tok, state, q, max_len, head_max_len):
    """`[CLS] <type> instructions [SEP] [MASK] opt0 ... [SEP] state [SEP]`.

    Returns the token ids and the marker positions of the per-option ``[MASK]``
    tokens, exactly like ``rl_common.build_sequence`` with ``truncate_left``
    left at its default.
    """
    mask_id = tok.token_to_id(MASK)
    sep_id = tok.token_to_id("[SEP]")
    opts = render_options(q)
    instructions = str(q["ins"]).replace(MASK, " ")
    head_ids = tok.encode("%s question: %s" % (q["t"], instructions), add_special_tokens=False).ids
    opt_ids = [[mask_id] + tok.encode(" " + opt.replace(MASK, " "), add_special_tokens=False).ids[:48]
               for opt in opts]
    opt_budget = head_max_len - sum(len(o) for o in opt_ids)
    if opt_budget < 16:
        per = max(4, (head_max_len - 16) // len(opt_ids))
        opt_ids = [o[:per] for o in opt_ids]
        opt_budget = head_max_len - sum(len(o) for o in opt_ids)
    head_ids = head_ids[:max(8, opt_budget)]

    ids = [tok.token_to_id("[CLS]")] + head_ids + [sep_id]
    markers = []
    for opt in opt_ids:
        markers.append(len(ids))
        ids.extend(opt)
    ids.append(sep_id)

    room = max(0, max_len - len(ids) - 1)
    state_ids = tok.encode(serialize_state(state).replace(MASK, " "), add_special_tokens=False).ids
    ids.extend(state_ids[:room])
    ids.append(sep_id)

    ids = ids[:max_len]
    return ids, [marker for marker in markers if marker < max_len]


def temp_bucket(qtype, k):
    size = "2" if k <= 2 else "3-5" if k <= 5 else "6-10" if k <= 10 else "11+"
    name = {0: "choice", 1: "score", 2: "noul"}[int(qtype)]
    return "%s:%s" % (name, size)


def confidence_from_probs(p, k):
    """Jev-style confidence: 1 - normalized entropy of the answer distribution."""
    if k < 2:
        return 1.0
    ent = 0.0
    for value in p[:k]:
        ent -= value * math.log(min(max(value, 1e-12), 1.0))
    return float(1 - ent / math.log(k))
