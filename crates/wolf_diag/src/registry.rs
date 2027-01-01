//! The diagnostic-code registry — the single place a code can be born.
//!
//! Every code the compiler can emit is declared here, one rigid
//! `code!` entry per code:
//!
//! ```text
//! code!(E0101, "one-line summary", r#"extended explanation"#);
//! ```
//!
//! **This format is a hard interface.** `cargo xtask diag-catalog`
//! parses this file *textually* (one entry per code, no computed
//! values, grep-friendly): do not wrap entries in helper macros, build
//! summaries from `concat!`, or declare two codes in one entry. The
//! explanation is mandatory and must be real prose (a test below
//! rejects stubs); it becomes `wolf --explain E####` and the s65 docs
//! pages.
//!
//! [`Code`] has a private field, so the *only* way to obtain one is
//! through the consts this registry emits — a diagnostic cannot be
//! constructed with an unregistered code, by type. Families: `E01xx`
//! lexer, `E000x` spec/01 §9 reservations + `E02xx` parser, `E03xx`
//! name resolution (s12), `E1xxx+` sema and beyond (s13+). Warnings
//! are `W####`. Retiring a code retires its number forever.

/// A registered diagnostic code (e.g. `E0101`). Constructible only by
/// this registry; compare with other codes or with `&str`.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Code(&'static str);

impl Code {
    pub fn as_str(self) -> &'static str {
        self.0
    }
}

impl std::fmt::Display for Code {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0)
    }
}

impl std::fmt::Debug for Code {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0)
    }
}

impl PartialEq<&str> for Code {
    fn eq(&self, other: &&str) -> bool {
        self.0 == *other
    }
}

impl PartialEq<Code> for &str {
    fn eq(&self, other: &Code) -> bool {
        *self == other.0
    }
}

/// One registry row: the code, its one-line summary (headline of
/// `--explain` and the catalog), and the extended explanation.
#[derive(Clone, Copy, Debug)]
pub struct CodeInfo {
    pub code: Code,
    pub summary: &'static str,
    pub explanation: &'static str,
}

/// Look up a code by its text (`wolf --explain E0101`).
pub fn explain(code: &str) -> Option<&'static CodeInfo> {
    REGISTRY.iter().find(|info| info.code.0 == code)
}

macro_rules! registry {
    ( $( code!($name:ident, $summary:literal, $explanation:literal); )+ ) => {
        /// The registered codes, importable as `wolf_diag::codes::E0101`.
        pub mod codes {
            $( pub const $name: super::Code = super::Code(stringify!($name)); )+
        }

        /// Every registered code with its prose, in declaration order.
        pub static REGISTRY: &[CodeInfo] = &[
            $( CodeInfo {
                code: codes::$name,
                summary: $summary,
                explanation: $explanation,
            }, )+
        ];
    };
}

registry! {

// ------------------------------------------------------------------------
// E000x — codes reserved by spec/01 §9 (grammar counter-examples).
// ------------------------------------------------------------------------

code!(E0001, "a statement begins with an operator", r#"
Wolf ends a statement at the end of the line, so a line that begins with
an operator such as `+` or `.` has nothing to attach to: the previous
statement already ended at the newline. Continuations in wolf are
*trailing* — to spread an expression over several lines, end the line
with the operator (or an open `(`/`[`, inside which newlines never
terminate), rather than starting the next line with it. Move the
operator to the end of the previous line and the two lines become one
statement again.
"#);

code!(E0002, "an empty statement (`;` that terminates nothing)", r#"
In wolf, `;` and the end of a line are the same statement terminator,
and a terminator must terminate something. A `;` directly after `{`, or
directly after another terminator, ends an *empty* statement, which the
grammar rejects rather than silently ignoring — a stray `;` is usually
a typo or a leftover from another language. Delete the `;`; use it only
to separate statements written on a single line.
"#);

code!(E0003, "comparison operators do not chain", r#"
`a < b < c` does not mean "b is between a and c" in wolf: comparison
operators are non-associative, so the grammar rejects a comparison whose
operand is itself a comparison instead of silently evaluating
`(a < b) < c` on a boolean, which is never what anyone means. Write the
two comparisons out and join them: `a < b && b < c`.
"#);

code!(E0004, "a float exponent written as member access", r#"
`1.e5` is not a float in wolf: a float literal needs digits on both
sides of the dot, so `1.e5` parses as the member `e5` accessed on the
integer `1` — and integers have no such member. The exponent form you
meant spells the fraction out: `1.0e5`. Write digits after the dot
(`1.0e5`, `2.5e-3`) and the literal lexes as one float token; the
suggested edit does exactly that ([gram.amb.intdot]).
"#);

code!(E0006, "a struct literal cannot sit bare in condition position", r#"
In a condition or scrutinee — after `if`, `while`, `match`, or `for
… in` — a `{` must open the construct's block, so a bare struct literal
like `if x == Point { x: 1 } …` would be ambiguous: is `{ x: 1 }` the
literal or the then-block? Wolf resolves the ambiguity by fiat: the `{`
opens the block, always ([gram.amb.structlit]). To use a struct literal
there, wrap it in parentheses — `if x == (Point { x: 1 }) { … }` — and
the ambiguity disappears.
"#);

code!(E0007, "string interpolations nest deeper than 8 levels", r#"
A string inside an interpolation inside a string can nest, but past 8
levels wolf stops you: nobody can read a 9-deep interpolation, and the
limit exists to keep pathological one-liners out of the language
([gram.lex.str]). Hoist the innermost string expression into a `let`
binding and interpolate the binding instead — each hoist removes a
level. (The lexer has a separate hard safety rail at 32 levels, E0108.)
"#);

code!(E0008, "a reserved keyword used as a name", r#"
All 50 of wolf's keywords are reserved everywhere — a keyword can never
name a function, parameter, field, or binding, and wolf deliberately has
no escape hatch like Rust's `r#` raw identifiers ([gram.inv.kw],
spec/01 §9). Pick a different name; the conventional dodges are a
trailing underscore (`type_`) or a more specific word (`kind`,
`variant`). Member access is the one keyword-transparent position:
`x.take(n)` is fine because `.take` can only be a member name.
"#);

// ------------------------------------------------------------------------
// E01xx — the lexer's family.
// ------------------------------------------------------------------------

code!(E0101, "invalid escape sequence in a string literal", r#"
Inside a plain or multiline string, `\` starts an escape, and wolf
recognizes exactly these: `\n`, `\t`, `\r`, `\0`, `\\`, `\"`, `\xNN`
(two hex digits), and `\u{…}` (one to six hex digits)
([gram.lex.str.escape]). Anything else after a `\` is an error rather
than passing through silently — a typo like `\d` almost always means a
regex or a Windows path ended up in the wrong kind of string. For a
literal backslash write `\\`; for text that should not be escaped at
all, use a raw string `r"…"`, which has no escapes.
"#);

code!(E0102, "unterminated string literal or interpolation", r#"
A plain `"…"` string must close before the end of its line — a newline
inside one is almost always a missing closing quote, so wolf ends the
string there, reports it once, and carries on lexing the next line
cleanly. If you meant the text to span lines, use a multiline `"""`
string, which closes at the next `"""`. The same recovery applies to a
format spec (`{value:…}`) left open at the end of a line, to a string
still open when the file ends, and to a bare `{` in a plain string: `{`
opens an interpolation, so `"hello {world"` is a string whose
interpolation never closes before its line ends — close it with `}`, or
write `{{` for a literal brace (D74 assigns the bare brace here, one
family for everything that fails to close).

`$` escapes nothing: it is an ordinary character, so `${` is a `$`
followed by an interpolation-opening `{`, and a string full of shell or
nginx variables (`"$host${uri}"`) is a string full of interpolations.
The escape for a literal `${` is `${{` — the brace escape, one byte
later than it looks (wolf-lang#134).
"#);

code!(E0103, "a `\"\"\"` delimiter shares its line with text", r#"
A multiline string's delimiters stand alone on their lines, opening and
closing alike (D74: one rule, one code). The content starts on the line
*after* the opening `"""` — the opener must be the last thing on its
line (SE-0168 lineage: the layout is part of the literal), because text
on the opening line has no column to measure the margin against. And
the closing `"""` must be the first thing on its line after whitespace,
because its column *is* the margin stripped from every content line, so
nothing else can share it. Move the text down to the next line, or the
closing delimiter down to its own.
"#);

code!(E0104, "a multiline string line sits left of the margin", r#"
The whitespace before the closing `"""` is the *margin*: every content
line of the multiline string must start with exactly that whitespace,
which wolf strips when it builds the value ([gram.lex.str]). A line
indented less than the margin has bytes the margin would eat, so wolf
asks you to choose: indent the line to at least the margin, or move the
closing `"""` left to the shallowest content line. Blank lines are
exempt. (A closing `"""` that is not alone on its line is the
delimiter rule, E0103.)
"#);

code!(E0105, "margin tabs and spaces do not match the closing `\"\"\"`", r#"
Wolf compares a multiline string's margin byte-for-byte, never by
visual width: a tab in the margin of a content line matches only a tab
in the whitespace before the closing `"""`, and a space only a space.
Mixing them would make the stripped value depend on the reader's tab
width, so it is an error instead. Re-indent the flagged line with the
same tab/space mix as the closing delimiter's line — most editors fix
this with one select-and-reindent.
"#);

code!(E0106, "source bytes are not valid UTF-8", r#"
Wolf source files are UTF-8, nothing else ([gram.lex.source]) — no
latin-1, no UTF-16, no "mostly ASCII with a few stray bytes". The lexer
reports one error per run of invalid bytes and skips them, so the rest
of the file still lexes and later errors stay meaningful. Re-save the
file as UTF-8; if the bytes are intentional binary data, they belong in
a separate file loaded at runtime or a `\x…` escape, not raw in the
source.
"#);

code!(E0107, "a stray character that fits no token", r#"
This character cannot start any wolf token — commonly a `$` or `` ` ``
from another language's syntax, an invisible Unicode character pasted
from a web page, or a byte-order mark anywhere but the very start of
the file (a leading BOM is stripped and tolerated — wolf sources are
BOM-less UTF-8, and an editor that writes one has not made the file
wrong; a BOM in the middle of a file is a stray character, D74).
Delete the character. A related case is a lone `}` inside a string:
`}` closes an interpolation there, so a literal closing brace must be
written `}}` (just as `{{` is a literal `{`). A `~` is C's bitwise
not, and wolf has one under another spelling: the prefix `!` on an
integer flips every bit at the operand's own width ([type.int.not]),
so `~x` is `!x` and `e & ~m` is `e & !m`. The report offers that edit.
"#);

code!(E0108, "string/interpolation nesting exceeds the lexer's 32-level rail", r#"
Strings and interpolations nest through one mode stack, and past 32
levels the lexer refuses to push further — this is a hard safety rail
against pathological or generated input, not a style limit. The
language's *intended* ceiling is 8 levels, enforced with E0007 and its
better advice; input deep enough to reach 32 is almost certainly
machine-generated or malicious. Hoist inner strings into bindings, or
generate simpler code.
"#);

code!(E0109, "unterminated raw or generalized string literal", r##"
A raw string `r"…"` (or a fenced one, `r#"…"#`) closes only at a quote
followed by the same number of `#` as it opened with; if the file ends
first, the fence never matched — check that the closing fence has
exactly as many `#` as the opener. A generalized literal like `re"…"`
must close with `"` before the end of its line, like a plain string;
its body is raw (no escapes), so a `\"` does not extend it — split long
bodies or use a fenced raw string.
"##);

code!(E0110, "a malformed `char` literal", r#"
A `char` literal is exactly one Unicode scalar value in single quotes:
`'a'`, `'é'`, `'\n'`, `'\''`, `'\u{1F43A}'`. The escapes are the string
set plus `\'`. The common misses: an empty `''` (there is no "no
character" char — use an error row or a `str`); more than one scalar
(`'ab'`, or an accented letter typed as base + combining accent — a
`char` is a scalar, not a grapheme; spell it precomposed or keep it in
a `str`); a literal that never closes before the end of the line; and a
`\u{…}` escape naming a value that is not a scalar — the UTF-16
surrogate gap `0xD800..=0xDFFF` and anything above `0x10FFFF` name no
character, and no wolf `char` can hold one (the same domain the
trapping `int as char` cast enforces at run time).
"#);

// ------------------------------------------------------------------------
// E02xx — the parser's family.
// ------------------------------------------------------------------------

code!(E0201, "the parser expected a different token or construct here", r#"
The workhorse parse error: at this position the grammar required
something — a name, a `(`, an expression, a line end — and found
something else. The message names exactly what was expected and the
label spans what was found instead — the whole offending token, so an
editor highlights it (D71; at end of file there is no token, and the
label sits on the end). A machine-applicable fix, where one exists,
carries its own insertion point. The parser then inserts a zero-width
placeholder and continues, so one miss does not cascade into a
screenful. Fix the flagged spot first: later errors in the same region
may be echoes of this one.

A common one: the opening `{` of an `if`, `while`, `for` or `loop` put
on the line after its header. The header's last token ended the line,
so a terminator was inserted there ([gram.lex.newline]), and a `{` that
begins a line begins a block of its own. The brace goes on the
header's line ([gram.fmt.brace]); a header that needs several lines
breaks after an operator (`if a &&` / `b {`). The report offers the
edit that joins the brace to the header.
"#);

code!(E0202, "an opening delimiter is never closed", r#"
A `(`, `[`, `{`, or `#[` was opened and its closing partner never
arrived — the error points at the *opener*, because that is where the
fix goes, with a note at the place the parser gave up looking. Inside
`(` and `[`, newlines do not terminate statements, so one lost `)` can
otherwise swallow every following line; the parser instead stops at the
next declaration keyword and reports the wreck once. If the code below
this error looks fine, trust the opener: count delimiters on the
flagged line.
"#);

code!(E0203, "expected a declaration at the top level", r#"
The top level of a wolf file (and the body of a `trait` or `impl`) is
declarations only: `fn`, `let`, `var`, `const`, `type`, `struct`,
`enum`, `trait`, `impl`, `use`, `import` — every one led by its keyword
([gram.item]). A bare expression or statement up here usually means a
function body's `{` went missing above, or a keyword was mistyped
(`fnn` for `fn` — the message suggests the fix when the typo is close).
A run of stray lines is reported once: fix the first flagged line and
the rest usually follow.
"#);

code!(E0204, "malformed attribute", r#"
An attribute is `#[name]`, optionally dotted (`#[pkg.name]`), with
arguments that are literals or nested attributes: `#[inline]`,
`#[repr(c)]`, `#[deprecated = "use other"]` ([gram.item.attr]).
Anything else inside the `#[…]` — stray operators, unbalanced parens, a
missing name — is malformed. Attributes attach to the declaration that
follows them, so a broken attribute is contained and the declaration
itself still parses.
"#);

code!(E0205, "malformed generic parameter list", r#"
Generic parameters are square-bracketed names with optional bounds:
`fn f[T](…)`, `struct Map[K: Hash + Eq, V] { … }`, and comptime value
parameters as `[N: type]` ([gram.item.fn]). Each parameter starts with
a name — nested brackets, literals, or operators cannot appear in
parameter position. Note that wolf uses `[]` for generics everywhere;
if you wrote `<T>`, the angle brackets parse as comparisons, and this
error (or E0201) is how that surfaces.
"#);

code!(E0206, "expected a type", r#"
Type position — after `:` in a binding or parameter, after `->`, inside
a type argument list — needs a type: a path like `int` or `pkg.Type`,
possibly applied (`List[int]`), or one of the prefixed forms `*T`,
`!T`, `shared T`, `handle T`, `weak T`, `distinct T`, `dyn Trait`,
`fn(…) -> T` ([gram.type]). The token found here cannot begin any of
those. If you deleted a type mid-edit, the `:` or `->` in front of it
is now dangling — remove it or complete the type.

The concurrency keywords are the common near-miss: `proc` and `scope`
start a `spawn proc f(…)` expression and a `scope name { … }` block,
and neither is a type name. The handles they produce ARE types, with
capitalised spellings — `Proc[T]` for a proc handle (T is the value
its `join` collects) and `Scope` for a scope handle — so
`fn watch(p: proc)` is written `fn watch(p: Proc[int])`.
"#);

code!(E0207, "expected a pattern", r#"
Pattern position — after `let`/`var`, after `for`, at the head of a
match or select arm — needs a pattern: a binding name, `_`, a literal,
a tuple `(a, b)`, a payload form `Tag(x)`, an `@` binding, or an
or-pattern joined with `|` ([gram.pat]). The token found here cannot
begin one. In `let` position this often means the binding name was
deleted or a keyword sits where the name should be (that case is E0008
with its own advice).
"#);

code!(E0208, "assignment used as an expression", r#"
Assignment is a *statement* in wolf: `x = y` stores into `x` and
produces no value, so it cannot sit inside a larger expression
([gram.expr.assign]) — `if (x = 5) …` is the classic bug this rule
exists to keep impossible. If you meant to compare, write `==`. If you
really meant to assign first, make it its own statement on the line
above, then use `x`. Chains like `a = b = c` are rejected as one
mistake, reported once.
"#);

code!(E0209, "negative integer literal used as an index", r#"
Wolf indexes count from the front only; there is no Python-style
negative indexing, because a silent `-1` wrapping to "last element" is
a classic off-by-one factory (D25). End-relative positions have their
own operator: `^n` counts from the end, so `s[^1]` is the last element
and `s[1..^1]` trims one from each side. Replace the `-` with `^` —
the suggested edit does exactly that. (If you meant to index with a
negative *computed* value, that is a bounds error at runtime; compute
the offset explicitly instead.)
"#);

code!(E0210, "a moded receiver outside receiver position", r#"
`(mut x)` and `(take x)` are receiver spellings, not expressions: they
exist so a call to a `mut self` or `take self` method names its
exclusive or consuming access at the call site — `(mut p).norm()` —
mirroring the argument modes of `f(mut x)` (X1). Detached from a
method call the mode marks nothing, so the grammar rejects it
anywhere a `.` does not follow the closing parenthesis. Delete the
mode to get a plain parenthesized expression, or complete the method
call the receiver was written for ([gram.expr.primary]).
"#);

code!(E0211, "a file-wide attribute that is not first in its file", r#"
A `#![…]` attribute speaks for the whole file, so it must be the
first thing in the file — before any declaration, above even the
outer `#[…]` attributes of the first item. Only a `#!` interpreter
line on line one may precede it. Anywhere else the marker would be
easy to miss while it silently changed how the file reads, so the
grammar refuses it there. Move it to the top of the file; if you
meant to mark one statement or block, the outer form `#[…]` on that
statement is the scoped spelling ([gram.attr.index]).
"#);

// ------------------------------------------------------------------------
// E03xx — name resolution's family (s12).
// ------------------------------------------------------------------------

code!(E0301, "nothing with this name is in scope", r#"
Wolf could not find anything with this name: it is not a local binding,
a parameter, an item defined in this module (remember: every `.lu` file
in a directory is the *same* module), one of this file's imports, or a
prelude name. Most of the time this is a typo — when a near-miss exists
the message suggests it, and applying the suggested edit fixes the
program. If the name lives in another module, add the import: `use
that_module` at the top of the file, then reach it as
`that_module.name`.

Modules form from directories (D32/D59): every plain `.lu` file joins
its directory's module automatically, and a sibling directory with
plain `.lu` files is importable with `use` — no marker needed. A file
opts *out* of its module by being a standalone entry: a `//! member:
false` header, a `//! check:` + `//! phase:` directive pair, a script
(`#!` line or `pkg { … }` frontmatter), or a `_test.lu` name. When the
name you asked for is defined in such a file, or an imported directory
contains only such files, the message says so — the fix is to remove
the standalone marker from the file that belongs to the module.

A `use std.…` that misses is usually neither a typo nor a module
mistake. The standard library is wolf-std. A release archive carries it
as `std/` beside the `wolf` binary, and that copy is the default std
root; `--std-root <dir>`, the `WOLF_STD` environment variable and a
`std` dependency in `wolf.pkg` each override it. With none of them and
no `std/` beside the binary (a build from source, or a binary moved out
of its archive), `std` is a small built-in stub and almost everything is
absent from it; point wolf at a wolf-std checkout and the real tree
answers — the message says so whenever the stub was the one that
answered.

Names never resolve through types here — a capitalized name used as an
error-row tag (D30) is deferred to the type checker rather than
reported by this pass. The type checker reports it with this same code
when the name is an enum's VARIANT used as a bare value: `Less` under
`enum Ordering { Less, … }` is spelled `Ordering.Less` in value position
([gram.expr.variant]), and the message offers that edit. In a `match`
arm the bare variant name is fine — the scrutinee's type says which
enum.

The type checker also reports this code when such a name stands where no
error row can take a tag ([gram.expr.tagident]): a tag is a value only
as the operand of `return` or the tail of a function that can fail, as a
call argument whose parameter declares a row, or as an annotated `let`.
Anywhere else a capitalized name that nothing declares is simply a name
that is not there — most often a constant the module forgot to declare,
or one that lives in an imported module and is spelled `module.NAME`
(the message offers that edit when an import defines it). At a `return`
or tail of a function that cannot fail, the message also offers the
other reading: if the name was meant as an error, make the function
fallible with `-> !T`.

A module of the package (a sibling directory of `.lu` files, or a
dependency alias) that this file does not import is a miss too; the
message says so and offers `use name`. That holds for the prelude's
provisional stand-ins as well (`acquire`, `release`, `build_config`,
`build_batch`, `worker`, `sleeper`): they resolve everywhere so that the
oldest example programs can define them, and one that nothing defines,
or that names an unimported module, is reported here rather than
declined.
"#);

code!(E0302, "the same name is defined twice in one module", r#"
A directory is one module in wolf: every `.lu` file in it contributes
to a single shared namespace, and each top-level name may be defined
only once across all of them (D32). The second definition is the
flagged one; the other definition's location is shown alongside so you
can pick which to keep. Rename one of them, or delete one — file
boundaries do not create scopes, so moving a definition to a sibling
file changes nothing. If both definitions really are different things,
one of them probably belongs in its own subdirectory, which *is* a new
module — and if the two files are really two separate *programs*
sharing a directory (scratch work, exercises), mark each with
`//! member: false`: a standalone entry is its own compilation root
and never merges with its siblings (D59).

The same rule holds inside one enum or one struct
(`[gram.item.type.names]`): the variants of an enum have distinct
names, and so do a struct's fields, so `enum E { A(int), A(str) }` and
a struct that declares `a` twice are refused at the second declaration,
used or not. A name has to pick out one variant (`E.A`, a bare `A` in an
arm) and one field (`p.a`, `P { a }`). Names compare as spelled: `a`
and `A` are two variants.
"#);

code!(E0303, "modules import each other in a cycle", r#"
Imports between wolf modules must form a DAG — a module cannot depend
on itself through any chain of `use` declarations (D32). The message
draws the whole cycle (`a → b → a`) and points at every `use` that
participates, because the fix is rarely at the flagged line alone.
The standard cure is to extract the pieces both sides need into a
third module that each of them imports; the cycle disappears and the
shared surface gets a name. Acyclic imports are what make wolf's
module-parallel compilation and interface hashing possible, so there
is no escape hatch.
"#);

code!(E0304, "the item exists but is not visible from here", r#"
The name resolves — the module you imported really does define it —
but the item is private, and private is the default in wolf:
visibility is granted with a keyword, never guessed from a naming
convention. To use the item from another module, its definition needs
`pub` (exported to everyone) or `pub(pkg)` (visible only within this
package); the message names the visibility the access would need.
If the item is deliberately private, the module means to hide it —
look for the `pub` function it exposes instead.
"#);

code!(E0305, "this import is never used", r#"
Nothing in this file mentions the imported name, and an unused import
is a hard error in wolf, not a lint: imports are the bounded, honest
statement of what a file depends on, and dead ones rot fast (D32).
Delete the line — the suggested edit does exactly that, and `wolf fix`
can apply it unattended. Imports are file-scoped, so a name used only
in a *sibling* file must be imported there, not here. There is no
`import _` escape at v1; if you need an import purely for its side
effects, comptime registration (D29) is the sanctioned pattern.

An operator counts as a mention of its trait: `a == b` is `Eq.eq(a, b)`
([type.trait.op]), so `use cmp.Eq` in a file that spells `==` or `!=`
is used, and one that spells neither is not.
"#);

code!(E0306, "an import that collides with another binding", r#"
Each imported name must be new in its file: importing the same name
twice (even from two different paths), importing something that a
module-level definition already claims, or importing the module you
are standing in all report this error. The colliding binding's
location is shown alongside. Drop the redundant import, or give one
side its own name with `use long.path as other_name`. `import c`
headers are exempt from the twice rule — every `import c` feeds the
same `c` namespace, so repeating it with a new header is the normal
form.
"#);

// ------------------------------------------------------------------------
// E04xx — the type checker's family (s13).
// ------------------------------------------------------------------------

code!(E0401, "the types do not match", r#"
The workhorse type error: an expression has one type, and the place it
sits requires another. Wolf tracks *why* the requirement exists — a
return type declared on the function, a parameter of the called
function, a `let` annotation, the other operand of an operator — and
the message points at that origin as well as the mismatch, so you can
decide which side is wrong. When an `if` or `match` is used as a value
and its branches disagree, neither branch is reported as "expected":
both are shown, because the fix may belong to either. For large types
the message names only the differing parts (a structural diff) instead
of making you eyeball two long renderings. Note that wolf never
converts numbers implicitly — `int` and `i64` are simply different
types, and the fix is an explicit `as` conversion. A function body is
one of these positions: its tail — the trailing expression, or `()`
when the block ends in a statement — is checked against the declared
return type, the ok half of a fallible one (spec/10
`[type.fn.ret]`), so a body under `-> str` or `-> !int` that ends in
a `while` or a `print` is reported here, at the tail, with the
declaration named as the origin.
"#);

code!(E0402, "wrong number of arguments in a call", r#"
The function exists and the call is well-formed, but the argument count
does not match the function's parameter list — every wolf parameter is
required (there are no optional or variadic parameters at v1), so a
call must pass exactly as many arguments as the signature declares.
The message shows where the function is defined so you can compare the
lists side by side. Passing too many arguments often means an argument
was meant for a different call; passing too few often means a value
was dropped while refactoring. Check the order too: a swapped argument
pair usually surfaces as a type mismatch on the *next* argument.
"#);

code!(E0403, "no such field", r#"
Member access resolved the value's type, but that type has no field
with this name. When a near-miss exists ("did you mean `radius`?") the
message suggests it — most unknown fields are typos. Otherwise the
struct's actual fields are listed, and the struct's definition site is
shown so you can check which version of the type you are holding.
Methods are looked up separately from fields: if you meant to *call*
something, the parentheses matter — `p.len` is a field access,
`p.len()` is a method call.
"#);

code!(E0404, "this would be an infinite type", r#"
Unification found a type that would have to contain itself — the
classic case is applying a function to itself (`f(f)`), which needs a
type `t = fn(t) -> …` that expands forever. No finite type satisfies
the constraint, so wolf stops and shows the cycle rather than looping.
This almost always signals a confusion one level up: a closure passed
where its *result* was meant, or a recursion through values where a
named recursive *type* was intended. Introduce a named type or an
explicit annotation at the point where the cycle closes.

A named type is infinite in the same way when it contains itself by
value (`[type.rec]`): a struct's fields, an enum's payloads and a
tuple's elements are laid out inline, so `enum L { Nil, Cons(int, L) }`
would have no finite size. A named struct or enum may mention itself,
but only through a container that holds its element elsewhere:
`Cons(int, List[L])`, a `Map[K, L]`, or a `handle L` into a pool. The
error is reported once per cycle, where the type is declared, used or
not, with the cycle named in full.
"#);

code!(E0405, "the type here cannot be inferred", r#"
Nothing in the body pins this type down. Wolf infers freely *inside*
function bodies, but the information must come from somewhere: literal
types default by rule (`i32` for integers, `f64` for floats), closure
parameters take their types from the context the closure is checked
against, and everything else must flow from a use. A closure bound to
a plain `let` and never given context is the common case — annotate
its parameters (`fn(x: int) …`) or pass it directly to the call that
gives it a type. This is deliberately an error, not a guess: an
arbitrary default here would change meaning silently (D27).
"#);

code!(E0406, "this is not a function, so it cannot be called", r#"
Call syntax `value(args)` applies only to functions and closures, and
the thing being called here is neither — commonly a struct name (wolf
constructs structs with braces: `Point { x: 1, y: 2 }`, not
`Point(1, 2)`), a value that lost its function type to a shadowing
binding, or a field that holds data rather than a closure. The message
names the type the callee actually has. If you expected a method, note
that methods resolve through the receiver's type, not this path — and
a field holding a closure *is* callable as `x.field(…)`.
"#);

code!(E0407, "an item is missing its type annotation", r#"
Items — functions, `const`s, module-level `let`/`var` bindings —
declare their full signatures in wolf; inference happens only *inside*
function bodies (D27). This is the separate-compilation firewall: a
module's interface must be readable from its signatures alone, so an
item's type may never depend on running inference over its body
(SE-0244 calls the alternative "a mistake"). The compiler may well
know the type — when the initializer makes it obvious, the suggested
fix states it — but you still write it down: the annotation is what
your callers, incremental rebuilds, and future readers depend on.
"#);

code!(E0408, "struct literal fields do not match the struct", r#"
A struct literal must initialize every field of the struct exactly
once — wolf has no field defaults and no partial construction, so a
missing field is an error here at the literal, and a repeated field is
an error on the second write. The message lists what is missing (or
flags the duplicate) and points at the struct's definition. If many
call sites want a "default" shape, the wolf pattern is an ordinary
function that builds one (`fn default_config() -> Config { … }`) —
explicit, checkable, and versioned with the type.
"#);

code!(E0409, "the operator does not work on this type", r#"
Each operator family in wolf works on a fixed family of types:
arithmetic (`+ - * / %`) on numbers, ordering (`< <= > >= <=>`) on
numbers and on `str` (byte-lexicographic — lupin's byte order, no
collation), logic (`&& || !`) on `bool` exactly, bitwise and shifts on
integer types. `+` and `+=` also join a `str` with a `str` or a
`char` (D62): `s + u` is exactly `"{s}{u}"` and `s + c` is `"{s}{c}"`
— a `char` is text, appended as its scalar's UTF-8 bytes — a fresh
`str` per application, interpolation's cost, so `std.strbuf` stays
the builder for heavy loops. This operand is outside the operator's
family. Two classics: wolf has no truthiness, so `if x` on a number
must be written as a comparison (`x != 0`); and `+` never mixes `str`
with a number — an `int` has more than one rendering, so the
conversion is spelled inside an interpolation hole (`t += "{count}"`),
which formats any primitive and never surprises you with a numeric
`+` overload. An error union is outside every family: a `!T` is two
values, never one, and no operator reads it (spec/10
`[type.row.operand]`) — handle the row first, with `?`, `else`, or a
`match`, and operate on the `T`. A member read (`r.len`, `r.field`)
and a method call (`r.f(…)`) on a `!T` are the same refusal: a call
that answers `str ! {none}` has not given you a `str` yet, so write
`r?.len` or `(r else "").len`. Operators on user types come from
traits, and need the trait in scope.
"#);

code!(E0410, "a `let` binding cannot be assigned again", r#"
`let` names a value once: the binding is immutable for its whole scope
(spec/01 `[gram.item.let]` — "`let` immutable, `var` mutable"), and
that covers plain assignment and every compound form (`=`, `+=`, `-=`,
…). A binding you intend to update is declared with `var` instead —
the fix-it offers exactly that edit. When the second value is really a
*new* thing rather than an update to the old one, the wolf idiom is
shadowing: a second `let x = …` introduces a fresh binding under the
same name without mutating the first. A function parameter is not a
`let` binding: its mutability is governed by modes (`mut`, `take`), not
by this rule.

A name a pattern binds outside `let` and `var` (a `match` arm, a `for`
header, an `else |…|` handler, a `select` receive) binds as `let` does
(`[gram.pat.let]`), and assigning it, or a field of it, is this error
too. The binding holds its own value, never a place in what was matched,
so the write could not have reached the scrutinee anyway. Shadow it with
a `var` at the start of the body (`var x = x`) and update that.

A `match` arm whose bare name tests a case of the scrutinee's type (a
payload-less variant, or a tag of its error row) binds nothing
(`[gram.pat.nullary.scope]`), so inside that arm the name is still the
`let` outside the `match`: under `let Done`, `Done => { Done = 9 }` is
this error at the assignment, and the fix is the same `var`.
"#);

code!(E0411, "`str` has no character indexing", r#"
Strings in wolf are UTF-8 byte slices, and byte offsets are the one
honest currency (D25): `s.len` counts bytes, `find` returns byte
offsets, and slicing (`s[a..b]`) takes byte offsets — checked, so an
out-of-range offset or one that splits a multi-byte code point is a
deterministic `bounds` fault, never UB and never a garbled character.
What does not exist is `s[i]`: a single index cannot honestly name "a
character" (code point? byte? grapheme?), so wolf refuses to guess.
Reach for the operation you mean: a byte slice `s[i..j]` (or the
recoverable `s.get(i..j)`), the byte view `s.bytes()`, or the search
methods that hand back offsets. The end-relative forms are slices too:
`s[^n..]` keeps the last `n` bytes, `s[..^n]` drops them — a single
`s[^1]` is still character indexing and refuses the same way (negative
indices are caught earlier still, as E0209 with a `^n` fix-it).
"#);

code!(E0412, "this format spec is malformed", r#"
A format spec (`"{x:spec}"`, D26) is a closed mini-language —
`[[fill]align][+][0][width][.precision][type]` with alignment `<`/`^`/`>`
and type one of `b o x X e E f` (`[type.interp.spec]`, #28) — and every
spec is known at compile time, so a spec the grammar cannot read is an
error here, at the literal, never a surprise at run time. The common
shapes: a stray character the grammar has no place for; `.` with no
precision digits after it; `0` combined with an explicit fill or
alignment (`{n:0>8}` zero-pads OR right-aligns — the spec must pick
one, the compiler never picks silently); a multi-byte fill (width
counts bytes, D25, so the fill must be a single byte); a width or
precision beyond the 65535 cap. Note `{n:08}` is well-formed: the `0`
is the zero-pad flag and `8` the width — zero-padding goes after the
sign, so `{-42:06}` renders `-00042`.
"#);

code!(E0413, "the format spec does not fit this value's type", r#"
Format specs are typed (D26): each field of the spec mini-language
means something for specific hole types, and a field applied to a type
it cannot describe is a compile error at the interpolation — never a
silently ignored spec (the wolf-lang#10 rule) and never a runtime
failure, because every spec is comptime-known. The rules: `+` prints a
sign on numbers only; `0` zero-pads a number's digits; `.precision` is
digits-after-the-point on a float and a maximum byte length on a `str`
(never splitting a code point) — it means nothing on an integer or
bool; base types `b`/`o`/`x`/`X` render integers; float notations
`e`/`E`/`f` render floats. Fill, alignment, and width apply to every
formattable type. Reach for the conversion first when the intent is
"this number as hex, padded": `{n:>8x}` works because both fields fit
an integer.
"#);

code!(E0414, "this is not a signature `main` can have", r#"
The root module's `main` is the entry the process calls, so its
signature is a whole-program contract, ruled at the declaration
(wolf-lang#106) rather than discovered at some backend's
code-generation shim. Three constraints: `main` takes no parameters
(the process hands it none — argument access is a library surface,
not a parameter list); `main` is never generic (nothing exists to
choose its type arguments); and `main` returns a type the process can
be handed an exit status from — `()` (the process exits 0), `int`
(the value is the exit status), or an error union over either
(`!int`, `!()`, or an explicit row such as `int ! {none}`): the ok
value exits as above, an error value prints `error: <tag>` and exits
1 (D30's documented process behavior). A `main` returning anything
else — `str`, `bool`, a struct — used to run on the checked rung with
the value silently dropped and refuse at the native rung, a lane
divergence with an invented semantics on one side. Which NUMBER each
verdict class exits with process-wide is a separate, still-open spec
question (#32); this code rules only the shapes.
"#);

code!(E0415, "the integer literal does not fit its type", r#"
An integer literal takes its type from the context it is written into
— an annotation, a parameter, the other side of an operator — and a
literal no context decides defaults to `i32` at the end of the body
(`[type.numlit.default]`). This code reports a literal whose VALUE
cannot be represented in the type that was decided: `let a: i16 =
40000`, or a bare `let a = 9223372036854775807` whose default `i32`
holds nothing near it. The value is known exactly and the type is
final, so the program can never mean what it says; the fix is a wider
annotation (`let a: i64 = …`). An unannotated binding's literal
takes `i32` whatever a later use decides for the binding
(`[type.numlit.value]`), and so does the value of a term made only of
literals: `let hour = 3600 * 1000000000` is this error at the term
even when `hour` is later used as an `int`. A `wrapping[…]` type wraps its
ARITHMETIC, not its literals — an overflowing literal is this same
error there. A literal PATTERN is a literal too, and its context is
the scrutinee (`[gram.pat.lit]`): `match v { 300 => … }` with `v: u8`
is this error at the `300`, as `v == 300` is, and so is a range end
the type cannot hold (`0..256` over a `u8`; every `u8` is `0..=255`).
Such an arm could never match, and wrapping it into the type's width
would make it test a different number. The one negative allowance is
the direct `-<literal>` spelling of an expression, which is checked as
the negated value (a pattern has no sign) — `-2147483648` fits
`i32` even though `2147483648` alone does not. Before this code, the
unfitting constant sailed into lowering and died as a verifier ICE
(`[const-range]`, wolf-lang#151) — an abort where a diagnostic was
owed.
"#);

code!(E0416, "a `str` cannot be assigned through an index or slice", r#"
A `str` never changes after it is built (spec/02 `[mem.str.imm]`):
every operation reads its bytes, and the ones that hand back a `str`
hand back a view of the same storage (`[mem.str.view]`) or a fresh
string. So `s[a..b]` on the left of an `=` names nothing that can be
written — a slice is a view, not a place — and neither does `s[i]`,
which is not even a read (E0411). This is a rule of the language, not
a gap in the compiler: it will not compile later, in another profile,
or on another lane. Build the new text and assign it to the binding
instead: slice the pieces out and interpolate them
(`s = "{head}{bit}{tail}"`), join them with `+`
(`s = head + bit + tail` — `+` on two `str`s is exactly that
interpolation, D62), or reach for `std.strbuf` when the loop is hot,
since each `+` builds a fresh `str` (`[type.str.concat.cost]`). The
binding must be a `var` for any of those to land (E0410 otherwise).
"#);
code!(E0417, "a `Map` entry cannot be updated in place through its index", r#"
Reading `m[k]` asks a `Map` whether `k` is bound, and the answer is a
row: `m[k]` is `V ! {none}` (spec/02 `[mem.map.absent]`), never a
place holding a `V`. So `m[k] += v` (and every other `op=` spelling)
has nothing to read-modify-write: the key may be absent, and an absent
key has no value to add to. This is the rule of the language, not a
gap in the compiler — E0416's sibling: the `str` index is not a place
because a `str` never changes, the `Map` index is not a place because
the entry may not exist. Spell the two halves: read with the default
and write the sum, `m[k] = (m[k] else 0) + v`; or count with std's
named operation, `map.tally(mut m, k)`, which is exactly that
statement for the `int`-valued map the wordcount idiom needs
(`use std.map`). A plain `m[k] = v` stays legal on any key: it inserts
when `k` is absent and replaces when it is bound.
"#);
code!(E0418, "this type cannot be a `Map` key", r#"
A `Map[K, V]` admits exactly four key types this edition — `str`,
`int`, `char` and `bool` (spec/10 `[type.map.key]`): the types whose
equality the language itself defines, so that `m[k]` can ask "is this
key bound?" without any user code deciding what "the same key" means.
A struct, an enum or a tuple has no equality of its own until derived
equality lands (`[K: Eq]` on a user type waits on that ruling), and a
`List`, a `Map` or a float has none the language will ever spell for
a key (a float's `nan != nan` would make a key that can never be
found again). Key the map by one of the four — an `id: int` field, a
`name: str` — or by a `str` built from the struct's fields.
"#);

code!(E0419, "an empty list literal has no element type here", r#"
`[]` is a `List[T]` with nothing in it to say what `T` is, and wolf
never decides a type from a later use (`[type.list.lit.empty]`):
inference reads down from what is already known, so a binding whose
only clue arrives three statements later is a binding whose type the
reader cannot see either. Every other position already supplies the
answer — a call argument takes the parameter's type, a field
initializer the field's, a function tail the declared return's, an
annotated `let` the annotation's — so this code means the literal is
in the one position that supplies nothing: a bare `let`/`var` with no
annotation. Write the annotation the message spells out
(`let xs: List[int] = []`), or write the elements, which say the type
by themselves (`let xs = [1, 2, 3]`).
"#);

// ------------------------------------------------------------------------
// E05xx — traits, checked generics, and coherence (s14).
// ------------------------------------------------------------------------

code!(E0501, "the generic body uses something its bounds do not provide", r#"
The golden rule of wolf generics: a generic body is checked once,
against its declared bounds, and everything the body does with a type
parameter must be provable from those bounds alone — a call site can
then never fail inside the callee (D28). This body uses a capability —
a trait method, an associated type or constant, an operator, `==`, a
call — that no bound on the parameter provides. When a specific trait
would supply it, the message says which bound to add and where; apply
that edit and the body is provable again. Capabilities with no trait
behind them yet (arithmetic and comparison operators arrive with the
operator traits) cannot be granted by any bound today — for those,
take a concrete type instead of a generic parameter. The error always
lands here, at the definition, never as a backtrace out of some
instantiation.
"#);

code!(E0502, "a type argument does not satisfy the generic's bound", r#"
The generic function is fine — its body was proven against its bounds
at its definition — but this call instantiates it with a type that
does not satisfy one of those bounds: no impl of the named trait
exists for the argument type. The fix is at the call, never inside the
callee: pass a type that implements the trait, or write the missing
`impl Trait for Type` in the trait's module or the type's module
(coherence allows exactly those two homes). If the type is foreign and
the trait is foreign, the sanctioned escape is an adapter: declare
`type Local = distinct Foreign` and implement the trait for the
adapter — same layout, free casts, its own impl set.
"#);

code!(E0503, "this bound is not a trait", r#"
Only traits can appear as bounds (`T: Show`) — the name written here
resolves to something else: a struct, an enum, a type alias, a
function, or a module. A bound is a promise about capabilities, and
only traits define capability sets, so wolf rejects the bound rather
than guessing what constraint you meant. Check the spelling first (a
struct and the trait it implements often share a stem). This error
also fires when a bound or `dyn` names a trait that declares its own
input parameters: applying trait arguments inside a bound has no
surface syntax yet, so such traits cannot be used as bounds today —
use a trait without input parameters, or dispatch through qualified
calls instead. It fires, too, at a trait alias whose expansion reaches
itself (`trait A = B` with `trait B = A`, `[type.trait.op.alias]`):
the cycle is reported once, at the alias that closes it — name traits
with members instead.
"#);

code!(E0504, "an impl must live with its trait or with its type", r#"
Wolf's coherence rule keeps every `impl Trait for Type` findable and
unique: the impl must be written in the module that defines the trait
or in the module that defines the self type — nowhere else (the
"simple orphan rule", D28). An impl in a third module could collide
invisibly with someone else's, and which one wins would depend on who
happens to be compiled together; wolf refuses instead. Move the impl
into the trait's module or the type's module. When both are foreign —
you own neither the trait nor the type — declare an adapter in your
own module: `type Mine = distinct Theirs` has the same layout, casts
freely to and from its base, starts with an empty impl set, and you
may implement anything for it.
"#);

code!(E0505, "an impl header parameter is not covered by the impl", r#"
Every generic parameter of an impl must appear in the impl's subject —
inside the self type or the trait's arguments. A parameter that
appears nowhere (`impl[T] Show for Point`) is *uncovered*: no use of
the impl could ever determine what `T` is, so the impl could apply
infinitely many ways or none. Rust threads this needle with a covering
rule; wolf v1 simply disallows uncovered parameters outright — simpler
and more honest (D28). Delete the unused parameter, or make the impl
subject actually mention it.
"#);

code!(E0506, "two impls of the same trait overlap", r#"
Global coherence means one trait has at most one impl for any given
type — the program's behavior can never depend on which impl a
particular call happened to see. These two impl headers can describe
the same type (wolf checks by trial unification, so a blanket
`impl[T] Show for T` overlaps a specific `impl Show for Point` exactly
like two duplicates would), and wolf has no specialization: there is
no rule that could pick a winner, deliberately (D28 — locked). Delete
one impl, or narrow the blanket so the two sets of types are disjoint.
Overlap is judged on headers alone; bounds on the impls do not
disambiguate them.
"#);

code!(E0507, "the impl does not match the trait it implements", r#"
An `impl Trait for Type` must supply exactly what the trait declares:
every required method with the same signature (after substituting the
implementing type for `Self`), every associated type bound to a
concrete type, and every associated constant at its declared type.
This impl is missing a member, binds one at the wrong signature, or
defines a member the trait never declared — extra members do not
become part of the trait, because callers dispatch through the trait's
declaration, not through any particular impl. The message names the
member and shows the trait's declaration; make the impl agree with it.
An `impl` of a trait ALIAS is this error too (`impl Num for P` over
`trait Num = Add + Sub`, `[type.trait.op.alias]`): an alias lists the
traits a bound means and is never implemented itself — implement each
trait it lists, and the type satisfies the alias.
"#);

code!(E0508, "the trait cannot be a `dyn` object: a generic method", r#"
A `dyn Trait` value carries a witness table — one function pointer per
method, fixed when the table is built. A generic method would need one
entry per instantiation, a set that is not known until every caller is
seen, so no finite table can represent it (the RFC 0255 model). The
message names the offending method. Either drop the method's generic
parameters (take a concrete type, or `dyn` of another trait, as the
parameter), split the trait so the dynamic part is generic-free, or
keep this trait static-only — generics over `T: Trait` have no such
restriction and are wolf's default dispatch.
"#);

code!(E0509, "the trait cannot be a `dyn` object: an unconstrained associated type or input escapes", r#"
This trait's methods mention an associated type (or the trait declares
input parameters), and a `dyn Trait` object erases exactly the
information that would pin those down: two objects behind the same
`dyn Trait` may answer `Self.Item` with two different types, so a
method signature that exposes it has no single ABI to dispatch
through. Wolf has no surface syntax yet for constraining an associated
type at a `dyn` spelling, so any escape makes the trait dyn-unsafe.
Keep the associated type out of the dynamic methods' signatures, split
the trait, or use static generics (`T: Trait`), where associated types
work fully.
"#);

code!(E0510, "the trait cannot be a `dyn` object: `Self` outside receiver position", r#"
Behind `dyn Trait`, the concrete type is erased — only the object
itself knows what it is. A method that takes another `Self` as an
ordinary parameter or returns `Self` by value would require the caller
to name the erased type, which is exactly what `dyn` gave up (the RFC
0255 self-position rule; the receiver itself is fine, because the
object supplies it). The message names the method. Replace the loose
`Self` with a concrete type or another `dyn Trait`, or keep this trait
to static generics, where `Self` is a known rigid type and all of this
checks.
"#);

code!(E0511, "a generic parameter cannot take type arguments", r#"
Wolf generics are rank-1 over *types*, not over type constructors:
a parameter `T` stands for one complete type, so applying it —
`T[int]` — asks for higher-kinded polymorphism, which wolf does not
have and v1 deliberately excludes (D28: the ceilings are spec'd, not
discovered). The checking cost of higher kinds is a proof search wolf
refuses to run; "the executed steps are in the source." Take the
applied type as its own parameter instead: where you wanted
`T[int]`, accept `U` and let the caller pass `List[int]` whole.
"#);

code!(E0512, "associated types cannot have their own generic parameters", r#"
An associated type inside a trait is an *output*: each impl binds it
to one concrete type. Giving it generic parameters of its own (`type
Item[X]`) would make it a generic associated type — a family of
outputs indexed by types — which wolf v1 deliberately does not have
(D28: no GATs; the ceilings are stated up front, Roc-style, rather
than discovered at the bottom of an error). Restate the trait so the
parameter lives on the trait itself or on the method that needs it;
both of those are plain rank-1 generics and check today.
"#);

code!(E0513, "associated-type bindings form a cycle", r#"
The associated types of this impl are defined in terms of each other —
following the bindings (`type A = Self.B`, `type B = Self.A`) never
reaches a concrete type. Wolf normalizes associated types by textual
rewriting to a fixed point, which is deterministic and always
terminates precisely because cyclic rule sets are rejected here
instead of being chased forever (Carbon's rewrite-constraint model,
D28). Bind at least one of the associated types in the cycle to a
concrete type and let the others build on it.
"#);

code!(E0514, "the operator trait's method does not have the operator's shape", r#"
An operator on a type parameter or a user type dispatches through a
trait named in the operator table (`[type.trait.op]`): `+` is
`Add.add`, `-` is `Sub.sub` (prefix `-` is `Neg.neg`), `*` `/` `%` are
`Mul.mul` `Div.div` `Rem.rem`, `==` and `!=` are `Eq.eq`, and the
ordering family is `Ord.cmp`. The trait the operator found — by that
name in the parameter's bounds, or in scope at a user type — either has
no method of the table's name or declares it with another shape. The
operator traits are homogeneous this edition: `fn add(self, other:
Self) -> Self`, `fn neg(self) -> Self`, `fn eq(self, other: Self) ->
bool`, `fn cmp(self, other: Self) -> Ordering` — one type in, the same
type out. Declare the method with that shape (std.ops and std.cmp
declare the eight this way), or give the trait another name if it is
not meant to be the operator's; a heterogeneous operator (`Money *
int`) waits on a stated need.
"#);

code!(E0515, "one type gets the same method twice", r#"
Two `impl` blocks define a function of one name, and some type fits both
(or one block defines it twice). A call on that type could mean either
body, and wolf picks none: the order of the blocks means nothing, and the
narrower block does not win. `impl[T] Box[T]` and `impl Box[bool]` meet
at `Box[bool]`. Bounds on the blocks do not keep them apart. Give one of
the functions another name, or narrow the generic block so that no type
fits both. Two blocks for different types, as `impl Box[Meters]` and
`impl Box[Feet]`, may both define the method (`[type.method.once]`).
"#);

// ------------------------------------------------------------------------
// E06xx — error rows, `?`, `else`, `errdefer` (s15, D30).
// ------------------------------------------------------------------------

code!(E0601, "the error row is not well-formed", r#"
An error row is a *set* of payload-carrying tags, so each tag may appear
exactly once — `{Io(str), Io}` is rejected on the second `Io`, not
silently merged, because two entries for one tag would disagree about
its payload. The same rule keeps a row to at most one row variable (the
entry naming a generic parameter, the row's polymorphic tail): a row
extends exactly one tail. Delete the duplicate entry, or if the two
entries really are different failures, give them different tag names —
tags are structural, so any name you have not used yet is free. An
error-set alias named in a row carries no payload (`{IoErrors(int)}`,
`[type.err.alias.union]`): the alias already names what its tags
carry, so name the tag with the payload instead.

Only the entries a row spells itself are held to this
(`[gram.type.row.dup]`). A tag an error-set alias brings is not one of
them: `{A, x}` with `error A = {x}` is one `x` whichever order the
entries stand in, and a payload that disagrees is E0609, not this
error. `{A, x, x}` is still refused, at the second `x` the row spells.
"#);

code!(E0602, "the error row does not include this tag", r#"
An error can only flow where the receiving row expects it. This
failure carries a tag — raised directly, or propagated by `?` from a
callee's row — that the target row does not include. Rows compose by
union and widen automatically toward *larger* rows, so the fix is
almost always to extend the narrower row: the suggested edit adds the
missing tags to the signature. There is no `From`-style conversion in
`?` (deliberately — conversion in the operator makes inference
unsolvable); if you meant to *collapse* several failure kinds into one,
do it explicitly: handle the error (`else |err| …`) and raise your own
tag. Functions with an inferred row (`-> !T`, private only) never hit
this error — their rows grow to fit their bodies.
"#);

code!(E0603, "`?` needs a fallible operand", r#"
The `?` operator propagates the error of a `!T` value and unwraps its
ok half — but the expression it is applied to here cannot fail: its
type has no error row. A `?` on an infallible value would do nothing,
and wolf rejects dead operators rather than ignoring them, since a
stray `?` usually means the call you expected to be fallible is not
(check the callee's signature), or the value was already unwrapped by
an earlier `?` or `else`. Delete the `?`, or apply it to the fallible
call itself.
"#);

code!(E0604, "an error cannot leave a function with no error row", r#"
This function's signature has no error row — it promises to always
return normally — but the body raises or propagates an error (`?`, or
an error-tag return). Errors are values that travel in the declared
row, never an invisible side channel, so the signature must admit the
failure. Make the function fallible: write `-> !T` (private functions
infer their row from the body) or state the row explicitly with
`-> T ! {Tag, …}`; or handle the error here instead — `else` with a
default, or `else |err| …` — so nothing needs to escape. A bare tag
counts as an error-tag return when the function spells it in some row
(a `let` annotation, a parameter's type) but its own signature has none.
A `select` that can block and has no `timeout(…)` arm counts too: a
cancellation that reaches it leaves the `select` as the `cancelled` error
value of the function, as `?` would from a receive, so give the `select`
a timeout arm (a cancellation runs it) or give the function a row that
admits `cancelled`.
"#);

code!(E0605, "an exported function must state its error row", r#"
Inferred rows (`-> !T`) are legal for module-private functions only:
the compiler seals the row from the body, and no one outside the
module ever depends on it. An exported (`pub`/`pub(pkg)`) signature is
a contract other modules rebuild against, so its failure set must be
stated in the interface, not derived from a body that can drift —
Zig's inferred error sets show how an inferred public surface breaks
recursion, function pointers, and target independence. The message
names the sealed row the body implies; the suggested edit writes
exactly that row into the signature (or drops the `!` when the body
cannot fail at all).
"#);

code!(E0606, "the payloads of a shared error tag do not match", r#"
Two rows share a tag name, but disagree about what the tag carries —
`NotFound(Path)` cannot propagate into a row expecting `NotFound(str)`,
and a raise of `Bad(int, int)` does not fit a row declaring `Bad(int)`.
Tag names are structural, so the same name in two signatures is *the
same tag*, and its payload types must agree everywhere it appears
(propagation re-tags by injection — a bit-level move, never a
conversion). Align the payload types across the signatures, or give
the two failures different tag names if they are genuinely different
shapes.
"#);

code!(E0607, "`errdefer` only runs in a function that can fail", r#"
`errdefer` schedules cleanup for the *error path*: it runs only when
the function exits by returning an error, interleaved with `defer` in
reverse declaration order. In a function with no error row there is no
error path, so this `errdefer` could never run — wolf rejects dead
cleanup rather than silently keeping it. Use plain `defer` if the
cleanup should run on every exit; keep `errdefer` and make the
function fallible (`-> !T` or an explicit row) if this function really
can fail.
"#);

code!(E0608, "`else` defaulting needs a fallible operand", r#"
Postfix `else` is the defaulting operator: it takes a `!T` value and
either substitutes the fallback or hands the error to a `|err|`
handler. The expression to its left cannot fail, so there is nothing
to default — the `else` would never fire. This usually means the
fallible call was already unwrapped (an earlier `?` or `else`), or the
callee is not actually fallible. Delete the `else`, or attach it to
the fallible expression itself. (An `else` completing an `if` is a
different construct — this message is about `expr else fallback`.)
"#);

code!(E0609, "the layers of a nested error row give one tag two payloads", r#"
A nested error row flattens: `T ! {a} ! {b}` means `T ! {a ∪ b}` — one
union, tags merged ([gram.type.row.flatten]). Tag names are structural,
so the same name in two layers is the *same tag*, and a tag carries one
payload shape; two layers declaring `Fail(int)` and `Fail(str)` cannot
collapse into one row without deciding which `Fail` survives, and wolf
refuses to decide silently. When the two failures really are different
things, give them different tag names. When the layering itself is the
point — an outer wrapper whose `Fail` must stay distinguishable from
the inner one — say so nominally: wrap one payload in its own type
(`type FailWrapped = distinct str`) and carry `Fail(FailWrapped)`; a
nominal wrapper is what layering honestly is.

An error-set alias named in a row is one more layer
(`[type.err.alias.union]`), in any order: `{A, Bad(str)}` with
`error A = {Bad(int)}` is this error at the row's own spelling
`Bad(str)`, as `{Bad(str), A}` is, and two aliases whose `Bad` payloads
disagree are this error at the later alias entry.
"#);

code!(E0610, "error-set aliases form a cycle", r#"
An error-set alias is a spelling for a set of tags
(`[type.err.alias]`), so the set has to be writable without the alias:
`error A = {B}` where `error B = {A}` names nothing, because neither
expansion ever reaches a tag. The cycle is reported once, at the alias
that closes it, and the loop is named in full so the link to break is
visible — the sibling of E0503 for trait aliases and of E0513 for
associated-type bindings. An alias may name an alias to any depth that
terminates; only a loop is refused. Break it by spelling the tags in
one of the members, or by giving the shared tags their own alias that
both name.

The alias is checked where it is declared, whether or not any row names
it (`[type.err.alias.cycle]`): an unused `error E = {E}` is refused too,
so a library cannot ship an alias that fails only in its users' builds.
The aliases are checked in declaration order, and the loop is reported
where it closes: `A` inside `B`'s row, when `A` comes first.
"#);

code!(E0611, "`?` inside a `defer` or `errdefer` has nowhere to send its error", r#"
A deferred expression runs while the function is already leaving: its
result is formed, and the `defer`/`errdefer` chain is running on the
way out of the scope. A `?` fires by leaving the function with an
error, and there is no second exit to take — replacing the result
already on its way out would lose it, and dropping the `?`'s error
would hide it — so wolf refuses the shape rather than choose silently
(`[type.row.defer]`). Handle the fallible call's row inside the
deferred expression with `else` (`defer close(f) else |e| note(e)`,
`defer print("{read() else "-"}")`), or move the fallible call out of
the `defer` into the body, where its `?` has a function to leave. The
refusal reads the whole deferred expression: a `?` nested in a block, a
binding or a call argument under the `defer` is the same error. A `?`
inside a closure defined under the `defer` is that closure's own
propagation and is not this error.
"#);

// ------------------------------------------------------------------------
// E07xx — comptime / CTFE (s16, D29 + D33). The sandbox family: every
// refusal names its reason, every budget is finite, and the witness
// line for const-generic equality is documented in the diagnostic.
// ------------------------------------------------------------------------

code!(E0701, "comptime code reached for ambient IO", r#"
Comptime evaluation is hermetically sandboxed (D33): no filesystem, no
network, no environment variables, no clock, no randomness, no FFI —
the intrinsics available at compile time are an explicit allowlist,
and nothing ambient is on it. Each refusal names its category and its
reason: confinement (compiling a package must never act on or read
the machine that compiles it — `wolf add` must never mean arbitrary
code runs with your credentials) or determinism (the same program and
target must produce bit-identical comptime results on every host).
Compute the value at runtime instead; file contents belong in
*declared build inputs* through the package manifest, never in an
evaluator capability.
"#);

code!(E0702, "comptime evaluation ran out of fuel", r#"
Every comptime evaluation runs under an instruction budget, so a
runaway computation ends in this report instead of a hung build — the
budget also bounds comptime as an attack surface (D33). The
diagnostic carries the comptime call backtrace, so the loop or
recursion that burned the fuel is visible. If the computation is
genuinely that large, raise the budget at the call site with
`#[budget(fuel = N)]` — budgets have defaults, per-site overrides,
and a hard ceiling; no spelling disables one.
"#);

code!(E0703, "comptime evaluation exceeded its heap budget", r#"
Comptime code allocates values in a compiler-owned arena with a hard
cap, so evaluation can never exhaust the machine compiling the
program (D33). Most overruns are unbounded value growth inside a
loop — each iteration building a strictly larger value. The
diagnostic points at the allocation that crossed the cap with the
comptime backtrace attached. If the computation legitimately needs
more, raise the cap at the call site with `#[budget(heap = N)]`;
like all comptime budgets it has a hard ceiling and cannot be turned
off.
"#);

code!(E0704, "comptime evaluation recursed too deeply", r#"
The comptime evaluator keeps its own explicit call stack, so deep
recursion is a *resource limit* with a report, never a compiler crash
(D33). The default depth accommodates ordinary recursive folds; an
overflow usually means the recursion is missing its base case — the
backtrace shows the repeating frame. If the depth is intentional,
raise it at the call site with `#[budget(depth = N)]`, up to the
hard ceiling; consider an iterative shape instead, which spends fuel
rather than frames.
"#);

code!(E0705, "this value is not comptime-known", r#"
A `comptime fn` runs during compilation, so every argument must be
known at compile time: a literal, a `const`, a type, or the result of
another comptime call. A runtime `let`/`var` local, a runtime global,
or a self-referential `const` cannot cross into comptime position —
the evaluator will not guess at a value the program has not produced
yet. Bind the value with `const`, pass a literal, or move the
computation to runtime if the input genuinely arrives at runtime.

Module state is initialized the same way ([mem.static.3]): every
module-level `const`, `let` and `var` initializer is evaluated at
compile time, so its value is part of the image and no initialization
order exists to observe. An initializer that calls a runtime function,
reads a module `var` (its value changes at run time), or depends on
itself is this error. Compute the value from literals, `const`s,
`let`s and comptime calls, or assign the `var` at the start of the
program, inside `unsafe`.
"#);

code!(E0706, "comptime arithmetic faulted", r#"
Checked arithmetic has exactly one semantics everywhere (X3): an
operation that would trap at runtime — overflow past the declared
width, division or remainder by zero, an out-of-range shift — is a
compile error when it happens at comptime, at the declared widths of
the declared target, never the host's. Intended wraparound is spelled
in the type system as `wrapping[T]`, and wraps identically at
comptime; there is no flag, profile, or mode that changes any of
this. Fix the computation, widen the type, or spell the wraparound.
"#);

code!(E0707, "const-generic equality needs a witness", r#"
Const-expression equality in generic position is decided in three
steps, and the line between them is fixed: (1) closed expressions
fully evaluate and compare by value; (2) linear `+`/`-` arithmetic
over generic parameters compares by ring normalization — `N + 1`
equals `1 + N`, killing the Rust RFC-2000 identity-only wart at a
defined line; (3) anything beyond linear — `*`, `/`, `%`, shifts, bit
operators — is compared only by identical spelling, and differing
spellings require an explicit witness. This error is step 3 firing:
the two forms may well be equal, but the compiler will not run a
decision procedure it cannot bound. Rewrite both sides into the same
`+`/`-` form, or assert the equality where the reader can see it.
"#);

code!(E0708, "layout is unresolved until codegen", r#"
`size_of`, `align_of` and `offset_of` answer at comptime for the types
whose layout a clause fixes: the fixed-width scalars, and every
`#[repr(c)]` struct — plain, `packed` or `align(N)` — whose fields have
such a layout too ([abi.layout.query]). Every other type has the native
layout, which the code generator chooses ([abi.native.layout]) and may
change between versions: a struct without `#[repr(c)]`, a `#[repr(c)]`
struct with such a field, an enum, a tuple, `str`, a container. Asking
for its size, alignment or a field's offset is this error. Mark the
struct `#[repr(c)]` when its layout matters to the program — that is
the promise the queries read — and `typeinfo` still describes any
type's fields, without offsets.
"#);

code!(E0709, "invalid comptime budget attribute", r#"
`#[budget(fuel = N, heap = N, depth = N)]` raises the evaluation
budgets for one call site. Every budget has a default and a hard
ceiling, and none can be disabled — a zero value, a value beyond the
ceiling, or a key that is not a budget is rejected here (the bounded
evaluation guarantee is part of the D33 sandbox, so there is
deliberately no spelling that removes a limit). Use one of `fuel`,
`heap`, or `depth` with a positive integer at or below the ceiling.
"#);

code!(E0710, "a comptime assertion failed", r#"
`assert` inside comptime evaluation checks a fact during compilation
and stops the build when the fact does not hold — it is the witness
mechanism for properties the checker cannot see on its own, such as
const-generic equalities beyond the linear line (E0707) or invariants
of reflected type shapes. The diagnostic points at the failing
assertion with the comptime call backtrace attached. Make the
asserted condition true, or delete the assertion if the invariant was
wrong.
"#);

// ------------------------------------------------------------------------
// E08xx — sema completion's family (s17): patterns & exhaustiveness,
// method resolution & receivers, the closed cast set.
// ------------------------------------------------------------------------

code!(E0801, "this `match` does not cover every case", r#"
A `match` used in wolf must handle every value its scrutinee can be —
there is no implicit fall-through and no runtime "no arm matched"
error, so the checker proves coverage up front and names concrete
values that slip past every arm ("`Timeout` not covered", "not
covered: `2`"). Arms with `if` guards do not count toward coverage:
a guard can be false, so only unguarded arms prove anything. Add arms
for the listed witnesses, or end the `match` with a `_` arm (or a
binding) to catch the rest deliberately.
"#);

code!(E0802, "this `match` arm can never match", r#"
The arms before this one already cover every value its pattern
accepts, so the arm is dead: its body will never run, which usually
means an arm is out of order, a pattern is broader than intended, or
a case was written twice. The diagnostic points at the earlier arm
that swallows this one. Delete the unreachable arm, or reorder the
arms so the more specific pattern comes first. (This is a warning:
the program still compiles and its meaning is unchanged.)
"#);

code!(E0803, "more than one trait in scope provides this method", r#"
`recv.method(…)` resolves through the traits in scope, and two or
more of them declare a method with this name that the receiver's type
implements — wolf will not pick one by precedence, because trait
namespaces are isolated by design (D28) and a silent winner would
change meaning when imports change. Say which trait you mean with the
qualified form the suggestion offers: `Trait.method(recv, …)`. The
qualified call is always available and never ambiguous.
"#);

code!(E0804, "the receiver's mode disagrees with the method's declaration", r#"
A method declares how it takes `self` — `mut self` needs exclusive
access, `take self` consumes the value — and the call site must say
so where the reader can see it, exactly like argument modes (X1):
`(mut p).norm()`, `(take conn).close()`. A bare receiver calls only
`read self` methods; conversely, a `read self` method takes no mode.
Wrap the receiver in the declared mode — the suggested edit inserts
`(mut …)`/`(take …)` for you — or drop the mode the method does not
ask for. Whether the access is actually exclusive is checked by the
memory tiers; this rule is the syntax law only.
"#);

code!(E0805, "this `as` cast is outside the cast set", r#"
`as` converts within a closed set: between numeric types (integers,
floats, `wrapping[T]` — explicitly, since wolf never converts numbers
implicitly), and between an adapter type (`type X = distinct B`) and
its base, which share a layout so the cast is free both ways. Nothing
else casts: `as` is not a parser of strings, not a truthiness bridge
from `bool`, and not a reinterpretation of unrelated types. Build the
value you need with the operation that names it — interpolation for
strings ("{x}"), a comparison for `bool` (`x != 0`), a constructor or
conversion function for everything else.
"#);

code!(E0806, "a refutable pattern where matching cannot fail", r#"
`let`, `var`, `for`, and parameters bind unconditionally — there is
no "else" branch there, so their pattern must accept every value of
the initializer's type. A pattern that can *fail* to match (a
literal, an enum variant, an error-row tag) needs somewhere for the
other values to go: that place is `match`. Move the test into a
`match` (or an `if` on the value), keeping only irrefutable patterns
— names, `_`, and tuples of those — in binding position.

A `select` arm's receive binds the same way: it takes whatever its
channel delivers, so its pattern is a binding too. A bare name there
that spells a variant of an enum in scope (one the module declares,
or one the file imports by item), in either letter case, reads as a
test the arm cannot make, so it is refused by name rather than left
to bind. Receive into another name and test it in the arm's body:
`k from ch => match k { Kind.Drink => …, _ => … }`.
"#);

code!(E0807, "the method exists, but its trait is not in scope", r#"
Method calls resolve through the traits *in scope* — defined in this
module or brought in with `use` — so an implemented method still does
not resolve when its trait was never imported: visible resolution is
what keeps a new dependency from silently changing what `.method()`
means (D28). The suggestion adds the `use` for the one trait that
declares this method; after that the call resolves normally. The
qualified form `Trait.method(recv, …)` works too, and needs the same
import.
"#);

code!(E0808, "the pattern does not fit the shape of the value", r#"
A pattern mirrors the value it deconstructs, piece for piece: an enum
variant or error tag with a payload is matched as `Name(pat, …)` with
exactly as many sub-patterns as the payload has parts, a payload-less
one as bare `Name`, and a tuple pattern needs the scrutinee to be a
tuple of that width. This pattern binds a different number of pieces
than the value carries, so it can never be checked against it. Match
the declared shape — the diagnostic names it — adding `_` for pieces
you do not need.
"#);

code!(E0809, "the handler pattern does not cover the row", r#"
An `else` handler runs for every error its operand can carry — there
is no second handler waiting behind it. A payload pattern in handler
position (`else |Tag(p)|`) therefore has to cover the operand's whole
row: on a single-tag row it destructures that tag's payload directly,
and that is the form's purpose. On a wider row some error would reach
a handler whose pattern rejects it, and no meaning exists for that
moment. Bind the error and branch instead — `else |e| match e { … }`
— which checks every arm for coverage the ordinary way.
"#);

code!(E0810, "a temporary has no home — bind it first", r#"
A `dyn` cast erases a value behind a pointer: the trait object's data
half points AT the operand, so the operand must be a place that
outlives the cast — a binding, a field of a binding, or an index into
one. A temporary (a literal, a call result, an arithmetic value) dies
at the end of its expression, and a pointer at it would dangle. Bind
the value first, then cast the binding:

    let home = make_value()
    render(home as dyn Draw)

The binding gives the value a home for exactly as long as the trait
object is used; the checker lends the place to the pair and refuses
writes that would pull the home out from under it.
"#);

code!(E0812, "explicit type arguments do not fit the function", r#"
An explicit generic application (`pick[int](xs, 0)`) supplies one type
per generic parameter, in declaration order, and each bracket argument
must be a type. This code fires when the count is wrong or when a
bracket argument is not a type at all. Write one type per parameter:

    fn pick[T](xs: List[T], i: int) -> T ! {none} { xs.get(i) }
    let v = pick[int](xs, 0)?

When the arguments alone already pin every parameter, the explicit
form is optional — `pick(xs, 0)` infers the same instantiation.
"#);

code!(E0813, "an origin marker that is not `index(0)` or `index(1)`", r#"
The origin marker decides whether subscripts in its scope count from
0 or from 1, and those are the only two origins: it is written
`#[index(0)]` or `#[index(1)]` on a statement, or `#![index(0)]` /
`#![index(1)]` for the whole file ([gram.attr.index]). This code
fires when the marker's argument is anything else — another number,
a missing argument, several arguments, or the `index = …` spelling —
and when a file-wide `#![…]` attribute names something other than
`index`, which is the only file-wide attribute there is. Write
`index(1)` to count from one, `index(0)` to restore the default, or
delete the marker — no marker means 0, exactly as if the feature did
not exist.
"#);

code!(E0811, "the type does not implement the trait it is cast to", r#"
`v as dyn Trait` erases a concrete type behind the coherence-unique
impl of `Trait` for that type — the vtable the object dispatches
through is built FROM that impl. Without the impl there is nothing to
build: implement the trait for the type, or pass the value as itself.
Only nominal types (structs, enums) carry trait impls; primitives,
functions and other shapes cannot enter a `dyn` today.
"#);

code!(E0814, "struct pattern fields do not match the struct", r#"
A struct pattern names each field it takes apart — the shorthand
`Point { x, y }` binds both fields under their own names, `x: pat`
matches a field against any pattern — and the field list must fit the
struct: each field at most once, and every field named unless `..`
says the rest is deliberately ignored ([gram.pat.struct]).

Missing fields are an error without `..` for the same reason a struct
literal writes every field (E0408): when the struct gains a field,
every pattern that silently assumed the old shape should break loudly
at the pattern, not misbind at a distance. Ignore the rest on
purpose: `Point { x, .. }`. A pattern that ignores every field is
spelled `_`.

Unknown fields are E0403 — the same code member access and struct
literals use — with the struct's definition site and a typo
suggestion when one is close.
"#);

code!(E0815, "a range pattern that no value can match", r#"
`lo..hi` matches the values from `lo` up to but not including `hi`,
and `lo..=hi` includes `hi` ([gram.pat.range]). This range is empty —
its low end is not below its high end (`5..5`, `9..=3`) — so the arm
can never match, which is never what a switch-shaped `match` means:
the ends are swapped, or the exclusive form was written where the
inclusive one was meant. Swap the ends, or spell the one-value case as
the literal (`5`) or the inclusive range (`5..=5`). Both ends are
literals, so the checker decides this at compile time; over `char`
the order is scalar order ([type.char.order]).
"#);

code!(E0816, "a row tag that is also a variant of the value type", r#"
A `match` over a fallible value `T ! {row}` sorts its arms by name
([type.row.match]): an identifier that names a tag of the row is a row
arm, and every other pattern is a value pattern over `T`. This
scrutinee's row carries a tag that is also a variant of `T`, so an arm
spelling that name could be either half, and the match never guesses —
the whole match is refused, whether or not an arm spells the name.
Bind the row first and match the value separately
(`v else |e| match e { … }`, then `match v { … }`), or rename the tag
so the two name sets stay apart.
"#);

code!(E0817, "an attribute this compiler does not know or does not implement", r#"
The attribute set is closed ([gram.item.attr]): an attribute either
means something to the compiler or the program is refused. Before this
rule an attribute nothing read compiled silently and meant nothing — a
`#[noalloc]` function that allocated ran, a `#[repr(packed)]` struct was
laid out unpacked, a `#[cfg(target = …)]` item was compiled for every
target — which is a promise the reader believes and the compiler never
kept. This code fires for:

- a name wolf does not know (`#[frobnicate]`);
- a known attribute nothing implements yet, named with the lane that
  owns it: the performance contracts `noalloc`, `nopanic`, `inplace`,
  `bounded_stack` (no checker exists), `repr(transparent)` and
  `repr(packed(N))`, and `thread_local`;
- `link_section`, Rust's spelling of `section` ([abi.link.section]);
- an implemented attribute where it means nothing (`#[repr(c)]` on a
  function, `#[consttime]` on a struct, `#[section]` on a `const`, which
  has no storage) or written wrong (`#[section]` takes one string, a
  section name of printable ASCII with no space, quote or comma);
- a `cfg` the compiler cannot decide: the one predicate is
  `target = "…"`, naming a target triple (`x86_64-unknown-linux-gnu`) or
  an architecture (`x86_64`), and a name that matches no target is
  refused rather than read as false, so a typo cannot silently drop
  code ([gram.item.attr.cfg]).

The attributes implemented are `trusted`, `consttime`, `allow`, `index`,
`budget`, `repr(c)`, `repr(c, packed)`, `repr(c, align(N))`,
`section(".name")` and `cfg(target = "…")`. Delete the attribute, or
move it to where it applies. A representation that is implemented but
cannot be laid out as written (`align(3)`, `packed` without `c`) is
E0820.
"#);

code!(E0818, "an `extern` ABI string other than `c`", r#"
`extern "c"` is the one ABI seam a function has ([abi.c.seams]); any
other string is refused by name. Before this rule the string selected
nothing: `extern "x86-interrupt" fn isr() { … }` compiled as an ordinary
wolf function that returns with `ret`, so a kernel that installed it as
an interrupt handler would corrupt its stack on the first interrupt.
Wolf has no interrupt calling convention: an interrupt enters through an
assembly trampoline that saves the registers, calls an `export fn` with
the C convention, and returns with `iretq` (KWC F7). Write `extern "c"`
for a C-callable function, or no `extern` for an ordinary one.
"#);

code!(E0819, "a field of a packed struct is lent", r#"
A `#[repr(c, packed)]` struct has alignment 1 and no padding
([abi.layout.packed]), so its fields sit at whatever offset the bytes
before them leave: a `u64` after a `u16` is at offset 2. Reading or
writing such a field is fine — the compiler copies it with an access
that does not assume alignment. Lending it is not: a `mut` argument or
receiver, or an aggregate passed by `read`, hands the callee the
field's ADDRESS, and the callee's code assumes that address is aligned
for the field's type. On a strict-alignment machine that is a fault; on
the others it is a silent wrong assumption the optimizer may act on.

Copy the field out, lend the copy, and write it back:

    var base = d.base
    bump(mut base)
    d.base = base
"#);

code!(E0820, "a representation that cannot be laid out", r#"
`#[repr(c, packed)]` and `#[repr(c, align(N))]` are implemented
([abi.layout.packed], [abi.layout.align]), but only in the shapes C
gives a meaning:

- `align(N)` takes a power of two from 1 to 2^28 (gcc's ceiling; a
  larger or non-power alignment has no C layout to agree with);
- `packed` and `align(N)` are spelled beside `c` — the layout they
  modify is the C one, so `#[repr(packed)]` alone is refused with the
  fix `#[repr(c, packed)]`;
- a struct is packed or aligned, not both (alignment 1 and alignment N
  at once);
- a generic struct is not packed or aligned (its layout would change
  with each instantiation's field types, and the queries could not
  answer it);
- each representation is named once;
- a packed struct does not hold an aligned one, directly or inside a
  field: gcc and clang on SysV and Apple targets place it at the next
  byte, while the MSVC ABI keeps its alignment, so there is no one C
  layout to agree with.
"#);

code!(E0821, "`extern \"c\" let` names a link-time symbol: a module item of type `*T`, no initializer", r#"
`extern "c" let NAME: *T` declares that the symbol `NAME` is defined
when the program is linked — by a linker script (`__kernel_end`), an
assembly label, or the C library — and its value is that symbol's
ADDRESS as a raw pointer ([abi.link.extern]). Three shapes are refused:
a type that is not a raw pointer (the declaration names an address, not
the value stored there — read the value through the pointer, inside
`unsafe`), an initializer (the linker supplies the symbol; wolf supplies
nothing), and the form anywhere but a module's top level. Write
`extern "c" let __kernel_end: *u8` at the top of the module and read
through it with `p[0]` or `p.read_volatile()` in an `unsafe` block.
"#);

code!(E0822, "an ellipsis outside the end of a C parameter list", r#"
Only a C membrane (`extern "c" fn` or `export fn`) can take unnamed
arguments. Write `, ...` after its last fixed parameter, with no name,
type, mode or trailing comma. At least one fixed parameter is required.
An ordinary wolf function has fixed arity; an ellipsis cannot turn it
into a variadic function. Use an export if a C-compatible variadic
entry is intended, or pass a typed container to an ordinary function.
"#);

code!(E0823, "a variadic function used as a function value", r#"
A wolf function value has a fixed parameter list. A C variadic function
also accepts unnamed arguments, whose promoted types determine their
register and stack locations at each call. That contract cannot be
stored in a wolf function value. Call the variadic function by its name
instead, or write a fixed-arity wrapper that performs the named call.
"#);

code!(E0824, "va_start outside a C variadic definition", r#"
`va_start` obtains the unnamed arguments of the function currently
executing. Only a variadic C definition has that frame. A nested
function or closure has its own frame and cannot start its enclosing
function's list. Pass a live `VaList` to a consumer instead: `va_arg`,
`va_copy`, and `va_end` do not require a variadic definition.
"#);

code!(E0825, "a second va_start in one definition", r#"
A variadic definition spells `va_start()` once. To obtain another
independent cursor, call `va_copy(ap)` on a live list and end that copy
with `va_end(mut copy)` before returning. A copy shares the argument
storage with its source, so neither cursor can outlive the variadic
invocation that supplied those arguments.
"#);

code!(E0826, "C variadic membranes on an unsupported target", r#"
C variadic calls, definitions and `VaList` operations currently use the
Linux x86-64 or x86_64-unknown-none System V ABI. AAPCS64, Apple arm64 and Windows x64
have different variable-argument conventions; they cannot use this
record or prologue. Select x86-64 Linux, or provide a fixed-arity C
wrapper on the other target. FreeBSD remains refused. The freestanding
target keeps its floating-value ban; variadic entry saves of vector state
are guarded by the incoming C caller's vector-register count.
"#);
code!(E0827, "a name bound twice in one pattern or parameter list", r#"
A pattern binds each name once (`[gram.pat.names]`): `P { a: x, b: x }`,
`let (x, x) = pair` and `n @ n` each bind `x` (or `n`) a second time,
and the second binding would silently hide the first one's value, at
the same type or at another. The error is at the second binding, with
the first as its secondary label. Usually one of the two is a typo for
another name (`P { a: x, b: y }`); when a value is not needed, `_`
matches it without binding. A parameter list binds each name once too,
a function's and a closure's: `fn f(a: int, a: int)` is refused at the
second `a`. A bare name that tests a case of the scrutinee's type binds
nothing, so `(Red, Red)` is two tests, not two bindings. Each
alternative of an or-pattern is its own pattern here (E0828 is about
what they bind together), and a comma group (`let a = 1, a = a + 1`) is
several patterns: the second `a` shadows the first, as two `let`s do.
"#);
code!(E0828, "an or-pattern's alternatives bind different names", r#"
Every alternative of an or-pattern binds the same names (`[gram.pat.or]`),
because the arm's body sees each name whichever alternative matched: in
`A(x) | B(_) => x`, nothing gives `x` a value when `B` matched. The
error is at the alternative that lacks the name, and it names the name.
Bind it in that alternative too (`A(x) | B(x)`), or write the
alternatives as two arms when they cannot bind the same thing. A name
the alternatives bind at two different types is E0401 at the later
binding: each name an or-pattern binds has one type.
"#);







// ------------------------------------------------------------------------
// E1xxx — the memory tier (c04, spec/02). s18 registers the Tier-0
// value/exclusivity codes; s19 the region-inference codes (E1004
// conflicting placement, E1010 escape of region-local data); s20 the
// region-checker codes (E1005 transfer/freeze of an open region,
// E1011 multiopen antichain violation, E1012 write through frozen
// data); s21 the shared tier's E1006 (strong `shared` cycle at the
// type level — acyclicity is what lets RC drops skip cycle detection
// forever, [mem.ub.defined]); s22 the unsafe tier's E13xx sub-family
// (below, after E1014); s72 the mode-enforcement pair (E1013
// iteration exclusivity per D40's [mem.iter.excl], E1014 callee-side
// read-mode immutability per D39). The
// dynamic counterparts are normative: E1001 ⇄ trap(use-after-move),
// E1002 ⇄ trap(exclusivity), E1004/E1005/E1010 ⇄ region-fault per
// [conf.trap.map] — the interpreter checks at runtime what these
// codes prove statically. E1011 and E1012 pair with region-fault
// rules the dynamic machine already enforces ([mem.region.multiopen],
// [mem.region.freeze.1]); their [conf.trap.map] rows ride the s23
// conformance sprint.
// ------------------------------------------------------------------------

code!(E1001, "this value was moved away (or never given one) before this use", r#"
In wolf, assignment and argument passing *move* a value: after
`let b = a` or `f(take a)`, the name `a` no longer holds anything —
its value went to the new place, whole. Reading a moved-from (or
never-initialized) name would read nothing, so the checker stops it
here and points at the move it happened in. Moves are field-granular:
moving `s.a` away leaves `s.b` usable, and only the moved path is
off-limits. To keep using the original, make the duplication explicit
where the move happens — `copy a` produces an independent value of
any type — or give the name a new value first: assigning to a
moved-from place makes it live again.

A `mut` parameter is the caller's place, and the caller reads it again
after the call, so it must hold a value at every return of the function
([mem.tier0.mode.mut]). Moving out of it — the whole parameter, a
field, an element, a map value — is fine as long as a value is stored
back on every path before the function returns, the `?` error edge and
an early `return` included. The refusal points at the move that is not
put back on some path.

A plain (`read`) parameter is the caller's value lent for the call:
binding a piece of it — `let tb = run.ec.tb` — moves that piece out in
this frame (a lend; the caller keeps its value), so reading
`run.ec.tb` again afterwards is this error ([mem.tier0.mode.read]). To
read it twice, read through the path each time without binding it, or
keep using the binding from the move on; `copy` at the move works and
is a deep copy. A value of a scalar type, or an adapter of one
(`type ByteOff = distinct int`), is copied, never moved.
"#);

code!(E1002, "this needs exclusive access, but the value is in use here", r#"
While a value is passed `mut`, that call is the only way to touch it:
`mut` means "mine alone for the whole call", so no other argument of
the same call may read or write the same place, or any path that
contains it ([mem.tier0.excl]). Distinct fields are distinct places —
`f(mut p.x, mut p.y)` is fine — but `f(mut p, p.x)` is not, because
`p.x` lives inside `p`. Split the call so the uses happen one after
the other, pass disjoint fields instead of the whole value, or let
the callee say what it really touches with a view set
(`mut self.{x, y}`), which frees the caller to use the rest.

The same code refuses a second path created across a signature
([mem.tier0.mode.read], wolf-lang#366). A parameter with no mode word is
LENT: the caller still holds its value after the call. Moving that value
somewhere that outlives the call — returning it (bare, inside a struct,
or as an element), storing it into module state or into a `mut`
parameter — would leave the caller and the receiver both able to write
one value with no `shared` spelled anywhere. Hand on an independent
value with `copy` at the move, or declare the parameter `take` so the
caller gives the value up (call sites then spell `take`). Values that
cannot reach shared storage — a struct of scalars, a `str` — are not
refused: their second path is a copy.
"#);

code!(E1004, "this value is placed in one region, but needed in another", r#"
Every allocation lands in exactly one region — the innermost
enclosing `region`/`in` block, else the caller's region — and it
stays there for its whole life: moving a value never relocates its
storage. Embedding a value into an aggregate that lives somewhere
else would therefore create a reference between two regions, which
safe wolf does not allow (one region could be freed while the other
still points in). The diagnostic marks where each side was allocated;
make the two placements one: build the value inside the same
`region`/`in` block as its container, or `copy` it — a copy is a
fresh allocation in the ambient region, so it lands where the
container lives. When the store is INTO a value declared outside an
open `region`/`in` block (a field of it, a `push`, an index or `Map`
store, a store through a `mut` parameter), `copy` at the store is a
deep copy made in the outer value's region — the container's own, or
the region ambient where the binding was declared — so it lands
exactly where the value lives ([mem.region.outer-write]). When the
two sides are different *parameters*, their
regions are independent by default (that independence is what lets
callers pass arguments from anywhere without annotations), and the
same two fixes apply. A `copy` of a call's result is such a fresh
allocation too (`m.s = copy g(mut t)`). A value whose type reaches no
storage — scalars, and tuples, structs and enums of them — lives in no
region and is never this error ([mem.region.scalar]).
"#);

code!(E1005, "the region is open here, so its handle cannot move or freeze", r#"
A region transfers as a closed subtree only: while a `region` block
or `in` window is open, the region's affine value — its handle — is
pinned in place, because the open window *is* a live borrow of that
handle. Moving it, freezing it, sending it, or lending it `mut`
while inside would leave the window standing on a region that
belongs to someone else (or to nobody). The same rule covers a
region whose *child* region is still open: the forest moves as
closed subtrees, never around an open window. End the `region`/`in`
block first and transfer after, or transfer first and open on the
receiving side.
"#);

code!(E1006, "this type's `shared` references form a strong cycle", r#"
`shared T` is reference-counted: the value is freed the moment its
last strong reference drops. A cycle of strong references keeps
itself alive forever — every cell waits on the others — and wolf has
no cycle collector, because a leak is not an answer either. So strong
`shared` edges must form a DAG, checked right here at the type
definition ([mem.shared.rc.2]). Break the cycle at its back-edge:
make that field `weak T` (upgrade to reach the value, it does not
keep it alive) or `handle T` (a generational index that faults if the
target is gone). If the structure is genuinely cyclic — a graph, a
doubly-linked list — keep the whole structure inside one region
instead: intra-region cycles are safe and free
([mem.region.intra.1]), and the region frees them wholesale.
"#);

code!(E1007, "the argument's mode does not match the parameter's", r#"
A parameter's mode is part of the deal between caller and callee, and
wolf makes the caller spell it at the call site (X1): a `mut`
parameter is written `f(mut x)` — the reader sees the mutation — and
a `take` parameter is written `f(take x)` — the reader sees the value
leave. This argument's spelling disagrees with the declaration: a
mode is missing, or written where the parameter does not ask for one.
The suggested edit inserts or removes the mode word at the argument;
the parameter's declaration is marked so you can decide which side is
wrong.
"#);

code!(E1008, "the method touches a field outside its declared view", r#"
`fn norm(mut self.{x, y})` is a promise: of all of `self`, this
method touches only `self.x` and `self.y`. Callers lean on that
promise — it is what lets them keep using `self.z` while the call
runs — so a use of a field outside the view set (or of `self` whole)
would quietly break every call site. Add the field to the view set if
the method genuinely needs it, or drop to plain `mut self` to claim
the full value — both change the signature, which is exactly where
that decision belongs.
"#);

code!(E1009, "a `mut` argument needs a place, not a temporary", r#"
`mut` lends a location out to be written, so the argument must *name
a location* the caller can see again afterwards: a variable, a field
path like `p.x`. A temporary — `f(mut 1 + 2)`, `f(mut g())` — has no
such location: the callee's writes would vanish with it, which is
never what the call meant. Bind the value first (`var t = …`, then
`f(mut t)`), or pass the expression plainly if the callee only needs
its value. (`take` of a temporary is fine — consuming a value nobody
else owns needs no location.)
"#);

code!(E1010, "the value's region is freed while the value is still needed", r#"
A region dies as a unit: when a `region` block ends (or a region
value's scope does), every allocation in it is freed wholesale — that
is the whole deal, one free instead of thousands. This value is
allocated in such a region, but something that lives longer still
holds it: an outer binding, the function's result, or module state.
After the free, that holder would point at nothing. Keep value and
region together: build the value outside the region block so it lands
in the caller's region, aim the allocation at a longer-lived region
explicitly (`let r = region()` … `in r { … }`), or widen the region
block so it covers every use. A write INTO a value that lives outside
the block is a different case, and it is admitted when what is stored
names no region (a scalar, a literal) or is written `copy e` at the
store: there `copy` is a deep copy made in the OUTER value's region —
a `push`, an index or `Map` store or a `List`/`Map` replaced copies
into the container's own region, any other field into the region
ambient where the binding was declared ([mem.region.outer-write]). So
`xs.push(copy t)`, `m[copy k] = copy v` and `s.title = copy t` into
values outside the block keep nothing of the block, and a `push` of a
scalar grows the list in its own region, never the block's. A `copy`
anywhere else inside the block does not help — it is a fresh
allocation in the *current* ambient region, which is still the dying
one, and for a `str` it shares the bytes. A call inside the block that
passes a `mut` argument gives that argument the block's region, unless
the callee's parameter is ambient-clean — every write through it in
the callee's body is a scalar store, a container store of a scalar or
of a `copy`, a container replaced by `copy`, a call to another clean
parameter, or a mutator that stores nothing (`pop`, `clear`, `reset`,
`reserve`); a flat field or whole store of anything else — a `copy`
included, and another argument's value, whose region the callee does
not own — makes it unclean, and this report then names that store in
the callee (a part moved out and given back is judged by what comes
back). Keep such a
value in storage the parameter already owns (`List[byte]` pushes,
`reset` then pushes) or build it outside the block. When it is the
block's VALUE that must outlive it — a loop keeping each turn's
result and freeing the rest — write `copy region { … }`: at the
closing brace the value is copied into the region the block was
entered from, and then the block's region is freed
([mem.region.copyout]). For a value that genuinely must
outlive the region, `freeze` makes the whole region immortal and
immutable and `shared` gives a counted escape — both are spellings
this compiler takes today. A value whose type reaches no storage —
scalars, and tuples, structs and enums of them, a one-`int` RNG state
passed `mut` included — lives in no region and leaves any block freely
([mem.region.scalar]). A `str` built inside the block — by `+`, `+=`, or an
interpolation with a hole — is such a value too: the two-word view
copies out freely, but the bytes it points at were allocated in the
region ([mem.region.escape]). A call can carry it out as well: a
function may keep what it is handed, so a `mut` argument (and a
non-`Copy` result) is taken to share the bytes of every other
argument that can name region bytes. `in r { f(mut outer, s) }` aims
what `f` allocates at `r`, but `s` stays where it was built — if that
is a region block `outer` outlives, the call is refused at `s`. Build
the string inside the `in` block (`"{s}"` materializes it there),
pass a scalar instead, or copy the block's value out with `copy
region { … }` and make the call after the block. A call can SEND it
out too: a function handed a channel may send any other argument on
it, or a value it builds in its caller's current region, and a sent
payload must outlive the frame that sends it ([conc.chan.payload]).
So `region pass { let s = "built {n}"; fwd(ch, s) }` is refused at
`s` exactly as `ch.send(s)` there is, and so is any call that hands a
channel carrying bytes (a `channel[str]`, or one of structs, tuples
or enums reaching a `str`) from inside a region block or a `spawn
proc` entry — the callee could build its payload right there. A
channel of scalars is never in question. Make the call where the
bytes outlive the frame: outside the region block, or under `in r
{ … }` for a region the function was handed (`"{s}"` then builds the
string in `r`). A closure that captured such a channel sends what it
is called with: call it where it was made, and hand a callee the
channel itself, never the closure. A `spawn proc` argument is asked
the same: the proc outlives the frame that spawned it, so an argument
built in a region block is refused — pass it in from a function that
was handed it as a parameter and joins the proc before returning.
That function must join on every path: one that may return while its
proc still runs — no join on some path, a kill without a join, the
handle returned or stored — leaves the proc running with what it was
handed, and every call to it is asked the same question at the
argument (at the call, when the function builds the bytes in its
caller's region). Join the proc on every path out of the function
(`p.join()`, an exit received from `p.monitor()`, or `p` handed to a
function that does), or build the value where it outlives the calling
frame. A closure that leaves such a proc running, and such a function
taken as a fn value, are refused where they are written.
"#);

code!(E1011, "this would open a region while a region that contains it is open", r#"
Any number of regions may be open at once, provided none of them
contains another: the open set must be an antichain in the region
forest ([mem.region.multiopen]). Sibling regions have disjoint data,
so mutating through both windows at once is safe — but an owner's
window already reaches everything its child region holds, so opening
the child (or the owner) while the other is open would put one
location behind two live mutable windows. The diagnostic marks both
open sites. Close the first block before opening the second, or
restructure so the two regions are siblings — neither stored inside
the other — and open them together freely.
"#);

code!(E1012, "frozen data cannot be written", r#"
`freeze` consumes a region and promotes everything in it to `imm`:
deeply immutable, shareable from anywhere — across threads, without
synchronization — and readable forever. That deal is permanent, and
it is why frozen data needs no locks and no lifetimes; a single write
anywhere would break every reader everywhere. This write reaches data
that a `freeze` already promoted (the freeze site is marked). Do the
mutation before freezing — build the value completely, freeze last —
or keep a mutable `copy` alongside the frozen original for the part
that must keep changing.
"#);

code!(E1013, "the container changes while a `for` loop iterates it", r#"
`for x in xs` walks the container in place: the loop holds a read
claim on `xs` for its whole extent, so the sequence being walked
cannot grow, shrink, or move away mid-flight ([mem.iter.excl]). A
`push`, `pop`, `clear`, element write, or move of `xs` inside the
body changes the very thing the loop is standing on, and there is no
coherent answer for what the next iteration should see. Collect the
changes first and apply them after: gather them into a second list
inside the loop, then apply to `xs` once the loop is done. Or take
explicit control with an index loop — `var i = 0` and
`while i < xs.len { …; i += 1 }` — where every pass re-reads the
length and every access is its own bounds-checked read, so the loop's
condition decides what growth means. (The claim is a read, not a
move: `xs` stays live behind the walk and after it.)
"#);

code!(E1014, "a `read` parameter cannot be written", r#"
A parameter with no mode word is `read`: the callee sees a value that
is immutable for the whole call, and the caller keeps it
([mem.tier0.mode.read]) — absence is the syntax, and immutability is
the deal it spells. This write reaches such a parameter; writes
through its fields and elements count too, because the immutability
is deep for the call's duration, and so does lending it `mut` to
another call. Declare the parameter `mut` if this function's purpose
is to change the caller's value — call sites then spell `f(mut x)`,
so readers see the mutation. Declare it `take` if the function
consumes the value and the caller is done with it. Or keep it `read`
and work on this function's own duplicate: `var local = copy p` gives
a value it owns outright. The `copy` matters: `var local = p` without it
is the caller's value under a second name, so a write or a `take`
through `local` is refused exactly as one through `p` is (wolf-lang#366).
"#);

code!(E1015, "RETIRED — an escaping byte-view lend now copies silently", r#"
This code is retired and the compiler no longer emits it; the number is
kept so a reader who meets `E1015` in an old log or an old lesson finds
this page and not a hole. A retired number is never reused.

For a while, `s.bytes()` lent into a call whose callee kept the bytes
past the call (returned the parameter, stored it, handed it on) was
REFUSED with this code. The refusal was correct about the lend — a lent
`{ptr, len}` that outlives its call is a dangling pointer — and wrong
about the response: the compiler had a safe compilation for exactly
this program the whole time (materialize the bytes into a `List[byte]`
at the call, bit-for-bit what every call did before views crossed
calls), and this was the only refusal in the language standing between
a program and a meaning it already had.

Now the same shape compiles by copying. It said so once, as W1004,
until wolf-lang#387 retired that warning too — wolf-lang#366 had made
every provable escape a refusal in the CALLEE (E1002/E1014), which
names the problem where it can actually be fixed, so the warning was
either redundant beside that error or, on the one shape #366 leaves
legal, untrue. The fix is unchanged (`let bs = s.bytes()` first if the
copy was not what you meant, or `copy bs` in the callee, which lends
for free), and the only thing the program loses is the zero-cost lend
it could not have kept anyway. See W1004 and [mem.str.view.lend].
"#);

code!(E1016, "the compiled tier cannot use this lent byte view here", r#"
This is a compiler-capacity refusal, not a new memory rule. The compiled
tier represents a lent `bytes()` view as a pointer and a length rather
than an owned `List[byte]`. A position that needs an owned value cannot
use that representation. The command still exits 4 (unsupported); the
code and source site make the workaround reachable from the refusal.

To give the callee an owned list, bind the bytes before the call:

```wolf
let bytes = text.bytes()
consume(bytes)
```

Or materialize an independent list inside the callee with `copy view`
and use the copy in the position the compiler refuses. Bind the copy
once if several uses need it. Both spellings preserve the original
bytes; neither asks for a longer-lived lend. `wolf --explain E1016`
explains this refusal even when the compiled tier cannot proceed.
"#);

code!(E1017, "`copy_within` copies only elements that reach no storage", r#"
`(mut xs).copy_within(a..b, to)` copies a block of a list's elements to
another place in the same list as their bytes, in one move. That is a
whole copy only for an element that reaches no storage: an integer, a
float, a `bool`, a `char`, a `byte`, an adapter of one, or a tuple,
struct, enum or row made only of those ([mem.region.scalar]).

Any other element holds storage somewhere else. A `str`'s bytes live
where the string was built; a `List`, a `Map` or a `shared` cell owns a
buffer; a closure, a handle or a raw pointer names storage too. Copying
such an element as its bytes would leave two slots of the list holding
the same storage, and a whole copy of each element is an allocation per
element, which this operation does not make. A type parameter is refused
as well, because a generic body is checked once for every element type a
caller may give it.

For those lists, write the copy as a loop of index stores, in the order
that reads each element before it is overwritten:

```wolf
fn shift_left(mut xs: List[str], from: int) {
    var k = 0
    while from + k < xs.len {
        xs[k] = copy xs[from + k]
        k += 1
    }
}
```

or keep the elements plain, so that the one-move copy applies. See
[mem.list.copy-within].
"#);

// ------------------------------------------------------------------------
// E11xx — the concurrency family (spec/03, D14). The static half of
// the conc-safety contract: dangerous sharing shapes are rejected at
// compile time so the documented dynamic semantics (capture-by-copy
// tasks, canonical-order `when` acquisition) never surprise. The
// dynamic twins live in the trap vocabulary: E1101's shape is the
// data race ([conc.mm.race.3]), E1103's is trap(deadlock)
// ([conc.deadlock.self]).
// ------------------------------------------------------------------------

code!(E1101, "a task may not mutate state it captured from the enclosing function", r#"
A spawned task's closure captures by value: `Copy` data copies, `imm`
data shares, and a region must `move` (D14's verbs). What no capture
mode provides is a mutable window onto the enclosing function's
locals — this closure writes to a captured binding, which would be
exactly the shared-mutable-state shape the memory model exists to
forbid ([conc.task.spawn]). Tasks share by communicating instead:
make a `channel` and send the result to the one owner who mutates,
or, when the state truly is shared, guard it with a `Mutex` and do
every access inside a `when` block, whose body has exclusive access
to the payloads. The write the checker flagged would otherwise land
on the task's private copy at best and race at worst.

A write is not only an assignment. Handing a captured binding to a
callee in `mut` mode — `(mut xs).push(1)` on the receiver, `f(mut xs)`
at an argument — opens the same exclusive window, and for
handle-backed state such as a `List` the callee's write reaches the
enclosing function's allocation rather than the task's copy. Both
spellings are this diagnostic.
"#);

code!(E1102, "this channel's payload type is not sendable", r#"
A channel checks its payload type when you create it, before any send.
Use `Copy` data or a `sync` value. A struct, enum or tuple can carry
sendable fields, but never a region value ([conc.chan.type],
[conc.chan.payload]).

A generic function may make a `channel[T]`. The call that picks `T` is
then checked, so `mk([1, 2])` is refused at the call when `mk` makes a
channel of its argument's type. The second label shows where the channel
is made.

Taking a `List` moves the binding, not its region. Freezing a region
makes its data immutable (`imm`), but does not change the type of the
list. You can share a frozen list by passing it to a proc for reading
([conc.proc.arg]); you cannot create `channel[List[byte]]` that way.
To send arbitrary bytes, use `channel[byte]` and rebuild the list on
the receiving side. See `corpus/conc/chan_bytes_after_join.lu`.

To transfer a whole region, send `move r` on `channel[region]` once
`r` is closed and disconnected from the sender's other data. The
receiver owns the region, not a reference to any particular list
inside it ([conc.chan.move], [mem.region.root]). See
`corpus/conc/chan_region_after_join.lu`.
"#);

code!(E1103, "`when` blocks do not nest", r#"
`when (a, b, …)` acquires its whole operand set before the body runs,
in one canonical order — which is the construction that makes
lock-order deadlock impossible ([conc.when.nodeadlock]). A `when`
inside another `when` body is incremental acquisition by another
spelling, and it would reopen the exact deadlock the construct
closed, so the nesting is rejected where it is written
([conc.when.nonest]). Merge the two operand sets into the outer
block — `when (a, b, c) { … }` acquires everything at once — or end
the outer block before acquiring the next set. The same acquisition
reached through a call is detected at run time as trap(deadlock).
"#);

// ------------------------------------------------------------------------
// E13xx — the unsafe tier (s22, spec/02 §5–§7, D11). The raw tier's
// rules are deliberately *simpler* than the safe tier's (the
// anti-Stacked-Borrows posture): raw pointers are inert data anywhere,
// and only the tier's *operations* — deref, write, provenance ops,
// pointer casts, `assume`, the re-entry doors, C calls — demand the
// `unsafe` ring. These codes gate the surface statically; the UB the
// operations can cause is dynamic by design ([mem.ub] rows P1–P6/L/T/C,
// checked by s23's miri-lite and the is04 oracle), so a program these
// codes accept may still be `ub(mem.ub)` at run time — that split is
// the tier's contract, not a gap.
// ------------------------------------------------------------------------

code!(E1301, "this raw-tier operation needs an `unsafe` block", r#"
Raw pointers themselves are inert values: creating, copying, storing,
and passing them is free in safe code (creation is not a use). What
the safe tier cannot contain are the raw tier's *operations* — reading
or writing through a pointer, pointer casts, provenance operations
(`addr`, `with_addr`, `expose`, `with_exposed`), volatile reads and
writes (`read_volatile`, `write_volatile`), atomic operations
(`atomic_load`, `atomic_cas`, …) and every `fence` but
`fence(Order.seq_cst)`, `assume noalias`,
`borrow … from …`, calls into imported C, and every read or write of a
module-level `var` ([mem.static.2]: it is shared by every task, and the
safe tier's data-race freedom does not reach it). Each of those can reach
behavior the safe tier's guarantees do not cover, so each one lives
inside the `unsafe { }` ring, where the enclosing module carries the
proof obligation. Wrap the operation in an `unsafe` block — the rules
inside are *simpler* than the safe tier's, not stricter — and state
the invariant the block maintains in a `# Safety:` comment.
"#);

code!(E1302, "a raw pointer type cannot cross this boundary", r#"
Unsafety never appears in types crossing a module's boundary: there are
no `unsafe fn`s — the proof obligation is discharged at the `unsafe`
block, and the module is the audit granule. A `*T` in the parameter or
return type of a `pub` function, an impl or trait method, or in an
exported type's fields, would silently spread the raw tier through
every caller's audit surface. Two places are inside the granule and
take a `*T` freely: the signature of a module-private function (every
caller is in the same module) and a function at the C membrane
(`export fn`, `extern "c" fn` — the pointer is C's there anyway).
Elsewhere keep the pointer inside: pass a `handle` (revalidated at
every access) or a region value instead, or hold the `*T` in a
module-private field where the module's own invariants — and its
`unsafe` blocks — can vouch for it.
"#);

code!(E1303, "this module holds `#[trusted]` code the manifest does not declare", r#"
`#[trusted]` marks code whose unsafe blocks assert invariants the
checker cannot see — allocator internals, pinned FFI regions. The deal
that keeps that auditable is declaration: every module containing
`#[trusted]` functions must be listed in the package manifest's
`trusted` entry, so a dependency growing new trusted code is a visible
diff, not a silent one (`wolf audit-surface` reads this roster). Add
the module to the `trusted` list in `wolf.pkg`, or remove the
`#[trusted]` attribute if the code no longer asserts unseen
invariants.
"#);

code!(E1304, "`assume noalias` needs raw pointers to assume about", r#"
`assume noalias p, q` asserts that the ranges reachable through two
*raw pointers* do not overlap, for the assertion's scope — it is the
one way to hand the optimizer an aliasing fact the raw tier otherwise
refuses to guess, and a false assertion is UB (checked dynamically).
An operand that is not a raw pointer has nothing to assert: safe
values already carry stronger, checked aliasing facts (`mut` is
exclusive, `read` is frozen). Pass the `*T` values themselves, or
drop the `assume` — safe code never needs it.
"#);

code!(E1305, "this door needs a region and a raw pointer, in that order", r#"
`borrow r from p` is one of exactly two doors from the raw tier back
into the safe world: it asserts that `p` points into region `r`'s
live allocation and yields a safe value governed by `r`'s rules from
then on. The claim only makes sense with a `region` value on the left
and a raw pointer (`*T`) on the right — anything else has no
allocation to check the claim against. Pass the region the pointer
really points into, or use the other door: launder the raw index
through a checked `handle`, which re-validates its generation at
every access.
"#);

code!(E1306, "this call reaches a routine no listed assembly source defines", r#"
On the freestanding target (`x86_64-unknown-none`), a package whose
`wolf.pkg` lists assembly sources (`asm: ["boot/io.S"]`) has declared
its assembly roster: the routines those files make global with
`.globl`. A call through a bodyless `extern "c" fn` is a call into that
roster, or into one of the target's hooks (`wolf_trap`, `memcpy`,
`memmove`, `memset`, `memcmp`). Anything else is assembly or C the
manifest does not account for, and the roster exists so that a kernel's
unsafe ring is visible in one file. List the source that defines the
routine under `asm`, add its `.globl` there, or remove the call.
"#);

code!(E1307, "a volatile access needs a fixed-width integer or `byte` pointee", r#"
`p.read_volatile()` and `p.write_volatile(v)` are exactly one machine
access of the pointee's width, never split, merged or dropped — the
access a device register or a firmware-written structure expects. That
promise has a meaning only for a pointee that IS one access: `u8`,
`u16`, `u32`, `u64`, `i8`, `i16`, `i32`, `i64` or `byte`. `int` and
`uint` name the platform's integer rather than a width; a `bool` has a
restricted value set a device can violate; a float or an aggregate is
not one integer access on every target. Point the `*T` at the
fixed-width type the hardware defines (`p as *u32`), and convert the
value after the read.
"#);

code!(E1308, "an atomic operation needs a fixed-width integer pointee", r#"
`p.atomic_load(o)`, `p.atomic_store(v, o)`, `p.atomic_swap(v, o)`, the
read-modify-writes `atomic_add`/`sub`/`and`/`or`/`xor` and
`p.atomic_cas(expected, new, success, failure)` are each one indivisible
machine operation on the pointee — a `lock`-prefixed instruction on
x86-64, an exclusive pair or an LSE instruction on aarch64. That has a
meaning only for a pointee the hardware can update in one step and that
has integer arithmetic: `u8`, `u16`, `u32`, `u64`, `i8`, `i16`, `i32` or
`i64`. `int` and `uint` name the platform's integer rather than a width;
`byte` has no arithmetic; a `bool` has a restricted value set; a float
or an aggregate is not one integer operation on every target. Point the
`*T` at the fixed-width integer the shared word is (`p as *u64`).
"#);

code!(E1309, "this order is not one the atomic operation admits", r#"
An atomic operation's order operand is one of the five marks of the
builtin enum `Order`, written at the call: `Order.relaxed`,
`Order.acquire`, `Order.release`, `Order.acq_rel` or `Order.seq_cst`.
It is not an expression — the order must be known where the operation
is compiled, because it chooses the instruction — so a variable, a
call or `Order` used as a value anywhere else is refused. Each
operation admits the orders that mean something for it: a load has no
release half (`release`, `acq_rel` are refused), a store no acquire half
(`acquire`, `acq_rel`), and a compare-and-swap's failure order is a
load's order that is no stronger than its success order (`relaxed`
always; `acquire` under an acquiring success; `seq_cst` only under a
`seq_cst` success). `fence(Order.relaxed)` orders nothing and is
refused. Pick the order the protocol needs; `Order.seq_cst` is always
admitted and is what the compiled native tier and both checking
machines run every order as.
"#);

// ------------------------------------------------------------------------
// E14xx — the checked-execution family (s23): verdicts of the miri-lite
// UB machine, reported when `--checked` runs a program dynamically.
// ------------------------------------------------------------------------

code!(E1401, "undefined behavior detected by the checked-build UB machine", r#"
The `--checked` execution machine (the miri-lite UB checker) ran this
program against the operational memory model and reached a state the
spec's closed UB enumeration names: every finding cites its `[mem.ub]`
row (P1-P6, L1-L4, T1), the raw-tier operation responsible, and the
licensed optimization the spec pairs with that row — the
transformation compiled code is entitled to make, which is exactly why
the unchecked behavior is undefined rather than merely wrong. The
static tier accepts this program by design: raw pointers carry no
statically-checkable aliasing claims, so the unsafe tier's obligations
are discharged dynamically, here or by an independent oracle.
Fix the operation the finding points at (the second span shows the
provenance it violates); the near-miss corpus files show the closest
defined shape for each row.
"#);

// ------------------------------------------------------------------------
// E15xx — the package manager (s51): manifest, resolution, integrity,
// and capability enforcement. The manifest is declarative data (D33) —
// several of these codes exist precisely to keep it that way.
// ------------------------------------------------------------------------

code!(E1501, "the package manifest does not parse", r#"
`wolf.pkg` is declarative data in wolf's literal syntax: one `pkg { }`
block of `key: value` entries, where a value is a string, an integer, a
bare capability word, a `[ ]` list, or a nested `{ }` map. This file
strays from that shape at the reported location. Two deliberate
restrictions are worth knowing: manifest strings never interpolate
(`{x}` in a manifest string is an error — a manifest is data, and data
does not compute, D33), and no key is ever an expression. Fix the
syntax at the span; the note names what the parser expected.
"#);

code!(E1502, "the package manifest has a schema error", r#"
The manifest parsed as data, but the data does not fit the `wolf.pkg`
schema: an unknown key, a value of the wrong shape, a dependency
entry that names no source, or a malformed version. Dependency entries
take exactly one source form: `{ path: "…" }` for a local tree,
`{ git: "…", tag: "…" }` for a pinned VCS fetch, or
`{ pkg: "owner/name", major: N, min: "X.Y.Z" }` for a registry
dependency (the hosted registry service arrives later; the entry form
is stable now, X7). Versions are dotted numerics (`"1.4.0"`).
The message names the offending key and the accepted alternatives.
"#);

code!(E1503, "the manifest declares a build-time script hook — wolf has none, ever", r#"
This manifest carries a key (`build`, `script`, `hooks`, or another
install-hook spelling) that asks for code to run on the host at build
or fetch time. Wolf rejects the key unconditionally: D33 is the locked
decision that adding a wolf dependency NEVER means arbitrary code runs
on your machine — no build.rs, no post-install hooks, no Turing-complete
manifest. This is the supply-chain posture the whole ecosystem leans
on, so it is enforced at parse time, before any dependency content is
trusted for anything. Express C-library needs through the declarative
`c: { … }` recipe schema, compute values in sandboxed `comptime`
(no ambient IO), or wrap a system/prebuilt library. The key is refused,
not ignored: a manifest that asks for execution does not resolve.
"#);

code!(E1504, "this package uses a capability its manifest does not declare", r#"
Capability manifests (I13) make a package's ambient-authority footprint
a reviewable, diffable declaration: a package that touches `std.net`
must say `capabilities: [net]` in its `wolf.pkg`, and likewise `fs` and
`env` for those facades. The build found code in the owning package
that reaches a capability its manifest does not declare: an import of a
capability-carrying std module or `import c` (`ffi`); a C declaration
of its own — a bodyless `extern "c" fn` or an `extern "c" let` — which
carries `ffi` whether or not it is called; a host builtin in a
capability-carrying family (`fs_read_text` → `fs`); or a std module
whose own code reaches one ([pkg.caps]). Declare the capability
(making the footprint visible to every consumer running `wolf audit`)
or remove what reaches it. Undeclared capability use is a build error,
not a warning — the audit tree is only trustworthy if it cannot
silently under-report.
"#);

code!(E1505, "dependency resolution failed", r#"
The dependency graph in `wolf.pkg` cannot be resolved: a `path`
dependency points at a directory that does not exist or is not a
package, a `git` dependency cannot be fetched or its pin is absent from
the content store (run `wolf update` to fetch and record it), a
dependency's own manifest fails to parse, or a registry-sourced entry
was asked to resolve (the hosted registry arrives later; today's
sources are `path` and `git`, X7). Resolution is deterministic — minimal version
selection over declared minimums, no ranges, no solver — so this error
is always about a source being unreachable or malformed, never about
the resolver "choosing badly".
"#);

code!(E1506, "a dependency's content hash does not match wolf.sum", r#"
`wolf.sum` is the integrity ledger: for every fetched dependency it
records a content hash over the package's source tree, and every later
build re-derives that hash and compares. A mismatch means the bits on
disk are not the bits the ledger witnessed — an edited store entry, a
moved tag, or a tampered mirror. The build refuses: mirrors and
transports are untrusted by construction, only the hash is. If the
change is intentional (you deliberately updated the dependency), run
`wolf update` to refresh the ledger; otherwise treat the mismatch as
the supply-chain alarm it is.
"#);

code!(E1507, "the script's frontmatter is not a manifest a single file may carry", r#"
A script carries its manifest inside its leading `//!` block, as a
`pkg { }` literal — the same schema and the same parser as `wolf.pkg`,
so the two can never drift. A script's manifest is a SUBSET, though:
`edition`, `wolf`, `deps`, `features`, and `capabilities`, and nothing
else. There are no target-scoped dependency sections and no C build
recipes, because a program that needs those has outgrown a single file:
`wolf init --from-script <file>` turns the script into a real package
with a real manifest, keeping the dependency entries verbatim. A
script's identity is its path, so `name`, `version` and `fingerprint`
have nothing to identify and are refused rather than ignored.
"#);

code!(E1508, "the script's frontmatter no longer matches its pinned resolution", r#"
A script is one file, and it is still reproducible: the first run pins
its resolved dependency versions in the cache, keyed by the script's
path and the bytes of its frontmatter, and every later run replays that
pin. `--locked` asserts the pin is still the answer — it is the CI
posture, the same promise a checked-in lockfile makes for a project —
and this error says the frontmatter changed since the pin was taken.
Run without `--locked` (or with `--update`) to re-resolve and re-pin.
Nothing was mutated: a resolution in the cache is never edited in
place, so the old pin is still exactly what it was.
"#);

code!(E1509, "a dependency is not in the cache and fetching is off", r#"
Resolution is the only phase that may reach the network; a build never
does (D33). This run needed a dependency the content store does not
hold, while `--offline` (or a build's own no-fetch posture) forbade
fetching it. The message names the package and the command that would
fetch it. Nothing is silently skipped, and in particular a package that
has never been verified cannot be used unverified: the failure is
closed, not degraded. Once a dependency is in the store, every script
and project that names it runs fully offline.
"#);

code!(E1510, "a resolved dependency version is excluded by the top-level manifest", r#"
The root `wolf.pkg`'s `exclude:` list names package versions this
project refuses to build against (a known-bad release, a license
problem, an advisory). Resolution reached one of them. Exclusion is a
top-level-exclusive power (the build's root decides, dependencies
advise); the fix is a `replace:` entry pointing somewhere acceptable,
or upstream moving off the excluded version. There is no version list
to fall back over today, so the exclusion is a refusal, not a silent
downgrade; once a registry serves version lists, resolution will pick
the next acceptable minimum instead.
"#);

// ------------------------------------------------------------------------
// E16xx — the constant-time tier (c28, spec/09): refusals of the WIR
// taint verifier inside `#[consttime]` functions. Fail-closed by
// decree: every sink class is its own code, the membrane is one-way,
// and nothing declassifies. The codes fire before any code is
// emitted, in every build mode and on every lane.
// ------------------------------------------------------------------------

code!(E1601, "a branch condition depends on a secret", r#"
Inside a `#[consttime]` function every parameter not named by
`public(…)` is secret, and anything computed from a secret is secret
too. This condition is one of those values, so the two sides of the
branch would take observably different time — an attacker who can
time the function reads the secret bit by bit, which is exactly the
class of leak the attribute promises away. Restructure the kernel so
secret data flows through arithmetic instead of control flow: compute
both contributions unconditionally and fold them with masks
(`wrapping[T]` bit operations are branch-free), or hoist the decision
onto a `public(…)` parameter if it genuinely is public.
"#);

code!(E1602, "a memory address is derived from a secret", r#"
A load or store in this `#[consttime]` function computes its address
or index from secret data. Which cache lines the access touches
depends on the secret, and cache-timing measurements recover such
indices across processes and even across cores — table lookups keyed
by key bytes are the classic break. A bounds check guarding such an
access reports here too: the index is the problem, not the guard.
Index only with public values (loop counters, lengths named in
`public(…)`), and replace secret-indexed tables with arithmetic
selection that touches every candidate unconditionally.
"#);

code!(E1603, "an indirect call target depends on a secret", r#"
This `#[consttime]` function chooses which function to call using
secret data. The chosen target is observable — through timing, the
instruction cache, and the branch predictor — so the choice itself
leaks the secret that made it. Call targets must be public: hoist the
selection out to a caller that owns no secrets, or replace the
dispatch with straight-line arithmetic over all candidates so that
the same code runs whichever value the secret takes.
"#);

code!(E1604, "integer division or remainder on a secret operand", r#"
Hardware divide instructions take a number of cycles that depends on
their operand values on mainstream processors, so `/` and `%` on
secret data leak through time no matter which arithmetic profile
spells them — there is no constant-time spelling of division to
switch to. Constant-time kernels avoid the operation: powers of two
become masks and shifts, and modular reductions use multiply-based
shapes (precomputed inverses, Montgomery or Barrett reduction) that
touch only addition, multiplication, and bit operations.
"#);

code!(E1605, "a secret argument crosses the constant-time membrane", r#"
This call would hand secret data to a callee outside the
constant-time contract: a function not marked `#[consttime]`, a
runtime helper, an allocation sized by a secret, an unknown indirect
callee, or a `public(…)` parameter of a constant-time callee. The
verifier checks only marked functions, so the secret's timing story
would end at that boundary — refusing the crossing is what makes the
attribute's promise composable. Mark the callee `#[consttime]` so it
is verified too, or keep the secret's work inside this function; a
constant-time callee's secret parameters accept secret arguments
freely.
"#);

code!(E1606, "checked arithmetic on a secret operand", r#"
The default arithmetic profile guards every operation with an
overflow trap, and a trap is a branch: whether it fires depends on
the operand values, so checked arithmetic on secret data is a
secret-dependent branch by construction. Inside a `#[consttime]`
function it is refused even where a proof could show the trap never
fires, because the branch still exists in the emitted code. Use
`wrapping[T]` for the kernel's arithmetic — wrap-around semantics
compile branch-free, and modular wrap-around is what cryptographic
kernels mean anyway.
"#);

code!(E1607, "malformed consttime attribute", r#"
The `#[consttime]` attribute's only argument form is `public(…)`
naming parameters of the function it marks, and every name must
match a declared parameter. A name that matches nothing would leave
the parameter it meant to exempt secret, so the function would then
be refused for branching on data the author believes is public — a
confusing failure at a distance. The refusal happens here instead,
at the attribute, naming the unmatched entry; check the spelling
against the parameter list.
"#);

// ------------------------------------------------------------------------
// W03xx — frontend/resolution-adjacent warnings (s67; W0301 is the
// formatter's grandfathered s11 code). Warnings are leveled via
// `wolf_diag::lint` — allow/warn/deny per code, per family
// (`W13xx`), or wholesale — and every one obeys the spec/01 §9
// severity contract: legal-but-inadvisable, citing a concrete hazard
// or a D-numbered idiom rule, never "might be slow someday".
// ------------------------------------------------------------------------

code!(W0301, "file only partially formatted: syntax errors present", r#"
`wolf fmt` formats through the resilient parse tree, so a file with
syntax errors still mostly formats: every well-formed declaration and
statement is laid out canonically, while the regions the parser could
not understand — plus one statement of margin on each side — pass
through byte-for-byte untouched, so half-typed code is never mangled.
This warning marks that partial result, and `wolf fmt` exits nonzero
so scripts and editors know the file is not fully canonical yet. Fix
the syntax errors it reports alongside this warning and run `wolf
fmt` again; with a clean parse the whole file formats and the warning
disappears.
"#);

code!(W0302, "`#[allow(…)]` names a code that is not registered", r#"
The `#[allow(…)]` attribute suppresses warnings by their registered
diagnostic codes — `#[allow(w1301)]` for one code, `#[allow(w13xx)]`
for a family — and this argument matches no code in the registry
(spec/01 §9; the catalog in `docs/diagnostics.md` lists every code
that exists). An allow of nothing usually means a typo in the digits,
or a code from a different toolchain version. Fix the code, or delete
the argument; the attribute itself still applies its other arguments.
This warning cannot suppress itself for the same misspelled code —
name it correctly and the allow works.
"#);

code!(W0303, "this `#[allow]` allows nothing", r#"
`#[allow]` with no arguments suppresses no warnings at all: the
attribute's whole meaning is the list of codes it names, item by item
(`#[allow(w1301)]`), so an empty one is inert — almost always a
half-written suppression or a leftover from deleting the codes out of
it. Name the warning codes to allow, or delete the attribute; wolf
reports the dead attribute rather than letting it sit there implying
a suppression that never happens.
"#);

code!(W0304, "this declaration shadows a prelude name", r#"
The prelude's names — `assert`, `print`, `List`, the reflection
intrinsics, the built-in type names — resolve in every file with no
import, and a declaration with the same name silently wins over the
prelude for its whole module (file boundaries create no scopes). The
loss is invisible at every use site: a module that declares its own
`assert` severs itself from the assertion trap entirely, and calls
that read as the intrinsic quietly run the local one. Pick another
name; the prelude's inventory is small, fixed, and worth avoiding
wholesale. A local `let` or `var` is a declaration too: `let clock_ms
= 5` hides the prelude's `clock_ms` for the rest of its scope
([conf.resolve.ambient]). `wolf prelude` lists every ambient name and
whether declaring it draws this warning; `#[allow(w0304)]` on the
enclosing item states a deliberate shadow.
"#);

code!(W0305, "this row tag shares its name with something else in scope", r#"
Inside a function whose signature declares this tag, an identifier in
raise position resolves to the tag first, while the same word
everywhere else resolves to the item, import, or binding it shadows —
one name, two meanings, decided by position. Programs with this
collision have historically returned a module as an `int` with the
caller's `else` never firing, which is why the rule of thumb is
absolute: a tag may not share a name with anything in scope. Rename
the tag (or the item); tags are cheap to rename because they exist
only in rows, raises, and arms.
"#);

code!(W0306, "this statement is a bare prefix-operator expression", r#"
A statement consisting only of a prefix operator applied to a value —
`-total`, `!ready`, `&slot` — computes a value and throws it away, so
it does nothing. Nearly always it is a broken continuation: the line
above ended an expression, the newline terminated the statement, and
what was meant as `a - b` became two statements with the second
inert. Join the lines so the operator is read as binary (wolf never
continues a statement across a newline that ends one), or delete the
statement if the value really is unwanted.
"#);

code!(W0307, "the comparison after `else` applies to the fallback only", r#"
`else` binds more loosely than any operator, so `count else 0 == max`
parses as `count else (0 == max)` — the comparison happens first,
against the fallback alone, and the `else` then defaults a boolean,
not a count. When the intent is to default and then compare, wrap the
default: `(count else 0) == max`. The warning fires on comparison
operators in fallback position because a bare comparison as a
fallback is nearly always the wrong grouping; parenthesize either
reading to say which one is meant, and the warning stands down.
"#);

code!(W0308, "a `mut` argument is hidden inside a string interpolation", r#"
This interpolation calls a function that mutates its argument, so
building the string changes program state — a write buried where every
reader expects pure formatting. Interpolations run left to right
exactly once, so the code is well-defined; it is the placement that
misleads, and such calls have a record of surfacing memory-model edge
cases first. Hoist the call onto its own line, bind the result, and
interpolate the binding: the mutation becomes visible where mutations
are expected.
"#);

code!(W0309, "a raw string contains interpolation-shaped braces", r#"
Raw literals interpolate nothing: `r"{who}"` is six bytes, braces
included, while the same characters in every other string literal are
an interpolation of `who`. Braces that spell an in-scope name inside
a raw literal almost always mean the `r` prefix was added to (or left
on) the wrong string. Drop the prefix to interpolate, or escape
nothing and keep the raw literal if the six bytes are what is wanted
— the warning exists because the two readings are one keystroke
apart and produce different strings with no diagnostic.
"#);

// The idiom arbiter's convention lints: the house API conventions the
// std track wrote for itself, generalized to every wolf author —
// checkable, not tribal. Each cites the convention it mechanizes.

code!(W0310, "the `get_` prefix names nothing", r#"
House convention, applied mechanically: no function wears a `get_`
prefix. The prefix carries no information — every function gets
something — so the name that matters is the noun after it: `get_len`
is `len`, `get_first` is `first`. The one blessed `get` spelling is
the bare word itself, the checked-access operation that answers with
an absence row instead of a sentinel. Rename the function to the noun
it fetches; if it is genuinely checked access, name it `get` and give
it the absence row.
"#);

code!(W0311, "a predicate-named function must answer `bool`", r#"
Names spelling `is_` or `has_` are the predicate convention: callers
read `is_empty(x)` as a yes-or-no question, and nothing else is
allowed to wear the shape. This function has the prefix but does not
return `bool`, so every call site reads as a test and is not one.
Either return `bool`, or rename the function after what it actually
produces — the prefix is the promise, and a signature that does not
keep it is worse than no convention at all.
"#);

code!(W0312, "an `as_` conversion must borrow, and this one does not", r#"
The naming split for conversions is allocation and ownership: `to_x`
builds a new value, while `as_x` (and bare nouns) are views that
borrow their operand and leave it untouched in the caller's hands.
This `as_` function takes an operand `mut` or `take`, so it mutates
or consumes what a caller reads as a borrowed view — the name
promises one cost and the signature charges another. Rename it `to_x`
(or after the operation it really performs), or change the mode to
the read default a view deserves.
"#);

code!(W0313, "this `pub` item has no doc comment", r#"
A `pub` item is a promise to other modules, and the doc comment is
where the promise is written down: the contract sentence, the meaning
of each row tag, the trap conditions. This exported item carries no
`///` at all, so its callers get a name and a signature and must read
the body for everything else. Write the contract line above the
declaration; if the item is not worth documenting, it is usually not
worth exporting — make it private instead.
"#);

code!(W0314, "this module contains exactly one item", r#"
A module is a namespace, a visibility boundary, and a directory (D32)
— real structure with a real reading cost. This one holds a single
item, so the structure is all ceremony: importers write the module's
name to reach one thing, and the tree grows a directory per function.
Fold the item into the module that uses it, or grow the module into
the family of items its name promises. A one-item module that is a
deliberate seam can say so with an `#[allow]` and a reason.
"#);

code!(W0315, "nothing else in this package uses this `pub(pkg)` item", r#"
`pub(pkg)` widens an item's visibility to the whole package — a claim
that some other module in the package needs it. No other loaded
module mentions this item's name, so the widened visibility is
unearned: the item behaves as private and the declaration says
otherwise, which misleads exactly the reader deciding whether a
change to it is safe. Make it private; when another module really
does take it up, widening back is a one-word change.
"#);

code!(W0316, "this module imports its own ancestor", r#"
A child module reaching up into its ancestor couples the two in both
directions at once: the ancestor owns the child structurally, and now
the child depends on the ancestor's items too. The shape is legal —
no cycle exists yet — but it sits one ordinary edit from the
hard-error import cycle, because the ancestor importing any of its
descendants closes the loop. Move the shared items down into the
child (or into a sibling both can import) so the dependency runs one
way, parent to child.
"#);

code!(W0317, "a `.get` index inside a 1-origin scope still counts from 0", r#"
`#[index(1)]` shifts subscripts — `xs[i]` — but never method
arguments: `xs.get(i)` counts from 0 in every scope, because a
method's meaning cannot depend on where its call was written
([gram.expr.index.origin]). Inside a 1-origin scope the two spellings
therefore disagree by one, and a literal index fed to `.get` there is
usually a subscript habit carried over. Use the subscript form
(`xs[i]`, which traps out of range) or the `else` handling of
`.get`'s miss with the 0-based index spelled deliberately; this
warning marks the literal so the off-by-one is a choice, not an
accident.
"#);

code!(W0318, "the arithmetic after `else` extends the default, not the value", r#"
`else` binds more loosely than any operator, so `n else 0 + step`
parses as `n else (0 + step)`: the sum is computed on the fallback
alone, and the `else` then defaults that. Both sides are usually the
same type, so nothing refuses the program and nothing tells the
writer — the default silently swallows the rest of the expression.
The warning fires when the fallback's leftmost term is a literal or a
bare name, because that is what a reader writes as a default and
expects to end there; a computed head (`f(n) * 2`) reads as one
deliberate expression and is left alone. It also stays quiet when the
term after the operator is itself a literal: `e else 0 - 1` folds to
a constant a reader computes in their head, and that is how a `-1`
sentinel is spelled. What the warning is for is a default that
swallows a term of the expression AROUND it. Group the value —
`(n else 0) + step` — and the warning stands down. In a fallible
function the clean spelling drops the `else` altogether: `n? + step`
propagates the failure and the arithmetic reads as written.
"#);

// ------------------------------------------------------------------------
// W04xx — typing-adjacent warnings (mirror of the E04xx family).
// ------------------------------------------------------------------------

code!(W0401, "this literal does not fit the type it is cast to", r#"
The value of this literal is known at compile time, and it lies
outside the range of the cast's target type, so the conversion can
never preserve it — the program carries a number that the type it is
handed to cannot hold. Wolf's arithmetic is checked in every profile,
and a conversion that must lose the value is the same hazard spelled
as a cast. Use a wider target type, or change the literal; if
truncation to the type's range is genuinely intended, say so with the
`wrapping` family, which makes the wraparound part of the type.
"#);

code!(W0402, "`0.0 - x` is not negation", r#"
Subtracting from a zero literal flips the sign of every float except
one: `0.0 - (-0.0)` is `+0.0`, so the idiom silently erases the sign
of a negative zero — and sign-honoring code (`copysign`, rounding,
formatting of `-0.0`) then misbehaves on exactly one input. Wolf has
a real unary minus: write `-x`, which negates every value including
the zeros. The warning names the one-input difference because it has
produced wrong library results that no test with nonzero data can
catch.
"#);

// ------------------------------------------------------------------------
// W06xx — error-row-adjacent warnings (mirror of the E06xx family).
// ------------------------------------------------------------------------

code!(W0601, "this fallible result is silently discarded", r#"
The expression produces a `!T` value — a result whose error row is
part of its meaning — and the statement throws it away, error and
all. A failure here vanishes without a trace: no propagation, no
handling, no trap, just a dropped row, which is the one way wolf's
error channel can be ignored by accident. Propagate it with `?`,
handle it with `else`, or match on it; if the failure genuinely does
not matter here, bind it away explicitly so the discard is visible
to the reader.

The tail of a block in a unit context is the same discard
(`[type.unit.discard]`): the last expression of a `for`, `while`, or
`loop` body, of an `if` with no `else`, or of a function whose result
is `()` produces a value nobody consumes, because the block's value
is `()` whatever the tail's type. A `!T` there — a `ch.send(v)`
closing a loop body, a `(mut xs).pop()` closing a unit function — is
warned exactly like a non-trailing statement, never refused;
`ch.send(v)?` hands the failure to the enclosing row (a spawned
task's to its scope), and `let _ = (mut xs).pop()` spells a discard
that is meant. A tail whose ok side carries a value loses the value
too, and the warning says so.
"#);

code!(W0602, "a `pub` signature spells its error row anonymously", r#"
This exported function writes its error row out inline, so every
caller now depends on this exact set of tags with nothing naming the
set — the row is public API that cannot be referred to, documented
once, or evolved in one place. The row's meaning is stable (written
rows never widen silently); what is hazardous is its evolution, since
every later tag is a source-visible change at every call boundary.
State the row deliberately and keep it small — one tag per failure a
caller can act on — and reuse the same spelling at every boundary
that shares it.
"#);

code!(W0603, "this row tag's case contradicts its payload", r#"
A row tag's case is the reader's signal about whether there is
anything to destructure: payload-free marks are lowercase bare words
(`none`, `eof`, `parse`), payload-carrying tags are CapCase and name
their payload type (`Parse(ParseErr)`). This tag breaks the pact —
a CapCase mark implies data that is not there, a lowercase tag hides
data that is, and `none` in particular never carries a payload,
because "there is nothing here" and "this went wrong, here is how"
are different answers on purpose. Rename the tag to match its
payload, or move the payload to a tag whose case admits it.
"#);

code!(W0604, "bare `get` is the checked-access spelling, and this one cannot miss", r#"
The convention reserves the bare name `get` for checked access: the
operation that can find nothing and says so with an absence row
(`-> T ! {none}`), consumed by `else` and `?`. This function is named
`get` but declares no error row, so it promises a lookup and delivers
a total function — callers reach for the `else` that checked access
trains them to write, and there is nothing to handle. Give it the
absence row if it can miss; name it after what it computes if it
cannot.
"#);

code!(W0605, "a string interpolation hole can print a failure as text", r#"
A bare hole renders a fallible result as its value on success and its
error tag on failure. A missing setting can turn `"{home}/x"` into
`"missing/x"`, a plausible relative path. A hole does not handle the
error. Handle the result at the call with `else` or `match`, or use `?`
to pass the failure to the caller. If showing both alternatives is the
point, a local `#[allow(w0605)]` leaves that choice visible.
"#);

// ------------------------------------------------------------------------
// W08xx — pattern/completion-adjacent warnings (mirror of E08xx).
// ------------------------------------------------------------------------

code!(W0801, "a bare name in this pattern binds instead of matching", r#"
A bare name in pattern position can read as a variant or tag test,
and in two places it is a binding instead.

In a `match` arm whose scrutinee has no cases for the name to test,
the bare identifier binds a fresh name — the arm matches every value,
and any arms below it are dead. This shape has produced
first-arm-always dispatch in correct-looking code. If a constant
comparison was meant, use a guard (`n if n == Zed`); if a binding was
meant, give it a lowercase name so it reads as one.

In a binder position — a `let` or `var` pattern, a `for` header, an
`else |…|` handler — the pattern binds every value it meets, so a
bare name there is always a new binding, even when it spells a
variant of an enum in scope (one the module declares, or one the file
imports by item), in either letter case: `let (Drink, n) = pair`
binds `Drink` to whatever the first element holds, as `let (fast, n)`
does over `enum Mode { fast, slow }`. The warning names the variant
and offers two fixes. Another name keeps the binding the program
already has, with every use renamed, and it is the one `wolf fix`
applies: the snake-case spelling, or that spelling with a trailing
`_` when it is taken (`fast_`). The qualified variant `Kind.Drink`
makes the test the name looked like, which a binder refuses (E0806),
so the test moves into a `match`.
"#);

// ------------------------------------------------------------------------
// W10xx — memory-tier warnings (mirror of the E10xx family).
// ------------------------------------------------------------------------

code!(W1001, "this region never allocates", r#"
Region inference proves that no allocation is ever attributed to this
region: nothing is built in it, nothing is moved into it, and its
create/free pair is frame-local. The region is pure ceremony — it
costs a reader the question "what lives here?" whose answer is
"nothing", and it usually marks either leftover scaffolding or an
allocation that silently landed in the ambient region instead of the
one written for it. Delete the region, or move the allocation it was
written for inside it.
"#);

code!(W1002, "this `mut` parameter is never written", r#"
The parameter is declared `mut`, and the body never assigns to it,
never passes it onward as `mut` or `take`, and never mutates through
it — the mode buys writeback nothing uses. The cost lands on callers:
every call site must spell `f(mut x)` and surrender exclusive access
for a write that never happens, and every reader budgets for a
mutation that is not there. Drop the `mut` from the parameter and
from the call sites that pass it; the read default is the honest
mode. (X1: the absence of a keyword is the mode.)
"#);

code!(W1003, "this `take` parameter is returned unchanged", r#"
`take` is for true consumption — the caller gives the value up and it
is gone. This function's body never touches the taken parameter and
hands it straight back as its result, so the caller loses the value
only to be handed it again through the return: a round trip that
consumes nothing and costs every call site its binding. If the caller
could reasonably keep using the value, the signature is wrong — take
the read default (copying what it returns), or make the consumption
real by transforming the value before it leaves.
"#);

// ------------------------------------------------------------------------
// W11xx — concurrency-adjacent warnings (mirror of the E11xx family).
// ------------------------------------------------------------------------

code!(W1004, "RETIRED — a byte-view lend the callee keeps now copies silently", r#"
This code is retired and the compiler no longer emits it; the number is
kept so a reader who meets `W1004` in an old log or an old lesson finds
this page and not a hole. A retired number is never reused.

`s.bytes()` in an argument position offers the string's own bytes as a
LEND ([mem.str.view.lend]), and a lend lasts exactly the call. When the
callee kept that parameter past the call — returned it, stored it,
handed it on — the lend degraded to the copy every call made before
views crossed calls, and this warning said so once, naming the escaping
use and the one-word fix. It was E1015, a refusal, until #107/#108
ruled that refusing a program with a safe compilation is not this
language's style.

It retired under wolf-lang#387, for two reasons that arrived together.
wolf-lang#366 made every escape the analysis can PROVE — a return, a
`take` or `mut` hand-on, a store past the call — a refusal in the
CALLEE, E1002 or E1014, which names the problem where it can actually
be fixed; so this warning fired beside an error for one root cause,
which VOICE rule 5 forbids. And on the one shape #366 leaves legal — a
local that dies with the call — its claim that the callee "keeps them
past the call" was simply false, because the escape scan reads any
assignment's right side as escaping. A warning that is either redundant
or untrue is a bug in the catalog, and the catalog answers by retiring
the number.

The copy itself is unchanged and silent again: a callee this analysis
cannot prove reads-only materializes, exactly as it always did. What a
callee can now do is ask for its own copy in one word — `copy bs` is a
read position (#387), so the call still lends for free and the copy
happens once, inside the callee, where the program spells it. See
[mem.str.view.lend] and E1015.
"#);

code!(W1101, "this write stays inside the task", r#"
The closure given to `spawn` assigns to a name captured from the
enclosing function. Task captures copy (or move) at spawn time, so
the write lands on the task's own copy and the enclosing binding
never sees it — the program runs, exits cleanly, and computes with a
value that was never updated. Send the result over a channel, or
return it through the scope's join, so the data flow between tasks is
explicit; cross-task shared mutation is what `sync` types are for.
"#);

code!(W1102, "the closure captured this value before it changed", r#"
A closure captures by value at the moment it is created, and this
binding is assigned after that moment — every later call of the
closure still sees the old value. The program is legal and the copy
semantics are deliberate; what bites is the reading, since the code
looks like the closure tracks the variable. Create the closure after
the last assignment, pass the value as a parameter at each call, or
restructure so the captured binding never changes underneath it.
"#);

// ------------------------------------------------------------------------
// W13xx — unsafe-tier style lints. Advisory, never load-bearing.
// ------------------------------------------------------------------------

code!(W1301, "this `unsafe` block does not state its invariant", r#"
Every `unsafe` block discharges a proof obligation the checker cannot:
some invariant, maintained by this module, makes the raw-tier
operations inside defined. The reader auditing the module needs that
invariant written down, next to the block that relies on it — the
convention is a `# Safety:` comment immediately above the block (or on
its first line) stating what must hold and why it does. This is a
style lint, not a gate: the block still checks and compiles. Add the
comment; future auditors — including `wolf audit-surface` — read the
rings by exactly these markers.
"#);

code!(W1302, "an `assume noalias` operand was reassigned", r#"
`assume noalias p, q` asserts, at the point it is written, that its
operands never alias — and the check is spent exactly there.
Reassigning an operand afterwards leaves the assertion talking about
a pointer the name no longer holds: `p = q` after the assume makes
the two names alias while the license to assume otherwise still
stands, which is undefined behavior waiting for an optimizer. State
the assumption after the last assignment of its operands, or bind the
asserted pointers to names that never change.
"#);

// ------------------------------------------------------------------------
// W15xx — documentation warnings, paired with the E15xx tooling family.
// Documentation is checked like code or it rots like prose.
// ------------------------------------------------------------------------

code!(W1501, "this doc comment links to a name that does not resolve", r#"
A bracketed dotted path in a doc comment — `[List.push]`, `[connect]` —
is an intra-doc link, and it resolves through the compiler's own name
resolution rather than through string matching. That is the whole point:
when the item it names is renamed or removed, the link breaks HERE,
loudly, instead of silently becoming a dead reference on a published
page. Write the path the code writes, or, if the brackets were meant as
ordinary prose, drop them. Cross-package `std.` paths are not checked
against this package's names and never warn. Documentation carries the
same covenant as tests: it is verified, or it is not trusted.
"#);

}

#[cfg(test)]
mod tests {
    use super::*;

    /// Count the sentences in a prose block (rough: `.`-terminated).
    fn sentence_count(text: &str) -> usize {
        text.split('.')
            .filter(|s| s.split_whitespace().count() >= 3)
            .count()
    }

    #[test]
    fn codes_are_unique_and_well_formed() {
        let mut seen = std::collections::BTreeSet::new();
        for info in REGISTRY {
            let c = info.code.as_str();
            assert!(seen.insert(c), "duplicate code {c}");
            let (fam, num) = c.split_at(1);
            assert!(fam == "E" || fam == "W", "bad family for {c}");
            assert!(
                num.len() == 4 && num.bytes().all(|b| b.is_ascii_digit()),
                "code {c} is not X####"
            );
        }
    }

    /// The placeholder detector: an explanation is real prose — at
    /// least two sentences and a real summary — or registration fails.
    /// Stub explanations are a CI failure by design (s10 acceptance).
    #[test]
    fn explanations_are_not_stubs() {
        for info in REGISTRY {
            let c = info.code.as_str();
            assert!(
                !info.summary.trim().is_empty() && info.summary.len() >= 10,
                "{c}: summary is a stub"
            );
            assert!(
                info.summary.trim() == info.summary,
                "{c}: summary has stray whitespace"
            );
            let words = info.explanation.split_whitespace().count();
            assert!(
                words >= 30,
                "{c}: explanation too short to be real prose ({words} words)"
            );
            assert!(
                sentence_count(info.explanation) >= 2,
                "{c}: explanation must be at least two sentences"
            );
            let lower = info.explanation.to_lowercase();
            for stub in ["todo", "tbd", "fixme", "write me", "explanation goes here"] {
                assert!(!lower.contains(stub), "{c}: explanation contains `{stub}`");
            }
        }
    }

    /// The catalog speaks to readers, not to the project (the lived
    /// lint corpus's own rule, mined from the book's ledgers): no
    /// sprint/campaign identifiers and no commands that do not exist
    /// may appear in `--explain` prose or summaries. Spec anchors
    /// (`[mem.ub.defined]`) and D-numbered decisions are public
    /// vocabulary and stay.
    #[test]
    fn explanations_carry_no_internal_identifiers() {
        // `s68`, `is04`, `c05` shapes: a lowercase marker letter (or
        // `is`) followed by exactly two digits, standing alone.
        fn sprint_id(text: &str) -> Option<String> {
            let b = text.as_bytes();
            for i in 0..b.len() {
                let (mark, digits) = if b[i..].starts_with(b"is") {
                    (2, &b[i + 2..])
                } else if b[i] == b's' || b[i] == b'c' {
                    (1, &b[i + 1..])
                } else {
                    continue;
                };
                let boundary_ok = i == 0 || !(b[i - 1].is_ascii_alphanumeric() || b[i - 1] == b'_');
                if !boundary_ok || digits.len() < 2 {
                    continue;
                }
                let two = digits[0].is_ascii_digit() && digits[1].is_ascii_digit();
                let closed =
                    digits.len() == 2 || !(digits[2].is_ascii_alphanumeric() || digits[2] == b'_');
                if two && closed {
                    return Some(text[i..i + mark + 2].to_string());
                }
            }
            None
        }
        for info in REGISTRY {
            let c = info.code.as_str();
            for text in [info.summary, info.explanation] {
                if let Some(id) = sprint_id(text) {
                    panic!("{c}: internal identifier `{id}` in reader-facing prose");
                }
                // Commands named must exist. `wolf audit` shipped with
                // the package manager, so both audit spellings are
                // real now; the vendor verb is still unbuilt.
                assert!(
                    !text.contains("wolf vendor"),
                    "{c}: names `wolf vendor`, which is not a command yet"
                );
            }
        }
    }

    #[test]
    fn explain_looks_up_by_text() {
        assert_eq!(explain("E0101").expect("registered").code, codes::E0101);
        assert!(explain("E9999").is_none());
        assert_eq!(codes::E0101.to_string(), "E0101");
        assert_eq!(format!("{:?}", codes::E0101), "E0101");
    }

    /// Every code the lexer and parser document is registered — the
    /// migration left nobody behind.
    #[test]
    fn frontend_codes_all_registered() {
        for c in [
            "E0001", "E0002", "E0003", "E0006", "E0007", "E0008", "E0101", "E0102", "E0103",
            "E0104", "E0105", "E0106", "E0107", "E0108", "E0109", "E0110", "E0201", "E0202",
            "E0203", "E0204", "E0205", "E0206", "E0207", "E0208", "E0209", "E0210", "E0211",
        ] {
            assert!(explain(c).is_some(), "{c} missing from the registry");
        }
    }
}
