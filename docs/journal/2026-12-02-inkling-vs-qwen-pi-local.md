---
status: open
opened: 2026-12-02
updated: 2026-12-02
task: AB-67
branch: task/ab-67
prs: []
---
# Inkling 2 Mini against Qwen3.8-27B q8_0 as pi-local's backend

## Goal

pi-local decodes at about 11 tok/s on the MacBook (Qwen3.8-27B q8_0, a dense
model, on llama-server b10502), and decode is about 82% of the server's busy
time (cumulative `/metrics`, quoted in the AB-67 task body). Inkling 2 Mini is a
mixture-of-experts model with 26.4B parameters, 5.4B active per token. Decide
whether pi-local should switch to it, from throughput ratios and replayed
pi-local tasks, all measured as SystemsLab experiments on `host:macmini`.

Outcome open.

## Question and predictions (written before any run)

The same text is in the SystemsLab context description,
context `01a23812-231a-70ce-d51d-eeae775f32bd`.

- P1 decode: Inkling NVFP4 tg128 is at least 3x Qwen q8_0 on b12774, and
  Inkling Q8_0 at least 2x. Refuted if Inkling NVFP4 decode is under 2x.
- P2 prefill: Inkling pp512 and pp at 30k tokens are at least 2x Qwen.
  Refuted if under 1.5x.
- P3 flash attention: for Inkling, `-fa on` gives no speedup over `-fa off`,
  because the Metal indexed-bias flash-attention kernel (llama.cpp #32808) is
  unmerged; it may fail or fall back. Refuted if `-fa on` is more than 10%
  faster at 30k.
- P4 build: Qwen on b10502 and on b12774 differ by less than the A-vs-A floor.
- P5 memory: every configuration loads within the 56 GiB wired limit with a
  64k context.
- P6 quality: no prediction. Decision rule: switch only if Inkling passes at
  least as many replays' acceptance criteria as Qwen and has no more
  unsupported handoff claims per replay.

## Inputs

All on macmini, verified inside SystemsLab jobs (experiment `ab67-convert`,
`01a23812-4707-71ea-71b5-ed7108fa7230`, and `ab67-fixup`,
`01a23827-ae32-71c0-a89f-956132f86f3b`).

| File | sha256 | Source |
| --- | --- | --- |
| `llama-b12774-bin-macos-arm64.tar.gz` | `70311c47...814d` | GitHub release b12774, digest matches; `--version` in every job: `1.1.0-dev (build 12774, commit 171527522)`, the v1.1.0 tag commit |
| `llama-b10502-bin-macos-arm64.tar.gz` | `cf7815f8...22d5` | GitHub release b10502, digest matches |
| `Qwen3.8-27B-Q8_0.gguf` | `40f5c057afaac7a11903d1f930218e563e758858f1f9af9455e06d36f86deeb7` | rsync of the MacBook's file; hashed on both machines |
| Inkling ckpt `model-00001-of-00001.safetensors` | `65e60f51aa1284d4fb022584908c315270334d991828bb774af60584523539d1` | rsync of the MacBook's copy; equals the hub's LFS oid |
| `Inkling-2-Mini-BF16.gguf` | `20b6e370aed3ade1a03db2f151caaadfaa677235c4b25e73e80589ce7cecabdf` | b12774 `convert_hf_to_gguf.py --outtype bf16` |
| `Inkling-2-Mini-Q8_0.gguf` | `2827e039242085f8bd3d100dc5a3b07190755bc4ae50f4a317f01612d23432bc` | `llama-quantize` from the BF16 GGUF |
| `Inkling-2-Mini-Q6_K.gguf` | `29bc82156cb582d639ab09c35ddc05adea13b98dd7fec2f4c21cca4f46658f3a` | same; 24 `ffn_down_exps` tensors fell back to Q8_0 (1152 columns is not a multiple of 256) |
| `Inkling-2-Mini-UD-Q4_K_XL.gguf` | `e64276656f072e9b2197a61723667cbdb71da66a716ffd966e572c21088f3cd3` | `unsloth/Inkling-2-Mini-GGUF`, equals the hub's LFS oid |

### No NVFP4 GGUF from v1.1.0's converter

The task asked for a GGUF converted at NVFP4. b12774's converter cannot keep
Inkling 2's NVFP4 weights. `conversion/inkling2.py` `dequant_model()` unpacks
the checkpoint's `nvfp4_nearest` / `amax_denominator` expert tensors to float,
so the generic ModelOpt NVFP4 repack in `conversion/base.py` never runs. The
convert log has 0 "quantization NVFP4" lines and reports `total_size = 52.2G`;
a tensor census of the output (fixup experiment, `types-*.txt`) shows 226 BF16
and 478 F32 tensors. The header still says `general.file_type` 39
(`MOSTLY_NVFP4`), so a reader that trusts the header is misled. The file was
first written as `Inkling-2-Mini-NVFP4.gguf` and renamed to
`Inkling-2-Mini-BF16.gguf`. The tech lead caught this from the file size before
any benchmark used it. b12774's `llama-quantize` has no NVFP4 output type
(`tools/quantize/quantize.cpp`), and Unsloth publishes no NVFP4 file. Unsloth's
UD-Q4_K_XL, however, stores all 40 expert tensors as NVFP4 (10.68 GiB) with
per-expert `.scale` tensors, and the rest mostly Q8_0. It therefore exercises
the Metal NVFP4 kernels (#32825) for the experts, and it is the 4-bit arm in
place of a converted NVFP4 file.

Q8_0 and Q6_K are quantized from the dequantized NVFP4 values, so they carry
no more information than the NVFP4 checkpoint.

## A-vs-A floor

Four back-to-back runs of the baseline (Qwen q8_0, b12774, `-fa on`),
script `tput-v2.sh`. The spread is (max - min) / mean.

| Experiment | pp512 | tg128 | pp 30k (server) | tg at 30k | tg at 512 |
| --- | --- | --- | --- | --- | --- |
| `01a2384c-893f-718d-3491-4a82e98be508` | 417.7 | 10.17 | 295.4 | 9.38 | 10.09 |
| `01a2384c-89b8-71e0-6eda-880d01a008f0` | 418.8 | 10.20 | 301.5 | 9.38 | 10.18 |
| `01a2384c-8a21-7153-248d-b296effda583` | 418.4 | 10.19 | 300.4 | 9.39 | 10.18 |
| `01a2384c-8a88-7165-3266-9e031dca9a83` | 418.2 | 10.19 | 298.8 | 9.39 | 10.18 |
| Spread | 0.3% | 0.3% | 2.0% | 0.1% | 0.9% |

A difference under about 1% in decode or pp512, or under about 2% in the
30k-token prefill, is inside the floor. An earlier run with the first script
(`01a23814-e5a4-718d-e454-6b2dc8ba784f`, `tput-v1.sh`) gave the same tok/s
but sampled memory wrongly and is left out.

## Throughput and memory

Eight configurations, four rounds, one run of each configuration per round in
an order rotated by three places each round (`submit-matrix.sh` logic; the
experiment names are `ab67-tput-r<round>-<config>`). Every run hashed its
model file before measuring. Values are the mean of 4 runs, with the spread
(max - min) / mean in brackets; the A-vs-A floor is above. pp512 and tg128
are from `llama-bench -p 512 -n 128 -r 3`; "pp 30k" and "tg at 30k" are the
llama-server timings for a 30,000-token prompt followed by 128 generated
tokens; "tg at 512" is the same after a 512-token prompt. Server settings:
`-ngl 999 -c 65536 -np 1 --jinja --metrics`. MTL0 memory is llama.cpp's own
breakdown at load (`common_memory_breakdown_print`): model + context (KV) +
compute buffers, MiB. RSS is the peak llama-server RSS from a 1 s sampler.

| Config | pp512 | tg128 | pp 30k | tg at 30k | tg at 512 | MTL0 MiB (model + ctx + compute) | RSS GiB |
| --- | --- | --- | --- | --- | --- | --- | --- |
| Qwen q8_0, b12774, fa on (baseline) | 418.3 (0.4%) | 10.2 (0.5%) | 302.3 (5.1%) | 9.4 (0.2%) | 10.2 (0.4%) | 30651 = 25972 + 4245 + 433 | 31.7 |
| Qwen q8_0, b10502, fa on | 387.3 (0.1%) | 9.9 (0.2%) | 247.8 (3.8%) | 8.9 (0.2%) | 9.9 (0.7%) | 31714 = 27260 + 4245 + 208 | 31.7 |
| Inkling UD-Q4_K_XL, fa on | 554.1 (0.2%) | 36.5 (0.2%) | 270.5 (0.2%) | 29.8 (2.0%) | 35.8 (0.5%) | 25301 = 16332 + 2291 + 6677 | 21.3 |
| Inkling UD-Q4_K_XL, fa off | 562.3 (0.2%) | 36.4 (0.2%) | 302.2 (0.2%) | 26.0 (0.3%) | 35.2 (0.3%) | 28314 = 16332 + 2291 + 9690 | 21.3 |
| Inkling Q6_K, fa on | 552.8 (0.2%) | 36.1 (0.1%) | 268.7 (0.6%) | 29.8 (0.2%) | 35.5 (0.2%) | 30996 = 22027 + 2291 + 6677 | 26.7 |
| Inkling Q6_K, fa off | 561.9 (0.1%) | 36.0 (0.1%) | 299.7 (1.1%) | 25.7 (0.1%) | 34.8 (0.2%) | 34009 = 22027 + 2291 + 9690 | 26.8 |
| Inkling Q8_0, fa on | 571.0 (0.3%) | 32.8 (0.2%) | 272.4 (2.0%) | 27.5 (0.2%) | 32.4 (0.2%) | 35019 = 26050 + 2291 + 6677 | 30.8 |
| Inkling Q8_0, fa off | 581.3 (0.4%) | 32.8 (0.2%) | 305.9 (0.8%) | 24.1 (0.2%) | 31.8 (0.4%) | 38032 = 26050 + 2291 + 9690 | 30.8 |

Ratios to the baseline (measured on macmini only):

| Config | pp512 | tg128 | pp 30k | tg at 30k |
| --- | --- | --- | --- | --- |
| Inkling UD-Q4_K_XL, fa on | 1.32x | 3.57x | 0.89x | 3.17x |
| Inkling Q6_K, fa on | 1.32x | 3.53x | 0.89x | 3.17x |
| Inkling Q8_0, fa on | 1.36x | 3.21x | 0.90x | 2.93x |
| Qwen b10502 (build change only) | 0.93x | 0.97x | 0.82x | 0.95x |

The per-run numbers with experiment ids are in the appendix. All 32 matrix
runs ended `success`; each checked after stopping its server that no
`llama-server` or `llama-bench` process was left (`leftover.txt` = `none` in
every run).

What the numbers say:

- P1 (decode) holds: Inkling decodes 3.2x to 3.6x faster than Qwen q8_0 at
  short context and 2.9x to 3.2x at 30k. The mechanism is not the one the
  prediction assumed. UD-Q4_K_XL (16.3 GB of weights) and Q6_K (22.0 GB) decode
  at the same 36 tok/s, so decode is not limited by weight bandwidth on this
  host; Q8_0 (26.1 GB) is 10% slower. I did not profile what limits it; the
  graph has about 11,500 nodes per token (`sched_reserve` lines in
  `server.log`).
- P2 (prefill) is refuted: pp512 is 1.32x to 1.39x, and prefill of a 30k
  prompt is 0.89x to 1.01x, no faster than Qwen.
- P3 (flash attention): `-fa on` works and stays on the GPU (2 graph splits,
  the same as `-fa off`; no fallback or error line in `server.log` or
  `bench.stderr`). Metal reports `FLASH_ATTN_EXT` with an indexed bias as
  unsupported (`ggml/src/ggml-metal/ggml-metal-device.m:1749`), so
  `src/llama-graph.cpp:3219-3225` drops the indexed bias and passes a dense
  bias mask to ordinary flash attention. Against `-fa off`, `-fa on` is 10.3%
  to 10.9% slower at 30k prefill and 14.3% to 15.7% faster at decode after a
  30k prompt, and saves 3 GiB of compute buffer. The prediction "no speedup"
  is right for prefill and wrong for long-context decode.
- P4 (build) is refuted: b10502 is 18% slower than b12774 at 30k prefill,
  7% at pp512 and 3% at decode, all outside the floor.
- P5 (memory) holds: the largest configuration, Inkling Q8_0 with `-fa off`,
  takes 38.0 GiB of the 56 GiB Metal limit. Every configuration loaded.
  Inkling's KV cache at 64k context is 2.3 GiB against Qwen's 4.2 GiB (20 of
  Inkling's 24 layers use a 1,024-token sliding window, `config.json`
  `local_layer_ids`).
