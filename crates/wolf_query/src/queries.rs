//! The queries (contract clauses 4–5): diagnostics-for-package,
//! type-at-position, def-of-symbol, document symbols, formatting.
//!
//! All of them run on a [`Snapshot`], return compiler values (byte
//! spans, [`wolf_diag::Diagnostic`]), and pass through the one catch
//! layer ([`Snapshot::guard`]) so cancellation surfaces as
//! `Err(Cancelled)` and never as a dropped request.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use wolf_ast::{Child, GreenNode, GreenToken, SyntaxKind};
use wolf_diag::Diagnostic;
use wolf_span::{FileId, SourceMap, Span};

use crate::host::{Cancelled, Snapshot};
use crate::overlay::OverlayLoader;

// ------------------------------------------------------------- results --

/// One source file of an analyzed package: identity, path, and the
/// exact text the analysis read (overlay or disk).
#[derive(Clone)]
pub struct SourceFile {
    pub file: FileId,
    pub path: PathBuf,
    pub text: Arc<Vec<u8>>,
}

/// The diagnostics of the package around one entry file — the same
/// codes at the same spans the CLI reports for the same bytes
/// (contract clause 5).
pub struct DiagnosticsBatch {
    /// Every file the analysis loaded (the entry alone when the ladder
    /// stopped at lex/parse). Span `FileId`s resolve through this list.
    pub files: Vec<SourceFile>,
    /// The full ladder output, deterministically sorted.
    pub diagnostics: Vec<Diagnostic>,
    /// The deepest phase the ladder completed for this package:
    /// `"lex" | "parse" | "resolve" | "typecheck"`.
    pub phase: &'static str,
}

impl DiagnosticsBatch {
    /// Resolve a span's file to its source entry.
    pub fn source(&self, file: FileId) -> Option<&SourceFile> {
        self.files.iter().find(|s| s.file == file)
    }
}

/// A type-at-position answer (the typed subset).
pub struct HoverResult {
    /// Rendered wolf source: `name: ty`, a bare type, or an item
    /// header (`fn count`).
    pub text: String,
    /// Doc-comment text (`///` lines, stripped), when trivially there.
    pub doc: Option<String>,
    /// The span the answer is about (highlight range).
    pub span: Span,
}

/// A navigation answer (wolf-lang#210): a name token's location — the
/// declaration for `definition`, one use for `references` — plus the
/// token at the cursor that asked (`origin`, for `LocationLink`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DefResult {
    pub path: PathBuf,
    pub span: Span,
    pub origin: Span,
}

/// Document-symbol kinds (the shim maps these onto LSP's enum).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum SymbolKind {
    Fn,
    Struct,
    Enum,
    Variant,
    Field,
    Trait,
    Impl,
    TypeAlias,
    Const,
    Let,
    Var,
}

/// One entry of the document outline (from the parse tree — resilient,
/// answers on broken code too).
pub struct DocSymbol {
    pub name: String,
    pub kind: SymbolKind,
    /// The whole construct (outline range).
    pub full_span: Span,
    /// The defining name token (selection range).
    pub name_span: Span,
    pub children: Vec<DocSymbol>,
}

/// A whole-document format answer.
pub struct FormatResult {
    /// The canonical text. Byte-identical input formats to itself —
    /// the shim turns that into zero edits.
    pub text: Vec<u8>,
    /// Syntax errors were present: error regions passed through
    /// verbatim (`wolf_fmt` partial contract).
    pub partial: bool,
}

// ------------------------------------------------------- the analysis --

/// The memoized per-entry analysis (v0 execution model: computed at
/// most once per entry per revision; see the crate docs).
pub(crate) struct PackageAnalysis {
    pub(crate) files: Vec<SourceFile>,
    pub(crate) diagnostics: Vec<Diagnostic>,
    pub(crate) phase: &'static str,
    /// Present from the resolve rung down (even when errors stop the
    /// ladder there — hover and def-of answer on what resolved).
    pub(crate) resolution: Option<wolf_sema::Resolution>,
    /// Present when the resolve rung passed clean; its diagnostics are
    /// withheld from `diagnostics` while any body is `NotYetCheckable`
    /// (the CLI's conservatism ledger, mirrored).
    pub(crate) typecheck: Option<wolf_sema::Typecheck>,
    /// Every loaded file's real path (wolf-lang#726). A std or dependency file
    /// DISPLAYS as `std://…`/`pkg://…` (D7: diagnostics and interfaces
    /// never leak a tree's location), but navigation into it must name
    /// a file an editor can open. Empty before the resolve rung.
    pub(crate) paths: HashMap<FileId, PathBuf>,
}

impl PackageAnalysis {
    /// The file a span lives in, as a path an editor can open.
    pub(crate) fn path_of_file(&self, file: FileId) -> Option<PathBuf> {
        self.paths.get(&file).cloned()
    }
}

/// Files a disk search for a package entry may analyse per query.
const DISK_ENTRY_LIMIT: usize = 32;
/// Directories above a file that a disk search for a package entry visits.
const DISK_ENTRY_LEVELS: usize = 8;

fn first_error(ds: &[Diagnostic]) -> bool {
    ds.iter().any(|d| d.severity == wolf_diag::Severity::Error)
}

impl Snapshot {
    /// Compute (or reuse) the package analysis around `entry`,
    /// mirroring the CLI's phase ladder exactly. `None` when the entry
    /// is unreadable.
    pub(crate) fn analysis(&self, entry: &Path) -> Option<Arc<PackageAnalysis>> {
        let key = crate::overlay::normalize(entry);
        let entry = key.as_path();
        if let Some(hit) = self
            .cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&key)
        {
            return Some(Arc::clone(hit));
        }
        let computed = Arc::new(self.compute_analysis(entry)?);
        self.cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(key, Arc::clone(&computed));
        Some(computed)
    }

    /// Navigation in an imported file must keep its package context.
    /// Treating that file as a fresh CLI entry makes sibling imports
    /// disappear and prevents typecheck from recording member references.
    /// Prefer the outermost open entry whose resolved import graph really
    /// contains the requested file; path order breaks ties deterministically.
    /// When no open file does (the importer is closed), look on disk: the
    /// `.lu` files directly in each directory above the file, outermost
    /// first, up to a directory that holds `wolf.pkg` or `.git`
    /// (wolf-lang#1282). The search analyses at most [`DISK_ENTRY_LIMIT`]
    /// files and reads through the overlays, so an open buffer's text wins
    /// over the disk's. A failed ancestor analysis never hides a usable
    /// standalone analysis. Diagnostics still use `analysis` directly:
    /// their CLI ladder is unchanged.
    pub(crate) fn analysis_in_open_package(&self, entry: &Path) -> Option<Arc<PackageAnalysis>> {
        self.navigation_package(entry).map(|(a, _)| a)
    }

    /// [`Self::analysis_in_open_package`], and whether the answer is only
    /// a fragment of a package: no entry that contains the file was found
    /// and the file's own imports do not resolve, so an edit built from it
    /// would miss the files it could not see.
    pub(crate) fn navigation_package(&self, entry: &Path) -> Option<(Arc<PackageAnalysis>, bool)> {
        let entry = crate::overlay::normalize(entry);
        let mut open: Vec<PathBuf> = self
            .overlays
            .paths()
            .filter(|p| {
                **p != entry
                    && p.extension().is_some_and(|e| e == "lu")
                    && p.parent().is_some_and(|dir| entry.starts_with(dir))
            })
            .cloned()
            .collect();
        open.sort_by(|a, b| {
            a.components()
                .count()
                .cmp(&b.components().count())
                .then(a.cmp(b))
        });
        for candidate in &open {
            if let Some(a) = self.package_containing(candidate, &entry) {
                return Some((a, false));
            }
        }
        let tried: std::collections::HashSet<&PathBuf> = open.iter().collect();
        let on_disk = self
            .disk_entries(&entry)
            .into_iter()
            .filter(|p| !tried.contains(p))
            .take(DISK_ENTRY_LIMIT);
        for candidate in on_disk {
            if let Some(a) = self.package_containing(&candidate, &entry) {
                return Some((a, false));
            }
        }
        let a = self.analysis(&entry)?;
        let fragment = a
            .diagnostics
            .iter()
            .any(|d| d.code == wolf_diag::codes::E0301);
        Some((a, fragment))
    }

    /// The analysis of `candidate` when it typechecks and its resolved
    /// import graph contains `entry`.
    fn package_containing(&self, candidate: &Path, entry: &Path) -> Option<Arc<PackageAnalysis>> {
        self.checkpoint();
        let a = self.analysis(candidate)?;
        (a.typecheck.is_some()
            && a.resolution
                .as_ref()
                .is_some_and(|res| file_index(res, entry).is_some()))
        .then_some(a)
    }

    /// The `.lu` files that sit directly in a directory above `entry`,
    /// outermost directory first and path order within one, walking up
    /// to the first directory that holds a package marker.
    fn disk_entries(&self, entry: &Path) -> Vec<PathBuf> {
        let mut dirs = Vec::new();
        let mut dir = entry.parent();
        while let Some(d) = dir {
            if dirs.len() >= DISK_ENTRY_LEVELS {
                break;
            }
            dirs.push(d.to_path_buf());
            if d.join("wolf.pkg").exists() || d.join(".git").exists() {
                break;
            }
            dir = d.parent();
        }
        dirs.reverse();
        let mut out = Vec::new();
        for d in dirs {
            let mut files: Vec<PathBuf> = std::fs::read_dir(&d)
                .into_iter()
                .flatten()
                .flatten()
                .map(|e| crate::overlay::normalize(&e.path()))
                .filter(|p| p.extension().is_some_and(|e| e == "lu") && p != entry)
                .collect();
            files.sort();
            out.extend(files);
        }
        out
    }

    fn compute_analysis(&self, entry: &Path) -> Option<PackageAnalysis> {
        self.compute_analysis_from(entry, &self.overlays)
    }

    /// The same phase ladder, read through an explicit overlay set.
    /// The completion query analyzes *repaired* text (the `.partial`
    /// at the cursor deleted) through a patched clone of the
    /// snapshot's overlays; those results are never cached — the
    /// repair is per-request. Everything else is byte-identical to
    /// the memoized path.
    pub(crate) fn compute_analysis_from(
        &self,
        entry: &Path,
        overlays: &crate::overlay::OverlayStore,
    ) -> Option<PackageAnalysis> {
        self.begin();
        let text = overlays.read(entry)?;
        let mut sm = SourceMap::new();
        let id = sm.intern(entry);
        let entry_file = SourceFile {
            file: id,
            path: entry.to_path_buf(),
            text: Arc::clone(&text),
        };

        // Rung 1: lex. An error stops the ladder with the lex set only.
        let lexed = wolf_lex::lex(id, text.as_slice());
        if first_error(&lexed.diagnostics) {
            return Some(PackageAnalysis {
                files: vec![entry_file],
                diagnostics: lexed.diagnostics,
                phase: "lex",
                resolution: None,
                typecheck: None,
                paths: HashMap::new(),
            });
        }
        self.checkpoint();

        // Rung 2: parse (entry only — package loading is rung 3's).
        let parsed = wolf_parse::parse_tokens(&lexed, text.as_slice());
        let mut all = lexed.diagnostics;
        all.extend(parsed.diagnostics);
        wolf_diag::sort_diagnostics(&mut all);
        if first_error(&all) {
            return Some(PackageAnalysis {
                files: vec![entry_file],
                diagnostics: all,
                phase: "parse",
                resolution: None,
                typecheck: None,
                paths: HashMap::new(),
            });
        }
        self.checkpoint();

        // Rung 3: resolve the single-entry package through the overlay,
        // against the std and dependency trees the host's resolver
        // names for the package root (wolf-lang#726: `wolf build`'s order).
        let roots = self.roots_for(crate::overlay::normalize(entry).parent()?);
        let mut loader = OverlayLoader::new(entry, overlays, &mut sm)?.with_roots(roots);
        let res =
            wolf_sema::resolve_package(&mut loader, &wolf_sema::AliasTable::default()).ok()?;
        drop(loader);
        let paths: HashMap<FileId, PathBuf> = res
            .package
            .files
            .iter()
            .map(|u| (u.raw.file, sm.path(u.raw.file).to_path_buf()))
            .collect();
        let files: Vec<SourceFile> = res
            .package
            .files
            .iter()
            .map(|u| SourceFile {
                file: u.raw.file,
                path: PathBuf::from(&u.raw.display),
                text: Arc::new(u.raw.src.clone()),
            })
            .collect();
        if first_error(&res.diagnostics) {
            let diagnostics = res.diagnostics.clone();
            return Some(PackageAnalysis {
                files,
                diagnostics,
                phase: "resolve",
                resolution: Some(res),
                typecheck: None,
                paths,
            });
        }
        self.checkpoint();

        // Rung 4: typecheck. Partial type errors are withheld while any
        // body is NotYetCheckable (the CLI's rule, kept byte-for-byte);
        // the typed bodies still serve hover on what *was* checked.
        let tc = wolf_sema::typecheck_package(&res);
        let (diagnostics, phase) = if tc.not_yet.is_empty() {
            let mut all = res.diagnostics.clone();
            all.extend(tc.diagnostics.iter().cloned());
            wolf_diag::sort_diagnostics(&mut all);
            (all, "typecheck")
        } else {
            (res.diagnostics.clone(), "resolve")
        };
        Some(PackageAnalysis {
            files,
            diagnostics,
            phase,
            resolution: Some(res),
            typecheck: Some(tc),
            paths,
        })
    }

    // -------------------------------------------------- public queries --

    /// Diagnostics for the package around `entry` (contract clause 5).
    /// `Ok(None)` when the entry is unreadable.
    pub fn diagnostics(&self, entry: &Path) -> Result<Option<DiagnosticsBatch>, Cancelled> {
        self.guard(|| {
            self.analysis(entry).map(|a| DiagnosticsBatch {
                files: a.files.clone(),
                diagnostics: a.diagnostics.clone(),
                phase: a.phase,
            })
        })
    }

    /// Type-at-position on the typed subset. `NotYetCheckable` regions
    /// (and files that never reached typecheck) answer `None` honestly
    /// — never a guess.
    pub fn type_at(&self, entry: &Path, offset: u32) -> Result<Option<HoverResult>, Cancelled> {
        self.guard(|| self.type_at_impl(entry, offset))
    }

    /// Def-of-symbol — the name for [`Snapshot::definition`]
    /// (wolf-lang#210 moved the answer from a by-name lookup onto the binding
    /// table; the surface is unchanged).
    pub fn def_of(&self, entry: &Path, offset: u32) -> Result<Option<DefResult>, Cancelled> {
        self.definition(entry, offset)
    }

    /// The document outline, from the parse tree alone (answers on
    /// broken and unresolved code — resilience paying out).
    pub fn document_symbols(&self, path: &Path) -> Result<Option<Vec<DocSymbol>>, Cancelled> {
        self.guard(|| {
            self.begin();
            let text = self.file_text(path)?;
            let mut sm = SourceMap::new();
            let id = sm.intern(path);
            let parse = wolf_parse::parse_file(id, &text);
            Some(outline(&parse.root, &text))
        })
    }

    /// The documentation surface of the package around `entry` — the
    /// same model `wolf doc` renders and hover reads (wolf-lang#79). `Ok(None)`
    /// when the entry never reached resolution.
    pub fn docs(
        &self,
        entry: &Path,
        private: bool,
    ) -> Result<Option<crate::docs::DocPackage>, Cancelled> {
        self.guard(|| {
            let a = self.analysis(entry)?;
            let res = a.resolution.as_ref()?;
            Some(crate::docs::doc_package(res, private))
        })
    }

    /// Whole-document formatting via the one formatter (`wolf_fmt`).
    /// `Ok(None)` when the file is unreadable or the formatter fell
    /// back (self-check failure — never corrupt, so never edit).
    pub fn format(&self, path: &Path) -> Result<Option<FormatResult>, Cancelled> {
        self.guard(|| {
            self.begin();
            let text = self.file_text(path)?;
            let mut sm = SourceMap::new();
            let id = sm.intern(path);
            let out = wolf_fmt::format_source(id, &text);
            if out.fell_back {
                return None;
            }
            Some(FormatResult {
                text: out.text,
                partial: out.partial,
            })
        })
    }

    // ---------------------------------------------------------- innards --

    fn type_at_impl(&self, entry: &Path, offset: u32) -> Option<HoverResult> {
        let a = self.analysis_in_open_package(entry)?;
        let res = a.resolution.as_ref()?;
        let file_idx = file_index(res, entry)?;
        let unit = &res.package.files[file_idx];

        // Item-name hover answers from the parse tree (doc comments are
        // trivially available there), independent of the typed subset.
        if let Some(hit) = item_header_at(&unit.parse.root, &unit.raw.src, offset) {
            return Some(hit);
        }

        let tc = a.typecheck.as_ref()?;
        let (decl, member) = decl_at(&unit.parse.root, offset)?;
        let outcome = tc
            .bodies
            .iter()
            .find(|o| o.body.file == file_idx && o.body.decl == decl && o.body.member == member)?;
        let wolf_sema::BodyResult::Checked(tb) = &outcome.result else {
            return None; // NotYetCheckable / errored: nothing, honestly.
        };
        // A method call that resolved to a top-level `fn` — a std data
        // type's home-module method (`[type.method.home]`) above all —
        // answers that function's signature and doc comment, read from
        // its own file (wolf-lang#726). Fields and `impl` methods keep the typed
        // answer below.
        if let Some(hit) = tb
            .member_refs
            .iter()
            .find(|(u, _)| u.lo <= offset && offset < u.hi)
            .and_then(|(u, decl)| fn_decl_hover(res, tc, *u, *decl))
        {
            return Some(hit);
        }
        let render = |t| wolf_sema::types::render(&tb.table, t, &|_| Err("_"));
        // A local's name token answers `name: ty`; otherwise the
        // innermost recorded expression answers its type.
        if let Some((name, span, ty)) = tb
            .locals
            .iter()
            .find(|(_, s, _)| s.lo <= offset && offset < s.hi)
        {
            return Some(HoverResult {
                text: format!("{name}: {}", render(*ty)),
                doc: None,
                span: *span,
            });
        }
        let (span, ty) = tb
            .exprs
            .iter()
            .filter(|(s, _)| s.lo <= offset && offset < s.hi)
            .min_by_key(|(s, _)| s.hi - s.lo)?;
        // A subscript inside a 1-origin scope states the mode (
        // `[gram.attr.index]`): the shift is invisible in the source,
        // so the hover is where it becomes visible.
        let doc = if tc.sigs.origins.origin_at(*span) == 1
            && bracket_apply_with_span(&unit.parse.root, *span)
        {
            Some(
                "Subscripts here count from 1 — an `index(1)` origin marker \
                 is in force (`[gram.attr.index]`)."
                    .to_string(),
            )
        } else {
            None
        };
        Some(HoverResult {
            text: render(*ty),
            doc,
            span: *span,
        })
    }
}

// ------------------------------------------------------- tree helpers --

/// Position of `entry` within the loaded package's file list.
pub(crate) fn file_index(res: &wolf_sema::Resolution, entry: &Path) -> Option<usize> {
    let entry_display = crate::overlay::normalize(entry)
        .display()
        .to_string()
        .replace('\\', "/");
    res.package
        .files
        .iter()
        .position(|u| u.raw.display == entry_display)
}

/// The (decl ordinal, member ordinal) coordinates `BodyRef` uses, for
/// the item containing `offset`.
/// Is there a `BracketApply` node with exactly this span? The hover's
/// answering expression is a subscript precisely when there is.
fn bracket_apply_with_span(node: &GreenNode, span: Span) -> bool {
    if node.kind == SyntaxKind::BracketApply && node.span == span {
        return true;
    }
    node.nodes()
        .filter(|c| c.span.lo <= span.lo && span.hi <= c.span.hi)
        .any(|c| bracket_apply_with_span(c, span))
}

pub(crate) fn decl_at(root: &GreenNode, offset: u32) -> Option<(usize, Option<usize>)> {
    let (decl, node) = root
        .nodes()
        .filter(|n| n.kind.is_item())
        .enumerate()
        .find(|(_, n)| n.span.lo <= offset && offset < n.span.hi)?;
    if matches!(node.kind, SyntaxKind::ImplDecl | SyntaxKind::TraitDecl) {
        let member = node
            .nodes()
            .filter(|n| n.kind.is_item())
            .enumerate()
            .find(|(_, m)| m.span.lo <= offset && offset < m.span.hi)
            .map(|(i, _)| i);
        if member.is_some() {
            return Some((decl, member));
        }
    }
    Some((decl, None))
}

/// Hover on a top-level item's *name token*: header text + doc comment.
fn item_header_at(root: &GreenNode, src: &[u8], offset: u32) -> Option<HoverResult> {
    let item = root
        .nodes()
        .filter(|n| n.kind.is_item())
        .find(|n| n.span.lo <= offset && offset < n.span.hi)?;
    let (keyword, name_tok) = item_keyword_and_name(item)?;
    if !(name_tok.span.lo <= offset && offset < name_tok.span.hi) {
        return None;
    }
    // ONE doc-comment model (wolf-lang#79): hover reads what `wolf doc` reads.
    let doc = crate::docs::first_token(item)
        .and_then(|t| crate::docs::outer_doc(t, src))
        .map(|d| d.text);
    let name_text = String::from_utf8_lossy(name_tok.text(src));
    Some(HoverResult {
        text: format!("{keyword} {name_text}"),
        doc,
        span: name_tok.span,
    })
}

/// Hover for a use (`at`, in the asking file) of the top-level `fn`
/// whose name token is `decl`: `// <module>` then the signature, and
/// the declaration's doc comment — what `wolf doc` publishes for it.
/// `None` when `decl` is not a top-level `fn` name.
fn fn_decl_hover(
    res: &wolf_sema::Resolution,
    tc: &wolf_sema::Typecheck,
    at: Span,
    decl: Span,
) -> Option<HoverResult> {
    let file_idx = res
        .package
        .files
        .iter()
        .position(|u| u.raw.file == decl.file)?;
    let unit = &res.package.files[file_idx];
    let header = item_header_at(&unit.parse.root, &unit.raw.src, decl.lo)?;
    let name = header.text.strip_prefix("fn ")?;
    let module = res
        .package
        .modules
        .iter()
        .position(|m| m.files.contains(&file_idx))?;
    let Some(wolf_sema::sig::ItemSig::Fn(sig)) = tc.sigs.get(module, name) else {
        return None;
    };
    let shown = crate::completions::render_fn_sig(&tc.sigs.table, name, sig);
    let path = &res.package.modules[module].path;
    let text = if path.is_empty() {
        shown
    } else {
        format!("// {}\n{shown}", path.join("."))
    };
    Some(HoverResult {
        text,
        doc: header.doc,
        span: at,
    })
}

fn item_keyword_and_name(item: &GreenNode) -> Option<(&'static str, &GreenToken)> {
    let name = match item.kind {
        SyntaxKind::FnDecl => wolf_ast::FnDecl::cast(item)?.name()?,
        SyntaxKind::StructDecl => wolf_ast::StructDecl::cast(item)?.name()?,
        SyntaxKind::EnumDecl => wolf_ast::EnumDecl::cast(item)?.name()?,
        SyntaxKind::TraitDecl => wolf_ast::TraitDecl::cast(item)?.name()?,
        SyntaxKind::TypeDecl => wolf_ast::TypeDecl::cast(item)?.name()?,
        SyntaxKind::ConstDecl => wolf_ast::ConstDecl::cast(item)?.name()?,
        _ => return None,
    };
    let keyword = match item.kind {
        SyntaxKind::FnDecl => "fn",
        SyntaxKind::StructDecl => "struct",
        SyntaxKind::EnumDecl => "enum",
        SyntaxKind::TraitDecl => "trait",
        SyntaxKind::TypeDecl => "type",
        SyntaxKind::ConstDecl => "const",
        _ => unreachable!(),
    };
    Some((keyword, name))
}

// ------------------------------------------------------------ outline --

fn outline(root: &GreenNode, src: &[u8]) -> Vec<DocSymbol> {
    root.nodes()
        .filter(|n| n.kind.is_item())
        .filter_map(|n| symbol_of(n, src, false))
        .collect()
}

fn symbol_of(node: &GreenNode, src: &[u8], nested: bool) -> Option<DocSymbol> {
    let text = |t: &GreenToken| String::from_utf8_lossy(t.text(src)).into_owned();
    let leaf = |name: String, kind, name_span| DocSymbol {
        name,
        kind,
        full_span: node.span,
        name_span,
        children: Vec::new(),
    };
    match node.kind {
        SyntaxKind::FnDecl => {
            let d = wolf_ast::FnDecl::cast(node)?;
            let n = d.name()?;
            let _ = nested; // methods and free fns share the Fn kind in v0
            Some(leaf(text(n), SymbolKind::Fn, n.span))
        }
        SyntaxKind::StructDecl => {
            let d = wolf_ast::StructDecl::cast(node)?;
            let n = d.name()?;
            let children = d
                .fields()
                .filter_map(|f| {
                    let fname = f.name()?;
                    Some(DocSymbol {
                        name: text(fname),
                        kind: SymbolKind::Field,
                        full_span: f.syntax().span,
                        name_span: fname.span,
                        children: Vec::new(),
                    })
                })
                .collect();
            Some(DocSymbol {
                name: text(n),
                kind: SymbolKind::Struct,
                full_span: node.span,
                name_span: n.span,
                children,
            })
        }
        SyntaxKind::EnumDecl => {
            let d = wolf_ast::EnumDecl::cast(node)?;
            let n = d.name()?;
            let children = d
                .variants()
                .filter_map(|v| {
                    let vname = v.name()?;
                    Some(DocSymbol {
                        name: text(vname),
                        kind: SymbolKind::Variant,
                        full_span: v.syntax().span,
                        name_span: vname.span,
                        children: Vec::new(),
                    })
                })
                .collect();
            Some(DocSymbol {
                name: text(n),
                kind: SymbolKind::Enum,
                full_span: node.span,
                name_span: n.span,
                children,
            })
        }
        SyntaxKind::TraitDecl => {
            let d = wolf_ast::TraitDecl::cast(node)?;
            let n = d.name()?;
            let children = d
                .members()
                .filter_map(|m| symbol_of(m, src, true))
                .collect();
            Some(DocSymbol {
                name: text(n),
                kind: SymbolKind::Trait,
                full_span: node.span,
                name_span: n.span,
                children,
            })
        }
        SyntaxKind::ImplDecl => {
            let d = wolf_ast::ImplDecl::cast(node)?;
            // Header rendered from the parts present: `impl Trait for T`
            // or `impl T` — resilient on broken headers.
            let trait_name = d.trait_path().and_then(|p| p.segments().last().map(&text));
            let self_ty = d.self_ty().map(|t| {
                String::from_utf8_lossy(&src[t.span.lo as usize..t.span.hi as usize]).into_owned()
            });
            let name = match (trait_name, self_ty) {
                (Some(tr), Some(ty)) => format!("impl {tr} for {ty}"),
                (Some(tr), None) => format!("impl {tr}"),
                (None, Some(ty)) => format!("impl {ty}"),
                (None, None) => "impl".to_string(),
            };
            let name_span = d.trait_path().map(|p| p.syntax().span).unwrap_or(node.span);
            let children = d
                .members()
                .filter_map(|m| symbol_of(m, src, true))
                .collect();
            Some(DocSymbol {
                name,
                kind: SymbolKind::Impl,
                full_span: node.span,
                name_span,
                children,
            })
        }
        SyntaxKind::TypeDecl => {
            let d = wolf_ast::TypeDecl::cast(node)?;
            let n = d.name()?;
            Some(leaf(text(n), SymbolKind::TypeAlias, n.span))
        }
        SyntaxKind::ConstDecl => {
            let d = wolf_ast::ConstDecl::cast(node)?;
            let n = d.name()?;
            Some(leaf(text(n), SymbolKind::Const, n.span))
        }
        SyntaxKind::LetDecl | SyntaxKind::VarDecl => {
            let kind = if node.kind == SyntaxKind::LetDecl {
                SymbolKind::Let
            } else {
                SymbolKind::Var
            };
            // Binding names live in the pattern; take the first
            // binder's first identifier (a comma group has several —
            // a binding group).
            let binders = wolf_ast::binding_binders(node);
            let pat = binders.iter().find_map(|b| b.pattern)?;
            let first = pattern_idents(pat).next()?;
            Some(leaf(text(first), kind, first.span))
        }
        _ => None,
    }
}

pub(crate) fn pattern_idents(node: &GreenNode) -> impl Iterator<Item = &GreenToken> {
    // Flat walk: identifier tokens anywhere inside the pattern.
    fn collect<'a>(n: &'a GreenNode, out: &mut Vec<&'a GreenToken>) {
        for child in &n.children {
            match child {
                Child::Token(t) if t.kind == SyntaxKind::Ident => out.push(t),
                Child::Node(inner) => collect(inner, out),
                _ => {}
            }
        }
    }
    let mut v = Vec::new();
    collect(node, &mut v);
    v.into_iter()
}
