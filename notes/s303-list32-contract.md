# The list entries of the native runtime, in the ABI chapter

The prediction is `notes/s303-prediction.md`, committed before the row and the text.

## Why

0.2.42 moved the native ABI to `wolf-abi-3`. A list's header lost its element size, and the runtime
entries whose arguments changed were renamed (`__wolf_rt_list32_*`, `__wolf_rt_par32_map`). The ABI
chapter stated only the rule behind that: an entry whose contract changes is renamed. It did not say what
any entry takes. A compiler that emits its own calls into `libwolf_rt.a` works from documented meanings,
not from the runtime's source, so it could not move to the new runtime.

## What the chapter now says

Two clauses in `spec/04-abi.md` §1, after `[abi.native.closure.object]`:

- `[abi.native.list]`: a list is the address of a 32-byte header of four 8-byte words. `data`, `len` and
  `cap` (offsets 0, 8 and 16) are read by compiled code; `len` is the only one compiled code stores, and
  only with a value in `0..=cap`. `region` (offset 24) is the runtime's alone. Element `i` is the `elem`
  bytes at `data + i × elem`. The header and every buffer of a list live in the region that was ambient
  when the list was made. Every entry that moves elements takes `elem`, the same on every call for one
  list.
- `[abi.native.list.entries]`: the twelve entries, each with its arguments in order, its answer and its
  meaning: `__wolf_rt_list32_new`, `_push`, `_reserve`, `_read`, `_write`, `_pop`, `_slice`, `_copy` and
  `_enter`; `__wolf_rt_list_len` and `__wolf_rt_list_clear`, whose names did not change; and
  `__wolf_rt_par32_map`. The nine names of the 40-byte header are listed as retired.

Nothing in the compiler, the runtime or the corpus changes. The text describes 0.2.42 as shipped.

## How it is checked

`crates/wolf_driver/tests/list_abi_spec.rs` reads both tables from the chapter and checks them, both
ways, against four witnesses:

- the codegen's runtime symbol table, for each entry's arity and whether it answers;
- the runtime's own `extern "C"` signatures, for the order of the arguments (one stated mapping of the
  runtime's longer parameter names to the chapter's);
- `wolf_rt::list::DEBUG_LAYOUT`, the runtime's real header layout;
- and, on unix hosts, the symbols the runtime archive defines (`nm`): every listed entry, no other list
  entry, and none of the retired names.

`WOLF_RT_ARCHIVE=/path/to/libwolf_rt.a` points the last test at another archive, so a released archive is
checked the same way:

```
WOLF_RT_ARCHIVE=$PWD/libwolf_rt.a cargo test -p wolf_driver --test list_abi_spec \
    the_runtime_archive_defines_exactly_the_chapter_entries
```

A plant swaps `reserve`'s count and element size in the table. The arity is unchanged, so only the
argument-order test can see it, and it does, by name.

## For a program that calls the runtime itself

- Rename the seven or nine calls and pass `elem` where the table says. `reserve` takes the count before the
  size; `push`, `pop`, `read` and `write` take the size before the caller's slot; `slice` takes it last.
- A direct read of `data`, `len` or `cap` stays as it was. A read of the old region word (offset 32) must
  become a call to `__wolf_rt_list32_enter`, whose answer goes back to `__wolf_rt_region_ambient_leave`.
- An object built for the old header does not link against 0.2.42's runtime, and an object built for the
  new one does not link against an older runtime.
