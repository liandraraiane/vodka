# CPU profile and live-metrics tools (Windows)

These are two helpers for questions that the F9 panel, the host lines in the log and `LARP_CARD_TIMES` cannot answer. The first shows which threads and functions of `vodka.exe` use the CPU. The second shows what the GPU engines, the game's threads and memory are doing while the game runs. Both work on any build, including the published one, and need no rebuild. For instrumented zones and frame marks, build with the `tracy` feature (`crates/larp-tracy`) and use Tracy instead. Nothing here changes VODKA's code, settings or caches.

| Tool | What it does |
|---|---|
| `profile-cpu.ps1` | Records a CPU sampling profile of the running `vodka.exe` with [samply](https://github.com/mstange/samply) for a fixed time, then converts it with `samply import`. It asks for one administrator prompt (ETW), which runs `profile-cpu-elevated.ps1`. |
| `profile-summary/` | A standalone Rust crate. It lists the busiest threads of a samply profile and, for each, the hottest functions by self and inclusive CPU time, weighted by `threadCPUDelta` and filtered by process name. |
| `capture-metrics.ps1` | While the game runs, it writes these to CSV every second: `nvidia-smi` readings, the GPU engine utilisation of `vodka.exe` by engine type (3D / Compute / Copy), commit and hard faults, per-core CPU, and per-thread CPU of `vodka.exe`. |

Adapted from the author's own `tools/perf` (larpcity/larp #3377), including the fixes from its review.

## CPU profile

Tested with samply 0.13.1. `samply import --unstable-presymbolicate` is, as its name says, not a stable interface. If a newer samply changes it, install that version.

```powershell
cargo install samply --version 0.13.1 --locked
cargo build --release --locked --manifest-path scripts\perf\profile-summary\Cargo.toml
# In the world, in a heavy scene:
powershell -File scripts\perf\profile-cpu.ps1 -DurationS 60 -OutDir .\vodka-profile\candidate
scripts\perf\profile-summary\target\release\profile-summary.exe .\vodka-profile\candidate\vodka-cpu.json.gz 6 25 vodka
```

- On Windows, `samply record -p <pid>` ignores its duration and waits for Ctrl+C. Until then it keeps the "NT Kernel Logger" session running and its `.kernel.etl` growing (7 GB in 6 minutes here). After `-DurationS`, the elevated script therefore stops the samply it started (by process id, and no other) and that samply's kernel session. The trace is then converted with `samply import`.
- **The "NT Kernel Logger" is one session for the whole system.** The script stops it only when it can prove the session belongs to this run:
  - The session must log to this run's `vodka-cpu.kernel.etl`, in an output folder that must not already hold that file.
  - The script reads the log file with `Get-EtwTraceSession`. Its `LocalFilePath` does not depend on the Windows language.
  - If another tool holds the session before, during or after the recording (WPR/xperf, another profiler, a vendor or anti-cheat tool), the session is left running and `samply-record.log` reports a skipped or incomplete trace.
  - The rule is in `kernel-session.ps1`. `scripts\tests\perf-kernel-session.ps1` replays those races with fakes, with no elevation and no real session: `powershell -NoProfile -ExecutionPolicy Bypass -File scripts\tests\perf-kernel-session.ps1`.
- `-ProcessId` picks the process when more than one matches. The default is the `vodka` process with the largest working set.
- The elevated script is a file of this repository and gets its paths as `-File` parameters. No path is pasted into script text, so a folder name with an apostrophe is just a name.
- An ETW import samples every thread of the system, including sleeping ones. `profile-summary` weights samples by `threadCPUDelta` (CPU time actually used) and filters by process name, so idle threads do not dominate.
- `profile-summary` decodes one thread at a time from the file. Its memory use is about the file's size plus one thread, not the whole profile expanded. Its tests (`cargo test --locked`) pin the self and inclusive accounting on a small fixture. Bad input gives an error and a failing exit code, not a panic.
- **Symbols.** When samply 0.13.1 imports an ETL trace, it does not write the `.syms.json` sidecar that `--unstable-presymbolicate` promises, even with `--symbol-dir` pointing at the PDB. `profile-summary` therefore shows frames as module plus offset (`vodka.pdb+0xce9ef7`). That is enough to see which threads and which modules (VODKA, the driver, `ntdll` waits) use the CPU. For function names, open the profile with `samply load .\vodka-profile\candidate\vodka-cpu.json.gz`, which resolves symbols from the PDBs on demand. A local `cargo build --release` writes `vodka.pdb` beside `vodka.exe`; the published package has none. If a later samply writes the sidecar, `profile-summary` uses it.

## Live metrics

```powershell
powershell -File scripts\perf\capture-metrics.ps1 -DurationS 90 -OutDir .\vodka-capture\baseline
# A second card, or PresentMon outside PATH:
powershell -File scripts\perf\capture-metrics.ps1 -GpuIndex 1 -PresentMon C:\Tools\PresentMon-2.3.0-x64.exe
```

- Task Manager's "GPU %" shows only the busiest single engine. The per-engine split shows whether the 3D engine is really saturated. The `nvidia-smi` power and clocks next to it show whether the GPU is computing or waiting (for example, 3D engine 92% busy at 100 W of a 170 W limit, with no throttle reason).
- `nvidia-smi` reads the card set by `-GpuIndex` (default 0; `nvidia-smi -L` lists them). If it fails (a driver reset, a wrong `-GpuIndex`), the script says so once and leaves its columns out.
- Memory, CPU and GPU engine figures come from the locale-independent WMI performance classes, because `Get-Counter` paths are localized on non-English Windows. For example, `\GPU Engine(*)` fails on a German or Portuguese Windows.
- `-ProcessId` picks the process when more than one matches.
- Thread rows carry the thread's name (`GetThreadDescription`, set by Rust's std for named threads such as `larp-list-3`) and the module plus offset of its start address, which tells unnamed threads apart. `thread-groups.csv` sums CPU over the whole capture by group: the name without its trailing number, else the start address. All of the title's own threads start at one function, so they add up to one row (for example `(vodka.exe+0x8144e0)`, which is `larp_hle::modules::placement::title_start` in the build measured). That row, `larp-list` and `nv.sl.dlss_g.*` show whether a CPU rise comes from the title, from VODKA's translation workers or from frame generation.
- PresentMon (a 2.x console build, which takes `--process_id` / `--output_file`) runs alongside when given with `-PresentMon` or when `PresentMon.exe` is on `PATH`. It is not downloaded.
