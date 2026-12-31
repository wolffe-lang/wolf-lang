//! The std/prelude stub tables.
//!
//! Until the real standard library lands (the std surface, `9107242` packaging),
//! resolution needs *names only*: the prelude makes a small ambient set
//! resolvable without imports, and a tiny `std` module tree backs
//! `use std.…`. No types, no signatures — those arrive with the actual
//! std. These tables are deliberately one obvious const each, so the
//! whole stub inventory is reviewable at a glance.
//!
//! wolf-lang#591 (wolf-lang#586, wolf-lsp#32): each row of the
//! two ambient tables carries its [`Kind`] and the spec anchor that
//! defines it, and `wolf prelude --json` publishes exactly these rows
//! ([`names`]). The resolver, the W0304 lint and the published list
//! read ONE table, so a name cannot be added to the language without
//! appearing in the list, and the list cannot name what the checker
//! does not resolve. `spec/prelude.json` is the committed copy (beside
//! `anchors.json`, so a consumer that vendors `spec/` has it at every
//! pin); `cargo xtask prelude-diff` diffs it between two tags.

/// What an ambient name is, as the published list spells it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// A built-in scalar type ([`BUILTIN_TYPES`]): `int`, `str`, …
    BuiltinType,
    /// A prelude type name that takes (or may take) type arguments and
    /// is written in type position: `List`, `Map`, `Scope`, `range`, …
    Type,
    /// A callable: the host builtins `[os.host.sigs]` types and the
    /// output helpers.
    Function,
    /// A comptime intrinsic or primitive (`[conf.resolve.ambient]`'s
    /// exception): `assert` and the comptime allowlist.
    Intrinsic,
    /// A corpus stand-in ([`PRELUDE_PROVISIONAL`]), not language.
    Provisional,
}

impl Kind {
    /// The published spelling (`wolf-prelude/0`'s `kind` field).
    pub const fn as_str(self) -> &'static str {
        match self {
            Kind::BuiltinType => "builtin_type",
            Kind::Type => "type",
            Kind::Function => "function",
            Kind::Intrinsic => "intrinsic",
            Kind::Provisional => "provisional",
        }
    }
}

/// One ambient name: its spelling, its kind, and the spec anchor whose
/// clause defines it — `None` where no clause does (a spec debt the
/// published list states rather than papers over with a near miss).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Ambient {
    pub name: &'static str,
    pub kind: Kind,
    pub anchor: Option<&'static str>,
}

/// The anchor of every host builtin: its signature, row included, is
/// `[os.host.sigs]`'s table line (held equal to `host_builtin_sig` by
/// `tests/host_table_spec.rs`).
pub const HOST_SIGS_ANCHOR: &str = "os.host.sigs";

const fn host(name: &'static str) -> Ambient {
    Ambient {
        name,
        kind: Kind::Function,
        anchor: Some(HOST_SIGS_ANCHOR),
    }
}

const fn fun(name: &'static str, anchor: Option<&'static str>) -> Ambient {
    Ambient {
        name,
        kind: Kind::Function,
        anchor,
    }
}

const fn ty(name: &'static str, anchor: Option<&'static str>) -> Ambient {
    Ambient {
        name,
        kind: Kind::Type,
        anchor,
    }
}

const fn intrinsic(name: &'static str, anchor: Option<&'static str>) -> Ambient {
    Ambient {
        name,
        kind: Kind::Intrinsic,
        anchor,
    }
}

const fn stand_in(name: &'static str) -> Ambient {
    Ambient {
        name,
        kind: Kind::Provisional,
        anchor: None,
    }
}

const fn prim(name: &'static str, anchor: Option<&'static str>) -> Ambient {
    Ambient {
        name,
        kind: Kind::BuiltinType,
        anchor,
    }
}

/// Ambient prelude names: resolvable in every file with no import.
///
/// The trailing group are provisional stand-ins that the early corpus
/// programs call as if they were std (`worker()`, `acquire()`, …); they
/// retire the moment the real std surface replaces them — keeping
/// the corpus resolving cleanly is what the stub is *for* this sprint.
pub const PRELUDE: &[Ambient] = &[
    // io (`5be3dd2`: stderr writers mirror print; `read_line` is the stdin
    // read — checked lane only until native str materialization lands)
    fun("print", None),
    fun("print_raw", None),
    fun("eprint", None),
    fun("eprint_raw", None),
    host("read_line"),
    // collections & sync (report 07, the concurrency surface)
    ty("List", Some("type.list.lit")),
    ty("Map", Some("type.map")),
    ty("Pool", Some("mem.shared.handle")),
    ty("Mutex", Some("conc.mm.hb.mutex")),
    ty("channel", Some("conc.chan.type")),
    // wolf-lang#593 (`[conc.mm.fence]`, K5 = A): the fence builtin. Its order
    // operand's `Order` is no prelude name: an order operand is a mark,
    // not an expression (`[conc.mm.atomic.order]`).
    fun("fence", Some("conc.mm.fence")),
    // the concurrency handle types (wolf-lang#430, wolf-lang#316; BACKLOG B21
    // rules the spelling): `Scope` is `scope name { … }`'s handle and
    // `Proc[T]` is `spawn proc f(…)`'s, T being the completion value
    // the join collects (wolf-lang#110). Named here — not admitted as
    // the lowercase keywords in type position the way `region` is —
    // so `[conc.task.scope]`'s handle-as-parameter is writable:
    // `fn f(s: Scope)`, `fn g(p: Proc[int])`. `sig.rs` types them.
    ty("Scope", Some("conc.proc.handle")),
    ty("Proc", Some("conc.proc.handle")),
    // wolf-lang#357 (`[type.range]`, wolf-lang#24): `range[int]` / `range[char]`
    // — the type of `a..b`. A prelude NAME, like `List`, not a
    // `BUILTIN_TYPES` prim: it takes an argument.
    ty("range", Some("type.range.name")),
    ty("VaList", Some("abi.c.variadic.list")),
    fun("va_start", Some("abi.c.variadic.builtins")),
    fun("va_arg", Some("abi.c.variadic.builtins")),
    fun("va_copy", Some("abi.c.variadic.builtins")),
    fun("va_end", Some("abi.c.variadic.builtins")),
    // small helpers the corpus leans on. `min` is typed by its own clause
    // (`[type.min]`, wolf-lang#1090, wolf-lang#708); the free `zip` has no meaning
    // (`[type.min.zip]`: `std.list`'s method `xs.zip(ys)` is the spelling)
    // and stays a name only so that a use is declined with that reason.
    fun("min", Some("type.min")),
    fun("zip", Some("type.min.zip")),
    // `[type.float.bits]` (wolf-std#103): an `f64`'s encoding and the `f64`
    // an encoding names. Safe and total; not host functions, so their
    // signature is their clause's and not `[os.host.sigs]`'s.
    fun("f64_bits", Some("type.float.bits")),
    fun("f64_from_bits", Some("type.float.bits")),
    // `[type.wrap.wide]` (wolf-lang#1666): both halves of a product.
    fun("u64_mul_wide", Some("type.wrap.wide")),
    // comptime reflection intrinsics (the explicit
    // allowlist; `reflect` is the early corpus spelling of `typeinfo`)
    intrinsic("reflect", None),
    intrinsic("typeinfo", None),
    intrinsic("typebuild", None),
    intrinsic("implements", None),
    intrinsic("size_of", Some("abi.layout.query")),
    // wolf-lang#573 (`[abi.layout.query]`): the other two layout queries.
    intrinsic("align_of", Some("abi.layout.query")),
    intrinsic("offset_of", Some("abi.layout.query")),
    // assertions ([conf.trap.map]: the one user-raised trap; at
    // comptime a failure is E0710)
    intrinsic("assert", Some("conf.trap.assert")),
    // ambient host surfaces (sandbox probes; callable at runtime,
    // categorically refused at comptime). Retire with the
    // real std surface like the stand-ins below.
    host("read_text"),
    host("net_fetch"),
    host("env_var"),
    host("clock_ms"),
    host("random_seed"),
    // the fs builtin tier (`5be3dd2`, payload-less error rows at v0; I13: all
    // tagged `fs` in the sandbox table). std.fs (stdc02) DELEGATES to
    // these — the builtin spelling is not the std API.
    host("fs_read_text"),
    host("fs_write_text"),
    host("fs_open"),
    host("fs_create"),
    host("fs_read"),
    host("fs_write"),
    host("fs_close"),
    host("fs_remove"),
    host("fs_exists"),
    // the `17ba766` additions (wolf-lang#51/#52): the same `fs` capability,
    // the same error rows. `fs_open_mode` gives the family the open
    // MODE it never had (so `append_text` appends instead of
    // read-concat-writing); the `_bytes`/`_chunk` pairs make
    // `copy_file`/`move_file` byte operations; `fs_read_dir` is the
    // listing std shipped without; `fs_rename` promises the move but
    // NOT atomicity (see `wolf_rt::fs`), and the create/metadata
    // entries let a writer make the directory it is about to write
    // into and ask WHAT exists.
    host("fs_open_mode"),
    host("fs_read_bytes"),
    host("fs_write_bytes"),
    host("fs_read_chunk"),
    host("fs_write_chunk"),
    host("fs_read_dir"),
    host("fs_create_dir"),
    host("fs_create_dir_all"),
    host("fs_remove_dir"),
    host("fs_remove_dir_all"),
    host("fs_rename"),
    host("fs_is_file"),
    host("fs_is_dir"),
    host("fs_size"),
    host("fs_modified_ms"),
    // wolf-lang#269 (#261): the stat on an open handle, `[os.fs.fstat]`.
    host("fs_fstat"),
    // wolf-lang#637 (#625, #626): the full stat record by path, following and
    // not (`[os.fs.stat]`), the link's target (`[os.fs.readlink]`) and
    // the unsorted typed listing (`[os.fs.readdir]`).
    host("fs_stat"),
    host("fs_lstat"),
    // wolf-lang#1009 (wolf-lang#686, `[os.fs.statfs]`): the record of the file system
    // that holds a path — `fs`-tagged with the stat family.
    host("fs_statfs"),
    host("fs_read_link"),
    host("fs_read_dir_entries"),
    // wolf-lang#712 (wolf-lang#346, #698, #699, #700, #702): the calls that
    // change a file without writing its bytes — a mode (`[os.fs.mode]`),
    // a mode at creation (`[os.fs.create.mode]`), a symbolic and a hard
    // link (`[os.fs.symlink]`, `[os.fs.link]`), the times
    // (`[os.fs.times]`) and the length (`[os.fs.truncate]`).
    host("fs_set_mode"),
    host("fs_open_perm"),
    host("fs_create_dir_mode"),
    host("fs_symlink"),
    host("fs_link"),
    host("fs_set_times"),
    host("fs_truncate"),
    // wolf-lang#747 (wolf-lang#701, `[os.fs.owner]`): a file's owner and group,
    // by path (a link followed or not) and on a handle.
    host("fs_set_owner"),
    host("fs_set_owner_fd"),
    // wolf-lang#804 (wolf-lang#796, #797): the atomic save's two syncs
    // and the canonical path — `[os.fs.sync]`, `[os.fs.realpath]`. `fs`.
    host("fs_sync"),
    host("fs_sync_dir"),
    host("fs_realpath"),
    // wolf-lang#848 (wolf-lang#820, #818): what an editor's save path, journal and
    // clipboard met — `[os.fs.access]`, `[os.fs.lock]`,
    // `[os.fs.fstat.record]`, `[os.fs.mkfifo]`, `[os.fs.nonblock]`. `fs`.
    host("fs_access"),
    host("fs_lock"),
    host("fs_unlock"),
    host("fs_fstat_record"),
    host("fs_mkfifo"),
    host("fs_set_nonblock"),
    host("fs_write_some"),
    // wolf-lang#1034 (wolf-lang#707, #1029, #1030, #1031, #1033): the descriptor walk —
    // the calls relative to a held directory (`[os.fs.at]`) and the mode set
    // on a handle (`[os.fs.mode.fd]`). `fs`.
    host("fs_open_at"),
    host("fs_stat_at"),
    host("fs_lstat_at"),
    host("fs_remove_at"),
    host("fs_remove_dir_at"),
    host("fs_create_dir_at"),
    host("fs_symlink_at"),
    host("fs_link_at"),
    host("fs_read_dir_entries_at"),
    host("fs_set_mode_fd"),
    host("fs_dir_stream_open"),
    host("fs_dir_stream_next"),
    host("fs_dir_stream_close"),
    host("fs_set_times_fd"),
    host("fs_open_regular"),
    host("fs_rename_noreplace"),
    // wolf-std#156: the bounded inventory calls — a cursor that admits each
    // entry against the caller's limits before it copies a name
    // (`[os.fs.cursor]`), and one validated byte component at a held
    // directory: its record, its open by identity, its link's target under a
    // maximum (`[os.fs.component]`). `fs`.
    host("fs_dir_cursor_open"),
    host("fs_dir_cursor_next"),
    host("fs_dir_cursor_close"),
    host("fs_lstat_component"),
    host("fs_open_component"),
    host("fs_read_link_component"),
    // wolf-lang#512 (#426): the handle's offset — `[os.fs.seek]`,
    // `[os.fs.tell]`, `[os.fs.read_at]`.
    host("fs_seek"),
    host("fs_tell"),
    host("fs_read_at"),
    // wolf-lang#627 (#417): the fused chunk copy, `[os.fs.copy]`.
    host("fs_copy_chunk"),
    // the net builtin tier (`dae8ea0`, blocking TCP v0 on the checked lane;
    // error rows {refused, timeout, closed, io}; I13: all tagged `net`
    // in the sandbox table). std.net (stdc02+) DELEGATES to these —
    // the builtin spelling is not the std API; the `bcbae98` reactor owns
    // the real async story.
    host("net_listen"),
    host("net_port"),
    host("net_accept"),
    host("net_connect"),
    // wolf-lang#1146 (`[os.net.connect.within]`): the dial with a budget.
    host("net_connect_within"),
    // `[os.net.resolve]`, `[os.net.connect.addrs]`: the bounded resolver
    // and the numeric dial with one end.
    host("net_resolve"),
    host("net_resolve_until"),
    host("net_connect_addrs_within"),
    host("net_connect_addrs_until"),
    // wolf-lang#835 (`[os.net.connect.start]`): the connect that does not
    // wait, and how it ended.
    host("net_connect_start"),
    host("net_connect_finish"),
    host("net_read"),
    host("net_write"),
    // `64a38f3` (#137): the byte twins — `List[int]` in/out, no UTF-8 gate,
    // so a server carries a binary body (`fs_read_bytes`/`fs_write_bytes`
    // for the socket). The str variants stay for text.
    host("net_read_bytes"),
    host("net_write_bytes"),
    // `[os.net.io.until]`: the byte pair against an absolute end.
    host("net_read_bytes_until"),
    host("net_write_bytes_until"),
    // wolf-lang#262 (#254): the gathered write — every part of a
    // `List[List[byte]]` in one syscall, `net_write`'s rows —
    // `[os.net.writev]`; and the one socket option a stream takes
    // after acquisition, `[os.net.nodelay]`.
    host("net_writev"),
    host("net_writev_head"),
    host("net_nodelay"),
    // wolf-lang#236 (#227): the unix-domain pair, `[os.net.unix]`.
    host("net_listen_unix"),
    host("net_connect_unix"),
    // wolf-lang#240 (#234/#235): listener options (`reuse_port`, backlog —
    // `[os.net.listen.opts]`) and the adopt half of descriptor
    // inheritance (`[os.proc.inherit]`).
    host("net_listen_with"),
    host("net_adopt_listener"),
    // wolf-lang#847 (wolf-lang#815, `[os.proc.adopt]`): the adopt half for any
    // inherited descriptor, as an fs handle — `fs`-tagged with the family.
    host("fs_adopt"),
    // `[os.proc.adopt.stream]`, `[os.net.pair]`: the adopt half for an
    // inherited connection, and a connected pair to hand one end of —
    // `net`-tagged with the family.
    host("net_adopt_stream"),
    host("net_pair"),
    // wolf-lang#240 (#127): readiness over a set, `[os.net.wait]` — the
    // primitive a spawn-free serving loop blocks on.
    host("net_wait"),
    // wolf-lang#1102 (`[os.net.write.some]`, `[os.net.peer.cred]`): the send that
    // counts and the peer's credentials — `net`.
    host("net_write_some"),
    host("net_peer_cred"),
    host("net_close"),
    // `7b5897b` (#45's builtin half): the per-socket deadline budget that
    // makes the `timeout` tag reachable — declared with the family
    // since `dae8ea0`, armable since the `bcbae98` reactor, crossed here.
    host("net_deadline"),
    // the os/env builtin tier (`73ea338`, capability-first per I13: the env
    // family + `os_cwd` carry `env`, the process trio + `os_exit`
    // carry `exec` in the sandbox table). std.os/std.env/std.process
    // (stdc02+) DELEGATE to these — the builtin spelling is not the
    // std API. `os_spawn` is argv-array ONLY: no shell-string spawn
    // exists anywhere, by construction (injection off the table).
    host("env_arg0"),
    host("env_args"),
    host("env_args_bytes"),
    host("env_get"),
    host("env_set"),
    // wolf-lang#651 (wolf-lang#534, `[os.env.unset]`): the removal `env_set`
    // lacked — `env`-tagged with the family it completes.
    host("env_unset"),
    host("env_vars"),
    host("env_vars_bytes"),
    host("os_cwd"),
    // `17ba766` (wolf-lang#69): the running executable's path. `env`-tagged
    // with `os_cwd` — it READS process context and changes nothing —
    // even though its reason to exist is std.process's rig, which
    // spawns the test binary as its own child.
    host("os_exe"),
    // wolf-lang#240 (#233, `[os.cpus]`): the schedulable core count — a
    // machine-state read, `env`-tagged with `os_cwd`/`os_exe`.
    host("os_cpus"),
    // wolf-lang#847 (wolf-lang#819, `[os.uname]`): the OS and the architecture the
    // program runs on — machine-state reads, `env`-tagged with `os_cpus`.
    host("os_name"),
    host("os_arch"),
    // wolf-lang#858 (`[os.hostname]`): the machine's name, a machine-state
    // read, `env`-tagged with `os_name`.
    host("os_hostname"),
    host("os_exit"),
    host("os_spawn"),
    // wolf-lang#240 (#235, `[os.proc.inherit]`): the spawn that hands
    // descriptors to its child — `exec`-tagged with the trio.
    host("os_spawn_with"),
    // pelt's H2: a spawn with a descriptor map (`exec`), and
    // the three calls a shell's plumbing needs beside it — a pipe, the
    // working directory's write half, and whether a handle is a
    // terminal (`io`: they act on this process and start nothing).
    host("os_spawn_fds"),
    host("os_pipe"),
    host("os_chdir"),
    // wolf-lang#1009 (wolf-lang#921, `[os.proc.chroot]`): the root's change —
    // `exec`-tagged with `os_set_ids`, the other privileged change of this
    // process.
    host("os_chroot"),
    host("os_isatty"),
    // wolf-lang#712 (wolf-lang#704, `[os.fs.umask]`): the process's file mode
    // creation mask — `env`-tagged with `os_chdir`, the other piece of
    // process state a creation reads.
    host("os_umask"),
    // wolf-lang#651 (wolf-lang#534, `[os.proc.exec]`): replace the running
    // program — argv, an explicit environment and a descriptor map;
    // `exec`-tagged with the spawn family it ends.
    host("os_exec"),
    host("os_wait"),
    host("os_kill"),
    // signal RECEPTION (`d99d81a`, wolf-lang#126): the receive side of the
    // process-signal world (`os_kill` is send-to-child). By MEANING —
    // a bitmask set of reload/terminate/quit/upgrade, mapped to
    // platform signals at the runtime boundary. `os_signal_raise` is
    // the send-to-self companion (the deterministic loopback). `exec`-
    // tagged with the process family; comptime-refused.
    host("os_signal_listen"),
    host("os_signal_wait"),
    host("os_signal_raise"),
    // wolf-lang#636 (wolf-lang#622, pelt's H3): what a shell needs to survive
    // Ctrl-C and run jobs — a meaning's disposition (ignore, default),
    // the non-blocking take of a queued meaning, a spawn that places
    // its child in a process group with the terminal, the child's pid
    // and its status by signal number, and the terminal's foreground
    // group and mode.
    host("os_signal_ignore"),
    host("os_signal_default"),
    // wolf-lang#789 (wolf-lang#783, #784): one meaning in the sending shape — a
    // send-only meaning or a host number `-N` — ignored or set back to the
    // default, and the end of this process by a signal (`exec`-tagged with
    // the dispositions and `os_exit`).
    host("os_signal_ignore_one"),
    host("os_signal_default_one"),
    host("os_exit_signal"),
    // wolf-lang#847 (wolf-lang#811, `[os.proc.core]`): the core limit, read
    // (`env`-tagged with the other reads of this process) and set, and an
    // end that dumps no core (`exec`-tagged with `os_exit_signal`).
    host("os_core_limit"),
    host("os_set_core_limit"),
    host("os_core_off"),
    // wolf-lang#1009 (wolf-lang#922, `[os.proc.priority]`): the nice value, read
    // (`env`-tagged, with `os_core_limit`) and set in `nice(2)`'s shape
    // (`exec`-tagged, with `os_set_core_limit`).
    host("os_getpriority"),
    host("os_setpriority"),
    host("os_setpriority_pid"),
    host("os_signal_poll"),
    host("os_spawn_job"),
    // wolf-lang#1089 (`[os.proc.session]`): the spawn in a new session (`exec`).
    host("os_spawn_session"),
    // wolf-lang#863 (`[os.proc.env]`): the spawn that gives one child an
    // environment and a directory of its own (`exec`).
    host("os_spawn_env"),
    host("os_proc_pid"),
    host("os_wait_status"),
    host("os_pgid"),
    host("os_term_foreground"),
    host("os_term_set_foreground"),
    host("os_term_mode"),
    host("os_term_set_mode"),
    // wolf-lang#804 (wolf-lang#794): the terminal restored on every
    // exit the runtime owns. `io`, with the set (it acts on a descriptor
    // the program holds and starts nothing).
    host("os_term_restore_at_exit"),
    // wolf-lang#715 (wolf-lang#679, #681, #691, #141; pelt's trap, kill, $$ and
    // $PPID): what the disposition was, a signal to any process, a
    // meaning's number on this host, and this process's id and its
    // parent's.
    host("os_signal_ignored"),
    // wolf-lang#1009 (wolf-lang#975, `[os.signal.action.one]`): one meaning's action,
    // read and never changed — `env`-tagged with `os_signal_ignored`.
    host("os_signal_action_one"),
    host("os_signal_send"),
    host("os_signal_number"),
    host("os_pid"),
    host("os_ppid"),
    // wolf-lang#747 (wolf-lang#633, #742): who this process runs as
    // (`[os.proc.ids]`) — `env`-tagged with `os_pid` — and
    // the one call that changes it for good (`[os.proc.ids.set]`),
    // `exec`-tagged with the process-control family.
    host("os_uid"),
    host("os_euid"),
    host("os_gid"),
    host("os_egid"),
    host("os_groups"),
    host("os_set_ids"),
    // wolf-lang#725 (wolf-lang#719, W05; pelt's line editor): the window's size,
    // the terminal's special characters, and one wait on a descriptor
    // and a signal set together.
    host("os_term_size"),
    host("os_term_chars"),
    host("os_signal_wait_fd"),
    // wolf-lang#804 (wolf-lang#795): the wait over several
    // descriptors, a signal set and a deadline. `exec`, with the wait.
    host("os_signal_wait_fds"),
    // wolf-lang#1102 (`[os.ready.wait]`, `[os.ready.set]`): the one wait over files,
    // sockets and signals, and the set the kernel holds. `exec`, with the
    // waits.
    host("os_wait_ready"),
    host("os_ready_open"),
    host("os_ready_set"),
    host("os_ready_wait"),
    host("os_ready_close"),
    // wolf-lang#768 (wolf-lang#739, #740, #741, #762): a signal to a
    // process group and to every process this one may signal, this
    // process into a group, the host's last signal number and its
    // real-time range, and a signal's words. The sends and the move are
    // `exec`-tagged with `os_signal_send`; the three reads are PURE (no
    // capability), `os_signal_number`'s shelf.
    host("os_signal_send_group"),
    host("os_signal_send_all"),
    host("os_set_pgid"),
    // wolf-lang#1089 (`[os.term.session]`): this process into a session of its own
    // (`exec`, with `os_set_pgid`) and its id (`env`, with `os_pgid`).
    host("os_setsid"),
    host("os_sid"),
    // wolf-lang#1677 (`[os.term.session.of]`): the session of a process named
    // by its id (`env`, with `os_sid`).
    host("os_sid_of"),
    // wolf-lang#1091 (`[os.term.pty]`, `[os.term.size.set]`, `[os.term.attr]`): a
    // pseudo-terminal's pair (`exec`, with `os_pipe`), its name, its size
    // set and its settings by RFC 4254 opcode (`io`, with
    // `os_term_set_mode`).
    host("os_term_open_pty"),
    host("os_term_pty_name"),
    host("os_term_set_size"),
    host("os_term_attr"),
    host("os_term_set_attr"),
    host("os_signal_last"),
    host("os_signal_realtime"),
    host("os_signal_text"),
    // wolf-lang#771 (wolf-lang#680; ruling owed): the poll of the children — any
    // child of the program's that ended or stopped, never a wait.
    // `exec`-tagged with `os_wait_status`.
    host("os_wait_poll"),
    // wolf-lang#1153 (`[os.proc.subreaper]`, `[os.proc.poll.adopted]`): the
    // subreaper attribute and the poll of the children it adopts.
    host("os_subreaper_set"),
    host("os_subreaper"),
    host("os_wait_adopted_poll"),
    // wolf-lang#789 (wolf-lang#785): the wait and the poll that
    // also report a core (-(256 + N)); the released two keep -N. `exec`,
    // with them.
    host("os_wait_status_core"),
    host("os_wait_poll_core"),
    // wolf-lang#803 (`[os.proc.fork]`; ruling asked): a child that keeps
    // running wolf code — `exec`-tagged with `os_spawn` and `os_exec`.
    host("os_fork"),
    // the OS random source (`54857aa`, wolf-lang#143): `os_random(n)` mints
    // n bytes of OS-provided entropy as a `List[int]` — the ONLY
    // sanctioned source of cryptographic material ([os.random.sole]).
    // No error row: failure TRAPS ([os.random.trap], never a
    // fallback). `random_seed` above stays what it is — a typed
    // PRNG-seed convenience, NOT an entropy API (the issue's own
    // ruling); nothing lowers it and nothing here changes that.
    host("os_random"),
    // wolf-lang#627 (#407, `[os.fs.error]`): the host's number for the task's most
    // recent fallible fs-family call, and its text. Beside the row,
    // never on it. PURE (no capability): they read what the program's
    // own calls left, no ambient surface.
    host("os_error"),
    host("os_error_text"),
    // the time builtin tier (`73ea338`, determinism-first per X12: every
    // entry is Clock-tagged and comptime-refused; the ms-integer
    // spellings are the builtin ABI — Instant/SystemTime/Duration
    // typing is the std facade's, where unit confusion becomes a
    // compile error). Virtualization under --schedules/--replay rides
    // the `9c337ba` clock-hook seam as it widens.
    host("time_now_ms"),
    host("time_unix_ms"),
    host("time_sleep_ms"),
    // wolf-lang#804 (wolf-lang#798, `[os.clock.ns]`): the same monotonic clock in
    // nanoseconds; Clock-tagged and comptime-refused with the tier.
    host("os_clock_ns"),
    // `[os.clock.cpu]` (wolf-std#207): processor time, Clock-tagged with them.
    host("os_cpu_self"),
    host("os_cpu_children"),
    host("os_cpu_thread"),
    // the json builtin tier (`73ea338`, nursery-first: std.x.json
    // wraps these as its query kernels). PURE — no capability tag, no
    // sandbox category; the comptime engine still refuses them (no
    // json evaluator in the comptime allowlist at v0).
    host("json_valid"),
    host("json_get"),
    host("json_type"),
    host("json_len"),
    // the str-construction border (`e794ea7`, wolf-lang#58). `s.bytes()` is a
    // byte VIEW and there was no byte SOURCE: nothing anywhere
    // turned bytes back into a `str`, which is what blocked wolf-std's
    // `bytes.to_str`. This is the ONLY entry that builds a `str` from
    // arbitrary numbers, and it VALIDATES — its failure is the `utf8`
    // row, never a trap and never a cast. PURE (no capability, no
    // sandbox category), like the json family.
    host("str_from_utf8"),
    // wolf-lang#627 (#411, `[mem.list.bytes]`): the bulk byte scan over a
    // `List[byte]` — `str`'s `find` and `count` for bytes, lowered to
    // the runtime's vectorised loops. PURE (no capability).
    host("bytes_find"),
    host("bytes_count"),
    // the region accounting queries (wolf-lang#202, wolf-lang#187): the ledger
    // wolf_rt already keeps, surfaced. `region_bytes(r)` answers a
    // named region's charge; `live_region_bytes()` the process-wide
    // live-region total. PURE (no capability, no sandbox category) —
    // they read the memory model's own state, not an ambient OS
    // surface; the comptime engine refuses them with the rest (no
    // region machine in the comptime sandbox).
    host("region_bytes"),
    host("live_region_bytes"),
    // provisional corpus stand-ins (retire with the real std surface)
    stand_in("acquire"),
    stand_in("release"),
    stand_in("build_config"),
    stand_in("build_batch"),
    stand_in("worker"),
    stand_in("sleeper"),
];

/// Built-in type names, resolvable everywhere in type (and expression)
/// position. Closed set for now; the real inventory is spec 02's.
pub const BUILTIN_TYPES: &[Ambient] = &[
    prim("bool", None),
    prim("str", Some("type.str")),
    prim("byte", Some("type.byte")),
    prim("char", Some("type.char")),
    prim("int", None),
    prim("uint", None),
    prim("i8", None),
    prim("i16", None),
    prim("i32", None),
    prim("i64", None),
    prim("u8", None),
    prim("u16", None),
    prim("u32", None),
    prim("u64", None),
    prim("f32", None),
    prim("f64", None),
    prim("wrapping", None),
    // `bc173bf` (wolf-lang#572, ruling owed): the bottom type, written as a
    // fn's return type — the fn never returns.
    prim("never", Some("type.fn.never")),
];

/// wolf-lang#1377 (`[mem.list.copy-within]`): the spelling of `List`'s range
/// copy, `(mut xs).copy_within(src, to)`. Every crate that names the method
/// reads it from here, so a rename is one edit.
pub const LIST_COPY_WITHIN: &str = "copy_within";

/// `[type.method.home]` (wolf-lang#409, wolf-lang#390) — the home module of each
/// std data type, as `std.<name>`, beside the builtin method names
/// `[type.method.resolve]` step (1) answers on that type. The loader's
/// pre-scan ([`crate::graph`]) loads a home module only when a method
/// call names one of its `pub fn`s that is NOT in this list, so a
/// program whose method calls are all builtins never loads std for them.
pub const HOME_MODULES: &[(&str, &[&str])] = &[
    (
        "list",
        &[
            "push",
            "pop",
            "get",
            "first",
            "last",
            "is_empty",
            "count",
            "clear",
            "par",
            "reserve",
            "reset",
            LIST_COPY_WITHIN,
        ],
    ),
    ("map", &["count", "is_empty", "clear", "pairs"]),
    (
        "str",
        &[
            "is_empty",
            "get",
            "bytes",
            "chars",
            "starts_with",
            "ends_with",
            "contains",
            "find",
            "rfind",
            "count",
            "split",
            "words",
            "lines",
            "trim",
            "trim_start",
            "trim_end",
            "lower",
            "upper",
            "strip_prefix",
            "strip_suffix",
            "repeat",
            "replace",
            "to_int",
        ],
    ),
    ("range", &[]),
];

/// One stub std module: its dotted path and its item names.
#[derive(Clone, Copy, Debug)]
pub struct StdModule {
    pub path: &'static [&'static str],
    pub items: &'static [&'static str],
}

/// The `std` stub tree behind `use std.…` — names only, no types.
///
/// Subordinated by F-0001: this table answers only when no std root is
/// configured (`--std-root` / `WOLF_STD`). With a root, `use std.X`
/// loads `<std-root>/X/` through the ordinary module machinery
/// ([`crate::graph`]) and this table is never consulted.
pub const STD_MODULES: &[StdModule] = &[
    StdModule {
        path: &["std"],
        items: &["fs"],
    },
    StdModule {
        path: &["std", "fs"],
        items: &["read_text"],
    },
];

/// Find a std module by exact dotted path segments.
pub fn std_module(path: &[&str]) -> Option<usize> {
    STD_MODULES.iter().position(|m| m.path == path)
}

/// Is `name` an ambient prelude name?
pub fn in_prelude(name: &str) -> bool {
    PRELUDE.iter().any(|a| a.name == name)
}

/// The kind of the ambient prelude name `name`, if it is one.
pub fn kind(name: &str) -> Option<Kind> {
    PRELUDE.iter().find(|a| a.name == name).map(|a| a.kind)
}

/// The provisional corpus stand-ins at the tail of [`PRELUDE`]: names
/// that exist precisely so early corpus programs can define them, and
/// that retire with the real std surface. Shadowing one is expected,
/// not hazardous, so the W0304 lint exempts them.
pub const PRELUDE_PROVISIONAL: &[&str] = &[
    "acquire",
    "release",
    "build_config",
    "build_batch",
    "worker",
    "sleeper",
];

/// Prelude names that exist ONLY in type position (wolf-lang#357): `range` is
/// the type of `a..b` (`[type.range]`) and has no expression form at
/// all — there is no `range(…)` constructor, the values are spelled
/// `a..b`. A declaration named `range` therefore shadows nothing a
/// program can spell, and W0304 exempts it.
///
/// This is the line between it and `List`: `List[int]()` IS an
/// expression, so a module that declares its own `List` really does
/// sever itself from the container, and the lint is right to say so.
/// `var range = true` severs nothing, and two of the corpus's own
/// `os_random` witnesses spell it (the word is too ordinary to tax).
pub const PRELUDE_TYPE_ONLY: &[&str] = &["range"];

/// wolf-lang#1090 (`[type.min.zip]`, wolf-lang#708): prelude names with no meaning
/// at all. The free `zip` is declined wherever it is used, so a module's
/// own `zip` shadows nothing a program can spell, and W0304 exempts it as
/// it exempts `range` (lupin exempts it too).
pub const PRELUDE_UNSPECIFIED: &[&str] = &["zip"];

/// Would declaring `name` silently shadow an ambient name worth
/// keeping (W0304)? True for every prelude name except the
/// provisional stand-ins, the type-position-only names and the names with
/// no meaning (`zip`), and for
/// every built-in type name.
pub fn shadow_hazard(name: &str) -> bool {
    (in_prelude(name)
        && !PRELUDE_PROVISIONAL.contains(&name)
        && !PRELUDE_TYPE_ONLY.contains(&name)
        && !PRELUDE_UNSPECIFIED.contains(&name))
        || (is_builtin_type(name) && !BUILTIN_TYPE_ONLY.contains(&name))
}

/// Built-in type names with no expression form (`bc173bf`): `never` is
/// written only as a fn's return type (`[type.fn.never]`), so a
/// binding named `never` shadows nothing a program can spell — W0304
/// exempts it, as it exempts `range` (wolf-std's tests bind a local
/// `never`).
pub const BUILTIN_TYPE_ONLY: &[&str] = &["never"];

/// Is `name` a built-in type name?
pub fn is_builtin_type(name: &str) -> bool {
    BUILTIN_TYPES.iter().any(|a| a.name == name)
}

/// One published row of the ambient set (wolf-lang#591): a table row plus
/// whether a declaration of that name draws W0304.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PublishedName {
    pub name: &'static str,
    pub kind: Kind,
    pub anchor: Option<&'static str>,
    /// [`shadow_hazard`]'s answer: a module that declares this name
    /// draws W0304 (fatal under `--deny-warnings`).
    pub w0304: bool,
}

/// Every name a program can use without an import, in table order —
/// [`PRELUDE`]'s rows, then [`BUILTIN_TYPES`]'s. This is what `wolf
/// prelude` prints; it reads the rows resolution reads, so it cannot
/// drift from them.
pub fn names() -> Vec<PublishedName> {
    PRELUDE
        .iter()
        .chain(BUILTIN_TYPES)
        .map(|a| PublishedName {
            name: a.name,
            kind: a.kind,
            anchor: a.anchor,
            w0304: shadow_hazard(a.name),
        })
        .collect()
}

/// One builtin mark: a row tag the host builtin table declares, and the
/// builtins (in [`PRELUDE`] order) whose rows carry it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Mark {
    pub name: String,
    pub by: Vec<&'static str>,
}

/// The builtin marks, sorted by name: every tag of every row that
/// `host_builtin_sig` gives a prelude name — the checker's own rows, so
/// a builtin that gains a tag publishes it. Wolf has no builtin enum;
/// these payload-free tags are the only builtin variant spellings.
pub fn marks() -> Vec<Mark> {
    use crate::types::{TyKind, TypeTable};
    let mut t = TypeTable::new();
    let mut by: std::collections::BTreeMap<String, Vec<&'static str>> = Default::default();
    for a in PRELUDE {
        let Some((_, ret)) = crate::check::host_builtin_sig(&mut t, a.name) else {
            continue;
        };
        let TyKind::ErrUnion(_, row) = t.kind(ret) else {
            continue;
        };
        if let TyKind::Row { tags, .. } = t.kind(*row) {
            for (tag, _) in tags {
                by.entry(tag.clone()).or_default().push(a.name);
            }
        }
    }
    by.into_iter().map(|(name, by)| Mark { name, by }).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn std_lookup_by_segments() {
        assert_eq!(std_module(&["std"]), Some(0));
        let fs = std_module(&["std", "fs"]).expect("std.fs registered");
        assert!(STD_MODULES[fs].items.contains(&"read_text"));
        assert_eq!(std_module(&["std", "net"]), None);
    }

    #[test]
    fn prelude_and_builtins_answer() {
        assert!(in_prelude("print"));
        assert!(!in_prelude("frobnicate"));
        assert!(is_builtin_type("i32"));
        assert!(is_builtin_type("wrapping"));
        assert!(!is_builtin_type("List")); // List is prelude, not builtin
    }

    /// wolf-lang#430 (wolf-lang#316, B21): the two conc handle types are
    /// PRELUDE names, not builtin scalars — resolvable with no import
    /// and elaborated by `sig.rs`, exactly as `channel`/`List` are.
    /// Shadowing one is a hazard (they are not provisional stand-ins).
    #[test]
    fn conc_handle_types_are_prelude_names() {
        assert!(in_prelude("Scope"));
        assert!(in_prelude("Proc"));
        assert!(!is_builtin_type("Scope"));
        assert!(!is_builtin_type("Proc"));
        assert!(shadow_hazard("Scope"));
        assert!(shadow_hazard("Proc"));
    }

    /// wolf-lang#357 (`[type.range]`): `range` resolves as a type name, and
    /// shadowing it is NOT a W0304 hazard — it has no expression form,
    /// so a `var range = true` severs nothing. `List` is the contrast:
    /// `List[int]()` is an expression, and shadowing it really does
    /// cut the module off from the container.
    #[test]
    fn range_is_a_type_position_prelude_name() {
        assert!(in_prelude("range"));
        assert!(!is_builtin_type("range"));
        assert!(!shadow_hazard("range"));
        assert!(shadow_hazard("List"));
        assert!(shadow_hazard("print"));
        assert!(!shadow_hazard("worker")); // provisional stand-in
    }

    /// wolf-lang#1090 (`[type.min.zip]`, wolf-lang#708): the free `zip` has no
    /// meaning, so a module's own `zip` shadows nothing a program can use
    /// and W0304 exempts it. `min` is typed by `[type.min]`, and shadowing
    /// it is still the hazard.
    #[test]
    fn the_free_zip_is_no_shadow_hazard() {
        assert!(in_prelude("zip"));
        assert!(!shadow_hazard("zip"));
        assert!(shadow_hazard("min"));
    }

    /// wolf-lang#591: the stand-in list W0304 exempts and the rows of kind
    /// `Provisional` are one set, in one order.
    #[test]
    fn provisional_rows_are_the_exempt_stand_ins() {
        let rows: Vec<&str> = PRELUDE
            .iter()
            .filter(|a| a.kind == Kind::Provisional)
            .map(|a| a.name)
            .collect();
        assert_eq!(rows, PRELUDE_PROVISIONAL);
    }

    /// wolf-lang#591: a function's anchor is `[os.host.sigs]` exactly when the
    /// checker types it from the host table — the anchor is not a
    /// guess about which clause a builtin lives under.
    #[test]
    fn host_anchor_iff_host_signature() {
        let mut t = crate::types::TypeTable::new();
        for a in PRELUDE {
            let typed = crate::check::host_builtin_sig(&mut t, a.name).is_some();
            let anchored = a.anchor == Some(HOST_SIGS_ANCHOR);
            assert_eq!(typed, anchored, "{}", a.name);
            if typed {
                assert_eq!(a.kind, Kind::Function, "{}", a.name);
            }
        }
    }

    /// wolf-lang#591: no name is published twice, and every published row
    /// answers the resolver's own two questions.
    #[test]
    fn names_are_unique_and_resolvable() {
        let all = names();
        let mut seen = std::collections::BTreeSet::new();
        for n in &all {
            assert!(seen.insert(n.name), "{} published twice", n.name);
            let builtin = n.kind == Kind::BuiltinType;
            assert_eq!(is_builtin_type(n.name), builtin, "{}", n.name);
            assert_eq!(in_prelude(n.name), !builtin, "{}", n.name);
            assert_eq!(n.w0304, shadow_hazard(n.name), "{}", n.name);
        }
        assert_eq!(all.len(), PRELUDE.len() + BUILTIN_TYPES.len());
    }

    /// wolf-lang#591: every mark is carried by at least one builtin, and every
    /// carrier is a host builtin.
    #[test]
    fn marks_come_from_host_rows() {
        let ms = marks();
        assert!(!ms.is_empty());
        for m in &ms {
            assert!(!m.by.is_empty(), "{}", m.name);
            for b in &m.by {
                let row = PRELUDE
                    .iter()
                    .find(|a| a.name == *b)
                    .expect("a prelude row");
                assert_eq!(row.anchor, Some(HOST_SIGS_ANCHOR), "{b}");
            }
        }
        assert!(ms.windows(2).all(|w| w[0].name < w[1].name), "sorted");
    }
}
