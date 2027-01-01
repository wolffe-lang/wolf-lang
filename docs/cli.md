# Build output and timings

`wolf build` compiles an entry file; `wolf run` compiles it and executes the
result. `wolf test` compiles each test file before running its tests. Build
flags for `run` go **before the entry file**; later words belong to the
program. `wolf build --help` lists the complete flag surface.

## Function placement

Hosted ELF and Mach-O builds order functions by defining module, qualified
function name, and ABI symbol. The final link enforces this order across
codegen units; optimization clusters and parallel worker completion do not
choose physical placement. This is not an address-stability ABI: growing code
can shift later addresses, and optimization can change function sizes.
Explicit source sections and freestanding linker scripts retain their own
placement rules.

`--cold-function <qualified-name>` selects an out-of-line cold function. Repeat
it to select several functions; duplicate names and option order do not change
the result. Each name must match exactly one function after lowering, before
optimization. `--emit=wir` exposes these qualified names; `--codegen-report`
lists the optimized survivors. A missing match, an empty option, or a conflict
with `#[section]` is an error. It is a build/run option, not a language
attribute or an interpreter option.

When selecting a method, copy its exact name from `--emit=wir`. A method
can name both the receiver's module and the trait's module. For example,
`0t4.west.Shape.sides` names the method on `west.Shape`; the `0t4` marks a
type owner whose module path is four bytes long. A `0r` marker introduces
a trait owner. A `0q` segment in a specialization encodes a module-qualified
type argument. A leading `0a` segment encodes the whole receiver type, and
stands only where two `impl` blocks of one type repeat a method for different
arguments. These names also appear inside native symbols, so update
saved debugger, profiler and cold-function selections after rebuilding.
An `export fn` keeps its unmangled C name.

```sh
wolf build --release --cold-function ui.render --cold-function ui.format main.lu
wolf run --cold-function ui.render main.lu
```

On ELF, ordinary Wolf code is collected in `.text.wolf`, and `.wolf.cold`
owns whole host pages, including padding at its end. Startup sections such as
`.init`, `.fini`, and `.plt` cannot share those pages. GNU ld and lld are
supported through the default C driver or `--linker`; a selected driver must
accept section sorting and generated supplemental linker scripts. Unsupported
arguments, an incorrect final order, or shared cold/startup pages fail the
build rather than silently losing the policy. An external consumer of
`--emit=obj` must provide equivalent ordering when it links the objects.

ligature, selected (through `--linker` or `WOLF_LD`) or the default one installed beside `wolf` on Linux, is
one more such driver: it orders input sections (ligature#51), so it receives the same arguments and its output is
checked the same way, and `--cold-function` links through it. A ligature older than ligature#51 refuses every link
with `ligature: unsupported linker option --sort-section=name (ld.lld 17 options)`; update it, or select another
linker with `--linker` or `WOLF_LD`.

On Mach-O, an order file arranges function atoms across objects and
`__TEXT,__wolf_cold` holds selected bodies. Native cold definitions can add an
emission object; this happens after optimization. COFF keeps its existing
native compilation and linking behavior; `--verbose` notes that the stable
layout guarantee does not apply. `--cold-function` is refused by name there.
Freestanding builds use their existing sections and linker scripts instead
of this option.

**Measure cold placement on the actual program.** A selected function cannot
be inlined or deduplicated into hot code. This can also change inlining among
helpers, code sizes, and hot-code offsets. Moving even a small amount of code
changes page boundaries and neighboring faulted-in pages. A separate cold
section therefore does not promise lower RSS or faster execution. Keep total
RSS accounting, count every executable mapping rather than only `.text`, and
compare both enabled and disabled paths. The layout-policy version, the cold
selection, and whether the objects are ordered are part of object-cache
keys; warm and uncached builds use the same placement rules. Whole-script executable cache keys also include
the code-generation policy, so a warm script cannot ignore a changed cold
request or compilation tier.

## Codegen units

`wolf build --release` splits a program into up to eight codegen units, which
clang compiles in parallel. clang inlines only within a unit, so whether a call
is inlined depends on which unit each function lands in, and an edit elsewhere
in the program can move a function to another unit. `--codegen-report` prints
one `cluster` line per unit, with the functions it holds.

`--one-unit`, with `--release`, builds the program as one codegen unit, on
`wolf build` and `wolf run`. Every call is then one clang may inline, and the
binary no longer depends on how the program splits. It gives up parallel
codegen: the release build takes longer, and the one clang process holds the
whole program's IR in memory. `--verbose` prints `codegen 1 unit(s)`. The debug
tier refuses the flag by name. The release object cache keys each unit on its
content, and a cached script's key includes the setting, so switching it
rebuilds once.

```sh
wolf build --release --one-unit main.lu
```

## A static program

`wolf build --static main.lu`, on Linux x86-64, links with musl in place of the system's C library. The program is one
file: it loads nothing at start, and runs on a Linux system whatever C library that system has. Without the flag a build
is what it was. Every other host refuses the flag by name.

The files to link with come from the release's `wolf-rt-<version>-x86_64-unknown-linux-musl.tar.gz`: the runtime built
for musl, musl itself, its start files and the unwinder. Unpack it beside `wolf`, or name its directory in
`WOLF_STATIC_DIR`.

What it saves and what it costs, measured once on Linux x86-64 with wolf 0.2.44. Memory is resident memory:

| | default | `--static` |
| --- | --- | --- |
| an empty program at its exit | 1,912 KiB | 392 KiB |
| a shell at its prompt | 5,636 KiB | 3,864 KiB |
| start to end, an empty program | 263 µs | 85 µs |
| start to end, a shell with nothing to do | 383 µs | 152 µs |
| a script that only allocates | 432 ms | 504 ms |

- **Allocation is slower,** about 16 percent on that script.
- **Copies of one program share the C library's pages.** Ten of those shells took 24,512 KiB together by default and
  21,308 KiB static, so each copy after the first saves about 160 KiB, not 1,772.
- `import c` and inline C are refused, because C is read with the system's headers. An `extern "c" fn` that musl defines
  links.
- The program's target is `x86_64-unknown-linux-musl`, which `#[cfg(target = "…")]` reads.
- User and host names are looked up by musl, which reads the files and asks DNS and knows no other source.
- A fix in the C library reaches the program when it is built again.

## Stripping

`--strip=debug` and `--strip=all` (on `wolf build` and `wolf run`, either tier) leave debug information out of
the executable. Without the flag a build keeps it, as before.

- On Linux, a wolf executable carries the runtime's DWARF, most of a static binary's size. `--strip=debug` drops
  every `.debug_*` section; `--strip=all` drops the symbol table too.
- On macOS the executable holds a debug map and `dsymutil` writes the DWARF to `<out>.dSYM`. `--strip=debug`
  writes neither; `--strip=all` then also runs `strip`, so `nm` names no wolf function.

What each level loses:

| | `--strip=debug` | `--strip=all` |
| --- | --- | --- |
| source lines and stepping in gdb and lldb | lost | lost |
| source lines in perf and addr2line, variable locations | lost | lost |
| wolf's debugger on the binary | lost | lost |
| function names in profiles, backtraces and `nm` | kept | lost |
| wolf's trap report, `at file:line:col` | kept | kept |

The trap report comes from sites compiled into the program, not from DWARF, so every level keeps it.

A selected linker (`--linker`, `WOLF_LD`) and the default ligature beside `wolf` receive `-Wl,--strip-debug` or
`-Wl,--strip-all` (ligature strips since ligature#55). A freestanding target and the hosted Windows link refuse
`--strip` by name. `--strip` through ligature needs one at or after ligature#55 (ligature `38f080e7` has it); an older
one stops the link itself with `ligature: unsupported linker option --strip-all (ld.lld 17 options)` (or
`--strip-debug`), and the build fails naming the linker. On Linux,
`--strip=all` leaves no symbols to check the stable function layout against, so that check is skipped
(`--verbose` says so); the layout arguments are still passed.

```sh
wolf build --strip=debug main.lu
```

## Progress

On a terminal, stderr shows a single updating `Building` line: completed /
planned codegen units, the current unit, tier, phase, elapsed seconds in that
operation, and the number of reused object units. Before codegen the unit
count is not yet known. Release codegen units are whole-program clusters;
native codegen units normally correspond to source modules (Mach-O cold
selection can split a module's emission). Parallel workers may finish in any
order. The displayed operation is the most recently started active pass or
unit (otherwise the package phase), not a sum of all workers' progress.
Narrow terminals shorten the line. Diagnostics clear it before printing.
The line is removed on completion, rejection, refusal, and terminal interrupt.

When stderr is not a terminal, fast builds add **no output**. After 30 seconds
without compiler or tool output, stderr receives a heartbeat:

```text
wolf build: still in midend/licm of edit (30 s)
```

While the build remains silent, another heartbeat follows every 60 seconds.
Actual compiler/tool output resets the initial 30-second idle deadline; phase
changes do not. Once a build has emitted a heartbeat, it ends with a line such
as `wolf build: finished release in 894.506s`; failure adds ` (failed)`.
`TERM=dumb` uses this non-interactive form, never cursor controls.

`WOLF_STATUS_AFTER=<seconds>` overrides the initial idle deadline, not the
60-second repeat interval. It accepts a finite decimal from 0 through 86400;
invalid values use 30. This is primarily a testing override.

`-q` / `--quiet` disables progress, heartbeats, completion lines, and text
timing tables. It does **not** suppress diagnostics, `--verbose` output,
test results, or the executed program's output. An explicitly requested JSON
file is still written. Build/run/test carry these options; fmt/fix/doc do not.
`run` and `test` stop compilation reporting before program/test execution.
Native test fallback compilation is reported as a separate build. Script
cache hits that skip compilation have no build to report.

## Worker pool

A compile runs its parallel phases (name resolution and type checking, and in
`--release` the codegen units with their clang runs) on a pool of worker
threads. By default the pool has one thread per CPU the process may use. A
build tool that runs several compiles at once should say how many:

```text
WOLF_JOBS=16 wolf build main.lu
```

`WOLF_JOBS=N` means this compile is one of N running at the same time. Its pool
then has `max(1, CPUs / N)` threads, so N compiles together use about as many
threads as there are CPUs instead of N times that. Unset, or `WOLF_JOBS=1`,
changes nothing. `RAYON_NUM_THREADS` (and the older `RAYON_RS_NUM_CPUS`), when
set to a positive number, still decide the pool and `WOLF_JOBS` is not used.
A `WOLF_JOBS` that is not a whole number from 1 up is refused with exit status
2 and a message naming the variable, for every command.

The count is static: a compile told `WOLF_JOBS=16` takes its share even when
the other fifteen slots happen to be idle. `--verbose` prints the pool once per
build:

```text
wolf build: worker pool of 1 thread (WOLF_JOBS=16 on 16 CPUs)
```

## Timing options

- `--timings`: a table on stderr when compilation ends, including an ordinary
  rejection/refusal. It labels scope, unit, phase, function detail, invocation
  count and elapsed seconds. It never writes stdout.
- `--timings=json:<file>`: writes the following versioned JSON document instead
  of the text table. Quote the whole flag when the path contains spaces. An
  empty/malformed option is a usage error; a file-write failure is a tool
  error, not a successful build. An existing file is replaced.

The options are mutually selected: if repeated, the last timing option wins.
No timing data is wired into performance gates by these flags.

## JSON schema: `wolf-build-timings/1`

```json
{
  "schema": "wolf-build-timings/1",
  "builds": [
    {
      "command": "build",
      "tier": "native",
      "success": true,
      "seconds": 0.15,
      "units": 1,
      "reused": 0,
      "rows": [
        {
          "scope": "unit",
          "unit": "root",
          "phase": "codegen",
          "detail": "",
          "count": 1,
          "seconds": 0.03
        }
      ]
    }
  ]
}
```

`builds` is in compilation order. A build/run invocation normally has one
record; test may have several checked compilations and native fallbacks.
The file is refreshed after each compilation in that command; a new command
starts a new document, not an append-only log. `seconds` is nonnegative elapsed
wall time for that compilation, excluding subsequent program execution.
`success` records compilation success, not a program/test result. Process
termination by a signal cannot promise a completed JSON file.

`units`/`reused` count actual codegen objects/clusters, not parsed files. Checked
test compilation, frontend failure, and WIR-only emission have zero codegen
units. `rows` is deterministically sorted by `(scope, unit, phase, detail)`.
`count` sums completed invocations and `seconds` sums their elapsed durations.
Empty source-module names become `root`. Package operations use the entry
stem or `package`; a test file's package operations use its display path.
Function detail is present where the operation has a function, and empty
otherwise; it is not a stable compiler-symbol identity across versions.

Rows of scope `counter` carry counted work instead of time. Their `count` is
the work and their `seconds` is 0. A release build reports one row for each
nonzero mid-end counter: phase `midend`, with the counter's name as the
detail, the same counters `WOLF_MIDEND_STATS=1` prints. Counts are
deterministic, so one input gives the same counts on every machine.

Scopes:

- `package`: load+resolve, typecheck, mem, WIR lowering, midend, codegen
  preparation, codegen, and link, when reached. Nested `load/lex/parse` and
  `resolve` refine load+resolve; they are **not additional wall time**.
- `unit`: lex/parse and resolve per source module; typecheck, mem/lower,
  mem/check and WIR lowering contributions attributed to a module/function;
  codegen per actual object unit. Cache hits include object-read time.
- `pass`: each executed midend pass, attributed to its source home and
  function; repeated visits/revisits accumulate. Native builds normally run
  no midend passes. `WOLF_MIDEND=1` retains package attribution where no
  whole-program homes are available.

**Do not add nested scopes or parallel contributions to infer wall time.**
Typecheck bodies and release codegen can overlap, so their elapsed sums can
exceed wall time. Global signature building, graph/item work, mem solving,
lowering setup, whole-program orchestration and verification remain package
work; the compiler does not invent per-module allocations for them. Pass
elapsed time includes the pass's own verification, not just its transform.
This is an elapsed-time instrument, not CPU profiling or loop attribution.
