//! Compiler values → LSP wire shapes. Pure functions; every position
//! translation routes through [`crate::positions`] (the one-module
//! rule). Nothing here reaches back into `wolf_query`.

use std::collections::HashMap;
use std::path::Path;

use lsp_types::{
    CodeAction, CodeActionKind, CompletionItem, CompletionItemKind, DiagnosticRelatedInformation,
    DiagnosticSeverity, DocumentSymbol, Documentation, InlayHint, InlayHintKind, InlayHintLabel,
    Location, MarkupContent, MarkupKind, NumberOrString, ParameterInformation, ParameterLabel,
    Range, SemanticToken, SemanticTokenModifier, SemanticTokenType, SemanticTokens,
    SemanticTokensLegend, SignatureHelp, SignatureInformation, SymbolKind as LspSymbolKind,
    TextEdit, Url, WorkspaceEdit,
};
use wolf_query::{
    Completion, CompletionKind, DiagnosticsBatch, DocSymbol, HintKind, InlayHint as QueryHint,
    SemKind, SemToken, SignatureHelpResult, SymbolKind,
};
use wolf_span::{LineIndex, Span};

use crate::positions::{Encoding, offset_to_position};

/// Span → range within one known file's text.
pub fn range_of(src: &[u8], index: &LineIndex, span: Span, enc: Encoding) -> Range {
    Range {
        start: offset_to_position(src, index, span.lo, enc),
        end: offset_to_position(src, index, span.hi, enc),
    }
}

/// A file's `Url`, echoing the client's own string when the document is
/// open (clients compare URIs byte-for-byte — report 09 hygiene list).
pub fn url_for(path: &Path, open_urls: &HashMap<std::path::PathBuf, Url>) -> Option<Url> {
    if let Some(u) = open_urls.get(path) {
        return Some(u.clone());
    }
    Url::from_file_path(path).ok()
}

/// The diagnostics of `batch` whose primary span lies in `path`,
/// converted. Secondary spans become related information (possibly in
/// other files); notes ride as appended message lines so clients that
/// render only `message` still show them.
pub fn diagnostics_for_file(
    batch: &DiagnosticsBatch,
    path: &Path,
    enc: Encoding,
    open_urls: &HashMap<std::path::PathBuf, Url>,
) -> Vec<lsp_types::Diagnostic> {
    let Some(target) = batch.files.iter().find(|f| f.path == path) else {
        return Vec::new();
    };
    let index = LineIndex::new(&target.text);
    batch
        .diagnostics
        .iter()
        .filter(|d| d.primary.span.file == target.file)
        .map(|d| to_lsp_diagnostic(batch, &target.text, &index, d, enc, open_urls))
        .collect()
}

fn to_lsp_diagnostic(
    batch: &DiagnosticsBatch,
    src: &[u8],
    index: &LineIndex,
    d: &wolf_diag::Diagnostic,
    enc: Encoding,
    open_urls: &HashMap<std::path::PathBuf, Url>,
) -> lsp_types::Diagnostic {
    let mut message = d.message.clone();
    if !d.primary.label.is_empty() {
        message.push_str(&format!("\n{}", d.primary.label));
    }
    for note in &d.notes {
        message.push_str(&format!("\nnote: {note}"));
    }
    let related: Vec<DiagnosticRelatedInformation> = d
        .secondary
        .iter()
        .filter_map(|sec| {
            let sf = batch.source(sec.span.file)?;
            let uri = url_for(&sf.path, open_urls)?;
            let idx = LineIndex::new(&sf.text);
            Some(DiagnosticRelatedInformation {
                location: Location {
                    uri,
                    range: range_of(&sf.text, &idx, sec.span, enc),
                },
                message: sec.label.clone(),
            })
        })
        .collect();
    lsp_types::Diagnostic {
        range: range_of(src, index, d.primary.span, enc),
        severity: Some(match d.severity {
            wolf_diag::Severity::Error => DiagnosticSeverity::ERROR,
            wolf_diag::Severity::Warning => DiagnosticSeverity::WARNING,
        }),
        code: Some(NumberOrString::String(d.code.as_str().to_string())),
        code_description: None,
        source: Some("wolf".to_string()),
        message,
        related_information: if related.is_empty() {
            None
        } else {
            Some(related)
        },
        tags: None,
        data: None,
    }
}

/// Machine-applicable fix-its overlapping `range_span` → quickfix code
/// actions, with fully-resolved inline edits (facsimile cannot resolve
/// lazily — report 09 hygiene list).
pub fn code_actions_for(
    batch: &DiagnosticsBatch,
    path: &Path,
    range_span: Span,
    enc: Encoding,
    open_urls: &HashMap<std::path::PathBuf, Url>,
) -> Vec<CodeAction> {
    let Some(target) = batch.files.iter().find(|f| f.path == path) else {
        return Vec::new();
    };
    let index = LineIndex::new(&target.text);
    let mut out = Vec::new();
    for d in &batch.diagnostics {
        if d.primary.span.file != target.file {
            continue;
        }
        // Overlap (inclusive at edges — a cursor *on* the squiggle
        // counts as touching it).
        let s = d.primary.span;
        if s.lo > range_span.hi || s.hi < range_span.lo {
            continue;
        }
        let lsp_diag = to_lsp_diagnostic(batch, &target.text, &index, d, enc, open_urls);
        for sugg in &d.suggestions {
            if sugg.applicability != wolf_diag::Applicability::MachineApplicable {
                continue;
            }
            let mut changes: HashMap<Url, Vec<TextEdit>> = HashMap::new();
            let mut ok = true;
            for (span, replacement) in &sugg.edits {
                let Some(sf) = batch.source(span.file) else {
                    ok = false;
                    break;
                };
                let Some(uri) = url_for(&sf.path, open_urls) else {
                    ok = false;
                    break;
                };
                let idx = LineIndex::new(&sf.text);
                changes.entry(uri).or_default().push(TextEdit {
                    range: range_of(&sf.text, &idx, *span, enc),
                    new_text: replacement.clone(),
                });
            }
            if !ok {
                continue;
            }
            out.push(CodeAction {
                title: sugg.message.clone(),
                kind: Some(CodeActionKind::QUICKFIX),
                diagnostics: Some(vec![lsp_diag.clone()]),
                edit: Some(WorkspaceEdit {
                    changes: Some(changes),
                    document_changes: None,
                    change_annotations: None,
                }),
                command: None,
                is_preferred: Some(true),
                disabled: None,
                data: None,
            });
        }
    }
    out
}

/// One file of a rename: its URI, the text the analysis read, and
/// the (span, replacement) edits ascending.
pub type FileEdit = (Url, std::sync::Arc<Vec<u8>>, Vec<(Span, String)>);

/// A rename's edit set → `WorkspaceEdit` (wolf-lang#210), in the shape the
/// client declared: `documentChanges` (a `TextDocumentEdit` per file,
/// `version: null` — the server tracks no versions) when
/// `document_changes`, the `changes` map otherwise. Files arrive in
/// the query's order (path); edits within a file ascending.
pub fn workspace_edit(files: &[FileEdit], enc: Encoding, document_changes: bool) -> WorkspaceEdit {
    let edits_of = |text: &[u8], edits: &[(Span, String)]| -> Vec<TextEdit> {
        let index = LineIndex::new(text);
        edits
            .iter()
            .map(|(span, new_text)| TextEdit {
                range: range_of(text, &index, *span, enc),
                new_text: new_text.clone(),
            })
            .collect()
    };
    if document_changes {
        let docs = files
            .iter()
            .map(|(uri, text, edits)| lsp_types::TextDocumentEdit {
                text_document: lsp_types::OptionalVersionedTextDocumentIdentifier {
                    uri: uri.clone(),
                    version: None,
                },
                edits: edits_of(text, edits)
                    .into_iter()
                    .map(lsp_types::OneOf::Left)
                    .collect(),
            })
            .collect();
        return WorkspaceEdit {
            changes: None,
            document_changes: Some(lsp_types::DocumentChanges::Edits(docs)),
            change_annotations: None,
        };
    }
    let mut changes: HashMap<Url, Vec<TextEdit>> = HashMap::new();
    for (uri, text, edits) in files {
        changes.insert(uri.clone(), edits_of(text, edits));
    }
    WorkspaceEdit {
        changes: Some(changes),
        document_changes: None,
        change_annotations: None,
    }
}

fn lsp_completion_kind(kind: CompletionKind) -> CompletionItemKind {
    match kind {
        CompletionKind::Keyword => CompletionItemKind::KEYWORD,
        CompletionKind::Function => CompletionItemKind::FUNCTION,
        CompletionKind::Method => CompletionItemKind::METHOD,
        CompletionKind::Variable => CompletionItemKind::VARIABLE,
        CompletionKind::Field => CompletionItemKind::FIELD,
        CompletionKind::Struct => CompletionItemKind::STRUCT,
        CompletionKind::Enum => CompletionItemKind::ENUM,
        CompletionKind::Variant => CompletionItemKind::ENUM_MEMBER,
        CompletionKind::Trait => CompletionItemKind::INTERFACE,
        CompletionKind::TypeAlias => CompletionItemKind::CLASS,
        CompletionKind::Const => CompletionItemKind::CONSTANT,
        CompletionKind::Module => CompletionItemKind::MODULE,
    }
}

/// Completion candidates, converted: `kind` always (editors sort and
/// icon on it), `detail` carrying the signature or typing, doc text
/// as markdown (the same prose hover renders).
pub fn completion_items(items: &[Completion]) -> Vec<CompletionItem> {
    items
        .iter()
        .map(|c| CompletionItem {
            label: c.label.clone(),
            kind: Some(lsp_completion_kind(c.kind)),
            detail: c.detail.clone(),
            documentation: c.doc.as_ref().map(|d| {
                lsp_types::Documentation::MarkupContent(lsp_types::MarkupContent {
                    kind: lsp_types::MarkupKind::Markdown,
                    value: d.clone(),
                })
            }),
            ..CompletionItem::default()
        })
        .collect()
}

fn lsp_symbol_kind(kind: SymbolKind) -> LspSymbolKind {
    match kind {
        SymbolKind::Fn => LspSymbolKind::FUNCTION,
        SymbolKind::Struct => LspSymbolKind::STRUCT,
        SymbolKind::Enum => LspSymbolKind::ENUM,
        SymbolKind::Variant => LspSymbolKind::ENUM_MEMBER,
        SymbolKind::Field => LspSymbolKind::FIELD,
        SymbolKind::Trait => LspSymbolKind::INTERFACE,
        SymbolKind::Impl => LspSymbolKind::OBJECT,
        SymbolKind::TypeAlias => LspSymbolKind::CLASS,
        SymbolKind::Const => LspSymbolKind::CONSTANT,
        SymbolKind::Let | SymbolKind::Var => LspSymbolKind::VARIABLE,
    }
}

/// The outline tree, converted. (`DocumentSymbol` carries a deprecated
/// mandatory field; the allow is scoped to its construction.)
pub fn document_symbols(
    src: &[u8],
    index: &LineIndex,
    syms: &[DocSymbol],
    enc: Encoding,
) -> Vec<DocumentSymbol> {
    syms.iter()
        .map(|s| {
            let children = document_symbols(src, index, &s.children, enc);
            #[allow(deprecated)]
            DocumentSymbol {
                name: s.name.clone(),
                detail: None,
                kind: lsp_symbol_kind(s.kind),
                tags: None,
                deprecated: None,
                range: range_of(src, index, s.full_span, enc),
                selection_range: range_of(src, index, s.name_span, enc),
                children: if children.is_empty() {
                    None
                } else {
                    Some(children)
                },
            }
        })
        .collect()
}

// ------------------------------------------------------------ wolf-lang#221 --
// Signature help, semantic tokens, inlay hints: the annotating rungs.

/// The semantic-token legend this server declares — `SemKind`'s closed
/// set in one fixed order, and two modifiers. Clients index into it;
/// the order is part of the wire contract and must not move.
pub fn semantic_token_legend() -> SemanticTokensLegend {
    SemanticTokensLegend {
        token_types: SEM_TYPES
            .iter()
            .map(|k| SemanticTokenType::new(k.as_str()))
            .collect(),
        token_modifiers: vec![
            SemanticTokenModifier::DECLARATION,
            SemanticTokenModifier::READONLY,
        ],
    }
}

/// `semantic_token_legend()`'s type order.
const SEM_TYPES: [SemKind; 8] = [
    SemKind::Namespace,
    SemKind::Type,
    SemKind::Parameter,
    SemKind::Variable,
    SemKind::Property,
    SemKind::EnumMember,
    SemKind::Function,
    SemKind::Keyword,
];

/// Classified tokens → the protocol's relative-delta integer stream,
/// positions and lengths in the negotiated encoding's units (a token
/// never spans a line: identifiers and keywords do not).
pub fn semantic_tokens(
    src: &[u8],
    index: &LineIndex,
    toks: &[SemToken],
    enc: Encoding,
) -> SemanticTokens {
    let mut data = Vec::with_capacity(toks.len());
    let (mut prev_line, mut prev_start) = (0u32, 0u32);
    for t in toks {
        let start = offset_to_position(src, index, t.span.lo, enc);
        let end = offset_to_position(src, index, t.span.hi, enc);
        if end.line != start.line {
            continue;
        }
        let delta_line = start.line - prev_line;
        let delta_start = if delta_line == 0 {
            start.character - prev_start
        } else {
            start.character
        };
        let token_type = SEM_TYPES.iter().position(|k| *k == t.kind).unwrap_or(0) as u32;
        let mut modifiers = 0u32;
        if t.declaration {
            modifiers |= 1;
        }
        if t.readonly {
            modifiers |= 2;
        }
        data.push(SemanticToken {
            delta_line,
            delta_start,
            length: end.character - start.character,
            token_type,
            token_modifiers_bitset: modifiers,
        });
        prev_line = start.line;
        prev_start = start.character;
    }
    SemanticTokens {
        result_id: None,
        data,
    }
}

/// A signature-help answer → the wire shape. Parameter labels are
/// offsets into the signature label, in UTF-16 units as the protocol
/// counts them; `plaintext` documentation when the client said it
/// reads nothing richer, markdown otherwise.
pub fn signature_help(r: &SignatureHelpResult, markdown: bool) -> SignatureHelp {
    let utf16 = |byte: u32| r.label[..byte as usize].encode_utf16().count() as u32;
    let parameters: Vec<ParameterInformation> = r
        .params
        .iter()
        .map(|&(lo, hi)| ParameterInformation {
            label: ParameterLabel::LabelOffsets([utf16(lo), utf16(hi)]),
            documentation: None,
        })
        .collect();
    let documentation = r.doc.as_ref().map(|d| {
        if markdown {
            Documentation::MarkupContent(MarkupContent {
                kind: MarkupKind::Markdown,
                value: d.clone(),
            })
        } else {
            Documentation::String(d.clone())
        }
    });
    SignatureHelp {
        signatures: vec![SignatureInformation {
            label: r.label.clone(),
            documentation,
            parameters: Some(parameters),
            active_parameter: r.active_parameter,
        }],
        active_signature: Some(0),
        active_parameter: r.active_parameter,
    }
}

/// Inlay hints → the wire shape: a type hint sits after the binder
/// with padding on its left; a parameter-name hint sits before the
/// argument with padding on its right.
pub fn inlay_hints(
    src: &[u8],
    index: &LineIndex,
    hints: &[QueryHint],
    enc: Encoding,
) -> Vec<InlayHint> {
    hints
        .iter()
        .map(|h| {
            let parameter = h.kind == HintKind::Parameter;
            InlayHint {
                position: offset_to_position(src, index, h.offset, enc),
                label: InlayHintLabel::String(h.label.clone()),
                kind: Some(if parameter {
                    InlayHintKind::PARAMETER
                } else {
                    InlayHintKind::TYPE
                }),
                text_edits: None,
                tooltip: None,
                padding_left: Some(!parameter),
                padding_right: Some(parameter),
                data: None,
            }
        })
        .collect()
}
