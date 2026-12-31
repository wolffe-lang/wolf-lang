//! The comptime intrinsics allowlist and the comptime sandbox tables.
//!
//! Everything callable at comptime is *enumerated here*: the
//! reflection intrinsics ([`Intrinsic`]) and user functions with
//! checked bodies. Everything else diagnoses — the host-stub table
//! maps each ambient-IO surface to its [`SandboxCategory`], and each
//! category names *why* it is refused (determinism or confinement),
//! because "not available at compile time" without a reason teaches
//! nothing (VOICE rule 3).
//!
//! Reflection consumes and produces **semantic values only** — types,
//! fields, variants, trait names — never syntax trees (a comptime
//! amendment). No API in this module can observe or construct AST.

use wolf_ast::EnumDecl;
use wolf_span::Span;

use crate::sig::ItemSig;
use crate::traits;
use crate::types::{Prim, TyId, TyKind, TypeTable};

use super::eval::{Engine, FaultKind};
use super::value::{CtType, ValId, ValueKind};

/// The sentinel module of engine-built meta values (`TypeInfo`,
/// `Field`): not a user module, never resolvable.
pub const META_MODULE: u32 = u32::MAX;

/// The explicit comptime intrinsics allowlist. Closed set:
/// growing it is a design decision, not a convenience.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Intrinsic {
    /// `typeinfo(T)` / `reflect(T)` → a `TypeInfo` value.
    TypeInfo,
    /// `typebuild(desc)` → a synthesized struct type.
    TypeBuild,
    /// `implements(T, Trait)` → bool.
    Implements,
    /// `size_of(T)` → int for scalars and `#[repr(c)]` structs (the
    /// clause's layout, wolf-lang#573 `[abi.layout.query]`); E0708 for every
    /// native-layout type.
    SizeOf,
    /// `align_of(T)` → int, the same domain as `size_of` (wolf-lang#573).
    AlignOf,
    /// `offset_of(T, field)` → int: a `#[repr(c)]` struct's field
    /// offset (wolf-lang#573). The second argument is a field NAME, never
    /// evaluated or resolved.
    OffsetOf,
    /// `assert(cond)` — the one comptime assertion (E0710 on failure).
    Assert,
}

/// Which ambient surface a refused call reaches, and why it is
/// refused.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum SandboxCategory {
    Io,
    Fs,
    Net,
    Env,
    Clock,
    Random,
    Ffi,
    /// Child processes and process control (`73ea338`: `os_spawn`/`os_wait`/
    /// `os_kill`/`os_exit` — the I13 `exec` capability).
    Exec,
}

impl SandboxCategory {
    /// What the call reaches.
    pub fn surface(self) -> &'static str {
        match self {
            SandboxCategory::Io => "ambient output",
            SandboxCategory::Fs => "the filesystem",
            SandboxCategory::Net => "the network",
            SandboxCategory::Env => "environment variables",
            SandboxCategory::Clock => "the clock",
            SandboxCategory::Random => "randomness",
            SandboxCategory::Ffi => "native code",
            SandboxCategory::Exec => "child processes",
        }
    }

    /// The named reason: determinism, confinement, or both.
    pub fn reason(self) -> &'static str {
        match self {
            SandboxCategory::Io => {
                "confinement: compiling a package must never act on the machine \
                 that compiles it"
            }
            SandboxCategory::Fs => {
                "confinement: a build must not read the machine it runs on — and \
                 the same source would compile differently on different machines"
            }
            SandboxCategory::Net => {
                "confinement: `wolf add` must never mean arbitrary code talks to \
                 the network with your credentials"
            }
            SandboxCategory::Env => {
                "determinism and confinement: environment contents differ per \
                 machine and may hold secrets"
            }
            SandboxCategory::Clock => {
                "determinism: two identical builds must not observe different times"
            }
            SandboxCategory::Random => {
                "determinism: the same program and target must produce bit-identical \
                 comptime results on every host"
            }
            SandboxCategory::Ffi => {
                "confinement: the sandbox cannot see into native code, so it never \
                 runs any"
            }
            SandboxCategory::Exec => {
                "confinement: compiling a package must never run or terminate \
                 programs on the machine that compiles it"
            }
        }
    }
}

/// The intrinsic a bare name denotes, if any.
pub fn intrinsic(name: &str) -> Option<Intrinsic> {
    Some(match name {
        "typeinfo" | "reflect" => Intrinsic::TypeInfo,
        "typebuild" => Intrinsic::TypeBuild,
        "implements" => Intrinsic::Implements,
        "size_of" => Intrinsic::SizeOf,
        "align_of" => Intrinsic::AlignOf,
        "offset_of" => Intrinsic::OffsetOf,
        "assert" => Intrinsic::Assert,
        _ => return None,
    })
}

/// The sandbox category a host-stub name reaches, if it is one. These
/// are the prelude's ambient host surfaces — callable at runtime,
/// *never* at comptime.
pub fn host_stub(name: &str) -> Option<SandboxCategory> {
    Some(match name {
        "print" | "print_raw" | "eprint" | "eprint_raw" | "read_line" => SandboxCategory::Io,
        // The `5be3dd2` fs builtin tier: every entry point carries the `fs`
        // capability in this table (I13's tagging discipline — the
        // enforcement/audit UX is `73ea338`+`9107242`, the no-untagged-syscall
        // rule starts here).
        // (`17ba766` adds the bytes/directory/metadata/rename entries and
        // the moded open: same capability, same categorical comptime
        // refusal — a wider fs surface must not become a wider
        // comptime surface.)
        "read_text" | "fs_read_text" | "fs_write_text" | "fs_open" | "fs_create" | "fs_read"
        | "fs_write" | "fs_close" | "fs_remove" | "fs_exists" | "fs_open_mode"
        | "fs_read_bytes" | "fs_write_bytes" | "fs_read_chunk" | "fs_write_chunk"
        | "fs_read_dir" | "fs_create_dir" | "fs_create_dir_all" | "fs_remove_dir"
        | "fs_remove_dir_all" | "fs_rename" | "fs_is_file" | "fs_is_dir" | "fs_size"
        | "fs_modified_ms" | "fs_fstat" | "fs_seek" | "fs_tell" | "fs_read_at"
        // wolf-lang#627 (#417): the fused chunk copy moves bytes between two
        // handles — `fs`, with the family.
        | "fs_copy_chunk"
        // wolf-lang#637 (#625, #626): the stat record, the link's target and the
        // typed listing read the filesystem — `fs`, with the family.
        | "fs_stat" | "fs_lstat" | "fs_read_link" | "fs_read_dir_entries"
        // wolf-lang#1009 (#686): the file system's record reads the filesystem —
        // `fs`, with the stat family.
        | "fs_statfs"
        // wolf-lang#712 (#346, #698, #699, #700, #702): a mode, a link, a time
        // and a length are changes to the filesystem — `fs`, with the
        // family.
        | "fs_set_mode" | "fs_open_perm" | "fs_create_dir_mode" | "fs_symlink" | "fs_link"
        | "fs_set_times" | "fs_truncate"
        // wolf-lang#747 (#701): an owner is a change to the filesystem — `fs`.
        | "fs_set_owner" | "fs_set_owner_fd"
        // wolf-lang#804 (#796, #797): the syncs and the canonical path read and
        // flush the filesystem — `fs`, with the family.
        | "fs_sync" | "fs_sync_dir" | "fs_realpath"
        // wolf-lang#848 (#820, #818): access, the lock, the handle's record, the
        // fifo, the descriptor's flag and the one write — `fs`, with the
        // family.
        | "fs_access" | "fs_lock" | "fs_unlock" | "fs_fstat_record" | "fs_mkfifo"
        | "fs_set_nonblock" | "fs_write_some"
        // wolf-lang#1034 (#707, #1029, #1030, #1031, #1033): the calls
        // relative to a held directory and the mode set on a handle read
        // and change the filesystem — `fs`, with the family.
        | "fs_open_at" | "fs_stat_at" | "fs_lstat_at" | "fs_remove_at" | "fs_remove_dir_at"
        | "fs_create_dir_at" | "fs_symlink_at" | "fs_link_at" | "fs_read_dir_entries_at"
        | "fs_set_mode_fd"
        | "fs_dir_stream_open"
        | "fs_dir_stream_next"
        | "fs_dir_stream_close"
        | "fs_set_times_fd"
        | "fs_open_regular"
        | "fs_rename_noreplace"
        // wolf-std#156: the cursor and the component calls read the
        // filesystem — `fs`, with the family.
        | "fs_dir_cursor_open" | "fs_dir_cursor_next" | "fs_dir_cursor_close"
        | "fs_lstat_component" | "fs_open_component" | "fs_read_link_component"
        // wolf-lang#847 (#815): an inherited descriptor made an fs handle — `fs`.
        | "fs_adopt" => {
            SandboxCategory::Fs
        }
        // The `dae8ea0` net builtin tier: every entry point carries the
        // `net` capability (I13), and the whole family is refused at
        // comptime categorically — sockets are the loudest sandbox case.
        "net_fetch" | "net_listen" | "net_port" | "net_accept" | "net_connect" | "net_read"
        | "net_connect_within"
        | "net_resolve"
        | "net_resolve_until"
        | "net_connect_addrs_within"
        | "net_connect_addrs_until"
        | "net_connect_start"
        | "net_connect_finish"
        | "net_read_bytes_until"
        | "net_write_bytes_until"
        | "net_write" | "net_read_bytes" | "net_write_bytes" | "net_close" | "net_deadline"
        | "net_listen_unix" | "net_connect_unix" | "net_listen_with" | "net_adopt_listener"
        | "net_wait" | "net_writev" | "net_writev_head" | "net_nodelay"
        // wolf-lang#1102 (`[os.net.write.some]`, `[os.net.peer.cred]`): the send that
        // counts and the peer's credentials, with the family.
        | "net_write_some" | "net_peer_cred"
        // `[os.proc.adopt.stream]`, `[os.net.pair]`: with the family.
        | "net_adopt_stream" | "net_pair" => SandboxCategory::Net,
        // The `73ea338` os/env builtin tier: `env` is I13's capability for
        // the environment family plus the process-context reads
        // (`os_cwd` — machine state that differs per host); `exec`
        // covers child processes AND process control (`os_exit` would
        // terminate the compiler).
        // (s90/#69 adds `os_exe` here rather than under `exec`: it
        // READS process context like `os_cwd` and starts nothing. The
        // program it names still needs `exec` to be spawned.)
        "env_var" | "env_get" | "env_set" | "env_arg0" | "env_args" | "env_args_bytes" | "env_vars" | "env_vars_bytes" | "os_cwd" | "os_exe"
        // wolf-lang#240 (#233): the core count is machine state that differs
        // per host — `env`, with the rest of the process-context reads.
        | "os_cpus"
        // wolf-lang#847 (#819, #811): the OS and architecture the kernel answers,
        // and this process's core limit — machine and process state, `env`.
        | "os_name" | "os_arch" | "os_core_limit"
        // wolf-lang#858: the machine's name, with the OS and architecture.
        | "os_hostname" => SandboxCategory::Env,
        "os_spawn" | "os_spawn_with" | "os_wait" | "os_kill" | "os_exit" => SandboxCategory::Exec,
        // The spawn with a descriptor map starts a
        // program and the pipe exists to plumb one — both `exec`, with
        // the trio. The directory change moves process context that
        // `os_cwd` reads — `env`, with it. The terminal question acts on
        // the machine that compiles and starts nothing — `io`. (`0d1180b`
        // charges package capabilities from these categories.)
        "os_spawn_fds" | "os_pipe" => SandboxCategory::Exec,
        "os_chdir" => SandboxCategory::Env,
        "os_isatty" => SandboxCategory::Io,
        // wolf-lang#651 (wolf-lang#534): replacing the
        // running program is process control, `exec` with the spawn
        // family — at comptime it would replace the compiler. Removing a
        // variable mutates the environment `env_set` writes, `env`.
        "os_exec" => SandboxCategory::Exec,
        "env_unset" => SandboxCategory::Env,
        // wolf-lang#712 (wolf-lang#704): the umask is
        // process state every later creation reads, as the working
        // directory is — `env`, with `os_chdir`.
        "os_umask" => SandboxCategory::Env,
        // signal RECEPTION (`d99d81a`, #126): process control, so `exec`
        // like the rest of the family — comptime-refused (you cannot
        // wait for an OS signal at compile time).
        "os_signal_listen" | "os_signal_wait" | "os_signal_raise" => SandboxCategory::Exec,
        // wolf-lang#636 (ruling owed, with #54's reasoning): the dispositions and
        // the poll are signal control, `exec` with the family; the job
        // spawn, the child's pid and status, and handing the terminal's
        // foreground to a group are process control, `exec`. This
        // process's group is process context `os_cwd`-like, `env`. The
        // terminal's mode and the question of whose turn it is act on a
        // descriptor the program holds and start nothing, `io` with
        // `os_isatty`.
        "os_signal_ignore" | "os_signal_default" | "os_signal_poll" | "os_spawn_job"
        | "os_proc_pid" | "os_wait_status" | "os_term_set_foreground" => SandboxCategory::Exec,
        // wolf-lang#789 (#783, #784; ruling asked): one meaning's disposition is
        // signal control, `exec` with the set calls; ending this process
        // by a signal is process control, `exec` with `os_exit` (at
        // comptime it would end the compiler).
        "os_signal_ignore_one" | "os_signal_default_one" | "os_exit_signal" => {
            SandboxCategory::Exec
        }
        // wolf-lang#847 (#811; ruling asked R6): setting the core limit and an end
        // that dumps no core are process control over how this process
        // ends — `exec`, with `os_exit_signal`.
        "os_set_core_limit" | "os_core_off" => SandboxCategory::Exec,
        // wolf-lang#1009 (#921, #922): the change of root and of the nice
        // value are process control over this process — `exec`, with
        // `os_set_ids` and `os_set_core_limit`; the nice value read is
        // process state — `env`, with `os_core_limit`.
        "os_chroot" | "os_setpriority" | "os_setpriority_pid" => SandboxCategory::Exec,
        "os_getpriority" => SandboxCategory::Env,
        "os_pgid" => SandboxCategory::Env,
        // wolf-lang#771 (wolf-lang#680; ruling owed): the poll of the children
        // reaps as `os_wait_status` does — process control, `exec`.
        "os_wait_poll" => SandboxCategory::Exec,
        // wolf-lang#1153: the subreaper attribute and the poll that reaps
        // the children it adopts are process control, `exec` with the poll.
        "os_subreaper_set" | "os_subreaper" | "os_wait_adopted_poll" => SandboxCategory::Exec,
        // wolf-lang#789: the core-reporting siblings, `exec` with
        // the wait and the poll they mirror.
        "os_wait_status_core" | "os_wait_poll_core" => SandboxCategory::Exec,
        // wolf-lang#803 (ruling asked): a fork is process control,
        // `exec` with `os_spawn` and `os_exec` (at comptime it would fork
        // the compiler).
        "os_fork" => SandboxCategory::Exec,
        // wolf-lang#715 (ruling owed, #54's reasoning): a signal to another
        // process is process control, `exec` with `os_kill`. This
        // process's id, its parent's and the dispositions it holds are
        // process context read and nothing started, `env` with
        // `os_pgid`. (`os_signal_number` reads the host's numbering,
        // `os_error_text`'s shelf: `pure_builtin`.)
        "os_signal_send" => SandboxCategory::Exec,
        "os_pid" | "os_ppid" | "os_signal_ignored" => SandboxCategory::Env,
        // wolf-lang#1009 (#975): one meaning's action, read and never
        // changed — `env`, with `os_signal_ignored`.
        "os_signal_action_one" => SandboxCategory::Env,
        // wolf-lang#747 (#633; the same reading as `os_pid`): who the process
        // runs as is process state it reads — `env`. Changing it (#742)
        // is process control, and changes what every later spawn, exec
        // and signal may do — `exec`, with `os_exec` and
        // `os_signal_send`.
        "os_uid" | "os_euid" | "os_gid" | "os_egid" | "os_groups" => SandboxCategory::Env,
        "os_set_ids" => SandboxCategory::Exec,
        "os_term_foreground" | "os_term_mode" | "os_term_set_mode" => SandboxCategory::Io,
        // wolf-lang#804 (#794): the restore at exit acts on a descriptor the
        // program holds, as the set does — `io`.
        "os_term_restore_at_exit" => SandboxCategory::Io,
        // wolf-lang#725 (ruling owed, #57 R7's reasoning): the window's size and
        // the special characters are read off a descriptor the program
        // holds and start nothing, `io` with `os_term_mode`; the wait on
        // a descriptor and a signal set is signal control, `exec` with
        // `os_signal_wait`.
        "os_term_size" | "os_term_chars" => SandboxCategory::Io,
        "os_signal_wait_fd" => SandboxCategory::Exec,
        // wolf-lang#804 (#795): its widening is signal control too.
        "os_signal_wait_fds" => SandboxCategory::Exec,
        // wolf-lang#1102 (`[os.ready.wait]`, `[os.ready.set]`): the one wait and the
        // set the kernel holds are signal control over the program's
        // handles, `exec` with `os_signal_wait_fds`.
        "os_wait_ready" | "os_ready_open" | "os_ready_set" | "os_ready_wait"
        | "os_ready_close" => SandboxCategory::Exec,
        // wolf-lang#768: a signal to a group or to
        // every process is process control, `exec` with `os_signal_send`;
        // moving this process into a group changes which group every later
        // signal and terminal hand-over reaches, `exec` with `os_set_ids`.
        // (`os_signal_last`, `os_signal_realtime` and `os_signal_text`
        // read the host's table: `pure_builtin`.)
        "os_signal_send_group" | "os_signal_send_all" | "os_set_pgid" => SandboxCategory::Exec,
        // wolf-lang#1089: the spawn in a new session and the move of
        // this process into one are process control, `exec` with
        // `os_spawn_job` and `os_set_pgid`; the session id is a read of
        // this process, `env` with `os_pgid`.
        "os_spawn_session" | "os_setsid" => SandboxCategory::Exec,
        // wolf-lang#863: a spawn, `exec` with the rest of the family.
        "os_spawn_env" => SandboxCategory::Exec,
        // wolf-lang#1677: another process's session id is the same read.
        "os_sid" | "os_sid_of" => SandboxCategory::Env,
        // wolf-lang#1091: a pseudo-terminal is made to run a program on, `exec` with
        // `os_pipe`; its name, its size set and its settings act on a
        // descriptor the program holds and start nothing, `io` with
        // `os_term_set_mode`.
        "os_term_open_pty" => SandboxCategory::Exec,
        "os_term_pty_name" | "os_term_set_size" | "os_term_attr" | "os_term_set_attr" => {
            SandboxCategory::Io
        }
        // The `73ea338` time builtin tier: every clock read and sleep is the
        // one Clock category (X12 — two identical builds must not
        // observe different times).
        // wolf-lang#804 (#798): the clock at nanoseconds is the same clock.
        "clock_ms" | "time_now_ms" | "time_unix_ms" | "time_sleep_ms" | "os_clock_ns" => {
            SandboxCategory::Clock
        }
        // wolf-std#207 (`[os.clock.cpu]`): processor time is a clock too.
        "os_cpu_self" | "os_cpu_children" | "os_cpu_thread" => SandboxCategory::Clock,
        // The OS random source joins `random_seed`'s category (`54857aa`,
        // #143): the determinism rule — same program + target must
        // give bit-identical comptime results on every host, and OS
        // entropy is the loudest possible violation of that.
        "random_seed" | "os_random" => SandboxCategory::Random,
        _ => return None,
    })
}

/// Pure builtin families typed like host stubs but carrying NO
/// capability (`73ea338`: json). They reach no ambient surface, so they are
/// deliberately absent from the sandbox table — the I13 metadata for a
/// package using only these stays capability-free. The comptime engine
/// still refuses them (it models no json evaluator at v0; growing the
/// comptime allowlist is a design decision, not a convenience).
/// (`e794ea7` adds `str_from_utf8` to the same shelf: turning bytes into text
/// is pure arithmetic over a byte sequence, reaches no ambient surface,
/// and carries no capability. It stays comptime-refused with the rest —
/// admitting it would mean modelling `List` values in the comptime sandbox,
/// which is a design decision, not a convenience.)
/// (wolf-lang#202 adds the region accounting queries, wolf-lang#187: they read
/// the memory model's own ledger — no ambient OS surface, no
/// capability — and stay comptime-refused with the rest: the comptime
/// sandbox models no region machine, and a comptime "bytes charged"
/// would be a bit-identical lie on every host.)
/// (wolf-lang#627 adds the byte scan, wolf-lang#411 — arithmetic over a byte
/// sequence, `str_from_utf8`'s shelf exactly — and `os_error` /
/// `os_error_text`, #407: they read what the program's own fs calls
/// left on its task, or the host's message table, and reach no ambient
/// surface a capability names. All four stay comptime-refused: the
/// sandbox models no `List`, and a comptime fs call cannot exist to
/// leave a code.)
/// (wolf-lang#715 adds `os_signal_number`: it reads the host's signal numbering,
/// a table like `os_error_text`'s, and reaches no ambient surface; it
/// stays comptime-refused with the rest — a comptime number would be
/// the COMPILING host's, not the target's.)
/// (wolf-lang#768 adds `os_signal_last`, `os_signal_realtime` and
/// `os_signal_text`: the same table's last number, its
/// real-time range and its words — no ambient surface, comptime-refused
/// for the same reason.)
pub fn pure_builtin(name: &str) -> bool {
    matches!(
        name,
        "json_valid"
            | "json_get"
            | "json_type"
            | "json_len"
            | "str_from_utf8"
            | "region_bytes"
            | "live_region_bytes"
            | "bytes_find"
            | "bytes_count"
            | "os_error"
            | "os_error_text"
            | "os_signal_number"
            | "os_signal_last"
            | "os_signal_realtime"
            | "os_signal_text"
    )
}

/// Convert a checker type to a self-contained comptime type value at
/// the engine boundary (never the other way inside results).
pub fn ty_to_ct(table: &TypeTable, ty: TyId) -> CtType {
    match table.kind(ty) {
        TyKind::Unit => CtType::Unit,
        TyKind::Prim(p) => CtType::Prim(*p),
        TyKind::VaList => CtType::VaList,
        TyKind::TypeTy => CtType::TypeTy,
        TyKind::Tuple(ts) => CtType::Tuple(ts.iter().map(|&t| ty_to_ct(table, t)).collect()),
        TyKind::Nominal { module, name, args } if args.is_empty() => CtType::Nominal {
            module: *module,
            name: name.clone(),
        },
        _ => CtType::Opaque(crate::types::render(table, ty, &|_| Err("_"))),
    }
}

impl<'a> Engine<'a> {
    /// Evaluate an allowlisted intrinsic against argument values.
    pub(super) fn eval_intrinsic(
        &mut self,
        i: Intrinsic,
        args: &[ValId],
        _span: Span,
    ) -> Result<ValId, FaultKind> {
        match i {
            Intrinsic::Assert => {
                let Some(&c) = args.first() else {
                    return Err(FaultKind::EngineGap {
                        construct: "`assert` without an argument",
                    });
                };
                match self.arena.kind(c) {
                    ValueKind::Bool(true) => Ok(self.arena.unit()),
                    ValueKind::Bool(false) => {
                        // The optional second argument rides into the
                        // E0710 rendering when it is a plain string;
                        // anything else is silently dropped (#9).
                        let msg = args.get(1).and_then(|&m| match self.arena.kind(m) {
                            ValueKind::Str(s) => Some(s.clone()),
                            _ => None,
                        });
                        Err(FaultKind::AssertFailed { msg })
                    }
                    _ => Err(FaultKind::EngineGap {
                        construct: "a non-boolean `assert` at comptime",
                    }),
                }
            }
            Intrinsic::TypeInfo => {
                let Some(ct) = self.type_arg(args) else {
                    return Err(FaultKind::NotComptime {
                        what: "`typeinfo` needs a type value".to_string(),
                    });
                };
                Ok(self.build_typeinfo(&ct))
            }
            Intrinsic::TypeBuild => {
                let Some(&d) = args.first() else {
                    return Err(FaultKind::EngineGap {
                        construct: "`typebuild` without a descriptor",
                    });
                };
                self.build_type(d)
            }
            Intrinsic::SizeOf | Intrinsic::AlignOf => {
                let name = if i == Intrinsic::SizeOf {
                    "size_of"
                } else {
                    "align_of"
                };
                let Some(ct) = self.type_arg(args) else {
                    return Err(FaultKind::NotComptime {
                        what: format!("`{name}` needs a type value"),
                    });
                };
                // `()` is zero bytes at alignment 1 (s16's answer for
                // the size, kept).
                if ct == CtType::Unit {
                    let n = if i == Intrinsic::SizeOf { 0 } else { 1 };
                    return Ok(self.arena.int(n, Prim::Int));
                }
                let l = self.ct_layout(&ct)?;
                let n = if i == Intrinsic::SizeOf {
                    l.size
                } else {
                    l.align
                };
                Ok(self.arena.int(n as i128, Prim::Int))
            }
            Intrinsic::OffsetOf => {
                let Some(ct) = self.type_arg(args) else {
                    return Err(FaultKind::NotComptime {
                        what: "`offset_of` needs a type value".to_string(),
                    });
                };
                let field = match args.get(1).map(|&a| self.arena.kind(a)) {
                    Some(ValueKind::Str(s)) => s.clone(),
                    _ => {
                        return Err(FaultKind::NotComptime {
                            what: "`offset_of` needs a field name".to_string(),
                        });
                    }
                };
                let l = self.ct_layout(&ct)?;
                match l.field(&field) {
                    Some(f) => Ok(self.arena.int(f.offset as i128, Prim::Int)),
                    None => Err(FaultKind::NoField {
                        ty: ct.render(),
                        field,
                    }),
                }
            }
            Intrinsic::Implements => Err(FaultKind::EngineGap {
                construct: "`implements` outside its call form",
            }),
        }
    }

    /// The clause's layout of a comptime type value (`[abi.layout.query]`,
    /// wolf-lang#573): a scalar's, or a `#[repr(c)]` struct's; E0708 otherwise.
    fn ct_layout(&self, ct: &CtType) -> Result<crate::layout::CLayout, FaultKind> {
        let res = match ct {
            CtType::VaList => Ok(crate::layout::va_list_layout()),
            CtType::Prim(p) => crate::layout::prim_size(*p)
                .map(|n| crate::layout::CLayout {
                    size: n,
                    align: n,
                    fields: Vec::new(),
                })
                .ok_or_else(|| crate::layout::NoCLayout {
                    what: format!("`{}`", p.name()),
                }),
            CtType::Nominal { module, name } => {
                crate::layout::struct_c_layout(self.sigs, *module as usize, name)
            }
            other => Err(crate::layout::NoCLayout {
                what: format!("`{}`", other.render()),
            }),
        };
        res.map_err(|e| FaultKind::Layout { what: e.what })
    }

    fn type_arg(&self, args: &[ValId]) -> Option<CtType> {
        match self.arena.kind(*args.first()?) {
            ValueKind::Type(t) => Some(t.clone()),
            _ => None,
        }
    }

    /// `implements(T, Trait)`: answered by the trait satisfaction engine
    /// over a scratch table — trial unification, snapshot-safe, no
    /// impl selected, nothing recorded.
    pub(super) fn eval_implements(
        &mut self,
        args: &[ValId],
        tr: &traits::TraitRef,
        _span: Span,
    ) -> Result<ValId, FaultKind> {
        let Some(ct) = self.type_arg(args) else {
            return Err(FaultKind::NotComptime {
                what: "`implements` needs a type value".to_string(),
            });
        };
        let mut table = self.sigs.table.clone();
        let ty = match ct {
            CtType::Prim(p) => table.prim(p),
            CtType::VaList => table.intern(TyKind::VaList),
            CtType::Unit => table.unit(),
            CtType::Nominal { module, name } => table.intern(TyKind::Nominal {
                module,
                name,
                args: Vec::new(),
            }),
            // Synthesized/opaque types have empty impl sets today.
            _ => {
                let v = self.arena.bool_(false);
                return Ok(v);
            }
        };
        let mut vars = crate::unify::VarStore::new();
        let bounds = traits::Bounds::new();
        let yes = traits::satisfies(
            self.sigs, &mut table, &mut vars, &bounds, ty, tr.module, &tr.name, 8,
        );
        Ok(self.arena.bool_(yes))
    }

    /// Build the `TypeInfo` semantic value for a type.
    pub(super) fn build_typeinfo(&mut self, ct: &CtType) -> ValId {
        let (kind, name) = match ct {
            CtType::Prim(p) => ("prim", p.name().to_string()),
            CtType::VaList => ("struct", "VaList".to_string()),
            CtType::Unit => ("unit", "()".to_string()),
            CtType::Tuple(_) => ("tuple", ct.render()),
            CtType::Nominal { module, name } => {
                let k = match self.sigs.get(*module as usize, name) {
                    Some(ItemSig::Struct(_)) => "struct",
                    Some(ItemSig::Enum { .. }) => "enum",
                    _ => "opaque",
                };
                (k, name.clone())
            }
            CtType::Synth { .. } => ("struct", ct.render()),
            CtType::TypeTy => ("type", "type".to_string()),
            CtType::Opaque(s) => ("opaque", s.clone()),
        };
        let fields = self.field_list(ct);
        let variants = self.variant_list(ct);
        let traits = self.trait_list(ct);
        let kind_v = self.arena.str_(kind);
        let name_v = self.arena.str_(name);
        let fields_v = self.arena.intern(ValueKind::Slice(fields));
        let variants_v = self.arena.intern(ValueKind::Slice(variants));
        let traits_v = self.arena.intern(ValueKind::Slice(traits));
        self.arena.intern(ValueKind::Struct {
            module: META_MODULE,
            name: "TypeInfo".to_string(),
            fields: vec![
                ("kind".to_string(), kind_v),
                ("name".to_string(), name_v),
                ("fields".to_string(), fields_v),
                ("variants".to_string(), variants_v),
                ("traits".to_string(), traits_v),
            ],
        })
    }

    fn field_value(&mut self, name: &str, ct: CtType) -> ValId {
        let n = self.arena.str_(name);
        let t = self.arena.ty(ct);
        self.arena.intern(ValueKind::Struct {
            module: META_MODULE,
            name: "Field".to_string(),
            fields: vec![("name".to_string(), n), ("ty".to_string(), t)],
        })
    }

    fn field_list(&mut self, ct: &CtType) -> Vec<ValId> {
        match ct {
            CtType::VaList => [
                ("gp_offset", CtType::Prim(Prim::U32)),
                ("fp_offset", CtType::Prim(Prim::U32)),
                ("overflow_arg_area", CtType::Opaque("*u8".into())),
                ("reg_save_area", CtType::Opaque("*u8".into())),
            ]
            .into_iter()
            .map(|(name, ty)| self.field_value(name, ty))
            .collect(),
            CtType::Nominal { module, name } => {
                let Some(ItemSig::Struct(s)) = self.sigs.get(*module as usize, name) else {
                    return Vec::new();
                };
                // Declaration order — never hash order (determinism).
                let fields: Vec<(String, CtType)> = s
                    .fields
                    .iter()
                    .map(|f| (f.name.clone(), ty_to_ct(&self.sigs.table, f.ty)))
                    .collect();
                fields
                    .into_iter()
                    .map(|(n, t)| self.field_value(&n, t))
                    .collect()
            }
            CtType::Synth { fields } => {
                let fields = fields.clone();
                fields
                    .into_iter()
                    .map(|(n, t)| self.field_value(&n, t))
                    .collect()
            }
            CtType::Tuple(ts) => {
                let ts = ts.clone();
                ts.into_iter()
                    .enumerate()
                    .map(|(i, t)| self.field_value(&i.to_string(), t))
                    .collect()
            }
            _ => Vec::new(),
        }
    }

    fn variant_list(&mut self, ct: &CtType) -> Vec<ValId> {
        let CtType::Nominal { module, name } = ct else {
            return Vec::new();
        };
        let m = *module as usize;
        if !matches!(self.sigs.get(m, name), Some(ItemSig::Enum { .. })) {
            return Vec::new();
        }
        let Some(item) = self.pkg.tables[m].get(name) else {
            return Vec::new();
        };
        let (file, decl) = (item.file, item.decl);
        let Some(node) = self.pkg.files[file]
            .parse
            .root
            .nodes()
            .filter(|n| n.kind.is_item())
            .nth(decl)
        else {
            return Vec::new();
        };
        let Some(d) = EnumDecl::cast(node) else {
            return Vec::new();
        };
        let src = &self.pkg.files[file].raw.src;
        let names: Vec<String> = d
            .variants()
            .filter_map(|v| v.name())
            .map(|t| {
                String::from_utf8_lossy(&src[t.span.lo as usize..t.span.hi as usize]).into_owned()
            })
            .collect();
        names.into_iter().map(|n| self.arena.str_(n)).collect()
    }

    /// The implemented-trait names of a type, in sorted order (never
    /// impl-declaration order — that would leak file iteration).
    fn trait_list(&mut self, ct: &CtType) -> Vec<ValId> {
        let mut names: Vec<String> = Vec::new();
        for imp in &self.sigs.impls {
            let Some(tr) = &imp.trait_ref else { continue };
            let self_kind = self.sigs.table.kind(imp.self_ty);
            let hit = match (ct, self_kind) {
                (CtType::Prim(p), TyKind::Prim(q)) => p == q,
                (CtType::VaList, TyKind::VaList) => true,
                (
                    CtType::Nominal { module, name },
                    TyKind::Nominal {
                        module: m,
                        name: n,
                        args,
                    },
                ) => *module == *m && name == n && args.is_empty(),
                _ => false,
            };
            if hit && !names.contains(&tr.name) {
                names.push(tr.name.clone());
            }
        }
        names.sort();
        names.into_iter().map(|n| self.arena.str_(n)).collect()
    }

    /// `typebuild(desc)`: a slice of `(name, type)` pairs → a
    /// synthesized struct type value. Semantic in, semantic out.
    fn build_type(&mut self, desc: ValId) -> Result<ValId, FaultKind> {
        let ValueKind::Slice(items) = self.arena.kind(desc).clone() else {
            return Err(FaultKind::NotComptime {
                what: "`typebuild` needs a slice of `(name, type)` pairs".to_string(),
            });
        };
        let mut fields = Vec::with_capacity(items.len());
        for it in items {
            let ValueKind::Tuple(pair) = self.arena.kind(it).clone() else {
                return Err(FaultKind::NotComptime {
                    what: "`typebuild` needs `(name, type)` pairs".to_string(),
                });
            };
            let (Some(&n), Some(&t)) = (pair.first(), pair.get(1)) else {
                return Err(FaultKind::NotComptime {
                    what: "`typebuild` needs two-element pairs".to_string(),
                });
            };
            let (ValueKind::Str(name), ValueKind::Type(ty)) =
                (self.arena.kind(n).clone(), self.arena.kind(t).clone())
            else {
                return Err(FaultKind::NotComptime {
                    what: "`typebuild` pairs are `(str, type)`".to_string(),
                });
            };
            fields.push((name, ty));
        }
        Ok(self.arena.ty(CtType::Synth { fields }))
    }
}
