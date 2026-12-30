#!/usr/bin/env python3
"""Summarise the decision-model log by configured model, reported build and question.

Usage: scripts/decide-log.py [path]  (default ~/.odla/compactions.jsonl)

Each judged line names the configured model and, where the provider reported
one, the build (`built`) beside the answers. Thresholds in odla are probed
per build and do not carry to another, so this is the re-probe view: which
build said what, and how its probabilities spread. A yes/no answer counts
as the probability of yes; a score as its place; a choice as the probability
of the chosen option where given, else its confidence. Buckets are tenths
from 0 to 1 (the last holds 1 itself).
"""
import json, os, sys
from collections import defaultdict

def value(answer):
    if isinstance(answer, (int, float)):
        return float(answer)
    if isinstance(answer, dict):
        if isinstance(answer.get("score"), (int, float)):
            return float(answer["score"])
        probs = answer.get("probabilities")
        if isinstance(probs, dict) and answer.get("choice") in probs:
            return float(probs[answer["choice"]])
        if isinstance(answer.get("confidence"), (int, float)):
            return float(answer["confidence"])
    return None

def main():
    path = sys.argv[1] if len(sys.argv) > 1 else os.path.expanduser("~/.odla/compactions.jsonl")
    groups = defaultdict(list)
    errors = defaultdict(int)
    try:
        lines = open(path)
    except OSError as error:
        print(f"{path}: {error}", file=sys.stderr)
        return 1
    for line in lines:
        try:
            entry = json.loads(line)
        except ValueError:
            continue
        if entry.get("event") not in ("judged", "continuation_judged"):
            continue
        key = (entry.get("model") or "?", entry.get("built") or "(not reported)")
        if "error" in entry:
            errors[key] += 1
            continue
        for name, answer in (entry.get("answers") or {}).items():
            number = value(answer)
            if number is not None:
                groups[key + (name,)].append(number)
    for (model, built, name), numbers in sorted(groups.items()):
        buckets = [0] * 10
        for number in numbers:
            buckets[min(int(number * 10), 9)] += 1
        mean = sum(numbers) / len(numbers)
        print(f"{model}  {built}  {name}: n={len(numbers)} mean={mean:.2f} buckets={buckets}")
    for (model, built), count in sorted(errors.items()):
        print(f"{model}  {built}: {count} errors")
    return 0

if __name__ == "__main__":
    sys.exit(main())
