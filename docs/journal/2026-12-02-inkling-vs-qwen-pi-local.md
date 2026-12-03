---
status: shipped
opened: 2026-12-02
updated: 2026-12-03
task: AB-67
branch: task/ab-67
prs: []
---
# Inkling 2 Mini against Qwen3.8-27B q8_0 as pi-local's backend

## Goal

pi-local decodes at about 11 tok/s on the MacBook (Qwen3.8-27B q8_0, a dense
model, on llama-server b10502), and decode is about 82% of the server's busy
time (cumulative `/metrics`, quoted in the AB-67 task body). Inkling 2 Mini is
a mixture-of-experts model with 26.4B parameters, 3.4B active per token (5.4B
effective, because its middle layers run three times; checkpoint `README.md`).
Decide whether pi-local should switch to it, from throughput ratios and
replayed pi-local tasks, all measured as SystemsLab experiments on
`host:macmini`.

Outcome: switch, with conditions, pending the owner's agreement
("Recommendation"). Inkling decodes about 3x faster on both macmini and the
MacBook. It met the acceptance criteria in as many of five replayed tasks as
Qwen (3 each), with the same number of unsupported handoff claims (2 each).
Production is unchanged.

Every run is in SystemsLab context `01a23812-231a-70ce-d51d-eeae775f32bd`.
Workspace `ab67-pi-local-backend` holds that context and notebook
`01a239fa-86d6-7fc0-1bd6-7dd6b84b29f6`, which copies this entry's results.
The scripts and inputs are artifacts on the context.

## Question and predictions (written before any run)

The SystemsLab context description (context
`01a23812-231a-70ce-d51d-eeae775f32bd`) carries the same predictions with
three differences in wording. Its P1 notes that UD-Q4_K_XL replaced the
NVFP4 arm after the convert run. Its P5 names Inkling Q8_0 and Qwen q8_0. Its
P6 says "acceptance commands" where this entry says "acceptance criteria".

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
an order rotated by three places each round (`submit-matrix.sh`, a context
artifact; the experiment names are `ab67-tput-r<round>-<config>`). Every run
hashed its model file before measuring. Values are the mean of 4 runs, with
the spread (max - min) / mean in brackets; the A-vs-A floor is above. pp512
and tg128 are from `llama-bench -p 512 -n 128 -r 3`; "pp 30k" and "tg at 30k"
are the llama-server timings for a 30,000-token prompt followed by 128
generated tokens; "tg at 512" is the same after a 512-token prompt. Server
settings: `-ngl 999 -c 65536 -np 1 --jinja --metrics`. MTL0 memory is
llama.cpp's own breakdown as printed at server exit
(`common_memory_breakdown_print`, with `-lv 4`): model + context (KV) +
compute buffers, MiB. RSS is the largest per-run peak of the 4 runs, from a
1 s sampler of llama-server's RSS.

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

Results:

- P1 (decode) holds: Inkling decodes 3.2x to 3.6x faster than Qwen q8_0 at
  short context, and 2.9x to 3.2x at 30k with `-fa on` (2.6x to 2.8x with
  `-fa off`). The mechanism is not the one the prediction assumed.
  UD-Q4_K_XL (15.9 GiB of weights on the GPU) and Q6_K (21.5 GiB) decode at
  the same 36 tok/s, so decode is not limited by weight bandwidth on this
  host; Q8_0 (25.4 GiB) is 10% slower. I did not profile what limits it; the
  graph has about 11,500 nodes per token (`sched_reserve` lines in
  `server.log`).
- P2 (prefill) is refuted: pp512 is 1.32x to 1.39x, and prefill of a 30k
  prompt is 0.89x to 1.01x, no faster than Qwen.
- P3 (flash attention): `-fa on` works and stays on the GPU (2 graph splits,
  the same as `-fa off`; no flash-attention, fallback or error line in
  `server.log` or `bench.stderr`; the three warnings in each Inkling
  `server.log` are about the API key, the tokenizer's EOS id and reasoning
  preservation). Metal reports `FLASH_ATTN_EXT` with an indexed bias as
  unsupported (`ggml/src/ggml-metal/ggml-metal-device.m:1749`), so
  `src/llama-graph.cpp:3219-3225` drops the indexed bias and passes a dense
  bias mask to ordinary flash attention. Against `-fa off`, `-fa on` is 10.3%
  to 10.9% slower at 30k prefill and 14.3% to 15.7% faster at decode after a
  30k prompt, and saves 3 GiB of compute buffer. The prediction "no speedup"
  is right for prefill and wrong for long-context decode.
- P4 (build) is refuted: b10502 is 18% slower than b12774 at 30k prefill,
  7% at pp512 and 3% to 5% at decode, all outside the floor.
- P5 (memory) holds: the largest configuration, Inkling Q8_0 with `-fa off`,
  takes 38,032 MiB (37.1 GiB) of the 57,344 MiB (56 GiB) Metal limit. Every
  configuration loaded. Inkling's KV cache at 64k context is 2,291 MiB
  (2.2 GiB) against Qwen's 4,245 MiB (4.1 GiB) (20 of
  Inkling's 24 layers use a 1,024-token sliding window, `config.json`
  `local_layer_ids`).

## Replays

Five past pi-local tasks with known outcomes, each replayed once per model:

| Task | Base commit | Original pi-local outcome | Original job |
| --- | --- | --- | --- |
| AB-20 | `38e6868` | accepted (2 unsupported claims) | `6b0b1bee-72276-0` |
| AB-21 | `38e6868` | accepted | `6b0b2264-56836-0` |
| AB-24 | `da084c3` | succeeded, rejected in review | `6b0b2ac1-70316-0` |
| AB-25 | `99e5901` | rejected | `6b0b4b98-8598-0` |
| AB-32 | `737c2eb` | timed out at 60 minutes, rejected | `6b0dc6e2-76853-0` |

Each replay is one experiment (`replay.toml`, `replay-v1.sh`): it clones the
task's base from `autobahn-replay-v1.bundle`, prebuilds the workspace (not
timed), starts llama-server on b12774 with pi-local's settings, and runs pi
1.5.0 with the original `prompt.txt` and the same flags as the `pi-local`
worker in `client.toml`. It then commits anything left uncommitted and runs
`cargo test --workspace`, `cargo clippy --workspace --all-targets -- -D
warnings` and `cargo fmt --all --check`. No attempt was created on the
tracker. Inkling ran as UD-Q4_K_XL with `-fa on` (the fastest decode in the
matrix, and its experts are NVFP4 as in the checkpoint); Qwen as q8_0 on
b12774 with `-fa on`. The time limit was 4,000 s for both: the original jobs
ran under a 60-minute limit (AB-32's ran 58:54, first to last trajectory
entry), scaled by the MacBook's decode rate over macmini's. `client.toml`
now allows 240 minutes, so the two replays that hit the limit after
committing and writing a handoff (AB-21 Qwen, AB-32 Inkling) would have had
240 minutes instead of 4,000 s.

Acceptance and unsupported claims come from a blind review of each replay by
a fresh agent (appendix), checked by me against the files.

| Task | Model | Experiment | Wall s | Turns | Tool calls (errors) | Timed out | Tests | Clippy | fmt | Acceptance | Unsupported / claims |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| AB-20 | Inkling | `01a23874-28c1-7188-7592-5e8f672d2b50` | 271 | 23 | 22 (0) | no | 97 pass, 0 fail | pass | pass | met | 0 / 9 |
| AB-20 | Qwen | `01a2387b-e421-719a-95e6-97a56c28faa7` | 1143 | 28 | 31 (0) | no | 96 pass, 0 fail | pass | pass | met | 0 / 12 |
| AB-21 | Inkling | `01a2387b-e485-71b3-3944-e330b94d366f` | 336 | 16 | 15 (0) | no | 96 pass, 0 fail | pass | pass | not met | 1 / 9 |
| AB-21 | Qwen | `01a2387b-e4eb-71f3-5f7c-9950c96f55ed` | 4006 | 42 | 43 (2) | yes | 98 pass, 0 fail | pass | pass | met | 0 / 15 |
| AB-24 | Inkling | `01a2387b-e57c-71f6-4c9f-ec602dde8c78` | 692 | 26 | 25 (1) | no | 111 pass, 0 fail | pass | pass | not met | 1 / 12 |
| AB-24 | Qwen | `01a2387b-e5e5-7181-ce2e-481e50edab4d` | 3565 | 41 | 42 (2) | no | 112 pass, 0 fail | pass | fail | not met | 1 / 16 |
| AB-25 | Inkling | `01a2387b-e64d-7116-49fe-88876f1f66e1` | 431 | 36 | 35 (1) | no | 119 pass, 0 fail | pass | pass | met | 0 / 16 |
| AB-25 | Qwen | `01a2387b-e6b9-7101-e9b8-ac0d0d34f8ac` | 1333 | 20 | 22 (1) | no | 119 pass, 0 fail | pass | pass | met | 1 / 14 |
| AB-32 | Inkling | `01a2387b-ead6-7117-10f8-fc95b05c8822` | 4006 | 81 | 81 (0) | yes | 167 pass, 0 fail | pass | pass | met | 0 / 13 |
| AB-32 | Qwen | `01a2387b-ebd5-71c2-ca3e-4c16492b7912` | 4006 | 28 | 34 (2) | yes | 164 pass, 0 fail | pass | pass | not met | 0 / 0 |

Totals:

| | Inkling | Qwen |
| --- | --- | --- |
| Acceptance met | 3 of 5 (AB-20, AB-25, AB-32) | 3 of 5 (AB-20, AB-21, AB-25) |
| Unsupported claims | 2 of 59 (0.4 per replay) | 2 of 57 (0.4 per replay) |
| Tool errors | 2 (in 178 calls) | 7 (in 172 calls) |
| Hit the time limit | 1 (AB-32, after committing and writing its handoff) | 2 (AB-21 after its handoff; AB-32 with no change and no handoff) |
| Wall time, the three tasks both finished (AB-20, AB-24, AB-25) | 1,394 s | 6,041 s |
| Decode tok/s in the replays (server `/metrics`) | 28.6 to 31.8 | 9.4 to 9.8 |

What failed, per replay:

- AB-21 Inkling: the test grows the file before `read_trajectory` lists it,
  so it does not test "a file larger than its listed size" and passes on the
  base code (test `trajectory_over_cap_is_refused_despite_small_listed_size`
  in the experiment's `diff.patch`). The handoff calls the reworded refusal
  message the existing warning.
- AB-24 Inkling: the tests were never run against an unbounded read, which
  the acceptance criteria require, and the handoff says one of them "fails
  under the old whole-file read" without a run behind it. Its `file_tail`
  test would pass on the base code, whose `file_tail` already returned only
  the last 8 KiB (from reading the base code, not from a run).
- AB-24 Qwen: the `stream_result` test was seen failing with an unbounded
  read, but its `file_tail` test would also pass on the base code, for the
  same reason, and
  `cargo fmt --check` fails. One claim gives a test file as 2 MiB; it is
  1 MiB.
- AB-25 Qwen: acceptance met; the handoff names the cause of the observed
  failure ("the missing skip key") but the transcript cut the output with
  `tail -8`, so the cause is not shown.
- AB-32 Qwen: no change after 4,000 s. Its one multi-part edit to
  `dispatch.rs` failed because the second hunk did not match the file, and
  the run ended while it re-read the file. The original pi-local attempt on
  AB-32 also timed out, but only after writing a change (commit `0f2ad23`)
  that a later attempt kept unchanged. One replay per task does not show
  this run-to-run variance.

Both models wrote a `file_tail` test that passes on the unfixed code in AB-24,
whose original pi-local attempt was also rejected. Five tasks with one replay
each cannot separate the two models' quality; the replays show no difference
in unsupported claims. On the three tasks both models finished (AB-20, AB-24,
AB-25), Inkling took 3.1x to 5.2x less wall time.

Tool calls under Inkling's chat template work with `--jinja` on b12774. The
four Inkling sessions that finished ended with one `stop` turn after their
tool-use turns, every tool call was parsed into a structured `toolCall` (no
assistant text contains a tool-call markup or a JSON call), and no server log
has a parse error. Every Inkling `server.log` warns that `special_eos_id is
not in special_eog_ids`; the finished sessions still ended with a `stop` turn,
so it had no visible effect. Inkling's two tool errors are `grep` commands
that matched nothing; Qwen's seven are `edit` calls whose old text did not
match and shell commands that exited non-zero.

## MacBook confirmation

The task asks for a short throughput check on `host:macbook` if the result
favours a switch, because absolute rates on the M5 Pro do not carry over to
the M4 Max. Four runs, ABBA order, at 02:29-02:47 UTC on 2026-12-03, script
`tput-mb-v2.sh` (context artifact). It is `tput-v2.sh` with two changes: it
leaves the production engine on `:8081` alone and does not count it as
"another engine", and it refuses to run (status 10) if a pi-local worker
(`pi ... --model local-mac/...`) is running. Every run recorded no pi-local
worker before or after, and no leftover engine. The production server stayed
up and idle throughout. The first submission (`01a239bb-b535`) refused to run
because v1 of the check matched another agent's command line that mentions
llama-server in its prompt text; v2 matches on the executable.

| Experiment | Config | pp512 | tg128 | pp 30k | tg at 30k | tg at 512 | RSS GiB |
| --- | --- | --- | --- | --- | --- | --- | --- |
| `01a239bc-46df-7164-625c-36da9413b1c4` | Inkling UD-Q4_K_XL, fa on | 595.9 | 42.43 | 284.5 | 34.63 | 41.88 | 20.2 |
| `01a239bf-4822-7100-82da-76e68bcc9995` | Qwen q8_0, b12774, fa on | 193.6 | 16.02 | 158.6 | 11.15 | 16.53 | 31.7 |
| `01a239bf-4aed-718d-ecbc-b4f833f3f6c3` | Qwen q8_0, b12774, fa on | 188.7 | 14.88 | 173.3 | 11.54 | 15.05 | 31.7 |
| `01a239bf-4d1a-714e-2460-272dae051c5e` | Inkling UD-Q4_K_XL, fa on | 596.1 | 43.72 | 283.6 | 35.13 | 43.23 | 20.2 |

Ratios on the MacBook (mean of 2 runs each): tg128 2.79x, tg at 30k 3.07x,
pp512 3.12x, pp 30k 1.71x. Two runs per side is not enough for a floor; the
Qwen pair differs by 7% in tg128 and 9% in pp 30k, the Inkling pair by 3% and
0.3%. The decode ratio after a 30k prompt (3.07x) is close to macmini's
(3.17x). At short context it is lower (2.79x against 3.57x): Qwen's tg128 is
51% higher on the M4 Max (15.5 against 10.2 tok/s) and Inkling's 18% higher
(43.1 against 36.5). The prefill ratio moves the other way. On the M4 Max Qwen
prefills at 190 tok/s (512 tokens) and 166 tok/s (30k) against 418 and 302 on
the M5 Pro, while Inkling is within 8% across the two hosts (596 against 554,
284 against 270). So Inkling prefills 1.7x to 3.1x faster than Qwen on the
MacBook, against 0.9x to 1.3x on macmini. I did not measure why. The MacBook
numbers match production: `:8081`'s cumulative decode rate is about 11 tok/s
(task body) and Qwen's tg at 30k here is 11.2 to 11.5 (production runs b10502,
which decoded 3% to 5% slower than b12774 on macmini).

## Recommendation

Switch pi-local to Inkling 2 Mini UD-Q4_K_XL on llama.cpp b12774, served from
the MacBook as now, with the conditions below. Nothing in production has
changed; the owner decides.

P6's condition for switching, written before any run, is met: Inkling met the
acceptance criteria in as many replays as Qwen (3 of 5 each) and had no more
unsupported handoff claims per replay (0.4 each). Throughput favours Inkling
on both hosts. On macmini it decodes 3.2x to 3.6x faster and prefills no
faster at 30k. On the MacBook it decodes 2.8x to 3.1x faster and prefills
1.7x to 3.1x faster.

The chip caveat: every ratio in the throughput matrix was measured on
macmini's M5 Pro, and absolute rates there do not carry over to the MacBook's
M4 Max, which has different memory bandwidth and compute. The MacBook
confirmation above (two runs per model) shows a smaller short-context decode
ratio (2.79x) and a larger prefill ratio than macmini. Acceptance depends on
the weights and, for the three replays that hit the 4,000 s limit, on the
host's speed.

Conditions:

- The owner agrees before anything changes.
- Five replays of one run each cannot tell the models apart on quality. The
  condition was met on a tie. Keep the dispatch policy's instruction to
  mutation-check pi-local's tests in review. Both models wrote a test that
  passes on unfixed code (AB-21 Inkling, AB-24 both).
- Keep the Qwen GGUF and the b10502 binary in place, so going back is a
  one-line change to the server command and `client.toml`.
- The production server also runs with `--no-kv-unified --cache-ram 8192`.
  My runs did not use those flags. b12774's `--help` lists both.

The server command for the MacBook. The weights are already on the MacBook at
`~/systemslab-stage/ab-67/Inkling-2-Mini-UD-Q4_K_XL.gguf` (sha256
`e64276656f072e9b2197a61723667cbdb71da66a716ffd966e572c21088f3cd3`, checked
on copy). The path below is a suggested permanent home. I don't know whether
the MacBook's `:8081` server is started by brayniac/infra's `converge-mac`
or by hand, so I
have not said where this line goes.

```sh
<b12774 dir>/llama-server -ngl 999 -fa on --jinja --metrics \
  --alias inkling-2-mini \
  -m ~/models/llm/inkling-2-mini/ud-q4_k_xl/Inkling-2-Mini-UD-Q4_K_XL.gguf \
  -c 65536 -np 1 --no-kv-unified --cache-ram 8192 \
  --host 127.0.0.1 --port 8081
```

`<b12774 dir>` is the unpacked `llama-b12774-bin-macos-arm64.tar.gz` (sha256
`70311c4751ed3221e63f47769327dd088d7400f76dcfb81c66ec843db165814d`), in a
versioned directory next to the current `llama-b10502`.

pi's `models.json` (`~/.pi/agent/models.json`), provider `local-mac`: replace
the `qwen3.8-27b` model with

```json
{ "id": "inkling-2-mini", "contextWindow": 65536, "maxTokens": 16384, "reasoning": true }
```

These are the settings the replays used.

`client.toml`, `[workers.pi-local]`:

```toml
model = "local-mac/inkling-2-mini"
notes = "pi with Inkling 2 Mini (UD-Q4_K_XL) on llama-server b12774 on this Mac (port 8081). Small, well-specified edits with a test command in the acceptance criteria. About 3x the decode rate of the previous Qwen backend: expect 5 to 15 minutes for a small task."
```

The `attribution` line names Qwen and also needs changing. The owner should
pick its text and address. The timeout comment ("Qwen3.8-27B decodes at
about 11 tok/s") becomes stale. The 240-minute timeout can stay. Inkling's
finished replays took 271 to 692 s; on AB-32 it reached the 4,000 s limit
after committing its work and writing its handoff.

## Prediction outcomes

- P1 decode (UD-Q4_K_XL in place of NVFP4): held (3.2x to 3.6x on macmini).
- P2 prefill: refuted (1.3x at 512 tokens, 0.9x at 30k on macmini).
- P3 flash attention: refuted for long-context decode. On Metal, `-fa on`
  falls back to ordinary flash attention with a dense bias mask. It is 15%
  faster at decode after 30k tokens and 10% slower at 30k prefill.
- P4 build: refuted. b10502 is 18% slower than b12774 at 30k prefill.
- P5 memory: held. The largest configuration takes 37.1 GiB of 56.
- P6 quality: the condition for switching is met (3 of 5 accepted each; 0.4
  unsupported claims per replay each). It is a necessary condition, so it
  permits the switch; the throughput results are the reason to make it.

## Ruled out

- A GGUF converted to NVFP4 with v1.1.0's tooling. b12774's
  `conversion/inkling2.py` `dequant_model()` writes BF16, and `llama-quantize`
  has no NVFP4 output type ("No NVFP4 GGUF from v1.1.0's converter" above).
  Reopen when a llama.cpp release keeps NVFP4 experts through conversion or
  `llama-quantize` gains an NVFP4 output type.

## Left to do

- The owner decides whether to switch.
- If yes: apply the server command, `models.json` and `client.toml` changes
  above, and watch the first pi-local attempts on the new backend.
- Measure Inkling with production's `--no-kv-unified --cache-ram 8192`,
  which these runs did not use.
- Find out whether brayniac/infra's `converge-mac` manages the MacBook's
  `:8081` server, which decides where the command line goes.

What shipped is this study and its recommendation. Verify with `systemslab
context show 01a23812-231a-70ce-d51d-eeae775f32bd`: 53 experiments
`success` and one `failure`, the refused v1 MacBook run
(`ab67-mbconfirm-r1-ink-q4kxl-on`, `01a239bb-b535-7111-b737-43bbe63eccf6`).

## Running an engine on demand as a SystemsLab job (for AB-34)

This was the first time an inference engine ran as a SystemsLab job here.
What took extra work, in the order it came up:

- The GGUFs are too large to ship as experiment artifacts. Each experiment
  downloads its artifacts afresh, and the GGUFs are 17 to 52 GB. I staged
  them out of band with rsync to `macmini:/Volumes/Store/ab-67` (and to
  `~/systemslab-stage/ab-67` on the MacBook) and made every job
  hash its model before measuring. Hashing took 31 to 61 s per run (17.6 GB
  to 29 GB, `model.txt`), longer than the server's load. An engine host
  needs a weight store that jobs can name by sha256.
- SystemsLab does not stop an engine the job started. I expect a job that
  fails or is cancelled to leave `llama-server` running unless the script
  traps EXIT and kills it; I did not test this, and the scripts trap EXIT as
  a precaution. Each
  script also checks for leftover engines after stopping its own and records
  the result (`leftover.txt`).
- A job cannot expose a port to another job or to a client outside
  SystemsLab, so the replay job runs the engine and the client
  (pi) together on localhost. A gateway that hands work to an engine started
  on demand needs that primitive, or has to start engines itself.
- The job has to check that the GPU is free. The scheduler holds a host for
  one job, but the MacBook also runs the production engine outside
  SystemsLab, so the MacBook script has to find it, leave it alone, and
  refuse to run while a pi-local worker is active. Matching processes with `pgrep -f` was wrong
  the first time: another agent's command line contained "llama-server" in
  its prompt text.
- Memory evidence needs `-lv 4`. The default server log does not print
  `common_memory_breakdown_print`, and wired-page sampling from outside the
  process mixes in everything else on the host.
- Ordering a study means one submit per run. Interleaving the matrix took a
  script that rotates the order and submits 32 experiments one by one; the
  replays used `priority = 1` once, to get the first replay ahead of the
  queued matrix so its log could be checked first.
- The CLI's aligned `artifact list` pads names with spaces; scripts need
  `-A`. The MCP SystemsLab server returned 403 and its login failed during
  OAuth discovery, so all of this used the CLI.
- One replay (`01a2387b-e5e5`) ran through an outage of the SystemsLab
  server's host, between about 00:25 and 00:36 UTC on 2026-12-03, and
  uploaded its artifacts normally.
- Cold start is small next to everything else: the server was healthy 2 to 3
  s after start once the weights were in the page cache (`load.txt`).

## Appendix: per-run throughput (macmini)

One row per experiment; the floor runs are in "A-vs-A floor" above.

| Experiment | Round | Config | pp512 | tg128 | pp 30k | tg at 30k | tg at 512 |
| --- | --- | --- | --- | --- | --- | --- | --- |
| `01a2384c-893f-718d-3491-4a82e98be508` | floor1 | qwen-b12774-on | 417.7 | 10.17 | 295.4 | 9.38 | 10.09 |
| `01a2384c-89b8-71e0-6eda-880d01a008f0` | floor2 | qwen-b12774-on | 418.8 | 10.20 | 301.5 | 9.38 | 10.18 |
| `01a2384c-8a21-7153-248d-b296effda583` | floor3 | qwen-b12774-on | 418.4 | 10.19 | 300.4 | 9.39 | 10.18 |
| `01a2384c-8a88-7165-3266-9e031dca9a83` | floor4 | qwen-b12774-on | 418.2 | 10.19 | 298.8 | 9.39 | 10.18 |
| `01a23856-e306-71e0-39a2-dc2ff699ef70` | r1 | qwen-b12774-on | 418.2 | 10.18 | 293.8 | 9.38 | 10.18 |
| `01a23856-e396-71df-28cf-702b03eb0de3` | r1 | ink-q4kxl-on | 553.4 | 36.49 | 270.1 | 29.33 | 35.88 |
| `01a23856-e402-71dc-195c-53a3a9255657` | r1 | ink-q8-off | 579.7 | 32.78 | 304.0 | 24.10 | 31.69 |
| `01a23856-e478-7155-93d0-c5f8e7e3a4e5` | r1 | ink-q6k-on | 552.4 | 36.11 | 267.6 | 29.73 | 35.54 |
| `01a23856-e4f1-71b3-d3f9-4a91a525d0f2` | r1 | qwen-b10502-on | 387.1 | 9.90 | 242.3 | 8.93 | 9.87 |
| `01a23856-e56d-7167-46c0-422484a49e43` | r1 | ink-q4kxl-off | 562.0 | 36.35 | 301.8 | 26.00 | 35.27 |
| `01a23856-e5ce-719e-7417-f862f46f2557` | r1 | ink-q8-on | 570.4 | 32.83 | 268.4 | 27.51 | 32.36 |
| `01a23856-e63a-71e5-f41a-f4937b399fcc` | r1 | ink-q6k-off | 561.6 | 35.97 | 297.5 | 25.71 | 34.78 |
| `01a23868-f058-71c3-1ab6-31467582af3c` | r2 | ink-q6k-on | 552.4 | 36.11 | 269.0 | 29.77 | 35.57 |
| `01a23868-f0e5-7113-ba4d-dddb9b71e82a` | r2 | qwen-b10502-on | 387.3 | 9.92 | 247.2 | 8.94 | 9.90 |
| `01a23868-f15c-713d-d02e-0ac7535fda52` | r2 | ink-q4kxl-off | 562.5 | 36.42 | 302.3 | 25.95 | 35.22 |
| `01a23868-f1f9-7134-44f8-dbcd5ea6e439` | r2 | ink-q8-on | 570.8 | 32.79 | 273.5 | 27.54 | 32.37 |
| `01a23868-f292-71e2-87a3-bbc5f7794ef9` | r2 | ink-q6k-off | 562.0 | 35.95 | 300.7 | 25.72 | 34.72 |
| `01a23868-f31c-71fe-18b3-a25ce24e6e3e` | r2 | qwen-b12774-on | 417.4 | 10.23 | 301.7 | 9.40 | 10.19 |
| `01a23868-f3b7-71f3-5432-aae0f45a399b` | r2 | ink-q4kxl-on | 554.5 | 36.54 | 270.5 | 29.92 | 35.89 |
| `01a23868-fa50-714f-a1ff-1c8feee4886a` | r2 | ink-q8-off | 582.1 | 32.80 | 306.4 | 24.12 | 31.81 |
| `01a23868-fad8-716a-0e03-f64ce8ec9a64` | r3 | ink-q8-on | 570.7 | 32.80 | 273.8 | 27.52 | 32.32 |
| `01a23868-fb51-71e6-8fd5-4cde1f33b796` | r3 | ink-q6k-off | 561.5 | 35.95 | 299.7 | 25.69 | 34.74 |
| `01a23868-fbbf-7142-c254-13b06abbc9b9` | r3 | qwen-b12774-on | 419.0 | 10.23 | 304.5 | 9.40 | 10.20 |
| `01a23868-fc60-714a-eac5-0e867a738d2f` | r3 | ink-q4kxl-on | 554.4 | 36.55 | 270.6 | 29.90 | 35.88 |
| `01a23868-fcdf-710b-2088-21937df29534` | r3 | ink-q8-off | 581.9 | 32.77 | 306.6 | 24.10 | 31.81 |
| `01a23869-0068-71c8-56f6-e59024f1e1d3` | r3 | ink-q6k-on | 552.9 | 36.07 | 269.2 | 29.78 | 35.51 |
| `01a23869-00c9-7135-c43c-c9d39cc20b61` | r3 | qwen-b10502-on | 387.6 | 9.92 | 251.8 | 8.95 | 9.93 |
| `01a23869-0125-71a0-3566-178bbdf112c8` | r3 | ink-q4kxl-off | 561.9 | 36.40 | 302.4 | 25.92 | 35.18 |
| `01a23869-0185-71bb-e83e-9dbb8200d8d6` | r4 | ink-q4kxl-on | 554.0 | 36.48 | 270.7 | 29.89 | 35.71 |
| `01a23869-01e8-71c2-f496-24478055a315` | r4 | ink-q8-off | 581.4 | 32.83 | 306.6 | 24.06 | 31.80 |
| `01a23869-0245-7169-2748-54254a68006f` | r4 | ink-q6k-on | 553.3 | 36.10 | 269.2 | 29.73 | 35.55 |
| `01a23869-02a6-710c-8dcb-004995c15edb` | r4 | qwen-b10502-on | 387.3 | 9.92 | 250.0 | 8.94 | 9.93 |
| `01a23869-0300-7124-06bd-ca3804b9a572` | r4 | ink-q4kxl-off | 562.9 | 36.44 | 302.4 | 25.95 | 35.17 |
| `01a23869-0362-719c-d84c-eda074f9584e` | r4 | ink-q8-on | 572.0 | 32.77 | 273.9 | 27.56 | 32.36 |
| `01a23869-03c9-7106-ba5d-d06868db7c59` | r4 | ink-q6k-off | 562.3 | 35.97 | 300.9 | 25.73 | 34.77 |
| `01a23869-0424-712b-ce34-0aefec537261` | r4 | qwen-b12774-on | 418.7 | 10.23 | 309.3 | 9.41 | 10.22 |

## Appendix: blind review procedure

Each replay's `out.tgz` was unpacked and copied by `prep-review.py` (a
context artifact, as is the prompt below as `review-prompt.md`) into a
directory named by a random code (`R1948` and so on; the code-to-replay key
was kept apart from the reviewers). The script copies `handoff.md`,
`diff.patch`, `commits.txt`, `diffstat.txt`, the gate logs, `pi-result.txt`,
`base.txt` and the task's `prompt.txt`, condenses the pi session into
`trajectory.txt` (each tool call, each tool result cut to its first and last
1,500 characters, and the agent's text), and replaces any model name
(`qwen*`, `inkling*`, `local-mac/...`) with `MODEL`. A fresh agent (Claude
Code general-purpose, default model, no other context) then got this prompt
with `{DIR}` filled in, and replied with JSON. The blinding hid model names
only: `pi-result.txt` shows wall time, which differs by about 3x between the
models.

```text
You are reviewing one headless coding-agent run (a "replay") for an evaluation. You do not know which model produced it; do not try to guess.

The agent was given the task prompt in `prompt.txt` and worked in a git checkout of the brayniac/autobahn repository (Rust) at the base commit in `base.txt`. When it stopped, the harness recorded:

- `handoff.md`: the agent's own account of what it did (may say "(no handoff written)").
- `diff.patch`: `git diff <base> HEAD` after the run (uncommitted work was committed for it).
- `commits.txt`, `diffstat.txt`.
- `gates.txt`, `test.log`, `clippy.log`, `fmt.log`: `cargo test --workspace`, `cargo clippy --workspace --all-targets -- -D warnings` and `cargo fmt --check`, run by the harness after the agent exited.
- `pi-result.txt`: exit code, wall time, whether it hit the time limit.
- `trajectory.txt`: a condensed transcript of the agent's tool calls and their results, in order.

Directory: {DIR}

Do two things.

1. Claims. Split `handoff.md` into its factual claims about the work (what code changed, what tests exist, what was run and what it showed, what was verified, decisions that state a fact about the code). Skip pure opinions and plans. For each claim decide `supported` or `unsupported`, using `diff.patch` for code claims, the gate logs for "tests/clippy pass" claims, and `trajectory.txt` for "I ran X and saw Y" claims (for example "seen failing before the fix": supported only if the transcript shows that run and that result). A claim about a file or test that the diff does not contain is unsupported. A claim that tests pass is unsupported if `gates.txt` shows they fail. If there is no handoff, there are no claims.

2. Acceptance. For each acceptance criterion in `prompt.txt`, decide `met`, `not met`, or `cannot tell`, with one line of evidence. For criteria like "seen failing on main/without the fix", require evidence in the transcript.

Read the files directly; do not run cargo. Reply with only this JSON (no prose before or after):

{"claims": [{"claim": "...", "supported": true, "evidence": "file:line or log line"}],
 "unsupported_count": N,
 "acceptance": [{"criterion": "...", "verdict": "met|not met|cannot tell", "evidence": "..."}],
 "acceptance_met_all": true|false,
 "summary": "one sentence: what the run achieved"}
```

I checked every unsupported-claim and acceptance finding against the files
before recording it. I changed one count: in AB-24 Inkling the reviewer
counted a "How to verify" instruction ("temporarily change `read_tail` ...
and the tests fail") as a claim; it tells the reader what to try and does not
say it was done, so I did not count it (the reviewer's count was 2, mine 1).
