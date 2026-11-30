#!/usr/bin/env python3
"""Emit the Python routing decisions that the Rust policy port must reproduce.

Read-only against the Python reference: imports `laya.router.Router` and `laya.lang.analyse`
from LAYA_PY_REF (default `~/.local/share/laya`), routes a fixed corpus, and writes the result
to `tests/parity/policy_cases.json`.

Run with uv:

    uv run --no-project python tests/parity/gen_policy_cases.py

Regenerate after changing the Python reference or the corpus. The fixture is checked in so the
Rust test suite does not need Python or any model weights at test time.
"""

import json
import os
import sys
from pathlib import Path

HERE = Path(__file__).resolve().parent
OUT = HERE / "policy_cases.json"
REF = Path(os.environ.get("LAYA_PY_REF", Path.home() / ".local" / "share" / "laya"))


def load_reference():
    if not (REF / "laya" / "router.py").is_file():
        raise SystemExit(
            "Python reference not found at %s; set LAYA_PY_REF to the directory holding laya/"
            % REF
        )
    sys.path.insert(0, str(REF))
    from laya.lang import analyse  # noqa: E402
    from laya.router import Router  # noqa: E402

    return Router, analyse


ENGLISH_LONG = " ".join(
    [
        "Please review the attached report and summarise the findings for the team.",
        "The customer says the export finished but the totals look wrong.",
        "We should check the billing job before the next release window.",
    ]
)

HINDI = "यह अनुरोध हिंदी में लिखा गया है और इसे जल्दी पूरा करना है।"
KOREAN = "이 요청은 한국어로 작성되었습니다. 가능한 한 빨리 처리해 주세요."
ARABIC = "هذا الطلب مكتوب باللغة العربية ونحتاج إلى معالجته بسرعة."
RUSSIAN = "Этот запрос написан на русском языке, и его нужно обработать быстро."
CHINESE = "这个请求是用中文写的，我们需要尽快处理。"
JAPANESE = "このリクエストは日本語で書かれています。早めに対応してください。"
GREEK = "Αυτό το αίτημα είναι γραμμένο στα ελληνικά και πρέπει να διεκπεραιωθεί γρήγορα."
THAI = "คำขอนี้เขียนเป็นภาษาไทยและต้องดำเนินการโดยเร็ว"
BENGALI = "এই অনুরোধটি বাংলায় লেখা হয়েছে এবং দ্রুত সম্পন্ন করা প্রয়োজন।"

GERMAN = "Der Kunde kann sich nicht anmelden und braucht dringend Hilfe beim Zugang."
FRENCH = "Le client ne peut pas se connecter et demande de l'aide pour son compte."
SPANISH = "El cliente no puede iniciar sesión y necesita ayuda con su cuenta."
PORTUGUESE = "O cliente não consegue entrar na conta e precisa de ajuda com a fatura."
ITALIAN = "Il cliente non riesce ad accedere e ha bisogno di aiuto con la fattura."
TURKISH = "Müşteri hesabına giriş yapamıyor ve fatura için yardım istiyor."
VIETNAMESE = "Khách hàng không thể đăng nhập và cần hỗ trợ về hóa đơn."
ROMANIAN = "Clientul nu se poate conecta și are nevoie de ajutor pentru factură."

CODE = """def handler(event):
    payload = json.loads(event["body"])
    if payload.get("ok") is False:
        return {"statusCode": 500, "body": "failed"}
    return {"statusCode": 200, "body": "ok"}
"""

TRACEBACK = """Traceback (most recent call last):
  File "/srv/app/main.py", line 42, in handle
    return service.call(payload)
ValueError: missing field 'account_id'
"""

CUSTOMER_SERVICE = {
    "action": {"type": "choice", "criteria": ["refund", "reply", "escalate"]},
    "category": {"type": "choice", "criteria": ["billing", "access", "other"]},
    "churn_risk": {"type": "score", "criteria": ["low", "medium", "high"]},
    "needs_human": {"type": "choice", "criteria": ["yes", "no"]},
    "urgency": {"type": "score", "criteria": ["low", "medium", "high"]},
}

SECURITY_INCIDENTS = {
    "credential_compromise": {"type": "choice", "criteria": ["yes", "no"]},
    "disposition": {"type": "choice", "criteria": ["close", "investigate"]},
    "severity": {"type": "score", "criteria": ["low", "medium", "high"]},
    "true_positive": {"type": "choice", "criteria": ["yes", "no"]},
    "urgency": {"type": "score", "criteria": ["low", "medium", "high"]},
}

AGENT_TRACE = {
    "action": {"type": "choice", "criteria": ["ship", "review"]},
    "needs_review": {"type": "choice", "criteria": ["yes", "no"]},
    "outcome": {"type": "choice", "criteria": ["success", "failure"]},
    "risk": {"type": "score", "criteria": ["low", "medium", "high"]},
    "urgency": {"type": "score", "criteria": ["low", "medium", "high"]},
}

INVOICE = {
    "discrepancy_severity": {"type": "score", "criteria": ["none", "minor", "major"]},
    "disposition": {"type": "choice", "criteria": ["approve", "hold"]},
    "duplicate": {"type": "choice", "criteria": ["yes", "no"]},
    "matches_order": {"type": "choice", "criteria": ["yes", "no"]},
    "urgency": {"type": "score", "criteria": ["low", "medium", "high"]},
}

CASES = [
    # Plain English.
    ("english_plain", ENGLISH_LONG, {}, {}),
    ("english_short_imperative", "Cancel my order", {}, {}),
    ("english_acronyms", "Deploy the API to GCP and check the SLO for the MON service.", {}, {}),
    ("english_cafe_loanword", "We met at the café and reviewed the résumé together.", {}, {}),
    ("english_dotted_version", "Upgrade v1.2.3 to v2.0.0 on the staging cluster please.", {}, {}),
    # Code and identifiers that collide with other stopword lists.
    ("code_python", CODE, {}, {}),
    ("code_traceback", TRACEBACK, {}, {}),
    ("code_slash_compounds", "The Nav/Com and OS/2 legacy systems still run on site.", {}, {}),
    ("code_call_expression", "Check round(el, 2) and non_english before shipping.", {}, {}),
    # URLs and emails.
    ("urls_plain", "See https://github.com/convaiinnovations/laya for the weights.", {}, {}),
    ("urls_query", "Fetch https://example.com/os/2?x=1 and cache the response.", {}, {}),
    ("emails", "Contact a.silva@example.com about the invoice dispute.", {}, {}),
    # Non-Latin scripts.
    ("hindi", HINDI, {}, {}),
    ("korean", KOREAN, {}, {}),
    ("arabic", ARABIC, {}, {}),
    ("cyrillic_russian", RUSSIAN, {}, {}),
    ("chinese", CHINESE, {}, {}),
    ("japanese", JAPANESE, {}, {}),
    ("greek", GREEK, {}, {}),
    ("thai", THAI, {}, {}),
    ("bengali", BENGALI, {}, {}),
    # Mixed script.
    ("mixed_english_hindi", "Ticket note: " + HINDI, {}, {}),
    ("mixed_brand_before_chinese", "Order code ABC123 for " + CHINESE, {}, {}),
    (
        "mixed_structured_german",
        {
            "summary": "Customer cannot log in and asks for help with the account.",
            "note": GERMAN,
            "agent": "Agent replied with the standard reset link and closed the ticket.",
        },
        {},
        {},
    ),
    (
        "mixed_structured_english",
        {
            "summary": "Customer asks for a refund on the last invoice.",
            "note": "Agent confirmed the refund and sent the receipt.",
        },
        {},
        {},
    ),
    # Non-English Latin text.
    ("german", GERMAN, {}, {}),
    ("french", FRENCH, {}, {}),
    ("spanish", SPANISH, {}, {}),
    ("portuguese", PORTUGUESE, {}, {}),
    ("italian", ITALIAN, {}, {}),
    ("turkish", TURKISH, {}, {}),
    ("vietnamese", VIETNAMESE, {}, {}),
    ("romanian_shared_words", ROMANIAN, {}, {}),
    ("portuguese_short_undecided", "Quero cancelar", {}, {}),
    ("portuguese_short_diacritics", "Não consigo entrar", {}, {}),
    # Empty and letterless states.
    ("empty_string", "", {}, {}),
    ("empty_object", {}, {}, {}),
    ("empty_list", [], {}, {}),
    ("null_state", None, {}, {}),
    ("whitespace", "   \n\t  ", {}, {}),
    ("digits_only", "12345 67 890 42", {}, {}),
    # Long states: past the 4000-character detection window.
    ("long_english", (ENGLISH_LONG + " ") * 120, {}, {}),
    (
        "long_english_then_german",
        (ENGLISH_LONG + " ") * 120 + "\n" + GERMAN,
        {},
        {},
    ),
    ("long_hindi", (HINDI + " ") * 120, {}, {}),
    ("long_code", (CODE + "\n") * 60, {}, {}),
    # Typed-decision workflow shapes without the opt-in.
    ("workflow_customer_service_no_optin", ENGLISH_LONG, CUSTOMER_SERVICE, {}),
    ("workflow_security_no_optin", ENGLISH_LONG, SECURITY_INCIDENTS, {}),
    ("workflow_agent_trace_no_optin", ENGLISH_LONG, AGENT_TRACE, {}),
    ("workflow_invoice_no_optin", ENGLISH_LONG, INVOICE, {}),
    (
        "workflow_customer_service_partial",
        ENGLISH_LONG,
        {"urgency": {"type": "score", "criteria": ["low", "high"]}},
        {},
    ),
    (
        "workflow_customer_service_extra_key",
        ENGLISH_LONG,
        dict(CUSTOMER_SERVICE, note={"type": "noul"}),
        {},
    ),
    # Task opt-ins.
    (
        "workflow_customer_service_optin",
        ENGLISH_LONG,
        CUSTOMER_SERVICE,
        {"auto_task_detection": True},
    ),
    (
        "workflow_security_optin",
        RUSSIAN,
        SECURITY_INCIDENTS,
        {"auto_task_detection": True},
    ),
    ("workflow_optin_no_match", ENGLISH_LONG, {}, {"auto_task_detection": True}),
    ("task_typed_decisions_underscore", ENGLISH_LONG, {}, {"task": "typed_decisions"}),
    ("task_typed_decisions_hyphen", ENGLISH_LONG, {}, {"task": "typed-decisions"}),
    ("task_typed_alias", ENGLISH_LONG, {}, {"task": "typed"}),
    ("task_multilingual", ENGLISH_LONG, {}, {"task": "multilingual"}),
    ("task_english", HINDI, {}, {"task": "en"}),
    # Explicit model hints.
    ("model_en_alias", HINDI, {}, {"model": "en"}),
    ("model_laya_alias", HINDI, {}, {"model": "laya"}),
    ("model_ml_alias", ENGLISH_LONG, {}, {"model": "ml"}),
    ("model_multi_alias", ENGLISH_LONG, {}, {"model": "multi"}),
    ("model_typed_alias", ENGLISH_LONG, {}, {"model": "typed"}),
    ("model_typed_decisions_underscore", ENGLISH_LONG, {}, {"model": "typed_decisions"}),
    ("model_full_name", HINDI, {}, {"model": "multilingual"}),
    ("model_uppercase", HINDI, {}, {"model": "ENGLISH"}),
    ("model_whitespace", HINDI, {}, {"model": "  english  "}),
    # Explicit language hints.
    ("lang_english_region", HINDI, {}, {"lang": "en-US"}),
    ("lang_english_posix", HINDI, {}, {"lang": "en_US.UTF-8"}),
    ("lang_german", ENGLISH_LONG, {}, {"lang": "de-DE"}),
    ("lang_blank", HINDI, {}, {"lang": "   "}),
    ("lang_agnostic", HINDI, {}, {"lang": "und"}),
    ("lang_guess_german", ENGLISH_LONG, {}, {"lang_guess": "de"}),
    ("lang_guess_english", HINDI, {}, {"lang_guess": "en-GB"}),
    ("lang_guess_unusable", HINDI, {}, {"lang_guess": "zxx"}),
    # Errors the Rust port must also reject.
    ("model_unknown", ENGLISH_LONG, {}, {"model": "gpt-5"}),
    ("task_unknown", ENGLISH_LONG, {}, {"task": "sentiment"}),
]


def main():
    Router, analyse = load_reference()
    routers = {
        False: Router(),
        True: Router(auto_task_detection=True),
    }

    cases = []
    for case_id, state, questions, options in CASES:
        merged = {
            "model": None,
            "task": None,
            "lang": None,
            "lang_guess": None,
            "auto_task_detection": False,
        }
        merged.update(options)
        router = routers[bool(merged["auto_task_detection"])]

        kwargs = {
            "model": merged["model"],
            "task": merged["task"],
            "lang": merged["lang"],
            "lang_guess": merged["lang_guess"],
        }
        entry = {
            "id": case_id,
            "state": state,
            "questions": questions,
            "options": merged,
        }
        try:
            decision = router.route(state, questions, **kwargs)
        except ValueError as exc:
            entry["expected_error"] = str(exc)
        else:
            detection = analyse(state)
            entry["expected"] = {
                "model": decision.model,
                "reason": decision.reason,
                "script": detection["script"],
                "is_english": bool(detection["is_english"]),
            }
        cases.append(entry)

    payload = {
        "generated_by": "tests/parity/gen_policy_cases.py",
        # Collapse the home directory so the fixture is stable across machines.
        "python_reference": str(REF).replace(str(Path.home()), "~", 1),
        "notes": (
            "Corpus for the Rust port of laya/router.py + laya/lang.py. "
            "Regenerate with: uv run --no-project python tests/parity/gen_policy_cases.py"
        ),
        "cases": cases,
    }
    OUT.write_text(json.dumps(payload, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")
    print("wrote %d cases to %s" % (len(cases), OUT))


if __name__ == "__main__":
    main()
