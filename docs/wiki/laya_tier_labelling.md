# Tier Labelling

`laya-classify --label` and `--label-report` score routing against labels you
give by hand. Use them to decide between `LAYA_TIER_MODE=rules` and the classifier.

`--replay` measures agreement with the classifier, which cannot show who is right.
On the first shadow log (421 turns, 2026-10-24 to 2026-11-06), always answering
`free` agreed with the classifier on 85% of turns and the rules on 79%.

## Use

```
laya-classify --label ~/.local/state/laya/tier_shadow.jsonl
laya-classify --label-report ~/.local/state/laya/tier_shadow.jsonl
```

For each prompt, pick the cheapest tier that would do the turn well, or skip it if
the prompt alone is not enough to judge. Answers save immediately, so you can quit
and resume. `u` goes back to change an answer from the current session.

## What gets asked

The candidates are the classifier (its logged pick), the current rules (replayed)
and always-free.

- Repeated prompts are asked once, using the latest logged turn.
- Empty prompts are dropped.
- A prompt where the classifier and the rules both say `free` is not asked, because
  all three candidates would score the same.

The screen shows only the prompt, in an order taken from its hash, so neither the
picks nor the matched rule can influence the label. Control characters are replaced
so that logged escape sequences cannot affect the terminal.

## Reading the report

- **right / under / over:** matches the label, cheaper than the label, or dearer.
  Under-routing is the costly mistake, and `brain->free` is the worst case.
- **Head to head:** counts the turns only one of a pair got right. `p` is an exact
  two-sided sign test on those counts.

## Limits

- "right" covers contested prompts only, so it is not overall accuracy.
- The labels come from one person, judging from the logged prompt: the first 1000
  characters and no conversation context.
- Free-with-escalation is not scored, because the log records no failure signal.
- Tuning the rules against these same labels makes their score look better than it
  will on new traffic. Hold out fresh shadow turns for the final comparison.
- After a rules edit, new contested prompts can appear. `--label` asks only those.

## Files and options

| Item | Value |
| :--- | :--- |
| Code | `apps/laya-classify/src/label.rs` |
| Input | The shadow log, see `LAYA_TIER_SHADOW_LOG` in `apps/laya-proxy/src/tier.rs` |
| Labels | `~/.local/state/laya/tier_labels.jsonl`, or `--labels FILE` |
| Rules | `--rules FILE`, else `LAYA_RULES_FILE` or `~/.config/laya/rules.toml`, else built-in |

The label file has mode 0600 and holds a 64-bit FNV-1a hash of each prompt, never the
text. The last label for a prompt wins. These commands never load the model.
