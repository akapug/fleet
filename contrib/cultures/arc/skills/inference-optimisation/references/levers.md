# Levers, by area, with measured evidence

**[G]** general; **[S: stack]** seen on one stack. Numbers come from real hill-climbs: priors for your forecast, not promises. The order of the sections is no order of work: start where your own largest part is.

## Work that need not be done

- **[G] Prompts read twice.** In a day of agent traffic on one card 36% of the prompt tokens had been read before. 0.6% of the prompts, whole chats of 65,000 tokens and more, were 37% of all tokens read. Causes, largest first: the client cuts old tool answers and the rest is read again; the kept state was lost in a pause; old thinking dropped at once.
- **[G] Tokens written for nobody.** Cutting a runner's thinking from 4,096 to 2,048 tokens gave steps judged as good and could save up to 16% of what those runners write (derived; whole tasks not settled).
- **[G] Another card as reader pays only if it reads about as fast.** The state of a 110,000 token chat crossed a 56 Gb/s link in under 0.3 s, but a card that reads three times slower gave +14% written with first words three times later, and would have written more by serving chats itself (derived from a day's log).

## A file larger than the card

One case: an 11 GB card, a 16.6 GB file, llama.cpp, one short chat. No general rule yet.

- **Each expert layer in main memory adds time to every token written.** 70, 93 and 135 ms a token with 21, 30 and 40 expert layers there: 2.6 ms a layer over the first step, 4.2 over the second, 3.3 in the mean (one noisy pass; the run with 21 also read from disk). So count the layers left out, not the share that fits.
- **Profile writing and reading separately, 8 seconds each** (`perf record -g -p PID -- sleep 8`): the answers were opposite. Writing, with all 40 expert layers in memory: 65% of the processor's time in one 3-bit routine without AVX-512 code, 11% in its sibling. Reading: nearly all of it in the card's driver.
- **For writing,** try another number format or another engine. A fork was 2.15× faster on the same box, but that compares whole engines, on the processor alone, with a 4-bit file. That its AVX-512 code is the reason is a guess.
- **For reading,** experts held in main memory cross the link to the card again for every prompt batch, so the batch size decides the reading speed. Try a larger one, and watch the card's memory and how long others wait.
- Check that the file is in memory before you time it: bytes read from disk during the run must be near zero.

## An adapter beside a quantized model

One case: a LoRA's change kept as 16-bit matrices beside a 4-bit pack of a 35B MoE, on one B70. No general rule yet.

- **Kept beside the pack, it costs every step:** 1.22 to 1.67× as long. The extra time was 5.3, 9.0 and 3.7 ms at 1, 4 and 12 rows, and its 1.92 GiB of extra reading explains 3.9 ms (derived). At 4 rows the rest is probably a slow path for 16-bit matrices, a guess.
- **Merging by rounding again loses it:** the change was a 40th of a code step, so none of it arrived.
- **Merging by moving codes on purpose keeps it, by the weights:** about 3 codes in 1,000 moved by one step, and the whole change arrived on average (1.01 of it; 0.86 to 1.16 by matrix). Size and format stay, so the step should cost what it did without the adapter; that is not timed. Whether the model then behaves as with the adapter beside it is not shown.

## Startup and TTFT

- **[G] Persist every JIT, compile and autotune cache** (SYCL/NEO/Triton/Inductor, DeepGEMM, `~/.cache`): B390 / SGLang 113 → 43 s; 4× RTX PRO 6000 / vLLM ~22 → 7 min.
- **[S: vLLM] mmap loading ran ~60 MB/s on some filesystems** (26 min for 27 GB); `--safetensors-load-strategy eager` took seconds.
- **[G] One compile worker** (`TORCHINDUCTOR_COMPILE_THREADS=1`) on memory-tight machines; workers held ~6 GiB transient.
- **[G] Short-prompt TTFT is scheduling plus one forward pass:** check tokenizer, template and sampler before kernels.

## Decode

- **[G] Decode graphs first:** Arc Pro B70 14.4 → 28.4 tok/s; SGLang XPU 16 → 32; vLLM INT4 11 → 27.
- **[G] Speculative decoding, measured per step.**
  - **Prune the draft LM head's vocabulary**; the target verifies against the full vocabulary, so output is unchanged. B70 / vLLM c1 37.9 → 48.2 (+27%) with 512 of 1,940 blocks (98.6% coverage); B390 / SGLang +14% with 256.
  - **Best draft length depends on concurrency and context:** B70 k=4 at c1, 3 at c4, 2 at c16 (+11%, more streams fit); B390 at 128K 1 draft 29.6 vs 15.5 for 3, though 3 won at short context.
  - **Some MTP heads are weak beyond depth 1** (Ornith-1.5: ~14% at depth 2). Measure acceptance per depth.
  - **Speculation can lose** on bandwidth-poor devices or hard prompts: Apple M4 6.35 → 3.25 with 3 MTP drafts; llama.cpp MTP 36.7 vs 45.4; a CPU-offloaded MoE 0.35–0.5×.
  - **Verify with decode-style attention.** k-query verifies on the prefill kernel grew step time 3.5 ms per 1K context (47 → 104 ms at 16K); as decode queries SGLang B70 c1 went 75.7 (vLLM) → 82.6.
  - **Keep sampling on the GPU:** a CPU sampler cost ~3 ms a step (+10% c1 on B390 when moved).
- **[G] Fewer bytes per weight when bandwidth-bound,** in a natively decoded format: on an RTX 3090 AWQ-INT4 beat FP8.
- **[G] Thread counts and split-K tuned for one card are wrong for another:** B70 4096 → 1024 threads took code c1 48.5 → 56.9.
- **[G] Under graphs, fusing small kernels rarely helps:** three correct fusions on B390 gave 0%. In a batched step, time followed bytes (R² ~0.87), not node count. Not everywhere: on B70 484 short launches a step cost twice their bytes. 13 rewrites and prefetch gave nothing there; running independent launches side by side saved 0.8–0.9 ms of about 21.
- **[G] KV dtype is a trade.** FP8 KV halved one flash-attention kernel's throughput (39 vs 69–74 TFLOPS) until blocks were dequantized to fp16 with an LSE merge (128K prefill 760 → 1,059). With KV in 16 of 64 layers, q8_0 KV went 45.4 → 27.0 on llama.cpp.

## Batched serving and the host path

- **[G] Take host work off the step's critical path.** A per-turn state publish deep-copied on the command thread was 8–11% of a stage's wall; moving it gave +11–12% decode at 16 and 32 streams.
- **[G] Where prompts run is a throughput/latency trade.** Long cold prompts inside batched steps starved decode (−20% to −60%); a third of requests on a side path drained the batch (−8% to −18%) but cut first-token time ~7×.
- **[G] Smaller or more numerous pipeline steps lose when each step has a fixed cost:** four groups instead of two −11% to −28%.
- **[G] Tiering cost follows the share of steps touched, not of picks.** The coldest experts (2.8% of picks) on a remote card over a 56 Gb/s link cost −44%: 98% of layer steps carried a remote pick and waited for the hop.
- **[G] CPU expert tiers can be bound by reading or by one routine; profile before you say which.** Read-bound case: memory interleaved over all NUMA nodes +56–118% at one stream; 32 threads beat 64–128; huge pages added nothing.

## Concurrency and memory

- **[G] Hybrid SSM/GDN models: state slots and page size cap concurrency, not KV.** SGLang ran 1 request until `--max-mamba-cache-size` rose; vLLM's exact 1,600-token block (not 2,048) took c16 from 10 to 14 streams (+17%).
- **[G] Size KV to N × context; prove it with a concurrent full-length soak:** B390 264K → 1.05M tokens (4 × 256K), 4/4 needles at 36.8 GiB.
- **[G] Enable prefix caching explicitly** and confirm `cached_tokens` > 0: turn-2 TTFT 36 → 0.45 s at 66K, 29 → 0.95 s at 32K.
- **[G] Memory outside the framework allocator causes OOMs** (scratchpads, a primitive per shape, fragmentation): route scratch through it, bucket shapes, `expandable_segments:True`.
- **[G] Leave headroom:** over-allocating on Arc livelocked the box; keep ≥1.5 GB free.

## Prefill

- **[G] Chunk size trades prefill throughput against others' decode stalls:** B70 8,192 → 2,048 cut the worst stall 7.1 → 1.95 s for −4% decode; B390 1,024 → 4,096 with INT8 GEMMs +50% at 32K.
- **[G] Swap in a faster attention library before writing one:** oneDNN fused SDPA +7–18% over FA2 at 4K–254K; a hand-written one reached 48 vs 61 TFLOPS.
- **[G] Int8/fp8 prefill GEMMs (labelled lossy):** with Hadamard rotation per-row scales suffice; linears 1.89×, NLL +0.17%, top-1 97.2%, decode bit-exact.
- **[G] Grouped MoE GEMMs: avoid padding cliffs, reuse decoded weights.** Blocks for M = 17–48 −5%; a 64-row M-block +7% end-to-end, bit-exact; an NT=2 tile fix +22% at c16 on B70.
- **[G] Profile by stage first:** in one 32K prefill GEMMs were 40% and already at the int8 ceiling.

## Kernel work (when the largest part is a kernel)

- Weights read once an expert instead of once a chat and expert: the 3-bit experts' gate and up went 5.87 → 4.23 ms at 11 rows on B70, same bits.
- Ablate before you rewrite: the same kernel with loads only tells how much is memory delay (2.94 of 3.46 ms once) and how little a better sum can win.
- Test bit-exact or tight-tolerance against the old kernel at every row count M you serve; a "−4%" kernel once gave wrong outputs a two-path test missed. Lossless ladder: weights bit-identical → each layer vs fp64 → graph vs eager → model KL.
- Read the ISA: on B70 stride-3 register regions became per-element moves; making them planar took the LM head 4.05 → 1.72 ms.
- Check memory-model fences on new GPUs: split-K partial stores on Xe3 needed L1-uncached stores plus a cache-clean fence, or results were silently wrong at some M.
- Rejected on Intel Xe: fused single-kernel linear (serialized tail), software pipelining (spills, M=16 39 → 86 ms), lookup-table codebooks (4× slower than ALU decode), LSC prefetch (noise), async scheduling (0%).
