# Vael: what to do next

This is where the work stopped on 2026-11-29, and what to do next to reach the goal.

## The goal

Every scene, busy ones included, should run at 33 ms a frame or less, and stay stable. The fixed conditions:

- Xbox Series S profile.
- Ray tracing off.
- Nothing left out, and the picture correct.
- No DLSS, no frame generation, and no resolution changes.

## Where it stands

The test spot is a porch facing a building, with about 8,000 draws a frame. The scene renders at 1920x1080.

| Build | Frame | Card busy | Card waiting on the CPU |
|---|---|---|---|
| Old default settings | about 65 ms | about 50 ms | about 15 ms |
| Best settings so far (below) | about 57 ms | about 48 ms | about 8 ms |

A calm scene runs about 34 ms.

Where the card's time goes at the busy spot:

| Work | Card time | Share |
|---|---|---|
| Game compute shaders | about 22 ms | 45% |
| Game mesh and pixel drawing | about 17 ms | 34% |
| Game vertex drawing | about 4 ms | 7% |
| Vael's own extra passes (argument clamps, copies, barriers) | 7 to 8 ms | 15% |

Removing every "wait for all earlier work" barrier changed the card time by less than 1 ms, so barriers are not the problem.

## Best settings found

Set these as environment variables, or in the `-More` table of `launch-opt.ps1`:

```
VAEL_CARD_AWAKE=0
VAEL_WINDOWS_BAR_MB=0
VAEL_CARD_BUFFERS_MB=1000
VAEL_TEXTURE_ROOM_PERCENT=78
VAEL_CARD_BUFFERS_MIN_KB=64
VAEL_GPU_RO_SKIP=0
VAEL_SUBMIT_SPLIT=1
VAEL_OFF_LINE=1
VAEL_GPU_PRIORITY=1
VAEL_CARD_COMPARE_BATCH=1
VAEL_CLAMP_KEEP=1
VAEL_FORM_BARRIERS_MERGE=1
VAEL_QUEUES_ONE=1
VAEL_THIN_SUBMIT_ORDER=1
VAEL_THIN_LEAN=1
VAEL_THIN_VB_ONCE=1
VAEL_DESC_BATCH_COPY=1
VAEL_LIST_VIEWS_PERSIST=1
VAEL_BAKE_ASYNC=1
VAEL_THIN_HELP=1
VAEL_SCRATCH_PREMADE=1
VAEL_RESIDENT_BATCH=1
VAEL_TABLE_SAME_SKIP=1
VAEL_VIEWS_EPOCH_CACHE=1
VAEL_CLAMP_SCRATCH_SHARED=1
VAEL_FORGET_EARLY=1
VAEL_ASK_REFRESHES=1
VAEL_CARD_BUFFERS_FOLLOW=1
VAEL_TEXTURE_SPARE_CRITICAL=1
VAEL_CLAMP_UAV_NAMED=1
VAEL_CLAMP_QUIET=1
VAEL_RETIRE_BATCH=1
VAEL_BARRIER_NARROW=1
VAEL_INDIRECT_WINDOW=1
```

Two settings make things worse:

- `VAEL_PIPE_EARLY_MAKE=1` floods the shader compiler, and frames reach 500 ms. It now has its own queue capped by `VAEL_PIPE_EARLY_MOST`, but that fix hasn't been tested.
- `VAEL_SEND_AHEAD=1` together with the settings above stalls the submitter at about 700 ms a frame.

## What to do, in order

1. **Make the translated game shaders faster.** This is the biggest lever. The game's own shaders are 85% of the card's time, and an RTX 5060 (8 GB) is several times stronger than a Series S GPU, so the translated code should run far faster than it does.
   - Measure how much extra DXIL each translated program carries compared with its RDNA2 source. Do it per category: ALU, memory, descriptor setup, control flow, wave ops, conversions.
   - Then rewrite the worst patterns in `crates/vael-shader/src/emit/lower.rs`. Start with values that are the same across the whole wave but get computed per lane, and with descriptor handles rebuilt per access.
   - Prove each rewrite exact with an offline or WARP equivalence test.
2. **Stop the card waiting on the CPU** (about 8 to 15 ms at busy spots).
   - The translator threads are saturated, at about 500 ms of thread time a frame.
   - Profile per-call outliers in `crates/vael-gpu/src/list/thin.rs`.
   - Move the refresh copies off the submitting thread (`VAEL_REFRESH_ASIDE` was designed but not built).
3. **Cut Vael's own 7 to 8 ms of card passes.**
   - Test `VAEL_FORM_EI_GROUP=1`, which runs one ExecuteIndirect per group of form jobs. It's built but untested.
   - Clamp batches mostly end on "a wait after a write". Merging past those ends is the next cut.
4. **Map Xbox memory as one tiled buffer.** Mirror the guest GPU address space in reserved D3D12 buffers, so guest memory reads skip the page-directory lookup. Estimated at -2 to -5 ms on the card and -4 to -10 ms on the CPU.
5. **Translate the shaders that are still dropped.** A few compute shaders fail with "no wave32 lowering for this wave64 program" or "a descriptor read only as data", and their work is left out of the picture. Run with `VAEL_WAVE_WHY=1` and `VAEL_DESC_WHY=1` to find the exact cause, then fix the translator.
6. **Turn the switches that work into defaults,** and delete the old code paths and the switches that were proven harmful.

## How to measure

- Run headless, with `VAEL_HEADLESS=1` and `VAEL_RUN_SECONDS=75`, from a save at a busy spot. Score only the seconds with 45,000 or more descriptor slots a frame.
- Judge card-side changes by the card's busy ms. That number holds within about 1 ms between runs, while the whole-frame ms swings by about 5 ms.
- Don't build or run anything else while a test runs.
- Use `VAEL_CARD_RANK=30` for a per-program card time breakdown. Its timestamps add about 15% to each program's time.
