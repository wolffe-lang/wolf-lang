# wolf

<img src="https://raw.githubusercontent.com/wolffe-lang/wolf-lang/trunk/assets/wolf-logo.svg" alt="the wolf mark" width="120" align="right"/>

Wolf is a compiled systems language. Memory lives in regions that the
compiler infers, so programs carry no lifetime annotations. Allocation
goes through arenas by default. A region moves between tasks instead of
being shared, which is what makes concurrent access safe, and the
aliasing information that produces is available to the optimizer.
Arithmetic is checked in every profile, including release.

Wolf is pre-alpha. The surface still moves.

[Loops, queries and guards](https://github.com/wolffe-lang/wolf-lang/blob/trunk/docs/programming-idioms.md) introduces range
loops, the shipped eager combinators, one-statement `if` guards and error
propagation with `?` and `else return`.

## Install

```sh
brew tap wolffe-lang/wolf && brew install wolf     # builds from source
yay -S wolf-lang-bin                              # Arch, prebuilt (wolf-lang builds)
```

Archives for linux x86-64, linux aarch64, macOS aarch64 and windows
x86-64 are on the [releases](https://github.com/wolffe-lang/wolf-lang/releases)
page. The linux archives need **glibc 2.35 or later** (Ubuntu 22.04,
Debian 12, Fedora 36 and later); each is built on Ubuntu 22.04 and run,
one program per tier, on a 22.04 host before the release is published
(#447). [`docs/platforms.md`](https://github.com/wolffe-lang/wolf-lang/blob/trunk/docs/platforms.md)
says which compiler tiers run on which host. From 0.2.36 the page also carries `wolf-rt-<version>-x86_64-unknown-linux-musl.tar.gz`:
the runtime, `libwolf_rt.a`, built for musl (the recipe PAX's image uses),
for linking wolf objects statically against musl; its digests are in the
release notes (#935). Take the objects and the runtime from the same
release: the compiler's entry hands the program's arguments to the
runtime (#962), and an object an older compiler made links but reads no
arguments under musl.

```sh
printf 'fn main() {\n  print("hello, wolf")\n}\n' > hello.lu
wolf run hello.lu
```

The interpreter, [lupin](https://github.com/wolffe-lang/wolf-interp),
installs the same two ways (`lupin`, `lupin-bin`).

## What runs today

The current release is v0.2.51, under the codename wolfgang. See the
[0.2.51 release note](https://github.com/wolffe-lang/wolf-lang/blob/trunk/docs/releases/0.2.51.md)
for text from `env_get` and `fs_read_text` that is freed with its region,
`u64_mul_wide`, C blocks with addresses of their own on the checked machine,
and the faults that are known. Wolf 0.2.51 pairs with lupin 0.1.65 and the
same bundled standard library as 0.2.50.
The [0.2.50 release note](https://github.com/wolffe-lang/wolf-lang/blob/trunk/docs/releases/0.2.50.md)
covers faster release builds of large programs, cheaper program starts on
Linux, safe kills and cancels inside `par`, and `wolf build --static`.
The [0.2.49 release note](https://github.com/wolffe-lang/wolf-lang/blob/trunk/docs/releases/0.2.49.md)
covers nonblocking TCP connects, the checked machine’s shadow ledger and
region lifetime changes.
The [0.2.48 release note](https://github.com/wolffe-lang/wolf-lang/blob/trunk/docs/releases/0.2.48.md)
covers faster release compilation and `os_setpriority_pid`.
The [0.2.47 release note](https://github.com/wolffe-lang/wolf-lang/blob/trunk/docs/releases/0.2.47.md)
covers the first two runtime entries with a versioned C contract and the
runtime reactor's thread starting at the first park.

From 0.2.46, wolf accepts scoped binding headers:
`if let n = read(); n > 0 { ... }` and
`while var n = read(); n > 0 { ... }`. An if binding covers the whole
else chain; a while binding is fresh before every test, including after
continue. The literal semicolon and braced body are required. This is not
an assignment expression or a pattern test. Logical operators remain
bool-only; write `if ready then action()` for a unit-returning action.
See
[scoped binding headers](https://github.com/wolffe-lang/wolf-lang/blob/trunk/spec/01-grammar.md#34-control-flow-as-expressions-gramexprflow).

From 0.2.46, wolf can also copy a block of a list's elements to another place
in the same list in one move: `(mut xs).copy_within(a..b, to)` copies
`xs[a..b]` to the positions from `to` on, and the two ranges may overlap.
It works on lists whose elements hold no storage elsewhere: integers,
floats, `bool`, `char`, `byte`, and tuples, structs and enums made of
those. A list of any other element type is refused with E1017. On both
compiled tiers the copy is one `memmove`; a range outside the list traps
`bounds` before anything moves. See `[mem.list.copy-within]` in the
[memory model](https://github.com/wolffe-lang/wolf-lang/blob/trunk/spec/02-memory-model.md).

From 0.2.47, the runtime archive (`libwolf_rt.a`) publishes two entries a
second implementation may call from C: `__wolf_rt_host1_env_args` answers
`env_args()` and `__wolf_rt_host1_fs_read_text` answers
`fs_read_text(path)`. Their prototypes, failure tags and preconditions are
a versioned contract: a change renames the entry. Every other runtime entry
stays internal until v1. See `[abi.native.host]` in the
[ABI chapter](https://github.com/wolffe-lang/wolf-lang/blob/trunk/spec/04-abi.md).
Wolf 0.2.49 adds four entries on the same terms, under
`[abi.native.region]`: `__wolf_rt_region1_new`, `__wolf_rt_region1_enter` and
`__wolf_rt_region1_free` make a region, make it ambient and free it, and
`__wolf_rt_map1_enter` makes a map's own region ambient.
From 0.2.47 too, a program that names a parking net call starts the
runtime reactor's thread the first time a task parks, not before `main`,
so a program that never parks runs as one thread.

From 0.2.48, a release build no longer redoes whole-program analysis for
every function it optimizes. On one large unit of the PAX kernel, the
compile up to the release tier's LLVM IR took 696.0 s with 0.2.47 and
108.2 s with 0.2.48's source, one run each on the same Linux host; the
emitted IR was identical. Inlining is now most of what remains.

From 0.2.50, `wolf build --static` on Linux x86-64 links with musl and makes
a program that is one file and loads no library. It is off by default, and it
refuses `import c` and inline C. See
[`docs/cli.md`](https://github.com/wolffe-lang/wolf-lang/blob/trunk/docs/cli.md).

There are two compilation tiers. `wolf build` and `wolf run` compile
`.lu` source to native machine code through the compiler's own backend,
without LLVM. `wolf build --release` goes through LLVM. The two tiers
agree on every corpus program that runs, on linux x86-64 and macOS
aarch64, and the release tier's M2 gate (a thirteen-kernel suite against
`clang -O3`) holds. On windows x86-64 the native tier runs with the task
layer: `hello.exe` builds and runs, traps report and exit 134, and
`spawn`, scopes, `proc`, channels, `select`, `sync`/`when` and
`os.signal` all work. The release tier and external `reload`/`upgrade`
signal delivery do not run on windows yet. [`docs/platforms.md`](https://github.com/wolffe-lang/wolf-lang/blob/trunk/docs/platforms.md)
is the per-host ledger.

From 0.2.36 the compiler supports hand-declared C variadic calls and
exported variadic functions on Linux x86-64 and `x86_64-unknown-none`.
`VaList` and `va_start`, `va_arg`, `va_copy`, `va_end` provide list access;
C's `va_list` parameter is spelled `*VaList`. Other targets report E0826,
and the checked machine refuses these calls by name.

The compiler also accepts `--assembler PATH` (or `WOLF_AS`)
for assembly files listed in the root `wolf.pkg`. The flag wins over the
environment, and failures are not retried with another tool. The default
remains the target's C driver. Selecting an assembler does not replace the
linker or the release compiler's LLVM path. See `wolf build --help` and
[the assembly contract](https://github.com/wolffe-lang/wolf-lang/blob/trunk/spec/04-abi.md#6-assembly-abiasm).

On native Linux, `--linker PATH` (or `WOLF_LD`) selects a cc-shaped
linker such as ligature. CLI selection wins over the environment; a
failed tool or invalid ELF output is not retried through cc. Without
either, a `ligature` installed beside `wolf` (in the same directory) is the
default, and the build names it and its version in a note. On a machine that
keeps `wolf` and `ligature` side by side, such as in `~/.local/bin`, builds
therefore link with ligature; `WOLF_LD=cc` keeps the old link. Without one,
the cc link asks for lld whenever an `ld.lld` is on PATH, and the build
names that ld.lld in a note; `WOLF_LD=cc` keeps the system linker. Ligature
needs a matching musl runtime (`WOLF_RT_LIB`) and sysroot
(`LIGATURE_SYSROOT`); the flag does not replace either. This does not
add hosted Windows, Mach-O or foreign-target linking. See
[linker control](https://github.com/wolffe-lang/wolf-lang/blob/trunk/spec/04-abi.md#7-linker-control-abilink).

Wolf enforces module/name/ABI function order across codegen units
on hosted ELF and Mach-O. `--cold-function <qualified-name>` can be repeated
to place selected out-of-line functions in a separate region. ELF cold code
occupies whole pages, separate from startup code. Cold placement can change
hot-code geometry and RSS in either direction: measure it per program rather
than assuming a smaller working set. Selected ELF linkers, ligature
included, must accept the ordering scripts. Ordinary COFF builds remain
available without this layout guarantee; there `--verbose` says so, and
cold requests are refused by name.
See [function placement](https://github.com/wolffe-lang/wolf-lang/blob/trunk/docs/cli.md#function-placement)
for the target rules, cache behavior, and measurement caveats.

From 0.2.37, long compilations show the current unit and phase on a terminal.
Non-interactive builds add no output until 30 seconds without output, then
heartbeat every 60 seconds. `--quiet` hides this reporter, not diagnostics;
`--timings` and `--timings=json:<file>` record where compilation time went.
These apply to build/run/test compilation, not program execution. See the
[CLI timing schema](https://github.com/wolffe-lang/wolf-lang/blob/trunk/docs/cli.md) for nested and parallel elapsed scopes.

From 0.2.39, a program can start a child in a session of its own
(`os_spawn_session`, `os_setsid`, `os_sid`) and open a pseudo-terminal,
name its slave, set its size and read or set its modes by RFC 4254 opcode
(`os_term_open_pty`, `os_term_pty_name`, `os_term_set_size`,
`os_term_attr`, `os_term_set_attr`), on Linux and macOS; windows answers
`unsupported`. See `[os.proc.session]` and `[os.term.pty]` in
[the OS chapter](https://github.com/wolffe-lang/wolf-lang/blob/trunk/spec/11-os.md).

From 0.2.40, a program can wait on files, sockets and signals in one call
and learn of every handle that is ready (`os_wait_ready`), or keep its
handles in a readiness set the kernel holds (`os_ready_open`,
`os_ready_set`, `os_ready_wait`, `os_ready_close`: epoll on Linux, kqueue
on macOS); `net_write_some` sends once and answers what the host took,
and `net_peer_cred` names a Unix-domain stream's peer. Windows answers
`unsupported` for the waits and the set. See `[os.ready.wait]` and
`[os.ready.set]` in
[the OS chapter](https://github.com/wolffe-lang/wolf-lang/blob/trunk/spec/11-os.md).

From 0.2.41, a dial can carry a budget: `net_connect_within(addr,
within_ms)` answers `timeout` once the budget is spent, over every address
the name resolves to. On Linux a program can be a child subreaper
(`os_subreaper_set`, `os_subreaper`) and reap the orphans it adopts
without touching its own children (`os_wait_adopted_poll`); macOS and
windows answer `unsupported`. See `[os.net.connect.within]`,
`[os.proc.subreaper]` and `[os.proc.poll.adopted]` in
[the OS chapter](https://github.com/wolffe-lang/wolf-lang/blob/trunk/spec/11-os.md).

From 0.2.42, `os_hostname()` answers the name of the machine a program runs
on: the kernel's node name, read on every call, with no domain added and no
lookup made. Windows answers `unsupported`. See `[os.hostname]` in
[the OS chapter](https://github.com/wolffe-lang/wolf-lang/blob/trunk/spec/11-os.md).

From 0.2.43, a name can be resolved inside a bound
(`net_resolve`, `net_resolve_until`: numeric addresses in the host
resolver's order, `not_found` apart from a temporary failure, at most four
lookups in flight), numeric addresses can be dialled against one end
(`net_connect_addrs_within`, `net_connect_addrs_until`, with a new
`unreachable` row), and a byte read or write can carry an absolute end on
`time_now_ms`'s clock (`net_read_bytes_until`, `net_write_bytes_until`).
See `[os.net.resolve]`, `[os.net.connect.addrs]` and `[os.net.io.until]` in
[the OS chapter](https://github.com/wolffe-lang/wolf-lang/blob/trunk/spec/11-os.md).

From 0.2.45, a directory can be read through one fixed 4096-byte buffer
(`fs_dir_stream_open`, `fs_dir_stream_next`, `fs_dir_stream_close`), a held
file's times set to the nanosecond (`fs_set_times_fd`), a regular file
opened with exactly the access asked for (`fs_open_regular`) and a file
renamed without ever replacing another (`fs_rename_noreplace`). A backup
inventory can walk an already held directory within a budget
(`fs_dir_cursor_open`, `fs_dir_cursor_next`, `fs_dir_cursor_close`) and
address one raw-byte component of it, with its identity checked
(`fs_lstat_component`, `fs_open_component`, `fs_read_link_component`).
Existing file calls are unchanged. Windows declines all twelve; FreeBSD
declines the stream, the three exact calls and opening a cursor, and serves
the component calls. See `[os.fs.dir.stream]`, `[os.fs.times.fd]`,
`[os.fs.open.regular]`, `[os.fs.rename.noreplace]`, `[os.fs.cursor]` and
`[os.fs.component]` in
[the OS chapter](https://github.com/wolffe-lang/wolf-lang/blob/trunk/spec/11-os.md).

### Debugging native programs

Native debug builds describe source scalars, structs, tuples, strings, container
headers, enums and error unions in DWARF. `wolf build -g program.lu` also emits
nonallocated `.debug_frame` information for debugger and profiler stack walks.
Frame pointers remain enabled; this does not introduce runtime unwinding.
Unknown teardown forms are reported as `CFI_GAP` and left uncovered rather than
described with an incorrect unwind rule. The release tier does not yet emit
source debug information and refuses `-g`.

### Building from source

```sh
cargo build --release -p wolf_driver -p wolf_rt
./target/release/wolf run corpus/hello.lu
```

```console
hello, wolf
```

`wolf --version` describes the build it came from. A build made at
a release tag prints the bare version. Any other build, including the
one above, prints `version+dev.<commit>`, so an off-tag build cannot be
mistaken for the release. `cargo xtask dist` stamps the commit; a plain
`cargo build` cannot verify one and prints `+dev.unknown`.

[`CHANGELOG.md`](https://github.com/wolffe-lang/wolf-lang/blob/trunk/CHANGELOG.md)
tells the history of v0.2.48 by campaign, and
[`docs/release/NOTES-v0.1.0.md`](https://github.com/wolffe-lang/wolf-lang/blob/trunk/docs/release/NOTES-v0.1.0.md)
describes the first release feature by feature.

## The standard library

The standard library is its own repository,
[wolf-std](https://github.com/wolffe-lang/wolf-std). The release archive
carries it, pinned to the commit `crates/wolf_driver/STD-PIN` names, as
`std/` beside the `wolf` binary (`std/STD-REV` records the commit), and
that copy is the default: `use std.env` works from an unpacked archive
with nothing set. A `wolf` built from source has no `std/` beside it, so
there `use std.…` resolves against a small built-in stub, which is why
`use std.list` reports that module `std` has no item named `list`.
Point the compiler at a wolf-std checkout and the real tree answers:

```sh
git clone https://github.com/wolffe-lang/wolf-std
export WOLF_STD="$PWD/wolf-std/std"
wolf run main.lu
```

`--std-root <dir>` does the same for one invocation and overrides
`WOLF_STD`; both override a `std` path dependency in `wolf.pkg`, and all
three override the `std/` beside the binary, which a freestanding
build (`--target x86_64-unknown-none`) never reads. The directory tree is the
namespace: `use std.list` names `<root>/list/`.

## Where things are

| path | what |
|---|---|
| [`spec/`](https://github.com/wolffe-lang/wolf-lang/tree/trunk/spec) | the normative language specification: grammar, memory model, concurrency, ABI, conformance |
| [`corpus/`](https://github.com/wolffe-lang/wolf-lang/tree/trunk/corpus) | the conformance corpus. Every program states its expected outcome in a `//!` header, and CI checks it |
| `crates/` | the compiler, the runtime (`wolf_rt`), and the driver |
| [`docs/`](https://github.com/wolffe-lang/wolf-lang/tree/trunk/docs) | the diagnostic catalog, the module rules, the lint triage ledger, the release notes |

The reference interpreter is a separate implementation in
[wolf-interp](https://github.com/wolffe-lang/wolf-interp). The two
share the spec and the corpus and no code, and each is tested against
the other.

[CONTRIBUTING.md](https://github.com/wolffe-lang/wolf-lang/blob/trunk/CONTRIBUTING.md)
has the gates and the commit conventions.

## License

[GPL-3.0-or-later](https://github.com/wolffe-lang/wolf-lang/blob/trunk/LICENSE).
The runtime library (`wolf_rt`) carries the
[wolf Runtime Library Exception](https://github.com/wolffe-lang/wolf-lang/blob/trunk/crates/wolf_rt/LICENSE-EXCEPTION),
so programs you compile with wolf are yours, under any license you
choose. The
[wolf Training Data Permission](https://github.com/wolffe-lang/wolf-lang/blob/trunk/LICENSE-TRAINING-DATA)
lets you train models on this repository's text and ship excerpts of it
in datasets under CC BY 4.0.
