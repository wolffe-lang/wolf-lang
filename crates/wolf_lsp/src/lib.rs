//! `wolf lsp` — the transport-only LSP shim over the `wolf_query`
//! contract (v0: the compiler *is* the language server).
//!
//! Strictly a serialization boundary (matklad's rule, report 09): this
//! crate knows JSON-RPC, the LSP lifecycle, position encodings and
//! wire shapes; it computes nothing. Every answer comes from a
//! [`wolf_query::Snapshot`], so editor diagnostics and CLI builds are
//! one truth by construction.
//!
//! # Capability set
//!
//! `positionEncoding` (utf-8 preferred / utf-16 default / utf-32),
//! full-text sync with didSave, `publishDiagnostics` on
//! open/change(debounced)/save, `textDocument/hover` (typed subset),
//! `textDocument/documentSymbol`, `textDocument/formatting`
//! (whole-document, via the one formatter), `textDocument/codeAction`
//! (machine-applicable fix-its as quickfixes),
//! `textDocument/completion` (`e7abf03`: keywords, in-scope names, member
//! completion after `.` — trigger character `.`, which is both member
//! access and the module path separator; the incomplete-buffer
//! contract lives in `wolf_query::Snapshot::completions`),
//! `textDocument/definition`, `textDocument/references`,
//! `textDocument/prepareRename` + `textDocument/rename` (wolf-lang#210: the
//! navigation trio, answered from the binding table the resolver and
//! checker keep — never a textual search; `LocationLink[]` when the
//! client declares `linkSupport`, `documentChanges` when it declares
//! `workspaceEdit.documentChanges`; rename refuses BY NAME with
//! `RequestFailed` for keywords, builtins, prelude names, std/`import
//! c` symbols and modules — the refusal set is `wolf_query`'s
//! `navigate` module docs), `$/cancelRequest` honored into the query
//! layer.
//!
//! wolf-lang#221 adds the annotating trio over the same table: signature help
//! (`TypedBody::calls` — the declared parameter surface, the active
//! parameter by the commas before the cursor, trigger `(` and `,`),
//! semantic tokens (full and range; the closed kind set and the
//! standard legend names are `wolf_query`'s `annotate` module docs;
//! `declaration` and `readonly` modifiers), and inlay hints (inferred
//! `let`/`var` types, parameter names at call sites — each class
//! switchable off through `initializationOptions.inlayHints`, the
//! capability declared either way).
//!
//! **Still absent, refused by name** (MethodNotFound with the method
//! named — never faked, per the track's rule): semantic-token deltas,
//! range formatting, workspace symbols, the pull-diagnostics model.
//!
//! Transport is rust-analyzer's `lsp-server` (L1: framing, handshake,
//! IO threads — the parts with sharp edges — and no policy). The main
//! loop, concurrency and cancellation policy live in [`server`];
//! UTF-16/UTF-32 translation lives in [`positions`] and nowhere else.

mod convert;
pub mod positions;
mod server;

pub use server::{main_loop, main_loop_with};
pub use wolf_query::{PackageRoots, RootsResolver};

/// Serve LSP over stdio until `exit`, with no std (the prelude stub).
///
/// Returns the exit code the LSP lifecycle demands: `0` when `exit`
/// followed `shutdown`, `1` for a bare `exit` — the driver passes it to
/// `std::process::exit` unchanged.
pub fn run_stdio() -> Result<i32, Box<dyn std::error::Error + Send + Sync>> {
    run_stdio_with(None)
}

/// Serve LSP over stdio until `exit`, each package resolving `std` and
/// its dependencies against the trees `roots` names — the driver's
/// `wolf lsp` entry, which passes `wolf build`'s order (wolf-lang#726).
pub fn run_stdio_with(
    roots: Option<RootsResolver>,
) -> Result<i32, Box<dyn std::error::Error + Send + Sync>> {
    let (connection, io_threads) = lsp_server::Connection::stdio();
    let code = main_loop_with(connection, roots)?;
    io_threads.join()?;
    Ok(code)
}
