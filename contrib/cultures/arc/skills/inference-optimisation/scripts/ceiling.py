#!/usr/bin/env python3
"""Theoretical ceilings for decode / prefill / KV from a small JSON of measured hardware and model sizes.

  python3 ceiling.py model.json

Example model.json (Ornith-1.5-35B-A3B EXL3 4bpw on an Arc B390 iGPU; sizes in GB from the checkpoint):
{
  "bandwidth_gbs": 115, "peak_tflops": 36, "mfu": 0.5,
  "dense_gb": 0.758, "experts_gb": 16.26, "top_k": 8, "n_experts": 256, "lm_head_gb": 0.382,
  "active_params_b": 2.43, "attn_layers": 10, "attn_heads": 16, "head_dim": 256,
  "kv_bytes_per_token": 10240, "draft_layer_gb": 0.03, "draft_head_gb": 0.05,
  "spec": [{"drafts": 0, "accept": 1.0}, {"drafts": 1, "accept": 1.85}, {"drafts": 2, "accept": 2.5}],
  "contexts": [4096, 32768, 131072, 262144], "concurrency": [1, 4]
}
Dense models: set experts_gb to 0. Hybrids: recurrent_state_gb, one stream's state. draft_head_gb is the draft LM head as read per draft step (prune it!).
Attention that reads only part of the context (sparse, or a sliding window): attn_rows, the most tokens one row reads, or attn_groups with
rows_per_group. Leave them out when it reads all of it. The search for those tokens is not counted, so the true ceiling lies lower.
"""
import json, sys


def rows_limit(m):
    """The most tokens of context one row's attention reads; no limit when the model reads all of it."""
    if "attn_rows" in m and "attn_groups" in m:
        sys.exit("ceiling.py: give attn_rows or attn_groups, not both")
    if "attn_groups" in m:
        if "rows_per_group" not in m:
            sys.exit("ceiling.py: attn_groups needs rows_per_group")
        rows = m["attn_groups"] * m["rows_per_group"]
    else:
        rows = m.get("attn_rows", float("inf"))
    if rows <= 0:
        sys.exit("ceiling.py: the attention must read at least one row")
    return rows


def decode_ceiling(m, drafts, accept, ctx=0, n=1):
    ctx = min(ctx, rows_limit(m))
    union = 1 - (1 - m["top_k"] / m["n_experts"]) ** ((drafts + 1) * n) if m.get("experts_gb") else 0
    verify = m["dense_gb"] + m["lm_head_gb"] + m.get("experts_gb", 0) * union
    verify += n * m.get("kv_bytes_per_token", 0) * ctx / 1e9 * (drafts + 1 if m.get("kv_per_verify_row") else 1)
    verify += 2 * n * m.get("recurrent_state_gb", 0)  # state of hybrids: read and written for each stream
    draft = drafts * (m.get("draft_layer_gb", 0) + m.get("draft_head_gb", m["lm_head_gb"]))
    by_bytes = (verify + draft) / m["bandwidth_gbs"]  # weights are read once a step
    # The sums are done for every row, drafted ones too: from some n on they are the floor, not the bytes.
    flops = n * (drafts + 1) * (2 * m.get("active_params_b", 0) * 1e9 + 4 * m.get("attn_layers", 0) * m.get("attn_heads", 0) * m.get("head_dim", 0) * ctx)
    by_flops = flops / (m["mfu"] * m["peak_tflops"] * 1e12)
    return accept * n / max(by_bytes, by_flops)  # tok/s of all n streams together


def prefill_ceiling(m, L):
    linear = 2 * m["active_params_b"] * 1e9
    rows = rows_limit(m)
    mean = L / 2 if L <= rows else rows - rows * rows / (2 * L)  # a prompt's row reads all before it, up to the limit
    attn = 4 * m.get("attn_layers", 0) * m.get("attn_heads", 0) * m.get("head_dim", 0) * mean
    return m["mfu"] * m["peak_tflops"] * 1e12 / (linear + attn + m.get("extra_flops_per_token", 0))


def main(path):
    m = json.load(open(path))
    rows_limit(m)
    print(f"bandwidth {m['bandwidth_gbs']} GB/s, peak {m['peak_tflops']} TFLOPS, MFU {m['mfu']}")
    for n in m.get("concurrency", [1]):
        print(f"\nDecode ceiling, concurrency {n} (aggregate tok/s):")
        print("  drafts accept" + "".join(f"{c // 1024:>8}K" for c in m.get("contexts", [0])))
        for s in m.get("spec", [{"drafts": 0, "accept": 1.0}]):
            row = "".join(f"{decode_ceiling(m, s['drafts'], s['accept'], c, n):9.0f}" for c in m.get("contexts", [0]))
            print(f"  {s['drafts']:>6} {s['accept']:>6}{row}")
    print("\nPrefill ceiling (tok/s, practical):")
    for L in m.get("contexts", [4096]):
        print(f"  {L // 1024:>4}K {prefill_ceiling(m, L):8.0f}")
    if m.get("kv_bytes_per_token"):
        print("\nKV: {:.2f} GB per 256K-token stream".format(m["kv_bytes_per_token"] * 262144 / 1e9))


if __name__ == "__main__":
    if sys.argv[1:] and sys.argv[1] in ("-h", "--help"):
        print(__doc__.strip())
    elif len(sys.argv) == 2:
        main(sys.argv[1])
    else:
        sys.exit(__doc__.strip())
