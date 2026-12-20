#!/usr/bin/env python3
"""Regenerate the `BUILTIN_MODELS` table in `src/models.rs` from models.dev.

    curl -o /tmp/models.json https://models.dev/api.json
    python3 scripts/gen-models.py /tmp/models.json

Committed so the next refresh is one command rather than archaeology --
the previous table was generated once, by hand, and the method was lost.

Two rules this script exists to enforce:

1. UNION, never replace. Upstream filtered to tool-calling chat models
   does not contain every id nanopi already ships (mimo-v2-flash,
   qwq-32b, gpt-5.2-chat-latest and ~20 others are absent or lack a
   `tool_call` flag). A straight replacement silently drops live models
   and breaks the tests that pin specific ids. Existing entries are
   always kept; upstream only adds, and corrects windows.

2. Longest-id-first ordering. `lookup` is a linear scan using
   `starts_with`, so first-match-wins equals longest-prefix-wins ONLY
   while the slice stays sorted by descending id length. With `gpt-5`
   ahead of `gpt-5.4`, every `gpt-5.4` session would silently report
   `gpt-5`'s window. `longer_ids_win_over_shorter_prefixes` asserts this
   over the whole slice.
"""

import json
import re
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
MODELS_RS = ROOT / "src" / "models.rs"

# nanopi vendor id -> models.dev provider ids. nanopi's `qwen` is served
# by upstream's `alibaba*` providers; `fallback` deliberately has no
# catalogue (asserted by `every_shipped_vendor_has_models`).
VENDORS = {
    "anthropic": ["anthropic"],
    "openai": ["openai"],
    "deepseek": ["deepseek"],
    "minimax": ["minimax", "minimax-cn"],
    "qwen": ["alibaba", "alibaba-cn"],
    "xiaomi": ["xiaomi"],
    "zai": ["zai"],
}

# Some providers re-list OTHER vendors' models (Alibaba's DashScope
# serves deepseek-*, kimi-*, and aggregator-namespaced ids such as
# `siliconflow/deepseek-v3.2`). Importing those would attribute them to
# the wrong vendor, and `model_vendor` must agree with
# `vendor::pick_vendor`'s own prefix sniff or `validate_model` starts
# reporting bogus cross-vendor errors. Worse, a longer foreign id sorts
# AHEAD of a shorter native one -- `deepseek-v4-flash-0731` would shadow
# `deepseek-v4-flash` and hand a DeepSeek user vendor `qwen`.
#
# So each vendor may only contribute ids from its own families, matching
# the prefixes `pick_vendor` already recognises.
OWN_PREFIXES = {
    "anthropic": ("claude-",),
    "openai": ("gpt-", "o1", "o3", "o4", "chatgpt-", "codex-"),
    "deepseek": ("deepseek",),
    "minimax": ("minimax",),
    "qwen": ("qwen", "qwq-"),
    "xiaomi": ("mimo",),
    "zai": ("glm-",),
}


def is_own_model(vendor, model_id):
    if "/" in model_id:
        # Aggregator-namespaced (`siliconflow/deepseek-r1-0528`): not an
        # id anyone passes as --model to the vendor's own endpoint.
        return False
    low = model_id.lower()
    return any(low.startswith(p) for p in OWN_PREFIXES[vendor])

# Hand-curated entries models.dev does not list (TeleAI / China Telecom
# Xing MaaS). Seeded into the merge so a refresh can never drop them even
# if someone deletes the generated rows. Source: the product pages
# www.teleai.com.cn/product/{Xing4-1-Preview,Xing4_29B,Xing4_29B_Intent}.
# `teleai` has no Vendor impl and no OWN_PREFIXES: it only feeds
# `model_vendor`, and no prefix sniff in `vendor::pick_vendor` claims `xing`.
MANUAL = {
    "xing4.1-preview": ("teleai", 1_000_000),
    "xing4.0-29b-a4b": ("teleai", 512_000),
    "xing4.0-29b-intent": ("teleai", 256_000),
    # Tencent TokenHub: worker runs confirmed tool calling (metadata TOOLS).
    "hy4-flash": ("tencent", 1_024_000),
}

# Reference list prices, USD per million tokens: (input, output). Source: vendor
# pricing pages / OpenRouter, fetched 2026-12-16; CNY rows (Qwen official) are
# converted at the fixed rate 7.2 CNY/USD and rounded to 4 decimals. Models
# without a published price are absent (the router falls back to `cost`).
# Written into `price_in`/`price_out` of each entry on regeneration.
# hy4-flash, deepseek-v4.1-flash-1214: modelbank.ai (vendor official API price), fetched 2026-12-20
PRICES = {
    "MiniMax-M2.5": (0.3, 1.2),
    "MiniMax-M2.7": (0.6, 1.8),
    "MiniMax-M3": (0.3, 1.2),
    "MiniMax-M3.1-Flash": (0.15, 0.6),
    "claude-fable-5": (10.0, 50.0),
    "claude-fable-5-1": (10.0, 50.0),
    "claude-haiku-4-5": (1.0, 5.0),
    "claude-haiku-4-5-20251001": (1.0, 5.0),
    "claude-haiku-5-5": (0.1, 0.5),
    "claude-opus-4-5": (5.0, 25.0),
    "claude-opus-4-5-20251101": (5.0, 25.0),
    "claude-opus-4-6": (5.0, 25.0),
    "claude-opus-4-7": (5.0, 25.0),
    "claude-opus-4-8": (5.0, 25.0),
    "claude-opus-5": (5.0, 25.0),
    "claude-opus-5-5": (4.0, 20.0),
    "claude-sonnet-4-5": (3.0, 15.0),
    "claude-sonnet-4-5-20250929": (3.0, 15.0),
    "claude-sonnet-4-6": (3.0, 15.0),
    "claude-sonnet-5": (2.0, 10.0),
    "claude-sonnet-5-5": (2.0, 10.0),
    "deepseek-flash": (0.3, 1.2),
    "deepseek-v4-flash": (0.3, 1.2),
    "deepseek-v4-flash-vision-exp": (0.3, 1.2),
    "deepseek-v4-pro": (1.32, 3.96),
    "deepseek-v4.1-flash-1214": (0.034, 0.60),
    "glm-4.5": (0.6, 2.2),
    "glm-4.5-air": (0.2, 1.1),
    "glm-4.5-flash": (0.0, 0.0),
    "glm-4.5v": (0.6, 1.8),
    "glm-4.6": (0.6, 2.2),
    "glm-4.6v": (0.3, 0.9),
    "glm-4.6v-flash": (0.0, 0.0),
    "glm-4.7": (0.6, 2.2),
    "glm-4.7-flash": (0.0, 0.0),
    "glm-4.7-flashx": (0.07, 0.4),
    "glm-5": (1.0, 3.2),
    "glm-5-turbo": (1.2, 4.0),
    "glm-5.1": (1.4, 4.4),
    "glm-5.2": (1.4, 4.4),
    "glm-5.3": (1.4, 4.4),
    "glm-5.3-flash": (0.15, 0.5),
    "glm-5.3-flashx": (0.37, 1.25),
    "glm-5.4": (1.4, 4.4),
    "glm-5v-turbo": (1.2, 4.0),
    "gpt-4.1": (2.0, 8.0),
    "gpt-4.1-mini": (0.4, 1.6),
    "gpt-4.1-nano": (0.1, 0.4),
    "gpt-4o": (2.5, 10.0),
    "gpt-4o-2024-05-13": (5.0, 15.0),
    "gpt-4o-2024-08-06": (2.5, 10.0),
    "gpt-4o-2024-11-20": (2.5, 10.0),
    "gpt-4o-mini": (0.15, 0.6),
    "gpt-5": (1.25, 10.0),
    "gpt-5-mini": (0.25, 2.0),
    "gpt-5-nano": (0.05, 0.4),
    "gpt-5.1": (1.25, 10.0),
    "gpt-5.2": (1.75, 14.0),
    "gpt-5.2-chat-latest": (1.75, 14.0),
    "gpt-5.2-pro": (21.0, 168.0),
    "gpt-5.3-codex": (1.75, 14.0),
    "gpt-5.4": (2.5, 15.0),
    "gpt-5.4-mini": (0.75, 4.5),
    "gpt-5.4-nano": (0.2, 1.25),
    "gpt-5.4-pro": (30.0, 180.0),
    "gpt-5.5": (5.0, 30.0),
    "gpt-5.5-pro": (30.0, 180.0),
    "gpt-5.6-luna": (0.2, 1.2),
    "gpt-5.6-sol": (5.0, 30.0),
    "gpt-5.6-terra": (2.0, 12.0),
    "gpt-6-astra": (10.0, 50.0),
    "gpt-6-luna": (0.1, 0.5),
    "gpt-6-sol": (2.0, 10.0),
    "gpt-6.1-sol": (2.0, 10.0),
    "gpt-6.1-terra": (1.0, 5.0),
    "hy4-flash": (0.07, 0.28),
    "mimo-v2.6-flash": (0.14, 0.28),
    "mimo-v2.6-pro": (0.435, 0.87),
    "mimo-v2.6-pro-ultraspeed": (4.35, 8.7),
    "qwen-deep-research": (7.5, 22.6389),
    "qwen-doc-turbo": (0.0833, 0.1389),
    "qwen-flash": (0.0208, 0.2083),
    "qwen-long": (0.0694, 0.2778),
    "qwen-max": (0.3333, 1.3333),
    "qwen-plus": (0.1111, 0.2778),
    "qwen-plus-character": (0.1111, 0.2778),
    "qwen-plus-character-ja": (0.5097, 1.4271),
    "qwen2-5-72b-instruct": (0.36, 0.4),
    "qwen2-5-coder-32b-instruct": (0.66, 1.0),
    "qwen2-5-vl-72b-instruct": (0.8, 1.0),
    "qwen3-14b": (0.12, 0.24),
    "qwen3-235b-a22b": (0.09, 0.55),
    "qwen3-32b": (0.08, 0.28),
    "qwen3-coder-30b-a3b-instruct": (0.15, 0.6),
    "qwen3-coder-480b-a35b-instruct": (0.3, 1.0),
    "qwen3-coder-flash": (0.1389, 0.5556),
    "qwen3-next-80b-a3b-instruct": (0.09, 1.1),
    "qwen3-omni-flash": (0.25, 0.9583),
    "qwen3-omni-flash-realtime": (0.3056, 1.1528),
    "qwen3-vl-235b-a22b": (0.2, 0.88),
    "qwen3-vl-30b-a3b": (0.15, 0.6),
    "qwen3-vl-plus": (0.1389, 1.3889),
    "qwen3.5-122b-a10b": (0.1111, 0.8889),
    "qwen3.5-27b": (0.0833, 0.6667),
    "qwen3.5-35b-a3b": (0.0556, 0.4444),
    "qwen3.5-397b-a17b": (0.1667, 1.0),
    "qwen3.5-flash": (0.0278, 0.2778),
    "qwen3.5-plus": (0.1111, 0.6667),
    "qwen3.6-27b": (0.4167, 2.5),
    "qwen3.6-35b-a3b": (0.25, 1.5),
    "qwen3.6-flash": (0.1667, 1.0),
    "qwen3.6-plus": (0.2778, 1.6667),
    "qwen3.7-flash": (0.0278, 0.1111),
    "qwen3.7-max": (1.6667, 5.0),
    "qwen3.7-plus": (0.2778, 1.1111),
    "qwen3.8-flash": (0.1111, 0.375),
    "qwen3.8-max": (1.6667, 5.0),
    "qwen3.8-omni-flash": (0.1111, 0.375),
}

# Cached-input (cache hit) list price, USD per million tokens. Written into
# `price_cache_in`; models absent here carry none (cached input is then
# charged at the full input price).
# cache price: modelbank.ai, fetched 2026-12-20
CACHE_PRICES = {
    "hy4-flash": 0.003,
    "deepseek-v4.1-flash-1214": 0.0165,
}

BEGIN = "// BEGIN GENERATED MODELS"
END = "// END GENERATED MODELS"


def is_chat_model(m):
    """Usable to serve a coding-agent turn.

    Excludes image/audio/embedding endpoints (gpt-image-2,
    qwen3-asr-flash, ...): they cannot serve a turn, so listing them
    only pollutes the /model picker.
    """
    out = (m.get("modalities") or {}).get("output") or []
    return "text" in out and bool(m.get("tool_call"))


def parse_existing(src):
    """Every entry currently in the table, as {id: (vendor, window)}."""
    pat = re.compile(
        r'ModelInfo\s*\{\s*id:\s*"([^"]+)",\s*vendor:\s*"([^"]+)",'
        r'\s*context_window:\s*(\d+)',
    )
    return {m[0]: (m[1], int(m[2])) for m in pat.findall(src)}


def main():
    if len(sys.argv) != 2:
        sys.exit(f"usage: {sys.argv[0]} <path to models.dev api.json>")
    upstream = json.loads(Path(sys.argv[1]).read_text())
    src = MODELS_RS.read_text()

    existing = parse_existing(src)
    if not existing:
        sys.exit("refusing to run: parsed 0 existing entries (regex drifted?)")

    # Upstream, keyed case-insensitively so a casing difference between
    # the catalogue and models.dev is a match, not a duplicate.
    up = {}
    for vendor, providers in VENDORS.items():
        for pid in providers:
            for mid, m in (upstream.get(pid, {}).get("models") or {}).items():
                ctx = (m.get("limit") or {}).get("context")
                if not ctx or not is_chat_model(m):
                    continue
                if not is_own_model(vendor, mid):
                    continue
                up.setdefault(mid.lower(), (mid, vendor, int(ctx)))

    merged = {}
    for mid, (vendor, window) in {**MANUAL, **existing}.items():
        merged[mid] = (vendor, window)

    added, corrected = [], []
    for low, (mid, vendor, ctx) in up.items():
        hit = next((k for k in merged if k.lower() == low), None)
        if hit is None:
            merged[mid] = (vendor, ctx)
            added.append((mid, vendor, ctx))
        elif merged[hit][1] != ctx:
            # Upstream is authoritative for a model it knows. The one
            # that matters: claude-sonnet-4-5 was recorded as 1M but is
            # 200k, so auto-compaction fired far too late.
            corrected.append((hit, merged[hit][1], ctx))
            merged[hit] = (merged[hit][0], ctx)

    # Longest id first; ties broken by id so the output is stable
    # across runs and the diff stays reviewable.
    rows = sorted(merged.items(), key=lambda kv: (-len(kv[0]), kv[0]))

    # Preserve hand-curated metadata when regenerating context windows.
    # The expression is a bare const (`BULK`) or `Tags { price_in: ..,
    # price_out: .., ..BULK }`; keep the base const and re-apply PRICES.
    metadata = {
        mid: re.sub(r"^Tags\s*\{[^}]*\.\.(\w[\w:]*)\s*\}$", r"\1", expr.strip())
        for mid, expr in re.findall(
            r'ModelInfo\s*\{\s*id:\s*"([^"]+)"[^}]*?metadata:\s*(.+?),\n\s*\}', src, re.S
        )
    }
    body = [BEGIN]
    for mid, (vendor, window) in rows:
        base = metadata.get(mid, "Tags::EMPTY")
        if mid in PRICES:
            pin, pout = PRICES[mid]
            cache = f" price_cache_in: Some({CACHE_PRICES[mid]!r})," if mid in CACHE_PRICES else ""
            base = f"Tags {{ price_in: Some({pin!r}), price_out: Some({pout!r}),{cache} ..{base} }}"
        body.append("    ModelInfo {")
        body.append(f'        id: "{mid}",')
        body.append(f'        vendor: "{vendor}",')
        body.append(f"        context_window: {window},")
        body.append(f"        metadata: {base},")
        body.append("    },")
    body.append(f"    {END}")

    start, stop = src.index(BEGIN), src.index(END) + len(END)
    MODELS_RS.write_text(src[:start] + "\n".join(body).lstrip() + src[stop:])

    print(f"total {len(rows)} (was {len(existing)})")
    print(f"added {len(added)}:")
    for mid, vendor, ctx in sorted(added, key=lambda r: r[0]):
        print(f"  + {mid:42} {vendor:10} {ctx:,}")
    print(f"corrected {len(corrected)}:")
    for mid, old, new in sorted(corrected):
        print(f"  ~ {mid:42} {old:,} -> {new:,}")


if __name__ == "__main__":
    main()
